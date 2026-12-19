# Configuration Guide

This guide consolidates how RCH configuration works, where files live, and how
values are resolved when multiple layers exist.

## Overview

RCH has three primary configuration surfaces:

1. **Hook/CLI config** (`config.toml`) for interception, transfer, and circuit
   breaker behavior.
2. **Worker definitions** (`workers.toml`) for daemon-managed worker inventory.
3. **Daemon settings** (`daemon.toml`) for health checks and socket behavior.

## Precedence (Hook/CLI Config)

For `rch` (the hook/CLI), the effective configuration is resolved in this order
(lowest to highest):

1. Built-in defaults
2. User config: `~/.config/rch/config.toml`
3. Project config: `.rch/config.toml`
4. Environment variables (RCH_*)
5. Command-line flags (when a command supports them)

Tip: use `rch config show --sources` to see where each value came from.

Note: the config library includes support for `.env` / `.rch.env` files and
profile presets (via `RCH_PROFILE`), but the current `rch` loader only applies
user/project config + env overrides. Verify your effective values with
`rch config show --sources`.

## Shim bridge routing decisions

An existing bridge can query the actual invocation with
`rch --json shim decide --tool TOOL -- ORIGINAL_ARGV...`. Preserve the caller's
cwd and environment, set `RCH_SHIM_REAL_TOOL` to the selected absolute tool path,
and query as a child with stdin from `/dev/null`. This uses the Rust in-process planner
and the product configuration loader, including the nearest ancestor project
override through the Git root. It does not execute a workload or acquire a lease.

Require exit zero and one JSON envelope with `api_version="1.0"`,
`command="shim decide"`, `success=true`, and `data.schema_version=1`.
`data.action="ordinary_local"` lets the original caller unset
`RCH_SHIM_REAL_TOOL` and exec the selected tool with untouched argv.
`data.action="controller"` routes the original shim dispatch through the
controller. Recognized workloads remain controller-owned when excluded by an
allowlist, disabled, or forced local. An empty hook rewrite is not an ordinary
execution decision.

The returned `cwd` and `effective_policy` fields (`enabled`, `force_local`,
`force_remote`, `execution_allowlist`, `allow_local_fallback`) describe routing;
they are not an admission grant. Reject failed, malformed, or unknown responses
without a permissive fallback. Non-UTF-8 workload arguments, NUL, and commands
over the 65,536-byte quoted UTF-8 bound cannot receive an ordinary decision.
A leading informational option retains the opaque-argument exception. Do not
export a global shim bypass to ordinary child processes. Restoring this interface
does not require generating or installing a new host bridge script.

### Literal RTK test workloads after native approval

The client must approve the authored command before its shell reaches an RCH
shim. Retired PreToolUse hooks remain inert and never grant approval. The shim
template is `generic-4` (Cargo shim `16`), so existing shim status diagnostics identify older
generated scripts during the external cutover. The controller and worker must
both include this release's worker runtime resolution/validation commands. The shim
and typed verification entry point both prove the workload and check its leaf
against the effective `execution.allowlist` for the invocation cwd. The default
still excludes Python tests. `rtk`, `bash`, `sh`, or `python3` entries alone do
not authorize a `pytest` leaf. A denied leaf refuses before dispatch, including
under permissive fallback settings. Explicit `rch exec --job` admission retains
its existing arbitrary-job contract; verification is not arbitrary-job authority.
Explicit ordinary verification invocations retain their existing allowlisted
local guard when local fallback is authorized. They gain no remote admission,
and remote-only constraints still refuse them. This preserves local caller and
isolation contracts without admitting arbitrary remote commands through wrappers.

For example, this **project-scoped** policy admits pytest only. The mapping must
cover the existing shared volume, with a control directory outside the source
root. Replace the illustrative paths and worker ID with the operator's existing
verified mapping; this example does not configure or deploy a host:

```toml
# /mnt/shared/CodePier/.rch/config.toml
[general]
enabled = true
force_local = false
force_remote = true

[execution]
allowlist = ["pytest"]

[compilation]
allow_local_fallback = false

[[jobs.shared_workspaces]]
controller_root = "/mnt/shared"
worker_root = "/mnt/shared"
worker = "builder"
```

The allowlist replaces the inherited list. If the project also needs native
builds, retain exactly their already authorized leaf entries (for example,
`cargo`) rather than adding wrappers. Both requested commands use the `pytest`
identity:

```sh
rtk proxy .venv/bin/python -m pytest -q tests/test_ci_path_filter.py tests/test_check_tag_ci_gate.py tests/test_regression_plan.py
rtk proxy bash -c 'exec .venv/bin/python -m pytest --collect-only -q tests/test_ci_path_filter.py'
```

Check the policy without executing either workload, from that same checkout and
caller environment. This does not require a controller RTK or test runtime:

```sh
rch --json shim decide --tool rtk -- proxy .venv/bin/python -m pytest -q tests/test_ci_path_filter.py tests/test_check_tag_ci_gate.py tests/test_regression_plan.py
rch --json shim decide --tool rtk -- proxy bash -c 'exec .venv/bin/python -m pytest --collect-only -q tests/test_ci_path_filter.py'
```

Both successful envelopes must report the expected cwd, `action="controller"`,
`effective_policy.workload_base="pytest"`, and `workload_permitted=true`. Also check
`enabled=true`, `force_local=false`, `force_remote=true`, and
`allow_local_fallback=false` in that effective policy. Changing the project list
to exclude `pytest` must report `workload_permitted=false`;
dispatch rechecks that policy and refuses. A decision is neither runtime
qualification nor a token that bypasses execution admission.

Automatically routed shell payloads contain one literal command, optionally prefixed by
`exec` or `exec --`. Shell operators, redirections, expansions, assignments,
login shells, extra arguments, nested shells, and `rtk run` source are unproven
and refused. The original outer shell keeps short-circuit semantics: a shim
behind an unreached `false && ...` never runs. Literal argv data, including
spaces and shell punctuation, remains data. Ordinary commands such as mypy,
informational requests, and non-test interpreter invocations remain local.

Automatic routing transmits **lexical intent**, not a controller runtime snapshot.
The controller needs no Python, pytest, `pyvenv.cfg`, installed test packages,
matching interpreter, loader or native libraries. There is one runtime per needed
project/environment on the selected test worker. No runtime is copied between
hosts and there is no compatibility-pair management. A different worker OS and
different libc, libm, zlib or expat are normal.

An explicit `.venv/bin/python` is mapped from the effective project cwd without
opening it on the controller. An explicit or activated `VIRTUAL_ENV` selects the
mapped environment even when its files exist only on the worker; bare test tools
resolve only in its `bin` directory. Without caller activation, the configured
worker `VIRTUAL_ENV`, then the worker PATH, supplies the context. Controller PATH
and real-tool hints do not select a remote interpreter. A missing selected entry
never falls through to system Python. The lexical venv entry remains distinct
from its final system-interpreter symlink. The worker verifies containment,
configuration, executable access, absolute shebang and native runtime before
launch. Its identity evidence is rechecked only on that same worker between
preparation and launch; controller file identity is never a success oracle.

