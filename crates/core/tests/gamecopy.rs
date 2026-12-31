//! Copying a game's folder between a handheld and a computer over loopback
//! (mytop-project/tracker#469 part 3): a new version folder beside the old one,
//! resumed after an interruption, checked file by file, and the other way
//! round into the computer's game folder. Test games are made here; no real
//! game is read.

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;

use droidtop_agent_core::channel::Channel;
use droidtop_agent_core::context::{AdapterOffer, RecordChange, Records};
use droidtop_agent_core::gamecopy::{self, GameSource, PART};
use droidtop_agent_core::keys::{DeviceKey, PeerId};
use droidtop_agent_core::library::Change;
use droidtop_agent_core::proto::{GameRef, Request, Response};
use droidtop_agent_core::saves::{Roots, SaveSpec};
use droidtop_agent_core::server::{serve, Host};
use droidtop_agent_core::Result;

struct Pc {
    game: PathBuf,
    inbox: PathBuf,
}

impl Host for Pc {
    fn name(&self) -> String {
        "PC".into()
    }
    fn offers(&self, _peer: &PeerId) -> droidtop_agent_core::proto::Offer {
        droidtop_agent_core::proto::Offer::LIBRARY_AND_SAVES
    }
    fn syncs_contexts(&self, _peer: &PeerId) -> bool {
        true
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
    fn game_folder(&self, game: &GameRef) -> Option<(PathBuf, Option<String>)> {
        (game.key == "title:testgame").then(|| (self.game.clone(), Some("1.1".into())))
    }
    fn game_source(&self, game: &GameRef) -> Option<GameSource> {
        match game.key.as_str() {
            "rom:snes/selected" => Some(GameSource::SingleFile { path: self.game.join("Selected.sfc"), version: Some("1.1".into()) }),
            // An outdated host exposes a folder for this ROM. Core must stop it.
            "rom:snes/legacy" => Some(GameSource::Folder { path: self.game.clone(), version: None }),
            _ => self.game_folder(game).map(|(path, version)| GameSource::Folder { path, version }),
        }
    }
    fn game_inbox(&self) -> std::result::Result<PathBuf, String> {
        Ok(self.inbox.clone())
    }
    fn game_inbox_for(&self, game: &GameRef) -> std::result::Result<PathBuf, String> {
        if game.key == "rom:snes/selected" {
            Ok(self.inbox.join("snes"))
        } else {
            self.game_inbox()
        }
    }
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dta-copy-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A made-up game: a program, a big data file that takes several pieces, and a nested save folder.
fn make_game(dir: &Path, tag: u8) {
    fs::create_dir_all(dir.join("game/saves")).unwrap();
    fs::write(dir.join("Testgame.exe"), [b'M', b'Z', tag]).unwrap();
    let big: Vec<u8> = (0..2_500_000u32).map(|i| (i % 251) as u8 ^ tag).collect();
    fs::write(dir.join("game/data.pak"), big).unwrap();
    fs::write(dir.join("game/saves/readme.txt"), b"made by the test").unwrap();
    fs::write(dir.join("empty.dat"), b"").unwrap();
}

fn session<T>(host: &'static Pc, client: impl FnOnce(&mut Channel<TcpStream>) -> T) -> T {
    session_as(host, &DeviceKey::generate(), &DeviceKey::generate(), client)
}

fn session_as<T>(host: &'static Pc, pc: &DeviceKey, handheld: &DeviceKey, client: impl FnOnce(&mut Channel<TcpStream>) -> T) -> T {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let pc_id = pc.peer_id();
    let seed = pc.seed();
    let hh = handheld.peer_id();
    let server = thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        let key = DeviceKey::from_seed(&seed).unwrap();
        let mut ch = Channel::accept(s, &key, |p| *p == hh).unwrap();
        let _ = serve(&mut ch, host);
    });
    let mut ch = Channel::connect(TcpStream::connect(addr).unwrap(), handheld, &pc_id).unwrap();
    let out = client(&mut ch);
    let _ = ch.send_json(&Request::Bye);
    drop(ch);
    server.join().unwrap();
    out
}

fn same_tree(a: &Path, b: &Path) {
    let (fa, fb) = (gamecopy::describe(a, None).unwrap(), gamecopy::describe(b, None).unwrap());
    assert_eq!(fa.files, fb.files, "same names, sizes and times");
    for f in &fa.files {
        assert_eq!(fs::read(a.join(&f.path)).unwrap(), fs::read(b.join(&f.path)).unwrap(), "{}", f.path);
    }
}

