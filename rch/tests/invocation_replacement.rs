//! Black-box ordinary remote-test replacement contracts through the real RCH CLI.
//! These are native local-fallback and refusal tests, not live worker evidence.
//! Each case owns its HOME/config/project/guard and retains files for inspection;
//! no real daemon, hooks, worker configuration or optional RABS cache is used.
#![cfg(target_os = "linux")]

use serde_json::Value;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Fixture {
    root: PathBuf,
    project: PathBuf,
    calls: AtomicUsize,
}

struct Run {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    elapsed: Duration,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("rch-invocation-parity-")
            .tempdir()
            .unwrap()
            .keep();
        let project = root.join("project with spaces");
        for dir in ["home", "config", "state", "cache", "guard"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        fs::create_dir(&project).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join("guard"), fs::Permissions::from_mode(0o700)).unwrap();
        let fixture = Self {
            root,
            project,
            calls: AtomicUsize::new(0),
        };
        fixture.configure("hybrid", true);
        fixture
    }

    fn configure(&self, role: &str, allow_fallback: bool) {
        let guard = toml::Value::String(self.root.join("guard").display().to_string());
        // Explicit fixture authorization for the retained native parity cases.
        // The new original-tool gate must not depend on a Job exception.
        let mut allowed = rch_common::types::BUILTIN_EXECUTION_BASES
            .iter()
            .map(|tool| toml::Value::String((*tool).into()))
            .collect::<Vec<_>>();
        allowed.extend(
            ["sh", "printf", "rtk", "pytest", "a tool with spaces"]
                .map(|tool| toml::Value::String(tool.into())),
        );
        allowed.push(toml::Value::String(["py", "thon3"].concat()));
        let allowed = toml::Value::Array(allowed);
        fs::write(
            self.root.join("config/config.toml"),
            format!(
                "[general]\nenabled = true\nrole = {role:?}\n\
                 [compilation]\nallow_local_fallback = {allow_fallback}\n\
                 [jobs]\nlocal_guard_root = {guard}\nshared_workspaces = []\n\
                 [execution]\nallowlist = {allowed}\n\
                 [environment]\nallowlist = ['RUN_RECORD', 'GUARD_RECORD']\n"
            ),
        )
        .unwrap();
        fs::write(self.root.join("config/workers.toml"), "workers = []\n").unwrap();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rch"));
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("RCH_CONFIG_DIR", self.root.join("config"))
            .env("RCH_STATE_HOME", self.root.join("state"))
            .env("RCH_NO_SELF_HEALING", "1")
            .env("RCH_DAEMON_INSTALLS_HOOKS", "0")
            .env("RCH_NO_UPDATE_CHECK", "1")
            .env("RCH_LOG_LEVEL", "error")
            .env("NO_COLOR", "1")
            .current_dir(&self.project)
            .arg("--no-self-healing");
        command
    }

    fn exec(&self) -> Command {
        let mut command = self.command();
        command.args(["exec", "--verification"]);
        command
    }

    fn run(&self, command: &mut Command, input: &[u8]) -> Run {
        self.run_with_control(command, input, |_, _| {})
    }

    fn run_with_control(
        &self,
        command: &mut Command,
        input: &[u8],
        mut control: impl FnMut(&std::process::Child, Duration),
    ) -> Run {
        // A hook optimization miss legitimately exits zero with no stdout.
        // Keep its bounded diagnostic explanation in the owned fixture instead
        // of losing the distinction between parser startup, timeout and grammar.
        // Workload invocations retain their exact binary stderr contract.
        let hook_request = command.get_args().eq(["--no-self-healing"])
            && serde_json::from_slice::<Value>(input)
                .is_ok_and(|value| value["hook_event_name"] == "PreToolUse");
        if hook_request {
            command.env("RCH_LOG_TARGETS", "rch::hook::planner_failure=debug");
        }
        let id = self.calls.fetch_add(1, Ordering::Relaxed);
        let stdout = self.root.join(format!("{id}.stdout"));
        let stderr = self.root.join(format!("{id}.stderr"));
        // Use a real input file so a PTY backpressure defect cannot block the
        // harness itself in a synchronous pipe write before its deadline loop.
        let stdin = self.root.join(format!("{id}.stdin"));
        fs::write(&stdin, input).unwrap();
        command
            .stdin(File::open(stdin).unwrap())
            .stdout(File::create(&stdout).unwrap())
            .stderr(File::create(&stderr).unwrap());
        let start = Instant::now();
        let mut child = command.spawn().expect("spawn real RCH CLI");
        let deadline = start + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            control(&child, start.elapsed());
            if Instant::now() >= deadline {
                // Signal only our unreaped CLI child. Its guard owns workload
                // teardown; do not kill by executable name or guessed group.
                let pid =
                    rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
                let stop_deadline = Instant::now() + Duration::from_secs(5);
                while child.try_wait().unwrap().is_none() && Instant::now() < stop_deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if child.try_wait().unwrap().is_none() {
                    let _ = child.kill();
                }
                let _ = child.wait();
                panic!(
                    "RCH invocation exceeded deadline; evidence: {}",
                    self.root.display()
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let result = Run {
            status,
            stdout: fs::read(stdout).unwrap(),
            stderr: fs::read(stderr).unwrap(),
            elapsed: start.elapsed(),
        };
        if hook_request && result.stdout.is_empty() {
            eprintln!(
                "hook returned unchanged after {:?}; fixture={}; input={}; diagnostics={}",
                result.elapsed,
                self.root.display(),
                String::from_utf8_lossy(input),
                String::from_utf8_lossy(&result.stderr),
            );
        }
        result
    }

    fn result(&self, path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap_or_else(|error| {
            panic!(
                "missing result {}: {error}; evidence {}",
                path.display(),
                self.root.display()
            )
        }))
        .expect("one complete JSON result document")
    }

    fn assert_local_result(&self, path: &Path, outcome: &str, exit: i32) {
        let result = self.result(path);
        assert_eq!(result["api_version"], "1.0");
        assert_eq!(result["location"], "local");
        assert_eq!(result["outcome"], outcome);
        assert_eq!(result["remote_exit_code"], exit);
        assert!(result.get("worker_id").is_none_or(Value::is_null));
        assert!(
            result["fallback_reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty())
        );
    }

    fn assert_guard_reclaimed(&self) {
        let jobs = self.root.join("guard/jobs");
        assert_eq!(
            fs::read_dir(jobs).unwrap().count(),
            0,
            "completed local jobs leave no live scratch"
        );
    }
}

fn assert_hook_inert(fixture: &Fixture, command: &str) {
    let request = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": {"command": command, "timeout": 120000, "description": "mixed native/shared regression"},
        "cwd": fixture.project,
    });
    let output = fixture.run(
        &mut fixture.command(),
        &serde_json::to_vec(&request).unwrap(),
    );
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(
        output.stdout.is_empty(),
        "retired hook emitted output for {command}: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "retired hook performed work for {command}: {:?}",
        output.stderr
    );
    assert!(!fixture.root.join("state/job-leases").exists());
}

#[test]
fn shell_e2e_validator_requires_exact_native_policy_and_authored_command() {
    let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/lib/e2e_common.sh");
    let command = "cargo test -- 'literal ; $HOME'";
    let ordinary = format!("rch exec -- {command}");
    let strict = format!("rch exec --require-remote -- {command}");
    let shared = format!("rch exec --verification --require-remote -- {command}");
    let extra_stage = format!("{strict}; printf injected");
    for (delegated, policy, accepted) in [
        (ordinary.as_str(), "0", true),
        (ordinary.as_str(), "", true),
        (strict.as_str(), "1", true),
        (strict.as_str(), "TrUe", true),
        (strict.as_str(), "yes", true),
        (strict.as_str(), "ON", true),
        (ordinary.as_str(), "1", false),
        (strict.as_str(), "0", false),
        (shared.as_str(), "1", false),
        (extra_stage.as_str(), "1", false),
        ("rch exec --require-remote -- cargo check", "1", false),
    ] {
        // Only invoke the assertion helper, never the supplied workload.
        let output = Command::new("/bin/bash")
            .args([
                "--noprofile",
                "--norc",
                "-c",
                "source \"$1\"; e2e_assert_native_rewrite \"$2\" \"$3\" \"$4\"",
                "validator",
            ])
            .arg(&helper)
            .args([command, delegated, policy])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            accepted,
            "{policy}: {delegated}: {:?}",
            output.stderr
        );
        assert!(
            output.stdout.is_empty(),
            "validator must never execute shell input"
        );
        if !accepted {
            assert!(String::from_utf8_lossy(&output.stderr).contains("Hook rewrite mismatch"));
        }
    }
}

#[test]
fn saved_time_e2e_requires_exact_test_execution_not_interleaved_console_text() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/e2e_bd-zked.sh");
    // These are explicit Cargo-result fixtures, not daemon/unit-test passes.
    // The complete shell scenario separately runs the actual Rust assertion.
    let harness = r#"
source "$1"
tmp_root="$2"
PROJECT_ROOT="$tmp_root"
LOG_FILE="$tmp_root/scenario.jsonl"
log_json() { :; }
die() { printf '%s\n' "$*" >&2; exit 1; }
cargo() {
    printf '%s\n' "$*" > "$tmp_root/cargo-argv"
    [[ "$*" == 'test --locked -p rchd --bin rchd -- history::tests::test_saved_time_stats_no_negative_savings --exact' ]] || return 88
    printf '%s\n' "$FIXTURE_OUTPUT"
    printf '%s\n' 'retained Cargo diagnostic' >&2
    return "$FIXTURE_EXIT"
}
test_no_negative_savings
"#;
    for (name, stdout, code, accepted) in [
        (
            "pass",
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 638 filtered out; finished in 0.00s",
            "0",
            true,
        ),
        (
            "empty",
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 639 filtered out; finished in 0.00s",
            "0",
            false,
        ),
        (
            "ignored",
            "test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 638 filtered out; finished in 0.00s",
            "0",
            false,
        ),
        (
            "wrong-count",
            "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 637 filtered out; finished in 0.00s",
            "0",
            false,
        ),
        (
            "failed",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 638 filtered out; finished in 0.00s",
            "101",
            false,
        ),
        (
            "false-success",
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 638 filtered out; finished in 0.00s",
            "101",
            false,
        ),
        ("missing", "unrelated test passed", "0", false),
    ] {
        let directory = tempfile::tempdir().unwrap();
        // A parallel --nocapture run may split this cosmetic harness line.
        // The old grep rejects it despite a successful suite; it is no longer
        // used as permission to skip executing the exact named assertion.
        fs::write(directory.path().join("saved-time-tests.log"),
            "test history::tests::test_saved_time_stats_no_negative_savings ... tracing output\n\
             more tracing\nok\ntest result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 632 filtered out; finished in 0.00s\n").unwrap();
        let output = Command::new("/bin/bash")
            .args(["--noprofile", "--norc", "-c", harness, "saved-time-fixture"])
            .arg(&script)
            .arg(directory.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("FIXTURE_OUTPUT", stdout)
            .env("FIXTURE_EXIT", code)
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            accepted,
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            directory.path().join("cargo-argv").exists(),
            "{name}: exact test was never invoked"
        );
        assert_eq!(
            fs::read_to_string(directory.path().join("no-negative-savings.log")).unwrap(),
            format!("{stdout}\n")
        );
        assert_eq!(
            fs::read_to_string(directory.path().join("no-negative-savings.stderr")).unwrap(),
            "retained Cargo diagnostic\n"
        );
    }
}

