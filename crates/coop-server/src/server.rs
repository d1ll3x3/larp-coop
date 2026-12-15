//! Authoritative dedicated server engine (`coop-server`).
//!
//! All connected players are equal clients. The server owns:
//! - Player slot assignment (`1..=max_players`) and deterministic protagonist
//!   roles (`Primary` / `Secondary`, reusing freed slots cleanly).
//! - Per-client reliable ACK channels + replay protection + `8 s` timeout eviction.
//! - Authoritative world clock & weather (`WorldTick` at 2 Hz).
//! - Unreliable `PlayerState` relay (30 Hz) and reliable event relay
//!   (`PlayerJoined`, `PlayerLeft`, `Appearance`, `Waypoint`).
//! - Phase 2: the shared [`VehicleRegistry`] (canonical `net_id`s, atomic
//!   ownership, migration) and owner-only `VehicleState` relay.
//! - Phase 3: validated `Impact` routing ([`ImpactGate`]), the 4-state
//!   [`ReviveBook`] and the unified party [`WantedBook`].
//! - Phase 4: OneSync spatial cell authority ([`ZoneAuthority`]), paced world
//!   population replication, validated `PopEntityImpact` routing (with
//!   Mission Wingman friendly-NPC guard), and server-authoritative co-op
//!   activities ([`ActivityEngine`]).

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::{SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use coop_proto::{
    DEFAULT_TICK_HZ, Impact, Key, LeaveReason, MAX_IMPACT_DAMAGE, MAX_PLAYERS, Packet, PlayerState, PopPedKind, PopPedState, PopProfile,
    PopVehKind, PopVehState, Protagonist, RefuseReason, ReliableChannel, ReliableMsg, ReplayGuard, UnreliableMsg, VERSION, VehicleDamageState,
    VehicleKind, activity, assign_role, encode_reliable_payload, new_run, open_packet, pflag, pop_ped_batches, pop_pflag, pop_veh_batches,
    seal_reliable, seal_unreliable,
};

use crate::activities::{
    ActivityCommand, ActivityEffect, ActivityEngine, ActivitySnapshot, ActivityTemplate, ArrivalMode, Checkpoint, CheckpointRunConfig,
    HoldoutConfig, ReviveKind as ActReviveKind, WantedEscapeConfig,
};
use crate::clock::AuthoritativeClock;
use crate::combat::{ImpactGate, ImpactVerdict, MAX_EXPLOSIONS_PER_SEC, RateWindow};
use crate::revive::{ReviveBook, ReviveInput, ReviveUpdate};
use crate::vehicles::{PlayerAt, Registered, RegistryEvent, VehicleEntry, VehicleRegistry};
use crate::wanted::WantedBook;
use crate::zones::{
    CellId, POOL_PCT_UNKNOWN, PlayerZoneInput, PopulationProfile, WorldEntityId, WorldEntityKind, WorldEntitySpec, WorldWireOp, ZoneAuthority,
    ZoneEvent, ZoneHealthStats,
};

/// Heartbeat / packet silence timeout before evicting a peer (ms).
pub const TIMEOUT_MS: u64 = 8_000;
/// Broadcast interval for authoritative `WorldTick` (ms).
pub const WORLD_TICK_MS: u64 = 500;
/// Fixed tick duration (30 Hz -> ~33.33 ms).
pub const TICK_DURATION: Duration = Duration::from_micros(33_333);
/// How often vehicle ownership migration and stale cleanup run (ms).
pub const MIGRATE_EVERY_MS: u64 = 500;
/// How often OneSync cell authority & migration run (ms).
pub const ZONE_TICK_MS: u64 = 200;
/// How often paced world population batches are planned & sent (ms, 15 Hz).
pub const POP_SYNC_MS: u64 = 66;
/// World entity stale timeout if its owner stops refreshing it (ms).
pub const POP_ENTITY_STALE_MS: u64 = 4_500;
/// Periodic keyframe interval carrying full `model_hash` on unreliable batches (ms).
pub const POP_KEYFRAME_MS: u64 = 1_000;
/// Maximum `PopEntityImpact` reports accepted per attacker per second.
pub const MAX_POP_IMPACTS_PER_SEC: usize = 20;
/// Maximum reach for `PopEntityImpact` (m).
pub const POP_IMPACT_REACH_M: f32 = 300.0;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub secret: String,
    pub max_players: u8,
    pub clock_hour: u8,
    pub clock_min: u8,
    pub clock_scale: f64,
    pub weather: String,
    pub pop_profile: PopProfile,
    pub log_path: Option<std::path::PathBuf>,
}

struct Peer {
    id: u8,
    addr: SocketAddr,
    name: String,
    role: Protagonist,
    reliable: ReliableChannel,
    last_heard_ms: u64,
    latest_appearance: Vec<ReliableMsg>,
    latest_waypoint: Option<(bool, f32, f32, f32)>,
    latest_state: Option<PlayerState>,
    last_state_ms: u64,
    cutscene_since_ms: Option<u64>,
    ped_pool_pct: u8,
    veh_pool_pct: u8,
    alloc_frag_pct: u8,
    fps_ok: bool,
    sim_owner: bool,
    last_zone: Option<(i16, i16, u8, PopProfile, bool)>,
}

fn proto_to_zone_profile(p: PopProfile) -> PopulationProfile {
    match p {
        PopProfile::Off => PopulationProfile::Off,
        PopProfile::Light => PopulationProfile::Light,
        PopProfile::Medium => PopulationProfile::Medium,
        PopProfile::Heavy => PopulationProfile::Heavy,
    }
}

fn map_revive_for_activity(r: coop_proto::ReviveKind) -> ActReviveKind {
    match r {
        coop_proto::ReviveKind::Alive => ActReviveKind::Alive,
        coop_proto::ReviveKind::Downed => ActReviveKind::Downed,
        coop_proto::ReviveKind::Reviving => ActReviveKind::Reviving,
        coop_proto::ReviveKind::Dead => ActReviveKind::Dead,
    }
}

/// The name the launcher's built-in test client joins with.
pub const HEADLESS_BOT_NAME: &str = "TestBot";

/// Whether a peer is the headless test client without a "Simulate Open World" claim: it has no
/// game behind it, so it must never own a cell a real game client could populate.
pub fn is_headless_bot(name: &str, sim_owner: bool) -> bool {
    !sim_owner && name.trim().eq_ignore_ascii_case(HEADLESS_BOT_NAME)
}

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

struct Logger {
    file: Option<File>,
}

impl Logger {
    fn open(path: Option<&Path>) -> Logger {
        let file = path.and_then(|p| {
            if let Some(parent) = p.parent()
                && !parent.as_os_str().is_empty()
            {
                let _ = std::fs::create_dir_all(parent);
            }
            OpenOptions::new().create(true).append(true).open(p).ok()
        });
        Logger { file }
    }

    fn log(&mut self, msg: &str) {
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let line = format!("[{ts}] [coop-server] {msg}");
        eprintln!("{line}");
        if let Some(f) = self.file.as_mut() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }
}

pub struct Server {
    socket: UdpSocket,
    key: Key,
    run: u32,
    pkt_num: u32,
    max_players: u8,
    started: Instant,
    server_tick: u32,
    clock: AuthoritativeClock,
    last_world_broadcast_ms: u64,
    replay: ReplayGuard,
    peers: HashMap<u8, Peer>,
    addr_to_id: HashMap<SocketAddr, u8>,
    logger: Logger,
    vehicles: VehicleRegistry,
    impacts: ImpactGate,
    /// Whether player-to-player damage impacts are forwarded (`true` by default; toggleable via `AdminWorld`).
    friendly_fire: bool,
    pop_impacts: RateWindow,
    explosions: RateWindow,
    revive: ReviveBook,
    wanted: WantedBook,
    last_migrate_ms: u64,
    // Phase 4: OneSync cell authority, world population metadata, and co-op activities.
    pop_profile: PopProfile,
    zones: ZoneAuthority,
    last_zone_tick_ms: u64,
    last_pop_sync_ms: u64,
    last_pop_keyframe_ms: u64,
    pop_batch_seq: u16,
    /// `(owner_id, is_vehicle, owner_local_net_id)` -> canonical `WorldEntityId`.
    owner_to_canon: HashMap<(u8, bool, u16), WorldEntityId>,
    /// canonical `WorldEntityId` -> `(owner_id, is_vehicle, owner_local_net_id)`.
    canon_to_owner: HashMap<WorldEntityId, (u8, bool, u16)>,
    /// Remembers canonical vehicle IDs even after removal so `WorldWireOp::Despawn`
    /// always routes vehicle despawns into `ReliableMsg::PopDespawn.vehicles`.
    canon_is_veh: HashSet<WorldEntityId>,
    pop_ped_meta: HashMap<WorldEntityId, PopPedState>,
    pop_veh_meta: HashMap<WorldEntityId, PopVehState>,
    /// Latest reliable appearance chunks for live shared vehicles (`net_id` -> chunks).
    shared_veh_looks: HashMap<u32, Vec<ReliableMsg>>,
    /// Latest reliable appearance chunks for live OneSync world vehicles (canonical `WorldEntityId` -> chunks).
    pop_veh_looks: HashMap<WorldEntityId, Vec<ReliableMsg>>,
    /// Pending world-vehicle appearance chunks received before `PopVehBatch` assigned a canonical id.
    pop_veh_looks_pending: HashMap<(u8, u16), Vec<ReliableMsg>>,
    /// Latest mechanical & visual damage snapshots for live shared vehicles (`net_id` -> damage).
    shared_veh_damage: HashMap<u32, VehicleDamageState>,
    /// Latest mechanical & visual damage snapshots for live OneSync world vehicles (canonical id -> damage).
    pop_veh_damage: HashMap<WorldEntityId, VehicleDamageState>,
    /// Pending world-vehicle damage received before `PopVehBatch` assigned a canonical id.
    pop_veh_damage_pending: HashMap<(u8, u16), VehicleDamageState>,
    activities: ActivityEngine,
    activity_waypoint: [f32; 3],
    last_activity_broadcast_ms: u64,
    health: ZoneHealthStats,
}

