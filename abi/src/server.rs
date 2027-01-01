//! `server.start` (#1041, slice B, B6): the library serves paired devices itself, as Droidtop Agent's `serve.rs` did:
//! the LAN listener, discovery answers, direct WireGuard, rendezvous away from the LAN, and the relay. Every
//! connection is answered by the program's host. It runs on the calling thread until its cancel handle fires, and
//! reports what happens through the call's events.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use droidtop_agent_core::accept::{Ended, Waiting};
use droidtop_agent_core::channel::Channel;
use droidtop_agent_core::keys::{short, PeerId};
use droidtop_agent_core::rendezvous::{self, Answer, StunKeeper};
use droidtop_agent_core::server::{serve, serve_moved, Host};
use droidtop_agent_core::sync::LockExt;
use droidtop_agent_core::tunnel::{self, Datagrams, Hooks, SideLink, TunnelStream};
use droidtop_agent_core::PORT;
use droidtop_agent_relay::{Bridge, RELAY_PORT};
use droidtop_agent_store::{read_json, write_json, Store};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::methods::{args, canceller, store};
use crate::{lookup, CHost, CallError, Events, Object};

pub(crate) fn dispatch(method: &str, p: &Value, events: &Events) -> Option<Result<Value, CallError>> {
    Some(match method {
        "server.start" => start(p, events),
        _ => return None,
    })
}

fn yes() -> bool {
    true
}

/// What `server.start` takes beside its `store`, `host` and `cancel` handles.
#[derive(Deserialize)]
struct Options {
    /// The LAN port (47610 by default), for the listener and for discovery answers.
    #[serde(default)]
    port: Option<u16>,
    #[serde(default = "yes")]
    discovery: bool,
    /// Direct WireGuard on 47611, rendezvous and the relay.
    #[serde(default = "yes")]
    wireguard: bool,
    /// The relay's `host:port`; without it, the one `relay.json` in the store's config folder names, if any.
    #[serde(default)]
    relay: Option<String>,
    /// Where streams a tunnel carries go (#113): without it, none is taken.
    #[serde(default)]
    carry: Option<Carry>,
}

#[derive(Deserialize, Clone)]
struct Carry {
    port: u16,
    token: String,
}

/// What every thread of one running server shares.
struct Server {
    store: Arc<Store>,
    host: Arc<CHost>,
    events: Events,
    stop: Arc<AtomicBool>,
    carry: Option<Carry>,
    rendezvous: Arc<Mutex<Shared>>,
}

impl Server {
    fn warn(&self, topic: &str, message: String) {
        self.events.send("warning", json!({ "topic": topic, "message": message }));
    }

    fn info(&self, topic: &str, message: String, details: Value) {
        self.events.send(topic, json!({ "message": message, "details": details }));
    }

    fn paired(&self) -> Vec<PeerId> {
        self.store.devices_now().iter().filter_map(|d| PeerId::from_hex(&d.id).ok()).filter(|p| self.store.is_trusted(p)).collect()
    }

    /// A session with `peer` is over; `via` names the transport when it was not the LAN.
    fn session_ended(&self, peer: &PeerId, via: &str, served: droidtop_agent_core::Result<()>) {
        let device = self.store.device_name(peer);
        let error = served.err().map(|e| e.to_string());
        let message = match &error {
            None => format!("Session with {device}{via} ended."),
            Some(e) => format!("Session with {device}{via} ended: {e}"),
        };
        self.events.send(
            "session_ended",
            json!({ "peer": peer.to_hex(), "device": device, "via": via.trim(), "error": error, "message": message }),
        );
    }

    /// Sleeps up to `d`, waking early when the server stops.
    fn nap(&self, d: Duration) {
        let until = Instant::now() + d;
        while !self.stop.load(Ordering::SeqCst) && Instant::now() < until {
            thread::sleep(Duration::from_millis(100).min(until.saturating_duration_since(Instant::now())));
        }
    }
}