#[test]
fn shell_e2e_clock_converts_fraction_width_instead_of_guessing_digit_units() {
    let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/lib/e2e_common.sh");
    // Deliberate clock-provider fixtures, not elapsed-time/performance claims.
    // The valid fractional cases must not silently use the Python fallback.
    let harness = r#"
source "$1"
date() {
    if [[ "$1" == '+%s' ]]; then
        printf '%s\n' "$CLOCK_SECONDS"
    else
        printf '%s\n' "$CLOCK_SAMPLE"
        return "$CLOCK_STATUS"
    fi
}
python3() { printf '%s\n' '1700000000789'; }
if [[ "$NO_PYTHON" == 1 ]]; then
    unset -f python3
    PATH=/no-executables
fi
e2e_now_ms
"#;
    for (sample, no_python, date_status, seconds, expected) in [
        (
            "1700000000.123456789",
            false,
            "0",
            "1700000000",
            Some("1700000000123\n"),
        ),
        (
            "1700000000.000000001",
            false,
            "0",
            "1700000000",
            Some("1700000000000\n"),
        ),
        (
            "1700000000.999999999",
            false,
            "0",
            "1700000000",
            Some("1700000000999\n"),
        ),
        ("0000000008.009000000", false, "0", "8", Some("8009\n")),
        (
            "1700000000123456789",
            false,
            "0",
            "1700000000",
            Some("1700000000789\n"),
        ),
        (
            "1700000000.%N",
            false,
            "0",
            "1700000000",
            Some("1700000000789\n"),
        ),
        (
            "1700000000.123456",
            false,
            "0",
            "1700000000",
            Some("1700000000789\n"),
        ),
        (
            "9223372036854775808.123456789",
            false,
            "0",
            "1700000000",
            Some("1700000000789\n"),
        ),
        (
            "1700000000.123456789",
            false,
            "1",
            "1700000000",
            Some("1700000000789\n"),
        ),
        (
            "1700000000.%N",
            true,
            "0",
            "1700000000",
            Some("1700000000000\n"),
        ),
        ("1700000000.%N", true, "0", "not-a-clock", None),
    ] {
        let output = Command::new("/bin/bash")
            .args(["--noprofile", "--norc", "-c", harness, "clock"])
            .arg(&helper)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("CLOCK_SAMPLE", sample)
            .env("CLOCK_STATUS", date_status)
            .env("CLOCK_SECONDS", seconds)
            .env("NO_PYTHON", if no_python { "1" } else { "0" })
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            expected.is_some(),
            "{sample}: {:?}",
            output.stderr
        );
        assert_eq!(output.stdout, expected.unwrap_or("").as_bytes(), "{sample}");
        assert!(output.stderr.is_empty(), "{sample}: {:?}", output.stderr);
    }
}

#[test]
fn retired_hook_leaves_mixed_commands_and_argument_literals_untouched() {
    let fixture = Fixture::new();
    for command in [
        "pytest -q | tee log; cargo test",
        "pytest -q && cargo test",
        "cargo test && pytest -q",
        "cd 'web dir' && pytest -q && cargo check",
        "cargo check && cargo test",
        "pytest || node --import setup.mjs --test t.cjs",
        "rtk run 'pytest && cargo test' && cargo check",
        "X='literal ; $HOME' pytest && cargo test",
    ] {
        assert_hook_inert(&fixture, command);
    }
}

#[test]
fn retired_hook_does_not_interpret_redirects_or_execution_allowlists() {
    let fixture = Fixture::new();
    for source in [
        "cargo >log test && pytest",
        "node --import setup.mjs --test t.cjs | tee log; cargo test",
    ] {
        assert_hook_inert(&fixture, source);
    }
    let config_path = fixture.root.join("config/config.toml");
    let mut config: toml::Value =
        toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["execution"]["allowlist"] = toml::Value::Array(vec![toml::Value::String("go".into())]);
    fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();
    for source in [
        "cargo >log test && pytest",
        "cargo 2>errors test && pytest",
        "node --import setup.mjs --test t.cjs | tee log; pytest",
    ] {
        assert_hook_inert(&fixture, source);
    }
}

#[test]
fn untouched_shell_controls_exit_argv_cwd_and_streams_after_retired_hook() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let tools = fixture.root.join("tools");
    fs::create_dir(&tools).unwrap();
    fs::create_dir(fixture.project.join("child dir")).unwrap();
    // Explicit executables are shell-semantics witnesses, not worker mocks
    // presented as live remote execution. An empty response comes from the
    // real compiled RCH hook; no actual Cargo/Python workload is launched.
    let body = r#"#!/usr/bin/python3
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
if Path(sys.argv[0]).name == 'rch':
    assert args[0] == 'exec'
    cut = args.index('--')
    options, args = args[1:cut], args[cut+1:]
    with open(os.environ['CALLS'], 'a') as log:
        log.write(json.dumps({'options': options, 'argv': args}) + '\n')
else:
    args = [Path(sys.argv[0]).name, *args]
    with open(os.environ['CALLS'], 'a') as log:
        log.write(json.dumps({'options': [], 'argv': args}) + '\n')
report = {'argv': args, 'cwd': os.getcwd(), 'X': os.getenv('X')}
sys.stdout.buffer.write(json.dumps(report, sort_keys=True).encode() + b'\x00\xff')
sys.stderr.buffer.write(b'err\x00\xff')
sys.exit(23 if '--fail' in args else 0)
"#;
    for name in ["rch", "pytest", "cargo"] {
        let path = tools.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let calls = fixture.root.join("calls.jsonl");
    for (source, expected_calls) in [
        ("pytest -q && cargo test", 2),
        ("cargo test && pytest -q", 2),
        ("pytest --fail && cargo test", 1),
        ("cargo test --fail || pytest -q", 2),
        (
            "cd 'child dir' && X='literal ; $HOME' pytest '' 'two words' && cargo test",
            2,
        ),
        ("pytest -q | /bin/cat; cargo test", 2),
    ] {
        assert_hook_inert(&fixture, source);
        let run_shell = |command: &str| {
            Command::new("/bin/bash")
                .args(["--noprofile", "--norc", "-c", command])
                .env_clear()
                .env("PATH", format!("{}:/usr/bin:/bin", tools.display()))
                .env("CALLS", &calls)
                .current_dir(&fixture.project)
                .output()
                .unwrap()
        };
        let before = fs::read_to_string(&calls)
            .unwrap_or_default()
            .lines()
            .count();
        let output = run_shell(source);
        assert_eq!(
            output.status.code(),
            Some(if source.starts_with("pytest --fail") {
                23
            } else {
                0
            }),
            "{source}"
        );
        assert_eq!(
            output.stderr,
            b"err\0\xff".repeat(expected_calls),
            "{source}"
        );
        assert!(
            output.stdout.ends_with(b"\0\xff"),
            "binary stdout must pass through: {source}"
        );
        let records: Vec<Value> = fs::read_to_string(&calls)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len() - before, expected_calls, "{source}");
        assert!(
            records[before..]
                .iter()
                .all(|record| record["options"] == serde_json::json!([]))
        );
        if source.contains("child dir") {
            assert_eq!(
                records[before]["argv"],
                serde_json::json!(["pytest", "", "two words"])
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(stdout.contains("child dir") && stdout.contains("literal ; $HOME"));
        }
    }
    assert!(!fixture.root.join("state/job-leases").exists());
}

#[test]
fn rtk_hook_preserves_exact_literal_export_event_and_controls() {
    let fixture = Fixture::new();
    // Keep the sanitized production command and tool-input fields exact. The
    // request cwd is rebound to our real fixture: hook policy is loaded from
    // that directory, and the historical code1 path is not present on CI.
    // Only planning runs; no authored command or historical operand is executed.
    let event = br#"{"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "rtk run -c 'export GOTOOLCHAIN=local GOSUMDB=off GOFLAGS=-mod=mod GOPROXY=file:///mnt/vibe-coding-share/scratch/rch-rtk-live-01a1387e-20261015T044808Z-00d4c2/module-proxy RCH_ACCEPT_LITERAL='\"'\"'literal value ; $HOME \u4e2d\u6587'\"'\"'; /usr/local/go/bin/go test -v -count=1 ./...'", "timeout": 120000, "description": "bounded RCH RTK deployment acceptance"}, "cwd": "/mnt/vibe-coding-share/scratch/rch-rtk-live-01a1387e-20261015T044808Z-00d4c2"}"#;
    let original: Value = serde_json::from_slice(event).unwrap();
    let exact = original["tool_input"]["command"].as_str().unwrap();
    for (index, command) in [
        exact.to_owned(),
        exact.replacen("rtk run -c ", "rtk run ", 1),
        exact.replacen("rtk run -c ", "rtk proxy sh -c ", 1),
        "rtk run 'export GOTOOLCHAIN=local; /usr/local/go/bin/go test -v -count=1 ./...'".into(),
        "rtk run -c '/usr/local/go/bin/go test -v -count=1 ./...'".into(),
    ]
    .into_iter()
    .enumerate()
    {
        let mut request = original.clone();
        request["tool_input"]["command"] = command.clone().into();
        request["cwd"] = fixture.project.to_string_lossy().into_owned().into();
        if index == 0 {
            assert_eq!(request["tool_input"], original["tool_input"]);
        }
        let input = serde_json::to_vec(&request).unwrap();
        let output = fixture.run(fixture.command().env("RCH_REQUIRE_REMOTE", "1"), &input);
        assert!(output.status.success(), "{:?}", output.stderr);
        assert!(
            output.stdout.is_empty(),
            "retired hook changed RTK event {index}"
        );
        assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    }
    assert!(!fixture.root.join("state/job-leases").exists());
}

#[test]
fn rtk_proxy_hook_preserves_exact_export_and_conditional_event() {
    let fixture = Fixture::new();
    // Exact 548-byte supplied event (SHA256 89ffcbea...e0a634). Planning only;
    // the historical cwd and file:// proxy operands must never be executed.
    let event = br#"{"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "rtk proxy sh -c 'export GOTOOLCHAIN=local GOSUMDB=off GOFLAGS=-mod=mod GOPROXY=file:///mnt/vibe-coding-share/scratch/rch-rtk-live-01a1387e-20261015T044808Z-00d4c2/module-proxy RCH_ACCEPT_LITERAL='\"'\"'literal value ; $HOME \u4e2d\u6587'\"'\"'; go test -v -count=1 ./... && node --test probe.test.cjs'", "timeout": 120000, "description": "bounded RCH RTK deployment acceptance"}, "cwd": "/mnt/vibe-coding-share/scratch/rch-rtk-live-01a1387e-20261015T044808Z-00d4c2"}"#;
    assert_eq!(event.len(), 548);
    let original: Value = serde_json::from_slice(event).unwrap();
    let mut request = original.clone();
    request["cwd"] = fixture.project.to_string_lossy().into_owned().into();
    assert_eq!(request["tool_input"], original["tool_input"]);
    let output = fixture.run(
        fixture.command().env("RCH_REQUIRE_REMOTE", "1"),
        &serde_json::to_vec(&request).unwrap(),
    );
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(
        output.stdout.is_empty(),
        "retired hook changed conditional RTK event"
    );
    assert!(output.stderr.is_empty());
    assert!(!fixture.root.join("state/job-leases").exists());
}

