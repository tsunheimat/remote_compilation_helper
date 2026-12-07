//! Native Linux force-stop CLI integration tests with owned child daemons.
//!
//! Exercises `rch --json --no-self-healing daemon stop --force --yes` against
//! isolated `UnixListener` daemon child processes across valid, malformed,
//! mismatched-peer, symlink, replaced-endpoint, and hung/ignored-SIGTERM modes
//! with no Python or external `kill`/`pkill`/`nohup`/`rchd` binaries on `PATH`.

#![cfg(target_os = "linux")]

use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};

const ENV_SOCK: &str = "RCH_FORCE_STOP_FIXTURE_SOCK";
const ENV_MODE: &str = "RCH_FORCE_STOP_FIXTURE_MODE";
const ENV_RECHECK: &str = "RCH_FORCE_STOP_FIXTURE_RECHECK";
const ENV_READY: &str = "RCH_FORCE_STOP_FIXTURE_READY";
const ENV_MARKER: &str = "RCH_FORCE_STOP_FIXTURE_MARKER";

struct FixtureState {
    sock_path: String,
    mode: String,
    recheck_only: bool,
    calls: AtomicUsize,
}

fn status_json(pid: Value, sock_path: &str) -> Vec<u8> {
    let body = json!({
        "daemon": {
            "pid": pid,
            "socket_path": sock_path,
            "uptime_secs": 1,
            "version": "test",
            "started_at": "2026-01-01T00:00:00Z",
            "workers_total": 0,
            "workers_healthy": 0,
            "slots_total": 0,
            "slots_available": 0
        },
        "workers": [],
        "active_builds": [],
        "recent_builds": [],
        "issues": [],
        "stats": {
            "total_builds": 0,
            "success_count": 0,
            "failure_count": 0,
            "remote_count": 0,
            "local_count": 0,
            "avg_duration_ms": 0
        }
    });
    serde_json::to_vec(&body).unwrap()
}

async fn handle_fixture_client(mut peer: tokio::net::UnixStream, state: Arc<FixtureState>) {
    let mut req = Vec::new();
    let read_res = (&mut peer).take(8192).read_to_end(&mut req).await;
    if read_res.is_err() || req.is_empty() {
        return;
    }
    if req == b"POST /restart-admission\n" {
        let reply = concat!(
            "HTTP/1.1 200 OK\r\n\r\n",
            r#"{"restart_permitted":false,"active_build_ids":[41],"#,
            r#""queued_build_ids":[],"client_lease_ids":[]}"#
        );
        let _ = peer.write_all(reply.as_bytes()).await;
        return;
    }
    if req == b"POST /restart-admission/release\n" {
        let reply = concat!(
            "HTTP/1.1 200 OK\r\n\r\n",
            r#"{"admission_closed":false,"restart_permitted":false,"#,
            r#""active_build_ids":[41],"queued_build_ids":[],"client_lease_ids":[]}"#
        );
        let _ = peer.write_all(reply.as_bytes()).await;
        return;
    }
    assert_eq!(req, b"GET /status\n", "unexpected mutating request");

    let turn = state.calls.fetch_add(1, Ordering::SeqCst) + 1;
    let own_pid = std::process::id();
    let effective = if state.recheck_only && turn == 1 {
        "normal"
    } else {
        state.mode.as_str()
    };

    if effective == "hang" {
        tokio::time::sleep(Duration::from_secs(12)).await;
        return;
    }
    if effective == "lost" {
        return;
    }

    let sock_path = &state.sock_path;
    let mut status_code = "200 OK";
    let payload = if let Some(peer_pid) = effective.strip_prefix("peer:") {
        let parsed: u32 = peer_pid.parse().unwrap();
        status_json(json!(parsed), sock_path)
    } else {
        match effective {
            "normal" | "ignore" | "retain" | "replace_after_term" => {
                status_json(json!(own_pid), sock_path)
            }
            "replace_before_term" => {
                let backup = format!("{sock_path}-original");
                std::fs::rename(sock_path, backup).unwrap();
                std::fs::write(sock_path, b"replacement evidence").unwrap();
                status_json(json!(own_pid), sock_path)
            }
            "wrong_pid" => status_json(json!(own_pid + 1), sock_path),
            "zero_pid" => status_json(json!(0), sock_path),
            "boolean_pid" => status_json(json!(true), sock_path),
            "wrong_path" => {
                let other = format!("{sock_path}-other");
                status_json(json!(own_pid), &other)
            }
            "missing_pid" => {
                let base = status_json(json!(own_pid), sock_path);
                let mut raw: Value = serde_json::from_slice(&base).unwrap();
                raw["daemon"].as_object_mut().unwrap().remove("pid");
                serde_json::to_vec(&raw).unwrap()
            }
            "malformed" => b"{".to_vec(),
            "duplicate" => {
                let sp = serde_json::to_string(sock_path).unwrap();
                let dup = format!(
                    r#"{{"daemon":{{"pid":{own_pid},"pid":{own_pid},"socket_path":{sp}}}}}"#
                );
                dup.into_bytes()
            }
            "oversized" => vec![b' '; 1024 * 1024 + 1],
            "non_utf8" => vec![0xff],
            "http_error" => {
                status_code = "500 Nope";
                status_json(json!(own_pid), sock_path)
            }
            other => panic!("unknown fixture mode: {other}"),
        }
    };

    let head = format!("HTTP/1.1 {status_code}\r\n\r\n");
    let _ = peer.write_all(head.as_bytes()).await;
    let _ = peer.write_all(&payload).await;
}

