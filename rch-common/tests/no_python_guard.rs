//! RCH is a Rust-only project (JE, 2026-11-10: "this is supposed to be an
//! exclusively RUST project, no python!!!!"). No rch, rchd, rch-wkr or shim
//! code path may start a Python interpreter on any host: not directly, not as
//! a `python3 -c` program inside a shell snippet sent over SSH, not through a
//! generated `#!/usr/bin/env python3` script, and not from a test.
//!
//! Worker-side logic belongs in `rch-wkr` subcommands (Rust) or plain POSIX sh.
//!
//! This guard counts every line that mentions Python in every Rust source and
//! shell script of the workspace (shell scripts are embedded into the binaries
//! with `include_str!`), and counts `.py` files. `NAMED_ONLY` lists the few
//! places that merely NAME Python as a foreign command, tag or value and never
//! run it. `PORT_DEBT` and `PY_FILES_DEBT` record upstream debt. The owner also
//! authorized preservation of existing fork integrations as exact, frozen
//! exceptions. Their line and asset hashes grant no room for new Python use.
//! No source path is skipped. The upstream debt may only go DOWN: a port lowers
//! or removes its entry in the same commit. See AGENTS.md
//! "RULE 0.75 - RUST ONLY: NO PYTHON, EVER".

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Mentions that never execute Python (classifier fixtures, tags, values).
const NAMED_ONLY: &[(&str, usize)] = &[
    ("rch-common/src/config/env.rs", 1),
    ("rch-common/src/patterns.rs", 1),
    ("rch-common/src/types.rs", 1),
    ("rch/src/config.rs", 1),
    ("rch/src/hook/cargo_target_dir.rs", 1),
    ("rchd/src/config.rs", 1),
    ("rchd/src/process_triage.rs", 1),
];

/// Upstream `.py` debt after the existing native force-stop port. Shrink only.
/// The exact paths below prevent replacing a removed module with a new one.
const PY_FILES_DEBT: usize = 66;
const PY_FILE_PATHS: &[&str] = &[
    "rch-common/build_disk_monitor.py",
    "rch-common/src/recovery_reserve.py",
    "rch-common/tests/build_disk_monitor_test.py",
    "rch-common/tests/control_deadlines.py",
    "rch-common/tests/fixtures/remote_process_threads.py",
    "rch-common/tests/gc_gate_snapshots.py",
    "rch-common/tests/isolated_staging.py",
    "rch-common/tests/recovery_reserve.py",
    "rch-common/tests/remote_control_timeout.py",
    "rch-common/tests/remote_launch_once.py",
    "rch-common/tests/remote_process_platform.py",
    "rch-common/tests/remote_reboot_recovery.py",
    "rch-common/tests/remote_scope_recovery.py",
    "rch-common/tests/remote_scoped_backpressure.py",
    "rch-common/tests/remote_scoped_launch.py",
    "rch-common/tests/remote_scoped_stdin.py",
    "rch-common/tests/remote_supervised_platform.py",
    "rch-common/tests/worker_execution_policy.py",
    "rch-wkr/tests/output_completion.py",
    "rch-wkr/tests/prepare_environment.py",
    "rch-wkr/tests/prepare_input_upgrade.py",
    "rch-wkr/tests/prepare_outputs.py",
    "rch-wkr/tests/prepare_pnpm_lifecycle.py",
    "rch-wkr/tests/prepare_pnpm_workspaces.py",
    "rch-wkr/tests/prepare_transactions.py",
    "rch-wkr/tests/prepare_workspaces.py",
    "rch-wkr/tests/prepare_yarn_pnp.py",
    "rch-wkr/tests/prepare_yarn_queries.py",
    "rch/src/hook/source_cancel_settlement.py",
    "rch/src/transfer/artifact_header_probe.py",
    "rch/src/transfer/git_archive_cache.py",
    "rch/tests/artifact_header_probe.py",
    "rch/tests/node_prepare.py",
    "rch/tests/node_prepare_paths.py",
    "scripts/bench_disk_accounting.py",
    "scripts/bench_exec_latency.py",
    "scripts/check_benchmark_budgets.py",
    "scripts/check_test_regression.py",
    "scripts/e2e_cargo_json_stdout.py",
    "scripts/lib/aggregate_e2e.py",
    "scripts/lib/audit_closed_beads.py",
    "scripts/migrate_source_registry_locks.py",
    "scripts/rch-admission-preview.py",
    "scripts/test_daemon_force_stop.py",
    "scripts/test_namespace_group_teardown.py",
    "scripts/test_offline_worker_recovery.py",
    "scripts/test_source_claim_registry.py",
    "scripts/test_source_content_ssh.py",
    "scripts/test_source_registry_health.py",
    "scripts/test_telemetry_dashboard.py",
    "scripts/tests/test_admission_preview_client.py",
    "scripts/tests/test_bench_exec_latency.py",
    "scripts/tests/test_durable_execution.py",
    "scripts/tests/test_git_archive_cache.py",
    "scripts/tests/test_repo_status_probe.py",
    "scripts/tests/test_source_claim_inventory.py",
    "scripts/tests/test_source_claim_registry.py",
    "scripts/tests/test_source_lock_holder.py",
    "scripts/tests/test_source_namespace.py",
    "scripts/tests/test_source_namespace_control.py",
    "scripts/tests/test_source_namespace_delivery.py",
    "scripts/tests/test_source_namespace_native_timer.py",
    "scripts/tests/test_source_ownership_ssh.py",
    "scripts/tests/test_source_registry_lock_migration.py",
    "scripts/tests/test_source_topology.py",
    "tests/test_install_daemon_upgrade.py",
];

