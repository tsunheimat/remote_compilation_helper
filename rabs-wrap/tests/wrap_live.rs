//! S2 acceptance on the REAL wrapper binary: exec fidelity (exit codes,
//! signals, unbuffered streaming), daemon-alive consult against a live
//! rabsd, daemon-dead fail-open with the breaker opening per the C-epic
//! model, and the interposition proof — a real cargo build is
//! byte-identical with and without the wrapper.
#![cfg(unix)]

mod support;

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};
use support::rabsd_bin;

fn wrap() -> &'static str {
    env!("CARGO_BIN_EXE_rabs-wrap")
}

/// Only preparation and fork/exec share a guard; every child runs and is waited
/// for outside it, preserving concurrent streaming and breaker observations.
trait FixtureCommand {
    fn fixture_spawn(&mut self) -> std::io::Result<Child>;
    fn fixture_status(&mut self) -> std::io::Result<ExitStatus>;
    fn fixture_output(&mut self) -> std::io::Result<Output>;
}

impl FixtureCommand for Command {
    fn fixture_spawn(&mut self) -> std::io::Result<Child> {
        support::spawn(self)
    }

    fn fixture_status(&mut self) -> std::io::Result<ExitStatus> {
        self.fixture_spawn()?.wait()
    }

    fn fixture_output(&mut self) -> std::io::Result<Output> {
        self.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        self.fixture_spawn()?.wait_with_output()
    }
}

fn write_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let _preparation = support::process_setup_guard();
    use std::io::Write;
    let path = dir.join(name);
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(format!("#!/bin/sh\n{body}").as_bytes())
        .unwrap();
    file.sync_all().unwrap();
    drop(file);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn wrap_env(dir: &std::path::Path) -> Vec<(String, String)> {
    vec![
        (
            "RABS_BREAKER_FILE".into(),
            dir.join("breaker").display().to_string(),
        ),
        (
            "RABS_SOCKET_PATH".into(),
            dir.join("absent.sock").display().to_string(),
        ),
    ]
}

#[test]
fn daemon_preparation_scope_requires_current_workspace_and_daemon() {
    for scope in [
        "--workspace",
        "--workspace --exclude rchd",
        "--workspace --features rich-ui",
        "--workspace --all-features --no-default-features",
    ] {
        assert!(support::workspace_args(scope).is_ok(), "{scope}");
    }
    for scope in [
        "",
        "-p rabsd",
        "--workspace --exclude rabsd",
        "--workspace --exclude rabs*",
        "--workspace --exclude",
        "--workspace --features",
        "--workspace --features --release",
        "--workspace --manifest-path other/Cargo.toml",
        "--workspace --target-dir other",
        "--workspace --profile dev",
        "--workspace --target other",
        "--workspace --test other",
        "--workspace -- --nocapture",
    ] {
        assert!(support::workspace_args(scope).is_err(), "{scope}");
    }
}

#[test]
fn build_info_is_compiled_identity_without_compiler_or_state_access() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(wrap())
        .arg("--rabs-build-info")
        .envs(wrap_env(dir.path()))
        .env("PATH", dir.path())
        .env("RCH_BUILD_SOURCE", "runtime-value-must-not-win")
        .env("RABS_BUILD_IDENTITY", "runtime-value-must-not-win")
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(output.stderr.is_empty());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema"], 1);
    assert_eq!(report["kind"], "rabs-build-info");
    assert_eq!(report["tool"], "rabs-wrap");
    assert_eq!(report["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        report["build_identity"],
        rabs_protocol::release_authorization::default_build_identity()
    );
    let expected_source = option_env!("RCH_BUILD_SOURCE").filter(|source| {
        source.len() == 40
            && source
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    });
    assert_eq!(
        report.get("compiled_source"),
        Some(&serde_json::json!(expected_source))
    );
    assert_eq!(report.as_object().unwrap().len(), 6);
    assert!(
        std::fs::read_dir(dir.path()).unwrap().next().is_none(),
        "the identity query must not create breaker or other state"
    );
}

