# Changelog

All notable changes to mytop-sync. Versions follow [Semantic Versioning](https://semver.org/)
(in 0.x, only a new minor version may break the interface; CI's `semver` job enforces it).

## [Unreleased]

## [0.6.3]

### Fixed
- `server.start`'s rendezvous takes in settings another copy of the program saves while the server runs (rendezvous turned on or off, other discovery or STUN servers); before, it kept the settings it had at start.

- libonii-sync finds libonii-net and libonii-windowcast in its own folder (RUNPATH `$ORIGIN` on Linux, `@loader_path` on macOS), so a program that carries the three side by side (a portable tarball's lib folder, a macOS app's Frameworks) starts; before, only the system's library folder worked.

### Added
- Tests of `server.start`'s paths away from the LAN, through the C functions: a session through direct WireGuard, a stream a tunnel carries handed to the program's loopback port (the token, the peer, the side link both ways, datagrams only from the address that said the token), a session through a relay, and rendezvous finding the address by STUN on the WireGuard socket after settings saved later turn it on (mytop-project/tracker#1035).

Nothing existing changed: the interface and the Rust crates are as in 0.6.2.

## [0.6.2]

### Added
- **libonii-sync, slice B** (design in mytop-project/tracker#1041, comment of 2027-01-01): 72 more methods and one more C function, `onii_sync_call_events`, through which a call reports events while it runs.
  - Game copies on a session, with `progress` events: `session.game_describe`, `session.game_pull`, `session.game_push`, and `game.describe`. A cancel handle stops a copy; the partial files stay, so the next copy resumes.
  - Apps: the protocol on a session (`session.app_*`), the offers a device keeps (`apps.*`), an app's data archive, reading an APK, and ATL on Linux (`atl.*`).
  - Shares through libonii-net: `share.open` (a folder, or a WebDAV, SFTP, S3 or SMB share), store and forward (`mailbox.*`), save sets on a share (`share_saves.*`), and the person's share keys (`keyring.*`, `locked.is_locked`). The library calls libonii-net and carries no copy of it; its package now depends on `libonii-net0.2`.
  - Managed saves (`managed.*`, Unix), named by a host's answer to the new question `host.managed_save`.
  - Pairing by comparing codes: `pair.offer`, `pair.accept`, `pair.computers`, `pair.pick`, `pair.finish`, `pair.cancel`.
  - `server.start`: the library serves paired devices itself, as Droidtop Agent's `serve.rs` did (the LAN listener, discovery answers, direct WireGuard, rendezvous, the relay), until its cancel handle fires; streams a tunnel carries are handed to the program on a loopback port.
- `sync-relay` (`crates/relay`): the relay's protocol and the bridge that keeps a computer on its relay, moved here from Droidtop Agent so the library and the relay program share one copy.
- `onii-sync-types`: `gamecopy::Copied`, `apps::Kept`, `discovery::Offer`, `mailbox::Envelope`, `sharesaves::{StoredFile, StoredSet}`.
- `onii-sync-rs`: typed calls for all of the above (`call_events`, the session's copies and app exchanges, `Apps`, `share`, `compare`, `serve_forever`).

Nothing existing changed: slice A's methods, and the Rust crates, behave as in 0.6.1. `sync.methods` also lists each host question with the version it arrived in (`callbacks`).

## [0.6.1]

### Added
- **libonii-sync**, mytop-sync as one shared library with a C interface (`abi/`, package `onii-sync`; design in mytop-project/tracker#1041, dynamic linking step 2 of #1035). Eight C functions (`abi/onii-sync.h`, `abi/onii-sync.symbols`); everything else is a named method with JSON parameters and result, over handles the library hands out (`abi/onii-sync.methods`). This release answers the store, the library's change log, save specs, contexts and their copies, sessions (dialled by the library, or over a stream the program opened), save sync, serving a connection for a program's host, and code pairing. soname `libonii-sync.so.0.6`; packages `libonii-sync0.6` (.deb, .rpm), which need `libonii-windowcast0.41`.
- `onii-sync-types` (`crates/types`): the data those methods take and give, at the paths programs will use. It names today's types in `sync-core` and `sync-store`.
- `sync-core`: `client::hello_on` and `client::Hello`, the hello `connect` says, on a channel over a stream the caller opened.

Nothing existing changed: a program that uses `sync-core`, `sync-store`, `sync-pair` or `sync-apps` today moves to 0.6.1 with no edits.

## [0.6.0]

### Changed (breaking)
- windowcast's identity and pairing are called in the shared library libonii-windowcast through its Rust wrapper `onii-windowcast-rs` (mytop-project/tracker#1035, dynamic linking), instead of the `windowcast-identity` and `windowcast-pairing` crates compiled in. `PeerId`, which `sync-core`, `sync-store` and `sync-apps` take and return throughout, is now `onii_windowcast_rs::PeerId` (`droidtop_agent_core::keys::PeerId` names it as before), and `DeviceKey::from_identity` takes an `onii_windowcast_rs::Identity`. A program moves by taking these from `droidtop_agent_core::keys` or `onii-windowcast-rs` at windowcast 0bc11a4 or later.
- Building or running anything that uses these crates needs libonii-windowcast 0.41: the `libonii-windowcast0.41` package on Linux, `onii_windowcast.dll` on Windows, the APK's own `libonii_windowcast.so` on Android. `scripts/stage-windowcast-lib.sh` builds it for this checkout's tests and CI.
- windowcast is pinned at 0bc11a4 (rendezvous unchanged in behaviour); the IronRDP, sspi and winscard patches windowcast no longer carries are gone.

## [0.5.0]

### Added
- Exact one-file game-copy sources for standalone console ROMs; sibling games and save files are never part of the selection. Existing folder protocol, authenticated resume and integrity checks are reused in both directions. Hosts must opt in to a specific console destination.
- Callers can require the offered version or exact displayed manifest before any bytes are staged, refusing a stale offer instead of silently copying a newer game.

### Changed (breaking)
- The game-copy receiver keeps private staging and verification state. Construct an `Incoming` through its constructor instead of with a struct literal. Existing `start`, `receive` and `finish` calls keep their signatures. The paired server binds a partial copy to the authenticated peer, game and exact version manifest; unbound partials made by old versions or mismatched manifests are refused rather than reused. Move those partials aside or explicitly discard them before retrying. No wire-message shape changes.

### Fixed
- Game transfers no longer follow a symlink or open a non-regular file in the source or staged copy. Paths are resolved through open directory handles, and manifests reject duplicate/case-aliased paths, file/directory overlaps and size overflow.
- The selected destination must exist and have space for the remaining data; completed targets are never replaced. Transfers keep their partial files outside the installed game folder and hold an exclusive lock. Linux, Android and macOS publish with an atomic no-replace rename.
- All staged files, including files or prefixes from an interrupted transfer, must pass a full SHA-256 check and the source manifest must remain unchanged through completion. Verified transfers reuse valid partial bytes, report progress and preserve installed versions.

## [0.4.0]

### Added
- Android apps follow the person between paired devices (docs/APPS.md; mytop-project/tracker#1012, convergence step C2). `sync-core`'s new `apps` module: the offer (`AppOffer`, checked by `AppOffer::check`), its states (`OfferState`, `Outcome`), the push flow (`apps::offer`, `apps::state`, `apps::push`, `apps::withdraw`) and the pull flow (`apps::offers`, `apps::pull`, `apps::done`), with resumable file transfer checked against the SHA-256 each offer names. Hello feature `apps`.
- `Host` gains `app_offered`, `app_offer_state`, `app_withdrawn`, `app_staging`, `app_arrived`, `apps_for`, `app_source` and `app_done`, each with a default that takes no apps, so a host that does nothing new is unchanged.
- New crate `sync-apps`: offers on disk (`store`), an app's data as one archive (`data`), an APK's package, version, signers and ABIs read without Android (`apk`), and Android apps run by ATL on Linux (`atl`).

### Changed (breaking)
- `Request` gains `AppOffer`, `AppOfferState`, `AppOfferWithdraw`, `AppPutStart`, `AppFilePut`, `AppPutFinish`, `AppOffers`, `AppFileGet` and `AppOfferDone`; `Response` gains `AppOfferState`, `AppPutHave`, `AppOffers` and `AppFile`. A program that matches every variant must handle them. A device built on 0.3 answers an app message with a protocol error: check for the `apps` hello feature first.

## [0.3.0]

### Added
- `Request::Watch { stream }` lets a paired handheld watch the computer's whole desktop with no game started (hello feature `watch`). The computer answers `Response::Watch` with `watching` (and its windowcast address when it knows one), `not_allowed`, `games_only` or `failed`. `Host::watch` answers it; its default says the computer cannot stream its desktop.

### Changed (breaking)
- `Request` and `Response` each gain a `Watch` variant, so a program that matches every variant must handle them. An agent built on 0.2 answers a `watch` request with a protocol error: check for the `watch` hello feature before sending one.

### Fixed
- A device paired by a QR code's text, or by a code from another computer, keeps the address it was met at as where it
  was last seen. It was left with none, so the computer could not find the device it had just paired with unless a
  broadcast reached it, which it cannot from a container or a distrobox with its own network.

## [0.2.4]

### Fixed
- Stopping an invitation-code host interrupts an already accepted pairing handshake, including on Windows.
- Invitation hosting orders cancellation against local identity persistence: a cancelled exchange cannot pin locally; a persistence operation which already won returns its actual result.

### Changed
- Invitation and comparison pairing use one shared implementation of bounded, cancellation-aware stream I/O.

### Known limits
- Outgoing invitation pairing still has no cancellation handle. Its Stop control needs a separate design with the handheld caller.

## [0.2.3]

### Added
- Discovery publications can hold a generation lease, so delayed cleanup cannot withdraw a newer advertisement.
- A comparison cancellation handle interrupts a pending handshake or confirmation. Existing pairing APIs remain compatible.

### Fixed
- Overlapping pairing offers share the fallback UDP responder until its last owner leaves, so replacing an offer cannot make the new one undiscoverable.
- Windows confirmation cancellation observes bounded I/O slices when socket shutdown alone does not wake a blocked receive.
- Cancellation which wins before local identity persistence prevents a local pin; persistence which already won reports its actual successful pairing.

## [0.2.2]

### Changed
- The organisation is mytop-project and this library is mytop-sync: every dependency below names mytop-project, so a
  program that pins this tag and the same libraries finds one source for each of them (mytop-net v0.2.6 and windowcast
  `7359936` are unchanged commits, now under their new URLs).

### Fixed
- The 0.2.1 entry said Rust 1.85 still built sync-core; 1.91 is the floor, as the same entry says first. The msrv job
  now also checks sync-core with `net-remote`, the feature droidtop's native library builds it with.
- sync-store locks on Android again. std's `File::lock`, which 0.2.1 moved to, answers `Unsupported` on Android
  before Rust 1.98, and the store took that for a file system without locks and went on unlocked. Android now asks
  for the same `flock(LOCK_EX)` through libc; CI checks sync-store for aarch64-linux-android.

## [0.2.1]

### Changed
- Rust 1.91 is the oldest these crates build with (`rust-version` 1.85 -> 1.91): age's ML-KEM stack (crypto-bigint 0.7)
  needs 1.87, and 1.91 is the newest versioned rustc in Ubuntu's noble-updates and jammy-updates, which Pythia builds
  with (owner, 2026-11-12). The msrv job checks 1.91.
- sync-store locks with std's `File::lock` (Rust 1.89) in place of the fs4 crate.
- net-remote is mytop-net v0.2.6 (was v0.2.1), the one droidtop's native library uses. The lock takes the newest
  compatible version of every dependency.

### Fixed
- sync-core takes age from rage main (b5b68c4, age 0.12.1 on ml-kem 0.3 and hpke 0.14) instead of the crates.io 0.12.1
  release, which is still on ml-kem 0.2. Those ml-kem 0.2 releases pin kem =0.3.0-pre.0, while russh 0.65 (mytop-net's
  SFTP, in droidtop's native library) needs ml-kem 0.3 and kem 0.3.0, and Cargo keeps one kem 0.3: the two could not
  share a graph. This moves forward to ml-kem 0.3.4, as newest as there is; it becomes the crates.io release that
  carries it once rage publishes one. mytop-project/tracker#573.

## [0.2.0]

### Added
- `sync-core::locked`: what droidtop locks on the person's shares, in age's format (age-encryption.org/v1), so they
  can open it themselves with the age or rage tools (mytop-project/tracker#573; owner, 2026-11-05: "We should use
  well-known crypto and encapsulation mechanisms, so the user can retrieve that data themselves"). A `Keyring` of the
  person's share keys (X25519):
  - `generate`, and `merge` as a union, so devices that each made a key keep both;
  - `lock` to the newest key, and `open` with any key;
  - its text is an age identity file (`to_text`, `from_text`, which also reads age-keygen's files);
  - `export_with_passphrase` (age's scrypt mode) and `import`.

### Changed (breaking)
- `sharesaves::ShareSaveRequest`: `sealed: bool` and `key: &DeviceKey` are replaced by `lock: Option<&Keyring>`.
  A locked part of a share now holds age files that open with any key in the person's ring, instead of the agent's
  device-to-device sealing, which only the writing device could open. A program sets `lock` to its share keyring for
  a locked part, or None for a plain one. No program used the old fields yet.


## [0.1.7]

### Added
- `sync-core`: feature `net-remote`, off by default. `share::RemoteShare` makes any mytop-net share (WebDAV, SFTP, S3)
  a `Share`, so store and forward and save sets go straight through it (mytop-project/tracker#573; owner, 2026-11-05: "A
  share can be a backend for a sync"). mytop-net's `net-remote` is taken at tag `v0.2.1`. A program that doesn't turn
  the feature on never builds it, so the Rust 1.85 floor holds for everything else (net-remote itself needs 1.89).

## [0.1.6]

### Added
- `sync-core` tunnel: a side link (mytop-project/tracker#113). `TunnelStream::side()` hands the app, once, a `SideLink`:
  a second reliable byte stream through the same WireGuard session (inner TCP port 47614), beside the session
  channel, as two queues so one thread can read while another writes. A remote stream's signaling runs on it while
  its media rides `datagrams()`. An empty read is its end; dropping `outbound` closes it.

## [0.1.5]

### Changed
- Builds with Rust 1.85 again (`rust-version` 1.89 → 1.85). Pythia builds these crates with Ubuntu's rustc-1.85, as
  Launchpad does; 1.89 came from droidtop-agent b5e7094, only for `File::lock`. The store's lock is now fs4's
  `FileExt::lock` (the same operating system lock: flock on Unix, LockFileEx on Windows), and two
  `is_multiple_of` (1.87) are `%`. A new `msrv` CI job checks the workspace with 1.85, resolving dependencies to
  versions 1.85 can build, as a consumer's lock would.

## [0.1.4]

### Added
- `sync-core`: a game's saves kept on a share (`sharesaves::sync_with_share`, mytop-project/tracker#573). The same rule as
  a live sync (one side changed wins; both changed is `Outcome::Conflict`, settled by the person's choice; the side
  overwritten keeps a copy), with the share as the other side, so devices on one share keep each other's saves with
  no computer. On the share: `droidtop/saves/<digest of the game key>/` with `blobs/<digest>` (written once, never
  changed), `set.json` (written last, in one step) and `sets/` (a replaced set that had changed too). Locked
  (`ShareSaveRequest::sealed`): every blob and set sealed with the agent's sealing to this device's key, so the share
  holds ciphertext only; a set another device locked is refused and changes nothing. A share with no set never makes
  a device delete its saves: its own set is written there.
- `sync-core`: store and forward over any share (mytop-project/tracker#573, #800 item 3). `share::Share` names what sync
  needs from a share (list a folder's finished files, read, write in one step, remove one file, make folders), with
  `share::Folder` for a folder on this computer. A share client (mytop-net's `net-remote`) is one more implementation
  of it (owner, 2026-11-05: "mytop-sync controls synchronization. A share can be a backend for a sync"). New:
  `mailbox::post_via`, `collect_via`, `inbox_path`, `ShareLetter`, and `savesync::post_via`. `mailbox::post`,
  `collect` and `savesync::post_to_share` keep their signatures and go through `Folder`; a letter is now written to
  `.<name>.<tag>.part` before its rename.

## [0.1.3]

### Added
- `sync-core` tunnel: datagrams beside the stream (mytop-project/tracker#113). Each WireGuard session has an inner UDP
  socket next to its TCP link, and `TunnelStream::datagrams()` hands the app `Datagrams`, two queues of whole
  datagrams to and from the other end. So a remote stream's media rides the agent's own tunnel (owner, 2026-10-28:
  "Our standard carrier tunnel is also a remote streaming tunnel"). Unreliable and unordered, as UDP is; at most
  `Datagrams::MAX` bytes each.
- CI's `semver` job: `cargo-semver-checks` against the last release, so a breaking change fails unless its version and
  this CHANGELOG say so (mytop-project/tracker#867).

## [0.1.2]

### Added
- `sync-core`: cross-store identity, first slice (mytop-project/tracker#798, droidtop-agent docs/DESIGN.md section 16
  step 1). A third library change kind, `Change::Link {game, into, at}`: key `game` is the same game as key
  `into`, `None` undoes it, one per key with the newest winning, a self-link refused. `Library::link` makes one
  and `Library::canonical` follows links to the key a game is known by; a loop ends at its smallest key, so every
  device answers alike. Hello feature `identity` (`library::LINK_FEATURE`): the server keeps what the device's
  hello stated and leaves links out of `library_pull` for one that did not (`Change::readable_without_links`).
- `sync-store`: `Store::set_link`.

## [0.1.1]

### Changed
- `sync-core`: a device the computer no longer knows is told so. The accepting side sends one error with code
  `not_paired` through the finished channel before closing, reads and drops what the device sends until it
  hangs up, then sends close_notify, and `client::connect` stops at `ConnectError::NotPaired` instead of trying
  the other paths. From droidtop-agent 54a4a00 and 41f2d04 (mytop-project/tracker#531), which landed in
  droidtop-agent's copy of this crate after it moved here.

## [0.1.0]

### Added
- `sync-core`: identity, pairing, the session channel, the protocol, the library change log and the save-sync rules. Moved from droidtop-agent `0ec4110` `crates/core` unchanged but for its package name (mytop-project/tracker#867 step 1).
- `sync-store`: this computer's state on disk: identity shared with windowcast, paired devices, settings, the library. Moved from droidtop-agent `0ec4110` `crates/store` unchanged but for its package name (mytop-project/tracker#867 step 1).
- `sync-pair`: pairing a device: typing the code the other shows, or showing one. Moved from droidtop-agent `0ec4110` `crates/pair` unchanged but for its package name (mytop-project/tracker#867 step 1).
