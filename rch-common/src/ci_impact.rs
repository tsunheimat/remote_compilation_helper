#![forbid(unsafe_code)]
//! Pure-Rust, zero-dependency CI impact router, doc-contract verifier, and
//! two-pass TOCTOU-checked input-seal CAS helper.
//!
//! Designed so CI runners can compile this module directly via `rustc` in under
//! half a second before downloading any external Cargo dependencies, while the
//! workspace compiler, Clippy, and `rch-common` test suite validate it as a
//! first-class library module.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

pub const INPUT_SEAL_SCHEMA: &str = "rch-ci-input-seal/v1";
pub const CAS_MANIFEST_NAME: &str = "cas-manifest.json";
pub const CAS_MISS_EXIT_CODE: i32 = 10;

const RCH_SHIPPING_CRATES: &[&str] = &["rch", "rchd", "rch-wkr"];
const RCH_DOMAIN_CRATES: &[&str] = &["rch-common", "rch-telemetry", "rch", "rchd", "rch-wkr"];
const MACOS_EXCLUDED_CRATES: &[&str] = &["rchd"];
const LICENSE_REF: &str = "LicenseRef-MIT-OpenAI-Anthropic-Rider";

// ============================================================================
// Pure-Rust FIPS 180-4 SHA-256 (zero external crate dependencies)
// ============================================================================

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

#[derive(Clone)]
pub struct PureSha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Default for PureSha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl PureSha256 {
    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            let _ = write!(&mut out, "{word:08x}");
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let mut a = self.state[0];
        let mut b = self.state[1];
        let mut c = self.state[2];
        let mut d = self.state[3];
        let mut e = self.state[4];
        let mut f = self.state[5];
        let mut g = self.state[6];
        let mut h = self.state[7];

        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K256[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = PureSha256::new();
    hasher.update(bytes);
    hasher.finalize_hex()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileMetaSnapshot {
    len: u64,
    modified: Option<SystemTime>,
}

fn snapshot_regular_file(path: &Path) -> Result<FileMetaSnapshot, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|err| format!("CAS_STAT_FAILED {}: {err}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("CAS_SYMLINK_REJECTED {}", path.display()));
    }
    if !meta.file_type().is_file() {
        return Err(format!("CAS_NOT_REGULAR_FILE {}", path.display()));
    }
    Ok(FileMetaSnapshot {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

/// Two-pass TOCTOU-checked SHA-256 file verifier.
///
/// Rejects symlinks, verifies regular file metadata stability before, between,
/// and after two full streaming reads, and requires both digests and byte
/// counts to match before returning `(sha256_hex, size_bytes)`.
pub fn sha256_file_two_pass(path: &Path) -> Result<(String, u64), String> {
    let before = snapshot_regular_file(path)?;
    let mut buf = vec![0u8; 256 * 1024];

    let hash_once = |buf: &mut [u8]| -> Result<(String, u64), String> {
        let mut file =
            File::open(path).map_err(|err| format!("CAS_OPEN_FAILED {}: {err}", path.display()))?;
        let mut hasher = PureSha256::new();
        let mut read_total = 0u64;
        loop {
            let n = file
                .read(buf)
                .map_err(|err| format!("CAS_READ_FAILED {}: {err}", path.display()))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            read_total = read_total.saturating_add(n as u64);
        }
        Ok((hasher.finalize_hex(), read_total))
    };

    let (d1, n1) = hash_once(&mut buf)?;
    let mid = snapshot_regular_file(path)?;
    if mid != before || n1 != before.len {
        return Err(format!("CAS_BLOB_CHANGED_PASS1 {}", path.display()));
    }
    let (d2, n2) = hash_once(&mut buf)?;
    let after = snapshot_regular_file(path)?;
    if after != before || n2 != before.len || d1 != d2 {
        return Err(format!("CAS_BLOB_CHANGED_PASS2 {}", path.display()));
    }
    Ok((d2, n2))
}

// ============================================================================
// Workspace Crate Graph Parser
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct WorkspaceCrateGraph {
    /// member -> direct internal workspace dependencies
    pub forward_deps: BTreeMap<String, BTreeSet<String>>,
    /// member -> direct internal reverse dependents
    pub reverse_deps: BTreeMap<String, BTreeSet<String>>,
    /// members that expose a library target (`src/lib.rs` or `[lib]`)
    pub library_crates: BTreeSet<String>,
    /// library members that do not disable doctests (`doctest = false` under `[lib]`)
    pub doctest_crates: BTreeSet<String>,
}

impl WorkspaceCrateGraph {
    pub fn load(repo_root: &Path) -> Result<Self, String> {
        let root_toml = fs::read_to_string(repo_root.join("Cargo.toml"))
            .map_err(|err| format!("read root Cargo.toml: {err}"))?;
        let members = parse_workspace_members(&root_toml)?;
        if members.is_empty() {
            return Err("workspace members list is empty".into());
        }
        let member_set: BTreeSet<String> = members.iter().cloned().collect();
        let mut forward_deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut reverse_deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut library_crates: BTreeSet<String> = BTreeSet::new();
        let mut doctest_crates: BTreeSet<String> = BTreeSet::new();
        for m in &member_set {
            forward_deps.insert(m.clone(), BTreeSet::new());
            reverse_deps.insert(m.clone(), BTreeSet::new());
        }

        for member in &member_set {
            let manifest_path = repo_root.join(member).join("Cargo.toml");
            let text = fs::read_to_string(&manifest_path)
                .map_err(|err| format!("read {}: {err}", manifest_path.display()))?;
            if repo_root.join(member).join("src/lib.rs").is_file() || has_lib_section(&text) {
                library_crates.insert(member.clone());
            }
            if library_crates.contains(member) && !lib_disables_doctest(&text) {
                doctest_crates.insert(member.clone());
            }
            let deps = parse_internal_deps(&text, &member_set);
            for dep in deps {
                if &dep != member {
                    forward_deps
                        .entry(member.clone())
                        .or_default()
                        .insert(dep.clone());
                    reverse_deps.entry(dep).or_default().insert(member.clone());
                }
            }
        }

        Ok(Self {
            forward_deps,
            reverse_deps,
            library_crates,
            doctest_crates,
        })
    }

    pub fn members(&self) -> BTreeSet<String> {
        self.forward_deps.keys().cloned().collect()
    }

    pub fn forward_closure<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a str>,
    ) -> BTreeSet<String> {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        for root in roots {
            if self.forward_deps.contains_key(root) && visited.insert(root.to_owned()) {
                queue.push_back(root.to_owned());
            }
        }
        while let Some(cur) = queue.pop_front() {
            if let Some(children) = self.forward_deps.get(&cur) {
                for child in children {
                    if visited.insert(child.clone()) {
                        queue.push_back(child.clone());
                    }
                }
            }
        }
        visited
    }

    pub fn reverse_closure<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a str>,
    ) -> BTreeSet<String> {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        for root in roots {
            if self.reverse_deps.contains_key(root) && visited.insert(root.to_owned()) {
                queue.push_back(root.to_owned());
            }
        }
        while let Some(cur) = queue.pop_front() {
            if let Some(parents) = self.reverse_deps.get(&cur) {
                for parent in parents {
                    if visited.insert(parent.clone()) {
                        queue.push_back(parent.clone());
                    }
                }
            }
        }
        visited
    }
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if ch == '#' && !in_quotes {
            return &line[..idx];
        }
    }
    line
}

fn parse_workspace_members(root_toml: &str) -> Result<Vec<String>, String> {
    let mut in_workspace = false;
    let mut collecting = false;
    let mut bracket_buf = String::new();

    for raw in root_toml.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && !collecting {
            in_workspace = line == "[workspace]";
            continue;
        }
        if in_workspace && !collecting && line.starts_with("members") {
            if let Some((_, rhs)) = line.split_once('=') {
                collecting = true;
                bracket_buf.push_str(rhs.trim());
                if bracket_buf.contains(']') {
                    break;
                }
            }
            continue;
        }
        if collecting {
            bracket_buf.push(' ');
            bracket_buf.push_str(line);
            if line.contains(']') {
                break;
            }
        }
    }

    let start = bracket_buf
        .find('[')
        .ok_or_else(|| "missing [workspace] members array".to_owned())?;
    let end = bracket_buf
        .find(']')
        .ok_or_else(|| "unclosed [workspace] members array".to_owned())?;
    let inner = &bracket_buf[start + 1..end];
    let mut out = Vec::new();
    for item in inner.split(',') {
        let trimmed = item.trim().trim_matches('"').trim_matches('\'');
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
    }
    Ok(out)
}

fn has_lib_section(manifest_toml: &str) -> bool {
    manifest_toml
        .lines()
        .map(|raw| strip_toml_comment(raw).trim())
        .any(|line| line == "[lib]")
}