fn start(p: &Value, events: &Events) -> Result<Value, CallError> {
    let s = store(p)?;
    let host = match lookup(p, "host", "host")? {
        Object::Host(h) => h,
        _ => unreachable!("lookup checks the kind"),
    };
    let cancel = canceller(p, "cancel")?;
    let o: Options = args(p)?;
    let port = o.port.unwrap_or(PORT);
    let listener =
        TcpListener::bind(("0.0.0.0", port)).map_err(|e| CallError::failed("io", format!("Could not listen on port {port}: {e}")))?;
    let stop = Arc::new(AtomicBool::new(false));
    let _stopping = {
        let stop = stop.clone();
        cancel.on_fire(move || stop.store(true, Ordering::SeqCst))
    };
    let server = Arc::new(Server {
        store: s.clone(),
        host,
        events: events.clone(),
        stop: stop.clone(),
        carry: o.carry.clone(),
        rendezvous: Default::default(),
    });
    server.info(
        "listening",
        format!("{} ({}) is listening on port {port}.", s.name(), short(&s.peer_id())),
        json!({ "name": s.name(), "id": s.peer_id().to_hex(), "port": port }),
    );

    let mut threads: Vec<JoinHandle<()>> = Vec::new();
    if o.discovery {
        match UdpSocket::bind(("0.0.0.0", port)) {
            Ok(sock) => {
                let sv = server.clone();
                threads.push(thread::spawn(move || {
                    let name = sv.store.name();
                    let answered = droidtop_agent_core::discovery::answer_agent_queries(
                        &sock,
                        &sv.store.key,
                        &name,
                        port,
                        |p| sv.store.is_trusted(p),
                        &sv.stop,
                    );
                    if let Err(e) = answered {
                        sv.warn("discovery", format!("Discovery stopped: {e}"));
                    }
                }));
            }
            Err(e) => server
                .warn("discovery", format!("Handhelds will not find this computer by broadcast ({e}); they can still use its address.")),
        }
    }
    if o.wireguard {
        threads.extend(wireguard(&server, o.relay.clone()));
    }

    // The LAN listener, until the cancel handle fires.
    let waiting = Waiting::new(&listener, &cancel.token, None).map_err(CallError::from)?;
    loop {
        match waiting.accept() {
            Ok((stream, _)) => {
                let sv = server.clone();
                thread::spawn(move || lan_session(&sv, stream));
            }
            Err(Ended::Cancelled) => break,
            Err(Ended::TimedOut) => continue,
            Err(Ended::Io(e)) => {
                server.warn("session", format!("Could not take a connection: {e}"));
                server.nap(Duration::from_millis(200));
            }
        }
    }
    drop(waiting);
    stop.store(true, Ordering::SeqCst);
    for t in threads {
        let _ = t.join();
    }
    Ok(json!({}))
}

/// One connection on the LAN: the paired device's session channel, served with the program's host.
fn lan_session(sv: &Server, stream: TcpStream) {
    let address = stream.peer_addr().ok().map(|p| p.ip().to_string());
    // Without its timeouts a stalled peer would hold this thread for ever: refuse the connection.
    if let Err(e) =
        stream.set_read_timeout(Some(Duration::from_secs(120))).and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(120))))
    {
        let address = address.unwrap_or_default();
        sv.warn("session", format!("Refused a connection from {address}: its timeouts could not be set ({e})"));
        return;
    }
    // While this computer moves to the identity it shares with windowcast, it answers to its previous one too and
    // tells the device (droidtop_agent_store::migrate).
    let keys: Vec<&droidtop_agent_core::keys::DeviceKey> = std::iter::once(&sv.store.key).chain(sv.store.previous.as_ref()).collect();
    let (mut ch, which) = match Channel::accept_any(stream, &keys, |p| sv.store.is_trusted(p)) {
        Ok(accepted) => accepted,
        Err(e) => {
            let address = address.unwrap_or_default();
            sv.warn("session", format!("Refused a connection from {address}: {e}"));
            return;
        }
    };
    let peer = ch.peer();
    sv.store.seen(&peer, address);
    let served = if which == 0 {
        sv.store.on_current_key(&peer);
        serve(&mut ch, &*sv.host)
    } else {
        serve_moved(&mut ch, &*sv.host, sv.store.moved())
    };
    sv.session_ended(&peer, "", served);
}

