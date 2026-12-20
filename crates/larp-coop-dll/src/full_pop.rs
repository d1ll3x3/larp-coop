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

use std::collections::HashMap;

use crate::health::{ENGINE_PED_CAP, ENGINE_SCRIPT_VEH_CAP};
use crate::layout::{PENDING_VEH_CAP, PENDING_VEH_GUARD};
use crate::pool::{
    HealthGate, MAX_DORMANT_VEHS, POP_EVICT_EARLY_PCT, POP_PED_SPAWN_MIN_MS, POP_VEH_SPAWN_MIN_MS,
    POP_WATERMARK_HALT_PCT, min_anchor_distance,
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

/// Owner capture admission radius (m) under `PopProfile::Full`: unbounded (`f32::INFINITY`) so
/// 100% of active eligible entities loaded by the engine (even `> 400 m`) enter the Full identity
/// census without any arbitrary radial cutoff (`excl_out_of_scope == 0`); network transmission and
/// physical materialization apply proximity budgets independently downstream.
pub const FULL_OWNER_SCAN_RANGE_M: f32 = f32::INFINITY;
/// Owner sticky exit radius (m) under `PopProfile::Full` (unbounded — entities retire only when
/// the engine unloads/destroys them or census exceeds `640p / 768v`).
pub const FULL_OWNER_EXIT_RANGE_M: f32 = f32::INFINITY;
/// Reference corridor distance (m) for bounded velocity-anticipation helpers and benchmarks.
pub const FULL_STREAM_CORRIDOR_REF_M: f32 = 260.0;
/// Distance hysteresis bonus (m) for already-registered Owner entities under `PopProfile::Full`.
pub const FULL_OWNER_STICKY_BONUS_M: f32 = 25.0;
/// Minimum plausible `VEHICLE_SCRIPT_COUNT` pool capacity on build `1.0.2.1` (hard cap `100`).
/// Guards against callers accidentally forwarding small pending-request counts (e.g. `1`) as
/// `script_veh_cap`, which would otherwise collapse `script_veh_safe_ceiling()` to `0`.
pub const MIN_VALID_SCRIPT_VEH_CAP: u16 = 60;
/// Maximum distance (m) at which an approaching registered vehicle may trigger `HeadroomDemoteGate`
/// to evict a distant parked ambient mirror (allows fast oncoming traffic up to `200 m` ahead to
/// preempt far parked cars smoothly while keeping ultra-far `> 200 m` census entries from thrashing slots).
pub const APPROACH_DEMOTE_MAX_DIST_M: f32 = 200.0;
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
    /// Normalized verified `VEHICLE_SCRIPT_COUNT` pool capacity (`<= 100`).
    /// Falls back to `ENGINE_SCRIPT_VEH_CAP` (`100`) when zero or implausibly small
    /// (`< MIN_VALID_SCRIPT_VEH_CAP`, e.g. a leaked async pending-request count like `1`).
    pub const fn effective_script_veh_cap(self) -> u16 {
        if self.script_veh_cap < MIN_VALID_SCRIPT_VEH_CAP || self.script_veh_cap > ENGINE_SCRIPT_VEH_CAP as u16 {
            ENGINE_SCRIPT_VEH_CAP as u16
        } else {
            self.script_veh_cap
        }
    }

    /// Safe upper bound on total engine `VEHICLE_SCRIPT_COUNT` (`<= 80` free roam, `<= 70` in mission).
    pub fn script_veh_safe_ceiling(self) -> u16 {
        let cap = self.effective_script_veh_cap();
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
        self.script_veh_cap = p.effective_script_veh_cap();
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
    /// `Solo -> Mirror`: clear stale Solo owner-ID tables (preventing cross-cluster `net_id` aliasing)
    /// while opening a `2,500 ms` spatial adoption grace window so overlapping local vehicles/peds adopt cleanly.
    BeginSoloToMirrorGrace,
    /// `Mirror -> Solo`: release live ambient mirrors naturally to engine control (never teleport under map).
    ReleaseMirrorsNaturallyToWorld,
}

/// Deterministic authority-migration state tracker.
#[derive(Debug, Default)]
pub struct MigrationController {
    observed: bool,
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
        if !self.observed {
            self.observed = true;
            self.role = next_role;
            self.cell = cell;
            self.owner_to_mirror_grace_until_ms = 0.0;
            return RoleTransitionAction::None;
        }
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
            (ZoneRoleMode::Solo, ZoneRoleMode::Mirror) => {
                self.owner_to_mirror_grace_until_ms = now_ms + MIGRATION_ADOPTION_GRACE_MS;
                RoleTransitionAction::BeginSoloToMirrorGrace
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

// ---- Dense-City Velocity Anticipation, Distant Model Preload, Safe Hysteresis Rotation & Face-Pop Guard ----

/// Minimum horizontal travel speed (m/s) before velocity-projected forward lead-anchor activates.
pub const CORRIDOR_LEAD_MIN_SPEED_MPS: f32 = 4.0;
/// Lookahead horizon (s) projected along horizontal velocity when moving (`<= CORRIDOR_LEAD_MAX_M`).
pub const CORRIDOR_LEAD_TIME_S: f32 = 2.0;
/// Maximum forward velocity projection (m) so driving shifts scope ahead along the road corridor
/// without blindly inflating the radial circle behind/beside the player.
pub const CORRIDOR_LEAD_MAX_M: f32 = 40.0;
/// Maximum physical distance (m) for bounded forward-corridor admission when a finite radial
/// `scan_range_m` is enforced (e.g. legacy/bounded stream checks; `Full` census uses unbounded
/// engine-loaded capture via `FULL_OWNER_SCAN_RANGE_M = f32::INFINITY`).
pub const FULL_OWNER_CORRIDOR_MAX_M: f32 = 320.0;
/// Maximum urgency-distance reduction (m) awarded to actively closing/approaching vehicles.
pub const APPROACH_URGENCY_MAX_BONUS_M: f32 = 55.0;
/// Forward-cone cosine threshold (`~70 deg` half-angle) for prioritization and view checks.
pub const FORWARD_CONE_DOT_MIN: f32 = 0.35;
/// Behind-view cosine threshold (`~99 deg` off travel/heading axis) for safe parked recycling.
pub const BEHIND_VIEW_DOT_MAX: f32 = -0.15;
/// Narrow nose-cone cosine threshold (`~45 deg` half-angle) directly ahead of a moving bumper.
pub const NOSE_CONE_DOT_MIN: f32 = 0.70;

/// Hard minimum spawn clearance (m) for ANY newly spawned (non-adopted) mirror vehicle so no
/// new spawn ever materializes inside the local player's vehicle or body.
pub const HARD_OVERLAP_CLEARANCE_M: f32 = 6.5;
/// Minimum distance (m) before a newly spawning moving ambient mirror vehicle may materialize
/// (prevents late moving traffic from popping right beside or in front of the player).
pub const FACE_POP_MOVING_AMBIENT_M: f32 = 16.0;
/// Minimum nose-cone clearance (m) for newly spawning moving ambient traffic ahead of a fast viewer.
pub const FACE_POP_NOSE_MOVING_M: f32 = 28.0;
/// Minimum nose-cone clearance (m) for newly spawning parked ambient cars directly in a fast lane.
pub const FACE_POP_NOSE_PARKED_M: f32 = 18.0;
/// Viewer horizontal speed (m/s) above which nose-cone face-pop protection engages.
pub const FACE_POP_FAST_VIEWER_MPS: f32 = 8.0;
/// Vehicle speed (m/s) classifying an ambient vehicle as moving for face-pop protection.
pub const FACE_POP_MOVING_VEH_MPS: f32 = 1.5;

/// Minimum distance (m) before an empty parked ambient mirror **behind** the viewer's travel
/// direction may be safely demoted when blocked at `VEHICLE_SCRIPT_COUNT` ceiling.
pub const FAR_BEHIND_PARKED_DEMOTE_MIN_M: f32 = 65.0;
/// Minimum distance (m) before an empty receding/behind `ActiveTraffic` mirror may be demoted
/// as a Tier-B fallback when no distant parked cars remain and urgent closer traffic is blocked.
pub const FAR_RECEDING_TRAFFIC_DEMOTE_MIN_M: f32 = 110.0;
/// Clear distance advantage (m) required for Tier-B receding-traffic replacement.
pub const RECEDING_REPLACE_HYSTERESIS_M: f32 = 40.0;
/// Minimum materialized residency time (ms) before a parked mirror may be demoted (prevents flicker).
pub const MIN_MIRROR_DWELL_MS: f64 = 3_000.0;
/// Minimum materialized residency time (ms) before a far receding traffic mirror may be demoted.
pub const MIN_TRAFFIC_DWELL_MS: f64 = 4_000.0;
/// Minimum cooldown (ms) between headroom demotions (`> POP_DESTROY_MIN_MS = 250 ms`), ensuring
/// Mirror never drains multiple live cars into `evict_queue` before the previous slot frees.
pub const HEADROOM_DEMOTE_COOLDOWN_MS: f64 = 350.0;

/// Maximum distinct upcoming vehicle models held warm in the distant preloader cache.
pub const MAX_PRELOADED_VEH_MODELS: usize = 6;
/// Maximum lifetime (ms) of a preloaded model hold without refresh (prevents stale streaming holds).
pub const PRELOAD_HOLD_TTL_MS: f64 = 12_000.0;
/// Timeout (ms) for an unfinished preload `RequestModel` before releasing its slot.
pub const PRELOAD_LOAD_TIMEOUT_MS: f64 = 5_000.0;
/// Grace window (ms) after a preloaded model leaves the upcoming queue before releasing it.
pub const PRELOAD_ABSENT_RELEASE_MS: f64 = 4_000.0;
/// Allocator fragmentation (%) ceiling above which distant model preloading pauses & releases.
pub const PRELOAD_MAX_ALLOC_FRAG_PCT: u8 = 50;

/// Local viewer kinematic snapshot (zero FFI, used by both Owner lead-anchor and Mirror scoring).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ViewerMotion {
    pub pos: Vec3,
    pub vel: Vec3,
    /// World heading in radians (title convention: forward XY = `[-sin(h), cos(h)]`).
    pub heading_rad: f32,
}

impl ViewerMotion {
    pub fn speed_xy(self) -> f32 {
        let s = self.vel[0].hypot(self.vel[1]);
        if s.is_finite() { s } else { 0.0 }
    }

    /// Unit 2D forward vector: horizontal velocity when moving `>= CORRIDOR_LEAD_MIN_SPEED_MPS`,
    /// otherwise heading direction.
    pub fn forward_xy(self) -> [f32; 2] {
        let speed = self.speed_xy();
        if speed >= CORRIDOR_LEAD_MIN_SPEED_MPS {
            [self.vel[0] / speed, self.vel[1] / speed]
        } else if self.heading_rad.is_finite() {
            [-self.heading_rad.sin(), self.heading_rad.cos()]
        } else {
            [0.0, 1.0]
        }
    }

    /// Clamped forward velocity anchor (`pos + vel_xy * 2.0 s`, max `40 m`) active only when
    /// moving `>= 4 m/s`, shifting road-traffic anticipation ahead without expanding behind/sides.
    pub fn lead_anchor(self) -> Option<Vec3> {
        let speed = self.speed_xy();
        if speed < CORRIDOR_LEAD_MIN_SPEED_MPS || !self.pos.iter().all(|c| c.is_finite()) {
            return None;
        }
        let fwd = self.forward_xy();
        let lead = (speed * CORRIDOR_LEAD_TIME_S).min(CORRIDOR_LEAD_MAX_M);
        Some([self.pos[0] + fwd[0] * lead, self.pos[1] + fwd[1] * lead, self.pos[2]])
    }
}

/// Spatial and approach evaluation of one vehicle relative to the local viewer.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VehSpatialEval {
    /// True 3D distance (m) from the local viewer.
    pub dist_m: f32,
    /// Horizontal closing speed (m/s); positive when the gap between viewer and vehicle is shrinking.
    pub closing_mps: f32,
    /// Cosine alignment (`-1.0..=1.0`) between viewer forward direction and vector to vehicle.
    pub forward_dot: f32,
    /// `true` when vehicle lies inside the viewer's forward cone (`>= FORWARD_CONE_DOT_MIN`).
    pub in_forward_cone: bool,
    /// `true` when vehicle lies behind the viewer's travel/heading plane (`<= BEHIND_VIEW_DOT_MAX`).
    pub behind_view: bool,
    /// Effective urgency distance (m; lower = higher materialization priority).
    pub urgency_dist_m: f32,
}

/// Evaluates distance, closing speed, view-cone alignment, and materialization urgency for a vehicle.
pub fn eval_vehicle_spatial(
    viewer: ViewerMotion,
    veh_pos: Vec3,
    veh_vel: Vec3,
    band: VehPriorityBand,
) -> VehSpatialEval {
    let dist_m = far(veh_pos, viewer.pos);
    let dx = veh_pos[0] - viewer.pos[0];
    let dy = veh_pos[1] - viewer.pos[1];
    let dxy = dx.hypot(dy);
    let fwd = viewer.forward_xy();
    let (forward_dot, closing_mps) = if dxy > 0.05 && dxy.is_finite() {
        let ux = dx / dxy;
        let uy = dy / dxy;
        let fdot = (ux * fwd[0] + uy * fwd[1]).clamp(-1.0, 1.0);
        let rvx = if viewer.vel[0].is_finite() { viewer.vel[0] } else { 0.0 }
            - if veh_vel[0].is_finite() { veh_vel[0] } else { 0.0 };
        let rvy = if viewer.vel[1].is_finite() { viewer.vel[1] } else { 0.0 }
            - if veh_vel[1].is_finite() { veh_vel[1] } else { 0.0 };
        let close = rvx * ux + rvy * uy;
        (fdot, if close.is_finite() { close } else { 0.0 })
    } else {
        (1.0, 0.0)
    };
    let in_forward_cone = dxy <= 0.05 || forward_dot >= FORWARD_CONE_DOT_MIN;
    let behind_view = dxy > 0.05 && forward_dot <= BEHIND_VIEW_DOT_MAX;

    let mut urgency = if dist_m.is_finite() { dist_m } else { f32::MAX };
    if closing_mps > 2.0 {
        urgency -= (closing_mps * 1.6).min(APPROACH_URGENCY_MAX_BONUS_M);
    }
    if in_forward_cone && band != VehPriorityBand::ParkedAmbient {
        urgency -= 12.0;
    }
    if behind_view && band == VehPriorityBand::ParkedAmbient {
        urgency += 30.0;
    } else if behind_view && closing_mps < -2.0 && band == VehPriorityBand::ActiveTraffic {
        urgency += 20.0;
    }
    VehSpatialEval {
        dist_m,
        closing_mps,
        forward_dot,
        in_forward_cone,
        behind_view,
        urgency_dist_m: urgency.max(0.0),
    }
}

/// Evaluates whether an Owner vehicle lies within scope and computes its effective priority
/// distance. Under `PopProfile::Full` with unbounded census (`scan_range_m == f32::INFINITY`),
/// EVERY finite engine-loaded vehicle (including `> 400 m`) is admitted with zero radial cutoff,
/// while forward `lead_anchors` reduce effective sort distance for approaching moving/critical
/// traffic. When a finite `scan_range_m` is supplied, admits forward moving/critical traffic early
/// along `lead_anchors` up to `FULL_OWNER_CORRIDOR_MAX_M` while keeping parked cars inside `scan_range_m`.
#[allow(clippy::too_many_arguments)]
pub fn owner_vehicle_within_scope(
    pos: Vec3,
    real_anchors: &[Vec3],
    lead_anchors: &[Vec3],
    is_moving_or_critical: bool,
    incumbent: bool,
    scan_range_m: f32,
    exit_range_m: f32,
    is_full: bool,
) -> Option<f32> {
    let d_real = min_anchor_distance(pos, real_anchors)?;
    if !d_real.is_finite() {
        return None;
    }
    if is_full && scan_range_m.is_infinite() {
        if is_moving_or_critical
            && !lead_anchors.is_empty()
            && let Some(d_lead) = min_anchor_distance(pos, lead_anchors)
        {
            return Some(d_real.min(d_lead));
        }
        return Some(d_real);
    }
    let max_real = if incumbent { exit_range_m } else { scan_range_m };
    if d_real <= max_real {
        return Some(d_real);
    }
    if is_full && is_moving_or_critical && !lead_anchors.is_empty() && d_real <= FULL_OWNER_CORRIDOR_MAX_M {
        let d_lead = min_anchor_distance(pos, lead_anchors)?;
        if d_lead <= scan_range_m {
            return Some(d_lead);
        }
    }
    None
}

/// Anti-face-pop clearance guard for newly spawning (non-adopted) mirrored vehicles:
/// - Always allows in-place adoption during `Owner -> Mirror` handover grace (`in_adopt_grace`).
/// - Always blocks direct physical overlap (`< 6.5 m`, even for Police/Mission).
/// - Blocks late moving ambient traffic popping inside `16 m` (or inside `28 m` directly ahead
///   of a fast-moving player's bumper) and parked ambient obstacles popping inside `18 m` directly
///   ahead of a fast-moving player.
pub fn should_defer_face_pop(
    band: VehPriorityBand,
    spatial: VehSpatialEval,
    veh_speed_xy: f32,
    viewer_speed_xy: f32,
    in_adopt_grace: bool,
) -> bool {
    if in_adopt_grace {
        return false;
    }
    if spatial.dist_m < HARD_OVERLAP_CLEARANCE_M {
        return true;
    }
    if matches!(band, VehPriorityBand::Mission | VehPriorityBand::Police) {
        return false;
    }
    let veh_moving = veh_speed_xy.is_finite() && veh_speed_xy >= FACE_POP_MOVING_VEH_MPS;
    let viewer_fast = viewer_speed_xy.is_finite() && viewer_speed_xy >= FACE_POP_FAST_VIEWER_MPS;
    if veh_moving {
        if spatial.dist_m < FACE_POP_MOVING_AMBIENT_M {
            return true;
        }
        if viewer_fast
            && spatial.forward_dot >= NOSE_CONE_DOT_MIN
            && spatial.closing_mps > 1.0
            && spatial.dist_m < FACE_POP_NOSE_MOVING_M
        {
            return true;
        }
    } else if viewer_fast && spatial.forward_dot >= NOSE_CONE_DOT_MIN && spatial.dist_m < FACE_POP_NOSE_PARKED_M {
        return true;
    }
    false
}

/// Reason a settled distant mirror vehicle was safely demoted back to `Deferred(ScriptVehHeadroom)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoteReason {
    /// Empty parked ambient mirror behind the viewer's travel direction (`>= 65 m`).
    ParkedBehind,
    /// Empty parked ambient mirror far from the viewer (`>= 80 m`).
    ParkedFar,
    /// Empty unpromoted receding/behind `ActiveTraffic` mirror (`>= 110 m`) yielding to urgent closer traffic.
    RecedingTraffic,
}

