//! Daemon preparation shared by the real-wrapper integration fixtures.
//!
//! Native prepared-artifact manifests and profile-matched Cargo output select
//! the daemon. The enclosing workspace feature selection is retained when the
//! runner supplies `RABS_TEST_WORKSPACE_ARGS`.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::{Mutex, MutexGuard};

/// A fork can retain another test's CLOEXEC writer until its own exec. Pair
/// executable-file preparation with this short spawn guard to avoid ETXTBSY.
/// Child execution and waits must happen after the guard has been released.
pub fn process_setup_guard() -> MutexGuard<'static, ()> {
    static PREPARATION: Mutex<()> = Mutex::new(());
    PREPARATION
        .lock()
        .expect("process preparation lock poisoned")
}

pub fn spawn(command: &mut Command) -> std::io::Result<Child> {
    let _preparation = process_setup_guard();
    command.spawn()
}

pub(super) use rabsd::workspace_selection::workspace_args;
mod rabsd;

pub fn rabsd_bin() -> PathBuf {
    rabsd::binary(env!("CARGO_BIN_EXE_rabs-wrap"))
}
