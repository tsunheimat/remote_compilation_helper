//! Unit and integration tests for pure-Rust CI impact routing, doc-contract
//! verification, and two-pass TOCTOU-checked input-seal CAS helpers.

use rch_common::ci_impact::{
    CAS_MANIFEST_NAME, PureSha256, WorkspaceCrateGraph, cas_pack, cas_restore,
    classify_changed_files, compute_crate_closure_seal, extract_event_shas, is_safe_rel_path,
    sha256_file_two_pass, sha256_hex, verify_docs_and_license_contracts,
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
    assert_eq!(rabs_legs, vec!["linux-x64-rabs", "linux-arm64-rabs"]);

    // 5. Leaf RCH edit scopes test packages to `-p rch`, omits `--doc` (binary-only crate!),
    //    spawns only linux-x64-rch + linux-arm64-rch + macos-arm64, skips wrapper toolchains.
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
        vec!["linux-x64-rch", "linux-arm64-rch", "macos-arm64"]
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
            "macos-arm64"
        ]
    );

    let extended_dispatch = classify_changed_files("workflow_dispatch", true, &[], &graph);
    assert!(extended_dispatch.include_macos_x64_test);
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
