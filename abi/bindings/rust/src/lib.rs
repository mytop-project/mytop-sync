//! mytop-sync called in the shared library libonii-sync (mytop-project/tracker#1041) instead of compiled into each
//! program. The data comes from [`types`] (onii-sync-types) with the names programs already use; what is done with
//! it runs in the library.
//!
//! Call [`library_problem`] once at start: it says whether the installed library is new enough for this wrapper,
//! so the program can tell the person to update instead of failing later.

use std::ffi::{c_char, c_void, CStr, CString};
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use onii_sync_sys as sys;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use onii_sync_types as types;
use types::context::{ContextDecl, Merge, RecordChange, Records};
use types::copy::{Copy, CopyFile};
use types::keys::PeerId;
use types::library::{Change, Cursor, GameRecord, Marks, ScannedGame};
use types::pairing::Kind;
use types::proto::{GameRef, Offer, Request, Response};
use types::saves::{Roots, SaveSpec};
use types::savesync::{Outcome, Side};
use types::store::{Device, Settings};

/// The oldest library this wrapper works with, as `major << 16 | minor << 8 | patch`.
pub const REQUIRED_VERSION: u32 = 0x00_06_01; // 0.6.1

/// The installed library's version, as `(major, minor, patch)`.
pub fn library_version() -> (u8, u8, u8) {
    let v = unsafe { sys::onii_sync_version() };
    ((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

/// The message a program shows instead of starting when the installed library is too old (tracker #1035, 7.4),
/// or None when it is new enough.
pub fn library_problem(program: &str) -> Option<String> {
    if unsafe { sys::onii_sync_version() } >= REQUIRED_VERSION {
        return None;
    }
    let (a, b, c) = library_version();
    Some(format!(
        "{program} needs the Onii Rainbow sync library {}.{} or newer, and {a}.{b}.{c} is installed. Update Onii Rainbow libraries.",
        REQUIRED_VERSION >> 16,
        (REQUIRED_VERSION >> 8) & 0xff
    ))
}

/// Whether the installed library answers `method`: a program that uses a method newer than [`REQUIRED_VERSION`]
/// asks first and leaves the feature out when it doesn't.
pub fn has_method(method: &str) -> bool {
    let Ok(name) = CString::new(method) else { return false };
    unsafe { sys::onii_sync_has_method(name.as_ptr()) == 1 }
}

/// Why a call failed: the library's return code, a short stable kind (`io`, `not_paired`, `unreachable`,
/// `protocol`, `pairing`, `cancelled`, `argument`, ...), words a person can read, and the protocol's own code when
/// the other device gave one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub status: i32,
    pub kind: String,
    pub message: String,
    pub code: Option<String>,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl Error {
    fn local(kind: &str, message: impl Into<String>) -> Self {
        Error { status: sys::ONII_SYNC_ERR_ARGUMENT, kind: kind.into(), message: message.into(), code: None }
    }

    /// Whether the other device said it no longer knows this one: pair the two again.
    pub fn not_paired(&self) -> bool {
        self.kind == "not_paired"
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn take(buf: sys::OniiSyncBuf) -> Vec<u8> {
    let bytes = if buf.ptr.is_null() { Vec::new() } else { unsafe { std::slice::from_raw_parts(buf.ptr, buf.len).to_vec() } };
    unsafe { sys::onii_sync_buf_free(buf) };
    bytes
}

/// Calls any method by name: the way to one this wrapper has no function for yet.
pub fn call<R: DeserializeOwned>(method: &str, params: &impl Serialize) -> Result<R> {
    let name = CString::new(method).map_err(|_| Error::local("argument", "a method name has no NUL"))?;
    let params = serde_json::to_vec(params).map_err(|e| Error::local("argument", e.to_string()))?;
    let mut out = sys::OniiSyncBuf { ptr: std::ptr::null_mut(), len: 0, cap: 0 };
    let status = unsafe { sys::onii_sync_call(name.as_ptr(), params.as_ptr(), params.len(), &mut out) };
    let bytes = take(out);
    if status == sys::ONII_SYNC_OK {
        return serde_json::from_slice(&bytes).map_err(|e| Error::local("json", format!("{method}'s answer was not understood ({e})")));
    }
    #[derive(Deserialize)]
    struct Failed {
        kind: String,
        message: String,
        #[serde(default)]
        code: Option<String>,
    }
    let failed: Failed = serde_json::from_slice(&bytes).unwrap_or(Failed {
        kind: "internal".into(),
        message: format!("{method} failed ({status})"),
        code: None,
    });
    Err(Error { status, kind: failed.kind, message: failed.message, code: failed.code })
}

/// A handle the library handed out; released when dropped.
#[derive(Debug)]
struct Handle(u64);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { sys::onii_sync_release(self.0) }
    }
}

fn handle(v: &Value, key: &str) -> Result<Handle> {
    v.get(key).and_then(Value::as_u64).map(Handle).ok_or_else(|| Error::local("json", format!("no {key} handle in the answer")))
}

/// Stops a long call (`pair::wait`) from another thread.
#[derive(Debug, Clone)]
pub struct Cancel(Arc<Handle>);

impl Cancel {
    pub fn new() -> Result<Self> {
        Ok(Cancel(Arc::new(handle(&call::<Value>("cancel.new", &json!({}))?, "cancel")?)))
    }

    pub fn cancel(&self) -> Result<()> {
        call::<Value>("cancel.fire", &json!({ "cancel": self.0 .0 })).map(|_| ())
    }
}

/// This device's state on disk: its identity (shared with windowcast), paired devices, settings and library.
#[derive(Debug)]
pub struct Store(Handle);

/// Where a store keeps its files.
#[derive(Debug, Clone, Serialize)]
pub struct Dirs {
    pub config: PathBuf,
    pub data: PathBuf,
    pub computer: PathBuf,
}

fn hex(p: &PeerId) -> String {
    p.to_hex()
}

fn peer(text: &str) -> Result<PeerId> {
    PeerId::from_hex(text).map_err(|_| Error::local("json", format!("{text:?} is not a device id")))
}

impl Store {
    /// The platform's own places (or `DROIDTOP_AGENT_HOME`), as the agent and Pythia open it.
    pub fn open() -> Result<Self> {
        Ok(Store(handle(&call::<Value>("store.open", &json!({}))?, "store")?))
    }

    pub fn open_in(dirs: &Dirs) -> Result<Self> {
        Ok(Store(handle(&call::<Value>("store.open", &json!({ "dirs": dirs }))?, "store")?))
    }

    fn with(&self, extra: Value) -> Value {
        let mut p = extra;
        p["store"] = json!(self.0 .0);
        p
    }

    /// This device's id and name.
    pub fn identity(&self) -> Result<(PeerId, String)> {
        #[derive(Deserialize)]
        struct Id {
            peer: String,
            name: String,
        }
        let id: Id = call("store.identity", &self.with(json!({})))?;
        Ok((peer(&id.peer)?, id.name))
    }

    pub fn devices(&self) -> Result<Vec<Device>> {
        call("store.devices", &self.with(json!({})))
    }

    pub fn add_device(&self, p: &PeerId, name: &str, kind: Kind) -> Result<()> {
        call::<Value>("store.add_device", &self.with(json!({ "peer": hex(p), "name": name, "kind": kind }))).map(|_| ())
    }

    pub fn remove_device(&self, p: &PeerId) -> Result<()> {
        call::<Value>("store.remove_device", &self.with(json!({ "peer": hex(p) }))).map(|_| ())
    }

    pub fn seen(&self, p: &PeerId, address: Option<&str>) -> Result<()> {
        call::<Value>("store.seen", &self.with(json!({ "peer": hex(p), "address": address }))).map(|_| ())
    }

    pub fn is_trusted(&self, p: &PeerId) -> Result<bool> {
        call("store.is_trusted", &self.with(json!({ "peer": hex(p) })))
    }

    pub fn offers_to(&self, p: &PeerId) -> Result<Offer> {
        call("store.offers_to", &self.with(json!({ "peer": hex(p) })))
    }

    pub fn set_offer(&self, p: &PeerId, library: Option<bool>, saves: Option<bool>) -> Result<()> {
        call::<Value>("store.set_offer", &self.with(json!({ "peer": hex(p), "library": library, "saves": saves }))).map(|_| ())
    }

    pub fn settings(&self) -> Result<Settings> {
        call("store.settings", &self.with(json!({})))
    }

    pub fn set_announce(&self, plugin: &str, value: Option<Value>) -> Result<()> {
        call::<Value>("store.set_announce", &self.with(json!({ "plugin": plugin, "value": value }))).map(|_| ())
    }

    pub fn set_link(&self, game: &str, into: Option<&str>) -> Result<bool> {
        call("store.set_link", &self.with(json!({ "game": game, "into": into })))
    }

    pub fn set_mark(&self, game: &str, field: &str, value: Value) -> Result<bool> {
        call("store.set_mark", &self.with(json!({ "game": game, "field": field, "value": value })))
    }

    /// The store's library changes after `since`, and its sequence number now.
    pub fn library_changes(&self, since: u64) -> Result<(Vec<Change>, u64)> {
        let c: Changes = call("store.library_changes", &self.with(json!({ "since": since })))?;
        Ok((c.changes, c.seq))
    }
}

#[derive(Deserialize)]
struct Changes {
    changes: Vec<Change>,
    seq: u64,
}

/// A library's change log, read from a file or kept in memory.
#[derive(Debug)]
pub struct Library(Handle);

/// What a library holds.
#[derive(Debug, Clone, Deserialize)]
pub struct LibraryRecords {
    pub games: std::collections::BTreeMap<String, GameRecord>,
    pub cursors: std::collections::BTreeMap<String, Cursor>,
    pub seq: u64,
}

impl Library {
    /// The library in `path` (empty when the file isn't there), or an empty one in memory.
    pub fn open(path: Option<&Path>) -> Result<Self> {
        Ok(Library(handle(&call::<Value>("library.open", &json!({ "path": path }))?, "library")?))
    }

    fn with(&self, extra: Value) -> Value {
        let mut p = extra;
        p["library"] = json!(self.0 .0);
        p
    }

    /// Saves it, to `path` or where it was read from.
    pub fn save(&self, path: Option<&Path>) -> Result<()> {
        call::<Value>("library.save", &self.with(json!({ "path": path }))).map(|_| ())
    }

    pub fn records(&self) -> Result<LibraryRecords> {
        call("library.records", &self.with(json!({})))
    }

    pub fn changes_since(&self, since: u64) -> Result<(Vec<Change>, u64)> {
        let c: Changes = call("library.changes_since", &self.with(json!({ "since": since })))?;
        Ok((c.changes, c.seq))
    }

    /// Applies changes from anywhere; how many moved something.
    pub fn apply(&self, changes: &[Change]) -> Result<usize> {
        #[derive(Deserialize)]
        struct Applied {
            applied: usize,
        }
        Ok(call::<Applied>("library.apply", &self.with(json!({ "changes": changes })))?.applied)
    }

    pub fn update_device(&self, device: &PeerId, name: &str, games: &[ScannedGame]) -> Result<usize> {
        call("library.update_device", &self.with(json!({ "peer": hex(device), "name": name, "games": games })))
    }

    pub fn link(&self, device: &PeerId, game: &str, into: Option<&str>) -> Result<bool> {
        call("library.link", &self.with(json!({ "peer": hex(device), "game": game, "into": into })))
    }

    pub fn mark(&self, device: &PeerId, game: &str, field: &str, value: Value) -> Result<bool> {
        call("library.mark", &self.with(json!({ "peer": hex(device), "game": game, "field": field, "value": value })))
    }

    pub fn note_marks(&self, device: &PeerId, marks: &Marks) -> Result<usize> {
        call("library.note_marks", &self.with(json!({ "peer": hex(device), "marks": marks })))
    }

    pub fn marks_to_write(&self, marks: &Marks) -> Result<Marks> {
        call("library.marks_to_write", &self.with(json!({ "marks": marks })))
    }

    pub fn canonical(&self, key: &str) -> Result<String> {
        call("library.canonical", &self.with(json!({ "key": key })))
    }
}

/// The key a title files under, so the same game from two stores meets.
pub fn title_key(title: &str) -> Result<String> {
    call("library.title_key", &json!({ "title": title }))
}

/// Where games keep their saves.
pub mod saves {
    use super::*;

    #[derive(Deserialize)]
    struct File {
        name: String,
        path: PathBuf,
    }

    fn files(list: Vec<File>) -> Vec<(String, PathBuf)> {
        list.into_iter().map(|f| (f.name, f.path)).collect()
    }

    /// The save files `spec` names under `roots`, by their names in the spec.
    pub fn collect(spec: &SaveSpec, roots: &Roots) -> Result<Vec<(String, PathBuf)>> {
        Ok(files(call("saves.collect", &json!({ "spec": spec, "roots": roots }))?))
    }

    /// [`collect`], refusing links and files outside the roots.
    pub fn collect_checked(spec: &SaveSpec, roots: &Roots) -> Result<Vec<(String, PathBuf)>> {
        Ok(files(call("saves.collect_checked", &json!({ "spec": spec, "roots": roots }))?))
    }

    /// The roots of a Wine or Proton prefix.
    pub fn prefix_roots(drive_c: &Path, user: &str) -> Result<Roots> {
        call("saves.prefix_roots", &json!({ "drive_c": drive_c, "user": user }))
    }

    pub fn local_path(name: &str, roots: &Roots) -> Result<Option<PathBuf>> {
        call("saves.local_path", &json!({ "name": name, "roots": roots }))
    }

    pub fn matches(spec: &SaveSpec, name: &str) -> Result<bool> {
        call("saves.matches", &json!({ "spec": spec, "name": name }))
    }
}

/// Plugin contexts: merging a device's records with a computer's.
pub mod context {
    use super::*;

    pub fn merge(decl: &ContextDecl, device: &Records, computer: &Records, baseline: &Records) -> Result<Merge> {
        call("context.merge", &json!({ "decl": decl, "device": device, "computer": computer, "baseline": baseline }))
    }

    pub fn apply(records: &Records, changes: &[RecordChange]) -> Result<Records> {
        call("context.apply", &json!({ "records": records, "changes": changes }))
    }

    pub fn baseline_when_deferred(merge: &Merge, computer: &Records) -> Result<Records> {
        call("context.baseline_when_deferred", &json!({ "merge": merge, "computer": computer }))
    }
}

/// One context's merged copy on this device.
#[derive(Debug)]
pub struct CopyStore(Handle);

#[derive(Deserialize)]
struct Generation {
    generation: u64,
}

impl CopyStore {
    pub fn open(adapters: &Path, context: &str) -> Result<Self> {
        Ok(CopyStore(handle(&call::<Value>("copy.open", &json!({ "adapters": adapters, "context": context }))?, "copy")?))
    }

    fn with(&self, extra: Value) -> Value {
        let mut p = extra;
        p["copy"] = json!(self.0 .0);
        p
    }

    pub fn current(&self) -> Result<Copy> {
        call("copy.current", &self.with(json!({})))
    }

    /// Makes `records` current when the copy is still at `base`; the new generation.
    pub fn replace(&self, base: u64, records: &Records, files: &[CopyFile]) -> Result<u64> {
        Ok(call::<Generation>("copy.replace", &self.with(json!({ "base": base, "records": records, "files": files })))?.generation)
    }

    pub fn publish(&self, records: &Records, files: &[CopyFile]) -> Result<u64> {
        Ok(call::<Generation>("copy.publish", &self.with(json!({ "records": records, "files": files })))?.generation)
    }
}

/// A stream the program opened, for [`Session::open_stream`] and [`serve`].
pub trait Stream: Read + Write + Send + 'static {}
impl<T: Read + Write + Send + 'static> Stream for T {}

unsafe extern "C" fn stream_read(ctx: *mut c_void, buf: *mut u8, cap: usize) -> i64 {
    let s = &mut *(ctx as *mut Box<dyn Stream>);
    match s.read(std::slice::from_raw_parts_mut(buf, cap)) {
        Ok(n) => n as i64,
        Err(_) => -1,
    }
}

unsafe extern "C" fn stream_write(ctx: *mut c_void, data: *const u8, len: usize) -> i64 {
    let s = &mut *(ctx as *mut Box<dyn Stream>);
    match s.write(std::slice::from_raw_parts(data, len)) {
        Ok(n) => n as i64,
        Err(_) => -1,
    }
}

unsafe extern "C" fn stream_drop(ctx: *mut c_void) {
    drop(Box::from_raw(ctx as *mut Box<dyn Stream>));
}

fn stream_handle(stream: impl Stream) -> Result<Handle> {
    let boxed: Box<Box<dyn Stream>> = Box::new(Box::new(stream));
    let mut out = 0;
    let status = unsafe {
        sys::onii_sync_stream_new(Some(stream_read), Some(stream_write), Box::into_raw(boxed) as *mut c_void, Some(stream_drop), &mut out)
    };
    if status != sys::ONII_SYNC_OK {
        return Err(Error::local("argument", "the library refused the stream"));
    }
    Ok(Handle(out))
}

/// What the other device's hello said, and how it was reached.
#[derive(Debug, Clone, Deserialize)]
pub struct SessionInfo {
    pub peer: String,
    /// Where it answered on this network; empty through a tunnel or a program's stream.
    pub address: String,
    /// `lan`, `wireguard`, `rendezvous`, or `stream`.
    pub path: String,
    pub name: String,
    pub endpoints: Vec<String>,
    pub disco: Option<String>,
    pub features: Vec<String>,
    /// It moved to a new identity, signed by both keys; the caller re-pins it.
    pub moved_to: Option<String>,
}

impl SessionInfo {
    /// Whether its hello stated `feature`.
    pub fn states(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }
}

/// How [`Session::connect`] may look for a device away from the LAN.
#[derive(Debug, Clone, Default)]
pub enum Rendezvous {
    /// The LAN and the WireGuard endpoints only.
    #[default]
    Off,
    /// The store's own rendezvous settings, when the person turned rendezvous on.
    FromStore,
    /// These settings.
    With(types::client::RendezvousSettings),
}

/// A session with a paired device.
#[derive(Debug)]
pub struct Session {
    handle: Handle,
    pub info: SessionInfo,
}

impl Session {
    fn opened(v: Value) -> Result<Self> {
        let handle = handle(&v, "session")?;
        let info = serde_json::from_value(v).map_err(|e| Error::local("json", e.to_string()))?;
        Ok(Session { handle, info })
    }

    /// Reaches `peer` at its known addresses, on the LAN, at its WireGuard endpoints, then through rendezvous.
    pub fn connect(store: &Store, p: &PeerId, addresses: &[String], disco: Option<&str>, rendezvous: &Rendezvous) -> Result<Self> {
        let rendezvous = match rendezvous {
            Rendezvous::Off => Value::Null,
            Rendezvous::FromStore => json!(true),
            Rendezvous::With(settings) => json!(settings),
        };
        Session::opened(call(
            "session.connect",
            &store.with(json!({ "peer": hex(p), "addresses": addresses, "disco": disco, "rendezvous": rendezvous })),
        )?)
    }

    /// A session with `peer` over a stream the program opened.
    pub fn open_stream(store: &Store, p: &PeerId, stream: impl Stream) -> Result<Self> {
        let s = stream_handle(stream)?;
        Session::opened(call("session.open_stream", &store.with(json!({ "peer": hex(p), "stream": s.0 })))?)
    }

    fn with(&self, extra: Value) -> Value {
        let mut p = extra;
        p["session"] = json!(self.handle.0);
        p
    }

    /// One request and its answer. Requests that carry a file's contents are the library's own (save sync).
    pub fn request(&self, request: &Request) -> Result<Response> {
        call("session.request", &self.with(json!({ "request": request })))
    }

    /// Syncs `game`'s saves with the computer this session reached.
    pub fn save_sync(&self, sync: &SaveSync) -> Result<Outcome> {
        call(
            "session.save_sync",
            &self.with(json!({
                "game": sync.game,
                "roots": sync.roots,
                "baseline": sync.baseline,
                "archive": sync.archive,
                "choice": sync.choice,
                "expected": sync.expected,
            })),
        )
    }

    /// Ends the session politely.
    pub fn bye(self) -> Result<()> {
        call::<Value>("session.bye", &self.with(json!({}))).map(|_| ())
    }
}

/// One save sync, from the handheld's side.
#[derive(Debug, Clone)]
pub struct SaveSync {
    pub game: GameRef,
    pub roots: Roots,
    /// The baseline file for this computer and game.
    pub baseline: PathBuf,
    /// This game's archive folder here.
    pub archive: PathBuf,
    /// The person picked a side.
    pub choice: Option<Side>,
    /// The spec the computer is expected to state, when this device already knows it.
    pub expected: Option<SaveSpec>,
}

/// A program's answer to one of the library's questions while it serves a connection.
#[derive(Debug, Clone)]
pub enum Answer {
    Value(Value),
    /// Today's default behaviour, decided in the library.
    Default,
    /// Words to report instead.
    Refuse(String),
}

/// What a program answers while the library serves a connection for it: each question is a method named
/// `host.<question>` (abi/onii-sync.methods lists them, with their parameters in #1041).
pub trait Host: Send + Sync + 'static {
    fn answer(&self, question: &str, params: Value) -> Answer;
}

unsafe extern "C" fn host_answer(
    ctx: *mut c_void,
    method: *const c_char,
    params: *const u8,
    len: usize,
    reply: *mut sys::OniiSyncBuf,
) -> i32 {
    let host = &*(ctx as *const Box<dyn Host>);
    let question = CStr::from_ptr(method).to_str().unwrap_or("");
    let params = if params.is_null() || len == 0 {
        Value::Null
    } else {
        serde_json::from_slice(std::slice::from_raw_parts(params, len)).unwrap_or(Value::Null)
    };
    let answered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| host.answer(question, params)));
    let (status, value) = match answered {
        Ok(Answer::Value(v)) => (sys::ONII_SYNC_OK, v),
        Ok(Answer::Default) => return sys::ONII_SYNC_UNSUPPORTED,
        Ok(Answer::Refuse(message)) => (sys::ONII_SYNC_ERR_FAILED, json!({ "message": message })),
        Err(_) => (sys::ONII_SYNC_ERR_FAILED, json!({ "message": "the program failed while answering" })),
    };
    let bytes = serde_json::to_vec(&value).unwrap_or_default();
    sys::onii_sync_buf_set(reply, bytes.as_ptr(), bytes.len());
    status
}

