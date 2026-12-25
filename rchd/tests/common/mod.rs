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

#[allow(unused_imports)]
pub use rch_common::testing::{short_socket_tempdir, short_socket_tempdir_for_suffix};