fn run_fixture_daemon_child() {
    let sock_path = std::env::var(ENV_SOCK).unwrap();
    let mode = std::env::var(ENV_MODE).unwrap();
    let recheck_only = std::env::var(ENV_RECHECK).as_deref() == Ok("1");
    let ready_path = std::env::var(ENV_READY).unwrap();
    let marker_path = std::env::var(ENV_MARKER).unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let mut sigterm = signal(SignalKind::terminate()).unwrap();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let pid_text = std::process::id().to_string();
        std::fs::write(&ready_path, pid_text).unwrap();

        let state = Arc::new(FixtureState {
            sock_path: sock_path.clone(),
            mode: mode.clone(),
            recheck_only,
            calls: AtomicUsize::new(0),
        });

        tokio::spawn(async move {
            while sigterm.recv().await.is_some() {
                let mut marker = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&marker_path)
                    .unwrap();
                marker.write_all(b"TERM\n").unwrap();
                marker.flush().unwrap();
                if mode == "ignore" {
                    continue;
                }
                if mode != "retain" {
                    let _ = std::fs::remove_file(&sock_path);
                }
                if mode == "replace_after_term" {
                    std::fs::write(&sock_path, b"replacement evidence").unwrap();
                }
                std::process::exit(0);
            }
        });

        loop {
            let Ok((peer, _)) = listener.accept().await else {
                continue;
            };
            let shared = Arc::clone(&state);
            tokio::spawn(async move {
                handle_fixture_client(peer, shared).await;
            });
        }
    });
}

#[test]
fn fixture_daemon_entrypoint() {
    if std::env::var_os(ENV_SOCK).is_some() {
        run_fixture_daemon_child();
    }
}

struct Fixture {
    path: PathBuf,
    marker: PathBuf,
    child: Child,
}

