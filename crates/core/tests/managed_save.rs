#![cfg(unix)]

use droidtop_agent_core::channel::Channel;
use droidtop_agent_core::context::{AdapterOffer, RecordChange, Records};
use droidtop_agent_core::keys::{DeviceKey, PeerId};
use droidtop_agent_core::library::Change;
use droidtop_agent_core::managed_save::{DirectoryIdentity, ManagedSaveFile};
use droidtop_agent_core::proto::{GameRef, Offer, Request, Response};
use droidtop_agent_core::saves::{Roots, SaveSpec};
use droidtop_agent_core::savesync::{archived, copy_files, entry_for, send_contents};
use droidtop_agent_core::server::{serve, Host};
use droidtop_agent_core::{Error, Result, PROTOCOL_VERSION};
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

struct Fixture {
    dir: PathBuf,
    root: PathBuf,
    archive: PathBuf,
    file: PathBuf,
    game: GameRef,
}
impl Fixture {
    fn new(existing: bool) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        // The OS's temporary parent may itself have a symlink (macOS /var).
        // Keep the approved root canonical without following links inside it.
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "managed-save-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let root = dir.join("root");
        let archive = dir.join("archive");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&archive).unwrap();
        let file = root.join("slot.sav");
        if existing {
            fs::write(&file, b"old").unwrap();
        }
        fs::write(root.join("sibling.sav"), b"private").unwrap();
        Self { dir, root, archive, file, game: GameRef { key: "rom:fixture".into(), title: "Fixture".into() } }
    }
    fn scope(&self) -> ManagedSaveFile {
        let root = DirectoryIdentity::existing(&self.root).unwrap();
        ManagedSaveFile::open(
            self.root.clone(),
            root,
            root,
            "<base>/slot.sav".into(),
            65536,
            self.archive.clone(),
            DirectoryIdentity::existing(&self.archive).unwrap(),
            false,
        )
        .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct Desk {
    scope: ManagedSaveFile,
    peer: PeerId,
    game: GameRef,
}
impl Host for Desk {
    fn name(&self) -> String {
        "Fixture".into()
    }
    fn offers(&self, peer: &PeerId) -> Offer {
        Offer { library: false, saves: peer == &self.peer }
    }
    fn syncs_contexts(&self, _: &PeerId) -> bool {
        false
    }
    fn saves(&self, _: &GameRef) -> Option<(SaveSpec, Roots)> {
        panic!("managed request reached legacy")
    }
    fn archive_dir(&self, _: &GameRef) -> PathBuf {
        panic!("managed request reached legacy archive")
    }
    fn managed_save(&self, peer: &PeerId, game: &GameRef) -> Option<Result<&ManagedSaveFile>> {
        Some(if peer == &self.peer && game.key == self.game.key { Ok(&self.scope) } else { Err(Error::Protocol("scope refused".into())) })
    }
    fn library_pull(&self, _: &PeerId, _: u64) -> Result<(Vec<Change>, u64)> {
        unreachable!()
    }
    fn library_push(&self, _: &PeerId, _: Vec<Change>) -> Result<()> {
        unreachable!()
    }
    fn context_pull(&self, _: &str, _: Option<&AdapterOffer>) -> Result<Records> {
        unreachable!()
    }
    fn context_push(&self, _: &str, _: Vec<RecordChange>) -> Result<Option<String>> {
        unreachable!()
    }
}
fn session(f: &Fixture, managed: bool, allowed: bool, run: impl FnOnce(&mut Channel<TcpStream>)) {
    let server_key = DeviceKey::generate();
    let client = DeviceKey::generate();
    let id = server_key.peer_id();
    let client_id = client.peer_id();
    let host = Desk { scope: f.scope(), game: f.game.clone(), peer: if allowed { client_id } else { DeviceKey::generate().peer_id() } };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let task = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut ch = Channel::accept(stream, &server_key, |p| *p == client_id).unwrap();
        let _ = serve(&mut ch, &host);
    });
    let mut ch = Channel::connect(TcpStream::connect(address).unwrap(), &client, &id).unwrap();
    let features = if managed { vec!["managed_exact_save_v1".into()] } else { vec![] };
    assert!(matches!(
        ask(&mut ch, Request::Hello { name: "Fixture".into(), version: PROTOCOL_VERSION, features, disco: None }),
        Response::Hello { .. }
    ));
    run(&mut ch);
    let _ = ch.send_json(&Request::Bye);
    drop(ch);
    task.join().unwrap();
}
fn ask(ch: &mut Channel<TcpStream>, r: Request) -> Response {
    ch.send_json(&r).unwrap();
    ch.recv_json().unwrap()
}

