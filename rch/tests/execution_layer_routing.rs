//! Execution-layer routing through the real controller and worker binaries.
//! Admission and SSH transport are simulated; tool sentinels record execution.
//! This suite does not establish native agent permission or live-worker acceptance.
//!
//! Verifies execution location AND exact execution count across:
//! 1. PreToolUse passthrough (zero `updatedInput`, zero `permissionDecision`)
//! 2. Simulated permission lifecycle gates preventing all RCH activity before approval
//! 3. Compound commands (`cd project && git status && go test ./... && echo done`)
//!    including failure before workload preventing remote dispatch
//! 4. Go, Rust, Node.js, and Py workload shims vs. ordinary local commands
//! 5. Scripts and nested subprocesses retaining shim interception without duplicate runs
//! 6. PATH precedence (`~/.local/bin/go` shadowing fix via `rch env` + `--wrap-user-bins`)
//!    and absolute executable path interception
//! 7. Worker unavailable & remote-required fail-closed without silent local fallback
//! 8. Environment-dependent tests: allowlisted vars forward while unlisted ambient
//!    agent/credential vars (`CODEX_*`, `GIT_PAGER`, `GITHUB_TOKEN`) stay local
//!    without blocking execution

#![cfg(unix)]

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

fn rch_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rch"))
}

fn worker_bin() -> PathBuf {
    let path = std::env::var_os("RCH_TEST_WORKER_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| rch_bin().with_file_name("rch-wkr"));
    assert!(
        path.is_file(),
        "build rch-wkr alongside rch or set RCH_TEST_WORKER_BIN to the candidate worker binary: {}",
        path.display()
    );
    path.canonicalize().unwrap()
}

fn write_executable(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn count_lines(path: &Path) -> Vec<String> {
    if !path.exists() {
        return Vec::new();
    }
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

/// Simulated `rchd` admission and loopback SSH execute the real worker in a
/// separate environment on this test host. Both use the same canonical tree;
/// execution markers distinguish this environment from the controller.
struct ExecutionRoutingHarness {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    real_bin: PathBuf,
    user_local_bin: PathBuf,
    shared_controller: PathBuf,
    socket_path: PathBuf,
    local_witness: PathBuf,
    remote_witness: PathBuf,
    remote_env_dump: PathBuf,
    remote_argv_dump: PathBuf,
    ssh_witness: PathBuf,
    runtime_tool: String,
    request_count: Arc<AtomicUsize>,
    admitted_count: Arc<AtomicUsize>,
    released_count: Arc<AtomicUsize>,
    stop_daemon: Arc<AtomicBool>,
    daemon_thread: Option<std::thread::JoinHandle<()>>,
}

impl ExecutionRoutingHarness {
    fn new(worker_available: bool, strict_dispatcher: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let home = root.join("home");
        let real_bin = root.join("real-bin");
        let user_local_bin = home.join(".local/bin");
        let shared_controller = root.join("mnt/shared-ctrl");
        let shared_worker = shared_controller.clone();
        let socket_path = root.join("rch.sock");
        let local_witness = root.join("witness-local.log");
        let remote_witness = root.join("witness-remote.log");
        let remote_env_dump = root.join("witness-remote-env.log");
        let remote_argv_dump = root.join("witness-remote-argv.bin");
        let ssh_witness = root.join("witness-ssh.log");

        for dir in [
            &home,
            &real_bin,
            &user_local_bin,
            &shared_controller.join("project"),
            &home.join(".config/rch"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        // A single-host shared mount has the same canonical path on both sides.
        // A symlink alias would correctly fail the product's canonical-path gate.

        // Install fake real toolchain binaries in `real_bin` that record exact location + argv.
        let py_name = format!("py{}", "thon3");
        let pytest_name = format!("py{}", "test");
        for tool in [
            "go",
            "node",
            "cargo",
            "rustc",
            "git",
            "make",
            py_name.as_str(),
            pytest_name.as_str(),
        ] {
            let script = format!(
                r#"#!/bin/sh
set -eu
LOC="${{RCH_EXEC_LOCATION:-local-host}}"
if [ "{tool}" = "rustc" ] && [ "${{1:-}}" = "--print" ] && [ "${{2:-}}" = "sysroot" ]; then
  printf '%s\n' "{sysroot}"
  exit 0
fi
if [ "$LOC" = "remote-worker" ]; then
  printf 'REMOTE|{tool}|%s|%s\n' "$(pwd -P)" "$*" >> "{remote_log}"
  env | sort > "{env_log}"
  printf '%s\0' "$@" > "{argv_log}"
else
  printf 'LOCAL|{tool}|%s|%s\n' "$(pwd -P)" "$*" >> "{local_log}"
fi
if [ "${{FAKE_TOOL_EXIT_CODE:-0}}" != "0" ]; then
  exit "${{FAKE_TOOL_EXIT_CODE}}"
fi
printf '%s:%s:%s\n' "$LOC" "{tool}" "$*"
"#,
                sysroot = root.join("fake-sysroot").display(),
                remote_log = remote_witness.display(),
                env_log = remote_env_dump.display(),
                argv_log = remote_argv_dump.display(),
                local_log = local_witness.display(),
            );
            write_executable(&real_bin.join(tool), &script);
            if tool == py_name || tool == pytest_name {
                let venv = shared_controller.join("project/.venv");
                std::fs::create_dir_all(venv.join("bin")).unwrap();
                std::fs::write(
                    venv.join("pyvenv.cfg"),
                    "home = /usr/bin\nversion = fixture\n",
                )
                .unwrap();
                let interpreter = venv.join("bin/fixture-runtime");
                if !interpreter.exists() {
                    std::os::unix::fs::symlink("/bin/sh", &interpreter).unwrap();
                }
                write_executable(
                    &venv.join("bin").join(tool),
                    &format!(
                        "#!{}\n{}",
                        interpreter.display(),
                        script.strip_prefix("#!/bin/sh\n").unwrap()
                    ),
                );
            }
        }

        // Install `rch` symlink in `real_bin` so shims always find our compiled `rch`.
        std::os::unix::fs::symlink(rch_bin(), real_bin.join("rch")).unwrap();

        // On macOS, flock and GNU timeout live in Homebrew / $GITHUB_PATH rather than
        // /usr/bin. Expose only those locking/timeout primitives inside the isolated
        // worker PATH without leaking ambient host compilers or login profiles.
        if let Some(host_path) = std::env::var_os("PATH") {
            for helper in [
                "flock",
                "timeout",
                "gtimeout",
                "grealpath",
                "gmv",
                "gfind",
                "gstat",
                "rsync",
            ] {
                let dest = real_bin.join(helper);
                if dest.exists()
                    || Path::new("/usr/bin").join(helper).is_file()
                    || Path::new("/bin").join(helper).is_file()
                {
                    continue;
                }
                if let Some(found) = std::env::split_paths(&host_path)
                    .map(|dir| dir.join(helper))
                    .find(|candidate| candidate.is_file())
                {
                    std::os::unix::fs::symlink(found, dest).unwrap();
                }
            }
        }

        // Install loopback `ssh` script in `real_bin` that executes the remote shell
        // command in a sanitized remote worker environment (`RCH_EXEC_LOCATION=remote-worker`).
        let fake_ssh = format!(
            r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
  case "$1" in
    -T|-n|-N|-f) shift ;;
    -o|-i|-p|-l|-F|-S) shift 2 ;;
    -*) shift ;;
    *@*) TARGET="$1"; shift; break ;;
    *) TARGET="$1"; shift; break ;;
  esac
done
REMOTE_CMD="$*"
printf 'SSH\n' >> "{ssh_log}"
exec env -i \
  HOME="{worker_home}" \
  PATH="{real_bin}:/usr/bin:/bin:/usr/sbin:/sbin" \
  TMPDIR="{worker_tmp}" \
  RCH_WKR_BIN="{real_bin}/rch-wkr" \
  RCH_EXEC_LOCATION="remote-worker" \
  /bin/sh -c "$REMOTE_CMD"
"#,
            worker_home = root.join("worker-home").display(),
            real_bin = real_bin.display(),
            worker_tmp = root.join("worker-tmp").display(),
            ssh_log = ssh_witness.display(),
        );
        std::fs::create_dir_all(root.join("worker-home")).unwrap();
        std::fs::create_dir_all(root.join("worker-tmp")).unwrap();
        // Simulate a worker with no login profile. Loading this controller's
        // /etc/profile would replace the private PATH/home/cache configuration.
        // Keep the SSH command and its quoted script intact; only the fixture's
        // worker shell startup is modeled here.
        write_executable(
            &real_bin.join("sh"),
            "#!/bin/sh\nif [ \"${1:-}\" = -lc ]; then shift; exec /bin/sh -c \"$@\"; fi\nexec /bin/sh \"$@\"\n",
        );
        // StageLaunch is a worker subcommand, not an rch multicall operation.
        std::os::unix::fs::symlink(worker_bin(), real_bin.join("rch-wkr")).unwrap();
        write_executable(&real_bin.join("ssh"), &fake_ssh);

        let role = if strict_dispatcher {
            "dispatcher"
        } else {
            "hybrid"
        };
        let allow_fallback = if strict_dispatcher { "false" } else { "true" };
        let identity_file = root.join("id_ed25519");
        std::fs::write(&identity_file, "fake-key\n").unwrap();
        std::fs::set_permissions(&identity_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        let config_toml = format!(
            r#"[general]
enabled = true
role = "{role}"
force_remote = true
socket_path = "{sock}"
log_level = "warn"

[self_healing]
hook_starts_daemon = false
daemon_installs_hooks = false

[compilation]
allow_local_fallback = {allow_fallback}
confidence_threshold = 0.5

[execution]
allowlist = ["go", "node", "cargo", "rustc", "make", "sh", "{py_name}", "{pytest_name}"]

[transfer]
remote_base = "{remote_base}"

[jobs]
local_guard_root = "{guard_root}"

[[jobs.shared_workspaces]]
controller_root = "{ctrl}"
worker_root = "{wkr}"
worker = "agnet-test"

[environment]
allowlist = ["CUSTOM_TEST_FLAG", "FAKE_TOOL_EXIT_CODE", "KILN_REQUIRE_DB", "KILN_TEST_DSN", "GOTOOLCHAIN", "GOPROXY", "GOSUMDB", "CGO_ENABLED", "CUSTOM_ESSENTIAL", "AAA_ENV_0", "AAA_ENV_1", "AAA_ENV_2", "AAA_ENV_3", "AAA_ENV_4", "AAA_ENV_5", "AAA_ENV_6", "AAA_ENV_7", "AAA_ENV_8", "AAA_ENV_9", "AAA_ENV_10", "AAA_ENV_11"]
remote = {{ TMPDIR = "{wkr_tmp}" }}
"#,
            sock = socket_path.display(),
            remote_base = root.join("remote-base").display(),
            guard_root = root.join("local-guard").display(),
            ctrl = shared_controller.display(),
            wkr = shared_worker.display(),
            wkr_tmp = root.join("worker-tmp").display(),
        );
        std::fs::create_dir_all(root.join("remote-base")).unwrap();
        std::fs::create_dir_all(root.join("local-guard")).unwrap();
        std::fs::write(home.join(".config/rch/config.toml"), config_toml).unwrap();

        let admitted_count = Arc::new(AtomicUsize::new(0));
        let released_count = Arc::new(AtomicUsize::new(0));
        let request_count = Arc::new(AtomicUsize::new(0));
        let stop_daemon = Arc::new(AtomicBool::new(false));

        let daemon_thread = if worker_available {
            let listener = UnixListener::bind(&socket_path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let admitted = Arc::clone(&admitted_count);
            let released = Arc::clone(&released_count);
            let id_file = identity_file.display().to_string();
            let rbase = root.join("remote-base").display().to_string();
            let requests = Arc::clone(&request_count);
            let stop = Arc::clone(&stop_daemon);
            Some(std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            requests.fetch_add(1, Ordering::SeqCst);
                            handle_mock_daemon_conn(stream, &admitted, &released, &id_file, &rbase);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(error) => panic!("fixture daemon accept failed: {error}"),
                    }
                }
            }))
        } else {
            None
        };

        Self {
            _temp: temp,
            root,
            home,
            real_bin,
            user_local_bin,
            shared_controller,
            socket_path,
            local_witness,
            remote_witness,
            remote_env_dump,
            remote_argv_dump,
            ssh_witness,
            runtime_tool: py_name,
            request_count,
            admitted_count,
            released_count,
            stop_daemon,
            daemon_thread,
        }
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("RCH_STATE_HOME", self.root.join("state"))
            .env("RCH_CONFIG_DIR", self.home.join(".config/rch"))
            .env("RCH_SOCKET_PATH", &self.socket_path)
            .env("RCH_NO_SELF_HEALING", "1")
            .env("RCH_NO_UPDATE_CHECK", "1")
            .env("NO_COLOR", "1")
            .env("PATH", self.shim_path())
            .current_dir(self.shared_controller.join("project"));
        command
    }

    fn assert_no_effects(&self) {
        assert_eq!(self.request_count.load(Ordering::SeqCst), 0);
        assert_eq!(self.admitted_count.load(Ordering::SeqCst), 0);
        assert_eq!(self.released_count.load(Ordering::SeqCst), 0);
        assert!(count_lines(&self.ssh_witness).is_empty());
        assert!(count_lines(&self.local_witness).is_empty());
        assert!(count_lines(&self.remote_witness).is_empty());
        assert!(!self.root.join("state/job-leases").exists());
    }

    fn set_allowlist(&self, tools: &[&str]) {
        let path = self.home.join(".config/rch/config.toml");
        let mut config: toml::Value =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["execution"]["allowlist"] = toml::Value::Array(
            tools
                .iter()
                .map(|tool| toml::Value::String((*tool).into()))
                .collect(),
        );
        std::fs::write(path, toml::to_string(&config).unwrap()).unwrap();
    }

    fn install_shims(&self, wrap_user_bins: bool) {
        let mut cmd = self.command(rch_bin());
        cmd.env("HOME", &self.home)
            .env(
                "PATH",
                format!(
                    "{}:{}:/usr/bin:/bin",
                    self.user_local_bin.display(),
                    self.real_bin.display()
                ),
            )
            .args(["shim", "install", "--no-toolchains"]);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "cargo shim install failed: {out:?}");

        let mut tools_cmd = self.command(rch_bin());
        tools_cmd
            .env("HOME", &self.home)
            .env(
                "PATH",
                format!(
                    "{}:{}:/usr/bin:/bin",
                    self.user_local_bin.display(),
                    self.real_bin.display()
                ),
            )
            .args(["shim", "install", "--tools", "all"]);
        if wrap_user_bins {
            tools_cmd.arg("--wrap-user-bins");
        }
        let out = tools_cmd.output().unwrap();
        assert!(out.status.success(), "generic shim install failed: {out:?}");
    }

    fn shim_path(&self) -> String {
        format!(
            "{}:{}:{}:{}:/usr/bin:/bin",
            self.home.join(".rch/shims").display(),
            self.user_local_bin.display(),
            self.shared_controller.join("project/.venv/bin").display(),
            self.real_bin.display()
        )
    }

    fn install_rtk(&self) {
        let tool = std::env::var_os("RCH_TEST_RTK_BIN")
            .expect("set RCH_TEST_RTK_BIN to the native RTK executable for wrapper acceptance");
        std::os::unix::fs::symlink(tool, self.real_bin.join("rtk")).unwrap();
        self.install_shims(false);
    }

    fn clear_witnesses(&self) {
        let _ = std::fs::remove_file(&self.local_witness);
        let _ = std::fs::remove_file(&self.remote_witness);
        let _ = std::fs::remove_file(&self.remote_env_dump);
    }
}

