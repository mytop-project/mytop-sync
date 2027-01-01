//! libonii-sync: mytop-sync (device identity, pairing, sessions, the protocol, the library's change log, save sync,
//! contexts and the store on disk) behind one C interface, so one installed copy serves every program
//! (mytop-project/tracker#1035, section 7; design in #1041; the owner, 2026-12-31: "I definitely wanna do dynamic
//! linking from now on", "One C interface").
//!
//! The interface is small and fixed (#1041, S1): a call names a **method** (`store.devices`, `session.request`) and
//! passes its parameters as JSON; the result comes back as JSON. Objects the library keeps (a store, a session, a
//! library, a cancel token, a program's host, a stream) are **handles**: numbers it hands out and the caller passes
//! back in the parameters (`{"store": 3}`), released with [`onii_sync_release`].
//!
//! Conventions:
//! - Every call returns [`ONII_SYNC_OK`] or a negative `ONII_SYNC_ERR_*` code. On success `out` holds the result's
//!   JSON; on failure it holds `{"kind", "message"}` (and `"code"` when the protocol gave one). Free it with
//!   [`onii_sync_buf_free`].
//! - JSON is the serde form of the types in `onii-sync-types`. A device is named by its id, 64 hex digits.
//! - Calls block, as mytop-sync always has; any thread may call. Long calls take a `cancel` handle.
//! - Calls that report progress, and `server.start`, send events through [`onii_sync_call_events`].
//! - A panic inside the library is caught and reported as [`ONII_SYNC_ERR_INTERNAL`].
//! - Within one soname, methods and optional fields only grow (S7): [`onii_sync_has_method`] tells a program
//!   whether this library answers one.

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};

mod apps;
mod cancel;
mod copies;
mod host;
mod methods;
mod pairing;
mod server;
mod shares;
mod stream;

pub(crate) use host::CHost;
pub(crate) use stream::CStream;

/// Success.
pub const ONII_SYNC_OK: i32 = 0;
/// A required pointer was null, the method name or the parameters were not UTF-8 or not JSON, a parameter was
/// missing or of the wrong shape, or a handle was unknown or of the wrong kind.
pub const ONII_SYNC_ERR_ARGUMENT: i32 = -1;
/// This library has no method of that name ([`onii_sync_has_method`] asks first).
pub const ONII_SYNC_ERR_UNKNOWN_METHOD: i32 = -2;
/// The method ran and failed; the result's `kind` says how (`io`, `not_paired`, `unreachable`, `protocol`, ...).
pub const ONII_SYNC_ERR_FAILED: i32 = -3;
/// A cancel handle passed to the call was fired.
pub const ONII_SYNC_ERR_CANCELLED: i32 = -4;
/// The library panicked; the call had no effect it could promise.
pub const ONII_SYNC_ERR_INTERNAL: i32 = -5;
/// From a program's host: "use the default" for a question it does not answer (#1041, S4).
pub const ONII_SYNC_UNSUPPORTED: i32 = -6;

/// Bytes the library allocated: a result, or a host's answer made with [`onii_sync_buf_set`]. Read `ptr` for `len`
/// bytes; give it back with [`onii_sync_buf_free`]. `cap` belongs to the library. An empty buffer has a null `ptr`.
#[repr(C)]
pub struct OniiSyncBuf {
    pub ptr: *mut u8,
    pub len: usize,
    pub cap: usize,
}

/// A program's answer to one question the library asks while it serves a connection (`host.saves`,
/// `host.library_pull`, ...; every one is listed in onii-sync.methods). `params` is JSON, `len` bytes. Write the
/// answer's JSON into `reply` with [`onii_sync_buf_set`] and return [`ONII_SYNC_OK`]; return
/// [`ONII_SYNC_UNSUPPORTED`] for the default, or [`ONII_SYNC_ERR_FAILED`] with a message in `reply` to refuse.
/// Called on the thread that serves the connection.
pub type OniiSyncHostFn =
    Option<unsafe extern "C" fn(ctx: *mut c_void, method: *const c_char, params: *const u8, len: usize, reply: *mut OniiSyncBuf) -> i32>;

