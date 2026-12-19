//! CLI adaptation for the common invocation contract and generic tool dispatch.

use anyhow::{Context, Result};
use rch_common::invocation::{CommandSpec, InvocationOptions, WorkspaceMode, parse_env_assignment};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

pub fn parse_timeout(text: &str) -> Result<u64, String> {
    let duration = if text.bytes().all(|byte| byte.is_ascii_digit()) {
        std::time::Duration::from_secs(text.parse().map_err(|_| "invalid timeout")?)
    } else {
        humantime::parse_duration(text).map_err(|error| error.to_string())?
    };
    let seconds = duration
        .as_secs()
        .checked_add(u64::from(duration.subsec_nanos() > 0))
        .ok_or("timeout overflow")?;
    if seconds == 0 {
        return Err("timeout must be positive".into());
    }
    Ok(seconds)
}

#[allow(clippy::too_many_arguments)]
pub fn options(
    verification: bool,
    cwd: Option<PathBuf>,
    assignments: Vec<String>,
    forward: Vec<String>,
    shell: Option<String>,
    timeout_seconds: Option<u64>,
    interactive: bool,
    json_result: Option<PathBuf>,
    workspace: Option<String>,
    command: &[String],
) -> Result<Option<InvocationOptions>> {
    let explicit = verification
        || cwd.is_some()
        || !assignments.is_empty()
        || !forward.is_empty()
        || shell.is_some()
        || timeout_seconds.is_some()
        || interactive
        || json_result.is_some()
        || workspace.is_some();
    if !explicit {
        return Ok(None);
    }
    let ambient = std::env::current_dir()?;
    let cwd = cwd.unwrap_or_else(|| ambient.clone());
    let cwd = if cwd.is_absolute() {
        cwd
    } else {
        ambient.join(cwd)
    };
    let cwd = cwd
        .canonicalize()
        .context("invocation cwd is unavailable")?;
    anyhow::ensure!(cwd.is_dir(), "invocation cwd must be a directory");
    let mut env = BTreeMap::new();
    for name in forward {
        parse_env_assignment(&format!("{name}=")).map_err(anyhow::Error::msg)?;
        if let Some(value) = std::env::var_os(&name) {
            env.insert(
                name,
                value
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("non-UTF-8 forwarded environment"))?,
            );
        }
    }
    for assignment in assignments {
        let (key, value) = parse_env_assignment(&assignment).map_err(anyhow::Error::msg)?;
        env.insert(key, value);
    }
    let command = match shell {
        Some(source) => {
            anyhow::ensure!(command.is_empty(), "--shell conflicts with argv");
            CommandSpec::Shell(source)
        }
        None => CommandSpec::Argv(command.to_vec()),
    };
    let (cwd, command) = normalize_go_cwd(cwd, command)?;
    let workspace = match workspace.as_deref() {
        Some("mirror") => WorkspaceMode::Mirror,
        Some("shared") => WorkspaceMode::Shared,
        None => WorkspaceMode::Shared,
        _ => anyhow::bail!("unsupported workspace mode"),
    };
    let request = InvocationOptions {
        command,
        cwd,
        env,
        timeout_seconds,
        interactive,
        workspace,
        verification,
        selected_runtime: None,
        json_result: json_result.map(|path| {
            if path.is_absolute() {
                path
            } else {
                ambient.join(path)
            }
        }),
    };
    request.validate().map_err(anyhow::Error::msg)?;
    Ok(Some(request))
}

