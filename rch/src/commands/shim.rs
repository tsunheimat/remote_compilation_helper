//! Cargo shim management (`rch shim install|status|uninstall`).
//!
//! Agents evaluate the original command before execution. These frontends route
//! tools only when the approved shell reaches them; PreToolUse rewriting is retired.
//!
//! rch already honors a cargo-wrapper contract: when it re-execs cargo on local
//! fallback it sets `RCH_CARGO_WRAPPER_BYPASS=1` (see [`crate::hook`]). It just
//! never shipped the wrapper, so every box hand-rolled one (or had none). This
//! command installs the ONE canonical wrapper, so every agent offloads.
//!
//! The shim is deliberately conservative:
//! - loop-safe: honors `RCH_CARGO_WRAPPER_BYPASS=1` (rch's own re-exec) → real cargo;
//! - strict install: missing `rch` refuses known build/test requests;
//! - explicit `RCH_REQUIRE_REMOTE`: local IDE/wrapper hints cannot run a build;
//! - ordinary queries and the trusted worker loop-break remain local;
//! - IDE-safe: rust-analyzer's `--message-format=json-diagnostic-{rendered-ansi,short}`
//!   → real cargo, local. A plain `--message-format=json` (scripts, CI, lint
//!   gates) still offloads; treating every `--message-format` as an IDE was the bug
//!   that silently kept script-driven builds on the dev box;
//! - wrapper-safe: a caller-set `RUSTC_WORKSPACE_WRAPPER` (how `cargo clippy`
//!   drives its inner `cargo check`) → real cargo, local, so the wrapper is
//!   never dropped by offloading the inner invocation;
//! - escape hatch: `RCH_SHIM_LOCAL_IDE=1` forces any single build local, with
//!   the real cargo resolved in tiers (`resolve_real` in the generated body)
//!   so a renamed toolchain cargo still works;
//! - only the artifact/test subcommands are offloaded; everything else is local.
//!
//! A companion `cargo-clippy` shim catches direct invocations of that binary,
//! which never pass through `cargo` and so cannot be caught by the cargo shim.

use anyhow::{Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};

use crate::state::primitives::atomic_write;
use crate::ui::context::OutputContext;
use crate::ui::theme::StatusIndicator;

/// Bumped whenever the embedded shim body changes so `shim status` can detect a
/// stale on-disk copy and prompt a reinstall.
///
/// `2` narrowed the `--message-format` bail-out (v1 sent EVERY such build local,
/// which silently kept script/CI builds on the dev box), added the
/// `RUSTC_WORKSPACE_WRAPPER` guard, and introduced the `cargo-clippy` shim.
///
/// `3` caps parallelism on every LOCAL fallback path (`exec_local`). Local builds
/// skip rch's slot accounting entirely, so nothing bounded their `-j`: a repo's
/// own `.cargo/config.toml` outranks `~/.cargo/config.toml`, and one setting
/// `jobs = -1` (= nproc-1) produced 127 concurrent rustc on a 128-thread host,
/// each forking a ~1GB `rust-lld` — 202GB of linkers, RAM and swap exhausted,
/// and the box wedged at 100% disk utilization for hours.
///
/// `4` makes every local fallback resolve a WORKING real cargo instead of
/// hardcoding `$HOME/.cargo/bin/cargo` (the rustup proxy). On a host whose
/// active toolchain cargo was renamed to `cargo-rch-real` (rch toolchain
/// wrapping, or a rustup update over it), that proxy cannot dispatch — rustup
/// answers `"the 'cargo' binary ... is not applicable to the '<toolchain>'
/// toolchain"` — so `RCH_SHIM_LOCAL_IDE=1`, the escape hatch for exactly that
/// moment, died instead (2026-08-30 fleet rollout of 943b8e29 on a
/// nightly-default dispatcher). Resolution order, first executable wins:
/// `$RCH_REAL_CARGO` → `$RCH_SHIM_REAL_CARGO` (toolchain wrapper handoff) →
/// `<active toolchain>/bin/cargo-rch-real` (discovered via
/// `rustc --print sysroot`) → `$HOME/.cargo/bin/cargo`; a resolved
/// `cargo-rch-real` gets its bin dir prepended to PATH so the build's rustc /
/// clippy-driver come from the same toolchain (repo `-Z` flags need it).
///
/// `5` recognizes Cargo's leading global options and toolchain selector without
/// rewriting argv, and routes the already-supported run/zigbuild/xwin commands
/// through ordinary RCH admission (bd-g2ppt). Test/program arguments after `--`
/// are not IDE routing instructions. Direct clippy uses the same install policy.
///
/// `6` preserves an explicit `+toolchain` on every local/IDE/bypass path.
/// Rustup owns that syntax: it selects the named installation before invoking
/// real Cargo. Passing `+nightly` to an ambient `cargo-rch-real` cannot select
/// nightly, and dropping it would silently compile with a different toolchain.
///
/// `7` preserves caller RCH_REQUIRE_REMOTE values and marks only the shim's
/// default injection, bound to the exec process, for safe speed-gate admission.
///
/// `8` routes package verification and explicit publish dry-runs through RCH.
/// Actual publication and ambiguous/non-verification arguments remain local.
///
/// `9` refuses a bare caller-set `RCH_CARGO_WRAPPER_BYPASS=1` when
/// `RCH_REQUIRE_REMOTE` is enabled unless accompanied by `RCH_CARGO_WRAPPER_ORIGIN=rch`
/// (bd-h6y17), preventing agents from bypassing RCH on dispatchers via env var.
///
/// `10` keeps Cargo single-file Rust packages out of remote manifest planning.
/// These use capped local execution unless the caller explicitly requires
/// remote execution, in which case they fail before contacting the daemon.
///
/// `11` also recognizes the short manifest selector (`-m`), including attached
/// paths and grouped short options, before sending a build to RCH.
///
/// `14` keeps explicit Cargo artifact exports with their caller.
///
/// `15` preserves strict missing-router and explicit remote-only policy across
/// the native frontend, local hints, and the expanded Cargo routing grammar.
const SHIM_VERSION: &str = "16";

/// Marker line embedded in the generated shim, used to recognize an rch-managed
/// file (vs. a hand-rolled or unrelated `cargo` on `PATH`) and read its version.
const SHIM_MARKER: &str = "# rch-shim-version:";

/// Directory the shim is installed into. Deliberately NOT `~/.local/bin` (which
/// `acfs`/installers manage and could clobber) — a dedicated dir rch owns.
fn shim_dir() -> Result<PathBuf> {
    dirs::home_dir()
        .map(|h| h.join(".rch").join("shims"))
        .context("Could not determine home directory")
}

/// Path to the installed cargo shim.
fn cargo_shim_path() -> Result<PathBuf> {
    Ok(shim_dir()?.join("cargo"))
}

/// Path to the installed `cargo-clippy` shim.
fn cargo_clippy_shim_path() -> Result<PathBuf> {
    Ok(shim_dir()?.join("cargo-clippy"))
}

/// Share the placement contract between Cargo and direct cargo-clippy. The
/// default still forbids local *fallback*, but an explicitly enabled speed
/// gate may choose local placement. Caller values never acquire that exception.
/// `exec` preserves the shell PID; inherited markers from another invocation
/// are cleared, even on a fail-open installation. Keep this contract paired
/// with hook::speed_gate::PlacementEnvironment.
fn shim_offload(require_remote: bool, command: &str) -> String {
    let policy = if require_remote {
        r#"unset RCH_SPEED_GATE_SHIM_PID
if [ "${RCH_REQUIRE_REMOTE+x}" != x ]; then
  RCH_REQUIRE_REMOTE=1
  RCH_SPEED_GATE_SHIM_PID=$$
  export RCH_REQUIRE_REMOTE RCH_SPEED_GATE_SHIM_PID
fi
RCH_QUEUE_WHEN_BUSY=1
export RCH_QUEUE_WHEN_BUSY
"#
    } else {
        "unset RCH_SPEED_GATE_SHIM_PID\n"
    };
    format!("{policy}exec rch exec -- {command} \"$@\"")
}

/// Shell policy stays usable when RCH itself is missing. Match hook.rs's
/// case-insensitive truthy values without launching an external interpreter.
/// The install default governs a missing router; an explicit caller request
/// additionally forbids local IDE/compiler-wrapper placement. The worker's
/// established bypass remains a trust boundary, not a sandbox escape defence.
fn shim_refusal_policy(default_strict: bool) -> String {
    format!(
        r#"rch_shim_requested=0
case "${{RCH_REQUIRE_REMOTE-}}" in
  1|[Tt][Rr][Uu][Ee]|[Yy][Ee][Ss]|[Oo][Nn]|[Ee][Nn][Aa][Bb][Ll][Ee][Dd]) rch_shim_requested=1 ;;
esac
rch_shim_required=$rch_shim_requested
if [ "${{RCH_REQUIRE_REMOTE+x}}" != x ]; then rch_shim_required={default}; fi
rch_shim_owned_bypass=0
if [ "${{RCH_CARGO_WRAPPER_BYPASS:-}}" = 1 ] && [ "${{RCH_CARGO_WRAPPER_ORIGIN:-}}" = rch ]; then
  rch_shim_owned_bypass=1
fi
rch_shim_refuse() {{
  printf 'rch shim: remote required; refusing local build (%s)\n' "$1" >&2
  exit 103
}}
rch_shim_refuse_bypass() {{
  echo 'rch shim: refusing caller-set RCH_CARGO_WRAPPER_BYPASS=1 while RCH_REQUIRE_REMOTE is enabled; set [general] force_local = true in .rch/config.toml for repos that must build locally' >&2
  exit 1
}}
"#,
        default = u8::from(default_strict)
    )
}

/// One bounded argv classifier for PATH and absolute-toolchain frontends.
/// It inspects a function-local copy; it never mutates the executed argv.
fn cargo_shim_classifier() -> String {
    [
        CARGO_LOCAL_EFFECT,
        r#"package_verification() {
  rch_packaging_command=$1
  shift
  rch_packaging_dry_run=0
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --dry-run|-n) rch_packaging_dry_run=1; shift ;;
      --workspace|--allow-dirty|--no-metadata|--exclude-lockfile|\
      --all-features|--no-default-features|--keep-going|\
      --locked|--offline|--frozen|--verbose|-v|-vv|-vvv|--quiet|-q)
        shift ;;
      --index|--registry|--token|--color|--config|-Z|-C|\
      -p|--package|--exclude|-F|--features|-j|--jobs|--target|\
      --target-dir|-m|--manifest-path|--lockfile-path|--message-format)
        [ "$#" -ge 2 ] || return 1
        case "$2" in ''|-*) return 1 ;; esac
        shift 2 ;;
      --index=?*|--registry=?*|--token=?*|--color=?*|--config=?*|\
      -Z=?*|-C=?*|-p=?*|--package=?*|--exclude=?*|-F=?*|--features=?*|\
      -j=?*|--jobs=?*|--target=?*|--target-dir=?*|-m=?*|\
      --manifest-path=?*|--lockfile-path=?*|--message-format=?*|\
      -j?*|-p?*|-F?*|-m?*|-Z?*) shift ;;
      *) return 1 ;;
    esac
  done
  [ "$rch_packaging_command" = package ] || [ "$rch_packaging_dry_run" = 1 ]
}
find_subcommand() {
  rch_subcommand=
  rch_local_effect=0
  rch_packaging=0
  rch_packaging_globals=1
  case "${1:-}" in +?*) shift ;; esac
  while [ "$#" -gt 0 ]; do
    case "$1" in
      -v|-vv|-vvv|--verbose|-q|--quiet|--locked|--offline|--frozen) shift ;;
      --color|--config|-Z|-C)
        [ "$#" -ge 2 ] || return 0
        case "$2" in ''|-*) rch_packaging_globals=0 ;; esac
        shift 2 ;;
      --color=?*|--config=?*|-Z?*|-C?*) shift ;;
      --) rch_packaging_globals=0; shift; break ;;
      -*) return 0 ;;
      *) break ;;
    esac
  done
  rch_subcommand="${1:-}"
  cargo_needs_local_effect "$@" && rch_local_effect=1
  case "$rch_subcommand" in
    package|publish)
      if [ "$rch_packaging_globals" = 1 ] && package_verification "$@"; then
        rch_packaging=1
      fi ;;
  esac
}
find_subcommand "$@"
rch_shim_build=0
case "$rch_subcommand" in
  build|b|test|t|check|c|clippy|bench|doc|nextest|run|r|zigbuild|xwin) rch_shim_build=1 ;;
  package|publish) rch_shim_build=$rch_packaging ;;
esac
"#,
    ]
    .join("\n")
}
/// Shared argv prefilter for both Cargo entrypoints. It mirrors the shared
/// classifier's single-file and artifact-export exclusions without starting RCH for every Cargo
/// call. Option values and test/program arguments are not routing flags.
/// -Zscript only enables the feature; a .rs manifest/command selects a script.
fn cargo_local_path_routing(command_prefix: &str) -> String {
    format!(
        r#"# RFC 3424 single-file packages have no remotely plannable Cargo.toml.
cargo_needs_local_path() {{
  rch_script_subcommand=0
  rch_export_build=0
  rch_local_path_reason='Cargo single-file Rust packages are not supported remotely'
  case "${{1:-}}" in +?*) shift ;; esac
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --)
        [ "$rch_script_subcommand" = 0 ] || return 1
        shift ;;
      --manifest-path)
        [ "$#" -ge 2 ] || return 1
        case "$2" in *.rs) return 0 ;; esac
        shift 2 ;;
      --manifest-path=*.rs) return 0 ;;
      --artifact-dir|--out-dir|--artifact-dir=*|--out-dir=*)
        if [ "$rch_export_build" = 1 ]; then
          rch_local_path_reason="Cargo ${{1%%=*}} requires a caller-local artifact directory"
          return 0
        fi
        case "$1" in
          *=*) shift ;;
          *) [ "$#" -ge 2 ] || return 1; shift 2 ;;
        esac ;;
      --color|--config|-Z|-C|-p|--package|--exclude|-F|--features|-j|--jobs|\
      --target|--target-dir|--build-dir|--lockfile-path|--message-format|\
      --bin|--example|--test|--bench|--profile|--crate-type|\
      --index|--registry|--token)
        [ "$#" -ge 2 ] || return 1
        shift 2 ;;
      --*) shift ;;
      -?*)
        # Cargo permits -mfile.rs, -m=file.rs, and groups like -vvm file.rs.
        # Stop at a value-taking option: an m inside -F/-p/-Z values is data.
        rch_script_flags=${{1#-}}
        while :; do
          case "$rch_script_flags" in
            [qvrnlhV]*) rch_script_flags=${{rch_script_flags#?}} ;;
            m)
              [ "$#" -ge 2 ] || return 1
              case "$2" in *.rs) return 0 ;; esac
              shift
              break ;;
            m*.rs) return 0 ;;
            Z|C|p|F|j|o|E|P)
              [ "$#" -ge 2 ] || return 1
              shift
              break ;;
            *) break ;;
          esac
        done
        shift ;;
      -*|+*) shift ;;
      *)
        if [ "$rch_script_subcommand" = 0 ]; then
          case "$1" in
            *.rs) return 0 ;;
            build|b|zigbuild) rch_export_build=1 ;;
            xwin) [ "${{2:-}}" = build ] && rch_export_build=1 ;;
          esac
          rch_script_subcommand=1
        fi
        shift ;;
    esac
  done
  return 1
}}
if cargo_needs_local_path {command_prefix}"$@"; then
  # The installation's default remote policy applies only to supported builds.
  # A caller's explicit remote-only request still forbids local compilation.
  case "${{RCH_REQUIRE_REMOTE:-}}" in
    ""|0|false|FALSE|no|NO|off|OFF) exec_local "$@" ;;
    *)
      echo "rch shim: $rch_local_path_reason; refusing local execution while RCH_REQUIRE_REMOTE is enabled" >&2
      exit 1 ;;
  esac
fi
"#
    )
}

/// Shell prefilter shared by the Cargo and direct Clippy shims. It sees
/// expanded argv starting at the subcommand. The shims use the caller's
/// remote-only setting here, before installing their default for builds.
const CARGO_LOCAL_EFFECT: &str = r#"cargo_needs_local_effect() {
  case "${1:-}" in
    clippy) rch_effect_option=--fix ;;
    xwin)
      [ "${2:-}" = clippy ] || return 1
      shift
      rch_effect_option=--fix ;;
    doc|rustdoc) rch_effect_option=--open ;;
    *) return 1 ;;
  esac
  shift
  for rch_effect_arg in "$@"; do
    case "$rch_effect_arg" in
      --) break ;;
      "$rch_effect_option")
        case "${RCH_REQUIRE_REMOTE:-}" in
          ""|0|false|FALSE|no|NO|off|OFF) return 0 ;;
          *)
            echo "rch shim: $rch_effect_option requires local execution, but RCH_REQUIRE_REMOTE is enabled" >&2
            exit 1 ;;
        esac ;;
    esac
  done
  return 1
}"#;

/// Render the `cargo-clippy` shim.
///
/// The `cargo` shim alone does not catch `cargo clippy`: build scripts, CI and
/// lint gates routinely invoke the `cargo-clippy` BINARY directly, which
/// resolves through `PATH` without ever passing through `cargo`. Those builds
/// then compile locally no matter how correctly `cargo` is shimmed.
///
/// Two entry shapes must be told apart:
///   * `cargo clippy ...` → cargo execs `cargo-clippy clippy ...` (`argv[1]` is
///     the literal subcommand). That outer `cargo` was already intercepted, so
///     re-entering `rch` here would double-offload; pass it straight through.
///   * `cargo-clippy ...` → invoked directly by a script. This is the leak, and
///     it is normalized to `cargo clippy ...` and offloaded.
fn cargo_clippy_shim_body(require_remote: bool) -> String {
    let offload = shim_offload(require_remote, "cargo clippy");
    let policy = shim_refusal_policy(require_remote);
    let script_routing = cargo_local_path_routing("clippy ");
    format!(
        r##"#!/bin/sh
# rch cargo-clippy shim — MANAGED FILE, edit via `rch shim install`.
{marker} {version}
#
# Catches DIRECT `cargo-clippy` invocations (scripts, Makefiles, lint gates)
# that bypass the `cargo` shim entirely by never going through cargo.
REAL="${{RCH_SHIM_REAL_CARGO_CLIPPY:-$HOME/.cargo/bin/cargo-clippy}}"
{policy}
# Cap parallelism on every LOCAL fallback. Local builds never reach rch's slot
# accounting, so nothing else bounds them — and a repo's own .cargo/config.toml
# outranks ~/.cargo/config.toml, so a committed `jobs = -1` (= nproc-1) wins over
# any global default. CARGO_BUILD_JOBS outranks every config file, so setting it
# here is the only reliable cap. An explicitly-set CARGO_BUILD_JOBS always wins;
# tune the default with RCH_LOCAL_MAX_JOBS.
exec_local() {{
  if [ "$rch_shim_owned_bypass" != 1 ] && [ "$rch_shim_requested" = 1 ]; then
    rch_shim_refuse 'local clippy placement conflicts with RCH_REQUIRE_REMOTE'
  fi
  if [ -z "${{CARGO_BUILD_JOBS:-}}" ]; then
    CARGO_BUILD_JOBS="${{RCH_LOCAL_MAX_JOBS:-8}}"
    export CARGO_BUILD_JOBS
  fi
  exec "$REAL" "$@"
}}
if [ "$rch_shim_owned_bypass" = 1 ]; then
  exec_local "$@"
fi
if [ "${{RCH_CARGO_WRAPPER_BYPASS:-}}" = "1" ]; then
  [ "$rch_shim_required" != 1 ] || rch_shim_refuse_bypass
  exec_local "$@"
fi
if [ "${{RCH_SHIM_LOCAL_IDE:-}}" = 1 ]; then
  exec_local "$@"
fi
# Invoked BY cargo as a subcommand (`cargo-clippy clippy ...`): the outer cargo
# already made the offload decision, so never re-enter rch here.
{CARGO_LOCAL_EFFECT}
if [ "${{1:-}}" = "clippy" ]; then
  # Enforce explicit remote-only policy even for the delegated argv form.
  cargo_needs_local_effect "$@"
  exec_local "$@"
fi
{script_routing}
if cargo_needs_local_effect clippy "$@"; then
  # cargo-clippy consumes argv[1] as the Cargo subcommand, including when
  # the executable was invoked directly and needs that word supplied.
  exec_local clippy "$@"
fi
if ! command -v rch >/dev/null 2>&1; then
  [ "$rch_shim_required" != 1 ] || rch_shim_refuse 'rch executable unavailable'
  exec_local "$@"
fi
# Direct invocation — normalize to `cargo clippy` and offload.
{offload}
"##,
        marker = SHIM_MARKER,
        version = SHIM_VERSION,
        offload = offload,
    )
}

/// Render the canonical cargo shim.
///
/// `require_remote` bakes fail-closed (queue, no local fallback after failure)
/// vs. fail-open into the file. An opt-in speed gate may still deliberately
/// place a build locally, unless the caller explicitly requests remote-only.
/// A dispatcher box wants fail-closed; that is the default on install.
fn cargo_shim_body(require_remote: bool) -> String {
    let offload = shim_offload(require_remote, "cargo");
    let policy = shim_refusal_policy(require_remote);
    let classifier = cargo_shim_classifier();
    let script_routing = cargo_local_path_routing("");
    format!(
        r##"#!/bin/sh
# rch cargo shim — MANAGED FILE, edit via `rch shim install`.
{marker} {version}
#
# Harness-agnostic build offload: any agent (codex/scripts/CI, not only Claude
# Code) that runs `cargo build|test|check|...` is routed through `rch exec` to
# the worker fleet instead of compiling locally on this box. See `rch shim`.
# Every LOCAL path (RCH_SHIM_LOCAL_IDE=1, wrapper bypass, IDE diagnostics, the
# catch-all arm) must exec a WORKING real cargo. On hosts where the active
# toolchain's cargo was renamed to `cargo-rch-real` (rch toolchain wrapping, or
# a rustup update over it), the rustup proxy at ~/.cargo/bin/cargo can no
# longer dispatch — rustup answers "the 'cargo' binary ... is not applicable
# to the '<toolchain>' toolchain" — so a single hardcoded fallback dies exactly
# when the escape hatch is needed most. The real cargo is resolved in tiers,
# first executable wins:
#   1. $RCH_REAL_CARGO       explicit operator override;
#   2. $RCH_SHIM_REAL_CARGO  set by the rch toolchain wrapper (preserves the
#                            caller's toolchain identity through the handoff);
#   3. <active-toolchain>/bin/cargo-rch-real, the active toolchain discovered
#                            via `rustc --print sysroot` (honors RUSTUP_TOOLCHAIN
#                            and rust-toolchain.toml, i.e. the toolchain this
#                            build would actually use);
#   4. $HOME/.cargo/bin/cargo — the stock rustup proxy, correct wherever rch
#                            never renamed anything.
{policy}
{classifier}
resolve_real() {{
  if [ -n "${{RCH_REAL_CARGO:-}}" ] && [ -x "$RCH_REAL_CARGO" ]; then
    REAL="$RCH_REAL_CARGO"
    return 0
  fi
  if [ -n "${{RCH_SHIM_REAL_CARGO:-}}" ] && [ -x "$RCH_SHIM_REAL_CARGO" ]; then
    REAL="$RCH_SHIM_REAL_CARGO"
    return 0
  fi
  if command -v rustc >/dev/null 2>&1; then
    sysroot=$(rustc --print sysroot 2>/dev/null)
    if [ -n "$sysroot" ] && [ -x "$sysroot/bin/cargo-rch-real" ]; then
      REAL="$sysroot/bin/cargo-rch-real"
      return 0
    fi
  fi
  if [ -x "$HOME/.cargo/bin/cargo" ]; then
    REAL="$HOME/.cargo/bin/cargo"
    return 0
  fi
  echo "rch shim: no working real cargo found for local execution" >&2
  echo "  tried: \$RCH_REAL_CARGO, \$RCH_SHIM_REAL_CARGO, <active toolchain>/bin/cargo-rch-real, \$HOME/.cargo/bin/cargo" >&2
  echo "  fix: set RCH_REAL_CARGO=/path/to/real/cargo (e.g. \$HOME/.rustup/toolchains/<tc>/bin/cargo-rch-real)" >&2
  echo "       or restore the stock layout with: rch shim uninstall" >&2
  exit 127
}}
# Cap parallelism on every LOCAL fallback. Local builds never reach rch's slot
# accounting, so nothing else bounds them — and a repo's own .cargo/config.toml
# outranks ~/.cargo/config.toml, so a committed `jobs = -1` (= nproc-1) wins over
# any global default. CARGO_BUILD_JOBS outranks every config file, so setting it
# here is the only reliable cap. An explicitly-set CARGO_BUILD_JOBS always wins;
# tune the default with RCH_LOCAL_MAX_JOBS.
exec_local() {{
  case "$rch_subcommand" in
    test|t|nextest|bench)
      if [ "$rch_shim_owned_bypass" != 1 ] && [ "$rch_shim_build" = 1 ] && [ "$rch_shim_required" = 1 ]; then
        rch_shim_refuse 'test command requires remote execution'
      fi ;;
  esac
  if [ "$rch_shim_owned_bypass" != 1 ] && [ "$rch_shim_build" = 1 ] && [ "$rch_shim_requested" = 1 ]; then
    rch_shim_refuse 'local Cargo placement conflicts with RCH_REQUIRE_REMOTE'
  fi
  if [ -z "${{CARGO_BUILD_JOBS:-}}" ]; then
    CARGO_BUILD_JOBS="${{RCH_LOCAL_MAX_JOBS:-8}}"
    export CARGO_BUILD_JOBS
  fi
  # +toolchain is rustup syntax, not a real Cargo subcommand. The command-line
  # selection outranks the ambient toolchain and any inherited handoff path.
  # Re-enter rustup with the selected installation and an explicit loop break:
  # its cargo may itself be an RCH toolchain wrapper.
  case "${{1:-}}" in
    +*)
      selected_toolchain="${{1#+}}"
      shift
      if [ -z "$selected_toolchain" ]; then
        echo "rch shim: an empty +toolchain selector cannot select Cargo" >&2
        exit 2
      fi
      if ! command -v rustup >/dev/null 2>&1; then
        echo "rch shim: rustup is required for the selected +$selected_toolchain; refusing to use another Cargo" >&2
        exit 127
      fi
      RCH_CARGO_WRAPPER_BYPASS=1
      RCH_CARGO_WRAPPER_ORIGIN=rch
      export RCH_CARGO_WRAPPER_BYPASS RCH_CARGO_WRAPPER_ORIGIN
      exec rustup run "$selected_toolchain" cargo "$@" ;;
  esac
  resolve_real
  # A renamed toolchain cargo runs with its own bin dir FIRST on PATH, or the
  # build's rustc/clippy-driver resolve through the rustup proxy's default
  # toolchain instead of the one being built with (breaks -Z flags in a repo's
  # .cargo/config.toml when default != requested toolchain).
  case "$REAL" in
    */cargo-rch-real)
      PATH="${{REAL%/*}}:$PATH"
      export PATH
      ;;
  esac
  exec "$REAL" "$@"
}}
# Trusted worker/re-exec loop-break; explicit remote policy is enforced before
# any other local build path. Ordinary non-build queries remain available.
if [ "$rch_shim_owned_bypass" = 1 ]; then
  exec_local "$@"
fi
if [ "${{RCH_CARGO_WRAPPER_BYPASS:-}}" = "1" ]; then
  [ "$rch_shim_required" != 1 ] || rch_shim_refuse_bypass
  exec_local "$@"
fi
# This operator hint may override the install default, not an explicit request.
{script_routing}
[ "$rch_local_effect" = 1 ] && exec_local "$@"
if [ "${{RCH_SHIM_LOCAL_IDE:-}}" = "1" ]; then
  exec_local "$@"
fi
if ! command -v rch >/dev/null 2>&1; then
  if [ "$rch_shim_build" = 1 ] && [ "$rch_shim_required" = 1 ]; then
    rch_shim_refuse 'rch executable unavailable'
  fi
  exec_local "$@"
fi
# `cargo clippy` runs as: set RUSTC_WORKSPACE_WRAPPER=clippy-driver, then exec an
# inner `cargo check`. Offloading that INNER cargo would drop the wrapper and
# silently return plain check results instead of lints, so it stays local — the
# OUTER `cargo clippy` is the invocation that offloads. Same for any other
# caller-chosen rustc wrapper.
if [ -n "${{RUSTC_WORKSPACE_WRAPPER:-}}" ]; then
  exec_local "$@"
fi
# rust-analyzer must stay local (streaming JSON + local state). It is identified
# by its distinctive rendered-ansi/short diagnostic formats. A PLAIN
# `--message-format=json` is what scripts, CI and build tooling pass, and those
# must still offload — treating every --message-format as an IDE was the bug
# that silently kept script-driven builds on the dev box.
format_value=0
for a in "$@"; do
  if [ "$format_value" = "1" ]; then
    case "$a" in
      json-diagnostic-rendered-ansi*|json-diagnostic-short*) exec_local "$@" ;;
    esac
    format_value=0
    continue
  fi
  case "$a" in
    --) break ;;
    --message-format) format_value=1 ;;
    --message-format=json-diagnostic-rendered-ansi*|--message-format=json-diagnostic-short*)
      exec_local "$@" ;;
  esac