#[test]
fn literal_argv_cwd_environment_and_nonzero_exit_are_not_replayed() {
    let fixture = Fixture::new();
    let result = fixture.root.join("result.json");
    let cwd = fixture.project.join("sub directory");
    fs::create_dir(&cwd).unwrap();
    let literal = "a b; $(touch should-not-exist)\n'\"";
    let code = "import os,sys; open('executions','ab').write(b'x'); sys.stdout.buffer.write((os.getcwd()+'\\0'+os.environ['VALUE']+'\\0'+os.environ['EMPTY']+'\\0'+sys.argv[1]).encode()); sys.exit(7)";
    let output = fixture.run(
        fixture
            .exec()
            .arg("--cwd")
            .arg(&cwd)
            .args(["--env", "VALUE=a=b c", "--env", "EMPTY="])
            .arg("--json-result")
            .arg(&result)
            .args(["--", "/usr/bin/python3", "-I", "-c", code, literal]),
        b"",
    );
    assert_eq!(
        output.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout,
        format!("{}\0a=b c\0\0{literal}", cwd.display()).as_bytes()
    );
    assert_eq!(fs::read(cwd.join("executions")).unwrap(), b"x");
    assert!(!cwd.join("should-not-exist").exists());
    fixture.assert_local_result(&result, "completed", 7);
    fixture.assert_guard_reclaimed();
}

#[test]
fn native_streams_preserve_binary_bytes_and_stdin_eof() {
    let fixture = Fixture::new();
    let result = fixture.root.join("binary.json");
    let input = b"input\0\xff\xfe\n";
    let code = "import sys; data=sys.stdin.buffer.read(); sys.stdout.buffer.write(b'out\\x00\\xff'+data); sys.stderr.buffer.write(b'err\\x00\\xfe')";
    let output = fixture.run(
        fixture.exec().arg("--json-result").arg(&result).args([
            "--",
            "/usr/bin/python3",
            "-I",
            "-c",
            code,
        ]),
        input,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, [b"out\0\xff".as_slice(), input].concat());
    assert!(
        output.stderr.ends_with(b"err\0\xfe"),
        "stderr bytes must not move to stdout or be decoded"
    );
    fixture.assert_local_result(&result, "completed", 0);
}

#[test]
fn raw_shell_keeps_cd_pipeline_redirects_and_exit_status() {
    let fixture = Fixture::new();
    let result = fixture.root.join("shell.json");
    let output = fixture.run(
        fixture.exec().arg("--json-result").arg(&result).args([
            "--shell", "mkdir output && cd output && printf abc | tr a-z A-Z > value && cat value; printf shell-error >&2; exit 9",
        ]),
        b"",
    );
    assert_eq!(output.status.code(), Some(9));
    assert_eq!(output.stdout, b"ABC");
    assert!(output.stderr.ends_with(b"shell-error"));
    assert_eq!(
        fs::read(fixture.project.join("output/value")).unwrap(),
        b"ABC"
    );
    fixture.assert_local_result(&result, "completed", 9);
}

#[test]
fn explicit_raw_shell_supports_bash_arrays_and_process_substitution() {
    let fixture = Fixture::new();
    let output = fixture.run(
        fixture.exec().args([
            "--shell",
            "items=('one two' three); [[ ${#items[@]} == 2 ]] && printf '%s\\n' \"${items[@]}\"; cat <(printf process-substitution)",
        ]),
        b"",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"one two\nthree\nprocess-substitution");
}

#[test]
fn result_path_is_relative_to_invoker_not_overridden_cwd() {
    let fixture = Fixture::new();
    let cwd = fixture.project.join("sub");
    fs::create_dir(&cwd).unwrap();
    let output = fixture.run(
        fixture.exec().arg("--cwd").arg(&cwd).args([
            "--json-result",
            "outcome.json",
            "--",
            "/usr/bin/printf",
            "done",
        ]),
        b"",
    );
    assert!(output.status.success());
    assert_eq!(output.stdout, b"done");
    assert!(!cwd.join("outcome.json").exists());
    fixture.assert_local_result(&fixture.project.join("outcome.json"), "completed", 0);
}

#[test]
fn explicit_env_overrides_forwarded_value_without_shell_expansion() {
    let fixture = Fixture::new();
    let literal = "$(touch unwanted); value=two\nlines";
    let output = fixture.run(
        fixture
            .exec()
            .env("FORWARD_ME", "ambient")
            .args(["--forward-env", "FORWARD_ME", "--env"])
            .arg(format!("FORWARD_ME={literal}"))
            .args([
                "--",
                "/usr/bin/python3",
                "-I",
                "-c",
                "import os,sys; sys.stdout.write(os.environ['FORWARD_ME'])",
            ]),
        b"",
    );
    assert!(output.status.success());
    assert_eq!(output.stdout, literal.as_bytes());
    assert!(!fixture.project.join("unwanted").exists());
}

#[test]
fn timeout_terminates_owned_workload_once_and_publishes_distinct_outcome() {
    let fixture = Fixture::new();
    let result = fixture.root.join("timeout.json");
    let output = fixture.run(
        fixture.exec().arg("--json-result").arg(&result).args([
            "--timeout",
            "1s",
            "--shell",
            "printf x >> executions; exec sleep 30",
        ]),
        b"",
    );
    assert_eq!(
        output.status.code(),
        Some(124),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.elapsed < Duration::from_secs(10));
    assert_eq!(fs::read(fixture.project.join("executions")).unwrap(), b"x");
    fixture.assert_local_result(&result, "deadline_exceeded", 124);
    fixture.assert_guard_reclaimed();
}