/// Direction-, dwell-, and face-pop-aware vehicle candidate for safe headroom rotation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SmartRegVehCandidate {
    pub net_id: u16,
    pub band: VehPriorityBand,
    pub spatial: VehSpatialEval,
    pub materialized: bool,
    pub in_flight: bool,
    pub promoted: bool,
    pub has_seated_peds: bool,
    pub face_pop_blocked: bool,
    pub resident_ms: f64,
}

/// Safe hysteresis replacement selected by [`HeadroomDemoteGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmartVehReplacement {
    pub demote_net_id: u16,
    pub admit_net_id: u16,
    pub reason: DemoteReason,
}

/// Outcome of one [`HeadroomDemoteGate::evaluate`] tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadroomReplaceOutcome {
    /// No headroom replacement needed or no safe demotable candidate qualifies.
    None,
    /// A waiting vehicle needs a slot, but Mirror is waiting for an in-flight vehicle eviction
    /// (`pending_veh_evictions > 0`) or the `350 ms` cooldown so it never cascades `61 -> 44`.
    WaitingForEvictionOrCooldown,
    /// Safe 1-for-1 demotion approved.
    Replace(SmartVehReplacement),
    /// Sync v3 S1 cascade guard (opt-in): the last demotion admitted nobody (its waiting
    /// vehicle never materialized nor went in flight), so demoting another live mirror would
    /// only lose it. Holds until the next probe of an exponential backoff.
    HaltedNoSlotFreed,
}

/// Time (ms) the admitted vehicle has to materialize (or at least go in flight) after its demotion.
pub const CASCADE_ADMIT_WINDOW_MS: f64 = 5_000.0;
/// Longest wait (ms) while the admitted vehicle is in flight; an ask that expires without
/// materializing is a failure, never a success.
pub const CASCADE_INFLIGHT_MAX_MS: f64 = 15_000.0;
/// First probe interval (ms) after a demotion that admitted nobody; doubles per failure.
pub const CASCADE_PROBE_BASE_MS: f64 = 15_000.0;
/// Probe interval cap (ms) for ordinary waiting vehicles (worst case 30 unadmitted demotions/h).
pub const CASCADE_PROBE_CAP_MS: f64 = 120_000.0;
/// Probe interval cap (ms) when the waiting vehicle is urgent (mission, police, or close or
/// approaching traffic): retried more often so nearby traffic is never blocked for good
/// (worst case 60 unadmitted demotions/h).
pub const CASCADE_PROBE_URGENT_CAP_MS: f64 = 60_000.0;

/// Anti-cascade headroom replacement controller enforcing `pending_veh_evictions == 0`,
/// `350 ms` cooldown, minimum residency dwell (`3-4 s`), out-of-view preference, and strict
/// immunity for Mission, Police, promoted, occupied, and nearby vehicles.
#[derive(Debug, Default)]
pub struct HeadroomDemoteGate {
    last_demote_ms: Option<f64>,
    /// Sync v3 S1: halt demotions that admit nobody (off by default).
    cascade_guard: bool,
    /// `(admitted net id, demotion time)` awaiting confirmation.
    pending_admit: Option<(u16, f64)>,
    /// Consecutive demotions that admitted nobody, and when the last one was settled.
    failures: u8,
    last_fail_ms: Option<f64>,
    /// Evaluations refused by the guard (cumulative, for telemetry).
    pub halted_total: u64,
    /// Demotions confirmed by a real admission / that admitted nobody (cumulative).
    pub admitted_total: u64,
    pub unadmitted_total: u64,
}

impl HeadroomDemoteGate {
    pub fn reset(&mut self) {
        self.last_demote_ms = None;
        self.pending_admit = None;
        self.failures = 0;
        self.last_fail_ms = None;
    }

    pub fn set_cascade_guard(&mut self, on: bool) {
        if self.cascade_guard != on {
            self.cascade_guard = on;
            self.pending_admit = None;
            self.failures = 0;
            self.last_fail_ms = None;
        }
    }

    /// Probe interval after `failures` demotions in a row that admitted nobody.
    pub fn probe_interval_ms(failures: u8, urgent: bool) -> f64 {
        let cap = if urgent { CASCADE_PROBE_URGENT_CAP_MS } else { CASCADE_PROBE_CAP_MS };
        (CASCADE_PROBE_BASE_MS * 2f64.powi(i32::from(failures.saturating_sub(1)).min(16))).min(cap)
    }

    fn urgent(c: &SmartRegVehCandidate) -> bool {
        matches!(c.band, VehPriorityBand::Mission | VehPriorityBand::Police)
            || (c.band == VehPriorityBand::ActiveTraffic
                && (c.spatial.dist_m <= 70.0 || (c.spatial.closing_mps >= 5.0 && c.spatial.dist_m <= 110.0)))
    }

    /// Runs [`Self::evaluate_inner`] behind the opt-in cascade guard. With the guard off this
    /// is exactly the RC5 behaviour. The guard only ever refuses a demotion; it never adds one.
    pub fn evaluate(
        &mut self,
        candidates: &[SmartRegVehCandidate],
        pools: PhysicalPoolState,
        pending_veh_evictions: usize,
        now_ms: f64,
    ) -> HeadroomReplaceOutcome {
        if !self.cascade_guard {
            return self.evaluate_inner(candidates, pools, pending_veh_evictions, now_ms);
        }
        // Settle the last demotion: a real admission is the waiting vehicle materializing.
        // In flight only extends the wait (an ask can expire). Counter dips are not used.
        if let Some((admit, at)) = self.pending_admit {
            let state = candidates.iter().find(|c| c.net_id == admit);
            let materialized = state.is_some_and(|c| c.materialized);
            let in_flight = state.is_some_and(|c| c.in_flight);
            let window = if in_flight { CASCADE_INFLIGHT_MAX_MS } else { CASCADE_ADMIT_WINDOW_MS };
            if materialized {
                self.pending_admit = None;
                self.failures = 0;
                self.admitted_total += 1;
            } else if now_ms < at || now_ms - at >= window {
                self.pending_admit = None;
                self.failures = self.failures.saturating_add(1);
                self.last_fail_ms = Some(now_ms);
                self.unadmitted_total += 1;
            } else {
                // Still inside the admission window: never stack a second demotion on top.
                return if pools.script_veh_headroom() == 0 {
                    HeadroomReplaceOutcome::WaitingForEvictionOrCooldown
                } else {
                    HeadroomReplaceOutcome::None
                };
            }
        }
        if self.failures > 0 {
            let urgent = candidates
                .iter()
                .filter(|c| !c.materialized && !c.in_flight && !c.promoted && !c.face_pop_blocked)
                .any(Self::urgent);
            let wait = Self::probe_interval_ms(self.failures, urgent);
            // The backoff runs from when the failure was settled, not from the demotion.
            let due = self.last_fail_ms.is_none_or(|t| now_ms < t || now_ms - t >= wait);
            if !due {
                if pools.script_veh_headroom() == 0 {
                    self.halted_total += 1;
                    return HeadroomReplaceOutcome::HaltedNoSlotFreed;
                }
                return HeadroomReplaceOutcome::None;
            }
        }
        let out = self.evaluate_inner(candidates, pools, pending_veh_evictions, now_ms);
        if let HeadroomReplaceOutcome::Replace(d) = out {
            self.pending_admit = Some((d.admit_net_id, now_ms));
        }
        out
    }

    fn evaluate_inner(
        &mut self,
        candidates: &[SmartRegVehCandidate],
        pools: PhysicalPoolState,
        pending_veh_evictions: usize,
        now_ms: f64,
    ) -> HeadroomReplaceOutcome {
        if pools.script_veh_headroom() > 0
            || pools.pending_veh_blocked()
            || pools.veh_pool_blocked()
            || pools.alloc_blocked()
        {
            return HeadroomReplaceOutcome::None;
        }
        let Some(best_waiting) = candidates
            .iter()
            .filter(|c| !c.materialized && !c.in_flight && !c.promoted && !c.face_pop_blocked)
            .min_by(|a, b| {
                a.band
                    .cmp(&b.band)
                    .then_with(|| a.spatial.urgency_dist_m.total_cmp(&b.spatial.urgency_dist_m))
                    .then_with(|| a.net_id.cmp(&b.net_id))
            })
        else {
            return HeadroomReplaceOutcome::None;
        };

        let in_cooldown = self
            .last_demote_ms
            .is_some_and(|prev| now_ms >= prev && now_ms - prev < HEADROOM_DEMOTE_COOLDOWN_MS);
        if pending_veh_evictions > 0 || in_cooldown {
            return HeadroomReplaceOutcome::WaitingForEvictionOrCooldown;
        }

        // Tier A (preferred): empty, unpromoted, settled ParkedAmbient behind view (>= 65 m) or far (>= 80 m).
        let tier_a = candidates
            .iter()
            .filter(|c| {
                c.materialized
                    && !c.promoted
                    && !c.has_seated_peds
                    && c.resident_ms >= MIN_MIRROR_DWELL_MS
                    && c.band == VehPriorityBand::ParkedAmbient
                    && ((c.spatial.behind_view && c.spatial.dist_m >= FAR_BEHIND_PARKED_DEMOTE_MIN_M)
                        || c.spatial.dist_m >= FAR_PARKED_DEMOTE_MIN_M)
            })
            .max_by(|a, b| {
                let score = |x: &SmartRegVehCandidate| {
                    x.spatial.dist_m
                        + if x.spatial.behind_view {
                            40.0
                        } else if !x.spatial.in_forward_cone {
                            15.0
                        } else {
                            0.0
                        }
                };
                score(a)
                    .total_cmp(&score(b))
                    .then_with(|| a.net_id.cmp(&b.net_id))
            });

        if let Some(worst) = tier_a {
            let wins = if best_waiting.band < worst.band {
                best_waiting.spatial.urgency_dist_m <= worst.spatial.dist_m + 30.0
                    || (best_waiting.spatial.closing_mps >= 4.0 && best_waiting.spatial.dist_m <= APPROACH_DEMOTE_MAX_DIST_M)
            } else if worst.spatial.behind_view && best_waiting.spatial.in_forward_cone {
                best_waiting.spatial.dist_m + 15.0 < worst.spatial.dist_m
            } else {
                best_waiting.spatial.dist_m + REPLACE_HYSTERESIS_M < worst.spatial.dist_m
            };
            if wins {
                self.last_demote_ms = Some(now_ms);
                let reason = if worst.spatial.behind_view {
                    DemoteReason::ParkedBehind
                } else {
                    DemoteReason::ParkedFar
                };
                return HeadroomReplaceOutcome::Replace(SmartVehReplacement {
                    demote_net_id: worst.net_id,
                    admit_net_id: best_waiting.net_id,
                    reason,
                });
            }
        }

        // Tier B (strict fallback): empty, unpromoted, settled (>= 4 s) far receding/behind ActiveTraffic
        // (>= 110 m) ONLY when Mission/Police or close/approaching ActiveTraffic is starved at `sc_cap`.
        let urgent_waiting = matches!(best_waiting.band, VehPriorityBand::Mission | VehPriorityBand::Police)
            || (best_waiting.band == VehPriorityBand::ActiveTraffic
                && (best_waiting.spatial.dist_m <= 70.0
                    || (best_waiting.spatial.closing_mps >= 5.0 && best_waiting.spatial.dist_m <= 110.0)));
        if urgent_waiting {
            let tier_b = candidates
                .iter()
                .filter(|c| {
                    c.materialized
                        && !c.promoted
                        && !c.has_seated_peds
                        && c.resident_ms >= MIN_TRAFFIC_DWELL_MS
                        && c.band == VehPriorityBand::ActiveTraffic
                        && c.spatial.dist_m >= FAR_RECEDING_TRAFFIC_DEMOTE_MIN_M
                        && (c.spatial.behind_view || c.spatial.closing_mps <= -2.0)
                })
                .max_by(|a, b| {
                    let score = |x: &SmartRegVehCandidate| {
                        x.spatial.dist_m + if x.spatial.behind_view { 35.0 } else { 0.0 }
                    };
                    score(a)
                        .total_cmp(&score(b))
                        .then_with(|| a.net_id.cmp(&b.net_id))
                });
            if let Some(worst) = tier_b {
                let wins = matches!(best_waiting.band, VehPriorityBand::Mission | VehPriorityBand::Police)
                    || (best_waiting.spatial.dist_m + RECEDING_REPLACE_HYSTERESIS_M < worst.spatial.dist_m);
                if wins {
                    self.last_demote_ms = Some(now_ms);
                    return HeadroomReplaceOutcome::Replace(SmartVehReplacement {
                        demote_net_id: worst.net_id,
                        admit_net_id: best_waiting.net_id,
                        reason: DemoteReason::RecedingTraffic,
                    });
                }
            }
        }

        HeadroomReplaceOutcome::None
    }
}

