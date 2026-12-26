# RCH managed fleet upgrades and rollback

Run the [fleet script](../../scripts/rch-fleet.sh) from this repository as
`matthew` on `u25-claude1`. The same script handles all four hosts. It
operates on an existing managed installation and never creates a service.

## Check first

```bash
bash scripts/rch-fleet.sh ready
```

`ready` is read-only. It discovers the active product revision, checks the
three files in the matching incoming bundle against the running installation,
checks the helper selected by this checkout, then validates the retained
release on all four hosts. `READY` and exit 0 mean the current baseline is
usable. If work is running, `BUSY` identifies the service. Exit 3 with
`INPUTS VERIFIED` means the files passed but switching must wait.
Other failures need investigation. The incoming bundle for a **new** revision
is checked by that revision's deploy preview.

Expect four `LIVE` rows with the same full Git revision, one `HASH` per
installed executable and four `UNIT` rows. Each controller account is
checked against both the live and retained frontend. Each `UNIT`
shows service, PID, local UID, worker ID and start time in Unix seconds. Save
the current revision and hashes for recovery. For a health-only check run
`bash scripts/rch-fleet.sh audit`, optionally followed by an expected full commit.

The source of truth is `hosts`, `inventory` and `account` in the script.
There is one `/opt/rch/current` selector per machine and one controller per
configured UID. Accounts share executables and keep their own sockets and
credentials. No service is needed per client, shell, profile or revision.

| Host | Account | Unit | Socket | Remote identity |
| --- | --- | --- | --- | --- |
| code1 | root | rchd | /run/rch/rch.sock | agent-test root |
| code1 | matthew | rchd-matthew | /run/rch-matthew/rch.sock | agent-test matthew |
| claude1 | matthew | rchd-claude1 | /run/rch-claude1/rch.sock | agent-test root |
| u26-agy1 | root | rchd-agy1 | /run/rch-agy1/rch.sock | agent-test root |
| agent-test | root and matthew | on demand | none | one shared rch-wkr |

The root worker ID is spelled `agnet-test` in RCH. The SSH alias is
`agent-test`. Matthew uses `agent-test-matthew` and stays UID 1000 on both
ends. Keep the system storage guard and Matthew's isolated SSH entry in place.
Replacing the outer `/usr/local/bin/rch-wkr` would skip the storage checks.

## Upgrade a prepared release

Use a trusted checkout of this tooling. The operator needs existing passwordless
sudo on claude1 and the configured root SSH aliases for code1, u26-agy1 and
agent-test. Host-key checking stays enabled. The hosts use Bash, GNU coreutils,
systemd, jq, OpenBSD nc, ss and util-linux. No local test interpreter is needed.

Set `REV` once to the approved 40-character lowercase **product** commit.
Documentation and tooling commits have their own IDs. Use the revision
embedded in the binaries. An arbitrary Git HEAD cannot replace a built release.

### Direct upgrade from a verified bundle

