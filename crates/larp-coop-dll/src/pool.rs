//! Phase 4 Entity Object Pool, anti-crash spawn/destroy pacing, progressive
//! local density suppression, allocator safety watermarks, and frame-smooth
//! game-side traffic vehicle & pedestrian steering helpers (pure Rust,
//! unit-tested on both Linux and Windows).

use std::collections::{HashMap, VecDeque};

use coop_ipc::{POOL_PCT_UNKNOWN, ZoneControlState};
use coop_proto::{VehicleKind, vflag};

use crate::native::Entity;
use crate::shield::RateGate;
use crate::vehicle::{self, RotationPlan};
use crate::walk::{self, Vec3};

/// Maximum dormant peds kept in the recycle pool (0-allocation reuse).
pub const MAX_DORMANT_PEDS: usize = 32;
/// Maximum dormant vehicles kept in the recycle pool (0-allocation reuse).
pub const MAX_DORMANT_VEHS: usize = 8;
/// Maximum time a dormant pooled entity stays parked before eviction (ms).
pub const DORMANT_TTL_MS: f64 = 45_000.0;
/// Minimum interval between cache-miss ped spawns (ms).
pub const POP_PED_SPAWN_MIN_MS: f64 = 250.0;
/// Minimum interval between cache-miss vehicle spawns (ms).
pub const POP_VEH_SPAWN_MIN_MS: f64 = 350.0;
/// Minimum interval between true `Destroy` calls (ms).
pub const POP_DESTROY_MIN_MS: f64 = 250.0;
/// Hard ceiling (%) above which new Phase 4 spawns pause immediately.
pub const POP_WATERMARK_HALT_PCT: u8 = 75;
/// Ceiling (%) above which oldest dormant entries start evicting early.
pub const POP_EVICT_EARLY_PCT: u8 = 65;

/// One dormant pooled entity parked hidden/frozen off-screen awaiting reuse.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DormantEntity {
    pub record: usize,
    pub id: Entity,
    pub model_hash: u64,
    pub kind_code: u8,
    pub is_vehicle: bool,
    pub parked_at_ms: f64,
}

/// Live pool and streaming-allocator health snapshot fed to the pool gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HealthGate {
    pub ped_pool_pct: u8,
    pub veh_pool_pct: u8,
    pub alloc_frag_pct: u8,
    pub alloc_list_ok: bool,
}

impl Default for HealthGate {
    fn default() -> HealthGate {
        HealthGate {
            ped_pool_pct: POOL_PCT_UNKNOWN,
            veh_pool_pct: POOL_PCT_UNKNOWN,
            alloc_frag_pct: POOL_PCT_UNKNOWN,
            alloc_list_ok: true,
        }
    }
}

impl HealthGate {
    fn known_at_least(pct: u8, threshold: u8) -> bool {
        pct != POOL_PCT_UNKNOWN && pct >= threshold
    }

    /// Returns `true` when new cache-miss Phase 4 spawns are allowed.
    pub fn allows_new_spawn(self) -> bool {
        self.alloc_list_ok
            && !Self::known_at_least(self.ped_pool_pct, POP_WATERMARK_HALT_PCT)
            && !Self::known_at_least(self.veh_pool_pct, POP_WATERMARK_HALT_PCT)
            && !Self::known_at_least(self.alloc_frag_pct, POP_WATERMARK_HALT_PCT)
    }

    /// Returns `true` when dormant bins should start trimming early to relieve pressure.
    pub fn should_evict_early(self) -> bool {
        !self.alloc_list_ok
            || Self::known_at_least(self.ped_pool_pct, POP_EVICT_EARLY_PCT)
            || Self::known_at_least(self.veh_pool_pct, POP_EVICT_EARLY_PCT)
            || Self::known_at_least(self.alloc_frag_pct, POP_EVICT_EARLY_PCT)
    }
}

/// Safe sky holding anchor away from players (`PARK_Z = 1800 m` above ground/sea level).
/// Never parks entities at negative Z, avoiding water drowning and void kill planes near sea level.
pub fn holding_anchor(local_pos: Vec3) -> Vec3 {
    [local_pos[0], local_pos[1], local_pos[2].max(0.0) + 1800.0]
}

/// Progressive local ambient ped/vehicle density multiplier for non-owners in a shared cell.
///
/// - Solo or Cell Owner (or feature disabled): `1.0` (100% native world).
/// - Non-owner with `0` live mirrors: `1.0` (world never goes eerily empty during ramp-in).
/// - Non-owner with `1..=2` live mirrors: `0.25`.
/// - Non-owner with `>= 3` live mirrors: `0.0`.
pub fn ambient_density_multiplier(open_world_on: bool, solo: bool, is_owner: bool, live_mirrors: usize) -> f32 {
    if !open_world_on || solo || is_owner {
        return 1.0;
    }
    match live_mirrors {
        0 => 1.0,
        1..=2 => 0.25,
        _ => 0.0,
    }
}

/// Whether this client must generate no autonomous ambient population at all
/// (road traffic, parked cars, random boats, pedestrians) and sweep away what
/// the title already made around the player:
///
/// - Disconnected: never (the normal single-player world).
/// - Connected with the open world off (`PopProfile::Off`): on every client, so
///   only player-registered / shared vehicles exist and nothing differs between
///   two screens.
/// - Connected, open world on, alone in the cell (`solo`): never.
/// - Connected, open world on, shared cell: the cell owner keeps the title's
///   traffic (and publishes it); every other client shows only the owner's
///   mirrored entities, from the very first frame (no gentle ramp from `1.0`).
pub fn should_suppress_local_ambient(server_connected: bool, open_world_on: bool, solo: bool, is_owner: bool) -> bool {
    server_connected && (!open_world_on || (!solo && !is_owner))
}

/// Minimum continuous duration (ms) a connected ambient suppression state flip
/// (`true <-> false`) must persist before toggling `DisableAmbientRoadPopulation` /
/// `EnableAmbientRoadPopulation`, absorbing rapid `128 m` cell-seam crossings and brief
/// menu/cutscene blips without thrashing the ambient sweeper. Disconnects always restore immediately.
pub const AMBIENT_TRANSITION_HOLD_MS: f64 = 3_500.0;

/// Hysteresis gate for Phase 4 local ambient road/ped population suppression.
#[derive(Debug, Clone, Copy, Default)]
pub struct AmbientSuppressionGate {
    initialized: bool,
    active: bool,
    pending_since_ms: Option<f64>,
}

impl AmbientSuppressionGate {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Evaluates the suppression state for this tick (asymmetric hysteresis):
    ///
    /// - When `!server_connected`, resets immediately and returns `false` (instant native restore).
    /// - Entering suppression (`want_suppress == true`, e.g. Mirror in a shared cell) applies
    ///   IMMEDIATELY (0 ms delay) so no extra un-synced local cars/peds can spawn on Mirror.
    /// - Leaving suppression (`true -> false`) must hold continuously for
    ///   [`AMBIENT_TRANSITION_HOLD_MS`] so rapid cell-seam crossings never flash ambient traffic.
    pub fn step(&mut self, server_connected: bool, want_suppress: bool, now_ms: f64) -> bool {
        self.step_with_release(server_connected, want_suppress, false, now_ms)
    }

    /// Like [`Self::step`], but when `immediate_release` is `true` while `!want_suppress`
    /// (for example a same-cell `Mirror -> Owner` ownership promotion where the server's
    /// dwell already committed the handoff and local mirrors were released immediately),
    /// restores local ambient population on the same tick instead of holding a 3.5 s
    /// ghost-town window.
    pub fn step_with_release(
        &mut self,
        server_connected: bool,
        want_suppress: bool,
        immediate_release: bool,
        now_ms: f64,
    ) -> bool {
        if !server_connected {
            self.reset();
            return false;
        }
        if !self.initialized || want_suppress {
            self.initialized = true;
            self.active = want_suppress;
            self.pending_since_ms = None;
            return self.active;
        }
        if !self.active || immediate_release {
            self.active = false;
            self.pending_since_ms = None;
            return false;
        }
        match self.pending_since_ms {
            None => {
                self.pending_since_ms = Some(now_ms);
            }
            Some(since) if now_ms - since >= AMBIENT_TRANSITION_HOLD_MS => {
                self.active = false;
                self.pending_since_ms = None;
            }
            Some(_) => {}
        }
        self.active
    }
}

/// Returns `true` when the client was promoted from Mirror (`!is_owner`) to Cell Owner
/// (`is_owner`) inside the **exact same shared cell** (not a `128 m` cell-seam crossing).
///
/// In this transition the server already enforced ownership dwell and the DLL tears down
/// mirrored entities and restores native police immediately, so local ambient density
/// should also restore immediately instead of sitting at `0.0` for `3.5 s`.
pub fn is_same_cell_owner_promotion(prev: ZoneControlState, cur: ZoneControlState, open_world_on: bool) -> bool {
    open_world_on
        && prev.owner_id != 0
        && prev.profile != 0
        && prev.solo == 0
        && prev.is_owner == 0
        && cur.owner_id != 0
        && cur.profile != 0
        && cur.solo == 0
        && cur.is_owner != 0
        && prev.cell_x == cur.cell_x
        && prev.cell_y == cur.cell_y
}

/// Whether the ambient sweeper is allowed to run on this tick.
///
/// Even while [`AmbientSuppressionGate`] holds road suppression across a cross-cell
/// seam dwell (`suppress_active == true`), active entity sweeping must stop immediately
/// once `!want_suppress` (Owner / Solo) so the sweeper never destroys the Owner's own
/// world or newly restored native police.
pub fn should_run_ambient_sweep(suppress_active: bool, want_suppress: bool, in_cutscene: bool) -> bool {
    suppress_active && want_suppress && !in_cutscene
}

/// Pre-check result from the engine's verified destroy-component metadata before
/// marking an entity as mission-owned or enqueuing a deferred destroy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestroyReadiness {
    /// Destroy route valid, destroy component present, and pending-destroy bit clear.
    Ready,
    /// Pending-destroy flag (`VEH_DESTROY_FLAG_OFF & 0x1` or `PED_DESTROY_FLAG_OFF & 0x3`)
    /// is already set by the engine: do not re-mark or re-enqueue.
    AlreadyPending,
    /// Unreadable record, unsupported destroy route, missing site, or null destroy component:
    /// never pin with `SetEntityAsMissionEntity`.
    NotDestroyable,
}

/// Concrete outcome returned by a guarded destroy call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestroyOutcome {
    /// Freshly enqueued into the engine's deferred-destroy queue.
    Queued,
    /// Skipped because the engine already marked the entity pending destruction.
    AlreadyPending,
    /// Skipped because the entity cannot be destroyed through this path.
    NotDestroyable,
}

/// Unique live pool key `(record_ptr, entity_number)` verified by `rt::destroy`.
/// Changes automatically if a pool slot is freed and reused by another entity.
pub type SweepEntityKey = (usize, u32);

/// Maximum entries held per pool kind in [`AmbientSweepTracker`] (bounded above pool caps).
pub const SWEEP_TRACKER_CAP: usize = 2048;

/// Why an entity is currently suppressed from redundant sweep attempts while it remains
/// continuously alive in the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepTrackKind {
    Queued,
    AlreadyPending,
    NotDestroyable,
}

/// Near-field distance cutoff (m) used by sweeper diagnostics to separate
/// camera-visible sweeps from outer-ring sweeps (`<= 60 m` vs `60..280 m`).
pub const SWEEP_NEAR_BAND_M: f32 = 60.0;

/// Single-pass sweeper outcome counters distinguishing genuine queued removals from
/// pending, unremovable, and deduplicated redundant skips, plus entity/distance/pop_type splits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepPassCounts {
    /// Destroy-eligible candidates for which a fresh `SetEntityAsMissionEntity` + destroy ran.
    pub attempted: u32,
    /// Freshly enqueued into the engine's deferred-destroy queue (`DestroyOutcome::Queued`).
    pub queued: u32,
    /// Subset of `queued` that were vehicles.
    pub vehs_queued: u32,
    /// Subset of `queued` that were peds (occupants + on-foot).
    pub peds_queued: u32,
    /// Subset of `queued` identified as law-enforcement / siren police units.
    pub police_queued: u32,
    /// Subset of `queued` inside [`SWEEP_NEAR_BAND_M`] (`<= 60 m`).
    pub near_queued: u32,
    /// Subset of `queued` outside [`SWEEP_NEAR_BAND_M`] (`> 60 m`).
    pub far_queued: u32,
    /// Non-mirrored law-enforcement entities observed outside ambient `pop_type 1..=6` (diagnostic only, never swept).
    pub unqualified_police_seen: u32,
    /// Population-type (`0..=9`) histogram of freshly queued removals.
    pub pop_type_hist: [u32; 10],
    /// Skipped before marking because the engine's pending-destroy bit was already set.
    pub already_pending: u32,
    /// Skipped before marking because the entity is not destroyable through `rt::destroy`.
    pub not_destroyable: u32,
    /// Skipped immediately in the pool scan because the live `(record, entity_num)` was
    /// already handled on an earlier pass and has not left the pool yet.
    pub redundant_skipped: u32,
}

impl SweepPassCounts {
    /// Records one freshly queued removal with its entity class, distance band, and `pop_type`.
    pub fn record_queued(&mut self, is_vehicle: bool, is_police: bool, dist_m: f32, pop_type: u32) {
        self.queued = self.queued.saturating_add(1);
        if is_vehicle {
            self.vehs_queued = self.vehs_queued.saturating_add(1);
        } else {
            self.peds_queued = self.peds_queued.saturating_add(1);
        }
        if is_police {
            self.police_queued = self.police_queued.saturating_add(1);
        }
        if dist_m <= SWEEP_NEAR_BAND_M {
            self.near_queued = self.near_queued.saturating_add(1);
        } else {
            self.far_queued = self.far_queued.saturating_add(1);
        }
        let bucket = (pop_type as usize).min(self.pop_type_hist.len() - 1);
        self.pop_type_hist[bucket] = self.pop_type_hist[bucket].saturating_add(1);
    }
}

/// Cumulative sweeper counters (used both per Mirror window and session-wide) separating
/// real queued removals by class, distance band, and population type from skipped entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepTotals {
    pub attempted: u32,
    pub queued: u32,
    pub vehs_queued: u32,
    pub peds_queued: u32,
    pub police_queued: u32,
    pub near_queued: u32,
    pub far_queued: u32,
    pub unqualified_police_seen: u32,
    pub pop_type_hist: [u32; 10],
    pub already_pending: u32,
    pub not_destroyable: u32,
    pub redundant_skipped: u32,
}

impl SweepTotals {
    /// Accumulates one sweep pass and returns `true` when a milestone log line should emit
    /// (first queued removal or each 100-entity boundary on queued removals).
    pub fn record_pass(&mut self, pass: SweepPassCounts) -> bool {
        let before_queued = self.queued;
        self.attempted = self.attempted.saturating_add(pass.attempted);
        self.queued = self.queued.saturating_add(pass.queued);
        self.vehs_queued = self.vehs_queued.saturating_add(pass.vehs_queued);
        self.peds_queued = self.peds_queued.saturating_add(pass.peds_queued);
        self.police_queued = self.police_queued.saturating_add(pass.police_queued);
        self.near_queued = self.near_queued.saturating_add(pass.near_queued);
        self.far_queued = self.far_queued.saturating_add(pass.far_queued);
        self.unqualified_police_seen = self.unqualified_police_seen.saturating_add(pass.unqualified_police_seen);
        for (dst, src) in self.pop_type_hist.iter_mut().zip(pass.pop_type_hist) {
            *dst = dst.saturating_add(src);
        }
        self.already_pending = self.already_pending.saturating_add(pass.already_pending);
        self.not_destroyable = self.not_destroyable.saturating_add(pass.not_destroyable);
        self.redundant_skipped = self.redundant_skipped.saturating_add(pass.redundant_skipped);
        pass.queued > 0 && (before_queued == 0 || before_queued / 100 != self.queued / 100)
    }

    /// Formats a compact population-type breakdown listing only non-zero buckets (`p1=.. p6=..`).
    pub fn format_pop_types(&self) -> String {
        let mut parts = Vec::new();
        for (pt, &n) in self.pop_type_hist.iter().enumerate() {
            if n > 0 {
                parts.push(format!("p{pt}={n}"));
            }
        }
        if parts.is_empty() {
            "none".to_string()
        } else {
            parts.join(",")
        }
    }
}

/// Cooldown window (ms) during which a previously destroyed live entity key or script handle
/// cannot be submitted to the engine's deferred-destroy queue a second time.
pub const DELETE_COOLDOWN_MS: f64 = 10_000.0;
/// Maximum entries retained in [`DeleteLedger`] (bounded memory).
pub const DELETE_LEDGER_CAP: usize = 1024;

/// Pure handle-lifecycle guard preventing double-destroy calls on the same live
/// `(record_ptr, entity_num)` or script `Entity` handle within [`DELETE_COOLDOWN_MS`].
#[derive(Debug, Default)]
pub struct DeleteLedger {
    by_key: HashMap<SweepEntityKey, f64>,
    by_handle: HashMap<Entity, f64>,
    suppressed_duplicates: u32,
    stale_record_skips: u32,
}

impl DeleteLedger {
    pub fn clear(&mut self) {
        self.by_key.clear();
        self.by_handle.clear();
    }

    pub fn suppressed_duplicates(&self) -> u32 {
        self.suppressed_duplicates
    }

    pub fn stale_record_skips(&self) -> u32 {
        self.stale_record_skips
    }

    pub fn active_entries(&self) -> usize {
        self.by_key.len().max(self.by_handle.len())
    }

    /// Records a teardown skip because a cached record pointer no longer matched its live entity.
    pub fn record_stale_skip(&mut self) {
        self.stale_record_skips = self.stale_record_skips.saturating_add(1);
    }

    fn prune(&mut self, now_ms: f64) {
        self.by_key.retain(|_, &mut at| now_ms >= at && now_ms - at < DELETE_COOLDOWN_MS);
        self.by_handle.retain(|_, &mut at| now_ms >= at && now_ms - at < DELETE_COOLDOWN_MS);
    }

    /// Claims one destroy attempt for `(key, handle)` at `now_ms`.
    /// Returns `false` (and increments `suppressed_duplicates`) if either key or handle
    /// was already claimed within [`DELETE_COOLDOWN_MS`].
    pub fn try_claim(&mut self, key: Option<SweepEntityKey>, handle: Option<Entity>, now_ms: f64) -> bool {
        if self.by_key.len() >= DELETE_LEDGER_CAP || self.by_handle.len() >= DELETE_LEDGER_CAP {
            self.prune(now_ms);
        }
        let key_dup = key.is_some_and(|k| {
            self.by_key
                .get(&k)
                .is_some_and(|&at| now_ms >= at && now_ms - at < DELETE_COOLDOWN_MS)
        });
        let handle_dup = handle.filter(|&h| h != [0, 0]).is_some_and(|h| {
            self.by_handle
                .get(&h)
                .is_some_and(|&at| now_ms >= at && now_ms - at < DELETE_COOLDOWN_MS)
        });
        if key_dup || handle_dup {
            self.suppressed_duplicates = self.suppressed_duplicates.saturating_add(1);
            return false;
        }
        if let Some(k) = key {
            if self.by_key.len() >= DELETE_LEDGER_CAP {
                self.by_key.clear();
            }
            self.by_key.insert(k, now_ms);
        }
        if let Some(h) = handle.filter(|&h| h != [0, 0]) {
            if self.by_handle.len() >= DELETE_LEDGER_CAP {
                self.by_handle.clear();
            }
            self.by_handle.insert(h, now_ms);
        }
        true
    }
}

