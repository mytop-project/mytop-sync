//! Shares, store and forward, and locked saves (#1041, slice B, B5). A share is a folder the person's own sync tool
//! carries, or a network share opened through libonii-net (S8: this library calls it, and carries no copy of it).
//! Bytes cross the interface as base64.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use age::secrecy::{ExposeSecret, SecretString};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use droidtop_agent_core::keys::PeerId;
use droidtop_agent_core::locked::{self, Keyring};
use droidtop_agent_core::mailbox::{self, Envelope};
use droidtop_agent_core::proto::GameRef;
use droidtop_agent_core::saves::{Roots, SaveSpec};
use droidtop_agent_core::savesync::Side;
use droidtop_agent_core::share::{self, Folder, Share};
use droidtop_agent_core::sharesaves::{self, ShareSaveRequest};
use droidtop_agent_core::sync::LockExt;
use onii_net_rs::Remote as _;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::methods::{arg, args, opt, peer_id, store};
use crate::{insert, lookup, CallError, Events, Object};

pub(crate) fn dispatch(method: &str, p: &Value, _events: &Events) -> Option<Result<Value, CallError>> {
    let ours = ["share.", "mailbox.", "share_saves.", "keyring.", "locked."].iter().any(|prefix| method.starts_with(prefix));
    (ours && crate::methods::listed(method)).then(|| answer(method, p))
}

fn answer(method: &str, p: &Value) -> Result<Value, CallError> {
    Ok(match method {
        "share.open" => return open(p),
        "mailbox.post" => return post(p),
        "mailbox.collect" => return collect(p),
        "mailbox.remove" => {
            share(p)?.get().remove(&arg::<String>(p, "path")?)?;
            json!({})
        }
        "mailbox.pack" => {
            let (envelope, contents) = (arg::<Envelope>(p, "envelope")?, arg::<Vec<String>>(p, "contents")?);
            let contents = contents.iter().map(|c| bytes(c, "contents")).collect::<Result<Vec<_>, _>>()?;
            json!({ "payload": B64.encode(mailbox::pack(&envelope, &contents)?) })
        }
        "mailbox.unpack" => {
            let payload = bytes(&arg::<String>(p, "payload")?, "payload")?;
            let (envelope, rest) = mailbox::unpack(&payload)?;
            json!({ "envelope": envelope, "rest": B64.encode(rest) })
        }
        "share_saves.read_set" | "share_saves.sync" => return share_saves(method, p),
        "locked.is_locked" => json!(locked::is_locked(&bytes(&arg::<String>(p, "bytes")?, "bytes")?)),
        m => return keyring(m, p),
    })
}

fn bytes(text: &str, what: &str) -> Result<Vec<u8>, CallError> {
    B64.decode(text).map_err(|_| CallError::argument(format!("{what} is not base64")))
}

/// A share the library opened.
pub(crate) enum ShareObj {
    Folder(Folder),
    Net(NetShare),
}

impl ShareObj {
    pub(crate) fn get(&self) -> &dyn Share {
        match self {
            ShareObj::Folder(f) => f,
            ShareObj::Net(n) => n,
        }
    }
}

/// A libonii-net share as a mytop-sync [`Share`] (sync-core's `RemoteShare`, over the shared library).
pub(crate) struct NetShare(onii_net_rs::Share);

fn remote_path(path: &str) -> io::Result<onii_net_rs::RemotePath> {
    onii_net_rs::RemotePath::new(share::check(path)?).map_err(io::Error::from)
}

impl Share for NetShare {
    fn files(&self, dir: &str) -> io::Result<Vec<String>> {
        match self.0.list(&remote_path(dir)?) {
            Ok(entries) => Ok(entries.into_iter().filter(|e| !e.is_dir && !share::is_partial(&e.name)).map(|e| e.name).collect()),
            Err(onii_net_rs::Error::NotFound(_)) => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }

    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        self.0.read(&remote_path(path)?).map_err(io::Error::from)
    }

    fn write(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
        self.0.write(&remote_path(path)?, bytes).map_err(io::Error::from)
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        match self.0.remove(&remote_path(path)?) {
            Err(onii_net_rs::Error::NotFound(_)) => Ok(()),
            other => other.map_err(io::Error::from),
        }
    }

    fn make_dirs(&self, dir: &str) -> io::Result<()> {
        self.0.make_dirs(&remote_path(dir)?).map_err(io::Error::from)
    }
}

fn share(p: &Value) -> Result<Arc<ShareObj>, CallError> {
    match lookup(p, "share", "share")? {
        Object::Share(s) => Ok(s),
        _ => unreachable!("lookup checks the kind"),
    }
}

/// `{"kind": "folder", "path"}`, or a libonii-net share's config (`webdav`, `sftp`, `s3`, `smb`, `local`), sign-in
/// included: libonii-net keeps it only while the share is open.
fn open(p: &Value) -> Result<Value, CallError> {
    let kind: String = arg(p, "kind")?;
    let obj = if kind == "folder" {
        let path: PathBuf = arg(p, "path")?;
        if !path.is_dir() {
            return Err(CallError::failed("io", format!("{} is not a folder", path.display())));
        }
        ShareObj::Folder(Folder::new(path))
    } else {
        let opened = onii_net_rs::Share::open(p).map_err(|e| {
            let kind = match &e {
                onii_net_rs::Error::SignInRefused => "sign_in_refused",
                onii_net_rs::Error::Unreachable(_) => "unreachable",
                onii_net_rs::Error::HostKeyUnknown(_) => "host_key_unknown",
                onii_net_rs::Error::HostKeyChanged(_) => "host_key_changed",
                onii_net_rs::Error::NotEncrypted => "not_encrypted",
                onii_net_rs::Error::Unsupported(_) => "unsupported",
                onii_net_rs::Error::Argument(_) => "argument",
                _ => "share",
            };
            CallError::failed(kind, e.to_string())
        })?;
        ShareObj::Net(NetShare(opened))
    };
    Ok(json!({ "share": insert(Object::Share(Arc::new(obj))) }))
}