unsafe extern "C" fn host_drop(ctx: *mut c_void) {
    drop(Box::from_raw(ctx as *mut Box<dyn Host>));
}

/// A program's host, registered with the library.
#[derive(Debug)]
pub struct HostHandle(Handle);

impl HostHandle {
    pub fn new(host: impl Host) -> Result<Self> {
        let boxed: Box<Box<dyn Host>> = Box::new(Box::new(host));
        let mut out = 0;
        let status = unsafe { sys::onii_sync_host_new(Some(host_answer), Box::into_raw(boxed) as *mut c_void, Some(host_drop), &mut out) };
        if status != sys::ONII_SYNC_OK {
            return Err(Error::local("argument", "the library refused the host"));
        }
        Ok(HostHandle(Handle(out)))
    }
}

/// Serves one connection on `stream` for `host`, until the other device says goodbye; the device that was served.
pub fn serve(store: &Store, host: &HostHandle, stream: impl Stream) -> Result<PeerId> {
    let s = stream_handle(stream)?;
    #[derive(Deserialize)]
    struct Served {
        peer: String,
    }
    let served: Served = call("serve", &store.with(json!({ "host": host.0 .0, "stream": s.0 })))?;
    peer(&served.peer)
}

/// Pairing from this computer: showing a code, or typing the one another device shows.
pub mod pair {
    use super::*;

