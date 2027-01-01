//! The interface end to end, through the C functions a program calls: two stores, a host answering one of them,
//! a session over a stream the test opened, a request and its answer.

use std::ffi::{c_char, c_void, CStr, CString};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;

use onii_sync::*;
use serde_json::{json, Value};

fn call(method: &str, params: Value) -> (i32, Value) {
    let name = CString::new(method).unwrap();
    let params = serde_json::to_vec(&params).unwrap();
    let mut out = OniiSyncBuf { ptr: std::ptr::null_mut(), len: 0, cap: 0 };
    let code = unsafe { onii_sync_call(name.as_ptr(), params.as_ptr(), params.len(), &mut out) };
    let value = if out.ptr.is_null() {
        Value::Null
    } else {
        serde_json::from_slice(unsafe { std::slice::from_raw_parts(out.ptr, out.len) }).unwrap()
    };
    unsafe { onii_sync_buf_free(out) };
    (code, value)
}

fn ok(method: &str, params: Value) -> Value {
    let (code, value) = call(method, params);
    assert_eq!(code, ONII_SYNC_OK, "{method} failed: {value}");
    value
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("onii-sync-test-{}-{name}", std::process::id()));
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

unsafe extern "C" fn answer(_ctx: *mut c_void, method: *const c_char, _params: *const u8, _len: usize, reply: *mut OniiSyncBuf) -> i32 {
    let answer = match CStr::from_ptr(method).to_str().unwrap() {
        "host.name" => json!("the computer"),
        "host.offers" => json!({ "library": true, "saves": true }),
        "host.library_pull" => json!({ "changes": [], "seq": 0 }),
        _ => return ONII_SYNC_UNSUPPORTED,
    };
    let bytes = serde_json::to_vec(&answer).unwrap();
    onii_sync_buf_set(reply, bytes.as_ptr(), bytes.len())
}

#[test]
fn a_session_over_a_programs_stream_reaches_its_host() {
    let (computer, computer_id) = open_store("computer");
    let (handheld, handheld_id) = open_store("handheld");
    ok("store.add_device", json!({ "store": computer, "peer": handheld_id, "name": "the handheld", "kind": "handheld" }));
    ok("store.add_device", json!({ "store": handheld, "peer": computer_id, "name": "the computer", "kind": "computer" }));
    assert_eq!(ok("store.is_trusted", json!({ "store": computer, "peer": handheld_id })), json!(true));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = listener.local_addr().unwrap();
    let mut host = 0;
    assert_eq!(unsafe { onii_sync_host_new(Some(answer), std::ptr::null_mut(), None, &mut host) }, ONII_SYNC_OK);
    let server = std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        ok("serve", json!({ "store": computer, "host": host, "stream": stream(s) }))
    });

    let opened =
        ok("session.open_stream", json!({ "store": handheld, "peer": computer_id, "stream": stream(TcpStream::connect(at).unwrap()) }));
    assert_eq!(opened["name"], json!("the computer"));
    let session = opened["session"].as_u64().unwrap();
    let response = ok("session.request", json!({ "session": session, "request": { "t": "library_pull", "since": 0 } }));
    assert_eq!(response["t"], json!("library_changes"), "{response}");
    // Raw file exchanges stay inside the library.
    assert_eq!(call("session.request", json!({ "session": session, "request": { "t": "bye" } })).0, ONII_SYNC_ERR_ARGUMENT);
    ok("session.bye", json!({ "session": session }));

    assert_eq!(server.join().unwrap()["peer"], json!(handheld_id));
    for h in [session, host, computer, handheld] {
        onii_sync_release(h);
    }
}

#[test]
fn errors_say_what_went_wrong() {
    let (code, error) = call("no.such.method", json!({}));
    assert_eq!(code, ONII_SYNC_ERR_UNKNOWN_METHOD);
    assert_eq!(error["kind"], json!("unknown_method"));
    let (code, error) = call("store.devices", json!({ "store": 999_999_999 }));
    assert_eq!(code, ONII_SYNC_ERR_ARGUMENT, "{error}");
    let cancel = ok("cancel.new", json!({}))["cancel"].as_u64().unwrap();
    assert_eq!(call("store.devices", json!({ "store": cancel })).0, ONII_SYNC_ERR_ARGUMENT);
    onii_sync_release(cancel);
    assert_eq!(unsafe { onii_sync_has_method(c"session.request".as_ptr()) }, 1);
    assert_eq!(unsafe { onii_sync_has_method(c"host.name".as_ptr()) }, 0);
}

#[test]
fn a_library_in_memory() {
    let library = ok("library.open", json!({}))["library"].as_u64().unwrap();
    let records = ok("library.records", json!({ "library": library }));
    assert_eq!(records["seq"], json!(0));
    assert_eq!(ok("library.changes_since", json!({ "library": library, "since": 0 }))["changes"], json!([]));
    assert_eq!(ok("library.title_key", json!({ "title": "Half-Life 2" })), json!(droidtop_agent_core::library::title_key("Half-Life 2")));
    assert_eq!(call("library.save", json!({ "library": library })).0, ONII_SYNC_ERR_ARGUMENT);
    onii_sync_release(library);
}