done
# A build that names no manifest, run where neither the working directory nor
# any ancestor holds a Cargo.toml, can only end in cargo's "could not find
# `Cargo.toml`". Let the real cargo say that at once, instead of reserving a
# worker for a retryable RCH-E415 about a manifest that does not exist
# (bd-y6jtw). Anything that can point cargo elsewhere (a manifest path, -C, any
# -Z flag) keeps the RCH route, and argv after `--` belongs to the program.
manifest_unreachable() {{
  for a in "$@"; do
    case "$a" in
      --) break ;;
      --manifest-path|--manifest-path=*|-m|-m?*|-C|-C?*|-Z|-Z?*) return 1 ;;
    esac
  done
  rch_manifest_dir=$(pwd -P 2>/dev/null) || return 1
  while [ -n "$rch_manifest_dir" ]; do
    [ -e "$rch_manifest_dir/Cargo.toml" ] && return 1
    [ "$rch_manifest_dir" = / ] && return 0
    rch_manifest_dir=${{rch_manifest_dir%/*}}
    [ -n "$rch_manifest_dir" ] || rch_manifest_dir=/
  done
  return 1
}}
case "$rch_subcommand" in
  test|t|nextest|bench)
    {offload} ;;
  build|b|check|c|clippy|doc|run|r|zigbuild|xwin)
    manifest_unreachable "$@" && exec_local "$@"
    {offload} ;;
  package|publish)
    [ "$rch_packaging" = 1 ] || exec_local "$@"
    manifest_unreachable "$@" && exec_local "$@"
    {offload} ;;
  *)
    exec_local "$@" ;;
esac
"##,
        marker = SHIM_MARKER,
        version = SHIM_VERSION,
        offload = offload,
    )
}

/// Generic frontends deliberately share the CLI's verification classifier rather
/// than carrying a second shell approximation of package-manager semantics.
pub const GENERIC_TOOLS: &[&str] = &[
    "rtk",
    "go",
    "swift",
    "npm",
    "pnpm",
    "bun",
    "pytest",
    "python",
    "python3",
    "node",
    "make",
    "npx",
    "bunx",
    "vitest",
    "jest",
    "tsc",
    "eslint",
    "prettier",
    "playwright",
    "vite",
];
const GENERIC_SHIM_VERSION: &str = "4";
const USER_TOOL_WRAP_VERSION: &str = "2";
const USER_TOOL_WRAP_MARKER: &str = "# rch-user-tool-wrap-version:";

/// Whether installed execution-layer frontends actually resolve on this PATH.
/// A retired hook is not evidence of routing, nor is an installed but shadowed shim.
pub fn has_active_execution_shims() -> bool {
    execution_routing_status().ready
}

/// Render a PATH frontend. The real executable is passed out-of-band, keeping
/// original argument boundaries (including non-UTF8 bytes) intact. The dispatcher
/// owns classification, local guard policy, and the verification execution path.
pub fn generic_shim_content(tool: &str) -> Result<String> {
    anyhow::ensure!(
        GENERIC_TOOLS.contains(&tool),
        "unsupported shim tool: {tool}"
    );
    Ok(format!(
        r##"#!/bin/sh
# rch generic {tool} shim — MANAGED FILE, edit via `rch shim install --tools`.
{marker} generic-{version}
# Never invoke predecessor remote-test wrappers, including copies/symlinks in
# otherwise ordinary PATH directories. Do not reconstruct argv or retry an exit.
resolve_real() {{
  if [ -n "${{RCH_SHIM_REAL_TOOL:-}}" ] && [ -f "$RCH_SHIM_REAL_TOOL" ] && [ -x "$RCH_SHIM_REAL_TOOL" ] \
     && ! [ "$RCH_SHIM_REAL_TOOL" -ef "$0" ]; then
    if ! command -p head -c 8192 "$RCH_SHIM_REAL_TOOL" | LC_ALL=C command -p grep -aEq '^# (rch-shim-version: [^[:space:]]+|rch-user-tool-wrap-version: [^[:space:]]+|Generic PATH shim for direct shell/CI entry points\.  The installer creates|PATH shim for direct shell/CI Go entry points\.  Install this file as `go`)$'; then
      REAL=$RCH_SHIM_REAL_TOOL
      return 0
    fi
  fi
  remaining=${{PATH:-}}
  while :; do
    entry=${{remaining%%:*}}
    case "$remaining" in *:*) remaining=${{remaining#*:}}; last=0 ;; *) last=1 ;; esac
    [ -n "$entry" ] || entry=.
    directory=$(CDPATH= cd -- "$entry" 2>/dev/null && pwd -P) || directory=
    case "$directory/" in
      */.rch/shims/|*/remote-test/shims/|*/remote_test/shims/|*/remote-test-shims/|*/remote_test_shims/|*/remote-test-tool-bin/|*/remote-test-go-bin/) directory= ;;
    esac
    if [ -n "$directory" ] && [ -f "$directory/.{tool}.rch-real" ] && [ -x "$directory/.{tool}.rch-real" ]; then
      REAL="$directory/.{tool}.rch-real"
      return 0
    fi
    case "$entry" in
      /*) candidate="$entry/{tool}" ;;
      *) candidate="$(pwd -P)/$entry/{tool}" ;;
    esac
    if [ -n "$directory" ] && [ -f "$candidate" ] && [ -x "$candidate" ] \
       && ! [ "$candidate" -ef "$0" ]; then
      resolved=$(command -p readlink -f "$candidate" 2>/dev/null) || resolved=$candidate
      case "$resolved" in
        */.rch/shims/*|*/remote-test/shims/*|*/remote_test/shims/*|*/remote-test-shims/*|*/remote_test_shims/*|*/remote-test-tool-bin/*|*/remote-test-go-bin/*|*/remote-test-tool-shim|*/remote-test-go)
          [ "$last" = 0 ] && continue
          break ;;
      esac
      # Match ownership/header lines, never incidental mentions in a real tool's
      # comments or data (e.g. TMPDIR under remote-test-local-fallback). These two
      # legacy headers identify copies of the shipped generic and Go wrappers.
      if ! command -p head -c 8192 "$candidate" | LC_ALL=C command -p grep -aEq '^# (rch-shim-version: [^[:space:]]+|rch-user-tool-wrap-version: [^[:space:]]+|Generic PATH shim for direct shell/CI entry points\.  The installer creates|PATH shim for direct shell/CI Go entry points\.  Install this file as `go`)$'; then
        REAL=$candidate
        return 0
      fi
    fi
    [ "$last" = 0 ] || break
  done
  printf '%s\n' 'rch shim: no real {tool} executable found outside managed/legacy shim paths' >&2
  exit 127
}}
"##,
        marker = SHIM_MARKER,
        version = GENERIC_SHIM_VERSION,
    ) + &format!(
        r##"
# A bypass is scoped to RCH's execution/fallback, not ordinary python/node
# launchers: children of those launchers must still reach the dispatcher.
if [ "${{RCH_SHIM_BYPASS:-}}" = 1 ]; then
  resolve_real
  exec "$REAL" "$@"
fi
if ! command -v rch >/dev/null 2>&1; then
  printf '%s\n' 'rch shim: RCH is unavailable; cannot classify or guard local execution (explicit override: RCH_SHIM_BYPASS=1)' >&2
  exit 127
fi
RCH_SHIM_INVOKED_AS=$0
export RCH_SHIM_INVOKED_AS
exec rch shim dispatch --tool {tool} -- "$@"
"##
    ))
}

/// Validate every destination before writing any, including dangling symlinks.
/// A generic install never modifies Cargo, rustup, shell rc files, or PATH.
fn install_tools_in(tools: &[String], dry_run: bool, directory: &Path) -> Result<Vec<PathBuf>> {
    let mut planned = Vec::new();
    for tool in tools {
        let content = generic_shim_content(tool)?;
        let path = directory.join(tool);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                let owned = metadata.is_file()
                    && std::fs::read_to_string(&path).is_ok_and(|existing| {
                        existing.lines().nth(1) == content.lines().nth(1)
                            && existing.lines().any(|line| line.starts_with(SHIM_MARKER))
                    });
                anyhow::ensure!(
                    owned,
                    "refusing to overwrite unowned shim path {}",
                    path.display()
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
        }
        planned.push((path, content));
    }
    if !dry_run {
        for (path, content) in &planned {
            atomic_write(path, content.as_bytes())
                .with_context(|| format!("write generic shim {}", path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
            }
        }
    }
    Ok(planned.into_iter().map(|(path, _)| path).collect())
}

fn user_tool_wrap_body(tool: &str) -> String {
    format!(
        r##"#!/bin/sh
# rch user tool wrapper — MANAGED FILE, restore via `rch shim uninstall`.
{marker} {version}
SELF_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
REAL="$SELF_DIR/.{tool}.rch-real"
SHIM="$HOME/.rch/shims/{tool}"
if [ ! -f "$SHIM" ] || [ ! -x "$SHIM" ]; then
  printf '%s\n' 'rch shim: canonical {tool} frontend unavailable; refusing unclassified local execution' >&2
  exit 103
fi
if [ "${{RCH_SHIM_BYPASS:-}}" = 1 ]; then
  exec "$REAL" "$@"
fi
RCH_SHIM_REAL_TOOL="$REAL"
export RCH_SHIM_REAL_TOOL
exec "$SHIM" "$@"
"##,
        marker = USER_TOOL_WRAP_MARKER,
        version = USER_TOOL_WRAP_VERSION,
    )
}

fn user_tool_wrap_version(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 8 * 1024 {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    content.lines().find_map(|line| {
        line.trim()
            .strip_prefix(USER_TOOL_WRAP_MARKER)
            .map(|v| v.trim().to_string())
    })
}

/// Wrap one user-owned executable or symlink (such as `~/.local/bin/go`) so
/// direct absolute-path calls and shadowing PATH entries route through RCH.
#[cfg(unix)]
pub fn wrap_user_tool_binary_at(tool: &str, target: &Path, dry_run: bool) -> Result<bool> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    anyhow::ensure!(
        GENERIC_TOOLS.contains(&tool),
        "unsupported shim tool: {tool}"
    );
    let dir = target
        .parent()
        .context("user tool path has no parent directory")?;
    let real_backup = dir.join(format!(".{tool}.rch-real"));

    if let Some(version) = user_tool_wrap_version(target) {
        anyhow::ensure!(
            std::fs::symlink_metadata(&real_backup).is_ok(),
            "{} is an RCH wrapper but backup {} is missing",
            target.display(),
            real_backup.display()
        );
        if version == USER_TOOL_WRAP_VERSION {
            return Ok(false);
        }
        if !dry_run {
            atomic_write(target, user_tool_wrap_body(tool).as_bytes())?;
            std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o755))?;
        }
        return Ok(true);
    }

    let meta = std::fs::symlink_metadata(target)
        .with_context(|| format!("inspect user tool {}", target.display()))?;
    if file_has_managed_shim_header(target) {
        return Ok(false);
    }
    if dry_run {
        return Ok(true);
    }

    if std::fs::symlink_metadata(&real_backup).is_ok() {
        std::fs::remove_file(&real_backup)
            .with_context(|| format!("remove stale backup {}", real_backup.display()))?;
    }

    if meta.file_type().is_symlink() {
        let link_dest = std::fs::read_link(target)
            .with_context(|| format!("read symlink {}", target.display()))?;
        symlink(&link_dest, &real_backup)
            .with_context(|| format!("backup symlink {}", real_backup.display()))?;
    } else if meta.is_file() {
        std::fs::hard_link(target, &real_backup).with_context(|| {
            format!("hardlink {} -> {}", target.display(), real_backup.display())
        })?;
        if user_tool_wrap_version(&real_backup).is_some() {
            let _ = std::fs::remove_file(&real_backup);
            anyhow::bail!("concurrent user tool wrap detected at {}", target.display());
        }
    } else {
        anyhow::bail!("refusing to wrap non-regular path {}", target.display());
    }

    if let Err(err) = atomic_write(target, user_tool_wrap_body(tool).as_bytes()) {
        let _ = std::fs::remove_file(&real_backup);
        return Err(err).with_context(|| format!("write wrapper {}", target.display()));
    }
    std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o755))?;
    Ok(true)
}

#[cfg(not(unix))]
pub fn wrap_user_tool_binary_at(_tool: &str, _target: &Path, _dry_run: bool) -> Result<bool> {
    anyhow::bail!("user binary wrapping is only supported on Unix")
}

/// Restore a wrapped user tool binary/symlink from its sibling `.<tool>.rch-real`.
pub fn unwrap_user_tool_binary_at(tool: &str, target: &Path) -> Result<bool> {
    if user_tool_wrap_version(target).is_none() {
        return Ok(false);
    }
    let dir = target
        .parent()
        .context("user tool path has no parent directory")?;
    let real_backup = dir.join(format!(".{tool}.rch-real"));
    anyhow::ensure!(
        std::fs::symlink_metadata(&real_backup).is_ok(),
        "refusing to unwrap {}: backup {} is missing",
        target.display(),
        real_backup.display()
    );
    std::fs::rename(&real_backup, target)
        .with_context(|| format!("restore {}", target.display()))?;
    Ok(true)
}

fn candidate_user_bin_dirs(home: &Path, path_var: &std::ffi::OsStr) -> Vec<PathBuf> {
    let Ok(canon_home) = home.canonicalize() else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in std::env::split_paths(path_var) {
        if entry.as_os_str().is_empty() {
            continue;
        }
        let Ok(canon) = entry.canonicalize() else {
            continue;
        };
        if !canon.starts_with(&canon_home)
            || is_managed_or_legacy_shim_path(&canon)
            || canon.to_string_lossy().contains("/.rustup/toolchains/")
        {
            continue;
        }
        if !dirs.contains(&canon) {
            dirs.push(canon);
        }
    }
    for common in [".local/bin", ".local/go/bin", "go/bin", ".bun/bin"] {
        if let Ok(canon) = home.join(common).canonicalize()
            && !is_managed_or_legacy_shim_path(&canon)
            && !dirs.contains(&canon)
        {
            dirs.push(canon);
        }
    }
    dirs
}

fn write_managed_rch_env_file() -> Result<PathBuf> {
    let home = dirs::home_dir().context("Could not determine home directory")?;
    let env_path = home.join(".rch").join("env");
    if let Some(parent) = env_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = format!(
        "# Managed by `rch shim install` — ensures ~/.rch/shims precedes shadowing PATH entries.\n{}",
        activation_script("sh")?
    );
    atomic_write(&env_path, body.as_bytes())?;
    Ok(env_path)
}

/// Install selected generic tools and optionally wrap shadowing user-owned
/// binaries/symlinks under `$HOME` (such as `~/.local/bin/go`).
pub fn install_tools_with_options(
    tools: &[String],
    wrap_user_bins: bool,
    dry_run: bool,
    ctx: &OutputContext,
) -> Result<()> {
    if !dry_run
        && let Ok(config) = crate::config::load_config()
        && config.general.role == rch_common::BoxRole::Worker
    {
        anyhow::bail!("refusing to install generic shims on a worker");
    }
    let mut expanded = Vec::new();
    for tool in tools {
        if tool == "all" {
            expanded.extend(GENERIC_TOOLS.iter().map(|name| (*name).to_owned()));
        } else {
            expanded.push(tool.clone());
        }
    }
    expanded.sort();
    expanded.dedup();
    let tools = &expanded;
    let paths = install_tools_in(tools, dry_run, &shim_dir()?)?;
    let mut wrapped_user_bins = Vec::new();
    if wrap_user_bins && let Some(home) = dirs::home_dir() {
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        for dir in candidate_user_bin_dirs(&home, &path_var) {
            for tool in tools {
                let candidate = dir.join(tool);
                if std::fs::symlink_metadata(&candidate).is_ok()
                    && which::which(&candidate).is_ok()
                    && wrap_user_tool_binary_at(tool, &candidate, dry_run)?
                {
                    wrapped_user_bins.push(candidate);
                }
            }
        }
    }
    if !dry_run {
        let _ = write_managed_rch_env_file();
    }
    if ctx.is_json() {
        ctx.json(&serde_json::json!({
            "dry_run": dry_run,
            "tools": tools,
            "paths": paths,
            "wrapped_user_bins": wrapped_user_bins,
        }))?;
    } else {
        for path in paths {
            println!(
                "{} {}",
                if dry_run {
                    "Would install"
                } else {
                    "Installed"
                },
                path.display()
            );
        }
        for wrapped in wrapped_user_bins {
            println!(
                "{} user binary wrapper {}",
                if dry_run { "Would wrap" } else { "Wrapped" },
                wrapped.display()
            );
        }
    }
    Ok(())
}

/// Print-only activation for an operator to evaluate explicitly. No installation,
/// shell configuration writes, or process-global environment changes occur here.
pub fn activation_script(shell: &str) -> Result<String> {
    const POSIX_PREPEND_FN: &str = r#"_rch_prepend_shims() {
  _rch_shim_dir="$HOME/.rch/shims"
  _rch_rest="${PATH:-}"
  _rch_new="$_rch_shim_dir"
  while [ -n "$_rch_rest" ]; do
    case "$_rch_rest" in
      *:*) _rch_entry="${_rch_rest%%:*}"; _rch_rest="${_rch_rest#*:}" ;;
      *) _rch_entry="$_rch_rest"; _rch_rest="" ;;
    esac
    if [ -n "$_rch_entry" ] && [ "$_rch_entry" != "$_rch_shim_dir" ] && [ "$_rch_entry" != "$_rch_shim_dir/" ]; then
      _rch_new="$_rch_new:$_rch_entry"
    fi
  done
  PATH="$_rch_new"
  export PATH
  unset _rch_shim_dir _rch_rest _rch_new _rch_entry
  hash -r 2>/dev/null || :
}
_rch_prepend_shims
"#;
    match shell {
        "sh" => Ok(POSIX_PREPEND_FN.to_owned()),
        "bash" => Ok(format!(
            r#"if [ "${{_rch_bash_activation_active:-}}" != 1 ]; then
  _rch_saved_path=$(declare -p PATH 2>/dev/null) || _rch_saved_path=
  _rch_saved_prompt=$(declare -p PROMPT_COMMAND 2>/dev/null) || _rch_saved_prompt=
  _rch_saved_bash_env=$(declare -p BASH_ENV 2>/dev/null) || _rch_saved_bash_env=
  _rch_saved_prepend=$(declare -f _rch_prepend_shims 2>/dev/null) || _rch_saved_prepend=
  _rch_bash_activation_active=1
  {POSIX_PREPEND_FN}
  case "$_rch_saved_prompt" in
    "declare -"*a*" "*) PROMPT_COMMAND=(_rch_prepend_shims "${{PROMPT_COMMAND[@]}}") ;;
    *) PROMPT_COMMAND="_rch_prepend_shims${{PROMPT_COMMAND:+; $PROMPT_COMMAND}}" ;;
  esac
  if [ -z "${{BASH_ENV:-}}" ] && [ -f "$HOME/.rch/env" ]; then
    BASH_ENV="$HOME/.rch/env"
    export BASH_ENV
  fi
  rch_deactivate() {{
    unset PATH PROMPT_COMMAND BASH_ENV
    for _rch_saved in "$_rch_saved_path" "$_rch_saved_prompt" "$_rch_saved_bash_env"; do
      [ -n "$_rch_saved" ] || continue
      if [ "${{BASH_VERSINFO[0]:-0}}" -gt 4 ] || {{ [ "${{BASH_VERSINFO[0]:-0}}" -eq 4 ] && [ "${{BASH_VERSINFO[1]:-0}}" -ge 2 ]; }}; then
        eval "${{_rch_saved/declare /declare -g }}"
      else
        _rch_flags="${{_rch_saved#declare }}"
        _rch_flags="${{_rch_flags%% *}}"
        _rch_assign="${{_rch_saved#declare * }}"
        case "$_rch_flags" in
          *a*)
            case "${{_rch_assign#*=}}" in
              \'*) eval "_rch_arr_lit=${{_rch_assign#*=}}"; eval "${{_rch_assign%%=*}}=$_rch_arr_lit" ;;
              *) eval "$_rch_assign" ;;
            esac
            ;;
          *) eval "$_rch_assign" ;;
        esac
        case "$_rch_flags" in *x*) export "${{_rch_assign%%=*}}" ;; esac
      fi
    done
    unset _rch_saved _rch_flags _rch_assign _rch_arr_lit
    unset -f _rch_prepend_shims
    [ -z "$_rch_saved_prepend" ] || eval "$_rch_saved_prepend"
    unset _rch_saved_path _rch_saved_prompt _rch_saved_bash_env _rch_saved_prepend _rch_bash_activation_active
    hash -r 2>/dev/null || :
    unset -f rch_deactivate
  }}
else
  _rch_prepend_shims
fi
"#
        )),
        "zsh" => Ok(format!(
            "{POSIX_PREPEND_FN}typeset -ga precmd_functions\ncase \" ${{precmd_functions[*]:-}} \" in\n  *\" _rch_prepend_shims \"*) ;;\n  *) precmd_functions=(_rch_prepend_shims ${{precmd_functions[@]:-}}) ;;\nesac\nrehash 2>/dev/null || :\n"
        )),
        "fish" => Ok("set -gx PATH \"$HOME/.rch/shims\" $PATH\n".to_owned()),
        _ => anyhow::bail!("unsupported activation shell {shell:?}; use sh, bash, zsh, or fish"),
    }
}

/// Read the `SHIM_VERSION` recorded in an installed shim, if it is rch-managed.
fn installed_shim_version(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    content.lines().find_map(|line| {
        line.trim()
            .strip_prefix(SHIM_MARKER)
            .map(|v| v.trim().to_string())
    })
}

/// How `cargo` actually resolves on this box right now.
///
/// Comparing raw `PATH` order against `shim_dir` is not sufficient: installers
/// (and rch's own docs) legitimately place a *delegating* `cargo` earlier on
/// `PATH` — a tiny script whose only job is to `exec` the canonical shim. That
/// still intercepts, so reporting "not intercepted" for it is a false alarm
/// that sends operators off reordering `PATH` for no reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Interception {
    /// `PATH` resolves straight to the rch shim.
    Direct,
    /// `PATH` resolves to a wrapper that delegates to the rch shim.
    Delegated,
    /// `PATH` resolves to a real cargo binary — builds run locally.
    None,
}

impl Interception {
    fn intercepts(self) -> bool {
        matches!(self, Self::Direct | Self::Delegated)
    }
}

fn delegates_to_tool_shim(path: &Path, tool: &str, target_executable: bool) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if meta.len() > 8 * 1024 {
        return false;
    }
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    let needle = format!(".rch/shims/{tool}");
    (target_executable && content.contains(&needle))
        || content.contains(SHIM_MARKER)
        || (target_executable && content.contains(USER_TOOL_WRAP_MARKER))
}

/// True if `path` is a small text file that hands off to the rch shim.
fn delegates_to_shim(path: &Path, target_executable: bool) -> bool {
    delegates_to_tool_shim(path, "cargo", target_executable)
}

fn tool_interception_in(
    tool: &str,
    path: &std::ffi::OsStr,
    shim: &Path,
    cwd: &Path,
) -> (Interception, Option<PathBuf>) {
    if !cwd.is_absolute() {
        return (Interception::None, None);
    }
    let Ok(shim) = cwd.join(shim).canonicalize() else {
        return (Interception::None, None);
    };
    let shim_executable = which::which(&shim).is_ok();
    for entry in std::env::split_paths(path) {
        let candidate = cwd.join(entry).join(tool);
        let Ok(candidate) = which::which(candidate) else {
            continue;
        };
        if candidate.canonicalize().ok().as_ref() == Some(&shim) {
            return (Interception::Direct, None);
        }
        if delegates_to_tool_shim(&candidate, tool, shim_executable) {
            return (Interception::Delegated, None);
        }
        return (Interception::None, Some(candidate));
    }
    (Interception::None, None)
}

fn tool_interception(tool: &str, shim: &Path) -> (Interception, Option<PathBuf>) {
    let Some(path) = std::env::var_os("PATH") else {
        return (Interception::None, None);
    };
    let Ok(cwd) = std::env::current_dir() else {
        return (Interception::None, None);
    };
    tool_interception_in(tool, &path, shim, &cwd)
}

/// Resolve the first `cargo` on this process's `PATH` and classify it.
fn cargo_interception(shim: &Path) -> Interception {
    let Some(path) = std::env::var_os("PATH") else {
        return Interception::None;
    };
    let Ok(cwd) = std::env::current_dir() else {
        return Interception::None;
    };
    cargo_interception_in(&path, shim, &cwd)
}

/// Resolve external commands with an explicit PATH and absolute working
/// directory, without changing process-global environment or cwd. Normalize
/// candidates before using `which` so a literal `~` in PATH stays literal.
fn cargo_interception_in(path: &std::ffi::OsStr, shim: &Path, cwd: &Path) -> Interception {
    let _ = delegates_to_shim;
    tool_interception_in("cargo", path, shim, cwd).0
}

// ---------------------------------------------------------------------------
// Toolchain wrapping
//
// The PATH shim only catches PATH lookups. Scripts, Makefiles, build drivers
// and agents routinely invoke `~/.rustup/toolchains/<tc>/bin/cargo` by ABSOLUTE
// path (rustup's own `cargo +nightly ...` re-exec does too), which bypasses
// PATH entirely. Wrapping the toolchain binary itself is the one layer an
// absolute-path call cannot dodge, so `shim install` does it too.
//
// Mechanism, per toolchain:
//   cargo           -> wrapper script (delegates to the canonical shim)
//   cargo-rch-real  -> the original binary, preserved by hardlinking it first
// Linking (rather than moving) the original means `cargo` never stops existing
// for even an instant, copies no bytes, and leaves the code signature intact.
// The swap-in is an atomic rename, so a concurrent exec sees either the old or
// the new file, never a missing one. (After the rename the two names no longer
// share a link count: `cargo` is the new wrapper inode and `cargo-rch-real` is
// the sole remaining name for the original inode — which is the point.)
// ---------------------------------------------------------------------------

/// Bumped whenever the toolchain wrapper body changes.
///
/// Version `1` is also what the predecessor `wrap_toolchain_cargo.sh` emitted,
/// and hosts wrapped by that script are already in the field. The two bodies are
/// behaviourally identical (same bypass check, same shim handoff, same
/// `RCH_SHIM_REAL_CARGO` export) and differ only in a comment, so they
/// legitimately share a version and `install` leaves them alone. Bump this the
/// moment the body changes semantically, which will also converge those hosts.
///
/// `3` prepends the toolchain's own bin dir to PATH in the wrapper's local
/// fallback, so a bypassed build resolves rustc/clippy-driver from THAT
/// toolchain instead of the rustup proxy's default — mirroring the tiered
/// resolution of shim v4 (same 2026-08-30 nightly-renamed-cargo incident).
/// `4` refuses known builds when the canonical frontend is missing, unless
/// explicitly opted out, and lets an intact frontend own its install policy.
///
/// `5` requires `RCH_CARGO_WRAPPER_ORIGIN=rch` on `RCH_CARGO_WRAPPER_BYPASS=1`
/// before bypassing `$SHIM` when `$SHIM` is installed, so a bare caller-set
/// `RCH_CARGO_WRAPPER_BYPASS=1` on an absolute toolchain cargo still passes
/// through `$SHIM`'s `RCH_REQUIRE_REMOTE` gate (bd-h6y17).
const TOOLCHAIN_WRAP_VERSION: &str = "5";

/// Marker identifying an rch-managed toolchain wrapper (vs. the real binary).
const TOOLCHAIN_MARKER: &str = "# rch-toolchain-wrap-version:";

/// Filename the original toolchain cargo is preserved under.
const REAL_CARGO_NAME: &str = "cargo-rch-real";

/// `~/.rustup/toolchains`, honoring `RUSTUP_HOME`.
fn rustup_toolchains_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("RUSTUP_HOME") {
        return Some(PathBuf::from(home).join("toolchains"));
    }
    dirs::home_dir().map(|h| h.join(".rustup").join("toolchains"))
}

/// Every installed toolchain's `bin/cargo`, sorted for stable output.
fn toolchain_cargos() -> Vec<PathBuf> {
    let Some(root) = rustup_toolchains_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path().join("bin").join("cargo"))
        .filter(|p| p.is_file())
        .collect();
    out.sort();
    out
}

