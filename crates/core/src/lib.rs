//! The part of droidtop-agent that both ends run: the computer's agent and
//! droidtop on the handheld (through `droidtop-agent-android`). One
//! implementation of the identity, pairing, session channel, protocol and
//! sync rules, so the two ends cannot drift apart (docs/DESIGN.md).
//!
//! Blocking I/O on purpose: a sync is a handful of request/reply exchanges,
//! the agent serves each connection on its own thread, and droidtop calls in
//! from a background coroutine. No async runtime to carry on the handheld.

pub mod accept;
pub mod apps;
pub mod cert;
pub mod channel;
pub mod client;
pub mod confirm;
pub mod context;
pub mod copy;
pub mod discovery;
pub mod error;
pub mod exec_gate;
pub mod frame;
pub mod gamecopy;
pub mod hex;
pub mod keys;
pub mod library;
pub mod locked;
pub mod mailbox;
#[cfg(unix)]
pub mod managed_save;
pub mod manifest;
pub mod moved;
pub mod pairing;
pub mod pairing_io;
pub mod proto;
pub mod rendezvous;
pub mod saves;
pub mod savesync;
pub mod server;
pub mod share;
pub mod sharesaves;
pub mod sync;
pub mod tunnel;
mod wc;

pub use error::{Error, Result};

/// The agent's TCP port (sessions) and UDP port (discovery) on the LAN.
pub const PORT: u16 = 47610;

/// The port a computer listens on while it shows a pairing code
/// (`droidtop-agent pair`), for a handheld it cannot reach itself.
pub const PAIR_PORT: u16 = 47612;

/// The protocol version both sides state in `hello`: 2 is the TLS channel
/// (crate::channel), which a version-1 device cannot open.
pub const PROTOCOL_VERSION: u32 = 2;

/// What this build of the core can do, stated in `hello`.
pub const FEATURES: &[&str] = &[
    "saves",
    "library",
    "contexts",
    "wireguard",
    "rendezvous",
    "newest_copy",
    "moved",
    "game_copy",
    "launch",
    "tls",
    "announce",
    "identity",
    #[cfg(unix)]
    "managed_exact_save_v1",
];

// Test fixtures must supply the same canonical roots a real managed-save
// admission supplies. macOS temp_dir can contain a system symlink (/var).
// Resolve only that trusted existing parent, never an admitted fixture root.
#[cfg(test)]
fn fixture_temp_parent() -> std::path::PathBuf {
    let parent = std::env::temp_dir();
    if cfg!(unix) {
        parent.canonicalize().unwrap()
    } else {
        parent
    }
}
