//! Cancel handles (#1041, S6 and slice B, B2). A cancel handle ends a wait, as sync-core's [`Cancel`] does, and also
//! stops whatever a running call registered with it: a copy, a comparison, a server.

use std::collections::HashMap;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

use droidtop_agent_core::accept::Cancel;
use droidtop_agent_core::sync::LockExt;

use crate::CallError;

type Hook = Arc<dyn Fn() + Send + Sync>;

/// What a cancel handle names.
#[derive(Default)]
pub(crate) struct Canceller {
    /// The token sync-core's waits watch.
    pub token: Arc<Cancel>,
    hooks: Mutex<(u64, HashMap<u64, Hook>)>,
}

/// A hook registered while one call runs; dropping it unregisters it.
pub(crate) struct Registered {
    owner: Arc<Canceller>,
    id: u64,
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.owner.hooks.locked().1.remove(&self.id);
    }
}

impl Canceller {
    /// Fires: the token, then every hook a running call registered.
    pub(crate) fn fire(&self) {
        self.token.cancel();
        let hooks: Vec<Hook> = self.hooks.locked().1.values().cloned().collect();
        for hook in hooks {
            hook();
        }
    }

    pub(crate) fn is_fired(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Runs `hook` when this fires, until the returned guard is dropped; at once when it has already fired.
    pub(crate) fn on_fire(self: &Arc<Self>, hook: impl Fn() + Send + Sync + 'static) -> Registered {
        let hook: Hook = Arc::new(hook);
        let id = {
            let mut hooks = self.hooks.locked();
            hooks.0 += 1;
            let id = hooks.0;
            hooks.1.insert(id, hook.clone());
            id
        };
        if self.is_fired() {
            hook();
        }
        Registered { owner: self.clone(), id }
    }
}

/// How a copy in progress stops when its cancel handle fires: the progress report, which every copy makes after each
/// piece, unwinds out of sync-core with this payload, and [`stoppable`] turns it into [`CallError::cancelled`].
/// Partial files stay where they are, so the next copy resumes.
struct Stopped;

/// Checked from a progress report: stops the copy when `cancel` has fired.
pub(crate) fn check(cancel: Option<&Arc<Canceller>>) {
    if cancel.is_some_and(|c| c.is_fired()) {
        // resume_unwind, not panic!: no panic message, and no panic hook, for a stop the program asked for.
        resume_unwind(Box::new(Stopped));
    }
}

/// Runs a copy that [`check`] may stop. Whether it was stopped is the second value, so the caller can end the session
/// it stopped in the middle of.
pub(crate) fn stoppable<T>(run: impl FnOnce() -> Result<T, CallError>) -> (Result<T, CallError>, bool) {
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(result) => (result, false),
        Err(payload) if payload.is::<Stopped>() => (Err(CallError::cancelled()), true),
        Err(payload) => resume_unwind(payload),
    }
}
