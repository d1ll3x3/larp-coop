//! Client-side unbounded Global Active World Population cache, loss recovery,
//! rolling telemetry, and anticipatory Layer-2 IPC projection (`Wire v30`, Option A).
//!
//! Pure deterministic Rust (zero sockets, zero OS I/O, fully unit-tested).
//!
//! Architectural separation (`qa/PROPOSED_GLOBAL_WORLD.md`):
//! - **Layer 1 (`GlobalPopCache`)**: Unbounded RAM cache (`> 640` peds & `> 768` vehicles)
//!   populated for **every** connected client (`Owner`, `Mirror`, and far-separated `Solo`)
//!   carrying exact `(net_id, entity_gen, owner_id)` for 100% of active server entities.
//! - **Layer 2 (`project_to_ipc`)**: Role-aware bounded projection into the existing
//!   `coop-ipc` `v28` `RemotePopSnapshot` (`<= 640p / <= 768v`, zero IPC layout changes):
//!   - Strictly excludes `owner_id == local_id` (zero self-mirroring, zero double/triple sim).
//!   - While `Solo` or `Owner`: projects ONLY approaching foreign entities within
//!     [`GLOBAL_IPC_PREWARM_RANGE_M`] (`450 m`) so the DLL pre-warms foreign vehicle models
//!     ahead of overlap with zero physical spawns (and projects `0` entities when `> 450 m`).
//!   - While `Mirror`: merges high-rate Tier 0/1 interpolated poses with immediate `0 ms`
//!     `GlobalPopCache` fallback for all nearby/approaching foreign entities, strictly capped
//!     at `MAX_POP_VEHS`/`MAX_POP_PEDS` with priority ranking (`Mission > Police > Combat >
//!     Moving/Occupied > Seated > Parked`) and explicit `deferred_ipc_cap` accounting.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use coop_ipc::{MAX_POP_PEDS, MAX_POP_VEHS};
use coop_proto::{
    GLOBAL_IPC_PREWARM_RANGE_M, GlobalPopDelta, GlobalPopEntry, MAX_GLOBAL_SYNC_REQ_PAGES,
    PopPedKind, PopPedState, PopVehKind, PopVehState, ReliableMsg, VehicleKind, classify_global_lod,
    pop_pflag, unpack_speed_q, vflag,
};

/// Maximum horizontal distance (m) for immediate `0 ms` Mirror fallback projection from
/// `GlobalPopCache` into `RemotePopSnapshot` (matches `FULL_STREAM_ENTER_M` so Mirror never
/// attempts physical 3D spawns beyond terrain streaming range or resurrects `SCOPE_EXIT` entities).
pub const MIRROR_IPC_HOT_RANGE_M: f32 = 260.0;
/// Delay (ms) after the latest page arrival before requesting missing snapshot pages.
pub const MISSING_PAGE_RETRY_MS: u64 = 300;
/// Minimum interval (ms) between consecutive `PopGlobalSyncReq` messages.
pub const SYNC_REQ_COOLDOWN_MS: u64 = 350;
/// Minimum interval (ms) between consecutive `full_resync = true` requests.
pub const FULL_RESYNC_REQ_COOLDOWN_MS: u64 = 1_500;
/// Duration (ms) a completed cache must disagree with `server_total_*` before triggering full resync.
pub const DRIFT_RESYNC_GRACE_MS: u64 = 1_200;
/// Rolling RX telemetry window (ms).
const RX_WINDOW_MS: u64 = 1_000;

#[inline]
fn dist_xy(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

#[inline]
fn est_page_bytes(n: usize) -> u32 {
    (28 + 16 + n * 38) as u32
}

#[inline]
fn est_delta_bytes(n: usize) -> u32 {
    (28 + 10 + n * 25) as u32
}

#[inline]
fn est_despawn_bytes(np: usize, nv: usize) -> u32 {
    (40 + 11 + (np + nv) * 4).min(1_050) as u32
}

/// Returns the deterministic atomic sidecar telemetry path for a given IPC file path
/// (`<ipc>.global.json`, zero changes to `coop-ipc` `v28` shared memory layout).
pub fn global_sidecar_path(ipc_path: &Path) -> PathBuf {
    let mut os = ipc_path.as_os_str().to_os_string();
    os.push(".global.json");
    PathBuf::from(os)
}

/// One authoritative active entity stored in [`GlobalPopCache`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CachedGlobalEntity {
    pub entry: GlobalPopEntry,
    pub speed_mps: f32,
    pub tier: u8,
    pub last_heard_ms: u64,
    seen_in_snapshot_seq: u16,
    touched_after_snapshot_start: bool,
    /// `(server run, packet number)` of the datagram that last updated this entity, when known.
    last_order: Option<(u32, u32)>,
}

/// Whether `incoming` (run, packet) is older than or equal to `applied` within the same run.
fn is_stale_order(applied: Option<(u32, u32)>, incoming: Option<(u32, u32)>) -> bool {
    match (applied, incoming) {
        (Some((ar, ap)), Some((ir, ip))) => ar == ir && !coop_proto::reliable::seq_gt(ip, ap),
        _ => false,
    }
}

impl CachedGlobalEntity {
    /// Synthesizes a `PopVehState` directly from the global cache (for `0 ms` cold-start Mirror
    /// fallback or `<= 450 m` foreign pre-warm projection before Tier 0/1 batches arrive).
    pub fn to_pop_veh_state(&self) -> PopVehState {
        let e = self.entry;
        let h = if e.heading.is_finite() { e.heading } else { 0.0 };
        let spd = if self.speed_mps.is_finite() { self.speed_mps.max(0.0) } else { 0.0 };
        let vx = -h.sin() * spd;
        let vy = h.cos() * spd;
        PopVehState {
            net_id: e.net_id,
            entity_gen: e.entity_gen,
            kind: PopVehKind::from_u8(e.kind).unwrap_or_default(),
            veh_kind: VehicleKind::from_u8(e.sub_kind).unwrap_or_default(),
            priority_tier: self.tier.min(3),
            pop_type: e.pop_type,
            model_hash: e.model_hash,
            look_hash: 0,
            pos: e.pos,
            vel: [vx, vy, 0.0],
            rot: [0.0, 0.0, h],
            steer_i8: 0,
            flags: e.flags & vflag::KNOWN,
        }
    }

