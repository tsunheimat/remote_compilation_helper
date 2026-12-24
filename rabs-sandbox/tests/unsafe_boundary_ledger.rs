//! Unsafe-boundary ledger currency check (bead A011).
//!
//! `docs/rabs-unsafe-boundary-ledger.md` must gain an entry in the SAME
//! change that introduces or modifies a privileged helper. This test makes
//! the ledger's existence and structure non-optional, and fails when a
//! known privileged-helper location appears without the ledger naming it.
//!
//! The helper-location list below is the enforcement seam: beads D003/D013/
//! E005/E017 must extend it as they add real helpers (the ledger doc's
//! "expected entrants" table mirrors it).

use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn ledger() -> String {
    let path = workspace_root().join("docs/rabs-unsafe-boundary-ledger.md");
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("unsafe-boundary ledger missing at {}: {e}", path.display()))
}

/// Directories that, if they ever exist, contain privileged helpers and
/// therefore REQUIRE a ledger entry naming them. Extend in the same change
/// that creates the directory.
const PRIVILEGED_HELPER_DIRS: &[&str] = &[
    "rabs-sandbox/helpers",
    "rabs-sandbox/privileged",
    "rabs-helpers",
];

#[test]
fn ledger_exists_with_required_structure() {
    let text = ledger();
    for required in [
        "## Entry contract",
        "Protocol bounds",
        "Blast radius",
        "Fuzz status",
        "Deletion condition",
        "## Entries",
        "## Change log",
    ] {
        assert!(
            text.contains(required),
            "ledger is missing required section/field marker: {required}"
        );
    }
}

#[test]
fn ledger_is_current() {
    let text = ledger();
    for dir in PRIVILEGED_HELPER_DIRS {
        let path = workspace_root().join(dir);
        if path.exists() {
            assert!(
                text.contains(dir),
                "privileged helper location `{dir}` exists but the \
                 unsafe-boundary ledger has no entry naming it; add the \
                 six-field entry in the SAME change (bead A011)"
            );
        }
    }
}

/// All 12 RABS workspace crates whose manifests must forbid unsafe code.
const RABS_CRATES: &[&str] = &[
    "rabs-protocol",
    "rabs-action",
    "rabs-key",
    "rabs-cas",
    "rabs-sandbox",
    "rabs-wrap",
    "rabs-cli",
    "rabs-scheduler",
    "rabs-replay",
    "rabs-asupersync",
    "rabsd",
    "rabs-wkr",
];

fn unsafe_code_lint_level(table: &toml::Value) -> Option<&str> {
    let entry = table.get("rust")?.get("unsafe_code")?;
    entry
        .as_str()
        .or_else(|| entry.get("level").and_then(toml::Value::as_str))
}

fn manifest_forbids_unsafe_code(
    krate: &str,
    crate_manifest: &str,
    root_manifest: &str,
) -> Result<(), String> {
    let manifest: toml::Value =
        toml::from_str(crate_manifest).map_err(|e| format!("parse {krate}/Cargo.toml: {e}"))?;
    let lints = manifest
        .get("lints")
        .ok_or_else(|| format!("`{krate}` is missing a [lints] table"))?;

    if lints.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
        let root: toml::Value =
            toml::from_str(root_manifest).map_err(|e| format!("parse root Cargo.toml: {e}"))?;
        let ws_lints = root
            .get("workspace")
            .and_then(|w| w.get("lints"))
            .ok_or_else(|| "root Cargo.toml is missing [workspace.lints]".to_owned())?;
        let level = unsafe_code_lint_level(ws_lints);
        if level == Some("forbid") {
            return Ok(());
        }
        return Err(format!(
            "`{krate}` inherits [lints] workspace = true, but root \
             [workspace.lints.rust].unsafe_code is {level:?} (expected \"forbid\")"
        ));
    }

    let level = unsafe_code_lint_level(lints);
    if level == Some("forbid") {
        Ok(())
    } else {
        Err(format!(
            "`{krate}` has [lints.rust].unsafe_code = {level:?} (expected \"forbid\")"
        ))
    }
}

#[test]
fn library_crates_still_forbid_unsafe_code() {
    // The ledger only works if privileged code CANNOT hide in libraries:
    // every RABS crate manifest must forbid unsafe_code (either directly or
    // via [lints] workspace = true backed by root unsafe_code = "forbid").
    let root = workspace_root();
    let root_manifest = fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let root_toml: toml::Value = toml::from_str(&root_manifest).expect("parse root Cargo.toml");

    // Ensure RABS_CRATES covers every rabs-* / rabsd workspace member.
    let members = root_toml["workspace"]["members"]
        .as_array()
        .expect("workspace.members array");
    for member in members {
        let name = member.as_str().expect("member name string");
        if name.starts_with("rabs-") || name == "rabsd" {
            assert!(
                RABS_CRATES.contains(&name),
                "workspace RABS crate `{name}` is missing from RABS_CRATES in unsafe_boundary_ledger.rs"
            );
        }
    }

    for krate in RABS_CRATES {
        let manifest = fs::read_to_string(root.join(krate).join("Cargo.toml"))
            .unwrap_or_else(|e| panic!("read {krate}/Cargo.toml: {e}"));
        manifest_forbids_unsafe_code(krate, &manifest, &root_manifest).unwrap_or_else(|err| {
            panic!(
                "{err}; privileged operations must live in ledgered helper binaries, not in libraries"
            )
        });
    }
}

#[test]
fn unsafe_code_forbid_check_rejects_weakened_manifests() {
    let root_forbid = "[workspace.lints.rust]\nunsafe_code = \"forbid\"\n";
    let root_deny = "[workspace.lints.rust]\nunsafe_code = \"deny\"\n";
    let root_empty = "[workspace]\nmembers = []\n";

    assert!(
        manifest_forbids_unsafe_code("rabs-x", "[lints]\nworkspace = true\n", root_forbid).is_ok()
    );
    assert!(
        manifest_forbids_unsafe_code(
            "rabs-x",
            "[lints.rust]\nunsafe_code = \"forbid\"\n",
            root_empty
        )
        .is_ok()
    );
    assert!(
        manifest_forbids_unsafe_code("rabs-x", "[lints]\nworkspace = true\n", root_deny).is_err()
    );
    assert!(
        manifest_forbids_unsafe_code("rabs-x", "[lints]\nworkspace = true\n", root_empty).is_err()
    );
    assert!(
        manifest_forbids_unsafe_code(
            "rabs-x",
            "[lints.rust]\nunsafe_code = \"deny\"\n",
            root_forbid
        )
        .is_err()
    );
    assert!(
        manifest_forbids_unsafe_code(
            "rabs-x",
            "[lints.rust]\nunsafe_code = \"allow\"\n",
            root_forbid
        )
        .is_err()
    );
    assert!(
        manifest_forbids_unsafe_code("rabs-x", "[package]\nname = \"x\"\n", root_forbid).is_err()
    );
}
