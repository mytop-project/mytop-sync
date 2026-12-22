//! A device's app offers on disk (docs/APPS.md, "On disk"): those other
//! devices made to it, waiting for the person, and those it keeps for other
//! devices to fetch or has pushed to them.
//!
//! ```text
//! <root>/in/<id>/offer.json    an offer another device made (crate::Kept)
//! <root>/in/files/<id>[.part]  its files, once accepted
//! <root>/out/<id>/offer.json   an offer this device made
//! <root>/out/<id>/files/       its files, under their offer names
//! ```
//!
//! Each record is written to a temporary file and renamed into place. Every
//! method takes the store's lock, so the agent's sessions and its window can
//! share one store.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use droidtop_agent_core::apps::{is_id, AppOffer, OfferState, Outcome, PART};
use droidtop_agent_core::keys::PeerId;
use serde::{Deserialize, Serialize};

/// How many offers one device may have waiting here at once.
pub const MAX_WAITING_PER_DEVICE: usize = 20;

/// How long a finished offer's record is kept, in milliseconds: a day.
pub const KEEP_FINISHED_MS: i64 = 24 * 60 * 60 * 1000;

/// One offer, as this device keeps it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub offer: AppOffer,
    /// The other device: who made it (incoming) or who it is for (outgoing), 64 hex digits.
    pub peer: String,
    /// That device's name as this one knows it.
    pub peer_name: String,
    pub state: OfferState,
    /// When this device last changed the record, milliseconds since 1970.
    pub at_ms: i64,
}

impl Kept {
    /// The state with expiry applied at [`now_ms`]: a waiting offer past its
    /// lifetime has expired.
    pub fn state_at(&self, now_ms: i64) -> OfferState {
        if self.state == OfferState::Waiting && self.offer.expired(now_ms) {
            OfferState::Expired
        } else {
            self.state.clone()
        }
    }
}

/// Milliseconds since 1970, now.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// A device's offers on disk.
pub struct Store {
    root: PathBuf,
    lock: Mutex<()>,
}

fn hex_of(peer: &PeerId) -> String {
    peer.to_hex()
}

fn read_kept(path: &Path) -> Option<Kept> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn write_kept(dir: &Path, kept: &Kept) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let tmp = dir.join("offer.json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(kept)?)?;
    fs::rename(tmp, dir.join("offer.json"))
}

fn list(dir: &Path) -> Vec<Kept> {
    let mut out: Vec<Kept> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(is_id))
        .filter_map(|e| read_kept(&e.path().join("offer.json")))
        .collect();
    out.sort_by_key(|k| std::cmp::Reverse(k.at_ms));
    out
}

