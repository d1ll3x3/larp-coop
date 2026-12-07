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
//! - Map waypoints: the local player's (from the shared file) is sent when it
//!   is set, moved more than [`WAYPOINT_MOVED_M`] or cleared, to a newcomer at
//!   once, and again every [`WAYPOINT_RESEND_MS`] (lost packets); the host
//!   relays each client's to the others, and every remote player's goes into
//!   their slot of the shared file for the DLL to mark on the map.
//! - Revives ([`crate::revive`]): when the local game says its player revived
//!   a downed partner, a `Revive` goes out (three times, 250 ms apart); the
//!   host relays it to the downed player, whose bridge bumps the counter its
//!   game follows.
//! - The people around the host (`COMBAT_MIRROR`): each new list the host's
//!   game writes (up to 12 combat and mission people) goes to every guest as
//!   `WorldNpcs`, at most every [`WORLD_NPCS_MS`]; a guest keeps the newest
//!   list for its game and drops it when the host has sent none for
//!   [`NPCS_STALE_MS`]. A guest's hits on them go to the host once each as
//!   `NpcHit`, and into the ring its game applies them from.
//! - Mission cash (`SHARE_CASH`, [`crate::reward`]): what the host's game
//!   shares goes to every guest as `PartyReward` (three times, 250 ms apart);
//!   a guest's bridge counts each once for its game to grant.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use coop_ipc::{
    ExplosionSnapshot,
    AppearanceSnapshot, BridgeToGame, Ipc, Liveness, MirrorNpcSnapshot, NpcHitSnapshot, OutfitItemSnapshot, PlayerSnapshot, SessionPhase,
    WaypointSnapshot, WorldSnapshot,
};
use coop_proto::interp::{DelayMode, Shown, Track};
use coop_proto::seal::{self, Header, Key, OpenError, ReplayGuard};
use coop_proto::{
    Appearance, HOST_ID, MAX_COORD, MAX_MIRROR_NPCS, MAX_OUTFIT_ITEMS, MAX_REMOTES, Member, Message, MirrorNpc, NEWCOMER, OutfitItem,
    PlayerState, Protagonist, Refusal, VERSION, WaypointState, WorldState, bot::Bot, flag, npc_flag, pose,
};

use crate::explosion::ExplosionRelay;
use crate::json::{self, Obj};
use crate::ownership::{self, VehicleRegistry};
use crate::wanted::PartyWanted;
use crate::world::HostClock;
use crate::revive::ReviveRelay;
use crate::reward::RewardRelay;

/// Synthetic sources (bot, fake position) send on this fixed cadence (20 Hz),
/// and a game source never stays silent longer than this.
pub const SEND_STATE_MS: f64 = 50.0;
/// A game source sends each new sample the moment it is read (the DLL samples
/// at 30 Hz), but never two within this gap: no bursts on a late read.
pub const SEND_STATE_MIN_GAP_MS: f64 = 30.0;
/// With more than [`CROWD_PLAYERS`] players in the session the gap widens to
/// 25 Hz, to keep every peer's upload well inside its budget.
pub const SEND_STATE_CROWD_GAP_MS: f64 = 40.0;
pub const CROWD_PLAYERS: usize = 4;
/// A paused game (its pause menu open) still sends its frozen player this
/// often (3 Hz): the others keep them, still, on their screens and maps.
pub const PAUSED_STATE_MS: f64 = 333.0;
pub const APPEARANCE_MS: f64 = 2000.0;
pub const PING_MS: f64 = 1000.0;
pub const WORLD_MS: f64 = 1000.0;
pub const HELLO_MS: f64 = 500.0;
pub const LOST_MS: f64 = 8000.0;
pub const IPC_WRITE_MS: f64 = 20.0;
/// Read game state at ~60 Hz so fresh DLL snapshots never sit waiting on the bridge.
pub const IPC_READ_MS: f64 = 16.0;
pub const STATUS_MS: f64 = 500.0;
pub const TRACK_LOG_MS: f64 = 100.0;
/// The DLL counts as alive while its heartbeat moved within this long.
pub const GAME_FRESH_MS: u64 = 1500;
/// A waypoint moved farther than this (m, on the map) is sent again at once.
pub const WAYPOINT_MOVED_M: f32 = 2.0;
/// The current waypoint (or its absence) is sent again this often (ms).
pub const WAYPOINT_RESEND_MS: f64 = 5000.0;
/// The host sends its people's newest list at most this often (ms, ~7 Hz).
pub const WORLD_NPCS_MS: f64 = 140.0;
/// A guest drops the host's list when none came for this long (ms).
pub const NPCS_STALE_MS: f64 = 2000.0;
/// Host: the street traffic goes out at most this often (5 Hz).
pub const WORLD_VEHICLES_MS: f64 = 200.0;
/// Guest: the host's traffic is dropped when no list came for this long (ms).
pub const TRAFFIC_STALE_MS: f64 = 2000.0;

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
    /// Standing at a fixed point (headless tests), with this map waypoint (if any).
    Fake { position: [f32; 3], waypoint: Option<[f32; 3]> },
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
    /// Share (host) or mirror (guest) the combat and mission people.
    pub combat_mirror: bool,
    /// Share (host) or take (guest) positive mission cash.
    pub share_cash: bool,
    /// Share (host) or mirror (guest) the street traffic and passers-by;
    /// a guest also empties its own streets near the host. Both ends must allow it.
    pub world_traffic: bool,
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
    world_npcs_sent: u64,
    world_npcs_recv: u64,
    world_vehicles_sent: u64,
    world_vehicles_recv: u64,
    npc_hits_sent: u64,
    npc_hits_recv: u64,
    party_rewards_recv: u64,
    explosions_sent: u64,
    explosions_recv: u64,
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
    /// Their map waypoint, as last heard.
    waypoint: WaypointState,
}