/// The three host assets preserved by the owner's explicit fork decision.
/// They retain their exact 083f244b contents, not a fungible file-count budget.
/// A different path, additional asset or changed byte remains a violation.
const RETAINED_FORK_ASSETS: &[(&str, &str)] = &[
    (
        "rch/src/agent/hermes_plugin.py",
        "440b6ee65f0b4d71f47a14d1309818cfe225e753235a81992b1f90411396bfda",
    ),
    (
        "scripts/package_ci_components.py",
        "5ed550963abb907f4c176842ac3573524f0ff2776b671edd9b345cb608b9126b",
    ),
    (
        "scripts/validate_remote_execution.py",
        "f9c3712b249fc841640539b1bf4d08ae3dfb9f38a73baf4ae96c1118274bcdb3",
    ),
];

/// References retained with the fork's explicitly approved contracts. `extra`
/// is separate from, and never increases, an upstream PORT_DEBT allowance.
/// SHA-256 covers every Python-bearing line, in order, including its exact
/// whitespace and one newline. It grants no allowance for a new invocation,
/// edited argument, duplicated line or reordered interpreter reference.
/// These snapshots were reviewed at integration e949dcd0; the associated fork
/// entry points already exist at 083f244b. Do not refresh a hash to admit new
/// behavior. A port removes the exception and lowers any remaining debt.
struct RetainedForkSource {
    path: &'static str,
    extra: usize,
    sha256: &'static str,
}

