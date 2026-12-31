//! Both ends of a session in one process: a handheld syncing one game's saves,
//! its library and a plugin context with a computer over loopback TCP. The
//! handheld side is the same code droidtop calls through JNI.

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;

use droidtop_agent_core::channel::Channel;
use droidtop_agent_core::context::{RecordChange, Records};
use droidtop_agent_core::keys::{DeviceKey, PeerId};
use droidtop_agent_core::library::{Change, Library};
use droidtop_agent_core::proto::GameRef;
use droidtop_agent_core::saves::{Roots, SaveSpec};
use droidtop_agent_core::savesync::{self, Outcome, SaveSyncRequest, Side};
use droidtop_agent_core::server::{serve, Host};
use droidtop_agent_core::Result;

struct TestHost {
    roots: Roots,
    archive: PathBuf,
    library: Mutex<Library>,
    records: Mutex<Records>,
    app_running: bool,
    /// What each session reported through `saves_synced`: game key, sent, received, removed.
    synced: Mutex<Vec<(String, usize, usize, usize)>>,
    /// Where the contexts keep their copies (protocol 2).
    adapters: PathBuf,
}

impl Host for TestHost {
    fn name(&self) -> String {
        "Test PC".into()
    }
    fn offers(&self, _peer: &PeerId) -> droidtop_agent_core::proto::Offer {
        droidtop_agent_core::proto::Offer::LIBRARY_AND_SAVES
    }
    fn syncs_contexts(&self, _peer: &PeerId) -> bool {
        true
    }
    fn saves(&self, game: &GameRef) -> Option<(SaveSpec, Roots)> {
        match game.key.as_str() {
            "steam:1" => Some((SaveSpec { patterns: vec!["<winAppData>/Game".into()] }, self.roots.clone())),
            "rom:gba/demo" => Some((SaveSpec { patterns: vec!["<winAppData>/Demo.srm".into()] }, self.roots.clone())),
            _ => None,
        }
    }
    fn save_file_policy(&self, game: &GameRef) -> Option<droidtop_agent_core::server::SaveFilePolicy> {
        (game.key == "rom:gba/demo")
            .then(|| droidtop_agent_core::server::SaveFilePolicy { name: "<winAppData>/Demo.srm".into(), max_bytes: 16 })
    }
    fn archive_dir(&self, _game: &GameRef) -> PathBuf {
        self.archive.clone()
    }
    fn saves_synced(&self, _peer: &PeerId, game: &GameRef, sent: usize, received: usize, removed: usize) {
        self.synced.lock().unwrap().push((game.key.clone(), sent, received, removed));
    }
    fn library_pull(&self, _peer: &PeerId, since: u64) -> Result<(Vec<Change>, u64)> {
        Ok(self.library.lock().unwrap().changes_since(since))
    }
    fn library_push(&self, _peer: &PeerId, changes: Vec<Change>) -> Result<()> {
        let mut lib = self.library.lock().unwrap();
        for c in changes {
            lib.apply(c);
        }
        Ok(())
    }
    fn context_pull(&self, _context: &str, _offer: Option<&droidtop_agent_core::context::AdapterOffer>) -> Result<Records> {
        Ok(self.records.lock().unwrap().clone())
    }
    fn context_copy(&self, context: &str) -> Result<droidtop_agent_core::copy::Copy> {
        droidtop_agent_core::copy::CopyStore::open(&self.adapters, context)?.current()
    }
    fn context_copy_put(
        &self,
        context: &str,
        base: u64,
        records: Records,
        files: Vec<droidtop_agent_core::copy::CopyFile>,
    ) -> Result<(u64, Option<String>)> {
        Ok((droidtop_agent_core::copy::CopyStore::open(&self.adapters, context)?.replace(base, records, files)?, None))
    }
    fn context_push(&self, _context: &str, changes: Vec<RecordChange>) -> Result<Option<String>> {
        if self.app_running {
            return Ok(Some("F95Checker is open".into()));
        }
        let mut records = self.records.lock().unwrap();
        for c in changes {
            match c {
                RecordChange::Upsert { key, fields } => records.entry(key).or_default().extend(fields),
                RecordChange::Remove { key } => {
                    records.remove(&key);
                }
            }
        }
        Ok(None)
    }
}