#[derive(Debug, Clone, Copy)]
struct TrackedSweepEntry {
    kind: SweepTrackKind,
    seen_this_pass: bool,
}

/// Presence-pruned deduplication tracker for `sweep_ambient` (zero speculative timers).
///
/// Once a live `(record, entity_num)` has been enqueued for destruction, observed already
/// pending destruction, or found not destroyable, subsequent passes skip it in O(1) before
/// allocating script handles or re-marking `SetEntityAsMissionEntity`. Entries are evicted
/// automatically as soon as the entity disappears from its scanned pool or when suppression
/// turns off.
#[derive(Debug, Default)]
pub struct AmbientSweepTracker {
    vehs: HashMap<SweepEntityKey, TrackedSweepEntry>,
    peds: HashMap<SweepEntityKey, TrackedSweepEntry>,
}

impl AmbientSweepTracker {
    pub fn reset(&mut self) {
        self.vehs.clear();
        self.peds.clear();
    }

    pub fn tracked_veh_count(&self) -> usize {
        self.vehs.len()
    }

    pub fn tracked_ped_count(&self) -> usize {
        self.peds.len()
    }

    /// Starts a new sweep pass by clearing per-pass presence markers.
    pub fn begin_pass(&mut self) {
        for e in self.vehs.values_mut() {
            e.seen_this_pass = false;
        }
        for e in self.peds.values_mut() {
            e.seen_this_pass = false;
        }
    }

    /// If `key` is already tracked in the vehicle table, marks it still present this pass
    /// and returns its [`SweepTrackKind`] so the caller skips redundant FFI work.
    pub fn observe_tracked_veh(&mut self, key: SweepEntityKey) -> Option<SweepTrackKind> {
        let entry = self.vehs.get_mut(&key)?;
        entry.seen_this_pass = true;
        Some(entry.kind)
    }

    /// If `key` is already tracked in the ped table, marks it still present this pass
    /// and returns its [`SweepTrackKind`] so the caller skips redundant FFI work.
    pub fn observe_tracked_ped(&mut self, key: SweepEntityKey) -> Option<SweepTrackKind> {
        let entry = self.peds.get_mut(&key)?;
        entry.seen_this_pass = true;
        Some(entry.kind)
    }

    /// Records a vehicle handle after queueing or skipping it during this pass.
    pub fn track_veh(&mut self, key: SweepEntityKey, kind: SweepTrackKind) {
        if self.vehs.len() < SWEEP_TRACKER_CAP || self.vehs.contains_key(&key) {
            self.vehs.insert(key, TrackedSweepEntry { kind, seen_this_pass: true });
        }
    }

    /// Records a ped handle after queueing or skipping it during this pass.
    pub fn track_ped(&mut self, key: SweepEntityKey, kind: SweepTrackKind) {
        if self.peds.len() < SWEEP_TRACKER_CAP || self.peds.contains_key(&key) {
            self.peds.insert(key, TrackedSweepEntry { kind, seen_this_pass: true });
        }
    }

    /// Prunes entries that are no longer present in whichever pools were actually scanned
    /// this pass (`scanned_peds` may be `false` when vehicles saturated the pass budget).
    pub fn finish_pass(&mut self, scanned_vehs: bool, scanned_peds: bool) {
        if scanned_vehs {
            self.vehs.retain(|_, e| e.seen_this_pass);
        }
        if scanned_peds {
            self.peds.retain(|_, e| e.seen_this_pass);
        }
    }
}

/// Pure eligibility policy for sweeping an ambient vehicle candidate.
///
/// Protects non-ambient (`pop_type == 7` permanent, `8` mission/script, `9` replay) and
/// active-mission entities. A cancelled async `VehicleAsk` (`is_orphan_ask`) may only reap
/// an **empty** `pop_type == 8` shell outside story missions — it never bypasses `in_mission`,
/// `pop_type == 7` permanent story vehicles, or occupied vehicles.
pub fn can_sweep_ambient_vehicle(
    pop_type: u32,
    in_mission: bool,
    is_mission_entity: bool,
    is_orphan_ask: bool,
    has_any_occupant: bool,
) -> bool {
    if in_mission && is_mission_entity {
        return false;
    }
    if is_ambient_population(pop_type) {
        return true;
    }
    // `rt::ask_vehicle` spawns unoccupied script vehicles (`pop_type == 8`): only an empty
    // non-mission `pop_type == 8` shell near a cancelled ask may be reaped as an orphan.
    is_orphan_ask && !in_mission && pop_type == 8 && !has_any_occupant
}

/// Pure eligibility policy for sweeping a vehicle occupant alongside an ambient vehicle.
///
/// Never bypassed by `is_orphan_ask`: protects players, protected peds (local player,
/// remote stand-ins, parked/companion protagonists, mirrored/owner-published peds),
/// permanent/mission/script peds (`pop_type >= 7`), and mission entities during a mission.
pub fn can_sweep_ambient_occupant(
    protected_ped: bool,
    is_player: bool,
    pop_type: u32,
    in_mission: bool,
    is_mission_entity: bool,
) -> bool {
    !protected_ped && !is_player && is_ambient_population(pop_type) && !(in_mission && is_mission_entity)
}

/// Pure eligibility policy for sweeping an on-foot ambient ped candidate.
pub fn can_sweep_ambient_ped(
    protected_ped: bool,
    is_player: bool,
    pop_type: u32,
    in_mission: bool,
    is_mission_entity: bool,
    in_vehicle: bool,
) -> bool {
    !protected_ped && !is_player && !in_vehicle && is_ambient_population(pop_type) && !(in_mission && is_mission_entity)
}

/// Species-aware ambient ped sweep policy (legacy default when remote animal sync is inactive):
/// preserves non-human wildlife (`!is_human`) on Mirror so local animals are never deleted when
/// the Owner is not replicating wildlife.
pub fn can_sweep_ambient_ped_with_species(
    protected_ped: bool,
    is_player: bool,
    is_human: bool,
    pop_type: u32,
    in_mission: bool,
    is_mission_entity: bool,
    in_vehicle: bool,
) -> bool {
    can_sweep_ambient_ped_for_mode(
        protected_ped,
        is_player,
        is_human,
        pop_type,
        in_mission,
        is_mission_entity,
        in_vehicle,
        false,
    )
}

/// Species- and animal-sync-aware ambient ped sweep policy:
/// - Human ambient peds follow [`can_sweep_ambient_ped`].
/// - Non-human wildlife (`!is_human`) is **spared** whenever `synced_animals_active == false`
///   (preserving local wildlife when Owner sends 0 animals or `LARP_COOP_SYNC_ANIMALS=0`).
/// - When `synced_animals_active == true` (Owner is actively syncing verified animals to Mirror),
///   unowned local ambient wildlife may be swept cleanly to prevent duplicates while strictly
///   protecting bound mirrored animals (`protected_ped`), mission animals, and permanent creatures.
#[allow(clippy::too_many_arguments)]
pub fn can_sweep_ambient_ped_for_mode(
    protected_ped: bool,
    is_player: bool,
    is_human: bool,
    pop_type: u32,
    in_mission: bool,
    is_mission_entity: bool,
    in_vehicle: bool,
    synced_animals_active: bool,
) -> bool {
    if !is_human && !synced_animals_active {
        return false;
    }
    can_sweep_ambient_ped(protected_ped, is_player, pop_type, in_mission, is_mission_entity, in_vehicle)
}

/// Population types the title gives its own random ambient peds and vehicles.
///
/// Verified against build `1.0.2.1` (`GET_ENTITY_POPULATION_TYPE` -> `DAT_146536c64`
/// skips `2`, mapping raw nibbles `1..=8` to `[1, 3, 4, 5, 6, 7, 8, 9]`):
/// `1..=6` are random/ambient (`6` = `POPTYPE_RANDOM_AMBIENT`), `7` is permanent
/// (story characters), `8` is mission/script-created, and `9` is replay.
pub const AMBIENT_POPULATION_TYPES: std::ops::RangeInclusive<u32> = 1..=6;

/// Whether `pop_type` (`GET_ENTITY_POPULATION_TYPE`) is the title's own random
/// ambient population: the only entities the ambient sweeper may ever remove
/// (never story characters, mission props or script-created entities).
pub fn is_ambient_population(pop_type: u32) -> bool {
    AMBIENT_POPULATION_TYPES.contains(&pop_type)
}

/// The ambient sweeper runs at most this often (ms) while suppression holds.
pub const AMBIENT_SWEEP_EVERY_MS: f64 = 150.0;
/// Radius (m) around the local player the ambient sweeper clears.
pub const AMBIENT_SWEEP_RANGE_M: f32 = 280.0;
/// The most entities (occupants included) one sweep pass removes (nearest-first).
pub const AMBIENT_SWEEP_MAX_PER_PASS: usize = 24;
/// A vehicle within this distance (m) of a pending vehicle request of its model
/// is never swept (it may be the answer to that request, not yet adopted).
pub const AMBIENT_SWEEP_ASK_GUARD_M: f32 = 15.0;

/// Interval (ms) between Owner-side surplus ambient sweeps inside a shared cell.
pub const OWNER_SURPLUS_SWEEP_EVERY_MS: f64 = 500.0;
/// Maximum surplus ambient vehicles retired per Owner sweep pass (never sweeps on-foot peds).
pub const OWNER_SURPLUS_MAX_PER_PASS: usize = 4;
/// Minimum distance (m) from any player anchor before a surplus vehicle may be retired
/// on Owner so cars never visibly vanish right beside a player.
pub const OWNER_SURPLUS_MIN_DIST_M: f32 = 35.0;

/// Per-frame native ambient vehicle density multiplier applied on the Cell Owner inside
/// a shared cell so the title throttles extra cars once the synced `PopProfile` budget
/// is met, keeping Owner and Mirror cleanly aligned.
pub fn owner_density_multiplier(active_count: usize, cap: usize) -> f32 {
    if cap == 0 || active_count >= cap {
        0.0
    } else if active_count.saturating_mul(4) >= cap.saturating_mul(3) {
        0.35
    } else {
        0.65
    }
}

/// Per-frame native pedestrian density multiplier on the Cell Owner, keyed ONLY on
/// walking on-foot pedestrians (not car drivers!) so vehicle traffic can never starve
/// sidewalks into a ghost town.
pub fn owner_ped_density_multiplier(foot_peds: usize, foot_quota: usize) -> f32 {
    if foot_quota == 0 {
        return 0.0;
    }
    if foot_peds < foot_quota {
        0.90
    } else if foot_peds < foot_quota.saturating_mul(2) {
        0.50
    } else {
        0.20
    }
}

/// Pool-pressure-aware wrapper over [`owner_ped_density_multiplier`] reusing the existing
/// verified watermarks ([`POP_EVICT_EARLY_PCT`] `65%` and [`POP_WATERMARK_HALT_PCT`] `75%`):
///
/// - `ped_pool_pct == POOL_PCT_UNKNOWN` or `< 65%`: unchanged [`owner_ped_density_multiplier`].
/// - `65%..75%`: capped at `0.20` to ease pressure early without emptying sidewalks.
/// - `>= 75%`: `0.0` so Owner stops feeding the engine's `600`-ped ceiling in dense areas.
pub fn owner_ped_density_with_pressure(foot_peds: usize, foot_quota: usize, ped_pool_pct: u8) -> f32 {
    let base = owner_ped_density_multiplier(foot_peds, foot_quota);
    if ped_pool_pct == POOL_PCT_UNKNOWN {
        return base;
    }
    if ped_pool_pct >= POP_WATERMARK_HALT_PCT {
        0.0
    } else if ped_pool_pct >= POP_EVICT_EARLY_PCT {
        base.min(0.20)
    } else {
        base
    }
}

/// Number of pedestrian sync slots strictly reserved for on-foot sidewalk pedestrians
/// (at least half of `ped_limit`, minimum 4 when `ped_limit >= 6`) so car drivers never
/// crowd walking NPCs out of the shared world.
pub fn reserved_foot_ped_quota(ped_limit: usize) -> usize {
    if ped_limit == 0 {
        0
    } else if ped_limit < 6 {
        (ped_limit / 2).max(1)
    } else {
        (ped_limit / 2).max(4)
    }
}

/// Whether an Owner-side surplus ambient sweep pass is due.
pub fn owner_surplus_sweep_due(last_ms: f64, now: f64) -> bool {
    now - last_ms >= OWNER_SURPLUS_SWEEP_EVERY_MS
}

/// Whether an ambient sweep pass runs now (`last_ms` is `f64::MIN` for the
/// immediate first pass on the first suppressed frame).
pub fn ambient_sweep_due(last_ms: f64, now: f64) -> bool {
    now - last_ms >= AMBIENT_SWEEP_EVERY_MS
}

/// Whether local random police spawns & dispatch should be suppressed on this client.
///
/// Unconditionally `true` on a Mirror (non-owner) in a shared cell whenever open world
/// and police AI are enabled (never waits for `police_mirrors_live > 0`, eliminating
/// local duplicate cop waves and rapid ON/OFF thrashing). Always `false` when solo,
/// cell owner, disconnected, or feature disabled.
pub fn should_suppress_local_cops(
    open_world_on: bool,
    police_ai_on: bool,
    solo: bool,
    is_owner: bool,
    _police_mirrors_live: usize,
) -> bool {
    open_world_on && police_ai_on && !solo && !is_owner
}

/// Periodic re-assertion interval (ms) for Mirror-side local cop suppression so
/// `RaisePlayerWantedLevel` or ridden-script thread rotations cannot silently re-enable
/// local law dispatch while mirroring the cell owner's police.
pub const COP_SUPPRESS_REASSERT_MS: f64 = 1_000.0;

/// Returns `true` when Mirror-side local cop suppression (`SetCreateRandomCops(false)` +
/// `EnableDispatchLaw2(me, false)`) should be re-asserted while already active.
pub fn should_reassert_cop_suppression(
    suppressed: bool,
    cur_script: Option<u32>,
    last_script: Option<u32>,
    wanted_level: u8,
    last_wanted_level: u8,
    last_assert_ms: f64,
    now_ms: f64,
) -> bool {
    if !suppressed {
        return false;
    }
    wanted_level != last_wanted_level
        || (cur_script.is_some() && cur_script != last_script)
        || (now_ms >= last_assert_ms && now_ms - last_assert_ms >= COP_SUPPRESS_REASSERT_MS)
}

/// Cadence (ms) for publishing nearby unbound street vehicles to `LocalPopSnapshot.vehs` (`4 Hz`)
/// when solo, non-owner, or Phase 4 open-world mirroring is off.
pub const NEARBY_UNBOUND_VEH_SCAN_MS: f64 = 250.0;
/// Search radius (m) around `local_pos` and all `protected_peds` (including Bot stand-ins)
/// for nearby unbound street vehicles.
pub const NEARBY_UNBOUND_VEH_RANGE_M: f32 = 80.0;

/// Minimum distance (m) from `pos` to any anchor point (`local_pos` or stand-in peds).
pub fn min_anchor_distance(pos: Vec3, anchors: &[Vec3]) -> Option<f32> {
    anchors.iter().map(|&a| walk::far(pos, a)).min_by(f32::total_cmp)
}

/// Distance threshold (m) inside which empty parked ambient cars still poll indicator lights
/// during 15 Hz Owner scans (beyond this range, distant stationary ambient cars skip indicator queries).
pub const AMBIENT_PARKED_INDICATOR_RANGE_M: f32 = 45.0;

/// Returns `true` when 15 Hz Owner scanning should query `IsVehicleIndicatorLightOn` for an
/// ambient vehicle: always for occupied, moving, police, or nearby (`<= 45 m`) parked vehicles,
/// skipping distant empty parked cars to cut script-thread FFI load in dense Full sessions.
pub fn should_poll_ambient_indicators(has_driver: bool, speed_xy: f32, is_police: bool, dist_m: f32) -> bool {
    has_driver
        || is_police
        || (speed_xy.is_finite() && speed_xy >= 0.4)
        || (dist_m.is_finite() && dist_m <= AMBIENT_PARKED_INDICATOR_RANGE_M)
}

/// Computes `PopVehSlot.flags` distinguishing occupied/active street traffic (`ENGINE_ON`)
/// from empty parked street cars (`!ENGINE_ON` + `HANDBRAKE` when `< 0.5 m/s`).
pub fn street_vehicle_flags(
    has_driver: bool,
    siren: bool,
    brake_f: f32,
    speed_xy: f32,
    is_mission: bool,
) -> u16 {
    let mut flags = 0u16;
    if has_driver || siren {
        flags |= vflag::ENGINE_ON;
    }
    if !has_driver && speed_xy < 0.5 {
        flags |= vflag::HANDBRAKE;
    }
    if siren {
        flags |= vflag::SIRENS | vflag::POLICE_UNIT;
    }
    if brake_f > 0.10 {
        flags |= vflag::BRAKE_LIGHTS;
    }
    if is_mission {
        flags |= vflag::MISSION_LOCKED;
    }
    flags
}

/// Deterministic dormant recycle pool + paced spawn/destroy scheduler.
#[derive(Debug, Default)]
pub struct EntityRecyclePool {
    dormant_peds: VecDeque<DormantEntity>,
    dormant_vehs: VecDeque<DormantEntity>,
    evict_queue: VecDeque<DormantEntity>,
    ped_spawn_gate: RateGate,
    veh_spawn_gate: RateGate,
    destroy_gate: RateGate,
    reuse_hits: u32,
}

impl EntityRecyclePool {
    pub fn dormant_ped_count(&self) -> usize {
        self.dormant_peds.len()
    }

    pub fn dormant_veh_count(&self) -> usize {
        self.dormant_vehs.len()
    }

    pub fn pending_evictions(&self) -> usize {
        self.evict_queue.len()
    }

    /// Number of retired vehicles currently waiting in the paced destroy queue
    /// (still occupying `VEHICLE_SCRIPT_COUNT` slots until dequeued and released).
    pub fn pending_veh_evictions(&self) -> usize {
        self.evict_queue.iter().filter(|e| e.is_vehicle).count()
    }

    /// Number of retired peds currently waiting in the paced destroy queue.
    pub fn pending_ped_evictions(&self) -> usize {
        self.evict_queue.iter().filter(|e| !e.is_vehicle).count()
    }

    pub fn reuse_hits(&self) -> u16 {
        self.reuse_hits.min(u32::from(u16::MAX)) as u16
    }

    /// Returns `true` if `id` is currently parked hidden in the dormant recycle bins or awaiting eviction.
    pub fn is_dormant(&self, id: Entity) -> bool {
        self.dormant_vehs.iter().any(|e| e.id == id)
            || self.dormant_peds.iter().any(|e| e.id == id)
            || self.evict_queue.iter().any(|e| e.id == id)
    }

    /// Read-only S0 membership of a vehicle: `(parked in the dormant cache, in the destroy queue)`.
    pub fn veh_membership(&self, id: Entity) -> (bool, bool) {
        (
            self.dormant_vehs.iter().any(|e| e.id == id),
            self.evict_queue.iter().any(|e| e.id == id && e.is_vehicle),
        )
    }

    /// Tries to recycle a dormant ped with the exact `model_hash` (0 allocations).
    pub fn acquire_ped(&mut self, model_hash: u64) -> Option<DormantEntity> {
        let idx = self.dormant_peds.iter().position(|e| e.model_hash == model_hash)?;
        self.reuse_hits = self.reuse_hits.saturating_add(1);
        self.dormant_peds.remove(idx)
    }

