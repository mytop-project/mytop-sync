//! Android apps following the person between paired devices (#1041, slice B, B4): the protocol on a session
//! (sync-core's apps), the offers kept on disk, an app's data archive, reading an APK, and ATL on Linux (sync-apps).

use std::path::PathBuf;
use std::sync::Arc;

use droidtop_agent_core::apps::{self, AppOffer, OfferState, Outcome};
use droidtop_agent_core::sync::LockExt;
use serde::Deserialize;
use serde_json::{json, Value};
use sync_apps::atl::{Atl, InstalledApp};
use sync_apps::store::Store;

use crate::copies::copy_on_session;
use crate::methods::{arg, ended, listed, opt, peer_id, session, with_ch};
use crate::{insert, lookup, CallError, Events, Object};

/// One exchange of the app protocol on the session `p` names, whatever stream it is on.
macro_rules! exchange {
    ($p:expr, $ch:ident => $body:expr) => {{
        let s = session($p)?;
        let mut guard = s.locked();
        let sess = guard.as_mut().ok_or_else(ended)?;
        with_ch!(sess, $ch => { $body })
    }};
}

pub(crate) fn dispatch(method: &str, p: &Value, events: &Events) -> Option<Result<Value, CallError>> {
    let ours = ["session.app_", "apps.", "atl."].iter().any(|prefix| method.starts_with(prefix));
    (ours && listed(method)).then(|| answer(method, p, events))
}

fn answer(method: &str, p: &Value, events: &Events) -> Result<Value, CallError> {
    Ok(match method {
        "session.app_offer" => {
            let offer: AppOffer = arg(p, "offer")?;
            json!(exchange!(p, ch => apps::offer(ch, &offer)?))
        }
        "session.app_state" => {
            let id: String = arg(p, "id")?;
            json!(exchange!(p, ch => apps::state(ch, &id)?))
        }
        "session.app_withdraw" => {
            let id: String = arg(p, "id")?;
            exchange!(p, ch => apps::withdraw(ch, &id)?);
            json!({})
        }
        "session.app_offers" => json!(exchange!(p, ch => apps::offers(ch)?)),
        "session.app_done" => {
            let (id, outcome) = (arg::<String>(p, "id")?, arg::<Outcome>(p, "outcome")?);
            exchange!(p, ch => apps::done(ch, &id, outcome.clone())?);
            json!({})
        }
        "session.app_push" => return app_push(p, events),
        "session.app_pull" => return app_pull(p, events),
        "apps.new_id" => json!(apps::new_id()),
        "apps.describe_file" => json!(apps::describe_file(&arg::<PathBuf>(p, "path")?, &arg::<String>(p, "name")?)?),
        "apps.read_apk" => return read_apk(p),
        "apps.data_export" => {
            let (internal, external, out) = (arg::<PathBuf>(p, "internal")?, opt::<PathBuf>(p, "external")?, arg::<PathBuf>(p, "out")?);
            json!({ "files": sync_apps::data::export(&internal, external.as_deref(), &out)? })
        }
        "apps.data_import" => {
            let (tar, internal, external) = (arg::<PathBuf>(p, "tar")?, arg::<PathBuf>(p, "internal")?, arg::<PathBuf>(p, "external")?);
            json!({ "files": sync_apps::data::import(&tar, &internal, &external)? })
        }
        m if m.starts_with("apps.") => return offers(m, p),
        m => return atl(m, p),
    })
}

/// Sends the offer's files from `source` (the folder the offer was made from), with `progress` events.
fn app_push(p: &Value, events: &Events) -> Result<Value, CallError> {
    let (offer, source) = (arg::<AppOffer>(p, "offer")?, arg::<PathBuf>(p, "source")?);
    let state: OfferState =
        copy_on_session(p, events, |sess, mut progress| Ok(with_ch!(sess, ch => { apps::push(ch, &offer, &source, &mut progress)? })))?;
    Ok(json!(state))
}

/// Takes an accepted offer's files into a folder of its own under `parent`, with `progress` events.
fn app_pull(p: &Value, events: &Events) -> Result<Value, CallError> {
    let (offer, parent) = (arg::<AppOffer>(p, "offer")?, arg::<PathBuf>(p, "parent")?);
    let folder: PathBuf =
        copy_on_session(p, events, |sess, mut progress| Ok(with_ch!(sess, ch => { apps::pull(ch, &offer, &parent, &mut progress)? })))?;
    Ok(json!({ "folder": folder }))
}

fn read_apk(p: &Value) -> Result<Value, CallError> {
    let info = sync_apps::apk::read(&arg::<PathBuf>(p, "path")?).map_err(|e| CallError::failed("apk", e.to_string()))?;
    Ok(json!({
        "package": info.package,
        "version_code": info.version_code,
        "version_name": info.version_name,
        "signers": info.signers,
        "abis": info.abis,
    }))
}

fn store(p: &Value) -> Result<Arc<Store>, CallError> {
    match lookup(p, "apps", "apps")? {
        Object::Apps(a) => Ok(a),
        _ => unreachable!("lookup checks the kind"),
    }
}

fn refused(message: String) -> CallError {
    CallError::failed("refused", message)
}