    /// Synthesizes a `PopPedState` directly from the global cache.
    pub fn to_pop_ped_state(&self) -> PopPedState {
        let e = self.entry;
        let h = if e.heading.is_finite() { e.heading } else { 0.0 };
        let spd = if self.speed_mps.is_finite() { self.speed_mps.max(0.0) } else { 0.0 };
        let vx = -h.sin() * spd;
        let vy = h.cos() * spd;
        PopPedState {
            net_id: e.net_id,
            entity_gen: e.entity_gen,
            kind: PopPedKind::from_u8(e.kind).unwrap_or_default(),
            priority_tier: self.tier.min(3),
            model_hash: e.model_hash,
            pos: e.pos,
            vel: [vx, vy, 0.0],
            heading: h,
            health: 200,
            weapon: 0,
            variation_hash: 0,
            flags: (e.flags & pop_pflag::KNOWN) & !pop_pflag::SEATED_COMPACT,
            veh_net_id: e.veh_net_id,
            seat: (e.sub_kind as i8).clamp(coop_proto::DRIVER_SEAT, coop_proto::MAX_SEAT),
        }
    }
}

/// Output of projecting Layer-1 [`GlobalPopCache`] + live Tier 0/1 interpolators into Layer-2 IPC.
#[derive(Debug, Default)]
pub struct IpcProjection {
    pub vehs: Vec<(u16, PopVehState, u32)>,
    pub peds: Vec<(u16, PopPedState, u32)>,
    pub deferred_ipc_cap_vehs: u16,
    pub deferred_ipc_cap_peds: u16,
}

/// Pure deterministic client-side Global Active Population Cache (`Option A`).
#[derive(Debug, Clone, Default)]
pub struct GlobalPopCache {
    /// Entity updates skipped because a newer datagram of the same run already applied (Pulido).
    stale_ordered_skips: u64,
    sync_epoch: u32,
    snapshot_seq: u16,
    ped_page_count: u16,
    veh_page_count: u16,
    ped_pages_received: BTreeSet<u16>,
    veh_pages_received: BTreeSet<u16>,
    snapshot_complete: bool,
    server_total_peds: u16,
    server_total_vehs: u16,
    peds: BTreeMap<u16, CachedGlobalEntity>,
    vehs: BTreeMap<u16, CachedGlobalEntity>,
    connected_since_ms: Option<u64>,
    last_page_rx_ms: u64,
    last_sync_req_ms: u64,
    last_full_resync_req_ms: u64,
    mismatch_since_ms: Option<u64>,
    unknown_delta_seen: bool,
    rx_samples: VecDeque<(u64, u32)>,
    rx_window_bytes: u64,
    pub rx_bytes_total: u64,
    pub pages_received: u64,
    pub deltas_applied: u64,
    pub despawns_applied: u64,
    pub loss_resyncs: u64,
    pub stale_despawns_ignored: u64,
    pub last_ipc_projected_vehs: u16,
    pub last_ipc_projected_peds: u16,
    pub last_deferred_ipc_cap_vehs: u16,
    pub last_deferred_ipc_cap_peds: u16,
    dirty_version: u64,
}

impl GlobalPopCache {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn on_connected(&mut self, now_ms: u64) {
        self.reset();
        self.connected_since_ms = Some(now_ms);
    }

    pub fn stale_ordered_skips(&self) -> u64 {
        self.stale_ordered_skips
    }

    pub fn sync_epoch(&self) -> u32 {
        self.sync_epoch
    }

    pub fn snapshot_seq(&self) -> u16 {
        self.snapshot_seq
    }

    pub fn snapshot_complete(&self) -> bool {
        self.snapshot_complete
    }

    pub fn ped_count(&self) -> usize {
        self.peds.len()
    }

    pub fn veh_count(&self) -> usize {
        self.vehs.len()
    }

    pub fn server_totals(&self) -> (u16, u16) {
        (self.server_total_peds, self.server_total_vehs)
    }

    pub fn dirty_version(&self) -> u64 {
        self.dirty_version
    }

    pub fn peds(&self) -> &BTreeMap<u16, CachedGlobalEntity> {
        &self.peds
    }

    pub fn vehs(&self) -> &BTreeMap<u16, CachedGlobalEntity> {
        &self.vehs
    }

    /// Returns catch-up progress (`0..=100%`).
    pub fn sync_progress_pct(&self) -> u8 {
        if self.snapshot_complete {
            return 100;
        }
        let total_pages = u32::from(self.ped_page_count) + u32::from(self.veh_page_count);
        if total_pages == 0 {
            return 0;
        }
        let got = (self.ped_pages_received.len() + self.veh_pages_received.len()) as u32;
        ((got.saturating_mul(100)) / total_pages).min(99) as u8
    }

    /// Rolling 1-second receive rate (KB/s).
    pub fn rx_kbps(&mut self, now_ms: u64) -> f64 {
        self.prune_rx_window(now_ms);
        self.rx_window_bytes as f64 / 1024.0
    }

    fn record_rx(&mut self, now_ms: u64, bytes: u32) {
        self.rx_bytes_total = self.rx_bytes_total.saturating_add(u64::from(bytes));
        self.rx_samples.push_back((now_ms, bytes));
        self.rx_window_bytes = self.rx_window_bytes.saturating_add(u64::from(bytes));
        self.prune_rx_window(now_ms);
    }

    fn prune_rx_window(&mut self, now_ms: u64) {
        while let Some(&(ts, b)) = self.rx_samples.front() {
            if now_ms.saturating_sub(ts) > RX_WINDOW_MS {
                self.rx_samples.pop_front();
                self.rx_window_bytes = self.rx_window_bytes.saturating_sub(u64::from(b));
            } else {
                break;
            }
        }
    }

    fn bump_dirty(&mut self) {
        self.dirty_version = self.dirty_version.wrapping_add(1);
    }

    fn switch_epoch(&mut self, new_epoch: u32) {
        self.sync_epoch = new_epoch;
        self.snapshot_seq = 0;
        self.ped_page_count = 0;
        self.veh_page_count = 0;
        self.ped_pages_received.clear();
        self.veh_pages_received.clear();
        self.snapshot_complete = false;
        self.peds.clear();
        self.vehs.clear();
        self.mismatch_since_ms = None;
        self.unknown_delta_seen = false;
        self.bump_dirty();
    }

    /// Applies one incoming `UnreliableMsg::PopGlobalPage` (paged catch-up, resend, or live birth).
    #[allow(clippy::too_many_arguments)]
    pub fn apply_page(
        &mut self,
        sync_epoch: u32,
        snapshot_seq: u16,
        is_veh: bool,
        page_idx: u16,
        page_count: u16,
        server_total_peds: u16,
        server_total_vehs: u16,
        entries: &[GlobalPopEntry],
        now_ms: u64,
    ) {
        self.apply_page_ordered(sync_epoch, snapshot_seq, is_veh, page_idx, page_count, server_total_peds, server_total_vehs, entries, None, now_ms);
    }

