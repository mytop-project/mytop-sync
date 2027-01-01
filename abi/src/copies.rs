//! Game copies and managed saves (#1041, slice B: B3 and B6). A copy runs on a session, reports `progress` events,
//! and stops when its cancel handle fires (crate::cancel).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use droidtop_agent_core::gamecopy::{self, Copied, GameFolder};
use droidtop_agent_core::proto::{GameRef, Request, Response};
use droidtop_agent_core::sync::LockExt;
use serde_json::{json, Value};

use crate::cancel::{self, Canceller};
use crate::host::Source;
use crate::methods::{arg, ended, opt, opt_canceller, session, with_ch, Session};
use crate::{CallError, Events};

pub(crate) fn dispatch(method: &str, p: &Value, events: &Events) -> Option<Result<Value, CallError>> {
    Some(match method {
        "game.describe" => game_describe(p),
        "game.safe_folder_name" => arg::<String>(p, "name").map(|n| json!(gamecopy::safe_folder_name(&n))),
        "session.game_describe" => session_game_describe(p),
        "session.game_pull" => session_game_pull(p, events),
        "session.game_push" => session_game_push(p, events),
        "managed.directory_identity" | "managed.open" | "managed.current" | "managed.spec" | "managed.manifest" | "managed.apply" => {
            managed::dispatch(method, p)
        }
        _ => return None,
    })
}

/// A protocol error answer from the other device, as a call's error.
pub(crate) fn remote(message: String, code: Option<String>) -> CallError {
    let mut e = CallError::failed("remote", message);
    e.proto_code = code;
    e
}

pub(crate) fn unexpected(what: &str, got: &Response) -> CallError {
    CallError::failed("protocol", format!("expected {what}, got {got:?}"))
}

/// The manifest of a game here: `game` and its `source` (a folder, or one selected file).
fn game_describe(p: &Value) -> Result<Value, CallError> {
    let (game, source) = (arg::<GameRef>(p, "game")?, arg::<Source>(p, "source")?);
    Ok(json!(source.into_game_source().describe(&game)?))
}

fn session_game_describe(p: &Value) -> Result<Value, CallError> {
    let game: GameRef = arg(p, "game")?;
    let s = session(p)?;
    let mut guard = s.locked();
    let sess = guard.as_mut().ok_or_else(ended)?;
    let response: Response = with_ch!(sess, ch => { ch.send_json(&Request::GameFiles { game })?; ch.recv_json()? });
    match response {
        Response::GameFiles { folder } => Ok(json!(folder)),
        Response::Error { message, code } => Err(remote(message, code)),
        other => Err(unexpected("a game's files", &other)),
    }
}

/// Runs a copy on the session `p` names, stoppable by `p["cancel"]`, with `progress` events. A stopped copy ends the
/// session: it stopped in the middle of an exchange.
pub(crate) fn copy_on_session<T>(
    p: &Value,
    events: &Events,
    run: impl FnOnce(&mut Session, &mut dyn FnMut(u64, u64)) -> Result<T, CallError>,
) -> Result<T, CallError> {
    let cancel: Option<Arc<Canceller>> = opt_canceller(p, "cancel")?;
    let s: Arc<Mutex<Option<Session>>> = session(p)?;
    let (result, stopped) = cancel::stoppable(|| {
        let mut guard = s.locked();
        let sess = guard.as_mut().ok_or_else(ended)?;
        let mut progress = |done: u64, total: u64| {
            events.progress(done, total);
            cancel::check(cancel.as_ref());
        };
        run(sess, &mut progress)
    });
    if stopped {
        s.locked().take();
    }
    result
}

