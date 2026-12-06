//! One bridge's session: the host side and the client side (join, bot) in
//! one loop over a non-blocking UDP socket.
//!
//! - Local state: from the game (the shared file, while the DLL's heartbeat
//!   moves and it says the player is valid), or synthetic (`--fake-pos`, the
//!   bot). Sent 20 times a second.
//! - Ping each second both ways (round trip); the host also sends its world
//!   (clock and weather) and its roster each second, and relays each
//!   client's state to the other clients.
//! - A client not hearing the host for [`LOST_MS`] (8 s: generous for a
//!   transatlantic link) goes to `Lost` and says Hello again every 500 ms until the host
//!   welcomes it back; the host forgets a client silent for as long.
//! - Remote players are interpolated ([`coop_proto::interp`]) and written to
//!   the shared file 50 times a second.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use coop_ipc::{AppearanceSnapshot, BridgeToGame, Ipc, Liveness, OutfitItemSnapshot, PlayerSnapshot, SessionPhase, WorldSnapshot};
use coop_proto::interp::{DelayMode, Shown, Track};
use coop_proto::seal::{self, Header, Key, OpenError, ReplayGuard};
use coop_proto::{
    Appearance, HOST_ID, MAX_OUTFIT_ITEMS, MAX_REMOTES, Member, Message, NEWCOMER, OutfitItem, PlayerState, Protagonist, Refusal, VERSION,
    WorldState, bot::Bot, flag,
};

use crate::json::{self, Obj};

pub const SEND_STATE_MS: f64 = 50.0;
pub const APPEARANCE_MS: f64 = 2000.0;
pub const PING_MS: f64 = 1000.0;
pub const WORLD_MS: f64 = 1000.0;
pub const HELLO_MS: f64 = 500.0;
pub const LOST_MS: f64 = 8000.0;
pub const IPC_WRITE_MS: f64 = 20.0;
pub const IPC_READ_MS: f64 = 50.0;
pub const STATUS_MS: f64 = 500.0;
pub const TRACK_LOG_MS: f64 = 100.0;
/// The DLL counts as alive while its heartbeat moved within this long.
pub const GAME_FRESH_MS: u64 = 1500;

static STOP: AtomicBool = AtomicBool::new(false);

/// Ctrl+C / SIGTERM end the loop cleanly (Leave sent, status written).
pub fn install_stop_handler() {
    #[cfg(unix)]
    {
        extern "C" fn on_signal(_: libc::c_int) {
            STOP.store(true, Ordering::Relaxed);
        }
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        }
    }
    #[cfg(windows)]
    {
        unsafe extern "system" fn on_ctrl(_: u32) -> windows_sys::core::BOOL {
            STOP.store(true, Ordering::Relaxed);
            1
        }
        // SAFETY: the handler only stores to an atomic.
        unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_ctrl), 1) };
    }
}

#[derive(Debug, Clone)]
pub enum ModeConfig {
    Host { bind: String },
    Client { target: SocketAddr },
}

#[derive(Debug, Clone)]
pub enum Source {
    /// The local player read from the game through the shared file.
    Game,
    /// Standing at a fixed point (headless tests).
    Fake([f32; 3]),
    /// The orbiting test bot.
    Bot { bot: Bot, follow_player: bool },
}

#[derive(Debug, Clone)]
pub struct Config {
    pub mode: ModeConfig,
    pub secret: String,
    pub name: String,
    pub role: Protagonist,
    pub ipc: Option<PathBuf>,
    /// Writes BridgeToGame (host/join); the bot only reads.
    pub ipc_write: bool,
    pub spawn: bool,
    pub clock_sync: bool,
    pub beside: bool,
    pub map_blips: bool,
    pub dedup_secondary: bool,
    pub status_json: Option<PathBuf>,
    pub track_log: Option<PathBuf>,
    pub delay: DelayMode,
    pub source: Source,
    pub duration: Option<f64>,
}

#[derive(Debug, Default, Clone, Copy)]
struct Stats {
    packets_sent: u64,
    packets_recv: u64,
    bytes_sent: u64,
    bytes_recv: u64,
    bad_auth: u64,
    bad_version: u64,
    malformed: u64,
    replays_dropped: u64,
    decode_errors: u64,
    unknown_peer: u64,
    send_errors: u64,
    reconnects: u64,
    lost_events: u64,
    welcomes: u64,
}

/// Smoothed round trip.
#[derive(Debug, Default, Clone, Copy)]
struct Rtt {
    smooth: Option<f64>,
    last: Option<f64>,
    min: Option<f64>,
}

impl Rtt {
    fn add(&mut self, ms: f64) {
        if !(0.0..60_000.0).contains(&ms) {
            return;
        }
        self.last = Some(ms);
        self.min = Some(self.min.map_or(ms, |m| m.min(ms)));
        self.smooth = Some(self.smooth.map_or(ms, |s| s + (ms - s) * 0.125));
    }
}

/// A client as the host knows it.
#[derive(Debug)]
struct Peer {
    id: u8,
    addr: SocketAddr,
    run: u32,
    name: String,
    role: Protagonist,
    heard: f64,
    rtt: Rtt,
}

/// Another player, as this bridge shows them.
#[derive(Debug)]
struct Remote {
    name: String,
    role: Protagonist,
    track: Track,
    shown: Option<(PlayerState, Shown)>,
    appearance: Option<Appearance>,
}