#[test]
fn a_newer_version_is_copied_beside_the_old_one_and_resumes() {
    let pc_game = temp("pc-game").join("Testgame v1.1");
    make_game(&pc_game, 7);
    let shelf = temp("hh-games");
    make_game(&shelf.join("Testgame v1.0"), 3);
    let host: &'static Pc = Box::leak(Box::new(Pc { game: pc_game.clone(), inbox: temp("pc-inbox") }));
    let game = GameRef { key: "title:testgame".into(), title: "Testgame".into() };

    // Actually interrupt a paired, encrypted transfer during the big file. Its durable
    // record allows the same peer and manifest to resume, not an unrelated transfer.
    let part = shelf.join(format!("Testgame v1.1{PART}"));
    let pc_key = DeviceKey::generate();
    let hh_key = DeviceKey::generate();
    session_as(host, &pc_key, &hh_key, |ch| {
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = gamecopy::pull(ch, &game, &shelf, "Testgame v1.1", &mut |done: u64, _: u64| {
                assert!(done < 1_000_000, "fixture connection interrupted");
            });
        }));
        assert!(interrupted.is_err());
    });
    let held = gamecopy::describe(&part, None).unwrap().bytes();
    assert!((1_000_000..2_500_019).contains(&held));
    assert!(!shelf.join("Testgame v1.1").exists());

    // The same game arriving from a different authenticated host cannot reuse the partial.
    assert!(session_as(host, &DeviceKey::generate(), &hh_key, |ch| gamecopy::pull(ch, &game, &shelf, "Testgame v1.1", &mut |_, _| {}))
        .unwrap_err()
        .to_string()
        .contains("another device"));

    // A file with unchanged size and mtime but modified bytes must not be skipped.
    let completed = part.join("Testgame.exe");
    let modified = fs::metadata(&completed).unwrap().modified().unwrap();
    fs::write(&completed, b"MZ!").unwrap();
    fs::File::options().write(true).open(&completed).unwrap().set_modified(modified).unwrap();
    assert!(session_as(host, &pc_key, &hh_key, |ch| gamecopy::pull(ch, &game, &shelf, "Testgame v1.1", &mut |_, _| {}))
        .unwrap_err()
        .to_string()
        .contains("arrived damaged"));
    assert!(!completed.exists());
    let held = gamecopy::describe(&part, None).unwrap().bytes();

    let mut seen = Vec::new();
    let copied = session_as(host, &pc_key, &hh_key, |ch| {
        gamecopy::pull(ch, &game, &shelf, "Testgame v1.1", &mut |d: u64, t: u64| seen.push((d, t))).unwrap()
    });
    assert_eq!(copied.folder, shelf.join("Testgame v1.1"));
    assert_eq!(copied.files, 4);
    let whole: u64 = 3 + 2_500_000 + 16;
    assert_eq!(copied.bytes, whole - held, "only what was missing travelled");
    assert_eq!(seen.last(), Some(&(whole, whole)));
    same_tree(&pc_game, &shelf.join("Testgame v1.1"));
    // The old version is untouched, and no part folder is left.
    assert_eq!(fs::read(shelf.join("Testgame v1.0/Testgame.exe")).unwrap(), [b'M', b'Z', 3]);
    assert!(!part.exists());
    // A folder of that name is never overwritten.
    assert!(session(host, |ch| gamecopy::pull(ch, &game, &shelf, "Testgame v1.1", &mut |_: u64, _: u64| {})).is_err());
}

#[test]
fn a_version_goes_to_the_computers_game_folder() {
    let mine = temp("hh-source").join("Testgame v1.2");
    make_game(&mine, 9);
    let inbox = temp("pc-games");
    let host: &'static Pc = Box::leak(Box::new(Pc { game: temp("unused"), inbox: inbox.clone() }));
    let game = GameRef { key: "title:testgame".into(), title: "Testgame".into() };
    let sent = session(host, |ch| gamecopy::push(ch, &game, &mine, "Testgame v1.2", Some("1.2".into()), &mut |_: u64, _: u64| {}).unwrap());
    assert_eq!(sent.folder, inbox.join("Testgame v1.2"));
    same_tree(&mine, &inbox.join("Testgame v1.2"));
}

#[test]
fn a_computer_cannot_name_files_outside_the_folder() {
    let pc_game = temp("evil");
    fs::write(pc_game.join("ok.txt"), b"ok").unwrap();
    let host: &'static Pc = Box::leak(Box::new(Pc { game: pc_game, inbox: temp("evil-inbox") }));
    let game = GameRef { key: "title:testgame".into(), title: "Testgame".into() };
    // Asking for a path that leaves the folder is refused by the computer.
    let refused = session(host, |ch| {
        ch.send_json(&Request::GameFileGet { game: game.clone(), path: "../evil-inbox/x".into(), offset: 0 }).unwrap();
        ch.recv_json::<droidtop_agent_core::proto::Response>().unwrap()
    });
    assert!(matches!(refused, droidtop_agent_core::proto::Response::Error { .. }), "{refused:?}");
}

