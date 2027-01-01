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

// Slice B (tracker #1041): these need libonii-sync 0.6.2; a program that uses them on an older library gets an
// `unknown_method` error, or asks [`has_method`] first.

unsafe extern "C" fn event_trampoline(ctx: *mut c_void, event: *const c_char, json: *const u8, len: usize) {
    let on_event: &mut &mut dyn FnMut(&str, Value) = &mut *(ctx as *mut &mut dyn FnMut(&str, Value));
    let name = CStr::from_ptr(event).to_str().unwrap_or("");
    let details = if json.is_null() || len == 0 {
        Value::Null
    } else {
        serde_json::from_slice(std::slice::from_raw_parts(json, len)).unwrap_or(Value::Null)
    };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (**on_event)(name, details)));
}

/// Calls any method by name, with `on_event` called for each event it reports (`progress`, or `server.start`'s).
pub fn call_events<R: DeserializeOwned>(method: &str, params: &impl Serialize, on_event: &mut dyn FnMut(&str, Value)) -> Result<R> {
    let name = CString::new(method).map_err(|_| Error::local("argument", "a method name has no NUL"))?;
    let params = serde_json::to_vec(params).map_err(|e| Error::local("argument", e.to_string()))?;
    let mut out = sys::OniiSyncBuf { ptr: std::ptr::null_mut(), len: 0, cap: 0 };
    let mut on_event = on_event;
    let ctx = &mut on_event as *mut &mut dyn FnMut(&str, Value) as *mut c_void;
    let status = unsafe { sys::onii_sync_call_events(name.as_ptr(), params.as_ptr(), params.len(), Some(event_trampoline), ctx, &mut out) };
    finish(method, status, take(out))
}

fn finish<R: DeserializeOwned>(method: &str, status: i32, bytes: Vec<u8>) -> Result<R> {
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

/// How far a copy has come: `(done, total)` bytes.
pub type Progress<'a> = &'a mut dyn FnMut(u64, u64);

fn with_cancel(mut p: Value, cancel: Option<&Cancel>) -> Value {
    if let Some(c) = cancel {
        p["cancel"] = json!(c.0 .0);
    }
    p
}

fn copying<R: DeserializeOwned>(method: &str, p: &Value, progress: Progress) -> Result<R> {
    call_events(method, p, &mut |event, details| {
        if event == "progress" {
            let n = |k: &str| details.get(k).and_then(Value::as_u64).unwrap_or(0);
            progress(n("done"), n("total"));
        }
    })
}

/// Where a game copy comes from.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GameSource {
    Folder {
        path: PathBuf,
        version: Option<String>,
    },
    /// One explicitly selected file (a ROM).
    SingleFile {
        path: PathBuf,
        version: Option<String>,
    },
}

/// What a game copy must match: anything offered, a version (None for none), or a manifest read before.
#[derive(Debug, Clone, Default)]
pub enum Expect {
    #[default]
    Anything,
    Version(Option<String>),
    Manifest(types::gamecopy::GameFolder),
}

/// A game folder's manifest here.
pub fn describe_game(game: &GameRef, source: &GameSource) -> Result<types::gamecopy::GameFolder> {
    call("game.describe", &json!({ "game": game, "source": source }))
}

impl Session {
    /// The other device's manifest of `game`.
    pub fn game_describe(&self, game: &GameRef) -> Result<types::gamecopy::GameFolder> {
        call("session.game_describe", &self.with(json!({ "game": game })))
    }

    /// Copies `game` from the other device into `parent/folder`, resuming a copy that stopped. A `cancel` that fires
    /// stops it and ends the session.
    pub fn game_pull(
        &self,
        game: &GameRef,
        parent: &Path,
        folder: &str,
        expect: &Expect,
        cancel: Option<&Cancel>,
        progress: Progress,
    ) -> Result<types::gamecopy::Copied> {
        let mut p = self.with(json!({ "game": game, "parent": parent, "folder": folder }));
        match expect {
            Expect::Anything => {}
            Expect::Version(v) => p["version"] = json!(v),
            Expect::Manifest(m) => p["manifest"] = json!(m),
        }
        copying("session.game_pull", &with_cancel(p, cancel), progress)
    }

    /// Copies `source` to the other device as `folder`.
    pub fn game_push(
        &self,
        game: &GameRef,
        source: &GameSource,
        folder: &str,
        cancel: Option<&Cancel>,
        progress: Progress,
    ) -> Result<types::gamecopy::Copied> {
        let p = self.with(json!({ "game": game, "source": source, "folder": folder }));
        copying("session.game_push", &with_cancel(p, cancel), progress)
    }

