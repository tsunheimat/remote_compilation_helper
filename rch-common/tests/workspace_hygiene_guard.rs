//! Pure-Rust workspace hygiene and policy guards.
//!
//! Replaces mechanically enforceable prose rules from `AGENTS.md` with
//! deterministic, non-tautological Rust checks executed in `cargo test` and CI:
//!
//! 1. **Workspace lints & zero production `unsafe_code`:** Root `Cargo.toml`
//!    forbids `unsafe_code` and denies `clippy::todo` / `clippy::unimplemented`;
//!    every member crate inherits `[lints] workspace = true` except `rch-common`,
//!    whose `unsafe_code = "deny"` is strictly confined to `#[cfg(test)]`
//!    modules (Rust 2024 `std::env::{set,remove}_var`).
//! 2. **No `#[deprecated]` wrappers:** Workspace `.rs` files must not carry
//!    `#[deprecated]` attributes (comments and string literals are ignored).
//! 3. **Workspace manifest & dependency hygiene:** Edition 2024 + version
//!    inheritance, `[workspace.dependencies]` centralization, no conflicting
//!    inline versions across crates, no absolute-path dependencies, A021/release
//!    profile invariants, and Cargo-only Rust crate directories.
//! 4. **Git branch naming (`main`, never `master`):** Rejects Git branch/URL/CI
//!    `master` references without false positives on SSH `ControlMaster`, PTY
//!    masters, "master switch", "master plan", or external action pins.
//! 5. **No file-proliferation suffixes:** Rejects `*V2.rs`, `*_improved.rs`,
//!    `*_enhanced.rs`, `*_backup.rs`, etc. while preserving domain files such as
//!    `publication_copy.rs`.

use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const THIS_FILE: &str = "rch-common/tests/workspace_hygiene_guard.rs";

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rch-common lives inside the workspace")
        .to_path_buf()
}

fn read_toml(path: &Path) -> toml::Value {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    toml::from_str(&text).unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()))
}

fn lint_level(lints: &toml::Value, section: &str, lint: &str) -> Option<String> {
    let entry = lints.get(section)?.get(lint)?;
    entry
        .as_str()
        .or_else(|| entry.get("level").and_then(toml::Value::as_str))
        .map(ToOwned::to_owned)
}

fn workspace_members(root_toml: &toml::Value) -> Vec<String> {
    root_toml["workspace"]["members"]
        .as_array()
        .expect("[workspace].members must be an array")
        .iter()
        .map(|v| v.as_str().expect("member must be string").to_owned())
        .collect()
}

// ============================================================================
// 1. Comment- and string-literal-aware Rust source scanner
// ============================================================================

/// Strip `//` line comments, nested `/* ... */` block comments, and string /
/// raw-string / char literals from Rust source, replacing their interiors with
/// spaces while preserving newlines so line numbers remain exact.
fn strip_rust_comments_and_literals(src: &str) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // Line comment: // ... \n
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            out.push(' ');
            out.push(' ');
            i += 2;
            while i < len && bytes[i] != b'\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }

        // Nested block comment: /* ... */
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            out.push(' ');
            out.push(' ');
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    out.push(' ');
                    out.push(' ');
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    out.push(' ');
                    out.push(' ');
                    i += 2;
                } else if bytes[i] == b'\n' {
                    out.push('\n');
                    i += 1;
                } else {
                    out.push(' ');
                    i += 1;
                }
            }
            continue;
        }

        // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
        if let Some((prefix_len, hashes)) = detect_raw_string_start(bytes, i) {
            for _ in 0..prefix_len {
                out.push(' ');
            }
            i += prefix_len;
            while i < len {
                if bytes[i] == b'"'
                    && i + hashes < len
                    && bytes[i + 1..=i + hashes].iter().all(|&b| b == b'#')
                {
                    for _ in 0..=hashes {
                        out.push(' ');
                    }
                    i += 1 + hashes;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                } else {
                    out.push(' ');
                }
                i += 1;
            }
            continue;
        }

        // Normal string literal: "...", b"...", c"..."
        if bytes[i] == b'"'
            || ((bytes[i] == b'b' || bytes[i] == b'c')
                && i + 1 < len
                && bytes[i + 1] == b'"'
                && (i == 0 || !is_ident_continue(bytes[i - 1])))
        {
            if bytes[i] != b'"' {
                out.push(' ');
                i += 1;
            }
            out.push(' ');
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    out.push(' ');
                    if bytes[i + 1] == b'\n' {
                        out.push('\n');
                    } else {
                        out.push(' ');
                    }
                    i += 2;
                    continue;
                }
                let ch = bytes[i];
                if ch == b'\n' {
                    out.push('\n');
                } else {
                    out.push(' ');
                }
                i += 1;
                if ch == b'"' {
                    break;
                }
            }
            continue;
        }

        // Char or byte-char literal: 'a', '\'', '\n', b'x' (distinguished from lifetimes 'a)
        if let Some(span) = detect_char_literal_len(bytes, i) {
            for _ in 0..span {
                out.push(' ');
            }
            i += span;
            continue;
        }

        // Ordinary UTF-8 character
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn detect_raw_string_start(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    let len = bytes.len();
    if i > 0 && is_ident_continue(bytes[i - 1]) {
        return None;
    }
    let r_pos = if bytes[i] == b'r' {
        i
    } else if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < len && bytes[i + 1] == b'r' {
        i + 1
    } else {
        return None;
    };
    let mut j = r_pos + 1;
    let mut hashes = 0usize;
    while j < len && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j < len && bytes[j] == b'"' {
        Some((j + 1 - i, hashes))
    } else {
        None
    }
}