/// Entry tracked by [`ModelPreloadPlanner`] (zero engine FFI).
#[derive(Debug, Clone, Copy, PartialEq)]
struct PreloadSlot {
    model: u64,
    requested_at_ms: f64,
    last_needed_ms: f64,
    loaded: bool,
}

/// Action plan emitted by [`ModelPreloadPlanner::step`] for `WorldPop` to execute via `ModelHold`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PreloadStep {
    pub release_models: Vec<u64>,
    pub request_model: Option<u64>,
}

/// Bounded distant vehicle-model preloader strictly honoring `MAX_INFLIGHT_MODELS = 2`:
/// - Uses at most **1** streaming request at a time, and ONLY while `active_loading_models == 0`,
///   leaving at least 1 slot of `MAX_INFLIGHT_MODELS = 2` unconditionally free for immediate spawns.
/// - Holds at most [`MAX_PRELOADED_VEH_MODELS`] (`6`) upcoming models warm in memory so cars
///   queued behind `sc_cap` or approaching at `70..185 m` spawn warm (`HasModelLoaded == true`).
/// - Pauses and releases everything when allocator fragmentation `>= 50%` or blocked.
#[derive(Debug, Default)]
pub struct ModelPreloadPlanner {
    entries: Vec<PreloadSlot>,
    requests_total: u32,
    evictions_total: u32,
}

impl ModelPreloadPlanner {
    pub fn held_count(&self) -> usize {
        self.entries.len()
    }

    pub fn inflight_count(&self) -> usize {
        self.entries.iter().filter(|e| !e.loaded).count()
    }

    pub fn requests_total(&self) -> u32 {
        self.requests_total
    }

    pub fn evictions_total(&self) -> u32 {
        self.evictions_total
    }

    pub fn is_tracked(&self, model: u64) -> bool {
        self.entries.iter().any(|e| e.model == model)
    }

    pub fn is_warm(&self, model: u64) -> bool {
        self.entries.iter().any(|e| e.model == model && e.loaded)
    }

    pub fn mark_loaded(&mut self, model: u64) {
        if let Some(slot) = self.entries.iter_mut().find(|e| e.model == model) {
            slot.loaded = true;
        }
    }

    pub fn cancel_model(&mut self, model: u64) {
        self.entries.retain(|e| e.model != model);
    }

    pub fn clear(&mut self) -> Vec<u64> {
        self.entries.drain(..).map(|e| e.model).collect()
    }

    /// Evaluates desired upcoming vehicle models (ordered highest-urgency first) and returns
    /// which stale models to release and at most 1 model to pre-request this tick.
    pub fn step(
        &mut self,
        desired_models: &[u64],
        pools: PhysicalPoolState,
        active_loading_models: usize,
        now_ms: f64,
    ) -> PreloadStep {
        let mut out = PreloadStep::default();
        let frag_blocked = pools.alloc_blocked()
            || (pools.health.alloc_frag_pct != POOL_PCT_UNKNOWN
                && pools.health.alloc_frag_pct >= PRELOAD_MAX_ALLOC_FRAG_PCT);
        if frag_blocked {
            out.release_models = self.clear();
            return out;
        }

        // Refresh `last_needed_ms` for models still desired by queued/approaching vehicles.
        for e in &mut self.entries {
            if desired_models.contains(&e.model) {
                e.last_needed_ms = now_ms;
            }
        }

        // Release timed-out cold loads or stale/absent warm holds.
        let mut keep = Vec::with_capacity(self.entries.len());
        for e in self.entries.drain(..) {
            let expired = if !e.loaded {
                now_ms >= e.requested_at_ms && now_ms - e.requested_at_ms >= PRELOAD_LOAD_TIMEOUT_MS
            } else {
                (now_ms >= e.last_needed_ms && now_ms - e.last_needed_ms >= PRELOAD_ABSENT_RELEASE_MS)
                    || (now_ms >= e.requested_at_ms && now_ms - e.requested_at_ms >= PRELOAD_HOLD_TTL_MS)
            };
            if expired {
                out.release_models.push(e.model);
                self.evictions_total = self.evictions_total.saturating_add(1);
            } else {
                keep.push(e);
            }
        }
        self.entries = keep;

        // Only launch a new preload when no immediate spawn is loading AND no other preload is in flight.
        if active_loading_models > 0 || self.inflight_count() > 0 {
            return out;
        }
        let Some(&next_model) = desired_models
            .iter()
            .take(MAX_PRELOADED_VEH_MODELS)
            .find(|&&m| m != 0 && !self.is_tracked(m))
        else {
            return out;
        };

        if self.entries.len() >= MAX_PRELOADED_VEH_MODELS {
            // Evict the least-recently-needed loaded entry that is NOT in the top desired set.
            let top_desired = &desired_models[..desired_models.len().min(MAX_PRELOADED_VEH_MODELS)];
            let victim = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.loaded && !top_desired.contains(&e.model))
                .min_by(|(_, a), (_, b)| a.last_needed_ms.total_cmp(&b.last_needed_ms))
                .map(|(idx, _)| idx);
            let Some(vidx) = victim else {
                return out;
            };
            let old = self.entries.remove(vidx);
            out.release_models.push(old.model);
            self.evictions_total = self.evictions_total.saturating_add(1);
        }

        self.entries.push(PreloadSlot {
            model: next_model,
            requested_at_ms: now_ms,
            last_needed_ms: now_ms,
            loaded: false,
        });
        self.requests_total = self.requests_total.saturating_add(1);
        out.request_model = Some(next_model);
        out
    }
}

/// Verifiable Mirror dense-city quality telemetry: materialization distance buckets,
/// registration-to-materialization age, preload warm hits, safe rotations, face-pop guards,
/// and non-human animal preservation counts.
#[derive(Debug, Default, Clone)]
pub struct DensePopMetrics {
    first_seen_ms: HashMap<u16, f64>,
    pub mat_dist_lt20: u32,
    pub mat_dist_20_50: u32,
    pub mat_dist_50_100: u32,
    pub mat_dist_ge100: u32,
    pub mat_age_samples: u32,
    pub mat_age_sum_ms: f64,
    pub mat_age_max_ms: f64,
    pub spawn_warm_hits: u32,
    pub spawn_cold_misses: u32,
    pub defer_face_pop_tick: u16,
    pub defer_face_pop_total: u32,
    pub defer_evict_wait_total: u32,
    pub demotes_behind: u32,
    pub demotes_far: u32,
    pub demotes_receding: u32,
    pub animals_preserved_last_pass: u16,
    pub animals_preserved_total: u32,
    pub animals_synced_live: u16,
    pub prewarm_foreign_held: u16,
}

impl DensePopMetrics {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn begin_veh_tick(&mut self) {
        self.defer_face_pop_tick = 0;
    }

    /// Notes a registered census vehicle `net_id` at `now_ms` (retaining its earliest seen timestamp).
    pub fn note_registered(&mut self, net_id: u16, now_ms: f64) {
        if net_id != 0 {
            self.first_seen_ms.entry(net_id).or_insert(now_ms);
        }
    }

    /// Prunes `first_seen_ms` entries no longer present in the active census.
    pub fn retain_registered(&mut self, active: &HashMap<u16, usize>) {
        self.first_seen_ms.retain(|id, _| active.contains_key(id));
    }

    /// Prunes `first_seen_ms` against a `HashSet` (helper for pure offline tests).
    #[cfg(test)]
    pub fn retain_registered_set(&mut self, active: &std::collections::HashSet<u16>) {
        self.first_seen_ms.retain(|id, _| active.contains(id));
    }

    /// Records a Mirror vehicle transitioning to physically materialized (`Here`).
    pub fn record_materialized(&mut self, net_id: u16, dist_m: f32, now_ms: f64) {
        if dist_m < 20.0 {
            self.mat_dist_lt20 = self.mat_dist_lt20.saturating_add(1);
        } else if dist_m < 50.0 {
            self.mat_dist_20_50 = self.mat_dist_20_50.saturating_add(1);
        } else if dist_m < 100.0 {
            self.mat_dist_50_100 = self.mat_dist_50_100.saturating_add(1);
        } else {
            self.mat_dist_ge100 = self.mat_dist_ge100.saturating_add(1);
        }
        if let Some(seen) = self.first_seen_ms.get(&net_id).copied() {
            let age = (now_ms - seen).max(0.0);
            self.mat_age_samples = self.mat_age_samples.saturating_add(1);
            self.mat_age_sum_ms += age;
            if age > self.mat_age_max_ms {
                self.mat_age_max_ms = age;
            }
        }
    }

    pub fn record_spawn_warmth(&mut self, warm: bool) {
        if warm {
            self.spawn_warm_hits = self.spawn_warm_hits.saturating_add(1);
        } else {
            self.spawn_cold_misses = self.spawn_cold_misses.saturating_add(1);
        }
    }

    pub fn record_face_pop_defer(&mut self) {
        self.defer_face_pop_tick = self.defer_face_pop_tick.saturating_add(1);
        self.defer_face_pop_total = self.defer_face_pop_total.saturating_add(1);
    }

    pub fn record_evict_wait(&mut self) {
        self.defer_evict_wait_total = self.defer_evict_wait_total.saturating_add(1);
    }

    pub fn record_demote(&mut self, reason: DemoteReason) {
        match reason {
            DemoteReason::ParkedBehind => self.demotes_behind = self.demotes_behind.saturating_add(1),
            DemoteReason::ParkedFar => self.demotes_far = self.demotes_far.saturating_add(1),
            DemoteReason::RecedingTraffic => self.demotes_receding = self.demotes_receding.saturating_add(1),
        }
    }

    pub fn set_animals_preserved_pass(&mut self, count: u16) {
        self.animals_preserved_last_pass = count;
        self.animals_preserved_total = self.animals_preserved_total.saturating_add(u32::from(count));
    }

    pub fn set_animals_synced_live(&mut self, count: u16) {
        self.animals_synced_live = count;
    }

    pub fn set_prewarm_foreign_held(&mut self, count: u16) {
        self.prewarm_foreign_held = count;
    }

    pub fn avg_mat_age_ms(&self) -> f64 {
        if self.mat_age_samples == 0 {
            0.0
        } else {
            self.mat_age_sum_ms / f64::from(self.mat_age_samples)
        }
    }

    pub fn format_summary(&self, preload_reqs: u32, preload_held: usize, pending_veh_evict: usize) -> String {
        format!(
            "full_pop (mirror-qual): mat_dist(<20m={} 20-50m={} 50-100m={} 100m+={}) mat_age(avg={:.0}ms max={:.0}ms n={}) preload(req={} held={} foreign={} warm={} cold={}) rot(behind={} far={} reced={} wait={} evict_q_veh={}) guard(face_pop_now={} face_pop_tot={} animal_sync={} animal_keep={})",
            self.mat_dist_lt20,
            self.mat_dist_20_50,
            self.mat_dist_50_100,
            self.mat_dist_ge100,
            self.avg_mat_age_ms(),
            self.mat_age_max_ms,
            self.mat_age_samples,
            preload_reqs,
            preload_held,
            self.prewarm_foreign_held,
            self.spawn_warm_hits,
            self.spawn_cold_misses,
            self.demotes_behind,
            self.demotes_far,
            self.demotes_receding,
            self.defer_evict_wait_total,
            pending_veh_evict,
            self.defer_face_pop_tick,
            self.defer_face_pop_total,
            self.animals_synced_live,
            self.animals_preserved_last_pass,
        )
    }
}

// ---- Verified Non-Human Animal Sync & Option A Global Pre-Warm / Presence Policies ----