#[test]
fn detached_descendant_is_reaped_before_scratch_is_reclaimed() {
    let fixture = Fixture::new();
    let result = fixture.root.join("descendants.json");
    let code = r#"import os, pathlib, subprocess, sys, time
root = pathlib.Path.cwd()
worker = '''import os,pathlib,time
root=pathlib.Path.cwd()
root.joinpath("descendant.pid").write_text(str(os.getpid()))
(root / "descendant.ready").write_bytes(b"ready")
end=time.monotonic()+12
while time.monotonic()<end:
    with (root / "heartbeat").open("ab") as stream: stream.write(b"x")
    time.sleep(0.05)
'''
subprocess.Popen([sys.executable, '-I', '-c', worker], start_new_session=True,
                 stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
end=time.monotonic()+5
while not root.joinpath('descendant.ready').exists():
    if time.monotonic()>end: raise RuntimeError('child never became ready')
    time.sleep(0.01)
"#;
    let output = fixture.run(
        fixture.exec().arg("--json-result").arg(&result).args([
            "--",
            "/usr/bin/python3",
            "-I",
            "-c",
            code,
        ]),
        b"",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.elapsed < Duration::from_secs(10),
        "cleanup must not wait for the descendant's 12-second natural exit"
    );
    let pid: u32 = fs::read_to_string(fixture.project.join("descendant.pid"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "adopted descendant must be reaped before success"
    );
    fixture.assert_local_result(&result, "completed", 0);
    fixture.assert_guard_reclaimed();
}

#[test]
fn interrupting_cli_stops_workload_and_publishes_interrupted_result() {
    let fixture = Fixture::new();
    let result = fixture.root.join("interrupted.json");
    let ready = fixture.project.join("workload.ready");
    let mut interrupted = false;
    let output = fixture.run_with_control(
        fixture.exec().arg("--json-result").arg(&result).args([
            "--shell",
            "printf x >> executions; printf ready > workload.ready; exec sleep 30",
        ]),
        b"",
        |child, _| {
            if !interrupted && ready.is_file() {
                let pid =
                    rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
                rustix::process::kill_process(pid, rustix::process::Signal::INT).unwrap();
                interrupted = true;
            }
        },
    );
    assert!(
        interrupted,
        "the workload must reach readiness before interruption"
    );
    assert_eq!(
        output.status.code(),
        Some(130),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(fixture.project.join("executions")).unwrap(), b"x");
    fixture.assert_local_result(&result, "interrupted", 130);
    fixture.assert_guard_reclaimed();
}

#[test]
fn signal_death_is_not_reported_as_a_normal_workload_exit() {
    let fixture = Fixture::new();
    let result = fixture.root.join("signal.json");
    let output = fixture.run(
        fixture
            .exec()
            .arg("--json-result")
            .arg(&result)
            .args(["--shell", "kill -TERM $$"]),
        b"",
    );
    assert_eq!(output.status.code(), Some(143));
    fixture.assert_local_result(&result, "signaled", 143);
}

#[test]
fn strict_remote_and_dispatcher_never_execute_the_local_fallback() {
    for (role, strict, allow) in [
        ("hybrid", true, true),
        ("dispatcher", false, true),
        ("hybrid", false, false),
    ] {
        let fixture = Fixture::new();
        fixture.configure(role, allow);
        let result = fixture.root.join("refusal.json");
        let mut command = fixture.exec();
        if strict {
            command.env("RCH_REQUIRE_REMOTE", "1");
        }
        // A falsy explicit RCH_REQUIRE_REMOTE overrides the dispatcher default;
        // leave it absent here to test that default, not the opt-out contract.
        let output = fixture.run(
            command
                .arg("--json-result")
                .arg(&result)
                .args(["--shell", "printf should-not-run > marker"]),
            b"",
        );
        assert!(
            !output.status.success(),
            "{role}, strict={strict}, allow={allow}"
        );
        assert!(output.stdout.is_empty());
        assert!(!fixture.project.join("marker").exists());
        let value = fixture.result(&result);
        assert_ne!(value["outcome"], "completed");
        assert_ne!(value["location"], "remote");
    }
}

#[test]
fn require_remote_flag_blocks_shared_fallback_and_is_scoped_to_one_call() {
    for role in ["hybrid", "dispatcher"] {
        let fixture = Fixture::new();
        fixture.configure(role, true);
        let marker = fixture.project.join("marker");
        for (strict, expected_runs) in [(false, 1), (true, 1), (false, 2)] {
            let result = fixture
                .root
                .join(format!("result-{strict}-{expected_runs}.json"));
            let mut command = fixture.exec();
            // The explicit CLI requirement must win even over a falsy inherited
            // override, without changing the following invocation's policy.
            command
                .env("RCH_REQUIRE_REMOTE", "0")
                .arg("--json-result")
                .arg(&result);
            if strict {
                command.arg("--require-remote");
            }
            let output = fixture.run(
                command.args([
                    "--shell",
                    "printf run >> marker; printf 'out\\377\\000'; exit 23",
                ]),
                b"",
            );
            if strict {
                assert!(!output.status.success());
                assert_ne!(output.status.code(), Some(23));
                assert!(output.stdout.is_empty());
                let record = fixture.result(&result);
                assert_ne!(record["outcome"], "completed");
                assert!(record["remote_exit_code"].is_null());
                assert!(
                    record["fallback_reason"]
                        .as_str()
                        .unwrap()
                        .contains("guarded local fallback is not authorized")
                );
                assert!(
                    !String::from_utf8_lossy(&output.stderr)
                        .contains("[RCH] guarded local verification")
                );
            } else {
                assert_eq!(output.status.code(), Some(23), "{:?}", output.stderr);
                assert_eq!(output.stdout, b"out\xff\0");
                fixture.assert_local_result(&result, "completed", 23);
            }
            assert_eq!(fs::read(&marker).unwrap(), b"run".repeat(expected_runs));
        }
    }
}

#[test]
fn require_remote_flag_outranks_shared_project_local_policy() {
    for local_policy in ["force_local = true", "enabled = false"] {
        let fixture = Fixture::new();
        let project_config = fixture.project.join(".rch");
        fs::create_dir(&project_config).unwrap();
        fs::write(
            project_config.join("config.toml"),
            format!("[general]\n{local_policy}\n"),
        )
        .unwrap();
        let config_file = fixture.root.join("config/config.toml");
        let mut config: toml::Value =
            toml::from_str(&fs::read_to_string(&config_file).unwrap()).unwrap();
        // A covering mapping forces execution to reach the config-local-policy
        // branch rather than the earlier missing-mapping refusal. No daemon or
        // remote worker is used; the sentinel shows the authorized control ran.
        config["jobs"]["shared_workspaces"] = toml::Value::Array(vec![
            toml::Value::try_from(serde_json::json!({
                "worker": "fixture", "controller_root": fixture.project,
                "worker_root": fixture.project,
            }))
            .unwrap(),
        ]);
        fs::write(&config_file, toml::to_string(&config).unwrap()).unwrap();
        let control = fixture.run(
            fixture
                .exec()
                .args(["--shell", "printf control > marker; exit 23"]),
            b"",
        );
        assert_eq!(
            control.status.code(),
            Some(23),
            "{local_policy}: {:?}",
            control.stderr
        );
        let result = fixture.root.join("strict-policy.json");
        let denied = fixture.run(
            fixture
                .exec()
                .arg("--require-remote")
                .env("RCH_REQUIRE_REMOTE", "0")
                .arg("--json-result")
                .arg(&result)
                .args(["--shell", "printf forbidden >> marker"]),
            b"",
        );
        assert!(!denied.status.success(), "{local_policy}");
        assert!(denied.stdout.is_empty());
        assert_eq!(
            fs::read(fixture.project.join("marker")).unwrap(),
            b"control"
        );
        assert_ne!(fixture.result(&result)["outcome"], "completed");
    }
}

#[test]
fn retired_hook_never_rewrites_or_grants_permission_under_any_strict_policy() {
    let fixture = Fixture::new();
    for (role, value) in [
        ("hybrid", None),
        ("hybrid", Some("1")),
        ("dispatcher", None),
        ("dispatcher", Some("0")),
    ] {
        fixture.configure(role, true);
        for source in [
            "cargo test",
            "pytest -q",
            "pytest -q && cargo test",
            "printf 'rch exec -- literal'; cargo test",
        ] {
            let event = serde_json::json!({"hook_event_name":"PreToolUse", "tool_name":"Bash",
                "tool_input":{"command":source}, "cwd":fixture.project});
            let mut hook = fixture.command();
            if let Some(value) = value {
                hook.env("RCH_REQUIRE_REMOTE", value);
            }
            let output = fixture.run(&mut hook, &serde_json::to_vec(&event).unwrap());
            assert!(output.status.success());
            assert!(output.stdout.is_empty(), "{role} {value:?} {source}");
            assert!(output.stderr.is_empty());
            assert!(!fixture.root.join("state/job-leases").exists());
        }
        let ordinary = serde_json::json!({"tool_name":"Bash", "tool_input":{"command":"git status"}, "cwd":fixture.project});
        let mut hook = fixture.command();
        if let Some(value) = value {
            hook.env("RCH_REQUIRE_REMOTE", value);
        }
        let result = fixture.run(&mut hook, &serde_json::to_vec(&ordinary).unwrap());
        assert!(result.status.success());
        assert!(result.stdout.is_empty());
    }
}

fn planner_fixture(fixture: &Fixture, name: &str, body: Option<&str>) -> PathBuf {
    let tools = fixture.root.join(name);
    fs::create_dir(&tools).unwrap();
    if let Some(body) = body {
        // The parent never holds an executable writable across parallel forks.
        // This is a deliberately substituted parser, not remote execution proof.
        let output = Command::new("/bin/sh")
            .args([
                "-c",
                "umask 077; set -C; printf '%s' \"$2\" > \"$1\" && /bin/chmod 700 \"$1\"",
                "planner-fixture",
            ])
            .arg(tools.join("python3"))
            .arg(format!("#!/bin/sh\n{body}\n"))
            .env_clear()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    tools
}

fn run_planner_hook(fixture: &Fixture, tools: &Path, source: &str, strict: Option<&str>) -> Run {
    let request = serde_json::json!({"hook_event_name":"PreToolUse", "tool_name":"Bash",
        "tool_input":{"command":source}, "cwd":fixture.project});
    let mut command = fixture.command();
    command
        .env("PATH", tools)
        .env("PLANNER_PID", fixture.root.join("planner.pid"));
    if let Some(strict) = strict {
        command.env("RCH_REQUIRE_REMOTE", strict);
    }
    fixture.run(&mut command, &serde_json::to_vec(&request).unwrap())
}

#[test]
fn planner_runs_in_process_without_python_and_fault_preserves_strict_hook_policy() {
    let fixture = Fixture::new();
    // 1. Pure-Rust planner needs no python3 on PATH and ignores broken python3 shims.
    let broken_python = planner_fixture(
        &fixture,
        "broken-python",
        Some("printf 'python3 must never be spawned by native Rust planner' >&2; exit 99"),
    );
    fixture.configure("hybrid", true);
    for tools in [&fixture.root.join("missing-python"), &broken_python] {
        std::fs::create_dir_all(tools).unwrap();
        let output = run_planner_hook(&fixture, tools, "pytest -q && cargo test", Some("1"));
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }

    // 2. The retired hook never invokes the planner, including under a fault.
    let empty_tools = planner_fixture(&fixture, "fault", None);
    for (role, policy, allow_fallback) in [
        ("hybrid", Some("1"), true),
        ("dispatcher", None, true),
        ("hybrid", None, false),
        ("hybrid", None, true),
        ("dispatcher", Some("0"), true),
    ] {
        fixture.configure(role, allow_fallback);
        for source in ["pytest -q", "pytest -q && cargo test"] {
            let request = serde_json::json!({"hook_event_name":"PreToolUse", "tool_name":"Bash",
                "tool_input":{"command":source}, "cwd":fixture.project});
            let mut command = fixture.command();
            command
                .env("PATH", &empty_tools)
                .env("RCH_INTERNAL_TEST_PLANNER_FAULT", "simulated-fault");
            if let Some(strict_val) = policy {
                command.env("RCH_REQUIRE_REMOTE", strict_val);
            }
            let output = fixture.run(&mut command, &serde_json::to_vec(&request).unwrap());
            assert!(output.status.success());
            assert!(
                output.stderr.is_empty(),
                "retired hook invoked planner: {:?}",
                output.stderr
            );
            assert!(output.stdout.is_empty());
            assert!(!fixture.root.join("state/job-leases").exists());
        }
        let ordinary_req = serde_json::json!({"hook_event_name":"PreToolUse", "tool_name":"Bash",
            "tool_input":{"command":"git status"}, "cwd":fixture.project});
        let mut ordinary_cmd = fixture.command();
        ordinary_cmd
            .env("PATH", &empty_tools)
            .env("RCH_INTERNAL_TEST_PLANNER_FAULT", "simulated-fault")
            .env("RCH_REQUIRE_REMOTE", "1");
        let ordinary = fixture.run(
            &mut ordinary_cmd,
            &serde_json::to_vec(&ordinary_req).unwrap(),
        );
        assert!(ordinary.status.success());
        assert!(ordinary.stdout.is_empty());
        assert!(ordinary.stderr.is_empty());
    }
}

#[test]
fn explicit_remote_opt_out_keeps_existing_dispatcher_override_semantics() {
    let fixture = Fixture::new();
    fixture.configure("dispatcher", true);
    let result = fixture.root.join("opt-out.json");
    let output = fixture.run(
        fixture
            .exec()
            .env("RCH_REQUIRE_REMOTE", "0")
            .arg("--json-result")
            .arg(&result)
            .args(["--", "/usr/bin/printf", "explicit-local"]),
        b"",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"explicit-local");
    fixture.assert_local_result(&result, "completed", 0);
}

#[test]
fn exact_worker_and_tool_requirements_never_gain_verification_fallback_permission() {
    for required in [["--worker", "exact-worker"], ["--require-tool", "pytest"]] {
        let fixture = Fixture::new();
        fixture.configure("hybrid", true);
        let result = fixture.root.join("constraint-refusal.json");
        let output = fixture.run(
            fixture
                .exec()
                .env("RCH_REQUIRE_REMOTE", "0")
                .args(required)
                .arg("--json-result")
                .arg(&result)
                .args(["--shell", "printf must-not-run > marker"]),
            b"",
        );
        assert!(!output.status.success(), "{required:?}");
        assert!(output.stdout.is_empty());
        assert!(!fixture.project.join("marker").exists());
        let value = fixture.result(&result);
        assert_ne!(value["outcome"], "completed");
        assert_ne!(value["location"], "remote");
    }
}

#[test]
fn explicit_job_does_not_gain_verification_fallback_permission() {
    let fixture = Fixture::new();
    let output = fixture.run(
        fixture
            .exec()
            .args(["--job", "--shell", "printf should-not-run > marker"]),
        b"",
    );
    assert!(!output.status.success());
    assert!(!fixture.project.join("marker").exists());
}

#[test]
fn guarded_fallback_owns_cache_paths_without_worker_environment_leaking_in() {
    let fixture = Fixture::new();
    let path = fixture.root.join("config/config.toml");
    let mut config: toml::Value = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    config["environment"].as_table_mut().unwrap().insert(
        "remote".into(),
        toml::Value::try_from(std::collections::BTreeMap::from([
            ("TMPDIR", "/worker-only/tmp"),
            ("GOCACHE", "/worker-only/go-cache"),
            ("CUSTOM_TEST_FLAG", "preserved"),
        ]))
        .unwrap(),
    );
    fs::write(path, toml::to_string(&config).unwrap()).unwrap();
    let marker = fixture.project.join("fallback-runs");
    let script = r#"set -eu
[ "$RCH_GUARDED_LOCAL" = 1 ]
[ -d "$RCH_LOCAL_LEASE" ]
[ "$CUSTOM_TEST_FLAG" = preserved ]
case "$TMPDIR" in "$RCH_LOCAL_LEASE"/tmp) ;; *) exit 91 ;; esac
case "$GOCACHE" in "$RCH_LOCAL_LEASE"/go-build) ;; *) exit 92 ;; esac
printf x >> "$RUN_RECORD"
"#;
    let result = fixture.root.join("fallback.json");
    let output = fixture.run(
        fixture
            .exec()
            .arg("--json-result")
            .arg(&result)
            .args(["--shell", script])
            .env("RUN_RECORD", &marker),
        b"",
    );
    assert!(
        output.status.success(),
        "guarded local positive failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&marker).unwrap(), b"x");
    fixture.assert_local_result(&result, "completed", 0);
    fixture.assert_guard_reclaimed();

    for options in [
        vec!["--require-remote"],
        vec!["--env", "GOCACHE=/caller-override"],
    ] {
        let output = fixture.run(
            fixture
                .exec()
                .args(&options)
                .args(["--shell", script])
                .env("RUN_RECORD", &marker),
            b"",
        );
        assert!(!output.status.success(), "refusal lost for {options:?}");
        assert_eq!(
            fs::read(&marker).unwrap(),
            b"x",
            "refused call started workload"
        );
        fixture.assert_guard_reclaimed();
    }
}

