//! Android apps run by ATL (Android Translation Layer) on Lavender and Lilac:
//! reading an installed app to send it, and installing a received one
//! (docs/APPS.md, "ATL"; layout from the ATL fork's `doc/PackageState.md`).
//!
//! ```text
//! <base>/_installed_apks_/<package>.apk   the installed APK
//! <base>/<package>_/                      its data (/data/data/<package> and shared storage)
//! ```
//!
//! `<base>` is `$ANDROID_APP_DATA_DIR`, else `~/.local/share/android_translation_layer`.
//! Installing runs ATL's own `--install`, which makes the menu entry. This
//! module stands in for the Android apps installer service of
//! mytop-project/tracker#1011 until that service exists; then it calls the service.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use droidtop_agent_core::apps::{self, AppOffer, BASE_APK, DATA_TAR};

use crate::apk;

/// One app ATL has installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledApp {
    pub package: String,
    /// Its name from its menu entry, else its package name.
    pub label: String,
    pub version_code: u64,
    pub version_name: Option<String>,
    pub signers: Vec<String>,
    pub abis: Vec<String>,
    pub apk: PathBuf,
    pub apk_bytes: u64,
}

/// What an install did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub package: String,
    /// Where the app's earlier data was moved when data came with it; kept
    /// until the person removes it.
    pub previous_data: Option<PathBuf>,
}

/// ATL on this computer.
#[derive(Debug, Clone)]
pub struct Atl {
    /// The data base.
    pub base: PathBuf,
    /// The program: `android-translation-layer` on the PATH unless set.
    pub program: PathBuf,
    /// Where menu entries are (for an app's name): `~/.local/share/applications`.
    pub applications: PathBuf,
}

/// The ABIs a process on this computer can load: ATL extracts only its own
/// architecture's libraries (`lib/<NATIVE_ARCH>/`).
pub fn runnable_abis() -> &'static [&'static str] {
    match std::env::consts::ARCH {
        "x86_64" => &["x86_64"],
        "aarch64" => &["arm64-v8a"],
        "x86" => &["x86"],
        "arm" => &["armeabi-v7a", "armeabi"],
        _ => &[],
    }
}

/// Whether an app carrying [`abis`] can run here: one with no native code
/// runs anywhere.
pub fn runs_here(abis: &[String]) -> bool {
    abis.is_empty() || abis.iter().any(|a| runnable_abis().contains(&a.as_str()))
}

/// Whether two sets of signer digests are the same signer: none when either
/// is unknown.
pub fn same_signer(a: &[String], b: &[String]) -> Option<bool> {
    if a.is_empty() || b.is_empty() {
        return None;
    }
    let (mut a, mut b) = (a.to_vec(), b.to_vec());
    a.sort();
    b.sort();
    Some(a == b)
}

impl Atl {
    /// ATL as the person's session has it.
    pub fn from_env() -> Atl {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"));
        let base = std::env::var_os("ANDROID_APP_DATA_DIR").map(PathBuf::from).unwrap_or_else(|| data.join("android_translation_layer"));
        Atl { base, program: PathBuf::from("android-translation-layer"), applications: data.join("applications") }
    }

    fn apks(&self) -> PathBuf {
        self.base.join("_installed_apks_")
    }

    /// The app's own data folder.
    pub fn data_dir(&self, package: &str) -> PathBuf {
        self.base.join(format!("{package}_"))
    }

    /// Its shared-storage folder (inside the data folder: ATL makes one
    /// folder both `/data/data/<package>` and shared storage).
    pub fn external_dir(&self, package: &str) -> PathBuf {
        self.data_dir(package).join("Android").join("data").join(package)
    }

