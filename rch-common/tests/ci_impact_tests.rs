//! Unit and integration tests for pure-Rust CI impact routing, doc-contract
//! verification, and two-pass TOCTOU-checked input-seal CAS helpers.

use rch_common::ci_impact::{
    CAS_MANIFEST_NAME, PureSha256, WorkspaceCrateGraph, cas_pack, cas_restore,
    classify_changed_files, cli_main, compute_crate_closure_seal, extract_event_shas,
    is_safe_rel_path, sha256_file_two_pass, sha256_hex, verify_docs_and_license_contracts,
    write_rabs_test_manifest,
};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn pure_sha256_matches_crypto_sha2_across_block_boundaries() {
    let cases: &[&[u8]] = &[
        b"",
        b"abc",
        &[b'x'; 55],
        &[b'y'; 56],
        &[b'z'; 63],
        &[b'w'; 64],
        &[b'q'; 65],
        &[0xa5; 1024],
        &[0x3c; 300_000],
    ];
    for sample in cases {
        let expected: String = {
            let mut h = Sha256::new();
            h.update(sample);
            h.finalize()
                .as_slice()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        };
        assert_eq!(
            sha256_hex(sample),
            expected,
            "mismatch on len={}",
            sample.len()
        );
    }

    // Streaming multi-chunk equivalence
    let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    let mut streaming = PureSha256::new();
    for chunk in payload.chunks(37) {
        streaming.update(chunk);
    }
    assert_eq!(streaming.finalize_hex(), sha256_hex(&payload));
}

#[test]
fn workspace_crate_graph_captures_rch_and_rabs_boundaries() {
    let root = repo_root();
    let graph = WorkspaceCrateGraph::load(&root).expect("load workspace crate graph");
    let members = graph.members();
    assert!(members.len() >= 17, "expected >=17 crates, got {members:?}");

    // Forward closure of rch binaries includes rch-common and published rabs leaf libs,
    // never rabsd or rabs-wkr.
    let rch_fwd = graph.forward_closure(["rch", "rchd", "rch-wkr"]);
    assert!(rch_fwd.contains("rch-common"));
    assert!(rch_fwd.contains("rabs-protocol"));
    assert!(rch_fwd.contains("rabs-key"));
    assert!(rch_fwd.contains("rabs-cas"));
    assert!(!rch_fwd.contains("rabsd"));
    assert!(!rch_fwd.contains("rabs-wkr"));
    assert!(!rch_fwd.contains("rabs-scheduler"));

    // Reverse closure of rabs-scheduler impacts rabsd, never rch/rchd/rch-wkr.
    let sched_rev = graph.reverse_closure(["rabs-scheduler"]);
    assert!(sched_rev.contains("rabs-scheduler"));
    assert!(sched_rev.contains("rabsd"));
    assert!(!sched_rev.contains("rch"));
    assert!(!sched_rev.contains("rchd"));
    assert!(!sched_rev.contains("rch-wkr"));

    // Binary-only crates are excluded from library_crates so `cargo test --doc` never targets them.
    for bin_only in ["rch", "rchd", "rch-wkr", "rabs-cli", "rabs-wrap"] {
        assert!(
            !graph.library_crates.contains(bin_only),
            "{bin_only} must not be classified as a library crate"
        );
    }
    for lib_crate in [
        "rch-common",
        "rch-telemetry",
        "rabs-protocol",
        "rabs-scheduler",
        "rabsd",
    ] {
        assert!(
            graph.library_crates.contains(lib_crate),
            "{lib_crate} must be classified as a library crate"
        );
    }
    // Crates declaring `doctest = false` under `[lib]` are excluded from doctest_crates,
    // avoiding empty `--doc` Cargo invocations that alter unified feature sets.
    assert!(graph.doctest_crates.contains("rabsd"));
    for disabled_doc in [
        "rch-common",
        "rch-telemetry",
        "rabs-protocol",
        "rabs-scheduler",
    ] {
        assert!(
            !graph.doctest_crates.contains(disabled_doc),
            "{disabled_doc} sets doctest = false and must be excluded from doctest_crates"
        );
    }
}