impl Store {
    /// Opens (and makes) the store at [`root`].
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Store> {
        let root = root.into();
        fs::create_dir_all(root.join("in").join("files"))?;
        fs::create_dir_all(root.join("out"))?;
        Ok(Store { root, lock: Mutex::new(()) })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn in_dir(&self, id: &str) -> PathBuf {
        self.root.join("in").join(id)
    }

    fn out_dir(&self, id: &str) -> PathBuf {
        self.root.join("out").join(id)
    }

    // Offers other devices made to this one.

    /// Keeps [`peer`]'s [`offer`] (already checked) and answers its state:
    /// waiting for the person when this device takes apps from that peer
    /// ([`accepting`]), else declined. An offer made again answers where it
    /// already stands.
    pub fn take_offer(&self, peer: &PeerId, peer_name: &str, offer: AppOffer, accepting: bool) -> Result<OfferState, String> {
        let _g = self.guard();
        let now = now_ms();
        let dir = self.in_dir(&offer.id);
        let who = hex_of(peer);
        if let Some(kept) = read_kept(&dir.join("offer.json")) {
            return if kept.peer == who && kept.offer == offer { Ok(kept.state_at(now)) } else { Err("that offer id is taken".into()) };
        }
        let waiting = list(&self.root.join("in")).iter().filter(|k| k.peer == who && k.state_at(now) == OfferState::Waiting).count();
        if waiting >= MAX_WAITING_PER_DEVICE {
            return Err("too many app offers from that device are waiting".into());
        }
        let state = if !accepting {
            OfferState::Declined
        } else if offer.expired(now) {
            OfferState::Expired
        } else {
            OfferState::Waiting
        };
        let kept = Kept { offer, peer: who, peer_name: peer_name.to_string(), state: state.clone(), at_ms: now };
        write_kept(&dir, &kept).map_err(|e| e.to_string())?;
        Ok(state)
    }

    /// Every offer made to this device, newest first, with expiry applied.
    pub fn incoming(&self) -> Vec<Kept> {
        let _g = self.guard();
        let now = now_ms();
        list(&self.root.join("in"))
            .into_iter()
            .map(|mut k| {
                k.state = k.state_at(now);
                k
            })
            .collect()
    }

    /// Offer [`id`] made to this device, by anyone.
    pub fn incoming_one(&self, id: &str) -> Option<Kept> {
        if !is_id(id) {
            return None;
        }
        let _g = self.guard();
        let mut k = read_kept(&self.in_dir(id).join("offer.json"))?;
        k.state = k.state_at(now_ms());
        Some(k)
    }

    /// Offer [`id`] as [`peer`] made it; none if it is another device's.
    pub fn incoming_from(&self, peer: &PeerId, id: &str) -> Option<Kept> {
        self.incoming_one(id).filter(|k| k.peer == hex_of(peer))
    }

    /// The person's answer to a waiting offer.
    pub fn answer(&self, id: &str, accept: bool) -> Result<Kept, String> {
        let _g = self.guard();
        if !is_id(id) {
            return Err("that is not an offer id".into());
        }
        let dir = self.in_dir(id);
        let mut kept = read_kept(&dir.join("offer.json")).ok_or("there is no such app offer")?;
        match kept.state_at(now_ms()) {
            OfferState::Waiting => {}
            OfferState::Expired => return Err("that app offer has expired".into()),
            _ => return Err("that app offer was already answered".into()),
        }
        kept.state = if accept { OfferState::Accepted } else { OfferState::Declined };
        kept.at_ms = now_ms();
        write_kept(&dir, &kept).map_err(|e| e.to_string())?;
        Ok(kept)
    }

    /// Records where offer [`id`] made to this device now stands; a final
    /// state also removes its files.
    pub fn set_incoming(&self, id: &str, state: OfferState) {
        let _g = self.guard();
        let dir = self.in_dir(id);
        if let Some(mut kept) = read_kept(&dir.join("offer.json")) {
            kept.state = state.clone();
            kept.at_ms = now_ms();
            let _ = write_kept(&dir, &kept);
            if state.is_final() {
                self.remove_files(id);
            }
        }
    }

    /// [`peer`] withdrew offer [`id`]: it and its files are forgotten.
    pub fn withdraw(&self, peer: &PeerId, id: &str) {
        if self.incoming_from(peer, id).is_some() {
            let _g = self.guard();
            let _ = fs::remove_dir_all(self.in_dir(id));
            self.remove_files(id);
        }
    }

    fn remove_files(&self, id: &str) {
        let files = self.staging();
        let _ = fs::remove_dir_all(files.join(id));
        let _ = fs::remove_dir_all(files.join(format!("{id}{PART}")));
    }

    /// The folder accepted offers' files arrive in, each in a folder named for its id.
    pub fn staging(&self) -> PathBuf {
        self.root.join("in").join("files")
    }

    // Offers this device made.

    /// A new folder to put offer [`id`]'s files in before [`keep`](Self::keep_outgoing).
    pub fn new_outgoing_files(&self, id: &str) -> io::Result<PathBuf> {
        if !is_id(id) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not an offer id"));
        }
        let files = self.out_dir(id).join("files");
        fs::create_dir_all(&files)?;
        Ok(files)
    }

    /// Records [`offer`] (its files already in [`new_outgoing_files`](Self::new_outgoing_files))
    /// as one this device makes to [`peer`], waiting for that device's person.
    pub fn keep_outgoing(&self, peer: &PeerId, peer_name: &str, offer: AppOffer) -> io::Result<()> {
        let _g = self.guard();
        let kept = Kept { offer, peer: hex_of(peer), peer_name: peer_name.to_string(), state: OfferState::Waiting, at_ms: now_ms() };
        write_kept(&self.out_dir(&kept.offer.id), &kept)
    }

    /// Every offer this device made, newest first, with expiry applied.
    pub fn outgoing(&self) -> Vec<Kept> {
        let _g = self.guard();
        let now = now_ms();
        list(&self.root.join("out"))
            .into_iter()
            .map(|mut k| {
                k.state = k.state_at(now);
                k
            })
            .collect()
    }

    /// The offers this device keeps for [`peer`] to fetch: not finished, not expired.
    pub fn outgoing_for(&self, peer: &PeerId) -> Vec<AppOffer> {
        let who = hex_of(peer);
        self.outgoing().into_iter().filter(|k| k.peer == who && !k.state.is_final()).map(|k| k.offer).collect()
    }

    /// Offer [`id`] kept for [`peer`], with the folder holding its files.
    pub fn outgoing_source(&self, peer: &PeerId, id: &str) -> Option<(AppOffer, PathBuf)> {
        if !is_id(id) {
            return None;
        }
        let _g = self.guard();
        let dir = self.out_dir(id);
        let kept = read_kept(&dir.join("offer.json"))?;
        (kept.peer == hex_of(peer) && !kept.state_at(now_ms()).is_final()).then(|| (kept.offer, dir.join("files")))
    }

