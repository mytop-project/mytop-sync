//! Every method the library answers (#1041, section 5: slice A here, slice B in the modules beside this one), by
//! name. onii-sync.methods lists the same names; a test checks the two agree.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use droidtop_agent_core::accept::Cancel;
use droidtop_agent_core::channel::Channel;
use droidtop_agent_core::client::{self, Link, RendezvousSettings, Target};
use droidtop_agent_core::context::{self, ContextDecl, Merge, RecordChange, Records};
use droidtop_agent_core::copy::{CopyFile, CopyStore};
use droidtop_agent_core::keys::PeerId;
use droidtop_agent_core::library::{self, Change, Library, Marks, ScannedGame};
use droidtop_agent_core::pairing::Kind;
use droidtop_agent_core::proto::{GameRef, Request, Response};
use droidtop_agent_core::saves::{self, Roots, SaveSpec};
use droidtop_agent_core::savesync::{self, SaveSyncRequest, Side};
use droidtop_agent_core::server;
use droidtop_agent_core::sync::LockExt;
use droidtop_agent_store::{Dirs, Store};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::cancel::Canceller;
use crate::host::HOST_CALLS;
use crate::{insert, lookup, CStream, CallError, Events, Object};

/// Runs the block with the session's channel, whatever stream it is on.
macro_rules! with_ch {
    ($sess:expr, $ch:ident => $body:block) => {
        match &mut $sess.ch {
            $crate::methods::Chan::Link($ch) => $body,
            $crate::methods::Chan::Stream($ch) => $body,
        }
    };
}
pub(crate) use with_ch;

