//! `server.start`'s paths away from the LAN, through the C functions a program calls (mytop-project/tracker#1041,
//! slice B; tested while Droidtop Agent moves onto the library, #1035): a session through direct WireGuard, a stream a
//! tunnel carries handed to the program's loopback port, a session through a relay, and rendezvous taking in settings
//! saved while the server runs and finding this computer's address by STUN on the WireGuard socket.
//!
//! The server always takes WireGuard's fixed port (47611), so these tests take turns.

use std::ffi::{c_char, c_void, CStr, CString};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use droidtop_agent_core::channel::Channel;
use droidtop_agent_core::client::{hello_on, Link};
use droidtop_agent_core::keys::{DeviceKey, PeerId};
use droidtop_agent_core::tunnel::{self, WG_PORT};
use droidtop_agent_relay::{Bridge, Relay};
use onii_sync::*;
use serde_json::{json, Value};

static TURNS: Mutex<()> = Mutex::new(());

fn turn() -> MutexGuard<'static, ()> {
    TURNS.lock().unwrap_or_else(|e| e.into_inner())
}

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

fn ok(method: &str, params: Value) -> Value {
    let (code, value) = call_events(method, params, None, std::ptr::null_mut());
    assert_eq!(code, ONII_SYNC_OK, "{method} failed: {value}");
    value
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("onii-sync-server-paths-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config")).unwrap();
    dir
}

/// The computer's store, with rendezvous off unless a test turns it on (a fresh store would use Syncthing's servers),
/// trusting `handheld`.
fn computer(name: &str, handheld: &DeviceKey) -> (u64, PeerId, PathBuf) {
    let dir = folder(name);
    std::fs::write(dir.join("config").join("settings.json"), r#"{"rendezvous": false}"#).unwrap();
    let opened =
        ok("store.open", json!({ "dirs": { "config": dir.join("config"), "data": dir.join("data"), "computer": dir.join("computer") } }));
    let store = opened["store"].as_u64().unwrap();
    let id = PeerId::from_hex(opened["peer"].as_str().unwrap()).unwrap();
    ok("store.add_device", json!({ "store": store, "peer": handheld.peer_id().to_hex(), "name": "the handheld", "kind": "handheld" }));
    (store, id, dir)
}

/// A host that offers its library (empty) and leaves every other answer to the library's defaults.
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

fn host() -> u64 {
    let mut out = 0;
    assert_eq!(unsafe { onii_sync_host_new(Some(answer), std::ptr::null_mut(), None, &mut out) }, ONII_SYNC_OK);
    out
}

type Seen = Mutex<Vec<(String, Value)>>;

unsafe extern "C" fn record(ctx: *mut c_void, event: *const c_char, data: *const u8, len: usize) {
    let seen = &*(ctx as *const Seen);
    let value: Value = serde_json::from_slice(std::slice::from_raw_parts(data, len)).unwrap_or(Value::Null);
    seen.lock().unwrap().push((CStr::from_ptr(event).to_string_lossy().into_owned(), value));
}

/// A running `server.start`: its events, and how to stop it.
struct Running {
    seen: &'static Seen,
    cancel: u64,
    thread: Option<JoinHandle<(i32, Value)>>,
}

impl Running {
    fn start(store: u64, options: Value) -> Running {
        let host = host();
        let cancel = ok("cancel.new", json!({}))["cancel"].as_u64().unwrap();
        let seen: &'static Seen = Box::leak(Box::new(Mutex::new(Vec::new())));
        let lan = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut params = json!({ "store": store, "host": host, "cancel": cancel, "port": lan, "discovery": false, "wireguard": true });
        if let Value::Object(extra) = options {
            params.as_object_mut().unwrap().extend(extra);
        }
        let thread = thread::spawn(move || {
            let answer = call_events("server.start", params, Some(record), seen as *const Seen as *mut c_void);
            onii_sync_release(host);
            answer
        });
        let running = Running { seen, cancel, thread: Some(thread) };
        running.wait_for("listening", |_| true);
        running
    }

    /// The first event named `name` that `matches`, waiting up to 30 s.
    fn wait_for(&self, name: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let started = Instant::now();
        loop {
            if let Some((_, v)) = self.seen.lock().unwrap().iter().find(|(n, v)| n == name && matches(v)) {
                return v.clone();
            }
            let all = self.seen.lock().unwrap().clone();
            assert!(started.elapsed() < Duration::from_secs(30), "no {name} event; the server said {all:?}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn stop(mut self) {
        ok("cancel.fire", json!({ "cancel": self.cancel }));
        let (code, answer) = self.thread.take().unwrap().join().unwrap();
        assert_eq!(code, ONII_SYNC_OK, "{answer}");
        onii_sync_release(self.cancel);
    }
}

/// The handheld's side of one session through a tunnel: hello, one request, goodbye.
fn handheld_session(key: &DeviceKey, computer: &PeerId, stream: tunnel::TunnelStream) {
    let mut ch = Channel::connect(Link::Tunnel(stream), key, computer).unwrap();
    hello_on(&mut ch, key, "the handheld").unwrap();
    ch.send_json(&json!({ "t": "library_pull", "since": 0 })).unwrap();
    let answer: Value = ch.recv_json().unwrap();
    assert_eq!(answer["t"], json!("library_changes"), "{answer}");
    ch.send_json(&json!({ "t": "bye" })).unwrap();
}

fn loopback_wireguard() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, WG_PORT))
}