#[test]
fn invocation_cwd_selects_project_configuration_before_fallback() {
    let fixture = Fixture::new();
    let cwd = fixture.project.join("restricted project");
    fs::create_dir_all(cwd.join(".rch")).unwrap();
    fs::write(
        cwd.join(".rch/config.toml"),
        "[compilation]\nallow_local_fallback = false\n",
    )
    .unwrap();
    let output = fixture.run(
        fixture
            .exec()
            .arg("--cwd")
            .arg(&cwd)
            .args(["--shell", "printf should-not-run > marker"]),
        b"",
    );
    assert!(
        !output.status.success(),
        "must use the invocation project's policy"
    );
    assert!(!cwd.join("marker").exists());
    assert!(!fixture.project.join("marker").exists());
}

#[test]
fn retired_hook_does_not_load_or_change_payload_cwd_policy() {
    let fixture = Fixture::new();
    let restricted = fixture.project.join("restricted");
    fs::create_dir_all(restricted.join(".rch")).unwrap();
    fs::write(
        restricted.join(".rch/config.toml"),
        "[general]\nforce_local = true\n",
    )
    .unwrap();
    let command = "python3 -m pytest tests/test_example.py";
    let event = serde_json::json!({
        "hook_event_name": "PreToolUse", "tool_name": "Bash",
        "tool_input": {"command": command}, "cwd": restricted,
    });
    let output = fixture.run(&mut fixture.command(), &serde_json::to_vec(&event).unwrap());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    let event = serde_json::json!({
        "hook_event_name": "PreToolUse", "tool_name": "Bash",
        "tool_input": {"command": command}, "cwd": fixture.project,
    });
    let output = fixture.run(&mut fixture.command(), &serde_json::to_vec(&event).unwrap());
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!fixture.root.join("state/job-leases").exists());
}

#[test]
fn interactive_mode_really_provides_a_terminal_and_result_file() {
    let fixture = Fixture::new();
    let result = fixture.root.join("interactive.json");
    let output = fixture.run(
        fixture.exec().arg("--interactive").arg("--json-result").arg(&result).args([
            "--", "/usr/bin/python3", "-I", "-c",
            "import os,sys; sys.stdout.write('pty' if all(os.isatty(fd) for fd in (0,1,2)) else 'not-a-pty')",
        ]),
        b"",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"pty");
    fixture.assert_local_result(&result, "completed", 0);
}

#[test]
fn ordinary_invocation_can_read_its_foreground_terminal_without_interactive_flag() {
    let fixture = Fixture::new();
    let result = fixture.root.join("foreground.json");
    let driver = r#"import errno,os,select,signal,sys,time
pid,master=os.forkpty()
if pid==0:
    os.execv(sys.argv[1],sys.argv[1:])
data=bytearray(); sent=False; status=None
try:
    deadline=time.monotonic()+12
    while time.monotonic()<deadline:
        ready,_,_=select.select([master],[],[],0.05)
        if ready:
            try: chunk=os.read(master,65536)
            except OSError as error:
                if error.errno!=errno.EIO: raise
                chunk=b''
            data.extend(chunk)
            if b'STDIN_READY' in data and not sent:
                os.write(master,b'input-value\n'); sent=True
        observed,value=os.waitpid(pid,os.WNOHANG)
        if observed:
            status=value
            break
    if status is None: raise RuntimeError('foreground terminal read never completed: '+repr(data))
    if not sent or b'READ:input-value' not in data: raise RuntimeError('stdin did not reach workload: '+repr(data))
    if os.waitstatus_to_exitcode(status)!=0: raise RuntimeError('rch failed: '+repr(data))
finally:
    if status is None:
        try: os.kill(pid,signal.SIGTERM)
        except ProcessLookupError: pass
        cleanup=time.monotonic()+5
        while time.monotonic()<cleanup:
            observed,value=os.waitpid(pid,os.WNOHANG)
            if observed: status=value; break
            time.sleep(0.05)
        if status is None:
            os.kill(pid,signal.SIGKILL); os.waitpid(pid,0)
    os.close(master)
print('foreground-stdin-ok')
"#;
    let template = fixture.command();
    let mut command = Command::new("/usr/bin/python3");
    command.env_clear().current_dir(&fixture.project);
    for (key, value) in template.get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        }
    }
    command.args(["-I", "-c", driver, env!("CARGO_BIN_EXE_rch"), "--no-self-healing", "exec", "--verification", "--json-result"])
        .arg(&result).args(["--", "/usr/bin/python3", "-I", "-c",
            "import sys; print('STDIN_READY',flush=True); print('READ:'+sys.stdin.readline().strip(),flush=True)"]);
    let output = fixture.run(&mut command, b"");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"foreground-stdin-ok\n");
    fixture.assert_local_result(&result, "completed", 0);
    fixture.assert_guard_reclaimed();
}

#[test]
fn interactive_canonical_input_without_newline_reaches_eof() {
    let fixture = Fixture::new();
    let output = fixture.run(
        fixture.exec().args([
            "--interactive",
            "--timeout",
            "5s",
            "--",
            "/usr/bin/python3",
            "-I",
            "-c",
            "import sys; data=sys.stdin.read(); print('READ:'+repr(data),flush=True)",
        ]),
        b"abc",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("READ:'abc'"));
    fixture.assert_guard_reclaimed();
}

#[test]
fn interactive_duplex_output_does_not_deadlock_pending_input() {
    let fixture = Fixture::new();
    let code = "import os,sys; left=262144; chunk=b'Y'*4096;\nwhile left: left-=os.write(1,chunk[:left])\ndata=sys.stdin.buffer.read(); print('RECEIVED='+str(len(data)),flush=True)";
    let input = "input-line\n".repeat(12_000);
    let output = fixture.run(
        fixture.exec().args([
            "--interactive",
            "--timeout",
            "10s",
            "--",
            "/usr/bin/python3",
            "-I",
            "-c",
            code,
        ]),
        input.as_bytes(),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout.iter().filter(|byte| **byte == b'Y').count(),
        262144
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains(&format!("RECEIVED={}", input.len())));
    fixture.assert_guard_reclaimed();
}

fn cargo_multicall_tools(fixture: &Fixture) -> PathBuf {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tools = fixture.root.join("cargo-tools");
    fs::create_dir(&tools).unwrap();
    for frontend in ["cargo", "cargo-clippy"] {
        symlink(env!("CARGO_BIN_EXE_rch"), tools.join(frontend)).unwrap();
    }
    let real = tools.join("real-cargo");
    fs::write(
        &real,
        "#!/bin/sh\nprintf x >> \"$RUN_RECORD\"\nprintf '%s\\0' \"$@\"\nexit 17\n",
    )
    .unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        fixture.project.join("Cargo.toml"),
        "[package]\nname = 'multicall_fixture'\nversion = '0.1.0'\nedition = '2024'\n",
    )
    .unwrap();
    fs::create_dir(fixture.project.join("src")).unwrap();
    fs::write(fixture.project.join("src/lib.rs"), "").unwrap();
    tools
}

fn cargo_multicall_command(fixture: &Fixture, tools: &Path, frontend: &str) -> Command {
    let template = fixture.command();
    let mut command = Command::new(tools.join(frontend));
    command.env_clear().current_dir(&fixture.project);
    for (name, value) in template.get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        }
    }
    command
        .env("RCH_SOCKET_PATH", fixture.root.join("daemon.sock"))
        .env("RCH_REAL_CARGO", tools.join("real-cargo"))
        .env("RCH_SHIM_REAL_CARGO_CLIPPY", tools.join("real-cargo"))
        .env("RUN_RECORD", fixture.root.join("cargo-local-runs"));
    command
}