#[cfg(unix)]
#[test]
fn a_file_request_cannot_follow_symlinks_even_inside_a_paired_game() {
    let source = temp("source-links");
    let outside = temp("outside-links");
    fs::write(outside.join("private.dat"), b"fixture-secret").unwrap();
    std::os::unix::fs::symlink(outside.join("private.dat"), source.join("link.dat")).unwrap();
    std::os::unix::fs::symlink(&outside, source.join("linked-dir")).unwrap();
    let host: &'static Pc = Box::leak(Box::new(Pc { game: source.clone(), inbox: temp("link-inbox") }));
    let game = GameRef { key: "title:testgame".into(), title: "Testgame".into() };
    assert!(gamecopy::describe(&source, None).unwrap().files.is_empty());
    for path in ["link.dat", "linked-dir/private.dat"] {
        let refusal = session(host, |ch| {
            ch.send_json(&Request::GameFileGet { game: game.clone(), path: path.into(), offset: 0 }).unwrap();
            ch.recv_json::<droidtop_agent_core::proto::Response>().unwrap()
        });
        assert!(matches!(refusal, droidtop_agent_core::proto::Response::Error { .. }));
    }
}

#[test]
fn an_unbound_partial_or_missing_drive_is_not_used() {
    let source = temp("unbound-source");
    make_game(&source, 2);
    let shelf = temp("unbound-shelf");
    let old = shelf.join(format!("Fixture{PART}"));
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("leftover"), b"do not touch").unwrap();
    let host: &'static Pc = Box::leak(Box::new(Pc { game: source, inbox: temp("unbound-inbox") }));
    let game = GameRef { key: "title:testgame".into(), title: "Testgame".into() };
    assert!(session(host, |ch| gamecopy::pull(ch, &game, &shelf, "Fixture", &mut |_, _| {})).is_err());
    assert_eq!(fs::read(old.join("leftover")).unwrap(), b"do not touch");
    let absent = shelf.join("unmounted");
    assert!(session(host, |ch| gamecopy::pull(ch, &game, &absent, "Missing", &mut |_, _| {})).is_err());
    assert!(!absent.exists());
}

#[test]
fn a_push_retries_only_the_authenticated_partial_and_checks_complete_files() {
    let mine = temp("push-retry").join("Testgame v1.2");
    make_game(&mine, 19);
    let inbox = temp("push-retry-inbox");
    let host: &'static Pc = Box::leak(Box::new(Pc { game: temp("push-retry-unused"), inbox: inbox.clone() }));
    let game = GameRef { key: "title:testgame".into(), title: "Testgame".into() };
    let pc_key = DeviceKey::generate();
    let hh_key = DeviceKey::generate();
    let folder = gamecopy::describe(&mine, Some("1.2".into())).unwrap();

    // Stop after the first file is accepted. The receiver's file and transfer identity are real.
    session_as(host, &pc_key, &hh_key, |ch| {
        use droidtop_agent_core::proto::Response;
        ch.send_json(&Request::GamePutStart { game: game.clone(), folder: folder.clone() }).unwrap();
        assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::GamePutHave { .. }));
        let item = &folder.files[0];
        ch.send_json(&Request::GameFilePut { game: game.clone(), path: item.path.clone() }).unwrap();
        gamecopy::send_file(ch, &mine, &item.path, 0).unwrap();
        assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Ok));
    });
    let part = inbox.join(format!("Testgame v1.2{PART}"));
    assert!(!inbox.join("Testgame v1.2").exists());
    assert!(session_as(host, &pc_key, &DeviceKey::generate(), |ch| gamecopy::push(
        ch,
        &game,
        &mine,
        "Testgame v1.2",
        Some("1.2".into()),
        &mut |_, _| {}
    ))
    .unwrap_err()
    .to_string()
    .contains("another device"));

    let first = &folder.files[0];
    let staged = part.join(&first.path);
    let stamp = fs::metadata(&staged).unwrap().modified().unwrap();
    fs::write(&staged, b"bad").unwrap();
    fs::File::options().write(true).open(&staged).unwrap().set_modified(stamp).unwrap();
    assert!(session_as(host, &pc_key, &hh_key, |ch| gamecopy::push(ch, &game, &mine, "Testgame v1.2", Some("1.2".into()), &mut |_, _| {}))
        .unwrap_err()
        .to_string()
        .contains("arrived damaged"));
    assert!(!staged.exists());

    let copied =
        session_as(host, &pc_key, &hh_key, |ch| gamecopy::push(ch, &game, &mine, "Testgame v1.2", Some("1.2".into()), &mut |_, _| {}))
            .unwrap();
    assert_eq!(copied.folder, inbox.join("Testgame v1.2"));
    same_tree(&mine, &copied.folder);
}

