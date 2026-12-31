//! Syncing one game's saves (docs/DESIGN.md sections 6 and 9).
//!
//! Against the files as they were at the last sync (the baseline the
//! handheld keeps per computer and game), a side that alone changed wins and
//! its set is copied over, deletions included. When both changed, or a first
//! sync finds different files on each side, nobody wins (owner, 2026-10-30:
//! "for saves, nobody 'wins', because we don't want the user to lose saves.
//! We ask the user"): the sync changes nothing and says what each side has,
//! with the device and the date ([`Outcome::Conflict`]). The person picks a
//! side ([`SaveSyncRequest::choice`]) and the next sync copies that side over,
//! and the side it overwrites keeps its set as its own copy first
//! ([`keep_copy`]), and the copy it had kept before goes to a short dated
//! archive. Nothing is ever deleted without a copy being kept.
//!
//! The baseline moves file by file, so a sync cut short is finished by the
//! next one instead of being read as a change on both sides.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::channel::Channel;
use crate::keys::{DeviceKey, PeerId};
use crate::mailbox::{self, Envelope};
use crate::manifest::{self, FileEntry, Manifest};
use crate::proto::{GameRef, Request, Response, CHUNK};
use crate::saves::{self, Roots, SaveSpec};
use crate::share::{Folder, Share};
use crate::{error::protocol, Error, Result};

/// The device running the sync (the handheld) or the computer.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Here,
    There,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    Nothing,
    /// Both sides changed (or differ at a first sync): the person decides.
    Conflict,
    /// [`keep`]: the side being overwritten had changed too, so it keeps
    /// its set as a copy first.
    Copy {
        from: Side,
        changed: Vec<FileEntry>,
        removed: Vec<String>,
        keep: bool,
    },
}

pub(crate) fn copy_from(side: Side, here: &Manifest, there: &Manifest, keep: bool) -> Plan {
    let (src, dst) = match side {
        Side::Here => (here, there),
        Side::There => (there, here),
    };
    let changed = src.iter().filter(|(k, e)| dst.get(*k).is_none_or(|d| d.sha256 != e.sha256)).map(|(_, e)| e.clone()).collect();
    let removed = dst.iter().filter(|(k, _)| !src.contains_key(*k)).map(|(_, e)| e.name.clone()).collect();
    Plan::Copy { from: side, changed, removed, keep }
}

/// The time of a set's newest file.
pub fn newest_ms(m: &Manifest) -> i64 {
    m.values().map(|e| e.mtime_ms).max().unwrap_or(0)
}

/// What to do, from both sides' files and the baseline.
pub fn decide(here: &Manifest, there: &Manifest, baseline: Option<&Manifest>) -> Plan {
    if manifest::same(here, there) {
        return Plan::Nothing;
    }
    match baseline {
        None if here.is_empty() => copy_from(Side::There, here, there, false),
        None if there.is_empty() => copy_from(Side::Here, here, there, false),
        None => Plan::Conflict,
        Some(base) => match (!manifest::same(here, base), !manifest::same(there, base)) {
            (true, false) => copy_from(Side::Here, here, there, false),
            (false, true) => copy_from(Side::There, here, there, false),
            _ => Plan::Conflict,
        },
    }
}

/// What a sync did.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    /// The computer knows no save location for this game.
    NoSpec,
    UpToDate {
        files: usize,
    },
    Copied {
        from: Side,
        files: usize,
        removed: usize,
        bytes: u64,
        /// Both sides had changed: the other side's set was kept as that
        /// device's copy before it was overwritten.
        #[serde(default)]
        kept: bool,
    },
    /// Both sides changed, so nothing moved and nobody won: the person
    /// picks a side, and the sync runs again with [`SaveSyncRequest::choice`].
    Conflict {
        here: SaveSet,
        there: SaveSet,
    },
}

/// What one side holds of a game's saves, for the person to choose between.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SaveSet {
    /// The device it is on.
    pub device: String,
    pub files: usize,
    /// When its newest file was written, in milliseconds since 1970.
    pub newest_ms: i64,
}

pub(crate) fn save_set(device: &str, m: &Manifest) -> SaveSet {
    SaveSet { device: device.to_string(), files: m.len(), newest_ms: newest_ms(m) }
}