    /// Offers the other device an app; where the offer stands there.
    pub fn app_offer(&self, offer: &types::apps::AppOffer) -> Result<types::apps::OfferState> {
        call("session.app_offer", &self.with(json!({ "offer": offer })))
    }

    pub fn app_state(&self, id: &str) -> Result<types::apps::OfferState> {
        call("session.app_state", &self.with(json!({ "id": id })))
    }

    pub fn app_withdraw(&self, id: &str) -> Result<()> {
        call::<Value>("session.app_withdraw", &self.with(json!({ "id": id }))).map(|_| ())
    }

    /// The offers the other device keeps for this one.
    pub fn app_offers(&self) -> Result<Vec<types::apps::AppOffer>> {
        call("session.app_offers", &self.with(json!({})))
    }

    /// Sends an accepted offer's files from `source`, the folder it was made from.
    pub fn app_push(
        &self,
        offer: &types::apps::AppOffer,
        source: &Path,
        cancel: Option<&Cancel>,
        progress: Progress,
    ) -> Result<types::apps::OfferState> {
        copying("session.app_push", &with_cancel(self.with(json!({ "offer": offer, "source": source })), cancel), progress)
    }

    /// Takes an offer's files into a folder of its own under `parent`; that folder.
    pub fn app_pull(&self, offer: &types::apps::AppOffer, parent: &Path, cancel: Option<&Cancel>, progress: Progress) -> Result<PathBuf> {
        #[derive(Deserialize)]
        struct Pulled {
            folder: PathBuf,
        }
        let p = with_cancel(self.with(json!({ "offer": offer, "parent": parent })), cancel);
        Ok(copying::<Pulled>("session.app_pull", &p, progress)?.folder)
    }

    /// Tells the other device how its offer ended here.
    pub fn app_done(&self, id: &str, outcome: &types::apps::Outcome) -> Result<()> {
        call::<Value>("session.app_done", &self.with(json!({ "id": id, "outcome": outcome }))).map(|_| ())
    }
}

/// The app offers a device keeps on disk: those made to it and those it made (sync-apps' store).
#[derive(Debug)]
pub struct Apps(Handle);

impl Apps {
    pub fn open(root: &Path) -> Result<Self> {
        Ok(Apps(handle(&call::<Value>("apps.open", &json!({ "root": root }))?, "apps")?))
    }

    fn with(&self, extra: Value) -> Value {
        let mut p = extra;
        p["apps"] = json!(self.0 .0);
        p
    }

    fn done(&self, method: &str, extra: Value) -> Result<()> {
        call::<Value>(method, &self.with(extra)).map(|_| ())
    }

    pub fn take_offer(
        &self,
        from: &PeerId,
        from_name: &str,
        offer: &types::apps::AppOffer,
        accepting: bool,
    ) -> Result<types::apps::OfferState> {
        call("apps.take_offer", &self.with(json!({ "peer": hex(from), "peer_name": from_name, "offer": offer, "accepting": accepting })))
    }

    pub fn incoming(&self) -> Result<Vec<types::apps::Kept>> {
        call("apps.incoming", &self.with(json!({})))
    }

    pub fn answer(&self, id: &str, accept: bool) -> Result<types::apps::Kept> {
        call("apps.answer", &self.with(json!({ "id": id, "accept": accept })))
    }

    pub fn set_incoming(&self, id: &str, state: &types::apps::OfferState) -> Result<()> {
        self.done("apps.set_incoming", json!({ "id": id, "state": state }))
    }

    pub fn withdraw(&self, from: &PeerId, id: &str) -> Result<()> {
        self.done("apps.withdraw", json!({ "peer": hex(from), "id": id }))
    }

    pub fn staging(&self) -> Result<PathBuf> {
        call("apps.staging", &self.with(json!({})))
    }

    pub fn new_outgoing_files(&self, id: &str) -> Result<PathBuf> {
        call("apps.new_outgoing_files", &self.with(json!({ "id": id })))
    }

    pub fn keep_outgoing(&self, to: &PeerId, to_name: &str, offer: &types::apps::AppOffer) -> Result<()> {
        self.done("apps.keep_outgoing", json!({ "peer": hex(to), "peer_name": to_name, "offer": offer }))
    }

    pub fn outgoing(&self) -> Result<Vec<types::apps::Kept>> {
        call("apps.outgoing", &self.with(json!({})))
    }

    pub fn outgoing_for(&self, to: &PeerId) -> Result<Vec<types::apps::AppOffer>> {
        call("apps.outgoing_for", &self.with(json!({ "peer": hex(to) })))
    }