/// An event from a call in progress (#1041, slice B): `event` names it (`progress`, or one of `server.start`'s),
/// `json` is its details, `len` bytes. Events of one call never overlap: most come on the calling thread; those of
/// `server.start` come from the threads of the server it runs. Only valid while the call runs.
pub type OniiSyncEventFn = Option<unsafe extern "C" fn(ctx: *mut c_void, event: *const c_char, json: *const u8, len: usize)>;

/// Fills up to `cap` bytes from the program's stream. Returns how many, 0 at its end, or a negative number when it
/// failed.
pub type OniiSyncReadFn = Option<unsafe extern "C" fn(ctx: *mut c_void, buf: *mut u8, cap: usize) -> i64>;

/// Takes up to `len` bytes for the program's stream. Returns how many it took, or a negative number when it failed.
pub type OniiSyncWriteFn = Option<unsafe extern "C" fn(ctx: *mut c_void, data: *const u8, len: usize) -> i64>;

/// Lets go of a `ctx` the library held, once it no longer calls anything with it.
pub type OniiSyncDropFn = Option<unsafe extern "C" fn(ctx: *mut c_void)>;

/// The library's version as `major << 16 | minor << 8 | patch`, so a program can check at start that the installed
/// library is new enough.
#[no_mangle]
pub extern "C" fn onii_sync_version() -> u32 {
    version_number()
}

/// 1 when this library answers `method`, 0 when it does not (or `method` is null or not UTF-8).
///
/// # Safety
/// `method` is a NUL-terminated string or null.
#[no_mangle]
pub unsafe extern "C" fn onii_sync_has_method(method: *const c_char) -> i32 {
    catch_unwind(AssertUnwindSafe(|| match text(method) {
        Some(m) => i32::from(methods::METHODS.iter().any(|(name, _, _)| *name == m)),
        None => 0,
    }))
    .unwrap_or(0)
}

/// Calls `method` with `params` (`len` bytes of JSON; none, or `len` 0, means `{}`). The result, or the error, is
/// written to `out` (see the module's conventions).
///
/// # Safety
/// `method` is a NUL-terminated string; `params` is valid for `len` bytes or null; `out` is valid for one
/// [`OniiSyncBuf`], which is overwritten without being freed.
#[no_mangle]
pub unsafe extern "C" fn onii_sync_call(method: *const c_char, params: *const u8, len: usize, out: *mut OniiSyncBuf) -> i32 {
    if out.is_null() {
        return ONII_SYNC_ERR_ARGUMENT;
    }
    let (code, value) = match catch_unwind(AssertUnwindSafe(|| call(method, params, len))) {
        Ok(Ok(v)) => (ONII_SYNC_OK, v),
        Ok(Err(e)) => (e.code, e.to_json()),
        Err(_) => (ONII_SYNC_ERR_INTERNAL, json!({ "kind": "internal", "message": "the sync library failed inside this call" })),
    };
    out.write(buf_from(serde_json::to_vec(&value).unwrap_or_default()));
    code
}

/// Like [`onii_sync_call`], with `events` called for each event the call reports while it runs (see
/// [`OniiSyncEventFn`]); `ctx` is passed back to it. A null `events` reports nothing.
///
/// # Safety
/// As [`onii_sync_call`]; `events` is safe to call with `ctx` from the threads named in [`OniiSyncEventFn`] until
/// this call returns.
#[no_mangle]
pub unsafe extern "C" fn onii_sync_call_events(
    method: *const c_char,
    params: *const u8,
    len: usize,
    events: OniiSyncEventFn,
    ctx: *mut c_void,
    out: *mut OniiSyncBuf,
) -> i32 {
    if out.is_null() {
        return ONII_SYNC_ERR_ARGUMENT;
    }
    let events = Events::new(events, ctx);
    let (code, value) = match catch_unwind(AssertUnwindSafe(|| call_with(method, params, len, &events))) {
        Ok(Ok(v)) => (ONII_SYNC_OK, v),
        Ok(Err(e)) => (e.code, e.to_json()),
        Err(_) => (ONII_SYNC_ERR_INTERNAL, json!({ "kind": "internal", "message": "the sync library failed inside this call" })),
    };
    out.write(buf_from(serde_json::to_vec(&value).unwrap_or_default()));
    code
}