#[test]
fn cargo_multicall_strict_hints_and_unowned_bypass_refuse_local_execution() {
    let fixture = Fixture::new();
    let tools = cargo_multicall_tools(&fixture);
    for frontend in ["cargo", "cargo-clippy"] {
        let args = if frontend == "cargo" {
            vec!["check", "--message-format=json-diagnostic-short"]
        } else {
            vec!["--message-format=json-diagnostic-short"]
        };
        for (name, value) in [
            ("RCH_SHIM_LOCAL_IDE", "1"),
            ("RUSTC_WORKSPACE_WRAPPER", "/fixture/clippy-driver"),
        ] {
            let mut command = cargo_multicall_command(&fixture, &tools, frontend);
            command
                .args(&args)
                .env("RCH_REQUIRE_REMOTE", "1")
                .env(name, value);
            let output = fixture.run(&mut command, b"");
            assert_eq!(
                output.status.code(),
                Some(103),
                "{frontend}/{name}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(output.stdout.is_empty());
            assert!(!fixture.root.join("cargo-local-runs").exists());
            assert!(String::from_utf8_lossy(&output.stderr).contains("remote required"));
        }
        let mut command = cargo_multicall_command(&fixture, &tools, frontend);
        command
            .args(&args)
            .env("RCH_REQUIRE_REMOTE", "1")
            .env("RCH_CARGO_WRAPPER_BYPASS", "1");
        let output = fixture.run(&mut command, b"");
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(!fixture.root.join("cargo-local-runs").exists());
        assert!(String::from_utf8_lossy(&output.stderr).contains("caller-set"));
    }
}

#[test]
fn cargo_multicall_owned_bypass_preserves_local_arguments() {
    let fixture = Fixture::new();
    let tools = cargo_multicall_tools(&fixture);
    for (frontend, args) in [
        ("cargo", vec!["test", "--", "literal space; $HOME", ""]),
        (
            "cargo-clippy",
            vec!["clippy", "--all-targets", "--", "-Dwarnings"],
        ),
    ] {
        let mut command = cargo_multicall_command(&fixture, &tools, frontend);
        command
            .args(&args)
            .env("RCH_REQUIRE_REMOTE", "1")
            .env("RCH_CARGO_WRAPPER_BYPASS", "1")
            .env("RCH_CARGO_WRAPPER_ORIGIN", "rch");
        let output = fixture.run(&mut command, b"");
        assert_eq!(output.status.code(), Some(17));
        let expected: Vec<u8> = args
            .iter()
            .flat_map(|arg| arg.as_bytes().iter().copied().chain([0]))
            .collect();
        assert_eq!(output.stdout, expected);
    }
    assert_eq!(
        fs::read(fixture.root.join("cargo-local-runs")).unwrap(),
        b"xx"
    );
}

#[test]
fn cargo_multicall_local_effects_and_single_file_follow_explicit_policy() {
    let fixture = Fixture::new();
    let tools = cargo_multicall_tools(&fixture);
    for (frontend, args, expected) in [
        (
            "cargo",
            vec!["clippy", "--fix", "--allow-dirty"],
            vec!["clippy", "--fix", "--allow-dirty"],
        ),
        (
            "cargo-clippy",
            vec!["--fix", "--allow-dirty"],
            vec!["clippy", "--fix", "--allow-dirty"],
        ),
        ("cargo", vec!["script.rs"], vec!["script.rs"]),
        (
            "cargo",
            vec!["check", "-m=script.rs"],
            vec!["check", "-m=script.rs"],
        ),
        (
            "cargo-clippy",
            vec!["-mscript.rs"],
            vec!["clippy", "-mscript.rs"],
        ),
    ] {
        for policy in [None, Some("0")] {
            let before = fs::read(fixture.root.join("cargo-local-runs")).unwrap_or_default();
            let mut command = cargo_multicall_command(&fixture, &tools, frontend);
            command.args(&args);
            if let Some(policy) = policy {
                command.env("RCH_REQUIRE_REMOTE", policy);
            }
            let output = fixture.run(&mut command, b"");
            assert_eq!(
                output.status.code(),
                Some(17),
                "{frontend}/{args:?}/{policy:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let expected: Vec<u8> = expected
                .iter()
                .flat_map(|arg| arg.as_bytes().iter().copied().chain([0]))
                .collect();
            assert_eq!(output.stdout, expected);
            assert_eq!(
                fs::read(fixture.root.join("cargo-local-runs"))
                    .unwrap()
                    .len(),
                before.len() + 1
            );

            let output = fixture.run(command.env("RCH_REQUIRE_REMOTE", "1"), b"");
            assert_eq!(
                output.status.code(),
                Some(1),
                "{frontend}/{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(output.stdout.is_empty());
            assert_eq!(
                fs::read(fixture.root.join("cargo-local-runs"))
                    .unwrap()
                    .len(),
                before.len() + 1
            );
        }
    }
}

#[test]
fn cargo_multicall_package_verification_reaches_remote_admission() {
    let fixture = Fixture::new();
    let tools = cargo_multicall_tools(&fixture);
    let config_path = fixture.root.join("config/config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    let root = toml::Value::String(
        fs::canonicalize(&fixture.root)
            .unwrap()
            .display()
            .to_string(),
    );
    fs::write(
        config_path,
        format!("{config}\n[path_topology]\ncanonical_root = {root}\nalias_root = {root}\n"),
    )
    .unwrap();
    for args in [vec!["package"], vec!["publish", "--dry-run"]] {
        let mut command = cargo_multicall_command(&fixture, &tools, "cargo");
        command.args(&args).env("RCH_REQUIRE_REMOTE", "1").env(
            "RUSTUP_TOOLCHAIN",
            "nightly-2026-08-31-x86_64-unknown-linux-gnu",
        );
        let output = fixture.run(&mut command, b"");
        assert_eq!(
            output.status.code(),
            Some(103),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
        assert!(!fixture.root.join("cargo-local-runs").exists());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("daemon unavailable"),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn generic_tool_witness(fixture: &Fixture) -> PathBuf {
    let tools = fixture.root.join("generic-tools");
    fs::create_dir(&tools).unwrap();
    let executable = tools.join("node");
    // A shell sentinel verifies actual dispatch/guard/argv behavior; this is
    // explicitly not a claim that Node or an SSH worker was executed.
    let body = "#!/bin/sh\nprintf x >> \"$RUN_RECORD\"\nprintf '%s' \"${RCH_GUARDED_LOCAL:-0}\" > \"$GUARD_RECORD\"\nprintf '%s\\0' \"$@\"\nprintf owned-tool-error >&2\nexit 17\n";
    let published = Command::new("/bin/sh")
        .args([
            "-c",
            "umask 077; set -C; printf '%s' \"$2\" > \"$1\" && /bin/chmod 700 \"$1\"",
            "generic-tool-witness",
        ])
        .arg(&executable)
        .arg(body)
        .env_clear()
        .output()
        .unwrap();
    assert!(published.status.success(), "{published:?}");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_rch"), tools.join("rch")).unwrap();
    executable
}

#[test]
fn shim_decision_preserves_policy_exclusions_and_nearer_overrides() {
    let fixture = Fixture::new();
    fixture.configure("dispatcher", false);
    let executable = generic_tool_witness(&fixture);
    fs::create_dir(fixture.project.join(".git")).unwrap();
    let ancestor = fixture.project.join("ancestor");
    let nested = ancestor.join("nested/deep");
    let sibling = ancestor.join("sibling");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    let decide = |cwd: &Path, tool: &str, args: &[&str]| {
        let response = run_shim_decision(
            &fixture,
            fixture
                .command()
                .current_dir(cwd)
                .args(["--json", "shim", "decide", "--tool", tool, "--"])
                .args(args)
                .env("RCH_SHIM_REAL_TOOL", &executable),
            true,
        );
        assert_eq!(response["command"], "shim decide");
        assert_eq!(response["data"]["schema_version"], 1);
        assert_eq!(response["data"]["cwd"], cwd.to_str().unwrap());
        response["data"].clone()
    };
    let baseline = decide(&nested, "make", &["test"]);
    assert_eq!(baseline["action"], "controller");
    fs::create_dir(ancestor.join(".rch")).unwrap();
    fs::write(
        ancestor.join(".rch/config.toml"),
        "[execution]\nallowlist = ['cargo']\n",
    )
    .unwrap();
    for (tool, args, action) in [
        ("make", vec![], "controller"),
        ("make", vec!["test"], "controller"),
        ("node", vec!["--test", "suite.js"], "controller"),
        ("npm", vec!["test"], "controller"),
        ("rtk", vec!["proxy", "make", "test"], "controller"),
        ("make", vec!["--version"], "ordinary_local"),
        ("node", vec!["app.js", "--test"], "ordinary_local"),
        (
            "node",
            vec!["app.js", "literal ; make test", ""],
            "ordinary_local",
        ),
    ] {
        let decision = decide(&nested, tool, &args);
        assert_eq!(decision["action"], action, "{tool} {args:?}");
        assert_eq!(
            decision["effective_policy"]["execution_allowlist"],
            serde_json::json!(["cargo"])
        );
    }
    // Follow the controller decision through the real dispatch entry. A bare
    // native build must not fall back to the ordinary executable branch.
    let selected_make = executable.with_file_name("make");
    fs::copy(&executable, &selected_make).unwrap();
    let calls = fixture.project.join("unexpected-execution");
    let guard = fixture.root.join("guard/unexpected-guard");
    for args in [vec![], vec!["test"]] {
        let before = (fs::read(&calls).ok(), fs::read(&guard).ok());
        let output = fixture.run(
            fixture
                .command()
                .current_dir(&nested)
                .args(["shim", "dispatch", "--tool", "make", "--"])
                .args(args)
                .env("RCH_SHIM_REAL_TOOL", &selected_make)
                .env("RCH_REQUIRE_REMOTE", "1")
                .env("RCH_SOCKET_PATH", fixture.root.join("absent-daemon.sock"))
                .env("RUN_RECORD", &calls)
                .env("GUARD_RECORD", &guard),
            b"",
        );
        assert!(!output.status.success());
        assert_ne!(output.status.code(), Some(17), "ordinary tool executed");
        assert!(output.stdout.is_empty());
        assert_eq!((fs::read(&calls).ok(), fs::read(&guard).ok()), before);
    }
    fs::create_dir(ancestor.join("nested/.rch")).unwrap();
    fs::write(
        ancestor.join("nested/.rch/config.toml"),
        "[execution]\nallowlist = ['make']\n",
    )
    .unwrap();
    assert_eq!(
        decide(&nested, "make", &["test"])["effective_policy"]["execution_allowlist"],
        serde_json::json!(["make"])
    );
    assert_eq!(
        decide(&sibling, "make", &["test"])["effective_policy"]["execution_allowlist"],
        serde_json::json!(["cargo"])
    );
    // A config outside the project Git root must not leak into this project.
    fs::create_dir(fixture.root.join(".rch")).unwrap();
    fs::write(
        fixture.root.join(".rch/config.toml"),
        "[execution]\nallowlist = []\n",
    )
    .unwrap();
    assert_eq!(
        decide(&fixture.project, "make", &["test"])["effective_policy"],
        baseline["effective_policy"]
    );
    for policy in [
        "[execution]\nallowlist = []\n",
        "[general]\nforce_local = true\n",
        "[general]\nenabled = false\n",
    ] {
        fs::write(ancestor.join("nested/.rch/config.toml"), policy).unwrap();
        let decision = decide(&nested, "make", &["test"]);
        assert_eq!(decision["action"], "controller");
        assert_eq!(
            decide(&nested, "node", &["app.js"])["action"],
            "ordinary_local"
        );
        if policy.contains("force_local") {
            assert_eq!(decision["effective_policy"]["force_local"], true);
        } else if policy.contains("enabled") {
            assert_eq!(decision["effective_policy"]["enabled"], false);
        } else {
            assert_eq!(
                decision["effective_policy"]["execution_allowlist"],
                serde_json::json!([])
            );
        }
    }
    fs::write(ancestor.join("nested/.rch/config.toml"), "[general\nbroken").unwrap();
    for args in [vec!["--test"], vec!["app.js"]] {
        run_shim_decision(
            &fixture,
            fixture
                .command()
                .current_dir(&nested)
                .args(["--json", "shim", "decide", "--tool", "node", "--"])
                .args(args)
                .env("RCH_SHIM_REAL_TOOL", &executable),
            false,
        );
    }
}

// Snapshot durable product state as well as the payload sentinel. A decision
// must not create an admission/guard record even if it never starts the tool.
fn decision_snapshot(fixture: &Fixture) -> Vec<(PathBuf, u32, Vec<u8>)> {
    use std::os::unix::fs::MetadataExt;
    fn walk(path: &Path, entries: &mut Vec<(PathBuf, u32, Vec<u8>)>) {
        let metadata = fs::symlink_metadata(path).unwrap();
        let bytes = if metadata.file_type().is_symlink() {
            fs::read_link(path)
                .unwrap()
                .as_os_str()
                .as_encoded_bytes()
                .to_vec()
        } else if metadata.is_file() {
            fs::read(path).unwrap()
        } else {
            Vec::new()
        };
        entries.push((path.to_owned(), metadata.mode(), bytes));
        if metadata.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                walk(&entry.unwrap().path(), entries);
            }
        }
    }
    let mut entries = Vec::new();
    for path in ["home", "config", "state", "cache", "guard", "generic-tools"] {
        walk(&fixture.root.join(path), &mut entries);
    }
    walk(&fixture.project, &mut entries);
    entries.sort();
    entries
}

fn run_shim_decision(fixture: &Fixture, command: &mut Command, success: bool) -> Value {
    use std::os::unix::net::UnixListener;
    let socket = fixture.root.join(format!(
        "decision-{}.sock",
        fixture.calls.load(Ordering::Relaxed)
    ));
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    command
        .env("RCH_SOCKET_PATH", &socket)
        .env("RCH_LOG_FILE", fixture.root.join("cache/decision.log"))
        .env("RUN_RECORD", fixture.project.join("unexpected-execution"))
        .env("GUARD_RECORD", fixture.root.join("guard/unexpected-guard"));
    let before = decision_snapshot(fixture);
    let output = fixture.run(
        command,
        b"not a hook request; do not execute or consume as a command",
    );
    assert_eq!(
        output.status.success(),
        success,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "expected one JSON document: {error}; stdout={:?}; stderr={:?}",
            output.stdout, output.stderr
        )
    });
    assert_eq!(response["api_version"], "1.0");
    assert_eq!(response["success"], success);
    if !success {
        assert!(
            response.get("data").is_none_or(Value::is_null),
            "{response}"
        );
        assert!(response["error"].is_object(), "{response}");
    }
    assert_eq!(
        decision_snapshot(fixture),
        before,
        "decision modified durable state"
    );
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "decision contacted daemon"
    );
    response
}

#[test]
fn shim_decision_uses_native_planner_and_effective_environment_without_bypass() {
    let fixture = Fixture::new();
    let executable = generic_tool_witness(&fixture);
    // No external tool is available on PATH; even the selected executable is
    // just a sentinel, and must not run for either decision.
    let empty_path = fixture.root.join("empty-path");
    fs::create_dir(&empty_path).unwrap();
    for (args, action) in [
        (vec!["--test", "literal ; $HOME", ""], "controller"),
        (vec!["app.js", "--test"], "ordinary_local"),
    ] {
        let response = run_shim_decision(
            &fixture,
            fixture
                .command()
                .args(["--json", "shim", "decide", "--tool", "node", "--"])
                .args(args)
                .env("PATH", &empty_path)
                .env("RCH_SHIM_REAL_TOOL", &executable)
                .env("RCH_SHIM_BYPASS", "1")
                .env("RCH_FORCE_REMOTE", "1"),
            true,
        );
        assert_eq!(response["data"]["action"], action);
        assert_eq!(response["data"]["effective_policy"]["force_remote"], true);
    }
    // Decision failure cannot use dispatch's permissive fallback branch.
    for (role, fallback) in [("hybrid", true), ("dispatcher", false)] {
        fixture.configure(role, fallback);
        let response = run_shim_decision(
            &fixture,
            fixture
                .command()
                .args(["--json", "shim", "decide", "--tool", "node", "--", "--test"])
                .env("RCH_SHIM_REAL_TOOL", &executable)
                .env("RCH_INTERNAL_TEST_PLANNER_FAULT", "decision-fault"),
            false,
        );
        assert!(
            response["error"]
                .to_string()
                .contains("injected semantic planner fault")
        );
    }
}

#[test]
fn shim_decision_rejects_unrepresentable_argv_without_requiring_local_tools() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let fixture = Fixture::new();
    let executable = generic_tool_witness(&fixture);
    for args in [
        vec![
            OsString::from("--test"),
            OsString::from_vec(b"opaque-\xff".to_vec()),
            OsString::from("--help"),
        ],
        vec![OsString::from("app.js"), OsString::from("x".repeat(65_536))],
        // Quoting expansion, not raw argv length, owns the planner bound.
        vec![
            OsString::from("app.js"),
            OsString::from("'\"\\$".repeat(14_000)),
        ],
    ] {
        run_shim_decision(
            &fixture,
            fixture
                .command()
                .args(["--json", "shim", "decide", "--tool", "node", "--"])
                .args(args)
                .env("RCH_SHIM_REAL_TOOL", &executable),
            false,
        );
    }
    let response = run_shim_decision(
        &fixture,
        fixture
            .command()
            .args(["--json", "shim", "decide", "--tool", "node", "--", "--help"])
            .arg(OsString::from_vec(b"opaque-\xff".to_vec()))
            .env("RCH_SHIM_REAL_TOOL", &executable),
        true,
    );
    assert_eq!(response["data"]["action"], "ordinary_local");
    let missing_tool = fixture.root.join("missing-tool");
    for selected in [
        None,
        Some(Path::new("")),
        Some(Path::new("relative-tool")),
        Some(fixture.project.as_path()),
        Some(missing_tool.as_path()),
    ] {
        let mut command = fixture.command();
        command.args(["--json", "shim", "decide", "--tool", "node", "--", "--test"]);
        if let Some(selected) = selected {
            command.env("RCH_SHIM_REAL_TOOL", selected);
        }
        let response = run_shim_decision(&fixture, &mut command, true);
        assert_eq!(response["data"]["action"], "controller");
        assert_eq!(
            response["data"]["effective_policy"]["workload_base"],
            "node"
        );
    }
    run_shim_decision(
        &fixture,
        fixture
            .command()
            .args([
                "--json",
                "shim",
                "decide",
                "--tool",
                "unsupported-tool",
                "--",
            ])
            .env("RCH_SHIM_REAL_TOOL", &executable),
        false,
    );
}