/// The methods this library answers: name, the handle kind the method works on (`-` for none), and the version
/// it arrived in. onii-sync.methods is this list, followed by the host's callbacks.
pub(crate) const METHODS: &[(&str, &str, &str)] = &[
    ("sync.version", "-", "0.6.1"),
    ("sync.methods", "-", "0.6.1"),
    ("cancel.new", "-", "0.6.1"),
    ("cancel.fire", "cancel", "0.6.1"),
    ("store.open", "-", "0.6.1"),
    ("store.identity", "store", "0.6.1"),
    ("store.devices", "store", "0.6.1"),
    ("store.add_device", "store", "0.6.1"),
    ("store.remove_device", "store", "0.6.1"),
    ("store.seen", "store", "0.6.1"),
    ("store.is_trusted", "store", "0.6.1"),
    ("store.offers_to", "store", "0.6.1"),
    ("store.set_offer", "store", "0.6.1"),
    ("store.settings", "store", "0.6.1"),
    ("store.set_announce", "store", "0.6.1"),
    ("store.set_link", "store", "0.6.1"),
    ("store.set_mark", "store", "0.6.1"),
    ("store.library_changes", "store", "0.6.1"),
    ("library.open", "-", "0.6.1"),
    ("library.save", "library", "0.6.1"),
    ("library.records", "library", "0.6.1"),
    ("library.changes_since", "library", "0.6.1"),
    ("library.apply", "library", "0.6.1"),
    ("library.update_device", "library", "0.6.1"),
    ("library.link", "library", "0.6.1"),
    ("library.mark", "library", "0.6.1"),
    ("library.note_marks", "library", "0.6.1"),
    ("library.marks_to_write", "library", "0.6.1"),
    ("library.canonical", "library", "0.6.1"),
    ("library.title_key", "-", "0.6.1"),
    ("saves.collect", "-", "0.6.1"),
    ("saves.collect_checked", "-", "0.6.1"),
    ("saves.prefix_roots", "-", "0.6.1"),
    ("saves.local_path", "-", "0.6.1"),
    ("saves.matches", "-", "0.6.1"),
    ("context.merge", "-", "0.6.1"),
    ("context.apply", "-", "0.6.1"),
    ("context.baseline_when_deferred", "-", "0.6.1"),
    ("copy.open", "-", "0.6.1"),
    ("copy.current", "copy", "0.6.1"),
    ("copy.replace", "copy", "0.6.1"),
    ("copy.publish", "copy", "0.6.1"),
    ("session.connect", "store", "0.6.1"),
    ("session.open_stream", "store", "0.6.1"),
    ("session.info", "session", "0.6.1"),
    ("session.request", "session", "0.6.1"),
    ("session.save_sync", "session", "0.6.1"),
    ("session.bye", "session", "0.6.1"),
    ("serve", "store", "0.6.1"),
    ("pair.show", "store", "0.6.1"),
    ("pair.wait", "store", "0.6.1"),
    ("pair.pair", "store", "0.6.1"),
    // Slice B (#1041, comment of 2027-01-01).
    ("game.describe", "-", "0.6.2"),
    ("game.safe_folder_name", "-", "0.6.2"),
    ("session.game_describe", "session", "0.6.2"),
    ("session.game_pull", "session", "0.6.2"),
    ("session.game_push", "session", "0.6.2"),
    ("session.app_offer", "session", "0.6.2"),
    ("session.app_state", "session", "0.6.2"),
    ("session.app_withdraw", "session", "0.6.2"),
    ("session.app_offers", "session", "0.6.2"),
    ("session.app_push", "session", "0.6.2"),
    ("session.app_pull", "session", "0.6.2"),
    ("session.app_done", "session", "0.6.2"),
    ("apps.open", "-", "0.6.2"),
    ("apps.take_offer", "apps", "0.6.2"),
    ("apps.incoming", "apps", "0.6.2"),
    ("apps.incoming_one", "apps", "0.6.2"),
    ("apps.incoming_from", "apps", "0.6.2"),
    ("apps.answer", "apps", "0.6.2"),
    ("apps.set_incoming", "apps", "0.6.2"),
    ("apps.withdraw", "apps", "0.6.2"),
    ("apps.staging", "apps", "0.6.2"),
    ("apps.new_outgoing_files", "apps", "0.6.2"),
    ("apps.keep_outgoing", "apps", "0.6.2"),
    ("apps.outgoing", "apps", "0.6.2"),
    ("apps.outgoing_for", "apps", "0.6.2"),
    ("apps.outgoing_source", "apps", "0.6.2"),
    ("apps.set_outgoing", "apps", "0.6.2"),
    ("apps.finish_outgoing", "apps", "0.6.2"),
    ("apps.prune", "apps", "0.6.2"),
    ("apps.new_id", "-", "0.6.2"),
    ("apps.describe_file", "-", "0.6.2"),
    ("apps.read_apk", "-", "0.6.2"),
    ("apps.data_export", "-", "0.6.2"),
    ("apps.data_import", "-", "0.6.2"),
    ("atl.installed", "-", "0.6.2"),
    ("atl.app", "-", "0.6.2"),
    ("atl.make_offer", "-", "0.6.2"),
    ("atl.refusal", "-", "0.6.2"),
    ("atl.install", "-", "0.6.2"),
    ("atl.runs_here", "-", "0.6.2"),
    ("share.open", "-", "0.6.2"),
    ("mailbox.post", "share", "0.6.2"),
    ("mailbox.collect", "share", "0.6.2"),
    ("mailbox.remove", "share", "0.6.2"),
    ("mailbox.pack", "-", "0.6.2"),
    ("mailbox.unpack", "-", "0.6.2"),
    ("share_saves.read_set", "share", "0.6.2"),
    ("share_saves.sync", "share", "0.6.2"),
    ("keyring.new", "-", "0.6.2"),
    ("keyring.from_text", "-", "0.6.2"),
    ("keyring.import", "-", "0.6.2"),
    ("keyring.generate", "keyring", "0.6.2"),
    ("keyring.public_keys", "keyring", "0.6.2"),
    ("keyring.merge", "keyring", "0.6.2"),
    ("keyring.to_text", "keyring", "0.6.2"),
    ("keyring.export", "keyring", "0.6.2"),
    ("keyring.lock", "keyring", "0.6.2"),
    ("keyring.open", "keyring", "0.6.2"),
    ("locked.is_locked", "-", "0.6.2"),
    ("managed.directory_identity", "-", "0.6.2"),
    ("managed.open", "-", "0.6.2"),
    ("managed.current", "managed", "0.6.2"),
    ("managed.spec", "managed", "0.6.2"),
    ("managed.manifest", "managed", "0.6.2"),
    ("managed.apply", "managed", "0.6.2"),
    ("pair.offer", "store", "0.6.2"),
    ("pair.accept", "offering", "0.6.2"),
    ("pair.computers", "store", "0.6.2"),
    ("pair.pick", "store", "0.6.2"),
    ("pair.finish", "comparison", "0.6.2"),
    ("pair.cancel", "comparison", "0.6.2"),
    ("server.start", "store", "0.6.2"),
];