fn session_game_pull(p: &Value, events: &Events) -> Result<Value, CallError> {
    let (game, parent, folder) = (arg::<GameRef>(p, "game")?, arg::<PathBuf>(p, "parent")?, arg::<String>(p, "folder")?);
    // Optional: the manifest the copy must match, or the version (null for none) the offered game must have.
    let manifest: Option<GameFolder> = opt(p, "manifest")?;
    let version: Option<Option<String>> = match p.get("version") {
        None => None,
        Some(v) => Some(serde_json::from_value(v.clone()).map_err(|e| CallError::argument(format!("version: {e}")))?),
    };
    let copied: Copied = copy_on_session(p, events, |sess, mut progress| {
        Ok(with_ch!(sess, ch => {
            match (&manifest, &version) {
                (Some(m), _) => gamecopy::pull_manifest(ch, &game, &parent, &folder, m, &mut progress)?,
                (None, Some(v)) => gamecopy::pull_expected(ch, &game, &parent, &folder, v.as_deref(), &mut progress)?,
                (None, None) => gamecopy::pull(ch, &game, &parent, &folder, &mut progress)?,
            }
        }))
    })?;
    Ok(json!(copied))
}

fn session_game_push(p: &Value, events: &Events) -> Result<Value, CallError> {
    let (game, folder, source) = (arg::<GameRef>(p, "game")?, arg::<String>(p, "folder")?, arg::<Source>(p, "source")?);
    let source = source.into_game_source();
    let copied: Copied = copy_on_session(p, events, |sess, mut progress| {
        Ok(with_ch!(sess, ch => { gamecopy::push_source(ch, &game, &source, &folder, &mut progress)? }))
    })?;
    Ok(json!(copied))
}

/// Managed saves: a host's exact authority over one save file (sync-core's managed_save, Unix only). A program makes
/// one and names it in its answer to `host.managed_save`.
#[cfg(unix)]
mod managed {
    use std::path::PathBuf;
    use std::sync::Arc;

    use droidtop_agent_core::managed_save::{DirectoryIdentity, ManagedSaveFile};
    use serde::Deserialize;
    use serde_json::{json, Value};

    use crate::methods::{arg, args};
    use crate::{insert, lookup, CallError, Object};

    #[derive(Deserialize)]
    struct Identity {
        device: u64,
        inode: u64,
    }

    impl From<Identity> for DirectoryIdentity {
        fn from(i: Identity) -> Self {
            DirectoryIdentity { device: i.device, inode: i.inode }
        }
    }

    fn managed(p: &Value) -> Result<Arc<ManagedSaveFile>, CallError> {
        match lookup(p, "managed", "managed")? {
            Object::Managed(m) => Ok(m),
            _ => unreachable!("lookup checks the kind"),
        }
    }

    pub(super) fn dispatch(method: &str, p: &Value) -> Result<Value, CallError> {
        match method {
            "managed.directory_identity" => {
                let id = DirectoryIdentity::existing(&arg::<PathBuf>(p, "path")?)?;
                Ok(json!({ "device": id.device, "inode": id.inode }))
            }
            "managed.open" => {
                #[derive(Deserialize)]
                struct A {
                    root: PathBuf,
                    root_id: Identity,
                    parent_id: Identity,
                    name: String,
                    max_bytes: u64,
                    archive: PathBuf,
                    archive_id: Identity,
                    #[serde(default)]
                    allow_delete: bool,
                }
                let a: A = args(p)?;
                let scope = ManagedSaveFile::open(
                    a.root,
                    a.root_id.into(),
                    a.parent_id.into(),
                    a.name,
                    a.max_bytes,
                    a.archive,
                    a.archive_id.into(),
                    a.allow_delete,
                )?;
                Ok(json!({ "managed": insert(Object::Managed(Arc::new(scope))) }))
            }
            "managed.current" => {
                managed(p)?.current()?;
                Ok(json!({}))
            }
            "managed.spec" => Ok(json!(managed(p)?.spec()?)),
            "managed.manifest" => Ok(json!(managed(p)?.manifest()?)),
            "managed.apply" => {
                let (remove, backup, device) = (arg::<Vec<String>>(p, "remove")?, arg::<bool>(p, "backup")?, arg::<String>(p, "device")?);
                Ok(json!({ "applied": managed(p)?.apply(&remove, backup, &device)? }))
            }
            _ => unreachable!("copies::dispatch sends only managed.* here"),
        }
    }
}

#[cfg(not(unix))]
mod managed {
    use serde_json::Value;

    use crate::CallError;

    pub(super) fn dispatch(_method: &str, _p: &Value) -> Result<Value, CallError> {
        Err(CallError::failed("unsupported", "managed saves need Unix (Linux, Android, macOS)"))
    }
}