If the bundle is already in `/opt/rch/incoming/$REV` on agent-test, skip to
[Upgrade from the incoming directory](#upgrade-from-the-incoming-directory).
Otherwise point the coordinator at the approved absolute directory on
agent-test and the SHA-256 **of the SHA256SUMS file** from the trusted
build receipt. The directory and files must be root-owned, without symlinks
or group or world write permissions. Keep the directory unchanged during use.

```bash
read -r -p 'Approved product commit ' REV
read -r -p 'Verified directory on agent-test ' BUNDLE
read -r -p 'Approved manifest SHA-256 ' MANIFEST_SHA
bash scripts/rch-fleet.sh deploy "$REV" --from "$BUNDLE" "$MANIFEST_SHA"
```

Compare the printed hashes with the build receipt. Once authorized, import,
upgrade and check the fleet with one command.

```bash
bash scripts/rch-fleet.sh deploy "$REV" --from "$BUNDLE" "$MANIFEST_SHA" --apply
```

Import verifies all three files and their embedded revision before publishing
the directory on agent-test. A different build at the same revision is refused.
The retained bundle is independent of the original build directory. Use this
path for routine new releases without copying files to each host separately.

### Upgrade from the incoming directory

```bash
read -r -p 'Approved full product commit: ' REV
bash scripts/rch-fleet.sh deploy "$REV"
```

Without `--apply`, deploy and rollback only inspect. Compare `PIN` digests
with the trusted build receipt. The plan checks the current installation and
source artifacts. Compatibility of an incoming release on each destination
is checked during staging before any switch. When the deployment and its four
targets are authorized, run this one command.

```bash
bash scripts/rch-fleet.sh deploy "$REV" --apply
```

1. The script checks all four controllers, stops if any work is pending,
   and copies the necessary executables through SSH.
   Code1 gets `rch`, `rchd` and `rch-wkr`. Claude1 and agy1 get the first two.
   Agent-test gets only `rch-wkr`. Existing different bytes at a release path
   cause a refusal. No old releases are pruned.
2. Each file under `/opt/rch/releases/<commit>/bin` must be root-owned,
   executable and readable by its intended UID. The check includes the embedded
   commit, SHA-256, version output and the candidate CLI's shim status. Keep
   release and bin directories at 0755 even under a private umask.
3. Four short-lived [maintenance helpers](../../scripts/rch-fleet-lease.rs)
   acquire restart admission from the expected daemon PIDs. They check active,
   queued and orphaned builds, client leases, process birth and owner tokens.
   They renew while held and release their own admission on abort. Immediately
   before each supervised restart, the corresponding helper renews and
   acknowledges handoff. If startup takes longer than a renewal interval, the
   helper waits for explicit completion and checks that the old process has
   exited. The coordinator verifies the new executable and open admission.
   If a session breaks, check admission before trying again. The helper has a
   five-minute limit.
4. The script switches the worker first and then the three controllers. Each
   symlink change is atomic on that host. The four changes are **not** a
   distributed transaction. Each systemd unit restarts separately after the
   previous replacement is ready and at least two seconds have elapsed.
   Starting controllers in the same second can produce identical remote build
   IDs and `RCH_SCOPED_LAUNCH_ALREADY_OWNED`. Keep clocks synchronized.
5. It waits for healthy workers, repeats the audit and dispatches one remote
   identity job per account. Expect four `RECEIPT` paths, the remote hostname
   `u25-agent-test`, expected UID, shared project directory, exit zero and
   `VERIFIED` with the chosen revision. Each receipt must name the expected
   worker and show `remote`, `completed` and remote exit 0.

An already active deploy checks the inputs and exits without switching or
running jobs. With `--from` and `--apply` it may import a missing bundle.
Use `audit` for a read-only health check. To repeat the four small remote jobs after recovery,
use the following only with permission to run that verification.

```bash
bash scripts/rch-fleet.sh verify "$REV" --apply
```

## If a step fails

| Finding | Action |
| --- | --- |
| Busy, missing ownership data or a different maintenance owner | Wait for natural drain. Inspect `rch daemon admission status --json` and `rch status --jobs` as the affected account. Never cancel work or remove a socket to pass this check. |
| Hash, ownership, executable or ABI mismatch | Stop before cutover. Compare the approved artifacts and access under the target UID. Do not overwrite a retained binary or reuse an unverified directory. |
| Candidate shim mismatch | The routine upgrade stops. Review the new templates and plan an account-scoped migration. Keep existing real tools, hook removals and native approval. Do not run a blanket installer. |
| Partial switch or unexpected PID | Inspect `readlink -e /opt/rch/current`, `systemctl show UNIT -p MainPID -p ExecStart` and the executable under `/proc/PID/exe` on every affected host. No automatic rollback runs. |
| An inactive unit or inaccessible admission socket | The rollout cannot safely obtain a lease. Use the matching [supervisor recovery procedure](daemon-restart.md#recover-through-the-matching-supervisor) with separate authority for that intervention. |
| Worker waiting to rejoin | Check `rch workers list --json` for backoff and [automatic recovery](worker-recovery.md). A successful SSH probe alone cannot clear it. Allow the confirmation probes and canary to finish, then verify. |
| Matthew unavailable | Check the dedicated Go tree under `/opt/rch/code1-matthew`, private mounts under `/var/lib/rch-worker/matthew` and the 0700 work root `/srv/remote-test/work/rch-matthew`. Keep pressure admission before the UID namespace and at workload launch. Never substitute root. |

## Roll back to a retained release

Use the full commit recorded by the last successful audit. Rollback targets
the whole fleet and requires the retained files on **every** host. Its plan
allows mixed current revisions and checks the destination binaries and shims.
It still requires responsive, idle daemons and working admission. It does not
restore old hooks, settings, credentials, or per-user binaries. A pre-migration
version may be incompatible with the installed shims.

```bash
read -r -p 'Previously verified full commit: ' PREVIOUS
bash scripts/rch-fleet.sh rollback "$PREVIOUS"
```

Compare every `PIN` to the saved release hashes. After authorization for the
rollback, run the command below. It performs the staggered restarts and remote
checks even when selectors already name that release, so it can recover from
a switch that stopped before all processes restarted.

```bash
bash scripts/rch-fleet.sh rollback "$PREVIOUS" --apply
```

## Prepare inputs

These are release preparation steps on **agent-test**. They require permission
to stage the files. Neither an audit nor a checkout stages them. Use the project's
DSR release procedure and verified outputs for the approved commit. Do not
dispatch GitHub Actions. Keep the product binaries together from one build,
using `wrapper-release` for `rch` and `daemon-release` for `rchd` and `rch-wkr`.
The full commit must be embedded. A matching semantic version alone is insufficient.

Prepare the short-lived operator helper once per change to its source. Its
directory is keyed by the source file's SHA-256. A different checkout cannot
silently reuse a helper built from older source. Use the verified Linux nightly
compiler from the build environment. It needs Unix peer credentials and no
third-party Rust packages. As root on agent-test, in the trusted tooling checkout,
set `RUSTC` to that compiler's absolute path. The example stages a new helper
directory and refuses to replace an existing one.

```bash
(
  set -euo pipefail
  test "$(hostname)" = u25-agent-test
  test "$(id -u)" = 0
  umask 022
  src=scripts/rch-fleet-lease.rs
  mkdir -p /opt/rch/maintenance
  dst=/opt/rch/maintenance/$(sha256sum "$src" | cut -d' ' -f1)
  test ! -e "$dst"
  work=$(mktemp -d /opt/rch/.maintenance.XXXXXXXX)
  "${RUSTC:?absolute path to the approved nightly rustc}" --edition 2024 -D warnings \
    -C opt-level=2 -C strip=symbols "$src" -o "$work/fleet-lease"
  test "$dst" = "/opt/rch/maintenance/$(sha256sum "$src" | cut -d' ' -f1)"
  (cd "$work" && sha256sum fleet-lease > SHA256SUMS)
  mv -nT "$work" "$dst"
  test ! -e "$work"
)
```

Ensure `/opt/rch/incoming` exists with root ownership and permissions 0755.
Supply the approved `SHA256SUMS` with exactly three plain `sha256sum` lines
using bare file names. The operator verifies provenance against the build
receipt before staging. For routine use, `deploy --from` above handles import.
Only use the following manual alternative for separate staging on agent-test
when the operator has already checked the release and manifest.

```bash
(
  set -euo pipefail
  test "$(hostname)" = u25-agent-test
  test "$(id -u)" = 0
  [[ $REV =~ ^[0-9a-f]{40}$ && $BUNDLE == /* ]]
  umask 022
  dir=/opt/rch/incoming
  mkdir -p "$dir"
  test ! -e "$dir/$REV"
  work=$(mktemp -d "$dir/.release.XXXXXXXX")
  install -m 0755 "$BUNDLE"/{rch,rchd,rch-wkr} "$work/"
  install -m 0644 "$BUNDLE/SHA256SUMS" "$work/"
  (cd "$work" && sha256sum --strict --check SHA256SUMS)
  mv -nT "$work" "$dir/$REV"
  test ! -e "$work"
)
```

## What the checks cover

The frontend audit checks the three launchers' system links, four accounts'
startup files, nine retired RCH registrations and a controlled PATH with 20
generic shims plus Cargo and Clippy. The December 2026 migration used generic-4
and Cargo 16. Claude1 deliberately leaves its native rustup toolchains
unwrapped. On agy1 a native RTK may be absent. Existing client sessions can
cache old environment or hook data. Check a fresh shell and native approval
when changing an entry point.

Tests run only on agent-test. Use the approved launcher and an intercepted
command, keep the project cwd and venv intent, and inspect the remote receipt.
An absolute executable path can bypass PATH shims. For the original CodePier
case follow the [RTK checks](../guides/configuration.md#literal-rtk-test-workloads-after-native-approval)
from code1 root. Confirm `action=controller`, `workload_base=pytest`,
`workload_permitted=true`, `force_remote=true` and `allow_local_fallback=false`
before any authorized test. Keep the existing allowlist and add only the
approved workload. The other accounts do not inherit root's pytest grant.
A missing runtime on agent-test is a remote failure. Normal non-test commands
can stay local. The identity probes do not run a project's tests.

To check the coordinator itself on agent-test, run
`bash scripts/tests/rch-fleet-coordinator.sh scripts/rch-fleet.sh`. It uses
an isolated namespace and simulated maintenance channels to exercise the order,
timing and failure paths. It never contacts production controllers.

## Agent instructions deployed on 2026-12-22

The [agent guide](RCH.md) was installed alongside the instruction file in
each profile below. Paths are relative to the account's home directory.
Both controllers were running product revision
`8cb130bed3e83d2cd2516c1fd165edddfc6c4408`.

| Controller | Account | Codex | Claude Code |
| --- | --- | --- | --- |
| u25-code1 | root | `.codex`, `.codex/profiles/ios-acc1` | `.claude`, `.claude-cc` |
| u25-code1 | matthew | `.codex` | `.claude`, `.claude-cc` |
| u25-claude1 | matthew | `.codex`, `.codex/profiles/hermes-codex` | `.claude`, `.claude-ds`, `.claude-hermes` |

Codex `AGENTS.md` explicitly requests reading the absolute guide path before
workloads. Claude Code `CLAUDE.md` imports `@RCH.md`. The Hermes Codex and
Claude runtime templates also retain their references. Install the guide
separately when provisioning a profile or updating the text.

All 12 accounts/profile combinations had exactly one reference and a readable
775-byte file matching SHA-256
`29ffe45e6903a31f863cb1528967bf92a973b8da9312b832ba32b5ba67c7f3a9`.
Existing RTK instructions were preserved. This records file placement only.
Verify agent behavior in fresh sessions and check worker receipts separately.
No hook, shim, service or binary changed during this instruction rollout.

### 2026-12-22 HKT follow-up, SSH and toolchain guidance

The revised [guide](RCH.md) replaces the original in all 12 profiles above.
Each account could read its 811-byte copy with exactly one entry point reference.
The revised SHA-256 is
`711ebd7b48f8026b791e14312d61406e30f871f67a0dd38a093ef9152f202d10`.

Use `ssh agent-test` for inspection or authorized maintenance.
Changes to shared environments require explicit user authorization.
Verify the effective toolchain through an RCH job. On code1 both RCH accounts
use worker IP `10.0.30.22`. Only root has an SSH alias for `agent-test`.
Matthew has no user SSH config and system hostname resolution returned no
address. This update changed no SSH settings or toolchains.