/// Maximum simultaneous mirrored non-human animals (`!IsPedHuman`) so flocks or ambient wildlife
/// never crowd out police, mission NPCs, drivers, or sidewalk human pedestrians.
pub const MAX_MIRROR_ANIMALS: usize = 16;
/// Maximum `PED_POOL` occupancy (%) under which new mirrored animals may materialize.
pub const ANIMAL_PED_POOL_MAX_PCT: u8 = 65;
/// Submergence threshold (`GetEntitySubmergedLevel`) above which an animal uses 3D aquatic tracking.
pub const ANIMAL_SUBMERGED_KINEMATIC_MIN: f32 = 0.35;
/// Minimum vertical separation (m) with vertical velocity to route flying/climbing wildlife to 3D tracking.
pub const ANIMAL_AIR_DZ_MIN_M: f32 = 0.40;
/// Distance (m) above which a 3D airborne/aquatic animal snaps smoothly to target coordinates.
pub const ANIMAL_KINEMATIC_WARP_M: f32 = 22.0;
/// Maximum distance (m) from the local player for pre-warming approaching foreign vehicle models
/// arriving via Layer 2 `RemotePopSnapshot` while local role is `Solo` or `Owner` (Option A global cache).
pub const GLOBAL_PREWARM_MAX_DIST_M: f32 = 450.0;
/// Maximum distance (m) at which a Mirror player physically admits/materializes a new foreign
/// vehicle or on-foot ped under `PopProfile::Full` (`40 m` strictly inside `FULL_MIRROR_DESPAWN_RANGE_M = 360 m`).
/// Entities projected in the `320..450 m` anticipatory ring pre-warm models ONLY without entering
/// a 60 Hz spawn/despawn thrash loop.
pub const FULL_MIRROR_MATERIALIZE_RANGE_M: f32 = 320.0;
/// Maximum distance (m) at which a Mirror player physically admits/materializes a new foreign
/// entity under legacy profiles (`10 m` strictly inside `MIRROR_DESPAWN_RANGE_M = 195 m`).
pub const LEGACY_MIRROR_MATERIALIZE_RANGE_M: f32 = 185.0;
/// Proposed Wire v30 `pop_pflag::NON_HUMAN` bit (bit 8); emitted automatically once `coop_proto::pop_pflag::KNOWN`
/// widens from `0x00ff` to `0x01ff`, while staying 100% wire-safe with `0x00ff` today.
pub const POP_PFLAG_NON_HUMAN_BIT: u16 = 1 << 8;

/// Returns `true` iff a Mirror entity at `dist_m` is inside the physical materialization ceiling
/// (strictly inside the despawn ceiling so Option A's `320..450 m` pre-warm band never thrashes).
#[inline]
pub fn should_admit_mirror_distance(dist_m: Option<f32>, is_full: bool) -> bool {
    let limit = if is_full {
        FULL_MIRROR_MATERIALIZE_RANGE_M
    } else {
        LEGACY_MIRROR_MATERIALIZE_RANGE_M
    };
    dist_m.is_none_or(|d| d.is_finite() && d <= limit)
}

/// Returns `POP_PFLAG_NON_HUMAN_BIT` for a non-human ped iff `known_mask` accepts bit 8 on the wire.
#[inline]
pub const fn non_human_flag_if_supported(is_human: bool, known_mask: u16) -> u16 {
    if !is_human && (known_mask & POP_PFLAG_NON_HUMAN_BIT) != 0 {
        POP_PFLAG_NON_HUMAN_BIT
    } else {
        0
    }
}

/// Species-safe movement mode for a mirrored non-human animal (`!IsPedHuman`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimalLocomotionMode {
    /// Grounded terrestrial wildlife (dogs, deer, coyotes, land alligators): native `TaskGoStraightToCoord` / `TaskStandStill`.
    GroundedTask,
    /// Airborne birds or deep aquatic wildlife (fish, sharks, swimming animals): smooth 3D coordinate/velocity tracking.
    Kinematic3D,
    /// Invalid/non-finite target coordinates: hold in place safely.
    Hold,
}

/// Decides whether a mirrored animal should be admitted into physical materialization.
/// Strictly respects `MAX_MIRROR_ANIMALS`, `ANIMAL_PED_POOL_MAX_PCT`, and allocator health.
pub fn should_allow_animal_materialization(
    live_animals: usize,
    pools: PhysicalPoolState,
    sync_enabled: bool,
) -> bool {
    if !sync_enabled || live_animals >= MAX_MIRROR_ANIMALS || pools.alloc_blocked() || pools.ped_pool_blocked() {
        return false;
    }
    pools.health.ped_pool_pct == POOL_PCT_UNKNOWN || pools.health.ped_pool_pct < ANIMAL_PED_POOL_MAX_PCT
}

/// Routes a mirrored non-human animal to grounded native ped tasks vs. 3D airborne/aquatic tracking.
pub fn classify_animal_locomotion(
    in_air: bool,
    submerged_level: f32,
    here: Vec3,
    target: Vec3,
    target_vel: Vec3,
) -> AnimalLocomotionMode {
    if !here.iter().all(|c| c.is_finite())
        || !target.iter().all(|c| c.is_finite())
        || !target_vel.iter().all(|c| c.is_finite())
    {
        return AnimalLocomotionMode::Hold;
    }
    let dz = (target[2] - here[2]).abs();
    let vz = target_vel[2].abs();
    if in_air || submerged_level >= ANIMAL_SUBMERGED_KINEMATIC_MIN || (dz >= ANIMAL_AIR_DZ_MIN_M && vz >= 0.4) {
        AnimalLocomotionMode::Kinematic3D
    } else {
        AnimalLocomotionMode::GroundedTask
    }
}

/// Computes a smooth, bounded 3D pose & velocity step for airborne birds or aquatic wildlife.
pub fn animal_kinematic_step(here: Vec3, target: Vec3, target_vel: Vec3) -> (Vec3, Vec3) {
    let dist = far(here, target);
    let next_pos = if dist > ANIMAL_KINEMATIC_WARP_M || dist < 0.08 {
        target
    } else {
        let alpha = (dist * 0.14).clamp(0.18, 0.55);
        [
            here[0] + (target[0] - here[0]) * alpha,
            here[1] + (target[1] - here[1]) * alpha,
            here[2] + (target[2] - here[2]) * alpha,
        ]
    };
    let speed = (target_vel[0] * target_vel[0] + target_vel[1] * target_vel[1] + target_vel[2] * target_vel[2]).sqrt();
    let clamped_vel = if speed > 25.0 && speed.is_finite() {
        let s = 25.0 / speed;
        [target_vel[0] * s, target_vel[1] * s, target_vel[2] * s]
    } else if speed.is_finite() {
        target_vel
    } else {
        [0.0; 3]
    };
    (next_pos, clamped_vel)
}

/// Selects approaching foreign vehicle models projected into Layer 2 `RemotePopSnapshot` while
/// local role is `Solo` or `Owner` (Option A global cache) for safe early model pre-warming
/// without ever spawning physical entities during `Solo`/`Owner`.
pub fn select_foreign_prewarm_models(
    viewer: ViewerMotion,
    slots: &[coop_ipc::PopVehSlot],
    max_models: usize,
) -> Vec<u64> {
    if max_models == 0 || slots.is_empty() || !viewer.pos.iter().all(|c| c.is_finite()) {
        return Vec::new();
    }
    let mut ranked: Vec<(VehPriorityBand, f32, u16, u64)> = Vec::new();
    for slot in slots {
        if slot.active == 0 || slot.net_id == 0 || slot.model_hash == 0 {
            continue;
        }
        if !slot.pos.iter().all(|c| c.is_finite()) {
            continue;
        }
        let d = far(slot.pos, viewer.pos);
        if d > GLOBAL_PREWARM_MAX_DIST_M {
            continue;
        }
        let speed_xy = slot.vel[0].hypot(slot.vel[1]);
        let band = classify_veh_band(slot.kind, slot.flags, speed_xy);
        let spatial = eval_vehicle_spatial(viewer, slot.pos, slot.vel, band);
        ranked.push((band, spatial.urgency_dist_m, slot.net_id, slot.model_hash));
    }
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.total_cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    let mut out = Vec::with_capacity(max_models.min(ranked.len()));
    for (_, _, _, model) in ranked {
        if !out.contains(&model) {
            out.push(model);
            if out.len() >= max_models {
                break;
            }
        }
    }
    out
}

/// Explicit presence breakdown separating local native engine entities from remotely synced
/// foreign entities so `Solo`, `Owner`, and `Mirror` telemetry can never conflate them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PopPresenceBreakdown {
    pub role: ZoneRoleMode,
    /// Native entities scanned locally on `Solo` or `Owner` (`0` on `Mirror`).
    pub local_peds_scanned: u16,
    pub local_vehs_scanned: u16,
    /// Foreign entities physically materialized from remote stream (`0` on `Solo` and `Owner`).
    pub synced_peds_live: u16,
    pub synced_vehs_live: u16,
    /// Verified non-human animals synced from Owner (`0` on `Solo`/`Owner`).
    pub synced_animals_live: u16,
    /// Local native animals spared on Mirror when Owner is not replicating animals.
    pub local_animals_kept: u16,
    /// Foreign global entities currently visible in Layer 2 IPC projection (for pre-warm / convergence).
    pub foreign_ipc_peds: u16,
    pub foreign_ipc_vehs: u16,
    /// Foreign vehicle models currently held warm in `ModelPreloadPlanner`.
    pub foreign_prewarm_held: u16,
}

