//! A program's host (#1041, S4): `server::Host` answered by one C callback. Each question is a method named
//! `host.<question>` with JSON parameters; the program answers JSON, or [`ONII_SYNC_UNSUPPORTED`] for today's
//! default, which a library newer than the program also gets for a question the program does not know.

use std::ffi::{c_void, CString};
use std::path::{Path, PathBuf};

use droidtop_agent_core::apps::{AppOffer, OfferState, Outcome};
use droidtop_agent_core::context::{AdapterOffer, RecordChange, Records};
use droidtop_agent_core::copy::{Copy, CopyFile};
use droidtop_agent_core::gamecopy::GameSource;
use droidtop_agent_core::keys::PeerId;
use droidtop_agent_core::library::Change;
use droidtop_agent_core::proto::{Announcements, GameRef, Launch, Offer, StreamAsk, Watch};
use droidtop_agent_core::saves::{Roots, SaveSpec};
use droidtop_agent_core::server::{Host, SaveFilePolicy};
use droidtop_agent_core::{Error, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{onii_sync_buf_free, OniiSyncBuf, OniiSyncDropFn, ONII_SYNC_OK, ONII_SYNC_UNSUPPORTED};

type AnswerFn =
    unsafe extern "C" fn(ctx: *mut c_void, method: *const std::ffi::c_char, params: *const u8, len: usize, reply: *mut OniiSyncBuf) -> i32;

/// Every question the library may ask a host, with the version it arrived in; in onii-sync.methods as `callback`.
pub(crate) const HOST_CALLS: &[(&str, &str)] = &[
    ("host.name", "0.6.1"),
    ("host.endpoints", "0.6.1"),
    ("host.disco_id", "0.6.1"),
    ("host.hello", "0.6.1"),
    ("host.extra_features", "0.6.1"),
    ("host.offers", "0.6.1"),
    ("host.syncs_contexts", "0.6.1"),
    ("host.saves", "0.6.1"),
    ("host.save_file_policy", "0.6.1"),
    ("host.archive_dir", "0.6.1"),
    ("host.game_folder", "0.6.1"),
    ("host.game_source", "0.6.1"),
    ("host.game_inbox", "0.6.1"),
    ("host.game_inbox_for", "0.6.1"),
    ("host.game_arrived", "0.6.1"),
    ("host.saves_synced", "0.6.1"),
    ("host.announce", "0.6.1"),
    ("host.launch_game", "0.6.1"),
    ("host.watch", "0.6.1"),
    ("host.app_offered", "0.6.1"),
    ("host.app_offer_state", "0.6.1"),
    ("host.app_withdrawn", "0.6.1"),
    ("host.app_staging", "0.6.1"),
    ("host.app_arrived", "0.6.1"),
    ("host.apps_for", "0.6.1"),
    ("host.app_source", "0.6.1"),
    ("host.app_done", "0.6.1"),
    ("host.library_pull", "0.6.1"),
    ("host.library_push", "0.6.1"),
    ("host.context_pull", "0.6.1"),
    ("host.context_push", "0.6.1"),
    ("host.context_copy", "0.6.1"),
    ("host.context_copy_put", "0.6.1"),
    ("host.managed_save", "0.6.2"),
];

/// The program's host.
pub struct CHost {
    answer: AnswerFn,
    ctx: *mut c_void,
    drop: OniiSyncDropFn,
    /// The managed saves the program named in answers to `host.managed_save`, by handle. An entry is never removed
    /// or replaced while the host lives, so a reference into one lives as long as the host.
    #[cfg(unix)]
    managed: std::sync::Mutex<std::collections::HashMap<u64, std::sync::Arc<droidtop_agent_core::managed_save::ManagedSaveFile>>>,
}

// onii_sync_host_new's contract: `answer` is safe to call from any thread with `ctx`.
unsafe impl Send for CHost {}
unsafe impl Sync for CHost {}

impl Drop for CHost {
    fn drop(&mut self) {
        if let Some(drop) = self.drop {
            unsafe { drop(self.ctx) }
        }
    }
}

/// What the program said.
enum Answer {
    Value(Value),
    Default,
    Refused(String),
}

impl CHost {
    pub(crate) fn new(answer: AnswerFn, ctx: *mut c_void, drop: OniiSyncDropFn) -> Self {
        CHost {
            answer,
            ctx,
            drop,
            #[cfg(unix)]
            managed: Default::default(),
        }
    }

    fn ask(&self, method: &str, params: Value) -> Answer {
        debug_assert!(HOST_CALLS.iter().any(|(n, _)| *n == method), "{method} is not listed in HOST_CALLS");
        let name = CString::new(method).expect("method names have no NUL");
        let params = serde_json::to_vec(&params).unwrap_or_default();
        let mut reply = OniiSyncBuf { ptr: std::ptr::null_mut(), len: 0, cap: 0 };
        let code = unsafe { (self.answer)(self.ctx, name.as_ptr(), params.as_ptr(), params.len(), &mut reply) };
        let bytes = if reply.ptr.is_null() { Vec::new() } else { unsafe { std::slice::from_raw_parts(reply.ptr, reply.len).to_vec() } };
        unsafe { onii_sync_buf_free(reply) };
        match code {
            ONII_SYNC_OK => {
                Answer::Value(if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap_or(Value::Null) })
            }
            ONII_SYNC_UNSUPPORTED => Answer::Default,
            _ => Answer::Refused(refusal(&bytes)),
        }
    }

    /// The answer as `T`; `None` for the default, a refusal, or an answer of another shape.
    fn get<T: DeserializeOwned>(&self, method: &str, params: Value) -> Option<T> {
        match self.ask(method, params) {
            Answer::Value(v) => serde_json::from_value(v).ok(),
            _ => None,
        }
    }

    /// The answer as `T`, or the error to report: the program's refusal, `default` for "use the default", and
    /// a protocol error for an answer of another shape.
    fn result<T: DeserializeOwned>(&self, method: &str, params: Value, default: impl FnOnce() -> Result<T>) -> Result<T> {
        match self.ask(method, params) {
            Answer::Value(v) => {
                serde_json::from_value(v).map_err(|e| Error::Protocol(format!("this device's answer to {method} was not understood ({e})")))
            }
            Answer::Default => default(),
            Answer::Refused(message) => Err(Error::Protocol(message)),
        }
    }

    /// For questions answered with a value or words to show: the program's refusal is the words.
    fn either<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        default: impl FnOnce() -> std::result::Result<T, String>,
    ) -> std::result::Result<T, String> {
        match self.ask(method, params) {
            Answer::Value(v) => serde_json::from_value(v).map_err(|e| format!("this device's answer to {method} was not understood ({e})")),
            Answer::Default => default(),
            Answer::Refused(message) => Err(message),
        }
    }

    fn tell(&self, method: &str, params: Value) {
        let _ = self.ask(method, params);
    }
}