const RETAINED_FORK_SOURCES: &[RetainedForkSource] = &[
    // Native replacement documentation, not interpreter execution.
    RetainedForkSource {
        path: "rch-common/src/worker_ops.rs",
        extra: 2,
        sha256: "5170396d8dfc71b96fac0cbc2ead644060893a87672cc7f2373377977ea4015b",
    },
    // The host imports the frozen Hermes adapter; RCH installs its bytes.
    RetainedForkSource {
        path: "rch/src/agent/hook.rs",
        extra: 2,
        sha256: "212eac122524f7498d2f848a3e0f11c2badebc166c79a522c2a40635c374194a",
    },
    RetainedForkSource {
        path: "rch/src/agent/mod.rs",
        extra: 1,
        sha256: "fffc19c7a164a58496247df7eb6b3522326afd8592a346612545fd084dbd1c2e",
    },
    // Ordinary user commands, shim identities and classifier fixtures.
    RetainedForkSource {
        path: "rch/src/commands/shim.rs",
        extra: 9,
        sha256: "8fcd3e8bfbf5e714604c9f480d302cec80c5092a05a85e8c2791302fc260ffc4",
    },
    RetainedForkSource {
        path: "rch/src/config.rs",
        extra: 2,
        sha256: "faa640a296eb66646c743844679ddff372cb9823bfe1536063d6e6d33a00ffac",
    },
    RetainedForkSource {
        path: "rch/src/hook/semantic.rs",
        extra: 13,
        sha256: "ecd8f4c2b303d076ca9f36f56787f862e164cf1590beb5cd29acc78a2cadc30a",
    },
    RetainedForkSource {
        path: "rch/src/hook/tests.rs",
        extra: 4,
        sha256: "acee054071a802530d1480036f4ce633534285dadb973f229ec0d868d883c599",
    },
    RetainedForkSource {
        path: "rch/src/main.rs",
        extra: 4,
        sha256: "6b92bf1eebe51a332a0a95fd62ce91ce5932b46987d6ecffa2ab58f4584f5c14",
    },
    RetainedForkSource {
        path: "rchd/src/api.rs",
        extra: 1,
        sha256: "fbbc286aac5a5534bcf821f30752bf80c15993c651873bd7cab86bf831e5b2cc",
    },
    // This stale comment describes bundled assets; it does not execute them.
    RetainedForkSource {
        path: "scripts/e2e_install_test.sh",
        extra: 1,
        sha256: "ac291941449f41723722066a8692d49f10ba3890f5d8dc445cae9cce31f71f3b",
    },
    // Execute the actual CI aggregate against all 93 required-result cases.
    RetainedForkSource {
        path: "rch-common/tests/ci_workflow_policy.rs",
        extra: 8,
        sha256: "a40c3e5e824cf3b3d202524865d2140d41741be63eaff50b1d4c2f9e22785b46",
    },
    // Existing process/PTY, timeout, stream and updater conformance fixtures.
    RetainedForkSource {
        path: "rch/src/guarded_exec.rs",
        extra: 10,
        sha256: "8e5e5dd8207cb0d491618758bf6592ee7822062f8c60aa9072fff5cc42970721",
    },
    RetainedForkSource {
        path: "rch/src/transfer.rs",
        extra: 3,
        sha256: "4b9c55a170186538915486e25f1f4fd0fc2004d54914962fcdf85ee257553278",
    },
    RetainedForkSource {
        path: "rch/src/update/install/daemon_shutdown.rs",
        extra: 5,
        sha256: "1ef82c32f8fa103a9bc783b57339dc4ed7ad7f2e13fff86c72b5442b26ce325c",
    },
    RetainedForkSource {
        path: "rch/tests/invocation_replacement.rs",
        extra: 27,
        sha256: "89068ee755e109b78c392a6554e78434ac269cae750d86ff18af78741b594957",
    },
    RetainedForkSource {
        path: "rch/tests/jobs_lifecycle.rs",
        extra: 12,
        sha256: "3881caa2913c59d0ef3bedd613ddb58844a412bdb9e986819b404dfe39e9cbec",
    },
    // Existing local packaging/E2E entry points, never worker fallbacks.
    RetainedForkSource {
        path: "scripts/e2e_bd-szio.sh",
        extra: 2,
        sha256: "4ffbd6023ab8a2e79f7e28e6ba2f5f88c8a5b22a2315e82aeeb6f90e44c3e276",
    },
    RetainedForkSource {
        path: "scripts/install_shim_unit_test.sh",
        extra: 12,
        sha256: "86f3cc359959d18ca1698b0f5ec980e9e5a47d8749245495533dc86ac57c0f65",
    },
    RetainedForkSource {
        path: "scripts/lib/e2e_common.sh",
        extra: 3,
        sha256: "a77f122d1fe5a872df035fee3a151010c3b980e30e8521e4b5c9378e8642464d",
    },
    RetainedForkSource {
        path: "scripts/package_linux_candidate.sh",
        extra: 3,
        sha256: "17127f1e97e3d72c732e53dfca8bc84695dfa0250ce4ff692b022fd69cd360e2",
    },
    RetainedForkSource {
        path: "scripts/test_hook_non_interference.sh",
        extra: 2,
        sha256: "440d88ae317db702c69a0605457ffaf5d35e1839ff798265d68c5afea0b22a9e",
    },
    RetainedForkSource {
        path: "tests/e2e/test_self_healing.sh",
        extra: 5,
        sha256: "9589c80f105dd87e82408bd258c82ca3b7a7c43f4600a3ba8bb3db59c566a168",
    },
];

/// Extensionless scripts whose shebang still invokes Python. Shrink only;
/// never add an entry.
const EXTENSIONLESS_PY_DEBT: &[&str] = &[];

