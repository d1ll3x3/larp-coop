//! `coop-client` core loop: bridges `coop-ipc` v20 <-> `coop-server` dual-channel UDP.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use coop_ipc::{
    AuthoritativeWorld, ClientState, EventKind, Ipc, IpcEvent, Liveness, MAX_OUTFIT_ITEMS, MAX_REMOTES, OutfitItemSnapshot,
    OutfitSnapshot, RemotePlayerSlot, WaypointSnapshot, put_str,
};
use coop_proto::interp::{DelayMode, Track};
use coop_proto::{
    Key, Packet, PlayerState, Protagonist, ReliableChannel, ReliableMsg, ReplayGuard, UnreliableMsg, VERSION, appearance_chunks,
    encode_reliable_payload, new_run, open_packet, pflag, seal_reliable, seal_unreliable,
};

const HELLO_EVERY_MS: u64 = 500;
const PING_EVERY_MS: u64 = 1_000;
const SERVER_TIMEOUT_MS: u64 = 8_000;
const STATE_SEND_MS: u64 = 33;
const PAUSED_SEND_MS: u64 = 333;
const IPC_WRITE_MS: u64 = 20;
const GAME_LIVE_MS: u64 = 2_500;

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub server: String,
    pub secret: String,
    pub name: String,
    pub role: Protagonist,
    pub ipc_path: PathBuf,
    pub log_path: Option<PathBuf>,
    pub fake_pos: Option<[f32; 3]>,
    pub fake_waypoint: Option<[f32; 3]>,
    pub feature_flags: u32,
    pub interp_delay_ms: Option<f64>,
    pub duration_secs: Option<u64>,
}

struct RemotePeer {
    id: u8,
    role: Protagonist,
    name: String,
    track: Track,
    waypoint: WaypointSnapshot,
    outfit: OutfitSnapshot,
    pending_items: Vec<OutfitItemSnapshot>,
    pending_hash: u32,
    pending_model: u64,
}

impl RemotePeer {
    fn new(id: u8, role: Protagonist, name: String, mode: DelayMode) -> RemotePeer {
        RemotePeer {
            id,
            role,
            name,
            track: Track::with_mode(mode),
            waypoint: WaypointSnapshot::default(),
            outfit: OutfitSnapshot::default(),
            pending_items: Vec::new(),
            pending_hash: 0,
            pending_model: 0,
        }
    }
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
        let line = format!("[{ts}] [coop-client] {msg}");
        eprintln!("{line}");
        if let Some(f) = self.file.as_mut() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }
}

fn resolve_server(addr: &str) -> Result<SocketAddr> {
    let addrs: Vec<SocketAddr> = addr.to_socket_addrs().with_context(|| format!("resolving server address '{addr}'"))?.collect();
    if let Some(v4) = addrs.iter().copied().find(SocketAddr::is_ipv4) {
        return Ok(v4);
    }
    addrs.into_iter().next().with_context(|| format!("no address resolved for '{addr}'"))
}

pub struct Client {
    cfg: ClientConfig,
    ipc: Ipc,
    socket: UdpSocket,
    server_addr: SocketAddr,
    key: Key,
    run: u32,
    pkt_num: u32,
    state_seq: u32,
    started: Instant,
    reliable: ReliableChannel,
    replay: ReplayGuard,
    connected: bool,
    local_id: u8,
    assigned_role: Protagonist,
    last_hello_ms: u64,
    last_ping_ms: u64,
    last_heard_ms: u64,
    last_state_sent_ms: u64,
    last_ipc_write_ms: u64,
    rtt_ms: f64,
    world: AuthoritativeWorld,
    peers: BTreeMap<u8, RemotePeer>,
    game_live: Liveness,
    last_sent_outfit_hash: u32,
    last_sent_waypoint: WaypointSnapshot,
    fake_waypoint_sent: bool,
    heartbeat: u64,
    logger: Logger,
}