pub struct Session {
    config: Config,
    host: bool,
    sock: UdpSocket,
    key: Key,
    run: u32,
    number: u32,
    start: Instant,
    my_id: Option<u8>,
    my_role: Protagonist,
    phase: SessionPhase,
    /// Client: the host's address, and when it was last heard.
    server: Option<SocketAddr>,
    server_heard: f64,
    server_rtt: Rtt,
    joined_once: bool,
    peers: Vec<Peer>,
    departed: Vec<String>,
    remotes: BTreeMap<u8, Remote>,
    guard: ReplayGuard,
    stats: Stats,
    world_target: Option<WorldState>,
    ipc: Option<Ipc>,
    game: Option<coop_ipc::GameToBridge>,
    game_live: Liveness,
    game_fresh: bool,
    last_attach: u32,
    last_error: String,
    last_sent_appearance_hash: u32,
    bridge_heartbeat: u64,
    bot: Option<Bot>,
    /// A following bot's orbit centre (re-centred near a wandering player).
    follow: coop_proto::bot::Follow,
    follow_ms: f64,
    track_log: Option<std::fs::File>,
    timers: Timers,
}

#[derive(Default)]
struct Timers {
    state: f64,
    appearance: f64,
    ping: f64,
    world: f64,
    hello: f64,
    ipc_write: f64,
    ipc_read: f64,
    status: f64,
    track: f64,
    ipc_retry: f64,
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub fn run(config: Config) -> Result<()> {
    let mut s = Session::new(config)?;
    s.main_loop()
}

impl Session {
    fn new(config: Config) -> Result<Session> {
        let (host, sock, server) = match &config.mode {
            ModeConfig::Host { bind } => {
                let sock = UdpSocket::bind(bind).with_context(|| format!("binding UDP {bind}"))?;
                (true, sock, None)
            }
            ModeConfig::Client { target } => {
                let any = if target.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
                (false, UdpSocket::bind(any).context("binding a UDP port")?, Some(*target))
            }
        };
        sock.set_nonblocking(true)?;
        let local = sock.local_addr()?;
        let ipc = match (&config.ipc, config.ipc_write) {
            (Some(path), true) => match Ipc::open(path) {
                Ok(ipc) => {
                    tracing::info!(path = %path.display(), opened = ?ipc.opened(), "shared file mapped");
                    Some(ipc)
                }
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "shared file not mapped; retrying every 2 s");
                    None
                }
            },
            // The bot reads the file only if a game side made it.
            (Some(path), false) => Ipc::open_existing(path).ok(),
            (None, _) => None,
        };
        let bot = match config.source {
            Source::Bot { bot, .. } => Some(bot),
            _ => None,
        };
        let track_log = match &config.track_log {
            Some(p) => Some(std::fs::OpenOptions::new().create(true).append(true).open(p).with_context(|| format!("opening {}", p.display()))?),
            None => None,
        };
        let my_role = if host && config.role == Protagonist::Any { Protagonist::Primary } else { config.role };
        tracing::info!(
            mode = if host { "host" } else if bot.is_some() { "bot" } else { "join" },
            %local,
            role = %my_role,
            name = %config.name,
            "coop-bridge {} (protocol v{VERSION})",
            env!("CARGO_PKG_VERSION")
        );
        Ok(Session {
            host,
            sock,
            key: Key::from_secret(&config.secret),
            run: seal::new_run(),
            number: 0,
            start: Instant::now(),
            my_id: host.then_some(HOST_ID),
            my_role,
            phase: if host { SessionPhase::Hosting } else { SessionPhase::Connecting },
            server,
            server_heard: f64::MIN,
            server_rtt: Rtt::default(),
            joined_once: false,
            peers: Vec::new(),
            departed: Vec::new(),
            remotes: BTreeMap::new(),
            guard: ReplayGuard::default(),
            stats: Stats::default(),
            world_target: None,
            ipc,
            game: None,
            game_live: Liveness::default(),
            game_fresh: false,
            last_attach: u32::MAX,
            last_error: String::new(),
            last_sent_appearance_hash: 0,
            bridge_heartbeat: 0,
            bot,
            follow: coop_proto::bot::Follow::default(),
            follow_ms: f64::MIN,
            track_log,
            timers: Timers { state: f64::MIN, appearance: f64::MIN, ping: f64::MIN, world: f64::MIN, hello: f64::MIN, ..Timers::default() },
            config,
        })
    }

    fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }

    fn clock(&self) -> u32 {
        (self.now() as u32).max(1)
    }

    fn mode_name(&self) -> &'static str {
        if self.host {
            "host"
        } else if self.bot.is_some() {
            "bot"
        } else {
            "join"
        }
    }

    fn main_loop(&mut self) -> Result<()> {
        let end = self.config.duration.map(|s| s * 1000.0);
        let mut buf = [0u8; 2048];
        loop {
            if STOP.load(Ordering::Relaxed) || end.is_some_and(|e| self.now() >= e) {
                break;
            }
            loop {
                match self.sock.recv_from(&mut buf) {
                    Ok((n, from)) => self.receive(&buf[..n], from),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    // An ICMP "port unreachable" of an earlier send (Windows
                    // reports it here): not this datagram's fault.
                    Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::ConnectionRefused | ErrorKind::Interrupted) => continue,
                    Err(e) => {
                        tracing::warn!(error = %e, "receive failed");
                        break;
                    }
                }
            }
            self.timers_due();
            std::thread::sleep(Duration::from_millis(2));
        }
        self.shutdown();
        Ok(())
    }

    fn shutdown(&mut self) {
        tracing::info!("stopping");
        let targets: Vec<SocketAddr> = if self.host { self.peers.iter().map(|p| p.addr).collect() } else { self.server.into_iter().collect() };
        for to in targets {
            self.send(to, &Message::Leave);
        }
        if let Some(ipc) = self.ipc.as_ref().filter(|_| self.config.ipc_write) {
            let mut b = BridgeToGame { bridge_heartbeat: self.bridge_heartbeat + 1, bridge_pid: std::process::id(), ..BridgeToGame::default() };
            b.session_phase = SessionPhase::Off as u32;
            ipc.write_bridge(&b);
        }
        self.write_status();
        let s = self.stats;
        tracing::info!(
            sent = s.packets_sent,
            recv = s.packets_recv,
            bad_auth = s.bad_auth,
            replays = s.replays_dropped,
            reconnects = s.reconnects,
            "final counters"
        );
    }

    fn send(&mut self, to: SocketAddr, message: &Message) {
        let (kind, body) = message.encode();
        let header = Header { kind, sender: self.my_id.unwrap_or(NEWCOMER), run: self.run, number: self.number };
        self.number = self.number.wrapping_add(1);
        let packet = seal::seal(&self.key, header, &body);
        match self.sock.send_to(&packet, to) {
            Ok(n) => {
                self.stats.packets_sent += 1;
                self.stats.bytes_sent += n as u64;
            }
            Err(e) => {
                self.stats.send_errors += 1;
                tracing::debug!(error = %e, %to, "send failed");
            }
        }
    }

    fn receive(&mut self, packet: &[u8], from: SocketAddr) {
        if !self.host && Some(from) != self.server {
            self.stats.unknown_peer += 1;
            return;
        }
        self.stats.bytes_recv += packet.len() as u64;
        let (header, body) = match seal::open(&self.key, packet) {
            Ok(x) => x,
            Err(OpenError::BadAuth) => {
                self.stats.bad_auth += 1;
                return;
            }
            Err(OpenError::Version(v)) => {
                self.stats.bad_version += 1;
                tracing::debug!(version = v, %from, "another protocol version");
                return;
            }
            Err(OpenError::Malformed) => {
                self.stats.malformed += 1;
                return;
            }
        };
        if !self.guard.take(&header) {
            self.stats.replays_dropped += 1;
            return;
        }
        let Some(message) = Message::decode(header.kind, &body) else {
            self.stats.decode_errors += 1;
            return;
        };
        self.stats.packets_recv += 1;
        if self.host {
            self.host_receive(message, &header, from);
        } else {
            self.client_receive(message);
        }
    }

    // ---- host side ----

    fn host_receive(&mut self, message: Message, header: &Header, from: SocketAddr) {
        let now = self.now();
        if let Message::Hello { version, role, name } = message {
            self.host_hello(version, role, name, header.run, from, now);
            return;
        }
        let Some(index) = self.peers.iter().position(|p| p.addr == from) else {
            self.stats.unknown_peer += 1;
            return;
        };
        self.peers[index].heard = now;
        let id = self.peers[index].id;
        match message {
            Message::State { player, state } => {
                if player != id {
                    // A client speaks for itself only.
                    self.stats.decode_errors += 1;
                    return;
                }
                if let Some(r) = self.remotes.get_mut(&id) {
                    r.track.push(state, now);
                }
                let others: Vec<SocketAddr> = self.peers.iter().filter(|p| p.id != id).map(|p| p.addr).collect();
                for to in others {
                    self.send(to, &Message::State { player: id, state });
                }
            }
            Message::Appearance { player, appearance } => {
                if player != id {
                    self.stats.decode_errors += 1;
                    return;
                }
                if let Some(r) = self.remotes.get_mut(&id) {
                    r.appearance = Some(appearance.clone());
                }
                let others: Vec<SocketAddr> = self.peers.iter().filter(|p| p.id != id).map(|p| p.addr).collect();
                for to in others {
                    self.send(to, &Message::Appearance { player: id, appearance: appearance.clone() });
                }
            }
            Message::Ping(t) => self.send(from, &Message::Pong(t)),
            Message::Pong(t) => {
                let rtt = now - f64::from(t);
                self.peers[index].rtt.add(rtt);
            }
            Message::Leave => {
                let p = self.peers.remove(index);
                tracing::info!(id = p.id, name = %p.name, "left the session");
                self.departed.push(p.name.clone());
                self.remotes.remove(&p.id);
            }
            _ => self.stats.decode_errors += 1,
        }
    }

    fn host_hello(&mut self, version: u8, requested: Protagonist, name: String, run: u32, from: SocketAddr, now: f64) {
        if version != VERSION {
            self.send(from, &Message::Refuse(Refusal::Version));
            return;
        }
        let index = match self.peers.iter().position(|p| p.addr == from) {
            Some(i) => {
                let p = &mut self.peers[i];
                p.heard = now;
                if p.run != run {
                    // The client restarted: a new run, a fresh track.
                    p.run = run;
                    p.name = name.clone();
                    if let Some(r) = self.remotes.get_mut(&p.id) {
                        r.track.clear();
                        r.name = name.clone();
                    }
                    self.stats.reconnects += 1;
                    tracing::info!(id = p.id, name = %name, "rejoined (restarted)");
                }
                i
            }
            None => {
                let Some(id) = (1..=MAX_REMOTES as u8).find(|id| !self.peers.iter().any(|p| p.id == *id)) else {
                    self.send(from, &Message::Refuse(Refusal::Full));
                    return;
                };
                let taken: Vec<Protagonist> = self.peers.iter().map(|p| p.role).collect();
                let role = coop_proto::assign_role(self.my_role, requested, &taken);
                if let Some(at) = self.departed.iter().position(|d| *d == name) {
                    self.departed.remove(at);
                    self.stats.reconnects += 1;
                }
                tracing::info!(id, name = %name, %from, requested = %requested, assigned = %role, "joined the session");
                self.peers.push(Peer { id, addr: from, run, name: name.clone(), role, heard: now, rtt: Rtt::default() });
                self.remotes.insert(
                    id,
                    Remote { name: name.clone(), role, track: Track::with_mode(self.config.delay), shown: None, appearance: None },
                );
                self.peers.len() - 1
            }
        };
        let (id, role) = (self.peers[index].id, self.peers[index].role);
        self.stats.welcomes += 1;
        self.send(from, &Message::Welcome { id, role, host_role: self.my_role, host_name: self.config.name.clone() });
        if let Some(app) = self.local_appearance() {
            self.send(from, &Message::Appearance { player: HOST_ID, appearance: app });
        }
        let existing: Vec<(u8, Appearance)> = self
            .remotes
            .iter()
            .filter(|(rid, _)| **rid != id)
            .filter_map(|(rid, r)| r.appearance.clone().map(|a| (*rid, a)))
            .collect();
        for (rid, appearance) in existing {
            self.send(from, &Message::Appearance { player: rid, appearance });
        }
    }

    fn roster(&self) -> Vec<Member> {
        let mut m = vec![Member { id: HOST_ID, role: self.my_role, name: self.config.name.clone() }];
        m.extend(self.peers.iter().map(|p| Member { id: p.id, role: p.role, name: p.name.clone() }));
        m
    }

    // ---- client side ----

    fn client_receive(&mut self, message: Message) {
        let now = self.now();
        self.server_heard = now;
        let Some(server) = self.server else { return };
        match message {
            Message::Welcome { id, role, host_role, host_name } => {
                let first = self.phase != SessionPhase::Joined;
                if first {
                    if self.joined_once {
                        self.stats.reconnects += 1;
                        tracing::info!(id, "welcomed back after losing the host");
                    } else {
                        tracing::info!(id, role = %role, host = %host_name, host_role = %host_role, "joined");
                    }
                    if role != self.config.role && self.config.role != Protagonist::Any {
                        tracing::warn!(asked = %self.config.role, assigned = %role, "the host assigned the other protagonist");
                    }
                }
                self.joined_once = true;
                self.my_id = Some(id);
                self.my_role = role;
                if let Some(b) = self.bot.as_mut() {
                    b.role = role;
                }
                self.phase = SessionPhase::Joined;
                self.last_sent_appearance_hash = 0;
                self.ensure_remote(HOST_ID, &host_name, host_role);
            }
            Message::Refuse(why) => {
                if self.phase != SessionPhase::Refused {
                    tracing::error!(?why, "the host refused this player");
                }
                self.phase = SessionPhase::Refused;
            }
            Message::State { player, state } => {
                if Some(player) == self.my_id {
                    return;
                }
                let delay = self.config.delay;
                let r = self.remotes.entry(player).or_insert_with(|| Remote {
                    name: format!("player {player}"),
                    role: state.role,
                    track: Track::with_mode(delay),
                    shown: None,
                    appearance: None,
                });
                r.track.push(state, now);
            }
            Message::Appearance { player, appearance } => {
                if Some(player) == self.my_id {
                    return;
                }
                let delay = self.config.delay;
                let r = self.remotes.entry(player).or_insert_with(|| Remote {
                    name: format!("player {player}"),
                    role: Protagonist::Any,
                    track: Track::with_mode(delay),
                    shown: None,
                    appearance: None,
                });
                r.appearance = Some(appearance);
            }
            Message::World(w) => self.world_target = Some(w),
            Message::Roster(members) => {
                for m in &members {
                    if Some(m.id) != self.my_id {
                        self.ensure_remote(m.id, &m.name, m.role);
                    }
                }
                self.remotes.retain(|id, _| members.iter().any(|m| m.id == *id));
            }
            Message::Ping(t) => self.send(server, &Message::Pong(t)),
            Message::Pong(t) => self.server_rtt.add(now - f64::from(t)),
            Message::Leave => {
                tracing::warn!("the host left");
                self.phase = SessionPhase::Lost;
                self.stats.lost_events += 1;
                self.remotes.clear();
            }
            Message::Hello { .. } => self.stats.decode_errors += 1,
        }
    }

    fn ensure_remote(&mut self, id: u8, name: &str, role: Protagonist) {
        let delay = self.config.delay;
        let r = self.remotes.entry(id).or_insert_with(|| Remote {
            name: name.to_string(),
            role,
            track: Track::with_mode(delay),
            shown: None,
            appearance: None,
        });
        r.name = name.to_string();
        r.role = role;
    }

    fn local_appearance(&self) -> Option<Appearance> {
        if !matches!(self.config.source, Source::Game) {
            return None;
        }
        let g = self.game.filter(|g| self.game_fresh && g.local_valid != 0)?;
        snapshot_to_appearance(&g.local_appearance)
    }

    // ---- local state ----

    fn local_state(&mut self) -> Option<PlayerState> {
        let time_ms = self.clock();
        match self.config.source.clone() {
            Source::Game => {
                let g = self.game.filter(|g| self.game_fresh && g.local_valid != 0)?;
                let mut s = snapshot_to_state(&g.local);
                s.role = self.my_role;
                Some(s)
            }
            Source::Fake(p) => Some(PlayerState {
                time_ms,
                role: self.my_role,
                flags: flag::SYNTHETIC,
                position: p,
                health: 200,
                ..PlayerState::default()
            }),
            Source::Bot { follow_player, .. } => {
                let mut bot = self.bot?;
                if follow_player
                    && let Some(g) = self.game.filter(|g| self.game_fresh && g.local_valid != 0)
                {
                    let now = self.now();
                    let dt = if self.follow_ms == f64::MIN { 0.0 } else { ((now - self.follow_ms) / 1000.0) as f32 };
                    self.follow_ms = now;
                    let before = self.follow.center();
                    bot.center = self.follow.update(g.local.position, dt);
                    if before.is_none() {
                        tracing::info!(center = ?bot.center, "the bot orbits the local player");
                    }
                    if let Some(b) = self.bot.as_mut() {
                        b.center = bot.center;
                    }
                } else if let Some(c) = self.follow.center() {
                    bot.center = c;
                }
                if bot.model == 0
                    && let Some(g) = self.game.filter(|g| self.game_fresh && g.secondary_ped_present != 0)
                {
                    // The other protagonist as the game has them right now.
                    bot.model = g.secondary_model;
                    bot.outfit = g.secondary_outfit;
                }
                Some(bot.state_at(unix_ms(), time_ms))
            }
        }
    }

    fn local_world(&self) -> Option<WorldState> {
        if let Some(g) = self.game.filter(|g| self.game_fresh && g.world_valid != 0) {
            let w = g.world;
            return Some(WorldState {
                hour: w.hour,
                minute: w.minute,
                second: w.second,
                weather: w.weather,
                weather_next: w.weather_next,
                weather_mix: w.weather_mix,
            });
        }
        // Headless: a clock from the wall time, so the World message is
        // exercised end to end in tests.
        matches!(self.config.source, Source::Fake(_)).then(|| {
            let s = unix_ms() / 1000;
            WorldState { hour: ((s / 3600) % 24) as u8, minute: ((s / 60) % 60) as u8, second: (s % 60) as u8, ..WorldState::default() }
        })
    }

    // ---- timers ----

    fn due(timer: &mut f64, now: f64, every: f64) -> bool {
        if now - *timer >= every {
            *timer = if now - *timer > 2.0 * every { now } else { *timer + every };
            true
        } else {
            false
        }
    }

    fn timers_due(&mut self) {
        let now = self.now();
        if Self::due(&mut self.timers.ipc_read, now, IPC_READ_MS) {
            self.read_game();
        }
        if self.host {
            self.host_timers(now);
        } else {
            self.client_timers(now);
        }
        for r in self.remotes.values_mut() {
            r.shown = r.track.sample(now);
        }
        if self.config.ipc_write && Self::due(&mut self.timers.ipc_write, now, IPC_WRITE_MS) {
            self.write_ipc(now);
        }
        if self.track_log.is_some() && Self::due(&mut self.timers.track, now, TRACK_LOG_MS) {
            self.log_track(now);
        }
        if self.config.status_json.is_some() && Self::due(&mut self.timers.status, now, STATUS_MS) {
            self.write_status();
        }
    }

    fn host_timers(&mut self, now: f64) {
        // Forget clients silent for too long.
        let lost: Vec<usize> = self.peers.iter().enumerate().filter(|(_, p)| now - p.heard > LOST_MS).map(|(i, _)| i).collect();
        for i in lost.into_iter().rev() {
            let p = self.peers.remove(i);
            tracing::warn!(id = p.id, name = %p.name, "lost (silent {} s)", LOST_MS / 1000.0);
            self.stats.lost_events += 1;
            self.departed.push(p.name);
            self.remotes.remove(&p.id);
        }
        let to: Vec<SocketAddr> = self.peers.iter().map(|p| p.addr).collect();
        if to.is_empty() {
            return;
        }
        if Self::due(&mut self.timers.state, now, SEND_STATE_MS)
            && let Some(state) = self.local_state()
        {
            for addr in &to {
                self.send(*addr, &Message::State { player: HOST_ID, state });
            }
        }
        if Self::due(&mut self.timers.ping, now, PING_MS) {
            let t = self.clock();
            let roster = Message::Roster(self.roster());
            for addr in &to {
                self.send(*addr, &Message::Ping(t));
                self.send(*addr, &roster);
            }
        }
        if Self::due(&mut self.timers.world, now, WORLD_MS)
            && let Some(w) = self.local_world()
        {
            for addr in &to {
                self.send(*addr, &Message::World(w));
            }
        }
        if let Some(app) = self.local_appearance()
            && (app.hash != self.last_sent_appearance_hash || Self::due(&mut self.timers.appearance, now, APPEARANCE_MS))
        {
            self.last_sent_appearance_hash = app.hash;
            self.timers.appearance = now;
            let msg = Message::Appearance { player: HOST_ID, appearance: app };
            for addr in &to {
                self.send(*addr, &msg);
            }
        }
    }

    fn client_timers(&mut self, now: f64) {
        let Some(server) = self.server else { return };
        if self.phase == SessionPhase::Joined && now - self.server_heard > LOST_MS {
            tracing::warn!("lost the host (silent {} s); asking in again", LOST_MS / 1000.0);
            self.phase = SessionPhase::Lost;
            self.stats.lost_events += 1;
        }
        if self.phase != SessionPhase::Joined {
            let every = if self.phase == SessionPhase::Refused { 5000.0 } else { HELLO_MS };
            if Self::due(&mut self.timers.hello, now, every) {
                let hello = Message::Hello { version: VERSION, role: self.config.role, name: self.config.name.clone() };
                self.send(server, &hello);
            }
            return;
        }
        if Self::due(&mut self.timers.state, now, SEND_STATE_MS)
            && let (Some(id), Some(state)) = (self.my_id, self.local_state())
        {
            self.send(server, &Message::State { player: id, state });
        }
        if let (Some(id), Some(app)) = (self.my_id, self.local_appearance())
            && (app.hash != self.last_sent_appearance_hash || Self::due(&mut self.timers.appearance, now, APPEARANCE_MS))
        {
            self.last_sent_appearance_hash = app.hash;
            self.timers.appearance = now;
            self.send(server, &Message::Appearance { player: id, appearance: app });
        }
        if Self::due(&mut self.timers.ping, now, PING_MS) {
            let t = self.clock();
            self.send(server, &Message::Ping(t));
        }
    }

    // ---- shared file ----

    fn read_game(&mut self) {
        let now = self.now();
        if self.ipc.is_none() && now - self.timers.ipc_retry > 2000.0 {
            self.timers.ipc_retry = now;
            if let Some(path) = &self.config.ipc {
                self.ipc = if self.config.ipc_write { Ipc::open(path).ok() } else { Ipc::open_existing(path).ok() };
            }
        }
        let Some(ipc) = &self.ipc else { return };
        let Some(g) = ipc.read_game() else { return };
        self.game_fresh = self.game_live.observe(g.game_heartbeat, GAME_FRESH_MS);
        if self.game_fresh && g.attach_state != self.last_attach {
            self.last_attach = g.attach_state;
            tracing::info!(
                state = ?coop_ipc::AttachState::from_u32(g.attach_state),
                natives = format_args!("{}/{}", g.natives_found, g.natives_total),
                engine_ok = g.engine_ok,
                pid = g.game_pid,
                "game side"
            );
        }
        let error = coop_ipc::get_str(&g.last_error);
        if self.game_fresh && error != self.last_error {
            if !error.is_empty() {
                tracing::warn!(%error, "game side reports");
            }
            self.last_error = error;
        }
        self.game = Some(g);
    }

    fn write_ipc(&mut self, now: f64) {
        let Some(ipc) = &self.ipc else { return };
        self.bridge_heartbeat += 1;
        let mut b = BridgeToGame {
            bridge_heartbeat: self.bridge_heartbeat,
            bridge_pid: std::process::id(),
            session_phase: self.phase as u32,
            local_player_id: self.my_id.unwrap_or(NEWCOMER),
            local_role: self.my_role as u8,
            is_host: u8::from(self.host),
            ..BridgeToGame::default()
        };
        if self.config.spawn {
            b.flags |= coop_ipc::flags::SPAWN_ENABLED;
        }
        if self.config.map_blips {
            b.flags |= coop_ipc::flags::MAP_BLIPS;
        }
        if self.config.dedup_secondary {
            b.flags |= coop_ipc::flags::DEDUP_SECONDARY;
        }
        if self.config.beside && !self.host {
            b.flags |= coop_ipc::flags::BESIDE_HOST;
        }
        b.interp_delay_ms = self.interp_delay_ms().round().clamp(0.0, 65535.0) as u16;
        if let Some(w) = self.world_target.filter(|_| !self.host) {
            b.world_target = WorldSnapshot {
                hour: w.hour,
                minute: w.minute,
                second: w.second,
                valid: 1,
                weather: w.weather,
                weather_next: w.weather_next,
                weather_mix: w.weather_mix,
            };
            if self.config.clock_sync {
                b.flags |= coop_ipc::flags::CLOCK_SYNC;
            }
        }
        b.rtt_ms = self.rtt_ms().map_or(0, |r| r.round() as u32);
        let mut n = 0;
        for (id, r) in &self.remotes {
            let Some((state, _)) = r.shown else { continue };
            if n == b.remotes.len() {
                break;
            }
            let slot = &mut b.remotes[n];
            slot.active = 1;
            slot.player_id = *id;
            slot.role = if r.role != Protagonist::Any { r.role as u8 } else { state.role as u8 };
            slot.age_ms = (now - r.track.heard_ms()).clamp(0.0, f64::from(u32::MAX)) as u32;
            coop_ipc::put_str(&mut slot.name, &r.name);
            slot.model = state.model;
            slot.outfit = state.outfit;
            slot.state = state_to_snapshot(&state);
            if let Some(app) = &r.appearance {
                slot.appearance = appearance_to_snapshot(app);
            }
            n += 1;
        }
        b.remote_count = n as u8;
        ipc.write_bridge(&b);
    }

    /// The largest playback delay of the remote players shown.
    fn interp_delay_ms(&self) -> f64 {
        let fallback = match self.config.delay {
            DelayMode::Fixed(ms) => ms,
            DelayMode::Adaptive => coop_proto::interp::DEFAULT_DELAY_MS,
        };
        self.remotes.values().filter(|r| !r.track.is_empty()).map(|r| r.track.delay_ms()).reduce(f64::max).unwrap_or(fallback)
    }

    fn rtt_ms(&self) -> Option<f64> {
        if self.host {
            self.peers.iter().filter_map(|p| p.rtt.smooth).reduce(f64::max)
        } else {
            self.server_rtt.smooth
        }
    }

    // ---- QA output ----

    fn log_track(&mut self, _now: f64) {
        let t = unix_ms();
        let mut lines = String::new();
        for (id, r) in &self.remotes {
            let Some((s, how)) = r.shown else { continue };
            lines.push_str(
                &Obj::new()
                    .int("unix_ms", t)
                    .int("id", *id)
                    .str("name", &r.name)
                    .raw("pos", json::vec3(s.position))
                    .str("how", shown_name(how))
                    .bool("in_vehicle", s.has(flag::IN_VEHICLE))
                    .float("delay_ms", r.track.delay_ms())
                    .finish(),
            );
            lines.push('\n');
        }
        if let Some(f) = self.track_log.as_mut() {
            let _ = f.write_all(lines.as_bytes());
        }
    }

    fn write_status(&mut self) {
        let Some(path) = self.config.status_json.clone() else { return };
        let now = self.now();
        let s = self.stats;
        let remotes: Vec<String> = self
            .remotes
            .iter()
            .map(|(id, r)| {
                let mut o = Obj::new()
                    .int("id", *id)
                    .str("name", &r.name)
                    .str("role", r.role.name())
                    .int("samples", r.track.len() as u64)
                    .float("interp_delay_ms", r.track.delay_ms())
                    .raw("lateness_p90_ms", r.track.lateness_p90().map_or("null".into(), json::num));
                o = match r.shown {
                    Some((st, how)) => o
                        .raw("shown_pos", json::vec3(st.position))
                        .str("how", shown_name(how))
                        .int("model", st.model)
                        .bool("in_vehicle", st.has(flag::IN_VEHICLE))
                        .int("vehicle_model", st.vehicle.model),
                    None => o.raw("shown_pos", "null").str("how", "none"),
                };
                o = match r.track.newest() {
                    Some(n) => o.raw("newest_pos", json::vec3(n.position)).float("age_ms", now - r.track.heard_ms()),
                    None => o.raw("newest_pos", "null").raw("age_ms", "null"),
                };
                o.finish()
            })
            .collect();
        let last_remote = self.remotes.values().find_map(|r| r.shown.map(|(s, _)| s.position));
        let connected = if self.host {
            self.peers.len()
        } else if self.phase == SessionPhase::Joined {
            self.remotes.len()
        } else {
            0
        };
        let peers: Vec<String> = self
            .peers
            .iter()
            .map(|p| {
                Obj::new()
                    .int("id", p.id)
                    .str("name", &p.name)
                    .str("role", p.role.name())
                    .str("addr", &p.addr.to_string())
                    .raw("rtt_ms", p.rtt.smooth.map_or("null".into(), json::num))
                    .finish()
            })
            .collect();
        let rtt = if self.host { self.peers.first().map(|p| p.rtt).unwrap_or_default() } else { self.server_rtt };
        let mut o = Obj::new()
            .str("mode", self.mode_name())
            .str("name", &self.config.name)
            .str("role", self.my_role.name())
            .str("phase", self.phase.name())
            .raw("player_id", self.my_id.map_or("null".into(), |i| i.to_string()))
            .int("unix_ms", unix_ms())
            .float("uptime_ms", now)
            .int("packets_sent", s.packets_sent)
            .int("packets_recv", s.packets_recv)
            .int("bytes_sent", s.bytes_sent)
            .int("bytes_recv", s.bytes_recv)
            .int("bad_auth", s.bad_auth)
            .int("bad_version", s.bad_version)
            .int("malformed", s.malformed)
            .int("replays_dropped", s.replays_dropped)
            .int("decode_errors", s.decode_errors)
            .int("unknown_peer", s.unknown_peer)
            .int("send_errors", s.send_errors)
            .raw("rtt_ms", self.rtt_ms().map_or("null".into(), json::num))
            .raw("rtt_last_ms", rtt.last.map_or("null".into(), json::num))
            .raw("rtt_min_ms", rtt.min.map_or("null".into(), json::num))
            .int("connected_peers", connected as u64)
            .int("reconnects", s.reconnects)
            .int("lost_events", s.lost_events)
            .int("welcomes", s.welcomes)
            .raw("last_remote_pos", last_remote.map_or("null".into(), json::vec3))
            .raw("remotes", json::array(remotes))
            .raw("peers", json::array(peers))
            .bool("game_fresh", self.game_fresh)
            .raw(
                "world_target",
                self.world_target.map_or("null".into(), |w| {
                    Obj::new().int("hour", w.hour).int("minute", w.minute).int("second", w.second).int("weather", w.weather).finish()
                }),
            )
            .str("ipc", &self.ipc.as_ref().map_or(String::new(), |i| i.path().display().to_string()))
            .float("interp_delay_ms", self.interp_delay_ms())
            .str("interp_mode", match self.config.delay {
                DelayMode::Fixed(_) => "fixed",
                DelayMode::Adaptive => "adaptive",
            })
            .raw(
                "flags",
                json::array(
                    [
                        ("spawn", self.config.spawn),
                        ("clock_sync", self.config.clock_sync && !self.host),
                        ("beside", self.config.beside && !self.host),
                        ("map_blips", self.config.map_blips),
                        ("dedup_secondary", self.config.dedup_secondary),
                    ]
                    .iter()
                    .filter(|(_, on)| *on)
                    .map(|(n, _)| json::escape(n)),
                ),
            );
        if let Some(bot) = self.bot {
            o = o.raw("bot_pos", json::vec3(bot.position_at(unix_ms()))).int("bot_model", bot.model);
        }
        let text = o.finish();
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text.as_bytes()).and_then(|_| std::fs::rename(&tmp, &path)).is_err() {
            tracing::debug!(path = %path.display(), "status not written");
        }
    }
}