#[test]
fn impact_router_routes_docs_frontend_e2e_rabs_and_fails_closed() {
    let graph = WorkspaceCrateGraph::load(&repo_root()).unwrap();

    // 1. Docs / beads-only PR skips heavy Rust compilation while keeping manifest_sync + security.
    let docs_plan = classify_changed_files(
        "pull_request",
        false,
        &["docs/QUICKSTART.md".into(), ".beads/issues.jsonl".into()],
        &graph,
    );
    assert!(!docs_plan.full);
    assert!(!docs_plan.run_rust);
    assert!(!docs_plan.run_test);
    assert!(!docs_plan.run_e2e);
    assert!(!docs_plan.run_release);
    assert_eq!(
        docs_plan.required_jobs,
        vec!["impact", "manifest_sync", "security"]
    );
    let parsed: serde_json::Value = serde_json::from_str(&docs_plan.to_json()).unwrap();
    assert_eq!(parsed["run_rust"], false);

    // 2. Dashboard-only PR runs dashboard lane without 20 Rust VMs.
    let dash_plan = classify_changed_files(
        "pull_request",
        false,
        &["dashboard/src/App.tsx".into()],
        &graph,
    );
    assert!(!dash_plan.run_rust);
    assert!(dash_plan.run_dashboard);
    assert!(!dash_plan.run_site);
    assert!(dash_plan.required_jobs.contains(&"dashboard".to_owned()));

    // 3. Single E2E script PR runs only that E2E scenario without test-release or workspace test.
    let e2e_plan = classify_changed_files(
        "pull_request",
        false,
        &["scripts/e2e_api_envelope.sh".into()],
        &graph,
    );
    assert!(!e2e_plan.run_rust);
    assert!(!e2e_plan.run_test);
    assert!(e2e_plan.run_e2e);
    assert_eq!(e2e_plan.e2e_filter, "e2e_api_envelope.sh");

    // 4. Upper RABS crate edit skips RCH E2E and RCH 6-OS shipping archives, runs scoped test + check.
    let rabs_plan = classify_changed_files(
        "pull_request",
        false,
        &["rabs-scheduler/src/lib.rs".into()],
        &graph,
    );
    assert!(rabs_plan.run_rust);
    assert!(rabs_plan.run_test);
    assert!(!rabs_plan.run_e2e);
    assert!(!rabs_plan.run_release);
    assert!(rabs_plan.needs_wrapper_toolchains); // rabsd is in reverse closure of rabs-scheduler
    assert!(rabs_plan.cargo_package_args.contains("-p rabs-scheduler"));
    assert!(rabs_plan.cargo_package_args.contains("-p rabsd"));
    assert!(!rabs_plan.cargo_package_args.contains("-p rch "));
    assert_eq!(rabs_plan.cargo_doc_package_args, "-p rabsd");
    let rabs_matrix: serde_json::Value =
        serde_json::from_str(&rabs_plan.test_matrix_json()).unwrap();
    let rabs_legs: Vec<&str> = rabs_matrix["include"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        rabs_legs,
        vec!["linux-x64-rabs", "linux-arm64-rabs", "macos-arm64-rabs"]
    );

    // 5. Leaf RCH edit scopes test packages to `-p rch`, omits `--doc` (binary-only crate!),
    //    spawns only linux-x64-rch + linux-arm64-rch + macos-arm64-rch, skips wrapper toolchains.
    let rch_plan =
        classify_changed_files("pull_request", false, &["rch/src/main.rs".into()], &graph);
    assert!(rch_plan.run_rust);
    assert!(rch_plan.run_test);
    assert!(rch_plan.run_e2e);
    assert!(rch_plan.run_release);
    assert!(!rch_plan.release_intel_macos);
    assert!(!rch_plan.needs_wrapper_toolchains);
    assert_eq!(rch_plan.cargo_package_args, "-p rch");
    assert_eq!(rch_plan.cargo_doc_package_args, "");
    let rch_matrix: serde_json::Value = serde_json::from_str(&rch_plan.test_matrix_json()).unwrap();
    let rch_includes = rch_matrix["include"].as_array().unwrap();
    let rch_legs: Vec<&str> = rch_includes
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        rch_legs,
        vec!["linux-x64-rch", "linux-arm64-rch", "macos-arm64-rch"]
    );
    assert_eq!(rch_includes[0]["doc_args"].as_str().unwrap(), "");
    assert_eq!(
        rch_includes[0]["wrapper_toolchains"].as_str().unwrap(),
        "false"
    );
    assert_eq!(
        rch_includes[1]["wrapper_toolchains"].as_str().unwrap(),
        "false"
    );

    // 5b. Mixed library + binary closure (rabs-protocol -> includes rabs-wrap and rabsd)
    //     keeps only doctest-enabled crates (`rabsd`) in doc_args.
    let proto_plan = classify_changed_files(
        "pull_request",
        false,
        &["rabs-protocol/src/lib.rs".into()],
        &graph,
    );
    assert!(proto_plan.cargo_package_args.contains("-p rabs-wrap"));
    assert!(!proto_plan.cargo_doc_package_args.contains("-p rabs-wrap"));
    assert!(
        !proto_plan
            .cargo_doc_package_args
            .contains("-p rabs-protocol")
    );
    assert_eq!(proto_plan.cargo_doc_package_args, "-p rabsd");

    // 6. Empty, unsafe, or non-PR input fails closed to full workspace verification
    //    with split linux-x64-rch + linux-x64-rabs lanes and Intel macOS test gated to extended.
    let empty_pr = classify_changed_files("pull_request", false, &[], &graph);
    assert!(empty_pr.full && empty_pr.run_rust && empty_pr.run_e2e && empty_pr.run_release);

    let traversal_pr = classify_changed_files(
        "pull_request",
        false,
        &["docs/../Cargo.toml".into()],
        &graph,
    );
    assert!(traversal_pr.full);

    let main_push = classify_changed_files("push", false, &["docs/QUICKSTART.md".into()], &graph);
    assert!(main_push.full && main_push.release_intel_macos && !main_push.include_macos_x64_test);
    let push_matrix: serde_json::Value =
        serde_json::from_str(&main_push.test_matrix_json()).unwrap();
    let push_legs: Vec<&str> = push_matrix["include"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        push_legs,
        vec![
            "linux-x64-rch",
            "linux-x64-rabs",
            "linux-arm64-rch",
            "linux-arm64-rabs",
            "macos-arm64-rch",
            "macos-arm64-rabs",
        ]
    );
    assert!(
        !main_push.cargo_package_args_macos.contains("-p rchd"),
        "macOS package selection must exclude Linux-only rchd"
    );
    assert!(
        main_push.macos_rabs_cargo_args.contains("-p rabsd")
            && main_push.macos_rabs_cargo_args.contains("-p rabs-wrap")
            && main_push
                .macos_rabs_cargo_args
                .contains("-p rabs-scheduler"),
        "macOS RABS lane must execute full RABS crate graph"
    );

    let extended_dispatch = classify_changed_files("workflow_dispatch", true, &[], &graph);
    assert!(extended_dispatch.include_macos_x64_test);

    // 7. Embedded docs and benchmark baselines compiled via include_str! must NEVER be inert.
    for (embedded_doc, expected_crate) in [
        ("docs/rabs-incident-runbooks.md", "-p rabs-protocol"),
        ("docs/rabs-unsafe-boundary-ledger.md", "-p rabs-protocol"),
        ("docs/rabs-trust-model-v1.md", "-p rabs-protocol"),
        (
            "benchmarks/baselines/hetzner2-nightly-09ee43b2d.ndjson",
            "-p rabs-replay",
        ),
    ] {
        let plan = classify_changed_files("pull_request", false, &[embedded_doc.into()], &graph);
        assert!(
            plan.run_rust && plan.run_test,
            "{embedded_doc} is embedded via include_str! and must trigger Rust tests"
        );
        assert!(
            plan.cargo_package_args.contains(expected_crate),
            "{embedded_doc} must route to {expected_crate}, got {}",
            plan.cargo_package_args
        );
    }

    // 8. Cross-crate shell and source adapters embedded via include_str! impact rchd and rch-wkr.
    let hook_plan = classify_changed_files(
        "pull_request",
        false,
        &["rch/src/hook/source_namespace_paths.sh".into()],
        &graph,
    );
    for expected in ["-p rch", "-p rchd", "-p rch-wkr"] {
        assert!(
            hook_plan.cargo_package_args.contains(expected),
            "rch/src/hook/* must route to {expected}, got {}",
            hook_plan.cargo_package_args
        );
    }

    let rchd_adapter_plan = classify_changed_files(
        "pull_request",
        false,
        &["rchd/src/source_namespace_paths.sh".into()],
        &graph,
    );
    for expected in ["-p rchd", "-p rch-wkr"] {
        assert!(
            rchd_adapter_plan.cargo_package_args.contains(expected),
            "rchd/src/source_namespace_paths.sh must route to {expected}, got {}",
            rchd_adapter_plan.cargo_package_args
        );
    }
}

