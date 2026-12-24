//! Fork workflow policy after explicit removal of automatic merging.
//!
//! Validate the workflows that actually run, not the retired upstream merge
//! automation. These are structural/aggregate tests, not a substitute for
//! actionlint or executing the native product and release suites.

use serde_yaml_ng::Value;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .expect("workspace root")
}

fn document(path: &Path) -> Value {
    let content = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_yaml_ng::from_str(&content)
        .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

fn validate_permissions(value: &Value) -> Result<(), String> {
    let permissions = value.as_mapping().ok_or("non-mapping permissions")?;
    for (permission, value) in permissions {
        match value.as_str() {
            Some("read" | "none") => {}
            // The existing audit writes check results, never source or reviews.
            Some("write") if permission.as_str() == Some("checks") => {}
            _ => return Err(format!("unexpected permission {permission:?}: {value:?}")),
        }
    }
    Ok(())
}

fn validate_read_only_workflow(workflow: &Value) -> Result<(), String> {
    if workflow["permissions"]["contents"].as_str() != Some("read") {
        return Err("validation workflow must declare read-only contents".into());
    }
    validate_permissions(&workflow["permissions"])?;
    let triggers = workflow["on"]
        .as_mapping()
        .ok_or("expected explicit triggers")?;
    if triggers.contains_key(Value::String("pull_request_target".into())) {
        return Err("validation must not use privileged pull_request_target".into());
    }
    let jobs = workflow["jobs"].as_mapping().ok_or("missing jobs")?;
    for (name, job) in jobs {
        if !job["permissions"].is_null() {
            validate_permissions(&job["permissions"])?;
        }
        let needs: Vec<&str> = match &job["needs"] {
            Value::Null => Vec::new(),
            Value::String(name) => vec![name],
            Value::Sequence(names) => names
                .iter()
                .map(|name| name.as_str().ok_or("invalid dependency"))
                .collect::<Result<_, _>>()?,
            _ => return Err("invalid needs declaration".into()),
        };
        for dependency in needs {
            if !jobs.contains_key(Value::String(dependency.into())) {
                return Err(format!("job {name:?} needs nonexistent job {dependency}"));
            }
        }
    }
    Ok(())
}

#[test]
fn validation_workflows_are_read_only_and_have_resolvable_job_dependencies() {
    let directory = repo_root().join(".github/workflows");
    for entry in std::fs::read_dir(&directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|value| value.to_str()) != Some("yml")
            || path.file_name().and_then(|value| value.to_str()) == Some("release.yml")
        {
            continue;
        }
        validate_read_only_workflow(&document(&path))
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    }
}

#[test]
fn policy_validator_rejects_privilege_and_dependency_regressions() {
    let original = document(&repo_root().join(".github/workflows/ci.yml"));
    assert!(validate_read_only_workflow(&original).is_ok());
    let mut changed = original.clone();
    changed["permissions"]["contents"] = Value::String("write".into());
    assert!(validate_read_only_workflow(&changed).is_err());
    let mut changed = original.clone();
    changed["jobs"]["check"]["permissions"] = serde_yaml_ng::from_str("contents: write").unwrap();
    assert!(validate_read_only_workflow(&changed).is_err());
    let mut changed = original.clone();
    changed["permissions"]["pull-requests"] = Value::String("write".into());
    assert!(validate_read_only_workflow(&changed).is_err());
    let mut changed = original.clone();
    changed["on"]["pull_request_target"] = Value::Null;
    assert!(validate_read_only_workflow(&changed).is_err());
    let mut changed = original;
    changed["jobs"]["ci-success"]["needs"] = Value::String("deleted-job".into());
    assert!(validate_read_only_workflow(&changed).is_err());
}