fn lib_disables_doctest(manifest_toml: &str) -> bool {
    let mut in_lib = false;
    for raw in manifest_toml.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_lib = line == "[lib]";
            continue;
        }
        if in_lib
            && let Some((lhs, rhs)) = line.split_once('=')
            && lhs.trim() == "doctest"
            && rhs.trim() == "false"
        {
            return true;
        }
    }
    false
}

fn format_package_args<'a>(crates: impl IntoIterator<Item = &'a str>) -> String {
    crates
        .into_iter()
        .map(|c| format!("-p {c}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_internal_deps(manifest_toml: &str, members: &BTreeSet<String>) -> BTreeSet<String> {
    let mut deps = BTreeSet::new();
    let mut in_dep_section = false;

    for raw in manifest_toml.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let header = &line[1..line.len() - 1];
            in_dep_section = header == "dependencies"
                || header == "dev-dependencies"
                || header == "build-dependencies"
                || header.ends_with(".dependencies")
                || header.ends_with(".dev-dependencies")
                || header.ends_with(".build-dependencies");
            if let Some((_, tail)) = header.rsplit_once("dependencies.")
                && members.contains(tail)
            {
                deps.insert(tail.to_owned());
            }
            continue;
        }
        if !in_dep_section {
            continue;
        }
        if let Some((lhs, rhs)) = line.split_once('=') {
            let key = lhs.trim().trim_matches('"');
            if members.contains(key) {
                deps.insert(key.to_owned());
            }
            if let Some(idx) = rhs.find("path")
                && let Some(after_eq) = rhs[idx..].split_once('=').map(|(_, v)| v.trim())
                && let Some(quoted) = after_eq.strip_prefix('"')
                && let Some((rel_path, _)) = quoted.split_once('"')
                && let Some(last) = rel_path.rsplit('/').next()
                && members.contains(last)
            {
                deps.insert(last.to_owned());
            }
        }
    }
    deps
}

// ============================================================================
// Fail-Closed CI Impact Routing
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactPlan {
    pub full: bool,
    pub reason: String,
    pub run_rust: bool,
    pub run_test: bool,
    pub run_e2e: bool,
    pub e2e_filter: String,
    pub run_release: bool,
    pub release_intel_macos: bool,
    pub run_dashboard: bool,
    pub run_site: bool,
    pub needs_wrapper_toolchains: bool,
    pub include_macos_x64_test: bool,
    pub include_macos_arm64_test: bool,
    pub cargo_package_args: String,
    pub cargo_doc_package_args: String,
    pub cargo_package_args_macos: String,
    pub macos_rch_cargo_args: String,
    pub macos_rabs_cargo_args: String,
    pub linux_rch_cargo_args: String,
    pub linux_rch_doc_args: String,
    pub linux_rabs_cargo_args: String,
    pub linux_rabs_doc_args: String,
    pub linux_rabs_wrapper_toolchains: bool,
    pub linux_arm64_wrapper_toolchains: bool,
    pub required_jobs: Vec<String>,
}

impl ImpactPlan {
    pub fn full_plan(
        reason: impl Into<String>,
        extended: bool,
        run_dashboard: bool,
        run_site: bool,
    ) -> Self {
        let mut required = vec![
            "impact".to_owned(),
            "check".to_owned(),
            "manifest_sync".to_owned(),
            "security".to_owned(),
            "test".to_owned(),
            "e2e".to_owned(),
            "build-release".to_owned(),
        ];
        if run_dashboard {
            required.push("dashboard".to_owned());
        }
        if run_site {
            required.push("site".to_owned());
        }
        if extended {
            required.extend([
                "docs".to_owned(),
                "benchmark".to_owned(),
                "coverage".to_owned(),
            ]);
        }
        required.sort();
        required.dedup();

        Self {
            full: true,
            reason: reason.into(),
            run_rust: true,
            run_test: true,
            run_e2e: true,
            e2e_filter: "*".into(),
            run_release: true,
            release_intel_macos: true,
            run_dashboard,
            run_site,
            needs_wrapper_toolchains: true,
            include_macos_x64_test: extended,
            include_macos_arm64_test: true,
            cargo_package_args: "--workspace".into(),
            cargo_doc_package_args: "--workspace".into(),
            cargo_package_args_macos: "--workspace --exclude rchd".into(),
            macos_rch_cargo_args: String::new(),
            macos_rabs_cargo_args: String::new(),
            linux_rch_cargo_args: String::new(),
            linux_rch_doc_args: String::new(),
            linux_rabs_cargo_args: String::new(),
            linux_rabs_doc_args: String::new(),
            linux_rabs_wrapper_toolchains: true,
            linux_arm64_wrapper_toolchains: true,
            required_jobs: required,
        }
    }

    pub fn full_plan_for_graph(
        reason: impl Into<String>,
        extended: bool,
        run_dashboard: bool,
        run_site: bool,
        graph: &WorkspaceCrateGraph,
    ) -> Self {
        let mut plan = Self::full_plan(reason, extended, run_dashboard, run_site);
        let members = graph.members();
        let rch_set: BTreeSet<&str> = RCH_DOMAIN_CRATES.iter().copied().collect();
        let macos_excluded: BTreeSet<&str> = MACOS_EXCLUDED_CRATES.iter().copied().collect();

        let rch_crates: Vec<&str> = members
            .iter()
            .map(String::as_str)
            .filter(|c| rch_set.contains(c))
            .collect();
        let rch_docs: Vec<&str> = rch_crates
            .iter()
            .copied()
            .filter(|c| graph.library_crates.contains(*c) && graph.doctest_crates.contains(*c))
            .collect();
        let rabs_crates: Vec<&str> = members
            .iter()
            .map(String::as_str)
            .filter(|c| !rch_set.contains(c))
            .collect();
        let rabs_docs: Vec<&str> = rabs_crates
            .iter()
            .copied()
            .filter(|c| graph.library_crates.contains(*c) && graph.doctest_crates.contains(*c))
            .collect();
        let macos_crates: Vec<&str> = members
            .iter()
            .map(String::as_str)
            .filter(|c| !macos_excluded.contains(c))
            .collect();
        let macos_rch_crates: Vec<&str> = rch_crates
            .iter()
            .copied()
            .filter(|c| !macos_excluded.contains(c))
            .collect();

        plan.linux_rch_cargo_args = format_package_args(rch_crates);
        plan.linux_rch_doc_args = format_package_args(rch_docs);
        plan.linux_rabs_cargo_args = format_package_args(rabs_crates);
        plan.linux_rabs_doc_args = format_package_args(rabs_docs);
        plan.cargo_package_args_macos = format_package_args(macos_crates);
        plan.macos_rch_cargo_args = format_package_args(macos_rch_crates);
        plan.macos_rabs_cargo_args = plan.linux_rabs_cargo_args.clone();
        plan
    }

    pub fn schedule_plan() -> Self {
        Self {
            full: false,
            reason: "Weekly scheduled vulnerability scan".into(),
            run_rust: false,
            run_test: false,
            run_e2e: false,
            e2e_filter: "*".into(),
            run_release: false,
            release_intel_macos: false,
            run_dashboard: false,
            run_site: false,
            needs_wrapper_toolchains: false,
            include_macos_x64_test: false,
            include_macos_arm64_test: false,
            cargo_package_args: String::new(),
            cargo_doc_package_args: String::new(),
            cargo_package_args_macos: String::new(),
            macos_rch_cargo_args: String::new(),
            macos_rabs_cargo_args: String::new(),
            linux_rch_cargo_args: String::new(),
            linux_rch_doc_args: String::new(),
            linux_rabs_cargo_args: String::new(),
            linux_rabs_doc_args: String::new(),
            linux_rabs_wrapper_toolchains: false,
            linux_arm64_wrapper_toolchains: false,
            required_jobs: vec!["security".into()],
        }
    }