#[test]
fn generic_shim_planner_failures_preserve_remote_policy() {
    let fixture = Fixture::new();
    let executable = generic_tool_witness(&fixture);
    let calls = fixture.root.join("generic-calls");
    let guard = fixture.root.join("generic-guard");
    let tools = planner_fixture(&fixture, "shim-fault", None);

    for (role, policy, allow_fallback, refuse) in [
        ("hybrid", Some("1"), true, true),
        ("dispatcher", None, true, true),
        ("hybrid", None, false, true),
        ("hybrid", None, true, true),
        ("dispatcher", Some("0"), true, true),
    ] {
        fixture.configure(role, allow_fallback);
        let before = fs::read(&calls).unwrap_or_default();
        let mut command = fixture.command();
        command
            .args([
                "shim",
                "dispatch",
                "--tool",
                "node",
                "--",
                "--test",
                "two words; $HOME",
                "",
            ])
            .env("RCH_SHIM_REAL_TOOL", &executable)
            .env("PATH", &tools)
            .env("RCH_INTERNAL_TEST_PLANNER_FAULT", "simulated-shim-fault")
            .env("RUN_RECORD", &calls)
            .env("GUARD_RECORD", &guard);
        if let Some(policy) = policy {
            command.env("RCH_REQUIRE_REMOTE", policy);
        }
        let result = fixture.run(&mut command, b"");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains("injected semantic planner fault"),
            "{role}/{policy:?}: {stderr}"
        );
        if refuse {
            assert_ne!(
                result.status.code(),
                Some(17),
                "strict shim planner failure must not launch the local tool: {role}/{policy:?}"
            );
            assert!(!result.status.success());
            assert!(result.stdout.is_empty());
            assert!(stderr.contains("refusing local execution"), "{stderr}");
            assert_eq!(fs::read(&calls).unwrap_or_default(), before);
        } else {
            assert_eq!(result.status.code(), Some(17));
            assert_eq!(result.stdout, b"--test\0two words; $HOME\0\0");
            assert!(result.stderr.ends_with(b"owned-tool-error"));
            assert_eq!(fs::read(&calls).unwrap().len(), before.len() + 1);
        }
        assert!(!fixture.root.join("state/job-leases").exists());
    }

    // Existing permissive native-build fallback remains separate from tests.
    fixture.configure("hybrid", true);
    let build = fixture.run(
        fixture
            .command()
            .args(["shim", "dispatch", "--tool", "go", "--", "build", "./..."])
            .env("RCH_SHIM_REAL_TOOL", &executable)
            .env("PATH", &tools)
            .env("RCH_INTERNAL_TEST_PLANNER_FAULT", "simulated-shim-fault")
            .env("RUN_RECORD", &calls)
            .env("GUARD_RECORD", &guard),
        b"",
    );
    assert_eq!(build.status.code(), Some(17));
    assert_eq!(build.stdout, b"build\0./...\0");

    // Unknown policy is not permission to execute either.
    fs::write(fixture.root.join("config/config.toml"), "[general\ninvalid").unwrap();
    let before = fs::read(&calls).unwrap_or_default();
    let invalid = fixture.run(
        fixture
            .command()
            .args(["shim", "dispatch", "--tool", "node", "--", "--test"])
            .env("PATH", fixture.root.join("shim-missing"))
            .env("RCH_SHIM_REAL_TOOL", &executable)
            .env("RCH_INTERNAL_TEST_PLANNER_FAULT", "simulated-shim-fault")
            .env("RUN_RECORD", &calls)
            .env("GUARD_RECORD", &guard),
        b"",
    );
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("refusing local execution"));
    assert_eq!(fs::read(&calls).unwrap_or_default(), before);

    // Negative classification succeeds in-process without python3 on PATH.
    fixture.configure("hybrid", true);
    let result = fixture.run(
        fixture
            .command()
            .args([
                "shim", "dispatch", "--tool", "node", "--", "app.js", "--test",
            ])
            .env("PATH", &tools)
            .env("RCH_SHIM_REAL_TOOL", &executable)
            .env("RCH_REQUIRE_REMOTE", "1")
            .env("RUN_RECORD", &calls)
            .env("GUARD_RECORD", &guard),
        b"",
    );
    assert_eq!(result.status.code(), Some(17));
    assert_eq!(result.stdout, b"app.js\0--test\0");
    assert_eq!(fs::read(&guard).unwrap(), b"0");
}