impl Fixture {
    fn spawn(root: &Path, name: &str, mode: &str, recheck_only: bool) -> Self {
        let path = root.join(name);
        let ready = root.join(format!("{name}.ready"));
        let marker = root.join(format!("{name}.signals"));
        let exe = std::env::current_exe().unwrap();
        let recheck_val = if recheck_only { "1" } else { "0" };
        let mut child = Command::new(exe)
            .args(["--exact", "fixture_daemon_entrypoint", "--nocapture"])
            .env(ENV_SOCK, &path)
            .env(ENV_MODE, mode)
            .env(ENV_RECHECK, recheck_val)
            .env(ENV_READY, &ready)
            .env(ENV_MARKER, &marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                let mut err = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut err);
                }
                panic!("fixture exited early ({status}): {err}");
            }
            assert!(Instant::now() < deadline, "fixture startup deadline");
            std::thread::sleep(Duration::from_millis(5));
        }

        Self {
            path,
            marker,
            child,
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn is_alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    fn wait_clean_exit(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "daemon fixture exit: {status}");
                return;
            }
            assert!(Instant::now() < deadline, "daemon fixture did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn probe_alive(&self) {
        let mut peer = StdUnixStream::connect(&self.path).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        peer.write_all(b"POST /restart-admission\n").unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        peer.read_to_end(&mut reply).unwrap();
        assert!(reply.starts_with(b"HTTP/1.1 200 OK"));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn run_force_stop(root: &Path, socket: &Path) -> Output {
    static CLI_PREP: Mutex<()> = Mutex::new(());
    let guard = CLI_PREP.lock().unwrap();
    let bin = root.join("bin");
    let config = root.join("config");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("workers.toml"), "").unwrap();

    let cli = bin.join("rch");
    let src_cli = env!("CARGO_BIN_EXE_rch");
    if std::fs::hard_link(src_cli, &cli).is_err() {
        std::fs::copy(src_cli, &cli).unwrap();
    }
    // Notice python3 is intentionally absent from PATH: force-stop is pure Rust.
    for tool in ["kill", "pkill", "nohup", "rchd", "systemctl"] {
        let body = if tool == "systemctl" {
            "#!/bin/sh\nexit 1\n"
        } else {
            "#!/bin/sh\nprintf attempted >> \"$RCH_TEST_GUARD\"\nexit 99\n"
        };
        let path = bin.join(tool);
        std::fs::write(&path, body).unwrap();
        let perms = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(path, perms).unwrap();
    }

    let guard_log = root.join("unsafe-command");
    let mut cmd = Command::new(cli);
    cmd.args(["--json", "--no-self-healing", "daemon", "stop"])
        .args(["--force", "--yes"])
        .current_dir(root)
        .env_clear()
        .env("PATH", &bin)
        .env("HOME", root)
        .env("RCH_CONFIG_DIR", config)
        .env("RCH_SOCKET_PATH", socket)
        .env("RCH_TEST_GUARD", guard_log)
        .env("XDG_CONFIG_HOME", root.join("xdg"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().unwrap();
    drop(guard);

    let deadline = Instant::now() + Duration::from_secs(25);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!("force-stop CLI exceeded deadline: {out:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn socket_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("rch-fs-")
        .tempdir_in("/tmp")
        .unwrap()
}

#[test]
fn linux_force_stop_retires_bound_daemon_without_external_helpers() {
    for name in ["plain.sock", "p q.sock", "x:y.sock"] {
        let dir = socket_tempdir();
        let mut daemon = Fixture::spawn(dir.path(), name, "normal", false);
        let mut peer = Fixture::spawn(dir.path(), "peer.sock", "normal", false);

        let output = run_force_stop(dir.path(), &daemon.path);
        let guard_log = dir.path().join("unsafe-command");
        assert!(!guard_log.exists(), "{output:?}");
        assert!(output.status.success(), "{output:?}");

        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["success"], true, "{reply}");
        daemon.wait_clean_exit();
        assert!(!daemon.path.exists());
        let recorded = std::fs::read_to_string(&daemon.marker).unwrap();
        assert_eq!(recorded, "TERM\n");

        assert!(peer.is_alive());
        assert!(peer.path.exists());
        assert!(!peer.marker.exists());
    }
}

#[test]
fn invalid_or_mismatched_status_and_peer_never_send_sigterm() {
    let modes = [
        "wrong_pid",
        "zero_pid",
        "boolean_pid",
        "wrong_path",
        "missing_pid",
        "malformed",
        "duplicate",
        "oversized",
        "non_utf8",
        "http_error",
        "lost",
    ];
    for mode in modes {
        let dir = socket_tempdir();
        let mut daemon = Fixture::spawn(dir.path(), "daemon.sock", mode, true);
        let before = std::fs::symlink_metadata(&daemon.path).unwrap();

        let output = run_force_stop(dir.path(), &daemon.path);
        assert!(!output.status.success(), "mode {mode}: {output:?}");
        assert!(!dir.path().join("unsafe-command").exists());
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["success"], false, "mode {mode}: {reply}");
        assert!(!daemon.marker.exists(), "mode {mode} signaled daemon");
        let after = std::fs::symlink_metadata(&daemon.path).unwrap();
        assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
        daemon.probe_alive();
        assert!(daemon.is_alive());
    }

    // Live sibling PID mismatch must be rejected via SO_PEERCRED before TERM.
    let dir = socket_tempdir();
    let mut other = Fixture::spawn(dir.path(), "other.sock", "normal", false);
    let peer_mode = format!("peer:{}", other.pid());
    let mut daemon = Fixture::spawn(dir.path(), "daemon.sock", &peer_mode, false);

    let output = run_force_stop(dir.path(), &daemon.path);
    assert!(!output.status.success(), "{output:?}");
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["success"], false, "{reply}");
    assert!(!daemon.marker.exists());
    assert!(!other.marker.exists());
    assert!(daemon.is_alive());
    assert!(other.is_alive());
}