/// Render the toolchain wrapper.
///
/// `$0` is the toolchain's own `bin/cargo`, so the wrapper can find its sibling
/// `cargo-rch-real` without hardcoding a toolchain name. Exporting
/// `RCH_SHIM_REAL_CARGO` preserves *toolchain identity* through any local
/// fallback — otherwise rch's fallback would silently build with the rustup
/// default toolchain instead of the one the caller explicitly asked for.
fn toolchain_wrap_body() -> String {
    let policy = shim_refusal_policy(true);
    let classifier = cargo_shim_classifier();
    format!(
        r##"#!/bin/sh
# rch toolchain cargo wrapper — MANAGED FILE, edit via `rch shim install`.
{marker} {version}
#
# Routes ABSOLUTE-path toolchain cargo calls through the canonical rch shim.
# Scripts/Makefiles/agents invoking ~/.rustup/toolchains/<tc>/bin/cargo directly
# bypass PATH; this is the one layer they cannot dodge.
SELF_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
REAL="$SELF_DIR/{real}"
SHIM="$HOME/.rch/shims/cargo"
{policy}
{classifier}
# Same local-parallelism cap as the cargo shim: this path runs the real toolchain
# cargo directly, so it must not inherit an unbounded `-j` from a repo config.
exec_local() {{
  if [ "$rch_shim_owned_bypass" != 1 ] && [ "$rch_shim_build" = 1 ] && [ "$rch_shim_requested" = 1 ]; then
    rch_shim_refuse 'local toolchain placement conflicts with RCH_REQUIRE_REMOTE'
  fi
  if [ -z "${{CARGO_BUILD_JOBS:-}}" ]; then
    CARGO_BUILD_JOBS="${{RCH_LOCAL_MAX_JOBS:-8}}"
    export CARGO_BUILD_JOBS
  fi
  # The real cargo is a toolchain binary: its children (rustc, clippy-driver,
  # rust-lld) must resolve from THIS toolchain's bin, not from whatever the
  # rustup proxy default happens to be — same rule as the shim's local fallback.
  PATH="$SELF_DIR:$PATH"
  export PATH
  exec "$REAL" "$@"
}}
# The intact canonical shim owns the install policy even if rch is unavailable.
# Without that frontend, default to refusal for known builds, not local load.
if [ "$rch_shim_owned_bypass" = 1 ]; then
  exec_local "$@"
fi
if [ ! -x "$SHIM" ]; then
  if [ "${{RCH_CARGO_WRAPPER_BYPASS:-}}" = 1 ] && [ "$rch_shim_required" = 1 ]; then
    rch_shim_refuse_bypass
  fi
  if [ "$rch_shim_build" = 1 ] && [ "$rch_shim_required" = 1 ]; then
    rch_shim_refuse 'canonical Cargo shim unavailable'
  fi
  exec_local "$@"
fi
# Preserve toolchain identity through any local fallback.
RCH_SHIM_REAL_CARGO="$REAL"
export RCH_SHIM_REAL_CARGO
exec "$SHIM" "$@"
"##,
        marker = TOOLCHAIN_MARKER,
        version = TOOLCHAIN_WRAP_VERSION,
        real = REAL_CARGO_NAME,
    )
}

/// Version recorded in an installed toolchain wrapper, if it is rch-managed.
fn toolchain_wrap_version(path: &Path) -> Option<String> {
    // Only ever read small files; a real cargo binary is megabytes.
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > 8 * 1024 {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    content.lines().find_map(|line| {
        line.trim()
            .strip_prefix(TOOLCHAIN_MARKER)
            .map(|v| v.trim().to_string())
    })
}

fn is_toolchain_wrapped(path: &Path) -> bool {
    toolchain_wrap_version(path).is_some()
}

/// Outcome of wrapping a single toolchain, for reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WrapOutcome {
    Wrapped,
    Refreshed,
    AlreadyCurrent,
}

/// Wrap one toolchain's `cargo`.
#[cfg(unix)]
fn wrap_toolchain_cargo(cargo: &Path) -> Result<WrapOutcome> {
    use std::os::unix::fs::PermissionsExt;

    let dir = cargo
        .parent()
        .context("toolchain cargo has no parent directory")?;
    let real = dir.join(REAL_CARGO_NAME);

    if let Some(v) = toolchain_wrap_version(cargo) {
        if v == TOOLCHAIN_WRAP_VERSION && real.exists() {
            return Ok(WrapOutcome::AlreadyCurrent);
        }
        // Wrapper present but stale (or its real binary vanished): rewrite the
        // wrapper in place. `real` is already the original, so do NOT re-link
        // from `cargo` — that would hardlink the wrapper onto itself.
        if !real.exists() {
            anyhow::bail!(
                "{} is an rch wrapper but {} is missing — cannot recover the real cargo; \
                 reinstall this toolchain with `rustup toolchain install --force`",
                cargo.display(),
                real.display()
            );
        }
        atomic_write(cargo, toolchain_wrap_body().as_bytes())
            .with_context(|| format!("Failed to refresh wrapper at {}", cargo.display()))?;
        let mut perms = std::fs::metadata(cargo)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(cargo, perms)?;
        return Ok(WrapOutcome::Refreshed);
    }

    // `cargo` is the real binary here. A leftover `cargo-rch-real` means rustup
    // replaced the toolchain after a previous wrap; drop the stale copy so we
    // preserve the NEW binary rather than resurrecting the old one.
    if real.exists() {
        std::fs::remove_file(&real)
            .with_context(|| format!("Failed to remove stale real cargo at {}", real.display()))?;
    }
    std::fs::hard_link(cargo, &real).with_context(|| {
        format!(
            "Failed to hardlink {} -> {}",
            cargo.display(),
            real.display()
        )
    })?;
    // Guard the TOCTOU window: if a concurrent `shim install` swapped in its
    // wrapper between our not-wrapped check and this link, we just preserved a
    // WRAPPER as the "real" cargo — and writing our wrapper over `cargo` next
    // would destroy the toolchain's only real binary. Undo and fail loudly
    // instead; the other run already did the work correctly.
    if is_toolchain_wrapped(&real) {
        let _ = std::fs::remove_file(&real);
        anyhow::bail!(
            "concurrent wrap detected for {}: refusing to preserve a wrapper as the real cargo",
            cargo.display()
        );
    }
    // Atomic rename over `cargo`; a concurrent exec sees old or new, never gone.
    if let Err(e) = atomic_write(cargo, toolchain_wrap_body().as_bytes()) {
        // Roll back so the toolchain is never left without its real cargo.
        let _ = std::fs::remove_file(&real);
        return Err(e).with_context(|| format!("Failed to write wrapper at {}", cargo.display()));
    }
    let mut perms = std::fs::metadata(cargo)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(cargo, perms)?;
    Ok(WrapOutcome::Wrapped)
}

#[cfg(not(unix))]
fn wrap_toolchain_cargo(_cargo: &Path) -> Result<WrapOutcome> {
    anyhow::bail!("toolchain wrapping is only supported on Unix")
}

/// Restore one toolchain's original `cargo`.
fn unwrap_toolchain_cargo(cargo: &Path) -> Result<bool> {
    if !is_toolchain_wrapped(cargo) {
        return Ok(false);
    }
    let dir = cargo
        .parent()
        .context("toolchain cargo has no parent directory")?;
    let real = dir.join(REAL_CARGO_NAME);
    if !real.exists() {
        anyhow::bail!(
            "refusing to remove wrapper at {}: {} is missing (no real cargo to restore)",
            cargo.display(),
            real.display()
        );
    }
    std::fs::rename(&real, cargo)
        .with_context(|| format!("Failed to restore real cargo at {}", cargo.display()))?;
    Ok(true)
}

/// Wrapped/total counts across all installed toolchains.
fn toolchain_wrap_counts() -> (usize, usize) {
    let cargos = toolchain_cargos();
    let wrapped = cargos.iter().filter(|c| is_toolchain_wrapped(c)).count();
    (wrapped, cargos.len())
}

fn toolchain_wrappers_current() -> bool {
    toolchain_cargos().iter().all(|cargo| {
        toolchain_wrap_version(cargo).as_deref() == Some(TOOLCHAIN_WRAP_VERSION)
            && which::which(cargo).is_ok()
            && which::which(cargo.with_file_name(REAL_CARGO_NAME)).is_ok()
    })
}

/// Count `rustc`/`cargo` processes running on this box right now (best-effort,
/// Unix only). A dispatcher with the shim working should see ~0 (aside from
/// rust-analyzer's short-lived probes).
#[cfg(unix)]
fn local_build_process_count() -> Option<usize> {
    let out = std::process::Command::new("pgrep")
        .args(["-x", "rustc"])
        .output()
        .ok()?;
    if !out.status.success() && out.stdout.is_empty() {
        return Some(0);
    }
    Some(
        out.stdout
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .count(),
    )
}

#[cfg(not(unix))]
fn local_build_process_count() -> Option<usize> {
    None
}

#[derive(Debug, Serialize)]
struct GenericShimStatus {
    tool: &'static str,
    path: PathBuf,
    installed: bool,
    up_to_date: bool,
    interception: Interception,
    on_path_ahead: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    shadowed_by: Option<PathBuf>,
}

