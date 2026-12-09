# Local FrankenSQLite facade patch

This is the source of the published `fsqlite 0.6.0` facade, carried to repair
its native feature declaration and qualify its native WAL fixture without
an external scripting interpreter. The other FrankenSQLite packages
remain registry dependencies. The workspace excludes this directory from
membership and selects it through `[patch.crates-io]`; `rabs-cas` keeps its
existing optional `fsqlite` dependency and has no direct runtime edge.

## Provenance

- Upstream: <https://github.com/Dicklesworthstone/frankensqlite>
- Published package: <https://crates.io/api/v1/crates/fsqlite/0.6.0/download>
- Archive SHA-256: `d7dcd8c64742edfdab1dce714b90f45d4496d643f172ef606fcc4f493461f837`
- Upstream revision: `61085eb83ba37a196638b89e5598b793271b8889`
- Upstream directory: `crates/fsqlite`

`src/`, `LICENSE`, `README.md` and `Cargo.toml.orig` were copied from that
verified package. `LICENSE` and `Cargo.toml.orig` are unchanged. The facade's
27 source files are unchanged except for the test helper described below.
The registry-generated lockfile, cache metadata, integration-test fixtures
and benchmark files are omitted. The portable manifest retains the published
package metadata, library target, dependencies, development dependencies,
features and unsafe-code prohibition; target entries for omitted fixtures
and the upstream workspace's stylistic lint settings are not carried.

## Runtime feature correction

The published facade's `native` feature activates Asupersync without default
features. Its native WAL dependency uses APIs behind `full-runtime` in the
workspace's security-fixed Asupersync revision. A build that also selects
`rabs-asupersync` acquires the feature indirectly through TLS, but an isolated
`rabs-cas --all-features` build must be sufficient on its own.

The only runtime manifest change is this entry in the existing native list:

```toml
"asupersync?/full-runtime"
```

This forwards the needed feature through the facade's existing optional
dependency. No new dependency, public API, storage format, or runtime default
feature is introduced. The workspace continues to provide the single exact
Asupersync Git revision through its existing patch table.

## Native test fixture

`src/async_api.rs::tests::owner_stale_generation_fixture` now uses its existing
`rusqlite` development dependency and `std::fs` for the two-generation WAL
fixture. It retains the original steps: write the first generation, save its
WAL index, truncate and write a second generation, verify the index generation
changed, optionally checkpoint fully, then copy the current database/WAL and
the old index while the seed connection is still open.

The recovery test also retains a separate stock SQLite process with a
read-only WAL attachment before restoring the stale index. Native WAL opens
may repair writable shared memory when they are the first attacher. A
same-process SQLite connection cannot establish the foreign POSIX attachment
lock needed to exclude that path. The child confirms it can read the current
generation, then remains attached without a read transaction until released.
It reuses the existing `OpenLockPeer` handshake and cleanup helper; the two
GH524 cancellation tests continue to use their original child entry point,
environment variable and readiness marker.

Both full-frame and header-only cases retain all original recovery
assertions: a strict open returns `BusyRecovery` within five seconds without
mutating the index; the dedicated owner sees the committed rows and rejects
writes; database and WAL bytes and modification times stay unchanged while
the stale derived index changes. Missing paths and in-memory databases are
still rejected. No source-scanner exception is needed.

With the workspace's pinned Asupersync revision, the isolated facade library
test passed both cases, and the `async_open_` selection passed all six tests,
including both GH524 callers of the shared process helper. These checks used
`cargo +nightly-2026-08-31 test --locked --lib --features async-api` with the
respective test-name filters.

## Qualification and retirement

Required checks include isolated `rabs-cas --all-features`, the facade's
`cass_gh477_owner_recovers_stale_wal_index_without_primary_writes` library
test, RABS H009/rollback/reopen tests, A002 dependency direction/budget, and
the unchanged source-policy and manifest-sync checks. A workspace-wide
feature-unified build alone does not qualify this patch.

Retire the path override after a published upstream facade carries equivalent
native feature forwarding and passes those isolated checks against the
security-fixed runtime. Preserve the exact runtime pin/ADR qualification and
regenerate the workspace lockfile; do not restore the vulnerable older
Asupersync graph merely to remove this package.
