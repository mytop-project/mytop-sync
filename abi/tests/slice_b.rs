//! Slice B through the C functions a program calls (mytop-project/tracker#1041): a game copied with progress events,
//! the library's own server answering a session on the LAN until its cancel handle fires, letters through a folder
//! share, share keys, the app offer store, and comparison pairing's handles.

use std::ffi::{c_char, c_void, CStr, CString};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use onii_sync::*;
use serde_json::{json, Value};

fn call_events(method: &str, params: Value, events: OniiSyncEventFn, ctx: *mut c_void) -> (i32, Value) {
    let name = CString::new(method).unwrap();
    let params = serde_json::to_vec(&params).unwrap();
    let mut out = OniiSyncBuf { ptr: std::ptr::null_mut(), len: 0, cap: 0 };
    let code = unsafe { onii_sync_call_events(name.as_ptr(), params.as_ptr(), params.len(), events, ctx, &mut out) };
    let value = if out.ptr.is_null() {
        Value::Null
    } else {
        serde_json::from_slice(unsafe { std::slice::from_raw_parts(out.ptr, out.len) }).unwrap()
    };
    unsafe { onii_sync_buf_free(out) };
    (code, value)
}

fn call(method: &str, params: Value) -> (i32, Value) {
    call_events(method, params, None, std::ptr::null_mut())
}

fn ok(method: &str, params: Value) -> Value {
    let (code, value) = call(method, params);
    assert_eq!(code, ONII_SYNC_OK, "{method} failed: {value}");
    value
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("onii-sync-slice-b-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open_store(name: &str) -> (u64, String) {
    let dir = folder(name);
    let opened =
        ok("store.open", json!({ "dirs": { "config": dir.join("config"), "data": dir.join("data"), "computer": dir.join("computer") } }));
    (opened["store"].as_u64().unwrap(), opened["peer"].as_str().unwrap().to_owned())
}

/// Two stores that trust each other: the computer's and the handheld's.
fn paired(name: &str) -> ((u64, String), (u64, String)) {
    let (computer, computer_id) = open_store(&format!("{name}-computer"));
    let (handheld, handheld_id) = open_store(&format!("{name}-handheld"));
    ok("store.add_device", json!({ "store": computer, "peer": handheld_id, "name": "the handheld", "kind": "handheld" }));
    ok("store.add_device", json!({ "store": handheld, "peer": computer_id, "name": "the computer", "kind": "computer" }));
    ((computer, computer_id), (handheld, handheld_id))
}

unsafe extern "C" fn read(ctx: *mut c_void, buf: *mut u8, cap: usize) -> i64 {
    let stream = &mut *(ctx as *mut TcpStream);
    match stream.read(std::slice::from_raw_parts_mut(buf, cap)) {
        Ok(n) => n as i64,
        Err(_) => -1,
    }
}

unsafe extern "C" fn write(ctx: *mut c_void, data: *const u8, len: usize) -> i64 {
    let stream = &mut *(ctx as *mut TcpStream);
    match stream.write(std::slice::from_raw_parts(data, len)) {
        Ok(n) => n as i64,
        Err(_) => -1,
    }
}

unsafe extern "C" fn close(ctx: *mut c_void) {
    drop(Box::from_raw(ctx as *mut TcpStream));
}

fn stream(s: TcpStream) -> u64 {
    let mut handle = 0;
    let code =
        unsafe { onii_sync_stream_new(Some(read), Some(write), Box::into_raw(Box::new(s)) as *mut c_void, Some(close), &mut handle) };
    assert_eq!(code, ONII_SYNC_OK);
    handle
}

/// The game folder the test computer offers.
static GAME: OnceLock<PathBuf> = OnceLock::new();

unsafe extern "C" fn answer(_ctx: *mut c_void, method: *const c_char, _params: *const u8, _len: usize, reply: *mut OniiSyncBuf) -> i32 {
    let answer = match CStr::from_ptr(method).to_str().unwrap() {
        "host.name" => json!("the computer"),
        "host.offers" => json!({ "library": true, "saves": true }),
        "host.library_pull" => json!({ "changes": [], "seq": 0 }),
        "host.game_source" => match GAME.get() {
            Some(path) => json!({ "kind": "folder", "path": path, "version": "1.0" }),
            None => Value::Null,
        },
        _ => return ONII_SYNC_UNSUPPORTED,
    };
    let bytes = serde_json::to_vec(&answer).unwrap();
    onii_sync_buf_set(reply, bytes.as_ptr(), bytes.len())
}

fn host() -> u64 {
    let mut host = 0;
    assert_eq!(unsafe { onii_sync_host_new(Some(answer), std::ptr::null_mut(), None, &mut host) }, ONII_SYNC_OK);
    host
}

/// Events a call reported, as (name, details).
type Seen = Mutex<Vec<(String, Value)>>;

unsafe extern "C" fn record(ctx: *mut c_void, event: *const c_char, data: *const u8, len: usize) {
    let seen = &*(ctx as *const Seen);
    let details = serde_json::from_slice(std::slice::from_raw_parts(data, len)).unwrap_or(Value::Null);
    seen.lock().unwrap().push((CStr::from_ptr(event).to_str().unwrap().to_owned(), details));
}

#[test]
fn a_game_copies_with_progress_events() {
    let game_dir = folder("game");
    std::fs::write(game_dir.join("game.exe"), vec![7u8; 300_000]).unwrap();
    std::fs::create_dir_all(game_dir.join("data")).unwrap();
    std::fs::write(game_dir.join("data").join("level1.pak"), b"level one").unwrap();
    GAME.set(game_dir).unwrap();

    let ((computer, computer_id), (handheld, _)) = paired("copy");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = listener.local_addr().unwrap();
    let host = host();
    let server = std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        ok("serve", json!({ "store": computer, "host": host, "stream": stream(s) }))
    });
    let opened =
        ok("session.open_stream", json!({ "store": handheld, "peer": computer_id, "stream": stream(TcpStream::connect(at).unwrap()) }));
    let session = opened["session"].as_u64().unwrap();
    let game = json!({ "key": "title:a test game", "title": "A Test Game" });

    let manifest = ok("session.game_describe", json!({ "session": session, "game": game }));
    assert_eq!(manifest["files"].as_array().unwrap().len(), 2, "{manifest}");
    assert_eq!(manifest["version"], json!("1.0"));

    let parent = folder("games-here");
    let seen: Seen = Mutex::new(Vec::new());
    let (code, copied) = call_events(
        "session.game_pull",
        json!({ "session": session, "game": game, "parent": parent, "folder": "A Test Game", "manifest": manifest }),
        Some(record),
        &seen as *const Seen as *mut c_void,
    );
    assert_eq!(code, ONII_SYNC_OK, "{copied}");
    assert_eq!(copied["files"], json!(2));
    assert_eq!(std::fs::read(parent.join("A Test Game").join("data").join("level1.pak")).unwrap(), b"level one");
    let seen = seen.into_inner().unwrap();
    assert!(seen.iter().all(|(name, _)| name == "progress"), "{seen:?}");
    let (_, last) = seen.last().expect("progress was reported");
    assert_eq!(last["done"], last["total"]);
    assert_eq!(last["total"], json!(300_000 + 9));

    ok("session.bye", json!({ "session": session }));
    server.join().unwrap();
    for h in [session, host, computer, handheld] {
        onii_sync_release(h);
    }
}