    /// Tries to recycle a dormant vehicle with the exact `model_hash` (0 allocations).
    pub fn acquire_veh(&mut self, model_hash: u64) -> Option<DormantEntity> {
        let idx = self.dormant_vehs.iter().position(|e| e.model_hash == model_hash)?;
        self.reuse_hits = self.reuse_hits.saturating_add(1);
        self.dormant_vehs.remove(idx)
    }

    /// Parks a released ped into the dormant recycle bin, queueing the oldest
    /// entry for paced destruction if the bin exceeds [`MAX_DORMANT_PEDS`].
    /// Ignores duplicate submissions for an entity already parked or queued for eviction.
    pub fn park_ped(&mut self, entry: DormantEntity) {
        if self.is_dormant(entry.id) {
            return;
        }
        self.dormant_peds.push_back(entry);
        while self.dormant_peds.len() > MAX_DORMANT_PEDS {
            if let Some(old) = self.dormant_peds.pop_front() {
                self.evict_queue.push_back(old);
            }
        }
    }

    /// Parks a released vehicle into the dormant recycle bin, queueing the oldest
    /// entry for paced destruction if the bin exceeds [`MAX_DORMANT_VEHS`].
    pub fn park_veh(&mut self, entry: DormantEntity) {
        self.park_veh_with_cap(entry, MAX_DORMANT_VEHS);
    }

    /// Parks a released vehicle while respecting a dynamic `max_dormant_vehs` ceiling
    /// (e.g. shrinking `8 -> 4 -> 0` as `VEHICLE_SCRIPT_COUNT` approaches build `1.0.2.1`'s
    /// hard `100`-script-vehicle limit so invisible dormant cars never starve live traffic).
    /// Ignores duplicate submissions for an entity already parked or queued for eviction.
    pub fn park_veh_with_cap(&mut self, entry: DormantEntity, max_dormant_vehs: usize) {
        if self.is_dormant(entry.id) {
            return;
        }
        let cap = max_dormant_vehs.min(MAX_DORMANT_VEHS);
        if cap == 0 {
            self.evict_queue.push_back(entry);
            return;
        }
        self.dormant_vehs.push_back(entry);
        self.trim_dormant_vehs(cap);
    }

    /// Moves excess dormant vehicles above `max_dormant_vehs` into the paced destroy queue.
    pub fn trim_dormant_vehs(&mut self, max_dormant_vehs: usize) {
        let cap = max_dormant_vehs.min(MAX_DORMANT_VEHS);
        while self.dormant_vehs.len() > cap {
            if let Some(old) = self.dormant_vehs.pop_front() {
                self.evict_queue.push_back(old);
            }
        }
    }

    /// Directly schedules an entity for paced destruction (e.g. a corrupted/dead ped).
    /// Ignores duplicate submissions for an entity already parked or queued for eviction.
    pub fn schedule_destroy(&mut self, entry: DormantEntity) {
        if self.is_dormant(entry.id) {
            return;
        }
        self.evict_queue.push_back(entry);
    }

    /// Checks health watermarks and ped spawn rate gate (`<= 1 / 250 ms`).
    pub fn take_ped_spawn_slot(&mut self, health: HealthGate, now_ms: f64) -> bool {
        health.allows_new_spawn() && self.ped_spawn_gate.take(now_ms, POP_PED_SPAWN_MIN_MS)
    }

    /// Checks health watermarks and vehicle spawn rate gate (`<= 1 / 350 ms`).
    pub fn take_veh_spawn_slot(&mut self, health: HealthGate, now_ms: f64) -> bool {
        health.allows_new_spawn() && self.veh_spawn_gate.take(now_ms, POP_VEH_SPAWN_MIN_MS)
    }

    /// Moves TTL-expired (or early-eviction under pool pressure) dormant entities
    /// into the paced destroy queue and returns at most **1** entity ready for
    /// true `Destroy` per [`POP_DESTROY_MIN_MS`] (`250 ms`).
    pub fn poll_next_destroy(&mut self, health: HealthGate, now_ms: f64) -> Option<DormantEntity> {
        while self.dormant_peds.front().is_some_and(|e| now_ms - e.parked_at_ms >= DORMANT_TTL_MS) {
            if let Some(old) = self.dormant_peds.pop_front() {
                self.evict_queue.push_back(old);
            }
        }
        while self.dormant_vehs.front().is_some_and(|e| now_ms - e.parked_at_ms >= DORMANT_TTL_MS) {
            if let Some(old) = self.dormant_vehs.pop_front() {
                self.evict_queue.push_back(old);
            }
        }
        if health.should_evict_early() && self.evict_queue.is_empty() {
            if let Some(old) = self.dormant_vehs.pop_front() {
                self.evict_queue.push_back(old);
            } else if let Some(old) = self.dormant_peds.pop_front() {
                self.evict_queue.push_back(old);
            }
        }
        if self.evict_queue.is_empty() || !self.destroy_gate.take(now_ms, POP_DESTROY_MIN_MS) {
            return None;
        }
        // Always drain queued vehicles ahead of queued peds (preserving strict FIFO within
        // each class and the 250 ms engine destroy pace) so retired mirror cars release
        // scarce `VEHICLE_SCRIPT_COUNT` slots (cap 100) in 250 ms instead of sitting behind
        // dozens of retired peds for 5-15 seconds.
        if let Some(veh_idx) = self.evict_queue.iter().position(|e| e.is_vehicle) {
            self.evict_queue.remove(veh_idx)
        } else {
            self.evict_queue.pop_front()
        }
    }

    /// Moves every dormant ped and vehicle into the paced destroy queue (`<= 1 / 250 ms`)
    /// so disconnect / Open-World toggle-off never bursts dozens of `Destroy` calls in one tick.
    /// Returns the number of newly queued dormant entities.
    pub fn schedule_drain_all(&mut self) -> usize {
        let added = self.dormant_peds.len() + self.dormant_vehs.len();
        self.evict_queue.extend(self.dormant_peds.drain(..));
        self.evict_queue.extend(self.dormant_vehs.drain(..));
        added
    }

    /// Drains every dormant and queued entity (for session disconnect / shutdown cleanup).
    #[allow(dead_code)]
    pub fn drain_all(&mut self) -> Vec<DormantEntity> {
        let mut out = Vec::with_capacity(self.dormant_peds.len() + self.dormant_vehs.len() + self.evict_queue.len());
        out.extend(self.evict_queue.drain(..));
        out.extend(self.dormant_peds.drain(..));
        out.extend(self.dormant_vehs.drain(..));
        out
    }
}

// ---- Phase 4 Frame-Smooth Traffic Vehicle & Pedestrian Steering ----

/// Maximum intra-tick forward extrapolation past the most recent IPC slot change (ms).
/// `coop-client` already interpolates (and, when starved, dead-reckons) the stream and
/// refreshes the IPC slot at 50 Hz: this only bridges one 20 ms IPC tick, never a
/// second extrapolation stacked on top of the client's.
pub const POP_VEH_INTRA_MAX_MS: f64 = 25.0;
/// Base speed-scaled hard-warp threshold for mirrored traffic vehicles (m).
pub const POP_VEH_WARP_BASE_M: f32 = 34.0;
/// Speed multiplier (`m` per `m/s`) added to [`POP_VEH_WARP_BASE_M`].
pub const POP_VEH_WARP_SPEED_SCALE: f32 = 0.9;
/// Minimum sustained duration (ms) above the warp limit required before a mirrored vehicle warps.
pub const POP_VEH_WARP_SUSTAIN_MS: f64 = 800.0;
/// Proportional catch-up velocity gain (`1/s`) for mirrored traffic vehicles.
pub const POP_VEH_GAIN_XY: f32 = 2.1;
/// Horizontal error deadband (m) inside which zero position pull is applied.
pub const POP_VEH_DEADBAND_XY_M: f32 = 0.15;
/// Maximum horizontal catch-up speed boost above the owner's reported speed (m/s).
pub const POP_VEH_CATCHUP_CAP_MPS: f32 = 20.0;
/// Vertical error window (m) within which a wheeled vehicle is treated as grounded.
pub const POP_VEH_GROUNDED_DZ_M: f32 = 0.85;
/// Vertical error window (m) within which live physics `cur_vel[2]` is preserved untouched.
pub const POP_VEH_PRESERVE_VZ_DZ_M: f32 = 0.45;
/// Pitch/roll ceiling (`16°` in radians) for grounded wheeled suspension handling.
pub const POP_VEH_GROUNDED_TILT_RAD: f32 = 16.0 * std::f32::consts::PI / 180.0;
/// Heading deadband (`3.5°` in radians) skipped when rolling straight so tires never jitter.
pub const POP_VEH_STRAIGHT_YAW_DEADBAND_RAD: f32 = 3.5 * std::f32::consts::PI / 180.0;
/// Tighter heading deadband (`1.0°` in radians) used while actively steering through a turn.
pub const POP_VEH_TURN_YAW_DEADBAND_RAD: f32 = 1.0 * std::f32::consts::PI / 180.0;

/// Conservative centre clearance for inserting a car, including pending requests
/// from this frame. Ignore traffic on other road decks and the moving car itself.
pub fn traffic_space_free(at: Vec3, own: Option<usize>, occupied: &[(Option<usize>, Vec3)]) -> bool {
    at.iter().all(|v| v.is_finite()) && !occupied.iter().any(|&(id, p)| {
        (own.is_none() || id != own)
            && (at[2] - p[2]).abs() < 1.6
            && (at[0] - p[0]).powi(2) + (at[1] - p[1]).powi(2) < 2.4_f32.powi(2)
    })
}

/// Pulido: conservative car footprint for the oriented clearance check (m): half-length / radius
/// of a capsule along the heading (4.8 m x 2.2 m overall). No per-model dimensions are used: the
/// model-dimension script command is not verified in this build.
pub const CAR_HALF_LEN_M: f32 = 1.3;
pub const CAR_RADIUS_M: f32 = 1.1;
/// Radius used for a body whose heading is unknown (matches the old 2.4 m centre gap with a car).
pub const UNKNOWN_BODY_RADIUS_M: f32 = 1.3;
/// Height window inside which two bodies can touch (a deck above or below never blocks).
pub const SAME_LEVEL_DZ_M: f32 = 1.6;

/// One body for the oriented clearance check: position and, when known, heading (radians, title
/// convention: forward XY = `[-sin(h), cos(h)]`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Body {
    pub id: Option<usize>,
    pub pos: Vec3,
    pub heading: Option<f32>,
}

fn capsule_axis(pos: Vec3, heading: f32) -> ([f32; 2], [f32; 2]) {
    let f = [-heading.sin(), heading.cos()];
    (
        [pos[0] - f[0] * CAR_HALF_LEN_M, pos[1] - f[1] * CAR_HALF_LEN_M],
        [pos[0] + f[0] * CAR_HALF_LEN_M, pos[1] + f[1] * CAR_HALF_LEN_M],
    )
}

fn seg_point_dist2(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
    let ab = [b[0] - a[0], b[1] - a[1]];
    let l2 = ab[0] * ab[0] + ab[1] * ab[1];
    let t = if l2 <= 1e-9 { 0.0 } else { (((p[0] - a[0]) * ab[0] + (p[1] - a[1]) * ab[1]) / l2).clamp(0.0, 1.0) };
    let q = [a[0] + ab[0] * t, a[1] + ab[1] * t];
    (p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2)
}

fn seg_seg_dist2(a: [f32; 2], b: [f32; 2], c: [f32; 2], d: [f32; 2]) -> f32 {
    let cross = |o: [f32; 2], p: [f32; 2], q: [f32; 2]| (p[0] - o[0]) * (q[1] - o[1]) - (p[1] - o[1]) * (q[0] - o[0]);
    let (d1, d2, d3, d4) = (cross(c, d, a), cross(c, d, b), cross(a, b, c), cross(a, b, d));
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0)) && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0)) {
        return 0.0;
    }
    seg_point_dist2(a, b, c).min(seg_point_dist2(a, b, d)).min(seg_point_dist2(c, d, a)).min(seg_point_dist2(c, d, b))
}

/// Oriented clearance (opt-in replacement for [`traffic_space_free`]): the moving car is a capsule
/// along `heading`; bodies with a known heading are capsules too, the rest are circles of
/// [`UNKNOWN_BODY_RADIUS_M`]. Bodies outside [`SAME_LEVEL_DZ_M`] never block (stacked roads).
pub fn traffic_space_free_oriented(at: Vec3, heading: f32, own: Option<usize>, others: &[Body]) -> bool {
    if !at.iter().all(|v| v.is_finite()) || !heading.is_finite() {
        return false;
    }
    let (a0, a1) = capsule_axis(at, heading);
    !others.iter().any(|b| {
        if (own.is_some() && b.id == own) || (at[2] - b.pos[2]).abs() >= SAME_LEVEL_DZ_M {
            return false;
        }
        match b.heading.filter(|h| h.is_finite()) {
            Some(h) => {
                let (b0, b1) = capsule_axis(b.pos, h);
                seg_seg_dist2(a0, a1, b0, b1) < (2.0 * CAR_RADIUS_M).powi(2)
            }
            None => seg_point_dist2(a0, a1, [b.pos[0], b.pos[1]]) < (CAR_RADIUS_M + UNKNOWN_BODY_RADIUS_M).powi(2),
        }
    })
}

/// Avoid reapplying a network impulse into a nearby body after the engine has
/// already slowed the car. Only the narrow corridor ahead in the commanded
/// direction matters. Cars leaving a contact must be free to reverse away.
pub fn traffic_push_blocked(
    here: Vec3, current: Vec3, requested: Vec3, own: Option<usize>, occupied: &[(Option<usize>, Vec3)],
) -> bool {
    let speed = requested[0].hypot(requested[1]);
    if speed < 0.2 || !speed.is_finite() {
        return false;
    }
    let dx = requested[0] / speed;
    let dy = requested[1] / speed;
    if current[0] * dx + current[1] * dy >= speed {
        return false;
    }
    occupied.iter().any(|&(id, p)| {
        if (own.is_some() && id == own) || (here[2] - p[2]).abs() >= 1.6 {
            return false;
        }
        let x = p[0] - here[0];
        let y = p[1] - here[1];
        let forward = x * dx + y * dy;
        forward > 0.0 && forward < 4.5 && (x * dy - y * dx).abs() < 1.65
    })
}

/// A seat assignment is provisional until the engine reports this exact passenger.
/// Never displace a local driver or another passenger during a delayed handoff.
pub fn seat_retry_due(occupant: Option<Entity>, now: f64, next_retry: f64) -> bool {
    occupant.is_none() && now >= next_retry
}

/// Speed-scaled warp threshold (`34 m + speed * 0.9`) for mirrored traffic vehicles.
pub fn pop_veh_warp_limit(speed: f32) -> f32 {
    POP_VEH_WARP_BASE_M + speed.max(0.0) * POP_VEH_WARP_SPEED_SCALE
}

fn vec3_changed(a: Vec3, b: Vec3) -> bool {
    (a[0] - b[0]).abs() > 1e-4 || (a[1] - b[1]).abs() > 1e-4 || (a[2] - b[2]).abs() > 1e-4
}

/// Per-tick kinematic inputs fed to [`PopVehSmoother::step`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopVehInput {
    pub kind: VehicleKind,
    pub slot_pos: Vec3,
    pub slot_vel: Vec3,
    pub slot_rot: Vec3,
    pub slot_steer_i8: i8,
    pub here: Vec3,
    pub cur_vel: Vec3,
    pub cur_rot: Vec3,
    pub on_ground: bool,
    pub now_ms: f64,
}

/// Steering/warp action emitted by [`PopVehSmoother::step`] for one script frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PopVehPlan {
    /// Hard-snap ONLY after exceeding `34 m + speed * 0.9` continuously for `>= 800 ms`.
    Warp {
        pos: Vec3,
        heading: f32,
        vel: Vec3,
    },
    /// Frame-smooth velocity, front-wheel steer bias, handbrake, and gentle heading blend.
    Drive {
        velocity: Vec3,
        steer_bias: f32,
        handbrake: bool,
        rotation: RotationPlan,
    },
}

/// Stream jump (m) between two consecutive slots above which a warp is attributed to the input
/// stream itself (a teleport of the same identity upstream), not to the local controller.
pub const STREAM_JUMP_M: f32 = 25.0;
/// A hold or a blocked corridor that ended at most this long before a warp is its likely cause.
pub const WARP_CAUSE_WINDOW_MS: f64 = 2_000.0;

/// Why a mirrored vehicle needed a hard warp (diagnosis only; never changes behaviour).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarpCause {
    /// The owner's stream itself jumped (same identity reappeared far away).
    StreamJump,
    /// The body was frozen waiting for ground collision while the owner kept driving.
    CollisionHold,
    /// The body was braked because another body sat in its corridor.
    Blocked,
    /// None of the above: the physical body could not follow the commanded velocity.
    Lag,
}

impl WarpCause {
    pub fn tag(self) -> &'static str {
        match self {
            WarpCause::StreamJump => "stream_jump",
            WarpCause::CollisionHold => "hold",
            WarpCause::Blocked => "blocked",
            WarpCause::Lag => "lag",
        }
    }
}

/// Per-mirror record of the recent holds and blocked corridors, for warp diagnosis.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WarpTrail {
    hold_since: Option<f64>,
    last_hold_ms: f64,
    hold_ended_at: Option<f64>,
    blocked_since: Option<f64>,
    last_blocked_ms: f64,
    blocked_ended_at: Option<f64>,
}

impl WarpTrail {
    /// Record this tick's state: `held` (collision gate hold) and `blocked` (corridor brake).
    pub fn note(&mut self, held: bool, blocked: bool, now: f64) {
        fn edge(on: bool, since: &mut Option<f64>, last: &mut f64, ended: &mut Option<f64>, now: f64) {
            match (on, *since) {
                (true, None) => *since = Some(now),
                (false, Some(t0)) => {
                    *last = now - t0;
                    *ended = Some(now);
                    *since = None;
                }
                _ => {}
            }
        }
        edge(held, &mut self.hold_since, &mut self.last_hold_ms, &mut self.hold_ended_at, now);
        edge(blocked, &mut self.blocked_since, &mut self.last_blocked_ms, &mut self.blocked_ended_at, now);
    }

    /// Duration (ms) of the latest hold and blocked episodes (ongoing ones count up to `now`).
    pub fn last_ms(&self, now: f64) -> (f64, f64) {
        (
            self.hold_since.map_or(self.last_hold_ms, |t0| now - t0),
            self.blocked_since.map_or(self.last_blocked_ms, |t0| now - t0),
        )
    }

    pub fn cause(&self, stream_jump_m: f32, now: f64) -> WarpCause {
        let recent = |since: Option<f64>, ended: Option<f64>| {
            since.is_some() || ended.is_some_and(|t| now - t <= WARP_CAUSE_WINDOW_MS)
        };
        if stream_jump_m > STREAM_JUMP_M {
            WarpCause::StreamJump
        } else if recent(self.hold_since, self.hold_ended_at) {
            WarpCause::CollisionHold
        } else if recent(self.blocked_since, self.blocked_ended_at) {
            WarpCause::Blocked
        } else {
            WarpCause::Lag
        }
    }
}

/// Window (ms) over which a driven mirror's achieved progress is compared with its target's.
pub const PROGRESS_WINDOW_MS: f64 = 1_000.0;
/// Target displacement (m) within one window below which progress is not judged (slow or parked).
pub const PROGRESS_MIN_TARGET_M: f32 = 3.0;
/// Share of the target's displacement the body must achieve to count as following.
pub const PROGRESS_MIN_SHARE: f32 = 0.25;
/// Gap (m) under which a slow body is still considered on track.
pub const PROGRESS_MIN_GAP_M: f32 = 6.0;
/// How long (ms) a stalled body is followed by coordinates before physics is tried again.
pub const PROGRESS_RETRY_MS: f64 = 3_000.0;