    /// Records where offer [`id`] this device made now stands; a final state
    /// also removes its files.
    pub fn set_outgoing(&self, id: &str, state: OfferState) {
        let _g = self.guard();
        let dir = self.out_dir(id);
        if let Some(mut kept) = read_kept(&dir.join("offer.json")) {
            kept.state = state.clone();
            kept.at_ms = now_ms();
            let _ = write_kept(&dir, &kept);
            if state.is_final() {
                let _ = fs::remove_dir_all(dir.join("files"));
            }
        }
    }

    /// [`peer`] says how offer [`id`] it fetched ended there.
    pub fn finish_outgoing(&self, peer: &PeerId, id: &str, outcome: Outcome) {
        let ours = self.outgoing().into_iter().any(|k| k.offer.id == id && k.peer == hex_of(peer));
        if ours {
            self.set_outgoing(id, outcome.into());
        }
    }

    /// Removes finished and expired offers older than [`KEEP_FINISHED_MS`],
    /// and their files.
    pub fn prune(&self) {
        let now = now_ms();
        for (side, dir) in [("in", self.root.join("in")), ("out", self.root.join("out"))] {
            for k in {
                let _g = self.guard();
                list(&dir)
            } {
                if k.state_at(now).is_final() && now.saturating_sub(k.at_ms.max(k.offer.made_ms)) > KEEP_FINISHED_MS {
                    let _g = self.guard();
                    let _ = fs::remove_dir_all(dir.join(&k.offer.id));
                    if side == "in" {
                        self.remove_files(&k.offer.id);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use droidtop_agent_core::apps::{new_id, AppFile, BASE_APK};
    use droidtop_agent_core::keys::DeviceKey;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sync-apps-store-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn offer(made_ms: i64) -> AppOffer {
        AppOffer {
            id: new_id(),
            package: "org.example.notes".into(),
            label: "Notes".into(),
            version_name: None,
            version_code: 1,
            signers: Vec::new(),
            abis: Vec::new(),
            files: vec![AppFile { path: BASE_APK.into(), size: 1, sha256: "aa".repeat(32) }],
            with_data: false,
            made_ms,
        }
    }

    #[test]
    fn an_offer_waits_then_is_answered_once() {
        let store = Store::open(temp("answer")).unwrap();
        let peer = DeviceKey::generate().peer_id();
        let o = offer(now_ms());
        assert_eq!(store.take_offer(&peer, "Phone", o.clone(), true).unwrap(), OfferState::Waiting);
        assert_eq!(store.take_offer(&peer, "Phone", o.clone(), true).unwrap(), OfferState::Waiting, "made again: same answer");
        let other = DeviceKey::generate().peer_id();
        assert!(store.take_offer(&other, "Other", o.clone(), true).is_err(), "another device cannot reuse the id");
        assert!(store.incoming_from(&other, &o.id).is_none());
        assert_eq!(store.answer(&o.id, true).unwrap().state, OfferState::Accepted);
        assert!(store.answer(&o.id, false).is_err(), "answered once");
        assert_eq!(store.incoming_from(&peer, &o.id).unwrap().state, OfferState::Accepted);
        store.set_incoming(&o.id, OfferState::Installed);
        assert_eq!(store.incoming()[0].state, OfferState::Installed);
    }

    #[test]
    fn an_old_offer_expires_and_a_closed_device_declines() {
        let store = Store::open(temp("expire")).unwrap();
        let peer = DeviceKey::generate().peer_id();
        let old = offer(now_ms() - droidtop_agent_core::apps::OFFER_LIFETIME_MS - 1);
        assert_eq!(store.take_offer(&peer, "Phone", old.clone(), true).unwrap(), OfferState::Expired);
        assert!(store.answer(&old.id, true).is_err());
        let o = offer(now_ms());
        assert_eq!(store.take_offer(&peer, "Phone", o, false).unwrap(), OfferState::Declined);
    }

    #[test]
    fn outgoing_offers_are_kept_for_their_device_until_done() {
        let store = Store::open(temp("out")).unwrap();
        let peer = DeviceKey::generate().peer_id();
        let other = DeviceKey::generate().peer_id();
        let o = offer(now_ms());
        let files = store.new_outgoing_files(&o.id).unwrap();
        fs::write(files.join(BASE_APK), b"x").unwrap();
        store.keep_outgoing(&peer, "Handheld", o.clone()).unwrap();
        assert_eq!(store.outgoing_for(&peer), vec![o.clone()]);
        assert!(store.outgoing_for(&other).is_empty());
        assert!(store.outgoing_source(&other, &o.id).is_none());
        assert_eq!(store.outgoing_source(&peer, &o.id).unwrap().1, files);
        store.finish_outgoing(&other, &o.id, Outcome::Installed);
        assert_eq!(store.outgoing_for(&peer).len(), 1, "only the device it was for can finish it");
        store.finish_outgoing(&peer, &o.id, Outcome::Installed);
        assert!(store.outgoing_for(&peer).is_empty());
        assert!(!files.exists(), "its files are removed");
        assert_eq!(store.outgoing()[0].state, OfferState::Installed);
    }
}
