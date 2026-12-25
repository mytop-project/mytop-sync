//! Copying a game's folder between devices (docs/DESIGN.md section 7,
//! "Game updates"; mytop-project/tracker#469 part 3): the owner's "If I install an
//! update to a game on my desktop, I should be able to sync it to the
//! handheld and version-manage it automatically".
//!
//! A version is a folder (droidtop's SPEC 7m), so a copy is a new folder
//! beside the game's others, named for its version, never a change made in
//! place. The previous version stays playable, and rolling back is choosing
//! it. The copy is made in `<name>.dtpart/` and renamed into place only when
//! every file arrived whole. A copy that stops is picked up where it
//! stopped: staged bytes are bound to the authenticated game and peer, and
//! every file is verified against the sender's full SHA-256, including any
//! prefix already held. A standalone ROM is a one-file version folder,
//! never the console directory that happens to contain it.
//!
//! On the wire: a manifest of the folder (relative paths, sizes, times), then
//! one file at a time, in [`CHUNK`] pieces from an offset, followed by the
//! whole file's SHA-256, which the receiver checks against its own.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::sync::Mutex;

#[cfg(unix)]
use cap_fs_ext::OpenOptionsSyncExt;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::channel::Channel;
use crate::keys::PeerId;
use crate::manifest;
use crate::proto::{GameRef, Request, Response, CHUNK};
use crate::{error::protocol, hex, Error, Result};

/// The suffix of a folder a copy is still being made in.
pub const PART: &str = ".dtpart";

/// One file of a game's folder.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GameFile {
    /// Relative to the game's folder, with forward slashes.
    pub path: String,
    pub size: u64,
    pub mtime_ms: i64,
}

/// A game's folder as the device that has it describes it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GameFolder {
    /// The folder's own name on that device.
    pub name: String,
    /// The version it has, as that device states it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub files: Vec<GameFile>,
}

impl GameFolder {
    pub fn bytes(&self) -> u64 {
        // Callers display this total before validating an untrusted manifest.
        // Transfer admission separately rejects overflow rather than saturating.
        self.files.iter().fold(0u64, |total, f| total.saturating_add(f.size))
    }
}

/// Whether [`path`] is a plain relative path inside a folder: no root, no
/// drive, no `..`, no empty part.
pub fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':', '\0'])
        && path.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
        && Path::new(path).components().all(|c| matches!(c, Component::Normal(_)))
}

/// A folder name a device may make: no separators, not `.` or `..`, and not
/// one that hides itself.
pub fn safe_folder_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\', '\0', ':']) && name.len() <= 200
}

/// Lists [`root`]'s files (symbolic links are left out: a copy carries a
/// game's own files, not what they point at).
pub fn describe(root: &Path, version: Option<String>) -> Result<GameFolder> {
    let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| protocol("a game folder with no name"))?;
    let root = source_dir(root)?;
    let mut files = Vec::new();
    walk(&root, "", &mut files, false)?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let folder = GameFolder { name, version, files };
    validate_manifest(&folder)?;
    Ok(folder)
}

/// What a host explicitly selects for transfer. A single ROM is not a
/// directory, and a peer cannot expand that selection to a sibling file.
#[derive(Debug, Clone)]
pub enum GameSource {
    Folder { path: PathBuf, version: Option<String> },
    SingleFile { path: PathBuf, version: Option<String> },
}

impl GameSource {
    pub fn describe(&self, game: &GameRef) -> Result<GameFolder> {
        if game.key.starts_with("rom:") && !matches!(self, Self::SingleFile { .. }) {
            return Err(protocol("a ROM copy needs one explicitly selected file"));
        }
        let folder = match self {
            Self::Folder { path, version } => describe(path, version.clone())?,
            Self::SingleFile { path, version } => {
                let (parent, name) = selected_file(path)?;
                let file = open_regular(&parent, &name, false, false)?;
                let meta = file.metadata()?;
                let modified = meta
                    .modified()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or_else(|e| -(e.duration().as_millis() as i64));
                let folder_name = path
                    .file_stem()
                    .and_then(|n| n.to_str())
                    .filter(|name| safe_folder_name(name))
                    .ok_or_else(|| protocol("the ROM has no usable folder name"))?;
                GameFolder {
                    name: folder_name.to_string(),
                    version: version.clone(),
                    files: vec![GameFile { path: name, size: meta.len(), mtime_ms: modified }],
                }
            }
        };
        validate_game_manifest(game, &folder)?;
        Ok(folder)
    }

