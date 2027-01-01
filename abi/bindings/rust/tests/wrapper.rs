//! The wrapper against the installed library: a store, a host, a session over a stream and a request.

use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;

use onii_sync_rs::types::pairing::Kind;
use onii_sync_rs::types::proto::{Request, Response};
use onii_sync_rs::{library_problem, serve, title_key, Answer, Dirs, Host, HostHandle, Library, Session, Store};
use serde_json::{json, Value};

fn dirs(name: &str) -> Dirs {
    let root: PathBuf = std::env::temp_dir().join(format!("onii-sync-rs-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    Dirs { config: root.join("config"), data: root.join("data"), computer: root.join("computer") }
}

struct Computer;

impl Host for Computer {
    fn answer(&self, question: &str, _params: Value) -> Answer {
        match question {
            "host.name" => Answer::Value(json!("the computer")),
            "host.offers" => Answer::Value(json!({ "library": true, "saves": true })),
            "host.library_pull" => Answer::Value(json!({ "changes": [], "seq": 0 })),
            _ => Answer::Default,
        }
    }
}

#[test]
fn the_installed_library_is_new_enough() {
    assert_eq!(library_problem("This test"), None);
    assert!(onii_sync_rs::has_method("session.request"));
}

#[test]
fn a_session_through_the_wrapper() {
    let computer = Store::open_in(&dirs("computer")).unwrap();
    let handheld = Store::open_in(&dirs("handheld")).unwrap();
    let (computer_id, _) = computer.identity().unwrap();
    let (handheld_id, _) = handheld.identity().unwrap();
    computer.add_device(&handheld_id, "the handheld", Kind::Handheld).unwrap();
    handheld.add_device(&computer_id, "the computer", Kind::Computer).unwrap();
    assert!(computer.is_trusted(&handheld_id).unwrap());
    assert_eq!(computer.devices().unwrap().len(), 1);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = listener.local_addr().unwrap();
    let host = HostHandle::new(Computer).unwrap();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        serve(&computer, &host, stream).unwrap()
    });

    let session = Session::open_stream(&handheld, &computer_id, TcpStream::connect(at).unwrap()).unwrap();
    assert_eq!(session.info.name, "the computer");
    match session.request(&Request::LibraryPull { since: 0 }).unwrap() {
        Response::LibraryChanges { changes, .. } => assert!(changes.is_empty()),
        other => panic!("not the library's changes: {other:?}"),
    }
    session.bye().unwrap();
    assert_eq!(server.join().unwrap(), handheld_id);
}

#[test]
fn a_library_and_its_title_keys() {
    let library = Library::open(None).unwrap();
    assert_eq!(library.records().unwrap().seq, 0);
    assert!(library.changes_since(0).unwrap().0.is_empty());
    assert!(!title_key("Half-Life 2").unwrap().is_empty());
}

#[test]
fn share_keys_and_letters_through_the_wrapper() {
    use onii_sync_rs::share::{is_locked, pack, unpack, Keyring, Share};
    use onii_sync_rs::types::mailbox::Envelope;

    let ring = Keyring::new().unwrap();
    let public = ring.generate().unwrap();
    assert_eq!(ring.public_keys().unwrap(), vec![public]);
    let locked = ring.lock(b"a save file").unwrap();
    assert!(is_locked(&locked).unwrap());
    assert_eq!(ring.open(&locked).unwrap(), b"a save file");

    let computer = Store::open_in(&dirs("share-computer")).unwrap();
    let handheld = Store::open_in(&dirs("share-handheld")).unwrap();
    let (computer_id, _) = computer.identity().unwrap();
    let (handheld_id, _) = handheld.identity().unwrap();
    computer.add_device(&handheld_id, "the handheld", Kind::Handheld).unwrap();
    handheld.add_device(&computer_id, "the computer", Kind::Computer).unwrap();
    let root = std::env::temp_dir().join(format!("onii-sync-rs-test-{}-share", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let share = Share::folder(&root).unwrap();
    let payload = pack(&Envelope::Library { changes: Vec::new() }, &[]).unwrap();
    share.post(&handheld, &computer_id, &payload).unwrap();
    let (letters, unopened) = share.collect(&computer).unwrap();
    assert!(unopened.is_empty());
    assert_eq!(letters.len(), 1);
    assert_eq!(letters[0].from, handheld_id);
    assert!(matches!(unpack(&letters[0].payload).unwrap().0, Envelope::Library { .. }));
    share.remove(&letters[0].path).unwrap();
}