/// Measures whether the physics actuator is actually moving a driven mirror. Velocity writes that
/// the engine does not apply (frozen, inactive or blocked body) leave the body behind until the
/// warp rule fires; this turns that silent failure into an explicit state.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ProgressWatch {
    start: Option<(f64, Vec3, Vec3)>,
    /// `(body moved, target moved)` over the last complete window (m).
    pub last: (f32, f32),
}

impl ProgressWatch {
    /// Feed one driven tick; returns `true` when the last complete window shows a stalled body.
    pub fn step(&mut self, here: Vec3, target: Vec3, now_ms: f64) -> bool {
        let Some((t0, h0, g0)) = self.start else {
            self.start = Some((now_ms, here, target));
            return false;
        };
        if now_ms - t0 < PROGRESS_WINDOW_MS {
            return false;
        }
        let body = (here[0] - h0[0]).hypot(here[1] - h0[1]);
        let goal = (target[0] - g0[0]).hypot(target[1] - g0[1]);
        let gap = (target[0] - here[0]).hypot(target[1] - here[1]);
        self.last = (body, goal);
        self.start = Some((now_ms, here, target));
        goal >= PROGRESS_MIN_TARGET_M && body < PROGRESS_MIN_SHARE * goal && gap > PROGRESS_MIN_GAP_M
    }

    pub fn reset(&mut self) {
        self.start = None;
    }
}

/// Swept clearance: the straight path from `from` to `to` (sampled every metre) never enters
/// another body's footprint on the same level. Destination-only checks let a moving body slide
/// through a car that sits between where it is and where it goes.
pub fn traffic_path_free(from: Vec3, to: Vec3, own: Option<usize>, occupied: &[(Option<usize>, Vec3)]) -> bool {
    let d = (to[0] - from[0]).hypot(to[1] - from[1]);
    if !d.is_finite() {
        return false;
    }
    let steps = (d.ceil() as usize).clamp(1, 64);
    (1..=steps).all(|k| {
        let f = k as f32 / steps as f32;
        let p = [from[0] + (to[0] - from[0]) * f, from[1] + (to[1] - from[1]) * f, from[2] + (to[2] - from[2]) * f];
        traffic_space_free(p, own, occupied)
    })
}

/// Where a vehicle that the engine just created for an asynchronous request should start: the
/// owner's current pose when it has moved since the request and that place is free, otherwise the
/// requested pose (`None`: keep it where it was created).
pub fn fresh_spawn_target(requested: Vec3, slot_pos: Vec3, slot_place_free: bool) -> Option<Vec3> {
    let moved = (slot_pos[0] - requested[0]).hypot(slot_pos[1] - requested[1]);
    (moved > 1.5 && slot_place_free && slot_pos.iter().all(|c| c.is_finite())).then_some(slot_pos)
}

/// In-place adoption by identity must also be in place: an owner-local id can collide with a
/// canonical id of another vehicle of the same model elsewhere.
pub fn id_adoption_in_place(local_pos: Option<Vec3>, slot_pos: Vec3) -> bool {
    local_pos.is_some_and(|p| crate::full_pop::matches_spatial_adoption(1, p, 1, slot_pos))
}

/// Longest forward extrapolation (ms) of the owner's last slot while a held mirror follows it by
/// coordinates. Past this the body waits at the extrapolated point instead of inventing a future.
pub const KINEMATIC_HOLD_LEAD_MS: f64 = 250.0;

/// Kinematic follow for a mirrored vehicle that is frozen while its ground collision streams in
/// (opt-in `LARP_COOP_SYNC_KINEMATIC_HOLD`). The body has no physics while frozen, so it is the only
/// writer of its position: each tick it glides towards the owner's slot extrapolated by at most
/// [`KINEMATIC_HOLD_LEAD_MS`]. When the ground loads the physics controller takes over from a body
/// that is already where the owner is, instead of from where the hold began.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct KinematicHold {
    last_slot: Option<(Vec3, Vec3)>,
    changed_at_ms: f64,
}

impl KinematicHold {
    /// Position to put the frozen body at this tick (`None`: nothing valid to follow).
    pub fn step(&mut self, slot_pos: Vec3, slot_vel: Vec3, here: Vec3, now_ms: f64) -> Option<Vec3> {
        if !slot_pos.iter().chain(&slot_vel).all(|c| c.is_finite()) {
            return None;
        }
        if self.last_slot.is_none_or(|(p, v)| vec3_changed(p, slot_pos) || vec3_changed(v, slot_vel)) {
            self.last_slot = Some((slot_pos, slot_vel));
            self.changed_at_ms = now_ms;
        }
        let lead = ((now_ms - self.changed_at_ms).clamp(0.0, KINEMATIC_HOLD_LEAD_MS) / 1000.0) as f32;
        let want = [slot_pos[0] + slot_vel[0] * lead, slot_pos[1] + slot_vel[1] * lead, slot_pos[2] + slot_vel[2] * lead];
        Some(vehicle::glide_pos(here, want))
    }

    /// Like [`KinematicHold::step`] but never moves more than `max_step_m` in one tick (no snap):
    /// a body that fell behind closes the gap continuously instead of teleporting.
    pub fn step_bounded(&mut self, slot_pos: Vec3, slot_vel: Vec3, here: Vec3, now_ms: f64, max_step_m: f32) -> Option<Vec3> {
        let want = self.step(slot_pos, slot_vel, here, now_ms)?;
        if !here.iter().all(|c| c.is_finite()) {
            return Some(want);
        }
        let d = far3(here, want);
        if d <= max_step_m || d <= 1e-6 {
            return Some(want);
        }
        let f = max_step_m / d;
        Some([here[0] + (want[0] - here[0]) * f, here[1] + (want[1] - here[1]) * f, here[2] + (want[2] - here[2]) * f])
    }

    pub fn reset(&mut self) {
        *self = KinematicHold::default();
    }
}

/// Height (m) beyond which a probed ground is taken to be another level (deck, ramp, bridge).
pub const STALL_GROUND_LEVEL_M: f32 = 2.5;

/// `z` for a stalled body followed by coordinates while its ground is loaded: the ground under the
/// new place plus the clearance this same body had when it last rested on its wheels (measured,
/// not a fixed offset). Falls back to the owner's `z` when either is unknown or when the probe
/// lands on another level (stacked roads, ramps, bridges).
pub fn stall_follow_z(owner_z: f32, ground_z: Option<f32>, clearance: Option<f32>) -> f32 {
    match (ground_z, clearance) {
        (Some(g), Some(c)) if g.is_finite() && c.is_finite() && (g + c - owner_z).abs() <= STALL_GROUND_LEVEL_M => g + c,
        _ => owner_z,
    }
}

/// Continuity (`LARP_COOP_SYNC_STALL_SMOOTH`): retry backoff, quick probe and bounded catch-up for
/// bodies that do not follow their velocity.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StallPacer {
    /// Consecutive retries that stalled again.
    pub failed_retries: u8,
    /// When the last physics retry started (`None` = not probing).
    pub probe_since: Option<f64>,
}

/// Time (ms) after a physics retry at which the engine-reported speed is checked.
pub const STALL_PROBE_MS: f64 = 300.0;
/// Longest follow period (ms) between two physics retries after repeated failures.
pub const STALL_RETRY_MAX_MS: f64 = 24_000.0;
/// Extra speed (m/s) a followed body may use to close its gap, over the target's own speed.
pub const STALL_CATCHUP_MPS: f32 = 6.0;

impl StallPacer {
    /// Follow period before the next physics retry: 3 s, doubling per failed retry, capped.
    pub fn retry_after_ms(&self) -> f64 {
        (PROGRESS_RETRY_MS * f64::from(1u32 << self.failed_retries.min(4))).min(STALL_RETRY_MAX_MS)
    }

    /// Physics retry starts now.
    pub fn start_probe(&mut self, now: f64) {
        self.probe_since = Some(now);
    }

    /// `Some(true)` when the probe window just ended and the engine is not moving the body
    /// (`engine_speed` < 25 % of a target speed above 2 m/s), `Some(false)` when it ended fine,
    /// `None` while still probing or not probing.
    pub fn probe_result(&mut self, engine_speed: f32, target_speed: f32, now: f64) -> Option<bool> {
        let t0 = self.probe_since?;
        if now - t0 < STALL_PROBE_MS {
            return None;
        }
        self.probe_since = None;
        let stalled = target_speed > 2.0 && engine_speed.is_finite() && engine_speed < PROGRESS_MIN_SHARE * target_speed;
        if stalled {
            self.failed_retries = self.failed_retries.saturating_add(1);
        }
        Some(stalled)
    }

    /// The body followed its velocity for a full progress window: physics works again.
    pub fn physics_ok(&mut self) {
        self.failed_retries = 0;
    }
}

/// Per-tick step cap (m) for a followed body: the target's speed plus [`STALL_CATCHUP_MPS`].
pub fn stall_step_cap(target_speed: f32, dt_s: f32) -> f32 {
    ((target_speed.max(0.0) + STALL_CATCHUP_MPS) * dt_s.clamp(0.001, 0.1)).clamp(0.02, STALL_FOLLOW_MAX_STEP_M)
}

/// Seating orders for one seat check (`LARP_COOP_SYNC_PASSENGERS` = `fix`): `(stand, clear, seat)`.
/// Without the fix a stand-still is issued and, in the same tick, the ped is put into the seat, so
/// an on-foot task can survive inside the vehicle. With it the stand-still is only for waiting and
/// a seat placement first clears the on-foot tasks (never the immediate variant, which ejects).
pub fn seat_orders(already_seated: bool, seat_now: bool, stand_wanted: bool, fix: bool) -> (bool, bool, bool) {
    if already_seated {
        return (false, false, false);
    }
    if !fix {
        return (stand_wanted, false, seat_now);
    }
    (stand_wanted && !seat_now, seat_now, seat_now)
}

/// Largest per-tick move (m) of a stalled body followed by coordinates (about 36 m/s at 60 fps).
pub const STALL_FOLLOW_MAX_STEP_M: f32 = 0.6;

fn far3(a: Vec3, b: Vec3) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// Pure per-vehicle smoother driving mirrored traffic vehicles at 60–100 Hz without hard snaps.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PopVehSmoother {
    last_slot: Option<(Vec3, Vec3, Vec3)>,
    last_slot_change_ms: f64,
    last_tick_ms: Option<f64>,
    warp_over_since_ms: Option<f64>,
    smoothed_steer: f32,
    /// Largest stream jump (m) seen since the last warp: the distance between where the previous
    /// slot predicted the vehicle would be and where the next slot put it.
    stream_jump_m: f32,
    /// Trajectory: a grounded wheeled body is only pulled up towards the owner's height, never down
    /// into the road (gravity and suspension handle descents). Re-applied every tick by the caller.
    ground_pull_up_only: bool,
}

impl PopVehSmoother {
    pub fn reset(&mut self) {
        *self = PopVehSmoother::default();
    }

    pub fn set_ground_pull_up_only(&mut self, on: bool) {
        self.ground_pull_up_only = on;
    }

    /// Age (ms) of the newest slot change at `now`.
    pub fn slot_age_ms(&self, now: f64) -> f64 {
        if self.last_slot.is_some() { (now - self.last_slot_change_ms).max(0.0) } else { 0.0 }
    }

    /// Largest stream jump (m) since the last warp.
    pub fn stream_jump_m(&self) -> f32 {
        self.stream_jump_m
    }

    /// Restore a stream jump measured before a steering reset (collision hold).
    pub fn carry_stream_jump(&mut self, m: f32) {
        self.stream_jump_m = self.stream_jump_m.max(m);
    }

    /// Forget the stream jump once a warp consumed it.
    pub fn clear_stream_jump(&mut self) {
        self.stream_jump_m = 0.0;
    }

    pub fn step(&mut self, inp: PopVehInput) -> PopVehPlan {
        let dt_s = match self.last_tick_ms {
            Some(prev) if inp.now_ms >= prev => ((inp.now_ms - prev) / 1000.0).clamp(0.001, 0.100) as f32,
            _ => 0.016,
        };
        self.last_tick_ms = Some(inp.now_ms);

        let changed = match self.last_slot {
            Some((p, v, r)) => {
                inp.now_ms < self.last_slot_change_ms
                    || vec3_changed(p, inp.slot_pos)
                    || vec3_changed(v, inp.slot_vel)
                    || vec3_changed(r, inp.slot_rot)
            }
            None => true,
        };
        if changed {
            if let Some((p, v, _)) = self.last_slot {
                let dt = ((inp.now_ms - self.last_slot_change_ms).max(0.0) / 1000.0) as f32;
                let pred = [p[0] + v[0] * dt, p[1] + v[1] * dt];
                let jump = (inp.slot_pos[0] - pred[0]).hypot(inp.slot_pos[1] - pred[1]);
                if jump.is_finite() {
                    self.stream_jump_m = self.stream_jump_m.max(jump);
                }
            }
            self.last_slot = Some((inp.slot_pos, inp.slot_vel, inp.slot_rot));
            self.last_slot_change_ms = inp.now_ms;
        }

        let intra_s = ((inp.now_ms - self.last_slot_change_ms).clamp(0.0, POP_VEH_INTRA_MAX_MS) / 1000.0) as f32;
        let target_pos = [
            inp.slot_pos[0] + inp.slot_vel[0] * intra_s,
            inp.slot_pos[1] + inp.slot_vel[1] * intra_s,
            inp.slot_pos[2] + inp.slot_vel[2] * intra_s,
        ];
        let target_heading = inp.slot_rot[2].rem_euclid(std::f32::consts::TAU);
        let speed = inp.slot_vel[0].hypot(inp.slot_vel[1]);

        // 1. Sustained speed-scaled warp check (`34 m + speed * 0.9` for >= 800 ms).
        let error = vehicle::warp_error(inp.kind, inp.here, target_pos);
        if error > pop_veh_warp_limit(speed) {
            let since = *self.warp_over_since_ms.get_or_insert(inp.now_ms);
            if inp.now_ms - since >= POP_VEH_WARP_SUSTAIN_MS {
                self.warp_over_since_ms = None;
                self.smoothed_steer = vehicle::dequantize_steer(inp.slot_steer_i8);
                return PopVehPlan::Warp {
                    pos: target_pos,
                    heading: target_heading,
                    vel: inp.slot_vel,
                };
            }
        } else {
            self.warp_over_since_ms = None;
        }

        // 2. Grounded wheeled detection (`|dz| < 0.85 m`, pitch & roll `< 16°`).
        let ex = target_pos[0] - inp.here[0];
        let ey = target_pos[1] - inp.here[1];
        let dz = target_pos[2] - inp.here[2];
        let gap_xy = ex.hypot(ey);

        let cur_rot_ok = inp.cur_rot.iter().all(|c| c.is_finite());
        let pitch_abs = if cur_rot_ok { vehicle::turn(0.0, inp.cur_rot[0]).abs() } else { 0.0 };
        let roll_abs = if cur_rot_ok { vehicle::turn(0.0, inp.cur_rot[1]).abs() } else { 0.0 };
        let grounded_wheeled = inp.kind.on_wheels()
            && inp.on_ground
            && dz.abs() < POP_VEH_GROUNDED_DZ_M
            && pitch_abs < POP_VEH_GROUNDED_TILT_RAD
            && roll_abs < POP_VEH_GROUNDED_TILT_RAD;

        // 3. Smoothed front-wheel steer bias (`slot.steer_i8` + cross-track steering).
        let base_steer = vehicle::dequantize_steer(inp.slot_steer_i8);
        let cur_h = if cur_rot_ok { inp.cur_rot[2] } else { target_heading };
        let dh = vehicle::turn(cur_h, target_heading);
        let (sh, ch) = cur_h.sin_cos();
        let local_right = ex * ch + ey * sh;
        let roll_scale = (speed / 3.0).clamp(0.0, 1.0);
        let cross_steer = (-local_right * 0.16 + dh * 0.35).clamp(-0.45, 0.45) * roll_scale;
        let want_steer = (base_steer + cross_steer).clamp(-1.0, 1.0);
        let steer_alpha = (1.0 - (-12.0 * dt_s).exp()).clamp(0.05, 0.60);
        self.smoothed_steer = (self.smoothed_steer + (want_steer - self.smoothed_steer) * steer_alpha).clamp(-1.0, 1.0);

        // 4. Frame-rate-independent rotation / heading blend (`< 3.5°` straight-rolling deadband).
        let rotation = if !cur_rot_ok {
            RotationPlan::Full([inp.slot_rot[0], inp.slot_rot[1], target_heading])
        } else {
            let dp = vehicle::turn(inp.cur_rot[0], inp.slot_rot[0]);
            let dr = vehicle::turn(inp.cur_rot[1], inp.slot_rot[1]);
            match inp.kind {
                VehicleKind::Boat | VehicleKind::Air => {
                    let rate = if inp.kind == VehicleKind::Boat { 8.0 } else { 11.0 };
                    let a = (1.0 - (-rate * dt_s).exp()).clamp(0.05, 0.50);
                    RotationPlan::Full([
                        inp.cur_rot[0] + dp * a,
                        inp.cur_rot[1] + dr * a,
                        (inp.cur_rot[2] + dh * a).rem_euclid(std::f32::consts::TAU),
                    ])
                }
                VehicleKind::Bike => vehicle::bike_rotation(inp.cur_rot, [inp.slot_rot[0], inp.slot_rot[1], target_heading], dt_s),
                VehicleKind::Ground => {
                    if !grounded_wheeled
                        && (!inp.on_ground || dp.abs() >= POP_VEH_GROUNDED_TILT_RAD || dr.abs() >= POP_VEH_GROUNDED_TILT_RAD)
                    {
                        let a = (1.0 - (-10.0 * dt_s).exp()).clamp(0.06, 0.55);
                        RotationPlan::Full([
                            inp.cur_rot[0] + dp * a,
                            inp.cur_rot[1] + dr * a,
                            (inp.cur_rot[2] + dh * a).rem_euclid(std::f32::consts::TAU),
                        ])
                    } else {
                        let rolling_straight = base_steer.abs() < 0.12 && self.smoothed_steer.abs() < 0.15;
                        let deadband = if rolling_straight {
                            POP_VEH_STRAIGHT_YAW_DEADBAND_RAD
                        } else {
                            POP_VEH_TURN_YAW_DEADBAND_RAD
                        };
                        if dh.abs() <= deadband {
                            RotationPlan::Nothing
                        } else {
                            let yaw_alpha = (1.0 - (-8.5 * dt_s).exp()).clamp(0.04, 0.45);
                            RotationPlan::Heading((inp.cur_rot[2] + dh * yaw_alpha).rem_euclid(std::f32::consts::TAU))
                        }
                    }
                }
            }
        };

        // 5. Parked hold vs smooth XY catch-up + live physics Z preservation.
        let own_vz = if inp.cur_vel[2].is_finite() { inp.cur_vel[2] } else { 0.0 };
        if grounded_wheeled && speed < 0.30 && gap_xy < 0.50 {
            let vz = if dz.abs() < POP_VEH_PRESERVE_VZ_DZ_M {
                own_vz
            } else {
                own_vz.max(vehicle::GROUND_VZ_MIN)
            };
            return PopVehPlan::Drive {
                velocity: [0.0, 0.0, vz],
                steer_bias: self.smoothed_steer,
                handbrake: true,
                rotation,
            };
        }

        let gain_scale = if gap_xy > POP_VEH_DEADBAND_XY_M {
            let stiff = if speed > 1.0 {
                if gap_xy < 0.25 {
                    0.35
                } else if gap_xy < 0.80 {
                    0.35 + 0.65 * ((gap_xy - 0.25) / (0.80 - 0.25))
                } else {
                    1.0
                }
            } else {
                1.0
            };
            ((gap_xy - POP_VEH_DEADBAND_XY_M) / gap_xy) * (POP_VEH_GAIN_XY * stiff)
        } else {
            0.0
        };
        let mut cmd_vx = inp.slot_vel[0] + ex * gain_scale;
        let mut cmd_vy = inp.slot_vel[1] + ey * gain_scale;
        // Do not launch a parked car at highway speed to repair position drift.
        let boost = if inp.kind.on_wheels() {
            (1.5 + 1.6 * speed).min(POP_VEH_CATCHUP_CAP_MPS)
        } else {
            POP_VEH_CATCHUP_CAP_MPS
        };
        let max_spd = speed + boost;
        let cmd_spd = cmd_vx.hypot(cmd_vy);
        if cmd_spd > max_spd && cmd_spd > 1e-4 {
            cmd_vx *= max_spd / cmd_spd;
            cmd_vy *= max_spd / cmd_spd;
        }
        let vel_alpha = (1.0 - (-18.0 * dt_s).exp()).clamp(0.08, 0.70);
        let (vx, vy) = if inp.cur_vel[0].is_finite() && inp.cur_vel[1].is_finite() {
            (
                inp.cur_vel[0] + (cmd_vx - inp.cur_vel[0]) * vel_alpha,
                inp.cur_vel[1] + (cmd_vy - inp.cur_vel[1]) * vel_alpha,
            )
        } else {
            (cmd_vx, cmd_vy)
        };

        let vz = if grounded_wheeled {
            if dz.abs() < POP_VEH_PRESERVE_VZ_DZ_M {
                // Preserve live cur_vel[2] so engine gravity and wheel suspension work naturally!
                own_vz
            } else if self.ground_pull_up_only && dz < 0.0 {
                // Resting on its wheels: a lower owner origin is ground detail or suspension, not
                // a place to push the wheels into.
                own_vz
            } else {
                let want_vz = (inp.slot_vel[2] + dz * 1.6).clamp(-6.0, 6.0);
                own_vz + (want_vz - own_vz) * 0.25
            }
        } else if inp.kind == VehicleKind::Boat {
            // Avoid slamming Z within < 0.75 m so mirrored boats ride waves naturally.
            if dz.abs() < 0.75 {
                if inp.cur_vel[2].is_finite() {
                    own_vz
                } else {
                    inp.slot_vel[2] * 0.25
                }
            } else {
                let excess_dz = dz - dz.signum() * 0.75;
                let pull_vz = (inp.slot_vel[2] + excess_dz * POP_VEH_GAIN_XY * vehicle::BOAT_PULL_Z)
                    .clamp(-vehicle::CAR_VZ_MAX, vehicle::CAR_VZ_MAX);
                if inp.cur_vel[2].is_finite() {
                    own_vz + (pull_vz - own_vz) * 0.35
                } else {
                    pull_vz
                }
            }
        } else {
            let (z_share, z_bound) = match inp.kind {
                VehicleKind::Air => (vehicle::AIR_PULL_Z, vehicle::AIR_VZ_MAX),
                VehicleKind::Boat | VehicleKind::Ground | VehicleKind::Bike => (vehicle::CAR_PULL_Z, vehicle::CAR_VZ_MAX),
            };
            (inp.slot_vel[2] + dz * POP_VEH_GAIN_XY * z_share).clamp(-z_bound, z_bound)
        };

        PopVehPlan::Drive {
            velocity: [vx, vy, vz],
            steer_bias: self.smoothed_steer,
            handbrake: false,
            rotation,
        }
    }
}