fn temp(name: &str) -> PathBuf {
    // Resolve the trusted OS temp parent before building fixture paths. Tests
    // below still exercise rejection of links placed in configured roots.
    let parent = std::env::temp_dir();
    let parent = if cfg!(unix) { parent.canonicalize().unwrap() } else { parent };
    let dir = parent.join(format!("dta-e2e-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn roots(dir: &Path) -> Roots {
    let mut r = Roots::new();
    r.insert("<winAppData>".into(), dir.join("AppData/Roaming"));
    fs::create_dir_all(dir.join("AppData/Roaming")).unwrap();
    r
}

/// Runs [`client`] against a computer serving [`host`] for one session.
fn session<T>(host: &'static TestHost, client: impl FnOnce(&mut Channel<TcpStream>) -> T) -> T {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let pc = DeviceKey::generate();
    let pc_id = pc.peer_id();
    let handheld = DeviceKey::generate();
    let hh_id = handheld.peer_id();
    let server = thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        let mut ch = Channel::accept(s, &pc, |p| *p == hh_id).unwrap();
        serve(&mut ch, host).unwrap();
    });
    let mut ch = Channel::connect(TcpStream::connect(addr).unwrap(), &handheld, &pc_id).unwrap();
    let out = client(&mut ch);
    ch.send_json(&droidtop_agent_core::proto::Request::Bye).unwrap();
    server.join().unwrap();
    out
}

fn sync(host: &'static TestHost, hh_roots: &Roots, state: &Path, choice: Option<Side>) -> Outcome {
    let baseline = state.join("baseline.json");
    let archive = state.join("archive");
    session(host, |ch| {
        let req = SaveSyncRequest {
            game: GameRef { key: "steam:1".into(), title: "Game".into() },
            roots: hh_roots,
            baseline_path: &baseline,
            archive_dir: &archive,
            name: "Handheld",
            computer: "Test PC",
            choice,
        };
        savesync::sync(ch, &req).unwrap()
    })
}

/// Writes a save with a given modification time, so which copy is newest is clear.
fn write_at(path: &Path, contents: &[u8], secs: u64) {
    fs::write(path, contents).unwrap();
    fs::File::options().write(true).open(path).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)).unwrap();
}