    pub fn send<S: Read + Write>(&self, ch: &mut Channel<S>, game: &GameRef, name: &str, offset: u64) -> Result<()> {
        if game.key.starts_with("rom:") && !matches!(self, Self::SingleFile { .. }) {
            return Err(protocol("a ROM copy needs one explicitly selected file"));
        }
        match self {
            Self::Folder { path, .. } => send_file(ch, path, name, offset),
            Self::SingleFile { path, .. } => {
                let (parent, selected) = selected_file(path)?;
                if selected != name {
                    return Err(protocol("only the selected game file may be copied"));
                }
                send_open_file(ch, open_regular(&parent, &selected, false, false)?, name, offset)
            }
        }
    }
}

fn selected_file(path: &Path) -> Result<(Dir, String)> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|name| safe_relative(name) && !name.contains('/'))
        .ok_or_else(|| protocol("the selected game file has no usable name"))?;
    let parent = path.parent().ok_or_else(|| protocol("the selected file has no parent"))?;
    Ok((source_dir(parent)?, name.to_owned()))
}

/// ROM manifests have one flat filename even if an older host offers a
/// whole console directory. Reject those before staging or requesting data.
fn validate_game_manifest(game: &GameRef, folder: &GameFolder) -> Result<u64> {
    if game.key.starts_with("rom:") && (folder.files.len() != 1 || folder.files[0].path.contains('/')) {
        return Err(protocol("a ROM copy must contain only its selected file"));
    }
    validate_manifest(folder)
}

fn source_dir(path: &Path) -> Result<Dir> {
    let parent = path.parent().ok_or_else(|| protocol("a game folder has no parent"))?;
    let name = path.file_name().ok_or_else(|| protocol("a game folder has no name"))?;
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    Ok(Dir::open_ambient_dir(parent, ambient_authority())?.open_dir_nofollow(name)?)
}

/// Walk through directory handles, not paths that could be redirected while we open a file.
fn walk(dir: &Dir, prefix: &str, out: &mut Vec<GameFile>, strict: bool) -> Result<()> {
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry.file_name().into_string().map_err(|_| protocol("a file name is not valid UTF-8"))?;
        let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(&dir.open_dir_nofollow(&name)?, &rel, out, strict)?;
        } else if kind.is_file() {
            let file = open_regular(dir, &name, false, false)?;
            let meta = file.metadata()?;
            let modified = meta
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or_else(|e| -(e.duration().as_millis() as i64));
            out.push(GameFile { path: rel, size: meta.len(), mtime_ms: modified });
        } else if strict {
            return Err(protocol("a staged copy contains a link or another unsupported file"));
        }
    }
    Ok(())
}

/// Reject aliases between files and directories, duplicate file names, and totals that overflow.
fn validate_manifest(folder: &GameFolder) -> Result<u64> {
    let mut files = BTreeSet::new();
    let mut dirs = BTreeMap::new();
    let mut total = 0u64;
    for f in &folder.files {
        if !safe_relative(&f.path) {
            return Err(protocol(format!("{} is not a path inside a game's folder", f.path)));
        }
        let key = f.path.to_lowercase();
        if !files.insert(key.clone()) || dirs.contains_key(&key) {
            return Err(protocol("a game manifest names the same path more than once"));
        }
        // Compare the original component spelling, too: case-insensitive destinations must
        // not merge two distinct source directories. Lowercasing may expand Unicode characters.
        let mut original = String::new();
        for part in f.path.split('/').take(f.path.split('/').count() - 1) {
            if !original.is_empty() {
                original.push('/');
            }
            original.push_str(part);
            let folded = original.to_lowercase();
            if files.contains(&folded) || dirs.get(&folded).is_some_and(|d| d != &original) {
                return Err(protocol("a game manifest names overlapping or aliased files and directories"));
            }
            dirs.insert(folded, original.clone());
        }
        total = total.checked_add(f.size).ok_or_else(|| protocol("the game is too large to describe"))?;
    }
    Ok(total)
}