impl Client {
    pub fn connect(cfg: ClientConfig) -> Result<Client> {
        if cfg.secret.trim().is_empty() {
            bail!("--secret must not be empty");
        }
        let server_addr = resolve_server(&cfg.server)?;
        let ipc = Ipc::open(&cfg.ipc_path).with_context(|| format!("opening IPC {}", cfg.ipc_path.display()))?;
        let bind_addr = if server_addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
        let socket = UdpSocket::bind(bind_addr).context("binding local UDP socket")?;
        socket.set_nonblocking(true).context("setting non-blocking UDP socket")?;

        let hdr = ipc.header_raw();
        hdr.client_pid.store(std::process::id(), Ordering::Relaxed);
        hdr.feature_flags.store(cfg.feature_flags, Ordering::Release);
        hdr.server_connected.store(0, Ordering::Release);
        hdr.local_player_id.store(0, Ordering::Release);
        hdr.assigned_role.store(0, Ordering::Release);
        hdr.remote_count.store(0, Ordering::Release);

        let mut logger = Logger::open(cfg.log_path.as_deref());
        logger.log(&format!(
            "starting v{} -> server {} (ipc {}, name='{}', role={})",
            env!("CARGO_PKG_VERSION"),
            server_addr,
            cfg.ipc_path.display(),
            cfg.name,
            cfg.role.name(),
        ));

        Ok(Client {
            key: Key::from_secret(&cfg.secret),
            cfg,
            ipc,
            socket,
            server_addr,
            run: new_run(),
            pkt_num: 1,
            state_seq: 1,
            started: Instant::now(),
            reliable: ReliableChannel::new(),
            replay: ReplayGuard::default(),
            connected: false,
            local_id: 0,
            assigned_role: Protagonist::Any,
            last_hello_ms: 0,
            last_ping_ms: 0,
            last_heard_ms: 0,
            last_state_sent_ms: 0,
            last_ipc_write_ms: 0,
            rtt_ms: 0.0,
            world: AuthoritativeWorld::default(),
            peers: BTreeMap::new(),
            game_live: Liveness::new(),
            last_sent_outfit_hash: 0,
            last_sent_waypoint: WaypointSnapshot::default(),
            fake_waypoint_sent: false,
            heartbeat: 0,
            logger,
        })
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn delay_mode(&self) -> DelayMode {
        match self.cfg.interp_delay_ms {
            Some(ms) => DelayMode::Fixed(ms),
            None => DelayMode::Adaptive,
        }
    }

    fn next_pkt_num(&mut self) -> u32 {
        let n = self.pkt_num;
        self.pkt_num = self.pkt_num.wrapping_add(1).max(1);
        n
    }

    fn send_unreliable(&mut self, msg: &UnreliableMsg) {
        let num = self.next_pkt_num();
        let pkt = seal_unreliable(&self.key, self.local_id, self.run, num, msg);
        let _ = self.socket.send_to(&pkt, self.server_addr);
    }

    fn queue_reliable(&mut self, msg: &ReliableMsg) {
        self.reliable.enqueue(msg.kind(), encode_reliable_payload(msg));
    }

    fn push_event_to_game(&self, ev: IpcEvent) {
        // SAFETY: `coop-client` is the sole producer for `client_to_game`.
        let _ = unsafe { self.ipc.client_to_game().push(ev) };
    }

    pub fn run(&mut self, stop: &AtomicBool) {
        let mut buf = [0u8; 2048];
        // Trigger immediate Hello on tick 0.
        self.send_hello(0);

        while !stop.load(Ordering::Relaxed) {
            if let Some(secs) = self.cfg.duration_secs
                && self.started.elapsed() >= Duration::from_secs(secs)
            {
                break;
            }
            // 1. Drain incoming UDP datagrams from server.
            loop {
                match self.socket.recv_from(&mut buf) {
                    Ok((len, addr)) if addr == self.server_addr => self.handle_datagram(&buf[..len]),
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }

            let now_ms = self.now_ms();

            // 2. Manage connection handshake, heartbeat timeout, and auto-reconnect.
            if !self.connected {
                if now_ms.saturating_sub(self.last_hello_ms) >= HELLO_EVERY_MS {
                    self.send_hello(now_ms);
                }
            } else {
                if now_ms.saturating_sub(self.last_heard_ms) >= SERVER_TIMEOUT_MS || self.reliable.has_failed() {
                    self.logger.log("server connection timed out; resetting and reconnecting...");
                    self.reset_connection(now_ms);
                } else {
                    if now_ms.saturating_sub(self.last_ping_ms) >= PING_EVERY_MS {
                        self.last_ping_ms = now_ms;
                        self.queue_reliable(&ReliableMsg::Ping { sent_ms: now_ms });
                    }
                    self.pump_game_outbound(now_ms);
                }
            }

            // 3. Flush reliable channel (retransmissions + standalone ACKs).
            let frames = self.reliable.poll_sends(now_ms);
            for frame in &frames {
                let num = self.next_pkt_num();
                let pkt = seal_reliable(&self.key, self.local_id, self.run, num, frame);
                let _ = self.socket.send_to(&pkt, self.server_addr);
            }
            if frames.is_empty()
                && let Some((ack, ack_bits)) = self.reliable.poll_standalone_ack(now_ms)
            {
                self.send_unreliable(&UnreliableMsg::RelAck { ack, ack_bits });
            }

            // 4. Write interpolated remote state & header telemetry to IPC at 50 Hz.
            if now_ms.saturating_sub(self.last_ipc_write_ms) >= IPC_WRITE_MS {
                self.last_ipc_write_ms = now_ms;
                self.write_ipc(now_ms);
            }

            std::thread::sleep(Duration::from_millis(4));
        }

        self.shutdown();
    }

    fn send_hello(&mut self, now_ms: u64) {
        self.last_hello_ms = now_ms;
        // Send Hello directly without piling up duplicates in the reliable queue while disconnected.
        self.reliable = ReliableChannel::new();
        let hello = ReliableMsg::Hello {
            client_ver: VERSION,
            name: self.cfg.name.clone(),
            requested_role: self.cfg.role,
        };
        self.reliable.enqueue(hello.kind(), encode_reliable_payload(&hello));
    }

    fn reset_connection(&mut self, now_ms: u64) {
        let old_ids: Vec<u8> = self.peers.keys().copied().collect();
        self.peers.clear();
        for id in old_ids {
            self.push_event_to_game(IpcEvent::player_left(id, 2));
        }
        self.connected = false;
        self.local_id = 0;
        self.assigned_role = Protagonist::Any;
        self.world = AuthoritativeWorld::default();
        self.last_sent_outfit_hash = 0;
        self.last_sent_waypoint = WaypointSnapshot::default();
        self.fake_waypoint_sent = false;
        self.run = new_run();
        self.reliable = ReliableChannel::new();
        self.replay = ReplayGuard::default();
        self.send_hello(now_ms);
    }

    fn handle_datagram(&mut self, raw: &[u8]) {
        let Ok((hdr, pkt)) = open_packet(&self.key, raw) else {
            return;
        };
        if !self.replay.take(&hdr) {
            return;
        }
        let now_ms = self.now_ms();
        self.last_heard_ms = now_ms;
        match pkt {
            Packet::Unreliable(msg) => self.handle_unreliable(msg, now_ms),
            Packet::Reliable { rel_seq, ack, ack_bits, msg } => {
                self.reliable.on_ack(ack, ack_bits);
                if !self.reliable.on_receive(rel_seq) {
                    if let Some((a, b)) = self.reliable.take_immediate_ack(now_ms) {
                        self.send_unreliable(&UnreliableMsg::RelAck { ack: a, ack_bits: b });
                    }
                    return;
                }
                self.handle_reliable(msg, now_ms);
            }
        }
    }

    fn handle_unreliable(&mut self, msg: UnreliableMsg, now_ms: u64) {
        match msg {
            UnreliableMsg::PlayerState(st) => {
                if !self.connected || st.player_id == 0 || st.player_id == self.local_id {
                    return;
                }
                let mode = self.delay_mode();
                let peer = self
                    .peers
                    .entry(st.player_id)
                    .or_insert_with(|| RemotePeer::new(st.player_id, Protagonist::Any, format!("Player{}", st.player_id), mode));
                peer.track.push(st, now_ms as f64);
            }
            UnreliableMsg::WorldTick(wt) => {
                self.world = AuthoritativeWorld {
                    valid: 1,
                    clock_hour: wt.clock_hour,
                    clock_min: wt.clock_min,
                    clock_sec: wt.clock_sec,
                    server_tick: wt.server_tick,
                    weather_hash: wt.weather_hash,
                    _pad0: 0,
                    wind_speed: wt.wind_speed,
                    wind_dir: wt.wind_dir,
                    rain: wt.rain,
                    snow: wt.snow,
                };
            }
            UnreliableMsg::RelAck { ack, ack_bits } => {
                self.reliable.on_ack(ack, ack_bits);
            }
            UnreliableMsg::VehicleUpdate { .. } => {}
        }
    }

    fn handle_reliable(&mut self, msg: ReliableMsg, now_ms: u64) {
        match msg {
            ReliableMsg::Welcome { player_id, assigned_role, max_players, tick_hz, .. } => {
                if !self.connected {
                    self.connected = true;
                    self.local_id = player_id;
                    self.assigned_role = assigned_role;
                    self.last_ping_ms = now_ms;
                    self.logger.log(&format!(
                        "connected as player #{player_id} (role={}, max_players={max_players}, server_tick={tick_hz}Hz)",
                        assigned_role.name(),
                    ));
                    self.queue_reliable(&ReliableMsg::Ping { sent_ms: now_ms });
                }
            }
            ReliableMsg::Refuse { reason } => {
                self.logger.log(&format!("server refused connection: {}", reason.name()));
            }
            ReliableMsg::PlayerJoined { player_id, role, name } => {
                if player_id == 0 || player_id == self.local_id {
                    return;
                }
                let mode = self.delay_mode();
                self.peers.insert(player_id, RemotePeer::new(player_id, role, name.clone(), mode));
                self.push_event_to_game(IpcEvent::player_joined(player_id, role as u8, &name));
                self.logger.log(&format!("remote player #{player_id} '{name}' joined as {}", role.name()));
            }
            ReliableMsg::PlayerLeft { player_id, reason } => {
                if let Some(removed) = self.peers.remove(&player_id) {
                    self.push_event_to_game(IpcEvent::player_left(player_id, reason as u8));
                    self.logger.log(&format!("remote player #{} '{}' left ({})", removed.id, removed.name, reason.name()));
                }
            }
            ReliableMsg::Appearance { player_id, model_key, outfit_hash, chunk_idx, chunk_count, items } => {
                if player_id == 0 || player_id == self.local_id {
                    return;
                }
                let mode = self.delay_mode();
                let peer = self
                    .peers
                    .entry(player_id)
                    .or_insert_with(|| RemotePeer::new(player_id, Protagonist::Any, format!("Player{player_id}"), mode));
                if chunk_idx == 0 {
                    peer.pending_items.clear();
                    peer.pending_hash = outfit_hash;
                    peer.pending_model = model_key;
                }
                for (item, palette) in items {
                    if peer.pending_items.len() < MAX_OUTFIT_ITEMS {
                        peer.pending_items.push(OutfitItemSnapshot { item, palette });
                    }
                }
                if chunk_idx + 1 >= chunk_count {
                    let mut snap = OutfitSnapshot { model: peer.pending_model, hash: peer.pending_hash, count: peer.pending_items.len() as u8, ..OutfitSnapshot::default() };
                    for (dst, src) in snap.items.iter_mut().zip(&peer.pending_items) {
                        *dst = *src;
                    }
                    peer.outfit = snap;
                    self.push_event_to_game(IpcEvent::outfit_sync(player_id, snap.model, snap.hash, u32::from(snap.count)));
                }
            }
            ReliableMsg::Waypoint { player_id, active, x, y, z } => {
                if player_id == 0 || player_id == self.local_id {
                    return;
                }
                if let Some(peer) = self.peers.get_mut(&player_id) {
                    peer.waypoint = if active { WaypointSnapshot::at([x, y, z]) } else { WaypointSnapshot::default() };
                }
                self.push_event_to_game(IpcEvent::waypoint(player_id, active, [x, y, z]));
            }
            ReliableMsg::Pong { sent_ms, .. } => {
                let sample = now_ms.saturating_sub(sent_ms) as f64;
                self.rtt_ms = if self.rtt_ms <= 0.0 { sample } else { self.rtt_ms * 0.7 + sample * 0.3 };
            }
            ReliableMsg::Goodbye { player_id: 0 } => {
                self.logger.log("server announced shutdown; will reconnect when back online");
                self.reset_connection(now_ms);
            }
            _ => {}
        }
    }

    fn pump_game_outbound(&mut self, now_ms: u64) {
        // Drain discrete reliable events pushed by the DLL (`game_to_client`).
        // SAFETY: `coop-client` is the sole consumer of `game_to_client`.
        while let Some(ev) = unsafe { self.ipc.game_to_client().pop() } {
            match ev.event_kind() {
                EventKind::Waypoint => {
                    let active = ev.flags != 0;
                    self.queue_reliable(&ReliableMsg::Waypoint {
                        player_id: self.local_id,
                        active,
                        x: ev.f32_a[0],
                        y: ev.f32_a[1],
                        z: ev.f32_a[2],
                    });
                }
                EventKind::OutfitSync => {
                    if let Some(loc) = self.ipc.read_local()
                        && loc.outfit.hash != 0
                    {
                        let count = usize::from(loc.outfit.count).min(MAX_OUTFIT_ITEMS);
                        let items: Vec<(u32, u32)> = loc.outfit.items[..count].iter().map(|i| (i.item, i.palette)).collect();
                        for chunk in appearance_chunks(self.local_id, loc.outfit.model, loc.outfit.hash, &items) {
                            self.queue_reliable(&chunk);
                        }
                        self.last_sent_outfit_hash = loc.outfit.hash;
                    }
                }
                _ => {}
            }
        }

        let g_hb = self.ipc.header_raw().game_heartbeat.load(Ordering::Acquire);
        let live = self.game_live.observe(g_hb, GAME_LIVE_MS);

        if live && let Some(loc) = self.ipc.read_local() && loc.valid != 0 {
            let paused = loc.flags & pflag::PAUSED != 0;
            let interval = if paused { PAUSED_SEND_MS } else { STATE_SEND_MS };
            if now_ms.saturating_sub(self.last_state_sent_ms) >= interval {
                self.last_state_sent_ms = now_ms;
                let seq = self.state_seq;
                self.state_seq = self.state_seq.wrapping_add(1);
                let st = PlayerState {
                    player_id: self.local_id,
                    seq,
                    time_ms: loc.time_ms.max(1),
                    pos: loc.pos,
                    vel: loc.vel,
                    heading: loc.heading,
                    flags: loc.flags & pflag::KNOWN,
                    weapon_hash: loc.weapon_hash,
                    health: loc.health,
                    max_health: loc.max_health,
                    move_speed: loc.move_speed,
                    model_key: loc.model_key,
                    outfit_hash: loc.outfit_hash,
                    aim_at: loc.aim_at,
                };
                self.send_unreliable(&UnreliableMsg::PlayerState(st));
            }
            // Also detect outfit / waypoint state changes via snapshot in case SPSC queue dropped.
            if loc.outfit.hash != 0 && loc.outfit.hash != self.last_sent_outfit_hash {
                let count = usize::from(loc.outfit.count).min(MAX_OUTFIT_ITEMS);
                let items: Vec<(u32, u32)> = loc.outfit.items[..count].iter().map(|i| (i.item, i.palette)).collect();
                for chunk in appearance_chunks(self.local_id, loc.outfit.model, loc.outfit.hash, &items) {
                    self.queue_reliable(&chunk);
                }
                self.last_sent_outfit_hash = loc.outfit.hash;
            }
            if loc.waypoint != self.last_sent_waypoint {
                self.last_sent_waypoint = loc.waypoint;
                let active = loc.waypoint.active != 0;
                self.queue_reliable(&ReliableMsg::Waypoint {
                    player_id: self.local_id,
                    active,
                    x: loc.waypoint.pos[0],
                    y: loc.waypoint.pos[1],
                    z: loc.waypoint.pos[2],
                });
            }
            return;
        }

        // Headless QA mode (`--fake-pos` / `--fake-waypoint`) when no game DLL is attached.
        if let Some(pos) = self.cfg.fake_pos {
            if now_ms.saturating_sub(self.last_state_sent_ms) >= STATE_SEND_MS {
                self.last_state_sent_ms = now_ms;
                let seq = self.state_seq;
                self.state_seq = self.state_seq.wrapping_add(1);
                let st = PlayerState {
                    player_id: self.local_id,
                    seq,
                    time_ms: (now_ms as u32).max(1),
                    pos,
                    health: 200,
                    max_health: 200,
                    ..PlayerState::default()
                };
                self.send_unreliable(&UnreliableMsg::PlayerState(st));
            }
            if let Some(wp) = self.cfg.fake_waypoint
                && !self.fake_waypoint_sent
            {
                self.fake_waypoint_sent = true;
                self.queue_reliable(&ReliableMsg::Waypoint {
                    player_id: self.local_id,
                    active: true,
                    x: wp[0],
                    y: wp[1],
                    z: wp[2],
                });
            }
        }
    }

    fn write_ipc(&mut self, now_ms: u64) {
        let mut client_state = ClientState { world: self.world, remotes: [RemotePlayerSlot::default(); MAX_REMOTES] };
        let mut count = 0usize;
        let mut max_delay = 0.0f64;

        for peer in self.peers.values() {
            if count >= MAX_REMOTES {
                break;
            }
            let mut slot = RemotePlayerSlot {
                active: 1,
                player_id: peer.id,
                role: peer.role as u8,
                waypoint: peer.waypoint,
                outfit: peer.outfit,
                ..RemotePlayerSlot::default()
            };
            put_str(&mut slot.name, &peer.name);
            if let Some(st) = peer.track.at(now_ms as f64) {
                slot.age_ms = (now_ms as f64 - peer.track.heard_ms()).max(0.0).min(f64::from(u32::MAX)) as u32;
                slot.time_ms = st.time_ms;
                slot.flags = st.flags;
                slot.health = st.health;
                slot.max_health = st.max_health;
                slot.weapon_hash = st.weapon_hash;
                slot.pos = st.pos;
                slot.vel = st.vel;
                slot.heading = st.heading;
                slot.move_speed = st.move_speed;
                slot.aim_at = st.aim_at;
                slot.model_key = st.model_key;
                slot.outfit_hash = st.outfit_hash;
                max_delay = max_delay.max(peer.track.delay_ms());
            } else {
                slot.age_ms = u32::MAX;
            }
            client_state.remotes[count] = slot;
            count += 1;
        }

        self.ipc.write_client(&client_state);

        self.heartbeat = self.heartbeat.wrapping_add(1);
        let hdr = self.ipc.header_raw();
        hdr.server_connected.store(u8::from(self.connected), Ordering::Release);
        hdr.local_player_id.store(self.local_id, Ordering::Release);
        hdr.assigned_role.store(self.assigned_role as u8, Ordering::Release);
        hdr.remote_count.store(count as u8, Ordering::Release);
        hdr.rtt_ms.store(self.rtt_ms.round().clamp(0.0, f64::from(u16::MAX)) as u16, Ordering::Relaxed);
        hdr.interp_delay_ms.store(max_delay.round().clamp(0.0, f64::from(u16::MAX)) as u16, Ordering::Relaxed);
        hdr.server_tick.store(self.world.server_tick, Ordering::Relaxed);
        hdr.client_heartbeat.store(self.heartbeat, Ordering::Release);
    }

    fn shutdown(&mut self) {
        if self.connected {
            let bye = ReliableMsg::Goodbye { player_id: self.local_id };
            let (ack, ack_bits) = self.reliable.ack_pair();
            let frame = coop_proto::OutboundReliable {
                kind: bye.kind(),
                rel_seq: 999_999,
                ack,
                ack_bits,
                payload: encode_reliable_payload(&bye),
            };
            let num = self.next_pkt_num();
            let pkt = seal_reliable(&self.key, self.local_id, self.run, num, &frame);
            let _ = self.socket.send_to(&pkt, self.server_addr);
            self.logger.log("sent Goodbye and disconnected cleanly");
        }
        let hdr = self.ipc.header_raw();
        hdr.server_connected.store(0, Ordering::Release);
        hdr.remote_count.store(0, Ordering::Release);
    }
}