/// One sync, from the handheld's side.
pub struct SaveSyncRequest<'a> {
    pub game: GameRef,
    pub roots: &'a Roots,
    /// The baseline file for this computer and game.
    pub baseline_path: &'a Path,
    /// This game's archive here: the copies kept per device, and older ones.
    pub archive_dir: &'a Path,
    /// This device's name, for the copy it keeps of its own saves.
    pub name: &'a str,
    /// The computer's name, to say whose saves are whose.
    pub computer: &'a str,
    /// The person picked a side: when both changed, the answer to
    /// [`Outcome::Conflict`]; otherwise a way to bring back the other
    /// device's saves.
    pub choice: Option<Side>,
}

/// Where the computer's save locations for a game are kept beside its
/// baseline, so its saves can be left in the share when it is away.
pub fn spec_path(baseline: &Path) -> PathBuf {
    baseline.with_extension("spec.json")
}

/// The save set last left in the share for the computer, kept until a live
/// sync settles both sides again.
pub fn posted_path(baseline: &Path) -> PathBuf {
    baseline.with_extension("posted.json")
}

fn load_baseline(path: &Path) -> Option<Manifest> {
    let bytes = fs::read(path).ok()?;
    let entries: Vec<FileEntry> = serde_json::from_slice(&bytes).ok()?;
    Some(manifest::from_entries(entries))
}

fn save_baseline(path: &Path, m: &Manifest) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let entries: Vec<&FileEntry> = m.values().collect();
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec(&entries)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn ask<S: Read + Write>(ch: &mut Channel<S>, request: &Request) -> Result<Response> {
    ch.send_json(request)?;
    match ch.recv_json()? {
        Response::Error { message, .. } => Err(Error::Remote(message)),
        other => Ok(other),
    }
}

pub fn sync<S: Read + Write>(ch: &mut Channel<S>, req: &SaveSyncRequest) -> Result<Outcome> {
    sync_inner(ch, req, None)
}

