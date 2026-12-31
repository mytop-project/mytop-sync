//! The computer's side of a session: one loop that answers the handheld's
//! requests from a [`Host`], which the agent implements with its scanner,
//! save catalog, library and context adapters.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;

use crate::apps::{AppOffer, OfferState, Outcome};
use crate::channel::Channel;
use crate::context::{AdapterOffer, RecordChange, Records};
use crate::copy::{Copy, CopyFile};
use crate::keys::PeerId;
use crate::library::Change;
use crate::manifest;
use crate::proto::{check_announcements, Announcements, GameRef, Launch, Offer, Request, Response, StreamAsk, Watch, NOT_OFFERED};
use crate::saves::{self, Roots, SaveSpec};
use crate::savesync::{entry_from, keep_copy, receive_file, send_reader};
use crate::{Error, Result, FEATURES, PROTOCOL_VERSION};

/// Local host policy for the initial opt-in single-file console save.
/// This is not a protocol field: the peer still sees an ordinary SaveSpec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveFilePolicy {
    pub name: String,
    pub max_bytes: u64,
}
impl SaveFilePolicy {
    pub fn allows(&self, name: &str, size: u64) -> bool {
        saves::parse_name(name).is_some() && manifest::key(name) == manifest::key(&self.name) && size <= self.max_bytes
    }
}

pub trait Host: Send + Sync {
    /// This computer's name, as the handheld shows it.
    fn name(&self) -> String;
    /// Where this computer's WireGuard answers from outside the LAN, as `wg:<ip>:<port>`.
    fn endpoints(&self) -> Vec<String> {
        Vec::new()
    }
    /// This computer's global discovery ID, when it takes part in rendezvous.
    fn disco_id(&self) -> Option<String> {
        None
    }
    /// A handheld said hello, with its global discovery ID when it has one.
    fn hello(&self, _peer: &PeerId, _disco: Option<&str>) {}
    /// What this computer can do beyond the core's [`FEATURES`], stated in
    /// `hello` after them (`launch_host`: it starts games other than Steam's).
    fn extra_features(&self) -> Vec<String> {
        Vec::new()
    }
    /// What this device offers [`peer`] (docs/DESIGN.md section 20), read
    /// again at each request it gates, so a change holds at once.
    fn offers(&self, peer: &PeerId) -> Offer;
    /// Whether [`peer`] may sync plugin contexts here (section 8): never part
    /// of an offer.
    fn syncs_contexts(&self, peer: &PeerId) -> bool;
    /// Where [`game`] keeps its saves, and this computer's folder for each token.
    fn saves(&self, game: &GameRef) -> Option<(SaveSpec, Roots)>;
    /// Managed hosts opt into exact per-peer/per-game directory authority.
    /// None means the existing legacy save flow; Some(Err) is a refusal
    /// and must never fall back to legacy path resolution.
    #[cfg(unix)]
    fn managed_save(&self, _peer: &PeerId, _game: &GameRef) -> Option<Result<&crate::managed_save::ManagedSaveFile>> {
        None
    }

    /// A ROM is not allowed to inherit an arbitrary folder template. The host
    /// must supply this explicit current local policy before console saves.
    fn save_file_policy(&self, _game: &GameRef) -> Option<SaveFilePolicy> {
        None
    }