#[test]
fn build_info_as_a_compiler_argument_keeps_exec_semantics() {
    let dir = tempfile::tempdir().unwrap();
    let compiler = write_script(dir.path(), "compiler", "printf '%s\\n' \"$1\"\nexit 27\n");
    let output = Command::new(wrap())
        .arg(compiler)
        .arg("--rabs-build-info")
        .envs(wrap_env(dir.path()))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(27));
    assert_eq!(output.stdout, b"--rabs-build-info\n");
    assert!(output.stderr.is_empty());
}

#[test]
fn exec_preserves_exit_codes_args_and_streams() {
    let dir = tempfile::tempdir().unwrap();
    let fake = write_script(
        dir.path(),
        "fake-rustc",
        "echo \"args:$#:$1:$2\"\necho stderr-line >&2\nexit 42\n",
    );
    let mut command = Command::new(wrap());
    command.arg(&fake).args(["--crate-name", "fx"]);
    for (key, value) in wrap_env(dir.path()) {
        command.env(key, value);
    }
    let output = command.fixture_output().unwrap();
    assert_eq!(output.status.code(), Some(42), "exit code preserved");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("args:2:--crate-name:fx"), "{stdout}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("stderr-line"),
        "stderr stream preserved"
    );
}

#[test]
fn exec_preserves_non_utf8_argv_and_compiler_path() {
    let dir = tempfile::tempdir().unwrap();
    let compiler = write_script(
        dir.path(),
        "compiler",
        "printf '%s\\n' \"$@\"\necho compiler-stderr >&2\nexit 23\n",
    );
    let raw_compiler = dir
        .path()
        .join(OsString::from_vec(b"compiler-\xff".to_vec()));
    let raw_arg = OsString::from_vec(b"source-\xfe.rs".to_vec());
    let mut cases = vec![(
        &compiler,
        vec![raw_arg.clone(), OsString::new(), "café".into()],
    )];
    let copied = {
        let _preparation = support::process_setup_guard();
        std::fs::copy(&compiler, &raw_compiler)
    };
    match copied {
        Ok(_) => {
            cases.push((&raw_compiler, vec!["source.rs".into()]));
            cases.push((&raw_compiler, vec![raw_arg]));
        }
        // Darwin EILSEQ is 92; qualify only the native filename subcase.
        #[cfg(target_os = "macos")]
        Err(error) if error.raw_os_error() == Some(92) => {
            use std::io::Write as _;
            assert_eq!(
                std::fs::read_dir(dir.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect::<Vec<_>>(),
                vec![OsString::from("compiler")],
                "a refused raw filename must not create a lossy alias or substitute"
            );
            std::io::stderr()
                .write_all(b"SKIP: non-UTF-8 compiler filename execution not exercised: filesystem refused the name with Darwin EILSEQ (92); no substitute entry was created; raw, empty and UTF-8 argv still execute through the representable compiler\n")
                .expect("write native filename refusal diagnostic");
        }
        Err(error) => panic!("creating the non-UTF-8 compiler filename failed: {error}"),
    }

    for (executable, args) in cases {
        let direct = Command::new(executable)
            .args(&args)
            .fixture_output()
            .unwrap();
        assert_eq!(direct.status.code(), Some(23));
        let wrapped = Command::new(wrap())
            .arg(executable)
            .args(&args)
            .envs(wrap_env(dir.path()))
            .fixture_output()
            .unwrap();
        assert_eq!(wrapped.status, direct.status, "wrapper must not panic");
        assert_eq!(wrapped.stdout, direct.stdout, "argv bytes changed");
        assert_eq!(wrapped.stderr, direct.stderr, "compiler stderr changed");
        assert!(
            !dir.path().join("breaker").exists(),
            "unrepresentable argv must bypass observation, not alter breaker state"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn native_archive_fail_open_preserves_real_archives_and_indexing() {
    // Exercise both installed entry points with the actual archiver. A dead
    // sidecar must preserve split flags, ordered members and the later index
    // operation used by cc-rs, even when that operation is not cacheable.
    let dir = tempfile::tempdir().unwrap();
    let alias = dir.path().join("rabs-ar");
    std::os::unix::fs::symlink(wrap(), &alias).unwrap();
    let mut objects = Vec::new();
    for (symbol, value) in [("first", 17), ("second", 25)] {
        let source = dir.path().join(format!("{symbol}.c"));
        let object = dir.path().join(format!("{symbol}.o"));
        std::fs::write(
            &source,
            format!("int {symbol}(void) {{ return {value}; }}\n"),
        )
        .unwrap();
        let compiled = Command::new("cc")
            .args(["-c", "-fno-lto"])
            .arg(&source)
            .arg("-o")
            .arg(&object)
            .output()
            .expect("native archive regression requires a C compiler");
        assert!(compiled.status.success(), "{compiled:?}");
        objects.push(object);
    }
    let consumer = dir.path().join("consumer.c");
    std::fs::write(
        &consumer,
        b"int first(void); int second(void); int main(void) { return first()+second()==42 ? 0 : 1; }\n",
    )
    .unwrap();

    for (number, options) in [
        vec!["crsD"],
        vec!["-D", "-cqD"],
        vec!["cqD", "-D"],
        vec!["-c", "-q", "-D"],
    ]
    .into_iter()
    .enumerate()
    {
        let stock = dir.path().join(format!("stock-{number}.a"));
        let wrapped = dir.path().join(format!("wrapped-{number}.a"));
        let direct = Command::new("ar")
            .args(&options)
            .arg(&stock)
            .args(&objects)
            .output()
            .expect("native archive regression requires ar");
        assert!(direct.status.success(), "{options:?}: {direct:?}");

        let mut command = if number % 2 == 0 {
            let mut command = Command::new(wrap());
            command.args(["--native-ar", "ar"]);
            command
        } else {
            let mut command = Command::new(&alias);
            command.env("RABS_REAL_AR", "ar");
            command
        };
        let output = command
            .args(&options)
            .arg(&wrapped)
            .args(&objects)
            .envs(wrap_env(dir.path()))
            .output()
            .unwrap();
        assert_eq!(output.status, direct.status, "{options:?}");
        assert_eq!(output.stdout, direct.stdout, "{options:?}");
        assert_eq!(output.stderr, direct.stderr, "{options:?}");
        assert_eq!(
            std::fs::read(&wrapped).unwrap(),
            std::fs::read(&stock).unwrap(),
            "native argv or archive member order changed: {options:?}",
        );

        let indexed = Command::new("ar").arg("sD").arg(&stock).output().unwrap();
        assert!(indexed.status.success(), "{indexed:?}");
        let indexed_wrapped = Command::new(&alias)
            .arg("sD")
            .arg(&wrapped)
            .env("RABS_REAL_AR", "ar")
            .envs(wrap_env(dir.path()))
            .output()
            .unwrap();
        assert_eq!(indexed_wrapped.status, indexed.status);
        assert_eq!(indexed_wrapped.stdout, indexed.stdout);
        assert_eq!(indexed_wrapped.stderr, indexed.stderr);
        assert_eq!(
            std::fs::read(&wrapped).unwrap(),
            std::fs::read(&stock).unwrap(),
        );
        let executable = dir.path().join(format!("consumer-{number}"));
        let linked = Command::new("cc")
            .arg(&consumer)
            .arg(&wrapped)
            .arg("-o")
            .arg(&executable)
            .output()
            .unwrap();
        assert!(linked.status.success(), "{linked:?}");
        assert!(Command::new(executable).status().unwrap().success());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn native_archive_failure_preserves_real_tool_status_and_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("missing-input.a");
    let absent = dir.path().join("missing.o");
    let direct = Command::new("ar")
        .arg("crsD")
        .arg(&archive)
        .arg(&absent)
        .output()
        .expect("native archive regression requires ar");
    assert!(!direct.status.success());
    // GNU ar can leave a partial empty archive on failure. Use the SAME state
    // for both invocations, retaining any original instead of deleting it.
    if archive.exists() {
        std::fs::rename(&archive, dir.path().join("failed-stock.a")).unwrap();
    }
    let wrapped = Command::new(wrap())
        .args(["--native-ar", "ar", "crsD"])
        .arg(&archive)
        .arg(&absent)
        .envs(wrap_env(dir.path()))
        .output()
        .unwrap();
    assert_eq!(wrapped.status, direct.status);
    assert_eq!(wrapped.stdout, direct.stdout);
    assert_eq!(wrapped.stderr, direct.stderr);
}

#[test]
fn exec_preserves_death_by_signal() {
    let dir = tempfile::tempdir().unwrap();
    let fake = write_script(dir.path(), "fake-rustc", "kill -TERM $$\n");
    let mut command = Command::new(wrap());
    command.arg(&fake).args(["--crate-name", "fx"]);
    for (key, value) in wrap_env(dir.path()) {
        command.env(key, value);
    }
    let status = command.fixture_status().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(
        status.signal(),
        Some(libc_sigterm()),
        "signal death visible to the parent exactly as rustc's would be"
    );
}

const fn libc_sigterm() -> i32 {
    15
}

#[test]
fn streaming_is_unbuffered_by_construction_10mb_stderr() {
    let dir = tempfile::tempdir().unwrap();
    // 10 MiB of stderr via exec'd real chain: byte count must survive.
    let fake = write_script(
        dir.path(),
        "fake-rustc",
        "dd if=/dev/zero bs=1048576 count=10 2>/dev/null | tr '\\0' 'e' >&2\n",
    );
    let mut command = Command::new(wrap());
    command.arg(&fake).arg("--emit=metadata");
    for (key, value) in wrap_env(dir.path()) {
        command.env(key, value);
    }
    let output = command.fixture_output().unwrap();
    // Report what actually happened: a bare `assert!` here said only
    // "false", which is useless for an intermittent failure. This one is
    // flaky (~1 run in 12 on a busy fleet worker) and the exit status is
    // the whole question — a signal death means the pipeline in the fake
    // rustc died, an exit code means the wrapper propagated a failure.
    use std::os::unix::process::ExitStatusExt;
    assert!(
        output.status.success(),
        "wrapper exited non-zero streaming 10 MiB of stderr: code={:?} signal={:?} \
         stderr_len={} stdout_len={}",
        output.status.code(),
        output.status.signal(),
        output.stderr.len(),
        output.stdout.len()
    );
    assert_eq!(output.stderr.len(), 10 * 1048576, "every byte arrived");
}

#[test]
fn probes_skip_state_entirely() {
    let dir = tempfile::tempdir().unwrap();
    let fake = write_script(dir.path(), "fake-rustc", "echo probe-ok\n");
    let breaker = dir.path().join("breaker");
    let mut command = Command::new(wrap());
    command.arg(&fake).arg("-vV");
    command.env("RABS_BREAKER_FILE", &breaker);
    command.env("RABS_SOCKET_PATH", dir.path().join("absent.sock"));
    let output = command.fixture_output().unwrap();
    assert!(output.status.success());
    assert!(
        !breaker.exists(),
        "a probe must not touch breaker state at all"
    );
}

#[test]
fn busy_breaker_in_another_process_does_not_block_compiler_exec() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("compiler-ran");
    let fake = write_script(
        dir.path(),
        "fake-rustc",
        "printf ran > \"$RABS_TEST_COMPILER_MARKER\"\nexit 42\n",
    );
    let guard = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(dir.path().join("breaker.lock"))
        .unwrap();
    guard.try_lock().unwrap();

    let mut child = Command::new(wrap())
        .arg(&fake)
        .args(["--crate-name", "fx"])
        .envs(wrap_env(dir.path()))
        .env("RABS_TEST_COMPILER_MARKER", &marker)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .fixture_spawn()
        .unwrap();
    // A watchdog, not a latency benchmark: a blocking lock must not hang
    // the whole test runner. The parent retains the lock until child exit.
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            drop(guard);
            let _ = child.kill();
            let _ = child.wait();
            panic!("wrapper waited for another process's breaker lock");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(42));
    assert_eq!(std::fs::read(&marker).unwrap(), b"ran");
    assert!(!dir.path().join("breaker").exists());
    drop(guard);

    // After the holder exits, a fresh wrapper may consult and record the
    // absent daemon normally. A stale lock file must not strand it open.
    let status = Command::new(wrap())
        .arg(&fake)
        .args(["--crate-name", "fx"])
        .envs(wrap_env(dir.path()))
        .env("RABS_TEST_COMPILER_MARKER", &marker)
        .stdin(Stdio::null())
        .fixture_status()
        .unwrap();
    assert_eq!(status.code(), Some(42));
    let state = std::fs::read(dir.path().join("breaker")).unwrap();
    assert_eq!(
        rabs_protocol::wrapper_breaker::decode_state(&state).unwrap(),
        rabs_protocol::wrapper_breaker::BreakerState::Closed {
            consecutive_failures: 1,
        }
    );
}

#[test]
fn daemon_dead_fails_open_fast_and_breaker_opens_per_model() {
    let dir = tempfile::tempdir().unwrap();
    let fake = write_script(dir.path(), "fake-rustc", "exit 0\n");
    let envs = wrap_env(dir.path());
    // Default policy opens after 3 consecutive failures. (Wall-clock
    // budgets are NOT asserted here: this suite runs in parallel with
    // a cargo-build test on a contended host — observed 71s of pure
    // process-scheduling starvation. Latency is enforced by the
    // release-profile overhead gate under controlled conditions; THIS
    // test owns the breaker-model semantics.)
    for _ in 0..3 {
        let mut command = Command::new(wrap());
        command
            .arg(&fake)
            .args(["--crate-name", "fx"])
            .stdin(Stdio::null());
        for (key, value) in &envs {
            command.env(key, value);
        }
        assert!(
            command.fixture_status().unwrap().success(),
            "fail-open held"
        );
    }
    let state = std::fs::read(dir.path().join("breaker")).unwrap();
    let decoded = rabs_protocol::wrapper_breaker::decode_state(&state).unwrap();
    assert!(
        matches!(
            decoded,
            rabs_protocol::wrapper_breaker::BreakerState::Open { .. }
        ),
        "3 failures must open the breaker: {decoded:?}"
    );
    // Open breaker: still fail-open, still success, state stays open.
    let mut command = Command::new(wrap());
    command
        .arg(&fake)
        .args(["--crate-name", "fx"])
        .stdin(Stdio::null());
    for (key, value) in &envs {
        command.env(key, value);
    }
    assert!(command.fixture_status().unwrap().success());
    let decoded = rabs_protocol::wrapper_breaker::decode_state(
        &std::fs::read(dir.path().join("breaker")).unwrap(),
    )
    .unwrap();
    assert!(
        matches!(
            decoded,
            rabs_protocol::wrapper_breaker::BreakerState::Open { .. }
        ),
        "skip-to-local must not rewrite the open state: {decoded:?}"
    );
}

/// A bound socket is not a service-readiness acknowledgment. Spend the
/// fixture's existing startup budget on one real hello/status exchange before
/// asserting the wrapper's unchanged 25ms/50ms steady-state breaker policy.
fn confirm_daemon_ready(
    stream: std::os::unix::net::UnixStream,
    deadline: Instant,
) -> std::io::Result<()> {
    use std::io::{self, BufRead, BufReader, Write};

    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "daemon startup deadline"))
    };
    let mut stream = BufReader::new(stream);
    for (request, expected) in [
        (
            "{\"kind\":\"hello\",\"transport\":{\"minimum_compatible\":1,\"current\":1},\"application\":{\"minimum_compatible\":1,\"current\":1}}\n",
            "hello-ok",
        ),
        ("{\"kind\":\"status\"}\n", "coord-status"),
    ] {
        stream.get_mut().set_write_timeout(Some(remaining()?))?;
        stream.get_mut().write_all(request.as_bytes())?;
        let mut frame = Vec::new();
        // Each read spends the remaining original deadline. Neither trickled
        // bytes nor coalesced hello/status replies renew the startup budget.
        loop {
            stream.get_mut().set_read_timeout(Some(remaining()?))?;
            let bytes = stream.fill_buf()?;
            if bytes.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete daemon startup frame",
                ));
            }
            let newline = bytes.iter().position(|byte| *byte == b'\n');
            let count = newline.map_or(bytes.len(), |offset| offset + 1);
            if frame.len() + count > 16 * 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "oversized daemon startup frame",
                ));
            }
            frame.extend_from_slice(&bytes[..count]);
            stream.consume(count);
            if newline.is_some() {
                break;
            }
        }
        let value: serde_json::Value = serde_json::from_slice(&frame)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if value["kind"] != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected daemon startup response",
            ));
        }
        remaining()?;
    }
    Ok(())
}