/// Go applies its leading `-C` before interpreting any remaining arguments.
/// Resolve that directory on the controller, then let shared-workspace mapping
/// translate it to the selected worker. In particular an absolute controller
/// path must never be sent unchanged as a worker-side `-C` argument.
pub(crate) fn normalize_go_cwd(
    cwd: PathBuf,
    command: CommandSpec,
) -> Result<(PathBuf, CommandSpec)> {
    let CommandSpec::Argv(mut argv) = command else {
        return Ok((cwd, command));
    };
    if argv
        .first()
        .and_then(|program| std::path::Path::new(program).file_name())
        != Some(std::ffi::OsStr::new("go"))
    {
        return Ok((cwd, CommandSpec::Argv(argv)));
    }
    let arguments = argv.iter().skip(1).map(String::as_str).collect::<Vec<_>>();
    let Some(index) = rch_common::patterns::go_subcommand_index(&arguments) else {
        return Ok((cwd, CommandSpec::Argv(argv)));
    };
    if index == 0 || !matches!(arguments[index], "test" | "vet" | "build") {
        return Ok((cwd, CommandSpec::Argv(argv)));
    }
    let directory = if index == 2 {
        arguments[1]
    } else {
        arguments[0].strip_prefix("-C=").expect("validated Go -C")
    };
    let selected = cwd
        .join(directory)
        .canonicalize()
        .context("go -C directory is unavailable; workload not started")?;
    anyhow::ensure!(
        selected.is_dir(),
        "go -C must select a directory; workload not started"
    );
    argv.drain(1..=index);
    Ok((selected, CommandSpec::Argv(argv)))
}

/// Shared transport is not an explicit arbitrary-job authorization. Keep the
/// selected executable's policy identity before the transport becomes `Job`.
pub(crate) fn ensure_invocation_allowlisted(
    invocation: &InvocationOptions,
    execution: &rch_common::ExecutionConfig,
) -> Result<crate::hook::semantic::Workload> {
    let proof = crate::hook::semantic::prove_workload(&invocation.command)?
        .context("unproven workload; use explicit job admission for arbitrary commands")?;
    let base = &proof.policy_base;
    anyhow::ensure!(
        execution.is_allowed(base),
        "command '{base}' not in execution.allowlist; workload not started"
    );
    Ok(proof)
}

/// Explicit ordinary invocations retain their configured local guard. This
/// check never permits remote admission or promotes a wrapper to a workload.
pub(crate) fn ensure_explicit_local_tool_allowlisted(
    invocation: &InvocationOptions,
    execution: &rch_common::ExecutionConfig,
) -> Result<()> {
    let base = match &invocation.command {
        CommandSpec::Argv(argv) => argv
            .first()
            .and_then(|program| std::path::Path::new(program).file_name())
            .and_then(|name| name.to_str())
            .context("missing explicit invocation tool")?,
        CommandSpec::Shell(_) => "sh",
    };
    anyhow::ensure!(
        base != "rtk" && execution.is_allowed(base),
        "command '{base}' has no workload proof or explicit local execution.allowlist permission"
    );
    Ok(())
}

fn prepend_shim_dir_deduped(shim_dir: PathBuf) -> Result<OsString> {
    let canon_shim = shim_dir.canonicalize().ok();
    let mut paths = vec![shim_dir.clone()];
    for entry in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        if entry == shim_dir {
            continue;
        }
        if let (Some(cs), Ok(ce)) = (&canon_shim, entry.canonicalize())
            && cs == &ce
        {
            continue;
        }
        paths.push(entry);
    }
    Ok(std::env::join_paths(paths)?)
}

pub(crate) fn selected_runtime(
    invocation: &mut InvocationOptions,
    proof: &crate::hook::semantic::Workload,
) -> Result<rch_common::invocation::RuntimeSelection> {
    use rch_common::invocation::{RuntimeRequest, RuntimeSelection};
    anyhow::ensure!(
        !invocation.env.contains_key("PATH"),
        "test runtime cannot forward an explicit controller PATH"
    );
    let executable = if proof.executable.contains('/') {
        invocation.cwd.join(&proof.executable)
    } else {
        PathBuf::from(&proof.executable)
    };
    anyhow::ensure!(
        !executable
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir)),
        "selected runtime contains parent traversal"
    );
    let mut venv = None;
    if let Some(active) = invocation
        .env
        .get("VIRTUAL_ENV")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("VIRTUAL_ENV").map(PathBuf::from))
    {
        if !active.as_os_str().is_empty() {
            anyhow::ensure!(
                active.is_absolute(),
                "selected environment must be absolute"
            );
            venv = Some(active.clone());
        }
        invocation.env.insert(
            "VIRTUAL_ENV".into(),
            active
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("activated venv path must be UTF-8"))?,
        );
    }
    Ok(RuntimeSelection::Requested(RuntimeRequest {
        executable,
        venv,
        root: invocation.cwd.clone(),
    }))
}