/// Whether this library lists `method`.
pub(crate) fn listed(method: &str) -> bool {
    METHODS.iter().any(|(name, _, _)| *name == method)
}

/// Requests whose exchange carries a file's raw contents after the JSON: `session.request` refuses them, since the
/// caller would have to speak the framing; the methods that move files do it inside the library.
const RAW: &[&str] = &["hello", "bye", "file_get", "file_put", "game_file_get", "game_file_put", "app_file_get", "app_file_put"];

pub(crate) fn dispatch(method: &str, p: &Value, events: &Events) -> Result<Value, CallError> {
    type Slice = fn(&str, &Value, &Events) -> Option<Result<Value, CallError>>;
    const SLICE_B: [Slice; 5] =
        [crate::copies::dispatch, crate::apps::dispatch, crate::shares::dispatch, crate::pairing::dispatch, crate::server::dispatch];
    for slice_b in SLICE_B {
        if let Some(answer) = slice_b(method, p, events) {
            return answer;
        }
    }
    match method {
        "sync.version" => Ok(json!({ "version": env!("CARGO_PKG_VERSION"), "number": crate::version_number() })),
        "sync.methods" => Ok(json!({
            "methods": METHODS.iter().map(|(n, k, s)| json!({ "name": n, "handle": k, "since": s })).collect::<Vec<_>>(),
            // Slice A's shape (names), then each callback with the version it arrived in.
            "host": HOST_CALLS.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            "callbacks": HOST_CALLS.iter().map(|(n, s)| json!({ "name": n, "since": s })).collect::<Vec<_>>(),
        })),
        "cancel.new" => Ok(json!({ "cancel": insert(Object::Cancel(Arc::new(Canceller::default()))) })),
        "cancel.fire" => {
            canceller(p, "cancel")?.fire();
            Ok(json!({}))
        }

        "store.open" => store_open(p),
        "store.identity" => {
            let s = store(p)?;
            Ok(json!({ "peer": s.peer_id().to_hex(), "name": s.name() }))
        }
        "store.devices" => Ok(json!(store(p)?.devices_now())),
        "store.add_device" => {
            #[derive(Deserialize)]
            struct A {
                peer: String,
                name: String,
                kind: Kind,
            }
            let a: A = args(p)?;
            store(p)?.add_device(peer_id(&a.peer)?, &a.name, a.kind)?;
            Ok(json!({}))
        }
        "store.remove_device" => {
            store(p)?.remove_device(&peer_id(&arg::<String>(p, "peer")?)?)?;
            Ok(json!({}))
        }
        "store.seen" => {
            let address: Option<String> = opt(p, "address")?;
            store(p)?.seen(&peer_id(&arg::<String>(p, "peer")?)?, address);
            Ok(json!({}))
        }
        "store.is_trusted" => Ok(json!(store(p)?.is_trusted(&peer_id(&arg::<String>(p, "peer")?)?))),
        "store.offers_to" => Ok(json!(store(p)?.offers_to(&peer_id(&arg::<String>(p, "peer")?)?))),
        "store.set_offer" => {
            let id = peer_id(&arg::<String>(p, "peer")?)?.to_hex();
            store(p)?.set_offer(&id, opt(p, "library")?, opt(p, "saves")?);
            Ok(json!({}))
        }
        "store.settings" => Ok(json!(*store(p)?.settings.locked())),
        "store.set_announce" => {
            let value: Option<Value> = opt(p, "value")?;
            store(p)?.set_announce(&arg::<String>(p, "plugin")?, value).map_err(|m| CallError::failed("refused", m))?;
            Ok(json!({}))
        }
        "store.set_link" => {
            let into: Option<String> = opt(p, "into")?;
            Ok(json!(store(p)?.set_link(&arg::<String>(p, "game")?, into.as_deref())))
        }
        "store.set_mark" => {
            let s = store(p)?;
            Ok(json!(s.set_mark(&arg::<String>(p, "game")?, &arg::<String>(p, "field")?, arg::<Value>(p, "value")?)))
        }
        "store.library_changes" => {
            let since: u64 = arg(p, "since")?;
            let (changes, seq) = store(p)?.library_now().changes_since(since);
            Ok(json!({ "changes": changes, "seq": seq }))
        }

        "library.open" => {
            let path: Option<PathBuf> = opt(p, "path")?;
            let lib = match &path {
                Some(path) => Library::load(path)?,
                None => Library::default(),
            };
            Ok(json!({ "library": insert(Object::Library(Arc::new(Mutex::new(LibraryObj { lib, path })))) }))
        }
        "library.save" => {
            let path: Option<PathBuf> = opt(p, "path")?;
            let l = library(p)?;
            let obj = l.locked();
            let path = path
                .or_else(|| obj.path.clone())
                .ok_or_else(|| CallError::argument("library.save needs a path for a library opened without one"))?;
            obj.lib.save(&path)?;
            Ok(json!({}))
        }
        "library.records" => {
            let l = library(p)?;
            let obj = l.locked();
            Ok(json!({ "games": obj.lib.games, "cursors": obj.lib.cursors, "seq": obj.lib.seq() }))
        }
        "library.changes_since" => {
            let since: u64 = arg(p, "since")?;
            let (changes, seq) = library(p)?.locked().lib.changes_since(since);
            Ok(json!({ "changes": changes, "seq": seq }))
        }
        "library.apply" => {
            let changes: Vec<Change> = arg(p, "changes")?;
            let l = library(p)?;
            let mut obj = l.locked();
            let applied = changes.into_iter().filter(|c| obj.lib.apply(c.clone())).count();
            Ok(json!({ "applied": applied }))
        }
        "library.update_device" => {
            let games: Vec<ScannedGame> = arg(p, "games")?;
            let (peer, name) = (peer_id(&arg::<String>(p, "peer")?)?, arg::<String>(p, "name")?);
            Ok(json!(library(p)?.locked().lib.update_device(&peer, &name, games)))
        }
        "library.link" => {
            let into: Option<String> = opt(p, "into")?;
            let (peer, game) = (peer_id(&arg::<String>(p, "peer")?)?, arg::<String>(p, "game")?);
            Ok(json!(library(p)?.locked().lib.link(&peer, &game, into.as_deref())))
        }
        "library.mark" => {
            let (peer, game, field, value) =
                (peer_id(&arg::<String>(p, "peer")?)?, arg::<String>(p, "game")?, arg::<String>(p, "field")?, arg::<Value>(p, "value")?);
            Ok(json!(library(p)?.locked().lib.mark(&peer, &game, &field, value)))
        }
        "library.note_marks" => {
            let (peer, marks) = (peer_id(&arg::<String>(p, "peer")?)?, arg::<Marks>(p, "marks")?);
            Ok(json!(library(p)?.locked().lib.note_marks(&peer, &marks)))
        }
        "library.marks_to_write" => {
            let marks: Marks = arg(p, "marks")?;
            Ok(json!(library(p)?.locked().lib.marks_to_write(&marks)))
        }
        "library.canonical" => {
            let key: String = arg(p, "key")?;
            Ok(json!(library(p)?.locked().lib.canonical(&key)))
        }
        "library.title_key" => Ok(json!(library::title_key(&arg::<String>(p, "title")?))),

        "saves.collect" => {
            let (spec, roots) = (arg::<SaveSpec>(p, "spec")?, arg::<Roots>(p, "roots")?);
            Ok(files(saves::collect(&spec, &roots)))
        }
        "saves.collect_checked" => {
            let (spec, roots) = (arg::<SaveSpec>(p, "spec")?, arg::<Roots>(p, "roots")?);
            Ok(files(saves::collect_checked(&spec, &roots)?))
        }
        "saves.prefix_roots" => Ok(json!(saves::prefix_roots(&arg::<PathBuf>(p, "drive_c")?, &arg::<String>(p, "user")?))),
        "saves.local_path" => Ok(json!(saves::local_path(&arg::<String>(p, "name")?, &arg::<Roots>(p, "roots")?))),
        "saves.matches" => Ok(json!(arg::<SaveSpec>(p, "spec")?.matches(&arg::<String>(p, "name")?))),

        "context.merge" => {
            let decl: ContextDecl = arg(p, "decl")?;
            let (device, computer, baseline) =
                (arg::<Records>(p, "device")?, arg::<Records>(p, "computer")?, arg::<Records>(p, "baseline")?);
            Ok(json!(context::merge(&decl, &device, &computer, &baseline)))
        }
        "context.apply" => Ok(json!(context::apply(&arg::<Records>(p, "records")?, &arg::<Vec<RecordChange>>(p, "changes")?))),
        "context.baseline_when_deferred" => {
            Ok(json!(context::baseline_when_deferred(&arg::<Merge>(p, "merge")?, &arg::<Records>(p, "computer")?)))
        }

        "copy.open" => {
            let (adapters, name) = (arg::<PathBuf>(p, "adapters")?, arg::<String>(p, "context")?);
            Ok(json!({ "copy": insert(Object::Copy(Arc::new(CopyStore::open(&adapters, &name)?))) }))
        }
        "copy.current" => Ok(json!(copy(p)?.current()?)),
        "copy.replace" => {
            let (base, records, files) = (arg::<u64>(p, "base")?, arg::<Records>(p, "records")?, opt::<Vec<CopyFile>>(p, "files")?);
            Ok(json!({ "generation": copy(p)?.replace(base, records, files.unwrap_or_default())? }))
        }
        "copy.publish" => {
            let (records, files) = (arg::<Records>(p, "records")?, opt::<Vec<CopyFile>>(p, "files")?);
            Ok(json!({ "generation": copy(p)?.publish(records, files.unwrap_or_default())? }))
        }

        "session.connect" => session_connect(p),
        "session.open_stream" => session_open_stream(p),
        "session.info" => {
            let s = session(p)?;
            let guard = s.locked();
            let sess = guard.as_ref().ok_or_else(ended)?;
            Ok(sess.info.clone())
        }
        "session.request" => {
            let request: Value = arg(p, "request")?;
            if let Some(t) = request.get("t").and_then(Value::as_str) {
                if RAW.contains(&t) {
                    return Err(CallError::argument(format!("session.request does not send {t}; the library's own methods do")));
                }
            }
            let request: Request =
                serde_json::from_value(request).map_err(|e| CallError::argument(format!("request is not a request ({e})")))?;
            let s = session(p)?;
            let mut guard = s.locked();
            let sess = guard.as_mut().ok_or_else(ended)?;
            let response: Response = with_ch!(sess, ch => { ch.send_json(&request)?; ch.recv_json()? });
            Ok(json!(response))
        }
        "session.save_sync" => session_save_sync(p),
        "session.bye" => {
            let s = session(p)?;
            if let Some(mut sess) = s.locked().take() {
                with_ch!(sess, ch => { let _ = ch.send_json(&Request::Bye); });
            }
            Ok(json!({}))
        }

        "serve" => serve(p),

        "pair.show" => {
            let s = store(p)?;
            let showing = droidtop_agent_pair::listen().map_err(|m| CallError::failed("pairing", m))?;
            let places: Vec<Value> = showing.places.iter().map(|pl| json!({ "label": pl.label, "address": pl.address })).collect();
            let answer = json!({
                "code": showing.code,
                "port": showing.port,
                "addresses": showing.addresses,
                "places": places,
                "invite": showing.invite(&s),
                "for_ms": showing.until.saturating_duration_since(std::time::Instant::now()).as_millis() as u64,
            });
            let mut answer = answer;
            answer["showing"] = json!(insert(Object::Showing(Arc::new(Mutex::new(Some(showing))))));
            Ok(answer)
        }
        "pair.wait" => {
            let s = store(p)?;
            let showing = match lookup(p, "showing", "showing")? {
                Object::Showing(sh) => sh.locked().take().ok_or_else(|| CallError::argument("showing was already waited on"))?,
                _ => unreachable!("lookup checks the kind"),
            };
            let token = match p.get("cancel") {
                Some(_) => cancel(p, "cancel")?,
                None => Arc::new(Cancel::new()),
            };
            match droidtop_agent_pair::wait(&s, showing, &token) {
                Ok(name) => Ok(json!({ "name": name })),
                Err(_) if token.is_cancelled() => Err(CallError::cancelled()),
                Err(m) => Err(CallError::failed("pairing", m)),
            }
        }
        "pair.pair" => {
            let (s, input) = (store(p)?, arg::<String>(p, "input")?);
            let name = droidtop_agent_pair::pair(&s, &input).map_err(|m| CallError::failed("pairing", m))?;
            Ok(json!({ "name": name }))
        }

        _ => Err(CallError {
            code: crate::ONII_SYNC_ERR_UNKNOWN_METHOD,
            kind: "unknown_method",
            message: format!("this library has no method {method}"),
            proto_code: None,
        }),
    }
}