    pub fn test_matrix_json(&self) -> String {
        if !self.run_test {
            return "{\"include\":[]}".into();
        }
        let mut entries = Vec::new();
        if self.linux_rch_cargo_args.is_empty() && self.linux_rabs_cargo_args.is_empty() {
            let linux_args = json_escape(&self.cargo_package_args);
            let doc_args = json_escape(&self.cargo_doc_package_args);
            let toolchains = if self.needs_wrapper_toolchains {
                "true"
            } else {
                "false"
            };
            entries.push(format!(
                "{{\"name\":\"linux-x64\",\"os\":\"ubuntu-latest\",\"cargo_args\":\"{linux_args}\",\"doc_args\":\"{doc_args}\",\"wrapper_toolchains\":\"{toolchains}\"}}"
            ));
        } else {
            if !self.linux_rch_cargo_args.is_empty() {
                let args = json_escape(&self.linux_rch_cargo_args);
                let docs = json_escape(&self.linux_rch_doc_args);
                entries.push(format!(
                    "{{\"name\":\"linux-x64-rch\",\"os\":\"ubuntu-latest\",\"cargo_args\":\"{args}\",\"doc_args\":\"{docs}\",\"wrapper_toolchains\":\"false\"}}"
                ));
            }
            if !self.linux_rabs_cargo_args.is_empty() {
                let args = json_escape(&self.linux_rabs_cargo_args);
                let docs = json_escape(&self.linux_rabs_doc_args);
                let toolchains = if self.linux_rabs_wrapper_toolchains {
                    "true"
                } else {
                    "false"
                };
                entries.push(format!(
                    "{{\"name\":\"linux-x64-rabs\",\"os\":\"ubuntu-latest\",\"cargo_args\":\"{args}\",\"doc_args\":\"{docs}\",\"wrapper_toolchains\":\"{toolchains}\"}}"
                ));
            }
        }
        if self.linux_rch_cargo_args.is_empty() && self.linux_rabs_cargo_args.is_empty() {
            let arm_args = json_escape(&self.cargo_package_args);
            let arm_toolchains = if self.linux_arm64_wrapper_toolchains {
                "true"
            } else {
                "false"
            };
            entries.push(format!(
                "{{\"name\":\"linux-arm64\",\"os\":\"ubuntu-24.04-arm\",\"cargo_args\":\"{arm_args}\",\"doc_args\":\"\",\"wrapper_toolchains\":\"{arm_toolchains}\"}}"
            ));
        } else {
            if !self.linux_rch_cargo_args.is_empty() {
                let args = json_escape(&self.linux_rch_cargo_args);
                entries.push(format!(
                    "{{\"name\":\"linux-arm64-rch\",\"os\":\"ubuntu-24.04-arm\",\"cargo_args\":\"{args}\",\"doc_args\":\"\",\"wrapper_toolchains\":\"false\"}}"
                ));
            }
            if !self.linux_rabs_cargo_args.is_empty() {
                let args = json_escape(&self.linux_rabs_cargo_args);
                let toolchains = if self.linux_rabs_wrapper_toolchains {
                    "true"
                } else {
                    "false"
                };
                entries.push(format!(
                    "{{\"name\":\"linux-arm64-rabs\",\"os\":\"ubuntu-24.04-arm\",\"cargo_args\":\"{args}\",\"doc_args\":\"\",\"wrapper_toolchains\":\"{toolchains}\"}}"
                ));
            }
        }
        if !self.cargo_package_args_macos.is_empty() {
            let mac_args = json_escape(&self.cargo_package_args_macos);
            let mac_toolchains = if self.needs_wrapper_toolchains {
                "true"
            } else {
                "false"
            };
            if self.include_macos_x64_test {
                entries.push(format!(
                    "{{\"name\":\"macos-x64\",\"os\":\"macos-15-intel\",\"cargo_args\":\"{mac_args}\",\"doc_args\":\"\",\"wrapper_toolchains\":\"{mac_toolchains}\"}}"
                ));
            }
            if self.include_macos_arm64_test {
                if self.macos_rch_cargo_args.is_empty() && self.macos_rabs_cargo_args.is_empty() {
                    entries.push(format!(
                        "{{\"name\":\"macos-arm64\",\"os\":\"macos-15\",\"cargo_args\":\"{mac_args}\",\"doc_args\":\"\",\"wrapper_toolchains\":\"{mac_toolchains}\"}}"
                    ));
                } else {
                    if !self.macos_rch_cargo_args.is_empty() {
                        let args = json_escape(&self.macos_rch_cargo_args);
                        entries.push(format!(
                            "{{\"name\":\"macos-arm64-rch\",\"os\":\"macos-15\",\"cargo_args\":\"{args}\",\"doc_args\":\"\",\"wrapper_toolchains\":\"false\"}}"
                        ));
                    }
                    if !self.macos_rabs_cargo_args.is_empty() {
                        let args = json_escape(&self.macos_rabs_cargo_args);
                        let toolchains = if self.linux_rabs_wrapper_toolchains {
                            "true"
                        } else {
                            "false"
                        };
                        entries.push(format!(
                            "{{\"name\":\"macos-arm64-rabs\",\"os\":\"macos-15\",\"cargo_args\":\"{args}\",\"doc_args\":\"\",\"wrapper_toolchains\":\"{toolchains}\"}}"
                        ));
                    }
                }
            }
        }
        format!("{{\"include\":[{}]}}", entries.join(","))
    }

    pub fn to_json(&self) -> String {
        let req: Vec<String> = self
            .required_jobs
            .iter()
            .map(|j| format!("\"{}\"", json_escape(j)))
            .collect();
        format!(
            "{{\"full\":{},\"reason\":\"{}\",\"run_rust\":{},\"run_test\":{},\"run_e2e\":{},\"e2e_filter\":\"{}\",\"run_release\":{},\"release_intel_macos\":{},\"run_dashboard\":{},\"run_site\":{},\"needs_wrapper_toolchains\":{},\"cargo_package_args\":\"{}\",\"cargo_doc_package_args\":\"{}\",\"cargo_package_args_macos\":\"{}\",\"required\":[{}]}}",
            self.full,
            json_escape(&self.reason),
            self.run_rust,
            self.run_test,
            self.run_e2e,
            json_escape(&self.e2e_filter),
            self.run_release,
            self.release_intel_macos,
            self.run_dashboard,
            self.run_site,
            self.needs_wrapper_toolchains,
            json_escape(&self.cargo_package_args),
            json_escape(&self.cargo_doc_package_args),
            json_escape(&self.cargo_package_args_macos),
            req.join(",")
        )
    }
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

pub fn is_safe_rel_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return false;
    }
    if path.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    !path
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
}

/// Non-crate documentation and baseline files compiled into Rust targets via `include_str!`.
///
/// Editing any of these files can alter compiled binary output or fail consistency tests,
/// so they must never be classified as inert documentation/metadata changes.
fn embedded_non_crate_targets(file: &str) -> &'static [&'static str] {
    match file {
        "docs/rabs-incident-runbooks.md"
        | "docs/rabs-unsafe-boundary-ledger.md"
        | "docs/rabs-trust-model-v1.md" => &["rabs-protocol"],
        "benchmarks/baselines/hetzner2-nightly-09ee43b2d.ndjson" => &["rabs-replay"],
        _ => &[],
    }
}

fn is_inert_doc_or_meta(file: &str) -> bool {
    if !embedded_non_crate_targets(file).is_empty() {
        return false;
    }
    if file.starts_with(".beads/")
        || file.starts_with("docs/")
        || file.starts_with("skills/")
        || file.starts_with("examples/")
        || file.starts_with("benchmarks/baselines/")
        || file.starts_with(".baselines/")
    {
        return true;
    }
    matches!(
        file,
        "README.md"
            | "CHANGELOG.md"
            | "AGENTS.md"
            | "AGENTS_INTRODUCTION.md"
            | "AGENT_FRIENDLINESS_REPORT.md"
            | "COMPREHENSIVE_MASTER_PLAN_FOR_RABS_ASUPERSYNC_NATIVE.md"
            | "GEMINI_INVESTIGATION_REPORT.md"
            | "PLAN_RICH_RUST_INTEGRATION.md"
            | "PLAN_TO_MAKE_REMOTE_COMPILATION_HELPER.md"
            | "RABS_BRIDGE_PLAN.md"
            | "UPGRADE_LOG.md"
            | ".codecov.yml"
            | ".gitattributes"
            | ".gitignore"
            | ".rchignore"
            | "gh_og_share_image.png"
            | "rch_diagram.webp"
            | "rch_illustration.png"
            | "rch_illustration.webp"
            | "benchmarks/GATE_LEDGER.md"
            | "benchmarks/M13_BRANCH_PING_PONG_REPORT.md"
    )
}

fn is_standalone_e2e_scenario(file: &str) -> Option<&str> {
    let name = file.strip_prefix("scripts/")?;
    if !name.contains('/')
        && name.starts_with("e2e_")
        && name.ends_with(".sh")
        && name != "e2e_test.sh"
    {
        Some(name)
    } else {
        None
    }
}

