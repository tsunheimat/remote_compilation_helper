use std::process::{Command, Stdio};

use super::common::init_test_logging;

#[test]
fn test_hook_allows_non_compilation() {
    init_test_logging();
    crate::test_log!("TEST START: test_hook_allows_non_compilation");

    let mut child = Command::new(env!("CARGO_BIN_EXE_rch"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to start rch hook");

    let input = "{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"ls\"}}\n";
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().expect("Failed to open stdin");
        stdin
            .write_all(input.as_bytes())
            .expect("Failed to write hook input");
    }

    let output = child
        .wait_with_output()
        .expect("Failed to read hook output");
    assert!(output.status.success(), "Hook exited with failure");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "Expected empty output, got: {stdout}"
    );

    crate::test_log!("TEST PASS: test_hook_allows_non_compilation");
}

const JOB_RULES: &str = r#"
[jobs]
intercept_enabled = true
required_tools = ["rustc"]

[[jobs.rules]]
name = "mutation-gate"
argv_prefix = ["gate-fixture", "gate"]
required_flags = ["--mutation"]
result_dirs = ["reports/default"]
require_tools = ["gate-fixture"]
output_flag = "--output"
"#;

/// Exercise both the retired no-argument PreToolUse hook entrypoint (which must
/// drain stdin and exit 0 with empty stdout, never rewriting or running the
/// workload) and `rch --json diagnose` (which evaluates configured job rules,
/// output directory extraction, project policy overrides, and precedence).
fn configured_hook_and_diagnose(
    user_config: &str,
    project_config: Option<&str>,
    command: &str,
) -> (std::process::Output, serde_json::Value) {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let canonical = dir.path().canonicalize().unwrap();
    let home = canonical.join("home");
    let config_dir = home.join("config/rch");
    let cache_dir = home.join("cache");
    let project = canonical.join("project");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(cache_dir.join("rch")).unwrap();
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::create_dir_all(project.join("member")).unwrap();
    let full_user_config = format!(
        "[path_topology]\ncanonical_root = \"{}\"\nalias_root = \"{}__alias\"\n\n{user_config}",
        canonical.display(),
        canonical.display()
    );
    std::fs::write(config_dir.join("config.toml"), full_user_config).unwrap();
    if let Some(contents) = project_config {
        std::fs::create_dir_all(project.join(".rch")).unwrap();
        std::fs::write(project.join(".rch/config.toml"), contents).unwrap();
    }
    let input = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": {
            "command": command,
            "description": "Run the mutation gate",
            "timeout": 240000,
            "run_in_background": true
        }
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_rch"))
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("RCH_CONFIG_DIR", &config_dir)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("RCH_DISABLE_CONFIG_CACHE", "1")
        .env("RCH_DISABLE_DAEMON_AUTOSTART", "1")
        .current_dir(project.join("member"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn native hook");
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.to_string().as_bytes()).unwrap();
    drop(stdin);
    let hook_output = child.wait_with_output().unwrap();
    assert!(
        hook_output.status.success(),
        "hook failed: {}",
        String::from_utf8_lossy(&hook_output.stderr)
    );

    let diag_output = Command::new(env!("CARGO_BIN_EXE_rch"))
        .args(["--json", "diagnose", command])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("RCH_CONFIG_DIR", &config_dir)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("RCH_DISABLE_CONFIG_CACHE", "1")
        .env("RCH_DISABLE_DAEMON_AUTOSTART", "1")
        .current_dir(project.join("member"))
        .output()
        .expect("spawn rch diagnose");

    let diag_json = if diag_output.status.success() {
        serde_json::from_slice::<serde_json::Value>(&diag_output.stdout)
            .expect("parse diagnose json")["data"]
            .clone()
    } else {
        serde_json::json!({
            "decision": { "would_intercept": false },
            "job_rule": serde_json::Value::Null,
            "error": String::from_utf8_lossy(&diag_output.stderr).to_string()
        })
    };

    (hook_output, diag_json)
}