fn shown_name(how: Shown) -> &'static str {
    match how {
        Shown::Between => "between",
        Shown::Oldest => "oldest",
        Shown::Coasting(_) => "coasting",
        Shown::Snapped => "snapped",
    }
}

pub fn snapshot_to_state(s: &PlayerSnapshot) -> PlayerState {
    let finite = |v: [f32; 3]| if v.iter().all(|c| c.is_finite()) { v } else { [0.0; 3] };
    PlayerState {
        time_ms: s.time_ms,
        role: Protagonist::from_u8(s.role).unwrap_or_default(),
        flags: s.flags,
        gait: coop_proto::Gait::from_u8(s.gait),
        position: finite(s.position),
        velocity: finite(s.velocity),
        heading: if s.heading.is_finite() { s.heading } else { 0.0 },
        health: s.health,
        model: s.model,
        outfit: s.outfit,
        vehicle: coop_proto::VehicleState {
            model: s.vehicle.model,
            position: finite(s.vehicle.position),
            rotation: finite(s.vehicle.rotation),
            velocity: finite(s.vehicle.velocity),
            seat: s.vehicle.seat,
        },
    }
}

pub fn state_to_snapshot(s: &PlayerState) -> PlayerSnapshot {
    PlayerSnapshot {
        time_ms: s.time_ms,
        flags: s.flags,
        gait: s.gait as u8,
        role: s.role as u8,
        position: s.position,
        velocity: s.velocity,
        heading: s.heading,
        health: s.health,
        model: s.model,
        outfit: s.outfit,
        vehicle: coop_ipc::VehicleSnapshot {
            model: s.vehicle.model,
            position: s.vehicle.position,
            rotation: s.vehicle.rotation,
            velocity: s.vehicle.velocity,
            seat: s.vehicle.seat,
            _pad: [0; 3],
        },
        ..PlayerSnapshot::default()
    }
}