pub fn classify_changed_files(
    event_name: &str,
    extended: bool,
    files: &[String],
    graph: &WorkspaceCrateGraph,
) -> ImpactPlan {
    if event_name == "schedule" {
        return ImpactPlan::schedule_plan();
    }
    if event_name != "pull_request" {
        let has_dash = extended || files.iter().any(|f| f.starts_with("dashboard/"));
        let has_site = extended || files.iter().any(|f| f.starts_with("site/"));
        return ImpactPlan::full_plan_for_graph(
            "Non-PR event executes full workspace verification",
            extended,
            has_dash,
            has_site,
            graph,
        );
    }
    if files.is_empty() || !files.iter().all(|f| is_safe_rel_path(f)) {
        return ImpactPlan::full_plan_for_graph(
            "Missing or unsafe changed-file inventory; failing closed to full suite",
            extended,
            true,
            true,
            graph,
        );
    }

    let members = graph.members();
    let mut run_dashboard = false;
    let mut run_site = false;
    let mut full_rust = false;
    let mut packaging_sensitive = false;
    let mut direct_crates = BTreeSet::new();
    let mut e2e_scripts = BTreeSet::new();
    let mut has_non_e2e_rust_or_script = false;

    for file in files {
        if is_inert_doc_or_meta(file) {
            continue;
        }
        let embedded_targets = embedded_non_crate_targets(file);
        if !embedded_targets.is_empty() {
            has_non_e2e_rust_or_script = true;
            for target in embedded_targets {
                direct_crates.insert((*target).to_owned());
            }
            continue;
        }
        if file.starts_with("dashboard/") {
            run_dashboard = true;
            continue;
        }
        if file.starts_with("site/") {
            run_site = true;
            continue;
        }
        if let Some(script_name) = is_standalone_e2e_scenario(file) {
            e2e_scripts.insert(script_name.to_owned());
            continue;
        }
        let top = file.split('/').next().unwrap_or("");
        if members.contains(top) {
            has_non_e2e_rust_or_script = true;
            direct_crates.insert(top.to_owned());
            // Cross-crate shell and source adapters embedded via include_str!:
            // rch/src/hook/* is compiled into rch, rchd, and rch-wkr tests;
            // rchd/src/source_namespace_paths.sh is checked for parity by rch-wkr tests.
            if file.starts_with("rch/src/hook/") {
                direct_crates.insert("rchd".to_owned());
                direct_crates.insert("rch-wkr".to_owned());
            } else if file == "rchd/src/source_namespace_paths.sh" {
                direct_crates.insert("rch-wkr".to_owned());
            }
            if file.ends_with("/build.rs") || file.contains("/macos") || file.contains("/windows") {
                packaging_sensitive = true;
            }
            continue;
        }

        // Any root manifest, lockfile, toolchain, packaging, installer, shared test, or workflow change fails closed.
        has_non_e2e_rust_or_script = true;
        full_rust = true;
        if file.starts_with("packaging/")
            || file == "install.sh"
            || file.starts_with(".github/workflows/")
            || file == "Cargo.toml"
            || file == "Cargo.lock"
            || file == "rust-toolchain.toml"
        {
            packaging_sensitive = true;
        }
    }

    if full_rust {
        let mut plan = ImpactPlan::full_plan_for_graph(
            "Workspace root, workflow, or shared harness inputs changed",
            extended,
            run_dashboard,
            run_site,
            graph,
        );
        plan.release_intel_macos = packaging_sensitive;
        plan.include_macos_x64_test = extended && packaging_sensitive;
        return plan;
    }

    // Pure docs / metadata / frontend / standalone E2E scripts (zero Rust source modified).
    if !has_non_e2e_rust_or_script && direct_crates.is_empty() {
        let mut required = vec![
            "impact".to_owned(),
            "manifest_sync".to_owned(),
            "security".to_owned(),
        ];
        if run_dashboard {
            required.push("dashboard".to_owned());
        }
        if run_site {
            required.push("site".to_owned());
        }
        let run_e2e = !e2e_scripts.is_empty();
        let e2e_filter = if run_e2e {
            e2e_scripts.into_iter().collect::<Vec<_>>().join(",")
        } else {
            "*".to_owned()
        };
        if run_e2e {
            required.push("e2e".to_owned());
        }
        required.sort();
        required.dedup();

        let reason = if run_e2e {
            format!("Scoped E2E script change ({e2e_filter}); Rust crates unchanged")
        } else if run_dashboard || run_site {
            "Scoped web surface change (dashboard/site); Rust crates unchanged".to_owned()
        } else {
            "Documentation or metadata-only change; doc/license contracts verified in manifest_sync"
                .to_owned()
        };

        return ImpactPlan {
            full: false,
            reason,
            run_rust: false,
            run_test: false,
            run_e2e,
            e2e_filter,
            run_release: false,
            release_intel_macos: false,
            run_dashboard,
            run_site,
            needs_wrapper_toolchains: false,
            include_macos_x64_test: false,
            include_macos_arm64_test: false,
            cargo_package_args: String::new(),
            cargo_doc_package_args: String::new(),
            cargo_package_args_macos: String::new(),
            macos_rch_cargo_args: String::new(),
            macos_rabs_cargo_args: String::new(),
            linux_rch_cargo_args: String::new(),
            linux_rch_doc_args: String::new(),
            linux_rabs_cargo_args: String::new(),
            linux_rabs_doc_args: String::new(),
            linux_rabs_wrapper_toolchains: false,
            linux_arm64_wrapper_toolchains: false,
            required_jobs: required,
        };
    }

    // Scoped crate DAG closure!
    let impacted = graph.reverse_closure(direct_crates.iter().map(String::as_str));
    if impacted.is_empty() {
        return ImpactPlan::full_plan_for_graph(
            "Empty reverse crate closure; failing closed to full suite",
            extended,
            run_dashboard,
            run_site,
            graph,
        );
    }

    let touches_rch_shipping = RCH_SHIPPING_CRATES.iter().any(|c| impacted.contains(*c));
    let run_e2e = touches_rch_shipping || !e2e_scripts.is_empty();
    let e2e_filter = if touches_rch_shipping {
        "*".to_owned()
    } else if !e2e_scripts.is_empty() {
        e2e_scripts.into_iter().collect::<Vec<_>>().join(",")
    } else {
        "*".to_owned()
    };
    let run_release = touches_rch_shipping;
    let needs_wrapper_toolchains = impacted.contains("rabsd");

    let rch_set: BTreeSet<&str> = RCH_DOMAIN_CRATES.iter().copied().collect();
    let macos_excluded: BTreeSet<&str> = MACOS_EXCLUDED_CRATES.iter().copied().collect();

    let pkg_args = format_package_args(impacted.iter().map(String::as_str));
    let doc_args = format_package_args(
        impacted
            .iter()
            .map(String::as_str)
            .filter(|c| graph.doctest_crates.contains(*c)),
    );
    let linux_rch_cargo_args = format_package_args(
        impacted
            .iter()
            .map(String::as_str)
            .filter(|c| rch_set.contains(c)),
    );
    let linux_rch_doc_args = format_package_args(
        impacted
            .iter()
            .map(String::as_str)
            .filter(|c| rch_set.contains(c) && graph.doctest_crates.contains(*c)),
    );
    let linux_rabs_cargo_args = format_package_args(
        impacted
            .iter()
            .map(String::as_str)
            .filter(|c| !rch_set.contains(c)),
    );
    let linux_rabs_doc_args = format_package_args(
        impacted
            .iter()
            .map(String::as_str)
            .filter(|c| !rch_set.contains(c) && graph.doctest_crates.contains(*c)),
    );
    let pkg_args_macos = format_package_args(
        impacted
            .iter()
            .map(String::as_str)
            .filter(|c| !macos_excluded.contains(c)),
    );
    let macos_rch_cargo_args = format_package_args(
        impacted
            .iter()
            .map(String::as_str)
            .filter(|c| rch_set.contains(c) && !macos_excluded.contains(c)),
    );
    let macos_rabs_cargo_args = linux_rabs_cargo_args.clone();
    let include_macos_arm64_test = !pkg_args_macos.is_empty();

    let mut required = vec![
        "impact".to_owned(),
        "check".to_owned(),
        "manifest_sync".to_owned(),
        "security".to_owned(),
        "test".to_owned(),
    ];
    if run_e2e {
        required.push("e2e".to_owned());
    }
    if run_release {
        required.push("build-release".to_owned());
    }
    if run_dashboard {
        required.push("dashboard".to_owned());
    }
    if run_site {
        required.push("site".to_owned());
    }
    required.sort();
    required.dedup();

    let impacted_list = impacted.into_iter().collect::<Vec<_>>().join(", ");
    ImpactPlan {
        full: false,
        reason: format!("Scoped crate-DAG closure: [{impacted_list}]"),
        run_rust: true,
        run_test: true,
        run_e2e,
        e2e_filter,
        run_release,
        release_intel_macos: packaging_sensitive,
        run_dashboard,
        run_site,
        needs_wrapper_toolchains,
        include_macos_x64_test: extended && packaging_sensitive && !pkg_args_macos.is_empty(),
        include_macos_arm64_test,
        cargo_package_args: pkg_args,
        cargo_doc_package_args: doc_args,
        cargo_package_args_macos: pkg_args_macos,
        macos_rch_cargo_args,
        macos_rabs_cargo_args,
        linux_rch_cargo_args,
        linux_rch_doc_args,
        linux_rabs_cargo_args,
        linux_rabs_doc_args,
        linux_rabs_wrapper_toolchains: needs_wrapper_toolchains,
        linux_arm64_wrapper_toolchains: needs_wrapper_toolchains,
        required_jobs: required,
    }
}

// ============================================================================
// Git Diff & Event Reader (Fail-Closed)
// ============================================================================

fn is_sha40(value: &str) -> bool {
    value.len() == 40
        && value.bytes().all(|b| b.is_ascii_hexdigit())
        && !value.bytes().all(|b| b == b'0')
}

