//! windowcast's device identity and pairing exchange, called in the shared library libonii-windowcast through
//! its Rust wrapper (mytop-project/tracker#1035, dynamic linking), in the shapes this crate has used since it
//! took them from windowcast-pairing: a [`Hello`] that names its [`PeerId`], a [`Proof`] read off the wire as
//! bytes, and a PIN exchange whose first message is ready as soon as it starts.

use onii_windowcast_rs as wc;
pub use wc::{generate_pin, Error, Identity, SessionKey};

use crate::keys::PeerId;

/// One side's hello in the authenticated exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hello {
    pub peer: PeerId,
    /// Fresh for every exchange.
    pub nonce: [u8; 32],
    /// What the client asks for; the host echoes it.
    pub mode: u8,
}

impl Hello {
    /// A hello from `peer` with a fresh nonce.
    pub fn new(peer: PeerId, mode: u8) -> Self {
        Hello { peer, nonce: wc::exchange::fresh_nonce(), mode }
    }

    fn raw(&self) -> wc::exchange::Hello {
        wc::exchange::Hello { peer: self.peer.0, nonce: self.nonce, mode: self.mode }
    }
}

/// A proof over a transcript, as it arrives: its signature and, while pairing, the PIN-derived tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proof {
    pub signature: Vec<u8>,
    pub pin_tag: Option<[u8; 32]>,
}

/// What a description's proof covers.
pub fn transcript(label: &[u8], kind: u8, client: &Hello, host: &Hello, binding: &[u8; 32], description: &[u8]) -> Vec<u8> {
    wc::exchange::transcript(label, kind, &client.raw(), &host.raw(), binding, description)
        .expect("libonii-windowcast builds a transcript from any valid hellos")
}

/// Proves `transcript` with `identity`, and with `key` while pairing.
pub fn prove(identity: &Identity, key: Option<&SessionKey>, transcript: &[u8]) -> Proof {
    let proof = wc::exchange::prove(identity, key, transcript).expect("libonii-windowcast proves with any identity and key");
    Proof { signature: proof.signature.to_vec(), pin_tag: proof.tag }
}

/// Checks a proof from `signer`: its signature always, and its tag while pairing (`key` given).
pub fn check(signer: &PeerId, key: Option<&SessionKey>, transcript: &[u8], proof: &Proof) -> Result<(), Error> {
    let signature: [u8; 64] = proof.signature.as_slice().try_into().map_err(|_| Error::Signature)?;
    wc::exchange::check(signer, key, transcript, &wc::exchange::Proof { signature, tag: proof.pin_tag })
}

/// One side of a PIN exchange, with the message it sends.
pub struct Start {
    pub outbound_message: Vec<u8>,
    pairing: wc::Pairing,
}

fn start(role: wc::Role, pin: &str) -> Result<Start, Error> {
    let pairing = wc::Pairing::start(role, pin)?;
    Ok(Start { outbound_message: pairing.message(), pairing })
}

/// The side that shows the PIN.
pub fn start_host(pin: &str) -> Result<Start, Error> {
    start(wc::Role::Host, pin)
}

/// The side the PIN was typed on.
pub fn start_client(pin: &str) -> Result<Start, Error> {
    start(wc::Role::Client, pin)
}

/// Finishes the exchange with the other side's message. A wrong PIN shows only when a tag made with the key
/// fails to check.
pub fn finish(start: Start, message: &[u8]) -> Result<SessionKey, Error> {
    start.pairing.finish(message)
}