    /// [`game`]'s archive here: the copies kept per device, and older ones.
    fn archive_dir(&self, game: &GameRef) -> PathBuf;
    /// [`game`]'s folder on this computer and the version it has, for a
    /// handheld that copies it (crate::gamecopy).
    fn game_folder(&self, _game: &GameRef) -> Option<(PathBuf, Option<String>)> {
        None
    }
    /// An exact copy source. Existing folder hosts keep their default; ROM
    /// hosts must explicitly select the file rather than its containing folder.
    fn game_source(&self, game: &GameRef) -> Option<crate::gamecopy::GameSource> {
        self.game_folder(game).map(|(path, version)| crate::gamecopy::GameSource::Folder { path, version })
    }
    /// Where a game folder a handheld sends is made: one of the person's game
    /// folders here, or why there is none.
    fn game_inbox(&self) -> std::result::Result<PathBuf, String> {
        Err("this computer takes no games".into())
    }
    /// A ROM must be placed in an explicitly selected console library, not
    /// silently into a generic game folder.
    fn game_inbox_for(&self, game: &GameRef) -> std::result::Result<PathBuf, String> {
        if game.key.starts_with("rom:") {
            return Err("this computer has not selected a destination for that ROM".into());
        }
        self.game_inbox()
    }
    /// A game folder a handheld sent is in place.
    fn game_arrived(&self, _game: &GameRef, _folder: &std::path::Path) {}
    /// At the end of a session in which [`peer`] synced [`game`]'s saves:
    /// how many save files this computer sent and received, and how many it
    /// removed because the handheld's set no longer has them.
    fn saves_synced(&self, _peer: &PeerId, _game: &GameRef, _sent: usize, _received: usize, _removed: usize) {}
    /// [`peer`] announced [`theirs`] (every plugin's value, in place of
    /// what it announced before, already checked); answers this device's own.
    fn announce(&self, _peer: &PeerId, _theirs: Announcements) -> Result<Announcements> {
        Err(Error::Protocol("this device keeps no announcements".into()))
    }
    /// Starts [`game`] for [`peer`] (hello feature `launch`). A computer that
    /// cannot start games says so; the agent starts Steam games only, and
    /// only for a handheld the person allowed (docs/DESIGN.md section 17).
    /// With [`stream`], the handheld also asks to watch it (section 22).
    fn launch_game(&self, _peer: &PeerId, _game: &GameRef, _stream: Option<&StreamAsk>) -> Launch {
        Launch::Failed { message: "this computer cannot start games".into() }
    }
    /// Lets [`peer`] watch this whole computer (hello feature `watch`): the
    /// agent starts its windowcast host and trusts the viewer, for a handheld
    /// the person lets start games and watch every window (section 22).
    fn watch(&self, _peer: &PeerId, _stream: &StreamAsk) -> Watch {
        Watch::Failed { message: "this computer cannot stream its desktop".into() }
    }
    /// [`peer`] offers to send this device an Android app (hello feature
    /// `apps`, crate::apps; the offer is already checked): keep it, ask the
    /// person, and answer where it stands. The default takes no apps.
    fn app_offered(&self, _peer: &PeerId, _offer: AppOffer) -> std::result::Result<OfferState, String> {
        Err("this device does not take apps".into())
    }
    /// Where [`peer`]'s offer [`id`] stands here, with the offer itself; none
    /// for an offer this device does not have from that peer.
    fn app_offer_state(&self, _peer: &PeerId, _id: &str) -> Option<(OfferState, AppOffer)> {
        None
    }
    /// [`peer`] withdrew its offer [`id`]: forget it and anything of it that arrived.
    fn app_withdrawn(&self, _peer: &PeerId, _id: &str) {}
    /// The folder [`peer`]'s accepted offers arrive in (each in a folder of
    /// its own inside it).
    fn app_staging(&self, _peer: &PeerId) -> std::result::Result<PathBuf, String> {
        Err("this device does not take apps".into())
    }
    /// Every file of [`peer`]'s accepted [`offer`] arrived whole in
    /// [`folder`]: install it and answer the outcome.
    fn app_arrived(&self, _peer: &PeerId, _offer: &AppOffer, _folder: &std::path::Path) -> OfferState {
        OfferState::Failed { message: "this device does not take apps".into() }
    }
    /// The offers this device keeps for [`peer`] to pull.
    fn apps_for(&self, _peer: &PeerId) -> Vec<AppOffer> {
        Vec::new()
    }
    /// One offer this device keeps for [`peer`], with the folder holding its
    /// files under their offer names.
    fn app_source(&self, _peer: &PeerId, _id: &str) -> Option<(AppOffer, PathBuf)> {
        None
    }
    /// How [`peer`] says an offer it pulled ended there.
    fn app_done(&self, _peer: &PeerId, _id: &str, _outcome: Outcome) {}
    fn library_pull(&self, peer: &PeerId, since: u64) -> Result<(Vec<Change>, u64)>;
    fn library_push(&self, peer: &PeerId, changes: Vec<Change>) -> Result<()>;
    /// A context's records here. [`offer`] is the adapter the plugin offers,
    /// for a computer that has none for [`context`] yet.
    fn context_pull(&self, context: &str, offer: Option<&AdapterOffer>) -> Result<Records>;
    /// Applies the changes; Ok(Some(reason)) when they must wait (the app that
    /// owns the data is running).
    fn context_push(&self, context: &str, changes: Vec<RecordChange>) -> Result<Option<String>>;
    /// A context's current copy (protocol 2; generation 0 when none yet).
    fn context_copy(&self, context: &str) -> Result<Copy> {
        Err(Error::Protocol(format!("this device keeps no copy of {context}")))
    }
    /// Makes a merged copy current when it was built on [`base_generation`],
    /// and tells the plugin. Returns the new generation and, when the plugin
    /// could not take it in yet, why.
    fn context_copy_put(
        &self,
        context: &str,
        _base_generation: u64,
        _records: Records,
        _files: Vec<CopyFile>,
    ) -> Result<(u64, Option<String>)> {
        Err(Error::Protocol(format!("this device keeps no copy of {context}")))
    }
}