#[test]
fn safe_rel_path_and_event_sha_parser_reject_malformed_inputs() {
    assert!(is_safe_rel_path("rch/src/main.rs"));
    assert!(!is_safe_rel_path(""));
    assert!(!is_safe_rel_path("/etc/passwd"));
    assert!(!is_safe_rel_path("a/../b"));
    assert!(!is_safe_rel_path("a//b"));
    assert!(!is_safe_rel_path("a\\b"));

    let pr_event = r#"{
      "action": "synchronize",
      "pull_request": {
        "number": 42,
        "base": { "ref": "main", "sha": "1111111111111111111111111111111111111111" },
        "head": { "ref": "feat/ci", "sha": "2222222222222222222222222222222222222222" }
      }
    }"#;
    assert_eq!(
        extract_event_shas(pr_event, "pull_request"),
        Some((
            "1111111111111111111111111111111111111111".into(),
            "2222222222222222222222222222222222222222".into(),
        ))
    );
    let zero_event = pr_event.replace(
        "1111111111111111111111111111111111111111",
        "0000000000000000000000000000000000000000",
    );
    assert_eq!(extract_event_shas(&zero_event, "pull_request"), None);
}

#[test]
fn live_repo_passes_fast_docs_and_license_contracts_and_computes_deterministic_seal() {
    let root = repo_root();
    assert_eq!(verify_docs_and_license_contracts(&root), Ok(()));

    let s1 = compute_crate_closure_seal(
        &root,
        "a021-rch-bins",
        "x86_64-unknown-linux-gnu",
        "wrapper+daemon",
        "rustc 1.92.0-nightly",
        Some("abcdef0123456789abcdef0123456789abcdef01"),
        &["rch", "rchd", "rch-wkr"],
    )
    .expect("compute seal");
    let s2 = compute_crate_closure_seal(
        &root,
        "a021-rch-bins",
        "x86_64-unknown-linux-gnu",
        "wrapper+daemon",
        "rustc 1.92.0-nightly",
        Some("abcdef0123456789abcdef0123456789abcdef01"),
        &["rch", "rchd", "rch-wkr"],
    )
    .expect("compute seal second time");
    assert_eq!(s1, s2);
    assert_eq!(s1.len(), 64);

    let s_diff_commit = compute_crate_closure_seal(
        &root,
        "a021-rch-bins",
        "x86_64-unknown-linux-gnu",
        "wrapper+daemon",
        "rustc 1.92.0-nightly",
        Some("9999999999999999999999999999999999999999"),
        &["rch", "rchd", "rch-wkr"],
    )
    .unwrap();
    assert_ne!(s1, s_diff_commit);
}