/// Maximum intra-tick forward extrapolation for mirrored pedestrians (ms).
pub const POP_PED_INTRA_MAX_MS: f64 = 120.0;
/// Forward velocity lookahead (`target + vel * 0.75`) for ambient pedestrian locomotion (s).
pub const POP_PED_LEAD_S: f32 = 0.75;
/// Minimum lookahead distance ahead of a moving pedestrian target (m).
pub const POP_PED_MIN_LEAD_M: f32 = 1.2;
/// Minimum interval between ambient `TaskGoStraightToCoord` retasks (`~450–550 ms`).
pub const POP_PED_RETASK_MS: f64 = 500.0;
/// Heading change (`22°` in radians) that triggers an immediate locomotion retask.
pub const POP_PED_HEADING_CHANGE_RAD: f32 = 22.0 * std::f32::consts::PI / 180.0;
/// Speed threshold (m/s) below which a pedestrian is considered stationary.
pub const POP_PED_STILL_SPEED_MPS: f32 = 0.25;
/// Position tolerance (m) within which a stationary pedestrian issues `TaskStandStill` once.
pub const POP_PED_STILL_DIST_M: f32 = 0.50;
/// Hard-warp error threshold (m) for ambient on-foot pedestrians.
pub const POP_PED_AMBIENT_WARP_M: f32 = 14.0;
/// Stuck duration (ms) before an obstructed ambient pedestrian recovers via warp (`2.5 s`).
pub const POP_PED_STUCK_MS: f64 = 2_500.0;
/// Minimum distance to target (m) before the stuck watchdog arms.
pub const POP_PED_STUCK_GAP_M: f32 = 1.8;
/// Maximum displacement from anchor (m) considered stuck.
pub const POP_PED_STUCK_MOVED_M: f32 = 0.30;
/// Drift threshold (m) above which a combat/police ped soft-corrects via `TaskGoStraightToCoord`.
pub const POP_COMBAT_SOFT_CORRECT_M: f32 = 8.0;
/// Hysteresis radius (m) within which a soft-correcting combat ped resumes `TaskCombatPed`.
pub const POP_COMBAT_RESUME_M: f32 = 6.5;
/// Hard-warp threshold (m) for combat/police peds.
pub const POP_COMBAT_WARP_M: f32 = 22.0;
/// Refresh interval (ms) for `TaskCombatPed` while engaged within range.
pub const POP_COMBAT_RETASK_MS: f64 = 2_000.0;

/// Discrete locomotion blend tiers (`1.0` walk, `2.0` run, `3.0` sprint).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopPaceTier {
    Walk,
    Run,
    Sprint,
}

impl PopPaceTier {
    pub fn blend_ratio(self) -> f32 {
        match self {
            PopPaceTier::Walk => 1.0,
            PopPaceTier::Run => 2.0,
            PopPaceTier::Sprint => 3.0,
        }
    }

    pub fn from_speed(speed: f32, error: f32, fleeing: bool, prev: Option<PopPaceTier>) -> PopPaceTier {
        let catchup = if error > 1.2 { (error - 1.2) * 0.55 } else { 0.0 };
        let eff = speed.max(0.0) + catchup;
        let (walk_up, run_up) = match prev {
            Some(PopPaceTier::Walk) => (2.45, 5.15),
            Some(PopPaceTier::Run) => (2.15, 5.15),
            Some(PopPaceTier::Sprint) => (2.15, 4.75),
            None => (2.30, 5.00),
        };
        if (fleeing && eff >= 3.2) || eff >= run_up {
            PopPaceTier::Sprint
        } else if fleeing || eff >= walk_up {
            PopPaceTier::Run
        } else {
            PopPaceTier::Walk
        }
    }
}

/// Per-tick kinematic inputs fed to [`PopPedSmoother::step`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopPedInput {
    pub slot_pos: Vec3,
    pub slot_vel: Vec3,
    pub slot_heading: f32,
    pub in_vehicle: bool,
    pub aggressive: bool,
    pub fleeing: bool,
    pub here: Vec3,
    pub cur_heading: f32,
    pub now_ms: f64,
}

/// Task/steering action emitted by [`PopPedSmoother::step`] for one script frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PopPedPlan {
    /// Seated occupant: keep seated cleanly without on-foot tasks or warps.
    Seated,
    /// Hard-snap ONLY when ambient `error > 14 m` (or stuck `> 2.5 s`) or combat `error > 22 m`.
    Warp {
        pos: Vec3,
        heading: f32,
    },
    /// Issue `TaskStandStill(-1)` once when stationary (`speed < 0.25 m/s` within `0.5 m`).
    StandStill {
        heading: f32,
    },
    /// Rotate in place via `SetPedDesiredHeading` while already standing still.
    FaceHeading(f32),
    /// Smooth locomotion via `SetPedDesiredMoveBlendRatio(blend_ratio)`, issuing
    /// `TaskGoStraightToCoord` ONLY when `retask == true`.
    Move {
        goal: Vec3,
        blend_ratio: f32,
        target_heading: f32,
        retask: bool,
    },
    /// Combat/police ped within `<= 8 m`: let `TaskCombatPed` drive natural pathing.
    Combat {
        issue_combat: bool,
    },
    /// Stationary and already holding `TaskStandStill`: no native call needed.
    Hold,
}

/// Projected walk-target deadband (m) below which `TaskGoStraightToCoord` is not
/// re-issued when the pedestrian's speed tier has not changed.
pub const POP_PED_GOAL_DEADBAND_M: f32 = 0.55;

#[derive(Debug, Clone, Copy, PartialEq)]
struct LastPedMove {
    goal: Vec3,
    tier: PopPaceTier,
    heading: f32,
    at_ms: f64,
}

/// Pure per-pedestrian locomotion smoother preventing 10 Hz teleports and task spam.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PopPedSmoother {
    last_slot: Option<(Vec3, Vec3)>,
    last_slot_change_ms: f64,
    last_move: Option<LastPedMove>,
    standing_still: bool,
    still_heading: Option<f32>,
    stuck_anchor: Option<(Vec3, f64)>,
    combat_soft_correcting: bool,
    combat_task_ms: Option<f64>,
}

impl PopPedSmoother {
    pub fn reset(&mut self) {
        *self = PopPedSmoother::default();
    }

    pub fn reset_on_foot(&mut self) {
        self.last_move = None;
        self.standing_still = false;
        self.still_heading = None;
        self.stuck_anchor = None;
        self.combat_soft_correcting = false;
        self.combat_task_ms = None;
    }

    fn should_retask_move(&self, goal: Vec3, tier: PopPaceTier, move_heading: f32, now_ms: f64) -> bool {
        let Some(prev) = self.last_move else {
            return true;
        };
        if prev.tier != tier {
            return true;
        }
        if walk::far(prev.goal, goal) < POP_PED_GOAL_DEADBAND_M {
            return false;
        }
        now_ms - prev.at_ms >= POP_PED_RETASK_MS
            || walk::turn(prev.heading, move_heading) > POP_PED_HEADING_CHANGE_RAD
    }

    fn record_move(&mut self, goal: Vec3, tier: PopPaceTier, move_heading: f32, now_ms: f64) {
        self.last_move = Some(LastPedMove { goal, tier, heading: move_heading, at_ms: now_ms });
    }