/// A library opened with `library.open`, and where it was read from.
pub(crate) struct LibraryObj {
    lib: Library,
    path: Option<PathBuf>,
}

/// A session: its channel, what its hello said, and this device's name.
pub(crate) struct Session {
    pub(crate) ch: Chan,
    info: Value,
    /// This device's name, for the copy it keeps of its own saves.
    own_name: String,
    /// The other device's name.
    name: String,
}

pub(crate) enum Chan {
    Link(Channel<Link>),
    Stream(Channel<CStream>),
}

pub(crate) fn ended() -> CallError {
    CallError::argument("the session has ended (session.bye)")
}

pub(crate) fn args<T: DeserializeOwned>(p: &Value) -> Result<T, CallError> {
    serde_json::from_value(p.clone()).map_err(|e| CallError::argument(e.to_string()))
}

pub(crate) fn arg<T: DeserializeOwned>(p: &Value, key: &str) -> Result<T, CallError> {
    let v = p.get(key).ok_or_else(|| CallError::argument(format!("the parameters need {key}")))?;
    serde_json::from_value(v.clone()).map_err(|e| CallError::argument(format!("{key}: {e}")))
}

pub(crate) fn opt<T: DeserializeOwned>(p: &Value, key: &str) -> Result<Option<T>, CallError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone()).map(Some).map_err(|e| CallError::argument(format!("{key}: {e}"))),
    }
}

