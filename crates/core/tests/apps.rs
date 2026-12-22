//! Sending an Android app between two paired devices over loopback
//! (crate::apps, mytop-project/tracker#1012 convergence step C2): the
//! receiver asks before anything travels, files resume and are checked
//! against the offer, and a file that is not the one offered never installs.
//! The "APKs" are made-up bytes; nothing is installed.

use std::collections::HashMap;
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;

use droidtop_agent_core::apps::{self, AppOffer, OfferState, Outcome, BASE_APK, DATA_TAR, PART};
use droidtop_agent_core::channel::Channel;
use droidtop_agent_core::context::{AdapterOffer, RecordChange, Records};
use droidtop_agent_core::keys::{DeviceKey, PeerId};
use droidtop_agent_core::library::Change;
use droidtop_agent_core::proto::{GameRef, Offer, Request};
use droidtop_agent_core::saves::{Roots, SaveSpec};
use droidtop_agent_core::server::{serve, Host};
use droidtop_agent_core::Result;

/// A receiving and sending device whose person's answers the test sets.
struct Device {
    staging: PathBuf,
    incoming: Mutex<HashMap<String, (OfferState, AppOffer)>>,
    installed: Mutex<Vec<(AppOffer, PathBuf)>>,
    outgoing: Mutex<Vec<(AppOffer, PathBuf)>>,
    outcomes: Mutex<Vec<(String, Outcome)>>,
    take_apps: bool,
}

impl Device {
    fn new(name: &str, take_apps: bool) -> &'static Device {
        Box::leak(Box::new(Device {
            staging: temp(name),
            incoming: Mutex::new(HashMap::new()),
            installed: Mutex::new(Vec::new()),
            outgoing: Mutex::new(Vec::new()),
            outcomes: Mutex::new(Vec::new()),
            take_apps,
        }))
    }

    fn answer(&self, id: &str, yes: bool) {
        let mut inc = self.incoming.lock().unwrap();
        let entry = inc.get_mut(id).expect("offer kept");
        entry.0 = if yes { OfferState::Accepted } else { OfferState::Declined };
    }
}

impl Host for Device {
    fn name(&self) -> String {
        "Receiver".into()
    }
    fn offers(&self, _peer: &PeerId) -> Offer {
        Offer::NONE
    }
    fn syncs_contexts(&self, _peer: &PeerId) -> bool {
        false
    }
    fn saves(&self, _game: &GameRef) -> Option<(SaveSpec, Roots)> {
        None
    }
    fn archive_dir(&self, _game: &GameRef) -> PathBuf {
        std::env::temp_dir()
    }
    fn library_pull(&self, _peer: &PeerId, since: u64) -> Result<(Vec<Change>, u64)> {
        Ok((Vec::new(), since))
    }
    fn library_push(&self, _peer: &PeerId, _changes: Vec<Change>) -> Result<()> {
        Ok(())
    }
    fn context_pull(&self, _context: &str, _offer: Option<&AdapterOffer>) -> Result<Records> {
        Ok(Records::new())
    }
    fn context_push(&self, _context: &str, _changes: Vec<RecordChange>) -> Result<Option<String>> {
        Ok(None)
    }
    fn app_offered(&self, _peer: &PeerId, offer: AppOffer) -> std::result::Result<OfferState, String> {
        let state = if self.take_apps { OfferState::Waiting } else { OfferState::Declined };
        self.incoming.lock().unwrap().insert(offer.id.clone(), (state.clone(), offer));
        Ok(state)
    }
    fn app_offer_state(&self, _peer: &PeerId, id: &str) -> Option<(OfferState, AppOffer)> {
        self.incoming.lock().unwrap().get(id).cloned()
    }
    fn app_withdrawn(&self, _peer: &PeerId, id: &str) {
        self.incoming.lock().unwrap().remove(id);
    }
    fn app_staging(&self, _peer: &PeerId) -> std::result::Result<PathBuf, String> {
        Ok(self.staging.clone())
    }
    fn app_arrived(&self, _peer: &PeerId, offer: &AppOffer, folder: &Path) -> OfferState {
        self.installed.lock().unwrap().push((offer.clone(), folder.to_path_buf()));
        self.incoming.lock().unwrap().insert(offer.id.clone(), (OfferState::Installed, offer.clone()));
        OfferState::Installed
    }
    fn apps_for(&self, _peer: &PeerId) -> Vec<AppOffer> {
        self.outgoing.lock().unwrap().iter().map(|(o, _)| o.clone()).collect()
    }
    fn app_source(&self, _peer: &PeerId, id: &str) -> Option<(AppOffer, PathBuf)> {
        self.outgoing.lock().unwrap().iter().find(|(o, _)| o.id == id).cloned()
    }
    fn app_done(&self, _peer: &PeerId, id: &str, outcome: Outcome) {
        self.outgoing.lock().unwrap().retain(|(o, _)| o.id != id);
        self.outcomes.lock().unwrap().push((id.to_string(), outcome));
    }
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sync-apps-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A made-up app in [`dir`]: a base.apk of several pieces and, with data, a data archive.
fn make_app(dir: &Path, with_data: bool) -> AppOffer {
    fs::create_dir_all(dir).unwrap();
    let apk: Vec<u8> = (0..2_300_000u32).map(|i| (i % 253) as u8).collect();
    fs::write(dir.join(BASE_APK), apk).unwrap();
    let mut files = vec![apps::describe_file(&dir.join(BASE_APK), BASE_APK).unwrap()];
    if with_data {
        fs::write(dir.join(DATA_TAR), b"pretend tar").unwrap();
        files.push(apps::describe_file(&dir.join(DATA_TAR), DATA_TAR).unwrap());
    }
    AppOffer {
        id: apps::new_id(),
        package: "org.example.notes".into(),
        label: "Notes".into(),
        version_name: Some("2.0".into()),
        version_code: 20,
        signers: vec!["ab".repeat(32)],
        abis: Vec::new(),
        files,
        with_data,
        made_ms: 1_000,
    }
}

fn session<T>(host: &'static Device, client: impl FnOnce(&mut Channel<TcpStream>) -> T) -> T {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_key = DeviceKey::generate();
    let server_id = server_key.peer_id();
    let client_key = DeviceKey::generate();
    let client_id = client_key.peer_id();
    let server = thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        let mut ch = Channel::accept(s, &server_key, |p| *p == client_id).unwrap();
        let _ = serve(&mut ch, host);
    });
    let mut ch = Channel::connect(TcpStream::connect(addr).unwrap(), &client_key, &server_id).unwrap();
    let out = client(&mut ch);
    let _ = ch.send_json(&Request::Bye);
    server.join().unwrap();
    out
}