pub fn snapshot_to_appearance(a: &AppearanceSnapshot) -> Option<Appearance> {
    let n = usize::from(a.count).min(MAX_OUTFIT_ITEMS);
    if a.model == 0 || a.hash == 0 || n == 0 {
        return None;
    }
    let items: Vec<OutfitItem> = a.items[..n]
        .iter()
        .filter(|it| it.item != 0)
        .map(|it| OutfitItem { item: it.item, palette: it.palette })
        .collect();
    if items.is_empty() {
        return None;
    }
    Some(Appearance { model: a.model, hash: a.hash, items })
}

pub fn appearance_to_snapshot(a: &Appearance) -> AppearanceSnapshot {
    let mut out = AppearanceSnapshot { model: a.model, hash: a.hash, ..AppearanceSnapshot::default() };
    let n = a.items.len().min(MAX_OUTFIT_ITEMS);
    out.count = n as u8;
    for (dst, src) in out.items[..n].iter_mut().zip(&a.items[..n]) {
        *dst = OutfitItemSnapshot { item: src.item, palette: src.palette };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearances_cross_the_shared_file_unchanged() {
        let items = vec![
            OutfitItem { item: 0x1111_2222, palette: 0x3333_4444 },
            OutfitItem { item: 0x5555_6666, palette: 0 },
        ];
        let a = Appearance { model: 0xabcd_ef01_2345_6789, hash: coop_proto::appearance_hash(0xabcd_ef01_2345_6789, &items), items };
        assert_eq!(snapshot_to_appearance(&appearance_to_snapshot(&a)), Some(a));
        assert_eq!(snapshot_to_appearance(&AppearanceSnapshot::default()), None);
    }

    #[test]
    fn a_full_64_item_appearance_crosses_the_shared_file_and_more_is_cut() {
        assert_eq!(MAX_OUTFIT_ITEMS, 64);
        assert_eq!(coop_ipc::MAX_OUTFIT_ITEMS, MAX_OUTFIT_ITEMS, "wire and shared-file caps agree");
        let model = 0xfbf1_dae4_1545_b75d;
        // Ascending hashes, as the title lists them: the upper half used to be dropped.
        let items: Vec<OutfitItem> = (0..64u32).map(|i| OutfitItem { item: 0x0300_0000 * (i + 1), palette: 0x44e2_1c90 }).collect();
        let a = Appearance { model, hash: coop_proto::appearance_hash(model, &items), items: items.clone() };
        let snap = appearance_to_snapshot(&a);
        assert_eq!(snap.count, 64);
        assert_eq!(snap.items[63].item, 0x0300_0000 * 64);
        assert_eq!(snapshot_to_appearance(&snap), Some(a));
        let mut more = items;
        more.push(OutfitItem { item: 7, palette: 0 });
        let snap = appearance_to_snapshot(&Appearance { model, hash: 1, items: more });
        assert_eq!(snap.count, 64, "never past the shared file's capacity");
    }

    #[test]
    fn states_cross_the_shared_file_unchanged() {
        let s = PlayerState {
            time_ms: 77,
            role: Protagonist::Secondary,
            flags: flag::IN_VEHICLE,
            gait: coop_proto::Gait::Sprint,
            position: [1.0, 2.0, 3.0],
            velocity: [4.0, 5.0, 6.0],
            heading: 1.5,
            health: 150,
            model: 0xabc,
            outfit: 0xdef,
            vehicle: coop_proto::VehicleState { model: 9, position: [7.0; 3], rotation: [0.1; 3], velocity: [2.0; 3], seat: -1 },
        };
        assert_eq!(snapshot_to_state(&state_to_snapshot(&s)), s);
    }

    #[test]
    fn rtt_is_smoothed_and_bounded() {
        let mut r = Rtt::default();
        r.add(-5.0);
        assert!(r.smooth.is_none());
        r.add(130.0);
        r.add(150.0);
        assert_eq!(r.min, Some(130.0));
        assert!((r.smooth.unwrap() - 132.5).abs() < 1e-9);
    }
}