/// Direct WireGuard for a paired device away from the LAN (dual-stack where the system allows it, and IPv4 beside it
/// where it does not: Windows binds [::] to IPv6 only), rendezvous on the socket that speaks IPv4, and the relay.
fn wireguard(server: &Arc<Server>, relay: Option<String>) -> Vec<JoinHandle<()>> {
    let mut threads = Vec::new();
    let sockets: Vec<UdpSocket> =
        ["[::]", "0.0.0.0"].iter().filter_map(|b| UdpSocket::bind(format!("{b}:{}", tunnel::WG_PORT)).ok()).collect();
    if sockets.is_empty() {
        server.warn("wireguard", format!("Devices away from this network can't reach it: port {} is taken.", tunnel::WG_PORT));
        return threads;
    }
    // STUN and hole punching need the socket that speaks IPv4: the IPv4 one where there are two, else the dual-stack one.
    let rendezvous_on = sockets.iter().rposition(|s| s.local_addr().is_ok());
    if rendezvous_on.is_some() {
        let sv = server.clone();
        threads.push(thread::spawn(move || announce_and_look_up(&sv)));
    }
    let sv = server.clone();
    threads.push(thread::spawn(move || keep_relay(&sv, relay)));
    for (i, udp) in sockets.into_iter().enumerate() {
        let sv = server.clone();
        let mut hooks: Box<dyn Hooks + Send> =
            if Some(i) == rendezvous_on { Box::new(WgHooks::new(sv.rendezvous.clone())) } else { Box::new(tunnel::NoHooks) };
        threads.push(thread::spawn(move || {
            let peers = || sv.paired();
            let on_stream = |peer: PeerId, stream: TunnelStream| {
                let sv = sv.clone();
                thread::spawn(move || tunnel_session(&sv, peer, stream));
            };
            if let Err(e) = tunnel::serve(&sv.store.key, udp, peers, on_stream, &sv.stop, hooks.as_mut()) {
                sv.warn("wireguard", format!("WireGuard stopped: {e}"));
            }
        }));
    }
    threads
}

/// One call through the tunnel: its session channel, and a stream from away on its side link when the program takes
/// them (#113).
fn tunnel_session(sv: &Arc<Server>, peer: PeerId, mut stream: TunnelStream) {
    stream.set_read_timeout(Some(Duration::from_secs(120)));
    // Without a place to carry them to, the side link and datagrams stay with the tunnel, untaken, as on a computer
    // that hosts no stream.
    let away = match &sv.carry {
        Some(carry) => match (stream.side(), stream.datagrams()) {
            (Some(side), Some(datagrams)) => Some(carried(sv, peer, carry.clone(), side, datagrams)),
            _ => None,
        },
        None => None,
    };
    match Channel::accept(stream, &sv.store.key, |p| *p == peer && sv.store.is_trusted(p)) {
        Ok(mut ch) => {
            sv.store.seen(&peer, None);
            let served = serve(&mut ch, &*sv.host);
            sv.session_ended(&peer, " through WireGuard", served);
            // The side link and datagrams end with the channel's link: a stream that started keeps it until it ends.
            if let Some((started, streaming)) = away {
                if started.load(Ordering::SeqCst) {
                    let _ = streaming.join();
                }
            }
            drop(ch);
        }
        Err(e) => sv.warn("session", format!("Refused a WireGuard session from {}: {e}", short(&peer))),
    }
}

