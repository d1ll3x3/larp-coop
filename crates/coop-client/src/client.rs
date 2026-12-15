//! `coop-client` core loop: bridges `coop-ipc` v23 <-> `coop-server` dual-channel UDP.
//!
//! Phase 2: keeps the shared vehicle book (canonical `net_id`, owner, a
//! [`VehicleTrack`] jitter buffer per vehicle owned by someone else), streams
//! the `VehicleState` of every vehicle the local game owns at 30 Hz, and
//! carries vehicle registration / control requests both ways.
//! Phase 3: carries `Impact`s, the authoritative `ReviveState`s and the party
//! wanted level between the DLL and `coop-server`.
//! Phase 4: bridges OneSync `ZoneAssignment`, `PopPedBatch`/`PopVehBatch`,
//! `PopDespawn`, `PopEntityImpact`, `ActivityCmd`/`ActivityStatus`, and 1 Hz
//! `ClientHealthReport`.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use coop_ipc::{
    ActivityState, AuthoritativeWorld, ClientState, EventKind, Ipc, IpcEvent, Liveness, MAX_OUTFIT_ITEMS, MAX_POP_PEDS, MAX_POP_VEHS,
    MAX_POSE_BONES, MAX_REMOTES, MAX_VEHICLE_SLOTS, OutfitItemSnapshot, OutfitSnapshot, PartyState, PopPedSlot, PopVehSlot, PoseBone, PoseSlot,
    RemotePlayerSlot, RemotePopSnapshot, RemotePoseTable, VehLookSlot, VehicleSlot, WaypointSnapshot, ZoneControlState, put_str,
};
use coop_proto::interp::{DelayMode, Track, VEHICLE_DELAY_MS, VehicleTrack, distance, mix_angle, mix_signed_angle};
use coop_proto::{
    Impact, ImpactKind, Key, PackedBone, Packet, PedPoseState, PlayerState, PopPedKind, PopPedState, PopVehKind, PopVehState, PoseBuffer,
    PoseEntityKind, Protagonist, ReliableChannel, ReliableMsg, ReplayGuard, ReviveKind, UnreliableMsg, VERSION, VehicleKind, VehicleState,
    appearance_chunks, encode_reliable_payload, new_run, open_packet, pflag, pop_ped_batches, pop_pflag, pop_veh_batches, seal_reliable,
    seal_unreliable, vehicle_appearance_chunks, vflag,
};

const HELLO_EVERY_MS: u64 = 500;
const PING_EVERY_MS: u64 = 1_000;
const HEALTH_EVERY_MS: u64 = 1_000;
const POP_SEND_MS: u64 = 66;
const POP_STALE_MS: u64 = 4_500;
/// Playback delay (ms) behind newest 15 Hz population batch arrival so high-rate IPC
/// snapshots interpolate continuously instead of stepping every 66 ms (~1.5x batch interval,
/// absorbing +/-15 ms network jitter without starving into dead-reckoning).
const POP_INTERP_DELAY_MS: f64 = 100.0;
/// Below this mean speed (m/s) a vehicle segment is a straight chord (parked jitter);
/// above it, cubic Hermite kinematics (C1-continuous curves through each batch).
const POP_HERMITE_MIN_SPEED_MS: f32 = 0.2;
/// Smoothly clamped dead-reckoning horizon (ms) past the newest population sample.
const POP_MAX_COAST_MS: f64 = 240.0;
/// Exponential smoothing weights (`0.65 * new_vel + 0.35 * prev_vel`) dampening noisy 10 Hz velocity spikes.
const POP_VEL_NEW_WEIGHT: f32 = 0.65;
const POP_VEL_PREV_WEIGHT: f32 = 0.35;
/// Distance threshold (m) above which a mirrored world entity snaps cleanly
/// (teleport / pool recycle) instead of interpolating across the map.
const POP_SNAP_DIST_M: f32 = 25.0;
const SERVER_TIMEOUT_MS: u64 = 8_000;
const STATE_MIN_SEND_MS: u64 = 18;
const STATE_SEND_MS: u64 = 20;
const VEH_KEEPALIVE_SEND_MS: u64 = 200;
const PAUSED_SEND_MS: u64 = 333;
const IPC_WRITE_MS: u64 = 6;
const GAME_LIVE_MS: u64 = 2_500;

fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn lerp_vec3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [lerp_f32(a[0], b[0], t), lerp_f32(a[1], b[1], t), lerp_f32(a[2], b[2], t)]
}

fn blend_pop_vel(prev_vel: [f32; 3], new_vel: [f32; 3]) -> [f32; 3] {
    [
        POP_VEL_NEW_WEIGHT * new_vel[0] + POP_VEL_PREV_WEIGHT * prev_vel[0],
        POP_VEL_NEW_WEIGHT * new_vel[1] + POP_VEL_PREV_WEIGHT * prev_vel[1],
        POP_VEL_NEW_WEIGHT * new_vel[2] + POP_VEL_PREV_WEIGHT * prev_vel[2],
    ]
}

/// Smoothly decelerates dead-reckoning to zero at [`POP_MAX_COAST_MS`] (`C^1`-continuous
/// quadratic ease-out) so extrapolation never overshoots and snaps back between packets.
fn damped_coast(pos: [f32; 3], vel: [f32; 3], over_ms: f64) -> ([f32; 3], [f32; 3]) {
    let horizon_s = (POP_MAX_COAST_MS / 1000.0) as f32;
    let u = (over_ms.max(0.0) / POP_MAX_COAST_MS).clamp(0.0, 1.0) as f32;
    let dt = u * horizon_s;
    let disp_dt = dt * (1.0 - 0.5 * u);
    let next_pos = [
        pos[0] + vel[0] * disp_dt,
        pos[1] + vel[1] * disp_dt,
        pos[2] + vel[2] * disp_dt,
    ];
    let v_scale = 1.0 - u;
    let next_vel = [vel[0] * v_scale, vel[1] * v_scale, vel[2] * v_scale];
    (next_pos, next_vel)
}

/// Position and velocity on the segment `a -> b` (`span` ms apart) at `t`: cubic Hermite
/// kinematics (consistent tangent velocities across 10 Hz batches) when moving, the
/// straight chord when (nearly) parked.
fn pop_veh_segment(a: &PopVehState, b: &PopVehState, span: f64, t: f32) -> ([f32; 3], [f32; 3]) {
    let speed = |v: [f32; 3]| (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if 0.5 * (speed(a.vel) + speed(b.vel)) < POP_HERMITE_MIN_SPEED_MS {
        return (lerp_vec3(a.pos, b.pos, t), lerp_vec3(a.vel, b.vel, t));
    }
    let ka = VehicleState { pos: a.pos, vel: a.vel, ..VehicleState::default() };
    let kb = VehicleState { pos: b.pos, vel: b.vel, ..VehicleState::default() };
    let span_ms = span.round().clamp(1.0, f64::from(u32::MAX)) as u32;
    coop_proto::interp::hermite_vehicle_kinematics(&ka, &kb, span_ms, t)
}

/// Zero-allocation interpolation + bounded dead-reckoning buffer for one mirrored Phase 4 vehicle.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PopVehInterp {
    samples: [(PopVehState, f64); 4],
    len: usize,
    heard_ms: u64,
}

impl PopVehInterp {
    pub(crate) fn new(first: PopVehState, now_ms: u64) -> PopVehInterp {
        let mut samples = [(PopVehState::default(), 0.0); 4];
        samples[0] = (first, now_ms as f64);
        PopVehInterp { samples, len: 1, heard_ms: now_ms }
    }

    pub(crate) fn heard_ms(&self) -> u64 {
        self.heard_ms
    }

    pub(crate) fn model_hash(&self) -> u64 {
        self.samples[self.len.saturating_sub(1)].0.model_hash
    }

    pub(crate) fn push(&mut self, mut next: PopVehState, now_ms: u64) {
        self.heard_ms = now_ms;
        let now_f = now_ms as f64;
        let (newest, newest_t) = self.samples[self.len - 1];
        if distance(newest.pos, next.pos) > POP_SNAP_DIST_M
            || (next.model_hash != 0 && newest.model_hash != 0 && next.model_hash != newest.model_hash)
        {
            self.samples[0] = (next, now_f);
            self.len = 1;
            return;
        }
        next.vel = blend_pop_vel(newest.vel, next.vel);
        if now_f <= newest_t {
            self.samples[self.len - 1] = (next, newest_t);
            return;
        }
        let render_ms = now_f - POP_INTERP_DELAY_MS;
        if render_ms > newest_t {
            let anchor = self.sample_at(render_ms);
            if distance(anchor.pos, next.pos) > POP_SNAP_DIST_M {
                self.samples[0] = (next, now_f);
                self.len = 1;
            } else {
                self.samples[0] = (anchor, render_ms);
                self.samples[1] = (next, now_f);
                self.len = 2;
            }
            return;
        }
        while self.len >= 2 && self.samples[1].1 <= render_ms {
            self.samples.copy_within(1..self.len, 0);
            self.len -= 1;
        }
        if self.len < 4 {
            self.samples[self.len] = (next, now_f);
            self.len += 1;
        } else {
            // Preserve the active [0..=1] segment currently being rendered.
            self.samples[2] = self.samples[3];
            self.samples[3] = (next, now_f);
        }
    }

    pub(crate) fn sample(&self, now_ms: u64) -> PopVehState {
        self.sample_at(now_ms as f64 - POP_INTERP_DELAY_MS)
    }