fn parent_and_name(root: &Dir, path: &str, create: bool) -> Result<(Dir, String)> {
    if !safe_relative(path) {
        return Err(protocol("the file path is outside the game's folder"));
    }
    let mut parts = path.split('/').peekable();
    let mut dir = root.try_clone()?;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return Ok((dir, part.to_string()));
        }
        dir = match dir.open_dir_nofollow(part) {
            Ok(next) => next,
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                match dir.create_dir(part) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
                dir.open_dir_nofollow(part)?
            }
            Err(e) => return Err(e.into()),
        };
    }
    Err(protocol("a file path was empty"))
}

fn open_regular(dir: &Dir, name: &str, write: bool, create: bool) -> Result<File> {
    // A FIFO or device must never be opened as a game file. nonblock also
    // avoids hanging if a regular file is replaced by a FIFO at open time.
    match dir.symlink_metadata(name) {
        Ok(meta) if !meta.is_file() => return Err(protocol("only regular game files can be copied")),
        Ok(_) => {}
        Err(e) if create && e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let mut options = OpenOptions::new();
    options.read(true).write(write).create(create).follow(FollowSymlinks::No);
    #[cfg(unix)]
    options.nonblock(true);
    let file = dir.open_with(name, &options)?.into_std();
    if !file.metadata()?.is_file() {
        return Err(protocol("only regular game files can be copied"));
    }
    Ok(file)
}

fn missing(e: &Error) -> bool {
    matches!(e, Error::Io(e) if e.kind() == io::ErrorKind::NotFound)
}

fn staged_len(root: &Dir, path: &str) -> Result<u64> {
    let got = parent_and_name(root, path, false).and_then(|(dir, name)| open_regular(&dir, &name, false, false));
    match got {
        Ok(file) => Ok(file.metadata()?.len()),
        Err(e) if missing(&e) => Ok(0),
        Err(e) => Err(e),
    }
}

fn digest_file(file: &mut File) -> Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex::encode(&hash.finalize()))
}

/// How far a copy has come, for the person to see.
pub trait Progress {
    fn progress(&mut self, done: u64, total: u64);
}

impl<F: FnMut(u64, u64)> Progress for F {
    fn progress(&mut self, done: u64, total: u64) {
        self(done, total)
    }
}

/// Sends [`root`]'s file [`path`] from [`offset`]: the header, the rest of the
/// file in pieces, then the whole file's digest.
pub fn send_file<S: Read + Write>(ch: &mut Channel<S>, root: &Path, path: &str, offset: u64) -> Result<()> {
    if !safe_relative(path) {
        return Err(protocol(format!("{path} is not a path inside the game's folder")));
    }
    let root = source_dir(root)?;
    let (dir, name) = parent_and_name(&root, path, false)?;
    send_open_file(ch, open_regular(&dir, &name, false, false)?, path, offset)
}

fn send_open_file<S: Read + Write>(ch: &mut Channel<S>, mut file: File, path: &str, offset: u64) -> Result<()> {
    let before = file.metadata()?;
    let size = before.len();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    // The part the other side has is hashed here too, so the digest covers the whole file.
    let mut left = offset.min(size);
    while left > 0 {
        let n = file.read(&mut buf[..(left as usize).min(CHUNK)])?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        left -= n as u64;
    }
    ch.send_json(&Response::GameFile { path: path.to_string(), size, offset: offset.min(size) })?;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        ch.send(&buf[..n])?;
    }
    ch.send(&[])?;
    let after = file.metadata()?;
    if after.len() != size || after.modified()? != before.modified()? {
        ch.send_json(&Response::Error { message: format!("{path} changed during the copy; retry when the game is idle"), code: None })
    } else {
        ch.send_json(&Response::Digest { sha256: hex::encode(&hasher.finalize()) })
    }
}