#[test]
fn symlink_and_replaced_endpoints_are_never_signaled_or_unlinked() {
    let dir = socket_tempdir();
    let mut daemon = Fixture::spawn(dir.path(), "daemon.sock", "normal", false);
    let link = dir.path().join("link.sock");
    std::os::unix::fs::symlink(&daemon.path, &link).unwrap();

    let output = run_force_stop(dir.path(), &link);
    assert!(!output.status.success(), "{output:?}");
    let link_meta = std::fs::symlink_metadata(&link).unwrap();
    assert!(link_meta.file_type().is_symlink());
    assert!(!daemon.marker.exists());
    assert!(daemon.is_alive());

    let dir2 = socket_tempdir();
    let mut before_term = Fixture::spawn(dir2.path(), "daemon.sock", "replace_before_term", true);
    let out2 = run_force_stop(dir2.path(), &before_term.path);
    assert!(!out2.status.success(), "{out2:?}");
    let kept = std::fs::read_to_string(&before_term.path).unwrap();
    assert_eq!(kept, "replacement evidence");
    assert!(!before_term.marker.exists());
    assert!(before_term.is_alive());

    let dir3 = socket_tempdir();
    let mut after_term = Fixture::spawn(dir3.path(), "daemon.sock", "replace_after_term", false);
    let out3 = run_force_stop(dir3.path(), &after_term.path);
    assert!(!out3.status.success(), "{out3:?}");
    after_term.wait_clean_exit();
    let kept3 = std::fs::read_to_string(&after_term.path).unwrap();
    assert_eq!(kept3, "replacement evidence");
}

#[test]
fn hanging_status_times_out_without_sending_sigterm() {
    let dir = socket_tempdir();
    let mut daemon = Fixture::spawn(dir.path(), "daemon.sock", "hang", true);
    let before = std::fs::symlink_metadata(&daemon.path).unwrap();

    let output = run_force_stop(dir.path(), &daemon.path);
    assert!(!output.status.success(), "{output:?}");
    assert!(!daemon.marker.exists());
    let after = std::fs::symlink_metadata(&daemon.path).unwrap();
    assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
    assert!(daemon.is_alive());
}

#[test]
fn non_terminal_sigterm_neither_escalates_to_sigkill_nor_unlinks_socket() {
    let dir = socket_tempdir();
    let mut ignored = Fixture::spawn(dir.path(), "daemon.sock", "ignore", false);
    let before = std::fs::symlink_metadata(&ignored.path).unwrap();

    let output = run_force_stop(dir.path(), &ignored.path);
    assert!(!output.status.success(), "{output:?}");
    assert!(ignored.is_alive());
    let recorded = std::fs::read_to_string(&ignored.marker).unwrap();
    assert_eq!(recorded, "TERM\n");
    let after = std::fs::symlink_metadata(&ignored.path).unwrap();
    assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
}

#[test]
fn retained_socket_after_process_exit_is_not_unlinked_by_cli() {
    let dir = socket_tempdir();
    let mut retained = Fixture::spawn(dir.path(), "daemon.sock", "retain", false);
    let before = std::fs::symlink_metadata(&retained.path).unwrap();

    let output = run_force_stop(dir.path(), &retained.path);
    assert!(!output.status.success(), "{output:?}");
    retained.wait_clean_exit();
    let after = std::fs::symlink_metadata(&retained.path).unwrap();
    assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
}