    /// [`Self::apply_page`] with the carrying datagram's `(server run, packet number)`: an entity
    /// already updated by a newer datagram of the same run and generation is left untouched, so a
    /// reordered old page cannot regress its owner, flags or pose (wire unchanged: the packet number
    /// is the transport's own order).
    #[allow(clippy::too_many_arguments)]
    pub fn apply_page_ordered(
        &mut self,
        sync_epoch: u32,
        snapshot_seq: u16,
        is_veh: bool,
        page_idx: u16,
        page_count: u16,
        server_total_peds: u16,
        server_total_vehs: u16,
        entries: &[GlobalPopEntry],
        order: Option<(u32, u32)>,
        now_ms: u64,
    ) {
        self.record_rx(now_ms, est_page_bytes(entries.len()));
        if sync_epoch == 0 {
            return;
        }
        if self.sync_epoch != 0 && sync_epoch < self.sync_epoch {
            return;
        }
        if sync_epoch > self.sync_epoch {
            self.switch_epoch(sync_epoch);
        }
        // A retransmission must never rewind a live pose, resurrect a retired ID,
        // or reset the loss timer with obsolete population totals.
        if snapshot_seq != 0 && self.snapshot_seq != 0 {
            if snapshot_seq == self.snapshot_seq {
                let received = if is_veh { &self.veh_pages_received } else { &self.ped_pages_received };
                if received.contains(&page_idx) {
                    return;
                }
            } else if self.snapshot_seq.wrapping_sub(snapshot_seq) < 32_768 {
                return;
            }
        }
        self.server_total_peds = server_total_peds;
        self.server_total_vehs = server_total_vehs;
        self.pages_received = self.pages_received.saturating_add(1);
        self.last_page_rx_ms = now_ms;

        if snapshot_seq != 0 {
            if snapshot_seq != self.snapshot_seq {
                self.snapshot_seq = snapshot_seq;
                self.ped_page_count = 0;
                self.veh_page_count = 0;
                self.ped_pages_received.clear();
                self.veh_pages_received.clear();
                self.snapshot_complete = false;
                for ent in self.peds.values_mut() {
                    ent.touched_after_snapshot_start = false;
                }
                for ent in self.vehs.values_mut() {
                    ent.touched_after_snapshot_start = false;
                }
            }
            let pc = page_count.max(1);
            if is_veh {
                self.veh_page_count = self.veh_page_count.max(pc);
                if page_idx < self.veh_page_count {
                    self.veh_pages_received.insert(page_idx);
                }
            } else {
                self.ped_page_count = self.ped_page_count.max(pc);
                if page_idx < self.ped_page_count {
                    self.ped_pages_received.insert(page_idx);
                }
            }
        }

        let map = if is_veh { &mut self.vehs } else { &mut self.peds };
        let active_snap = self.snapshot_seq;
        for &e in entries {
            if !e.is_valid(is_veh) {
                continue;
            }
            if snapshot_seq == 0
                && let Some(cur) = map.get(&e.net_id)
                && cur.entry.entity_gen != e.entity_gen
                && cur.entry.entity_gen.wrapping_sub(e.entity_gen) < 32_768
            {
                // Ignore stale out-of-order live-birth page for an older entity generation.
                continue;
            }
            if let Some(cur) = map.get(&e.net_id)
                && cur.entry.entity_gen == e.entity_gen
                && is_stale_order(cur.last_order, order)
            {
                self.stale_ordered_skips = self.stale_ordered_skips.saturating_add(1);
                continue;
            }
            let prev_speed = map
                .get(&e.net_id)
                .filter(|c| c.entry.entity_gen == e.entity_gen)
                .map_or(0.0, |c| c.speed_mps);
            let prev_tier = map
                .get(&e.net_id)
                .filter(|c| c.entry.entity_gen == e.entity_gen)
                .map_or(2, |c| c.tier);
            map.insert(
                e.net_id,
                CachedGlobalEntity {
                    entry: e,
                    speed_mps: prev_speed,
                    tier: prev_tier,
                    last_heard_ms: now_ms,
                    seen_in_snapshot_seq: if snapshot_seq != 0 { active_snap } else { 0 },
                    touched_after_snapshot_start: snapshot_seq == 0,
                    last_order: order,
                },
            );
        }

        // Complete paged catch-up/resync and sweep any phantoms absent from the fresh snapshot.
        if !self.snapshot_complete
            && self.snapshot_seq != 0
            && self.ped_page_count > 0
            && self.veh_page_count > 0
            && self.ped_pages_received.len() >= usize::from(self.ped_page_count)
            && self.veh_pages_received.len() >= usize::from(self.veh_page_count)
        {
            self.snapshot_complete = true;
            let keep_seq = self.snapshot_seq;
            self.peds
                .retain(|_, c| c.seen_in_snapshot_seq == keep_seq || c.touched_after_snapshot_start);
            self.vehs
                .retain(|_, c| c.seen_in_snapshot_seq == keep_seq || c.touched_after_snapshot_start);
            self.unknown_delta_seen = false;
            self.mismatch_since_ms = None;
        }
        self.bump_dirty();
    }

    /// Applies one incoming `UnreliableMsg::PopGlobalDelta` (compact LOD pose/speed update
    /// or 1 Hz authoritative totals heartbeat).
    pub fn apply_delta(
        &mut self,
        sync_epoch: u32,
        is_veh: bool,
        server_total_peds: u16,
        server_total_vehs: u16,
        deltas: &[GlobalPopDelta],
        now_ms: u64,
    ) {
        self.apply_delta_ordered(sync_epoch, is_veh, server_total_peds, server_total_vehs, deltas, None, now_ms);
    }