#[test]
fn one_rom_is_selected_and_verified_both_ways() {
    let console = temp("pc-roms");
    let selected = console.join("Selected.sfc");
    let bytes: Vec<u8> = (0..2_500_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(&selected, &bytes).unwrap();
    fs::write(console.join("Sibling.sfc"), b"other game").unwrap();
    fs::write(console.join("Selected.srm"), b"separate save").unwrap();
    let inbox = temp("pc-rom-inbox");
    fs::create_dir(inbox.join("snes")).unwrap();
    let shelf = temp("hh-roms");
    let host: &'static Pc = Box::leak(Box::new(Pc { game: console.clone(), inbox: inbox.clone() }));
    let game = GameRef { key: "rom:snes/selected".into(), title: "Selected".into() };
    let legacy = GameRef { key: "rom:snes/legacy".into(), title: "Legacy".into() };
    let pc = DeviceKey::generate();
    let hh = DeviceKey::generate();
    session_as(host, &pc, &hh, |ch| {
        ch.send_json(&Request::GameFiles { game: game.clone() }).unwrap();
        match ch.recv_json::<Response>().unwrap() {
            Response::GameFiles { folder } => {
                assert_eq!(folder.files.len(), 1);
                assert_eq!(folder.files[0].path, "Selected.sfc");
                assert_eq!(folder.bytes(), bytes.len() as u64);
            }
            other => panic!("expected manifest, got {other:?}"),
        }
        for (g, path) in [(&game, "Sibling.sfc"), (&game, "Selected.srm"), (&legacy, "Sibling.sfc")] {
            ch.send_json(&Request::GameFileGet { game: g.clone(), path: path.into(), offset: 0 }).unwrap();
            assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Error { .. }));
        }
        ch.send_json(&Request::GameFiles { game: legacy.clone() }).unwrap();
        assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Error { .. }));
        assert!(gamecopy::pull_expected(ch, &game, &shelf, "Selected", Some("1.0"), &mut |_, _| {}).is_err());
        assert_eq!(fs::read_dir(&shelf).unwrap().count(), 0);
    });
    session_as(host, &pc, &hh, |ch| {
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = gamecopy::pull_expected(ch, &game, &shelf, "Selected", Some("1.1"), &mut |done, _| {
                assert!(done < 1_000_000, "fixture interruption");
            });
        }));
        assert!(interrupted.is_err());
    });
    let held = fs::metadata(shelf.join(format!("Selected{PART}/Selected.sfc"))).unwrap().len();
    let copied =
        session_as(host, &pc, &hh, |ch| gamecopy::pull_expected(ch, &game, &shelf, "Selected", Some("1.1"), &mut |_, _| {}).unwrap());
    assert_eq!(copied.bytes, bytes.len() as u64 - held);
    assert_eq!(copied.files, 1);
    assert_eq!(fs::read(copied.folder.join("Selected.sfc")).unwrap(), bytes);
    assert_eq!(fs::read_dir(&copied.folder).unwrap().count(), 1);
    let source = GameSource::SingleFile { path: copied.folder.join("Selected.sfc"), version: Some("1.1".into()) };
    let sent = session_as(host, &pc, &hh, |ch| gamecopy::push_source(ch, &game, &source, "Selected", &mut |_, _| {}).unwrap());
    assert_eq!(sent.folder, inbox.join("snes/Selected"));
    assert_eq!(fs::read(sent.folder.join("Selected.sfc")).unwrap(), bytes);
    assert_eq!(fs::read_dir(sent.folder).unwrap().count(), 1);

    // A hostile old client must not place a second file in the selected ROM.
    let mut unrelated = gamecopy::describe(&console, None).unwrap();
    unrelated.name = "Another".into();
    session_as(host, &pc, &hh, |ch| {
        ch.send_json(&Request::GamePutStart { game: game.clone(), folder: unrelated }).unwrap();
        assert!(matches!(ch.recv_json::<Response>().unwrap(), Response::Error { .. }));
    });
    assert_eq!(fs::read_dir(inbox.join("snes")).unwrap().count(), 1);
}