    /// A code this computer shows until a device pairs with it.
    #[derive(Debug)]
    pub struct Showing {
        handle: Handle,
        pub code: String,
        pub port: u16,
        pub addresses: Vec<String>,
        pub places: Vec<Place>,
        /// The invitation as text: what a QR code of it carries.
        pub invite: String,
        pub for_ms: u64,
    }

    /// An address another device can reach this computer at, labelled by the kind of network.
    #[derive(Debug, Clone, Deserialize)]
    pub struct Place {
        pub label: String,
        pub address: String,
    }

    #[derive(Deserialize)]
    struct Shown {
        code: String,
        port: u16,
        addresses: Vec<String>,
        places: Vec<Place>,
        invite: String,
        for_ms: u64,
    }

    #[derive(Deserialize)]
    struct Named {
        name: String,
    }

    /// Opens the pairing port and makes a new code.
    pub fn show(store: &Store) -> Result<Showing> {
        let v: Value = call("pair.show", &store.with(json!({})))?;
        let handle = handle(&v, "showing")?;
        let s: Shown = serde_json::from_value(v).map_err(|e| Error::local("json", e.to_string()))?;
        Ok(Showing { handle, code: s.code, port: s.port, addresses: s.addresses, places: s.places, invite: s.invite, for_ms: s.for_ms })
    }

    /// Waits until a device pairs with the code `showing` shows; the device's name.
    pub fn wait(store: &Store, showing: Showing, cancel: Option<&Cancel>) -> Result<String> {
        let mut p = store.with(json!({ "showing": showing.handle.0 }));
        if let Some(c) = cancel {
            p["cancel"] = json!(c.0 .0);
        }
        Ok(call::<Named>("pair.wait", &p)?.name)
    }

    /// Pairs with the device showing `input` (its 6 digits, or its QR code's text); its name.
    pub fn pair(store: &Store, input: &str) -> Result<String> {
        Ok(call::<Named>("pair.pair", &store.with(json!({ "input": input })))?.name)
    }
}