For activation, the mapped venv bin directory is prepended to worker PATH.
An explicit empty `--env VIRTUAL_ENV=` suppresses activation defaults; explicit
paths without activation do not invent an activation value. Conflicting
activation, parent traversal, escaping environment directories, explicit
controller PATH overrides and missing worker runtimes are refused. Other
environment forwarding follows the existing allowlist and explicit environment
policy. Ambient agent settings are not imported wholesale.

The initial runtime contract supports Linux ELF64 x86-64/AArch64 with the native
glibc loader, absolute
shebangs without arguments, and unambiguous native library resolution. It refuses
unmapped explicit runtimes, missing/incompatible worker files, loader environment overrides, and unsupported loader
search policy. Venv contents are accessed through the verified shared mapping;
validation never starts an interpreter or imports test modules. Package imports
and application behavior remain workload results, not preflight claims. Mapped
paths may differ between hosts: the worker environment must already be valid at
its own path, including its shebangs. This is selection, not venv relocation or
provisioning.

Proven test routes (including Cargo, Go, Node, Swift and supported package test
forms) require one mapped worker identity or an explicit mapped `--worker`.
Ambiguous multiple-worker policy refuses; it cannot select a convenient alternate
worker. Test shims do not resolve controller tools, and shared tests do not probe
controller rustup/rustc. Ordinary builds retain their existing toolchain contract.
Shared execution preserves its existing terminal receipt/recovery protocol:
there is no local test fallback, implicit retry of an uncertain execution or
diversion after failure. Each caller's effective configuration determines its
worker; no host name or worker ID is compiled into the product. In particular,
the root dispatcher's `agnet-test` and a caller's `agent-test-matthew` remain
distinct admissions, not interchangeable aliases.

Absolute paths and a venv PATH entry ahead of the shims can bypass RCH entirely.
Invoke such commands as `rch exec --verification --require-remote -- PROGRAM ARGS...`
(or use `--shell` for supported literal shell source), or enter through an
installed managed RTK/tool shim. RCH does not promise interception of a process
that never reaches it. The original client must approve that authored invocation
before dispatch. Host cutover, profile retirement, fleet provisioning and policy
installation remain external operator work; no service or deployment manager is
added by this feature.

## Hook/CLI Config File (`config.toml`)

Location:
- User: `~/.config/rch/config.toml`
- Project: `.rch/config.toml`

Sections and fields:

### Worker cache, scratch and environment placement

Set these once in the controller's `~/.config/rch/config.toml`; project config
may override individual keys. They apply to the remote execution path used by
`rch exec`, `rch exec --job` and the hook. They do not configure standalone
`rch-wkr execute`, canary self-tests, source transfer staging or the RABS sidecar.

```toml
[execution.storage]
root = "/srv/rch"                 # worker path, preferably on the worker SSD
# cache_root = "/srv/rch/cache"  # overrides root/cache
# tmp_root = "/srv/rch/tmp/jobs" # overrides root/tmp/jobs
# home_root = "/srv/rch/home"    # optional; HOME otherwise stays unchanged
tmp_mode = "env"                 # or "private_mount" on Linux
tmp_retention_hours = 24         # abandoned-job sweep; 0 disables it

[environment.remote]
GOPROXY = "https://nexus.example/repository/go-proxy/"
NPM_CONFIG_REGISTRY = "https://nexus.example/repository/npm-group/"
PIP_INDEX_URL = "https://nexus.example/repository/pypi-group/simple"

[remediation.pooled_target]
store_base = "/srv/rch/targets"  # existing Cargo target-pool configuration
```

With all storage paths unset, native placements remain unchanged. `cache_root` and
`tmp_root` can also be used independently. Paths are absolute POSIX worker
paths; no controller-side tilde, variable or shell expansion is performed.
Configured storage is refused on Windows workers. For a mixed fleet, scope
this configuration to projects routed to POSIX workers.

| Variable | Under the configured cache root |
|---|---|
| `XDG_CACHE_HOME` | `xdg` |
| `CARGO_HOME` | `cargo-home` |
| `GOCACHE`, `GOMODCACHE`, `GOPATH` | `go-build`, `go-mod`, `go-path` |
| `NPM_CONFIG_CACHE`, `BUN_INSTALL_CACHE_DIR` | `npm`, `bun` |
| `UV_CACHE_DIR`, `PIP_CACHE_DIR` | `uv`, `pip` |
| `PLAYWRIGHT_BROWSERS_PATH` | `playwright` |

Package caches persist across jobs. Cargo target keys, target-pool reuse and
artifact retrieval still use RCH's native target policy. A new `CARGO_HOME`
does not copy the old registry credentials/configuration: provision the new
directory if those are required. Changing `HOME` is opt-in because it affects
tool discovery and credentials; explicitly set worker `RUSTUP_HOME` in
`environment.remote` if rustup toolchains remain under the original home.

Remote environment values are literal defaults. Allowlisted controller values
override those defaults; RCH-managed cache/tmp/target paths override both.
Managed placement also overrides the corresponding `--env`/`--forward-env`
values on typed/shared invocations. Other explicit variables retain their values.
Explicit assignments *inside the authored command* retain normal shell
semantics. This is placement policy, not a security sandbox for arbitrary code.
`CARGO_TARGET_DIR`, `RCH_CH_BASE` and the recursion-bypass variable cannot be
set through `environment.remote`. Profile values may contain credentials, so
`config show/get` reports their names and `(set)` rather than their values.
Use worker-side credential provisioning instead of committing secrets.

For a shared-source controller with HDD worker storage, setting only `TMPDIR`
does not relocate language caches. Use the existing placement settings on the
controller (paths below are worker paths):

```toml
[execution.storage]
cache_root = "/mnt/hdd-vibe-coding-share/rch-worker/agnet-test/cache"
tmp_root = "/mnt/hdd-vibe-coding-share/rct"
tmp_mode = "private_mount"

[jobs]
# Controller destination for explicitly retrieved RTK output; no shared mapping.
rtk_tee_root = "/mnt/hdd-vibe-coding-share/rch-controller/rtk-output"
```

Keep the worker tool `PATH` in `[environment.remote]`. `home_root` is optional;
cache placement does not require changing HOME, moving sources or importing
existing user caches. Both native mirrors and shared jobs use `cache_root` for
Go build/module caches, Cargo package cache and Bun's install cache. Go's
resolved `go env GOCACHE GOMODCACHE GOPATH` and actual writes establish placement;
the absence of a particular environment variable does not. Native Cargo target
pools and shared Cargo's authored target outputs retain their existing contracts.