    fn sample_at(&self, render_ms: f64) -> PopVehState {
        let (first, first_t) = self.samples[0];
        if self.len == 1 {
            if render_ms <= first_t {
                return first;
            }
            let mut out = first;
            (out.pos, out.vel) = damped_coast(first.pos, first.vel, render_ms - first_t);
            return out;
        }
        if render_ms <= first_t {
            return first;
        }
        let (newest, newest_t) = self.samples[self.len - 1];
        if render_ms >= newest_t {
            let mut out = newest;
            (out.pos, out.vel) = damped_coast(newest.pos, newest.vel, render_ms - newest_t);
            return out;
        }
        let mut idx = 1;
        while idx + 1 < self.len && self.samples[idx].1 < render_ms {
            idx += 1;
        }
        let (a, ta) = self.samples[idx - 1];
        let (b, tb) = self.samples[idx];
        if distance(a.pos, b.pos) > POP_SNAP_DIST_M {
            return b;
        }
        let span = (tb - ta).max(1.0);
        let t = ((render_ms - ta) / span).clamp(0.0, 1.0) as f32;
        let mut out = b;
        (out.pos, out.vel) = pop_veh_segment(&a, &b, span, t);
        out.rot = [
            mix_signed_angle(a.rot[0], b.rot[0], t),
            mix_signed_angle(a.rot[1], b.rot[1], t),
            mix_angle(a.rot[2], b.rot[2], t),
        ];
        out.steer_i8 = lerp_f32(f32::from(a.steer_i8), f32::from(b.steer_i8), t)
            .round()
            .clamp(-127.0, 127.0) as i8;
        out
    }
}

/// Zero-allocation interpolation + bounded dead-reckoning buffer for one mirrored Phase 4 pedestrian.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PopPedInterp {
    samples: [(PopPedState, f64); 4],
    len: usize,
    heard_ms: u64,
}

impl PopPedInterp {
    pub(crate) fn new(first: PopPedState, now_ms: u64) -> PopPedInterp {
        let mut samples = [(PopPedState::default(), 0.0); 4];
        samples[0] = (first, now_ms as f64);
        PopPedInterp { samples, len: 1, heard_ms: now_ms }
    }

    pub(crate) fn heard_ms(&self) -> u64 {
        self.heard_ms
    }

    pub(crate) fn model_hash(&self) -> u64 {
        self.samples[self.len.saturating_sub(1)].0.model_hash
    }

    pub(crate) fn push(&mut self, mut next: PopPedState, now_ms: u64) {
        self.heard_ms = now_ms;
        let now_f = now_ms as f64;
        let (newest, newest_t) = self.samples[self.len - 1];
        if distance(newest.pos, next.pos) > POP_SNAP_DIST_M
            || (next.model_hash != 0 && newest.model_hash != 0 && next.model_hash != newest.model_hash)
        {
            self.samples[0] = (next, now_f);
            self.len = 1;
            return;
        }
        if next.flags & pop_pflag::DEAD == 0 && newest.veh_net_id == next.veh_net_id {
            next.vel = blend_pop_vel(newest.vel, next.vel);
        }
        if now_f <= newest_t {
            self.samples[self.len - 1] = (next, newest_t);
            return;
        }
        let render_ms = now_f - POP_INTERP_DELAY_MS;
        if render_ms > newest_t {
            let anchor = self.sample_at(render_ms);
            if distance(anchor.pos, next.pos) > POP_SNAP_DIST_M || anchor.veh_net_id != next.veh_net_id {
                self.samples[0] = (next, now_f);
                self.len = 1;
            } else {
                self.samples[0] = (anchor, render_ms);
                self.samples[1] = (next, now_f);
                self.len = 2;
            }
            return;
        }
        while self.len >= 2 && self.samples[1].1 <= render_ms {
            self.samples.copy_within(1..self.len, 0);
            self.len -= 1;
        }
        if self.len < 4 {
            self.samples[self.len] = (next, now_f);
            self.len += 1;
        } else {
            self.samples[2] = self.samples[3];
            self.samples[3] = (next, now_f);
        }
    }

    pub(crate) fn sample(&self, now_ms: u64) -> PopPedState {
        self.sample_at(now_ms as f64 - POP_INTERP_DELAY_MS)
    }

    fn sample_at(&self, render_ms: f64) -> PopPedState {
        let (first, first_t) = self.samples[0];
        if self.len == 1 {
            if render_ms <= first_t || first.flags & pop_pflag::DEAD != 0 {
                return first;
            }
            let mut out = first;
            (out.pos, out.vel) = damped_coast(first.pos, first.vel, render_ms - first_t);
            return out;
        }
        if render_ms <= first_t {
            return first;
        }
        let (newest, newest_t) = self.samples[self.len - 1];
        if render_ms >= newest_t {
            if newest.flags & pop_pflag::DEAD != 0 {
                return newest;
            }
            let mut out = newest;
            (out.pos, out.vel) = damped_coast(newest.pos, newest.vel, render_ms - newest_t);
            return out;
        }
        let mut idx = 1;
        while idx + 1 < self.len && self.samples[idx].1 < render_ms {
            idx += 1;
        }
        let (a, ta) = self.samples[idx - 1];
        let (b, tb) = self.samples[idx];
        if distance(a.pos, b.pos) > POP_SNAP_DIST_M {
            return b;
        }
        let span = (tb - ta).max(1.0);
        let t = ((render_ms - ta) / span).clamp(0.0, 1.0) as f32;
        if a.veh_net_id != b.veh_net_id || ((a.flags & pop_pflag::DEAD) != (b.flags & pop_pflag::DEAD)) {
            return if t < 0.5 { a } else { b };
        }
        let mut out = b;
        out.pos = lerp_vec3(a.pos, b.pos, t);
        out.vel = lerp_vec3(a.vel, b.vel, t);
        out.heading = mix_angle(a.heading, b.heading, t);
        out
    }
}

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
    pose: PoseBuffer,
    waypoint: WaypointSnapshot,
    outfit: OutfitSnapshot,
    pending_items: Vec<OutfitItemSnapshot>,
    pending_hash: u32,
    pending_model: u64,
    revive: ReviveKind,
    revive_pct: u8,
    reviver: u8,
}

/// One shared vehicle as this client knows it.
struct SharedVehicle {
    net_id: u32,
    owner_id: u8,
    tag: u32,
    model: u64,
    kind: VehicleKind,
    /// Where the registry last put it (spawn, or our own last state).
    pos: [f32; 3],
    heading: f32,
    last_sent_time_ms: u32,
    last_sent_at_ms: u64,
    track: VehicleTrack,
}

