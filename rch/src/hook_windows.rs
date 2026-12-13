//! Windows/non-Unix stub hook implementation.
//!
//! RCH's daemon communication currently uses Unix domain sockets. On non-Unix
//! platforms the passive hook remains fail-open. Explicit `rch exec` is
//! different: an unsupported transport cannot waive remote-only or no-fallback
//! policy and silently start a local build.

pub(crate) use crate::config::configured_incident_ledger;
use crate::error::PlatformError;
use rch_common::{
    CommandPriority, CommandTimingBreakdown, CompilationKind, RequiredRuntime, SelectionResponse,
    ToolchainInfo, WorkerId,
};
use std::io::Read;
use std::path::PathBuf;

// The pure command-parsing / project-identity helpers are platform-neutral
// and are shared verbatim with the Unix hook (bd-86oa1): one implementation,
// included by path into both backends so they can never drift.
#[path = "hook/command_parsing.rs"]
mod command_parsing;

pub(crate) use command_parsing::{
    cargo_job_count_for_command, config_local_policy, estimate_cores_for_command,
    extract_project_name, extract_project_name_with_policy, preferred_workers,
    project_topology_local_reason,
};

pub(crate) const EXIT_TEST_FAILURES: i32 = 101;
pub(crate) const EXIT_ARTIFACT_TRANSFER_FAILED: i32 = 102;
pub(crate) const EXIT_REMOTE_REQUIRED_REFUSED: i32 = 103;

/// Non-Unix placeholder for clean-overlay source policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CleanOverlaySpec;

/// Re-quote command argv tokens for shell round-tripping, matching Unix `hook.rs`.
pub(crate) fn join_exec_command(command_parts: &[String]) -> String {
    let mut normalized_parts = if command_parts.len() == 1 {
        match shell_words::split(&command_parts[0]) {
            Ok(parts) if parts.len() > 1 => parts,
            _ => command_parts.to_vec(),
        }
    } else {
        command_parts.to_vec()
    };
    if normalized_parts
        .first()
        .is_some_and(|part| is_shell_assignment(part))
    {
        normalized_parts.insert(0, "env".to_string());
    }
    shell_words::join(normalized_parts)
}

fn is_shell_assignment(token: &str) -> bool {
    token.split_once('=').is_some_and(|(key, _)| {
        !key.is_empty()
            && key.chars().enumerate().all(|(index, ch)| {
                ch == '_' || ch.is_ascii_alphabetic() || index > 0 && ch.is_ascii_digit()
            })
    })
}

pub(crate) fn planner_failure_requires_refusal(config: &rch_common::RchConfig) -> bool {
    let env_requires_remote = std::env::var("RCH_REQUIRE_REMOTE").ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on" | "enabled"
        )
    });
    env_requires_remote
        || matches!(config.general.role, rch_common::BoxRole::Dispatcher)
        || !config.compilation.allow_local_fallback
}

pub(crate) fn required_runtime_for_job(command: &str) -> RequiredRuntime {
    let classification = rch_common::classify_command(command);
    if classification.command_prefix.is_some() {
        return RequiredRuntime::None;
    }
    required_runtime_for_kind(classification.kind)
}

pub(crate) async fn resolve_command_toolchain(
    command: &str,
    required_runtime: RequiredRuntime,
    project_root: Option<&std::path::Path>,
    _clean_overlay: Option<&CleanOverlaySpec>,
) -> anyhow::Result<Option<ToolchainInfo>> {
    if !required_runtime.needs_rust_toolchain() {
        return Ok(None);
    }
    match rch_common::rustup_toolchain_from_command(command) {
        Ok(Some(name)) => Ok(crate::toolchain::parse_channel_string(&name).ok()),
        Ok(None) => Ok(project_root.and_then(|root| crate::toolchain::detect_toolchain(root).ok())),
        Err(_) => Ok(None),
    }
}

/// Let the normal non-Unix hook consume stdin and allow local execution.
pub(crate) fn try_fast_passthrough() -> bool {
    false
}

/// Report unsupported ownership probes honestly to the reliability doctor.
pub(crate) mod ssh {
    pub(crate) use crate::doctor::MirrorOwnershipProbe;

    pub(crate) async fn probe_worker_mirror_ownership(
        _worker: &rch_common::WorkerConfig,
        _canonical_root: &std::path::Path,
    ) -> MirrorOwnershipProbe {
        MirrorOwnershipProbe::Unprobeable(
            "mirror-ownership probing requires the Unix SSH transport".to_owned(),
        )
    }
}

/// Topology mutation requires the Unix ownership-locking SSH transport.
pub(crate) async fn run_owned_worker_topology_command(
    _worker: &rch_common::WorkerConfig,
    _canonical_root: &std::path::Path,
    _alias_root: &std::path::Path,
    _command: &str,
) -> anyhow::Result<std::process::Output> {
    anyhow::bail!("worker topology mutation requires the Unix ownership-locking SSH transport")
}

