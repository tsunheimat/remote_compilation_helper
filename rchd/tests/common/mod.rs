use tracing_subscriber::{EnvFilter, fmt};

#[allow(dead_code)]
pub fn init_test_logging() {
    let _ = fmt()
        .with_test_writer()
        .with_env_filter(EnvFilter::from_default_env().add_directive("rchd=debug".parse().unwrap()))
        .try_init();
}

#[macro_export]
macro_rules! test_log {
    ($($arg:tt)*) => {
        tracing::info!(target: "test", $($arg)*);
    };
}

/// Unix-domain-socket-safe RAII tempdir honoring `$TMPDIR` whenever the
/// canonical base path leaves room under `sockaddr_un.sun_path`
/// (108 bytes on Linux, 104 bytes on macOS).
#[allow(dead_code)]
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
#[allow(dead_code)]
pub fn short_socket_tempdir(prefix: &str) -> tempfile::TempDir {
    short_socket_tempdir_for_suffix(prefix, 32)
}