    pub fn set_outgoing(&self, id: &str, state: &types::apps::OfferState) -> Result<()> {
        self.done("apps.set_outgoing", json!({ "id": id, "state": state }))
    }

    pub fn finish_outgoing(&self, to: &PeerId, id: &str, outcome: &types::apps::Outcome) -> Result<()> {
        self.done("apps.finish_outgoing", json!({ "peer": hex(to), "id": id, "outcome": outcome }))
    }

    pub fn prune(&self) -> Result<()> {
        self.done("apps.prune", json!({}))
    }
}

/// Shares, store and forward, and the person's share keys.
pub mod share {
    use super::*;
    use types::mailbox::Envelope;
    use types::sharesaves::StoredSet;

    fn b64(bytes: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let n = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    fn unb64(text: &str) -> Result<Vec<u8>> {
        let value = |c: u8| -> Option<u32> {
            Some(match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            } as u32)
        };
        let bytes: Vec<u8> = text.bytes().filter(|&c| c != b'=').collect();
        let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
        for chunk in bytes.chunks(4) {
            let mut n = 0u32;
            for (i, &c) in chunk.iter().enumerate() {
                n |= value(c).ok_or_else(|| Error::local("json", "not base64"))? << (18 - 6 * i);
            }
            for i in 0..chunk.len().saturating_sub(1) {
                out.push((n >> (16 - 8 * i)) as u8);
            }
        }
        Ok(out)
    }

    /// A share: a folder the person's own sync tool carries, or a network share libonii-net opens.
    #[derive(Debug)]
    pub struct Share(Handle);

    /// What [`Share::collect`] found: the letters opened, and the files left unopened with why.
    pub type Collected = (Vec<Letter>, Vec<(String, String)>);

    /// A letter from a paired device; remove it with [`Share::remove`] once applied.
    #[derive(Debug, Clone)]
    pub struct Letter {
        pub from: PeerId,
        pub payload: Vec<u8>,
        pub path: String,
    }

    impl Share {
        pub fn folder(path: &Path) -> Result<Self> {
            Share::open(&json!({ "kind": "folder", "path": path }))
        }

        /// A libonii-net share from its config (`{"kind": "webdav", ...}`), sign-in included.
        pub fn open(config: &Value) -> Result<Self> {
            Ok(Share(handle(&call::<Value>("share.open", config)?, "share")?))
        }

        fn with(&self, extra: Value) -> Value {
            let mut p = extra;
            p["share"] = json!(self.0 .0);
            p
        }

        /// Leaves `payload` for `to`, sealed to it; the path it was left at.
        pub fn post(&self, store: &Store, to: &PeerId, payload: &[u8]) -> Result<String> {
            #[derive(Deserialize)]
            struct Posted {
                path: String,
            }
            let p = store.with(self.with(json!({ "to": hex(to), "payload": b64(payload) })));
            Ok(call::<Posted>("mailbox.post", &p)?.path)
        }

        /// This device's letters from devices it trusts, oldest first, and the files it could not open with why.
        pub fn collect(&self, store: &Store) -> Result<Collected> {
            #[derive(Deserialize)]
            struct L {
                from: String,
                payload: String,
                path: String,
            }
            #[derive(Deserialize)]
            struct U {
                path: String,
                reason: String,
            }
            #[derive(Deserialize)]
            struct Got {
                letters: Vec<L>,
                unopened: Vec<U>,
            }
            let got: Got = call("mailbox.collect", &store.with(self.with(json!({}))))?;
            let mut letters = Vec::new();
            for l in got.letters {
                letters.push(Letter { from: peer(&l.from)?, payload: unb64(&l.payload)?, path: l.path });
            }
            Ok((letters, got.unopened.into_iter().map(|u| (u.path, u.reason)).collect()))
        }

        pub fn remove(&self, path: &str) -> Result<()> {
            call::<Value>("mailbox.remove", &self.with(json!({ "path": path }))).map(|_| ())
        }

        /// A game's save set on the share, if there is one.
        pub fn read_set(&self, sync: &ShareSaves) -> Result<Option<StoredSet>> {
            call("share_saves.read_set", &self.with(sync.params()))
        }

        /// Syncs this device's saves of a game with the share.
        pub fn sync_saves(&self, sync: &ShareSaves) -> Result<Outcome> {
            call("share_saves.sync", &self.with(sync.params()))
        }
    }

