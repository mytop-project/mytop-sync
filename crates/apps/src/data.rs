//! An app's data as it travels between devices (docs/APPS.md, "Data"): one
//! uncompressed tar with two folders,
//!
//! - `internal/`: what Android keeps in `/data/data/<package>` (databases,
//!   shared preferences, files, no_backup), without native libraries and
//!   caches;
//! - `external/`: what Android keeps in `Android/data/<package>` on shared storage.
//!
//! Only plain files and folders go in; symbolic links and anything else are
//! left out. On the way in, every name is checked to be a plain relative path
//! under one of the two folders before anything is written.

use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};

/// Top-level folders of the app's own data that do not travel: native
/// libraries (made again from the APK) and caches.
pub const LEFT_OUT: &[&str] = &["lib", "cache", "code_cache", "Android"];

/// Writes [`internal`] (the app's own data folder) and [`external`] (its
/// shared-storage folder, if it has one) into a tar at [`out`]. Answers the
/// number of files written.
pub fn export(internal: &Path, external: Option<&Path>, out: &Path) -> io::Result<u64> {
    let mut tar = tar::Builder::new(File::create(out)?);
    tar.follow_symlinks(false);
    let mut count = 0;
    if internal.is_dir() {
        count += add_tree(&mut tar, internal, internal, "internal", true)?;
    }
    if let Some(ext) = external.filter(|e| e.is_dir()) {
        count += add_tree(&mut tar, ext, ext, "external", false)?;
    }
    tar.into_inner()?.sync_all()?;
    Ok(count)
}

fn add_tree(tar: &mut tar::Builder<File>, root: &Path, dir: &Path, prefix: &str, top_filter: bool) -> io::Result<u64> {
    let mut count = 0;
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let kind = entry.file_type()?;
        let path = entry.path();
        if top_filter && dir == root && entry.file_name().to_str().is_some_and(|n| LEFT_OUT.contains(&n)) {
            continue;
        }
        let rel = path.strip_prefix(root).map_err(|_| io::Error::other("a file outside its folder"))?;
        let name = Path::new(prefix).join(rel);
        if kind.is_dir() {
            tar.append_dir(&name, &path)?;
            count += add_tree(tar, root, &path, prefix, top_filter)?;
        } else if kind.is_file() {
            tar.append_path_with_name(&path, &name)?;
            count += 1;
        }
    }
    Ok(count)
}

/// Whether [`name`] is a plain relative path inside `internal/` or `external/`,
/// answering which and the rest.
fn split(name: &Path) -> Option<(&'static str, PathBuf)> {
    let mut parts = name.components();
    let top = match parts.next()? {
        Component::Normal(t) if t == "internal" => "internal",
        Component::Normal(t) if t == "external" => "external",
        _ => return None,
    };
    let mut rest = PathBuf::new();
    for c in parts {
        match c {
            Component::Normal(p) => rest.push(p),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some((top, rest))
}

/// Unpacks a data tar into two new folders, [`internal`] and [`external`]
/// (neither may exist yet). Refuses the whole archive, writing nothing that
/// stays, if any entry is not a plain file or folder under the two names.
pub fn import(tar_path: &Path, internal: &Path, external: &Path) -> io::Result<u64> {
    for target in [internal, external] {
        if target.exists() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} is already there", target.display())));
        }
    }
    // First pass: check every name and kind.
    let mut archive = tar::Archive::new(File::open(tar_path)?);
    for entry in archive.entries()? {
        let entry = entry?;
        let kind = entry.header().entry_type();
        let path = entry.path()?;
        if split(&path).is_none() || !(kind.is_file() || kind.is_dir()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the data archive holds {} which is not app data", path.display()),
            ));
        }
    }
    let result = (|| {
        fs::create_dir_all(internal)?;
        let mut archive = tar::Archive::new(File::open(tar_path)?);
        archive.set_preserve_permissions(false);
        let mut count = 0;
        for entry in archive.entries()? {
            let mut entry = entry?;
            let (top, rest) = split(&entry.path()?).expect("checked above");
            let target = if top == "internal" { internal.join(&rest) } else { external.join(&rest) };
            if entry.header().entry_type().is_dir() {
                fs::create_dir_all(&target)?;
            } else {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                entry.unpack(&target)?;
                count += 1;
            }
        }
        Ok(count)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(internal);
        let _ = fs::remove_dir_all(external);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sync-apps-data-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn data_goes_out_without_libraries_and_caches_and_comes_back_in_place() {
        let root = temp("roundtrip");
        let app = root.join("org.example.notes_");
        fs::create_dir_all(app.join("databases")).unwrap();
        fs::create_dir_all(app.join("shared_prefs")).unwrap();
        fs::create_dir_all(app.join("lib/arm64")).unwrap();
        fs::create_dir_all(app.join("cache")).unwrap();
        fs::create_dir_all(app.join("Android/data/org.example.notes/files")).unwrap();
        fs::write(app.join("databases/notes.db"), b"rows").unwrap();
        fs::write(app.join("shared_prefs/prefs.xml"), b"<map/>").unwrap();
        fs::write(app.join("lib/arm64/libnotes.so"), b"ELF").unwrap();
        fs::write(app.join("cache/thumb"), b"x").unwrap();
        fs::write(app.join("Android/data/org.example.notes/files/export.txt"), b"hi").unwrap();
        let tar = root.join("data.tar");
        let n = export(&app, Some(&app.join("Android/data/org.example.notes")), &tar).unwrap();
        assert_eq!(n, 3, "the database, the preferences and the shared-storage file");

        let internal = root.join("new_");
        let external = internal.join("Android/data/org.example.notes");
        assert_eq!(import(&tar, &internal, &external).unwrap(), 3);
        assert_eq!(fs::read(internal.join("databases/notes.db")).unwrap(), b"rows");
        assert_eq!(fs::read(internal.join("shared_prefs/prefs.xml")).unwrap(), b"<map/>");
        assert_eq!(fs::read(external.join("files/export.txt")).unwrap(), b"hi");
        assert!(!internal.join("lib").exists());
        assert!(!internal.join("cache").exists());
    }

    #[test]
    fn an_archive_with_a_path_outside_the_two_folders_is_refused_whole() {
        let root = temp("evil");
        let tar_path = root.join("data.tar");
        {
            let mut b = tar::Builder::new(File::create(&tar_path).unwrap());
            let mut h = tar::Header::new_gnu();
            h.set_size(2);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h.clone(), "internal/ok.txt", &b"ok"[..]).unwrap();
            b.append_data(&mut h, "elsewhere/x.txt", &b"no"[..]).unwrap();
            b.finish().unwrap();
        }
        let internal = root.join("app_");
        assert!(import(&tar_path, &internal, &root.join("ext")).is_err());
        assert!(!internal.exists(), "nothing was written");
        assert!(split(Path::new("internal/../../etc")).is_none());
        assert!(split(Path::new("/internal/x")).is_none());
        assert_eq!(split(Path::new("external/a/b")), Some(("external", PathBuf::from("a/b"))));
    }
}
