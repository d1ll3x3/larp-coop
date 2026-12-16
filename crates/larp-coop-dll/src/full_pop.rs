//! Full shared-zone world population policies, full-pool census accounting,
//! bounded physical materialization arbiter, adaptive warm/cold spawn gating,
//! parked-vehicle CPU skipping, and seamless authority migration (`2.0.0-beta.3`).
//!
//! Pure deterministic Rust (zero OS/engine FFI dependencies, unit-tested on
//! Linux and Windows MSVC for `140p/72v`, `> 192p/96v`, `> 255` `u16` counts,
//! and full-pool `600p/700v` + measurable overflow).
//!
//! Core architectural separation (`qa/FULL_ABI.md` Rev 2 + `qa/FULL_POP_ENGINE.md`):
//! 1. **Census / Registration**: sized to cover 100% of verified build `1.0.2.1`
//!    pools (`PED_POOL = 600`, `VEHICLE_POOL ~ 700`) via `CENSUS_MAX_PEDS = 640`
//!    and `CENSUS_MAX_VEHS = 768` with `u16` counts everywhere (zero `u8` truncation
//!    above `255` and explicit measurable overflow counters).
//! 2. **Physical Materialization (Mirror)**: strictly bounded by verified physical
//!    engine ceilings (`VEHICLE_SCRIPT_COUNT <= 80/100` free roam, `<= 70/100` in
//!    mission, `PENDING_VEH_GUARD = 60`, `PED_POOL < 75%`, `VEH_POOL < 75%`,
//!    `MAX_INFLIGHT_MODELS = 2` unchanged). Prioritizes Mission > Police > Combat >
//!    Moving Traffic & Occupants > On-Foot Pedestrians > Parked Vehicles by nearest
//!    distance, with hysteresis priority replacement of distant parked cars back to
//!    `Deferred(ScriptVehHeadroom)` (never deleted from census).

use crate::health::{ENGINE_PED_CAP, ENGINE_SCRIPT_VEH_CAP};
use crate::layout::{PENDING_VEH_CAP, PENDING_VEH_GUARD};
use crate::pool::{
    HealthGate, MAX_DORMANT_VEHS, POP_EVICT_EARLY_PCT, POP_PED_SPAWN_MIN_MS, POP_VEH_SPAWN_MIN_MS,
    POP_WATERMARK_HALT_PCT,
};
use crate::shield::{MAX_INFLIGHT_MODELS, RateGate};
use crate::walk::{Vec3, far};
use coop_ipc::{MAX_POP_PEDS, MAX_POP_VEHS, POOL_PCT_UNKNOWN, PopFunnelCounters};
use coop_proto::pop::{classify_ped_tier, classify_veh_tier};
use coop_proto::{PopPedKind, PopVehKind, pop_despawn_reason, vflag};

// ---- Full-pool census constants aligned with `qa/FULL_ABI.md` Rev 2 ----

/// Full-pool pedestrian census capacity (`> 100%` of verified `PED_POOL = 600`).
pub const CENSUS_MAX_PEDS: usize = 640;
/// Full-pool vehicle census capacity (`> 100%` of verified `VEHICLE_POOL ~ 700`).
pub const CENSUS_MAX_VEHS: usize = 768;

/// Owner capture admission radius (m) under `PopProfile::Full` (aligned with `150 m` server scope).
pub const FULL_OWNER_SCAN_RANGE_M: f32 = 145.0;
/// Owner sticky exit radius (m) under `PopProfile::Full` (`25 m` hysteresis before `190 m` server exit).
pub const FULL_OWNER_EXIT_RANGE_M: f32 = 170.0;
/// Distance hysteresis bonus (m) for already-registered Owner entities under `PopProfile::Full`.
pub const FULL_OWNER_STICKY_BONUS_M: f32 = 20.0;
/// Legacy Owner scan radius (m) preserved identically for `Light`/`Medium`/`Heavy`.
pub const LEGACY_OWNER_SCAN_RANGE_M: f32 = 110.0;
/// Legacy Owner exit radius (m) preserved identically for `Light`/`Medium`/`Heavy`.
pub const LEGACY_OWNER_EXIT_RANGE_M: f32 = 135.0;
/// Legacy Owner sticky bonus (m) preserved identically for `Light`/`Medium`/`Heavy`.
pub const LEGACY_OWNER_STICKY_BONUS_M: f32 = 18.0;

// ---- Verified build 1.0.2.1 physical materialization guardrails (NEVER relaxed) ----

/// Script-vehicle slots unconditionally reserved in free roam for shared vehicles,
/// async requests, and spontaneous scripts (`100 - 20 = 80` max total `script_vehs`).
pub const FREE_ROAM_SCRIPT_VEH_RESERVE: u16 = 20;
/// Script-vehicle slots unconditionally reserved during active story missions
/// (`100 - 30 = 70` max total `script_vehs`).
pub const MISSION_SCRIPT_VEH_RESERVE: u16 = 30;
/// Minimum distance (m) before a settled parked ambient vehicle is eligible for
/// priority demotion back to `Deferred(ScriptVehHeadroom)` when a closer/higher-priority
/// vehicle needs its physical script-vehicle slot.
pub const FAR_PARKED_DEMOTE_MIN_M: f32 = 80.0;
/// Minimum distance (m) before an on-foot ambient mirror pedestrian is eligible for
/// priority demotion back to `Deferred(PedPoolWatermark)` when `PED_POOL >= 75%` and a
/// closer or higher-priority (Mission/Police/Combat/Seated) pedestrian needs a physical slot.
pub const FAR_AMBIENT_PED_DEMOTE_MIN_M: f32 = 85.0;
/// Distance advantage (m) required before a closer same-band candidate can demote a
/// distant parked ambient mirror (prevents thrashing across boundary rings).
pub const REPLACE_HYSTERESIS_M: f32 = 25.0;
/// Maximum allocator fragmentation (%) allowed for faster warm-model spawn pacing.
pub const WARM_SPAWN_MAX_ALLOC_FRAG_PCT: u8 = 50;
/// Maximum pending async vehicle creations allowed for faster warm-model spawn pacing.
pub const WARM_SPAWN_MAX_PENDING_VEH: u16 = 40;
/// Warm (already-loaded model, zero streaming alloc) fast initial-ramp ped pacing (ms)
/// when `PED_POOL < 45%` and allocator fragmentation `< 40%`.
pub const WARM_PED_RAMP_HEALTHY_MS: f64 = 50.0;
/// Warm (already-loaded model, zero streaming alloc) fast initial-ramp vehicle pacing (ms)
/// when `VEH_POOL < 50%`, `script_veh_used < ceiling - 20`, `pending_veh_used < 16`, and
/// allocator fragmentation `< 40%`.
pub const WARM_VEH_RAMP_HEALTHY_MS: f64 = 60.0;
/// Maximum `PENDING_VEH_SET` entries allowed for the fast warm vehicle ramp tier.
pub const WARM_RAMP_MAX_PENDING_VEH: u16 = 16;
/// Maximum allocator fragmentation (%) allowed for the fast warm ramp tier.
pub const WARM_RAMP_MAX_ALLOC_FRAG_PCT: u8 = 40;
/// Maximum simultaneous in-flight `MirrorVehStage::Asking` async vehicle requests so
/// warm ramp never bursts `PENDING_VEH_SET`.
pub const MAX_CONCURRENT_MIRROR_ASKS: usize = 6;
/// Warm (already-loaded model, zero streaming alloc) healthy ped spawn pacing (ms).
pub const WARM_PED_SPAWN_HEALTHY_MS: f64 = 80.0;
/// Warm (already-loaded model, zero streaming alloc) healthy vehicle spawn pacing (ms).
pub const WARM_VEH_SPAWN_HEALTHY_MS: f64 = 120.0;
/// Mid-pressure (`50..64%` pool or elevated script vehicles) warm ped spawn pacing (ms).
pub const WARM_PED_SPAWN_MID_MS: f64 = 200.0;
/// Mid-pressure (`50..64%` pool or elevated script vehicles) warm vehicle spawn pacing (ms).
pub const WARM_VEH_SPAWN_MID_MS: f64 = 250.0;