#[test]
fn bound_socket_without_protocol_readiness_is_not_a_healthy_daemon() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    // This real bound endpoint satisfies the former exists() check, but must
    // not satisfy readiness with a malformed, partial, or missing response.
    for response in [
        b"".as_slice(),
        b"{}\n",
        b"{\"kind\":\"hello-ok\"}",
        b"{\"kind\":\"hello-ok\"}\n{\"kind\":\"wrong-status\"}\n",
        b"{\"kind\":\"hello-ok\"}\n{\"kind\":\"coord-status\"}\n",
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("not-ready.sock");
        let listener = UnixListener::bind(&path).unwrap();
        assert!(
            path.exists(),
            "old socket-existence readiness would succeed"
        );
        let client = UnixStream::connect(&path).unwrap();
        let (server, _) = listener.accept().unwrap();
        let peer = std::thread::spawn(move || {
            let mut server = BufReader::new(server);
            let mut hello = String::new();
            server.read_line(&mut hello).unwrap();
            assert!(hello.contains("\"kind\":\"hello\""));
            server.get_mut().write_all(response).unwrap();
            // The complete two-frame controls wait for the actual status query.
            if response.contains(&b'\n') && response.starts_with(b"{\"kind\":\"hello-ok\"}\n") {
                let mut status = String::new();
                server.read_line(&mut status).unwrap();
                assert_eq!(status, "{\"kind\":\"status\"}\n");
            }
        });
        let result = confirm_daemon_ready(client, Instant::now() + Duration::from_secs(5));
        peer.join().unwrap();
        assert_eq!(
            result.is_ok(),
            response.ends_with(b"{\"kind\":\"coord-status\"}\n")
        );
    }
    let (client, _unresponsive) = UnixStream::pair().unwrap();
    let result = confirm_daemon_ready(client, Instant::now() + Duration::from_millis(20));
    assert!(matches!(
        result.unwrap_err().kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ));
}