pub fn run_ci(command: Vec<OsString>) -> Result<()> {
    let (program, args) = command.split_first().context("CI command is empty")?;
    let home = dirs::home_dir().context("cannot resolve shim home")?;
    let joined_path = prepend_shim_dir_deduped(home.join(".rch/shims"))?;
    let mut child = std::process::Command::new(program);
    child.args(args).env("PATH", joined_path);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(child.exec()).context("cannot launch CI command")
    }
    #[cfg(not(unix))]
    {
        let status = child.status()?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

fn resolved_shim_tool(tool: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        crate::commands::shim::GENERIC_TOOLS.contains(&tool),
        "unsupported shim tool"
    );
    let invoked = std::env::var_os("RCH_SHIM_INVOKED_AS")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok());
    let real = crate::commands::shim::resolve_real_generic_tool(tool, invoked.as_deref())?;
    anyhow::ensure!(
        real.is_absolute() && real.is_file(),
        "shim real executable is unavailable"
    );
    Ok(real)
}

/// Classify before applying placement policy: an excluded workload still needs
/// controller admission. The hook's policy-filtered rewrite is not this decision.
async fn shim_is_workload(tool: &str, args: &[OsString]) -> Result<bool> {
    anyhow::ensure!(
        args.iter().all(|arg| !arg.as_encoded_bytes().contains(&0)),
        "RCH shim classification requires argv without NUL; workload not started"
    );
    let informational = args
        .first()
        .is_some_and(|arg| matches!(arg.to_str(), Some("--version" | "-V" | "--help" | "-h")));
    let utf8_args = args
        .iter()
        .map(|arg| arg.to_str())
        .collect::<Option<Vec<_>>>();
    if let Some(arguments) = &utf8_args {
        let source = shell_words::join(std::iter::once(tool).chain(arguments.iter().copied()));
        anyhow::ensure!(
            source.len() <= 65_536 && !source.contains('\0'),
            "RCH shim classification requires at most 65536 quoted UTF-8 bytes without NUL; workload not started"
        );
        if informational {
            return Ok(false);
        }
        let command = CommandSpec::Argv(
            std::iter::once(tool.to_owned())
                .chain(arguments.iter().map(|arg| (*arg).to_owned()))
                .collect(),
        );
        let proof = crate::hook::semantic::prove_workload(&command)?;
        #[cfg(unix)]
        {
            let plan = crate::hook::semantic_plan(&source).await?;
            // The semantic planner selects verification stages; native builds
            // such as bare make also remain owned by the controller.
            Ok(proof.is_some()
                || plan.is_some()
                || rch_common::classify_command(&source).is_compilation)
        }
        #[cfg(not(unix))]
        {
            let _ = (source, proof);
            Ok(false)
        }
    } else if informational {
        // Only a leading informational option permits opaque trailing argv.
        // The caller retains the original bytes; later help words cannot hide
        // a workload that cannot be represented by the planner.
        Ok(false)
    } else {
        anyhow::bail!(
            "RCH shim cannot encode non-UTF-8 argv for classification; original argument bytes were not changed"
        )
    }
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ShimAction {
    OrdinaryLocal,
    Controller,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct ShimDecision {
    schema_version: u8,
    action: ShimAction,
    cwd: PathBuf,
    effective_policy: ShimEffectivePolicy,
}

/// Diagnostic routing snapshot, never a placement or admission grant.
#[derive(Debug, serde::Serialize)]
struct ShimEffectivePolicy {
    enabled: bool,
    force_local: bool,
    force_remote: bool,
    execution_allowlist: Vec<String>,
    allow_local_fallback: bool,
    workload_base: Option<String>,
    workload_permitted: bool,
}

/// Query the actual invocation without executing it, contacting a daemon, or
/// converting a classification/configuration failure into local permission.
pub(crate) async fn decide_tool(tool: &str, args: &[OsString]) -> Result<ShimDecision> {
    anyhow::ensure!(cfg!(unix), "shim decide requires Unix");
    anyhow::ensure!(
        crate::commands::shim::GENERIC_TOOLS.contains(&tool),
        "unsupported shim tool"
    );
    let workload = shim_is_workload(tool, args)
        .await
        .context("RCH shim decision unavailable; workload not started")?;
    let mut cwd = std::env::current_dir()?;
    if workload {
        let argv = std::iter::once(tool.to_owned())
            .chain(args.iter().map(|arg| arg.to_string_lossy().into_owned()))
            .collect();
        cwd = normalize_go_cwd(cwd, CommandSpec::Argv(argv))?.0;
    }
    let config = crate::config::load_config_for_cwd(&cwd)
        .context("RCH shim cannot resolve effective routing policy; workload not started")?;
    let proof = if workload {
        let command = CommandSpec::Argv(
            std::iter::once(tool.to_owned())
                .chain(args.iter().map(|arg| arg.to_string_lossy().into_owned()))
                .collect(),
        );
        Some(
            crate::hook::semantic::prove_workload(&command)?
                .context("unproven workload; controller admission unavailable")?,
        )
    } else {
        None
    };
    let workload_permitted = proof
        .as_ref()
        .is_some_and(|proof| config.execution.is_allowed(&proof.policy_base));
    Ok(ShimDecision {
        schema_version: 1,
        action: if workload {
            ShimAction::Controller
        } else {
            ShimAction::OrdinaryLocal
        },
        cwd,
        effective_policy: ShimEffectivePolicy {
            enabled: config.general.enabled,
            force_local: config.general.force_local,
            force_remote: config.general.force_remote,
            execution_allowlist: config.execution.allowlist,
            allow_local_fallback: config.compilation.allow_local_fallback,
            workload_base: proof.map(|proof| proof.policy_base),
            workload_permitted,
        },
    })
}

pub async fn dispatch_tool(tool: String, args: Vec<OsString>) -> Result<()> {
    anyhow::ensure!(
        crate::commands::shim::GENERIC_TOOLS.contains(&tool.as_str()),
        "unsupported shim tool"
    );
    if std::env::var_os("RCH_SHIM_BYPASS").as_deref() == Some(std::ffi::OsStr::new("1")) {
        let real = resolved_shim_tool(&tool)?;
        let mut process = std::process::Command::new(real);
        process.args(args).env_remove("RCH_SHIM_REAL_TOOL");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            return Err(process.exec()).context("cannot launch bypassed tool command");
        }
        #[cfg(not(unix))]
        {
            std::process::exit(process.status()?.code().unwrap_or(1));
        }
    }
    let remote = match shim_is_workload(&tool, &args).await {
        Ok(workload) => workload,
        Err(error) => {
            // Retain the existing explicit native-build fallback contract.
            // Wrapper/runtime proof failures never acquire that permission.
            let config = crate::config::load_config_for_cwd(&std::env::current_dir()?)
                .context("RCH shim cannot resolve fallback policy; refusing local execution")?;
            let test = crate::hook::semantic::prove_workload(&CommandSpec::Argv(
                std::iter::once(tool.clone())
                    .chain(args.iter().map(|arg| arg.to_string_lossy().into_owned()))
                    .collect(),
            ))
            .ok()
            .flatten()
            .is_some_and(|proof| proof.is_test);
            if test
                || !rch_common::types::BUILTIN_EXECUTION_BASES.contains(&tool.as_str())
                || crate::hook::planner_failure_requires_refusal(&config)
            {
                return Err(error)
                    .context("RCH shim cannot prove required routing; refusing local execution");
            }
            eprintln!(
                "[RCH] semantic planning unavailable; preserving local argv under non-strict fallback policy: {error:#}"
            );
            false
        }
    };
    if remote {
        let cwd = std::env::current_dir()?;
        let argv = std::iter::once(tool.clone())
            .chain(args.iter().map(|arg| arg.to_string_lossy().into_owned()))
            .collect();
        let (cwd, command) = normalize_go_cwd(cwd, CommandSpec::Argv(argv))?;
        let config = crate::config::load_config_for_cwd(&cwd)?;
        let proof = crate::hook::semantic::prove_workload(&command)?
            .context("unproven workload; controller admission unavailable")?;
        let base = &proof.policy_base;
        anyhow::ensure!(
            config.execution.is_allowed(base),
            "command '{base}' not in execution.allowlist; workload not started"
        );
        let mut process = std::process::Command::new(std::env::current_exe()?);
        process.args(["exec", "--verification"]);
        if std::env::var("RCH_REQUIRE_REMOTE")
            .is_ok_and(|value| rch_common::placement::env_truthy(&value))
        {
            process.arg("--require-remote");
        }
        // Worker resolves its own native tool, not the controller's absolute path.
        // TransferPipeline forwards only keys configured in `environment.allowlist`
        // plus `environment.remote` defaults; unrelated ambient agent variables
        // stay local and never block execution.
        process
            .args(["--", &tool])
            .args(&args)
            .env_remove("RCH_SHIM_REAL_TOOL");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            return Err(process.exec()).context("cannot launch verification dispatch");
        }
        #[cfg(not(unix))]
        {
            std::process::exit(process.status()?.code().unwrap_or(1));
        }
    }
    // Informational/interpreter launch is not itself remote verification. Do
    // not export a global bypass: its nested test commands still need shims.
    let mut process = std::process::Command::new(resolved_shim_tool(&tool)?);
    process.args(args).env_remove("RCH_SHIM_REAL_TOOL");
    if let Some(home) = dirs::home_dir() {
        let shim_dir = home.join(".rch/shims");
        if shim_dir.is_dir()
            && let Ok(joined) = prepend_shim_dir_deduped(shim_dir)
        {
            process.env("PATH", joined);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(process.exec()).context("cannot launch ordinary tool command")
    }
    #[cfg(not(unix))]
    {
        std::process::exit(process.status()?.code().unwrap_or(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn go_chdir_selects_real_directory_before_mapping_and_preserves_remaining_argv() {
        let root = tempfile::tempdir().unwrap();
        let child = root.path().join("child dir");
        std::fs::create_dir(&child).unwrap();
        let canonical = child.canonicalize().unwrap();
        for prefix in [
            vec!["-C".to_owned(), "child dir".to_owned()],
            vec!["-C=child dir".to_owned()],
            vec!["-C".to_owned(), canonical.display().to_string()],
        ] {
            let argv = std::iter::once("go".to_owned())
                .chain(prefix)
                .chain(["test", "-run", "literal ; $HOME", "./..."].map(str::to_owned))
                .collect();
            let (cwd, command) =
                normalize_go_cwd(root.path().to_path_buf(), CommandSpec::Argv(argv)).unwrap();
            assert_eq!(cwd, canonical);
            assert_eq!(
                command,
                CommandSpec::Argv(
                    ["go", "test", "-run", "literal ; $HOME", "./..."]
                        .map(str::to_owned)
                        .to_vec()
                )
            );
        }
        let version = CommandSpec::Argv(
            ["go", "-C", "child dir", "version"]
                .map(str::to_owned)
                .to_vec(),
        );
        assert_eq!(
            normalize_go_cwd(root.path().to_path_buf(), version.clone()).unwrap(),
            (root.path().to_path_buf(), version)
        );
        let missing = CommandSpec::Argv(["go", "-C", "absent", "test"].map(str::to_owned).to_vec());
        assert!(normalize_go_cwd(root.path().to_path_buf(), missing).is_err());
    }

    #[test]
    fn shared_transport_does_not_erase_original_tool_allowlist() {
        let execution = rch_common::ExecutionConfig {
            allowlist: vec!["cargo".into()],
            ..Default::default()
        };
        let mut invocation = InvocationOptions {
            command: CommandSpec::Argv(vec!["cargo".into(), "test".into()]),
            cwd: PathBuf::from("/project"),
            env: BTreeMap::new(),
            timeout_seconds: None,
            interactive: false,
            workspace: WorkspaceMode::Shared,
            verification: true,
            json_result: None,
            selected_runtime: None,
        };
        assert!(ensure_invocation_allowlisted(&invocation, &execution).is_ok());
        for argv in [
            vec!["go", "test", "./..."],
            vec!["make"],
            vec!["/tools/go", "test"],
        ] {
            invocation.command = CommandSpec::Argv(argv.into_iter().map(str::to_owned).collect());
            let error = ensure_invocation_allowlisted(&invocation, &execution).unwrap_err();
            assert!(error.to_string().contains("not in execution.allowlist"));
        }
        invocation.command = CommandSpec::Shell("go test ./...".into());
        assert!(ensure_invocation_allowlisted(&invocation, &execution).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shim_go_chdir_workloads_stay_controller_owned_and_version_stays_local() {
        for args in [
            vec!["-C", "child dir", "test", "./..."],
            vec!["-C=child dir", "vet", "./..."],
        ] {
            let args = args.into_iter().map(OsString::from).collect::<Vec<_>>();
            assert!(shim_is_workload("go", &args).await.unwrap());
        }
        for args in [
            vec!["version"],
            vec!["-C", "child dir", "version"],
            vec!["-C=child dir", "env"],
        ] {
            let args = args.into_iter().map(OsString::from).collect::<Vec<_>>();
            assert!(!shim_is_workload("go", &args).await.unwrap());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shim_classification_enforces_the_quoted_byte_boundary() {
        let mut args = vec![OsString::from("app.js"), OsString::from("x".repeat(65_524))];
        assert!(!shim_is_workload("node", &args).await.unwrap());
        args[1].push("x");
        assert!(shim_is_workload("node", &args).await.is_err());
    }

    #[tokio::test]
    async fn shim_classification_rejects_nul_before_planner_miss() {
        for args in [
            vec!["--test", "bad\0argument"],
            vec!["--help", "bad\0argument"],
        ] {
            let args = args.into_iter().map(OsString::from).collect::<Vec<_>>();
            assert!(
                shim_is_workload("node", &args)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("without NUL")
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let args = vec![
                OsString::from("--help"),
                OsString::from_vec(b"opaque-\xff\0".to_vec()),
            ];
            assert!(shim_is_workload("node", &args).await.is_err());
        }
    }

    #[test]
    fn timeout_units_round_up_not_down() {
        assert_eq!(parse_timeout("1ms").unwrap(), 1);
        assert_eq!(parse_timeout("2m").unwrap(), 120);
        assert_eq!(parse_timeout("7").unwrap(), 7);
        for value in ["0", "0s", "-1", "forever"] {
            assert!(parse_timeout(value).is_err());
        }
    }
    #[test]
    fn explicit_single_argv_stays_single_argv() {
        let args = vec!["program with spaces".to_string()];
        let request = options(
            true,
            None,
            vec!["A=a=b".into()],
            vec![],
            None,
            None,
            false,
            None,
            None,
            &args,
        )
        .unwrap()
        .unwrap();
        assert_eq!(request.command, CommandSpec::Argv(args));
        assert_eq!(request.workspace, WorkspaceMode::Shared);
        assert_eq!(request.env["A"], "a=b");
    }
}