fn detect_char_literal_len(bytes: &[u8], i: usize) -> Option<usize> {
    let len = bytes.len();
    let start_quote = if bytes[i] == b'\'' {
        i
    } else if bytes[i] == b'b'
        && i + 1 < len
        && bytes[i + 1] == b'\''
        && (i == 0 || !is_ident_continue(bytes[i - 1]))
    {
        i + 1
    } else {
        return None;
    };
    let after = start_quote + 1;
    if after >= len {
        return None;
    }
    if bytes[after] == b'\\' {
        // Escaped char literal like '\'', '\n', '\x7f', '\u{1234}'
        let mut j = after + 2;
        while j < len && j - after <= 12 && bytes[j] != b'\n' {
            if bytes[j] == b'\'' {
                return Some(j + 1 - i);
            }
            j += 1;
        }
        None
    } else {
        // Single UTF-8 scalar followed immediately by closing quote
        let rest = std::str::from_utf8(&bytes[after..]).ok()?;
        let ch = rest.chars().next()?;
        if ch == '\'' || ch == '\n' {
            return None;
        }
        let close = after + ch.len_utf8();
        if close < len && bytes[close] == b'\'' {
            Some(close + 1 - i)
        } else {
            None
        }
    }
}

/// Extract the balanced parenthesized substring starting at `open_paren`
/// (which must point to `'('`), returning the inner slice excluding outer parens.
fn extract_balanced_parens(s: &str, open_paren: usize) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.get(open_paren) != Some(&b'(') {
        return None;
    }
    let mut depth = 0usize;
    for (offset, &b) in bytes[open_paren..].iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[open_paren + 1..open_paren + offset]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Split a comma-separated argument list at parenthesis depth 0.
