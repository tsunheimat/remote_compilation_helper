# RCH — Remote Compilation Helper

All builds, checks and tests MUST run on `u25-agent-test`.
Local compilation consumes controller resources and risks toolchain mismatches.

## Usage

Run commands normally. For custom jobs, toolchain queries or RCH-E301:

```bash
rch exec --job --require-remote -- <command>
```

Use `ssh agent-test` to inspect or manage toolchain versions and dependencies.
Changes to shared environments require explicit user authorization.
Verify effective toolchain versions through RCH jobs.

## Rules

- Never bypass RCH, install local toolchains or force caches into /tmp.
- Diagnose failures or report blockers. Never fall back locally.
- Local builds and tests require explicit user authorization for the current task.
- Verify execution on u25-agent-test before claiming success.
