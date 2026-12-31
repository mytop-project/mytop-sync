//! Exact local one-file authority for a managed save session on Unix.
//! The host supplies the authenticated peer/game/launch lease; the core
//! holds existing directory capabilities, not a remotely derived path.

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, MetadataExt, OpenOptions};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt as StdMetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::channel::Channel;
use crate::error::protocol;
use crate::manifest::{self, FileEntry};
use crate::saves::{self, SaveSpec};
use crate::savesync::{entry_from, utc_stamp};
use crate::Result;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectoryIdentity {
    pub device: u64,
    pub inode: u64,
}

impl DirectoryIdentity {
    fn of(dir: &Dir) -> Result<Self> {
        let stat = dir.dir_metadata()?;
        Ok(Self { device: stat.dev(), inode: stat.ino() })
    }
    pub fn existing(path: &Path) -> Result<Self> {
        if !path.is_absolute() || path.canonicalize()?.as_path() != path {
            return Err(protocol("save directory is not an existing canonical path"));
        }
        Self::of(&saves::directory(path, false)?)
    }
}

pub struct ManagedSaveFile {
    name: String,
    leaf: String,
    parts: Vec<String>,
    root_path: PathBuf,
    parent_path: PathBuf,
    archive_path: PathBuf,
    root: Dir,
    parent: Dir,
    archive: Dir,
    root_id: DirectoryIdentity,
    parent_id: DirectoryIdentity,
    archive_id: DirectoryIdentity,
    max_bytes: u64,
    allow_delete: bool,
}

impl ManagedSaveFile {
    /// The identities come from a locally approved existing root, its exact
    /// existing parent and an independently admitted archive directory.
    /// Never create these directories or assume a missing mount is empty.
    // Keep the existing public constructor used by OniiDroid's native save
    // adapter. The independently checked root/parent/archive identities and
    // limits must remain explicit; grouping them would break existing callers.
    #[expect(clippy::too_many_arguments, reason = "preserve the public managed-save authority constructor")]
    pub fn open(
        root_path: PathBuf,
        root_id: DirectoryIdentity,
        parent_id: DirectoryIdentity,
        name: String,
        max_bytes: u64,
        archive_path: PathBuf,
        archive_id: DirectoryIdentity,
        allow_delete: bool,
    ) -> Result<Self> {
        let (token, components) = saves::parse_name(&name).ok_or_else(|| protocol("invalid literal save name"))?;
        if token != "<base>"
            || name.contains(['*', '?'])
            || max_bytes == 0
            || max_bytes > 64 * 1024 * 1024
            || archive_path.starts_with(&root_path)
            || root_path.starts_with(&archive_path)
        {
            return Err(protocol("invalid managed file authority"));
        }
        let parts: Vec<String> = components.into_iter().map(str::to_owned).collect();
        let leaf = parts.last().cloned().ok_or_else(|| protocol("save file name is missing"))?;
        let root = saves::directory(&root_path, false)?;
        let mut parent = root.try_clone()?;
        let mut parent_path = root_path.clone();
        for piece in &parts[..parts.len() - 1] {
            parent = parent.open_dir_nofollow(piece)?;
            parent_path.push(piece);
        }
        let archive = saves::directory(&archive_path, false)?;
        let scope = Self {
            name,
            leaf,
            parts,
            root_path,
            parent_path,
            archive_path,
            root,
            parent,
            archive,
            root_id,
            parent_id,
            archive_id,
            max_bytes,
            allow_delete,
        };
        scope.current()?;
        scope.check_leaf()?;
        Ok(scope)
    }

    /// Compare freshly opened no-follow paths with the original held
    /// capabilities. A replaced/unmounted SD path will not be recreated,
    /// and every actual file operation uses the already held parent.
    pub fn current(&self) -> Result<()> {
        if DirectoryIdentity::existing(&self.root_path)? != self.root_id
            || DirectoryIdentity::existing(&self.parent_path)? != self.parent_id
            || DirectoryIdentity::existing(&self.archive_path)? != self.archive_id
            || DirectoryIdentity::of(&self.root)? != self.root_id
            || DirectoryIdentity::of(&self.parent)? != self.parent_id
            || DirectoryIdentity::of(&self.archive)? != self.archive_id
            || self.root_id.device != self.parent_id.device
        {
            return Err(protocol("approved save directory changed"));
        }
        Ok(())
    }