unsafe fn call(method: *const c_char, params: *const u8, len: usize) -> Result<Value, CallError> {
    call_with(method, params, len, &Events::none())
}

unsafe fn call_with(method: *const c_char, params: *const u8, len: usize, events: &Events) -> Result<Value, CallError> {
    let method = text(method).ok_or_else(|| CallError::argument("the method name is missing or not UTF-8"))?;
    let params: Value = if params.is_null() || len == 0 {
        json!({})
    } else {
        serde_json::from_slice(std::slice::from_raw_parts(params, len))
            .map_err(|e| CallError::argument(format!("the parameters are not JSON ({e})")))?
    };
    methods::dispatch(method, &params, events)
}

/// Where a call's events go: the program's callback, or nowhere. Sending is serialized, so events never overlap.
#[derive(Clone)]
pub(crate) struct Events {
    to: OniiSyncEventFn,
    ctx: *mut c_void,
    one_at_a_time: Arc<Mutex<()>>,
}

// onii_sync_call_events' contract: the callback is safe to call with `ctx` from the call's threads while it runs,
// and the lock keeps two of them from calling it at once.
unsafe impl Send for Events {}
unsafe impl Sync for Events {}

impl Events {
    pub(crate) fn none() -> Events {
        Events::new(None, std::ptr::null_mut())
    }

    fn new(to: OniiSyncEventFn, ctx: *mut c_void) -> Events {
        Events { to, ctx, one_at_a_time: Arc::new(Mutex::new(())) }
    }

    /// Sends `event` with `details`.
    pub(crate) fn send(&self, event: &str, details: Value) {
        let Some(to) = self.to else { return };
        let Ok(name) = std::ffi::CString::new(event) else { return };
        let bytes = serde_json::to_vec(&details).unwrap_or_default();
        let _one = self.one_at_a_time.lock().unwrap_or_else(|p| p.into_inner());
        unsafe { to(self.ctx, name.as_ptr(), bytes.as_ptr(), bytes.len()) };
    }

    /// `progress` with how far a copy has come.
    pub(crate) fn progress(&self, done: u64, total: u64) {
        self.send("progress", json!({ "done": done, "total": total }));
    }
}

/// Lets go of a handle. The object goes once nothing in progress still uses it. Unknown handles and 0 are ignored.
#[no_mangle]
pub extern "C" fn onii_sync_release(handle: u64) {
    let _ = catch_unwind(|| {
        let taken = handles().lock().unwrap_or_else(|p| p.into_inner()).remove(&handle);
        drop(taken);
    });
}

/// Gives back a buffer the library allocated. An empty one is fine.
///
/// # Safety
/// `buf` came from this library and is not used again.
#[no_mangle]
pub unsafe extern "C" fn onii_sync_buf_free(buf: OniiSyncBuf) {
    if !buf.ptr.is_null() {
        drop(Vec::from_raw_parts(buf.ptr, buf.len, buf.cap));
    }
}

/// Fills `out` with a copy of `len` bytes from `data`: how a program's host writes its answer. Whatever `out` held
/// is freed first.
///
/// # Safety
/// `out` is a buffer the library passed to the host (or an empty one); `data` is valid for `len` bytes or null.
#[no_mangle]
pub unsafe extern "C" fn onii_sync_buf_set(out: *mut OniiSyncBuf, data: *const u8, len: usize) -> i32 {
    if out.is_null() || (data.is_null() && len > 0) {
        return ONII_SYNC_ERR_ARGUMENT;
    }
    let bytes = if len == 0 { Vec::new() } else { std::slice::from_raw_parts(data, len).to_vec() };
    onii_sync_buf_free(out.read());
    out.write(buf_from(bytes));
    ONII_SYNC_OK
}

/// Registers a program's host: the function the library asks while it serves a connection for this program
/// (`serve`). `drop` is called with `ctx` once the host handle is released and no connection still uses it.
///
/// # Safety
/// `answer` is safe to call from any thread with `ctx`; `out` is valid for one handle.
#[no_mangle]
pub unsafe extern "C" fn onii_sync_host_new(answer: OniiSyncHostFn, ctx: *mut c_void, drop: OniiSyncDropFn, out: *mut u64) -> i32 {
    let (Some(answer), false) = (answer, out.is_null()) else { return ONII_SYNC_ERR_ARGUMENT };
    out.write(insert(Object::Host(Arc::new(CHost::new(answer, ctx, drop)))));
    ONII_SYNC_OK
}