/// Grace window (ms) after `Owner -> Mirror` handover during which local ambient sweeping
/// pauses while incoming remote entities bind in place onto existing local handles.
pub const MIGRATION_ADOPTION_GRACE_MS: f64 = 2_500.0;
/// Spatial matching radius (m) for adopting an existing local entity during authority
/// migration or active-mission deduplication (`same model_hash`, `dist <= 8.0 m`).
pub const SPATIAL_ADOPT_RANGE_M: f32 = 8.0;
/// Minimum interval (ms) between light re-checks of settled parked mirror vehicles.
pub const PARKED_STEER_RECHECK_MS: f64 = 500.0;
/// Speed threshold (m/s) below which an engine-off mirrored car counts as parked.
pub const PARKED_SPEED_MAX_MPS: f32 = 0.25;
/// Position error threshold (m) within which a settled parked mirror skips steering natives.
pub const PARKED_POS_TOLERANCE_M: f32 = 0.35;

/// Compile-time guard proving physical safety constants remain strictly intact.
const _: () = {
    assert!(MAX_INFLIGHT_MODELS == 2);
    assert!(PENDING_VEH_GUARD == 60);
    assert!(PENDING_VEH_CAP == 100);
    assert!(ENGINE_SCRIPT_VEH_CAP == 100);
    assert!(ENGINE_PED_CAP == 600);
    assert!(CENSUS_MAX_PEDS >= ENGINE_PED_CAP as usize);
    assert!(CENSUS_MAX_VEHS >= 700);
    assert!(CENSUS_MAX_PEDS == MAX_POP_PEDS);
    assert!(CENSUS_MAX_VEHS == MAX_POP_VEHS);
    assert!(CENSUS_MAX_PEDS > u8::MAX as usize);
    assert!(CENSUS_MAX_VEHS > u8::MAX as usize);
};

// ---- Owner-side Full vs. Legacy profile policies ----

/// Returns `(scan_range_m, exit_range_m, sticky_bonus_m)` for Owner pool scanning.
pub const fn owner_scan_radii(is_full: bool) -> (f32, f32, f32) {
    if is_full {
        (FULL_OWNER_SCAN_RANGE_M, FULL_OWNER_EXIT_RANGE_M, FULL_OWNER_STICKY_BONUS_M)
    } else {
        (LEGACY_OWNER_SCAN_RANGE_M, LEGACY_OWNER_EXIT_RANGE_M, LEGACY_OWNER_STICKY_BONUS_M)
    }
}

/// Whether `sweep_owner_surplus` should run on the Cell Owner.
///
/// Under `PopProfile::Full`, Owner NEVER artificially deletes its own street cars to fit
/// a profile quota (only real pool safety watermarks apply via density scaling).
/// Legacy capped profiles (`Light`/`Medium`/`Heavy`) keep Beta.2 surplus trimming intact.
pub const fn should_run_owner_surplus_sweep(is_full: bool, in_cutscene: bool) -> bool {
    !is_full && !in_cutscene
}

/// Optional Owner-side per-frame density `(veh_mult, ped_mult)` under `PopProfile::Full`.
///
/// Returns `None` (100% untouched native world density!) whenever both `VEHICLE_POOL` and
/// `PED_POOL` are below `POP_EVICT_EARLY_PCT` (`65%`). Only engages gentle real-pool
/// pressure protection at `65..74%` (`0.35`) or hard protection at `>= 75%` (`0.0`) so
/// dense areas never crash the `600`-ped / `700`-vehicle engine ceilings.
pub fn owner_full_pressure_density(veh_pool_pct: u8, ped_pool_pct: u8) -> Option<(f32, f32)> {
    let scale = |pct: u8| -> Option<f32> {
        if pct == POOL_PCT_UNKNOWN || pct < POP_EVICT_EARLY_PCT {
            None
        } else if pct >= POP_WATERMARK_HALT_PCT {
            Some(0.0)
        } else {
            Some(0.35)
        }
    };
    let vm = scale(veh_pool_pct);
    let pm = scale(ped_pool_pct);
    if vm.is_none() && pm.is_none() {
        None
    } else {
        Some((vm.unwrap_or(1.0), pm.unwrap_or(1.0)))
    }
}

// ---- Dynamic Physical Engine Headroom (Never Relaxes Safety) ----

/// Live engine pool readings fed into materialization decisions each tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PhysicalPoolState {
    pub health: HealthGate,
    pub script_veh_used: u16,
    pub script_veh_cap: u16,
    pub pending_veh_used: u16,
    pub pending_veh_cap: u16,
    pub ped_pool_used: u16,
    pub ped_pool_cap: u16,
    pub veh_pool_used: u16,
    pub veh_pool_cap: u16,
    pub in_mission: bool,
}

impl PhysicalPoolState {
    /// Safe upper bound on total engine `VEHICLE_SCRIPT_COUNT` (`<= 80` free roam, `<= 70` in mission).
    pub fn script_veh_safe_ceiling(self) -> u16 {
        let cap = if self.script_veh_cap == 0 {
            ENGINE_SCRIPT_VEH_CAP as u16
        } else {
            self.script_veh_cap.min(ENGINE_SCRIPT_VEH_CAP as u16)
        };
        let reserve = if self.in_mission {
            MISSION_SCRIPT_VEH_RESERVE
        } else {
            FREE_ROAM_SCRIPT_VEH_RESERVE
        };
        cap.saturating_sub(reserve)
    }

    /// Remaining script-vehicle slots available for new mirrored vehicles right now (`0` when full).
    pub fn script_veh_headroom(self) -> u16 {
        self.script_veh_safe_ceiling().saturating_sub(self.script_veh_used)
    }

    /// Whether `PENDING_VEH_SET` is at or above `PENDING_VEH_GUARD` (`60`).
    pub fn pending_veh_blocked(self) -> bool {
        self.pending_veh_used >= PENDING_VEH_GUARD as u16
    }

    /// Whether `VEHICLE_POOL` watermark (`>= 75%`) blocks new vehicle spawns.
    pub fn veh_pool_blocked(self) -> bool {
        self.health.veh_pool_pct != POOL_PCT_UNKNOWN && self.health.veh_pool_pct >= POP_WATERMARK_HALT_PCT
    }

    /// Whether `PED_POOL` watermark (`>= 75%`) blocks new ped spawns.
    pub fn ped_pool_blocked(self) -> bool {
        self.health.ped_pool_pct != POOL_PCT_UNKNOWN && self.health.ped_pool_pct >= POP_WATERMARK_HALT_PCT
    }

    /// Whether allocator fragmentation or list corruption blocks new spawns (`>= 75%` or corrupt list).
    pub fn alloc_blocked(self) -> bool {
        !self.health.alloc_list_ok
            || (self.health.alloc_frag_pct != POOL_PCT_UNKNOWN && self.health.alloc_frag_pct >= POP_WATERMARK_HALT_PCT)
    }

    /// Dynamic dormant vehicle recycle cap so invisible parked vehicles never steal slots
    /// from build `1.0.2.1`'s hard `100` `VEHICLE_SCRIPT_COUNT` ceiling.
    pub fn dynamic_dormant_veh_cap(self) -> usize {
        let ceiling = self.script_veh_safe_ceiling();
        if self.script_veh_used >= ceiling.saturating_sub(14) || self.veh_pool_blocked() {
            0
        } else if self.script_veh_used >= ceiling.saturating_sub(28) {
            MAX_DORMANT_VEHS.min(4)
        } else {
            MAX_DORMANT_VEHS
        }
    }
}

/// Adaptive warm-vs-cold spawn pacer that speeds up already-loaded models safely when
/// pools and allocator are healthy, while keeping cold `RequestModel` pacing on an
/// independent gate so cold loads never starve warm initial-coverage spawns and
/// `MAX_INFLIGHT_MODELS = 2` remains strictly intact.
#[derive(Debug, Default)]
pub struct AdaptiveSpawnGate {
    ped_warm_gate: RateGate,
    ped_cold_gate: RateGate,
    veh_warm_gate: RateGate,
    veh_cold_gate: RateGate,
}

impl AdaptiveSpawnGate {
    /// Minimum ped spawn interval (ms) for `model_loaded` under current `pools` and profile.
    pub fn ped_interval_ms(is_full: bool, model_loaded: bool, pools: PhysicalPoolState) -> f64 {
        if !is_full || !model_loaded {
            return POP_PED_SPAWN_MIN_MS;
        }
        let frag_ok = pools.health.alloc_list_ok
            && (pools.health.alloc_frag_pct == POOL_PCT_UNKNOWN
                || pools.health.alloc_frag_pct < WARM_SPAWN_MAX_ALLOC_FRAG_PCT);
        if !frag_ok {
            return POP_PED_SPAWN_MIN_MS;
        }
        let ramp_frag_ok = pools.health.alloc_frag_pct == POOL_PCT_UNKNOWN
            || pools.health.alloc_frag_pct < WARM_RAMP_MAX_ALLOC_FRAG_PCT;
        let pct = pools.health.ped_pool_pct;
        if ramp_frag_ok && (pct == POOL_PCT_UNKNOWN || pct < 45) {
            WARM_PED_RAMP_HEALTHY_MS
        } else if pct == POOL_PCT_UNKNOWN || pct < 50 {
            WARM_PED_SPAWN_HEALTHY_MS
        } else if pct < POP_EVICT_EARLY_PCT {
            WARM_PED_SPAWN_MID_MS
        } else {
            POP_PED_SPAWN_MIN_MS
        }
    }

