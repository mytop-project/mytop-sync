//! Sending an Android app, and its data if the person chooses, from one
//! paired device to another (docs/APPS.md; mytop-project/tracker#1012,
//! section 5.7, convergence step C2: "apps follow you").
//!
//! The receiving device always asks its person before anything is sent, and
//! installs only what was offered: every file that arrives is checked against
//! the SHA-256 the offer named.
//!
//! The channel is ask-and-answer (the side that connected asks), so there are
//! two flows:
//!
//! - **Push**, when the sender connected: [`offer`] puts the offer to the
//!   other device, which asks its person; the sender polls [`state`] until it
//!   is accepted, then [`push`] sends the files and the other device installs.
//! - **Pull**, when the receiver connected (a computer sending to a handheld,
//!   which listens only while OniiDroid asks): the sender keeps the offer for
//!   that device; the receiver lists them with [`offers`], asks its person,
//!   then [`pull`]s the files and says how it went with [`done`].
//!
//! A host that answers these requests states [`FEATURE`] in its hello (through
//! `Host::extra_features`).

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::channel::Channel;
use crate::manifest;
use crate::proto::{Request, Response, CHUNK};
use crate::{error::protocol, hex, Error, Result};

/// The hello feature of a device that answers app offers.
pub const FEATURE: &str = "apps";

/// How long an offer stays open after it was made, in milliseconds: half an
/// hour.
pub const OFFER_LIFETIME_MS: i64 = 30 * 60 * 1000;

/// The name of the app's main APK in an offer.
pub const BASE_APK: &str = "base.apk";

/// The name of the app's data archive in an offer (docs/APPS.md, "Data").
pub const DATA_TAR: &str = "data.tar";

/// The suffix of a folder an offer's files are still arriving in.
pub const PART: &str = ".part";

/// One file of an offer.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AppFile {
    /// [`BASE_APK`], `split_<name>.apk` or [`DATA_TAR`].
    pub path: String,
    pub size: u64,
    /// The SHA-256 of the whole file, 64 lower-case hex digits.
    pub sha256: String,
}

/// An Android app one device offers another.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AppOffer {
    /// Made by the sender: 32 lower-case hex digits.
    pub id: String,
    /// The Android package name (`org.mozilla.firefox`).
    pub package: String,
    /// The app's name as the sending device shows it.
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_name: Option<String>,
    pub version_code: u64,
    /// The SHA-256 of each signing certificate, 64 lower-case hex digits; empty
    /// when the sender could not read them.
    #[serde(default)]
    pub signers: Vec<String>,
    /// The native ABIs the APK carries (`arm64-v8a`, `x86_64`); empty for an
    /// app with no native code.
    #[serde(default)]
    pub abis: Vec<String>,
    pub files: Vec<AppFile>,
    /// Whether the app's data comes too, as [`DATA_TAR`].
    #[serde(default)]
    pub with_data: bool,
    /// When the sender made the offer, milliseconds since 1970.
    pub made_ms: i64,
}

impl AppOffer {
    /// The size of everything the offer carries.
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// Whether the offer is past [`OFFER_LIFETIME_MS`] at [`now_ms`].
    pub fn expired(&self, now_ms: i64) -> bool {
        now_ms.saturating_sub(self.made_ms) > OFFER_LIFETIME_MS
    }