#[test]
fn cas_pack_and_restore_roundtrip_and_reject_tampering_or_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let src_a = dir.path().join("bin-a");
    let src_b = dir.path().join("bin-b");
    fs::write(&src_a, b"#!/bin/sh\necho alpha\n").unwrap();
    fs::write(&src_b, b"#!/bin/sh\necho beta\n").unwrap();

    let seal = "a".repeat(64);
    let archive = dir.path().join("bundle.tar.gz");
    let missing_archive = dir.path().join("does-not-exist.tar.gz");
    let out_dir = dir.path().join("restored");

    // Clean miss returns Ok(false)
    assert_eq!(
        cas_restore(&seal, &missing_archive, &out_dir, &["rch".into()]),
        Ok(false)
    );

    cas_pack(
        &seal,
        &archive,
        &[
            ("rch".into(), src_a.clone()),
            ("rch-wkr".into(), src_b.clone()),
        ],
    )
    .expect("pack bundle");
    let (_, sz) = sha256_file_two_pass(&archive).unwrap();
    assert!(sz > 0);

    // Exact hit restores both members
    assert_eq!(
        cas_restore(&seal, &archive, &out_dir, &["rch".into(), "rch-wkr".into()]),
        Ok(true)
    );
    assert_eq!(
        fs::read(out_dir.join("rch")).unwrap(),
        b"#!/bin/sh\necho alpha\n"
    );
    assert_eq!(
        fs::read(out_dir.join("rch-wkr")).unwrap(),
        b"#!/bin/sh\necho beta\n"
    );

    // Wrong expected seal must fail closed
    let wrong_seal = "b".repeat(64);
    assert!(
        cas_restore(
            &wrong_seal,
            &archive,
            &dir.path().join("wrong-seal-out"),
            &["rch".into(), "rch-wkr".into()]
        )
        .is_err()
    );

    // Wrong expected member set must fail closed
    assert!(
        cas_restore(
            &seal,
            &archive,
            &dir.path().join("wrong-members-out"),
            &["rch".into()]
        )
        .is_err()
    );

    // Tampered member bytes inside archive must fail closed
    let tamper_dir = dir.path().join("tamper");
    fs::create_dir(&tamper_dir).unwrap();
    let status = std::process::Command::new("tar")
        .args([
            "-xzf",
            archive.to_str().unwrap(),
            "-C",
            tamper_dir.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    fs::write(tamper_dir.join("rch"), b"#!/bin/sh\necho tampered!\n").unwrap();
    let tampered_archive = dir.path().join("tampered.tar.gz");
    let status = std::process::Command::new("tar")
        .args([
            "-czf",
            tampered_archive.to_str().unwrap(),
            "-C",
            tamper_dir.to_str().unwrap(),
            CAS_MANIFEST_NAME,
            "rch",
            "rch-wkr",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        cas_restore(
            &seal,
            &tampered_archive,
            &dir.path().join("tampered-out"),
            &["rch".into(), "rch-wkr".into()]
        )
        .is_err()
    );

    #[cfg(unix)]
    {
        let sym = dir.path().join("sym-bin");
        std::os::unix::fs::symlink(&src_a, &sym).unwrap();
        assert!(sha256_file_two_pass(&sym).is_err());
    }
}

#[test]
fn closure_seal_tracks_embedded_runbooks_and_cross_crate_shell_adapters() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"rabs-protocol\", \"rch\", \"rchd\", \"rch-wkr\"]\n",
    )
    .unwrap();
    fs::write(root.join("Cargo.lock"), "# lock\n").unwrap();
    for krate in ["rabs-protocol", "rch", "rchd", "rch-wkr"] {
        fs::create_dir_all(root.join(krate).join("src")).unwrap();
        fs::write(
            root.join(krate).join("Cargo.toml"),
            format!("[package]\nname = \"{krate}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(root.join(krate).join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    }
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(root.join("rabs-protocol/rabs-incident-runbooks.md"), "v1\n").unwrap();
    fs::write(root.join("docs/rabs-incident-runbooks.md"), "v1\n").unwrap();

    let seal_before = compute_crate_closure_seal(
        root,
        "rabs-test",
        "x86_64-unknown-linux-gnu",
        "release",
        "rustc 1.92.0-nightly",
        None,
        &["rabs-protocol"],
    )
    .unwrap();

    fs::write(root.join("rabs-protocol/rabs-incident-runbooks.md"), "v2\n").unwrap();
    let seal_after_packaged = compute_crate_closure_seal(
        root,
        "rabs-test",
        "x86_64-unknown-linux-gnu",
        "release",
        "rustc 1.92.0-nightly",
        None,
        &["rabs-protocol"],
    )
    .unwrap();
    assert_ne!(
        seal_before, seal_after_packaged,
        "rabs-protocol/rabs-incident-runbooks.md must alter closure seal"
    );

    fs::write(root.join("docs/rabs-incident-runbooks.md"), "v2\n").unwrap();
    let seal_after_doc = compute_crate_closure_seal(
        root,
        "rabs-test",
        "x86_64-unknown-linux-gnu",
        "release",
        "rustc 1.92.0-nightly",
        None,
        &["rabs-protocol"],
    )
    .unwrap();
    assert_ne!(
        seal_after_packaged, seal_after_doc,
        "docs/rabs-incident-runbooks.md must alter closure seal"
    );

    fs::create_dir_all(root.join("rch/src/hook")).unwrap();
    fs::write(
        root.join("rch/src/hook/source_namespace_paths.sh"),
        "echo 1\n",
    )
    .unwrap();
    fs::write(root.join("rchd/src/source_namespace_paths.sh"), "echo 1\n").unwrap();

    let wkr_before = compute_crate_closure_seal(
        root,
        "wkr-test",
        "x86_64-unknown-linux-gnu",
        "release",
        "rustc 1.92.0-nightly",
        None,
        &["rch-wkr"],
    )
    .unwrap();
    fs::write(
        root.join("rch/src/hook/source_namespace_paths.sh"),
        "echo 2\n",
    )
    .unwrap();
    let wkr_after_hook = compute_crate_closure_seal(
        root,
        "wkr-test",
        "x86_64-unknown-linux-gnu",
        "release",
        "rustc 1.92.0-nightly",
        None,
        &["rch-wkr"],
    )
    .unwrap();
    assert_ne!(wkr_before, wkr_after_hook);

    fs::write(root.join("rchd/src/source_namespace_paths.sh"), "echo 2\n").unwrap();
    let wkr_after_rchd_sh = compute_crate_closure_seal(
        root,
        "wkr-test",
        "x86_64-unknown-linux-gnu",
        "release",
        "rustc 1.92.0-nightly",
        None,
        &["rch-wkr"],
    )
    .unwrap();
    assert_ne!(wkr_after_hook, wkr_after_rchd_sh);
}

#[test]
fn rabs_test_manifest_writer_and_cli_emit_verified_private_json() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(ws.join("target/wrapper-release")).unwrap();
    fs::create_dir_all(ws.join("target/daemon-release")).unwrap();
    let wrap = ws.join("target/wrapper-release/rabs-wrap");
    let daemon = ws.join("target/daemon-release/rabsd");
    fs::write(&wrap, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::write(&daemon, b"#!/bin/sh\necho rabsd\n").unwrap();

    let out = dir.path().join("rabs-test-binaries.json");
    write_rabs_test_manifest(
        &ws,
        &out,
        Path::new("target/wrapper-release/rabs-wrap"),
        Path::new("target/daemon-release/rabsd"),
    )
    .expect("write rabs.test-binaries manifest");

    let parsed: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(parsed["schema"], "rabs.test-binaries");
    assert_eq!(parsed["version"], 1);
    assert_eq!(
        PathBuf::from(parsed["workspace_root"].as_str().unwrap()),
        ws.canonicalize().unwrap()
    );
    assert_eq!(
        PathBuf::from(parsed["rabs-wrap"]["path"].as_str().unwrap()),
        wrap.canonicalize().unwrap()
    );
    assert_eq!(
        parsed["rabs-wrap"]["sha256"].as_str().unwrap(),
        sha256_hex(b"#!/bin/sh\nexit 0\n")
    );
    assert_eq!(parsed["rabs-wrap"]["size"].as_u64(), Some(17));
    assert_eq!(
        PathBuf::from(parsed["rabsd"]["path"].as_str().unwrap()),
        daemon.canonicalize().unwrap()
    );
    assert_eq!(
        parsed["rabsd"]["sha256"].as_str().unwrap(),
        sha256_hex(b"#!/bin/sh\necho rabsd\n")
    );
    assert_eq!(parsed["rabsd"]["size"].as_u64(), Some(21));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let cli_out = dir.path().join("cli-manifest.json");
    let rc = cli_main([
        "test-manifest".into(),
        "--workspace-root".into(),
        ws.to_str().unwrap().into(),
        "--out".into(),
        cli_out.to_str().unwrap().into(),
        "--rabs-wrap".into(),
        "target/wrapper-release/rabs-wrap".into(),
        "--rabsd".into(),
        "target/daemon-release/rabsd".into(),
    ]);
    assert_eq!(rc, 0);
    assert_eq!(
        fs::read_to_string(&cli_out).unwrap(),
        fs::read_to_string(&out).unwrap()
    );
}
