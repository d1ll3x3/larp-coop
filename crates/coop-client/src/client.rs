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

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use coop_ipc::{
    ActivityState, AnimActionSlot, AuthoritativeWorld, ClientState, EventKind, Ipc, IpcEvent, Liveness, LocalAnimSlot, LocalPopSnapshot,
    MAX_ANIM_EDGES, MAX_ANIM_LAYERS, MAX_OUTFIT_ITEMS, MAX_POP_PEDS, MAX_POP_VEHS, MAX_POSE_BONES, MAX_REMOTES, MAX_VEHICLE_SLOTS,
    OutfitItemSnapshot, OutfitSnapshot, PartyState, PopFunnelCounters, PopPedSlot, PopVehSlot, PoseBone, PoseSlot, RemoteAnimSlot,
    RemoteAnimTable, RemotePlayerSlot, RemotePopSnapshot, RemotePoseTable, StorySnapshot, VehLookSlot, VehicleSlot, WaypointSnapshot,
    ZoneControlState, put_str,
};
use crate::global_cache::{GlobalPopCache, global_sidecar_path};
use coop_proto::anim::{ActionKind, ActionPhase, ActionRecord, AnimLayer, AnimWireSnapshot, EDGE_REDUNDANCY_MS};
use coop_proto::interp::{DelayMode, Track, VEHICLE_DELAY_MS, VehicleTrack, distance, mix_angle, mix_signed_angle};
use coop_proto::{
    Impact, ImpactKind, Key, MAX_POP_BATCH_BODY_BYTES, MAX_POP_PED_BATCH, MAX_POP_PED_DATAGRAMS_PER_TICK, MAX_POP_VEH_BATCH,
    MAX_POP_VEH_DATAGRAMS_PER_TICK, PackedBone, Packet, PedPoseState, PlayerState, PopPedKind, PopPedState, PopProfile, PopRotationScheduler,
    PopTelemetrySummary, PopTier, PopVehKind, PopVehState, PoseBuffer, PoseEntityKind, Protagonist, ReliableChannel, ReliableMsg, ReplayGuard,
    ReviveKind, RotationCandidate, StoryAction, StoryCmd, UnreliableMsg, VERSION, VehicleKind, VehicleState, appearance_chunks,
    classify_ped_tier, classify_veh_tier, encode_reliable_payload, new_run, open_packet, pflag, pop_despawn_chunks, pop_despawn_reason,
    pop_ped_batches, pop_ped_wire_size, pop_pflag, pop_presence_manifest_chunks, pop_veh_batches, pop_veh_wire_size, seal_reliable,
    seal_unreliable, vehicle_appearance_chunks, vflag,
};

const HELLO_EVERY_MS: u64 = 500;
const PING_EVERY_MS: u64 = 1_000;
const HEALTH_EVERY_MS: u64 = 1_000;
const POP_SEND_MS: u64 = 66;
const POP_STALE_MS: u64 = 4_500;
/// Dead-link safety lease under `PopProfile::Full` (ms); steady-state entities never disappear
/// while waiting for rotation turns and are retired via explicit `PopDespawn` or session reset.
const POP_CLIENT_ORPHAN_LEASE_MS: u64 = 25_000;
/// Owner fragmented `PopPresenceManifest` broadcast cadence (ms).
const POP_MANIFEST_EVERY_MS: u64 = 2_000;
/// Client -> Server `PopTelemetryReport` cadence (ms).
const POP_TELEMETRY_EVERY_MS: u64 = 2_000;
/// Owner uplink model-hash keyframe refresh interval (ms).
const POP_UPLINK_KEYFRAME_MS: u64 = 2_000;
/// Maximum outbound `VehicleAppearance { is_pop: true }` chunks admitted per 100 ms.
const COSMETIC_CHUNKS_PER_100MS: u8 = 2;
/// Maximum `ReliableChannel::pending_len()` before pausing outbound cosmetic admissions.
const COSMETIC_RELIABLE_PENDING_CEILING: usize = 16;
/// Maximum queued outbound cosmetic chunks before dropping the oldest cosmetic chunk.
const MAX_COSMETIC_QUEUE: usize = 512;
/// Maximum concurrent incoming multi-chunk `VehicleAppearance` assemblies.
const MAX_VEH_LOOK_ASM: usize = 256;
/// Maximum retained client-side population despawn tombstones per kind (prevents unbounded
/// growth under extreme churn within the `50 s` tombstone TTL window).
const MAX_CLIENT_POP_TOMBSTONES: usize = 4_096;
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
/// Warm `Solo` `Full`-profile global registry uplink cadence (ms, 4 Hz, `1+1` datagrams)
/// active only while other players are in the session so convergence starts pre-warmed.
const POP_SOLO_UPLINK_MS: u64 = 250;
/// Post-handoff client-side settle window (ms) suppressing outgoing non-owner `VehicleDamage` bounces.
const GUEST_DAMAGE_HANDOFF_GRACE_MS: u64 = 2_000;
/// Horizontal/vertical speed threshold (m/s) below which a stationary parked vehicle never coasts.
const PARKED_VEH_COAST_SPEED_MPS: f32 = 0.35;
/// Horizontal speed threshold (m/s) below which an empty/idling boat never arc-extrapolates wave bobbing.
const IDLE_BOAT_COAST_SPEED_MPS: f32 = 1.2;
const PAUSED_SEND_MS: u64 = 333;
const IPC_WRITE_MS: u64 = 6;
/// Steady-state cadence (ms) for rewriting the `90.3 KiB` `RemotePopSnapshot` IPC region
/// (`~62.5 Hz`, matching 60 FPS game loop while reducing atomic bus traffic and seqlock
/// contention by ~2.7x; zone/activity/membership changes still flush immediately on next tick).
const POP_IPC_WRITE_MS: u64 = 16;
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

