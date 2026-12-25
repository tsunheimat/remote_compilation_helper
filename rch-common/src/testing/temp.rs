//! RAII temporary-directory helpers for tests.
//!
//! These helpers respect `$TMPDIR` (`std::env::temp_dir()`) by default and
//! always return a `tempfile::TempDir` so fixtures are automatically cleaned
//! up on both normal exit and panic. Specialized helpers handle Unix domain
//! socket `sockaddr_un.sun_path` length limits, workspace/Git/Cargo ancestor
//! isolation, and world-traversable parent chains for unprivileged child tests.

use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// Create a standard RAII test tempdir under `std::env::temp_dir()` (honoring
/// `$TMPDIR`). Automatically deleted on drop, including on panic.
#[must_use]
#[track_caller]
pub fn test_tempdir(prefix: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .expect("create RAII test tempdir under $TMPDIR")
}

/// Create a Unix-domain-socket-safe RAII tempdir parameterized by the caller's
/// worst-case suffix length after `<base>/<prefix><6-rand>`.
///
/// Exact `sockaddr_un.sun_path` budget (excluding NUL terminator):
/// - `sun_path_max`: 107 bytes on Linux (`SUN_LEN` = 108), 103 bytes on macOS (`SUN_LEN` = 104).
/// - `max_base_len = sun_path_max.saturating_sub(1 + prefix.len() + 6 + max_suffix_bytes)`.
///
/// Resolution order:
/// 1. `std::env::temp_dir()` (canonicalized) if length <= `max_base_len`.
/// 2. `$XDG_RUNTIME_DIR` (canonicalized) if existing dir and length <= `max_base_len`.
/// 3. `/var/tmp` (canonicalized) if existing dir and length <= `max_base_len`.
/// 4. `/tmp` (canonicalized) as last resort (e.g. macOS long `/var/folders/...`).
#[must_use]
#[track_caller]
pub fn short_socket_tempdir_for_suffix(prefix: &str, max_suffix_bytes: usize) -> TempDir {
    let sun_path_max: usize = if cfg!(target_os = "macos") { 103 } else { 107 };
    let max_base_len = sun_path_max.saturating_sub(1 + prefix.len() + 6 + max_suffix_bytes);
    let candidates = [
        Some(std::env::temp_dir()),
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
        Some(PathBuf::from("/var/tmp")),
        Some(PathBuf::from("/tmp")),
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

/// Convenience wrapper for standard Unix socket leaf names (<= 32 bytes suffix,
/// e.g. `/daemon.sock`, `/edge.sock`, `/master`).
#[must_use]
#[track_caller]
pub fn short_socket_tempdir(prefix: &str) -> TempDir {
    short_socket_tempdir_for_suffix(prefix, 32)
}

/// Create an RAII tempdir guaranteed to have NO `.git`, `Cargo.toml`, or
/// `.cargo/config{,.toml}` ancestor (needed for source-lock, manifestless-shim,
/// and clean-overlay config-guard tests when RCH sets `$TMPDIR` inside a synced
/// repository or non-git archive checkout).
///
/// Resolution order:
/// 1. `std::env::temp_dir()` (canonicalized) if ancestor-clean.
/// 2. `RCH_TEST_OUTSIDE_TMPDIR` (canonicalized) if set and ancestor-clean.
/// 3. `/var/tmp` (canonicalized) if ancestor-clean.
/// 4. `/tmp` (canonicalized) as last resort.
#[must_use]
#[track_caller]
pub fn outside_workspace_tempdir(prefix: &str) -> TempDir {
    let is_clean = |dir: &Path| {
        dir.is_dir()
            && dir.ancestors().all(|a| {
                let custody_ok = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        std::fs::metadata(a)
                            .map(|m| {
                                let mode = m.permissions().mode();
                                (mode & 0o022 == 0) || (mode & 0o1000 != 0)
                            })
                            .unwrap_or(false)
                    }
                    #[cfg(not(unix))]
                    {
                        true
                    }
                };
                custody_ok
                    && !a.join(".git").exists()
                    && !a.join("Cargo.toml").exists()
                    && !a.join(".cargo/config.toml").exists()
                    && !a.join(".cargo/config").exists()
            })
    };
    let candidates = [
        Some(std::env::temp_dir()),
        std::env::var_os("RCH_TEST_OUTSIDE_TMPDIR").map(PathBuf::from),
        Some(PathBuf::from("/var/tmp")),
        Some(PathBuf::from("/tmp")),
    ];
    let parent = candidates
        .into_iter()
        .flatten()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .find(|p| is_clean(p))
        .expect("locate OS temp directory outside any Git/Cargo workspace");
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder
        .tempdir_in(parent)
        .expect("create outside-workspace RAII tempdir")
}