#[test]
fn generic_node_test_options_refuse_local_fallback_and_preserve_ordinary_argv() {
    let fixture = Fixture::new();
    let executable = generic_tool_witness(&fixture);
    let tools = executable.parent().unwrap();
    let calls = fixture.project.join("node-calls");
    let guard = fixture.project.join("node-guard");
    let installed = fixture.run(
        fixture
            .command()
            .args(["shim", "install", "--tools", "node"]),
        b"",
    );
    assert!(installed.status.success(), "{:?}", installed.stderr);
    let path = std::env::join_paths([tools, Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let variants: &[&[&str]] = &[
        &[
            "--import",
            "setup with spaces.mjs",
            "--test",
            "literal ; $HOME",
            "",
        ],
        &["-r", "setup.cjs", "--test"],
        &["-rsetup.cjs", "--test"],
        &["--require=setup.cjs", "--import=setup.mjs", "--test"],
        &[
            "--no-warnings",
            "--test-name-pattern",
            "literal ; $HOME",
            "--test",
        ],
    ];
    for args in variants {
        for entry in ["dispatch", "ci"] {
            let before = fs::read(&calls).unwrap_or_default().len();
            let mut command = fixture.command();
            if entry == "dispatch" {
                command.args(["shim", "dispatch", "--tool", "node", "--"]);
            } else {
                command.args(["ci", "--", "node"]);
            }
            command
                .args(*args)
                .env("PATH", &path)
                .env("RCH_SHIM_REAL_TOOL", &executable)
                .env("RUN_RECORD", &calls)
                .env("GUARD_RECORD", &guard);
            let output = fixture.run(&mut command, b"");
            assert_eq!(
                output.status.code(),
                Some(1),
                "{entry}/{args:?}: {:?}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(output.stdout.is_empty());
            assert!(!guard.exists());
            assert_eq!(fs::read(&calls).unwrap_or_default().len(), before);
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("guarded local fallback is not authorized")
            );
            // An explicit remote requirement must retain the same no-start
            // refusal, even when permissive fallback was configured.
            let refused = fixture.run(command.env("RCH_REQUIRE_REMOTE", "1"), b"");
            assert_eq!(
                refused.status.code(),
                Some(1),
                "{entry}/{args:?}: {:?}",
                String::from_utf8_lossy(&refused.stderr)
            );
            let reason = String::from_utf8_lossy(&refused.stderr);
            assert!(
                reason.contains("shared invocation refused before execution"),
                "{reason}"
            );
            assert!(
                reason.contains("guarded local fallback is not authorized"),
                "{reason}"
            );
            assert!(refused.stdout.is_empty());
            assert_eq!(fs::read(&calls).unwrap_or_default().len(), before);
        }
    }
    let args = [
        "--import",
        "setup with spaces.mjs",
        "app.js",
        "literal ; $HOME",
        "",
    ];
    for entry in ["dispatch", "ci"] {
        let before = fs::read(&calls).unwrap_or_default().len();
        let mut command = fixture.command();
        if entry == "dispatch" {
            command.args(["shim", "dispatch", "--tool", "node", "--"]);
        } else {
            command.args(["ci", "--", "node"]);
        }
        let output = fixture.run(
            command
                .args(args)
                .env("PATH", &path)
                .env("RCH_SHIM_REAL_TOOL", &executable)
                .env("RUN_RECORD", &calls)
                .env("GUARD_RECORD", &guard),
            b"",
        );
        assert_eq!(output.status.code(), Some(17));
        let expected: Vec<u8> = args
            .iter()
            .flat_map(|arg| arg.as_bytes().iter().copied().chain([0]))
            .collect();
        assert_eq!(output.stdout, expected);
        assert!(output.stderr.ends_with(b"owned-tool-error"));
        assert_eq!(fs::read(&guard).unwrap(), b"0");
        assert_eq!(fs::read(&calls).unwrap().len(), before + 1);
    }
}

#[test]
fn runtime_shim_and_ci_refuse_missing_mapping_without_leaking_bypass() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let fixture = Fixture::new();
    let native = fixture.root.join("native-tools");
    fs::create_dir(&native).unwrap();
    // The tool is a protocol witness, NOT a claim that pytest or a worker ran.
    let pytest = native.join("pytest");
    fs::write(&pytest, "#!/bin/sh\n[ \"${RCH_GUARDED_LOCAL:-}\" = 1 ] || exit 91\nprintf x >> executions\nprintf '%s\\0' \"$@\"\nprintf tool-error >&2\nexit 7\n").unwrap();
    fs::set_permissions(&pytest, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(env!("CARGO_BIN_EXE_rch"), native.join("rch")).unwrap();
    let installed = fixture.run(
        fixture
            .command()
            .args(["shim", "install", "--tools", "pytest"]),
        b"",
    );
    assert!(
        installed.status.success(),
        "{}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let path =
        std::env::join_paths([native.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let output = fixture.run(
        fixture.command().env("PATH", &path).args([
            "ci",
            "--",
            "pytest",
            "-q",
            "literal space; value",
        ]),
        b"",
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("guarded local fallback is not authorized")
    );
    assert!(!fixture.project.join("executions").exists());
    assert!(
        !fixture.root.join("guard/jobs").exists(),
        "refused runtime must not enter the local guard"
    );

    // An ordinary interpreter is not verification itself; its subprocess must
    // still enter the installed shim instead of inheriting a global bypass.
    let output = fixture.run(
        fixture.command().env("PATH", path).args([
            "ci",
            "--",
            "/usr/bin/python3",
            "-I",
            "-c",
            "import subprocess,sys; sys.exit(subprocess.call(['pytest','nested']))",
        ]),
        b"",
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("guarded local fallback is not authorized")
    );
    assert!(!fixture.project.join("executions").exists());
    assert!(
        !fixture.root.join("guard/jobs").exists(),
        "nested runtime must not bypass remote-only admission"
    );
}

#[test]
fn rtk_build_refusal_never_executes_on_controller_in_remote_required_policy() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let bin = fixture.root.join("bin");
    fs::create_dir(&bin).unwrap();
    let rtk = bin.join("rtk");
    fs::write(
        &rtk,
        "#!/bin/sh\nprintf x >> controller-executions\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&rtk, fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    for args in [
        vec![
            "exec",
            "--",
            "rtk",
            "run",
            "-c",
            "/usr/local/go/bin/go test ./...",
        ],
        vec!["exec", "--verification", "--", "rtk", "cargo", "build"],
        vec!["exec", "--verification", "--", "rtk", "test", "bun", "test"],
        vec![
            "shim",
            "dispatch",
            "--tool",
            "rtk",
            "--",
            "proxy",
            "sh",
            "-c",
            "export X='literal value ; $HOME 中文'; go test ./... && node --test probe.test.cjs",
        ],
    ] {
        let output = fixture.run(
            fixture
                .command()
                .env("PATH", &path)
                .env("RCH_REQUIRE_REMOTE", "1")
                .env("RCH_SHIM_REAL_TOOL", &rtk)
                .args(args),
            b"",
        );
        assert!(!output.status.success());
        assert!(!fixture.project.join("controller-executions").exists());
    }
    let output = fixture.run(
        fixture.command().env("PATH", &path).args([
            "exec",
            "--",
            "rtk",
            "run",
            "-c",
            "printf harmless",
        ]),
        b"",
    );
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(
        fs::read(fixture.project.join("controller-executions")).unwrap(),
        b"x"
    );
    let ordinary = fixture.run(
        fixture.command().args([
            "exec",
            "--",
            "env",
            "RTK_TEE_DIR=/literal",
            "/usr/bin/printf",
            "%s",
            "not-a-build",
        ]),
        b"",
    );
    assert!(ordinary.status.success(), "{:?}", ordinary.stderr);
    assert_eq!(ordinary.stdout, b"not-a-build");
}

#[test]
fn authored_rtk_build_retains_local_raw_logs_but_tests_refuse_local_fallback() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let native = fixture.root.join("native-tools");
    fs::create_dir(&native).unwrap();
    let rtk = native.join("rtk");
    // This writer exercises the RTK tee environment contract only. It does not
    // stand in for RTK compression correctness or live remote execution.
    fs::write(&rtk, "#!/bin/sh\ntest -d \"$RTK_TEE_DIR\" || exit 91\nprintf 'raw\\000\\377' > \"$RTK_TEE_DIR/raw.log\"\nprintf filtered-output\nexit 7\n").unwrap();
    fs::set_permissions(&rtk, fs::Permissions::from_mode(0o700)).unwrap();
    let result = fixture.root.join("rtk.json");
    let path =
        std::env::join_paths([native.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let refused = fixture.run(
        fixture
            .exec()
            .env("PATH", &path)
            .args(["--", "rtk", "go", "test"]),
        b"",
    );
    assert_eq!(refused.status.code(), Some(1));
    assert!(refused.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("guarded local fallback is not authorized")
    );
    let output = fixture.run(
        fixture
            .exec()
            .env("PATH", path)
            .arg("--json-result")
            .arg(&result)
            .args(["--", "rtk", "go", "build"]),
        b"",
    );
    assert_eq!(
        output.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"filtered-output");
    fixture.assert_local_result(&result, "completed", 7);
    let record = fixture.result(&result);
    let details = &record["execution_details"];
    assert_eq!(details["lease_retained"], true);
    let logs = details["logs"]
        .as_array()
        .expect("controller-readable log locations");
    let tee = logs
        .iter()
        .filter_map(Value::as_str)
        .map(PathBuf::from)
        .find(|path| path.is_dir() && path.join("raw.log").is_file())
        .expect("returned tee location must exist after command failure");
    assert!(tee.starts_with(fixture.root.join("guard/jobs")));
    assert_eq!(
        fs::metadata(&tee).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(fs::read(tee.join("raw.log")).unwrap(), b"raw\0\xff");
}

#[test]
fn conflicting_or_invalid_cli_options_fail_before_any_workload() {
    let cases: &[&[&str]] = &[
        &["--shell", "printf shell", "--", "/usr/bin/touch", "marker"],
        &["--timeout", "0", "--", "/usr/bin/touch", "marker"],
        &["--env", "BROKEN", "--", "/usr/bin/touch", "marker"],
        &["--env", "1KEY=value", "--", "/usr/bin/touch", "marker"],
        &[
            "--cwd",
            "absent-directory",
            "--",
            "/usr/bin/touch",
            "marker",
        ],
        &["--workspace", "mirror", "--", "/usr/bin/touch", "marker"],
    ];
    for args in cases {
        let fixture = Fixture::new();
        let output = fixture.run(fixture.exec().args(*args), b"");
        assert!(!output.status.success(), "accepted invalid args {args:?}");
        assert!(
            !fixture.project.join("marker").exists(),
            "executed {args:?}"
        );
    }
}

#[test]
fn machine_stdout_mode_refuses_typed_workload_before_execution() {
    let fixture = Fixture::new();
    let output = fixture.run(
        fixture.command().args([
            "--json",
            "exec",
            "--verification",
            "--shell",
            "printf should-not-run > marker",
        ]),
        b"",
    );
    assert!(!output.status.success());
    assert!(!fixture.project.join("marker").exists());
    let value: Value =
        serde_json::from_slice(&output.stdout).expect("one refusal envelope, not workload output");
    assert_eq!(value["outcome"], "refused");
}

#[test]
fn result_publication_failure_does_not_replay_completed_command() {
    let fixture = Fixture::new();
    let output = fixture.run(
        fixture
            .exec()
            .arg("--json-result")
            .arg(fixture.root.join("absent/result.json"))
            .args(["--shell", "printf x >> executions; printf done"]),
        b"",
    );
    assert!(
        !output.status.success(),
        "missing requested result is a control failure"
    );
    assert_eq!(output.stdout, b"done");
    assert_eq!(fs::read(fixture.project.join("executions")).unwrap(), b"x");
}

#[test]
fn lone_argv_with_spaces_is_an_executable_name_not_shell_source() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let tool = fixture.project.join("a tool with spaces");
    fs::write(&tool, "#!/bin/sh\nprintf literal-executable\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    let output = fixture.run(fixture.exec().arg("--").arg(&tool), b"");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"literal-executable");
}