#[test]
fn daemon_alive_consult_succeeds_and_breaker_stays_closed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("rabsd.sock");
    let marker = dir.path().join("rabsd.boot");
    struct OwnedDaemon {
        child: Child,
        log: std::path::PathBuf,
    }
    impl Drop for OwnedDaemon {
        fn drop(&mut self) {
            if self.child.try_wait().ok().flatten().is_none() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
            if std::thread::panicking() {
                eprintln!(
                    "live-daemon evidence: {:?}",
                    std::fs::read_to_string(&self.log)
                );
            }
        }
    }
    let log = dir.path().join("daemon.log");
    let child = Command::new(rabsd_bin())
        .env("RABS_SOCKET_PATH", &socket)
        .env("RABS_BOOT_MARKER", &marker)
        .env("RABS_STATE_DIR", dir.path().join("state"))
        .env("RABS_CONFIG", "/nonexistent-rabs-config")
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .fixture_spawn()
        .expect("spawn rabsd");
    let mut daemon = OwnedDaemon { child, log };
    let deadline = Instant::now() + Duration::from_secs(10);
    let connected = loop {
        assert!(
            daemon.child.try_wait().unwrap().is_none(),
            "daemon exited before readiness"
        );
        assert!(Instant::now() < deadline, "daemon startup deadline expired");
        match std::os::unix::net::UnixStream::connect(&socket) {
            Ok(stream) => break stream,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(error) => panic!("daemon startup connect: {error}"),
        }
    };
    confirm_daemon_ready(connected, deadline).expect("daemon must actually answer hello/status");

    let fake = write_script(
        dir.path(),
        "fake-rustc",
        "printf '%s' \"$RABS_TEST_BINARY_ENV\"\nexit 0\n",
    );
    let breaker = dir.path().join("breaker");
    let read_breaker = || match std::fs::read(&breaker) {
        Ok(bytes) => rabs_protocol::wrapper_breaker::decode_state(&bytes)
            .expect("published breaker state must be valid"),
        // Successful consults can keep the initial fresh state implicit. The
        // daemon receipts below separately prove that every consult happened.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            rabs_protocol::wrapper_breaker::BreakerState::fresh()
        }
        Err(error) => panic!("read breaker state: {error}"),
    };
    let raw_value = b"binary-\xff\xfe";
    let mut observations = Vec::new();
    for iteration in 0..5 {
        let mut command = Command::new(wrap());
        command.arg(&fake).args(["--crate-name", "fx"]);
        command.env("RABS_BREAKER_FILE", &breaker);
        command.env("RABS_SOCKET_PATH", &socket);
        // Exercise observation, not merely the daemon-dead early return.
        // Neither unrelated values, Cargo values, nor non-UTF-8 names
        // may make enumeration panic or rewrite the compiler environment.
        command.env(
            "RABS_TEST_BINARY_ENV",
            OsString::from_vec(raw_value.to_vec()),
        );
        command.env(
            "CARGO_RABS_BINARY_ENV",
            OsString::from_vec(raw_value.to_vec()),
        );
        command.env(OsString::from_vec(b"RABS_TEST_\xff".to_vec()), "untouched");
        let started = Instant::now();
        let output = command.fixture_output().unwrap();
        let state = read_breaker();
        observations.push((iteration, started.elapsed(), state));
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(output.stdout.as_slice(), raw_value);
        assert_eq!(
            state,
            rabs_protocol::wrapper_breaker::BreakerState::fresh(),
            "successful consult must keep the breaker closed-fresh; observations={observations:?}"
        );
    }
    let decoded = read_breaker();
    assert_eq!(
        decoded,
        rabs_protocol::wrapper_breaker::BreakerState::fresh(),
        "successful consults keep the breaker closed-fresh; observations={observations:?}"
    );
    let receipts =
        std::fs::read_to_string(dir.path().join("state/shadow-receipts.ndjson")).unwrap();
    assert_eq!(
        receipts.lines().count(),
        5,
        "every tested invocation must reach the real daemon"
    );

    Command::new("kill")
        .args(["-TERM", &daemon.child.id().to_string()])
        .fixture_status()
        .unwrap();
    assert_eq!(daemon.child.wait().unwrap().code(), Some(0));
}