/// Smoothly decelerates dead-reckoning to zero at `max_coast_ms` (`C^1`-continuous
/// quadratic ease-out) so extrapolation never overshoots and snaps back between packets.
fn damped_coast(pos: [f32; 3], vel: [f32; 3], over_ms: f64, max_coast_ms: f64) -> ([f32; 3], [f32; 3]) {
    if max_coast_ms <= 0.0 {
        return (pos, [0.0; 3]);
    }
    let horizon_s = (max_coast_ms / 1000.0) as f32;
    let u = (over_ms.max(0.0) / max_coast_ms).clamp(0.0, 1.0) as f32;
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
/// Refines an Owner uplink vehicle's scheduling tier so police, mission, sirens,
/// discrete edges, active moving traffic (`speed >= 0.4 m/s`), and occupied vehicles
/// strictly outrank empty stationary parked ambient cars without changing wire protocol.
pub fn prioritize_veh_tier(
    base: PopTier,
    dist_m: f32,
    speed_mps: f32,
    kind: PopVehKind,
    flags: u16,
    occupied: bool,
    discrete_edge: bool,
) -> PopTier {
    if discrete_edge
        || kind == PopVehKind::Police
        || kind == PopVehKind::MissionLocked
        || (flags & (vflag::POLICE_UNIT | vflag::SIRENS | vflag::MISSION_LOCKED)) != 0
    {
        return PopTier::Tier0;
    }
    let dist = if dist_m.is_finite() { dist_m.max(0.0) } else { f32::MAX };
    let moving = speed_mps.is_finite() && speed_mps >= 0.4;
    let active_engine = (flags & vflag::ENGINE_ON) != 0 && (flags & vflag::HANDBRAKE) == 0;
    if moving {
        return if dist <= 55.0 { PopTier::Tier0 } else { base.min(PopTier::Tier1) };
    }
    if occupied {
        return base.min(PopTier::Tier1);
    }
    if active_engine {
        return base.min(PopTier::Tier2);
    }
    if dist <= 35.0 { PopTier::Tier2 } else { PopTier::Tier3 }
}

/// Client-side per-ID population sync diagnostics (arrival latency, reorder & identity hygiene).
#[derive(Debug, Default, Clone)]
pub struct ClientPopDiag {
    pub epoch_started_ms: Option<u64>,
    pub reorder_drops: u64,
    pub identity_resets: u64,
    pub invalid_shared_parent_dropped: u64,
    pub reciprocal_occupant_detaches: u64,
    veh_arrival_ms: Vec<u64>,
    ped_arrival_ms: Vec<u64>,
}

impl ClientPopDiag {
    const MAX_ARRIVAL_SAMPLES: usize = 1024;

    pub fn on_epoch_started(&mut self, now_ms: u64) {
        self.epoch_started_ms = Some(now_ms);
        self.veh_arrival_ms.clear();
        self.ped_arrival_ms.clear();
    }

    pub fn record_arrival(&mut self, is_veh: bool, now_ms: u64) {
        let Some(since) = self.epoch_started_ms else { return };
        let latency = now_ms.saturating_sub(since);
        let target = if is_veh { &mut self.veh_arrival_ms } else { &mut self.ped_arrival_ms };
        if target.len() < Self::MAX_ARRIVAL_SAMPLES {
            target.push(latency);
        }
    }

    pub fn percentile_ms(samples: &[u64], pct: u32) -> Option<u64> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let rank = ((sorted.len() - 1) * usize::try_from(pct.min(100)).unwrap_or(100) + 50) / 100;
        sorted.get(rank).copied()
    }

    pub fn format_summary(&self, live_vehs: usize, live_peds: usize) -> String {
        let vp50 = Self::percentile_ms(&self.veh_arrival_ms, 50).map_or_else(|| "-".into(), |v| format!("{v}ms"));
        let vp95 = Self::percentile_ms(&self.veh_arrival_ms, 95).map_or_else(|| "-".into(), |v| format!("{v}ms"));
        let pp50 = Self::percentile_ms(&self.ped_arrival_ms, 50).map_or_else(|| "-".into(), |v| format!("{v}ms"));
        let pp95 = Self::percentile_ms(&self.ped_arrival_ms, 95).map_or_else(|| "-".into(), |v| format!("{v}ms"));
        format!(
            "pop_diag: live_vehs={live_vehs} live_peds={live_peds} veh_arrive(n={} p50={vp50} p95={vp95}) \
             ped_arrive(n={} p50={pp50} p95={pp95}) reorder_drops={} id_resets={} bad_shared_parent={} detach_occ={}",
            self.veh_arrival_ms.len(),
            self.ped_arrival_ms.len(),
            self.reorder_drops,
            self.identity_resets,
            self.invalid_shared_parent_dropped,
            self.reciprocal_occupant_detaches,
        )
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PopVehInterp {
    samples: [(PopVehState, f64); 4],
    len: usize,
    first_seen_ms: u64,
    heard_ms: u64,
    updates: u32,
    last_pkt: Option<u32>,
}

/// `1`/`true`/`yes` in either environment variable.
fn env_flag(primary: &str, alt: &str) -> bool {
    std::env::var(primary)
        .or_else(|_| std::env::var(alt))
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

/// The world-vehicle state the bridge writes: the RC5 sample, or (opt-in) the same state with its
/// position from B' on the vehicle's per-life arrival history. Falls back to RC5 whenever B' has
/// no estimate (unknown life, too little history, after a cut).
pub(crate) fn shape_pop_veh(
    obs: Option<&mut coop_proto::sync_observe::Observer>,
    apply_b: bool,
    id: u16,
    rc5: PopVehState,
    now_ms: u64,
) -> PopVehState {
    let mut out = rc5;
    if apply_b
        && let Some(o) = obs
        && let Some(p) = o.estimate_b(id, now_ms as f64)
    {
        out.pos = p;
    }
    out
}

impl PopVehInterp {
    pub(crate) fn new(first: PopVehState, now_ms: u64) -> PopVehInterp {
        let mut samples = [(PopVehState::default(), 0.0); 4];
        samples[0] = (first, now_ms as f64);
        PopVehInterp { samples, len: 1, first_seen_ms: now_ms, heard_ms: now_ms, updates: 1, last_pkt: None }
    }

    pub(crate) fn accept_pkt(&mut self, pkt_num: u32) -> bool {
        if self.last_pkt.is_some_and(|prev| !coop_proto::reliable::seq_gt(pkt_num, prev)) {
            return false;
        }
        self.last_pkt = Some(pkt_num);
        true
    }

    pub(crate) fn heard_ms(&self) -> u64 {
        self.heard_ms
    }

    #[cfg(test)]
    pub(crate) fn first_seen_ms(&self) -> u64 {
        self.first_seen_ms
    }

    #[cfg(test)]
    pub(crate) fn updates(&self) -> u32 {
        self.updates
    }

    pub(crate) fn model_hash(&self) -> u64 {
        self.samples[self.len.saturating_sub(1)].0.model_hash
    }

    pub(crate) fn entity_gen(&self) -> u16 {
        self.samples[self.len.saturating_sub(1)].0.entity_gen
    }

    pub(crate) fn push(&mut self, mut next: PopVehState, now_ms: u64) {
        self.heard_ms = now_ms;
        self.updates = self.updates.saturating_add(1);
        let now_f = now_ms as f64;
        let (newest, newest_t) = self.samples[self.len - 1];
        if distance(newest.pos, next.pos) > POP_SNAP_DIST_M
            || (next.model_hash != 0 && newest.model_hash != 0 && next.model_hash != newest.model_hash)
            || (next.entity_gen != 0 && newest.entity_gen != 0 && next.entity_gen != newest.entity_gen)
        {
            self.first_seen_ms = now_ms;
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
            let coast_ms = PopTier::from_u8(first.priority_tier).coast_ms().max(if first.priority_tier == 3 { 0.0 } else { POP_MAX_COAST_MS });
            (out.pos, out.vel) = damped_coast(first.pos, first.vel, render_ms - first_t, coast_ms);
            return out;
        }
        if render_ms <= first_t {
            return first;
        }
        let (newest, newest_t) = self.samples[self.len - 1];
        if render_ms >= newest_t {
            let mut out = newest;
            let coast_ms = PopTier::from_u8(newest.priority_tier).coast_ms().max(if newest.priority_tier == 3 { 0.0 } else { POP_MAX_COAST_MS });
            (out.pos, out.vel) = damped_coast(newest.pos, newest.vel, render_ms - newest_t, coast_ms);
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
    first_seen_ms: u64,
    heard_ms: u64,
    updates: u32,
    last_pkt: Option<u32>,
}

impl PopPedInterp {
    pub(crate) fn new(first: PopPedState, now_ms: u64) -> PopPedInterp {
        let mut samples = [(PopPedState::default(), 0.0); 4];
        samples[0] = (first, now_ms as f64);
        PopPedInterp { samples, len: 1, first_seen_ms: now_ms, heard_ms: now_ms, updates: 1, last_pkt: None }
    }

    pub(crate) fn accept_pkt(&mut self, pkt_num: u32) -> bool {
        if self.last_pkt.is_some_and(|prev| !coop_proto::reliable::seq_gt(pkt_num, prev)) {
            return false;
        }
        self.last_pkt = Some(pkt_num);
        true
    }

    pub(crate) fn heard_ms(&self) -> u64 {
        self.heard_ms
    }

    #[cfg(test)]
    pub(crate) fn first_seen_ms(&self) -> u64 {
        self.first_seen_ms
    }

    #[cfg(test)]
    pub(crate) fn updates(&self) -> u32 {
        self.updates
    }

    pub(crate) fn model_hash(&self) -> u64 {
        self.samples[self.len.saturating_sub(1)].0.model_hash
    }

    pub(crate) fn entity_gen(&self) -> u16 {
        self.samples[self.len.saturating_sub(1)].0.entity_gen
    }

    /// Reciprocally clears seated vehicle links across buffered samples if this ped
    /// was bound to a just-despawned parent vehicle (`is_shared_veh` distinguishes
    /// `SharedVehicle` from `PopVeh` ID namespaces).
    pub(crate) fn detach_parent_vehicle(&mut self, veh_net_id: u32, is_shared_veh: bool) -> bool {
        let mut changed = false;
        for (st, _) in self.samples.iter_mut().take(self.len) {
            let matches_kind = (st.flags & pop_pflag::PARENT_SHARED_VEH != 0) == is_shared_veh;
            if matches_kind && st.veh_net_id == veh_net_id {
                st.veh_net_id = 0;
                st.seat = 0;
                st.flags &= !(pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH | pop_pflag::SEATED_COMPACT);
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn push(&mut self, mut next: PopPedState, now_ms: u64) {
        self.heard_ms = now_ms;
        self.updates = self.updates.saturating_add(1);
        let now_f = now_ms as f64;
        let (newest, newest_t) = self.samples[self.len - 1];
        if distance(newest.pos, next.pos) > POP_SNAP_DIST_M
            || (next.model_hash != 0 && newest.model_hash != 0 && next.model_hash != newest.model_hash)
            || (next.entity_gen != 0 && newest.entity_gen != 0 && next.entity_gen != newest.entity_gen)
        {
            self.first_seen_ms = now_ms;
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
            let coast_ms = PopTier::from_u8(first.priority_tier).coast_ms().max(if first.priority_tier == 3 { 0.0 } else { POP_MAX_COAST_MS });
            (out.pos, out.vel) = damped_coast(first.pos, first.vel, render_ms - first_t, coast_ms);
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
            let coast_ms = PopTier::from_u8(newest.priority_tier).coast_ms().max(if newest.priority_tier == 3 { 0.0 } else { POP_MAX_COAST_MS });
            (out.pos, out.vel) = damped_coast(newest.pos, newest.vel, render_ms - newest_t, coast_ms);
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

#[derive(Debug, Default)]
struct AppearanceAssembly {
    model_key: u64,
    outfit_hash: u32,
    expected_chunks: u8,
    received_mask: u16,
    chunks: Vec<Vec<OutfitItemSnapshot>>,
}

struct RemotePeer {
    id: u8,
    role: Protagonist,
    name: String,
    track: Track,
    /// Monotonic server packet-number floor for this peer's accepted `PlayerState` packets,
    /// rejecting delayed out-of-order datagrams before they enter `Track`.
    last_state_pkt: Option<u32>,
    /// Option B live layered animation state updated directly on ordered packet arrival
    /// (never skipped by `Track::sample` midpoint switching).
    anim_live: Option<AnimWireSnapshot>,
    anim_seq: u32,
    anim_heard_ms: u64,
    anim_time_ms: u32,
    anim_from_live_udp: bool,
    anim_edge_trail: VecDeque<(u64, ActionRecord)>,
    pose: PoseBuffer,
    waypoint: WaypointSnapshot,
    outfit: OutfitSnapshot,
    appearance_asm: AppearanceAssembly,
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
    /// Latest known live world pose (updated on every accepted `VehicleState` and own send,
    /// so handoffs and `STALE_MS` lulls never snap back to stale registration coordinates).
    pos: [f32; 3],
    rot: [f32; 3],
    heading: f32,
    last_flags: u16,
    last_heard_ms: Option<u64>,
    owner_changed_ms: Option<u64>,
    last_sent_time_ms: u32,
    last_sent_at_ms: u64,
    /// Server packet-number floor latched on `VehicleSpawned` / `VehicleOwnerChanged`
    /// so delayed pre-handoff or pre-despawn `VehicleState` packets cannot rewind `track`.
    min_state_pkt: Option<u32>,
    track: VehicleTrack,
}

impl RemotePeer {
    fn new(id: u8, role: Protagonist, name: String, mode: DelayMode) -> RemotePeer {
        RemotePeer {
            id,
            role,
            name,
            track: Track::with_mode(mode),
            last_state_pkt: None,
            anim_live: None,
            anim_seq: 0,
            anim_heard_ms: 0,
            anim_time_ms: 0,
            anim_from_live_udp: false,
            anim_edge_trail: VecDeque::with_capacity(MAX_ANIM_EDGES + 1),
            pose: PoseBuffer::default(),
            waypoint: WaypointSnapshot::default(),
            outfit: OutfitSnapshot::default(),
            appearance_asm: AppearanceAssembly::default(),
            revive: ReviveKind::Alive,
            revive_pct: 0,
            reviver: 0,
        }
    }

    fn clear_anim(&mut self) {
        self.anim_live = None;
        self.anim_heard_ms = 0;
        self.anim_time_ms = 0;
        self.anim_from_live_udp = false;
        self.anim_edge_trail.clear();
    }

    fn ingest_wire_anim(
        &mut self,
        anim: AnimWireSnapshot,
        time_ms: u32,
        now_ms: u64,
        from_live_udp: bool,
        seq_counter: &mut u32,
    ) {
        if anim.is_empty() || !anim.is_well_formed() {
            return;
        }
        if !from_live_udp && self.anim_from_live_udp {
            // Never let a delayed reliable AnimSnapshot overwrite fresher live UDP state.
            return;
        }
        if self.anim_live.is_some_and(|prev| prev.epoch != anim.epoch) {
            self.anim_edge_trail.clear();
        }
        if anim.is_paused() {
            // Never hold pre-pause brief impulses across a pause window where they could
            // be polled or replayed late after unpausing.
            self.anim_edge_trail.clear();
        } else {
            while let Some(&(ts, _)) = self.anim_edge_trail.front() {
                if now_ms.saturating_sub(ts) > EDGE_REDUNDANCY_MS {
                    self.anim_edge_trail.pop_front();
                } else {
                    break;
                }
            }
            for &edge in anim.edge_slice() {
                if let Some((ts, existing)) = self
                    .anim_edge_trail
                    .iter_mut()
                    .find(|(_, e)| e.layer == edge.layer && e.instance_id == edge.instance_id && e.phase == edge.phase)
                {
                    existing.elapsed_ms = existing.elapsed_ms.max(edge.elapsed_ms);
                    *ts = now_ms;
                } else {
                    if self.anim_edge_trail.len() == MAX_ANIM_EDGES {
                        self.anim_edge_trail.pop_front();
                    }
                    self.anim_edge_trail.push_back((now_ms, edge));
                }
            }
        }
        *seq_counter = seq_counter.wrapping_add(1).max(1);
        self.anim_live = Some(anim);
        self.anim_heard_ms = now_ms;
        self.anim_time_ms = time_ms;
        self.anim_seq = *seq_counter;
        if from_live_udp {
            self.anim_from_live_udp = true;
        }
    }
}

/// Converts one IPC [`AnimActionSlot`] into a validated [`ActionRecord`].
pub fn ipc_slot_to_action_record(slot: &AnimActionSlot) -> Option<ActionRecord> {
    let layer = AnimLayer::from_u8(slot.layer)?;
    let kind = ActionKind::from_u8(slot.kind)?;
    let phase = ActionPhase::from_u8(slot.phase)?;
    let rec = ActionRecord {
        layer,
        kind,
        instance_id: slot.instance_id,
        phase,
        elapsed_ms: slot.elapsed_ms,
        param_hash: slot.param_hash,
        flags: slot.flags,
    };
    rec.is_well_formed().then_some(rec)
}

/// Converts one [`ActionRecord`] into an IPC [`AnimActionSlot`].
pub fn action_record_to_ipc_slot(rec: &ActionRecord) -> AnimActionSlot {
    AnimActionSlot {
        layer: rec.layer as u8,
        kind: rec.kind as u8,
        phase: rec.phase as u8,
        flags: rec.flags,
        instance_id: rec.instance_id,
        elapsed_ms: rec.elapsed_ms,
        param_hash: rec.param_hash,
    }
}

/// Validates and converts an IPC [`LocalAnimSlot`] into a Wire `v27` [`AnimWireSnapshot`].
/// Returns `None` when disabled (`valid == 0`, Fallback A) or malformed.
pub fn local_anim_slot_to_wire(slot: &LocalAnimSlot) -> Option<AnimWireSnapshot> {
    if !slot.is_valid() {
        return None;
    }
    let mut wire = AnimWireSnapshot {
        epoch: slot.epoch,
        flags: slot.snap_flags,
        active_len: 0,
        edge_len: 0,
        active: [ActionRecord::default(); MAX_ANIM_LAYERS],
        edges: [ActionRecord::default(); MAX_ANIM_EDGES],
    };
    for raw in slot.active_slice() {
        let rec = ipc_slot_to_action_record(raw)?;
        wire.active[usize::from(wire.active_len)] = rec;
        wire.active_len += 1;
    }
    for raw in slot.edge_slice() {
        let rec = ipc_slot_to_action_record(raw)?;
        wire.edges[usize::from(wire.edge_len)] = rec;
        wire.edge_len += 1;
    }
    (!wire.is_empty() && wire.is_well_formed()).then_some(wire)
}

/// Converts a Wire `v27` [`AnimWireSnapshot`] into an IPC [`LocalAnimSlot`] (used by QA bots & tests).
pub fn wire_anim_to_local_slot(time_ms: u32, seq: u32, wire: &AnimWireSnapshot) -> LocalAnimSlot {
    if wire.is_empty() || !wire.is_well_formed() {
        return LocalAnimSlot::default();
    }
    let mut slot = LocalAnimSlot {
        valid: 1,
        snap_flags: wire.flags,
        active_len: wire.active_len,
        edge_len: wire.edge_len,
        epoch: wire.epoch,
        time_ms,
        seq,
        ..LocalAnimSlot::default()
    };
    for (dst, src) in slot.active.iter_mut().zip(wire.active_slice().iter()) {
        *dst = action_record_to_ipc_slot(src);
    }
    for (dst, src) in slot.edges.iter_mut().zip(wire.edge_slice().iter()) {
        *dst = action_record_to_ipc_slot(src);
    }
    slot
}

/// Validates and converts an IPC [`RemoteAnimSlot`] back into an [`AnimWireSnapshot`].
pub fn remote_anim_slot_to_wire(slot: &RemoteAnimSlot) -> Option<AnimWireSnapshot> {
    if !slot.is_valid() {
        return None;
    }
    let mut wire = AnimWireSnapshot {
        epoch: slot.epoch,
        flags: slot.snap_flags,
        active_len: 0,
        edge_len: 0,
        active: [ActionRecord::default(); MAX_ANIM_LAYERS],
        edges: [ActionRecord::default(); MAX_ANIM_EDGES],
    };
    for raw in slot.active_slice() {
        let rec = ipc_slot_to_action_record(raw)?;
        wire.active[usize::from(wire.active_len)] = rec;
        wire.active_len += 1;
    }
    for raw in slot.edge_slice() {
        let rec = ipc_slot_to_action_record(raw)?;
        wire.edges[usize::from(wire.edge_len)] = rec;
        wire.edge_len += 1;
    }
    (!wire.is_empty() && wire.is_well_formed()).then_some(wire)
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
    updated_ms: u64,
}

pub struct Client<D = UdpSocket> {
    cfg: ClientConfig,
    /// Exclusive OS file lock preventing two `coop-client` processes from sharing one IPC file.
    _ipc_lock: File,
    ipc: Ipc,
    socket: D,
    server_addr: SocketAddr,
    key: Key,
    run: u32,
    pkt_num: u32,
    state_seq: u32,
    started: Instant,
    reliable: ReliableChannel,
    // Apply discrete state in server order. Motion and clock samples bypass this queue.
    next_event: u32,
    events: BTreeMap<u32, (u32, ReliableMsg)>,
    replay: ReplayGuard,
    /// Highest `(server_run, pkt_num)` observed from the server (monotonic per run).
    last_server_pkt: Option<(u32, u32)>,
    /// Fence captured on `reset_connection` so pre-reset packets from the same server run
    /// cannot be accepted while disconnected.
    pre_reset_server: Option<(u32, u32)>,
    /// Active `(server_run, welcome_pkt_num)` latched when `Welcome` is accepted so delayed
    /// packets from a prior session on the same endpoint cannot corrupt reliable or pop state.
    server_session: Option<(u32, u32)>,
    /// Highest accepted `Welcome.server_time_ms` per `server_run`, rejecting retransmitted
    /// old-session `Welcome` packets even when their packet number exceeds `pre_reset_server`.
    last_server_welcome: BTreeMap<u32, u64>,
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
    /// Bounded buffer holding the newest unreliable `PlayerState` per `player_id` that arrived
    /// ahead of a delayed reliable `PlayerJoined` (never shown in IPC until `PlayerJoined` commits,
    /// and gated by `peer_left_pkt` so departed players can never resurrect).
    pending_peer_states: BTreeMap<u8, (u32, PlayerState, u64)>,
    /// Server packet number of the latest `PlayerLeft` per `player_id` within this session.
    peer_left_pkt: BTreeMap<u8, u32>,
    /// Client-process-monotonic sequence counter for `RemoteAnimSlot::seq`, never reset on peer
    /// churn or reconnect so a reused `player_id` with identical `epoch` never collides on `(epoch, seq)`.
    next_remote_anim_seq: u32,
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
    // Beta.1 Option B: authoritative story snapshot, wrap-aware server-run revision guard & per-run command seq.
    story: StorySnapshot,
    story_last_rev: Option<u32>,
    story_cmd_seq: u32,
    pop_peds: BTreeMap<u16, PopPedInterp>,
    pop_vehs: BTreeMap<u16, PopVehInterp>,
    /// Sync v3 S6 observation of A'/B' next to RC5 (`LARP_COOP_SYNC_S6_OBSERVE=1`, log only).
    s6_observer: Option<coop_proto::sync_observe::Observer>,
    s6_last_log_ms: u64,
    /// Pulido: drive the real world-vehicle output with B' (`LARP_COOP_SYNC_B_VEHICLES=1`).
    s6_apply_b: bool,
    /// Wire v30 unbounded Global Active Population Cache (`Option A`: active for Owners, Mirrors & Solo).
    global_cache: GlobalPopCache,
    last_global_sidecar_ms: u64,
    last_global_sidecar_ver: u64,
    /// Reusable heap buffers for 90 KiB IPC v27 full-pool snapshots (0 B stack footprint, 0 per-tick allocs).
    pop_local_scratch: Box<LocalPopSnapshot>,
    pop_local_buf: Box<LocalPopSnapshot>,
    pop_remote_buf: Box<RemotePopSnapshot>,
    last_pop_ipc_write_ms: u64,
    pop_remote_dirty: bool,
    /// Owner uplink 4-tier WDRR schedulers & snapshot-diff state (eliminates `QUEUE_CAP` despawn drops).
    owner_veh_sched: PopRotationScheduler,
    owner_ped_sched: PopRotationScheduler,
    owner_prev_peds: BTreeMap<u16, (u16, u16)>,
    owner_prev_vehs: BTreeMap<u16, (u16, u16)>,
    owner_last_model_ped: HashMap<u16, u64>,
    owner_last_model_veh: HashMap<u16, u64>,
    last_pop_manifest_ms: u64,
    pop_manifest_seq: u16,
    last_pop_telemetry_ms: u64,
    last_mirror_local_pop_read_ms: u64,
    /// Outbound token-bucket paced cosmetic reliable lane (`VehicleAppearance { is_pop: true }`).
    cosmetic_reliable: VecDeque<(u8, Vec<u8>)>,
    cosmetic_last_refill_ms: u64,
    cosmetic_tokens: u8,
    /// Cumulative population lifecycle & funnel telemetry counters.
    pop_telemetry_seq: u32,
    despawn_explicit_total: u32,
    despawn_scope_total: u32,
    despawn_promoted_total: u32,
    despawn_manifest_expired_total: u32,
    look_asm_evicted_total: u32,
    /// Recent server `PopDespawn` tombstones (`net_id -> (despawn_pkt_num, local_ms)`) so
    /// delayed unreliable batches sent before the despawn cannot resurrect stale population.
    pop_ped_despawned: BTreeMap<u16, (u32, u64)>,
    pop_veh_despawned: BTreeMap<u16, (u32, u64)>,
    /// Packet-number floor latched when `ZoneAssignment` clears mirrored population so
    /// delayed pre-transfer unreliable batches cannot resurrect stale population later.
    pop_clear_pkt: Option<u32>,
    /// In-flight reliable chunk reassembly for incoming `VehicleAppearance` (`(is_pop, net_id)`).
    veh_look_asm: BTreeMap<(bool, u32), VehLookAssembly>,
    last_health_sent_ms: u64,
    last_health_engine_known: bool,
    last_pop_sent_ms: u64,
    pop_out_seq: u16,
    last_activity_cmd_seq: u32,
    last_sandbox_cmd_seq: u32,
    last_world_cmd_seq: u32,
    health: ClientHealthStats,
    pop_diag: ClientPopDiag,
}

impl Client {
    pub fn connect(cfg: ClientConfig) -> Result<Client> {
        if cfg.secret.trim().is_empty() {
            bail!("--secret must not be empty");
        }
        let server_addr = resolve_server(&cfg.server)?;
        let bind_addr = if server_addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
        let socket = UdpSocket::bind(bind_addr).context("binding local UDP socket")?;
        socket.set_nonblocking(true).context("setting non-blocking UDP socket")?;

        Self::with_transport(cfg, socket, server_addr)
    }
}

impl<D: coop_proto::transport::Datagram> Client<D> {
    pub fn with_transport(cfg: ClientConfig, socket: D, server_addr: SocketAddr) -> Result<Self> {
        if cfg.secret.trim().is_empty() {
            bail!("--secret must not be empty");
        }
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
            // Clear stale engine pool telemetry from any previous game run so an idle or
            // headless client reusing this IPC file never advertises real-engine capability.
            hdr.ped_pool_pct.store(coop_ipc::POOL_PCT_UNKNOWN, Ordering::Relaxed);
            hdr.veh_pool_pct.store(coop_ipc::POOL_PCT_UNKNOWN, Ordering::Relaxed);
            hdr.alloc_frag_pct.store(coop_ipc::POOL_PCT_UNKNOWN, Ordering::Relaxed);
            hdr.script_veh_used.store(0, Ordering::Relaxed);
            hdr.script_veh_cap.store(0, Ordering::Relaxed);
            hdr.pending_veh_used.store(0, Ordering::Relaxed);
        }
        hdr.client_pid.store(std::process::id(), Ordering::Relaxed);
        hdr.feature_flags.store(cfg.feature_flags, Ordering::Release);
        hdr.server_connected.store(0, Ordering::Release);
        hdr.local_player_id.store(0, Ordering::Release);
        hdr.assigned_role.store(0, Ordering::Release);
        hdr.remote_count.store(0, Ordering::Release);
        ipc.write_remote_anim(&RemoteAnimTable::default());
        ipc.write_story(&StorySnapshot::default());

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
            next_event: 1,
            events: BTreeMap::new(),
            replay: ReplayGuard::default(),
            last_server_pkt: None,
            pre_reset_server: None,
            server_session: None,
            last_server_welcome: BTreeMap::new(),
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
            pending_peer_states: BTreeMap::new(),
            peer_left_pkt: BTreeMap::new(),
            next_remote_anim_seq: 0,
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
            story: StorySnapshot::default(),
            story_last_rev: None,
            story_cmd_seq: 0,
            pop_peds: BTreeMap::new(),
            pop_vehs: BTreeMap::new(),
            s6_observer: (env_flag("LARP_COOP_SYNC_S6_OBSERVE", "COOP_SYNC_S6_OBSERVE")
                || env_flag("LARP_COOP_SYNC_B_VEHICLES", "COOP_SYNC_B_VEHICLES"))
            .then(coop_proto::sync_observe::Observer::default),
            s6_last_log_ms: 0,
            s6_apply_b: env_flag("LARP_COOP_SYNC_B_VEHICLES", "COOP_SYNC_B_VEHICLES"),
            global_cache: GlobalPopCache::default(),
            last_global_sidecar_ms: 0,
            last_global_sidecar_ver: 0,
            pop_local_scratch: LocalPopSnapshot::boxed_default(),
            pop_local_buf: LocalPopSnapshot::boxed_default(),
            pop_remote_buf: RemotePopSnapshot::boxed_default(),
            last_pop_ipc_write_ms: 0,
            pop_remote_dirty: true,
            owner_veh_sched: PopRotationScheduler::new(),
            owner_ped_sched: PopRotationScheduler::new(),
            owner_prev_peds: BTreeMap::new(),
            owner_prev_vehs: BTreeMap::new(),
            owner_last_model_ped: HashMap::new(),
            owner_last_model_veh: HashMap::new(),
            last_pop_manifest_ms: 0,
            pop_manifest_seq: 1,
            last_pop_telemetry_ms: 0,
            last_mirror_local_pop_read_ms: 0,
            cosmetic_reliable: VecDeque::new(),
            cosmetic_last_refill_ms: 0,
            cosmetic_tokens: COSMETIC_CHUNKS_PER_100MS,
            pop_telemetry_seq: 0,
            despawn_explicit_total: 0,
            despawn_scope_total: 0,
            despawn_promoted_total: 0,
            despawn_manifest_expired_total: 0,
            look_asm_evicted_total: 0,
            pop_ped_despawned: BTreeMap::new(),
            pop_veh_despawned: BTreeMap::new(),
            pop_clear_pkt: None,
            veh_look_asm: BTreeMap::new(),
            last_health_sent_ms: 0,
            last_health_engine_known: false,
            last_pop_sent_ms: 0,
            pop_out_seq: 1,
            last_activity_cmd_seq,
            last_sandbox_cmd_seq,
            last_world_cmd_seq,
            health: ClientHealthStats::default(),
            pop_diag: ClientPopDiag::default(),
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

    fn queue_cosmetic_reliable(&mut self, msg: &ReliableMsg) {
        if self.cosmetic_reliable.len() >= MAX_COSMETIC_QUEUE {
            self.cosmetic_reliable.pop_front();
        }
        self.cosmetic_reliable.push_back((msg.kind(), encode_reliable_payload(msg)));
    }

    fn pump_cosmetic_reliable(&mut self, now_ms: u64) {
        if now_ms.saturating_sub(self.cosmetic_last_refill_ms) >= 100 {
            let steps = (now_ms.saturating_sub(self.cosmetic_last_refill_ms) / 100).min(4) as u8;
            self.cosmetic_tokens = self
                .cosmetic_tokens
                .saturating_add(steps.saturating_mul(COSMETIC_CHUNKS_PER_100MS))
                .min(COSMETIC_CHUNKS_PER_100MS);
            self.cosmetic_last_refill_ms = now_ms;
        }
        while self.cosmetic_tokens > 0
            && self.reliable.pending_len() < COSMETIC_RELIABLE_PENDING_CEILING
            && let Some((k, payload)) = self.cosmetic_reliable.pop_front()
        {
            self.reliable.enqueue(k, payload);
            self.cosmetic_tokens -= 1;
        }
    }

    fn clear_owner_uplink_state(&mut self) {
        self.owner_veh_sched.clear();
        self.owner_ped_sched.clear();
        self.owner_prev_peds.clear();
        self.owner_prev_vehs.clear();
        self.owner_last_model_ped.clear();
        self.owner_last_model_veh.clear();
        self.cosmetic_reliable.clear();
    }

    fn push_event_to_game(&self, ev: IpcEvent) {
        // SAFETY: `coop-client` is the sole producer for `client_to_game`.
        let _ = unsafe { self.ipc.client_to_game().push(ev) };
    }

    /// Pushes a `PopDespawn` event without ever allowing bulk population churn (`100..768`
    /// entities) to overflow the `128`-slot `client_to_game` SPSC ring or starve control events.
    ///
    /// `PROMOTED_SHARED` is always pushed immediately so the Mirror releases the live vehicle
    /// handle in place before `VehicleSpawned`; all other despawns are ALSO reflected
    /// authoritatively in `RemotePopSnapshot`, so discrete SPSC events stop once half the ring
    /// (`QUEUE_CAP / 2 = 64`) is occupied.
    fn push_pop_despawn_event_to_game(&self, is_vehicle: bool, net_id: u16, reason: u8) {
        const HEADROOM_LIMIT: u32 = (coop_ipc::QUEUE_CAP / 2) as u32;
        if reason == pop_despawn_reason::PROMOTED_SHARED
            || self.ipc.client_to_game().len() < HEADROOM_LIMIT
        {
            self.push_event_to_game(IpcEvent::pop_despawn_with_reason(is_vehicle, net_id, reason));
        }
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
                    let h = self.ipc.header();
                    let engine_known = h.script_veh_cap > 0
                        || (h.ped_pool_pct != coop_ipc::POOL_PCT_UNKNOWN
                            && h.veh_pool_pct != coop_ipc::POOL_PCT_UNKNOWN);
                    if engine_known != self.last_health_engine_known
                        || now_ms.saturating_sub(self.last_health_sent_ms) >= HEALTH_EVERY_MS
                    {
                        self.send_health_report(now_ms);
                    }
                    if now_ms.saturating_sub(self.last_pop_telemetry_ms) >= POP_TELEMETRY_EVERY_MS
                        && self.zone.profile != 0
                    {
                        self.last_pop_telemetry_ms = now_ms;
                        let summary = self.build_pop_telemetry_summary();
                        self.queue_reliable(&ReliableMsg::PopTelemetryReport(summary));
                    }
                    if (self.zone.profile == PopProfile::Full as u8 || self.global_cache.sync_epoch() != 0)
                        && let Some(req) = self.global_cache.poll_sync_req(now_ms)
                    {
                        self.queue_reliable(&req);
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

            // 3. Pump paced cosmetic reliable lane and flush reliable channel (retransmissions + standalone ACKs).
            self.pump_cosmetic_reliable(now_ms);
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
        self.pending_peer_states.clear();
        self.peer_left_pkt.clear();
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
        self.story = StorySnapshot::default();
        self.story_last_rev = None;
        self.story_cmd_seq = 0;
        self.ipc.write_remote_anim(&RemoteAnimTable::default());
        self.ipc.write_story(&self.story);
        for &id in self.pop_peds.keys() {
            self.push_pop_despawn_event_to_game(false, id, pop_despawn_reason::SESSION_RESET);
        }
        for &id in self.pop_vehs.keys() {
            self.push_pop_despawn_event_to_game(true, id, pop_despawn_reason::SESSION_RESET);
        }
        self.pop_peds.clear();
        if let Some(o) = self.s6_observer.as_mut() {
            for &id in self.pop_vehs.keys() {
                o.cede(id);
            }
        }
        self.pop_vehs.clear();
        self.global_cache.reset();
        self.last_global_sidecar_ms = 0;
        self.last_global_sidecar_ver = 0;
        self.pop_remote_dirty = true;
        self.clear_owner_uplink_state();
        self.pop_ped_despawned.clear();
        self.pop_veh_despawned.clear();
        self.pop_clear_pkt = None;
        self.veh_look_asm.clear();
        self.connected = false;
        self.local_id = 0;
        self.assigned_role = Protagonist::Any;
        self.last_health_engine_known = false;
        self.world = AuthoritativeWorld::default();
        self.last_sent_outfit_hash = 0;
        self.last_sent_waypoint = WaypointSnapshot::default();
        self.fake_waypoint_sent = false;
        self.next_event = 1;
        self.events.clear();
        if let Some(pkt) = self.last_server_pkt {
            self.pre_reset_server = Some(pkt);
        }
        self.server_session = None;
        let prev_run = self.run;
        self.run = loop {
            let next = new_run();
            if next != prev_run {
                break next;
            }
        };
        self.reliable = ReliableChannel::new();
        self.send_hello(now_ms);
    }

    fn send_health_report(&mut self, now_ms: u64) {
        self.last_health_sent_ms = now_ms;
        let h = self.ipc.header();
        self.last_health_engine_known = h.script_veh_cap > 0
            || (h.ped_pool_pct != coop_ipc::POOL_PCT_UNKNOWN
                && h.veh_pool_pct != coop_ipc::POOL_PCT_UNKNOWN);
        let ped_pool_used = self.pop_local_buf.telemetry.ped_pool_used;
        self.queue_reliable(&ReliableMsg::ClientHealthReport {
            ped_pool_pct: h.ped_pool_pct,
            veh_pool_pct: h.veh_pool_pct,
            alloc_frag_pct: h.alloc_frag_pct,
            fps_ok: h.alloc_list_ok,
            script_veh_used: h.script_veh_used,
            script_veh_cap: h.script_veh_cap,
            pending_veh_used: h.pending_veh_used,
            ped_pool_used,
        });
    }

    fn handle_datagram(&mut self, raw: &[u8]) {
        let Ok((hdr, pkt)) = open_packet(&self.key, raw) else {
            return;
        };
        if self.connected {
            if let Some((s_run, min_num)) = self.server_session
                && (hdr.run != s_run || coop_proto::reliable::seq_gt(min_num, hdr.number))
            {
                return;
            }
        } else {
            if let Some((old_run, old_num)) = self.pre_reset_server
                && hdr.run == old_run
                && !coop_proto::reliable::seq_gt(hdr.number, old_num)
            {
                return;
            }
            match &pkt {
                Packet::Reliable { msg: ReliableMsg::Refuse { .. }, .. } => {}
                Packet::Reliable { rel_seq: 1, msg: ReliableMsg::Welcome { server_time_ms, .. }, .. } => {
                    if self.last_server_welcome.get(&hdr.run).is_some_and(|&prev_ms| *server_time_ms <= prev_ms) {
                        return;
                    }
                }
                // While disconnected, drop old-session unreliable packets (including RelAck and
                // WorldTick), non-Welcome reliable packets, and stale Goodbyes before touching
                // ReplayGuard, ReliableChannel, or last_server_pkt.
                _ => return,
            }
        }
        if !self.replay.take(&hdr) {
            return;
        }
        match self.last_server_pkt {
            Some((prev_run, prev_num))
                if prev_run == hdr.run && !coop_proto::reliable::seq_gt(hdr.number, prev_num) => {}
            _ => self.last_server_pkt = Some((hdr.run, hdr.number)),
        }
        let now_ms = self.now_ms();
        self.last_heard_ms = now_ms;
        match pkt {
            Packet::Unreliable(msg) => self.handle_unreliable(msg, hdr.number, now_ms),
            Packet::Reliable { rel_seq, ack, ack_bits, msg } => {
                // Refusals and shutdown notices use one-shot sequence 1 outside
                // the stream. Never let them consume a subsequent Welcome.
                if matches!(msg, ReliableMsg::Refuse { .. } | ReliableMsg::Goodbye { player_id: 0 }) {
                    self.handle_reliable(msg, hdr.number, now_ms);
                    return;
                }
                self.reliable.on_ack(ack, ack_bits);
                if coop_proto::reliable::seq_gt(rel_seq, self.next_event)
                    && rel_seq.wrapping_sub(self.next_event) > u32::BITS {
                    return;
                }
                if !self.reliable.on_receive(rel_seq) {
                    if let Some((a, b)) = self.reliable.take_immediate_ack(now_ms) {
                        self.send_unreliable(&UnreliableMsg::RelAck { ack: a, ack_bits: b });
                    }
                    return;
                }
                if !self.connected
                    && let ReliableMsg::Welcome { server_time_ms, .. } = msg
                {
                    self.server_session = Some((hdr.run, hdr.number));
                    if self.last_server_welcome.len() >= 64 && !self.last_server_welcome.contains_key(&hdr.run) {
                        self.last_server_welcome.clear();
                    }
                    self.last_server_welcome.insert(hdr.run, server_time_ms);
                }
                self.events.insert(rel_seq, (hdr.number, msg));
                while let Some((pkt_num, ready)) = self.events.remove(&self.next_event) {
                    self.next_event = self.next_event.wrapping_add(1).max(1);
                    self.handle_reliable(ready, pkt_num, now_ms);
                }
            }
        }
    }

    fn handle_unreliable(&mut self, msg: UnreliableMsg, pkt_num: u32, now_ms: u64) {
        match msg {
            UnreliableMsg::PlayerState(st) => {
                if !self.connected || st.player_id == 0 || st.player_id == self.local_id {
                    return;
                }
                if let Some(peer) = self.peers.get_mut(&st.player_id) {
                    if peer
                        .last_state_pkt
                        .is_some_and(|prev| !coop_proto::reliable::seq_gt(pkt_num, prev))
                    {
                        return;
                    }
                    peer.last_state_pkt = Some(pkt_num);
                    if !st.anim.is_empty() && st.anim.is_well_formed() {
                        peer.ingest_wire_anim(st.anim, st.time_ms, now_ms, true, &mut self.next_remote_anim_seq);
                    } else {
                        peer.clear_anim();
                    }
                    peer.track.push(st, now_ms as f64);
                } else {
                    // Hold initial snapshot briefly if reliable `PlayerJoined` was delayed/reordered,
                    // while blocking pre-leave packets via `peer_left_pkt` so evicted peers never ghost.
                    let after_leave = self
                        .peer_left_pkt
                        .get(&st.player_id)
                        .is_none_or(|&left_pkt| coop_proto::reliable::seq_gt(pkt_num, left_pkt));
                    if after_leave
                        && (self.pending_peer_states.len() < coop_proto::MAX_PLAYERS
                            || self.pending_peer_states.contains_key(&st.player_id))
                    {
                        let replace = self
                            .pending_peer_states
                            .get(&st.player_id)
                            .is_none_or(|&(prev_pkt, _, _)| coop_proto::reliable::seq_gt(pkt_num, prev_pkt));
                        if replace {
                            self.pending_peer_states.insert(st.player_id, (pkt_num, st, now_ms));
                        }
                    }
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
                    && v.min_state_pkt.is_none_or(|min| coop_proto::reliable::seq_gt(pkt_num, min))
                {
                    v.pos = st.pos;
                    v.rot = st.rot;
                    v.heading = st.rot[2];
                    v.last_flags = st.flags;
                    v.last_heard_ms = Some(now_ms);
                    v.track.push(st, now_ms as f64);
                }
            }
            UnreliableMsg::PopPedBatch { pop_epoch, entities, .. } => {
                if !self.connected || self.zone.solo != 0 || self.zone.is_owner != 0 || self.zone.profile == 0 {
                    return;
                }
                if pop_epoch != 0 && self.zone.pop_epoch != 0 && pop_epoch < self.zone.pop_epoch {
                    return;
                }
                if self.pop_clear_pkt.is_some_and(|min| !coop_proto::reliable::seq_gt(pkt_num, min)) {
                    return;
                }
                for mut p in entities {
                    if p.net_id == 0 {
                        continue;
                    }
                    if let Some(&(despawn_pkt, _)) = self.pop_ped_despawned.get(&p.net_id) {
                        if !coop_proto::reliable::seq_gt(pkt_num, despawn_pkt) {
                            continue;
                        }
                        self.pop_ped_despawned.remove(&p.net_id);
                    }
                    // Validate `PARENT_SHARED_VEH` against live shared vehicles so a stale or
                    // despawned shared vehicle link can never strand mirror peds in `waiting_parent_veh`.
                    if p.flags & pop_pflag::PARENT_SHARED_VEH != 0
                        && p.veh_net_id != 0
                        && !self.vehicles.contains_key(&p.veh_net_id)
                    {
                        self.pop_diag.invalid_shared_parent_dropped =
                            self.pop_diag.invalid_shared_parent_dropped.saturating_add(1);
                        if p.flags & pop_pflag::SEATED_COMPACT != 0 {
                            continue;
                        }
                        p.flags &= !(pop_pflag::PARENT_SHARED_VEH | pop_pflag::IN_VEH | pop_pflag::SEATED_COMPACT);
                        p.veh_net_id = 0;
                        p.seat = 0;
                    }
                    // Resolve `SEATED_COMPACT` wire ped coordinates from parent shared or world vehicle.
                    if p.flags & pop_pflag::SEATED_COMPACT != 0 && p.veh_net_id != 0 {
                        if p.flags & pop_pflag::PARENT_SHARED_VEH != 0 {
                            if let Some(sv) = self.vehicles.get(&p.veh_net_id) {
                                if let Some((st, _)) = sv.track.sample(now_ms as f64) {
                                    p.pos = st.pos;
                                    p.vel = st.vel;
                                    p.heading = st.rot[2];
                                } else {
                                    p.pos = sv.pos;
                                    p.heading = sv.heading;
                                }
                            }
                        } else if let Some(pv) = self.pop_vehs.get(&(p.veh_net_id as u16)) {
                            let vs = pv.sample(now_ms);
                            p.pos = vs.pos;
                            p.vel = vs.vel;
                            p.heading = vs.rot[2];
                        }
                    }
                    if let Some(prev) = self.pop_peds.get_mut(&p.net_id) {
                        if !prev.accept_pkt(pkt_num) {
                            self.pop_diag.reorder_drops = self.pop_diag.reorder_drops.saturating_add(1);
                            continue;
                        }
                        let identity_changed = (p.entity_gen != 0
                            && prev.entity_gen() != 0
                            && p.entity_gen != prev.entity_gen())
                            || (p.model_hash != 0
                                && prev.model_hash() != 0
                                && p.model_hash != prev.model_hash());
                        if identity_changed {
                            self.pop_diag.identity_resets = self.pop_diag.identity_resets.saturating_add(1);
                        }
                        if p.model_hash == 0 {
                            p.model_hash = prev.model_hash();
                        }
                        if p.model_hash != 0 {
                            prev.push(p, now_ms);
                        }
                    } else if p.model_hash != 0 {
                        let mut tr = PopPedInterp::new(p, now_ms);
                        tr.last_pkt = Some(pkt_num);
                        self.pop_peds.insert(p.net_id, tr);
                        self.pop_diag.record_arrival(false, now_ms);
                        self.pop_remote_dirty = true;
                    }
                }
            }
            UnreliableMsg::PopVehBatch { pop_epoch, entities, .. } => {
                if !self.connected || self.zone.solo != 0 || self.zone.is_owner != 0 || self.zone.profile == 0 {
                    return;
                }
                if pop_epoch != 0 && self.zone.pop_epoch != 0 && pop_epoch < self.zone.pop_epoch {
                    return;
                }
                if self.pop_clear_pkt.is_some_and(|min| !coop_proto::reliable::seq_gt(pkt_num, min)) {
                    return;
                }
                for mut v in entities {
                    if v.net_id == 0 {
                        continue;
                    }
                    if let Some(&(despawn_pkt, _)) = self.pop_veh_despawned.get(&v.net_id) {
                        if !coop_proto::reliable::seq_gt(pkt_num, despawn_pkt) {
                            continue;
                        }
                        self.pop_veh_despawned.remove(&v.net_id);
                    }
                    if let Some(prev) = self.pop_vehs.get_mut(&v.net_id) {
                        if !prev.accept_pkt(pkt_num) {
                            self.pop_diag.reorder_drops = self.pop_diag.reorder_drops.saturating_add(1);
                            continue;
                        }
                        let identity_changed = (v.entity_gen != 0
                            && prev.entity_gen() != 0
                            && v.entity_gen != prev.entity_gen())
                            || (v.model_hash != 0
                                && prev.model_hash() != 0
                                && v.model_hash != prev.model_hash());
                        if identity_changed {
                            self.pop_diag.identity_resets = self.pop_diag.identity_resets.saturating_add(1);
                            self.veh_look_asm.remove(&(true, u32::from(v.net_id)));
                        }
                        if v.model_hash == 0 {
                            v.model_hash = prev.model_hash();
                        }
                        if v.model_hash != 0 {
                            prev.push(v, now_ms);
                            if let Some(o) = self.s6_observer.as_mut() {
                                o.push(v.net_id, v.entity_gen, v.pos, v.vel, now_ms as f64);
                            }
                        }
                    } else if v.model_hash != 0 {
                        let mut tr = PopVehInterp::new(v, now_ms);
                        tr.last_pkt = Some(pkt_num);
                        if let Some(o) = self.s6_observer.as_mut() {
                            o.push(v.net_id, v.entity_gen, v.pos, v.vel, now_ms as f64);
                        }
                        self.pop_vehs.insert(v.net_id, tr);
                        self.pop_diag.record_arrival(true, now_ms);
                        self.pop_remote_dirty = true;
                    }
                }
            }
            UnreliableMsg::PopPresenceManifest { .. } => {}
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
            UnreliableMsg::PopGlobalPage {
                sync_epoch,
                snapshot_seq,
                is_veh,
                page_idx,
                page_count,
                server_total_peds,
                server_total_vehs,
                entries,
            } => {
                if !self.connected {
                    return;
                }
                // Order entity updates by the carrying datagram (server run, packet number).
                let order = self.server_session.map(|(run, _)| (run, pkt_num));
                self.global_cache.apply_page_ordered(
                    sync_epoch,
                    snapshot_seq,
                    is_veh,
                    page_idx,
                    page_count,
                    server_total_peds,
                    server_total_vehs,
                    &entries,
                    order,
                    now_ms,
                );
                self.pop_remote_dirty = true;
            }
            UnreliableMsg::PopGlobalDelta {
                sync_epoch,
                is_veh,
                server_total_peds,
                server_total_vehs,
                deltas,
            } => {
                if !self.connected {
                    return;
                }
                let order = self.server_session.map(|(run, _)| (run, pkt_num));
                self.global_cache.apply_delta_ordered(
                    sync_epoch,
                    is_veh,
                    server_total_peds,
                    server_total_vehs,
                    &deltas,
                    order,
                    now_ms,
                );
                self.pop_remote_dirty = true;
            }
        }
    }

    fn handle_reliable(&mut self, msg: ReliableMsg, pkt_num: u32, now_ms: u64) {
        match msg {
            ReliableMsg::Welcome { player_id, assigned_role, max_players, tick_hz, .. } => {
                if !self.connected {
                    self.connected = true;
                    self.local_id = player_id;
                    self.assigned_role = assigned_role;
                    self.last_ping_ms = now_ms;
                    self.pop_remote_dirty = true;
                    self.global_cache.on_connected(now_ms);
                    self.logger.log(&format!(
                        "connected as player #{player_id} (role={}, max_players={max_players}, server_tick={tick_hz}Hz)",
                        assigned_role.name(),
                    ));
                    self.queue_reliable(&ReliableMsg::Ping { sent_ms: now_ms });
                    self.send_health_report(now_ms);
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
                let mut peer = RemotePeer::new(player_id, role, name.clone(), mode);
                // Floor packet acceptance above the last PlayerLeft for this player_id so delayed
                // pre-leave UDP PlayerState packets from a previous occupant cannot bleed into the new peer.
                peer.last_state_pkt = self.peer_left_pkt.get(&player_id).copied();
                if let Some((st_pkt, st, recv_ms)) = self.pending_peer_states.remove(&player_id)
                    && now_ms.saturating_sub(recv_ms) <= 1_500
                    && self
                        .peer_left_pkt
                        .get(&player_id)
                        .is_none_or(|&left_pkt| coop_proto::reliable::seq_gt(st_pkt, left_pkt))
                {
                    peer.last_state_pkt = Some(st_pkt);
                    if !st.anim.is_empty() && st.anim.is_well_formed() {
                        peer.ingest_wire_anim(st.anim, st.time_ms, recv_ms, true, &mut self.next_remote_anim_seq);
                    }
                    peer.track.push(st, recv_ms as f64);
                }
                self.peers.insert(player_id, peer);
                self.push_event_to_game(IpcEvent::player_joined(player_id, role as u8, &name));
                self.logger.log(&format!("remote player #{player_id} '{name}' joined as {}", role.name()));
            }
            ReliableMsg::PlayerLeft { player_id, reason } => {
                self.pending_peer_states.remove(&player_id);
                if self
                    .peer_left_pkt
                    .get(&player_id)
                    .is_none_or(|&prev| coop_proto::reliable::seq_gt(pkt_num, prev))
                {
                    self.peer_left_pkt.insert(player_id, pkt_num);
                }
                if let Some(removed) = self.peers.remove(&player_id) {
                    self.push_event_to_game(IpcEvent::player_left(player_id, reason as u8));
                    self.logger.log(&format!("remote player #{} '{}' left ({})", removed.id, removed.name, reason.name()));
                }
            }
            ReliableMsg::Appearance { player_id, model_key, outfit_hash, chunk_idx, chunk_count, items } => {
                if player_id == 0 || player_id == self.local_id || chunk_count == 0 || chunk_count > 16 || chunk_idx >= chunk_count {
                    return;
                }
                let Some(peer) = self.peers.get_mut(&player_id) else {
                    return;
                };
                if chunk_count == 1 {
                    peer.appearance_asm = AppearanceAssembly::default();
                    let mut snap = OutfitSnapshot { model: model_key, hash: outfit_hash, count: 0, ..OutfitSnapshot::default() };
                    let mut n = 0usize;
                    for (item, palette) in items {
                        if n < MAX_OUTFIT_ITEMS {
                            snap.items[n] = OutfitItemSnapshot { item, palette };
                            n += 1;
                        }
                    }
                    snap.count = n as u8;
                    peer.outfit = snap;
                    self.push_event_to_game(IpcEvent::outfit_sync(player_id, snap.model, snap.hash, u32::from(snap.count)));
                    return;
                }
                let asm = &mut peer.appearance_asm;
                if asm.model_key != model_key || asm.outfit_hash != outfit_hash || asm.expected_chunks != chunk_count {
                    asm.model_key = model_key;
                    asm.outfit_hash = outfit_hash;
                    asm.expected_chunks = chunk_count;
                    asm.received_mask = 0;
                    asm.chunks = vec![Vec::new(); usize::from(chunk_count)];
                }
                asm.chunks[usize::from(chunk_idx)] = items
                    .into_iter()
                    .map(|(item, palette)| OutfitItemSnapshot { item, palette })
                    .collect();
                asm.received_mask |= 1u16 << chunk_idx;
                let want_mask = ((1u32 << chunk_count) - 1) as u16;
                if asm.received_mask == want_mask {
                    let mut snap = OutfitSnapshot { model: asm.model_key, hash: asm.outfit_hash, count: 0, ..OutfitSnapshot::default() };
                    let mut n = 0usize;
                    for ch in &asm.chunks {
                        for &entry in ch {
                            if n < MAX_OUTFIT_ITEMS {
                                snap.items[n] = entry;
                                n += 1;
                            }
                        }
                    }
                    snap.count = n as u8;
                    peer.outfit = snap;
                    peer.appearance_asm = AppearanceAssembly::default();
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
                        rot: [0.0, 0.0, heading],
                        heading,
                        last_flags: 0,
                        last_heard_ms: None,
                        owner_changed_ms: None,
                        last_sent_time_ms: 0,
                        last_sent_at_ms: 0,
                        min_state_pkt: Some(pkt_num),
                        track: VehicleTrack::with_mode(vmode),
                    }
                });
                if entry.owner_id != owner_id || entry.model != model || entry.kind != kind {
                    log_change = true;
                }
                if entry.owner_id != owner_id {
                    entry.track.clear();
                    entry.owner_changed_ms = Some(now_ms);
                    entry.last_sent_time_ms = 0;
                    entry.last_sent_at_ms = 0;
                    if entry.min_state_pkt.is_none_or(|prev| coop_proto::reliable::seq_gt(pkt_num, prev)) {
                        entry.min_state_pkt = Some(pkt_num);
                    }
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
                    v.owner_changed_ms = Some(now_ms);
                    v.last_sent_time_ms = 0;
                    v.last_sent_at_ms = 0;
                    if v.min_state_pkt.is_none_or(|prev| coop_proto::reliable::seq_gt(pkt_num, prev)) {
                        v.min_state_pkt = Some(pkt_num);
                    }
                    self.health.record_veh_owner_change(now_ms);
                    self.logger.log(&format!("vehicle #{net_id}: owner is now player #{new_owner_id}"));
                }
                self.push_event_to_game(IpcEvent::vehicle_owner_changed(net_id, new_owner_id));
            }
            ReliableMsg::VehicleDespawn { net_id } => {
                if self.vehicles.remove(&net_id).is_some() {
                    self.logger.log(&format!("vehicle #{net_id} despawned"));
                }
                for ped in self.pop_peds.values_mut() {
                    if ped.detach_parent_vehicle(net_id, true) {
                        self.pop_diag.reciprocal_occupant_detaches =
                            self.pop_diag.reciprocal_occupant_detaches.saturating_add(1);
                        self.pop_remote_dirty = true;
                    }
                }
                self.veh_look_asm.remove(&(false, net_id));
                self.push_event_to_game(IpcEvent::vehicle_despawn(net_id));
            }
            ReliableMsg::VehicleAppearance { is_pop, net_id, mode, look_hash, chunk_idx, chunk_count, recipes } => {
                if net_id == 0 || chunk_count == 0 || chunk_count > 4 || chunk_idx >= chunk_count {
                    return;
                }
                if is_pop && (self.zone.solo != 0 || self.zone.is_owner != 0 || self.zone.profile == 0) {
                    return;
                }
                let key = (is_pop, net_id);
                if chunk_count == 1 {
                    self.veh_look_asm.remove(&key);
                    let slot = VehLookSlot::new(is_pop, net_id, mode, look_hash, &recipes);
                    // SAFETY: `coop-client` is the sole producer for `veh_look_c2g`.
                    let _ = unsafe { self.ipc.push_veh_look_to_game(&slot) };
                    return;
                }
                if self.veh_look_asm.len() >= MAX_VEH_LOOK_ASM && !self.veh_look_asm.contains_key(&key) {
                    self.veh_look_asm
                        .retain(|_, asm| now_ms.saturating_sub(asm.updated_ms) <= POP_STALE_MS * 2);
                    while self.veh_look_asm.len() >= MAX_VEH_LOOK_ASM {
                        // Evict the oldest population look first so traffic churn never wipes
                        // an in-progress shared player vehicle look assembly.
                        let victim = self
                            .veh_look_asm
                            .iter()
                            .filter(|&(&(pop, _), _)| pop)
                            .min_by_key(|(_, asm)| asm.updated_ms)
                            .or_else(|| self.veh_look_asm.iter().min_by_key(|(_, asm)| asm.updated_ms))
                            .map(|(&k, _)| k);
                        let Some(k) = victim else { break };
                        self.veh_look_asm.remove(&k);
                        self.look_asm_evicted_total = self.look_asm_evicted_total.saturating_add(1);
                    }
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
                asm.updated_ms = now_ms;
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
                if is_pop && (self.zone.solo != 0 || self.zone.is_owner != 0 || self.zone.profile == 0) {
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
                    damage.door_open_mask,
                    damage.door_lock_status,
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
            ReliableMsg::ZoneAssignment { cell_x, cell_y, owner_id, profile, solo, pop_epoch } => {
                let is_owner = owner_id == self.local_id;
                let was_owner = self.zone.is_owner != 0;
                let owner_role_changed = self.zone.is_owner != u8::from(is_owner)
                    || self.zone.solo != u8::from(solo);
                self.zone.cell_x = cell_x;
                self.zone.cell_y = cell_y;
                self.zone.owner_id = owner_id;
                self.zone.profile = profile as u8;
                self.zone.solo = u8::from(solo);
                self.zone.is_owner = u8::from(is_owner);
                if pop_epoch != 0 && pop_epoch != self.zone.pop_epoch {
                    self.zone.pop_epoch = pop_epoch;
                    if !solo && !is_owner && profile != PopProfile::Off {
                        self.pop_diag.on_epoch_started(now_ms);
                    }
                } else if !solo && !is_owner && profile != PopProfile::Off && self.pop_diag.epoch_started_ms.is_none() {
                    self.pop_diag.on_epoch_started(now_ms);
                }
                self.pop_remote_dirty = true;
                if owner_role_changed {
                    // Under `Full` profile, staying Owner across `Solo <-> Shared` preserves our
                    // already-warm server registry mapping & snapshot-diff baseline cleanly.
                    let full_owner_continuous = profile == PopProfile::Full && was_owner && is_owner;
                    if !full_owner_continuous {
                        self.clear_owner_uplink_state();
                    }
                }
                self.push_event_to_game(IpcEvent::zone_assignment_with_epoch(
                    cell_x,
                    cell_y,
                    owner_id,
                    profile as u8,
                    solo,
                    self.zone.pop_epoch,
                ));
                if solo || is_owner || profile == PopProfile::Off {
                    // On `Mirror -> Owner` transition, do NOT emit `PopDespawn(SESSION_RESET)`
                    // so the DLL's `MigrationController` can adopt live mirrored handles in place.
                    if !is_owner {
                        for &id in self.pop_peds.keys() {
                            self.push_pop_despawn_event_to_game(
                                false,
                                id,
                                pop_despawn_reason::SESSION_RESET,
                            );
                        }
                        for &id in self.pop_vehs.keys() {
                            self.push_pop_despawn_event_to_game(
                                true,
                                id,
                                pop_despawn_reason::SESSION_RESET,
                            );
                        }
                    }
                    self.pop_peds.clear();
                    if let Some(o) = self.s6_observer.as_mut() {
                        for &id in self.pop_vehs.keys() {
                            o.cede(id);
                        }
                    }
                    self.pop_vehs.clear();
                    self.veh_look_asm.retain(|&(is_pop, _), _| !is_pop);
                    if self.pop_clear_pkt.is_none_or(|prev| coop_proto::reliable::seq_gt(pkt_num, prev)) {
                        self.pop_clear_pkt = Some(pkt_num);
                    }
                }
                self.health.record_zone(is_owner, solo, now_ms);
                self.logger.log(&format!(
                    "zone ({cell_x},{cell_y}) owner=#{owner_id} (me={}, solo={solo}, profile={}, ep={})",
                    is_owner,
                    profile.name(),
                    self.zone.pop_epoch
                ));
            }
            ReliableMsg::PopDespawn { pop_epoch, reason, peds, vehicles } => {
                if pop_epoch != 0 && self.zone.pop_epoch != 0 && pop_epoch < self.zone.pop_epoch {
                    return;
                }
                let total_removed = (peds.len() + vehicles.len()) as u32;
                match reason {
                    pop_despawn_reason::EXPLICIT_OWNER => {
                        self.despawn_explicit_total = self.despawn_explicit_total.saturating_add(total_removed);
                    }
                    pop_despawn_reason::SCOPE_EXIT => {
                        self.despawn_scope_total = self.despawn_scope_total.saturating_add(total_removed);
                    }
                    pop_despawn_reason::PROMOTED_SHARED => {
                        self.despawn_promoted_total = self.despawn_promoted_total.saturating_add(total_removed);
                    }
                    pop_despawn_reason::MANIFEST_EXPIRED => {
                        self.despawn_manifest_expired_total = self.despawn_manifest_expired_total.saturating_add(total_removed);
                    }
                    _ => {}
                }
                let remove_from_global = reason != pop_despawn_reason::SCOPE_EXIT;
                for id in peds {
                    self.pop_peds.remove(&id);
                    self.pop_ped_despawned.insert(id, (pkt_num, now_ms));
                    if remove_from_global {
                        self.global_cache.remove_on_explicit_despawn(false, id);
                    }
                    self.push_pop_despawn_event_to_game(false, id, reason);
                }
                for id in vehicles {
                    self.pop_vehs.remove(&id);
                    self.pop_veh_despawned.insert(id, (pkt_num, now_ms));
                    self.veh_look_asm.remove(&(true, u32::from(id)));
                    if remove_from_global {
                        self.global_cache.remove_on_explicit_despawn(true, id);
                    }
                    for ped in self.pop_peds.values_mut() {
                        if ped.detach_parent_vehicle(u32::from(id), false) {
                            self.pop_diag.reciprocal_occupant_detaches =
                                self.pop_diag.reciprocal_occupant_detaches.saturating_add(1);
                        }
                    }
                    self.push_pop_despawn_event_to_game(true, id, reason);
                }
                self.pop_remote_dirty = true;
            }
            ReliableMsg::PopGlobalDespawn {
                sync_epoch,
                server_total_peds,
                server_total_vehs,
                peds,
                vehicles,
                ..
            } => {
                if !self.connected {
                    return;
                }
                self.global_cache.apply_despawn(
                    sync_epoch,
                    server_total_peds,
                    server_total_vehs,
                    &peds,
                    &vehicles,
                    now_ms,
                );
                self.pop_remote_dirty = true;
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
                self.pop_remote_dirty = true;
                self.push_event_to_game(IpcEvent::activity_status(state, kind, progress_pct, timer_sec, score, target_pos, &label));
            }
            ReliableMsg::AdminWorld { friendly_fire: Some(ff), .. } => {
                self.ipc.set_friendly_fire(ff);
                self.logger.log(&format!("server friendly fire: {}", if ff { "ON" } else { "OFF" }));
            }
            ReliableMsg::StoryState(st) => {
                if !self.connected || !st.is_well_formed() {
                    return;
                }
                if let Some(prev_rev) = self.story_last_rev
                    && !coop_proto::reliable::seq_gt(st.revision, prev_rev)
                {
                    return;
                }
                self.story_last_rev = Some(st.revision);
                let (objective_active, objective_pos) = match st.objective_pos {
                    Some(p) => (1, p),
                    None => (0, [0.0; 3]),
                };
                self.story = StorySnapshot {
                    valid: 1,
                    host_id: st.host_id,
                    phase: st.phase as u8,
                    last_outcome: st.last_outcome as u8,
                    objective_active,
                    flags: st.flags & coop_ipc::story_flag::KNOWN,
                    _pad0: [0; 2],
                    session_id: st.session_id,
                    mission_seq: st.mission_seq,
                    attempt_seq: st.attempt_seq,
                    revision: st.revision,
                    last_outcome_mission_seq: st.last_outcome_mission_seq,
                    last_outcome_attempt_seq: st.last_outcome_attempt_seq,
                    objective_pos,
                    _reserved: [0; 20],
                };
                self.ipc.write_story(&self.story);
            }
            ReliableMsg::AnimSnapshot { player_id, anim } => {
                if !self.connected || player_id == 0 || player_id == self.local_id {
                    return;
                }
                if anim.is_empty() || !anim.is_well_formed() {
                    return;
                }
                if let Some(peer) = self.peers.get_mut(&player_id) {
                    peer.ingest_wire_anim(anim, 0, now_ms, false, &mut self.next_remote_anim_seq);
                }
            }
            _ => {}
        }
    }

    fn pump_game_outbound(&mut self, now_ms: u64) {
        // Drain discrete reliable events pushed by the DLL (`game_to_client`).
        // SAFETY: `coop-client` is the sole consumer of `game_to_client`.
        let mut despawns_by_reason: BTreeMap<u8, (Vec<u16>, Vec<u16>)> = BTreeMap::new();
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
                    self.queue_reliable(&ReliableMsg::VehicleRegister {
                        tag: ev.u32_a,
                        model: ev.u64_a,
                        kind,
                        pos: ev.f32_a,
                        heading,
                        promoted_pop_net_id: ev.promoted_pop_net_id(),
                    });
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
                        let reason = ev.pop_despawn_reason().min(pop_despawn_reason::MAX_KNOWN);
                        let entry = despawns_by_reason.entry(reason).or_default();
                        if ev.flags != 0 {
                            entry.1.push(net_id);
                        } else {
                            entry.0.push(net_id);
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
                        door_open_mask,
                        door_lock_status,
                    ) = ev.decode_vehicle_damage();
                    if net_id != 0 {
                        if !is_pop
                            && let Some(v) = self.vehicles.get(&net_id)
                            && v.owner_id != self.local_id
                            && v.owner_changed_ms
                                .is_some_and(|t| now_ms.saturating_sub(t) < GUEST_DAMAGE_HANDOFF_GRACE_MS)
                        {
                            continue;
                        }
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
                                door_open_mask,
                                door_lock_status: door_lock_status.min(coop_proto::MAX_DOOR_LOCK_STATUS),
                            },
                        });
                    }
                }
                EventKind::StoryCmd => {
                    if let Some(ev_cmd) = ev.decode_story_cmd() {
                        let Some(action) = StoryAction::from_u8(ev_cmd.action as u8) else { continue };
                        if !self.connected
                            || self.assigned_role != Protagonist::Primary
                            || !self.story.is_host(self.local_id)
                            || ev_cmd.session_id != self.story.session_id
                            || ev_cmd.mission_seq != self.story.mission_seq
                            || ev_cmd.attempt_seq != self.story.attempt_seq
                            || ev_cmd.expected_revision != self.story.revision
                        {
                            continue;
                        }
                        if let Some(pos) = ev_cmd.objective_pos
                            && pos.iter().any(|c| !c.is_finite() || c.abs() > coop_proto::MAX_COORD)
                        {
                            continue;
                        }
                        self.story_cmd_seq = self.story_cmd_seq.wrapping_add(1).max(1);
                        let cmd = StoryCmd {
                            action,
                            session_id: ev_cmd.session_id,
                            mission_seq: ev_cmd.mission_seq,
                            attempt_seq: ev_cmd.attempt_seq,
                            expected_revision: ev_cmd.expected_revision,
                            cmd_seq: self.story_cmd_seq,
                            objective_pos: ev_cmd.objective_pos,
                        };
                        if cmd.is_well_formed() {
                            self.queue_reliable(&ReliableMsg::StoryCmd(cmd));
                        }
                    }
                }
                _ => {}
            }
        }
        for (reason, (despawn_peds, despawn_vehs)) in despawns_by_reason {
            for msg in pop_despawn_chunks(self.zone.pop_epoch, reason, &despawn_peds, &despawn_vehs) {
                self.queue_reliable(&msg);
            }
        }

        // Drain outbound vehicle appearance snapshots captured by the DLL and send reliably:
        // shared player vehicles stay on the unthrottled Control Lane; bulk world vehicles
        // route through the token-bucket Cosmetic Lane so 64+ bursts never stall control traffic.
        // SAFETY: `coop-client` is the sole consumer for `veh_look_g2c`.
        while let Some(slot) = unsafe { self.ipc.pop_veh_look_from_game() } {
            if !self.connected || slot.net_id == 0 {
                continue;
            }
            let is_pop = slot.is_pop != 0;
            for chunk in vehicle_appearance_chunks(is_pop, slot.net_id, slot.mode, slot.look_hash, slot.as_slice()) {
                if is_pop {
                    self.queue_cosmetic_reliable(&chunk);
                } else {
                    self.queue_reliable(&chunk);
                }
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
                let anim = self
                    .ipc
                    .read_local_anim()
                    .filter(|la| {
                        la.is_valid()
                            && (paused
                                || (la.snap_flags & coop_proto::anim::snap_flag::PAUSED == 0
                                    && (loc.time_ms == 0
                                        || la.time_ms == 0
                                        || loc.time_ms.wrapping_sub(la.time_ms) <= 2_000)))
                    })
                    .and_then(|la| local_anim_slot_to_wire(&la))
                    .map(|wire| {
                        if paused && !wire.is_paused() {
                            // Defensive sanitization when the DLL background worker freezes
                            // LocalSnapshot (`pflag::PAUSED`) without rewriting LocalAnimSlot.
                            wire.freeze_for_pause()
                        } else {
                            wire
                        }
                    })
                    .unwrap_or_default();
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
                    anim,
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
                    v.rot = owned.rot;
                    v.heading = owned.rot[2];
                    v.last_flags = owned.flags & coop_proto::vflag::KNOWN;
                    v.last_heard_ms = Some(now_ms);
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
            // Full-pool Owner uplink (15 Hz when coupled, 4 Hz / 1+1 budget when Solo `Full` with
            // active peers so the server's global shared registry stays warm with zero cross-sync
            // downlink to Solo clients and zero uplink when truly alone).
            let coupled_owner_due = self.zone.solo == 0
                && self.zone.is_owner != 0
                && self.zone.profile != 0
                && now_ms.saturating_sub(self.last_pop_sent_ms) >= POP_SEND_MS;
            let solo_has_unsent_births = self.owner_prev_vehs.len() > self.owner_last_model_veh.len()
                || self.owner_prev_peds.len() > self.owner_last_model_ped.len()
                || self
                    .owner_prev_vehs
                    .keys()
                    .any(|id| self.owner_veh_sched.needs_birth_reconfirm(*id))
                || self
                    .owner_prev_peds
                    .keys()
                    .any(|id| self.owner_ped_sched.needs_birth_reconfirm(*id));
            let solo_interval = if solo_has_unsent_births { POP_SEND_MS } else { POP_SOLO_UPLINK_MS };
            let solo_full_warm_due = self.zone.solo != 0
                && self.zone.is_owner != 0
                && self.zone.profile == PopProfile::Full as u8
                && !self.peers.is_empty()
                && now_ms.saturating_sub(self.last_pop_sent_ms) >= solo_interval;
            if (coupled_owner_due || solo_full_warm_due)
                && self.ipc.read_pop_local_into(&mut self.pop_local_scratch)
            {
                std::mem::swap(&mut self.pop_local_buf, &mut self.pop_local_scratch);
                self.last_pop_sent_ms = now_ms;
                self.pop_remote_dirty = true;
                let (max_v, max_p) = if coupled_owner_due || solo_has_unsent_births {
                    (MAX_POP_VEH_DATAGRAMS_PER_TICK, MAX_POP_PED_DATAGRAMS_PER_TICK)
                } else {
                    (1, 1)
                };
                self.pump_owner_pop_uplink(loc.pos, now_ms, max_v, max_p);
            } else if (self.zone.is_owner == 0 || self.zone.solo != 0)
                && now_ms.saturating_sub(self.last_mirror_local_pop_read_ms) >= 250
                && self.ipc.read_pop_local_into(&mut self.pop_local_scratch)
            {
                // Harvest Mirror DLL funnel telemetry (`materialized`, `defer_*`, `pool_*`) with 0 stack usage.
                std::mem::swap(&mut self.pop_local_buf, &mut self.pop_local_scratch);
                self.last_mirror_local_pop_read_ms = now_ms;
                self.pop_remote_dirty = true;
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

    /// Builds the periodic compact `PopTelemetryReport` summary for server logs & QA.
    fn build_pop_telemetry_summary(&self) -> PopTelemetrySummary {
        let t = &self.pop_local_buf.telemetry;
        let role = if self.zone.solo != 0 || self.zone.profile == 0 {
            0
        } else if self.zone.is_owner != 0 {
            1
        } else {
            2
        };
        let (peds_reg, vehs_reg, overflow_peds, overflow_vehs) = if role == 1 {
            (
                self.owner_prev_peds.len().min(MAX_POP_PEDS) as u16,
                self.owner_prev_vehs.len().min(MAX_POP_VEHS) as u16,
                t.excl_census_overflow_peds,
                t.excl_census_overflow_vehs,
            )
        } else {
            let cli_ov_p = self.pop_peds.len().saturating_sub(MAX_POP_PEDS).min(u16::MAX as usize) as u16;
            let cli_ov_v = self.pop_vehs.len().saturating_sub(MAX_POP_VEHS).min(u16::MAX as usize) as u16;
            (
                self.pop_peds.len().min(MAX_POP_PEDS) as u16,
                self.pop_vehs.len().min(MAX_POP_VEHS) as u16,
                t.excl_census_overflow_peds.max(cli_ov_p),
                t.excl_census_overflow_vehs.max(cli_ov_v),
            )
        };
        PopTelemetrySummary {
            pop_epoch: self.zone.pop_epoch,
            role,
            peds_detected: t.peds_detected,
            peds_eligible: t.peds_eligible,
            peds_registered: peds_reg,
            peds_materialized: t.peds_materialized,
            vehs_detected: t.vehs_detected,
            vehs_eligible: t.vehs_eligible,
            vehs_registered: vehs_reg,
            vehs_materialized: t.vehs_materialized,
            police_detected: t.police_detected,
            police_synced: t.police_synced,
            overflow_peds,
            overflow_vehs,
            defer_script_veh_headroom: t.defer_script_veh_headroom,
            defer_ped_pool_watermark: t.defer_ped_pool_watermark,
            defer_pending_veh_guard: t.defer_pending_veh_guard,
            defer_model_budget_busy: t.defer_model_budget_busy,
            defer_waiting_parent_veh: t.defer_waiting_parent_veh,
            defer_other: t
                .defer_loading_model
                .saturating_add(t.defer_asking_vehicle)
                .saturating_add(t.defer_spawn_rate_queued)
                .saturating_add(t.defer_cutscene),
        }
    }

    /// Streams Owner `LocalPopSnapshot` using snapshot-diff despawns, 4-tier WDRR rotation
    /// (`<= max_veh_dgrams` veh + `<= max_ped_dgrams` ped datagrams per tick), and 2 s fragmented manifests.
    fn pump_owner_pop_uplink(
        &mut self,
        local_pos: [f32; 3],
        now_ms: u64,
        max_veh_dgrams: usize,
        max_ped_dgrams: usize,
    ) {
        let mut anchors: Vec<[f32; 3]> = Vec::with_capacity(self.peers.len() + 1);
        anchors.push(local_pos);
        for peer in self.peers.values() {
            if let Some(st) = peer.track.newest() {
                anchors.push(st.pos);
            }
        }
        let min_anchor_dist = |pos: [f32; 3]| -> f32 {
            anchors
                .iter()
                .map(|&a| (pos[0] - a[0]).hypot(pos[1] - a[1]))
                .fold(f32::MAX, f32::min)
        };

        let veh_count = usize::from(self.pop_local_buf.veh_count).min(MAX_POP_VEHS);
        let ped_count = usize::from(self.pop_local_buf.ped_count).min(MAX_POP_PEDS);

        // Identify occupied population vehicles before vehicle tiering so drivers never wait
        // behind empty parked ambient cars on Owner uplink.
        let mut occupied_pop_vehs: std::collections::HashSet<u16> = std::collections::HashSet::new();
        for p in self.pop_local_buf.peds.iter().take(ped_count) {
            if p.active != 0
                && p.net_id != 0
                && p.veh_net_id != 0
                && (p.flags & pop_pflag::PARENT_SHARED_VEH) == 0
                && let Ok(vid16) = u16::try_from(p.veh_net_id)
            {
                occupied_pop_vehs.insert(vid16);
            }
        }

        let mut cur_vehs: BTreeMap<u16, (u16, u16)> = BTreeMap::new();
        let mut veh_map: HashMap<u16, PopVehState> = HashMap::with_capacity(veh_count);
        let mut veh_cands: Vec<RotationCandidate> = Vec::with_capacity(veh_count);

        for v in self.pop_local_buf.vehs.iter().take(veh_count) {
            if v.active == 0
                || v.net_id == 0
                || veh_map.contains_key(&v.net_id)
                || v.pos.iter().chain(&v.vel).chain(&v.rot).any(|c| !c.is_finite())
            {
                continue;
            }
            let kind = PopVehKind::from_u8(v.kind).unwrap_or_default();
            let veh_kind = VehicleKind::from_u8(v.veh_kind).unwrap_or_default();
            let flags = v.flags & vflag::KNOWN;
            let egen = v.entity_gen.max(1);
            let prev = self.owner_prev_vehs.get(&v.net_id).copied();
            let discrete_edge = prev.is_some_and(|(pg, pf)| {
                pg != egen || ((pf ^ flags) & (vflag::SIRENS | vflag::POLICE_UNIT | vflag::MISSION_LOCKED)) != 0
            });
            let d = min_anchor_dist(v.pos);
            let speed = v.vel[0].hypot(v.vel[1]);
            let base_tier = classify_veh_tier(d, speed, kind, flags, discrete_edge);
            let tier = prioritize_veh_tier(
                base_tier,
                d,
                speed,
                kind,
                flags,
                occupied_pop_vehs.contains(&v.net_id),
                discrete_edge,
            );
            let model_due = prev.is_none()
                || prev.is_some_and(|(pg, _)| pg != egen)
                || self.owner_veh_sched.needs_birth_reconfirm(v.net_id)
                || self
                    .owner_last_model_veh
                    .get(&v.net_id)
                    .is_none_or(|&t| now_ms.saturating_sub(t) >= POP_UPLINK_KEYFRAME_MS);
            let state = PopVehState {
                net_id: v.net_id,
                entity_gen: egen,
                kind,
                veh_kind,
                priority_tier: tier.as_u8(),
                pop_type: v.pop_type,
                model_hash: if model_due { v.model_hash } else { 0 },
                look_hash: v.look_hash,
                pos: v.pos,
                vel: v.vel.map(|c| c.clamp(-327.0, 327.0)),
                rot: v.rot.map(|c| c.clamp(-99.0, 99.0)),
                steer_i8: v.steer_i8,
                flags,
            };
            cur_vehs.insert(v.net_id, (egen, flags));
            veh_cands.push(RotationCandidate {
                net_id: v.net_id,
                tier,
                dist_m: d,
                urgent: discrete_edge,
                est_bytes: pop_veh_wire_size(&state),
            });
            veh_map.insert(v.net_id, state);
        }

        let mut cur_peds: BTreeMap<u16, (u16, u16)> = BTreeMap::new();
        let mut ped_map: HashMap<u16, PopPedState> = HashMap::with_capacity(ped_count);
        let mut ped_cands: Vec<RotationCandidate> = Vec::with_capacity(ped_count);

        for p in self.pop_local_buf.peds.iter().take(ped_count) {
            if p.active == 0
                || p.net_id == 0
                || ped_map.contains_key(&p.net_id)
                || p.pos.iter().chain(&p.vel).any(|c| !c.is_finite())
            {
                continue;
            }
            let kind = PopPedKind::from_u8(p.kind).unwrap_or_default();
            let mut flags = p.flags & pop_pflag::KNOWN;
            let egen = p.entity_gen.max(1);
            let prev = self.owner_prev_peds.get(&p.net_id).copied();
            let discrete_edge = prev.is_some_and(|(pg, pf)| {
                pg != egen
                    || ((pf ^ flags) & (pop_pflag::DEAD | pop_pflag::COMBAT | pop_pflag::RAGDOLL | pop_pflag::IN_VEH)) != 0
            });
            let d = min_anchor_dist(p.pos);
            let speed = p.vel[0].hypot(p.vel[1]);
            let tier = classify_ped_tier(d, speed, kind, flags, discrete_edge);
            let model_due = prev.is_none()
                || prev.is_some_and(|(pg, _)| pg != egen)
                || self.owner_ped_sched.needs_birth_reconfirm(p.net_id)
                || self
                    .owner_last_model_ped
                    .get(&p.net_id)
                    .is_none_or(|&t| now_ms.saturating_sub(t) >= POP_UPLINK_KEYFRAME_MS);
            let parent_present = p.veh_net_id != 0
                && (flags & pop_pflag::IN_VEH != 0)
                && ((flags & pop_pflag::PARENT_SHARED_VEH != 0 && self.vehicles.contains_key(&p.veh_net_id))
                    || (flags & pop_pflag::PARENT_SHARED_VEH == 0
                        && cur_vehs.contains_key(&(p.veh_net_id as u16))
                        && self.owner_last_model_veh.contains_key(&(p.veh_net_id as u16))));
            if parent_present && !model_due {
                flags |= pop_pflag::SEATED_COMPACT;
            } else {
                flags &= !pop_pflag::SEATED_COMPACT;
            }
            let state = PopPedState {
                net_id: p.net_id,
                entity_gen: egen,
                kind,
                priority_tier: tier.as_u8(),
                model_hash: if model_due { p.model_hash } else { 0 },
                pos: p.pos,
                vel: p.vel.map(|c| c.clamp(-327.0, 327.0)),
                heading: if p.heading.is_finite() { p.heading } else { 0.0 },
                health: p.health,
                weapon: p.weapon,
                variation_hash: p.variation_hash,
                flags,
                veh_net_id: p.veh_net_id,
                seat: p.seat.clamp(coop_proto::DRIVER_SEAT, coop_proto::MAX_SEAT),
            };
            cur_peds.insert(p.net_id, (egen, flags));
            ped_cands.push(RotationCandidate {
                net_id: p.net_id,
                tier,
                dist_m: d,
                urgent: discrete_edge,
                est_bytes: pop_ped_wire_size(&state),
            });
            ped_map.insert(p.net_id, state);
        }

        // 1. Snapshot-diff despawns: emit explicit chunked PopDespawn for every departed ID
        //    directly from consecutive snapshots (zero dependence on `QUEUE_CAP`!).
        let diff_despawn_vehs: Vec<u16> = self
            .owner_prev_vehs
            .keys()
            .copied()
            .filter(|id| !cur_vehs.contains_key(id))
            .collect();
        let diff_despawn_peds: Vec<u16> = self
            .owner_prev_peds
            .keys()
            .copied()
            .filter(|id| !cur_peds.contains_key(id))
            .collect();
        if !diff_despawn_peds.is_empty() || !diff_despawn_vehs.is_empty() {
            for &id in &diff_despawn_vehs {
                self.owner_veh_sched.remove(id);
                self.owner_last_model_veh.remove(&id);
            }
            for &id in &diff_despawn_peds {
                self.owner_ped_sched.remove(id);
                self.owner_last_model_ped.remove(&id);
            }
            for msg in pop_despawn_chunks(
                self.zone.pop_epoch,
                pop_despawn_reason::EXPLICIT_OWNER,
                &diff_despawn_peds,
                &diff_despawn_vehs,
            ) {
                self.queue_reliable(&msg);
            }
        }
        self.owner_prev_vehs = cur_vehs;
        self.owner_prev_peds = cur_peds;

        // 2. Schedule vehicles FIRST, then peds via 4-tier WDRR (`<= 3+3` datagrams/tick, <= 1,050 B sealed).
        let picked_veh_ids = self.owner_veh_sched.select_batch(
            now_ms,
            &veh_cands,
            max_veh_dgrams,
            MAX_POP_VEH_BATCH,
            MAX_POP_BATCH_BODY_BYTES,
        );
        let mut out_vehs = Vec::with_capacity(picked_veh_ids.len());
        for id in picked_veh_ids {
            if let Some(v) = veh_map.get(&id).copied() {
                if v.model_hash != 0 {
                    self.owner_last_model_veh.insert(id, now_ms);
                }
                out_vehs.push(v);
            }
        }
        let picked_ped_ids = self.owner_ped_sched.select_batch(
            now_ms,
            &ped_cands,
            max_ped_dgrams,
            MAX_POP_PED_BATCH,
            MAX_POP_BATCH_BODY_BYTES,
        );
        let mut out_peds = Vec::with_capacity(picked_ped_ids.len());
        for id in picked_ped_ids {
            if let Some(p) = ped_map.get(&id).copied() {
                if p.model_hash != 0 {
                    self.owner_last_model_ped.insert(id, now_ms);
                }
                out_peds.push(p);
            }
        }
        let active_v: HashSet<u16> = self.owner_prev_vehs.keys().copied().collect();
        let active_p: HashSet<u16> = self.owner_prev_peds.keys().copied().collect();
        self.owner_veh_sched.prune_absent(&active_v);
        self.owner_ped_sched.prune_absent(&active_p);

        if !out_vehs.is_empty() {
            let seq = self.pop_out_seq;
            self.pop_out_seq = self.pop_out_seq.wrapping_add(1);
            for batch in pop_veh_batches(self.zone.pop_epoch, self.zone.cell_x, self.zone.cell_y, seq, &out_vehs) {
                self.send_unreliable(&batch);
            }
        }
        if !out_peds.is_empty() {
            let seq = self.pop_out_seq;
            self.pop_out_seq = self.pop_out_seq.wrapping_add(1);
            for batch in pop_ped_batches(self.zone.pop_epoch, self.zone.cell_x, self.zone.cell_y, seq, &out_peds) {
                self.send_unreliable(&batch);
            }
        }

        // 3. Emit fragmented full-pool `PopPresenceManifest` every 2,000 ms (covers up to 640p / 768v).
        if now_ms.saturating_sub(self.last_pop_manifest_ms) >= POP_MANIFEST_EVERY_MS {
            self.last_pop_manifest_ms = now_ms;
            let mseq = self.pop_manifest_seq;
            self.pop_manifest_seq = self.pop_manifest_seq.wrapping_add(1).max(1);
            let veh_entries: Vec<(u16, u16)> = self.owner_prev_vehs.iter().map(|(&id, &(egen, _))| (id, egen)).collect();
            let ped_entries: Vec<(u16, u16)> = self.owner_prev_peds.iter().map(|(&id, &(egen, _))| (id, egen)).collect();
            for chunk in pop_presence_manifest_chunks(self.zone.pop_epoch, mseq, true, &veh_entries) {
                self.send_unreliable(&chunk);
            }
            for chunk in pop_presence_manifest_chunks(self.zone.pop_epoch, mseq, false, &ped_entries) {
                self.send_unreliable(&chunk);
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
            let fallback_age_ms = v
                .last_heard_ms
                .map_or(u32::MAX, |t| now_ms.saturating_sub(t).min(u64::from(u32::MAX - 1)) as u32);
            *dst = VehicleSlot {
                active: 1,
                kind: v.kind as u8,
                owner_id: v.owner_id,
                net_id: v.net_id,
                model: v.model,
                tag: v.tag,
                age_ms: fallback_age_ms,
                pos: v.pos,
                vel: [0.0; 3],
                rot: v.rot,
                flags: (v.last_flags & !vflag::ENGINE_ON) | vflag::HANDBRAKE,
                ..VehicleSlot::default()
            };
            if v.owner_id != self.local_id
                && let Some((mut st, shown)) = v.track.sample(now_ms as f64)
            {
                // Clamp coasting overshoot on parked/empty vehicles and idling boats so jitter,
                // keepalive spacing, or ocean wave bobbing never shifts a stationary collision hull.
                if matches!(shown, coop_proto::interp::Shown::Coasting(_))
                    && let Some(newest) = v.track.newest()
                {
                    let speed_xy = newest.vel[0].hypot(newest.vel[1]);
                    let engine_off = (newest.flags & vflag::ENGINE_ON) == 0;
                    if v.kind == VehicleKind::Boat {
                        if engine_off && speed_xy < IDLE_BOAT_COAST_SPEED_MPS {
                            st.pos = newest.pos;
                            st.rot = newest.rot;
                            st.yaw_rate_mrad = 0;
                            st.vel = if speed_xy < 0.5 {
                                [0.0; 3]
                            } else {
                                [newest.vel[0] * 0.5, newest.vel[1] * 0.5, 0.0]
                            };
                        }
                    } else if engine_off
                        && ((newest.flags & vflag::HANDBRAKE) != 0
                            || (speed_xy < PARKED_VEH_COAST_SPEED_MPS && newest.vel[2].abs() < PARKED_VEH_COAST_SPEED_MPS))
                    {
                        st.pos = newest.pos;
                        st.rot = newest.rot;
                        st.vel = [0.0; 3];
                        st.yaw_rate_mrad = 0;
                    }
                }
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
        let mut remote_anims = RemoteAnimTable::default();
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
                let downed_or_dead = peer.revive != ReviveKind::Alive || (st.flags & pflag::DEAD != 0);
                slot.flags = if peer.revive != ReviveKind::Alive {
                    st.flags | pflag::DEAD
                } else {
                    st.flags
                };
                slot.health = st.health;
                slot.max_health = st.max_health;
                slot.weapon_hash = st.weapon_hash;
                if downed_or_dead {
                    // Anchor downed/dead bodies to un-extrapolated newest sample with zero velocity
                    // so blast/fall velocity never coasts or slides a downed teammate across the floor.
                    slot.pos = peer.track.newest().map_or(st.pos, |n| n.pos);
                    slot.vel = [0.0; 3];
                    slot.move_speed = 0.0;
                } else {
                    slot.pos = st.pos;
                    slot.vel = st.vel;
                    slot.move_speed = st.move_speed;
                }
                slot.heading = st.heading;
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
            let mut aslot = RemoteAnimSlot {
                active_peer: 1,
                player_id: peer.id,
                ..RemoteAnimSlot::default()
            };
            if let Some(anim) = peer.anim_live {
                let anim_age_ms = now_ms.saturating_sub(peer.anim_heard_ms);
                if anim.is_paused() || anim_age_ms <= coop_proto::interp::STALE_MS as u64 {
                    aslot.valid = 1;
                    aslot.snap_flags = anim.flags;
                    aslot.epoch = anim.epoch;
                    aslot.seq = peer.anim_seq;
                    aslot.age_ms = anim_age_ms.min(u64::from(u32::MAX - 1)) as u32;
                    aslot.transit_ms = ((self.rtt_ms * 0.5) + peer.track.delay_ms()).round().clamp(0.0, 2_000.0) as u16;
                    aslot.time_ms = peer.anim_time_ms;
                    aslot.active_len = anim.active_len;
                    for (dst, src) in aslot.active.iter_mut().zip(anim.active_slice().iter()) {
                        *dst = action_record_to_ipc_slot(src);
                    }
                    let mut edge_out = 0usize;
                    if !anim.is_paused() {
                        for &(ts, rec) in &peer.anim_edge_trail {
                            let held_ms = now_ms.saturating_sub(ts);
                            if held_ms > EDGE_REDUNDANCY_MS {
                                continue;
                            }
                            if edge_out < MAX_ANIM_EDGES {
                                let mut aged = rec;
                                aged.elapsed_ms = rec
                                    .elapsed_ms
                                    .saturating_add(held_ms.min(u64::from(coop_proto::anim::MAX_ACTION_ELAPSED_MS)) as u16)
                                    .min(coop_proto::anim::MAX_ACTION_ELAPSED_MS);
                                aslot.edges[edge_out] = action_record_to_ipc_slot(&aged);
                                edge_out += 1;
                            }
                        }
                    }
                    aslot.edge_len = edge_out as u8;
                }
            }
            remote_anims.slots[count] = aslot;
            client_state.remotes[count] = slot;
            count += 1;
        }

        self.ipc.write_client(&client_state);
        self.ipc.write_remote_poses(&remote_poses);
        self.ipc.write_remote_anim(&remote_anims);
        self.ipc.write_story(&self.story);

        let pop_write_due = self.pop_remote_dirty
            || now_ms.saturating_sub(self.last_pop_ipc_write_ms) >= POP_IPC_WRITE_MS;
        if pop_write_due {
            let frame_ms = now_ms.saturating_sub(self.last_pop_ipc_write_ms).clamp(1, 1_000) as f64;
            self.last_pop_ipc_write_ms = now_ms;
            self.pop_remote_dirty = false;
            if let Some(o) = self.s6_observer.as_mut() {
                let ids: std::collections::BTreeSet<u16> = self.pop_vehs.keys().copied().collect();
                o.retain(|id| ids.contains(&id));
                for (&id, tr) in &self.pop_vehs {
                    o.observe(id, tr.sample(now_ms).pos, now_ms as f64, frame_ms);
                }
                if now_ms.saturating_sub(self.s6_last_log_ms) >= 10_000 {
                    self.s6_last_log_ms = now_ms;
                    let line = o.line(now_ms as f64);
                    self.logger.log(&line);
                }
            }

            // Under `PopProfile::Full`, hold mirrored entities until explicit `PopDespawn`,
            // `ZoneAssignment` clear, or dead-link `POP_CLIENT_ORPHAN_LEASE_MS` (`25 s`) so
            // waiting for rotation turns NEVER causes disappearances; legacy profiles keep `4.5 s`.
            let pop_orphan_ms = if self.zone.profile == PopProfile::Full as u8 {
                POP_CLIENT_ORPHAN_LEASE_MS
            } else {
                POP_STALE_MS
            };
            let stale_peds: Vec<u16> = self
                .pop_peds
                .iter()
                .filter(|(_, tr)| now_ms.saturating_sub(tr.heard_ms()) > pop_orphan_ms)
                .map(|(&id, _)| id)
                .collect();
            for id in stale_peds {
                if let Some(tr) = self.pop_peds.remove(&id)
                    && let Some(last_pkt) = tr.last_pkt
                {
                    self.pop_ped_despawned.insert(id, (last_pkt, now_ms));
                }
                self.despawn_manifest_expired_total = self.despawn_manifest_expired_total.saturating_add(1);
                self.push_pop_despawn_event_to_game(
                    false,
                    id,
                    pop_despawn_reason::MANIFEST_EXPIRED,
                );
            }
            let stale_vehs: Vec<u16> = self
                .pop_vehs
                .iter()
                .filter(|(_, tr)| now_ms.saturating_sub(tr.heard_ms()) > pop_orphan_ms)
                .map(|(&id, _)| id)
                .collect();
            for id in stale_vehs {
                if let Some(tr) = self.pop_vehs.remove(&id)
                    && let Some(last_pkt) = tr.last_pkt
                {
                    self.pop_veh_despawned.insert(id, (last_pkt, now_ms));
                }
                self.veh_look_asm.remove(&(true, u32::from(id)));
                self.despawn_manifest_expired_total = self.despawn_manifest_expired_total.saturating_add(1);
                self.push_pop_despawn_event_to_game(
                    true,
                    id,
                    pop_despawn_reason::MANIFEST_EXPIRED,
                );
            }
            let tombstone_ttl = pop_orphan_ms.saturating_mul(2);
            self.pop_ped_despawned.retain(|_, &mut (_, ms)| now_ms.saturating_sub(ms) <= tombstone_ttl);
            self.pop_veh_despawned.retain(|_, &mut (_, ms)| now_ms.saturating_sub(ms) <= tombstone_ttl);
            while self.pop_ped_despawned.len() > MAX_CLIENT_POP_TOMBSTONES {
                if let Some((&oldest, _)) = self.pop_ped_despawned.iter().min_by_key(|&(_, &(_, ms))| ms) {
                    self.pop_ped_despawned.remove(&oldest);
                } else {
                    break;
                }
            }
            while self.pop_veh_despawned.len() > MAX_CLIENT_POP_TOMBSTONES {
                if let Some((&oldest, _)) = self.pop_veh_despawned.iter().min_by_key(|&(_, &(_, ms))| ms) {
                    self.pop_veh_despawned.remove(&oldest);
                } else {
                    break;
                }
            }
            self.veh_look_asm
                .retain(|_, asm| now_ms.saturating_sub(asm.updated_ms) <= POP_STALE_MS * 2);

            // Reuse heap-backed `self.pop_remote_buf` (`Box<RemotePopSnapshot>`) with 0 B stack usage.
            let me_loc = self.ipc.read_local().filter(|l| l.valid != 0);
            let me_pos = me_loc.map(|l| l.pos).or(self.cfg.fake_pos);
            let me_vel = me_loc.map_or([0.0; 3], |l| l.vel);
            let dist_to_me = |pos: [f32; 3]| -> f32 { me_pos.map_or(0.0, |m| distance(m, pos)) };

            let (projected_vehs, projected_peds, overflow_peds, overflow_vehs) = if self.zone.profile == PopProfile::Full as u8 {
                let mut live_vehs: HashMap<u16, (PopVehState, u32)> = HashMap::with_capacity(self.pop_vehs.len());
                for (&id, tr) in &self.pop_vehs {
                    let age_ms = now_ms.saturating_sub(tr.heard_ms()).min(u64::from(u32::MAX - 1)) as u32;
                    let v = shape_pop_veh(self.s6_observer.as_mut(), self.s6_apply_b, id, tr.sample(now_ms), now_ms);
                    live_vehs.insert(id, (v, age_ms));
                }
                let live_peds: HashMap<u16, (PopPedState, u32)> = self
                    .pop_peds
                    .iter()
                    .map(|(&id, tr)| {
                        let age_ms = now_ms.saturating_sub(tr.heard_ms()).min(u64::from(u32::MAX - 1)) as u32;
                        (id, (tr.sample(now_ms), age_ms))
                    })
                    .collect();
                let shared_veh_poses: HashMap<u32, ([f32; 3], [f32; 3], f32)> = self
                    .vehicles
                    .iter()
                    .map(|(&vid, sv)| {
                        if let Some((st, _)) = sv.track.sample(now_ms as f64) {
                            (vid, (st.pos, st.vel, st.rot[2]))
                        } else {
                            (vid, (sv.pos, [0.0; 3], sv.heading))
                        }
                    })
                    .collect();
                let is_mirror = self.zone.solo == 0 && self.zone.is_owner == 0;
                let proj = self.global_cache.project_to_ipc(
                    self.local_id,
                    me_pos,
                    me_vel,
                    is_mirror,
                    &live_vehs,
                    &live_peds,
                    &shared_veh_poses,
                    now_ms,
                );
                (
                    proj.vehs,
                    proj.peds,
                    proj.deferred_ipc_cap_peds,
                    proj.deferred_ipc_cap_vehs,
                )
            } else {
                // Legacy profiles (`Off`/`Light`/`Medium`/`Heavy`): unchanged proximity-sampled projection.
                let mut sampled_vehs: Vec<(u8, f32, u16, PopVehState, u32)> = Vec::with_capacity(self.pop_vehs.len());
                for (&id, tr) in &self.pop_vehs {
                    let v = shape_pop_veh(self.s6_observer.as_mut(), self.s6_apply_b, id, tr.sample(now_ms), now_ms);
                    let age_ms = now_ms.saturating_sub(tr.heard_ms()).min(u64::from(u32::MAX - 1)) as u32;
                    sampled_vehs.push((v.priority_tier, dist_to_me(v.pos), id, v, age_ms));
                }
                sampled_vehs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
                let veh_live_pos: HashMap<u16, ([f32; 3], [f32; 3], f32)> = sampled_vehs
                    .iter()
                    .map(|(_, _, id, v, _)| (*id, (v.pos, v.vel, v.rot[2])))
                    .collect();

                let mut sampled_peds: Vec<(u8, f32, u16, PopPedState, u32)> = Vec::with_capacity(self.pop_peds.len());
                for (&id, tr) in &self.pop_peds {
                    let mut p = tr.sample(now_ms);
                    if p.flags & pop_pflag::SEATED_COMPACT != 0 && p.veh_net_id != 0 {
                        if p.flags & pop_pflag::PARENT_SHARED_VEH != 0 {
                            if let Some(sv) = self.vehicles.get(&p.veh_net_id) {
                                if let Some((st, _)) = sv.track.sample(now_ms as f64) {
                                    p.pos = st.pos;
                                    p.vel = st.vel;
                                    p.heading = st.rot[2];
                                } else {
                                    p.pos = sv.pos;
                                    p.heading = sv.heading;
                                }
                            }
                        } else if let Some(&(vp, vv, vh)) = veh_live_pos.get(&(p.veh_net_id as u16)) {
                            p.pos = vp;
                            p.vel = vv;
                            p.heading = vh;
                        }
                    }
                    let age_ms = now_ms.saturating_sub(tr.heard_ms()).min(u64::from(u32::MAX - 1)) as u32;
                    sampled_peds.push((p.priority_tier, dist_to_me(p.pos), id, p, age_ms));
                }
                sampled_peds.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));

                let ov_p = sampled_peds.len().saturating_sub(MAX_POP_PEDS).min(u16::MAX as usize) as u16;
                let ov_v = sampled_vehs.len().saturating_sub(MAX_POP_VEHS).min(u16::MAX as usize) as u16;
                let v_out = sampled_vehs.into_iter().take(MAX_POP_VEHS).map(|(_, _, id, v, age)| (id, v, age)).collect();
                let p_out = sampled_peds.into_iter().take(MAX_POP_PEDS).map(|(_, _, id, p, age)| (id, p, age)).collect();
                (v_out, p_out, ov_p, ov_v)
            };

            let prev_ped_cnt = usize::from(self.pop_remote_buf.zone.ped_count).min(MAX_POP_PEDS);
            let prev_veh_cnt = usize::from(self.pop_remote_buf.zone.veh_count).min(MAX_POP_VEHS);

            self.pop_remote_buf.zone = self.zone;
            self.pop_remote_buf.activity = self.activity;

            let ped_cnt = projected_peds.len().min(MAX_POP_PEDS);
            for (dst, (_, p, age_ms)) in self.pop_remote_buf.peds.iter_mut().zip(projected_peds.into_iter().take(ped_cnt)) {
                *dst = PopPedSlot {
                    active: 1,
                    kind: p.kind as u8,
                    seat: p.seat,
                    priority_tier: p.priority_tier,
                    net_id: p.net_id,
                    entity_gen: p.entity_gen,
                    flags: p.flags,
                    health: p.health,
                    veh_net_id: p.veh_net_id,
                    weapon: p.weapon,
                    variation_hash: p.variation_hash,
                    model_hash: p.model_hash,
                    pos: p.pos,
                    vel: p.vel,
                    heading: p.heading,
                    age_ms,
                };
            }
            for slot in self.pop_remote_buf.peds[ped_cnt..prev_ped_cnt.max(ped_cnt)].iter_mut() {
                *slot = PopPedSlot::default();
            }

            let veh_cnt = projected_vehs.len().min(MAX_POP_VEHS);
            for (dst, (_, v, age_ms)) in self.pop_remote_buf.vehs.iter_mut().zip(projected_vehs.into_iter().take(veh_cnt)) {
                *dst = PopVehSlot {
                    active: 1,
                    kind: v.kind as u8,
                    veh_kind: v.veh_kind as u8,
                    steer_i8: v.steer_i8,
                    net_id: v.net_id,
                    entity_gen: v.entity_gen,
                    flags: v.flags,
                    priority_tier: v.priority_tier,
                    pop_type: v.pop_type,
                    look_hash: v.look_hash,
                    model_hash: v.model_hash,
                    pos: v.pos,
                    vel: v.vel,
                    rot: v.rot,
                    age_ms,
                };
            }
            for slot in self.pop_remote_buf.vehs[veh_cnt..prev_veh_cnt.max(veh_cnt)].iter_mut() {
                *slot = PopVehSlot::default();
            }

            self.pop_remote_buf.zone.ped_count = ped_cnt as u16;
            self.pop_remote_buf.zone.veh_count = veh_cnt as u16;

            self.pop_telemetry_seq = self.pop_telemetry_seq.wrapping_add(1);
            let local_t = self.pop_local_buf.telemetry;
            let is_owner_live = self.zone.solo == 0 && self.zone.is_owner != 0 && self.zone.profile != 0;
            let reg_peds_u16 = if is_owner_live {
                self.owner_prev_peds.len().min(MAX_POP_PEDS) as u16
            } else {
                ped_cnt as u16
            };
            let reg_vehs_u16 = if is_owner_live {
                self.owner_prev_vehs.len().min(MAX_POP_VEHS) as u16
            } else {
                veh_cnt as u16
            };
            let police_synced = if is_owner_live {
                local_t.police_synced
            } else {
                let p_pol = self.pop_remote_buf.peds[..ped_cnt]
                    .iter()
                    .filter(|p| p.kind == PopPedKind::Police as u8)
                    .count();
                let v_pol = self.pop_remote_buf.vehs[..veh_cnt]
                    .iter()
                    .filter(|v| v.kind == PopVehKind::Police as u8 || (v.flags & vflag::POLICE_UNIT != 0))
                    .count();
                (p_pol + v_pol).min(u16::MAX as usize) as u16
            };
            let combined_ov_p = local_t.excl_census_overflow_peds.max(overflow_peds);
            let combined_ov_v = local_t.excl_census_overflow_vehs.max(overflow_vehs);
            self.pop_remote_buf.telemetry = PopFunnelCounters {
                snapshot_seq: self.pop_telemetry_seq,
                pop_epoch: self.zone.pop_epoch,
                peds_registered: reg_peds_u16,
                vehs_registered: reg_vehs_u16,
                police_synced,
                excl_census_overflow_peds: combined_ov_p,
                excl_census_overflow_vehs: combined_ov_v,
                despawn_explicit_total: self.despawn_explicit_total.max(local_t.despawn_explicit_total),
                despawn_scope_total: self.despawn_scope_total.max(local_t.despawn_scope_total),
                despawn_promoted_total: self.despawn_promoted_total.max(local_t.despawn_promoted_total),
                despawn_manifest_expired_total: self
                    .despawn_manifest_expired_total
                    .max(local_t.despawn_manifest_expired_total),
                rotation_turns_total: self
                    .owner_veh_sched
                    .turns_total()
                    .saturating_add(self.owner_ped_sched.turns_total()),
                look_asm_evicted_total: self.look_asm_evicted_total,
                ..local_t
            };
            self.ipc.write_pop_remote(&self.pop_remote_buf);
            self.maybe_write_global_sidecar(me_pos, now_ms);
        }

        let reg_peds_u16 = self.pop_remote_buf.telemetry.peds_registered;
        let reg_vehs_u16 = self.pop_remote_buf.telemetry.vehs_registered;
        let combined_ov_p = self.pop_remote_buf.telemetry.excl_census_overflow_peds;
        let combined_ov_v = self.pop_remote_buf.telemetry.excl_census_overflow_vehs;

        self.heartbeat = self.heartbeat.wrapping_add(1);
        let hdr = self.ipc.header_raw();
        hdr.world_pop_peds_registered.store(reg_peds_u16, Ordering::Relaxed);
        hdr.world_pop_vehs_registered.store(reg_vehs_u16, Ordering::Relaxed);
        hdr.world_pop_overflow_peds.store(combined_ov_p, Ordering::Relaxed);
        hdr.world_pop_overflow_vehs.store(combined_ov_v, Ordering::Relaxed);
        hdr.pop_epoch.store(self.zone.pop_epoch, Ordering::Relaxed);
        if self.connected {
            // Publish identity & roster BEFORE `server_connected = 1` so readers never observe a
            // connected session with stale `local_player_id == 0` or stale `assigned_role`.
            hdr.local_player_id.store(self.local_id, Ordering::Release);
            hdr.assigned_role.store(self.assigned_role as u8, Ordering::Release);
            hdr.remote_count.store(count as u8, Ordering::Release);
            hdr.server_connected.store(1, Ordering::Release);
        } else {
            hdr.server_connected.store(0, Ordering::Release);
            hdr.local_player_id.store(self.local_id, Ordering::Release);
            hdr.assigned_role.store(self.assigned_role as u8, Ordering::Release);
            hdr.remote_count.store(count as u8, Ordering::Release);
        }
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
        self.logger.log(&self.pop_diag.format_summary(self.pop_vehs.len(), self.pop_peds.len()));
        if self.connected {
            let bye = ReliableMsg::Goodbye { player_id: self.local_id };
            let payload = encode_reliable_payload(&bye);
            let rel_seq = self.reliable.enqueue(bye.kind(), payload.clone());
            let (ack, ack_bits) = self.reliable.ack_pair();
            let frame = coop_proto::OutboundReliable {
                kind: bye.kind(),
                rel_seq,
                ack,
                ack_bits,
                payload,
            };
            // Send 3 redundant copies spaced 10 ms apart with distinct packet numbers so
            // single-packet UDP loss on clean exit cannot stall peer departure until timeout.
            for attempt in 0..3 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let num = self.next_pkt_num();
                let pkt = seal_reliable(&self.key, self.local_id, self.run, num, &frame);
                let _ = self.socket.send_to(&pkt, self.server_addr);
            }
            self.logger.log("sent Goodbye and disconnected cleanly");
        }
        let hdr = self.ipc.header_raw();
        hdr.server_connected.store(0, Ordering::Release);
        hdr.local_player_id.store(0, Ordering::Release);
        hdr.assigned_role.store(0, Ordering::Release);
        hdr.remote_count.store(0, Ordering::Release);
        hdr.vehicle_count.store(0, Ordering::Relaxed);
        hdr.party_wanted.store(0, Ordering::Relaxed);
        self.story = StorySnapshot::default();
        self.ipc.write_remote_anim(&RemoteAnimTable::default());
        self.ipc.write_story(&self.story);
        let _ = std::fs::remove_file(global_sidecar_path(&self.cfg.ipc_path));
    }

    fn maybe_write_global_sidecar(&mut self, me_pos: Option<[f32; 3]>, now_ms: u64) {
        if !self.connected || (self.zone.profile != PopProfile::Full as u8 && self.global_cache.sync_epoch() == 0) {
            return;
        }
        let ver = self.global_cache.dirty_version();
        let elapsed = now_ms.saturating_sub(self.last_global_sidecar_ms);
        let due = elapsed >= 250 || (ver != self.last_global_sidecar_ver && elapsed >= 60);
        if !due {
            return;
        }
        self.last_global_sidecar_ms = now_ms;
        self.last_global_sidecar_ver = ver;
        let role_mode = if self.zone.solo != 0 {
            "solo"
        } else if self.zone.is_owner != 0 {
            "owner"
        } else {
            "mirror"
        };
        let payload = self.global_cache.to_sidecar_json(self.local_id, role_mode, me_pos, now_ms);
        let dst = global_sidecar_path(&self.cfg.ipc_path);
        let tmp = dst.with_extension("json.tmp");
        #[cfg(unix)]
        let open_res = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp)
        };
        #[cfg(not(unix))]
        let open_res = OpenOptions::new().create(true).write(true).truncate(true).open(&tmp);
        if let Ok(mut f) = open_res
            && f.write_all(payload.as_bytes()).is_ok()
        {
            let _ = std::fs::rename(&tmp, &dst);
        }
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

    /// Pulido: the opt-in B' path really changes the written world-vehicle position, and with the
    /// flag off the output is the RC5 sample bit for bit (identical control).
    #[test]
    fn pulido_b_vehicles_flag_changes_output_and_off_is_identical() {
        let mk = |x: f32| PopVehState { net_id: 4, entity_gen: 1, model_hash: 0xAA, pos: [x, 0.0, 0.0], vel: [10.0, 0.0, 0.0], ..PopVehState::default() };
        let mut tr = PopVehInterp::new(mk(0.0), 1_000);
        let mut obs = coop_proto::sync_observe::Observer::default();
        obs.push(4, 1, [0.0, 0.0, 0.0], [10.0, 0.0, 0.0], 1_000.0);
        // Jittered arrivals of a car at 10 m/s, samples every 66 ms of sender time.
        let mut t = 1_000u64;
        for k in 1..40u32 {
            t += if k % 3 == 0 { 96 } else { 51 };
            let x = 0.66 * k as f32;
            tr.push(mk(x), t);
            obs.push(4, 1, [x, 0.0, 0.0], [10.0, 0.0, 0.0], t as f64);
        }
        let rc5 = tr.sample(t + 8);
        let off = shape_pop_veh(Some(&mut obs), false, 4, rc5, t + 8);
        assert_eq!(off, rc5, "flag off: identical to RC5");
        let none = shape_pop_veh(None, true, 4, rc5, t + 8);
        assert_eq!(none, rc5, "no observer: RC5");
        let on = shape_pop_veh(Some(&mut obs), true, 4, rc5, t + 8);
        assert_ne!(on.pos, rc5.pos, "flag on: the written position comes from B'");
        assert_eq!((on.rot, on.vel, on.flags, on.entity_gen), (rc5.rot, rc5.vel, rc5.flags, rc5.entity_gen), "only the position changes");
        // B' sits closer to the newest arrival (less lag) than RC5's 100 ms-behind sample.
        let newest = 0.66 * 39.0;
        assert!((newest - on.pos[0]).abs() < (newest - rc5.pos[0]).abs(), "B' {:?} vs RC5 {:?}", on.pos, rc5.pos);
        // Unknown vehicle: RC5.
        let other = shape_pop_veh(Some(&mut obs), true, 99, rc5, t + 8);
        assert_eq!(other, rc5);
    }

    /// Pulido: switching B' on and then off again returns the written output to RC5 at once
    /// (no residual offset or state leaks into the control path).
    #[test]
    fn pulido_b_vehicles_return_to_control_is_immediate() {
        let mk = |x: f32| PopVehState { net_id: 6, entity_gen: 1, model_hash: 0xAB, pos: [x, 0.0, 0.0], vel: [12.0, 0.0, 0.0], ..PopVehState::default() };
        let mut tr = PopVehInterp::new(mk(0.0), 1_000);
        let mut obs = coop_proto::sync_observe::Observer::default();
        obs.push(6, 1, [0.0; 3], [12.0, 0.0, 0.0], 1_000.0);
        let mut t = 1_000u64;
        let mut diverged = false;
        for k in 1..120u32 {
            t += if k % 4 == 0 { 101 } else { 55 };
            let x = 0.8 * k as f32;
            tr.push(mk(x), t);
            obs.push(6, 1, [x, 0.0, 0.0], [12.0, 0.0, 0.0], t as f64);
            let rc5 = tr.sample(t + 5);
            let apply = (40..80).contains(&k); // on for the middle third only
            let out = shape_pop_veh(Some(&mut obs), apply, 6, rc5, t + 5);
            if apply {
                diverged |= out.pos != rc5.pos;
            } else {
                assert_eq!(out, rc5, "step {k}: flag off must write exactly the RC5 sample");
            }
        }
        assert!(diverged, "the flag must have changed the output while on");
    }

    fn mk_veh(x: f32, vx: f32, yaw: f32, steer: i8) -> PopVehState {
        PopVehState {
            net_id: 42,
            entity_gen: 1,
            kind: PopVehKind::Ambient,
            veh_kind: VehicleKind::Ground,
            priority_tier: 0,
            pop_type: 5,
            model_hash: 0x3d45_e1e6_9ec0_9232,
            look_hash: 0,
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
            entity_gen: 1,
            kind: PopPedKind::Ambient,
            priority_tier: 0,
            model_hash: 0xfbf1_dae4_1545_b75d,
            pos: [x, 4.0, 1.0],
            vel: [vx, 0.0, 0.0],
            heading,
            health: 200,
            weapon: 0,
            variation_hash: 0,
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

    #[derive(Default)]
    struct DummyDatagram;

    impl coop_proto::transport::Datagram for DummyDatagram {
        fn send_to(&self, bytes: &[u8], _: SocketAddr) -> std::io::Result<usize> {
            Ok(bytes.len())
        }
        fn recv_from(&self, _: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
            Err(std::io::ErrorKind::WouldBlock.into())
        }
    }

    fn make_test_client(tag: &str) -> (Client<DummyDatagram>, PathBuf, Key) {
        let dir = std::env::temp_dir().join(format!("larp-coop-client-unit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ipc_path = dir.join("c.ipc");
        let server_addr = SocketAddr::from(([127, 0, 0, 1], 10000));
        let cfg = ClientConfig {
            server: server_addr.to_string(),
            secret: "test".into(),
            name: "Guest".into(),
            role: Protagonist::Secondary,
            ipc_path: ipc_path.clone(),
            log_path: None,
            fake_pos: None,
            fake_waypoint: None,
            feature_flags: coop_ipc::feature::DEFAULT,
            interp_delay_ms: Some(40.0),
            duration_secs: None,
        };
        let key = Key::from_secret(&cfg.secret);
        let client = Client::with_transport(cfg, DummyDatagram, server_addr).unwrap();
        (client, dir, key)
    }

    fn seal_srv_rel(key: &Key, srv_run: u32, pkt_num: u32, rel_seq: u32, ack: u32, ack_bits: u32, msg: &ReliableMsg) -> Vec<u8> {
        let frame = coop_proto::OutboundReliable {
            kind: msg.kind(),
            rel_seq,
            ack,
            ack_bits,
            payload: encode_reliable_payload(msg),
        };
        seal_reliable(key, 0, srv_run, pkt_num, &frame)
    }

    #[test]
    fn same_endpoint_reconnect_blocks_delayed_old_session_packets_and_recovers_snapshot() {
        let (mut client, dir, key) = make_test_client("reconnect-fence");
        let srv_run = 777;
        let mk_welcome = |server_time_ms| ReliableMsg::Welcome {
            player_id: 2,
            assigned_role: Protagonist::Secondary,
            max_players: 4,
            tick_hz: 30,
            server_time_ms,
        };
        let welcome = mk_welcome(100);
        let admin = ReliableMsg::AdminWorld {
            clock_hour: None,
            clock_minute: None,
            freeze_clock: None,
            weather_hash: None,
            friendly_fire: Some(true),
        };
        let zone = ReliableMsg::ZoneAssignment {
            cell_x: 0,
            cell_y: 0,
            owner_id: 1,
            profile: coop_proto::PopProfile::Medium,
            solo: false,
            pop_epoch: 1,
        };
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 1, 1, 1, 0, &welcome));
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 2, 2, 1, 0, &admin));
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 3, 3, 1, 0, &zone));
        assert!(client.connected);
        assert_eq!(client.zone.solo, 0);
        let run_before = client.run;

        // Reset connection (same-endpoint reconnect) while keeping the same server run.
        client.reset_connection(1_000);
        assert!(!client.connected);
        assert_ne!(client.run, run_before);
        assert_eq!(client.zone.solo, 1);
        // Send the new Hello once so we can verify old-session RelAcks cannot retire it.
        let _ = client.reliable.poll_sends(1_000);
        assert_eq!(client.reliable.pending_len(), 1);

        // Old-session RelAck and WorldTick arriving while disconnected (even with pkt > pre_reset)
        // must be ignored so they cannot retire the new Hello or mutate world state.
        client.handle_datagram(&seal_unreliable(&key, 0, srv_run, 52, &UnreliableMsg::RelAck { ack: 1, ack_bits: 0 }));
        client.handle_datagram(&seal_unreliable(
            &key,
            0,
            srv_run,
            53,
            &UnreliableMsg::WorldTick(coop_proto::WorldTick { server_tick: 99, clock_hour: 23, ..Default::default() }),
        ));
        assert_eq!(client.reliable.pending_len(), 1, "old-session RelAck must not retire new Hello");
        assert_eq!(client.world.valid, 0, "old-session WorldTick must be ignored while disconnected");

        // A delayed pre-reset Welcome (pkt 1) AND a retransmitted old-session Welcome (pkt 55 > pre_reset
        // carrying the old session's server_time_ms = 100) must BOTH be rejected.
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 1, 1, 1, 0, &welcome));
        assert!(!client.connected, "pre-reset Welcome must not reconnect client");
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 55, 1, 1, 0, &welcome));
        assert!(!client.connected, "retransmitted old-session Welcome with stale server_time_ms must be rejected");
        assert_eq!(client.reliable.pending_len(), 1, "rejected stale Welcome must not retire new Hello");

        // Accept the new session's Welcome (pkt 60, strictly newer server_time_ms = 200) and snapshot prefix.
        let welcome2 = mk_welcome(200);
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 60, 1, 1, 0, &welcome2));
        assert!(client.connected);
        // Queue a new outbound Ping (rel_seq = 2) and send it once so it awaits ACK.
        client.queue_reliable(&ReliableMsg::Ping { sent_ms: 1_010 });
        let _ = client.reliable.poll_sends(1_010);
        assert!(client.reliable.pending_len() >= 1);

        // Delayed old-session reliable packet (pkt 50 < 60, rel_seq = 4, carrying old ack = 9)
        // must be dropped before on_ack and on_receive so it cannot ack new packets or hijack rel_seq 4.
        let stale_pong = ReliableMsg::Pong { sent_ms: 10, server_ms: 20 };
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 50, 4, 9, 0xffff, &stale_pong));
        assert!(client.reliable.pending_len() >= 1, "stale old-session ack must not retire new outbound packets");

        // Deliver new session rel_seq 2, 3, and 4 (ZoneAssignment): rel_seq 4 must succeed cleanly.
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 61, 2, 1, 0, &admin));
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 62, 3, 1, 0, &ReliableMsg::PlayerJoined {
            player_id: 1,
            role: Protagonist::Primary,
            name: "Host".into(),
        }));
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 63, 4, 1, 0, &zone));
        assert_eq!(client.zone.solo, 0, "new session rel_seq 4 must not be hijacked by stale packet");
        assert_eq!(client.zone.owner_id, 1);

        // A second outage on the same server run rejects both earlier Welcomes (100, 200) and accepts 300.
        client.reset_connection(1_500);
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 70, 1, 1, 0, &welcome2));
        assert!(!client.connected, "second outage must still reject previous session Welcome");
        let welcome3 = mk_welcome(300);
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 75, 1, 1, 0, &welcome3));
        assert!(client.connected);

        // Server restart with a new server run (888) and pkt_num = 1 must be accepted cleanly after reset.
        client.reset_connection(2_000);
        client.handle_datagram(&seal_srv_rel(&key, 888, 1, 1, 1, 0, &welcome));
        assert!(client.connected, "fresh server run after restart must connect cleanly");

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_population_cannot_resurrect_after_despawn_zone_transfer_or_timeout() {
        let (mut client, dir, key) = make_test_client("stale-pop");
        let srv_run = 900;
        let welcome = ReliableMsg::Welcome {
            player_id: 2,
            assigned_role: Protagonist::Secondary,
            max_players: 4,
            tick_hz: 30,
            server_time_ms: 100,
        };
        let mirror_zone = ReliableMsg::ZoneAssignment {
            cell_x: 0,
            cell_y: 0,
            owner_id: 1,
            profile: coop_proto::PopProfile::Medium,
            solo: false,
            pop_epoch: 1,
        };
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 10, 1, 1, 0, &welcome));
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 11, 2, 1, 0, &mirror_zone));

        let veh_batch = |pkt, net_id| {
            let mut v = mk_veh(10.0, 0.0, 0.0, 0);
            v.net_id = net_id;
            seal_unreliable(&key, 0, srv_run, pkt, &UnreliableMsg::PopVehBatch { pop_epoch: 1, cell_x: 0, cell_y: 0, seq: pkt as u16, entities: vec![v] })
        };
        let ped_batch = |pkt, net_id| {
            let mut p = mk_ped(12.0, 0.0, 0.0);
            p.net_id = net_id;
            seal_unreliable(&key, 0, srv_run, pkt, &UnreliableMsg::PopPedBatch { pop_epoch: 1, cell_x: 0, cell_y: 0, seq: pkt as u16, entities: vec![p] })
        };

        // 1. Spawn vehicle #5 and ped #6 as mirror, then despawn both at pkt 30.
        client.handle_datagram(&veh_batch(20, 5));
        client.handle_datagram(&ped_batch(21, 6));
        assert!(client.pop_vehs.contains_key(&5));
        assert!(client.pop_peds.contains_key(&6));
        let despawn = ReliableMsg::PopDespawn { pop_epoch: 1, reason: 0, peds: vec![6], vehicles: vec![5] };
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 30, 3, 1, 0, &despawn));
        assert!(!client.pop_vehs.contains_key(&5));
        assert!(!client.pop_peds.contains_key(&6));

        // Delayed pre-despawn unreliable batches (pkt 25, 26 < 30) must NOT resurrect #5 or #6.
        client.handle_datagram(&veh_batch(25, 5));
        client.handle_datagram(&ped_batch(26, 6));
        assert!(!client.pop_vehs.contains_key(&5), "pre-despawn batch must not resurrect vehicle");
        assert!(!client.pop_peds.contains_key(&6), "pre-despawn batch must not resurrect ped");

        // Post-despawn batch (pkt 35 > 30) re-entering scope IS accepted.
        client.handle_datagram(&veh_batch(35, 5));
        assert!(client.pop_vehs.contains_key(&5));

        // 2. Ownership transfer to this client (owner_id == 2) clears mirrored pop & partial pop look assembly,
        // and subsequent delayed unreliable mirror batches are rejected while owner.
        client.handle_datagram(&seal_srv_rel(
            &key,
            srv_run,
            36,
            4,
            1,
            0,
            &ReliableMsg::VehicleAppearance {
                is_pop: true,
                net_id: 5,
                mode: coop_proto::VEH_LOOK_FULL,
                look_hash: 0x1234,
                chunk_idx: 0,
                chunk_count: 2,
                recipes: vec![1, 2],
            },
        ));
        assert!(client.veh_look_asm.contains_key(&(true, 5)));
        let owner_zone = ReliableMsg::ZoneAssignment {
            cell_x: 0,
            cell_y: 0,
            owner_id: 2,
            profile: coop_proto::PopProfile::Medium,
            solo: false,
            pop_epoch: 1,
        };
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 40, 5, 1, 0, &owner_zone));
        assert!(client.pop_vehs.is_empty());
        assert!(!client.veh_look_asm.contains_key(&(true, 5)));
        client.handle_datagram(&veh_batch(45, 9));
        client.handle_datagram(&ped_batch(46, 10));
        assert!(client.pop_vehs.is_empty(), "owner must not accept delayed mirror vehicles");
        assert!(client.pop_peds.is_empty(), "owner must not accept delayed mirror peds");

        // 3. Returning to mirror mode must still reject pre-transfer delayed batches (pkt <= 40),
        //    and out-of-order delayed batches must not rewind a live mirrored vehicle's position.
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 50, 6, 1, 0, &mirror_zone));
        client.handle_datagram(&veh_batch(39, 9));
        assert!(!client.pop_vehs.contains_key(&9), "pre-transfer delayed vehicle must not resurrect after returning to mirror");

        let veh_at = |pkt, net_id, x| {
            let mut v = mk_veh(x, 0.0, 0.0, 0);
            v.net_id = net_id;
            seal_unreliable(&key, 0, srv_run, pkt, &UnreliableMsg::PopVehBatch { pop_epoch: 1, cell_x: 0, cell_y: 0, seq: pkt as u16, entities: vec![v] })
        };
        client.handle_datagram(&veh_at(53, 7, 20.0));
        client.handle_datagram(&veh_at(51, 7, 10.0));
        assert!(client.pop_vehs.contains_key(&7));
        assert!(
            (client.pop_vehs[&7].sample(client.pop_vehs[&7].heard_ms()).pos[0] - 20.0).abs() < 1e-3,
            "delayed older PopVehBatch must not rewind vehicle position"
        );
        // 4. Local stale timeout in write_ipc prunes entity and emits IpcEvent::pop_despawn to game.
        let heard = client.pop_vehs[&7].heard_ms();
        // Drain prior game events.
        // SAFETY: sole consumer in this unit test.
        while unsafe { client.ipc.client_to_game().pop() }.is_some() {}
        client.write_ipc(heard + POP_STALE_MS + 1);
        assert!(!client.pop_vehs.contains_key(&7), "stale mirrored vehicle must be pruned");
        let mut saw_despawn = false;
        // SAFETY: sole consumer in this unit test.
        while let Some(ev) = unsafe { client.ipc.client_to_game().pop() } {
            if ev.event_kind() == EventKind::PopDespawn && ev.flags != 0 && ev.u32_a == 7 {
                saw_despawn = true;
            }
        }
        assert!(saw_despawn, "local stale prune must emit IpcEvent::pop_despawn");

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_aba_vehicle_handoff_and_recycled_id_block_stale_vehicle_state() {
        let (mut client, dir, key) = make_test_client("aba-vehicle");
        let srv_run = 777u32;

        // Connect as player #3 watching player #1 (A) and player #2 (B) swap vehicle #5.
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 10, 1, 1, 0,
            &ReliableMsg::Welcome { player_id: 3, assigned_role: Protagonist::Any, max_players: 4, tick_hz: 30, server_time_ms: 100 },
        ));
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 11, 2, 1, 0,
            &ReliableMsg::VehicleSpawned { net_id: 5, owner_id: 1, tag: 1, model: 0xca5, kind: VehicleKind::Ground, pos: [10.0, 0.0, 3.0], heading: 0.0 },
        ));

        let veh_pkt = |pkt, owner_id, time_ms, x| {
            seal_unreliable(
                &key, 0, srv_run, pkt,
                &UnreliableMsg::VehicleState(VehicleState {
                    net_id: 5,
                    owner_id,
                    seq: pkt,
                    time_ms,
                    pos: [x, 0.0, 3.0],
                    ..VehicleState::default()
                }),
            )
        };
        let delayed_a_tenure1 = veh_pkt(20, 1, 1_000, 12.0);
        // Transfer A -> B (pkt 25), B drives to x=80.0 (pkt 30), transfer B -> A (pkt 40).
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 25, 3, 1, 0, &ReliableMsg::VehicleOwnerChanged { net_id: 5, new_owner_id: 2 }));
        client.handle_datagram(&veh_pkt(30, 2, 2_000, 80.0));
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 40, 4, 1, 0, &ReliableMsg::VehicleOwnerChanged { net_id: 5, new_owner_id: 1 }));
        assert!(client.vehicles[&5].track.newest().is_none());

        // Delayed server pkt 20 from A's first tenure MUST NOT enter v.track after B -> A at pkt 40.
        client.handle_datagram(&delayed_a_tenure1);
        assert!(
            client.vehicles[&5].track.newest().is_none(),
            "delayed server-relayed first-tenure VehicleState must be rejected after A->B->A"
        );
        // Fresh second-tenure pkt 41 IS accepted.
        client.handle_datagram(&veh_pkt(41, 1, 3_000, 85.0));
        assert_eq!(client.vehicles[&5].track.newest().unwrap().pos[0], 85.0);

        // Despawn & recycled net_id #5 at pkt 60 must block delayed pre-despawn pkt 55.
        let delayed_pre_despawn = veh_pkt(55, 1, 3_500, 86.0);
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 58, 5, 1, 0, &ReliableMsg::VehicleDespawn { net_id: 5 }));
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 60, 6, 1, 0,
            &ReliableMsg::VehicleSpawned { net_id: 5, owner_id: 1, tag: 2, model: 0xb1e, kind: VehicleKind::Bike, pos: [200.0, 0.0, 3.0], heading: 0.0 },
        ));
        client.handle_datagram(&delayed_pre_despawn);
        assert!(
            client.vehicles[&5].track.newest().is_none(),
            "delayed pre-despawn VehicleState must not poison recycled vehicle net_id"
        );
        client.handle_datagram(&veh_pkt(61, 1, 4_000, 205.0));
        assert_eq!(client.vehicles[&5].track.newest().unwrap().pos[0], 205.0);

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_out_of_order_multipart_appearance_veh_look_and_stale_pop_tombstone() {
        let (mut client, dir, key) = make_test_client("ooo-appearance");
        let srv_run = 888u32;

        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 10, 1, 1, 0,
            &ReliableMsg::Welcome { player_id: 2, assigned_role: Protagonist::Secondary, max_players: 4, tick_hz: 30, server_time_ms: 100 },
        ));
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 11, 2, 1, 0,
            &ReliableMsg::PlayerJoined { player_id: 1, role: Protagonist::Primary, name: "Host".into() },
        ));
        // SAFETY: sole test consumer.
        while unsafe { client.ipc.client_to_game().pop() }.is_some() {}

        // 1. Out-of-order 2-chunk Appearance (chunk 1 arrives BEFORE chunk 0):
        //    chunk 1 alone MUST NOT commit a corrupt half-outfit (model=0, hash=0);
        //    once chunk 0 arrives, items must commit in exact [chunk 0, chunk 1] order!
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 12, 3, 1, 0,
            &ReliableMsg::Appearance { player_id: 1, model_key: 100, outfit_hash: 0x5555, chunk_idx: 1, chunk_count: 2, items: vec![(2, 20)] },
        ));
        assert_eq!(client.peers[&1].outfit.hash, 0, "out-of-order trailing chunk must not commit incomplete outfit");
        assert_eq!(client.peers[&1].outfit.count, 0);
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 13, 4, 1, 0,
            &ReliableMsg::Appearance { player_id: 1, model_key: 100, outfit_hash: 0x5555, chunk_idx: 0, chunk_count: 2, items: vec![(1, 10)] },
        ));
        let outfit = client.peers[&1].outfit;
        assert_eq!(outfit.model, 100);
        assert_eq!(outfit.hash, 0x5555);
        assert_eq!(outfit.count, 2);
        assert_eq!((outfit.items[0].item, outfit.items[0].palette), (1, 10));
        assert_eq!((outfit.items[1].item, outfit.items[1].palette), (2, 20));

        // 2. Single-chunk VehicleAppearance must clear any stale partial multipart assembly for that vehicle.
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 14, 5, 1, 0,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: 9, mode: 1, look_hash: 0x1111, chunk_idx: 0, chunk_count: 2, recipes: vec![1] },
        ));
        assert!(client.veh_look_asm.contains_key(&(false, 9)));
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 15, 6, 1, 0,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: 9, mode: 1, look_hash: 0x2222, chunk_idx: 0, chunk_count: 1, recipes: vec![9] },
        ));
        assert!(!client.veh_look_asm.contains_key(&(false, 9)), "1-chunk VehicleAppearance must clear stale partial assembly");

        // 3. Stale-expired mirrored pop vehicle must leave a tombstone so a delayed pre-expiry packet cannot resurrect it.
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 20, 7, 1, 0,
            &ReliableMsg::ZoneAssignment { cell_x: 0, cell_y: 0, owner_id: 1, profile: coop_proto::PopProfile::Medium, solo: false, pop_epoch: 1 },
        ));
        let veh_batch = |pkt, x| {
            let mut v = mk_veh(x, 0.0, 0.0, 0);
            v.net_id = 12;
            seal_unreliable(&key, 0, srv_run, pkt, &UnreliableMsg::PopVehBatch { pop_epoch: 1, cell_x: 0, cell_y: 0, seq: pkt as u16, entities: vec![v] })
        };
        client.handle_datagram(&veh_batch(25, 40.0));
        assert!(client.pop_vehs.contains_key(&12));
        let heard = client.pop_vehs[&12].heard_ms();
        client.write_ipc(heard + POP_STALE_MS + 1);
        assert!(!client.pop_vehs.contains_key(&12));
        // Delayed older packet pkt 24 (< 25) MUST NOT resurrect the stale-pruned vehicle.
        client.handle_datagram(&veh_batch(24, 30.0));
        assert!(!client.pop_vehs.contains_key(&12), "delayed pre-expiry packet must not resurrect stale-pruned pop vehicle");

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cr4_client_veh_look_asm_eviction_preserves_shared_vehicle_and_bounds_lifetime() {
        let (mut client, dir, key) = make_test_client("cr4-veh-look-asm");
        let srv_run = 0x4444_5555u32;

        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 10, 1, 1, 0,
            &ReliableMsg::Welcome { player_id: 2, assigned_role: Protagonist::Secondary, max_players: 4, tick_hz: 30, server_time_ms: 1000 },
        ));
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 11, 2, 1, 0,
            &ReliableMsg::ZoneAssignment { cell_x: 0, cell_y: 0, owner_id: 1, profile: coop_proto::PopProfile::Medium, solo: false, pop_epoch: 1 },
        ));

        // Start an in-progress 2-chunk look for a SHARED player vehicle (is_pop=false, net_id=9).
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 12, 3, 1, 0,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: 9, mode: 1, look_hash: 0xabcd, chunk_idx: 0, chunk_count: 2, recipes: vec![1, 2] },
        ));
        assert!(client.veh_look_asm.contains_key(&(false, 9)));

        // Flood 270 partial population vehicle looks (is_pop=true, net_id 1..=270):
        // veh_look_asm MUST stay bounded <= MAX_VEH_LOOK_ASM (256) AND MUST NOT evict the in-progress shared vehicle (false, 9)!
        for i in 1u32..=270 {
            client.handle_datagram(&seal_srv_rel(
                &key, srv_run, 12 + i, 3 + i, 1, 0,
                &ReliableMsg::VehicleAppearance { is_pop: true, net_id: i, mode: 1, look_hash: 0x1000 + i, chunk_idx: 0, chunk_count: 2, recipes: vec![i] },
            ));
            assert!(client.veh_look_asm.len() <= MAX_VEH_LOOK_ASM, "veh_look_asm must remain bounded <= {MAX_VEH_LOOK_ASM}");
        }
        assert!(
            client.veh_look_asm.contains_key(&(false, 9)),
            "CR-4: population look churn must never wipe an in-progress shared vehicle look assembly"
        );

        // Complete chunk 1 of shared vehicle 9 -> must emit complete VehLookSlot with exact [1, 2, 3, 4]!
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 300, 274, 1, 0,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: 9, mode: 1, look_hash: 0xabcd, chunk_idx: 1, chunk_count: 2, recipes: vec![3, 4] },
        ));
        assert!(!client.veh_look_asm.contains_key(&(false, 9)));
        // SAFETY: sole test consumer.
        let mut received = Vec::new();
        while let Some(slot) = unsafe { client.ipc.pop_veh_look_from_client() } {
            received.push(slot);
        }
        assert!(
            received.iter().any(|s| s.is_pop == 0 && s.net_id == 9 && s.look_hash == 0xabcd && s.as_slice() == [1, 2, 3, 4]),
            "CR-4: shared vehicle look must reassemble intact after pop churn: {received:?}"
        );

        // Abandoned partial entries must expire cleanly via write_ipc TTL pruning (bounded lifetime).
        let latest_ts = client.veh_look_asm.values().map(|a| a.updated_ms).max().unwrap_or(0);
        client.write_ipc(latest_ts + POP_STALE_MS * 2 + 1);
        assert!(client.veh_look_asm.is_empty(), "CR-4: abandoned partial veh_look_asm entries must expire");

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn story_client_rejects_guest_cmds_cross_session_stale_revs_wrap_and_stale_attempt_cmds() {
        use coop_proto::{StoryOutcome, StoryPhase, StoryState, story_flag};

        let (mut client, dir, key) = make_test_client("story-client-guards");
        let srv_run = 0x5555_6666u32;

        client.handle_datagram(&seal_srv_rel(
            &key,
            srv_run,
            10,
            1,
            1,
            0,
            &ReliableMsg::Welcome { player_id: 2, assigned_role: Protagonist::Secondary, max_players: 4, tick_hz: 30, server_time_ms: 1000 },
        ));
        let st_s1_near_max = StoryState {
            host_id: 1,
            phase: StoryPhase::Active,
            last_outcome: StoryOutcome::None,
            flags: story_flag::HOST_CONNECTED,
            session_id: 100,
            mission_seq: 1,
            attempt_seq: 2,
            revision: u32::MAX - 1,
            last_outcome_mission_seq: 0,
            last_outcome_attempt_seq: 0,
            objective_pos: Some([10.0, 20.0, 3.0]),
        };
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 11, 2, 1, 0, &ReliableMsg::StoryState(st_s1_near_max)));
        let snap = client.ipc.read_story().unwrap();
        assert_eq!(
            (snap.valid, snap.host_id, snap.session_id, snap.revision, snap.objective()),
            (1, 1, 100, u32::MAX - 1, Some([10.0, 20.0, 3.0]))
        );

        // Host handover to NEW session 101 at rev = u32::MAX (monotonic +1 step near wrap).
        let st_s2_max = StoryState {
            host_id: 3,
            phase: StoryPhase::Idle,
            last_outcome: StoryOutcome::None,
            flags: story_flag::HOST_CONNECTED,
            session_id: 101,
            mission_seq: 0,
            attempt_seq: 0,
            revision: u32::MAX,
            last_outcome_mission_seq: 0,
            last_outcome_attempt_seq: 0,
            objective_pos: None,
        };
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 12, 3, 1, 0, &ReliableMsg::StoryState(st_s2_max)));
        assert_eq!((client.ipc.read_story().unwrap().session_id, client.ipc.read_story().unwrap().revision), (101, u32::MAX));

        // Delayed StoryState from OLD session 100 (rev = u32::MAX - 1) MUST be rejected after handover.
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 13, 4, 1, 0, &ReliableMsg::StoryState(st_s1_near_max)));
        assert_eq!(
            (client.ipc.read_story().unwrap().session_id, client.ipc.read_story().unwrap().revision),
            (101, u32::MAX),
            "delayed pre-handover StoryState from old session must be rejected"
        );

        // Wrap cleanly u32::MAX -> 1 on session 101.
        let st_s2_wrap1 = StoryState {
            host_id: 3,
            phase: StoryPhase::Active,
            last_outcome: StoryOutcome::None,
            flags: story_flag::HOST_CONNECTED,
            session_id: 101,
            mission_seq: 1,
            attempt_seq: 1,
            revision: 1,
            last_outcome_mission_seq: 0,
            last_outcome_attempt_seq: 0,
            objective_pos: None,
        };
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 14, 5, 1, 0, &ReliableMsg::StoryState(st_s2_wrap1)));
        assert_eq!((client.ipc.read_story().unwrap().session_id, client.ipc.read_story().unwrap().revision), (101, 1));

        // Delayed pre-wrap StoryState from OLD session 100 (rev = u32::MAX) MUST be rejected after wrap to rev = 1!
        let stale_old_session = StoryState { revision: u32::MAX, ..st_s1_near_max };
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 15, 6, 1, 0, &ReliableMsg::StoryState(stale_old_session)));
        assert_eq!(
            (client.ipc.read_story().unwrap().session_id, client.ipc.read_story().unwrap().revision),
            (101, 1),
            "delayed pre-wrap old-session StoryState after host handover must be rejected"
        );

        // Guest pushing EventKind::StoryCmd locally is dropped fail-closed without touching reliable queue.
        let pending_before = client.reliable.pending_len();
        // SAFETY: sole test producer.
        unsafe {
            assert!(client.ipc.game_to_client().push(IpcEvent::story_confirm_complete(101, 1, 1, 1)));
        }
        client.pump_game_outbound(2_000);
        assert_eq!(client.reliable.pending_len(), pending_before, "guest story cmd must not be queued");

        // Connection reset immediately wipes StorySnapshot and revision latch in IPC so stale banners never linger.
        client.reset_connection(3_000);
        let cleared = client.ipc.read_story().unwrap();
        assert_eq!((cleared.valid, cleared.host_id, cleared.phase, cleared.objective_active), (0, 0, 0, 0));

        // Reconnect as Primary host on a restarted server run: stale attempt/rev StoryCmd dropped locally; cmd_seq wraps u32::MAX -> 1!
        let srv_run2 = 0x7777_8888u32;
        client.handle_datagram(&seal_srv_rel(
            &key,
            srv_run2,
            20,
            1,
            1,
            0,
            &ReliableMsg::Welcome { player_id: 1, assigned_role: Protagonist::Primary, max_players: 4, tick_hz: 30, server_time_ms: 4000 },
        ));
        let st_host_a2 = StoryState {
            host_id: 1,
            phase: StoryPhase::Active,
            last_outcome: StoryOutcome::None,
            flags: story_flag::HOST_CONNECTED,
            session_id: 500,
            mission_seq: 1,
            attempt_seq: 2,
            revision: 7,
            last_outcome_mission_seq: 0,
            last_outcome_attempt_seq: 0,
            objective_pos: None,
        };
        client.handle_datagram(&seal_srv_rel(&key, srv_run2, 21, 2, 1, 0, &ReliableMsg::StoryState(st_host_a2)));
        let before_stale = client.reliable.pending_len();
        // SAFETY: sole test producer.
        unsafe {
            // Stale attempt=1 and stale rev=6 commands are dropped locally!
            assert!(client.ipc.game_to_client().push(IpcEvent::story_confirm_retry(500, 1, 1, 7)));
            assert!(client.ipc.game_to_client().push(IpcEvent::story_confirm_retry(500, 1, 2, 6)));
        }
        client.pump_game_outbound(4_100);
        assert_eq!(client.reliable.pending_len(), before_stale, "stale attempt/rev StoryCmd must be dropped locally");

        // Fresh matching command wraps story_cmd_seq u32::MAX -> 1 cleanly.
        client.story_cmd_seq = u32::MAX;
        // SAFETY: sole test producer.
        unsafe {
            assert!(client.ipc.game_to_client().push(IpcEvent::story_confirm_retry(500, 1, 2, 7)));
        }
        client.pump_game_outbound(4_200);
        assert_eq!(client.story_cmd_seq, 1);
        assert_eq!(client.reliable.pending_len(), before_stale + 1);

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delayed_pre_leave_udp_player_state_never_bleeds_into_reused_player_id_remote_anim_slot() {
        use coop_proto::anim::{ActionKind, ActionPhase, ActionRecord, AnimLayer, AnimWireSnapshot};

        let (mut client, dir, key) = make_test_client("anim-slot-bleed-guard");
        let srv_run = 0xaaaa_bbbbu32;

        client.handle_datagram(&seal_srv_rel(
            &key,
            srv_run,
            10,
            1,
            1,
            0,
            &ReliableMsg::Welcome {
                player_id: 1,
                assigned_role: Protagonist::Primary,
                max_players: 4,
                tick_hz: 30,
                server_time_ms: 1000,
            },
        ));
        client.handle_datagram(&seal_srv_rel(
            &key,
            srv_run,
            11,
            2,
            1,
            0,
            &ReliableMsg::PlayerJoined {
                player_id: 2,
                role: Protagonist::Secondary,
                name: "Alice".into(),
            },
        ));

        let alice_anim = AnimWireSnapshot {
            epoch: 1,
            flags: 0,
            active_len: 1,
            edge_len: 0,
            active: [
                ActionRecord {
                    layer: AnimLayer::FullBodyAction,
                    kind: ActionKind::Scenario,
                    instance_id: 1,
                    phase: ActionPhase::Active,
                    elapsed_ms: 40,
                    param_hash: 0xe6b7_7638,
                    flags: 0,
                },
                ActionRecord::default(),
                ActionRecord::default(),
                ActionRecord::default(),
            ],
            edges: [ActionRecord::default(); coop_proto::anim::MAX_RECENT_EDGES],
        };
        let alice_pkt_12 = seal_unreliable(
            &key,
            0,
            srv_run,
            12,
            &UnreliableMsg::PlayerState(PlayerState {
                player_id: 2,
                seq: 1,
                time_ms: 100,
                pos: [10.0, 20.0, 5.0],
                anim: alice_anim,
                ..PlayerState::default()
            }),
        );
        // Delayed UDP packet from Alice (pkt 13, created BEFORE Alice leaves at pkt 15).
        let alice_delayed_pkt_13 = seal_unreliable(
            &key,
            0,
            srv_run,
            13,
            &UnreliableMsg::PlayerState(PlayerState {
                player_id: 2,
                seq: 2,
                time_ms: 120,
                pos: [11.0, 20.0, 5.0],
                anim: alice_anim,
                ..PlayerState::default()
            }),
        );

        client.handle_datagram(&alice_pkt_12);
        client.write_ipc(100);
        let tbl_a = client.ipc.read_remote_anim().unwrap();
        let slot_a = tbl_a.slots.iter().find(|s| s.is_valid()).expect("Alice slot valid");
        let alice_seq = slot_a.seq;
        assert_eq!(slot_a.player_id, 2);

        // Alice leaves (pkt 15), then Bob immediately joins reusing player_id = 2 (pkt 16).
        client.handle_datagram(&seal_srv_rel(
            &key,
            srv_run,
            15,
            3,
            1,
            0,
            &ReliableMsg::PlayerLeft { player_id: 2, reason: coop_proto::LeaveReason::Quit },
        ));
        client.write_ipc(200);
        assert!(
            client.ipc.read_remote_anim().unwrap().slots.iter().all(|s| !s.is_valid() && s.active_peer == 0),
            "departed Alice must be wiped from RemoteAnimTable"
        );

        client.handle_datagram(&seal_srv_rel(
            &key,
            srv_run,
            16,
            4,
            1,
            0,
            &ReliableMsg::PlayerJoined {
                player_id: 2,
                role: Protagonist::Secondary,
                name: "Bob".into(),
            },
        ));

        // Now Alice's delayed UDP datagram (pkt 13 < left pkt 15) arrives AFTER Bob joined!
        client.handle_datagram(&alice_delayed_pkt_13);
        client.write_ipc(220);
        let tbl_after_delayed = client.ipc.read_remote_anim().unwrap();
        assert!(
            tbl_after_delayed.slots.iter().all(|s| !s.is_valid()),
            "delayed pre-leave UDP PlayerState from Alice must NEVER populate Bob's RemoteAnimSlot!"
        );

        // Bob sends his own fresh Crouch under identical epoch=1 (pkt 17 > 15) -> accepted with seq > alice_seq!
        let bob_anim = AnimWireSnapshot {
            epoch: 1,
            flags: 0,
            active_len: 1,
            edge_len: 0,
            active: [
                ActionRecord {
                    layer: AnimLayer::StanceModifier,
                    kind: ActionKind::Crouch,
                    instance_id: 1,
                    phase: ActionPhase::Active,
                    elapsed_ms: 20,
                    param_hash: 0,
                    flags: 0,
                },
                ActionRecord::default(),
                ActionRecord::default(),
                ActionRecord::default(),
            ],
            edges: [ActionRecord::default(); coop_proto::anim::MAX_RECENT_EDGES],
        };
        let bob_pkt_17 = seal_unreliable(
            &key,
            0,
            srv_run,
            17,
            &UnreliableMsg::PlayerState(PlayerState {
                player_id: 2,
                seq: 1,
                time_ms: 50,
                pos: [90.0, 90.0, 5.0],
                anim: bob_anim,
                ..PlayerState::default()
            }),
        );
        client.handle_datagram(&bob_pkt_17);
        client.write_ipc(240);
        let tbl_b = client.ipc.read_remote_anim().unwrap();
        let slot_b = tbl_b.slots.iter().find(|s| s.is_valid()).expect("Bob slot valid");
        assert_eq!(slot_b.player_id, 2);
        assert_eq!(slot_b.epoch, 1);
        assert!(
            slot_b.seq > alice_seq,
            "reused player_id with same epoch=1 must get strictly higher seq ({} > {})",
            slot_b.seq,
            alice_seq
        );
        assert_eq!(slot_b.active[0].kind, ActionKind::Crouch as u8);

        // Connection reset immediately wipes RemoteAnimTable in IPC.
        client.reset_connection(300);
        assert!(
            client.ipc.read_remote_anim().unwrap().slots.iter().all(|s| !s.is_valid() && s.active_peer == 0),
            "reset_connection must wipe RemoteAnimTable immediately"
        );

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_shutdown_sends_redundant_monotonic_goodbyes_surviving_first_packet_loss() {
        use std::sync::{Arc, Mutex};

        struct CaptureDatagram(Arc<Mutex<Vec<Vec<u8>>>>);
        impl coop_proto::transport::Datagram for CaptureDatagram {
            fn send_to(&self, bytes: &[u8], _: SocketAddr) -> std::io::Result<usize> {
                self.0.lock().unwrap().push(bytes.to_vec());
                Ok(bytes.len())
            }
            fn recv_from(&self, _: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
                Err(std::io::ErrorKind::WouldBlock.into())
            }
        }

        let dir = std::env::temp_dir().join(format!("larp-coop-client-shutdown-bye-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ipc_path = dir.join("c.ipc");
        let server_addr = SocketAddr::from(([127, 0, 0, 1], 10000));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let cfg = ClientConfig {
            server: server_addr.to_string(),
            secret: "test".into(),
            name: "Host".into(),
            role: Protagonist::Primary,
            ipc_path,
            log_path: None,
            fake_pos: None,
            fake_waypoint: None,
            feature_flags: coop_ipc::feature::DEFAULT,
            interp_delay_ms: Some(40.0),
            duration_secs: None,
        };
        let key = Key::from_secret(&cfg.secret);
        let mut client = Client::with_transport(cfg, CaptureDatagram(Arc::clone(&sent)), server_addr).unwrap();
        let welcome = seal_srv_rel(
            &key,
            77,
            1,
            1,
            0,
            0,
            &ReliableMsg::Welcome {
                player_id: 1,
                assigned_role: Protagonist::Primary,
                max_players: 4,
                tick_hz: 30,
                server_time_ms: 100,
            },
        );
        client.handle_datagram(&welcome);
        sent.lock().unwrap().clear();

        client.shutdown();

        let pkts = sent.lock().unwrap();
        assert_eq!(pkts.len(), 3, "shutdown must emit 3 redundant Goodbye datagrams");
        let mut pkt_nums = Vec::new();
        let mut rel_seqs = Vec::new();
        for raw in pkts.iter() {
            let (hdr, pkt) = open_packet(&key, raw).expect("valid sealed Goodbye");
            pkt_nums.push(hdr.number);
            match pkt {
                Packet::Reliable { rel_seq, msg: ReliableMsg::Goodbye { player_id: 1 }, .. } => {
                    rel_seqs.push(rel_seq);
                }
                other => panic!("expected ReliableMsg::Goodbye {{ player_id: 1 }}, got {other:?}"),
            }
        }
        // Distinct strictly increasing packet numbers (passes ReplayGuard if copy #1 drops),
        // identical monotonic rel_seq (deduplicated cleanly if multiple copies arrive).
        assert!(pkt_nums[0] < pkt_nums[1] && pkt_nums[1] < pkt_nums[2], "pkt_nums={pkt_nums:?}");
        assert_eq!(rel_seqs[0], rel_seqs[1]);
        assert_eq!(rel_seqs[1], rel_seqs[2]);
        assert!(rel_seqs[0] >= 1 && rel_seqs[0] < 100, "monotonic rel_seq expected, got {}", rel_seqs[0]);

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_validates_shared_parent_detaches_on_despawn_and_tracks_pop_diag() {
        let (mut client, dir, key) = make_test_client("beta4-parent-diag");
        let srv_run = 900u32;
        let welcome = seal_srv_rel(
            &key, srv_run, 1, 1, 0, 0,
            &ReliableMsg::Welcome {
                player_id: 2,
                assigned_role: Protagonist::Secondary,
                max_players: 4,
                tick_hz: 30,
                server_time_ms: 100,
            },
        );
        client.handle_datagram(&welcome);
        let zone = seal_srv_rel(
            &key, srv_run, 2, 2, 0, 0,
            &ReliableMsg::ZoneAssignment {
                cell_x: 0, cell_y: 0, owner_id: 1, profile: PopProfile::Full, solo: false, pop_epoch: 5,
            },
        );
        client.handle_datagram(&zone);

        // 1. Compact ped pointing to nonexistent SharedVehicle #777 must be dropped.
        let bad_compact = PopPedState {
            net_id: 30,
            entity_gen: 1,
            kind: PopPedKind::Ambient,
            model_hash: 0xAA01,
            pos: [0.0; 3],
            vel: [0.0; 3],
            heading: 0.0,
            health: 200,
            weapon: 0,
            variation_hash: 0,
            flags: pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH | pop_pflag::SEATED_COMPACT,
            veh_net_id: 777,
            seat: 0,
            priority_tier: 0,
        };
        // Full-pose ped pointing to nonexistent SharedVehicle #777 gets parent stripped.
        let bad_full = PopPedState {
            net_id: 31,
            flags: pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH,
            pos: [10.0, 20.0, 3.0],
            ..bad_compact
        };
        let batch1 = seal_unreliable(
            &key, 0, srv_run, 10,
            &UnreliableMsg::PopPedBatch { pop_epoch: 5, cell_x: 0, cell_y: 0, seq: 1, entities: vec![bad_compact, bad_full] },
        );
        client.handle_datagram(&batch1);
        assert_eq!(client.pop_diag.invalid_shared_parent_dropped, 2);
        assert!(!client.pop_peds.contains_key(&30));
        let p31 = client.pop_peds[&31].sample(client.now_ms());
        assert_eq!(p31.veh_net_id, 0);
        assert_eq!(p31.flags & (pop_pflag::PARENT_SHARED_VEH | pop_pflag::IN_VEH), 0);

        // 2. Spawn real SharedVehicle #55, bind ped #32 to it, then despawn #55 -> ped #32 detaches cleanly.
        let sv_spawn = seal_srv_rel(
            &key, srv_run, 11, 3, 0, 0,
            &ReliableMsg::VehicleSpawned {
                net_id: 55, owner_id: 1, tag: 1, model: 0xCAFE, kind: VehicleKind::Ground,
                pos: [12.0, 22.0, 3.0], heading: 0.0,
            },
        );
        client.handle_datagram(&sv_spawn);
        let good_occ = PopPedState {
            net_id: 32,
            flags: pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH | pop_pflag::SEATED_COMPACT,
            veh_net_id: 55,
            seat: 0,
            ..bad_compact
        };
        let batch2 = seal_unreliable(
            &key, 0, srv_run, 12,
            &UnreliableMsg::PopPedBatch { pop_epoch: 5, cell_x: 0, cell_y: 0, seq: 2, entities: vec![good_occ] },
        );
        client.handle_datagram(&batch2);
        assert_eq!(client.pop_peds[&32].sample(client.now_ms()).veh_net_id, 55);

        // Stale packet for ped #32 increments reorder_drops; entity_gen bump increments identity_resets.
        let stale = seal_unreliable(
            &key, 0, srv_run, 9,
            &UnreliableMsg::PopPedBatch { pop_epoch: 5, cell_x: 0, cell_y: 0, seq: 1, entities: vec![good_occ] },
        );
        client.handle_datagram(&stale);
        assert_eq!(client.pop_diag.reorder_drops, 1);
        let new_gen = PopPedState { entity_gen: 2, ..good_occ };
        let gen_pkt = seal_unreliable(
            &key, 0, srv_run, 13,
            &UnreliableMsg::PopPedBatch { pop_epoch: 5, cell_x: 0, cell_y: 0, seq: 3, entities: vec![new_gen] },
        );
        client.handle_datagram(&gen_pkt);
        assert_eq!(client.pop_diag.identity_resets, 1);
        assert_eq!(client.pop_peds[&32].updates(), 2);

        let sv_despawn = seal_srv_rel(
            &key, srv_run, 14, 4, 0, 0,
            &ReliableMsg::VehicleDespawn { net_id: 55 },
        );
        client.handle_datagram(&sv_despawn);
        let p32_after = client.pop_peds[&32].sample(client.now_ms());
        assert_eq!(p32_after.veh_net_id, 0);
        assert_eq!(p32_after.flags & (pop_pflag::PARENT_SHARED_VEH | pop_pflag::IN_VEH), 0);
        assert_eq!(client.pop_diag.reciprocal_occupant_detaches, 1);

        // Verify percentile summary and uplink traffic priority helper.
        assert_eq!(ClientPopDiag::percentile_ms(&[10, 50, 200, 900], 50), Some(200));
        assert_eq!(ClientPopDiag::percentile_ms(&[10, 50, 200, 900], 95), Some(900));
        assert_eq!(
            prioritize_veh_tier(PopTier::Tier0, 12.0, 0.0, PopVehKind::Ambient, vflag::HANDBRAKE, false, false),
            PopTier::Tier2
        );
        assert_eq!(
            prioritize_veh_tier(PopTier::Tier1, 40.0, 7.5, PopVehKind::Ambient, vflag::ENGINE_ON, false, false),
            PopTier::Tier0
        );
        let mut vtr = PopVehInterp::new(
            PopVehState { net_id: 1, entity_gen: 1, model_hash: 0xAA, ..PopVehState::default() },
            100,
        );
        assert_eq!(vtr.first_seen_ms(), 100);
        vtr.push(PopVehState { net_id: 1, entity_gen: 1, model_hash: 0xAA, pos: [1.0, 0.0, 0.0], ..PopVehState::default() }, 200);
        assert_eq!(vtr.updates(), 2);
        let _ = client.pop_peds[&32].first_seen_ms();

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_extra_any_role_syncs_ipc_and_blocks_story_commands() {
        let (mut client, dir, key) = make_test_client("extra-any-role");
        let srv_run = 888u32;

        // 3rd player connects and receives `assigned_role: Protagonist::Any`, plus Primary #1, Secondary #2, and Extra #4.
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 10, 1, 1, 0,
            &ReliableMsg::Welcome { player_id: 3, assigned_role: Protagonist::Any, max_players: 4, tick_hz: 30, server_time_ms: 1_000 },
        ));
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 11, 2, 1, 0,
            &ReliableMsg::PlayerJoined { player_id: 1, role: Protagonist::Primary, name: "Host".into() },
        ));
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 12, 3, 1, 0,
            &ReliableMsg::PlayerJoined { player_id: 2, role: Protagonist::Secondary, name: "Guest".into() },
        ));
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 13, 4, 1, 0,
            &ReliableMsg::PlayerJoined { player_id: 4, role: Protagonist::Any, name: "Extra4".into() },
        ));
        let active_story = coop_proto::StoryState {
            session_id: 5,
            mission_seq: 1,
            attempt_seq: 1,
            revision: 2,
            host_id: 1,
            phase: coop_proto::StoryPhase::Active,
            last_outcome: coop_proto::StoryOutcome::None,
            flags: coop_proto::story_flag::HOST_CONNECTED,
            last_outcome_mission_seq: 0,
            last_outcome_attempt_seq: 0,
            objective_pos: None,
        };
        client.handle_datagram(&seal_srv_rel(&key, srv_run, 14, 5, 1, 0, &ReliableMsg::StoryState(active_story)));
        client.write_ipc(1_050);

        let hdr = client.ipc.header();
        assert_eq!(hdr.local_player_id, 3);
        assert_eq!(hdr.assigned_role, Protagonist::Any as u8);
        assert_eq!(client.peers[&1].role, Protagonist::Primary);
        assert_eq!(client.peers[&2].role, Protagonist::Secondary);
        assert_eq!(client.peers[&4].role, Protagonist::Any);

        // Even if the local DLL pushed a StoryCmd event while assigned `Any`, coop-client MUST drop it!
        let before_story_seq = client.story_cmd_seq;
        let pending_before = client.reliable.pending_len();
        // SAFETY: sole test producer.
        unsafe {
            assert!(client.ipc.game_to_client().push(IpcEvent::story_confirm_complete(5, 1, 1, 2)));
        }
        client.pump_game_outbound(1_100);
        assert_eq!(client.story_cmd_seq, before_story_seq, "extra Any client must never emit StoryCmd");
        assert_eq!(client.reliable.pending_len(), pending_before, "extra Any StoryCmd must not enter reliable queue");

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn downed_peer_never_coasts_blast_velocity_and_holds_dead_flag_through_udp_flicker() {
        let (mut client, dir, key) = make_test_client("downed-drift");
        let srv_run = 77u32;
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 1, 1, 1, 0,
            &ReliableMsg::Welcome { player_id: 1, assigned_role: Protagonist::Primary, max_players: 4, tick_hz: 30, server_time_ms: 1_000 },
        ));
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 2, 2, 1, 0,
            &ReliableMsg::PlayerJoined { player_id: 2, role: Protagonist::Secondary, name: "DownedPeer".into() },
        ));
        // Authoritative server marks peer #2 Downed.
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 3, 3, 1, 0,
            &ReliableMsg::ReviveState { player_id: 2, state: ReviveKind::Downed, reviver_id: 0, progress_pct: 0 },
        ));
        // Peer #2 sends a blast-velocity sample (vel = [14, 0, 0]) and a 1-frame `!DEAD` UDP flicker.
        let mut st = PlayerState {
            player_id: 2,
            seq: 1,
            time_ms: 1_000,
            pos: [100.0, 200.0, 5.0],
            vel: [14.0, 0.0, 0.0],
            move_speed: 6.0,
            flags: 0, // 1-frame UDP flicker without DEAD!
            ..PlayerState::default()
        };
        client.peers.get_mut(&2).unwrap().track.push(st, 1_000.0);
        st.seq = 2;
        st.time_ms = 1_033;
        client.peers.get_mut(&2).unwrap().track.push(st, 1_033.0);

        // Sample 220 ms later (well inside coast window): position MUST stay anchored at [100, 200, 5]
        // with zero velocity, zero move_speed, and DEAD flag held!
        client.write_ipc(1_253);
        let snap = client.ipc.read_client().unwrap();
        let slot = snap.remotes[0];
        assert_eq!(slot.player_id, 2);
        assert_eq!(slot.pos, [100.0, 200.0, 5.0], "downed peer must not coast along blast velocity");
        assert_eq!(slot.vel, [0.0; 3]);
        assert_eq!(slot.move_speed, 0.0);
        assert_ne!(slot.flags & pflag::DEAD, 0, "DEAD flag must hold steady while server revive != Alive");

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parked_car_and_empty_boat_hold_exact_pose_without_coast_drift_or_spawn_snap_on_handoff() {
        let (mut client, dir, key) = make_test_client("veh-parked-boat");
        let srv_run = 88u32;
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 1, 1, 1, 0,
            &ReliableMsg::Welcome { player_id: 2, assigned_role: Protagonist::Secondary, max_players: 4, tick_hz: 30, server_time_ms: 1_000 },
        ));
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 2, 2, 1, 0,
            &ReliableMsg::PlayerJoined { player_id: 1, role: Protagonist::Primary, name: "Owner".into() },
        ));
        // Spawn Car #5 at x=0 and Boat #10 at x=0.
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 3, 3, 1, 0,
            &ReliableMsg::VehicleSpawned {
                net_id: 5,
                owner_id: 1,
                tag: 1,
                model: 0xca5,
                kind: VehicleKind::Ground,
                pos: [0.0, 0.0, 3.0],
                heading: 0.0,
            },
        ));
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 4, 4, 1, 0,
            &ReliableMsg::VehicleSpawned {
                net_id: 10,
                owner_id: 1,
                tag: 2,
                model: 0xb0a7,
                kind: VehicleKind::Boat,
                pos: [0.0, 50.0, 1.0],
                heading: 0.0,
            },
        ));

        // Drive both far away to parked spots and send VehicleState with residual jitter/wave velocity.
        let t_recv = client.now_ms();
        let car_st = VehicleState {
            net_id: 5,
            owner_id: 1,
            seq: 1,
            time_ms: 5_000,
            pos: [500.0, 20.0, 3.0],
            vel: [0.25, 0.10, 0.0],
            rot: [0.02, -0.01, 1.5],
            flags: vflag::HANDBRAKE, // engine off, parked!
            steer_i8: 0,
            yaw_rate_mrad: 120,
        };
        let boat_st = VehicleState {
            net_id: 10,
            owner_id: 1,
            seq: 1,
            time_ms: 5_000,
            pos: [600.0, -300.0, 1.4],
            vel: [0.35, -0.20, 0.45], // wave bobbing!
            rot: [0.08, -0.05, 2.2],
            flags: 0, // engine off, idling on water!
            steer_i8: 0,
            yaw_rate_mrad: 180,
        };
        client.handle_datagram(&seal_unreliable(&key, 0, srv_run, 5, &UnreliableMsg::VehicleState(car_st)));
        client.handle_datagram(&seal_unreliable(&key, 0, srv_run, 6, &UnreliableMsg::VehicleState(boat_st)));

        // 250 ms later (coasting past newest sample): BOTH parked car and empty boat MUST hold exact
        // newest pose with zero drift/extrapolation!
        let slots = client.vehicle_slots(t_recv + 250);
        let s_car = slots.iter().find(|s| s.net_id == 5).unwrap();
        let s_boat = slots.iter().find(|s| s.net_id == 10).unwrap();
        assert_eq!(s_car.pos, [500.0, 20.0, 3.0], "parked car must not coast off its collision box");
        assert_eq!(s_car.vel, [0.0; 3]);
        assert_eq!(s_car.yaw_rate_mrad, 0);
        assert_eq!(s_boat.pos, [600.0, -300.0, 1.4], "empty boat must not extrapolate ocean wave bobbing");
        assert_eq!(s_boat.vel, [0.0; 3]);
        assert_eq!(s_boat.yaw_rate_mrad, 0);

        // Ownership hands over (#1 -> #3) clearing track: slots MUST retain live pose [500, 20, 3],
        // NEVER snapping back to initial spawn coords [0, 0, 3]!
        client.handle_datagram(&seal_srv_rel(
            &key, srv_run, 7, 5, 1, 0,
            &ReliableMsg::VehicleOwnerChanged { net_id: 5, new_owner_id: 3 },
        ));
        let t_handoff = client.vehicles[&5].owner_changed_ms.expect("handoff timestamps settle grace");
        let slots_after = client.vehicle_slots(t_handoff + 10);
        let s_car_after = slots_after.iter().find(|s| s.net_id == 5).unwrap();
        assert_eq!(s_car_after.pos, [500.0, 20.0, 3.0], "handoff must never revert to registration spawn pos");
        assert_eq!(s_car_after.rot, [0.02, -0.01, 1.5], "handoff must preserve full 3D rotation");

        // Post-handoff non-owner VehicleDamage event inside 2 s grace MUST be suppressed client-side!
        let pending_before = client.reliable.pending_len();
        // SAFETY: sole test producer.
        unsafe {
            assert!(client.ipc.game_to_client().push(IpcEvent::vehicle_damage(
                false, 5, 350, 350, 1000, 350, 0x01, 0, 0, 0, 0, 0, 1
            )));
        }
        client.pump_game_outbound(t_handoff + 200);
        assert_eq!(client.reliable.pending_len(), pending_before, "post-handoff guest damage bounce must be suppressed");

        // After 2,000 ms settle grace, genuine guest visual damage passes through cleanly.
        // SAFETY: sole test producer.
        unsafe {
            assert!(client.ipc.game_to_client().push(IpcEvent::vehicle_damage(
                false, 5, 1000, 1000, 1000, 1000, 0x01, 0, 0, 0, 0, 0, 1
            )));
        }
        client.pump_game_outbound(t_handoff + GUEST_DAMAGE_HANDOFF_GRACE_MS + 100);
        assert!(client.reliable.pending_len() > pending_before, "post-grace guest visual hit must forward");

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

