//! Authoritative dedicated server engine (`coop-server`).
//!
//! All connected players are equal clients. The server owns:
//! - Player slot assignment (`1..=max_players`) and deterministic protagonist
//!   roles (`Primary` / `Secondary`, reusing freed slots cleanly).
//! - Per-client reliable ACK channels + replay protection + `8 s` timeout eviction.
//! - Authoritative world clock & weather (`WorldTick` at 2 Hz).
//! - Unreliable `PlayerState` relay (30 Hz) and reliable event relay
//!   (`PlayerJoined`, `PlayerLeft`, `Appearance`, `Waypoint`).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::{SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use coop_proto::{
    DEFAULT_TICK_HZ, Key, LeaveReason, MAX_PLAYERS, Packet, PlayerState, Protagonist, RefuseReason, ReliableChannel, ReliableMsg,
    ReplayGuard, UnreliableMsg, VERSION, assign_role, encode_reliable_payload, new_run, open_packet, seal_reliable, seal_unreliable,
};

use crate::clock::AuthoritativeClock;

/// Heartbeat / packet silence timeout before evicting a peer (ms).
pub const TIMEOUT_MS: u64 = 8_000;
/// Broadcast interval for authoritative `WorldTick` (ms).
pub const WORLD_TICK_MS: u64 = 500;
/// Fixed tick duration (30 Hz -> ~33.33 ms).
pub const TICK_DURATION: Duration = Duration::from_micros(33_333);

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub secret: String,
    pub max_players: u8,
    pub clock_hour: u8,
    pub clock_min: u8,
    pub clock_scale: f64,
    pub weather: String,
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
}

impl Server {
    pub fn bind(cfg: &ServerConfig) -> Result<Server> {
        let socket = UdpSocket::bind(cfg.bind).with_context(|| format!("binding UDP {}", cfg.bind))?;
        socket.set_nonblocking(true).context("setting non-blocking UDP socket")?;
        let local = socket.local_addr().context("reading bound address")?;
        let max_players = cfg.max_players.clamp(1, MAX_PLAYERS as u8);
        let mut logger = Logger::open(cfg.log_path.as_deref());
        logger.log(&format!(
            "listening on {local} (v{}, proto v{VERSION}, max_players={max_players}, tick={}Hz, clock={:02}:{:02}, weather={})",
            env!("CARGO_PKG_VERSION"),
            DEFAULT_TICK_HZ,
            cfg.clock_hour,
            cfg.clock_min,
            cfg.weather,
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
        })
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
            // Drain all available incoming datagrams.
            loop {
                match self.socket.recv_from(&mut buf) {
                    Ok((len, addr)) => self.handle_datagram(addr, &buf[..len]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
            let now = Instant::now();
            if now.duration_since(last_tick) >= TICK_DURATION {
                let dt_ms = now.duration_since(last_tick).as_secs_f64() * 1000.0;
                last_tick = now;
                self.tick(dt_ms);
            } else {
                std::thread::sleep(Duration::from_millis(2));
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
                }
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
            UnreliableMsg::WorldTick(_) | UnreliableMsg::VehicleUpdate { .. } => {}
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
            _ => {}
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
            },
        );
        self.addr_to_id.insert(addr, player_id);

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

        // 2. Broadcast authoritative WorldTick at 2 Hz.
        if !self.peers.is_empty() && now_ms.saturating_sub(self.last_world_broadcast_ms) >= WORLD_TICK_MS {
            self.last_world_broadcast_ms = now_ms;
            let wt = UnreliableMsg::WorldTick(self.clock.tick_snapshot(self.server_tick));
            let addrs: Vec<SocketAddr> = self.peers.values().map(|p| p.addr).collect();
            for addr in addrs {
                self.send_unreliable_to(addr, &wt);
            }
        }

        // 3. Pump reliable outbound queues and standalone ACK flushes for every peer.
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
}