fn split_top_level_args(args: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in args.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(args[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = args[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

/// Return true ONLY when a `cfg(...)` predicate guarantees `cfg(test)` holds:
/// either `test` directly, or `all(...)` with `test` as a direct top-level
/// argument. `not(test)`, `any(test, ...)`, and `all(not(test), ...)` compile
/// in production and MUST return `false`.
fn cfg_predicate_requires_test(predicate: &str) -> bool {
    let trimmed = predicate.trim();
    if trimmed == "test" {
        return true;
    }
    if let Some(after_all) = trimmed.strip_prefix("all") {
        let after_all = after_all.trim_start();
        if after_all.starts_with('(')
            && let Some(inner) = extract_balanced_parens(after_all, 0)
            && after_all[inner.len() + 2..].trim().is_empty()
        {
            return split_top_level_args(inner).contains(&"test");
        }
    }
    false
}

/// Return true if `line` contains an outer `#[cfg(...)]` attribute whose
/// predicate guarantees compilation only under `test`.
fn line_has_cfg_test_only(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#' {
            let rest = &line[i + 1..];
            let trimmed_bracket = rest.trim_start();
            if let Some(after_bracket) = trimmed_bracket.strip_prefix('[') {
                let after_ws = after_bracket.trim_start();
                if let Some(after_cfg) = after_ws.strip_prefix("cfg") {
                    let after_cfg_ws = after_cfg.trim_start();
                    if after_cfg_ws.starts_with('(')
                        && let Some(inner) = extract_balanced_parens(after_cfg_ws, 0)
                    {
                        let after_paren = after_cfg_ws[inner.len() + 2..].trim_start();
                        if after_paren.starts_with(']') && cfg_predicate_requires_test(inner) {
                            return true;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    false
}

/// Detect any `#[allow(...unsafe_code...)]` or `unsafe` keyword outside
/// `#[cfg(test)]` items/blocks in a Rust source file.
fn find_production_unsafe_violations(path_label: &str, src: &str) -> Vec<String> {
    let clean = strip_rust_comments_and_literals(src);
    let allow_unsafe_re =
        Regex::new(r"#!?\[\s*allow\s*\([^]]*\bunsafe_code\b[^]]*\)\s*\]").unwrap();
    let unsafe_kw_re = Regex::new(r"\bunsafe\b").unwrap();

    let mut violations = Vec::new();
    let mut brace_depth: usize = 0;
    let mut test_scope_depths: Vec<usize> = Vec::new();
    // Set when `#[cfg(test)]` (or `#[cfg(all(..., test, ...))]`) is seen on an item before its `{` or `;`.
    let mut pending_cfg_test = false;

    for (idx, line) in clean.lines().enumerate() {
        let lineno = idx + 1;
        let in_test_before_line = !test_scope_depths.is_empty() || pending_cfg_test;

        if line_has_cfg_test_only(line) {
            pending_cfg_test = true;
        }

        let in_test = in_test_before_line || pending_cfg_test;
        if !in_test {
            if allow_unsafe_re.is_match(line) {
                violations.push(format!(
                    "{path_label}:{lineno}: `#[allow(unsafe_code)]` outside `#[cfg(test)]`"
                ));
            }
            if unsafe_kw_re.is_match(line) {
                violations.push(format!(
                    "{path_label}:{lineno}: `unsafe` keyword outside `#[cfg(test)]`"
                ));
            }
        }

        for ch in line.chars() {
            match ch {
                '{' => {
                    brace_depth += 1;
                    if pending_cfg_test {
                        test_scope_depths.push(brace_depth);
                        pending_cfg_test = false;
                    }
                }
                '}' => {
                    if test_scope_depths.last().copied() == Some(brace_depth) {
                        test_scope_depths.pop();
                    }
                    brace_depth = brace_depth.saturating_sub(1);
                }
                // Single-statement `#[cfg(test)] mod foo;` or `use ...;`
                ';' if pending_cfg_test => {
                    pending_cfg_test = false;
                }
                _ => {}
            }
        }
    }

    violations
}

/// Detect any real `#[deprecated]` or `#![deprecated]` attribute in Rust source
/// (ignoring comments and string literals).
fn find_deprecated_attribute_violations(path_label: &str, src: &str) -> Vec<String> {
    let clean = strip_rust_comments_and_literals(src);
    let re = Regex::new(r"#!?\[\s*deprecated\b").unwrap();
    clean
        .lines()
        .enumerate()
        .filter(|(_, line)| re.is_match(line))
        .map(|(idx, _)| {
            format!(
                "{path_label}:{}: `#[deprecated]` attribute forbidden (fix callers directly; no deprecation shims)",
                idx + 1
            )
        })
        .collect()
}

// ============================================================================
// 2. Workspace manifest validation helpers
// ============================================================================

fn validate_workspace_lints(
    root_toml: &toml::Value,
    member_manifests: &BTreeMap<String, toml::Value>,
) -> Vec<String> {
    let mut violations = Vec::new();
    let Some(ws_lints) = root_toml.get("workspace").and_then(|w| w.get("lints")) else {
        violations.push("root Cargo.toml missing [workspace.lints]".into());
        return violations;
    };

    if lint_level(ws_lints, "rust", "unsafe_code").as_deref() != Some("forbid") {
        violations.push("root [workspace.lints.rust] must set unsafe_code = \"forbid\"".into());
    }
    for clippy_lint in ["todo", "unimplemented"] {
        if lint_level(ws_lints, "clippy", clippy_lint).as_deref() != Some("deny") {
            violations.push(format!(
                "root [workspace.lints.clippy] must set {clippy_lint} = \"deny\""
            ));
        }
    }

    for (member, manifest) in member_manifests {
        let Some(lints) = manifest.get("lints") else {
            violations.push(format!("{member}/Cargo.toml missing [lints]"));
            continue;
        };
        if member == "rch-common" {
            if lint_level(lints, "rust", "unsafe_code").as_deref() != Some("deny") {
                violations.push(
                    "rch-common/Cargo.toml must set [lints.rust] unsafe_code = \"deny\"".into(),
                );
            }
            for clippy_lint in ["todo", "unimplemented"] {
                if lint_level(lints, "clippy", clippy_lint).as_deref() != Some("deny") {
                    violations.push(format!(
                        "rch-common/Cargo.toml must set [lints.clippy] {clippy_lint} = \"deny\""
                    ));
                }
            }
        } else if lints.get("workspace").and_then(toml::Value::as_bool) != Some(true) {
            if lint_level(lints, "rust", "unsafe_code").as_deref() != Some("forbid") {
                violations.push(format!(
                    "{member}/Cargo.toml must inherit [lints] workspace = true (or forbid unsafe_code)"
                ));
            }
            for clippy_lint in ["todo", "unimplemented"] {
                if lint_level(lints, "clippy", clippy_lint).as_deref() != Some("deny") {
                    violations.push(format!(
                        "{member}/Cargo.toml must inherit [lints] workspace = true (or deny clippy::{clippy_lint})"
                    ));
                }
            }
        }
    }

    violations
}

fn is_absolute_dep_path(path: &str) -> bool {
    path.starts_with('/')
        || path.starts_with('\\')
        || (path.len() >= 2
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':')
}

fn collect_dep_tables(manifest: &toml::Value) -> Vec<(&str, &toml::map::Map<String, toml::Value>)> {
    let mut tables = Vec::new();
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(tbl) = manifest.get(section).and_then(toml::Value::as_table) {
            tables.push((section, tbl));
        }
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for target_tbl in targets.values() {
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(tbl) = target_tbl.get(section).and_then(toml::Value::as_table) {
                    tables.push((section, tbl));
                }
            }
        }
    }
    tables
}

fn validate_manifests_hygiene(
    root_toml: &toml::Value,
    member_manifests: &BTreeMap<String, toml::Value>,
) -> Vec<String> {
    let mut violations = Vec::new();

    // 1. Root workspace.package edition = "2024"
    let ws_edition = root_toml
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("edition"))
        .and_then(toml::Value::as_str);
    if ws_edition != Some("2024") {
        violations.push(format!(
            "root [workspace.package].edition must be \"2024\" (got {ws_edition:?})"
        ));
    }

    // 2. Root workspace.dependencies keys & absolute-path check
    let mut ws_dep_keys = BTreeSet::new();
    if let Some(ws_deps) = root_toml
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table)
    {
        for (name, spec) in ws_deps {
            ws_dep_keys.insert(name.clone());
            if let Some(path) = spec.get("path").and_then(toml::Value::as_str)
                && is_absolute_dep_path(path)
            {
                violations.push(format!(
                    "root [workspace.dependencies].{name} uses absolute path {path:?}"
                ));
            }
        }
    }

    // Check [patch.*] in root Cargo.toml for absolute paths
    if let Some(patches) = root_toml.get("patch").and_then(toml::Value::as_table) {
        for (registry, entries) in patches {
            if let Some(tbl) = entries.as_table() {
                for (name, spec) in tbl {
                    if let Some(path) = spec.get("path").and_then(toml::Value::as_str)
                        && is_absolute_dep_path(path)
                    {
                        violations.push(format!(
                            "root [patch.{registry}].{name} uses absolute path {path:?}"
                        ));
                    }
                }
            }
        }
    }

    // 3. Release & A021 split-profile invariants
    let profiles = root_toml.get("profile");
    let check_profile_str = |profile: &str, key: &str, expected: &str, v: &mut Vec<String>| {
        let actual = profiles
            .and_then(|p| p.get(profile))
            .and_then(|p| p.get(key))
            .and_then(toml::Value::as_str);
        if actual != Some(expected) {
            v.push(format!(
                "[profile.{profile}].{key} must be {expected:?} (got {actual:?})"
            ));
        }
    };
    let check_profile_bool = |profile: &str, key: &str, expected: bool, v: &mut Vec<String>| {
        let actual = profiles
            .and_then(|p| p.get(profile))
            .and_then(|p| p.get(key))
            .and_then(toml::Value::as_bool);
        if actual != Some(expected) {
            v.push(format!(
                "[profile.{profile}].{key} must be {expected} (got {actual:?})"
            ));
        }
    };
    let check_profile_int = |profile: &str, key: &str, expected: i64, v: &mut Vec<String>| {
        let actual = profiles
            .and_then(|p| p.get(profile))
            .and_then(|p| p.get(key))
            .and_then(toml::Value::as_integer);
        if actual != Some(expected) {
            v.push(format!(
                "[profile.{profile}].{key} must be {expected} (got {actual:?})"
            ));
        }
    };

    check_profile_str("release", "opt-level", "z", &mut violations);
    check_profile_bool("release", "lto", true, &mut violations);
    check_profile_int("release", "codegen-units", 1, &mut violations);
    check_profile_str("release", "panic", "abort", &mut violations);
    check_profile_bool("release", "strip", true, &mut violations);
    check_profile_str("wrapper-release", "panic", "unwind", &mut violations);
    check_profile_str("daemon-release", "panic", "unwind", &mut violations);
    check_profile_bool("daemon-release", "strip", false, &mut violations);

    // 4. Member crate inheritance, workspace dep centralization, abs paths, inline version consistency
    let mut inline_versions: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();

    for (member, manifest) in member_manifests {
        let pkg = manifest.get("package");
        for field in ["edition", "version"] {
            let inherited = pkg
                .and_then(|p| p.get(field))
                .and_then(|v| v.get("workspace"))
                .and_then(toml::Value::as_bool);
            if inherited != Some(true) {
                violations.push(format!(
                    "{member}/Cargo.toml must inherit `{field}.workspace = true`"
                ));
            }
        }

        for (section, tbl) in collect_dep_tables(manifest) {
            for (dep_key, spec) in tbl {
                if let Some(path) = spec.get("path").and_then(toml::Value::as_str)
                    && is_absolute_dep_path(path)
                {
                    violations.push(format!(
                        "{member}/Cargo.toml [{section}].{dep_key} uses absolute path {path:?}"
                    ));
                }

                let uses_ws = spec.get("workspace").and_then(toml::Value::as_bool) == Some(true);
                let is_path_dep = spec.get("path").is_some();

                if !uses_ws && ws_dep_keys.contains(dep_key) {
                    violations.push(format!(
                        "{member}/Cargo.toml [{section}].{dep_key} shadows [workspace.dependencies]; use `{dep_key} = {{ workspace = true }}`"
                    ));
                }

                if !uses_ws && !is_path_dep {
                    let version_opt = spec
                        .as_str()
                        .or_else(|| spec.get("version").and_then(toml::Value::as_str));
                    if let Some(ver) = version_opt {
                        let pkg_name = spec
                            .get("package")
                            .and_then(toml::Value::as_str)
                            .unwrap_or(dep_key);
                        let normalized = ver.trim_start_matches('=').to_owned();
                        inline_versions
                            .entry(pkg_name.to_owned())
                            .or_default()
                            .entry(normalized)
                            .or_default()
                            .push(format!("{member} ({ver})"));
                    }
                }
            }
        }
    }

    for (pkg, version_map) in inline_versions {
        if version_map.len() > 1 {
            let summary: Vec<String> = version_map
                .into_iter()
                .map(|(v, crates)| format!("{v}: [{}]", crates.join(", ")))
                .collect();
            violations.push(format!(
                "conflicting inline versions for external dependency `{pkg}`: {}",
                summary.join("; ")
            ));
        }
    }

    violations
}

// ============================================================================
// 3. Git `master` branch reference scanner
// ============================================================================

struct MasterBranchPatterns {
    rules: Vec<(&'static str, Regex)>,
}

impl MasterBranchPatterns {
    fn new() -> Self {
        Self {
            rules: vec![
                (
                    "repo GitHub URL targeting master branch",
                    Regex::new(
                        r"(?:Dicklesworthstone|tsunheimat)/remote_compilation_helper/(?:blob|tree|raw|commits|compare)/master\b",
                    )
                    .unwrap(),
                ),
                (
                    "raw.githubusercontent URL targeting master branch",
                    Regex::new(
                        r"raw\.githubusercontent\.com/(?:Dicklesworthstone|tsunheimat)/remote_compilation_helper/master/",
                    )
                    .unwrap(),
                ),
                (
                    "origin/master git ref",
                    Regex::new(r"\borigin/master\b").unwrap(),
                ),
                (
                    "refs/heads/master git ref",
                    Regex::new(r"\brefs/heads/master\b").unwrap(),
                ),
                (
                    "git branch command targeting master",
                    Regex::new(r"\bgit\s+(?:checkout|switch|merge|rebase)\s+master\b").unwrap(),
                ),
                (
                    "git pull targeting master",
                    Regex::new(r"\bgit\s+pull\s+\S+\s+master\b").unwrap(),
                ),
                (
                    "CI workflow branch filter referencing master",
                    Regex::new(r"branches:\s*\[[^\]]*\bmaster\b").unwrap(),
                ),
                (
                    "default_branch setting targeting master",
                    Regex::new(r#"default[-_]?branch\s*[:=]\s*["']?master\b"#).unwrap(),
                ),
            ],
        }
    }

    fn scan_text(&self, path_label: &str, text: &str) -> Vec<String> {
        let mut violations = Vec::new();
        for (idx, line) in text.lines().enumerate() {
            // Narrow exact-line exemption for the legacy mirror sync command.
            if line.trim() == "git push origin main:master" {
                continue;
            }
            for (desc, re) in &self.rules {
                if re.is_match(line) {
                    violations.push(format!("{path_label}:{}: {desc}", idx + 1));
                }
            }
        }
        violations
    }
}

// ============================================================================
// 4. File-proliferation Rust filename scanner
// ============================================================================

const PROLIFERATION_UNDERSCORE_SUFFIXES: &[&str] = &[
    "_v2",
    "_v3",
    "_improved",
    "_enhanced",
    "_backup",
    "_bak",
    "_old",
    "_new",
    "_temp",
    "_tmp",
];

fn is_proliferation_rust_filename(path: &Path) -> bool {
    if path.extension().and_then(|e| e.to_str()) != Some("rs") {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = stem.to_ascii_lowercase();
    if PROLIFERATION_UNDERSCORE_SUFFIXES
        .iter()
        .any(|suffix| lower.ends_with(suffix))
    {
        return true;
    }
    // Catch camelCase/unseparated `mainV2.rs` / `hookv3.rs` where `v2`/`v3`
    // immediately follows an ASCII letter (e.g., `mainV2`, not `0x02`).
    for suffix in ["v2", "v3"] {
        if let Some(prefix) = lower.strip_suffix(suffix)
            && prefix
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_alphabetic())
        {
            return true;
        }
    }
    false
}

// ============================================================================
// Directory walker
// ============================================================================

fn walk_files(dir: &Path, root: &Path, skip_dirs: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if ft.is_dir() {
            if skip_dirs.iter().any(|s| *s == name_str.as_ref()) {
                continue;
            }
            walk_files(&path, root, skip_dirs, out);
        } else if ft.is_file() {
            let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            out.push(rel);
        }
    }
}

// ============================================================================
// Live workspace guard tests
// ============================================================================

#[test]
fn workspace_lints_forbid_unsafe_code_and_placeholder_macros() {
    let root = workspace_root();
    let root_toml = read_toml(&root.join("Cargo.toml"));
    let members = workspace_members(&root_toml);
    assert!(
        members.len() >= 17,
        "expected >= 17 workspace members, got {}",
        members.len()
    );

    let mut manifests = BTreeMap::new();
    for member in &members {
        manifests.insert(
            member.clone(),
            read_toml(&root.join(member).join("Cargo.toml")),
        );
    }

    let mut violations = validate_workspace_lints(&root_toml, &manifests);

    // Verify rch-common/src/ has zero production unsafe / #[allow(unsafe_code)].
    let mut rch_common_rs = Vec::new();
    walk_files(
        &root.join("rch-common/src"),
        &root,
        &["target"],
        &mut rch_common_rs,
    );
    rch_common_rs.retain(|p| p.extension().and_then(|e| e.to_str()) == Some("rs"));
    assert!(
        rch_common_rs.len() >= 50,
        "expected >= 50 Rust sources in rch-common/src, found {}",
        rch_common_rs.len()
    );
    for rel in &rch_common_rs {
        let text = fs::read_to_string(root.join(rel)).unwrap();
        let label = rel.to_string_lossy().replace('\\', "/");
        violations.extend(find_production_unsafe_violations(&label, &text));
    }

    assert!(
        violations.is_empty(),
        "Workspace lint / production-unsafe guard failed:\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn no_deprecated_attributes_in_workspace_sources() {
    let root = workspace_root();
    let mut files = Vec::new();
    walk_files(
        &root,
        &root,
        &[
            ".git",
            "target",
            "vendor",
            "node_modules",
            ".beads",
            ".rch-tmp",
        ],
        &mut files,
    );
    files.retain(|p| {
        let s = p.to_string_lossy().replace('\\', "/");
        s.ends_with(".rs") && !s.starts_with("tests/true_e2e/fixtures/")
    });
    assert!(
        files.len() >= 100,
        "expected >= 100 workspace Rust sources, found {}",
        files.len()
    );

    let mut violations = Vec::new();
    for rel in &files {
        let label = rel.to_string_lossy().replace('\\', "/");
        if label == THIS_FILE {
            continue;
        }
        let text = fs::read_to_string(root.join(rel)).unwrap();
        violations.extend(find_deprecated_attribute_violations(&label, &text));
    }

    assert!(
        violations.is_empty(),
        "No-deprecated-wrappers guard failed:\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn workspace_manifests_enforce_edition_workspace_deps_no_abs_paths_profiles_and_cargo_only() {
    let root = workspace_root();
    let root_toml = read_toml(&root.join("Cargo.toml"));
    let members = workspace_members(&root_toml);
    assert!(members.len() >= 17);

    let mut manifests = BTreeMap::new();
    for member in &members {
        manifests.insert(
            member.clone(),
            read_toml(&root.join(member).join("Cargo.toml")),
        );
    }

    let mut violations = validate_manifests_hygiene(&root_toml, &manifests);

    // Cargo-only inside Rust workspace member directories.
    let forbidden_pkg_manifests = [
        "package.json",
        "pyproject.toml",
        "requirements.txt",
        "Pipfile",
        "go.mod",
    ];
    for member in &members {
        let member_dir = root.join(member);
        for file in forbidden_pkg_manifests {
            if member_dir.join(file).exists() {
                violations.push(format!(
                    "{member}/{file}: non-Cargo package manager manifest inside Rust crate"
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Workspace manifest hygiene guard failed:\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn no_master_git_branch_references() {
    let root = workspace_root();
    let mut files = Vec::new();
    walk_files(
        &root,
        &root,
        &[
            ".git",
            "target",
            "vendor",
            "node_modules",
            ".beads",
            ".rch-tmp",
        ],
        &mut files,
    );
    files.retain(|p| {
        let s = p.to_string_lossy().replace('\\', "/");
        if s == "CHANGELOG.md" || s == "Cargo.lock" || s == THIS_FILE {
            return false;
        }
        matches!(
            p.extension().and_then(|e| e.to_str()),
            Some("rs" | "md" | "sh" | "yml" | "yaml" | "toml")
        )
    });
    assert!(
        files.len() >= 100,
        "expected >= 100 scanned repo files, found {}",
        files.len()
    );

    let patterns = MasterBranchPatterns::new();
    let mut violations = Vec::new();
    for rel in &files {
        let label = rel.to_string_lossy().replace('\\', "/");
        let text = match fs::read_to_string(root.join(rel)) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(err) => panic!("failed to read {label}: {err}"),
        };
        violations.extend(patterns.scan_text(&label, &text));
    }

    assert!(
        violations.is_empty(),
        "Git branch naming guard failed (use `main`, never `master`):\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn no_file_proliferation_rust_filenames() {
    let root = workspace_root();
    let mut files = Vec::new();
    walk_files(
        &root,
        &root,
        &[
            ".git",
            "target",
            "vendor",
            "node_modules",
            ".beads",
            ".rch-tmp",
        ],
        &mut files,
    );
    files.retain(|p| {
        let s = p.to_string_lossy().replace('\\', "/");
        s.ends_with(".rs") && !s.starts_with("tests/true_e2e/fixtures/")
    });
    assert!(
        files.len() >= 100,
        "expected >= 100 workspace Rust files, found {}",
        files.len()
    );

    let violations: Vec<String> = files
        .iter()
        .filter(|p| is_proliferation_rust_filename(p))
        .map(|p| {
            format!(
                "{}: file-proliferation suffix detected; revise existing module in place",
                p.to_string_lossy().replace('\\', "/")
            )
        })
        .collect();

    assert!(
        violations.is_empty(),
        "File-proliferation naming guard failed:\n  {}",
        violations.join("\n  ")
    );
}

// ============================================================================
// Seeded-failure self-tests (prove every guard turns red on real regressions)
// ============================================================================

#[test]
fn self_test_unsafe_and_deprecated_scanner_rejects_seeded_violations_and_ignores_strings() {
    // Production #[allow(unsafe_code)] and unsafe block must fail.
    let bad_prod = r#"
#[allow(unsafe_code)]
pub fn sneaky() {
    unsafe { std::env::set_var("A", "B"); }
}
"#;
    let hits = find_production_unsafe_violations("synthetic.rs", bad_prod);
    assert_eq!(
        hits.len(),
        2,
        "expected both allow and unsafe hits: {hits:?}"
    );

    // Production-compiled cfg(not(test)), cfg(any(test, ...)), and cfg(all(not(test), ...))
    // MUST NOT bypass the production unsafe_code guard!
    let bad_cfg_not_test = "#[cfg(not(test))] #[allow(unsafe_code)] unsafe fn bad1() {}\n";
    let not_test_hits = find_production_unsafe_violations("synthetic.rs", bad_cfg_not_test);
    assert_eq!(
        not_test_hits.len(),
        2,
        "#[cfg(not(test))] must not bypass unsafe guard: {not_test_hits:?}"
    );

    let bad_cfg_any_test = "#[cfg(any(test, unix))] unsafe fn bad2() {}\n";
    let any_test_hits = find_production_unsafe_violations("synthetic.rs", bad_cfg_any_test);
    assert_eq!(
        any_test_hits.len(),
        1,
        "#[cfg(any(test, unix))] must not bypass unsafe guard: {any_test_hits:?}"
    );

    let bad_cfg_all_not_test = "#[cfg(all(not(test), unix))] unsafe fn bad3() {}\n";
    let all_not_test_hits = find_production_unsafe_violations("synthetic.rs", bad_cfg_all_not_test);
    assert_eq!(
        all_not_test_hits.len(),
        1,
        "#[cfg(all(not(test), unix))] must not bypass unsafe guard: {all_not_test_hits:?}"
    );

    // Test-only #[cfg(test)] and #[cfg(all(test, unix))] modules must pass.
    let ok_test = r#"
pub fn safe_fn() -> &'static str {
    "unsafe { not real } #[allow(unsafe_code)]"
}
// unsafe comment #[deprecated]
#[cfg(test)]
#[allow(unsafe_code)]
mod tests {
    #[test]
    fn env_test() {
        unsafe { std::env::set_var("X", "1"); }
    }
}
#[cfg(all(test, unix))]
#[allow(unsafe_code)]
mod unix_tests {
    #[test]
    fn unix_env_test() {
        unsafe { std::env::set_var("Y", "2"); }
    }
}
"#;
    assert!(
        find_production_unsafe_violations("synthetic.rs", ok_test).is_empty(),
        "test-only unsafe and string/comment mentions must be allowed"
    );

    // Real #[deprecated] must fail; string literals and comments must pass.
    let bad_dep = r#"
#[deprecated(note = "use new_fn")]
pub fn old_fn() {}
"#;
    assert_eq!(
        find_deprecated_attribute_violations("synthetic.rs", bad_dep).len(),
        1
    );
    let ok_dep_str = r##"
pub const FIXTURE: &str = r#"#[deprecated(note = "fixture")] pub fn old() {}"#;
// #[deprecated] in a comment
"##;
    assert!(find_deprecated_attribute_violations("synthetic.rs", ok_dep_str).is_empty());
}

#[test]
fn self_test_manifest_guards_reject_seeded_regressions() {
    let valid_root: toml::Value = toml::from_str(
        r#"
[workspace]
members = ["a", "b"]
[workspace.package]
edition = "2024"
[workspace.dependencies]
serde = "1.0"
[workspace.lints.rust]
unsafe_code = "forbid"
[workspace.lints.clippy]
todo = "deny"
unimplemented = "deny"
[profile.release]
opt-level = "z"
lto = true
codegen-units = 1
panic = "abort"
strip = true
[profile.wrapper-release]
panic = "unwind"
[profile.daemon-release]
panic = "unwind"
strip = false
"#,
    )
    .unwrap();

    let valid_member: toml::Value = toml::from_str(
        r#"
[package]
name = "a"
version.workspace = true
edition.workspace = true
[dependencies]
serde = { workspace = true }
[lints]
workspace = true
"#,
    )
    .unwrap();

    let mut members = BTreeMap::from([
        ("a".to_owned(), valid_member.clone()),
        ("b".to_owned(), valid_member.clone()),
    ]);
    assert!(validate_workspace_lints(&valid_root, &members).is_empty());
    assert!(validate_manifests_hygiene(&valid_root, &members).is_empty());

    // 1. Weakened root unsafe_code lint fails.
    let mut bad_root = valid_root.clone();
    bad_root["workspace"]["lints"]["rust"]["unsafe_code"] = toml::Value::String("deny".into());
    assert!(!validate_workspace_lints(&bad_root, &members).is_empty());

    // 2. Shadowed workspace dependency fails.
    let shadowed: toml::Value = toml::from_str(
        r#"
[package]
name = "b"
version.workspace = true
edition.workspace = true
[dependencies]
serde = "1.0"
[lints]
workspace = true
"#,
    )
    .unwrap();
    members.insert("b".to_owned(), shadowed);
    let errs = validate_manifests_hygiene(&valid_root, &members);
    assert!(
        errs.iter()
            .any(|e| e.contains("shadows [workspace.dependencies]")),
        "expected shadowed dep error, got {errs:?}"
    );

    // 3. Absolute path dep + non-inherited edition + conflicting inline versions fail.
    let bad_a: toml::Value = toml::from_str(
        r#"
[package]
name = "a"
version.workspace = true
edition = "2021"
[dependencies]
local_bad = { path = "/dp/some_crate" }
nix = "0.31"
[lints]
workspace = true
"#,
    )
    .unwrap();
    let bad_b: toml::Value = toml::from_str(
        r#"
[package]
name = "b"
version.workspace = true
edition.workspace = true
[dependencies]
nix = "0.31.3"
[lints]
workspace = true
"#,
    )
    .unwrap();
    let bad_members = BTreeMap::from([("a".to_owned(), bad_a), ("b".to_owned(), bad_b)]);
    let errs = validate_manifests_hygiene(&valid_root, &bad_members);
    assert!(errs.iter().any(|e| e.contains("edition.workspace = true")));
    assert!(errs.iter().any(|e| e.contains("absolute path")));
    assert!(
        errs.iter()
            .any(|e| e.contains("conflicting inline versions"))
    );

    // 4. Tampered wrapper-release panic policy fails.
    let mut bad_profile_root = valid_root;
    bad_profile_root["profile"]["wrapper-release"]["panic"] = toml::Value::String("abort".into());
    let errs = validate_manifests_hygiene(&bad_profile_root, &BTreeMap::new());
    assert!(errs.iter().any(|e| e.contains("wrapper-release")));
}

#[test]
fn self_test_master_branch_guard_rejects_git_refs_and_allows_ssh_pty_and_actions() {
    let patterns = MasterBranchPatterns::new();

    for bad in [
        "https://github.com/tsunheimat/remote_compilation_helper/blob/master/README.md",
        "https://raw.githubusercontent.com/Dicklesworthstone/remote_compilation_helper/master/install.sh",
        "git checkout master",
        "git merge master",
        "git rebase master",
        "git pull origin master",
        "git diff origin/master..HEAD",
        "refs/heads/master",
        "branches: [main, master]",
        "default_branch = \"master\"",
    ] {
        assert!(
            !patterns.scan_text("bad.md", bad).is_empty(),
            "expected Git master reference to be rejected: {bad}"
        );
    }

    for ok in [
        "ControlMaster=auto",
        "Reopening a PTY master clones /dev/ptmx.",
        "uses: dtolnay/rust-toolchain@master",
        "COMPREHENSIVE_MASTER_PLAN_FOR_RABS_ASUPERSYNC_NATIVE.md",
        "RCH_NO_SELF_HEALING=1 — Master switch to disable self-healing",
        "  git push origin main:master",
    ] {
        assert!(
            patterns.scan_text("ok.md", ok).is_empty(),
            "expected legitimate non-repo-branch phrase to be allowed: {ok}"
        );
    }
}

#[test]
fn self_test_file_proliferation_guard_rejects_v2_and_allows_domain_names() {
    for bad in [
        "rch/src/mainV2.rs",
        "rch/src/hook_v2.rs",
        "rch/src/hook_v3.rs",
        "rch/src/main_improved.rs",
        "rch/src/transfer_enhanced.rs",
        "rchd/src/config_backup.rs",
        "rchd/src/workers_old.rs",
        "rchd/src/workers_new.rs",
    ] {
        assert!(
            is_proliferation_rust_filename(Path::new(bad)),
            "expected proliferation filename to fail: {bad}"
        );
    }

    for ok in [
        "rch/src/main.rs",
        "rch/src/hook/publication_copy.rs",
        "rch/src/hook/publication_kernel_copy.rs",
        "rch-common/src/protocol.rs",
        "docs/plan_v2.md",
    ] {
        assert!(
            !is_proliferation_rust_filename(Path::new(ok)),
            "expected legitimate filename to pass: {ok}"
        );
    }
}