fn run_git(repo_root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .map_err(|err| format!("git {args:?} spawn failed: {err}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {args:?} exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

fn parse_raw_nul_diff(raw: &[u8]) -> Result<Vec<String>, String> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    if raw.last() != Some(&0u8) {
        return Err("incomplete git diff --raw -z output".into());
    }
    let fields: Vec<&str> = raw[..raw.len() - 1]
        .split(|b| *b == 0)
        .map(|slice| {
            std::str::from_utf8(slice).map_err(|_| "non-UTF-8 path in git diff".to_owned())
        })
        .collect::<Result<_, _>>()?;
    if !fields.len().is_multiple_of(2) {
        return Err("unpaired metadata/path fields in git diff --raw -z".into());
    }
    let mut files = Vec::with_capacity(fields.len() / 2);
    for [meta, path] in fields.as_chunks::<2>().0 {
        if !meta.starts_with(':') || meta.contains(" 160000 ") {
            return Err(format!("unsupported git tree entry mode in diff: {meta}"));
        }
        if !is_safe_rel_path(path) {
            return Err(format!("unsafe relative path in diff: {path}"));
        }
        files.push((*path).to_owned());
    }
    Ok(files)
}

/// Minimal structural JSON string lookup for `"pull_request": { "base": { "sha": "..." } }`
/// and top-level `"before": "..."`, `"after": "..."` in GitHub event payloads.
pub fn extract_event_shas(event_json: &str, event_name: &str) -> Option<(String, String)> {
    if event_name == "pull_request" {
        let pr_pos = event_json.find("\"pull_request\"")?;
        let pr_tail = &event_json[pr_pos..];
        let base_sha = extract_nested_sha(pr_tail, "\"base\"")?;
        let head_sha = extract_nested_sha(pr_tail, "\"head\"")?;
        if is_sha40(&base_sha) && is_sha40(&head_sha) {
            return Some((base_sha, head_sha));
        }
        None
    } else if event_name == "push" {
        let before = extract_key_string(event_json, "\"before\"")?;
        let after = extract_key_string(event_json, "\"after\"")?;
        if is_sha40(&before) && is_sha40(&after) {
            return Some((before, after));
        }
        None
    } else {
        None
    }
}

fn extract_nested_sha(scope: &str, obj_key: &str) -> Option<String> {
    let pos = scope.find(obj_key)?;
    let tail = &scope[pos + obj_key.len()..];
    let brace = tail.find('{')?;
    extract_key_string(&tail[brace..], "\"sha\"")
}

fn extract_key_string(scope: &str, key: &str) -> Option<String> {
    let mut search = scope;
    while let Some(pos) = search.find(key) {
        let after_key = search[pos + key.len()..].trim_start();
        if let Some(after_colon) = after_key.strip_prefix(':') {
            let val = after_colon.trim_start();
            if let Some(quoted) = val.strip_prefix('"')
                && let Some((content, _)) = quoted.split_once('"')
            {
                return Some(content.to_owned());
            }
        }
        search = &search[pos + key.len()..];
    }
    None
}

pub fn compute_live_impact_plan(
    repo_root: &Path,
    event_name: &str,
    extended: bool,
    explicit_base: Option<&str>,
    explicit_head: Option<&str>,
) -> ImpactPlan {
    if event_name == "schedule" {
        return ImpactPlan::schedule_plan();
    }
    let graph = match WorkspaceCrateGraph::load(repo_root) {
        Ok(g) => g,
        Err(err) => {
            return ImpactPlan::full_plan(
                format!("Workspace manifest graph unavailable ({err}); failing closed"),
                extended,
                true,
                true,
            );
        }
    };

    let shas = if let (Some(b), Some(h)) = (explicit_base, explicit_head) {
        Some((b.to_owned(), h.to_owned()))
    } else if let Ok(event_path) = env::var("GITHUB_EVENT_PATH")
        && let Ok(payload) = fs::read_to_string(event_path)
    {
        extract_event_shas(&payload, event_name)
    } else {
        None
    };

    let Some((base_sha, head_sha)) = shas else {
        return classify_changed_files(event_name, extended, &[], &graph);
    };
    if !is_sha40(&base_sha) || !is_sha40(&head_sha) {
        return ImpactPlan::full_plan(
            "Invalid commit SHA identity; failing closed",
            extended,
            true,
            true,
        );
    }

    let tested = match run_git(repo_root, &["rev-parse", "HEAD"]) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_owned(),
        Err(_) => {
            return ImpactPlan::full_plan(
                "Unable to verify HEAD commit; failing closed",
                extended,
                true,
                true,
            );
        }
    };
    if !is_sha40(&tested) {
        return ImpactPlan::full_plan("Invalid HEAD SHA; failing closed", extended, true, true);
    }
    if run_git(
        repo_root,
        &["merge-base", "--is-ancestor", &base_sha, &tested],
    )
    .is_err()
        || run_git(
            repo_root,
            &["merge-base", "--is-ancestor", &head_sha, &tested],
        )
        .is_err()
    {
        return ImpactPlan::full_plan(
            "Shallow or non-linear history (merge-base verification failed); failing closed",
            extended,
            true,
            true,
        );
    }

    let raw = match run_git(
        repo_root,
        &[
            "diff",
            "--raw",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--ignore-submodules=none",
            "-z",
            &base_sha,
            &tested,
            "--",
        ],
    ) {
        Ok(bytes) => bytes,
        Err(_) => {
            return ImpactPlan::full_plan(
                "Git diff execution failed; failing closed",
                extended,
                true,
                true,
            );
        }
    };

    match parse_raw_nul_diff(&raw) {
        Ok(files) => classify_changed_files(event_name, extended, &files, &graph),
        Err(_) => ImpactPlan::full_plan(
            "Git diff parsing rejected unsafe or incomplete entries; failing closed",
            extended,
            true,
            true,
        ),
    }
}

// ============================================================================
// Docs & License Fast-Path Contract Verifier (Zero Gate Weakening)
// ============================================================================

pub fn verify_docs_and_license_contracts(repo_root: &Path) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();

    let read = |rel: &str, errors: &mut Vec<String>| -> Option<String> {
        fs::read_to_string(repo_root.join(rel))
            .map_err(|err| errors.push(format!("missing or unreadable {rel}: {err}")))
            .ok()
    };

    if let Some(cargo_toml) = read("Cargo.toml", &mut errors) {
        if !cargo_toml.contains(&format!("license = \"{LICENSE_REF}\"")) {
            errors.push(format!(
                "Cargo.toml must declare license = \"{LICENSE_REF}\""
            ));
        }
        if cargo_toml.contains("license = \"MIT\"") {
            errors.push("Cargo.toml must not declare plain MIT license".into());
        }
    }

    if let Some(license) = read("LICENSE", &mut errors) {
        if !license
            .lines()
            .next()
            .is_some_and(|first| first.contains("MIT License (with OpenAI/Anthropic Rider)"))
        {
            errors.push("LICENSE first line must name the OpenAI/Anthropic Rider".into());
        }
        if !license.contains("ADDITIONAL RIDER / RESTRICTION (OpenAI / Anthropic)") {
            errors.push("LICENSE must contain the ADDITIONAL RIDER / RESTRICTION section".into());
        }
    }

    if let Some(readme) = read("README.md", &mut errors) {
        let required_curl = "curl -fsSL -A 'remote_compilation_helper-installer' \"https://raw.githubusercontent.com/tsunheimat/remote_compilation_helper/main/install.sh\" | bash -s -- --easy-mode";
        if !readme.contains(required_curl) {
            errors.push("README.md missing canonical fork quick-install curl command".into());
        }
        if !readme.contains("rch_diagram.webp") {
            errors.push("README.md missing rch_diagram.webp reference".into());
        }
        if readme.contains("https://raw.githubusercontent.com/Dicklesworthstone/remote_compilation_helper/main/install.sh") {
            errors.push("README.md must not point to upstream install.sh".into());
        }
        if readme.contains("opensource.org/licenses/MIT")
            || readme.contains("badge/License-MIT-yellow")
        {
            errors.push("README.md must not claim plain OSI MIT".into());
        }
        if !readme.contains("OpenAI/Anthropic") || !readme.contains(LICENSE_REF) {
            errors.push(format!(
                "README.md must disclose OpenAI/Anthropic rider and {LICENSE_REF}"
            ));
        }
    }

    if let Some(installer) = read("install.sh", &mut errors)
        && (installer.contains("SPDX-License-Identifier: MIT")
            || installer.contains("Licensed under the MIT License"))
    {
        errors.push("install.sh must not claim plain MIT".into());
    }

    if let Some(dash_pkg) = read("dashboard/package.json", &mut errors)
        && dash_pkg.contains("\"license\": \"MIT\"")
    {
        errors.push("dashboard/package.json must not declare plain MIT".into());
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

// ============================================================================
// Input-Seal & Two-Pass Read-Only Binary CAS
// ============================================================================

fn collect_seal_files(
    root: &Path,
    rel_dir: &Path,
    out: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let abs = root.join(rel_dir);
    let meta = match fs::symlink_metadata(&abs) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("stat {}: {err}", abs.display())),
    };
    if meta.file_type().is_symlink() {
        return Err(format!(
            "symlink forbidden in input-seal closure: {}",
            rel_dir.display()
        ));
    }
    if meta.is_file() {
        let norm = normalize_rel_path(rel_dir)?;
        let (digest, _) = sha256_file_two_pass(&abs)?;
        out.insert(norm, digest);
        return Ok(());
    }
    if meta.is_dir() {
        let mut entries: Vec<_> = fs::read_dir(&abs)
            .map_err(|err| format!("readdir {}: {err}", abs.display()))?
            .collect::<Result<_, _>>()
            .map_err(|err| format!("readdir entry {}: {err}", abs.display()))?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let name_str = name
                .to_str()
                .ok_or_else(|| "non-UTF-8 filename in seal tree".to_owned())?;
            if name_str == "target"
                || name_str == "node_modules"
                || name_str.starts_with(".rch-tmp")
            {
                continue;
            }
            collect_seal_files(root, &rel_dir.join(name_str), out)?;
        }
    }
    Ok(())
}