/// Sources that still run Python. Shrink only; never add or raise an entry.
const PORT_DEBT: &[(&str, usize)] = &[
    ("rch-common/src/ssh.rs", 6),
    ("rch-common/tests/control_deadlines.rs", 2),
    ("rch-common/tests/isolated_staging.rs", 2),
    ("rch-common/tests/process_identity_threads.rs", 3),
    ("rch-common/tests/process_triage_e2e.rs", 4),
    ("rch-common/tests/remote_launch_once.rs", 1),
    ("rch-common/tests/remote_process_threads.rs", 2),
    ("rch-common/tests/remote_reboot_recovery.rs", 1),
    ("rch-common/tests/remote_scope_recovery.rs", 2),
    ("rch-common/tests/remote_scoped_backpressure.rs", 1),
    ("rch-common/tests/remote_scoped_launch.rs", 2),
    ("rch-common/tests/remote_scoped_stdin.rs", 1),
    ("rch-common/tests/worker_execution_policy.rs", 2),
    ("rch-wkr/tests/output_completion.rs", 2),
    ("rch-wkr/tests/prepare_transactions.rs", 2),
    ("rch-wkr/tests/toolchain_execution.rs", 11),
    ("rch/src/hook/repo_updater/status_probe.rs", 2),
    ("rch/src/hook/source_fidelity.rs", 1),
    ("rch/src/hook/tests.rs", 4),
    ("rch/src/hook/transfer_orchestration.rs", 3),
    ("rch/src/main.rs", 1),
    ("rch/src/transfer.rs", 3),
    ("rch/src/transfer/node_prepare_tests.rs", 2),
    ("rch/src/update/install/daemon_shutdown.rs", 2),
    ("rch/tests/integration/command_tests.rs", 1),
    ("rch/tests/node_prepare_paths.rs", 1),
    ("rch/tests/source_claim_inventory.rs", 1),
    ("rch/tests/source_lock_holder.rs", 5),
    ("rch/tests/source_topology_protocol.rs", 2),
    ("rchd/tests/daemon_lifecycle.rs", 4),
    ("rchd/tests/source_registry_health.rs", 2),
    ("scripts/ci_validation_gate.sh", 6),
    ("scripts/e2e_bd-ceewf.sh", 4),
    ("scripts/e2e_bd-zbtgb.sh", 2),
    ("scripts/e2e_bun_prepare.sh", 5),
    ("scripts/e2e_config_rollout_logs.sh", 5),
    ("scripts/e2e_config_rollout.sh", 5),
    ("scripts/e2e_discovery_surfaces.sh", 8),
    ("scripts/e2e_fleet_reconciliation.sh", 5),
    ("scripts/e2e_l0_pack.sh", 3),
    ("scripts/e2e_perf_budgets.sh", 5),
    ("scripts/e2e_placement_controls.sh", 6),
    ("scripts/e2e_real_fleet_smoke.sh", 5),
    ("scripts/e2e_remediation_views.sh", 7),
    ("scripts/e2e_self_test_full.sh", 1),
    ("scripts/e2e_storm_control.sh", 5),
    ("scripts/test_update_signature_verification.sh", 1),
    ("scripts/test_verbose_flag.sh", 1),
];

const THIS_FILE: &str = "rch-common/tests/no_python_guard.rs";

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rch-common lives inside the workspace")
        .to_path_buf()
}

#[derive(Default)]
struct Scan {
    /// `.rs` and `.sh` files, relative to the workspace root.
    sources: Vec<PathBuf>,
    py_files: Vec<PathBuf>,
    /// Extensionless files whose `#!` shebang invokes Python.
    extensionless_py_scripts: Vec<PathBuf>,
}

fn is_python_shebang_line(first_line: &str) -> bool {
    let trimmed = first_line.trim_end_matches(['\r', '\n']);
    let Some(rest) = trimmed.strip_prefix("#!") else {
        return false;
    };
    rest.split_whitespace().any(|token| {
        let base = token.rsplit('/').next().unwrap_or(token);
        base.to_ascii_lowercase().starts_with("python")
    })
}

fn has_python_shebang(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 256];
    let Ok(read) = file.read(&mut buf) else {
        return false;
    };
    let prefix = &buf[..read];
    let line_end = prefix
        .iter()
        .position(|&byte| byte == b'\n')
        .unwrap_or(prefix.len());
    let Ok(first_line) = std::str::from_utf8(&prefix[..line_end]) else {
        return false;
    };
    is_python_shebang_line(first_line)
}