pub(crate) fn peer_id(hex: &str) -> Result<PeerId, CallError> {
    PeerId::from_hex(hex).map_err(|_| CallError::argument(format!("{hex:?} is not a device id (64 hex digits)")))
}

pub(crate) fn files(list: Vec<(String, PathBuf)>) -> Value {
    json!(list.into_iter().map(|(name, path)| json!({ "name": name, "path": path })).collect::<Vec<_>>())
}

pub(crate) fn store(p: &Value) -> Result<Arc<Store>, CallError> {
    match lookup(p, "store", "store")? {
        Object::Store(s) => Ok(s),
        _ => unreachable!("lookup checks the kind"),
    }
}

pub(crate) fn library(p: &Value) -> Result<Arc<Mutex<LibraryObj>>, CallError> {
    match lookup(p, "library", "library")? {
        Object::Library(l) => Ok(l),
        _ => unreachable!("lookup checks the kind"),
    }
}

pub(crate) fn canceller(p: &Value, key: &str) -> Result<Arc<Canceller>, CallError> {
    match lookup(p, key, "cancel")? {
        Object::Cancel(c) => Ok(c),
        _ => unreachable!("lookup checks the kind"),
    }
}

/// The cancel handle `p[key]` names, when one was passed.
pub(crate) fn opt_canceller(p: &Value, key: &str) -> Result<Option<Arc<Canceller>>, CallError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => canceller(p, key).map(Some),
    }
}