Controller-side native Cargo planning invokes `cargo metadata --locked`. Cargo
may update its package index/cache there even though compilation is remote.
Worker storage settings deliberately do not select controller paths. To keep
that cache off the controller root disk, launch RCH/hooks/shims with the normal
Cargo setting `CARGO_HOME=/mnt/hdd-vibe-coding-share/rch-controller/cargo-home`.
Use a separate controller directory; no existing cache migration is necessary.
RCH still loads Cargo configuration from that home, so operators must preserve
any required registry configuration/credentials when choosing it. Verify actual
controller and worker writes separately. `RCH_STATE_HOME` likewise selects the
controller's RCH journals; it is independent of worker cache placement.

Managed tmp creates a unique `rch-job-<UUID>/tmp` outside the source mirror,
exports `TMPDIR`, `TMP` and `TEMP`, and inherits a lease into the existing RCH
watchdog/process group. The worker needs `flock`, `find`, `mktemp`, hard-link
support on the scratch filesystem, and the `/dev/fd` descriptor view. Cleanup after
success or failure only removes that job directory after its lease is free;
descendants retaining the inherited lease keep it. A killed supervisor or
interrupted connection may leave the directory for the next age-and-lock
sweep. The sweep never kills processes or infers a build's completion. Recovery receipts and result
directories remain in their original locations.

`private_mount` additionally uses `unshare --mount --propagation private` and
binds the job scratch directory over `/tmp`. It requires Linux mount namespace
privileges and the `unshare`/`mount` tools. Missing privileges fail before the
workload runs; there is no silent downgrade or sudo invocation. Storage paths,
source mirrors, target pools and worker tools must resolve outside `/tmp`,
since the private mount hides its original contents. RCH checks the physical
source, target and managed storage paths before starting the workload, including
symlink aliases. Only the workload enters the namespace; the native watchdog
and its `/tmp/rch-run` process record remain in the worker's normal namespace
for cancellation and orphan recovery. Cancellation still targets the same
process group.
If only `tmp_root` is configured, the existing native Cargo cache must also
resolve outside `/tmp`. RCH refuses a hidden native or explicit `CARGO_HOME`
before Cargo runs; configure `cache_root` or a persistent
`environment.remote.CARGO_HOME` when the worker's native cache base is `/tmp`.
`env` mode does not redirect programs that hardcode `/tmp`.

Source mirrors, cache-warm staging and controller storage retain their existing
configuration. Package caches are not swept by the job-tmp cleaner. Existing
disk-pressure telemetry must still observe the volume you use: place the
worker canonical mirror and these paths on that monitored volume, and use
the tool's own cache cleanup for persistent package caches. This setting
does not install a filesystem, impose a quota or guarantee that `/srv/rch`
is disk-backed.

Inspect or change individual keys with, for example:

```bash
rch config set execution.storage.root /srv/rch
rch config set environment.remote.GOPROXY https://nexus.example/repository/go-proxy/
rch config get execution.storage.root --sources
rch config validate
```

### `[general]`
- `enabled` (bool, default `true`) — Master on/off switch for the hook.
- `log_level` (string, default `"info"`) — `trace|debug|info|warn|error`.
- `socket_path` (string, default `"$XDG_RUNTIME_DIR/rch.sock"` if set, otherwise
  `"~/.cache/rch/rch.sock"`; falls back to `"/tmp/rch.sock"`) — Unix socket path
  used to communicate with the daemon.

### `[timeouts]`

- `scale` (number, default `1.0`, inclusive range `1.0..=10.0`) — Multiplies
  bounded slow-path control deadlines for healthy workers whose SSH, filesystem
  scans and locks take longer under load. Both integer and fractional TOML
  values are accepted. `RCH_TIMING_SCALE` overrides the file setting. Empty,
  malformed, non-finite and out-of-range values are errors rather than silently
  falling back to a different policy.

```toml
[timeouts]
scale = 2.5
```

The client resolves defaults, user TOML, project TOML and the environment in that
order. An explicit project `scale = 1` resets a larger user value. The on-disk
configuration cache stores only the file layers; each invocation reapplies the
current environment. The client explicitly exports its validated value to
embedded remote helpers, so workers need no environment setup for that job.

The daemon resolves its own user `config.toml` and `RCH_TIMING_SCALE` at startup,
including starts without a configuration file. Restart `rchd` after changing
its timing policy. A project setting or a variable supplied only to `rch exec`
affects that invocation, not the daemon already running in another process.
To use one fleet policy for both, set it in the user configuration and restart
the daemon, or provide the variable to both processes.

Health monitoring and recovery of recorded workers share the same scaled
`worker_timeout_secs` allowance. SSH connection-pool reuse checks also use the
scale. Toolchain and capability checks keep their original elapsed deadline
through connection setup, lock waits and publication. A late or cancelled
capability check retains the previous complete snapshot; it cannot advertise
new capacity or reset that snapshot's age. A late toolchain verdict cannot
refresh a cached worker exclusion.

Periodic and on-demand telemetry retain their original collection deadline
through SSH and publication. A periodic poll commits its sample and clears
command-failure evidence together after checking the worker's endpoint and
administrative generation. On-demand publication preserves its existing
circuit behavior. Waiting for a busy telemetry cache cannot give an old sample
a new freshness window or clear a failure after the probe deadline. If a timely
remote sample cannot be published locally, the poll leaves existing evidence
unchanged instead of recording a worker command failure. Exhausted remote
polls have a fixed one-second local window to record failure; that window starts
at the remote deadline, permits no more SSH work and cannot overwrite a newer
successful observation.

Cancellation uses one overall deadline starting before recovery admission.
Connection inspection, the remote stop attempt and local settlement consume
that same allowance. Historical recovery checks also retain that deadline while
waiting to publish transport evidence. Queued publication consumes the proof's
lifetime; when a down endpoint recovers, its next probe remains due at the
proof's original expiry. A response at or after expiry remains unconfirmed; the
existing process identity, exact receipt and reservation-retention rules still
apply. A timely remote confirmation stays
recorded if later local settlement expires, while incomplete overall
cancellation retains ownership. Durable completion and fallback disk receipts
both use the scaled ten-second read allowance and terminate their owned local
transport on timeout.

The disk monitor's mandatory completion acknowledgment uses the existing scaled
heartbeat allowance when its pipe is full. The guardian also drains queued
heartbeats before accepting that acknowledgment and normal supervisor exit.
Parent loss, cancellation, abnormal exit and uncertain delivery still stop the
owned process group.