fn spawned_msg(e: &VehicleEntry, tag: u32) -> ReliableMsg {
    ReliableMsg::VehicleSpawned { net_id: e.net_id, owner_id: e.owner_id, tag, model: e.model, kind: e.kind, pos: e.pos, heading: e.rot[2] }
}

fn revive_msg(u: ReviveUpdate) -> ReliableMsg {
    ReliableMsg::ReviveState { player_id: u.player_id, state: u.state, reviver_id: u.reviver_id, progress_pct: u.progress_pct }
}

impl Server {
    pub fn bind(cfg: &ServerConfig) -> Result<Server> {
        let socket = UdpSocket::bind(cfg.bind).with_context(|| format!("binding UDP {}", cfg.bind))?;
        socket.set_nonblocking(true).context("setting non-blocking UDP socket")?;
        let local = socket.local_addr().context("reading bound address")?;
        let max_players = cfg.max_players.clamp(1, MAX_PLAYERS as u8);
        let mut logger = Logger::open(cfg.log_path.as_deref());
        logger.log(&format!(
            "listening on {local} (v{}, proto v{VERSION}, max_players={max_players}, tick={}Hz, clock={:02}:{:02}, weather={}, pop={})",
            env!("CARGO_PKG_VERSION"),
            DEFAULT_TICK_HZ,
            cfg.clock_hour,
            cfg.clock_min,
            cfg.weather,
            cfg.pop_profile.name(),
        ));
        Ok(Server {
            socket,
            key: Key::from_secret(&cfg.secret),
            run: new_run(),
            pkt_num: 1,
            max_players,
            started: Instant::now(),
            server_tick: 0,
            clock: AuthoritativeClock::new(cfg.clock_hour, cfg.clock_min, cfg.clock_scale, &cfg.weather),
            last_world_broadcast_ms: 0,
            replay: ReplayGuard::default(),
            peers: HashMap::new(),
            addr_to_id: HashMap::new(),
            logger,
            vehicles: VehicleRegistry::new(),
            impacts: ImpactGate::default(),
            friendly_fire: true,
            pop_impacts: RateWindow::default(),
            explosions: RateWindow::default(),
            revive: ReviveBook::default(),
            wanted: WantedBook::default(),
            last_migrate_ms: 0,
            pop_profile: cfg.pop_profile,
            zones: ZoneAuthority::new(proto_to_zone_profile(cfg.pop_profile)),
            last_zone_tick_ms: 0,
            last_pop_sync_ms: 0,
            last_pop_keyframe_ms: 0,
            pop_batch_seq: 1,
            owner_to_canon: HashMap::new(),
            canon_to_owner: HashMap::new(),
            canon_is_veh: HashSet::new(),
            pop_ped_meta: HashMap::new(),
            pop_veh_meta: HashMap::new(),
            shared_veh_looks: HashMap::new(),
            pop_veh_looks: HashMap::new(),
            pop_veh_looks_pending: HashMap::new(),
            shared_veh_damage: HashMap::new(),
            pop_veh_damage: HashMap::new(),
            pop_veh_damage_pending: HashMap::new(),
            activities: ActivityEngine::default(),
            activity_waypoint: [0.0; 3],
            last_activity_broadcast_ms: 0,
            health: ZoneHealthStats::default(),
        })
    }

    fn broadcast_reliable(&mut self, msg: &ReliableMsg) {
        self.broadcast_reliable_except(0, msg);
    }

    fn players_at(&self) -> Vec<PlayerAt> {
        self.peers.values().map(|p| PlayerAt { id: p.id, pos: p.latest_state.map(|s| s.pos) }).collect()
    }

    fn apply_registry_events(&mut self, events: Vec<RegistryEvent>) {
        let now_ms = self.now_ms();
        for ev in events {
            match ev {
                RegistryEvent::OwnerChanged { net_id, new_owner_id } => {
                    self.health.record_veh_owner_change(now_ms);
                    self.logger.log(&format!("vehicle #{net_id}: ownership -> player #{new_owner_id}"));
                    self.broadcast_reliable(&ReliableMsg::VehicleOwnerChanged { net_id, new_owner_id });
                }
                RegistryEvent::Despawned { net_id } => {
                    self.shared_veh_looks.remove(&net_id);
                    self.shared_veh_damage.remove(&net_id);
                    self.logger.log(&format!("vehicle #{net_id}: despawned (nobody streams it)"));
                    self.broadcast_reliable(&ReliableMsg::VehicleDespawn { net_id });
                }
            }
        }
    }

    fn handle_impact(&mut self, attacker: u8, mut impact: Impact, now_ms: u64) {
        if !self.friendly_fire {
            return;
        }
        let attacker_pos = self.peers.get(&attacker).and_then(|p| p.latest_state).map(|s| s.pos);
        let target_pos = self.peers.get(&impact.target_id).map(|p| p.latest_state.map(|s| s.pos));
        match self.impacts.check(attacker, attacker_pos, target_pos, &impact, now_ms) {
            ImpactVerdict::Forward if self.revive.state_of(impact.target_id) != coop_proto::ReviveKind::Alive => {
                // Down or dead already: the hit has nothing left to take.
            }
            ImpactVerdict::Forward => {
                impact.attacker_id = attacker;
                let target = impact.target_id;
                self.queue_reliable(target, &ReliableMsg::Impact(impact));
            }
            ImpactVerdict::RateLimited => {}
            other => {
                self.logger.log(&format!("impact from #{attacker} on #{} dropped: {other:?}", impact.target_id));
            }
        }
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn next_pkt_num(&mut self) -> u32 {
        let n = self.pkt_num;
        self.pkt_num = self.pkt_num.wrapping_add(1).max(1);
        n
    }

    fn send_unreliable_to(&mut self, addr: SocketAddr, msg: &UnreliableMsg) {
        let num = self.next_pkt_num();
        let pkt = seal_unreliable(&self.key, 0, self.run, num, msg);
        let _ = self.socket.send_to(&pkt, addr);
    }

    fn send_one_shot_reliable(&mut self, addr: SocketAddr, msg: &ReliableMsg) {
        let frame = coop_proto::OutboundReliable {
            kind: msg.kind(),
            rel_seq: 1,
            ack: 0,
            ack_bits: 0,
            payload: encode_reliable_payload(msg),
        };
        let num = self.next_pkt_num();
        let pkt = seal_reliable(&self.key, 0, self.run, num, &frame);
        let _ = self.socket.send_to(&pkt, addr);
    }

    fn queue_reliable(&mut self, peer_id: u8, msg: &ReliableMsg) {
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            peer.reliable.enqueue(msg.kind(), encode_reliable_payload(msg));
        }
    }

    fn broadcast_reliable_except(&mut self, except_id: u8, msg: &ReliableMsg) {
        let ids: Vec<u8> = self.peers.keys().copied().filter(|&id| id != except_id).collect();
        for id in ids {
            self.queue_reliable(id, msg);
        }
    }

    fn allocate_player_id(&self) -> Option<u8> {
        (1..=self.max_players).find(|id| !self.peers.contains_key(id))
    }