    /// Minimum vehicle spawn interval (ms) for `model_loaded` under current `pools` and profile.
    pub fn veh_interval_ms(is_full: bool, model_loaded: bool, pools: PhysicalPoolState) -> f64 {
        if !is_full || !model_loaded {
            return POP_VEH_SPAWN_MIN_MS;
        }
        let frag_ok = pools.health.alloc_list_ok
            && (pools.health.alloc_frag_pct == POOL_PCT_UNKNOWN
                || pools.health.alloc_frag_pct < WARM_SPAWN_MAX_ALLOC_FRAG_PCT);
        if !frag_ok || pools.pending_veh_used >= WARM_SPAWN_MAX_PENDING_VEH {
            return POP_VEH_SPAWN_MIN_MS;
        }
        let ramp_frag_ok = pools.health.alloc_frag_pct == POOL_PCT_UNKNOWN
            || pools.health.alloc_frag_pct < WARM_RAMP_MAX_ALLOC_FRAG_PCT;
        let ceiling = pools.script_veh_safe_ceiling();
        let pct = pools.health.veh_pool_pct;
        if ramp_frag_ok
            && pools.pending_veh_used < WARM_RAMP_MAX_PENDING_VEH
            && (pct == POOL_PCT_UNKNOWN || pct < 50)
            && pools.script_veh_used < ceiling.saturating_sub(20)
        {
            WARM_VEH_RAMP_HEALTHY_MS
        } else if (pct == POOL_PCT_UNKNOWN || pct < 50) && pools.script_veh_used < ceiling.saturating_sub(20) {
            WARM_VEH_SPAWN_HEALTHY_MS
        } else if (pct == POOL_PCT_UNKNOWN || pct < POP_EVICT_EARLY_PCT)
            && pools.script_veh_used < ceiling.saturating_sub(8)
        {
            WARM_VEH_SPAWN_MID_MS
        } else {
            POP_VEH_SPAWN_MIN_MS
        }
    }

    pub fn take_ped(&mut self, is_full: bool, model_loaded: bool, pools: PhysicalPoolState, now_ms: f64) -> bool {
        if pools.alloc_blocked() || pools.ped_pool_blocked() {
            return false;
        }
        let interval = Self::ped_interval_ms(is_full, model_loaded, pools);
        if model_loaded && is_full {
            self.ped_warm_gate.take(now_ms, interval)
        } else {
            self.ped_cold_gate.take(now_ms, interval)
        }
    }

    pub fn take_veh(&mut self, is_full: bool, model_loaded: bool, pools: PhysicalPoolState, now_ms: f64) -> bool {
        if pools.alloc_blocked()
            || pools.veh_pool_blocked()
            || pools.pending_veh_blocked()
            || pools.script_veh_headroom() == 0
        {
            return false;
        }
        let interval = Self::veh_interval_ms(is_full, model_loaded, pools);
        if model_loaded && is_full {
            self.veh_warm_gate.take(now_ms, interval)
        } else {
            self.veh_cold_gate.take(now_ms, interval)
        }
    }

    pub fn reset(&mut self) {
        self.ped_warm_gate = RateGate::default();
        self.ped_cold_gate = RateGate::default();
        self.veh_warm_gate = RateGate::default();
        self.veh_cold_gate = RateGate::default();
    }
}

/// Whether `ModelBudget::can_request` (`MAX_INFLIGHT_MODELS = 2`) must gate a spawn.
/// Already-loaded (`HasModelLoaded == true`) models consume zero streaming slots and must
/// never be starved while two unrelated cold models are streaming.
pub const fn should_gate_model_budget(model_loaded: bool) -> bool {
    !model_loaded
}

/// Whether a Mirror vehicle may issue a new async `rt::ask_vehicle` request right now
/// without exceeding [`MAX_CONCURRENT_MIRROR_ASKS`] or verified physical ceilings.
pub fn can_launch_mirror_veh_ask(asking_inflight: usize, pools: PhysicalPoolState) -> bool {
    asking_inflight < MAX_CONCURRENT_MIRROR_ASKS
        && pools.script_veh_headroom() > 0
        && !pools.pending_veh_blocked()
        && !pools.veh_pool_blocked()
        && !pools.alloc_blocked()
}

/// Whether an adopted `Mirror -> Owner` (or `Mirror -> Solo`) vehicle should release its
/// script/mission-entity marker (`release_mission_entity`) so `VEHICLE_SCRIPT_COUNT` returns
/// immediately to baseline without despawning the live vehicle or touching story objectives.
pub const fn should_release_adopted_veh_mission_flag(kind: u8, in_mission: bool, hands_off: bool) -> bool {
    if hands_off {
        return false;
    }
    !(in_mission && kind == PopVehKind::MissionLocked as u8)
}

/// Whether an adopted `Mirror -> Owner` (or `Mirror -> Solo`) pedestrian should release its
/// script/mission-entity marker so ambient/police/combat peds return cleanly to world control
/// while active mission-scripted peds stay protected.
pub const fn should_release_adopted_ped_mission_flag(
    kind: u8,
    mission_friendly: bool,
    in_mission: bool,
    protected: bool,
) -> bool {
    if protected {
        return false;
    }
    let is_mission_ped = kind == PopPedKind::MissionHostile as u8 || mission_friendly;
    !(in_mission && is_mission_ped)
}

/// Whether an adopted `Mirror -> Owner` pedestrian should have its Mirror AI locks cleared
/// (`SetBlockingOfNonTemporaryEvents(false)`, `SetPedConfigFlag(294, false)`, `SetPedKeepTask(false)`).
/// Unblocks Ambient, Police, and Combat peds alike so adopted cops never stay frozen.
pub const fn should_unblock_adopted_ped_ai(kind: u8, mission_friendly: bool, in_mission: bool) -> bool {
    let is_mission_ped = kind == PopPedKind::MissionHostile as u8 || mission_friendly;
    !(in_mission && is_mission_ped)
}

// ---- Complete Funnel Accounting (1:1 with `qa/FULL_ABI.md` `PopFunnelCounters`, zero `u8` truncation) ----

/// Pure 6-stage funnel & per-reason exception accounting with `u16`/`u32` widths
/// (handles `> 255` and full `600/700` pools cleanly with zero clamping).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FullPopFunnel {
    pub snapshot_seq: u32,
    pub pop_epoch: u32,
    // Funnel totals
    pub peds_detected: u16,
    pub peds_eligible: u16,
    pub peds_registered: u16,
    pub peds_materialized: u16,
    pub vehs_detected: u16,
    pub vehs_eligible: u16,
    pub vehs_registered: u16,
    pub vehs_materialized: u16,
    pub police_detected: u16,
    pub police_synced: u16,
    pub mission_detected: u16,
    pub mission_synced: u16,
    // Exclusions & measurable census overflow (`> 640 / > 768`)
    pub excl_player_or_standin: u16,
    pub excl_shared_veh_dedup: u16,
    pub excl_dormant_pool: u16,
    pub excl_non_human_or_invalid: u16,
    pub excl_out_of_scope: u16,
    pub excl_orphan_occupant: u16,
    pub excl_census_overflow_peds: u16,
    pub excl_census_overflow_vehs: u16,
    pub excl_legacy_profile_cap: u16,
    // Explicit Mirror materialization deferrals
    pub defer_loading_model: u16,
    pub defer_asking_vehicle: u16,
    pub defer_waiting_parent_veh: u16,
    pub defer_script_veh_headroom: u16,
    pub defer_ped_pool_watermark: u16,
    pub defer_pending_veh_guard: u16,
    pub defer_model_budget_busy: u16,
    pub defer_spawn_rate_queued: u16,
    pub defer_cutscene: u16,
    pub defer_promoted_local: u16,
    pub srv_pending_registration: u16,
    // Verified physical engine pool watermarks
    pub script_veh_used: u16,
    pub script_veh_cap: u16,
    pub pending_veh_used: u16,
    pub pending_veh_cap: u16,
    pub ped_pool_used: u16,
    pub ped_pool_cap: u16,
    pub veh_pool_used: u16,
    pub veh_pool_cap: u16,
    // Cumulative lifecycle counters
    pub despawn_explicit_total: u32,
    pub despawn_scope_total: u32,
    pub despawn_promoted_total: u32,
    pub despawn_manifest_expired_total: u32,
    pub rotation_turns_total: u32,
    pub look_asm_evicted_total: u32,
    pub recycle_hits_total: u32,
    pub create_failures_total: u32,
    pub srv_pressure_throttled: u16,
}