#[test]
fn a_pushed_app_waits_for_the_person_then_arrives_whole() {
    let receiver = Device::new("push-recv", true);
    let source = temp("push-src");
    let offer = make_app(&source, true);
    session(receiver, |ch| {
        assert_eq!(apps::offer(ch, &offer).unwrap(), OfferState::Waiting);
        // Nothing travels before the person says yes.
        assert!(apps::push(ch, &offer, &source, &mut |_: u64, _: u64| {}).is_err());
        assert_eq!(apps::state(ch, &offer.id).unwrap(), OfferState::Waiting);
        receiver.answer(&offer.id, true);
        assert_eq!(apps::state(ch, &offer.id).unwrap(), OfferState::Accepted);
        let mut last = (0, 0);
        let state = apps::push(ch, &offer, &source, &mut |d: u64, t: u64| last = (d, t)).unwrap();
        assert_eq!(state, OfferState::Installed);
        assert_eq!(last, (offer.bytes(), offer.bytes()));
    });
    let installed = receiver.installed.lock().unwrap();
    assert_eq!(installed.len(), 1);
    let (got, folder) = &installed[0];
    assert_eq!(got, &offer);
    assert_eq!(folder, &receiver.staging.join(&offer.id));
    for f in &offer.files {
        assert_eq!(fs::read(folder.join(&f.path)).unwrap(), fs::read(source.join(&f.path)).unwrap(), "{}", f.path);
    }
    assert!(!receiver.staging.join(format!("{}{PART}", offer.id)).exists(), "no part folder is left");
}

#[test]
fn a_declined_offer_sends_nothing() {
    let receiver = Device::new("declined-recv", true);
    let source = temp("declined-src");
    let offer = make_app(&source, false);
    session(receiver, |ch| {
        assert_eq!(apps::offer(ch, &offer).unwrap(), OfferState::Waiting);
        receiver.answer(&offer.id, false);
        assert_eq!(apps::state(ch, &offer.id).unwrap(), OfferState::Declined);
        assert!(apps::push(ch, &offer, &source, &mut |_: u64, _: u64| {}).is_err());
    });
    assert!(receiver.installed.lock().unwrap().is_empty());
    assert!(!receiver.staging.join(format!("{}{PART}", offer.id)).exists());
}