#[test]
fn saves_sync_both_ways_and_a_conflict_asks_the_person() {
    let pc_dir = temp("pc");
    let hh_dir = temp("hh");
    let state = temp("state");
    let pc_roots = roots(&pc_dir);
    let hh_roots = roots(&hh_dir);
    let pc_game = pc_dir.join("AppData/Roaming/Game");
    let hh_game = hh_dir.join("AppData/Roaming/Game");
    fs::create_dir_all(pc_game.join("slots")).unwrap();
    fs::write(pc_game.join("slots/one.sav"), b"pc save 1").unwrap();
    fs::write(pc_game.join("settings.ini"), b"volume=3").unwrap();
    let host: &'static TestHost = Box::leak(Box::new(TestHost {
        roots: pc_roots,
        archive: pc_dir.join("archive"),
        library: Mutex::new(Library::default()),
        records: Mutex::new(Records::new()),
        app_running: false,
        synced: Mutex::new(Vec::new()),
        adapters: temp("adapters"),
    }));

    // First sync: the handheld has nothing, so the computer's saves come down.
    let first = sync(host, &hh_roots, &state, None);
    assert!(matches!(first, Outcome::Copied { from: Side::There, files: 2, .. }), "{first:?}");
    assert_eq!(fs::read(hh_game.join("slots/one.sav")).unwrap(), b"pc save 1");
    assert_eq!(host.synced.lock().unwrap().drain(..).collect::<Vec<_>>(), [("steam:1".into(), 2, 0, 0)]);

    // Nothing changed: up to date, and no files moved.
    assert!(matches!(sync(host, &hh_roots, &state, None), Outcome::UpToDate { files: 2 }));
    assert!(host.synced.lock().unwrap().is_empty());

    // Played on the handheld: the new save goes up, a deleted file is deleted there.
    fs::write(hh_game.join("slots/one.sav"), b"handheld save 2").unwrap();
    fs::remove_file(hh_game.join("settings.ini")).unwrap();
    let up = sync(host, &hh_roots, &state, None);
    assert!(matches!(up, Outcome::Copied { from: Side::Here, files: 1, removed: 1, .. }), "{up:?}");
    assert_eq!(fs::read(pc_game.join("slots/one.sav")).unwrap(), b"handheld save 2");
    assert!(!pc_game.join("settings.ini").exists());
    assert_eq!(host.synced.lock().unwrap().drain(..).collect::<Vec<_>>(), [("steam:1".into(), 0, 1, 1)]);

    // Played on both: nobody wins, nothing moves, and each side's device and date are said.
    write_at(&hh_game.join("slots/one.sav"), b"handheld save 3", 2_000_000_000);
    write_at(&pc_game.join("slots/one.sav"), b"pc save 3", 1_900_000_000);
    let asked = sync(host, &hh_roots, &state, None);
    match &asked {
        Outcome::Conflict { here, there } => {
            assert_eq!((here.device.as_str(), here.files, here.newest_ms), ("Handheld", 1, 2_000_000_000_000));
            assert_eq!((there.device.as_str(), there.files, there.newest_ms), ("Test PC", 1, 1_900_000_000_000));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(fs::read(hh_game.join("slots/one.sav")).unwrap(), b"handheld save 3");
    assert_eq!(fs::read(pc_game.join("slots/one.sav")).unwrap(), b"pc save 3");
    // Asking again changes nothing either.
    assert!(matches!(sync(host, &hh_roots, &state, None), Outcome::Conflict { .. }));

    // The person keeps the handheld's: the computer's is kept as its own copy first.
    let newest = sync(host, &hh_roots, &state, Some(Side::Here));
    assert!(matches!(newest, Outcome::Copied { from: Side::Here, kept: true, .. }), "{newest:?}");
    assert_eq!(fs::read(pc_game.join("slots/one.sav")).unwrap(), b"handheld save 3");
    let kept = savesync::copy_dir(&pc_dir.join("archive"), "Test PC").join("winAppData/Game/slots/one.sav");
    assert_eq!(fs::read(&kept).unwrap(), b"pc save 3");

    // Played on both again, and the person keeps the computer's older copy:
    // the handheld keeps its own as a copy.
    write_at(&hh_game.join("slots/one.sav"), b"handheld save 4", 2_100_000_000);
    write_at(&pc_game.join("slots/one.sav"), b"pc save 4", 2_050_000_000);
    assert!(matches!(sync(host, &hh_roots, &state, None), Outcome::Conflict { .. }));
    let picked = sync(host, &hh_roots, &state, Some(Side::There));
    assert!(matches!(picked, Outcome::Copied { from: Side::There, kept: true, .. }), "{picked:?}");
    assert_eq!(fs::read(hh_game.join("slots/one.sav")).unwrap(), b"pc save 4");
    let own = savesync::copy_dir(&state.join("archive"), "Handheld").join("winAppData/Game/slots/one.sav");
    assert_eq!(fs::read(own).unwrap(), b"handheld save 4");

    // A game the computer knows no saves for says so.
    let unknown = session(host, |ch| {
        let req = SaveSyncRequest {
            game: GameRef { key: "steam:2".into(), title: "Other".into() },
            roots: &hh_roots,
            baseline_path: &state.join("other.json"),
            archive_dir: &state.join("archive"),
            name: "Handheld",
            computer: "Test PC",
            choice: None,
        };
        savesync::sync(ch, &req).unwrap()
    });
    assert_eq!(unknown, Outcome::NoSpec);

    for d in [pc_dir, hh_dir, state] {
        let _ = fs::remove_dir_all(d);
    }
}

#[test]
fn saves_left_in_the_share_state_what_they_were_made_against() {
    use droidtop_agent_core::mailbox::{self, Envelope};
    use droidtop_agent_core::savesync::{post_to_share, Posted};

    let pc_dir = temp("share-pc");
    let hh_dir = temp("share-hh");
    let state = temp("share-state");
    let share = temp("share-folder");
    let pc_roots = roots(&pc_dir);
    let hh_roots = roots(&hh_dir);
    let pc_game = pc_dir.join("AppData/Roaming/Game");
    fs::create_dir_all(&pc_game).unwrap();
    fs::write(pc_game.join("one.sav"), b"pc 1").unwrap();
    let host: &'static TestHost = Box::leak(Box::new(TestHost {
        roots: pc_roots,
        archive: pc_dir.join("archive"),
        library: Mutex::new(Library::default()),
        records: Mutex::new(Records::new()),
        app_running: false,
        synced: Mutex::new(Vec::new()),
        adapters: temp("adapters"),
    }));
    let game = GameRef { key: "steam:1".into(), title: "Game".into() };
    let baseline = state.join("baseline.json");
    let handheld = DeviceKey::generate();
    let pc = DeviceKey::generate();
    let post = || post_to_share(&share, &handheld, &pc.peer_id(), &game, &hh_roots, &baseline).unwrap();

    // Before any live sync the handheld does not know where the saves are.
    assert_eq!(post(), Posted::NotYet);
    assert!(matches!(sync(host, &hh_roots, &state, None), Outcome::Copied { from: Side::There, .. }));
    assert_eq!(post(), Posted::UpToDate { files: 1 });

    // Played while the computer is away: the set goes to the share, made
    // against the live baseline.
    let hh_save = hh_dir.join("AppData/Roaming/Game/one.sav");
    fs::write(&hh_save, b"handheld 2").unwrap();
    assert!(matches!(post(), Posted::Posted { files: 1, .. }));
    // Played again before the computer took it: the next set is made
    // against the one already sent.
    fs::write(&hh_save, b"handheld 3").unwrap();
    assert!(matches!(post(), Posted::Posted { files: 1, .. }));
    let (letters, failed) = mailbox::collect(&share, &pc, |p| *p == handheld.peer_id()).unwrap();
    assert!(failed.is_empty());
    let mut sets: Vec<(Vec<String>, Vec<u8>)> = letters
        .iter()
        .map(|l| match mailbox::unpack(&l.payload).unwrap() {
            (Envelope::Saves { base, files, .. }, contents) => {
                assert_eq!(files.len(), 1);
                (base.into_iter().map(|e| e.sha256).collect(), contents.to_vec())
            }
            (other, _) => panic!("{other:?}"),
        })
        .collect();
    sets.sort_by_key(|(_, c)| c.clone());
    assert_eq!(sets[0].1, b"handheld 2");
    assert_eq!(sets[1].1, b"handheld 3");
    // The second was made against the first.
    let first_digest = droidtop_agent_core::hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(b"handheld 2"));
    assert_eq!(sets[1].0, vec![first_digest]);

    // A live sync settles both sides and forgets what was posted.
    assert!(matches!(sync(host, &hh_roots, &state, None), Outcome::Copied { from: Side::Here, .. }));
    assert_eq!(post(), Posted::UpToDate { files: 1 });

    for d in [pc_dir, hh_dir, state, share] {
        let _ = fs::remove_dir_all(d);
    }
}

