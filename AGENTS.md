# AGENTS.md — Remote Compilation Helper

Rust 2024 Cargo workspace (`rch-common`, `rch`, `rchd`, `rch-wkr`, `rch-telemetry`, `rabs-*`).

## Verification

- `cargo fmt --check`
- `cargo check --workspace --all-targets`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`

## Safety Boundaries

- Never delete any file or folder without explicit written user permission.
- Never run destructive git/filesystem commands (`git reset --hard`, `git clean -fd`, `rm -rf`) without explicit confirmation.
- Never push, deploy, restart services, or contact live fleet hosts without explicit user authorization.