fn scan(dir: &Path, root: &Path, found: &mut Scan) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let relative = || path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        if kind.is_dir() {
            // Build output and VCS/agent state are not sources.
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            scan(&path, root, found);
        } else if kind.is_file() {
            if name.ends_with(".rs") || name.ends_with(".sh") {
                found.sources.push(relative());
            } else if name.ends_with(".py") {
                found.py_files.push(relative());
            } else if !name.contains('.') && has_python_shebang(&path) {
                found.extensionless_py_scripts.push(relative());
            }
        }
    }
}

fn workspace_scan() -> (PathBuf, Scan) {
    let root = workspace_root();
    let mut found = Scan::default();
    scan(&root, &root, &mut found);
    (root, found)
}

#[derive(Debug)]
struct PythonMentions {
    count: usize,
    sha256: String,
}

fn hex_digest(digest: &[u8]) -> String {
    let mut result = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut result, "{byte:02x}").expect("format a hash into a string");
    }
    result
}

fn python_snapshot(text: &str) -> PythonMentions {
    let mut count = 0;
    let mut digest = Sha256::new();
    for line in text
        .lines()
        .filter(|line| line.to_ascii_lowercase().contains("python"))
    {
        count += 1;
        digest.update(line.as_bytes());
        digest.update(b"\n");
    }
    PythonMentions {
        count,
        sha256: hex_digest(&digest.finalize()),
    }
}