#[test]
fn library_and_context_travel_over_the_channel() {
    use droidtop_agent_core::proto::{Request, Response};
    use serde_json::json;

    let pc = DeviceKey::generate().peer_id();
    let mut pc_lib = Library::default();
    pc_lib.update_device(
        &pc,
        "Test PC",
        vec![droidtop_agent_core::library::ScannedGame {
            key: "steam:1".into(),
            title: "Game".into(),
            platform: None,
            install: Default::default(),
        }],
    );
    let mut records = Records::new();
    records.insert("100".into(), [("installed".to_string(), json!("0.1"))].into_iter().collect());
    let host: &'static TestHost = Box::leak(Box::new(TestHost {
        roots: Roots::new(),
        archive: std::env::temp_dir(),
        library: Mutex::new(pc_lib),
        records: Mutex::new(records),
        app_running: false,
        synced: Mutex::new(Vec::new()),
        adapters: temp("adapters"),
    }));
    let pulled = session(host, |ch| {
        ch.send_json(&Request::LibraryPull { since: 0 }).unwrap();
        let reply: Response = ch.recv_json().unwrap();
        ch.send_json(&Request::ContextPush {
            context: "f95checker".into(),
            changes: vec![RecordChange::Upsert {
                key: "100".into(),
                fields: [("installed".to_string(), json!("0.2"))].into_iter().collect(),
            }],
        })
        .unwrap();
        let applied: Response = ch.recv_json().unwrap();
        (reply, applied)
    });
    match pulled.0 {
        Response::LibraryChanges { changes, cursor } => {
            assert_eq!(changes.len(), 1);
            assert_eq!(cursor, 1);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(pulled.1, Response::ContextApplied { deferred: false, .. }));
    assert_eq!(host.records.lock().unwrap()["100"]["installed"], json!("0.2"));
}

/// Docs/DESIGN.md section 8, protocol 2: a context's copy is read whole, replaced
/// whole when built on the computer's current generation, and refused as
/// `stale` when it was not, with the computer's copy as it was.
#[test]
fn a_contexts_copy_is_replaced_whole_or_refused_as_stale() {
    use droidtop_agent_core::proto::{Request, Response};
    use serde_json::json;

    let host: &'static TestHost = Box::leak(Box::new(TestHost {
        roots: Roots::new(),
        archive: std::env::temp_dir(),
        library: Mutex::new(Library::default()),
        records: Mutex::new(Records::new()),
        app_running: false,
        synced: Mutex::new(Vec::new()),
        adapters: temp("copy-adapters"),
    }));
    let one =
        |v: &str| -> Records { [("100".to_string(), [("installed".to_string(), json!(v))].into_iter().collect())].into_iter().collect() };
    let replies = session(host, |ch| {
        let mut ask = |request: Request| -> Response {
            ch.send_json(&request).unwrap();
            ch.recv_json().unwrap()
        };
        let put = |base_generation, v: &str| Request::ContextCopyPut {
            context: "f95checker".into(),
            base_generation,
            records: one(v),
            files: Vec::new(),
        };
        let empty = ask(Request::ContextCopyGet { context: "f95checker".into() });
        let first = ask(put(0, "0.1"));
        let second = ask(put(1, "0.2"));
        let stale = ask(put(1, "0.9"));
        let now = ask(Request::ContextCopyGet { context: "f95checker".into() });
        let bad = ask(Request::ContextCopyGet { context: "../escape".into() });
        (empty, first, second, stale, now, bad)
    });
    assert!(matches!(&replies.0, Response::ContextCopy { generation: 0, records, .. } if records.is_empty()), "{:?}", replies.0);
    assert!(matches!(&replies.1, Response::ContextCopyStored { generation: 1, .. }), "{:?}", replies.1);
    assert!(matches!(&replies.2, Response::ContextCopyStored { generation: 2, .. }), "{:?}", replies.2);
    assert!(matches!(&replies.3, Response::Error { message, .. } if message.contains("stale")), "{:?}", replies.3);
    assert!(matches!(&replies.4, Response::ContextCopy { generation: 2, records, .. } if *records == one("0.2")), "{:?}", replies.4);
    assert!(matches!(&replies.5, Response::Error { .. }), "{:?}", replies.5);
}