fn cancel(p: &Value, key: &str) -> Result<Arc<Cancel>, CallError> {
    canceller(p, key).map(|c| c.token.clone())
}

pub(crate) fn copy(p: &Value) -> Result<Arc<CopyStore>, CallError> {
    match lookup(p, "copy", "copy")? {
        Object::Copy(c) => Ok(c),
        _ => unreachable!("lookup checks the kind"),
    }
}

pub(crate) fn session(p: &Value) -> Result<Arc<Mutex<Option<Session>>>, CallError> {
    match lookup(p, "session", "session")? {
        Object::Session(s) => Ok(s),
        _ => unreachable!("lookup checks the kind"),
    }
}

/// Takes the stream `p[key]` names; it is used once.
pub(crate) fn take_stream(p: &Value, key: &str) -> Result<CStream, CallError> {
    match lookup(p, key, "stream")? {
        Object::Stream(s) => s.locked().take().ok_or_else(|| CallError::argument(format!("{key} was already used"))),
        _ => unreachable!("lookup checks the kind"),
    }
}

fn store_open(p: &Value) -> Result<Value, CallError> {
    #[derive(Deserialize)]
    struct Folders {
        config: PathBuf,
        data: PathBuf,
        computer: PathBuf,
    }
    let folders: Option<Folders> = opt(p, "dirs")?;
    let store = match folders {
        // The platform's own places (or DROIDTOP_AGENT_HOME), as the agent and Pythia open it.
        None => Store::open()?,
        Some(f) => {
            for dir in [&f.config, &f.data, &f.computer] {
                std::fs::create_dir_all(dir)?;
            }
            Store::open_in(Dirs { config: f.config, data: f.data, computer: f.computer })?
        }
    };
    let (peer, name) = (store.peer_id().to_hex(), store.name());
    Ok(json!({ "store": insert(Object::Store(Arc::new(store))), "peer": peer, "name": name }))
}