/// Receives one file into [`target`], continuing from what it already
/// holds, and checks the whole file against the digest that follows.
fn receive_into<S: Read + Write>(
    ch: &mut Channel<S>,
    root: &Dir,
    expected: &GameFile,
    requested: u64,
    progress: &mut dyn FnMut(u64),
) -> Result<String> {
    let (size, offset) = match ch.recv_json()? {
        Response::GameFile { path, size, offset } if path == expected.path => (size, offset),
        Response::Error { message, .. } => return Err(Error::Remote(message)),
        other => return Err(protocol(format!("expected {}, got {other:?}", expected.path))),
    };
    if size != expected.size || offset != requested || offset > size {
        return Err(protocol(format!("{} changed size or the agreed transfer offset", expected.path)));
    }
    let (dir, name) = parent_and_name(root, &expected.path, true)?;
    let mut file = open_regular(&dir, &name, true, true)?;
    if file.metadata()?.len() < offset {
        return Err(protocol(format!("{} has lost its partial data", expected.path)));
    }
    file.set_len(offset)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut got = offset;
    loop {
        let chunk = ch.recv()?;
        if chunk.is_empty() {
            break;
        }
        got = got.checked_add(chunk.len() as u64).ok_or_else(|| protocol("file size overflow"))?;
        if got > size {
            return Err(protocol(format!("{} was longer than it said", expected.path)));
        }
        file.write_all(&chunk)?;
        progress(chunk.len() as u64);
    }
    file.flush()?;
    let sha256 = match ch.recv_json()? {
        Response::Digest { sha256 } => sha256,
        Response::Error { message, .. } => return Err(Error::Remote(message)),
        other => return Err(protocol(format!("expected a digest, got {other:?}"))),
    };
    if got != size || digest_file(&mut file)? != sha256 {
        drop(file);
        // The next attempt starts this staged file again; nothing is installed.
        dir.remove_file(&name)?;
        return Err(protocol(format!("{} arrived damaged", expected.path)));
    }
    file.set_modified(manifest::system_time(expected.mtime_ms))?;
    file.sync_data()?;
    Ok(sha256)
}

/// A copy's partial bytes belong to one direction, authenticated peer, game and exact manifest.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
struct Binding {
    direction: String,
    peer: String,
    game: String,
    folder: GameFolder,
}

struct Staging {
    parent: Dir,
    dir: Dir,
    part_name: String,
    target_name: String,
    marker_name: String,
    // Keep an exclusive OS lock for the life of this copy, including final placement.
    _marker: File,
}

fn absent(dir: &Dir, path: &str) -> Result<bool> {
    match dir.symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    }
}