#[test]
fn a_device_that_takes_no_apps_declines_at_once_and_a_withdrawn_offer_is_forgotten() {
    let receiver = Device::new("closed-recv", false);
    let source = temp("closed-src");
    let offer = make_app(&source, false);
    session(receiver, |ch| {
        assert_eq!(apps::offer(ch, &offer).unwrap(), OfferState::Declined);
        apps::withdraw(ch, &offer.id).unwrap();
        assert!(apps::state(ch, &offer.id).is_err(), "the offer is gone");
    });
}

#[test]
fn a_file_that_is_not_the_one_offered_never_installs_and_a_resend_resumes() {
    let receiver = Device::new("tamper-recv", true);
    let source = temp("tamper-src");
    let offer = make_app(&source, false);
    let real = fs::read(source.join(BASE_APK)).unwrap();
    // The same size, other bytes: the digest the offer named will not match.
    let mut other = real.clone();
    other[1_500_000] ^= 0xff;
    fs::write(source.join(BASE_APK), &other).unwrap();
    session(receiver, |ch| {
        apps::offer(ch, &offer).unwrap();
        receiver.answer(&offer.id, true);
        assert!(apps::push(ch, &offer, &source, &mut |_: u64, _: u64| {}).is_err());
    });
    assert!(receiver.installed.lock().unwrap().is_empty());
    assert!(!receiver.staging.join(format!("{}{PART}", offer.id)).join(BASE_APK).exists(), "the damaged file was removed");

    // The right file, half of it already there from a stopped push: only the rest travels.
    fs::write(source.join(BASE_APK), &real).unwrap();
    let part = receiver.staging.join(format!("{}{PART}", offer.id));
    fs::create_dir_all(&part).unwrap();
    fs::write(part.join(BASE_APK), &real[..1_000_000]).unwrap();
    session(receiver, |ch| {
        assert_eq!(apps::state(ch, &offer.id).unwrap(), OfferState::Accepted);
        assert_eq!(apps::push(ch, &offer, &source, &mut |_: u64, _: u64| {}).unwrap(), OfferState::Installed);
    });
    let installed = receiver.installed.lock().unwrap();
    assert_eq!(fs::read(installed[0].1.join(BASE_APK)).unwrap(), real);
}

#[test]
fn a_kept_offer_is_pulled_resumed_and_reported() {
    let sender = Device::new("pull-send", true);
    let source = temp("pull-src");
    let offer = make_app(&source, true);
    sender.outgoing.lock().unwrap().push((offer.clone(), source.clone()));
    let here = temp("pull-here");
    // An earlier pull stopped partway through the APK.
    let part = here.join(format!("{}{PART}", offer.id));
    fs::create_dir_all(&part).unwrap();
    fs::write(part.join(BASE_APK), &fs::read(source.join(BASE_APK)).unwrap()[..700_000]).unwrap();
    session(sender, |ch| {
        let kept = apps::offers(ch).unwrap();
        assert_eq!(kept, vec![offer.clone()]);
        let folder = apps::pull(ch, &kept[0], &here, &mut |_: u64, _: u64| {}).unwrap();
        assert_eq!(folder, here.join(&offer.id));
        for f in &offer.files {
            assert_eq!(fs::read(folder.join(&f.path)).unwrap(), fs::read(source.join(&f.path)).unwrap(), "{}", f.path);
        }
        apps::done(ch, &offer.id, Outcome::Installed).unwrap();
        assert!(apps::offers(ch).unwrap().is_empty(), "the sender forgets a finished offer");
    });
    assert_eq!(sender.outcomes.lock().unwrap().as_slice(), &[(offer.id.clone(), Outcome::Installed)]);
}

#[test]
fn a_pull_refuses_a_file_that_is_not_in_the_offer() {
    let sender = Device::new("pull-bad-send", true);
    let source = temp("pull-bad-src");
    let offer = make_app(&source, false);
    sender.outgoing.lock().unwrap().push((offer.clone(), source.clone()));
    let mut asked = offer.clone();
    asked.files[0].sha256 = "00".repeat(32);
    let here = temp("pull-bad-here");
    session(sender, |ch| {
        assert!(apps::pull(ch, &asked, &here, &mut |_: u64, _: u64| {}).is_err(), "digest is not the offered one");
    });
    assert!(!here.join(&offer.id).exists());
}