fn info(address: &str, path: &str, hello: &client::Hello, peer: &PeerId) -> Value {
    json!({
        "peer": peer.to_hex(),
        "address": address,
        "path": path,
        "name": hello.name,
        "endpoints": hello.endpoints,
        "disco": hello.disco,
        "features": hello.features,
        "moved_to": hello.moved_to.map(|m| m.to_hex()),
    })
}

fn opened(session: Session) -> Value {
    let mut answer = session.info.clone();
    answer["session"] = json!(insert(Object::Session(Arc::new(Mutex::new(Some(session))))));
    answer
}

fn session_connect(p: &Value) -> Result<Value, CallError> {
    let s = store(p)?;
    let peer = peer_id(&arg::<String>(p, "peer")?)?;
    let addresses: Vec<String> = opt(p, "addresses")?.unwrap_or_default();
    let disco: Option<String> = opt(p, "disco")?;
    // `true`: the store's own rendezvous settings, when the person turned rendezvous on; an object: these settings.
    let rendezvous = match p.get("rendezvous") {
        Some(Value::Bool(true)) => {
            let settings = s.settings.locked();
            settings.rendezvous.then(|| RendezvousSettings {
                servers: settings.discovery_servers.clone(),
                stun: settings.stun_servers.clone(),
                state: s.dirs.rendezvous(),
            })
        }
        Some(v @ Value::Object(_)) => Some(serde_json::from_value(v.clone()).map_err(|e| CallError::argument(format!("rendezvous: {e}")))?),
        _ => None,
    };
    let own_name = s.name();
    let target = Target { peer, name: &own_name, addresses: &addresses, disco: disco.as_deref(), rendezvous: rendezvous.as_ref() };
    let client::Session { ch, address, path, name, endpoints, disco, features, moved_to } = client::connect(&s.key, &target)?;
    let hello = client::Hello { name, endpoints, disco, features, moved_to };
    let info = info(&address, path.name(), &hello, &peer);
    Ok(opened(Session { ch: Chan::Link(ch), info, own_name, name: hello.name }))
}