fn normalize_rel_path(path: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| "non-UTF-8 path segment".to_owned())?;
                parts.push(s);
            }
            _ => {
                return Err(format!(
                    "non-normal relative path in seal: {}",
                    path.display()
                ));
            }
        }
    }
    let joined = parts.join("/");
    if !is_safe_rel_path(&joined) {
        return Err(format!("unsafe relative path in seal: {joined}"));
    }
    Ok(joined)
}

pub fn compute_crate_closure_seal(
    repo_root: &Path,
    lane: &str,
    target_triple: &str,
    profile: &str,
    rustc_identity: &str,
    commit_stamp: Option<&str>,
    root_crates: &[&str],
) -> Result<String, String> {
    let graph = WorkspaceCrateGraph::load(repo_root)?;
    let closure = graph.forward_closure(root_crates.iter().copied());
    if closure.is_empty() {
        return Err(format!("empty forward crate closure for {root_crates:?}"));
    }

    let mut files = BTreeMap::new();
    for root_file in [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        ".cargo/config.toml",
        ".github/rch-minisign.pub",
    ] {
        collect_seal_files(repo_root, Path::new(root_file), &mut files)?;
    }
    for krate in &closure {
        let base = Path::new(krate);
        collect_seal_files(repo_root, &base.join("Cargo.toml"), &mut files)?;
        collect_seal_files(repo_root, &base.join("build.rs"), &mut files)?;
        collect_seal_files(repo_root, &base.join("src"), &mut files)?;
        if krate == "rabs-cas" {
            collect_seal_files(repo_root, Path::new("vendor/fsqlite"), &mut files)?;
        }
        if krate == "rabs-protocol" {
            for embedded in [
                "rabs-protocol/rabs-incident-runbooks.md",
                "docs/rabs-incident-runbooks.md",
                "docs/rabs-unsafe-boundary-ledger.md",
                "docs/rabs-trust-model-v1.md",
            ] {
                collect_seal_files(repo_root, Path::new(embedded), &mut files)?;
            }
        }
        if krate == "rabs-replay" {
            collect_seal_files(
                repo_root,
                Path::new("benchmarks/baselines/hetzner2-nightly-09ee43b2d.ndjson"),
                &mut files,
            )?;
        }
        if matches!(krate.as_str(), "rch-common" | "rch" | "rchd") {
            collect_seal_files(repo_root, Path::new("tests/goldens/ft_4tp7g"), &mut files)?;
        }
    }
    // Cross-crate shell helpers referenced via include_str!
    if closure.contains("rchd") || closure.contains("rch-wkr") {
        collect_seal_files(repo_root, Path::new("rch/src/hook"), &mut files)?;
    }
    if closure.contains("rch-wkr") {
        collect_seal_files(
            repo_root,
            Path::new("rchd/src/source_namespace_paths.sh"),
            &mut files,
        )?;
    }

    let mut canonical = String::new();
    let _ = writeln!(&mut canonical, "schema={INPUT_SEAL_SCHEMA}");
    let _ = writeln!(&mut canonical, "lane={lane}");
    let _ = writeln!(&mut canonical, "target={target_triple}");
    let _ = writeln!(&mut canonical, "profile={profile}");
    let _ = writeln!(
        &mut canonical,
        "rustc={}",
        sha256_hex(rustc_identity.trim().as_bytes())
    );
    if let Some(commit) = commit_stamp.filter(|s| !s.is_empty()) {
        let _ = writeln!(&mut canonical, "commit={commit}");
    }
    for (rel, digest) in &files {
        let _ = writeln!(&mut canonical, "file:{rel}={digest}");
    }
    Ok(sha256_hex(canonical.as_bytes()))
}

pub fn cas_pack(seal: &str, archive: &Path, binaries: &[(String, PathBuf)]) -> Result<(), String> {
    if seal.len() != 64 || !seal.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("CAS_SEAL_INVALID".into());
    }
    if binaries.is_empty() {
        return Err("CAS_EMPTY_BINARIES".into());
    }
    let stage_parent = archive.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(stage_parent)
        .map_err(|err| format!("create archive parent {}: {err}", stage_parent.display()))?;
    let stage_dir = stage_parent.join(format!(
        ".rch-cas-pack-{}-{}",
        std::process::id(),
        &seal[..12]
    ));
    if stage_dir.exists() {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    fs::create_dir(&stage_dir)
        .map_err(|err| format!("create staging dir {}: {err}", stage_dir.display()))?;

    let result = (|| -> Result<(), String> {
        let mut manifest_lines = Vec::new();
        manifest_lines.push("version=1".to_owned());
        manifest_lines.push(format!("seal={seal}"));
        let mut tar_members = vec![CAS_MANIFEST_NAME.to_owned()];

        for (name, src_path) in binaries {
            if !is_safe_rel_path(name) || name.contains('/') || name == CAS_MANIFEST_NAME {
                return Err(format!("CAS_INVALID_MEMBER_NAME {name}"));
            }
            let (digest, size) = sha256_file_two_pass(src_path)?;
            let staged_file = stage_dir.join(name);
            fs::copy(src_path, &staged_file).map_err(|err| {
                format!(
                    "copy {} -> {}: {err}",
                    src_path.display(),
                    staged_file.display()
                )
            })?;
            let (copied_digest, copied_size) = sha256_file_two_pass(&staged_file)?;
            if copied_digest != digest || copied_size != size {
                return Err(format!("CAS_STAGE_MUTATED {name}"));
            }
            manifest_lines.push(format!("member:{name}={digest}:{size}"));
            tar_members.push(name.clone());
        }

        let manifest_path = stage_dir.join(CAS_MANIFEST_NAME);
        fs::write(&manifest_path, manifest_lines.join("\n") + "\n")
            .map_err(|err| format!("write {}: {err}", manifest_path.display()))?;

        let tmp_archive = stage_parent.join(format!(
            ".rch-cas-tmp-{}-{}.tar.gz",
            std::process::id(),
            &seal[..12]
        ));
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&tmp_archive)
            .arg("-C")
            .arg(&stage_dir)
            .args(&tar_members)
            .status()
            .map_err(|err| format!("spawn tar pack: {err}"))?;
        if !status.success() {
            return Err(format!("tar pack exited {status}"));
        }
        let _ = sha256_file_two_pass(&tmp_archive)?;
        fs::rename(&tmp_archive, archive)
            .map_err(|err| format!("rename archive {}: {err}", archive.display()))?;
        Ok(())
    })();

    let _ = fs::remove_dir_all(&stage_dir);
    result
}