impl RemotePeer {
    fn new(id: u8, role: Protagonist, name: String, mode: DelayMode) -> RemotePeer {
        RemotePeer {
            id,
            role,
            name,
            track: Track::with_mode(mode),
            pose: PoseBuffer::default(),
            waypoint: WaypointSnapshot::default(),
            outfit: OutfitSnapshot::default(),
            pending_items: Vec::new(),
            pending_hash: 0,
            pending_model: 0,
            revive: ReviveKind::Alive,
            revive_pct: 0,
            reviver: 0,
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

/// Default periodic client health summary cadence (ms, 2 minutes).
const CLIENT_HEALTH_REPORT_MS: u64 = 120_000;
/// Window (ms) inside which two opposite shared-zone role flips (`me=true <-> me=false`) count as rapid churn.
const RAPID_ZONE_FLIP_MS: u64 = 10_000;

/// Session-wide zone-role churn, vehicle handoff, and RTT scorecard for `coop-client`.
#[derive(Debug, Clone, Default)]
struct ClientHealthStats {
    started_ms: Option<u64>,
    last_report_ms: u64,
    last_zone_me: Option<(bool, bool, u64)>,
    pub zone_updates: u32,
    pub zone_role_flips: u32,
    pub rapid_role_flips: u32,
    pub veh_owner_changes: u32,
    pub rtt_samples: u32,
    pub rtt_sum_ms: f64,
    pub rtt_max_ms: f64,
}

impl ClientHealthStats {
    fn begin(&mut self, now_ms: u64) {
        if self.started_ms.is_none() {
            self.started_ms = Some(now_ms);
            self.last_report_ms = now_ms;
        }
    }

    fn record_zone(&mut self, is_owner: bool, solo: bool, now_ms: u64) {
        self.begin(now_ms);
        self.zone_updates = self.zone_updates.saturating_add(1);
        if let Some((prev_me, prev_solo, prev_ms)) = self.last_zone_me
            && !prev_solo
            && !solo
            && prev_me != is_owner
        {
            self.zone_role_flips = self.zone_role_flips.saturating_add(1);
            if now_ms.saturating_sub(prev_ms) <= RAPID_ZONE_FLIP_MS {
                self.rapid_role_flips = self.rapid_role_flips.saturating_add(1);
            }
        }
        self.last_zone_me = Some((is_owner, solo, now_ms));
    }

    fn record_veh_owner_change(&mut self, now_ms: u64) {
        self.begin(now_ms);
        self.veh_owner_changes = self.veh_owner_changes.saturating_add(1);
    }

    fn record_rtt(&mut self, rtt_ms: f64, now_ms: u64) {
        if !rtt_ms.is_finite() || rtt_ms < 0.0 {
            return;
        }
        self.begin(now_ms);
        self.rtt_samples = self.rtt_samples.saturating_add(1);
        self.rtt_sum_ms += rtt_ms;
        if rtt_ms > self.rtt_max_ms {
            self.rtt_max_ms = rtt_ms;
        }
    }

    fn format_report(&self, kind: &str, now_ms: u64) -> String {
        let elapsed_ms = self.started_ms.map_or(0, |s| now_ms.saturating_sub(s));
        let elapsed_min = elapsed_ms as f64 / 60_000.0;
        let flips_min = f64::from(self.zone_role_flips) / (elapsed_ms.max(1_000) as f64 / 60_000.0);
        let rtt_txt = if self.rtt_samples > 0 {
            format!("avg={:.0}ms/max={:.0}ms", self.rtt_sum_ms / f64::from(self.rtt_samples), self.rtt_max_ms)
        } else {
            "-".into()
        };
        format!(
            "health [{kind} {elapsed_min:.1}m]: zone_updates={} role_flips={} ({flips_min:.2}/min, rapid<=10s={}) | veh_handoffs={} | rtt {rtt_txt}",
            self.zone_updates, self.zone_role_flips, self.rapid_role_flips, self.veh_owner_changes,
        )
    }

    fn poll_periodic(&mut self, now_ms: u64, connected: bool) -> Option<String> {
        if !connected {
            return None;
        }
        let started = self.started_ms?;
        if now_ms.saturating_sub(self.last_report_ms.max(started)) < CLIENT_HEALTH_REPORT_MS {
            return None;
        }
        self.last_report_ms = now_ms;
        Some(self.format_report("periodic", now_ms))
    }

    fn finish(&self, now_ms: u64) -> Option<String> {
        self.started_ms?;
        Some(self.format_report("final", now_ms))
    }
}

#[derive(Debug, Default)]
struct VehLookAssembly {
    look_hash: u32,
    mode: u8,
    expected_chunks: u8,
    received_mask: u8,
    chunks: Vec<Vec<u32>>,
}

pub struct Client {
    cfg: ClientConfig,
    /// Exclusive OS file lock preventing two `coop-client` processes from sharing one IPC file.
    _ipc_lock: File,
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
    last_local_time_ms: u32,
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
    vehicles: BTreeMap<u32, SharedVehicle>,
    vstate_seq: u32,
    pose_seq: u32,
    party: PartyState,
    last_wanted_sent: Option<(u8, u16)>,
    // Phase 4: OneSync zone state, mirrored world entities, activity HUD & health reporting.
    zone: ZoneControlState,
    activity: ActivityState,
    pop_peds: BTreeMap<u16, PopPedInterp>,
    pop_vehs: BTreeMap<u16, PopVehInterp>,
    /// In-flight reliable chunk reassembly for incoming `VehicleAppearance` (`(is_pop, net_id)`).
    veh_look_asm: BTreeMap<(bool, u32), VehLookAssembly>,
    last_health_sent_ms: u64,
    last_pop_sent_ms: u64,
    pop_out_seq: u16,
    last_activity_cmd_seq: u32,
    last_sandbox_cmd_seq: u32,
    last_world_cmd_seq: u32,
    health: ClientHealthStats,
}

impl Client {
    pub fn connect(cfg: ClientConfig) -> Result<Client> {
        if cfg.secret.trim().is_empty() {
            bail!("--secret must not be empty");
        }
        let server_addr = resolve_server(&cfg.server)?;
        let lock_path = coop_ipc::ipc_lock_path(&cfg.ipc_path);
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut ipc_lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("opening single-instance lock {}", lock_path.display()))?;
        #[allow(clippy::incompatible_msrv)]
        ipc_lock.try_lock().map_err(|e| {
            anyhow::anyhow!(
                "another coop-client instance is already active for {} (lock {}: {e}); stop the existing instance first",
                cfg.ipc_path.display(),
                lock_path.display()
            )
        })?;
        let _ = ipc_lock.set_len(0);
        let _ = writeln!(ipc_lock, "{}", std::process::id());
        let ipc = Ipc::open(&cfg.ipc_path).with_context(|| format!("opening IPC {}", cfg.ipc_path.display()))?;
        let bind_addr = if server_addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
        let socket = UdpSocket::bind(bind_addr).context("binding local UDP socket")?;
        socket.set_nonblocking(true).context("setting non-blocking UDP socket")?;

        let hdr = ipc.header_raw();
        // If no game process is actively ticking against this IPC file (heartbeat unchanged
        // across 30 ms), flush any stale SPSC queue events left over from a previous session
        // so the next game launch never replays yesterday's join/wanted events.
        let hb_before = hdr.game_heartbeat.load(Ordering::Acquire);
        std::thread::sleep(Duration::from_millis(30));
        if hdr.game_heartbeat.load(Ordering::Acquire) == hb_before {
            // SAFETY: no game consumer/producer is active while heartbeat is stationary.
            unsafe {
                ipc.client_to_game().clear();
                ipc.game_to_client().clear();
            }
        }
        hdr.client_pid.store(std::process::id(), Ordering::Relaxed);
        hdr.feature_flags.store(cfg.feature_flags, Ordering::Release);
        hdr.server_connected.store(0, Ordering::Release);
        hdr.local_player_id.store(0, Ordering::Release);
        hdr.assigned_role.store(0, Ordering::Release);
        hdr.remote_count.store(0, Ordering::Release);

        let last_activity_cmd_seq = hdr.activity_cmd_seq.load(Ordering::Acquire);
        let last_sandbox_cmd_seq = hdr.sandbox_cmd_seq.load(Ordering::Acquire);
        let last_world_cmd_seq = hdr.world_cmd_seq.load(Ordering::Acquire);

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
            _ipc_lock: ipc_lock,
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
            last_local_time_ms: 0,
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
            vehicles: BTreeMap::new(),
            vstate_seq: 1,
            pose_seq: 1,
            party: PartyState::default(),
            last_wanted_sent: None,
            zone: ZoneControlState { solo: 1, ..ZoneControlState::default() },
            activity: ActivityState::default(),
            pop_peds: BTreeMap::new(),
            pop_vehs: BTreeMap::new(),
            veh_look_asm: BTreeMap::new(),
            last_health_sent_ms: 0,
            last_pop_sent_ms: 0,
            pop_out_seq: 1,
            last_activity_cmd_seq,
            last_sandbox_cmd_seq,
            last_world_cmd_seq,
            health: ClientHealthStats::default(),
        })
    }

