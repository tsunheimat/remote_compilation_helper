//! # rabs-sandbox — snapshots, canonical execroot, isolation, observation
//!
//! Owns (Epics D and E): mutation-safe coherent source snapshot capture with
//! retry (I2); the canonical virtual execroot — fixed visible paths under
//! `/__rabs/...` with hidden attempt-specific physical backing roots
//! (I1/I20); Linux mount/user/pid/network namespaces and cgroup v2
//! envelopes; canonical Cargo-driver launch (I19 — the Cargo *process* runs
//! inside the canonical namespace for workspace authority); immutable source
//! mounts and closed authoritative input views with abort-on-new-read (I3);
//! toolchain/sysroot/SDK mounts; stable `CARGO_HOME`/`HOME`/`OUT_DIR`/
//! incremental/temp/locale/hostname/secret-slot surfaces; complete explicit
//! environment construction (I21 — never `getenv` tracing); filesystem
//! read/failed-open/enumeration/symlink/subprocess/network observation;
//! strict-hermetic versus host-audit isolation profiles with recorded
//! enforcement evidence (I25/I28); path-leak detection; output-path and
//! side-effect enforcement; source-capture confidentiality policy (I38 —
//! `.gitignore` is never a security boundary); cleanup and failure bundles.
//!
//! Platform truth this crate must never forget: macOS APFS clones do not
//! give concurrent processes one canonical visible path (risk R47); vDSO
//! clock and multi-interface entropy escape syscall tracers (risk R46);
//! a Unix process group is not a descendant boundary — cgroup/PID-namespace
//! or VM containment backs any no-orphans claim (risk R90).
//!
//! ## Dependency rules (binding; enforced by dependency-direction CI, bead A002)
//!
//! - May depend on `rabs-protocol` (and, as Epics D/E land, explicitly
//!   reviewed nix/namespace crates).
//! - **No Tokio, no Asupersync** here; async orchestration adapts in
//!   `rabs-asupersync`.
//! - Any privileged operation lives in a separate, audited, bounded helper
//!   binary listed in the unsafe-boundary ledger — never in this library.

pub mod artifact_tree;
pub mod canonical_mounts;
pub mod canonical_namespace;
pub mod captured_stdin;
pub mod cargo_artifacts;
pub mod cargo_check;
pub mod cargo_home;
pub mod cargo_target;
pub mod cgroup_envelope;
pub mod dependency_context;
pub mod edit_watcher;
pub mod env_builder;
pub mod equality_suite;
pub mod external_inputs;
pub mod generated_source;
pub mod landlock;
pub mod layout;
pub mod leak_scanner;
pub mod loader_directories;
pub mod metadata_policy;
pub mod native_archive;
pub mod network_isolation;
pub mod observation;
pub mod path_remap;
pub mod process_context;
pub mod pseudo_files;
#[cfg(unix)]
pub mod regular_input;
pub mod runtime_cohort;
pub mod runtime_path_scanner;
pub mod snapshot_capture;
#[cfg(unix)]
pub mod socket_endpoint;
pub mod source_cache;
pub mod source_capture;
pub mod source_transfer;
pub mod toolchain_cache;
pub mod toolchain_dataset;
pub mod toolchain_file_cache;
pub mod toolchain_transfer;
pub mod unit_convergence;
pub mod unit_mappings;
pub mod upload_policy;

/// Unix-domain-socket-safe RAII tempdir parameterized by worst-case suffix bytes
/// after `<base>/<prefix><6-rand>`, respecting `$TMPDIR` when it fits `SUN_LEN`.
#[doc(hidden)]
pub fn short_socket_tempdir_for_suffix(prefix: &str, max_suffix_bytes: usize) -> tempfile::TempDir {
    let sun_path_max: usize = if cfg!(target_os = "macos") { 103 } else { 107 };
    let max_base_len = sun_path_max.saturating_sub(1 + prefix.len() + 6 + max_suffix_bytes);
    let candidates = [
        Some(std::env::temp_dir()),
        std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from),
        Some(std::path::PathBuf::from("/var/tmp")),
        Some(std::path::PathBuf::from("/tmp")),
    ];
    let parent = candidates
        .into_iter()
        .flatten()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .find(|p| p.is_dir() && p.as_os_str().len() <= max_base_len)
        .unwrap_or_else(std::env::temp_dir);
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder
        .tempdir_in(parent)
        .expect("create short socket RAII tempdir")
}

/// Convenience wrapper for standard socket leaf names (<= 32 B suffix).
#[doc(hidden)]
pub fn short_socket_tempdir(prefix: &str) -> tempfile::TempDir {
    short_socket_tempdir_for_suffix(prefix, 32)
}

#[cfg(test)]
pub(crate) fn private_test_directory() -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}