/// Hands a stream the other device starts on the tunnel's side link to the program (B6): a connection to
/// `127.0.0.1:carry.port` that starts with one line of JSON (`token`, `peer`, `device`, `udp`) and then carries the
/// side link both ways, and a loopback UDP socket (`udp`) for the tunnel's datagrams, which takes them only from the
/// address whose first datagram was the token. Whether a stream started, and the thread, which ends with it.
fn carried(sv: &Arc<Server>, peer: PeerId, carry: Carry, side: SideLink, datagrams: Datagrams) -> (Arc<AtomicBool>, JoinHandle<()>) {
    let started = Arc::new(AtomicBool::new(false));
    let (sv, flag) = (sv.clone(), started.clone());
    let handle = thread::spawn(move || {
        let Some(first) = side.inbound.recv().ok().filter(|chunk| !chunk.is_empty()) else { return };
        flag.store(true, Ordering::SeqCst);
        let device = sv.store.device_name(&peer);
        if let Err(e) = carry_stream(&sv, &peer, &device, &carry, first, side, datagrams) {
            sv.warn("stream", format!("A stream from {device} could not be handed over: {e}"));
        }
    });
    (started, handle)
}

fn carry_stream(
    sv: &Server,
    peer: &PeerId,
    device: &str,
    carry: &Carry,
    first: Vec<u8>,
    side: SideLink,
    datagrams: Datagrams,
) -> io::Result<()> {
    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    udp.set_read_timeout(Some(Duration::from_millis(200)))?;
    let to = SocketAddr::from((Ipv4Addr::LOCALHOST, carry.port));
    let mut tcp = TcpStream::connect_timeout(&to, Duration::from_secs(5))?;
    tcp.set_nodelay(true)?;
    let header = json!({ "token": carry.token, "peer": peer.to_hex(), "device": device, "udp": udp.local_addr()?.port() });
    tcp.write_all(format!("{header}\n").as_bytes())?;
    tcp.write_all(&first)?;
    sv.info("stream", format!("{device} is watching from away, through WireGuard."), json!({ "peer": peer.to_hex(), "device": device }));

    let done = Arc::new(AtomicBool::new(false));
    let SideLink { outbound: side_out, inbound: side_in } = side;
    let Datagrams { outbound: dg_out, inbound: dg_in } = datagrams;
    let program: Arc<Mutex<Option<SocketAddr>>> = Arc::default();

    // The program's bytes onto the side link, until it closes its end.
    let mut from_program = tcp.try_clone()?;
    let up = thread::spawn(move || {
        let mut buf = vec![0u8; 16 * 1024];
        while let Ok(n) = from_program.read(&mut buf) {
            if n == 0 || side_out.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
        // Dropping side_out closes the side link.
    });
    // The side link's bytes to the program, until it ends (an empty chunk, or the tunnel gone).
    let mut to_program = tcp.try_clone()?;
    let (stopped, d) = (sv.stop.clone(), done.clone());
    let down = thread::spawn(move || {
        loop {
            match side_in.recv_timeout(Duration::from_millis(200)) {
                Ok(chunk) if chunk.is_empty() => break,
                Ok(chunk) => {
                    if to_program.write_all(&chunk).is_err() {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) if !stopped.load(Ordering::SeqCst) && !d.load(Ordering::SeqCst) => {}
                Err(_) => break,
            }
        }
        let _ = to_program.shutdown(std::net::Shutdown::Both);
    });
    // Datagrams from the program, once it has said the token, into the tunnel.
    let (udp_in, token, prog, d) = (udp.try_clone()?, carry.token.clone().into_bytes(), program.clone(), done.clone());
    let dg_up = thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        while !d.load(Ordering::SeqCst) {
            let Ok((n, from)) = udp_in.recv_from(&mut buf) else { continue };
            let mut known = prog.locked();
            let current = *known;
            match current {
                None if buf[..n] == token[..] => *known = Some(from),
                Some(at) if at == from && n <= Datagrams::MAX && dg_out.send(buf[..n].to_vec()).is_err() => break,
                _ => {}
            }
        }
    });
    // Datagrams from the tunnel to the program, once it is known.
    let (prog, d) = (program.clone(), done.clone());
    let dg_down = thread::spawn(move || {
        while !d.load(Ordering::SeqCst) {
            match dg_in.recv_timeout(Duration::from_millis(200)) {
                Ok(datagram) => {
                    if let Some(at) = *prog.locked() {
                        let _ = udp.send_to(&datagram, at);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    });
    let _ = down.join();
    let _ = tcp.shutdown(std::net::Shutdown::Both);
    let _ = up.join();
    done.store(true, Ordering::SeqCst);
    let _ = dg_up.join();
    let _ = dg_down.join();
    sv.info("stream", format!("{device} stopped watching from away."), json!({ "peer": peer.to_hex(), "device": device }));
    Ok(())
}

/// What the WireGuard loop and the rendezvous share.
#[derive(Default)]
struct Shared {
    /// The STUN servers, resolved off the loop.
    stun: Vec<SocketAddr>,
    /// The address the NAT gives the WireGuard socket.
    mapped: Option<SocketAddr>,
    /// Where to punch, and until when.
    punch: Vec<(SocketAddr, Instant)>,
}

/// How often a punch packet goes to each address found.
const PUNCH_EVERY: Duration = Duration::from_secs(2);

/// STUN keepalives and punching on the WireGuard socket itself, so the NAT keeps one mapping for it.
struct WgHooks {
    shared: Arc<Mutex<Shared>>,
    keeper: StunKeeper,
    last_punch: Option<Instant>,
}

impl WgHooks {
    fn new(shared: Arc<Mutex<Shared>>) -> WgHooks {
        WgHooks { shared, keeper: StunKeeper::new(Vec::new()), last_punch: None }
    }
}

impl Hooks for WgHooks {
    fn datagram(&mut self, _udp: &UdpSocket, _from: SocketAddr, data: &[u8]) -> bool {
        if !self.keeper.heard(data) {
            return false;
        }
        if let Some(mapped) = self.keeper.mapped {
            self.shared.locked().mapped = Some(mapped);
        }
        true
    }

    fn tick(&mut self, udp: &UdpSocket) {
        if self.keeper.servers.is_empty() {
            let stun = self.shared.locked().stun.clone();
            if stun.is_empty() {
                return;
            }
            self.keeper.servers = stun;
        }
        self.keeper.tick(udp);
        if self.last_punch.is_some_and(|t| t.elapsed() < PUNCH_EVERY) {
            return;
        }
        self.last_punch = Some(Instant::now());
        let v6 = udp.local_addr().map(|a| a.is_ipv6()).unwrap_or(false);
        let mut shared = self.shared.locked();
        shared.punch.retain(|(_, until)| *until > Instant::now());
        for (to, _) in &shared.punch {
            // One byte: opens this side's NAT towards the device, and WireGuard there drops it as noise.
            let _ = udp.send_to(&[0], if v6 { rendezvous::to_v6(*to) } else { *to });
        }
    }
}

/// What the rendezvous reports (the `rendezvous` event), and keeps in the store's rendezvous file as Droidtop Agent
/// did, for `droidtop-agent rendezvous` to show.
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
struct Status {
    disco: Option<String>,
    mapped: Option<String>,
    announced: Vec<String>,
    announced_at_ms: i64,
    next_announce_ms: i64,
    last_problem: Option<String>,
    /// By device name: the address last found for it.
    found: Vec<(String, String)>,
}

/// Rendezvous away from the LAN (docs/DESIGN.md section 10), Syncthing's way, while the person has it on: announces
/// this computer's addresses to global discovery (when they change, then when the server says), looks up the paired
/// devices on Syncthing's schedule, and punches towards each address found. Only addresses go to the discovery
/// servers; every byte of a sync goes through the direct tunnel.
fn announce_and_look_up(sv: &Server) {
    let cert = match rendezvous::certificate(&sv.store.key) {
        Ok(cert) => cert,
        Err(_) => {
            sv.warn("rendezvous", "Rendezvous is off: this computer's discovery certificate could not be made.".into());
            return;
        }
    };
    let mut status = Status { disco: Some(cert.device_id()), ..Default::default() };
    let mut reported = Status::default();
    let mut stun_resolved: Option<Instant> = None;
    let mut announce_at = Instant::now() + Duration::from_secs(5);
    let mut announced: Vec<String> = Vec::new();
    // Never before a server's Retry-After, or 5 minutes after a failure.
    let mut blocked_until = Instant::now();
    let mut lookup_at: std::collections::BTreeMap<String, Instant> = Default::default();
    sv.nap(Duration::from_secs(5));
    // None: the first round takes in whatever is on disk, in case it changed before the server got here.
    let mut settings_seen = None;
    while !sv.stop.load(Ordering::SeqCst) {
        // The person turns rendezvous on or off, or changes its servers, in another copy of the program (the window, a
        // command line): take in what it saved, as the program's own periodic work does.
        let stamp = settings_stamp(sv);
        if stamp != settings_seen {
            sv.store.reload_settings();
            settings_seen = stamp;
        }
        let (on, servers, stun) = {
            let s = sv.store.settings.locked();
            (s.rendezvous, rendezvous::Server::list(&s.discovery_servers), s.stun_servers.clone())
        };
        if !on {
            sv.rendezvous.locked().stun.clear();
            sv.nap(Duration::from_secs(5));
            continue;
        }
        if stun_resolved.is_none_or(|t| t.elapsed() > Duration::from_secs(3600)) {
            let resolved = rendezvous::resolve_stun(&stun);
            stun_resolved = Some(Instant::now());
            sv.rendezvous.locked().stun = resolved;
        }
        // Announce what this computer can be reached at, when it changed (after a 5 s settle, as Syncthing does) or
        // when the server said.
        let addresses = addresses(sv);
        if !addresses.is_empty() && (addresses != announced || Instant::now() >= announce_at) {
            if addresses != announced && Instant::now() + Duration::from_secs(5) < announce_at {
                announce_at = (Instant::now() + Duration::from_secs(5)).max(blocked_until);
            }
            if Instant::now() >= announce_at {
                match rendezvous::announce(&servers, &cert, &addresses) {
                    Answer::Announced(after) => {
                        announced = addresses.clone();
                        announce_at = Instant::now() + after;
                        status.announced = addresses;
                        status.announced_at_ms = droidtop_agent_core::library::now_ms();
                        status.next_announce_ms = status.announced_at_ms + after.as_millis() as i64;
                        status.last_problem = None;
                    }
                    Answer::Wait(after) => {
                        announce_at = Instant::now() + after;
                        blocked_until = announce_at;
                        status.last_problem = Some(format!("announcing failed; trying again in {} s", after.as_secs()));
                    }
                    Answer::Found(_) => {}
                }
            }
        }
        // Look the paired devices up on Syncthing's schedule.
        let devices: Vec<(String, String)> =
            sv.store.devices_now().iter().filter_map(|d| d.disco.clone().map(|id| (d.name.clone(), id))).collect();
        for (name, id) in devices {
            if lookup_at.get(&id).is_some_and(|t| Instant::now() < *t) {
                continue;
            }
            match rendezvous::lookup(&servers, &id) {
                Answer::Found(found) => {
                    lookup_at.insert(id.clone(), Instant::now() + rendezvous::FOUND_CACHE);
                    let until = Instant::now() + rendezvous::FOUND_CACHE;
                    let mut shared = sv.rendezvous.locked();
                    for to in rendezvous::wg_endpoints(&found).into_iter().filter(SocketAddr::is_ipv4) {
                        shared.punch.retain(|(a, _)| *a != to);
                        shared.punch.push((to, until));
                        status.found.retain(|(n, _)| *n != name);
                        status.found.push((name.clone(), to.to_string()));
                    }
                }
                Answer::Wait(after) | Answer::Announced(after) => {
                    lookup_at.insert(id.clone(), Instant::now() + after.max(rendezvous::NOT_FOUND_CACHE));
                }
            }
        }
        status.mapped = sv.rendezvous.locked().mapped.map(|m| m.to_string());
        let _ = write_json(&sv.store.dirs.rendezvous(), &status);
        if status != reported {
            sv.events.send("rendezvous", json!(status));
            reported = status.clone();
        }
        sv.nap(Duration::from_secs(5));
    }
}

/// When the settings file was last written, and its length: a change means another copy saved settings.
fn settings_stamp(sv: &Server) -> Option<(std::time::SystemTime, u64)> {
    let meta = std::fs::metadata(sv.store.dirs.settings()).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// What this computer announces: the address STUN found for its WireGuard socket, and the endpoints the host states
/// (a forwarded port, global IPv6 addresses), as `wg://` addresses.
fn addresses(sv: &Server) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(mapped) = sv.rendezvous.locked().mapped {
        out.push(format!("{}{mapped}", rendezvous::SCHEME));
    }
    for e in sv.host.endpoints() {
        if let Some(a) = e.strip_prefix("wg:") {
            out.push(format!("{}{a}", rendezvous::SCHEME));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// What `relay.json` beside the store's settings holds (Droidtop Agent's `droidtop-agent relay set`).
#[derive(Deserialize, Default)]
struct RelaySettings {
    #[serde(default)]
    address: Option<String>,
}

/// `host` or `host:port` with the relay's default port.
fn with_port(address: &str) -> String {
    if address.contains(':') && !address.ends_with(']') {
        address.to_string()
    } else {
        format!("{address}:{RELAY_PORT}")
    }
}

/// Keeps this computer on its relay (docs/DESIGN.md section 10, transport 4; mytop-project/tracker#800) while the
/// server runs: connects when one is set, tells the relay when the paired devices change, and connects again a
/// minute after the connection ends. Each call the relay brings goes to this computer's own WireGuard on loopback.
fn keep_relay(sv: &Server, fixed: Option<String>) {
    let wireguard = SocketAddr::from((Ipv4Addr::LOCALHOST, tunnel::WG_PORT));
    let settings: PathBuf = sv.store.dirs.config.join("relay.json");
    let mut bridge: Option<(String, Bridge, Vec<PeerId>)> = None;
    let mut retry_at = Instant::now();
    while !sv.stop.load(Ordering::SeqCst) {
        let wanted = match &fixed {
            Some(at) => Some(with_port(at)),
            None => read_json::<RelaySettings>(&settings).unwrap_or_default().address.map(|a| with_port(&a)),
        };
        // A changed or cleared setting, or a connection that ended, drops the bridge.
        if bridge.as_ref().is_some_and(|(at, b, _)| Some(at) != wanted.as_ref() || !b.is_alive()) {
            if let Some((at, _, _)) = bridge.take() {
                sv.info("relay", format!("Relay {at}: disconnected."), json!({ "relay": at, "connected": false }));
            }
            retry_at = Instant::now() + Duration::from_secs(60);
        }
        match (&mut bridge, wanted) {
            (Some((_, b, allowed)), Some(_)) => {
                let now = sv.paired();
                if *allowed != now && b.set_allowed(now.clone()).is_ok() {
                    *allowed = now;
                }
            }
            (None, Some(at)) if Instant::now() >= retry_at => {
                let allowed = sv.paired();
                match Bridge::connect(at.as_str(), &sv.store.key, allowed.clone(), Some(wireguard), Duration::from_secs(10)) {
                    Ok(b) => {
                        sv.info(
                            "relay",
                            format!("Relay {at}: connected, as a fallback for paired devices."),
                            json!({ "relay": at, "connected": true }),
                        );
                        bridge = Some((at, b, allowed));
                    }
                    Err(e) => {
                        sv.warn("relay", format!("Relay {at}: {e}"));
                        retry_at = Instant::now() + Duration::from_secs(60);
                    }
                }
            }
            _ => {}
        }
        sv.nap(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relay_without_a_port_gets_the_relays_own() {
        assert_eq!(with_port("relay.example"), format!("relay.example:{RELAY_PORT}"));
        assert_eq!(with_port("relay.example:9000"), "relay.example:9000");
        assert_eq!(with_port("[2001:db8::1]"), format!("[2001:db8::1]:{RELAY_PORT}"));
    }
}
