//! The data libonii-sync's methods take and give (mytop-project/tracker#1041, S2): each crosses the C interface
//! as JSON, in exactly the serde form of the type named here. Only data lives at these paths; what is done with
//! it (pairing, sessions, save sync, the library's change log) is a method of the shared library, called through
//! `onii-sync-rs`.
//!
//! The paths here are the contract. Today they name the definitions in sync-core and sync-store; moving the
//! definitions into this crate later changes none of them.
//!
//! The rule for every type here: a field added within one ABI version has a serde default, so JSON from an older
//! library or peer still reads.

/// The messages on a session (docs/DESIGN.md section 5): one [`proto::Request`], one [`proto::Response`].
pub mod proto {
    pub use droidtop_agent_core::proto::{
        Announcements, GameRef, Launch, Offer, Request, Response, StreamAsk, Watch, CHUNK, MAX_ANNOUNCED, MAX_PLUGINS, NOT_OFFERED,
        NOT_PAIRED,
    };
}

/// The library's change log: its records, changes and cursors.
pub mod library {
    pub use droidtop_agent_core::library::{
        Change, Cursor, DeviceInstall, GameRecord, Hlc, Install, LinkValue, MarkValue, Marks, ScannedGame, VersionSeen, LINK_FEATURE,
        VERSION_HISTORY,
    };
}

/// Where a game keeps its saves.
pub mod saves {
    pub use droidtop_agent_core::saves::{Roots, SaveSpec, TOKENS};
}

/// A save set's files.
pub mod manifest {
    pub use droidtop_agent_core::manifest::{FileEntry, Manifest};
}

/// One save sync's sides and outcome.
pub mod savesync {
    pub use droidtop_agent_core::savesync::{Outcome, SaveSet, Side};
}

/// Plugin contexts: their declarations, records and changes.
pub mod context {
    pub use droidtop_agent_core::context::{
        AdapterOffer, AdapterProgram, ContextDecl, Direction, FieldConflict, FieldDecl, Merge, Record, RecordChange, Records, Rule,
    };
}

/// A context's merged copy.
pub mod copy {
    pub use droidtop_agent_core::copy::{Copy, CopyFile, STALE};
}

/// Android apps following the person (docs/APPS.md), and an offer as a device keeps it.
pub mod apps {
    pub use droidtop_agent_core::apps::{AppFile, AppOffer, OfferState, Outcome, BASE_APK, DATA_TAR, FEATURE, OFFER_LIFETIME_MS};
    pub use sync_apps::store::Kept;
}

/// A game folder one device copies to another, and what a copy did.
pub mod gamecopy {
    pub use droidtop_agent_core::gamecopy::{Copied, GameFile, GameFolder};
}

/// A computer offering to pair by comparing codes, as `pair.computers` lists it.
pub mod discovery {
    pub use droidtop_agent_core::discovery::Offer;
}

/// What a letter left in a share carries.
pub mod mailbox {
    pub use droidtop_agent_core::mailbox::Envelope;
}

/// A game's save set kept on a share.
pub mod sharesaves {
    pub use droidtop_agent_core::sharesaves::{StoredFile, StoredSet};
}

/// A device's identity, as others name it. The device's own key never leaves the library.
pub mod keys {
    pub use droidtop_agent_core::keys::PeerId;
}

/// A computer that moved to another identity.
pub mod moved {
    pub use droidtop_agent_core::moved::Moved;
}

/// What kind of device a paired one is.
pub mod pairing {
    pub use droidtop_agent_core::pairing::{Kind, MAX_NAME};
}

/// Where a device may be reached away from the LAN.
pub mod client {
    pub use droidtop_agent_core::client::RendezvousSettings;
}

/// The store's settings and paired devices.
pub mod store {
    pub use droidtop_agent_store::{Approval, Device, Settings};
}

/// The protocol version and features this library's sessions state in their hello.
pub use droidtop_agent_core::{FEATURES, PAIR_PORT, PORT, PROTOCOL_VERSION};