/// Leaves `payload` for the paired device `to` in the share, sealed to it.
fn post(p: &Value) -> Result<Value, CallError> {
    let (sh, s) = (share(p)?, store(p)?);
    let to: PeerId = peer_id(&arg::<String>(p, "to")?)?;
    let payload = bytes(&arg::<String>(p, "payload")?, "payload")?;
    Ok(json!({ "path": mailbox::post_via(sh.get(), &s.key, &to, &payload)? }))
}

/// This device's letters from paired devices it trusts, oldest first, and the files it could not open with why.
/// Remove each letter (`mailbox.remove`) once it is applied.
fn collect(p: &Value) -> Result<Value, CallError> {
    let (sh, s) = (share(p)?, store(p)?);
    let (letters, unopened) = mailbox::collect_via(sh.get(), &s.key, |peer| s.is_trusted(peer))?;
    Ok(json!({
        "letters": letters.into_iter().map(|l| json!({ "from": l.from.to_hex(), "payload": B64.encode(&l.payload), "path": l.path })).collect::<Vec<_>>(),
        "unopened": unopened.into_iter().map(|(path, reason)| json!({ "path": path, "reason": reason })).collect::<Vec<_>>(),
    }))
}

fn keyring_of(p: &Value, key: &str) -> Result<Arc<Mutex<Keyring>>, CallError> {
    match lookup(p, key, "keyring")? {
        Object::Keyring(k) => Ok(k),
        _ => unreachable!("lookup checks the kind"),
    }
}

/// A game's save set kept on a share: read it, or sync this device's saves with it (the person's `choice` answers a
/// conflict). With `keyring`, what is written is locked to the ring's newest key.
fn share_saves(method: &str, p: &Value) -> Result<Value, CallError> {
    #[derive(Deserialize)]
    struct A {
        game: GameRef,
        spec: SaveSpec,
        roots: Roots,
        baseline: PathBuf,
        archive: PathBuf,
        name: String,
        #[serde(default)]
        choice: Option<Side>,
    }
    let a: A = args(p)?;
    let sh = share(p)?;
    let ring = match p.get("keyring") {
        None | Some(Value::Null) => None,
        Some(_) => Some(keyring_of(p, "keyring")?),
    };
    let guard = ring.as_ref().map(|r| r.locked());
    let req = ShareSaveRequest {
        game: a.game,
        spec: &a.spec,
        roots: &a.roots,
        baseline_path: &a.baseline,
        archive_dir: &a.archive,
        name: &a.name,
        choice: a.choice,
        lock: guard.as_deref(),
    };
    Ok(match method {
        "share_saves.read_set" => json!(sharesaves::read_set(sh.get(), &req)?),
        _ => json!(sharesaves::sync_with_share(sh.get(), &req)?),
    })
}

/// The person's share keys (sync-core's locked): age keys, kept as age's identity file text.
fn keyring(method: &str, p: &Value) -> Result<Value, CallError> {
    let made = |ring: Keyring| json!({ "keyring": insert(Object::Keyring(Arc::new(Mutex::new(ring)))) });
    match method {
        "keyring.new" => return Ok(made(Keyring::new())),
        "keyring.from_text" => return Ok(made(Keyring::from_text(&arg::<String>(p, "text")?)?)),
        "keyring.import" => {
            let data = bytes(&arg::<String>(p, "bytes")?, "bytes")?;
            let passphrase = opt::<String>(p, "passphrase")?.map(SecretString::from);
            return Ok(made(Keyring::import(&data, passphrase)?));
        }
        _ => {}
    }
    let ring = keyring_of(p, "keyring")?;
    Ok(match method {
        "keyring.generate" => json!({ "public_key": ring.locked().generate() }),
        "keyring.public_keys" => json!(ring.locked().public_keys()),
        "keyring.merge" => {
            // Read the other ring first (through its text), so merging a ring with itself takes one lock at a time.
            let text = {
                let other = keyring_of(p, "other")?;
                let other = other.locked();
                if other.is_empty() {
                    return Ok(json!({ "added": 0 }));
                }
                other.to_text()
            };
            let other = Keyring::from_text(text.expose_secret())?;
            json!({ "added": ring.locked().merge(&other) })
        }
        "keyring.to_text" => json!({ "text": ring.locked().to_text().expose_secret() }),
        "keyring.export" => {
            let passphrase = SecretString::from(arg::<String>(p, "passphrase")?);
            json!({ "bytes": B64.encode(ring.locked().export_with_passphrase(passphrase)?) })
        }
        "keyring.lock" => json!({ "bytes": B64.encode(ring.locked().lock(&bytes(&arg::<String>(p, "plain")?, "plain")?)?) }),
        "keyring.open" => json!({ "plain": B64.encode(ring.locked().open(&bytes(&arg::<String>(p, "bytes")?, "bytes")?)?) }),
        _ => unreachable!("dispatch sends only listed keyring methods"),
    })
}