/// Registers a stream the program opened (a socket, a pipe, a tunnel of its own), for `serve` or
/// `session.open_stream`. The first of those to use the handle takes the stream; `drop` is called with `ctx` when it
/// is done with it, or when the handle is released unused.
///
/// # Safety
/// `read` and `write` are safe to call from the thread that uses the stream, with `ctx`; `out` is valid for one
/// handle.
#[no_mangle]
pub unsafe extern "C" fn onii_sync_stream_new(
    read: OniiSyncReadFn,
    write: OniiSyncWriteFn,
    ctx: *mut c_void,
    drop: OniiSyncDropFn,
    out: *mut u64,
) -> i32 {
    let (Some(read), Some(write), false) = (read, write, out.is_null()) else { return ONII_SYNC_ERR_ARGUMENT };
    out.write(insert(Object::Stream(Arc::new(Mutex::new(Some(CStream::new(read, write, ctx, drop)))))));
    ONII_SYNC_OK
}

fn version_number() -> u32 {
    let mut parts = env!("CARGO_PKG_VERSION").split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let (major, minor, patch) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    major << 16 | minor << 8 | patch
}

unsafe fn text<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    CStr::from_ptr(p).to_str().ok()
}

fn buf_from(bytes: Vec<u8>) -> OniiSyncBuf {
    if bytes.is_empty() {
        return OniiSyncBuf { ptr: std::ptr::null_mut(), len: 0, cap: 0 };
    }
    let mut bytes = std::mem::ManuallyDrop::new(bytes);
    OniiSyncBuf { ptr: bytes.as_mut_ptr(), len: bytes.len(), cap: bytes.capacity() }
}

/// Why a call failed: its return code, a short stable `kind`, words a person can read, and the protocol's own code
/// when the other device gave one.
#[derive(Debug)]
pub(crate) struct CallError {
    pub code: i32,
    pub kind: &'static str,
    pub message: String,
    pub proto_code: Option<String>,
}

impl CallError {
    pub fn argument(message: impl Into<String>) -> Self {
        CallError { code: ONII_SYNC_ERR_ARGUMENT, kind: "argument", message: message.into(), proto_code: None }
    }

    pub fn failed(kind: &'static str, message: impl Into<String>) -> Self {
        CallError { code: ONII_SYNC_ERR_FAILED, kind, message: message.into(), proto_code: None }
    }

    pub fn cancelled() -> Self {
        CallError { code: ONII_SYNC_ERR_CANCELLED, kind: "cancelled", message: "Stopped.".into(), proto_code: None }
    }

    fn to_json(&self) -> Value {
        let mut v = json!({ "kind": self.kind, "message": self.message });
        if let Some(code) = &self.proto_code {
            v["code"] = json!(code);
        }
        v
    }
}

impl From<droidtop_agent_core::Error> for CallError {
    fn from(e: droidtop_agent_core::Error) -> Self {
        use droidtop_agent_core::Error as E;
        let kind = match &e {
            E::Io(_) => "io",
            E::Tls(_) => "tls",
            E::Json(_) => "json",
            E::Pairing(_) => "pairing",
            E::NotPaired => "not_paired",
            E::Remote(_) => "remote",
            E::Protocol(_) => "protocol",
            E::BadKey => "bad_key",
        };
        CallError::failed(kind, e.to_string())
    }
}

impl From<droidtop_agent_core::client::ConnectError> for CallError {
    fn from(e: droidtop_agent_core::client::ConnectError) -> Self {
        use droidtop_agent_core::client::ConnectError as C;
        match e {
            C::Unreachable(m) => CallError::failed("unreachable", m),
            C::NotPaired => {
                let mut e = CallError::failed("not_paired", C::NotPaired.to_string());
                e.proto_code = Some(droidtop_agent_core::proto::NOT_PAIRED.to_string());
                e
            }
            C::Failed(e) => e.into(),
        }
    }
}