/// Cross-store identity (docs/DESIGN.md section 16, step 1): a link reaches a
/// device whose hello states `identity`, and never one that does not, which
/// could not read it.
#[test]
fn a_link_reaches_only_a_device_that_reads_links() {
    use droidtop_agent_core::proto::{Request, Response};

    let pc = DeviceKey::generate().peer_id();
    let mut pc_lib = Library::default();
    pc_lib.mark(&pc, "steam:1", "favourite", serde_json::Value::Bool(true));
    pc_lib.link(&pc, "gog:9", Some("steam:1"));
    let host: &'static TestHost = Box::leak(Box::new(TestHost {
        roots: Roots::new(),
        archive: std::env::temp_dir(),
        library: Mutex::new(pc_lib),
        records: Mutex::new(Records::new()),
        app_running: false,
        synced: Mutex::new(Vec::new()),
        adapters: temp("adapters-links"),
    }));
    let pull = |features: Vec<String>| {
        session(host, move |ch| {
            ch.send_json(&Request::Hello { name: "Handheld".into(), version: 2, features, disco: None }).unwrap();
            let _: Response = ch.recv_json().unwrap();
            ch.send_json(&Request::LibraryPull { since: 0 }).unwrap();
            match ch.recv_json::<Response>().unwrap() {
                Response::LibraryChanges { changes, .. } => changes,
                other => panic!("{other:?}"),
            }
        })
    };
    let old = pull(vec!["library".into()]);
    assert_eq!(old.len(), 1, "{old:?}");
    assert!(old.iter().all(Change::readable_without_links));
    let new = pull(vec!["library".into(), "identity".into()]);
    assert_eq!(new.len(), 2, "{new:?}");
    assert!(new.iter().any(|c| matches!(c, Change::Link { game, into: Some(into), .. } if game == "gog:9" && into == "steam:1")));
}