#[test]
fn a_session_and_a_carried_stream_come_through_direct_wireguard() {
    let _turn = turn();
    let handheld = DeviceKey::generate();
    let (store, computer_id, _dir) = computer("wireguard", &handheld);
    let program = TcpListener::bind("127.0.0.1:0").unwrap();
    let carry_port = program.local_addr().unwrap().port();
    let running = Running::start(store, json!({ "carry": { "port": carry_port, "token": "the program's token" } }));

    // A plain session: the handheld's tunnel to the computer's WireGuard socket, answered by the program's host.
    let stream = tunnel::connect(&handheld, &computer_id, &[loopback_wireguard()], Duration::from_secs(10)).unwrap();
    handheld_session(&handheld, &computer_id, stream);
    let ended = running.wait_for("session_ended", |v| v["via"] == json!("through WireGuard"));
    assert_eq!(ended["peer"], json!(handheld.peer_id().to_hex()));
    assert_eq!(ended["error"], Value::Null, "{ended}");

    // A second call that starts a stream on the tunnel's side link: the library hands it to the program's port.
    let mut stream = tunnel::connect(&handheld, &computer_id, &[loopback_wireguard()], Duration::from_secs(10)).unwrap();
    let side = stream.side().unwrap();
    let datagrams = stream.datagrams().unwrap();
    let mut ch = Channel::connect(Link::Tunnel(stream), &handheld, &computer_id).unwrap();
    hello_on(&mut ch, &handheld, "the handheld").unwrap();
    side.outbound.send(b"the stream's first words".to_vec()).unwrap();

    program.set_nonblocking(false).unwrap();
    let (tcp, _) = program.accept().unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut reader = BufReader::new(tcp.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let header: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(header["token"], json!("the program's token"));
    assert_eq!(header["peer"], json!(handheld.peer_id().to_hex()));
    assert_eq!(header["device"], json!("the handheld"));
    let udp_port = header["udp"].as_u64().unwrap() as u16;
    let mut first = vec![0u8; b"the stream's first words".len()];
    reader.read_exact(&mut first).unwrap();
    assert_eq!(first, b"the stream's first words");

    // Both ways on the side link.
    let mut to_handheld = tcp.try_clone().unwrap();
    to_handheld.write_all(b"the host's answer").unwrap();
    let mut heard = Vec::new();
    while heard.len() < b"the host's answer".len() {
        heard.extend(side.inbound.recv_timeout(Duration::from_secs(10)).unwrap());
    }
    assert_eq!(heard, b"the host's answer");

    // Datagrams: only from the address that first said the token, and both ways once it has.
    let library = SocketAddr::from((Ipv4Addr::LOCALHOST, udp_port));
    let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
    stranger.send_to(b"from a stranger", library).unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    udp.send_to(b"the program's token", library).unwrap();
    thread::sleep(Duration::from_millis(300));
    stranger.send_to(b"from a stranger, again", library).unwrap();
    udp.send_to(b"media to the handheld", library).unwrap();
    let got = datagrams.inbound.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(got, b"media to the handheld", "a datagram from another address went through");
    datagrams.outbound.send(b"media from the handheld".to_vec()).unwrap();
    let mut buf = [0u8; 256];
    let (n, _) = udp.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"media from the handheld");

    running.wait_for("stream", |v| v["message"].as_str().is_some_and(|m| m.contains("watching from away")));
    drop(to_handheld);
    drop(reader);
    drop(tcp);
    let _ = ch.send_json(&json!({ "t": "bye" }));
    drop(ch);
    running.stop();
    onii_sync_release(store);
}