fn python_mentions(root: &Path, sources: &[PathBuf]) -> BTreeMap<String, PythonMentions> {
    let mut counts = BTreeMap::new();
    for relative in sources {
        let key = relative.to_string_lossy().replace('\\', "/");
        if key == THIS_FILE {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(root.join(relative)) else {
            continue;
        };
        let snapshot = python_snapshot(&text);
        if snapshot.count > 0 {
            counts.insert(key, snapshot);
        }
    }
    counts
}

fn retained_source_debt(file: &str, snapshot: &PythonMentions) -> Result<usize, String> {
    let Some(retained) = RETAINED_FORK_SOURCES
        .iter()
        .find(|entry| entry.path == file)
    else {
        return Ok(snapshot.count);
    };
    if snapshot.sha256 != retained.sha256 {
        return Err(format!(
            "{file}: retained fork interpreter lines changed; the exact-source exception \
             does not admit new, edited, duplicated or reordered Python references."
        ));
    }
    snapshot.count.checked_sub(retained.extra).ok_or_else(|| {
        format!("{file}: retained fork exception exceeds observed interpreter lines")
    })
}

fn retained_asset_violation(file: &str, bytes: &[u8], expected: &str) -> Option<String> {
    (hex_digest(&Sha256::digest(bytes)) != expected)
        .then(|| format!("{file}: retained fork asset changed; its exception binds exact bytes"))
}

fn python_file_violations(root: &Path, files: &[PathBuf]) -> Vec<String> {
    let mut violations = Vec::new();
    let legacy: BTreeSet<&str> = PY_FILE_PATHS.iter().copied().collect();
    let retained: BTreeMap<&str, &str> = RETAINED_FORK_ASSETS.iter().copied().collect();
    assert_eq!(
        legacy.len(),
        PY_FILES_DEBT,
        "Python debt path table drifted"
    );
    assert_eq!(
        legacy.len(),
        PY_FILE_PATHS.len(),
        "duplicate Python debt path"
    );
    assert_eq!(
        retained.len(),
        RETAINED_FORK_ASSETS.len(),
        "duplicate retained asset"
    );
    assert!(legacy.iter().all(|path| !retained.contains_key(path)));
    let actual: BTreeSet<String> = files
        .iter()
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .collect();
    for file in &actual {
        if let Some(expected) = retained.get(file.as_str()) {
            match std::fs::read(root.join(file)) {
                Ok(bytes) => violations.extend(retained_asset_violation(file, &bytes, expected)),
                Err(error) => {
                    violations.push(format!("{file}: cannot read retained asset: {error}"))
                }
            }
        } else if !legacy.contains(file.as_str()) {
            violations.push(format!(
                "{file}: new Python file; existing debt grants no new paths"
            ));
        }
    }
    for file in legacy.iter().chain(retained.keys()) {
        if !actual.contains(*file) {
            violations.push(format!(
                "{file}: Python file removed or ported; ratchet its exact path entry"
            ));
        }
    }
    violations
}

#[test]
fn rust_sources_never_gain_python() {
    let (root, found) = workspace_scan();
    let actual = python_mentions(&root, &found.sources);
    let allowed: BTreeMap<&str, usize> = NAMED_ONLY.iter().chain(PORT_DEBT).copied().collect();
    assert_eq!(
        allowed.len(),
        NAMED_ONLY.len() + PORT_DEBT.len(),
        "a file is listed twice"
    );
    let retained: BTreeSet<&str> = RETAINED_FORK_SOURCES
        .iter()
        .map(|entry| entry.path)
        .collect();
    assert_eq!(
        retained.len(),
        RETAINED_FORK_SOURCES.len(),
        "duplicate retained source"
    );

    let mut violations = Vec::new();
    for (file, snapshot) in &actual {
        let count = match retained_source_debt(file, snapshot) {
            Ok(count) => count,
            Err(error) => {
                violations.push(error);
                continue;
            }
        };
        match allowed.get(file.as_str()) {
            None if count == 0 && retained.contains(file.as_str()) => {}
            None => violations.push(format!(
                "{file}: {count} new line(s) mention Python. RCH is Rust-only: port it to \
                 Rust (an rch-wkr subcommand for worker-side logic) or POSIX sh."
            )),
            Some(&limit) if count > limit => violations.push(format!(
                "{file}: {count} Python lines, limit {limit}. PORT_DEBT may only shrink."
            )),
            Some(&limit) if count < limit => violations.push(format!(
                "{file}: {count} Python lines, limit {limit}. Ratchet: lower its entry in \
                 tests/no_python_guard.rs to {count} (remove it at 0)."
            )),
            Some(_) => {}
        }
    }
    for (file, limit) in &allowed {
        if !actual.contains_key(*file) {
            violations.push(format!(
                "{file}: no Python left (limit {limit}). Ratchet: remove its entry."
            ));
        }
    }
    for file in &retained {
        if !actual.contains_key(*file) {
            violations.push(format!(
                "{file}: retained fork references removed; ratchet its exact-source exception"
            ));
        }
    }
    violations.extend(python_file_violations(&root, &found.py_files));

    let actual_extless: BTreeSet<String> = found
        .extensionless_py_scripts
        .iter()
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .collect();
    let allowed_extless: BTreeSet<&str> = EXTENSIONLESS_PY_DEBT.iter().copied().collect();
    assert_eq!(
        allowed_extless.len(),
        EXTENSIONLESS_PY_DEBT.len(),
        "an extensionless Python script is listed twice"
    );
    for script in &actual_extless {
        if !allowed_extless.contains(script.as_str()) {
            violations.push(format!(
                "{script}: new extensionless Python script detected by shebang. RCH is Rust-only: \
                 write it in Rust or POSIX sh."
            ));
        }
    }
    for script in &allowed_extless {
        if !actual_extless.contains(*script) {
            violations.push(format!(
                "{script}: extensionless Python script removed or ported. Ratchet: remove it from \
                 EXTENSIONLESS_PY_DEBT in tests/no_python_guard.rs."
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Rust-only guard failed:\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn extensionless_python_shebang_detector_catches_python_and_ignores_sh() {
    assert!(is_python_shebang_line("#!/usr/bin/env python3"));
    assert!(is_python_shebang_line("#!/usr/bin/env -S python3 -u\n"));
    assert!(is_python_shebang_line("#!/usr/bin/python3.11\r\n"));
    assert!(is_python_shebang_line("#!/bin/python"));
    assert!(!is_python_shebang_line("#!/usr/bin/env bash"));
    assert!(!is_python_shebang_line("#!/bin/sh"));
    assert!(!is_python_shebang_line("not a shebang python3"));
}

#[test]
fn guard_sees_the_workspace() {
    // A guard that silently scans nothing would pass forever.
    let (_, found) = workspace_scan();
    assert!(
        found
            .sources
            .iter()
            .any(|path| path.ends_with("rch-common/src/lib.rs")),
        "the workspace scan did not find rch-common/src/lib.rs"
    );
    assert!(
        found
            .sources
            .iter()
            .any(|path| path.ends_with("rch-common/src/remote_process.sh")),
        "the workspace scan did not find the embedded shell scripts"
    );
    assert!(
        found.extensionless_py_scripts.is_empty(),
        "unexpected extensionless Python scripts remained in workspace: {:?}",
        found.extensionless_py_scripts
    );
    assert!(
        found.sources.len() > 100,
        "only {} sources found",
        found.sources.len()
    );
}

#[test]
fn scan_detects_extensionless_python_scripts_and_ignores_shell_scripts() {
    let dir = tempfile::tempdir().expect("create temp dir for scanner regression");
    std::fs::write(
        dir.path().join("sneaky-py"),
        "#!/usr/bin/env python3\nprint('no')\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("plain-sh"), "#!/bin/sh\necho ok\n").unwrap();
    std::fs::write(dir.path().join("module.py"), "x = 1\n").unwrap();

    let mut found = Scan::default();
    scan(dir.path(), dir.path(), &mut found);

    assert_eq!(
        found.extensionless_py_scripts,
        vec![PathBuf::from("sneaky-py")]
    );
    assert_eq!(found.py_files, vec![PathBuf::from("module.py")]);
}

#[test]
fn retained_fork_sources_reject_new_changed_and_duplicated_interpreter_lines() {
    let root = workspace_root();
    for retained in RETAINED_FORK_SOURCES {
        let original = std::fs::read_to_string(root.join(retained.path)).unwrap();
        let snapshot = python_snapshot(&original);
        assert!(
            retained_source_debt(retained.path, &snapshot).is_ok(),
            "{}: approved snapshot changed",
            retained.path
        );
        let first = original
            .lines()
            .find(|line| line.to_ascii_lowercase().contains("python"))
            .unwrap();
        for changed in [
            format!("{original}\nCommand::new(\"python3\");\n"),
            format!("{original}\n{first}\n"),
            original.replacen(
                first,
                "Command::new(\"python3\").arg(\"unreviewed.py\");",
                1,
            ),
        ] {
            assert!(
                retained_source_debt(retained.path, &python_snapshot(&changed)).is_err(),
                "{}: changed interpreter lines used an old exception",
                retained.path
            );
        }
        let lines: Vec<&str> = original
            .lines()
            .filter(|line| line.to_ascii_lowercase().contains("python"))
            .collect();
        let reversed: Vec<&str> = lines.iter().copied().rev().collect();
        if lines != reversed {
            assert!(
                retained_source_debt(retained.path, &python_snapshot(&reversed.join("\n")))
                    .is_err(),
                "{}: reordered references used an old exception",
                retained.path
            );
        }
    }
    assert_eq!(
        retained_source_debt(
            "rch/src/new_helper.rs",
            &python_snapshot("python3 helper.py")
        )
        .unwrap(),
        1,
        "an unrelated path must retain every forbidden mention"
    );
}

#[test]
fn python_inventory_rejects_relocation_even_when_the_count_is_unchanged() {
    let root = workspace_root();
    let (_, mut found) = workspace_scan();
    // Keep the total unchanged: counts alone would accept this substitution.
    let removed = PathBuf::from(PY_FILE_PATHS[0]);
    found.py_files.retain(|path| path != &removed);
    let replacement = PathBuf::from("scripts/unreviewed_helper.py");
    found.py_files.push(replacement.clone());
    let violations = python_file_violations(&root, &found.py_files);
    assert!(violations.iter().any(|error| {
        error.contains(replacement.to_str().unwrap()) && error.contains("new Python file")
    }));
    assert!(violations.iter().any(|error| {
        error.contains(removed.to_str().unwrap()) && error.contains("removed or ported")
    }));
}

#[test]
fn retained_assets_reject_changed_bytes_and_unapproved_paths() {
    let root = workspace_root();
    for (file, expected) in RETAINED_FORK_ASSETS {
        let mut bytes = std::fs::read(root.join(file)).unwrap();
        assert!(retained_asset_violation(file, &bytes, expected).is_none());
        bytes.extend_from_slice(b"\n# unapproved change\n");
        assert!(retained_asset_violation(file, &bytes, expected).is_some());
    }
    let (_, mut found) = workspace_scan();
    let original = PathBuf::from(RETAINED_FORK_ASSETS[0].0);
    found.py_files.retain(|path| path != &original);
    let renamed = PathBuf::from("rch/src/agent/renamed_adapter.py");
    found.py_files.push(renamed.clone());
    let violations = python_file_violations(&root, &found.py_files);
    assert!(violations.iter().any(|error| {
        error.contains(renamed.to_str().unwrap()) && error.contains("new Python file")
    }));
    assert!(violations.iter().any(|error| {
        error.contains(original.to_str().unwrap()) && error.contains("removed or ported")
    }));
}