impl From<std::io::Error> for CallError {
    fn from(e: std::io::Error) -> Self {
        CallError::failed("io", e.to_string())
    }
}

/// Everything a handle can name.
pub(crate) enum Object {
    Store(Arc<droidtop_agent_store::Store>),
    Library(Arc<Mutex<methods::LibraryObj>>),
    Cancel(Arc<cancel::Canceller>),
    Host(Arc<CHost>),
    /// Taken by the first `serve` or `session.open_stream` that uses it.
    Stream(Arc<Mutex<Option<CStream>>>),
    Session(Arc<Mutex<Option<methods::Session>>>),
    Copy(Arc<droidtop_agent_core::copy::CopyStore>),
    /// Taken by `pair.wait`.
    Showing(Arc<Mutex<Option<droidtop_agent_pair::Showing>>>),
    /// Taken by `pair.accept`.
    Offering(Arc<Mutex<Option<droidtop_agent_pair::Offering>>>),
    Comparison(Arc<pairing::ComparisonObj>),
    Apps(Arc<sync_apps::store::Store>),
    Share(Arc<shares::ShareObj>),
    Keyring(Arc<Mutex<droidtop_agent_core::locked::Keyring>>),
    #[cfg(unix)]
    Managed(Arc<droidtop_agent_core::managed_save::ManagedSaveFile>),
}

impl Object {
    fn kind(&self) -> &'static str {
        match self {
            Object::Store(_) => "store",
            Object::Library(_) => "library",
            Object::Cancel(_) => "cancel",
            Object::Host(_) => "host",
            Object::Stream(_) => "stream",
            Object::Session(_) => "session",
            Object::Copy(_) => "copy",
            Object::Showing(_) => "showing",
            Object::Offering(_) => "offering",
            Object::Comparison(_) => "comparison",
            Object::Apps(_) => "apps",
            Object::Share(_) => "share",
            Object::Keyring(_) => "keyring",
            #[cfg(unix)]
            Object::Managed(_) => "managed",
        }
    }

    fn share(&self) -> Object {
        match self {
            Object::Store(a) => Object::Store(a.clone()),
            Object::Library(a) => Object::Library(a.clone()),
            Object::Cancel(a) => Object::Cancel(a.clone()),
            Object::Host(a) => Object::Host(a.clone()),
            Object::Stream(a) => Object::Stream(a.clone()),
            Object::Session(a) => Object::Session(a.clone()),
            Object::Copy(a) => Object::Copy(a.clone()),
            Object::Showing(a) => Object::Showing(a.clone()),
            Object::Offering(a) => Object::Offering(a.clone()),
            Object::Comparison(a) => Object::Comparison(a.clone()),
            Object::Apps(a) => Object::Apps(a.clone()),
            Object::Share(a) => Object::Share(a.clone()),
            Object::Keyring(a) => Object::Keyring(a.clone()),
            #[cfg(unix)]
            Object::Managed(a) => Object::Managed(a.clone()),
        }
    }
}

fn handles() -> &'static Mutex<HashMap<u64, Object>> {
    static HANDLES: OnceLock<Mutex<HashMap<u64, Object>>> = OnceLock::new();
    HANDLES.get_or_init(Default::default)
}

pub(crate) fn insert(object: Object) -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    handles().lock().unwrap_or_else(|p| p.into_inner()).insert(id, object);
    id
}

/// The object `params[key]` names, when it is a handle of `kind`.
pub(crate) fn lookup(params: &Value, key: &str, kind: &'static str) -> Result<Object, CallError> {
    let id = params.get(key).and_then(Value::as_u64).ok_or_else(|| CallError::argument(format!("{key} needs a {kind} handle")))?;
    let table = handles().lock().unwrap_or_else(|p| p.into_inner());
    match table.get(&id) {
        Some(o) if o.kind() == kind => Ok(o.share()),
        Some(o) => Err(CallError::argument(format!("{key} is a {} handle, not a {kind} handle", o.kind()))),
        None => Err(CallError::argument(format!("{key} is not a handle this library knows (released?)"))),
    }
}