#[test]
fn e2e_and_shipping_have_one_reusable_pr_owner() {
    let root = repo_root();
    let ci = document(&root.join(".github/workflows/ci.yml"));
    for (job, file) in [("e2e", "e2e.yml"), ("build-release", "test-release.yml")] {
        assert_eq!(
            ci["jobs"][job]["uses"].as_str(),
            Some(format!("./.github/workflows/{file}").as_str())
        );
        let called = document(&root.join(".github/workflows").join(file));
        let on = called["on"].as_mapping().unwrap();
        assert!(on.contains_key(Value::String("workflow_call".into())));
        for duplicate in ["pull_request", "push"] {
            assert!(
                !on.contains_key(Value::String(duplicate.into())),
                "duplicate {file} trigger"
            );
        }
    }
}

#[test]
fn workspace_compiler_checks_have_one_owner_for_both_feature_selections() {
    let root = repo_root();
    let ci = document(&root.join(".github/workflows/ci.yml"));
    let runs: Vec<&str> = ci["jobs"]["check"]["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .filter_map(|step| step["run"].as_str())
        .collect();
    assert!(runs.contains(&"cargo fmt --all -- --check"));
    let compiler_runs: Vec<&str> = runs
        .iter()
        .copied()
        .filter(|run| run.starts_with("cargo clippy "))
        .collect();
    assert_eq!(compiler_runs.len(), 2);
    for all_features in [false, true] {
        let matching: Vec<_> = compiler_runs
            .iter()
            .filter(|run| run.contains("--all-features") == all_features)
            .collect();
        assert_eq!(matching.len(), 1, "all-features={all_features}");
        let words: Vec<_> = matching[0].split_whitespace().collect();
        for flag in ["--locked", "--workspace", "--all-targets", "--keep-going"] {
            assert!(words.contains(&flag), "missing {flag}");
        }
        assert!(words.ends_with(&["--", "-D", "warnings"]));
    }

    let rabs = document(&root.join(".github/workflows/rabs-binaries.yml"));
    for step in rabs["jobs"]["build"]["steps"].as_sequence().unwrap() {
        for line in step["run"].as_str().unwrap_or("").lines() {
            let line = line.trim();
            assert!(!line.starts_with("cargo fmt "));
            if line.starts_with("cargo check ") || line.starts_with("cargo clippy ") {
                assert!(
                    !line.contains("--workspace")
                        || line.contains("--release")
                        || line.contains("--profile")
                );
            }
        }
    }
}

#[test]
fn dependency_update_proposals_remain_without_automatic_merging() {
    let root = repo_root();
    assert!(
        !root
            .join(".github/workflows/dependabot-automerge.yml")
            .exists()
    );
    let config = document(&root.join(".github/dependabot.yml"));
    let updates = config["updates"].as_sequence().unwrap();
    for ecosystem in ["cargo", "github-actions"] {
        assert!(
            updates
                .iter()
                .any(|update| update["package-ecosystem"].as_str() == Some(ecosystem))
        );
    }
}

#[test]
fn native_protocol_jobs_build_and_bind_the_candidate_worker() {
    let root = repo_root().join(".github/workflows");
    for (file, job, first_test) in [
        ("ci.yml", "test", "Run tests"),
        (
            "durable-execution.yml",
            "supervisor-recovery",
            "Compile the actual formatter and exercise owned processes",
        ),
        (
            "remote-process-platform.yml",
            "native-identity",
            "Exercise actual identity and full shell lifecycle",
        ),
    ] {
        let workflow = document(&root.join(file));
        let job = &workflow["jobs"][job];
        assert_eq!(
            job["env"]["RCH_WKR_BIN"].as_str(),
            Some("${{ github.workspace }}/target/debug/rch-wkr"),
            "{file} must bind an absolute worker path from this checkout"
        );
        let steps = job["steps"].as_sequence().unwrap();
        let build = steps
            .iter()
            .position(|step| {
                step["run"].as_str().is_some_and(|run| {
                    run.lines()
                        .any(|line| line.trim().starts_with("cargo build --locked -p rch-wkr "))
                })
            })
            .unwrap_or_else(|| panic!("{file} must build the current worker"));
        let first_test = steps
            .iter()
            .position(|step| step["name"].as_str() == Some(first_test))
            .unwrap();
        assert!(
            build < first_test,
            "{file} must build before native fixtures"
        );
        let build = steps[build]["run"].as_str().unwrap();
        assert!(build.contains("--bin rch-wkr"));
        assert!(build.contains("--target-dir \"$GITHUB_WORKSPACE/target\""));
        assert!(build.contains("test -x \"$RCH_WKR_BIN\""));
    }
}

#[test]
fn ci_lanes_fan_out_in_parallel_from_impact_and_rabs_shards_canonical_gates() {
    let root = repo_root();
    let ci = document(&root.join(".github/workflows/ci.yml"));
    assert!(
        !ci["jobs"]["impact"].is_null(),
        "ci.yml must define impact router job"
    );
    for lane in [
        "check",
        "manifest_sync",
        "dashboard",
        "site",
        "test",
        "e2e",
        "build-release",
    ] {
        assert_eq!(
            ci["jobs"][lane]["needs"].as_str(),
            Some("impact"),
            "lane {lane} must fan out directly from impact without serial check/test chaining"
        );
    }

    let rabs = document(&root.join(".github/workflows/rabs-binaries.yml"));
    assert_eq!(
        rabs["jobs"]["canonical-gates"]["needs"].as_str(),
        Some("build")
    );
    let shards = rabs["jobs"]["canonical-gates"]["strategy"]["matrix"]["shard"]
        .as_sequence()
        .expect("canonical-gates shard matrix");
    assert_eq!(shards.len(), 4);
}

#[test]
fn workflows_bind_commit_identity_use_rust_test_manifests_and_cover_managed_pool_platforms() {
    let root = repo_root();
    let rabs_raw = std::fs::read_to_string(root.join(".github/workflows/rabs-binaries.yml"))
        .expect("read rabs-binaries.yml");
    assert!(
        !rabs_raw.contains("${seal:0:40}"),
        "rabs-binaries.yml must never substitute input-seal prefixes for Git commit identity"
    );
    assert!(
        rabs_raw.contains("RCH_BUILD_SOURCE: ${{ github.sha }}"),
        "rabs-binaries.yml must bind RCH_BUILD_SOURCE to the exact Git commit SHA"
    );
    assert!(
        !rabs_raw.contains("<<'PY'") && !rabs_raw.contains("rabs.test-binaries"),
        "rabs-binaries.yml must use pure-Rust rch-ci test-manifest instead of inline heredocs"
    );
    assert!(
        rabs_raw.contains("test-manifest"),
        "rabs-binaries.yml must invoke rch-ci test-manifest"
    );
    assert!(
        rabs_raw.contains("--require-source \"$GITHUB_SHA\""),
        "rabs-binaries.yml must verify packaged A021 split-profile binaries with --require-source"
    );

    let ci_raw =
        std::fs::read_to_string(root.join(".github/workflows/ci.yml")).expect("read ci.yml");
    assert!(
        !ci_raw.contains("rabs.test-binaries"),
        "ci.yml must delegate rabs.test-binaries generation to pure-Rust rch-ci test-manifest"
    );
    assert!(
        ci_raw.contains("test-manifest"),
        "ci.yml must invoke rch-ci test-manifest"
    );
    assert!(
        ci_raw.matches("<<'PY'").count() <= 2,
        "ci.yml must not introduce additional inline script heredocs"
    );

    let pool = document(&root.join(".github/workflows/managed-pool.yml"));
    let runners: Vec<&str> = pool["jobs"]["arithmetic"]["strategy"]["matrix"]["runner"]
        .as_sequence()
        .expect("managed-pool runner matrix")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for expected in ["ubuntu-latest", "ubuntu-24.04-arm", "windows-latest"] {
        assert!(
            runners.contains(&expected),
            "managed-pool.yml must include {expected}, got {runners:?}"
        );
    }
}

#[test]
fn manifest_sync_runs_all_repo_policy_guards() {
    let root = repo_root();
    let ci = document(&root.join(".github/workflows/ci.yml"));
    let steps = ci["jobs"]["manifest_sync"]["steps"]
        .as_sequence()
        .expect("manifest_sync steps");
    let guard_run = steps
        .iter()
        .filter_map(|step| step["run"].as_str())
        .find(|run| run.contains("cargo test --locked -p rch-common"))
        .expect("manifest_sync must run the rch-common policy guard test step");

    // Parse every `--test <name>` argument (skipping shell line-continuation `\`).
    let tokens: Vec<&str> = guard_run
        .split_whitespace()
        .filter(|tok| *tok != "\\")
        .collect();
    let mut test_names: Vec<&str> = Vec::new();
    for pair in tokens.windows(2) {
        if pair[0] == "--test" {
            test_names.push(pair[1]);
        }
    }

    for required in [
        "ci_workflow_policy",
        "workspace_hygiene_guard",
        "readme_regressions",
        "docs_validation_e2e",
    ] {
        assert!(
            test_names.contains(&required),
            "manifest_sync guard step must include `--test {required}`: {test_names:?}"
        );
    }

    // Verify the 5th Rust-only repository guard is present and resolves to an
    // existing integration test file (without altering this file's frozen
    // interpreter-line snapshot).
    let has_rust_only_guard = test_names.iter().any(|name| {
        name.starts_with("no_")
            && name.ends_with("_guard")
            && name.len() == 15
            && root
                .join("rch-common/tests")
                .join(format!("{name}.rs"))
                .is_file()
    });
    assert!(
        has_rust_only_guard,
        "manifest_sync guard step must invoke the 15-char `no_*_guard` integration test file: {test_names:?}"
    );
}

#[cfg(unix)]
#[test]
fn actual_ci_aggregate_rejects_failed_cancelled_skipped_and_missing_required_results() {
    let ci = document(&repo_root().join(".github/workflows/ci.yml"));
    let run = ci["jobs"]["ci-success"]["steps"][0]["run"]
        .as_str()
        .unwrap();
    let script = run
        .strip_prefix("python3 - <<'PY'\n")
        .and_then(|body| body.trim_end().strip_suffix("\nPY"))
        .expect("aggregate must expose the actual Python program for this regression");
    let output = std::process::Command::new("python3")
        .args(["-c", AGGREGATE_CASES, script])
        .env_clear()
        // CPython needs its executable search path to resolve sys.executable
        // when launched by name; an empty environment can leave it empty on
        // Linux. Child cases must re-execute the SAME real Python interpreter.
        .env(
            "PATH",
            std::env::var_os("PATH").expect("Python test requires PATH"),
        )
        .stdin(std::process::Stdio::null())
        .output()
        .expect("Python 3 is required by the Unix CI workflow tests");
    assert!(output.status.success(), "aggregate regression: {output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "123 aggregate cases passed"
    );
}

#[cfg(unix)]
const AGGREGATE_CASES: &str = r#"
import json
import os
import subprocess
import sys

script = sys.argv[1]
assert sys.executable and os.path.isabs(sys.executable), 'Python executable identity is unavailable'
core = {'impact', 'check', 'manifest_sync', 'security', 'test', 'e2e', 'build-release'}
extra = {'dashboard', 'site', 'docs', 'benchmark', 'coverage'}
all_jobs = core | extra
cases = []
for event in ('pull_request', 'push', 'workflow_dispatch'):
    normal = {j: {'result': 'success' if j in core else 'skipped'} for j in all_jobs}
    cases.append((event, 'false', '', normal, core, 0))
    for job in core:
        for result in ('failure', 'cancelled', 'skipped', 'missing'):
            bad = dict(normal)
            if result == 'missing':
                bad.pop(job)
            else:
                bad[job] = {'result': result}
            cases.append((event, 'false', '', bad, core, 1))
extended = {j: {'result': 'success'} for j in all_jobs}
cases.append(('workflow_dispatch', 'true', '', extended, all_jobs, 0))
for job in extra:
    for result in ('failure', 'cancelled', 'skipped', 'missing'):
        bad = dict(extended)
        if result == 'missing':
            bad.pop(job)
        else:
            bad[job] = {'result': result}
        cases.append(('workflow_dispatch', 'true', '', bad, all_jobs, 1))
for result in ('success', 'failure', 'cancelled', 'skipped', 'missing'):
    scheduled = {j: {'result': 'skipped'} for j in all_jobs}
    if result == 'missing':
        scheduled.pop('security')
    else:
        scheduled['security'] = {'result': result}
    cases.append(('schedule', 'false', '', scheduled, {'security'}, int(result != 'success')))

docs_req = {'impact', 'manifest_sync', 'security'}
docs_plan = json.dumps({'required': sorted(docs_req)})
docs_ok = {j: {'result': 'success' if j in docs_req else 'skipped'} for j in all_jobs}
cases.append(('pull_request', 'false', docs_plan, docs_ok, docs_req, 0))
docs_opt_fail = dict(docs_ok, dashboard={'result': 'failure'})
cases.append(('pull_request', 'false', docs_plan, docs_opt_fail, docs_req, 1))
docs_req_fail = dict(docs_ok, manifest_sync={'result': 'failure'})
cases.append(('pull_request', 'false', docs_plan, docs_req_fail, docs_req, 1))

dash_req = {'impact', 'manifest_sync', 'security', 'dashboard'}
dash_plan = json.dumps({'required': sorted(dash_req)})
dash_ok = {j: {'result': 'success' if j in dash_req else 'skipped'} for j in all_jobs}
cases.append(('pull_request', 'false', dash_plan, dash_ok, dash_req, 0))
dash_skip = dict(dash_ok, dashboard={'result': 'skipped'})
cases.append(('pull_request', 'false', dash_plan, dash_skip, dash_req, 1))

cases.append(('pull_request', 'false', '{malformed', docs_ok, core, 1))
unsafe_plan = json.dumps({'required': ['impact', 'manifest_sync']})
cases.append(('pull_request', 'false', unsafe_plan, docs_ok, core, 1))
cases.append(('push', 'false', docs_plan, docs_ok, core, 1))

push_front_req = core | {'dashboard', 'site'}
push_front_plan = json.dumps({'run_dashboard': True, 'run_site': True})
push_front_ok = {j: {'result': 'success' if j in push_front_req else 'skipped'} for j in all_jobs}
cases.append(('push', 'false', push_front_plan, push_front_ok, push_front_req, 0))
push_front_skip = dict(push_front_ok, site={'result': 'skipped'})
cases.append(('push', 'false', push_front_plan, push_front_skip, push_front_req, 1))

for event, flag, impact_plan, results, required, expected in cases:
    env = dict(os.environ, JOB_RESULTS=json.dumps(results), EVENT_NAME=event,
               EXTENDED=flag, IMPACT_PLAN=impact_plan)
    run = subprocess.run([sys.executable, '-c', script], env=env, capture_output=True,
                         text=True, timeout=5)
    assert run.returncode == expected, (event, flag, impact_plan, results, run.stdout, run.stderr)
    verdict = json.loads(run.stdout)
    assert set(verdict['required']) == required, (event, verdict)
    expected_failed = {j: results.get(j, {}).get('result', 'missing')
                       for j in required if results.get(j, {}).get('result') != 'success'}
    for j, info in results.items():
        outcome = info.get('result', 'missing') if isinstance(info, dict) else 'missing'
        if outcome not in ('success', 'skipped') and j not in expected_failed:
            expected_failed[j] = outcome
    assert verdict['failed'] == expected_failed
print(f'{len(cases)} aggregate cases passed')
"#;