/// Restores and verifies a read-only CAS binary bundle.
///
/// Returns `Ok(false)` when `archive` does not exist (clean CAS miss),
/// `Ok(true)` when every expected member passed two-pass SHA-256 and seal
/// verification and was atomically installed into `out_dir`, or `Err(...)` on
/// any tampering, symlink, size, or digest violation (fail-closed).
pub fn cas_restore(
    expected_seal: &str,
    archive: &Path,
    out_dir: &Path,
    expected_members: &[String],
) -> Result<bool, String> {
    if expected_seal.len() != 64 || !expected_seal.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("CAS_SEAL_INVALID".into());
    }
    if expected_members.is_empty() {
        return Err("CAS_EMPTY_EXPECTED_MEMBERS".into());
    }
    match fs::symlink_metadata(archive) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("CAS_ARCHIVE_STAT_FAILED: {err}")),
    }

    // Two-pass TOCTOU check on the archive itself before unpacking.
    let _ = sha256_file_two_pass(archive)?;
    fs::create_dir_all(out_dir)
        .map_err(|err| format!("create output dir {}: {err}", out_dir.display()))?;
    if fs::symlink_metadata(out_dir)
        .map_err(|err| format!("stat {}: {err}", out_dir.display()))?
        .file_type()
        .is_symlink()
    {
        return Err("CAS_OUT_DIR_SYMLINK_REJECTED".into());
    }

    let unpack_dir = out_dir.join(format!(
        ".rch-cas-unpack-{}-{}",
        std::process::id(),
        &expected_seal[..12]
    ));
    if unpack_dir.exists() {
        let _ = fs::remove_dir_all(&unpack_dir);
    }
    fs::create_dir(&unpack_dir)
        .map_err(|err| format!("create unpack dir {}: {err}", unpack_dir.display()))?;

    let result = (|| -> Result<bool, String> {
        let status = Command::new("tar")
            .arg("-xzf")
            .arg(archive)
            .arg("-C")
            .arg(&unpack_dir)
            .status()
            .map_err(|err| format!("spawn tar unpack: {err}"))?;
        if !status.success() {
            return Err(format!("CAS_TAR_UNPACK_FAILED: {status}"));
        }

        let manifest_path = unpack_dir.join(CAS_MANIFEST_NAME);
        let _ = sha256_file_two_pass(&manifest_path)?;
        let manifest_text =
            fs::read_to_string(&manifest_path).map_err(|err| format!("read manifest: {err}"))?;

        let mut version_ok = false;
        let mut seal_ok = false;
        let mut recorded: BTreeMap<String, (String, u64)> = BTreeMap::new();
        for line in manifest_text.lines() {
            if line == "version=1" {
                version_ok = true;
            } else if let Some(s) = line.strip_prefix("seal=") {
                seal_ok = s == expected_seal;
            } else if let Some(rest) = line.strip_prefix("member:")
                && let Some((name, spec)) = rest.split_once('=')
                && let Some((digest, size_str)) = spec.split_once(':')
                && let Ok(size) = size_str.parse::<u64>()
            {
                recorded.insert(name.to_owned(), (digest.to_owned(), size));
            } else if !line.trim().is_empty() {
                return Err(format!("CAS_MANIFEST_MALFORMED_LINE: {line}"));
            }
        }
        if !version_ok || !seal_ok {
            return Err("CAS_MANIFEST_SEAL_MISMATCH".into());
        }

        let expected_set: BTreeSet<String> = expected_members.iter().cloned().collect();
        let recorded_set: BTreeSet<String> = recorded.keys().cloned().collect();
        if expected_set != recorded_set {
            return Err(format!(
                "CAS_MEMBER_SET_MISMATCH expected={expected_set:?} actual={recorded_set:?}"
            ));
        }

        for name in &expected_set {
            let (exp_digest, exp_size) = &recorded[name];
            let member_path = unpack_dir.join(name);
            let (act_digest, act_size) = sha256_file_two_pass(&member_path)?;
            if &act_digest != exp_digest || &act_size != exp_size || act_size == 0 {
                return Err(format!("CAS_MEMBER_DIGEST_MISMATCH {name}"));
            }
            set_executable_permissions(&member_path)?;
            let dest = out_dir.join(name);
            if let Ok(dest_meta) = fs::symlink_metadata(&dest)
                && dest_meta.file_type().is_symlink()
            {
                return Err(format!("CAS_DEST_SYMLINK_REJECTED {}", dest.display()));
            }
            fs::rename(&member_path, &dest)
                .map_err(|err| format!("CAS_ATOMIC_INSTALL_FAILED {}: {err}", dest.display()))?;
            let (final_digest, final_size) = sha256_file_two_pass(&dest)?;
            if &final_digest != exp_digest || &final_size != exp_size {
                return Err(format!("CAS_INSTALLED_BYTES_CHANGED {name}"));
            }
        }
        Ok(true)
    })();

    let _ = fs::remove_dir_all(&unpack_dir);
    result
}

#[cfg(unix)]
fn set_executable_permissions(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("chmod 0755 {}: {err}", path.display()))
}

#[cfg(not(unix))]
fn set_executable_permissions(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| format!("open {}: {err}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|err| format!("chmod 0600 {}: {err}", path.display()))?;
    file.write_all(bytes)
        .map_err(|err| format!("write {}: {err}", path.display()))
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    fs::write(path, bytes).map_err(|err| format!("write {}: {err}", path.display()))
}

/// Writes a private `rabs.test-binaries` v1 JSON manifest binding `rabs-wrap`
/// and `rabsd` by canonical path, two-pass SHA-256 digest, and byte length.
pub fn write_rabs_test_manifest(
    workspace_root: &Path,
    out_path: &Path,
    rabs_wrap_path: &Path,
    rabsd_path: &Path,
) -> Result<(), String> {
    let ws = workspace_root.canonicalize().map_err(|err| {
        format!(
            "canonicalize workspace_root {}: {err}",
            workspace_root.display()
        )
    })?;
    let resolve = |p: &Path| -> Result<PathBuf, String> {
        let joined = if p.is_absolute() {
            p.to_path_buf()
        } else {
            ws.join(p)
        };
        joined
            .canonicalize()
            .map_err(|err| format!("canonicalize {}: {err}", joined.display()))
    };
    let wrap = resolve(rabs_wrap_path)?;
    let daemon = resolve(rabsd_path)?;
    let (wrap_sha, wrap_size) = sha256_file_two_pass(&wrap)?;
    let (daemon_sha, daemon_size) = sha256_file_two_pass(&daemon)?;

    let ws_str = ws
        .to_str()
        .ok_or_else(|| "non-UTF-8 workspace_root".to_owned())?;
    let wrap_str = wrap
        .to_str()
        .ok_or_else(|| "non-UTF-8 rabs-wrap path".to_owned())?;
    let daemon_str = daemon
        .to_str()
        .ok_or_else(|| "non-UTF-8 rabsd path".to_owned())?;

    let payload = format!(
        "{{\"schema\":\"rabs.test-binaries\",\"version\":1,\"workspace_root\":\"{}\",\"rabs-wrap\":{{\"path\":\"{}\",\"sha256\":\"{}\",\"size\":{}}},\"rabsd\":{{\"path\":\"{}\",\"sha256\":\"{}\",\"size\":{}}}}}\n",
        json_escape(ws_str),
        json_escape(wrap_str),
        wrap_sha,
        wrap_size,
        json_escape(daemon_str),
        daemon_sha,
        daemon_size,
    );

    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|err| format!("create manifest parent {}: {err}", parent.display()))?;
    }
    write_private_file(out_path, payload.as_bytes())
}

// ============================================================================
// Standalone CLI Entrypoint (`cli_main`)
// ============================================================================

pub fn cli_main<I>(args: I) -> i32
where
    I: IntoIterator<Item = String>,
{
    let argv: Vec<String> = args.into_iter().collect();
    let Some(cmd) = argv.first().map(String::as_str) else {
        eprintln!(
            "Usage: rch-ci <impact|verify-docs-contracts|seal|cas-pack|cas-restore|test-manifest> [options]"
        );
        return 2;
    };
    match cmd {
        "impact" => cli_impact(&argv[1..]),
        "verify-docs-contracts" => cli_verify_docs(&argv[1..]),
        "seal" => cli_seal(&argv[1..]),
        "cas-pack" => cli_cas_pack(&argv[1..]),
        "cas-restore" => cli_cas_restore(&argv[1..]),
        "test-manifest" => cli_test_manifest(&argv[1..]),
        other => {
            eprintln!("rch-ci: unknown subcommand: {other}");
            2
        }
    }
}