Automatic recovery of a dead client's lease scales its five-minute control
allowance and retains a fixed thirty seconds of local exit slack, within the
one-hour cap. Admission, historical transport verification, SSH inspection,
the recovery client and final journal confirmation consume one original
deadline. The child receives the daemon's resolved timing scale and a
whole-second timeout derived from the remaining allowance; the parent enforces
the exact elapsed boundary. Readiness scans also bound queued lock waits while
retaining candidates and their ownership for a later scan. These limits govern
recovery control work and do not change compiler or test lifetimes.

Worker-side source namespace location and cancellation settlement share one
five-second lock-admission budget multiplied by the transported scale. Current
and legacy activity and metadata locks consume that same original window;
waiting for the next lock does not renew it. A lock becoming free at or after
the deadline cannot admit a registry transaction. The enclosing metadata
guardian keeps its separate scaled fifteen-second program limit. Expiry
retains the cancellation obligation and grants no source or slot release.

Recovery of temporarily bypassed workers keeps one captured allowance across
its concurrency queue, admission, SSH setup, capability probes and optional
canary. Telemetry retains its original, unscaled freshness limit through local
publication and the canary; a longer control allowance cannot make an old
sample current. An exhausted remote phase has a fixed one-second allowance for
local failure bookkeeping, with no further SSH work.

Full worker rejoin stages the durable record removal before the final evidence
check and acquires all live eligibility and circuit guards before committing.
Expired or cancelled queued work retains quarantine. The final check uses the
original deadline, telemetry expiry, endpoint and administrative authority.
Once the atomic replacement commits under valid evidence, its outcome remains
explicit even if the directory flush takes longer; unconfirmed durability
retains the live quarantine for a later recovery attempt.

Newly durable, owner-validated job completion requests a fresh probe of the
saved worker endpoint when recovery is waiting on backoff. The hint bounds
queued local waits to one second; an admitted durable schedule write finishes
synchronously. It preserves administrative disable/drain intent, quarantine,
failure counters, active probes, and the spacing between successful recovery
probes. Duplicate completion acknowledgments do not renew the hint. Returning
slots supplies no health evidence: normal probes and any required canary must
still pass before the worker can accept builds again.

The affected operations are worker toolchain/capability/telemetry probes,
embedded disk-monitor admission and heartbeat observations, source-namespace
control, cancellation observation and settlement, and completion-receipt
retries. Their enclosing transport budgets must allow the same scaled work.
Retry windows remain bounded by elapsed time. The shared duration policy caps
each scaled control budget at one hour, even at scale 1.0; oversized configured
base budgets and multiplication overflow cannot create an unbounded deadline.
Fractional values remain fractional inside the control deadlines. OpenSSH's
integer-only `ConnectTimeout` rounds upward: a five-second connection budget
at scale `2.5` becomes `12.5s` internally and `13s` in the SSH argument.
The enclosing elapsed deadline still applies; rounding the transport argument
does not grant extra time to publish a result.

The scale does not change compiler/test lifetimes, signal-escalation grace,
queue limits, periodic polling cadence, worker-exclusion cooldowns, resource or
disk thresholds, or process-ownership evidence. A larger deadline cannot
authorize a signal, declare an unknown process dead, bypass disk admission or
release a reservation without its existing confirmation. Source acquisition,
source release, completion receipts and telemetry reject evidence arriving at
or after their elapsed deadline. An incomplete ownership acknowledgment remains
a failure even when the transport exits successfully.

Scope binding and launch admission may retry an unknown observation while their
original deadline is open. They recheck cancellation and process identity and
keep the execution gate closed until positive evidence is available. Retries
refuse a stopped or backward-moving observation clock. Cancellation settlement
also stays bounded and retains the process record when cleanup is unconfirmed.

Use `rch config set timeouts.scale 2.5`, `get`, `reset`,
`show --sources`, `diff` or `export` to manage and inspect this setting.

### `[compilation]`
- `confidence_threshold` (float, default `0.85`) — Minimum classifier confidence
  to intercept a command.
- `min_local_time_ms` (u64, default `2000`) — Skip interception if the estimated
  local runtime is shorter than this. Uses timing history from past builds.
- `remote_speedup_threshold` (float, default `1.2`) — Minimum predicted speedup
  ratio (local/remote) required for offloading. Set to `1.0` to always offload
  when other criteria are met. Set higher (e.g., `1.5`) to only offload builds
  predicted to be significantly faster remotely.

### `[transfer]`
- `compression_level` (u32, default `3`) — zstd compression level.
- `exclude_patterns` (list) — Patterns excluded from source upload. Defaults include:
  `target/`, `.git/`, `node_modules/`, common build caches, and
  coverage output. Use `rch config show` to see the full effective list. These
  patterns do not filter artifact downloads.