    pub fn step(&mut self, inp: PopPedInput) -> PopPedPlan {
        if inp.in_vehicle {
            self.reset_on_foot();
            return PopPedPlan::Seated;
        }

        let changed = match self.last_slot {
            Some((p, v)) => {
                inp.now_ms < self.last_slot_change_ms || vec3_changed(p, inp.slot_pos) || vec3_changed(v, inp.slot_vel)
            }
            None => true,
        };
        if changed {
            self.last_slot = Some((inp.slot_pos, inp.slot_vel));
            self.last_slot_change_ms = inp.now_ms;
        }

        let intra_s = ((inp.now_ms - self.last_slot_change_ms).clamp(0.0, POP_PED_INTRA_MAX_MS) / 1000.0) as f32;
        let target = [
            inp.slot_pos[0] + inp.slot_vel[0] * intra_s,
            inp.slot_pos[1] + inp.slot_vel[1] * intra_s,
            inp.slot_pos[2],
        ];
        let error = walk::far(inp.here, target);
        let speed = inp.slot_vel[0].hypot(inp.slot_vel[1]);
        let slot_h = inp.slot_heading.rem_euclid(std::f32::consts::TAU);

        let compute_lead = |vel: Vec3, spd: f32, tgt: Vec3, fallback_h: f32| -> (Vec3, f32, f32) {
            if spd >= POP_PED_STILL_SPEED_MPS {
                let lead_m = (spd * POP_PED_LEAD_S).max(POP_PED_MIN_LEAD_M);
                let dir = [vel[0] / spd, vel[1] / spd];
                let goal = [tgt[0] + dir[0] * lead_m, tgt[1] + dir[1] * lead_m, tgt[2]];
                let move_h = (-dir[0]).atan2(dir[1]).rem_euclid(std::f32::consts::TAU);
                (goal, walk::ANY_HEADING, move_h)
            } else {
                (tgt, fallback_h, fallback_h)
            }
        };

        // 1. Hostile / Police combat peds: let TaskCombatPed drive locally; soft-correct > 8 m, warp > 22 m.
        if inp.aggressive {
            self.stuck_anchor = None;
            self.standing_still = false;
            self.still_heading = None;

            if error > POP_COMBAT_WARP_M {
                self.reset_on_foot();
                return PopPedPlan::Warp { pos: target, heading: slot_h };
            }
            if error > POP_COMBAT_SOFT_CORRECT_M {
                self.combat_soft_correcting = true;
            } else if error <= POP_COMBAT_RESUME_M {
                self.combat_soft_correcting = false;
            }

            if self.combat_soft_correcting {
                let (goal, target_heading, move_h) = compute_lead(inp.slot_vel, speed, target, slot_h);
                let tier = if error > 13.0 || speed >= 4.8 {
                    PopPaceTier::Sprint
                } else {
                    PopPaceTier::Run
                };
                let retask = self.should_retask_move(goal, tier, move_h, inp.now_ms);
                if retask {
                    self.record_move(goal, tier, move_h, inp.now_ms);
                    self.combat_task_ms = None;
                }
                return PopPedPlan::Move {
                    goal,
                    blend_ratio: tier.blend_ratio(),
                    target_heading,
                    retask,
                };
            }

            self.last_move = None;
            let issue_combat = self.combat_task_ms.is_none_or(|t| inp.now_ms - t >= POP_COMBAT_RETASK_MS);
            if issue_combat {
                self.combat_task_ms = Some(inp.now_ms);
            }
            return PopPedPlan::Combat { issue_combat };
        }

        // 2. Ambient on-foot pedestrians: never coordinate-stepped; warp only if > 14 m or stuck > 2.5 s.
        self.combat_soft_correcting = false;
        self.combat_task_ms = None;

        let stuck_expired = if !self.standing_still && error >= POP_PED_STUCK_GAP_M {
            match self.stuck_anchor {
                Some((anchor, since_ms)) if walk::far(inp.here, anchor) <= POP_PED_STUCK_MOVED_M => {
                    inp.now_ms - since_ms > POP_PED_STUCK_MS
                }
                _ => {
                    self.stuck_anchor = Some((inp.here, inp.now_ms));
                    false
                }
            }
        } else {
            self.stuck_anchor = None;
            false
        };

        if error > POP_PED_AMBIENT_WARP_M || stuck_expired {
            self.reset_on_foot();
            return PopPedPlan::Warp { pos: target, heading: slot_h };
        }

        let still_dist = if self.standing_still { 0.62 } else { POP_PED_STILL_DIST_M };
        let still_spd = if self.standing_still { 0.30 } else { POP_PED_STILL_SPEED_MPS };
        if speed < still_spd && error <= still_dist && !inp.fleeing {
            self.last_move = None;
            self.stuck_anchor = None;
            if !self.standing_still {
                self.standing_still = true;
                self.still_heading = Some(slot_h);
                return PopPedPlan::StandStill { heading: slot_h };
            }
            if self.still_heading.is_none_or(|h| walk::turn(h, slot_h) > POP_PED_HEADING_CHANGE_RAD)
                || walk::turn(inp.cur_heading, slot_h) > POP_PED_HEADING_CHANGE_RAD
            {
                self.still_heading = Some(slot_h);
                return PopPedPlan::FaceHeading(slot_h);
            }
            return PopPedPlan::Hold;
        }

        let was_standing = self.standing_still;
        self.standing_still = false;
        self.still_heading = None;

        let (goal, target_heading, move_h) = compute_lead(inp.slot_vel, speed, target, slot_h);
        let tier = PopPaceTier::from_speed(speed, error, inp.fleeing, self.last_move.map(|m| m.tier));
        let retask = was_standing || self.should_retask_move(goal, tier, move_h, inp.now_ms);
        if retask {
            self.record_move(goal, tier, move_h, inp.now_ms);
        }
        PopPedPlan::Move {
            goal,
            blend_ratio: tier.blend_ratio(),
            target_heading,
            retask,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_follow_keeps_the_measured_wheel_clearance_and_never_jumps_levels() {
        // Body rested 0.42 m above our ground; owner origin is 0.1 m lower than that (wheels would sink).
        assert!((stall_follow_z(10.32, Some(9.95), Some(0.42)) - 10.37).abs() < 1e-4);
        // Probe hit a deck 6 m above: keep the owner's height.
        assert_eq!(stall_follow_z(10.3, Some(16.0), Some(0.42)), 10.3);
        assert_eq!(stall_follow_z(10.3, None, Some(0.42)), 10.3);
        assert_eq!(stall_follow_z(10.3, Some(9.9), None), 10.3);
    }

    #[test]
    fn stall_pacer_backs_off_failed_retries_and_probes_fast() {
        let mut p = StallPacer::default();
        assert_eq!(p.retry_after_ms(), 3_000.0);
        p.start_probe(0.0);
        assert_eq!(p.probe_result(0.0, 11.0, 100.0), None, "still probing");
        assert_eq!(p.probe_result(0.0, 11.0, 300.0), Some(true), "engine not moving: back to follow at 300 ms");
        assert_eq!(p.retry_after_ms(), 6_000.0);
        for _ in 0..6 {
            p.start_probe(0.0);
            let _ = p.probe_result(0.0, 11.0, 400.0);
        }
        assert_eq!(p.retry_after_ms(), STALL_RETRY_MAX_MS);
        p.start_probe(0.0);
        assert_eq!(p.probe_result(10.5, 11.0, 400.0), Some(false));
        p.physics_ok();
        assert_eq!(p.retry_after_ms(), 3_000.0);
        // A slow target is never judged by the probe.
        p.start_probe(0.0);
        assert_eq!(p.probe_result(0.0, 1.0, 400.0), Some(false));
    }

    #[test]
    fn stall_catch_up_stays_near_the_target_speed() {
        // 11 m/s target at 60 fps: 17 m/s cap = 0.283 m per tick, not 0.6 m (36 m/s).
        assert!((stall_step_cap(11.0, 1.0 / 60.0) - 17.0 / 60.0).abs() < 1e-3);
        assert_eq!(stall_step_cap(100.0, 1.0 / 60.0), STALL_FOLLOW_MAX_STEP_M);
        assert!(stall_step_cap(0.0, 1.0 / 60.0) > 0.0);
    }

    #[test]
    fn four_occupants_with_a_foreign_seat_and_a_late_spawn() {
        // Seats -1 (driver), 0, 1, 2. Seat 1 is held by someone else (local player or another
        // ped); the ped for seat 2 spawns 1.2 s late. Seat checks every 500 ms, as the DLL does.
        let foreign: Entity = [0xf00d, 0];
        let mut seated = [false; 4];
        let mut orders: Vec<(usize, f64, bool, bool, bool)> = Vec::new();
        for tick in 0..12 {
            let now = f64::from(tick) * 500.0;
            for (i, sat) in seated.iter_mut().enumerate() {
                if i == 3 && now < 1_200.0 {
                    continue; // not spawned yet
                }
                let occupant = if i == 2 { Some(foreign) } else if *sat { Some([i as u64 + 1, 0]) } else { None };
                let already = *sat;
                let seat_now = !already && seat_retry_due(occupant, now, 0.0);
                let (stand, clear, seat) = seat_orders(already, seat_now, true, true);
                orders.push((i, now, stand, clear, seat));
                if seat {
                    *sat = true;
                }
            }
        }
        // Never a stand-still in the same tick as a seat placement; a placement always clears first.
        assert!(orders.iter().all(|o| !(o.2 && o.4)));
        assert!(orders.iter().filter(|o| o.4).all(|o| o.3));
        // The foreign occupant is never displaced; that ped only waits standing still.
        assert!(orders.iter().filter(|o| o.0 == 2).all(|o| !o.4 && o.2));
        // Driver and passenger 0 seat on the first check; the late passenger on its first check.
        assert_eq!((seated[0], seated[1], seated[2], seated[3]), (true, true, false, true));
        let late_first = orders.iter().find(|o| o.0 == 3).map(|o| (o.1, o.4));
        assert_eq!(late_first, Some((1_500.0, true)));
        // Seated peds get no orders afterwards.
        assert!(orders.iter().filter(|o| o.0 == 0 && o.1 > 0.0).all(|o| !o.2 && !o.3 && !o.4));
    }

    #[test]
    fn seat_placement_never_carries_a_stand_still_into_the_seat() {
        assert_eq!(seat_orders(false, true, true, false), (true, false, true), "old: stand + seat in one tick");
        assert_eq!(seat_orders(false, true, true, true), (false, true, true), "fix: clear then seat");
        assert_eq!(seat_orders(false, false, true, true), (true, false, false), "waiting: stand still");
        assert_eq!(seat_orders(true, true, true, true), (false, false, false), "seated: no orders");
    }

    #[test]
    fn grounded_wheels_are_never_pulled_down_into_the_road() {
        // Body resting on its wheels; owner origin 0.6 m lower (other ground detail or suspension).
        let run = |up_only: bool| {
            let mut sm = PopVehSmoother::default();
            sm.set_ground_pull_up_only(up_only);
            match sm.step(veh_in([0.0, 0.0, 9.4], [0.0, 8.0, 0.0], [0.0, 0.0, 10.0], 0.0)) {
                PopVehPlan::Drive { velocity, .. } => velocity[2],
                PopVehPlan::Warp { .. } => f32::NAN,
            }
        };
        assert!(run(false) < -0.1, "control presses the wheels down: {}", run(false));
        assert_eq!(run(true), 0.0, "up-only keeps the body's own vertical speed");
        // An owner that is higher (ramp, kerb) is still followed upwards.
        let mut sm = PopVehSmoother::default();
        sm.set_ground_pull_up_only(true);
        let PopVehPlan::Drive { velocity, .. } = sm.step(veh_in([0.0, 0.0, 10.6], [0.0, 8.0, 0.0], [0.0, 0.0, 10.0], 0.0)) else { panic!() };
        assert!(velocity[2] > 0.1);
    }

    #[test]
    fn bounded_follow_never_teleports() {
        let mut k = KinematicHold::default();
        let p = k.step_bounded([30.0, 0.0, 0.0], [0.0; 3], [0.0; 3], 0.0, STALL_FOLLOW_MAX_STEP_M).expect("p");
        assert!((p[0] - STALL_FOLLOW_MAX_STEP_M).abs() < 1e-4, "{p:?}");
        let mut q = p;
        for t in 1..200 {
            let n = k.step_bounded([30.0, 0.0, 0.0], [0.0; 3], q, f64::from(t) * 16.0, STALL_FOLLOW_MAX_STEP_M).expect("p");
            assert!(far3(n, q) <= STALL_FOLLOW_MAX_STEP_M + 1e-4);
            q = n;
        }
        assert!((q[0] - 30.0).abs() < 0.5, "{q:?}");
    }

    #[test]
    fn progress_watch_flags_a_body_that_does_not_follow() {
        let mut w = ProgressWatch::default();
        // Target drives 10 m/s; body stays still: stalled after one window.
        let mut stalled = false;
        for k in 0..=70 {
            let t = f64::from(k) * 16.0;
            stalled |= w.step([0.0; 3], [0.0, 10.0 * t as f32 / 1000.0, 0.0], t);
        }
        assert!(stalled, "{:?}", w.last);
        // Body follows at the same speed: never stalled.
        let mut w = ProgressWatch::default();
        for k in 0..=200 {
            let t = f64::from(k) * 16.0;
            let y = 10.0 * t as f32 / 1000.0;
            assert!(!w.step([0.0, y - 1.0, 0.0], [0.0, y, 0.0], t));
        }
        // A parked target never judges the body.
        let mut w = ProgressWatch::default();
        for k in 0..=200 {
            assert!(!w.step([0.0; 3], [20.0, 0.0, 0.0], f64::from(k) * 16.0));
        }
    }

    #[test]
    fn swept_clearance_blocks_a_path_through_a_car_that_the_destination_check_misses() {
        let car = [(Some(9usize), [5.0, 0.0, 0.0])];
        assert!(traffic_space_free([10.0, 0.0, 0.0], Some(1), &car), "destination alone is free");
        assert!(!traffic_path_free([0.0, 0.0, 0.0], [10.0, 0.0, 0.0], Some(1), &car));
        assert!(traffic_path_free([0.0, 4.0, 0.0], [10.0, 4.0, 0.0], Some(1), &car), "adjacent lane");
        assert!(traffic_path_free([0.0, 0.0, 6.0], [10.0, 0.0, 6.0], Some(1), &car), "deck above");
    }

    #[test]
    fn fresh_spawn_and_identity_adoption_use_the_current_place() {
        assert_eq!(fresh_spawn_target([0.0; 3], [12.0, 0.0, 0.0], true), Some([12.0, 0.0, 0.0]));
        assert_eq!(fresh_spawn_target([0.0; 3], [12.0, 0.0, 0.0], false), None);
        assert_eq!(fresh_spawn_target([0.0; 3], [1.0, 0.0, 0.0], true), None);
        // The captured case: same model, same number, 119 m apart.
        assert!(!id_adoption_in_place(Some([-318.0, 1640.6, 2.0]), [-344.6, 1308.5, 2.2]));
        assert!(id_adoption_in_place(Some([1.0, 2.0, 0.0]), [3.0, 2.0, 0.0]));
        assert!(!id_adoption_in_place(None, [0.0; 3]));
    }

    #[test]
    fn kinematic_hold_follows_the_owner_without_inventing_a_future() {
        let mut k = KinematicHold::default();
        // Body frozen 30 m behind a car driving at 10 m/s: one snap (beyond the glide snap), then glide.
        let p = k.step([30.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0; 3], 0.0).expect("pos");
        assert_eq!(p, [30.0, 0.0, 0.0]);
        let p = k.step([30.0, 0.0, 0.0], [10.0, 0.0, 0.0], p, 100.0).expect("pos");
        assert!((p[0] - 30.35).abs() < 1e-3, "{p:?}"); // 35 % of the 1 m lead
        // The slot never updates again: extrapolation stops at 250 ms (32.5 m), no further.
        let mut q = p;
        for t in 1..200 {
            q = k.step([30.0, 0.0, 0.0], [10.0, 0.0, 0.0], q, 100.0 + f64::from(t) * 16.0).expect("pos");
        }
        assert!((q[0] - 32.5).abs() < 0.01, "{q:?}");
        assert!(k.step([f32::NAN, 0.0, 0.0], [0.0; 3], q, 5_000.0).is_none());
    }

    fn veh_in(pos: Vec3, vel: Vec3, here: Vec3, now: f64) -> PopVehInput {
        PopVehInput {
            kind: VehicleKind::Ground,
            slot_pos: pos,
            slot_vel: vel,
            slot_rot: [0.0; 3],
            slot_steer_i8: 0,
            here,
            cur_vel: [0.0; 3],
            cur_rot: [0.0; 3],
            on_ground: true,
            now_ms: now,
        }
    }

    #[test]
    fn warp_after_a_stream_teleport_is_attributed_to_the_stream() {
        let mut sm = PopVehSmoother::default();
        let trail = WarpTrail::default();
        // 10 m/s along +Y, slots every 100 ms, the body follows exactly.
        for k in 0..20 {
            let y = k as f32;
            let _ = sm.step(veh_in([0.0, y, 0.0], [0.0, 10.0, 0.0], [0.0, y, 0.0], f64::from(k) * 100.0));
        }
        assert!(sm.stream_jump_m() < 1.0, "{}", sm.stream_jump_m());
        // The same identity reappears 235 m away (a replay wrap): the stream itself jumped.
        let _ = sm.step(veh_in([0.0, -215.0, 0.0], [0.0, 10.0, 0.0], [0.0, 20.0, 0.0], 2_000.0));
        assert!(sm.stream_jump_m() > 200.0);
        assert_eq!(trail.cause(sm.stream_jump_m(), 2_000.0), WarpCause::StreamJump);
    }

    #[test]
    fn warp_after_a_collision_hold_or_a_blocked_corridor_is_attributed_to_it() {
        let mut t = WarpTrail::default();
        assert_eq!(t.cause(0.0, 0.0), WarpCause::Lag);
        t.note(true, false, 1_000.0);
        assert_eq!(t.cause(0.0, 3_000.0), WarpCause::CollisionHold); // ongoing
        t.note(false, false, 6_000.0);
        assert_eq!(t.last_ms(6_000.0), (5_000.0, 0.0));
        assert_eq!(t.cause(0.0, 7_500.0), WarpCause::CollisionHold); // ended 1.5 s ago
        assert_eq!(t.cause(0.0, 8_500.0), WarpCause::Lag); // ended 2.5 s ago
        t.note(false, true, 9_000.0);
        t.note(false, false, 9_400.0);
        assert_eq!(t.cause(0.0, 9_500.0), WarpCause::Blocked);
        assert_eq!(t.cause(30.0, 9_500.0), WarpCause::StreamJump);
    }

    fn ent(tag: u64, model_hash: u64, parked_at_ms: f64) -> DormantEntity {
        DormantEntity {
            record: (0x20000 + tag) as usize,
            id: [tag, 1],
            model_hash,
            kind_code: 0,
            is_vehicle: false,
            parked_at_ms,
        }
    }

    #[test]
    fn recycle_pool_reuses_matching_model_and_enforces_caps_and_ttl() {
        let mut pool = EntityRecyclePool::default();
        let healthy = HealthGate { ped_pool_pct: 30, veh_pool_pct: 30, alloc_frag_pct: 20, alloc_list_ok: true };

        pool.park_ped(ent(1, 0xaaaa, 1_000.0));
        pool.park_ped(ent(2, 0xbbbb, 1_100.0));
        assert_eq!(pool.dormant_ped_count(), 2);

        // Cache hit on matching model_hash.
        let hit = pool.acquire_ped(0xbbbb).expect("reuse hit");
        assert_eq!(hit.id[0], 2);
        assert_eq!(pool.reuse_hits(), 1);
        assert_eq!(pool.dormant_ped_count(), 1);
        assert!(pool.acquire_ped(0xcccc).is_none());

        // Exceeding MAX_DORMANT_VEHS (8) pushes oldest to paced destroy queue.
        for i in 0..10u64 {
            pool.park_veh(ent(100 + i, 0x5000 + i, 2_000.0));
        }
        assert_eq!(pool.dormant_veh_count(), MAX_DORMANT_VEHS);
        assert_eq!(pool.pending_evictions(), 2);

        // True Destroy is paced to <= 1 per 250 ms.
        let d1 = pool.poll_next_destroy(healthy, 2_100.0).expect("first destroy");
        assert_eq!(d1.id[0], 100);
        assert!(pool.poll_next_destroy(healthy, 2_200.0).is_none(), "paced < 250 ms");
        let d2 = pool.poll_next_destroy(healthy, 2_350.0).expect("second destroy at +250 ms");
        assert_eq!(d2.id[0], 101);

        // TTL expiry after 45 s moves old dormant ped to destroy queue.
        let d3 = pool.poll_next_destroy(healthy, 1_000.0 + DORMANT_TTL_MS).expect("expired ped");
        assert_eq!(d3.id[0], 1);
    }

    #[test]
    fn watermarks_halt_spawns_at_75_percent_and_pace_cache_misses() {
        let mut pool = EntityRecyclePool::default();
        let ok = HealthGate { ped_pool_pct: 74, veh_pool_pct: 74, alloc_frag_pct: 74, alloc_list_ok: true };
        assert!(ok.allows_new_spawn());
        assert!(pool.take_ped_spawn_slot(ok, 1_000.0));
        assert!(!pool.take_ped_spawn_slot(ok, 1_100.0), "ped spawn paced 250 ms");
        assert!(pool.take_ped_spawn_slot(ok, 1_250.0));

        assert!(pool.take_veh_spawn_slot(ok, 1_000.0));
        assert!(!pool.take_veh_spawn_slot(ok, 1_300.0), "veh spawn paced 350 ms");
        assert!(pool.take_veh_spawn_slot(ok, 1_350.0));

        // 75% on any pool or allocator fragmentation halts new spawns immediately.
        assert!(!HealthGate { ped_pool_pct: 75, ..ok }.allows_new_spawn());
        assert!(!HealthGate { veh_pool_pct: 75, ..ok }.allows_new_spawn());
        assert!(!HealthGate { alloc_frag_pct: 75, ..ok }.allows_new_spawn());
        assert!(!HealthGate { alloc_list_ok: false, ..ok }.allows_new_spawn());
        assert!(!pool.take_ped_spawn_slot(HealthGate { alloc_frag_pct: 75, ..ok }, 5_000.0));
    }

    #[test]
    fn progressive_density_and_cop_suppression_restore_cleanly() {
        // Solo / Owner / Feature-Off always keep full 1.0 native density.
        // Hard suppression: disconnected never; open world off on every client;
        // shared cell only on the non-owner (from frame 0); solo never.
        assert!(!should_suppress_local_ambient(false, false, false, false));
        assert!(!should_suppress_local_ambient(false, true, false, false));
        assert!(should_suppress_local_ambient(true, false, false, false));
        assert!(should_suppress_local_ambient(true, false, true, true));
        assert!(!should_suppress_local_ambient(true, true, true, false));
        assert!(!should_suppress_local_ambient(true, true, false, true));
        assert!(should_suppress_local_ambient(true, true, false, false));
        // Only the title's random ambient population types (1..=6 on build 1.0.2.1) are ever swept.
        assert!(!is_ambient_population(0), "unknown");
        for t in 1..=6 {
            assert!(is_ambient_population(t));
        }
        assert!(!is_ambient_population(7), "permanent (story characters)");
        assert!(!is_ambient_population(8), "mission / script-created");
        assert!(!is_ambient_population(9), "replay");
        assert!(!is_ambient_population(u32::MAX));
        assert!(ambient_sweep_due(f64::MIN, 0.0), "first pass at once");
        assert!(!ambient_sweep_due(1_000.0, 1_000.0 + AMBIENT_SWEEP_EVERY_MS - 1.0));
        assert!(ambient_sweep_due(1_000.0, 1_000.0 + AMBIENT_SWEEP_EVERY_MS));

        assert_eq!(ambient_density_multiplier(false, false, false, 10), 1.0);
        assert_eq!(ambient_density_multiplier(true, true, false, 10), 1.0);
        assert_eq!(ambient_density_multiplier(true, false, true, 10), 1.0);
        // Non-owner progressive step-down: 0 -> 1.0, 1..=2 -> 0.25, >=3 -> 0.0.
        assert_eq!(ambient_density_multiplier(true, false, false, 0), 1.0);
        assert_eq!(ambient_density_multiplier(true, false, false, 1), 0.25);
        assert_eq!(ambient_density_multiplier(true, false, false, 2), 0.25);
        assert_eq!(ambient_density_multiplier(true, false, false, 3), 0.0);

        // Cop suppression is unconditional on Mirror in a shared cell (never waits on mirror count).
        assert!(!should_suppress_local_cops(true, true, true, false, 2));
        assert!(!should_suppress_local_cops(true, true, false, true, 2));
        assert!(!should_suppress_local_cops(true, false, false, false, 2));
        assert!(should_suppress_local_cops(true, true, false, false, 0));
        assert!(should_suppress_local_cops(true, true, false, false, 1));

        assert_eq!(holding_anchor([10.0, 20.0, 30.0]), [10.0, 20.0, 1830.0]);
        assert_eq!(holding_anchor([10.0, 20.0, -180.0]), [10.0, 20.0, 1800.0]);

        // AmbientSuppressionGate engages suppression immediately (0 ms delay so Mirror never
        // leaks local ambient cars), debounces release across 3.5 s to absorb cell-seam bounces,
        // and restores instantly on disconnect.
        let mut gate = AmbientSuppressionGate::default();
        assert!(gate.step(true, true, 1_000.0), "frame-0 suppression applies immediately");
        assert!(gate.step(true, false, 2_000.0), "brief cell-seam flip absorbed");
        assert!(gate.step(true, false, 4_000.0), "still inside 3.5 s release dwell");
        assert!(gate.step(true, true, 4_200.0), "bouncing back resets pending dwell");
        assert!(gate.step(true, false, 5_000.0), "new release dwell starts fresh");
        assert!(!gate.step(true, false, 8_500.0), "sustained >= 3.5 s release commits");
        assert!(gate.step(true, true, 12_100.0), "re-entering Mirror suppresses immediately");
        assert!(!gate.step(false, true, 12_200.0), "disconnect restores immediately");

        // Owner 1:1 vehicle density cap + lively walking-pedestrian floor.
        assert_eq!(owner_density_multiplier(0, 0), 0.0);
        assert_eq!(owner_density_multiplier(0, 12), 0.65);
        assert_eq!(owner_density_multiplier(8, 12), 0.65);
        assert_eq!(owner_density_multiplier(9, 12), 0.35);
        assert_eq!(owner_density_multiplier(11, 12), 0.35);
        assert_eq!(owner_density_multiplier(12, 12), 0.0);
        assert_eq!(owner_density_multiplier(20, 12), 0.0);
        assert_eq!(reserved_foot_ped_quota(12), 6);
        assert_eq!(reserved_foot_ped_quota(24), 12);
        assert!(owner_ped_density_multiplier(0, 12) >= 0.85);
        assert!(owner_ped_density_multiplier(12, 12) >= 0.45);
        assert!(owner_ped_density_multiplier(30, 12) > 0.0);
        assert!(owner_surplus_sweep_due(f64::MIN, 0.0));
        assert!(!owner_surplus_sweep_due(1_000.0, 1_000.0 + OWNER_SURPLUS_SWEEP_EVERY_MS - 1.0));
        assert!(owner_surplus_sweep_due(1_000.0, 1_000.0 + OWNER_SURPLUS_SWEEP_EVERY_MS));
    }

    #[test]
    fn traffic_clearance_respects_decks_previous_requests_and_self() {
        let id = Some(7usize);
        let pos = [0.0, 0.0, 2.0];
        let busy = [(id, pos), (None, [8.0, 0.0, 2.0])];
        assert!(!traffic_space_free(pos, None, &busy));
        assert!(traffic_space_free(pos, id, &busy));
        assert!(!traffic_space_free([7.5, 0.0, 2.0], id, &busy));
        assert!(traffic_space_free([0.0, 0.0, 6.0], None, &busy));
        assert!(traffic_space_free([3.5, 0.0, 2.0], None, &busy));
        assert!(!traffic_space_free([f32::NAN; 3], None, &busy));
    }

    #[test]
    fn parked_position_drift_is_corrected_at_walking_speed() {
        let mut sm = PopVehSmoother::default();
        let mut current = [0.0; 3];
        for tick in 1..=90 {
            let plan = sm.step(PopVehInput {
                kind: VehicleKind::Ground,
                slot_pos: [12.0, 0.0, 0.0],
                slot_vel: [0.0; 3],
                slot_rot: [0.0; 3],
                slot_steer_i8: 0,
                here: [0.0; 3],
                cur_vel: current,
                cur_rot: [0.0; 3],
                on_ground: true,
                now_ms: f64::from(tick) * 16.0,
            });
            let PopVehPlan::Drive { velocity, .. } = plan else { panic!("parked car warped") };
            assert!(velocity[0] > 0.0 && velocity[0] <= 1.501);
            current = velocity;
        }
    }

    #[test]
    fn stopped_traffic_does_not_accelerate_through_a_blocker() {
        let request = [0.0, 10.0, 0.0];
        let blocked = |other| traffic_push_blocked([0.0; 3], [0.0; 3], request, Some(1), &[(Some(2), other)]);
        assert!(blocked([0.5, 3.8, 0.0]));
        assert!(!blocked([0.0, -3.0, 0.0]));
        assert!(!blocked([3.2, 1.0, 0.0]));
        assert!(!blocked([0.0, 2.0, 4.0]));
        let front = [(Some(2), [0.0, 3.0, 0.0])];
        assert!(!traffic_push_blocked([0.0; 3], request, [0.0, 1.0, 0.0], Some(1), &front));
        assert!(!traffic_push_blocked([0.0; 3], [0.0; 3], request, Some(2), &front));
    }

    #[test]
    fn missing_seat_retries_are_paced_and_never_steal_a_seat() {
        assert!(!seat_retry_due(Some([3, 0]), 600.0, 500.0));
        assert!(!seat_retry_due(None, 499.0, 500.0));
        assert!(seat_retry_due(None, 500.0, 500.0));
    }

    #[test]
    fn pop_veh_smoother_cruises_without_warps_preserves_grounded_vz_and_respects_sustained_warp() {
        let mut sm = PopVehSmoother::default();
        let mut here = [0.0, 0.0, 10.0];
        let mut cur_vel = [0.0, 15.0, -0.42];
        let mut cur_rot = [0.02, -0.01, 0.03]; // ~1.7° yaw diff (< 3.5° straight deadband)

        // Simulate 2 seconds of 60 Hz script ticks against 20 ms IPC updates (cruising North at 15 m/s).
        let mut slot_pos = [0.0, 0.2, 10.15];
        for tick in 0..120u32 {
            let now_ms = 1_000.0 + f64::from(tick) * 16.666;
            if tick % 2 == 0 {
                slot_pos[1] = 0.2 + 15.0 * ((now_ms - 1_000.0) as f32 / 1000.0);
            }
            let plan = sm.step(PopVehInput {
                kind: VehicleKind::Ground,
                slot_pos,
                slot_vel: [0.0, 15.0, 0.0],
                slot_rot: [0.0, 0.0, 0.0],
                slot_steer_i8: 0,
                here,
                cur_vel,
                cur_rot,
                on_ground: true,
                now_ms,
            });
            match plan {
                PopVehPlan::Drive { velocity, steer_bias, handbrake, rotation } => {
                    assert!(!handbrake);
                    // |dz| = 0.15 m < 0.45 m -> live cur_vel[2] (-0.42) preserved untouched!
                    assert!((velocity[2] - (-0.42)).abs() < 1e-5, "must preserve live vz: {}", velocity[2]);
                    // Rolling straight within < 3.5° deadband -> zero heading write jitter!
                    if tick < 4 {
                        assert_eq!(rotation, RotationPlan::Nothing);
                    }
                    assert!(steer_bias.abs() < 0.25);
                    cur_vel = velocity;
                    here[0] += cur_vel[0] * (1.0 / 60.0);
                    here[1] += cur_vel[1] * (1.0 / 60.0);
                    if let RotationPlan::Heading(h) = rotation {
                        cur_rot[2] = h;
                    }
                }
                PopVehPlan::Warp { .. } => panic!("normal driving must NEVER warp (tick {tick})"),
            }
        }
        assert!((here[1] - slot_pos[1]).abs() < 0.6, "converged smoothly: here={here:?} slot={slot_pos:?}");

        // Transient spike above warp threshold (34 + 15*0.9 = 47.5 m) for < 800 ms does NOT warp.
        let far_pos = [0.0, here[1] + 60.0, 10.0];
        let p_spike = sm.step(PopVehInput {
            kind: VehicleKind::Ground,
            slot_pos: far_pos,
            slot_vel: [0.0, 15.0, 0.0],
            slot_rot: [0.0, 0.0, 0.0],
            slot_steer_i8: 0,
            here,
            cur_vel,
            cur_rot,
            on_ground: true,
            now_ms: 4_000.0,
        });
        assert!(matches!(p_spike, PopVehPlan::Drive { .. }), "single-frame spike < 800 ms must not warp");

        let p_still_short = sm.step(PopVehInput {
            kind: VehicleKind::Ground,
            slot_pos: far_pos,
            slot_vel: [0.0, 15.0, 0.0],
            slot_rot: [0.0, 0.0, 0.0],
            slot_steer_i8: 0,
            here,
            cur_vel,
            cur_rot,
            on_ground: true,
            now_ms: 4_700.0,
        });
        assert!(matches!(p_still_short, PopVehPlan::Drive { .. }), "700 ms sustained < 800 ms must not warp");

        // Sustained >= 800 ms above speed-scaled limit triggers clean recovery warp.
        let p_warped = sm.step(PopVehInput {
            kind: VehicleKind::Ground,
            slot_pos: far_pos,
            slot_vel: [0.0, 15.0, 0.0],
            slot_rot: [0.0, 0.0, 0.0],
            slot_steer_i8: 0,
            here,
            cur_vel,
            cur_rot,
            on_ground: true,
            now_ms: 4_810.0,
        });
        assert!(matches!(p_warped, PopVehPlan::Warp { .. }), ">= 800 ms sustained error triggers warp");
    }

    #[test]
    fn pop_veh_smoother_extrapolates_at_most_one_25_ms_ipc_tick() {
        assert_eq!(POP_VEH_INTRA_MAX_MS, 25.0);
        let mut sm = PopVehSmoother::default();
        let input = |now_ms: f64| PopVehInput {
            kind: VehicleKind::Ground,
            slot_pos: [0.0, 0.0, 10.0],
            slot_vel: [0.0, 12.0, 0.0],
            slot_rot: [0.0; 3],
            slot_steer_i8: 0,
            // Far past the warp limit so the plan reports the target it would snap to.
            here: [0.0, -200.0, 10.0],
            cur_vel: [0.0; 3],
            cur_rot: [0.0; 3],
            on_ground: true,
            now_ms,
        };
        // The slot stops changing (the client stalled): 900 ms later the target is the slot
        // plus one 25 ms bridge (0.3 m at 12 m/s), never 120 ms (1.44 m) of stacked guessing.
        assert!(matches!(sm.step(input(1_000.0)), PopVehPlan::Drive { .. }));
        match sm.step(input(1_900.0)) {
            PopVehPlan::Warp { pos, .. } => {
                assert!((pos[1] - 0.3).abs() < 1e-4, "bridged {:.4} m", pos[1]);
            }
            other => panic!("expected the sustained warp, got {other:?}"),
        }
        // The catch-up boost converges to (and never exceeds) the owner's speed + 20 m/s.
        let mut sm = PopVehSmoother::default();
        let mut velocity = [0.0, 12.0, 0.0];
        for i in 0..90u32 {
            let lagging = PopVehInput { here: [0.0, -30.0, 10.0], cur_vel: velocity, ..input(1_000.0 + f64::from(i) * 16.0) };
            let PopVehPlan::Drive { velocity: v, .. } = sm.step(lagging) else { panic!("30 m behind still drives") };
            velocity = v;
        }
        assert!(velocity[1] > 12.0 + POP_VEH_CATCHUP_CAP_MPS - 0.5, "{velocity:?}");
        assert!(velocity[1] <= 12.0 + POP_VEH_CATCHUP_CAP_MPS + 1e-3, "{velocity:?}");
    }

    #[test]
    fn pop_ped_smoother_paces_retasks_stands_still_once_and_protects_combat_and_seated_peds() {
        let mut sm = PopPedSmoother::default();

        // 1. Seated ped never emits on-foot tasks or warps even if coordinates differ.
        assert_eq!(
            sm.step(PopPedInput {
                slot_pos: [100.0, 100.0, 5.0],
                slot_vel: [12.0, 0.0, 0.0],
                slot_heading: 1.0,
                in_vehicle: true,
                aggressive: true,
                fleeing: false,
                here: [0.0, 0.0, 5.0],
                cur_heading: 0.0,
                now_ms: 1_000.0,
            }),
            PopPedPlan::Seated
        );

        // 2. Ambient walking ped (1.4 m/s North): first tick retasks with 1.2 m min lead & blend 1.0,
        //    next 450 ms holds without task spam, then retasks at +500 ms or > 22° turn or pace change.
        let first = sm.step(PopPedInput {
            slot_pos: [0.0, 10.0, 1.0],
            slot_vel: [0.0, 1.4, 0.0],
            slot_heading: 0.0,
            in_vehicle: false,
            aggressive: false,
            fleeing: false,
            here: [0.0, 9.8, 1.0],
            cur_heading: 0.0,
            now_ms: 2_000.0,
        });
        match first {
            PopPedPlan::Move { goal, blend_ratio, retask, .. } => {
                assert!(retask);
                assert_eq!(blend_ratio, 1.0);
                // 1.4 * 0.75 = 1.05 -> clamped up to min lead 1.2 m!
                assert!((goal[1] - 11.2).abs() < 1e-4, "aimed ahead by min lead 1.2 m: {goal:?}");
            }
            other => panic!("expected Move, got {other:?}"),
        }

        // 200 ms later, same heading & walk pace -> retask == false (no task reset!).
        let mid = sm.step(PopPedInput {
            slot_pos: [0.0, 10.28, 1.0],
            slot_vel: [0.0, 1.4, 0.0],
            slot_heading: 0.0,
            in_vehicle: false,
            aggressive: false,
            fleeing: false,
            here: [0.0, 10.1, 1.0],
            cur_heading: 0.0,
            now_ms: 2_200.0,
        });
        assert!(matches!(mid, PopPedPlan::Move { blend_ratio: 1.0, retask: false, .. }));

        // Sharp > 22° turn (heading East, vx = 1.4) at +250 ms triggers immediate retask.
        let turned = sm.step(PopPedInput {
            slot_pos: [0.2, 10.35, 1.0],
            slot_vel: [1.4, 0.0, 0.0],
            slot_heading: 4.71,
            in_vehicle: false,
            aggressive: false,
            fleeing: false,
            here: [0.1, 10.3, 1.0],
            cur_heading: 0.0,
            now_ms: 2_250.0,
        });
        assert!(matches!(turned, PopPedPlan::Move { blend_ratio: 1.0, retask: true, .. }));

        // Transition to sprint (6.0 m/s) immediately retasks with blend_ratio 3.0 and lead = 6.0 * 0.75 = 4.5 m.
        let sprint = sm.step(PopPedInput {
            slot_pos: [1.0, 10.35, 1.0],
            slot_vel: [6.0, 0.0, 0.0],
            slot_heading: 4.71,
            in_vehicle: false,
            aggressive: false,
            fleeing: true,
            here: [0.8, 10.35, 1.0],
            cur_heading: 4.71,
            now_ms: 2_300.0,
        });
        match sprint {
            PopPedPlan::Move { goal, blend_ratio, retask, .. } => {
                assert!(retask);
                assert_eq!(blend_ratio, 3.0);
                assert!((goal[0] - 5.5).abs() < 1e-3, "sprint lead 4.5 m ahead: {goal:?}");
            }
            other => panic!("expected sprint Move, got {other:?}"),
        }

        // Stopping within 0.5 m issues StandStill ONCE, then Hold.
        let stop1 = sm.step(PopPedInput {
            slot_pos: [2.0, 10.35, 1.0],
            slot_vel: [0.0, 0.0, 0.0],
            slot_heading: 1.0,
            in_vehicle: false,
            aggressive: false,
            fleeing: false,
            here: [1.8, 10.35, 1.0],
            cur_heading: 1.0,
            now_ms: 3_000.0,
        });
        assert!(matches!(stop1, PopPedPlan::StandStill { .. }));
        let stop2 = sm.step(PopPedInput {
            slot_pos: [2.0, 10.35, 1.0],
            slot_vel: [0.0, 0.0, 0.0],
            slot_heading: 1.0,
            in_vehicle: false,
            aggressive: false,
            fleeing: false,
            here: [1.8, 10.35, 1.0],
            cur_heading: 1.0,
            now_ms: 3_050.0,
        });
        assert_eq!(stop2, PopPedPlan::Hold);

        // 3. Hostile / Police combat ped: untouched local combat <= 8 m, soft-correct 8..22 m, warp > 22 m.
        let mut csm = PopPedSmoother::default();
        let c_close = csm.step(PopPedInput {
            slot_pos: [10.0, 0.0, 0.0],
            slot_vel: [0.0, 0.0, 0.0],
            slot_heading: 0.0,
            in_vehicle: false,
            aggressive: true,
            fleeing: false,
            here: [4.0, 0.0, 0.0], // 6 m gap (<= 8 m)
            cur_heading: 0.0,
            now_ms: 5_000.0,
        });
        assert_eq!(c_close, PopPedPlan::Combat { issue_combat: true });
        let c_close2 = csm.step(PopPedInput {
            slot_pos: [10.0, 0.0, 0.0],
            slot_vel: [0.0, 0.0, 0.0],
            slot_heading: 0.0,
            in_vehicle: false,
            aggressive: true,
            fleeing: false,
            here: [4.0, 0.0, 0.0],
            cur_heading: 0.0,
            now_ms: 5_100.0,
        });
        assert_eq!(c_close2, PopPedPlan::Combat { issue_combat: false });

        let c_soft = csm.step(PopPedInput {
            slot_pos: [20.0, 0.0, 0.0],
            slot_vel: [2.0, 0.0, 0.0],
            slot_heading: 0.0,
            in_vehicle: false,
            aggressive: true,
            fleeing: false,
            here: [8.0, 0.0, 0.0], // 12 m gap (> 8 m, <= 22 m)
            cur_heading: 0.0,
            now_ms: 5_200.0,
        });
        assert!(matches!(c_soft, PopPedPlan::Move { retask: true, .. }));

        let c_warp = csm.step(PopPedInput {
            slot_pos: [40.0, 0.0, 0.0],
            slot_vel: [0.0, 0.0, 0.0],
            slot_heading: 0.0,
            in_vehicle: false,
            aggressive: true,
            fleeing: false,
            here: [8.0, 0.0, 0.0], // 32 m gap (> 22 m)
            cur_heading: 0.0,
            now_ms: 5_300.0,
        });
        assert!(matches!(c_warp, PopPedPlan::Warp { .. }));
    }

    #[test]
    fn parked_vs_occupied_street_vehicle_flags_and_ped_goal_deadband() {
        // Empty parked street car: engine OFF, handbrake ON.
        let parked = street_vehicle_flags(false, false, 0.0, 0.0, false);
        assert_eq!(parked & vflag::ENGINE_ON, 0, "empty parked car must keep engine OFF");
        assert_ne!(parked & vflag::HANDBRAKE, 0, "empty parked car must set HANDBRAKE");

        // Occupied traffic car: engine ON, handbrake OFF.
        let occupied = street_vehicle_flags(true, false, 0.25, 8.0, false);
        assert_ne!(occupied & vflag::ENGINE_ON, 0, "occupied car must set ENGINE_ON");
        assert_eq!(occupied & vflag::HANDBRAKE, 0);
        assert_ne!(occupied & vflag::BRAKE_LIGHTS, 0);

        // Unoccupied police car with active siren: engine ON + SIRENS + POLICE_UNIT + HANDBRAKE.
        let siren_cop = street_vehicle_flags(false, true, 0.0, 0.0, true);
        assert_ne!(siren_cop & vflag::ENGINE_ON, 0);
        assert_ne!(siren_cop & vflag::SIRENS, 0);
        assert_ne!(siren_cop & vflag::POLICE_UNIT, 0);
        assert_ne!(siren_cop & vflag::MISSION_LOCKED, 0);

        // Multi-anchor distance picks closest of local player vs distant Bot stand-in.
        let anchors = [[0.0, 0.0, 0.0], [120.0, 0.0, 0.0]];
        assert_eq!(min_anchor_distance([110.0, 0.0, 0.0], &anchors), Some(10.0));
        assert_eq!(min_anchor_distance([110.0, 0.0, 0.0], &[]), None);

        // Ped retask deadband: < 0.55 m goal shift after 600 ms does NOT re-issue TaskGoStraightToCoord.
        let mut psm = PopPedSmoother::default();
        let m0 = psm.step(PopPedInput {
            slot_pos: [0.0, 10.0, 1.0],
            slot_vel: [0.0, 0.5, 0.0],
            slot_heading: 0.0,
            in_vehicle: false,
            aggressive: false,
            fleeing: false,
            here: [0.0, 9.8, 1.0],
            cur_heading: 0.0,
            now_ms: 1_000.0,
        });
        assert!(matches!(m0, PopPedPlan::Move { retask: true, .. }));
        let m1 = psm.step(PopPedInput {
            slot_pos: [0.0, 10.30, 1.0], // goal moved 0.30 m < 0.55 m deadband
            slot_vel: [0.0, 0.5, 0.0],
            slot_heading: 0.0,
            in_vehicle: false,
            aggressive: false,
            fleeing: false,
            here: [0.0, 10.1, 1.0],
            cur_heading: 0.0,
            now_ms: 1_650.0,
        });
        assert!(matches!(m1, PopPedPlan::Move { retask: false, .. }), "must skip retask when goal moved < 0.55 m");

        // Boat Z wave riding: |dz| < 0.75 m preserves live water buoyancy without slamming Z.
        let mut bsm = PopVehSmoother::default();
        let bp = bsm.step(PopVehInput {
            kind: VehicleKind::Boat,
            slot_pos: [0.0, 20.0, 1.4],
            slot_vel: [0.0, 8.0, 0.0],
            slot_rot: [0.0, 0.0, 0.0],
            slot_steer_i8: 0,
            here: [0.0, 19.8, 1.0], // dz = 0.40 m < 0.75 m
            cur_vel: [0.0, 8.0, 0.28],
            cur_rot: [0.0, 0.0, 0.0],
            on_ground: false,
            now_ms: 2_000.0,
        });
        match bp {
            PopVehPlan::Drive { velocity, .. } => {
                assert!((velocity[2] - 0.28).abs() < 1e-5, "boat wave vz preserved: {}", velocity[2]);
            }
            other => panic!("expected Drive, got {other:?}"),
        }
    }

    #[test]
    fn ambient_sweep_tracker_dedups_prunes_by_pool_and_handles_slot_reuse() {
        let mut tracker = AmbientSweepTracker::default();
        let v1: SweepEntityKey = (0x1_0000, 0x0004_0001);
        let p1: SweepEntityKey = (0x2_0000, 0x0006_0001);
        let p2: SweepEntityKey = (0x2_0400, 0x0006_0002);

        tracker.begin_pass();
        assert_eq!(tracker.observe_tracked_veh(v1), None);
        tracker.track_veh(v1, SweepTrackKind::Queued);
        tracker.track_ped(p1, SweepTrackKind::AlreadyPending);
        tracker.track_ped(p2, SweepTrackKind::NotDestroyable);
        tracker.finish_pass(true, true);
        assert_eq!(tracker.tracked_veh_count(), 1);
        assert_eq!(tracker.tracked_ped_count(), 2);

        // Pass 2: v1 still alive, vehicles saturate budget so peds are NOT scanned ->
        // peds must NOT be pruned prematurely when `scanned_peds == false`.
        tracker.begin_pass();
        assert_eq!(tracker.observe_tracked_veh(v1), Some(SweepTrackKind::Queued));
        tracker.finish_pass(true, false);
        assert_eq!(tracker.tracked_veh_count(), 1);
        assert_eq!(tracker.tracked_ped_count(), 2);

        // Pass 3: v1 freed and slot reused with a new entity_num -> new entity_num is NOT suppressed
        // and old v1 is evicted on finish_pass; p1 freed while p2 remains live.
        let v1_reused: SweepEntityKey = (0x1_0000, 0x0104_0001);
        tracker.begin_pass();
        assert_eq!(tracker.observe_tracked_veh(v1_reused), None);
        assert_eq!(tracker.observe_tracked_ped(p2), Some(SweepTrackKind::NotDestroyable));
        tracker.finish_pass(true, true);
        assert_eq!(tracker.tracked_veh_count(), 0);
        assert_eq!(tracker.tracked_ped_count(), 1);

        // Reset clears both pools completely.
        tracker.reset();
        assert_eq!(tracker.tracked_veh_count(), 0);
        assert_eq!(tracker.tracked_ped_count(), 0);
    }

    #[test]
    fn ambient_sweep_policies_protect_story_mission_and_non_ambient_entities() {
        // Normal ambient vehicles (pop_type 1..=6) are sweepable outside mission or non-mission.
        assert!(can_sweep_ambient_vehicle(4, false, false, false, false));
        assert!(can_sweep_ambient_vehicle(6, true, false, false, true));
        // Mission vehicle during active mission is NEVER sweepable — even near an orphaned ask!
        assert!(!can_sweep_ambient_vehicle(8, true, true, true, false));
        assert!(!can_sweep_ambient_vehicle(4, true, true, true, false));
        // Permanent story vehicle (pop_type 7) is NEVER sweepable — even near an orphaned ask!
        assert!(!can_sweep_ambient_vehicle(7, false, false, true, false));
        // Orphaned async VehicleAsk may ONLY reap an empty pop_type 8 shell outside missions.
        assert!(can_sweep_ambient_vehicle(8, false, false, true, false));
        assert!(!can_sweep_ambient_vehicle(8, false, false, true, true), "occupied pop_type 8 is preserved");
        assert!(!can_sweep_ambient_vehicle(8, false, false, false, false), "non-orphan pop_type 8 is preserved");

        // Occupants & on-foot peds: players, protected peds, permanent/mission peds are always kept.
        assert!(can_sweep_ambient_occupant(false, false, 6, false, false));
        assert!(!can_sweep_ambient_occupant(true, false, 6, false, false));
        assert!(!can_sweep_ambient_occupant(false, true, 6, false, false));
        assert!(!can_sweep_ambient_occupant(false, false, 7, false, false));
        assert!(!can_sweep_ambient_occupant(false, false, 8, false, false));
        assert!(!can_sweep_ambient_occupant(false, false, 6, true, true));

        assert!(can_sweep_ambient_ped(false, false, 6, false, false, false));
        assert!(!can_sweep_ambient_ped(false, false, 6, false, false, true));
        assert!(!can_sweep_ambient_ped(true, false, 6, false, false, false));
        assert!(!can_sweep_ambient_ped(false, true, 6, false, false, false));
        assert!(!can_sweep_ambient_ped(false, false, 7, false, false, false));
        assert!(!can_sweep_ambient_ped(false, false, 6, true, true, false));
    }

    #[test]
    fn owner_promotion_restores_immediately_while_cross_cell_seam_retains_dwell_without_sweeping() {
        let mirror_cell = ZoneControlState { cell_x: 16, cell_y: 12, owner_id: 2, is_owner: 0, solo: 0, profile: 1, ..Default::default() };
        let same_cell_owner = ZoneControlState { cell_x: 16, cell_y: 12, owner_id: 1, is_owner: 1, solo: 0, profile: 1, ..Default::default() };
        let other_cell_owner = ZoneControlState { cell_x: 17, cell_y: 12, owner_id: 1, is_owner: 1, solo: 0, profile: 1, ..Default::default() };

        assert!(is_same_cell_owner_promotion(mirror_cell, same_cell_owner, true));
        assert!(!is_same_cell_owner_promotion(mirror_cell, same_cell_owner, false));
        assert!(!is_same_cell_owner_promotion(mirror_cell, other_cell_owner, true));

        // Same-cell promotion releases road suppression on the exact same tick (0 ms).
        let mut gate_same = AmbientSuppressionGate::default();
        assert!(gate_same.step_with_release(true, true, false, 187_684.0));
        assert!(!gate_same.step_with_release(true, false, true, 203_692.0));

        // Cross-cell seam crossing keeps 3.5 s road suppression debounce, while sweeping stops at 0 ms!
        let mut gate_seam = AmbientSuppressionGate::default();
        assert!(gate_seam.step_with_release(true, true, false, 187_684.0));
        let suppress = gate_seam.step_with_release(true, false, false, 203_692.0);
        assert!(suppress, "cross-cell release still debounces road population for 3.5 s");
        assert!(
            !should_run_ambient_sweep(suppress, false, false),
            "active sweeper must stop immediately once !want_suppress"
        );
        assert!(should_run_ambient_sweep(true, true, false));
        assert!(!should_run_ambient_sweep(true, true, true));

        // Pool-pressure-aware Owner ped density uses verified 65%/75% watermarks without breaking <65%.
        assert_eq!(owner_ped_density_with_pressure(4, 6, POOL_PCT_UNKNOWN), 0.90);
        assert_eq!(owner_ped_density_with_pressure(11, 6, 50), 0.50);
        assert_eq!(owner_ped_density_with_pressure(11, 6, POP_EVICT_EARLY_PCT), 0.20);
        assert_eq!(owner_ped_density_with_pressure(0, 6, POP_WATERMARK_HALT_PCT), 0.0);

        // SweepTotals milestone triggers on real queued counts only, never on skipped/pending counts.
        let mut totals = SweepTotals::default();
        assert!(!totals.record_pass(SweepPassCounts { already_pending: 12, not_destroyable: 4, redundant_skipped: 50, ..Default::default() }));
        assert!(totals.record_pass(SweepPassCounts { attempted: 3, queued: 3, ..Default::default() }));
        assert!(!totals.record_pass(SweepPassCounts { attempted: 5, queued: 5, redundant_skipped: 20, ..Default::default() }));
        assert!(totals.record_pass(SweepPassCounts { attempted: 95, queued: 95, ..Default::default() }));
        assert_eq!(totals.queued, 103);
        assert_eq!(totals.already_pending, 12);
        assert_eq!(totals.not_destroyable, 4);
        assert_eq!(totals.redundant_skipped, 70);
    }

    #[test]
    fn delete_ledger_blocks_double_destroy_within_cooldown_and_pool_deduplicates_handles() {
        let mut ledger = DeleteLedger::default();
        let key = (0x1234_0000usize, 0x00ab_cdefu32);
        let handle: Entity = [0x1111, 0x2222];

        assert!(ledger.try_claim(Some(key), Some(handle), 1_000.0));
        // Duplicate key OR duplicate script handle within 10 s is suppressed.
        assert!(!ledger.try_claim(Some(key), None, 2_500.0));
        assert!(!ledger.try_claim(None, Some(handle), 9_999.0));
        assert_eq!(ledger.suppressed_duplicates(), 2);

        // Once cooldown (>= 10 s) expires, the slot may be claimed again cleanly.
        assert!(ledger.try_claim(Some(key), Some(handle), 11_000.0));
        assert_eq!(ledger.suppressed_duplicates(), 2);

        // EntityRecyclePool ignores duplicate parking / eviction of the same handle.
        let mut pool = EntityRecyclePool::default();
        let e = ent(77, 0x5555, 1_000.0);
        pool.park_ped(e);
        pool.park_ped(e);
        pool.schedule_destroy(e);
        assert_eq!(pool.dormant_ped_count(), 1);
        assert_eq!(pool.pending_evictions(), 0);
    }

    #[test]
    fn sweep_breakdown_and_cop_reassertion_track_wanted_and_script_rotations() {
        let mut pass = SweepPassCounts::default();
        pass.record_queued(true, true, 35.0, 5);
        pass.record_queued(false, true, 42.0, 6);
        pass.record_queued(false, false, 140.0, 4);
        let mut win = SweepTotals::default();
        assert!(win.record_pass(pass));
        assert_eq!(win.queued, 3);
        assert_eq!(win.vehs_queued, 1);
        assert_eq!(win.peds_queued, 2);
        assert_eq!(win.police_queued, 2);
        assert_eq!(win.near_queued, 2);
        assert_eq!(win.far_queued, 1);
        assert_eq!(win.format_pop_types(), "p4=1,p5=1,p6=1");

        // Cop suppression re-asserts on wanted level transitions, script rotation, or 1 s tick.
        assert!(!should_reassert_cop_suppression(false, Some(1), Some(2), 2, 0, 0.0, 5_000.0));
        assert!(!should_reassert_cop_suppression(true, Some(1), Some(1), 0, 0, 1_000.0, 1_500.0));
        assert!(should_reassert_cop_suppression(true, Some(1), Some(1), 2, 0, 1_000.0, 1_100.0));
        assert!(should_reassert_cop_suppression(true, Some(1), Some(1), 0, 2, 1_100.0, 1_200.0));
        assert!(should_reassert_cop_suppression(true, Some(2), Some(1), 0, 0, 1_000.0, 1_100.0));
        assert!(should_reassert_cop_suppression(true, Some(1), Some(1), 0, 0, 1_000.0, 2_000.0));
    }

    #[test]
    fn schedule_drain_all_paces_dormant_teardown_and_ambient_indicator_gate_skips_distant_parked() {
        // 1. `schedule_drain_all` moves dormant entities to the paced destroy queue (<= 1 / 250 ms)
        //    while keeping `is_dormant(id) == true` until each entity is actually dequeued.
        let mut pool = EntityRecyclePool::default();
        let p1 = ent(10, 0x1001, 1_000.0);
        let p2 = ent(11, 0x1002, 1_000.0);
        let v1 = DormantEntity { is_vehicle: true, ..ent(20, 0x2001, 1_000.0) };
        pool.park_ped(p1);
        pool.park_ped(p2);
        pool.park_veh(v1);
        assert_eq!(pool.schedule_drain_all(), 3);
        assert_eq!(pool.dormant_ped_count(), 0);
        assert_eq!(pool.dormant_veh_count(), 0);
        assert_eq!(pool.pending_evictions(), 3);
        assert!(pool.is_dormant(p1.id) && pool.is_dormant(v1.id));

        let health = HealthGate::default();
        // Vehicles drain ahead of peds to free scarce `VEHICLE_SCRIPT_COUNT` slots immediately,
        // while keeping strict FIFO order among peds and strict `POP_DESTROY_MIN_MS` pacing.
        assert_eq!(pool.poll_next_destroy(health, 2_000.0), Some(v1));
        assert_eq!(pool.poll_next_destroy(health, 2_016.0), None, "must pace at POP_DESTROY_MIN_MS");
        assert_eq!(pool.poll_next_destroy(health, 2_249.0), None);
        assert_eq!(pool.poll_next_destroy(health, 2_250.0), Some(p1));
        assert_eq!(pool.poll_next_destroy(health, 2_500.0), Some(p2));
        assert_eq!(pool.pending_evictions(), 0);

        // 2. Ambient indicator polling keeps full fidelity for drivers, moving traffic, police, and <= 45 m parked cars,
        //    while skipping distant empty parked ambient cars during 15 Hz Owner scans.
        assert!(should_poll_ambient_indicators(true, 0.0, false, 120.0));
        assert!(should_poll_ambient_indicators(false, 1.2, false, 120.0));
        assert!(should_poll_ambient_indicators(false, 0.0, true, 120.0));
        assert!(should_poll_ambient_indicators(false, 0.0, false, 45.0));
        assert!(!should_poll_ambient_indicators(false, 0.0, false, 45.5));
        assert!(!should_poll_ambient_indicators(false, 0.1, false, 110.0));
    }

    #[test]
    fn vehicle_evictions_preempt_dense_ped_backlog_and_non_human_animals_are_never_swept() {
        let mut pool = EntityRecyclePool::default();
        for i in 1..=25u64 {
            pool.schedule_destroy(ent(i, 0x1000 + i, 1_000.0));
        }
        let v1 = DormantEntity { is_vehicle: true, ..ent(500, 0x9001, 1_000.0) };
        let v2 = DormantEntity { is_vehicle: true, ..ent(501, 0x9002, 1_000.0) };
        pool.park_veh_with_cap(v1, 0);
        pool.park_veh_with_cap(v2, 0);
        assert_eq!(pool.pending_ped_evictions(), 25);
        assert_eq!(pool.pending_veh_evictions(), 2);

        let health = HealthGate::default();
        // Both retired vehicles free script-vehicle slots in 500 ms instead of waiting 6.25 s behind 25 peds!
        assert_eq!(pool.poll_next_destroy(health, 2_000.0), Some(v1));
        assert_eq!(pool.pending_veh_evictions(), 1);
        assert_eq!(pool.poll_next_destroy(health, 2_250.0), Some(v2));
        assert_eq!(pool.pending_veh_evictions(), 0);
        assert_eq!(pool.pending_ped_evictions(), 25);
        let first_ped = pool.poll_next_destroy(health, 2_500.0).expect("ped drains next");
        assert!(!first_ped.is_vehicle);
        assert_eq!(first_ped.id, [1, 1]);

        // Non-human ambient animals are preserved on Mirror while remote animal sync is inactive,
        // and only unowned ambient animals become sweepable once Owner actively replicates animals
        // (while bound mirrored animals, permanent creatures, and mission animals stay protected).
        assert!(!can_sweep_ambient_ped_with_species(false, false, false, 5, false, false, false));
        assert!(!can_sweep_ambient_ped_with_species(false, false, false, 6, false, false, false));
        assert!(can_sweep_ambient_ped_with_species(false, false, true, 5, false, false, false));
        assert!(!can_sweep_ambient_ped_with_species(true, false, true, 5, false, false, false));
        assert!(can_sweep_ambient_ped_for_mode(false, false, false, 5, false, false, false, true));
        assert!(!can_sweep_ambient_ped_for_mode(true, false, false, 5, false, false, false, true));
        assert!(!can_sweep_ambient_ped_for_mode(false, false, false, 7, false, false, false, true));
        assert!(!can_sweep_ambient_ped_for_mode(false, false, false, 5, true, true, false, true));
    }

    /// Sync v3 S7: characterization of the position-only clearance checks used before a traffic
    /// warp and before pushing velocity (`win/world.rs` `steer_mirror_vehicle`).
    #[test]
    fn s7_clearance_checks_multilevel_overlap_parked_and_reverse() {
        let me = Some(1usize);
        let other = |p: Vec3| (Some(2usize), p);
        // Multilevel: a car on a deck 6 m above does not block the lane below, and vice versa.
        assert!(traffic_space_free([0.0, 0.0, 0.0], me, &[other([0.0, 0.0, 6.0])]));
        assert!(!traffic_push_blocked([0.0, 0.0, 0.0], [0.0; 3], [10.0, 0.0, 0.0], me, &[other([3.0, 0.0, 6.0])]));
        // Same level, overlapping centres: blocked; its own record never blocks itself.
        assert!(!traffic_space_free([0.0, 0.0, 0.0], me, &[other([1.0, 1.0, 0.5])]));
        assert!(traffic_space_free([0.0, 0.0, 0.0], me, &[(me, [0.0, 0.0, 0.0])]));
        // Known limit: a long vehicle whose centre is 3 m away along its length is NOT seen
        // (position-only 2.4 m circle): a warp can still land inside a bus or trailer body.
        assert!(traffic_space_free([0.0, 0.0, 0.0], me, &[other([3.0, 0.0, 0.0])]));
        // Parked neighbour ahead in the lane: pushing into it is blocked...
        assert!(traffic_push_blocked([0.0, 0.0, 0.0], [0.0; 3], [8.0, 0.0, 0.0], me, &[other([3.5, 0.0, 0.0])]));
        // ...but reversing away from the contact is free, and a car beside the lane does not block.
        assert!(!traffic_push_blocked([0.0, 0.0, 0.0], [0.0; 3], [-8.0, 0.0, 0.0], me, &[other([3.5, 0.0, 0.0])]));
        assert!(!traffic_push_blocked([0.0, 0.0, 0.0], [0.0; 3], [8.0, 0.0, 0.0], me, &[other([3.5, 3.0, 0.0])]));
        // Already at the requested speed: never blocked (no extra impulse is added anyway).
        assert!(!traffic_push_blocked([0.0, 0.0, 0.0], [8.0, 0.0, 0.0], [8.0, 0.0, 0.0], me, &[other([3.5, 0.0, 0.0])]));
        // Non-finite targets are never "free".
        assert!(!traffic_space_free([f32::NAN, 0.0, 0.0], me, &[]));
    }

    /// Pulido: the oriented footprint closes the in-lane overlap the position-only check misses,
    /// keeps adjacent lanes and stacked decks free.
    #[test]
    fn pulido_oriented_clearance_lane_overlap_adjacent_lane_decks_and_unknown_heading() {
        let h_east = -std::f32::consts::FRAC_PI_2; // forward = [1, 0]
        let car = |x: f32, y: f32, z: f32| Body { id: Some(2), pos: [x, y, z], heading: Some(h_east) };
        // Same lane, centres 3 m apart along the length: bodies overlap. Old check says free.
        assert!(traffic_space_free([0.0; 3], Some(1), &[(Some(2), [3.0, 0.0, 0.0])]));
        assert!(!traffic_space_free_oriented([0.0; 3], h_east, Some(1), &[car(3.0, 0.0, 0.0)]));
        // Nose to tail with a gap (centres 5.2 m): free.
        assert!(traffic_space_free_oriented([0.0; 3], h_east, Some(1), &[car(5.2, 0.0, 0.0)]));
        // Adjacent lane 3.5 m to the side: free (no over-blocking).
        assert!(traffic_space_free_oriented([0.0; 3], h_east, Some(1), &[car(0.0, 3.5, 0.0)]));
        // Deck 6 m above: never blocks, even right above.
        assert!(traffic_space_free_oriented([0.0; 3], h_east, Some(1), &[car(0.0, 0.0, 6.0)]));
        // Perpendicular car crossing the nose: blocked.
        let north = Body { id: Some(3), pos: [2.0, 0.5, 0.0], heading: Some(0.0) };
        assert!(!traffic_space_free_oriented([0.0; 3], h_east, Some(1), &[north]));
        // Unknown heading falls back to a circle about as large as before.
        let unknown = |x: f32, y: f32| Body { id: Some(4), pos: [x, y, 0.0], heading: None };
        assert!(!traffic_space_free_oriented([0.0; 3], h_east, Some(1), &[unknown(2.5, 0.0)]));
        assert!(traffic_space_free_oriented([0.0; 3], h_east, Some(1), &[unknown(0.0, 3.0)]));
        // Its own record never blocks; non-finite inputs are never free.
        assert!(traffic_space_free_oriented([0.0; 3], h_east, Some(2), &[car(1.0, 0.0, 0.0)]));
        assert!(!traffic_space_free_oriented([f32::NAN, 0.0, 0.0], h_east, Some(1), &[]));
    }
}