/// The offers kept on disk (sync-apps' store): those other devices made to this one (incoming) and those it made.
fn offers(method: &str, p: &Value) -> Result<Value, CallError> {
    if method == "apps.open" {
        let root: PathBuf = arg(p, "root")?;
        return Ok(json!({ "apps": insert(Object::Apps(Arc::new(Store::open(root)?))) }));
    }
    let a = store(p)?;
    let peer = || -> Result<_, CallError> { peer_id(&arg::<String>(p, "peer")?) };
    let id = || arg::<String>(p, "id");
    Ok(match method {
        "apps.take_offer" => {
            let (peer_name, offer, accepting) =
                (arg::<String>(p, "peer_name")?, arg::<AppOffer>(p, "offer")?, arg::<bool>(p, "accepting")?);
            json!(a.take_offer(&peer()?, &peer_name, offer, accepting).map_err(refused)?)
        }
        "apps.incoming" => json!(a.incoming()),
        "apps.incoming_one" => json!(a.incoming_one(&id()?)),
        "apps.incoming_from" => json!(a.incoming_from(&peer()?, &id()?)),
        "apps.answer" => json!(a.answer(&id()?, arg::<bool>(p, "accept")?).map_err(refused)?),
        "apps.set_incoming" => {
            a.set_incoming(&id()?, arg::<OfferState>(p, "state")?);
            json!({})
        }
        "apps.withdraw" => {
            a.withdraw(&peer()?, &id()?);
            json!({})
        }
        "apps.staging" => json!(a.staging()),
        "apps.new_outgoing_files" => json!(a.new_outgoing_files(&id()?)?),
        "apps.keep_outgoing" => {
            a.keep_outgoing(&peer()?, &arg::<String>(p, "peer_name")?, arg::<AppOffer>(p, "offer")?)?;
            json!({})
        }
        "apps.outgoing" => json!(a.outgoing()),
        "apps.outgoing_for" => json!(a.outgoing_for(&peer()?)),
        "apps.outgoing_source" => {
            json!(a.outgoing_source(&peer()?, &id()?).map(|(offer, folder)| json!({ "offer": offer, "folder": folder })))
        }
        "apps.set_outgoing" => {
            a.set_outgoing(&id()?, arg::<OfferState>(p, "state")?);
            json!({})
        }
        "apps.finish_outgoing" => {
            a.finish_outgoing(&peer()?, &id()?, arg::<Outcome>(p, "outcome")?);
            json!({})
        }
        "apps.prune" => {
            a.prune();
            json!({})
        }
        _ => return Err(unknown(method)),
    })
}

fn unknown(method: &str) -> CallError {
    CallError {
        code: crate::ONII_SYNC_ERR_UNKNOWN_METHOD,
        kind: "unknown_method",
        message: format!("this library has no method {method}"),
        proto_code: None,
    }
}

/// Where ATL is: its own places unless `atl` names them (`base`, `program`, `applications`).
fn atl_here(p: &Value) -> Result<Atl, CallError> {
    #[derive(Deserialize)]
    struct Places {
        #[serde(default)]
        base: Option<PathBuf>,
        #[serde(default)]
        program: Option<PathBuf>,
        #[serde(default)]
        applications: Option<PathBuf>,
    }
    let mut atl = Atl::from_env();
    if let Some(places) = opt::<Places>(p, "atl")? {
        atl.base = places.base.unwrap_or(atl.base);
        atl.program = places.program.unwrap_or(atl.program);
        atl.applications = places.applications.unwrap_or(atl.applications);
    }
    Ok(atl)
}

fn installed_app(app: &InstalledApp) -> Value {
    json!({
        "package": app.package,
        "label": app.label,
        "version_code": app.version_code,
        "version_name": app.version_name,
        "signers": app.signers,
        "abis": app.abis,
        "apk": app.apk,
        "apk_bytes": app.apk_bytes,
    })
}

/// Android apps run by ATL on Linux (Lavender, Lilac).
fn atl(method: &str, p: &Value) -> Result<Value, CallError> {
    if method == "atl.runs_here" {
        return Ok(json!(sync_apps::atl::runs_here(&arg::<Vec<String>>(p, "abis")?)));
    }
    let atl = atl_here(p)?;
    Ok(match method {
        "atl.installed" => json!(atl.installed().iter().map(installed_app).collect::<Vec<_>>()),
        "atl.app" => json!(atl.app(&arg::<String>(p, "package")?).as_ref().map(installed_app)),
        "atl.make_offer" => {
            let (package, with_data, folder) = (arg::<String>(p, "package")?, arg::<bool>(p, "with_data")?, arg::<PathBuf>(p, "folder")?);
            let made_ms = opt::<i64>(p, "made_ms")?.unwrap_or_else(sync_apps::store::now_ms);
            json!(atl.make_offer(&package, with_data, &folder, made_ms).map_err(refused)?)
        }
        "atl.refusal" => json!(atl.refusal(&arg::<AppOffer>(p, "offer")?)),
        "atl.install" => {
            let (offer, folder) = (arg::<AppOffer>(p, "offer")?, arg::<PathBuf>(p, "folder")?);
            let done = atl.install(&offer, &folder).map_err(refused)?;
            json!({ "package": done.package, "previous_data": done.previous_data })
        }
        _ => return Err(unknown(method)),
    })
}