impl Staging {
    fn open(parent: &Path, name: &str, binding: &Binding, allow_resume: bool) -> Result<Self> {
        if !safe_folder_name(name) {
            return Err(protocol("that is not a game folder name"));
        }
        let total = validate_manifest(&binding.folder)?;
        // Do not create a missing destination: a disconnected SD card or external drive
        // must not silently send the game to its underlying mount directory.
        let root = Dir::open_ambient_dir(parent, ambient_authority())?;
        if !absent(&root, name)? {
            return Err(protocol("the destination game folder already exists"));
        }
        let part_name = format!("{name}{PART}");
        let marker_name = format!("{part_name}.json");
        let is_new = absent(&root, &marker_name)?;
        if is_new && !absent(&root, &part_name)? {
            return Err(protocol("an earlier partial copy has no transfer identity; move it aside before trying again"));
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).follow(FollowSymlinks::No).create_new(is_new);
        let mut marker = root.open_with(&marker_name, &options)?.into_std();
        if !marker.metadata()?.is_file() {
            return Err(protocol("the transfer record is not a regular file"));
        }
        fs2::FileExt::try_lock_exclusive(&marker).map_err(|_| protocol("another transfer is using this destination"))?;
        if is_new {
            // Create a new, separate stage, never open a pre-existing unbound directory.
            root.create_dir(&part_name)?;
            serde_json::to_writer(&mut marker, binding)?;
            marker.sync_all()?;
        } else {
            if !allow_resume {
                return Err(protocol("a partial copy already exists for this destination"));
            }
            let old: Binding =
                serde_json::from_reader(&mut marker).map_err(|_| protocol("the partial copy has an unreadable transfer record"))?;
            if &old != binding {
                return Err(protocol("the partial copy belongs to another device, game or version; move it aside before retrying"));
            }
        }
        let dir = root.open_dir_nofollow(&part_name)?;
        let mut held = 0u64;
        for f in &binding.folder.files {
            held += staged_len(&dir, &f.path)?.min(f.size);
        }
        if total - held > fs2::available_space(parent)? {
            return Err(protocol("not enough free space on the selected game drive to finish the copy"));
        }
        Ok(Self { parent: root, dir, part_name, target_name: name.to_string(), marker_name, _marker: marker })
    }

    fn finish(self, folder: &GameFolder, verified: &BTreeMap<String, String>) -> Result<()> {
        let mut staged = Vec::new();
        walk(&self.dir, "", &mut staged, true)?;
        if staged.len() != folder.files.len() || verified.len() != folder.files.len() {
            return Err(protocol("the partial game folder is incomplete or contains unexpected files"));
        }
        for item in &folder.files {
            let (dir, name) = parent_and_name(&self.dir, &item.path, false)?;
            let mut file = open_regular(&dir, &name, false, false)?;
            if file.metadata()?.len() != item.size || verified.get(&item.path) != Some(&digest_file(&mut file)?) {
                return Err(protocol(format!("{} changed after it was checked", item.path)));
            }
        }
        if !absent(&self.parent, &self.target_name)? {
            return Err(protocol("the destination game folder already exists"));
        }
        // The directory handle can prevent renaming on Windows. All file
        // handles from verification are closed, while the transfer lock stays held.
        drop(self.dir);
        // On Linux (including Android) and macOS the no-replace rename is
        // atomic even if another process creates the target after the check.
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios"))]
        rustix::fs::renameat_with(
            &self.parent,
            self.part_name.as_str(),
            &self.parent,
            self.target_name.as_str(),
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(io::Error::from)?;
        // Windows cannot replace an existing destination directory with rename.
        // Other supported targets retain the destination check and transfer lock.
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios")))]
        self.parent.rename(&self.part_name, &self.parent, &self.target_name)?;
        drop(self._marker);
        if let Err(e) = self.parent.remove_file(&self.marker_name) {
            eprintln!("Could not remove the completed transfer record: {e}");
        }
        Ok(())
    }
}

/// What a copy did.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Copied {
    /// The folder the copy is now in.
    pub folder: PathBuf,
    pub files: usize,
    /// What travelled this time (a resumed copy carries less than the game's size).
    pub bytes: u64,
}

/// Copies the computer's folder of [`game`] here, into a new folder named
/// [`folder_name`] inside [`parent`].
pub fn pull<S: Read + Write>(
    ch: &mut Channel<S>,
    game: &GameRef,
    parent: &Path,
    folder_name: &str,
    progress: &mut dyn Progress,
) -> Result<Copied> {
    pull_checked(ch, game, parent, folder_name, Expected::Anything, progress)
}

/// Copies only the version the user accepted from the library offer. An
/// absent version is an explicit expectation, not a wildcard.
pub fn pull_expected<S: Read + Write>(
    ch: &mut Channel<S>,
    game: &GameRef,
    parent: &Path,
    folder_name: &str,
    expected_version: Option<&str>,
    progress: &mut dyn Progress,
) -> Result<Copied> {
    pull_checked(ch, game, parent, folder_name, Expected::Version(expected_version), progress)
}