impl FullPopFunnel {
    /// Registered peds currently waiting for Mirror materialization.
    pub const fn peds_pending(self) -> u16 {
        self.peds_registered.saturating_sub(self.peds_materialized)
    }

    /// Registered vehicles currently waiting for Mirror materialization.
    pub const fn vehs_pending(self) -> u16 {
        self.vehs_registered.saturating_sub(self.vehs_materialized)
    }

    /// Copies live physical engine pool watermarks into this funnel record.
    pub fn stamp_pools(&mut self, p: PhysicalPoolState) {
        self.script_veh_used = p.script_veh_used;
        self.script_veh_cap = if p.script_veh_cap == 0 {
            ENGINE_SCRIPT_VEH_CAP as u16
        } else {
            p.script_veh_cap
        };
        self.pending_veh_used = p.pending_veh_used;
        self.pending_veh_cap = if p.pending_veh_cap == 0 {
            PENDING_VEH_CAP as u16
        } else {
            p.pending_veh_cap
        };
        self.ped_pool_used = p.ped_pool_used;
        self.ped_pool_cap = p.ped_pool_cap;
        self.veh_pool_used = p.veh_pool_used;
        self.veh_pool_cap = p.veh_pool_cap;
    }

    /// Converts this pure engine funnel snapshot 1:1 into the IPC v27 `PopFunnelCounters` layout.
    pub fn to_ipc(self) -> PopFunnelCounters {
        PopFunnelCounters {
            snapshot_seq: self.snapshot_seq,
            pop_epoch: self.pop_epoch,
            peds_detected: self.peds_detected,
            peds_eligible: self.peds_eligible,
            peds_registered: self.peds_registered,
            peds_materialized: self.peds_materialized,
            vehs_detected: self.vehs_detected,
            vehs_eligible: self.vehs_eligible,
            vehs_registered: self.vehs_registered,
            vehs_materialized: self.vehs_materialized,
            police_detected: self.police_detected,
            police_synced: self.police_synced,
            mission_detected: self.mission_detected,
            mission_synced: self.mission_synced,
            excl_player_or_standin: self.excl_player_or_standin,
            excl_shared_veh_dedup: self.excl_shared_veh_dedup,
            excl_dormant_pool: self.excl_dormant_pool,
            excl_non_human_or_invalid: self.excl_non_human_or_invalid,
            excl_out_of_scope: self.excl_out_of_scope,
            excl_orphan_occupant: self.excl_orphan_occupant,
            excl_census_overflow_peds: self.excl_census_overflow_peds,
            excl_census_overflow_vehs: self.excl_census_overflow_vehs,
            excl_legacy_profile_cap: self.excl_legacy_profile_cap,
            defer_loading_model: self.defer_loading_model,
            defer_asking_vehicle: self.defer_asking_vehicle,
            defer_waiting_parent_veh: self.defer_waiting_parent_veh,
            defer_script_veh_headroom: self.defer_script_veh_headroom,
            defer_ped_pool_watermark: self.defer_ped_pool_watermark,
            defer_pending_veh_guard: self.defer_pending_veh_guard,
            defer_model_budget_busy: self.defer_model_budget_busy,
            defer_spawn_rate_queued: self.defer_spawn_rate_queued,
            defer_cutscene: self.defer_cutscene,
            defer_promoted_local: self.defer_promoted_local,
            srv_pending_registration: self.srv_pending_registration,
            script_veh_used: self.script_veh_used,
            script_veh_cap: self.script_veh_cap,
            pending_veh_used: self.pending_veh_used,
            pending_veh_cap: self.pending_veh_cap,
            despawn_explicit_total: self.despawn_explicit_total,
            despawn_scope_total: self.despawn_scope_total,
            despawn_promoted_total: self.despawn_promoted_total,
            despawn_manifest_expired_total: self.despawn_manifest_expired_total,
            rotation_turns_total: self.rotation_turns_total,
            look_asm_evicted_total: self.look_asm_evicted_total,
            recycle_hits_total: self.recycle_hits_total,
            create_failures_total: self.create_failures_total,
            ped_pool_used: self.ped_pool_used,
            ped_pool_cap: self.ped_pool_cap,
            veh_pool_used: self.veh_pool_used,
            veh_pool_cap: self.veh_pool_cap,
            srv_pressure_throttled: self.srv_pressure_throttled,
            _reserved: [0; 6],
        }
    }

    /// Formats a concise plain-text log summary showing real coverage, pending counts,
    /// overflow, and physical pool headroom.
    pub fn format_summary(&self, role_label: &str) -> String {
        format!(
            "full_pop ({role_label}): vehs reg={}/elig={}/det={} mat={} pend={} ovf={} | peds reg={}/elig={}/det={} mat={} pend={} ovf={} | police={}/{} mission={}/{} | script_veh={}/{} pend_veh={}/{} | defer(sc_cap={} ped_wm={} pveh={} model={} rate={} parent={} load={} ask={})",
            self.vehs_registered,
            self.vehs_eligible,
            self.vehs_detected,
            self.vehs_materialized,
            self.vehs_pending(),
            self.excl_census_overflow_vehs,
            self.peds_registered,
            self.peds_eligible,
            self.peds_detected,
            self.peds_materialized,
            self.peds_pending(),
            self.excl_census_overflow_peds,
            self.police_synced,
            self.police_detected,
            self.mission_synced,
            self.mission_detected,
            self.script_veh_used,
            self.script_veh_cap,
            self.pending_veh_used,
            self.pending_veh_cap,
            self.defer_script_veh_headroom,
            self.defer_ped_pool_watermark,
            self.defer_pending_veh_guard,
            self.defer_model_budget_busy,
            self.defer_spawn_rate_queued,
            self.defer_waiting_parent_veh,
            self.defer_loading_model,
            self.defer_asking_vehicle,
        )
    }
}

// ---- Priority Materialization Arbiter (Registration vs. Materialization) ----

/// Priority band for vehicle materialization (lower = higher priority).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum VehPriorityBand {
    Mission = 0,
    Police = 1,
    ActiveTraffic = 2,
    ParkedAmbient = 3,
}

/// Priority band for pedestrian materialization (lower = higher priority).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum PedPriorityBand {
    Mission = 0,
    Police = 1,
    Combat = 2,
    SeatedOccupant = 3,
    OnFootAmbient = 4,
}

/// Classifies a vehicle's materialization priority band from its kind, flags, and speed.
pub fn classify_veh_band(kind: u8, flags: u16, speed_xy: f32) -> VehPriorityBand {
    if kind == PopVehKind::MissionLocked as u8 || flags & vflag::MISSION_LOCKED != 0 {
        VehPriorityBand::Mission
    } else if kind == PopVehKind::Police as u8 || flags & (vflag::POLICE_UNIT | vflag::SIRENS) != 0 {
        VehPriorityBand::Police
    } else if flags & vflag::ENGINE_ON != 0 || speed_xy >= 0.4 {
        VehPriorityBand::ActiveTraffic
    } else {
        VehPriorityBand::ParkedAmbient
    }
}

/// Classifies a pedestrian's materialization priority band.
pub fn classify_ped_band(kind: u8, flags: u16, in_vehicle: bool) -> PedPriorityBand {
    if kind == PopPedKind::MissionHostile as u8 || flags & coop_proto::pop_pflag::MISSION_FRIENDLY != 0 {
        PedPriorityBand::Mission
    } else if kind == PopPedKind::Police as u8 {
        PedPriorityBand::Police
    } else if kind == PopPedKind::Combat as u8 || flags & coop_proto::pop_pflag::COMBAT != 0 {
        PedPriorityBand::Combat
    } else if in_vehicle {
        PedPriorityBand::SeatedOccupant
    } else {
        PedPriorityBand::OnFootAmbient
    }
}

/// Registered vehicle entry considered by the Mirror materialization arbiter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RegVehCandidate {
    pub net_id: u16,
    pub band: VehPriorityBand,
    pub dist_m: f32,
    pub materialized: bool,
    pub in_flight: bool,
    pub promoted: bool,
    pub has_seated_peds: bool,
}