/// Create an RAII tempdir whose entire canonical ancestor chain is
/// world-traversable (`mode & 0o001 != 0`), needed when root-run tests spawn an
/// unprivileged `uid(65534)` child subprocess.
#[cfg(unix)]
#[must_use]
#[track_caller]
pub fn world_traversable_tempdir(prefix: &str) -> TempDir {
    use std::os::unix::fs::PermissionsExt as _;

    let is_traversable = |dir: &Path| {
        dir.is_dir()
            && dir.ancestors().all(|a| {
                std::fs::metadata(a)
                    .map(|m| m.permissions().mode() & 0o001 != 0)
                    .unwrap_or(false)
            })
    };
    let candidates = [
        Some(std::env::temp_dir()),
        Some(PathBuf::from("/var/tmp")),
        Some(PathBuf::from("/tmp")),
    ];
    let parent = candidates
        .into_iter()
        .flatten()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .find(|p| is_traversable(p))
        .expect("locate world-traversable OS temp directory");
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(parent)
        .expect("create world-traversable RAII tempdir")
}

/// Create an RAII tempdir whose canonical parent has at most `max_components`
/// path components (counting the root component, e.g. `/tmp` = 2, `/var/tmp` = 3).
///
/// Needed for tests that embed a canonical path inside a depth-bounded `find
/// -maxdepth N` walk (such as `stale_target_reap::TMPBASE_MAXDEPTH`).
///
/// Resolution order:
/// 1. `std::env::temp_dir()` (canonicalized) if `components().count() <= max_components`.
/// 2. `/var/tmp` (canonicalized) if `components().count() <= max_components`.
/// 3. `/tmp` (canonicalized) as last resort.
#[must_use]
#[track_caller]
pub fn shallow_tempdir(prefix: &str, max_components: usize) -> TempDir {
    let candidates = [
        Some(std::env::temp_dir()),
        Some(PathBuf::from("/var/tmp")),
        Some(PathBuf::from("/tmp")),
    ];
    let parent = candidates
        .into_iter()
        .flatten()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .find(|p| p.is_dir() && p.components().count() <= max_components)
        .unwrap_or_else(std::env::temp_dir);
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(parent)
        .expect("create shallow RAII tempdir")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tempdir_cleans_up_on_drop() {
        let path = {
            let dir = test_tempdir("rch-temp-unit-");
            assert!(dir.path().is_dir());
            dir.path().to_path_buf()
        };
        assert!(!path.exists());
    }

    #[test]
    fn short_socket_tempdir_respects_suffix_budget_and_cleans_up() {
        let sun_path_max: usize = if cfg!(target_os = "macos") { 103 } else { 107 };
        let path = {
            let dir = short_socket_tempdir_for_suffix("rch-c-", 71);
            assert!(dir.path().is_dir());
            assert!(
                dir.path().as_os_str().len() + 71 <= sun_path_max,
                "socket root {} leaves insufficient sun_path budget",
                dir.path().display()
            );
            dir.path().to_path_buf()
        };
        assert!(!path.exists());
    }

    #[test]
    fn outside_workspace_tempdir_has_no_git_or_cargo_ancestors() {
        let path = {
            let dir = outside_workspace_tempdir("rch-outside-unit-");
            let canonical = std::fs::canonicalize(dir.path()).unwrap();
            for ancestor in canonical.ancestors() {
                assert!(!ancestor.join(".git").exists());
                assert!(!ancestor.join("Cargo.toml").exists());
                assert!(!ancestor.join(".cargo/config.toml").exists());
                assert!(!ancestor.join(".cargo/config").exists());
            }
            dir.path().to_path_buf()
        };
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn world_traversable_tempdir_has_traversable_ancestors() {
        use std::os::unix::fs::PermissionsExt as _;

        let path = {
            let dir = world_traversable_tempdir("rch-trav-unit-");
            let canonical = std::fs::canonicalize(dir.path()).unwrap();
            let parent = canonical.parent().unwrap();
            for ancestor in parent.ancestors() {
                let mode = std::fs::metadata(ancestor).unwrap().permissions().mode();
                assert_ne!(
                    mode & 0o001,
                    0,
                    "ancestor {} must be world-traversable",
                    ancestor.display()
                );
            }
            dir.path().to_path_buf()
        };
        assert!(!path.exists());
    }

    #[test]
    fn shallow_tempdir_respects_component_budget_and_cleans_up() {
        let path = {
            let dir = shallow_tempdir("rch-shallow-unit-", 3);
            let canonical = std::fs::canonicalize(dir.path()).unwrap();
            let parent = canonical.parent().unwrap();
            assert!(
                parent.components().count() <= 3,
                "parent {} exceeded component budget",
                parent.display()
            );
            dir.path().to_path_buf()
        };
        assert!(!path.exists());
    }
}
