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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use coop_proto::{
    DEFAULT_TICK_HZ, GlobalPopEntry, Impact, Key, LeaveReason, MAX_IMPACT_DAMAGE, MAX_PLAYERS, ManifestAssembler, ManifestIngest, Packet, PlayerState,
    PopPedKind, PopPedState, PopProfile, PopTelemetrySummary, PopVehKind, PopVehState, Protagonist, RefuseReason, ReliableChannel,
    ReliableMsg, ReplayGuard, UnreliableMsg, VERSION, VehicleDamageState, VehicleKind, activity, assign_role, encode_reliable_payload,
    new_run, open_packet, pflag, pop_despawn_chunks, pop_despawn_reason, pop_ped_batches, pop_pflag, pop_veh_batches, seal_reliable,
    seal_unreliable,
};

use crate::activities::{
    ActivityCommand, ActivityEffect, ActivityEngine, ActivitySnapshot, ActivityTemplate, ArrivalMode, Checkpoint, CheckpointRunConfig,
    HoldoutConfig, ReviveKind as ActReviveKind, WantedEscapeConfig,
};
use crate::clock::AuthoritativeClock;
use crate::combat::{ImpactGate, ImpactVerdict, MAX_EXPLOSIONS_PER_SEC, RateWindow};
use crate::global_pop::GlobalPopDirectory;
use crate::persistence::{self, PersistedSessionState};
use crate::revive::{ReviveBook, ReviveInput, ReviveUpdate};
use crate::story::StoryCoordinator;
use crate::vehicles::{PlayerAt, Registered, RegistryEvent, VehicleEntry, VehicleRegistry};
use crate::wanted::WantedBook;
use crate::zones::{
    CellId, MigrationReason, POOL_PCT_UNKNOWN, PlayerZoneInput, PopulationProfile, WorldEntityId, WorldEntityKind, WorldEntitySpec, WorldWireOp,
    ZoneAuthority, ZoneEvent, ZoneHealthStats,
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
/// World entity stale timeout for legacy profiles (`Light`/`Medium`/`Heavy`) and pending metadata (ms).
pub const POP_ENTITY_STALE_MS: u64 = 4_500;
/// Full-profile dead-owner safety lease (ms); steady-state liveness is driven by explicit despawns
/// and fragmented 2 s `PopPresenceManifest`s so rotation turns never cause disappearances.
pub const POP_ORPHAN_LEASE_MS: u64 = 20_000;
/// Periodic keyframe interval carrying full `model_hash` on unreliable batches for legacy
/// profiles (`Light`/`Medium`/`Heavy`) (ms). Kept at `750 ms` (6 recovery chances inside
/// the `4_500 ms` client staleness window; `+96 B/s` max at full `Medium` capacity).
pub const POP_KEYFRAME_MS: u64 = 750;
/// Periodic keyframe interval under `PopProfile::Full` (ms).
pub const POP_FULL_KEYFRAME_MS: u64 = 2_000;
/// Maximum cosmetic `VehicleAppearance { is_pop: true }` chunks admitted per 100 ms per peer.
const COSMETIC_CHUNKS_PER_100MS: u8 = 2;
/// Maximum `ReliableChannel::pending_len()` before pausing cosmetic admissions (keeps >= 16/32 slots free for control!).
const COSMETIC_RELIABLE_PENDING_CEILING: usize = 16;
/// Maximum queued cosmetic chunks per peer before dropping oldest cosmetic chunk.
const MAX_COSMETIC_QUEUE: usize = 512;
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

const MAX_RETIRED_RUNS: usize = 256;

#[derive(Default)]
struct RetiredRuns {
    by_addr: HashSet<(SocketAddr, u32)>,
    by_player: HashSet<(IpAddr, String, u32)>,
    order: VecDeque<(SocketAddr, String, u32)>,
    /// Runs evicted before the peer ever ACKed `Welcome`. They stay retryable until the
    /// player handshakes a different run, at which point they are permanently retired.
    unacked_evicted: HashMap<(IpAddr, String), Vec<(SocketAddr, u32)>>,
}

impl RetiredRuns {
    fn key_name(name: &str) -> String {
        name.to_ascii_lowercase()
    }

    fn retire(&mut self, addr: SocketAddr, name: &str, run: u32) {
        let lower = Self::key_name(name);
        if let Some(list) = self.unacked_evicted.get_mut(&(addr.ip(), lower.clone())) {
            list.retain(|&(_, r)| r != run);
        }
        let inserted_addr = self.by_addr.insert((addr, run));
        let inserted_player = self.by_player.insert((addr.ip(), lower.clone(), run));
        if inserted_addr || inserted_player {
            self.order.push_back((addr, lower, run));
            while self.order.len() > MAX_RETIRED_RUNS {
                if let Some((old_addr, old_name, old_run)) = self.order.pop_front() {
                    self.by_addr.remove(&(old_addr, old_run));
                    self.by_player.remove(&(old_addr.ip(), old_name, old_run));
                }
            }
        }
    }

    fn record_unacked_eviction(&mut self, addr: SocketAddr, name: &str, run: u32) {
        let key = (addr.ip(), Self::key_name(name));
        if self.unacked_evicted.len() >= 64 && !self.unacked_evicted.contains_key(&key) {
            self.unacked_evicted.clear();
        }
        let list = self.unacked_evicted.entry(key).or_default();
        if !list.iter().any(|&(_, r)| r == run) {
            if list.len() >= 8 {
                list.remove(0);
            }
            list.push((addr, run));
        }
    }

    fn supersede_unacked(&mut self, addr: SocketAddr, name: &str, active_run: u32) {
        let key = (addr.ip(), Self::key_name(name));
        let Some(old_runs) = self.unacked_evicted.remove(&key) else {
            return;
        };
        let mut keep = Vec::new();
        for (old_addr, old_run) in old_runs {
            if old_run == active_run {
                keep.push((old_addr, old_run));
            } else {
                self.retire(old_addr, name, old_run);
            }
        }
        if !keep.is_empty() {
            self.unacked_evicted.insert(key, keep);
        }
    }

    fn is_retired(&self, addr: SocketAddr, name: &str, run: u32) -> bool {
        self.by_addr.contains(&(addr, run))
            || self.by_player.contains(&(addr.ip(), Self::key_name(name), run))
    }
}

#[derive(Debug, Default)]
struct AppearanceCache {
    /// Last complete sorted outfit chunks (`0..chunk_count`).
    complete: Vec<ReliableMsg>,
    /// In-flight partial sorted chunks of a newer outfit (`len < chunk_count`).
    pending: Vec<ReliableMsg>,
    /// Active `(model_key, outfit_hash, chunk_count)` set currently being tracked.
    active_key: Option<(u64, u32, u8)>,
    /// Strict lower bound from prior completed or superseded generations in the peer's current run.
    floor_rel_seq: Option<u32>,
    /// Minimum `rel_seq` accepted into the active generation.
    active_min_rel_seq: Option<u32>,
    /// Maximum `rel_seq` accepted into the active generation.
    active_max_rel_seq: Option<u32>,
}

impl AppearanceCache {
    fn ingest(&mut self, rel_seq: Option<u32>, msg: ReliableMsg) -> bool {
        let ReliableMsg::Appearance { model_key, outfit_hash, chunk_idx, chunk_count, .. } = &msg else {
            return false;
        };
        if *chunk_count == 0 || *chunk_count > 16 || *chunk_idx >= *chunk_count {
            return false;
        }
        let key = (*model_key, *outfit_hash, *chunk_count);
        let idx = *chunk_idx;
        let count = usize::from(*chunk_count);

        if let (Some(seq), Some(floor)) = (rel_seq, self.floor_rel_seq)
            && !coop_proto::reliable::seq_gt(seq, floor)
        {
            return false;
        }

        if self.active_key == Some(key) {
            if self.pending.is_empty() && !self.complete.is_empty() {
                if let (Some(seq), Some(max_s)) = (rel_seq, self.active_max_rel_seq) {
                    if !coop_proto::reliable::seq_gt(seq, max_s) {
                        return false;
                    }
                    // A strictly newer transmission of the same key (e.g. A -> B -> A):
                    // raise the floor above the prior completed generation so delayed B cannot clobber it.
                    self.floor_rel_seq = Some(max_s);
                    self.active_min_rel_seq = Some(seq);
                    self.active_max_rel_seq = Some(seq);
                    if count == 1 {
                        self.complete.clear();
                        self.complete.push(msg);
                    } else {
                        self.pending.push(msg);
                    }
                } else {
                    upsert_appearance_chunk(&mut self.complete, idx, msg);
                }
                return true;
            }

            let dup_idx = self.pending.iter().any(|m| {
                matches!(m, ReliableMsg::Appearance { chunk_idx: i, .. } if *i == idx)
            });
            if dup_idx
                && let (Some(seq), Some(max_s)) = (rel_seq, self.active_max_rel_seq)
            {
                if !coop_proto::reliable::seq_gt(seq, max_s) {
                    return false;
                }
                self.floor_rel_seq = Some(max_s);
                self.active_min_rel_seq = Some(seq);
                self.active_max_rel_seq = Some(seq);
                self.pending.clear();
                self.pending.push(msg);
                if count == 1 {
                    self.complete = std::mem::take(&mut self.pending);
                }
                return true;
            }

            if let Some(seq) = rel_seq {
                self.active_min_rel_seq = Some(match self.active_min_rel_seq {
                    Some(prev) if coop_proto::reliable::seq_gt(seq, prev) => prev,
                    _ => seq,
                });
                self.active_max_rel_seq = Some(match self.active_max_rel_seq {
                    Some(prev) if coop_proto::reliable::seq_gt(prev, seq) => prev,
                    _ => seq,
                });
            }
            upsert_appearance_chunk(&mut self.pending, idx, msg);
            if self.pending.len() == count {
                self.complete = std::mem::take(&mut self.pending);
            }
            return true;
        }

        if let (Some(seq), Some(min_seq)) = (rel_seq, self.active_min_rel_seq)
            && !coop_proto::reliable::seq_gt(seq, min_seq)
        {
            return false;
        }

        if let Some(prev_max) = self.active_max_rel_seq {
            self.floor_rel_seq = Some(match self.floor_rel_seq {
                Some(f) if coop_proto::reliable::seq_gt(f, prev_max) => f,
                _ => prev_max,
            });
        }
        self.active_key = Some(key);
        self.active_min_rel_seq = rel_seq;
        self.active_max_rel_seq = rel_seq;
        self.pending.clear();
        self.pending.push(msg);
        if count == 1 {
            self.complete = std::mem::take(&mut self.pending);
        }
        true
    }

    fn clear_rel_seq(&mut self) {
        self.floor_rel_seq = None;
        self.active_min_rel_seq = None;
        self.active_max_rel_seq = None;
    }

    fn replay_chunks(&self) -> Vec<ReliableMsg> {
        let mut out = Vec::with_capacity(self.complete.len() + self.pending.len());
        out.extend(self.complete.iter().cloned());
        out.extend(self.pending.iter().cloned());
        out
    }
}

fn upsert_appearance_chunk(chunks: &mut Vec<ReliableMsg>, chunk_idx: u8, msg: ReliableMsg) {
    chunks.retain(|m| !matches!(m, ReliableMsg::Appearance { chunk_idx: idx, .. } if *idx == chunk_idx));
    chunks.push(msg);
    chunks.sort_by_key(|m| match m {
        ReliableMsg::Appearance { chunk_idx, .. } => *chunk_idx,
        _ => u8::MAX,
    });
}

fn upsert_veh_look_chunk(chunks: &mut Vec<ReliableMsg>, chunk_idx: u8, msg: ReliableMsg) {
    chunks.retain(|m| !matches!(m, ReliableMsg::VehicleAppearance { chunk_idx: i, .. } if *i == chunk_idx));
    chunks.push(msg);
    chunks.sort_by_key(|m| match m {
        ReliableMsg::VehicleAppearance { chunk_idx, .. } => *chunk_idx,
        _ => u8::MAX,
    });
}

#[derive(Debug, Default)]
struct VehLookCache {
    /// Last complete sorted vehicle look chunks (`0..chunk_count`).
    complete: Vec<ReliableMsg>,
    /// In-flight partial sorted chunks of a newer vehicle look (`len < chunk_count`).
    pending: Vec<ReliableMsg>,
    active_key: Option<(u8, u32, u8)>,
    /// `(sender_id, sender_run)` owning the current `rel_seq` ordering window.
    source: Option<(u8, u32)>,
    floor_rel_seq: Option<u32>,
    active_min_rel_seq: Option<u32>,
    active_max_rel_seq: Option<u32>,
    updated_ms: u64,
}

impl VehLookCache {
    fn ingest(
        &mut self,
        sender_id: u8,
        sender_run: u32,
        rel_seq: Option<u32>,
        now_ms: u64,
        msg: ReliableMsg,
    ) -> bool {
        let ReliableMsg::VehicleAppearance { mode, look_hash, chunk_idx, chunk_count, .. } = &msg else {
            return false;
        };
        if *chunk_count == 0 || *chunk_count > 4 || *chunk_idx >= *chunk_count {
            return false;
        }
        let key = (*mode, *look_hash, *chunk_count);
        let idx = *chunk_idx;
        let count = usize::from(*chunk_count);

        if self.source != Some((sender_id, sender_run)) {
            self.source = Some((sender_id, sender_run));
            self.floor_rel_seq = None;
            self.active_min_rel_seq = None;
            self.active_max_rel_seq = None;
        }

        if let (Some(seq), Some(floor)) = (rel_seq, self.floor_rel_seq)
            && !coop_proto::reliable::seq_gt(seq, floor)
        {
            return false;
        }

        if self.active_key == Some(key) {
            if self.pending.is_empty() && !self.complete.is_empty() {
                if let (Some(seq), Some(max_s)) = (rel_seq, self.active_max_rel_seq) {
                    if !coop_proto::reliable::seq_gt(seq, max_s) {
                        return false;
                    }
                    self.floor_rel_seq = Some(max_s);
                    self.active_min_rel_seq = Some(seq);
                    self.active_max_rel_seq = Some(seq);
                    if count == 1 {
                        self.complete.clear();
                        self.complete.push(msg);
                    } else {
                        self.pending.push(msg);
                    }
                } else {
                    upsert_veh_look_chunk(&mut self.complete, idx, msg);
                }
                self.updated_ms = now_ms;
                return true;
            }

            let dup_idx = self.pending.iter().any(|m| {
                matches!(m, ReliableMsg::VehicleAppearance { chunk_idx: i, .. } if *i == idx)
            });
            if dup_idx
                && let (Some(seq), Some(max_s)) = (rel_seq, self.active_max_rel_seq)
            {
                if !coop_proto::reliable::seq_gt(seq, max_s) {
                    return false;
                }
                self.floor_rel_seq = Some(max_s);
                self.active_min_rel_seq = Some(seq);
                self.active_max_rel_seq = Some(seq);
                self.pending.clear();
                self.pending.push(msg);
                if count == 1 {
                    self.complete = std::mem::take(&mut self.pending);
                }
                self.updated_ms = now_ms;
                return true;
            }

            if let Some(seq) = rel_seq {
                self.active_min_rel_seq = Some(match self.active_min_rel_seq {
                    Some(prev) if coop_proto::reliable::seq_gt(seq, prev) => prev,
                    _ => seq,
                });
                self.active_max_rel_seq = Some(match self.active_max_rel_seq {
                    Some(prev) if coop_proto::reliable::seq_gt(prev, seq) => prev,
                    _ => seq,
                });
            }
            upsert_veh_look_chunk(&mut self.pending, idx, msg);
            if self.pending.len() == count {
                self.complete = std::mem::take(&mut self.pending);
            }
            self.updated_ms = now_ms;
            return true;
        }

        if let (Some(seq), Some(min_seq)) = (rel_seq, self.active_min_rel_seq)
            && !coop_proto::reliable::seq_gt(seq, min_seq)
        {
            return false;
        }

        if let Some(prev_max) = self.active_max_rel_seq {
            self.floor_rel_seq = Some(match self.floor_rel_seq {
                Some(f) if coop_proto::reliable::seq_gt(f, prev_max) => f,
                _ => prev_max,
            });
        }
        self.active_key = Some(key);
        self.active_min_rel_seq = rel_seq;
        self.active_max_rel_seq = rel_seq;
        self.pending.clear();
        self.pending.push(msg);
        if count == 1 {
            self.complete = std::mem::take(&mut self.pending);
        }
        self.updated_ms = now_ms;
        true
    }

    fn replay_chunks(&self) -> Vec<ReliableMsg> {
        let mut out = Vec::with_capacity(self.complete.len() + self.pending.len());
        out.extend(self.complete.iter().cloned());
        out.extend(self.pending.iter().cloned());
        out
    }

    fn rebase_for_canon(self, canon_id: WorldEntityId) -> Option<Self> {
        let rebase = |chunks: Vec<ReliableMsg>| -> Vec<ReliableMsg> {
            chunks
                .into_iter()
                .filter_map(|ch| match ch {
                    ReliableMsg::VehicleAppearance { mode, look_hash, chunk_idx, chunk_count, recipes, .. } => {
                        Some(ReliableMsg::VehicleAppearance {
                            is_pop: true,
                            net_id: u32::from(canon_id as u16),
                            mode,
                            look_hash,
                            chunk_idx,
                            chunk_count,
                            recipes,
                        })
                    }
                    _ => None,
                })
                .collect()
        };
        let complete = rebase(self.complete);
        let pending = rebase(self.pending);
        if complete.is_empty() && pending.is_empty() {
            return None;
        }
        Some(Self {
            complete,
            pending,
            active_key: self.active_key,
            source: self.source,
            floor_rel_seq: self.floor_rel_seq,
            active_min_rel_seq: self.active_min_rel_seq,
            active_max_rel_seq: self.active_max_rel_seq,
            updated_ms: self.updated_ms,
        })
    }
}

struct Peer {
    run: u32,
    welcome_acked: bool,
    id: u8,
    addr: SocketAddr,
    name: String,
    role: Protagonist,
    reliable: ReliableChannel,
    last_heard_ms: u64,
    latest_appearance: AppearanceCache,
    latest_waypoint: Option<(bool, f32, f32, f32)>,
    latest_state: Option<PlayerState>,
    last_state_ms: u64,
    latest_anim: Option<coop_proto::anim::AnimWireSnapshot>,
    last_anim_ms: u64,
    cutscene_since_ms: Option<u64>,
    ped_pool_pct: u8,
    veh_pool_pct: u8,
    alloc_frag_pct: u8,
    fps_ok: bool,
    script_veh_used: u16,
    script_veh_cap: u16,
    pending_veh_used: u16,
    ped_pool_used: u16,
    sim_owner: bool,
    last_zone: Option<(i16, i16, u8, PopProfile, bool, u32)>,
    /// Token-bucket paced cosmetic reliable lane (`VehicleAppearance { is_pop: true }`), kept
    /// separate from the unthrottled control lane so 64+ vehicle bursts never saturate `ack_bits`.
    cosmetic_reliable: VecDeque<(u8, Vec<u8>)>,
    cosmetic_last_refill_ms: u64,
    cosmetic_tokens: u8,
    /// Fragmented `PopPresenceManifest` assemblers (peds and vehicles) when this peer is an owner.
    ped_manifest_asm: ManifestAssembler,
    veh_manifest_asm: ManifestAssembler,
    uses_manifests: bool,
    /// Latest periodic 6-stage population funnel telemetry reported by this peer.
    last_pop_telemetry: Option<PopTelemetrySummary>,
    /// Highest authenticated packet number accepted from this peer in `run`.
    last_pkt_num: Option<u32>,
    /// Highest client packet number accepted for `PlayerState` in this run.
    last_player_state_pkt: Option<u32>,
    /// `(highest_rel_seq, pkt_num_at_first_seen)` in this run: detects delayed or retransmitted
    /// reliable messages whose `rel_seq` predates a newer already-received reliable message.
    max_rel_seq_pkt: Option<(u32, u32)>,
    /// `(vehicle_net_id, effective_pkt)` of the latest reliable driver/seat grant, guarding
    /// occupancy against delayed pre-board `PlayerState` without dropping in-flight movement.
    seat_grant_pkt: Option<(u32, u32)>,
    /// Highest client packet number seen per owner-local population ID in this run
    /// (covers both `Pop*Batch` updates and `PopDespawn` tombstones).
    pop_ped_pkt: HashMap<u16, (u32, u64)>,
    pop_veh_pkt: HashMap<u16, (u32, u64)>,
    /// Highest reliable `PopDespawn` `rel_seq` seen per owner-local population vehicle ID
    /// (immune to outer `hdr.number` inflation on reliable retransmission).
    pop_veh_despawn_rel_seq: HashMap<u16, (u32, u64)>,
    /// Highest `rel_seq` accepted for `Waypoint` in this peer's run (prevents out-of-order rewinds).
    last_waypoint_rel_seq: Option<u32>,
    /// Highest `rel_seq` accepted for `ClientHealthReport` in this peer's run (prevents stale pool pressure rewinds).
    last_health_rel_seq: Option<u32>,
}

impl Peer {
    fn has_real_engine(&self) -> bool {
        has_real_engine_telemetry(self.ped_pool_pct, self.veh_pool_pct, self.script_veh_cap)
    }

    fn can_own_world(&self) -> bool {
        can_own_world_population(self.ped_pool_pct, self.veh_pool_pct, self.script_veh_cap, self.sim_owner)
    }
}

const MAX_PEER_POP_TOMBSTONES: usize = 2_048;

fn bounded_pop_insert(map: &mut HashMap<u16, (u32, u64)>, key: u16, val: (u32, u64)) {
    if map.len() >= MAX_PEER_POP_TOMBSTONES
        && !map.contains_key(&key)
        && let Some(oldest) = map.iter().min_by_key(|&(_, &(_, ms))| ms).map(|(&k, _)| k)
    {
        map.remove(&oldest);
    }
    map.insert(key, val);
}

impl Peer {
    fn observe_pkt(&mut self, pkt: u32) {
        if self.last_pkt_num.is_none_or(|prev| coop_proto::reliable::seq_gt(pkt, prev)) {
            self.last_pkt_num = Some(pkt);
        }
    }

    /// Returns an effective ordering packet number for an accepted reliable message:
    /// if `rel_seq` is older than a newer reliable message already received at `max_pkt`,
    /// it was delayed or retransmitted and must be bounded strictly before `max_pkt`.
    fn observe_reliable_pkt(&mut self, rel_seq: u32, pkt: u32) -> u32 {
        match self.max_rel_seq_pkt {
            Some((max_rseq, max_pkt)) => {
                if coop_proto::reliable::seq_gt(rel_seq, max_rseq) {
                    self.max_rel_seq_pkt = Some((rel_seq, pkt));
                    pkt
                } else {
                    max_pkt.wrapping_sub(1)
                }
            }
            None => {
                self.max_rel_seq_pkt = Some((rel_seq, pkt));
                pkt
            }
        }
    }

    fn accept_player_state_pkt(&mut self, pkt_num: Option<u32>) -> bool {
        let Some(pkt) = pkt_num else { return true };
        if let Some(prev) = self.last_player_state_pkt
            && !coop_proto::reliable::seq_gt(pkt, prev)
        {
            return false;
        }
        self.last_player_state_pkt = Some(pkt);
        true
    }

    fn seat_grant_blocks_eviction(&mut self, pkt_num: Option<u32>, seat: Option<(u32, i8)>) -> bool {
        let (Some(pkt), Some((grant_net_id, grant_pkt))) = (pkt_num, self.seat_grant_pkt) else {
            return false;
        };
        if coop_proto::reliable::seq_gt(pkt, grant_pkt) {
            self.seat_grant_pkt = None;
            return false;
        }
        seat.is_none_or(|(vid, _)| vid != grant_net_id)
    }

    fn accept_pop_pkt(&mut self, is_veh: bool, local_id: u16, pkt_num: Option<u32>, now_ms: u64) -> bool {
        let Some(pkt) = pkt_num else { return true };
        let map = if is_veh { &mut self.pop_veh_pkt } else { &mut self.pop_ped_pkt };
        if let Some(&(prev, _)) = map.get(&local_id)
            && !coop_proto::reliable::seq_gt(pkt, prev)
        {
            return false;
        }
        bounded_pop_insert(map, local_id, (pkt, now_ms));
        true
    }

    /// Returns `true` if `PopDespawn` is at least as new as the latest packet seen for
    /// `local_id` and records the despawn packet number to block delayed pre-despawn batches.
    fn accept_pop_despawn_pkt(&mut self, is_veh: bool, local_id: u16, pkt_num: Option<u32>, now_ms: u64) -> bool {
        let Some(pkt) = pkt_num else { return true };
        let map = if is_veh { &mut self.pop_veh_pkt } else { &mut self.pop_ped_pkt };
        if let Some(&(prev, _)) = map.get(&local_id)
            && coop_proto::reliable::seq_gt(prev, pkt)
        {
            return false;
        }
        bounded_pop_insert(map, local_id, (pkt, now_ms));
        true
    }

    fn record_pop_veh_despawn_rel(&mut self, local_id: u16, rel_seq: Option<u32>, now_ms: u64) {
        let Some(rseq) = rel_seq else { return };
        if let Some(&(prev, _)) = self.pop_veh_despawn_rel_seq.get(&local_id)
            && !coop_proto::reliable::seq_gt(rseq, prev)
        {
            return;
        }
        bounded_pop_insert(&mut self.pop_veh_despawn_rel_seq, local_id, (rseq, now_ms));
    }

    fn is_stale_pop_veh_meta(&self, local_id: u16, pkt_num: Option<u32>, rel_seq: Option<u32>, has_live_canon: bool) -> bool {
        if let (Some(rseq), Some(&(despawn_rseq, _))) = (rel_seq, self.pop_veh_despawn_rel_seq.get(&local_id))
            && !coop_proto::reliable::seq_gt(rseq, despawn_rseq)
        {
            return true;
        }
        if !has_live_canon
            && let (Some(pkt), Some(&(prev_pkt, _))) = (pkt_num, self.pop_veh_pkt.get(&local_id))
            && !coop_proto::reliable::seq_gt(pkt, prev_pkt)
        {
            return true;
        }
        false
    }
}

fn proto_to_zone_profile(p: PopProfile) -> PopulationProfile {
    match p {
        PopProfile::Off => PopulationProfile::Off,
        PopProfile::Light => PopulationProfile::Light,
        PopProfile::Medium => PopulationProfile::Medium,
        PopProfile::Heavy => PopulationProfile::Heavy,
        PopProfile::Full => PopulationProfile::Full,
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

/// Returns `true` when `ClientHealthReport` telemetry proves a live game engine is attached
/// (positive script-vehicle ceiling or known ped and vehicle pool percentages rather than
/// `POOL_PCT_UNKNOWN`).
pub fn has_real_engine_telemetry(ped_pool_pct: u8, veh_pool_pct: u8, script_veh_cap: u16) -> bool {
    script_veh_cap > 0 || (ped_pool_pct != POOL_PCT_UNKNOWN && veh_pool_pct != POOL_PCT_UNKNOWN)
}

/// Explicit, name-independent eligibility to own shared-zone world population:
/// either a live game engine reporting real pool/script telemetry, or a peer that explicitly
/// claimed `ACTION_CLAIM_SIM_OWNER` (launcher "Simulate Open World", `qa-peer mirror-host`,
/// or `qa-peer full-pop`). Headless non-population bots never steal authority from real games.
pub fn can_own_world_population(
    ped_pool_pct: u8,
    veh_pool_pct: u8,
    script_veh_cap: u16,
    sim_owner: bool,
) -> bool {
    sim_owner || has_real_engine_telemetry(ped_pool_pct, veh_pool_pct, script_veh_cap)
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

/// Upper bound of QA `pop_map` lines per server run.
const QA_ID_MAP_LINES: u32 = 4_096;

/// Diagnostic counters tracking server-side identity, parent-link, and authority hygiene.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ServerDiag {
    pub invalid_shared_parent_rejected: u64,
    pub reciprocal_occupant_detaches: u64,
    pub pop_reorder_drops: u64,
    pub identity_resets: u64,
    pub wanted_priority_flips: u64,
    pub guest_mech_hp_ignored: u64,
    pub pop_shared_veh_dedup_drops: u64,
    pub stale_reliable_drops: u64,
}

fn veh_dedup_radius_m(kind: VehicleKind) -> f32 {
    if kind == VehicleKind::Boat { 6.0 } else { 4.0 }
}

fn pos_dist_3d(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

pub struct Server<D = UdpSocket> {
    socket: D,
    key: Key,
    run: u32,
    pkt_num: u32,
    max_players: u8,
    started: Instant,
    server_tick: u32,
    clock: AuthoritativeClock,
    last_world_broadcast_ms: u64,
    replay: ReplayGuard,
    retired_runs: RetiredRuns,
    last_welcome_ms: Option<u64>,
    peers: HashMap<u8, Peer>,
    addr_to_id: HashMap<SocketAddr, u8>,
    logger: Logger,
    /// QA only (`LARP_COOP_QA_ID_MAP=1`): remaining `pop_map` lines that record which owner-local
    /// identity became which canonical id, so a capture can follow one life end to end. Bounded.
    qa_id_map_left: u32,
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
    global_pop: GlobalPopDirectory,
    last_zone_tick_ms: u64,
    last_pop_sync_ms: u64,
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
    /// Latest reliable appearance chunks for live shared vehicles (`net_id` -> cache).
    shared_veh_looks: HashMap<u32, VehLookCache>,
    /// Latest reliable appearance chunks for live OneSync world vehicles (canonical `WorldEntityId` -> cache).
    pop_veh_looks: HashMap<WorldEntityId, VehLookCache>,
    /// Pending world-vehicle appearance chunks received before `PopVehBatch` assigned a canonical id.
    pop_veh_looks_pending: HashMap<(u8, u16), VehLookCache>,
    /// Latest mechanical & visual damage snapshots for live shared vehicles (`net_id` -> damage).
    shared_veh_damage: HashMap<u32, VehicleDamageState>,
    /// Highest accepted owner `rel_seq` per shared vehicle (`net_id -> (owner_id, owner_run, rel_seq)`),
    /// rejecting delayed/retransmitted reliable `VehicleDamage` frames from rewinding fatal damage.
    shared_veh_damage_rel_seq: HashMap<u32, (u8, u32, u32)>,
    /// Latest mechanical & visual damage snapshots for live OneSync world vehicles (canonical id -> damage).
    pop_veh_damage: HashMap<WorldEntityId, VehicleDamageState>,
    /// Pending world-vehicle damage received before `PopVehBatch` assigned a canonical id (`(damage, updated_ms)`).
    pop_veh_damage_pending: HashMap<(u8, u16), (VehicleDamageState, u64)>,
    activities: ActivityEngine,
    activity_waypoint: [f32; 3],
    last_activity_broadcast_ms: u64,
    story: StoryCoordinator,
    health: ZoneHealthStats,
    /// Sticky authority peer promoted by an active wanted chase so clearing stars does
    /// not force an immediate double handover back to Primary.
    wanted_sticky_host: Option<u8>,
    state_file: Option<std::path::PathBuf>,
    diag: ServerDiag,
}

/// Maximum residence age (ms) of a cached `PlayerState` before finite transient
/// action flags (`JUMPING`, `MELEE`, `VAULTING`, reload/melee-action tasks) are
/// cleared prior to initial-snapshot replay on join/reconnect.
pub const SNAPSHOT_TRANSIENT_EXPIRY_MS: u64 = 550;

/// Sanitizes a server-cached `PlayerState` before replaying it in `send_initial_snapshot`:
/// strips expired finite transient impulses when the sender is unpaused and silent past
/// [`SNAPSHOT_TRANSIENT_EXPIRY_MS`], while preserving all sustained postures, clipsets,
/// scenarios, vehicle occupancy, and paused states intact (100% Wire v26 compatible).
pub fn sanitize_cached_player_state_for_snapshot(mut st: PlayerState, age_ms: u64) -> PlayerState {
    if !st.anim.is_empty() {
        if !st.anim.is_well_formed() || (!st.has(pflag::PAUSED) && !st.anim.is_paused() && age_ms > 5_000) {
            st.anim = coop_proto::anim::AnimWireSnapshot::default();
        } else if st.has(pflag::PAUSED) && !st.anim.is_paused() {
            st.anim = st.anim.freeze_for_pause().aged_for_initial_snapshot(0);
        } else {
            st.anim = st.anim.aged_for_initial_snapshot(age_ms);
        }
    }
    if st.has(pflag::PAUSED) || age_ms <= SNAPSHOT_TRANSIENT_EXPIRY_MS {
        return st;
    }
    let was_melee_only_hash = st.has(pflag::MELEE) && !st.has(pflag::SCENARIO) && (st.move_sub & coop_proto::mflag::CLIPSET == 0);
    st.flags &= !(pflag::JUMPING | pflag::MELEE);
    if was_melee_only_hash {
        st.scenario_hash = 0;
    }
    st.move_sub &= !coop_proto::mflag::VAULTING;
    if !st.tasks.is_empty() {
        let filtered = coop_proto::TaskSig::from_ids(
            st.tasks
                .as_slice()
                .iter()
                .copied()
                .filter(|&id| id != coop_proto::anim::TASK_RELOAD_ID && id != coop_proto::anim::TASK_MELEE_ACTION_ID),
        );
        st.tasks = filtered;
    }
    st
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
        Self::with_transport(cfg, socket, local)
    }
}

impl<D: coop_proto::transport::Datagram> Server<D> {
    pub fn with_transport(cfg: &ServerConfig, socket: D, local: SocketAddr) -> Result<Self> {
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
            retired_runs: RetiredRuns::default(),
            last_welcome_ms: None,
            peers: HashMap::new(),
            addr_to_id: HashMap::new(),
            logger,
            qa_id_map_left: if matches!(std::env::var("LARP_COOP_QA_ID_MAP").as_deref(), Ok("1")) { QA_ID_MAP_LINES } else { 0 },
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
            global_pop: GlobalPopDirectory::new(1),
            last_zone_tick_ms: 0,
            last_pop_sync_ms: 0,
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
            shared_veh_damage_rel_seq: HashMap::new(),
            pop_veh_damage: HashMap::new(),
            pop_veh_damage_pending: HashMap::new(),
            activities: ActivityEngine::default(),
            activity_waypoint: [0.0; 3],
            last_activity_broadcast_ms: 0,
            story: StoryCoordinator::new(new_run()),
            health: ZoneHealthStats::default(),
            wanted_sticky_host: None,
            state_file: None,
            diag: ServerDiag::default(),
        })
    }

    /// Attaches an optional atomic BLAKE3-verified session metadata file, restoring
    /// persisted world defaults and activity best times if present.
    /// Returns `Ok(true)` when recovered from `.bak` backup, `Ok(false)` otherwise.
    pub fn attach_state_file(&mut self, path: std::path::PathBuf) -> Result<bool> {
        let mut from_backup = false;
        if let Some((loaded, used_bak)) = persistence::load_verified(&path)
            .with_context(|| format!("loading verified server state {}", path.display()))?
        {
            from_backup = used_bak;
            self.clock = AuthoritativeClock::new(
                loaded.clock_hour,
                loaded.clock_min,
                loaded.clock_scale,
                &loaded.weather,
            );
            self.friendly_fire = loaded.friendly_fire;
            self.activities.restore_best_times(loaded.best_times_ms);
            self.logger.log(&format!(
                "restored verified session state from {}{} (clock={:02}:{:02}, weather={}, ff={}, best_times={})",
                path.display(),
                if used_bak { " [.bak fallback]" } else { "" },
                loaded.clock_hour,
                loaded.clock_min,
                loaded.weather,
                loaded.friendly_fire,
                self.activities.best_times().len(),
            ));
        }
        self.state_file = Some(path);
        Ok(from_backup)
    }

    fn save_persisted_state(&mut self) {
        let Some(ref path) = self.state_file else { return };
        let (clock_hour, clock_min) = self.clock.hour_min();
        let snap = self.clock.tick_snapshot(self.server_tick);
        let story = self.story.snapshot();
        let state = PersistedSessionState {
            clock_hour,
            clock_min,
            clock_scale: self.clock.scale(),
            weather: format!("0x{:08x}", snap.weather_hash),
            friendly_fire: self.friendly_fire,
            story_session_id: story.session_id,
            story_last_outcome: story.last_outcome as u8,
            story_last_mission_seq: story.last_outcome_mission_seq,
            story_last_attempt_seq: story.last_outcome_attempt_seq,
            best_times_ms: self.activities.best_times().clone(),
        };
        if let Err(e) = persistence::save_atomic(path, &state) {
            self.logger.log(&format!("warning: failed to persist session state to {}: {e}", path.display()));
        }
    }

    fn broadcast_reliable(&mut self, msg: &ReliableMsg) {
        self.broadcast_reliable_except(0, msg);
    }

    fn players_at(&self) -> Vec<PlayerAt> {
        self.peers.values().map(|p| PlayerAt { id: p.id, pos: p.latest_state.map(|s| s.pos) }).collect()
    }

    fn seat_of_peer(&self, id: u8) -> Option<(u32, i8)> {
        self.peers
            .get(&id)
            .and_then(|p| p.latest_state)
            .and_then(|st| (st.has(pflag::IN_VEHICLE) && st.vehicle_net_id != 0).then_some((st.vehicle_net_id, st.seat)))
    }

    fn latch_vehicle_owner_floor(&mut self, net_id: u32, owner_id: u8, min_pkt: Option<u32>) {
        let Some(peer) = self.peers.get(&owner_id) else {
            return;
        };
        let floor = match (peer.last_pkt_num, min_pkt) {
            (Some(a), Some(b)) => Some(if coop_proto::reliable::seq_gt(b, a) { b } else { a }),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(floor_pkt) = floor {
            self.vehicles.advance_owner_state_floor(net_id, owner_id, peer.run, floor_pkt);
        }
    }

    fn is_stale_seat_grant(&self, id: u8, net_id: u32, seat: i8, eff_pkt: Option<u32>) -> bool {
        let Some(pkt) = eff_pkt else {
            return false;
        };
        let older_than_state = self.peers.get(&id).is_some_and(|p| {
            p.last_player_state_pkt.is_some_and(|ps| !coop_proto::reliable::seq_gt(pkt, ps))
        });
        older_than_state && self.seat_of_peer(id) != Some((net_id, seat))
    }

    fn record_reliable_seat_grant(&mut self, id: u8, net_id: u32, eff_pkt: Option<u32>) {
        let Some(pkt) = eff_pkt else {
            return;
        };
        let newer_than_state = self.peers.get(&id).is_none_or(|p| {
            p.last_player_state_pkt.is_none_or(|ps| coop_proto::reliable::seq_gt(pkt, ps))
        });
        if newer_than_state {
            if let Some(peer) = self.peers.get_mut(&id) {
                peer.seat_grant_pkt = Some((net_id, pkt));
            }
        } else {
            let seat = self.seat_of_peer(id);
            self.vehicles.set_occupancy(id, seat);
        }
    }

    fn apply_registry_events(&mut self, events: Vec<RegistryEvent>) {
        let now_ms = self.now_ms();
        for ev in events {
            match ev {
                RegistryEvent::OwnerChanged { net_id, new_owner_id } => {
                    self.latch_vehicle_owner_floor(net_id, new_owner_id, None);
                    self.health.record_veh_owner_change(now_ms);
                    self.logger.log(&format!("vehicle #{net_id}: ownership -> player #{new_owner_id}"));
                    self.broadcast_reliable(&ReliableMsg::VehicleOwnerChanged { net_id, new_owner_id });
                }
                RegistryEvent::Despawned { net_id } => {
                    self.shared_veh_looks.remove(&net_id);
                    self.shared_veh_damage.remove(&net_id);
                    self.shared_veh_damage_rel_seq.remove(&net_id);
                    self.detach_shared_vehicle_occupants(net_id);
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

    fn queue_cosmetic_reliable(&mut self, peer_id: u8, msg: &ReliableMsg) {
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            if peer.cosmetic_reliable.len() >= MAX_COSMETIC_QUEUE {
                peer.cosmetic_reliable.pop_front();
            }
            peer.cosmetic_reliable.push_back((msg.kind(), encode_reliable_payload(msg)));
        }
    }

    fn broadcast_reliable_except(&mut self, except_id: u8, msg: &ReliableMsg) {
        let ids: Vec<u8> = self.peers.keys().copied().filter(|&id| id != except_id).collect();
        for id in ids {
            self.queue_reliable(id, msg);
        }
    }

    fn broadcast_pop_reliable(&mut self, owner_id: u8, canon_id: WorldEntityId, msg: &ReliableMsg) {
        let ids: Vec<u8> = self
            .peers
            .values()
            .filter(|p| p.id != owner_id && p.welcome_acked && self.zones.recipient_knows(p.id, canon_id))
            .map(|p| p.id)
            .collect();
        for id in ids {
            self.queue_reliable(id, msg);
        }
    }

    fn broadcast_pop_cosmetic(&mut self, owner_id: u8, canon_id: WorldEntityId, msg: &ReliableMsg) {
        let ids: Vec<u8> = self
            .peers
            .values()
            .filter(|p| p.id != owner_id && p.welcome_acked && self.zones.recipient_knows(p.id, canon_id))
            .map(|p| p.id)
            .collect();
        for id in ids {
            self.queue_cosmetic_reliable(id, msg);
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
        let now_ms = self.now_ms();
        self.handle_datagram_at(addr, raw, now_ms);
    }

    fn handle_datagram_at(&mut self, addr: SocketAddr, raw: &[u8], now_ms: u64) {
        let Ok((hdr, pkt)) = open_packet(&self.key, raw) else {
            return;
        };
        if !self.replay.take(&hdr) {
            return;
        }
        // A reconnect starts a new reliable sequence at 1 on the same socket.
        // Match the run before applying ACKs or deduplicating the new Hello.
        if let Packet::Reliable { rel_seq, msg: msg @ ReliableMsg::Hello { .. }, .. } = pkt {
            self.handle_hello(addr, hdr.run, Some(hdr.number), rel_seq, msg, now_ms);
            return;
        }
        let Some(&peer_id) = self.addr_to_id.get(&addr) else { return };
        let Some(peer) = self.peers.get_mut(&peer_id) else { return };
        if hdr.run != peer.run { return; }
        let first_welcome_ack = !peer.welcome_acked;
        peer.welcome_acked = true;
        peer.observe_pkt(hdr.number);
        if first_welcome_ack && !matches!(pkt, Packet::Reliable { msg: ReliableMsg::Goodbye { .. }, .. }) {
            self.replay_sanitized_peer_states_to(peer_id, addr, now_ms);
        }
        match pkt {
            Packet::Unreliable(msg) => self.handle_unreliable_pkt(addr, Some(hdr.number), msg, now_ms),
            Packet::Reliable { rel_seq, ack, ack_bits, msg } => {
                // Process ACKs if this address belongs to a known peer.
                let mut eff_pkt = hdr.number;
                if let Some(peer) = self.peers.get_mut(&peer_id) {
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
                    eff_pkt = peer.observe_reliable_pkt(rel_seq, hdr.number);
                }
                self.handle_reliable_pkt(addr, Some(hdr.number), Some(eff_pkt), Some(rel_seq), msg, now_ms);
            }
        }
    }

    #[cfg(test)]
    fn handle_unreliable(&mut self, addr: SocketAddr, msg: UnreliableMsg, now_ms: u64) {
        self.handle_unreliable_pkt(addr, None, msg, now_ms);
    }

    fn handle_unreliable_pkt(&mut self, addr: SocketAddr, pkt_num: Option<u32>, msg: UnreliableMsg, now_ms: u64) {
        let Some(&peer_id) = self.addr_to_id.get(&addr) else {
            return;
        };
        let Some(peer) = self.peers.get_mut(&peer_id) else {
            return;
        };
        peer.last_heard_ms = now_ms;
        peer.welcome_acked = true;
        let peer_run = peer.run;
        match msg {
            UnreliableMsg::PlayerState(mut st) => {
                st.player_id = peer_id;
                if !st.anim.is_well_formed() {
                    st.anim = coop_proto::anim::AnimWireSnapshot::default();
                } else if st.has(pflag::PAUSED) && !st.anim.is_empty() && !st.anim.is_paused() {
                    st.anim = st.anim.freeze_for_pause();
                }
                let mut peer_role = Protagonist::Any;
                let mut rearm_wanted_capable = false;
                if let Some(peer) = self.peers.get_mut(&peer_id) {
                    if !peer.accept_player_state_pkt(pkt_num) {
                        return;
                    }
                    peer_role = peer.role;
                    peer.latest_state = Some(st);
                    peer.last_state_ms = now_ms;
                    rearm_wanted_capable = peer.can_own_world();
                    if !st.anim.is_empty() {
                        peer.latest_anim = Some(st.anim);
                        peer.last_anim_ms = now_ms;
                    } else {
                        peer.latest_anim = None;
                        peer.last_anim_ms = 0;
                    }
                    if st.has(pflag::IN_CUTSCENE) {
                        peer.cutscene_since_ms.get_or_insert(now_ms);
                    } else {
                        peer.cutscene_since_ms = None;
                    }
                }
                if rearm_wanted_capable {
                    let _ = self.wanted.set_engine_capable(peer_id, true);
                }
                if let Some((story_state, entered_live)) = self.story.on_player_flags(peer_id, peer_role, st.flags, st.model_key) {
                    if entered_live && self.activities.snapshot().phase_code != 0 {
                        let act_fx = self.activities.on_command(peer_id, ActivityCommand::Cancel, now_ms);
                        self.apply_activity_effects(act_fx);
                    }
                    self.logger.log(&format!(
                        "story: phase={} session={} mission={} attempt={} rev={} (host #{})",
                        story_state.phase.name(),
                        story_state.session_id,
                        story_state.mission_seq,
                        story_state.attempt_seq,
                        story_state.revision,
                        story_state.host_id,
                    ));
                    self.broadcast_reliable(&ReliableMsg::StoryState(story_state));
                }
                let seat = (st.has(pflag::IN_VEHICLE) && st.vehicle_net_id != 0).then_some((st.vehicle_net_id, st.seat));
                let block_eviction = self
                    .peers
                    .get_mut(&peer_id)
                    .is_some_and(|p| p.seat_grant_blocks_eviction(pkt_num, seat));
                if !block_eviction {
                    self.vehicles.set_occupancy(peer_id, seat);
                }
                let act_fx = self.activities.on_player_pos(peer_id, st.pos, now_ms);
                self.apply_activity_effects(act_fx);
                let in_cutscene = st.has(pflag::IN_CUTSCENE);
                self.activities.on_player_cutscene(peer_id, in_cutscene);
                self.story.on_participant_cutscene(peer_id, in_cutscene);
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
                let accepted = match pkt_num {
                    Some(pkt) => self.vehicles.apply_state_pkt(peer_id, peer_run, pkt, &st, now_ms),
                    None => self.vehicles.apply_state(peer_id, &st, now_ms),
                };
                if !accepted {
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
                self.handle_pop_ped_batch_pkt(peer_id, pkt_num, &entities, now_ms);
            }
            UnreliableMsg::PopVehBatch { entities, .. } => {
                self.handle_pop_veh_batch_pkt(peer_id, pkt_num, &entities, now_ms);
            }
            UnreliableMsg::PopPresenceManifest { pop_epoch, manifest_seq, is_veh, chunk_idx, chunk_count, entries, .. } => {
                self.handle_pop_presence_manifest(peer_id, pop_epoch, manifest_seq, is_veh, chunk_idx, chunk_count, &entries, now_ms);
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
            UnreliableMsg::WorldTick(_)
            | UnreliableMsg::PopGlobalPage { .. }
            | UnreliableMsg::PopGlobalDelta { .. } => {}
        }
    }

    #[cfg(test)]
    fn handle_reliable(&mut self, addr: SocketAddr, msg: ReliableMsg, now_ms: u64) {
        self.handle_reliable_pkt(addr, None, None, None, msg, now_ms);
    }

    fn handle_reliable_pkt(
        &mut self,
        addr: SocketAddr,
        pkt_num: Option<u32>,
        eff_pkt: Option<u32>,
        rel_seq: Option<u32>,
        msg: ReliableMsg,
        now_ms: u64,
    ) {
        match msg {
            ReliableMsg::Ping { sent_ms } => {
                if let Some(&id) = self.addr_to_id.get(&addr) {
                    let pong = ReliableMsg::Pong { sent_ms, server_ms: now_ms };
                    self.queue_reliable(id, &pong);
                }
            }
            ReliableMsg::Appearance { model_key, outfit_hash, chunk_idx, chunk_count, items, .. } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                let relay = ReliableMsg::Appearance { player_id: id, model_key, outfit_hash, chunk_idx, chunk_count, items };
                let accepted = self.peers.get_mut(&id).is_some_and(|peer| peer.latest_appearance.ingest(rel_seq, relay.clone()));
                if accepted {
                    self.broadcast_reliable_except(id, &relay);
                }
            }
            ReliableMsg::Waypoint { active, x, y, z, .. } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                if let Some(peer) = self.peers.get_mut(&id) {
                    if let (Some(seq), Some(prev)) = (rel_seq, peer.last_waypoint_rel_seq)
                        && !coop_proto::reliable::seq_gt(seq, prev)
                    {
                        self.diag.stale_reliable_drops = self.diag.stale_reliable_drops.saturating_add(1);
                        return;
                    }
                    if let Some(seq) = rel_seq {
                        peer.last_waypoint_rel_seq = Some(seq);
                    }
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
            ReliableMsg::VehicleRegister { tag, model, kind, pos, heading, promoted_pop_net_id } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_register_pkt(id, pkt_num, eff_pkt, tag, model, kind, pos, heading, promoted_pop_net_id, now_ms);
            }
            ReliableMsg::VehicleRequestControl { net_id, seat } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                if self.is_stale_seat_grant(id, net_id, seat, eff_pkt) {
                    if let Some(e) = self.vehicles.get(net_id) {
                        let msg = ReliableMsg::VehicleOwnerChanged { net_id, new_owner_id: e.owner_id };
                        self.queue_reliable(id, &msg);
                    }
                    return;
                }
                if let Some(new_owner_id) = self.vehicles.request_control(id, net_id, seat) {
                    self.latch_vehicle_owner_floor(net_id, new_owner_id, pkt_num);
                    self.record_reliable_seat_grant(id, net_id, eff_pkt);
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
                    self.shared_veh_damage_rel_seq.remove(&net_id);
                    self.detach_shared_vehicle_occupants(net_id);
                    self.logger.log(&format!("vehicle #{net_id}: despawned by its owner #{id}"));
                    self.broadcast_reliable_except(id, &ReliableMsg::VehicleDespawn { net_id });
                }
            }
            ReliableMsg::VehicleAppearance { is_pop, net_id, mode, look_hash, chunk_idx, chunk_count, recipes } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_vehicle_appearance_pkt(id, pkt_num, rel_seq, is_pop, net_id, mode, look_hash, chunk_idx, chunk_count, recipes, now_ms);
            }
            ReliableMsg::VehicleDamage { is_pop, net_id, damage } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_vehicle_damage_pkt(id, pkt_num, rel_seq, is_pop, net_id, damage, now_ms);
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
                let prev_raiser = self.wanted.raiser();
                if let Some((level, epoch)) = self.wanted.report(id, level, epoch) {
                    self.logger.log(&format!(
                        "party wanted level -> {level} (epoch {epoch}, after player #{id}, raiser={:?}, participants={}/{})",
                        self.wanted.raiser(),
                        self.wanted.participant_count(),
                        self.peers.len()
                    ));
                    self.broadcast_reliable(&ReliableMsg::WantedLevel { level, epoch });
                    self.step_zones(now_ms);
                } else if self.wanted.raiser() != prev_raiser {
                    self.step_zones(now_ms);
                }
            }
            ReliableMsg::ClientHealthReport {
                ped_pool_pct,
                veh_pool_pct,
                alloc_frag_pct,
                fps_ok,
                script_veh_used,
                script_veh_cap,
                pending_veh_used,
                ped_pool_used,
            } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                let mut cap_changed = false;
                let mut wanted_change: Option<(u8, u16)> = None;
                if let Some(peer) = self.peers.get_mut(&id) {
                    if let (Some(seq), Some(prev)) = (rel_seq, peer.last_health_rel_seq)
                        && !coop_proto::reliable::seq_gt(seq, prev)
                    {
                        self.diag.stale_reliable_drops = self.diag.stale_reliable_drops.saturating_add(1);
                        return;
                    }
                    if let Some(seq) = rel_seq {
                        peer.last_health_rel_seq = Some(seq);
                    }
                    let was_capable = peer.can_own_world();
                    let was_real = peer.has_real_engine();
                    peer.ped_pool_pct = ped_pool_pct;
                    peer.veh_pool_pct = veh_pool_pct;
                    peer.alloc_frag_pct = alloc_frag_pct;
                    peer.fps_ok = fps_ok;
                    peer.script_veh_used = script_veh_used;
                    peer.script_veh_cap = script_veh_cap;
                    peer.pending_veh_used = pending_veh_used;
                    peer.ped_pool_used = ped_pool_used;
                    let now_capable = peer.can_own_world();
                    let now_real = peer.has_real_engine();
                    if was_real && !now_real && !peer.sim_owner {
                        wanted_change = self.wanted.detach_participation(id);
                    } else if was_capable != now_capable {
                        wanted_change = self.wanted.set_engine_capable(id, now_capable);
                    }
                    if was_capable != now_capable {
                        cap_changed = true;
                        let sim_own = peer.sim_owner;
                        self.logger.log(&format!(
                            "player #{id} world-pop capability -> {now_capable} (real_engine={now_real}, sim_owner={sim_own}, wanted_participants={}/{})",
                            self.wanted.participant_count(),
                            self.peers.len()
                        ));
                    }
                }
                if let Some((level, epoch)) = wanted_change {
                    self.logger.log(&format!("party wanted level -> {level} (epoch {epoch}, after player #{id} engine detach)"));
                    self.broadcast_reliable(&ReliableMsg::WantedLevel { level, epoch });
                }
                if cap_changed {
                    self.step_zones(now_ms);
                }
            }
            ReliableMsg::PopTelemetryReport(summary) => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                if let Some(peer) = self.peers.get_mut(&id) {
                    let prev_overflow = peer
                        .last_pop_telemetry
                        .map_or((0, 0), |t| (t.overflow_peds, t.overflow_vehs));
                    peer.last_pop_telemetry = Some(summary);
                    if (summary.overflow_peds > 0 || summary.overflow_vehs > 0)
                        && (summary.overflow_peds, summary.overflow_vehs) != prev_overflow
                    {
                        self.logger.log(&format!(
                            "pop telemetry player #{id} (role={} ep={}): peds {}/{}/{}/{} (overflow={}) vehs {}/{}/{}/{} (overflow={}) defer[headroom={} ped_wm={} guard={}]",
                            summary.role,
                            summary.pop_epoch,
                            summary.peds_detected,
                            summary.peds_eligible,
                            summary.peds_registered,
                            summary.peds_materialized,
                            summary.overflow_peds,
                            summary.vehs_detected,
                            summary.vehs_eligible,
                            summary.vehs_registered,
                            summary.vehs_materialized,
                            summary.overflow_vehs,
                            summary.defer_script_veh_headroom,
                            summary.defer_ped_pool_watermark,
                            summary.defer_pending_veh_guard,
                        ));
                    }
                }
            }
            ReliableMsg::PopDespawn { peds, vehicles, .. } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_owner_pop_despawn_pkt(id, pkt_num, rel_seq, &peds, &vehicles, now_ms);
            }
            ReliableMsg::PopGlobalSyncReq {
                sync_epoch,
                snapshot_seq,
                full_resync,
                missing_ped_pages,
                missing_veh_pages,
            } => {
                if !self.pop_profile.is_full() {
                    return;
                }
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                let pos = self.peers.get(&id).and_then(|p| p.latest_state).map_or([0.0; 3], |s| s.pos);
                self.global_pop.handle_sync_req(
                    id,
                    pos,
                    sync_epoch,
                    snapshot_seq,
                    full_resync,
                    &missing_ped_pages,
                    &missing_veh_pages,
                    now_ms,
                );
            }
            ReliableMsg::PopEntityImpact { is_vehicle, net_id, damage, weapon, bone, at } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_pop_entity_impact(id, is_vehicle, net_id, damage, weapon, bone, at, now_ms);
            }
            ReliableMsg::ActivityCmd { action, kind, param } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                self.handle_activity_cmd(id, action, kind, param, now_ms);
            }
            ReliableMsg::StoryCmd(cmd) => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                let Some(role) = self.peers.get(&id).map(|p| p.role) else { return };
                if let Some(story_state) = self.story.on_command(id, role, cmd) {
                    self.logger.log(&format!(
                        "story cmd {} from host #{id}: phase={} outcome={} session={} mission={} attempt={} rev={} obj={:?}",
                        cmd.action.name(),
                        story_state.phase.name(),
                        story_state.last_outcome.name(),
                        story_state.session_id,
                        story_state.mission_seq,
                        story_state.attempt_seq,
                        story_state.revision,
                        story_state.objective_pos,
                    ));
                    self.broadcast_reliable(&ReliableMsg::StoryState(story_state));
                    if matches!(story_state.phase, coop_proto::StoryPhase::Idle)
                        && story_state.last_outcome != coop_proto::StoryOutcome::None
                    {
                        self.save_persisted_state();
                    }
                }
            }
            ReliableMsg::AdminWorld { clock_hour, clock_minute, freeze_clock, weather_hash, friendly_fire } => {
                let Some(&id) = self.addr_to_id.get(&addr) else { return };
                let changed = clock_hour.is_some()
                    || clock_minute.is_some()
                    || freeze_clock.is_some()
                    || weather_hash.is_some()
                    || friendly_fire.is_some();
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
                if changed {
                    self.save_persisted_state();
                }
            }
            _ => {}
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn handle_register(&mut self, id: u8, tag: u32, model: u64, kind: VehicleKind, pos: [f32; 3], heading: f32, now_ms: u64) {
        self.handle_register_pkt(id, None, None, tag, model, kind, pos, heading, 0, now_ms);
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_register_pkt(
        &mut self,
        id: u8,
        pkt_num: Option<u32>,
        eff_pkt: Option<u32>,
        tag: u32,
        model: u64,
        kind: VehicleKind,
        pos: [f32; 3],
        heading: f32,
        promoted_pop_net_id: u16,
        now_ms: u64,
    ) {
        // Atomic promotion deduplication: if the player is taking control of a world/NPC vehicle,
        // retire its canonical `PopVeh` (by exact promoted ID, or spatial model+radius fallback
        // when `promoted_pop_net_id == 0` / wave-drifted boat) and enqueue `PopDespawn(PROMOTED_SHARED)`
        // strictly BEFORE `VehicleSpawned` so no mirror ever shows a duplicate colliding hull.
        let mut promoted_canon = if promoted_pop_net_id != 0 {
            self.owner_to_canon
                .get(&(id, true, promoted_pop_net_id))
                .copied()
                .or_else(|| {
                    let direct = WorldEntityId::from(promoted_pop_net_id);
                    self.zones.entity(direct).is_some_and(|e| e.kind.is_vehicle()).then_some(direct)
                })
        } else {
            None
        };
        if promoted_canon.is_none() {
            promoted_canon = self.zones.find_overlapping_vehicle(model, pos, veh_dedup_radius_m(kind));
            if promoted_canon.is_some() {
                self.diag.pop_shared_veh_dedup_drops = self.diag.pop_shared_veh_dedup_drops.saturating_add(1);
            }
        }
        if let Some(canon_id) = promoted_canon {
            let orig_owner = self.canon_to_owner.get(&canon_id).copied();
            let pop_epoch = self.zones.pop_epoch();
            self.zones.remove_entity_with_reason(0, canon_id, pop_despawn_reason::PROMOTED_SHARED);
            let notified = self.zones.forget_recipient_entity(canon_id);
            self.forget_population_id_with_reason(canon_id, pop_despawn_reason::PROMOTED_SHARED);
            let despawn_canon = ReliableMsg::PopDespawn {
                pop_epoch,
                reason: pop_despawn_reason::PROMOTED_SHARED,
                peds: Vec::new(),
                vehicles: vec![canon_id as u16],
            };
            for rid in notified {
                self.queue_reliable(rid, &despawn_canon);
            }
            // If a non-owner mirror promoted the owner's car, inform the owner with its local ID.
            if let Some((orig_owner_id, true, orig_local_id)) = orig_owner
                && orig_owner_id != id
            {
                self.queue_reliable(
                    orig_owner_id,
                    &ReliableMsg::PopDespawn {
                        pop_epoch,
                        reason: pop_despawn_reason::PROMOTED_SHARED,
                        peds: Vec::new(),
                        vehicles: vec![orig_local_id],
                    },
                );
            }
        }
        match self.vehicles.register(id, tag, model, kind, pos, heading, now_ms) {
            Registered::New(net_id) => {
                self.latch_vehicle_owner_floor(net_id, id, pkt_num);
                self.record_reliable_seat_grant(id, net_id, eff_pkt);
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
                // and (registering means driving) takes the wheel if its owner is not driving
                // and the request is not already superseded by a newer on-foot/other-car PlayerState.
                if !self.is_stale_seat_grant(id, net_id, coop_proto::DRIVER_SEAT, eff_pkt)
                    && let Some(new_owner_id) = self.vehicles.request_control(id, net_id, coop_proto::DRIVER_SEAT)
                {
                    self.latch_vehicle_owner_floor(net_id, new_owner_id, pkt_num);
                    self.record_reliable_seat_grant(id, net_id, eff_pkt);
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

    fn handle_hello(&mut self, addr: SocketAddr, run: u32, pkt_num: Option<u32>, rel_seq: u32, msg: ReliableMsg, now_ms: u64) {
        let ReliableMsg::Hello { client_ver, name: raw_name, requested_role: requested } = msg else { return };
        if rel_seq == 0 { return; }
        if client_ver != VERSION {
            self.logger.log(&format!("refused {addr}: client proto v{client_ver} != v{VERSION}"));
            self.send_one_shot_reliable(addr, &ReliableMsg::Refuse { reason: RefuseReason::BadVersion });
            return;
        }
        let name = raw_name.trim().to_owned();
        let name = if name.is_empty() { "Player".to_owned() } else { name };
        if self.retired_runs.is_retired(addr, &name, run) {
            return;
        }

        if let Some(&id) = self.addr_to_id.get(&addr)
            && let Some(peer) = self.peers.get_mut(&id)
        {
            if !peer.name.eq_ignore_ascii_case(&name) {
                return;
            }
            if peer.run == run {
                // A lost Welcome is already queued for retry. Do not reset the session.
                peer.reliable.on_receive(rel_seq);
                return;
            }
            let role = peer.role;
            let old_run = peer.run;
            peer.run = run;
            peer.welcome_acked = false;
            peer.last_heard_ms = now_ms;
            peer.last_zone = None;
            peer.cosmetic_reliable.clear();
            peer.cosmetic_last_refill_ms = now_ms;
            peer.cosmetic_tokens = COSMETIC_CHUNKS_PER_100MS;
            peer.ped_manifest_asm.clear();
            peer.veh_manifest_asm.clear();
            peer.uses_manifests = false;
            peer.last_pkt_num = pkt_num;
            peer.last_player_state_pkt = None;
            peer.max_rel_seq_pkt = pkt_num.map(|p| (rel_seq, p));
            peer.seat_grant_pkt = None;
            peer.latest_appearance.clear_rel_seq();
            peer.latest_anim = None;
            peer.last_anim_ms = 0;
            peer.pop_ped_pkt.clear();
            peer.pop_veh_pkt.clear();
            peer.pop_veh_despawn_rel_seq.clear();
            peer.last_waypoint_rel_seq = None;
            peer.last_health_rel_seq = None;
            self.vehicles.clear_owner_state_pkt(id);
            self.retired_runs.retire(addr, &name, old_run);
            self.retired_runs.supersede_unacked(addr, &name, run);
            self.purge_owner_pop_entities(id);
            self.zones.reset_recipient(id);
            self.global_pop.detach_recipient(id);
            if role == Protagonist::Primary {
                self.story.on_host_resumed(id);
            }
            self.send_initial_snapshot(id, role, addr, rel_seq, now_ms);
            self.logger.log(&format!("player #{id} resumed on the same endpoint"));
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
        let evicted_role = dup_ids
            .iter()
            .filter_map(|old_id| self.peers.get(old_id))
            .find(|p| p.addr.ip() == addr.ip())
            .or_else(|| dup_ids.first().and_then(|old_id| self.peers.get(old_id)))
            .map(|p| p.role);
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
        let assigned_role = match (requested, evicted_role) {
            // Preserve the player's prior role across a same-player port-rebind reconnect when
            // they requested `auto` (`Any`), matching same-endpoint resume so a 3rd/4th extra
            // never hijacks a briefly vacant protagonist slot while teammates remain connected.
            (Protagonist::Any, Some(Protagonist::Any)) if !self.peers.is_empty() => Protagonist::Any,
            (Protagonist::Any, Some(prev)) if prev.is_protagonist() => assign_role(prev, &taken_roles),
            _ => assign_role(requested, &taken_roles),
        };

        self.retired_runs.supersede_unacked(addr, &name, run);
        self.peers.insert(
            player_id,
            Peer {
                run,
                welcome_acked: false,
                id: player_id,
                addr,
                name: name.clone(),
                role: assigned_role,
                reliable: ReliableChannel::new(),
                last_heard_ms: now_ms,
                latest_appearance: AppearanceCache::default(),
                latest_waypoint: None,
                latest_state: None,
                last_state_ms: 0,
                latest_anim: None,
                last_anim_ms: 0,
                cutscene_since_ms: None,
                ped_pool_pct: POOL_PCT_UNKNOWN,
                veh_pool_pct: POOL_PCT_UNKNOWN,
                alloc_frag_pct: POOL_PCT_UNKNOWN,
                fps_ok: true,
                script_veh_used: 0,
                script_veh_cap: 0,
                pending_veh_used: 0,
                ped_pool_used: 0,
                sim_owner: false,
                last_zone: None,
                cosmetic_reliable: VecDeque::new(),
                cosmetic_last_refill_ms: now_ms,
                cosmetic_tokens: COSMETIC_CHUNKS_PER_100MS,
                ped_manifest_asm: ManifestAssembler::new(),
                veh_manifest_asm: ManifestAssembler::new(),
                uses_manifests: false,
                last_pop_telemetry: None,
                last_pkt_num: pkt_num,
                last_player_state_pkt: None,
                max_rel_seq_pkt: pkt_num.map(|p| (rel_seq, p)),
                seat_grant_pkt: None,
                pop_ped_pkt: HashMap::new(),
                pop_veh_pkt: HashMap::new(),
                pop_veh_despawn_rel_seq: HashMap::new(),
                last_waypoint_rel_seq: None,
                last_health_rel_seq: None,
            },
        );
        self.addr_to_id.insert(addr, player_id);
        self.wanted.add_observer(player_id);
        self.activities.on_player_join(player_id, &name);
        if assigned_role == Protagonist::Primary
            && let Some(story_state) = self.story.on_host_joined(player_id)
        {
            self.broadcast_reliable_except(player_id, &ReliableMsg::StoryState(story_state));
        }

        self.send_initial_snapshot(player_id, assigned_role, addr, rel_seq, now_ms);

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

    fn send_initial_snapshot(&mut self, player_id: u8, assigned_role: Protagonist, addr: SocketAddr, rel_seq: u32, now_ms: u64) {
        let mut reliable = ReliableChannel::new();
        reliable.on_receive(rel_seq);
        let server_time_ms = match self.last_welcome_ms {
            Some(prev) => now_ms.max(prev.saturating_add(1)),
            None => now_ms,
        };
        self.last_welcome_ms = Some(server_time_ms);
        let welcome = ReliableMsg::Welcome {
            player_id,
            assigned_role,
            max_players: self.max_players,
            tick_hz: DEFAULT_TICK_HZ,
            server_time_ms,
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

        // On same-endpoint resume, replay the current zone assignment immediately after Welcome
        // so the client leaves solo mode before any subsequent population spawn/look/damage arrives.
        let initial_zone = self
            .peers
            .get(&player_id)
            .filter(|p| p.latest_state.is_some() && now_ms.saturating_sub(p.last_state_ms) <= 5_000)
            .and_then(|p| p.latest_state)
            .and_then(|st| {
                let cell = CellId::from_pos(st.pos);
                let assign = self.zones.assignment(cell)?;
                Some((clamp_i16(cell.cx), clamp_i16(cell.cy), assign.owner_id, self.pop_profile, assign.solo, assign.pop_epoch))
            });
        if let Some((cell_x, cell_y, owner_id, profile, solo, pop_epoch)) = initial_zone {
            let zone_msg = ReliableMsg::ZoneAssignment { cell_x, cell_y, owner_id, profile, solo, pop_epoch };
            reliable.enqueue(zone_msg.kind(), encode_reliable_payload(&zone_msg));
        }

        // Send existing roster, appearances, and active waypoints to the newcomer.
        let mut existing_events: Vec<ReliableMsg> = Vec::new();
        let mut existing_states: Vec<PlayerState> = Vec::new();
        for other in self.peers.values().filter(|p| p.id != player_id) {
            existing_events.push(ReliableMsg::PlayerJoined {
                player_id: other.id,
                role: other.role,
                name: other.name.clone(),
            });
            for app in other.latest_appearance.replay_chunks() {
                existing_events.push(app);
            }
            if let Some((true, x, y, z)) = other.latest_waypoint {
                existing_events.push(ReliableMsg::Waypoint { player_id: other.id, active: true, x, y, z });
            }
            if let Some(anim) = other.latest_anim {
                let state_paused = other.latest_state.is_some_and(|s| s.has(pflag::PAUSED));
                let base_anim = if state_paused && !anim.is_paused() {
                    anim.freeze_for_pause()
                } else {
                    anim
                };
                let anim_age = now_ms.saturating_sub(other.last_anim_ms);
                if base_anim.is_paused() || anim_age <= 5_000 {
                    let aged = base_anim.aged_for_initial_snapshot(anim_age);
                    if !aged.is_empty() && (aged.active_len > 0 || aged.is_paused()) {
                        existing_events.push(ReliableMsg::AnimSnapshot { player_id: other.id, anim: aged });
                    }
                }
            }
            if let Some(st) = other.latest_state {
                let age_ms = now_ms.saturating_sub(other.last_state_ms);
                if st.has(pflag::PAUSED) || age_ms <= 5_000 {
                    existing_states.push(sanitize_cached_player_state_for_snapshot(st, age_ms));
                }
            }
        }
        for e in self.vehicles.iter() {
            existing_events.push(spawned_msg(e, 0));
            if let Some(cache) = self.shared_veh_looks.get(&e.net_id) {
                for ch in cache.replay_chunks() {
                    existing_events.push(ch);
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
        existing_events.push(ReliableMsg::StoryState(self.story.snapshot()));
        for ev in existing_events {
            reliable.enqueue(ev.kind(), encode_reliable_payload(&ev));
        }

        if let Some(peer) = self.peers.get_mut(&player_id) {
            peer.reliable = reliable;
            peer.last_zone = initial_zone;
        }
        // Flush Welcome and the reliable snapshot BEFORE sending unreliable peer states so
        // Welcome always carries the lowest packet number of the new session and reaches
        // clients ahead of unreliable PlayerState snapshots.
        self.flush_reliable_peer(player_id, now_ms);
        // Immediately send latest world tick and existing peer snapshots to newcomer.
        let wt = UnreliableMsg::WorldTick(self.clock.tick_snapshot(self.server_tick));
        self.send_unreliable_to(addr, &wt);
        for st in existing_states {
            self.send_unreliable_to(addr, &UnreliableMsg::PlayerState(st));
        }
    }

    /// Replays sanitized cached `PlayerState` snapshots of other connected peers to a
    /// newcomer once it proves receipt of `Welcome`. This recovers cleanly if the initial
    /// burst `PlayerState` was lost or overtook `Welcome` under UDP jitter (where clients
    /// rightly discard non-`Welcome` packets while disconnected).
    fn replay_sanitized_peer_states_to(&mut self, player_id: u8, addr: SocketAddr, now_ms: u64) {
        let states: Vec<PlayerState> = self
            .peers
            .values()
            .filter(|p| p.id != player_id)
            .filter_map(|other| {
                let st = other.latest_state?;
                let age_ms = now_ms.saturating_sub(other.last_state_ms);
                (st.has(pflag::PAUSED) || age_ms <= 5_000)
                    .then(|| sanitize_cached_player_state_for_snapshot(st, age_ms))
            })
            .collect();
        for st in states {
            self.send_unreliable_to(addr, &UnreliableMsg::PlayerState(st));
        }
        // Also replay each active shared vehicle's latest live 3D pose (pitch/roll/yaw + parked
        // handbrake state) in its current owner's exact clock domain so newcomers get aligned
        // 3D collisions on parked cars and idling boats immediately upon Welcome ACK.
        let veh_states: Vec<coop_proto::VehicleState> = self
            .vehicles
            .iter()
            .filter(|e| e.owner_id != player_id && e.last_state_owner == e.owner_id && e.last_state_time_ms > 0)
            .map(|e| {
                let stale_or_empty = e.driver().is_none() || now_ms.saturating_sub(e.last_state_ms) > 500;
                coop_proto::VehicleState {
                    net_id: e.net_id,
                    owner_id: e.owner_id,
                    seq: e.last_state_seq,
                    time_ms: e.last_state_time_ms,
                    pos: e.pos,
                    vel: if stale_or_empty { [0.0; 3] } else { e.vel },
                    rot: e.rot,
                    flags: if stale_or_empty { e.flags | coop_proto::vflag::HANDBRAKE } else { e.flags },
                    steer_i8: 0,
                    yaw_rate_mrad: 0,
                }
            })
            .collect();
        for vst in veh_states {
            self.send_unreliable_to(addr, &UnreliableMsg::VehicleState(vst));
        }
    }

    fn remove_peer(&mut self, id: u8, reason: LeaveReason) {
        let Some(peer) = self.peers.remove(&id) else {
            return;
        };
        self.addr_to_id.remove(&peer.addr);
        if peer.welcome_acked || reason == LeaveReason::Quit {
            self.retired_runs.retire(peer.addr, &peer.name, peer.run);
        } else {
            self.retired_runs.record_unacked_eviction(peer.addr, &peer.name, peer.run);
        }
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
        self.vehicles.clear_owner_state_pkt(id);
        if let Some((level, epoch)) = self.wanted.remove_player(id) {
            self.broadcast_reliable(&ReliableMsg::WantedLevel { level, epoch });
        }
        let now_ms = self.now_ms();
        let act_fx = self.activities.on_player_leave(id, now_ms);
        self.apply_activity_effects(act_fx);
        self.story.on_participant_left(id);
        self.global_pop.detach_recipient(id);
        if let Some(story_state) = self.story.on_host_left(id) {
            self.logger.log(&format!(
                "story: host #{id} left -> phase={} outcome={} rev={}",
                story_state.phase.name(),
                story_state.last_outcome.name(),
                story_state.revision,
            ));
            self.broadcast_reliable(&ReliableMsg::StoryState(story_state));
        }
        // Under `Full`, keep disconnecting owner's entities alive briefly so `step_zones`
        // can transfer them under spatial-handover grace (`2,500 ms`) if another peer stays
        // in the shared zone; otherwise `step_zones` prunes them immediately.
        if !self.pop_profile.is_full() {
            self.purge_owner_pop_entities(id);
        } else {
            self.owner_to_canon.retain(|&(o, _, _), _| o != id);
            self.canon_to_owner.retain(|_, &mut (o, _, _)| o != id);
            self.pop_veh_looks_pending.retain(|&(o, _), _| o != id);
            self.pop_veh_damage_pending.retain(|&(o, _), _| o != id);
        }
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
                    health: st.health,
                    max_health: st.max_health,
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
            // Flush ZoneAssignment before unreliable Pop*Batch spawns in this tick.
            self.flush_reliable(now_ms);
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

    fn flush_reliable_peer(&mut self, id: u8, now_ms: u64) {
        let (addr, frames, ack) = match self.peers.get_mut(&id) {
            Some(peer) => {
                // Token-bucket pump for cosmetic `VehicleAppearance { is_pop: true }` chunks:
                // admit <= 2 chunks / 100 ms ONLY while `reliable.pending_len() < 16` so control
                // frames (`PopDespawn`, `ZoneAssignment`, `VehicleSpawned`, etc.) never stall.
                if now_ms.saturating_sub(peer.cosmetic_last_refill_ms) >= 100 {
                    let steps = (now_ms.saturating_sub(peer.cosmetic_last_refill_ms) / 100).min(4) as u8;
                    peer.cosmetic_tokens = peer
                        .cosmetic_tokens
                        .saturating_add(steps.saturating_mul(COSMETIC_CHUNKS_PER_100MS))
                        .min(COSMETIC_CHUNKS_PER_100MS);
                    peer.cosmetic_last_refill_ms = now_ms;
                }
                while peer.cosmetic_tokens > 0
                    && peer.reliable.pending_len() < COSMETIC_RELIABLE_PENDING_CEILING
                    && let Some((k, payload)) = peer.cosmetic_reliable.pop_front()
                {
                    peer.reliable.enqueue(k, payload);
                    peer.cosmetic_tokens -= 1;
                }
                let frames = peer.reliable.poll_sends(now_ms);
                let ack = if frames.is_empty() { peer.reliable.poll_standalone_ack(now_ms) } else { None };
                (peer.addr, frames, ack)
            }
            None => return,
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

    fn flush_reliable(&mut self, now_ms: u64) {
        let ids: Vec<u8> = self.peers.keys().copied().collect();
        for id in ids {
            self.flush_reliable_peer(id, now_ms);
        }
    }

    fn shutdown(&mut self) {
        self.save_persisted_state();
        let now_ms = self.now_ms();
        if let Some(line) = self.health.finish(now_ms, self.peers.len(), self.vehicles.len()) {
            self.logger.log(&line);
        }
        self.logger.log(&format!(
            "diag [final]: invalid_shared_parent={} reciprocal_detaches={} reorder_drops={} id_resets={} wanted_flips={} guest_mech_hp_ignored={} pop_shared_dedup={} wanted_participants={} wanted_observers={}",
            self.diag.invalid_shared_parent_rejected,
            self.diag.reciprocal_occupant_detaches,
            self.diag.pop_reorder_drops,
            self.diag.identity_resets,
            self.diag.wanted_priority_flips,
            self.diag.guest_mech_hp_ignored,
            self.diag.pop_shared_veh_dedup_drops,
            self.wanted.participant_count(),
            self.wanted.observer_count(),
        ));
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

    /// Whether `owner_id` may currently populate the server's world-entity registry.
    /// Under `PopProfile::Full`, separated Solo owners also keep the global registry warm (0 cross-sync
    /// transmitted to Solo peers, instant warm anticipation upon convergence); legacy profiles publish
    /// only when holding a shared cell.
    fn can_publish_world_pop(&self, owner_id: u8) -> bool {
        if self.pop_profile == PopProfile::Off {
            return false;
        }
        if self.pop_profile.is_full() {
            self.zones.owns_any_cell(owner_id)
        } else {
            self.zones.owns_any_shared_cell(owner_id)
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
            let mission_prio = p.role.is_protagonist() && p.latest_state.is_some_and(|s| s.has(pflag::IN_MISSION));
            live && p.can_own_world() && (p.sim_owner || mission_prio)
        });
        let has_any_capable = self.peers.values().any(|p| {
            let live = p.latest_state.is_some() && now_ms.saturating_sub(p.last_state_ms) <= 5_000;
            live && p.can_own_world()
        });
        let peer_is_eligible_host = |p: &Peer| -> bool {
            let Some(st) = p.latest_state else { return false };
            if st.model_key == 0 || now_ms.saturating_sub(p.last_state_ms) > 5_000 {
                return false;
            }
            if has_any_capable && !p.can_own_world() {
                return false;
            }
            let sustained_cutscene = st.has(pflag::IN_CUTSCENE)
                && p.cutscene_since_ms.is_some_and(|since| now_ms.saturating_sub(since) >= 4_000);
            !st.has(pflag::PAUSED) && !sustained_cutscene && p.fps_ok
        };
        let wanted_raiser = if !has_explicit_prio && self.wanted.current().0 > 0 {
            self.wanted.raiser().filter(|rid| self.peers.get(rid).is_some_and(peer_is_eligible_host))
        } else {
            None
        };
        self.zones.set_wanted_owner(wanted_raiser);
        if let Some(wid) = wanted_raiser {
            // Retain the chased player as sticky host once stars clear so escape never triggers a double handover.
            self.wanted_sticky_host = Some(wid);
        } else if self.wanted_sticky_host.is_some_and(|sid| !self.peers.get(&sid).is_some_and(peer_is_eligible_host)) {
            self.wanted_sticky_host = None;
        }
        let designated_host = if has_explicit_prio || wanted_raiser.is_some() {
            None
        } else if let Some(sid) = self.wanted_sticky_host {
            Some(sid)
        } else {
            self.peers
                .values()
                .filter(|p| {
                    p.latest_state.is_some_and(|s| s.model_key != 0)
                        && now_ms.saturating_sub(p.last_state_ms) <= 5_000
                        && (!has_any_capable || p.can_own_world())
                })
                .min_by_key(|p| (p.role.host_priority_rank(), p.id))
                .map(|p| p.id)
        };
        let prios: Vec<(u8, bool)> = self
            .peers
            .values()
            .map(|p| {
                let in_mission = p.can_own_world()
                    && p.role.is_protagonist()
                    && p.latest_state.is_some_and(|s| s.has(pflag::IN_MISSION));
                let is_host = designated_host == Some(p.id);
                (p.id, p.sim_owner || in_mission || is_host)
            })
            .collect();
        for (id, prio) in prios {
            self.zones.set_priority_owner(id, prio);
        }

        // Detach wanted participation for peers whose game window went stale (> 5 s without
        // PlayerState) so a closed/frozen game cannot pin party wanted stars while its client lives.
        let stale_wanted_ids: Vec<u8> = self
            .peers
            .values()
            .filter(|p| p.latest_state.is_some() && now_ms.saturating_sub(p.last_state_ms) > 5_000)
            .map(|p| p.id)
            .collect();
        for sid in stale_wanted_ids {
            if let Some((level, epoch)) = self.wanted.detach_participation(sid) {
                self.logger.log(&format!(
                    "party wanted level -> {level} (epoch {epoch}, after player #{sid} stale game state)"
                ));
                self.broadcast_reliable(&ReliableMsg::WantedLevel { level, epoch });
            }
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
                    vel: st.vel,
                    ped_pool_pct: eff_ped,
                    veh_pool_pct: p.veh_pool_pct,
                    fps_ok: p.fps_ok,
                    paused: st.has(pflag::PAUSED),
                    in_cutscene: sustained_cutscene,
                    world_pop_capable: p.can_own_world(),
                    has_real_engine: p.has_real_engine(),
                    script_veh_used: p.script_veh_used,
                    script_veh_cap: p.script_veh_cap,
                    pending_veh_used: p.pending_veh_used,
                    ped_pool_used: p.ped_pool_used,
                })
            })
            .collect();

        let events = self.zones.update_players(&inputs, now_ms);
        self.reconcile_population_ids(now_ms);
        for ev in events {
            if let ZoneEvent::OwnerChanged { cell, old_owner, new_owner, reason } = ev {
                if reason == MigrationReason::WantedPriority {
                    self.diag.wanted_priority_flips = self.diag.wanted_priority_flips.saturating_add(1);
                }
                self.health.record_zone_change(old_owner, reason, now_ms);
                self.logger.log(&format!(
                    "zone ({},{}) owner {:?} -> #{} ({:?}, ep={})",
                    cell.cx,
                    cell.cy,
                    old_owner,
                    new_owner,
                    reason,
                    self.zones.pop_epoch()
                ));
            }
        }

        type ZoneTuple = (i16, i16, u8, PopProfile, bool, u32);
        // Send reliable `ZoneAssignment` whenever a peer's center cell ownership, solo state, or epoch changes.
        let mut to_send: Vec<(u8, ZoneTuple)> = Vec::new();
        for peer in self.peers.values() {
            let Some(st) = peer.latest_state else { continue };
            let cell = CellId::from_pos(st.pos);
            let Some(assign) = self.zones.assignment(cell) else { continue };
            let next = (clamp_i16(cell.cx), clamp_i16(cell.cy), assign.owner_id, self.pop_profile, assign.solo, assign.pop_epoch);
            if peer.last_zone != Some(next) {
                to_send.push((peer.id, next));
            }
        }
        for (pid, tup) in to_send {
            if let Some(peer) = self.peers.get_mut(&pid) {
                peer.last_zone = Some(tup);
            }
            let (cell_x, cell_y, owner_id, profile, solo, pop_epoch) = tup;
            self.queue_reliable(pid, &ReliableMsg::ZoneAssignment { cell_x, cell_y, owner_id, profile, solo, pop_epoch });
        }
    }

    #[cfg(test)]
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
        let now_ms = self.now_ms();
        self.handle_vehicle_appearance_pkt(sender_id, None, None, is_pop, net_id, mode, look_hash, chunk_idx, chunk_count, recipes, now_ms);
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_vehicle_appearance_pkt(
        &mut self,
        sender_id: u8,
        pkt_num: Option<u32>,
        rel_seq: Option<u32>,
        is_pop: bool,
        net_id: u32,
        mode: u8,
        look_hash: u32,
        chunk_idx: u8,
        chunk_count: u8,
        recipes: Vec<u32>,
        now_ms: u64,
    ) {
        let sender_run = self.peers.get(&sender_id).map_or(0, |p| p.run);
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
            if entry.ingest(sender_id, sender_run, rel_seq, now_ms, relay.clone()) {
                self.broadcast_reliable_except(sender_id, &relay);
            }
            return;
        }

        // OneSync world/NPC vehicle: translate owner-local net_id -> canonical WorldEntityId.
        let local_id = net_id as u16;
        if local_id == 0 {
            return;
        }
        let key = (sender_id, true, local_id);
        let canon_opt = self.owner_to_canon.get(&key).copied();
        if self
            .peers
            .get(&sender_id)
            .is_some_and(|p| p.is_stale_pop_veh_meta(local_id, pkt_num, rel_seq, canon_opt.is_some()))
        {
            return;
        }
        if let Some(canon_id) = canon_opt {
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
            if entry.ingest(sender_id, sender_run, rel_seq, now_ms, relay.clone()) {
                self.broadcast_pop_cosmetic(sender_id, canon_id, &relay);
            }
        } else {
            // Only buffer pending looks for a live population owner so in-flight
            // packets from an ex-owner cannot poison future local IDs.
            if !self.can_publish_world_pop(sender_id) {
                return;
            }
            // Appearance arrived slightly before the first PopVehBatch registered this vehicle;
            // hold it briefly and promote as soon as PopVehBatch assigns its canonical ID.
            if self.pop_veh_looks_pending.len() >= 256 && !self.pop_veh_looks_pending.contains_key(&(sender_id, local_id)) {
                return;
            }
            let pending = self.pop_veh_looks_pending.entry((sender_id, local_id)).or_default();
            let _ = pending.ingest(
                sender_id,
                sender_run,
                rel_seq,
                now_ms,
                ReliableMsg::VehicleAppearance {
                    is_pop: true,
                    net_id,
                    mode,
                    look_hash,
                    chunk_idx,
                    chunk_count,
                    recipes,
                },
            );
        }
    }

    #[cfg(test)]
    fn handle_vehicle_damage(&mut self, sender_id: u8, is_pop: bool, net_id: u32, damage: VehicleDamageState) {
        let now_ms = self.now_ms();
        self.handle_vehicle_damage_pkt(sender_id, None, None, is_pop, net_id, damage, now_ms);
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_vehicle_damage_pkt(
        &mut self,
        sender_id: u8,
        pkt_num: Option<u32>,
        rel_seq: Option<u32>,
        is_pop: bool,
        net_id: u32,
        damage: VehicleDamageState,
        now_ms: u64,
    ) {
        if !is_pop {
            let Some(owner_id) = self.vehicles.get(net_id).map(|e| e.owner_id) else {
                return;
            };
            if owner_id == sender_id {
                let sender_run = self.peers.get(&sender_id).map_or(0, |p| p.run);
                if let Some(seq) = rel_seq {
                    if let Some(&(prev_owner, prev_run, prev_seq)) = self.shared_veh_damage_rel_seq.get(&net_id)
                        && prev_owner == sender_id
                        && prev_run == sender_run
                        && !coop_proto::reliable::seq_gt(seq, prev_seq)
                    {
                        self.diag.stale_reliable_drops = self.diag.stale_reliable_drops.saturating_add(1);
                        return;
                    }
                    self.shared_veh_damage_rel_seq.insert(net_id, (sender_id, sender_run, seq));
                }
                let prev = self.shared_veh_damage.insert(net_id, damage);
                if prev != Some(damage) {
                    self.logger.log(&format!(
                        "vehicle #{net_id} damage from owner #{sender_id}: eng={} body={} petrol={} ent={} tyres={:#x} win={:#x} door={:#x} open={:#x} lock={} ep={}",
                        damage.engine_hp,
                        damage.body_hp,
                        damage.petrol_hp,
                        damage.entity_hp,
                        damage.tyre_burst_mask,
                        damage.window_broken_mask,
                        damage.door_broken_mask,
                        damage.door_open_mask,
                        damage.door_lock_status,
                        damage.fixed_epoch
                    ));
                }
                self.broadcast_reliable_except(sender_id, &ReliableMsg::VehicleDamage { is_pop: false, net_id, damage });
                return;
            }
            // Single physical-health authority on the vehicle's Owner:
            // Guests NEVER subtract mechanical HP (`engine_hp`, `body_hp`, `petrol_hp`, `entity_hp`)
            // — eliminating cross-machine proxy collision/blast `-200/250ms` sawtooth drains and false
            // repair-epoch storms while preserving real native damage (guest bullets via
            // `ShootSingleBulletBetweenCoords`, guest explosions via `AddExplosion`, and proxy rams
            // are all simulated natively on the Owner's engine with zero invulnerability).
            // Guests still monotonically merge visual/part hits (`tyre_burst_mask`, `window_broken_mask`,
            // `door_broken_mask`, `dirt_tenths`) within the current `fixed_epoch`, relayed strictly
            // to `owner_id` so the Owner validates and broadcasts authoritatively (no 3-way echo).
            let prev = self.shared_veh_damage.get(&net_id).copied().unwrap_or_default();
            if damage.fixed_epoch != prev.fixed_epoch {
                return;
            }
            if damage.engine_hp < prev.engine_hp
                || damage.body_hp < prev.body_hp
                || damage.petrol_hp < prev.petrol_hp
                || damage.entity_hp < prev.entity_hp
            {
                self.diag.guest_mech_hp_ignored = self.diag.guest_mech_hp_ignored.saturating_add(1);
            }
            let broken = prev.door_broken_mask | damage.door_broken_mask;
            let merged = VehicleDamageState {
                engine_hp: prev.engine_hp,
                body_hp: prev.body_hp,
                petrol_hp: prev.petrol_hp,
                entity_hp: prev.entity_hp,
                tyre_burst_mask: prev.tyre_burst_mask | damage.tyre_burst_mask,
                window_broken_mask: prev.window_broken_mask | damage.window_broken_mask,
                door_broken_mask: broken,
                dirt_tenths: prev.dirt_tenths.max(damage.dirt_tenths),
                fixed_epoch: prev.fixed_epoch,
                // Guest damage never overwrites owner's open-door or lock authority; only clears broken doors.
                door_open_mask: prev.door_open_mask & !broken,
                door_lock_status: prev.door_lock_status,
            };
            if merged != prev {
                self.shared_veh_damage.insert(net_id, merged);
                self.logger.log(&format!(
                    "vehicle #{net_id} guest visual damage from #{sender_id} (owner #{owner_id}): tyres={:#x} win={:#x} door={:#x} ep={} (owner mech hp preserved: eng={} body={} petrol={} ent={})",
                    merged.tyre_burst_mask,
                    merged.window_broken_mask,
                    merged.door_broken_mask,
                    merged.fixed_epoch,
                    merged.engine_hp,
                    merged.body_hp,
                    merged.petrol_hp,
                    merged.entity_hp
                ));
                self.queue_reliable(
                    owner_id,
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
        let canon_opt = self.owner_to_canon.get(&key).copied();
        if self
            .peers
            .get(&sender_id)
            .is_some_and(|p| p.is_stale_pop_veh_meta(local_id, pkt_num, rel_seq, canon_opt.is_some()))
        {
            return;
        }
        if let Some(canon_id) = canon_opt {
            self.pop_veh_damage.insert(canon_id, damage);
            let relay = ReliableMsg::VehicleDamage {
                is_pop: true,
                net_id: u32::from(canon_id as u16),
                damage,
            };
            self.broadcast_pop_reliable(sender_id, canon_id, &relay);
        } else if self.can_publish_world_pop(sender_id)
            && (self.pop_veh_damage_pending.len() < 256 || self.pop_veh_damage_pending.contains_key(&(sender_id, local_id)))
        {
            self.pop_veh_damage_pending.insert((sender_id, local_id), (damage, now_ms));
        }
    }

    #[cfg(test)]
    fn handle_pop_veh_batch(&mut self, owner_id: u8, entities: &[PopVehState], now_ms: u64) {
        self.handle_pop_veh_batch_pkt(owner_id, None, entities, now_ms);
    }

    fn handle_pop_veh_batch_pkt(&mut self, owner_id: u8, pkt_num: Option<u32>, entities: &[PopVehState], now_ms: u64) {
        if !self.can_publish_world_pop(owner_id) {
            return;
        }
        for &v in entities {
            if v.net_id == 0 {
                continue;
            }
            let key = (owner_id, true, v.net_id);
            let is_known = self.owner_to_canon.contains_key(&key);
            // Never register a brand-new canonical vehicle without a non-zero `model_hash`:
            // a post-expiry or reordered delta (`model_hash == 0`) would otherwise create a
            // `model == 0` ghost, consume the recipient's `Spawn` slot with an unrenderable
            // model, and advance `pop_veh_pkt` past an earlier in-flight birth datagram.
            // Legitimate deltas for already-known entities (and Full handover adoptions whose
            // canonical entity already holds a model) continue through normally.
            if !is_known
                && v.model_hash == 0
                && !(self.pop_profile.is_full()
                    && self.zones.can_adopt_handover_entity(
                        owner_id,
                        true,
                        Some(WorldEntityId::from(v.net_id)),
                        0,
                        v.pos,
                        now_ms,
                    ))
            {
                continue;
            }
            if let Some(peer) = self.peers.get_mut(&owner_id)
                && !peer.accept_pop_pkt(true, v.net_id, pkt_num, now_ms)
            {
                self.diag.pop_reorder_drops = self.diag.pop_reorder_drops.saturating_add(1);
                continue;
            }
            let kind = match v.kind {
                PopVehKind::Ambient => WorldEntityKind::TrafficVehicle,
                PopVehKind::Police => WorldEntityKind::PoliceVehicle,
                PopVehKind::MissionLocked => WorldEntityKind::MissionVehicle,
            };
            // If an owner local ID was reused for a different vehicle model or generation (ABA),
            // retire the old canonical entity first so mirrors cleanly despawn and spawn fresh.
            if let Some(&old_id) = self.owner_to_canon.get(&key)
                && self.pop_veh_meta.get(&old_id).is_some_and(|prev| {
                    (v.model_hash != 0 && prev.model_hash != 0 && prev.model_hash != v.model_hash)
                        || (v.entity_gen != 0 && prev.entity_gen != 0 && prev.entity_gen != v.entity_gen)
                })
            {
                self.diag.identity_resets = self.diag.identity_resets.saturating_add(1);
                self.zones.remove_entity(owner_id, old_id);
                self.forget_population_id(old_id);
                self.sync_detached_occupants();
                self.pop_veh_looks_pending.remove(&(owner_id, v.net_id));
                self.pop_veh_damage_pending.remove(&(owner_id, v.net_id));
            }
            let mut newly_registered: Option<WorldEntityId> = None;
            let mut canon = None;
            if let Some(&id) = self.owner_to_canon.get(&key) {
                if self.zones.update_entity(owner_id, id, v.pos, v.vel, v.rot[2], None, 0, false, now_ms) {
                    self.zones.update_entity_meta(id, v.entity_gen, v.flags, false, v.model_hash);
                    canon = Some(id);
                } else {
                    self.zones.remove_entity(owner_id, id);
                    self.forget_population_id(id);
                }
            }
            if canon.is_none()
                && self.pop_profile.is_full()
                && let Some(adopted_id) = self.zones.adopt_handover_entity(
                    owner_id,
                    true,
                    Some(WorldEntityId::from(v.net_id)),
                    v.model_hash,
                    v.pos,
                    now_ms,
                )
            {
                self.zones.update_entity(owner_id, adopted_id, v.pos, v.vel, v.rot[2], None, 0, false, now_ms);
                self.zones.update_entity_meta(adopted_id, v.entity_gen, v.flags, false, v.model_hash);
                self.owner_to_canon.insert(key, adopted_id);
                self.canon_to_owner.insert(adopted_id, key);
                self.canon_is_veh.insert(adopted_id);
                canon = Some(adopted_id);
            }
            if canon.is_none() && v.model_hash != 0 {
                // Prevent PopVeh <-> SharedVehicle double-hull collisions: never re-register an
                // active parked car or floating boat that already exists as a SharedVehicle here.
                let overlaps_shared = self.vehicles.iter().any(|sv| {
                    sv.model == v.model_hash && pos_dist_3d(sv.pos, v.pos) <= veh_dedup_radius_m(sv.kind)
                });
                if overlaps_shared {
                    self.diag.pop_shared_veh_dedup_drops = self.diag.pop_shared_veh_dedup_drops.saturating_add(1);
                    continue;
                }
                let spec = WorldEntitySpec {
                    entity_gen: v.entity_gen,
                    kind,
                    model: v.model_hash,
                    pos: v.pos,
                    vel: v.vel,
                    heading: v.rot[2],
                    vehicle_net_id: None,
                    parent_is_shared_veh: false,
                    seat_index: 0,
                    in_combat: false,
                    flags: v.flags,
                };
                canon = self.zones.register_entity(owner_id, spec, now_ms).inspect(|&id| {
                    self.owner_to_canon.insert(key, id);
                    self.canon_to_owner.insert(id, key);
                    self.canon_is_veh.insert(id);
                    newly_registered = Some(id);
                });
            }
            if let Some(canon_id) = newly_registered
                && self.qa_id_map_left > 0
            {
                self.qa_id_map_left -= 1;
                self.logger.log(&format!(
                    "pop_map veh owner={owner_id} local={} gen={} canon={canon_id} model={:#x} t_ms={now_ms} pos=({:.1},{:.1},{:.1})",
                    v.net_id, v.entity_gen, v.model_hash, v.pos[0], v.pos[1], v.pos[2]
                ));
            }
            if let Some(canon_id) = newly_registered
                && let Some(cache) = self.pop_veh_looks_pending.remove(&(owner_id, v.net_id))
                && now_ms.saturating_sub(cache.updated_ms) <= POP_ENTITY_STALE_MS
                && let Some(rebased) = cache.rebase_for_canon(canon_id)
            {
                self.pop_veh_looks.insert(canon_id, rebased);
            }
            if let Some(canon_id) = newly_registered
                && let Some((damage, ts)) = self.pop_veh_damage_pending.remove(&(owner_id, v.net_id))
                && now_ms.saturating_sub(ts) <= POP_ENTITY_STALE_MS
            {
                self.pop_veh_damage.insert(canon_id, damage);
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
                self.sync_global_veh(id, now_ms);
            }
        }
    }

    #[cfg(test)]
    fn handle_pop_ped_batch(&mut self, owner_id: u8, entities: &[PopPedState], now_ms: u64) {
        self.handle_pop_ped_batch_pkt(owner_id, None, entities, now_ms);
    }

    fn handle_pop_ped_batch_pkt(&mut self, owner_id: u8, pkt_num: Option<u32>, entities: &[PopPedState], now_ms: u64) {
        if !self.can_publish_world_pop(owner_id) {
            return;
        }
        for &p in entities {
            if p.net_id == 0 {
                continue;
            }
            let key = (owner_id, false, p.net_id);
            let is_known = self.owner_to_canon.contains_key(&key);
            // Never register a brand-new canonical ped without a non-zero `model_hash`
            // (preserving legitimate `model_hash == 0` deltas for known entities and Full
            // handover adoptions whose canonical entity already carries its model).
            if !is_known
                && p.model_hash == 0
                && !(self.pop_profile.is_full()
                    && self.zones.can_adopt_handover_entity(
                        owner_id,
                        false,
                        Some(WorldEntityId::from(p.net_id)),
                        0,
                        p.pos,
                        now_ms,
                    ))
            {
                continue;
            }
            if let Some(peer) = self.peers.get_mut(&owner_id)
                && !peer.accept_pop_pkt(false, p.net_id, pkt_num, now_ms)
            {
                self.diag.pop_reorder_drops = self.diag.pop_reorder_drops.saturating_add(1);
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
            let mut ped_flags = p.flags;
            let mut ped_seat = p.seat;
            let mut ped_veh_net_id = p.veh_net_id;
            let raw_parent_shared = (ped_flags & pop_pflag::PARENT_SHARED_VEH) != 0 && ped_veh_net_id != 0;
            let parent_is_shared = if raw_parent_shared {
                if self.vehicles.get(ped_veh_net_id).is_some() {
                    true
                } else {
                    self.diag.invalid_shared_parent_rejected =
                        self.diag.invalid_shared_parent_rejected.saturating_add(1);
                    if (ped_flags & pop_pflag::SEATED_COMPACT) != 0 {
                        continue;
                    }
                    ped_flags &= !(pop_pflag::PARENT_SHARED_VEH | pop_pflag::IN_VEH | pop_pflag::SEATED_COMPACT);
                    ped_veh_net_id = 0;
                    ped_seat = 0;
                    false
                }
            } else {
                false
            };
            let linked_veh = if parent_is_shared {
                Some(ped_veh_net_id)
            } else if ped_veh_net_id != 0 {
                self.owner_to_canon.get(&(owner_id, true, ped_veh_net_id as u16)).copied()
            } else {
                None
            };
            // Resolve `SEATED_COMPACT` ped coordinates from parent vehicle so cell & scope checks stay exact.
            // If a compact update arrives before its parent vehicle registers (e.g. under packet loss),
            // preserve the ped's last known coordinates or defer registration until a full keyframe arrives.
            let (mut pos, mut vel, mut heading) = (p.pos, p.vel, p.heading);
            if (ped_flags & pop_pflag::SEATED_COMPACT) != 0 {
                let mut resolved = false;
                if parent_is_shared {
                    if let Some(sv) = self.vehicles.get(ped_veh_net_id) {
                        pos = sv.pos;
                        vel = sv.vel;
                        heading = sv.rot[2];
                        resolved = true;
                    }
                } else if let Some(vid) = linked_veh
                    && let Some(pv) = self.zones.entity(vid)
                {
                    pos = pv.pos;
                    vel = pv.vel;
                    heading = pv.heading;
                    resolved = true;
                }
                if !resolved {
                    if let Some(&old_id) = self.owner_to_canon.get(&key)
                        && let Some(prev_ent) = self.zones.entity(old_id)
                    {
                        pos = prev_ent.pos;
                        vel = prev_ent.vel;
                        heading = prev_ent.heading;
                    } else {
                        continue;
                    }
                }
            }
            if let Some(&old_id) = self.owner_to_canon.get(&key)
                && self.pop_ped_meta.get(&old_id).is_some_and(|prev| {
                    (p.model_hash != 0 && prev.model_hash != 0 && prev.model_hash != p.model_hash)
                        || (p.entity_gen != 0 && prev.entity_gen != 0 && prev.entity_gen != p.entity_gen)
                })
            {
                self.diag.identity_resets = self.diag.identity_resets.saturating_add(1);
                self.zones.remove_entity(owner_id, old_id);
                self.forget_population_id(old_id);
            }
            let mut canon = None;
            if let Some(&id) = self.owner_to_canon.get(&key) {
                if self.zones.update_entity(owner_id, id, pos, vel, heading, linked_veh, ped_seat, in_combat, now_ms) {
                    self.zones.update_entity_meta(id, p.entity_gen, ped_flags, parent_is_shared, p.model_hash);
                    canon = Some(id);
                } else {
                    self.zones.remove_entity(owner_id, id);
                    self.forget_population_id(id);
                }
            }
            if canon.is_none()
                && self.pop_profile.is_full()
                && let Some(adopted_id) = self.zones.adopt_handover_entity(
                    owner_id,
                    false,
                    Some(WorldEntityId::from(p.net_id)),
                    p.model_hash,
                    pos,
                    now_ms,
                )
            {
                self.zones.update_entity(owner_id, adopted_id, pos, vel, heading, linked_veh, ped_seat, in_combat, now_ms);
                self.zones.update_entity_meta(adopted_id, p.entity_gen, ped_flags, parent_is_shared, p.model_hash);
                self.owner_to_canon.insert(key, adopted_id);
                self.canon_to_owner.insert(adopted_id, key);
                self.canon_is_veh.remove(&adopted_id);
                canon = Some(adopted_id);
            }
            if canon.is_none() && p.model_hash != 0 {
                let spec = WorldEntitySpec {
                    entity_gen: p.entity_gen,
                    kind,
                    model: p.model_hash,
                    pos,
                    vel,
                    heading,
                    vehicle_net_id: linked_veh,
                    parent_is_shared_veh: parent_is_shared,
                    seat_index: ped_seat,
                    in_combat,
                    flags: ped_flags,
                };
                canon = self.zones.register_entity(owner_id, spec, now_ms).inspect(|&id| {
                    self.owner_to_canon.insert(key, id);
                    self.canon_to_owner.insert(id, key);
                    self.canon_is_veh.remove(&id);
                });
            }
            if let Some(id) = canon {
                let mut stored = p;
                stored.net_id = id as u16;
                stored.flags = ped_flags & !pop_pflag::SEATED_COMPACT;
                stored.seat = ped_seat;
                stored.pos = pos;
                stored.vel = vel;
                stored.heading = heading;
                stored.veh_net_id = if parent_is_shared {
                    ped_veh_net_id
                } else {
                    linked_veh.unwrap_or(0)
                };
                if stored.model_hash == 0
                    && let Some(prev) = self.pop_ped_meta.get(&id)
                {
                    stored.model_hash = prev.model_hash;
                }
                self.pop_ped_meta.insert(id, stored);
                self.sync_global_ped(id, now_ms);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_pop_presence_manifest(
        &mut self,
        owner_id: u8,
        pop_epoch: u32,
        manifest_seq: u16,
        is_veh: bool,
        chunk_idx: u8,
        chunk_count: u8,
        entries: &[(u16, u16)],
        now_ms: u64,
    ) {
        if !self.can_publish_world_pop(owner_id) {
            return;
        }
        // Immediately refresh liveness for every entity present in this fragment so losing
        // another fragment never causes an entity to hit `POP_ORPHAN_LEASE_MS`.
        for &(local_id, entity_gen) in entries {
            if let Some(&canon_id) = self.owner_to_canon.get(&(owner_id, is_veh, local_id)) {
                let gen_ok = entity_gen == 0
                    || self
                        .zones
                        .entity(canon_id)
                        .is_some_and(|e| e.entity_gen == 0 || e.entity_gen == entity_gen);
                if gen_ok {
                    self.zones.touch_manifest_presence(canon_id, now_ms);
                }
            }
        }
        let ingest = {
            let Some(peer) = self.peers.get_mut(&owner_id) else {
                return;
            };
            peer.uses_manifests = true;
            let asm = if is_veh { &mut peer.veh_manifest_asm } else { &mut peer.ped_manifest_asm };
            asm.ingest(pop_epoch, manifest_seq, chunk_idx, chunk_count, entries)
        };
        if let ManifestIngest::Complete(all_entries) = ingest {
            let mut present_canon = BTreeSet::new();
            for (local_id, entity_gen) in all_entries {
                if let Some(&canon_id) = self.owner_to_canon.get(&(owner_id, is_veh, local_id)) {
                    let gen_ok = entity_gen == 0
                        || self
                            .zones
                            .entity(canon_id)
                            .is_some_and(|e| e.entity_gen == 0 || e.entity_gen == entity_gen);
                    if gen_ok {
                        present_canon.insert(canon_id);
                    }
                }
            }
            for expired_id in self.zones.complete_manifest_check(owner_id, is_veh, &present_canon, now_ms) {
                self.forget_population_id(expired_id);
            }
            self.sync_detached_occupants();
        }
    }

    #[cfg(test)]
    fn handle_owner_pop_despawn(&mut self, owner_id: u8, peds: &[u16], vehicles: &[u16]) {
        self.handle_owner_pop_despawn_pkt(owner_id, None, None, peds, vehicles, self.now_ms());
    }

    fn handle_owner_pop_despawn_pkt(
        &mut self,
        owner_id: u8,
        pkt_num: Option<u32>,
        rel_seq: Option<u32>,
        peds: &[u16],
        vehicles: &[u16],
        now_ms: u64,
    ) {
        for &local_id in peds {
            if let Some(peer) = self.peers.get_mut(&owner_id)
                && !peer.accept_pop_despawn_pkt(false, local_id, pkt_num, now_ms)
            {
                continue;
            }
            if let Some(canon) = self.owner_to_canon.remove(&(owner_id, false, local_id)) {
                self.zones.remove_entity(owner_id, canon);
                self.forget_population_id(canon);
            }
        }
        for &local_id in vehicles {
            if let Some(peer) = self.peers.get_mut(&owner_id) {
                if !peer.accept_pop_despawn_pkt(true, local_id, pkt_num, now_ms) {
                    continue;
                }
                peer.record_pop_veh_despawn_rel(local_id, rel_seq, now_ms);
            }
            self.pop_veh_looks_pending.remove(&(owner_id, local_id));
            self.pop_veh_damage_pending.remove(&(owner_id, local_id));
            if let Some(canon) = self.owner_to_canon.remove(&(owner_id, true, local_id)) {
                self.zones.remove_entity(owner_id, canon);
                self.forget_population_id(canon);
            }
        }
        self.sync_detached_occupants();
    }

    fn sync_global_veh(&mut self, canon_id: WorldEntityId, now_ms: u64) {
        if !self.pop_profile.is_full() {
            return;
        }
        let (Some(ent), Some(&v)) = (self.zones.entity(canon_id), self.pop_veh_meta.get(&canon_id)) else {
            return;
        };
        let model_hash = if v.model_hash != 0 { v.model_hash } else { ent.model };
        let entry = GlobalPopEntry {
            net_id: canon_id as u16,
            entity_gen: ent.entity_gen.max(v.entity_gen).max(1),
            owner_id: ent.owner_id,
            kind: v.kind as u8,
            sub_kind: v.veh_kind as u8,
            pop_type: v.pop_type,
            flags: v.flags,
            model_hash,
            veh_net_id: 0,
            pos: ent.pos,
            heading: ent.heading,
        };
        let critical = matches!(v.kind, PopVehKind::MissionLocked | PopVehKind::Police);
        self.global_pop.upsert_veh(entry, ent.speed_xy(), critical, now_ms);
    }

    fn sync_global_ped(&mut self, canon_id: WorldEntityId, now_ms: u64) {
        if !self.pop_profile.is_full() {
            return;
        }
        let (Some(ent), Some(&p)) = (self.zones.entity(canon_id), self.pop_ped_meta.get(&canon_id)) else {
            return;
        };
        let model_hash = if p.model_hash != 0 { p.model_hash } else { ent.model };
        let entry = GlobalPopEntry {
            net_id: canon_id as u16,
            entity_gen: ent.entity_gen.max(p.entity_gen).max(1),
            owner_id: ent.owner_id,
            kind: p.kind as u8,
            sub_kind: p.seat as u8,
            pop_type: 0,
            flags: p.flags & !pop_pflag::SEATED_COMPACT,
            model_hash,
            veh_net_id: p.veh_net_id,
            pos: ent.pos,
            heading: ent.heading,
        };
        let critical = matches!(p.kind, PopPedKind::MissionHostile | PopPedKind::Police | PopPedKind::Combat)
            || ent.in_combat;
        self.global_pop.upsert_ped(entry, ent.speed_xy(), critical, now_ms);
    }

    fn clear_ped_meta_vehicle_links(&mut self, ped_ids: &[WorldEntityId]) {
        let now_ms = self.now_ms();
        for &pid in ped_ids {
            if let Some(meta) = self.pop_ped_meta.get_mut(&pid) {
                meta.veh_net_id = 0;
                meta.seat = 0;
                meta.flags &= !(pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH | pop_pflag::SEATED_COMPACT);
            }
            self.sync_global_ped(pid, now_ms);
        }
        self.diag.reciprocal_occupant_detaches =
            self.diag.reciprocal_occupant_detaches.saturating_add(ped_ids.len() as u64);
    }

    fn sync_detached_occupants(&mut self) {
        let detached = self.zones.take_detached_occupants();
        if !detached.is_empty() {
            self.clear_ped_meta_vehicle_links(&detached);
        }
    }

    fn detach_shared_vehicle_occupants(&mut self, shared_veh_net_id: u32) {
        let detached = self.zones.detach_vehicle_occupants(shared_veh_net_id, true);
        if !detached.is_empty() {
            self.clear_ped_meta_vehicle_links(&detached);
        }
    }

    fn forget_population_id(&mut self, id: WorldEntityId) {
        let reason = self.zones.despawn_reason_for(id);
        self.forget_population_id_with_reason(id, reason);
    }

    fn forget_population_id_with_reason(&mut self, id: WorldEntityId, reason: u8) {
        let was_veh = self.pop_veh_meta.contains_key(&id) || self.canon_is_veh.contains(&id);
        if let Some(key) = self.canon_to_owner.remove(&id) {
            self.owner_to_canon.remove(&key);
            if key.1 {
                self.pop_veh_looks_pending.remove(&(key.0, key.2));
                self.pop_veh_damage_pending.remove(&(key.0, key.2));
            }
        }
        self.pop_ped_meta.remove(&id);
        self.pop_veh_meta.remove(&id);
        self.pop_veh_looks.remove(&id);
        self.pop_veh_damage.remove(&id);
        if self.pop_profile.is_full() {
            if was_veh {
                self.global_pop.remove_veh(id as u16, reason);
            } else {
                self.global_pop.remove_ped(id as u16, reason);
            }
        }
        // Keep canon_is_veh until previously subscribed clients receive despawns.
    }

    // Cell ownership can migrate during a cutscene, pause, pool pressure, or solo split, and
    // stale players leave the zone before the connection times out. Local IDs cannot migrate to
    // another game. Retire every stale mapping (including entities in cells outside the active
    // neighborhood and pending vehicle look/damage entries) so a resumed publisher registers fresh.
    fn reconcile_population_ids(&mut self, now_ms: u64) {
        let mut handovers: Vec<WorldEntityId> = Vec::new();
        let mut retired: Vec<(WorldEntityId, Option<u8>)> = Vec::new();
        for (&id, &(source, _, _)) in &self.canon_to_owner {
            let ent = self.zones.entity(id);
            let current = ent.map(|e| e.owner_id);
            let cell_taken = ent
                .and_then(|e| self.zones.assignment(e.cell()))
                .is_some_and(|a| a.owner_id != source);
            let lost_authority = current != Some(source)
                || cell_taken
                || !self.can_publish_world_pop(source);
            if !lost_authority {
                continue;
            }
            if ent.is_some_and(|e| e.handover_until_ms.is_some_and(|u| now_ms < u)) {
                handovers.push(id);
            } else {
                retired.push((id, current));
            }
        }
        // A disconnect drops both local ID maps before the zone election. The election
        // can reassign the canonical entity even when the successor is now Solo.
        // Reconcile those unbound records too, retaining only an active adoption lease.
        for &id in self.pop_ped_meta.keys().chain(self.pop_veh_meta.keys()) {
            if self.canon_to_owner.contains_key(&id) {
                continue;
            }
            let ent = self.zones.entity(id);
            if ent.is_some_and(|e| e.handover_until_ms.is_some_and(|u| now_ms < u)) {
                handovers.push(id);
            } else {
                retired.push((id, ent.map(|e| e.owner_id)));
            }
        }
        // Under spatial-handover grace (`Full` profile), unlink old owner's local ID while
        // preserving the canonical entity & metadata until the new owner adopts it or grace expires.
        for id in handovers {
            if let Some(key) = self.canon_to_owner.remove(&id) {
                self.owner_to_canon.remove(&key);
            }
            if self.pop_veh_meta.contains_key(&id) {
                self.sync_global_veh(id, now_ms);
            } else if self.pop_ped_meta.contains_key(&id) {
                self.sync_global_ped(id, now_ms);
            }
        }
        for (id, current) in retired {
            if let Some(owner) = current {
                self.zones.remove_entity(owner, id);
            }
            self.forget_population_id(id);
        }
        self.sync_detached_occupants();
        self.owner_to_canon.retain(|_, cid| self.canon_to_owner.contains_key(cid));
        let full = self.pop_profile.is_full();
        let profile_on = self.pop_profile != PopProfile::Off;
        self.pop_veh_looks_pending
            .retain(|&(o, _), _| profile_on && if full { self.zones.owns_any_cell(o) } else { self.zones.owns_any_shared_cell(o) });
        self.pop_veh_damage_pending
            .retain(|&(o, _), _| profile_on && if full { self.zones.owns_any_cell(o) } else { self.zones.owns_any_shared_cell(o) });
    }

    fn purge_owner_pop_entities(&mut self, owner_id: u8) {
        for id in self.zones.remove_owner_entities(owner_id) {
            self.forget_population_id(id);
        }
        self.sync_detached_occupants();
        self.owner_to_canon.retain(|&(o, _, _), _| o != owner_id);
        self.pop_veh_looks_pending.retain(|&(o, _), _| o != owner_id);
        self.pop_veh_damage_pending.retain(|&(o, _), _| o != owner_id);
    }

    fn pump_world_population(&mut self, now_ms: u64) {
        // Expire unadopted spatial-handover remnants (`2,500 ms` grace) with `MIGRATION_RETIRED`.
        for expired_id in self.zones.prune_expired_handovers(now_ms) {
            self.forget_population_id(expired_id);
        }
        // Under `Full` profile, entities survive up to `POP_ORPHAN_LEASE_MS` (`20 s`) so waiting for
        // rotation turns never causes disappearances; legacy profiles keep `POP_ENTITY_STALE_MS`.
        let stale_limit = if self.pop_profile.is_full() { POP_ORPHAN_LEASE_MS } else { POP_ENTITY_STALE_MS };
        let keyframe_ms = if self.pop_profile.is_full() { POP_FULL_KEYFRAME_MS } else { POP_KEYFRAME_MS };
        for stale_id in self.zones.prune_stale_entities(now_ms, stale_limit) {
            self.forget_population_id(stale_id);
        }
        self.sync_detached_occupants();

        let pop_epoch = self.zones.pop_epoch();
        let peer_info: Vec<(u8, SocketAddr, [f32; 3])> = self
            .peers
            .values()
            .filter(|p| p.welcome_acked)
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
            let mut despawns_by_reason: BTreeMap<u8, (Vec<u16>, Vec<u16>)> = BTreeMap::new();
            let mut spawn_veh_looks: Vec<ReliableMsg> = Vec::new();
            let mut spawn_veh_damages: Vec<ReliableMsg> = Vec::new();

            for op in ops {
                match op {
                    WorldWireOp::Spawn(e) => {
                        if e.kind.is_vehicle() {
                            if let Some(&meta) = self.pop_veh_meta.get(&e.id) {
                                let mut v = meta;
                                v.priority_tier = e.priority_tier;
                                out_vehs.push(v);
                            }
                            if let Some(cache) = self.pop_veh_looks.get(&e.id) {
                                spawn_veh_looks.extend(cache.replay_chunks());
                            }
                            if let Some(&damage) = self.pop_veh_damage.get(&e.id) {
                                spawn_veh_damages.push(ReliableMsg::VehicleDamage {
                                    is_pop: true,
                                    net_id: u32::from(e.id as u16),
                                    damage,
                                });
                            }
                        } else if let Some(&meta) = self.pop_ped_meta.get(&e.id) {
                            let mut p = meta;
                            p.priority_tier = e.priority_tier;
                            p.flags &= !pop_pflag::SEATED_COMPACT;
                            out_peds.push(p);
                        }
                    }
                    WorldWireOp::Update { id, pos, vel, heading, vehicle_net_id, seat_index, in_combat, .. } => {
                        let tier = self.zones.entity(id).map_or(0, |e| e.priority_tier);
                        if let Some(&meta) = self.pop_veh_meta.get(&id) {
                            let mut v = meta;
                            v.pos = pos;
                            v.vel = vel;
                            v.rot[2] = heading;
                            v.priority_tier = tier;
                            if !self.zones.model_due(pid, id, now_ms, keyframe_ms) {
                                v.model_hash = 0;
                            }
                            out_vehs.push(v);
                        } else if let Some(&meta) = self.pop_ped_meta.get(&id) {
                            let mut p = meta;
                            p.pos = pos;
                            p.vel = vel;
                            p.heading = heading;
                            p.priority_tier = tier;
                            p.veh_net_id = vehicle_net_id.unwrap_or(0);
                            p.seat = seat_index;
                            if in_combat {
                                p.flags |= pop_pflag::COMBAT;
                            }
                            let model_due = self.zones.model_due(pid, id, now_ms, keyframe_ms);
                            if !model_due {
                                p.model_hash = 0;
                            }
                            if !model_due && p.veh_net_id != 0 && (p.flags & pop_pflag::IN_VEH) != 0 && self.pop_profile.is_full() {
                                p.flags |= pop_pflag::SEATED_COMPACT;
                            } else {
                                p.flags &= !pop_pflag::SEATED_COMPACT;
                            }
                            out_peds.push(p);
                        }
                    }
                    WorldWireOp::Despawn { id } => {
                        let is_veh = self.canon_is_veh.contains(&id)
                            || self.pop_veh_meta.contains_key(&id)
                            || self.canon_to_owner.get(&id).is_some_and(|&(_, iv, _)| iv);
                        let reason = self.zones.despawn_reason_for(id);
                        let entry = despawns_by_reason.entry(reason).or_default();
                        if is_veh {
                            entry.1.push(id as u16);
                        } else {
                            entry.0.push(id as u16);
                        }
                    }
                }
            }

            // Emit chunked PopDespawn frames (unlimited total IDs, <= 128 per frame) on the Control Lane.
            for (reason, (despawn_peds, despawn_vehs)) in despawns_by_reason {
                for msg in pop_despawn_chunks(pop_epoch, reason, &despawn_peds, &despawn_vehs) {
                    self.queue_reliable(pid, &msg);
                }
            }
            for dmg_msg in &spawn_veh_damages {
                self.queue_reliable(pid, dmg_msg);
            }
            // Route bulk world-vehicle appearances through the priority-paced Cosmetic Lane!
            for look_msg in &spawn_veh_looks {
                self.queue_cosmetic_reliable(pid, look_msg);
            }
            // Flush PopDespawn and spawn damage BEFORE unreliable Pop*Batch packets so
            // despawns always carry lower packet numbers than subsequent spawns/updates.
            if !out_vehs.is_empty() || !out_peds.is_empty() {
                self.flush_reliable_peer(pid, now_ms);
            }
            // Send vehicles BEFORE peds so linked occupants always see their vehicle first.
            if !out_vehs.is_empty() {
                let seq = self.pop_batch_seq;
                self.pop_batch_seq = self.pop_batch_seq.wrapping_add(1);
                for batch in pop_veh_batches(pop_epoch, cx, cy, seq, &out_vehs) {
                    self.send_unreliable_to(addr, &batch);
                }
            }
            if !out_peds.is_empty() {
                let seq = self.pop_batch_seq;
                self.pop_batch_seq = self.pop_batch_seq.wrapping_add(1);
                for batch in pop_ped_batches(pop_epoch, cx, cy, seq, &out_peds) {
                    self.send_unreliable_to(addr, &batch);
                }
            }
        }

        // Wire v30 Global Active replication (`PopProfile::Full`, Option A):
        // Pump paged catch-up, live births, generation-fenced despawns, and distance-only LOD
        // compact deltas to EVERY `welcome_acked` client (Owners, Mirrors, AND Solo peers!).
        if self.pop_profile.is_full() {
            let global_peers: Vec<_> = self
                .peers
                .values()
                .filter(|p| p.welcome_acked)
                .map(|p| {
                    let (pos, vel) = p.latest_state.map_or(([0.0; 3], [0.0; 3]), |s| (s.pos, s.vel));
                    let mirror_full_kinematics = p
                        .last_zone
                        .is_some_and(|(_, _, owner_id, _, solo, _)| !solo && owner_id != p.id);
                    (p.id, p.addr, pos, vel, mirror_full_kinematics)
                })
                .collect();
            for (pid, addr, pos, vel, mirror_full_kinematics) in global_peers {
                let out = self.global_pop.plan_peer_tick(pid, pos, vel, mirror_full_kinematics, now_ms);
                if !out.reliable_despawns.is_empty() {
                    for msg in &out.reliable_despawns {
                        self.queue_reliable(pid, msg);
                    }
                    self.flush_reliable_peer(pid, now_ms);
                }
                for msg in &out.unreliable {
                    self.send_unreliable_to(addr, msg);
                }
            }
        }

        self.canon_is_veh.retain(|&eid| self.pop_veh_meta.contains_key(&eid) || self.zones.any_recipient_knows(eid));
        self.zones.prune_despawn_reasons();
        self.pop_veh_looks_pending.retain(|_, c| now_ms.saturating_sub(c.updated_ms) <= POP_ENTITY_STALE_MS);
        self.pop_veh_damage_pending.retain(|_, &mut (_, ms)| now_ms.saturating_sub(ms) <= POP_ENTITY_STALE_MS);
        let tombstone_ttl = if self.pop_profile.is_full() { POP_ORPHAN_LEASE_MS * 2 } else { POP_ENTITY_STALE_MS * 2 };
        for peer in self.peers.values_mut() {
            peer.pop_ped_pkt.retain(|_, &mut (_, ms)| now_ms.saturating_sub(ms) <= tombstone_ttl);
            peer.pop_veh_pkt.retain(|_, &mut (_, ms)| now_ms.saturating_sub(ms) <= tombstone_ttl);
            peer.pop_veh_despawn_rel_seq.retain(|_, &mut (_, ms)| now_ms.saturating_sub(ms) <= tombstone_ttl);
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
        let Some(&(mapped_owner, mapped_is_veh, owner_local_id)) = self.canon_to_owner.get(&canon_id) else {
            return;
        };
        if mapped_owner != owner_id || mapped_is_veh != is_vehicle {
            return;
        }
        self.queue_reliable(
            owner_id,
            &ReliableMsg::PopEntityImpact { is_vehicle, net_id: owner_local_id, damage, weapon, bone, at },
        );
    }

    fn handle_activity_cmd(&mut self, sender_id: u8, action: u8, kind: u8, param: u16, now_ms: u64) {
        if action == activity::ACTION_CLAIM_SIM_OWNER {
            let claim = param != 0;
            let was_sim_owner = self.peers.get(&sender_id).is_some_and(|p| p.sim_owner);
            let mut has_real = false;
            if let Some(peer) = self.peers.get_mut(&sender_id) {
                peer.sim_owner = claim;
                has_real = peer.has_real_engine();
            }
            self.zones.set_priority_owner(sender_id, claim);
            let wanted_change = if claim {
                self.wanted.set_engine_capable(sender_id, true)
            } else if was_sim_owner && !has_real {
                self.wanted.detach_participation(sender_id)
            } else {
                None
            };
            if let Some((level, epoch)) = wanted_change {
                self.logger.log(&format!(
                    "party wanted level -> {level} (epoch {epoch}, after player #{sender_id} sim-owner release)"
                ));
                self.broadcast_reliable(&ReliableMsg::WantedLevel { level, epoch });
            }
            if !claim && was_sim_owner {
                self.purge_owner_pop_entities(sender_id);
            }
            self.logger.log(&format!("player #{sender_id} sim-owner -> {claim}"));
            self.step_zones(now_ms);
            return;
        }
        if action == activity::ACTION_START && self.story.blocks_activity_start() {
            self.logger.log(&format!(
                "activity start from player #{sender_id} ignored while story phase is {}",
                self.story.phase().name()
            ));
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
        let mut persist_needed = false;
        for fx in effects {
            match fx {
                ActivityEffect::BroadcastSnapshot(snap) => {
                    if matches!(self.activities.phase(), crate::activities::ActivityPhase::Completed { .. }) {
                        persist_needed = true;
                    }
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
        if persist_needed {
            self.save_persisted_state();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_run_on_same_endpoint_resends_world_without_losing_role_or_vehicle() {
        use std::{cell::RefCell, io};
        #[derive(Default)]
        struct Capture(RefCell<Vec<Vec<u8>>>);
        impl coop_proto::transport::Datagram for Capture {
            fn send_to(&self, bytes: &[u8], _: SocketAddr) -> io::Result<usize> {
                self.0.borrow_mut().push(bytes.to_vec());
                Ok(bytes.len())
            }
            fn recv_from(&self, _: &mut [u8]) -> io::Result<(usize,SocketAddr)> {
                Err(io::ErrorKind::WouldBlock.into())
            }
        }
        let bind = SocketAddr::from(([127,0,0,1],10000));
        let addr = SocketAddr::from(([127,0,0,1],10001));
        let cfg = ServerConfig {
            bind, secret:"test".into(), max_players:2, clock_hour:12, clock_min:0,
            clock_scale:1., weather:"CLEAR".into(), pop_profile:PopProfile::Medium, log_path:None,
        };
        let mut server = Server::with_transport(&cfg, Capture::default(), bind).unwrap();
        let key = Key::from_secret(&cfg.secret);
        let hello = |run,number| {
            let msg = ReliableMsg::Hello {client_ver:VERSION, name:"Guest".into(), requested_role:Protagonist::Secondary};
            let mut channel = ReliableChannel::new();
            channel.enqueue(msg.kind(), encode_reliable_payload(&msg));
            seal_reliable(&key,0,run,number,&channel.poll_sends(0)[0])
        };
        server.handle_datagram(addr,&hello(10,1));
        let id = server.addr_to_id[&addr];
        server.handle_register(id,77,12345,VehicleKind::Ground,[1.,2.,3.],0.,0);
        server.flush_reliable(0);
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(addr,&hello(11,1));
        server.flush_reliable(10);
        let packets = server.socket.0.take();
        let messages: Vec<_> = packets.iter().filter_map(|raw| match open_packet(&key,raw).unwrap().1 {
            Packet::Reliable {msg,..} => Some(msg),
            _=>None,
        }).collect();
        assert!(messages.iter().any(|m| matches!(m,ReliableMsg::Welcome {player_id,assigned_role:Protagonist::Secondary,..} if *player_id==id)));
        assert!(messages.iter().any(|m| matches!(m,ReliableMsg::VehicleSpawned {model:12345,..})));
        assert_eq!(server.peers.len(),1);
        server.handle_datagram(addr,&hello(10,2));
        server.flush_reliable(20);
        assert!(server.socket.0.borrow().is_empty(), "delayed hello from retired run");
    }

    #[test]
    fn world_pop_capability_is_explicit_and_name_independent() {
        // Non-population guests (unknown pools, script_veh_cap=0, sim_owner=false) are ineligible
        // regardless of player name (QABot, TestBot, Guest, etc.).
        assert!(!can_own_world_population(POOL_PCT_UNKNOWN, POOL_PCT_UNKNOWN, 0, false));
        assert!(!has_real_engine_telemetry(POOL_PCT_UNKNOWN, POOL_PCT_UNKNOWN, 0));
        assert!(!has_real_engine_telemetry(POOL_PCT_UNKNOWN, 40, 0));
        // Explicit sim_owner (Simulate Open World / mirror-host / full-pop) grants capability
        // without claiming real-engine attachment.
        assert!(can_own_world_population(POOL_PCT_UNKNOWN, POOL_PCT_UNKNOWN, 0, true));
        assert!(!has_real_engine_telemetry(POOL_PCT_UNKNOWN, POOL_PCT_UNKNOWN, 0));
        // Live engine telemetry (script_veh_cap > 0 or both ped & veh pools known) grants real-engine capability.
        assert!(has_real_engine_telemetry(81, 52, 100));
        assert!(can_own_world_population(81, 52, 100, false));
        assert!(has_real_engine_telemetry(35, 30, 0));
        assert!(can_own_world_population(35, 30, 0, false));
        assert!(has_real_engine_telemetry(POOL_PCT_UNKNOWN, POOL_PCT_UNKNOWN, 100));
        assert!(can_own_world_population(POOL_PCT_UNKNOWN, POOL_PCT_UNKNOWN, 100, false));
    }

    #[derive(Default)]
    struct TestCapture(std::cell::RefCell<Vec<(SocketAddr, Vec<u8>)>>);

    impl coop_proto::transport::Datagram for TestCapture {
        fn send_to(&self, bytes: &[u8], target: SocketAddr) -> std::io::Result<usize> {
            self.0.borrow_mut().push((target, bytes.to_vec()));
            Ok(bytes.len())
        }
        fn recv_from(&self, _: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
            Err(std::io::ErrorKind::WouldBlock.into())
        }
    }

    fn test_server(max_players: u8) -> (Server<TestCapture>, Key) {
        let bind = SocketAddr::from(([127, 0, 0, 1], 10000));
        let cfg = ServerConfig {
            bind,
            secret: "test".into(),
            max_players,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Medium,
            log_path: None,
        };
        let key = Key::from_secret(&cfg.secret);
        let srv = Server::with_transport(&cfg, TestCapture::default(), bind).unwrap();
        (srv, key)
    }

    fn sealed_hello(key: &Key, run: u32, pkt_num: u32, name: &str, role: Protagonist) -> Vec<u8> {
        let msg = ReliableMsg::Hello { client_ver: VERSION, name: name.into(), requested_role: role };
        let mut ch = ReliableChannel::new();
        ch.enqueue(msg.kind(), encode_reliable_payload(&msg));
        seal_reliable(key, 0, run, pkt_num, &ch.poll_sends(0)[0])
    }

    fn mk_pop_veh(net_id: u16, model_hash: u64, pos: [f32; 3]) -> PopVehState {
        PopVehState {
            net_id,
            entity_gen: 1,
            kind: PopVehKind::Ambient,
            veh_kind: VehicleKind::Ground,
            priority_tier: 0,
            pop_type: 5,
            model_hash,
            look_hash: 0,
            pos,
            vel: [0.0; 3],
            rot: [0.0; 3],
            steer_i8: 0,
            flags: coop_proto::vflag::ENGINE_ON,
        }
    }

    fn mk_pop_ped(net_id: u16, model_hash: u64, pos: [f32; 3]) -> PopPedState {
        PopPedState {
            net_id,
            entity_gen: 1,
            kind: PopPedKind::Ambient,
            priority_tier: 0,
            model_hash,
            pos,
            vel: [0.0; 3],
            heading: 0.0,
            health: 200,
            weapon: 0,
            variation_hash: 0,
            flags: 0,
            veh_net_id: 0,
            seat: 0,
        }
    }

    fn decode_sent_for(server: &Server<TestCapture>, key: &Key, addr: SocketAddr) -> Vec<(coop_proto::seal::Header, Packet)> {
        server
            .socket
            .0
            .borrow()
            .iter()
            .filter(|(dst, _)| *dst == addr)
            .map(|(_, raw)| open_packet(key, raw).unwrap())
            .collect()
    }

    #[test]
    fn stale_population_and_pending_meta_are_purged_after_ownership_transfer() {
        let (mut server, key) = test_server(3);
        let a1 = SocketAddr::from(([127, 0, 0, 1], 10001));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 10002));
        let a3 = SocketAddr::from(([127, 0, 0, 1], 10003));
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        server.handle_datagram(a3, &sealed_hello(&key, 30, 1, "Mirror", Protagonist::Any));
        let (id1, id2, id3) = (server.addr_to_id[&a1], server.addr_to_id[&a2], server.addr_to_id[&a3]);

        // Place all 3 peers near the east edge of cell (0,0) so (2,0) is outside the 3x3 neighborhood.
        let p_state = |pos, flags| PlayerState { model_key: 100, pos, flags, ..PlayerState::default() };
        server.handle_unreliable(a1, UnreliableMsg::PlayerState(p_state([120.0, 60.0, 3.0], 0)), 1_000);
        server.handle_unreliable(a2, UnreliableMsg::PlayerState(p_state([124.0, 60.0, 3.0], 0)), 1_000);
        server.handle_unreliable(a3, UnreliableMsg::PlayerState(p_state([125.0, 60.0, 3.0], 0)), 1_000);
        server.step_zones(1_000);
        assert_eq!(server.zones.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, id1);

        // Owner #1 publishes an in-cell car (10), an out-of-neighborhood car (11 at x=260 in cell (2,0)),
        // an in-cell ped (20), plus look/damage for car 10 and pending look/damage for car 12.
        server.handle_pop_veh_batch(
            id1,
            &[mk_pop_veh(10, 1010, [122.0, 60.0, 3.0]), mk_pop_veh(11, 1011, [260.0, 60.0, 3.0])],
            1_050,
        );
        server.handle_pop_ped_batch(id1, &[mk_pop_ped(20, 2020, [122.0, 61.0, 3.0])], 1_050);
        let dmg = VehicleDamageState { engine_hp: 700, tyre_burst_mask: 0x3, ..VehicleDamageState::default() };
        server.handle_vehicle_appearance(id1, true, 10, coop_proto::VEH_LOOK_FULL, 0xaa, 0, 1, vec![1, 2]);
        server.handle_vehicle_damage(id1, true, 10, dmg);
        server.handle_vehicle_appearance(id1, true, 12, coop_proto::VEH_LOOK_FULL, 0xbb, 0, 1, vec![3, 4]);
        server.handle_vehicle_damage(id1, true, 12, dmg);
        assert_eq!(server.owner_to_canon.len(), 3);
        assert_eq!(server.pop_veh_looks_pending.len(), 1);
        assert_eq!(server.pop_veh_damage_pending.len(), 1);

        // Ramp all 3 entities onto Mirror #3 (2 vehicles + 1 ped).
        server.pump_world_population(1_100);
        server.pump_world_population(1_600);
        assert_eq!(server.zones.recipient_known_count(id3), 3);

        // Host #1 pauses -> ownership transfers to Guest #2.
        server.socket.0.borrow_mut().clear();
        server.handle_unreliable(a1, UnreliableMsg::PlayerState(p_state([120.0, 60.0, 3.0], pflag::PAUSED)), 2_000);
        server.handle_unreliable(a2, UnreliableMsg::PlayerState(p_state([124.0, 60.0, 3.0], 0)), 2_000);
        server.handle_unreliable(a3, UnreliableMsg::PlayerState(p_state([125.0, 60.0, 3.0], 0)), 2_000);
        server.step_zones(2_000);
        assert_eq!(server.zones.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, id2);

        // All of Host #1's entities (including cell (2,0)) and pending look/damage must be retired immediately.
        assert!(server.owner_to_canon.is_empty(), "owner_to_canon leaked: {:?}", server.owner_to_canon);
        assert!(server.canon_to_owner.is_empty(), "canon_to_owner leaked: {:?}", server.canon_to_owner);
        assert!(server.pop_veh_meta.is_empty());
        assert!(server.pop_ped_meta.is_empty());
        assert!(server.pop_veh_looks.is_empty());
        assert!(server.pop_veh_damage.is_empty());
        assert!(server.pop_veh_looks_pending.is_empty());
        assert!(server.pop_veh_damage_pending.is_empty());

        // In-flight look/damage arriving from ex-owner #1 must NOT poison pending maps.
        server.handle_vehicle_appearance(id1, true, 12, coop_proto::VEH_LOOK_FULL, 0xcc, 0, 1, vec![9]);
        server.handle_vehicle_damage(id1, true, 12, dmg);
        assert!(server.pop_veh_looks_pending.is_empty());
        assert!(server.pop_veh_damage_pending.is_empty());

        // Next population pump despawns BOTH vehicles and the ped on Mirror #3 and clears canon_is_veh.
        server.pump_world_population(2_100);
        server.flush_reliable(2_100);
        let m3_despawns: Vec<(Vec<u16>, Vec<u16>)> = decode_sent_for(&server, &key, a3)
            .into_iter()
            .filter_map(|(_, pkt)| match pkt {
                Packet::Reliable { msg: ReliableMsg::PopDespawn { peds, vehicles, .. }, .. } => Some((peds, vehicles)),
                _ => None,
            })
            .collect();
        let total_peds: usize = m3_despawns.iter().map(|(p, _)| p.len()).sum();
        let total_vehs: usize = m3_despawns.iter().map(|(_, v)| v.len()).sum();
        assert_eq!((total_peds, total_vehs), (1, 2), "Mirror #3 must despawn 1 ped and 2 vehicles: {m3_despawns:?}");
        assert_eq!(server.zones.recipient_known_count(id3), 0);
        assert!(server.canon_is_veh.is_empty());

        // Host #1 unpauses and reclaims ownership -> can cleanly re-register local IDs 10, 11, 12, 20 with no stale pending look/damage.
        server.handle_unreliable(a1, UnreliableMsg::PlayerState(p_state([120.0, 60.0, 3.0], pflag::IN_MISSION)), 3_000);
        server.handle_unreliable(a2, UnreliableMsg::PlayerState(p_state([124.0, 60.0, 3.0], 0)), 3_000);
        server.handle_unreliable(a3, UnreliableMsg::PlayerState(p_state([125.0, 60.0, 3.0], 0)), 3_000);
        server.step_zones(3_000);
        assert_eq!(server.zones.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, id1);
        server.handle_pop_veh_batch(id1, &[mk_pop_veh(10, 1010, [122.0, 60.0, 3.0]), mk_pop_veh(12, 1012, [123.0, 60.0, 3.0])], 3_050);
        server.handle_pop_ped_batch(id1, &[mk_pop_ped(20, 2020, [122.0, 61.0, 3.0])], 3_050);
        assert_eq!(server.owner_to_canon.len(), 3);
        let id12 = server.owner_to_canon[&(id1, true, 12)];
        assert!(!server.pop_veh_looks.contains_key(&id12), "no stale pending look promoted");
        assert!(!server.pop_veh_damage.contains_key(&id12), "no stale pending damage promoted");
    }

    #[test]
    fn stale_population_is_purged_after_entity_state_and_peer_timeouts() {
        let (mut server, key) = test_server(2);
        let a1 = SocketAddr::from(([127, 0, 0, 1], 10001));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 10002));
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let (id1, id2) = (server.addr_to_id[&a1], server.addr_to_id[&a2]);
        let st = |x| PlayerState { model_key: 100, pos: [x, 60.0, 3.0], ..PlayerState::default() };

        // 1. Entity refresh timeout (POP_ENTITY_STALE_MS).
        server.handle_unreliable(a1, UnreliableMsg::PlayerState(st(50.0)), 1_000);
        server.handle_unreliable(a2, UnreliableMsg::PlayerState(st(52.0)), 1_000);
        server.step_zones(1_000);
        server.handle_pop_veh_batch(id1, &[mk_pop_veh(10, 1010, [55.0, 60.0, 3.0])], 1_000);
        server.handle_pop_ped_batch(id1, &[mk_pop_ped(20, 2020, [56.0, 60.0, 3.0])], 1_000);
        server.pump_world_population(1_100);
        assert_eq!(server.zones.recipient_known_count(id2), 2);
        let veh_canon = server.owner_to_canon[&(id1, true, 10)];
        let ped_canon = server.owner_to_canon[&(id1, false, 20)];

        server.socket.0.borrow_mut().clear();
        server.pump_world_population(1_000 + POP_ENTITY_STALE_MS);
        server.flush_reliable(1_000 + POP_ENTITY_STALE_MS);
        assert!(server.owner_to_canon.is_empty());
        assert!(server.canon_to_owner.is_empty());
        assert!(server.canon_is_veh.is_empty());
        let despawn = decode_sent_for(&server, &key, a2).into_iter().find_map(|(_, pkt)| match pkt {
            Packet::Reliable { msg: ReliableMsg::PopDespawn { peds, vehicles, .. }, .. } => Some((peds, vehicles)),
            _ => None,
        });
        assert_eq!(despawn, Some((vec![ped_canon as u16], vec![veh_canon as u16])));

        // Reusing a retired vehicle canonical ID for a new ped must still despawn in `peds`, not `vehicles`.
        server.canon_is_veh.insert(veh_canon);
        server.zones.set_next_entity_id_for_test(veh_canon);
        server.handle_pop_ped_batch(id1, &[mk_pop_ped(21, 2021, [56.0, 60.0, 3.0])], 5_600);
        let ped2_canon = server.owner_to_canon[&(id1, false, 21)];
        assert_eq!(ped2_canon, veh_canon, "test must force canonical id wrap-around onto prior vehicle id");
        assert!(!server.canon_is_veh.contains(&ped2_canon), "reused id for ped must clear canon_is_veh");
        server.pump_world_population(5_650);
        server.socket.0.borrow_mut().clear();
        server.handle_owner_pop_despawn(id1, &[21], &[]);
        server.pump_world_population(5_700);
        server.flush_reliable(5_700);
        let ped2_despawn = decode_sent_for(&server, &key, a2).into_iter().any(|(_, pkt)| {
            matches!(
                pkt,
                Packet::Reliable { msg: ReliableMsg::PopDespawn { peds, vehicles, .. }, .. }
                    if peds == vec![ped2_canon as u16] && vehicles.is_empty()
            )
        });
        assert!(ped2_despawn, "wrapped ped reusing old vehicle id must despawn in peds, not vehicles");
        assert!(server.canon_is_veh.is_empty());

        // 2. Owner PlayerState silence (> 5_000 ms, before 8_000 ms connection timeout).
        server.handle_unreliable(a1, UnreliableMsg::PlayerState(st(50.0)), 6_000);
        server.handle_unreliable(a2, UnreliableMsg::PlayerState(st(52.0)), 6_000);
        server.step_zones(6_000);
        server.handle_pop_veh_batch(id1, &[mk_pop_veh(10, 1010, [55.0, 60.0, 3.0])], 6_100);
        server.handle_vehicle_appearance(id1, true, 15, coop_proto::VEH_LOOK_FULL, 0xde, 0, 1, vec![7]);
        server.pump_world_population(6_200);
        assert_eq!(server.zones.recipient_known_count(id2), 1);

        // Only Guest #2 keeps sending PlayerState; Host #1 goes silent > 5_000 ms.
        server.socket.0.borrow_mut().clear();
        server.handle_unreliable(a2, UnreliableMsg::PlayerState(st(52.0)), 11_500);
        server.step_zones(11_500);
        assert!(server.owner_to_canon.is_empty(), "silent owner's mappings must be purged");
        assert!(server.canon_to_owner.is_empty());
        assert!(server.pop_veh_looks_pending.is_empty());
        server.pump_world_population(11_600);
        server.flush_reliable(11_600);
        assert_eq!(server.zones.recipient_known_count(id2), 0);
        assert!(decode_sent_for(&server, &key, a2).iter().any(|(_, pkt)| {
            matches!(pkt, Packet::Reliable { msg: ReliableMsg::PopDespawn { vehicles, .. }, .. } if vehicles.len() == 1)
        }));

        // Host #1 resumes sending PlayerState before 8s timeout -> can re-register local_id 10 cleanly.
        server.handle_unreliable(a1, UnreliableMsg::PlayerState(st(50.0)), 12_000);
        server.handle_unreliable(a2, UnreliableMsg::PlayerState(st(52.0)), 12_000);
        server.step_zones(12_000);
        server.handle_pop_veh_batch(id1, &[mk_pop_veh(10, 1010, [55.0, 60.0, 3.0])], 12_050);
        assert!(server.owner_to_canon.contains_key(&(id1, true, 10)));
        server.pump_world_population(12_100);
        assert_eq!(server.zones.recipient_known_count(id2), 1);

        // 3. Full peer timeout eviction (`remove_peer(..., Timeout)`).
        server.socket.0.borrow_mut().clear();
        server.remove_peer(id1, LeaveReason::Timeout);
        assert!(server.owner_to_canon.is_empty());
        assert!(server.canon_to_owner.is_empty());
        assert!(server.pop_veh_meta.is_empty());
        server.pump_world_population(12_200);
        server.flush_reliable(12_200);
        assert_eq!(server.zones.recipient_known_count(id2), 0);
        let g2_msgs: Vec<_> = decode_sent_for(&server, &key, a2)
            .into_iter()
            .filter_map(|(_, pkt)| match pkt {
                Packet::Reliable { msg, .. } => Some(msg),
                _ => None,
            })
            .collect();
        assert!(g2_msgs.iter().any(|m| matches!(m, ReliableMsg::PlayerLeft { player_id, reason: LeaveReason::Timeout } if *player_id == id1)));
        assert!(g2_msgs.iter().any(|m| matches!(m, ReliableMsg::ZoneAssignment { solo: true, .. })));
        assert!(g2_msgs.iter().any(|m| matches!(m, ReliableMsg::PopDespawn { vehicles, .. } if vehicles.len() == 1)));
    }

    #[test]
    fn same_endpoint_reconnect_replays_zone_sorted_chunks_and_gates_pop_until_ack() {
        let (mut server, key) = test_server(2);
        let a1 = SocketAddr::from(([127, 0, 0, 1], 10001));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 10002));
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let (id1, id2) = (server.addr_to_id[&a1], server.addr_to_id[&a2]);
        let st = |x| PlayerState { model_key: 100, pos: [x, 60.0, 3.0], ..PlayerState::default() };

        // Host sends 2-chunk Appearance OUT OF ORDER (chunk 1 before chunk 0) and a waypoint.
        server.handle_reliable(
            a1,
            ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x5555, chunk_idx: 1, chunk_count: 2, items: vec![(2, 20)] },
            100,
        );
        server.handle_reliable(
            a1,
            ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x5555, chunk_idx: 0, chunk_count: 2, items: vec![(1, 10)] },
            110,
        );
        server.handle_reliable(a1, ReliableMsg::Waypoint { player_id: id1, active: true, x: 80.0, y: 95.0, z: 3.0 }, 120);

        // Host registers a shared vehicle with 2-chunk look (out of order) + damage.
        server.handle_register(id1, 77, 12345, VehicleKind::Ground, [50.0, 60.0, 3.0], 0.0, 120);
        let shared_id = server.vehicles.iter().next().unwrap().net_id;
        server.handle_vehicle_appearance(id1, false, shared_id, coop_proto::VEH_LOOK_FULL, 0x7777, 1, 2, vec![200]);
        server.handle_vehicle_appearance(id1, false, shared_id, coop_proto::VEH_LOOK_FULL, 0x7777, 0, 2, vec![100]);
        let dmg = VehicleDamageState { engine_hp: 650, tyre_burst_mask: 0x5, fixed_epoch: 1, ..VehicleDamageState::default() };
        server.handle_vehicle_damage(id1, false, shared_id, dmg);

        // Couple Host and Guest in cell (0,0) and spawn Host population (vehicle + look + damage + ped).
        server.handle_unreliable(a1, UnreliableMsg::PlayerState(st(50.0)), 200);
        server.handle_unreliable(a2, UnreliableMsg::PlayerState(st(52.0)), 200);
        server.step_zones(200);
        server.handle_pop_veh_batch(id1, &[mk_pop_veh(10, 1010, [55.0, 60.0, 3.0])], 250);
        server.handle_pop_ped_batch(id1, &[mk_pop_ped(20, 2020, [56.0, 60.0, 3.0])], 250);
        server.handle_vehicle_appearance(id1, true, 10, coop_proto::VEH_LOOK_FULL, 0x8888, 0, 1, vec![300]);
        server.handle_vehicle_damage(id1, true, 10, dmg);
        server.pump_world_population(300);
        assert_eq!(server.zones.recipient_known_count(id2), 2);

        // Guest reconnects on the SAME endpoint with a fresh run (21) before timeout.
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a2, &sealed_hello(&key, 21, 1, "Guest", Protagonist::Secondary));

        let sent = decode_sent_for(&server, &key, a2);
        let rel_pkts: Vec<(u32, ReliableMsg)> = sent
            .iter()
            .filter_map(|(hdr, pkt)| match pkt {
                Packet::Reliable { msg, .. } => Some((hdr.number, msg.clone())),
                _ => None,
            })
            .collect();
        let welcome_num = rel_pkts
            .iter()
            .find_map(|(n, m)| matches!(m, ReliableMsg::Welcome { player_id, assigned_role: Protagonist::Secondary, .. } if *player_id == id2).then_some(*n))
            .expect("Welcome replayed");
        // Welcome must carry the lowest packet number of the new session (ahead of unreliable PlayerState/WorldTick).
        assert!(
            sent.iter().all(|(hdr, _)| hdr.number >= welcome_num),
            "Welcome pkt #{welcome_num} must precede unreliable snapshot packets"
        );
        // ZoneAssignment must be replayed immediately inside the initial snapshot.
        assert!(rel_pkts.iter().any(|(_, m)| matches!(m, ReliableMsg::ZoneAssignment { owner_id, solo: false, .. } if *owner_id == id1)));
        // Out-of-order 2-chunk Appearance and shared VehicleAppearance must replay sorted [0, 1].
        let app_chunks: Vec<u8> = rel_pkts
            .iter()
            .filter_map(|(_, m)| match m {
                ReliableMsg::Appearance { outfit_hash: 0x5555, chunk_idx, .. } => Some(*chunk_idx),
                _ => None,
            })
            .collect();
        assert_eq!(app_chunks, vec![0, 1], "Appearance chunks must replay complete and sorted");
        let veh_look_chunks: Vec<u8> = rel_pkts
            .iter()
            .filter_map(|(_, m)| match m {
                ReliableMsg::VehicleAppearance { is_pop: false, look_hash: 0x7777, chunk_idx, .. } => Some(*chunk_idx),
                _ => None,
            })
            .collect();
        assert_eq!(veh_look_chunks, vec![0, 1], "VehicleAppearance chunks must replay complete and sorted");
        assert!(rel_pkts.iter().any(|(_, m)| matches!(m, ReliableMsg::Waypoint { player_id, active: true, .. } if *player_id == id1)));
        assert!(rel_pkts.iter().any(|(_, m)| matches!(m, ReliableMsg::VehicleDamage { is_pop: false, net_id, damage } if *net_id == shared_id && *damage == dmg)));

        // Before Guest acknowledges Welcome in run 21, pump_world_population must NOT emit premature pop spawns.
        server.socket.0.borrow_mut().clear();
        server.pump_world_population(400);
        server.flush_reliable(400);
        let pre_ack = decode_sent_for(&server, &key, a2);
        assert!(
            !pre_ack.iter().any(|(_, p)| matches!(
                p,
                Packet::Unreliable(UnreliableMsg::PopVehBatch { .. } | UnreliableMsg::PopPedBatch { .. })
                    | Packet::Reliable {
                        msg: ReliableMsg::VehicleAppearance { is_pop: true, .. }
                            | ReliableMsg::VehicleDamage { is_pop: true, .. },
                        ..
                    }
            )),
            "must gate pop spawns/looks/damage until new run acks Welcome: {pre_ack:?}"
        );
        assert_eq!(server.zones.recipient_known_count(id2), 0);

        // Delayed packet from retired run 20 must be ignored and must NOT unlock welcome_acked.
        let old_ack = seal_unreliable(&key, id2, 20, 99, &UnreliableMsg::RelAck { ack: 1, ack_bits: 0 });
        server.handle_datagram(a2, &old_ack);
        server.pump_world_population(450);
        assert_eq!(server.zones.recipient_known_count(id2), 0);

        // Guest sends RelAck in run 21 -> unlocks population spawns, looks, and damage immediately!
        let new_ack = seal_unreliable(&key, id2, 21, 2, &UnreliableMsg::RelAck { ack: 1, ack_bits: 0 });
        server.handle_datagram(a2, &new_ack);
        server.socket.0.borrow_mut().clear();
        server.pump_world_population(500);
        server.flush_reliable(500);
        assert_eq!(server.zones.recipient_known_count(id2), 2);
        let pop_sent = decode_sent_for(&server, &key, a2);
        assert!(pop_sent.iter().any(|(_, p)| matches!(p, Packet::Unreliable(UnreliableMsg::PopVehBatch { entities, .. }) if entities.iter().any(|e| e.model_hash == 1010))));
        assert!(pop_sent.iter().any(|(_, p)| matches!(p, Packet::Unreliable(UnreliableMsg::PopPedBatch { entities, .. }) if entities.iter().any(|e| e.model_hash == 2020))));
        assert!(pop_sent.iter().any(|(_, p)| matches!(p, Packet::Reliable { msg: ReliableMsg::VehicleAppearance { is_pop: true, look_hash: 0x8888, .. }, .. })));
        assert!(pop_sent.iter().any(|(_, p)| matches!(p, Packet::Reliable { msg: ReliableMsg::VehicleDamage { is_pop: true, damage, .. }, .. } if *damage == dmg)));
    }

    #[test]
    fn repeated_outages_and_stale_previous_run_packets_are_rejected_across_resumes_and_evictions() {
        let (mut server, key) = test_server(2);
        let a1 = SocketAddr::from(([127, 0, 0, 1], 10001));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 10002));
        let a2_new_port = SocketAddr::from(([127, 0, 0, 1], 10022));
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let id2 = server.addr_to_id[&a2];
        let ack_run = |run, pkt| seal_unreliable(&key, id2, run, pkt, &UnreliableMsg::RelAck { ack: 16, ack_bits: u32::MAX });
        server.handle_datagram(a2, &ack_run(20, 2));

        let mut last_welcome_ms = decode_sent_for(&server, &key, a2)
            .into_iter()
            .find_map(|(_, p)| match p {
                Packet::Reliable { msg: ReliableMsg::Welcome { server_time_ms, .. }, .. } => Some(server_time_ms),
                _ => None,
            })
            .expect("initial Welcome");

        // 1. Six consecutive same-endpoint resumes (exceeds any small fixed-size ring):
        //    Welcome.server_time_ms must advance strictly and every retired run must stay blocked.
        for run in 21..=26u32 {
            server.socket.0.borrow_mut().clear();
            server.handle_datagram(a2, &sealed_hello(&key, run, 1, "Guest", Protagonist::Secondary));
            let w_ms = decode_sent_for(&server, &key, a2)
                .into_iter()
                .find_map(|(_, p)| match p {
                    Packet::Reliable { msg: ReliableMsg::Welcome { server_time_ms, .. }, .. } => Some(server_time_ms),
                    _ => None,
                })
                .expect("resumed Welcome");
            assert!(w_ms > last_welcome_ms, "Welcome timestamp must strictly increase: {w_ms} <= {last_welcome_ms}");
            last_welcome_ms = w_ms;
            server.handle_datagram(a2, &ack_run(run, 2));
            assert_eq!(server.peers[&id2].run, run);
            assert!(server.peers[&id2].welcome_acked);
        }

        // Delayed Hellos and non-Hello packets from ALL six retired runs (including oldest run 20)
        // must be ignored without hijacking or resetting run 26.
        server.socket.0.borrow_mut().clear();
        for stale_run in 20..=25u32 {
            server.handle_datagram(a2, &sealed_hello(&key, stale_run, 2, "Guest", Protagonist::Secondary));
            server.handle_datagram(a2, &ack_run(stale_run, 3));
        }
        server.flush_reliable(1_000);
        assert!(decode_sent_for(&server, &key, a2).is_empty(), "stale packets from retired runs must emit nothing for Guest");
        assert_eq!(server.peers[&id2].run, 26);
        assert!(server.peers[&id2].welcome_acked);

        // 2. Full timeout eviction (`remove_peer`) + same-endpoint reconnect (run 27):
        //    stale Hellos from pre-eviction runs 20 and 26 must NOT hijack run 27!
        server.remove_peer(id2, LeaveReason::Timeout);
        server.handle_datagram(a2, &sealed_hello(&key, 27, 1, "Guest", Protagonist::Secondary));
        let id2_rejoined = server.addr_to_id[&a2];
        server.handle_datagram(a2, &seal_unreliable(&key, id2_rejoined, 27, 2, &UnreliableMsg::RelAck { ack: 16, ack_bits: u32::MAX }));
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a2, &sealed_hello(&key, 26, 3, "Guest", Protagonist::Secondary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 4, "Guest", Protagonist::Secondary));
        server.flush_reliable(2_000);
        assert!(decode_sent_for(&server, &key, a2).is_empty(), "pre-eviction Hello must not hijack same-endpoint rejoin");
        assert_eq!(server.peers[&id2_rejoined].run, 27);

        // 3. Reconnect from a new port on the same IP (run 28): stale Hello from old port (run 27)
        //    must NOT evict the live run 28 session via duplicate-player cleanup.
        server.handle_datagram(a2_new_port, &sealed_hello(&key, 28, 1, "Guest", Protagonist::Secondary));
        let id2_new = server.addr_to_id[&a2_new_port];
        server.handle_datagram(a2_new_port, &seal_unreliable(&key, id2_new, 28, 2, &UnreliableMsg::RelAck { ack: 1, ack_bits: 0 }));
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a2, &sealed_hello(&key, 27, 5, "Guest", Protagonist::Secondary));
        assert!(server.peers.contains_key(&id2_new), "stale old-port Hello must not evict live peer");
        assert_eq!(server.peers[&id2_new].addr, a2_new_port);
        assert_eq!(server.peers[&id2_new].run, 28);

        // 4. Clean disconnect (`Quit`) retires run 28 so a delayed Hello cannot spawn a ghost peer.
        server.remove_peer(id2_new, LeaveReason::Quit);
        server.handle_datagram(a2_new_port, &sealed_hello(&key, 28, 6, "Guest", Protagonist::Secondary));
        assert!(!server.addr_to_id.contains_key(&a2_new_port), "retired run after Quit must not spawn ghost");

        // 5. Eviction before Welcome is ever ACKed still allows retry of the same run after outage,
        //    and supersedes that run as soon as the client handshakes a newer run.
        server.handle_datagram(a2, &sealed_hello(&key, 40, 1, "Guest", Protagonist::Secondary));
        let id_unacked = server.addr_to_id[&a2];
        assert!(!server.peers[&id_unacked].welcome_acked);
        server.remove_peer(id_unacked, LeaveReason::Timeout);
        server.handle_datagram(a2, &sealed_hello(&key, 40, 2, "Guest", Protagonist::Secondary));
        let id_retried = server.addr_to_id[&a2];
        assert_eq!(server.peers[&id_retried].run, 40, "unacked evicted run must remain retryable");
        server.remove_peer(id_retried, LeaveReason::Timeout);
        server.handle_datagram(a2, &sealed_hello(&key, 41, 1, "Guest", Protagonist::Secondary));
        let id_superseded = server.addr_to_id[&a2];
        server.handle_datagram(a2, &sealed_hello(&key, 40, 3, "Guest", Protagonist::Secondary));
        assert_eq!(server.peers[&id_superseded].run, 41, "superseded unacked run must not hijack newer run");
    }

    #[test]
    fn delayed_pop_batches_cannot_resurrect_after_despawn_solo_or_unacked_reconnect() {
        let (mut server, key) = test_server(2);
        let a1 = SocketAddr::from(([127, 0, 0, 1], 10001));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 10002));
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let (id1, id2) = (server.addr_to_id[&a1], server.addr_to_id[&a2]);

        let st = |x| PlayerState { model_key: 100, pos: [x, 60.0, 3.0], ..PlayerState::default() };
        server.handle_unreliable(a1, UnreliableMsg::PlayerState(st(50.0)), 1_000);
        server.handle_unreliable(a2, UnreliableMsg::PlayerState(st(52.0)), 1_000);
        server.step_zones(1_000);

        // 1. Live car updates monotonically: delayed lower pkt_num must not rewind position or flip model.
        let send_veh = |srv: &mut Server<TestCapture>, pkt, model, x| {
            let raw = seal_unreliable(
                &key,
                id1,
                10,
                pkt,
                &UnreliableMsg::PopVehBatch { pop_epoch: 0, cell_x: 0, cell_y: 0, seq: pkt as u16, entities: vec![mk_pop_veh(10, model, [x, 60.0, 3.0])] },
            );
            srv.handle_datagram(a1, &raw);
        };
        send_veh(&mut server, 20, 1010, 55.0);
        send_veh(&mut server, 22, 1011, 58.0);
        let canon_new = server.owner_to_canon[&(id1, true, 10)];
        assert_eq!(server.pop_veh_meta[&canon_new].model_hash, 1011);
        // Delayed pkt 21 carrying old model 1010 at x=56 must be dropped!
        send_veh(&mut server, 21, 1010, 56.0);
        assert_eq!(server.owner_to_canon[&(id1, true, 10)], canon_new);
        assert_eq!(server.pop_veh_meta[&canon_new].model_hash, 1011);
        assert!((server.pop_veh_meta[&canon_new].pos[0] - 58.0).abs() < 1e-4);

        // 2. Delayed pre-despawn PopVehBatch arriving after reliable PopDespawn must not resurrect vehicle.
        let despawn_frame = coop_proto::OutboundReliable {
            kind: ReliableMsg::PopDespawn { pop_epoch: 0, reason: 0, peds: vec![], vehicles: vec![10] }.kind(),
            rel_seq: 2,
            ack: 1,
            ack_bits: 0,
            payload: encode_reliable_payload(&ReliableMsg::PopDespawn { pop_epoch: 0, reason: 0, peds: vec![], vehicles: vec![10] }),
        };
        server.handle_datagram(a1, &seal_reliable(&key, id1, 10, 25, &despawn_frame));
        assert!(!server.owner_to_canon.contains_key(&(id1, true, 10)));
        send_veh(&mut server, 24, 1011, 59.0);
        assert!(!server.owner_to_canon.contains_key(&(id1, true, 10)), "pre-despawn batch must not resurrect");
        // Newer pkt 26 reusing local_id 10 registers cleanly.
        send_veh(&mut server, 26, 1012, 60.0);
        assert!(server.owner_to_canon.contains_key(&(id1, true, 10)));

        // 3. While Guest is resuming with welcome_acked == false, live pop look/damage updates from Host
        //    must NOT be broadcast prematurely to Guest.
        server.handle_datagram(a2, &sealed_hello(&key, 21, 1, "Guest", Protagonist::Secondary));
        assert!(!server.peers[&id2].welcome_acked);
        server.socket.0.borrow_mut().clear();
        let dmg = VehicleDamageState { engine_hp: 500, tyre_burst_mask: 0x1, ..VehicleDamageState::default() };
        server.handle_vehicle_appearance(id1, true, 10, coop_proto::VEH_LOOK_FULL, 0x9999, 0, 1, vec![42]);
        server.handle_vehicle_damage(id1, true, 10, dmg);
        server.flush_reliable(1_500);
        assert!(
            !decode_sent_for(&server, &key, a2).iter().any(|(_, p)| matches!(
                p,
                Packet::Reliable {
                    msg: ReliableMsg::VehicleAppearance { is_pop: true, .. } | ReliableMsg::VehicleDamage { is_pop: true, .. },
                    ..
                }
            )),
            "must not relay live is_pop look/damage before peer acks Welcome and spawns entity"
        );

        // 4. After separating into solo mode, delayed PopVehBatch from Host must NOT re-register entities.
        server.handle_unreliable(a1, UnreliableMsg::PlayerState(st(50.0)), 2_000);
        server.handle_unreliable(a2, UnreliableMsg::PlayerState(st(500.0)), 2_000);
        server.step_zones(2_000);
        assert!(server.owner_to_canon.is_empty());
        send_veh(&mut server, 30, 1012, 61.0);
        assert!(server.owner_to_canon.is_empty(), "solo peer must not re-register world population");
    }

    fn sealed_reliable_msg(key: &Key, sender: u8, run: u32, pkt_num: u32, rel_seq: u32, ack: u32, msg: &ReliableMsg) -> Vec<u8> {
        let frame = coop_proto::OutboundReliable {
            kind: msg.kind(),
            rel_seq,
            ack,
            ack_bits: 0,
            payload: encode_reliable_payload(msg),
        };
        seal_reliable(key, sender, run, pkt_num, &frame)
    }

    /// Pulido: control requests through the real datagram handler, with packet-ordered seat states.
    /// A request older than the requester's newest PlayerState that contradicts it is refused; a
    /// request newer than it (a legitimate entry) is granted; duplicates and a driven vehicle refuse.
    #[test]
    fn pulido_control_requests_respect_newer_seat_state_entry_duplicates_and_driver_changes() {
        let (mut server, key) = test_server(2);
        let a1 = SocketAddr::from(([127, 0, 0, 1], 10011));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 10012));
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let (id1, id2) = (server.addr_to_id[&a1], server.addr_to_id[&a2]);
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 2, &UnreliableMsg::RelAck { ack: 16, ack_bits: u32::MAX }));
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 2, &UnreliableMsg::RelAck { ack: 16, ack_bits: u32::MAX }));
        server.handle_datagram(
            a1,
            &sealed_reliable_msg(
                &key,
                id1,
                10,
                3,
                2,
                16,
                &ReliableMsg::VehicleRegister { tag: 78, model: 0xca5, kind: VehicleKind::Ground, pos: [50.0, 60.0, 3.0], heading: 0.0, promoted_pop_net_id: 0 },
            ),
        );
        let veh = server.vehicles.iter().next().expect("shared vehicle").net_id;
        let foot = |x: f32| PlayerState { model_key: 100, pos: [x, 60.0, 3.0], ..PlayerState::default() };
        let seated = |seat: i8| PlayerState {
            model_key: 100,
            pos: [50.0, 60.0, 3.0],
            flags: pflag::IN_VEHICLE,
            vehicle_net_id: veh,
            seat,
            ..PlayerState::default()
        };
        let ask = |sender: u8, run: u32, pkt: u32, rel: u32, seat: i8| {
            sealed_reliable_msg(&key, sender, run, pkt, rel, 16, &ReliableMsg::VehicleRequestControl { net_id: veh, seat })
        };
        let owner = |s: &Server<TestCapture>| s.vehicles.get(veh).map(|e| e.owner_id);
        // Host steps out: driver seat empty, Host still owns it.
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 90, &UnreliableMsg::PlayerState(foot(48.0))));
        assert_eq!(owner(&server), Some(id1));

        // 1. Stale: Guest sat as passenger (pkt 100), then got out (pkt 102); its request sent from
        //    the seat (pkt 101) arrives last. It contradicts the newer on-foot state: refused.
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 100, &UnreliableMsg::PlayerState(seated(0))));
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 102, &UnreliableMsg::PlayerState(foot(55.0))));
        server.handle_datagram(a2, &ask(id2, 20, 101, 2, 0));
        assert_eq!(owner(&server), Some(id1), "a request older than a contradicting seat state must be refused");

        // 2. Legitimate entry: a request newer than the on-foot state (Guest is getting in) is granted.
        server.handle_datagram(a2, &ask(id2, 20, 103, 3, coop_proto::DRIVER_SEAT));
        assert_eq!(owner(&server), Some(id2), "a fresh entry request must be granted");
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 104, &UnreliableMsg::PlayerState(seated(coop_proto::DRIVER_SEAT))));
        assert_eq!(server.vehicles.get(veh).and_then(|e| e.driver()), Some(id2));

        // 3. Duplicate (reliable re-send of the same request): no change.
        server.handle_datagram(a2, &ask(id2, 20, 103, 3, coop_proto::DRIVER_SEAT));
        assert_eq!(owner(&server), Some(id2));

        // 4. Simultaneous entry: Host asks for the wheel while Guest drives: refused.
        server.handle_datagram(a1, &ask(id1, 10, 91, 3, coop_proto::DRIVER_SEAT));
        assert_eq!(owner(&server), Some(id2), "a driving owner is never displaced");

        // 5. Driver change: Guest gets out (pkt 105), Host asks again with a fresh request: granted.
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 105, &UnreliableMsg::PlayerState(foot(56.0))));
        server.handle_datagram(a1, &ask(id1, 10, 92, 4, coop_proto::DRIVER_SEAT));
        assert_eq!(owner(&server), Some(id1));

        // 6. A late request from Guest sent while it still drove (pkt 104.5 -> use 104) arrives after
        //    its newer on-foot state (105): refused, Host keeps the vehicle.
        server.handle_datagram(a2, &ask(id2, 20, 104, 5, coop_proto::DRIVER_SEAT));
        assert_eq!(owner(&server), Some(id1), "late request contradicted by a newer on-foot state");
    }

    #[test]
    fn out_of_order_player_state_preserves_bidirectional_seats_control_and_reconnect_snapshot() {
        let (mut server, key) = test_server(2);
        let a1 = SocketAddr::from(([127, 0, 0, 1], 10001));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 10002));
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let (id1, id2) = (server.addr_to_id[&a1], server.addr_to_id[&a2]);

        // Both peers ACK Welcome and Host registers a shared vehicle via sealed reliable packet.
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 2, &UnreliableMsg::RelAck { ack: 16, ack_bits: u32::MAX }));
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 2, &UnreliableMsg::RelAck { ack: 16, ack_bits: u32::MAX }));
        server.handle_datagram(
            a1,
            &sealed_reliable_msg(
                &key,
                id1,
                10,
                3,
                2,
                16,
                &ReliableMsg::VehicleRegister { tag: 77, model: 0xca5, kind: VehicleKind::Ground, pos: [50.0, 60.0, 3.0], heading: 0.0, promoted_pop_net_id: 0 },
            ),
        );
        let veh1 = server.vehicles.iter().next().expect("shared vehicle registered").net_id;

        let foot_state = |x: f32| PlayerState { model_key: 100, pos: [x, 60.0, 3.0], ..PlayerState::default() };
        let driver_state = |x: f32| PlayerState {
            model_key: 100,
            pos: [x, 60.0, 3.0],
            flags: pflag::IN_VEHICLE,
            vehicle_net_id: veh1,
            seat: coop_proto::DRIVER_SEAT,
            ..PlayerState::default()
        };

        // Guest establishes a high packet number in run 20 (to verify reconnect reset later).
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 80, &UnreliableMsg::PlayerState(foot_state(52.0))));
        // Host steps out of the vehicle first so the driver seat starts empty.
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 90, &UnreliableMsg::PlayerState(foot_state(48.0))));
        assert_eq!(server.vehicles.get(veh1).unwrap().driver(), None);

        // Direction 1 (on foot -> driver seat): pkt 100 arrives before delayed pkt 99.
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 100, &UnreliableMsg::PlayerState(driver_state(100.0))));
        assert_eq!(server.vehicles.get(veh1).unwrap().driver(), Some(id1));
        server.socket.0.borrow_mut().clear();

        // Delayed pkt 99 (on foot) must be dropped: must not reverse driver entry, update latest_state, or relay.
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 99, &UnreliableMsg::PlayerState(foot_state(95.0))));
        assert_eq!(server.vehicles.get(veh1).unwrap().driver(), Some(id1), "delayed pkt 99 must not reverse driver entry");
        let host_latest = server.peers[&id1].latest_state.expect("host latest_state");
        assert!(host_latest.has(pflag::IN_VEHICLE) && host_latest.vehicle_net_id == veh1 && host_latest.seat == coop_proto::DRIVER_SEAT);
        assert_eq!(host_latest.pos[0], 100.0);
        assert!(
            decode_sent_for(&server, &key, a2).is_empty(),
            "stale PlayerState pkt 99 must not be relayed to Guest"
        );

        // Guest asks for control while Host is actually driving: must be refused (no wrong control grant).
        server.handle_datagram(
            a2,
            &sealed_reliable_msg(
                &key,
                id2,
                20,
                81,
                2,
                16,
                &ReliableMsg::VehicleRequestControl { net_id: veh1, seat: coop_proto::DRIVER_SEAT },
            ),
        );
        server.flush_reliable(100);
        assert_eq!(server.vehicles.get(veh1).unwrap().owner_id, id1, "active driver must keep vehicle ownership");
        assert!(decode_sent_for(&server, &key, a2).iter().any(|(_, p)| matches!(
            p,
            Packet::Reliable { msg: ReliableMsg::VehicleOwnerChanged { net_id, new_owner_id }, .. }
                if *net_id == veh1 && *new_owner_id == id1
        )));

        // Same-endpoint Guest reconnect (run 21) must receive Host's pkt 100 driver snapshot, not stale pkt 99.
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a2, &sealed_hello(&key, 21, 1, "Guest", Protagonist::Secondary));
        let reconnect_host_state = decode_sent_for(&server, &key, a2)
            .into_iter()
            .find_map(|(_, p)| match p {
                Packet::Unreliable(UnreliableMsg::PlayerState(st)) if st.player_id == id1 => Some(st),
                _ => None,
            })
            .expect("reconnect snapshot must include Host PlayerState");
        assert!(reconnect_host_state.has(pflag::IN_VEHICLE));
        assert_eq!(reconnect_host_state.vehicle_net_id, veh1);
        assert_eq!(reconnect_host_state.seat, coop_proto::DRIVER_SEAT);
        assert_eq!(reconnect_host_state.pos[0], 100.0);

        // Legitimate reconnect reset: Guest's fresh run 21 accepts low pkt 2 after run 20 reached pkt 80.
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 21, 2, &UnreliableMsg::PlayerState(foot_state(54.0))));
        assert_eq!(server.peers[&id2].latest_state.unwrap().pos[0], 54.0);

        // Direction 2 (driver seat -> on foot): pkt 110 arrives before delayed pkt 109.
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 110, &UnreliableMsg::PlayerState(foot_state(110.0))));
        assert_eq!(server.vehicles.get(veh1).unwrap().driver(), None);
        server.socket.0.borrow_mut().clear();

        // Delayed pkt 109 (still in driver seat) must be dropped: must not reverse driver exit or relay.
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 109, &UnreliableMsg::PlayerState(driver_state(105.0))));
        assert_eq!(server.vehicles.get(veh1).unwrap().driver(), None, "delayed pkt 109 must not reverse driver exit");
        let host_after_exit = server.peers[&id1].latest_state.expect("host latest_state after exit");
        assert!(!host_after_exit.has(pflag::IN_VEHICLE) && host_after_exit.vehicle_net_id == 0);
        assert_eq!(host_after_exit.pos[0], 110.0);
        assert!(
            decode_sent_for(&server, &key, a2).is_empty(),
            "stale PlayerState pkt 109 must not be relayed to Guest"
        );

        // Same-endpoint Guest reconnect (run 22) must receive Host's pkt 110 on-foot snapshot, not stale pkt 109.
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a2, &sealed_hello(&key, 22, 1, "Guest", Protagonist::Secondary));
        let reconnect_after_exit = decode_sent_for(&server, &key, a2)
            .into_iter()
            .find_map(|(_, p)| match p {
                Packet::Unreliable(UnreliableMsg::PlayerState(st)) if st.player_id == id1 => Some(st),
                _ => None,
            })
            .expect("reconnect snapshot after exit must include Host PlayerState");
        assert!(!reconnect_after_exit.has(pflag::IN_VEHICLE));
        assert_eq!(reconnect_after_exit.vehicle_net_id, 0);
        assert_eq!(reconnect_after_exit.pos[0], 110.0);

        // Guest now requests control of the vacated vehicle and succeeds.
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(
            a2,
            &sealed_reliable_msg(
                &key,
                id2,
                22,
                2,
                2,
                16,
                &ReliableMsg::VehicleRequestControl { net_id: veh1, seat: coop_proto::DRIVER_SEAT },
            ),
        );
        server.flush_reliable(200);
        assert_eq!(server.vehicles.get(veh1).unwrap().owner_id, id2, "vacated vehicle must grant control cleanly");
        assert!(decode_sent_for(&server, &key, a2).iter().any(|(_, p)| matches!(
            p,
            Packet::Reliable { msg: ReliableMsg::VehicleOwnerChanged { net_id, new_owner_id }, .. }
                if *net_id == veh1 && *new_owner_id == id2
        )));

        // Replay protection, reliable delivery, and population remain intact alongside PlayerState ordering.
        // 1) Replay of pkt 110 is rejected by ReplayGuard.
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 110, &UnreliableMsg::PlayerState(foot_state(999.0))));
        assert_eq!(server.peers[&id1].latest_state.unwrap().pos[0], 110.0);
        assert!(decode_sent_for(&server, &key, a2).is_empty());

        // 2) Reliable Ping at lower unseen pkt 108 (behind PlayerState pkt 110) is still delivered.
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &sealed_reliable_msg(&key, id1, 10, 108, 3, 16, &ReliableMsg::Ping { sent_ms: 4242 }));
        server.flush_reliable(250);
        assert!(decode_sent_for(&server, &key, a1).iter().any(|(_, p)| matches!(
            p,
            Packet::Reliable { msg: ReliableMsg::Pong { sent_ms: 4242, .. }, .. }
        )));

        // 3) Population PopVehBatch at lower unseen pkt 107 (behind PlayerState pkt 110) still registers.
        server.step_zones(300);
        let pop_pkt = seal_unreliable(
            &key,
            id1,
            10,
            107,
            &UnreliableMsg::PopVehBatch { pop_epoch: 0, cell_x: 0, cell_y: 0, seq: 1, entities: vec![mk_pop_veh(10, 1010, [112.0, 60.0, 3.0])] },
        );
        server.handle_datagram(a1, &pop_pkt);
        assert!(server.owner_to_canon.contains_key(&(id1, true, 10)), "population batch must not be blocked by PlayerState pkt num");

        // 4) Wrap-aware ordering on Peer::accept_player_state_pkt across u32::MAX -> 1.
        let peer = server.peers.get_mut(&id1).unwrap();
        peer.last_player_state_pkt = Some(u32::MAX);
        assert!(peer.accept_player_state_pkt(Some(1)));
        assert!(!peer.accept_player_state_pkt(Some(u32::MAX)));
        assert!(!peer.accept_player_state_pkt(Some(0)));
        assert!(peer.accept_player_state_pkt(Some(2)));
    }

    #[test]
    fn out_of_order_vehicle_state_preserves_other_vehicle_transfer_reconnect_and_bounds() {
        let (mut server, key) = test_server(2);
        let a1 = SocketAddr::from(([127, 0, 0, 1], 10001));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 10002));
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let (id1, id2) = (server.addr_to_id[&a1], server.addr_to_id[&a2]);
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 1, &UnreliableMsg::RelAck { ack: 16, ack_bits: u32::MAX }));

        // Host registers two shared vehicles (veh1 and veh2) via sealed reliable packets 1 and 2.
        server.handle_datagram(
            a1,
            &sealed_reliable_msg(
                &key,
                id1,
                10,
                1,
                2,
                16,
                &ReliableMsg::VehicleRegister { tag: 1, model: 0xca5, kind: VehicleKind::Ground, pos: [0.0, 0.0, 3.0], heading: 0.0, promoted_pop_net_id: 0 },
            ),
        );
        server.handle_datagram(
            a1,
            &sealed_reliable_msg(
                &key,
                id1,
                10,
                2,
                3,
                16,
                &ReliableMsg::VehicleRegister { tag: 2, model: 0xb1e, kind: VehicleKind::Bike, pos: [25.0, 10.0, 3.0], heading: 0.0, promoted_pop_net_id: 0 },
            ),
        );
        let mut ids: Vec<u32> = server.vehicles.iter().map(|e| e.net_id).collect();
        ids.sort_unstable();
        let (veh1, veh2) = (ids[0], ids[1]);

        let veh_state = |net_id, owner_id, x: f32| {
            UnreliableMsg::VehicleState(coop_proto::VehicleState {
                net_id,
                owner_id,
                pos: [x, 0.0, 3.0],
                ..coop_proto::VehicleState::default()
            })
        };

        // Same-owner VehicleState: veh1 pkt 5 accepted, stale pkt 4 rejected (no rewind, no relay).
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 5, &veh_state(veh1, id1, 50.0)));
        assert_eq!(server.vehicles.get(veh1).unwrap().pos[0], 50.0);
        assert!(decode_sent_for(&server, &key, a2).iter().any(|(_, p)| matches!(
            p,
            Packet::Unreliable(UnreliableMsg::VehicleState(st)) if st.net_id == veh1 && st.pos[0] == 50.0
        )));

        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 4, &veh_state(veh1, id1, 40.0)));
        assert_eq!(server.vehicles.get(veh1).unwrap().pos[0], 50.0, "stale veh1 pkt 4 must not rewind shared car");
        assert!(decode_sent_for(&server, &key, a2).is_empty(), "stale veh1 pkt 4 must not be relayed");

        // Other vehicle from same owner: veh2 pkt 3 arrives after veh1 pkt 5 and MUST be accepted!
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 3, &veh_state(veh2, id1, 30.0)));
        assert_eq!(server.vehicles.get(veh2).unwrap().pos[0], 30.0, "other vehicle pkt 3 must be preserved");
        assert!(decode_sent_for(&server, &key, a2).iter().any(|(_, p)| matches!(
            p,
            Packet::Unreliable(UnreliableMsg::VehicleState(st)) if st.net_id == veh2 && st.pos[0] == 30.0
        )));

        // Newer pkt 7 on veh2 is accepted, then stale pkt 6 on veh2 is rejected.
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 7, &veh_state(veh2, id1, 35.0)));
        assert_eq!(server.vehicles.get(veh2).unwrap().pos[0], 35.0);
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 6, &veh_state(veh2, id1, 20.0)));
        assert_eq!(server.vehicles.get(veh2).unwrap().pos[0], 35.0);
        assert!(decode_sent_for(&server, &key, a2).is_empty());

        // Same-endpoint owner reconnect (run 11): keeps ownership, clears old cursors, accepts fresh low pkt 3, rejects pkt 2.
        server.handle_datagram(a1, &sealed_hello(&key, 11, 1, "Host", Protagonist::Primary));
        assert_eq!(server.vehicles.state_pkt_len(), 0, "same-endpoint reconnect must clear owner vehicle state cursors");
        // Delayed packet from retired run 10 must be ignored.
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 8, &veh_state(veh1, id1, 999.0)));
        assert_eq!(server.vehicles.get(veh1).unwrap().pos[0], 50.0);
        // Fresh run 11 accepts pkt 3 (< prior run's pkt 5) and rejects stale pkt 2.
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 11, 3, &veh_state(veh1, id1, 65.0)));
        assert_eq!(server.vehicles.get(veh1).unwrap().pos[0], 65.0);
        assert!(decode_sent_for(&server, &key, a2).iter().any(|(_, p)| matches!(
            p,
            Packet::Unreliable(UnreliableMsg::VehicleState(st)) if st.net_id == veh1 && st.pos[0] == 65.0
        )));
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 11, 2, &veh_state(veh1, id1, 60.0)));
        assert_eq!(server.vehicles.get(veh1).unwrap().pos[0], 65.0);
        assert!(decode_sent_for(&server, &key, a2).is_empty());

        // Owner transfer: Host exits veh1, Guest takes control and streams pkt 5 then stale pkt 4.
        let on_foot = PlayerState { model_key: 100, pos: [66.0, 0.0, 3.0], ..PlayerState::default() };
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 11, 4, &UnreliableMsg::PlayerState(on_foot)));
        server.handle_datagram(
            a2,
            &sealed_reliable_msg(
                &key,
                id2,
                20,
                2,
                2,
                16,
                &ReliableMsg::VehicleRequestControl { net_id: veh1, seat: coop_proto::DRIVER_SEAT },
            ),
        );
        assert_eq!(server.vehicles.get(veh1).unwrap().owner_id, id2);

        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 5, &veh_state(veh1, id2, 70.0)));
        assert_eq!(server.vehicles.get(veh1).unwrap().pos[0], 70.0);
        assert!(decode_sent_for(&server, &key, a1).iter().any(|(_, p)| matches!(
            p,
            Packet::Unreliable(UnreliableMsg::VehicleState(st)) if st.net_id == veh1 && st.pos[0] == 70.0
        )));
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 4, &veh_state(veh1, id2, 68.0)));
        assert_eq!(server.vehicles.get(veh1).unwrap().pos[0], 70.0);
        assert!(decode_sent_for(&server, &key, a1).is_empty());
        // Ex-owner Host's packet for veh1 is ignored.
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 11, 10, &veh_state(veh1, id1, 123.0)));
        assert_eq!(server.vehicles.get(veh1).unwrap().pos[0], 70.0);

        // Same-endpoint Guest reconnect snapshot must spawn both vehicles at their non-rewound positions.
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a2, &sealed_hello(&key, 21, 1, "Guest", Protagonist::Secondary));
        let spawned: Vec<(u32, f32)> = decode_sent_for(&server, &key, a2)
            .into_iter()
            .filter_map(|(_, p)| match p {
                Packet::Reliable { msg: ReliableMsg::VehicleSpawned { net_id, pos, .. }, .. } => Some((net_id, pos[0])),
                _ => None,
            })
            .collect();
        assert!(spawned.contains(&(veh1, 70.0)), "veh1 reconnect spawn must keep pos 70.0: {spawned:?}");
        assert!(spawned.contains(&(veh2, 35.0)), "veh2 reconnect spawn must keep pos 35.0: {spawned:?}");

        // Despawn and disconnect clean up all remaining vehicle ordering metadata.
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 21, 2, &veh_state(veh1, id2, 72.0)));
        server.handle_datagram(
            a2,
            &sealed_reliable_msg(&key, id2, 21, 3, 2, 16, &ReliableMsg::VehicleDespawn { net_id: veh1 }),
        );
        assert!(server.vehicles.get(veh1).is_none());
        server.remove_peer(id1, LeaveReason::Quit);
        assert_eq!(server.vehicles.get(veh2).unwrap().owner_id, id2);
        // `id1`'s ordering entry is pruned; only migrated `veh2`'s new-owner floor for `id2` remains.
        assert_eq!(server.vehicles.state_pkt_len(), 1);
        server.remove_peer(id2, LeaveReason::Quit);
        assert!(server.vehicles.is_empty());
        assert_eq!(server.vehicles.state_pkt_len(), 0);
    }

    #[test]
    fn aba_vehicle_handoff_late_first_tenure_reliable_order_interleaved_wrap_and_recycle() {
        let (mut server, key) = test_server(4);
        let a1: SocketAddr = "127.0.0.1:4201".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:4202".parse().unwrap();

        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let id1 = server.addr_to_id[&a1];
        let id2 = server.addr_to_id[&a2];

        let veh_state = |net_id, owner_id, x| {
            UnreliableMsg::VehicleState(coop_proto::VehicleState {
                net_id,
                owner_id,
                pos: [x, 0.0, 3.0],
                ..coop_proto::VehicleState::default()
            })
        };
        let on_foot = |x| UnreliableMsg::PlayerState(PlayerState { model_key: 100, pos: [x, 0.0, 3.0], ..PlayerState::default() });
        let reg_msg = |tag, model, x| ReliableMsg::VehicleRegister {
            tag,
            model,
            kind: VehicleKind::Ground,
            pos: [x, 0.0, 3.0],
            heading: 0.0,
            promoted_pop_net_id: 0,
        };

        // 1. A registers v1 (pkt 10) and NEVER delivers a VehicleState during tenure 1.
        //    A seals a first-tenure VehicleState(v1, x=11.0) at pkt 11 (delayed in transit),
        //    then exits the driver seat at pkt 12.
        server.handle_datagram(a1, &sealed_reliable_msg(&key, id1, 10, 10, 2, 16, &reg_msg(1, 0xca5, 10.0)));
        let v1 = server.vehicles.iter().find(|v| v.tag == 1).unwrap().net_id;
        let late_first_tenure_v1 = seal_unreliable(&key, id1, 10, 11, &veh_state(v1, id1, 11.0));
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 12, &on_foot(10.0)));

        // B takes control (A -> B), drives v1 to x=88.0, then exits driver seat.
        server.handle_datagram(
            a2,
            &sealed_reliable_msg(&key, id2, 20, 10, 2, 16, &ReliableMsg::VehicleRequestControl { net_id: v1, seat: coop_proto::DRIVER_SEAT }),
        );
        assert_eq!(server.vehicles.get(v1).unwrap().owner_id, id2);
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 11, &veh_state(v1, id2, 88.0)));
        assert_eq!(server.vehicles.get(v1).unwrap().pos[0], 88.0);
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 12, &on_foot(88.0)));

        // A regains control (B -> A) via VehicleRequestControl at pkt 20 (with pre-board on-foot pkt 19 delayed).
        let late_pre_board_on_foot = seal_unreliable(&key, id1, 10, 19, &on_foot(87.0));
        server.handle_datagram(
            a1,
            &sealed_reliable_msg(&key, id1, 10, 20, 3, 16, &ReliableMsg::VehicleRequestControl { net_id: v1, seat: coop_proto::DRIVER_SEAT }),
        );
        assert_eq!(server.vehicles.get(v1).unwrap().owner_id, id1);
        assert_eq!(server.vehicles.get(v1).unwrap().driver(), Some(id1));

        // Delayed first-tenure VehicleState(v1, pkt 11) MUST NOT rewind v1 from 88.0 back to 11.0
        // even though A never delivered any VehicleState before yielding control!
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &late_first_tenure_v1);
        assert_eq!(
            server.vehicles.get(v1).unwrap().pos[0],
            88.0,
            "late first-tenure VehicleState after A->B->A must not rewind v1"
        );
        assert!(decode_sent_for(&server, &key, a2).is_empty(), "stale first-tenure VehicleState must not be relayed");

        // Delayed pre-board PlayerState(on foot, pkt 19 < req pkt 20) MUST NOT evict A from driver seat.
        server.handle_datagram(a1, &late_pre_board_on_foot);
        assert_eq!(server.vehicles.get(v1).unwrap().driver(), Some(id1), "delayed pre-board on-foot must not clear driver");
        // Fresh second-tenure VehicleState (pkt 21) IS accepted.
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 21, &veh_state(v1, id1, 92.0)));
        assert_eq!(server.vehicles.get(v1).unwrap().pos[0], 92.0);

        // Real seat exit AFTER request_control (pkt 22 > 20) MUST clear driver seat cleanly.
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 22, &on_foot(92.0)));
        assert_eq!(server.vehicles.get(v1).unwrap().driver(), None, "real seat exit must clear driver seat");

        // Delayed VehicleRequestControl (pkt 25) arriving AFTER newer real seat exit (pkt 26) must not leave a ghost driver.
        server.handle_datagram(
            a2,
            &sealed_reliable_msg(&key, id2, 20, 20, 3, 16, &ReliableMsg::VehicleRequestControl { net_id: v1, seat: coop_proto::DRIVER_SEAT }),
        );
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 21, &on_foot(93.0)));
        let delayed_req_a = sealed_reliable_msg(
            &key,
            id1,
            10,
            25,
            4,
            16,
            &ReliableMsg::VehicleRequestControl { net_id: v1, seat: coop_proto::DRIVER_SEAT },
        );
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 26, &on_foot(93.0)));
        server.handle_datagram(a1, &delayed_req_a);
        assert_eq!(
            server.vehicles.get(v1).unwrap().owner_id,
            id2,
            "delayed VehicleRequestControl behind newer on-foot PlayerState must not flip ownership"
        );
        assert_eq!(
            server.vehicles.get(v1).unwrap().driver(),
            None,
            "delayed VehicleRequestControl behind newer on-foot PlayerState must not leave ghost driver"
        );

        // 2. Two interleaved vehicles: A registers v2 (pkt 30) while owning v1.
        //    B takes v1 and gives it back to A at pkt 40; v2's in-flight pkt 39 must STILL be accepted.
        server.handle_datagram(a1, &sealed_reliable_msg(&key, id1, 10, 30, 5, 16, &reg_msg(2, 0xb1e, 200.0)));
        let v2 = server.vehicles.iter().find(|v| v.tag == 2).unwrap().net_id;
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 31, &veh_state(v2, id1, 205.0)));
        server.handle_datagram(
            a2,
            &sealed_reliable_msg(&key, id2, 20, 30, 4, 16, &ReliableMsg::VehicleRequestControl { net_id: v1, seat: coop_proto::DRIVER_SEAT }),
        );
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 31, &veh_state(v1, id2, 110.0)));
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 32, &on_foot(110.0)));

        let late_v1_before_retake = seal_unreliable(&key, id1, 10, 38, &veh_state(v1, id1, 1.0));
        let inflight_v2 = seal_unreliable(&key, id1, 10, 39, &veh_state(v2, id1, 215.0));
        server.handle_datagram(
            a1,
            &sealed_reliable_msg(&key, id1, 10, 40, 6, 16, &ReliableMsg::VehicleRequestControl { net_id: v1, seat: coop_proto::DRIVER_SEAT }),
        );
        server.handle_datagram(a1, &late_v1_before_retake);
        assert_eq!(server.vehicles.get(v1).unwrap().pos[0], 110.0, "stale v1 pkt 38 must be blocked after retake at pkt 40");
        server.handle_datagram(a1, &inflight_v2);
        assert_eq!(server.vehicles.get(v2).unwrap().pos[0], 215.0, "other vehicle v2 pkt 39 must remain independent and accepted");

        // 3. Passive migrate near u32::MAX (B disconnects -> A regains v1 without VehicleRequestControl),
        //    plus verifying AEAD ReplayGuard's non-wrapping nonce boundary (wrap arithmetic itself is unit-tested in vehicles.rs).
        let in_v1 = |x| UnreliableMsg::PlayerState(PlayerState {
            model_key: 100,
            pos: [x, 0.0, 3.0],
            flags: pflag::IN_VEHICLE,
            vehicle_net_id: v1,
            seat: coop_proto::DRIVER_SEAT,
            ..PlayerState::default()
        });
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 0x7000_0000, &in_v1(111.0)));
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 0x7000_0001, &veh_state(v1, id1, 111.0)));
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 0xd000_0000, &in_v1(112.0)));
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 0xd000_0001, &veh_state(v1, id1, 112.0)));
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, u32::MAX - 10, &veh_state(v1, id1, 114.0)));
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, u32::MAX - 9, &veh_state(v1, id1, 116.0)));
        let delayed_pre_migrate = seal_unreliable(&key, id1, 10, u32::MAX - 8, &veh_state(v1, id1, 5.0));
        // A exits at pkt u32::MAX - 7 (observed by server before B takes over).
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, u32::MAX - 7, &on_foot(116.0)));
        assert_eq!(server.vehicles.get(v1).unwrap().driver(), None);
        server.handle_datagram(
            a2,
            &sealed_reliable_msg(&key, id2, 20, 40, 5, 16, &ReliableMsg::VehicleRequestControl { net_id: v1, seat: coop_proto::DRIVER_SEAT }),
        );
        assert_eq!(server.vehicles.get(v1).unwrap().owner_id, id2);
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 41, &veh_state(v1, id2, 150.0)));
        assert_eq!(server.vehicles.get(v1).unwrap().pos[0], 150.0);
        // B disconnects -> passive migrate returns v1 to A (floor must latch at u32::MAX - 7!).
        server.remove_peer(id2, LeaveReason::Quit);
        assert_eq!(server.vehicles.get(v1).unwrap().owner_id, id1);
        server.handle_datagram(a1, &delayed_pre_migrate);
        assert_eq!(
            server.vehicles.get(v1).unwrap().pos[0],
            150.0,
            "delayed first-tenure VehicleState must be rejected after passive migrate back to A"
        );
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, u32::MAX - 6, &veh_state(v1, id1, 155.0)));
        assert_eq!(server.vehicles.get(v1).unwrap().pos[0], 155.0);
        // Reaching u32::MAX within one run: AEAD ReplayGuard refuses wrapped nonce 2 (must start a new run to wrap).
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, u32::MAX, &veh_state(v1, id1, 158.0)));
        assert_eq!(server.vehicles.get(v1).unwrap().pos[0], 158.0);
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 2, &veh_state(v1, id1, 1.0)));
        assert_eq!(server.vehicles.get(v1).unwrap().pos[0], 158.0, "ReplayGuard drops wrapped nonce within same run");

        // 4. Same-endpoint reconnect with a new run resets cursors cleanly, and vehicle net_id recycling
        //    clears old look/damage/ordering so stale packets from the despawned car cannot affect the recycled ID.
        server.handle_datagram(a1, &sealed_hello(&key, 11, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 11, 2, &veh_state(v1, id1, 160.0)));
        assert_eq!(server.vehicles.get(v1).unwrap().pos[0], 160.0);
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, u32::MAX - 5, &veh_state(v1, id1, 999.0)));
        assert_eq!(server.vehicles.get(v1).unwrap().pos[0], 160.0, "retired run 10 must be dropped");

        // Attach look & damage to v1, seal a delayed old-v1 state at pkt 5, despawn v1 at pkt 6,
        // force net_id recycling back to v1, and register a brand-new car at pkt 7.
        server.handle_datagram(
            a1,
            &sealed_reliable_msg(
                &key, id1, 11, 3, 2, 16,
                &ReliableMsg::VehicleAppearance { is_pop: false, net_id: v1, mode: 1, look_hash: 0xcafe, chunk_idx: 0, chunk_count: 1, recipes: vec![11] },
            ),
        );
        server.handle_datagram(
            a1,
            &sealed_reliable_msg(
                &key, id1, 11, 4, 3, 16,
                &ReliableMsg::VehicleDamage { is_pop: false, net_id: v1, damage: VehicleDamageState { engine_hp: 100, ..VehicleDamageState::default() } },
            ),
        );
        assert!(server.shared_veh_looks.contains_key(&v1));
        assert!(server.shared_veh_damage.contains_key(&v1));
        let stale_old_v1 = seal_unreliable(&key, id1, 11, 5, &veh_state(v1, id1, 12.0));
        server.handle_datagram(
            a1,
            &sealed_reliable_msg(&key, id1, 11, 6, 4, 16, &ReliableMsg::VehicleDespawn { net_id: v1 }),
        );
        assert!(server.vehicles.get(v1).is_none());
        assert!(!server.shared_veh_looks.contains_key(&v1));
        assert!(!server.shared_veh_damage.contains_key(&v1));

        server.vehicles.set_next_id_for_test(v1);
        server.handle_datagram(a1, &sealed_reliable_msg(&key, id1, 11, 7, 5, 16, &reg_msg(99, 0x999, 300.0)));
        let recycled = server.vehicles.iter().find(|v| v.tag == 99).unwrap().net_id;
        assert_eq!(recycled, v1, "test must exercise exact net_id recycling");
        assert!(!server.shared_veh_looks.contains_key(&recycled), "recycled net_id must not inherit old look");
        assert!(!server.shared_veh_damage.contains_key(&recycled), "recycled net_id must not inherit old damage");
        server.handle_datagram(a1, &stale_old_v1);
        assert_eq!(
            server.vehicles.get(recycled).unwrap().pos[0],
            300.0,
            "delayed pre-despawn VehicleState must be rejected after net_id recycling"
        );
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 11, 8, &veh_state(recycled, id1, 310.0)));
        assert_eq!(server.vehicles.get(recycled).unwrap().pos[0], 310.0);
    }

    #[test]
    fn multipart_appearance_and_veh_look_out_of_order_sets_and_reconnect() {
        let (mut server, key) = test_server(4);
        let a1: SocketAddr = "127.0.0.1:4211".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:4212".parse().unwrap();
        let a3: SocketAddr = "127.0.0.1:4213".parse().unwrap();

        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let id1 = server.addr_to_id[&a1];

        // Host sends H1 (rel_seq 2, 3), then changes to H2 (rel_seq 4, 5).
        // Simulate reordering: H1 chunk 0 (rel 2), then H2 chunk 0 (rel 4), then LATE H1 chunk 1 (rel 3), then H2 chunk 1 (rel 5).
        let h1_c0 = sealed_reliable_msg(
            &key, id1, 10, 2, 2, 16,
            &ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x1111, chunk_idx: 0, chunk_count: 2, items: vec![(1, 1)] },
        );
        let h1_c1_late = sealed_reliable_msg(
            &key, id1, 10, 3, 3, 16,
            &ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x1111, chunk_idx: 1, chunk_count: 2, items: vec![(2, 2)] },
        );
        let h2_c0 = sealed_reliable_msg(
            &key, id1, 10, 4, 4, 16,
            &ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x2222, chunk_idx: 0, chunk_count: 2, items: vec![(10, 10)] },
        );
        let h2_c1 = sealed_reliable_msg(
            &key, id1, 10, 5, 5, 16,
            &ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x2222, chunk_idx: 1, chunk_count: 2, items: vec![(20, 20)] },
        );

        server.handle_datagram(a1, &h1_c0);
        server.handle_datagram(a1, &h2_c0);
        // Flush previously queued H1 chunk 0 + H2 chunk 0 before testing that late H1 chunk 1 is dropped.
        server.flush_reliable(50);
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &h1_c1_late);
        server.flush_reliable(100);
        let relayed_late_h1 = decode_sent_for(&server, &key, a2).into_iter().any(|(_, p)| {
            matches!(p, Packet::Reliable { msg: ReliableMsg::Appearance { outfit_hash: 0x1111, chunk_idx: 1, .. }, .. })
        });
        assert!(!relayed_late_h1, "late older outfit H1 chunk 1 must not be relayed after newer H2 started");
        server.handle_datagram(a1, &h2_c1);

        // Reconnect / newcomer must receive complete sorted H2 [0, 1], never stale H1.
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a3, &sealed_hello(&key, 30, 1, "Peer3", Protagonist::Any));
        let replayed_h2: Vec<(u32, u8)> = decode_sent_for(&server, &key, a3)
            .into_iter()
            .filter_map(|(_, p)| match p {
                Packet::Reliable { msg: ReliableMsg::Appearance { outfit_hash, chunk_idx, .. }, .. } => Some((outfit_hash, chunk_idx)),
                _ => None,
            })
            .collect();
        assert_eq!(replayed_h2, vec![(0x2222, 0), (0x2222, 1)], "newcomer must receive complete sorted H2");

        // Reconnect MID-PARTIAL H3 (chunk 1 arrives out-of-order first before chunk 0):
        // newcomer must receive complete H2 [0, 1] PLUS pending H3 chunk 1 without clobbering H2!
        server.handle_datagram(
            a1,
            &sealed_reliable_msg(
                &key, id1, 10, 12, 7, 16,
                &ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x2223, chunk_idx: 1, chunk_count: 2, items: vec![(99, 99)] },
            ),
        );
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a3, &sealed_hello(&key, 31, 1, "Peer3", Protagonist::Any));
        let replayed_mid: Vec<(u32, u8)> = decode_sent_for(&server, &key, a3)
            .into_iter()
            .filter_map(|(_, p)| match p {
                Packet::Reliable { msg: ReliableMsg::Appearance { outfit_hash, chunk_idx, .. }, .. } => Some((outfit_hash, chunk_idx)),
                _ => None,
            })
            .collect();
        assert_eq!(
            replayed_mid,
            vec![(0x2222, 0), (0x2222, 1), (0x2223, 1)],
            "reconnect during in-flight partial H3 must still replay last complete H2 plus pending H3 chunk"
        );

        // Same check for shared VehicleAppearance: older L1 chunk arriving after newer L2 chunk must not clobber L2.
        server.handle_datagram(
            a1,
            &sealed_reliable_msg(
                &key, id1, 10, 13, 8, 16,
                &ReliableMsg::VehicleRegister { tag: 9, model: 0xca5, kind: VehicleKind::Ground, pos: [0.0; 3], heading: 0.0, promoted_pop_net_id: 0 },
            ),
        );
        let veh = server.vehicles.iter().find(|v| v.tag == 9).unwrap().net_id;
        let l1_c0 = sealed_reliable_msg(
            &key, id1, 10, 14, 9, 16,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: veh, mode: 1, look_hash: 0xaaaa, chunk_idx: 0, chunk_count: 2, recipes: vec![1] },
        );
        let l1_c1_late = sealed_reliable_msg(
            &key, id1, 10, 15, 10, 16,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: veh, mode: 1, look_hash: 0xaaaa, chunk_idx: 1, chunk_count: 2, recipes: vec![2] },
        );
        let l2_c0 = sealed_reliable_msg(
            &key, id1, 10, 16, 11, 16,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: veh, mode: 1, look_hash: 0xbbbb, chunk_idx: 0, chunk_count: 2, recipes: vec![3] },
        );
        let l2_c1 = sealed_reliable_msg(
            &key, id1, 10, 17, 12, 16,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: veh, mode: 1, look_hash: 0xbbbb, chunk_idx: 1, chunk_count: 2, recipes: vec![4] },
        );
        server.handle_datagram(a1, &l1_c0);
        server.handle_datagram(a1, &l2_c0);
        server.flush_reliable(150);
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &l1_c1_late);
        server.flush_reliable(200);
        let relayed_late_l1 = decode_sent_for(&server, &key, a2).into_iter().any(|(_, p)| {
            matches!(p, Packet::Reliable { msg: ReliableMsg::VehicleAppearance { look_hash: 0xaaaa, chunk_idx: 1, .. }, .. })
        });
        assert!(!relayed_late_l1, "late older VehicleAppearance L1 chunk 1 must not clobber/relay over L2");
        server.handle_datagram(a1, &l2_c1);

        // Same-endpoint reconnect of Host with a new run resets rel_seq=1 and must accept fresh H3 at rel_seq 2.
        server.handle_datagram(a1, &sealed_hello(&key, 11, 1, "Host", Protagonist::Primary));
        server.handle_datagram(
            a1,
            &sealed_reliable_msg(
                &key, id1, 11, 2, 2, 16,
                &ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x3333, chunk_idx: 0, chunk_count: 1, items: vec![(30, 30)] },
            ),
        );
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a2, &sealed_hello(&key, 21, 1, "Guest", Protagonist::Secondary));
        let replayed_h3: Vec<u32> = decode_sent_for(&server, &key, a2)
            .into_iter()
            .filter_map(|(_, p)| match p {
                Packet::Reliable { msg: ReliableMsg::Appearance { outfit_hash, .. }, .. } => Some(outfit_hash),
                _ => None,
            })
            .collect();
        assert_eq!(replayed_h3, vec![0x3333], "fresh outfit after owner same-endpoint reconnect must replace older run outfit");
    }

    #[test]
    fn population_continuity_caches_128m_borders_350m_split_reunion_pause_and_reconnect() {
        let (mut server, key) = test_server(4);
        let a1: SocketAddr = "127.0.0.1:4221".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:4222".parse().unwrap();

        server.handle_datagram_at(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary), 1_000);
        server.handle_datagram_at(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary), 1_000);
        let id1 = server.addr_to_id[&a1];
        let id2 = server.addr_to_id[&a2];

        let mut p1 = 2u32;
        let mut r1 = 2u32;
        let mut p2 = 2u32;
        let r2 = 2u32;

        let send_ps = |srv: &mut Server<TestCapture>, addr: SocketAddr, id: u8, run: u32, pkt: &mut u32, x: f32, flags: u16, ts: u64| {
            let n = *pkt;
            *pkt += 1;
            let st = PlayerState { model_key: 100, pos: [x, 60.0, 3.0], flags, ..PlayerState::default() };
            srv.handle_datagram_at(addr, &seal_unreliable(&key, id, run, n, &UnreliableMsg::PlayerState(st)), ts);
        };

        let mk_pop_veh = |local_id, model_hash, x| PopVehState {
            net_id: local_id,
            entity_gen: 1,
            kind: PopVehKind::Ambient,
            veh_kind: VehicleKind::Ground,
            priority_tier: 0,
            pop_type: 5,
            model_hash,
            look_hash: 0,
            pos: [x, 60.0, 3.0],
            vel: [1.0, 0.0, 0.0],
            rot: [0.0; 3],
            steer_i8: 0,
            flags: 0,
        };
        let mk_pop_ped = |local_id, model_hash, x| PopPedState {
            net_id: local_id,
            entity_gen: 1,
            kind: PopPedKind::Ambient,
            priority_tier: 0,
            model_hash,
            pos: [x, 62.0, 3.0],
            vel: [0.5, 0.0, 0.0],
            heading: 0.0,
            health: 200,
            weapon: 0,
            variation_hash: 0,
            flags: 0,
            veh_net_id: 0,
            seat: 0,
        };

        // 1. Both near 128 m border (cell (0,0)): Host is Owner, Guest is Mirror.
        send_ps(&mut server, a1, id1, 10, &mut p1, 124.0, 0, 1_000);
        send_ps(&mut server, a2, id2, 20, &mut p2, 126.0, 0, 1_000);
        server.step_zones(1_000);
        server.flush_reliable(1_000);

        // Host buffers pending pop look + damage for local_id 55 (a vehicle that never registers!),
        // then time advances past POP_ENTITY_STALE_MS while Host still owns shared cells.
        let stale_dmg = VehicleDamageState {
            engine_hp: 250,
            body_hp: 300,
            petrol_hp: 400,
            entity_hp: 350,
            tyre_burst_mask: 0x05,
            window_broken_mask: 0x03,
            door_broken_mask: 0x01,
            dirt_tenths: 120,
            fixed_epoch: 0,
            ..VehicleDamageState::default()
        };
        let n = p1; p1 += 1; let seq = r1; r1 += 1;
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(
                &key, id1, 10, n, seq, 16,
                &ReliableMsg::VehicleAppearance { is_pop: true, net_id: 55, mode: 1, look_hash: 0xdead, chunk_idx: 0, chunk_count: 1, recipes: vec![99] },
            ),
            1_000,
        );
        let n = p1; p1 += 1; let seq = r1; r1 += 1;
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(
                &key, id1, 10, n, seq, 16,
                &ReliableMsg::VehicleDamage { is_pop: true, net_id: 55, damage: stale_dmg },
            ),
            1_000,
        );
        // Keep players fresh while > POP_ENTITY_STALE_MS passes; stale pending entries for local_id 55 must expire!
        let mut t = 1_500u64;
        for _ in 0..8 {
            send_ps(&mut server, a1, id1, 10, &mut p1, 124.0, 0, t);
            send_ps(&mut server, a2, id2, 20, &mut p2, 126.0, 0, t);
            server.step_zones(t);
            server.pump_world_population(t);
            t += 1_000;
        }
        // Now a brand-new car reuses local_id 55: it must NOT inherit stale pending look 0xdead or stale damage!
        let n = p1; p1 += 1;
        server.handle_datagram_at(
            a1,
            &seal_unreliable(
                &key, id1, 10, n,
                &UnreliableMsg::PopVehBatch { pop_epoch: 0, cell_x: 0, cell_y: 0, seq: 1, entities: vec![mk_pop_veh(55, 0x1010, 125.0)] },
            ),
            t,
        );
        let canon_55 = server.owner_to_canon[&(id1, true, 55)];
        assert!(
            !server.pop_veh_looks.contains_key(&canon_55),
            "expired pending pop VehicleAppearance must not poison a later car reusing local_id 55"
        );
        assert!(
            !server.pop_veh_damage.contains_key(&canon_55),
            "expired pending pop VehicleDamage must not poison a later car reusing local_id 55"
        );

        // 2. Repeated 128 m cell border crossings (x = 124 <-> 132): Host keeps canonical IDs & look/damage without churn/duplication.
        let n = p1; p1 += 1; let seq = r1;
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(
                &key, id1, 10, n, seq, 16,
                &ReliableMsg::VehicleAppearance { is_pop: true, net_id: 55, mode: 1, look_hash: 0xface, chunk_idx: 0, chunk_count: 1, recipes: vec![7] },
            ),
            t,
        );
        let n = p1; p1 += 1;
        server.handle_datagram_at(
            a1,
            &seal_unreliable(
                &key, id1, 10, n,
                &UnreliableMsg::PopPedBatch { pop_epoch: 0, cell_x: 0, cell_y: 0, seq: 2, entities: vec![mk_pop_ped(66, 0x2020, 125.0)] },
            ),
            t,
        );
        let canon_ped_66 = server.owner_to_canon[&(id1, false, 66)];
        for step in 0..6u64 {
            t += 500;
            let x = if step % 2 == 0 { 132.0 } else { 124.0 };
            send_ps(&mut server, a1, id1, 10, &mut p1, x, 0, t);
            send_ps(&mut server, a2, id2, 20, &mut p2, x + 2.0, 0, t);
            server.step_zones(t);
            let n = p1; p1 += 1;
            server.handle_datagram_at(
                a1,
                &seal_unreliable(
                    &key, id1, 10, n,
                    &UnreliableMsg::PopVehBatch { pop_epoch: 0, cell_x: 0, cell_y: 0, seq: 10 + step as u16, entities: vec![mk_pop_veh(55, 0x1010, x + 1.0)] },
                ),
                t,
            );
            let n = p1; p1 += 1;
            server.handle_datagram_at(
                a1,
                &seal_unreliable(
                    &key, id1, 10, n,
                    &UnreliableMsg::PopPedBatch { pop_epoch: 0, cell_x: 0, cell_y: 0, seq: 20 + step as u16, entities: vec![mk_pop_ped(66, 0x2020, x + 1.0)] },
                ),
                t,
            );
            server.pump_world_population(t);
        }
        assert_eq!(server.owner_to_canon.get(&(id1, true, 55)), Some(&canon_55), "car canon ID must persist across 128 m crossings");
        assert_eq!(server.owner_to_canon.get(&(id1, false, 66)), Some(&canon_ped_66), "ped canon ID must persist across 128 m crossings");
        assert!(server.pop_veh_looks.contains_key(&canon_55), "vehicle look cache must persist across 128 m crossings");

        // 3. Pause handover A -> B: Host's old entities retire, Guest registers B's own entities,
        //    and subsequent step_zones/reconcile NEVER erase B's new entities or duplicate them.
        t += 500;
        send_ps(&mut server, a1, id1, 10, &mut p1, 124.0, pflag::PAUSED, t);
        send_ps(&mut server, a2, id2, 20, &mut p2, 126.0, 0, t);
        server.step_zones(t);
        assert!(server.zones.entity(canon_55).is_none(), "paused old owner's car must be retired");
        assert!(server.zones.entity(canon_ped_66).is_none(), "paused old owner's ped must be retired");
        assert!(!server.pop_veh_looks.contains_key(&canon_55), "retired car look cache must be cleaned");

        // Guest (new owner) registers B's car & ped, plus look & damage.
        let n = p2; p2 += 1;
        server.handle_datagram_at(
            a2,
            &seal_unreliable(
                &key, id2, 20, n,
                &UnreliableMsg::PopVehBatch { pop_epoch: 0, cell_x: 0, cell_y: 0, seq: 1, entities: vec![mk_pop_veh(55, 0x3030, 126.0)] },
            ),
            t,
        );
        let n = p2; p2 += 1;
        server.handle_datagram_at(
            a2,
            &seal_unreliable(
                &key, id2, 20, n,
                &UnreliableMsg::PopPedBatch { pop_epoch: 0, cell_x: 0, cell_y: 0, seq: 2, entities: vec![mk_pop_ped(66, 0x4040, 126.0)] },
            ),
            t,
        );
        let b_veh = server.owner_to_canon[&(id2, true, 55)];
        let b_ped = server.owner_to_canon[&(id2, false, 66)];
        assert_ne!(b_veh, canon_55, "new owner must receive fresh canonical ID");
        assert_ne!(b_ped, canon_ped_66);
        let n = p2; p2 += 1; let seq = r2;
        server.handle_datagram_at(
            a2,
            &sealed_reliable_msg(
                &key, id2, 20, n, seq, 16,
                &ReliableMsg::VehicleAppearance { is_pop: true, net_id: 55, mode: 1, look_hash: 0xb00b, chunk_idx: 0, chunk_count: 1, recipes: vec![42] },
            ),
            t,
        );
        // Another zone tick while A stays paused must keep B's entities intact (never erase new owner!).
        t += 500;
        send_ps(&mut server, a1, id1, 10, &mut p1, 124.0, pflag::PAUSED, t);
        send_ps(&mut server, a2, id2, 20, &mut p2, 126.0, 0, t);
        server.step_zones(t);
        server.pump_world_population(t);
        assert!(server.zones.entity(b_veh).is_some(), "new owner B's car must not be erased");
        assert!(server.zones.entity(b_ped).is_some(), "new owner B's ped must not be erased");
        assert_eq!(server.pop_veh_meta.len(), 1, "no duplicate population vehicles");
        assert_eq!(server.pop_ped_meta.len(), 1, "no duplicate population peds");

        // 4. Separate >350 m (solo split) -> all shared population entities & caches clear cleanly -> reunite!
        t += 500;
        send_ps(&mut server, a1, id1, 10, &mut p1, 124.0, 0, t);
        send_ps(&mut server, a2, id2, 20, &mut p2, 520.0, 0, t);
        server.step_zones(t);
        server.pump_world_population(t);
        assert!(server.pop_veh_meta.is_empty(), ">350 m separation must retire shared pop vehicles");
        assert!(server.pop_ped_meta.is_empty(), ">350 m separation must retire shared pop peds");
        assert!(server.pop_veh_looks.is_empty());
        assert!(server.pop_veh_damage.is_empty());

        // Reunite at x=520: Host reclaims authority cleanly and Guest reconnects receiving fresh Spawn + model_hash.
        t += 500;
        send_ps(&mut server, a1, id1, 10, &mut p1, 518.0, 0, t);
        send_ps(&mut server, a2, id2, 20, &mut p2, 520.0, 0, t);
        server.step_zones(t);
        let n = p1; p1 += 1;
        server.handle_datagram_at(
            a1,
            &seal_unreliable(
                &key, id1, 10, n,
                &UnreliableMsg::PopVehBatch { pop_epoch: 0, cell_x: 4, cell_y: 0, seq: 30, entities: vec![mk_pop_veh(77, 0x5050, 519.0)] },
            ),
            t,
        );
        let old_host_77 = server.owner_to_canon[&(id1, true, 77)];
        let _ = p1;
        let _ = p2;
        server.handle_datagram_at(a2, &sealed_hello(&key, 21, 1, "Guest", Protagonist::Secondary), t);
        // Ack welcome so Guest receives population spawns after reconnect.
        server.handle_datagram_at(a2, &seal_unreliable(&key, id2, 21, 2, &UnreliableMsg::RelAck { ack: 1, ack_bits: 0 }), t);
        server.socket.0.borrow_mut().clear();
        t += 500;
        server.pump_world_population(t);
        let spawned_after_reunite = decode_sent_for(&server, &key, a2).into_iter().any(|(_, p)| {
            matches!(p, Packet::Unreliable(UnreliableMsg::PopVehBatch { entities, .. }) if entities.iter().any(|e| e.model_hash == 0x5050))
        });
        assert!(spawned_after_reunite, "reconnected Guest after >350 m reunion must receive full model_hash spawn");

        // 5. Same-endpoint reconnect of the population OWNER with a new run must purge its old-run
        //    population entities & pending caches cleanly so reused local IDs never collide/poison mirrors.
        t += 500;
        server.handle_datagram_at(a1, &sealed_hello(&key, 11, 1, "Host", Protagonist::Primary), t);
        assert!(server.zones.entity(old_host_77).is_none(), "owner reconnect with new run must retire old-run pop entities");
        assert!(server.owner_to_canon.is_empty(), "owner reconnect must clear old owner_to_canon");
        assert!(server.pop_veh_looks_pending.is_empty());
        assert!(server.pop_veh_damage_pending.is_empty());
        // Host resumes in run 11 with a brand-new car reusing local_id 77 (different model 0x6060).
        server.handle_datagram_at(
            a1,
            &seal_unreliable(
                &key, id1, 11, 2,
                &UnreliableMsg::PopVehBatch { pop_epoch: 0, cell_x: 4, cell_y: 0, seq: 1, entities: vec![mk_pop_veh(77, 0x6060, 519.0)] },
            ),
            t,
        );
        let new_host_77 = server.owner_to_canon[&(id1, true, 77)];
        assert_ne!(new_host_77, old_host_77, "owner new run must allocate fresh canonical ID");
        server.socket.0.borrow_mut().clear();
        t += 500;
        server.pump_world_population(t);
        let spawned_new_run = decode_sent_for(&server, &key, a2).into_iter().any(|(_, p)| {
            matches!(p, Packet::Unreliable(UnreliableMsg::PopVehBatch { entities, .. }) if entities.iter().any(|e| e.model_hash == 0x6060))
        });
        assert!(spawned_new_run, "mirror must receive fresh spawn for owner's new-run population entity");
    }

    #[test]
    fn cr1_aba_appearance_and_veh_look_reordering_and_cr4_incomplete_replay() {
        let (mut server, key) = test_server(4);
        let a1: SocketAddr = "127.0.0.1:4301".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:4302".parse().unwrap();
        let a3: SocketAddr = "127.0.0.1:4303".parse().unwrap();

        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let id1 = server.addr_to_id[&a1];

        // CR-1 (Appearance A -> B -> A):
        // 1. Complete 2-chunk H1 (rel_seq 2, 3).
        server.handle_datagram(a1, &sealed_reliable_msg(
            &key, id1, 10, 2, 2, 16,
            &ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x1111, chunk_idx: 0, chunk_count: 2, items: vec![(1, 1)] },
        ));
        server.handle_datagram(a1, &sealed_reliable_msg(
            &key, id1, 10, 3, 3, 16,
            &ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x1111, chunk_idx: 1, chunk_count: 2, items: vec![(2, 2)] },
        ));
        server.flush_reliable(50);

        // 2. Host switches to 1-chunk H2 (rel_seq 4, DELAYED) and back to 2-chunk H1 (rel_seq 5, 6).
        let delayed_h2 = sealed_reliable_msg(
            &key, id1, 10, 4, 4, 16,
            &ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x2222, chunk_idx: 0, chunk_count: 1, items: vec![(9, 9)] },
        );
        let h1_gen2_c0 = sealed_reliable_msg(
            &key, id1, 10, 5, 5, 16,
            &ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x1111, chunk_idx: 0, chunk_count: 2, items: vec![(1, 1)] },
        );
        let h1_gen2_c1 = sealed_reliable_msg(
            &key, id1, 10, 6, 6, 16,
            &ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x1111, chunk_idx: 1, chunk_count: 2, items: vec![(2, 2)] },
        );
        server.handle_datagram(a1, &h1_gen2_c0);
        server.flush_reliable(100);
        server.socket.0.borrow_mut().clear();

        // Delayed H2 (rel_seq 4) arriving AFTER H1 gen2 c0 (rel_seq 5) MUST be rejected and NOT broadcast!
        server.handle_datagram(a1, &delayed_h2);
        server.flush_reliable(150);
        let leaked_h2 = decode_sent_for(&server, &key, a2).into_iter().any(|(_, p)| {
            matches!(p, Packet::Reliable { msg: ReliableMsg::Appearance { outfit_hash: 0x2222, .. }, .. })
        });
        assert!(!leaked_h2, "CR-1: delayed stale H2 (rel 4) must not clobber or relay after H1 gen2 (rel 5)");
        server.handle_datagram(a1, &h1_gen2_c1);

        // Newcomer / reconnect MUST receive complete H1 [0, 1], never stale H2 or half-assembled H1!
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a3, &sealed_hello(&key, 30, 1, "Peer3", Protagonist::Any));
        let replayed: Vec<(u32, u8)> = decode_sent_for(&server, &key, a3)
            .into_iter()
            .filter_map(|(_, p)| match p {
                Packet::Reliable { msg: ReliableMsg::Appearance { outfit_hash, chunk_idx, .. }, .. } => Some((outfit_hash, chunk_idx)),
                _ => None,
            })
            .collect();
        assert_eq!(replayed, vec![(0x1111, 0), (0x1111, 1)], "CR-1: newcomer must receive complete H1 [0, 1]");

        // CR-1 + CR-4 (Shared VehicleAppearance L1 -> L2 -> L1 AND mid-flight incomplete replay):
        server.handle_datagram(a1, &sealed_reliable_msg(
            &key, id1, 10, 7, 7, 16,
            &ReliableMsg::VehicleRegister { tag: 5, model: 0xca5, kind: VehicleKind::Ground, pos: [0.0; 3], heading: 0.0, promoted_pop_net_id: 0 },
        ));
        let veh = server.vehicles.iter().find(|v| v.tag == 5).unwrap().net_id;
        // Complete L1 (rel 8, 9).
        server.handle_datagram(a1, &sealed_reliable_msg(
            &key, id1, 10, 8, 8, 16,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: veh, mode: 1, look_hash: 0xaaaa, chunk_idx: 0, chunk_count: 2, recipes: vec![1] },
        ));
        server.handle_datagram(a1, &sealed_reliable_msg(
            &key, id1, 10, 9, 9, 16,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: veh, mode: 1, look_hash: 0xaaaa, chunk_idx: 1, chunk_count: 2, recipes: vec![2] },
        ));
        server.flush_reliable(200);

        // Switch L1 -> L2 (rel 10, DELAYED) -> L1 gen2 (rel 11, 12).
        let delayed_l2 = sealed_reliable_msg(
            &key, id1, 10, 10, 10, 16,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: veh, mode: 1, look_hash: 0xbbbb, chunk_idx: 0, chunk_count: 1, recipes: vec![9] },
        );
        server.handle_datagram(a1, &sealed_reliable_msg(
            &key, id1, 10, 11, 11, 16,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: veh, mode: 1, look_hash: 0xaaaa, chunk_idx: 0, chunk_count: 2, recipes: vec![1] },
        ));
        server.flush_reliable(250);
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a1, &delayed_l2);
        server.flush_reliable(300);
        let leaked_l2 = decode_sent_for(&server, &key, a2).into_iter().any(|(_, p)| {
            matches!(p, Packet::Reliable { msg: ReliableMsg::VehicleAppearance { look_hash: 0xbbbb, .. }, .. })
        });
        assert!(!leaked_l2, "CR-1: delayed stale L2 must not clobber or relay after L1 gen2 started");
        server.handle_datagram(a1, &sealed_reliable_msg(
            &key, id1, 10, 12, 12, 16,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: veh, mode: 1, look_hash: 0xaaaa, chunk_idx: 1, chunk_count: 2, recipes: vec![2] },
        ));

        // CR-4: Start a new 2-chunk look L3 (chunk 1 arrives first, mid-flight).
        // Reconnecting Peer3 MUST still receive complete L1 [0, 1] PLUS pending L3 chunk 1!
        server.handle_datagram(a1, &sealed_reliable_msg(
            &key, id1, 10, 13, 13, 16,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: veh, mode: 1, look_hash: 0xcccc, chunk_idx: 1, chunk_count: 2, recipes: vec![77] },
        ));
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a3, &sealed_hello(&key, 31, 1, "Peer3", Protagonist::Any));
        let replayed_veh: Vec<(u32, u8)> = decode_sent_for(&server, &key, a3)
            .into_iter()
            .filter_map(|(_, p)| match p {
                Packet::Reliable { msg: ReliableMsg::VehicleAppearance { net_id, look_hash, chunk_idx, .. }, .. } if net_id == veh => {
                    Some((look_hash, chunk_idx))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            replayed_veh,
            vec![(0xaaaa, 0), (0xaaaa, 1), (0xcccc, 1)],
            "CR-4: newcomer joining mid-flight L3 must preserve last complete L1 plus pending L3 chunk"
        );

        // Same-endpoint reconnect of Host with a new run resets rel_seq floors cleanly so rel_seq 2 accepts fresh H3/L4.
        server.handle_datagram(a1, &sealed_hello(&key, 11, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a1, &sealed_reliable_msg(
            &key, id1, 11, 2, 2, 16,
            &ReliableMsg::Appearance { player_id: id1, model_key: 100, outfit_hash: 0x3333, chunk_idx: 0, chunk_count: 1, items: vec![(3, 3)] },
        ));
        server.handle_datagram(a1, &sealed_reliable_msg(
            &key, id1, 11, 3, 3, 16,
            &ReliableMsg::VehicleAppearance { is_pop: false, net_id: veh, mode: 1, look_hash: 0xdddd, chunk_idx: 0, chunk_count: 1, recipes: vec![88] },
        ));
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a3, &sealed_hello(&key, 32, 1, "Peer3", Protagonist::Any));
        let post_recon_outfits: Vec<u32> = decode_sent_for(&server, &key, a3)
            .into_iter()
            .filter_map(|(_, p)| match p {
                Packet::Reliable { msg: ReliableMsg::Appearance { outfit_hash, .. }, .. } => Some(outfit_hash),
                _ => None,
            })
            .collect();
        let post_recon_looks: Vec<u32> = decode_sent_for(&server, &key, a3)
            .into_iter()
            .filter_map(|(_, p)| match p {
                Packet::Reliable { msg: ReliableMsg::VehicleAppearance { net_id, look_hash, .. }, .. } if net_id == veh => Some(look_hash),
                _ => None,
            })
            .collect();
        assert_eq!(post_recon_outfits, vec![0x3333]);
        assert_eq!(post_recon_looks, vec![0xdddd]);
    }

    #[test]
    fn cr2_stale_and_retransmitted_vehicle_control_boundaries() {
        let (mut server, key) = test_server(4);
        let a1: SocketAddr = "127.0.0.1:4311".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:4312".parse().unwrap();

        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let id1 = server.addr_to_id[&a1];
        let id2 = server.addr_to_id[&a2];

        let on_foot = |x| UnreliableMsg::PlayerState(PlayerState { model_key: 100, pos: [x, 0.0, 3.0], ..PlayerState::default() });

        // Host registers v1 and exits so v1 is empty (owned by Host).
        server.handle_datagram(a1, &sealed_reliable_msg(
            &key, id1, 10, 2, 2, 16,
            &ReliableMsg::VehicleRegister { tag: 1, model: 0xca5, kind: VehicleKind::Ground, pos: [10.0, 0.0, 3.0], heading: 0.0, promoted_pop_net_id: 0 },
        ));
        let v1 = server.vehicles.iter().find(|v| v.tag == 1).unwrap().net_id;
        server.handle_datagram(a1, &seal_unreliable(&key, id1, 10, 3, &on_foot(10.0)));
        server.flush_reliable(50);

        // 1. Stale non-retransmitted VehicleRequestControl (pkt 25) arriving AFTER newer PlayerState(on_foot, pkt 26)
        //    MUST NOT flip ownership of v1 or broadcast VehicleOwnerChanged to Host!
        let stale_req = sealed_reliable_msg(
            &key, id2, 20, 25, 2, 16,
            &ReliableMsg::VehicleRequestControl { net_id: v1, seat: coop_proto::DRIVER_SEAT },
        );
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 26, &on_foot(20.0)));
        server.flush_reliable(100);
        server.socket.0.borrow_mut().clear();
        server.handle_datagram(a2, &stale_req);
        server.flush_reliable(150);
        assert_eq!(server.vehicles.get(v1).unwrap().owner_id, id1, "CR-2: stale VehicleRequestControl must not flip ownership");
        assert_eq!(server.vehicles.get(v1).unwrap().driver(), None);
        let flipped_for_host = decode_sent_for(&server, &key, a1).into_iter().any(|(_, p)| {
            matches!(p, Packet::Reliable { msg: ReliableMsg::VehicleOwnerChanged { net_id, .. }, .. } if net_id == v1)
        });
        assert!(!flipped_for_host, "CR-2: stale VehicleRequestControl must not broadcast VehicleOwnerChanged");

        // 2. Retransmitted VehicleRequestControl (rel_seq 3, originally lost, retransmitted at outer pkt 40)
        //    AFTER a newer reliable message (rel_seq 4, e.g., Ping at pkt 30) and newer PlayerState(on_foot, pkt 32):
        //    because rel_seq 3 < max_rel_seq 4, server knows it predates pkt 30 <= pkt 32 -> MUST refuse ownership flip!
        server.handle_datagram(a2, &sealed_reliable_msg(&key, id2, 20, 30, 4, 16, &ReliableMsg::Ping { sent_ms: 300 }));
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 32, &on_foot(22.0)));
        server.flush_reliable(200);
        server.socket.0.borrow_mut().clear();
        // Retransmitted rel_seq 3 with fresh higher outer pkt 40!
        server.handle_datagram(a2, &sealed_reliable_msg(
            &key, id2, 20, 40, 3, 16,
            &ReliableMsg::VehicleRequestControl { net_id: v1, seat: coop_proto::DRIVER_SEAT },
        ));
        server.flush_reliable(250);
        assert_eq!(
            server.vehicles.get(v1).unwrap().owner_id,
            id1,
            "CR-2: retransmitted older rel_seq behind newer reliable+on_foot must not flip ownership"
        );
        assert_eq!(server.vehicles.get(v1).unwrap().driver(), None);
        // In-flight PlayerState pkt 35 (< 40, > 32) MUST STILL BE ACCEPTED (retransmit did not inflate last_player_state_pkt to 40!).
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 35, &on_foot(25.0)));
        assert_eq!(server.peers[&id2].latest_state.unwrap().pos[0], 25.0, "CR-2: in-flight PlayerState must not be dropped");

        // 3. Documented protocol-boundary case: a retransmitted VehicleRequestControl (rel_seq 5 > max 4,
        //    zero intervening reliable messages) arrives at outer pkt 50 after on_foot pkt 45.
        //    Without a wire-level initial-send/retransmit field, v25 cannot distinguish this from a fresh
        //    board at pkt 50, so control is granted; however, in-flight PlayerState 46..49 are STILL accepted
        //    for movement (never stalled), and the very next on-foot PlayerState (pkt 51 > 50) immediately clears driver!
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 45, &on_foot(30.0)));
        server.handle_datagram(a2, &sealed_reliable_msg(
            &key, id2, 20, 50, 5, 16,
            &ReliableMsg::VehicleRequestControl { net_id: v1, seat: coop_proto::DRIVER_SEAT },
        ));
        assert_eq!(server.vehicles.get(v1).unwrap().owner_id, id2);
        // In-flight PlayerState pkt 48 (< 50) STILL updates peer position smoothly (no freeze)!
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 48, &on_foot(33.0)));
        assert_eq!(server.peers[&id2].latest_state.unwrap().pos[0], 33.0, "in-flight PlayerState must not stall");
        // Next PlayerState pkt 51 (> 50) immediately clears driver occupancy!
        server.handle_datagram(a2, &seal_unreliable(&key, id2, 20, 51, &on_foot(35.0)));
        assert_eq!(server.vehicles.get(v1).unwrap().driver(), None, "next on-foot PlayerState clears driver immediately");
    }

    #[test]
    fn cr3_late_pop_look_and_damage_after_despawn_never_poison_reused_local_id() {
        let (mut server, key) = test_server(4);
        let a1: SocketAddr = "127.0.0.1:4321".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:4322".parse().unwrap();

        server.handle_datagram_at(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary), 1_000);
        server.handle_datagram_at(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary), 1_000);
        let id1 = server.addr_to_id[&a1];
        let id2 = server.addr_to_id[&a2];

        let st = |x| UnreliableMsg::PlayerState(PlayerState { model_key: 100, pos: [x, 60.0, 3.0], ..PlayerState::default() });
        server.handle_datagram_at(a1, &seal_unreliable(&key, id1, 10, 2, &st(10.0)), 1_000);
        server.handle_datagram_at(a2, &seal_unreliable(&key, id2, 20, 2, &st(12.0)), 1_000);
        server.step_zones(1_000);

        let mk_veh = |local_id, model_hash| PopVehState {
            net_id: local_id,
            entity_gen: 1,
            kind: PopVehKind::Ambient,
            veh_kind: VehicleKind::Ground,
            priority_tier: 0,
            pop_type: 5,
            model_hash,
            look_hash: 0,
            pos: [15.0, 60.0, 3.0],
            vel: [1.0, 0.0, 0.0],
            rot: [0.0; 3],
            steer_i8: 0,
            flags: 0,
        };

        // 1. Old vehicle local_id=7 registers at pkt 3.
        server.handle_datagram_at(
            a1,
            &seal_unreliable(&key, id1, 10, 3, &UnreliableMsg::PopVehBatch { pop_epoch: 0, cell_x: 0, cell_y: 0, seq: 1, entities: vec![mk_veh(7, 0x1001)] }),
            1_000,
        );
        // Old vehicle's VehicleAppearance (rel 2) and VehicleDamage (rel 3) are DELAYED (or even retransmitted at high outer pkt 80, 81!).
        let late_old_look = sealed_reliable_msg(
            &key, id1, 10, 80, 2, 16,
            &ReliableMsg::VehicleAppearance { is_pop: true, net_id: 7, mode: 1, look_hash: 0xdead, chunk_idx: 0, chunk_count: 1, recipes: vec![99] },
        );
        let late_old_dmg = sealed_reliable_msg(
            &key, id1, 10, 81, 3, 16,
            &ReliableMsg::VehicleDamage { is_pop: true, net_id: 7, damage: VehicleDamageState { engine_hp: 50, tyre_burst_mask: 0xf, ..VehicleDamageState::default() } },
        );
        // 2. PopDespawn(vehicles=[7]) arrives at pkt 10, rel_seq 4 (Host still owns shared cell!).
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(&key, id1, 10, 10, 4, 16, &ReliableMsg::PopDespawn { pop_epoch: 0, reason: 0, peds: vec![], vehicles: vec![7] }),
            1_500,
        );
        assert!(!server.owner_to_canon.contains_key(&(id1, true, 7)));

        // 3. Delayed/retransmitted old look (rel 2 < 4) & old damage (rel 3 < 4) arrive AFTER PopDespawn!
        server.handle_datagram_at(a1, &late_old_look, 2_000);
        server.handle_datagram_at(a1, &late_old_dmg, 2_000);
        assert!(
            !server.pop_veh_looks_pending.contains_key(&(id1, 7)),
            "CR-3: late VehicleAppearance after PopDespawn must not enter pop_veh_looks_pending"
        );
        assert!(
            !server.pop_veh_damage_pending.contains_key(&(id1, 7)),
            "CR-3: late VehicleDamage after PopDespawn must not enter pop_veh_damage_pending"
        );

        // 4. Brand-new vehicle reuses local_id=7 within POP_ENTITY_STALE_MS: MUST NOT inherit old look/damage!
        server.handle_datagram_at(
            a1,
            &seal_unreliable(&key, id1, 10, 82, &UnreliableMsg::PopVehBatch { pop_epoch: 0, cell_x: 0, cell_y: 0, seq: 2, entities: vec![mk_veh(7, 0x2002)] }),
            2_500,
        );
        let new_canon = server.owner_to_canon[&(id1, true, 7)];
        assert!(!server.pop_veh_looks.contains_key(&new_canon), "CR-3: reused local_id 7 must not inherit old look");
        assert!(!server.pop_veh_damage.contains_key(&new_canon), "CR-3: reused local_id 7 must not inherit old damage");

        // 5. Fresh look (rel 5 > 4) for the reused local_id=7 IS accepted cleanly!
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(
                &key, id1, 10, 83, 5, 16,
                &ReliableMsg::VehicleAppearance { is_pop: true, net_id: 7, mode: 1, look_hash: 0xbeef, chunk_idx: 0, chunk_count: 1, recipes: vec![7] },
            ),
            2_600,
        );
        assert!(server.pop_veh_looks.contains_key(&new_canon), "fresh look after PopDespawn must be accepted");

        // 6. Bounded memory & lifetime: despawn rel_seq tombstones cap at MAX_PEER_POP_TOMBSTONES and expire via pump_world_population.
        for extra in 100u16..420u16 {
            server.peers.get_mut(&id1).unwrap().record_pop_veh_despawn_rel(extra, Some(u32::from(extra)), 2_600);
        }
        assert!(server.peers[&id1].pop_veh_despawn_rel_seq.len() <= MAX_PEER_POP_TOMBSTONES);
        server.pump_world_population(2_600 + POP_ENTITY_STALE_MS * 2 + 1);
        assert!(server.peers[&id1].pop_veh_despawn_rel_seq.is_empty(), "despawn rel_seq tombstones must expire");
    }

    #[test]
    fn story_server_enforces_primary_authority_ordering_reconnect_host_change_and_activity_coexistence() {
        use coop_proto::{PRIMARY_MODEL_KEY, SECONDARY_MODEL_KEY, StoryAction, StoryCmd, StoryOutcome, StoryPhase};

        let (mut server, key) = test_server(4);
        let a1: SocketAddr = "127.0.0.1:41001".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:41002".parse().unwrap();
        let a3: SocketAddr = "127.0.0.1:41003".parse().unwrap();

        // 0. Incompatible protocol version in Hello is refused cleanly.
        let bad_hello = sealed_reliable_msg(
            &key,
            0,
            5,
            1,
            1,
            0,
            &ReliableMsg::Hello {
                client_ver: VERSION.saturating_sub(1),
                name: "OldClient".into(),
                requested_role: Protagonist::Primary,
            },
        );
        server.handle_datagram_at(a1, &bad_hello, 100);
        let refused = decode_sent_for(&server, &key, a1);
        assert!(refused.iter().any(|(_, p)| matches!(p, Packet::Reliable { msg: ReliableMsg::Refuse { reason: RefuseReason::BadVersion }, .. })));
        assert!(server.peers.is_empty());

        // 1. Primary (Host #1) and Secondary (Guest #2) join.
        server.handle_datagram_at(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary), 200);
        server.handle_datagram_at(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary), 210);
        let id1 = server.addr_to_id[&a1];
        let id2 = server.addr_to_id[&a2];
        assert_eq!(server.story.snapshot().host_id, id1);
        assert_eq!(server.story.snapshot().phase, StoryPhase::Idle);

        // Start a free-roam mini-activity while Idle (must work normally).
        server.handle_datagram_at(
            a1,
            &seal_unreliable(
                &key,
                id1,
                10,
                2,
                &UnreliableMsg::PlayerState(PlayerState {
                    player_id: id1,
                    seq: 1,
                    time_ms: 220,
                    pos: [10.0, 20.0, 3.0],
                    health: 200,
                    max_health: 200,
                    model_key: PRIMARY_MODEL_KEY,
                    ..PlayerState::default()
                }),
            ),
            220,
        );
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(
                &key,
                id1,
                10,
                3,
                2,
                16,
                &ReliableMsg::ActivityCmd { action: activity::ACTION_START, kind: activity::KIND_HOLDOUT, param: 30 },
            ),
            230,
        );
        assert_ne!(server.activities.snapshot().phase_code, 0, "activity must run freely in StoryPhase::Idle");

        // 2. Guest IN_MISSION flag & Guest StoryCmd are strictly ignored.
        server.handle_datagram_at(
            a2,
            &seal_unreliable(
                &key,
                id2,
                20,
                2,
                &UnreliableMsg::PlayerState(PlayerState {
                    player_id: id2,
                    seq: 1,
                    time_ms: 240,
                    pos: [12.0, 20.0, 3.0],
                    flags: pflag::IN_MISSION,
                    health: 200,
                    max_health: 200,
                    model_key: SECONDARY_MODEL_KEY,
                    ..PlayerState::default()
                }),
            ),
            240,
        );
        assert_eq!(server.story.snapshot().phase, StoryPhase::Idle, "guest must never start story mission");

        // 3. Host enters Mission 1 -> active Holdout cancels cleanly and new Holdout start is blocked.
        let p_in_mission_pkt4 = seal_unreliable(
            &key,
            id1,
            10,
            4,
            &UnreliableMsg::PlayerState(PlayerState {
                player_id: id1,
                seq: 2,
                time_ms: 300,
                pos: [10.0, 20.0, 3.0],
                flags: pflag::IN_MISSION,
                health: 200,
                max_health: 200,
                model_key: PRIMARY_MODEL_KEY,
                ..PlayerState::default()
            }),
        );
        server.handle_datagram_at(a1, &p_in_mission_pkt4, 300);
        let st = server.story.snapshot();
        assert_eq!((st.phase, st.mission_seq, st.attempt_seq), (StoryPhase::Active, 1, 1));
        assert_eq!(server.activities.snapshot().phase_code, 0, "active mini-activity cancels on mission start");
        let sess = st.session_id;

        server.handle_datagram_at(
            a2,
            &sealed_reliable_msg(
                &key,
                id2,
                20,
                3,
                2,
                16,
                &ReliableMsg::ActivityCmd { action: activity::ACTION_START, kind: activity::KIND_HOLDOUT, param: 30 },
            ),
            310,
        );
        assert_eq!(server.activities.snapshot().phase_code, 0, "activity start must be blocked during story mission");

        // Guest cannot set objective or confirm complete.
        let active_rev = st.revision;
        server.handle_datagram_at(
            a2,
            &sealed_reliable_msg(
                &key,
                id2,
                20,
                4,
                3,
                16,
                &ReliableMsg::StoryCmd(StoryCmd {
                    action: StoryAction::SetObjective,
                    session_id: sess,
                    mission_seq: 1,
                    attempt_seq: 1,
                    expected_revision: active_rev,
                    cmd_seq: 1,
                    objective_pos: Some([50.0, 60.0, 7.0]),
                }),
            ),
            320,
        );
        assert_eq!(server.story.snapshot().objective_pos, None);

        // Host marks explicit objective -> visible in authoritative snapshot.
        let set_obj = sealed_reliable_msg(
            &key,
            id1,
            10,
            5,
            3,
            16,
            &ReliableMsg::StoryCmd(StoryCmd {
                action: StoryAction::SetObjective,
                session_id: sess,
                mission_seq: 1,
                attempt_seq: 1,
                expected_revision: active_rev,
                cmd_seq: 1,
                objective_pos: Some([250.0, -120.0, 14.0]),
            }),
        );
        server.handle_datagram_at(a1, &set_obj, 330);
        assert_eq!(server.story.snapshot().objective_pos, Some([250.0, -120.0, 14.0]));
        let obj_rev = server.story.snapshot().revision;

        // Double-click Retry on same (attempt=1, expected_revision=obj_rev): 1st bumps attempt 1->2, 2nd is rejected!
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(
                &key,
                id1,
                10,
                6,
                4,
                16,
                &ReliableMsg::StoryCmd(StoryCmd {
                    action: StoryAction::ConfirmRetry,
                    session_id: sess,
                    mission_seq: 1,
                    attempt_seq: 1,
                    expected_revision: obj_rev,
                    cmd_seq: 2,
                    objective_pos: None,
                }),
            ),
            340,
        );
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(
                &key,
                id1,
                10,
                7,
                5,
                16,
                &ReliableMsg::StoryCmd(StoryCmd {
                    action: StoryAction::ConfirmRetry,
                    session_id: sess,
                    mission_seq: 1,
                    attempt_seq: 1,
                    expected_revision: obj_rev,
                    cmd_seq: 3,
                    objective_pos: None,
                }),
            ),
            345,
        );
        assert_eq!(server.story.snapshot().attempt_seq, 2, "double-click Retry must advance attempt only once");
        assert_eq!(server.story.snapshot().objective_pos, None, "Retry clears stale pre-fail objective");
        let retry_rev = server.story.snapshot().revision;
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(
                &key,
                id1,
                10,
                8,
                6,
                16,
                &ReliableMsg::StoryCmd(StoryCmd {
                    action: StoryAction::SetObjective,
                    session_id: sess,
                    mission_seq: 1,
                    attempt_seq: 2,
                    expected_revision: retry_rev,
                    cmd_seq: 4,
                    objective_pos: Some([250.0, -120.0, 14.0]),
                }),
            ),
            350,
        );
        let pre_resume_rev = server.story.snapshot().revision;

        // 4. Same-endpoint Host resume (run 11): preserves Mission 1 attempt 2 & objective, resets cmd_seq, blocks old run 10.
        server.handle_datagram_at(a1, &sealed_hello(&key, 11, 1, "Host", Protagonist::Primary), 400);
        assert_eq!(server.story.snapshot().phase, StoryPhase::Active);
        assert_eq!(server.story.snapshot().mission_seq, 1);
        assert_eq!(server.story.snapshot().attempt_seq, 2);
        assert_eq!(server.story.snapshot().objective_pos, Some([250.0, -120.0, 14.0]));
        // Delayed command from retired run 10 must be rejected.
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(
                &key,
                id1,
                10,
                99,
                7,
                16,
                &ReliableMsg::StoryCmd(StoryCmd {
                    action: StoryAction::ClearObjective,
                    session_id: sess,
                    mission_seq: 1,
                    attempt_seq: 2,
                    expected_revision: pre_resume_rev,
                    cmd_seq: 5,
                    objective_pos: None,
                }),
            ),
            410,
        );
        assert_eq!(server.story.snapshot().objective_pos, Some([250.0, -120.0, 14.0]));

        // 5. Out-of-order delayed IN_MISSION=1 (pkt 2) vs newer IN_MISSION=0 (pkt 3) in run 11.
        let delayed_in_mission = seal_unreliable(
            &key,
            id1,
            11,
            2,
            &UnreliableMsg::PlayerState(PlayerState {
                player_id: id1,
                seq: 3,
                time_ms: 420,
                pos: [10.0, 20.0, 3.0],
                flags: pflag::IN_MISSION,
                health: 200,
                max_health: 200,
                model_key: PRIMARY_MODEL_KEY,
                ..PlayerState::default()
            }),
        );
        let ended_mission = seal_unreliable(
            &key,
            id1,
            11,
            3,
            &UnreliableMsg::PlayerState(PlayerState {
                player_id: id1,
                seq: 4,
                time_ms: 450,
                pos: [10.0, 20.0, 3.0],
                flags: 0,
                health: 200,
                max_health: 200,
                model_key: PRIMARY_MODEL_KEY,
                ..PlayerState::default()
            }),
        );
        server.handle_datagram_at(a1, &ended_mission, 450);
        assert_eq!(server.story.snapshot().phase, StoryPhase::PendingOutcome);
        assert_eq!(server.story.snapshot().last_outcome, StoryOutcome::None);
        // Delayed pkt 2 arriving AFTER pkt 3 must NOT revert PendingOutcome back to Active!
        server.handle_datagram_at(a1, &delayed_in_mission, 460);
        assert_eq!(server.story.snapshot().phase, StoryPhase::PendingOutcome);
        let pending_rev = server.story.snapshot().revision;

        // Delayed ConfirmComplete bound to OLD attempt 1 must be rejected!
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(
                &key,
                id1,
                11,
                4,
                2,
                16,
                &ReliableMsg::StoryCmd(StoryCmd {
                    action: StoryAction::ConfirmComplete,
                    session_id: sess,
                    mission_seq: 1,
                    attempt_seq: 1,
                    expected_revision: pending_rev,
                    cmd_seq: 1,
                    objective_pos: None,
                }),
            ),
            465,
        );
        assert_eq!(server.story.snapshot().phase, StoryPhase::PendingOutcome, "stale attempt 1 complete must not settle attempt 2");

        // Explicit Host ConfirmComplete (fresh cmd_seq=2 in run 11, bound to attempt 2 + pending_rev) settles Mission 1.
        let confirm = sealed_reliable_msg(
            &key,
            id1,
            11,
            5,
            3,
            16,
            &ReliableMsg::StoryCmd(StoryCmd {
                action: StoryAction::ConfirmComplete,
                session_id: sess,
                mission_seq: 1,
                attempt_seq: 2,
                expected_revision: pending_rev,
                cmd_seq: 2,
                objective_pos: None,
            }),
        );
        server.handle_datagram_at(a1, &confirm, 470);
        let st = server.story.snapshot();
        assert_eq!((st.phase, st.last_outcome, st.last_outcome_mission_seq, st.last_outcome_attempt_seq), (StoryPhase::Idle, StoryOutcome::Completed, 1, 2));
        // Replay of exact datagram AND duplicate higher rel_seq both have zero effect.
        let rev_after = st.revision;
        server.handle_datagram_at(a1, &confirm, 475);
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(
                &key,
                id1,
                11,
                6,
                4,
                16,
                &ReliableMsg::StoryCmd(StoryCmd {
                    action: StoryAction::ConfirmComplete,
                    session_id: sess,
                    mission_seq: 1,
                    attempt_seq: 2,
                    expected_revision: pending_rev,
                    cmd_seq: 3,
                    objective_pos: None,
                }),
            ),
            480,
        );
        assert_eq!(server.story.snapshot().revision, rev_after);

        // 6. Mission 2 starts generically, then Host quits -> HostLeft -> New Primary #3 takes over with new session_id.
        server.handle_datagram_at(
            a1,
            &seal_unreliable(
                &key,
                id1,
                11,
                7,
                &UnreliableMsg::PlayerState(PlayerState {
                    player_id: id1,
                    seq: 5,
                    time_ms: 500,
                    pos: [20.0, 20.0, 3.0],
                    flags: pflag::IN_MISSION,
                    health: 200,
                    max_health: 200,
                    model_key: PRIMARY_MODEL_KEY,
                    ..PlayerState::default()
                }),
            ),
            500,
        );
        assert_eq!((server.story.snapshot().phase, server.story.snapshot().mission_seq), (StoryPhase::Active, 2));
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(&key, id1, 11, 8, 5, 16, &ReliableMsg::Goodbye { player_id: id1 }),
            520,
        );
        let st_left = server.story.snapshot();
        assert_eq!((st_left.host_id, st_left.phase, st_left.last_outcome, st_left.last_outcome_mission_seq), (0, StoryPhase::Idle, StoryOutcome::HostLeft, 2));

        // New Primary #3 joins -> new session_id, clean Idle, free-roam Holdout allowed again.
        server.handle_datagram_at(a3, &sealed_hello(&key, 30, 1, "NewHost", Protagonist::Primary), 600);
        let id3 = server.addr_to_id[&a3];
        let st_new = server.story.snapshot();
        assert_eq!((st_new.host_id, st_new.phase, st_new.last_outcome), (id3, StoryPhase::Idle, StoryOutcome::None));
        assert_ne!(st_new.session_id, sess, "host change must advance story session_id");

        // 7. Server restart produces a distinct non-zero story session_id (never reused constant 1).
        let (restarted_server, _) = test_server(4);
        let restarted_sess = restarted_server.story.snapshot().session_id;
        assert_ne!(restarted_sess, 0);
        assert_ne!(restarted_sess, sess, "restarted server must not reuse prior story session_id");
    }

    #[test]
    fn full_pop_server_atomic_promotion_cosmetic_lane_pacing_and_manifest_resilience() {
        let bind = SocketAddr::from(([127, 0, 0, 1], 19501));
        let a1 = SocketAddr::from(([127, 0, 0, 1], 19502));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 19503));
        let cfg = ServerConfig {
            bind,
            secret: "full-pop-srv".into(),
            max_players: 4,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Full,
            log_path: None,
        };
        let mut server = Server::with_transport(&cfg, TestCapture::default(), bind).unwrap();
        let key = Key::from_secret(&cfg.secret);

        server.handle_datagram_at(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary), 100);
        server.handle_datagram_at(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary), 100);
        let id1 = server.addr_to_id[&a1];
        let id2 = server.addr_to_id[&a2];
        server.handle_datagram_at(a1, &seal_unreliable(&key, id1, 10, 2, &UnreliableMsg::RelAck { ack: 16, ack_bits: 0 }), 120);
        server.handle_datagram_at(a2, &seal_unreliable(&key, id2, 20, 2, &UnreliableMsg::RelAck { ack: 16, ack_bits: 0 }), 120);

        let ps = |pid, x| {
            UnreliableMsg::PlayerState(PlayerState {
                player_id: pid,
                model_key: 100,
                pos: [x, 40.0, 3.0],
                health: 200,
                max_health: 200,
                ..PlayerState::default()
            })
        };
        server.handle_datagram_at(a1, &seal_unreliable(&key, id1, 10, 3, &ps(id1, 20.0)), 200);
        server.handle_datagram_at(a2, &seal_unreliable(&key, id2, 20, 3, &ps(id2, 25.0)), 200);
        server.step_zones(200);
        server.flush_reliable(200);
        let ep = server.zones.pop_epoch();

        // Register 64 world vehicles via Owner #1 and deliver them to Guest #2.
        let vehs: Vec<PopVehState> = (1..=64u16)
            .map(|i| mk_pop_veh(i, 0xca00 + u64::from(i), [20.0 + f32::from(i), 40.0, 3.0]))
            .collect();
        for (idx, b) in pop_veh_batches(ep, 0, 0, 1, &vehs).into_iter().enumerate() {
            server.handle_datagram_at(a1, &seal_unreliable(&key, id1, 10, 10 + idx as u32, &b), 300);
        }
        server.pump_world_population(300);
        server.flush_reliable(300);
        assert_eq!(server.zones.recipient_known_count(id2), 64);

        // 1. Burst 64 bulk VehicleAppearance { is_pop: true } messages: cosmetic lane MUST pace
        //    them so Guest's ReliableChannel pending_len stays strictly <= 16 (control lane safe!).
        server.socket.0.borrow_mut().clear();
        for i in 1..=64u16 {
            let msg = ReliableMsg::VehicleAppearance {
                is_pop: true,
                net_id: u32::from(i),
                mode: 1,
                look_hash: 0xab00 + u32::from(i),
                chunk_idx: 0,
                chunk_count: 1,
                recipes: vec![1, 2, 3],
            };
            server.handle_datagram_at(
                a1,
                &sealed_reliable_msg(&key, id1, 10, 100 + u32::from(i), 10 + u32::from(i), 16, &msg),
                400,
            );
        }
        server.flush_reliable(400);
        let g2_pending = server.peers[&id2].reliable.pending_len();
        assert!(g2_pending <= COSMETIC_RELIABLE_PENDING_CEILING, "cosmetic burst overflowed reliable window: {g2_pending}");
        assert!(!server.peers[&id2].cosmetic_reliable.is_empty(), "remaining looks must queue in cosmetic lane");

        // 2. Atomic promotion of PopVeh local_id=1 -> SharedVehicle: Guest #2 MUST receive
        //    PopDespawn(PROMOTED_SHARED) with a strictly lower rel_seq than VehicleSpawned!
        let canon1 = server.owner_to_canon[&(id1, true, 1)] as u16;
        server.socket.0.borrow_mut().clear();
        let promo = ReliableMsg::VehicleRegister {
            tag: 901,
            model: 0xca01,
            kind: VehicleKind::Ground,
            pos: [21.0, 40.0, 3.0],
            heading: 0.0,
            promoted_pop_net_id: 1,
        };
        server.handle_datagram_at(a1, &sealed_reliable_msg(&key, id1, 10, 300, 90, 16, &promo), 450);
        server.flush_reliable(450);
        let g2_rel: Vec<(u32, ReliableMsg)> = decode_sent_for(&server, &key, a2)
            .into_iter()
            .filter_map(|(_, pkt)| match pkt {
                Packet::Reliable { rel_seq, msg, .. } => Some((rel_seq, msg)),
                _ => None,
            })
            .collect();
        let despawn_seq = g2_rel
            .iter()
            .find_map(|(s, m)| match m {
                ReliableMsg::PopDespawn { reason, vehicles, .. }
                    if *reason == pop_despawn_reason::PROMOTED_SHARED && vehicles.contains(&canon1) =>
                {
                    Some(*s)
                }
                _ => None,
            })
            .expect("PopDespawn(PROMOTED_SHARED) must be emitted");
        let spawn_seq = g2_rel
            .iter()
            .find_map(|(s, m)| matches!(m, ReliableMsg::VehicleSpawned { tag: 901, .. }).then_some(*s))
            .expect("VehicleSpawned must be emitted");
        assert!(despawn_seq < spawn_seq, "PopDespawn ({despawn_seq}) must precede VehicleSpawned ({spawn_seq})");

        // 3. Fragmented PopPresenceManifest: losing chunk 1 of seq 1 causes zero expiry, whereas
        //    2 consecutive complete manifests omitting local_id=2 retire it cleanly!
        let canon2 = server.owner_to_canon[&(id1, true, 2)];
        let partial = UnreliableMsg::PopPresenceManifest {
            pop_epoch: ep,
            manifest_seq: 1,
            is_veh: true,
            chunk_idx: 0,
            chunk_count: 2,
            total_entities: 62,
            entries: (3..=64u16).map(|i| (i, 1)).collect(),
        };
        server.handle_datagram_at(a1, &seal_unreliable(&key, id1, 10, 400, &partial), 4_000);
        assert!(server.zones.entity(canon2).is_some(), "incomplete manifest must never expire entities");

        for mseq in [2u16, 3u16] {
            let full_m = UnreliableMsg::PopPresenceManifest {
                pop_epoch: ep,
                manifest_seq: mseq,
                is_veh: true,
                chunk_idx: 0,
                chunk_count: 1,
                total_entities: 62,
                entries: (3..=64u16).map(|i| (i, 1)).collect(),
            };
            server.handle_datagram_at(a1, &seal_unreliable(&key, id1, 10, 400 + u32::from(mseq), &full_m), 4_000 + u64::from(mseq) * 1_000);
        }
        assert!(server.zones.entity(canon2).is_none(), "2 consecutive complete manifests omitting #2 must retire it");
        assert_eq!(server.zones.despawn_reason_for(canon2), pop_despawn_reason::MANIFEST_EXPIRED);
    }

    #[test]
    fn non_pop_guest_bot_never_steals_authority_or_wipes_pressured_real_host_while_sim_owner_and_real_migrations_work() {
        let bind = SocketAddr::from(([127, 0, 0, 1], 10000));
        let cfg = ServerConfig {
            bind,
            secret: "test".into(),
            max_players: 4,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Full,
            log_path: None,
        };
        let key = Key::from_secret(&cfg.secret);
        let mut server = Server::with_transport(&cfg, TestCapture::default(), bind).unwrap();

        let a_host = SocketAddr::from(([127, 0, 0, 1], 14101));
        let a_bot = SocketAddr::from(([127, 0, 0, 1], 14102));
        let a_real2 = SocketAddr::from(([127, 0, 0, 1], 14103));

        // 1. Real Host joins as Secondary/Primary and announces real engine telemetry at 81% ped pool (> 75%!).
        server.handle_datagram_at(a_host, &sealed_hello(&key, 10, 1, "RealPlayer", Protagonist::Secondary), 100);
        let id_host = server.addr_to_id[&a_host];
        server.peers.get_mut(&id_host).unwrap().welcome_acked = true;
        let send_ps = |srv: &mut Server<TestCapture>, addr: SocketAddr, pid: u8, run: u32, pkt: &mut u32, pos: [f32; 3], flags: u16, now_ms: u64| {
            let n = *pkt;
            *pkt += 1;
            let ps = UnreliableMsg::PlayerState(PlayerState {
                player_id: pid,
                model_key: 0x1234,
                pos,
                flags,
                health: 200,
                max_health: 200,
                ..PlayerState::default()
            });
            srv.handle_datagram_at(addr, &seal_unreliable(&key, pid, run, n, &ps), now_ms);
        };
        let send_health = |srv: &mut Server<TestCapture>, addr: SocketAddr, pid: u8, run: u32, pkt: &mut u32, rseq: &mut u32, ped: u8, veh: u8, cap: u16, now_ms: u64| {
            let n = *pkt;
            *pkt += 1;
            let rs = *rseq;
            *rseq += 1;
            let msg = ReliableMsg::ClientHealthReport {
                ped_pool_pct: ped,
                veh_pool_pct: veh,
                alloc_frag_pct: 4,
                fps_ok: true,
                script_veh_used: 12,
                script_veh_cap: cap,
                pending_veh_used: 0,
                ped_pool_used: 484,
            };
            srv.handle_datagram_at(addr, &sealed_reliable_msg(&key, pid, run, n, rs, 16, &msg), now_ms);
        };
        let (mut p_host, mut r_host) = (2u32, 2u32);
        let (mut p_bot, mut r_bot) = (2u32, 2u32);
        let (mut p_r2, mut r_r2) = (2u32, 2u32);

        send_ps(&mut server, a_host, id_host, 10, &mut p_host, [40.0, 40.0, 5.0], 0, 200);
        send_health(&mut server, a_host, id_host, 10, &mut p_host, &mut r_host, 81, 52, 100, 200);

        // 2. Headless QABot joins with arbitrary name ("QABot"), Primary role, NO real engine telemetry,
        //    and NO sim_owner claim (exactly like `movement-matrix`, `anim-matrix`, `follow-owner`, `TestBot OFF`).
        server.handle_datagram_at(a_bot, &sealed_hello(&key, 20, 1, "QABot", Protagonist::Primary), 300);
        let id_bot = server.addr_to_id[&a_bot];
        server.peers.get_mut(&id_bot).unwrap().welcome_acked = true;
        send_ps(&mut server, a_bot, id_bot, 20, &mut p_bot, [44.0, 40.0, 5.0], 0, 300);
        server.step_zones(300);
        server.flush_reliable(300);

        let cell = CellId::from_pos([40.0, 40.0, 5.0]);
        assert_eq!(
            server.zones.assignment(cell).unwrap().owner_id,
            id_host,
            "pressured real game (81% ped pool) must NEVER lose authority to non-pop QABot (even with Primary role!)"
        );

        // Host registers live world vehicles; QABot pauses and unpauses (exact 224.088 s crash repro sequence).
        let ep_before = server.zones.pop_epoch();
        let vehs = vec![
            mk_pop_veh(1, 0xaa01, [42.0, 40.0, 5.0]),
            mk_pop_veh(2, 0xaa02, [46.0, 40.0, 5.0]),
        ];
        for b in pop_veh_batches(ep_before, 0, 0, 1, &vehs) {
            let n = p_host;
            p_host += 1;
            server.handle_datagram_at(a_host, &seal_unreliable(&key, id_host, 10, n, &b), 400);
        }
        assert_eq!(server.pop_veh_meta.len(), 2);

        // QABot pauses -> unpauses -> Host pauses -> Host spikes to 95% pool: Host STILL keeps authority and both cars!
        for (t, host_flags, bot_flags, host_ped) in [
            (1_000, 0, pflag::PAUSED, 81),
            (2_000, 0, 0, 81),
            (3_000, pflag::PAUSED, 0, 81),
            (4_000, 0, 0, 95),
        ] {
            send_ps(&mut server, a_host, id_host, 10, &mut p_host, [40.0, 40.0, 5.0], host_flags, t);
            send_health(&mut server, a_host, id_host, 10, &mut p_host, &mut r_host, host_ped, 52, 100, t);
            send_ps(&mut server, a_bot, id_bot, 20, &mut p_bot, [44.0, 40.0, 5.0], bot_flags, t);
            server.step_zones(t);
            assert_eq!(server.zones.assignment(cell).unwrap().owner_id, id_host);
            assert_eq!(server.zones.pop_epoch(), ep_before, "zero role flip / epoch bump against non-pop QABot");
            assert_eq!(server.pop_veh_meta.len(), 2, "zero real-world vehicles wiped");
        }

        // Spurious ACTION_CLAIM_SIM_OWNER(0) from real host (never a sim_owner) must NOT wipe its entities.
        let n = p_host;
        p_host += 1;
        let rs = r_host;
        r_host += 1;
        server.handle_datagram_at(
            a_host,
            &sealed_reliable_msg(
                &key,
                id_host,
                10,
                n,
                rs,
                16,
                &ReliableMsg::ActivityCmd { action: activity::ACTION_CLAIM_SIM_OWNER, kind: 0, param: 0 },
            ),
            4_500,
        );
        assert_eq!(server.pop_veh_meta.len(), 2, "spurious sim-owner release must not wipe non-sim real owner");

        // 3. Explicit ACTION_CLAIM_SIM_OWNER(1) (mirror-host / full-pop / TestBot Simulate Open World ON):
        //    Bot cleanly takes ownership, AND Host's old vehicles retire immediately with ZERO 2.5 s ghost self-echo!
        let n = p_bot;
        p_bot += 1;
        let rs = r_bot;
        r_bot += 1;
        server.handle_datagram_at(
            a_bot,
            &sealed_reliable_msg(
                &key,
                id_bot,
                20,
                n,
                rs,
                16,
                &ReliableMsg::ActivityCmd { action: activity::ACTION_CLAIM_SIM_OWNER, kind: 0, param: 1 },
            ),
            5_000,
        );
        assert_eq!(server.zones.assignment(cell).unwrap().owner_id, id_bot, "explicit sim_owner must take over");
        assert!(
            server.pop_veh_meta.is_empty(),
            "old real owner's vehicles must retire immediately instead of ghost-echoing under non-engine sim_owner"
        );

        // Release ACTION_CLAIM_SIM_OWNER(0): authority returns straight back to real host!
        server.handle_datagram_at(
            a_bot,
            &sealed_reliable_msg(
                &key,
                id_bot,
                20,
                p_bot,
                r_bot,
                16,
                &ReliableMsg::ActivityCmd { action: activity::ACTION_CLAIM_SIM_OWNER, kind: 0, param: 0 },
            ),
            6_000,
        );
        assert_eq!(server.zones.assignment(cell).unwrap().owner_id, id_host, "releasing sim_owner returns authority to real player");

        // 4. Second REAL game player joins (healthy 30% pool) -> real-to-real OwnerPoolPressure migration works!
        server.handle_datagram_at(a_real2, &sealed_hello(&key, 30, 1, "RealPlayer2", Protagonist::Any), 7_000);
        let id_r2 = server.addr_to_id[&a_real2];
        server.peers.get_mut(&id_r2).unwrap().welcome_acked = true;
        send_ps(&mut server, a_real2, id_r2, 30, &mut p_r2, [45.0, 40.0, 5.0], 0, 7_000);
        send_health(&mut server, a_real2, id_r2, 30, &mut p_r2, &mut r_r2, 30, 25, 100, 7_000);
        server.step_zones(7_000);
        assert_eq!(
            server.zones.assignment(cell).unwrap().owner_id,
            id_r2,
            "healthy real peer must still take over from pressured real host (95% vs 30%)"
        );

        // Both real peers pressured (`81%` vs `78%`, diff < 10%): incumbent `id_r2` holds without ping-pong!
        send_health(&mut server, a_host, id_host, 10, &mut p_host, &mut r_host, 78, 40, 100, 8_000);
        send_health(&mut server, a_real2, id_r2, 30, &mut p_r2, &mut r_r2, 81, 40, 100, 8_000);
        server.step_zones(8_000);
        assert_eq!(
            server.zones.assignment(cell).unwrap().owner_id,
            id_r2,
            "all-pressured real peers within 10% must not ping-pong ownership"
        );

        // Real peer #2 pauses -> real peer #1 takes over cleanly (`OwnerPaused`).
        send_ps(&mut server, a_real2, id_r2, 30, &mut p_r2, [45.0, 40.0, 5.0], pflag::PAUSED, 9_000);
        server.step_zones(9_000);
        assert_eq!(server.zones.assignment(cell).unwrap().owner_id, id_host);
    }

    #[test]
    fn bare_observer_never_pins_wanted_and_wanted_raiser_takes_authority_without_double_flip() {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            secret: "beta4-wanted-obs-test".into(),
            max_players: 4,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "clear".into(),
            pop_profile: PopProfile::Full,
            log_path: None,
        };
        let mut server = Server::bind(&cfg).unwrap();
        let key = Key::from_secret(&cfg.secret);

        let a1: SocketAddr = "127.0.0.1:42101".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:42102".parse().unwrap();
        let a3: SocketAddr = "127.0.0.1:42103".parse().unwrap();
        server.handle_datagram_at(a1, &sealed_hello(&key, 101, 1, "Primary", Protagonist::Primary), 1_000);
        server.handle_datagram_at(a2, &sealed_hello(&key, 102, 1, "Secondary", Protagonist::Secondary), 1_000);
        server.handle_datagram_at(a3, &sealed_hello(&key, 103, 1, "Observer", Protagonist::Any), 1_000);
        let id1 = server.addr_to_id[&a1];
        let id2 = server.addr_to_id[&a2];
        let id3 = server.addr_to_id[&a3];
        for id in [id1, id2, id3] {
            server.peers.get_mut(&id).unwrap().welcome_acked = true;
        }

        // Real engine health for #1 and #2; bare observer health (unknown pools, 0 cap) for #3.
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(
                &key, id1, 101, 2, 2, 16,
                &ReliableMsg::ClientHealthReport {
                    ped_pool_pct: 25, veh_pool_pct: 20, alloc_frag_pct: 10, fps_ok: true,
                    script_veh_used: 4, script_veh_cap: 100, pending_veh_used: 0, ped_pool_used: 50,
                },
            ),
            1_100,
        );
        server.handle_datagram_at(
            a2,
            &sealed_reliable_msg(
                &key, id2, 102, 2, 2, 16,
                &ReliableMsg::ClientHealthReport {
                    ped_pool_pct: 25, veh_pool_pct: 20, alloc_frag_pct: 10, fps_ok: true,
                    script_veh_used: 4, script_veh_cap: 100, pending_veh_used: 0, ped_pool_used: 50,
                },
            ),
            1_100,
        );
        server.handle_datagram_at(
            a3,
            &sealed_reliable_msg(
                &key, id3, 103, 2, 2, 16,
                &ReliableMsg::ClientHealthReport {
                    ped_pool_pct: POOL_PCT_UNKNOWN, veh_pool_pct: POOL_PCT_UNKNOWN, alloc_frag_pct: POOL_PCT_UNKNOWN,
                    fps_ok: true, script_veh_used: 0, script_veh_cap: 0, pending_veh_used: 0, ped_pool_used: 0,
                },
            ),
            1_100,
        );
        assert_eq!((server.wanted.participant_count(), server.wanted.observer_count()), (2, 1));

        // Put #1 and #2 in the same shared cell -> Primary #1 starts as Owner.
        for (addr, id, run, pos) in [
            (a1, id1, 101u32, [40.0, 40.0, 5.0]),
            (a2, id2, 102u32, [48.0, 40.0, 5.0]),
        ] {
            let st = PlayerState { player_id: id, seq: 1, time_ms: 1_200, pos, model_key: 0xAA, ..PlayerState::default() };
            server.handle_datagram_at(addr, &seal_unreliable(&key, id, run, 3, &UnreliableMsg::PlayerState(st)), 1_200);
        }
        server.step_zones(1_200);
        let cell = CellId::from_pos([40.0, 40.0, 5.0]);
        assert_eq!(server.zones.assignment(cell).unwrap().owner_id, id1);

        // Secondary #2 commits a crime (wanted = 2) -> takes cell authority via WantedPriority!
        let (_, e0) = server.wanted.current();
        server.handle_datagram_at(
            a2,
            &sealed_reliable_msg(&key, id2, 102, 4, 3, 16, &ReliableMsg::WantedReport { level: 2, epoch: e0 }),
            1_500,
        );
        assert_eq!(server.wanted.current(), (2, e0 + 1));
        assert_eq!(server.zones.assignment(cell).unwrap().owner_id, id2, "wanted raiser must take cell authority");
        assert!(server.diag.wanted_priority_flips >= 1);

        // Both real players apply & clear wanted while bare observer #3 NEVER reports -> party clears cleanly!
        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(&key, id1, 101, 4, 3, 16, &ReliableMsg::WantedReport { level: 0, epoch: e0 + 1 }),
            2_000,
        );
        server.handle_datagram_at(
            a2,
            &sealed_reliable_msg(&key, id2, 102, 5, 4, 16, &ReliableMsg::WantedReport { level: 0, epoch: e0 + 1 }),
            2_100,
        );
        assert_eq!(server.wanted.current(), (0, e0 + 2), "bare observer #3 must never pin party wanted clear");
        // Clearing wanted must NOT force a double handover back to #1.
        server.step_zones(2_200);
        assert_eq!(server.zones.assignment(cell).unwrap().owner_id, id2, "no double flip when wanted clears");
    }

    #[test]
    fn shared_parent_validation_and_reciprocal_occupant_cleanup_on_vehicle_despawn() {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            secret: "beta4-parent-cleanup-test".into(),
            max_players: 4,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "clear".into(),
            pop_profile: PopProfile::Full,
            log_path: None,
        };
        let mut server = Server::bind(&cfg).unwrap();
        let key = Key::from_secret(&cfg.secret);
        let a1: SocketAddr = "127.0.0.1:42201".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:42202".parse().unwrap();
        server.handle_datagram_at(a1, &sealed_hello(&key, 201, 1, "Host", Protagonist::Primary), 1_000);
        server.handle_datagram_at(a2, &sealed_hello(&key, 202, 1, "Guest", Protagonist::Secondary), 1_000);
        let id1 = server.addr_to_id[&a1];
        let id2 = server.addr_to_id[&a2];
        for (addr, id, run, pos) in [(a1, id1, 201u32, [40.0, 40.0, 5.0]), (a2, id2, 202u32, [46.0, 40.0, 5.0])] {
            server.peers.get_mut(&id).unwrap().welcome_acked = true;
            let st = PlayerState { player_id: id, seq: 1, time_ms: 1_100, pos, model_key: 0xAA, ..PlayerState::default() };
            server.handle_datagram_at(addr, &seal_unreliable(&key, id, run, 2, &UnreliableMsg::PlayerState(st)), 1_100);
        }
        server.step_zones(1_100);

        // 1. Compact seated ped referencing nonexistent SharedVehicle #999 must be rejected!
        let bad_compact = PopPedState {
            net_id: 50,
            entity_gen: 1,
            kind: PopPedKind::Ambient,
            model_hash: 0x1111,
            pos: [0.0; 3],
            vel: [0.0; 3],
            heading: 0.0,
            health: 200,
            weapon: 0,
            variation_hash: 0,
            flags: pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH | pop_pflag::SEATED_COMPACT,
            veh_net_id: 999,
            seat: 0,
            priority_tier: 0,
        };
        // 2. Full-pose ped claiming nonexistent SharedVehicle #999 must have PARENT_SHARED_VEH & IN_VEH stripped!
        let bad_full = PopPedState {
            net_id: 51,
            flags: pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH,
            pos: [41.0, 41.0, 5.0],
            ..bad_compact
        };
        server.handle_pop_ped_batch(id1, &[bad_compact, bad_full], 1_200);
        assert_eq!(server.diag.invalid_shared_parent_rejected, 2);
        assert!(!server.owner_to_canon.contains_key(&(id1, false, 50)), "compact ped with dead shared parent must not admit");
        let canon51 = server.owner_to_canon[&(id1, false, 51)];
        let meta51 = server.pop_ped_meta[&canon51];
        assert_eq!(meta51.veh_net_id, 0);
        assert_eq!(meta51.flags & (pop_pflag::PARENT_SHARED_VEH | pop_pflag::IN_VEH), 0);

        // 3. Register a real SharedVehicle, bind ped #52 to it, then despawn the SharedVehicle -> ped #52 detaches!
        let Registered::New(sv_id) =
            server.vehicles.register(id1, 77, 0xCAFE, VehicleKind::Ground, [42.0, 42.0, 5.0], 0.0, 1_300)
        else {
            panic!("expected new shared vehicle");
        };
        let good_shared_occ = PopPedState {
            net_id: 52,
            flags: pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH | pop_pflag::SEATED_COMPACT,
            veh_net_id: sv_id,
            seat: 0,
            ..bad_compact
        };
        server.handle_pop_ped_batch(id1, &[good_shared_occ], 1_400);
        let canon52 = server.owner_to_canon[&(id1, false, 52)];
        assert_eq!(server.pop_ped_meta[&canon52].veh_net_id, sv_id);

        server.handle_datagram_at(
            a1,
            &sealed_reliable_msg(&key, id1, 201, 10, 2, 16, &ReliableMsg::VehicleDespawn { net_id: sv_id }),
            1_500,
        );
        assert_eq!(server.pop_ped_meta[&canon52].veh_net_id, 0, "despawning SharedVehicle must detach seated ped meta");
        assert_eq!(server.pop_ped_meta[&canon52].flags & (pop_pflag::PARENT_SHARED_VEH | pop_pflag::IN_VEH), 0);
        assert!(server.diag.reciprocal_occupant_detaches >= 1);
    }

    #[test]
    fn server_state_file_persists_world_overrides_weather_scale_and_recovers_from_bak() {
        let dir = std::env::temp_dir().join(format!("coop-beta4-srv-persist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state_path = dir.join("world.state");

        // 1. Server A attaches fresh state file, applies custom clock/scale/rain/FF/best-times and saves twice
        //    so `.bak` holds the first verified snapshot and primary holds the second.
        let (mut srv_a, _) = test_server(2);
        assert!(!srv_a.attach_state_file(state_path.clone()).unwrap());
        srv_a.clock = AuthoritativeClock::new(19, 45, 2.5, "rain");
        srv_a.friendly_fire = false;
        let mut times = BTreeMap::new();
        times.insert("pier_sprint".to_owned(), 31_400);
        srv_a.activities.restore_best_times(times);
        srv_a.save_persisted_state();

        // Update clock & friendly fire -> second save rotates verified 19:45/RAIN/ff=false into `.bak`.
        srv_a.clock.set_time(23, 15);
        srv_a.friendly_fire = true;
        srv_a.shutdown();

        // 2. Server B restarts against primary -> restores 23:15, scale 2.5, RAIN (including rain > 0.5!), ff=true, best_times.
        let (mut srv_b, _) = test_server(2);
        assert!(!srv_b.attach_state_file(state_path.clone()).unwrap());
        assert_eq!(srv_b.clock.hour_min(), (23, 15));
        assert!((srv_b.clock.scale() - 2.5).abs() < 1e-3);
        let snap_b = srv_b.clock.tick_snapshot(1);
        assert_eq!(snap_b.weather_hash, coop_proto::joaat("RAIN"));
        assert!(snap_b.rain > 0.5, "persisted hex weather must restore rain intensity");
        assert!(srv_b.friendly_fire);
        assert_eq!(srv_b.activities.best_times().get("pier_sprint"), Some(&31_400));

        // 3. Corrupt primary file -> Server C automatically recovers verified 19:45 / ff=false from `.bak`.
        std::fs::write(&state_path, "format_version=1\nclock_hour=3\nblake3=0000\n").unwrap();
        let (mut srv_c, _) = test_server(2);
        assert!(srv_c.attach_state_file(state_path.clone()).unwrap(), "corrupt primary must trigger .bak recovery");
        assert_eq!(srv_c.clock.hour_min(), (19, 45));
        assert!(!srv_c.friendly_fire);
        assert_eq!(srv_c.clock.tick_snapshot(1).weather_hash, coop_proto::joaat("RAIN"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_vehicle_doors_and_lock_authority_stay_owner_owned_across_guest_merge() {
        let (mut server, key) = test_server(2);
        let a1 = SocketAddr::from(([127, 0, 0, 1], 41001));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 41002));
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let (id1, id2) = (server.addr_to_id[&a1], server.addr_to_id[&a2]);
        server.handle_register(id1, 77, 0x1234, VehicleKind::Ground, [10.0, 20.0, 3.0], 0.0, 100);
        let net_id = server.vehicles.iter().next().unwrap().net_id;
        server.socket.0.borrow_mut().clear();

        // Owner sets trunk+hood open (0x30) and lock status 2 (LOCKED): relayed to Guest.
        let owner_state = VehicleDamageState {
            door_open_mask: 0b0011_0000,
            door_lock_status: coop_proto::door_lock::LOCKED,
            ..VehicleDamageState::default()
        };
        server.handle_vehicle_damage(id1, false, net_id, owner_state);
        server.flush_reliable(server.now_ms());
        let sent = decode_sent_for(&server, &key, a2);
        assert!(sent.iter().any(|(_, pkt)| {
            matches!(
                pkt,
                Packet::Reliable { msg: ReliableMsg::VehicleDamage { is_pop: false, net_id: nid, damage }, .. }
                if *nid == net_id && damage.door_open_mask == 0b0011_0000 && damage.door_lock_status == coop_proto::door_lock::LOCKED
            )
        }));

        // Guest sends a broken door (bit 4) while trying to tamper lock status to 4 (LOCKED_PLAYER_INSIDE)
        // and clear bit 5: server must keep Owner's lock (2) and non-broken open door (bit 5), clearing only broken bit 4!
        let guest_attempt = VehicleDamageState {
            door_broken_mask: 0b0001_0000,
            door_open_mask: 0,
            door_lock_status: coop_proto::door_lock::LOCKED_PLAYER_INSIDE,
            ..VehicleDamageState::default()
        };
        server.handle_vehicle_damage(id2, false, net_id, guest_attempt);
        let stored = server.shared_veh_damage.get(&net_id).copied().unwrap();
        assert_eq!(stored.door_broken_mask, 0b0001_0000);
        assert_eq!(stored.door_open_mask, 0b0010_0000, "guest cannot shut intact owner doors; broken bit clears");
        assert_eq!(stored.door_lock_status, coop_proto::door_lock::LOCKED, "guest cannot override owner lock");
    }

    #[test]
    fn expired_entity_rejects_model_zero_reregistration_while_accepting_known_deltas_and_reordered_birth() {
        let (mut server, key) = test_server(2);
        let a1 = SocketAddr::from(([127, 0, 0, 1], 41101));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 41102));
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let (id1, id2) = (server.addr_to_id[&a1], server.addr_to_id[&a2]);
        for (addr, x) in [(a1, 50.0), (a2, 52.0)] {
            server.handle_unreliable(
                addr,
                UnreliableMsg::PlayerState(PlayerState { pos: [x, 60.0, 3.0], ..PlayerState::default() }),
                1_000,
            );
        }
        server.step_zones(1_000);

        // 1. Initial birth with real model_hash registers both vehicle and ped.
        server.handle_pop_veh_batch_pkt(id1, Some(100), &[mk_pop_veh(10, 1010, [55.0, 60.0, 3.0])], 1_000);
        server.handle_pop_ped_batch_pkt(id1, Some(100), &[mk_pop_ped(20, 2020, [56.0, 60.0, 3.0])], 1_000);
        let veh_canon = server.owner_to_canon[&(id1, true, 10)];
        let ped_canon = server.owner_to_canon[&(id1, false, 20)];
        server.pump_world_population(1_100);
        assert_eq!(server.zones.recipient_known_count(id2), 2);

        // 2. Legitimate delta updates (`model_hash == 0`) for ALREADY-KNOWN entities must be accepted
        //    and preserve their cached non-zero model_hash.
        server.handle_pop_veh_batch_pkt(id1, Some(101), &[mk_pop_veh(10, 0, [57.0, 60.0, 3.0])], 1_200);
        server.handle_pop_ped_batch_pkt(id1, Some(101), &[mk_pop_ped(20, 0, [58.0, 60.0, 3.0])], 1_200);
        assert_eq!(server.owner_to_canon.get(&(id1, true, 10)), Some(&veh_canon));
        assert_eq!(server.owner_to_canon.get(&(id1, false, 20)), Some(&ped_canon));
        assert_eq!(server.pop_veh_meta[&veh_canon].model_hash, 1010);
        assert_eq!(server.pop_ped_meta[&ped_canon].model_hash, 2020);
        assert!((server.zones.entity(veh_canon).unwrap().pos[0] - 57.0).abs() < 0.01);
        assert!((server.zones.entity(ped_canon).unwrap().pos[0] - 58.0).abs() < 0.01);

        // 3. Advance past POP_ENTITY_STALE_MS so both expire and despawn from server registry.
        let expired_ms = 1_200 + POP_ENTITY_STALE_MS + 100;
        server.pump_world_population(expired_ms);
        assert!(!server.owner_to_canon.contains_key(&(id1, true, 10)));
        assert!(!server.owner_to_canon.contains_key(&(id1, false, 20)));
        server.socket.0.borrow_mut().clear();

        // 4. Post-expiry delta carrying `model_hash == 0` at higher pkt=205 MUST NOT register
        //    a ghost entity with `model == 0`, nor emit a `model_hash == 0` Spawn, nor advance `pop_*_pkt`.
        server.handle_pop_veh_batch_pkt(id1, Some(205), &[mk_pop_veh(10, 0, [60.0, 60.0, 3.0])], expired_ms + 100);
        server.handle_pop_ped_batch_pkt(id1, Some(205), &[mk_pop_ped(20, 0, [61.0, 60.0, 3.0])], expired_ms + 100);
        assert!(!server.owner_to_canon.contains_key(&(id1, true, 10)), "must not register ghost veh with model=0");
        assert!(!server.owner_to_canon.contains_key(&(id1, false, 20)), "must not register ghost ped with model=0");
        server.pump_world_population(expired_ms + 150);
        let ghost_sent = decode_sent_for(&server, &key, a2);
        assert!(
            !ghost_sent.iter().any(|(_, p)| matches!(
                p,
                Packet::Unreliable(UnreliableMsg::PopVehBatch { .. } | UnreliableMsg::PopPedBatch { .. })
            )),
            "must not emit Spawn/Update for rejected model_hash==0 entity"
        );

        // 5. Reordered birth packet at LOWER pkt=204 carrying real model_hash registers cleanly
        //    because the skipped pkt=205 delta did not poison `pop_*_pkt`!
        server.handle_pop_veh_batch_pkt(id1, Some(204), &[mk_pop_veh(10, 1010, [62.0, 60.0, 3.0])], expired_ms + 200);
        server.handle_pop_ped_batch_pkt(id1, Some(204), &[mk_pop_ped(20, 2020, [63.0, 60.0, 3.0])], expired_ms + 200);
        assert!(server.owner_to_canon.contains_key(&(id1, true, 10)));
        assert!(server.owner_to_canon.contains_key(&(id1, false, 20)));
        server.socket.0.borrow_mut().clear();
        server.pump_world_population(expired_ms + 700);
        let valid_sent = decode_sent_for(&server, &key, a2);
        assert!(valid_sent.iter().any(|(_, p)| matches!(
            p,
            Packet::Unreliable(UnreliableMsg::PopVehBatch { entities, .. })
            if entities.iter().any(|e| e.model_hash == 1010)
        )));
        assert!(valid_sent.iter().any(|(_, p)| matches!(
            p,
            Packet::Unreliable(UnreliableMsg::PopPedBatch { entities, .. })
            if entities.iter().any(|e| e.model_hash == 2020)
        )));
    }

    #[test]
    fn medium_profile_recovers_from_dropped_spawn_and_periodic_keyframe_loss_within_margin() {
        let (mut server, key) = test_server(2);
        let a1 = SocketAddr::from(([127, 0, 0, 1], 41201));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 41202));
        server.handle_datagram(a1, &sealed_hello(&key, 11, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 21, 1, "Guest", Protagonist::Secondary));
        let id1 = server.addr_to_id[&a1];
        for (addr, x) in [(a1, 50.0), (a2, 52.0)] {
            server.handle_unreliable(
                addr,
                UnreliableMsg::PlayerState(PlayerState { pos: [x, 60.0, 3.0], ..PlayerState::default() }),
                1_000,
            );
        }
        server.step_zones(1_000);

        // Initial Spawn at t=1_000 (simulated as DROPPED on wire!).
        server.handle_pop_veh_batch_pkt(id1, Some(1), &[mk_pop_veh(10, 1010, [55.0, 60.0, 3.0])], 1_000);
        server.pump_world_population(1_000);
        server.socket.0.borrow_mut().clear();

        // Advance at 10 Hz for 4_500 ms (legacy client staleness window) while vehicle moves.
        // Drop the first re-confirm too, and verify the recipient still receives multiple bounded
        // `model_hash == 1010` keyframes well inside 4_500 ms without sending model_hash on every tick.
        let mut total_updates = 0usize;
        let mut model_frames = Vec::new();
        for step in 1..=45u64 {
            let now = 1_000 + step * 100;
            let x = 55.0 + step as f32 * 0.5;
            server.handle_pop_veh_batch_pkt(id1, Some(1 + step as u32), &[mk_pop_veh(10, 0, [x, 60.0, 3.0])], now);
            server.socket.0.borrow_mut().clear();
            server.pump_world_population(now);
            for (_, pkt) in decode_sent_for(&server, &key, a2) {
                if let Packet::Unreliable(UnreliableMsg::PopVehBatch { entities, .. }) = pkt {
                    for e in entities {
                        total_updates += 1;
                        if e.model_hash == 1010 {
                            model_frames.push(now - 1_000);
                        }
                    }
                }
            }
        }
        assert!(total_updates >= 40, "expected steady 10 Hz updates, got {total_updates}");
        assert!(
            model_frames.first().is_some_and(|&ms| ms <= 300),
            "dropped Medium Spawn must trigger fast birth re-confirm <= 300 ms, got {model_frames:?}"
        );
        assert!(
            model_frames.len() >= 6,
            "Medium profile needs >= 6 model keyframes inside 4.5s window (birth re-confirm + periodic), got {model_frames:?}"
        );
        assert!(
            model_frames.len() <= 10,
            "Medium model_hash resend must stay bandwidth-bounded (not every tick), got {model_frames:?}"
        );
    }

    #[test]
    fn guest_vehicle_damage_never_zeros_engine_petrol_or_entity_hp_while_preserving_visual_hits() {
        let (mut server, key) = test_server(2);
        let a1 = SocketAddr::from(([127, 0, 0, 1], 41201));
        let a2 = SocketAddr::from(([127, 0, 0, 1], 41202));
        server.handle_datagram(a1, &sealed_hello(&key, 30, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 31, 1, "Guest", Protagonist::Secondary));
        let (id1, id2) = (server.addr_to_id[&a1], server.addr_to_id[&a2]);
        server.handle_register(id1, 88, 0x90032e09079f6fe, VehicleKind::Ground, [10.0, 20.0, 3.0], 0.0, 100);
        let net_id = server.vehicles.iter().next().unwrap().net_id;
        server.socket.0.borrow_mut().clear();

        // Guest sends a zeroed/wrecked damage state with tyre + window damage: Owner is the sole
        // physical mechanical-HP authority (1000/1000/1000/1000 strictly preserved), while valid
        // visual hits (tyres & windows) still relay strictly to Owner!
        let guest_wreck = VehicleDamageState {
            engine_hp: 0,
            body_hp: 0,
            petrol_hp: 0,
            entity_hp: 0,
            tyre_burst_mask: 0x05,
            window_broken_mask: 0x03,
            ..VehicleDamageState::default()
        };
        server.handle_vehicle_damage(id2, false, net_id, guest_wreck);
        let stored = server.shared_veh_damage.get(&net_id).copied().unwrap();
        assert_eq!(stored.engine_hp, 1000, "guest must never subtract engine_hp");
        assert_eq!(stored.body_hp, 1000, "guest must never subtract body_hp");
        assert_eq!(stored.petrol_hp, 1000, "guest must never subtract petrol_hp");
        assert_eq!(stored.entity_hp, 1000, "guest must never subtract entity_hp");
        assert_eq!(stored.tyre_burst_mask, 0x05);
        assert_eq!(stored.window_broken_mask, 0x03);
        assert_eq!(server.diag.guest_mech_hp_ignored, 1);

        server.flush_reliable(server.now_ms());
        let to_owner = decode_sent_for(&server, &key, a1);
        assert!(to_owner.iter().any(|(_, pkt)| matches!(
            pkt,
            Packet::Reliable { msg: ReliableMsg::VehicleDamage { is_pop: false, net_id: nid, damage }, .. }
            if *nid == net_id
                && damage.engine_hp == 1000
                && damage.body_hp == 1000
                && damage.petrol_hp == 1000
                && damage.entity_hp == 1000
                && damage.tyre_burst_mask == 0x05
        )));

        // Owner CAN still legitimately destroy its own vehicle to 0/0/0/0.
        let owner_boom = VehicleDamageState {
            engine_hp: 0,
            body_hp: 150,
            petrol_hp: 0,
            entity_hp: 0,
            tyre_burst_mask: 0xf3,
            window_broken_mask: 0xff,
            ..VehicleDamageState::default()
        };
        server.handle_vehicle_damage(id1, false, net_id, owner_boom);
        assert_eq!(server.shared_veh_damage.get(&net_id).copied(), Some(owner_boom));
    }

    #[test]
    fn four_players_never_duplicate_protagonists_block_extra_story_privileges_and_preserve_reconnects() {
        use coop_proto::{PRIMARY_MODEL_KEY, SECONDARY_MODEL_KEY, StoryAction, StoryCmd, StoryPhase};

        let (mut server, key) = test_server(4);

        let a1: SocketAddr = "127.0.0.1:43101".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:43102".parse().unwrap();
        let a3: SocketAddr = "127.0.0.1:43103".parse().unwrap();
        let a4: SocketAddr = "127.0.0.1:43104".parse().unwrap();

        // 1. 4 players join: #1 (auto) -> Primary, #2 (auto) -> Secondary,
        //    #3 (explicit Primary!) -> Any, #4 (explicit Secondary!) -> Any.
        server.handle_datagram_at(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Any), 1_000);
        server.handle_datagram_at(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Any), 1_050);
        let id1 = server.addr_to_id[&a1];
        let id2 = server.addr_to_id[&a2];
        assert_eq!(server.peers[&id1].role, Protagonist::Primary);
        assert_eq!(server.peers[&id2].role, Protagonist::Secondary);
        assert_eq!(server.story.host_id(), id1);

        // Start a live story mission on Primary (#1) BEFORE 3rd & 4th join to prove newcomers never hijack it!
        let send_state = |srv: &mut Server<TestCapture>, addr: SocketAddr, pid: u8, run: u32, pkt: u32, model: u64, pos: [f32; 3], flags: u16, now_ms: u64| {
            let ps = PlayerState {
                player_id: pid,
                seq: pkt,
                time_ms: now_ms as u32,
                pos,
                flags,
                model_key: model,
                ..PlayerState::default()
            };
            srv.handle_datagram_at(addr, &seal_unreliable(&key, pid, run, pkt, &UnreliableMsg::PlayerState(ps)), now_ms);
        };
        let send_health = |srv: &mut Server<TestCapture>, addr: SocketAddr, pid: u8, run: u32, pkt: u32, rel: u32, now_ms: u64| {
            srv.handle_datagram_at(
                addr,
                &sealed_reliable_msg(
                    &key, pid, run, pkt, rel, 16,
                    &ReliableMsg::ClientHealthReport {
                        ped_pool_pct: 25,
                        veh_pool_pct: 20,
                        alloc_frag_pct: 10,
                        fps_ok: true,
                        script_veh_used: 4,
                        script_veh_cap: 100,
                        pending_veh_used: 0,
                        ped_pool_used: 50,
                    },
                ),
                now_ms,
            );
        };
        for id in [id1, id2] {
            server.peers.get_mut(&id).unwrap().welcome_acked = true;
        }
        send_health(&mut server, a1, id1, 10, 2, 2, 1_100);
        send_health(&mut server, a2, id2, 20, 2, 2, 1_100);
        send_state(&mut server, a1, id1, 10, 3, PRIMARY_MODEL_KEY, [40.0, 40.0, 5.0], pflag::IN_MISSION, 1_150);
        send_state(&mut server, a2, id2, 20, 3, SECONDARY_MODEL_KEY, [45.0, 40.0, 5.0], 0, 1_150);
        assert_eq!(server.story.phase(), StoryPhase::Active);
        assert_eq!(server.story.host_id(), id1);
        let active_story_before = server.story.snapshot();

        // 3rd & 4th players join requesting Primary & Secondary explicitly: BOTH must get `Protagonist::Any`!
        server.socket.0.borrow_mut().clear();
        server.handle_datagram_at(a3, &sealed_hello(&key, 30, 1, "Extra3", Protagonist::Primary), 1_200);
        server.handle_datagram_at(a4, &sealed_hello(&key, 40, 1, "Extra4", Protagonist::Secondary), 1_250);
        let id3 = server.addr_to_id[&a3];
        let id4 = server.addr_to_id[&a4];
        assert_eq!(server.peers[&id3].role, Protagonist::Any, "3rd player must never duplicate Primary");
        assert_eq!(server.peers[&id4].role, Protagonist::Any, "4th player must never duplicate Secondary");
        assert_eq!(server.story.snapshot(), active_story_before, "3rd/4th join must never disturb Primary's story session");

        // Verify Welcome & PlayerJoined frames on the wire carry `Protagonist::Any` cleanly.
        server.flush_reliable(1_260);
        let to_p3 = decode_sent_for(&server, &key, a3);
        assert!(to_p3.iter().any(|(_, pkt)| matches!(
            pkt,
            Packet::Reliable { msg: ReliableMsg::Welcome { player_id, assigned_role: Protagonist::Any, .. }, .. }
            if *player_id == id3
        )));
        let to_p1 = decode_sent_for(&server, &key, a1);
        assert!(to_p1.iter().any(|(_, pkt)| matches!(
            pkt,
            Packet::Reliable { msg: ReliableMsg::PlayerJoined { player_id, role: Protagonist::Any, .. }, .. }
            if *player_id == id3
        )));
        assert!(to_p1.iter().any(|(_, pkt)| matches!(
            pkt,
            Packet::Reliable { msg: ReliableMsg::PlayerJoined { player_id, role: Protagonist::Any, .. }, .. }
            if *player_id == id4
        )));

        // Strict uniqueness invariant: 1 Primary, 1 Secondary, 2 Any.
        let count_role = |srv: &Server<TestCapture>, r: Protagonist| srv.peers.values().filter(|p| p.role == r).count();
        assert_eq!(count_role(&server, Protagonist::Primary), 1);
        assert_eq!(count_role(&server, Protagonist::Secondary), 1);
        assert_eq!(count_role(&server, Protagonist::Any), 2);

        // 2. Story privilege isolation: extra (`Any`) sending `IN_MISSION` + `StoryCmd` MUST be ignored
        //    and MUST NOT steal mission-host world authority from Primary (#1)!
        for id in [id3, id4] {
            server.peers.get_mut(&id).unwrap().welcome_acked = true;
        }
        send_health(&mut server, a3, id3, 30, 2, 2, 1_300);
        send_health(&mut server, a4, id4, 40, 2, 2, 1_300);
        send_state(&mut server, a3, id3, 30, 3, 0x1234_5678, [48.0, 40.0, 5.0], pflag::IN_MISSION, 1_350);
        send_state(&mut server, a4, id4, 40, 3, 0x8765_4321, [50.0, 40.0, 5.0], 0, 1_350);
        let bad_cmd = StoryCmd {
            action: StoryAction::SetObjective,
            session_id: active_story_before.session_id,
            mission_seq: active_story_before.mission_seq,
            attempt_seq: active_story_before.attempt_seq,
            expected_revision: active_story_before.revision,
            cmd_seq: 1,
            objective_pos: Some([100.0, 200.0, 10.0]),
        };
        server.handle_datagram_at(a3, &sealed_reliable_msg(&key, id3, 30, 4, 3, 16, &ReliableMsg::StoryCmd(bad_cmd)), 1_400);
        assert_eq!(server.story.snapshot(), active_story_before, "extra Any must have zero StoryCmd privileges");

        // World authority: Primary (#1) stays cell owner even when Extra3 (#3) has IN_MISSION!
        let cell = CellId::from_pos([40.0, 40.0, 5.0]);
        send_state(&mut server, a1, id1, 10, 4, PRIMARY_MODEL_KEY, [40.0, 40.0, 5.0], 0, 1_500);
        server.step_zones(1_500);
        assert_eq!(
            server.zones.assignment(cell).unwrap().owner_id,
            id1,
            "Primary must remain designated world owner even when an extra Any peer flags IN_MISSION"
        );

        // 3. Reconnects & host election when Primary (#1) drops temporarily:
        //    - Same-endpoint resume of Extra3 (#3) keeps `Any`.
        //    - Primary (#1) leaves -> Secondary (#2) beats Extra3 (#3) and Extra4 (#4) for designated world owner,
        //      even if Extra3 flags `IN_MISSION`!
        server.handle_datagram_at(a3, &sealed_hello(&key, 31, 1, "Extra3", Protagonist::Any), 2_000);
        assert_eq!(server.peers[&id3].role, Protagonist::Any, "same-endpoint resume preserves Any");

        server.remove_peer(id1, LeaveReason::Quit);
        assert_eq!(server.story.host_id(), 0);
        assert_eq!(server.story.phase(), StoryPhase::Idle);

        // Extra3 reconnects from a NEW UDP port (dup_ids eviction) requesting `auto` while Primary is vacant:
        // must stay `Any` (never hijacks Primary slot while teammates are live), and Secondary (#2) stays host!
        let a3_rebind: SocketAddr = "127.0.0.1:43203".parse().unwrap();
        server.handle_datagram_at(a3_rebind, &sealed_hello(&key, 32, 1, "Extra3", Protagonist::Any), 2_500);
        let id3_new = server.addr_to_id[&a3_rebind];
        assert_eq!(
            server.peers[&id3_new].role,
            Protagonist::Any,
            "port-rebind reconnect of an existing extra peer must stay Any instead of hijacking vacant Primary"
        );
        // Even though `id3_new` received freed player_id #1 (< id2 = #2!), Secondary (#2) MUST outrank Any (#1)!
        assert_eq!(id3_new, 1, "freed lowest player_id reused by rebinding Extra3");
        server.peers.get_mut(&id3_new).unwrap().welcome_acked = true;
        send_health(&mut server, a3_rebind, id3_new, 32, 2, 2, 2_600);
        send_state(&mut server, a3_rebind, id3_new, 32, 3, 0x1234_5678, [48.0, 40.0, 5.0], pflag::IN_MISSION, 2_650);
        send_state(&mut server, a2, id2, 20, 4, SECONDARY_MODEL_KEY, [45.0, 40.0, 5.0], 0, 2_650);
        assert_eq!(server.story.host_id(), 0, "Any peer with id=1 and IN_MISSION must NEVER become story host");
        server.step_zones(2_700);
        assert_eq!(
            server.zones.assignment(cell).unwrap().owner_id,
            id2,
            "Secondary (id=2) must strictly outrank Any (id=1) as designated world owner even if Any has IN_MISSION"
        );

        // Secondary (#2) port-rebinds requesting `auto` while Primary is still vacant -> keeps `Secondary`!
        let a2_rebind: SocketAddr = "127.0.0.1:43202".parse().unwrap();
        server.handle_datagram_at(a2_rebind, &sealed_hello(&key, 21, 1, "Guest", Protagonist::Any), 2_900);
        let id2_new = server.addr_to_id[&a2_rebind];
        assert_eq!(
            server.peers[&id2_new].role,
            Protagonist::Secondary,
            "port-rebind reconnect of Secondary requesting auto preserves Secondary"
        );

        // Original Host rejoins fresh requesting `auto` -> cleanly reclaims Primary & story host, zero duplicates!
        let a1_new: SocketAddr = "127.0.0.1:43201".parse().unwrap();
        server.handle_datagram_at(a1_new, &sealed_hello(&key, 11, 1, "Host", Protagonist::Any), 3_100);
        let id1_new = server.addr_to_id[&a1_new];
        assert_eq!(server.peers[&id1_new].role, Protagonist::Primary);
        assert_eq!(server.story.host_id(), id1_new);
        assert_eq!(count_role(&server, Protagonist::Primary), 1);
        assert_eq!(count_role(&server, Protagonist::Secondary), 1);
        assert_eq!(count_role(&server, Protagonist::Any), 2);
    }

    #[test]
    fn boat_10_guest_sawtooth_burst_never_drains_owner_mech_hp_or_amplifies_to_third_peer() {
        let (mut server, key) = test_server(3);
        let a1: SocketAddr = "127.0.0.1:43301".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:43302".parse().unwrap();
        let a3: SocketAddr = "127.0.0.1:43303".parse().unwrap();
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Guest1", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest2", Protagonist::Secondary));
        server.handle_datagram(a3, &sealed_hello(&key, 30, 1, "Owner3", Protagonist::Any));
        let (id1, id2, id3) = (server.addr_to_id[&a1], server.addr_to_id[&a2], server.addr_to_id[&a3]);

        server.handle_register(id3, 10, 0xc82c_4aba_ac78_97a2, VehicleKind::Boat, [-168.0, -3328.0, 2.0], 0.0, 1_000);
        let boat_id = server.vehicles.iter().next().unwrap().net_id;
        let initial = VehicleDamageState { engine_hp: 950, body_hp: 954, petrol_hp: 1000, entity_hp: 950, ..VehicleDamageState::default() };
        server.handle_vehicle_damage(id3, false, boat_id, initial);
        server.flush_reliable(server.now_ms());
        server.socket.0.borrow_mut().clear();

        // Reproduces incident-2248 Boat #10 (+456.902..458.124): Guest #1 & Guest #2 send -200/250ms
        // mechanical HP drops (754 -> 554 -> 354 -> 350) + one smashed window (0x40).
        for (sender, body, win) in [(id1, 754, 0x40), (id1, 554, 0x40), (id1, 354, 0x40), (id2, 350, 0x40)] {
            server.handle_vehicle_damage(
                sender,
                false,
                boat_id,
                VehicleDamageState {
                    engine_hp: 350,
                    body_hp: body,
                    petrol_hp: 1000,
                    entity_hp: 350,
                    window_broken_mask: win,
                    ..VehicleDamageState::default()
                },
            );
        }
        let stored = server.shared_veh_damage[&boat_id];
        assert_eq!(stored.engine_hp, 950, "owner mechanical engine_hp must be strictly untouched");
        assert_eq!(stored.body_hp, 954, "owner mechanical body_hp must be strictly untouched");
        assert_eq!(stored.entity_hp, 950, "owner mechanical entity_hp must be strictly untouched");
        assert_eq!(stored.window_broken_mask, 0x40, "visual window hit still merges");
        assert_eq!(server.diag.guest_mech_hp_ignored, 4);

        // Relayed ONLY to Owner #3 (1 visual update), NEVER echoed directly to 3rd peer #2!
        server.flush_reliable(server.now_ms());
        let to_owner = decode_sent_for(&server, &key, a3);
        let to_peer2 = decode_sent_for(&server, &key, a2);
        let owner_dmg_msgs = to_owner
            .iter()
            .filter(|(_, p)| matches!(p, Packet::Reliable { msg: ReliableMsg::VehicleDamage { is_pop: false, .. }, .. }))
            .count();
        let peer2_dmg_msgs = to_peer2
            .iter()
            .filter(|(_, p)| matches!(p, Packet::Reliable { msg: ReliableMsg::VehicleDamage { is_pop: false, .. }, .. }))
            .count();
        assert_eq!(owner_dmg_msgs, 1, "only the first visual change relays to owner; mechanical-only repeats emit 0 packets");
        assert_eq!(peer2_dmg_msgs, 0, "guest visual damage must route only to owner (zero 3-way echo)");
    }

    #[test]
    fn pop_veh_and_shared_veh_never_duplicate_on_spatial_promotion_or_parked_boat_rescan() {
        let (mut server, key) = test_server(2);
        server.pop_profile = PopProfile::Full;
        server.zones.set_profile(PopulationProfile::Full);
        let a1: SocketAddr = "127.0.0.1:43401".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:43402".parse().unwrap();
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Host", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let (id1, id2) = (server.addr_to_id[&a1], server.addr_to_id[&a2]);
        for (addr, x) in [(a1, 50.0), (a2, 55.0)] {
            server.handle_unreliable(
                addr,
                UnreliableMsg::PlayerState(PlayerState { pos: [x, 60.0, 1.0], ..PlayerState::default() }),
                1_000,
            );
        }
        server.step_zones(1_000);

        // 1. Owner registers an ambient boat as PopVeh, Guest receives it.
        let boat_model = 0xc82c_4aba_ac78_97a2;
        server.handle_pop_veh_batch(id1, &[mk_pop_veh(11, boat_model, [60.0, 60.0, 1.0])], 1_000);
        server.pump_world_population(1_050);
        assert_eq!(server.zones.entity_count(), 1);
        server.socket.0.borrow_mut().clear();

        // 2. Guest boards the boat and sends VehicleRegister with `promoted_pop_net_id = 0` and
        //    4.5 m wave drift: server MUST spatially retire the overlapping PopVeh BEFORE VehicleSpawned!
        server.handle_register(id2, 5, boat_model, VehicleKind::Boat, [64.5, 60.0, 1.0], 0.0, 1_100);
        assert_eq!(server.zones.entity_count(), 0, "overlapping PopVeh must be retired on promotion");
        assert_eq!(server.vehicles.len(), 1);
        assert_eq!(server.diag.pop_shared_veh_dedup_drops, 1);

        // 3. Owner's world scanner later sees the parked SharedVehicle boat within 5 m and tries
        //    to re-emit it in PopVehBatch: server MUST suppress the duplicate PopVeh!
        server.handle_pop_veh_batch(id1, &[mk_pop_veh(12, boat_model, [63.0, 61.0, 1.0])], 1_200);
        assert_eq!(server.zones.entity_count(), 0, "rescan of active parked SharedVehicle must not spawn duplicate PopVeh");
        assert_eq!(server.diag.pop_shared_veh_dedup_drops, 2);
    }

    #[test]
    fn full_profile_solo_owners_keep_warm_global_registry_above_400m_and_converge_without_duplicates() {
        let (mut server, key) = test_server(3);
        server.pop_profile = PopProfile::Full;
        server.zones.set_profile(PopulationProfile::Full);
        let a1: SocketAddr = "127.0.0.1:43501".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:43502".parse().unwrap();
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "P1", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "P2", Protagonist::Secondary));
        let (id1, id2) = (server.addr_to_id[&a1], server.addr_to_id[&a2]);
        server.peers.get_mut(&id1).unwrap().welcome_acked = true;
        server.peers.get_mut(&id2).unwrap().welcome_acked = true;

        // P1 at x=0 and P2 at x=900 m (far separated Solo!).
        server.handle_unreliable(a1, UnreliableMsg::PlayerState(PlayerState { pos: [0.0, 0.0, 5.0], ..PlayerState::default() }), 1_000);
        server.handle_unreliable(a2, UnreliableMsg::PlayerState(PlayerState { pos: [900.0, 0.0, 5.0], ..PlayerState::default() }), 1_000);
        server.step_zones(1_000);
        assert!(server.zones.is_player_solo(id1) && server.zones.is_player_solo(id2));

        // Both Solo owners warm the global Full registry — including entities > 400 m away!
        server.handle_pop_veh_batch(id1, &[mk_pop_veh(1, 0x1111, [20.0, 0.0, 5.0]), mk_pop_veh(2, 0x2222, [450.0, 0.0, 5.0])], 1_100);
        server.handle_pop_veh_batch(id2, &[mk_pop_veh(1, 0x3333, [910.0, 0.0, 5.0]), mk_pop_veh(2, 0x4444, [1_380.0, 0.0, 5.0])], 1_100);
        assert_eq!(server.zones.entity_count(), 4, "Solo Full owners keep all loaded entities (>400 m included) warm globally");

        // Wire v30 Global Active (Option A): neither Solo player receives Tier 0/1 full-kinematic
        // `PopVehBatch`/`PopPedBatch` cross-sync across the 900 m gap, while BOTH receive 100% of
        // all 4 active server vehicles via lightweight `PopGlobalPage`!
        server.socket.0.borrow_mut().clear();
        server.pump_world_population(1_150);
        for &(addr, label) in &[(a1, "Solo P1"), (a2, "Solo P2")] {
            let sent = decode_sent_for(&server, &key, addr);
            let tier01_batches = sent
                .iter()
                .filter(|(_, p)| matches!(p, Packet::Unreliable(UnreliableMsg::PopVehBatch { .. } | UnreliableMsg::PopPedBatch { .. })))
                .count();
            assert_eq!(tier01_batches, 0, "{label} must receive 0 Tier 0/1 full-kinematic pop batches");
            let global_veh_models: BTreeSet<u64> = sent
                .iter()
                .flat_map(|(_, p)| match p {
                    Packet::Unreliable(UnreliableMsg::PopGlobalPage { is_veh: true, entries, .. }) => {
                        entries.iter().map(|e| e.model_hash).collect::<Vec<_>>()
                    }
                    _ => Vec::new(),
                })
                .collect();
            assert_eq!(global_veh_models.len(), 4, "{label} must cache all 4 active global vehicles: {global_veh_models:?}");
        }
        assert_eq!(server.zones.recipient_stream_breakdown(id2).deferred_far_invisible, 2);

        // P2 approaches to x=220 m (<= 260 m Full coupling): P1 stays Cluster Owner with its
        // already-warm registry intact, P2's old solo entities retire cleanly (zero duplicates!),
        // and P2 immediately receives P1's near car + 450 m car (now 230 m away!) without re-upload!
        server.handle_unreliable(a2, UnreliableMsg::PlayerState(PlayerState { pos: [220.0, 0.0, 5.0], ..PlayerState::default() }), 2_000);
        server.step_zones(2_000);
        assert_eq!(server.zones.entity_count(), 2, "P2's old solo traffic retired cleanly on Mirror transition");
        assert_eq!(server.global_pop.veh_count(), 2, "GlobalPopDirectory must stay 1:1 with ZoneAuthority");
        server.socket.0.borrow_mut().clear();
        server.pump_world_population(2_050);
        let sent_p2 = decode_sent_for(&server, &key, a2);
        let models_p2: Vec<u64> = sent_p2
            .iter()
            .flat_map(|(_, pkt)| match pkt {
                Packet::Unreliable(UnreliableMsg::PopVehBatch { entities, .. }) => {
                    entities.iter().map(|e| e.model_hash).collect::<Vec<_>>()
                }
                _ => Vec::new(),
            })
            .collect();
        assert!(models_p2.contains(&0x1111) && models_p2.contains(&0x2222), "both warm cars stream at once: {models_p2:?}");
    }

    #[test]
    fn out_of_order_reliable_damage_health_and_waypoint_never_rewind_server_state() {
        let (mut server, key) = test_server(2);
        let a1: SocketAddr = "127.0.0.1:43601".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:43602".parse().unwrap();
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Owner", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "Guest", Protagonist::Secondary));
        let id1 = server.addr_to_id[&a1];

        // Register shared vehicle #1 owned by Owner.
        server.handle_register(id1, 1, 0xaaaa, VehicleKind::Ground, [10.0, 20.0, 3.0], 0.0, 1_000);
        let net_id = server.vehicles.iter().next().unwrap().net_id;

        // 1. Owner fatal VehicleDamage arrives at rel_seq=11 BEFORE delayed healthy rel_seq=10:
        //    the late rel_seq=10 MUST be ignored so fatal engine_hp=0 never rewinds to 1000!
        let wrecked = VehicleDamageState { engine_hp: 0, body_hp: 100, petrol_hp: 0, entity_hp: 0, ..VehicleDamageState::default() };
        let healthy = VehicleDamageState { engine_hp: 1000, body_hp: 1000, petrol_hp: 1000, entity_hp: 1000, ..VehicleDamageState::default() };
        server.handle_reliable_pkt(a1, Some(100), Some(100), Some(11), ReliableMsg::VehicleDamage { is_pop: false, net_id, damage: wrecked }, 1_100);
        server.handle_reliable_pkt(a1, Some(101), Some(99), Some(10), ReliableMsg::VehicleDamage { is_pop: false, net_id, damage: healthy }, 1_120);
        assert_eq!(server.shared_veh_damage[&net_id], wrecked, "delayed rel_seq=10 must not rewind fatal owner damage");

        // 2. ClientHealthReport: newer healthy rel_seq=21 arrives BEFORE stale pressured rel_seq=20:
        //    stale 95% pool pressure MUST NOT overwrite healthy 25% telemetry!
        server.handle_reliable_pkt(a1, Some(102), Some(102), Some(21), ReliableMsg::ClientHealthReport {
            ped_pool_pct: 25, veh_pool_pct: 25, alloc_frag_pct: 10, fps_ok: true,
            script_veh_used: 12, script_veh_cap: 100, pending_veh_used: 0, ped_pool_used: 40,
        }, 1_200);
        server.handle_reliable_pkt(a1, Some(103), Some(101), Some(20), ReliableMsg::ClientHealthReport {
            ped_pool_pct: 95, veh_pool_pct: 95, alloc_frag_pct: 80, fps_ok: false,
            script_veh_used: 80, script_veh_cap: 100, pending_veh_used: 12, ped_pool_used: 200,
        }, 1_220);
        assert_eq!(server.peers[&id1].ped_pool_pct, 25, "delayed health report must not rewind pool pressure");
        assert!(server.peers[&id1].fps_ok);

        // 3. Waypoint: newer clear (active=false) at rel_seq=31 arrives BEFORE delayed set at rel_seq=30:
        //    delayed set MUST NOT resurrect the cleared waypoint!
        server.handle_reliable_pkt(a1, Some(104), Some(104), Some(31), ReliableMsg::Waypoint {
            player_id: id1, active: false, x: 0.0, y: 0.0, z: 0.0,
        }, 1_300);
        server.handle_reliable_pkt(a1, Some(105), Some(103), Some(30), ReliableMsg::Waypoint {
            player_id: id1, active: true, x: 500.0, y: 600.0, z: 10.0,
        }, 1_320);
        assert_eq!(server.peers[&id1].latest_waypoint, Some((false, 0.0, 0.0, 0.0)), "delayed waypoint set must not resurrect cleared pin");
        assert_eq!(server.diag.stale_reliable_drops, 3);
    }

    #[test]
    fn newcomer_receives_3d_pose_replay_for_existing_parked_car_and_boat_on_welcome_ack() {
        let (mut server, key) = test_server(2);
        let a1: SocketAddr = "127.0.0.1:43611".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:43612".parse().unwrap();
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "Owner", Protagonist::Primary));
        let id1 = server.addr_to_id[&a1];

        // Owner spawns a boat, drives it to a pitched 3D pose on water, then exits (empty boat).
        server.handle_register(id1, 7, 0xb0a7, VehicleKind::Boat, [0.0, 0.0, 1.0], 0.0, 1_000);
        let boat_id = server.vehicles.iter().next().unwrap().net_id;
        server.handle_unreliable(
            a1,
            UnreliableMsg::VehicleState(coop_proto::VehicleState {
                net_id: boat_id,
                owner_id: id1,
                seq: 42,
                time_ms: 9_876,
                pos: [120.0, -45.0, 1.6],
                vel: [0.4, -0.3, 0.2],
                rot: [0.14, -0.09, 2.35],
                flags: 0,
                steer_i8: 0,
                yaw_rate_mrad: 0,
            }),
            1_200,
        );
        // Owner exits boat (driverless).
        server.vehicles.set_occupancy(id1, None);

        // Newcomer joins and ACKs Welcome: MUST receive a 3D VehicleState snapshot preserving exact
        // pitch/roll/yaw, zeroed velocity + HANDBRAKE, and Owner's exact clock timestamp (9_876)!
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "LateJoiner", Protagonist::Secondary));
        let id2 = server.addr_to_id[&a2];
        server.socket.0.borrow_mut().clear();
        server.replay_sanitized_peer_states_to(id2, a2, 5_000);

        let sent = decode_sent_for(&server, &key, a2);
        let boat_snap = sent.iter().find_map(|(_, pkt)| match pkt {
            Packet::Unreliable(UnreliableMsg::VehicleState(st)) if st.net_id == boat_id => Some(*st),
            _ => None,
        });
        let st = boat_snap.expect("newcomer must receive 3D VehicleState replay for existing boat");
        assert_eq!(st.pos, [120.0, -45.0, 1.6]);
        assert_eq!(st.rot, [0.14, -0.09, 2.35], "3D pitch/roll/yaw must be preserved");
        assert_eq!(st.vel, [0.0; 3], "empty parked boat replay must zero velocity");
        assert_ne!(st.flags & coop_proto::vflag::HANDBRAKE, 0, "empty boat replay must set HANDBRAKE");
        assert_eq!(st.time_ms, 9_876, "must preserve owner clock domain");
        assert_eq!(st.seq, 42);
    }

    #[test]
    fn solo_km_separated_global_active_sync_and_immediate_disconnect_despawn() {
        let (mut server, key) = test_server(4);
        server.pop_profile = PopProfile::Full;
        server.zones.set_profile(PopulationProfile::Full);
        let a1: SocketAddr = "127.0.0.1:43711".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:43712".parse().unwrap();
        server.handle_datagram(a1, &sealed_hello(&key, 10, 1, "FarSoloA", Protagonist::Primary));
        server.handle_datagram(a2, &sealed_hello(&key, 20, 1, "FarSoloB", Protagonist::Secondary));
        let id1 = server.addr_to_id[&a1];
        let id2 = server.addr_to_id[&a2];

        // Place both peers 3 km apart (both Solo!) with real engine telemetry.
        for &(a, id, x) in &[(a1, id1, 0.0f32), (a2, id2, 3_000.0f32)] {
            server.handle_reliable(
                a,
                ReliableMsg::ClientHealthReport {
                    ped_pool_pct: 25, veh_pool_pct: 25, alloc_frag_pct: 10, fps_ok: true,
                    script_veh_used: 10, script_veh_cap: 100, pending_veh_used: 0, ped_pool_used: 40,
                },
                1_000,
            );
            server.handle_unreliable(
                a,
                UnreliableMsg::PlayerState(PlayerState {
                    player_id: id,
                    model_key: 0x1111,
                    pos: [x, 0.0, 5.0],
                    ..PlayerState::default()
                }),
                1_000,
            );
        }
        server.step_zones(1_000);
        assert!(server.zones.is_player_solo(id1));
        assert!(server.zones.is_player_solo(id2));

        // Peer 1 uploads 4 vehicles at 0 km; Peer 2 uploads 3 vehicles at 3 km.
        let v1: Vec<PopVehState> = (1..=4u16)
            .map(|i| PopVehState {
                net_id: i, entity_gen: 7, kind: PopVehKind::Ambient, veh_kind: VehicleKind::Ground,
                model_hash: 0xaa00 + u64::from(i), pos: [f32::from(i) * 5.0, 0.0, 5.0],
                ..PopVehState::default()
            })
            .collect();
        let v2: Vec<PopVehState> = (1..=3u16)
            .map(|i| PopVehState {
                net_id: i, entity_gen: 9, kind: PopVehKind::Police, veh_kind: VehicleKind::Ground,
                model_hash: 0xbb00 + u64::from(i), pos: [3_000.0 + f32::from(i) * 5.0, 0.0, 5.0],
                ..PopVehState::default()
            })
            .collect();
        server.handle_pop_veh_batch(id1, &v1, 1_050);
        server.handle_pop_veh_batch(id2, &v2, 1_050);
        assert_eq!(server.global_pop.veh_count(), 7);

        // Pump world population: BOTH far-apart Solo peers MUST receive all 7 vehicles via PopGlobalPage
        // while receiving ZERO Tier 0/1 PopVehBatch packets!
        server.socket.0.borrow_mut().clear();
        for step in 0..6u64 {
            server.pump_world_population(1_100 + step * 66);
        }
        for &(a, label) in &[(a1, "SoloA"), (a2, "SoloB")] {
            let sent = decode_sent_for(&server, &key, a);
            let mut ids = BTreeSet::new();
            let mut tier01_batches = 0usize;
            for (_, pkt) in &sent {
                match pkt {
                    Packet::Unreliable(UnreliableMsg::PopGlobalPage { is_veh: true, entries, .. }) => {
                        for e in entries {
                            ids.insert((e.net_id, e.entity_gen, e.owner_id));
                        }
                    }
                    Packet::Unreliable(UnreliableMsg::PopVehBatch { .. }) => {
                        tier01_batches += 1;
                    }
                    _ => {}
                }
            }
            assert_eq!(tier01_batches, 0, "{label} while Solo must receive 0 Tier 0/1 PopVehBatch");
            assert_eq!(ids.len(), 7, "{label} while Solo must cache 100% of all 7 global vehicles");
            assert_eq!(ids.iter().filter(|t| t.2 == id1).count(), 4);
            assert_eq!(ids.iter().filter(|t| t.2 == id2).count(), 3);
        }

        // Now Peer 2 (far Solo owner) disconnects: its 3 vehicles MUST be retired immediately
        // from `global_pop` (Option A: active-only!) and Peer 1 MUST receive generation-fenced
        // `PopGlobalDespawn` on the very next pump tick (zero 20 s ghost wait!).
        server.socket.0.borrow_mut().clear();
        server.remove_peer(id2, LeaveReason::Quit);
        assert_eq!(server.global_pop.veh_count(), 4, "Solo owner disconnect must purge its entities immediately");
        server.pump_world_population(1_600);
        let sent_a1 = decode_sent_for(&server, &key, a1);
        let despawned: Vec<(u16, u16)> = sent_a1
            .iter()
            .filter_map(|(_, pkt)| match pkt {
                Packet::Reliable { msg: ReliableMsg::PopGlobalDespawn { vehicles, .. }, .. } => Some(vehicles.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(despawned.len(), 3, "SoloA must receive immediate PopGlobalDespawn for all 3 of SoloB's vehicles");
        assert!(despawned.iter().all(|&(_, egen)| egen == 9), "despawns must carry exact generation=9");
    }
}