#[test]
fn exact_literal_absent_file_can_be_received_without_sibling_or_case_alias() {
    let f = Fixture::new(false);
    let incoming = f.dir.join("incoming");
    fs::write(&incoming, b"new").unwrap();
    session(&f, true, true, |ch| {
        assert!(
            matches!(ask(ch,Request::SaveSpec{game:f.game.clone()}),Response::SaveSpec{spec:Some(s)} if s.patterns==vec!["<base>/slot.sav"])
        );
        assert!(matches!(ask(ch,Request::SaveManifest{game:f.game.clone()}),Response::Manifest{files} if files.is_empty()));
        let header = entry_for("<base>/SLOT.SAV", &incoming).unwrap();
        ch.send_json(&Request::FilePut { game: f.game.clone(), file: header }).unwrap();
        // Refusal closes the session, without waiting on the rejected body.
        assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Error { .. }));
    });
    assert!(!f.file.exists());
    assert!(!f.root.join("SLOT.SAV").exists());
    session(&f, true, true, |ch| {
        let header = entry_for("<base>/slot.sav", &incoming).unwrap();
        ch.send_json(&Request::FilePut { game: f.game.clone(), file: header.clone() }).unwrap();
        send_contents(ch, &incoming, header.size).unwrap();
        assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Ok));
        assert!(
            matches!(ask(ch,Request::SaveManifest{game:f.game.clone()}),Response::Manifest{files} if files.len()==1&&files[0].name=="<base>/slot.sav")
        );
    });
    assert_eq!(fs::read(&f.file).unwrap(), b"new");
    assert_eq!(fs::read(f.root.join("sibling.sav")).unwrap(), b"private");
}
#[test]
fn wrong_peer_or_game_or_older_client_cannot_fall_back() {
    let f = Fixture::new(true);
    for (feature, peer) in [(false, true), (true, false)] {
        session(&f, feature, peer, |ch| assert!(matches!(ask(ch, Request::SaveSpec { game: f.game.clone() }), Response::Error { .. })));
    }
    session(&f, true, true, |ch| {
        let other = GameRef { key: "rom:other".into(), title: f.game.title.clone() };
        assert!(matches!(ask(ch, Request::SaveManifest { game: other }), Response::Error { .. }));
        assert!(matches!(ask(ch, Request::FileGet { game: f.game.clone(), name: "<base>/sibling.sav".into() }), Response::Error { .. }));
    });
}
#[test]
fn withdrawal_during_receive_never_creates_or_replaces_fallback() {
    let f = Fixture::new(true);
    let incoming = f.dir.join("incoming");
    fs::write(&incoming, vec![9u8; 8192]).unwrap();
    session(&f, true, true, |ch| {
        let header = entry_for("<base>/slot.sav", &incoming).unwrap();
        ch.send_json(&Request::FilePut { game: f.game.clone(), file: header }).unwrap();
        ch.send(&vec![9u8; 4096]).unwrap();
        for _ in 0..100 {
            if f.root.join(".slot.sav.dtpart").exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(f.root.join(".slot.sav.dtpart").exists());
        fs::rename(&f.root, f.dir.join("withdrawn")).unwrap();
        fs::create_dir(&f.root).unwrap();
        ch.send(&vec![9u8; 4096]).unwrap();
        assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Error { .. }));
    });
    assert_eq!(fs::read(f.dir.join("withdrawn/slot.sav")).unwrap(), b"old");
    assert!(!f.file.exists());
    assert!(!f.dir.join("withdrawn/.slot.sav.dtpart").exists());
}
#[test]
fn conflict_archive_is_visible_only_as_completed_copy_and_delete_is_not_implicit() {
    let f = Fixture::new(true);
    let incoming = f.dir.join("incoming");
    fs::write(&incoming, b"new").unwrap();
    session(&f, true, true, |ch| {
        assert!(matches!(
            ask(ch, Request::SaveApply { game: f.game.clone(), remove: vec!["<base>/slot.sav".into()], archive: false }),
            Response::Error { .. }
        ));
        assert!(matches!(ask(ch, Request::SaveApply { game: f.game.clone(), remove: vec![], archive: true }), Response::Ok));
        let header = entry_for("<base>/slot.sav", &incoming).unwrap();
        ch.send_json(&Request::FilePut { game: f.game.clone(), file: header.clone() }).unwrap();
        send_contents(ch, &incoming, header.size).unwrap();
        assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Ok));
    });
    let copies = archived(&f.archive);
    assert_eq!(copies.len(), 1);
    let files = copy_files(&copies[0]);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0, "<base>/slot.sav");
    assert_eq!(fs::read(&files[0].1).unwrap(), b"old");
    assert_eq!(fs::read(&f.file).unwrap(), b"new");
}

#[test]
fn corrupt_and_oversize_payloads_preserve_the_old_literal() {
    let f = Fixture::new(true);
    let incoming = f.dir.join("incoming");
    fs::write(&incoming, b"new").unwrap();
    session(&f, true, true, |ch| {
        let mut header = entry_for("<base>/slot.sav", &incoming).unwrap();
        header.size = 65537;
        assert!(matches!(ask(ch, Request::FilePut { game: f.game.clone(), file: header }), Response::Error { .. }));
    });
    session(&f, true, true, |ch| {
        let header = entry_for("<base>/slot.sav", &incoming).unwrap();
        ch.send_json(&Request::FilePut { game: f.game.clone(), file: header }).unwrap();
        ch.send(b"bad").unwrap();
        assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Error { .. }));
    });
    assert_eq!(fs::read(&f.file).unwrap(), b"old");
    assert!(!f.root.join(".slot.sav.dtpart").exists());
}