/// Answers requests until the handheld says goodbye or hangs up.
pub fn serve<S: Read + Write>(ch: &mut Channel<S>, host: &dyn Host) -> Result<()> {
    serve_moved(ch, host, None)
}

/// [`serve`] for a session the handheld opened to an identity this computer
/// is moving away from: its hello reply carries [`moved`].
pub fn serve_moved<S: Read + Write>(ch: &mut Channel<S>, host: &dyn Host, moved: Option<crate::moved::Moved>) -> Result<()> {
    let peer = ch.peer();
    let mut synced = HashMap::new();
    let result = session(ch, host, moved, &mut synced);
    for (game, Synced { sent, received, removed }) in synced {
        host.saves_synced(&peer, &game, sent, received, removed);
    }
    result
}

/// Save files a session moved for one game.
#[derive(Default)]
struct Synced {
    sent: usize,
    received: usize,
    removed: usize,
}

fn session<S: Read + Write>(
    ch: &mut Channel<S>,
    host: &dyn Host,
    moved: Option<crate::moved::Moved>,
    synced: &mut HashMap<GameRef, Synced>,
) -> Result<()> {
    let peer = ch.peer();
    let mut incoming: Option<(GameRef, crate::gamecopy::Incoming)> = None;
    let mut app_incoming: Option<crate::apps::Incoming> = None;
    // What the device said it reads, in its hello: a library change kind it
    // does not know is never sent to it (crate::library::LINK_FEATURE).
    let mut reads_links = false;
    #[cfg(unix)]
    let mut reads_managed = false;
    loop {
        let request: Request = match ch.recv_json() {
            Ok(r) => r,
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        };
        // The managed authority is evaluated for each authenticated request,
        // before any legacy fallback or unbounded refused-body drain.
        #[cfg(unix)]
        if let Some(game) = save_game(&request) {
            if let Some(scope) = host.managed_save(&peer, game) {
                let received_body = matches!(&request, Request::FilePut { .. });
                let mut started_file = false;
                let reply = if !reads_managed || !host.offers(&peer).saves {
                    Err(crate::error::protocol("managed save offer requires the current exact-save protocol and approval"))
                } else {
                    scope.and_then(|scope| match &request {
                        Request::SaveSpec { .. } => scope.spec().map(|spec| Some(Response::SaveSpec { spec: Some(spec) })),
                        Request::SaveManifest { .. } => scope.manifest().map(|files| Some(Response::Manifest { files })),
                        Request::FileGet { name, .. } => {
                            let (file, mut source) = scope.prepared_read(name)?;
                            started_file = true;
                            ch.send_json(&Response::File { file: file.clone() })?;
                            send_reader(ch, &mut source, file.size)?;
                            synced.entry(game.clone()).or_default().sent += 1;
                            Ok(None)
                        }
                        Request::FilePut { file, .. } => scope.receive(ch, file).map(|()| {
                            synced.entry(game.clone()).or_default().received += 1;
                            Some(Response::Ok)
                        }),
                        Request::SaveApply { remove, archive, .. } => scope.apply(remove, *archive, &host.name()).map(|removed| {
                            synced.entry(game.clone()).or_default().removed += removed;
                            Some(Response::Ok)
                        }),
                        _ => Err(crate::error::protocol("request is not a managed save operation")),
                    })
                };
                match reply {
                    Ok(Some(response)) => ch.send_json(&response)?,
                    Ok(None) => {}
                    Err(e) => {
                        // Once the file response started, any further JSON
                        // would be interpreted as raw file bytes by the peer.
                        if started_file {
                            return Err(e);
                        }
                        ch.send_json(&Response::Error { message: e.to_string(), code: Some(NOT_OFFERED.into()) })?;
                        // A rejected FilePut can have an unconsumed body;
                        // close this session, not parse its bytes as a request.
                        if received_body || matches!(&request, Request::FileGet { .. }) {
                            return Ok(());
                        }
                    }
                }
                continue;
            }
        }
        if let Some(refusal) = refusal(host, &peer, &request) {
            // A save file's contents follow its header whatever happens.
            if let Request::FilePut { file, .. } = &request {
                let mut left = file.size;
                while left > 0 {
                    left = left.saturating_sub(ch.recv()?.len() as u64);
                }
            }
            ch.send_json(&refusal)?;
            continue;
        }
        let policy_of = |game: &GameRef| host.save_file_policy(game);
        let spec_of = |game: &GameRef| {
            let (spec, roots) = host.saves(game)?;
            match policy_of(game) {
                Some(policy) if spec.patterns.len() == 1 && spec.patterns[0] == policy.name => Some((spec, roots)),
                Some(_) => None,
                None if game.key.starts_with("rom:") => None,
                None => Some((spec, roots)),
            }
        };
        let permits = |game: &GameRef, name: &str, size: u64| match policy_of(game) {
            Some(policy) => policy.allows(name, size),
            None => !game.key.starts_with("rom:"),
        };
        let reply = match request {
            Request::Bye => return Ok(()),
            Request::Hello { disco, features: theirs, .. } => {
                reads_links = theirs.iter().any(|f| f == crate::library::LINK_FEATURE);
                #[cfg(unix)]
                {
                    reads_managed = theirs.iter().any(|f| f == "managed_exact_save_v1");
                }
                host.hello(&peer, disco.as_deref());
                Ok(Response::Hello {
                    name: host.name(),
                    version: PROTOCOL_VERSION,
                    features: features(host, &peer),
                    endpoints: host.endpoints(),
                    disco: host.disco_id(),
                    moved_to: moved.clone(),
                })
            }
            Request::LibraryPull { since } => host.library_pull(&peer, since).map(|(mut changes, cursor)| {
                if !reads_links {
                    changes.retain(Change::readable_without_links);
                }
                Response::LibraryChanges { changes, cursor }
            }),
            Request::LibraryPush { changes } => host.library_push(&peer, changes).map(|()| Response::Ok),
            Request::SaveSpec { game } => Ok(Response::SaveSpec { spec: spec_of(&game).map(|(s, _)| s) }),
            Request::SaveManifest { game } => match spec_of(&game) {
                Some((spec, roots)) => saves::collect_checked(&spec, &roots).and_then(manifest::checked).and_then(|m| {
                    if m.values().any(|f| !permits(&game, &f.name, f.size)) {
                        return Err(crate::error::protocol("save set exceeds its current approved file policy"));
                    }
                    Ok(Response::Manifest { files: m.into_values().collect() })
                }),
                None => Ok(Response::Manifest { files: Vec::new() }),
            },
            Request::FileGet { game, name } => match spec_of(&game) {
                Some((spec, roots)) if spec.matches(&name) && permits(&game, &name, 0) => {
                    match saves::local_path(&name, &roots).and_then(|p| saves::open_file(&p).ok()) {
                        // The header states the digest, so the file is read
                        // now; a change under it fails the handheld's check.
                        Some(mut source) => match entry_from(&name, &mut source) {
                            Ok(file) if permits(&game, &file.name, file.size) => {
                                ch.send_json(&Response::File { file: file.clone() })?;
                                send_reader(ch, &mut source, file.size)?;
                                synced.entry(game).or_default().sent += 1;
                                continue;
                            }
                            Ok(_) => Err(crate::error::protocol("save exceeds its current approved file policy")),
                            Err(e) => Err(e),
                        },
                        None => Err(Error::Protocol(format!("{name} is not on this computer"))),
                    }
                }
                _ => Err(Error::Protocol(format!("{name} is not one of this game's saves"))),
            },
            Request::FilePut { game, file } => {
                // The contents follow the header whatever happens, so they
                // are read in full before a refusal is sent.
                let target = match spec_of(&game) {
                    Some((spec, roots)) if spec.matches(&file.name) && permits(&game, &file.name, file.size) => {
                        saves::local_path(&file.name, &roots)
                    }
                    _ => None,
                };
                match target {
                    Some(target) => receive_file(ch, &file, &target).map(|()| {
                        synced.entry(game).or_default().received += 1;
                        Response::Ok
                    }),
                    None => {
                        let mut left = file.size;
                        while left > 0 {
                            left = left.saturating_sub(ch.recv()?.len() as u64);
                        }
                        Err(Error::Protocol(format!("{} is not one of this game's saves", file.name)))
                    }
                }
            }
            Request::SaveApply { game, remove, archive } => match spec_of(&game) {
                Some((spec, roots)) if remove.iter().all(|name| permits(&game, name, 0)) => {
                    apply(host, &game, &spec, &roots, &remove, archive).map(|removed| {
                        synced.entry(game).or_default().removed += removed;
                        Response::Ok
                    })
                }
                _ => Err(Error::Protocol("this computer knows no authorized saves for that game".into())),
            },
            Request::GameFiles { game } => match host.game_source(&game) {
                Some(source) => source.describe(&game).map(|folder| Response::GameFiles { folder }),
                None => Err(Error::Protocol(format!("{} is not installed on this computer", game.title))),
            },
            Request::GameFileGet { game, path, offset } => match host.game_source(&game) {
                Some(source) => match source.send(ch, &game, &path, offset) {
                    Ok(()) => continue,
                    Err(e) => Err(e),
                },
                None => Err(Error::Protocol(format!("{} is not installed on this computer", game.title))),
            },
            Request::GamePutStart { game, folder } => match host.game_inbox_for(&game) {
                Ok(parent) => crate::gamecopy::Incoming::start_for_peer(&parent, folder, &peer, &game).map(|(inc, have)| {
                    incoming = Some((game, inc));
                    Response::GamePutHave { have }
                }),
                Err(why) => Err(Error::Protocol(why)),
            },
            Request::GameFilePut { game, path } => match &incoming {
                // The file follows whatever happens; a refusal comes after it.
                Some((g, inc)) if *g == game => inc.receive(ch, &path).map(|()| Response::Ok),
                _ => Err(Error::Protocol("no game folder is being sent".into())),
            },
            Request::GamePutFinish { game } => match incoming.take() {
                Some((g, inc)) if g == game => inc.finish().map(|folder| {
                    host.game_arrived(&game, &folder);
                    Response::GamePlaced { folder: folder.display().to_string() }
                }),
                _ => Err(Error::Protocol("no game folder is being sent".into())),
            },
            Request::LaunchGame { game, stream } => Ok(Response::Launch { outcome: host.launch_game(&peer, &game, stream.as_ref()) }),
            Request::Watch { stream } => Ok(Response::Watch { outcome: host.watch(&peer, &stream) }),
            Request::Announce { values } => match check_announcements(&values) {
                Ok(()) => host.announce(&peer, values).map(|values| Response::Announced { values }),
                Err(why) => Err(Error::Protocol(why)),
            },
            Request::AppOffer { offer } => match offer.check() {
                Ok(()) => host.app_offered(&peer, offer).map(|state| Response::AppOfferState { state }).map_err(Error::Protocol),
                Err(e) => Err(e),
            },
            Request::AppOfferState { id } => match host.app_offer_state(&peer, &id) {
                Some((state, _)) => Ok(Response::AppOfferState { state }),
                None => Err(Error::Protocol("this device has no such app offer".into())),
            },
            Request::AppOfferWithdraw { id } => {
                if app_incoming.as_ref().is_some_and(|inc| inc.offer.id == id) {
                    app_incoming = None;
                }
                host.app_withdrawn(&peer, &id);
                Ok(Response::Ok)
            }
            Request::AppPutStart { id } => match host.app_offer_state(&peer, &id) {
                Some((OfferState::Accepted, offer)) => match host.app_staging(&peer) {
                    Ok(parent) => crate::apps::Incoming::start(peer, offer, &parent).map(|(inc, have)| {
                        app_incoming = Some(inc);
                        Response::AppPutHave { have }
                    }),
                    Err(why) => Err(Error::Protocol(why)),
                },
                Some(_) => Err(Error::Protocol("that app offer has not been accepted".into())),
                None => Err(Error::Protocol("this device has no such app offer".into())),
            },
            Request::AppFilePut { id, path } => match &app_incoming {
                // The file follows whatever happens; a refusal comes after it.
                Some(inc) if inc.offer.id == id => inc.receive(ch, &path).map(|()| Response::Ok),
                _ => crate::apps::skip_file(ch).and(Err(Error::Protocol("no app is being sent".into()))),
            },
            Request::AppPutFinish { id } => match app_incoming.take() {
                Some(inc) if inc.offer.id == id => {
                    inc.finish().map(|(offer, folder)| Response::AppOfferState { state: host.app_arrived(&peer, &offer, &folder) })
                }
                other => {
                    app_incoming = other;
                    Err(Error::Protocol("no app is being sent".into()))
                }
            },
            Request::AppOffers => Ok(Response::AppOffers { offers: host.apps_for(&peer) }),
            Request::AppFileGet { id, path, offset } => match host.app_source(&peer, &id) {
                Some((offer, folder)) if offer.files.iter().any(|f| f.path == path) => {
                    match crate::apps::send_file(ch, &folder.join(&path), &path, offset, &mut |_| {}) {
                        Ok(()) => continue,
                        Err(e) => Err(e),
                    }
                }
                Some(_) => Err(Error::Protocol(format!("{path} is not in that app offer"))),
                None => Err(Error::Protocol("this device keeps no such app offer for you".into())),
            },
            Request::AppOfferDone { id, outcome } => {
                host.app_done(&peer, &id, outcome);
                Ok(Response::Ok)
            }
            Request::ContextPull { context, adapter } => {
                host.context_pull(&context, adapter.as_ref()).map(|records| Response::Context { records })
            }
            Request::ContextCopyGet { context } => {
                host.context_copy(&context).map(|c| Response::ContextCopy { generation: c.generation, records: c.records, files: c.files })
            }
            Request::ContextCopyPut { context, base_generation, records, files } => host
                .context_copy_put(&context, base_generation, records, files)
                .map(|(generation, deferred)| Response::ContextCopyStored { generation, deferred }),
            Request::ContextPush { context, changes } => host
                .context_push(&context, changes)
                .map(|deferred| Response::ContextApplied { deferred: deferred.is_some(), message: deferred }),
        };
        let reply = reply.unwrap_or_else(|e| Response::Error { message: e.to_string(), code: None });
        ch.send_json(&reply)?;
    }
}