#[test]
fn a_session_comes_through_the_relay() {
    let _turn = turn();
    let handheld = DeviceKey::generate();
    let (store, computer_id, _dir) = computer("relay", &handheld);
    let relay = Relay::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = listener.local_addr().unwrap().to_string();
    let serving = relay.clone();
    thread::spawn(move || droidtop_agent_relay::serve(&serving, listener, &AtomicBool::new(false)));

    let running = Running::start(store, json!({ "relay": at }));
    running.wait_for("relay", |v| v["details"]["connected"] == json!(true));
    assert!(relay.is_connected(&computer_id));

    // The handheld reaches the computer only through the relay: its bridge dials the computer's key, and its tunnel
    // runs to the bridge's local end, which the relay carries to the computer's WireGuard on loopback.
    let bridge = Bridge::connect(at.as_str(), &handheld, vec![computer_id], None, Duration::from_secs(5)).unwrap();
    let endpoint = bridge.dial(&computer_id).unwrap();
    let stream = tunnel::connect(&handheld, &computer_id, &[endpoint], Duration::from_secs(10)).unwrap();
    handheld_session(&handheld, &computer_id, stream);
    let ended = running.wait_for("session_ended", |v| v["via"] == json!("through WireGuard"));
    assert_eq!(ended["peer"], json!(handheld.peer_id().to_hex()));
    assert_eq!(ended["error"], Value::Null, "{ended}");
    running.stop();
    onii_sync_release(store);
}

/// A STUN server that tells every binding request its address is `mapped`.
fn stun_server(mapped: SocketAddr) -> SocketAddr {
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let at = udp.local_addr().unwrap();
    thread::spawn(move || {
        let mut buf = [0u8; 1500];
        while let Ok((n, from)) = udp.recv_from(&mut buf) {
            if n < 20 || buf[0..2] != [0x00, 0x01] {
                continue;
            }
            let SocketAddr::V4(m) = mapped else { continue };
            let cookie = [0x21u8, 0x12, 0xa4, 0x42];
            let mut reply = vec![0x01, 0x01, 0x00, 0x0c];
            reply.extend_from_slice(&cookie);
            reply.extend_from_slice(&buf[8..20]);
            reply.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
            reply.extend_from_slice(&(m.port() ^ 0x2112).to_be_bytes());
            for (b, c) in m.ip().octets().iter().zip(cookie) {
                reply.push(b ^ c);
            }
            let _ = udp.send_to(&reply, from);
        }
    });
    at
}

#[test]
fn rendezvous_takes_in_settings_saved_later_and_finds_the_address_by_stun() {
    let _turn = turn();
    let handheld = DeviceKey::generate();
    let (store, _, dir) = computer("rendezvous", &handheld);
    let mapped = SocketAddr::from(([203, 0, 113, 7], 40000));
    let stun = stun_server(mapped);
    let running = Running::start(store, json!({}));

    // Another copy of the program turns rendezvous on while the server runs. No discovery server answers here (a port
    // nothing listens on), so the announcement fails, but the STUN keepalive on the WireGuard socket finds the address.
    let settings = json!({ "rendezvous": true, "stun_servers": [stun.to_string()], "discovery_servers": ["https://127.0.0.1:9/"] });
    std::fs::write(dir.join("config").join("settings.json"), settings.to_string()).unwrap();
    let status = running.wait_for("rendezvous", |v| v["mapped"] == json!(mapped.to_string()));
    assert!(status["disco"].as_str().is_some_and(|d| !d.is_empty()), "{status}");
    let kept: Value = serde_json::from_slice(&std::fs::read(dir.join("data").join("rendezvous.json")).unwrap()).unwrap();
    assert_eq!(kept["mapped"], json!(mapped.to_string()));
    running.stop();
    onii_sync_release(store);
}