impl PopPresenceBreakdown {
    /// Builds a role-consistent presence breakdown that enforces by construction:
    /// - `Solo` & `Owner` ALWAYS report `synced_*_live == 0` (local native entities are never counted as synced).
    /// - `Mirror` ALWAYS reports `local_*_scanned == 0` (only physically materialized remote entities count as synced).
    #[allow(clippy::too_many_arguments)]
    pub const fn for_role(
        role: ZoneRoleMode,
        local_peds: u16,
        local_vehs: u16,
        synced_peds: u16,
        synced_vehs: u16,
        synced_animals: u16,
        local_animals_kept: u16,
        foreign_ipc_peds: u16,
        foreign_ipc_vehs: u16,
        foreign_prewarm_held: u16,
    ) -> Self {
        match role {
            ZoneRoleMode::Solo | ZoneRoleMode::Owner => Self {
                role,
                local_peds_scanned: local_peds,
                local_vehs_scanned: local_vehs,
                synced_peds_live: 0,
                synced_vehs_live: 0,
                synced_animals_live: 0,
                local_animals_kept: 0,
                foreign_ipc_peds,
                foreign_ipc_vehs,
                foreign_prewarm_held,
            },
            ZoneRoleMode::Mirror => Self {
                role,
                local_peds_scanned: 0,
                local_vehs_scanned: 0,
                synced_peds_live: synced_peds,
                synced_vehs_live: synced_vehs,
                synced_animals_live: synced_animals,
                local_animals_kept,
                foreign_ipc_peds,
                foreign_ipc_vehs,
                foreign_prewarm_held,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard_cands(admit_state: Option<(u16, bool)>) -> Vec<SmartRegVehCandidate> {
        guard_cands_with(admit_state, false)
    }

    fn guard_cands_with(admit_state: Option<(u16, bool)>, admit_in_flight: bool) -> Vec<SmartRegVehCandidate> {
        let driving = ViewerMotion { pos: [0.0, 0.0, 0.0], vel: [25.0, 0.0, 0.0], heading_rad: 0.0 };
        let cand = |net_id, band, pos: Vec3, mat| SmartRegVehCandidate {
            net_id,
            band,
            spatial: eval_vehicle_spatial(driving, pos, [0.0; 3], band),
            materialized: mat,
            in_flight: false,
            promoted: false,
            has_seated_peds: false,
            face_pop_blocked: false,
            resident_ms: 10_000.0,
        };
        let mut v: Vec<SmartRegVehCandidate> = (0..20u16)
            .map(|i| cand(100 + i, VehPriorityBand::ParkedAmbient, [-80.0 - f32::from(i) * 5.0, 0.0, 0.0], true))
            .collect();
        // Waiting vehicles: a far parked one (not urgent) and, optionally, the admitted one's state.
        v.push(cand(1, VehPriorityBand::ParkedAmbient, [-60.0, 0.0, 0.0], false));
        if let Some((id, mat)) = admit_state
            && let Some(c) = v.iter_mut().find(|c| c.net_id == id)
        {
            c.materialized = mat;
            c.in_flight = admit_in_flight && !mat;
        }
        v
    }

    #[test]
    fn cascade_guard_in_flight_then_expiry_is_a_failure() {
        let mut pools = healthy_pools();
        pools.script_veh_used = 80;
        let mut gate = HeadroomDemoteGate::default();
        gate.set_cascade_guard(true);
        let first = gate.evaluate(&guard_cands(None), pools, 0, 10_000.0);
        let HeadroomReplaceOutcome::Replace(d) = first else { panic!("{first:?}") };
        // In flight past the plain 5 s window: still waiting, not a success.
        let flying = guard_cands_with(Some((d.admit_net_id, false)), true);
        assert_eq!(gate.evaluate(&flying, pools, 0, 16_000.0), HeadroomReplaceOutcome::WaitingForEvictionOrCooldown);
        assert_eq!(gate.admitted_total, 0);
        // The ask expires (back to waiting, never materialized) after the in-flight cap: failure.
        let expired = guard_cands(None);
        let out = gate.evaluate(&expired, pools, 0, 10_000.0 + CASCADE_INFLIGHT_MAX_MS);
        assert_eq!(gate.admitted_total, 0);
        assert_eq!(gate.unadmitted_total, 1);
        assert_eq!(out, HeadroomReplaceOutcome::HaltedNoSlotFreed, "no re-arm after an expired ask");
        // An in-flight state that never lands is also a failure at the cap.
        let mut g2 = HeadroomDemoteGate::default();
        g2.set_cascade_guard(true);
        let HeadroomReplaceOutcome::Replace(d2) = g2.evaluate(&guard_cands(None), pools, 0, 0.0) else { panic!() };
        let fly2 = guard_cands_with(Some((d2.admit_net_id, false)), true);
        assert_eq!(g2.evaluate(&fly2, pools, 0, CASCADE_INFLIGHT_MAX_MS), HeadroomReplaceOutcome::HaltedNoSlotFreed);
        assert_eq!((g2.admitted_total, g2.unadmitted_total), (0, 1));
    }

    /// Sync v3 S1: the opt-in cascade guard is keyed on real admissions, not counter dips.
    #[test]
    fn cascade_guard_off_is_rc5_behaviour() {
        let cands = guard_cands(None);
        let mut pools = healthy_pools();
        pools.script_veh_used = 80;
        let mut off = HeadroomDemoteGate::default();
        let n = (0..10)
            .filter(|&k| matches!(off.evaluate(&cands, pools, 0, 10_000.0 + f64::from(k) * 400.0), HeadroomReplaceOutcome::Replace(_)))
            .count();
        assert_eq!(n, 10);
    }

    #[test]
    fn cascade_guard_ignores_counter_oscillation_without_admission() {
        let cands = guard_cands(None); // the admitted vehicle (#1) never materializes
        let mut gate = HeadroomDemoteGate::default();
        gate.set_cascade_guard(true);
        let mut demotions = 0;
        for k in 0..200u32 {
            let mut pools = healthy_pools();
            pools.script_veh_used = [81, 80, 81][k as usize % 3]; // 81/80/81 never re-arms anything
            if pools.script_veh_headroom() > 0 {
                pools.script_veh_used = 80;
            }
            if matches!(gate.evaluate(&cands, pools, 0, 10_000.0 + f64::from(k) * 400.0), HeadroomReplaceOutcome::Replace(_)) {
                demotions += 1;
            }
        }
        // 80 s: first demotion at 10 s, failure settled at 15 s, probes at +15 s and +30 s.
        assert_eq!(demotions, 3, "oscillating counter must not re-arm demotions");
        assert_eq!(gate.admitted_total, 0);
        assert!(gate.halted_total > 0);
    }

    #[test]
    fn cascade_guard_bounds_losses_over_an_hour_without_admissions() {
        let cands = guard_cands(None);
        let mut pools = healthy_pools();
        pools.script_veh_used = 80;
        let mut gate = HeadroomDemoteGate::default();
        gate.set_cascade_guard(true);
        let mut demotions = 0u32;
        let mut t = 0.0;
        while t < 3_600_000.0 {
            if matches!(gate.evaluate(&cands, pools, 0, t), HeadroomReplaceOutcome::Replace(_)) {
                demotions += 1;
            }
            t += 400.0;
        }
        // Backoff 15, 30, 60, 120 s then the 120 s cap: about 30 per hour, not 240.
        assert!(demotions <= 35, "unadmitted demotions per hour must stay bounded, got {demotions}");
        assert!(demotions >= 20, "probing must continue so traffic is never blocked for good, got {demotions}");
    }

    #[test]
    fn cascade_guard_urgent_waiting_probes_sooner_and_admission_resets() {
        assert_eq!(HeadroomDemoteGate::probe_interval_ms(1, false), CASCADE_PROBE_BASE_MS);
        assert_eq!(HeadroomDemoteGate::probe_interval_ms(9, false), CASCADE_PROBE_CAP_MS);
        assert_eq!(HeadroomDemoteGate::probe_interval_ms(9, true), CASCADE_PROBE_URGENT_CAP_MS);

        let mut pools = healthy_pools();
        pools.script_veh_used = 80;
        let mut gate = HeadroomDemoteGate::default();
        gate.set_cascade_guard(true);
        let waiting = guard_cands(None);
        let first = gate.evaluate(&waiting, pools, 0, 10_000.0);
        let HeadroomReplaceOutcome::Replace(d) = first else { panic!("{first:?}") };
        // Inside the admission window no second demotion is stacked.
        assert_eq!(gate.evaluate(&waiting, pools, 0, 10_400.0), HeadroomReplaceOutcome::WaitingForEvictionOrCooldown);
        // The admitted vehicle materializes: success, demotions continue at the normal cadence.
        let admitted = guard_cands(Some((d.admit_net_id, true)));
        let next = gate.evaluate(&admitted, pools, 0, 11_000.0);
        assert_eq!(gate.admitted_total, 1);
        assert!(!matches!(next, HeadroomReplaceOutcome::HaltedNoSlotFreed));
    }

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

    #[test]
    fn dense_city_anticipation_preloader_face_pop_and_safe_rotation_invariants() {
        // 1. Velocity lead-anchor: 0 lead when slow/walking, clamped 40 m ahead when driving fast.
        let walking = ViewerMotion { pos: [0.0, 0.0, 0.0], vel: [2.0, 0.0, 0.0], heading_rad: 0.0 };
        assert_eq!(walking.lead_anchor(), None);
        let driving = ViewerMotion { pos: [0.0, 0.0, 0.0], vel: [25.0, 0.0, 0.0], heading_rad: 0.0 };
        assert_eq!(driving.lead_anchor(), Some([40.0, 0.0, 0.0]));

        // 1a. Unbounded Full census: admits EVERY engine-loaded vehicle even > 400 m (zero radial cutoff!),
        //     while biasing oncoming moving traffic ahead via the 40 m lead anchor.
        let real_anchors = [driving.pos];
        let lead_anchors = [driving.lead_anchor().unwrap()];
        let far_loaded_oncoming = owner_vehicle_within_scope(
            [620.0, 0.0, 0.0],
            &real_anchors,
            &lead_anchors,
            true,
            false,
            FULL_OWNER_SCAN_RANGE_M,
            FULL_OWNER_EXIT_RANGE_M,
            true,
        )
        .expect("Full census must admit engine-loaded vehicles > 400 m without arbitrary radial clip");
        let far_loaded_parked = owner_vehicle_within_scope(
            [620.0, 0.0, 0.0],
            &real_anchors,
            &lead_anchors,
            false,
            false,
            FULL_OWNER_SCAN_RANGE_M,
            FULL_OWNER_EXIT_RANGE_M,
            true,
        )
        .expect("Full census must admit engine-loaded parked vehicles > 400 m into identity registry");
        assert!(far_loaded_oncoming < far_loaded_parked, "lead anchor prioritizes oncoming traffic ({far_loaded_oncoming} < {far_loaded_parked})");

        // 1b. Bounded corridor window check (finite 260 m stream/corridor reference):
        //     admits oncoming traffic 30 m ahead of 260 m (`290 m`) via 40 m lead anchor, while
        //     keeping parked ambient and rear traffic inside the bounded radial stream window.
        let bounded_scan = FULL_STREAM_CORRIDOR_REF_M;
        let bounded_exit = FULL_STREAM_CORRIDOR_REF_M + 25.0;
        let ahead_corridor = bounded_scan + 30.0;
        let behind_far = -(bounded_scan + 15.0);
        assert!(
            owner_vehicle_within_scope(
                [ahead_corridor, 0.0, 0.0],
                &real_anchors,
                &lead_anchors,
                true,
                false,
                bounded_scan,
                bounded_exit,
                true
            )
            .is_some(),
            "approaching moving vehicle at {ahead_corridor} m ahead must admit early via 40 m lead anchor"
        );
        assert!(
            owner_vehicle_within_scope(
                [ahead_corridor, 0.0, 0.0],
                &real_anchors,
                &lead_anchors,
                false,
                false,
                bounded_scan,
                bounded_exit,
                true
            )
            .is_none(),
            "parked ambient beyond bounded window ({ahead_corridor} m) must NOT inflate corridor"
        );
        assert!(
            owner_vehicle_within_scope(
                [behind_far, 0.0, 0.0],
                &real_anchors,
                &lead_anchors,
                true,
                false,
                bounded_scan,
                bounded_exit,
                true
            )
            .is_none(),
            "moving car at {behind_far} m behind must NOT be admitted via forward lead anchor"
        );

        // 2. Approach urgency: oncoming car 100 m ahead closing at 40 m/s outranks rear parked car at 50 m.
        let oncoming = eval_vehicle_spatial(driving, [100.0, 0.0, 0.0], [-15.0, 0.0, 0.0], VehPriorityBand::ActiveTraffic);
        let rear_parked = eval_vehicle_spatial(driving, [-50.0, 0.0, 0.0], [0.0, 0.0, 0.0], VehPriorityBand::ParkedAmbient);
        assert!(oncoming.in_forward_cone && oncoming.closing_mps >= 39.0);
        assert!(rear_parked.behind_view);
        assert!(
            oncoming.urgency_dist_m < rear_parked.urgency_dist_m,
            "oncoming car ({:.1}) must outrank rear parked car ({:.1})",
            oncoming.urgency_dist_m,
            rear_parked.urgency_dist_m
        );

        // 3. Anti-face-pop guard: protects direct overlap (< 6.5 m) for ALL bands, blocks late moving ambient
        //    (< 16 m or < 28 m nose-cone) and fast-lane parked nose-cone (< 18 m), while allowing walking beside
        //    parked cars (9 m), Police/Mission outside 6.5 m, and in-place handover adoption!
        let overlap = eval_vehicle_spatial(driving, [4.0, 0.0, 0.0], [0.0; 3], VehPriorityBand::Police);
        assert!(should_defer_face_pop(VehPriorityBand::Police, overlap, 0.0, 25.0, false));
        assert!(!should_defer_face_pop(VehPriorityBand::Police, overlap, 0.0, 25.0, true), "adoption grace exempt");

        let police_10m = eval_vehicle_spatial(driving, [10.0, 0.0, 0.0], [-10.0, 0.0, 0.0], VehPriorityBand::Police);
        assert!(!should_defer_face_pop(VehPriorityBand::Police, police_10m, 10.0, 25.0, false));

        let nose_moving = eval_vehicle_spatial(driving, [24.0, 0.0, 0.0], [-10.0, 0.0, 0.0], VehPriorityBand::ActiveTraffic);
        assert!(should_defer_face_pop(VehPriorityBand::ActiveTraffic, nose_moving, 10.0, 25.0, false));
        let nose_parked = eval_vehicle_spatial(driving, [15.0, 0.0, 0.0], [0.0; 3], VehPriorityBand::ParkedAmbient);
        assert!(should_defer_face_pop(VehPriorityBand::ParkedAmbient, nose_parked, 0.0, 25.0, false));
        let walking_parked = eval_vehicle_spatial(walking, [9.0, 0.0, 0.0], [0.0; 3], VehPriorityBand::ParkedAmbient);
        assert!(!should_defer_face_pop(VehPriorityBand::ParkedAmbient, walking_parked, 0.0, 2.0, false));

        // 4. Safe headroom rotation: NEVER cascades while eviction pending or in 350 ms cooldown;
        //    NEVER demotes Mission, Police, occupied, promoted, or < 3 s fresh mirrors; prefers behind-view parked.
        let mut pools = healthy_pools();
        pools.script_veh_used = 80;
        let mut gate = HeadroomDemoteGate::default();
        let make_cand = |net_id, band, pos: Vec3, vel: Vec3, mat, occ, prom, res_ms| SmartRegVehCandidate {
            net_id,
            band,
            spatial: eval_vehicle_spatial(driving, pos, vel, band),
            materialized: mat,
            in_flight: false,
            promoted: prom,
            has_seated_peds: occ,
            face_pop_blocked: false,
            resident_ms: res_ms,
        };
        let cands = vec![
            make_cand(1, VehPriorityBand::ActiveTraffic, [55.0, 0.0, 0.0], [-15.0, 0.0, 0.0], false, false, false, 0.0),
            // Protected/ineligible materialized vehicles (must NEVER be chosen):
            make_cand(2, VehPriorityBand::Mission, [-130.0, 0.0, 0.0], [0.0; 3], true, false, false, 10_000.0),
            make_cand(3, VehPriorityBand::Police, [-130.0, 0.0, 0.0], [0.0; 3], true, false, false, 10_000.0),
            make_cand(4, VehPriorityBand::ParkedAmbient, [-130.0, 0.0, 0.0], [0.0; 3], true, true, false, 10_000.0),
            make_cand(5, VehPriorityBand::ParkedAmbient, [-130.0, 0.0, 0.0], [0.0; 3], true, false, true, 10_000.0),
            make_cand(6, VehPriorityBand::ParkedAmbient, [-130.0, 0.0, 0.0], [0.0; 3], true, false, false, 1_500.0),
            // Eligible: far parked ahead (95 m) vs parked behind (75 m) -> behind wins (75 + 40 = 115 > 95)!
            make_cand(7, VehPriorityBand::ParkedAmbient, [95.0, 0.0, 0.0], [0.0; 3], true, false, false, 5_000.0),
            make_cand(8, VehPriorityBand::ParkedAmbient, [-75.0, 0.0, 0.0], [0.0; 3], true, false, false, 5_000.0),
        ];
        // Blocked when a vehicle eviction is already pending (eliminates 60 Hz cascade!).
        assert_eq!(
            gate.evaluate(&cands, pools, 1, 10_000.0),
            HeadroomReplaceOutcome::WaitingForEvictionOrCooldown
        );
        // Approved once queue is clear: picks #8 (parked behind) over #7 (ahead) and never touches #2..#6.
        let picked = gate.evaluate(&cands, pools, 0, 10_000.0);
        assert_eq!(
            picked,
            HeadroomReplaceOutcome::Replace(SmartVehReplacement {
                demote_net_id: 8,
                admit_net_id: 1,
                reason: DemoteReason::ParkedBehind,
            })
        );
        // Cooldown holds for 350 ms even if eviction cleared immediately.
        assert_eq!(
            gate.evaluate(&cands, pools, 0, 10_200.0),
            HeadroomReplaceOutcome::WaitingForEvictionOrCooldown
        );

        // 5. Distant model preloader: strictly <= 1 inflight ONLY when active_loading == 0,
        //    respects MAX_PRELOADED_VEH_MODELS = 6, and clears immediately when alloc_frag >= 50%.
        let mut pre = ModelPreloadPlanner::default();
        let desired = [0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7];
        // Active immediate spawn loading -> preloader stays hands-off (never competes with MAX_INFLIGHT_MODELS = 2).
        let s0 = pre.step(&desired, healthy_pools(), 1, 1_000.0);
        assert_eq!(s0.request_model, None);
        // Idle -> requests 1 model.
        let s1 = pre.step(&desired, healthy_pools(), 0, 1_016.0);
        assert_eq!(s1.request_model, Some(0xA1));
        assert_eq!(pre.inflight_count(), 1);
        // Still loading -> will NOT launch a 2nd concurrent preload.
        let s2 = pre.step(&desired, healthy_pools(), 0, 1_050.0);
        assert_eq!(s2.request_model, None);
        // Once loaded, advances sequentially up to 6 distinct warm models.
        pre.mark_loaded(0xA1);
        for (i, &m) in desired[1..6].iter().enumerate() {
            let st = pre.step(&desired, healthy_pools(), 0, 1_200.0 + i as f64 * 100.0);
            assert_eq!(st.request_model, Some(m));
            pre.mark_loaded(m);
        }
        assert_eq!(pre.held_count(), MAX_PRELOADED_VEH_MODELS);
        // Allocator pressure >= 50% clears all preloads immediately.
        let mut pressured = healthy_pools();
        pressured.health.alloc_frag_pct = PRELOAD_MAX_ALLOC_FRAG_PCT;
        let cleared = pre.step(&desired, pressured, 0, 2_000.0);
        assert_eq!(cleared.release_models.len(), MAX_PRELOADED_VEH_MODELS);
        assert_eq!(pre.held_count(), 0);
    }

    #[test]
    fn dense_city_120_vehs_240_peds_44_slot_pressure_fast_traffic_before_vs_after() {
        use crate::pool::{DormantEntity, EntityRecyclePool, POP_DESTROY_MIN_MS};
        use std::collections::{HashSet, VecDeque};

        #[derive(Clone)]
        struct SimVeh {
            net_id: u16,
            band: VehPriorityBand,
            model: u64,
            pos: Vec3,
            vel: Vec3,
            occupied: bool,
            is_fast_oncoming: bool,
        }

        #[derive(Clone, Copy)]
        struct SimResult {
            min_live_mirrors: usize,
            max_pending_veh_evict: usize,
            demotes_total: usize,
            oncoming_entered: usize,
            oncoming_materialized: usize,
            oncoming_avg_mat_dist_m: f32,
            oncoming_avg_age_ms: f64,
            face_pop_ambient_spawns: usize,
            warm_spawn_hits: u32,
            cold_spawn_misses: u32,
            protected_demotes: usize,
            flicker_demotes: usize,
            max_inflight_models_seen: usize,
            peds_processed: usize,
        }

        // Build identical dense-city world: 120 vehicles + 240 peds (25 ped evictions constantly clogging
        // the destroy queue) + 36 non-mirror script vehicles (exactly 44 mirror slots available under the
        // hard 80/100 script-vehicle cap, matching the RC1 114 reg / 44 mat / 70 defer sc_cap incident!).
        let build_world = || -> Vec<SimVeh> {
            let mut v = Vec::with_capacity(120);
            let mut id = 1u16;
            // 4 Mission + 6 Police (must NEVER be demoted).
            for i in 0..4 {
                v.push(SimVeh {
                    net_id: id,
                    band: VehPriorityBand::Mission,
                    model: 0x100 + i as u64,
                    pos: [35.0 + i as f32 * 12.0, 8.0, 0.0],
                    vel: [0.0; 3],
                    occupied: false,
                    is_fast_oncoming: false,
                });
                id += 1;
            }
            for i in 0..6 {
                v.push(SimVeh {
                    net_id: id,
                    band: VehPriorityBand::Police,
                    model: 0x200 + (i % 2) as u64,
                    pos: [50.0 + i as f32 * 10.0, -10.0, 0.0],
                    vel: [12.0, 0.0, 0.0],
                    occupied: true,
                    is_fast_oncoming: false,
                });
                id += 1;
            }
            // 8 occupied moving ambient cars (must NEVER be demoted).
            for i in 0..8 {
                v.push(SimVeh {
                    net_id: id,
                    band: VehPriorityBand::ActiveTraffic,
                    model: 0x300 + (i % 4) as u64,
                    pos: [45.0 + i as f32 * 12.0, 14.0, 0.0],
                    vel: [18.0, 0.0, 0.0],
                    occupied: true,
                    is_fast_oncoming: false,
                });
                id += 1;
            }
            // 82 parked ambient cars (mix of behind, side, and far-ahead city street parking —
            // 26 of them start already materialized at t=0, filling the 44 slots along with Mission/Police/Occupied!).
            for i in 0..82 {
                let behind = i < 42;
                let x = if behind {
                    -68.0 - (i as f32) * 1.8
                } else {
                    25.0 + ((i - 42) as f32) * 3.0
                };
                let y = if i % 2 == 0 { 16.0 } else { -16.0 };
                v.push(SimVeh {
                    net_id: id,
                    band: VehPriorityBand::ParkedAmbient,
                    model: 0x400 + (i % 8) as u64,
                    pos: [x, y, 0.0],
                    vel: [0.0; 3],
                    occupied: false,
                    is_fast_oncoming: false,
                });
                id += 1;
            }
            // 20 fast oncoming city vehicles staggered down the avenue ahead (175..555 m -> all 20
            // sweep into scope and cross the fast-driving viewer at 36 m/s closing over 15 seconds!).
            for i in 0..20 {
                let start_x = 175.0 + i as f32 * 20.0;
                v.push(SimVeh {
                    net_id: id,
                    band: VehPriorityBand::ActiveTraffic,
                    model: 0x500 + (i % 5) as u64,
                    pos: [start_x, 3.0, 0.0],
                    vel: [-14.0, 0.0, 0.0],
                    occupied: false,
                    is_fast_oncoming: true,
                });
                id += 1;
            }
            assert_eq!(v.len(), 120);
            v
        };

        let run_sim = |smart: bool| -> SimResult {
            let mut vehs = build_world();
            // 240 dense-city peds (modelled as steady active count + 25 retired ped churn in evict queue).
            let total_peds = 240usize;
            let non_mirror_script_vehs: u16 = 36; // 80 - 36 = 44 available mirror slots (exact RC1 incident ratio!)
            let mut viewer = ViewerMotion { pos: [0.0, 0.0, 0.0], vel: [22.0, 0.0, 0.0], heading_rad: 0.0 };

            // Mirror live state: net_id -> materialized_at_ms (BTreeMap for 100% deterministic iteration)
            let mut live: std::collections::BTreeMap<u16, f64> = std::collections::BTreeMap::new();
            // Pre-populate 44 live mirrors at t=0: 4 Mission + 6 Police + 8 Occupied + 26 Parked (behind/far).
            for sv in &vehs {
                if live.len() >= 44 {
                    break;
                }
                if !sv.is_fast_oncoming && (sv.band != VehPriorityBand::ParkedAmbient || sv.pos[0] < -65.0) {
                    live.insert(sv.net_id, -10_000.0);
                }
            }
            assert_eq!(live.len(), 44);

            // Loading & Asking stages: net_id -> (model, ready_at_ms, is_cold_streaming)
            let mut loading: std::collections::BTreeMap<u16, (u64, f64, bool)> = std::collections::BTreeMap::new();
            let mut asking: std::collections::BTreeMap<u16, (u64, f64)> = std::collections::BTreeMap::new();

            // Eviction queues: legacy uses mixed FIFO (25 peds ahead of vehicles); smart uses EntityRecyclePool
            // (vehicle-first paced destroy at exact POP_DESTROY_MIN_MS = 250 ms).
            let mut legacy_evict_q: VecDeque<(bool, u16)> = VecDeque::new();
            let mut legacy_destroy_last = -1_000.0;
            let mut smart_pool = EntityRecyclePool::default();
            for p in 1..=25u64 {
                legacy_evict_q.push_back((false, p as u16));
                smart_pool.schedule_destroy(DormantEntity {
                    record: p as usize,
                    id: [p, p],
                    model_hash: 0x9000 + p,
                    kind_code: 0,
                    is_vehicle: false,
                    parked_at_ms: 0.0,
                });
            }

            let mut spawn_gate = AdaptiveSpawnGate::default();
            let mut headroom_gate = HeadroomDemoteGate::default();
            let mut preloader = ModelPreloadPlanner::default();
            let mut preload_ready_at: std::collections::BTreeMap<u64, f64> = std::collections::BTreeMap::new();
            let mut warm_models: HashSet<u64> = HashSet::new();
            let mut metrics = DensePopMetrics::default();

            let mut oncoming_first_seen: HashMap<u16, f64> = HashMap::new();
            let mut oncoming_mat_dists: Vec<f32> = Vec::new();
            let mut oncoming_mat_ages: Vec<f64> = Vec::new();
            let mut face_pop_ambient_spawns = 0usize;
            let mut demotes_total = 0usize;
            let mut protected_demotes = 0usize;
            let mut flicker_demotes = 0usize;
            let mut min_live_mirrors = live.len();
            let mut max_pending_veh_evict = 0usize;
            let mut max_inflight_models_seen = 0usize;

            // Simulate 15 seconds at 60 Hz (900 ticks, dt = 16.667 ms).
            let dt_s = 1.0f32 / 60.0;
            let dt_ms = 1_000.0 / 60.0;
            for tick in 0..900usize {
                let now = tick as f64 * dt_ms;
                // Advance viewer & moving vehicles along city avenue.
                viewer.pos[0] += viewer.vel[0] * dt_s;
                for sv in &mut vehs {
                    sv.pos[0] += sv.vel[0] * dt_s;
                    // Keep non-oncoming background parked/mission/police/occupied ring moving around the city avenue
                    // so realistic city density stays >= 114 vehicles throughout the 15 s drive.
                    if !sv.is_fast_oncoming && sv.band == VehPriorityBand::ParkedAmbient {
                        if sv.pos[0] < viewer.pos[0] - 185.0 {
                            sv.pos[0] = viewer.pos[0] + 135.0;
                            live.remove(&sv.net_id);
                        }
                    } else if !sv.is_fast_oncoming && sv.band != VehPriorityBand::ParkedAmbient {
                        sv.pos[0] += (viewer.vel[0] - sv.vel[0]) * dt_s;
                    }
                }
                // Steady dense-city ped churn (1 retired ped every 300 ms -> 240-ped city pressure).
                if tick > 0 && tick % 18 == 0 {
                    let tag = 1000 + tick as u64;
                    if smart {
                        smart_pool.schedule_destroy(DormantEntity {
                            record: tag as usize,
                            id: [tag, tag],
                            model_hash: 0x9500,
                            kind_code: 0,
                            is_vehicle: false,
                            parked_at_ms: now,
                        });
                    } else {
                        legacy_evict_q.push_back((false, (tag % 60_000) as u16));
                    }
                }

                // 1. Pump paced destroy queue (exact 250 ms engine pace for BOTH policies!).
                if smart {
                    let _ = smart_pool.poll_next_destroy(HealthGate::default(), now);
                } else if !legacy_evict_q.is_empty() && now - legacy_destroy_last >= POP_DESTROY_MIN_MS {
                    legacy_destroy_last = now;
                    legacy_evict_q.pop_front();
                }

                let pending_veh_evict = if smart {
                    smart_pool.pending_veh_evictions()
                } else {
                    legacy_evict_q.iter().filter(|&&(is_v, _)| is_v).count()
                };
                max_pending_veh_evict = max_pending_veh_evict.max(pending_veh_evict);

                // Count live physical script vehicles (non-mirror + materialized + asking + still-queued evictions).
                let script_veh_used = non_mirror_script_vehs
                    + live.len() as u16
                    + asking.len() as u16
                    + pending_veh_evict as u16;
                let pools = PhysicalPoolState {
                    health: HealthGate {
                        ped_pool_pct: 40, // 240 / 600 = 40%
                        veh_pool_pct: 32,
                        alloc_frag_pct: 12,
                        alloc_list_ok: true,
                    },
                    script_veh_used,
                    script_veh_cap: 100,
                    pending_veh_used: asking.len() as u16,
                    pending_veh_cap: 100,
                    ped_pool_used: total_peds as u16,
                    ped_pool_cap: 600,
                    veh_pool_used: 120,
                    veh_pool_cap: 700,
                    in_mission: false,
                };

                // 2. Scope census: legacy uses 145 m radial; smart uses 145 m radial + 40 m forward lead anchor
                //    for moving/critical traffic (up to 185 m ahead).
                const BENCH_SCAN_M: f32 = 145.0;
                const BENCH_EXIT_M: f32 = 170.0;
                let real_anchors = [viewer.pos];
                let lead_anchors: Vec<Vec3> = if smart { viewer.lead_anchor().into_iter().collect() } else { Vec::new() };
                let mut registered_idxs = Vec::new();
                let mut reg_set = HashSet::new();
                for (idx, sv) in vehs.iter().enumerate() {
                    let is_mov_or_crit = sv.band != VehPriorityBand::ParkedAmbient;
                    let inc = reg_set.contains(&sv.net_id) || live.contains_key(&sv.net_id);
                    let in_scope = if smart {
                        owner_vehicle_within_scope(
                            sv.pos,
                            &real_anchors,
                            &lead_anchors,
                            is_mov_or_crit,
                            inc,
                            BENCH_SCAN_M,
                            BENCH_EXIT_M,
                            true,
                        )
                        .is_some()
                    } else {
                        far(sv.pos, viewer.pos) <= if inc { BENCH_EXIT_M } else { BENCH_SCAN_M }
                    };
                    if in_scope {
                        registered_idxs.push(idx);
                        reg_set.insert(sv.net_id);
                        metrics.note_registered(sv.net_id, now);
                        if sv.is_fast_oncoming {
                            oncoming_first_seen.entry(sv.net_id).or_insert(now);
                        }
                    }
                }
                metrics.retain_registered_set(&reg_set);

                // Retire live mirrors that exited > 190 m scope.
                let gone: Vec<u16> = live
                    .keys()
                    .copied()
                    .filter(|nid| {
                        !reg_set.contains(nid)
                            || vehs
                                .iter()
                                .find(|s| s.net_id == *nid)
                                .is_some_and(|s| far(s.pos, viewer.pos) > 195.0)
                    })
                    .collect();
                for nid in gone {
                    live.remove(&nid);
                    if smart {
                        smart_pool.park_veh_with_cap(
                            DormantEntity {
                                record: usize::from(nid) + 10_000,
                                id: [u64::from(nid), tick as u64],
                                model_hash: 0x400,
                                kind_code: 0,
                                is_vehicle: true,
                                parked_at_ms: now,
                            },
                            0,
                        );
                    } else {
                        legacy_evict_q.push_back((true, nid));
                    }
                }

                // 3. Headroom replacement at script_veh_headroom() == 0.
                if pools.script_veh_headroom() == 0 {
                    if smart {
                        let cands: Vec<SmartRegVehCandidate> = registered_idxs
                            .iter()
                            .map(|&idx| {
                                let sv = &vehs[idx];
                                let spatial = eval_vehicle_spatial(viewer, sv.pos, sv.vel, sv.band);
                                let mat_at = live.get(&sv.net_id).copied();
                                let materialized = mat_at.is_some();
                                let in_flight = loading.contains_key(&sv.net_id) || asking.contains_key(&sv.net_id);
                                let speed_xy = sv.vel[0].hypot(sv.vel[1]);
                                SmartRegVehCandidate {
                                    net_id: sv.net_id,
                                    band: sv.band,
                                    spatial,
                                    materialized,
                                    in_flight,
                                    promoted: false,
                                    has_seated_peds: sv.occupied,
                                    face_pop_blocked: !materialized
                                        && !in_flight
                                        && should_defer_face_pop(sv.band, spatial, speed_xy, viewer.speed_xy(), false),
                                    resident_ms: mat_at.map_or(0.0, |t| (now - t).max(0.0)),
                                }
                            })
                            .collect();
                        if let HeadroomReplaceOutcome::Replace(dec) =
                            headroom_gate.evaluate(&cands, pools, pending_veh_evict, now)
                            && let Some(mat_at) = live.remove(&dec.demote_net_id)
                        {
                            demotes_total += 1;
                            if now - mat_at < MIN_MIRROR_DWELL_MS {
                                flicker_demotes += 1;
                            }
                            let sv = vehs.iter().find(|x| x.net_id == dec.demote_net_id).unwrap();
                            if matches!(sv.band, VehPriorityBand::Mission | VehPriorityBand::Police) || sv.occupied {
                                protected_demotes += 1;
                            }
                            metrics.record_demote(dec.reason);
                            smart_pool.park_veh_with_cap(
                                DormantEntity {
                                    record: usize::from(dec.demote_net_id) + 20_000,
                                    id: [u64::from(dec.demote_net_id), tick as u64 + 1000],
                                    model_hash: sv.model,
                                    kind_code: 0,
                                    is_vehicle: true,
                                    parked_at_ms: now,
                                },
                                0,
                            );
                        }
                    } else {
                        let cands: Vec<RegVehCandidate> = registered_idxs
                            .iter()
                            .map(|&idx| {
                                let sv = &vehs[idx];
                                RegVehCandidate {
                                    net_id: sv.net_id,
                                    band: sv.band,
                                    dist_m: far(sv.pos, viewer.pos),
                                    materialized: live.contains_key(&sv.net_id),
                                    in_flight: loading.contains_key(&sv.net_id) || asking.contains_key(&sv.net_id),
                                    promoted: false,
                                    has_seated_peds: sv.occupied,
                                }
                            })
                            .collect();
                        if let Some(dec) = pick_headroom_veh_replacement(&cands, pools)
                            && live.remove(&dec.demote_net_id).is_some()
                        {
                            demotes_total += 1;
                            legacy_evict_q.push_back((true, dec.demote_net_id));
                        }
                    }
                }

                // 4. Advance Loading (400 ms cold / 0 ms warm) and Asking (100 ms async engine vehicle ask).
                let done_load: Vec<(u16, u64)> = loading
                    .iter()
                    .filter(|&(_, &(_, ready_at, _))| now >= ready_at)
                    .map(|(&nid, &(m, _, _))| (nid, m))
                    .collect();
                for (nid, m) in done_load {
                    loading.remove(&nid);
                    warm_models.insert(m);
                    if can_launch_mirror_veh_ask(asking.len(), pools) {
                        asking.insert(nid, (m, now + 100.0));
                    }
                }
                let done_ask: Vec<u16> = asking
                    .iter()
                    .filter(|&(_, &(_, ready_at))| now >= ready_at)
                    .map(|(&nid, _)| nid)
                    .collect();
                for nid in done_ask {
                    asking.remove(&nid);
                    if let Some(sv) = vehs.iter().find(|x| x.net_id == nid) {
                        let spatial = eval_vehicle_spatial(viewer, sv.pos, sv.vel, sv.band);
                        live.insert(nid, now);
                        metrics.record_materialized(nid, spatial.dist_m, now);
                        if sv.is_fast_oncoming {
                            oncoming_mat_dists.push(spatial.dist_m);
                            if let Some(&seen) = oncoming_first_seen.get(&nid) {
                                oncoming_mat_ages.push((now - seen).max(0.0));
                            }
                        }
                        if sv.band == VehPriorityBand::ActiveTraffic && spatial.dist_m < FACE_POP_MOVING_AMBIENT_M {
                            face_pop_ambient_spawns += 1;
                        }
                    }
                }

                // 5. Sort registered candidates & spawn within exact engine caps.
                let mut order: Vec<(VehPriorityBand, f32, usize, VehSpatialEval)> = registered_idxs
                    .iter()
                    .map(|&idx| {
                        let sv = &vehs[idx];
                        let spatial = eval_vehicle_spatial(viewer, sv.pos, sv.vel, sv.band);
                        let key_d = if smart { spatial.urgency_dist_m } else { spatial.dist_m };
                        (sv.band, key_d, idx, spatial)
                    })
                    .collect();
                order.sort_by(|a, b| {
                    a.0.cmp(&b.0)
                        .then_with(|| a.1.total_cmp(&b.1))
                        .then_with(|| vehs[a.2].net_id.cmp(&vehs[b.2].net_id))
                });

                // Poll preloader finishes (400 ms streaming time).
                if smart {
                    let finished_pre: Vec<u64> = preload_ready_at
                        .iter()
                        .filter(|&(_, &ready_at)| now >= ready_at)
                        .map(|(&m, _)| m)
                        .collect();
                    for m in finished_pre {
                        preload_ready_at.remove(&m);
                        preloader.mark_loaded(m);
                        warm_models.insert(m);
                    }
                }

                let cold_loading_now = |ld: &std::collections::BTreeMap<u16, (u64, f64, bool)>| {
                    ld.values().filter(|&&(_, _, is_cold)| is_cold).count()
                };
                max_inflight_models_seen =
                    max_inflight_models_seen.max(cold_loading_now(&loading) + preload_ready_at.len());

                for &(band, _, idx, spatial) in &order {
                    let sv = &vehs[idx];
                    if live.contains_key(&sv.net_id)
                        || loading.contains_key(&sv.net_id)
                        || asking.contains_key(&sv.net_id)
                    {
                        continue;
                    }
                    let speed_xy = sv.vel[0].hypot(sv.vel[1]);
                    if smart && should_defer_face_pop(band, spatial, speed_xy, viewer.speed_xy(), false) {
                        metrics.record_face_pop_defer();
                        continue;
                    }
                    if pools.script_veh_headroom() == 0 || pools.pending_veh_blocked() {
                        continue;
                    }
                    let model_warm = warm_models.contains(&sv.model);
                    let inflight_now = cold_loading_now(&loading) + preload_ready_at.len();
                    if should_gate_model_budget(model_warm) && inflight_now >= MAX_INFLIGHT_MODELS {
                        continue;
                    }
                    if !spawn_gate.take_veh(true, model_warm, pools, now) {
                        continue;
                    }
                    metrics.record_spawn_warmth(model_warm);
                    if model_warm {
                        // Warm model transitions immediately Loading -> Asking on the same tick (0 ModelBudget slots!).
                        if can_launch_mirror_veh_ask(asking.len(), pools) {
                            asking.insert(sv.net_id, (sv.model, now + 100.0));
                        }
                    } else {
                        loading.insert(sv.net_id, (sv.model, now + 400.0, true));
                    }
                    break;
                }

                // 6. Distant model preloader (smart only; runs ONLY when zero cold spawns are loading).
                if smart {
                    let mut desired = Vec::new();
                    for &(_, _, idx, _) in &order {
                        let sv = &vehs[idx];
                        if live.contains_key(&sv.net_id) || loading.contains_key(&sv.net_id) || asking.contains_key(&sv.net_id) {
                            continue;
                        }
                        if !desired.contains(&sv.model)
                            && (preloader.is_tracked(sv.model) || !warm_models.contains(&sv.model))
                        {
                            desired.push(sv.model);
                        }
                        if desired.len() >= MAX_PRELOADED_VEH_MODELS * 2 {
                            break;
                        }
                    }
                    let step = preloader.step(&desired, pools, cold_loading_now(&loading), now);
                    for rel in step.release_models {
                        preload_ready_at.remove(&rel);
                    }
                    if let Some(req) = step.request_model {
                        preload_ready_at.insert(req, now + 400.0);
                    }
                }

                let inflight_after = cold_loading_now(&loading) + preload_ready_at.len();
                max_inflight_models_seen = max_inflight_models_seen.max(inflight_after);
                min_live_mirrors = min_live_mirrors.min(live.len());
            }

            let oncoming_avg_mat_dist_m = if oncoming_mat_dists.is_empty() {
                0.0
            } else {
                oncoming_mat_dists.iter().sum::<f32>() / oncoming_mat_dists.len() as f32
            };
            let oncoming_avg_age_ms = if oncoming_mat_ages.is_empty() {
                0.0
            } else {
                oncoming_mat_ages.iter().sum::<f64>() / oncoming_mat_ages.len() as f64
            };
            SimResult {
                min_live_mirrors,
                max_pending_veh_evict,
                demotes_total,
                oncoming_entered: oncoming_first_seen.len(),
                oncoming_materialized: oncoming_mat_dists.len(),
                oncoming_avg_mat_dist_m,
                oncoming_avg_age_ms,
                face_pop_ambient_spawns,
                warm_spawn_hits: metrics.spawn_warm_hits,
                cold_spawn_misses: metrics.spawn_cold_misses,
                protected_demotes,
                flicker_demotes,
                max_inflight_models_seen,
                peds_processed: total_peds,
            }
        };

        let before = run_sim(false);
        let after = run_sim(true);
        eprintln!(
            "DENSE_CITY_BENCH (120v/240p, 44 slots @ 80/100, 15s @ 22m/s):\n  BEFORE: min_live={} max_evict_q_veh={} demotes={} oncoming={}/{} avg_dist={:.1}m avg_age={:.0}ms face_pop={} warm={} cold={} max_inflight={}\n  AFTER:  min_live={} max_evict_q_veh={} demotes={} oncoming={}/{} avg_dist={:.1}m avg_age={:.0}ms face_pop={} warm={} cold={} max_inflight={}",
            before.min_live_mirrors,
            before.max_pending_veh_evict,
            before.demotes_total,
            before.oncoming_materialized,
            before.oncoming_entered,
            before.oncoming_avg_mat_dist_m,
            before.oncoming_avg_age_ms,
            before.face_pop_ambient_spawns,
            before.warm_spawn_hits,
            before.cold_spawn_misses,
            before.max_inflight_models_seen,
            after.min_live_mirrors,
            after.max_pending_veh_evict,
            after.demotes_total,
            after.oncoming_materialized,
            after.oncoming_entered,
            after.oncoming_avg_mat_dist_m,
            after.oncoming_avg_age_ms,
            after.face_pop_ambient_spawns,
            after.warm_spawn_hits,
            after.cold_spawn_misses,
            after.max_inflight_models_seen,
        );

        // Hard safety invariants (NEVER relaxed):
        assert_eq!(after.peds_processed, 240);
        assert_eq!(after.oncoming_entered, 20, "all 20 oncoming city vehicles must enter scope over 15 s");
        assert!(after.max_inflight_models_seen <= MAX_INFLIGHT_MODELS);
        assert_eq!(after.protected_demotes, 0, "Mission/Police/Occupied cars must NEVER be demoted");
        assert_eq!(after.flicker_demotes, 0, "No mirror car younger than MIN_MIRROR_DWELL_MS may be demoted");
        assert_eq!(after.face_pop_ambient_spawns, 0, "Smart Full must achieve 0 moving ambient face-pops");

        // Quantitative Before-vs-After improvements:
        assert!(
            before.max_pending_veh_evict >= 20,
            "Before must reproduce the RC1 60 Hz eviction cascade ({})",
            before.max_pending_veh_evict
        );
        assert!(
            after.max_pending_veh_evict < before.max_pending_veh_evict / 2,
            "After must slash evict-queue vehicle backlog by >50% (before {}, after {})",
            before.max_pending_veh_evict,
            after.max_pending_veh_evict
        );
        assert!(
            after.min_live_mirrors > before.min_live_mirrors + 10,
            "After must preserve live mirror floor under 44-slot pressure (before {}, after {})",
            before.min_live_mirrors,
            after.min_live_mirrors
        );
        assert!(
            after.oncoming_materialized > before.oncoming_materialized,
            "After must materialize strictly more fast oncoming cars (before {}/{}, after {}/{})",
            before.oncoming_materialized,
            before.oncoming_entered,
            after.oncoming_materialized,
            after.oncoming_entered
        );
        assert!(
            after.oncoming_avg_mat_dist_m > before.oncoming_avg_mat_dist_m + 35.0,
            "After must materialize oncoming traffic dramatically earlier along the road (before {:.1}m, after {:.1}m)",
            before.oncoming_avg_mat_dist_m,
            after.oncoming_avg_mat_dist_m
        );
        assert!(
            after.oncoming_avg_age_ms < before.oncoming_avg_age_ms * 0.5,
            "After must cut registration-to-materialization age by >50% (before {:.0}ms, after {:.0}ms)",
            before.oncoming_avg_age_ms,
            after.oncoming_avg_age_ms
        );
        assert!(
            after.warm_spawn_hits > before.warm_spawn_hits,
            "Distant model preloader must raise warm-model spawn hits (before {}, after {})",
            before.warm_spawn_hits,
            after.warm_spawn_hits
        );
    }

    #[test]
    fn rc1_sc_cap_spike_61_to_44_cascade_eliminated_under_25_ped_eviction_backlog() {
        use crate::pool::{DormantEntity, EntityRecyclePool, POP_DESTROY_MIN_MS};
        use std::collections::VecDeque;

        // Reproduces exact RC1 log incident (`114 reg / 44 mat / 70 defer sc_cap at 80/100`):
        // Mirror starts stationary with 44 materialized vehicles (`script_veh = 80/100`, 36 non-mirror)
        // and 25 retired peds already sitting in the destroy queue while 12 closer cars wait at `sc_cap`.
        let viewer = ViewerMotion { pos: [0.0, 0.0, 0.0], vel: [0.0, 0.0, 0.0], heading_rad: 0.0 };
        let run_spike = |smart: bool| -> (usize, usize, usize) {
            // 26 distant parked mirrors (90..140 m, 18 behind / 8 ahead) + 18 close/protected mirrors = 44 live.
            let mut live: HashMap<u16, (VehPriorityBand, Vec3, bool)> = HashMap::new();
            for i in 1..=18u16 {
                live.insert(i, (VehPriorityBand::Police, [20.0 + f32::from(i), 0.0, 0.0], true));
            }
            for i in 19..=44u16 {
                let x = if i < 37 { -90.0 - f32::from(i - 19) * 2.0 } else { 95.0 + f32::from(i - 37) * 4.0 };
                live.insert(i, (VehPriorityBand::ParkedAmbient, [x, 5.0, 0.0], false));
            }
            // 12 waiting closer active traffic cars (30..52 m ahead) + 58 more waiting parked cars = 114 total registered.
            let mut waiting: Vec<(u16, VehPriorityBand, Vec3)> = Vec::new();
            for i in 45..=56u16 {
                waiting.push((i, VehPriorityBand::ActiveTraffic, [30.0 + f32::from(i - 45) * 2.0, 0.0, 0.0]));
            }
            for i in 57..=114u16 {
                waiting.push((i, VehPriorityBand::ParkedAmbient, [65.0 + f32::from(i - 57) * 1.2, 8.0, 0.0]));
            }
            assert_eq!(live.len() + waiting.len(), 114);

            let mut legacy_q: VecDeque<(bool, u16)> = (1..=25u16).map(|p| (false, p)).collect();
            let mut legacy_last_destroy = -1_000.0;
            let mut smart_pool = EntityRecyclePool::default();
            for p in 1..=25u64 {
                smart_pool.schedule_destroy(DormantEntity {
                    record: p as usize,
                    id: [p, p],
                    model_hash: 0x9000 + p,
                    kind_code: 0,
                    is_vehicle: false,
                    parked_at_ms: 0.0,
                });
            }
            let mut hgate = HeadroomDemoteGate::default();
            let mut min_live = live.len();
            let mut max_veh_q = 0usize;
            let mut admitted_urgent = 0usize;

            // Run 3 seconds at 60 Hz (180 ticks).
            for tick in 0..180usize {
                let now = tick as f64 * (1_000.0 / 60.0);
                if smart {
                    let _ = smart_pool.poll_next_destroy(HealthGate::default(), now);
                } else if !legacy_q.is_empty() && now - legacy_last_destroy >= POP_DESTROY_MIN_MS {
                    legacy_last_destroy = now;
                    legacy_q.pop_front();
                }
                let pend_v = if smart {
                    smart_pool.pending_veh_evictions()
                } else {
                    legacy_q.iter().filter(|&&(is_v, _)| is_v).count()
                };
                max_veh_q = max_veh_q.max(pend_v);
                let pools = PhysicalPoolState {
                    script_veh_used: 36 + live.len() as u16 + pend_v as u16,
                    script_veh_cap: 100,
                    ..healthy_pools()
                };
                if pools.script_veh_headroom() > 0 && !waiting.is_empty() {
                    let (nid, band, pos) = waiting.remove(0);
                    if band == VehPriorityBand::ActiveTraffic {
                        admitted_urgent += 1;
                    }
                    live.insert(nid, (band, pos, false));
                } else if pools.script_veh_headroom() == 0 {
                    if smart {
                        let mut cands = Vec::with_capacity(live.len() + waiting.len());
                        for (&nid, &(band, pos, occ)) in &live {
                            cands.push(SmartRegVehCandidate {
                                net_id: nid,
                                band,
                                spatial: eval_vehicle_spatial(viewer, pos, [0.0; 3], band),
                                materialized: true,
                                in_flight: false,
                                promoted: false,
                                has_seated_peds: occ,
                                face_pop_blocked: false,
                                resident_ms: 10_000.0,
                            });
                        }
                        for &(nid, band, pos) in &waiting {
                            cands.push(SmartRegVehCandidate {
                                net_id: nid,
                                band,
                                spatial: eval_vehicle_spatial(viewer, pos, [0.0; 3], band),
                                materialized: false,
                                in_flight: false,
                                promoted: false,
                                has_seated_peds: false,
                                face_pop_blocked: false,
                                resident_ms: 0.0,
                            });
                        }
                        if let HeadroomReplaceOutcome::Replace(dec) = hgate.evaluate(&cands, pools, pend_v, now)
                            && live.remove(&dec.demote_net_id).is_some()
                        {
                            smart_pool.park_veh_with_cap(
                                DormantEntity {
                                    record: usize::from(dec.demote_net_id) + 5000,
                                    id: [u64::from(dec.demote_net_id), tick as u64],
                                    model_hash: 0x400,
                                    kind_code: 0,
                                    is_vehicle: true,
                                    parked_at_ms: now,
                                },
                                0,
                            );
                        }
                    } else {
                        let mut cands = Vec::with_capacity(live.len() + waiting.len());
                        for (&nid, &(band, pos, occ)) in &live {
                            cands.push(RegVehCandidate {
                                net_id: nid,
                                band,
                                dist_m: far(pos, viewer.pos),
                                materialized: true,
                                in_flight: false,
                                promoted: false,
                                has_seated_peds: occ,
                            });
                        }
                        for &(nid, band, pos) in &waiting {
                            cands.push(RegVehCandidate {
                                net_id: nid,
                                band,
                                dist_m: far(pos, viewer.pos),
                                materialized: false,
                                in_flight: false,
                                promoted: false,
                                has_seated_peds: false,
                            });
                        }
                        if let Some(dec) = pick_headroom_veh_replacement(&cands, pools)
                            && live.remove(&dec.demote_net_id).is_some()
                        {
                            legacy_q.push_back((true, dec.demote_net_id));
                        }
                    }
                }
                min_live = min_live.min(live.len());
            }
            (min_live, max_veh_q, admitted_urgent)
        };

        let (b_min, b_q, b_adm) = run_spike(false);
        let (a_min, a_q, a_adm) = run_spike(true);
        eprintln!(
            "RC1_SC_CAP_SPIKE (114 reg, 44 slots @ 80/100, 25 ped backlog, 3s):\n  BEFORE: min_live={} max_veh_evict_q={} urgent_admitted={}/12\n  AFTER:  min_live={} max_veh_evict_q={} urgent_admitted={}/12",
            b_min, b_q, b_adm, a_min, a_q, a_adm
        );
        // Before: dumps ALL 26 parked cars in 0.43 s behind 25 peds -> min_live collapses to 18, 0 urgent admitted in 3 s!
        assert_eq!(b_min, 18, "Before must reproduce total 44 -> 18 cascade collapse");
        assert_eq!(b_q, 26, "Before must trap all 26 evicted cars behind 25 peds");
        assert_eq!(b_adm, 0, "Before starves all 12 closer urgent cars for the entire 3 s");
        // After: at most 1 car in eviction queue, holds 43/44 live continuously, and rotates >= 8 urgent cars in 3 s!
        assert_eq!(a_min, 43, "After holds 43/44 live slots continuously (zero cascade!)");
        assert_eq!(a_q, 1, "After never stacks more than 1 pending vehicle eviction");
        assert!(a_adm >= 8, "After safely rotates >= 8 closer urgent cars into slots in 3 s (got {a_adm})");
    }

    #[test]
    fn script_veh_cap_sanitizes_pending_request_count_and_full_scan_admits_beyond_400m() {
        // Reproduces incident-2248 D37994/D38280/D38476: `rt::script_vehicle_count()` returned
        // `(script_vehs=79, pending_req=1)` which previously collapsed `script_veh_safe_ceiling()` to 0!
        let mut pools = healthy_pools();
        pools.script_veh_used = 79;
        pools.script_veh_cap = 1; // bogus pending-request count < MIN_VALID_SCRIPT_VEH_CAP!
        assert_eq!(u32::from(pools.effective_script_veh_cap()), ENGINE_SCRIPT_VEH_CAP);
        assert_eq!(pools.script_veh_safe_ceiling(), 80, "free-roam ceiling must remain 80/100");
        assert_eq!(pools.script_veh_headroom(), 1, "79/100 must keep 1 slot headroom when raw cap was 1");

        // Even with raw cap = 0 or 12, normalizes safely to 100; mission still enforces 70/100 ceiling.
        pools.script_veh_cap = 0;
        pools.in_mission = true;
        assert_eq!(pools.script_veh_safe_ceiling(), 70);
        assert_eq!(pools.script_veh_headroom(), 0, "79 >= 70 mission ceiling still enforces physical safety");

        // Funnel telemetry stamps the sanitized cap (100), never `/1`.
        let mut funnel = FullPopFunnel::default();
        pools.script_veh_cap = 1;
        funnel.stamp_pools(pools);
        assert_eq!(u32::from(funnel.script_veh_cap), ENGINE_SCRIPT_VEH_CAP);

        // Unbounded `Full` owner scan admits engine-loaded vehicles at 460 m and 850 m (> 400 m!)
        // with zero arbitrary radial cutoff, while rejecting NaN/infinite coordinates safely.
        assert!(FULL_OWNER_SCAN_RANGE_M.is_infinite());
        let anchors = [[0.0, 0.0, 5.0]];
        assert_eq!(
            owner_vehicle_within_scope(
                [460.0, 0.0, 5.0],
                &anchors,
                &[],
                false,
                false,
                FULL_OWNER_SCAN_RANGE_M,
                FULL_OWNER_EXIT_RANGE_M,
                true,
            ),
            Some(460.0)
        );
        assert_eq!(
            owner_vehicle_within_scope(
                [850.0, 0.0, 5.0],
                &anchors,
                &[],
                false,
                false,
                FULL_OWNER_SCAN_RANGE_M,
                FULL_OWNER_EXIT_RANGE_M,
                true,
            ),
            Some(850.0)
        );
        assert_eq!(
            owner_vehicle_within_scope(
                [f32::NAN, 0.0, 5.0],
                &anchors,
                &[],
                false,
                false,
                FULL_OWNER_SCAN_RANGE_M,
                FULL_OWNER_EXIT_RANGE_M,
                true,
            ),
            None
        );
    }

    #[test]
    fn verified_animal_sync_cap_locomotion_and_global_foreign_prewarm_and_presence_separation() {
        // 1. Animal materialization stays strictly bounded (`MAX_MIRROR_ANIMALS = 16`, `PED_POOL < 65%`, kill-switch).
        let mut pools = healthy_pools();
        pools.health.ped_pool_pct = 50;
        assert!(should_allow_animal_materialization(0, pools, true));
        assert!(should_allow_animal_materialization(MAX_MIRROR_ANIMALS - 1, pools, true));
        assert!(!should_allow_animal_materialization(MAX_MIRROR_ANIMALS, pools, true));
        assert!(!should_allow_animal_materialization(0, pools, false), "kill-switch disables animal mirror");
        pools.health.ped_pool_pct = ANIMAL_PED_POOL_MAX_PCT;
        assert!(!should_allow_animal_materialization(0, pools, true), "high ped pool reserves slots for humans");

        // 2. Terrestrial animals use native grounded tasks; airborne birds and deep aquatic animals use smooth 3D glide.
        assert_eq!(
            classify_animal_locomotion(false, 0.0, [0.0, 0.0, 10.0], [3.0, 0.0, 10.1], [2.0, 0.0, 0.0]),
            AnimalLocomotionMode::GroundedTask
        );
        assert_eq!(
            classify_animal_locomotion(true, 0.0, [0.0, 0.0, 30.0], [5.0, 2.0, 32.0], [6.0, 1.0, 0.5]),
            AnimalLocomotionMode::Kinematic3D
        );
        assert_eq!(
            classify_animal_locomotion(false, 0.85, [0.0, 0.0, -4.0], [2.0, 1.0, -4.2], [1.5, 0.5, -0.1]),
            AnimalLocomotionMode::Kinematic3D
        );
        assert_eq!(
            classify_animal_locomotion(false, 0.0, [0.0; 3], [f32::NAN, 0.0, 0.0], [0.0; 3]),
            AnimalLocomotionMode::Hold
        );
        let (p_glide, v_glide) = animal_kinematic_step([0.0, 0.0, 30.0], [4.0, 0.0, 34.0], [40.0, 0.0, 0.0]);
        assert!(p_glide[0] > 0.0 && p_glide[0] < 4.0 && p_glide[2] > 30.0 && p_glide[2] < 34.0);
        assert!((v_glide[0] - 25.0).abs() < 0.01, "3D velocity clamped safely <= 25 m/s");

        // 3. Option A global foreign pre-warming ranks approaching foreign vehicles within 450 m, deduplicates
        //    models, excludes > 450 m vehicles, and strictly honors `MAX_INFLIGHT_MODELS = 2`.
        let viewer = ViewerMotion { pos: [0.0, 0.0, 10.0], vel: [20.0, 0.0, 0.0], heading_rad: 0.0 };
        let mk_slot = |net_id: u16, model_hash: u64, x: f32, vx: f32, kind: PopVehKind| coop_ipc::PopVehSlot {
            active: 1,
            kind: kind as u8,
            net_id,
            model_hash,
            pos: [x, 0.0, 10.0],
            vel: [vx, 0.0, 0.0],
            ..coop_ipc::PopVehSlot::default()
        };
        let slots = [
            mk_slot(1, 0xaaa1, 600.0, -10.0, PopVehKind::Ambient),  // > 450 m -> skipped
            mk_slot(2, 0xbbb2, 320.0, 0.0, PopVehKind::Ambient),    // parked ambient
            mk_slot(3, 0xccc3, 380.0, -15.0, PopVehKind::Police),   // police -> highest priority!
            mk_slot(4, 0xccc3, 350.0, -15.0, PopVehKind::Police),   // duplicate model -> deduped
            mk_slot(5, 0xddd4, 340.0, -18.0, PopVehKind::Ambient),  // approaching moving traffic
        ];
        let pre = select_foreign_prewarm_models(viewer, &slots, 6);
        assert_eq!(pre, vec![0xccc3, 0xddd4, 0xbbb2]);

        // 4. `Solo -> Mirror` transition triggers `BeginSoloToMirrorGrace` so stale Solo owner maps clear
        //    while spatial in-place adoption prevents duplicate vehicles/peds on convergence.
        let mut mig = MigrationController::default();
        assert_eq!(mig.observe_role(ZoneRoleMode::Solo, (0, 0), 1_000.0), RoleTransitionAction::None);
        assert_eq!(
            mig.observe_role(ZoneRoleMode::Mirror, (2, 1), 2_000.0),
            RoleTransitionAction::BeginSoloToMirrorGrace
        );
        assert!(mig.in_adoption_grace(2_500.0));
        assert!(!mig.in_adoption_grace(2_000.0 + MIGRATION_ADOPTION_GRACE_MS + 1.0));

        // 5. `PopPresenceBreakdown` structurally prevents confusing Local Solo/Owner presence with Synced Mirror presence.
        let solo = PopPresenceBreakdown::for_role(ZoneRoleMode::Solo, 80, 50, 80, 50, 4, 2, 12, 18, 3);
        assert_eq!((solo.local_peds_scanned, solo.local_vehs_scanned), (80, 50));
        assert_eq!((solo.synced_peds_live, solo.synced_vehs_live, solo.synced_animals_live), (0, 0, 0));
        assert_eq!((solo.foreign_ipc_vehs, solo.foreign_prewarm_held), (18, 3));

        let owner = PopPresenceBreakdown::for_role(ZoneRoleMode::Owner, 120, 75, 120, 75, 5, 0, 10, 14, 2);
        assert_eq!((owner.local_peds_scanned, owner.local_vehs_scanned), (120, 75));
        assert_eq!((owner.synced_peds_live, owner.synced_vehs_live, owner.synced_animals_live), (0, 0, 0));

        let mirror = PopPresenceBreakdown::for_role(ZoneRoleMode::Mirror, 40, 20, 55, 38, 6, 1, 90, 62, 4);
        assert_eq!((mirror.local_peds_scanned, mirror.local_vehs_scanned), (0, 0));
        assert_eq!((mirror.synced_peds_live, mirror.synced_vehs_live, mirror.synced_animals_live), (55, 38, 6));

        // 6. Wire-safe `NON_HUMAN` flag emission activates automatically when `KNOWN` includes bit 8.
        assert_eq!(non_human_flag_if_supported(true, 0x00ff), 0);
        assert_eq!(non_human_flag_if_supported(false, 0x00ff), 0);
        assert_eq!(non_human_flag_if_supported(true, 0x01ff), 0);
        assert_eq!(non_human_flag_if_supported(false, 0x01ff), POP_PFLAG_NON_HUMAN_BIT);
    }
}