fn generic_shim_statuses(directory: &Path) -> Vec<GenericShimStatus> {
    GENERIC_TOOLS
        .iter()
        .map(|&tool| {
            let path = directory.join(tool);
            let expected = format!("generic-{GENERIC_SHIM_VERSION}");
            let installed = installed_shim_version(&path).is_some();
            let (interception, shadowed_by) = if installed {
                tool_interception(tool, &path)
            } else {
                (Interception::None, None)
            };
            GenericShimStatus {
                tool,
                installed,
                up_to_date: installed_shim_version(&path).as_deref() == Some(expected.as_str())
                    && which::which(&path).is_ok(),
                interception,
                on_path_ahead: interception.intercepts(),
                shadowed_by,
                path,
            }
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub(crate) struct ExecutionToolResolution {
    pub tool: String,
    pub shim: PathBuf,
    pub installed: bool,
    pub executable: bool,
    pub resolved_path: Option<PathBuf>,
    pub intercepted: bool,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub(crate) struct ExecutionRoutingStatus {
    pub ready: bool,
    pub scope: String,
    pub tools: Vec<ExecutionToolResolution>,
}

fn execution_routing_status_in(
    directory: &Path,
    path: &std::ffi::OsStr,
    cwd: &Path,
) -> ExecutionRoutingStatus {
    let tools: Vec<_> = ["cargo", "cargo-clippy"]
        .into_iter()
        .chain(GENERIC_TOOLS.iter().copied())
        .map(|tool| {
            let shim = directory.join(tool);
            let installed = installed_shim_version(&shim).is_some();
            let executable = which::which(&shim).is_ok();
            let resolved_path = std::env::split_paths(path)
                .find_map(|entry| which::which(cwd.join(entry).join(tool)).ok());
            ExecutionToolResolution {
                tool: tool.to_string(),
                intercepted: installed
                    && tool_interception_in(tool, path, &shim, cwd).0.intercepts(),
                shim,
                installed,
                executable,
                resolved_path,
            }
        })
        .collect();
    let installed: Vec<_> = tools.iter().filter(|tool| tool.installed).collect();
    ExecutionRoutingStatus {
        ready: !installed.is_empty() && installed.iter().all(|tool| tool.intercepted),
        scope: "Current process PATH only. Run this check in the actual agent or login shell after its startup files. Unwrapped absolute paths, shell aliases/functions and children replacing PATH are not covered; no login profile was executed by this check.".to_string(),
        tools,
    }
}

pub(crate) fn execution_routing_status() -> ExecutionRoutingStatus {
    let directory = shim_dir().unwrap_or_default();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let cwd = std::env::current_dir().unwrap_or_default();
    execution_routing_status_in(&directory, &path, &cwd)
}

/// Machine-readable result for `--json`.
#[derive(Debug, Serialize)]
struct ShimStatus {
    routing: ExecutionRoutingStatus,
    generic_tools: Vec<GenericShimStatus>,
    installed: bool,
    /// Whether the companion `cargo-clippy` shim is present. Without it, a
    /// script invoking the `cargo-clippy` binary directly bypasses offload
    /// entirely, so agents need to see this separately from `installed`.
    clippy_shim_installed: bool,
    path: String,
    version: Option<String>,
    embedded_version: String,
    up_to_date: bool,
    /// Kept for compatibility: true when `cargo` resolves to the shim by any
    /// route (directly or via a delegating wrapper).
    on_path_ahead_of_cargo: bool,
    /// How `cargo` actually resolves: direct / delegated / none.
    interception: Interception,
    local_builds_running: Option<usize>,
    /// Rustup toolchains whose `bin/cargo` is wrapped, and the total installed.
    toolchains_wrapped: usize,
    toolchains_total: usize,
    /// Per-toolchain failures from the last wrap/unwrap attempt. Without this a
    /// `--json` consumer sees `wrapped < total` with no way to learn why, which
    /// matters because this output is meant for agents.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    toolchain_errors: Vec<String>,
}

/// `rch shim install` — write (or refresh) the canonical cargo shim, and wrap
/// the rustup toolchain cargos so absolute-path invocations are caught too.
pub fn shim_install(
    require_remote: bool,
    wrap_toolchains: bool,
    ctx: &OutputContext,
) -> Result<()> {
    // bd-wywsj: a WORKER box is the compute — shimming cargo to
    // offload from it is a configuration error, refused loudly.
    if let Ok(config) = crate::config::load_config()
        && config.general.role == rch_common::BoxRole::Worker
    {
        anyhow::bail!(
            "refusing to install the cargo shim: general.role = \"worker\" — this box IS \
             the compute. Set role = \"dispatcher\" or \"hybrid\" in config.toml if this \
             machine should offload builds."
        );
    }
    let style = ctx.theme();
    let path = cargo_shim_path()?;
    let body = cargo_shim_body(require_remote);

    let existed = path.exists();
    atomic_write(&path, body.as_bytes())
        .with_context(|| format!("Failed to write cargo shim to {}", path.display()))?;
    // atomic_write does not preserve mode; make it executable.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms)?;
    }

    // `cargo-clippy` is a separate binary on PATH; a script calling it directly
    // never touches the cargo shim, so it needs its own.
    let clippy_path = cargo_clippy_shim_path()?;
    atomic_write(
        &clippy_path,
        cargo_clippy_shim_body(require_remote).as_bytes(),
    )
    .with_context(|| {
        format!(
            "Failed to write cargo-clippy shim to {}",
            clippy_path.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&clippy_path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&clippy_path, perms)?;
    }
    let _ = write_managed_rch_env_file();

    // Wrap the rustup toolchains too — the PATH shim alone cannot catch an
    // absolute-path `~/.rustup/toolchains/<tc>/bin/cargo` invocation, which is
    // how scripts, Makefiles and `cargo +toolchain` re-execs reach cargo.
    let mut wrapped_now = 0usize;
    let mut refreshed = 0usize;
    let mut already = 0usize;
    let mut wrap_errors: Vec<String> = Vec::new();
    if wrap_toolchains {
        for cargo in toolchain_cargos() {
            match wrap_toolchain_cargo(&cargo) {
                Ok(WrapOutcome::Wrapped) => wrapped_now += 1,
                Ok(WrapOutcome::Refreshed) => refreshed += 1,
                Ok(WrapOutcome::AlreadyCurrent) => already += 1,
                // One bad toolchain must not abort the rest; report and move on.
                Err(e) => wrap_errors.push(format!("{}: {e:#}", cargo.display())),
            }
        }
    }

    let interception = cargo_interception(&path);
    let ahead = interception.intercepts();
    let (tc_wrapped, tc_total) = toolchain_wrap_counts();

    if ctx.is_json() {
        let status = ShimStatus {
            routing: execution_routing_status(),
            generic_tools: generic_shim_statuses(&shim_dir()?),
            installed: true,
            clippy_shim_installed: cargo_clippy_shim_path()
                .map(|p| p.exists())
                .unwrap_or(false),
            path: path.display().to_string(),
            version: Some(SHIM_VERSION.to_string()),
            embedded_version: SHIM_VERSION.to_string(),
            up_to_date: true,
            on_path_ahead_of_cargo: ahead,
            interception,
            local_builds_running: local_build_process_count(),
            toolchains_wrapped: tc_wrapped,
            toolchains_total: tc_total,
            toolchain_errors: wrap_errors.clone(),
        };
        let _ = ctx.json(&status);
        return Ok(());
    }

    println!(
        "{} {} cargo shim at {}",
        StatusIndicator::Success.display(style),
        if existed { "Updated" } else { "Installed" },
        style.highlight(&path.display().to_string())
    );
    println!(
        "  policy: {}",
        if require_remote {
            "fail-closed (queue; no local failure fallback; opt-in speed gate may place locally)"
        } else {
            "fail-open (offload, but fall back to local under load)"
        }
    );
    println!(
        "  local fallback resolves real cargo: $RCH_REAL_CARGO → $RCH_SHIM_REAL_CARGO → <active toolchain>/bin/cargo-rch-real → ~/.cargo/bin/cargo"
    );
    if wrap_toolchains {
        if tc_total == 0 {
            println!(
                "  {} no rustup toolchains found to wrap",
                StatusIndicator::Info.display(style)
            );
        } else {
            println!(
                "  {} toolchains: {tc_wrapped}/{tc_total} wrapped ({wrapped_now} new, {refreshed} refreshed, {already} already current)",
                StatusIndicator::Success.display(style)
            );
        }
        for err in &wrap_errors {
            println!("  {} {err}", StatusIndicator::Warning.display(style));
        }
    }

    match interception {
        Interception::None => {
            let dir = shim_dir()?;
            println!(
                "\n{} The shim is not yet ahead of ~/.cargo/bin on PATH. Add this to your shell rc:",
                StatusIndicator::Warning.display(style)
            );
            println!("    export PATH=\"{}:$PATH\"", dir.display());
            println!("  then restart your shells (or `hash -r`).");
            if tc_wrapped > 0 {
                println!(
                    "  {} toolchain wrappers still catch absolute-path cargo calls meanwhile.",
                    StatusIndicator::Info.display(style)
                );
            }
        }
        Interception::Direct => println!(
            "  {} PATH already resolves this shim ahead of ~/.cargo/bin.",
            StatusIndicator::Info.display(style)
        ),
        Interception::Delegated => println!(
            "  {} PATH resolves a wrapper that delegates to this shim — cargo is intercepted.",
            StatusIndicator::Info.display(style)
        ),
    }
    Ok(())
}

/// Read-only checks shared with the dispatcher's doctor report.
pub(crate) fn dispatcher_shim_problems() -> Result<Vec<String>> {
    let mut problems = Vec::new();
    let cargo = cargo_shim_path()?;
    let clippy = cargo_clippy_shim_path()?;
    for (name, path) in [("cargo", &cargo), ("cargo-clippy", &clippy)] {
        if which::which(path).is_err() {
            problems.push(format!("{name} shim is missing or not executable"));
        } else if installed_shim_version(path).as_deref() != Some(SHIM_VERSION) {
            problems.push(format!("{name} shim is stale or unmanaged"));
        }
    }
    if !cargo_interception(&cargo).intercepts() {
        problems.push("PATH does not resolve Cargo through the RCH shim".to_string());
    }
    for generic in generic_shim_statuses(&shim_dir()?) {
        if !generic.installed {
            continue;
        }
        if !generic.up_to_date {
            problems.push(format!("{} shim is stale or not executable", generic.tool));
        } else if !generic.on_path_ahead {
            if let Some(shadow) = &generic.shadowed_by {
                problems.push(format!(
                    "{} shim is shadowed on PATH by {}",
                    generic.tool,
                    shadow.display()
                ));
            } else {
                problems.push(format!(
                    "PATH does not resolve {} through the RCH shim",
                    generic.tool
                ));
            }
        }
    }
    let (wrapped, total) = toolchain_wrap_counts();
    if wrapped != total {
        problems.push(format!(
            "only {wrapped}/{total} toolchain Cargo binaries are wrapped"
        ));
    } else if !toolchain_wrappers_current() {
        problems.push("toolchain Cargo wrappers are stale or not executable".to_string());
    }
    Ok(problems)
}

/// Report shim install state without changing shell or toolchain files.
pub fn shim_status(ctx: &OutputContext) -> Result<()> {
    let style = ctx.theme();
    let path = cargo_shim_path()?;
    let installed = path.exists();
    let version = if installed {
        installed_shim_version(&path)
    } else {
        None
    };
    let up_to_date = version.as_deref() == Some(SHIM_VERSION)
        && which::which(&path).is_ok()
        && cargo_clippy_shim_path().is_ok_and(|clippy| {
            installed_shim_version(&clippy).as_deref() == Some(SHIM_VERSION)
                && which::which(clippy).is_ok()
        })
        && toolchain_wrappers_current();
    let interception = if installed {
        cargo_interception(&path)
    } else {
        Interception::None
    };
    let ahead = interception.intercepts();
    let local_builds = local_build_process_count();
    let (tc_wrapped, tc_total) = toolchain_wrap_counts();
    let clippy_installed = cargo_clippy_shim_path()
        .map(|p| p.exists())
        .unwrap_or(false);

    if ctx.is_json() {
        let status = ShimStatus {
            routing: execution_routing_status(),
            generic_tools: generic_shim_statuses(&shim_dir()?),
            installed,
            clippy_shim_installed: clippy_installed,
            path: path.display().to_string(),
            version,
            embedded_version: SHIM_VERSION.to_string(),
            up_to_date,
            on_path_ahead_of_cargo: ahead,
            interception,
            local_builds_running: local_builds,
            toolchains_wrapped: tc_wrapped,
            toolchains_total: tc_total,
            // `status` never mutates, so it has no failures of its own.
            toolchain_errors: Vec::new(),
        };
        let _ = ctx.json(&status);
        return Ok(());
    }

    println!("  {}", execution_routing_status().scope);
    for generic in generic_shim_statuses(&shim_dir()?) {
        if generic.installed {
            let route_note = match (&generic.interception, &generic.shadowed_by) {
                (Interception::Direct, _) => "PATH direct".to_string(),
                (Interception::Delegated, _) => "PATH delegated wrapper".to_string(),
                (Interception::None, Some(shadow)) => {
                    format!("SHADOWED on PATH by {}", shadow.display())
                }
                (Interception::None, None) => "not on PATH".to_string(),
            };
            println!(
                "  {} shim: {} ({}, {})",
                generic.tool,
                generic.path.display(),
                if generic.up_to_date {
                    "current"
                } else {
                    "stale or not executable"
                },
                route_note
            );
        }
    }

    // Surfaced separately from the cargo shim: a box can have a perfect cargo
    // shim and still leak every `cargo-clippy` call a lint gate makes.
    let clippy_note = if clippy_installed {
        None
    } else {
        Some(format!(
            "{} cargo-clippy shim missing — direct `cargo-clippy` calls (lint \
             gates, CI scripts) will build LOCALLY. Run `rch shim install`.",
            StatusIndicator::Warning.display(style)
        ))
    };

    if !installed {
        if let Some(note) = &clippy_note {
            println!("  {note}");
        }
        println!(
            "{} cargo shim not installed. Run `rch shim install`.",
            StatusIndicator::Warning.display(style)
        );
        return Ok(());
    }
    println!(
        "{} cargo shim installed at {}",
        StatusIndicator::Success.display(style),
        style.highlight(&path.display().to_string())
    );
    if up_to_date {
        println!("  version: {SHIM_VERSION} (current)");
    } else {
        println!(
            "  {} version: {} (embedded {SHIM_VERSION}) — run `rch shim install` to refresh",
            StatusIndicator::Warning.display(style),
            version.as_deref().unwrap_or("unknown")
        );
    }
    match &clippy_note {
        Some(note) => println!("  {note}"),
        None => println!(
            "  {} cargo-clippy shim installed — direct clippy calls offload too",
            StatusIndicator::Success.display(style)
        ),
    }
    match interception {
        Interception::Direct => println!(
            "  {} PATH resolves the shim ahead of ~/.cargo/bin",
            StatusIndicator::Info.display(style)
        ),
        Interception::Delegated => println!(
            "  {} PATH resolves a wrapper that delegates to this shim — cargo IS intercepted",
            StatusIndicator::Info.display(style)
        ),
        Interception::None => println!(
            "  {} PATH does NOT resolve the shim first — cargo is not being intercepted",
            StatusIndicator::Warning.display(style)
        ),
    }
    if tc_total == 0 {
        println!(
            "  {} no rustup toolchains installed",
            StatusIndicator::Info.display(style)
        );
    } else if tc_wrapped == tc_total {
        println!(
            "  {} toolchains: {tc_wrapped}/{tc_total} wrapped (absolute-path cargo is intercepted)",
            StatusIndicator::Info.display(style)
        );
    } else {
        println!(
            "  {} toolchains: {tc_wrapped}/{tc_total} wrapped — {} unwrapped toolchain(s) can still build locally via absolute path; run `rch shim install`",
            StatusIndicator::Warning.display(style),
            tc_total - tc_wrapped
        );
    }
    if let Some(n) = local_builds {
        if n == 0 {
            println!(
                "  {} no local rustc running",
                StatusIndicator::Info.display(style)
            );
        } else {
            println!(
                "  {} {n} local rustc running — builds are compiling on this box (check PATH order / unwrapped toolchains above)",
                StatusIndicator::Warning.display(style)
            );
        }
    }
    Ok(())
}

/// `rch shim uninstall` — remove the cargo shim.
pub fn shim_uninstall(ctx: &OutputContext) -> Result<()> {
    let style = ctx.theme();
    let path = cargo_shim_path()?;

    // Always restore toolchains, even if the PATH shim is already gone —
    // otherwise a half-uninstalled box keeps wrappers pointing at a missing
    // shim. (They fail open, but leaving them is still a surprise.)
    let mut restored = 0usize;
    let mut unwrap_errors: Vec<String> = Vec::new();
    for cargo in toolchain_cargos() {
        match unwrap_toolchain_cargo(&cargo) {
            Ok(true) => restored += 1,
            Ok(false) => {}
            Err(e) => unwrap_errors.push(format!("{}: {e:#}", cargo.display())),
        }
    }
    if let Some(home) = dirs::home_dir() {
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        for dir in candidate_user_bin_dirs(&home, &path_var) {
            for &tool in GENERIC_TOOLS {
                let candidate = dir.join(tool);
                match unwrap_user_tool_binary_at(tool, &candidate) {
                    Ok(true) => restored += 1,
                    Ok(false) => {}
                    Err(e) => unwrap_errors.push(format!("{}: {e:#}", candidate.display())),
                }
            }
        }
    }

    let had_shim = path.exists();
    if had_shim {
        std::fs::remove_file(&path)
            .with_context(|| format!("Failed to remove cargo shim at {}", path.display()))?;
    }

    // Remove the companion cargo-clippy shim too; leaving it behind would keep
    // routing clippy through an rch that the operator just opted out of.
    let clippy_path = cargo_clippy_shim_path()?;
    if clippy_path.exists() {
        std::fs::remove_file(&clippy_path).with_context(|| {
            format!(
                "Failed to remove cargo-clippy shim at {}",
                clippy_path.display()
            )
        })?;
    }

    if ctx.is_json() {
        let (tc_wrapped, tc_total) = toolchain_wrap_counts();
        let status = ShimStatus {
            routing: execution_routing_status(),
            generic_tools: generic_shim_statuses(&shim_dir()?),
            installed: false,
            clippy_shim_installed: false,
            path: path.display().to_string(),
            version: None,
            embedded_version: SHIM_VERSION.to_string(),
            up_to_date: false,
            on_path_ahead_of_cargo: false,
            interception: Interception::None,
            local_builds_running: local_build_process_count(),
            toolchains_wrapped: tc_wrapped,
            toolchains_total: tc_total,
            toolchain_errors: unwrap_errors.clone(),
        };
        let _ = ctx.json(&status);
        return Ok(());
    }

    if had_shim {
        println!(
            "{} Removed cargo shim at {}",
            StatusIndicator::Success.display(style),
            style.highlight(&path.display().to_string())
        );
    } else {
        println!(
            "{} cargo shim not installed; nothing to remove.",
            StatusIndicator::Info.display(style)
        );
    }
    if restored > 0 {
        println!(
            "  {} restored {restored} toolchain cargo binaries",
            StatusIndicator::Success.display(style)
        );
    }
    for err in &unwrap_errors {
        println!("  {} {err}", StatusIndicator::Warning.display(style));
    }
    Ok(())
}

const LEGACY_SHIM_DIR_COMPONENTS: &[&str] = &[
    "/.rch/shims/",
    "/remote-test/shims/",
    "/remote_test/shims/",
    "/remote-test-shims/",
    "/remote_test_shims/",
    "/remote-test-tool-bin/",
    "/remote-test-go-bin/",
];

pub(crate) fn is_managed_or_legacy_shim_path(path: &Path) -> bool {
    let text = format!("{}/", path.to_string_lossy());
    if LEGACY_SHIM_DIR_COMPONENTS
        .iter()
        .any(|needle| text.contains(needle))
    {
        return true;
    }
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("remote-test-tool-shim" | "remote-test-go")
    )
}

pub(crate) fn file_has_managed_shim_header(path: &Path) -> bool {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = Vec::with_capacity(8192);
    if file.take(8192).read_to_end(&mut header).is_err() {
        return false;
    }
    for line in header.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(rest) = line.strip_prefix(b"# rch-shim-version: ")
            && !rest.is_empty()
            && !rest.iter().any(|b| b.is_ascii_whitespace())
        {
            return true;
        }
        if let Some(rest) = line.strip_prefix(b"# rch-user-tool-wrap-version: ")
            && !rest.is_empty()
            && !rest.iter().any(|b| b.is_ascii_whitespace())
        {
            return true;
        }
        if line == b"# Generic PATH shim for direct shell/CI entry points.  The installer creates"
            || line
                == b"# PATH shim for direct shell/CI Go entry points.  Install this file as `go`"
        {
            return true;
        }
    }
    false
}

/// Pure-Rust real-tool resolver matching the generic shim PATH contract without
/// forking `sh`, `readlink`, `head`, or `grep`.
pub(crate) fn resolve_real_generic_tool(tool: &str, invoked_as: Option<&Path>) -> Result<PathBuf> {
    anyhow::ensure!(
        GENERIC_TOOLS.contains(&tool),
        "unsupported shim tool: {tool}"
    );
    if let Some(explicit) = std::env::var_os("RCH_SHIM_REAL_TOOL").filter(|v| !v.is_empty()) {
        let explicit_path = PathBuf::from(explicit);
        if explicit_path.is_absolute()
            && which::which(&explicit_path).is_ok()
            && !is_managed_or_legacy_shim_path(&explicit_path)
            && !file_has_managed_shim_header(&explicit_path)
        {
            return Ok(explicit_path);
        }
    }
    if let Some(invoked) = invoked_as
        && let Some(parent) = invoked.parent()
    {
        let sibling_backup = parent.join(format!(".{tool}.rch-real"));
        if which::which(&sibling_backup).is_ok()
            && !is_managed_or_legacy_shim_path(&sibling_backup)
            && !file_has_managed_shim_header(&sibling_backup)
        {
            return Ok(sibling_backup);
        }
    }
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    #[cfg(unix)]
    let self_id = invoked_as.and_then(|p| std::fs::metadata(p).ok()).map(|m| {
        use std::os::unix::fs::MetadataExt;
        (m.dev(), m.ino())
    });

    for entry in std::env::split_paths(&path_var) {
        let dir = if entry.as_os_str().is_empty() {
            cwd.clone()
        } else {
            cwd.join(entry)
        };
        let Ok(canon_dir) = dir.canonicalize() else {
            continue;
        };
        if is_managed_or_legacy_shim_path(&canon_dir) {
            continue;
        }
        // Validate the target separately, retaining the caller's lexical entry
        // point for environments whose identity depends on their launch path.
        let candidate = dir.join(tool);
        let Ok(meta) = std::fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() || which::which(&candidate).is_err() {
            continue;
        }
        #[cfg(unix)]
        if let Some((dev, ino)) = self_id {
            use std::os::unix::fs::MetadataExt;
            if meta.dev() == dev && meta.ino() == ino {
                continue;
            }
        }
        let resolved = candidate
            .canonicalize()
            .unwrap_or_else(|_| candidate.clone());
        if is_managed_or_legacy_shim_path(&resolved) {
            continue;
        }
        if !file_has_managed_shim_header(&candidate) {
            return Ok(candidate);
        }
    }
    anyhow::bail!("rch shim: no real {tool} executable found outside managed/legacy shim paths")
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

#[cfg(unix)]
fn resolve_real_cargo_native() -> Option<PathBuf> {
    for var in ["RCH_REAL_CARGO", "RCH_SHIM_REAL_CARGO"] {
        if let Some(val) = std::env::var_os(var)
            && !val.is_empty()
        {
            let p = PathBuf::from(val);
            if is_executable_file(&p) {
                return Some(p);
            }
        }
    }
    if let Ok(rustc) = which::which("rustc")
        && let Ok(out) = std::process::Command::new(rustc)
            .args(["--print", "sysroot"])
            .stderr(std::process::Stdio::null())
            .output()
        && out.status.success()
    {
        let sysroot = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !sysroot.is_empty() {
            let candidate = PathBuf::from(sysroot).join("bin").join(REAL_CARGO_NAME);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    if let Some(home) = dirs::home_dir() {
        let proxy = home.join(".cargo").join("bin").join("cargo");
        if is_executable_file(&proxy) {
            return Some(proxy);
        }
    }
    None
}

#[cfg(unix)]
fn exec_local_cargo_native(args: &[std::ffi::OsString]) -> ! {
    use std::os::unix::process::CommandExt;
    let jobs = std::env::var_os("CARGO_BUILD_JOBS").unwrap_or_else(|| {
        std::env::var_os("RCH_LOCAL_MAX_JOBS").unwrap_or_else(|| std::ffi::OsString::from("8"))
    });
    if let Some(first) = args.first().and_then(|a| a.to_str())
        && let Some(selected) = first.strip_prefix('+')
    {
        if selected.is_empty() {
            eprintln!("rch shim: an empty +toolchain selector cannot select Cargo");
            std::process::exit(2);
        }
        let Ok(rustup) = which::which("rustup") else {
            eprintln!(
                "rch shim: rustup is required for the selected +{selected}; refusing to use another Cargo"
            );
            std::process::exit(127);
        };
        let err = std::process::Command::new(rustup)
            .args(["run", selected, "cargo"])
            .args(&args[1..])
            .env("CARGO_BUILD_JOBS", jobs)
            .env("RCH_CARGO_WRAPPER_BYPASS", "1")
            .env("RCH_CARGO_WRAPPER_ORIGIN", "rch")
            .exec();
        eprintln!("rch shim: failed to exec rustup: {err}");
        std::process::exit(127);
    }
    let Some(real) = resolve_real_cargo_native() else {
        eprintln!("rch shim: no working real cargo found for local execution");
        eprintln!(
            "  tried: $RCH_REAL_CARGO, $RCH_SHIM_REAL_CARGO, <active toolchain>/bin/cargo-rch-real, $HOME/.cargo/bin/cargo"
        );
        eprintln!(
            "  fix: set RCH_REAL_CARGO=/path/to/real/cargo (e.g. $HOME/.rustup/toolchains/<tc>/bin/cargo-rch-real)"
        );
        eprintln!("       or restore the stock layout with: rch shim uninstall");
        std::process::exit(127);
    };
    let mut cmd = std::process::Command::new(&real);
    cmd.args(args).env("CARGO_BUILD_JOBS", jobs);
    if real.file_name().and_then(|n| n.to_str()) == Some(REAL_CARGO_NAME)
        && let Some(bin_dir) = real.parent()
    {
        let mut paths = vec![bin_dir.to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("PATH", joined);
        }
    }
    let err = cmd.exec();
    eprintln!("rch shim: failed to exec {}: {err}", real.display());
    std::process::exit(127);
}

#[cfg(unix)]
fn find_cargo_subcommand(args: &[std::ffi::OsString]) -> Option<&str> {
    let mut idx = 0usize;
    if args
        .first()
        .and_then(|a| a.to_str())
        .is_some_and(|s| s.starts_with('+') && s.len() > 1)
    {
        idx += 1;
    }
    while idx < args.len() {
        let arg = args[idx].to_str()?;
        match arg {
            "-v" | "-vv" | "-vvv" | "--verbose" | "-q" | "--quiet" | "--locked" | "--offline"
            | "--frozen" => idx += 1,
            "--color" | "--config" | "-Z" | "-C" => {
                if idx + 1 >= args.len() {
                    return None;
                }
                idx += 2;
            }
            s if s.starts_with("--color=")
                || s.starts_with("--config=")
                || (s.starts_with("-Z") && s.len() > 2)
                || (s.starts_with("-C") && s.len() > 2) =>
            {
                idx += 1;
            }
            "--" => {
                idx += 1;
                break;
            }
            s if s.starts_with('-') => return None,
            _ => break,
        }
    }
    args.get(idx).and_then(|a| a.to_str())
}

#[cfg(unix)]
fn is_ide_diagnostic_format(args: &[std::ffi::OsString]) -> bool {
    let mut expect_fmt = false;
    for raw in args {
        let Some(arg) = raw.to_str() else {
            expect_fmt = false;
            continue;
        };
        if expect_fmt {
            if arg.starts_with("json-diagnostic-rendered-ansi")
                || arg.starts_with("json-diagnostic-short")
            {
                return true;
            }
            expect_fmt = false;
            continue;
        }
        if arg == "--" {
            break;
        }
        if arg == "--message-format" {
            expect_fmt = true;
        } else if let Some(val) = arg.strip_prefix("--message-format=")
            && (val.starts_with("json-diagnostic-rendered-ansi")
                || val.starts_with("json-diagnostic-short"))
        {
            return true;
        }
    }
    false
}

#[cfg(unix)]
fn native_cargo_compilation(prefix: &str, args: &[std::ffi::OsString]) -> Option<(bool, bool)> {
    let arguments = args
        .iter()
        .map(|argument| {
            argument
                .to_str()
                .map(|text| shell_escape::escape(text.into()).into_owned())
        })
        .collect::<Option<Vec<_>>>()?;
    let command = format!("{prefix} {}", arguments.join(" "));
    Some((
        rch_common::patterns::classify_command(&command).is_compilation,
        rch_common::patterns::cargo_single_file_package(&command),
    ))
}

/// Native Rust multicall shim dispatch when `rch` itself is symlinked, linked,
/// or copied as `cargo`, `cargo-clippy`, or any `GENERIC_TOOLS` frontend.
#[cfg(unix)]
pub(crate) fn multicall_entrypoint() -> Option<i32> {
    use std::os::unix::process::CommandExt;

    let mut os_args = std::env::args_os();
    let argv0 = PathBuf::from(os_args.next()?);
    let name = argv0.file_name()?.to_str()?;
    if name == "rch" || name.starts_with("rch-") {
        return None;
    }
    let rest: Vec<std::ffi::OsString> = os_args.collect();
    let explicit_remote = std::env::var("RCH_REQUIRE_REMOTE")
        .ok()
        .map(|value| rch_common::placement::env_truthy(&value));
    let require_remote = explicit_remote.unwrap_or_else(|| {
        std::env::var_os("RCH_SHIM_ALLOW_LOCAL_FALLBACK").as_deref()
            != Some(std::ffi::OsStr::new("1"))
    });
    let requested_bypass =
        std::env::var_os("RCH_CARGO_WRAPPER_BYPASS").as_deref() == Some(std::ffi::OsStr::new("1"));
    let owned_bypass = requested_bypass
        && std::env::var_os("RCH_CARGO_WRAPPER_ORIGIN").as_deref()
            == Some(std::ffi::OsStr::new("rch"));
    if matches!(name, "cargo" | "cargo-clippy")
        && requested_bypass
        && !owned_bypass
        && require_remote
    {
        eprintln!(
            "rch shim: refusing caller-set RCH_CARGO_WRAPPER_BYPASS=1 while RCH_REQUIRE_REMOTE is enabled; set [general] force_local = true in .rch/config.toml for repos that must build locally"
        );
        return Some(1);
    }

    if name == "cargo" {
        // Check if invoked from a rustup toolchain bin directory with sibling cargo-rch-real.
        if let Some(parent) = argv0.parent() {
            let sibling_real = parent.join(REAL_CARGO_NAME);
            if owned_bypass && is_executable_file(&sibling_real) {
                let jobs = std::env::var_os("CARGO_BUILD_JOBS").unwrap_or_else(|| {
                    std::env::var_os("RCH_LOCAL_MAX_JOBS")
                        .unwrap_or_else(|| std::ffi::OsString::from("8"))
                });
                let mut paths = vec![parent.to_path_buf()];
                paths.extend(std::env::split_paths(
                    &std::env::var_os("PATH").unwrap_or_default(),
                ));
                let mut cmd = std::process::Command::new(&sibling_real);
                cmd.args(&rest).env("CARGO_BUILD_JOBS", jobs);
                if let Ok(joined) = std::env::join_paths(paths) {
                    cmd.env("PATH", joined);
                }
                let err = cmd.exec();
                eprintln!("rch shim: failed to exec {}: {err}", sibling_real.display());
                return Some(127);
            }
        }
        if owned_bypass || (requested_bypass && !require_remote) {
            exec_local_cargo_native(&rest);
        }
        let test_subcommand = matches!(
            find_cargo_subcommand(&rest),
            Some("test" | "t" | "nextest" | "bench")
        );
        let known_build = matches!(
            find_cargo_subcommand(&rest),
            Some(
                "build"
                    | "b"
                    | "test"
                    | "t"
                    | "check"
                    | "c"
                    | "clippy"
                    | "bench"
                    | "doc"
                    | "nextest"
                    | "run"
                    | "r"
                    | "zigbuild"
                    | "xwin"
            )
        );
        let (offload, script) =
            native_cargo_compilation("cargo", &rest).unwrap_or((known_build, false));
        let explicit_manifest = rest
            .iter()
            .map(|argument| argument.to_str())
            .take_while(|argument| *argument != Some("--"))
            .flatten()
            .any(|argument| {
                matches!(argument, "--manifest-path" | "-m" | "-C" | "-Z")
                    || argument.starts_with("--manifest-path=")
                    || argument.starts_with("-m")
                    || argument.starts_with("-C")
                    || argument.starts_with("-Z")
            });
        let missing_manifest = !explicit_manifest
            && std::env::current_dir().is_ok_and(|directory| {
                directory
                    .ancestors()
                    .all(|ancestor| !ancestor.join("Cargo.toml").exists())
            });
        let local_hint = std::env::var_os("RCH_SHIM_LOCAL_IDE").as_deref()
            == Some(std::ffi::OsStr::new("1"))
            || std::env::var_os("RUSTC_WORKSPACE_WRAPPER").is_some_and(|v| !v.is_empty())
            || is_ide_diagnostic_format(&rest);
        if explicit_remote == Some(true) && !offload && (known_build || script) {
            if script {
                eprintln!(
                    "rch shim: Cargo single-file Rust packages require local execution while RCH_REQUIRE_REMOTE is enabled"
                );
            } else {
                eprintln!(
                    "rch shim: this Cargo invocation requires local execution while RCH_REQUIRE_REMOTE is enabled"
                );
            }
            return Some(1);
        }
        if local_hint || !offload || (missing_manifest && !test_subcommand) {
            if (explicit_remote == Some(true) && (known_build || offload || script))
                || (test_subcommand && require_remote && (offload || script))
            {
                eprintln!("rch shim: remote required; refusing local Cargo placement");
                return Some(103);
            }
            exec_local_cargo_native(&rest);
        }
        if let Ok(exe) = std::env::current_exe() {
            let mut cmd = std::process::Command::new(exe);
            cmd.args(["exec", "--", "cargo"]).args(&rest);
            cmd.env_remove("RCH_SPEED_GATE_SHIM_PID");
            if explicit_remote.is_none() && require_remote {
                cmd.env("RCH_REQUIRE_REMOTE", "1")
                    .env("RCH_SPEED_GATE_SHIM_PID", std::process::id().to_string());
            }
            if require_remote {
                cmd.env("RCH_QUEUE_WHEN_BUSY", "1");
            }
            let error = cmd.exec();
            eprintln!("rch shim: failed to dispatch Cargo: {error}");
        }
        return Some(127);
    }

    if name == "cargo-clippy" {
        let real = std::env::var_os("RCH_SHIM_REAL_CARGO_CLIPPY")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".cargo/bin/cargo-clippy")));
        let delegated = rest.first().and_then(|a| a.to_str()) == Some("clippy");
        let local_command =
            native_cargo_compilation(if delegated { "cargo" } else { "cargo clippy" }, &rest)
                .is_some_and(|(compilation, _)| !compilation);
        let bypass = owned_bypass
            || (requested_bypass && !require_remote)
            || std::env::var_os("RCH_SHIM_LOCAL_IDE").as_deref() == Some(std::ffi::OsStr::new("1"))
            || delegated
            || local_command
            || !real.as_deref().is_some_and(is_executable_file);
        if local_command && !owned_bypass && explicit_remote == Some(true) {
            eprintln!(
                "rch shim: this Clippy invocation requires local execution while RCH_REQUIRE_REMOTE is enabled"
            );
            return Some(1);
        }
        if bypass && !owned_bypass && explicit_remote == Some(true) {
            eprintln!("rch shim: remote required; refusing local Clippy placement");
            return Some(103);
        }
        if !bypass && let Ok(exe) = std::env::current_exe() {
            let mut cmd = std::process::Command::new(exe);
            cmd.args(["exec", "--", "cargo", "clippy"]).args(&rest);
            cmd.env_remove("RCH_SPEED_GATE_SHIM_PID");
            if explicit_remote.is_none() && require_remote {
                cmd.env("RCH_REQUIRE_REMOTE", "1")
                    .env("RCH_SPEED_GATE_SHIM_PID", std::process::id().to_string());
            }
            if require_remote {
                cmd.env("RCH_QUEUE_WHEN_BUSY", "1");
            }
            let error = cmd.exec();
            eprintln!("rch shim: failed to dispatch Clippy: {error}");
            return Some(127);
        }
        let Some(real_bin) = real else {
            eprintln!("rch shim: no real cargo-clippy executable found");
            return Some(127);
        };
        let jobs = std::env::var_os("CARGO_BUILD_JOBS").unwrap_or_else(|| {
            std::env::var_os("RCH_LOCAL_MAX_JOBS").unwrap_or_else(|| std::ffi::OsString::from("8"))
        });
        let mut command = std::process::Command::new(&real_bin);
        if local_command && !delegated {
            command.arg("clippy");
        }
        let err = command.args(&rest).env("CARGO_BUILD_JOBS", jobs).exec();
        eprintln!("rch shim: failed to exec {}: {err}", real_bin.display());
        return Some(127);
    }

    if GENERIC_TOOLS.contains(&name) {
        if std::env::var_os("RCH_SHIM_BYPASS").as_deref() == Some(std::ffi::OsStr::new("1")) {
            let real = match resolve_real_generic_tool(name, Some(&argv0)) {
                Ok(path) => path,
                Err(err) => {
                    eprintln!("{err}");
                    return Some(127);
                }
            };
            let err = std::process::Command::new(&real).args(&rest).exec();
            eprintln!("rch shim: failed to exec {}: {err}", real.display());
            return Some(127);
        }
        if let Ok(exe) = std::env::current_exe() {
            let err = std::process::Command::new(exe)
                .args(["shim", "dispatch", "--tool", name, "--"])
                .args(&rest)
                .env("RCH_SHIM_INVOKED_AS", &argv0)
                .exec();
            eprintln!("rch shim: failed to dispatch {name}: {err}");
        }
        return Some(127);
    }

    None
}

/// Render the installed scripts for tests of RCH's worker-side handoff. The
/// transfer tests exercise these scripts together with the generated remote
/// command, so a change to either side cannot silently break their contract.
#[cfg(all(test, unix))]
pub(crate) fn test_cargo_shim_body() -> String {
    cargo_shim_body(true)
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn test_toolchain_wrap_body() -> String {
    toolchain_wrap_body()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn generic_sandbox(tool: &str, rch: Option<&str>) -> (PathBuf, std::process::Command) {
        // The shim resolves PATH directories physically; compare the same
        // filesystem identity on systems with an aliased temporary directory.
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        for name in [
            ".rch/shims",
            "real",
            "dispatcher",
            "remote-test-tool-bin",
            "aliases",
        ] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        write_exe(
            &root.join(".rch/shims").join(tool),
            &generic_shim_content(tool).unwrap(),
        );
        write_exe(
            &root.join("real").join(tool),
            "#!/bin/sh\nprintf '%s\\0' LOCAL\nif [ \"$#\" -gt 0 ]; then printf '%s\\0' \"$@\"; fi\n",
        );
        write_exe(
            &root.join("remote-test-tool-bin").join(tool),
            "#!/bin/sh\nexit 91\n",
        );
        std::os::unix::fs::symlink(
            root.join("remote-test-tool-bin").join(tool),
            root.join("aliases").join(tool),
        )
        .unwrap();
        if let Some(body) = rch {
            write_exe(&root.join("dispatcher/rch"), body);
        }
        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg(root.join(".rch/shims").join(tool))
            .env_clear()
            .env("HOME", &root)
            .env(
                "PATH",
                std::env::join_paths([
                    root.join(".rch/shims"),
                    root.join("aliases"),
                    root.join("remote-test-tool-bin"),
                    root.join("dispatcher"),
                    root.join("real"),
                ])
                .unwrap(),
            );
        (root, command)
    }

    #[cfg(unix)]
    #[test]
    fn generic_dispatch_preserves_exact_argv_and_never_replays_failure() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let mut args = argv_bytes(&[
            "test",
            "",
            "two words",
            "'quote",
            "$(false)",
            "line\nbreak",
            "--",
            "*.py",
        ]);
        args.push(std::ffi::OsString::from_vec(b"raw-\xff".to_vec()));
        for tool in GENERIC_TOOLS {
            let (_root, mut command) = generic_sandbox(
                tool,
                Some("#!/bin/sh\nprintf '%s\\0' \"$RCH_SHIM_REAL_TOOL\" \"$@\"\nexit 103\n"),
            );
            let output = output_retrying_text_busy(command.args(&args));
            assert_eq!(output.status.code(), Some(103), "{tool}: {output:?}");
            let fields = recorded_fields(&output);
            assert!(
                fields[0].is_empty(),
                "dispatch must not require local tool resolution"
            );
            assert_eq!(
                &fields[1..6],
                &[
                    b"shim".as_slice(),
                    b"dispatch",
                    b"--tool",
                    tool.as_bytes(),
                    b"--"
                ]
            );
            assert_eq!(
                &fields[6..],
                args.iter().map(|arg| arg.as_bytes()).collect::<Vec<_>>()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn generic_missing_rch_refuses_uncontrolled_execution_but_explicit_bypass_works() {
        let (_root, mut command) = generic_sandbox("python", None);
        command.args(["-c", "print('ordinary launch')"]);
        let output = output_retrying_text_busy(&mut command);
        assert_eq!(output.status.code(), Some(127));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot classify or guard"));
        let output = output_retrying_text_busy(command.env("RCH_SHIM_BYPASS", "1"));
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            recorded_fields(&output),
            vec![b"LOCAL".as_slice(), b"-c", b"print('ordinary launch')"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn generic_nested_local_fallback_does_not_reenter_rch() {
        let (root, mut command) = generic_sandbox(
            "node",
            Some(
                "#!/bin/sh\nprintf '%s\\0' DISPATCH\nshift 5\nRCH_SHIM_BYPASS=1\nexport RCH_SHIM_BYPASS\nexec node \"$@\"\n",
            ),
        );
        // The dispatcher boundary stub models an admitted local fallback, not
        // verification classification. Actual classification is tested by CLI tests.
        let output = output_retrying_text_busy(command.args(["app.js", "a b"]));
        assert!(output.status.success(), "{}: {output:?}", root.display());
        assert_eq!(
            recorded_fields(&output),
            vec![b"DISPATCH".as_slice(), b"LOCAL", b"app.js", b"a b"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn generic_local_launch_does_not_disable_child_verification() {
        for tool in ["python", "python3", "node"] {
            let (root, mut command) = generic_sandbox(
                tool,
                Some(
                    "#!/bin/sh\n[ -z \"${RCH_SHIM_BYPASS:-}\" ] || exit 92\nshift 5\nexec \"$RCH_SHIM_REAL_TOOL\" \"$@\"\n",
                ),
            );
            // This stub models only the ordinary branch of the dispatcher.
            command.env("RCH_SHIM_REAL_TOOL", root.join("real").join(tool));
            let output = output_retrying_text_busy(command.args(["app", "a b", ""]));
            assert!(output.status.success(), "{tool}: {output:?}");
            assert_eq!(
                recorded_fields(&output),
                vec![b"LOCAL".as_slice(), b"app", b"a b", b""]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn generic_resolution_accepts_incidental_legacy_text_but_skips_identified_copies() {
        for header in [
            "# Generic PATH shim for direct shell/CI entry points.  The installer creates",
            "# PATH shim for direct shell/CI Go entry points.  Install this file as `go`",
            "# rch-shim-version: generic-1",
        ] {
            let (root, mut command) = generic_sandbox("go", None);
            let copied = root.join("copied-wrapper");
            std::fs::create_dir_all(&copied).unwrap();
            write_exe(
                &copied.join("go"),
                &format!("#!/bin/sh\n{header}\nexit 91\n"),
            );
            // These references are ordinary content, not executable identity.
            write_exe(
                &root.join("real/go"),
                concat!(
                    "#!/bin/sh\n",
                    "# migration from remote-test and remote_test; .rch/shims/ is documented here\n",
                    "TMPDIR=/mnt/hdd-vibe-coding-share/remote-test-local-fallback/tmp\n",
                    "printf '%s\\0' NATIVE \"$@\"\n",
                ),
            );
            command
                .env(
                    "PATH",
                    std::env::join_paths([root.join(".rch/shims"), copied, root.join("real")])
                        .unwrap(),
                )
                .env("RCH_SHIM_BYPASS", "1")
                .args(["version", "two words"]);
            let output = output_retrying_text_busy(&mut command);
            assert!(output.status.success(), "{header}: {output:?}");
            assert_eq!(
                recorded_fields(&output),
                vec![b"NATIVE".as_slice(), b"version", b"two words"]
            );
        }
    }

    #[test]
    fn generic_install_is_explicit_owned_only_and_dry_run_is_read_only() {
        let root = tempfile::tempdir().unwrap().keep();
        let directory = root.join("not-created");
        let tools = vec!["go".to_owned(), "python".to_owned()];
        let paths = install_tools_in(&tools, true, &directory).unwrap();
        assert_eq!(paths, vec![directory.join("go"), directory.join("python")]);
        assert!(!directory.exists());
        assert!(
            generic_shim_statuses(&directory)
                .iter()
                .all(|status| !status.installed && !status.up_to_date)
        );
        assert!(!directory.exists());
        assert!(install_tools_in(&["../escape".to_owned()], false, &directory).is_err());
        assert!(!directory.exists());
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("python"), "user-owned").unwrap();
        assert!(install_tools_in(&tools, false, &directory).is_err());
        assert!(
            !directory.join("go").exists(),
            "all collisions must be checked before any write"
        );
        assert_eq!(
            std::fs::read_to_string(directory.join("python")).unwrap(),
            "user-owned"
        );
        install_tools_in(&["go".to_owned()], false, &directory).unwrap();
        install_tools_in(&["go".to_owned()], false, &directory).unwrap();
        assert_eq!(
            std::fs::read_to_string(directory.join("go")).unwrap(),
            generic_shim_content("go").unwrap()
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("absent"), directory.join("node")).unwrap();
            assert!(install_tools_in(&["node".to_owned()], false, &directory).is_err());
            assert!(!root.join("absent").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn activation_is_read_only_and_handles_shell_sensitive_home() {
        let root = tempfile::tempdir().unwrap().keep();
        let home = root.join("home ' with spaces");
        let script = activation_script("sh").unwrap() + "printf '%s' \"$PATH\"\n";
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{}/.rch/shims:/usr/bin:/bin", home.display())
        );
        assert!(!home.exists());
        assert!(activation_script("powershell").is_err());
        assert_eq!(
            activation_script("fish").unwrap(),
            "set -gx PATH \"$HOME/.rch/shims\" $PATH\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn user_wrapper_refuses_missing_or_nonexecutable_frontend_without_local_start() {
        for nonexecutable in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let user_bin = root.path().join(".local/bin");
            let shims = root.path().join(".rch/shims");
            std::fs::create_dir_all(&user_bin).unwrap();
            std::fs::create_dir_all(&shims).unwrap();
            let witness = root.path().join("local-started");
            write_exe(
                &user_bin.join(".go.rch-real"),
                "#!/bin/sh\nprintf '%s\\n' LOCAL >> \"$WITNESS\"\n",
            );
            write_exe(&user_bin.join("go"), &user_tool_wrap_body("go"));
            if nonexecutable {
                write_path_candidate(&shims.join("go"), b"#!/bin/sh\nexit 91\n", false);
            }
            for strict in ["1", "true", "YES", "on", "Enabled"] {
                let output = output_retrying_text_busy(
                    std::process::Command::new(user_bin.join("go"))
                        .args(["test", "./...", "argument with spaces"])
                        .env_clear()
                        .env("HOME", root.path())
                        .env("PATH", "/usr/bin:/bin")
                        .env("RCH_REQUIRE_REMOTE", strict)
                        .env("WITNESS", &witness),
                );
                assert_eq!(output.status.code(), Some(103), "{output:?}");
                assert!(
                    String::from_utf8_lossy(&output.stderr)
                        .contains("canonical go frontend unavailable")
                );
                assert!(
                    !witness.exists(),
                    "strict={strict}, nonexecutable={nonexecutable}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn bash_activation_rollback_restores_state_and_survives_prompt_and_child() {
        let root = tempfile::tempdir().unwrap();
        let env_dir = root.path().join(".rch");
        std::fs::create_dir_all(&env_dir).unwrap();
        std::fs::write(env_dir.join("env"), activation_script("sh").unwrap()).unwrap();
        std::fs::write(root.path().join("prior-env"), "export PRIOR_ENV_LOADED=1\n").unwrap();
        for initial in [
            "unset PROMPT_COMMAND BASH_ENV",
            "PROMPT_COMMAND=\": 'prior prompt'\"; BASH_ENV=; export PROMPT_COMMAND BASH_ENV",
            "PROMPT_COMMAND=(\": 'first'\" \": 'second'\"); BASH_ENV=\"$HOME/prior-env\"; export BASH_ENV",
            "PROMPT_COMMAND=\": 'unexported'\"; BASH_ENV=\"$HOME/prior-env\"",
        ] {
            let activation = activation_script("bash").unwrap();
            let source = format!(
                r#"set -eu
{initial}
before=$(declare -p PATH PROMPT_COMMAND BASH_ENV 2>/dev/null || :)
{activation}
{activation}
case "$PATH" in "$HOME/.rch/shims:"*) ;; *) exit 91 ;; esac
rch_deactivate
after=$(declare -p PATH PROMPT_COMMAND BASH_ENV 2>/dev/null || :)
[ "$before" = "$after" ] || {{ printf 'before=%s\nafter=%s\n' "$before" "$after" >&2; exit 92; }}
for prompt in "${{PROMPT_COMMAND[@]-}}"; do eval "$prompt"; done
[ "$PATH" = /usr/bin:/bin ] || exit 93
/bin/bash --noprofile --norc -c '[ "$PATH" = /usr/bin:/bin ] && ! declare -F _rch_prepend_shims >/dev/null'
! declare -F rch_deactivate >/dev/null
"#
            );
            let output = std::process::Command::new("/bin/bash")
                .args(["--noprofile", "--norc", "-c", &source])
                .env_clear()
                .env("HOME", root.path())
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            assert!(output.status.success(), "{initial}: {output:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn routing_readiness_requires_effective_resolution_for_every_installed_tool() {
        let root = tempfile::tempdir().unwrap();
        let shims = root.path().join(".rch/shims");
        let user_bin = root.path().join(".local/bin");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&user_bin).unwrap();
        write_exe(&shims.join("go"), &generic_shim_content("go").unwrap());
        write_exe(&shims.join("cargo"), &cargo_shim_body(true));
        write_exe(&user_bin.join("go"), "#!/bin/sh\nexit 0\n");
        let shadowed = std::env::join_paths([&user_bin, &shims]).unwrap();
        let status = execution_routing_status_in(&shims, &shadowed, root.path());
        assert!(
            !status.ready,
            "an active Cargo shim must not hide shadowed Go"
        );
        let go = status.tools.iter().find(|tool| tool.tool == "go").unwrap();
        assert_eq!(go.resolved_path.as_ref(), Some(&user_bin.join("go")));
        assert!(go.installed && go.executable && !go.intercepted);
        let active = std::env::join_paths([&shims, &user_bin]).unwrap();
        assert!(execution_routing_status_in(&shims, &active, root.path()).ready);
        write_exe(&user_bin.join("go"), &user_tool_wrap_body("go"));
        assert!(execution_routing_status_in(&shims, &shadowed, root.path()).ready);
        write_path_candidate(
            &shims.join("go"),
            generic_shim_content("go").unwrap().as_bytes(),
            false,
        );
        assert!(!execution_routing_status_in(&shims, &shadowed, root.path()).ready);
        assert!(
            !execution_routing_status_in(&root.path().join("absent"), &active, root.path()).ready
        );
    }

    #[cfg(unix)]
    #[test]
    fn login_shell_startup_path_is_measured_after_private_profile() {
        let root = tempfile::tempdir().unwrap();
        let shims = root.path().join(".rch/shims");
        let user_bin = root.path().join(".local/bin");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&user_bin).unwrap();
        write_exe(&shims.join("go"), &generic_shim_content("go").unwrap());
        write_exe(&user_bin.join("go"), "#!/bin/sh\nexit 0\n");
        let inherited =
            std::env::join_paths([&shims, Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
        for activated in [false, true] {
            let activation = if activated {
                activation_script("bash").unwrap()
            } else {
                String::new()
            };
            std::fs::write(
                root.path().join(".bash_profile"),
                format!("PATH=\"$HOME/.local/bin:$PATH\"\nexport PATH\n{activation}"),
            )
            .unwrap();
            // Real login-mode Bash, with only this run-owned profile loaded.
            // Never source the host's /etc/profile or the user's startup files.
            let output = std::process::Command::new("/bin/bash")
                .args([
                    "--noprofile",
                    "--norc",
                    "--login",
                    "-c",
                    ". \"$HOME/.bash_profile\"; printf '%s\\0' \"$PATH\"; command -v go",
                ])
                .env_clear()
                .env("HOME", root.path())
                .env("PATH", &inherited)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let (path, resolved) = output
                .stdout
                .split_at(output.stdout.iter().position(|b| *b == 0).unwrap());
            let path = std::ffi::OsStr::new(std::str::from_utf8(path).unwrap());
            let status = execution_routing_status_in(&shims, path, root.path());
            let go = status.tools.iter().find(|tool| tool.tool == "go").unwrap();
            assert_eq!(status.ready, activated);
            assert_eq!(go.intercepted, activated);
            assert_eq!(
                go.resolved_path.as_ref().unwrap().to_str().unwrap(),
                std::str::from_utf8(&resolved[1..]).unwrap().trim()
            );
        }
    }

    #[test]
    fn shim_body_preserves_loop_break_and_remote_refusal() {
        let body = cargo_shim_body(true);
        // Honors rch's own bypass and the missing-rch case up front.
        assert!(body.contains("RCH_CARGO_WRAPPER_BYPASS"));
        assert!(body.contains("command -v rch"));
        // rust-analyzer's JSON checks stay local.
        assert!(body.contains("--message-format"));
        // Offload set present.
        assert!(body.contains("build|b|test|t|check|c|clippy|bench|doc|nextest"));
        // Version marker present and parseable.
        assert_eq!(
            installed_shim_version_from_str(&body).as_deref(),
            Some(SHIM_VERSION)
        );
    }

    #[test]
    fn require_remote_toggles_fail_closed() {
        let closed = cargo_shim_body(true);
        let open = cargo_shim_body(false);
        assert!(closed.contains("RCH_REQUIRE_REMOTE=1"));
        assert!(closed.contains("RCH_QUEUE_WHEN_BUSY=1"));
        assert!(!open.contains("RCH_REQUIRE_REMOTE=1"));
        assert!(open.contains("rch exec -- cargo"));
    }

    #[test]
    fn shim_only_offloads_build_subcommands() {
        let body = cargo_shim_body(true);
        // The catch-all arm runs the real cargo for everything else.
        assert!(body.contains("*)\n    exec_local \"$@\" ;;"));
    }

    /// Observe the real rendered shim with inert executables. PATH contains
    /// only this fixture: no host Cargo, rustup, compiler or registry is used.
    #[cfg(unix)]
    fn packaging_invocation(
        strict: bool,
        args: &[&str],
        environment: &[(&str, &str)],
        rch_available: bool,
    ) -> std::process::Output {
        let root = tempfile::tempdir().unwrap();
        // A reachable manifest, so these argv-routing cases are not decided by
        // the no-manifest check (bd-y6jtw).
        std::fs::write(root.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let tools = root.path().join("tools with ' quotes");
        std::fs::create_dir(&tools).unwrap();
        let shim = root.path().join("cargo");
        write_exe(&shim, &cargo_shim_body(strict));
        let stub = r#"#!/bin/sh
printf '%s\n' "${0##*/}" >> "$RCH_SHIM_TEST_EVENTS"
printf '%s\000' "${0##*/}" "${CARGO_BUILD_JOBS-unset}" \
  "${RCH_REQUIRE_REMOTE-unset}" "${RCH_QUEUE_WHEN_BUSY-unset}" \
  "${RCH_SPEED_GATE_SHIM_PID-unset}" "$$" "$@"
exit "${RCH_SHIM_TEST_STATUS:-0}"
"#;
        for program in ["rch", "real-cargo", "rustup"] {
            if program != "rch" || rch_available {
                write_exe(&tools.join(program), stub);
            }
        }
        let events = root.path().join("events");
        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg(&shim)
            .args(args)
            .current_dir(root.path())
            .env_clear()
            .env("HOME", root.path())
            .env("PATH", &tools)
            .env("LC_ALL", "C")
            .env("RCH_REAL_CARGO", tools.join("real-cargo"))
            .env("RCH_SHIM_TEST_EVENTS", &events)
            .env("RCH_SPEED_GATE_SHIM_PID", "inherited-not-current");
        for (key, value) in environment {
            command.env(key, value);
        }
        let output = output_retrying_text_busy(&mut command);
        let events = match std::fs::read_to_string(events) {
            Ok(events) => events,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => panic!("read packaging invocation events: {error}"),
        };
        let router_refusal = strict && !rch_available;
        assert_eq!(
            events.lines().count(),
            usize::from(!router_refusal),
            "multiple execution routes: {events}"
        );
        if !router_refusal {
            assert!(output.stderr.is_empty(), "{output:?}");
        }
        output
    }

    #[cfg(unix)]
    fn packaging_fields(output: &std::process::Output) -> Vec<&str> {
        assert_eq!(output.stdout.last(), Some(&0), "{output:?}");
        std::str::from_utf8(&output.stdout)
            .unwrap()
            .split_terminator('\0')
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn packaging_verification_reaches_rch_without_rewriting_argv() {
        for strict in [true, false] {
            for args in [
                vec!["package"],
                vec!["package", "--locked", "--allow-dirty"],
                vec!["package", "--workspace", "--exclude", "other"],
                vec!["publish", "--dry-run"],
                vec!["publish", "-n"],
                vec!["publish", "--locked", "--registry", "staging", "--dry-run"],
                vec!["publish", "-n", "-pcrate", "-j2", "-Ffeature"],
                vec!["+nightly", "--color", "never", "publish", "--dry-run"],
                vec!["--config", "build.jobs=2", "--offline", "package"],
                vec![
                    "-Zunstable-options",
                    "package",
                    "--lockfile-path",
                    "scratch.lock",
                ],
            ] {
                let output = packaging_invocation(strict, &args, &[], true);
                assert!(output.status.success(), "{args:?}: {output:?}");
                let fields = packaging_fields(&output);
                assert_eq!(fields[0], "rch", "{args:?}");
                assert_eq!(
                    fields[1], "unset",
                    "offload must not acquire a local job cap"
                );
                let mut expected = vec!["exec", "--", "cargo"];
                expected.extend_from_slice(&args);
                assert_eq!(&fields[6..], expected.as_slice());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn packaging_publication_listing_and_ambiguous_forms_stay_local() {
        for args in [
            vec!["publish"],
            vec!["publish", "--registry", "staging"],
            vec!["publish", "--token", "fixture-token"],
            vec!["package", "--no-verify"],
            vec!["publish", "--dry-run", "--no-verify"],
            vec!["publish", "--no-verify", "-n"],
            vec!["package", "--list"],
            vec!["package", "-l"],
            vec!["package", "--help"],
            vec!["publish", "-n", "-h"],
            vec!["publish", "--dry-run=false"],
            vec!["publish", "--dry-run=true"],
            vec!["publish", "--", "--dry-run"],
            vec!["--", "publish", "-n"],
            vec!["publish", "--future-option", "--dry-run"],
            vec!["publish", "--dry-run", "--future-option"],
            vec!["publish", "-nq"],
            vec!["package", "positional"],
            vec!["package", "--manifest-path"],
            vec!["package", "--manifest-path="],
            vec!["--config", "", "publish", "--dry-run"],
            vec!["--config", "-n", "publish", "--dry-run"],
        ] {
            let output = packaging_invocation(true, &args, &[], true);
            assert!(output.status.success(), "{args:?}: {output:?}");
            let fields = packaging_fields(&output);
            assert_eq!(fields[0], "real-cargo", "{args:?}");
            assert_eq!(fields[1], "8");
            assert_eq!(&fields[6..], args.as_slice());
        }
    }

    #[cfg(unix)]
    #[test]
    fn packaging_option_values_never_enable_a_dry_run() {
        for flag in [
            "--index",
            "--registry",
            "--token",
            "--color",
            "--config",
            "-Z",
            "-C",
            "-p",
            "--package",
            "--exclude",
            "-F",
            "--features",
            "-j",
            "--jobs",
            "--target",
            "--target-dir",
            "-m",
            "--manifest-path",
            "--lockfile-path",
            "--message-format",
        ] {
            let inline = format!("{flag}=--dry-run");
            for args in [
                vec!["publish", flag, "--dry-run"],
                vec!["publish", flag, "-n"],
                vec!["publish", flag, "ordinary --dry-run text"],
                vec!["publish", &inline],
                vec!["publish", "--dry-run", flag, ""],
                vec!["publish", "--dry-run", flag, "-n"],
            ] {
                let output = packaging_invocation(true, &args, &[], true);
                assert!(output.status.success());
                let fields = packaging_fields(&output);
                assert_eq!(fields[0], "real-cargo", "{args:?}");
                assert_eq!(&fields[6..], args.as_slice());
            }
            let args = ["publish", flag, "fixture", "--dry-run"];
            let output = packaging_invocation(true, &args, &[], true);
            assert!(output.status.success());
            assert_eq!(packaging_fields(&output)[0], "rch", "{args:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn packaging_escape_hatches_keep_the_local_toolchain() {
        for cause in [
            vec![
                ("RCH_CARGO_WRAPPER_BYPASS", "1"),
                ("RCH_CARGO_WRAPPER_ORIGIN", "rch"),
            ],
            vec![("RCH_SHIM_LOCAL_IDE", "1")],
            vec![("RUSTC_WORKSPACE_WRAPPER", "/fake/clippy-driver")],
        ] {
            let args = ["publish", "--dry-run"];
            let output = packaging_invocation(true, &args, &cause, true);
            assert!(output.status.success());
            let fields = packaging_fields(&output);
            assert_eq!(fields[0], "real-cargo", "{cause:?}");
            assert_eq!(&fields[6..], &args);
            let args = ["+nightly", "publish", "--dry-run"];
            let output = packaging_invocation(true, &args, &cause, true);
            assert!(output.status.success());
            let fields = packaging_fields(&output);
            assert_eq!(fields[0], "rustup", "{cause:?}");
            assert_eq!(
                &fields[6..],
                &["run", "nightly", "cargo", "publish", "--dry-run"]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn packaging_offload_keeps_caller_placement_controls() {
        for strict in [true, false] {
            for caller in [None, Some(""), Some("0"), Some("1")] {
                let mut environment = vec![("RCH_QUEUE_WHEN_BUSY", "caller-queue")];
                if let Some(value) = caller {
                    environment.push(("RCH_REQUIRE_REMOTE", value));
                }
                let output = packaging_invocation(strict, &["package"], &environment, true);
                assert!(output.status.success());
                let fields = packaging_fields(&output);
                assert_eq!(fields[0], "rch");
                assert_eq!(
                    fields[2],
                    caller.unwrap_or(if strict { "1" } else { "unset" })
                );
                assert_eq!(fields[3], if strict { "1" } else { "caller-queue" });
                assert_eq!(
                    fields[4],
                    if strict && caller.is_none() {
                        fields[5]
                    } else {
                        "unset"
                    }
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn packaging_arguments_and_failure_status_survive_the_handoff() {
        let args = [
            "publish",
            "--dry-run",
            "--manifest-path",
            "dir with ' quote/Cargo.toml",
            "--config",
            "alias.note=\"$(echo not-executed); --no-verify\"",
        ];
        let output = packaging_invocation(true, &args, &[("RCH_SHIM_TEST_STATUS", "23")], true);
        assert_eq!(output.status.code(), Some(23));
        let fields = packaging_fields(&output);
        assert_eq!(fields[0], "rch");
        let mut expected = vec!["exec", "--", "cargo"];
        expected.extend_from_slice(&args);
        assert_eq!(&fields[6..], expected.as_slice());
    }

    #[cfg(unix)]
    #[test]
    fn packaging_missing_rch_preserves_policy_and_ide_formats_keep_the_local_route() {
        for args in [vec!["package"], vec!["publish", "--dry-run"]] {
            let output = packaging_invocation(true, &args, &[], false);
            assert_eq!(output.status.code(), Some(103));
            assert!(output.stdout.is_empty());
            assert!(String::from_utf8_lossy(&output.stderr).contains("rch executable unavailable"));

            let output = packaging_invocation(false, &args, &[], false);
            assert!(output.status.success());
            let fields = packaging_fields(&output);
            assert_eq!(fields[0], "real-cargo");
            assert_eq!(&fields[6..], args.as_slice());
        }
        let args = ["package", "--message-format=json-diagnostic-short"];
        let output = packaging_invocation(true, &args, &[], true);
        assert!(output.status.success());
        assert_eq!(packaging_fields(&output)[0], "real-cargo");
    }

    /// Execute a rendered shim body under `/bin/sh` in a sandbox and report
    /// whether it offloaded or ran the real cargo.
    ///
    /// String assertions cannot tell us what the script actually *does* — and a
    /// shell syntax error in a generated file would ship silently — so these
    /// tests run it for real against stub `rch` / `cargo` executables.
    #[cfg(unix)]
    fn write_exe(p: &Path, contents: &str) {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let mut f = std::fs::File::create(p).unwrap();
        f.write_all(contents.as_bytes()).unwrap();
        let mut perms = std::fs::metadata(p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(p, perms).unwrap();
    }

    /// `Command::output()` that retries `ETXTBSY`.
    ///
    /// `write_exe` closes its handle before returning, but a sibling test
    /// thread can fork while that handle is still open; until the child
    /// execs, the inherited descriptor keeps the file "busy" and executing
    /// it fails with `ExecutableFileBusy`. The window is microseconds and
    /// belongs to an unrelated test, so retry briefly instead of failing
    /// this one (seen as a different shim test each run on rch workers).
    #[cfg(unix)]
    fn output_retrying_text_busy(cmd: &mut std::process::Command) -> std::process::Output {
        let mut attempts = 0;
        loop {
            match cmd.output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 50 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                // The shim itself execs freshly written stubs (`rch`,
                // `real-cargo`), so the same race also surfaces inside the
                // child shell as exit 126 "Text file busy" (bd-04yji).
                Ok(output)
                    if output.status.code() == Some(126)
                        && String::from_utf8_lossy(&output.stderr).contains("Text file busy")
                        && attempts < 50 =>
                {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                result => return result.expect("spawn sandboxed shim"),
            }
        }
    }

    /// Create a unique sandbox carrying the shim plus the standard stubs
    /// (`rch` announces OFFLOAD, `real-cargo` announces LOCAL and the job cap),
    /// and return its dir. Tests needing more elaborate hosts (fake toolchains,
    /// a broken rustup proxy, a stub `rustc` for sysroot discovery) add their
    /// own stubs before [`exec_shim`].
    ///
    /// Sandboxes MUST be unique per invocation. Keying on (name, pid, args)
    /// alone collides whenever two tests exercise the same argv -- and since
    /// tests run in parallel threads of ONE process, the loser has its stub
    /// `real-cargo` deleted mid-run and fails with ENOENT/exit 127.
    #[cfg(unix)]
    fn shim_sandbox(body: &str, name: &str, args: &[&str]) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rch-shim-test-{}-{}-{}-{}",
            name,
            std::process::id(),
            args.join("_").replace(['/', '=', '-', ' '], ""),
            seq
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        write_exe(&dir.join(name), body);
        // Stubs: each announces which path was taken.
        // Each stub also reports the resolved job cap, so tests can prove the
        // local-parallelism guard fires on local paths and NOT on offload.
        // Existing assertions use starts_with(), so the suffix is safe.
        write_exe(
            &dir.join("rch"),
            "#!/bin/sh\necho OFFLOAD \"$@\" jobs=${CARGO_BUILD_JOBS:-unset}\n",
        );
        write_exe(
            &dir.join("real-cargo"),
            "#!/bin/sh\necho LOCAL \"$@\" jobs=${CARGO_BUILD_JOBS:-unset}\n",
        );
        dir
    }

    /// Run the sandboxed shim. `home` overrides $HOME so tier-4 resolution
    /// (`$HOME/.cargo/bin/cargo`) can be aimed at a stub instead of the real
    /// host layout. Hermetic: RCH_* hints and job knobs are scrubbed unless a
    /// test sets them via `env` (set-but-empty disables a tier).
    #[cfg(unix)]
    fn exec_shim(
        dir: &Path,
        name: &str,
        args: &[&str],
        env: &[(&str, &str)],
        home: Option<&Path>,
    ) -> std::process::Output {
        exec_shim_from(dir, name, args, env, home, None)
    }

    /// [`exec_shim`] from an explicit working directory (the shim's manifest
    /// reachability check reads the cwd and its ancestors).
    #[cfg(unix)]
    fn exec_shim_from(
        dir: &Path,
        name: &str,
        args: &[&str],
        env: &[(&str, &str)],
        home: Option<&Path>,
        cwd: Option<&Path>,
    ) -> std::process::Output {
        let mut cmd = std::process::Command::new(dir.join(name));
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        cmd.args(args)
            .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
            .env_remove("RCH_CARGO_WRAPPER_BYPASS")
            .env_remove("RCH_CARGO_WRAPPER_ORIGIN")
            .env_remove("RCH_SHIM_LOCAL_IDE")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("RCH_REQUIRE_REMOTE")
            .env_remove("RCH_SPEED_GATE_SHIM_PID")
            .env_remove("RCH_REAL_CARGO")
            .env_remove("RCH_SHIM_REAL_CARGO")
            .env_remove("RCH_SHIM_REAL_CARGO_CLIPPY")
            // Hosts set CARGO_BUILD_JOBS in /etc/environment; inheriting it
            // would make these assertions depend on where the suite runs.
            .env_remove("CARGO_BUILD_JOBS")
            .env_remove("RCH_LOCAL_MAX_JOBS");
        if let Some(h) = home {
            cmd.env("HOME", h);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        output_retrying_text_busy(&mut cmd)
    }

    /// Execute a rendered shim body under `/bin/sh` in a sandbox with the
    /// standard stub real-cargo pre-registered as both RCH_SHIM_REAL_CARGO
    /// targets (the toolchain-wrapper handoff), assert success, and return
    /// trimmed stdout.
    #[cfg(unix)]
    fn run_shim(body: &str, name: &str, args: &[&str], env: &[(&str, &str)]) -> String {
        let dir = shim_sandbox(body, name, args);
        let real = dir.join("real-cargo");
        let mut full: Vec<(&str, &str)> = vec![
            ("RCH_SHIM_REAL_CARGO", real.to_str().unwrap()),
            ("RCH_SHIM_REAL_CARGO_CLIPPY", real.to_str().unwrap()),
        ];
        full.extend_from_slice(env);
        let out = exec_shim(&dir, name, args, &full, None);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            out.status.success(),
            "shim exited {:?}; stderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Missing-router controls have a private PATH with no installed RCH,
    /// Cargo or compiler. The local sentinel records literal argv; it is not
    /// represented as a live remote compiler. No user shim is installed.
    #[cfg(unix)]
    fn missing_router_output(
        body: &str,
        args: &[&str],
        env: &[(&str, &str)],
        canonical: Option<&str>,
    ) -> std::process::Output {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write_exe(&root.join("cargo"), body);
        let real = root.join(REAL_CARGO_NAME);
        write_exe(&real, "#!/bin/sh\nprintf '%s\\0' LOCAL \"$@\"\n");
        // The toolchain wrapper legitimately needs dirname to find its sibling.
        std::os::unix::fs::symlink("/usr/bin/dirname", root.join("dirname")).unwrap();
        if let Some(canonical) = canonical {
            std::fs::create_dir_all(root.join(".rch/shims")).unwrap();
            write_exe(&root.join(".rch/shims/cargo"), canonical);
        }
        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg(root.join("cargo"))
            .args(args)
            .env_clear()
            .env("HOME", root)
            .env("PATH", root)
            .env("RCH_REAL_CARGO", &real)
            .env("RCH_SHIM_REAL_CARGO_CLIPPY", &real);
        for (key, value) in env {
            command.env(key, value);
        }
        output_retrying_text_busy(&mut command)
    }

    #[cfg(unix)]
    #[test]
    fn missing_router_respects_remote_only_instead_of_starting_local_builds() {
        for installed_strict in [false, true] {
            for (body, args) in [
                (
                    cargo_shim_body(installed_strict),
                    vec!["--locked", "test", "--", "two words", "$(literal)"],
                ),
                (
                    cargo_clippy_shim_body(installed_strict),
                    vec!["--all-targets"],
                ),
            ] {
                for policy in [
                    None,
                    Some("1"),
                    Some("TrUe"),
                    Some("YES"),
                    Some("on"),
                    Some("0"),
                ] {
                    let env = policy
                        .map(|v| vec![("RCH_REQUIRE_REMOTE", v)])
                        .unwrap_or_default();
                    let output = missing_router_output(&body, &args, &env, None);
                    let strict = policy.map_or(installed_strict, |value| value != "0");
                    if strict {
                        assert_eq!(
                            output.status.code(),
                            Some(103),
                            "strict missing-router leak: {installed_strict}/{policy:?}: {output:?}"
                        );
                        assert!(output.stdout.is_empty(), "local tool must never start");
                        assert!(
                            String::from_utf8_lossy(&output.stderr).contains("remote required")
                        );
                    } else {
                        assert!(output.status.success(), "{output:?}");
                        let fields = recorded_fields(&output);
                        assert_eq!(fields[0], b"LOCAL");
                        assert_eq!(
                            &fields[1..],
                            args.iter().map(|arg| arg.as_bytes()).collect::<Vec<_>>()
                        );
                    }
                }
            }
        }
        for args in [
            &["metadata"][..],
            &["--version"][..],
            &["--config", "test", "metadata"][..],
        ] {
            let output = missing_router_output(
                &cargo_shim_body(true),
                args,
                &[("RCH_REQUIRE_REMOTE", "1")],
                None,
            );
            assert!(
                output.status.success(),
                "non-build query must remain usable: {output:?}"
            );
            assert_eq!(recorded_fields(&output)[0], b"LOCAL");
        }
        for args in [
            &["+nightly", "--offline", "test"][..],
            &["--config=build.jobs=2", "check"][..],
        ] {
            let output = missing_router_output(
                &cargo_shim_body(true),
                args,
                &[("RCH_REQUIRE_REMOTE", "1")],
                None,
            );
            assert_eq!(output.status.code(), Some(103));
            assert!(output.stdout.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_remote_policy_blocks_local_build_hints_but_retains_worker_bypass() {
        for installed_strict in [false, true] {
            for hint in [
                vec![("RCH_SHIM_LOCAL_IDE", "1")],
                vec![("RUSTC_WORKSPACE_WRAPPER", "/test/clippy-driver")],
                vec![],
            ] {
                let mut env = vec![("RCH_REQUIRE_REMOTE", "1")];
                env.extend(hint);
                let output = record_shim(
                    &cargo_shim_body(installed_strict),
                    &argv_bytes(&["test", "--message-format=json-diagnostic-short"]),
                    &env,
                );
                assert_eq!(
                    output.status.code(),
                    Some(103),
                    "explicit remote-only must not run IDE/wrapper work locally: {output:?}"
                );
                assert!(output.stdout.is_empty());
            }
            for args in [vec!["clippy", "--all-targets"], vec!["--all-targets"]] {
                let output = record_shim(
                    &cargo_clippy_shim_body(installed_strict),
                    &argv_bytes(&args),
                    &[("RCH_REQUIRE_REMOTE", "true"), ("RCH_SHIM_LOCAL_IDE", "1")],
                );
                assert_eq!(output.status.code(), Some(103));
                assert!(output.stdout.is_empty());
            }
        }
        for body in [
            cargo_shim_body(true),
            cargo_clippy_shim_body(true),
            toolchain_wrap_body(),
        ] {
            let output = missing_router_output(
                &body,
                &["test", "--", "a b"],
                &[
                    ("RCH_REQUIRE_REMOTE", "1"),
                    ("RCH_CARGO_WRAPPER_BYPASS", "1"),
                    ("RCH_CARGO_WRAPPER_ORIGIN", "rch"),
                ],
                None,
            );
            assert!(
                output.status.success(),
                "owned worker bypass must not recurse: {output:?}"
            );
            assert_eq!(
                recorded_fields(&output),
                vec![b"LOCAL".as_slice(), b"test", b"--", b"a b"]
            );
        }
        let output = record_shim(
            &cargo_shim_body(true),
            &argv_bytes(&["--locked", "test"]),
            &[("RCH_REQUIRE_REMOTE", "1")],
        );
        assert!(output.status.success());
        assert_eq!(recorded_fields(&output)[0], b"RCH");
    }

    #[cfg(unix)]
    #[test]
    fn missing_toolchain_frontend_refuses_builds_and_preserves_canonical_policy() {
        let body = toolchain_wrap_body();
        assert!(
            body.len() < 8 * 1024,
            "installed wrapper version detection has a size bound"
        );
        for policy in [None, Some("1"), Some("0")] {
            let env = policy
                .map(|v| vec![("RCH_REQUIRE_REMOTE", v)])
                .unwrap_or_default();
            let output = missing_router_output(&body, &["test"], &env, None);
            if policy == Some("0") {
                assert!(output.status.success());
                assert_eq!(recorded_fields(&output)[0], b"LOCAL");
            } else {
                assert_eq!(
                    output.status.code(),
                    Some(103),
                    "missing canonical shim must not silently compile: {output:?}"
                );
                assert!(output.stdout.is_empty());
            }
        }
        for strict in [false, true] {
            let canonical = cargo_shim_body(strict);
            let output = missing_router_output(&body, &["--locked", "test"], &[], Some(&canonical));
            assert_eq!(
                output.status.code(),
                Some(if strict { 103 } else { 0 }),
                "canonical install policy must own missing-router fallback: {output:?}"
            );
        }
        let output =
            missing_router_output(&body, &["metadata"], &[("RCH_REQUIRE_REMOTE", "1")], None);
        assert!(output.status.success());
        assert_eq!(recorded_fields(&output)[0], b"LOCAL");
    }

    /// Run the standard sandboxed cargo shim from `cwd`; assert success and
    /// return the stub's trimmed stdout ("OFFLOAD ..." or "LOCAL ...").
    #[cfg(unix)]
    fn run_shim_from(body: &str, args: &[&str], cwd: &Path) -> String {
        let dir = shim_sandbox(body, "cargo", args);
        let real = dir.join("real-cargo");
        let env = [
            ("RCH_SHIM_REAL_CARGO", real.to_str().unwrap()),
            ("RCH_SHIM_REAL_CARGO_CLIPPY", real.to_str().unwrap()),
        ];
        let out = exec_shim_from(&dir, "cargo", args, &env, None, Some(cwd));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            out.status.success(),
            "shim exited {:?}; stderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A fresh directory under /tmp whose physical path has no `Cargo.toml` in
    /// it or any ancestor, or None if this host cannot provide one.
    #[cfg(unix)]
    fn manifestless_dir(tag: &str) -> Option<PathBuf> {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = Path::new("/tmp").join(format!(
            "rch-shim-nomanifest-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).ok()?;
        let physical = dir.join("sub").canonicalize().ok()?;
        if physical.ancestors().any(|a| a.join("Cargo.toml").exists()) {
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        }
        Some(dir)
    }

    /// bd-y6jtw: `cargo run -p x` typed in a directory with no Cargo.toml up to
    /// `/` reserved a worker and came back 30-90 s later as a retryable
    /// RCH-E415. The shim now hands it to the real cargo, which fails at once
    /// with its own "could not find `Cargo.toml`", for every offload route.
    #[cfg(unix)]
    #[test]
    fn build_with_no_reachable_manifest_runs_real_cargo() {
        let Some(root) = manifestless_dir("local") else {
            eprintln!("skipped: /tmp has a Cargo.toml ancestor on this host");
            return;
        };
        let cwd = root.join("sub");
        let body = cargo_shim_body(true);
        for args in [
            &["run", "--release", "-p", "flife-studio"][..],
            &["build"][..],
            &["check", "--message-format=json"][..],
            &["package"][..],
        ] {
            let out = run_shim_from(&body, args, &cwd);
            assert!(out.starts_with("LOCAL"), "{args:?} from {cwd:?}: {out}");
        }
        // Test runtime/toolchain resolution belongs to the worker even when
        // the controller has no manifest or usable Cargo installation.
        for args in [
            &["test", "--workspace"][..],
            &["test", "--", "--manifest-path", "x/Cargo.toml"][..],
        ] {
            let out = run_shim_from(&body, args, &cwd);
            assert!(out.starts_with("OFFLOAD"), "{args:?} from {cwd:?}: {out}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The manifest check must never keep a build local that cargo could run:
    /// an explicit manifest, `-C`, any `-Z` flag, or a Cargo.toml in an
    /// ancestor all keep the RCH route.
    #[cfg(unix)]
    #[test]
    fn manifest_hints_and_ancestor_manifests_still_offload() {
        let Some(root) = manifestless_dir("offload") else {
            eprintln!("skipped: /tmp has a Cargo.toml ancestor on this host");
            return;
        };
        let cwd = root.join("sub");
        let body = cargo_shim_body(true);
        for args in [
            &["build", "--manifest-path", "/elsewhere/Cargo.toml"][..],
            &["build", "--manifest-path=/elsewhere/Cargo.toml"][..],
            &["-C", "/elsewhere", "build"][..],
            &["-Zunstable-options", "build"][..],
            &["build", "-Z", "build-std"][..],
        ] {
            let out = run_shim_from(&body, args, &cwd);
            assert!(out.starts_with("OFFLOAD"), "{args:?} from {cwd:?}: {out}");
        }
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        let nested = root.join("sub/crates/a");
        std::fs::create_dir_all(&nested).unwrap();
        let out = run_shim_from(&body, &["build"], &nested);
        assert!(out.starts_with("OFFLOAD"), "ancestor manifest: {out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The regression this whole change exists for: a plain
    /// `--message-format=json` is what scripts, CI and lint gates pass, and
    /// shim v1 sent every one of them to a LOCAL build.
    #[cfg(unix)]
    #[test]
    fn plain_message_format_json_still_offloads() {
        let body = cargo_shim_body(true);
        let out = run_shim(&body, "cargo", &["check", "--message-format=json"], &[]);
        assert!(out.starts_with("OFFLOAD"), "expected offload, got: {out}");
    }

    /// rust-analyzer keeps its local build — it is identified by the rendered
    /// diagnostic formats, not by `--message-format` alone.
    #[cfg(unix)]
    #[test]
    fn rust_analyzer_diagnostic_formats_stay_local() {
        let body = cargo_shim_body(true);
        for fmt in [
            "--message-format=json-diagnostic-rendered-ansi",
            "--message-format=json-diagnostic-short",
        ] {
            let out = run_shim(&body, "cargo", &["check", fmt], &[]);
            assert!(out.starts_with("LOCAL"), "{fmt} should stay local: {out}");
        }
    }

    /// Offloading the inner `cargo check` that `cargo clippy` drives would drop
    /// the wrapper and silently produce check results instead of lints.
    #[cfg(unix)]
    #[test]
    fn workspace_wrapper_forces_local_so_clippy_lints_survive() {
        let body = cargo_shim_body(true);
        let out = run_shim(
            &body,
            "cargo",
            &["check"],
            &[("RUSTC_WORKSPACE_WRAPPER", "/usr/bin/clippy-driver")],
        );
        assert!(out.starts_with("LOCAL"), "expected local, got: {out}");
    }

    /// The trj meltdown of 2026-08-28: a repo `.cargo/config.toml` carrying
    /// `jobs = -1` outranks `~/.cargo/config.toml`, so a bypassed local build
    /// ran 127-wide on a 128-thread host and held 202GB of `rust-lld`. Every
    /// local fallback must cap `-j`; CARGO_BUILD_JOBS outranks all config files.
    #[cfg(unix)]
    #[test]
    fn local_fallbacks_cap_parallelism() {
        let body = cargo_shim_body(true);
        for (args, env) in [
            (
                vec!["build"],
                vec![
                    ("RCH_CARGO_WRAPPER_BYPASS", "1"),
                    ("RCH_CARGO_WRAPPER_ORIGIN", "rch"),
                ],
            ),
            (vec!["build"], vec![("RCH_SHIM_LOCAL_IDE", "1")]),
            (
                vec!["check"],
                vec![("RUSTC_WORKSPACE_WRAPPER", "/usr/bin/clippy-driver")],
            ),
            (
                vec!["check", "--message-format=json-diagnostic-short"],
                vec![],
            ),
            // Non-build subcommands still use the capped local path. `run`
            // now reaches RCH's existing cargo-run classification instead of bypassing it.
            (vec!["metadata"], vec![]),
        ] {
            let out = run_shim(&body, "cargo", &args, &env);
            assert!(out.starts_with("LOCAL"), "{args:?} should be local: {out}");
            assert!(
                out.ends_with("jobs=8"),
                "{args:?} must cap local parallelism, got: {out}"
            );
        }
    }

    /// The cap must NOT leak onto the offload path — workers do their own slot
    /// accounting and capping them at 8 would throttle the whole fleet.
    #[cfg(unix)]
    #[test]
    fn offload_path_is_not_capped() {
        let body = cargo_shim_body(true);
        let out = run_shim(&body, "cargo", &["build"], &[]);
        assert!(out.starts_with("OFFLOAD"), "expected offload, got: {out}");
        assert!(
            out.ends_with("jobs=unset"),
            "offload must not inherit the local cap, got: {out}"
        );
    }

    /// An explicit CARGO_BUILD_JOBS is the operator's call and always wins;
    /// RCH_LOCAL_MAX_JOBS retunes the default without editing the shim.
    #[cfg(unix)]
    #[test]
    fn explicit_job_settings_win_over_the_default_cap() {
        let body = cargo_shim_body(true);
        let out = run_shim(
            &body,
            "cargo",
            &["build"],
            &[
                ("RCH_CARGO_WRAPPER_BYPASS", "1"),
                ("RCH_CARGO_WRAPPER_ORIGIN", "rch"),
                ("CARGO_BUILD_JOBS", "64"),
            ],
        );
        assert!(out.ends_with("jobs=64"), "explicit value must win: {out}");

        let out = run_shim(
            &body,
            "cargo",
            &["build"],
            &[
                ("RCH_CARGO_WRAPPER_BYPASS", "1"),
                ("RCH_CARGO_WRAPPER_ORIGIN", "rch"),
                ("RCH_LOCAL_MAX_JOBS", "16"),
            ],
        );
        assert!(out.ends_with("jobs=16"), "override must apply: {out}");
    }

    /// The clippy shim has the same two local paths and the same obligation.
    #[cfg(unix)]
    #[test]
    fn clippy_shim_local_paths_cap_parallelism() {
        let body = cargo_clippy_shim_body(true);
        for (args, env) in [
            (
                vec!["--version"],
                vec![
                    ("RCH_CARGO_WRAPPER_BYPASS", "1"),
                    ("RCH_CARGO_WRAPPER_ORIGIN", "rch"),
                ],
            ),
            // Invoked BY cargo as a subcommand: outer cargo already decided.
            (vec!["clippy", "--workspace"], vec![]),
        ] {
            let out = run_shim(&body, "cargo-clippy", &args, &env);
            assert!(out.starts_with("LOCAL"), "{args:?} should be local: {out}");
            assert!(out.ends_with("jobs=8"), "{args:?} must cap: {out}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_ide_escape_hatch_forces_local() {
        let body = cargo_shim_body(true);
        let out = run_shim(&body, "cargo", &["build"], &[("RCH_SHIM_LOCAL_IDE", "1")]);
        assert!(out.starts_with("LOCAL"), "expected local, got: {out}");
    }

    #[cfg(unix)]
    fn selected_local_output(args: &[&str], extras: &[(&str, &str)]) -> std::process::Output {
        let dir = shim_sandbox(&cargo_shim_body(true), "cargo", &[]);
        write_exe(
            &dir.join("rustup"),
            "#!/bin/sh\nprintf '%s\\000' \"${RCH_CARGO_WRAPPER_BYPASS:-unset}\" \"${CARGO_BUILD_JOBS:-unset}\" \"$@\"\nexit \"${RUSTUP_STATUS:-0}\"\n",
        );
        let wrong = dir.join("real-cargo");
        let mut env = vec![
            ("RCH_REAL_CARGO", wrong.to_str().unwrap()),
            ("RCH_SHIM_REAL_CARGO", wrong.to_str().unwrap()),
            ("RUSTUP_TOOLCHAIN", "wrong-ambient"),
        ];
        env.extend_from_slice(extras);
        exec_shim(&dir, "cargo", args, &env, Some(&dir))
    }

    #[cfg(unix)]
    #[test]
    fn selected_toolchain_preserves_local_builds_and_owned_test_bypass() {
        for subcommand in ["build", "test"] {
            let args = [
                "+nightly",
                "--offline",
                subcommand,
                "--",
                "",
                "a\nb",
                "$(false)",
            ];
            for cause in [
                vec![
                    ("RCH_CARGO_WRAPPER_BYPASS", "1"),
                    ("RCH_CARGO_WRAPPER_ORIGIN", "rch"),
                ],
                vec![("RCH_SHIM_LOCAL_IDE", "1")],
                vec![("RUSTC_WORKSPACE_WRAPPER", "/clippy-driver")],
            ] {
                for (setting, cap) in [
                    (("RCH_LOCAL_MAX_JOBS", "8"), "8"),
                    (("RCH_LOCAL_MAX_JOBS", "3"), "3"),
                    (("CARGO_BUILD_JOBS", "19"), "19"),
                ] {
                    let mut extras = cause.clone();
                    extras.push(setting);
                    let out = selected_local_output(&args, &extras);
                    if subcommand == "test" && !cause.contains(&("RCH_CARGO_WRAPPER_ORIGIN", "rch"))
                    {
                        assert_eq!(out.status.code(), Some(103), "{cause:?}: {out:?}");
                        assert!(out.stdout.is_empty());
                        continue;
                    }
                    assert!(out.status.success(), "{cause:?}: {:?}", out.stderr);
                    let mut expected = vec!["1", cap, "run", "nightly", "cargo"];
                    expected.extend_from_slice(&args[1..]);
                    expected.push("");
                    assert_eq!(out.stdout, expected.join("\0").as_bytes());
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn selected_toolchain_handles_local_queries_and_preserves_rustup_failure() {
        for tail in [
            vec!["--version"],
            vec!["check", "--message-format=json-diagnostic-short"],
        ] {
            let mut args = vec!["+custom"];
            args.extend_from_slice(&tail);
            let out = selected_local_output(&args, &[]);
            assert!(out.status.success());
            let mut expected = vec!["1", "8", "run", "custom", "cargo"];
            expected.extend(tail);
            expected.push("");
            assert_eq!(out.stdout, expected.join("\0").as_bytes());
        }
        let out = selected_local_output(
            &["+absent", "build"],
            &[("RCH_SHIM_LOCAL_IDE", "1"), ("RUSTUP_STATUS", "67")],
        );
        assert_eq!(out.status.code(), Some(67));
        assert_eq!(out.stdout, b"1\x008\x00run\x00absent\x00cargo\x00build\x00");
    }

    #[cfg(unix)]
    #[test]
    fn unavailable_rustup_or_empty_selector_cannot_use_the_default_compiler() {
        let dir = shim_sandbox(&cargo_shim_body(true), "cargo", &[]);
        for (selector, expected_code) in [("+nightly", 127), ("+", 2)] {
            let out = std::process::Command::new("/bin/sh")
                .arg(dir.join("cargo"))
                .args([selector, "build"])
                .env_clear()
                .env("PATH", &dir)
                .env("HOME", &dir)
                .env("RCH_SHIM_LOCAL_IDE", "1")
                .env("RCH_REAL_CARGO", dir.join("real-cargo"))
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(expected_code));
            assert!(
                out.stdout.is_empty(),
                "an unrelated real Cargo was executed"
            );
            assert!(!out.stderr.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn selected_local_toolchain_reentry_uses_the_real_wrapped_toolchain() {
        let dir = shim_sandbox(&cargo_shim_body(true), "cargo", &[]);
        let toolchain = dir.join(".rustup/toolchains/selected/bin");
        let canonical = dir.join(".rch/shims");
        std::fs::create_dir_all(&toolchain).unwrap();
        std::fs::create_dir_all(&canonical).unwrap();
        write_exe(&canonical.join("cargo"), &cargo_shim_body(true));
        write_exe(&toolchain.join("cargo"), &toolchain_wrap_body());
        write_exe(
            &toolchain.join("cargo-rch-real"),
            "#!/bin/sh\nexec rustc \"$@\"\n",
        );
        write_exe(
            &toolchain.join("rustc"),
            "#!/bin/sh\nprintf '%s\\000' SELECTED \"${RCH_CARGO_WRAPPER_BYPASS:-unset}\" \"${CARGO_BUILD_JOBS:-unset}\" \"$@\"\n",
        );
        write_exe(
            &dir.join("rustc"),
            "#!/bin/sh\necho WRONG-COMPILER\nexit 91\n",
        );
        write_exe(
            &dir.join("rustup"),
            r#"#!/bin/sh
[ "$1" = run ] && [ "$2" = selected ] && [ "$3" = cargo ] || exit 92
shift 3
exec "$HOME/.rustup/toolchains/selected/bin/cargo" "$@"
"#,
        );
        let out = exec_shim(
            &dir,
            "cargo",
            &["+selected", "build", "--locked"],
            &[
                ("RCH_SHIM_LOCAL_IDE", "1"),
                ("RUSTUP_TOOLCHAIN", "wrong-ambient"),
            ],
            Some(&dir),
        );
        assert!(out.status.success(), "{:?}", out.stderr);
        assert_eq!(out.stdout, b"SELECTED\x001\x008\x00build\x00--locked\x00");
        assert!(out.stderr.is_empty());
    }

    /// Execute the production command builder and generated dual-role shims.
    /// Rustup alone is a fixture: it models the documented direct handoff.
    /// The final executable is the real Cargo that compiled this test; only
    /// --version runs, without a project, registry, compiler, or remote worker.
    #[cfg(unix)]
    #[test]
    fn managed_toolchain_handoff_runs_real_cargo_without_a_proxy_selector() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let bin = root.join("toolchain with 'quotes'/bin");
        let shims = root.join(".rch/shims");
        let tools = root.join("tools");
        for path in [&bin, &shims, &tools] {
            std::fs::create_dir_all(path).unwrap();
        }
        let direct = bin.join("cargo");
        write_exe(&direct, &toolchain_wrap_body());
        write_exe(&shims.join("cargo"), &cargo_shim_body(true));
        std::os::unix::fs::symlink(env!("CARGO"), bin.join(REAL_CARGO_NAME)).unwrap();
        write_exe(&tools.join("rch"), "#!/bin/sh\nexit 93\n");
        write_exe(
            &tools.join("rustup"),
            r#"#!/bin/sh
[ "$1" = run ] && [ "$2" = selected ] || exit 92
case "$3" in
    cargo) program=$RCH_SELECTED_CARGO ;;
    "$RCH_SELECTED_CARGO") program=$3 ;;
    *) exit 91 ;;
esac
printf '%s\000' "$2" >> "$RCH_SELECTOR_LOG"
RUSTUP_TOOLCHAIN=$2
export RUSTUP_TOOLCHAIN
shift 3
exec "$program" "$@"
"#,
        );
        let selected = root.join("selected.log");
        let run = |command: &str| {
            std::process::Command::new("/bin/sh")
                .args(["-c", command])
                .current_dir(root)
                .env_clear()
                .env("HOME", root)
                .env(
                    "PATH",
                    format!("{}:{}:/usr/bin:/bin", shims.display(), tools.display()),
                )
                .env("RCH_REQUIRE_REMOTE", "1")
                .env("RCH_CARGO_WRAPPER_BYPASS", "1")
                .env("RCH_CARGO_WRAPPER_ORIGIN", "rch")
                .env("RCH_SELECTED_CARGO", &direct)
                .env("RCH_SELECTOR_LOG", &selected)
                .output()
                .unwrap()
        };

        // The old renderer passed the proxy-only selector to real Cargo.
        // This counterexample must fail even though authenticated --version
        // probes of the same direct shim succeed.
        let broken = run("rustup run selected cargo +selected --version");
        assert_eq!(broken.status.code(), Some(101), "{broken:?}");
        assert!(String::from_utf8_lossy(&broken.stderr).contains("no such command"));
        let version = run("rustup run selected cargo --version");
        assert!(version.status.success(), "{version:?}");
        assert!(version.stdout.starts_with(b"cargo "));

        let inherited = rch_common::ToolchainInfo::new("wrong-ambient", None, "");
        let direct_command = format!(
            "env 'RUSTUP_TOOLCHAIN=wrong-env' {} '+selected' --version",
            shell_escape::escape(std::borrow::Cow::Borrowed(direct.to_str().unwrap()))
        );
        for command in [
            "cargo +selected --version",
            "env 'RUSTUP_TOOLCHAIN=wrong-env' 'cargo' '+selected' --version",
            direct_command.as_str(),
        ] {
            let rendered = rch_common::wrap_command_with_toolchain(command, Some(&inherited));
            let output = run(&rendered);
            assert!(output.status.success(), "{rendered}: {output:?}");
            assert_eq!(output.stdout, version.stdout);
        }
        let proxy_command = "cargo +selected --version";
        let unwrapped = rch_common::wrap_command_with_toolchain(proxy_command, None);
        assert_eq!(unwrapped, proxy_command);
        let output = run(&unwrapped);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, version.stdout);
        assert_eq!(std::fs::read(selected).unwrap(), b"selected\0".repeat(6));
    }

    /// Exercise the generated POSIX shell, not a second routing model. The
    /// boundary stubs record NUL-delimited arguments and policy; no compiler,
    /// installed shim, worker, or process-global environment is touched.
    #[cfg(unix)]
    fn record_shim(
        body: &str,
        args: &[std::ffi::OsString],
        env: &[(&str, &str)],
    ) -> std::process::Output {
        record_shim_with_stub(
            body,
            args,
            env,
            concat!(
                "#!/bin/sh\n",
                "printf '%s\\0' RCH \"${RCH_REQUIRE_REMOTE:-unset}\" ",
                "\"${RCH_QUEUE_WHEN_BUSY:-unset}\" \"${CARGO_BUILD_JOBS:-unset}\"\n",
                "printf '%s\\0' \"$@\"\n",
                "exit \"${STUB_RCH_EXIT:-0}\"\n",
            ),
        )
    }

    #[cfg(unix)]
    fn record_shim_with_stub(
        body: &str,
        args: &[std::ffi::OsString],
        env: &[(&str, &str)],
        rch_stub: &str,
    ) -> std::process::Output {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write_exe(&root.join("shim"), body);
        write_exe(&root.join("rch"), rch_stub);
        write_exe(
            &root.join("real-cargo"),
            "#!/bin/sh\nprintf '%s\\0' LOCAL \"${CARGO_BUILD_JOBS:-unset}\"\nif [ \"$#\" -gt 0 ]; then printf '%s\\0' \"$@\"; fi\n",
        );
        // Model only Rustup's explicit handoff, without inspecting installed
        // toolchains. The selected Cargo receives no +toolchain pseudo-command.
        write_exe(
            &root.join("rustup"),
            "#!/bin/sh\n[ \"$1\" = run ] && [ \"$3\" = cargo ] || exit 92\nRUSTUP_TOOLCHAIN=$2\nexport RUSTUP_TOOLCHAIN\nshift 3\nexec \"$HOME/real-cargo\" \"$@\"\n",
        );
        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg(root.join("shim"))
            .args(args)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .env("HOME", root)
            .env("RCH_SHIM_REAL_CARGO", root.join("real-cargo"))
            .env("RCH_SHIM_REAL_CARGO_CLIPPY", root.join("real-cargo"));
        for (name, value) in env {
            command.env(name, value);
        }
        output_retrying_text_busy(&mut command)
    }

    #[cfg(unix)]
    fn argv_bytes(args: &[&str]) -> Vec<std::ffi::OsString> {
        args.iter()
            .map(|arg| std::ffi::OsString::from(*arg))
            .collect()
    }

    #[cfg(unix)]
    fn recorded_fields(output: &std::process::Output) -> Vec<&[u8]> {
        let mut fields: Vec<_> = output.stdout.split(|byte| *byte == 0).collect();
        assert_eq!(fields.pop(), Some(&b""[..]), "unterminated argument record");
        fields
    }

    #[cfg(unix)]
    const PLACEMENT_STUB: &str = r#"#!/bin/sh
printf '%s\0' "${RCH_REQUIRE_REMOTE-unset}" "${RCH_SPEED_GATE_SHIM_PID-unset}" "$$" "${RCH_QUEUE_WHEN_BUSY-unset}" "${RCH_WORKER-unset}" "${RCH_FORCE_REMOTE-unset}" "${CARGO_BUILD_JOBS-unset}"
printf '%s\0' "$@"
exit "${STUB_RCH_EXIT:-0}"
"#;

    #[cfg(unix)]
    #[test]
    fn both_shims_preserve_caller_policy_and_mark_only_default_injections() {
        for strict in [false, true] {
            for (body, args) in [
                (cargo_shim_body(strict), vec!["--locked", "build"]),
                (cargo_clippy_shim_body(strict), vec!["--all-targets"]),
            ] {
                for required in [
                    None,
                    Some(""),
                    Some("0"),
                    Some("false"),
                    Some("1"),
                    Some("TRUE"),
                ] {
                    let mut env = vec![("RCH_SPEED_GATE_SHIM_PID", "stale")];
                    if let Some(required) = required {
                        env.push(("RCH_REQUIRE_REMOTE", required));
                    }
                    let output =
                        record_shim_with_stub(&body, &argv_bytes(&args), &env, PLACEMENT_STUB);
                    assert!(output.status.success(), "{output:?}");
                    let fields = recorded_fields(&output);
                    let injected = strict && required.is_none();
                    let expected = required.unwrap_or(if injected { "1" } else { "unset" });
                    assert_eq!(fields[0], expected.as_bytes());
                    if injected {
                        assert_eq!(fields[1], fields[2], "exec must retain the marker's PID");
                        let pid = std::str::from_utf8(fields[2])
                            .unwrap()
                            .parse::<u32>()
                            .unwrap();
                        assert!(pid > 0);
                    } else {
                        assert_eq!(fields[1], b"unset", "caller values must not be marked");
                    }
                    let queue = if strict { "1" } else { "unset" };
                    assert_eq!(fields[3], queue.as_bytes());
                    assert_eq!(
                        fields[6], b"unset",
                        "local job caps must not leak into offload"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_caller_value_cannot_reuse_a_matching_inherited_marker() {
        for strict in [false, true] {
            for (body, args) in [
                (cargo_shim_body(strict), vec!["build", "--release"]),
                (cargo_clippy_shim_body(strict), vec!["--all-targets"]),
            ] {
                // Match this very process's PID, not merely an obviously stale
                // value. The shim must clear it because the caller set policy.
                let body = format!(
                    "RCH_REQUIRE_REMOTE=1\nRCH_SPEED_GATE_SHIM_PID=$$\nexport RCH_REQUIRE_REMOTE RCH_SPEED_GATE_SHIM_PID\n{body}"
                );
                let output = record_shim_with_stub(&body, &argv_bytes(&args), &[], PLACEMENT_STUB);
                assert!(output.status.success(), "{output:?}");
                let fields = recorded_fields(&output);
                assert_eq!(fields[0], b"1");
                assert_eq!(fields[1], b"unset");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn placement_handoff_retains_worker_force_remote_arguments_and_refusal_exit() {
        for (body, args, command) in [
            (
                cargo_shim_body(true),
                vec!["+nightly", "build", "--release"],
                vec!["cargo"],
            ),
            (
                cargo_clippy_shim_body(true),
                vec!["--all-targets"],
                vec!["cargo", "clippy"],
            ),
        ] {
            for exit in ["1", "101", "103", "137"] {
                let output = record_shim_with_stub(
                    &body,
                    &argv_bytes(&args),
                    &[
                        ("RCH_REQUIRE_REMOTE", "1"),
                        ("RCH_WORKER", "vmi1153651"),
                        ("RCH_FORCE_REMOTE", "1"),
                        ("STUB_RCH_EXIT", exit),
                    ],
                    PLACEMENT_STUB,
                );
                assert_eq!(output.status.code(), Some(exit.parse().unwrap()));
                let fields = recorded_fields(&output);
                assert_eq!(fields[0], b"1");
                assert_eq!(fields[1], b"unset");
                assert_eq!(fields[4], b"vmi1153651");
                assert_eq!(fields[5], b"1");
                let expected: Vec<_> = ["exec", "--"]
                    .into_iter()
                    .chain(command.iter().copied())
                    .chain(args.iter().copied())
                    .map(str::as_bytes)
                    .collect();
                assert_eq!(&fields[7..], expected);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn global_options_and_toolchain_selectors_reach_rch_with_original_arguments() {
        let cases: &[&[&str]] = &[
            &["+nightly", "build", "--release"],
            &["+1.90.0", "--offline", "test", "--", "--nocapture"],
            &["--color", "never", "--locked", "check"],
            &["--config", "build.jobs=2", "build"],
            &["--config=build.jobs=2", "-vvv", "clippy"],
            &["+nightly", "-Z", "unstable-options", "build"],
            &[
                "+nightly",
                "-Zunstable-options",
                "-C",
                "/selected/project",
                "build",
            ],
            &["--", "build"],
        ];
        for args in cases {
            let command = shell_words::join(std::iter::once("cargo").chain(args.iter().copied()));
            assert!(
                rch_common::classify_command(&command).is_compilation,
                "{command}"
            );
            let output = record_shim(&cargo_shim_body(true), &argv_bytes(args), &[]);
            assert!(output.status.success(), "{:?}: {:?}", args, output);
            let fields = recorded_fields(&output);
            assert_eq!(
                &fields[..7],
                &[
                    b"RCH".as_slice(),
                    b"1",
                    b"1",
                    b"unset",
                    b"exec",
                    b"--",
                    b"cargo"
                ]
            );
            assert_eq!(
                &fields[7..],
                args.iter().map(|arg| arg.as_bytes()).collect::<Vec<_>>()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn cargo_single_file_packages_preserve_local_builds_and_refuse_required_tests() {
        let cases: &[&[&str]] = &[
            &["-Zscript", "check", "--manifest-path", "scripts/example.rs"],
            &[
                "+nightly",
                "-Z",
                "script",
                "test",
                "--manifest-path",
                "script.rs",
            ],
            &["build", "-Zscript", "--manifest-path=script.rs"],
            &["clippy", "-Z", "script", "--manifest-path", "script.rs"],
            &["-Z=script", "build", "--manifest-path", "script.rs"],
            &["-Zscript=yes", "check", "--manifest-path", "script.rs"],
            &["-Zscript", "check", "-m", "scripts/example.rs"],
            &["+nightly", "-Z", "script", "test", "-mscripts/example.rs"],
            &["build", "-m=scripts/example.rs"],
            &["clippy", "-m", "scripts/a file with ' quotes.rs"],
            &["check", "-mscripts/a file with ' quotes.rs"],
            &["check", "-m=scripts/a file with ' quotes.rs"],
            &["check", "-qm", "scripts/example.rs"],
            &["check", "-qmscripts/example.rs"],
            &["check", "-vvm=scripts/example.rs"],
            &["check", "-rm", "scripts/example.rs"],
            &["package", "-m", "scripts/example.rs"],
            &["publish", "--dry-run", "-mscripts/example.rs"],
            &[
                "check",
                "--manifest-path",
                "scripts/a file with ' quotes.rs",
            ],
            &["check", "--manifest-path=scripts/a file with ' quotes.rs"],
            &["--", "check", "--manifest-path", "script.rs"],
            &["+nightly", "scripts/example.rs", "--", "payload"],
        ];
        for strict in [false, true] {
            for args in cases {
                let command =
                    shell_words::join(std::iter::once("cargo").chain(args.iter().copied()));
                assert!(
                    !rch_common::classify_command(&command).is_compilation,
                    "{command}"
                );
                let output = record_shim(&cargo_shim_body(strict), &argv_bytes(args), &[]);
                if strict && args.contains(&"test") {
                    assert_eq!(output.status.code(), Some(103), "{args:?}: {output:?}");
                    assert!(output.stdout.is_empty());
                    continue;
                }
                assert!(output.status.success(), "{args:?}: {output:?}");
                assert!(output.stderr.is_empty(), "{output:?}");
                let fields = recorded_fields(&output);
                assert_eq!(&fields[..2], &[b"LOCAL".as_slice(), b"8"], "{args:?}");
                let expected = if args.first().is_some_and(|arg| arg.starts_with('+')) {
                    &args[1..]
                } else {
                    args
                };
                assert_eq!(
                    &fields[2..],
                    expected
                        .iter()
                        .map(|arg| arg.as_bytes())
                        .collect::<Vec<_>>()
                );
            }
        }
        let output = packaging_invocation(
            true,
            &[
                "+nightly",
                "-Zscript",
                "check",
                "--manifest-path",
                "script.rs",
            ],
            &[("RCH_SHIM_TEST_STATUS", "101"), ("CARGO_BUILD_JOBS", "2")],
            true,
        );
        assert_eq!(output.status.code(), Some(101));
        let fields = packaging_fields(&output);
        assert_eq!(&fields[..3], &["rustup", "2", "unset"]);
        assert_eq!(&fields[6..9], &["run", "nightly", "cargo"]);
    }

    #[cfg(unix)]
    #[test]
    fn cargo_single_file_packages_honor_explicit_remote_only_policy() {
        for strict in [false, true] {
            for (body, args) in [
                (
                    cargo_shim_body(strict),
                    vec!["-Zscript", "check", "--manifest-path", "script.rs"],
                ),
                (
                    cargo_shim_body(strict),
                    vec!["+nightly", "test", "--manifest-path=script.rs"],
                ),
                (
                    cargo_clippy_shim_body(strict),
                    vec!["-Z", "script", "--manifest-path", "script.rs"],
                ),
                (
                    cargo_shim_body(strict),
                    vec!["-Zscript", "check", "-m", "script.rs"],
                ),
                (cargo_shim_body(strict), vec!["test", "-mscript.rs"]),
                (cargo_shim_body(strict), vec!["check", "-vvm=script.rs"]),
                (cargo_clippy_shim_body(strict), vec!["-m=script.rs"]),
                (cargo_clippy_shim_body(strict), vec!["-vm", "script.rs"]),
            ] {
                for remote in ["1", "true", "TRUE", "yes", "on"] {
                    let output =
                        record_shim(&body, &argv_bytes(&args), &[("RCH_REQUIRE_REMOTE", remote)]);
                    assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
                    assert!(
                        output.stdout.is_empty(),
                        "neither local Cargo nor RCH may execute"
                    );
                    assert!(
                        String::from_utf8_lossy(&output.stderr)
                            .contains("single-file Rust packages")
                    );
                }
                for remote in ["", "0", "false", "FALSE", "no", "off"] {
                    let output =
                        record_shim(&body, &argv_bytes(&args), &[("RCH_REQUIRE_REMOTE", remote)]);
                    assert!(output.status.success(), "{args:?}: {output:?}");
                    assert_eq!(recorded_fields(&output)[0], b"LOCAL");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn cargo_and_direct_clippy_shims_preserve_local_effects() {
        for strict in [false, true] {
            for (body, args, expected) in [
                (
                    cargo_shim_body(strict),
                    vec!["+nightly", "-q", "clippy", "--fix"],
                    vec!["-q", "clippy", "--fix"],
                ),
                (
                    cargo_shim_body(strict),
                    vec!["--config", "alias.x='doc'", "doc", "--open"],
                    vec!["--config", "alias.x='doc'", "doc", "--open"],
                ),
                (
                    cargo_shim_body(strict),
                    vec!["xwin", "clippy", "--fix"],
                    vec!["xwin", "clippy", "--fix"],
                ),
                (
                    cargo_clippy_shim_body(strict),
                    vec!["--fix", "--allow-dirty"],
                    vec!["clippy", "--fix", "--allow-dirty"],
                ),
                (
                    cargo_clippy_shim_body(strict),
                    vec!["clippy", "--fix"],
                    vec!["clippy", "--fix"],
                ),
            ] {
                let args = argv_bytes(&args);
                let output = record_shim(&body, &args, &[]);
                assert!(output.status.success(), "{output:?}");
                let fields = recorded_fields(&output);
                assert_eq!(&fields[..2], &[b"LOCAL".as_slice(), b"8"]);
                assert_eq!(
                    &fields[2..],
                    expected
                        .iter()
                        .map(|arg| arg.as_bytes())
                        .collect::<Vec<_>>()
                );

                let output = record_shim(&body, &args, &[("RCH_REQUIRE_REMOTE", "1")]);
                assert_eq!(output.status.code(), Some(1));
                assert!(output.stdout.is_empty());
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains("requires local execution")
                );
            }
        }
        for (body, args) in [
            (cargo_shim_body(true), vec!["clippy", "--", "--fix"]),
            (cargo_shim_body(true), vec!["run", "--", "doc", "--open"]),
            (cargo_clippy_shim_body(true), vec!["--", "--fix"]),
        ] {
            let output = record_shim(&body, &argv_bytes(&args), &[]);
            assert!(output.status.success(), "{output:?}");
            assert_eq!(recorded_fields(&output)[0], b"RCH");
        }
    }

    #[cfg(unix)]
    #[test]
    fn cargo_export_paths_preserve_argv_and_honor_explicit_remote_only() {
        for strict in [false, true] {
            let shim = cargo_shim_body(strict);
            for args in [
                vec!["build", "--artifact-dir", "relative dist"],
                vec!["b", "--out-dir=/caller/archive"],
                vec!["-Z", "unstable-options", "build", "--artifact-dir=../out"],
                vec!["xwin", "build", "--out-dir", "dist"],
                vec!["zigbuild", "--artifact-dir=release files"],
            ] {
                let bytes = argv_bytes(&args);
                let output = record_shim(&shim, &bytes, &[]);
                assert!(output.status.success(), "{args:?}: {output:?}");
                let fields = recorded_fields(&output);
                assert_eq!(&fields[..2], &[b"LOCAL".as_slice(), b"8"]);
                assert_eq!(
                    &fields[2..],
                    args.iter().map(|arg| arg.as_bytes()).collect::<Vec<_>>()
                );
                let refused = record_shim(&shim, &bytes, &[("RCH_REQUIRE_REMOTE", "1")]);
                assert_eq!(refused.status.code(), Some(1));
                assert!(refused.stdout.is_empty());
                assert!(
                    String::from_utf8_lossy(&refused.stderr)
                        .contains("caller-local artifact directory")
                );
            }
            for args in [
                vec!["build", "--target-dir=normal"],
                vec!["build", "--features", "--artifact-dir=decoy"],
                vec!["build", "-qvp", "--out-dir", "--release"],
                vec!["run", "--", "--out-dir", "program-output"],
            ] {
                let output = record_shim(&shim, &argv_bytes(&args), &[]);
                assert!(output.status.success(), "{args:?}: {output:?}");
                assert_eq!(recorded_fields(&output)[0], b"RCH");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn cargo_script_option_values_and_payload_arguments_still_offload() {
        for args in [
            vec!["-Zscript", "check"],
            vec!["-Z", "script", "build"],
            vec!["+nightly", "-Z=script", "test"],
            vec!["check", "-Z", "script"],
            vec!["-Zscript", "build", "--manifest-path", "Cargo.toml"],
            vec![
                "-Zscript",
                "check",
                "--manifest-path",
                "scripts.rs/Cargo.toml",
            ],
            vec!["--config", "-Zscript", "check"],
            vec!["--config=-Zscript", "check"],
            vec!["--config", "alias.script=\"-Zscript\"", "check"],
            vec![
                "-Z",
                "unstable-options",
                "check",
                "--manifest-path",
                "scripts.rs/Cargo.toml",
            ],
            vec!["check", "--manifest-path=ordinary/Cargo.toml"],
            vec!["check", "--manifest-path", "example.rs.toml"],
            vec!["check", "-m", "Cargo.toml"],
            vec!["check", "-mCargo.toml"],
            vec!["check", "-m=Cargo.toml"],
            vec!["check", "-qm", "scripts.rs/Cargo.toml"],
            vec!["check", "-vvm=script.rs.toml"],
            vec!["check", "-pmanifest.rs"],
            vec!["check", "-Fmanifest.rs"],
            vec!["check", "-qF", "manifest.rs"],
            vec!["check", "-qF", "-mscripts/example.rs"],
            vec!["check", "-qZ", "script"],
            vec!["check", "--message-format=json.rs"],
            vec!["check", "--config", "-mscripts/example.rs"],
            vec!["test", "--", "-m", "scripts/example.rs"],
            vec!["run", "--", "-mscripts/example.rs"],
            vec!["test", "--", "-qm", "scripts/example.rs"],
            vec!["test", "--test", "script.rs"],
            vec!["test", "--", "-Zscript"],
            vec!["test", "--", "-Z", "script"],
            vec!["run", "--", "--manifest-path", "script.rs"],
            vec!["run", "--", "--manifest-path=script.rs"],
            vec!["check", "--target-dir", "scripts.rs"],
        ] {
            let command = shell_words::join(std::iter::once("cargo").chain(args.iter().copied()));
            assert!(
                rch_common::classify_command(&command).is_compilation,
                "{command}"
            );
            let output = record_shim(&cargo_shim_body(true), &argv_bytes(&args), &[]);
            assert!(output.status.success(), "{args:?}: {output:?}");
            assert_eq!(recorded_fields(&output)[0], b"RCH", "{args:?}");
        }
        for args in [
            vec!["-Zscript", "--manifest-path", "script.rs"],
            vec!["--manifest-path", "script.rs"],
            vec!["--manifest-path=script.rs"],
            vec!["-m", "script.rs"],
            vec!["-mscript.rs"],
            vec!["-m=script.rs"],
            vec!["-qm", "scripts/a file with ' quotes.rs"],
            vec!["-vvmscript.rs"],
        ] {
            let output = record_shim(&cargo_clippy_shim_body(true), &argv_bytes(&args), &[]);
            assert!(output.status.success(), "{args:?}: {output:?}");
            assert_eq!(recorded_fields(&output)[0], b"LOCAL");
            let payload = [&["--"][..], args.as_slice()].concat();
            let output = record_shim(&cargo_clippy_shim_body(true), &argv_bytes(&payload), &[]);
            assert_eq!(recorded_fields(&output)[0], b"RCH");
        }
        for args in [
            vec!["-Zscript"],
            vec!["-Z", "script", "--manifest-path", "Cargo.toml"],
        ] {
            let output = record_shim(&cargo_clippy_shim_body(true), &argv_bytes(&args), &[]);
            assert!(output.status.success(), "{args:?}: {output:?}");
            assert_eq!(recorded_fields(&output)[0], b"RCH");
        }
    }

    #[cfg(unix)]
    #[test]
    fn opaque_global_values_and_local_aliases_are_not_build_commands() {
        let cases: &[&[&str]] = &[
            &["--config", "build", "metadata"],
            &["--color", "test", "--version"],
            &["--config", "alias.ltest=\"test --lib\"", "ltest"],
            &["+nightly", "fmt", "--check"],
            &["+nightly", "--help", "build"],
            &["--unknown", "build"],
            &["--config"],
            &["--color", "build"],
            &["-Z", "build"],
            &["+nightly"],
        ];
        for args in cases {
            let output = record_shim(&cargo_shim_body(true), &argv_bytes(args), &[]);
            assert!(output.status.success(), "{:?}: {:?}", args, output);
            let fields = recorded_fields(&output);
            assert_eq!(&fields[..2], &[b"LOCAL".as_slice(), b"8"]);
            let expected: &[&str] = if args.first().is_some_and(|arg| arg.starts_with('+')) {
                &args[1..]
            } else {
                args
            };
            assert_eq!(
                &fields[2..],
                expected
                    .iter()
                    .map(|arg| arg.as_bytes())
                    .collect::<Vec<_>>()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn additional_supported_build_entrypoints_no_longer_bypass_rch() {
        for args in [
            vec!["run"],
            vec!["r"],
            vec!["zigbuild"],
            vec!["xwin", "build"],
        ] {
            let command = shell_words::join(std::iter::once("cargo").chain(args.iter().copied()));
            assert!(
                rch_common::classify_command(&command).is_compilation,
                "{command}"
            );
            let output = record_shim(&cargo_shim_body(true), &argv_bytes(&args), &[]);
            assert!(output.status.success());
            assert_eq!(recorded_fields(&output)[0], b"RCH");
        }
    }

    #[cfg(unix)]
    #[test]
    fn separate_ide_format_is_local_but_payload_format_is_not_a_routing_option() {
        for format in ["json-diagnostic-rendered-ansi", "json-diagnostic-short"] {
            let args = argv_bytes(&["check", "--message-format", format]);
            let output = record_shim(&cargo_shim_body(true), &args, &[]);
            assert_eq!(recorded_fields(&output)[0], b"LOCAL");
            for args in [
                vec![
                    "test".to_owned(),
                    "--".to_owned(),
                    format!("--message-format={format}"),
                ],
                vec![
                    "test".to_owned(),
                    "--".to_owned(),
                    "--message-format".to_owned(),
                    format.to_owned(),
                ],
            ] {
                let args: Vec<_> = args.into_iter().map(std::ffi::OsString::from).collect();
                let output = record_shim(&cargo_shim_body(true), &args, &[]);
                assert_eq!(recorded_fields(&output)[0], b"RCH");
            }
        }
        let output = record_shim(
            &cargo_shim_body(true),
            &argv_bytes(&["check", "--message-format", "json"]),
            &[],
        );
        assert_eq!(recorded_fields(&output)[0], b"RCH");
    }

    #[cfg(unix)]
    #[test]
    fn shim_handoff_preserves_literal_and_non_utf8_arguments() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let mut args = argv_bytes(&[
            "+nightly",
            "--config",
            "build.rustflags=['--cfg', 'feature=\"a b\"']",
            "test",
            "--",
            "",
            "with space",
            "literal'quote",
            "$(not-executed)",
            "*.rs",
            "line\nbreak",
            "--message-format=json-diagnostic-short",
        ]);
        args.push(std::ffi::OsString::from_vec(b"raw-\xff\xfe".to_vec()));
        let output = record_shim(&cargo_shim_body(true), &args, &[]);
        assert!(output.status.success());
        let fields = recorded_fields(&output);
        assert_eq!(fields[0], b"RCH");
        assert_eq!(
            &fields[7..],
            args.iter().map(|arg| arg.as_bytes()).collect::<Vec<_>>()
        );
    }

    #[cfg(unix)]
    #[test]
    fn cargo_and_direct_clippy_share_install_policy_without_a_local_job_cap() {
        for strict in [false, true] {
            for (body, args, clippy) in [
                (
                    cargo_shim_body(strict),
                    vec!["--locked", "clippy", "--all-targets"],
                    false,
                ),
                (
                    cargo_clippy_shim_body(strict),
                    vec!["--all-targets", "--", "-D", "warnings"],
                    true,
                ),
            ] {
                let output = record_shim(&body, &argv_bytes(&args), &[]);
                assert!(output.status.success());
                let fields = recorded_fields(&output);
                let policy = if strict {
                    b"1".as_slice()
                } else {
                    b"unset".as_slice()
                };
                assert_eq!(&fields[..4], &[b"RCH".as_slice(), policy, policy, b"unset"]);
                let mut expected = vec![b"exec".as_slice(), b"--", b"cargo"];
                if clippy {
                    expected.push(b"clippy");
                }
                expected.extend(args.iter().map(|arg| arg.as_bytes()));
                assert_eq!(&fields[4..], expected);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn routing_failure_preserves_exit_and_never_runs_the_local_stub() {
        for (body, args) in [
            (
                cargo_shim_body(true),
                vec!["+nightly", "--locked", "clippy"],
            ),
            (cargo_clippy_shim_body(true), vec!["--all-targets"]),
        ] {
            for exit in ["1", "101", "103", "137"] {
                let output = record_shim(&body, &argv_bytes(&args), &[("STUB_RCH_EXIT", exit)]);
                assert_eq!(output.status.code(), Some(exit.parse().unwrap()));
                assert_eq!(recorded_fields(&output)[0], b"RCH");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_local_controls_still_bypass_prefixed_builds() {
        for controls in [
            vec![
                ("RCH_CARGO_WRAPPER_BYPASS", "1"),
                ("RCH_CARGO_WRAPPER_ORIGIN", "rch"),
            ],
            vec![("RCH_SHIM_LOCAL_IDE", "1")],
            vec![("RUSTC_WORKSPACE_WRAPPER", "1")],
        ] {
            let output = record_shim(
                &cargo_shim_body(true),
                &argv_bytes(&["+nightly", "--offline", "build"]),
                &controls,
            );
            assert!(output.status.success());
            assert_eq!(&recorded_fields(&output)[..2], &[b"LOCAL".as_slice(), b"8"]);
        }
    }

    // --- tiered real-cargo resolution (shim v4) -----------------------------

    /// The v3 shim body as shipped in v1.0.60/v1.0.61, kept verbatim as the
    /// regression fixture for the 2026-08-30 nightly-renamed-cargo incident:
    /// its local fallback hardcoded `$HOME/.cargo/bin/cargo` — the rustup
    /// proxy — which cannot dispatch once the active toolchain's cargo was
    /// renamed to `cargo-rch-real`, so `RCH_SHIM_LOCAL_IDE=1` died with
    /// rustup's "not applicable" error exactly when the escape hatch was
    /// needed most.
    const V3_SHIM_BODY: &str = r#"#!/bin/sh
# rch cargo shim — MANAGED FILE, edit via `rch shim install`.
# rch-shim-version: 3
#
# Harness-agnostic build offload: any agent (codex/scripts/CI, not only Claude
# Code) that runs `cargo build|test|check|...` is routed through `rch exec` to
# the worker fleet instead of compiling locally on this box. See `rch shim`.
REAL="${RCH_SHIM_REAL_CARGO:-$HOME/.cargo/bin/cargo}"
# Cap parallelism on every LOCAL fallback. Local builds never reach rch's slot
# accounting, so nothing else bounds them — and a repo's own .cargo/config.toml
# outranks ~/.cargo/config.toml, so a committed `jobs = -1` (= nproc-1) wins over
# any global default. CARGO_BUILD_JOBS outranks every config file, so setting it
# here is the only reliable cap. An explicitly-set CARGO_BUILD_JOBS always wins;
# tune the default with RCH_LOCAL_MAX_JOBS.
exec_local() {
  if [ -z "${CARGO_BUILD_JOBS:-}" ]; then
    CARGO_BUILD_JOBS="${RCH_LOCAL_MAX_JOBS:-8}"
    export CARGO_BUILD_JOBS
  fi
  exec "$REAL" "$@"
}
# Loop-break: rch sets RCH_CARGO_WRAPPER_BYPASS=1 on its own local-fallback exec.
# Also fail open if rch is unavailable — never block a build.
if [ "${RCH_CARGO_WRAPPER_BYPASS:-}" = "1" ] || ! command -v rch >/dev/null 2>&1; then
  exec_local "$@"
fi
# Explicit operator escape hatch: force this one build local.
if [ "${RCH_SHIM_LOCAL_IDE:-}" = "1" ]; then
  exec_local "$@"
fi
# `cargo clippy` runs as: set RUSTC_WORKSPACE_WRAPPER=clippy-driver, then exec an
# inner `cargo check`. Offloading that INNER cargo would drop the wrapper and
# silently return plain check results instead of lints, so it stays local — the
# OUTER `cargo clippy` is the invocation that offloads. Same for any other
# caller-chosen rustc wrapper.
if [ -n "${RUSTC_WORKSPACE_WRAPPER:-}" ]; then
  exec_local "$@"
fi
# rust-analyzer must stay local (streaming JSON + local state). It is identified
# by its distinctive rendered-ansi/short diagnostic formats. A PLAIN
# `--message-format=json` is what scripts, CI and build tooling pass, and those
# must still offload — treating every --message-format as an IDE was the bug
# that silently kept script-driven builds on the dev box.
for a in "$@"; do
  case "$a" in
    --message-format=json-diagnostic-rendered-ansi*|--message-format=json-diagnostic-short*)
      exec_local "$@" ;;
  esac
done
case "${1:-}" in
  build|b|test|t|check|c|clippy|bench|doc|nextest)
    exec env RCH_REQUIRE_REMOTE=1 RCH_QUEUE_WHEN_BUSY=1 rch exec -- cargo "$@" ;;
  *)
    exec_local "$@" ;;
esac
"#;

    #[test]
    fn shim_body_documents_tiered_real_cargo_resolution() {
        let body = cargo_shim_body(true);
        for needle in [
            "resolve_real",
            "RCH_REAL_CARGO",
            "RCH_SHIM_REAL_CARGO",
            "cargo-rch-real",
            "rustc --print sysroot",
            "rch shim uninstall",
        ] {
            assert!(body.contains(needle), "shim body must carry {needle}");
        }
    }

    /// Tier 1: an explicit RCH_REAL_CARGO outranks every other candidate —
    /// the operator's one-word escape on a broken host.
    #[cfg(unix)]
    #[test]
    fn real_cargo_tier1_explicit_env_override_wins() {
        let dir = shim_sandbox(&cargo_shim_body(true), "cargo", &["build"]);
        let over = dir.join("override-cargo");
        write_exe(
            &over,
            "#!/bin/sh\necho OVERRIDE \"$@\" jobs=${CARGO_BUILD_JOBS:-unset}\n",
        );
        let out = exec_shim(
            &dir,
            "cargo",
            &["build"],
            &[
                ("RCH_SHIM_LOCAL_IDE", "1"),
                ("RCH_REAL_CARGO", over.to_str().unwrap()),
                // The wrapper-handoff hint also works — the override must win.
                (
                    "RCH_SHIM_REAL_CARGO",
                    dir.join("real-cargo").to_str().unwrap(),
                ),
            ],
            None,
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.starts_with("OVERRIDE"), "tier 1 must win: {stdout}");
    }

    /// Tier 2: the toolchain wrapper's RCH_SHIM_REAL_CARGO handoff beats the
    /// plain proxy even when the proxy works — toolchain identity rules.
    #[cfg(unix)]
    #[test]
    fn real_cargo_tier2_wrapper_handoff_beats_plain_proxy() {
        let dir = shim_sandbox(&cargo_shim_body(true), "cargo", &["build"]);
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".cargo").join("bin")).unwrap();
        write_exe(
            &home.join(".cargo").join("bin").join("cargo"),
            "#!/bin/sh\necho PROXY \"$@\"\n",
        );
        let out = exec_shim(
            &dir,
            "cargo",
            &["build"],
            &[
                ("RCH_SHIM_LOCAL_IDE", "1"),
                (
                    "RCH_SHIM_REAL_CARGO",
                    dir.join("real-cargo").to_str().unwrap(),
                ),
            ],
            Some(&home),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.starts_with("LOCAL"),
            "tier 2 must beat the plain proxy: {stdout}"
        );
    }

    /// Tier 3: no env hints — the shim discovers `cargo-rch-real` in the
    /// ACTIVE toolchain via `rustc --print sysroot` and prepends that bin dir
    /// to PATH so the build's rustc/clippy resolve from the same toolchain.
    #[cfg(unix)]
    #[test]
    fn real_cargo_tier3_sysroot_discovery_and_path_prepend() {
        let dir = shim_sandbox(&cargo_shim_body(true), "cargo", &["build"]);
        let tc = dir.join("fake-tc");
        std::fs::create_dir_all(tc.join("bin")).unwrap();
        write_exe(
            &tc.join("bin").join("cargo-rch-real"),
            "#!/bin/sh\necho TC-REAL \"$@\" jobs=${CARGO_BUILD_JOBS:-unset} first=${PATH%%:*}\n",
        );
        // Stub rustc answers `--print sysroot` with the fake toolchain root.
        write_exe(
            &dir.join("rustc"),
            &format!("#!/bin/sh\necho {}\n", tc.display()),
        );
        // A working plain proxy must NOT be reached when tier 3 hits.
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".cargo").join("bin")).unwrap();
        write_exe(
            &home.join(".cargo").join("bin").join("cargo"),
            "#!/bin/sh\necho PROXY \"$@\"\n",
        );
        let out = exec_shim(
            &dir,
            "cargo",
            &["build"],
            &[("RCH_SHIM_LOCAL_IDE", "1"), ("RCH_SHIM_REAL_CARGO", "")],
            Some(&home),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.starts_with("TC-REAL"),
            "tier 3 must resolve the renamed real cargo: {stdout}"
        );
        assert!(
            stdout.contains(&format!("first={}", tc.join("bin").display())),
            "tier 3 must prepend the toolchain bin to PATH: {stdout}"
        );
    }

    /// Tier 4: nothing renamed — the stock `~/.cargo/bin/cargo` proxy is used
    /// as-is, with the local-parallelism cap intact (stable-host behavior).
    #[cfg(unix)]
    #[test]
    fn real_cargo_tier4_plain_proxy_when_nothing_renamed() {
        let dir = shim_sandbox(&cargo_shim_body(true), "cargo", &["build"]);
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".cargo").join("bin")).unwrap();
        write_exe(
            &home.join(".cargo").join("bin").join("cargo"),
            "#!/bin/sh\necho PROXY \"$@\" jobs=${CARGO_BUILD_JOBS:-unset}\n",
        );
        // rustc exists but its toolchain holds no renamed real cargo.
        write_exe(
            &dir.join("rustc"),
            &format!("#!/bin/sh\necho {}\n", dir.join("no-tc").display()),
        );
        let out = exec_shim(
            &dir,
            "cargo",
            &["build"],
            &[("RCH_SHIM_LOCAL_IDE", "1"), ("RCH_SHIM_REAL_CARGO", "")],
            Some(&home),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert!(
            stdout.starts_with("PROXY"),
            "tier 4 must use the plain proxy: {stdout}"
        );
        assert!(
            stdout.ends_with("jobs=8"),
            "tier 4 keeps the local cap: {stdout}"
        );
    }

    /// Every tier empty: fail loudly with an error naming the escape hatches
    /// and exit 127 (the command-not-found class), never a silent hang.
    #[cfg(unix)]
    #[test]
    fn real_cargo_resolution_failure_names_the_fix() {
        let dir = shim_sandbox(&cargo_shim_body(true), "cargo", &["build"]);
        let home = dir.join("home"); // no .cargo/bin here
        std::fs::create_dir_all(&home).unwrap();
        write_exe(
            &dir.join("rustc"),
            &format!("#!/bin/sh\necho {}\n", dir.join("no-tc").display()),
        );
        let out = exec_shim(
            &dir,
            "cargo",
            &["build"],
            &[("RCH_SHIM_LOCAL_IDE", "1"), ("RCH_SHIM_REAL_CARGO", "")],
            Some(&home),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out.status.code(), Some(127));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("RCH_REAL_CARGO"),
            "must name the env override: {stderr}"
        );
        assert!(
            stderr.contains("rch shim uninstall"),
            "must name the recovery path: {stderr}"
        );
    }

    /// THE incident (2026-08-30 fleet rollout of 943b8e29): nightly-default
    /// dispatcher, the active toolchain's bin holds ONLY `cargo-rch-real`
    /// (no `cargo`), so the rustup proxy fails to dispatch. The sandbox
    /// mirrors that host exactly; v3 must die with the proxy's error while v4
    /// resolves the renamed real cargo and puts its bin dir first on PATH.
    #[cfg(unix)]
    #[test]
    fn nightly_renamed_cargo_local_ide_v3_broke_v4_works() {
        const CHILD: &str = "RCH_NIGHTLY_SHIM_FIXTURE_CHILD";
        const COMPLETE: &str = "nightly shim v3 refusal and v4 real-cargo assertions completed";
        if std::env::var_os(CHILD).is_none() {
            // The rustc probe hides its stderr and can fall through to the
            // deliberately broken proxy if a sibling test forks while this
            // fixture writes rustc. Its inherited writer makes exec ETXTBSY,
            // which the outer-shim retry helper cannot observe. Own all forks
            // while creating these executables instead of retrying assertions.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "commands::shim::tests::nightly_renamed_cargo_local_ide_v3_broke_v4_works",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stderr.contains(COMPLETE),
                "isolated shim fixture did not finish its assertions: {}\n{}\n{stderr}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
            );
            return;
        }
        for (label, body) in [("v3", V3_SHIM_BODY), ("v4", cargo_shim_body(true).as_str())] {
            let dir = shim_sandbox(body, "cargo", &["build"]);
            let tc = dir.join("nightly-tc");
            std::fs::create_dir_all(tc.join("bin")).unwrap();
            write_exe(
                &tc.join("bin").join("cargo-rch-real"),
                "#!/bin/sh\necho TC-REAL \"$@\" first=${PATH%%:*}\n",
            );
            write_exe(
                &dir.join("rustc"),
                &format!("#!/bin/sh\necho {}\n", tc.display()),
            );
            let home = dir.join("home");
            std::fs::create_dir_all(home.join(".cargo").join("bin")).unwrap();
            // The rustup proxy, failing exactly as rustup does on this host.
            write_exe(
                &home.join(".cargo").join("bin").join("cargo"),
                concat!(
                    "#!/bin/sh\n",
                    "echo \"error: the 'cargo' binary, normally provided by the 'cargo' component, is not applicable to the 'nightly' toolchain\" >&2\n",
                    "exit 1\n"
                ),
            );
            #[cfg(target_os = "linux")]
            if label == "v4" {
                // Reproduce the hidden probe failure with a concrete writable
                // descriptor, not scheduler timing. Closing this exact writer
                // must restore normal renamed-Cargo resolution below.
                let writer = std::fs::OpenOptions::new()
                    .write(true)
                    .open(dir.join("rustc"))
                    .unwrap();
                let busy = exec_shim(
                    &dir,
                    "cargo",
                    &["build"],
                    &[("RCH_SHIM_LOCAL_IDE", "1"), ("RCH_SHIM_REAL_CARGO", "")],
                    Some(&home),
                );
                drop(writer);
                assert_eq!(busy.status.code(), Some(1));
                assert!(String::from_utf8_lossy(&busy.stderr).contains("not applicable"));
            }
            let out = exec_shim(
                &dir,
                "cargo",
                &["build"],
                &[("RCH_SHIM_LOCAL_IDE", "1"), ("RCH_SHIM_REAL_CARGO", "")],
                Some(&home),
            );
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            let _ = std::fs::remove_dir_all(&dir);
            if label == "v3" {
                assert_eq!(
                    out.status.code(),
                    Some(1),
                    "v3 must die with the proxy's error, stderr: {stderr}"
                );
                assert!(
                    stderr.contains("not applicable"),
                    "v3 proxies straight into the broken rustup dispatch: {stderr}"
                );
            } else {
                assert!(
                    out.status.success(),
                    "v4 must build locally via cargo-rch-real, stderr: {stderr}"
                );
                assert!(
                    stdout.starts_with("TC-REAL"),
                    "v4 must resolve the renamed real cargo: {stdout}"
                );
                assert!(
                    stdout.contains(&format!("first={}", tc.join("bin").display())),
                    "v4 must prepend the toolchain bin so children get nightly rustc: {stdout}"
                );
            }
        }
        eprintln!("{COMPLETE}");
    }

    #[cfg(unix)]
    #[test]
    fn bypass_still_breaks_the_loop() {
        let body = cargo_shim_body(true);
        let out = run_shim(
            &body,
            "cargo",
            &["build"],
            &[
                ("RCH_CARGO_WRAPPER_BYPASS", "1"),
                ("RCH_CARGO_WRAPPER_ORIGIN", "rch"),
            ],
        );
        assert!(out.starts_with("LOCAL"), "expected local, got: {out}");
    }

    #[cfg(unix)]
    #[test]
    fn caller_set_wrapper_bypass_is_refused_when_require_remote_is_enabled() {
        for (body, args) in [
            (cargo_shim_body(true), vec!["test"]),
            (cargo_shim_body(true), vec!["--version"]),
            (cargo_shim_body(true), vec!["+selected", "test"]),
            (cargo_clippy_shim_body(true), vec!["--all-targets"]),
        ] {
            for require_remote in [None, Some("1"), Some("true")] {
                for origin in [
                    None,
                    Some(""),
                    Some("caller"),
                    Some("rch-extra"),
                    Some("RCH"),
                ] {
                    let mut environment = vec![("RCH_CARGO_WRAPPER_BYPASS", "1")];
                    if let Some(value) = require_remote {
                        environment.push(("RCH_REQUIRE_REMOTE", value));
                    }
                    if let Some(value) = origin {
                        environment.push(("RCH_CARGO_WRAPPER_ORIGIN", value));
                    }
                    let out = record_shim(&body, &argv_bytes(&args), &environment);
                    assert_eq!(
                        out.status.code(),
                        Some(1),
                        "unpaired bypass must fail closed: {args:?}, {environment:?}"
                    );
                    assert!(out.stdout.is_empty(), "neither rch nor real cargo may run");
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    assert!(
                        stderr.contains("refusing caller-set RCH_CARGO_WRAPPER_BYPASS=1"),
                        "stderr: {stderr}"
                    );
                    assert!(
                        stderr.contains("force_local = true"),
                        "stderr should point to .rch/config.toml: {stderr}"
                    );
                }
            }
        }

        // Fail-open shim (`--allow-local`) honors bare bypass unless caller sets RCH_REQUIRE_REMOTE=1.
        let open_body = cargo_shim_body(false);
        let allowed = record_shim(
            &open_body,
            &argv_bytes(&["test"]),
            &[("RCH_CARGO_WRAPPER_BYPASS", "1")],
        );
        assert!(allowed.status.success());
        assert_eq!(recorded_fields(&allowed)[0], b"LOCAL");

        let refused = record_shim(
            &open_body,
            &argv_bytes(&["test"]),
            &[
                ("RCH_CARGO_WRAPPER_BYPASS", "1"),
                ("RCH_REQUIRE_REMOTE", "1"),
            ],
        );
        assert_eq!(refused.status.code(), Some(1));
    }

    #[cfg(unix)]
    #[test]
    fn origin_marker_without_exact_bypass_still_offloads() {
        for (body, args) in [
            (cargo_shim_body(true), vec!["test"]),
            (cargo_shim_body(true), vec!["+selected", "test"]),
            (cargo_clippy_shim_body(true), vec!["--all-targets"]),
        ] {
            for bypass in [None, Some(""), Some("0"), Some("true")] {
                let mut environment = vec![
                    ("RCH_CARGO_WRAPPER_ORIGIN", "rch"),
                    ("RCH_REQUIRE_REMOTE", "1"),
                ];
                if let Some(value) = bypass {
                    environment.push(("RCH_CARGO_WRAPPER_BYPASS", value));
                }
                let out = record_shim(&body, &argv_bytes(&args), &environment);
                assert!(out.status.success(), "{:?}", out.stderr);
                assert_eq!(
                    recorded_fields(&out)[0],
                    b"RCH",
                    "origin alone must not authorize a local build: {args:?}, {environment:?}"
                );
            }
        }
    }

    /// A direct `cargo-clippy` call is the leak; it must offload.
    #[cfg(unix)]
    #[test]
    fn direct_cargo_clippy_offloads() {
        let body = cargo_clippy_shim_body(true);
        let out = run_shim(&body, "cargo-clippy", &["--all-targets"], &[]);
        assert!(out.starts_with("OFFLOAD"), "expected offload, got: {out}");
        assert!(
            out.contains("cargo clippy"),
            "should normalize to `cargo clippy`: {out}"
        );
    }

    /// Invoked BY cargo as `cargo-clippy clippy ...` the outer cargo already
    /// decided; re-entering rch here would double-offload.
    #[cfg(unix)]
    #[test]
    fn cargo_clippy_as_subcommand_passes_through() {
        let body = cargo_clippy_shim_body(true);
        let out = run_shim(&body, "cargo-clippy", &["clippy", "--all-targets"], &[]);
        assert!(out.starts_with("LOCAL"), "expected passthrough, got: {out}");
    }

    #[test]
    fn clippy_shim_carries_the_version_marker() {
        let body = cargo_clippy_shim_body(true);
        assert_eq!(
            installed_shim_version_from_str(&body).as_deref(),
            Some(SHIM_VERSION)
        );
    }

    // Test helper mirroring installed_shim_version over an in-memory string.
    fn installed_shim_version_from_str(body: &str) -> Option<String> {
        body.lines().find_map(|line| {
            line.trim()
                .strip_prefix(SHIM_MARKER)
                .map(|v| v.trim().to_string())
        })
    }

    // --- toolchain wrapping -------------------------------------------------

    #[test]
    fn toolchain_wrapper_preserves_loop_break_and_checks_missing_frontend() {
        let body = toolchain_wrap_body();
        // Same worker loop-break, with explicit refusal if the router vanished.
        assert!(body.contains("RCH_CARGO_WRAPPER_BYPASS"));
        assert!(body.contains(r#"[ ! -x "$SHIM" ]"#));
        assert!(body.contains("canonical Cargo shim unavailable"));
        // Toolchain identity must survive a local fallback, else rch would
        // rebuild with the rustup default rather than the requested toolchain.
        assert!(body.contains("RCH_SHIM_REAL_CARGO=\"$REAL\""));
        assert!(body.contains("export RCH_SHIM_REAL_CARGO"));
        // Resolves its sibling real binary relative to $0, not a hardcoded path.
        assert!(body.contains(r#"SELF_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"#));
        assert!(body.contains(REAL_CARGO_NAME));
        // Its own local fallback must put the toolchain bin FIRST on PATH so
        // the bypassed build's rustc/clippy-driver come from THAT toolchain
        // (mirrors the shim's tiered resolution).
        assert!(body.contains(r#"PATH="$SELF_DIR:$PATH""#));
    }

    /// A dual-role host has BOTH a PATH shim and wrapped absolute toolchain
    /// Cargo. Execute those installed scripts; only RCH and the final Cargo
    /// are recording stubs. In particular, an absent shim must not accidentally
    /// make a bare bypass pass through the wrapper's fail-open branch.
    #[cfg(unix)]
    fn installed_toolchain_output(
        args: &[&str],
        environment: &[(&str, &str)],
    ) -> (std::process::Output, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(".rustup/toolchains/test 'toolchain/bin");
        let shims = dir.path().join(".rch/shims");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&shims).unwrap();
        write_exe(&shims.join("cargo"), &cargo_shim_body(true));
        write_exe(&bin.join("cargo"), &toolchain_wrap_body());
        write_exe(
            &dir.path().join("rch"),
            "#!/bin/sh\nprintf '%s\\0' OFFLOAD \"$@\"\n",
        );
        write_exe(
            &bin.join(REAL_CARGO_NAME),
            concat!(
                "#!/bin/sh\n",
                "printf '%s\\0' TC-REAL \"${RCH_CARGO_WRAPPER_BYPASS-unset}\" ",
                "\"${RCH_CARGO_WRAPPER_ORIGIN-unset}\" ",
                "\"${CARGO_BUILD_JOBS-unset}\" \"${PATH%%:*}\" \"$@\"\n",
                "exit \"${STUB_CARGO_STATUS:-0}\"\n",
            ),
        );
        let mut cmd = std::process::Command::new(bin.join("cargo"));
        cmd.args(args).env_clear().env("HOME", dir.path()).env(
            "PATH",
            format!("{}:{}:/usr/bin:/bin", shims.display(), dir.path().display()),
        );
        for (key, value) in environment {
            cmd.env(key, value);
        }
        (output_retrying_text_busy(&mut cmd), bin)
    }

    #[cfg(unix)]
    #[test]
    fn toolchain_wrapper_local_fallback_prepends_its_bin() {
        let args = [
            "test",
            "--",
            "spaces and 'quotes'",
            "$(false)",
            "line\nbreak",
            "",
        ];
        for require_remote in [None, Some("1")] {
            for (status, expected_status) in [("0", 0), ("101", 101)] {
                let mut environment = vec![
                    ("RCH_CARGO_WRAPPER_BYPASS", "1"),
                    ("RCH_CARGO_WRAPPER_ORIGIN", "rch"),
                    ("STUB_CARGO_STATUS", status),
                ];
                if let Some(value) = require_remote {
                    environment.push(("RCH_REQUIRE_REMOTE", value));
                }
                let (out, bin) = installed_toolchain_output(&args, &environment);
                assert_eq!(out.status.code(), Some(expected_status), "{:?}", out.stderr);
                let mut expected = vec!["TC-REAL", "1", "rch", "8", bin.to_str().unwrap()];
                expected.extend_from_slice(&args);
                expected.push("");
                assert_eq!(out.stdout, expected.join("\0").as_bytes());
                assert!(out.stderr.is_empty());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn installed_toolchain_wrapper_cannot_bypass_strict_shim_with_unpaired_markers() {
        for require_remote in [None, Some("1")] {
            for origin in [
                None,
                Some(""),
                Some("caller"),
                Some("rch-extra"),
                Some("RCH"),
            ] {
                for args in [vec!["test"], vec!["--version"]] {
                    let mut environment = vec![("RCH_CARGO_WRAPPER_BYPASS", "1")];
                    if let Some(value) = require_remote {
                        environment.push(("RCH_REQUIRE_REMOTE", value));
                    }
                    if let Some(value) = origin {
                        environment.push(("RCH_CARGO_WRAPPER_ORIGIN", value));
                    }
                    let (out, _) = installed_toolchain_output(&args, &environment);
                    assert_eq!(
                        out.status.code(),
                        Some(1),
                        "{environment:?}: {:?}",
                        out.stderr
                    );
                    assert!(out.stdout.is_empty(), "neither rch nor real Cargo may run");
                    assert!(
                        String::from_utf8_lossy(&out.stderr)
                            .contains("refusing caller-set RCH_CARGO_WRAPPER_BYPASS=1")
                    );
                }
            }
        }

        // The origin alone is not enough, including on the absolute-path
        // entry point: ordinary builds must still reach RCH admission.
        for bypass in [None, Some("0"), Some("true")] {
            let mut environment = vec![
                ("RCH_CARGO_WRAPPER_ORIGIN", "rch"),
                ("RCH_REQUIRE_REMOTE", "1"),
            ];
            if let Some(value) = bypass {
                environment.push(("RCH_CARGO_WRAPPER_BYPASS", value));
            }
            let (out, _) = installed_toolchain_output(&["test"], &environment);
            assert!(out.status.success(), "{:?}", out.stderr);
            assert_eq!(out.stdout, b"OFFLOAD\0exec\0--\0cargo\0test\0");
        }
    }

    #[test]
    fn toolchain_wrapper_version_is_detectable() {
        let body = toolchain_wrap_body();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cargo");
        std::fs::write(&p, &body).unwrap();
        assert_eq!(
            toolchain_wrap_version(&p).as_deref(),
            Some(TOOLCHAIN_WRAP_VERSION)
        );
        assert!(is_toolchain_wrapped(&p));
    }

    #[test]
    fn a_real_cargo_binary_is_not_mistaken_for_a_wrapper() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cargo");
        // Oversized, non-UTF8 payload: stands in for a real multi-MB binary.
        std::fs::write(&p, vec![0u8; 16 * 1024]).unwrap();
        assert!(!is_toolchain_wrapped(&p));
        assert!(!delegates_to_shim(&p, true));
    }

    #[cfg(unix)]
    #[test]
    fn wrap_then_unwrap_restores_the_original_bytes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let cargo = bin.join("cargo");
        let original = b"#!/bin/sh\necho i-am-the-real-cargo\n";
        std::fs::write(&cargo, original).unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(wrap_toolchain_cargo(&cargo).unwrap(), WrapOutcome::Wrapped);
        assert!(is_toolchain_wrapped(&cargo));
        // The real binary is preserved beside it, byte-for-byte.
        let real = bin.join(REAL_CARGO_NAME);
        assert_eq!(std::fs::read(&real).unwrap(), original);
        // Wrapper must be executable or every build breaks.
        assert_eq!(
            std::fs::metadata(&cargo).unwrap().permissions().mode() & 0o111,
            0o111
        );

        // Idempotent: a second install is a no-op, not a double-wrap.
        assert_eq!(
            wrap_toolchain_cargo(&cargo).unwrap(),
            WrapOutcome::AlreadyCurrent
        );
        assert_eq!(std::fs::read(&real).unwrap(), original);

        assert!(unwrap_toolchain_cargo(&cargo).unwrap());
        assert_eq!(std::fs::read(&cargo).unwrap(), original);
        assert!(!real.exists());
        // Unwrapping an already-plain cargo is a no-op, not an error.
        assert!(!unwrap_toolchain_cargo(&cargo).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn rustup_replacing_a_toolchain_rewraps_the_new_binary() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let cargo = bin.join("cargo");
        std::fs::write(&cargo, b"old-cargo").unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        wrap_toolchain_cargo(&cargo).unwrap();

        // rustup overwrites `cargo` with a fresh binary, leaving the stale
        // `cargo-rch-real` behind. The new binary must win.
        std::fs::write(&cargo, b"new-cargo-from-rustup").unwrap();
        assert_eq!(wrap_toolchain_cargo(&cargo).unwrap(), WrapOutcome::Wrapped);
        assert_eq!(
            std::fs::read(bin.join(REAL_CARGO_NAME)).unwrap(),
            b"new-cargo-from-rustup"
        );
        assert!(unwrap_toolchain_cargo(&cargo).unwrap());
        assert_eq!(std::fs::read(&cargo).unwrap(), b"new-cargo-from-rustup");
    }

    #[cfg(unix)]
    #[test]
    fn unwrap_refuses_when_the_real_binary_is_missing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let cargo = bin.join("cargo");
        std::fs::write(&cargo, b"real").unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        wrap_toolchain_cargo(&cargo).unwrap();
        std::fs::remove_file(bin.join(REAL_CARGO_NAME)).unwrap();
        // Deleting the wrapper here would destroy cargo entirely.
        assert!(unwrap_toolchain_cargo(&cargo).is_err());
        assert!(cargo.exists());
    }

    // --- interception classification ---------------------------------------

    #[cfg(unix)]
    #[test]
    fn concurrent_wrap_never_preserves_a_wrapper_as_the_real_cargo() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let cargo = bin.join("cargo");
        // Simulate losing the race: `cargo` is already another run's wrapper,
        // but no `cargo-rch-real` exists yet, so the not-wrapped path would
        // otherwise link the wrapper over itself and lose the real binary.
        // (is_toolchain_wrapped is true here, so we take the refresh path and
        // must refuse because the real binary is absent.)
        std::fs::write(&cargo, toolchain_wrap_body()).unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(wrap_toolchain_cargo(&cargo).is_err());
        // cargo is untouched, and nothing bogus was left behind.
        assert!(is_toolchain_wrapped(&cargo));
        assert!(!bin.join(REAL_CARGO_NAME).exists());
    }

    fn write_path_candidate(path: &Path, contents: &[u8], executable: bool) {
        std::fs::write(path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = executable;
    }

    #[cfg(unix)]
    fn shell_cargo_output(path: &std::ffi::OsStr, cwd: &Path) -> String {
        let output = output_retrying_text_busy(
            std::process::Command::new("/bin/sh")
                .args(["-c", "cargo"])
                .env_clear()
                .env("PATH", path)
                .env("HOME", cwd)
                .current_dir(cwd),
        );
        assert!(
            output.status.success(),
            "shell lookup failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    // Shell-script fixtures model POSIX execution. Windows coverage below uses
    // real PE images because extensionless shebang files are not executables.
    #[cfg(unix)]
    #[test]
    fn empty_path_entries_resolve_cargo_from_cwd_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let shim_dir = dir.path().join("shims");
        std::fs::create_dir_all(&shim_dir).unwrap();
        let shim = shim_dir.join("cargo");
        write_path_candidate(&shim, b"#!/bin/sh\nprintf SHIM\n", true);
        write_path_candidate(
            &dir.path().join("cargo"),
            b"#!/bin/sh\nprintf LOCAL\n",
            true,
        );

        let with_empty =
            std::env::join_paths([std::path::PathBuf::new(), shim_dir.clone()]).unwrap();
        assert_eq!(
            cargo_interception_in(&with_empty, &shim, dir.path()),
            Interception::None
        );
        let trailing_empty = std::env::join_paths([shim_dir, std::path::PathBuf::new()]).unwrap();
        assert_eq!(
            cargo_interception_in(&trailing_empty, &shim, dir.path()),
            Interception::Direct
        );
        assert_eq!(shell_cargo_output(&with_empty, dir.path()), "LOCAL");
        assert_eq!(shell_cargo_output(&trailing_empty, dir.path()), "SHIM");
        assert_eq!(shell_cargo_output("".as_ref(), dir.path()), "LOCAL");
        assert_eq!(
            cargo_interception_in("".as_ref(), &shim, dir.path()),
            Interception::None
        );
    }

    #[cfg(unix)]
    #[test]
    fn first_cargo_on_path_decides_and_a_real_binary_reports_none() {
        let dir = tempfile::tempdir().unwrap();
        let shim_dir = dir.path().join("shims");
        let real_dir = dir.path().join("cargo-bin");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let shim = shim_dir.join("cargo");
        write_path_candidate(&shim, cargo_shim_body(true).as_bytes(), true);
        // Stand-in for the real multi-MB cargo binary.
        write_path_candidate(&real_dir.join("cargo"), &vec![0u8; 16 * 1024], true);

        // Real cargo first => shadowed shim, correctly reported as not intercepted.
        let real_first = std::env::join_paths([real_dir.clone(), shim_dir.clone()]).unwrap();
        assert_eq!(
            cargo_interception_in(&real_first, &shim, dir.path()),
            Interception::None
        );

        // Shim first => intercepted.
        let shim_first = std::env::join_paths([shim_dir, real_dir]).unwrap();
        assert_eq!(
            cargo_interception_in(&shim_first, &shim, dir.path()),
            Interception::Direct
        );
    }

    #[cfg(unix)]
    #[test]
    fn delegating_wrapper_earlier_on_path_is_still_interception() {
        let dir = tempfile::tempdir().unwrap();
        let shim_dir = dir.path().join("shims");
        let deleg_dir = dir.path().join("local-bin");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&deleg_dir).unwrap();
        let shim = shim_dir.join("cargo");
        write_path_candidate(&shim, cargo_shim_body(true).as_bytes(), true);
        // The real-world ~/.local/bin/cargo that execs the shim. This is the
        // case the old PATH-order check reported as "not intercepted".
        write_path_candidate(
            &deleg_dir.join("cargo"),
            b"#!/bin/sh\nSHIM=\"$HOME/.rch/shims/cargo\"\nexec \"$SHIM\" \"$@\"\n",
            true,
        );

        let deleg_first = std::env::join_paths([deleg_dir, shim_dir]).unwrap();
        assert_eq!(
            cargo_interception_in(&deleg_first, &shim, dir.path()),
            Interception::Delegated
        );
    }

    #[test]
    fn delegating_wrapper_counts_as_interception() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cargo");
        std::fs::write(
            &p,
            b"#!/bin/sh\nSHIM=\"$HOME/.rch/shims/cargo\"\nexec \"$SHIM\" \"$@\"\n",
        )
        .unwrap();
        assert!(delegates_to_shim(&p, true));
        assert!(!delegates_to_shim(&p, false));
    }

    #[cfg(windows)]
    #[test]
    fn windows_path_eligibility_rejects_shebang_files_and_resolves_real_pe_images() {
        let dir = tempfile::tempdir().unwrap();
        let shim_dir = dir.path().join("shims");
        let earlier_dir = dir.path().join("earlier");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&earlier_dir).unwrap();
        let shim = shim_dir.join("cargo");
        let earlier = earlier_dir.join("cargo");
        let executable = std::env::current_exe().unwrap();
        // Copy an actual native PE image. These files are only inspected;
        // neither a compiler nor the copied test binary is executed.
        std::fs::copy(&executable, &shim).unwrap();
        write_path_candidate(
            &earlier,
            b"#!/bin/sh\nexec \"$HOME/.rch/shims/cargo\" \"$@\"\n",
            true,
        );
        let earlier_first = std::env::join_paths([&earlier_dir, &shim_dir]).unwrap();
        assert!(
            which::which(&earlier).is_err(),
            "a shebang is not a native PE image"
        );
        assert_eq!(
            cargo_interception_in(&earlier_first, &shim, dir.path()),
            Interception::Direct
        );
        std::fs::copy(&executable, &earlier).unwrap();
        assert_eq!(
            cargo_interception_in(&earlier_first, &shim, dir.path()),
            Interception::None
        );
        let shim_first = std::env::join_paths([&shim_dir, &earlier_dir]).unwrap();
        assert_eq!(
            cargo_interception_in(&shim_first, &shim, dir.path()),
            Interception::Direct
        );
        write_path_candidate(&shim, cargo_shim_body(true).as_bytes(), true);
        assert_eq!(
            cargo_interception_in(&shim_first, &shim, dir.path()),
            Interception::None,
            "an extensionless POSIX shim cannot authorize native interception"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_relative_candidates_use_explicit_cwd_with_real_pe_images() {
        let dir = tempfile::tempdir().unwrap();
        let shim_dir = dir.path().join("shims");
        std::fs::create_dir_all(&shim_dir).unwrap();
        let shim = shim_dir.join("cargo");
        let executable = std::env::current_exe().unwrap();
        std::fs::copy(&executable, &shim).unwrap();
        std::fs::copy(executable, dir.path().join("cargo")).unwrap();
        let cwd_first = std::env::join_paths([Path::new("."), Path::new("shims")]).unwrap();
        let shim_first = std::env::join_paths([Path::new("shims"), Path::new(".")]).unwrap();
        assert_eq!(
            cargo_interception_in(&cwd_first, &shim, dir.path()),
            Interception::None
        );
        assert_eq!(
            cargo_interception_in(&shim_first, &shim, dir.path()),
            Interception::Direct
        );
    }

    #[cfg(unix)]
    #[test]
    fn path_lookup_skips_nonexecutables_and_legacy_target_must_execute() {
        let dir = tempfile::tempdir().unwrap();
        let shim_dir = dir.path().join(".rch/shims");
        let real_dir = dir.path().join(".cargo/bin");
        let wrapper_dir = dir.path().join("local-bin");
        for path in [&shim_dir, &real_dir, &wrapper_dir] {
            std::fs::create_dir_all(path).unwrap();
        }
        let shim = shim_dir.join("cargo");
        let real = real_dir.join("cargo");
        let wrapper = wrapper_dir.join("cargo");
        write_path_candidate(&shim, b"#!/bin/sh\nprintf SHIM\n", true);
        write_path_candidate(&real, b"#!/bin/sh\nprintf LOCAL\n", false);
        let real_first = std::env::join_paths([&real_dir, &shim_dir]).unwrap();
        assert_eq!(
            cargo_interception_in(&real_first, &shim, dir.path()),
            Interception::Direct
        );
        assert_eq!(shell_cargo_output(&real_first, dir.path()), "SHIM");

        let legacy = b"#!/bin/sh\nSHIM=\"$HOME/.rch/shims/cargo\"\nif [ -x \"$SHIM\" ]; then exec \"$SHIM\" \"$@\"; fi\nexec \"$HOME/.cargo/bin/cargo\" \"$@\"\n";
        write_path_candidate(&wrapper, legacy, false);
        write_path_candidate(&real, b"#!/bin/sh\nprintf LOCAL\n", true);
        let wrapper_first = std::env::join_paths([&wrapper_dir, &real_dir, &shim_dir]).unwrap();
        assert_eq!(
            cargo_interception_in(&wrapper_first, &shim, dir.path()),
            Interception::None
        );
        assert_eq!(shell_cargo_output(&wrapper_first, dir.path()), "LOCAL");

        write_path_candidate(&wrapper, legacy, true);
        assert_eq!(
            cargo_interception_in(&wrapper_first, &shim, dir.path()),
            Interception::Delegated
        );
        assert_eq!(shell_cargo_output(&wrapper_first, dir.path()), "SHIM");

        write_path_candidate(&shim, b"#!/bin/sh\nprintf SHIM\n", false);
        assert_eq!(
            cargo_interception_in(&wrapper_first, &shim, dir.path()),
            Interception::None
        );
        assert_eq!(shell_cargo_output(&wrapper_first, dir.path()), "LOCAL");
        let shim_first = std::env::join_paths([&shim_dir, &real_dir]).unwrap();
        assert_eq!(
            cargo_interception_in(&shim_first, &shim, dir.path()),
            Interception::None
        );
        assert_eq!(shell_cargo_output(&shim_first, dir.path()), "LOCAL");
    }

    #[cfg(unix)]
    #[test]
    fn relative_path_and_literal_tilde_follow_cwd_and_symlink_identity() {
        let dir = tempfile::tempdir().unwrap();
        let shim_dir = dir.path().join("shims");
        let real_dir = dir.path().join("bin");
        let literal_tilde = dir.path().join("~/bin");
        for path in [&shim_dir, &real_dir, &literal_tilde] {
            std::fs::create_dir_all(path).unwrap();
        }
        let shim = shim_dir.join("cargo");
        write_path_candidate(&shim, b"#!/bin/sh\nprintf SHIM\n", true);
        write_path_candidate(&real_dir.join("cargo"), b"#!/bin/sh\nprintf LOCAL\n", true);
        std::os::unix::fs::symlink(&shim, literal_tilde.join("cargo")).unwrap();
        for (path, expected, output) in [
            ("bin:./shims", Interception::None, "LOCAL"),
            ("./shims:bin", Interception::Direct, "SHIM"),
            ("~/bin:bin", Interception::Direct, "SHIM"),
        ] {
            assert_eq!(
                cargo_interception_in(path.as_ref(), &shim, dir.path()),
                expected,
                "{path}"
            );
            // Native PATH lookup treats ~ literally. Some /bin/sh versions
            // expand it while searching PATH, so they are not this oracle.
            let actual = output_retrying_text_busy(
                std::process::Command::new("cargo")
                    .env_clear()
                    .env("PATH", path)
                    .env("HOME", dir.path())
                    .current_dir(dir.path()),
            );
            assert!(actual.status.success(), "{path}: {actual:?}");
            assert_eq!(
                String::from_utf8(actual.stdout).unwrap().trim(),
                output,
                "{path}"
            );
        }
        assert_eq!(
            cargo_interception_in("shims".as_ref(), &shim, Path::new("relative-cwd")),
            Interception::None
        );
    }

    #[cfg(unix)]
    #[test]
    fn standalone_marked_copy_does_not_need_executable_canonical_target() {
        let dir = tempfile::tempdir().unwrap();
        let shim_dir = dir.path().join("shims");
        let copy_dir = dir.path().join("copy");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&copy_dir).unwrap();
        let shim = shim_dir.join("cargo");
        write_path_candidate(&shim, cargo_shim_body(true).as_bytes(), false);
        let marked = format!("#!/bin/sh\n{SHIM_MARKER}{SHIM_VERSION}\nprintf STANDALONE\n");
        write_path_candidate(&copy_dir.join("cargo"), marked.as_bytes(), true);
        let path = std::env::join_paths([&copy_dir, &shim_dir]).unwrap();
        assert_eq!(
            cargo_interception_in(&path, &shim, dir.path()),
            Interception::Delegated
        );
        assert_eq!(shell_cargo_output(&path, dir.path()), "STANDALONE");
    }

    #[test]
    fn interception_intercepts_predicate() {
        assert!(Interception::Direct.intercepts());
        assert!(Interception::Delegated.intercepts());
        assert!(!Interception::None.intercepts());
    }
}