impl Remote {
    fn new(name: String, role: Protagonist, delay: DelayMode) -> Remote {
        Remote { name, role, track: Track::with_mode(delay), shown: None, appearance: None, waypoint: WaypointState::CLEARED }
    }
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
    /// The local waypoint as last sent (`None`: never, or to be sent at once).
    last_sent_waypoint: Option<WaypointState>,
    bridge_heartbeat: u64,
    /// Host: authoritative network vehicle registry and ownership table.
    vehicles: VehicleRegistry,
    /// The network id of the local player's vehicle (0: none or unknown), for the game.
    local_net_id: u16,
    /// The game published a new sample of the local player since the last state sent.
    fresh_sample: bool,
    /// The game's heartbeat and local sample time as last read.
    last_game_heartbeat: u64,
    last_sample_ms: u32,
    /// Revives sent for the local game and received for it.
    revive: ReviveRelay,
    /// Explosions the local game saw (sent) and the other games saw (shown here).
    explosions: ExplosionRelay,
    /// Host: the party's shared wanted level, and the level last sent.
    party: PartyWanted,
    party_sent: Option<u8>,
    /// Guest: the host's clock, moved on to now for the local game.
    host_clock: HostClock,
    /// Host: the number of the next `WorldVehicles`, the game's list last sent, and when.
    traffic_seq: u16,
    traffic_sent_seq: Option<u32>,
    traffic_sent_ms: f64,
    /// Guest: the host's newest traffic, its number, when it came, and the
    /// counter the local game follows.
    traffic: Vec<coop_proto::TrafficVehicle>,
    traffic_last_seq: Option<u16>,
    traffic_heard: f64,
    traffic_counter: u32,
    /// Mission cash shared by the host's game, or taken for a guest's.
    reward: RewardRelay,
    /// Host: the number of the next `WorldNpcs`, the game's list last sent, and when.
    npc_seq: u16,
    npcs_sent_seq: Option<u32>,
    npcs_sent_ms: f64,
    /// Guest: the host's newest list, its number, when it came, and the
    /// counter the local game follows.
    npcs: Vec<MirrorNpc>,
    npcs_last_seq: Option<u16>,
    npcs_heard: f64,
    npcs_counter: u32,
    /// Guest: the local game's hit counter as last seen, and the hits to send.
    hits_seen: Option<u32>,
    hits_out: Vec<NpcHitSnapshot>,
    /// Host: the guests' hits for the local game (a ring), and their counter.
    hits_in: [(u8, NpcHitSnapshot); coop_ipc::MAX_NPC_HITS],
    hits_in_seq: u32,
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
    waypoint: f64,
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
            last_sent_waypoint: None,
            bridge_heartbeat: 0,
            vehicles: VehicleRegistry::default(),
            local_net_id: 0,
            fresh_sample: false,
            last_game_heartbeat: 0,
            last_sample_ms: 0,
            revive: ReviveRelay::default(),
            explosions: ExplosionRelay::default(),
            party: PartyWanted::default(),
            party_sent: None,
            host_clock: HostClock::default(),
            traffic_seq: 1,
            traffic_sent_seq: None,
            traffic_sent_ms: f64::MIN,
            traffic: Vec::new(),
            traffic_last_seq: None,
            traffic_heard: f64::MIN,
            traffic_counter: 0,
            reward: RewardRelay::starting_at(seal::new_run()),
            npc_seq: 1,
            npcs_sent_seq: None,
            npcs_sent_ms: f64::MIN,
            npcs: Vec::new(),
            npcs_last_seq: None,
            npcs_heard: f64::MIN,
            npcs_counter: 0,
            hits_seen: None,
            hits_out: Vec::new(),
            hits_in: [(0, NpcHitSnapshot::default()); coop_ipc::MAX_NPC_HITS],
            hits_in_seq: 0,
            bot,
            follow: coop_proto::bot::Follow::default(),
            follow_ms: f64::MIN,
            track_log,
            timers: Timers {
                state: f64::MIN,
                appearance: f64::MIN,
                waypoint: f64::MIN,
                ping: f64::MIN,
                world: f64::MIN,
                hello: f64::MIN,
                ..Timers::default()
            },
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
            Message::State { player, mut state } => {
                if player != id {
                    // A client speaks for itself only.
                    self.stats.decode_errors += 1;
                    return;
                }
                self.vehicles.observe(id, &mut state, now);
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
            Message::Waypoint { player, waypoint } => {
                if player != id {
                    self.stats.decode_errors += 1;
                    return;
                }
                if let Some(r) = self.remotes.get_mut(&id) {
                    log_waypoint(&r.name, &r.waypoint, &waypoint);
                    r.waypoint = waypoint;
                }
                let others: Vec<SocketAddr> = self.peers.iter().filter(|p| p.id != id).map(|p| p.addr).collect();
                for to in others {
                    self.send(to, &Message::Waypoint { player: id, waypoint });
                }
            }
            Message::Revive { from: by, target, seq } => {
                if by != id {
                    self.stats.decode_errors += 1;
                    return;
                }
                if target == HOST_ID {
                    if self.revive.accept(by, seq) {
                        tracing::info!(by = %self.peers[index].name, "revived by a partner");
                    }
                } else if let Some(to) = self.peers.iter().find(|p| p.id == target && p.id != id).map(|p| p.addr) {
                    self.send(to, &Message::Revive { from: by, target, seq });
                }
            }
            Message::Explosion { from, seq, position, exp_type } => {
                if from != id {
                    // A guest speaks for its own explosions only.
                    self.stats.decode_errors += 1;
                    return;
                }
                let now = self.now();
                if self.explosions.accept(from, seq, ExplosionSnapshot { position, exp_type }, true, now) {
                    self.stats.explosions_recv += 1;
                }
            }
            Message::NpcHit { npc_id, damage, weapon } => {
                if !self.config.combat_mirror {
                    return;
                }
                self.stats.npc_hits_recv += 1;
                self.hits_in_seq = self.hits_in_seq.wrapping_add(1);
                self.hits_in[coop_ipc::hit_slot(self.hits_in_seq)] = (id, NpcHitSnapshot { npc_id, damage, weapon });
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
                self.vehicles.release_player(p.id);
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
                self.remotes.insert(id, Remote::new(name.clone(), role, self.config.delay));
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
        // Waypoints at once, not up to WAYPOINT_RESEND_MS later: the host's
        // (set or cleared), and every other player's that is set.
        if let Some(waypoint) = self.local_waypoint() {
            self.send(from, &Message::Waypoint { player: HOST_ID, waypoint });
        }
        let marked: Vec<(u8, WaypointState)> =
            self.remotes.iter().filter(|(rid, r)| **rid != id && r.waypoint.active).map(|(rid, r)| (*rid, r.waypoint)).collect();
        for (rid, waypoint) in marked {
            self.send(from, &Message::Waypoint { player: rid, waypoint });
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
                self.last_sent_waypoint = None;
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
                let r = self.remotes.entry(player).or_insert_with(|| Remote::new(format!("player {player}"), state.role, delay));
                r.track.push(state, now);
            }
            Message::Appearance { player, appearance } => {
                if Some(player) == self.my_id {
                    return;
                }
                let delay = self.config.delay;
                let r = self.remotes.entry(player).or_insert_with(|| Remote::new(format!("player {player}"), Protagonist::Any, delay));
                r.appearance = Some(appearance);
            }
            Message::Waypoint { player, waypoint } => {
                if Some(player) == self.my_id {
                    return;
                }
                let delay = self.config.delay;
                let r = self.remotes.entry(player).or_insert_with(|| Remote::new(format!("player {player}"), Protagonist::Any, delay));
                log_waypoint(&r.name, &r.waypoint, &waypoint);
                r.waypoint = waypoint;
            }
            Message::Revive { from, target, seq } => {
                if Some(target) == self.my_id && Some(from) != self.my_id && self.revive.accept(from, seq) {
                    let by = self.remotes.get(&from).map_or_else(|| format!("player {from}"), |r| r.name.clone());
                    tracing::info!(%by, "revived by a partner");
                }
            }
            Message::Explosion { from, seq, position, exp_type } => {
                let now = self.now();
                if Some(from) != self.my_id && self.explosions.accept(from, seq, ExplosionSnapshot { position, exp_type }, false, now) {
                    self.stats.explosions_recv += 1;
                }
            }
            Message::WorldNpcs { seq, npcs } => {
                if !self.config.combat_mirror {
                    return;
                }
                self.stats.world_npcs_recv += 1;
                if newer_list(self.npcs_last_seq, seq) {
                    self.npcs_last_seq = Some(seq);
                    self.npcs = npcs;
                    self.npcs_heard = now;
                    self.npcs_counter = self.npcs_counter.wrapping_add(1);
                }
            }
            Message::PartyReward { seq, amount } => {
                if self.config.share_cash && self.reward.accept(seq, amount) {
                    self.stats.party_rewards_recv += 1;
                    tracing::info!(amount, "mission cash shared by the host");
                }
            }
            Message::World(w) => {
                self.world_target = Some(w);
                self.host_clock.receive(w, now);
            }
            Message::WorldVehicles { seq, vehicles } => {
                if !self.config.world_traffic {
                    return;
                }
                self.stats.world_vehicles_recv += 1;
                if newer_list(self.traffic_last_seq, seq) {
                    self.traffic_last_seq = Some(seq);
                    self.traffic = vehicles;
                    self.traffic_heard = now;
                    self.traffic_counter = self.traffic_counter.wrapping_add(1);
                }
            }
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
                // Nothing of the host's world is followed any more.
                self.host_clock.forget();
                self.world_target = None;
                self.traffic.clear();
                self.traffic_counter = self.traffic_counter.wrapping_add(1);
            }
            Message::Hello { .. } | Message::NpcHit { .. } => self.stats.decode_errors += 1,
        }
    }

    fn ensure_remote(&mut self, id: u8, name: &str, role: Protagonist) {
        let delay = self.config.delay;
        let r = self.remotes.entry(id).or_insert_with(|| Remote::new(name.to_string(), role, delay));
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

    /// The local player's map waypoint, when known: from the game (while it
    /// is live and in the world), or the headless `--fake-waypoint`; a bot has none.
    fn local_waypoint(&self) -> Option<WaypointState> {
        match &self.config.source {
            Source::Game => {
                let g = self.game.filter(|g| self.game_fresh && g.local_valid != 0)?;
                Some(snapshot_to_waypoint(&g.local_waypoint))
            }
            Source::Fake { waypoint, .. } => Some(waypoint.map_or(WaypointState::CLEARED, WaypointState::at)),
            Source::Bot { .. } => None,
        }
    }

    /// The local waypoint, when it is to be sent now (see [`waypoint_due`]).
    fn waypoint_to_send(&mut self, now: f64) -> Option<WaypointState> {
        let current = self.local_waypoint()?;
        if !waypoint_due(&current, self.last_sent_waypoint.as_ref(), self.timers.waypoint, now) {
            return None;
        }
        if self.last_sent_waypoint.is_none_or(|last| current.differs(&last, WAYPOINT_MOVED_M)) {
            if current.active {
                tracing::info!(at = ?current.position, "local map waypoint shared");
            } else if self.last_sent_waypoint.is_some_and(|l| l.active) {
                tracing::info!("local map waypoint cleared");
            }
        }
        self.last_sent_waypoint = Some(current);
        self.timers.waypoint = now;
        Some(current)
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
            Source::Fake { position, .. } => Some(PlayerState {
                time_ms,
                role: self.my_role,
                flags: flag::SYNTHETIC,
                position,
                health: 200,
                health_pct: 100,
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
                wind_speed: w.wind_speed,
                wind_dir: w.wind_dir,
                rain_level: w.rain_level,
                party_wanted: self.party.level(),
                traffic_enabled: self.config.world_traffic,
            });
        }
        // Headless: a clock from the wall time, so the World message is
        // exercised end to end in tests.
        matches!(self.config.source, Source::Fake { .. }).then(|| {
            let s = unix_ms() / 1000;
            WorldState {
                hour: ((s / 3600) % 24) as u8,
                minute: ((s / 60) % 60) as u8,
                second: (s % 60) as u8,
                rain_level: -1.0,
                party_wanted: self.party.level(),
                traffic_enabled: self.config.world_traffic,
                ..WorldState::default()
            }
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
        self.send_revives(now);
        self.send_explosions(now);
        self.send_rewards(now);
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

    /// Players in the session, this one included.
    fn players(&self) -> usize {
        1 + if self.host { self.peers.len() } else { self.remotes.len() }
    }

    /// Whether the local state goes out now. A game source sends each fresh
    /// sample at once (read every [`IPC_READ_MS`], so it leaves within a few
    /// ms of the DLL writing it, instead of waiting on a timer that beats
    /// against the DLL's own 30 Hz), at most one per [`SEND_STATE_MIN_GAP_MS`]
    /// ([`SEND_STATE_CROWD_GAP_MS`] in a crowd) and at least one per
    /// [`SEND_STATE_MS`]. Synthetic sources keep their fixed cadence.
    fn state_due(&mut self, now: f64) -> bool {
        if !matches!(self.config.source, Source::Game) {
            return Self::due(&mut self.timers.state, now, SEND_STATE_MS);
        }
        let paused = self.game.is_some_and(|g| self.game_fresh && g.local_valid != 0 && g.local.pose_flags & pose::PAUSED != 0);
        let go = game_state_due(self.fresh_sample, now - self.timers.state, self.players(), paused);
        if go {
            self.timers.state = now;
            self.fresh_sample = false;
        }
        go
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
            self.vehicles.release_player(p.id);
        }
        let to: Vec<SocketAddr> = self.peers.iter().map(|p| p.addr).collect();
        if to.is_empty() {
            // Alone again: the party is just the host.
            self.party.reset();
            self.party_sent = None;
            return;
        }
        if self.state_due(now)
            && let Some(mut state) = self.local_state()
        {
            self.vehicles.observe(HOST_ID, &mut state, now);
            self.local_net_id = if state.has(flag::IN_VEHICLE) { state.vehicle.net_id } else { 0 };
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
        // The party's wanted level: the host's own and the guests' within range.
        let host_wanted = self.game.filter(|g| self.game_fresh && g.local_valid != 0).map_or((0, None), |g| (g.local.wanted_level, Some(g.local.position)));
        let host_wanted = if matches!(self.config.source, Source::Game) { host_wanted } else { (0, None) };
        let guests: Vec<(u8, Option<[f32; 3]>)> = self.remotes.values().filter_map(|r| r.track.newest()).map(|s| (s.wanted, Some(s.position))).collect();
        let party = self.party.step(host_wanted, &guests, now);
        let party_changed = self.party_sent.is_some_and(|p| p != party);
        if party_changed {
            tracing::info!(level = party, "the party's wanted level changed");
        }
        if (Self::due(&mut self.timers.world, now, WORLD_MS) || party_changed)
            && let Some(w) = self.local_world()
        {
            self.party_sent = Some(w.party_wanted);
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
        if let Some(waypoint) = self.waypoint_to_send(now) {
            let msg = Message::Waypoint { player: HOST_ID, waypoint };
            for addr in &to {
                self.send(*addr, &msg);
            }
        }
        if let Some(npcs) = self.npcs_to_send(now) {
            let msg = Message::WorldNpcs { seq: self.npc_seq, npcs };
            self.npc_seq = self.npc_seq.wrapping_add(1);
            for addr in &to {
                self.send(*addr, &msg);
                self.stats.world_npcs_sent += 1;
            }
        }
        if let Some(vehicles) = self.traffic_to_send(now) {
            let msg = Message::WorldVehicles { seq: self.traffic_seq, vehicles };
            self.traffic_seq = self.traffic_seq.wrapping_add(1);
            for addr in &to {
                self.send(*addr, &msg);
                self.stats.world_vehicles_sent += 1;
            }
        }
    }

    /// Host: the game's newest street traffic, when it is to be sent now (a
    /// new list, at most every [`WORLD_VEHICLES_MS`]).
    fn traffic_to_send(&mut self, now: f64) -> Option<Vec<coop_proto::TrafficVehicle>> {
        if !self.config.world_traffic || !matches!(self.config.source, Source::Game) {
            return None;
        }
        let g = self.game.filter(|g| self.game_fresh && g.local_valid != 0)?;
        if Some(g.traffic_seq) == self.traffic_sent_seq || now - self.traffic_sent_ms < WORLD_VEHICLES_MS {
            return None;
        }
        self.traffic_sent_seq = Some(g.traffic_seq);
        self.traffic_sent_ms = now;
        Some(snapshots_to_traffic(&g.traffic[..usize::from(g.traffic_count).min(coop_proto::MAX_TRAFFIC)]))
    }

    /// Host: the game's newest list of people, when it is to be sent now (a
    /// new list, at most every [`WORLD_NPCS_MS`]).
    fn npcs_to_send(&mut self, now: f64) -> Option<Vec<MirrorNpc>> {
        if !self.config.combat_mirror || !matches!(self.config.source, Source::Game) {
            return None;
        }
        let g = self.game.filter(|g| self.game_fresh && g.local_valid != 0)?;
        if Some(g.mirror_npcs_seq) == self.npcs_sent_seq || now - self.npcs_sent_ms < WORLD_NPCS_MS {
            return None;
        }
        self.npcs_sent_seq = Some(g.mirror_npcs_seq);
        self.npcs_sent_ms = now;
        Some(snapshots_to_npcs(&g.mirror_npcs[..usize::from(g.mirror_npcs_count).min(MAX_MIRROR_NPCS)]))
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
        if self.state_due(now)
            && let (Some(id), Some(state)) = (self.my_id, self.local_state())
        {
            self.local_net_id = ownership::infer_local_net_id(&state, self.remotes.values().filter_map(|r| r.track.newest()));
            self.send(server, &Message::State { player: id, state });
        }
        if let (Some(id), Some(app)) = (self.my_id, self.local_appearance())
            && (app.hash != self.last_sent_appearance_hash || Self::due(&mut self.timers.appearance, now, APPEARANCE_MS))
        {
            self.last_sent_appearance_hash = app.hash;
            self.timers.appearance = now;
            self.send(server, &Message::Appearance { player: id, appearance: app });
        }
        if let Some(id) = self.my_id
            && let Some(waypoint) = self.waypoint_to_send(now)
        {
            self.send(server, &Message::Waypoint { player: id, waypoint });
        }
        if Self::due(&mut self.timers.ping, now, PING_MS) {
            let t = self.clock();
            self.send(server, &Message::Ping(t));
        }
        for hit in std::mem::take(&mut self.hits_out) {
            self.send(server, &Message::NpcHit { npc_id: hit.npc_id, damage: hit.damage, weapon: hit.weapon });
            self.stats.npc_hits_sent += 1;
        }
        if !self.npcs.is_empty() && now - self.npcs_heard > NPCS_STALE_MS {
            tracing::info!("the host's people are no longer shared: mirrors dropped");
            self.npcs.clear();
            self.npcs_counter = self.npcs_counter.wrapping_add(1);
        }
        if !self.traffic.is_empty() && now - self.traffic_heard > TRAFFIC_STALE_MS {
            tracing::info!("the host's street traffic is no longer shared: mirrors dropped");
            self.traffic.clear();
            self.traffic_counter = self.traffic_counter.wrapping_add(1);
        }
    }

    /// Host: the shared mission cash due now, to every guest.
    fn send_rewards(&mut self, now: f64) {
        if !self.host || self.reward.pending() == 0 {
            return;
        }
        let due = self.reward.due(now);
        let to: Vec<SocketAddr> = self.peers.iter().map(|p| p.addr).collect();
        for o in due {
            for addr in &to {
                self.send(*addr, &Message::PartyReward { seq: o.seq, amount: o.amount });
            }
        }
    }

    /// The revives due now, to the downed player (host) or to the host (client).
    /// The explosion sends due now: a guest's own to the host; the host's own,
    /// and the guests' it relays, to every guest but the one it came from.
    fn send_explosions(&mut self, now: f64) {
        if self.explosions.pending() == 0 {
            return;
        }
        let due = self.explosions.due(now);
        if !self.host && self.phase != SessionPhase::Joined {
            return;
        }
        for o in due {
            let msg = Message::Explosion { from: o.from, seq: o.seq, position: o.explosion.position, exp_type: o.explosion.exp_type };
            let to: Vec<SocketAddr> = if self.host {
                self.peers.iter().filter(|p| Some(p.id) != o.skip).map(|p| p.addr).collect()
            } else {
                self.server.into_iter().collect()
            };
            for addr in to {
                self.send(addr, &msg);
                self.stats.explosions_sent += 1;
            }
        }
    }

    fn send_revives(&mut self, now: f64) {
        if self.revive.pending() == 0 {
            return;
        }
        let due = self.revive.due(now);
        let Some(from) = self.my_id.filter(|_| self.host || self.phase == SessionPhase::Joined) else {
            if !due.is_empty() {
                tracing::warn!("a revive could not be sent: not in a session");
            }
            return;
        };
        for o in due {
            let msg = Message::Revive { from, target: o.target, seq: o.seq };
            let to = if self.host { self.peers.iter().find(|p| p.id == o.target).map(|p| p.addr) } else { self.server };
            match to {
                Some(addr) => self.send(addr, &msg),
                None => tracing::debug!(target = o.target, "a revive for a player not in the session"),
            }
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
        // A new heartbeat carrying a new sample of the local player: sent at once.
        if g.game_heartbeat != self.last_game_heartbeat {
            self.last_game_heartbeat = g.game_heartbeat;
            if g.local_valid != 0 && g.local.time_ms != self.last_sample_ms {
                self.last_sample_ms = g.local.time_ms;
                self.fresh_sample = true;
            }
        }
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
        if self.game_fresh {
            let me = if self.host { Some(HOST_ID) } else { self.my_id };
            if let Some(me) = me {
                let fresh = self.explosions.observe_local(me, g.explosion_seq, &g.explosions, now);
                if !fresh.is_empty() {
                    tracing::debug!(count = fresh.len(), "the local game saw explosion(s): shown to the others with zero damage");
                }
            }
            if let Some(out) = self.revive.observe_local(g.revive_target_seq, g.revive_target_player, now) {
                let name = self.remotes.get(&out.target).map_or_else(|| format!("player {}", out.target), |r| r.name.clone());
                tracing::info!(target = %name, "the local player revived a partner");
            }
            if self.host && self.config.share_cash {
                for o in self.reward.observe_local(g.party_reward_seq, g.party_reward_amount, now) {
                    tracing::info!(amount = o.amount, guests = self.peers.len(), "mission cash shared with the guests");
                }
            }
            if !self.host && self.config.combat_mirror {
                for (_, slot) in coop_ipc::new_hits(self.hits_seen, g.npc_hit_seq) {
                    if self.phase == SessionPhase::Joined && g.npc_hits[slot].npc_id != 0 {
                        self.hits_out.push(g.npc_hits[slot]);
                    }
                }
                self.hits_seen = Some(g.npc_hit_seq);
            }
        } else {
            self.revive.forget_local();
            self.explosions.forget_local();
            self.reward.forget_local();
            self.hits_seen = None;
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
        if self.config.combat_mirror {
            b.flags |= coop_ipc::flags::COMBAT_MIRROR;
        }
        if self.config.share_cash {
            b.flags |= coop_ipc::flags::SHARE_CASH;
        }
        b.mirror_npcs_seq = self.npcs_counter;
        b.mirror_npcs_count = self.npcs.len().min(MAX_MIRROR_NPCS) as u8;
        b.local_vehicle_net_id = self.local_net_id;
        (b.explosion_seq, b.explosions, b.explosion_from) = self.explosions.received();
        for (dst, src) in b.mirror_npcs.iter_mut().zip(&self.npcs) {
            *dst = npc_to_snapshot(src);
        }
        b.npc_hit_seq = self.hits_in_seq;
        for (k, (from, hit)) in self.hits_in.iter().enumerate() {
            b.npc_hits[k] = *hit;
            b.npc_hit_from[k] = *from;
        }
        (b.party_reward_seq, b.party_reward_amount) = self.reward.received();
        if self.config.beside && !self.host {
            b.flags |= coop_ipc::flags::BESIDE_HOST;
        }
        b.interp_delay_ms = self.interp_delay_ms().round().clamp(0.0, 65535.0) as u16;
        b.party_wanted = if self.host { self.party.level() } else { self.world_target.map_or(0, |w| w.party_wanted) };
        // Street traffic: the host's own switch; a guest's and the host's together.
        let traffic_on = self.config.world_traffic && (self.host || self.world_target.is_some_and(|w| w.traffic_enabled));
        if traffic_on {
            b.flags |= coop_ipc::flags::WORLD_TRAFFIC;
        }
        if !self.host {
            b.traffic_seq = self.traffic_counter;
            b.traffic_count = self.traffic.len().min(coop_ipc::MAX_TRAFFIC) as u8;
            for (dst, src) in b.traffic.iter_mut().zip(&self.traffic) {
                *dst = traffic_to_snapshot(src);
            }
        }
        // The host's clock moved on to now (half the round trip included).
        let one_way = self.server_rtt.smooth.unwrap_or(0.0) / 2.0;
        if let Some(w) = self.host_clock.now(now, one_way).filter(|_| !self.host) {
            b.world_target = WorldSnapshot {
                hour: w.hour,
                minute: w.minute,
                second: w.second,
                valid: 1,
                weather: w.weather,
                weather_next: w.weather_next,
                weather_mix: w.weather_mix,
                wind_speed: w.wind_speed,
                wind_dir: w.wind_dir,
                rain_level: w.rain_level,
                snow_level: 0.0,
            };
            if self.config.clock_sync {
                b.flags |= coop_ipc::flags::CLOCK_SYNC;
            }
        }
        b.rtt_ms = self.rtt_ms().map_or(0, |r| r.round() as u32);
        b.revive_received_seq = self.revive.received();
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
            slot.waypoint = waypoint_to_snapshot(&r.waypoint);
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
                    .raw("lateness_p90_ms", r.track.lateness_p90().map_or("null".into(), json::num))
                    .raw("waypoint", if r.waypoint.active { json::vec3(r.waypoint.position) } else { "null".into() });
                o = match r.shown {
                    Some((st, how)) => o
                        .raw("shown_pos", json::vec3(st.position))
                        .str("how", shown_name(how))
                        .int("model", st.model)
                        .bool("in_vehicle", st.has(flag::IN_VEHICLE))
                        .int("vehicle_model", st.vehicle.model)
                        .int("vehicle_net_id", st.vehicle.net_id)
                        .str("vehicle_kind", st.vehicle.kind.name())
                        .int("weapon", st.weapon)
                        .int("shots", st.shots)
                        .int("health_pct", st.health_pct)
                        .int("pose", st.pose)
                        .bool("paused", st.posed(pose::PAUSED)),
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
            .int("revives_received", u64::from(self.revive.received()))
            .int("world_npcs_sent", s.world_npcs_sent)
            .int("world_npcs_recv", s.world_npcs_recv)
            .int("mirror_npcs", self.npcs.len() as u64)
            .int("net_vehicles", self.vehicles.len() as u64)
            .int("explosions_sent", s.explosions_sent)
            .int("world_vehicles_sent", s.world_vehicles_sent)
            .int("world_vehicles_recv", s.world_vehicles_recv)
            .int("traffic_vehicles", self.traffic.len() as u64)
            .int("party_wanted", if self.host { self.party.level() } else { self.world_target.map_or(0, |w| w.party_wanted) })
            .int("explosions_recv", s.explosions_recv)
            .int("local_vehicle_net_id", self.local_net_id)
            .int("npc_hits_sent", s.npc_hits_sent)
            .int("npc_hits_recv", s.npc_hits_recv)
            .int("party_rewards_shared", self.reward.shared().0)
            .int("party_reward_shared_total", self.reward.shared().1)
            .int("party_rewards_recv", s.party_rewards_recv)
            .int("party_reward_recv_total", u64::from(self.reward.received().1))
            .raw("last_remote_pos", last_remote.map_or("null".into(), json::vec3))
            .raw("remotes", json::array(remotes))
            .raw("peers", json::array(peers))
            .bool("game_fresh", self.game_fresh)
            .raw(
                "local_waypoint",
                self.local_waypoint().filter(|w| w.active).map_or("null".into(), |w| json::vec3(w.position)),
            )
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
                        ("combat_mirror", self.config.combat_mirror),
                        ("share_cash", self.config.share_cash),
                        ("world_traffic", self.config.world_traffic),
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
        Shown::Boundary => "boundary",
    }
}

fn log_waypoint(name: &str, was: &WaypointState, now: &WaypointState) {
    if now.differs(was, WAYPOINT_MOVED_M) {
        if now.active {
            tracing::info!(%name, at = ?now.position, "map waypoint");
        } else {
            tracing::info!(%name, "map waypoint cleared");
        }
    }
}

/// Whether the local waypoint `current` is sent now: never sent yet, set or
/// cleared since, moved more than [`WAYPOINT_MOVED_M`], or the last send was
/// [`WAYPOINT_RESEND_MS`] ago (`sent_ms`).
pub fn waypoint_due(current: &WaypointState, last: Option<&WaypointState>, sent_ms: f64, now: f64) -> bool {
    last.is_none_or(|l| current.differs(l, WAYPOINT_MOVED_M)) || now - sent_ms >= WAYPOINT_RESEND_MS
}

/// Whether a list numbered `seq` is newer than the last taken (`None`: any
/// is); the numbers wrap, so "newer" is within half the range ahead.
/// The game's traffic as sent: vehicles without a number or model, or off
/// the map, are dropped (the wire refuses them).
pub fn snapshots_to_traffic(list: &[coop_ipc::TrafficSnapshot]) -> Vec<coop_proto::TrafficVehicle> {
    let ok = |v: [f32; 3], bound: f32| v.iter().all(|c| c.is_finite() && c.abs() <= bound);
    list.iter()
        .filter(|t| t.id != 0 && t.model != 0 && ok(t.position, MAX_COORD) && ok(t.rotation, 10.0) && ok(t.velocity, 500.0))
        .take(coop_proto::MAX_TRAFFIC)
        .map(|t| coop_proto::TrafficVehicle {
            id: t.id,
            model: t.model,
            kind: coop_proto::VehicleKind::from_u8(t.kind).unwrap_or_default(),
            flags: t.flags & coop_proto::traffic_flag::KNOWN,
            position: t.position,
            rotation: t.rotation,
            velocity: t.velocity,
        })
        .collect()
}

pub fn traffic_to_snapshot(t: &coop_proto::TrafficVehicle) -> coop_ipc::TrafficSnapshot {
    coop_ipc::TrafficSnapshot {
        model: t.model,
        position: t.position,
        rotation: t.rotation,
        velocity: t.velocity,
        id: t.id,
        kind: t.kind as u8,
        flags: t.flags,
    }
}

pub fn newer_list(last: Option<u16>, seq: u16) -> bool {
    last.is_none_or(|l| {
        let ahead = seq.wrapping_sub(l);
        ahead != 0 && ahead < 0x8000
    })
}

/// The people the DLL wrote, as the wire takes them: a person with id 0, a
/// position off the map or non-finite numbers is dropped; unknown flags too.
pub fn snapshots_to_npcs(snaps: &[MirrorNpcSnapshot]) -> Vec<MirrorNpc> {
    snaps
        .iter()
        .filter(|n| n.id != 0 && n.heading.is_finite() && n.position.iter().all(|c| c.is_finite() && c.abs() <= MAX_COORD))
        .take(MAX_MIRROR_NPCS)
        .map(|n| MirrorNpc {
            id: n.id,
            model: n.model,
            position: n.position,
            heading: n.heading,
            weapon: n.weapon,
            health_pct: n.health_pct.min(100),
            flags: n.flags & npc_flag::KNOWN,
        })
        .collect()
}

pub fn npc_to_snapshot(n: &MirrorNpc) -> MirrorNpcSnapshot {
    MirrorNpcSnapshot {
        model: n.model,
        position: n.position,
        heading: n.heading,
        weapon: n.weapon,
        id: n.id,
        health_pct: n.health_pct,
        flags: n.flags,
    }
}

/// The waypoint the DLL wrote: kept only while active, finite and on the map.
pub fn snapshot_to_waypoint(w: &WaypointSnapshot) -> WaypointState {
    w.get().filter(|p| p.iter().all(|c| c.abs() <= MAX_COORD)).map_or(WaypointState::CLEARED, WaypointState::at)
}

pub fn waypoint_to_snapshot(w: &WaypointState) -> WaypointSnapshot {
    if w.active { WaypointSnapshot::at(w.position) } else { WaypointSnapshot::default() }
}

/// Whether a game source sends now: `fresh` a new sample was read since the
/// last send, `since_ms` ago; `players` in the session (this one included).
pub fn game_state_due(fresh: bool, since_ms: f64, players: usize, paused: bool) -> bool {
    if paused {
        // Nothing moves: a calm [`PAUSED_STATE_MS`] keeps the player in every game.
        return since_ms >= PAUSED_STATE_MS;
    }
    let gap = if players > CROWD_PLAYERS { SEND_STATE_CROWD_GAP_MS } else { SEND_STATE_MIN_GAP_MS };
    (fresh && since_ms >= gap) || since_ms >= SEND_STATE_MS
}

pub fn snapshot_to_state(s: &PlayerSnapshot) -> PlayerState {
    let finite = |v: [f32; 3]| if v.iter().all(|c| c.is_finite()) { v } else { [0.0; 3] };
    // An aim point the wire would refuse is no aim at all.
    let aim_ok = s.aim_at.iter().all(|c| c.is_finite() && c.abs() <= MAX_COORD);
    let mut bits = s.pose_flags & pose::KNOWN;
    if !aim_ok {
        bits &= !pose::AIMING;
    }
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
            kind: coop_proto::VehicleKind::from_u8(s.vehicle.kind).unwrap_or_default(),
            net_id: s.vehicle.net_id,
        },
        weapon: s.weapon,
        shots: s.shots,
        health_pct: s.health_pct.min(100),
        pose: bits,
        aim_at: if bits & pose::AIMING != 0 { s.aim_at } else { [0.0; 3] },
        revive_state: coop_proto::RevivePhase::from_u8(s.revive_state).unwrap_or_default(),
        revive_progress: s.revive_progress.min(100),
        reviver: s.reviver(),
        reviving: s.reviving(),
        wanted: s.wanted_level.min(coop_proto::MAX_WANTED),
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
            kind: s.vehicle.kind as u8,
            net_id: s.vehicle.net_id,
        },
        pose_flags: s.pose,
        weapon: s.weapon,
        shots: s.shots,
        health_pct: s.health_pct,
        aim_at: s.aim_at,
        revive_state: s.revive_state as u8,
        revive_progress: s.revive_progress,
        reviver_id: s.reviver.map_or(0, |p| p.saturating_add(1)),
        reviving_id: s.reviving.map_or(0, |p| p.saturating_add(1)),
        wanted_level: s.wanted,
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
    fn street_traffic_crosses_the_shared_file_and_bad_vehicles_are_dropped() {
        let good = coop_ipc::TrafficSnapshot {
            model: 0xabc,
            position: [1.0, 2.0, 3.0],
            rotation: [0.0, 0.1, 2.0],
            velocity: [5.0, 0.0, 0.0],
            id: 7,
            kind: coop_ipc::vehicle_kind::BIKE,
            flags: coop_ipc::traffic_flag::OCCUPIED | 0x80,
        };
        let sent = snapshots_to_traffic(&[
            good,
            coop_ipc::TrafficSnapshot { id: 0, ..good },
            coop_ipc::TrafficSnapshot { model: 0, ..good },
            coop_ipc::TrafficSnapshot { position: [f32::NAN, 0.0, 0.0], ..good },
            coop_ipc::TrafficSnapshot { velocity: [900.0, 0.0, 0.0], ..good },
        ]);
        assert_eq!(sent.len(), 1, "only the good one");
        assert_eq!((sent[0].kind, sent[0].flags), (coop_proto::VehicleKind::Bike, coop_proto::traffic_flag::OCCUPIED), "unknown flags dropped");
        let back = traffic_to_snapshot(&sent[0]);
        assert_eq!(back, coop_ipc::TrafficSnapshot { flags: coop_ipc::traffic_flag::OCCUPIED, ..good });
        // What reaches the wire decodes again, and never more than the cap.
        let many = snapshots_to_traffic(&[good; 20]);
        assert_eq!(many.len(), coop_proto::MAX_TRAFFIC);
        let msg = Message::WorldVehicles { seq: 1, vehicles: many };
        let (k, b) = msg.encode();
        assert_eq!(Message::decode(k, &b), Some(msg));
    }

    #[test]
    fn a_paused_game_keeps_sending_its_frozen_player_at_3_hz() {
        // Paused: a fresh-looking sample (its clock moves on) still waits for PAUSED_STATE_MS.
        assert!(!game_state_due(true, 100.0, 2, true));
        assert!(!game_state_due(false, PAUSED_STATE_MS - 1.0, 2, true));
        assert!(game_state_due(false, PAUSED_STATE_MS, 2, true));
        let per_s = 1000.0 / PAUSED_STATE_MS;
        assert!((2.0..=4.0).contains(&per_s), "{per_s} states a second");
        // Far inside the time a peer is kept without news (and the interpolation's stale limit).
        const { assert!(PAUSED_STATE_MS * 3.0 < coop_proto::interp::STALE_MS && PAUSED_STATE_MS * 3.0 < LOST_MS) };
        // A paused state crosses the shared file and the wire with its bit.
        let mut snap = PlayerSnapshot { time_ms: 5, pose_flags: pose::PAUSED | pose::DUCKING, ..PlayerSnapshot::default() };
        snap.health_pct = 100;
        let st = snapshot_to_state(&snap);
        assert!(st.posed(pose::PAUSED));
        let (k, b) = Message::State { player: 1, state: st }.encode();
        assert_eq!(Message::decode(k, &b), Some(Message::State { player: 1, state: st }));
    }

    #[test]
    fn a_fresh_game_sample_leaves_at_once_at_up_to_30_hz() {
        // A new sample 34 ms after the last send goes now (not on a beating 50 ms timer).
        assert!(game_state_due(true, 34.0, 2, false));
        // Never two within the gap, however fresh.
        assert!(!game_state_due(true, 20.0, 2, false));
        // Nothing new: wait, but never stay silent past SEND_STATE_MS.
        assert!(!game_state_due(false, 40.0, 2, false));
        assert!(game_state_due(false, SEND_STATE_MS, 2, false));
        // A crowd (more than CROWD_PLAYERS): 25 Hz at most.
        assert!(!game_state_due(true, 34.0, CROWD_PLAYERS + 1, false));
        assert!(game_state_due(true, SEND_STATE_CROWD_GAP_MS, CROWD_PLAYERS + 1, false));
        // 30 Hz samples read every 16 ms are all sent: none skipped, none doubled.
        let (mut last, mut sent, mut seen) = (0.0f64, 0, 0.0f64);
        for tick in 0..600 {
            let now = f64::from(tick) * 16.0;
            let fresh = (now / (1000.0 / 30.0)).floor() > (seen / (1000.0 / 30.0)).floor();
            if fresh {
                seen = now;
            }
            if game_state_due(fresh, now - last, 2, false) {
                last = now;
                sent += 1;
            }
        }
        let per_s = f64::from(sent) / (600.0 * 16.0 / 1000.0);
        assert!((27.0..=31.0).contains(&per_s), "{per_s} sends per second");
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
            vehicle: coop_proto::VehicleState {
                model: 9,
                position: [7.0; 3],
                rotation: [0.1; 3],
                velocity: [2.0; 3],
                seat: -1,
                kind: coop_proto::VehicleKind::Boat,
                net_id: 0x0203,
            },
            weapon: 0x1b06_d571,
            shots: 17,
            health_pct: 64,
            pose: pose::AIMING | pose::DUCKING,
            aim_at: [10.0, -20.0, 3.5],
            revive_state: coop_proto::RevivePhase::BeingRevived,
            revive_progress: 64,
            reviver: Some(HOST_ID),
            reviving: None,
            wanted: 3,
        };
        assert_eq!(snapshot_to_state(&state_to_snapshot(&s)), s);
        // A wanted level the game side never writes is capped.
        let mut hot = state_to_snapshot(&s);
        hot.wanted_level = 40;
        assert_eq!(snapshot_to_state(&hot).wanted, coop_proto::MAX_WANTED);
        // The host (0) as the reviver survives the shared file (stored as 1, 0 being nobody).
        assert_eq!(state_to_snapshot(&s).reviver_id, 1);
        // A reviver's state, and a zeroed snapshot (nobody either way).
        let r = PlayerState { revive_state: coop_proto::RevivePhase::Alive, reviver: None, reviving: Some(3), revive_progress: 99, ..s };
        assert_eq!(snapshot_to_state(&state_to_snapshot(&r)), r);
        let blank = snapshot_to_state(&PlayerSnapshot::default());
        assert_eq!((blank.revive_state, blank.reviver, blank.reviving), (coop_proto::RevivePhase::Alive, None, None));
        // A state byte or progress the game side never writes is made safe.
        let mut odd = state_to_snapshot(&s);
        odd.revive_state = 9;
        odd.revive_progress = 200;
        let back = snapshot_to_state(&odd);
        assert_eq!((back.revive_state, back.revive_progress), (coop_proto::RevivePhase::Alive, 100));
        // Whatever the game side wrote, only what the wire takes goes out.
        let mut snap = state_to_snapshot(&s);
        snap.aim_at = [f32::NAN, 0.0, 0.0];
        snap.health_pct = 180;
        snap.pose_flags |= 0x8000;
        let out = snapshot_to_state(&snap);
        assert_eq!((out.pose, out.aim_at, out.health_pct), (pose::DUCKING, [0.0; 3], 100));
        let mut snap = state_to_snapshot(&s);
        snap.aim_at = [MAX_COORD * 3.0, 0.0, 0.0];
        assert_eq!(snapshot_to_state(&snap).pose, pose::DUCKING, "an off-map aim point is dropped with the aim");
        let mut snap = state_to_snapshot(&s);
        snap.pose_flags = pose::DOWNED;
        snap.aim_at = [1.0; 3];
        assert_eq!(snapshot_to_state(&snap).aim_at, [0.0; 3], "no aim point without aiming");
        // What reaches the wire decodes again.
        let (kind, body) = Message::State { player: 1, state: out }.encode();
        assert_eq!(Message::decode(kind, &body), Some(Message::State { player: 1, state: out }));
    }

    #[test]
    fn waypoints_cross_the_shared_file_and_bad_ones_are_cleared() {
        let set = WaypointState::at([-1200.5, 3301.0, 31.0]);
        let snap = waypoint_to_snapshot(&set);
        assert_eq!((snap.active, snap.position), (1, [-1200.5, 3301.0, 31.0]));
        assert_eq!(snapshot_to_waypoint(&snap), set);
        assert_eq!(waypoint_to_snapshot(&WaypointState { active: false, position: [5.0; 3] }), WaypointSnapshot::default());
        assert_eq!(snapshot_to_waypoint(&WaypointSnapshot::default()), WaypointState::CLEARED);
        // Whatever the game side wrote, nothing unsendable goes out.
        for bad in [[f32::NAN, 0.0, 0.0], [0.0, f32::INFINITY, 0.0], [MAX_COORD + 5.0, 0.0, 0.0]] {
            assert_eq!(snapshot_to_waypoint(&WaypointSnapshot::at(bad)), WaypointState::CLEARED, "{bad:?}");
        }
        assert_eq!(snapshot_to_waypoint(&WaypointSnapshot { active: 7, _pad: [0; 3], position: [1.0, 2.0, 3.0] }), WaypointState::at([1.0, 2.0, 3.0]));
    }

    #[test]
    fn waypoints_are_sent_on_change_and_kept_alive() {
        let a = WaypointState::at([100.0, 100.0, 0.0]);
        assert!(waypoint_due(&a, None, f64::MIN, 0.0), "never sent: at once");
        assert!(waypoint_due(&WaypointState::CLEARED, None, f64::MIN, 0.0), "a clear state is sent too");
        assert!(!waypoint_due(&a, Some(&a), 1000.0, 1000.0 + WAYPOINT_RESEND_MS - 1.0), "unchanged: quiet");
        assert!(waypoint_due(&a, Some(&a), 1000.0, 1000.0 + WAYPOINT_RESEND_MS), "keepalive");
        let near = WaypointState::at([101.0, 101.0, 0.0]);
        assert!(!waypoint_due(&near, Some(&a), 1000.0, 1100.0), "moved 1.4 m: not yet");
        assert!(waypoint_due(&WaypointState::at([103.0, 100.0, 0.0]), Some(&a), 1000.0, 1100.0), "moved 3 m");
        assert!(waypoint_due(&WaypointState::CLEARED, Some(&a), 1000.0, 1100.0), "cleared");
        assert!(waypoint_due(&a, Some(&WaypointState::CLEARED), 1000.0, 1100.0), "set");
    }

    #[test]
    fn people_cross_the_shared_file_and_unsendable_ones_are_dropped() {
        let good = MirrorNpcSnapshot {
            model: 0xabc,
            position: [10.0, -20.0, 3.0],
            heading: 1.0,
            weapon: 7,
            id: 0x4005,
            health_pct: 80,
            flags: npc_flag::HOSTILE | npc_flag::AIMING,
        };
        let npcs = snapshots_to_npcs(&[good]);
        assert_eq!(npcs.len(), 1);
        assert_eq!(npc_to_snapshot(&npcs[0]), good);
        let bad = [
            MirrorNpcSnapshot { id: 0, ..good },
            MirrorNpcSnapshot { position: [f32::NAN, 0.0, 0.0], ..good },
            MirrorNpcSnapshot { position: [MAX_COORD + 1.0, 0.0, 0.0], ..good },
            MirrorNpcSnapshot { heading: f32::INFINITY, ..good },
        ];
        assert!(snapshots_to_npcs(&bad).is_empty());
        let odd = snapshots_to_npcs(&[MirrorNpcSnapshot { health_pct: 200, flags: 0xe0 | npc_flag::DEAD, ..good }]);
        assert_eq!((odd[0].health_pct, odd[0].flags), (100, npc_flag::DEAD));
        // What reaches the wire decodes again.
        let msg = Message::WorldNpcs { seq: 3, npcs: snapshots_to_npcs(&[good; 20]) };
        let (kind, body) = msg.encode();
        assert_eq!(Message::decode(kind, &body), Some(msg));
    }

    #[test]
    fn a_late_list_is_not_taken_for_a_new_one() {
        assert!(newer_list(None, 0));
        assert!(newer_list(Some(4), 5));
        assert!(!newer_list(Some(5), 5), "the same list");
        assert!(!newer_list(Some(5), 4), "an older one, late");
        assert!(newer_list(Some(u16::MAX), 0), "the number wraps");
        assert!(!newer_list(Some(0), u16::MAX));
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