    /// Runs the fixed 30 Hz server loop until `stop` becomes `true` or `duration_secs` elapses.
    pub fn run(&mut self, stop: &AtomicBool, duration_secs: Option<u64>) {
        let mut last_tick = Instant::now();
        let mut buf = [0u8; 2048];
        while !stop.load(Ordering::Relaxed) {
            if let Some(secs) = duration_secs
                && self.started.elapsed() >= Duration::from_secs(secs)
            {
                break;
            }
            // Drain all available incoming datagrams and immediately flush any
            // reliable responses/relays queued by them (sub-2 ms relay latency).
            let mut got_datagram = false;
            loop {
                match self.socket.recv_from(&mut buf) {
                    Ok((len, addr)) => {
                        got_datagram = true;
                        self.handle_datagram(addr, &buf[..len]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
            if got_datagram {
                let now_ms = self.now_ms();
                self.flush_reliable(now_ms);
            }
            let now = Instant::now();
            if now.duration_since(last_tick) >= TICK_DURATION {
                let dt_ms = now.duration_since(last_tick).as_secs_f64() * 1000.0;
                last_tick = now;
                self.tick(dt_ms);
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        self.shutdown();
    }

    fn handle_datagram(&mut self, addr: SocketAddr, raw: &[u8]) {
        let Ok((hdr, pkt)) = open_packet(&self.key, raw) else {
            return;
        };
        if !self.replay.take(&hdr) {
            return;
        }
        let now_ms = self.now_ms();
        match pkt {
            Packet::Unreliable(msg) => self.handle_unreliable(addr, msg, now_ms),
            Packet::Reliable { rel_seq, ack, ack_bits, msg } => {
                // Process ACKs if this address belongs to a known peer.
                if let Some(&id) = self.addr_to_id.get(&addr)
                    && let Some(peer) = self.peers.get_mut(&id)
                {
                    peer.last_heard_ms = now_ms;
                    peer.reliable.on_ack(ack, ack_bits);
                    if !peer.reliable.on_receive(rel_seq) {
                        // Duplicate reliable delivery (e.g. our ACK was lost): flush ACK immediately.
                        if let Some((a, b)) = peer.reliable.take_immediate_ack(now_ms) {
                            let peer_addr = peer.addr;
                            self.send_unreliable_to(peer_addr, &UnreliableMsg::RelAck { ack: a, ack_bits: b });
                        }
                        return;
                    }
                }
                self.handle_reliable(addr, rel_seq, msg, now_ms);
            }
        }
    }

    fn handle_unreliable(&mut self, addr: SocketAddr, msg: UnreliableMsg, now_ms: u64) {
        let Some(&peer_id) = self.addr_to_id.get(&addr) else {
            return;
        };
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            peer.last_heard_ms = now_ms;
        }
        match msg {
            UnreliableMsg::PlayerState(mut st) => {
                st.player_id = peer_id;
                if let Some(peer) = self.peers.get_mut(&peer_id) {
                    peer.latest_state = Some(st);
                    peer.last_state_ms = now_ms;
                    if st.has(pflag::IN_CUTSCENE) {
                        peer.cutscene_since_ms.get_or_insert(now_ms);
                    } else {
                        peer.cutscene_since_ms = None;
                    }
                }
                let seat = (st.has(pflag::IN_VEHICLE) && st.vehicle_net_id != 0).then_some((st.vehicle_net_id, st.seat));
                self.vehicles.set_occupancy(peer_id, seat);
                let act_fx = self.activities.on_player_pos(peer_id, st.pos, now_ms);
                self.apply_activity_effects(act_fx);
                let targets: Vec<SocketAddr> = self.peers.values().filter(|p| p.id != peer_id).map(|p| p.addr).collect();
                let relay = UnreliableMsg::PlayerState(st);
                for dst in targets {
                    self.send_unreliable_to(dst, &relay);
                }
            }
            UnreliableMsg::RelAck { ack, ack_bits } => {
                if let Some(peer) = self.peers.get_mut(&peer_id) {
                    peer.reliable.on_ack(ack, ack_bits);
                }
            }
            UnreliableMsg::VehicleState(mut st) => {
                if !self.vehicles.apply_state(peer_id, &st, now_ms) {
                    return;
                }
                st.owner_id = peer_id;
                let targets: Vec<SocketAddr> = self.peers.values().filter(|p| p.id != peer_id).map(|p| p.addr).collect();
                let relay = UnreliableMsg::VehicleState(st);
                for dst in targets {
                    self.send_unreliable_to(dst, &relay);
                }
            }
            UnreliableMsg::PopPedBatch { entities, .. } => {
                self.handle_pop_ped_batch(peer_id, &entities, now_ms);
            }
            UnreliableMsg::PopVehBatch { entities, .. } => {
                self.handle_pop_veh_batch(peer_id, &entities, now_ms);
            }
            UnreliableMsg::PedPose(mut pose) => {
                if pose.entity_kind == coop_proto::PoseEntityKind::Player {
                    pose.net_id = u32::from(peer_id);
                }
                let targets: Vec<SocketAddr> = self.peers.values().filter(|p| p.id != peer_id).map(|p| p.addr).collect();
                let relay = UnreliableMsg::PedPose(pose);
                for dst in targets {
                    self.send_unreliable_to(dst, &relay);
                }
            }
            UnreliableMsg::WorldTick(_) => {}
        }
    }

    fn handle_reliable(&mut self, addr: SocketAddr, rel_seq: u32, msg: ReliableMsg, now_ms: u64) {
        match msg {
            ReliableMsg::Hello { client_ver, name, requested_role } => {
                self.handle_hello(addr, rel_seq, client_ver, name, requested_role, now_ms);
            }
            ReliableMsg::Ping { sent_ms } => {
                if let Some(&id) = self.addr_to_id.get(&addr) {
                    let pong = ReliableMsg::Pong { sent_ms, server_ms: now_ms };
                    self.queue_reliable(id, &pong);
                }
            }
            ReliableMsg::Appearance { model_key, outfit_hash, chunk_idx, chunk_count, items, .. } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                let relay = ReliableMsg::Appearance { player_id: id, model_key, outfit_hash, chunk_idx, chunk_count, items };
                if let Some(peer) = self.peers.get_mut(&id) {
                    if chunk_idx == 0 {
                        peer.latest_appearance.clear();
                    }
                    peer.latest_appearance.push(relay.clone());
                }
                self.broadcast_reliable_except(id, &relay);
            }
            ReliableMsg::Waypoint { active, x, y, z, .. } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                if let Some(peer) = self.peers.get_mut(&id) {
                    peer.latest_waypoint = Some((active, x, y, z));
                }
                let relay = ReliableMsg::Waypoint { player_id: id, active, x, y, z };
                self.broadcast_reliable_except(id, &relay);
            }
            ReliableMsg::Goodbye { .. } => {
                if let Some(&id) = self.addr_to_id.get(&addr) {
                    self.remove_peer(id, LeaveReason::Quit);
                }
            }
            ReliableMsg::VehicleRegister { tag, model, kind, pos, heading } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_register(id, tag, model, kind, pos, heading, now_ms);
            }
            ReliableMsg::VehicleRequestControl { net_id, seat } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                if let Some(new_owner_id) = self.vehicles.request_control(id, net_id, seat) {
                    self.health.record_veh_owner_change(now_ms);
                    self.logger.log(&format!("vehicle #{net_id}: control handed to player #{id} (seat {seat})"));
                    self.broadcast_reliable(&ReliableMsg::VehicleOwnerChanged { net_id, new_owner_id });
                } else if let Some(e) = self.vehicles.get(net_id) {
                    // Refused (its owner drives it) or already theirs: tell the asker who owns it.
                    let msg = ReliableMsg::VehicleOwnerChanged { net_id, new_owner_id: e.owner_id };
                    self.queue_reliable(id, &msg);
                }
            }
            ReliableMsg::VehicleDespawn { net_id } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                if self.vehicles.despawn(id, net_id) {
                    self.shared_veh_looks.remove(&net_id);
                    self.shared_veh_damage.remove(&net_id);
                    self.logger.log(&format!("vehicle #{net_id}: despawned by its owner #{id}"));
                    self.broadcast_reliable_except(id, &ReliableMsg::VehicleDespawn { net_id });
                }
            }
            ReliableMsg::VehicleAppearance { is_pop, net_id, mode, look_hash, chunk_idx, chunk_count, recipes } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_vehicle_appearance(id, is_pop, net_id, mode, look_hash, chunk_idx, chunk_count, recipes);
            }
            ReliableMsg::VehicleDamage { is_pop, net_id, damage } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_vehicle_damage(id, is_pop, net_id, damage);
            }
            ReliableMsg::Impact(impact) => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_impact(id, impact, now_ms);
            }
            ReliableMsg::Explosion { exp_type, at, .. } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                if self.explosions.take(id, MAX_EXPLOSIONS_PER_SEC, now_ms) {
                    self.broadcast_reliable_except(id, &ReliableMsg::Explosion { player_id: id, exp_type, at });
                }
            }
            ReliableMsg::WantedReport { level, epoch } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                let act_fx = self.activities.on_wanted_change(id, level, now_ms);
                self.apply_activity_effects(act_fx);
                if let Some((level, epoch)) = self.wanted.report(id, level, epoch) {
                    self.logger.log(&format!("party wanted level -> {level} (epoch {epoch}, after player #{id})"));
                    self.broadcast_reliable(&ReliableMsg::WantedLevel { level, epoch });
                }
            }
            ReliableMsg::ClientHealthReport { ped_pool_pct, veh_pool_pct, alloc_frag_pct, fps_ok } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                if let Some(peer) = self.peers.get_mut(&id) {
                    peer.ped_pool_pct = ped_pool_pct;
                    peer.veh_pool_pct = veh_pool_pct;
                    peer.alloc_frag_pct = alloc_frag_pct;
                    peer.fps_ok = fps_ok;
                }
            }
            ReliableMsg::PopDespawn { peds, vehicles } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_owner_pop_despawn(id, &peds, &vehicles);
            }
            ReliableMsg::PopEntityImpact { is_vehicle, net_id, damage, weapon, bone, at } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_pop_entity_impact(id, is_vehicle, net_id, damage, weapon, bone, at, now_ms);
            }
            ReliableMsg::ActivityCmd { action, kind, param } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_activity_cmd(id, action, kind, param, now_ms);
            }
            ReliableMsg::AdminWorld { clock_hour, clock_minute, freeze_clock, weather_hash, friendly_fire } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                if clock_hour.is_some() || clock_minute.is_some() {
                    let (cur_h, cur_m) = self.clock.hour_min();
                    self.clock.set_time(clock_hour.unwrap_or(cur_h), clock_minute.unwrap_or(cur_m));
                }
                if let Some(frozen) = freeze_clock {
                    self.clock.set_frozen(frozen);
                }
                if let Some(wh) = weather_hash {
                    self.clock.set_weather_hash(wh);
                }
                if let Some(ff) = friendly_fire {
                    self.friendly_fire = ff;
                    self.logger.log(&format!("friendly fire set to {} by player #{id}", if ff { "ON" } else { "OFF" }));
                    self.broadcast_reliable(&ReliableMsg::AdminWorld {
                        clock_hour: None,
                        clock_minute: None,
                        freeze_clock: None,
                        weather_hash: None,
                        friendly_fire: Some(ff),
                    });
                }
                if clock_hour.is_some() || clock_minute.is_some() || freeze_clock.is_some() || weather_hash.is_some() {
                    let snap = self.clock.tick_snapshot(self.server_tick);
                    self.logger.log(&format!(
                        "world override from player #{id}: {:02}:{:02} (frozen={}, weather={:#010x})",
                        snap.clock_hour,
                        snap.clock_min,
                        self.clock.is_frozen(),
                        snap.weather_hash,
                    ));
                    let wt = UnreliableMsg::WorldTick(snap);
                    let addrs: Vec<SocketAddr> = self.peers.values().map(|p| p.addr).collect();
                    for a in addrs {
                        self.send_unreliable_to(a, &wt);
                    }
                    self.last_world_broadcast_ms = now_ms;
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_register(&mut self, id: u8, tag: u32, model: u64, kind: VehicleKind, pos: [f32; 3], heading: f32, now_ms: u64) {
        match self.vehicles.register(id, tag, model, kind, pos, heading, now_ms) {
            Registered::New(net_id) => {
                let Some(e) = self.vehicles.get(net_id).cloned() else { return };
                self.logger.log(&format!(
                    "vehicle #{net_id}: registered by player #{id} (model {model:#x}, {}; {} shared)",
                    kind.name(),
                    self.vehicles.len()
                ));
                self.broadcast_reliable(&spawned_msg(&e, tag));
            }
            Registered::Existing(net_id) => {
                // Never a duplicate: the asker binds to the vehicle already shared,
                // and (registering means driving) takes the wheel if its owner is not driving.
                if let Some(new_owner_id) = self.vehicles.request_control(id, net_id, coop_proto::DRIVER_SEAT) {
                    self.broadcast_reliable(&ReliableMsg::VehicleOwnerChanged { net_id, new_owner_id });
                }
                if let Some(e) = self.vehicles.get(net_id).cloned() {
                    self.queue_reliable(id, &spawned_msg(&e, tag));
                }
            }
            Registered::Full => {
                self.logger.log(&format!("vehicle register from player #{id} refused: registry full"));
            }
        }
    }

    fn handle_hello(&mut self, addr: SocketAddr, rel_seq: u32, client_ver: u8, raw_name: String, requested: Protagonist, now_ms: u64) {
        if client_ver != VERSION {
            self.logger.log(&format!("refused {addr}: client proto v{client_ver} != v{VERSION}"));
            self.send_one_shot_reliable(addr, &ReliableMsg::Refuse { reason: RefuseReason::BadVersion });
            return;
        }
        let name = raw_name.trim().to_owned();
        let name = if name.is_empty() { "Player".to_owned() } else { name };

        // Already connected from this address (e.g. client retransmitted Hello before seeing Welcome).
        if let Some(&existing_id) = self.addr_to_id.get(&addr)
            && let Some(peer) = self.peers.get(&existing_id)
        {
            let welcome = ReliableMsg::Welcome {
                player_id: peer.id,
                assigned_role: peer.role,
                max_players: self.max_players,
                tick_hz: DEFAULT_TICK_HZ,
                server_time_ms: now_ms,
            };
            self.queue_reliable(existing_id, &welcome);
            return;
        }

        // Evict any duplicate/stale session for the same player (same IP + case-insensitive name,
        // or a silent named peer from a prior socket) so a single player can never hold two live slots.
        let dup_ids: Vec<u8> = self
            .peers
            .values()
            .filter(|p| {
                let same_name = p.name.eq_ignore_ascii_case(&name);
                let same_ip = p.addr.ip() == addr.ip();
                (same_ip && same_name)
                    || (same_name && !name.eq_ignore_ascii_case("Player") && now_ms.saturating_sub(p.last_heard_ms) >= 1_500)
            })
            .map(|p| p.id)
            .collect();
        for old_id in dup_ids {
            self.logger.log(&format!(
                "evicting duplicate/stale player #{old_id} '{name}' before admitting reconnect from {addr}"
            ));
            self.remove_peer(old_id, LeaveReason::Timeout);
        }

        let Some(player_id) = self.allocate_player_id() else {
            self.logger.log(&format!("refused {addr} ({name}): server full ({}/{})", self.peers.len(), self.max_players));
            self.send_one_shot_reliable(addr, &ReliableMsg::Refuse { reason: RefuseReason::ServerFull });
            return;
        };

        let taken_roles: Vec<Protagonist> = self.peers.values().map(|p| p.role).collect();
        let assigned_role = assign_role(requested, &taken_roles);

        let mut reliable = ReliableChannel::new();
        reliable.on_receive(rel_seq);
        let welcome = ReliableMsg::Welcome {
            player_id,
            assigned_role,
            max_players: self.max_players,
            tick_hz: DEFAULT_TICK_HZ,
            server_time_ms: now_ms,
        };
        reliable.enqueue(welcome.kind(), encode_reliable_payload(&welcome));
        let ff_sync = ReliableMsg::AdminWorld {
            clock_hour: None,
            clock_minute: None,
            freeze_clock: None,
            weather_hash: None,
            friendly_fire: Some(self.friendly_fire),
        };
        reliable.enqueue(ff_sync.kind(), encode_reliable_payload(&ff_sync));

        // Send existing roster, appearances, and active waypoints to the newcomer.
        let mut existing_events: Vec<ReliableMsg> = Vec::new();
        let mut existing_states: Vec<PlayerState> = Vec::new();
        for other in self.peers.values() {
            existing_events.push(ReliableMsg::PlayerJoined {
                player_id: other.id,
                role: other.role,
                name: other.name.clone(),
            });
            for app in &other.latest_appearance {
                existing_events.push(app.clone());
            }
            if let Some((true, x, y, z)) = other.latest_waypoint {
                existing_events.push(ReliableMsg::Waypoint { player_id: other.id, active: true, x, y, z });
            }
            if let Some(st) = other.latest_state {
                existing_states.push(st);
            }
        }
        for e in self.vehicles.iter() {
            existing_events.push(spawned_msg(e, 0));
            if let Some(chunks) = self.shared_veh_looks.get(&e.net_id) {
                for ch in chunks {
                    existing_events.push(ch.clone());
                }
            }
            if let Some(&damage) = self.shared_veh_damage.get(&e.net_id) {
                existing_events.push(ReliableMsg::VehicleDamage { is_pop: false, net_id: e.net_id, damage });
            }
        }
        for u in self.revive.snapshot() {
            existing_events.push(revive_msg(u));
        }
        let (level, epoch) = self.wanted.current();
        existing_events.push(ReliableMsg::WantedLevel { level, epoch });
        existing_events.push(self.activity_status_msg(&self.activities.snapshot()));
        for ev in existing_events {
            reliable.enqueue(ev.kind(), encode_reliable_payload(&ev));
        }

        self.peers.insert(
            player_id,
            Peer {
                id: player_id,
                addr,
                name: name.clone(),
                role: assigned_role,
                reliable,
                last_heard_ms: now_ms,
                latest_appearance: Vec::new(),
                latest_waypoint: None,
                latest_state: None,
                last_state_ms: 0,
                cutscene_since_ms: None,
                ped_pool_pct: POOL_PCT_UNKNOWN,
                veh_pool_pct: POOL_PCT_UNKNOWN,
                alloc_frag_pct: POOL_PCT_UNKNOWN,
                fps_ok: true,
                sim_owner: false,
                last_zone: None,
            },
        );
        self.addr_to_id.insert(addr, player_id);
        self.wanted.add_player(player_id);
        self.activities.on_player_join(player_id, &name);

        // Immediately send latest world tick and existing peer snapshots to newcomer.
        let wt = UnreliableMsg::WorldTick(self.clock.tick_snapshot(self.server_tick));
        self.send_unreliable_to(addr, &wt);
        for st in existing_states {
            self.send_unreliable_to(addr, &UnreliableMsg::PlayerState(st));
        }

        // Notify all other connected clients reliably.
        let joined = ReliableMsg::PlayerJoined { player_id, role: assigned_role, name: name.clone() };
        self.broadcast_reliable_except(player_id, &joined);
        self.logger.log(&format!(
            "player #{player_id} '{name}' joined from {addr} as {} ({}/{})",
            assigned_role.name(),
            self.peers.len(),
            self.max_players
        ));
    }

    fn remove_peer(&mut self, id: u8, reason: LeaveReason) {
        let Some(peer) = self.peers.remove(&id) else {
            return;
        };
        self.addr_to_id.remove(&peer.addr);
        self.logger.log(&format!(
            "player #{} '{}' left ({}; {}/{})",
            peer.id,
            peer.name,
            reason.name(),
            self.peers.len(),
            self.max_players
        ));
        let left = ReliableMsg::PlayerLeft { player_id: id, reason };
        self.broadcast_reliable_except(id, &left);
        self.impacts.forget(id);
        self.pop_impacts.forget(id);
        self.explosions.forget(id);
        self.revive.forget(id);
        self.vehicles.set_occupancy(id, None);
        if let Some((level, epoch)) = self.wanted.remove_player(id) {
            self.broadcast_reliable(&ReliableMsg::WantedLevel { level, epoch });
        }
        let now_ms = self.now_ms();
        let act_fx = self.activities.on_player_leave(id, now_ms);
        self.apply_activity_effects(act_fx);
        self.purge_owner_pop_entities(id);
        let players = self.players_at();
        let events = self.vehicles.migrate(&players, now_ms);
        self.apply_registry_events(events);
        self.step_zones(now_ms);
    }

    fn tick(&mut self, dt_ms: f64) {
        self.server_tick = self.server_tick.wrapping_add(1);
        self.clock.advance(dt_ms);
        let now_ms = self.now_ms();

        // 1. Evict timed-out or reliable-channel-failed peers.
        let expired: Vec<u8> = self
            .peers
            .values()
            .filter(|p| now_ms.saturating_sub(p.last_heard_ms) >= TIMEOUT_MS || p.reliable.has_failed())
            .map(|p| p.id)
            .collect();
        for id in expired {
            self.remove_peer(id, LeaveReason::Timeout);
        }

        // 2. Phase 3 revive (every tick) and Phase 2 ownership migration (2 Hz).
        let inputs: Vec<ReviveInput> = self
            .peers
            .values()
            .map(|p| {
                let st = p.latest_state.unwrap_or_default();
                ReviveInput {
                    id: p.id,
                    pos: p.latest_state.map(|s| s.pos),
                    dead: st.has(pflag::DEAD),
                    crouch: st.has(pflag::CROUCH),
                    in_vehicle: st.has(pflag::IN_VEHICLE),
                }
            })
            .collect();
        for u in self.revive.step(&inputs, dt_ms) {
            if u.state != coop_proto::ReviveKind::Reviving {
                self.logger.log(&format!("player #{}: {} (reviver #{}, {}%)", u.player_id, u.state.name(), u.reviver_id, u.progress_pct));
            }
            let act_fx = self.activities.on_player_revive(u.player_id, map_revive_for_activity(u.state), now_ms);
            self.apply_activity_effects(act_fx);
            self.broadcast_reliable(&revive_msg(u));
        }
        if !self.vehicles.is_empty() && now_ms.saturating_sub(self.last_migrate_ms) >= MIGRATE_EVERY_MS {
            self.last_migrate_ms = now_ms;
            let players = self.players_at();
            let events = self.vehicles.migrate(&players, now_ms);
            self.apply_registry_events(events);
        }

        // 2b. Phase 4 OneSync cell authority, paced world population & co-op activities.
        if now_ms.saturating_sub(self.last_zone_tick_ms) >= ZONE_TICK_MS {
            self.last_zone_tick_ms = now_ms;
            self.step_zones(now_ms);
        }
        if now_ms.saturating_sub(self.last_pop_sync_ms) >= POP_SYNC_MS {
            self.last_pop_sync_ms = now_ms;
            self.pump_world_population(now_ms);
        }
        let act_dt = (dt_ms.round().max(0.0)) as u64;
        let act_fx = self.activities.tick(act_dt, now_ms);
        self.apply_activity_effects(act_fx);
        if !matches!(self.activities.phase(), crate::activities::ActivityPhase::Idle)
            && now_ms.saturating_sub(self.last_activity_broadcast_ms) >= 1_000
        {
            self.last_activity_broadcast_ms = now_ms;
            let msg = self.activity_status_msg(&self.activities.snapshot());
            self.broadcast_reliable(&msg);
        }

        // 3. Broadcast authoritative WorldTick at 2 Hz.
        if !self.peers.is_empty() && now_ms.saturating_sub(self.last_world_broadcast_ms) >= WORLD_TICK_MS {
            self.last_world_broadcast_ms = now_ms;
            let wt = UnreliableMsg::WorldTick(self.clock.tick_snapshot(self.server_tick));
            let addrs: Vec<SocketAddr> = self.peers.values().map(|p| p.addr).collect();
            for addr in addrs {
                self.send_unreliable_to(addr, &wt);
            }
        }

        // 4. Pump reliable outbound queues and standalone ACK flushes for every peer.
        self.flush_reliable(now_ms);
        if let Some(line) = self.health.poll_periodic(now_ms, self.peers.len(), self.vehicles.len()) {
            self.logger.log(&line);
        }
    }

    fn flush_reliable(&mut self, now_ms: u64) {
        let ids: Vec<u8> = self.peers.keys().copied().collect();
        for id in ids {
            let (addr, frames, ack) = match self.peers.get_mut(&id) {
                Some(peer) => {
                    let frames = peer.reliable.poll_sends(now_ms);
                    let ack = if frames.is_empty() { peer.reliable.poll_standalone_ack(now_ms) } else { None };
                    (peer.addr, frames, ack)
                }
                None => continue,
            };
            for frame in frames {
                let num = self.next_pkt_num();
                let pkt = seal_reliable(&self.key, 0, self.run, num, &frame);
                let _ = self.socket.send_to(&pkt, addr);
            }
            if let Some((ack, ack_bits)) = ack {
                self.send_unreliable_to(addr, &UnreliableMsg::RelAck { ack, ack_bits });
            }
        }
    }

    fn shutdown(&mut self) {
        let now_ms = self.now_ms();
        if let Some(line) = self.health.finish(now_ms, self.peers.len(), self.vehicles.len()) {
            self.logger.log(&line);
        }
        if !self.peers.is_empty() {
            self.logger.log(&format!("shutting down; notifying {} connected client(s)", self.peers.len()));
            let addrs: Vec<SocketAddr> = self.peers.values().map(|p| p.addr).collect();
            for addr in addrs {
                self.send_one_shot_reliable(addr, &ReliableMsg::Goodbye { player_id: 0 });
            }
        } else {
            self.logger.log("shutting down cleanly");
        }
    }

    // ---- Phase 4: OneSync zones, world population, impacts & activities ----

    fn step_zones(&mut self, now_ms: u64) {
        // Option A — Host-Pinned World Authority + Bubbles:
        // Prefer an explicit priority owner (Test Bot sim-owner or active story mission host);
        // otherwise pin shared-bubble authority to the single designated Host (the live Primary
        // player, or lowest live non-headless player ID) so co-op partners roaming together never
        // flip cell ownership back and forth across 128 m cell borders. Unhealthy hosts (paused,
        // cutscene, pool-pressured) yield automatically via `ZoneAuthority::is_healthy_candidate`,
        // and far-apart players (> SOLO_DISJOINT_DIST_M) keep their own independent solo bubbles.
        let has_explicit_prio = self.peers.values().any(|p| {
            let live = p.latest_state.is_some() && now_ms.saturating_sub(p.last_state_ms) <= 5_000;
            live && (p.sim_owner || p.latest_state.is_some_and(|s| s.has(pflag::IN_MISSION)))
        });
        let designated_host = if has_explicit_prio {
            None
        } else {
            self.peers
                .values()
                .filter(|p| {
                    p.latest_state.is_some_and(|s| s.model_key != 0)
                        && now_ms.saturating_sub(p.last_state_ms) <= 5_000
                })
                .min_by_key(|p| (u8::from(p.role != Protagonist::Primary), p.id))
                .map(|p| p.id)
        };
        let prios: Vec<(u8, bool)> = self
            .peers
            .values()
            .map(|p| {
                let in_mission = p.latest_state.is_some_and(|s| s.has(pflag::IN_MISSION));
                let is_host = designated_host == Some(p.id);
                (p.id, p.sim_owner || in_mission || is_host)
            })
            .collect();
        for (id, prio) in prios {
            self.zones.set_priority_owner(id, prio);
        }

        let inputs: Vec<PlayerZoneInput> = self
            .peers
            .values()
            .filter_map(|p| {
                let st = p.latest_state?;
                // If a peer's game window closed while its launcher stayed connected, stop
                // counting its stale PlayerState as a live zone owner (prevents 0/0 Mirror traps).
                if now_ms.saturating_sub(p.last_state_ms) > 5_000 {
                    return None;
                }
                // Fold allocator fragmentation into pool pressure so severe fragmentation triggers migration/throttle.
                let eff_ped = if p.alloc_frag_pct == POOL_PCT_UNKNOWN {
                    p.ped_pool_pct
                } else if p.ped_pool_pct == POOL_PCT_UNKNOWN {
                    p.alloc_frag_pct
                } else {
                    p.ped_pool_pct.max(p.alloc_frag_pct)
                };
                // Only migrate world ownership for sustained mission/story cutscenes (>= 4 s),
                // preventing brief 1-2 s spawn camera blends or phone transitions from wiping
                // the host's ambient world.
                let sustained_cutscene = st.has(pflag::IN_CUTSCENE)
                    && p.cutscene_since_ms.is_some_and(|since| now_ms.saturating_sub(since) >= 4_000);
                Some(PlayerZoneInput {
                    player_id: p.id,
                    pos: st.pos,
                    ped_pool_pct: eff_ped,
                    veh_pool_pct: p.veh_pool_pct,
                    fps_ok: p.fps_ok,
                    paused: st.has(pflag::PAUSED),
                    in_cutscene: sustained_cutscene,
                    is_headless_bot: is_headless_bot(&p.name, p.sim_owner),
                })
            })
            .collect();

        let events = self.zones.update_players(&inputs, now_ms);
        for ev in events {
            if let ZoneEvent::OwnerChanged { cell, old_owner, new_owner, reason } = ev {
                self.health.record_zone_change(old_owner, reason, now_ms);
                self.logger.log(&format!(
                    "zone ({},{}) owner {:?} -> #{} ({:?})",
                    cell.cx, cell.cy, old_owner, new_owner, reason
                ));
            }
        }

        type ZoneTuple = (i16, i16, u8, PopProfile, bool);
        // Send reliable `ZoneAssignment` whenever a peer's center cell ownership changes.
        let mut to_send: Vec<(u8, ZoneTuple)> = Vec::new();
        for peer in self.peers.values() {
            let Some(st) = peer.latest_state else { continue };
            let cell = CellId::from_pos(st.pos);
            let Some(assign) = self.zones.assignment(cell) else { continue };
            let next = (clamp_i16(cell.cx), clamp_i16(cell.cy), assign.owner_id, self.pop_profile, assign.solo);
            if peer.last_zone != Some(next) {
                to_send.push((peer.id, next));
            }
        }
        for (pid, tup) in to_send {
            if let Some(peer) = self.peers.get_mut(&pid) {
                peer.last_zone = Some(tup);
            }
            let (cell_x, cell_y, owner_id, profile, solo) = tup;
            self.queue_reliable(pid, &ReliableMsg::ZoneAssignment { cell_x, cell_y, owner_id, profile, solo });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_vehicle_appearance(
        &mut self,
        sender_id: u8,
        is_pop: bool,
        net_id: u32,
        mode: u8,
        look_hash: u32,
        chunk_idx: u8,
        chunk_count: u8,
        recipes: Vec<u32>,
    ) {
        if !is_pop {
            // Shared vehicle: only its current authoritative owner sets its visual look.
            if !self.vehicles.get(net_id).is_some_and(|e| e.owner_id == sender_id) {
                return;
            }
            let relay = ReliableMsg::VehicleAppearance {
                is_pop: false,
                net_id,
                mode,
                look_hash,
                chunk_idx,
                chunk_count,
                recipes,
            };
            let entry = self.shared_veh_looks.entry(net_id).or_default();
            if chunk_idx == 0 {
                entry.clear();
            }
            entry.push(relay.clone());
            self.broadcast_reliable_except(sender_id, &relay);
            return;
        }

        // OneSync world/NPC vehicle: translate owner-local net_id -> canonical WorldEntityId.
        let local_id = net_id as u16;
        if local_id == 0 {
            return;
        }
        let key = (sender_id, true, local_id);
        if let Some(&canon_id) = self.owner_to_canon.get(&key) {
            let relay = ReliableMsg::VehicleAppearance {
                is_pop: true,
                net_id: u32::from(canon_id as u16),
                mode,
                look_hash,
                chunk_idx,
                chunk_count,
                recipes,
            };
            let entry = self.pop_veh_looks.entry(canon_id).or_default();
            if chunk_idx == 0 {
                entry.clear();
            }
            entry.push(relay.clone());
            self.broadcast_reliable_except(sender_id, &relay);
        } else {
            // Appearance arrived slightly before the first PopVehBatch registered this vehicle;
            // hold it briefly and promote as soon as PopVehBatch assigns its canonical ID.
            if self.pop_veh_looks_pending.len() >= 128 && !self.pop_veh_looks_pending.contains_key(&(sender_id, local_id)) {
                return;
            }
            let pending = self.pop_veh_looks_pending.entry((sender_id, local_id)).or_default();
            if chunk_idx == 0 {
                pending.clear();
            }
            pending.push(ReliableMsg::VehicleAppearance {
                is_pop: true,
                net_id,
                mode,
                look_hash,
                chunk_idx,
                chunk_count,
                recipes,
            });
        }
    }

    fn handle_vehicle_damage(&mut self, sender_id: u8, is_pop: bool, net_id: u32, damage: VehicleDamageState) {
        if !is_pop {
            let Some(owner_id) = self.vehicles.get(net_id).map(|e| e.owner_id) else {
                return;
            };
            if owner_id == sender_id {
                let prev = self.shared_veh_damage.insert(net_id, damage);
                if prev != Some(damage) {
                    self.logger.log(&format!(
                        "vehicle #{net_id} damage from owner #{sender_id}: eng={} body={} ent={} tyres={:#x} win={:#x} door={:#x} ep={}",
                        damage.engine_hp,
                        damage.body_hp,
                        damage.entity_hp,
                        damage.tyre_burst_mask,
                        damage.window_broken_mask,
                        damage.door_broken_mask,
                        damage.fixed_epoch
                    ));
                }
                self.broadcast_reliable_except(sender_id, &ReliableMsg::VehicleDamage { is_pop: false, net_id, damage });
                return;
            }
            // Guest -> Owner monotonic damage merge: a non-owner shooting or ramming a shared
            // proxy vehicle may only add worse damage within the current `fixed_epoch` (never
            // reverting an owner repair). Relayed to the owner and all other peers.
            let prev = self.shared_veh_damage.get(&net_id).copied().unwrap_or_default();
            if damage.fixed_epoch != prev.fixed_epoch {
                return;
            }
            let merged = VehicleDamageState {
                engine_hp: prev.engine_hp.min(damage.engine_hp),
                body_hp: prev.body_hp.min(damage.body_hp),
                petrol_hp: prev.petrol_hp.min(damage.petrol_hp),
                entity_hp: prev.entity_hp.min(damage.entity_hp),
                tyre_burst_mask: prev.tyre_burst_mask | damage.tyre_burst_mask,
                window_broken_mask: prev.window_broken_mask | damage.window_broken_mask,
                door_broken_mask: prev.door_broken_mask | damage.door_broken_mask,
                dirt_tenths: prev.dirt_tenths.max(damage.dirt_tenths),
                fixed_epoch: prev.fixed_epoch,
            };
            if merged != prev {
                self.shared_veh_damage.insert(net_id, merged);
                self.broadcast_reliable_except(
                    sender_id,
                    &ReliableMsg::VehicleDamage { is_pop: false, net_id, damage: merged },
                );
            }
            return;
        }
        let local_id = net_id as u16;
        if local_id == 0 {
            return;
        }
        let key = (sender_id, true, local_id);
        if let Some(&canon_id) = self.owner_to_canon.get(&key) {
            self.pop_veh_damage.insert(canon_id, damage);
            let relay = ReliableMsg::VehicleDamage {
                is_pop: true,
                net_id: u32::from(canon_id as u16),
                damage,
            };
            self.broadcast_reliable_except(sender_id, &relay);
        } else if self.pop_veh_damage_pending.len() < 128 || self.pop_veh_damage_pending.contains_key(&(sender_id, local_id)) {
            self.pop_veh_damage_pending.insert((sender_id, local_id), damage);
        }
    }

    fn handle_pop_veh_batch(&mut self, owner_id: u8, entities: &[PopVehState], now_ms: u64) {
        if self.pop_profile == PopProfile::Off {
            return;
        }
        for &v in entities {
            if v.net_id == 0 {
                continue;
            }
            let kind = match v.kind {
                PopVehKind::Ambient => WorldEntityKind::TrafficVehicle,
                PopVehKind::Police => WorldEntityKind::PoliceVehicle,
                PopVehKind::MissionLocked => WorldEntityKind::MissionVehicle,
            };
            let key = (owner_id, true, v.net_id);
            // If an owner local ID was reused for a different vehicle model, retire the
            // old canonical entity first so mirrors cleanly despawn and spawn the exact model.
            if let Some(&old_id) = self.owner_to_canon.get(&key)
                && v.model_hash != 0
                && self.pop_veh_meta.get(&old_id).is_some_and(|p| p.model_hash != 0 && p.model_hash != v.model_hash)
            {
                self.owner_to_canon.remove(&key);
                self.zones.remove_entity(owner_id, old_id);
                self.canon_to_owner.remove(&old_id);
                self.pop_veh_meta.remove(&old_id);
                self.pop_veh_looks.remove(&old_id);
                self.pop_veh_damage.remove(&old_id);
            }
            let mut newly_registered: Option<WorldEntityId> = None;
            let canon = if let Some(&id) = self.owner_to_canon.get(&key) {
                if self.zones.update_entity(owner_id, id, v.pos, v.vel, v.rot[2], None, 0, false, now_ms) {
                    Some(id)
                } else {
                    None
                }
            } else {
                let spec = WorldEntitySpec {
                    kind,
                    model: v.model_hash,
                    pos: v.pos,
                    vel: v.vel,
                    heading: v.rot[2],
                    vehicle_net_id: None,
                    seat_index: 0,
                    in_combat: false,
                };
                self.zones.register_entity(owner_id, spec, now_ms).inspect(|&id| {
                    self.owner_to_canon.insert(key, id);
                    self.canon_to_owner.insert(id, key);
                    if self.canon_is_veh.len() > 8_192 {
                        let cutoff = id.saturating_sub(4_096);
                        self.canon_is_veh.retain(|&eid| eid >= cutoff || self.pop_veh_meta.contains_key(&eid));
                    }
                    self.canon_is_veh.insert(id);
                    newly_registered = Some(id);
                })
            };
            if let Some(canon_id) = newly_registered
                && let Some(chunks) = self.pop_veh_looks_pending.remove(&(owner_id, v.net_id))
            {
                let mut promoted = Vec::with_capacity(chunks.len());
                for ch in chunks {
                    if let ReliableMsg::VehicleAppearance { mode, look_hash, chunk_idx, chunk_count, recipes, .. } = ch {
                        let relay = ReliableMsg::VehicleAppearance {
                            is_pop: true,
                            net_id: u32::from(canon_id as u16),
                            mode,
                            look_hash,
                            chunk_idx,
                            chunk_count,
                            recipes,
                        };
                        self.broadcast_reliable_except(owner_id, &relay);
                        promoted.push(relay);
                    }
                }
                if !promoted.is_empty() {
                    self.pop_veh_looks.insert(canon_id, promoted);
                }
            }
            if let Some(canon_id) = newly_registered
                && let Some(damage) = self.pop_veh_damage_pending.remove(&(owner_id, v.net_id))
            {
                self.pop_veh_damage.insert(canon_id, damage);
                let relay = ReliableMsg::VehicleDamage {
                    is_pop: true,
                    net_id: u32::from(canon_id as u16),
                    damage,
                };
                self.broadcast_reliable_except(owner_id, &relay);
            }
            if let Some(id) = canon {
                let mut stored = v;
                stored.net_id = id as u16;
                if stored.model_hash == 0
                    && let Some(prev) = self.pop_veh_meta.get(&id)
                {
                    stored.model_hash = prev.model_hash;
                }
                self.pop_veh_meta.insert(id, stored);
            }
        }
    }

    fn handle_pop_ped_batch(&mut self, owner_id: u8, entities: &[PopPedState], now_ms: u64) {
        if self.pop_profile == PopProfile::Off {
            return;
        }
        for &p in entities {
            if p.net_id == 0 {
                continue;
            }
            let kind = match p.kind {
                PopPedKind::Ambient | PopPedKind::Combat => WorldEntityKind::Npc,
                PopPedKind::Police => WorldEntityKind::PoliceNpc,
                PopPedKind::MissionHostile => WorldEntityKind::MissionNpc,
            };
            let party_wanted = self.wanted.current().0;
            let in_combat = p.kind == PopPedKind::Combat
                || p.kind == PopPedKind::MissionHostile
                || (p.flags & pop_pflag::COMBAT != 0)
                || (p.kind == PopPedKind::Police && party_wanted > 0);
            let linked_veh = (p.veh_net_id != 0)
                .then(|| self.owner_to_canon.get(&(owner_id, true, p.veh_net_id)).copied())
                .flatten();
            let key = (owner_id, false, p.net_id);
            if let Some(&old_id) = self.owner_to_canon.get(&key)
                && p.model_hash != 0
                && self.pop_ped_meta.get(&old_id).is_some_and(|prev| prev.model_hash != 0 && prev.model_hash != p.model_hash)
            {
                self.owner_to_canon.remove(&key);
                self.zones.remove_entity(owner_id, old_id);
                self.canon_to_owner.remove(&old_id);
                self.pop_ped_meta.remove(&old_id);
            }
            let canon = if let Some(&id) = self.owner_to_canon.get(&key) {
                if self.zones.update_entity(owner_id, id, p.pos, p.vel, p.heading, linked_veh, p.seat, in_combat, now_ms) {
                    Some(id)
                } else {
                    None
                }
            } else {
                let spec = WorldEntitySpec {
                    kind,
                    model: p.model_hash,
                    pos: p.pos,
                    vel: p.vel,
                    heading: p.heading,
                    vehicle_net_id: linked_veh,
                    seat_index: p.seat,
                    in_combat,
                };
                self.zones.register_entity(owner_id, spec, now_ms).inspect(|&id| {
                    self.owner_to_canon.insert(key, id);
                    self.canon_to_owner.insert(id, key);
                })
            };
            if let Some(id) = canon {
                let mut stored = p;
                stored.net_id = id as u16;
                stored.veh_net_id = linked_veh.map_or(0, |vid| vid as u16);
                if stored.model_hash == 0
                    && let Some(prev) = self.pop_ped_meta.get(&id)
                {
                    stored.model_hash = prev.model_hash;
                }
                self.pop_ped_meta.insert(id, stored);
            }
        }
    }

    fn handle_owner_pop_despawn(&mut self, owner_id: u8, peds: &[u16], vehicles: &[u16]) {
        for &local_id in peds {
            if let Some(canon) = self.owner_to_canon.remove(&(owner_id, false, local_id)) {
                self.zones.remove_entity(owner_id, canon);
                self.canon_to_owner.remove(&canon);
                self.pop_ped_meta.remove(&canon);
            }
        }
        for &local_id in vehicles {
            self.pop_veh_looks_pending.remove(&(owner_id, local_id));
            self.pop_veh_damage_pending.remove(&(owner_id, local_id));
            if let Some(canon) = self.owner_to_canon.remove(&(owner_id, true, local_id)) {
                self.zones.remove_entity(owner_id, canon);
                self.canon_to_owner.remove(&canon);
                self.pop_veh_meta.remove(&canon);
                self.pop_veh_looks.remove(&canon);
                self.pop_veh_damage.remove(&canon);
            }
        }
    }

    fn purge_owner_pop_entities(&mut self, owner_id: u8) {
        let removed = self.zones.remove_owner_entities(owner_id);
        for id in removed {
            if let Some(key) = self.canon_to_owner.remove(&id) {
                self.owner_to_canon.remove(&key);
            }
            self.pop_ped_meta.remove(&id);
            self.pop_veh_meta.remove(&id);
            self.pop_veh_looks.remove(&id);
            self.pop_veh_damage.remove(&id);
        }
        self.owner_to_canon.retain(|&(o, _, _), _| o != owner_id);
        self.pop_veh_looks_pending.retain(|&(o, _), _| o != owner_id);
        self.pop_veh_damage_pending.retain(|&(o, _), _| o != owner_id);
    }

    fn pump_world_population(&mut self, now_ms: u64) {
        // Prune stale world entities whose owners stopped refreshing them.
        for stale_id in self.zones.prune_stale_entities(now_ms, POP_ENTITY_STALE_MS) {
            if let Some(key) = self.canon_to_owner.remove(&stale_id) {
                self.owner_to_canon.remove(&key);
            }
            self.pop_ped_meta.remove(&stale_id);
            self.pop_veh_meta.remove(&stale_id);
            self.pop_veh_looks.remove(&stale_id);
            self.pop_veh_damage.remove(&stale_id);
        }

        let keyframe = now_ms.saturating_sub(self.last_pop_keyframe_ms) >= POP_KEYFRAME_MS;
        if keyframe {
            self.last_pop_keyframe_ms = now_ms;
        }

        let peer_info: Vec<(u8, SocketAddr, [f32; 3])> = self
            .peers
            .values()
            .filter_map(|p| p.latest_state.map(|s| (p.id, p.addr, s.pos)))
            .collect();

        for (pid, addr, pos) in peer_info {
            let ops = self.zones.plan_recipient_ops(pid, now_ms);
            if ops.is_empty() {
                continue;
            }
            let cell = CellId::from_pos(pos);
            let (cx, cy) = (clamp_i16(cell.cx), clamp_i16(cell.cy));
            let mut out_vehs: Vec<PopVehState> = Vec::new();
            let mut out_peds: Vec<PopPedState> = Vec::new();
            let mut despawn_peds: Vec<u16> = Vec::new();
            let mut despawn_vehs: Vec<u16> = Vec::new();
            let mut spawn_veh_looks: Vec<ReliableMsg> = Vec::new();

            for op in ops {
                match op {
                    WorldWireOp::Spawn(e) => {
                        if e.kind.is_vehicle() {
                            if let Some(&meta) = self.pop_veh_meta.get(&e.id) {
                                out_vehs.push(meta);
                            }
                            if let Some(chunks) = self.pop_veh_looks.get(&e.id) {
                                spawn_veh_looks.extend(chunks.iter().cloned());
                            }
                            if let Some(&damage) = self.pop_veh_damage.get(&e.id) {
                                spawn_veh_looks.push(ReliableMsg::VehicleDamage {
                                    is_pop: true,
                                    net_id: u32::from(e.id as u16),
                                    damage,
                                });
                            }
                        } else if let Some(&meta) = self.pop_ped_meta.get(&e.id) {
                            out_peds.push(meta);
                        }
                    }
                    WorldWireOp::Update { id, pos, vel, heading, vehicle_net_id, seat_index, in_combat, .. } => {
                        if let Some(&meta) = self.pop_veh_meta.get(&id) {
                            let mut v = meta;
                            v.pos = pos;
                            v.vel = vel;
                            v.rot[2] = heading;
                            if !keyframe {
                                v.model_hash = 0;
                            }
                            out_vehs.push(v);
                        } else if let Some(&meta) = self.pop_ped_meta.get(&id) {
                            let mut p = meta;
                            p.pos = pos;
                            p.vel = vel;
                            p.heading = heading;
                            p.veh_net_id = vehicle_net_id.map_or(0, |vid| vid as u16);
                            p.seat = seat_index;
                            if in_combat {
                                p.flags |= pop_pflag::COMBAT;
                            }
                            if !keyframe {
                                p.model_hash = 0;
                            }
                            out_peds.push(p);
                        }
                    }
                    WorldWireOp::Despawn { id } => {
                        let is_veh = self.canon_is_veh.contains(&id)
                            || self.pop_veh_meta.contains_key(&id)
                            || self.canon_to_owner.get(&id).is_some_and(|&(_, iv, _)| iv);
                        if is_veh {
                            despawn_vehs.push(id as u16);
                        } else {
                            despawn_peds.push(id as u16);
                        }
                    }
                }
            }

            if !despawn_peds.is_empty() || !despawn_vehs.is_empty() {
                self.queue_reliable(pid, &ReliableMsg::PopDespawn { peds: despawn_peds, vehicles: despawn_vehs });
            }
            for look_msg in &spawn_veh_looks {
                self.queue_reliable(pid, look_msg);
            }
            // Send vehicles BEFORE peds so linked occupants always see their vehicle first.
            if !out_vehs.is_empty() {
                let seq = self.pop_batch_seq;
                self.pop_batch_seq = self.pop_batch_seq.wrapping_add(1);
                for batch in pop_veh_batches(cx, cy, seq, &out_vehs) {
                    self.send_unreliable_to(addr, &batch);
                }
            }
            if !out_peds.is_empty() {
                let seq = self.pop_batch_seq;
                self.pop_batch_seq = self.pop_batch_seq.wrapping_add(1);
                for batch in pop_ped_batches(cx, cy, seq, &out_peds) {
                    self.send_unreliable_to(addr, &batch);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_pop_entity_impact(
        &mut self,
        attacker_id: u8,
        is_vehicle: bool,
        net_id: u16,
        damage: u16,
        weapon: u32,
        bone: i32,
        at: [f32; 3],
        now_ms: u64,
    ) {
        if net_id == 0 || damage == 0 || damage > MAX_IMPACT_DAMAGE {
            return;
        }
        if !self.pop_impacts.take(attacker_id, MAX_POP_IMPACTS_PER_SEC, now_ms) {
            return;
        }
        let canon_id = WorldEntityId::from(net_id);
        let Some(ent) = self.zones.entity(canon_id) else {
            return;
        };
        if ent.owner_id == attacker_id {
            return;
        }
        // Mission Wingman friendly-fire protection: never forward damage to friendly mission NPCs.
        if !is_vehicle
            && self
                .pop_ped_meta
                .get(&canon_id)
                .is_some_and(|p| p.flags & pop_pflag::MISSION_FRIENDLY != 0)
        {
            return;
        }
        // Reach validation against attacker's latest position.
        if let Some(apos) = self.peers.get(&attacker_id).and_then(|p| p.latest_state).map(|s| s.pos)
            && dist3(apos, ent.pos) > POP_IMPACT_REACH_M
        {
            return;
        }
        let owner_id = ent.owner_id;
        let owner_local_id = self.canon_to_owner.get(&canon_id).map_or(net_id, |&(_, _, lid)| lid);
        self.queue_reliable(
            owner_id,
            &ReliableMsg::PopEntityImpact { is_vehicle, net_id: owner_local_id, damage, weapon, bone, at },
        );
    }

    fn handle_activity_cmd(&mut self, sender_id: u8, action: u8, kind: u8, param: u16, now_ms: u64) {
        if action == activity::ACTION_CLAIM_SIM_OWNER {
            let claim = param != 0;
            if let Some(peer) = self.peers.get_mut(&sender_id) {
                peer.sim_owner = claim;
            }
            self.zones.set_priority_owner(sender_id, claim);
            if !claim {
                self.purge_owner_pop_entities(sender_id);
            }
            self.logger.log(&format!("player #{sender_id} sim-owner -> {claim}"));
            self.step_zones(now_ms);
            return;
        }

        let origin = self
            .peers
            .get(&sender_id)
            .and_then(|p| p.latest_state)
            .or_else(|| self.peers.values().find_map(|p| p.latest_state))
            .map_or([0.0, 0.0, 10.0], |s| s.pos);

        let cmd = match action {
            activity::ACTION_START => {
                let template = match kind {
                    activity::KIND_WANTED_ESCAPE => {
                        let stars = if param == 0 { 3 } else { (param as u8).clamp(1, coop_proto::MAX_WANTED) };
                        ActivityTemplate::WantedEscape(WantedEscapeConfig::preset_heat_escape(stars))
                    }
                    activity::KIND_CHECKPOINT_RUN => {
                        let mode = if param == 1 { ArrivalMode::AllPlayers } else { ArrivalMode::FirstArrival };
                        ActivityTemplate::CheckpointRun(CheckpointRunConfig {
                            id: "coop_checkpoint_run".to_owned(),
                            title: "Checkpoint Run".to_owned(),
                            checkpoints: vec![
                                Checkpoint { name: "Checkpoint Alpha".to_owned(), pos: [origin[0] + 120.0, origin[1], origin[2]], radius_m: 18.0 },
                                Checkpoint {
                                    name: "Checkpoint Bravo".to_owned(),
                                    pos: [origin[0] + 120.0, origin[1] + 120.0, origin[2]],
                                    radius_m: 18.0,
                                },
                                Checkpoint { name: "Finish Line".to_owned(), pos: [origin[0], origin[1] + 120.0, origin[2]], radius_m: 20.0 },
                            ],
                            mode,
                            time_limit_ms: 240_000,
                        })
                    }
                    activity::KIND_HOLDOUT => {
                        let hold_secs = if param == 0 { 30 } else { u64::from(param).clamp(10, 300) };
                        ActivityTemplate::Holdout(HoldoutConfig {
                            id: "coop_holdout".to_owned(),
                            title: "Zone Holdout".to_owned(),
                            zone_name: "Perimeter".to_owned(),
                            center: origin,
                            radius_m: 35.0,
                            hold_duration_ms: hold_secs * 1_000,
                            leave_grace_ms: 8_000,
                            target_wanted: 2,
                        })
                    }
                    _ => return,
                };
                ActivityCommand::Start { template, auto_countdown: true }
            }
            activity::ACTION_STOP => ActivityCommand::Cancel,
            activity::ACTION_VOTE => ActivityCommand::Ready,
            activity::ACTION_STATUS => ActivityCommand::Status,
            _ => return,
        };
        let fx = self.activities.on_command(sender_id, cmd, now_ms);
        self.apply_activity_effects(fx);
    }

    fn activity_status_msg(&self, snap: &ActivitySnapshot) -> ReliableMsg {
        let label = if snap.title.is_empty() {
            snap.objective.clone()
        } else {
            format!("{}: {}", snap.title, snap.objective)
        };
        ReliableMsg::ActivityStatus {
            state: snap.phase_code,
            kind: snap.kind_code,
            progress_pct: snap.progress_pct,
            timer_sec: (snap.timer_ms / 1_000).min(u64::from(u16::MAX)) as u16,
            score: snap.score,
            target_pos: self.activity_waypoint,
            label,
        }
    }

    fn apply_activity_effects(&mut self, effects: Vec<ActivityEffect>) {
        for fx in effects {
            match fx {
                ActivityEffect::BroadcastSnapshot(snap) => {
                    let msg = self.activity_status_msg(&snap);
                    self.broadcast_reliable(&msg);
                }
                ActivityEffect::SetPartyWanted { level } => {
                    let (lvl, epoch) = self.wanted.force_level(level);
                    self.logger.log(&format!("activity set party wanted -> {lvl} (epoch {epoch})"));
                    self.broadcast_reliable(&ReliableMsg::WantedLevel { level: lvl, epoch });
                }
                ActivityEffect::SetSharedWaypoint { active, pos, label } => {
                    self.activity_waypoint = if active { pos } else { [0.0; 3] };
                    self.logger.log(&format!("activity waypoint active={active} '{label}' at {pos:.1?}"));
                    self.broadcast_reliable(&ReliableMsg::Waypoint {
                        player_id: 0,
                        active,
                        x: pos[0],
                        y: pos[1],
                        z: pos[2],
                    });
                }
                ActivityEffect::Announce { text } => {
                    self.logger.log(&format!("activity: {text}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_unclaimed_test_client_is_headless() {
        assert!(is_headless_bot("TestBot", false));
        assert!(is_headless_bot("  testbot ", false), "trimmed, any case");
        assert!(!is_headless_bot("TestBot", true), "Simulate Open World claimed");
        assert!(!is_headless_bot("Player", false));
        assert!(!is_headless_bot("TestBot2", false));
    }
}