- `cargo_retrieval_exclude_dirs` (list, default `[]`) — Literal directories
  relative to the Cargo target root that stay on the worker, for example
  `debug/.wrapper-shims` or `aarch64-unknown-linux-gnu/release/.wrapper-shims`.
  These add to built-in cache exclusions and never inherit upload exclusions.
  Use the actual directory name for a custom profile. No globs, absolute paths,
  empty, `.` or `..` components, trailing slashes, backslashes, colons, control
  characters or leading/trailing whitespace are accepted. Interior spaces and
  Unicode are supported. The limit is 128 directories, each at most 4096 bytes.
  A project list replaces the user list; `[]` clears it. Use `rch config get`,
  `set`, `reset`, `show --sources`, `diff` or `export --format json` to inspect
  and manage this setting.
  Successful `cargo build`, ordinary `cargo zigbuild`, and `test/bench --no-run`
  delivery requires durable POSIX execution and a complete Cargo output receipt;
  rules overlapping required executables, libraries, sidecars or priority
  includes refuse delivery.
  Full builds use human output; explicit Cargo JSON remains limited to the
  existing named-executable contract for ordinary Cargo commands when its
  evidence permits. Zigbuild requires the default message format. An explicit
  `--target universal2-apple-darwin` is refused for this opt-in policy.
  Unsupported command/format combinations refuse before remote execution.
  Streaming check, clippy, running tests, native outputs and explicit result
  directories are unaffected. See
  [Cargo target exclusions](../recovery-artifact-selection.md#cargo-target-exclusions)
  for the supported command grammar and immutable recovery behavior.
- `ssh_server_alive_interval_secs` (u64, optional) — Sets `ssh -o ServerAliveInterval`
  for remote execution and rsync transfers to reduce dropped connections on flaky networks.
- `ssh_control_persist_secs` (u64, optional) — Positive values opt Unix dispatches
  into one supervised foreground SSH connection, shared by preparation, transfers,
  execution and cleanup. When daemon connection pooling is enabled and its
  keepalive and idle settings match, the dispatch borrows the daemon's connection
  under its admitted build and wrapper identity. The open local lease pins that
  connection through cleanup, then leaves it warm for the next dispatch. Only
  one external dispatch borrows a master at a time; a busy pool, an older daemon,
  or different project settings use the existing dedicated per-dispatch connection.
  That dedicated connection is reaped after cleanup. Both paths keep the SSH
  process supervised, without a detached background ControlPersist process.
  Loss of a granted lease stops new channels and retains unconfirmed work for
  recovery; it never redials or replays an admitted command. Unset or `0` keeps
  one-shot transports. Windows workers and automatic
  recovery also retain their one-shot transports. Enable it for high-latency
  workers. A dispatch makes many short SSH requests, and without it each one
  pays a fresh handshake: several seconds per request on an intercontinental
  link, against about half a second on a reused connection. One such setup
  (#132) cut the fixed per-`rch exec` overhead from about 60 s to about 24 s.
  Without a matching daemon pool, the dedicated connection lasts for one dispatch
  only, so each `rch exec` pays one handshake.
- `sync_timeout_ms` (u64, optional; `1000..=3600000`) — Per-attempt timeout for
  uploading source to the worker. When unset, RCH uses a payload-aware default:
  30 seconds plus one second per MiB at a conservative 1 MiB/s floor, capped at
  one hour. Each retry receives this full timeout and resumes the same partial
  immutable-base upload. This setting does not affect remote Cargo execution or
  artifact-return timeouts.
- `source_sync_silence_timeout_secs` (u64, default `120`) — Abort a source sync
  after this many seconds with no rsync output at all (no progress refresh,
  stats, or itemized line). This detects a dead channel or wedged rsync far
  faster than the wall-clock `sync_timeout_ms` cap, while a large but
  progressing transfer is never affected: every `--info=progress2` refresh
  counts as forward progress. On a stall, the hook releases the worker's
  reservation and retries the build on another admissible worker. `0` disables
  silence detection.
- `rsync_bin` (string, optional) — Explicit rsync binary for every local
  transfer. Unset (the default) lets RCH resolve one: the `PATH` rsync when it
  is rsync 3.1 or newer, otherwise a modern rsync from
  `/opt/homebrew/bin`, `/usr/local/bin`, or `/opt/local/bin`, otherwise the
  `PATH` binary driven with an openrsync/rsync 2.6.9-compatible flag set (no
  `--info=*`, zlib instead of zstd, no `--append-verify`; the zero-build-output
  detector fails open). `~` is expanded and a bare name is looked up on `PATH`.
  The `RCH_RSYNC_BIN` environment variable overrides this setting. `rch doctor`
  shows the resolved binary and flavour.

### `[circuit]`

- `failure_threshold` (u32, default `3`; alias `down_after_failures`) — Consecutive failures to open; consecutive connection failures also mark the worker temporarily offline.
- `success_threshold` (u32, default `2`) — Consecutive successes to close.
- `error_rate_threshold` (float, default `0.5`) — Error rate to open in window.
- `window_secs` (u64, default `60`) — Rolling error window size.
- `open_cooldown_secs` (u64, default `30`) — Cooldown before half-open.
- `half_open_max_probes` (u32, default `1`) — Concurrent probes allowed.
- `command_failure_threshold` (u32, default `2`) — Consecutive remote command failures to open, tracked separately from connection failures.
- `open_cooldown_max_secs` (u64, default `480`) — Maximum exponential circuit cooldown after repeated reopens, never less than `open_cooldown_secs`.
- `recovery_probe_interval_secs` (u64, default `300`) — Minimum interval between single bounded SSH attempts while offline. A larger `open_cooldown_secs` also applies. Other background polling waits for recovery; the first successful recovery probe restores transport availability.

These settings support `rch config set`, `get`, `reset`, `show --sources`, and `diff`.
The failure threshold and recovery probe interval must be positive. Restart
`rchd` after changing daemon circuit settings. `rch workers disable <id>`
suppresses connections until an explicit enable; the administrative state is
durable across daemon restarts.

Example:

```toml
[general]
enabled = true
log_level = "info"
socket_path = "~/.cache/rch/rch.sock"

[compilation]
confidence_threshold = 0.85
min_local_time_ms = 2000
remote_speedup_threshold = 1.2

[transfer]
compression_level = 3
exclude_patterns = ["target/", "node_modules/"]
# Optional worker-private directories relative to the Cargo target root.
# cargo_retrieval_exclude_dirs = ["debug/.wrapper-shims", "debug/.kache-build-script-shims"]
ssh_server_alive_interval_secs = 30
ssh_control_persist_secs = 60

[circuit]
failure_threshold = 3
success_threshold = 2
error_rate_threshold = 0.5
window_secs = 60
open_cooldown_secs = 30
half_open_max_probes = 1
command_failure_threshold = 2
open_cooldown_max_secs = 480
recovery_probe_interval_secs = 300
```

### `[path_topology]`
- `source_root` (string, optional) — Controller source tree when sources and
  worker mirrors occupy different namespaces. Projects and relative path
  dependencies keep their paths relative to this root under `canonical_root`.
  Source and mirror roots must be disjoint, including resolved symlinks.
- `canonical_root` (string, optional, default `"/data/projects"`) — Canonical
  project root directory. Override this on systems where `/data/projects` is
  unavailable (e.g., macOS with SIP).
- `alias_root` (string, optional, default `"/dp"`) — Symlink alias root that
  points at the canonical root.

Environment variable overrides:
- `RCH_CANONICAL_PROJECT_ROOT`
- `RCH_ALIAS_PROJECT_ROOT`
- `RCH_SOURCE_PROJECT_ROOT`

Example (macOS):

```toml
[path_topology]
canonical_root = "/Users/me/Projects"
alias_root = "/Users/me/p"
```

For repositories on a shared source mount and a separate native worker mirror:

```toml
[path_topology]
source_root = "/mnt/vibe-coding-share"
canonical_root = "/mnt/hdd-vibe-coding-share/rch-worker/agnet-test/projects"
alias_root = "/mnt/hdd-vibe-coding-share/rch-worker/agnet-test/projects-alias"

[compilation]
native_toolchain = "1.93.1"

[environment.remote]
PATH = "/opt/rch/toolchains/clippy-1.93.1/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
```

The ordinary Cargo/clippy PATH shims and `rch exec -- cargo test` use this
mapping. Sources remain on the source mount; rsync writes only to the separate
mirror, builds use worker output directories, and the existing native artifact
contract returns outputs to the originating repository. Worker preflight also
rejects mirror destinations that resolve into source or outside the mirror.
Use relative `--manifest-path`, workspace-member and path-dependency paths with
this mapping. Absolute authored Cargo source paths are refused because copying
them unchanged would select the original shared source on the worker. Optional
repository-updater convergence is skipped for this mapping; rsync updates the
owned mirror directly.

`compilation.native_toolchain` explicitly chooses an exact native Rust version
for unpinned projects on workers without rustup. Both admission and execution
check `rustc --version`, Cargo and clippy availability; this option does not
install tools. Set `environment.remote.PATH` to expose private native tools;
the ordinary SSH login PATH need not contain them. Use a complete literal PATH
(including system utilities), without `$PATH` expansion. Native Cargo/clippy
and explicit shared execution both apply these remote defaults.

Rust admission carries the caller's resolved remote environment, including
project overrides, allowlisted controller values and configured cache/home
placement. The daemon applies it to the entire toolchain probe. Probe caches
and queued recovery are bound to that environment, so one PATH cannot reuse
another PATH's verdict. With a configured native PATH, the exact-version probe
is authoritative instead of the ordinary-PATH compiler inventory.
Install matching `rch` and `rchd` builds for this
contract. Older callers use the daemon's startup `environment.remote` defaults;
changing those defaults for older callers requires a daemon restart.
Admission does not allocate job scratch: managed tmp/target placement still
occurs only after ownership is established.
Command/project toolchain pins and `RUSTUP_TOOLCHAIN` are refused
under this policy. Leave it unset for the existing rustup toolchain contract.
This does not establish compatibility with projects requiring nightly Rust.

Keep execution scratch separate from both source and mirror. On the existing
shared-mount installation, retain the short worker `tmp_root` of
`/mnt/hdd-vibe-coding-share/rct`, `tmp_mode = "private_mount"`, and the managed
`TMPDIR` rewriting. Changing source topology does not require moving caches
or lengthening Unix socket paths.

For explicit shared jobs, a requested `--timeout` that finishes verified owned
process cleanup, durable completion and byte-stream delivery returns exit 124
with `outcome = "deadline_exceeded"`. SIGINT/SIGTERM uses exit 130 and
`outcome = "interrupted"`. The daemon receives that same terminal status and
releases this job's slots before the CLI reports completion. Ordinary workload
exit 137 is still a completed nonzero command. Missing completion, unverified
cleanup, output delivery failure or an unacknowledged release remains a control
failure with retained recovery ownership and no automatic replay.

#### Worker compatibility and permanent namespace refusals

For ordinary source mirrors, each selected worker must resolve the configured
canonical and alias roots to **the same physical directory**. The worker may
use a different symlink layout: both roots can be symlinks to one directory.
However, `/dp -> /data/projects` and a separate real `/Users/me/Projects`
directory are incompatible with a request for `/Users/me/Projects` plus `/dp`.
The initializer refuses that mapping before taking source authority or copying
sources. It never replaces an existing alias or merges distinct source trees.

A confirmed `RCH_SOURCE_TOPOLOGY_INCOMPATIBLE` refusal is permanent for that
worker endpoint and requested mapping. After acknowledging the failed
reservation, `rch exec` may select a different eligible worker within the
caller's requested worker set. A pinned incompatible worker, or a pool containing
only workers known to reject that mapping, exits **1**, including when
`RCH_REQUIRE_REMOTE=1`. It does not exit 103 or execute the command locally.
JSON reports `outcome: "refused"`,
`fallback_reason: "source_topology_incompatible"`, and the stable error marker;
the initialization failure identifies the worker and the configured/physical
paths. No compiler exit is invented for a command that never started.

These confirmed preflight refusals do not spend the execution retry budget
(`RCH_MAX_REMOTE_ATTEMPTS`, default `3`). Each rejected worker is excluded from
the invocation, so relocation remains bounded by the eligible worker set.
Actual execution and other pipeline failures still consume attempts, and
`--source-content-receipt` remains restricted to its single selected worker.

The daemon saves namespace-initialization refusals across restarts. It excludes only the
recorded endpoint/mapping pair: another worker, or a different compatible mapping
on the same worker, remains eligible. Last-success affinity cannot override this
exclusion. Isolated overlays, source-content receipt jobs, and off-root staging
use their staging namespace as the placement key. A transient overlapping source
owner remains separately classified and may still produce retryable exit 103.
If another compatible worker is temporarily busy, the normal capacity retry
policy still applies to that worker.

The admitted reservation records the exact requested roots. A refusal report
cannot exclude a different mapping, and final admission checks the saved
exclusions again in case another attempt reported a conflict during selection.
Jobs admitted before this scope was recorded can complete normally; their late
reports do not create new exclusions for unproven mappings.

If startup quarantines contradictory ownership records, it preserves every
independently validated topology exclusion and archives the original snapshot
before replacing it. If the snapshot is truncated, malformed, or has invalid
topology records, startup retains the original file and stops with its path and
repair instructions. An unreadable snapshot cannot establish that no permanent
exclusions existed. Restore a valid ownership snapshot instead of deleting it to
make an incompatible worker eligible again.

Worker capability reports also identify the roots they actually checked. A
confirmed physical conflict for those exact roots can prevent selection before
namespace initialization. A probe for different roots cannot prove the requested
mapping incompatible; namespace initialization still validates it before source
authority is acquired. Missing paths and failed probes are not classified as
confirmed physical conflicts. These capability observations are updated by the
worker probe; they cannot clear a saved namespace-initialization refusal.

Inspect the exact refusals with:

```bash
rch workers list --json
rch workers capabilities --json
rch status --workers --json
```

Each affected worker exposes `source_topology_mismatches` with its requested
mapping and diagnostic detail. To continue immediately, select a compatible
worker, for example `rch exec --worker compatible-builder -- cargo check`, or
remove an unnecessary pin so RCH can select an eligible peer. To restore an
excluded mapping, have the operator reconcile its physical layout safely after
checking existing source owners and the contents of both trees. Do not replace
an existing alias, remove a real directory, or change dispatcher topology merely
to suppress the refusal. Once the mapping actually resolves to one directory:

```bash
rch workers capabilities --refresh
```

Refresh performs a read-only check of saved namespace refusals. Only a complete,
successful check of the exact mapping and current endpoint clears the saved exclusion;
failed probes, ordinary healthy-worker reports, elapsed time, and daemon restarts
do not clear it. Refresh does not create directories, replace links, or release
source ownership. Existing ownership and execution-recovery uncertainty always
retain their stricter no-replay rules.

### `[api]` — daemon status API over the tailnet

`rchd`'s rich state (`/status`, `/workers/capabilities`) lives on a `0600` Unix
socket that only the local user can read. This section serves the same JSON on
a TCP listener so agents and the fleet dashboard on *other* machines can ask a
dispatcher "why are you local-only right now?" without ssh. It is designed for
a Tailscale tailnet and is **off** unless `bind` is set.

- `bind` (string, default `""` = off) — `"tailscale"` resolves this machine's
  Tailscale IPv4 at daemon start (port 9101); `"tailscale:PORT"`, `"IP:PORT"`
  or `"[v6]:PORT"` are taken literally. The address must be loopback or inside
  Tailscale's ranges (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`); anything else is
  refused at startup — the payload carries worker hosts and IPs.
- `token` (string, optional) — bearer token required on `/status`,
  `/workers/capabilities`, `/workers/config`,
  `/repo-convergence/status[?worker=<id>]`. Sent as
  `Authorization: Bearer <token>` or `X-Rch-Token: <token>`.
- `token_file` (string, optional) — file holding the token (trimmed, `~`
  expanded). Wins over `token`. Keep it `0600`.
- `no_token` (bool, default `false`) — serve the status routes with no token.
  Honoured only when no token is configured and must be set explicitly, so an
  empty token is never an accidental open door.
- `allow_any_addr` (bool, default `false`) — permit a bind outside loopback and
  the Tailscale ranges. You almost never want this.

`/health`, `/ready`, `/metrics` and `/budget` are served on the same listener
without a token, exactly as on loopback `:9100`. A bad `[api]` section is
logged with its fix and the daemon keeps running without the API — a dashboard
knob must never stop builds. CLI overrides: `rchd --api-bind`,
`rchd --api-token-file`. Set from the CLI:

```bash
head -c 32 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=' > ~/.config/rch/api.token
chmod 600 ~/.config/rch/api.token
rch config set api.bind tailscale
rch config set api.token_file ~/.config/rch/api.token
# then restart rchd; verify from another tailnet box:
curl -H "Authorization: Bearer $(cat ~/.config/rch/api.token)" http://100.x.y.z:9101/status | jq .daemon
```

### `[dashboard]`
- `url` (string, optional) — where the fleet dashboard is served, e.g.
  `https://rch-fleet.vercel.app`. `rch web` opens it (`--url` and
  `RCH_DASHBOARD_URL` override). Agents use `<url>/api/fleet?view=help`.

## Workers Config (`workers.toml`)

Location: `~/.config/rch/workers.toml`

Each worker entry:
- `id` (string, required) — Unique identifier.
- `host` (string, required) — Hostname or IP.
- `user` (string, default `"ubuntu"`) — SSH user.
- `identity_file` (string, default `"~/.ssh/id_rsa"`) — SSH key path.
- `total_slots` (u32, default `8`) — CPU slots available.
- `priority` (u32, default `100`) — Higher = preferred.
- `tags` (list, default `[]`) — Descriptive labels; worker selection ignores
  them. Use `os`, `tools` or `priority` to affect selection (see
  [Worker Selection](../extending/custom-worker-selection.md)).
- `tools` (list, default `[]`) — Verified named tool probes; see below.
- `enabled` (bool, default `true`) — Skip worker if false.

Example:

```toml
[[workers]]
id = "worker-1"
host = "203.0.113.20"
user = "ubuntu"
identity_file = "~/.ssh/id_rsa"
total_slots = 16
priority = 100
tags = ["ssd", "fast"]
enabled = true
tools = [
  { name = "clang",  command = ["clang", "--version"] },
  { name = "ld.lld", command = ["/usr/bin/ld.lld", "--version"] },
]
```

### `tools` — verified named tool probes

Each entry declares a **fixed argv** that the worker runs as its configured
user. The probe is judged by **exit status alone** — zero means present,
anything else (missing binary, error exit, signal) means absent — and its
output is discarded so a chatty tool cannot corrupt the fact stream.

- `name` (string, required) — ASCII letters, digits, `-`, `_`, `.` or `+`.
  Anything else (a space, an `=`, a control character) is **refused when the
  config loads**: such a name could not survive the probe's `RCH_FACT
  tool=<name>` format and would be read back as a different name, which is a
  silent capability lie rather than a loud config error.
- `command` (list of strings, required, non-empty) — the exact argv. It is
  never caller-supplied; RCH exposes no general remote-shell probe API,
  because a caller that could ask a worker to run an arbitrary command "to
  check for a tool" would be a remote execution primitive wearing a
  capability-probe hat.

Results appear in `rch workers capabilities --refresh` under **Named tools**,
split into `verified:` and `failed:`. The split matters: a worker that
declared a tool whose probe fails is broken, while a name nothing declared is
usually a typo or a fleet that was never configured for it.

Declaring no `tools` sends the worker the byte-identical capability command it
has always received, so adding probes to one worker cannot disturb the rest of
a fleet — including workers still running an older `rch-wkr`.

Jobs require them with `rch exec --job --require-tool NAME`, or per project:

```toml
# .rch/config.toml or ~/.config/rch/config.toml
[jobs]
required_tools = ["clang"]
```

Project defaults add to `--require-tool` in **job mode only**. Explicit
`--require-tool NAME` also applies to normal compilations without bypassing
their classifier or Rust target/toolchain requirements. Required tools demand
strict remote execution; forced-local or disabled configuration refuses them.
Both client and daemon need the verified-tools endpoint; older daemons reject
it before worker reservation instead of ignoring the requirement.

A required tool no worker has verified admits no
worker at all; selection reports
`capability_missing:tool:<name>:probe_failed` or `...:not_declared`.

`required_tools` and `--require-tool` (alias `--require-toolchain`) also take
exact runtime versions, `node@MAJOR.MINOR.PATCH` and `bun@MAJOR.MINOR.PATCH`
(for example `required_tools = ["node@22.11.0"]`). They match the version in
the worker's reported capabilities exactly; ranges, partial versions and
aliases are refused, and a mismatch reports
`capability_missing:runtime_version:node:required=<v>:observed=<v>`. Rust has
no such form: pin it with an exact `rust-toolchain.toml` channel, which RCH
preflights on the worker (`rustup run <toolchain> rustc --version`) before
selecting it.
These cached presence probes do not identify the actual compiler or SDK bytes
used in a particular build. `rch admit --require-tool NAME -- <command>` is a
static requirement preview, not live worker or release qualification.

## Daemon Config (`daemon.toml`)

Location: `~/.config/rch/daemon.toml`

Fields:
- `socket_path` (default `$XDG_RUNTIME_DIR/rch.sock` or `~/.cache/rch/rch.sock`)
  — Unix socket path.
- `health_check_interval_secs` (default `30`) — Health check cadence.
- `worker_timeout_secs` (default `10`) — Mark worker unreachable after timeout.
- `max_jobs_per_slot` (default `1`) — Max concurrent jobs per slot.
- `connection_pooling` (default `true`) — Reuse SSH connections.
- `log_level` (default `"info"`) — Daemon logging level.
- `[project_lanes]` (default empty) — how many builds of one project a worker
  may run at once, keyed by worker id. Without it, a worker runs at most one
  build per project, because builds share the worker's mirror of the project.
  Lane `k > 0` syncs into its own mirror, `<root>.rch-lane-<k>`, with its own
  source lock and target dir. Each lane costs a full extra mirror on disk, so
  give lanes only to workers with the disk, cores and slots for them.
  Values are clamped to 1-8, and changes take effect after a daemon restart:

  ```toml
  [project_lanes]
  hz3 = 2
  hz4 = 2
  ```

## Environment Variables (RCH_*)

RCH uses environment variables for overrides, tooling, and testing. The list
below groups variables by intent. If you are unsure whether a variable is
applied in your version, verify with `rch config show --sources` or `rch --help`.

### Core runtime overrides (hook/CLI)
These are read by the hook configuration loader:

- `RCH_ENABLED`
- `RCH_TIMING_SCALE` (validated `[timeouts].scale` override, finite `1.0..=10.0`)
- `RCH_LOG_LEVEL`
- `RCH_SOCKET_PATH`
- `RCH_CONFIDENCE_THRESHOLD`
- `RCH_MIN_LOCAL_TIME_MS`
- `RCH_REMOTE_SPEEDUP_THRESHOLD`
- `RCH_COMPRESSION_LEVEL`
- `RCH_COMPRESSION` (legacy alias for `RCH_COMPRESSION_LEVEL`)
- `RCH_SYNC_TIMEOUT_MS` (per-attempt source-upload timeout; `1000..=3600000`)
- `RCH_CANONICAL_PROJECT_ROOT`
- `RCH_ALIAS_PROJECT_ROOT`

`rch config export` emits the loader-consumed names above so exported shell or
`.env` output can be sourced directly. Use `rch config show --sources` to verify
which layer supplied each value.

### CLI/daemon options (documented in `rch --help` / validators)

- `RCH_PROFILE`
- `RCH_LOG_FORMAT`
- `RCH_DAEMON_SOCKET` (legacy alias for `RCH_SOCKET_PATH`; the canonical name wins when both are set)
- `RCH_DAEMON_TIMEOUT_MS` (daemon socket connect/read timeout in milliseconds, `100..=600000`, default `5000`; the select-worker wait keeps `RCH_DAEMON_RESPONSE_TIMEOUT_SECS` / `RCH_DAEMON_WAIT_RESPONSE_TIMEOUT_SECS`)
- `RCH_TRANSFER_ZSTD_LEVEL` (legacy alias for `RCH_COMPRESSION_LEVEL`, lowest precedence)
- `RCH_ENABLE_METRICS`
- `RCH_TEST_MODE`
- `RCH_WORKER` (preferred worker override)
- `RCH_WORKERS` (comma-separated preferred worker override list)

SSH identities are per worker (`identity_file` in `workers.toml`); there is no
global `RCH_SSH_KEY` override.

### Integration variables
Read by the integration points described in
[Integration Points](../extending/integration-hooks.md):

- `RCH_JSON`, `RCH_OUTPUT_FORMAT` (`json` or `toon`), `TOON_DEFAULT_FORMAT`
  — machine-readable output for any command.
- `RCH_OTEL_ENABLED`, `RCH_OTEL_EXPORTER_OTLP_ENDPOINT` (falls back to
  `OTEL_EXPORTER_OTLP_ENDPOINT`), `RCH_OTEL_EXPORT_INTERVAL_SECS`,
  `OTEL_SERVICE_NAME` — OTLP metrics export.
- `RCH_SHIM_LOCAL_IDE` — set to `1` to make the cargo shim run that build
  locally.

RCH runs no pre-build, post-build or worker-selection scripts, so it sets no
variables for them.

### Fleet dashboard

- `RCH_DASHBOARD_URL` — the URL `rch web` opens (overrides `[dashboard] url`).

### Installer / setup helpers

- `RCH_CONFIG_DIR`
- `RCH_INSTALL_DIR`
- `RCH_NO_COLOR`
- `RCH_NO_HOOK`
- `RCH_SKIP_DOCTOR`
- `RCH_INIT_HOST`
- `RCH_VERBOSE`

### Mocking, test, and CI helpers

- `RCH_MOCK_SSH`
- `RCH_MOCK_CIRCUIT_OPEN`
- `RCH_MOCK_NO_RUSTUP`
- `RCH_MOCK_RSYNC_BYTES`
- `RCH_MOCK_RSYNC_FAIL_ARTIFACTS`
- `RCH_MOCK_RSYNC_FAIL_SYNC`
- `RCH_MOCK_RSYNC_FILES`
- `RCH_MOCK_SSH_DELAY_MS`
- `RCH_MOCK_SSH_EXIT_CODE`
- `RCH_MOCK_SSH_FAIL_CONNECT`
- `RCH_MOCK_SSH_FAIL_EXECUTE`
- `RCH_MOCK_SSH_STDERR`
- `RCH_MOCK_SSH_STDOUT`
- `RCH_MOCK_TOOLCHAIN_INSTALL_FAIL`
- `RCH_E2E_VERBOSE`
- `RCH_E2E_WORKERS_FILE`
- `RCH_E2E_WORKER_HOST`
- `RCH_E2E_WORKER_ID`
- `RCH_E2E_WORKER_KEY`
- `RCH_E2E_WORKER_SLOTS`
- `RCH_E2E_WORKER_USER`
- `RCH_CIRCUIT_FAILURE_THRESHOLD`
- `RCH_CIRCUIT_RESET_TIMEOUT_SEC`
- `RCH_PRESET`
- `RCH_BAD_BOOL`
- `RCH_TEST_`
- `RCH_TEST_1`
- `RCH_TEST_123`
- `RCH_TEST_12345`
- `RCH_TEST_99999`
- `RCH_TEST_BOOL_FALSE`
- `RCH_TEST_BOOL_TRUE`
- `RCH_TEST_LIST`
- `RCH_TEST_MARKER_UNIQUE_12345_XYZ`
- `RCH_TEST_OK`
- `RCH_TEST_OPT`
- `RCH_TEST_SRC`
- `RCH_TEST_U64`
- `RCH_TEST_U64_OOR`
- `RCH_TEST_WORKER_HOST`
- `RCH_TEST_WORKER_KEY`
- `RCH_TEST_WORKER_USER`

### Documented but not yet wired in code

These appear in docs/README but are not currently used by the config loader:

- `RCH_BYPASS`
- `RCH_DRY_RUN`
- `RCH_LOCAL_ONLY`
- `RCH_STREAM_MODE`
- `RCH_NO_CACHE`

## Per-Project Configuration

Use `.rch/config.toml` when you need project-specific behavior (e.g. disable
RCH for a repo or change thresholds). Only the sections above are recognized;
unknown keys are ignored.

## Debugging Configuration

- `rch config show` — Show effective config
- `rch config show --sources` — Show value origins
- `rch config export` — Export config to shell/.env format
- `rch doctor` — Diagnose common misconfigurations

## Related Docs

- `docs/QUICKSTART.md`
- `docs/TROUBLESHOOTING.md`
- `docs/runbooks/configuration-troubleshooting.md`