    /// One sync of a game's saves with a share.
    #[derive(Debug)]
    pub struct ShareSaves<'a> {
        pub game: GameRef,
        pub spec: SaveSpec,
        pub roots: Roots,
        pub baseline: PathBuf,
        pub archive: PathBuf,
        /// This device's name.
        pub name: String,
        pub choice: Option<Side>,
        /// The ring to lock what is written with; None writes plain files.
        pub keyring: Option<&'a Keyring>,
    }

    impl ShareSaves<'_> {
        fn params(&self) -> Value {
            json!({
                "game": self.game, "spec": self.spec, "roots": self.roots, "baseline": self.baseline,
                "archive": self.archive, "name": self.name, "choice": self.choice,
                "keyring": self.keyring.map(|k| k.0 .0),
            })
        }
    }

    /// A letter's payload: an envelope and its file contents.
    pub fn pack(envelope: &Envelope, contents: &[Vec<u8>]) -> Result<Vec<u8>> {
        #[derive(Deserialize)]
        struct Packed {
            payload: String,
        }
        let contents: Vec<String> = contents.iter().map(|c| b64(c)).collect();
        unb64(&call::<Packed>("mailbox.pack", &json!({ "envelope": envelope, "contents": contents }))?.payload)
    }

    /// The envelope, and the bytes after its header.
    pub fn unpack(payload: &[u8]) -> Result<(Envelope, Vec<u8>)> {
        #[derive(Deserialize)]
        struct Unpacked {
            envelope: Envelope,
            rest: String,
        }
        let u: Unpacked = call("mailbox.unpack", &json!({ "payload": b64(payload) }))?;
        Ok((u.envelope, unb64(&u.rest)?))
    }

    /// The person's share keys (age keys).
    #[derive(Debug)]
    pub struct Keyring(Handle);

    impl Keyring {
        fn made(v: Value) -> Result<Self> {
            Ok(Keyring(handle(&v, "keyring")?))
        }

        pub fn new() -> Result<Self> {
            Keyring::made(call("keyring.new", &json!({}))?)
        }

        /// From age's identity file text.
        pub fn from_text(text: &str) -> Result<Self> {
            Keyring::made(call("keyring.from_text", &json!({ "text": text }))?)
        }

        /// From an exported key file, locked with `passphrase` or plain.
        pub fn import(bytes: &[u8], passphrase: Option<&str>) -> Result<Self> {
            Keyring::made(call("keyring.import", &json!({ "bytes": b64(bytes), "passphrase": passphrase }))?)
        }

        fn with(&self, extra: Value) -> Value {
            let mut p = extra;
            p["keyring"] = json!(self.0 .0);
            p
        }

        fn bytes(&self, method: &str, extra: Value, key: &str) -> Result<Vec<u8>> {
            let v: Value = call(method, &self.with(extra))?;
            unb64(v.get(key).and_then(Value::as_str).unwrap_or_default())
        }

        /// A new key, which new files are locked to; its public half.
        pub fn generate(&self) -> Result<String> {
            let v: Value = call("keyring.generate", &self.with(json!({})))?;
            Ok(v["public_key"].as_str().unwrap_or_default().to_owned())
        }

        pub fn public_keys(&self) -> Result<Vec<String>> {
            call("keyring.public_keys", &self.with(json!({})))
        }

        /// Adds the keys of `other` this ring lacks; how many.
        pub fn merge(&self, other: &Keyring) -> Result<usize> {
            let v: Value = call("keyring.merge", &self.with(json!({ "other": other.0 .0 })))?;
            Ok(v["added"].as_u64().unwrap_or(0) as usize)
        }

        /// The ring as age's identity file text: secret, for the person's vault.
        pub fn to_text(&self) -> Result<String> {
            let v: Value = call("keyring.to_text", &self.with(json!({})))?;
            Ok(v["text"].as_str().unwrap_or_default().to_owned())
        }

        pub fn export(&self, passphrase: &str) -> Result<Vec<u8>> {
            self.bytes("keyring.export", json!({ "passphrase": passphrase }), "bytes")
        }

        pub fn lock(&self, plain: &[u8]) -> Result<Vec<u8>> {
            self.bytes("keyring.lock", json!({ "plain": b64(plain) }), "bytes")
        }

        pub fn open(&self, locked: &[u8]) -> Result<Vec<u8>> {
            self.bytes("keyring.open", json!({ "bytes": b64(locked) }), "plain")
        }
    }

    /// Whether `bytes` is an age file.
    pub fn is_locked(bytes: &[u8]) -> Result<bool> {
        call("locked.is_locked", &json!({ "bytes": b64(bytes) }))
    }
}