#[test]
fn interposition_build_is_byte_identical_with_and_without_wrapper() {
    // THE fixtures-unchanged proof: a real cargo build of a fixture
    // crate produces byte-identical artifacts with the wrapper
    // interposed (shadow pass-through) and without it. Daemon-dead
    // here — interposition must be inert even in the worst case.
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("fx");
    std::fs::create_dir_all(source.join("src")).unwrap();
    std::fs::write(
        source.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(source.join("src/main.rs"), "fn main() {}\n").unwrap();

    // ONE target path for both arms (a different target dir embeds
    // different object paths in the binary — that would test the
    // filesystem, not the wrapper): build plain, save bytes, wipe the
    // scratch target, build wrapped, compare.
    let target = dir.path().join("t");
    let build = |wrapper: Option<&str>| -> Vec<u8> {
        let mut command = Command::new(env!("CARGO"));
        command
            .args(["build", "--offline"])
            .current_dir(&source)
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_INCREMENTAL", "0")
            .env("RABS_BREAKER_FILE", dir.path().join("breaker"))
            .env("RABS_SOCKET_PATH", dir.path().join("absent.sock"));
        match wrapper {
            Some(wrapper) => command.env("RUSTC_WRAPPER", wrapper),
            None => command.env_remove("RUSTC_WRAPPER"),
        };
        let output = command.fixture_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::read(target.join("debug/fx")).unwrap()
    };

    let without_wrapper = build(None);
    std::fs::remove_dir_all(&target).unwrap(); // scratch target, test-owned
    let with_wrapper = build(Some(wrap()));
    assert_eq!(
        with_wrapper, without_wrapper,
        "interposed shadow wrapper must be byte-inert"
    );
}