/// Install the fail-open hook-mode panic handler.
///
/// On Unix this prevents a panic in classify/serde/cache from surfacing as a
/// non-zero exit (which Claude Code would interpret as "deny"). The non-Unix
/// stub always allows, so there is nothing to install — the no-op exists so
/// `main` keeps a single call shape on every platform.
pub(crate) fn install_hook_mode_panic_handler() {}

/// Run the PreToolUse hook.
///
/// On non-Unix platforms, RCH currently cannot talk to `rchd` (Unix sockets),
/// so we always allow the command (empty stdout).
pub async fn run_hook() -> anyhow::Result<()> {
    // Consume stdin to avoid surprising callers that expect input to be read,
    // but always fail-open.
    let mut _buf = String::new();
    let _ = std::io::stdin().read_to_string(&mut _buf);
    Ok(())
}

/// Execute locally only when the caller and configuration permit it.
///
/// Non-Unix clients do not support daemon-based offloading. Every refusal below
/// precedes local shell creation; this does not change the passive hook policy.
pub async fn run_exec(
    base: Option<String>,
    dependency_bases: Vec<String>,
    clean_overlay: bool,
    overlay_paths: Vec<PathBuf>,
    no_overlay: bool,
    source_content_receipt: bool,
    sync_only: bool,
    job: bool,
    result_dirs: Vec<PathBuf>,
    result_dest: Option<PathBuf>,
    fresh_result_dirs: bool,
    required_tools: Vec<String>,
    exact_worker: Option<WorkerId>,
    caller_requires_remote: bool,
    command_parts: Vec<String>,
    invocation: Option<rch_common::invocation::InvocationOptions>,
    _out_ctx: &crate::ui::context::OutputContext,
) -> anyhow::Result<()> {
    if sync_only {
        anyhow::bail!(
            "--sync-only requires source admission and upload through the Unix daemon transport; no local command was started"
        );
    }
    if exact_worker.is_some() {
        anyhow::bail!("--worker remote admission requires the Unix daemon transport");
    }
    if caller_requires_remote {
        anyhow::bail!(
            "--require-remote: remote execution requires the Unix daemon transport; no local command was started"
        );
    }
    if invocation.is_some() {
        anyhow::bail!("explicit invocation semantics require a Linux dispatcher");
    }
    if clean_overlay
        || base.is_some()
        || !dependency_bases.is_empty()
        || !overlay_paths.is_empty()
        || no_overlay
    {
        anyhow::bail!("clean-overlay remote execution is not supported on non-Unix clients");
    }
    if source_content_receipt {
        anyhow::bail!("source-content receipts require the Unix rsync transport");
    }
    // Job admission (bd-bu3fb) and declared result dirs (bd-p0yoo) ride the
    // Unix rsync/daemon transport; keep the refusal explicit rather than
    // silently running the job locally with different semantics.
    if fresh_result_dirs {
        anyhow::bail!(
            "--fresh-result-dirs requires guarded preparation on a Linux worker through the Unix daemon transport"
        );
    }
    if job {
        anyhow::bail!("--job remote admission requires the Unix daemon transport");
    }
    if !result_dirs.is_empty() {
        anyhow::bail!("--result-dir requires the Unix rsync transport");
    }
    if result_dest.is_some() {
        anyhow::bail!("--result-dest requires guarded publication through the Unix transport");
    }
    if !required_tools.is_empty() {
        anyhow::bail!("--require-tool requires the Unix daemon transport");
    }
    let command = command_parts.join(" ");
    if command.is_empty() {
        anyhow::bail!("No command provided to exec");
    }

    let require_remote = exec_policy_env("RCH_REQUIRE_REMOTE")?;
    let force_remote = exec_policy_env("RCH_FORCE_REMOTE")?;
    // Loading configuration is mandatory here. A parse/read failure cannot
    // establish that a configured no-local-fallback policy permits execution.
    let config = crate::config::load_config()?;
    let reason = rch_common::exec_policy::unavailable_remote_fallback(
        &command,
        &config,
        require_remote.as_deref(),
        force_remote.as_deref(),
    )
    .map_err(|reason| {
        anyhow::anyhow!(
            "{reason}: remote execution requires the Unix daemon transport; no local command was started"
        )
    })?;
    eprintln!("[RCH] local ({reason}; Unix daemon transport unavailable)");

    let status = std::process::Command::new("cmd") // ubs:ignore — explicit local execution permitted by the policy above.
        .arg("/C")
        .arg(&command)
        .status()?;

    std::process::exit(status.code().unwrap_or(1));
}