/// Sync only literal canonical file names when the peer still offers the exact
/// locally approved save specification; no recursive templates are accepted.
pub fn sync_expected<S: Read + Write>(ch: &mut Channel<S>, req: &SaveSyncRequest, expected: &SaveSpec) -> Result<Outcome> {
    sync_inner(ch, req, Some((expected, u64::MAX)))
}
/// Accept just one locally approved literal file, subject to a byte limit.
/// This deliberately does not use the recursive folder-template semantics.
pub fn sync_expected_file<S: Read + Write>(ch: &mut Channel<S>, req: &SaveSyncRequest, name: &str, max_bytes: u64) -> Result<Outcome> {
    let expected = SaveSpec { patterns: vec![name.to_string()] };
    sync_inner(ch, req, Some((&expected, max_bytes)))
}
fn sync_inner<S: Read + Write>(ch: &mut Channel<S>, req: &SaveSyncRequest, expected: Option<(&SaveSpec, u64)>) -> Result<Outcome> {
    let spec = match ask(ch, &Request::SaveSpec { game: req.game.clone() })? {
        Response::SaveSpec { spec } => spec,
        other => return Err(protocol(format!("expected a save spec, got {other:?}"))),
    };
    let Some(spec) = spec else { return Ok(Outcome::NoSpec) };
    if let Some((approved, _)) = expected {
        if approved != &spec {
            return Err(protocol("the peer changed the approved save specification"));
        }
        if approved.patterns.is_empty() || approved.patterns.iter().any(|n| saves::parse_name(n).is_none() || n.contains(['*', '?'])) {
            return Err(protocol("checked sync requires literal save file names"));
        }
    }
    let allowed = |name: &str| match expected {
        Some((approved, _)) => approved.patterns.iter().any(|n| manifest::key(n) == manifest::key(name)),
        None => spec.matches(name),
    };
    // Kept for a save set left in the share while the computer is away; a
    // failure to keep it only means that path waits for the next live sync.
    if expected.is_none() {
        if let Ok(bytes) = serde_json::to_vec(&spec) {
            if let Some(parent) = req.baseline_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(spec_path(req.baseline_path), bytes);
        }
    }
    let baseline = load_baseline(req.baseline_path);
    let listed = match expected {
        Some((approved, max)) => {
            let mut files = Vec::new();
            for name in &approved.patterns {
                let (token, _) = saves::parse_name(name).ok_or_else(|| protocol("invalid approved save name"))?;
                saves::directory(req.roots.get(token).ok_or_else(|| protocol("approved save root is not configured"))?, false)?;
                let path = saves::local_path(name, req.roots).ok_or_else(|| protocol("unsafe approved save location"))?;
                match saves::open_file(&path) {
                    Ok(file) => {
                        if file.metadata()?.len() > max {
                            return Err(protocol("approved save is too large"));
                        }
                        files.push((name.clone(), path));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
            files
        }
        None => saves::collect_checked(&spec, req.roots)?,
    };
    let here = manifest::checked(listed)?;
    let there = match ask(ch, &Request::SaveManifest { game: req.game.clone() })? {
        Response::Manifest { files, .. } => {
            if let Some((_, max)) = expected {
                let mut unique = std::collections::BTreeSet::new();
                if files.iter().any(|f| !allowed(&f.name) || f.size > max || !unique.insert(manifest::key(&f.name))) {
                    return Err(protocol("peer manifest exceeds the approved save file specification"));
                }
            }
            checked_entries(&spec, &files)?
        }
        other => return Err(protocol(format!("expected a manifest, got {other:?}"))),
    };
    let plan = match (decide(&here, &there, baseline.as_ref()), req.choice) {
        // The person's own pick settles a conflict, or brings back the other
        // side's set; the side it overwrites keeps a copy.
        (Plan::Conflict, Some(side)) => copy_from(side, &here, &there, true),
        (Plan::Copy { from, .. }, Some(side)) if from != side => copy_from(side, &here, &there, true),
        (plan, _) => plan,
    };
    let mut base = baseline.unwrap_or_default();
    let result = match plan {
        Plan::Conflict => Ok(Outcome::Conflict { here: save_set(req.name, &here), there: save_set(req.computer, &there) }),
        Plan::Nothing => {
            base = here.clone();
            Ok(Outcome::UpToDate { files: here.len() })
        }
        Plan::Copy { from: Side::There, changed, removed, keep } => pull(ch, req, &spec, &here, keep, &changed, &removed, &mut base)
            .map(|bytes| Outcome::Copied { from: Side::There, files: changed.len(), removed: removed.len(), bytes, kept: keep }),
        Plan::Copy { from: Side::Here, changed, removed, keep } => push(ch, req, keep, &changed, &removed, &mut base)
            .map(|bytes| Outcome::Copied { from: Side::Here, files: changed.len(), removed: removed.len(), bytes, kept: keep }),
    };
    if result.is_ok() {
        // A finished copy leaves both sides equal to the side copied from.
        base = match &result {
            Ok(Outcome::Copied { from: Side::There, .. }) => there,
            Ok(Outcome::Copied { from: Side::Here, .. }) => here,
            _ => base,
        };
    }
    save_baseline(req.baseline_path, &base)?;
    if matches!(result, Ok(ref o) if !matches!(o, Outcome::Conflict { .. })) {
        // Both sides are settled live, so a set left in the share earlier
        // is no longer what the computer is assumed to have.
        let _ = fs::remove_file(posted_path(req.baseline_path));
    }
    result
}

/// What leaving a game's saves in the share did.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Posted {
    /// No live sync with the computer has said where the game's saves are,
    /// or settled a baseline, yet.
    NotYet,
    /// The saves match what the computer has or was last sent.
    UpToDate {
        files: usize,
    },
    Posted {
        files: usize,
        bytes: u64,
    },
}

/// Leaves [`game`]'s saves in [`share`] for the computer [`to`] when they
/// changed since the computer last had them (docs/DESIGN.md section 10,
/// transport 3). The set states the files it was made against: the last
/// live baseline, or the set posted before it when that one has not been
/// settled live yet. When the computer's saves changed too, the computer
/// changes nothing and keeps this set as a copy of this device's, and the
/// next live sync asks the person.
pub fn post_to_share(share: &Path, key: &DeviceKey, to: &PeerId, game: &GameRef, roots: &Roots, baseline_path: &Path) -> Result<Posted> {
    post_via(&Folder::new(share), key, to, game, roots, baseline_path)
}

/// [`post_to_share`] for any [`Share`]: a share client's share as well as a folder (mytop-project/tracker#573, #800).
pub fn post_via(share: &dyn Share, key: &DeviceKey, to: &PeerId, game: &GameRef, roots: &Roots, baseline_path: &Path) -> Result<Posted> {
    let spec: Option<SaveSpec> = fs::read(spec_path(baseline_path)).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let posted = posted_path(baseline_path);
    let (Some(spec), Some(base)) = (spec, load_baseline(&posted).or_else(|| load_baseline(baseline_path))) else {
        return Ok(Posted::NotYet);
    };
    let mut files = Vec::new();
    let mut contents = Vec::new();
    for (name, path) in saves::collect_checked(&spec, roots)? {
        let mut file = saves::open_file(&path)?;
        let mtime_ms = manifest::time_ms(file.metadata()?.modified()?);
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        files.push(FileEntry { name, size: bytes.len() as u64, mtime_ms, sha256: crate::hex::encode(&Sha256::digest(&bytes)) });
        contents.push(bytes);
    }
    let here = manifest::from_entries(files.clone());
    if manifest::same(&here, &base) {
        return Ok(Posted::UpToDate { files: here.len() });
    }
    let bytes = contents.iter().map(|c| c.len() as u64).sum();
    let envelope = Envelope::Saves { game: game.clone(), base: base.into_values().collect(), files };
    mailbox::post_via(share, key, to, &mailbox::pack(&envelope, &contents)?)?;
    save_baseline(&posted, &here)?;
    Ok(Posted::Posted { files: here.len(), bytes })
}

#[allow(clippy::too_many_arguments)]
fn pull<S: Read + Write>(
    ch: &mut Channel<S>,
    req: &SaveSyncRequest,
    spec: &SaveSpec,
    here: &Manifest,
    keep: bool,
    changed: &[FileEntry],
    removed: &[String],
    base: &mut Manifest,
) -> Result<u64> {
    if keep {
        let originals = here
            .values()
            .map(|e| Ok((e.name.clone(), saves::local_path(&e.name, req.roots).ok_or_else(|| protocol("unsafe kept-copy source"))?)))
            .collect::<Result<Vec<_>>>()?;
        keep_copy(originals.into_iter(), req.archive_dir, req.name)?;
    }
    let mut bytes = 0;
    for entry in changed {
        ch.send_json(&Request::FileGet { game: req.game.clone(), name: entry.name.clone() })?;
        let file = match ch.recv_json()? {
            Response::File { file } => file,
            Response::Error { message, .. } => return Err(Error::Remote(message)),
            other => return Err(protocol(format!("expected a file, got {other:?}"))),
        };
        if manifest::key(&file.name) != manifest::key(&entry.name)
            || !spec.matches(&file.name)
            || file.size != entry.size
            || file.sha256 != entry.sha256
        {
            return Err(protocol(format!("the computer sent {} for {}", file.name, entry.name)));
        }
        let target = saves::local_path(&file.name, req.roots).ok_or_else(|| protocol(format!("no place for {}", file.name)))?;
        receive_file(ch, &file, &target)?;
        bytes += file.size;
        base.insert(manifest::key(&file.name), file);
    }
    for name in removed {
        if !spec.matches(name) {
            continue;
        }
        if let Some((token, _)) = saves::parse_name(name) {
            if !req.roots.contains_key(token) {
                continue;
            }
            let path = saves::local_path(name, req.roots).ok_or_else(|| protocol("unsafe save deletion destination"))?;
            match saves::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        base.remove(&manifest::key(name));
    }
    Ok(bytes)
}

fn push<S: Read + Write>(
    ch: &mut Channel<S>,
    req: &SaveSyncRequest,
    keep: bool,
    changed: &[FileEntry],
    removed: &[String],
    base: &mut Manifest,
) -> Result<u64> {
    // The computer keeps its own changed set as its copy before it is overwritten.
    match ask(ch, &Request::SaveApply { game: req.game.clone(), remove: removed.to_vec(), archive: keep })? {
        Response::Ok => {}
        other => return Err(protocol(format!("expected ok, got {other:?}"))),
    }
    for name in removed {
        base.remove(&manifest::key(name));
    }
    let mut bytes = 0;
    for entry in changed {
        let path = saves::local_path(&entry.name, req.roots).ok_or_else(|| protocol(format!("no place for {}", entry.name)))?;
        let mut source = saves::open_file(&path)?;
        let file = entry_from(&entry.name, &mut source)?;
        ch.send_json(&Request::FilePut { game: req.game.clone(), file: file.clone() })?;
        send_reader(ch, &mut source, file.size)?;
        match ch.recv_json()? {
            Response::Ok => {}
            Response::Error { message, .. } => return Err(Error::Remote(message)),
            other => return Err(protocol(format!("expected ok, got {other:?}"))),
        }
        bytes += file.size;
        base.insert(manifest::key(&file.name), file);
    }
    Ok(bytes)
}

/// A file's entry read now, for a header that must state its digest.
pub fn entry_for(name: &str, path: &Path) -> Result<FileEntry> {
    let mut file = saves::open_file(path)?;
    entry_from(name, &mut file)
}

pub(crate) fn entry_from(name: &str, file: &mut File) -> Result<FileEntry> {
    let meta = file.metadata()?;
    let mtime_ms = manifest::time_ms(meta.modified()?);
    let sha256 = manifest::hash_reader(file)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(FileEntry { name: name.to_string(), size: meta.len(), mtime_ms, sha256 })
}

/// Sends [`size`] bytes of [`path`] as raw messages after their header.
pub fn send_contents<S: Read + Write>(ch: &mut Channel<S>, path: &Path, size: u64) -> Result<()> {
    let mut file = saves::open_file(path)?;
    send_reader(ch, &mut file, size)
}
pub(crate) fn send_reader<S: Read + Write>(ch: &mut Channel<S>, file: &mut File, size: u64) -> Result<()> {
    let mut left = size;
    let mut buf = vec![0u8; CHUNK];
    while left > 0 {
        let want = (left as usize).min(CHUNK);
        file.read_exact(&mut buf[..want])?;
        ch.send(&buf[..want])?;
        left -= want as u64;
    }
    Ok(())
}

/// Receives [`file`]'s contents and puts them at [`target`]: written beside
/// it, checked against the digest, then renamed over it with its time.
pub fn receive_file<S: Read + Write>(ch: &mut Channel<S>, file: &FileEntry, target: &Path) -> Result<()> {
    let mut received = 0u64;
    let result = saves::write_file(target, |out| -> Result<()> {
        let mut hasher = Sha256::new();
        while received < file.size {
            let chunk = ch.recv()?;
            if chunk.is_empty() || chunk.len() as u64 > file.size - received {
                return Err(protocol("a file's contents did not match its size"));
            }
            received += chunk.len() as u64;
            hasher.update(&chunk);
            out.write_all(&chunk)?;
        }
        if crate::hex::encode(&hasher.finalize()) != file.sha256 {
            return Err(protocol(format!("{} arrived damaged", file.name)));
        }
        out.set_modified(manifest::system_time(file.mtime_ms))?;
        Ok(())
    });
    // A target refusal must consume the file body before the next request.
    // Do not wait for additional payload on malformed framing.
    if matches!(result, Err(Error::Io(_))) {
        while received < file.size {
            let chunk = ch.recv()?;
            if chunk.is_empty() || chunk.len() as u64 > file.size - received {
                return Err(protocol("a file's contents did not match its size"));
            }
            received += chunk.len() as u64;
        }
    }
    result
}

/// Validate the complete remote or archived set before using it as a
/// baseline or mutating local saves. A duplicate or overlapping canonical
/// path must never collapse into a different manifest.
pub fn checked_entries(spec: &SaveSpec, files: &[FileEntry]) -> Result<Manifest> {
    let mut out = Manifest::new();
    let mut folders = std::collections::BTreeMap::new();
    for file in files {
        let name = manifest::key(&file.name);
        if !spec.matches(&file.name)
            || file.sha256.len() != 64
            || !file.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || out.insert(name, file.clone()).is_some()
        {
            return Err(protocol("save manifest contains an invalid or duplicate file"));
        }
        for (i, _) in file.name.match_indices('/') {
            let prefix = &file.name[..i];
            if folders.insert(manifest::key(prefix), prefix).is_some_and(|other| other != prefix) {
                return Err(protocol("save manifest contains ambiguous directory case aliases"));
            }
        }
    }
    for key in out.keys() {
        for (i, _) in key.match_indices('/') {
            if out.contains_key(&key[..i]) {
                return Err(protocol("save manifest overlaps a file and folder"));
            }
        }
    }
    Ok(out)
}

fn checked_payload(spec: &SaveSpec, files: &[(FileEntry, &[u8])]) -> Result<Manifest> {
    let manifest = checked_entries(spec, &files.iter().map(|(f, _)| f.clone()).collect::<Vec<_>>())?;
    for (entry, bytes) in files {
        if entry.size != bytes.len() as u64 || crate::hex::encode(&Sha256::digest(bytes)) != entry.sha256 {
            return Err(protocol(format!("{} arrived damaged", entry.name)));
        }
    }
    Ok(manifest)
}

/// Applies an already authorized complete mailbox set without following links
/// or opening a predictable existing temporary file. Every path and payload
/// is checked before the first write. The caller retains the prior snapshot
/// and resolves conflicts using the authenticated baseline.
pub fn apply_received_files(spec: &SaveSpec, roots: &Roots, files: &[(FileEntry, &[u8])], remove: &[String]) -> Result<()> {
    let incoming = checked_payload(spec, files)?;
    let mut targets = Vec::with_capacity(files.len());
    let mut deletions = Vec::with_capacity(remove.len());
    for (entry, bytes) in files {
        let (token, _) = saves::parse_name(&entry.name).ok_or_else(|| protocol("invalid save name"))?;
        saves::directory(roots.get(token).ok_or_else(|| protocol("save root is not configured"))?, false)?;
        let target = saves::local_path(&entry.name, roots).ok_or_else(|| protocol("unsafe save destination"))?;
        targets.push((target, entry, *bytes));
    }
    let mut unique = std::collections::BTreeSet::new();
    for name in remove {
        let key = manifest::key(name);
        if !spec.matches(name) || incoming.contains_key(&key) || !unique.insert(key) {
            return Err(protocol("invalid save deletion"));
        }
        let (token, _) = saves::parse_name(name).ok_or_else(|| protocol("invalid save deletion"))?;
        saves::directory(roots.get(token).ok_or_else(|| protocol("save root is not configured"))?, false)?;
        let target = saves::local_path(name, roots).ok_or_else(|| protocol("unsafe save deletion destination"))?;
        deletions.push(target);
    }
    for (target, entry, bytes) in targets {
        saves::write_file(&target, |out| -> Result<()> {
            out.write_all(bytes)?;
            out.set_modified(manifest::system_time(entry.mtime_ms))?;
            Ok(())
        })?;
    }
    for path in deletions {
        match saves::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// UTC as `20261008T224500Z`, for archive folder names.
pub fn utc_stamp(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn is_stamp(name: &str) -> bool {
    name.len() == 16 && name.ends_with('Z') && name.as_bytes()[8] == b'T'
}

/// How many older copies a game's dated archive keeps.
pub const ARCHIVED: usize = 5;

/// The folder of [`device`]'s kept copy in a game's archive.
pub fn copy_dir(archive_dir: &Path, device: &str) -> PathBuf {
    let name: String = device.chars().map(|c| if c.is_alphanumeric() || " -_.()".contains(c) { c } else { '_' }).collect();
    let name = name.trim().trim_matches('.');
    archive_dir.join("copies").join(if name.is_empty() { "device" } else { name })
}

/// Keeps [`files`] (canonical name, path) as [`device`]'s copy of the game's
/// saves: the newest copy from each device is kept under `copies/<device>/`.
/// The copy this replaces moves into the dated archive, which keeps the
/// [`ARCHIVED`] most recent.
pub fn keep_copy(files: impl Iterator<Item = (String, PathBuf)>, archive_dir: &Path, device: &str) -> Result<()> {
    let files: Vec<(String, PathBuf)> = files.collect();
    if files.is_empty() {
        return Ok(());
    }
    let dest = prepare_copy_dir(archive_dir, device)?;
    write_set(files, &dest)
}

/// Store an authenticated conflicting incoming save set directly into its
/// kept-copy directory. No ambient per-PID temporary path is involved.
pub fn keep_received_copy(spec: &SaveSpec, files: &[(FileEntry, &[u8])], archive_dir: &Path, device: &str) -> Result<()> {
    checked_payload(spec, files)?;
    if files.is_empty() {
        return Ok(());
    }
    let dest = prepare_copy_dir(archive_dir, device)?;
    for (entry, bytes) in files {
        let (token, parts) = saves::parse_name(&entry.name).ok_or_else(|| protocol("invalid archive save name"))?;
        let mut target = dest.join(token.trim_matches(['<', '>']));
        target.extend(parts);
        saves::write_file(&target, |out| -> Result<()> {
            out.write_all(bytes)?;
            out.set_modified(manifest::system_time(entry.mtime_ms))?;
            Ok(())
        })?;
    }
    Ok(())
}

fn prepare_copy_dir(archive_dir: &Path, device: &str) -> Result<PathBuf> {
    let dest = copy_dir(archive_dir, device);
    let archive = saves::directory(archive_dir, true)?;
    let copies = saves::directory(&archive_dir.join("copies"), true)?;
    let copy_name = dest.file_name().ok_or_else(|| protocol("invalid copy name"))?;
    let existing = match copies.symlink_metadata(copy_name) {
        Ok(meta) if meta.is_dir() => true,
        Ok(_) => return Err(protocol("archive copy is not a directory")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if existing {
        let stamp = utc_stamp(SystemTime::now());
        let mut older = archive_dir.join(&stamp);
        let mut n = 1;
        while older.exists() {
            older = archive_dir.join(format!("{stamp}-{n}"));
            n += 1;
        }
        let older_name = older.file_name().ok_or_else(|| protocol("invalid archive name"))?;
        copies.rename(copy_name, &archive, older_name)?;
        let _ = saves::write_file(&older.join("device.txt"), |f| f.write_all(device.as_bytes()));
        prune(archive_dir)?;
    }
    Ok(dest)
}

/// The files of a kept copy, as canonical names (`<winAppData>/Game/slot.sav`)
/// and where they are in the archive.
pub fn copy_files(copy: &Path) -> Vec<(String, PathBuf)> {
    fn walk(dir: &Path, name: &str, out: &mut Vec<(String, PathBuf)>, depth: usize) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let child = format!("{name}/{}", entry.file_name().to_string_lossy());
            if entry.file_type().is_ok_and(|m| m.is_dir()) && depth < 16 {
                walk(&path, &child, out, depth + 1);
            } else if entry.file_type().is_ok_and(|m| m.is_file()) && saves::parse_name(&child).is_some() {
                out.push((child, path));
            }
        }
    }
    let mut out = Vec::new();
    // The first level is the root token without its brackets (`winAppData`);
    // a file there is the copy's own bookkeeping (`device.txt`).
    for entry in fs::read_dir(copy).into_iter().flatten().flatten().filter(|e| e.file_type().is_ok_and(|m| m.is_dir())) {
        walk(&entry.path(), &format!("<{}>", entry.file_name().to_string_lossy()), &mut out, 0);
    }
    out.sort();
    out
}

/// Puts a kept copy back where the game keeps its saves on this device,
/// [`roots`] saying where each root token is. Returns how many files it wrote;
/// a file whose root is not here is left out.
pub fn restore_copy(copy: &Path, roots: &Roots) -> Result<usize> {
    restore_copy_inner(copy, roots, None)
}

/// Restore only a kept copy whose canonical names still belong to the
/// game's current save specification; reject an unexpected entry before
/// overwriting any local file.
pub fn restore_copy_checked(copy: &Path, roots: &Roots, spec: &SaveSpec) -> Result<usize> {
    restore_copy_inner(copy, roots, Some(spec))
}
fn restore_copy_inner(copy: &Path, roots: &Roots, spec: Option<&SaveSpec>) -> Result<usize> {
    let files = copy_files(copy);
    if spec.is_some_and(|spec| files.iter().any(|(name, _)| !spec.matches(name))) {
        return Err(protocol("kept copy includes a file outside the approved game saves"));
    }
    let mut written = 0;
    for (name, from) in files {
        let Some((token, _)) = saves::parse_name(&name) else { continue };
        if !roots.contains_key(token) {
            continue;
        }
        let to = saves::local_path(&name, roots).ok_or_else(|| protocol("unsafe restore destination"))?;
        saves::copy_file(&from, &to)?;
        written += 1;
    }
    Ok(written)
}

/// The dated archive, oldest first.
pub fn archived(archive_dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(archive_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_str().and_then(|n| n.get(..16)).is_some_and(is_stamp) && e.file_type().is_ok_and(|m| m.is_dir()))
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

fn prune(archive_dir: &Path) -> Result<()> {
    let all = archived(archive_dir);
    for old in &all[..all.len().saturating_sub(ARCHIVED)] {
        let dir = saves::directory(archive_dir, false)?;
        if let Some(name) = old.file_name() {
            dir.remove_dir_all(name)?;
        }
    }
    Ok(())
}

/// Copies a save set into [`dest`], laid out by root token.
fn write_set(files: Vec<(String, PathBuf)>, dest: &Path) -> Result<()> {
    for (name, path) in files {
        let Some((token, parts)) = saves::parse_name(&name) else { continue };
        let mut target = dest.join(token.trim_matches(['<', '>']));
        for part in parts {
            target.push(part);
        }
        saves::copy_file(&path, &target)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(files: &[(&str, &str, i64)]) -> Manifest {
        manifest::from_entries(
            files.iter().map(|(n, h, t)| FileEntry { name: n.to_string(), size: 1, mtime_ms: *t, sha256: h.to_string() }).collect(),
        )
    }

    fn m(files: &[(&str, &str)]) -> Manifest {
        at(&files.iter().map(|(n, h)| (*n, *h, 1)).collect::<Vec<_>>())
    }

    #[test]
    fn one_side_changed_wins() {
        let base = m(&[("<base>/a", "1")]);
        let here = m(&[("<base>/a", "2")]);
        let there = base.clone();
        assert!(matches!(decide(&here, &there, Some(&base)), Plan::Copy { from: Side::Here, keep: false, .. }));
        assert!(matches!(decide(&there, &here, Some(&base)), Plan::Copy { from: Side::There, keep: false, .. }));
    }

    #[test]
    fn deletions_travel() {
        let base = m(&[("<base>/a", "1"), ("<base>/b", "1")]);
        let here = m(&[("<base>/a", "1")]);
        match decide(&here, &base, Some(&base)) {
            Plan::Copy { from: Side::Here, changed, removed, .. } => {
                assert!(changed.is_empty());
                assert_eq!(removed, vec!["<base>/b".to_string()]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn when_both_changed_nobody_wins() {
        let base = at(&[("<base>/a", "1", 10)]);
        let older = at(&[("<base>/a", "2", 20)]);
        let newer = at(&[("<base>/a", "3", 30)]);
        // Neither the newer set nor either device is picked: the person is asked.
        assert_eq!(decide(&older, &newer, Some(&base)), Plan::Conflict);
        assert_eq!(decide(&newer, &older, Some(&base)), Plan::Conflict);
        // A first sync with different files on each side asks too.
        assert_eq!(decide(&older, &newer, None), Plan::Conflict);
        // An empty side has nothing to lose.
        assert!(matches!(decide(&Manifest::new(), &newer, None), Plan::Copy { from: Side::There, keep: false, .. }));
        assert_eq!(decide(&base, &base, None), Plan::Nothing);
    }

    #[test]
    fn a_conflict_says_whose_saves_are_whose_and_when() {
        let (older, newer) = (at(&[("<base>/a", "2", 20), ("<base>/b", "2", 15)]), at(&[("<base>/a", "3", 30)]));
        assert_eq!(save_set("Pocket", &older), SaveSet { device: "Pocket".into(), files: 2, newest_ms: 20 });
        assert_eq!(save_set("PC", &newer), SaveSet { device: "PC".into(), files: 1, newest_ms: 30 });
    }

    #[test]
    fn each_device_keeps_its_newest_copy_and_a_short_archive() {
        let dir = crate::fixture_temp_parent().join(format!("dta-keep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("src.sav");
        let archive = dir.join("archive");
        for round in 0..(ARCHIVED + 3) {
            fs::create_dir_all(&dir).unwrap();
            fs::write(&src, format!("round {round}")).unwrap();
            keep_copy(std::iter::once(("<base>/slot.sav".to_string(), src.clone())), &archive, "Retroid Pocket 5").unwrap();
            keep_copy(std::iter::once(("<base>/slot.sav".to_string(), src.clone())), &archive, "DESKTOP/PC").unwrap();
        }
        let last = format!("round {}", ARCHIVED + 2);
        assert_eq!(fs::read_to_string(copy_dir(&archive, "Retroid Pocket 5").join("base/slot.sav")).unwrap(), last);
        assert_eq!(fs::read_to_string(archive.join("copies/DESKTOP_PC/base/slot.sav")).unwrap(), last);
        assert_eq!(archived(&archive).len(), ARCHIVED);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stamps_are_utc() {
        let t = UNIX_EPOCH + std::time::Duration::from_secs(1_791_499_500);
        assert_eq!(utc_stamp(t), "20261008T224500Z");
        assert!(is_stamp(&utc_stamp(t)));
    }
}