#[cfg(unix)]
#[test]
fn peer_save_operations_refuse_links_and_leave_outside_files_untouched() {
    use droidtop_agent_core::manifest::FileEntry;
    use droidtop_agent_core::proto::{Request, Response};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::symlink;
    let dir = temp("save-links");
    let r = roots(&dir);
    let game_dir = r["<winAppData>"].join("Game");
    fs::create_dir_all(&game_dir).unwrap();
    let outside = dir.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("sentinel.sav"), b"private sentinel").unwrap();
    symlink(&outside, game_dir.join("escaped")).unwrap();
    symlink(outside.join("sentinel.sav"), game_dir.join("direct.sav")).unwrap();
    symlink(outside.join("sentinel.sav"), game_dir.join(".normal.sav.dtpart")).unwrap();
    let host = Box::leak(Box::new(TestHost {
        roots: r.clone(),
        archive: dir.join("archive"),
        library: Mutex::new(Library::default()),
        records: Mutex::new(Records::new()),
        app_running: false,
        synced: Mutex::new(Vec::new()),
        adapters: dir.join("adapters"),
    }));
    let game = GameRef { key: "steam:1".into(), title: "Game".into() };
    session(host, |ch| {
        for name in ["<winAppData>/Game/escaped/sentinel.sav", "<winAppData>/Game/direct.sav"] {
            ch.send_json(&Request::FileGet { game: game.clone(), name: name.into() }).unwrap();
            assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Error { .. }));
        }
        for name in [
            "<winAppData>/Game/escaped/sentinel.sav",
            "<winAppData>/Game/direct.sav",
            "<winAppData>/Game/normal.sav",
            "<winAppData>/Other/out.sav",
        ] {
            let bytes = b"overwrite";
            let file =
                FileEntry { name: name.into(), size: bytes.len() as u64, mtime_ms: 1000, sha256: format!("{:x}", Sha256::digest(bytes)) };
            ch.send_json(&Request::FilePut { game: game.clone(), file }).unwrap();
            ch.send(bytes).unwrap();
            assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Error { .. }), "{name}");
        }
        ch.send_json(&Request::SaveApply {
            game: game.clone(),
            archive: false,
            remove: vec!["<winAppData>/Game/escaped/sentinel.sav".into(), "<winAppData>/Game/direct.sav".into()],
        })
        .unwrap();
        let _: Response = ch.recv_json().unwrap();
        ch.send_json(&Request::SaveManifest { game: game.clone() }).unwrap();
        assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Error { .. }));
    });
    assert_eq!(fs::read(outside.join("sentinel.sav")).unwrap(), b"private sentinel");
    assert!(game_dir.join("direct.sav").is_symlink());
    assert!(game_dir.join(".normal.sav.dtpart").is_symlink());
    assert!(!game_dir.join("normal.sav").exists());
    let copy = dir.join("restore");
    fs::create_dir_all(copy.join("winAppData/Game")).unwrap();
    fs::write(copy.join("winAppData/Game/direct.sav"), b"restore").unwrap();
    assert!(savesync::restore_copy(&copy, &r).is_err());
    assert_eq!(fs::read(outside.join("sentinel.sav")).unwrap(), b"private sentinel");
    fs::remove_file(copy.join("winAppData/Game/direct.sav")).unwrap();
    symlink(outside.join("sentinel.sav"), copy.join("winAppData/Game/leak.sav")).unwrap();
    assert_eq!(savesync::restore_copy(&copy, &r).unwrap(), 0);
    assert!(!game_dir.join("leak.sav").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn checked_save_spec_refuses_changed_peer_offer_before_local_state() {
    let dir = temp("save-spec");
    let pc = roots(&dir.join("pc"));
    let hh = roots(&dir.join("hh"));
    let host = Box::leak(Box::new(TestHost {
        roots: pc,
        archive: dir.join("archive"),
        library: Mutex::new(Library::default()),
        records: Mutex::new(Records::new()),
        app_running: false,
        synced: Mutex::new(Vec::new()),
        adapters: dir.join("adapters"),
    }));
    let baseline = dir.join("baseline");
    session(host, |ch| {
        let req = SaveSyncRequest {
            game: GameRef { key: "steam:1".into(), title: "Game".into() },
            roots: &hh,
            baseline_path: &baseline,
            archive_dir: &dir.join("archive"),
            name: "Handheld",
            computer: "PC",
            choice: None,
        };
        assert!(savesync::sync_expected(ch, &req, &SaveSpec { patterns: vec!["<winAppData>/Only.sav".into()] }).is_err());
    });
    assert!(!baseline.exists());
    assert!(!dir.join("archive").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn exact_console_save_never_accepts_descendants_or_oversized_files() {
    let dir = temp("exact-save");
    let pc = roots(&dir.join("pc"));
    let hh = roots(&dir.join("hh"));
    let source = pc["<winAppData>"].join("Demo.srm");
    let dest = hh["<winAppData>"].join("Demo.srm");
    let host = Box::leak(Box::new(TestHost {
        roots: pc,
        archive: dir.join("archive"),
        library: Mutex::new(Library::default()),
        records: Mutex::new(Records::new()),
        app_running: false,
        synced: Mutex::new(Vec::new()),
        adapters: dir.join("adapters"),
    }));
    let baseline = dir.join("baseline.json");
    let run = || {
        session(host, |ch| {
            let req = SaveSyncRequest {
                game: GameRef { key: "rom:gba/demo".into(), title: "Demo".into() },
                roots: &hh,
                baseline_path: &baseline,
                archive_dir: &dir.join("archive"),
                name: "Handheld",
                computer: "PC",
                choice: None,
            };
            savesync::sync_expected_file(ch, &req, "<winAppData>/Demo.srm", 16)
        })
    };
    fs::create_dir(&source).unwrap();
    fs::write(source.join("private"), b"not a save").unwrap();
    assert!(run().is_err());
    assert!(!dest.exists());
    fs::remove_dir_all(&source).unwrap();
    fs::write(&source, [1; 17]).unwrap();
    assert!(run().is_err());
    assert!(!dest.exists());
    fs::write(&source, b"valid srm").unwrap();
    assert!(matches!(run().unwrap(), Outcome::Copied { from: Side::There, .. }));
    assert_eq!(fs::read(dest).unwrap(), b"valid srm");
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn configured_root_replaced_by_link_is_not_followed() {
    use droidtop_agent_core::saves;
    use std::os::unix::fs::symlink;
    let dir = temp("root-link");
    let root = dir.join("root");
    let outside = dir.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("private.sav"), b"private").unwrap();
    symlink(&outside, &root).unwrap();
    let mut r = Roots::new();
    r.insert("<base>".into(), root);
    let spec = SaveSpec { patterns: vec!["<base>/private.sav".into()] };
    assert!(saves::collect(&spec, &r).is_empty());
    assert!(saves::collect_checked(&spec, &r).is_err());
    assert!(saves::local_path("<base>/private.sav", &r).is_none());
    r.insert("<base>".into(), outside);
    assert_eq!(saves::collect(&spec, &r).len(), 1);
    assert!(saves::local_path("<base>/private.sav", &r).is_some());
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn configured_root_under_symlinked_parent_is_not_followed() {
    use droidtop_agent_core::saves;
    use std::os::unix::fs::symlink;
    let dir = temp("ancestor-link");
    let real = dir.join("real");
    let alias = dir.join("alias");
    fs::create_dir_all(real.join("root")).unwrap();
    fs::write(real.join("root/slot.sav"), b"private").unwrap();
    symlink(&real, &alias).unwrap();
    let spec = SaveSpec { patterns: vec!["<base>/slot.sav".into()] };
    let mut r = Roots::from([("<base>".to_string(), alias.join("root"))]);
    assert!(saves::collect_checked(&spec, &r).is_err());
    assert!(saves::local_path("<base>/slot.sav", &r).is_none());
    r.insert("<base>".into(), real.join("root"));
    assert_eq!(saves::collect_checked(&spec, &r).unwrap().len(), 1);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn checked_restore_refuses_outside_spec_before_writing_any_save() {
    let dir = temp("restore-spec");
    let r = roots(&dir);
    let copy = dir.join("archive");
    fs::create_dir_all(copy.join("winAppData/Game")).unwrap();
    fs::write(copy.join("winAppData/Game/allowed.sav"), b"save").unwrap();
    fs::write(copy.join("winAppData/Other.sav"), b"unexpected").unwrap();
    let spec = SaveSpec { patterns: vec!["<winAppData>/Game".into()] };
    assert!(savesync::restore_copy_checked(&copy, &r, &spec).is_err());
    assert!(!r["<winAppData>"].join("Game/allowed.sav").exists());
    assert!(!r["<winAppData>"].join("Other.sav").exists());
    fs::remove_file(copy.join("winAppData/Other.sav")).unwrap();
    assert_eq!(savesync::restore_copy_checked(&copy, &r, &spec).unwrap(), 1);
    assert_eq!(fs::read(r["<winAppData>"].join("Game/allowed.sav")).unwrap(), b"save");
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_failed_scan_does_not_look_like_a_save_deletion() {
    use std::os::unix::fs::symlink;
    let dir = temp("scan-refusal");
    let pc_roots = roots(&dir.join("pc"));
    let hh_roots = roots(&dir.join("hh"));
    let p = pc_roots["<winAppData>"].join("Game");
    let h = hh_roots["<winAppData>"].join("Game");
    fs::create_dir_all(&p).unwrap();
    fs::write(p.join("saved"), b"original").unwrap();
    let host = Box::leak(Box::new(TestHost {
        roots: pc_roots,
        archive: dir.join("archive"),
        library: Mutex::new(Library::default()),
        records: Mutex::new(Records::new()),
        app_running: false,
        synced: Mutex::new(Vec::new()),
        adapters: dir.join("adapters"),
    }));
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    assert!(matches!(sync(host, &hh_roots, &state, None), Outcome::Copied { .. }));
    assert_eq!(fs::read(h.join("saved")).unwrap(), b"original");
    fs::remove_file(h.join("saved")).unwrap();
    let external = dir.join("external");
    fs::write(&external, b"outside").unwrap();
    symlink(&external, h.join("saved")).unwrap();
    session(host, |ch| {
        let req = SaveSyncRequest {
            game: GameRef { key: "steam:1".into(), title: "Game".into() },
            roots: &hh_roots,
            baseline_path: &state.join("baseline.json"),
            archive_dir: &state.join("archive"),
            name: "HH",
            computer: "PC",
            choice: None,
        };
        assert!(savesync::sync(ch, &req).is_err());
    });
    assert_eq!(fs::read(p.join("saved")).unwrap(), b"original");
    assert_eq!(fs::read(&external).unwrap(), b"outside");
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn mailbox_set_preflights_paths_and_keeps_conflicts_without_temp_links() {
    use droidtop_agent_core::manifest::FileEntry;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::symlink;
    let dir = temp("mailbox-checked");
    let r = roots(&dir);
    let root = &r["<winAppData>"];
    fs::create_dir_all(root.join("Game")).unwrap();
    let external = dir.join("external");
    fs::write(&external, b"outside").unwrap();
    fs::write(root.join("Game/old.sav"), b"old").unwrap();
    symlink(&external, root.join("Game/linked.sav")).unwrap();
    let spec = SaveSpec { patterns: vec!["<winAppData>/Game".into()] };
    let bytes = b"set";
    let entry = |name: &str| FileEntry {
        name: name.into(),
        size: bytes.len() as u64,
        mtime_ms: 3000,
        sha256: format!("{:x}", Sha256::digest(bytes)),
    };
    let files = vec![(entry("<winAppData>/Game/new.sav"), bytes.as_slice()), (entry("<winAppData>/Game/linked.sav"), bytes.as_slice())];
    assert!(savesync::apply_received_files(&spec, &r, &files, &["<winAppData>/Game/old.sav".into()]).is_err());
    assert!(!root.join("Game/new.sav").exists());
    assert_eq!(fs::read(root.join("Game/old.sav")).unwrap(), b"old");
    assert_eq!(fs::read(&external).unwrap(), b"outside");
    let duplicates = vec![(entry("<winAppData>/Game/new.sav"), bytes.as_slice()), (entry("<winAppData>/Game/NEW.sav"), bytes.as_slice())];
    assert!(savesync::apply_received_files(&spec, &r, &duplicates, &[]).is_err());
    let archive = dir.join("archive");
    savesync::keep_received_copy(&spec, &files, &archive, "peer").unwrap();
    assert_eq!(fs::read(archive.join("copies/peer/winAppData/Game/linked.sav")).unwrap(), bytes);
    let valid = vec![(entry("<winAppData>/Game/new.sav"), bytes.as_slice())];
    savesync::apply_received_files(&spec, &r, &valid, &["<winAppData>/Game/old.sav".into()]).unwrap();
    assert_eq!(fs::read(root.join("Game/new.sav")).unwrap(), bytes);
    assert!(!root.join("Game/old.sav").exists());
    assert_eq!(fs::read(&external).unwrap(), b"outside");
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn save_scan_and_remote_manifest_reject_aliased_directories() {
    use droidtop_agent_core::{manifest::FileEntry, saves};
    let dir = temp("case-alias");
    let r = roots(&dir);
    let root = &r["<winAppData>"];
    fs::create_dir_all(root.join("Game/Foo")).unwrap();
    fs::create_dir_all(root.join("Game/foo")).unwrap();
    fs::write(root.join("Game/Foo/a.sav"), b"a").unwrap();
    fs::write(root.join("Game/foo/b.sav"), b"b").unwrap();
    let spec = SaveSpec { patterns: vec!["<winAppData>/Game".into()] };
    // On a case-sensitive volume Foo and foo are distinct local directories
    // and must be refused. On a case-insensitive volume (such as default
    // APFS) both spellings name a single directory: verify that it is scanned
    // once using its actual spelling, rather than expecting a nonexistent
    // duplicate. A remote manifest can still contain aliases on either FS.
    let aliases: Vec<_> = fs::read_dir(root.join("Game")).unwrap().map(|e| e.unwrap().file_name()).collect();
    match aliases.as_slice() {
        [_first, _second] => assert!(saves::collect_checked(&spec, &r).is_err()),
        [one] => {
            let name = one.to_str().unwrap();
            assert_eq!(name.to_ascii_lowercase(), "foo");
            let names: Vec<_> = saves::collect_checked(&spec, &r).unwrap().into_iter().map(|(name, _)| name).collect();
            assert_eq!(names, [format!("<winAppData>/Game/{name}/a.sav"), format!("<winAppData>/Game/{name}/b.sav")]);
        }
        _ => panic!("fixture must create one case-folded directory or two distinct aliases"),
    }
    let entry = |name: &str| FileEntry { name: name.into(), size: 1, mtime_ms: 0, sha256: "0".repeat(64) };
    assert!(savesync::checked_entries(&spec, &[entry("<winAppData>/Game/Foo/a.sav"), entry("<winAppData>/Game/foo/b.sav")]).is_err());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn console_host_itself_refuses_descendants_and_over_limit_raw_writes() {
    use droidtop_agent_core::manifest::FileEntry;
    use droidtop_agent_core::proto::{Request, Response};
    use sha2::{Digest, Sha256};
    let dir = temp("console-policy");
    let r = roots(&dir);
    let root = r["<winAppData>"].clone();
    let host = Box::leak(Box::new(TestHost {
        roots: r,
        archive: dir.join("archive"),
        library: Mutex::new(Library::default()),
        records: Mutex::new(Records::new()),
        app_running: false,
        synced: Mutex::new(Vec::new()),
        adapters: dir.join("adapters"),
    }));
    let game = GameRef { key: "rom:gba/demo".into(), title: "Demo".into() };
    session(host, |ch| {
        for (name, bytes) in [("<winAppData>/Demo.srm/private", vec![1]), ("<winAppData>/Demo.srm", vec![2; 17])] {
            let file =
                FileEntry { name: name.into(), size: bytes.len() as u64, mtime_ms: 0, sha256: format!("{:x}", Sha256::digest(&bytes)) };
            ch.send_json(&Request::FilePut { game: game.clone(), file }).unwrap();
            ch.send(&bytes).unwrap();
            assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Error { .. }));
        }
        assert!(!root.join("Demo.srm").exists());
        let bytes = b"valid";
        ch.send_json(&Request::FilePut {
            game: game.clone(),
            file: FileEntry {
                name: "<winAppData>/Demo.srm".into(),
                size: bytes.len() as u64,
                mtime_ms: 1000,
                sha256: format!("{:x}", Sha256::digest(bytes)),
            },
        })
        .unwrap();
        ch.send(bytes).unwrap();
        assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Ok));
    });
    assert_eq!(fs::read(root.join("Demo.srm")).unwrap(), b"valid");
    fs::remove_dir_all(dir).unwrap();
}