    /// The name in [`package`]'s menu entry, if ATL made one.
    pub fn label(&self, package: &str) -> Option<String> {
        let wanted = format!("{package}.desktop");
        let entry = fs::read_dir(&self.applications).ok()?.flatten().find(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name == wanted || name.ends_with(&format!(".{wanted}"))
        })?;
        let text = fs::read_to_string(entry.path()).ok()?;
        text.lines().find_map(|l| l.strip_prefix("Name=")).map(|n| n.trim().to_string()).filter(|n| !n.is_empty())
    }

    /// Every app ATL has installed, by name.
    pub fn installed(&self) -> Vec<InstalledApp> {
        let mut out: Vec<InstalledApp> = fs::read_dir(self.apks())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let package = name.strip_suffix(".apk")?.to_string();
                apps::is_package(&package).then(|| self.app(&package)).flatten()
            })
            .collect();
        out.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));
        out
    }

    /// One installed app.
    pub fn app(&self, package: &str) -> Option<InstalledApp> {
        if !apps::is_package(package) {
            return None;
        }
        let path = self.apks().join(format!("{package}.apk"));
        let meta = fs::symlink_metadata(&path).ok().filter(|m| m.is_file())?;
        let info = apk::read(&path).ok();
        let (version_code, version_name, signers, abis) = match info {
            Some(i) => (i.version_code, i.version_name, i.signers, i.abis),
            None => (0, None, Vec::new(), Vec::new()),
        };
        Some(InstalledApp {
            package: package.to_string(),
            label: self.label(package).unwrap_or_else(|| package.to_string()),
            version_code,
            version_name,
            signers,
            abis,
            apk: path,
            apk_bytes: meta.len(),
        })
    }

    /// Makes an offer of [`package`] in [`folder`] (new and empty): its APK
    /// as `base.apk` and, [`with_data`], its data as `data.tar`.
    pub fn make_offer(&self, package: &str, with_data: bool, folder: &Path, made_ms: i64) -> Result<AppOffer, String> {
        let app = self.app(package).ok_or_else(|| format!("{package} is not installed here"))?;
        if with_data && crate::running(package) {
            return Err(format!("Close {} first, so its data is not changing while it is copied.", app.label));
        }
        fs::create_dir_all(folder).map_err(|e| e.to_string())?;
        let base = folder.join(BASE_APK);
        if fs::hard_link(&app.apk, &base).is_err() {
            fs::copy(&app.apk, &base).map_err(|e| format!("could not copy {}: {e}", app.label))?;
        }
        let mut files = vec![apps::describe_file(&base, BASE_APK).map_err(|e| e.to_string())?];
        if with_data {
            let tar = folder.join(DATA_TAR);
            let external = self.external_dir(package);
            crate::data::export(&self.data_dir(package), Some(&external), &tar)
                .map_err(|e| format!("could not copy {}'s data: {e}", app.label))?;
            files.push(apps::describe_file(&tar, DATA_TAR).map_err(|e| e.to_string())?);
        }
        Ok(AppOffer {
            id: folder.file_name().and_then(|n| n.to_str()).filter(|n| apps::is_id(n)).map(str::to_string).unwrap_or_else(apps::new_id),
            package: app.package,
            label: app.label,
            version_name: app.version_name,
            version_code: app.version_code,
            signers: app.signers,
            abis: app.abis,
            files,
            with_data,
            made_ms,
        })
    }

    /// Why this computer cannot take [`offer`], in words to show; none when it can.
    pub fn refusal(&self, offer: &AppOffer) -> Option<String> {
        if !runs_here(&offer.abis) {
            return Some(format!("{} needs {}, which this device cannot run yet.", offer.label, offer.abis.join(" or ")));
        }
        let installed = self.app(&offer.package)?;
        if same_signer(&installed.signers, &offer.signers) == Some(false) {
            return Some(format!(
                "{} here was signed by someone else. The two cannot replace each other; uninstall the one here first.",
                installed.label
            ));
        }
        if offer.version_code < installed.version_code {
            return Some(format!(
                "{} here is newer ({}) than the one offered ({}).",
                installed.label,
                installed.version_name.as_deref().unwrap_or("?"),
                offer.version_name.as_deref().unwrap_or("?")
            ));
        }
        None
    }

    /// Installs an accepted offer whose files are whole in [`folder`]:
    /// checks the APK is the app offered, installs it with ATL, then puts its
    /// data in place when data came (the earlier data is moved aside, not deleted).
    pub fn install(&self, offer: &AppOffer, folder: &Path) -> Result<Installed, String> {
        let base = folder.join(BASE_APK);
        let info = apk::read(&base).map_err(|e| format!("{} could not be read: {e}", offer.label))?;
        if info.package != offer.package || info.version_code != offer.version_code {
            return Err(format!("The file is not the {} that was offered.", offer.label));
        }
        if same_signer(&info.signers, &offer.signers) == Some(false) {
            return Err(format!("{}'s signer is not the one that was offered.", offer.label));
        }
        let checked = AppOffer { signers: info.signers.clone(), abis: info.abis.clone(), ..offer.clone() };
        if let Some(why) = self.refusal(&checked) {
            return Err(why);
        }
        if offer.with_data && crate::running(&offer.package) {
            return Err(format!("Close {} first, so its data can be replaced.", offer.label));
        }
        // ATL names an install by the manifest's package, but give it the file under that name too.
        let named = folder.join(format!("{}.apk", offer.package));
        let _ = fs::remove_file(&named);
        if fs::hard_link(&base, &named).is_err() {
            fs::copy(&base, &named).map_err(|e| e.to_string())?;
        }
        let output = Command::new(&self.program)
            .arg("--install")
            .arg(&named)
            .env("ANDROID_APP_DATA_DIR", &self.base)
            .output()
            .map_err(|e| format!("ATL could not be started ({e}). Is onii-atl installed?"))?;
        let _ = fs::remove_file(&named);
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no message").trim().to_string();
            return Err(format!("ATL could not install {}: {last}", offer.label));
        }
        if !self.apks().join(format!("{}.apk", offer.package)).is_file() {
            return Err(format!("ATL finished, but {} is not among its installed apps.", offer.label));
        }
        let previous_data = if offer.with_data { self.put_data(&offer.package, &folder.join(DATA_TAR))? } else { None };
        Ok(Installed { package: offer.package.clone(), previous_data })
    }

    /// Replaces [`package`]'s data with the archive at [`tar`], moving the
    /// current data aside as `<package>_.before-<time>`.
    fn put_data(&self, package: &str, tar: &Path) -> Result<Option<PathBuf>, String> {
        let dir = self.data_dir(package);
        let incoming = self.base.join(format!("{package}_.incoming"));
        let _ = fs::remove_dir_all(&incoming);
        let external = incoming.join("Android").join("data").join(package);
        crate::data::import(tar, &incoming, &external)
            .map_err(|e| format!("The app was installed, but its data could not be unpacked: {e}"))?;
        let previous = if dir.exists() {
            let aside = self.base.join(format!("{package}_.before-{}", crate::store::now_ms()));
            fs::rename(&dir, &aside).map_err(|e| format!("The app was installed, but its data could not be replaced: {e}"))?;
            Some(aside)
        } else {
            None
        };
        if let Err(e) = fs::rename(&incoming, &dir) {
            if let Some(aside) = &previous {
                let _ = fs::rename(aside, &dir);
            }
            return Err(format!("The app was installed, but its data could not be put in place: {e}"));
        }
        Ok(previous)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sync-apps-atl-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A zip holding a binary manifest and, if given, a native library.
    fn make_apk(path: &Path, package: &str, code: u32, lib_abi: Option<&str>) {
        let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("AndroidManifest.xml", opts).unwrap();
        zip.write_all(&crate::apk::tests::tiny_manifest(package, code, "1.0")).unwrap();
        if let Some(abi) = lib_abi {
            zip.start_file(format!("lib/{abi}/libx.so"), opts).unwrap();
            zip.write_all(b"ELF").unwrap();
        }
        zip.finish().unwrap();
    }

    fn atl(root: &Path) -> Atl {
        Atl { base: root.join("atl"), program: root.join("no-such-program"), applications: root.join("applications") }
    }

    #[test]
    fn an_installed_app_is_listed_with_its_menu_name_and_offered_with_its_data() {
        let root = temp("list");
        let a = atl(&root);
        fs::create_dir_all(a.apks()).unwrap();
        make_apk(&a.apks().join("org.example.notes.apk"), "org.example.notes", 7, None);
        fs::write(a.apks().join("not a package.apk"), b"x").unwrap();
        fs::create_dir_all(&a.applications).unwrap();
        fs::write(a.applications.join("org.example.notes.desktop"), "[Desktop Entry]\nName=Notes\n").unwrap();
        fs::create_dir_all(a.data_dir("org.example.notes").join("databases")).unwrap();
        fs::write(a.data_dir("org.example.notes").join("databases/n.db"), b"rows").unwrap();

        let listed = a.installed();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].label, "Notes");
        assert_eq!(listed[0].version_code, 7);

        let folder = root.join("out").join(apps::new_id());
        let offer = a.make_offer("org.example.notes", true, &folder, 5).unwrap();
        assert!(offer.check().is_ok());
        assert_eq!(offer.id, folder.file_name().unwrap().to_str().unwrap());
        assert_eq!(offer.label, "Notes");
        assert!(offer.with_data && folder.join(DATA_TAR).is_file());
        assert!(a.make_offer("org.example.gone", false, &root.join("x"), 5).is_err());
    }

    #[test]
    fn an_offer_that_cannot_run_or_would_go_back_a_version_is_refused() {
        let root = temp("refuse");
        let a = atl(&root);
        fs::create_dir_all(a.apks()).unwrap();
        make_apk(&a.apks().join("org.example.notes.apk"), "org.example.notes", 9, None);
        let mut offer = AppOffer {
            id: apps::new_id(),
            package: "org.example.notes".into(),
            label: "Notes".into(),
            version_name: Some("0.8".into()),
            version_code: 8,
            signers: Vec::new(),
            abis: Vec::new(),
            files: Vec::new(),
            with_data: false,
            made_ms: 0,
        };
        assert!(a.refusal(&offer).unwrap().contains("newer"));
        offer.version_code = 10;
        assert_eq!(a.refusal(&offer), None);
        offer.abis = vec!["mips".into()];
        assert!(a.refusal(&offer).unwrap().contains("cannot run"));
        assert_eq!(same_signer(&["a".into()], &[]), None);
        assert_eq!(same_signer(&["a".into(), "b".into()], &["b".into(), "a".into()]), Some(true));
        assert_eq!(same_signer(&["a".into()], &["c".into()]), Some(false));
    }

    #[cfg(unix)]
    #[test]
    fn a_received_app_is_installed_by_atl_and_its_data_replaces_the_old_with_the_old_kept() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp("install");
        let mut a = atl(&root);
        // A stand-in for ATL's --install: copies the APK to _installed_apks_ as ATL does.
        let fake = root.join("fake-atl");
        fs::write(&fake, "#!/bin/sh\n[ \"$1\" = --install ] || exit 2\nmkdir -p \"$ANDROID_APP_DATA_DIR/_installed_apks_\"\ncp \"$2\" \"$ANDROID_APP_DATA_DIR/_installed_apks_/$(basename \"$2\")\"\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        a.program = fake;

        // The sending side: an app with data.
        let sender = atl(&root.join("sender"));
        fs::create_dir_all(sender.apks()).unwrap();
        make_apk(&sender.apks().join("org.example.notes.apk"), "org.example.notes", 3, None);
        fs::create_dir_all(sender.data_dir("org.example.notes").join("files")).unwrap();
        fs::write(sender.data_dir("org.example.notes").join("files/note.txt"), b"from the phone").unwrap();
        let folder = root.join("staging").join(apps::new_id());
        let offer = sender.make_offer("org.example.notes", true, &folder, 0).unwrap();

        // The receiving side already has older data.
        fs::create_dir_all(a.data_dir("org.example.notes")).unwrap();
        fs::write(a.data_dir("org.example.notes").join("old.txt"), b"old").unwrap();

        let done = a.install(&offer, &folder).unwrap();
        assert!(a.apks().join("org.example.notes.apk").is_file());
        assert_eq!(fs::read(a.data_dir("org.example.notes").join("files/note.txt")).unwrap(), b"from the phone");
        let previous = done.previous_data.expect("old data kept");
        assert_eq!(fs::read(previous.join("old.txt")).unwrap(), b"old");

        // A file that is not the app offered is refused.
        let mut wrong = offer.clone();
        wrong.package = "org.example.other".into();
        assert!(a.install(&wrong, &folder).is_err());
    }
}