    fn check_leaf(&self) -> Result<bool> {
        // No arbitrary case aliases: even an absent exact leaf cannot be
        // replaced by a peer-provided spelling or another directory entry.
        let mut aliases = Vec::new();
        for (count, entry) in self.parent.entries()?.enumerate() {
            if count >= 4096 {
                return Err(protocol("approved save directory is too large to verify"));
            }
            let entry = entry?;
            if entry.file_name().to_string_lossy().to_lowercase() == self.leaf.to_lowercase() {
                aliases.push(entry.file_name());
            }
        }
        if aliases.len() > 1 || aliases.first().is_some_and(|name| name != self.leaf.as_str()) {
            return Err(protocol("approved save name has an ambiguous or differently cased alias"));
        }
        match self.parent.symlink_metadata(&self.leaf) {
            Ok(stat)
                if stat.is_file()
                    && !stat.is_symlink()
                    && stat.nlink() == 1
                    && stat.dev() == self.root_id.device
                    && stat.len() <= self.max_bytes =>
            {
                Ok(true)
            }
            Ok(_) => Err(protocol("approved save is not a bounded regular file")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn literal(&self, name: &str, bytes: u64) -> Result<()> {
        if name != self.name || bytes > self.max_bytes {
            return Err(protocol("save is outside the exact approved file scope"));
        }
        self.current()
    }

    pub fn spec(&self) -> Result<SaveSpec> {
        self.current()?;
        self.check_leaf()?;
        Ok(SaveSpec { patterns: vec![self.name.clone()] })
    }

    fn open_file(&self) -> Result<Option<File>> {
        self.current()?;
        if !self.check_leaf()? {
            return Ok(None);
        }
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let file = self.parent.open_with(&self.leaf, &options)?.into_std();
        let stat = file.metadata()?;
        if !stat.is_file() || stat.nlink() != 1 || stat.dev() != self.root_id.device || stat.len() > self.max_bytes {
            return Err(protocol("approved save is not a bounded regular file"));
        }
        Ok(Some(file))
    }

    pub fn manifest(&self) -> Result<Vec<FileEntry>> {
        let Some(mut file) = self.open_file()? else {
            return Ok(Vec::new());
        };
        let before = file.metadata()?;
        let entry = entry_from(&self.name, &mut file)?;
        let after = file.metadata()?;
        if before.len() != after.len() || before.modified()? != after.modified()? || entry.size > self.max_bytes {
            return Err(protocol("save changed while it was being scanned"));
        }
        self.current()?;
        Ok(vec![entry])
    }

    pub(crate) fn prepared_read(&self, name: &str) -> Result<(FileEntry, File)> {
        self.literal(name, 0)?;
        let mut file = self.open_file()?.ok_or_else(|| protocol("approved save is absent"))?;
        let before = file.metadata()?;
        let entry = entry_from(&self.name, &mut file)?;
        let after = file.metadata()?;
        if before.len() != after.len() || before.modified()? != after.modified()? {
            return Err(protocol("save changed while being prepared"));
        }
        self.literal(name, entry.size)?;
        Ok((entry, file))
    }

    /// Stage into an exclusive file on the held parent. Require the exact
    /// digest and current directory receipt again before the atomic rename.
    pub fn receive<S: Read + Write>(&self, ch: &mut Channel<S>, entry: &FileEntry) -> Result<()> {
        self.literal(&entry.name, entry.size)?;
        self.check_leaf()?;
        let partial = format!(".{}.dtpart", self.leaf);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).follow(FollowSymlinks::No);
        let mut out = self.parent.open_with(&partial, &options)?.into_std();
        let result = (|| {
            let mut received = 0u64;
            let mut hash = Sha256::new();
            while received < entry.size {
                let bytes = ch.recv()?;
                if bytes.is_empty() || bytes.len() as u64 > entry.size - received {
                    return Err(protocol("invalid save payload length"));
                }
                received += bytes.len() as u64;
                hash.update(&bytes);
                out.write_all(&bytes)?;
            }
            if crate::hex::encode(&hash.finalize()) != entry.sha256 {
                return Err(protocol("approved save arrived damaged"));
            }
            out.set_modified(manifest::system_time(entry.mtime_ms))?;
            out.flush()?;
            out.sync_all()?;
            drop(out);
            self.current()?;
            self.check_leaf()?;
            self.parent.rename(&partial, &self.parent, &self.leaf)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = self.parent.remove_file(&partial);
        }
        result
    }

    /// Keep an append-only dated copy using directory capabilities, never
    /// overwrite or prune an older copy. Existing restore readers recognize
    /// the dated archive / base / literal layout.
    fn keep(&self, device: &str) -> Result<()> {
        let Some(mut source) = self.open_file()? else {
            return Ok(());
        };
        let expected = entry_from(&self.name, &mut source)?;
        let stamp = utc_stamp(SystemTime::now());
        let mut chosen = None;
        for i in 0..1000 {
            let name = if i == 0 { stamp.clone() } else { format!("{stamp}-{i}") };
            let staging = format!(".{name}.dtpart");
            match self.archive.symlink_metadata(&name) {
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            match self.archive.create_dir(&staging) {
                Ok(()) => {
                    chosen = Some((name, staging));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let (name, staging) = chosen.ok_or_else(|| protocol("no free dated backup directory"))?;
        let dest = self.archive.open_dir_nofollow(&staging)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).follow(FollowSymlinks::No);
        let result = (|| {
            dest.create_dir("base")?;
            let mut parent = dest.open_dir_nofollow("base")?;
            for part in &self.parts[..self.parts.len() - 1] {
                parent.create_dir(part)?;
                parent = parent.open_dir_nofollow(part)?;
            }
            let mut out = parent.open_with(&self.leaf, &options)?.into_std();
            let mut hash = Sha256::new();
            let mut total = 0u64;
            let mut buf = [0u8; 65536];
            loop {
                let n = source.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                total += n as u64;
                if total > self.max_bytes {
                    return Err(protocol("save changed before backup"));
                }
                hash.update(&buf[..n]);
                out.write_all(&buf[..n])?;
            }
            let original = source.metadata()?;
            if total != expected.size
                || original.len() != total
                || manifest::time_ms(original.modified()?) != expected.mtime_ms
                || crate::hex::encode(&hash.finalize()) != expected.sha256
            {
                return Err(protocol("save changed before backup"));
            }
            out.set_modified(original.modified()?)?;
            out.sync_all()?;
            self.current()?;
            let mut note = dest.open_with("device.txt", &options)?;
            note.write_all(device.as_bytes())?;
            note.sync_all()?;
            self.current()?;
            // Only a completed backup becomes visible to existing restore
            // readers. Refuse an occupied destination rather than replace it.
            match self.archive.symlink_metadata(&name) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(protocol("dated backup destination changed")),
            }
            self.archive.rename(&staging, &self.archive, &name)?;
            Ok(())
        })();
        // An interrupted copy stays hidden and never authorizes mutation.
        result
    }

    pub fn apply(&self, remove: &[String], backup: bool, device: &str) -> Result<usize> {
        self.current()?;
        if remove.len() > 1 || remove.iter().any(|name| name != &self.name) || (!remove.is_empty() && !self.allow_delete) {
            return Err(protocol("deletion is not in this approved save scope"));
        }
        self.check_leaf()?;
        if backup {
            self.keep(device)?;
        }
        if remove.is_empty() {
            return Ok(0);
        }
        self.current()?;
        if !self.check_leaf()? {
            return Ok(0);
        }
        self.parent.remove_file(&self.leaf)?;
        Ok(1)
    }
}
