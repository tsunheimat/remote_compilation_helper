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
//! 6. **Test tempdir & cleanup hygiene:** Rejects hardcoded `/tmp` & `/var/tmp`
//!    tempdirs and direct `/tmp` filesystem/socket creation in test code (with
//!    only the 2 semantic private-mount tests in `rch/src/transfer.rs` allowed),
//!    forbids `.into_path()`, and enforces a shrink-only per-file ratchet on
//!    legacy test `.keep()` / `.disable_cleanup(true)` sites (strictly 0 on all
//!    cleaned files and any new file).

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

/// Strip `//` line comments and nested `/* ... */` block comments while
/// **preserving** string, raw-string, and char literals verbatim. Replaces each
/// stripped comment byte 1-for-1 with an ASCII space (preserving `\n`) so byte
/// offsets and line numbers remain identical to `src` and
/// `strip_rust_comments_and_literals(src)`.
fn strip_rust_comments_preserving_strings(src: &str) -> String {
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

        // Raw string literal: copy verbatim so comments inside raw strings stay intact.
        if let Some((prefix_len, hashes)) = detect_raw_string_start(bytes, i) {
            let start = i;
            i += prefix_len;
            while i < len {
                if bytes[i] == b'"'
                    && i + hashes < len
                    && bytes[i + 1..=i + hashes].iter().all(|&b| b == b'#')
                {
                    i += 1 + hashes;
                    break;
                }
                i += 1;
            }
            out.push_str(&src[start..i]);
            continue;
        }

        // Normal string literal: copy verbatim.
        if bytes[i] == b'"'
            || ((bytes[i] == b'b' || bytes[i] == b'c')
                && i + 1 < len
                && bytes[i + 1] == b'"'
                && (i == 0 || !is_ident_continue(bytes[i - 1])))
        {
            let start = i;
            if bytes[i] != b'"' {
                i += 1;
            }
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                let ch = bytes[i];
                i += 1;
                if ch == b'"' {
                    break;
                }
            }
            out.push_str(&src[start..i]);
            continue;
        }

        // Char or byte-char literal: copy verbatim.
        if let Some(span) = detect_char_literal_len(bytes, i) {
            out.push_str(&src[i..i + span]);
            i += span;
            continue;
        }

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

/// Return true if an outer `#[cfg(...)]` attribute string guarantees
/// compilation only under `test`.
fn attr_is_cfg_test_only(attr: &str) -> bool {
    let trimmed = attr.trim();
    let Some(after_hash) = trimmed.strip_prefix('#') else {
        return false;
    };
    let Some(after_bracket) = after_hash.trim_start().strip_prefix('[') else {
        return false;
    };
    let Some(after_cfg) = after_bracket.trim_start().strip_prefix("cfg") else {
        return false;
    };
    let after_cfg_ws = after_cfg.trim_start();
    if after_cfg_ws.starts_with('(')
        && let Some(inner) = extract_balanced_parens(after_cfg_ws, 0)
    {
        let after_paren = after_cfg_ws[inner.len() + 2..].trim_start();
        if after_paren.starts_with(']') && cfg_predicate_requires_test(inner) {
            return true;
        }
    }
    false
}