#[cfg(unix)]
fn save_game(request: &Request) -> Option<&GameRef> {
    match request {
        Request::SaveSpec { game }
        | Request::SaveManifest { game }
        | Request::FileGet { game, .. }
        | Request::FilePut { game, .. }
        | Request::SaveApply { game, .. } => Some(game),
        _ => None,
    }
}

/// The core's features, what this device offers [`peer`]
/// (`offers_library`, `offers_saves`), then the host's own.
fn features(host: &dyn Host, peer: &PeerId) -> Vec<String> {
    let offer = host.offers(peer);
    let offered = [("offers_library", offer.library), ("offers_saves", offer.saves)];
    FEATURES
        .iter()
        .map(|f| f.to_string())
        .chain(offered.iter().filter(|(_, on)| *on).map(|(f, _)| f.to_string()))
        .chain(host.extra_features())
        .collect()
}

/// The answer to a request this device does not offer [`peer`]: it says only
/// that, so a device that is not offered learns nothing of the games here.
/// What a device sends of its own (its library, a game folder) and starting a
/// game (section 17, its own switch) are not gated here.
fn refusal(host: &dyn Host, peer: &PeerId, request: &Request) -> Option<Response> {
    let what = match request {
        Request::LibraryPull { .. } | Request::GameFiles { .. } | Request::GameFileGet { .. } => {
            (!host.offers(peer).library).then_some("its library")
        }
        Request::SaveSpec { .. }
        | Request::SaveManifest { .. }
        | Request::FileGet { .. }
        | Request::FilePut { .. }
        | Request::SaveApply { .. } => (!host.offers(peer).saves).then_some("its saves"),
        Request::ContextPull { .. } | Request::ContextPush { .. } | Request::ContextCopyGet { .. } | Request::ContextCopyPut { .. } => {
            (!host.syncs_contexts(peer)).then_some("plugin data")
        }
        _ => None,
    }?;
    Some(Response::Error { message: format!("{} does not offer {what} to this device.", host.name()), code: Some(NOT_OFFERED.into()) })
}

/// Returns how many files it removed.
fn apply(host: &dyn Host, game: &GameRef, spec: &SaveSpec, roots: &Roots, remove: &[String], archive: bool) -> Result<usize> {
    let listed = saves::collect_checked(spec, roots)?;
    let current = manifest::checked(listed.clone())?;
    if game.key.starts_with("rom:") {
        let policy = host.save_file_policy(game).ok_or_else(|| crate::error::protocol("console save policy was withdrawn"))?;
        if current.values().any(|f| !policy.allows(&f.name, f.size)) {
            return Err(crate::error::protocol("save set exceeds its current approved file policy"));
        }
    }
    // Reject the whole invalid deletion list before preserving or mutating.
    if remove.iter().any(|name| !spec.matches(name)) {
        return Err(crate::error::protocol("save deletion is outside the approved specification"));
    }
    if archive {
        keep_copy(listed.into_iter(), &host.archive_dir(game), &host.name())?;
    }
    crate::savesync::apply_received_files(spec, roots, &[], remove)?;
    Ok(remove.iter().filter(|name| current.contains_key(&manifest::key(name))).count())
}