/// The words in a refusal: its `message`, or the text as it came.
fn refusal(bytes: &[u8]) -> String {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(o)) => o.get("message").and_then(Value::as_str).unwrap_or("this device refused").to_owned(),
        Ok(Value::String(s)) => s,
        _ if bytes.is_empty() => "this device refused".into(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn peer(p: &PeerId) -> Value {
    json!(p.to_hex())
}

fn path(p: &Path) -> Value {
    json!(p.to_string_lossy())
}

#[derive(Deserialize)]
struct Pulled {
    changes: Vec<Change>,
    seq: u64,
}

#[derive(Deserialize)]
struct Saves {
    spec: SaveSpec,
    roots: Roots,
}

#[derive(Deserialize)]
struct Policy {
    name: String,
    max_bytes: u64,
}

#[derive(Deserialize)]
struct Folder {
    path: PathBuf,
    #[serde(default)]
    version: Option<String>,
}

/// Where a game copy comes from: a folder, or one explicitly selected file (a ROM).
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Source {
    Folder {
        path: PathBuf,
        #[serde(default)]
        version: Option<String>,
    },
    SingleFile {
        path: PathBuf,
        #[serde(default)]
        version: Option<String>,
    },
}

impl Source {
    pub(crate) fn into_game_source(self) -> GameSource {
        match self {
            Source::Folder { path, version } => GameSource::Folder { path, version },
            Source::SingleFile { path, version } => GameSource::SingleFile { path, version },
        }
    }
}

#[derive(Deserialize)]
struct StateAndOffer {
    state: OfferState,
    offer: AppOffer,
}

#[derive(Deserialize)]
struct OfferAndFolder {
    offer: AppOffer,
    folder: PathBuf,
}

#[derive(Deserialize)]
struct Pushed {
    #[serde(default)]
    wait: Option<String>,
}

#[derive(Deserialize)]
struct Put {
    generation: u64,
    #[serde(default)]
    wait: Option<String>,
}

impl Host for CHost {
    fn name(&self) -> String {
        self.get("host.name", json!({})).unwrap_or_default()
    }

    fn endpoints(&self) -> Vec<String> {
        self.get("host.endpoints", json!({})).unwrap_or_default()
    }

    fn disco_id(&self) -> Option<String> {
        self.get::<Option<String>>("host.disco_id", json!({})).flatten()
    }

    fn hello(&self, p: &PeerId, disco: Option<&str>) {
        self.tell("host.hello", json!({ "peer": peer(p), "disco": disco }));
    }

    fn extra_features(&self) -> Vec<String> {
        self.get("host.extra_features", json!({})).unwrap_or_default()
    }

    fn offers(&self, p: &PeerId) -> Offer {
        self.get("host.offers", json!({ "peer": peer(p) })).unwrap_or_default()
    }

    fn syncs_contexts(&self, p: &PeerId) -> bool {
        self.get("host.syncs_contexts", json!({ "peer": peer(p) })).unwrap_or(false)
    }

    fn saves(&self, game: &GameRef) -> Option<(SaveSpec, Roots)> {
        self.get::<Option<Saves>>("host.saves", json!({ "game": game })).flatten().map(|s| (s.spec, s.roots))
    }

    #[cfg(unix)]
    fn managed_save(&self, p: &PeerId, game: &GameRef) -> Option<Result<&droidtop_agent_core::managed_save::ManagedSaveFile>> {
        use droidtop_agent_core::sync::LockExt;
        // "use the default" and null: the old save flow. A refusal, or an answer that names no managed save, is a
        // refusal, never the old flow (sync-core's rule for this question).
        let handle = match self.ask("host.managed_save", json!({ "peer": peer(p), "game": game })) {
            Answer::Default | Answer::Value(Value::Null) => return None,
            Answer::Refused(message) => return Some(Err(Error::Protocol(message))),
            Answer::Value(v) => v.get("managed").and_then(Value::as_u64),
        };
        let named = handle.and_then(|h| match crate::lookup(&json!({ "managed": h }), "managed", "managed") {
            Ok(crate::Object::Managed(m)) => Some((h, m)),
            _ => None,
        });
        let Some((handle, scope)) = named else {
            return Some(Err(Error::Protocol("this device's answer to host.managed_save named no managed save".into())));
        };
        let kept = self.managed.locked().entry(handle).or_insert(scope).clone();
        // SAFETY: `self.managed` keeps this Arc, and entries are never removed or replaced while the host lives, so
        // the value it points to outlives the `&self` borrow the reference is tied to.
        Some(Ok(unsafe { &*std::sync::Arc::as_ptr(&kept) }))
    }

    fn save_file_policy(&self, game: &GameRef) -> Option<SaveFilePolicy> {
        self.get::<Option<Policy>>("host.save_file_policy", json!({ "game": game }))
            .flatten()
            .map(|p| SaveFilePolicy { name: p.name, max_bytes: p.max_bytes })
    }

    fn archive_dir(&self, game: &GameRef) -> PathBuf {
        // Required whenever host.saves answers; without an answer, a folder of the library's own under the temporary
        // folder, so a save sync never writes into the working directory.
        self.get("host.archive_dir", json!({ "game": game }))
            .unwrap_or_else(|| std::env::temp_dir().join("onii-sync-archive").join(droidtop_agent_core::hex::encode(game.key.as_bytes())))
    }

    fn game_folder(&self, game: &GameRef) -> Option<(PathBuf, Option<String>)> {
        self.get::<Option<Folder>>("host.game_folder", json!({ "game": game })).flatten().map(|f| (f.path, f.version))
    }

    fn game_source(&self, game: &GameRef) -> Option<GameSource> {
        match self.ask("host.game_source", json!({ "game": game })) {
            Answer::Value(v) => serde_json::from_value::<Option<Source>>(v).ok().flatten().map(Source::into_game_source),
            Answer::Default => self.game_folder(game).map(|(path, version)| GameSource::Folder { path, version }),
            Answer::Refused(_) => None,
        }
    }

    fn game_inbox(&self) -> std::result::Result<PathBuf, String> {
        self.either("host.game_inbox", json!({}), || Err("this computer takes no games".into()))
    }

    fn game_inbox_for(&self, game: &GameRef) -> std::result::Result<PathBuf, String> {
        self.either("host.game_inbox_for", json!({ "game": game }), || {
            if game.key.starts_with("rom:") {
                return Err("this computer has not selected a destination for that ROM".into());
            }
            self.game_inbox()
        })
    }

    fn game_arrived(&self, game: &GameRef, folder: &Path) {
        self.tell("host.game_arrived", json!({ "game": game, "folder": path(folder) }));
    }

    fn saves_synced(&self, p: &PeerId, game: &GameRef, sent: usize, received: usize, removed: usize) {
        self.tell("host.saves_synced", json!({ "peer": peer(p), "game": game, "sent": sent, "received": received, "removed": removed }));
    }

    fn announce(&self, p: &PeerId, theirs: Announcements) -> Result<Announcements> {
        self.result("host.announce", json!({ "peer": peer(p), "theirs": theirs }), || {
            Err(Error::Protocol("this device keeps no announcements".into()))
        })
    }

    fn launch_game(&self, p: &PeerId, game: &GameRef, stream: Option<&StreamAsk>) -> Launch {
        match self.ask("host.launch_game", json!({ "peer": peer(p), "game": game, "stream": stream })) {
            Answer::Value(v) => serde_json::from_value(v)
                .unwrap_or_else(|e| Launch::Failed { message: format!("this computer's answer was not understood ({e})") }),
            Answer::Default => Launch::Failed { message: "this computer cannot start games".into() },
            Answer::Refused(message) => Launch::Failed { message },
        }
    }

    fn watch(&self, p: &PeerId, stream: &StreamAsk) -> Watch {
        match self.ask("host.watch", json!({ "peer": peer(p), "stream": stream })) {
            Answer::Value(v) => serde_json::from_value(v)
                .unwrap_or_else(|e| Watch::Failed { message: format!("this computer's answer was not understood ({e})") }),
            Answer::Default => Watch::Failed { message: "this computer cannot stream its desktop".into() },
            Answer::Refused(message) => Watch::Failed { message },
        }
    }

    fn app_offered(&self, p: &PeerId, offer: AppOffer) -> std::result::Result<OfferState, String> {
        self.either("host.app_offered", json!({ "peer": peer(p), "offer": offer }), || Err("this device does not take apps".into()))
    }

    fn app_offer_state(&self, p: &PeerId, id: &str) -> Option<(OfferState, AppOffer)> {
        self.get::<Option<StateAndOffer>>("host.app_offer_state", json!({ "peer": peer(p), "id": id }))
            .flatten()
            .map(|s| (s.state, s.offer))
    }

    fn app_withdrawn(&self, p: &PeerId, id: &str) {
        self.tell("host.app_withdrawn", json!({ "peer": peer(p), "id": id }));
    }

    fn app_staging(&self, p: &PeerId) -> std::result::Result<PathBuf, String> {
        self.either("host.app_staging", json!({ "peer": peer(p) }), || Err("this device does not take apps".into()))
    }

    fn app_arrived(&self, p: &PeerId, offer: &AppOffer, folder: &Path) -> OfferState {
        match self.ask("host.app_arrived", json!({ "peer": peer(p), "offer": offer, "folder": path(folder) })) {
            Answer::Value(v) => serde_json::from_value(v)
                .unwrap_or_else(|e| OfferState::Failed { message: format!("this device's answer was not understood ({e})") }),
            Answer::Default => OfferState::Failed { message: "this device does not take apps".into() },
            Answer::Refused(message) => OfferState::Failed { message },
        }
    }

    fn apps_for(&self, p: &PeerId) -> Vec<AppOffer> {
        self.get("host.apps_for", json!({ "peer": peer(p) })).unwrap_or_default()
    }

    fn app_source(&self, p: &PeerId, id: &str) -> Option<(AppOffer, PathBuf)> {
        self.get::<Option<OfferAndFolder>>("host.app_source", json!({ "peer": peer(p), "id": id })).flatten().map(|s| (s.offer, s.folder))
    }

    fn app_done(&self, p: &PeerId, id: &str, outcome: Outcome) {
        self.tell("host.app_done", json!({ "peer": peer(p), "id": id, "outcome": outcome }));
    }

    fn library_pull(&self, p: &PeerId, since: u64) -> Result<(Vec<Change>, u64)> {
        self.result::<Pulled>("host.library_pull", json!({ "peer": peer(p), "since": since }), || {
            Err(Error::Protocol("this device keeps no library".into()))
        })
        .map(|p| (p.changes, p.seq))
    }

    fn library_push(&self, p: &PeerId, changes: Vec<Change>) -> Result<()> {
        self.result::<Value>("host.library_push", json!({ "peer": peer(p), "changes": changes }), || {
            Err(Error::Protocol("this device keeps no library".into()))
        })
        .map(|_| ())
    }

    fn context_pull(&self, context: &str, offer: Option<&AdapterOffer>) -> Result<Records> {
        self.result("host.context_pull", json!({ "context": context, "offer": offer }), || {
            Err(Error::Protocol(format!("this device keeps no {context}")))
        })
    }

    fn context_push(&self, context: &str, changes: Vec<RecordChange>) -> Result<Option<String>> {
        self.result::<Pushed>("host.context_push", json!({ "context": context, "changes": changes }), || {
            Err(Error::Protocol(format!("this device keeps no {context}")))
        })
        .map(|p| p.wait)
    }

    fn context_copy(&self, context: &str) -> Result<Copy> {
        self.result("host.context_copy", json!({ "context": context }), || {
            Err(Error::Protocol(format!("this device keeps no copy of {context}")))
        })
    }

    fn context_copy_put(
        &self,
        context: &str,
        base_generation: u64,
        records: Records,
        files: Vec<CopyFile>,
    ) -> Result<(u64, Option<String>)> {
        self.result::<Put>(
            "host.context_copy_put",
            json!({ "context": context, "base_generation": base_generation, "records": records, "files": files }),
            || Err(Error::Protocol(format!("this device keeps no copy of {context}"))),
        )
        .map(|p| (p.generation, p.wait))
    }
}