    fn vehicle_delay_mode(&self) -> DelayMode {
        match self.cfg.interp_delay_ms {
            Some(ms) => DelayMode::Fixed(ms.min(VEHICLE_DELAY_MS)),
            None => DelayMode::Adaptive,
        }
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

            // Local Co-op Trainer sandbox commands (spawn vehicle, heal/clear wanted, TP waypoint)
            // always bridge onto `client_to_game` so solo/local sessions respond immediately.
            if let Some((seq, cmd, arg)) = self.ipc.poll_sandbox_cmd(self.last_sandbox_cmd_seq) {
                self.last_sandbox_cmd_seq = seq;
                self.push_event_to_game(IpcEvent::local_sandbox_cmd(cmd, arg));
                if cmd == coop_ipc::sandbox::CMD_HEAL_CLEAR_WANTED && self.connected {
                    self.queue_reliable(&ReliableMsg::WantedReport { level: 0, epoch: 0 });
                }
            }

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
                    if now_ms.saturating_sub(self.last_health_sent_ms) >= HEALTH_EVERY_MS {
                        self.last_health_sent_ms = now_ms;
                        let h = self.ipc.header();
                        self.queue_reliable(&ReliableMsg::ClientHealthReport {
                            ped_pool_pct: h.ped_pool_pct,
                            veh_pool_pct: h.veh_pool_pct,
                            alloc_frag_pct: h.alloc_frag_pct,
                            fps_ok: h.alloc_list_ok,
                        });
                    }
                    if let Some((seq, action, kind, param)) = self.ipc.poll_activity_cmd(self.last_activity_cmd_seq) {
                        self.last_activity_cmd_seq = seq;
                        self.queue_reliable(&ReliableMsg::ActivityCmd { action, kind, param });
                    }
                    if let Some(cmd) = self.ipc.poll_world_cmd(self.last_world_cmd_seq) {
                        self.last_world_cmd_seq = cmd.seq;
                        self.queue_reliable(&ReliableMsg::AdminWorld {
                            clock_hour: cmd.clock_hour,
                            clock_minute: cmd.clock_minute,
                            freeze_clock: cmd.freeze_clock,
                            weather_hash: cmd.weather_hash,
                            friendly_fire: cmd.friendly_fire,
                        });
                    }
                    self.pump_game_outbound(now_ms);
                    if let Some(line) = self.health.poll_periodic(now_ms, true) {
                        self.logger.log(&line);
                    }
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

            // 4. Write interpolated remote state & header telemetry to IPC at 100 Hz.
            if now_ms.saturating_sub(self.last_ipc_write_ms) >= IPC_WRITE_MS {
                self.last_ipc_write_ms = now_ms;
                self.write_ipc(now_ms);
            }

            std::thread::sleep(Duration::from_millis(2));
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
        let old_vehicles: Vec<u32> = self.vehicles.keys().copied().collect();
        self.vehicles.clear();
        for net_id in old_vehicles {
            self.push_event_to_game(IpcEvent::vehicle_despawn(net_id));
        }
        self.party = PartyState::default();
        self.last_wanted_sent = None;
        self.zone = ZoneControlState { solo: 1, ..ZoneControlState::default() };
        self.activity = ActivityState::default();
        for &id in self.pop_peds.keys() {
            self.push_event_to_game(IpcEvent::pop_despawn(false, id));
        }
        for &id in self.pop_vehs.keys() {
            self.push_event_to_game(IpcEvent::pop_despawn(true, id));
        }
        self.pop_peds.clear();
        self.pop_vehs.clear();
        self.veh_look_asm.clear();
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
                // Only update peers registered by reliable `PlayerJoined` so stale out-of-order
                // UDP packets from an evicted/left player can never resurrect a ghost stand-in.
                if let Some(peer) = self.peers.get_mut(&st.player_id) {
                    peer.track.push(st, now_ms as f64);
                }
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
            UnreliableMsg::VehicleState(st) => {
                if !self.connected || st.owner_id == self.local_id {
                    return;
                }
                if let Some(v) = self.vehicles.get_mut(&st.net_id)
                    && v.owner_id == st.owner_id
                {
                    v.track.push(st, now_ms as f64);
                }
            }
            UnreliableMsg::PopPedBatch { entities, .. } => {
                if !self.connected {
                    return;
                }
                for mut p in entities {
                    if p.net_id == 0 {
                        continue;
                    }
                    if p.model_hash == 0
                        && let Some(prev) = self.pop_peds.get(&p.net_id)
                    {
                        p.model_hash = prev.model_hash();
                    }
                    if p.model_hash != 0 {
                        self.pop_peds
                            .entry(p.net_id)
                            .and_modify(|tr| tr.push(p, now_ms))
                            .or_insert_with(|| PopPedInterp::new(p, now_ms));
                    }
                }
            }
            UnreliableMsg::PopVehBatch { entities, .. } => {
                if !self.connected {
                    return;
                }
                for mut v in entities {
                    if v.net_id == 0 {
                        continue;
                    }
                    if v.model_hash == 0
                        && let Some(prev) = self.pop_vehs.get(&v.net_id)
                    {
                        v.model_hash = prev.model_hash();
                    }
                    if v.model_hash != 0 {
                        self.pop_vehs
                            .entry(v.net_id)
                            .and_modify(|tr| tr.push(v, now_ms))
                            .or_insert_with(|| PopVehInterp::new(v, now_ms));
                    }
                }
            }
            UnreliableMsg::PedPose(pose) => {
                if !self.connected || pose.entity_kind != PoseEntityKind::Player {
                    return;
                }
                let Ok(pid) = u8::try_from(pose.net_id) else {
                    return;
                };
                if pid == 0 || pid == self.local_id {
                    return;
                }
                if let Some(peer) = self.peers.get_mut(&pid) {
                    peer.pose.push(now_ms, pose);
                }
            }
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
                let Some(peer) = self.peers.get_mut(&player_id) else {
                    return;
                };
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
                if player_id == self.local_id {
                    return;
                }
                if player_id != 0
                    && let Some(peer) = self.peers.get_mut(&player_id)
                {
                    peer.waypoint = if active { WaypointSnapshot::at([x, y, z]) } else { WaypointSnapshot::default() };
                }
                self.push_event_to_game(IpcEvent::waypoint(player_id, active, [x, y, z]));
            }
            ReliableMsg::Pong { sent_ms, .. } => {
                let sample = now_ms.saturating_sub(sent_ms) as f64;
                self.rtt_ms = if self.rtt_ms <= 0.0 { sample } else { self.rtt_ms * 0.7 + sample * 0.3 };
                self.health.record_rtt(sample, now_ms);
            }
            ReliableMsg::Goodbye { player_id: 0 } => {
                self.logger.log("server announced shutdown; will reconnect when back online");
                self.reset_connection(now_ms);
            }
            ReliableMsg::VehicleSpawned { net_id, owner_id, tag, model, kind, pos, heading } => {
                let vmode = self.vehicle_delay_mode();
                let mut log_change = false;
                let entry = self.vehicles.entry(net_id).or_insert_with(|| {
                    log_change = true;
                    SharedVehicle {
                        net_id,
                        owner_id,
                        tag,
                        model,
                        kind,
                        pos,
                        heading,
                        last_sent_time_ms: 0,
                        last_sent_at_ms: 0,
                        track: VehicleTrack::with_mode(vmode),
                    }
                });
                if entry.owner_id != owner_id || entry.model != model || entry.kind != kind {
                    log_change = true;
                }
                if entry.owner_id != owner_id {
                    entry.track.clear();
                    entry.last_sent_time_ms = 0;
                    entry.last_sent_at_ms = 0;
                }
                entry.owner_id = owner_id;
                entry.model = model;
                entry.kind = kind;
                // The owner's tag binds its own vehicle; a later echo never overwrites it.
                if owner_id == self.local_id || entry.tag == 0 {
                    entry.tag = tag;
                }
                if log_change {
                    self.logger.log(&format!("vehicle #{net_id} shared (owner #{owner_id}, model {model:#x}, {})", kind.name()));
                }
                self.push_event_to_game(IpcEvent::vehicle_spawned(net_id, owner_id, tag, model, kind as u8, pos, heading));
            }
            ReliableMsg::VehicleOwnerChanged { net_id, new_owner_id } => {
                if let Some(v) = self.vehicles.get_mut(&net_id)
                    && v.owner_id != new_owner_id
                {
                    v.owner_id = new_owner_id;
                    v.track.clear();
                    self.health.record_veh_owner_change(now_ms);
                    self.logger.log(&format!("vehicle #{net_id}: owner is now player #{new_owner_id}"));
                }
                self.push_event_to_game(IpcEvent::vehicle_owner_changed(net_id, new_owner_id));
            }
            ReliableMsg::VehicleDespawn { net_id } => {
                if self.vehicles.remove(&net_id).is_some() {
                    self.logger.log(&format!("vehicle #{net_id} despawned"));
                }
                self.veh_look_asm.remove(&(false, net_id));
                self.push_event_to_game(IpcEvent::vehicle_despawn(net_id));
            }
            ReliableMsg::VehicleAppearance { is_pop, net_id, mode, look_hash, chunk_idx, chunk_count, recipes } => {
                if net_id == 0 || chunk_count == 0 || chunk_count > 4 || chunk_idx >= chunk_count {
                    return;
                }
                if chunk_count == 1 {
                    let slot = VehLookSlot::new(is_pop, net_id, mode, look_hash, &recipes);
                    // SAFETY: `coop-client` is the sole producer for `veh_look_c2g`.
                    let _ = unsafe { self.ipc.push_veh_look_to_game(&slot) };
                    return;
                }
                let key = (is_pop, net_id);
                if self.veh_look_asm.len() >= 64 && !self.veh_look_asm.contains_key(&key) {
                    self.veh_look_asm.clear();
                }
                let asm = self.veh_look_asm.entry(key).or_default();
                if asm.look_hash != look_hash || asm.expected_chunks != chunk_count || asm.mode != mode {
                    asm.look_hash = look_hash;
                    asm.mode = mode;
                    asm.expected_chunks = chunk_count;
                    asm.received_mask = 0;
                    asm.chunks = vec![Vec::new(); usize::from(chunk_count)];
                }
                asm.chunks[usize::from(chunk_idx)] = recipes;
                asm.received_mask |= 1u8 << chunk_idx;
                let want_mask = (1u8 << chunk_count) - 1;
                if asm.received_mask == want_mask {
                    let mut full = Vec::with_capacity(coop_ipc::MAX_VEH_RECIPES);
                    for ch in &asm.chunks {
                        full.extend_from_slice(ch);
                    }
                    let slot = VehLookSlot::new(is_pop, net_id, mode, look_hash, &full);
                    self.veh_look_asm.remove(&key);
                    // SAFETY: `coop-client` is the sole producer for `veh_look_c2g`.
                    let _ = unsafe { self.ipc.push_veh_look_to_game(&slot) };
                }
            }
            ReliableMsg::VehicleDamage { is_pop, net_id, damage } => {
                if net_id == 0 {
                    return;
                }
                self.push_event_to_game(IpcEvent::vehicle_damage(
                    is_pop,
                    net_id,
                    damage.engine_hp,
                    damage.body_hp,
                    damage.petrol_hp,
                    damage.entity_hp,
                    damage.tyre_burst_mask,
                    damage.window_broken_mask,
                    damage.door_broken_mask,
                    damage.dirt_tenths,
                    damage.fixed_epoch,
                ));
            }
            ReliableMsg::Impact(i) => {
                if i.target_id == self.local_id {
                    self.push_event_to_game(IpcEvent::impact(i.target_id, i.attacker_id, i.kind as u8, i.damage, i.weapon, i.bone, i.at));
                }
            }
            ReliableMsg::ReviveState { player_id, state, reviver_id, progress_pct } => {
                if player_id == self.local_id {
                    if self.party.local_revive != state as u8 {
                        self.logger.log(&format!("local revive state: {} (reviver #{reviver_id})", state.name()));
                    }
                    self.party.local_revive = state as u8;
                    self.party.local_revive_pct = progress_pct;
                    self.party.local_reviver = reviver_id;
                } else if let Some(peer) = self.peers.get_mut(&player_id) {
                    peer.revive = state;
                    peer.revive_pct = progress_pct;
                    peer.reviver = reviver_id;
                }
                self.push_event_to_game(IpcEvent::revive_state(player_id, state as u8, reviver_id, progress_pct));
            }
            ReliableMsg::Explosion { player_id, exp_type, at } => {
                if player_id != self.local_id {
                    self.push_event_to_game(IpcEvent::explosion(player_id, exp_type, at));
                }
            }
            ReliableMsg::WantedLevel { level, epoch } => {
                if self.party.party_wanted != level {
                    self.logger.log(&format!("party wanted level: {level} (epoch {epoch})"));
                }
                self.party.party_wanted = level;
                self.party.wanted_epoch = epoch;
                self.push_event_to_game(IpcEvent::wanted_level(level, epoch));
            }
            ReliableMsg::ZoneAssignment { cell_x, cell_y, owner_id, profile, solo } => {
                let is_owner = owner_id == self.local_id;
                self.zone.cell_x = cell_x;
                self.zone.cell_y = cell_y;
                self.zone.owner_id = owner_id;
                self.zone.profile = profile as u8;
                self.zone.solo = u8::from(solo);
                self.zone.is_owner = u8::from(is_owner);
                if solo || is_owner || profile == coop_proto::PopProfile::Off {
                    for &id in self.pop_peds.keys() {
                        self.push_event_to_game(IpcEvent::pop_despawn(false, id));
                    }
                    for &id in self.pop_vehs.keys() {
                        self.push_event_to_game(IpcEvent::pop_despawn(true, id));
                    }
                    self.pop_peds.clear();
                    self.pop_vehs.clear();
                }
                self.push_event_to_game(IpcEvent::zone_assignment(cell_x, cell_y, owner_id, profile as u8, solo));
                self.health.record_zone(is_owner, solo, now_ms);
                self.logger.log(&format!(
                    "zone ({cell_x},{cell_y}) owner=#{owner_id} (me={}, solo={solo}, profile={})",
                    is_owner,
                    profile.name()
                ));
            }
            ReliableMsg::PopDespawn { peds, vehicles } => {
                for id in peds {
                    self.pop_peds.remove(&id);
                    self.push_event_to_game(IpcEvent::pop_despawn(false, id));
                }
                for id in vehicles {
                    self.pop_vehs.remove(&id);
                    self.veh_look_asm.remove(&(true, u32::from(id)));
                    self.push_event_to_game(IpcEvent::pop_despawn(true, id));
                }
            }
            ReliableMsg::PopEntityImpact { is_vehicle, net_id, damage, weapon, bone, at } => {
                self.push_event_to_game(IpcEvent::pop_entity_impact(is_vehicle, net_id, damage, weapon, bone, at));
            }
            ReliableMsg::ActivityStatus { state, kind, progress_pct, timer_sec, score, target_pos, label } => {
                self.activity.state = state;
                self.activity.kind = kind;
                self.activity.progress_pct = progress_pct;
                self.activity.timer_sec = timer_sec;
                self.activity.score = score;
                self.activity.target_pos = target_pos;
                put_str(&mut self.activity.label, &label);
                self.push_event_to_game(IpcEvent::activity_status(state, kind, progress_pct, timer_sec, score, target_pos, &label));
            }
            ReliableMsg::AdminWorld { friendly_fire: Some(ff), .. } => {
                self.ipc.set_friendly_fire(ff);
                self.logger.log(&format!("server friendly fire: {}", if ff { "ON" } else { "OFF" }));
            }
            _ => {}
        }
    }

    fn pump_game_outbound(&mut self, now_ms: u64) {
        // Drain discrete reliable events pushed by the DLL (`game_to_client`).
        // SAFETY: `coop-client` is the sole consumer of `game_to_client`.
        let mut despawn_peds: Vec<u16> = Vec::new();
        let mut despawn_vehs: Vec<u16> = Vec::new();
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
                EventKind::VehicleRegister => {
                    let Some(kind) = VehicleKind::from_u8(ev.role) else { continue };
                    if ev.u64_a == 0 || ev.f32_a.iter().any(|c| !c.is_finite() || c.abs() > coop_proto::MAX_COORD) {
                        continue;
                    }
                    let heading = if ev.f32_b[0].is_finite() { ev.f32_b[0] } else { 0.0 };
                    self.queue_reliable(&ReliableMsg::VehicleRegister { tag: ev.u32_a, model: ev.u64_a, kind, pos: ev.f32_a, heading });
                }
                EventKind::VehicleRequestControl => {
                    let seat = ev.seat().clamp(coop_proto::DRIVER_SEAT, coop_proto::MAX_SEAT);
                    self.queue_reliable(&ReliableMsg::VehicleRequestControl { net_id: ev.u32_a, seat });
                }
                EventKind::VehicleDespawn => {
                    // Only the owner's despawn counts (the server checks too): forget it here as well.
                    if self.vehicles.get(&ev.u32_a).is_some_and(|v| v.owner_id == self.local_id) {
                        self.vehicles.remove(&ev.u32_a);
                        self.logger.log(&format!("vehicle #{} despawned by this game", ev.u32_a));
                    }
                    self.queue_reliable(&ReliableMsg::VehicleDespawn { net_id: ev.u32_a });
                }
                EventKind::Impact => {
                    let Some(kind) = ImpactKind::from_u8(ev.flags) else { continue };
                    if ev.player_id == 0 || ev.f32_a.iter().any(|c| !c.is_finite() || c.abs() > coop_proto::MAX_COORD) {
                        continue;
                    }
                    let damage = ev.u32_a.min(u32::from(coop_proto::MAX_IMPACT_DAMAGE)) as u16;
                    let impact = Impact { target_id: ev.player_id, attacker_id: 0, kind, damage, weapon: ev.u32_b, bone: ev.bone(), at: ev.f32_a };
                    self.queue_reliable(&ReliableMsg::Impact(impact));
                }
                EventKind::Explosion => {
                    if ev.f32_a.iter().all(|c| c.is_finite() && c.abs() <= coop_proto::MAX_COORD) && (-1..=255).contains(&ev.exp_type()) {
                        self.queue_reliable(&ReliableMsg::Explosion { player_id: self.local_id, exp_type: ev.exp_type(), at: ev.f32_a });
                    }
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
                EventKind::PopDespawn => {
                    let net_id = ev.u32_a as u16;
                    if net_id != 0 {
                        if ev.flags != 0 {
                            despawn_vehs.push(net_id);
                        } else {
                            despawn_peds.push(net_id);
                        }
                    }
                }
                EventKind::PopEntityImpact => {
                    let (net_id, damage) = ev.pop_impact_net_id_and_damage();
                    if net_id != 0
                        && damage > 0
                        && ev.f32_a.iter().all(|c| c.is_finite() && c.abs() <= coop_proto::MAX_COORD)
                    {
                        self.queue_reliable(&ReliableMsg::PopEntityImpact {
                            is_vehicle: ev.flags != 0,
                            net_id,
                            damage: damage.min(coop_proto::MAX_IMPACT_DAMAGE),
                            weapon: ev.u32_b,
                            bone: ev.bone(),
                            at: ev.f32_a,
                        });
                    }
                }
                EventKind::ActivityCmd => {
                    self.queue_reliable(&ReliableMsg::ActivityCmd {
                        action: ev.flags,
                        kind: ev.role,
                        param: ev.u32_a as u16,
                    });
                }
                EventKind::VehicleDamage => {
                    let (
                        is_pop,
                        net_id,
                        engine_hp,
                        body_hp,
                        petrol_hp,
                        entity_hp,
                        tyre_burst_mask,
                        window_broken_mask,
                        door_broken_mask,
                        dirt_tenths,
                        fixed_epoch,
                    ) = ev.decode_vehicle_damage();
                    if net_id != 0 {
                        self.queue_reliable(&ReliableMsg::VehicleDamage {
                            is_pop,
                            net_id,
                            damage: coop_proto::VehicleDamageState {
                                engine_hp,
                                body_hp,
                                petrol_hp,
                                entity_hp,
                                tyre_burst_mask,
                                window_broken_mask,
                                door_broken_mask,
                                dirt_tenths,
                                fixed_epoch,
                            },
                        });
                    }
                }
                _ => {}
            }
        }
        if !despawn_peds.is_empty() || !despawn_vehs.is_empty() {
            self.queue_reliable(&ReliableMsg::PopDespawn { peds: despawn_peds, vehicles: despawn_vehs });
        }

        // Drain outbound vehicle appearance snapshots captured by the DLL and send reliably.
        // SAFETY: `coop-client` is the sole consumer for `veh_look_g2c`.
        while let Some(slot) = unsafe { self.ipc.pop_veh_look_from_game() } {
            if !self.connected || slot.net_id == 0 {
                continue;
            }
            for chunk in vehicle_appearance_chunks(slot.is_pop != 0, slot.net_id, slot.mode, slot.look_hash, slot.as_slice()) {
                self.queue_reliable(&chunk);
            }
        }

        let g_hb = self.ipc.header_raw().game_heartbeat.load(Ordering::Acquire);
        let live = self.game_live.observe(g_hb, GAME_LIVE_MS);

        if live && let Some(loc) = self.ipc.read_local() && loc.valid != 0 {
            let paused = loc.flags & pflag::PAUSED != 0;
            let elapsed = now_ms.saturating_sub(self.last_state_sent_ms);
            let fresh_sample = loc.time_ms != 0 && loc.time_ms != self.last_local_time_ms;
            let should_send = if paused {
                elapsed >= PAUSED_SEND_MS
            } else {
                (fresh_sample && elapsed >= STATE_MIN_SEND_MS) || elapsed >= STATE_SEND_MS
            };
            if should_send {
                self.last_state_sent_ms = now_ms;
                self.last_local_time_ms = loc.time_ms;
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
                    shots: loc.shots,
                    aim_at: loc.aim_at,
                    vehicle_net_id: loc.vehicle_net_id,
                    seat: loc.seat,
                    deck_offset: loc.deck_offset,
                    scenario_hash: if coop_proto::carries_hash(loc.flags, loc.move_sub) { loc.scenario_hash } else { 0 },
                    move_sub: loc.move_sub & coop_proto::mflag::KNOWN,
                    tasks: coop_proto::TaskSig::from_ids(loc.tasks.as_slice().iter().copied()),
                };
                // Stream owned vehicles BEFORE PlayerState so receivers and recorders see the
                // matching same-tick VehicleState first; skip unchanged ticks except keepalive.
                for owned in loc.owned.iter().filter(|o| o.active != 0 && o.net_id != 0) {
                    let Some(v) = self.vehicles.get_mut(&owned.net_id) else { continue };
                    if v.owner_id != self.local_id || owned.pos.iter().chain(&owned.vel).chain(&owned.rot).any(|c| !c.is_finite()) {
                        continue;
                    }
                    let sample_time = owned.time_ms.max(1);
                    if sample_time == v.last_sent_time_ms && now_ms.saturating_sub(v.last_sent_at_ms) < VEH_KEEPALIVE_SEND_MS {
                        continue;
                    }
                    v.last_sent_time_ms = sample_time;
                    v.last_sent_at_ms = now_ms;
                    v.pos = owned.pos;
                    v.heading = owned.rot[2];
                    let vseq = self.vstate_seq;
                    self.vstate_seq = self.vstate_seq.wrapping_add(1);
                    let vs = VehicleState {
                        net_id: owned.net_id,
                        owner_id: self.local_id,
                        seq: vseq,
                        time_ms: sample_time,
                        pos: owned.pos,
                        vel: owned.vel.map(|c| c.clamp(-499.0, 499.0)),
                        rot: owned.rot.map(|c| c.clamp(-99.0, 99.0)),
                        flags: owned.flags & coop_proto::vflag::KNOWN,
                        steer_i8: owned.steer_i8,
                        yaw_rate_mrad: owned.yaw_rate_mrad,
                    };
                    self.send_unreliable(&UnreliableMsg::VehicleState(vs));
                }
                self.send_unreliable(&UnreliableMsg::PlayerState(st));
                // Stream universal skeletal pose alongside on-foot PlayerState (never while seated in a vehicle).
                if loc.flags & pflag::IN_VEHICLE == 0
                    && let Some(lp) = self.ipc.read_local_pose()
                    && lp.active != 0
                    && lp.count > 0
                {
                    let pseq = self.pose_seq;
                    self.pose_seq = self.pose_seq.wrapping_add(1);
                    let cnt = usize::from(lp.count).min(MAX_POSE_BONES);
                    let bones = lp.bones[..cnt].iter().map(|b| PackedBone { bone_id: b.bone_id, quat: b.quat }).collect();
                    let pose = PedPoseState {
                        entity_kind: PoseEntityKind::Player,
                        net_id: u32::from(self.local_id),
                        seq: pseq,
                        time_ms: lp.time_ms.max(1),
                        root_bone_id: lp.root_bone_id,
                        root_delta_mm: lp.root_delta_mm,
                        pelvis_bone_id: lp.pelvis_bone_id,
                        pelvis_delta_mm: lp.pelvis_delta_mm,
                        bones,
                    };
                    self.send_unreliable(&UnreliableMsg::PedPose(pose));
                }
            }
            // Party wanted level: report once the DLL applied an epoch, on every change.
            if loc.wanted_epoch != 0 && self.last_wanted_sent != Some((loc.wanted_level, loc.wanted_epoch)) {
                self.last_wanted_sent = Some((loc.wanted_level, loc.wanted_epoch));
                self.queue_reliable(&ReliableMsg::WantedReport { level: loc.wanted_level.min(coop_proto::MAX_WANTED), epoch: loc.wanted_epoch });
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
            // Phase 4: when this client is the shared-cell Population Owner, stream LocalPopSnapshot at 10 Hz.
            if self.zone.solo == 0
                && self.zone.is_owner != 0
                && self.zone.profile != 0
                && now_ms.saturating_sub(self.last_pop_sent_ms) >= POP_SEND_MS
                && let Some(pop) = self.ipc.read_pop_local()
            {
                self.last_pop_sent_ms = now_ms;
                let mut vehs = Vec::with_capacity(usize::from(pop.veh_count).min(MAX_POP_VEHS));
                for v in pop.vehs.iter().take(usize::from(pop.veh_count).min(MAX_POP_VEHS)) {
                    if v.active == 0 || v.net_id == 0 || v.pos.iter().chain(&v.vel).chain(&v.rot).any(|c| !c.is_finite()) {
                        continue;
                    }
                    vehs.push(PopVehState {
                        net_id: v.net_id,
                        kind: PopVehKind::from_u8(v.kind).unwrap_or_default(),
                        veh_kind: VehicleKind::from_u8(v.veh_kind).unwrap_or_default(),
                        model_hash: v.model_hash,
                        pos: v.pos,
                        vel: v.vel.map(|c| c.clamp(-499.0, 499.0)),
                        rot: v.rot.map(|c| c.clamp(-99.0, 99.0)),
                        steer_i8: v.steer_i8,
                        flags: v.flags & vflag::KNOWN,
                    });
                }
                let mut peds = Vec::with_capacity(usize::from(pop.ped_count).min(MAX_POP_PEDS));
                for p in pop.peds.iter().take(usize::from(pop.ped_count).min(MAX_POP_PEDS)) {
                    if p.active == 0 || p.net_id == 0 || p.pos.iter().chain(&p.vel).any(|c| !c.is_finite()) {
                        continue;
                    }
                    peds.push(PopPedState {
                        net_id: p.net_id,
                        kind: PopPedKind::from_u8(p.kind).unwrap_or_default(),
                        model_hash: p.model_hash,
                        pos: p.pos,
                        vel: p.vel.map(|c| c.clamp(-499.0, 499.0)),
                        heading: if p.heading.is_finite() { p.heading } else { 0.0 },
                        health: p.health,
                        weapon: p.weapon,
                        flags: p.flags & pop_pflag::KNOWN,
                        veh_net_id: p.veh_net_id,
                        seat: p.seat.clamp(coop_proto::DRIVER_SEAT, coop_proto::MAX_SEAT),
                    });
                }
                if !vehs.is_empty() {
                    let seq = self.pop_out_seq;
                    self.pop_out_seq = self.pop_out_seq.wrapping_add(1);
                    for batch in pop_veh_batches(self.zone.cell_x, self.zone.cell_y, seq, &vehs) {
                        self.send_unreliable(&batch);
                    }
                }
                if !peds.is_empty() {
                    let seq = self.pop_out_seq;
                    self.pop_out_seq = self.pop_out_seq.wrapping_add(1);
                    for batch in pop_ped_batches(self.zone.cell_x, self.zone.cell_y, seq, &peds) {
                        self.send_unreliable(&batch);
                    }
                }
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

    fn vehicle_slots(&self, now_ms: u64) -> [VehicleSlot; MAX_VEHICLE_SLOTS] {
        let mut out = [VehicleSlot::default(); MAX_VEHICLE_SLOTS];
        // Vehicles others own, nearest the local player first (stable), then our own.
        let me = self.ipc.read_local().filter(|l| l.valid != 0).map(|l| l.pos);
        let dist = |v: &SharedVehicle| me.map_or(0.0, |m| coop_proto::interp::distance(m, v.track.newest().map_or(v.pos, |s| s.pos)));
        let mut order: Vec<&SharedVehicle> = self.vehicles.values().collect();
        order.sort_by(|a, b| {
            let mine = |v: &SharedVehicle| v.owner_id == self.local_id;
            mine(a).cmp(&mine(b)).then(dist(a).total_cmp(&dist(b))).then(a.net_id.cmp(&b.net_id))
        });
        for (dst, v) in out.iter_mut().zip(order) {
            *dst = VehicleSlot {
                active: 1,
                kind: v.kind as u8,
                owner_id: v.owner_id,
                net_id: v.net_id,
                model: v.model,
                tag: v.tag,
                age_ms: u32::MAX,
                pos: v.pos,
                rot: [0.0, 0.0, v.heading],
                ..VehicleSlot::default()
            };
            if v.owner_id != self.local_id
                && let Some((st, _)) = v.track.sample(now_ms as f64)
            {
                dst.age_ms = (now_ms as f64 - v.track.heard_ms()).clamp(0.0, f64::from(u32::MAX - 1)) as u32;
                dst.pos = st.pos;
                dst.vel = st.vel;
                dst.rot = st.rot;
                dst.flags = st.flags;
                dst.steer_i8 = st.steer_i8;
                dst.yaw_rate_mrad = st.yaw_rate_mrad;
            }
        }
        out
    }

    fn write_ipc(&mut self, now_ms: u64) {
        self.party.vehicle_count = self.vehicles.len().min(255) as u8;
        let mut client_state = ClientState {
            world: self.world,
            remotes: [RemotePlayerSlot::default(); MAX_REMOTES],
            party: self.party,
            vehicles: self.vehicle_slots(now_ms),
        };
        let mut remote_poses = RemotePoseTable::default();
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
                revive: peer.revive as u8,
                revive_pct: peer.revive_pct,
                reviver: peer.reviver,
                ..RemotePlayerSlot::default()
            };
            put_str(&mut slot.name, &peer.name);
            let mut pose_delay_ms = 60u64;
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
                slot.vehicle_net_id = st.vehicle_net_id;
                slot.seat = st.seat;
                slot.deck_offset = st.deck_offset;
                slot.scenario_hash = if coop_proto::carries_hash(st.flags, st.move_sub) { st.scenario_hash } else { 0 };
                slot.move_sub = st.move_sub & coop_proto::mflag::KNOWN;
                slot.tasks = task_slot(&st.tasks);
                slot.shots = st.shots;
                let d = peer.track.delay_ms();
                max_delay = max_delay.max(d);
                pose_delay_ms = d.round().clamp(20.0, 250.0) as u64;
            } else {
                slot.age_ms = u32::MAX;
            }
            if let Some((pose, age_ms)) = peer.pose.sample(now_ms, pose_delay_ms)
                && !pose.bones.is_empty()
            {
                let mut pslot = PoseSlot {
                    active: 1,
                    player_id: peer.id,
                    count: pose.bones.len().min(MAX_POSE_BONES) as u8,
                    _pad0: 0,
                    time_ms: pose.time_ms,
                    age_ms,
                    root_bone_id: pose.root_bone_id,
                    pelvis_bone_id: pose.pelvis_bone_id,
                    root_delta_mm: pose.root_delta_mm,
                    pelvis_delta_mm: pose.pelvis_delta_mm,
                    bones: [PoseBone::default(); MAX_POSE_BONES],
                };
                for (dst, src) in pslot.bones.iter_mut().zip(pose.bones.iter().take(MAX_POSE_BONES)) {
                    *dst = PoseBone { bone_id: src.bone_id, quat: src.quat };
                }
                remote_poses.slots[count] = pslot;
            }
            client_state.remotes[count] = slot;
            count += 1;
        }

        self.ipc.write_client(&client_state);
        self.ipc.write_remote_poses(&remote_poses);

        // Prune stale Phase 4 mirrored population entries and write 50 Hz interpolated RemotePopSnapshot.
        self.pop_peds.retain(|_, tr| now_ms.saturating_sub(tr.heard_ms()) <= POP_STALE_MS);
        self.pop_vehs.retain(|_, tr| now_ms.saturating_sub(tr.heard_ms()) <= POP_STALE_MS);
        let mut pop_remote = RemotePopSnapshot {
            zone: self.zone,
            activity: self.activity,
            peds: [PopPedSlot::default(); MAX_POP_PEDS],
            vehs: [PopVehSlot::default(); MAX_POP_VEHS],
        };
        let mut ped_cnt = 0usize;
        for (dst, tr) in pop_remote.peds.iter_mut().zip(self.pop_peds.values()) {
            let p = tr.sample(now_ms);
            let age_ms = now_ms.saturating_sub(tr.heard_ms()).min(u64::from(u32::MAX - 1)) as u32;
            *dst = PopPedSlot {
                active: 1,
                kind: p.kind as u8,
                seat: p.seat,
                _pad0: 0,
                net_id: p.net_id,
                veh_net_id: p.veh_net_id,
                flags: p.flags,
                health: p.health,
                weapon: p.weapon,
                model_hash: p.model_hash,
                pos: p.pos,
                vel: p.vel,
                heading: p.heading,
                age_ms,
            };
            ped_cnt += 1;
        }
        let mut veh_cnt = 0usize;
        for (dst, tr) in pop_remote.vehs.iter_mut().zip(self.pop_vehs.values()) {
            let v = tr.sample(now_ms);
            let age_ms = now_ms.saturating_sub(tr.heard_ms()).min(u64::from(u32::MAX - 1)) as u32;
            *dst = PopVehSlot {
                active: 1,
                kind: v.kind as u8,
                veh_kind: v.veh_kind as u8,
                steer_i8: v.steer_i8,
                net_id: v.net_id,
                flags: v.flags,
                model_hash: v.model_hash,
                pos: v.pos,
                vel: v.vel,
                rot: v.rot,
                age_ms,
                _pad0: 0,
            };
            veh_cnt += 1;
        }
        pop_remote.zone.ped_count = ped_cnt as u8;
        pop_remote.zone.veh_count = veh_cnt as u8;
        self.ipc.write_pop_remote(&pop_remote);

        self.heartbeat = self.heartbeat.wrapping_add(1);
        let hdr = self.ipc.header_raw();
        hdr.server_connected.store(u8::from(self.connected), Ordering::Release);
        hdr.local_player_id.store(self.local_id, Ordering::Release);
        hdr.assigned_role.store(self.assigned_role as u8, Ordering::Release);
        hdr.remote_count.store(count as u8, Ordering::Release);
        hdr.rtt_ms.store(self.rtt_ms.round().clamp(0.0, f64::from(u16::MAX)) as u16, Ordering::Relaxed);
        hdr.interp_delay_ms.store(max_delay.round().clamp(0.0, f64::from(u16::MAX)) as u16, Ordering::Relaxed);
        hdr.server_tick.store(self.world.server_tick, Ordering::Relaxed);
        hdr.vehicle_count.store(self.party.vehicle_count, Ordering::Relaxed);
        hdr.local_revive.store(self.party.local_revive, Ordering::Relaxed);
        // The local player's revive progress, or that of the teammate they kneel beside.
        let reviving = self.peers.values().find(|p| p.revive == ReviveKind::Reviving && p.reviver == self.local_id).map(|p| p.revive_pct);
        hdr.revive_pct.store(reviving.unwrap_or(self.party.local_revive_pct), Ordering::Relaxed);
        hdr.party_wanted.store(self.party.party_wanted, Ordering::Relaxed);
        hdr.pop_profile.store(self.zone.profile, Ordering::Relaxed);
        let zone_role = if self.zone.solo != 0 {
            0
        } else if self.zone.is_owner != 0 {
            1
        } else {
            2
        };
        hdr.zone_role.store(zone_role, Ordering::Relaxed);
        hdr.activity_state.store(self.activity.state, Ordering::Relaxed);
        hdr.activity_kind.store(self.activity.kind, Ordering::Relaxed);
        hdr.activity_progress_pct.store(self.activity.progress_pct, Ordering::Relaxed);
        hdr.activity_timer_sec.store(self.activity.timer_sec, Ordering::Relaxed);
        hdr.activity_score.store(self.activity.score, Ordering::Relaxed);
        hdr.client_heartbeat.store(self.heartbeat, Ordering::Release);
    }

    fn shutdown(&mut self) {
        let now_ms = self.now_ms();
        if let Some(line) = self.health.finish(now_ms) {
            self.logger.log(&line);
        }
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
        hdr.vehicle_count.store(0, Ordering::Relaxed);
        hdr.party_wanted.store(0, Ordering::Relaxed);
    }
}