    /// [`Self::apply_delta`] with the carrying datagram's `(server run, packet number)`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_delta_ordered(
        &mut self,
        sync_epoch: u32,
        is_veh: bool,
        server_total_peds: u16,
        server_total_vehs: u16,
        deltas: &[GlobalPopDelta],
        order: Option<(u32, u32)>,
        now_ms: u64,
    ) {
        self.record_rx(now_ms, est_delta_bytes(deltas.len()));
        if sync_epoch == 0 {
            return;
        }
        if self.sync_epoch != 0 && sync_epoch < self.sync_epoch {
            return;
        }
        if sync_epoch > self.sync_epoch {
            self.switch_epoch(sync_epoch);
            self.unknown_delta_seen = true;
        }
        self.server_total_peds = server_total_peds;
        self.server_total_vehs = server_total_vehs;

        let map = if is_veh { &mut self.vehs } else { &mut self.peds };
        for &d in deltas {
            if !d.is_valid(is_veh) {
                continue;
            }
            if let Some(cur) = map.get_mut(&d.net_id) {
                if cur.entry.entity_gen == d.entity_gen && is_stale_order(cur.last_order, order) {
                    self.stale_ordered_skips = self.stale_ordered_skips.saturating_add(1);
                } else if cur.entry.entity_gen == d.entity_gen {
                    if order.is_some() {
                        cur.last_order = order;
                    }
                    cur.entry.owner_id = d.owner_id;
                    cur.entry.flags = d.flags;
                    cur.entry.pos = d.pos;
                    cur.entry.heading = d.heading;
                    cur.tier = d.tier.min(3);
                    cur.speed_mps = unpack_speed_q(d.speed_q);
                    cur.last_heard_ms = now_ms;
                    cur.touched_after_snapshot_start = true;
                    self.deltas_applied = self.deltas_applied.saturating_add(1);
                } else {
                    // Generation advanced while birth page dropped -> request resync.
                    self.unknown_delta_seen = true;
                }
            } else {
                // Unknown entity ID (live-birth page dropped under packet loss) -> request resync.
                self.unknown_delta_seen = true;
            }
        }
        self.bump_dirty();
    }

    /// Applies one reliable generation-fenced `PopGlobalDespawn`.
    pub fn apply_despawn(
        &mut self,
        sync_epoch: u32,
        server_total_peds: u16,
        server_total_vehs: u16,
        peds: &[(u16, u16)],
        vehicles: &[(u16, u16)],
        now_ms: u64,
    ) {
        self.record_rx(now_ms, est_despawn_bytes(peds.len(), vehicles.len()));
        if sync_epoch != 0 && self.sync_epoch != 0 && sync_epoch < self.sync_epoch {
            return;
        }
        if sync_epoch > self.sync_epoch {
            self.switch_epoch(sync_epoch);
        }
        self.server_total_peds = server_total_peds;
        self.server_total_vehs = server_total_vehs;
        for &(id, egen) in peds {
            if let Some(cur) = self.peds.get(&id) {
                if egen == 0 || cur.entry.entity_gen == egen {
                    self.peds.remove(&id);
                    self.despawns_applied = self.despawns_applied.saturating_add(1);
                } else {
                    self.stale_despawns_ignored = self.stale_despawns_ignored.saturating_add(1);
                }
            }
        }
        for &(id, egen) in vehicles {
            if let Some(cur) = self.vehs.get(&id) {
                if egen == 0 || cur.entry.entity_gen == egen {
                    self.vehs.remove(&id);
                    self.despawns_applied = self.despawns_applied.saturating_add(1);
                } else {
                    self.stale_despawns_ignored = self.stale_despawns_ignored.saturating_add(1);
                }
            }
        }
        self.bump_dirty();
    }

    /// Immediately removes an entity retired by an authoritative non-`SCOPE_EXIT` `PopDespawn`
    /// so Mirror IPC never shows a deleted vehicle for even 1 frame ahead of `PopGlobalDespawn`.
    pub fn remove_on_explicit_despawn(&mut self, is_veh: bool, net_id: u16) {
        let removed = if is_veh {
            self.vehs.remove(&net_id).is_some()
        } else {
            self.peds.remove(&net_id).is_some()
        };
        if removed {
            self.despawns_applied = self.despawns_applied.saturating_add(1);
            self.bump_dirty();
        }
    }

    /// Evaluates missing snapshot pages and count/delta drift, returning a rate-limited
    /// `ReliableMsg::PopGlobalSyncReq` whenever packet loss or reconnect requires recovery.
    pub fn poll_sync_req(&mut self, now_ms: u64) -> Option<ReliableMsg> {
        // 0. If connected under Full for > 1 s without receiving any initial global page, request resync.
        if self.sync_epoch == 0 {
            if self
                .connected_since_ms
                .is_some_and(|t| now_ms.saturating_sub(t) >= 1_000)
                && now_ms.saturating_sub(self.last_full_resync_req_ms) >= FULL_RESYNC_REQ_COOLDOWN_MS
            {
                self.last_sync_req_ms = now_ms;
                self.last_full_resync_req_ms = now_ms;
                self.loss_resyncs = self.loss_resyncs.saturating_add(1);
                return Some(ReliableMsg::PopGlobalSyncReq {
                    sync_epoch: 0,
                    snapshot_seq: 0,
                    full_resync: true,
                    missing_ped_pages: Vec::new(),
                    missing_veh_pages: Vec::new(),
                });
            }
            return None;
        }

        // 1. Incomplete paged snapshot: re-request ONLY the missing page indices after brief quiet window.
        if self.snapshot_seq != 0 && !self.snapshot_complete {
            if now_ms.saturating_sub(self.last_page_rx_ms) < MISSING_PAGE_RETRY_MS
                || now_ms.saturating_sub(self.last_sync_req_ms) < SYNC_REQ_COOLDOWN_MS
            {
                return None;
            }
            if self.ped_page_count == 0 || self.veh_page_count == 0 {
                if now_ms.saturating_sub(self.last_full_resync_req_ms) < FULL_RESYNC_REQ_COOLDOWN_MS {
                    return None;
                }
                self.last_sync_req_ms = now_ms;
                self.last_full_resync_req_ms = now_ms;
                self.loss_resyncs = self.loss_resyncs.saturating_add(1);
                return Some(ReliableMsg::PopGlobalSyncReq {
                    sync_epoch: self.sync_epoch,
                    snapshot_seq: self.snapshot_seq,
                    full_resync: true,
                    missing_ped_pages: Vec::new(),
                    missing_veh_pages: Vec::new(),
                });
            }
            let missing_ped_pages: Vec<u16> = (0..self.ped_page_count)
                .filter(|p| !self.ped_pages_received.contains(p))
                .take(MAX_GLOBAL_SYNC_REQ_PAGES)
                .collect();
            let missing_veh_pages: Vec<u16> = (0..self.veh_page_count)
                .filter(|p| !self.veh_pages_received.contains(p))
                .take(MAX_GLOBAL_SYNC_REQ_PAGES)
                .collect();
            if !missing_ped_pages.is_empty() || !missing_veh_pages.is_empty() {
                self.last_sync_req_ms = now_ms;
                self.loss_resyncs = self.loss_resyncs.saturating_add(1);
                return Some(ReliableMsg::PopGlobalSyncReq {
                    sync_epoch: self.sync_epoch,
                    snapshot_seq: self.snapshot_seq,
                    full_resync: false,
                    missing_ped_pages,
                    missing_veh_pages,
                });
            }
            return None;
        }

        // 2. Completed snapshot: detect dropped live-birth pages via unknown deltas or count drift.
        let count_mismatch = self.peds.len() != usize::from(self.server_total_peds)
            || self.vehs.len() != usize::from(self.server_total_vehs);
        if count_mismatch {
            self.mismatch_since_ms.get_or_insert(now_ms);
        } else {
            self.mismatch_since_ms = None;
        }
        let drift_due = self
            .mismatch_since_ms
            .is_some_and(|t| now_ms.saturating_sub(t) >= DRIFT_RESYNC_GRACE_MS);
        let delta_due = self.unknown_delta_seen;
        if (drift_due || delta_due)
            && now_ms.saturating_sub(self.last_full_resync_req_ms) >= FULL_RESYNC_REQ_COOLDOWN_MS
        {
            self.unknown_delta_seen = false;
            self.mismatch_since_ms = None;
            self.last_sync_req_ms = now_ms;
            self.last_full_resync_req_ms = now_ms;
            self.loss_resyncs = self.loss_resyncs.saturating_add(1);
            return Some(ReliableMsg::PopGlobalSyncReq {
                sync_epoch: self.sync_epoch,
                snapshot_seq: self.snapshot_seq,
                full_resync: true,
                missing_ped_pages: Vec::new(),
                missing_veh_pages: Vec::new(),
            });
        }
        None
    }

    /// Computes `[tier0, tier1, tier2, tier3]` entity counts relative to `me_pos` for telemetry.
    pub fn tier_counts(&self, me_pos: Option<[f32; 3]>) -> [u32; 4] {
        let mut counts = [0u32; 4];
        let Some(me) = me_pos else {
            for c in self.peds.values().chain(self.vehs.values()) {
                counts[usize::from(c.tier.min(3))] += 1;
            }
            return counts;
        };
        for c in self.peds.values() {
            let crit = matches!(
                PopPedKind::from_u8(c.entry.kind),
                Some(PopPedKind::MissionHostile | PopPedKind::Police | PopPedKind::Combat)
            );
            let t = classify_global_lod(dist_xy(me, c.entry.pos), c.speed_mps, crit, false).as_u8();
            counts[usize::from(t.min(3))] += 1;
        }
        for c in self.vehs.values() {
            let crit = matches!(
                PopVehKind::from_u8(c.entry.kind),
                Some(PopVehKind::MissionLocked | PopVehKind::Police)
            );
            let t = classify_global_lod(dist_xy(me, c.entry.pos), c.speed_mps, crit, false).as_u8();
            counts[usize::from(t.min(3))] += 1;
        }
        counts
    }

    /// Projects Layer-1 [`GlobalPopCache`] merged with live Tier 0/1 interpolated maps into
    /// Layer-2 `coop-ipc` `RemotePopSnapshot` (`<= MAX_POP_VEHS / <= MAX_POP_PEDS`).
    ///
    /// Guarantees:
    /// 1. **Zero self-mirroring:** entities with `owner_id == local_id` are NEVER projected.
    /// 2. **Anticipatory pre-warm while `Solo`/`Owner`:** foreign entities within
    ///    `GLOBAL_IPC_PREWARM_RANGE_M` (`450 m`, radial or 2 s velocity lead) project into
    ///    `RemotePopSnapshot` so `larp-coop-dll` pre-warms models ahead of overlap with zero
    ///    physical spawns; beyond `450 m`, `0` entities project.
    /// 3. **Instant `0 ms` Mirror projection:** while `Mirror`, merges live interpolated Tier 0/1
    ///    kinematics with `GlobalPopCache` foreign entities within `450 m`, ranked by
    ///    `Mission > Police > Combat > Moving/Occupied > Seated > Parked`, vehicles guaranteed
    ///    ahead of seated occupants, with explicit `deferred_ipc_cap_*` accounting.
    #[allow(clippy::too_many_arguments)]
    pub fn project_to_ipc(
        &mut self,
        local_id: u8,
        me_pos: Option<[f32; 3]>,
        me_vel: [f32; 3],
        is_mirror: bool,
        live_vehs: &HashMap<u16, (PopVehState, u32)>,
        live_peds: &HashMap<u16, (PopPedState, u32)>,
        shared_veh_poses: &HashMap<u32, ([f32; 3], [f32; 3], f32)>,
        now_ms: u64,
    ) -> IpcProjection {
        let lead_anchor = me_pos.map(|m| {
            let spd = me_vel[0].hypot(me_vel[1]);
            if spd.is_finite() && spd >= 4.0 {
                let lead = (spd * 2.0).min(40.0);
                [m[0] + (me_vel[0] / spd) * lead, m[1] + (me_vel[1] / spd) * lead, m[2]]
            } else {
                m
            }
        });
        let eff_dist = |pos: [f32; 3]| -> f32 {
            let Some(m) = me_pos else { return 0.0 };
            let d0 = dist_xy(m, pos);
            let d1 = lead_anchor.map_or(d0, |la| dist_xy(la, pos));
            d0.min(d1)
        };
        let max_global_ipc_range = if is_mirror {
            MIRROR_IPC_HOT_RANGE_M
        } else {
            GLOBAL_IPC_PREWARM_RANGE_M
        };
        let within_ipc_window = |pos: [f32; 3]| -> bool {
            me_pos.is_some() && eff_dist(pos) <= max_global_ipc_range
        };

        // 1. Identify occupied foreign vehicles so they outrank empty parked cars.
        let mut occupied_vehs: HashSet<u16> = HashSet::new();
        for (p, _) in live_peds.values() {
            if p.veh_net_id != 0
                && (p.flags & pop_pflag::PARENT_SHARED_VEH) == 0
                && let Ok(vid) = u16::try_from(p.veh_net_id)
            {
                occupied_vehs.insert(vid);
            }
        }
        for c in self.peds.values() {
            if c.entry.owner_id != local_id
                && c.entry.veh_net_id != 0
                && (c.entry.flags & pop_pflag::PARENT_SHARED_VEH) == 0
                && let Ok(vid) = u16::try_from(c.entry.veh_net_id)
            {
                occupied_vehs.insert(vid);
            }
        }

        // 2. Collect candidate foreign vehicles (deduplicated by `net_id`; live Tier 0/1 wins pose).
        let mut veh_candidates: Vec<(u8, f32, u16, PopVehState, u32)> = Vec::new();
        let mut seen_veh_ids: HashSet<u16> = HashSet::new();

        if is_mirror {
            for (&id, &(v, age_ms)) in live_vehs {
                // Defensive zero-self-mirroring check against global cache owner_id.
                if self.vehs.get(&id).is_some_and(|c| c.entry.owner_id == local_id) {
                    continue;
                }
                seen_veh_ids.insert(id);
                let d = eff_dist(v.pos);
                let band = veh_priority_band(&v, occupied_vehs.contains(&id));
                veh_candidates.push((band, d, id, v, age_ms));
            }
        }
        for (&id, c) in &self.vehs {
            if c.entry.owner_id == local_id || seen_veh_ids.contains(&id) {
                continue;
            }
            if !within_ipc_window(c.entry.pos) {
                continue;
            }
            let v = c.to_pop_veh_state();
            let age_ms = now_ms.saturating_sub(c.last_heard_ms).min(u64::from(u32::MAX - 1)) as u32;
            let d = eff_dist(v.pos);
            let band = veh_priority_band(&v, occupied_vehs.contains(&id));
            seen_veh_ids.insert(id);
            veh_candidates.push((band, d, id, v, age_ms));
        }

        veh_candidates.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let total_veh_cands = veh_candidates.len();
        let deferred_ipc_cap_vehs = total_veh_cands
            .saturating_sub(MAX_POP_VEHS)
            .min(usize::from(u16::MAX)) as u16;
        let projected_vehs: Vec<(u16, PopVehState, u32)> = veh_candidates
            .into_iter()
            .take(MAX_POP_VEHS)
            .map(|(_, _, id, v, age)| (id, v, age))
            .collect();

        let veh_live_poses: HashMap<u16, ([f32; 3], [f32; 3], f32)> = projected_vehs
            .iter()
            .map(|(id, v, _)| (*id, (v.pos, v.vel, v.rot[2])))
            .collect();

        // 3. Collect candidate foreign pedestrians (deduplicated by `net_id`; linked vehicles guaranteed projected).
        let mut ped_candidates: Vec<(u8, f32, u16, PopPedState, u32)> = Vec::new();
        let mut seen_ped_ids: HashSet<u16> = HashSet::new();

        let resolve_ped = |mut p: PopPedState| -> PopPedState {
            if p.flags & pop_pflag::SEATED_COMPACT != 0 && p.veh_net_id != 0 {
                if p.flags & pop_pflag::PARENT_SHARED_VEH != 0 {
                    if let Some(&(vp, vv, vh)) = shared_veh_poses.get(&p.veh_net_id) {
                        p.pos = vp;
                        p.vel = vv;
                        p.heading = vh;
                    }
                } else if let Some(&(vp, vv, vh)) = veh_live_poses.get(&(p.veh_net_id as u16)) {
                    p.pos = vp;
                    p.vel = vv;
                    p.heading = vh;
                }
            }
            p
        };

        if is_mirror {
            for (&id, &(p_raw, age_ms)) in live_peds {
                if self.peds.get(&id).is_some_and(|c| c.entry.owner_id == local_id) {
                    continue;
                }
                seen_ped_ids.insert(id);
                let p = resolve_ped(p_raw);
                let d = eff_dist(p.pos);
                let parent_ok = ped_parent_projected(&p, &veh_live_poses, shared_veh_poses);
                let band = ped_priority_band(&p, parent_ok);
                ped_candidates.push((band, d, id, p, age_ms));
            }
        }
        for (&id, c) in &self.peds {
            if c.entry.owner_id == local_id || seen_ped_ids.contains(&id) {
                continue;
            }
            if !within_ipc_window(c.entry.pos) {
                continue;
            }
            let p = resolve_ped(c.to_pop_ped_state());
            let age_ms = now_ms.saturating_sub(c.last_heard_ms).min(u64::from(u32::MAX - 1)) as u32;
            let d = eff_dist(p.pos);
            let parent_ok = ped_parent_projected(&p, &veh_live_poses, shared_veh_poses);
            let band = ped_priority_band(&p, parent_ok);
            seen_ped_ids.insert(id);
            ped_candidates.push((band, d, id, p, age_ms));
        }

        ped_candidates.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let total_ped_cands = ped_candidates.len();
        let deferred_ipc_cap_peds = total_ped_cands
            .saturating_sub(MAX_POP_PEDS)
            .min(usize::from(u16::MAX)) as u16;
        let projected_peds: Vec<(u16, PopPedState, u32)> = ped_candidates
            .into_iter()
            .take(MAX_POP_PEDS)
            .map(|(_, _, id, p, age)| (id, p, age))
            .collect();

        self.last_ipc_projected_vehs = projected_vehs.len().min(usize::from(u16::MAX)) as u16;
        self.last_ipc_projected_peds = projected_peds.len().min(usize::from(u16::MAX)) as u16;
        self.last_deferred_ipc_cap_vehs = deferred_ipc_cap_vehs;
        self.last_deferred_ipc_cap_peds = deferred_ipc_cap_peds;

        IpcProjection {
            vehs: projected_vehs,
            peds: projected_peds,
            deferred_ipc_cap_vehs,
            deferred_ipc_cap_peds,
        }
    }

    /// Serializes a compact, deterministic JSON snapshot (written atomically to `<ipc>.global.json`).
    pub fn to_sidecar_json(&mut self, local_id: u8, role_mode: &str, me_pos: Option<[f32; 3]>, now_ms: u64) -> String {
        let rx_kbps = self.rx_kbps(now_ms);
        let tiers = self.tier_counts(me_pos);
        let foreign_peds = self.peds.values().filter(|c| c.entry.owner_id != local_id).count();
        let foreign_vehs = self.vehs.values().filter(|c| c.entry.owner_id != local_id).count();
        let mut out = String::with_capacity(512 + (self.peds.len() + self.vehs.len()) * 14);
        out.push_str(&format!(
            "{{\"sync_epoch\":{},\"snapshot_seq\":{},\"snapshot_complete\":{},\"sync_progress_pct\":{},\"local_id\":{},\"role_mode\":\"{}\",\"server_total_peds\":{},\"server_total_vehs\":{},\"cached_peds\":{},\"cached_vehs\":{},\"foreign_peds\":{},\"foreign_vehs\":{},\"ipc_projected_peds\":{},\"ipc_projected_vehs\":{},\"deferred_ipc_cap_peds\":{},\"deferred_ipc_cap_vehs\":{},\"tier_counts\":[{},{},{},{}],\"rx_kbps\":{:.2},\"rx_bytes_total\":{},\"pages_received\":{},\"deltas_applied\":{},\"despawns_applied\":{},\"loss_resyncs\":{},\"stale_despawns_ignored\":{},\"ped_ids\":[",
            self.sync_epoch,
            self.snapshot_seq,
            self.snapshot_complete,
            self.sync_progress_pct(),
            local_id,
            role_mode,
            self.server_total_peds,
            self.server_total_vehs,
            self.peds.len(),
            self.vehs.len(),
            foreign_peds,
            foreign_vehs,
            self.last_ipc_projected_peds,
            self.last_ipc_projected_vehs,
            self.last_deferred_ipc_cap_peds,
            self.last_deferred_ipc_cap_vehs,
            tiers[0],
            tiers[1],
            tiers[2],
            tiers[3],
            rx_kbps,
            self.rx_bytes_total,
            self.pages_received,
            self.deltas_applied,
            self.despawns_applied,
            self.loss_resyncs,
            self.stale_despawns_ignored,
        ));
        for (i, (&id, c)) in self.peds.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!("[{},{},{}]", id, c.entry.entity_gen, c.entry.owner_id));
        }
        out.push_str("],\"veh_ids\":[");
        for (i, (&id, c)) in self.vehs.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!("[{},{},{}]", id, c.entry.entity_gen, c.entry.owner_id));
        }
        out.push_str("]}");
        out
    }
}