    /// Checks everything a receiving device relies on before it shows the
    /// offer: a well-formed id and package name, file names from the fixed
    /// set, one base APK, a data archive exactly when data comes, and digests
    /// that are digests.
    pub fn check(&self) -> Result<()> {
        if !is_id(&self.id) {
            return Err(protocol(format!("{:?} is not an offer id", self.id)));
        }
        if !is_package(&self.package) {
            return Err(protocol(format!("{:?} is not an Android package name", self.package)));
        }
        if self.label.trim().is_empty() || self.label.chars().count() > 200 || self.label.chars().any(char::is_control) {
            return Err(protocol("the app's name is empty, too long or has control characters"));
        }
        if let Some(v) = &self.version_name {
            if v.chars().count() > 100 || v.chars().any(char::is_control) {
                return Err(protocol("the app's version name is too long or has control characters"));
            }
        }
        if self.signers.len() > 16 || self.signers.iter().any(|s| !is_digest(s)) {
            return Err(protocol("the app's signers are not certificate digests"));
        }
        if self.abis.len() > 16 || self.abis.iter().any(|a| !is_abi(a)) {
            return Err(protocol("the app's ABIs are not ABI names"));
        }
        if self.files.is_empty() || self.files.len() > 64 {
            return Err(protocol("an offer carries between 1 and 64 files"));
        }
        let mut seen = std::collections::BTreeSet::new();
        for f in &self.files {
            if !is_file_name(&f.path) {
                return Err(protocol(format!("{:?} is not a file an app offer carries", f.path)));
            }
            if !is_digest(&f.sha256) {
                return Err(protocol(format!("{}'s digest is not a SHA-256", f.path)));
            }
            if !seen.insert(f.path.as_str()) {
                return Err(protocol(format!("{} is named twice", f.path)));
            }
        }
        if !seen.contains(BASE_APK) {
            return Err(protocol("the offer has no base.apk"));
        }
        if seen.contains(DATA_TAR) != self.with_data {
            return Err(protocol("the offer's data archive and its data flag disagree"));
        }
        Ok(())
    }

    fn file(&self, path: &str) -> Result<&AppFile> {
        self.files.iter().find(|f| f.path == path).ok_or_else(|| protocol(format!("{path} is not in the offer")))
    }
}

/// Where an offer stands on the receiving device.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum OfferState {
    /// The person has not answered yet.
    Waiting,
    /// The person said yes: the files may come.
    Accepted,
    /// The person said no, or this device does not take apps from the sender.
    Declined,
    /// Nobody answered within [`OFFER_LIFETIME_MS`].
    Expired,
    /// Every file arrived whole and the app is installed (on Android: handed
    /// to Android's installer, which asks again).
    Installed,
    /// Something went wrong; [`message`] says what, in words to show.
    Failed { message: String },
}

impl OfferState {
    /// Whether nothing more will happen to the offer.
    pub fn is_final(&self) -> bool {
        !matches!(self, OfferState::Waiting | OfferState::Accepted)
    }
}

/// How a pulled offer ended, as the receiver tells the sender.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Installed,
    Declined,
    Failed { message: String },
}

impl From<Outcome> for OfferState {
    fn from(o: Outcome) -> Self {
        match o {
            Outcome::Installed => OfferState::Installed,
            Outcome::Declined => OfferState::Declined,
            Outcome::Failed { message } => OfferState::Failed { message },
        }
    }
}

/// Whether [`id`] is an offer id: 32 lower-case hex digits.
pub fn is_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A new offer id.
pub fn new_id() -> String {
    use rand_core::{OsRng, RngCore};
    let mut b = [0u8; 16];
    OsRng.fill_bytes(&mut b);
    hex::encode(&b)
}