/// Copies a wire task signature into its shared-memory slot.
fn task_slot(sig: &coop_proto::TaskSig) -> coop_ipc::TaskSigSlot {
    const _: () = assert!(coop_proto::MAX_TASK_SIG == coop_ipc::MAX_TASK_SIG);
    let ids = sig.as_slice();
    let mut slot = coop_ipc::TaskSigSlot { len: ids.len() as u8, ..coop_ipc::TaskSigSlot::default() };
    slot.ids[..ids.len()].copy_from_slice(ids);
    slot
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_veh(x: f32, vx: f32, yaw: f32, steer: i8) -> PopVehState {
        PopVehState {
            net_id: 42,
            kind: PopVehKind::Ambient,
            veh_kind: VehicleKind::Ground,
            model_hash: 0x3d45_e1e6_9ec0_9232,
            pos: [x, 10.0, 5.0],
            vel: [vx, 0.0, 0.0],
            rot: [0.0, 0.0, yaw],
            steer_i8: steer,
            flags: vflag::ENGINE_ON | vflag::ON_WHEELS,
        }
    }

    fn mk_ped(x: f32, vx: f32, heading: f32) -> PopPedState {
        PopPedState {
            net_id: 77,
            kind: PopPedKind::Ambient,
            model_hash: 0xfbf1_dae4_1545_b75d,
            pos: [x, 4.0, 1.0],
            vel: [vx, 0.0, 0.0],
            heading,
            health: 200,
            weapon: 0,
            flags: 0,
            veh_net_id: 0,
            seat: 0,
        }
    }

    #[test]
    fn pop_veh_interp_advances_monotonically_at_50_hz_across_10_hz_batches_and_wraps_angles() {
        let d = POP_INTERP_DELAY_MS as u64;
        let mut tr = PopVehInterp::new(mk_veh(0.0, 12.0, 6.20, -40), 1_000);
        // Feed 10 Hz batches at t = 1100, 1200, 1300, 1400 ms while sampling at 50 Hz (every 20 ms).
        let mut prev_x = tr.sample(1_000 + d).pos[0];
        let mut batch_t = 1_100u64;
        let mut batch_idx = 1u32;

        tr.push(mk_veh(1.2, 12.0, 0.08, 40), 1_100);

        for now in (1_020 + d..=1_480).step_by(20) {
            while batch_t <= now && batch_idx < 5 {
                if batch_t > 1_100 {
                    let bx = batch_idx as f32 * 1.2;
                    let byaw = (0.08 + batch_idx as f32 * 0.05).rem_euclid(std::f32::consts::TAU);
                    tr.push(mk_veh(bx, 12.0, byaw, 60), batch_t);
                }
                batch_idx += 1;
                batch_t += 100;
            }
            let s = tr.sample(now);
            let step_dx = s.pos[0] - prev_x;
            assert!(
                step_dx > 0.05 && step_dx < 0.45,
                "expected smooth ~0.24 m 50 Hz step at t={now}, got dx={step_dx:.4} (x={:.3})",
                s.pos[0]
            );
            if now <= 1_100 + d {
                // Shortest-arc wrap from 6.20 rad -> 0.08 rad crosses 0/2pi cleanly, never sweeping through pi.
                assert!(
                    !(0.25..6.05).contains(&s.rot[2]),
                    "yaw should wrap across 0/2pi short way, got {:.3} at t={now}",
                    s.rot[2]
                );
            }
            prev_x = s.pos[0];
        }
    }

    #[test]
    fn pop_interp_dead_reckons_up_to_240_ms_with_zero_jump_recovery_and_snaps_over_25_m() {
        let d = POP_INTERP_DELAY_MS as u64;
        let mut ped = PopPedInterp::new(mk_ped(0.0, 2.0, 1.5), 1_000);
        ped.push(mk_ped(0.2, 2.0, 1.5), 1_100);

        // At render_ms = 1_100, reaches 0.2 m; simulate dropped 1_200 packet -> dead-reckon.
        let at_edge = ped.sample(1_100 + d).pos[0];
        assert!((at_edge - 0.2).abs() < 1e-4);

        let coast_100 = ped.sample(1_200 + d);
        assert!(coast_100.pos[0] > 0.35 && coast_100.pos[0] < 0.41, "100 ms damped coast: {:?}", coast_100.pos);

        // Beyond 240 ms coast cap, position clamps without drifting indefinitely.
        let coast_240 = ped.sample(1_340 + d);
        let coast_500 = ped.sample(1_600 + d);
        assert!((coast_240.pos[0] - coast_500.pos[0]).abs() < 1e-5, "clamped at 240 ms coast ceiling");
        assert_eq!(coast_500.vel, [0.0, 0.0, 0.0]);

        // Late packet arrives while coasting at t = 1_315: anchor preserves C0 continuity (zero backward snap).
        let mut ped2 = PopPedInterp::new(mk_ped(0.0, 2.0, 1.5), 1_000);
        ped2.push(mk_ped(0.2, 2.0, 1.5), 1_100);
        let before_arrival = ped2.sample(1_300).pos[0];
        ped2.push(mk_ped(0.6, 2.0, 1.5), 1_300);
        let after_arrival = ped2.sample(1_300).pos[0];
        assert!(
            (after_arrival - before_arrival).abs() < 1e-4,
            "late arrival must bridge smoothly from coasted anchor: before={before_arrival}, after={after_arrival}"
        );
        assert!(ped2.sample(1_340).pos[0] > after_arrival);

        // Large teleport / recycle jump (> 25 m) snaps immediately without map-crossing interpolation.
        ped2.push(mk_ped(80.0, 0.0, 0.5), 1_360);
        let snapped = ped2.sample(1_360);
        assert!((snapped.pos[0] - 80.0).abs() < 1e-4, "must snap > 25 m jump immediately: {:?}", snapped.pos);
    }

    #[test]
    fn pop_veh_interp_is_cubic_hermite_at_100_ms_and_never_starves_under_jitter() {
        assert_eq!(POP_INTERP_DELAY_MS, 100.0);
        // A car on a 20 m radius curve at 10 m/s, 15 Hz batches (66 ms) arriving with +/-15 ms jitter.
        let (r, speed) = (20.0f32, 10.0f32);
        let on_curve = |k: u32| {
            let th = k as f32 * 0.033;
            PopVehState {
                pos: [r * th.cos(), r * th.sin(), 5.0],
                vel: [-speed * th.sin(), speed * th.cos(), 0.0],
                rot: [0.0, 0.0, th],
                ..mk_veh(0.0, 0.0, 0.0, 0)
            }
        };
        // 1. Batches arriving with +/-15 ms jitter: the playback point always lies inside
        // the buffer (never dead-reckoning).
        let jittered = |k: u32| 1_000 + u64::from(k) * 66 + if k % 2 == 1 { 15 } else { 0 } - if k % 4 == 2 { 15 } else { 0 };
        let mut tr = PopVehInterp::new(on_curve(0), jittered(0));
        let mut k = 1u32;
        for now in (1_000u64..=2_000).step_by(2) {
            while k <= 18 && jittered(k) <= now {
                tr.push(on_curve(k), jittered(k));
                k += 1;
            }
            if now >= 1_000 + 2 * POP_INTERP_DELAY_MS as u64 {
                let newest_t = tr.samples[tr.len - 1].1;
                assert!(now as f64 - POP_INTERP_DELAY_MS <= newest_t + 1e-9, "starved at {now}");
            }
        }
        // 2. Steady 15 Hz: C1 kinematics along the arc.
        let mut tr = PopVehInterp::new(on_curve(0), 1_000);
        let mut k = 1u32;
        let mut samples = Vec::new();
        for now in (1_000u64..=2_000).step_by(2) {
            while k <= 18 && 1_000 + u64::from(k) * 66 <= now {
                tr.push(on_curve(k), 1_000 + u64::from(k) * 66);
                k += 1;
            }
            if now >= 1_000 + 2 * POP_INTERP_DELAY_MS as u64 {
                samples.push((now, tr.sample(now)));
            }
        }
        // The finite-difference velocity never jumps (a straight chord would jump by
        // ~speed * 0.05 rad = 0.5 m/s at every batch on this curve).
        let fd: Vec<[f32; 2]> = samples
            .windows(2)
            .map(|w| {
                let dt = (w[1].0 - w[0].0) as f32 / 1000.0;
                [(w[1].1.pos[0] - w[0].1.pos[0]) / dt, (w[1].1.pos[1] - w[0].1.pos[1]) / dt]
            })
            .collect();
        let max_jump = fd.windows(2).map(|w| (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1])).fold(0.0f32, f32::max);
        assert!(max_jump < 0.25, "velocity must stay continuous across batches, max jump {max_jump:.3} m/s");
        // The path follows the arc, not the chords, and the speed stays near 10 m/s.
        for (_, st) in &samples {
            let radius = st.pos[0].hypot(st.pos[1]);
            assert!((radius - r).abs() < 0.05, "off the curve: radius {radius:.4}");
            let v = st.vel[0].hypot(st.vel[1]);
            assert!((v - speed).abs() < 1.0, "speed {v:.3}");
        }
        // A (nearly) parked car stays a straight chord (no spline wobble from jitter).
        let parked_a = PopVehState { vel: [0.05, 0.0, 0.0], ..mk_veh(0.0, 0.0, 0.0, 0) };
        let parked_b = PopVehState { pos: [0.01, 10.0, 5.0], vel: [0.0; 3], ..parked_a };
        let (p, _) = pop_veh_segment(&parked_a, &parked_b, 100.0, 0.5);
        assert!((p[0] - 0.005).abs() < 1e-6);
    }

    #[test]
    fn pop_interp_blends_noisy_10hz_velocities_and_clamps_horizon_smoothly() {
        let mut tr = PopVehInterp::new(mk_veh(0.0, 10.0, 0.0, 0), 1_000);
        // Noisy velocity spike (20.0 m/s) blends as 0.65 * 20.0 + 0.35 * 10.0 = 16.5 m/s.
        tr.push(mk_veh(1.0, 20.0, 0.0, 0), 1_100);
        let d = POP_INTERP_DELAY_MS as u64;
        let s_at_1100 = tr.sample(1_100 + d);
        assert!(
            (s_at_1100.vel[0] - 16.5).abs() < 1e-4,
            "expected 0.65*new + 0.35*prev = 16.5 m/s, got {}",
            s_at_1100.vel[0]
        );

        // Smooth C1 coasting decays velocity continuously to 0 at +240 ms without overshooting next packet.
        let near_end = tr.sample(1_335 + d); // +235 ms coast
        let at_end = tr.sample(1_340 + d); // +240 ms coast
        assert!(near_end.vel[0] > 0.0 && near_end.vel[0] < 1.0, "smooth velocity taper near horizon: {}", near_end.vel[0]);
        assert_eq!(at_end.vel[0], 0.0);
        assert!((at_end.pos[0] - near_end.pos[0]).abs() < 0.01, "C1 tangent landing at horizon ceiling");
    }

    #[test]
    fn client_health_stats_tracks_rapid_zone_flips_and_rtt() {
        let mut h = ClientHealthStats::default();
        assert!(h.finish(10_000).is_none());
        h.record_zone(true, false, 1_000);
        h.record_zone(false, false, 3_000); // rapid flip (2 s <= 10 s)
        h.record_zone(true, false, 20_000); // slow flip (17 s > 10 s)
        h.record_veh_owner_change(25_000);
        h.record_rtt(40.0, 30_000);
        h.record_rtt(160.0, 35_000);
        assert_eq!(h.zone_updates, 3);
        assert_eq!(h.zone_role_flips, 2);
        assert_eq!(h.rapid_role_flips, 1);
        assert_eq!(h.veh_owner_changes, 1);
        let rep = h.poll_periodic(125_000, true).expect("periodic report due");
        assert!(rep.contains("role_flips=2"));
        assert!(rep.contains("rapid<=10s=1"));
        assert!(rep.contains("avg=100ms/max=160ms"));
        assert!(h.finish(130_000).unwrap().contains("health [final"));
    }
}