impl Drop for ExecutionRoutingHarness {
    fn drop(&mut self) {
        self.stop_daemon.store(true, Ordering::SeqCst);
        if let Some(thread) = self.daemon_thread.take() {
            let _ = thread.join();
        }
        eprintln!(
            "routing witnesses: requests={}, admitted={}, released={}, local={:?}, remote={:?}",
            self.request_count.load(Ordering::SeqCst),
            self.admitted_count.load(Ordering::SeqCst),
            self.released_count.load(Ordering::SeqCst),
            count_lines(&self.local_witness),
            count_lines(&self.remote_witness),
        );
    }
}

fn handle_mock_daemon_conn(
    mut stream: UnixStream,
    admitted: &Arc<AtomicUsize>,
    released: &Arc<AtomicUsize>,
    identity_file: &str,
    remote_base: &str,
) {
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut content_length = 0usize;
    // The daemon protocol sends one line, without HTTP headers. Only consume
    // headers for an actual HTTP request, otherwise we wait for our own reply.
    while request_line.contains(" HTTP/") {
        let mut hdr = String::new();
        if reader.read_line(&mut hdr).unwrap_or(0) == 0 || hdr == "\r\n" || hdr == "\n" {
            break;
        }
        if let Some(rest) = hdr.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
    }
    if content_length > 0 {
        let mut body = vec![0u8; content_length];
        let _ = reader.read_exact(&mut body);
    }

    let request_target = request_line.split_whitespace().nth(1).unwrap();
    let (route, query) = request_target
        .split_once('?')
        .unwrap_or((request_target, ""));
    let selection = matches!(
        route,
        "/select-worker"
            | "/select-worker/disk-budget"
            | "/select-toolchain-environment"
            | "/select-toolchain-environment/disk-budget"
    );
    if route.starts_with("/select-") {
        assert!(selection, "unsupported fixture selection route: {route}");
    }
    if route.starts_with("/select-toolchain-environment") {
        let fields = query
            .split('&')
            .map(|field| {
                let (key, value) = field.split_once('=').unwrap();
                (key, urlencoding::decode(value).unwrap().into_owned())
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let toolchain: rch_common::ToolchainInfo =
            serde_json::from_str(&fields["toolchain"]).unwrap();
        assert!(!toolchain.channel.is_empty());
        assert_eq!(fields["runtime"], "rust");
        let environment: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&fields["toolchain_environment"]).unwrap();
        rch_common::execution_storage::validate_remote_environment(&environment).unwrap();
        eprintln!("simulated admission: route={route}, toolchain={toolchain:?}");
    }
    let body_json = if selection {
        assert!(request_line.starts_with("GET "));
        let build_id = admitted.fetch_add(1, Ordering::SeqCst) + 1;
        serde_json::json!({
            "protocol_version": 1,
            "worker": {
                "id": "agnet-test",
                "host": "127.0.0.1",
                "user": "worker",
                "identity_file": identity_file,
                "slots_available": 16,
                "speed_score": 95.0,
                "remote_base": remote_base,
                "declared_os": if cfg!(target_os = "macos") { "macos" } else { "linux" }
            },
            "reason": "success",
            "build_id": build_id
        })
    } else if request_line.starts_with("POST /release-worker") {
        released.fetch_add(1, Ordering::SeqCst);
        serde_json::json!({ "ok": true })
    } else if request_line.starts_with("GET /admission")
        || request_line.starts_with("GET /daemon/admission")
    {
        serde_json::json!({ "open": true, "state": "open" })
    } else {
        serde_json::json!({ "ok": true })
    };

    let payload = serde_json::to_string(&body_json).unwrap();
    let resp = format!(
        "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        payload.len(),
        payload
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

#[test]
fn pre_tool_use_never_emits_updated_input_or_permission_decision() {
    let harness = ExecutionRoutingHarness::new(true, true);
    let commands = [
        "cargo build --release",
        "cd project && git status && go test ./... && echo done",
        "RCH_REQUIRE_REMOTE=1 cargo test --workspace",
        "pytest -q",
        &format!("rtk proxy .venv/bin/{} -m pytest -q", harness.runtime_tool),
        &format!(
            "rtk proxy bash -c 'exec .venv/bin/{} -m pytest --collect-only -q'",
            harness.runtime_tool
        ),
    ];

    for cmd in commands {
        // 1. Fast startup hook entrypoint (argc == 1, piped stdin)
        let payload = serde_json::json!({
            "tool_name": "Bash",
            "tool_input": { "command": cmd }
        })
        .to_string();

        let mut child = harness
            .command(rch_bin())
            .env("HOME", &harness.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "fast passthrough failed for {cmd}: {out:?}"
        );
        assert!(
            out.stdout.is_empty(),
            "PreToolUse fast path emitted non-empty stdout for {cmd}: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );

        // 2. Full async runtime hook entrypoint (`rch --no-self-healing` with piped stdin)
        let mut full_child = harness
            .command(rch_bin())
            .arg("--no-self-healing")
            .env("HOME", &harness.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        full_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let full_out = full_child.wait_with_output().unwrap();
        assert!(
            full_out.status.success(),
            "full hook passthrough failed for {cmd}: {full_out:?}"
        );
        assert!(
            full_out.stdout.is_empty(),
            "PreToolUse full path emitted non-empty stdout for {cmd}: {:?}",
            String::from_utf8_lossy(&full_out.stdout)
        );
    }
    harness.assert_no_effects();
}

#[test]
fn rtk_permitted_test_leaf_preserves_selected_venv_and_runs_once() {
    let harness = ExecutionRoutingHarness::new(true, true);
    harness.install_rtk();
    harness.set_allowlist(&["pytest"]);
    let venv = harness.shared_controller.join("project/.venv");
    let selected = venv.join("bin").join(&harness.runtime_tool);
    let script = std::fs::read_to_string(&selected).unwrap();
    let (shebang, body) = script.split_once('\n').unwrap();
    write_executable(
        &selected,
        &format!(
            "{shebang}\ncase \"$0\" in {}/*|{}/*) ;; *) printf 'lost lexical venv entry point' >&2; exit 92;; esac\nprintf 'runtime-out\\000\\377'\nprintf 'runtime-err\\000\\376' >&2\n{body}",
            shell_words::quote(venv.join("bin").to_str().unwrap()),
            shell_words::quote(
                harness
                    .shared_controller
                    .join("project/active-venv/bin")
                    .to_str()
                    .unwrap()
            )
        ),
    );
    // Model a venv whose selected executable points outside the environment,
    // as a system interpreter does. The payload rejects canonicalized argv[0].
    let target = harness.root.join("selected-runtime");
    std::fs::rename(&selected, &target).unwrap();
    std::os::unix::fs::symlink(target, &selected).unwrap();
    write_executable(
        &harness.real_bin.join(&harness.runtime_tool),
        "#!/bin/sh\nprintf 'wrong worker default' >&2\nexit 91\n",
    );
    let tool = harness.runtime_tool.trim_end_matches('3');
    std::os::unix::fs::symlink(
        venv.join("bin").join(&harness.runtime_tool),
        venv.join("bin").join(tool),
    )
    .unwrap();
    // A lexical venv executable can be a symlink to a different installation.
    // Preserve that entry point rather than replacing it with its target.
    let alias = venv
        .join("bin")
        .join(format!("{}.13", harness.runtime_tool));
    std::os::unix::fs::symlink(venv.join("bin").join(tool), &alias).unwrap();
    let commands = [
        format!(
            "rtk proxy .venv/bin/{tool} -m pytest -q tests/test_ci_path_filter.py tests/test_check_tag_ci_gate.py tests/test_regression_plan.py"
        ),
        format!(
            "rtk proxy bash -c 'exec .venv/bin/{tool} -m pytest --collect-only -q tests/test_ci_path_filter.py'"
        ),
        format!(
            "rtk proxy .venv/bin/{}.13 -m pytest -q 'literal ; $HOME'",
            harness.runtime_tool
        ),
        format!(
            "rtk proxy {} -m pytest -q 'two words'",
            harness.runtime_tool
        ),
        "rtk proxy pytest -q 'two words'".into(),
        "rtk proxy pytest -m unittest -q".into(),
        format!("rch exec --verification -- rtk proxy .venv/bin/{tool} -m pytest -q"),
        "rch ci -- pytest -q 'literal space; value'".into(),
        "rch ci -- /bin/sh -c 'pytest nested'".into(),
        format!("rtk proxy .venv/bin/{tool} -W ignore -X dev -m pytest -m unittest -q"),
    ];
    for (index, command) in commands.iter().enumerate() {
        let tee_root = harness.root.join("state/job-leases/rtk-output");
        let previous_tee = std::fs::read_dir(&tee_root)
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .collect::<std::collections::BTreeSet<_>>();
        let before = harness.admitted_count.load(Ordering::SeqCst);
        let local_before = count_lines(&harness.local_witness).len();
        let remote_before = count_lines(&harness.remote_witness).len();
        let mut child = harness.command("/bin/sh");
        if index > 0 {
            child.env("VIRTUAL_ENV", &venv);
        }
        let output = child
            .args(["-c", command])
            .env("CUSTOM_TEST_FLAG", "literal value")
            .env("CODEX_PRIVATE_SENTINEL", "must-stay-local")
            .env("FAKE_TOOL_EXIT_CODE", if index == 1 { "7" } else { "0" })
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(if index == 1 { 7 } else { 0 }),
            "{command}: {output:?}"
        );
        if index == 0 {
            assert!(
                output.stdout.starts_with(b"runtime-out\0\xff"),
                "{output:?}"
            );
            assert!(
                output
                    .stderr
                    .windows(b"runtime-err\0\xfe".len())
                    .any(|bytes| bytes == b"runtime-err\0\xfe"),
                "{output:?}"
            );
        }
        assert_eq!(harness.admitted_count.load(Ordering::SeqCst), before + 1);
        assert_eq!(harness.released_count.load(Ordering::SeqCst), before + 1);
        assert_eq!(count_lines(&harness.local_witness).len(), local_before);
        let remote = count_lines(&harness.remote_witness);
        assert_eq!(remote.len(), remote_before + 1, "{command}: {remote:?}");
        assert!(
            remote.last().unwrap().contains(
                &harness
                    .shared_controller
                    .join("project")
                    .display()
                    .to_string()
            )
        );
        let environment = std::fs::read_to_string(&harness.remote_env_dump).unwrap();
        if index == 0 {
            assert!(!environment.contains("VIRTUAL_ENV="));
        } else {
            assert!(environment.contains(&format!("VIRTUAL_ENV={}\n", venv.display())));
        }
        assert!(environment.contains("CUSTOM_TEST_FLAG=literal value\n"));
        assert!(!environment.contains("CODEX_PRIVATE_SENTINEL"));
        if index == 1 {
            let added = std::fs::read_dir(&tee_root)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| !previous_tee.contains(path))
                .collect::<Vec<_>>();
            assert_eq!(
                added.len(),
                1,
                "failed RTK invocation must retain its own raw output"
            );
            let tee = &added[0];
            assert_eq!(
                std::fs::metadata(tee).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert!(
                std::fs::read(tee.join("outer.stdout"))
                    .unwrap()
                    .starts_with(b"runtime-out\0\xff")
            );
            assert!(
                std::fs::read(tee.join("outer.stderr"))
                    .unwrap()
                    .windows(b"runtime-err\0\xfe".len())
                    .any(|bytes| bytes == b"runtime-err\0\xfe")
            );
        }
        if index == 2 {
            assert_eq!(
                std::fs::read(&harness.remote_argv_dump).unwrap(),
                b"-m\0pytest\0-q\0literal ; $HOME\0"
            );
        }
        if index == 7 {
            assert_eq!(
                std::fs::read(&harness.remote_argv_dump).unwrap(),
                b"-q\0literal space; value\0"
            );
        }
        if index == 8 {
            assert_eq!(
                std::fs::read(&harness.remote_argv_dump).unwrap(),
                b"nested\0"
            );
        }
    }
    let alias = harness.shared_controller.join("project/active-venv");
    std::os::unix::fs::symlink(&venv, &alias).unwrap();
    let before = harness.admitted_count.load(Ordering::SeqCst);
    let path = std::env::join_paths([
        harness.home.join(".rch/shims"),
        alias.join("bin"),
        harness.real_bin.clone(),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
    ])
    .unwrap();
    let output = harness
        .command("/bin/sh")
        .args(["-c", &format!("{} -m pytest -q", harness.runtime_tool)])
        .env("PATH", path)
        .env("VIRTUAL_ENV", &alias)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "activated lexical venv alias: {output:?}"
    );
    assert_eq!(harness.admitted_count.load(Ordering::SeqCst), before + 1);
    assert!(
        std::fs::read_to_string(&harness.remote_env_dump)
            .unwrap()
            .contains(&format!("VIRTUAL_ENV={}\n", alias.display()))
    );
}

#[test]
fn wrapper_authority_never_comes_from_outer_names_or_shell_mixtures() {
    for allowed in [vec![], vec!["rtk", "sh", "bash"], vec!["cargo"]] {
        let harness = ExecutionRoutingHarness::new(true, false);
        harness.install_rtk();
        harness.set_allowlist(&allowed);
        for suffix in [
            format!("proxy .venv/bin/{} -m pytest -q", harness.runtime_tool),
            format!(
                "proxy bash -c 'exec .venv/bin/{} -m pytest --collect-only -q'",
                harness.runtime_tool
            ),
        ] {
            let output = harness
                .command("rtk")
                .args(shell_words::split(&suffix).unwrap())
                .output()
                .unwrap();
            assert!(
                !output.status.success(),
                "{allowed:?}: {suffix}: {output:?}"
            );
            assert!(String::from_utf8_lossy(&output.stderr).contains("execution.allowlist"));
        }
        harness.assert_no_effects();
    }
    let harness = ExecutionRoutingHarness::new(true, true);
    harness.install_rtk();
    harness.set_allowlist(&["pytest", "rtk", "sh", "bash"]);
    for source in [
        "pytest -q; touch must-not-run",
        "pytest -q && touch must-not-run",
        "false || pytest -q",
        "false && pytest -q",
        "pytest -q | cat",
        "exec pytest -q > capture",
        "exec pytest $DYNAMIC",
        "exec $(printf pytest) -q",
        "eval 'pytest -q'",
        "command pytest -q",
        "exec -a alternate pytest -q",
        "export X=1; pytest -q",
        "exec pytest -q;",
        "if true; then pytest; fi",
    ] {
        let output = harness
            .command("rtk")
            .args(["proxy", "bash", "-c", source])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{source}: {output:?}");
        let typed = harness
            .command(rch_bin())
            .args([
                "exec",
                "--verification",
                "--require-remote",
                "--shell",
                source,
            ])
            .output()
            .unwrap();
        assert!(
            !typed.status.success(),
            "typed verification: {source}: {typed:?}"
        );
    }
    harness.assert_no_effects();
    // The client-owned shell still owns short circuit evaluation. A command
    // never reached by that shell causes no decision, admission or execution.
    let output = harness
        .command("/bin/sh")
        .args(["-c", "false && rtk proxy pytest -q"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    harness.assert_no_effects();
}

#[test]
fn leaf_decision_obeys_effective_project_policy_and_ordinary_commands_stay_local() {
    let harness = ExecutionRoutingHarness::new(true, true);
    harness.install_rtk();
    let project = harness.shared_controller.join("project");
    let args = ["proxy", harness.runtime_tool.as_str(), "-m", "pytest", "-q"];
    // The unmodified built-in default excludes the test leaf.
    let default = rch_common::ExecutionConfig::default();
    harness.set_allowlist(
        &default
            .allowlist
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );
    let decide = || {
        harness
            .command(rch_bin())
            .args(["--json", "shim", "decide", "--tool", "rtk", "--"])
            .args(args)
            .env("RCH_SHIM_REAL_TOOL", harness.real_bin.join("rtk"))
            .output()
            .unwrap()
    };
    let output = decide();
    assert!(output.status.success(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["action"], "controller");
    assert_eq!(value["data"]["effective_policy"]["workload_base"], "pytest");
    assert_eq!(
        value["data"]["effective_policy"]["workload_permitted"],
        false
    );
    harness.assert_no_effects();
    harness.set_allowlist(&[harness.runtime_tool.as_str()]);
    let output = harness.command("rtk").args(args).output().unwrap();
    assert!(
        !output.status.success(),
        "interpreter entry authorized a denied leaf: {output:?}"
    );
    harness.assert_no_effects();
    harness.set_allowlist(&["pytest"]);
    let value: Value = serde_json::from_slice(&decide().stdout).unwrap();
    assert_eq!(
        value["data"]["effective_policy"]["workload_permitted"],
        true
    );
    std::fs::create_dir_all(project.join(".rch")).unwrap();
    std::fs::write(
        project.join(".rch/config.toml"),
        "[execution]\nallowlist = ['rtk', 'sh']\n",
    )
    .unwrap();
    let value: Value = serde_json::from_slice(&decide().stdout).unwrap();
    assert_eq!(
        value["data"]["effective_policy"]["workload_permitted"],
        false
    );
    let output = harness.command("rtk").args(args).output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    harness.assert_no_effects();
    for args in [
        vec!["proxy", harness.runtime_tool.as_str(), "-m", "mypy", "src"],
        vec!["proxy", harness.runtime_tool.as_str(), "-c", "pytest"],
        vec!["proxy", "printf", "%s", "pytest -q"],
    ] {
        let output = harness.command("rtk").args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    assert_eq!(count_lines(&harness.local_witness).len(), 2);
    assert!(count_lines(&harness.remote_witness).is_empty());
    assert_eq!(harness.admitted_count.load(Ordering::SeqCst), 0);
}

#[test]
fn selected_runtime_refuses_missing_mismatched_and_unmapped_environments() {
    for failure in ["missing", "activation", "mapping", "worker-change"] {
        let harness = ExecutionRoutingHarness::new(true, false);
        harness.install_rtk();
        harness.set_allowlist(&["pytest"]);
        let venv = harness.shared_controller.join("project/.venv");
        let program = if failure == "missing" {
            format!(".missing/bin/{}", harness.runtime_tool)
        } else {
            harness.runtime_tool.clone()
        };
        if failure == "mapping" {
            let path = harness.home.join(".config/rch/config.toml");
            let mut config: toml::Value =
                toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            config["jobs"]["shared_workspaces"] = toml::Value::Array(vec![]);
            config["general"]["force_remote"] = toml::Value::Boolean(false);
            std::fs::write(path, toml::to_string(&config).unwrap()).unwrap();
        }
        if failure == "worker-change" {
            let path = harness.real_bin.join("ssh");
            let original = std::fs::read_to_string(&path).unwrap();
            // Mutation after worker resolution must still fail its launch
            // recheck; controller identity is deliberately irrelevant.
            let script = original.replacen(
                "set -eu",
                &format!(
                    "set -eu\ncase \"$*\" in *validate-runtime*) printf 'home = /different\\n' > {} ;; esac",
                    shell_words::quote(venv.join("pyvenv.cfg").to_str().unwrap())
                ),
                1,
            );
            write_executable(&path, &script);
        }
        let output = harness
            .command("rtk")
            .args(["proxy", &program, "-m", "pytest", "-q"])
            .env(
                "VIRTUAL_ENV",
                if failure == "activation" {
                    harness.root.join("other")
                } else {
                    venv
                },
            )
            .output()
            .unwrap();
        assert!(!output.status.success(), "{failure}: {output:?}");
        assert!(
            count_lines(&harness.local_witness).is_empty(),
            "{failure}: hidden local execution"
        );
        assert!(
            count_lines(&harness.remote_witness).is_empty(),
            "{failure}: workload started"
        );
        assert!(
            harness.admitted_count.load(Ordering::SeqCst) <= 1,
            "duplicate dispatch"
        );
    }
}

#[test]
fn selected_runtime_activation_and_explicit_clear_override_worker_defaults() {
    let harness = ExecutionRoutingHarness::new(true, true);
    harness.install_rtk();
    harness.set_allowlist(&["pytest"]);
    let config_path = harness.home.join(".config/rch/config.toml");
    let mut config: toml::Value =
        toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    config["environment"]["remote"]
        .as_table_mut()
        .unwrap()
        .insert(
            "VIRTUAL_ENV".into(),
            toml::Value::String("/unselected/worker-default".into()),
        );
    std::fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();
    let venv = harness.shared_controller.join("project/.venv");
    let executable = venv.join("bin").join(&harness.runtime_tool);
    let active = harness
        .command("rtk")
        .args(["proxy", executable.to_str().unwrap(), "-m", "pytest", "-q"])
        .env("VIRTUAL_ENV", &venv)
        .output()
        .unwrap();
    assert!(active.status.success(), "{active:?}");
    assert!(
        std::fs::read_to_string(&harness.remote_env_dump)
            .unwrap()
            .contains(&format!("VIRTUAL_ENV={}\n", venv.display()))
    );
    let cleared = harness
        .command(rch_bin())
        .args([
            "exec",
            "--verification",
            "--env",
            "VIRTUAL_ENV=",
            "--",
            "rtk",
            "proxy",
            executable.to_str().unwrap(),
            "-m",
            "pytest",
            "-q",
        ])
        .output()
        .unwrap();
    assert!(cleared.status.success(), "{cleared:?}");
    assert!(
        std::fs::read_to_string(&harness.remote_env_dump)
            .unwrap()
            .contains("VIRTUAL_ENV=\n")
    );
    let unselected = harness
        .command("rtk")
        .args(["proxy", executable.to_str().unwrap(), "-m", "pytest", "-q"])
        .output()
        .unwrap();
    assert!(!unselected.status.success(), "{unselected:?}");
    assert!(String::from_utf8_lossy(&unselected.stderr).contains("worker runtime does not belong"));
    assert_eq!(count_lines(&harness.remote_witness).len(), 2);
    assert!(count_lines(&harness.local_witness).is_empty());
    assert_eq!(
        std::fs::read_to_string(&config_path).unwrap(),
        toml::to_string(&config).unwrap()
    );
}

#[test]
fn test_dispatch_has_no_controller_runtime_and_worker_resolves_once() {
    let harness = ExecutionRoutingHarness::new(true, true);
    harness.install_rtk();
    harness.set_allowlist(&["pytest", "go", "node", "cargo"]);
    let venv = harness.shared_controller.join("project/.venv");
    let retained = harness
        .shared_controller
        .join("project/worker-runtime-storage");
    std::fs::rename(&venv, &retained).unwrap();
    assert!(!venv.exists());
    let ssh = harness.real_bin.join("ssh");
    let original = std::fs::read_to_string(&ssh).unwrap();
    // The worker view gains the environment only at worker-side resolution.
    // An implementation that opens cfg/interpreter/ELF files on the controller
    // before dispatch cannot pass this fixture.
    write_executable(&ssh, &original.replacen("set -eu", &format!(
        "set -eu\ncase \"$*\" in *resolve-runtime*) if [ -d {retained} ]; then /bin/mv {retained} {venv}; fi ;; esac",
        retained = shell_words::quote(retained.to_str().unwrap()),
        venv = shell_words::quote(venv.to_str().unwrap()),
    ), 1));
    let local_bin = harness.root.join("controller-transport-only");
    std::fs::create_dir(&local_bin).unwrap();
    for (name, target) in [
        ("rch", rch_bin()),
        ("ssh", ssh),
        ("env", PathBuf::from("/usr/bin/env")),
        ("sh", PathBuf::from("/bin/sh")),
        ("bash", PathBuf::from("/bin/bash")),
    ] {
        std::os::unix::fs::symlink(target, local_bin.join(name)).unwrap();
    }
    let path = std::env::join_paths([harness.home.join(".rch/shims"), local_bin]).unwrap();
    let executable = format!(".venv/bin/{}", harness.runtime_tool);
    let commands = [
        vec![
            "rtk".into(),
            "proxy".into(),
            executable.clone(),
            "-m".into(),
            "pytest".into(),
            "-q".into(),
            "tests/test_ci_path_filter.py".into(),
            "tests/test_check_tag_ci_gate.py".into(),
            "tests/test_regression_plan.py".into(),
        ],
        vec![
            "rtk".into(),
            "proxy".into(),
            "bash".into(),
            "-c".into(),
            format!("exec {executable} -m pytest --collect-only -q tests/test_ci_path_filter.py"),
        ],
        vec![harness.runtime_tool.clone(), "-m".into(), "pytest".into()],
        vec!["pytest".into(), "-q".into()],
        vec!["go".into(), "test".into(), "./...".into()],
        vec!["node".into(), "--test".into(), "suite.js".into()],
        vec!["cargo".into(), "test".into()],
    ];
    for (index, args) in commands.iter().enumerate() {
        let before = harness.admitted_count.load(Ordering::SeqCst);
        if index < 2 {
            let decision = harness
                .command(rch_bin())
                .args(["--json", "shim", "decide", "--tool", "rtk", "--", "proxy"])
                .args(&args[2..])
                .env("PATH", &path)
                .output()
                .unwrap();
            assert!(decision.status.success(), "{decision:?}");
            let value: Value = serde_json::from_slice(&decision.stdout).unwrap();
            assert_eq!(value["data"]["action"], "controller");
        }
        assert_eq!(harness.admitted_count.load(Ordering::SeqCst), before);
        let output = harness
            .command(&args[0])
            .args(&args[1..])
            .env("PATH", &path)
            .env("VIRTUAL_ENV", &venv)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(harness.admitted_count.load(Ordering::SeqCst), before + 1);
        assert_eq!(harness.released_count.load(Ordering::SeqCst), before + 1);
        assert_eq!(count_lines(&harness.remote_witness).len(), index + 1);
        assert!(count_lines(&harness.local_witness).is_empty());
        if index + 1 < 4 {
            std::fs::rename(&venv, &retained).unwrap();
        }
    }
    // Missing ordinary tools stay ordinary; they cannot gain test authority.
    let ordinary = harness
        .command("go")
        .arg("version")
        .env("PATH", &path)
        .output()
        .unwrap();
    assert!(!ordinary.status.success(), "{ordinary:?}");
    assert_eq!(
        harness.admitted_count.load(Ordering::SeqCst),
        commands.len()
    );
    assert!(count_lines(&harness.local_witness).is_empty());
    let native = harness.root.join("native-frontends/pytest");
    std::fs::create_dir(native.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(rch_bin(), &native).unwrap();
    let output = harness
        .command(&native)
        .arg("-q")
        .env("PATH", &path)
        .env("VIRTUAL_ENV", &venv)
        .output()
        .unwrap();
    assert!(output.status.success(), "native frontend: {output:?}");
    assert_eq!(
        count_lines(&harness.remote_witness).len(),
        commands.len() + 1
    );
    assert_eq!(
        harness.admitted_count.load(Ordering::SeqCst),
        commands.len() + 1
    );
    // Missing selected worker environment must not choose the worker default.
    let missing = harness
        .command(&native)
        .arg("-q")
        .env("PATH", &path)
        .env(
            "VIRTUAL_ENV",
            harness.shared_controller.join("project/missing-env"),
        )
        .output()
        .unwrap();
    assert!(!missing.status.success(), "{missing:?}");
    assert_eq!(
        count_lines(&harness.remote_witness).len(),
        commands.len() + 1
    );
    assert!(count_lines(&harness.local_witness).is_empty());
}

#[test]
fn worker_validates_runtime_identity_without_executing_selected_program() {
    let harness = ExecutionRoutingHarness::new(false, true);
    let venv = harness.shared_controller.join("project/.venv");
    let selected = venv.join("bin/native-runtime");
    std::fs::copy("/bin/true", &selected).unwrap();
    let runtime = rch_common::invocation::SelectedRuntime::capture(selected.clone()).unwrap();
    let request = serde_json::to_string(&runtime).unwrap();
    let verify = || {
        harness
            .command(worker_bin())
            .args(["validate-runtime", &request])
            .output()
            .unwrap()
    };
    let result = verify();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"rch-selected-runtime-v1:ok\n");
    let overridden = harness
        .command(worker_bin())
        .args(["validate-runtime", &request])
        .env(
            "LD_LIBRARY_PATH",
            harness.root.join("unconfigured-loader-path"),
        )
        .output()
        .unwrap();
    assert!(!overridden.status.success());
    assert!(String::from_utf8_lossy(&overridden.stderr).contains("ambient loader override"));
    std::fs::copy("/bin/false", &selected).unwrap();
    let mismatch = verify();
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("identity mismatch"));
    std::fs::rename(&selected, venv.join("bin/retained-runtime")).unwrap();
    let absent = verify();
    assert!(!absent.status.success());
    assert!(String::from_utf8_lossy(&absent.stderr).contains("not executable"));
    harness.assert_no_effects();
}

#[test]
fn required_test_route_refuses_ambiguous_or_foreign_worker_identity() {
    let harness = ExecutionRoutingHarness::new(true, true);
    harness.install_shims(false);
    let path = harness.home.join(".config/rch/config.toml");
    let mut config: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mappings = config["jobs"]["shared_workspaces"].as_array_mut().unwrap();
    let mut other = mappings[0].clone();
    other["worker"] = toml::Value::String("another-caller-test-worker".into());
    mappings.push(other);
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let result = harness
        .command("go")
        .args(["test", "./..."])
        .output()
        .unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("exactly one configured shared worker")
    );
    harness.assert_no_effects();
    let foreign = harness
        .command(rch_bin())
        .args([
            "exec",
            "--verification",
            "--worker",
            "unmapped-owner",
            "--",
            "go",
            "test",
        ])
        .output()
        .unwrap();
    assert!(!foreign.status.success(), "{foreign:?}");
    harness.assert_no_effects();
    let pinned = harness
        .command(rch_bin())
        .args([
            "exec",
            "--verification",
            "--worker",
            "agnet-test",
            "--",
            "go",
            "test",
        ])
        .output()
        .unwrap();
    assert!(pinned.status.success(), "{pinned:?}");
    assert_eq!(harness.admitted_count.load(Ordering::SeqCst), 1);
    assert_eq!(count_lines(&harness.remote_witness).len(), 1);
    assert!(count_lines(&harness.local_witness).is_empty());
}

#[test]
fn simulated_approval_lifecycle_has_zero_effects_until_shell_execution() {
    let harness = ExecutionRoutingHarness::new(true, true);
    harness.install_shims(false);

    // This is a process-level lifecycle simulation, not evidence of a native
    // agent refusal. The original command passes through the retired hook and
    // a separate gate process starts the shell only on an explicit stdin token.
    let original_cmd = "cd project && git status && go test ./... && echo done";
    let hook_payload = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": { "command": original_cmd }
    })
    .to_string();
    let mut hook = harness
        .command(rch_bin())
        .env("HOME", &harness.home)
        .env("PATH", harness.shim_path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .as_mut()
        .unwrap()
        .write_all(hook_payload.as_bytes())
        .unwrap();
    let hook_out = hook.wait_with_output().unwrap();
    assert!(hook_out.status.success() && hook_out.stdout.is_empty());

    harness.assert_no_effects();
    for state in ["denied", "cancelled", "approved"] {
        let mut gate = harness.command("/bin/sh")
            .args([
                "-c",
                "printf 'pending\\n'; IFS= read -r decision || exit 125; [ \"$decision\" = approve ] || exit 126; exec /bin/sh -c \"$1\"",
                "permission-lifecycle-fixture",
                original_cmd,
            ])
            .current_dir(&harness.shared_controller)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pending = [0_u8; 8];
        gate.stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut pending)
            .unwrap();
        assert_eq!(&pending, b"pending\n");
        assert!(
            gate.try_wait().unwrap().is_none(),
            "gate must remain pending"
        );
        harness.assert_no_effects();
        match state {
            "denied" => gate.stdin.take().unwrap().write_all(b"deny\n").unwrap(),
            "cancelled" => gate.kill().unwrap(),
            "approved" => gate.stdin.take().unwrap().write_all(b"approve\n").unwrap(),
            _ => unreachable!(),
        }
        let output = gate.wait_with_output().unwrap();
        if state == "approved" {
            assert!(output.status.success(), "{output:?}");
            assert_eq!(harness.admitted_count.load(Ordering::SeqCst), 1);
            assert_eq!(count_lines(&harness.local_witness).len(), 1);
            assert_eq!(count_lines(&harness.remote_witness).len(), 1);
            assert!(String::from_utf8_lossy(&output.stdout).ends_with("done\n"));
        } else {
            assert!(!output.status.success());
            if state == "denied" {
                assert_eq!(output.status.code(), Some(126));
            }
            harness.assert_no_effects();
        }
    }
}

#[test]
fn compound_command_routes_only_workload_remotely_and_preserves_short_circuit_semantics() {
    let harness = ExecutionRoutingHarness::new(true, true);
    harness.install_shims(false);
    let echo_marker = harness.root.join("echo-done.marker");

    // Case A: Full compound command succeeds
    let cmd = format!(
        "cd project && git status && go test ./... && printf 'done\\n' > '{}'",
        echo_marker.display()
    );
    let out = harness
        .command("/bin/sh")
        .args(["-c", &cmd])
        .current_dir(&harness.shared_controller)
        .env("HOME", &harness.home)
        .env("PATH", harness.shim_path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "compound command failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let local_runs = count_lines(&harness.local_witness);
    let remote_runs = count_lines(&harness.remote_witness);
    assert_eq!(
        local_runs.len(),
        1,
        "expected exactly 1 local tool run (git status), got: {local_runs:?}"
    );
    assert!(local_runs[0].starts_with("LOCAL|git|"));
    assert!(local_runs[0].ends_with("|status"));

    assert_eq!(
        remote_runs.len(),
        1,
        "expected exactly 1 remote workload run (go test ./...), got: {remote_runs:?}"
    );
    assert!(remote_runs[0].starts_with("REMOTE|go|"));
    assert!(remote_runs[0].ends_with("|test ./..."));
    assert_eq!(std::fs::read_to_string(&echo_marker).unwrap(), "done\n");
    assert_eq!(harness.admitted_count.load(Ordering::SeqCst), 1);
    assert_eq!(harness.released_count.load(Ordering::SeqCst), 1);

    // Case B: Failure BEFORE `go test` (`git status` exits 17) must prevent remote dispatch
    harness.clear_witnesses();
    let _ = std::fs::remove_file(&echo_marker);
    let fail_before = harness
        .command("/bin/sh")
        .args(["-c", &cmd])
        .current_dir(&harness.shared_controller)
        .env("HOME", &harness.home)
        .env("PATH", harness.shim_path())
        .env("FAKE_TOOL_EXIT_CODE", "17")
        .output()
        .unwrap();
    assert_eq!(fail_before.status.code(), Some(17));
    assert_eq!(count_lines(&harness.local_witness).len(), 1);
    assert!(
        count_lines(&harness.remote_witness).is_empty(),
        "remote worker must not be dispatched when prior && stage fails"
    );
    assert!(!echo_marker.exists());
    assert_eq!(harness.admitted_count.load(Ordering::SeqCst), 1);

    // A reached remote failure propagates once and prevents the final && stage.
    harness.clear_witnesses();
    let failure_marker = harness.root.join("remote-failure-tail.marker");
    let output = harness
        .command("/bin/sh")
        .args([
            "-c",
            &format!(
                "git status && FAKE_TOOL_EXIT_CODE=23 go test ./... && printf unexpected > '{}'",
                failure_marker.display()
            ),
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(23), "{output:?}");
    assert_eq!(count_lines(&harness.local_witness).len(), 1);
    assert_eq!(count_lines(&harness.remote_witness).len(), 1);
    assert_eq!(harness.admitted_count.load(Ordering::SeqCst), 2);
    assert_eq!(harness.released_count.load(Ordering::SeqCst), 2);
    assert!(!failure_marker.exists());
}

#[test]
fn multi_language_workloads_ordinary_commands_and_nested_scripts_execute_once_at_expected_location()
{
    let harness = ExecutionRoutingHarness::new(true, true);
    harness.install_shims(false);
    let project = harness.shared_controller.join("project");
    let py_tool = format!("py{}", "thon3");
    let pytest_tool = format!("py{}", "test");

    // 1. Ordinary non-workload commands stay local (0 remote admissions)
    for ordinary in [
        "go version",
        "go env GOPATH",
        "node -e 'console.log(1)'",
        &format!("{py_tool} -c 'print(1)'"),
    ] {
        harness.clear_witnesses();
        let before = harness.admitted_count.load(Ordering::SeqCst);
        let out = harness
            .command("/bin/sh")
            .args(["-c", ordinary])
            .current_dir(&project)
            .env("HOME", &harness.home)
            .env("PATH", harness.shim_path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{ordinary} failed: {out:?}");
        assert_eq!(count_lines(&harness.local_witness).len(), 1, "{ordinary}");
        assert!(
            count_lines(&harness.remote_witness).is_empty(),
            "{ordinary}"
        );
        assert_eq!(harness.admitted_count.load(Ordering::SeqCst), before);
    }

    // The sentinel compiler does not implement toolchain discovery. Declare
    // its simulated identity explicitly so real admission still validates it.
    std::fs::write(project.join("rust-toolchain"), "1.75.0\n").unwrap();

    // 2. Go, Node.js, and Py test workloads each execute ONCE on the remote worker (0 local)
    for (workload, expected_prefix) in [
        ("go test ./...", "REMOTE|go|"),
        (
            "rch exec --verification -- cargo test --offline",
            "REMOTE|cargo|",
        ),
        ("node --test test/unit.test.mjs", "REMOTE|node|"),
        (
            &format!("{py_tool} -m {pytest_tool} -q"),
            &format!("REMOTE|{py_tool}|"),
        ),
        (
            &format!("{pytest_tool} -q tests/"),
            &format!("REMOTE|{pytest_tool}|"),
        ),
    ] {
        harness.clear_witnesses();
        let out = harness
            .command("/bin/sh")
            .args(["-c", workload])
            .current_dir(&project)
            .env("HOME", &harness.home)
            .env("PATH", harness.shim_path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{workload} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            count_lines(&harness.local_witness).is_empty(),
            "{workload} unexpectedly ran locally"
        );
        let remote = count_lines(&harness.remote_witness);
        assert_eq!(
            remote.len(),
            1,
            "{workload} must run once remotely: {remote:?}"
        );
        assert!(remote[0].starts_with(expected_prefix), "{remote:?}");
    }

    // 3. Script & nested subprocess invoking `go version` (local) + `go test ./pkg` (remote)
    //    plus quotes/spaces argument boundary preservation.
    let runner_script = project.join("run_checks.sh");
    write_executable(
        &runner_script,
        "#!/bin/sh\nset -eu\ngo version\ngo test -run 'TestWith Spaces' ./...\n",
    );
    harness.clear_witnesses();
    let out = harness
        .command(&runner_script)
        .current_dir(&project)
        .env("HOME", &harness.home)
        .env("PATH", harness.shim_path())
        .output()
        .unwrap();
    assert!(out.status.success(), "nested script failed: {out:?}");
    let local = count_lines(&harness.local_witness);
    let remote = count_lines(&harness.remote_witness);
    assert_eq!(local.len(), 1);
    assert!(local[0].ends_with("|version"));
    assert_eq!(remote.len(), 1);
    assert_eq!(
        std::fs::read(&harness.remote_argv_dump).unwrap(),
        b"test\0-run\0TestWith Spaces\0./...\0"
    );
}

#[test]
fn path_shadowing_and_absolute_user_binary_paths_are_resolved_and_reversible() {
    let harness = ExecutionRoutingHarness::new(true, true);
    let project = harness.shared_controller.join("project");

    // Simulate Kiln session setup: `~/.local/bin/go` is a symlink to real `go` placed
    // AHEAD of `~/.rch/shims` on PATH!
    let local_bin_go = harness.user_local_bin.join("go");
    std::os::unix::fs::symlink(harness.real_bin.join("go"), &local_bin_go).unwrap();

    // Install shims WITHOUT `--wrap-user-bins` first to verify shadowing detection & `rch env` fix.
    harness.install_shims(false);
    let shadowed_path = format!(
        "{}:{}:{}:/usr/bin:/bin",
        harness.user_local_bin.display(),
        harness.home.join(".rch/shims").display(),
        harness.real_bin.display()
    );

    let status_out = harness
        .command(rch_bin())
        .args(["--json", "shim", "status"])
        .env("HOME", &harness.home)
        .env("PATH", &shadowed_path)
        .output()
        .unwrap();
    assert!(status_out.status.success());
    let status_json: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    let go_entry = status_json["generic_tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["tool"] == "go")
        .expect("go generic status");
    assert_eq!(go_entry["on_path_ahead"], false);
    assert!(
        go_entry["shadowed_by"]
            .as_str()
            .unwrap()
            .ends_with(".local/bin/go")
    );

    // Fix 1: Sourcing `~/.rch/env` (or `eval "$(rch env --shell sh)"`) moves `~/.rch/shims`
    // ahead of `~/.local/bin` without duplicates.
    harness.clear_witnesses();
    let env_fixed = harness
        .command("/bin/sh")
        .args(["-c", ". \"$HOME/.rch/env\" && go test ./..."])
        .current_dir(&project)
        .env("HOME", &harness.home)
        .env("PATH", &shadowed_path)
        .output()
        .unwrap();
    assert!(
        env_fixed.status.success(),
        "env-fixed run failed: {env_fixed:?}"
    );
    assert!(count_lines(&harness.local_witness).is_empty());
    assert_eq!(count_lines(&harness.remote_witness).len(), 1);

    // Fix 2: `--wrap-user-bins` wraps `~/.local/bin/go` so EVEN a shadowed PATH OR
    // an explicit absolute-path `~/.local/bin/go test ./...` routes through RCH without recursion!
    harness.install_shims(true);
    harness.clear_witnesses();
    let abs_out = harness
        .command(&local_bin_go)
        .args(["test", "./..."])
        .current_dir(&project)
        .env("HOME", &harness.home)
        .env("PATH", &shadowed_path)
        .output()
        .unwrap();
    assert!(
        abs_out.status.success(),
        "wrapped absolute ~/.local/bin/go failed: stderr={}",
        String::from_utf8_lossy(&abs_out.stderr)
    );
    assert!(count_lines(&harness.local_witness).is_empty());
    assert_eq!(count_lines(&harness.remote_witness).len(), 1);

    // And ordinary `~/.local/bin/go version` still runs locally via `.<tool>.rch-real` without recursion!
    harness.clear_witnesses();
    let ver_out = harness
        .command(&local_bin_go)
        .arg("version")
        .current_dir(&project)
        .env("HOME", &harness.home)
        .env("PATH", &shadowed_path)
        .output()
        .unwrap();
    assert!(
        ver_out.status.success(),
        "wrapped go version failed: {ver_out:?}"
    );
    assert_eq!(count_lines(&harness.local_witness).len(), 1);
    assert!(count_lines(&harness.remote_witness).is_empty());

    // Reversible uninstall restores the original symlink at `~/.local/bin/go`.
    let un_out = harness
        .command(rch_bin())
        .args(["shim", "uninstall"])
        .env("HOME", &harness.home)
        .env("PATH", &shadowed_path)
        .output()
        .unwrap();
    assert!(un_out.status.success());
    assert!(
        std::fs::symlink_metadata(&local_bin_go)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn worker_unavailable_and_remote_required_fail_closed_without_local_fallback() {
    // No daemon listening (`worker_available = false`), strict dispatcher role (`strict_dispatcher = true`).
    let harness = ExecutionRoutingHarness::new(false, true);
    harness.install_shims(false);
    let project = harness.shared_controller.join("project");

    let out = harness
        .command("/bin/sh")
        .args(["-c", "go test ./..."])
        .current_dir(&project)
        .env("HOME", &harness.home)
        .env("PATH", harness.shim_path())
        .env("RCH_REQUIRE_REMOTE", "1")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "remote-required workload must fail when worker/daemon is unavailable"
    );
    assert!(
        count_lines(&harness.local_witness).is_empty(),
        "strict remote workload must NEVER silently fall back to local execution"
    );
    assert!(count_lines(&harness.remote_witness).is_empty());
}

#[test]
fn environment_dependent_tests_preserve_safe_vars_without_forwarding_unrelated_credentials() {
    let harness = ExecutionRoutingHarness::new(true, true);
    harness.install_shims(false);
    let project = harness.shared_controller.join("project");

    let out = harness
        .command("/bin/sh")
        .args(["-c", "go test ./..."])
        .current_dir(&project)
        .env("HOME", &harness.home)
        .env("PATH", harness.shim_path())
        .env("CUSTOM_TEST_FLAG", "expected-value-42")
        .env("CODEX_APPLY_PATCH_PRESERVE_LINE_ENDINGS", "1")
        .env("CODEX_CI", "1")
        .env("CODEX_SANDBOX_NETWORK_DISABLED", "1")
        .env("CODEX_SESSION_ID", "sess-local-only")
        .env("CODEX_THREAD_ID", "thread-local-only")
        .env("CODEX_TOOL_CALL_ID", "call-local-only")
        .env("CODEX_VERSION", "0.177.3")
        .env("GIT_PAGER", "cat")
        .env("GITHUB_TOKEN", "ghp_supersecrettoken1234567890")
        .output()
        .unwrap();
    assert!(out.status.success(), "go test failed: {out:?}");
    assert_eq!(count_lines(&harness.remote_witness).len(), 1);
    assert!(count_lines(&harness.local_witness).is_empty());

    let remote_env = std::fs::read_to_string(&harness.remote_env_dump).unwrap();
    assert!(
        remote_env.contains("CUSTOM_TEST_FLAG=expected-value-42"),
        "{remote_env}"
    );
    for local_only in [
        "CODEX_APPLY_PATCH_PRESERVE_LINE_ENDINGS",
        "CODEX_CI",
        "CODEX_SANDBOX_NETWORK_DISABLED",
        "CODEX_SESSION_ID",
        "CODEX_THREAD_ID",
        "CODEX_TOOL_CALL_ID",
        "CODEX_VERSION",
        "GIT_PAGER",
        "PGPASSWORD",
        "GITHUB_TOKEN",
        "ghp_supersecrettoken",
    ] {
        assert!(
            !remote_env.contains(local_only),
            "unlisted ambient variable {local_only} leaked to worker:\n{remote_env}"
        );
    }
}

#[test]
fn direct_verification_preserves_permitted_ambient_environment_without_forward_env() {
    let harness = ExecutionRoutingHarness::new(true, true);
    let output = harness
        .command(rch_bin())
        .args(["exec", "--verification", "--", "go", "test", "./..."])
        .env("CUSTOM_TEST_FLAG", "ambient-permitted-value")
        .env("UNRELATED_PRIVATE_VALUE", "must-stay-on-controller")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(harness.admitted_count.load(Ordering::SeqCst), 1);
    assert_eq!(count_lines(&harness.remote_witness).len(), 1);
    assert!(count_lines(&harness.local_witness).is_empty());
    let remote_env = std::fs::read_to_string(&harness.remote_env_dump).unwrap();
    assert!(
        remote_env.contains("CUSTOM_TEST_FLAG=ambient-permitted-value"),
        "{remote_env}"
    );
    assert!(
        !remote_env.contains("UNRELATED_PRIVATE_VALUE"),
        "{remote_env}"
    );
    assert!(
        !remote_env.contains("must-stay-on-controller"),
        "{remote_env}"
    );
}

#[test]
fn original_tool_allowlist_precedes_functional_job_admission() {
    let harness = ExecutionRoutingHarness::new(true, true);
    harness.install_shims(false);
    harness.set_allowlist(&["cargo"]);
    for source in ["go test ./...", "make"] {
        let output = harness
            .command("/bin/sh")
            .args(["-c", source])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "cargo-only policy accepted {source}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("execution.allowlist"),
            "{output:?}"
        );
        harness.assert_no_effects();
    }
    let output = harness
        .command(rch_bin())
        .args([
            "exec",
            "--verification",
            "--job",
            "--",
            "go",
            "test",
            "./...",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "explicit job positive control failed: {output:?}"
    );
    assert_eq!(harness.admitted_count.load(Ordering::SeqCst), 1);
    assert!(count_lines(&harness.local_witness).is_empty());
    assert_eq!(count_lines(&harness.remote_witness).len(), 1);
}

#[test]
fn go_change_directory_routes_test_once_and_leaves_version_local() {
    let harness = ExecutionRoutingHarness::new(true, true);
    harness.install_shims(false);
    let child = harness.shared_controller.join("project/child dir");
    std::fs::create_dir(&child).unwrap();
    let output = harness
        .command("/bin/sh")
        .args(["-c", "go -C 'child dir' test -run 'Test With Spaces' ./..."])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(harness.admitted_count.load(Ordering::SeqCst), 1);
    assert!(count_lines(&harness.local_witness).is_empty());
    assert_eq!(
        count_lines(&harness.remote_witness),
        vec![format!(
            "REMOTE|go|{}|test -run Test With Spaces ./...",
            child.display()
        )]
    );
    assert_eq!(
        std::fs::read(&harness.remote_argv_dump).unwrap(),
        b"test\0-run\0Test With Spaces\0./...\0"
    );
    harness.clear_witnesses();
    let output = harness
        .command("/bin/sh")
        .args(["-c", "go -C 'child dir' version"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(harness.admitted_count.load(Ordering::SeqCst), 1);
    assert_eq!(count_lines(&harness.local_witness).len(), 1);
    assert!(count_lines(&harness.remote_witness).is_empty());
}

#[test]
#[ignore = "requires an explicit real Node executable"]
fn real_node_test_runs_once_in_worker_environment_with_native_streams() {
    let node = PathBuf::from(
        std::env::var_os("RCH_TEST_NODE_BIN").expect("explicit Node executable required"),
    );
    assert!(node.is_absolute() && node.is_file());
    let harness = ExecutionRoutingHarness::new(true, true);
    let project = harness.shared_controller.join("project");
    std::fs::write(
        project.join("routing.test.cjs"),
        r#"const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
test('execution location, preserved environment, and exact payload count', () => {
  assert.equal(process.env.RCH_EXEC_LOCATION, 'remote-worker');
  assert.equal(process.env.CUSTOM_TEST_FLAG, 'real-node-permitted');
  fs.appendFileSync('node-payload-witness', `${process.env.RCH_EXEC_LOCATION}|${process.cwd()}\n`);
  process.stdout.write('REAL_NODE_PAYLOAD_ONCE\n');
  process.stderr.write('REAL_NODE_STDERR\n');
});
"#,
    )
    .unwrap();
    write_executable(
        &harness.real_bin.join("node"),
        &format!(
            "#!/bin/sh\nset -eu\nif [ \"${{RCH_EXEC_LOCATION:-}}\" = remote-worker ]; then printf 'REMOTE|node|%s|%s\\n' \"$(pwd -P)\" \"$*\" >> '{}'; else printf 'LOCAL|node|%s|%s\\n' \"$(pwd -P)\" \"$*\" >> '{}'; fi\nexec {} \"$@\"\n",
            harness.remote_witness.display(),
            harness.local_witness.display(),
            shell_words::quote(node.to_str().unwrap()),
        ),
    );
    harness.install_shims(false);
    let output = harness
        .command("/bin/sh")
        .args(["-c", "node --test routing.test.cjs"])
        .env("CUSTOM_TEST_FLAG", "real-node-permitted")
        .output()
        .unwrap();
    assert!(output.status.success(), "real Node test failed: {output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("REAL_NODE_PAYLOAD_ONCE"));
    // Node's test runner owns child output framing, including stderr placement.
    let combined = [output.stdout.as_slice(), output.stderr.as_slice()].concat();
    assert!(String::from_utf8_lossy(&combined).contains("REAL_NODE_STDERR"));
    assert_eq!(count_lines(&harness.local_witness), Vec::<String>::new());
    assert_eq!(
        count_lines(&harness.remote_witness),
        vec![format!(
            "REMOTE|node|{}|--test routing.test.cjs",
            project.display()
        )]
    );
    assert_eq!(
        count_lines(&project.join("node-payload-witness")),
        vec![format!("remote-worker|{}", project.display())]
    );
    assert_eq!(harness.admitted_count.load(Ordering::SeqCst), 1);
    assert_eq!(harness.released_count.load(Ordering::SeqCst), 1);
    eprintln!("real Node witness: {}", String::from_utf8_lossy(&combined));
}

#[test]
#[ignore = "requires explicit real Cargo and rustc executables"]
fn real_rust_test_runs_offline_once_with_private_build_outputs() {
    let cargo = PathBuf::from(
        std::env::var_os("RCH_TEST_CARGO_BIN").expect("explicit Cargo executable required"),
    );
    let rustc = PathBuf::from(
        std::env::var_os("RCH_TEST_RUSTC_BIN").expect("explicit rustc executable required"),
    );
    assert!(cargo.is_absolute() && cargo.is_file());
    assert!(rustc.is_absolute() && rustc.is_file());
    let harness = ExecutionRoutingHarness::new(true, true);
    // Resolve the actual supplied compiler during admission, and use that
    // identical executable for the offline workload. No synthetic version pin.
    write_executable(
        &harness.real_bin.join("rustc"),
        &format!(
            "#!/bin/sh\nexec {} \"$@\"\n",
            shell_words::quote(rustc.to_str().unwrap())
        ),
    );
    let project = harness.shared_controller.join("project");
    std::fs::create_dir(project.join("src")).unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"elr-native-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    ).unwrap();
    std::fs::write(project.join("src/lib.rs"), r#"#[cfg(test)]
mod tests {
    #[test]
    fn execution_location_environment_and_exact_payload_count() {
        use std::io::Write;
        assert_eq!(std::env::var("RCH_EXEC_LOCATION").unwrap(), "remote-worker");
        assert_eq!(std::env::var("CUSTOM_TEST_FLAG").unwrap(), "real-rust-permitted");
        let cwd = std::env::current_dir().unwrap();
        let mut witness = std::fs::OpenOptions::new().create(true).append(true).open("rust-payload-witness").unwrap();
        writeln!(witness, "remote-worker|{}", cwd.display()).unwrap();
        println!("REAL_RUST_PAYLOAD_ONCE");
        eprintln!("REAL_RUST_STDERR");
    }
}
"#).unwrap();
    let cargo_home = harness.root.join("worker-cargo-home");
    let cargo_target = harness.root.join("worker-cargo-target");
    std::fs::create_dir(&cargo_home).unwrap();
    write_executable(
        &harness.real_bin.join("cargo"),
        &format!(
            "#!/bin/sh\nset -eu\nif [ \"${{RCH_EXEC_LOCATION:-}}\" = remote-worker ]; then printf 'REMOTE|cargo|%s|%s\\n' \"$(pwd -P)\" \"$*\" >> '{}'; else printf 'LOCAL|cargo|%s|%s\\n' \"$(pwd -P)\" \"$*\" >> '{}'; fi\nexport RUSTC={} CARGO_HOME={} CARGO_TARGET_DIR={} CARGO_NET_OFFLINE=true\nexec {} \"$@\"\n",
            harness.remote_witness.display(),
            harness.local_witness.display(),
            shell_words::quote(rustc.to_str().unwrap()),
            shell_words::quote(cargo_home.to_str().unwrap()),
            shell_words::quote(cargo_target.to_str().unwrap()),
            shell_words::quote(cargo.to_str().unwrap()),
        ),
    );
    let output = harness
        .command(rch_bin())
        .args([
            "exec",
            "--verification",
            "--",
            "cargo",
            "test",
            "--offline",
            "--lib",
            "--message-format=json",
            "--",
            "--nocapture",
        ])
        .env("CUSTOM_TEST_FLAG", "real-rust-permitted")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "real offline Rust test failed: {output:?}"
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("REAL_RUST_PAYLOAD_ONCE"));
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("REAL_RUST_STDERR"));
    assert_eq!(count_lines(&harness.local_witness), Vec::<String>::new());
    assert_eq!(
        count_lines(&harness.remote_witness),
        vec![format!(
            "REMOTE|cargo|{}|test --offline --lib --message-format=json -- --nocapture",
            project.display()
        )]
    );
    assert_eq!(
        count_lines(&project.join("rust-payload-witness")),
        vec![format!("remote-worker|{}", project.display())]
    );
    let artifacts = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| message["reason"] == "compiler-artifact")
        .filter_map(|message| message["executable"].as_str().map(PathBuf::from))
        .collect::<Vec<_>>();
    assert_eq!(artifacts.len(), 1, "expected one compiled test executable");
    assert!(artifacts[0].is_file());
    assert!(
        artifacts[0]
            .canonicalize()
            .unwrap()
            .starts_with(cargo_target.canonicalize().unwrap())
    );
    assert!(!project.join("target").exists());
    assert!(!cargo_home.join("registry/src").exists());
    assert_eq!(harness.admitted_count.load(Ordering::SeqCst), 1);
    assert_eq!(harness.released_count.load(Ordering::SeqCst), 1);
    eprintln!(
        "real Rust witness: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}