fn veh_priority_band(v: &PopVehState, occupied: bool) -> u8 {
    if v.kind == PopVehKind::MissionLocked || (v.flags & vflag::MISSION_LOCKED) != 0 {
        0
    } else if v.kind == PopVehKind::Police || (v.flags & (vflag::POLICE_UNIT | vflag::SIRENS)) != 0 {
        1
    } else if occupied || v.vel[0].hypot(v.vel[1]) >= 0.4 {
        2
    } else {
        3
    }
}

fn ped_parent_projected(
    p: &PopPedState,
    veh_live_poses: &HashMap<u16, ([f32; 3], [f32; 3], f32)>,
    shared_veh_poses: &HashMap<u32, ([f32; 3], [f32; 3], f32)>,
) -> bool {
    if p.veh_net_id == 0 {
        return true;
    }
    if p.flags & pop_pflag::PARENT_SHARED_VEH != 0 {
        shared_veh_poses.contains_key(&p.veh_net_id)
    } else {
        u16::try_from(p.veh_net_id).is_ok_and(|vid| veh_live_poses.contains_key(&vid))
    }
}

fn ped_priority_band(p: &PopPedState, parent_projected: bool) -> u8 {
    if p.kind == PopPedKind::MissionHostile || (p.flags & pop_pflag::MISSION_FRIENDLY) != 0 {
        0
    } else if p.kind == PopPedKind::Police {
        1
    } else if p.kind == PopPedKind::Combat || (p.flags & pop_pflag::COMBAT) != 0 {
        2
    } else if p.veh_net_id != 0 && parent_projected {
        3
    } else if p.veh_net_id == 0 {
        4
    } else {
        // Seated ped whose parent vehicle was capped out of Layer-2 IPC stays below projected vehicles.
        5
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coop_proto::{MAX_GLOBAL_PAGE_ENTRIES, pack_speed_q};

    fn mk_entry(id: u16, egen: u16, owner: u8, kind: u8, x: f32) -> GlobalPopEntry {
        GlobalPopEntry {
            net_id: id,
            entity_gen: egen,
            owner_id: owner,
            kind,
            sub_kind: 0,
            pop_type: 0,
            flags: 0,
            model_hash: 0xbeef_0000 + u64::from(id),
            veh_net_id: 0,
            pos: [x, 0.0, 5.0],
            heading: 0.0,
        }
    }

    /// Pulido: an older datagram (lower packet number, same server run) carrying the previous owner
    /// of the same id and generation must not overwrite a newer owner, whether it is a live-birth
    /// page or a compact delta. Without packet order the cache regresses (S4 test `late_old_identity_page`).
    #[test]
    fn older_packet_cannot_regress_owner_of_the_same_generation() {
        let mut cache = GlobalPopCache::default();
        let old_owner = mk_entry(9, 1, 2, PopVehKind::Ambient as u8, 18.0);
        let new_owner = mk_entry(9, 1, 1, PopVehKind::Ambient as u8, 18.0);
        cache.apply_page_ordered(1, 0, true, 0, 1, 0, 1, &[new_owner], Some((7, 20)), 100);
        cache.apply_page_ordered(1, 0, true, 0, 1, 0, 1, &[old_owner], Some((7, 10)), 110);
        assert_eq!(cache.vehs[&9].entry.owner_id, 1, "older page must not regress the owner");
        let stale = GlobalPopDelta { net_id: 9, entity_gen: 1, owner_id: 2, tier: 1, flags: 0, pos: [1.0, 0.0, 5.0], heading: 0.0, speed_q: 0 };
        cache.apply_delta_ordered(1, true, 0, 1, &[stale], Some((7, 15)), 120);
        assert_eq!(cache.vehs[&9].entry.owner_id, 1, "older delta must not regress the owner");
        assert_eq!(cache.vehs[&9].entry.pos[0], 18.0, "nor its position");
        // A newer packet applies; a new server run always applies; unordered input keeps old behaviour.
        cache.apply_delta_ordered(1, true, 0, 1, &[GlobalPopDelta { owner_id: 3, ..stale }], Some((7, 21)), 130);
        assert_eq!(cache.vehs[&9].entry.owner_id, 3);
        cache.apply_page_ordered(1, 0, true, 0, 1, 0, 1, &[old_owner], Some((8, 1)), 140);
        assert_eq!(cache.vehs[&9].entry.owner_id, 2, "a new server run is newer by definition");
        cache.apply_page(1, 0, true, 0, 1, 0, 1, &[new_owner], 150);
        assert_eq!(cache.vehs[&9].entry.owner_id, 1, "unordered callers keep the previous behaviour");
        assert!(cache.stale_ordered_skips() >= 2);
    }

    #[test]
    fn delayed_snapshot_cannot_resurrect_a_despawned_vehicle_or_rewind_totals() {
        let mut cache = GlobalPopCache::default();
        let car = mk_entry(7, 1, 2, PopVehKind::Ambient as u8, 10.0);
        cache.apply_page(1, 2, true, 0, 1, 0, 1, &[car], 100);
        assert!(cache.vehs.contains_key(&7));
        cache.apply_despawn(1, 0, 0, &[], &[(7, 1)], 110);
        for seq in [2, 1] {
            cache.apply_page(1, seq, true, 0, 1, 0, 1, &[car], 120);
            assert!(cache.vehs.is_empty());
            assert_eq!(cache.server_total_vehs, 0);
        }
    }

    #[test]
    fn unbounded_cache_holds_1640_entities_recovers_missing_pages_and_fences_stale_despawns() {
        let mut cache = GlobalPopCache::default();
        cache.on_connected(1_000);

        // Stream 800 peds (31 pages) and 840 vehicles (33 pages), dropping ped page 5 & veh page 12!
        let all_peds: Vec<GlobalPopEntry> = (1..=800u16)
            .map(|id| mk_entry(id, 2, ((id - 1) % 4 + 1) as u8, PopPedKind::Ambient as u8, f32::from(id) * 5.0))
            .collect();
        let all_vehs: Vec<GlobalPopEntry> = (1..=840u16)
            .map(|id| mk_entry(id, 3, ((id - 1) % 4 + 1) as u8, PopVehKind::Ambient as u8, f32::from(id) * 5.0))
            .collect();
        let ped_chunks: Vec<&[GlobalPopEntry]> = all_peds.chunks(MAX_GLOBAL_PAGE_ENTRIES).collect();
        let veh_chunks: Vec<&[GlobalPopEntry]> = all_vehs.chunks(MAX_GLOBAL_PAGE_ENTRIES).collect();

        for (idx, ch) in ped_chunks.iter().enumerate() {
            if idx == 5 {
                continue; // Simulate UDP packet loss on ped page #5.
            }
            cache.apply_page(1, 1, false, idx as u16, ped_chunks.len() as u16, 800, 840, ch, 1_100);
        }
        for (idx, ch) in veh_chunks.iter().enumerate() {
            if idx == 12 {
                continue; // Simulate UDP packet loss on veh page #12.
            }
            cache.apply_page(1, 1, true, idx as u16, veh_chunks.len() as u16, 800, 840, ch, 1_100);
        }
        assert!(!cache.snapshot_complete());
        assert!(cache.sync_progress_pct() >= 90 && cache.sync_progress_pct() < 100);

        // After 350 ms quiet window, poll_sync_req asks for ONLY ped page 5 & veh page 12!
        let req = cache.poll_sync_req(1_500).expect("must emit PopGlobalSyncReq for dropped pages");
        match req {
            ReliableMsg::PopGlobalSyncReq { full_resync, missing_ped_pages, missing_veh_pages, .. } => {
                assert!(!full_resync);
                assert_eq!(missing_ped_pages, vec![5]);
                assert_eq!(missing_veh_pages, vec![12]);
            }
            other => panic!("unexpected msg: {other:?}"),
        }

        // Retransmitted pages arrive -> 100% parity (800p / 840v, both surpassing 640 / 768 caps!).
        cache.apply_page(1, 1, false, 5, ped_chunks.len() as u16, 800, 840, ped_chunks[5], 1_600);
        cache.apply_page(1, 1, true, 12, veh_chunks.len() as u16, 800, 840, veh_chunks[12], 1_600);
        assert!(cache.snapshot_complete());
        assert_eq!(cache.sync_progress_pct(), 100);
        assert_eq!(cache.ped_count(), 800);
        assert_eq!(cache.veh_count(), 840);
        assert!(cache.poll_sync_req(3_000).is_none());

        // Stale ABA despawn (gen=2 for a vehicle currently at gen=3) MUST be ignored!
        cache.apply_despawn(1, 800, 840, &[], &[(10, 2)], 3_100);
        assert_eq!(cache.veh_count(), 840);
        assert_eq!(cache.stale_despawns_ignored, 1);

        // Matching generation despawn (gen=3) removes it cleanly!
        cache.apply_despawn(1, 800, 839, &[], &[(10, 3)], 3_200);
        assert_eq!(cache.veh_count(), 839);
        assert_eq!(cache.despawns_applied, 1);

        // Delta for an unknown entity (lost live-birth) triggers full_resync after cooldown.
        cache.apply_delta(
            1,
            true,
            800,
            840,
            &[GlobalPopDelta {
                net_id: 999,
                entity_gen: 1,
                owner_id: 2,
                tier: 2,
                flags: 0,
                pos: [500.0, 0.0, 5.0],
                heading: 0.0,
                speed_q: pack_speed_q(12.0),
            }],
            3_300,
        );
        let resync = cache.poll_sync_req(3_400).expect("unknown delta must trigger full resync");
        assert!(matches!(resync, ReliableMsg::PopGlobalSyncReq { full_resync: true, .. }));
    }

    #[test]
    fn layer2_ipc_projection_never_self_mirrors_prewarms_within_450m_and_caps_mirror_with_priority() {
        let mut cache = GlobalPopCache::default();
        cache.on_connected(1_000);

        // Local player is #1 at x=0.
        // Own vehicles (owner=1) at 10..50 m MUST NEVER be projected!
        // Foreign vehicles (owner=2): 2 approaching at 380 m (<= 450 m) + 1 far at 2,000 m (> 450 m).
        let vehs = vec![
            mk_entry(1, 1, 1, PopVehKind::Ambient as u8, 20.0),
            mk_entry(2, 1, 1, PopVehKind::Police as u8, 40.0),
            mk_entry(10, 1, 2, PopVehKind::Ambient as u8, 380.0),
            mk_entry(11, 1, 2, PopVehKind::MissionLocked as u8, 420.0),
            mk_entry(12, 1, 2, PopVehKind::Ambient as u8, 2_000.0),
        ];
        cache.apply_page(1, 1, false, 0, 1, 0, 5, &[], 1_100);
        cache.apply_page(1, 1, true, 0, 1, 0, 5, &vehs, 1_100);
        assert_eq!(cache.veh_count(), 5);

        let empty_v = HashMap::new();
        let empty_p = HashMap::new();
        let empty_sv = HashMap::new();

        // While Solo/Owner at x=0:
        // - Own vehs (#1, #2) excluded (zero self-mirroring!).
        // - Far foreign veh (#12 at 2 km) excluded from IPC (stays in GlobalPopCache!).
        // - Approaching foreign vehs (#10 at 380 m, #11 at 420 m) ARE pre-promoted (Mission #11 first!).
        let proj = cache.project_to_ipc(1, Some([0.0, 0.0, 5.0]), [0.0; 3], false, &empty_v, &empty_p, &empty_sv, 1_200);
        let ids: Vec<u16> = proj.vehs.iter().map(|(id, _, _)| *id).collect();
        assert_eq!(ids, vec![11, 10], "Mission foreign veh #11 outranks ambient #10; own #1/#2 & 2 km #12 excluded");

        // When Solo at x=-1,000 m (all foreign vehs > 450 m away): 0 entities projected into IPC!
        let far_proj = cache.project_to_ipc(1, Some([-1_000.0, 0.0, 5.0]), [0.0; 3], false, &empty_v, &empty_p, &empty_sv, 1_200);
        assert!(far_proj.vehs.is_empty(), "far Solo > 450 m must project 0 entities into IPC");

        // Overflow test (> MAX_POP_VEHS = 768 within 260 m Mirror hot window): strictly caps at 768 and reports exact deferred!
        let mut dense_vehs = Vec::new();
        for id in 100..900u16 {
            let kind = if id == 899 { PopVehKind::MissionLocked as u8 } else { PopVehKind::Ambient as u8 };
            dense_vehs.push(mk_entry(id, 1, 2, kind, 200.0 + f32::from(id % 100)));
        }
        cache.apply_page(1, 0, true, 0, 1, 0, 805, &dense_vehs, 1_300);
        let cap_proj = cache.project_to_ipc(1, Some([200.0, 0.0, 5.0]), [0.0; 3], true, &empty_v, &empty_p, &empty_sv, 1_400);
        assert_eq!(cap_proj.vehs.len(), MAX_POP_VEHS);
        assert_eq!(
            [cap_proj.vehs[0].0, cap_proj.vehs[1].0],
            [899, 11],
            "MissionLocked vehicles must always occupy top IPC slots (nearest first: #899 at 99m, #11 at 220m)"
        );
        assert!(cap_proj.deferred_ipc_cap_vehs > 0, "must explicitly account for IPC cap deferrals");
    }
}