/// Pairing by comparing codes: one device offers, the other picks it, both screens show a code.
pub mod compare {
    use super::*;
    use types::discovery::Offer as Offering;

    /// This device offering to pair, until [`accept`] or it is dropped.
    #[derive(Debug)]
    pub struct Offered {
        handle: Handle,
        pub offer: Offering,
    }

    /// A comparison under way: the code this screen shows, and who is on the other end when known.
    #[derive(Debug)]
    pub struct Comparison {
        handle: Handle,
        pub code: String,
        pub name: String,
    }

    #[derive(Deserialize)]
    struct Started {
        code: String,
        name: String,
    }

    fn started(v: Value) -> Result<Comparison> {
        let handle = handle(&v, "comparison")?;
        let s: Started = serde_json::from_value(v).map_err(|e| Error::local("json", e.to_string()))?;
        Ok(Comparison { handle, code: s.code, name: s.name })
    }

    /// Offers to pair; `program` is what this device runs.
    pub fn offer(store: &Store, program: &str) -> Result<Offered> {
        let v: Value = call("pair.offer", &store.with(json!({ "program": program })))?;
        let handle = handle(&v, "offering")?;
        let offer = serde_json::from_value(v["offer"].clone()).map_err(|e| Error::local("json", e.to_string()))?;
        Ok(Offered { handle, offer })
    }

    /// Waits for the device that picks `offered`, until `cancel` fires.
    pub fn accept(store: &Store, offered: Offered, cancel: Option<&Cancel>) -> Result<Comparison> {
        started(call("pair.accept", &with_cancel(store.with(json!({ "offering": offered.handle.0 })), cancel))?)
    }

    /// The computers on this network offering to pair, with the address each answered from.
    pub fn computers(store: &Store, timeout_ms: u64) -> Result<Vec<(Offering, String)>> {
        #[derive(Deserialize)]
        struct Found {
            offer: Offering,
            address: String,
        }
        let found: Vec<Found> = call("pair.computers", &store.with(json!({ "timeout_ms": timeout_ms })))?;
        Ok(found.into_iter().map(|f| (f.offer, f.address)).collect())
    }

    pub fn pick(store: &Store, offer: &Offering, address: &str, cancel: Option<&Cancel>) -> Result<Comparison> {
        started(call("pair.pick", &with_cancel(store.with(json!({ "offer": offer, "address": address })), cancel))?)
    }

    impl Comparison {
        /// Stops it, from another thread, even while [`Comparison::finish`] waits on the other screen.
        pub fn cancel(&self) -> Result<()> {
            call::<Value>("pair.cancel", &json!({ "comparison": self.handle.0 })).map(|_| ())
        }

        /// The person's answer; the other device's name once both said the codes match.
        pub fn finish(&self, store: &Store, same: bool) -> Result<String> {
            #[derive(Deserialize)]
            struct Named {
                name: String,
            }
            Ok(call::<Named>("pair.finish", &store.with(json!({ "comparison": self.handle.0, "same": same })))?.name)
        }
    }
}

/// What [`serve_forever`] takes beside its store, host and cancel handle.
#[derive(Debug, Clone, Serialize)]
pub struct ServerOptions {
    /// The LAN port; 47610 when None.
    pub port: Option<u16>,
    pub discovery: bool,
    /// Direct WireGuard, rendezvous and the relay.
    pub wireguard: bool,
    /// The relay's `host:port`; None reads the store's `relay.json`.
    pub relay: Option<String>,
    /// Where streams a tunnel carries go: `{"port", "token"}`.
    pub carry: Option<Value>,
}

impl Default for ServerOptions {
    fn default() -> Self {
        ServerOptions { port: None, discovery: true, wireguard: true, relay: None, carry: None }
    }
}

/// Serves paired devices (the LAN listener, discovery, WireGuard, rendezvous, the relay) for `host`, on this thread,
/// until `cancel` fires. `on_event` gets `listening`, `session_ended`, `warning`, `relay`, `rendezvous` and `stream`,
/// from the server's threads, one at a time.
pub fn serve_forever(
    store: &Store,
    host: &HostHandle,
    cancel: &Cancel,
    options: &ServerOptions,
    on_event: &mut (dyn FnMut(&str, Value) + Send),
) -> Result<()> {
    let mut p = serde_json::to_value(options).map_err(|e| Error::local("argument", e.to_string()))?;
    p["store"] = json!(store.0 .0);
    p["host"] = json!(host.0 .0);
    p["cancel"] = json!(cancel.0 .0);
    call_events::<Value>("server.start", &p, on_event).map(|_| ())
}