/// Hysteresis replacement recommendation when Mirror is at the `VEHICLE_SCRIPT_COUNT` ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VehReplacementDecision {
    /// Distant empty parked ambient mirror to demote back to `Deferred(ScriptVehHeadroom)`.
    pub demote_net_id: u16,
    /// Higher-priority or significantly closer registered vehicle waiting for its slot.
    pub admit_net_id: u16,
}

/// Evaluates all registered Mirror vehicles and picks an optional hysteresis priority
/// replacement if a closer/critical registered vehicle is blocked at the `script_veh`
/// ceiling while a distant (`>= 80 m`) empty parked ambient mirror holds a physical slot.
///
/// Guarantees:
/// - NEVER demotes Mission, Police, ActiveTraffic, promoted, or occupied vehicles.
/// - NEVER demotes vehicles closer than `FAR_PARKED_DEMOTE_MIN_M` (`80 m`).
/// - Same-band replacement requires `REPLACE_HYSTERESIS_M` (`25 m`) clear distance gain.
/// - Returns at most 1 replacement per tick to prevent slot thrashing.
pub fn pick_headroom_veh_replacement(
    candidates: &[RegVehCandidate],
    pools: PhysicalPoolState,
) -> Option<VehReplacementDecision> {
    if pools.script_veh_headroom() > 0 || pools.pending_veh_blocked() || pools.veh_pool_blocked() {
        return None;
    }
    let best_waiting = candidates
        .iter()
        .filter(|c| !c.materialized && !c.in_flight && !c.promoted)
        .min_by(|a, b| a.band.cmp(&b.band).then_with(|| a.dist_m.total_cmp(&b.dist_m)).then_with(|| a.net_id.cmp(&b.net_id)))?;

    let worst_demotable = candidates
        .iter()
        .filter(|c| {
            c.materialized
                && !c.promoted
                && !c.has_seated_peds
                && c.band == VehPriorityBand::ParkedAmbient
                && c.dist_m >= FAR_PARKED_DEMOTE_MIN_M
        })
        .max_by(|a, b| a.dist_m.total_cmp(&b.dist_m).then_with(|| a.net_id.cmp(&b.net_id)))?;

    let wins = if best_waiting.band < worst_demotable.band {
        // Mission, Police, or ActiveTraffic outranks a distant (>= 80 m) empty parked car.
        best_waiting.dist_m <= worst_demotable.dist_m + 30.0
    } else {
        best_waiting.dist_m + REPLACE_HYSTERESIS_M < worst_demotable.dist_m
    };
    wins.then_some(VehReplacementDecision {
        demote_net_id: worst_demotable.net_id,
        admit_net_id: best_waiting.net_id,
    })
}

/// Registered pedestrian entry considered by the Mirror `PED_POOL` saturation arbiter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RegPedCandidate {
    pub net_id: u16,
    pub band: PedPriorityBand,
    pub dist_m: f32,
    pub materialized: bool,
    pub in_flight: bool,
    pub waiting_parent: bool,
    /// `true` for any player, stand-in, or protected entity (NEVER demotable).
    pub protected: bool,
}

/// Hysteresis replacement recommendation when Mirror hits `PED_POOL >= 75%` saturation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PedReplacementDecision {
    /// Distant on-foot ambient mirror ped to evict back to `Deferred(PedPoolWatermark)`.
    pub demote_net_id: u16,
    /// Higher-priority or significantly closer waiting registered ped needing its pool slot.
    pub admit_net_id: u16,
}

/// Evaluates all registered Mirror pedestrians when `PED_POOL >= 75%` (`ped_pool_blocked()`)
/// and picks at most 1 distant (`>= 85 m`) non-protected on-foot ambient mirror ped to
/// evict back to `Deferred(PedPoolWatermark)` so a nearby or Mission/Police/Combat/Seated
/// pedestrian can materialize without EVER touching the player, stand-ins, or critical NPCs.
///
/// Guarantees:
/// - NEVER demotes `protected` peds (local player, stand-ins, protected handles).
/// - NEVER demotes Mission, Police, Combat, or SeatedOccupant peds.
/// - NEVER demotes peds closer than `FAR_AMBIENT_PED_DEMOTE_MIN_M` (`85 m`).
/// - Same-band replacement requires `REPLACE_HYSTERESIS_M` (`25 m`) clear distance gain.
/// - Returns at most 1 replacement per tick to avoid pool thrashing.
pub fn pick_headroom_ped_replacement(
    candidates: &[RegPedCandidate],
    pools: PhysicalPoolState,
) -> Option<PedReplacementDecision> {
    if !pools.ped_pool_blocked() || pools.alloc_blocked() {
        return None;
    }
    let best_waiting = candidates
        .iter()
        .filter(|c| !c.materialized && !c.in_flight && !c.waiting_parent && !c.protected)
        .min_by(|a, b| a.band.cmp(&b.band).then_with(|| a.dist_m.total_cmp(&b.dist_m)).then_with(|| a.net_id.cmp(&b.net_id)))?;

    let worst_demotable = candidates
        .iter()
        .filter(|c| {
            c.materialized
                && !c.protected
                && c.band == PedPriorityBand::OnFootAmbient
                && c.dist_m >= FAR_AMBIENT_PED_DEMOTE_MIN_M
        })
        .max_by(|a, b| a.dist_m.total_cmp(&b.dist_m).then_with(|| a.net_id.cmp(&b.net_id)))?;

    let wins = if best_waiting.band < worst_demotable.band {
        best_waiting.dist_m <= worst_demotable.dist_m + 30.0
    } else {
        best_waiting.dist_m + REPLACE_HYSTERESIS_M < worst_demotable.dist_m
    };
    wins.then_some(PedReplacementDecision {
        demote_net_id: worst_demotable.net_id,
        admit_net_id: best_waiting.net_id,
    })
}

/// Resolves the effective world coordinates for a mirrored pedestrian, preferring the live
/// materialized parent vehicle coordinates whenever seated (prevents `[0, 0, 0]` or stale
/// positions from `SEATED_COMPACT` updates or late-loading vehicles).
pub const fn resolve_seated_ped_pos(slot_pos: Vec3, parent_pos: Option<Vec3>) -> Vec3 {
    match parent_pos {
        Some(p) => p,
        None => slot_pos,
    }
}

/// Returns the bounded active prefix length to scan in `RemotePopSnapshot::{peds, vehs}`,
/// avoiding empty-tail scans over 640/768 slots on every 60 Hz game frame while remaining
/// backwards-compatible with fixtures that populate slot `0` without setting `header_count`.
pub const fn active_slot_scan_len(header_count: u16, first_slot_active: bool, max_slots: usize) -> usize {
    let count = header_count as usize;
    if count > 0 {
        if count < max_slots { count } else { max_slots }
    } else if first_slot_active {
        max_slots
    } else {
        0
    }
}

/// Census truncation/overflow helper for Owner registration: sorts eligible items by
/// `(priority_band, effective_dist_m, tie_id)`, keeps up to `max_slots` (the full-pool
/// `640` / `768` census or legacy profile cap), and returns `(admitted_count, overflow_count)`.
pub fn partition_census_admission<T, F>(items: &mut [T], max_slots: usize, mut key: F) -> (usize, u16)
where
    F: FnMut(&T) -> (u8, f32, u32),
{
    items.sort_by(|a, b| {
        let ka = key(a);
        let kb = key(b);
        ka.0.cmp(&kb.0)
            .then_with(|| ka.1.total_cmp(&kb.1))
            .then_with(|| ka.2.cmp(&kb.2))
    });
    let admitted = items.len().min(max_slots);
    let overflow = items.len().saturating_sub(admitted).min(usize::from(u16::MAX)) as u16;
    (admitted, overflow)
}

// ---- Parked Settled Vehicle CPU Skip ----

/// Whether a settled parked mirrored vehicle may skip per-frame steering natives
/// (re-checked at `PARKED_STEER_RECHECK_MS = 500 ms` or immediately on any wake/change).
#[allow(clippy::too_many_arguments)]
pub fn should_skip_parked_steer(
    is_frozen_in_gate: bool,
    slot_flags: u16,
    slot_vel: Vec3,
    slot_pos: Vec3,
    here: Vec3,
    slot_changed: bool,
    damaged_by_me: bool,
    last_steer_ms: f64,
    now_ms: f64,
) -> bool {
    if is_frozen_in_gate || slot_changed || damaged_by_me {
        return false;
    }
    if slot_flags & (vflag::ENGINE_ON | vflag::SIRENS | vflag::HORN) != 0 {
        return false;
    }
    let speed = slot_vel[0].hypot(slot_vel[1]);
    if speed >= PARKED_SPEED_MAX_MPS {
        return false;
    }
    let gap_xy = (slot_pos[0] - here[0]).hypot(slot_pos[1] - here[1]);
    let dz = (slot_pos[2] - here[2]).abs();
    if gap_xy > PARKED_POS_TOLERANCE_M || dz > PARKED_POS_TOLERANCE_M {
        return false;
    }
    now_ms >= last_steer_ms && (now_ms - last_steer_ms) < PARKED_STEER_RECHECK_MS
}