fn cli_impact(args: &[String]) -> i32 {
    let mut repo_root = PathBuf::from(".");
    let mut event_name = env::var("GITHUB_EVENT_NAME").unwrap_or_else(|_| "push".into());
    let mut extended = env::var("EXTENDED").is_ok_and(|v| v == "true");
    let mut base: Option<String> = None;
    let mut head: Option<String> = None;
    let mut github_output = env::var("GITHUB_OUTPUT").ok().map(PathBuf::from);
    let mut step_summary = env::var("GITHUB_STEP_SUMMARY").ok().map(PathBuf::from);

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo-root" if i + 1 < args.len() => {
                repo_root = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--event" if i + 1 < args.len() => {
                event_name.clone_from(&args[i + 1]);
                i += 2;
            }
            "--extended" if i + 1 < args.len() => {
                extended = args[i + 1] == "true" || args[i + 1] == "1";
                i += 2;
            }
            "--base" if i + 1 < args.len() => {
                base = Some(args[i + 1].clone());
                i += 2;
            }
            "--head" if i + 1 < args.len() => {
                head = Some(args[i + 1].clone());
                i += 2;
            }
            "--github-output" if i + 1 < args.len() => {
                github_output = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--step-summary" if i + 1 < args.len() => {
                step_summary = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            other => {
                eprintln!("rch-ci impact: unknown argument: {other}");
                return 2;
            }
        }
    }

    let plan = compute_live_impact_plan(
        &repo_root,
        &event_name,
        extended,
        base.as_deref(),
        head.as_deref(),
    );
    let plan_json = plan.to_json();
    let matrix_json = plan.test_matrix_json();

    if let Some(out_path) = github_output {
        let mut lines = String::new();
        let _ = writeln!(&mut lines, "plan_json={plan_json}");
        let _ = writeln!(&mut lines, "full={}", plan.full);
        let _ = writeln!(&mut lines, "run_rust={}", plan.run_rust);
        let _ = writeln!(&mut lines, "run_test={}", plan.run_test);
        let _ = writeln!(&mut lines, "run_e2e={}", plan.run_e2e);
        let _ = writeln!(&mut lines, "e2e_filter={}", plan.e2e_filter);
        let _ = writeln!(&mut lines, "run_release={}", plan.run_release);
        let _ = writeln!(
            &mut lines,
            "release_intel_macos={}",
            plan.release_intel_macos
        );
        let _ = writeln!(&mut lines, "run_dashboard={}", plan.run_dashboard);
        let _ = writeln!(&mut lines, "run_site={}", plan.run_site);
        let _ = writeln!(
            &mut lines,
            "needs_wrapper_toolchains={}",
            plan.needs_wrapper_toolchains
        );
        let _ = writeln!(&mut lines, "cargo_package_args={}", plan.cargo_package_args);
        let _ = writeln!(
            &mut lines,
            "cargo_doc_package_args={}",
            plan.cargo_doc_package_args
        );
        let _ = writeln!(
            &mut lines,
            "cargo_package_args_macos={}",
            plan.cargo_package_args_macos
        );
        let _ = writeln!(&mut lines, "test_matrix={matrix_json}");
        if let Err(err) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&out_path)
            .and_then(|mut f| f.write_all(lines.as_bytes()))
        {
            eprintln!(
                "rch-ci impact: failed writing {}: {err}",
                out_path.display()
            );
            return 1;
        }
    }

    if let Some(summary_path) = step_summary {
        let summary = format!(
            "### RCH CI Impact Routing Plan\n\n- **Reason**: {}\n- **Full suite**: `{}`\n- **Required jobs**: `{}`\n- **Test packages**: `{}`\n- **E2E filter**: `{}`\n",
            plan.reason,
            plan.full,
            plan.required_jobs.join(", "),
            if plan.cargo_package_args.is_empty() {
                "(none)"
            } else {
                &plan.cargo_package_args
            },
            plan.e2e_filter
        );
        let _ = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(summary_path)
            .and_then(|mut f| f.write_all(summary.as_bytes()));
    }

    println!("{plan_json}");
    0
}

fn cli_verify_docs(args: &[String]) -> i32 {
    let mut repo_root = PathBuf::from(".");
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--repo-root" && i + 1 < args.len() {
            repo_root = PathBuf::from(&args[i + 1]);
            i += 2;
        } else {
            eprintln!(
                "rch-ci verify-docs-contracts: unknown argument: {}",
                args[i]
            );
            return 2;
        }
    }
    match verify_docs_and_license_contracts(&repo_root) {
        Ok(()) => {
            println!(
                "PASS: README, LICENSE, Cargo.toml, install.sh, and dashboard contracts verified"
            );
            0
        }
        Err(errs) => {
            for e in errs {
                eprintln!("FAIL: {e}");
            }
            1
        }
    }
}

fn cli_seal(args: &[String]) -> i32 {
    let mut repo_root = PathBuf::from(".");
    let mut lane = String::new();
    let mut target = String::new();
    let mut profile = String::new();
    let mut commit: Option<String> = None;
    let mut crates_csv = String::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo-root" if i + 1 < args.len() => {
                repo_root = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--lane" if i + 1 < args.len() => {
                lane.clone_from(&args[i + 1]);
                i += 2;
            }
            "--target" if i + 1 < args.len() => {
                target.clone_from(&args[i + 1]);
                i += 2;
            }
            "--profile" if i + 1 < args.len() => {
                profile.clone_from(&args[i + 1]);
                i += 2;
            }
            "--commit" if i + 1 < args.len() => {
                commit = Some(args[i + 1].clone());
                i += 2;
            }
            "--crates" if i + 1 < args.len() => {
                crates_csv.clone_from(&args[i + 1]);
                i += 2;
            }
            other => {
                eprintln!("rch-ci seal: unknown argument: {other}");
                return 2;
            }
        }
    }

    if lane.is_empty() || profile.is_empty() || crates_csv.is_empty() {
        eprintln!("rch-ci seal: --lane, --profile, and --crates are required");
        return 2;
    }

    let rustc_vv = match Command::new("rustc").arg("-vV").output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => {
            eprintln!("rch-ci seal: unable to query rustc -vV");
            return 1;
        }
    };
    if target.is_empty() {
        target = rustc_vv
            .lines()
            .find_map(|l| l.strip_prefix("host: "))
            .unwrap_or("unknown")
            .trim()
            .to_owned();
    }
    let crates: Vec<&str> = crates_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    match compute_crate_closure_seal(
        &repo_root,
        &lane,
        &target,
        &profile,
        &rustc_vv,
        commit.as_deref(),
        &crates,
    ) {
        Ok(seal) => {
            println!("{seal}");
            0
        }
        Err(err) => {
            eprintln!("rch-ci seal failed: {err}");
            1
        }
    }
}

fn cli_cas_pack(args: &[String]) -> i32 {
    let mut seal = String::new();
    let mut archive: Option<PathBuf> = None;
    let mut binaries: Vec<(String, PathBuf)> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seal" if i + 1 < args.len() => {
                seal.clone_from(&args[i + 1]);
                i += 2;
            }
            "--archive" if i + 1 < args.len() => {
                archive = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--bin" if i + 1 < args.len() => {
                let Some((name, path)) = args[i + 1].split_once('=') else {
                    eprintln!("rch-ci cas-pack: --bin requires <name>=<path>");
                    return 2;
                };
                binaries.push((name.to_owned(), PathBuf::from(path)));
                i += 2;
            }
            other => {
                eprintln!("rch-ci cas-pack: unknown argument: {other}");
                return 2;
            }
        }
    }
    let Some(archive) = archive else {
        eprintln!("rch-ci cas-pack: --archive is required");
        return 2;
    };
    match cas_pack(&seal, &archive, &binaries) {
        Ok(()) => {
            println!(
                "CAS packed {} member(s) into {}",
                binaries.len(),
                archive.display()
            );
            0
        }
        Err(err) => {
            eprintln!("rch-ci cas-pack failed: {err}");
            1
        }
    }
}

fn cli_cas_restore(args: &[String]) -> i32 {
    let mut seal = String::new();
    let mut archive: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut expected: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seal" if i + 1 < args.len() => {
                seal.clone_from(&args[i + 1]);
                i += 2;
            }
            "--archive" if i + 1 < args.len() => {
                archive = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--out-dir" if i + 1 < args.len() => {
                out_dir = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--expect" if i + 1 < args.len() => {
                for m in args[i + 1]
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    expected.push(m.to_owned());
                }
                i += 2;
            }
            other => {
                eprintln!("rch-ci cas-restore: unknown argument: {other}");
                return 2;
            }
        }
    }
    let (Some(archive), Some(out_dir)) = (archive, out_dir) else {
        eprintln!("rch-ci cas-restore: --archive and --out-dir are required");
        return 2;
    };
    match cas_restore(&seal, &archive, &out_dir, &expected) {
        Ok(true) => {
            println!(
                "CAS HIT: restored {} verified member(s) to {}",
                expected.len(),
                out_dir.display()
            );
            0
        }
        Ok(false) => {
            println!("CAS MISS: {} not present", archive.display());
            CAS_MISS_EXIT_CODE
        }
        Err(err) => {
            eprintln!("CAS REJECTED (fail-closed): {err}");
            1
        }
    }
}

fn cli_test_manifest(args: &[String]) -> i32 {
    let mut workspace_root = PathBuf::from(".");
    let mut out_path: Option<PathBuf> = None;
    let mut rabs_wrap: Option<PathBuf> = None;
    let mut rabsd: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace-root" if i + 1 < args.len() => {
                workspace_root = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--out" if i + 1 < args.len() => {
                out_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--rabs-wrap" if i + 1 < args.len() => {
                rabs_wrap = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--rabsd" if i + 1 < args.len() => {
                rabsd = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            other => {
                eprintln!("rch-ci test-manifest: unknown argument: {other}");
                return 2;
            }
        }
    }
    let (Some(out_path), Some(rabs_wrap), Some(rabsd)) = (out_path, rabs_wrap, rabsd) else {
        eprintln!("rch-ci test-manifest: --out, --rabs-wrap, and --rabsd are required");
        return 2;
    };
    match write_rabs_test_manifest(&workspace_root, &out_path, &rabs_wrap, &rabsd) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("rch-ci test-manifest failed: {err}");
            1
        }
    }
}
