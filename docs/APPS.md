# Apps follow you: sending an Android app between paired devices

Specification of the `apps` protocol (`sync-core`, module `apps`) and of what a device keeps for it
(`sync-apps`). Design of record: mytop-project/tracker#1012, section 5.7, convergence step C2, and its build plan
comment of 2026-12-22. Owner (2026-12-22): "The goal is, eventually, convergent computing"; "Paired devices are
paired devices."

An Android app, and its data if the person chooses, goes from one paired device to another (OniiDroid, Lavender,
Lilac, Pythia). **The receiving device asks its person before anything is sent**, and installs only the files that
were offered: each one is checked against the SHA-256 the offer named.

## Who may offer

Only a paired device: the session channel is mutual TLS between identities pinned at pairing. A receiving device
may refuse a device's apps entirely (its "Send apps to this device" switch), in which case an offer is answered
`declined` at once. A device keeps at most 20 waiting offers from one other device.

## The offer

```json
{
  "id": "0123456789abcdef0123456789abcdef",
  "package": "org.example.notes",
  "label": "Notes",
  "version_name": "2.0",
  "version_code": 20,
  "signers": ["<sha256 of each signing certificate>"],
  "abis": ["arm64-v8a"],
  "files": [
    { "path": "base.apk", "size": 2300000, "sha256": "<64 hex>" },
    { "path": "data.tar", "size": 4096, "sha256": "<64 hex>" }
  ],
  "with_data": true,
  "made_ms": 1797919629190
}
```

- `id`: 32 lower-case hex digits, made by the sender.
- `package`: an Android package name (two or more dot-separated parts, each a letter then letters, digits or `_`).
- `files`: `base.apk` always; `split_<name>.apk` allowed (not yet sent by any device); `data.tar` exactly when
  `with_data`. At most 64 files.
- `signers`: the SHA-256 of each signer's certificate, as Android reports it; empty when the sender could not read
  it. `abis`: the native ABIs the APK carries; empty for an app with no native code.
- An offer expires 30 minutes after `made_ms` if nobody answered it.

`AppOffer::check` is the one validity check; a device runs it before showing or storing an offer.

## States

`waiting` (the person has not answered), `accepted`, `declined`, `expired`, `installed`, `failed` (with `message`).
`installed`, `declined`, `expired` and `failed` are final.

## Messages (hello feature `apps`)

The channel is ask-and-answer: the device that connected asks. A host that answers app messages states `apps`
among its hello features.

### Push: the sender connected

| Ask | Answer |
|---|---|
| `{"t":"app_offer","offer":{…}}` | `{"t":"app_offer_state","state":{"state":"waiting"}}` (or `declined`) |
| `{"t":"app_offer_state","id":"…"}` (polled) | `app_offer_state` |
| `{"t":"app_put_start","id":"…"}`, only once `accepted` | `{"t":"app_put_have","have":[…]}`: per file, its size when it is already whole here, else the bytes held (resume) |
| `{"t":"app_file_put","id":"…","path":"base.apk"}`, then the file (below) | `{"t":"ok"}` or an error |
| `{"t":"app_put_finish","id":"…"}` | `app_offer_state` with `installed` or `failed` |
| `{"t":"app_offer_withdraw","id":"…"}` | `{"t":"ok"}`; the receiver forgets the offer and its files |

### Pull: the receiver connected

Used when the sender cannot reach the receiver itself (a computer sending to a handheld, which listens only while
OniiDroid asks). The sender keeps the offer for that device.

| Ask | Answer |
|---|---|
| `{"t":"app_offers"}` | `{"t":"app_offers","offers":[…]}`: the unfinished offers kept for the asker |
| `{"t":"app_file_get","id":"…","path":"base.apk","offset":0}`, only after the receiver's person accepted | the file (below) |
| `{"t":"app_offer_done","id":"…","outcome":{"outcome":"installed"}}` | `{"t":"ok"}`; the sender records it and drops the files |

`outcome` is `installed`, `declined` or `failed` (with `message`).

### A file on the wire

A header `{"t":"app_file","path":"…","size":N,"offset":O}`, then the file from `O` in raw messages of at most
1 MiB, an empty message, then `{"t":"digest","sha256":"…"}` over the **whole** file. The receiver keeps what it
already had before `O`, and accepts the file only if its size matches the offer and both the stated digest and its
own equal the offer's `sha256`; otherwise it deletes the file so the next try starts over.

## Data

`data.tar` is an uncompressed tar with two folders:

- `internal/`: Android's `/data/data/<package>` (databases, shared preferences, files), without `lib/`, `cache/`,
  `code_cache/` and the shared-storage folder;
- `external/`: Android's `Android/data/<package>` on shared storage.

Only plain files and folders. On the way in, every name must be a plain relative path under one of the two
folders, or the whole archive is refused with nothing written.

Per platform:

- **Lavender and Lilac (ATL):** `internal/` is `<base>/<package>_/` and `external/` is
  `<base>/<package>_/Android/data/<package>/`. Read and written as the user. When data comes, the app's current data
  folder is moved aside as `<base>/<package>_.before-<ms>` and kept. The app must not be running.
- **OniiDroid:** Android does not let one app read or write another app's data, and OniiDroid's handheld features
  never need root (its AGENTS.md, "Non-root first"), so OniiDroid sends only the app, and from an offer that carries
  data it installs only the app and says so.

## Checks before installing (receiving side)

- The APK's own manifest names the offered package and version code.
- **Same signer** as a copy already installed, when both are known; a different signer is refused in a plain
  sentence. An older version than the one installed is refused.
- The APK carries native code this device can run (ATL loads only its own architecture's libraries); an app
  with no native code runs anywhere.
- **Read, not verified:** signer digests are read from the APK Signing Block (v3, else v2) or the v1 signature
  file; no signature is checked cryptographically here. Full verification belongs to the Android apps installer
  service (tracker #1011). Across the wire, integrity is the SHA-256 of each file over the paired TLS channel.
- On Android, Android's own installer asks the person again and enforces signatures for updates.

## On disk (`sync-apps::store`)

```text
<root>/in/<id>/offer.json    an offer another device made: {offer, peer, peer_name, state, at_ms}
<root>/in/files/<id>[.part]  its files once accepted (.part while arriving)
<root>/out/<id>/offer.json   an offer this device made
<root>/out/<id>/files/       its files under their offer names
```

Records are replaced atomically. Finished and expired records are removed a day after they ended.

## ATL (`sync-apps::atl`)

Reads `<base>/_installed_apks_/<package>.apk` (the ATL fork's `doc/PackageState.md`) and the menu entry
`<package>.desktop` for the app's name; installs with `android-translation-layer --install <package>.apk`, which
makes the menu entry. It stands in for the installer service of tracker #1011 and moves into it once that exists.