// ---- Seamless Authority Migration & Spatial Deduplication ----

/// High-level zone role observed by `WorldPop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZoneRoleMode {
    #[default]
    Solo,
    Owner,
    Mirror,
}

/// Action to execute on a zone role transition (`Owner <-> Mirror <-> Solo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleTransitionAction {
    None,
    /// `Mirror -> Owner`: adopt all live `Here` mirrors in place into Owner maps preserving `net_id`.
    AdoptMirrorsInPlace,
    /// `Owner -> Mirror`: open `2,500 ms` adoption grace window (hold ambient sweeper, bind matching local handles).
    BeginOwnerToMirrorGrace,
    /// `Mirror -> Solo`: release live ambient mirrors naturally to engine control (never teleport under map).
    ReleaseMirrorsNaturallyToWorld,
}

/// Deterministic authority-migration state tracker.
#[derive(Debug, Default)]
pub struct MigrationController {
    role: ZoneRoleMode,
    cell: (i16, i16),
    owner_to_mirror_grace_until_ms: f64,
}

impl MigrationController {
    pub fn reset(&mut self) {
        *self = MigrationController::default();
    }

    pub fn role(&self) -> ZoneRoleMode {
        self.role
    }

    /// Advances role state and returns the exact seamless transition action.
    pub fn observe_role(&mut self, next_role: ZoneRoleMode, cell: (i16, i16), now_ms: f64) -> RoleTransitionAction {
        let prev = self.role;
        let same_cell = (self.cell.0 - cell.0).abs() <= 1 && (self.cell.1 - cell.1).abs() <= 1;
        self.role = next_role;
        self.cell = cell;
        match (prev, next_role) {
            (ZoneRoleMode::Mirror, ZoneRoleMode::Owner) if same_cell => {
                self.owner_to_mirror_grace_until_ms = 0.0;
                RoleTransitionAction::AdoptMirrorsInPlace
            }
            (ZoneRoleMode::Owner, ZoneRoleMode::Mirror) if same_cell => {
                self.owner_to_mirror_grace_until_ms = now_ms + MIGRATION_ADOPTION_GRACE_MS;
                RoleTransitionAction::BeginOwnerToMirrorGrace
            }
            (ZoneRoleMode::Mirror, ZoneRoleMode::Solo) => {
                self.owner_to_mirror_grace_until_ms = 0.0;
                RoleTransitionAction::ReleaseMirrorsNaturallyToWorld
            }
            _ => {
                if next_role != ZoneRoleMode::Mirror {
                    self.owner_to_mirror_grace_until_ms = 0.0;
                }
                RoleTransitionAction::None
            }
        }
    }

    /// Whether the `Owner -> Mirror` in-place adoption grace window is currently active.
    pub fn in_adoption_grace(&self, now_ms: f64) -> bool {
        self.role == ZoneRoleMode::Mirror
            && self.owner_to_mirror_grace_until_ms > 0.0
            && now_ms < self.owner_to_mirror_grace_until_ms
    }
}

/// Whether an existing local entity matches a remote slot for zero-duplicate in-place
/// adoption (during `Owner -> Mirror` migration grace OR active-mission spatial dedup).
pub fn matches_spatial_adoption(
    local_model: u64,
    local_pos: Vec3,
    slot_model: u64,
    slot_pos: Vec3,
) -> bool {
    local_model != 0 && local_model == slot_model && far(local_pos, slot_pos) <= SPATIAL_ADOPT_RANGE_M
}

/// Computes the wire/IPC `priority_tier` (`0..=3`) for a scanned Owner vehicle.
pub fn slot_priority_tier_veh(dist_m: f32, speed_mps: f32, kind: PopVehKind, flags: u16) -> u8 {
    classify_veh_tier(dist_m, speed_mps, kind, flags, false).as_u8()
}

/// Computes the wire/IPC `priority_tier` (`0..=3`) for a scanned Owner pedestrian.
pub fn slot_priority_tier_ped(dist_m: f32, speed_mps: f32, kind: PopPedKind, flags: u16) -> u8 {
    classify_ped_tier(dist_m, speed_mps, kind, flags, false).as_u8()
}

/// Whether a Mirror `PopDespawn` reason requires releasing the live vehicle handle **in place**
/// (never pooling, hiding, or destroying it) because it was promoted to a `SharedVehicle`.
pub const fn is_hands_off_despawn_reason(reason: u8) -> bool {
    reason == pop_despawn_reason::PROMOTED_SHARED
}

/// Whether a `PopDespawn` event with `reason == SESSION_RESET` should be deferred to
/// `WorldPop::tick`'s [`MigrationController`] so a `Mirror -> Owner` or `Mirror -> Solo`
/// role transition adopts or releases live mirrors cleanly in place instead of tearing them
/// down before the updated `ZoneControlState` snapshot is processed.
pub const fn should_defer_despawn_for_session_reset(reason: u8) -> bool {
    reason == pop_despawn_reason::SESSION_RESET
}