/// Copies only the exact manifest already presented to the caller.
pub fn pull_manifest<S: Read + Write>(
    ch: &mut Channel<S>,
    game: &GameRef,
    parent: &Path,
    folder_name: &str,
    expected: &GameFolder,
    progress: &mut dyn Progress,
) -> Result<Copied> {
    pull_checked(ch, game, parent, folder_name, Expected::Manifest(expected), progress)
}

enum Expected<'a> {
    Anything,
    Version(Option<&'a str>),
    Manifest(&'a GameFolder),
}

fn pull_checked<S: Read + Write>(
    ch: &mut Channel<S>,
    game: &GameRef,
    parent: &Path,
    folder_name: &str,
    expected: Expected<'_>,
    progress: &mut dyn Progress,
) -> Result<Copied> {
    if !safe_folder_name(folder_name) {
        return Err(protocol(format!("{folder_name} is not a folder name")));
    }
    let target = parent.join(folder_name);
    ch.send_json(&Request::GameFiles { game: game.clone() })?;
    let folder = match ch.recv_json()? {
        Response::GameFiles { folder } => folder,
        Response::Error { message, .. } => return Err(Error::Remote(message)),
        other => return Err(protocol(format!("expected a game's files, got {other:?}"))),
    };
    let total = validate_game_manifest(game, &folder)?;
    let matches = match expected {
        Expected::Anything => true,
        Expected::Version(version) => folder.version.as_deref() == version,
        Expected::Manifest(manifest) => &folder == manifest,
    };
    if !matches {
        return Err(protocol("the offered game changed; refresh the library before copying it"));
    }
    let binding = Binding { direction: "pull".into(), peer: ch.peer().to_hex(), game: game.key.clone(), folder: folder.clone() };
    let stage = Staging::open(parent, folder_name, &binding, true)?;
    let mut done: u64 = 0;
    let mut moved: u64 = 0;
    let mut verified = BTreeMap::new();
    for f in &folder.files {
        // Even a complete staged file is verified against the sender's whole-file digest.
        let offset = staged_len(&stage.dir, &f.path)?.min(f.size);
        done += offset;
        progress.progress(done, total);
        ch.send_json(&Request::GameFileGet { game: game.clone(), path: f.path.clone(), offset })?;
        let mut step = |n: u64| {
            done += n;
            moved += n;
            progress.progress(done, total);
        };
        let digest = receive_into(ch, &stage.dir, f, offset, &mut step)?;
        verified.insert(f.path.clone(), digest);
    }
    ch.send_json(&Request::GameFiles { game: game.clone() })?;
    match ch.recv_json()? {
        Response::GameFiles { folder: final_manifest } if final_manifest == folder => {}
        Response::Error { message, .. } => return Err(Error::Remote(message)),
        _ => return Err(protocol("the source game changed during the copy; retry with its current version")),
    }
    stage.finish(&folder, &verified)?;
    Ok(Copied { folder: target, files: folder.files.len(), bytes: moved })
}

/// Copies this device's folder [`source`] of [`game`] to the computer, which
/// puts it in a new folder named [`folder_name`] among its game folders.
pub fn push<S: Read + Write>(
    ch: &mut Channel<S>,
    game: &GameRef,
    source: &Path,
    folder_name: &str,
    version: Option<String>,
    progress: &mut dyn Progress,
) -> Result<Copied> {
    let source = GameSource::Folder { path: source.to_path_buf(), version };
    push_source(ch, game, &source, folder_name, progress)
}

/// Copies exactly the selected folder or file using the same authenticated
/// manifest and resumable transfer as a normal game folder.
pub fn push_source<S: Read + Write>(
    ch: &mut Channel<S>,
    game: &GameRef,
    source: &GameSource,
    folder_name: &str,
    progress: &mut dyn Progress,
) -> Result<Copied> {
    let mut folder = source.describe(game)?;
    folder.name = folder_name.to_string();
    if !safe_folder_name(folder_name) {
        return Err(protocol(format!("{folder_name} is not a folder name")));
    }
    // The computer says how much of each file it already holds.
    ch.send_json(&Request::GamePutStart { game: game.clone(), folder: folder.clone() })?;
    let have = match ch.recv_json()? {
        Response::GamePutHave { have } => have,
        Response::Error { message, .. } => return Err(Error::Remote(message)),
        other => return Err(protocol(format!("expected what the computer has, got {other:?}"))),
    };
    let total = validate_manifest(&folder)?;
    if have.len() != folder.files.len() || have.iter().zip(&folder.files).any(|(held, f)| *held != u64::MAX && *held > f.size) {
        return Err(protocol("the device returned invalid partial-copy offsets"));
    }
    let mut done: u64 = 0;
    let mut moved: u64 = 0;
    for (f, held) in folder.files.iter().zip(have) {
        if held >= f.size && held != u64::MAX {
            done += f.size;
            progress.progress(done, total);
            continue;
        }
        let offset = if held == u64::MAX { 0 } else { held };
        ch.send_json(&Request::GameFilePut { game: game.clone(), path: f.path.clone() })?;
        let before = done;
        source.send(ch, game, &f.path, offset)?;
        match ch.recv_json()? {
            Response::Ok => {}
            Response::Error { message, .. } => return Err(Error::Remote(message)),
            other => return Err(protocol(format!("expected ok, got {other:?}"))),
        }
        done = before + f.size;
        moved += f.size - offset;
        progress.progress(done, total);
    }
    let mut final_manifest = source.describe(game)?;
    final_manifest.name = folder.name.clone();
    if final_manifest != folder {
        return Err(protocol("the source game changed during the copy; retry with its current version"));
    }
    let placed = match ask(ch, &Request::GamePutFinish { game: game.clone() })? {
        Response::GamePlaced { folder } => folder,
        other => return Err(protocol(format!("expected the folder the computer made, got {other:?}"))),
    };
    Ok(Copied { folder: PathBuf::from(placed), files: folder.files.len(), bytes: moved })
}

fn ask<S: Read + Write>(ch: &mut Channel<S>, request: &Request) -> Result<Response> {
    ch.send_json(request)?;
    match ch.recv_json()? {
        Response::Error { message, .. } => Err(Error::Remote(message)),
        other => Ok(other),
    }
}

/// The computer's side of a push: where the folder is being made, and what it
/// should hold.
pub struct Incoming {
    pub part: PathBuf,
    pub target: PathBuf,
    pub folder: GameFolder,
    stage: Staging,
    offsets: Vec<u64>,
    verified: Mutex<BTreeMap<String, String>>,
}

impl Incoming {
    /// A local caller can start a new copy, but only a network session with an authenticated
    /// peer/game can recover an existing partial copy.
    pub fn start(parent: &Path, folder: GameFolder) -> Result<(Incoming, Vec<u64>)> {
        Self::start_bound(parent, folder, "", "", false)
    }

    pub(crate) fn start_for_peer(parent: &Path, folder: GameFolder, peer: &PeerId, game: &GameRef) -> Result<(Incoming, Vec<u64>)> {
        validate_game_manifest(game, &folder)?;
        Self::start_bound(parent, folder, &peer.to_hex(), &game.key, true)
    }

    fn start_bound(parent: &Path, folder: GameFolder, peer: &str, game: &str, resume: bool) -> Result<(Incoming, Vec<u64>)> {
        let name = folder.name.clone();
        let binding = Binding { direction: "push".into(), peer: peer.into(), game: game.into(), folder: folder.clone() };
        let stage = Staging::open(parent, &name, &binding, resume)?;
        let part = parent.join(format!("{name}{PART}"));
        let target = parent.join(&name);
        let mut offsets = Vec::new();
        for f in &folder.files {
            // A legacy sender skips a file when held == size. Request one byte (or
            // an empty file) plus its digest, never trusting size and mtime alone.
            let held = staged_len(&stage.dir, &f.path)?.min(f.size.saturating_sub(1));
            offsets.push(if f.size == 0 { u64::MAX } else { held });
        }
        Ok((Incoming { part, target, folder, stage, offsets: offsets.clone(), verified: Mutex::new(BTreeMap::new()) }, offsets))
    }

    /// Receives one file the device announced.
    pub fn receive<S: Read + Write>(&self, ch: &mut Channel<S>, path: &str) -> Result<()> {
        let index =
            self.folder.files.iter().position(|f| f.path == path).ok_or_else(|| protocol(format!("{path} is not in the folder")))?;
        let want = &self.folder.files[index];
        let offset = self.offsets[index];
        let digest = receive_into(ch, &self.stage.dir, want, if offset == u64::MAX { 0 } else { offset }, &mut |_| {})?;
        self.verified.lock().unwrap().insert(path.to_string(), digest);
        Ok(())
    }

    /// Puts the folder in place once every file's whole digest has been checked.
    pub fn finish(self) -> Result<PathBuf> {
        let verified = self.verified.into_inner().unwrap();
        self.stage.finish(&self.folder, &verified)?;
        Ok(self.target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_relative_paths_and_names_pass() {
        assert!(safe_relative("game/data.pak"));
        assert!(!safe_relative("../etc/passwd"));
        assert!(!safe_relative("/etc/passwd"));
        assert!(!safe_relative("a/../b"));
        assert!(!safe_relative("C:\\x"));
        assert!(safe_folder_name("Testgame v1.1"));
        assert!(!safe_folder_name(".hidden"));
        assert!(!safe_folder_name("a/b"));
    }
    fn item(path: &str, size: u64) -> GameFile {
        GameFile { path: path.into(), size, mtime_ms: 0 }
    }

    fn folder(files: Vec<GameFile>) -> GameFolder {
        GameFolder { name: "Fixture".into(), version: None, files }
    }

    #[test]
    fn manifests_reject_duplicates_prefix_collisions_and_overflow() {
        for files in [
            vec![item("same", 1), item("same", 2)],
            vec![item("game/SAVE.sav", 1), item("game/save.sav", 2)],
            vec![item("A", 1), item("a/file", 2)],
            vec![item("A/file", 1), item("a", 2)],
            vec![item("A/file", 1), item("a/other", 2)],
            vec![item("a//b", 1)],
            vec![item("a/./b", 1)],
            vec![item("file:stream", 1)],
            vec![item("file", u64::MAX), item("other", 1)],
        ] {
            assert!(validate_manifest(&folder(files)).is_err());
        }
        assert_eq!(validate_manifest(&folder(vec![item("a/b", 1), item("a/c", 2)])).unwrap(), 3);
    }

    #[test]
    fn preflight_refuses_a_game_larger_than_the_destination() {
        let root = std::env::temp_dir().join(format!("dta-copy-space-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let huge = folder(vec![item("huge", u64::MAX)]);
        let binding = Binding { direction: "pull".into(), peer: "fixture".into(), game: "fixture".into(), folder: huge };
        let err = Staging::open(&root, "Fixture", &binding, true).err().expect("not enough space");
        assert!(err.to_string().contains("not enough free space"));
        assert!(!root.join("Fixture").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_a_bound_partial_is_not_followed() {
        let root = std::env::temp_dir().join(format!("dta-copy-link-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let binding = Binding {
            direction: "pull".into(),
            peer: "fixture".into(),
            game: "fixture".into(),
            folder: folder(vec![item("nested/file", 3)]),
        };
        let stage = Staging::open(&root, "Fixture", &binding, true).unwrap();
        drop(stage);
        let outside = root.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("file"), b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("Fixture.dtpart/nested")).unwrap();
        assert!(Staging::open(&root, "Fixture", &binding, true).is_err());
        assert_eq!(std::fs::read(outside.join("file")).unwrap(), b"keep");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