/// Whether [`name`] is an Android package name: at least two parts separated
/// by dots, each a letter followed by letters, digits or underscores, at
/// most 255 characters in all.
pub fn is_package(name: &str) -> bool {
    let parts: Vec<&str> = name.split('.').collect();
    name.len() <= 255
        && parts.len() >= 2
        && parts.iter().all(|p| {
            let mut chars = p.chars();
            chars.next().is_some_and(|c| c.is_ascii_alphabetic()) && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

fn is_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_abi(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Whether [`name`] is a file an offer may carry: [`BASE_APK`], [`DATA_TAR`]
/// or `split_<name>.apk` with a plain name.
pub fn is_file_name(name: &str) -> bool {
    if name == BASE_APK || name == DATA_TAR {
        return true;
    }
    name.strip_prefix("split_").and_then(|n| n.strip_suffix(".apk")).is_some_and(|n| {
        !n.is_empty()
            && n.len() <= 100
            && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
            && !n.contains("..")
    })
}

/// Describes [`path`] as the offer file [`name`]: its size and SHA-256.
pub fn describe_file(path: &Path, name: &str) -> Result<AppFile> {
    if !is_file_name(name) {
        return Err(protocol(format!("{name:?} is not a file an app offer carries")));
    }
    Ok(AppFile { path: name.to_string(), size: path.metadata()?.len(), sha256: manifest::hash_file(path)? })
}

/// How far a transfer has come, for the person to see.
pub trait Progress {
    fn progress(&mut self, done: u64, total: u64);
}

impl<F: FnMut(u64, u64)> Progress for F {
    fn progress(&mut self, done: u64, total: u64) {
        self(done, total)
    }
}

fn ask<S: Read + Write>(ch: &mut Channel<S>, request: &Request) -> Result<Response> {
    ch.send_json(request)?;
    match ch.recv_json()? {
        Response::Error { message, .. } => Err(Error::Remote(message)),
        other => Ok(other),
    }
}

fn expect_state(reply: Response) -> Result<OfferState> {
    match reply {
        Response::AppOfferState { state } => Ok(state),
        other => Err(protocol(format!("expected the offer's state, got {other:?}"))),
    }
}

// The sender's side of a push.

/// Puts [`offer`] to the device on the other end of [`ch`], which asks its
/// person and answers where the offer stands (normally
/// [`OfferState::Waiting`]).
pub fn offer<S: Read + Write>(ch: &mut Channel<S>, offer: &AppOffer) -> Result<OfferState> {
    offer.check()?;
    expect_state(ask(ch, &Request::AppOffer { offer: offer.clone() })?)
}

/// Where offer [`id`] stands on the other device.
pub fn state<S: Read + Write>(ch: &mut Channel<S>, id: &str) -> Result<OfferState> {
    expect_state(ask(ch, &Request::AppOfferState { id: id.to_string() })?)
}

/// Withdraws offer [`id`]: the other device forgets it and anything of it
/// that arrived.
pub fn withdraw<S: Read + Write>(ch: &mut Channel<S>, id: &str) -> Result<()> {
    match ask(ch, &Request::AppOfferWithdraw { id: id.to_string() })? {
        Response::Ok => Ok(()),
        other => Err(protocol(format!("expected ok, got {other:?}"))),
    }
}

/// Sends an accepted offer's files from [`source`] (a folder holding each of
/// [`offer`]'s files under its offer name), continuing where an earlier push
/// stopped, then asks the other device to install. Answers the final state.
pub fn push<S: Read + Write>(ch: &mut Channel<S>, offer: &AppOffer, source: &Path, progress: &mut dyn Progress) -> Result<OfferState> {
    let have = match ask(ch, &Request::AppPutStart { id: offer.id.clone() })? {
        Response::AppPutHave { have } if have.len() == offer.files.len() => have,
        Response::AppPutHave { .. } => return Err(protocol("the other device answered for a different set of files")),
        other => return Err(protocol(format!("expected what the other device has, got {other:?}"))),
    };
    let total = offer.bytes();
    let mut done = 0u64;
    for (f, held) in offer.files.iter().zip(have) {
        if held == f.size {
            done += f.size;
            progress.progress(done, total);
            continue;
        }
        let offset = held.min(f.size);
        ch.send_json(&Request::AppFilePut { id: offer.id.clone(), path: f.path.clone() })?;
        let before = done;
        send_file(ch, &source.join(&f.path), &f.path, offset, &mut |n| {
            done += n;
            progress.progress(before + offset + (done - before), total);
        })?;
        match ch.recv_json()? {
            Response::Ok => {}
            Response::Error { message, .. } => return Err(Error::Remote(message)),
            other => return Err(protocol(format!("expected ok, got {other:?}"))),
        }
        done = before + f.size;
        progress.progress(done, total);
    }
    expect_state(ask(ch, &Request::AppPutFinish { id: offer.id.clone() })?)
}

// The receiver's side of a pull.

/// The offers the device on the other end of [`ch`] keeps for this one.
pub fn offers<S: Read + Write>(ch: &mut Channel<S>) -> Result<Vec<AppOffer>> {
    match ask(ch, &Request::AppOffers)? {
        Response::AppOffers { offers } => Ok(offers),
        other => Err(protocol(format!("expected app offers, got {other:?}"))),
    }
}

/// Fetches [`offer`]'s files into `<parent>/<id>`, continuing from what an
/// earlier pull left in `<parent>/<id>.part`, each checked against the offer.
/// Answers the folder they are in.
pub fn pull<S: Read + Write>(ch: &mut Channel<S>, offer: &AppOffer, parent: &Path, progress: &mut dyn Progress) -> Result<PathBuf> {
    offer.check()?;
    let target = parent.join(&offer.id);
    if target.is_dir() && offer.files.iter().all(|f| whole(&target.join(&f.path), f)) {
        return Ok(target);
    }
    let part = parent.join(format!("{}{PART}", offer.id));
    fs::create_dir_all(&part)?;
    let total = offer.bytes();
    let mut done = 0u64;
    for f in &offer.files {
        let path = part.join(&f.path);
        if whole(&path, f) {
            done += f.size;
            progress.progress(done, total);
            continue;
        }
        let offset = path.metadata().map(|m| m.len()).unwrap_or(0).min(f.size.saturating_sub(1));
        done += offset;
        ch.send_json(&Request::AppFileGet { id: offer.id.clone(), path: f.path.clone(), offset })?;
        receive_into(ch, &path, f, &mut |n| {
            done += n;
            progress.progress(done, total);
        })?;
    }
    if target.exists() {
        fs::remove_dir_all(&target)?;
    }
    fs::rename(&part, &target)?;
    Ok(target)
}

/// Tells the device that kept offer [`id`] how it ended here; it then forgets it.
pub fn done<S: Read + Write>(ch: &mut Channel<S>, id: &str, outcome: Outcome) -> Result<()> {
    match ask(ch, &Request::AppOfferDone { id: id.to_string(), outcome })? {
        Response::Ok => Ok(()),
        other => Err(protocol(format!("expected ok, got {other:?}"))),
    }
}

// Moving one file.

/// Whether [`path`] already holds [`want`] whole: the right size and digest.
pub fn whole(path: &Path, want: &AppFile) -> bool {
    path.metadata().is_ok_and(|m| m.is_file() && m.len() == want.size) && manifest::hash_file(path).is_ok_and(|d| d == want.sha256)
}

/// Sends the file at [`full`] as the offer file [`name`] from [`offset`]: the
/// header, the rest of the file in pieces, an empty message, then the whole
/// file's digest.
pub fn send_file<S: Read + Write>(ch: &mut Channel<S>, full: &Path, name: &str, offset: u64, progress: &mut dyn FnMut(u64)) -> Result<()> {
    if !is_file_name(name) {
        return Err(protocol(format!("{name:?} is not a file an app offer carries")));
    }
    let size = full.metadata()?.len();
    let offset = offset.min(size);
    let mut file = File::open(full)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    // The part the other side holds is hashed too, so the digest covers the whole file.
    let mut left = offset;
    while left > 0 {
        let n = file.read(&mut buf[..(left as usize).min(CHUNK)])?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        left -= n as u64;
    }
    ch.send_json(&Response::AppFile { path: name.to_string(), size, offset })?;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        ch.send(&buf[..n])?;
        progress(n as u64);
    }
    ch.send(&[])?;
    ch.send_json(&Response::Digest { sha256: hex::encode(&hasher.finalize()) })
}

/// Receives one file into [`target`], continuing from what it holds, and
/// checks the whole file against the digest that follows and the one the
/// offer named. A damaged file is removed, so the next try starts over.
pub fn receive_into<S: Read + Write>(ch: &mut Channel<S>, target: &Path, want: &AppFile, progress: &mut dyn FnMut(u64)) -> Result<()> {
    let (size, offset) = match ch.recv_json()? {
        Response::AppFile { path, size, offset } if path == want.path => (size, offset),
        Response::Error { message, .. } => return Err(Error::Remote(message)),
        other => return Err(protocol(format!("expected {}, got {other:?}", want.path))),
    };
    if size != want.size {
        // The pieces and the digest still follow; read them before refusing.
        drain(ch)?;
        return Err(protocol(format!("{} is not the size the offer named", want.path)));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).truncate(false).write(true).read(true).open(target)?;
    let held = file.metadata()?.len();
    if offset > held {
        drop(file);
        drain(ch)?;
        return Err(protocol(format!("{} was sent from past what is here", want.path)));
    }
    file.set_len(offset)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut got = offset;
    loop {
        let chunk = ch.recv()?;
        if chunk.is_empty() {
            break;
        }
        got += chunk.len() as u64;
        if got > size {
            drop(file);
            let _ = fs::remove_file(target);
            drain_digest(ch)?;
            return Err(protocol(format!("{} was longer than it said", want.path)));
        }
        file.write_all(&chunk)?;
        progress(chunk.len() as u64);
    }
    file.flush()?;
    drop(file);
    let sha256 = match ch.recv_json()? {
        Response::Digest { sha256 } => sha256,
        other => return Err(protocol(format!("expected a digest, got {other:?}"))),
    };
    let actual = manifest::hash_file(target)?;
    if got != size || actual != sha256 || actual != want.sha256 {
        let _ = fs::remove_file(target);
        return Err(protocol(format!("{} arrived damaged or is not the file that was offered", want.path)));
    }
    Ok(())
}

/// Reads and drops a whole file being sent (its header, pieces, the empty
/// message and the digest), for a server that refuses it.
pub fn skip_file<S: Read + Write>(ch: &mut Channel<S>) -> Result<()> {
    match ch.recv_json::<Response>()? {
        Response::AppFile { .. } => drain(ch),
        other => Err(protocol(format!("expected a file, got {other:?}"))),
    }
}

/// Reads and drops the rest of a file being sent: its pieces, the empty
/// message and the digest.
fn drain<S: Read + Write>(ch: &mut Channel<S>) -> Result<()> {
    while !ch.recv()?.is_empty() {}
    drain_digest(ch)
}

fn drain_digest<S: Read + Write>(ch: &mut Channel<S>) -> Result<()> {
    match ch.recv_json::<Response>()? {
        Response::Digest { .. } => Ok(()),
        other => Err(protocol(format!("expected a digest, got {other:?}"))),
    }
}

/// The receiving side of a push, held by the server for one session: the
/// accepted offer and the folder its files arrive in.
pub struct Incoming {
    pub peer: crate::keys::PeerId,
    pub offer: AppOffer,
    pub part: PathBuf,
    pub target: PathBuf,
}

impl Incoming {
    /// Starts (or continues) receiving [`offer`] into `<parent>/<id>.part`.
    /// Answers, per file, how much is already here: its size when it is
    /// whole, else the bytes it holds (never all of an unchecked file).
    pub fn start(peer: crate::keys::PeerId, offer: AppOffer, parent: &Path) -> Result<(Incoming, Vec<u64>)> {
        offer.check()?;
        let part = parent.join(format!("{}{PART}", offer.id));
        let target = parent.join(&offer.id);
        fs::create_dir_all(&part)?;
        let have = offer
            .files
            .iter()
            .map(|f| {
                let p = part.join(&f.path);
                if whole(&p, f) {
                    f.size
                } else {
                    p.metadata().map(|m| m.len().min(f.size.saturating_sub(1))).unwrap_or(0)
                }
            })
            .collect();
        Ok((Incoming { peer, offer, part, target }, have))
    }

    /// Receives one file of the offer.
    pub fn receive<S: Read + Write>(&self, ch: &mut Channel<S>, path: &str) -> Result<()> {
        let want = self.offer.file(path)?.clone();
        receive_into(ch, &self.part.join(path), &want, &mut |_| {})
    }

    /// Moves the files into `<parent>/<id>` once every one is whole, and
    /// answers that folder.
    pub fn finish(self) -> Result<(AppOffer, PathBuf)> {
        if let Some(missing) = self.offer.files.iter().find(|f| !whole(&self.part.join(&f.path), f)) {
            return Err(protocol(format!("{} has not arrived yet", missing.path)));
        }
        if self.target.exists() {
            fs::remove_dir_all(&self.target)?;
        }
        fs::rename(&self.part, &self.target)?;
        Ok((self.offer, self.target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer() -> AppOffer {
        AppOffer {
            id: "0123456789abcdef0123456789abcdef".into(),
            package: "org.example.notes".into(),
            label: "Notes".into(),
            version_name: Some("1.2".into()),
            version_code: 12,
            signers: vec!["ab".repeat(32)],
            abis: vec!["arm64-v8a".into()],
            files: vec![AppFile { path: BASE_APK.into(), size: 3, sha256: "cd".repeat(32) }],
            with_data: false,
            made_ms: 1_000,
        }
    }

    #[test]
    fn a_well_formed_offer_passes_and_bad_ones_do_not() {
        assert!(offer().check().is_ok());
        let mut o = offer();
        o.id = "XYZ".into();
        assert!(o.check().is_err());
        let mut o = offer();
        o.package = "notes".into();
        assert!(o.check().is_err());
        let mut o = offer();
        o.files[0].path = "../base.apk".into();
        assert!(o.check().is_err());
        let mut o = offer();
        o.with_data = true;
        assert!(o.check().is_err(), "data flag without data.tar");
        let mut o = offer();
        o.files.push(AppFile { path: DATA_TAR.into(), size: 1, sha256: "ef".repeat(32) });
        assert!(o.check().is_err(), "data.tar without the data flag");
        o.with_data = true;
        assert!(o.check().is_ok());
        let mut o = offer();
        o.files[0].path = "split_config.arm64_v8a.apk".into();
        assert!(o.check().is_err(), "no base.apk");
    }

    #[test]
    fn names_ids_and_packages() {
        assert!(is_package("org.mozilla.firefox"));
        assert!(is_package("a.b_c.D9"));
        assert!(!is_package("org..firefox"));
        assert!(!is_package("9org.x"));
        assert!(!is_package("org/x.y"));
        assert!(is_file_name("split_config.xxhdpi.apk"));
        assert!(!is_file_name("split_.apk"));
        assert!(!is_file_name("split_../x.apk"));
        assert!(!is_file_name("other.apk"));
        assert!(is_id(&new_id()));
        assert_ne!(new_id(), new_id());
    }

    #[test]
    fn an_offer_expires_after_half_an_hour() {
        let o = offer();
        assert!(!o.expired(o.made_ms + OFFER_LIFETIME_MS));
        assert!(o.expired(o.made_ms + OFFER_LIFETIME_MS + 1));
    }

    #[test]
    fn states_and_outcomes_have_a_fixed_shape() {
        assert_eq!(serde_json::to_string(&OfferState::Waiting).unwrap(), r#"{"state":"waiting"}"#);
        assert_eq!(serde_json::to_string(&OfferState::Failed { message: "no".into() }).unwrap(), r#"{"state":"failed","message":"no"}"#);
        assert_eq!(serde_json::to_string(&Outcome::Installed).unwrap(), r#"{"outcome":"installed"}"#);
        let ask = Request::AppOfferState { id: offer().id };
        assert_eq!(serde_json::to_string(&ask).unwrap(), r#"{"t":"app_offer_state","id":"0123456789abcdef0123456789abcdef"}"#);
        let reply = Response::AppOfferState { state: OfferState::Accepted };
        assert_eq!(serde_json::to_string(&reply).unwrap(), r#"{"t":"app_offer_state","state":{"state":"accepted"}}"#);
        assert!(OfferState::Installed.is_final());
        assert!(!OfferState::Accepted.is_final());
    }
}
