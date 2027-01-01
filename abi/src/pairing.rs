//! Pairing by comparing codes (#1041, slice B, B7; droidtop SPEC 7o): one device offers, the other picks it from the
//! computers on its network, both screens show a code, and the person says whether they match.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use droidtop_agent_core::accept::Cancel;
use droidtop_agent_core::discovery;
use droidtop_agent_core::sync::LockExt;
use droidtop_agent_pair::{Comparison, ComparisonCancel, Offering};
use serde_json::{json, Value};

use crate::cancel::Registered;
use crate::methods::{arg, opt, opt_canceller, store};
use crate::{insert, lookup, CallError, Events, Object};

/// A comparison under way, and what stops it, kept apart so `pair.cancel` works while `pair.finish` waits.
pub(crate) struct ComparisonObj {
    cancel: Arc<ComparisonCancel>,
    comparison: Mutex<Option<Comparison>>,
}

pub(crate) fn dispatch(method: &str, p: &Value, _events: &Events) -> Option<Result<Value, CallError>> {
    Some(match method {
        "pair.offer" => offer(p),
        "pair.accept" => accept(p),
        "pair.computers" => computers(p),
        "pair.pick" => pick(p),
        "pair.finish" => finish(p),
        "pair.cancel" => comparison(p).map(|c| {
            c.cancel.cancel();
            json!({})
        }),
        _ => return None,
    })
}

fn failed(message: String) -> CallError {
    CallError::failed("pairing", message)
}

fn comparison(p: &Value) -> Result<Arc<ComparisonObj>, CallError> {
    match lookup(p, "comparison", "comparison")? {
        Object::Comparison(c) => Ok(c),
        _ => unreachable!("lookup checks the kind"),
    }
}

/// A comparison handle, with the code this screen shows and who is on the other end when known.
fn started(c: Comparison, cancel: Arc<ComparisonCancel>) -> Value {
    let (code, name) = (c.code.clone(), c.name.clone());
    let obj = ComparisonObj { cancel, comparison: Mutex::new(Some(c)) };
    json!({ "comparison": insert(Object::Comparison(Arc::new(obj))), "code": code, "name": name })
}

/// Offers to pair; `program` is what this device runs (`pythia`, `droidtop-agent`, ...). Releasing the offering, or
/// `pair.accept`, ends the offer.
fn offer(p: &Value) -> Result<Value, CallError> {
    let s = store(p)?;
    let offering = droidtop_agent_pair::offer(&s, &arg::<String>(p, "program")?).map_err(failed)?;
    let described = json!(offering.offer);
    Ok(json!({ "offering": insert(Object::Offering(Arc::new(Mutex::new(Some(offering))))), "offer": described }))
}

/// A cancel handle `p["cancel"]` also stops the comparison it starts, while it is being set up.
fn linked(p: &Value, comparison: &Arc<ComparisonCancel>) -> Result<(Arc<Cancel>, Option<Registered>), CallError> {
    Ok(match opt_canceller(p, "cancel")? {
        Some(c) => {
            let stop = comparison.clone();
            let hook = c.on_fire(move || stop.cancel());
            (c.token.clone(), Some(hook))
        }
        None => (Arc::new(Cancel::new()), None),
    })
}

/// Waits for the device that picks this offering (until `cancel` fires), and starts the comparison.
fn accept(p: &Value) -> Result<Value, CallError> {
    let s = store(p)?;
    let offering: Offering = match lookup(p, "offering", "offering")? {
        Object::Offering(o) => o.locked().take().ok_or_else(|| CallError::argument("offering was already accepted"))?,
        _ => unreachable!("lookup checks the kind"),
    };
    let cancel = Arc::new(ComparisonCancel::new());
    let (token, _hook) = linked(p, &cancel)?;
    match offering.accept_with_cancel(&s, &token, cancel.clone()) {
        Ok(c) => Ok(started(c, cancel)),
        Err(_) if token.is_cancelled() || cancel.is_cancelled() => Err(CallError::cancelled()),
        Err(m) => Err(failed(m)),
    }
}

/// The computers on this network offering to pair, other than this one, found within `timeout_ms` (3 s by default).
fn computers(p: &Value) -> Result<Value, CallError> {
    let s = store(p)?;
    let timeout = Duration::from_millis(opt::<u64>(p, "timeout_ms")?.unwrap_or(3000));
    let found = droidtop_agent_pair::computers(&s, timeout).map_err(failed)?;
    Ok(json!(found.into_iter().map(|(offer, at)| json!({ "offer": offer, "address": at.to_string() })).collect::<Vec<_>>()))
}

/// Picks `offer` (as `pair.computers` listed it) at `address` and starts the comparison.
fn pick(p: &Value) -> Result<Value, CallError> {
    let s = store(p)?;
    let offer: discovery::Offer = arg(p, "offer")?;
    let at: SocketAddr = arg::<String>(p, "address")?.parse().map_err(|_| CallError::argument("address is not an address and port"))?;
    let cancel = Arc::new(ComparisonCancel::new());
    let (_token, _hook) = linked(p, &cancel)?;
    match droidtop_agent_pair::pick_with_cancel(&s, &offer, at, cancel.clone()) {
        Ok(c) => Ok(started(c, cancel)),
        Err(_) if cancel.is_cancelled() => Err(CallError::cancelled()),
        Err(m) => Err(failed(m)),
    }
}

/// The person's answer: `same` when both screens show the same code. Pins the other device when both said so, and
/// answers its name. `pair.cancel` stops it while it waits for the other screen.
fn finish(p: &Value) -> Result<Value, CallError> {
    let s = store(p)?;
    let same: bool = arg(p, "same")?;
    let c = comparison(p)?;
    let taken = c.comparison.locked().take().ok_or_else(|| CallError::argument("comparison was already finished"))?;
    match taken.finish(&s, same) {
        Ok(name) => Ok(json!({ "name": name })),
        Err(_) if c.cancel.is_cancelled() => Err(CallError::cancelled()),
        Err(m) => Err(failed(m)),
    }
}
