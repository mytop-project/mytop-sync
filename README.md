# mytop-sync

Device identity, pairing, the session channel, discovery and transports, the protocol and the sync rules, and this computer's agent state on disk. One of the shared library families of mytop-project/tracker#867: the libraries belong to no program;
each program has its own scaffold and pins a tagged release of each library it uses (#867 D2).

| Crate | Where | Holds |
|---|---|---|
| `sync-core` | [`crates/core`](crates/core) | identity, pairing, the session channel, the protocol, the library change log and the save-sync rules |
| `sync-store` | [`crates/store`](crates/store) | this computer's state on disk: identity shared with windowcast, paired devices, settings, the library |
| `sync-pair` | [`crates/pair`](crates/pair) | pairing a device: typing the code the other shows, or showing one |
| `sync-apps` | [`crates/apps`](crates/apps) | Android apps following the person between devices: offers on disk, the data archive, reading an APK, ATL on Linux ([docs/APPS.md](docs/APPS.md)) |

Used by: droidtop-agent (and through it droidtop's `libdroidtop_agent.so`); Pythia once its native module moves on.

Licence: GPL-3.0-only (see `LICENSE`).

## Where the code came from

#867 step 1 moves existing code before changing it ("reuse and contract first, rewrites second"). These
crates are droidtop-agent's, moved as they were:
  - `sync-core` from droidtop-agent `0ec4110` `crates/core`
  - `sync-store` from droidtop-agent `0ec4110` `crates/store`
  - `sync-pair` from droidtop-agent `0ec4110` `crates/pair`

Only the package names changed. Code still imports each crate by its old name (`droidtop_agent_*`), so
nothing that uses it had to be edited; renaming the imports is a later, mechanical change.

## Build and test

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

CI (`.github/workflows/ci.yml`) runs those on Linux, Windows and macOS. It then builds and tests every
program that uses this library against the commit (#867 D2): droidtop-agent's `main`, or its `ci/` branch of
the same name when there is one, for a change the agent has to follow (both halves are built together).
Once such a change's library half is on `main`, `.github/users-build-ref` names the agent's branch until
that half lands as well, so `main` and its release build against it; the file is emptied then. Work lands on `main` from `ci/*` branches
once CI is green.

## Versions

**The interface stays compatible within a version** (mytop-project/tracker#867, owner 2026-11-04: "I should be able to
bump the version number and immediately get the benefit"). A program takes a fix by moving its pin, with no change
to its own code. CI's `semver` job runs `cargo-semver-checks` against the last release: a breaking change fails unless
the version says so (in 0.x, a new minor version) and the CHANGELOG says what broke and what a program changes.

A release is a tag `vX.Y.Z`. CI creates it on a green `main` whose root `Cargo.toml` names a version not
yet tagged, so to release, raise that version (and the CHANGELOG) in the change that needs it. Programs,
and the other libraries, depend on a tag:

```toml
droidtop-agent-core = { package = "sync-core", git = "https://github.com/mytop-project/mytop-sync", tag = "v0.1.0" }
```

## Stopping an invitation-code host

The existing `sync-pair::wait(store, showing, cancel)` API observes its
`sync-core::accept::Cancel` during the accepted handshake as well as while
waiting for a connection. It uses the same 100ms I/O slices as comparisons,
with the invitation's expiry and the existing exchange deadline.
Cancellation and the local identity write share `Cancel::commit`: cancellation
which wins prevents a local pin; a write which already won reports its actual
result. Callers of the lower-level `accept_pairing` must use that commit guard
around their own subsequent persistence.

Outgoing `pair(store, input)` retains its current API without a cancellation
handle. An outgoing Stop action remains a separate design with the handheld
caller; this host-side change does not claim to implement it.

## Cancelling a comparison

`sync-pair::ComparisonCancel` belongs to one comparison. Keep its `Arc` when
calling `Offering::accept_with_cancel` or `pick_with_cancel`, or obtain it from
`Comparison::cancellation()` before moving a comparison into `finish`. Calling
`cancel()` interrupts an accepted TCP handshake or confirmation without holding
a caller's state lock for the remote answer. A TCP connect already in progress
can take its existing ten-second deadline before observing cancellation.

Cancellation and local device persistence share a short commit lock. If cancel
wins, `finish` cannot pin the other identity locally; if persistence wins, the
operation returns the paired device truthfully. Cancellation does not roll back
a pairing already committed. The handle retains only a weak socket reference,
so retaining an old handle cannot keep a completed connection open. Existing
`accept`, `pick` and `finish` callers remain source compatible.

Comparison I/O retries 100ms socket timeouts internally while keeping partial-frame state and the existing two-minute answer deadline. This also makes cancellation bounded on Windows, where shutting down a duplicated socket may not wake an already blocked receive.

Discovery `offer_lease` returns generation-owned cleanup; dropping an old lease
cannot withdraw a newer publication, even if its fields are identical. The
legacy `offer` setter remains compatible and replaces prior leases. Pairing
`Offering` uses that lease and shares its fallback UDP responder across
overlapping offers; only the last owner stops the responder. This prevents
old accept-thread cleanup from hiding a replacement pairing window.