#[test]
fn the_librarys_server_answers_on_the_lan_until_cancelled() {
    let ((computer, computer_id), (handheld, handheld_id)) = paired("server");
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let host = host();
    let cancel = ok("cancel.new", json!({}))["cancel"].as_u64().unwrap();
    let seen: &'static Seen = Box::leak(Box::new(Mutex::new(Vec::new())));
    let server = std::thread::spawn(move || {
        call_events(
            "server.start",
            json!({ "store": computer, "host": host, "cancel": cancel, "port": port, "discovery": false, "wireguard": false }),
            Some(record),
            seen as *const Seen as *mut c_void,
        )
    });
    let started = Instant::now();
    while !seen.lock().unwrap().iter().any(|(name, _)| name == "listening") {
        assert!(started.elapsed() < Duration::from_secs(20), "the server never said it was listening");
        std::thread::sleep(Duration::from_millis(50));
    }

    let opened = ok("session.connect", json!({ "store": handheld, "peer": computer_id, "addresses": [format!("127.0.0.1:{port}")] }));
    assert_eq!(opened["name"], json!("the computer"));
    let session = opened["session"].as_u64().unwrap();
    let response = ok("session.request", json!({ "session": session, "request": { "t": "library_pull", "since": 0 } }));
    assert_eq!(response["t"], json!("library_changes"), "{response}");
    ok("session.bye", json!({ "session": session }));
    while !seen.lock().unwrap().iter().any(|(name, _)| name == "session_ended") {
        assert!(started.elapsed() < Duration::from_secs(20), "the session never ended");
        std::thread::sleep(Duration::from_millis(50));
    }
    let ended = seen.lock().unwrap().iter().find(|(name, _)| name == "session_ended").unwrap().1.clone();
    assert_eq!(ended["peer"], json!(handheld_id));

    ok("cancel.fire", json!({ "cancel": cancel }));
    let (code, answer) = server.join().unwrap();
    assert_eq!(code, ONII_SYNC_OK, "{answer}");
    for h in [session, host, cancel, computer, handheld] {
        onii_sync_release(h);
    }
}