/// Whether a Mirror entity should be removed because it disappeared from the census or
/// exceeded hard despawn range — explicitly NEVER expiring based on `age_ms` alone!
pub fn should_retire_mirror(
    present_in_census: bool,
    model_changed: bool,
    dist_from_local_m: Option<f32>,
    despawn_range_m: f32,
    _age_ms: u32,
) -> bool {
    if !present_in_census || model_changed {
        return true;
    }
    dist_from_local_m.is_some_and(|d| d > despawn_range_m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy_pools() -> PhysicalPoolState {
        PhysicalPoolState {
            health: HealthGate {
                ped_pool_pct: 30,
                veh_pool_pct: 25,
                alloc_frag_pct: 8,
                alloc_list_ok: true,
            },
            script_veh_used: 20,
            script_veh_cap: 100,
            pending_veh_used: 2,
            pending_veh_cap: 100,
            ped_pool_used: 180,
            ped_pool_cap: 600,
            veh_pool_used: 175,
            veh_pool_cap: 700,
            in_mission: false,
        }
    }

    #[test]
    fn full_pool_census_handles_over_192_96_and_over_255_and_measures_overflow() {
        // 1. Stress above 192/96 and above u8::MAX (255): 320 peds + 160 vehs (zero overflow).
        let mut peds_320: Vec<(u8, f32, u32)> = (1u32..=320).map(|i| (2, i as f32 * 0.4, i)).collect();
        let (admitted_p, ovf_p) = partition_census_admission(&mut peds_320, CENSUS_MAX_PEDS, |x| *x);
        assert_eq!(admitted_p, 320);
        assert_eq!(ovf_p, 0);

        let mut vehs_160: Vec<(u8, f32, u32)> = (1u32..=160).map(|i| (2, i as f32 * 0.7, i)).collect();
        let (admitted_v, ovf_v) = partition_census_admission(&mut vehs_160, CENSUS_MAX_VEHS, |x| *x);
        assert_eq!(admitted_v, 160);
        assert_eq!(ovf_v, 0);

        // 2. Full engine pool census: 600 peds + 700 vehicles (zero clipping!).
        let mut peds_600: Vec<(u8, f32, u32)> = (1u32..=600).map(|i| (3, i as f32 * 0.25, i)).collect();
        let (adm_600, ovf_600) = partition_census_admission(&mut peds_600, CENSUS_MAX_PEDS, |x| *x);
        assert_eq!(adm_600, 600);
        assert_eq!(ovf_600, 0);

        let mut vehs_700: Vec<(u8, f32, u32)> = (1u32..=700).map(|i| (3, i as f32 * 0.2, i)).collect();
        let (adm_700, ovf_700) = partition_census_admission(&mut vehs_700, CENSUS_MAX_VEHS, |x| *x);
        assert_eq!(adm_700, 700);
        assert_eq!(ovf_700, 0);

        // 3. Explicit measurable overflow above structural capacity: 650 peds -> 640 + 10; 780 vehs -> 768 + 12.
        let mut peds_650: Vec<(u8, f32, u32)> = (1u32..=650).map(|i| (3, i as f32 * 0.2, i)).collect();
        let (adm_p650, ovf_p650) = partition_census_admission(&mut peds_650, CENSUS_MAX_PEDS, |x| *x);
        assert_eq!(adm_p650, 640);
        assert_eq!(ovf_p650, 10);

        let mut vehs_780: Vec<(u8, f32, u32)> = (1u32..=780).map(|i| (3, i as f32 * 0.2, i)).collect();
        let (adm_v780, ovf_v780) = partition_census_admission(&mut vehs_780, CENSUS_MAX_VEHS, |x| *x);
        assert_eq!(adm_v780, 768);
        assert_eq!(ovf_v780, 12);

        // Verify FullPopFunnel u16 pending math works above 255 without u8 clamping.
        let funnel = FullPopFunnel {
            peds_detected: 650,
            peds_eligible: 650,
            peds_registered: 640,
            peds_materialized: 150,
            excl_census_overflow_peds: 10,
            vehs_detected: 780,
            vehs_eligible: 780,
            vehs_registered: 768,
            vehs_materialized: 76,
            excl_census_overflow_vehs: 12,
            ..FullPopFunnel::default()
        };
        assert_eq!(funnel.peds_pending(), 490);
        assert_eq!(funnel.vehs_pending(), 692);
        assert!(funnel.format_summary("mirror").contains("reg=768/elig=780/det=780 mat=76 pend=692 ovf=12"));
    }

    #[test]
    fn physical_ceilings_protect_script_veh_cap_pending_guard_and_dormant_shrink() {
        let mut p = healthy_pools();
        assert_eq!(p.script_veh_safe_ceiling(), 80);
        assert_eq!(p.script_veh_headroom(), 60);
        assert_eq!(p.dynamic_dormant_veh_cap(), MAX_DORMANT_VEHS);

        // In mission: reserve increases to 30 -> safe ceiling drops to 70.
        p.in_mission = true;
        assert_eq!(p.script_veh_safe_ceiling(), 70);
        p.script_veh_used = 58;
        assert_eq!(p.dynamic_dormant_veh_cap(), 0); // Evicts dormant vehicles BEFORE blocking live traffic!
        p.script_veh_used = 70;
        assert_eq!(p.script_veh_headroom(), 0);

        // Free roam ceiling at 80: blocks spawns cleanly without touching engine cap 100.
        p.in_mission = false;
        p.script_veh_used = 80;
        assert_eq!(p.script_veh_headroom(), 0);
        let mut gate = AdaptiveSpawnGate::default();
        assert!(!gate.take_veh(true, true, p, 1000.0));

        // PENDING_VEH_GUARD = 60 blocks even if script_veh headroom exists.
        p.script_veh_used = 10;
        p.pending_veh_used = 60;
        assert!(p.pending_veh_blocked());
        assert!(!gate.take_veh(true, true, p, 2000.0));
    }

    #[test]
    fn hysteresis_priority_replacement_swaps_far_parked_for_nearby_police_never_mission() {
        let mut pools = healthy_pools();
        pools.script_veh_used = 80; // At safe ceiling: 0 headroom.

        let cands = vec![
            RegVehCandidate {
                net_id: 10,
                band: VehPriorityBand::Mission,
                dist_m: 140.0,
                materialized: true,
                in_flight: false,
                promoted: false,
                has_seated_peds: false,
            },
            RegVehCandidate {
                net_id: 20,
                band: VehPriorityBand::ParkedAmbient,
                dist_m: 135.0,
                materialized: true,
                in_flight: false,
                promoted: false,
                has_seated_peds: false,
            },
            RegVehCandidate {
                net_id: 30,
                band: VehPriorityBand::Police,
                dist_m: 45.0,
                materialized: false,
                in_flight: false,
                promoted: false,
                has_seated_peds: false,
            },
        ];
        let rep = pick_headroom_veh_replacement(&cands, pools).expect("police should replace far parked car");
        assert_eq!(rep.demote_net_id, 20);
        assert_eq!(rep.admit_net_id, 30);

        // Never demotes a Mission or occupied vehicle even if it is far away.
        let mission_only = vec![
            cands[0],
            RegVehCandidate {
                net_id: 21,
                band: VehPriorityBand::ParkedAmbient,
                dist_m: 140.0,
                materialized: true,
                in_flight: false,
                promoted: false,
                has_seated_peds: true, // Occupied!
            },
            cands[2],
        ];
        assert_eq!(pick_headroom_veh_replacement(&mission_only, pools), None);

        // Same-band replacement respects 25 m hysteresis.
        let marginal_parked = vec![
            RegVehCandidate {
                net_id: 20,
                band: VehPriorityBand::ParkedAmbient,
                dist_m: 95.0,
                materialized: true,
                in_flight: false,
                promoted: false,
                has_seated_peds: false,
            },
            RegVehCandidate {
                net_id: 25,
                band: VehPriorityBand::ParkedAmbient,
                dist_m: 80.0, // Only 15 m closer (< 25 m hysteresis)
                materialized: false,
                in_flight: false,
                promoted: false,
                has_seated_peds: false,
            },
        ];
        assert_eq!(pick_headroom_veh_replacement(&marginal_parked, pools), None);
    }

    #[test]
    fn rotation_age_never_despawns_registered_mirror_and_owner_full_never_throttles_healthy_world() {
        // Large rotation age (18 s!) MUST NOT retire an entity still in the census!
        assert!(!should_retire_mirror(true, false, Some(120.0), 195.0, 18_000));
        // Explicit removal from census retires immediately.
        assert!(should_retire_mirror(false, false, Some(20.0), 195.0, 10));
        // Exceeding hard despawn range retires cleanly.
        assert!(should_retire_mirror(true, false, Some(210.0), 195.0, 50));

        // Under Full, healthy Owner keeps 100% untouched native density and disables surplus sweep.
        assert!(!should_run_owner_surplus_sweep(true, false));
        assert!(should_run_owner_surplus_sweep(false, false));
        assert_eq!(owner_full_pressure_density(40, 45), None);
        assert_eq!(owner_full_pressure_density(40, 68), Some((1.0, 0.35)));
        assert_eq!(owner_full_pressure_density(78, 40), Some((0.0, 1.0)));
    }

    #[test]
    fn migration_controller_handles_seamless_owner_mirror_solo_transitions_and_parked_skip() {
        let mut mig = MigrationController::default();
        assert_eq!(mig.observe_role(ZoneRoleMode::Mirror, (10, 10), 1000.0), RoleTransitionAction::None);
        assert_eq!(
            mig.observe_role(ZoneRoleMode::Owner, (10, 10), 2000.0),
            RoleTransitionAction::AdoptMirrorsInPlace
        );
        assert_eq!(
            mig.observe_role(ZoneRoleMode::Mirror, (10, 10), 3000.0),
            RoleTransitionAction::BeginOwnerToMirrorGrace
        );
        assert!(mig.in_adoption_grace(4000.0));
        assert!(!mig.in_adoption_grace(5600.0));
        assert_eq!(
            mig.observe_role(ZoneRoleMode::Solo, (10, 10), 6000.0),
            RoleTransitionAction::ReleaseMirrorsNaturallyToWorld
        );

        assert!(matches_spatial_adoption(0xdead, [10.0, 20.0, 3.0], 0xdead, [15.0, 20.0, 3.0]));
        assert!(!matches_spatial_adoption(0xdead, [10.0, 20.0, 3.0], 0xbeef, [10.0, 20.0, 3.0]));
        assert!(is_hands_off_despawn_reason(2));
        assert!(!is_hands_off_despawn_reason(0));

        // Settled parked vehicle skips per-frame steering natives for 500 ms unless woken.
        assert!(should_skip_parked_steer(
            false,
            vflag::HANDBRAKE,
            [0.0; 3],
            [10.0, 20.0, 5.0],
            [10.1, 20.1, 5.0],
            false,
            false,
            1000.0,
            1200.0
        ));
        assert!(!should_skip_parked_steer(
            false,
            vflag::ENGINE_ON,
            [0.0; 3],
            [10.0, 20.0, 5.0],
            [10.1, 20.1, 5.0],
            false,
            false,
            1000.0,
            1200.0
        ));
        assert!(!should_skip_parked_steer(
            false,
            vflag::HANDBRAKE | vflag::HORN,
            [0.0; 3],
            [10.0, 20.0, 5.0],
            [10.1, 20.1, 5.0],
            false,
            false,
            1000.0,
            1200.0
        ));
        assert!(!should_skip_parked_steer(
            false,
            vflag::HANDBRAKE,
            [0.0; 3],
            [10.0, 20.0, 5.0],
            [10.1, 20.1, 5.0],
            false,
            false,
            1000.0,
            1550.0
        ));
    }

    #[test]
    fn ped_pool_saturation_prioritizes_nearby_and_police_never_kicks_player_or_critical() {
        let mut pools = healthy_pools();
        // Below 75% watermark: no replacement needed.
        assert_eq!(pick_headroom_ped_replacement(&[], pools), None);

        // At 78% PED_POOL saturation: nearby Police or close ambient replaces distant (>= 85 m) ambient.
        pools.health.ped_pool_pct = 78;
        let cands = vec![
            RegPedCandidate {
                net_id: 1,
                band: PedPriorityBand::OnFootAmbient,
                dist_m: 150.0,
                materialized: true,
                in_flight: false,
                waiting_parent: false,
                protected: true, // Player / stand-in / protected -> NEVER touched!
            },
            RegPedCandidate {
                net_id: 2,
                band: PedPriorityBand::Mission,
                dist_m: 145.0,
                materialized: true,
                in_flight: false,
                waiting_parent: false,
                protected: false,
            },
            RegPedCandidate {
                net_id: 3,
                band: PedPriorityBand::SeatedOccupant,
                dist_m: 140.0,
                materialized: true,
                in_flight: false,
                waiting_parent: false,
                protected: false,
            },
            RegPedCandidate {
                net_id: 4,
                band: PedPriorityBand::OnFootAmbient,
                dist_m: 130.0,
                materialized: true,
                in_flight: false,
                waiting_parent: false,
                protected: false,
            },
            RegPedCandidate {
                net_id: 5,
                band: PedPriorityBand::Police,
                dist_m: 20.0,
                materialized: false,
                in_flight: false,
                waiting_parent: false,
                protected: false,
            },
        ];
        let rep = pick_headroom_ped_replacement(&cands, pools).expect("nearby police should replace distant ambient ped");
        assert_eq!(rep.demote_net_id, 4);
        assert_eq!(rep.admit_net_id, 5);

        // When only protected/Mission/Seated peds are materialized, NEVER demote any of them!
        let protected_only = vec![cands[0], cands[1], cands[2], cands[4]];
        assert_eq!(pick_headroom_ped_replacement(&protected_only, pools), None);

        // Nearby ambient ped (15 m) replaces distant ambient ped (130 m), respecting 25 m hysteresis.
        let nearby_ambient = vec![
            cands[3],
            RegPedCandidate {
                net_id: 6,
                band: PedPriorityBand::OnFootAmbient,
                dist_m: 15.0,
                materialized: false,
                in_flight: false,
                waiting_parent: false,
                protected: false,
            },
        ];
        let rep2 = pick_headroom_ped_replacement(&nearby_ambient, pools).expect("15 m ped replaces 130 m ped");
        assert_eq!(rep2.demote_net_id, 4);
        assert_eq!(rep2.admit_net_id, 6);

        // Waiting ped whose parent vehicle is not materialized yet must NOT trigger a premature eviction!
        let waiting_parent = vec![
            cands[3],
            RegPedCandidate {
                net_id: 7,
                band: PedPriorityBand::SeatedOccupant,
                dist_m: 10.0,
                materialized: false,
                in_flight: false,
                waiting_parent: true,
                protected: false,
            },
        ];
        assert_eq!(pick_headroom_ped_replacement(&waiting_parent, pools), None);

        // Seated compact position resolution, session-reset deferral, and bounded slot scan len.
        assert_eq!(resolve_seated_ped_pos([0.0, 0.0, 0.0], Some([42.0, -18.0, 5.0])), [42.0, -18.0, 5.0]);
        assert_eq!(resolve_seated_ped_pos([10.0, 20.0, 3.0], None), [10.0, 20.0, 3.0]);
        assert!(should_defer_despawn_for_session_reset(pop_despawn_reason::SESSION_RESET));
        assert!(!should_defer_despawn_for_session_reset(pop_despawn_reason::EXPLICIT_OWNER));
        assert_eq!(active_slot_scan_len(42, true, 768), 42);
        assert_eq!(active_slot_scan_len(999, true, 768), 768);
        assert_eq!(active_slot_scan_len(0, false, 768), 0);
        assert_eq!(active_slot_scan_len(0, true, 768), 768);
    }

    #[test]
    fn adoption_release_frees_ambient_and_police_but_protects_active_mission_and_hands_off() {
        // Free roam: Ambient, Police, and stale MissionLocked vehicles all release script mark.
        assert!(should_release_adopted_veh_mission_flag(PopVehKind::Ambient as u8, false, false));
        assert!(should_release_adopted_veh_mission_flag(PopVehKind::Police as u8, false, false));
        assert!(should_release_adopted_veh_mission_flag(PopVehKind::MissionLocked as u8, false, false));
        // Hands-off (ridden/shared) and active-mission vehicles stay untouched.
        assert!(!should_release_adopted_veh_mission_flag(PopVehKind::Ambient as u8, false, true));
        assert!(!should_release_adopted_veh_mission_flag(PopVehKind::MissionLocked as u8, true, false));
        assert!(should_release_adopted_veh_mission_flag(PopVehKind::Police as u8, true, false));

        // Peds: Ambient, Police, and Combat unblock AI and release script mark; active mission peds stay protected.
        assert!(should_unblock_adopted_ped_ai(PopPedKind::Ambient as u8, false, false));
        assert!(should_unblock_adopted_ped_ai(PopPedKind::Police as u8, false, false));
        assert!(should_unblock_adopted_ped_ai(PopPedKind::Combat as u8, false, true));
        assert!(!should_unblock_adopted_ped_ai(PopPedKind::MissionHostile as u8, false, true));
        assert!(!should_unblock_adopted_ped_ai(PopPedKind::Ambient as u8, true, true));

        assert!(should_release_adopted_ped_mission_flag(PopPedKind::Police as u8, false, false, false));
        assert!(!should_release_adopted_ped_mission_flag(PopPedKind::Police as u8, false, false, true));
        assert!(!should_release_adopted_ped_mission_flag(PopPedKind::MissionHostile as u8, false, true, false));
        assert!(!should_release_adopted_ped_mission_flag(PopPedKind::Ambient as u8, true, true, false));
    }

    #[test]
    fn full_initial_coverage_warm_gate_is_independent_of_cold_loads_and_respects_pressure() {
        let mut pools = healthy_pools();
        let mut gate = AdaptiveSpawnGate::default();

        // Warm models do not consume ModelBudget streaming slots.
        assert!(!should_gate_model_budget(true));
        assert!(should_gate_model_budget(false));
        assert!(can_launch_mirror_veh_ask(MAX_CONCURRENT_MIRROR_ASKS - 1, pools));
        assert!(!can_launch_mirror_veh_ask(MAX_CONCURRENT_MIRROR_ASKS, pools));

        // A cold vehicle load at t=1000 ms must NOT starve a warm vehicle on the same tick!
        assert!(gate.take_veh(true, false, pools, 1_000.0));
        assert!(gate.take_veh(true, true, pools, 1_000.0));
        // Second cold load is still conservatively throttled (350 ms), while warm ramps at 65 ms.
        assert!(!gate.take_veh(true, false, pools, 1_100.0));
        assert!(gate.take_veh(true, true, pools, 1_065.0));
        assert!(gate.take_veh(true, false, pools, 1_350.0));

        // 63 warm vehicles ramp in <= 4.5 s under healthy pools (vs ~9 s previously).
        let mut ramp_gate = AdaptiveSpawnGate::default();
        let mut spawned = 0usize;
        let mut t = 0.0;
        while spawned < 63 && t <= 4_500.0 {
            if ramp_gate.take_veh(true, true, pools, t) {
                spawned += 1;
            }
            t += 16.0;
        }
        assert_eq!(spawned, 63, "63 warm healthy vehicles must materialize within 4.5 s");

        // Under elevated fragmentation or pending vehicles, pacing steps back down immediately.
        pools.pending_veh_used = WARM_RAMP_MAX_PENDING_VEH;
        assert_eq!(AdaptiveSpawnGate::veh_interval_ms(true, true, pools), WARM_VEH_SPAWN_HEALTHY_MS);
        pools.health.alloc_frag_pct = WARM_SPAWN_MAX_ALLOC_FRAG_PCT;
        assert_eq!(AdaptiveSpawnGate::veh_interval_ms(true, true, pools), POP_VEH_SPAWN_MIN_MS);
    }
}