/// Compute a 0-indexed per-line boolean mask indicating which lines of
/// `clean_src` (output of `strip_rust_comments_and_literals`) lie inside a
/// single-line or multi-line `#[cfg(test)]` / `#[cfg(all(..., test, ...))]`
/// item/module scope.
fn cfg_test_scope_mask(clean_src: &str) -> Vec<bool> {
    let lines: Vec<&str> = clean_src.lines().collect();
    let mut mask = vec![false; lines.len()];
    let mut brace_depth: usize = 0;
    let mut test_scope_depths: Vec<usize> = Vec::new();
    let mut pending_cfg_test = false;
    let mut attr_buf: Option<(String, usize)> = None;

    for (idx, line) in lines.iter().enumerate() {
        let bytes = line.as_bytes();
        let mut i = 0usize;
        let mut line_in_test = !test_scope_depths.is_empty() || pending_cfg_test;

        while i < bytes.len() {
            if let Some((ref mut buf, ref mut bracket_depth)) = attr_buf {
                let ch = line[i..].chars().next().unwrap();
                buf.push(ch);
                match ch {
                    '[' => *bracket_depth += 1,
                    ']' => {
                        *bracket_depth = bracket_depth.saturating_sub(1);
                        if *bracket_depth == 0 {
                            let completed = std::mem::take(buf);
                            attr_buf = None;
                            if attr_is_cfg_test_only(&completed) {
                                pending_cfg_test = true;
                                line_in_test = true;
                            }
                        }
                    }
                    _ => {}
                }
                i += ch.len_utf8();
                continue;
            }

            if bytes[i] == b'#' {
                let rest = &line[i + 1..];
                let ws_len = rest.len() - rest.trim_start().len();
                if rest[ws_len..].starts_with('[') {
                    let prefix_end = i + 1 + ws_len + 1;
                    attr_buf = Some((line[i..prefix_end].to_owned(), 1));
                    i = prefix_end;
                    continue;
                }
            }

            match bytes[i] {
                b'{' => {
                    brace_depth += 1;
                    if pending_cfg_test {
                        test_scope_depths.push(brace_depth);
                        pending_cfg_test = false;
                        line_in_test = true;
                    }
                    i += 1;
                }
                b'}' => {
                    if test_scope_depths.last().copied() == Some(brace_depth) {
                        test_scope_depths.pop();
                    }
                    brace_depth = brace_depth.saturating_sub(1);
                    i += 1;
                }
                // Single-statement `#[cfg(test)] mod foo;` or `use ...;`
                b';' if pending_cfg_test => {
                    pending_cfg_test = false;
                    i += 1;
                }
                _ => {
                    let ch = line[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                }
            }
        }

        if let Some((ref mut buf, _)) = attr_buf {
            buf.push('\n');
        }
        mask[idx] = line_in_test || !test_scope_depths.is_empty() || pending_cfg_test;
    }

    mask
}

fn is_dedicated_test_file(path_label: &str) -> bool {
    path_label.starts_with("tests/")
        || path_label.contains("/tests/")
        || path_label.ends_with("/tests.rs")
        || path_label.ends_with("_tests.rs")
        || path_label.ends_with("_test.rs")
        || path_label.ends_with("/test_data.rs")
        || path_label.ends_with("/test_harness.rs")
        || path_label.ends_with("/test_util.rs")
}

fn test_code_line_mask(path_label: &str, clean_src: &str) -> Vec<bool> {
    if is_dedicated_test_file(path_label) {
        vec![true; clean_src.lines().count()]
    } else {
        cfg_test_scope_mask(clean_src)
    }
}

/// Detect any `#[allow(...unsafe_code...)]` or `unsafe` keyword outside
/// `#[cfg(test)]` items/blocks in a Rust source file.
fn find_production_unsafe_violations(path_label: &str, src: &str) -> Vec<String> {
    let clean = strip_rust_comments_and_literals(src);
    let allow_unsafe_re =
        Regex::new(r"#!?\[\s*allow\s*\([^]]*\bunsafe_code\b[^]]*\)\s*\]").unwrap();
    let unsafe_kw_re = Regex::new(r"\bunsafe\b").unwrap();
    let in_test_mask = cfg_test_scope_mask(&clean);

    let mut violations = Vec::new();
    for (idx, line) in clean.lines().enumerate() {
        let lineno = idx + 1;
        if !in_test_mask.get(idx).copied().unwrap_or(false) {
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
// 6. Test tempdir & cleanup hygiene guard (Rules 1-4)
// ============================================================================

/// Exact frozen allowlist for test-code `tempdir_in("/tmp")` calls that
/// semantically test Linux `TmpMode::PrivateMount` hiding `/tmp`.
/// Never add entries here; both tests must remain RAII (zero `.keep()`).
const HARDCODED_TMP_TEST_ALLOWLIST: &[(&str, usize)] = &[("rch/src/transfer.rs", 2)];

/// Shrink-only legacy ratchet for pre-existing test `.keep()` and
/// `.disable_cleanup(true)` sites: `(path, max_test_keep, max_test_disable_cleanup)`.
///
/// Rules:
/// - NEVER add a new file or raise any cap.
/// - All files cleaned in Phase 4 (`ssh.rs`, `jobs.rs`, `api.rs`, `source_fidelity.rs`,
///   `clean_overlay.rs`, `e2e_pipeline.rs`, `socket_startup.rs`, `worker_cache.rs`,
///   `layer0_render.rs`, `recovery.rs`, `daemon_lifecycle.rs`, `command_tests.rs`,
///   `materialization.rs`, etc.) are absent from this table -> strictly 0 allowed.
/// - Removing leaks from a listed file must lower or remove its entry in the
///   same commit (stale over-budget caps fail).
const TEST_CLEANUP_LEAK_RATCHET: &[(&str, usize, usize)] = &[
    ("rabs-asupersync/src/stream_drain.rs", 0, 2),
    ("rabs-cli/src/cargo_worker.rs", 1, 0),
    ("rabs-cli/tests/cache.rs", 1, 0),
    ("rabs-cli/tests/cargo.rs", 2, 0),
    ("rabs-sandbox/src/snapshot_capture.rs", 9, 0),
    (
        "rabs-sandbox/src/snapshot_capture/agent_state_tests.rs",
        1,
        0,
    ),
    (
        "rabs-sandbox/src/snapshot_capture/cancellation_tests.rs",
        5,
        0,
    ),
    ("rabs-sandbox/tests/agent_state_capture.rs", 1, 0),
    ("rabs-wkr/src/session/toolchain_pool/durable/tests.rs", 1, 0),
    ("rabsd/src/coord/source_delivery/preparation/cargo.rs", 1, 0),
    (
        "rabsd/src/coord/source_delivery/toolchain/tests/prefix_tests.rs",
        1,
        0,
    ),
    ("rch-common/src/job_identity.rs", 0, 15),
    ("rch-common/src/remote_compilation.rs", 1, 0),
    ("rch-common/src/ssh.rs", 5, 0),
    ("rch-common/src/stale_target_reap.rs", 11, 5),
    ("rch-common/tests/control_deadlines.rs", 1, 0),
    ("rch-common/tests/remote_process_escalation.rs", 0, 1),
    ("rch-common/tests/remote_scoped_backpressure.rs", 1, 0),
    ("rch-common/tests/remote_scoped_launch.rs", 0, 4),
    ("rch-common/tests/source_sync_excludes.rs", 1, 0),
    ("rch-common/tests/support/owned_protocol.rs", 0, 1),
    ("rch-wkr/src/disk_supervisor/ledger.rs", 1, 0),
    ("rch-wkr/src/disk_supervisor/mod.rs", 5, 0),
    ("rch-wkr/src/scoped_launch.rs", 0, 1),
    ("rch-wkr/src/source_claim_link.rs", 0, 1),
    ("rch-wkr/src/source_control.rs", 1, 0),
    ("rch-wkr/src/source_freshness.rs", 3, 0),
    ("rch-wkr/src/source_pair.rs", 1, 0),
    ("rch-wkr/src/source_release.rs", 0, 1),
    ("rch-wkr/src/source_settlement.rs", 0, 1),
    ("rch-wkr/src/source_upload.rs", 1, 0),
    ("rch-wkr/src/source_verifier.rs", 0, 1),
    ("rch-wkr/tests/control_capture.rs", 0, 1),
    ("rch-wkr/tests/cpu_admission.rs", 1, 0),
    ("rch-wkr/tests/disk_supervisor.rs", 1, 0),
    ("rch-wkr/tests/git_archive_cache.rs", 1, 0),
    ("rch-wkr/tests/native_launch_contract.rs", 0, 1),
    ("rch-wkr/tests/scoped_launch.rs", 0, 10),
    ("rch-wkr/tests/setsid.rs", 0, 2),
    ("rch-wkr/tests/source_admission.rs", 0, 1),
    ("rch-wkr/tests/source_claim_link.rs", 0, 1),
    ("rch-wkr/tests/source_control.rs", 1, 0),
    ("rch-wkr/tests/source_release.rs", 0, 1),
    ("rch-wkr/tests/source_settlement.rs", 0, 1),
    ("rch-wkr/tests/source_upload.rs", 1, 0),
    ("rch-wkr/tests/source_verifier.rs", 0, 1),
    ("rch-wkr/tests/staging_gc.rs", 1, 0),
    ("rch/src/cache_gc.rs", 1, 1),
    ("rch/src/commands/config.rs", 2, 0),
    ("rch/src/commands/config_doctor.rs", 6, 0),
    ("rch/src/commands/config_init.rs", 3, 0),
    ("rch/src/commands/shim.rs", 3, 0),
    ("rch/src/commands/status.rs", 1, 0),
    ("rch/src/config.rs", 2, 0),
    ("rch/src/guarded_exec.rs", 1, 1),
    ("rch/src/hook.rs", 0, 1),
    ("rch/src/hook/artifact_identity.rs", 2, 0),
    ("rch/src/hook/artifact_patterns.rs", 2, 0),
    ("rch/src/hook/artifact_patterns/build_system.rs", 2, 0),
    ("rch/src/hook/artifact_patterns/direct_compiler.rs", 6, 0),
    (
        "rch/src/hook/artifact_patterns/direct_compiler/go_build.rs",
        1,
        0,
    ),
    ("rch/src/hook/cargo_target_dir.rs", 5, 0),
    ("rch/src/hook/daemon_ipc.rs", 6, 0),
    ("rch/src/hook/daemon_ipc/selection_safety_tests.rs", 5, 0),
    ("rch/src/hook/dependency_closure.rs", 2, 0),
    ("rch/src/hook/go_workspace.rs", 1, 0),
    ("rch/src/hook/heartbeat_executor.rs", 1, 3),
    ("rch/src/hook/node_workspace.rs", 1, 0),
    ("rch/src/hook/progress_reporting.rs", 4, 0),
    ("rch/src/hook/publication_baseline_tests.rs", 0, 23),
    ("rch/src/hook/publication_copy.rs", 2, 2),
    ("rch/src/hook/publication_copy_io_tests.rs", 1, 1),
    ("rch/src/hook/publication_copy_range_tests.rs", 1, 1),
    ("rch/src/hook/publication_kernel_copy.rs", 0, 3),
    ("rch/src/hook/publication_runtime_tests.rs", 0, 1),
    ("rch/src/hook/rabs_recorder.rs", 1, 0),
    ("rch/src/hook/recovery_artifact_policy.rs", 1, 1),
    ("rch/src/hook/recovery_completion.rs", 0, 1),
    ("rch/src/hook/recovery_owner.rs", 2, 4),
    ("rch/src/hook/repo_updater.rs", 4, 0),
    ("rch/src/hook/repo_updater/status_probe.rs", 2, 0),
    ("rch/src/hook/retrieval_recovery.rs", 18, 14),
    ("rch/src/hook/semantic.rs", 1, 0),
    ("rch/src/hook/shared_job.rs", 2, 0),
    ("rch/src/hook/source_namespace.rs", 1, 0),
    ("rch/src/hook/staged_inventory.rs", 1, 1),
    ("rch/src/hook/tests.rs", 53, 5),
    ("rch/src/hook/transfer_orchestration.rs", 7, 4),
    ("rch/src/main.rs", 2, 0),
    ("rch/src/state/primitives.rs", 1, 8),
    ("rch/src/transfer.rs", 72, 1),
    ("rch/src/transfer/node_prepare_tests.rs", 2, 1),
    ("rch/src/transfer/retrieval_space_tests.rs", 1, 2),
    ("rch/src/transfer/source_archive/tests.rs", 1, 0),
    ("rch/src/transfer/source_archive/windows_paths.rs", 1, 0),
    ("rch/src/ui/context.rs", 1, 0),
    ("rch/tests/cli_link_policy.rs", 1, 0),
    ("rch/tests/daemon_force_stop.rs", 0, 1),
    ("rch/tests/git_archive_cache.rs", 1, 0),
    ("rch/tests/invocation_replacement.rs", 1, 0),
    ("rch/tests/node_prepare_paths.rs", 1, 0),
    ("rch/tests/source_claim_inventory.rs", 1, 0),
    ("rch/tests/source_lock_admission.rs", 0, 1),
    ("rch/tests/source_namespace_control.rs", 0, 2),
    ("rchd/src/cache_cleanup.rs", 8, 8),
    ("rchd/src/cancellation.rs", 9, 4),
    ("rchd/src/cancellation/batch.rs", 1, 0),
    ("rchd/src/cleanup.rs", 1, 0),
    ("rchd/src/lease_recovery.rs", 2, 3),
    ("rchd/src/reload.rs", 5, 0),
    ("rchd/src/self_test.rs", 1, 0),
    ("rchd/src/stale_target_reap.rs", 1, 0),
];

#[derive(Debug, Default)]
struct TestTempdirScanReport {
    keep_lines: Vec<usize>,
    disable_cleanup_lines: Vec<usize>,
    into_path_lines: Vec<usize>,
    hardcoded_tmp_tempdir_lines: Vec<usize>,
    direct_tmp_fs_violations: Vec<String>,
}

fn build_line_starts(src: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in src.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn byte_offset_to_line_idx(line_starts: &[usize], offset: usize) -> usize {
    line_starts
        .partition_point(|&start| start <= offset)
        .saturating_sub(1)
}

/// Extract the byte span `(inner_start, inner_end)` of the balanced
/// parenthesized argument list starting at `open_paren` in `clean_no_lit`
/// (which has string literals blanked so parens inside strings never confuse
/// depth tracking). Because `clean_no_lit` and `clean_with_lit` are
/// byte-aligned, the returned span slices `clean_with_lit` directly.
fn balanced_paren_span(clean_no_lit: &str, open_paren: usize) -> Option<(usize, usize)> {
    let inner = extract_balanced_parens(clean_no_lit, open_paren)?;
    Some((open_paren + 1, open_paren + 1 + inner.len()))
}

/// Return the byte slice of the first top-level comma-separated argument in
/// `clean_with_lit[inner_start..inner_end]`, finding comma depth in
/// `clean_no_lit` so commas inside string literals are ignored.
fn first_arg_slice<'a>(
    clean_no_lit: &str,
    clean_with_lit: &'a str,
    inner_start: usize,
    inner_end: usize,
) -> &'a str {
    let mut depth = 0usize;
    for (rel, b) in clean_no_lit.as_bytes()[inner_start..inner_end]
        .iter()
        .enumerate()
    {
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => return &clean_with_lit[inner_start..inner_start + rel],
            _ => {}
        }
    }
    &clean_with_lit[inner_start..inner_end]
}

struct TempdirHygienePatterns {
    keep_re: Regex,
    disable_cleanup_re: Regex,
    into_path_re: Regex,
    tempdir_call_re: Regex,
    tmp_dir_lit_re: Regex,
    tmp_only_lit_re: Regex,
    direct_fs_call_re: Regex,
    fs_write_re: Regex,
    path_new_re: Regex,
    dot_join_re: Regex,
    format_call_re: Regex,
    tmp_sock_fmt_re: Regex,
}

impl TempdirHygienePatterns {
    fn new() -> Self {
        Self {
            keep_re: Regex::new(r"\.\s*keep\s*\(\s*\)").unwrap(),
            disable_cleanup_re: Regex::new(r"\.\s*disable_cleanup\s*\(\s*true\s*\)").unwrap(),
            into_path_re: Regex::new(r"\.\s*into_path\s*\(\s*\)").unwrap(),
            tempdir_call_re: Regex::new(r"\b(?:tempdir_in|tempfile_in|new_in)\s*\(").unwrap(),
            tmp_dir_lit_re: Regex::new(r#"["'](?:/tmp|/private/tmp|/var/tmp)(?:/|["'])"#).unwrap(),
            tmp_only_lit_re: Regex::new(r#""/tmp(?:/|")"#).unwrap(),
            direct_fs_call_re: Regex::new(
                r"\b(?:UnixListener::bind|create_dir_all|create_dir|File::create)\s*\(",
            )
            .unwrap(),
            fs_write_re: Regex::new(r"\bfs::write\s*\(").unwrap(),
            path_new_re: Regex::new(r"\bPath::new\s*\(").unwrap(),
            dot_join_re: Regex::new(r"^\s*\.\s*join\s*\(").unwrap(),
            format_call_re: Regex::new(r"\bformat!\s*\(").unwrap(),
            tmp_sock_fmt_re: Regex::new(r#""/tmp/[^"]*\.sock"#).unwrap(),
        }
    }

    fn scan(&self, path_label: &str, src: &str) -> TestTempdirScanReport {
        let clean_no_lit = strip_rust_comments_and_literals(src);
        let clean_with_lit = strip_rust_comments_preserving_strings(src);
        assert_eq!(
            clean_no_lit.len(),
            clean_with_lit.len(),
            "scanner byte-alignment invariant violated on {path_label}"
        );
        let in_test = test_code_line_mask(path_label, &clean_no_lit);
        let line_starts = build_line_starts(&clean_no_lit);
        let mut report = TestTempdirScanReport::default();

        // Rules 1 & 2: `.keep()`, `.disable_cleanup(true)`, `.into_path()` in test scopes.
        for m in self.keep_re.find_iter(&clean_no_lit) {
            let line_idx = byte_offset_to_line_idx(&line_starts, m.start());
            if in_test.get(line_idx).copied().unwrap_or(false) {
                report.keep_lines.push(line_idx + 1);
            }
        }
        for m in self.disable_cleanup_re.find_iter(&clean_no_lit) {
            let line_idx = byte_offset_to_line_idx(&line_starts, m.start());
            if in_test.get(line_idx).copied().unwrap_or(false) {
                report.disable_cleanup_lines.push(line_idx + 1);
            }
        }
        for m in self.into_path_re.find_iter(&clean_no_lit) {
            let line_idx = byte_offset_to_line_idx(&line_starts, m.start());
            if in_test.get(line_idx).copied().unwrap_or(false) {
                report.into_path_lines.push(line_idx + 1);
            }
        }

        // Rule 3: Hardcoded `/tmp`, `/private/tmp`, `/var/tmp` in `tempdir_in`/`tempfile_in`/`NamedTempFile::new_in`.
        for m in self.tempdir_call_re.find_iter(&clean_no_lit) {
            let line_idx = byte_offset_to_line_idx(&line_starts, m.start());
            if !in_test.get(line_idx).copied().unwrap_or(false) {
                continue;
            }
            // Only treat `new_in` as tempfile creation when prefixed by `NamedTempFile::`.
            if m.as_str().starts_with("new_in") {
                let before = clean_no_lit[..m.start()].trim_end();
                if !before.ends_with("NamedTempFile::") {
                    continue;
                }
            }
            let open_paren = m.end() - 1;
            if let Some((start, end)) = balanced_paren_span(&clean_no_lit, open_paren) {
                let args = &clean_with_lit[start..end];
                if self.tmp_dir_lit_re.is_match(args) {
                    report.hardcoded_tmp_tempdir_lines.push(line_idx + 1);
                }
            }
        }

        // Rule 4a: `UnixListener::bind`, `create_dir`, `create_dir_all`, `File::create` with `"/tmp..."` in test code.
        for m in self.direct_fs_call_re.find_iter(&clean_no_lit) {
            let line_idx = byte_offset_to_line_idx(&line_starts, m.start());
            if !in_test.get(line_idx).copied().unwrap_or(false) {
                continue;
            }
            let open_paren = m.end() - 1;
            if let Some((start, end)) = balanced_paren_span(&clean_no_lit, open_paren) {
                let args = &clean_with_lit[start..end];
                if self.tmp_only_lit_re.is_match(args) {
                    report.direct_tmp_fs_violations.push(format!(
                        "{path_label}:{}: hardcoded `/tmp` in `{}` (use RAII `rch_common::testing::temp` helper)",
                        line_idx + 1,
                        m.as_str().trim_end_matches('(').trim()
                    ));
                }
            }
        }

        // Rule 4b: `fs::write` anchored strictly on its FIRST (path) argument so
        // writing `b"/tmp/other.sock"` or `socket_path = "/tmp/x.sock"` as content never false-positives.
        for m in self.fs_write_re.find_iter(&clean_no_lit) {
            let line_idx = byte_offset_to_line_idx(&line_starts, m.start());
            if !in_test.get(line_idx).copied().unwrap_or(false) {
                continue;
            }
            let open_paren = m.end() - 1;
            if let Some((start, end)) = balanced_paren_span(&clean_no_lit, open_paren) {
                let first_arg = first_arg_slice(&clean_no_lit, &clean_with_lit, start, end);
                if self.tmp_only_lit_re.is_match(first_arg) {
                    report.direct_tmp_fs_violations.push(format!(
                        "{path_label}:{}: hardcoded `/tmp` path in first argument of `fs::write`",
                        line_idx + 1
                    ));
                }
            }
        }

        // Rule 4c: `Path::new("/tmp").join(...)` in test code.
        for m in self.path_new_re.find_iter(&clean_no_lit) {
            let line_idx = byte_offset_to_line_idx(&line_starts, m.start());
            if !in_test.get(line_idx).copied().unwrap_or(false) {
                continue;
            }
            let open_paren = m.end() - 1;
            if let Some((start, end)) = balanced_paren_span(&clean_no_lit, open_paren) {
                let arg = clean_with_lit[start..end].trim();
                let after_close = &clean_no_lit[end + 1..];
                if arg == "\"/tmp\"" && self.dot_join_re.is_match(after_close) {
                    report.direct_tmp_fs_violations.push(format!(
                        "{path_label}:{}: hardcoded `Path::new(\"/tmp\").join(...)` in test code (use RAII tempdir helper)",
                        line_idx + 1
                    ));
                }
            }
        }

        // Rule 4d: `format!("/tmp/...sock", ...)` in test code.
        for m in self.format_call_re.find_iter(&clean_no_lit) {
            let line_idx = byte_offset_to_line_idx(&line_starts, m.start());
            if !in_test.get(line_idx).copied().unwrap_or(false) {
                continue;
            }
            let open_paren = m.end() - 1;
            if let Some((start, end)) = balanced_paren_span(&clean_no_lit, open_paren) {
                let first_arg = first_arg_slice(&clean_no_lit, &clean_with_lit, start, end);
                if self.tmp_sock_fmt_re.is_match(first_arg) {
                    report.direct_tmp_fs_violations.push(format!(
                        "{path_label}:{}: hardcoded `/tmp/...sock` in `format!` (bind inside `short_socket_tempdir`)",
                        line_idx + 1
                    ));
                }
            }
        }

        report
    }
}

fn check_report_tempdir_hygiene(
    path_label: &str,
    report: &TestTempdirScanReport,
    hardcoded_tmp_cap: usize,
    keep_cap: usize,
    disable_cleanup_cap: usize,
) -> Vec<String> {
    let mut violations = Vec::new();

    for line in &report.into_path_lines {
        violations.push(format!(
            "{path_label}:{line}: `.into_path()` forbidden in test code (use RAII `TempDir`)"
        ));
    }
    if report.hardcoded_tmp_tempdir_lines.len() > hardcoded_tmp_cap {
        violations.push(format!(
            "{path_label}: found {} hardcoded `/tmp`/`/var/tmp` tempdir calls at lines {:?}, cap is {hardcoded_tmp_cap} (use `rch_common::testing::temp` / `rabsd::test_util` RAII helpers)",
            report.hardcoded_tmp_tempdir_lines.len(),
            report.hardcoded_tmp_tempdir_lines
        ));
    }
    if report.keep_lines.len() > keep_cap {
        violations.push(format!(
            "{path_label}: found {} test `.keep()` calls at lines {:?}, ratchet cap is {keep_cap} (never add leaking test tempdirs)",
            report.keep_lines.len(),
            report.keep_lines
        ));
    }
    if report.disable_cleanup_lines.len() > disable_cleanup_cap {
        violations.push(format!(
            "{path_label}: found {} test `.disable_cleanup(true)` calls at lines {:?}, ratchet cap is {disable_cleanup_cap} (never disable test tempdir cleanup)",
            report.disable_cleanup_lines.len(),
            report.disable_cleanup_lines
        ));
    }
    violations.extend(report.direct_tmp_fs_violations.iter().cloned());
    violations
}

fn check_file_tempdir_hygiene(
    patterns: &TempdirHygienePatterns,
    path_label: &str,
    src: &str,
    hardcoded_tmp_cap: usize,
    keep_cap: usize,
    disable_cleanup_cap: usize,
) -> Vec<String> {
    let report = patterns.scan(path_label, src);
    check_report_tempdir_hygiene(
        path_label,
        &report,
        hardcoded_tmp_cap,
        keep_cap,
        disable_cleanup_cap,
    )
}

#[test]
fn test_tempdir_and_cleanup_hygiene_guard() {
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

    let tmp_caps: BTreeMap<&str, usize> = HARDCODED_TMP_TEST_ALLOWLIST.iter().copied().collect();
    let mut ratchet_caps: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for &(path, keep_cap, dc_cap) in TEST_CLEANUP_LEAK_RATCHET {
        assert!(
            ratchet_caps.insert(path, (keep_cap, dc_cap)).is_none(),
            "duplicate TEST_CLEANUP_LEAK_RATCHET entry: {path}"
        );
        assert!(
            keep_cap > 0 || dc_cap > 0,
            "zero-cap TEST_CLEANUP_LEAK_RATCHET entry must be removed: {path}"
        );
    }

    let patterns = TempdirHygienePatterns::new();
    let mut violations = Vec::new();
    let mut seen_ratchet = BTreeSet::new();
    let mut seen_tmp_allow = BTreeSet::new();

    for rel in &files {
        let label = rel.to_string_lossy().replace('\\', "/");
        if label == THIS_FILE {
            continue;
        }
        let text = fs::read_to_string(root.join(rel)).unwrap();
        let tmp_cap = tmp_caps.get(label.as_str()).copied().unwrap_or(0);
        let (keep_cap, dc_cap) = ratchet_caps.get(label.as_str()).copied().unwrap_or((0, 0));

        let report = patterns.scan(&label, &text);
        violations.extend(check_report_tempdir_hygiene(
            &label, &report, tmp_cap, keep_cap, dc_cap,
        ));

        if tmp_cap > 0 {
            seen_tmp_allow.insert(label.clone());
            if report.hardcoded_tmp_tempdir_lines.len() < tmp_cap {
                violations.push(format!(
                    "{label}: HARDCODED_TMP_TEST_ALLOWLIST cap ({tmp_cap}) exceeds observed count ({}); lower it",
                    report.hardcoded_tmp_tempdir_lines.len()
                ));
            }
        }
        if keep_cap > 0 || dc_cap > 0 {
            seen_ratchet.insert(label.clone());
            if report.keep_lines.len() < keep_cap || report.disable_cleanup_lines.len() < dc_cap {
                violations.push(format!(
                    "{label}: TEST_CLEANUP_LEAK_RATCHET cap ({keep_cap}, {dc_cap}) exceeds observed ({}, {}); lower or remove entry",
                    report.keep_lines.len(),
                    report.disable_cleanup_lines.len()
                ));
            }
        }
    }

    for &(path, _) in HARDCODED_TMP_TEST_ALLOWLIST {
        if !seen_tmp_allow.contains(path) {
            violations.push(format!(
                "{path}: stale HARDCODED_TMP_TEST_ALLOWLIST entry (file not found)"
            ));
        }
    }
    for &(path, _, _) in TEST_CLEANUP_LEAK_RATCHET {
        if !seen_ratchet.contains(path) {
            violations.push(format!(
                "{path}: stale TEST_CLEANUP_LEAK_RATCHET entry (file not found)"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Test tempdir & cleanup hygiene guard failed:\n  {}",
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

#[test]
fn self_test_tempdir_hygiene_guard_rejects_leaks_and_hardcoded_tmp() {
    let patterns = TempdirHygienePatterns::new();

    // 1. Test `.keep()`, `.into_path()`, and `.disable_cleanup(true)` must fail
    //    in both dedicated test files and single/multi-line #[cfg(test)] blocks.
    let bad_integration = r#"
#[test]
fn leaky() {
    let a = tempfile::tempdir().unwrap().keep();
    let b = tempfile::tempdir().unwrap().into_path();
    let c = tempfile::Builder::new().disable_cleanup(true).tempdir().unwrap();
}
"#;
    let errs = check_file_tempdir_hygiene(
        &patterns,
        "rch/tests/synthetic.rs",
        bad_integration,
        0,
        0,
        0,
    );
    assert!(
        errs.iter().any(|e| e.contains("`.keep()`"))
            && errs.iter().any(|e| e.contains("`.into_path()`"))
            && errs.iter().any(|e| e.contains("`.disable_cleanup(true)`")),
        "expected keep, into_path, and disable_cleanup violations: {errs:?}"
    );

    let bad_multiline_cfg = r#"
#[cfg(all(
    test,
    any(
        target_os = "linux",
        target_vendor = "apple"
    )
))]
mod tests {
    #[test]
    fn leaky_multiline() {
        let _d = tempfile::Builder::new().disable_cleanup(true).tempdir().unwrap();
    }
}
"#;
    let errs = check_file_tempdir_hygiene(
        &patterns,
        "rch-common/src/synthetic.rs",
        bad_multiline_cfg,
        0,
        0,
        0,
    );
    assert_eq!(
        errs.len(),
        1,
        "multi-line #[cfg(all(test, any(...)))] must be detected as test scope: {errs:?}"
    );

    // 2. Hardcoded `/tmp`, `/private/tmp`, `/var/tmp` in tempdir_in / tempfile_in / NamedTempFile::new_in.
    let bad_tempdir_in = r#"
#[cfg(test)]
mod tests {
    #[test]
    fn bad_dirs() {
        let _a = tempfile::tempdir_in("/tmp").unwrap();
        let _b = tempfile::Builder::new().tempdir_in(std::fs::canonicalize("/tmp").unwrap()).unwrap();
        let _c = tempfile::Builder::new().tempdir_in("/var/tmp").unwrap();
        let _d = tempfile::Builder::new().tempdir_in(if cfg!(target_os = "macos") {
            "/private/tmp"
        } else {
            "/tmp"
        }).unwrap();
        let _e = tempfile::NamedTempFile::new_in("/tmp").unwrap();
    }
}
"#;
    let report = patterns.scan("rch/src/synthetic.rs", bad_tempdir_in);
    assert_eq!(
        report.hardcoded_tmp_tempdir_lines.len(),
        5,
        "expected all 5 hardcoded tempdir_in/new_in calls caught: {report:?}"
    );

    // 3. Direct `/tmp` filesystem/socket creation (Rule 4) must fail.
    let bad_direct_fs = r#"
#[cfg(test)]
mod tests {
    #[test]
    fn bad_fs() {
        let sock = format!("/tmp/rch_test_{}.sock", std::process::id());
        let _l = UnixListener::bind("/tmp/direct.sock").unwrap();
        let _d = Path::new("/tmp").join("leak-dir");
        std::fs::create_dir_all("/tmp/direct-dir").unwrap();
        std::fs::write("/tmp/direct-file", b"hello").unwrap();
    }
}
"#;
    let report = patterns.scan("rch/src/synthetic.rs", bad_direct_fs);
    assert_eq!(
        report.direct_tmp_fs_violations.len(),
        5,
        "expected all 5 Rule 4 violations caught: {report:?}"
    );

    // 4. Legitimate patterns MUST pass with zero false positives:
    //    - production `.keep()` / `.disable_cleanup(true)` outside #[cfg(test)]
    //    - comments and string literals mentioning forbidden patterns
    //    - `fs::write(&target, b"/tmp/other.sock")` (content arg, NOT path arg!)
    //    - `PathBuf::from("/tmp/project")`, `symlink("/tmp", &link)`, `tempdir_in("/dev/shm")`
    //    - `TelemetryStorage::new_in_memory()` / non-NamedTempFile `Foo::new_in("/tmp")`
    //    - standard RAII helpers (`short_socket_tempdir`, `outside_workspace_tempdir`, `test_tempdir`)
    let ok_src = r##"
pub fn production_persist(parent: &Path) -> std::io::Result<PathBuf> {
    let dir = tempfile::Builder::new()
        .disable_cleanup(true)
        .tempdir_in(parent)?;
    Ok(dir.keep())
}

#[cfg(test)]
mod tests {
    #[test]
    fn clean_tests() {
        // tempfile::tempdir_in("/tmp").unwrap().keep();
        let snippet = r#"builder.disable_cleanup(true).tempdir_in("/tmp"); Path::new("/tmp").join("x")"#;
        let dir = rch_common::testing::short_socket_tempdir("rch-sk-");
        let _w = rch_common::testing::outside_workspace_tempdir("rch-ws-");
        let _shm = tempfile::tempdir_in("/dev/shm").unwrap();
        let _p = PathBuf::from("/tmp/project");
        let _s = std::os::unix::fs::symlink("/tmp", dir.path().join("link"));
        std::fs::write(dir.path().join("ptr"), b"/tmp/other.sock").unwrap();
        std::fs::write(dir.path().join("cfg.toml"), "[rabs]\nsocket_path = \"/tmp/x.sock\"\n").unwrap();
        assert!(snippet.contains("/tmp"));
    }
}
"##;
    let errs = check_file_tempdir_hygiene(&patterns, "rch/src/clean_synthetic.rs", ok_src, 0, 0, 0);
    assert!(
        errs.is_empty(),
        "legitimate production & test patterns must have zero false positives: {errs:?}"
    );
}