#[test]
fn letters_through_a_folder_share() {
    let ((computer, computer_id), (handheld, handheld_id)) = paired("mailbox");
    let root = folder("share");
    let share = ok("share.open", json!({ "kind": "folder", "path": root }))["share"].as_u64().unwrap();
    let payload = ok("mailbox.pack", json!({ "envelope": { "kind": "library", "changes": [] }, "contents": [] }))["payload"].clone();
    ok("mailbox.post", json!({ "share": share, "store": handheld, "to": computer_id, "payload": payload }));
    let got = ok("mailbox.collect", json!({ "share": share, "store": computer }));
    let letters = got["letters"].as_array().unwrap();
    assert_eq!(letters.len(), 1, "{got}");
    assert_eq!(letters[0]["from"], json!(handheld_id));
    let opened = ok("mailbox.unpack", json!({ "payload": letters[0]["payload"] }));
    assert_eq!(opened["envelope"]["kind"], json!("library"));
    ok("mailbox.remove", json!({ "share": share, "path": letters[0]["path"] }));
    assert_eq!(ok("mailbox.collect", json!({ "share": share, "store": computer }))["letters"], json!([]));
    assert_eq!(call("share.open", json!({ "kind": "folder", "path": root.join("not-there") })).0, ONII_SYNC_ERR_FAILED);
    for h in [share, computer, handheld] {
        onii_sync_release(h);
    }
}

#[test]
fn share_keys_lock_and_open() {
    let ring = ok("keyring.new", json!({}))["keyring"].as_u64().unwrap();
    let public = ok("keyring.generate", json!({ "keyring": ring }))["public_key"].as_str().unwrap().to_owned();
    assert_eq!(ok("keyring.public_keys", json!({ "keyring": ring })), json!([public]));
    let plain = "c2F2ZSBmaWxl"; // "save file"
    let locked = ok("keyring.lock", json!({ "keyring": ring, "plain": plain }))["bytes"].clone();
    assert_eq!(ok("locked.is_locked", json!({ "bytes": locked })), json!(true));
    assert_eq!(ok("keyring.open", json!({ "keyring": ring, "bytes": locked }))["plain"], json!(plain));
    let text = ok("keyring.to_text", json!({ "keyring": ring }))["text"].clone();
    let copy = ok("keyring.from_text", json!({ "text": text }))["keyring"].as_u64().unwrap();
    assert_eq!(ok("keyring.merge", json!({ "keyring": ring, "other": copy }))["added"], json!(0));
    assert_eq!(ok("keyring.merge", json!({ "keyring": ring, "other": ring }))["added"], json!(0));
    assert_eq!(call("keyring.lock", json!({ "keyring": ring, "plain": "not base64!" })).0, ONII_SYNC_ERR_ARGUMENT);
    for h in [ring, copy] {
        onii_sync_release(h);
    }
}

#[test]
fn the_app_offer_store_keeps_what_this_device_offered() {
    let (_, peer) = open_store("apps-peer");
    let apps = ok("apps.open", json!({ "root": folder("apps") }))["apps"].as_u64().unwrap();
    let id = ok("apps.new_id", json!({})).as_str().unwrap().to_owned();
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    let offer = json!({
        "id": id, "package": "org.example.app", "label": "Example", "version_code": 3,
        "files": [{ "path": "base.apk", "size": 4, "sha256": "0".repeat(64) }], "made_ms": now_ms,
    });
    ok("apps.keep_outgoing", json!({ "apps": apps, "peer": peer, "peer_name": "the handheld", "offer": offer }));
    let kept = ok("apps.outgoing", json!({ "apps": apps }));
    assert_eq!(kept.as_array().unwrap().len(), 1, "{kept}");
    assert_eq!(kept[0]["offer"]["package"], json!("org.example.app"));
    assert_eq!(ok("apps.outgoing_for", json!({ "apps": apps, "peer": peer }))[0]["id"], json!(id));
    onii_sync_release(apps);
}

#[test]
fn a_comparison_stops_when_cancelled() {
    let (store, _) = open_store("compare");
    let cancel = ok("cancel.new", json!({}))["cancel"].as_u64().unwrap();
    ok("cancel.fire", json!({ "cancel": cancel }));
    // A pick that was cancelled before it began never dials.
    let offer = json!({ "id": "0".repeat(64), "name": "nowhere", "port": 9, "program": "pythia" });
    let (code, error) = call("pair.pick", json!({ "store": store, "offer": offer, "address": "127.0.0.1:9", "cancel": cancel }));
    assert_eq!(code, ONII_SYNC_ERR_CANCELLED, "{error}");
    assert_eq!(call("pair.finish", json!({ "store": store, "comparison": 999_999_999, "same": true })).0, ONII_SYNC_ERR_ARGUMENT);
    for h in [cancel, store] {
        onii_sync_release(h);
    }
}