fn session_open_stream(p: &Value) -> Result<Value, CallError> {
    let s = store(p)?;
    let peer = peer_id(&arg::<String>(p, "peer")?)?;
    let stream = take_stream(p, "stream")?;
    let mut ch = Channel::connect(stream, &s.key, &peer)?;
    let own_name = s.name();
    let hello = client::hello_on(&mut ch, &s.key, &own_name)?;
    let info = info("", "stream", &hello, &peer);
    Ok(opened(Session { ch: Chan::Stream(ch), info, own_name, name: hello.name }))
}

fn session_save_sync(p: &Value) -> Result<Value, CallError> {
    #[derive(Deserialize)]
    struct A {
        game: GameRef,
        roots: Roots,
        /// The baseline file for this computer and game.
        baseline: PathBuf,
        /// This game's archive folder here.
        archive: PathBuf,
        #[serde(default)]
        choice: Option<Side>,
        /// What the computer expects the save spec to be, when this device already knows it.
        #[serde(default)]
        expected: Option<SaveSpec>,
    }
    let a: A = args(p)?;
    let s = session(p)?;
    let mut guard = s.locked();
    let sess = guard.as_mut().ok_or_else(ended)?;
    let (own_name, computer) = (sess.own_name.clone(), sess.name.clone());
    let req = SaveSyncRequest {
        game: a.game,
        roots: &a.roots,
        baseline_path: &a.baseline,
        archive_dir: &a.archive,
        name: &own_name,
        computer: &computer,
        choice: a.choice,
    };
    let outcome = with_ch!(sess, ch => {
        match &a.expected {
            Some(expected) => savesync::sync_expected(ch, &req, expected)?,
            None => savesync::sync(ch, &req)?,
        }
    });
    Ok(json!(outcome))
}

fn serve(p: &Value) -> Result<Value, CallError> {
    let s = store(p)?;
    let host = match lookup(p, "host", "host")? {
        Object::Host(h) => h,
        _ => unreachable!("lookup checks the kind"),
    };
    let stream = take_stream(p, "stream")?;
    // The identity this computer is moving away from is still answered, with the move in its hello.
    let mut keys = vec![&s.key];
    if let Some(previous) = &s.previous {
        keys.push(previous);
    }
    let (mut ch, which) = Channel::accept_any(stream, &keys, |peer| s.is_trusted(peer))?;
    let peer = ch.peer();
    if which == 0 {
        server::serve(&mut ch, &*host)?;
    } else {
        server::serve_moved(&mut ch, &*host, s.moved())?;
    }
    Ok(json!({ "peer": peer.to_hex() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_methods_file_lists_every_method_and_callback() {
        let listed: Vec<String> = include_str!("../onii-sync.methods")
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .map(str::to_owned)
            .collect();
        let mut expected: Vec<String> = METHODS.iter().map(|(n, k, s)| format!("{n}\t{k}\t{s}")).collect();
        expected.extend(HOST_CALLS.iter().map(|(n, since)| format!("{n}\tcallback\t{since}")));
        assert_eq!(listed, expected, "abi/onii-sync.methods differs from METHODS and HOST_CALLS");
    }

    #[test]
    fn every_listed_method_is_answered() {
        // store.open with no folders opens the platform's own places, which a test must not touch.
        for (name, _, _) in METHODS.iter().filter(|(n, _, _)| *n != "store.open") {
            // Empty parameters: every method is known, so the worst is a missing parameter.
            if let Err(e) = dispatch(name, &json!({}), &Events::none()) {
                assert_ne!(e.code, crate::ONII_SYNC_ERR_UNKNOWN_METHOD, "{name} is listed but not answered");
            }
        }
        assert_eq!(dispatch("no.such", &json!({}), &Events::none()).unwrap_err().code, crate::ONII_SYNC_ERR_UNKNOWN_METHOD);
    }
}