fn exec_policy_env(name: &str) -> anyhow::Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            anyhow::bail!("{name} is not valid Unicode; execution policy is unknown")
        }
    }
}

/// Query the daemon for a worker.
///
/// On non-Unix platforms this returns an error, which upstream treats as
/// "daemon unreachable" and fails open to local execution.
pub(crate) async fn query_daemon(
    _socket_path: &str,
    _project: &str,
    _cores: u32,
    _disk_headroom_gib: u32,
    _command: &str,
    _toolchain: Option<&ToolchainInfo>,
    _required_runtime: RequiredRuntime,
    _command_priority: CommandPriority,
    _classification_duration_us: u64,
    _hook_pid: Option<u32>,
    _local_wrapper_id: Option<&str>,
    _wait_for_worker: bool,
    _preferred_workers: &[WorkerId],
    _job_mode: bool,
    _required_tools: &[String],
    _remote_environment: Option<&std::collections::BTreeMap<String, String>>,
    _source_topology: Option<&rch_common::SourceTopology>,
    _isolated_source: bool,
) -> anyhow::Result<SelectionResponse> {
    Err(PlatformError::UnixSocketUnsupported)?
}

/// Query the versioned read-only admission-preview route.
pub(crate) async fn query_admission_preview(
    _socket_path: &str,
    _request: &rch_common::admission_preview::PreviewRequest,
) -> anyhow::Result<rch_common::admission_preview::PreviewResponse> {
    Err(PlatformError::UnixSocketUnsupported)?
}

/// Ask which worker a build would get without reserving anything.
///
/// On non-Unix platforms this returns an error, like [`query_daemon`].
pub(crate) async fn query_daemon_dry_run(
    _socket_path: &str,
    _project: &str,
    _cores: u32,
    _disk_headroom_gib: u32,
    _command: &str,
    _toolchain: Option<&ToolchainInfo>,
    _required_runtime: RequiredRuntime,
    _preferred_workers: &[WorkerId],
    _remote_environment: Option<&std::collections::BTreeMap<String, String>>,
    _source_topology: Option<&rch_common::SourceTopology>,
    _isolated_source: bool,
) -> anyhow::Result<SelectionResponse> {
    Err(PlatformError::UnixSocketUnsupported)?
}

/// Release reserved slots on a worker.
///
/// On non-Unix platforms this is a no-op.
pub(crate) async fn release_worker(
    _socket_path: &str,
    _worker_id: &WorkerId,
    _slots: u32,
    _build_id: Option<u64>,
    _exit_code: Option<i32>,
    _duration_ms: Option<u64>,
    _bytes_transferred: Option<u64>,
    _timing: Option<&CommandTimingBreakdown>,
    _local_wrapper_id: Option<&str>,
) -> anyhow::Result<()> {
    Ok(())
}

/// Map a classification kind to required runtime.
pub(crate) fn required_runtime_for_kind(kind: Option<CompilationKind>) -> RequiredRuntime {
    match kind {
        Some(k) => match k {
            CompilationKind::CargoBuild
            | CompilationKind::CargoTest
            | CompilationKind::CargoCheck
            | CompilationKind::CargoClippy
            | CompilationKind::CargoDoc
            | CompilationKind::CargoNextest
            | CompilationKind::CargoBench
            | CompilationKind::Rustc => RequiredRuntime::Rust,

            // Mirror the Unix hook (hook.rs): a zig cross-build needs its own
            // runtime gate so selection requires `has_zig()` (cargo-zigbuild +
            // zig). `RequiredRuntime::Rust` alone would admit a worker that
            // fails with `error: no such command: 'zigbuild'`.
            CompilationKind::CargoZigbuild => RequiredRuntime::Zig,

            CompilationKind::BunTest | CompilationKind::BunTypecheck => RequiredRuntime::Bun,

            // Mirror the Unix hook (hook.rs): a nix build must carry the Nix
            // runtime so worker selection gates it to a nix-capable worker via
            // `has_nix()`. Without this, a nix build offloaded from a Windows
            // client fell through to `None` and could be dispatched to a
            // non-nix worker (where it would fail) instead of being gated.
            CompilationKind::NixBuild => RequiredRuntime::Nix,

            // Go builds/tests/vets must carry the Go runtime so worker selection
            // gates them to a go-capable worker via `has_go()`. Falling through to
            // the `_ => None` catch-all would disable capability gating entirely and
            // dispatch `go build` to a worker with no Go toolchain.
            CompilationKind::GoBuild | CompilationKind::GoTest | CompilationKind::GoVet => {
                RequiredRuntime::Go
            }

            // TypeScript and Node's built-in test runner share the Node gate.
            CompilationKind::Tsc | CompilationKind::NodeTest => RequiredRuntime::Node,

            _ => RequiredRuntime::None,
        },
        None => RequiredRuntime::None,
    }
}