#[test]
fn configured_job_hook_rewrites_literal_argv_and_preserves_permission_and_tool_fields() {
    let command = "gate-fixture gate --mutation --output 'reports/run with spaces' -- '' 'a;$HOME'";
    let (hook_output, diag) = configured_hook_and_diagnose(JOB_RULES, None, command);
    assert!(
        hook_output.stdout.is_empty(),
        "retired PreToolUse hook must pass through with empty stdout: {}",
        String::from_utf8_lossy(&hook_output.stdout)
    );
    assert_eq!(diag["decision"]["would_intercept"], true, "{diag}");
    let rule = &diag["job_rule"];
    assert_eq!(rule["name"], "mutation-gate", "{diag}");
    assert_eq!(
        rule["result_dirs"],
        serde_json::json!(["reports/run with spaces"]),
        "{diag}"
    );
    let required_tools: Vec<&str> = rule["required_tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(required_tools.contains(&"gate-fixture"), "{diag}");
    assert!(required_tools.contains(&"rustc"), "{diag}");
}

#[test]
fn configured_job_hook_respects_default_off_and_project_local_policy() {
    let command = "gate-fixture gate --mutation";
    for (user, project) in [
        ("", None),
        (JOB_RULES, Some("[jobs]\nintercept_enabled = false\n")),
        (JOB_RULES, Some("[jobs]\nrules = []\n")),
        (JOB_RULES, Some("[general]\nenabled = false\n")),
        (JOB_RULES, Some("[general]\nforce_local = true\n")),
    ] {
        let (hook_output, diag) = configured_hook_and_diagnose(user, project, command);
        assert!(
            hook_output.stdout.is_empty(),
            "expected empty retired hook stdout: {}",
            String::from_utf8_lossy(&hook_output.stdout)
        );
        assert_eq!(
            diag["decision"]["would_intercept"], false,
            "expected local policy for ({user:?}, {project:?}): {diag}"
        );
    }

    // A repository can opt in even when its global config has no job section;
    // the same rule must be found from a nested member working directory.
    let (hook_output, diag) = configured_hook_and_diagnose("", Some(JOB_RULES), command);
    assert!(hook_output.stdout.is_empty());
    assert_eq!(diag["decision"]["would_intercept"], true, "{diag}");
    assert_eq!(diag["job_rule"]["name"], "mutation-gate", "{diag}");
}

#[test]
fn configured_job_hook_declines_ambiguous_commands_and_output_escape() {
    let config: rch_common::RchConfig = toml::from_str(JOB_RULES).unwrap();
    for command in [
        "gate-fixture gate",
        "gate-fixture gate -- --mutation",
        "gate-fixture gate --mutation | tee report",
        "gate-fixture gate --mutation > report",
        "gate-fixture gate --mutation && echo done",
        "gate-fixture gate --mutation --output ../outside",
        "gate-fixture gate --mutation --output /tmp/outside",
        "gate-fixture gate --mutation --output",
        "gate-fixture gate --mutation --output one --output two",
        "gate-fixture gate --mutation --output \"$REPORT_DIR\"",
        "env MODE=test gate-fixture gate --mutation",
        "rch exec --job -- gate-fixture gate --mutation",
    ] {
        let (hook_output, _) = configured_hook_and_diagnose(JOB_RULES, None, command);
        assert!(
            hook_output.stdout.is_empty(),
            "{command}: {}",
            String::from_utf8_lossy(&hook_output.stdout)
        );
        let matched = rch_common::job_rules::match_command(&config.jobs, command);
        assert!(
            !matches!(matched, Ok(Some(_))),
            "ambiguous or escaping command must not match a configured job rule: {command}: {matched:?}"
        );
    }
}

#[test]
fn configured_job_hook_keeps_compilation_classification_precedence() {
    let config = r#"
[jobs]
intercept_enabled = true

[[jobs.rules]]
name = "broad-cargo"
argv_prefix = ["cargo"]
result_dirs = ["reports"]
"#;
    let (hook_output, diag) = configured_hook_and_diagnose(config, None, "cargo build --release");
    assert!(hook_output.stdout.is_empty());
    assert_eq!(diag["decision"]["would_intercept"], true, "{diag}");
    assert!(
        diag["job_rule"].is_null(),
        "compilation classifier must take precedence over job rules: {diag}"
    );
    assert_eq!(diag["classification"]["is_compilation"], true, "{diag}");
}
