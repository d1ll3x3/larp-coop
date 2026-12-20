//! Phase 4 Open-World OneSync, Entity Object Pooling, Police AI & Mission Wingman
//! engine running on the title's script thread.
//!
//! - **Solo / Cell Owner**: keeps 100 % native traffic, pedestrians & police
//!   dispatch; when shared-cell Owner, scans `VEHICLE_POOL` and `PED_POOL` at
//!   10 Hz, prioritizes `MissionHostile > Police > Combat > Driver > Traffic >
//!   Ambient`, publishes into `LocalPopSnapshot`, and applies incoming
//!   `PopEntityImpact` via `APPLY_DAMAGE_TO_PED` (guarding friendly mission NPCs).
//! - **Hard ambient suppression** ([`crate::pool::should_suppress_local_ambient`]):
//!   connected with the open world off (every client), or a non-owner in a
//!   shared cell (from frame 0): road population and random boats disabled,
//!   every density at `0.0` each frame, and an ambient sweeper removing the
//!   title's own random peds and vehicles (population types `1..=5` only)
//!   within 280 m, so no local street car ever doubles an owner's mirror.
//!   Always restored on solo/owner/disconnect/teardown.
//! - **Non-Owner in shared cell**: suppresses duplicate random cops
//!   (always restored on solo/disconnect/unload!), spawns/recycles mirrored
//!   vehicles & peds through [`EntityRecyclePool`], seats linked occupants,
//!   drives police/hostile tasks (`TASK_COMBAT_PED` 8 cells, `TASK_VEHICLE_CHASE`
//!   5 cells), and forwards local hits on mirrored entities as `PopEntityImpact`.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use coop_ipc::{
    IpcEvent, LocalPopSnapshot, MAX_POP_PEDS, MAX_POP_VEHS, PopPedSlot, PopVehSlot, RemotePopSnapshot, ZoneControlState,
};
use coop_proto::{DRIVER_SEAT, PopPedKind, PopProfile, PopVehKind, VehicleKind, pop_despawn_reason, pop_pflag, vflag};

use super::game::{
    asks, asks_model, collision_loaded, coords, exists, freeze, heading, held_weapon, place, push_game_event, put, velocity_of,
};
use super::vehicles::unanchor_boat;
use super::rt::{self, ModelHold, call};
use crate::combat::{self, HitWatch};
use crate::crash::{self, phase};
use crate::full_pop::{
    AdaptiveSpawnGate, AnimalLocomotionMode, DensePopMetrics, FullPopFunnel, HeadroomDemoteGate,
    HeadroomReplaceOutcome, MigrationController, ModelPreloadPlanner, POP_PFLAG_NON_HUMAN_BIT, PedPriorityBand,
    PhysicalPoolState, PopPresenceBreakdown, RegPedCandidate, RoleTransitionAction, SmartRegVehCandidate,
    VehPriorityBand, VehSpatialEval, ViewerMotion, ZoneRoleMode, active_slot_scan_len, animal_kinematic_step,
    can_launch_mirror_veh_ask, classify_animal_locomotion, classify_ped_band, classify_veh_band, eval_vehicle_spatial,
    is_hands_off_despawn_reason, matches_spatial_adoption, non_human_flag_if_supported, owner_full_pressure_density,
    owner_scan_radii, owner_vehicle_within_scope, partition_census_admission, pick_headroom_ped_replacement,
    resolve_seated_ped_pos, select_foreign_prewarm_models, should_admit_mirror_distance,
    should_allow_animal_materialization, should_defer_despawn_for_session_reset, should_defer_face_pop, should_gate_model_budget,
    should_release_adopted_ped_mission_flag, should_release_adopted_veh_mission_flag, should_retire_mirror,
    should_run_owner_surplus_sweep, should_skip_parked_steer, should_unblock_adopted_ped_ai, slot_priority_tier_ped,
    slot_priority_tier_veh,
};
use crate::mission::{
    MissionObjectiveCandidate, MissionObjectiveKind, MissionPedSignals, PedRelation, StoryProbePedSample,
    StoryProbeWorldSummary, classify_mission_ped, is_valid_verified_objective_coord, mirror_ped_is_aggressive,
    select_verified_mission_objective,
};
use crate::native::{Args, Entity, Native, entity_of, float_of, vector_of};
use crate::pool::{
    AMBIENT_SWEEP_ASK_GUARD_M, AMBIENT_SWEEP_MAX_PER_PASS, AMBIENT_SWEEP_RANGE_M, AmbientSuppressionGate, AmbientSweepTracker,
    DeleteLedger, DestroyOutcome, DestroyReadiness, DormantEntity, EntityRecyclePool, HealthGate,
    NEARBY_UNBOUND_VEH_RANGE_M, NEARBY_UNBOUND_VEH_SCAN_MS, OWNER_SURPLUS_MAX_PER_PASS, OWNER_SURPLUS_MIN_DIST_M,
    PopPedInput, PopPedPlan, PopPedSmoother, PopVehInput, PopVehPlan, PopVehSmoother, SweepEntityKey, SweepPassCounts,
    SweepTotals, SweepTrackKind, ambient_sweep_due, can_sweep_ambient_occupant, can_sweep_ambient_ped_for_mode,
    can_sweep_ambient_vehicle, holding_anchor, is_ambient_population, is_same_cell_owner_promotion, min_anchor_distance,
    owner_density_multiplier, owner_ped_density_with_pressure, owner_surplus_sweep_due, reserved_foot_ped_quota,
    should_poll_ambient_indicators, should_reassert_cop_suppression, should_run_ambient_sweep,
    should_suppress_local_ambient, should_suppress_local_cops, street_vehicle_flags,
};
use crate::vehicle::{self, CollisionGate, CollisionMode, RotationPlan, VehicleControlComp, VehicleControlWrite};
use crate::walk::{self, Vec3, far};

const SCAN_EVERY_MS: f64 = 66.0;
const MODEL_WAIT_MS: f64 = 5_000.0;
/// Entry radius (m) for new vehicles/peds admitted on Owner.
const OWNER_SCAN_RANGE_M: f32 = 110.0;
/// Maximum discrete `PopDespawn` events pushed per Owner scan onto the SPSC ring
/// (authoritative full-set diff also runs in `coop-client` from `LocalPopSnapshot`).
const MAX_OWNER_DESPAWN_EVENTS_PER_SCAN: usize = 32;
/// Minimum interval (ms) between Mirror funnel telemetry refreshes when cutscenes pause nearby scans.
const MIRROR_TEL_PUBLISH_MS: f64 = 500.0;
const MIRROR_DESPAWN_RANGE_M: f32 = 195.0;
/// Distance (m) beyond which a mirrored entity despawns locally under `PopProfile::Full`
/// (`40 m` hysteresis beyond the server's `320 m` `Full` per-recipient stream exit; global
/// server registry continues retaining identities even `> 400 m`).
const FULL_MIRROR_DESPAWN_RANGE_M: f32 = 360.0;
/// Light warm-registry Owner scan cadence (ms) while `Solo` under `PopProfile::Full`.
const SOLO_FULL_WARM_SCAN_MS: f64 = 250.0;
const VEH_ASK_POLL_MS: f64 = 4_000.0;
/// How long (ms) to remember a cancelled async `VehicleAsk` so late spawns get reaped cleanly.
const ORPHAN_ASK_TTL_MS: f64 = 6_000.0;
/// Half-extent (m) of the vehicle-generator suppression AABB held around a Mirror player.
const GEN_SUPPRESS_RADIUS_M: f32 = 300.0;
/// Distance (m) the Mirror player moves before refreshing the generator suppression AABB.
const GEN_SUPPRESS_RECENTER_M: f32 = 80.0;
/// A mirror promoted to a shared vehicle is never mirrored again while its owner
/// still lists it, for at most this long (ms).
const PROMOTED_FORGET_MS: f64 = 15_000.0;
/// How long (ms) the Owner skips re-publishing a local street car promoted by a Guest
/// while waiting for `VehicleSpawned` to add it to `protected_vehs`.
const OWNER_PROMOTED_SUPPRESS_MS: f64 = 3_000.0;
/// Seats looked at for occupants when sweeping an ambient vehicle.
const SWEEP_MAX_SEATS: i32 = 8;
/// Horizontal speed (m/s) above which an ambient road vehicle outranks empty parked cars.
const MOVING_TRAFFIC_SPEED_MPS: f32 = 0.4;
/// Interval between concise shared-cell population telemetry lines in `larp-coop.log` (ms).
const STATUS_LOG_EVERY_MS: f64 = 15_000.0;

/// `GET_ENTITY_POPULATION_TYPE` (0 unknown).
unsafe fn population_type(e: Entity) -> u32 {
    // SAFETY: as the caller's (script thread).
    unsafe { call(Native::GetEntityPopulationType, Args::new().entity(e)) }.map_or(0, |r| r[0] as u32)
}

/// Reads accurate world-space 3D physics velocity via `GET_ENTITY_VELOCITY(id, 0)`,
/// falling back to `velocity_of` only if unavailable.
unsafe fn world_velocity_of(e: Entity) -> Option<Vec3> {
    if let Some(r) = unsafe { call(Native::GetEntityVelocity, Args::new().entity(e).int(0)) } {
        let v = vector_of(r);
        if v.iter().all(|c| c.is_finite() && c.abs() < 500.0) {
            return Some(v);
        }
    }
    unsafe { velocity_of(e) }
}

/// Queries verified Host-side mission ped relationship & targeted combat predicates without
/// guessing any new natives/hashes. Checks BOTH relationship directions (`(ped, host)` and
/// `(host, ped)`), same relationship group, and targeted `IsPedInCombat(ped, host)` (distinct
/// from `IsPedInCombat(ped, [0, 0])` which also fires when a friendly ally shoots an enemy).
unsafe fn read_mission_ped_signals(
    ped: Entity,
    host: Entity,
    host_rel_group: Option<u32>,
    ped_rel_group: u32,
    in_combat_any: bool,
    has_blip: bool,
) -> (MissionPedSignals, Option<i32>, Option<i32>) {
    unsafe {
        let raw_ped_to_host =
            call(Native::GetRelationshipBetweenPeds, Args::new().entity(ped).entity(host)).map(|r| r[0] as i32);
        let raw_host_to_ped =
            call(Native::GetRelationshipBetweenPeds, Args::new().entity(host).entity(ped)).map(|r| r[0] as i32);
        let in_combat_with_host = if in_combat_any {
            call(Native::IsPedInCombat, Args::new().entity(ped).entity(host)).map(|r| r[0] as u8 != 0)
        } else {
            Some(false)
        };
        let sig = MissionPedSignals {
            rel_ped_to_host: PedRelation::from_raw(raw_ped_to_host),
            rel_host_to_ped: PedRelation::from_raw(raw_host_to_ped),
            same_rel_group: ped_rel_group != 0 && host_rel_group == Some(ped_rel_group),
            in_combat_any,
            in_combat_with_host,
            has_blip,
        };
        (sig, raw_ped_to_host, raw_host_to_ped)
    }
}

fn record_story_probe_ped(
    probe: &mut StoryProbeWorldSummary,
    sig: MissionPedSignals,
    raw_ped_to_host: Option<i32>,
    raw_host_to_ped: Option<i32>,
    cls: crate::mission::MissionPedClass,
) {
    probe.mission_peds = probe.mission_peds.saturating_add(1);
    let is_hostile = cls.kind == PopPedKind::MissionHostile;
    if is_hostile {
        probe.hostile_peds = probe.hostile_peds.saturating_add(1);
        if sig.has_blip {
            probe.blipped_hostile_peds = probe.blipped_hostile_peds.saturating_add(1);
        }
    }
    if cls.mission_friendly {
        probe.friendly_peds = probe.friendly_peds.saturating_add(1);
        if sig.has_blip {
            probe.blipped_friendly_peds = probe.blipped_friendly_peds.saturating_add(1);
        }
        if sig.in_combat_any && sig.in_combat_with_host != Some(true) {
            probe.ally_in_combat_other_peds = probe.ally_in_combat_other_peds.saturating_add(1);
        }
    }
    if sig.rel_ped_to_host == PedRelation::Unknown || sig.rel_host_to_ped == PedRelation::Unknown {
        probe.unknown_rel_peds = probe.unknown_rel_peds.saturating_add(1);
    }
    probe.push_sample(StoryProbePedSample {
        rel_ped_to_host_raw: raw_ped_to_host,
        rel_host_to_ped_raw: raw_host_to_ped,
        same_rel_group: sig.same_rel_group,
        in_combat_any: sig.in_combat_any,
        in_combat_with_host: sig.in_combat_with_host,
        has_blip: sig.has_blip,
        classified_hostile: is_hostile,
        classified_friendly: cls.mission_friendly,
    });
}

#[derive(Debug)]
enum MirrorPedStage {
    Loading { number: u32, model: u64, since: f64, hold: ModelHold },
    Here { record: usize, id: Entity, model: u64 },
}

/// Env kill-switch for verified non-human animal replication (`LARP_COOP_SYNC_ANIMALS=0` disables).
fn sync_animals_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("LARP_COOP_SYNC_ANIMALS")
            .ok()
            .is_none_or(|v| v.trim() != "0" && !v.trim().eq_ignore_ascii_case("false"))
    })
}

struct MirrorPed {
    net_id: u16,
    entity_gen: u16,
    stage: MirrorPedStage,
    /// `(is_shared_vehicle, veh_net_id)` when seated inside a mirrored or shared vehicle.
    seated_veh: Option<(bool, u32)>,
    next_seat_check_ms: f64,
    smoother: PopPedSmoother,
    hits: HitWatch,
    was_dead: bool,
    was_moving: bool,
    was_aggressive: bool,
    armed_weapon: u32,
    kind: u8,
    mission_friendly: bool,
    /// Authoritative build `1.0.2.1` `IsPedHuman` result queried on spawn/adoption (`false` = animal).
    is_human: bool,
    /// Pulido occupant hold state (`LARP_COOP_SYNC_OCCUPANT_HOLD=1`).
    hold: crate::s3_occupants::HoldState,
    /// Continuity: when to log this ped's seated task types again (`None` = not pending).
    pax_probe_at: Option<f64>,
    /// RC7 plan step 3 (`LARP_COOP_SYNC_SEAT_ONCE`): seat transition planner with a barrier.
    seat_plan: crate::seat::SeatPlan,
}

impl MirrorPed {
    fn model_hash(&self) -> u64 {
        match self.stage {
            MirrorPedStage::Loading { model, .. } | MirrorPedStage::Here { model, .. } => model,
        }
    }
}

#[derive(Debug)]
enum MirrorVehStage {
    Loading { model: u64, since: f64, hold: ModelHold },
    Asking { model: u64, since: f64, at: Vec3, hold: ModelHold },
    Here { record: usize, id: Entity, model: u64 },
}

struct MirrorVeh {
    net_id: u16,
    entity_gen: u16,
    kind: u8,
    veh_kind: VehicleKind,
    /// Verified local motion class from the live vehicle record (`None` when unknown — never assumed to be a car).
    local_kind: Option<VehicleKind>,
    stage: MirrorVehStage,
    gate: CollisionGate,
    smoother: PopVehSmoother,
    siren: Option<bool>,
    brake_lights: Option<bool>,
    handbrake: Option<bool>,
    engine_on: Option<bool>,
    visuals: vehicle::VehicleVisualSync,
    hits: HitWatch,
    /// The title's boat anchor released on this mirror (boats only).
    unanchored: bool,
    /// Timestamp (ms) of the last full steering pass (supports `500 ms` parked CPU skip).
    last_steer_ms: f64,
    /// Timestamp (ms) when this mirror vehicle entered `MirrorVehStage::Here` (`0.0` before `Here`).
    materialized_at_ms: f64,
    /// Last applied `(pos, vel, flags)` signature used to wake settled parked mirrors immediately.
    last_slot_sig: ([f32; 3], [f32; 3], u16),
    /// Recent collision holds / blocked corridors, for warp diagnosis only.
    trail: crate::pool::WarpTrail,
    /// Opt-in kinematic follow while frozen for ground collision.
    khold: crate::pool::KinematicHold,
    /// Achieved vs commanded progress while driven (Trajectory).
    progress: crate::pool::ProgressWatch,
    /// Body found not following: followed by coordinates until this time, then physics retried.
    stall_until: Option<f64>,
    /// `z` just before the engine grounded the body after a hold (contact measurement).
    ground_probe: Option<f32>,
    /// Height above our ground when the body stalled while resting on its wheels.
    stall_clearance: Option<f32>,
    /// Continuity: retry backoff and quick physics probe.
    pacer: crate::pool::StallPacer,
    /// Continuity: clearance above probed ground at the last physical rest, and when it was measured.
    rest_clearance: Option<f32>,
    rest_probe_ms: f64,
    /// Hybrid: per-entity arbiter state and whether the hybrid path froze this body.
    hyb: crate::hybrid::HybridState,
    hyb_frozen: bool,
    /// Last kinematic placement written `(pos, rot)` (rest switch); cleared whenever physics owns it.
    hyb_last_write: Option<(Vec3, Vec3)>,
    /// RC7 sync plan: passive per-frame diagnostics.
    diag: VehDiag,
}

/// Passive per-vehicle diagnostics (RC7 sync plan, step 1). Never read by any controller.
#[derive(Default)]
struct VehDiag {
    trace: crate::frame_trace::VehTrace,
    /// Writer of the body on the last steered tick.
    ctl: crate::frame_trace::Ctl,
    reason: crate::frame_trace::Reason,
    /// The hybrid path set `ctl` on this tick.
    hyb_set: bool,
    /// Owner generation of the traced life.
    life_gen: Option<u16>,
    last_ms: Option<f64>,
    /// Position writes on the current tick (a second one in the same tick is a double write).
    pos_writes: u8,
}

/// Position writes by path, for the double-write and rest micro-correction audit.
#[derive(Clone, Copy)]
enum WriteKind {
    Kinematic = 0,
    RestSkip = 1,
    GateFollow = 2,
    StallFollow = 3,
    Warp = 4,
    Double = 5,
}

static WRITES: [std::sync::atomic::AtomicU32; 6] = [const { std::sync::atomic::AtomicU32::new(0) }; 6];

fn note_write(k: WriteKind) {
    WRITES[k as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

fn writes_line() -> String {
    let n: Vec<u32> = WRITES.iter().map(|a| a.load(std::sync::atomic::Ordering::Relaxed)).collect();
    format!("writes kin={} rest_skip={} gate_follow={} stall_follow={} warp={} double={}", n[0], n[1], n[2], n[3], n[4], n[5])
}

impl MirrorVeh {
    fn model_hash(&self) -> u64 {
        match self.stage {
            MirrorVehStage::Loading { model, .. }
            | MirrorVehStage::Asking { model, .. }
            | MirrorVehStage::Here { model, .. } => model,
        }
    }
}

/// Context passed into [`WorldPop::tick`] each script frame.
pub struct WorldCtx<'a> {
    pub me: Entity,
    pub local_pos: Option<Vec3>,
    /// Connected to a server with the world settled (a live session).
    pub server_connected: bool,
    /// The vehicle the local player sits in, and the one being entered.
    pub local_veh: Option<Entity>,
    pub entering_veh: Option<Entity>,
    /// Shared-vehicle proxies asked of the title and not yet taken (model, where).
    pub pending_vehicle_asks: &'a [(u64, Vec3)],
    pub open_world_on: bool,
    pub police_ai_on: bool,
    pub wanted_level: u8,
    pub mission_wingman_on: bool,
    pub in_mission: bool,
    pub in_cutscene: bool,
    pub story_probe_on: bool,
    /// Sync v3 S0 read-only census and retire ledger (`LARP_COOP_SYNC_S0=1`).
    pub sync_s0_on: bool,
    /// Sync v3 S1 cascade guard on the headroom replacement (`LARP_COOP_SYNC_S1_CASCADE_GUARD=1`).
    pub sync_s1_cascade_guard: bool,
    /// Sync v3 S3: expected occupants (seated or not) protect their vehicle from demotion.
    pub sync_s3_occupant_guard: bool,
    /// Pulido: oriented footprints for the traffic warp clearance check.
    pub sync_oriented_clearance: bool,
    /// Pulido: hide parent-absent occupants and give one stand-still per seat wait.
    pub sync_occupant_hold: bool,
    pub health: HealthGate,
    /// Verified live engine pool occupancy & ceilings (`VEHICLE_SCRIPT_COUNT`, `PENDING_VEH_SET`, etc.).
    pub pools: PhysicalPoolState,
    pub protected_peds: &'a [Entity],
    pub protected_vehs: &'a [Entity],
    /// Live `(entity, shared_net_id)` bindings for owned and proxy shared vehicles.
    pub shared_vehs: &'a [(Entity, u32)],
    pub fallback_outfit: u32,
    pub remote_pop: Option<&'a RemotePopSnapshot>,
    pub now: f64,
}

/// Live DLL-owned counts returned by [`WorldPop::tick`] for IPC v27 header telemetry (`u16` — no 255 cap).
#[derive(Debug, Clone, Copy, Default)]
pub struct WorldTelemetry {
    pub peds_live: u16,
    pub vehs_live: u16,
    pub peds_pending: u16,
    pub vehs_pending: u16,
    pub script_veh_used: u16,
    pub script_veh_cap: u16,
    pub pending_veh_used: u16,
    pub pending_veh_cap: u16,
    pub pool_hits: u16,
    pub mirror_veh_warps: u32,
    pub mirror_col_holds: u32,
    pub mirror_col_timeouts: u32,
    pub mirror_visual_applies: u32,
    pub presence: PopPresenceBreakdown,
    pub story_probe: StoryProbeWorldSummary,
    /// Strictly read-only native-verified blipped mission entity coordinate (`GetBlipFromEntity` + `GetBlipCoords`),
    /// when `c.in_mission` is active; `None` when absent or outside valid map bounds.
    pub verified_mission_obj: Option<Vec3>,
}

type MirrorPedOrderEntry = (PedPriorityBand, f32, usize, Option<Entity>, Option<Vec3>);
type AdoptEntityEntry = (usize, Entity, u64, Vec3, bool);

#[derive(Default)]
pub struct WorldPop {
    pool: EntityRecyclePool,
    mirror_peds: HashMap<u16, MirrorPed>,
    mirror_vehs: HashMap<u16, MirrorVeh>,
    // Owner-side entity -> stable local u16 ID tables.
    owner_ped_ids: HashMap<Entity, u16>,
    owner_veh_ids: HashMap<Entity, u16>,
    owner_id_to_ped: HashMap<u16, Entity>,
    owner_id_to_veh: HashMap<u16, Entity>,
    owner_id_to_veh_rec: HashMap<u16, usize>,
    /// Stable monotonic generation tags per Owner `net_id` (prevents aliasing on ID reuse).
    owner_veh_gen: HashMap<u16, u16>,
    owner_ped_gen: HashMap<u16, u16>,
    /// Owner vehicles previously confirmed as police units (stays Police even after cops exit on foot).
    owner_police_vehs: HashSet<Entity>,
    /// Separate local ID table for unbound nearby street-vehicle hints (never pollutes `owner_veh_ids`).
    unbound_veh_ids: HashMap<Entity, u16>,
    next_local_id: u16,
    next_unbound_id: u16,
    next_gen: u16,
    scan_seq: u32,
    /// Adaptive warm/cold spawn gate honoring `MAX_INFLIGHT_MODELS = 2` and physical headroom.
    spawn_gate: AdaptiveSpawnGate,
    /// Seamless authority-migration tracker (`Mirror <-> Owner <-> Solo`).
    migration: MigrationController,
    /// Cumulative lifecycle counters reported in `PopFunnelCounters`.
    despawn_explicit_total: u32,
    despawn_scope_total: u32,
    despawn_promoted_total: u32,
    create_failures_total: u32,
    last_mirror_tel_ms: f64,
    cop_rel_group: Option<u32>,
    last_scan_ms: f64,
    last_nearby_veh_scan_ms: f64,
    last_story_probe_ms: f64,
    last_story_probe: StoryProbeWorldSummary,
    last_verified_mission_obj: Option<Vec3>,
    cops_suppressed: bool,
    cops_suppress_script: Option<u32>,
    cops_suppress_last_wanted: u8,
    cops_suppress_last_ms: f64,
    last_zone: ZoneControlState,
    /// Road population and random boats disabled (hard ambient suppression).
    road_pop_disabled: bool,
    /// Script thread handle that registered `DisableAmbientRoadPopulation` (re-applied if script rotates).
    road_pop_script: Option<u32>,
    /// Center of the active `SetAllVehicleGeneratorsActiveInArea(..., false)` suppression AABB on Mirror.
    gen_suppress_center: Option<Vec3>,
    /// Cancelled async `MirrorVehStage::Asking` requests `(model, at, cancelled_at_ms)` to reap late arrivals.
    orphaned_asks: Vec<(u64, Vec3, f64)>,
    /// Last ambient sweep pass (`f64::MIN`: the first one runs at once).
    sweep_ms: f64,
    /// Presence-pruned deduplication cache preventing redundant sweeper attempts on still-live handles.
    sweep_tracker: AmbientSweepTracker,
    /// Per-Mirror-window sweeper counters (reset on every suppression entry/restore).
    sweep_window: SweepTotals,
    /// Session-wide cumulative sweeper breakdown (queued vs. pending vs. unremovable vs. deduped).
    sweep_totals: SweepTotals,
    /// 10 s double-delete cooldown ledger guarding all teardown and sweep paths.
    delete_ledger: DeleteLedger,
    /// The last vehicle the local player sat in (never swept from under them).
    last_local_veh: Option<Entity>,
    /// Vehicles this module must never pool, hide or destroy: shared (owned or
    /// proxy), ridden or being entered by the local player (refreshed each tick).
    hands_off: Vec<Entity>,
    /// Mirrors promoted in place to shared vehicles: net id -> when (ms).
    promoted: HashMap<u16, f64>,
    /// Recently detached mirrored handles `entity -> (pop_net_id, when_ms)` so
    /// `VehicleRegister` retries under packet loss keep sending `promoted_pop_net_id`.
    promoted_entities: HashMap<Entity, (u16, f64)>,
    /// Owner street cars recently promoted by a Guest (`PopDespawn(PROMOTED_SHARED)`),
    /// suppressed from Owner re-publishing until `VehicleSpawned` enters `protected_vehs`.
    owner_promoted_vehs: HashMap<Entity, f64>,
    /// Previously active slot prefix lengths in `out_local` (avoids 90 KiB memset every scan).
    last_local_ped_count: usize,
    last_local_veh_count: usize,
    /// Reusable per-frame Mirror scratch buffers (0 heap allocations on steady-state 60 Hz ticks).
    scratch_veh_map: HashMap<u16, usize>,
    scratch_veh_order: Vec<(VehPriorityBand, f32, usize, VehSpatialEval)>,
    scratch_ped_map: HashMap<u16, usize>,
    scratch_ped_order: Vec<MirrorPedOrderEntry>,
    scratch_gone: Vec<u16>,
    scratch_reg_vehs: Vec<SmartRegVehCandidate>,
    scratch_reg_peds: Vec<RegPedCandidate>,
    scratch_preload_models: Vec<u64>,
    scratch_bound_vehs: Vec<Entity>,
    scratch_bound_peds: Vec<Entity>,
    scratch_adopt_vehs: Vec<AdoptEntityEntry>,
    scratch_adopt_peds: Vec<AdoptEntityEntry>,
    traffic_positions: Vec<(Option<usize>, Vec3)>,
    /// Pulido: record -> owner heading of this tick's mirrors (oriented clearance only).
    traffic_headings: HashMap<usize, f32>,
    /// Engine records of this tick's materialized mirror vehicles (hybrid risk and the local audit).
    mirror_recs: HashSet<usize>,
    /// Next read-only audit of residual / duplicate local vehicles (ms).
    next_local_audit_ms: f64,
    scratch_asking_vehs: Vec<(usize, Entity, u64, Vec3)>,
    /// Anti-cascade headroom replacement controller (`pending_veh_evictions == 0` + `350 ms` cooldown).
    headroom_gate: HeadroomDemoteGate,
    /// Bounded distant vehicle-model preloader (strictly inside `MAX_INFLIGHT_MODELS = 2`).
    veh_preloader: ModelPreloadPlanner,
    /// Active engine `ModelHold`s owned by `veh_preloader`.
    veh_preload_holds: HashMap<u64, ModelHold>,
    /// Verifiable Mirror dense-city distance, age, preload, rotation, and guard metrics.
    dense_metrics: DensePopMetrics,
    /// Timestamp of the last shared-cell status log entry (ms).
    last_status_log_ms: f64,
    /// Debounces `Disable/EnableAmbientRoadPopulation` transitions across 128 m cell seams.
    ambient_gate: AmbientSuppressionGate,
    /// Active Owner-side `(veh_mult, ped_mult)` density cap held per render frame in a shared cell
    /// so Owner and Mirror stay strictly 1:1 (`None` when solo, disconnected, or Mirror).
    owner_density_cap: Option<(f32, f32)>,
    /// Last Owner-side surplus ambient sweep timestamp (ms).
    owner_surplus_ms: f64,
    /// Exact entities published in the latest Owner scan (protected from Owner surplus sweep).
    owner_published_vehs: Vec<Entity>,
    owner_published_peds: Vec<Entity>,
    /// Count of on-foot sidewalk pedestrians published in the latest Owner scan.
    owner_published_foot_peds: usize,
    /// Per-tick mirrored-vehicle warp and collision-gate deltas drained in `tick()`.
    tick_veh_warps: u32,
    tick_col_holds: u32,
    tick_col_timeouts: u32,
    tick_visual_applies: u32,
    /// Sync v3 S0: on for this tick (copied from the context).
    s0_on: bool,
    s0_ledger: crate::s0_census::RetireLedger,
    s0_clock: crate::s0_census::CensusClock,
    /// Script population type learned from our own mission-marked mirrors.
    s0_script_pop: crate::s0_census::ScriptPopLearner,
    s0_chain_log_ms: f64,
    s1_halt_log_ms: f64,
    s3_tally: crate::s3_occupants::OccupantTally,
    s3_life: crate::s3_arbiter::LifeTracker,
    /// Sync v3 S5: lives by net id -> (generation, materialized at), births, orphan-ask counters.
    s5_lives: HashMap<u16, (u16, f64)>,
    s5_births: u64,
    s5_orphan_pushed: u64,
    s5_orphan_overflow: u64,
    s5_orphan_expired: u64,
    s5_orphan_reaped: u64,
}

/// Collects `c.local_pos` plus live positions of every stand-in / protected ped so nearby
/// street vehicles around both the local player and a distant `bot_cam` Bot stand-in are visible.
unsafe fn anchor_positions(c: &WorldCtx) -> Vec<Vec3> {
    let mut anchors = Vec::with_capacity(1 + c.protected_peds.len());
    if let Some(lp) = c.local_pos {
        anchors.push(lp);
    }
    for &p in c.protected_peds {
        if p != [0, 0]
            && unsafe { exists(p) }
            && let Some(pos) = unsafe { coords(p) }
            && !anchors.iter().any(|a| far(*a, pos) < 0.05)
        {
            anchors.push(pos);
        }
    }
    anchors
}

/// Reads the local player's live kinematic snapshot `(pos, vel, heading)` for corridor
/// velocity anticipation, approach urgency, and out-of-view rotation decisions.
unsafe fn viewer_motion(c: &WorldCtx) -> Option<ViewerMotion> {
    let pos = c.local_pos?;
    let actor = c.local_veh.unwrap_or(c.me);
    let vel = unsafe { world_velocity_of(actor) }.unwrap_or([0.0; 3]);
    let heading_rad = unsafe { heading(actor) }.unwrap_or(0.0);
    Some(ViewerMotion { pos, vel, heading_rad })
}

/// Collects bounded forward velocity lead-anchors (`<= 40 m` ahead when moving `>= 4 m/s`)
/// for Owner-side early oncoming-traffic admission without inflating radial scope behind/beside.
unsafe fn forward_lead_anchors(c: &WorldCtx) -> Vec<Vec3> {
    let mut leads = Vec::with_capacity(1 + c.protected_peds.len());
    if let Some(v) = unsafe { viewer_motion(c) }
        && let Some(la) = v.lead_anchor()
    {
        leads.push(la);
    }
    for &p in c.protected_peds {
        if p != [0, 0]
            && p != c.me
            && unsafe { exists(p) }
            && let Some(pos) = unsafe { coords(p) }
            && let Some(vel) = unsafe { world_velocity_of(p) }
        {
            let h = unsafe { heading(p) }.unwrap_or(0.0);
            if let Some(la) = (ViewerMotion { pos, vel, heading_rad: h }).lead_anchor()
                && !leads.iter().any(|a| far(*a, la) < 1.0)
            {
                leads.push(la);
            }
        }
    }
    leads
}

impl WorldPop {
    fn alloc_local_id(&mut self) -> u16 {
        let id = self.next_local_id.clamp(1, 60_000);
        self.next_local_id = if id >= 60_000 { 1 } else { id + 1 };
        id
    }

    fn alloc_gen(&mut self) -> u16 {
        let g = self.next_gen.wrapping_add(1).max(1);
        self.next_gen = g;
        g
    }

    fn alloc_unbound_id(&mut self) -> u16 {
        let id = self.next_unbound_id.clamp(1, 60_000);
        self.next_unbound_id = if id >= 60_000 { 1 } else { id + 1 };
        id
    }

    /// Zeroes only the previously active prefix of `out` (instead of memsetting all 90 KiB
    /// across `640 + 768` slots on every 15 Hz Owner / 4 Hz Mirror scan).
    fn reset_local_pop_prefix(&mut self, out: &mut LocalPopSnapshot) {
        let prev_peds = self.last_local_ped_count.max(usize::from(out.ped_count)).min(MAX_POP_PEDS);
        let prev_vehs = self.last_local_veh_count.max(usize::from(out.veh_count)).min(MAX_POP_VEHS);
        out.peds[..prev_peds].fill(PopPedSlot::default());
        out.vehs[..prev_vehs].fill(PopVehSlot::default());
        out.ped_count = 0;
        out.veh_count = 0;
        out.pop_epoch = 0;
        out.scan_seq = 0;
        out.flags = 0;
        out.telemetry = coop_ipc::PopFunnelCounters::default();
        self.last_local_ped_count = 0;
        self.last_local_veh_count = 0;
    }

    fn has_owner_state(&self) -> bool {
        !self.owner_veh_ids.is_empty()
            || !self.owner_ped_ids.is_empty()
            || !self.owner_id_to_veh.is_empty()
            || !self.owner_id_to_ped.is_empty()
            || !self.owner_id_to_veh_rec.is_empty()
            || !self.owner_veh_gen.is_empty()
            || !self.owner_ped_gen.is_empty()
            || !self.owner_police_vehs.is_empty()
            || !self.owner_published_vehs.is_empty()
            || !self.owner_published_peds.is_empty()
            || self.owner_published_foot_peds != 0
    }

    fn clear_owner_state(&mut self) {
        self.owner_ped_ids.clear();
        self.owner_veh_ids.clear();
        self.owner_id_to_ped.clear();
        self.owner_id_to_veh.clear();
        self.owner_id_to_veh_rec.clear();
        self.owner_veh_gen.clear();
        self.owner_ped_gen.clear();
        self.owner_police_vehs.clear();
        self.owner_published_vehs.clear();
        self.owner_published_peds.clear();
        self.owner_published_foot_peds = 0;
    }

    /// Processes a reliable `PopDespawn` event immediately (returns entity to recycle pool,
    /// releases in place without deleting when `reason == PROMOTED_SHARED`, or defers
    /// `SESSION_RESET` bursts to `tick()`'s `MigrationController` so in-place adoption runs).
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn on_despawn(
        &mut self,
        is_vehicle: bool,
        net_id: u16,
        reason: u8,
        local_pos: Option<Vec3>,
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
        now: f64,
    ) {
        if should_defer_despawn_for_session_reset(reason) {
            return;
        }
        if is_vehicle {
            if is_hands_off_despawn_reason(reason) {
                self.despawn_promoted_total = self.despawn_promoted_total.saturating_add(1);
                self.promoted.insert(net_id, now);
                // If this client is the Cell Owner and a Guest promoted one of our street cars,
                // stop re-publishing it immediately until `VehicleSpawned` enters `protected_vehs`.
                if let Some(owner_vid) = self.owner_id_to_veh.remove(&net_id) {
                    self.owner_veh_ids.remove(&owner_vid);
                    self.owner_id_to_veh_rec.remove(&net_id);
                    self.owner_veh_gen.remove(&net_id);
                    self.owner_promoted_vehs.insert(owner_vid, now);
                }
                if let Some(mut mv) = self.mirror_vehs.remove(&net_id) {
                    match &mut mv.stage {
                        MirrorVehStage::Loading { hold, .. } => unsafe { hold.release() },
                        MirrorVehStage::Asking { model, at, hold, .. } => {
                            unsafe { hold.release() };
                            if self.orphaned_asks.len() >= 32 {
                                self.orphaned_asks.remove(0);
                                self.s5_orphan_overflow += 1;
                            }
                            self.orphaned_asks.push((*model, *at, now));
                            self.s5_orphan_pushed += 1;
                        }
                        MirrorVehStage::Here { id, record, .. } => {
                            if self.s0_on {
                                let rec = unsafe { rt::live_vehicle_record(*record, *id) };
                                self.s0_note(
                                    *id,
                                    rec,
                                    net_id,
                                    crate::s0_census::RetirePath::Promoted,
                                    crate::s0_census::RetireOutcome::KeptInPlace,
                                    now,
                                );
                            }
                            self.promoted_entities.insert(*id, (net_id, now));
                            log!("phase4: mirrored vehicle #{net_id} promoted in place via server reason=PROMOTED_SHARED ({:#x})", id[0]);
                        }
                    }
                    let riders: Vec<u16> = self
                        .mirror_peds
                        .iter()
                        .filter(|(_, mp)| mp.seated_veh == Some((false, u32::from(net_id))))
                        .map(|(&pid, _)| pid)
                        .collect();
                    for pid in riders {
                        if let Some(mp) = self.mirror_peds.remove(&pid) {
                            unsafe { self.release_mirror_ped(mp, local_pos, now) };
                        }
                    }
                }
            } else if let Some(mv) = self.mirror_vehs.remove(&net_id) {
                unsafe {
                    self.release_mirror_veh(
                        mv,
                        local_pos,
                        now,
                        crate::pool::MAX_DORMANT_VEHS,
                        veh_damages,
                        crate::s0_census::RetirePath::Other,
                    );
                };
            }
        } else if let Some(mp) = self.mirror_peds.remove(&net_id) {
            unsafe { self.release_mirror_ped(mp, local_pos, now) };
        }
    }

    /// Applies an incoming `PopEntityImpact` from a non-owner onto the owner's real entity.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn on_entity_impact(&mut self, me: Entity, ev: &IpcEvent, now: f64) {
        let is_vehicle = ev.flags != 0;
        let (net_id, damage) = ev.pop_impact_net_id_and_damage();
        if net_id == 0 || damage == 0 {
            return;
        }
        crash::push(now as u32, phase::WORLD_POP_IMPACT, u64::from(net_id), u64::from(damage));
        unsafe {
            if is_vehicle {
                if let Some(&vid) = self.owner_id_to_veh.get(&net_id)
                    && exists(vid)
                {
                    let cur = call(Native::GetVehicleEngineHealth, Args::new().entity(vid))
                        .map(float_of)
                        .filter(|v| v.is_finite())
                        .unwrap_or(1.0);
                    let next = (cur - f32::from(damage) / 1000.0).max(0.0);
                    call(Native::SetVehicleEngineHealth, Args::new().entity(vid).float(next));
                }
            } else if let Some(&pid) = self.owner_id_to_ped.get(&net_id)
                && exists(pid)
                && !asks(Native::IsEntityDead, pid)
            {
                // Mission Wingman safety (fail-closed): never apply guest damage to friendly,
                // blipped-neutral, or unknown-relationship mission NPCs (even while an ally fights enemies).
                if asks(Native::IsEntityAMissionEntity, pid) {
                    let host_rel_group = call(Native::GetPedRelationshipGroupHash, Args::new().entity(me))
                        .map(|r| r[0] as u32)
                        .filter(|h| *h != 0);
                    let ped_rel_group = call(Native::GetPedRelationshipGroupHash, Args::new().entity(pid))
                        .map_or(0, |r| r[0] as u32);
                    let in_combat_any = call(Native::IsPedInCombat, Args::new().entity(pid).entity([0, 0]))
                        .is_some_and(|r| r[0] as u8 != 0);
                    let has_blip = call(Native::GetBlipFromEntity, Args::new().entity(pid).int(0))
                        .is_some_and(|r| r[0] as i32 != 0);
                    let (sig, _, _) =
                        read_mission_ped_signals(pid, me, host_rel_group, ped_rel_group, in_combat_any, has_blip);
                    if classify_mission_ped(sig).mission_friendly {
                        return;
                    }
                }
                let weapon = if ev.u32_b != 0 { ev.u32_b } else { crate::combat::FALLBACK_PISTOL };
                call(
                    Native::ApplyDamageToPed,
                    Args::new()
                        .entity(pid)
                        .int(i32::from(damage))
                        .int(ev.bone())
                        .entity([0, 0])
                        .flag(false)
                        .cell(u64::from(weapon)),
                );
            }
        }
    }

    /// Releases every active mirror naturally back to the engine's world, schedules sky-parked
    /// dormant entities for paced destruction (`<= 1 / 250 ms` via `poll_next_destroy` — zero
    /// single-tick destroy bursts), clears co-op-only remote door locks, and restores native police/density.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn release_all(
        &mut self,
        me: Option<Entity>,
        in_mission: bool,
        protected_peds: &[Entity],
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
    ) {
        let now = super::clock_ms();
        let mut released_v = 0usize;
        let mut released_p = 0usize;
        unsafe {
            self.restore_local_cops(me);
            for (_, mut mv) in self.mirror_vehs.drain() {
                match &mut mv.stage {
                    MirrorVehStage::Loading { hold, .. } => hold.release(),
                    MirrorVehStage::Asking { model, at, hold, .. } => {
                        hold.release();
                        if self.orphaned_asks.len() >= 32 {
                            self.orphaned_asks.remove(0);
                            self.s5_orphan_overflow += 1;
                        }
                        self.orphaned_asks.push((*model, *at, now));
                        self.s5_orphan_pushed += 1;
                    }
                    MirrorVehStage::Here { record, id, .. } => {
                        if exists(*id) {
                            if self.hands_off.contains(id) {
                                // Shared, ridden or being entered: left in the world untouched,
                                // except releasing any co-op-applied remote lock so the player is never trapped.
                                super::vehicles::maybe_unlock_coop_locked(*id, veh_damages, true, false, true);
                            } else {
                                let live_rec = rt::live_vehicle_record(*record, *id);
                                let clear_burnout = mv.visuals.burnout_asserted()
                                    && rt::local_vehicle_caps(live_rec, mv.local_kind).is_verified_wheeled();
                                let _ = rt::clear_vehicle_controls_safe(live_rec, *id);
                                call(Native::SetSirenWithNoDriver, Args::new().entity(*id).flag(false));
                                super::vehicles::clear_vehicle_visuals(*id, clear_burnout);
                                let is_mission_prot = in_mission && mv.kind == PopVehKind::MissionLocked as u8;
                                super::vehicles::maybe_unlock_coop_locked(*id, veh_damages, false, is_mission_prot, true);
                                freeze(*id, false);
                                if should_release_adopted_veh_mission_flag(mv.kind, in_mission, false) {
                                    super::vehicles::release_mission_entity(*id);
                                }
                                released_v += 1;
                            }
                        }
                    }
                }
            }
            for (_, mut mp) in self.mirror_peds.drain() {
                match &mut mp.stage {
                    MirrorPedStage::Loading { hold, .. } => hold.release(),
                    MirrorPedStage::Here { id, .. } => {
                        let protected = me == Some(*id) || protected_peds.contains(id);
                        if exists(*id) && !protected {
                            freeze(*id, false);
                            if should_unblock_adopted_ped_ai(mp.kind, mp.mission_friendly, in_mission) {
                                call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(*id).flag(false));
                                if mp.is_human {
                                    call(Native::SetPedConfigFlag, Args::new().entity(*id).int(294).flag(false));
                                }
                                call(Native::SetPedKeepTask, Args::new().entity(*id).flag(false));
                            }
                            if should_release_adopted_ped_mission_flag(mp.kind, mp.mission_friendly, in_mission, false) {
                                super::vehicles::release_mission_entity(*id);
                            }
                            released_p += 1;
                        }
                    }
                }
            }
        }
        // Sky-parked dormant pool entities drain peacefully at <= 1 / 250 ms via `poll_next_destroy`
        // (runs on every tick even while disconnected), eliminating single-tick bulk destroy spikes.
        let dormant_queued = self.pool.schedule_drain_all();
        if released_v > 0 || released_p > 0 || dormant_queued > 0 {
            log!(
                "phase4: released {released_v} vehicles and {released_p} peds naturally to world ({dormant_queued} dormant queued for paced eviction)"
            );
        }
        self.clear_owner_state();
        self.unbound_veh_ids.clear();
        self.owner_density_cap = None;
        self.promoted.clear();
        self.promoted_entities.clear();
        self.owner_promoted_vehs.clear();
        self.last_local_ped_count = MAX_POP_PEDS;
        self.last_local_veh_count = MAX_POP_VEHS;
        self.last_zone = ZoneControlState::default();
        self.ambient_gate.reset();
        self.sweep_tracker.reset();
        self.sweep_window = SweepTotals::default();
        self.spawn_gate.reset();
        self.migration.reset();
        self.headroom_gate.reset();
        unsafe { self.clear_veh_preloads() };
        self.dense_metrics.reset();
        self.last_mirror_tel_ms = 0.0;
    }

    /// Releases every active vehicle-model preload `ModelHold` cleanly (zero leaked refs).
    unsafe fn clear_veh_preloads(&mut self) {
        let _ = self.veh_preloader.clear();
        for (_, mut hold) in self.veh_preload_holds.drain() {
            unsafe { hold.release() };
        }
    }

    /// Returns `(suppressed_duplicates, stale_record_skips)` from the 10 s teardown delete ledger.
    pub fn delete_ledger_stats(&self) -> (u32, u32) {
        (self.delete_ledger.suppressed_duplicates(), self.delete_ledger.stale_record_skips())
    }

    /// Whether the title's road population is held off by this module.
    pub fn road_pop_disabled(&self) -> bool {
        self.road_pop_disabled
    }

    /// Gives road population, vehicle generators, and random boats back to the title (idempotent).
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn restore_road_population(&mut self) {
        self.owner_density_cap = None;
        self.road_pop_script = None;
        self.sweep_tracker.reset();
        self.sweep_window = SweepTotals::default();
        if self.gen_suppress_center.take().is_some() {
            unsafe { call(Native::SetAllVehicleGeneratorsActive, Args::new()) };
        }
        if !std::mem::take(&mut self.road_pop_disabled) {
            return;
        }
        unsafe {
            call(Native::EnableAmbientRoadPopulation, Args::new());
            call(Native::SetRandomBoats, Args::new().flag(true));
        }
        log!("phase4: local ambient population restored (road traffic, parked cars, boats, pedestrians)");
    }

    /// Holds per-frame ambient density multipliers (also called per render frame
    /// between ticks, as the title reads them each frame): `0.0` while hard
    /// suppression is active (Mirror / open world off), or the synced 1:1 cap on
    /// a shared-cell Owner.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn hold_zero_density(&self) {
        let (veh_m, ped_m) = if self.road_pop_disabled {
            (0.0, 0.0)
        } else if let Some(pair) = self.owner_density_cap {
            pair
        } else {
            return;
        };
        unsafe {
            call(Native::SetPedDensityMultiplierThisFrame, Args::new().float(ped_m));
            call(Native::SetScenarioPedDensityMultiplierThisFrame, Args::new().float(ped_m));
            call(Native::SetAmbientPedDensityMultiplierThisFrame, Args::new().float(ped_m));
            call(Native::SetVehicleDensityMultiplierThisFrame, Args::new().float(veh_m));
            call(Native::SetRandomVehicleDensityMultiplierThisFrame, Args::new().float(veh_m));
            call(Native::SetAmbientVehicleDensityMultiplierThisFrame, Args::new().float(veh_m));
            call(Native::SetParkedVehicleDensityMultiplierThisFrame, Args::new().float(veh_m));
        }
    }

    /// Hard suppression on and off (transitions), held each tick, and the sweeper.
    ///
    /// `suppress` controls road/generator suppression & zero density (subject to
    /// [`AmbientSuppressionGate`]), whereas `want_suppress` gates active sweeping so
    /// `sweep_ambient` stops immediately (`0 ms`) once the client becomes Owner or Solo.
    unsafe fn sync_ambient_suppression(&mut self, c: &WorldCtx, suppress: bool, want_suppress: bool) {
        unsafe {
            if !suppress {
                self.restore_road_population();
                return;
            }
            let cur_script = rt::script_now();
            if !self.road_pop_disabled {
                self.road_pop_disabled = true;
                self.road_pop_script = cur_script;
                self.sweep_ms = f64::MIN;
                self.sweep_tracker.reset();
                self.sweep_window = SweepTotals::default();
                call(Native::DisableAmbientRoadPopulation, Args::new().flag(true).flag(true));
                call(Native::SetRandomBoats, Args::new().flag(false));
                log!(
                    "phase4: local ambient population off ({}); only shared and mirrored entities exist here",
                    if c.open_world_on { "non-owner in a shared cell" } else { "open world off while connected" }
                );
            } else if cur_script.is_some() && cur_script != self.road_pop_script {
                // `DisableAmbientRoadPopulation` is keyed to the calling script thread ID in build 1.0.2.1;
                // re-assert when the active ridden script rotates so local traffic can never leak back in.
                self.road_pop_script = cur_script;
                call(Native::DisableAmbientRoadPopulation, Args::new().flag(true).flag(true));
            }
            if let Some(pos) = c.local_pos
                && self.gen_suppress_center.is_none_or(|prev| far(prev, pos) > GEN_SUPPRESS_RECENTER_M)
            {
                let min_p = [pos[0] - GEN_SUPPRESS_RADIUS_M, pos[1] - GEN_SUPPRESS_RADIUS_M, pos[2] - 120.0];
                let max_p = [pos[0] + GEN_SUPPRESS_RADIUS_M, pos[1] + GEN_SUPPRESS_RADIUS_M, pos[2] + 120.0];
                call(Native::SetAllVehicleGeneratorsActive, Args::new());
                call(
                    Native::SetAllVehicleGeneratorsActiveInArea,
                    Args::new().vector(min_p).vector(max_p).flag(false),
                );
                self.gen_suppress_center = Some(pos);
            }
            self.hold_zero_density();
            if should_run_ambient_sweep(suppress, want_suppress, c.in_cutscene) && ambient_sweep_due(self.sweep_ms, c.now) {
                self.sweep_ms = c.now;
                crash::push(c.now as u32, phase::WORLD_POP_SCAN, 0x5eef, 0);
                self.sweep_ambient(c);
            }
        }
    }

    /// Removes the title's own random ambient vehicles (with their ambient occupants)
    /// and peds near the local player, at most [`AMBIENT_SWEEP_MAX_PER_PASS`] freshly
    /// queued destroys per pass. Pre-checks engine destroy readiness before calling
    /// `SetEntityAsMissionEntity` and deduplicates already-handled live records so
    /// pending or non-destroyable entities are never re-marked or double-counted.
    unsafe fn sweep_ambient(&mut self, c: &WorldCtx) {
        let Some(center) = c.local_pos else { return };
        let before = self.orphaned_asks.len();
        self.orphaned_asks.retain(|&(_, _, at_ms)| c.now - at_ms < ORPHAN_ASK_TTL_MS);
        self.s5_orphan_expired += (before - self.orphaned_asks.len()) as u64;
        let mirror_vehs: Vec<Entity> = self
            .mirror_vehs
            .values()
            .filter_map(|v| match v.stage {
                MirrorVehStage::Here { id, .. } => Some(id),
                _ => None,
            })
            .collect();
        let mirror_peds: Vec<Entity> = self
            .mirror_peds
            .values()
            .filter_map(|p| match p.stage {
                MirrorPedStage::Here { id, .. } => Some(id),
                _ => None,
            })
            .collect();
        let pending: Vec<(u64, Vec3)> = c
            .pending_vehicle_asks
            .iter()
            .copied()
            .chain(self.mirror_vehs.values().filter_map(|v| match v.stage {
                MirrorVehStage::Asking { model, at, .. } => Some((model, at)),
                _ => None,
            }))
            .collect();
        let owner_vehs = &self.owner_published_vehs;
        let owner_peds = &self.owner_published_peds;
        let protected_ped = |p: Entity| {
            p == c.me || c.protected_peds.contains(&p) || mirror_peds.contains(&p) || owner_peds.contains(&p)
        };
        let mut budget = AMBIENT_SWEEP_MAX_PER_PASS;
        let mut pass = SweepPassCounts::default();
        self.sweep_tracker.begin_pass();
        let mut scanned_peds = false;
        unsafe {
            // 1. Vehicles police-first then nearest-first (including empty late orphaned `VehicleAsk` arrivals).
            let mut cands: Vec<(bool, f32, usize, SweepEntityKey, Entity, bool)> = Vec::new();
            rt::each_vehicle(|rec| {
                let Some(entity_num) = rt::entity_number(rec) else { return };
                let key = (rec, entity_num);
                if self.sweep_tracker.observe_tracked_veh(key).is_some() {
                    pass.redundant_skipped = pass.redundant_skipped.saturating_add(1);
                    return;
                }
                if let Some(fast_pos) = rt::entity_pos(rec)
                    && far(fast_pos, center) > AMBIENT_SWEEP_RANGE_M + 4.0
                {
                    return;
                }
                let Some(id) = rt::script_id(rec) else { return };
                if self.hands_off.contains(&id)
                    || self.last_local_veh == Some(id)
                    || mirror_vehs.contains(&id)
                    || owner_vehs.contains(&id)
                    || self.pool.is_dormant(id)
                    || !exists(id)
                {
                    return;
                }
                let Some(pos) = coords(id) else { return };
                let d = far(pos, center);
                if d > AMBIENT_SWEEP_RANGE_M {
                    return;
                }
                let model = rt::model_key(rec);
                if pending.iter().any(|(m, at)| Some(*m) == model && far(pos, *at) < AMBIENT_SWEEP_ASK_GUARD_M) {
                    return;
                }
                let is_orphan_ask = model.is_some_and(|m| {
                    self.orphaned_asks.iter().any(|&(om, oat, _)| om == m && far(pos, oat) < 18.0)
                });
                let is_siren = asks(Native::IsVehicleSirenOn, id);
                cands.push((is_siren, d, rec, key, id, is_orphan_ask));
            });
            cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.total_cmp(&b.1)));
            for (is_siren, dist_m, rec, veh_key, id, is_orphan_ask) in cands {
                if budget == 0 {
                    break;
                }
                if !exists(id) {
                    continue;
                }
                let veh_pop = population_type(id);
                let veh_mission = c.in_mission && asks(Native::IsEntityAMissionEntity, id);
                if !can_sweep_ambient_vehicle(veh_pop, c.in_mission, veh_mission, is_orphan_ask, false) {
                    if is_siren {
                        pass.unqualified_police_seen = pass.unqualified_police_seen.saturating_add(1);
                    }
                    continue;
                }
                match rt::destroy_readiness(rec) {
                    DestroyReadiness::Ready => {}
                    DestroyReadiness::AlreadyPending => {
                        self.sweep_tracker.track_veh(veh_key, SweepTrackKind::AlreadyPending);
                        pass.already_pending = pass.already_pending.saturating_add(1);
                        continue;
                    }
                    DestroyReadiness::NotDestroyable => {
                        self.sweep_tracker.track_veh(veh_key, SweepTrackKind::NotDestroyable);
                        pass.not_destroyable = pass.not_destroyable.saturating_add(1);
                        continue;
                    }
                }
                let max = call(Native::GetVehicleMaxNumberOfPassengers, Args::new().entity(id))
                    .map_or(SWEEP_MAX_SEATS, |r| r[0] as i32)
                    .clamp(0, SWEEP_MAX_SEATS);
                let mut ready_occupants: Vec<(Entity, usize, SweepEntityKey, u32, bool)> = Vec::new();
                let mut seen_occupants: Vec<Entity> = Vec::new();
                let mut any_cop_occ = is_siren;
                let mut keep = false;
                for seat in i32::from(DRIVER_SEAT)..max {
                    let Some(occ) = call(Native::GetPedInVehicleSeat, Args::new().entity(id).int(seat)).and_then(entity_of) else {
                        continue;
                    };
                    if seen_occupants.contains(&occ) {
                        continue;
                    }
                    seen_occupants.push(occ);
                    let occ_pop = population_type(occ);
                    let occ_is_cop = asks(Native::IsPedLawEnforcement, occ);
                    if occ_is_cop {
                        any_cop_occ = true;
                    }
                    let occ_mission = c.in_mission && asks(Native::IsEntityAMissionEntity, occ);
                    if !can_sweep_ambient_occupant(
                        protected_ped(occ),
                        asks(Native::IsPedAPlayer, occ),
                        occ_pop,
                        c.in_mission,
                        occ_mission,
                    ) {
                        if occ_is_cop && !protected_ped(occ) {
                            pass.unqualified_police_seen = pass.unqualified_police_seen.saturating_add(1);
                        }
                        keep = true;
                        break;
                    }
                    let Some(prec) = rt::ped_of(occ) else {
                        keep = true;
                        break;
                    };
                    let Some(occ_num) = rt::entity_number(prec) else {
                        keep = true;
                        break;
                    };
                    let occ_key = (prec, occ_num);
                    match self.sweep_tracker.observe_tracked_ped(occ_key) {
                        Some(SweepTrackKind::NotDestroyable) => {
                            pass.redundant_skipped = pass.redundant_skipped.saturating_add(1);
                            keep = true;
                            break;
                        }
                        Some(SweepTrackKind::Queued | SweepTrackKind::AlreadyPending) => {
                            pass.redundant_skipped = pass.redundant_skipped.saturating_add(1);
                            continue;
                        }
                        None => {}
                    }
                    match rt::destroy_readiness(prec) {
                        DestroyReadiness::Ready => ready_occupants.push((occ, prec, occ_key, occ_pop, occ_is_cop)),
                        DestroyReadiness::AlreadyPending => {
                            self.sweep_tracker.track_ped(occ_key, SweepTrackKind::AlreadyPending);
                            pass.already_pending = pass.already_pending.saturating_add(1);
                        }
                        DestroyReadiness::NotDestroyable => {
                            self.sweep_tracker.track_ped(occ_key, SweepTrackKind::NotDestroyable);
                            pass.not_destroyable = pass.not_destroyable.saturating_add(1);
                            keep = true;
                            break;
                        }
                    }
                }
                if !keep
                    && !can_sweep_ambient_vehicle(veh_pop, c.in_mission, veh_mission, is_orphan_ask, !seen_occupants.is_empty())
                {
                    keep = true;
                }
                if keep || ready_occupants.len() + 1 > budget {
                    continue;
                }
                for (occ, prec, occ_key, occ_pop, occ_is_cop) in ready_occupants {
                    if !self.delete_ledger.try_claim(Some(occ_key), Some(occ), c.now) {
                        self.sweep_tracker.track_ped(occ_key, SweepTrackKind::Queued);
                        pass.redundant_skipped = pass.redundant_skipped.saturating_add(1);
                        continue;
                    }
                    // Direct `rt::destroy_checked` (`Site::DestroyPed`) does not require
                    // `SetEntityAsMissionEntity`; avoiding it prevents burning `DAT_147bc4fd8`.
                    pass.attempted = pass.attempted.saturating_add(1);
                    match rt::destroy_checked(prec) {
                        DestroyOutcome::Queued => {
                            self.sweep_tracker.track_ped(occ_key, SweepTrackKind::Queued);
                            budget -= 1;
                            pass.record_queued(false, occ_is_cop, dist_m, occ_pop);
                        }
                        DestroyOutcome::AlreadyPending => {
                            self.sweep_tracker.track_ped(occ_key, SweepTrackKind::AlreadyPending);
                            pass.already_pending = pass.already_pending.saturating_add(1);
                        }
                        DestroyOutcome::NotDestroyable => {
                            self.sweep_tracker.track_ped(occ_key, SweepTrackKind::NotDestroyable);
                            pass.not_destroyable = pass.not_destroyable.saturating_add(1);
                        }
                    }
                }
                if !self.delete_ledger.try_claim(Some(veh_key), Some(id), c.now) {
                    self.sweep_tracker.track_veh(veh_key, SweepTrackKind::Queued);
                    pass.redundant_skipped = pass.redundant_skipped.saturating_add(1);
                    continue;
                }
                pass.attempted = pass.attempted.saturating_add(1);
                match rt::destroy_checked(rec) {
                    DestroyOutcome::Queued => {
                        self.sweep_tracker.track_veh(veh_key, SweepTrackKind::Queued);
                        budget -= 1;
                        pass.record_queued(true, any_cop_occ, dist_m, veh_pop);
                        if is_orphan_ask {
                            self.s5_orphan_reaped += 1;
                        }
                    }
                    DestroyOutcome::AlreadyPending => {
                        self.sweep_tracker.track_veh(veh_key, SweepTrackKind::AlreadyPending);
                        pass.already_pending = pass.already_pending.saturating_add(1);
                    }
                    DestroyOutcome::NotDestroyable => {
                        self.sweep_tracker.track_veh(veh_key, SweepTrackKind::NotDestroyable);
                        pass.not_destroyable = pass.not_destroyable.saturating_add(1);
                    }
                }
            }
            // 2. Peds on foot (local duplicate police first, then nearest-first).
            if budget > 0 {
                scanned_peds = true;
                let mut peds: Vec<(bool, f32, usize, SweepEntityKey, Entity)> = Vec::new();
                rt::each_ped(|rec| {
                    let Some(entity_num) = rt::entity_number(rec) else { return };
                    let key = (rec, entity_num);
                    if self.sweep_tracker.observe_tracked_ped(key).is_some() {
                        pass.redundant_skipped = pass.redundant_skipped.saturating_add(1);
                        return;
                    }
                    if let Some(fast_pos) = rt::entity_pos(rec)
                        && far(fast_pos, center) > AMBIENT_SWEEP_RANGE_M + 4.0
                    {
                        return;
                    }
                    let Some(id) = rt::script_id(rec) else { return };
                    if protected_ped(id) || self.pool.is_dormant(id) || !exists(id) {
                        return;
                    }
                    let Some(pos) = coords(id) else { return };
                    let d = far(pos, center);
                    if d > AMBIENT_SWEEP_RANGE_M {
                        return;
                    }
                    let is_cop = asks(Native::IsPedLawEnforcement, id);
                    peds.push((is_cop, d, rec, key, id));
                });
                peds.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.total_cmp(&b.1)));
                let synced_animals_active = sync_animals_enabled()
                    && self
                        .mirror_peds
                        .values()
                        .any(|p| matches!(p.stage, MirrorPedStage::Here { .. }) && !p.is_human);
                let mut animals_spared: u16 = 0;
                for (is_cop, dist_m, _rec, ped_key, id) in peds {
                    if budget == 0 {
                        break;
                    }
                    if !exists(id) {
                        continue;
                    }
                    let is_human = asks(Native::IsPedHuman, id);
                    if !is_human && !synced_animals_active {
                        animals_spared = animals_spared.saturating_add(1);
                        continue;
                    }
                    let in_veh = is_human
                        && call(Native::IsPedInAnyVehicle, Args::new().entity(id).flag(false).flag(false).flag(false))
                            .is_some_and(|r| r[0] as u8 != 0);
                    let ped_pop = population_type(id);
                    let is_mission = c.in_mission && asks(Native::IsEntityAMissionEntity, id);
                    if !can_sweep_ambient_ped_for_mode(
                        protected_ped(id),
                        asks(Native::IsPedAPlayer, id),
                        is_human,
                        ped_pop,
                        c.in_mission,
                        is_mission,
                        in_veh,
                        synced_animals_active,
                    ) {
                        if is_cop && !in_veh && !protected_ped(id) {
                            pass.unqualified_police_seen = pass.unqualified_police_seen.saturating_add(1);
                        }
                        continue;
                    }
                    let Some(live_rec) = rt::ped_of(id) else { continue };
                    match rt::destroy_readiness(live_rec) {
                        DestroyReadiness::Ready => {}
                        DestroyReadiness::AlreadyPending => {
                            self.sweep_tracker.track_ped(ped_key, SweepTrackKind::AlreadyPending);
                            pass.already_pending = pass.already_pending.saturating_add(1);
                            continue;
                        }
                        DestroyReadiness::NotDestroyable => {
                            self.sweep_tracker.track_ped(ped_key, SweepTrackKind::NotDestroyable);
                            pass.not_destroyable = pass.not_destroyable.saturating_add(1);
                            continue;
                        }
                    }
                    if !self.delete_ledger.try_claim(Some(ped_key), Some(id), c.now) {
                        self.sweep_tracker.track_ped(ped_key, SweepTrackKind::Queued);
                        pass.redundant_skipped = pass.redundant_skipped.saturating_add(1);
                        continue;
                    }
                    pass.attempted = pass.attempted.saturating_add(1);
                    match rt::destroy_checked(live_rec) {
                        DestroyOutcome::Queued => {
                            self.sweep_tracker.track_ped(ped_key, SweepTrackKind::Queued);
                            budget -= 1;
                            pass.record_queued(false, is_cop, dist_m, ped_pop);
                        }
                        DestroyOutcome::AlreadyPending => {
                            self.sweep_tracker.track_ped(ped_key, SweepTrackKind::AlreadyPending);
                            pass.already_pending = pass.already_pending.saturating_add(1);
                        }
                        DestroyOutcome::NotDestroyable => {
                            self.sweep_tracker.track_ped(ped_key, SweepTrackKind::NotDestroyable);
                            pass.not_destroyable = pass.not_destroyable.saturating_add(1);
                        }
                    }
                }
                self.dense_metrics.set_animals_preserved_pass(animals_spared);
            }
        }
        self.sweep_tracker.finish_pass(true, scanned_peds);
        let win_log = self.sweep_window.record_pass(pass);
        let sess_log = self.sweep_totals.record_pass(pass);
        if win_log || sess_log {
            log!(
                "phase4: ambient sweeper queued {} (win={} [v={} p={} cop={} near={} far={} pt={}], sess={} [pend={} unrem={} dedup={} unq_cop={} dl_dup={}])",
                pass.queued,
                self.sweep_window.queued,
                self.sweep_window.vehs_queued,
                self.sweep_window.peds_queued,
                self.sweep_window.police_queued,
                self.sweep_window.near_queued,
                self.sweep_window.far_queued,
                self.sweep_window.format_pop_types(),
                self.sweep_totals.queued,
                self.sweep_totals.already_pending,
                self.sweep_totals.not_destroyable,
                self.sweep_totals.redundant_skipped,
                self.sweep_window.unqualified_police_seen,
                self.delete_ledger.suppressed_duplicates(),
            );
        }
    }

    /// A mirror the local player rides or enters, or that shared vehicles adopted, is
    /// forgotten in place (never pooled, hidden or destroyed); its mirrored occupants go.
    unsafe fn detach_promoted(&mut self, c: &WorldCtx) {
        let promoted: Vec<u16> = self
            .mirror_vehs
            .iter()
            .filter(|(_, mv)| matches!(mv.stage, MirrorVehStage::Here { id, .. } if self.hands_off.contains(&id)))
            .map(|(&nid, _)| nid)
            .collect();
        for nid in promoted {
            if let Some(mv) = self.mirror_vehs.remove(&nid) {
                if let MirrorVehStage::Here { id, .. } = mv.stage {
                    self.promoted_entities.insert(id, (nid, c.now));
                    log!("phase4: mirrored vehicle #{nid} promoted in place to a shared / ridden vehicle ({:#x})", id[0]);
                }
                self.promoted.insert(nid, c.now);
                let riders: Vec<u16> = self
                    .mirror_peds
                    .iter()
                    .filter(|(_, mp)| mp.seated_veh == Some((false, u32::from(nid))))
                    .map(|(&pid, _)| pid)
                    .collect();
                for pid in riders {
                    if let Some(mp) = self.mirror_peds.remove(&pid) {
                        unsafe { self.release_mirror_ped(mp, c.local_pos, c.now) };
                    }
                }
            }
        }
        self.promoted.retain(|_, at| c.now - *at < PROMOTED_FORGET_MS);
        self.promoted_entities.retain(|_, &mut (_, at)| c.now - at < PROMOTED_FORGET_MS);
        self.owner_promoted_vehs.retain(|_, at| c.now - *at < OWNER_PROMOTED_SUPPRESS_MS);
    }

    /// Mirrored street vehicles here `(entity, record, model)` for in-place promotion.
    pub fn mirror_vehicles(&self) -> Vec<(Entity, usize, u64)> {
        self.mirror_vehs
            .values()
            .filter_map(|v| match v.stage {
                MirrorVehStage::Here { record, id, model } => Some((id, record, model)),
                _ => None,
            })
            .collect()
    }

    /// Live `(entity, pop_net_id)` lookup for mirrored, recently detached, and Owner-published
    /// street vehicles so `Vehicles::drive_handoff` attaches `promoted_pop_net_id` on BOTH
    /// Mirror and Owner boards (and across `VehicleRegister` retries under packet loss).
    pub fn mirror_pop_ids(&self) -> Vec<(Entity, u16)> {
        let mut out = Vec::with_capacity(self.mirror_vehs.len() + self.promoted_entities.len() + self.owner_veh_ids.len());
        for (&nid, v) in &self.mirror_vehs {
            if let MirrorVehStage::Here { id, .. } = v.stage {
                out.push((id, nid));
            }
        }
        for (&id, &(nid, _)) in &self.promoted_entities {
            if !out.iter().any(|&(e, _)| e == id) {
                out.push((id, nid));
            }
        }
        for (&id, &nid) in &self.owner_veh_ids {
            if !out.iter().any(|&(e, _)| e == id) {
                out.push((id, nid));
            }
        }
        out
    }

    /// Seamless `Mirror -> Owner` authority handover: adopts live mirrored vehicles and peds
    /// directly into Owner maps preserving `(net_id, entity_gen)`, restores native AI (including
    /// Police and Combat units), and safely releases non-mission script-entity marks so
    /// `VEHICLE_SCRIPT_COUNT` returns immediately to baseline without despawning visible traffic.
    unsafe fn adopt_mirrors_to_owner(
        &mut self,
        c: &WorldCtx,
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
    ) {
        let mut adopted_v = 0usize;
        let mut released_v = 0usize;
        let mut adopted_p = 0usize;
        let mut released_p = 0usize;
        for (nid, mut mv) in std::mem::take(&mut self.mirror_vehs) {
            match &mut mv.stage {
                MirrorVehStage::Loading { hold, .. } => unsafe { hold.release() },
                MirrorVehStage::Asking { model, at, hold, .. } => {
                    unsafe { hold.release() };
                    if self.orphaned_asks.len() >= 32 {
                        self.orphaned_asks.remove(0);
                        self.s5_orphan_overflow += 1;
                    }
                    self.orphaned_asks.push((*model, *at, c.now));
                    self.s5_orphan_pushed += 1;
                }
                MirrorVehStage::Here { record, id, .. } => {
                    if unsafe { exists(*id) } && !self.hands_off.contains(id) {
                        let live_rec = unsafe { rt::live_vehicle_record(*record, *id) };
                        unsafe {
                            let clear_burnout = mv.visuals.burnout_asserted()
                                && rt::local_vehicle_caps(live_rec, mv.local_kind).is_verified_wheeled();
                            let _ = rt::clear_vehicle_controls_safe(live_rec, *id);
                            super::vehicles::clear_vehicle_visuals(*id, clear_burnout);
                            call(Native::SetSirenWithNoDriver, Args::new().entity(*id).flag(false));
                            let _ = veh_damages.take_remote_lock(*id);
                            freeze(*id, false);
                            let release = should_release_adopted_veh_mission_flag(mv.kind, c.in_mission, false);
                            if self.s0_on {
                                let o = if release {
                                    crate::s0_census::RetireOutcome::ReleaseRequested
                                } else {
                                    crate::s0_census::RetireOutcome::KeptMission
                                };
                                self.s0_note(*id, live_rec, nid, crate::s0_census::RetirePath::AdoptOwner, o, c.now);
                            }
                            if release {
                                super::vehicles::release_mission_entity(*id);
                                released_v += 1;
                            }
                        }
                        let egen = if mv.entity_gen != 0 { mv.entity_gen } else { self.alloc_gen() };
                        self.owner_veh_ids.insert(*id, nid);
                        self.owner_id_to_veh.insert(nid, *id);
                        if mv.kind == PopVehKind::Police as u8 {
                            self.owner_police_vehs.insert(*id);
                        }
                        if let Some(rec) = live_rec {
                            self.owner_id_to_veh_rec.insert(nid, rec);
                        } else {
                            self.owner_id_to_veh_rec.remove(&nid);
                        }
                        self.owner_veh_gen.insert(nid, egen);
                        adopted_v += 1;
                    }
                }
            }
        }
        for (nid, mut mp) in std::mem::take(&mut self.mirror_peds) {
            match &mut mp.stage {
                MirrorPedStage::Loading { hold, .. } => unsafe { hold.release() },
                MirrorPedStage::Here { id, .. } => {
                    let protected = *id == c.me || c.protected_peds.contains(id);
                    if unsafe { exists(*id) } && !protected {
                        unsafe {
                            freeze(*id, false);
                            if should_unblock_adopted_ped_ai(mp.kind, mp.mission_friendly, c.in_mission) {
                                call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(*id).flag(false));
                                if mp.is_human {
                                    call(Native::SetPedConfigFlag, Args::new().entity(*id).int(294).flag(false));
                                }
                                call(Native::SetPedKeepTask, Args::new().entity(*id).flag(false));
                            }
                            if should_release_adopted_ped_mission_flag(mp.kind, mp.mission_friendly, c.in_mission, false) {
                                super::vehicles::release_mission_entity(*id);
                                released_p += 1;
                            }
                        }
                        let egen = if mp.entity_gen != 0 { mp.entity_gen } else { self.alloc_gen() };
                        self.owner_ped_ids.insert(*id, nid);
                        self.owner_id_to_ped.insert(nid, *id);
                        self.owner_ped_gen.insert(nid, egen);
                        adopted_p += 1;
                    }
                }
            }
        }
        if adopted_v > 0 || adopted_p > 0 {
            log!(
                "full_pop: adopted {adopted_v} vehicles ({released_v} script-released) and {adopted_p} peds ({released_p} script-released) in place (Mirror -> Owner)"
            );
        }
    }

    /// Seamless `Mirror -> Solo` handover: hands live ambient mirrors back to the engine's
    /// natural world simulation (`SetEntityAsNoLongerNeeded` + AI unblocked) instead of hiding
    /// or teleporting them under the map.
    unsafe fn release_mirrors_naturally(
        &mut self,
        c: &WorldCtx,
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
    ) {
        let mut released_v = 0usize;
        let mut released_p = 0usize;
        let s0_on = self.s0_on;
        let mut s0_events: Vec<(Entity, Option<usize>, u16, crate::s0_census::RetireOutcome)> = Vec::new();
        for (_, mut mv) in self.mirror_vehs.drain() {
            match &mut mv.stage {
                MirrorVehStage::Loading { hold, .. } => unsafe { hold.release() },
                MirrorVehStage::Asking { model, at, hold, .. } => {
                    unsafe { hold.release() };
                    if self.orphaned_asks.len() >= 32 {
                        self.orphaned_asks.remove(0);
                        self.s5_orphan_overflow += 1;
                    }
                    self.orphaned_asks.push((*model, *at, c.now));
                    self.s5_orphan_pushed += 1;
                }
                MirrorVehStage::Here { record, id, .. } => {
                    if unsafe { exists(*id) } && !self.hands_off.contains(id) {
                        let live_rec = unsafe { rt::live_vehicle_record(*record, *id) };
                        unsafe {
                            let clear_burnout = mv.visuals.burnout_asserted()
                                && rt::local_vehicle_caps(live_rec, mv.local_kind).is_verified_wheeled();
                            let _ = rt::clear_vehicle_controls_safe(live_rec, *id);
                            call(Native::SetSirenWithNoDriver, Args::new().entity(*id).flag(false));
                            super::vehicles::clear_vehicle_visuals(*id, clear_burnout);
                            let is_mission_prot = c.in_mission && mv.kind == PopVehKind::MissionLocked as u8;
                            super::vehicles::maybe_unlock_coop_locked(*id, veh_damages, false, is_mission_prot, true);
                            freeze(*id, false);
                            let release = should_release_adopted_veh_mission_flag(mv.kind, c.in_mission, false);
                            if s0_on {
                                let o = if release {
                                    crate::s0_census::RetireOutcome::ReleaseRequested
                                } else {
                                    crate::s0_census::RetireOutcome::KeptMission
                                };
                                s0_events.push((*id, live_rec, mv.net_id, o));
                            }
                            if release {
                                super::vehicles::release_mission_entity(*id);
                            }
                        }
                        released_v += 1;
                    }
                }
            }
        }
        for (id, rec, net_id, o) in s0_events {
            self.s0_note(id, rec, net_id, crate::s0_census::RetirePath::ReleaseSolo, o, c.now);
        }
        for (_, mut mp) in self.mirror_peds.drain() {
            match &mut mp.stage {
                MirrorPedStage::Loading { hold, .. } => unsafe { hold.release() },
                MirrorPedStage::Here { id, .. } => {
                    let protected = *id == c.me || c.protected_peds.contains(id);
                    if unsafe { exists(*id) } && !protected {
                        unsafe {
                            freeze(*id, false);
                            if should_unblock_adopted_ped_ai(mp.kind, mp.mission_friendly, c.in_mission) {
                                call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(*id).flag(false));
                                if mp.is_human {
                                    call(Native::SetPedConfigFlag, Args::new().entity(*id).int(294).flag(false));
                                }
                                call(Native::SetPedKeepTask, Args::new().entity(*id).flag(false));
                            }
                            if should_release_adopted_ped_mission_flag(mp.kind, mp.mission_friendly, c.in_mission, false) {
                                super::vehicles::release_mission_entity(*id);
                            }
                        }
                        released_p += 1;
                    }
                }
            }
        }
        if released_v > 0 || released_p > 0 {
            log!("full_pop: released {released_v} vehicles and {released_p} peds naturally to world (Mirror -> Solo)");
        }
    }

    /// Mirrored world vehicles here `(net_id, entity, record)` for appearance sync.
    pub fn mirror_vehicle_entries(&self) -> Vec<(u16, Entity, usize)> {
        self.mirror_vehs
            .iter()
            .filter_map(|(&nid, v)| match v.stage {
                MirrorVehStage::Here { record, id, .. } => Some((nid, id, record)),
                _ => None,
            })
            .collect()
    }

    /// Owner-published world vehicles `(local_net_id, entity, record)` for appearance capture.
    pub fn owner_published_vehicle_entries(&self) -> Vec<(u16, Entity, usize)> {
        self.owner_published_vehs
            .iter()
            .filter_map(|id| {
                let &nid = self.owner_veh_ids.get(id)?;
                let rec = self.owner_id_to_veh_rec.get(&nid).copied().unwrap_or(0);
                Some((nid, *id, rec))
            })
            .collect()
    }

    unsafe fn restore_local_cops(&mut self, me: Option<Entity>) {
        if !self.cops_suppressed {
            return;
        }
        self.cops_suppressed = false;
        self.cops_suppress_script = None;
        self.cops_suppress_last_wanted = 0;
        self.cops_suppress_last_ms = 0.0;
        unsafe {
            call(Native::SetCreateRandomCops, Args::new().flag(true));
            if let Some(ped) = me
                && exists(ped)
            {
                call(Native::EnableDispatchLaw2, Args::new().entity(ped).flag(true));
                call(Native::SetPoliceIgnorePlayer, Args::new().entity(ped).flag(false));
            }
        }
        log!("phase4: native police dispatch restored");
    }

    unsafe fn sync_cop_suppression(&mut self, me: Entity, suppress: bool, wanted_level: u8, now: f64) {
        let cur_script = unsafe { rt::script_now() };
        if suppress && !self.cops_suppressed {
            self.cops_suppressed = true;
            self.cops_suppress_script = cur_script;
            self.cops_suppress_last_wanted = wanted_level;
            self.cops_suppress_last_ms = now;
            unsafe {
                // Suppress local duplicate cop waves & dispatch without calling `SetPoliceIgnorePlayer(true)`
                // so mirrored police units and wanted LOS/evasion still engage the Mirror player properly.
                call(Native::SetCreateRandomCops, Args::new().flag(false));
                call(Native::EnableDispatchLaw2, Args::new().entity(me).flag(false));
                call(Native::SetPoliceIgnorePlayer, Args::new().entity(me).flag(false));
            }
            log!("phase4: local duplicate random cops suppressed (mirroring cell owner police)");
        } else if suppress && should_reassert_cop_suppression(
            true,
            cur_script,
            self.cops_suppress_script,
            wanted_level,
            self.cops_suppress_last_wanted,
            self.cops_suppress_last_ms,
            now,
        ) {
            self.cops_suppress_script = cur_script;
            self.cops_suppress_last_wanted = wanted_level;
            self.cops_suppress_last_ms = now;
            unsafe {
                call(Native::SetCreateRandomCops, Args::new().flag(false));
                call(Native::EnableDispatchLaw2, Args::new().entity(me).flag(false));
                call(Native::SetPoliceIgnorePlayer, Args::new().entity(me).flag(false));
            }
        } else if !suppress && self.cops_suppressed {
            unsafe { self.restore_local_cops(Some(me)) };
        }
    }

    /// Advances one script-thread tick of Phase 4 / Beta.3 open-world mirroring/scanning.
    ///
    /// Writes directly into caller-owned heap `out_local` (0 B of `LocalPopSnapshot` on the
    /// script-thread stack) and returns `(wrote_local, telemetry)`.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn tick(
        &mut self,
        c: &WorldCtx,
        out_local: &mut LocalPopSnapshot,
        col_req: &mut vehicle::CollisionRequestScheduler,
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
    ) -> (bool, WorldTelemetry) {
        // 0. What is never this module's to pool or destroy, mirrors promoted in place,
        // and the hard ambient suppression (with its sweeper).
        if c.local_veh.is_some() {
            self.last_local_veh = c.local_veh;
        }
        self.hands_off.clear();
        self.hands_off.extend(c.protected_vehs.iter().copied().chain(c.local_veh).chain(c.entering_veh).chain(self.last_local_veh));
        self.s0_on = c.sync_s0_on;
        if self.s0_on && self.s0_clock.due(c.now) {
            unsafe { self.s0_census(c) };
        }
        unsafe { self.detach_promoted(c) };
        let zone = c.remote_pop.filter(|_| c.open_world_on).map(|r| r.zone);
        let next_role = match zone {
            None => ZoneRoleMode::Solo,
            Some(z) => {
                if z.solo != 0 || z.profile == 0 || z.owner_id == 0 {
                    ZoneRoleMode::Solo
                } else if z.is_owner != 0 {
                    ZoneRoleMode::Owner
                } else {
                    ZoneRoleMode::Mirror
                }
            }
        };
        let cell = zone.map_or((0, 0), |z| (z.cell_x, z.cell_y));
        match self.migration.observe_role(next_role, cell, c.now) {
            RoleTransitionAction::None => {}
            RoleTransitionAction::AdoptMirrorsInPlace => unsafe { self.adopt_mirrors_to_owner(c, veh_damages) },
            RoleTransitionAction::BeginOwnerToMirrorGrace => {
                log!("full_pop: Owner -> Mirror handover grace active (2.5 s in-place adoption)");
            }
            RoleTransitionAction::BeginSoloToMirrorGrace => {
                // Stale Solo owner IDs belong to local engine space, never the foreign cluster's net_id table:
                // clear them before entering 2.5 s spatial adoption grace so overlapping local entities adopt by model+pos cleanly.
                self.clear_owner_state();
                log!("full_pop: Solo -> Mirror handover grace active (2.5 s spatial adoption, stale solo IDs cleared)");
            }
            RoleTransitionAction::ReleaseMirrorsNaturallyToWorld => unsafe {
                self.release_mirrors_naturally(c, veh_damages)
            },
        }
        let in_adopt_grace = self.migration.in_adoption_grace(c.now);
        let want_suppress = match zone {
            None => should_suppress_local_ambient(c.server_connected, c.open_world_on, true, false),
            Some(z) => {
                // Until the server assigns a cell (owner 0) the client reports solo.
                let assigned = z.owner_id != 0;
                let open = c.open_world_on && !(assigned && z.profile == 0);
                should_suppress_local_ambient(c.server_connected, open, z.solo != 0 || !assigned, z.is_owner != 0)
            }
        };
        let immediate_owner_release = zone.is_some_and(|z| is_same_cell_owner_promotion(self.last_zone, z, c.open_world_on));
        let suppress = self.ambient_gate.step_with_release(c.server_connected, want_suppress, immediate_owner_release, c.now);
        // Pause `sweep_ambient` during the 2.5 s `Owner -> Mirror` grace so local entities adopt in place.
        unsafe { self.sync_ambient_suppression(c, suppress, want_suppress && !in_adopt_grace) };

        // 1. Dynamically bound dormant vehicle cache below `VEHICLE_SCRIPT_COUNT` ceiling and
        // always pump paced dormant-pool evictions (<= 1 Destroy / 250 ms).
        let dormant_veh_cap = c.pools.dynamic_dormant_veh_cap();
        self.pool.trim_dormant_vehs(dormant_veh_cap);
        crash::push(c.now as u32, phase::WORLD_POP_POOL, self.pool.pending_evictions() as u64, 0);
        if let Some(evict) = self.pool.poll_next_destroy(c.health, c.now) {
            use crate::s0_census::{RetireOutcome as O, RetirePath as P};
            let s0_veh = self.s0_on && evict.is_vehicle;
            unsafe {
                if s0_veh && !exists(evict.id) {
                    self.s0_note(evict.id, None, 0, P::Evict, O::DropGone, c.now);
                }
                if exists(evict.id) {
                    let live_rec = if evict.is_vehicle {
                        rt::live_vehicle_record(evict.record, evict.id)
                    } else {
                        rt::ped_of(evict.id).filter(|&r| r == evict.record)
                    };
                    if let Some(rec) = live_rec {
                        if rt::is_entity_being_destroyed(rec) {
                            if s0_veh {
                                self.s0_note(evict.id, Some(rec), 0, P::Evict, O::DropBeingDestroyed, c.now);
                            }
                            self.delete_ledger.record_stale_skip();
                        } else {
                            let key = rt::entity_number(rec).map(|n| (rec, n));
                            let claimed = self.delete_ledger.try_claim(key, Some(evict.id), c.now);
                            if !claimed && s0_veh {
                                self.s0_note(evict.id, Some(rec), 0, P::Evict, O::DropClaimDup, c.now);
                            }
                            if claimed {
                                if s0_veh {
                                    self.s0_note(evict.id, Some(rec), 0, P::Evict, O::ReleaseRequested, c.now);
                                }
                                super::vehicles::release_mission_entity(evict.id);
                                let after_exists = exists(evict.id);
                                let after_rec = if after_exists {
                                    if evict.is_vehicle {
                                        rt::live_vehicle_record(rec, evict.id)
                                    } else {
                                        rt::ped_of(evict.id)
                                    }
                                } else {
                                    None
                                };
                                let after_deleting = after_rec.is_none_or(|r| rt::is_entity_being_destroyed(r));
                                if let Some(live) =
                                    crate::shield::can_destroy_after_release(Some(rec), after_exists, after_rec, after_deleting)
                                {
                                    let outcome = rt::destroy_checked(live);
                                    if s0_veh {
                                        let o = match outcome {
                                            DestroyOutcome::Queued => O::DestroyQueued,
                                            DestroyOutcome::AlreadyPending => O::DestroyAlreadyPending,
                                            DestroyOutcome::NotDestroyable => O::DestroyNotDestroyable,
                                        };
                                        self.s0_note(evict.id, Some(live), 0, P::Evict, o, c.now);
                                    }
                                } else {
                                    if s0_veh {
                                        self.s0_note(evict.id, after_rec, 0, P::Evict, O::DropAfterRelease, c.now);
                                    }
                                    self.delete_ledger.record_stale_skip();
                                }
                            }
                        }
                    } else {
                        if s0_veh {
                            self.s0_note(evict.id, None, 0, P::Evict, O::DropNoRecord, c.now);
                        }
                        self.delete_ledger.record_stale_skip();
                    }
                }
            }
        }

        let base_tel = |pool_hits: u16| WorldTelemetry {
            script_veh_used: c.pools.script_veh_used,
            script_veh_cap: c.pools.effective_script_veh_cap(),
            pending_veh_used: c.pools.pending_veh_used,
            pending_veh_cap: c.pools.pending_veh_cap,
            pool_hits,
            ..WorldTelemetry::default()
        };

        let Some(remote) = c.remote_pop.filter(|_| c.open_world_on) else {
            self.owner_density_cap = None;
            if !self.mirror_peds.is_empty()
                || !self.mirror_vehs.is_empty()
                || !self.veh_preload_holds.is_empty()
                || self.cops_suppressed
                || self.pool.dormant_ped_count() > 0
                || self.pool.dormant_veh_count() > 0
                || self.has_owner_state()
            {
                unsafe { self.release_all(Some(c.me), c.in_mission, c.protected_peds, veh_damages) };
            }
            if c.story_probe_on {
                unsafe { self.maybe_probe_story_world(c) };
            } else {
                self.last_story_probe = StoryProbeWorldSummary::default();
            }
            let wrote = unsafe { self.maybe_scan_nearby_unbound_vehicles(c, out_local) };
            let mut tel = base_tel(self.pool.reuse_hits());
            tel.story_probe = self.last_story_probe;
            tel.verified_mission_obj = self.last_verified_mission_obj;
            return (wrote, tel);
        };

        let z = remote.zone;
        let solo = z.solo != 0 || z.profile == 0;
        let is_owner = z.is_owner != 0;
        self.last_zone = z;

        // 2. Solo or Cell Owner: clear any leftover mirrors not already adopted in place; under
        // Option A (`Full`), pre-warm approaching foreign vehicle models projected into Layer 2 IPC
        // without ever spawning physical foreign entities while Solo or Owner!
        if solo || is_owner {
            unsafe { self.restore_local_cops(Some(c.me)) };
            let profile = PopProfile::from_u8(z.profile).unwrap_or(PopProfile::Full);
            let is_full = profile.is_full();
            let (cap_vehs, cap_peds) = profile.caps();
            if is_full && !c.in_cutscene && z.veh_count > 0 {
                unsafe { self.step_foreign_vehicle_preloader(c, remote) };
            } else if !self.veh_preload_holds.is_empty() {
                unsafe { self.clear_veh_preloads() };
            }
            let foreign_prewarm_held = self.veh_preloader.held_count().min(usize::from(u16::MAX)) as u16;
            self.dense_metrics.set_prewarm_foreign_held(foreign_prewarm_held);
            self.headroom_gate.reset();
            if !self.mirror_peds.is_empty() || !self.mirror_vehs.is_empty() {
                let vehs: Vec<u16> = self.mirror_vehs.keys().copied().collect();
                for id in vehs {
                    if let Some(mv) = self.mirror_vehs.remove(&id) {
                        unsafe {
                            self.release_mirror_veh(
                                mv,
                                c.local_pos,
                                c.now,
                                dormant_veh_cap,
                                veh_damages,
                                crate::s0_census::RetirePath::Other,
                            );
                        };
                    }
                }
                let peds: Vec<u16> = self.mirror_peds.keys().copied().collect();
                for id in peds {
                    if let Some(mp) = self.mirror_peds.remove(&id) {
                        unsafe { self.release_mirror_ped(mp, c.local_pos, c.now) };
                    }
                }
            }
            if solo {
                self.owner_density_cap = None;
                if c.story_probe_on {
                    unsafe { self.maybe_probe_story_world(c) };
                } else {
                    self.last_story_probe = StoryProbeWorldSummary::default();
                }
                if is_full && z.profile != 0 && is_owner && c.server_connected {
                    // Under `PopProfile::Full`, keep scanning the native loaded world at a light
                    // 4 Hz cadence with ZERO density throttling or ambient sweeping so the server's
                    // global active directory stays warm for convergence. Crucially, Solo reports
                    // `peds_live = 0, vehs_live = 0` so local native presence is NEVER confused with
                    // remotely synced presence!
                    let wrote = if c.now - self.last_scan_ms >= SOLO_FULL_WARM_SCAN_MS {
                        self.last_scan_ms = c.now;
                        crash::push(c.now as u32, phase::WORLD_POP_SCAN, u64::from(z.profile), 1);
                        let _ = unsafe { self.scan_owner_world(c, true, cap_vehs, cap_peds, z.pop_epoch, out_local) };
                        true
                    } else {
                        false
                    };
                    let local_peds = if wrote { out_local.ped_count } else { self.owner_id_to_ped.len().min(usize::from(u16::MAX)) as u16 };
                    let local_vehs = if wrote { out_local.veh_count } else { self.owner_id_to_veh.len().min(usize::from(u16::MAX)) as u16 };
                    let mut tel = base_tel(self.pool.reuse_hits());
                    tel.peds_live = 0;
                    tel.vehs_live = 0;
                    tel.presence = PopPresenceBreakdown::for_role(
                        ZoneRoleMode::Solo,
                        local_peds,
                        local_vehs,
                        0,
                        0,
                        0,
                        0,
                        z.ped_count,
                        z.veh_count,
                        foreign_prewarm_held,
                    );
                    tel.story_probe = self.last_story_probe;
                    tel.verified_mission_obj = self.last_verified_mission_obj;
                    return (wrote, tel);
                }
                if self.has_owner_state() {
                    self.clear_owner_state();
                }
                let wrote = unsafe { self.maybe_scan_nearby_unbound_vehicles(c, out_local) };
                let mut tel = base_tel(self.pool.reuse_hits());
                tel.presence = PopPresenceBreakdown::for_role(
                    ZoneRoleMode::Solo,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    z.ped_count,
                    z.veh_count,
                    foreign_prewarm_held,
                );
                tel.story_probe = self.last_story_probe;
                tel.verified_mission_obj = self.last_verified_mission_obj;
                return (wrote, tel);
            }
            let mut owner_funnel: Option<FullPopFunnel> = None;
            let wrote = if is_owner && c.now - self.last_scan_ms >= SCAN_EVERY_MS {
                self.last_scan_ms = c.now;
                crash::push(c.now as u32, phase::WORLD_POP_SCAN, u64::from(z.profile), 0);
                owner_funnel = Some(unsafe { self.scan_owner_world(c, is_full, cap_vehs, cap_peds, z.pop_epoch, out_local) });
                true
            } else {
                false
            };
            if is_full {
                // Under `Full`, NEVER artificially throttle the Owner's world density for a profile cap;
                // only engage real-pool pressure scaling at >= 65% pool occupancy.
                self.owner_density_cap = owner_full_pressure_density(c.pools.health.veh_pool_pct, c.pools.health.ped_pool_pct);
            } else {
                let foot_quota = reserved_foot_ped_quota(cap_peds);
                self.owner_density_cap = Some((
                    owner_density_multiplier(self.owner_published_vehs.len(), cap_vehs),
                    owner_ped_density_with_pressure(self.owner_published_foot_peds, foot_quota, c.health.ped_pool_pct),
                ));
            }
            unsafe { self.hold_zero_density() };
            if should_run_owner_surplus_sweep(is_full, c.in_cutscene) && owner_surplus_sweep_due(self.owner_surplus_ms, c.now) {
                self.owner_surplus_ms = c.now;
                unsafe { self.sweep_owner_surplus(c) };
            }
            let peds_live = if wrote { out_local.ped_count } else { self.owner_id_to_ped.len().min(usize::from(u16::MAX)) as u16 };
            let vehs_live = if wrote { out_local.veh_count } else { self.owner_id_to_veh.len().min(usize::from(u16::MAX)) as u16 };
            if let Some(funnel) = owner_funnel
                && (self.last_status_log_ms == 0.0 || c.now - self.last_status_log_ms >= STATUS_LOG_EVERY_MS)
            {
                self.last_status_log_ms = c.now;
                if is_full {
                    log!(
                        "{} foreign_prewarm(ipc={}p/{}v held={})",
                        funnel.format_summary("owner-local"),
                        z.ped_count,
                        z.veh_count,
                        foreign_prewarm_held
                    );
                } else {
                    let moving_vehs = out_local.vehs[..usize::from(out_local.veh_count).min(MAX_POP_VEHS)]
                        .iter()
                        .filter(|v| v.active != 0 && v.vel[0].hypot(v.vel[1]) >= MOVING_TRAFFIC_SPEED_MPS)
                        .count();
                    log!(
                        "phase4 (owner): sharing {}/{cap_vehs} vehicles ({moving_vehs} moving), {}/{cap_peds} peds ({} on foot) in shared cell (profile {})",
                        out_local.veh_count,
                        out_local.ped_count,
                        self.owner_published_foot_peds,
                        z.profile
                    );
                }
            }
            let mut tel = base_tel(self.pool.reuse_hits());
            tel.peds_live = peds_live;
            tel.vehs_live = vehs_live;
            tel.peds_pending = 0;
            tel.vehs_pending = 0;
            tel.presence = PopPresenceBreakdown::for_role(
                ZoneRoleMode::Owner,
                peds_live,
                vehs_live,
                0,
                0,
                0,
                0,
                z.ped_count,
                z.veh_count,
                foreign_prewarm_held,
            );
            tel.story_probe = if c.story_probe_on { self.last_story_probe } else { StoryProbeWorldSummary::default() };
            tel.verified_mission_obj = if c.in_mission { self.last_verified_mission_obj } else { None };
            return (wrote, tel);
        }

        // 3. Non-Owner inside an active shared cell: full-census registration + physically bounded materialization!
        self.owner_density_cap = None;
        if !in_adopt_grace && self.has_owner_state() {
            self.clear_owner_state();
        }
        let is_full = PopProfile::from_u8(z.profile).is_none_or(PopProfile::is_full);
        crash::push(c.now as u32, phase::WORLD_POP_MIRROR, u64::from(z.ped_count), u64::from(z.veh_count));
        // (Ambient densities are already held at 0.0 from frame 0 by the hard suppression.)

        let police_live = self
            .mirror_peds
            .values()
            .filter(|p| matches!(p.stage, MirrorPedStage::Here { .. }) && p.kind == PopPedKind::Police as u8)
            .count()
            + self
                .mirror_vehs
                .values()
                .filter(|v| matches!(v.stage, MirrorVehStage::Here { .. }) && v.kind == PopVehKind::Police as u8)
                .count();
        let suppress_cops = should_suppress_local_cops(c.open_world_on, c.police_ai_on, solo, is_owner, police_live);
        unsafe { self.sync_cop_suppression(c.me, suppress_cops, c.wanted_level, c.now) };

        // Step mirrored vehicles FIRST so linked drivers/passengers find their vehicle immediately!
        self.tick_veh_warps = 0;
        self.tick_col_holds = 0;
        self.tick_col_timeouts = 0;
        self.tick_visual_applies = 0;
        // Note: on Mirror, leave `excl_census_overflow_* = 0` in `out_local.telemetry` so we
        // never feedback-latch a transient overflow via `coop-client`'s `.max()` merge!
        let mut mirror_funnel = FullPopFunnel {
            snapshot_seq: self.scan_seq,
            pop_epoch: z.pop_epoch,
            recycle_hits_total: u32::from(self.pool.reuse_hits()),
            despawn_promoted_total: self.despawn_promoted_total,
            create_failures_total: self.create_failures_total,
            ..FullPopFunnel::default()
        };
        mirror_funnel.stamp_pools(c.pools);
        unsafe {
            self.step_mirror_vehicles(c, is_full, dormant_veh_cap, remote, &mut mirror_funnel, col_req, veh_damages);
            self.step_mirror_peds(c, is_full, remote, &mut mirror_funnel);
        }
        mirror_funnel.create_failures_total = self.create_failures_total;
        mirror_funnel.recycle_hits_total = u32::from(self.pool.reuse_hits());

        let mut wrote = unsafe { self.maybe_scan_nearby_unbound_vehicles(c, out_local) };
        if !wrote && (self.last_mirror_tel_ms == 0.0 || c.now - self.last_mirror_tel_ms >= MIRROR_TEL_PUBLISH_MS) {
            self.reset_local_pop_prefix(out_local);
            wrote = true;
        }
        if wrote {
            self.last_mirror_tel_ms = c.now;
            self.scan_seq = self.scan_seq.wrapping_add(1).max(1);
            mirror_funnel.snapshot_seq = self.scan_seq;
            out_local.pop_epoch = z.pop_epoch;
            out_local.scan_seq = self.scan_seq;
            out_local.telemetry = mirror_funnel.to_ipc();
        }

        let peds_live = mirror_funnel.peds_materialized;
        let vehs_live = mirror_funnel.vehs_materialized;
        let animals_synced_live = self
            .mirror_peds
            .values()
            .filter(|p| matches!(p.stage, MirrorPedStage::Here { .. }) && !p.is_human)
            .count()
            .min(usize::from(u16::MAX)) as u16;
        self.dense_metrics.set_animals_synced_live(animals_synced_live);
        self.dense_metrics.set_prewarm_foreign_held(0);
        if self.last_status_log_ms == 0.0 || c.now - self.last_status_log_ms >= STATUS_LOG_EVERY_MS {
            self.last_status_log_ms = c.now;
            if is_full {
                log!("{}", mirror_funnel.format_summary("mirror"));
                log!(
                    "{}",
                    self.dense_metrics.format_summary(
                        self.veh_preloader.requests_total(),
                        self.veh_preloader.held_count(),
                        self.pool.pending_veh_evictions(),
                    )
                );
            } else {
                let loading_vehs = self.mirror_vehs.len().saturating_sub(usize::from(vehs_live));
                log!(
                    "phase4 (mirror): {vehs_live}/{} vehicles here ({loading_vehs} loading), {peds_live}/{} peds here (animals {animals_synced_live}, pool hits {})",
                    mirror_funnel.vehs_registered,
                    mirror_funnel.peds_registered,
                    self.pool.reuse_hits()
                );
            }
        }
        let mut tel = base_tel(self.pool.reuse_hits());
        tel.peds_live = peds_live;
        tel.vehs_live = vehs_live;
        tel.peds_pending = mirror_funnel.peds_pending();
        tel.vehs_pending = mirror_funnel.vehs_pending();
        tel.presence = PopPresenceBreakdown::for_role(
            ZoneRoleMode::Mirror,
            0,
            0,
            peds_live,
            vehs_live,
            animals_synced_live,
            self.dense_metrics.animals_preserved_last_pass,
            mirror_funnel.peds_registered,
            mirror_funnel.vehs_registered,
            0,
        );
        tel.mirror_veh_warps = std::mem::take(&mut self.tick_veh_warps);
        tel.mirror_col_holds = std::mem::take(&mut self.tick_col_holds);
        tel.mirror_col_timeouts = std::mem::take(&mut self.tick_col_timeouts);
        tel.mirror_visual_applies = std::mem::take(&mut self.tick_visual_applies);
        (wrote, tel)
    }

    // ---- 4 Hz Local Nearby Unbound Street Vehicle Scanner (Solo / Non-Owner / Bot Visibility) ----

    unsafe fn maybe_scan_nearby_unbound_vehicles(&mut self, c: &WorldCtx, out: &mut LocalPopSnapshot) -> bool {
        if c.in_cutscene {
            return false;
        }
        if self.last_nearby_veh_scan_ms != 0.0 && c.now - self.last_nearby_veh_scan_ms < NEARBY_UNBOUND_VEH_SCAN_MS {
            return false;
        }
        let anchors = unsafe { anchor_positions(c) };
        if anchors.is_empty() {
            return false;
        }
        self.last_nearby_veh_scan_ms = c.now;
        unsafe { self.scan_nearby_unbound_vehicles(c, &anchors, out) };
        true
    }

    unsafe fn scan_nearby_unbound_vehicles(&mut self, c: &WorldCtx, anchors: &[Vec3], out: &mut LocalPopSnapshot) {
        self.reset_local_pop_prefix(out);
        let mut veh_cands: Vec<(u8, f32, PopVehSlot)> = Vec::with_capacity(24);
        let mut seen_vehs: Vec<Entity> = Vec::new();
        unsafe {
            rt::each_vehicle(|rec| {
                if let Some(fast_pos) = rt::entity_pos(rec)
                    && min_anchor_distance(fast_pos, anchors).is_some_and(|d| d > NEARBY_UNBOUND_VEH_RANGE_M + 4.0)
                {
                    return;
                }
                let Some(id) = rt::script_id(rec) else { return };
                if c.protected_vehs.contains(&id) || self.pool.is_dormant(id) || !exists(id) {
                    return;
                }
                let Some(pos) = coords(id) else { return };
                let Some(d) = min_anchor_distance(pos, anchors) else { return };
                if d > NEARBY_UNBOUND_VEH_RANGE_M {
                    return;
                }
                let Some(model) = rt::model_key(rec) else { return };
                let siren = asks(Native::IsVehicleSirenOn, id);
                let mirror_kind = self.mirror_vehs.values().find_map(|mv| match mv.stage {
                    MirrorVehStage::Here { id: mid, .. } if mid == id => Some(mv.kind),
                    _ => None,
                });
                // As `scan_owner_world`: a street vehicle is only mission-locked during a story
                // mission with the wingman mode on. In free roam many ambient, parked and
                // script-touched cars carry the mission-entity bit; they stay adoptable.
                let is_mission = match mirror_kind {
                    Some(mk) => mk == PopVehKind::MissionLocked as u8,
                    None => c.in_mission && c.mission_wingman_on && asks(Native::IsEntityAMissionEntity, id),
                };
                let driver = call(Native::GetPedInVehicleSeat, Args::new().entity(id).int(i32::from(DRIVER_SEAT))).and_then(entity_of);
                // Driven by the local player or a teammate's stand-in: never offered for adoption.
                if driver.is_some_and(|d| c.protected_peds.contains(&d)) {
                    return;
                }
                let has_driver = driver.is_some();
                let (kind, prio) = if is_mission {
                    (PopVehKind::MissionLocked, 2u8)
                } else if siren {
                    (PopVehKind::Police, 1u8)
                } else {
                    (PopVehKind::Ambient, 0u8)
                };

                let Some(vk) = rt::vehicle_type_of_record(rec).and_then(VehicleKind::from_vehicle_type) else {
                    // Never assume an unknown vehicle type (e.g. trailer/rail) is a drivable shared car.
                    return;
                };
                if rt::vehicle_control_comp(rec) != VehicleControlComp::Present {
                    return;
                }
                let net_id = if let Some(&nid) = self.unbound_veh_ids.get(&id) {
                    nid
                } else {
                    let nid = self.alloc_unbound_id();
                    self.unbound_veh_ids.insert(id, nid);
                    nid
                };
                seen_vehs.push(id);

                let vel = world_velocity_of(id).unwrap_or([0.0; 3]);
                let speed_xy = vel[0].hypot(vel[1]);
                let rot = call(Native::GetEntityRotation, Args::new().entity(id).int(2)).map_or([0.0; 3], vector_of);
                let (steer_f, throttle_f, brake_f) = rt::vehicle_controls(rec);
                let in_burnout = has_driver && vk.on_wheels() && asks(Native::IsVehicleInBurnout, id);
                let poll_indicators = should_poll_ambient_indicators(has_driver, speed_xy, siren, d);
                let flags = street_vehicle_flags(has_driver, siren, brake_f, speed_xy, is_mission)
                    | vflag::pack_throttle(throttle_f)
                    | super::vehicles::read_vehicle_visual_flags_gated(
                        id,
                        driver,
                        vk.on_wheels(),
                        in_burnout,
                        poll_indicators,
                    );
                let pop_type = population_type(id).min(255) as u8;
                veh_cands.push((
                    prio,
                    d,
                    PopVehSlot {
                        active: 1,
                        kind: kind as u8,
                        veh_kind: vk as u8,
                        steer_i8: vehicle::quantize_steer(steer_f),
                        net_id,
                        entity_gen: 1,
                        flags,
                        priority_tier: slot_priority_tier_veh(d, speed_xy, kind, flags),
                        pop_type,
                        look_hash: 0,
                        model_hash: model,
                        pos,
                        vel,
                        rot,
                        age_ms: 0,
                    },
                ));
            });
        }
        veh_cands.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        for (slot, (_, _, v)) in out.vehs.iter_mut().zip(veh_cands.into_iter().take(MAX_POP_VEHS)) {
            *slot = v;
            out.veh_count += 1;
        }
        self.last_local_veh_count = usize::from(out.veh_count);
        self.unbound_veh_ids.retain(|id, _| seen_vehs.contains(id));
    }

    /// Retires surplus random ambient vehicles and peds (`1..=5` only) on the Cell Owner
    /// that exceed the active `PopProfile` sync budget (farthest-first, never closer than
    /// [`OWNER_SURPLUS_MIN_DIST_M`] to any player) so Owner and Mirror see the exact same
    /// 1:1 set of cars and NPCs.
    unsafe fn sweep_owner_surplus(&mut self, c: &WorldCtx) {
        let anchors = unsafe { anchor_positions(c) };
        if anchors.is_empty() {
            return;
        }
        let protected_ped = |p: Entity| {
            p == c.me || c.protected_peds.contains(&p) || self.owner_published_peds.contains(&p)
        };
        let mut budget = OWNER_SURPLUS_MAX_PER_PASS;
        unsafe {
            // 1. Surplus ambient vehicles (farthest-first, outside 15 m player safe zone).
            let mut veh_cands: Vec<(f32, usize, Entity)> = Vec::new();
            rt::each_vehicle(|rec| {
                if let Some(fast_pos) = rt::entity_pos(rec)
                    && min_anchor_distance(fast_pos, &anchors).is_some_and(|d| d > OWNER_SCAN_RANGE_M + 4.0)
                {
                    return;
                }
                let Some(id) = rt::script_id(rec) else { return };
                if self.owner_published_vehs.contains(&id)
                    || self.hands_off.contains(&id)
                    || self.last_local_veh == Some(id)
                    || self.pool.is_dormant(id)
                    || !exists(id)
                {
                    return;
                }
                let Some(pos) = coords(id) else { return };
                let Some(d) = min_anchor_distance(pos, &anchors) else { return };
                if d < OWNER_SURPLUS_MIN_DIST_M || d > OWNER_SCAN_RANGE_M {
                    return;
                }
                let model = rt::model_key(rec);
                if c.pending_vehicle_asks
                    .iter()
                    .any(|(m, at)| Some(*m) == model && far(pos, *at) < AMBIENT_SWEEP_ASK_GUARD_M)
                {
                    return;
                }
                veh_cands.push((d, rec, id));
            });
            veh_cands.sort_by(|a, b| b.0.total_cmp(&a.0));
            for (_, rec, id) in veh_cands {
                if budget == 0 {
                    break;
                }
                if !exists(id)
                    || !is_ambient_population(population_type(id))
                    || asks(Native::IsEntityAMissionEntity, id)
                    || rt::destroy_readiness(rec) != DestroyReadiness::Ready
                {
                    continue;
                }
                let max = call(Native::GetVehicleMaxNumberOfPassengers, Args::new().entity(id))
                    .map_or(SWEEP_MAX_SEATS, |r| r[0] as i32)
                    .clamp(0, SWEEP_MAX_SEATS);
                let mut occupants: Vec<(Entity, usize)> = Vec::new();
                let mut keep = false;
                for seat in i32::from(DRIVER_SEAT)..max {
                    let Some(occ) = call(Native::GetPedInVehicleSeat, Args::new().entity(id).int(seat)).and_then(entity_of) else {
                        continue;
                    };
                    if protected_ped(occ)
                        || asks(Native::IsPedAPlayer, occ)
                        || !is_ambient_population(population_type(occ))
                        || asks(Native::IsEntityAMissionEntity, occ)
                    {
                        keep = true;
                        break;
                    }
                    let Some(prec) = rt::ped_of(occ) else {
                        keep = true;
                        break;
                    };
                    if rt::destroy_readiness(prec) != DestroyReadiness::Ready {
                        keep = true;
                        break;
                    }
                    if !occupants.iter().any(|&(e, _)| e == occ) {
                        occupants.push((occ, prec));
                    }
                }
                if keep || occupants.len() + 1 > budget {
                    continue;
                }
                for (occ, prec) in occupants {
                    let occ_key = rt::entity_number(prec).map(|n| (prec, n));
                    if !self.delete_ledger.try_claim(occ_key, Some(occ), c.now) {
                        continue;
                    }
                    if rt::destroy_checked(prec) == DestroyOutcome::Queued {
                        budget -= 1;
                    }
                }
                let veh_key = rt::entity_number(rec).map(|n| (rec, n));
                if !self.delete_ledger.try_claim(veh_key, Some(id), c.now) {
                    continue;
                }
                if rt::destroy_checked(rec) == DestroyOutcome::Queued {
                    budget -= 1;
                }
            }
            // Note: never sweep on-foot sidewalk pedestrians on Owner so sidewalks stay lively
            // and never turn into an empty street when vehicle drivers fill earlier ped slots.
        }
    }

    /// Strictly read-only Stage 0 mission-entity scan used ONLY when `LARP_COOP_STORY_PROBE=1`
    /// during solo/offline play (when `scan_owner_world` is inactive). Uses only already-verified
    /// natives, rate-limited to `500 ms`, with zero gameplay mutations.
    unsafe fn maybe_probe_story_world(&mut self, c: &WorldCtx) {
        if !c.story_probe_on || !c.in_mission {
            self.last_story_probe = StoryProbeWorldSummary::default();
            if !c.in_mission {
                self.last_verified_mission_obj = None;
            }
            return;
        }
        if c.now - self.last_story_probe_ms < 500.0 {
            return;
        }
        self.last_story_probe_ms = c.now;
        let Some(me_pos) = c.local_pos else {
            self.last_story_probe = StoryProbeWorldSummary::default();
            self.last_verified_mission_obj = None;
            return;
        };
        let mut probe = StoryProbeWorldSummary::default();
        let mut obj_cands: Vec<MissionObjectiveCandidate> = Vec::with_capacity(8);
        unsafe {
            rt::each_vehicle(|rec| {
                let Some(id) = rt::script_id(rec) else { return };
                if c.protected_vehs.contains(&id) || self.pool.is_dormant(id) || !exists(id) {
                    return;
                }
                let Some(pos) = coords(id) else { return };
                if far(pos, me_pos) > OWNER_SCAN_RANGE_M {
                    return;
                }
                if asks(Native::IsEntityAMissionEntity, id) {
                    probe.mission_vehs = probe.mission_vehs.saturating_add(1);
                    if let Some(bpos) = read_entity_blip_pos(id, pos) {
                        probe.blipped_mission_vehs = probe.blipped_mission_vehs.saturating_add(1);
                        if obj_cands.len() < 16 {
                            obj_cands.push(MissionObjectiveCandidate {
                                kind: MissionObjectiveKind::MissionVehicle,
                                pos: bpos,
                            });
                        }
                    }
                }
            });
            let host_rel_group = call(Native::GetPedRelationshipGroupHash, Args::new().entity(c.me))
                .map(|r| r[0] as u32)
                .filter(|h| *h != 0);
            rt::each_ped(|rec| {
                let Some(id) = rt::script_id(rec) else { return };
                if c.protected_peds.contains(&id)
                    || self.pool.is_dormant(id)
                    || !exists(id)
                    || !asks(Native::IsPedHuman, id)
                    || asks(Native::IsPedAPlayer, id)
                {
                    return;
                }
                let Some(pos) = coords(id) else { return };
                if far(pos, me_pos) > OWNER_SCAN_RANGE_M {
                    return;
                }
                if !asks(Native::IsEntityAMissionEntity, id) {
                    return;
                }
                let in_combat_any = call(Native::IsPedInCombat, Args::new().entity(id).entity([0, 0]))
                    .is_some_and(|r| r[0] as u8 != 0);
                let rel_group = call(Native::GetPedRelationshipGroupHash, Args::new().entity(id)).map_or(0, |r| r[0] as u32);
                let blip_pos = read_entity_blip_pos(id, pos);
                let has_blip = blip_pos.is_some();
                let (sig, raw_p2h, raw_h2p) =
                    read_mission_ped_signals(id, c.me, host_rel_group, rel_group, in_combat_any, has_blip);
                let cls = classify_mission_ped(sig);
                if let Some(bpos) = blip_pos
                    && obj_cands.len() < 16
                {
                    let kind = if cls.kind == PopPedKind::MissionHostile {
                        MissionObjectiveKind::MissionHostilePed
                    } else {
                        MissionObjectiveKind::MissionAllyPed
                    };
                    obj_cands.push(MissionObjectiveCandidate { kind, pos: bpos });
                }
                record_story_probe_ped(&mut probe, sig, raw_p2h, raw_h2p, cls);
            });
        }
        let verified_obj = select_verified_mission_objective(None, c.local_pos, &obj_cands);
        probe.verified_obj_active = verified_obj.is_some();
        self.last_verified_mission_obj = verified_obj;
        self.last_story_probe = probe;
    }

    // ---- Owner-side fast pool scanner with sticky net_id hysteresis, Full 640p/768v census & funnel accounting ----

    unsafe fn scan_owner_world(
        &mut self,
        c: &WorldCtx,
        is_full: bool,
        max_vehs: usize,
        max_peds: usize,
        pop_epoch: u32,
        out: &mut LocalPopSnapshot,
    ) -> FullPopFunnel {
        self.reset_local_pop_prefix(out);
        self.owner_promoted_vehs.retain(|_, at| c.now - *at < OWNER_PROMOTED_SUPPRESS_MS);
        self.scan_seq = self.scan_seq.wrapping_add(1).max(1);
        let mut funnel = FullPopFunnel {
            snapshot_seq: self.scan_seq,
            pop_epoch,
            recycle_hits_total: u32::from(self.pool.reuse_hits()),
            despawn_explicit_total: self.despawn_explicit_total,
            despawn_scope_total: self.despawn_scope_total,
            despawn_promoted_total: self.despawn_promoted_total,
            create_failures_total: self.create_failures_total,
            ..FullPopFunnel::default()
        };
        funnel.stamp_pools(c.pools);
        let mut story_probe = StoryProbeWorldSummary::default();
        let mut mission_obj_cands: Vec<MissionObjectiveCandidate> = Vec::with_capacity(8);
        let anchors = unsafe { anchor_positions(c) };
        if anchors.is_empty() {
            self.last_story_probe = story_probe;
            self.last_verified_mission_obj = None;
            out.pop_epoch = pop_epoch;
            out.scan_seq = self.scan_seq;
            out.telemetry = funnel.to_ipc();
            return funnel;
        }
        let (scan_range_m, exit_range_m, sticky_bonus_m) = owner_scan_radii(is_full);
        let lead_anchors = if is_full { unsafe { forward_lead_anchors(c) } } else { Vec::new() };
        let fast_veh_cull_m = if is_full {
            f32::INFINITY
        } else {
            exit_range_m + 4.0
        };
        let veh_limit = max_vehs.min(MAX_POP_VEHS);
        let ped_limit = max_peds.min(MAX_POP_PEDS);

        // 1. Scan VEHICLE_POOL without allocating IDs up front (eliminates net_id churn).
        //    Under `PopProfile::Full`, ZERO radial cutoff is applied: 100% of active eligible
        //    vehicles loaded by the engine (even > 400 m) enter the shared identity census.
        let mut veh_cands: Vec<(u8, f32, PopVehSlot, Entity, usize)> = Vec::with_capacity(if is_full { 128 } else { 32 });
        let mut veh_entity_to_id: HashMap<Entity, u16> = HashMap::new();
        let cop_hash = combat::joaat("COP");
        unsafe {
            rt::each_vehicle(|rec| {
                funnel.vehs_detected = funnel.vehs_detected.saturating_add(1);
                if !is_full
                    && let Some(fast_pos) = rt::entity_pos(rec)
                    && min_anchor_distance(fast_pos, &anchors).is_some_and(|d| d > fast_veh_cull_m)
                {
                    funnel.excl_out_of_scope = funnel.excl_out_of_scope.saturating_add(1);
                    return;
                }
                let Some(id) = rt::script_id(rec) else {
                    funnel.excl_non_human_or_invalid = funnel.excl_non_human_or_invalid.saturating_add(1);
                    return;
                };
                if c.protected_vehs.contains(&id) || self.owner_promoted_vehs.contains_key(&id) {
                    funnel.excl_shared_veh_dedup = funnel.excl_shared_veh_dedup.saturating_add(1);
                    return;
                }
                if self.pool.is_dormant(id) {
                    funnel.excl_dormant_pool = funnel.excl_dormant_pool.saturating_add(1);
                    return;
                }
                if !exists(id) {
                    funnel.excl_non_human_or_invalid = funnel.excl_non_human_or_invalid.saturating_add(1);
                    return;
                }
                let Some(pos) = coords(id) else {
                    funnel.excl_non_human_or_invalid = funnel.excl_non_human_or_invalid.saturating_add(1);
                    return;
                };
                let Some(d_real) = min_anchor_distance(pos, &anchors) else {
                    funnel.excl_out_of_scope = funnel.excl_out_of_scope.saturating_add(1);
                    return;
                };
                let incumbent = self.owner_veh_ids.contains_key(&id);
                if !is_full {
                    let max_d = if incumbent { exit_range_m } else { scan_range_m };
                    if d_real > max_d {
                        funnel.excl_out_of_scope = funnel.excl_out_of_scope.saturating_add(1);
                        return;
                    }
                }
                let Some(model) = rt::model_key(rec) else {
                    funnel.excl_non_human_or_invalid = funnel.excl_non_human_or_invalid.saturating_add(1);
                    return;
                };
                let Some(vk) = rt::vehicle_type_of_record(rec).and_then(VehicleKind::from_vehicle_type) else {
                    // Never assume an unknown vehicle type (e.g. trailer/rail) is a wheeled car.
                    funnel.excl_non_human_or_invalid = funnel.excl_non_human_or_invalid.saturating_add(1);
                    return;
                };
                if rt::vehicle_control_comp(rec) == VehicleControlComp::Absent {
                    funnel.excl_non_human_or_invalid = funnel.excl_non_human_or_invalid.saturating_add(1);
                    return;
                }
                let siren = asks(Native::IsVehicleSirenOn, id);
                let is_mission = asks(Native::IsEntityAMissionEntity, id);
                if c.in_mission && is_mission {
                    let blip_pos = read_entity_blip_pos(id, pos);
                    if let Some(bpos) = blip_pos
                        && mission_obj_cands.len() < 16
                    {
                        mission_obj_cands.push(MissionObjectiveCandidate {
                            kind: MissionObjectiveKind::MissionVehicle,
                            pos: bpos,
                        });
                    }
                    if c.story_probe_on {
                        story_probe.mission_vehs = story_probe.mission_vehs.saturating_add(1);
                        if blip_pos.is_some() {
                            story_probe.blipped_mission_vehs = story_probe.blipped_mission_vehs.saturating_add(1);
                        }
                    }
                }
                let driver = call(Native::GetPedInVehicleSeat, Args::new().entity(id).int(i32::from(DRIVER_SEAT))).and_then(entity_of);
                let has_driver = driver.is_some();
                let driver_rel = driver
                    .and_then(|drv| call(Native::GetPedRelationshipGroupHash, Args::new().entity(drv)))
                    .map_or(0, |r| r[0] as u32);
                let mut occupant_is_cop = driver.is_some_and(|drv| asks(Native::IsPedLawEnforcement, drv))
                    || (driver_rel != 0 && (driver_rel == cop_hash || self.cop_rel_group == Some(driver_rel)));
                if !occupant_is_cop && c.police_ai_on {
                    for seat in 0..=2i32 {
                        let Some(occ) = call(Native::GetPedInVehicleSeat, Args::new().entity(id).int(seat)).and_then(entity_of) else {
                            continue;
                        };
                        let occ_rel = call(Native::GetPedRelationshipGroupHash, Args::new().entity(occ)).map_or(0, |r| r[0] as u32);
                        if asks(Native::IsPedLawEnforcement, occ)
                            || (occ_rel != 0 && (occ_rel == cop_hash || self.cop_rel_group == Some(occ_rel)))
                        {
                            occupant_is_cop = true;
                            break;
                        }
                    }
                }
                let known_police = siren || occupant_is_cop || self.owner_police_vehs.contains(&id);
                if siren || occupant_is_cop {
                    self.owner_police_vehs.insert(id);
                }
                let vel = world_velocity_of(id).unwrap_or([0.0; 3]);
                let speed_xy = vel[0].hypot(vel[1]);
                let is_moving_or_critical = has_driver
                    || speed_xy >= MOVING_TRAFFIC_SPEED_MPS
                    || (known_police && c.police_ai_on)
                    || (is_mission && c.mission_wingman_on && c.in_mission);
                let Some(d) = owner_vehicle_within_scope(
                    pos,
                    &anchors,
                    &lead_anchors,
                    is_moving_or_critical,
                    incumbent,
                    scan_range_m,
                    exit_range_m,
                    is_full,
                ) else {
                    funnel.excl_out_of_scope = funnel.excl_out_of_scope.saturating_add(1);
                    return;
                };
                let (kind, prio) = if is_mission && c.mission_wingman_on && c.in_mission {
                    (PopVehKind::MissionLocked, 0u8)
                } else if known_police && c.police_ai_on {
                    (PopVehKind::Police, 1u8)
                } else if has_driver || speed_xy >= MOVING_TRAFFIC_SPEED_MPS {
                    (PopVehKind::Ambient, 2u8)
                } else {
                    (PopVehKind::Ambient, 3u8)
                };
                if siren && self.cop_rel_group.is_none() && driver_rel != 0 {
                    self.cop_rel_group = Some(driver_rel);
                }

                funnel.vehs_eligible = funnel.vehs_eligible.saturating_add(1);
                if kind == PopVehKind::Police {
                    funnel.police_detected = funnel.police_detected.saturating_add(1);
                } else if kind == PopVehKind::MissionLocked {
                    funnel.mission_detected = funnel.mission_detected.saturating_add(1);
                }

                let rot = call(Native::GetEntityRotation, Args::new().entity(id).int(2)).map_or([0.0; 3], vector_of);
                let (steer_f, throttle_f, brake_f) = rt::vehicle_controls(rec);
                let in_burnout = has_driver && vk.on_wheels() && asks(Native::IsVehicleInBurnout, id);
                let poll_indicators = should_poll_ambient_indicators(has_driver, speed_xy, known_police, d);
                let flags = street_vehicle_flags(has_driver, siren, brake_f, speed_xy, is_mission)
                    | vflag::pack_throttle(throttle_f)
                    | super::vehicles::read_vehicle_visual_flags_gated(
                        id,
                        driver,
                        vk.on_wheels(),
                        in_burnout,
                        poll_indicators,
                    );
                let pop_type = population_type(id).min(255) as u8;
                let eff_d = (d - if incumbent { sticky_bonus_m } else { 0.0 }).max(0.0);
                veh_cands.push((
                    prio,
                    eff_d,
                    PopVehSlot {
                        active: 1,
                        kind: kind as u8,
                        veh_kind: vk as u8,
                        steer_i8: vehicle::quantize_steer(steer_f),
                        net_id: 0,
                        entity_gen: 0,
                        flags,
                        priority_tier: slot_priority_tier_veh(d, speed_xy, kind, flags),
                        pop_type,
                        look_hash: 0,
                        model_hash: model,
                        pos,
                        vel,
                        rot,
                        age_ms: 0,
                    },
                    id,
                    rec,
                ));
            });
        }
        let (veh_admitted, veh_excess) = partition_census_admission(&mut veh_cands, veh_limit, |x| (x.0, x.1, x.3[0] as u32));
        if is_full {
            funnel.excl_census_overflow_vehs = veh_excess;
        } else {
            funnel.excl_legacy_profile_cap = funnel.excl_legacy_profile_cap.saturating_add(veh_excess);
        }
        self.owner_published_vehs.clear();
        for (slot, (_, _, mut v, id, rec)) in out.vehs.iter_mut().zip(veh_cands.into_iter().take(veh_admitted)) {
            let (net_id, entity_gen) = if let Some(&nid) = self.owner_veh_ids.get(&id) {
                self.owner_id_to_veh_rec.insert(nid, rec);
                let egen = *self.owner_veh_gen.entry(nid).or_insert(1);
                (nid, egen)
            } else {
                let nid = self.alloc_local_id();
                let egen = self.alloc_gen();
                self.owner_veh_ids.insert(id, nid);
                self.owner_id_to_veh.insert(nid, id);
                self.owner_id_to_veh_rec.insert(nid, rec);
                self.owner_veh_gen.insert(nid, egen);
                (nid, egen)
            };
            v.net_id = net_id;
            v.entity_gen = entity_gen;
            if v.kind == PopVehKind::Police as u8 {
                funnel.police_synced = funnel.police_synced.saturating_add(1);
            } else if v.kind == PopVehKind::MissionLocked as u8 {
                funnel.mission_synced = funnel.mission_synced.saturating_add(1);
            }
            *slot = v;
            out.veh_count += 1;
            self.owner_published_vehs.push(id);
            veh_entity_to_id.insert(id, net_id);
        }
        funnel.vehs_registered = out.veh_count;
        funnel.vehs_materialized = out.veh_count;
        let mut despawns_sent = 0usize;
        self.owner_veh_ids.retain(|id, nid| {
            let keep = self.owner_published_vehs.contains(id);
            if !keep {
                self.owner_id_to_veh.remove(nid);
                self.owner_id_to_veh_rec.remove(nid);
                self.owner_veh_gen.remove(nid);
                self.owner_police_vehs.remove(id);
                let reason = if unsafe { exists(*id) } {
                    self.despawn_scope_total = self.despawn_scope_total.saturating_add(1);
                    pop_despawn_reason::SCOPE_EXIT
                } else {
                    self.despawn_explicit_total = self.despawn_explicit_total.saturating_add(1);
                    pop_despawn_reason::EXPLICIT_OWNER
                };
                if despawns_sent < MAX_OWNER_DESPAWN_EVENTS_PER_SCAN {
                    push_game_event(IpcEvent::pop_despawn_with_reason(true, *nid, reason));
                    despawns_sent += 1;
                }
            }
            keep
        });

        // 2. Scan PED_POOL with full-pool admission (Full) or reserved sidewalk quota (legacy).
        let mut high_cands: Vec<(u8, f32, PopPedSlot, Entity, bool)> = Vec::with_capacity(if is_full { 64 } else { 16 });
        let mut foot_cands: Vec<(u8, f32, PopPedSlot, Entity, bool)> = Vec::with_capacity(if is_full { 192 } else { 32 });
        let mut occ_cands: Vec<(u8, f32, PopPedSlot, Entity, bool)> = Vec::with_capacity(if is_full { 128 } else { 16 });
        let host_rel_group = unsafe {
            call(Native::GetPedRelationshipGroupHash, Args::new().entity(c.me))
                .map(|r| r[0] as u32)
                .filter(|h| *h != 0)
        };
        unsafe {
            rt::each_ped(|rec| {
                funnel.peds_detected = funnel.peds_detected.saturating_add(1);
                if !is_full
                    && let Some(fast_pos) = rt::entity_pos(rec)
                    && min_anchor_distance(fast_pos, &anchors).is_some_and(|d| d > exit_range_m + 4.0)
                {
                    funnel.excl_out_of_scope = funnel.excl_out_of_scope.saturating_add(1);
                    return;
                }
                let Some(id) = rt::script_id(rec) else {
                    funnel.excl_non_human_or_invalid = funnel.excl_non_human_or_invalid.saturating_add(1);
                    return;
                };
                if c.protected_peds.contains(&id) || asks(Native::IsPedAPlayer, id) {
                    funnel.excl_player_or_standin = funnel.excl_player_or_standin.saturating_add(1);
                    return;
                }
                if self.pool.is_dormant(id) {
                    funnel.excl_dormant_pool = funnel.excl_dormant_pool.saturating_add(1);
                    return;
                }
                if !exists(id) {
                    funnel.excl_non_human_or_invalid = funnel.excl_non_human_or_invalid.saturating_add(1);
                    return;
                }
                let is_human = asks(Native::IsPedHuman, id);
                if !is_human && !sync_animals_enabled() {
                    funnel.excl_non_human_or_invalid = funnel.excl_non_human_or_invalid.saturating_add(1);
                    return;
                }
                let Some(pos) = coords(id) else {
                    funnel.excl_non_human_or_invalid = funnel.excl_non_human_or_invalid.saturating_add(1);
                    return;
                };
                let Some(d) = min_anchor_distance(pos, &anchors) else {
                    funnel.excl_out_of_scope = funnel.excl_out_of_scope.saturating_add(1);
                    return;
                };
                let incumbent = self.owner_ped_ids.contains_key(&id);
                if !is_full {
                    let max_d = if incumbent { exit_range_m } else { scan_range_m };
                    if d > max_d {
                        funnel.excl_out_of_scope = funnel.excl_out_of_scope.saturating_add(1);
                        return;
                    }
                }
                let Some(model) = rt::model_key(rec) else {
                    funnel.excl_non_human_or_invalid = funnel.excl_non_human_or_invalid.saturating_add(1);
                    return;
                };
                let is_dead = asks(Native::IsEntityDead, id);
                let in_combat = call(Native::IsPedInCombat, Args::new().entity(id).entity([0, 0])).is_some_and(|r| r[0] as u8 != 0);
                let is_mission = asks(Native::IsEntityAMissionEntity, id);
                let rel_group = call(Native::GetPedRelationshipGroupHash, Args::new().entity(id)).map_or(0, |r| r[0] as u32);
                let blip_pos = if is_mission && c.in_mission {
                    read_entity_blip_pos(id, pos)
                } else {
                    None
                };
                let has_blip = blip_pos.is_some()
                    || (!(is_mission && c.in_mission)
                        && call(Native::GetBlipFromEntity, Args::new().entity(id).int(0)).is_some_and(|r| r[0] as i32 != 0));

                let in_veh = is_human
                    && call(Native::IsPedInAnyVehicle, Args::new().entity(id).flag(false).flag(false).flag(false))
                        .is_some_and(|r| r[0] as u8 != 0);
                let mut veh_net_id = 0u32;
                let mut parent_shared = false;
                let mut seat = 0i8;
                if in_veh {
                    let parent = call(Native::GetVehiclePedIsUsing, Args::new().entity(id).flag(false)).and_then(entity_of);
                    if let Some(vid) = parent {
                        let linked = if let Some(&vnid) = veh_entity_to_id.get(&vid) {
                            veh_net_id = u32::from(vnid);
                            true
                        } else if let Some(&(_, shared_nid)) = c.shared_vehs.iter().find(|&&(e, _)| e == vid) {
                            veh_net_id = shared_nid;
                            parent_shared = true;
                            true
                        } else {
                            false
                        };
                        if linked {
                            // Scan driver (-1) and all passenger seats (0..max_passengers) so 4-seat
                            // cruisers/SUVs never collapse every passenger onto seat 0.
                            let max_pass = call(Native::GetVehicleMaxNumberOfPassengers, Args::new().entity(vid))
                                .map_or(3, |r| (r[0] as i32).clamp(0, 7));
                            seat = 0;
                            for cand in i32::from(DRIVER_SEAT)..max_pass {
                                if call(Native::GetPedInVehicleSeat, Args::new().entity(vid).int(cand))
                                    .and_then(entity_of)
                                    == Some(id)
                                {
                                    seat = cand as i8;
                                    break;
                                }
                            }
                        } else if !is_mission {
                            // Occupant of an unpublished vehicle: count explicitly as orphan occupant.
                            funnel.excl_orphan_occupant = funnel.excl_orphan_occupant.saturating_add(1);
                            return;
                        }
                    } else if !is_mission {
                        funnel.excl_orphan_occupant = funnel.excl_orphan_occupant.saturating_add(1);
                        return;
                    }
                }

                let is_cop = is_human
                    && (asks(Native::IsPedLawEnforcement, id)
                        || (rel_group != 0
                            && (rel_group == cop_hash || self.cop_rel_group.is_some_and(|cg| cg == rel_group))));
                let mission_cls = if is_mission && c.in_mission && (c.mission_wingman_on || c.story_probe_on) {
                    let (sig, raw_p2h, raw_h2p) =
                        read_mission_ped_signals(id, c.me, host_rel_group, rel_group, in_combat, has_blip);
                    let cls = classify_mission_ped(sig);
                    if c.story_probe_on {
                        record_story_probe_ped(&mut story_probe, sig, raw_p2h, raw_h2p, cls);
                    }
                    if let Some(bpos) = blip_pos
                        && mission_obj_cands.len() < 16
                    {
                        let kind = if cls.kind == PopPedKind::MissionHostile {
                            MissionObjectiveKind::MissionHostilePed
                        } else {
                            MissionObjectiveKind::MissionAllyPed
                        };
                        mission_obj_cands.push(MissionObjectiveCandidate { kind, pos: bpos });
                    }
                    Some(cls)
                } else {
                    None
                };
                let (kind, prio, mission_friendly, publish_combat) = if is_mission && c.mission_wingman_on && c.in_mission {
                    let cls = mission_cls.expect("mission ped classified when wingman active");
                    (cls.kind, cls.prio, cls.mission_friendly, cls.publish_combat_flag)
                } else if is_cop && c.police_ai_on {
                    (PopPedKind::Police, 1u8, false, in_combat)
                } else if in_combat && is_human {
                    (PopPedKind::Combat, 2u8, false, true)
                } else if veh_net_id != 0 && seat == DRIVER_SEAT {
                    (PopPedKind::Ambient, 3u8, false, false)
                } else if veh_net_id != 0 {
                    (PopPedKind::Ambient, 4u8, false, false)
                } else if is_human {
                    (PopPedKind::Ambient, 5u8, false, false)
                } else {
                    // Verified non-human wildlife: lowest ambient priority so humans & seated
                    // occupants always take precedence when census capacity is tight.
                    (PopPedKind::Ambient, 6u8, false, false)
                };

                funnel.peds_eligible = funnel.peds_eligible.saturating_add(1);
                if kind == PopPedKind::Police {
                    funnel.police_detected = funnel.police_detected.saturating_add(1);
                } else if kind == PopPedKind::MissionHostile || mission_friendly {
                    funnel.mission_detected = funnel.mission_detected.saturating_add(1);
                }

                let vel = world_velocity_of(id).unwrap_or([0.0; 3]);
                let speed_xy = vel[0].hypot(vel[1]);
                let h = heading(id).unwrap_or(0.0);
                let hp = call(Native::GetEntityHealth, Args::new().entity(id)).map_or(100, |r| (r[0] as i32).clamp(0, 65535) as u16);
                let weapon = if is_human { held_weapon(id) } else { 0 };
                let mut flags = non_human_flag_if_supported(is_human, pop_pflag::KNOWN);
                if is_dead {
                    flags |= pop_pflag::DEAD;
                }
                if publish_combat {
                    flags |= pop_pflag::COMBAT;
                }
                if asks(Native::IsPedFleeing, id) {
                    flags |= pop_pflag::FLEEING;
                }
                if asks(Native::IsPedRagdoll, id) {
                    flags |= pop_pflag::RAGDOLL;
                }
                if veh_net_id != 0 {
                    flags |= pop_pflag::IN_VEH;
                }
                if mission_friendly {
                    flags |= pop_pflag::MISSION_FRIENDLY;
                }
                if parent_shared {
                    flags |= pop_pflag::PARENT_SHARED_VEH;
                }
                let eff_d = (d - if incumbent { sticky_bonus_m } else { 0.0 }).max(0.0);
                let on_foot = !in_veh && veh_net_id == 0;
                let item = (
                    prio,
                    eff_d,
                    PopPedSlot {
                        active: 1,
                        kind: kind as u8,
                        seat,
                        priority_tier: slot_priority_tier_ped(d, speed_xy, kind, flags),
                        net_id: 0,
                        entity_gen: 0,
                        flags,
                        health: hp,
                        veh_net_id,
                        weapon,
                        variation_hash: 0,
                        model_hash: model,
                        pos,
                        vel,
                        heading: h,
                        age_ms: 0,
                    },
                    id,
                    on_foot,
                );
                if prio <= 2 {
                    high_cands.push(item);
                } else if on_foot {
                    foot_cands.push(item);
                } else {
                    occ_cands.push(item);
                }
            });
        }

        let total_ped_cands = high_cands.len() + foot_cands.len() + occ_cands.len();
        let cmp_ped = |a: &(u8, f32, PopPedSlot, Entity, bool), b: &(u8, f32, PopPedSlot, Entity, bool)| {
            a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)).then_with(|| a.3[0].cmp(&b.3[0]))
        };
        high_cands.sort_by(cmp_ped);
        foot_cands.sort_by(cmp_ped);
        occ_cands.sort_by(cmp_ped);

        // Admit: (1) high-priority (Mission/Police/Combat), (2) reserved sidewalk quota,
        // (3) linked vehicle drivers/passengers, (4) remaining sidewalk pedestrians.
        let mut chosen: Vec<(PopPedSlot, Entity, bool)> = Vec::with_capacity(ped_limit.min(total_ped_cands));
        let foot_quota = reserved_foot_ped_quota(ped_limit);
        for (_, _, p, id, on_foot) in high_cands {
            if chosen.len() >= ped_limit {
                break;
            }
            chosen.push((p, id, on_foot));
        }
        let mut foot_iter = foot_cands.into_iter();
        let mut foot_taken = 0usize;
        while chosen.len() < ped_limit && foot_taken < foot_quota {
            let Some((_, _, p, id, on_foot)) = foot_iter.next() else {
                break;
            };
            chosen.push((p, id, on_foot));
            foot_taken += 1;
        }
        for (_, _, p, id, on_foot) in occ_cands {
            if chosen.len() >= ped_limit {
                break;
            }
            chosen.push((p, id, on_foot));
        }
        for (_, _, p, id, on_foot) in foot_iter {
            if chosen.len() >= ped_limit {
                break;
            }
            chosen.push((p, id, on_foot));
        }

        let ped_excess = total_ped_cands.saturating_sub(chosen.len()).min(usize::from(u16::MAX)) as u16;
        if is_full {
            funnel.excl_census_overflow_peds = ped_excess;
        } else {
            funnel.excl_legacy_profile_cap = funnel.excl_legacy_profile_cap.saturating_add(ped_excess);
        }

        self.owner_published_peds.clear();
        self.owner_published_foot_peds = 0;
        for (slot, (mut p, id, on_foot)) in out.peds.iter_mut().zip(chosen) {
            let (net_id, entity_gen) = if let Some(&nid) = self.owner_ped_ids.get(&id) {
                let egen = *self.owner_ped_gen.entry(nid).or_insert(1);
                (nid, egen)
            } else {
                let nid = self.alloc_local_id();
                let egen = self.alloc_gen();
                self.owner_ped_ids.insert(id, nid);
                self.owner_id_to_ped.insert(nid, id);
                self.owner_ped_gen.insert(nid, egen);
                (nid, egen)
            };
            p.net_id = net_id;
            p.entity_gen = entity_gen;
            if p.kind == PopPedKind::Police as u8 {
                funnel.police_synced = funnel.police_synced.saturating_add(1);
            } else if p.kind == PopPedKind::MissionHostile as u8 || p.flags & pop_pflag::MISSION_FRIENDLY != 0 {
                funnel.mission_synced = funnel.mission_synced.saturating_add(1);
            }
            *slot = p;
            out.ped_count += 1;
            self.owner_published_peds.push(id);
            if on_foot {
                self.owner_published_foot_peds += 1;
            }
        }
        funnel.peds_registered = out.ped_count;
        funnel.peds_materialized = out.ped_count;
        self.owner_ped_ids.retain(|id, nid| {
            let keep = self.owner_published_peds.contains(id);
            if !keep {
                self.owner_id_to_ped.remove(nid);
                self.owner_ped_gen.remove(nid);
                let reason = if unsafe { exists(*id) } {
                    self.despawn_scope_total = self.despawn_scope_total.saturating_add(1);
                    pop_despawn_reason::SCOPE_EXIT
                } else {
                    self.despawn_explicit_total = self.despawn_explicit_total.saturating_add(1);
                    pop_despawn_reason::EXPLICIT_OWNER
                };
                if despawns_sent < MAX_OWNER_DESPAWN_EVENTS_PER_SCAN {
                    push_game_event(IpcEvent::pop_despawn_with_reason(false, *nid, reason));
                    despawns_sent += 1;
                }
            }
            keep
        });
        funnel.despawn_explicit_total = self.despawn_explicit_total;
        funnel.despawn_scope_total = self.despawn_scope_total;
        out.pop_epoch = pop_epoch;
        out.scan_seq = self.scan_seq;
        out.telemetry = funnel.to_ipc();
        let verified_obj = if c.in_mission {
            select_verified_mission_objective(None, c.local_pos, &mission_obj_cands)
        } else {
            None
        };
        story_probe.verified_obj_active = verified_obj.is_some();
        self.last_verified_mission_obj = verified_obj;
        self.last_local_ped_count = usize::from(out.ped_count);
        self.last_local_veh_count = usize::from(out.veh_count);
        self.last_story_probe = story_probe;
        funnel
    }

    // ---- Non-Owner Vehicle Mirroring (Full-Pool Census + Physically Bounded Materialization) ----

    #[allow(clippy::too_many_arguments)]
    unsafe fn step_mirror_vehicles(
        &mut self,
        c: &WorldCtx,
        is_full: bool,
        dormant_veh_cap: usize,
        remote: &RemotePopSnapshot,
        funnel: &mut FullPopFunnel,
        col_req: &mut vehicle::CollisionRequestScheduler,
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
    ) {
        let slots = &remote.vehs;
        let viewer = unsafe { viewer_motion(c) };
        let viewer_speed = viewer.map_or(0.0, ViewerMotion::speed_xy);
        let in_adopt_grace = self.migration.in_adoption_grace(c.now);
        self.dense_metrics.begin_veh_tick();
        // 0. Build O(1) lookup of active registered vehicles reusing persistent scratch buffers
        //    (0 heap allocations per 60 Hz frame, bounded by `active_slot_scan_len`).
        let scan_len = active_slot_scan_len(remote.zone.veh_count, slots[0].active != 0, MAX_POP_VEHS);
        self.scratch_veh_map.clear();
        self.scratch_veh_order.clear();
        for (idx, slot) in slots[..scan_len].iter().enumerate() {
            if slot.active == 0 || slot.net_id == 0 {
                continue;
            }
            self.scratch_veh_map.insert(slot.net_id, idx);
            self.dense_metrics.note_registered(slot.net_id, c.now);
            let speed_xy = slot.vel[0].hypot(slot.vel[1]);
            let band = classify_veh_band(slot.kind, slot.flags, speed_xy);
            let spatial = match viewer {
                Some(v) => eval_vehicle_spatial(v, slot.pos, slot.vel, band),
                None => VehSpatialEval { in_forward_cone: true, ..VehSpatialEval::default() },
            };
            self.scratch_veh_order.push((band, spatial.urgency_dist_m, idx, spatial));
        }
        self.dense_metrics.retain_registered(&self.scratch_veh_map);

        // 1. Release mirrors no longer present in census, generation-mismatched, model-mismatched,
        //    or far beyond despawn range. NEVER expires a mirror based on `age_ms` alone!
        self.scratch_gone.clear();
        for (&nid, mv) in &self.mirror_vehs {
            let Some(&slot_idx) = self.scratch_veh_map.get(&nid) else {
                self.scratch_gone.push(nid);
                continue;
            };
            let slot = &slots[slot_idx];
            let model_changed = (slot.model_hash != 0 && mv.model_hash() != slot.model_hash)
                || (mv.entity_gen != 0 && slot.entity_gen != 0 && mv.entity_gen != slot.entity_gen);
            let dist = match mv.stage {
                MirrorVehStage::Here { id, .. } => match (unsafe { coords(id) }, c.local_pos) {
                    (Some(here), Some(me_p)) => Some(far(here, me_p)),
                    _ => None,
                },
                _ => None,
            };
            let despawn_range_m = if is_full { FULL_MIRROR_DESPAWN_RANGE_M } else { MIRROR_DESPAWN_RANGE_M };
            if should_retire_mirror(true, model_changed, dist, despawn_range_m, slot.age_ms) {
                self.scratch_gone.push(nid);
            }
        }
        for i in 0..self.scratch_gone.len() {
            let nid = self.scratch_gone[i];
            if let Some(mv) = self.mirror_vehs.remove(&nid) {
                unsafe {
                    self.release_mirror_veh(
                        mv,
                        c.local_pos,
                        c.now,
                        dormant_veh_cap,
                        veh_damages,
                        crate::s0_census::RetirePath::Despawn,
                    );
                };
            }
        }
        // Keep `self.promoted` for its full `PROMOTED_FORGET_MS` TTL (pruned in `detach_promoted`)
        // so delayed/reordered UDP packets after `PopDespawn(PROMOTED_SHARED)` never spawn duplicates.

        // 2. Anti-cascade hysteresis replacement when at the `VEHICLE_SCRIPT_COUNT` ceiling:
        //    strictly gated by `pending_veh_evictions == 0` + `350 ms` cooldown + `3-4 s` residency dwell,
        //    preferring distant out-of-view/behind parked ambient mirrors (NEVER Mission/Police/occupied/promoted).
        if c.pools.script_veh_headroom() == 0 && !self.scratch_veh_order.is_empty() {
            // S3 occupant guard: vehicles any materialized mirror ped expects to sit in (non-shared).
            // Built from the current snapshot (slots can reorder) with the generation checked.
            let expected_occupants: Vec<u32> = if c.sync_s3_occupant_guard {
                let here: Vec<(u16, u16)> = self
                    .mirror_peds
                    .iter()
                    .filter(|(_, mp)| matches!(mp.stage, MirrorPedStage::Here { .. }))
                    .map(|(&nid, mp)| (nid, mp.entity_gen))
                    .collect();
                c.remote_pop.map_or_else(Vec::new, |r| crate::s3_occupants::expected_parents(&r.peds, &here))
            } else {
                Vec::new()
            };
            self.scratch_reg_vehs.clear();
            for &(band, _, slot_idx, spatial) in &self.scratch_veh_order {
                let slot = &slots[slot_idx];
                let (materialized, in_flight, resident_ms) = match self.mirror_vehs.get(&slot.net_id) {
                    Some(mv) => match mv.stage {
                        MirrorVehStage::Here { .. } => (true, false, (c.now - mv.materialized_at_ms).max(0.0)),
                        MirrorVehStage::Loading { .. } | MirrorVehStage::Asking { .. } => (false, true, 0.0),
                    },
                    None => (false, false, 0.0),
                };
                let has_seated_peds = materialized
                    && (self.mirror_peds.values().any(|mp| mp.seated_veh == Some((false, u32::from(slot.net_id))))
                        || (c.sync_s3_occupant_guard && expected_occupants.contains(&u32::from(slot.net_id))));
                let speed_xy = slot.vel[0].hypot(slot.vel[1]);
                let face_pop_blocked = !materialized
                    && !in_flight
                    && should_defer_face_pop(band, spatial, speed_xy, viewer_speed, in_adopt_grace);
                self.scratch_reg_vehs.push(SmartRegVehCandidate {
                    net_id: slot.net_id,
                    band,
                    spatial,
                    materialized,
                    in_flight,
                    promoted: self.promoted.contains_key(&slot.net_id),
                    has_seated_peds,
                    face_pop_blocked,
                    resident_ms,
                });
            }
            self.headroom_gate.set_cascade_guard(c.sync_s1_cascade_guard);
            match self.headroom_gate.evaluate(
                &self.scratch_reg_vehs,
                c.pools,
                self.pool.pending_veh_evictions(),
                c.now,
            ) {
                HeadroomReplaceOutcome::None => {}
                HeadroomReplaceOutcome::WaitingForEvictionOrCooldown => {
                    self.dense_metrics.record_evict_wait();
                }
                HeadroomReplaceOutcome::HaltedNoSlotFreed => {
                    if c.now - self.s1_halt_log_ms >= 10_000.0 || self.s1_halt_log_ms == 0.0 {
                        self.s1_halt_log_ms = c.now;
                        log!(
                            "sync_s1: cascade guard holding demotions (counter {}; demotions admitted={} unadmitted={}; halted evaluations {})",
                            c.pools.script_veh_used,
                            self.headroom_gate.admitted_total,
                            self.headroom_gate.unadmitted_total,
                            self.headroom_gate.halted_total
                        );
                    }
                }
                HeadroomReplaceOutcome::Replace(decision) => {
                    if let Some(mv) = self.mirror_vehs.remove(&decision.demote_net_id) {
                        unsafe {
                            self.release_mirror_veh(
                                mv,
                                c.local_pos,
                                c.now,
                                0,
                                veh_damages,
                                crate::s0_census::RetirePath::Rotation,
                            );
                        };
                        self.dense_metrics.record_demote(decision.reason);
                    }
                }
            }
        }

        // 3. Sort registered vehicles by priority band then approach/corridor urgency (approaching & ahead first).
        self.scratch_veh_order.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| slots[a.2].net_id.cmp(&slots[b.2].net_id))
        });
        self.scratch_bound_vehs.clear();
        self.scratch_bound_vehs.extend(c.protected_vehs.iter().copied());
        for v in self.mirror_vehs.values() {
            if let MirrorVehStage::Here { id, .. } = v.stage {
                self.scratch_bound_vehs.push(id);
            }
        }

        // Pre-scan local adoptable vehicles ONCE per tick (instead of O(768 * pool_size) inside the loop!).
        // Also scan when the remote census contains mission vehicles so assisting teammates whose own
        // `c.in_mission` is false can still adopt overlapping mission vehicles cleanly without duplicates.
        self.scratch_adopt_vehs.clear();
        let has_remote_mission_veh = self
            .scratch_veh_order
            .iter()
            .any(|&(_, _, idx, _)| slots[idx].kind == PopVehKind::MissionLocked as u8);
        if in_adopt_grace || c.in_mission || has_remote_mission_veh {
            let hands_off = &self.hands_off;
            let bound = &self.scratch_bound_vehs;
            let pool = &self.pool;
            let adopt_out = &mut self.scratch_adopt_vehs;
            unsafe {
                rt::each_vehicle(|rec| {
                    if rt::is_entity_being_destroyed(rec) || rt::destroy_readiness(rec) != DestroyReadiness::Ready {
                        return;
                    }
                    let Some(model) = rt::model_key(rec) else { return };
                    let Some(id) = rt::script_id(rec) else { return };
                    if hands_off.contains(&id) || bound.contains(&id) || pool.is_dormant(id) || !exists(id) {
                        return;
                    }
                    let Some(pos) = rt::entity_pos(rec).or_else(|| coords(id)) else { return };
                    let is_local_mission = asks(Native::IsEntityAMissionEntity, id);
                    adopt_out.push((rec, id, model, pos, is_local_mission));
                });
            }
        }

        // Use the physical pool rather than the last remote position for spawn clearance.
        // Include pending asks, which may have no engine record yet.
        self.traffic_headings.clear();
        if c.sync_oriented_clearance {
            // Owner headings of this tick's materialized mirrors (current snapshot, same generation).
            let idx: HashMap<u16, usize> =
                slots.iter().enumerate().filter(|(_, v)| v.active != 0 && v.net_id != 0).map(|(i, v)| (v.net_id, i)).collect();
            for v in self.mirror_vehs.values() {
                if let MirrorVehStage::Here { record, .. } = v.stage
                    && record >= 0x1_0000
                    && let Some(slot) = idx.get(&v.net_id).map(|&i| &slots[i])
                    && (v.entity_gen == 0 || slot.entity_gen == 0 || v.entity_gen == slot.entity_gen)
                    && slot.rot[2].is_finite()
                {
                    self.traffic_headings.insert(record, slot.rot[2]);
                }
            }
        }
        self.traffic_positions.clear();
        self.mirror_recs.clear();
        for v in self.mirror_vehs.values() {
            match v.stage {
                MirrorVehStage::Asking { at, .. } => self.traffic_positions.push((None, at)),
                MirrorVehStage::Here { record, .. } if record >= 0x1_0000 => {
                    self.mirror_recs.insert(record);
                }
                _ => {}
            }
        }
        self.scratch_asking_vehs.clear();
        let has_asking = self
            .mirror_vehs
            .values()
            .any(|v| matches!(v.stage, MirrorVehStage::Asking { .. }));
        if !self.scratch_veh_order.is_empty() {
            let bound = &self.scratch_bound_vehs;
            let ask_out = &mut self.scratch_asking_vehs;
            let occupied = &mut self.traffic_positions;
            unsafe {
                rt::each_vehicle(|rec| {
                    if let Some(pos) = rt::entity_pos(rec) {
                        occupied.push((Some(rec), pos));
                    }
                    if !has_asking {
                        return;
                    }
                    let Some(model) = rt::model_key(rec) else { return };
                    let Some(id) = rt::script_id(rec) else { return };
                    if bound.contains(&id) {
                        return;
                    }
                    let Some(pos) = rt::entity_pos(rec).or_else(|| coords(id)) else { return };
                    ask_out.push((rec, id, model, pos));
                });
            }
        }

        // 4. Spawn/adopt/recycle and steer each registered vehicle within verified physical ceilings.
        if c.now >= self.next_local_audit_ms && !self.mirror_recs.is_empty() {
            self.next_local_audit_ms = c.now + 2_000.0;
            // SAFETY: script thread; read-only record queries on live pool entries.
            unsafe { audit_local_vehicles(c, &self.traffic_positions, &self.mirror_recs) };
        }
        for order_i in 0..self.scratch_veh_order.len() {
            let (band, _, slot_idx, spatial) = self.scratch_veh_order[order_i];
            let slot = &slots[slot_idx];
            let speed_xy = slot.vel[0].hypot(slot.vel[1]);
            funnel.vehs_registered = funnel.vehs_registered.saturating_add(1);
            let is_police = slot.kind == PopVehKind::Police as u8;
            let is_mission = slot.kind == PopVehKind::MissionLocked as u8;
            if is_police {
                funnel.police_detected = funnel.police_detected.saturating_add(1);
            } else if is_mission {
                funnel.mission_detected = funnel.mission_detected.saturating_add(1);
            }

            if !self.mirror_vehs.contains_key(&slot.net_id) {
                if !should_admit_mirror_distance(c.local_pos.map(|lp| far(slot.pos, lp)), is_full) {
                    // Outside physical materialization ceiling (`320..450 m` anticipatory ring):
                    // `step_veh_preloader` pre-warms its model cleanly without 60 Hz spawn/despawn thrash.
                    continue;
                }
                if c.in_cutscene {
                    funnel.defer_cutscene = funnel.defer_cutscene.saturating_add(1);
                    continue;
                }
                if self.promoted.contains_key(&slot.net_id) {
                    funnel.defer_promoted_local = funnel.defer_promoted_local.saturating_add(1);
                    continue;
                }
                if slot.model_hash == 0 {
                    funnel.defer_loading_model = funnel.defer_loading_model.saturating_add(1);
                    continue;
                }

                // 4a. Zero-duplicate in-place spatial adoption during `Owner -> Mirror` grace OR active mission.
                let mut adopted: Option<(usize, Entity)> = None;
                if in_adopt_grace
                    && let Some(&prev_id) = self.owner_id_to_veh.get(&slot.net_id)
                    && !self.hands_off.contains(&prev_id)
                    && !self.scratch_bound_vehs.contains(&prev_id)
                    && !self.pool.is_dormant(prev_id)
                    && unsafe { exists(prev_id) }
                    && let Some(&prev_rec) = self.owner_id_to_veh_rec.get(&slot.net_id)
                    && vehicle::record_matches_entity(prev_rec, unsafe { rt::script_id(prev_rec) }, prev_id)
                    && unsafe { !rt::is_entity_being_destroyed(prev_rec) && rt::destroy_readiness(prev_rec) == DestroyReadiness::Ready }
                    && rt::model_key(prev_rec) == Some(slot.model_hash)
                    && crate::pool::id_adoption_in_place(rt::entity_pos(prev_rec), slot.pos)
                {
                    adopted = Some((prev_rec, prev_id));
                    if let Some(pos_idx) = self.scratch_adopt_vehs.iter().position(|&(_, eid, _, _, _)| eid == prev_id) {
                        self.scratch_adopt_vehs.swap_remove(pos_idx);
                    }
                }
                if adopted.is_none() && (in_adopt_grace || is_mission) {
                    let match_idx = self.scratch_adopt_vehs.iter().position(|&(_, eid, model, pos, is_local_mission)| {
                        !self.scratch_bound_vehs.contains(&eid)
                            && (is_mission || !is_local_mission)
                            && matches_spatial_adoption(model, pos, slot.model_hash, slot.pos)
                    });
                    if let Some(idx) = match_idx {
                        let (rec, id, _, _, _) = self.scratch_adopt_vehs.swap_remove(idx);
                        adopted = Some((rec, id));
                    }
                }
                if let Some((record, id)) = adopted {
                    if !crate::shield::script_ext_allows_alloc(
                        rt::script_entity_ext_pool_usage(),
                        crate::shield::SCRIPT_EXT_RESERVE_MIRROR,
                    ) {
                        funnel.defer_script_veh_headroom = funnel.defer_script_veh_headroom.saturating_add(1);
                        continue;
                    }
                    let want_siren = slot.flags & vflag::SIRENS != 0;
                    let want_engine = (slot.flags & vflag::ENGINE_ON != 0) || want_siren;
                    let local_kind = rt::vehicle_type_of_record(record).and_then(VehicleKind::from_vehicle_type);
                    unsafe {
                        call(Native::SetEntityAsMissionEntity, Args::new().entity(id).flag(true).flag(true));
                        call(Native::SetEntityLoadCollisionFlag, Args::new().entity(id).flag(true));
                    }
                    self.scratch_bound_vehs.push(id);
                    self.mirror_vehs.insert(
                        slot.net_id,
                        MirrorVeh {
                            net_id: slot.net_id,
                            entity_gen: slot.entity_gen,
                            kind: slot.kind,
                            veh_kind: local_kind.or_else(|| VehicleKind::from_u8(slot.veh_kind)).unwrap_or_default(),
                            local_kind,
                            stage: MirrorVehStage::Here { record, id, model: slot.model_hash },
                            gate: CollisionGate::adopted_settled(id),
                            smoother: PopVehSmoother::default(),
                            siren: None,
                            brake_lights: None,
                            handbrake: None,
                            engine_on: Some(want_engine),
                            visuals: vehicle::VehicleVisualSync::default(),
                            hits: HitWatch::default(),
                            unanchored: false,
                            last_steer_ms: 0.0,
                            materialized_at_ms: c.now,
                            last_slot_sig: (slot.pos, slot.vel, slot.flags),
                            trail: crate::pool::WarpTrail::default(),
                            khold: crate::pool::KinematicHold::default(),
                            progress: crate::pool::ProgressWatch::default(),
                            stall_until: None,
                            ground_probe: None,
                            stall_clearance: None,
                            pacer: crate::pool::StallPacer::default(),
                            rest_clearance: None,
                            rest_probe_ms: 0.0,
                            hyb: crate::hybrid::HybridState::default(),
                            hyb_frozen: false,
                            hyb_last_write: None,
                            diag: VehDiag::default(),
                        },
                    );
                    self.dense_metrics.record_materialized(slot.net_id, spatial.dist_m, c.now);
                } else if should_defer_face_pop(band, spatial, speed_xy, viewer_speed, in_adopt_grace) {
                    // Anti-face-pop clearance guard: never materialize a brand-new ambient car
                    // directly on top of the local player or right ahead of a fast bumper.
                    self.dense_metrics.record_face_pop_defer();
                    funnel.defer_spawn_rate_queued = funnel.defer_spawn_rate_queued.saturating_add(1);
                    continue;
                } else if !crate::pool::traffic_space_free(slot.pos, None, &self.traffic_positions) {
                    funnel.defer_spawn_rate_queued = funnel.defer_spawn_rate_queued.saturating_add(1);
                    continue;
                } else if let Some(d) = self.pool.acquire_veh(slot.model_hash)
                    && unsafe { exists(d.id) }
                    && let Some(live_rec) = unsafe { rt::live_vehicle_record(d.record, d.id) }
                {
                    let recycled_frozen;
                    // 4b. Try 0-allocation recycle pool HIT (consumes 0 new script-vehicle slots!).
                    let want_siren = slot.flags & vflag::SIRENS != 0;
                    let want_engine = (slot.flags & vflag::ENGINE_ON != 0) || want_siren;
                    let local_kind = rt::vehicle_type_of_record(live_rec).and_then(VehicleKind::from_vehicle_type);
                    unsafe {
                        let _ = rt::clear_vehicle_controls_safe(Some(live_rec), d.id);
                        call(Native::SetVehicleFixed, Args::new().entity(d.id));
                        call(Native::SetVehicleDirtLevel, Args::new().entity(d.id).float(0.0));
                        call(Native::SetSirenWithNoDriver, Args::new().entity(d.id).flag(false));
                        let _ = veh_damages.take_remote_lock(d.id);
                        super::vehicles::unlock_vehicle_if_safe_locked(d.id);
                        call(Native::SetVehicleEngineOn, Args::new().entity(d.id).flag(want_engine).flag(true).flag(!want_engine));
                        call(Native::SetEntityLoadCollisionFlag, Args::new().entity(d.id).flag(true));
                        place(d.id, slot.pos, slot.rot[2].rem_euclid(std::f32::consts::TAU));
                        // Reused cars are parked frozen. Do not drop them onto an unloaded road.
                        let loaded = collision_loaded(d.id);
                        freeze(d.id, !loaded);
                        recycled_frozen = !loaded;
                        call(Native::SetEntityVelocity, Args::new().entity(d.id).vector([0.0; 3]));
                        rt::set_visible(d.id, true);
                    }
                    self.traffic_positions.push((Some(live_rec), slot.pos));
                    self.scratch_bound_vehs.push(d.id);
                    self.mirror_vehs.insert(
                        slot.net_id,
                        MirrorVeh {
                            net_id: slot.net_id,
                            entity_gen: slot.entity_gen,
                            kind: slot.kind,
                            veh_kind: local_kind.or_else(|| VehicleKind::from_u8(slot.veh_kind)).unwrap_or_default(),
                            local_kind,
                            stage: MirrorVehStage::Here { record: live_rec, id: d.id, model: slot.model_hash },
                            gate: CollisionGate::traffic_spawn(d.id, recycled_frozen),
                            smoother: PopVehSmoother::default(),
                            siren: None,
                            brake_lights: None,
                            handbrake: None,
                            engine_on: Some(want_engine),
                            visuals: vehicle::VehicleVisualSync::default(),
                            hits: HitWatch::default(),
                            unanchored: false,
                            last_steer_ms: 0.0,
                            materialized_at_ms: c.now,
                            last_slot_sig: (slot.pos, slot.vel, slot.flags),
                            trail: crate::pool::WarpTrail::default(),
                            khold: crate::pool::KinematicHold::default(),
                            progress: crate::pool::ProgressWatch::default(),
                            stall_until: None,
                            ground_probe: None,
                            stall_clearance: None,
                            pacer: crate::pool::StallPacer::default(),
                            rest_clearance: None,
                            rest_probe_ms: 0.0,
                            hyb: crate::hybrid::HybridState::default(),
                            hyb_frozen: false,
                            hyb_last_write: None,
                            diag: VehDiag::default(),
                        },
                    );
                    self.dense_metrics.record_spawn_warmth(true);
                    self.dense_metrics.record_materialized(slot.net_id, spatial.dist_m, c.now);
                } else {
                    // 4c. Cache miss: enforce verified physical ceilings, MAX_INFLIGHT_MODELS = 2, and adaptive warm/cold pacing!
                    if !rt::can_vehicles() || unsafe { !asks_model(Native::IsModelValid, slot.model_hash) } {
                        self.create_failures_total = self.create_failures_total.saturating_add(1);
                        continue;
                    }
                    if c.pools.script_veh_headroom() == 0
                        || c.pools.veh_pool_blocked()
                        || c.pools.alloc_blocked()
                        || !crate::shield::script_ext_allows_alloc(
                            rt::script_entity_ext_pool_usage(),
                            crate::shield::SCRIPT_EXT_RESERVE_MIRROR,
                        )
                    {
                        funnel.defer_script_veh_headroom = funnel.defer_script_veh_headroom.saturating_add(1);
                        continue;
                    }
                    if c.pools.pending_veh_blocked() {
                        funnel.defer_pending_veh_guard = funnel.defer_pending_veh_guard.saturating_add(1);
                        continue;
                    }
                    let model_warm = unsafe { asks_model(Native::HasModelLoaded, slot.model_hash) };
                    if should_gate_model_budget(model_warm) && !rt::can_request_model(slot.model_hash) {
                        funnel.defer_model_budget_busy = funnel.defer_model_budget_busy.saturating_add(1);
                        continue;
                    }
                    if !self.spawn_gate.take_veh(is_full, model_warm, c.pools, c.now) {
                        funnel.defer_spawn_rate_queued = funnel.defer_spawn_rate_queued.saturating_add(1);
                        continue;
                    }
                    let hold = unsafe { ModelHold::ask(slot.model_hash) };
                    self.dense_metrics.record_spawn_warmth(model_warm);
                    self.mirror_vehs.insert(
                        slot.net_id,
                        MirrorVeh {
                            net_id: slot.net_id,
                            entity_gen: slot.entity_gen,
                            kind: slot.kind,
                            veh_kind: VehicleKind::from_u8(slot.veh_kind).unwrap_or_default(),
                            local_kind: None,
                            stage: MirrorVehStage::Loading { model: slot.model_hash, since: c.now, hold },
                            gate: CollisionGate::default(),
                            smoother: PopVehSmoother::default(),
                            siren: None,
                            brake_lights: None,
                            handbrake: None,
                            engine_on: None,
                            visuals: vehicle::VehicleVisualSync::default(),
                            hits: HitWatch::default(),
                            unanchored: false,
                            last_steer_ms: 0.0,
                            materialized_at_ms: 0.0,
                            last_slot_sig: (slot.pos, slot.vel, slot.flags),
                            trail: crate::pool::WarpTrail::default(),
                            khold: crate::pool::KinematicHold::default(),
                            progress: crate::pool::ProgressWatch::default(),
                            stall_until: None,
                            ground_probe: None,
                            stall_clearance: None,
                            pacer: crate::pool::StallPacer::default(),
                            rest_clearance: None,
                            rest_probe_ms: 0.0,
                            hyb: crate::hybrid::HybridState::default(),
                            hyb_frozen: false,
                            hyb_last_write: None,
                            diag: VehDiag::default(),
                        },
                    );
                }
            }

            let asking_inflight = self
                .mirror_vehs
                .values()
                .filter(|v| matches!(v.stage, MirrorVehStage::Asking { .. }))
                .count();
            let mut remove_this = false;
            if let Some(mv) = self.mirror_vehs.get_mut(&slot.net_id) {
                unsafe {
                    match &mut mv.stage {
                        MirrorVehStage::Loading { model, since, hold } => {
                            if hold.loaded() {
                                let m = *model;
                                if !crate::pool::traffic_space_free(slot.pos, None, &self.traffic_positions) {
                                    funnel.defer_spawn_rate_queued = funnel.defer_spawn_rate_queued.saturating_add(1);
                                    continue;
                                }
                                if can_launch_mirror_veh_ask(asking_inflight, c.pools)
                                    && rt::ask_vehicle(m, slot.pos, slot.rot[2])
                                {
                                    let h = std::mem::take(hold);
                                    self.traffic_positions.push((None, slot.pos));
                                    mv.stage = MirrorVehStage::Asking { model: m, since: c.now, at: slot.pos, hold: h };
                                    funnel.defer_asking_vehicle = funnel.defer_asking_vehicle.saturating_add(1);
                                } else if c.pools.script_veh_headroom() == 0 {
                                    hold.release();
                                    remove_this = true;
                                    funnel.defer_script_veh_headroom = funnel.defer_script_veh_headroom.saturating_add(1);
                                } else if c.pools.pending_veh_blocked() {
                                    hold.release();
                                    remove_this = true;
                                    funnel.defer_pending_veh_guard = funnel.defer_pending_veh_guard.saturating_add(1);
                                } else if !can_launch_mirror_veh_ask(asking_inflight, c.pools) {
                                    // Keep the warm/loaded model held briefly while concurrent asks settle.
                                    funnel.defer_asking_vehicle = funnel.defer_asking_vehicle.saturating_add(1);
                                } else {
                                    hold.release();
                                    remove_this = true;
                                    self.create_failures_total = self.create_failures_total.saturating_add(1);
                                }
                            } else if c.now - *since > MODEL_WAIT_MS {
                                hold.release();
                                remove_this = true;
                                self.create_failures_total = self.create_failures_total.saturating_add(1);
                            } else {
                                funnel.defer_loading_model = funnel.defer_loading_model.saturating_add(1);
                            }
                        }
                        MirrorVehStage::Asking { model, since, at, hold } => {
                            let target_model = *model;
                            let want_at = *at;
                            // Two identical models may complete out of request order.
                            let match_idx = self.scratch_asking_vehs.iter().enumerate()
                                .filter(|&(_, &(_, eid, m, p))| m == target_model
                                    && !self.scratch_bound_vehs.contains(&eid) && far(p, want_at) < 12.0)
                                .min_by(|(_, a), (_, b)| far(a.3, want_at).total_cmp(&far(b.3, want_at)))
                                .map(|(i, _)| i);
                            let found = match_idx.map(|idx| {
                                let (rec, id, _, _) = self.scratch_asking_vehs.swap_remove(idx);
                                (rec, id)
                            });
                            if let Some((record, id)) = found {
                                if !crate::shield::script_ext_allows_alloc(
                                    rt::script_entity_ext_pool_usage(),
                                    crate::shield::SCRIPT_EXT_RESERVE_MIRROR,
                                ) {
                                    hold.release();
                                    remove_this = true;
                                    funnel.defer_script_veh_headroom = funnel.defer_script_veh_headroom.saturating_add(1);
                                } else {
                                    let want_siren = slot.flags & vflag::SIRENS != 0;
                                    let want_engine = (slot.flags & vflag::ENGINE_ON != 0) || want_siren;
                                    hold.release();
                                    call(Native::SetEntityAsMissionEntity, Args::new().entity(id).flag(true).flag(true));
                                    call(Native::SetVehicleEngineOn, Args::new().entity(id).flag(want_engine).flag(true).flag(!want_engine));
                                    call(Native::SetEntityLoadCollisionFlag, Args::new().entity(id).flag(true));
                                    self.scratch_bound_vehs.push(id);
                                    let local_kind = rt::vehicle_type_of_record(record).and_then(VehicleKind::from_vehicle_type);
                                    mv.local_kind = local_kind;
                                    if let Some(lk) = local_kind {
                                        mv.veh_kind = lk;
                                    }
                                    mv.stage = MirrorVehStage::Here { record, id, model: target_model };
                                    if self.s0_on {
                                        self.s5_lives.insert(mv.net_id, (mv.entity_gen, c.now));
                                        self.s5_births += 1;
                                    }
                                    let mut birth_pos = want_at;
                                    if super::game::sync_trajectory_on()
                                        && let Some(p) = crate::pool::fresh_spawn_target(
                                            want_at,
                                            slot.pos,
                                            crate::pool::traffic_space_free(slot.pos, Some(record), &self.traffic_positions),
                                        )
                                    {
                                        place(id, p, slot.rot[2].rem_euclid(std::f32::consts::TAU));
                                        call(Native::SetEntityVelocity, Args::new().entity(id).vector([0.0; 3]));
                                        self.traffic_positions.push((Some(record), p));
                                        birth_pos = p;
                                    }
                                    note_birth(slot.net_id, "ask", far(birth_pos, slot.pos), far(want_at, slot.pos), c.local_pos.map(|lp| far(birth_pos, lp)));
                                    let frozen = !collision_loaded(id);
                                    if frozen {
                                        freeze(id, true);
                                    }
                                    mv.gate = CollisionGate::traffic_spawn(id, frozen);
                                    mv.smoother.reset();
                                    mv.engine_on = Some(want_engine);
                                    mv.unanchored = false;
                                    mv.last_steer_ms = 0.0;
                                    mv.materialized_at_ms = c.now;
                                    mv.last_slot_sig = (slot.pos, slot.vel, slot.flags);
                                    self.dense_metrics.record_materialized(slot.net_id, spatial.dist_m, c.now);
                                    funnel.vehs_materialized = funnel.vehs_materialized.saturating_add(1);
                                    if is_police {
                                        funnel.police_synced = funnel.police_synced.saturating_add(1);
                                    } else if is_mission {
                                        funnel.mission_synced = funnel.mission_synced.saturating_add(1);
                                    }
                                }
                            } else if c.now - *since > VEH_ASK_POLL_MS {
                                hold.release();
                                remove_this = true;
                                self.create_failures_total = self.create_failures_total.saturating_add(1);
                            } else {
                                funnel.defer_asking_vehicle = funnel.defer_asking_vehicle.saturating_add(1);
                            }
                        }
                        MirrorVehStage::Here { record, id, .. } => {
                            let vid = *id;
                            if !exists(vid) {
                                remove_this = true;
                            } else {
                                *record = rt::live_vehicle_record(*record, vid).unwrap_or(0);
                                let headings = c.sync_oriented_clearance.then_some(&self.traffic_headings);
                                let (w, h, to, vis) =
                                    steer_mirror_vehicle(vid, mv, slot, c.me, c.local_pos, c.now, col_req, &mut self.traffic_positions, headings, &self.mirror_recs);
                                self.tick_veh_warps = self.tick_veh_warps.saturating_add(w);
                                self.tick_col_holds = self.tick_col_holds.saturating_add(h);
                                self.tick_col_timeouts = self.tick_col_timeouts.saturating_add(to);
                                self.tick_visual_applies = self.tick_visual_applies.saturating_add(vis);
                                funnel.vehs_materialized = funnel.vehs_materialized.saturating_add(1);
                                if is_police {
                                    funnel.police_synced = funnel.police_synced.saturating_add(1);
                                } else if is_mission {
                                    funnel.mission_synced = funnel.mission_synced.saturating_add(1);
                                }
                            }
                        }
                    }
                }
            }
            if remove_this {
                self.mirror_vehs.remove(&slot.net_id);
            }
        }

        // 5. Distant model preloader: warm upcoming distinct vehicle models while cars are queued
        //    behind `sc_cap` or approaching along the corridor (uses <= 1 slot when idle, strictly
        //    respecting `MAX_INFLIGHT_MODELS = 2`, allocator fragmentation < 50%, and <= 6 held models).
        unsafe { self.step_veh_preloader(c, is_full, slots) };
    }

    unsafe fn step_veh_preloader(&mut self, c: &WorldCtx, is_full: bool, slots: &[PopVehSlot]) {
        if !is_full || c.in_cutscene || !rt::can_vehicles() {
            if !self.veh_preload_holds.is_empty() {
                unsafe { self.clear_veh_preloads() };
            }
            return;
        }
        // Poll active preload holds first so completed models release their `ModelBudget` slot immediately.
        for (&model, hold) in &mut self.veh_preload_holds {
            if unsafe { hold.loaded() } {
                self.veh_preloader.mark_loaded(model);
            }
        }
        self.scratch_preload_models.clear();
        for &(_, _, slot_idx, _) in &self.scratch_veh_order {
            let slot = &slots[slot_idx];
            if slot.model_hash == 0
                || self.mirror_vehs.contains_key(&slot.net_id)
                || self.promoted.contains_key(&slot.net_id)
            {
                continue;
            }
            let model = slot.model_hash;
            if self.scratch_preload_models.contains(&model) {
                continue;
            }
            // Keep already-held preloaded models in the desired list so active warm holds stay fresh,
            // and queue cold models that are not resident yet.
            let already_warm_externally = !self.veh_preload_holds.contains_key(&model)
                && unsafe { asks_model(Native::HasModelLoaded, model) };
            if already_warm_externally {
                continue;
            }
            self.scratch_preload_models.push(model);
            if self.scratch_preload_models.len() >= crate::full_pop::MAX_PRELOADED_VEH_MODELS * 2 {
                break;
            }
        }
        let active_loading = self
            .mirror_vehs
            .values()
            .filter(|v| matches!(v.stage, MirrorVehStage::Loading { .. }))
            .count()
            + self
                .mirror_peds
                .values()
                .filter(|p| matches!(p.stage, MirrorPedStage::Loading { .. }))
                .count();
        let step = self
            .veh_preloader
            .step(&self.scratch_preload_models, c.pools, active_loading, c.now);
        for rel_m in step.release_models {
            if let Some(mut hold) = self.veh_preload_holds.remove(&rel_m) {
                unsafe { hold.release() };
            }
        }
        if let Some(req_m) = step.request_model {
            if unsafe { asks_model(Native::IsModelValid, req_m) } && rt::can_request_model(req_m) {
                let mut hold = unsafe { ModelHold::ask(req_m) };
                if unsafe { hold.loaded() } {
                    self.veh_preloader.mark_loaded(req_m);
                }
                self.veh_preload_holds.insert(req_m, hold);
            } else {
                self.veh_preloader.cancel_model(req_m);
            }
        }
    }

    /// Option A anticipatory vehicle model pre-warmer for `Solo` and `Owner` peers when `coop-client`
    /// projects approaching foreign global entities (`<= 450 m`) into Layer 2 `RemotePopSnapshot`.
    /// Strictly pre-loads models only (`<= 2` warm holds, respecting pool/allocator watermarks) —
    /// NEVER spawns physical foreign entities while local role is `Solo` or `Owner`.
    unsafe fn step_foreign_vehicle_preloader(&mut self, c: &WorldCtx, remote: &RemotePopSnapshot) {
        if c.in_cutscene || !rt::can_vehicles() {
            if !self.veh_preload_holds.is_empty() {
                unsafe { self.clear_veh_preloads() };
            }
            return;
        }
        let Some(viewer) = (unsafe { viewer_motion(c) }) else {
            return;
        };
        for (&model, hold) in &mut self.veh_preload_holds {
            if unsafe { hold.loaded() } {
                self.veh_preloader.mark_loaded(model);
            }
        }
        let scan_len = active_slot_scan_len(remote.zone.veh_count, remote.vehs[0].active != 0, MAX_POP_VEHS);
        let desired = select_foreign_prewarm_models(
            viewer,
            &remote.vehs[..scan_len],
            crate::full_pop::MAX_PRELOADED_VEH_MODELS * 2,
        );
        self.scratch_preload_models.clear();
        for model in desired {
            let already_warm_externally = !self.veh_preload_holds.contains_key(&model)
                && unsafe { asks_model(Native::HasModelLoaded, model) };
            if !already_warm_externally {
                self.scratch_preload_models.push(model);
            }
        }
        let step = self.veh_preloader.step(&self.scratch_preload_models, c.pools, 0, c.now);
        for rel_m in step.release_models {
            if let Some(mut hold) = self.veh_preload_holds.remove(&rel_m) {
                unsafe { hold.release() };
            }
        }
        if let Some(req_m) = step.request_model {
            if unsafe { asks_model(Native::IsModelValid, req_m) } && rt::can_request_model(req_m) {
                let mut hold = unsafe { ModelHold::ask(req_m) };
                if unsafe { hold.loaded() } {
                    self.veh_preloader.mark_loaded(req_m);
                }
                self.veh_preload_holds.insert(req_m, hold);
            } else {
                self.veh_preloader.cancel_model(req_m);
            }
        }
    }

    /// Records one S0 lifecycle event (read-only; the entity number comes from `rec` when known).
    fn s0_note(
        &mut self,
        id: Entity,
        rec: Option<usize>,
        net_id: u16,
        path: crate::s0_census::RetirePath,
        outcome: crate::s0_census::RetireOutcome,
        now: f64,
    ) {
        let number = rec.filter(|&r| r >= 0x1_0000).and_then(rt::entity_number);
        let generation = self.s5_lives.get(&net_id).map_or(0, |&(g, _)| g);
        self.s0_ledger.record(crate::s0_census::RetireEvent {
            handle: id,
            number,
            net_id,
            generation,
            confirmed_ms: None,
            path,
            outcome,
            at_ms: now,
        });
    }

    /// Sync v3 S0: one read-only pass over the vehicle pool, attributing every
    /// population-type-7 vehicle to exactly one group, logged next to the title's counter.
    unsafe fn s0_census(&mut self, c: &WorldCtx) {
        use crate::s0_census::{Census, Membership, chain_line};
        let counter = rt::script_vehicle_count().map(|(n, _)| n);
        let mut census = Census::begin_learned(c.now, counter, &self.s0_script_pop);
        let mirror_here: Vec<Entity> = self
            .mirror_vehs
            .values()
            .filter_map(|v| match v.stage {
                MirrorVehStage::Here { id, .. } => Some(id),
                _ => None,
            })
            .collect();
        let mut no_handle = 0u32;
        let mut present: std::collections::HashSet<(Entity, u32)> = std::collections::HashSet::new();
        unsafe {
            rt::each_vehicle(|rec| {
                let Some(id) = rt::script_id(rec) else {
                    no_handle += 1;
                    return;
                };
                let number = rt::entity_number(rec);
                if let Some(n) = number {
                    present.insert((id, n));
                }
                let pop = population_type(id);
                let (dormant, evict_queue) = self.pool.veh_membership(id);
                let m = Membership {
                    mirror: mirror_here.contains(&id),
                    dormant,
                    evict_queue,
                    shared: c.protected_vehs.contains(&id)
                        || c.shared_vehs.iter().any(|&(e, _)| e == id)
                        || c.local_veh == Some(id)
                        || self.last_local_veh == Some(id),
                    hands_off: self.hands_off.contains(&id) || self.promoted_entities.contains_key(&id),
                    owner_published: self.owner_veh_ids.contains_key(&id) || self.owner_published_vehs.contains(&id),
                    deleting: rt::is_entity_being_destroyed(rec),
                };
                if m.mirror {
                    self.s0_script_pop.observe_own(pop);
                }
                census.add(pop, id, number, m, &self.s0_ledger);
            });
        }
        log!("{} no_handle={no_handle}", census.line(&self.s0_ledger));
        // S5: releases confirmed by absence from the pool, coverage within 50 m, ask accounting.
        let conf = self.s0_ledger.confirm_absent(&present, c.now);
        let (mut reg50, mut mat50) = (0u32, 0u32);
        if let (Some(remote), Some(me)) = (c.remote_pop, c.local_pos) {
            for slot in remote.vehs.iter().filter(|v| v.active != 0 && v.net_id != 0) {
                if far(slot.pos, me) <= 50.0 {
                    reg50 += 1;
                    let here = self.mirror_vehs.get(&slot.net_id).is_some_and(|v| {
                        matches!(v.stage, MirrorVehStage::Here { .. })
                            && (v.entity_gen == 0 || slot.entity_gen == 0 || v.entity_gen == slot.entity_gen)
                    });
                    if here {
                        mat50 += 1;
                    }
                }
            }
        }
        log!(
            "sync_s5 life t={:.1} births={} released_confirmed={} (now {}, latency_max={:.1}s) release_pending={} (age_max={:.1}s) cov50={mat50}/{reg50} asks(orphaned={} overflow={} expired={} reaped={})",
            c.now / 1000.0,
            self.s5_births,
            conf.confirmed_total,
            conf.confirmed_now,
            conf.latency_max_ms / 1000.0,
            conf.pending,
            conf.pending_age_max_ms / 1000.0,
            self.s5_orphan_pushed,
            self.s5_orphan_overflow,
            self.s5_orphan_expired,
            self.s5_orphan_reaped
        );
        if let Some(remote) = c.remote_pop {
            use crate::s3_occupants::PedFacts;
            self.s3_tally.begin();
            self.s3_life.begin();
            let mut alive: Vec<(u16, u16)> = Vec::new();
            let mut alive_ids: Vec<Entity> = Vec::new();
            let index = crate::s3_occupants::index_ped_slots(&remote.peds);
            for (&nid, mp) in &self.mirror_peds {
                let MirrorPedStage::Here { id: ped_id, .. } = mp.stage else {
                    continue;
                };
                alive_ids.push(ped_id);
                let Some(slot) = crate::s3_occupants::current_slot(&remote.peds, &index, nid, mp.entity_gen) else {
                    continue;
                };
                let wants_vehicle = slot.veh_net_id != 0;
                let parent_here = wants_vehicle
                    && if slot.flags & pop_pflag::PARENT_SHARED_VEH != 0 {
                        c.shared_vehs.iter().any(|&(_, snid)| snid == slot.veh_net_id)
                    } else {
                        u16::try_from(slot.veh_net_id)
                            .ok()
                            .and_then(|v| self.mirror_vehs.get(&v))
                            .is_some_and(|v| matches!(v.stage, MirrorVehStage::Here { .. }))
                    };
                let facts = PedFacts {
                    human: mp.is_human,
                    dead: slot.flags & pop_pflag::DEAD != 0,
                    wants_vehicle,
                    parent_here,
                    seated: mp.seated_veh.is_some(),
                };
                self.s3_tally.add(nid, facts, c.now);
                let key = (nid, mp.entity_gen);
                alive.push(key);
                let ifacts = crate::s3_arbiter::IntentFacts {
                    human: facts.human,
                    dead: facts.dead,
                    wants_vehicle,
                    parent_here,
                    speed_mps: slot.vel[0].hypot(slot.vel[1]),
                    combat: slot.flags & pop_pflag::COMBAT != 0,
                    ragdoll: slot.flags & pop_pflag::RAGDOLL != 0,
                };
                self.s3_life.observe(key, ifacts, facts.seated, crate::s3_arbiter::life(ped_id), c.now);
            }
            self.s3_tally.end();
            self.s3_life.end(&alive);
            crate::s3_arbiter::retain_lives(&alive_ids);
            log!("{}", self.s3_tally.line(c.now));
            log!("{}", self.s3_life.line(c.now));
        }
        if c.now - self.s0_chain_log_ms >= 5_000.0 || self.s0_chain_log_ms == 0.0 {
            self.s0_chain_log_ms = c.now;
            log!("{}", chain_line(c.now, &self.s0_ledger.counters));
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn release_mirror_veh(
        &mut self,
        mut mv: MirrorVeh,
        local_pos: Option<Vec3>,
        now: f64,
        max_dormant_vehs: usize,
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
        s0_path: crate::s0_census::RetirePath,
    ) {
        use crate::s0_census::RetireOutcome as O;
        unsafe {
            if let MirrorVehStage::Here { record, id, .. } = mv.stage
                && self.s0_on
            {
                    let outcome = if self.hands_off.contains(&id) {
                        O::KeptInPlace
                    } else if !exists(id) {
                        O::GoneBefore
                    } else if rt::live_vehicle_record(record, id).is_none() {
                        O::RecordMismatch
                    } else if max_dormant_vehs.min(crate::pool::MAX_DORMANT_VEHS) == 0 {
                        O::QueuedDestroy
                    } else {
                        O::Parked
                    };
                    let rec = rt::live_vehicle_record(record, id).unwrap_or(record);
                    self.s0_note(id, Some(rec), mv.net_id, s0_path, outcome, now);
            }
            match &mut mv.stage {
                MirrorVehStage::Loading { hold, .. } => hold.release(),
                MirrorVehStage::Asking { model, at, hold, .. } => {
                    hold.release();
                    if self.orphaned_asks.len() >= 32 {
                        self.orphaned_asks.remove(0);
                        self.s5_orphan_overflow += 1;
                    }
                    self.orphaned_asks.push((*model, *at, now));
                    self.s5_orphan_pushed += 1;
                }
                MirrorVehStage::Here { id, .. } if self.hands_off.contains(id) => {
                    // Promoted (shared, ridden or being entered): only forgotten, the
                    // entity stays live where it is for shared vehicles and the player.
                    log!("phase4: mirrored vehicle #{} released in place (shared / ridden)", mv.net_id);
                }
                MirrorVehStage::Here { record, id, model } => {
                    if exists(*id)
                        && let Some(live_rec) = rt::live_vehicle_record(*record, *id)
                    {
                        let clear_burnout = mv.visuals.burnout_asserted()
                            && rt::local_vehicle_caps(Some(live_rec), mv.local_kind).is_verified_wheeled();
                        let _ = rt::clear_vehicle_controls_safe(Some(live_rec), *id);
                        call(Native::SetVehicleSiren, Args::new().entity(*id).flag(false));
                        call(Native::SetSirenWithNoDriver, Args::new().entity(*id).flag(false));
                        call(Native::SetVehicleEngineOn, Args::new().entity(*id).flag(false).flag(true).flag(false));
                        call(Native::SetVehicleBrakeLights, Args::new().entity(*id).flag(false));
                        super::vehicles::clear_vehicle_visuals(*id, clear_burnout);
                        let _ = veh_damages.take_remote_lock(*id);
                        super::vehicles::unlock_vehicle_if_safe_locked(*id);
                        rt::set_visible(*id, false);
                        freeze(*id, true);
                        if let Some(lp) = local_pos {
                            put(*id, holding_anchor(lp));
                        }
                        self.pool.park_veh_with_cap(
                            DormantEntity {
                                record: live_rec,
                                id: *id,
                                model_hash: *model,
                                kind_code: mv.kind,
                                is_vehicle: true,
                                parked_at_ms: now,
                            },
                            max_dormant_vehs,
                        );
                    }
                }
            }
        }
    }

    // ---- Non-Owner Ped Mirroring (Full-Pool Census + Shared/Pop Vehicle Seating + Bounded Materialization) ----

    unsafe fn step_mirror_peds(
        &mut self,
        c: &WorldCtx,
        is_full: bool,
        remote: &RemotePopSnapshot,
        funnel: &mut FullPopFunnel,
    ) {
        let slots = &remote.peds;
        // 0. Build O(1) lookup + resolve live parent vehicle position BEFORE sorting & spawning so
        //    `SEATED_COMPACT` / late-loading vehicle occupants use exact live parent coordinates
        //    (never `[0, 0, 0]` or stale positions) with 0 per-frame heap allocations!
        let scan_len = active_slot_scan_len(remote.zone.ped_count, slots[0].active != 0, MAX_POP_PEDS);
        self.scratch_ped_map.clear();
        self.scratch_ped_order.clear();
        for (idx, slot) in slots[..scan_len].iter().enumerate() {
            if slot.active == 0 || slot.net_id == 0 {
                continue;
            }
            self.scratch_ped_map.insert(slot.net_id, idx);
            let is_shared_parent = slot.flags & pop_pflag::PARENT_SHARED_VEH != 0;
            let parent_veh = if slot.veh_net_id == 0 {
                None
            } else if is_shared_parent {
                c.shared_vehs.iter().find(|&&(_, snid)| snid == slot.veh_net_id).map(|&(e, _)| e)
            } else {
                u16::try_from(slot.veh_net_id).ok().and_then(|vid| {
                    self.mirror_vehs.get(&vid).and_then(|v| match v.stage {
                        MirrorVehStage::Here { id, .. } => Some(id),
                        _ => None,
                    })
                })
            };
            let parent_pos = parent_veh.and_then(|vid| unsafe { coords(vid) });
            let eff_pos = resolve_seated_ped_pos(slot.pos, parent_pos);
            let dist = c.local_pos.map_or(0.0, |lp| far(eff_pos, lp));
            let band = classify_ped_band(slot.kind, slot.flags, slot.veh_net_id != 0);
            self.scratch_ped_order.push((band, dist, idx, parent_veh, parent_pos));
        }

        // 1. Release mirrors absent from census, generation/model mismatched, or beyond hard range.
        //    NEVER expires a mirror based on `age_ms` alone; seated occupants defer range to parent vehicle!
        self.scratch_gone.clear();
        for (&nid, mp) in &self.mirror_peds {
            let Some(&slot_idx) = self.scratch_ped_map.get(&nid) else {
                self.scratch_gone.push(nid);
                continue;
            };
            let slot = &slots[slot_idx];
            let model_changed = (slot.model_hash != 0 && mp.model_hash() != slot.model_hash)
                || (mp.entity_gen != 0 && slot.entity_gen != 0 && mp.entity_gen != slot.entity_gen);
            let seated_live_parent = mp.seated_veh.is_some() && slot.veh_net_id != 0;
            let dist = if seated_live_parent {
                None
            } else {
                match mp.stage {
                    MirrorPedStage::Here { id, .. } => match (unsafe { coords(id) }, c.local_pos) {
                        (Some(here), Some(me_p)) => Some(far(here, me_p)),
                        _ => None,
                    },
                    _ => None,
                }
            };
            let despawn_range_m = if is_full { FULL_MIRROR_DESPAWN_RANGE_M } else { MIRROR_DESPAWN_RANGE_M };
            if should_retire_mirror(true, model_changed, dist, despawn_range_m, slot.age_ms) {
                self.scratch_gone.push(nid);
            }
        }
        for i in 0..self.scratch_gone.len() {
            let nid = self.scratch_gone[i];
            if let Some(mp) = self.mirror_peds.remove(&nid) {
                unsafe { self.release_mirror_ped(mp, c.local_pos, c.now) };
            }
        }

        // 2. Priority hysteresis replacement under `PED_POOL >= 75%` saturation (<= 1/tick):
        //    demotes ONLY distant (>= 85 m) non-protected OnFootAmbient mirror peds back to
        //    `Deferred(PedPoolWatermark)` via paced eviction — NEVER touching players, stand-ins,
        //    protected peds, Mission, Police, Combat, or Seated occupants!
        if c.pools.ped_pool_blocked() && !self.scratch_ped_order.is_empty() {
            self.scratch_reg_peds.clear();
            for &(band, dist_m, slot_idx, parent_veh, _) in &self.scratch_ped_order {
                let slot = &slots[slot_idx];
                let (materialized, in_flight, protected) = match self.mirror_peds.get(&slot.net_id) {
                    Some(mp) => match mp.stage {
                        MirrorPedStage::Here { id, .. } => {
                            let is_prot = id == c.me || c.protected_peds.contains(&id);
                            (true, false, is_prot)
                        }
                        MirrorPedStage::Loading { .. } => (false, true, false),
                    },
                    None => (false, false, false),
                };
                self.scratch_reg_peds.push(RegPedCandidate {
                    net_id: slot.net_id,
                    band,
                    dist_m,
                    materialized,
                    in_flight,
                    waiting_parent: slot.veh_net_id != 0 && parent_veh.is_none(),
                    protected,
                });
            }
            if let Some(decision) = pick_headroom_ped_replacement(&self.scratch_reg_peds, c.pools)
                && let Some(mp) = self.mirror_peds.remove(&decision.demote_net_id)
            {
                unsafe { self.release_mirror_ped_for_evict(mp, c.now) };
            }
        }

        // 3. Sort nearest + priority first (Mission > Police > Combat > SeatedOccupant > OnFootAmbient).
        self.scratch_ped_order.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| slots[a.2].net_id.cmp(&slots[b.2].net_id))
        });

        let in_adopt_grace = self.migration.in_adoption_grace(c.now);
        self.scratch_bound_peds.clear();
        self.scratch_bound_peds.extend(c.protected_peds.iter().copied());
        for p in self.mirror_peds.values() {
            if let MirrorPedStage::Here { id, .. } = p.stage {
                self.scratch_bound_peds.push(id);
            }
        }

        // Pre-scan local adoptable peds ONCE per tick (instead of O(640 * pool_size) inside the loop!).
        // Also scan when the remote census includes mission peds so assisting guests with `!c.in_mission`
        // adopt overlapping mission NPCs cleanly instead of duplicating them.
        self.scratch_adopt_peds.clear();
        let allow_animals = sync_animals_enabled();
        let has_remote_mission_ped = self.scratch_ped_order.iter().any(|&(_, _, idx, _, _)| {
            slots[idx].kind == PopPedKind::MissionHostile as u8 || slots[idx].flags & pop_pflag::MISSION_FRIENDLY != 0
        });
        if in_adopt_grace || c.in_mission || has_remote_mission_ped {
            let bound = &self.scratch_bound_peds;
            let pool = &self.pool;
            let adopt_out = &mut self.scratch_adopt_peds;
            unsafe {
                rt::each_ped(|rec| {
                    if rt::is_entity_being_destroyed(rec) || rt::destroy_readiness(rec) != DestroyReadiness::Ready {
                        return;
                    }
                    let Some(model) = rt::model_key(rec) else { return };
                    let Some(id) = rt::script_id(rec) else { return };
                    if id == c.me
                        || bound.contains(&id)
                        || pool.is_dormant(id)
                        || !exists(id)
                        || (!allow_animals && !asks(Native::IsPedHuman, id))
                        || asks(Native::IsPedAPlayer, id)
                    {
                        return;
                    }
                    let Some(pos) = rt::entity_pos(rec).or_else(|| coords(id)) else { return };
                    let is_local_mission = asks(Native::IsEntityAMissionEntity, id);
                    adopt_out.push((rec, id, model, pos, is_local_mission));
                });
            }
        }
        let mut live_animals = self
            .mirror_peds
            .values()
            .filter(|p| matches!(p.stage, MirrorPedStage::Here { .. }) && !p.is_human)
            .count();

        for order_i in 0..self.scratch_ped_order.len() {
            let (_, _, slot_idx, parent_veh, parent_pos) = self.scratch_ped_order[order_i];
            let slot = &slots[slot_idx];
            funnel.peds_registered = funnel.peds_registered.saturating_add(1);
            let is_police = slot.kind == PopPedKind::Police as u8;
            let is_mission = slot.kind == PopPedKind::MissionHostile as u8 || slot.flags & pop_pflag::MISSION_FRIENDLY != 0;
            let slot_non_human_hint = (slot.flags & POP_PFLAG_NON_HUMAN_BIT) != 0;
            if is_police {
                funnel.police_detected = funnel.police_detected.saturating_add(1);
            } else if is_mission {
                funnel.mission_detected = funnel.mission_detected.saturating_add(1);
            }

            let is_shared_parent = slot.flags & pop_pflag::PARENT_SHARED_VEH != 0;
            if slot.veh_net_id != 0 && parent_veh.is_none() {
                funnel.defer_waiting_parent_veh = funnel.defer_waiting_parent_veh.saturating_add(1);
                continue;
            }
            let spawn_pos = resolve_seated_ped_pos(slot.pos, parent_pos);

            if !self.mirror_peds.contains_key(&slot.net_id) {
                if parent_veh.is_none()
                    && !should_admit_mirror_distance(c.local_pos.map(|lp| far(spawn_pos, lp)), is_full)
                {
                    // Distant on-foot ped in Option A's `320..450 m` pre-warm band: wait until `<= 320 m`
                    // so it never thrashes against `FULL_MIRROR_DESPAWN_RANGE_M = 360 m`.
                    continue;
                }
                if c.in_cutscene {
                    funnel.defer_cutscene = funnel.defer_cutscene.saturating_add(1);
                    continue;
                }
                if slot.model_hash == 0 {
                    funnel.defer_loading_model = funnel.defer_loading_model.saturating_add(1);
                    continue;
                }
                if slot_non_human_hint && !should_allow_animal_materialization(live_animals, c.pools, allow_animals) {
                    funnel.defer_ped_pool_watermark = funnel.defer_ped_pool_watermark.saturating_add(1);
                    continue;
                }

                // 3a. Zero-duplicate in-place spatial adoption during `Owner/Solo -> Mirror` grace OR active mission.
                let mut adopted: Option<(usize, Entity)> = None;
                if in_adopt_grace
                    && let Some(&prev_id) = self.owner_id_to_ped.get(&slot.net_id)
                    && prev_id != c.me
                    && !self.scratch_bound_peds.contains(&prev_id)
                    && !self.pool.is_dormant(prev_id)
                    && unsafe { exists(prev_id) }
                    && let Some(prev_rec) = unsafe { rt::ped_of(prev_id) }
                    && unsafe { !rt::is_entity_being_destroyed(prev_rec) && rt::destroy_readiness(prev_rec) == DestroyReadiness::Ready }
                    && rt::model_key(prev_rec) == Some(slot.model_hash)
                {
                    adopted = Some((prev_rec, prev_id));
                    if let Some(pos_idx) = self.scratch_adopt_peds.iter().position(|&(_, eid, _, _, _)| eid == prev_id) {
                        self.scratch_adopt_peds.swap_remove(pos_idx);
                    }
                }
                if adopted.is_none() && (in_adopt_grace || is_mission) {
                    let match_idx = self.scratch_adopt_peds.iter().position(|&(_, eid, model, pos, is_local_mission)| {
                        !self.scratch_bound_peds.contains(&eid)
                            && (is_mission || !is_local_mission)
                            && matches_spatial_adoption(model, pos, slot.model_hash, spawn_pos)
                    });
                    if let Some(idx) = match_idx {
                        let (rec, id, _, _, _) = self.scratch_adopt_peds.swap_remove(idx);
                        adopted = Some((rec, id));
                    }
                }
                if let Some((record, id)) = adopted {
                    let is_human = unsafe { asks(Native::IsPedHuman, id) };
                    if !is_human && !should_allow_animal_materialization(live_animals, c.pools, allow_animals) {
                        funnel.defer_ped_pool_watermark = funnel.defer_ped_pool_watermark.saturating_add(1);
                        continue;
                    }
                    if !crate::shield::script_ext_allows_alloc(
                        rt::script_entity_ext_pool_usage(),
                        crate::shield::SCRIPT_EXT_RESERVE_MIRROR,
                    ) {
                        funnel.defer_ped_pool_watermark = funnel.defer_ped_pool_watermark.saturating_add(1);
                        continue;
                    }
                    unsafe {
                        call(Native::SetEntityAsMissionEntity, Args::new().entity(id).flag(true).flag(true));
                        call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(id).flag(true));
                        call(Native::SetPedKeepTask, Args::new().entity(id).flag(true));
                        if slot.kind == PopPedKind::Ambient as u8 {
                            calm_ambient_mirror(id, is_human);
                        }
                        if is_police && is_human {
                            call(Native::SetPedLawBehaviour, Args::new().entity(id).int(1));
                            call(Native::SetDriverAggressiveness, Args::new().entity(id).float(1.0));
                        }
                    }
                    if !is_human {
                        live_animals = live_animals.saturating_add(1);
                    }
                    self.scratch_bound_peds.push(id);
                    self.mirror_peds.insert(
                        slot.net_id,
                        MirrorPed {
                            net_id: slot.net_id,
                            entity_gen: slot.entity_gen,
                            stage: MirrorPedStage::Here { record, id, model: slot.model_hash },
                            seated_veh: None,
                            next_seat_check_ms: 0.0,
                            smoother: PopPedSmoother::default(),
                            hits: HitWatch::default(),
                            was_dead: false,
                            was_moving: true,
                            was_aggressive: false,
                            armed_weapon: 0,
                            kind: slot.kind,
                            mission_friendly: slot.flags & pop_pflag::MISSION_FRIENDLY != 0,
                            is_human,
                            hold: crate::s3_occupants::HoldState::default(),
                            pax_probe_at: None,
                            seat_plan: crate::seat::SeatPlan::default(),
                        },
                    );
                } else if let Some(d) = self.pool.acquire_ped(slot.model_hash)
                    && unsafe { exists(d.id) }
                    && let Some(live_rec) = unsafe { rt::ped_of(d.id) }
                {
                    // 3b. Try 0-allocation recycle pool HIT first (validating live ped record)!
                    let is_human = unsafe { asks(Native::IsPedHuman, d.id) };
                    if !is_human && !should_allow_animal_materialization(live_animals, c.pools, allow_animals) {
                        self.pool.park_ped(d);
                        funnel.defer_ped_pool_watermark = funnel.defer_ped_pool_watermark.saturating_add(1);
                        continue;
                    }
                    let initial_seat;
                    unsafe {
                        call(Native::ClearPedTasksImmediately, Args::new().entity(d.id).flag(false).flag(true));
                        call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(d.id).flag(true));
                        call(Native::SetPedKeepTask, Args::new().entity(d.id).flag(true));
                        if is_human {
                            call(Native::SetPedLawBehaviour, Args::new().entity(d.id).int(0));
                            call(Native::SetPedConfigFlag, Args::new().entity(d.id).int(294).flag(false));
                        }
                        if slot.kind == PopPedKind::Ambient as u8 {
                            calm_ambient_mirror(d.id, is_human);
                        }
                        if is_police && is_human {
                            call(Native::SetPedLawBehaviour, Args::new().entity(d.id).int(1));
                            call(Native::SetDriverAggressiveness, Args::new().entity(d.id).float(1.0));
                        }
                        if rt::can_set_ped_health(d.id, true) {
                            call(Native::SetEntityHealth, Args::new().entity(d.id).int(200).entity([0, 0]).flag(false).int(0));
                        }
                        place(d.id, spawn_pos, slot.heading);
                        freeze(d.id, false);
                        initial_seat = prime_ped_pose(d.id, slot, is_human, parent_veh, is_shared_parent, c.now);
                        rt::set_visible(d.id, true);
                    }
                    if !is_human {
                        live_animals = live_animals.saturating_add(1);
                    }
                    self.scratch_bound_peds.push(d.id);
                    self.mirror_peds.insert(
                        slot.net_id,
                        MirrorPed {
                            net_id: slot.net_id,
                            entity_gen: slot.entity_gen,
                            stage: MirrorPedStage::Here { record: live_rec, id: d.id, model: slot.model_hash },
                            seated_veh: initial_seat,
                            next_seat_check_ms: c.now + 500.0,
                            smoother: PopPedSmoother::default(),
                            hits: HitWatch::default(),
                            was_dead: false,
                            was_moving: true,
                            was_aggressive: false,
                            armed_weapon: 0,
                            kind: slot.kind,
                            mission_friendly: slot.flags & pop_pflag::MISSION_FRIENDLY != 0,
                            is_human,
                            hold: crate::s3_occupants::HoldState::default(),
                            pax_probe_at: None,
                            seat_plan: crate::seat::SeatPlan::default(),
                        },
                    );
                } else {
                    // 3c. Cache miss: enforce verified `PED_POOL < 75%`, `MAX_INFLIGHT_MODELS = 2`, and adaptive pacing!
                    if !rt::can_people() {
                        continue;
                    }
                    if c.pools.ped_pool_blocked()
                        || c.pools.alloc_blocked()
                        || !crate::shield::script_ext_allows_alloc(
                            rt::script_entity_ext_pool_usage(),
                            crate::shield::SCRIPT_EXT_RESERVE_MIRROR,
                        )
                    {
                        funnel.defer_ped_pool_watermark = funnel.defer_ped_pool_watermark.saturating_add(1);
                        continue;
                    }
                    let model_warm = unsafe { asks_model(Native::HasModelLoaded, slot.model_hash) };
                    if should_gate_model_budget(model_warm) && !rt::can_request_model(slot.model_hash) {
                        funnel.defer_model_budget_busy = funnel.defer_model_budget_busy.saturating_add(1);
                        continue;
                    }
                    if !self.spawn_gate.take_ped(is_full, model_warm, c.pools, c.now) {
                        funnel.defer_spawn_rate_queued = funnel.defer_spawn_rate_queued.saturating_add(1);
                        continue;
                    }
                    let Some(number) = (unsafe { rt::model_number(slot.model_hash) }) else {
                        self.create_failures_total = self.create_failures_total.saturating_add(1);
                        continue;
                    };
                    let hold = unsafe { ModelHold::ask(slot.model_hash) };
                    self.mirror_peds.insert(
                        slot.net_id,
                        MirrorPed {
                            net_id: slot.net_id,
                            entity_gen: slot.entity_gen,
                            stage: MirrorPedStage::Loading { number, model: slot.model_hash, since: c.now, hold },
                            seated_veh: None,
                            next_seat_check_ms: 0.0,
                            smoother: PopPedSmoother::default(),
                            hits: HitWatch::default(),
                            was_dead: false,
                            was_moving: true,
                            was_aggressive: false,
                            armed_weapon: 0,
                            kind: slot.kind,
                            mission_friendly: slot.flags & pop_pflag::MISSION_FRIENDLY != 0,
                            is_human: !slot_non_human_hint,
                            hold: crate::s3_occupants::HoldState::default(),
                            pax_probe_at: None,
                            seat_plan: crate::seat::SeatPlan::default(),
                        },
                    );
                }
            }

            let mut remove_this = false;
            if let Some(mp) = self.mirror_peds.get_mut(&slot.net_id) {
                mp.kind = slot.kind;
                mp.mission_friendly = slot.flags & pop_pflag::MISSION_FRIENDLY != 0;
                unsafe {
                    match &mut mp.stage {
                        MirrorPedStage::Loading { number, model, since, hold } => {
                            if hold.loaded() {
                                if !crate::shield::script_ext_allows_alloc(
                                    rt::script_entity_ext_pool_usage(),
                                    crate::shield::SCRIPT_EXT_RESERVE_MIRROR,
                                ) {
                                    hold.release();
                                    remove_this = true;
                                    funnel.defer_ped_pool_watermark = funnel.defer_ped_pool_watermark.saturating_add(1);
                                } else {
                                    let m = *model;
                                    let n = *number;
                                    match rt::make_person(n, spawn_pos, slot.heading, 0, c.fallback_outfit)
                                        .and_then(|(ped, _)| Some((ped, rt::script_id(ped)?)))
                                    {
                                        Some((record, id)) => {
                                            hold.release();
                                            let is_human = asks(Native::IsPedHuman, id);
                                            if !is_human
                                                && !should_allow_animal_materialization(live_animals, c.pools, allow_animals)
                                            {
                                                rt::set_visible(id, false);
                                                freeze(id, true);
                                                self.pool.schedule_destroy(DormantEntity {
                                                    record,
                                                    id,
                                                    model_hash: m,
                                                    kind_code: slot.kind,
                                                    is_vehicle: false,
                                                    parked_at_ms: c.now,
                                                });
                                                remove_this = true;
                                                funnel.defer_ped_pool_watermark =
                                                    funnel.defer_ped_pool_watermark.saturating_add(1);
                                            } else {
                                                call(Native::SetEntityAsMissionEntity, Args::new().entity(id).flag(true).flag(true));
                                                call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(id).flag(true));
                                                call(Native::SetPedKeepTask, Args::new().entity(id).flag(true));
                                                if slot.kind == PopPedKind::Ambient as u8 {
                                                    calm_ambient_mirror(id, is_human);
                                                }
                                                if is_police && is_human {
                                                    call(Native::SetPedLawBehaviour, Args::new().entity(id).int(1));
                                                    call(Native::SetDriverAggressiveness, Args::new().entity(id).float(1.0));
                                                }
                                                mp.seated_veh = prime_ped_pose(id, slot, is_human, parent_veh, is_shared_parent, c.now);
                                                mp.next_seat_check_ms = c.now + 500.0;
                                                rt::set_visible(id, true);
                                                if !is_human {
                                                    live_animals = live_animals.saturating_add(1);
                                                }
                                                mp.is_human = is_human;
                                                self.scratch_bound_peds.push(id);
                                                mp.stage = MirrorPedStage::Here { record, id, model: m };
                                                funnel.peds_materialized = funnel.peds_materialized.saturating_add(1);
                                                if is_police {
                                                    funnel.police_synced = funnel.police_synced.saturating_add(1);
                                                } else if is_mission {
                                                    funnel.mission_synced = funnel.mission_synced.saturating_add(1);
                                                }
                                            }
                                        }
                                        None => {
                                            hold.release();
                                            remove_this = true;
                                            self.create_failures_total = self.create_failures_total.saturating_add(1);
                                        }
                                    }
                                }
                            } else if c.now - *since > MODEL_WAIT_MS {
                                hold.release();
                                remove_this = true;
                                self.create_failures_total = self.create_failures_total.saturating_add(1);
                            } else {
                                funnel.defer_loading_model = funnel.defer_loading_model.saturating_add(1);
                            }
                        }
                        MirrorPedStage::Here { id, .. } => {
                            let pid = *id;
                            if !exists(pid) {
                                remove_this = true;
                            } else {
                                drive_mirror_ped(pid, mp, slot, parent_veh, is_shared_parent, c);
                                funnel.peds_materialized = funnel.peds_materialized.saturating_add(1);
                                if is_police {
                                    funnel.police_synced = funnel.police_synced.saturating_add(1);
                                } else if is_mission {
                                    funnel.mission_synced = funnel.mission_synced.saturating_add(1);
                                }
                            }
                        }
                    }
                }
            }
            if remove_this {
                self.mirror_peds.remove(&slot.net_id);
            }
        }
    }

    /// Directly schedules a demoted distant ambient mirror ped for paced engine destruction
    /// (frees a real `PED_POOL` slot under `>= 75%` saturation without parking it dormant).
    unsafe fn release_mirror_ped_for_evict(&mut self, mut mp: MirrorPed, now: f64) {
        unsafe {
            match &mut mp.stage {
                MirrorPedStage::Loading { hold, .. } => hold.release(),
                MirrorPedStage::Here { record, id, model } => {
                    if exists(*id) && *record >= 0x1_0000 && !rt::is_entity_being_destroyed(*record) {
                        call(Native::ClearPedTasksImmediately, Args::new().entity(*id).flag(false).flag(true));
                        rt::set_visible(*id, false);
                        freeze(*id, true);
                        self.pool.schedule_destroy(DormantEntity {
                            record: *record,
                            id: *id,
                            model_hash: *model,
                            kind_code: mp.kind,
                            is_vehicle: false,
                            parked_at_ms: now,
                        });
                    }
                }
            }
        }
    }

    unsafe fn release_mirror_ped(&mut self, mut mp: MirrorPed, local_pos: Option<Vec3>, now: f64) {
        if let MirrorPedStage::Here { id, .. } = mp.stage {
            crate::s3_arbiter::end_life(id);
        }
        unsafe {
            match &mut mp.stage {
                MirrorPedStage::Loading { hold, .. } => hold.release(),
                MirrorPedStage::Here { record, id, model } => {
                    if exists(*id) && *record >= 0x1_0000 && !rt::is_entity_being_destroyed(*record) {
                        let dead = mp.was_dead || asks(Native::IsEntityDead, *id);
                        let dormant = DormantEntity {
                            record: *record,
                            id: *id,
                            model_hash: *model,
                            kind_code: mp.kind,
                            is_vehicle: false,
                            parked_at_ms: now,
                        };
                        if dead {
                            // Never recycle a dead/ragdoll-corrupted ped; route to paced eviction.
                            rt::set_visible(*id, false);
                            freeze(*id, true);
                            self.pool.schedule_destroy(dormant);
                        } else {
                            call(Native::ClearPedTasksImmediately, Args::new().entity(*id).flag(false).flag(true));
                            rt::set_visible(*id, false);
                            freeze(*id, true);
                            if let Some(lp) = local_pos {
                                put(*id, holding_anchor(lp));
                            }
                            self.pool.park_ped(dormant);
                        }
                    }
                }
            }
        }
    }
}

/// Strictly read-only native query for an entity's attached blip world coordinates using
/// build `1.0.2.1`-verified `GetBlipFromEntity` + `GetBlipCoords`, falling back to `fallback_pos`
/// ONLY when an active blip handle exists and `GetBlipCoords` returns an invalid/zero vector.
/// Never invents coordinates when no blip is attached.
unsafe fn read_entity_blip_pos(id: Entity, fallback_pos: Vec3) -> Option<Vec3> {
    // SAFETY: script thread; both natives null-check invalid handles in build `1.0.2.1`.
    unsafe {
        let blip = call(Native::GetBlipFromEntity, Args::new().entity(id).int(0))
            .map(|r| r[0] as i32)
            .filter(|&h| h != 0)?;
        if let Some(pos) = call(Native::GetBlipCoords, Args::new().int(blip)).map(vector_of)
            && is_valid_verified_objective_coord(pos)
        {
            return Some(pos);
        }
        is_valid_verified_objective_coord(fallback_pos).then_some(fallback_pos)
    }
}

/// A mirrored non-hostile pedestrian (or wildlife animal) follows its owner's stream only:
/// no temporary events, no shocking-event reactions, never flees on one screen alone.
/// Human-only config flag `294` is skipped on `!is_human` animals.
unsafe fn calm_ambient_mirror(id: Entity, is_human: bool) {
    // SAFETY: as the caller's (script thread).
    unsafe {
        call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(id).flag(true));
        if is_human {
            call(Native::SetPedConfigFlag, Args::new().entity(id).int(294).flag(true));
        }
        call(Native::SetPedFleeAttributes, Args::new().entity(id).int(0).flag(false));
    }
}

/// Cumulative warp counts by diagnosed cause (stream jump, hold, blocked, lag).
static WARP_CAUSES: [std::sync::atomic::AtomicU32; 4] = [const { std::sync::atomic::AtomicU32::new(0) }; 4];

/// Count one warp and return the running totals as `stream:a/hold:b/blocked:c/lag:d`.
fn note_warp_cause(cause: crate::pool::WarpCause) -> String {
    use std::sync::atomic::Ordering::Relaxed;
    let i = match cause {
        crate::pool::WarpCause::StreamJump => 0,
        crate::pool::WarpCause::CollisionHold => 1,
        crate::pool::WarpCause::Blocked => 2,
        crate::pool::WarpCause::Lag => 3,
    };
    WARP_CAUSES[i].fetch_add(1, Relaxed);
    let n: Vec<u32> = WARP_CAUSES.iter().map(|a| a.load(Relaxed)).collect();
    format!("stream:{}/hold:{}/blocked:{}/lag:{}", n[0], n[1], n[2], n[3])
}

/// Bounded per-life birth record: origin, error at birth, request staleness, distance to player.
fn note_birth(id: u16, origin: &str, err0: f32, req_stale: f32, me: Option<f32>) {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Relaxed) < 400 {
        log!("sync_traj birth id={id} origin={origin} err0={err0:.1}m request_stale={req_stale:.1}m me={:.0}m", me.unwrap_or(-1.0));
    }
}

/// Bounded stall record (body did not follow its velocity for one window).
/// Bounded record of a seated mirror ped's primary and movement task types (read-only snapshot),
/// to tell a seat without an in-vehicle task (T pose candidate) from a normal one.
unsafe fn note_seated_tasks(id: u16, seat: i8, when: &str, pid: Entity) {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Relaxed) >= 400 {
        return;
    }
    let types = |snap: &crate::task_tree::TaskTreeSnapshot, layer| {
        snap.tree(layer).nodes.iter().map(|n| format!("{:#05x}", n.ty)).collect::<Vec<_>>().join(",")
    };
    // SAFETY: script thread; strictly read-only walk.
    match unsafe { rt::task_tree_snapshot(pid) } {
        Some(snap) => log!(
            "sync_cont pax id={id} seat={seat} when={when} primary=[{}] movement=[{}]",
            types(&snap, crate::task_tree::TreeLayer::Primary),
            types(&snap, crate::task_tree::TreeLayer::Movement)
        ),
        None => log!("sync_cont pax id={id} seat={seat} when={when} tasks=unavailable"),
    }
}

/// Read-only audit (every 2 s while mirrors exist): local, non-mirrored vehicles in the pool, how
/// many sit next to a mirrored one (a contact the hybrid would attribute to traffic following) and
/// how many look like duplicates of a mirror (same model within 3 m). Never deletes or hides
/// anything; mission and protected vehicles and the player's own vehicle are counted apart.
unsafe fn audit_local_vehicles(c: &WorldCtx, occupied: &[(Option<usize>, Vec3)], mirror_recs: &HashSet<usize>) {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static N: AtomicU32 = AtomicU32::new(0);
    let mirrors: Vec<(usize, Vec3)> = occupied.iter().filter_map(|&(id, p)| id.filter(|r| mirror_recs.contains(r)).map(|r| (r, p))).collect();
    let (mut local, mut own, mut protected, mut near_mirror, mut dup) = (0u32, 0u32, 0u32, 0u32, 0u32);
    let mut seen = HashSet::new();
    for &(id, p) in occupied {
        let Some(rec) = id else { continue };
        if mirror_recs.contains(&rec) || !seen.insert(rec) {
            continue;
        }
        // SAFETY: script thread; read-only.
        let eid = unsafe { rt::script_id(rec) };
        if eid.is_some() && (eid == c.local_veh || eid == c.entering_veh) {
            own += 1;
            continue;
        }
        if eid.is_some_and(|e| c.protected_vehs.contains(&e)) {
            protected += 1;
            continue;
        }
        local += 1;
        let near: Vec<&(usize, Vec3)> = mirrors.iter().filter(|(_, q)| far(p, *q) <= crate::hybrid::RISK_NEAR_ENTER_M).collect();
        if !near.is_empty() {
            near_mirror += 1;
            let model = rt::model_key(rec);
            if model.is_some() && near.iter().any(|(r, q)| far(p, *q) <= 3.0 && rt::model_key(*r) == model) {
                dup += 1;
            }
        }
    }
    if N.fetch_add(1, Relaxed) < 300 {
        log!(
            "sync_audit local_vehicles mirrors={} local={} near_mirror_lt14m={} duplicate_lt3m={} own={} protected={} in_mission={}",
            mirrors.len(),
            local,
            near_mirror,
            dup,
            own,
            protected,
            u8::from(c.in_mission)
        );
    }
}

/// One hybrid tick. `Some(result)` = the hybrid path wrote (or deliberately held) the body this
/// tick and the physics controller must not run; `None` = physics controller owns the tick.
#[allow(clippy::too_many_arguments)]
unsafe fn hybrid_tick(
    vid: Entity,
    mv: &mut MirrorVeh,
    slot: &PopVehSlot,
    me: Entity,
    here: Vec3,
    live_rec: Option<usize>,
    now: f64,
    occupied: &mut Vec<(Option<usize>, Vec3)>,
    mirror_recs: &HashSet<usize>,
) -> Option<(u32, u32, u32, u32)> {
    use crate::hybrid::{Other, Plan, Triggers, interaction_risk};
    use super::game::{RC8_LOCAL_RISK, RC8_POSE, RC8_REST, sync_rc8};
    // SAFETY: script thread; natives below are in the verified table.
    unsafe {
        let local_risk = sync_rc8(RC8_LOCAL_RISK);
        let pose_on = sync_rc8(RC8_POSE);
        let me_pos = coords(me);
        let me_vel = world_velocity_of(me).unwrap_or([0.0; 3]);
        // Other bodies: positions only (their velocities are not known here); treated as still.
        let (others, near_local_body) = crate::hybrid::risk_bodies(
            me_pos.map(|p| Other { pos: p, vel: me_vel }),
            occupied,
            live_rec,
            |r| mirror_recs.contains(&r),
            local_risk,
            here,
        );
        let risk = interaction_risk(here, slot.vel, &others);
        let using = call(Native::GetVehiclePedIsUsing, Args::new().entity(me).flag(false)).and_then(entity_of) == Some(vid);
        let damaged = call(Native::HasEntityBeenDamagedByEntity, Args::new().entity(vid).entity(me).flag(true).flag(true))
            .is_some_and(|r| r[0] as u8 != 0);
        let mut trig = Triggers { player_inside_or_entering: using, damaged, ground_loaded: collision_loaded(vid) };
        // Pose switch: release physics only onto a surface at the body's own level. Probed only
        // when the arbiter would hand over, so far kinematic traffic costs nothing extra.
        if pose_on && trig.ground_loaded && mv.hyb.mode == crate::hybrid::Mode::Kinematic && crate::hybrid::wants_physics(risk, trig) {
            let g = super::vehicles::probe_ground_z([here[0], here[1], here[2] + 2.0]);
            trig.ground_loaded = crate::hybrid::surface_ok(here[2], g);
        }
        let heading = slot.rot[2].rem_euclid(std::f32::consts::TAU);
        let (plan, reset) =
            mv.hyb.step((slot.net_id, slot.entity_gen, 0), slot.pos, slot.vel, heading, f64::from(slot.age_ms), here, risk, trig, now);
        // Diagnosis only: what drove the decision (the local player alone, or another body).
        let reason = {
            use crate::frame_trace::Reason;
            let me_only = me_pos.map(|p| interaction_risk(here, slot.vel, &[Other { pos: p, vel: me_vel }]));
            let moving = slot.vel[0].hypot(slot.vel[1]) >= 0.5;
            if trig.player_inside_or_entering {
                Reason::PlayerUsing
            } else if trig.damaged {
                Reason::Damage
            } else if risk.ttc <= crate::hybrid::RISK_TTC_ENTER_S {
                Reason::Contact
            } else if risk.min_dist <= crate::hybrid::RISK_NEAR_ENTER_M {
                if me_only.is_some_and(|r| r.min_dist <= crate::hybrid::RISK_NEAR_ENTER_M) {
                    Reason::NearLocal
                } else if near_local_body {
                    Reason::NearLocalBody
                } else {
                    Reason::NearRemote
                }
            } else if moving && f64::from(slot.age_ms) > crate::hybrid::KIN_STALE_MS {
                Reason::Stale
            } else {
                Reason::None
            }
        };
        let reason = if matches!(plan, Plan::Hold) && !trig.ground_loaded && reason != crate::frame_trace::Reason::Stale {
            crate::frame_trace::Reason::NoGround
        } else {
            reason
        };
        mv.diag.reason = reason;
        if let Some(r) = reset {
            note_hybrid(slot.net_id, match r {
                crate::hybrid::Reset::Identity => "reset_identity",
                crate::hybrid::Reset::Jump => "reset_jump",
                crate::hybrid::Reset::Absence => "reset_absence",
            }, &risk, here, reason, me_pos);
        }
        let freeze_once = |mv: &mut MirrorVeh| {
            if !mv.hyb_frozen {
                freeze(vid, true);
                mv.hyb_frozen = true;
                call(Native::SetEntityVelocity, Args::new().entity(vid).vector([0.0; 3]));
            }
        };
        match plan {
            Plan::Place { pos, heading, teleport } => {
                freeze_once(mv);
                let free = crate::pool::traffic_space_free(pos, live_rec, occupied)
                    && (teleport || crate::pool::traffic_path_free(here, pos, live_rec, occupied));
                mv.diag.hyb_set = true;
                mv.diag.ctl = if free { crate::frame_trace::Ctl::Kinematic } else { crate::frame_trace::Ctl::KinHold };
                if free {
                    let rot = if pose_on { crate::hybrid::kinematic_rotation(slot.rot, heading) } else { [0.0, 0.0, heading] };
                    if sync_rc8(RC8_REST) && !teleport && crate::hybrid::rest_skip(mv.hyb_last_write, here, pos, rot) {
                        note_write(WriteKind::RestSkip);
                    } else {
                        if pose_on {
                            // One pose write: position, then the owner's full orientation.
                            put(vid, pos);
                            call(Native::SetEntityRotation, Args::new().entity(vid).vector(rot).int(2).flag(true));
                        } else {
                            place(vid, pos, heading);
                        }
                        mv.hyb_last_write = Some((pos, rot));
                        mv.diag.pos_writes += 1;
                        note_write(WriteKind::Kinematic);
                    }
                    occupied.push((live_rec, pos));
                } else {
                    occupied.push((live_rec, here));
                }
                Some((u32::from(teleport && free), 0, 0, 0))
            }
            Plan::Hold => {
                mv.diag.hyb_set = true;
                mv.diag.ctl = crate::frame_trace::Ctl::KinHold;
                freeze_once(mv);
                occupied.push((live_rec, here));
                Some((0, 0, 0, 0))
            }
            Plan::EnterPhysics { vel } => {
                mv.diag.hyb_set = true;
                mv.diag.ctl = crate::frame_trace::Ctl::EnterPhysics;
                note_hybrid(slot.net_id, "to_physics", &risk, here, reason, me_pos);
                mv.hyb_last_write = None;
                if mv.hyb_frozen {
                    freeze(vid, false);
                    mv.hyb_frozen = false;
                }
                // Ground is loaded (arbiter precondition): the gate starts settled, no re-grounding snap.
                mv.gate = CollisionGate::adopted_settled(vid);
                mv.smoother.reset();
                mv.progress.reset();
                mv.stall_until = None;
                mv.khold.reset();
                call(Native::SetEntityVelocity, Args::new().entity(vid).vector(vel));
                occupied.push((live_rec, here));
                Some((0, 0, 0, 0))
            }
            Plan::Physics => None,
            Plan::LeavePhysics => {
                mv.diag.hyb_set = true;
                mv.diag.ctl = crate::frame_trace::Ctl::LeavePhysics;
                note_hybrid(slot.net_id, "to_kinematic", &risk, here, reason, me_pos);
                mv.stall_until = None;
                mv.khold.reset();
                mv.progress.reset();
                freeze_once(mv);
                occupied.push((live_rec, here));
                Some((0, 0, 0, 0))
            }
        }
    }
}

/// Bounded hybrid transition log (first 600 events).
fn note_hybrid(id: u16, what: &str, risk: &crate::hybrid::Risk, here: Vec3, why: crate::frame_trace::Reason, me_pos: Option<Vec3>) {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Relaxed) < 600 {
        log!(
            "sync_hybrid {what} id={id} min_dist={:.1}m ttc={} at=({:.0},{:.0}) why={} me={:.0}m",
            risk.min_dist,
            if risk.ttc.is_finite() { format!("{:.2}s", risk.ttc) } else { "-".to_owned() },
            here[0],
            here[1],
            why.tag(),
            me_pos.map_or(-1.0, |p| far(here, p))
        );
    }
}

/// `(pitch deg, roll deg, all wheels on ground, z)` of a vehicle (read-only natives).
unsafe fn wheel_contact_state(vid: Entity) -> (f32, f32, bool, f32) {
    // SAFETY: script thread; read-only natives on a live vehicle handle.
    unsafe {
        let rot = call(Native::GetEntityRotation, Args::new().entity(vid).int(2)).map_or([f32::NAN; 3], vector_of);
        let wheels = call(Native::IsVehicleOnAllWheels, Args::new().entity(vid)).is_some_and(|r| r[0] as u8 != 0);
        let z = coords(vid).map_or(f32::NAN, |p| p[2]);
        (rot[0], rot[1], wheels, z)
    }
}

/// Contact at a hold -> physics transition, before and after the engine grounds the body
/// (bounded: first 200 transitions). Tells a tilted chassis from sunk wheels.
fn note_transition_contact(b: (f32, f32, bool, f32), a: (f32, f32, bool, f32)) {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Relaxed) < 200 {
        log!(
            "sync_cont contact before(pitch={:.1} roll={:.1} wheels={}) after(pitch={:.1} roll={:.1} wheels={}) dz={:.3}m",
            b.0, b.1, u8::from(b.2), a.0, a.1, u8::from(a.2), a.3 - b.3
        );
    }
}

/// How far below its measured rest height a body would have been placed at the owner's height
/// (positive = sunk), summarised every 50 samples.
fn note_sink(depth: f32) {
    use std::sync::Mutex;
    static S: Mutex<Vec<f32>> = Mutex::new(Vec::new());
    if !depth.is_finite() || depth.abs() > crate::pool::STALL_GROUND_LEVEL_M {
        return;
    }
    let Ok(mut v) = S.lock() else { return };
    v.push(depth);
    if v.len() >= 50 {
        let mut a = v.clone();
        a.sort_by(f32::total_cmp);
        let sunk = a.iter().filter(|&&d| d > 0.05).count();
        log!("sync_cont sink n={} p50={:.3}m p95={:.3}m max={:.3}m sunk_gt5cm={}", a.len(), a[a.len() / 2], a[(a.len() * 95) / 100], a[a.len() - 1], sunk);
        v.clear();
    }
}

#[allow(clippy::too_many_arguments)]
fn note_stall(id: u16, moved: f32, want: f32, gap: f32, me: f32, driver: bool, engine_speed: f32, on_ground: bool) {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Relaxed) + 1;
    if n <= 400 {
        log!(
            "sync_traj stall id={id} moved_1s={moved:.1}m want_1s={want:.1}m gap={gap:.1}m me={me:.0}m driver={} engine_speed={engine_speed:.2}m/s on_ground={} n={n}",
            u8::from(driver),
            u8::from(on_ground)
        );
    }
}

/// Vertical correction applied by the engine when grounding a body after a hold, summarised
/// every 25 samples (`p50` / `max` of `|dz|`, signed mean).
fn note_ground_correction(dz: f32) {
    use std::sync::Mutex;
    static S: Mutex<Vec<f32>> = Mutex::new(Vec::new());
    if !dz.is_finite() {
        return;
    }
    let Ok(mut v) = S.lock() else { return };
    v.push(dz);
    if v.len() >= 25 {
        let mean = v.iter().sum::<f32>() / v.len() as f32;
        let mut a: Vec<f32> = v.iter().map(|x| x.abs()).collect();
        a.sort_by(f32::total_cmp);
        log!("sync_traj ground n={} abs_dz_p50={:.3}m abs_dz_max={:.3}m mean_dz={:.3}m", a.len(), a[a.len() / 2], a[a.len() - 1], mean);
        v.clear();
    }
}

/// Steers one mirrored vehicle. The passive frame trace records the position already read here and
/// the writer of the previous tick; it adds no native call on the normal path and never feeds back.
#[allow(clippy::too_many_arguments)]
unsafe fn steer_mirror_vehicle(
    vid: Entity,
    mv: &mut MirrorVeh,
    slot: &PopVehSlot,
    me: Entity,
    me_pos: Option<Vec3>,
    now: f64,
    col_req: &mut vehicle::CollisionRequestScheduler,
    occupied: &mut Vec<(Option<usize>, Vec3)>,
    headings: Option<&HashMap<usize, f32>>,
    mirror_recs: &HashSet<usize>,
) -> (u32, u32, u32, u32) {
    // SAFETY: script thread; same natives as before plus the read-only on-screen query on dumps.
    unsafe {
        let Some(here) = coords(vid) else { return (0, 0, 0, 0) };
        let trace_on = super::game::sync_rc8(super::game::RC8_TRACE);
        if trace_on {
            trace_vehicle(vid, mv, slot, here, me_pos, now);
        }
        mv.diag.hyb_set = false;
        mv.diag.pos_writes = 0;
        let r = steer_mirror_vehicle_inner(vid, mv, slot, me, here, now, col_req, occupied, headings, mirror_recs);
        if mv.diag.pos_writes > 1 {
            note_write(WriteKind::Double);
        }
        if trace_on && !mv.diag.hyb_set {
            use crate::frame_trace::Ctl;
            mv.diag.reason = crate::frame_trace::Reason::None;
            mv.diag.ctl = if r.0 > 0 {
                Ctl::Warp
            } else if mv.stall_until.is_some() {
                Ctl::StallFollow
            } else if mv.gate.is_frozen() {
                Ctl::GateHold
            } else {
                Ctl::Physics
            };
        }
        r
    }
}

/// Feeds one sample to the vehicle's trace and logs dumps, transitions and periodic summaries.
unsafe fn trace_vehicle(vid: Entity, mv: &mut MirrorVeh, slot: &PopVehSlot, here: Vec3, me_pos: Option<Vec3>, now: f64) {
    use crate::frame_trace::{Band, Event, Kind, Sample, TraceStats, row_line};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static STATS: Mutex<Option<(TraceStats, f64)>> = Mutex::new(None);
    static DUMPS: AtomicU32 = AtomicU32::new(0);
    static TRANS: AtomicU32 = AtomicU32::new(0);
    const MAX_DUMPS: u32 = 160;
    const MAX_TRANS_LINES: u32 = 400;
    const SUMMARY_MS: f64 = 15_000.0;

    if mv.diag.life_gen != Some(slot.entity_gen) {
        mv.diag.trace.reset();
        mv.diag.life_gen = Some(slot.entity_gen);
        mv.diag.last_ms = None;
        mv.diag.ctl = crate::frame_trace::Ctl::None;
    }
    let dt_s = mv.diag.last_ms.map_or(0.0, |t| (now - t) / 1000.0);
    mv.diag.last_ms = Some(now);
    let mut out = Vec::new();
    mv.diag.trace.push(
        Sample {
            t_ms: now,
            slot: slot.pos,
            slot_vel: slot.vel,
            slot_age_ms: slot.age_ms,
            actual: here,
            ctl: mv.diag.ctl,
            reason: mv.diag.reason,
        },
        &mut out,
    );
    let kind = match mv.veh_kind {
        VehicleKind::Ground => Kind::Car,
        VehicleKind::Bike => Kind::Bike,
        VehicleKind::Boat => Kind::Boat,
        _ => Kind::Other,
    };
    let dist = me_pos.map_or(f32::INFINITY, |p| far(here, p));
    let band = Band::of(dist);
    let spawn = mv.diag.trace.in_spawn_phase(now);
    let Ok(mut guard) = STATS.lock() else { return };
    let (stats, last_summary) = guard.get_or_insert_with(|| (TraceStats::default(), now));
    stats.observe(kind, band, spawn, dt_s);
    stats.age(band, slot.vel[0].hypot(slot.vel[1]) >= 0.5, slot.age_ms);
    for ev in &out {
        stats.note(ev, kind, band, spawn);
        match ev {
            Event::Anomaly { cause, rows } | Event::Post { cause, rows } => {
                let post = matches!(ev, Event::Post { .. });
                if !post && DUMPS.fetch_add(1, Relaxed) >= MAX_DUMPS {
                    continue;
                }
                if post && DUMPS.load(Relaxed) > MAX_DUMPS {
                    continue;
                }
                // SAFETY: script thread; read-only query, only when a dump is emitted.
                let on_screen = !post && unsafe { call(Native::IsEntityOnScreen, Args::new().entity(vid)) }.is_some_and(|r| r[0] as u8 != 0);
                log!(
                    "sync_frame {} id={} gen={} kind={} band={} dist={:.0}m phase={} cause={} on_screen={} ctl={} n={}",
                    if post { "post" } else { "dump" },
                    slot.net_id,
                    slot.entity_gen,
                    kind.tag(),
                    band.tag(),
                    dist,
                    if spawn { "spawn" } else { "steady" },
                    cause.tag(),
                    if post { "-" } else if on_screen { "1" } else { "0" },
                    mv.diag.ctl.tag(),
                    rows.len()
                );
                for r in rows {
                    log!("{}", row_line(slot.net_id, now, r));
                }
            }
            Event::Transition(t) => {
                if TRANS.fetch_add(1, Relaxed) < MAX_TRANS_LINES {
                    log!(
                        "sync_frame trans id={} kind={} band={} to={} excess={:.2}m dv={:.1}m/s err_before={:.2}m err_after={:.2}m",
                        slot.net_id,
                        kind.tag(),
                        band.tag(),
                        if t.to == crate::frame_trace::Family::Physics { "phys" } else { "coords" },
                        t.excess_step_m,
                        t.dv_mps,
                        t.err_before_m,
                        t.err_after_m
                    );
                }
            }
        }
    }
    if now - *last_summary >= SUMMARY_MS {
        *last_summary = now;
        log!("sync_frame summary {} {}", stats.line(), writes_line());
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn steer_mirror_vehicle_inner(
    vid: Entity,
    mv: &mut MirrorVeh,
    slot: &PopVehSlot,
    me: Entity,
    here: Vec3,
    now: f64,
    col_req: &mut vehicle::CollisionRequestScheduler,
    occupied: &mut Vec<(Option<usize>, Vec3)>,
    headings: Option<&HashMap<usize, f32>>,
    mirror_recs: &HashSet<usize>,
) -> (u32, u32, u32, u32) {
    unsafe {
        let live_rec = match mv.stage {
            MirrorVehStage::Here { record, .. } if record >= 0x1_0000 => Some(record),
            _ => None,
        };
        let caps = rt::local_vehicle_caps(live_rec, mv.local_kind);
        if caps.known_kind.is_some() {
            mv.local_kind = caps.known_kind;
        }
        let verified_wheeled = caps.is_verified_wheeled();
        let wheeled_drivetrain = caps.can_use_wheeled_drivetrain();
        if caps.is_verified_boat() && !mv.unanchored {
            unanchor_boat(vid);
            mv.unanchored = true;
        }
        let afloat = (mv.veh_kind == VehicleKind::Boat || caps.is_verified_boat())
            && call(Native::GetEntitySubmergedLevel, Args::new().entity(vid))
                .map(float_of).is_some_and(|s| s > 0.01);
        // Hybrid prototype: exclusive arbiter between kinematic playback and the physics controller.
        let hybrid_eligible = super::game::sync_hybrid_on()
            && slot.kind == coop_proto::PopVehKind::Ambient as u8
            && verified_wheeled
            && !afloat
            && matches!(mv.veh_kind, VehicleKind::Ground | VehicleKind::Bike);
        if hybrid_eligible {
            if let Some(r) = hybrid_tick(vid, mv, slot, me, here, live_rec, now, occupied, mirror_recs) {
                return r;
            }
        } else if mv.hyb_frozen {
            // Leaving the hybrid path (flag off, kind change): never leave a body frozen by it.
            // The collision gate takes over and releases it once ground is loaded.
            mv.hyb_frozen = false;
            mv.hyb.reset();
            mv.gate = CollisionGate::traffic_spawn(vid, true);
            mv.smoother.reset();
        }
        let gate = mv.gate.step_traffic(vid, collision_loaded(vid), !afloat, now);
        let col_hold = u32::from(gate.set_frozen == Some(true));
        let col_to = u32::from(gate.timed_out);
        if gate.set_load_flag {
            call(Native::SetEntityLoadCollisionFlag, Args::new().entity(vid).flag(true));
        }
        if gate.request_collision {
            col_req.consider((1u64 << 32) | u64::from(slot.net_id), here);
        }
        if let Some(f) = gate.set_frozen {
            freeze(vid, f);
        }
        if gate.ground_now && verified_wheeled && slot.flags & vflag::ON_WHEELS != 0 {
            let before = super::game::sync_ground_on().then(|| wheel_contact_state(vid));
            call(Native::SetVehicleOnGroundProperly, Args::new().entity(vid).flag(false).int(0).flag(false));
            if let Some(b) = before {
                note_transition_contact(b, wheel_contact_state(vid));
            }
        }
        if matches!(gate.mode, CollisionMode::SpawnHold | CollisionMode::RuntimeHold) {
            // Keep the body at the requested collision location until the road is ready.
            let jump = mv.smoother.stream_jump_m();
            mv.smoother.reset();
            if jump > 0.0 {
                // Keep the diagnosis across the hold (reset only clears steering state).
                mv.smoother.carry_stream_jump(jump);
            }
            mv.trail.note(true, false, now);
            if super::game::sync_kinematic_hold_on() && !afloat {
                // Frozen bodies have no physics: follow the owner by coordinates (single writer),
                // never into another body. The gate keeps requesting collision where it now is.
                if let Some(mut p) = mv.khold.step(slot.pos, slot.vel, here, now) {
                    if super::game::sync_ground_on() && verified_wheeled {
                        let g = super::vehicles::probe_ground_z([p[0], p[1], p[2] + 2.0]);
                        if let (Some(g), Some(c)) = (g, mv.rest_clearance) {
                            note_sink((g + c) - p[2]);
                        }
                        p[2] = crate::pool::stall_follow_z(p[2], g, mv.rest_clearance);
                    }
                    let h = slot.rot[2].rem_euclid(std::f32::consts::TAU);
                    let free = match headings {
                        Some(hm) => {
                            let bodies: Vec<crate::pool::Body> = occupied
                                .iter()
                                .map(|&(id, q)| crate::pool::Body { id, pos: q, heading: id.and_then(|r| hm.get(&r).copied()) })
                                .collect();
                            crate::pool::traffic_space_free_oriented(p, h, live_rec, &bodies)
                        }
                        None => crate::pool::traffic_space_free(p, live_rec, occupied),
                    };
                    // Never slide a frozen body through another one on its way to a free spot.
                    if free && crate::pool::traffic_path_free(here, p, live_rec, occupied) {
                        place(vid, p, h);
                        mv.diag.pos_writes += 1;
                        note_write(WriteKind::GateFollow);
                        occupied.push((live_rec, p));
                    }
                }
            }
            return (0, col_hold, col_to, 0);
        }
        // Contact measurement: how far the engine moved the body when grounding it after a hold.
        if let Some(z0) = mv.ground_probe.take() {
            note_ground_correction(here[2] - z0);
        }
        if gate.ground_now {
            mv.ground_probe = Some(here[2]);
        }
        if let Some(until) = mv.stall_until {
            if now < until {
                // The physics actuator was not moving this body: follow by coordinates (single
                // writer, frozen), never through another body; physics is retried at `until`.
                let cap = if super::game::sync_stall_smooth_on() {
                    crate::pool::stall_step_cap(slot.vel[0].hypot(slot.vel[1]), 1.0 / 60.0)
                } else {
                    crate::pool::STALL_FOLLOW_MAX_STEP_M
                };
                if let Some(mut p) = mv.khold.step_bounded(slot.pos, slot.vel, here, now, cap) {
                    let ground = super::vehicles::probe_ground_z([p[0], p[1], p[2] + 2.0]);
                    p[2] = crate::pool::stall_follow_z(p[2], ground, mv.stall_clearance);
                    let h = slot.rot[2].rem_euclid(std::f32::consts::TAU);
                    if crate::pool::traffic_space_free(p, live_rec, occupied)
                        && crate::pool::traffic_path_free(here, p, live_rec, occupied)
                    {
                        place(vid, p, h);
                        mv.diag.pos_writes += 1;
                        note_write(WriteKind::StallFollow);
                        occupied.push((live_rec, p));
                    }
                }
                return (0, col_hold, col_to, 0);
            }
            mv.stall_until = None;
            freeze(vid, false);
            mv.smoother.reset();
            mv.progress.reset();
            call(Native::SetEntityVelocity, Args::new().entity(vid).vector(slot.vel));
            if super::game::sync_stall_smooth_on() {
                mv.pacer.start_probe(now);
            }
        }
        mv.khold.reset();

        // Report local player hits on mirrored vehicles back to the owner.
        let by_me = call(Native::HasEntityBeenDamagedByEntity, Args::new().entity(vid).entity(me).flag(true).flag(true))
            .is_some_and(|r| r[0] as u8 != 0);
        if by_me {
            let hp = call(Native::GetVehicleEngineHealth, Args::new().entity(vid))
                .map(float_of)
                .filter(|v| v.is_finite())
                .map_or(1000, |v| (v * 1000.0).round().clamp(0.0, 1000.0) as i32);
            let seen = mv.hits.observe(1000, hp, true, false);
            if seen.damage > 0 {
                push_game_event(IpcEvent::pop_entity_impact(true, mv.net_id, seen.damage, held_weapon(me), -1, here));
            }
            call(Native::ClearEntityLastDamageEntity, Args::new().entity(vid));
        }

        // Skip per-frame steering natives for settled empty parked vehicles (rechecked at 500 ms or on any wake).
        let sig = (slot.pos, slot.vel, slot.flags);
        let slot_changed = sig != mv.last_slot_sig;
        if should_skip_parked_steer(
            mv.gate.is_frozen(),
            slot.flags,
            slot.vel,
            slot.pos,
            here,
            slot_changed,
            by_me,
            mv.last_steer_ms,
            now,
        ) {
            return (0, col_hold, col_to, 0);
        }
        mv.last_steer_ms = now;
        mv.last_slot_sig = sig;

        // Respect parked vs occupied engine state, rear brake lights & emergency sirens.
        let want_brake_lights = slot.flags & vflag::BRAKE_LIGHTS != 0;
        if want_brake_lights || mv.brake_lights == Some(true) {
            call(Native::SetVehicleBrakeLights, Args::new().entity(vid).flag(want_brake_lights));
            mv.brake_lights = Some(want_brake_lights);
        }
        let want_siren = slot.flags & vflag::SIRENS != 0;
        if mv.siren != Some(want_siren) {
            mv.siren = Some(want_siren);
            call(Native::SetVehicleSiren, Args::new().entity(vid).flag(want_siren));
            call(Native::SetSirenWithNoDriver, Args::new().entity(vid).flag(want_siren));
        }
        let want_engine = (slot.flags & vflag::ENGINE_ON != 0) || want_siren;
        if mv.engine_on != Some(want_engine) {
            mv.engine_on = Some(want_engine);
            call(Native::SetVehicleEngineOn, Args::new().entity(vid).flag(want_engine).flag(true).flag(!want_engine));
        }
        let vis_plan = mv.visuals.step(slot.flags, verified_wheeled, now);
        let vis_applied = if !vis_plan.is_empty() {
            super::vehicles::apply_vehicle_visual_plan(vid, vis_plan, verified_wheeled)
        } else {
            0
        };

        // A single control path owns the initial impulse, including the first
        // tick after a collision hold. Never seed both forward and world velocity.
        let speed = slot.vel[0].hypot(slot.vel[1]);
        let on_ground = !verified_wheeled
            || call(Native::IsVehicleOnAllWheels, Args::new().entity(vid)).is_some_and(|r| r[0] as u8 != 0)
            || !asks(Native::IsEntityInAir, vid);
        let cur_vel = world_velocity_of(vid).unwrap_or([f32::NAN; 3]);
        let cur_rot = call(Native::GetEntityRotation, Args::new().entity(vid).int(2)).map_or([f32::NAN; 3], vector_of);

        let mut warps = 0u32;
        mv.smoother.set_ground_pull_up_only(super::game::sync_trajectory_on());
        match mv.smoother.step(PopVehInput {
            kind: mv.veh_kind,
            slot_pos: slot.pos,
            slot_vel: slot.vel,
            slot_rot: slot.rot,
            slot_steer_i8: slot.steer_i8,
            here,
            cur_vel,
            cur_rot,
            on_ground,
            now_ms: now,
        }) {
            PopVehPlan::Warp { pos, heading: h, vel } => {
                let free = match headings {
                    Some(hm) => {
                        let bodies: Vec<crate::pool::Body> = occupied
                            .iter()
                            .map(|&(id, p)| crate::pool::Body { id, pos: p, heading: id.and_then(|r| hm.get(&r).copied()) })
                            .collect();
                        crate::pool::traffic_space_free_oriented(pos, h, live_rec, &bodies)
                    }
                    None => crate::pool::traffic_space_free(pos, live_rec, occupied),
                };
                if !free {
                    return (0, col_hold, col_to, vis_applied);
                }
                warps = 1;
                let cause = mv.trail.cause(mv.smoother.stream_jump_m(), now);
                let (held_ms, blocked_ms) = mv.trail.last_ms(now);
                let me_m = coords(me).map_or(-1.0, |p| far(here, p));
                let n_cause = note_warp_cause(cause);
                log!("traffic warp id={} gap={:.2}m speed={:.2}m/s dz={:.2}m cause={} stream_jump={:.1}m hold_last={:.0}ms blocked_last={:.0}ms slot_age={:.0}ms sample_age={}ms moved_1s={:.1}m want_1s={:.1}m me={:.0}m n_cause={}",
                    slot.net_id, far(here, pos), speed, pos[2] - here[2], cause.tag(), mv.smoother.stream_jump_m(),
                    held_ms, blocked_ms, mv.smoother.slot_age_ms(now), slot.age_ms, mv.progress.last.0, mv.progress.last.1, me_m, n_cause);
                mv.progress.reset();
                mv.smoother.clear_stream_jump();
                occupied.push((live_rec, pos));
                // Preserve the authoritative vehicle origin on slopes and stacked roads.
                // Recheck the new location before applying speed or grounding the car.
                place(vid, pos, h);
                mv.diag.pos_writes += 1;
                note_write(WriteKind::Warp);
                if !afloat && !collision_loaded(vid) {
                    freeze(vid, true);
                    mv.gate = CollisionGate::traffic_spawn(vid, true);
                    mv.smoother.reset();
                    col_req.consider((1u64 << 32) | u64::from(slot.net_id), pos);
                    return (warps, 1, col_to, vis_applied);
                }
                if verified_wheeled && slot.flags & vflag::ON_WHEELS != 0 {
                    call(Native::SetVehicleOnGroundProperly, Args::new().entity(vid).flag(false).int(0).flag(false));
                }
                if !verified_wheeled || !crate::pool::traffic_push_blocked(pos, [0.0; 3], vel, live_rec, occupied) {
                    call(Native::SetEntityVelocity, Args::new().entity(vid).vector(vel));
                } else {
                    call(Native::SetEntityVelocity, Args::new().entity(vid).vector([0.0; 3]));
                }
            }
            PopVehPlan::Drive { velocity, steer_bias, handbrake, rotation } => {
                if verified_wheeled && on_ground
                    && crate::pool::traffic_push_blocked(here, cur_vel, velocity, live_rec, occupied)
                {
                    if let Some(rec) = live_rec {
                        let _ = rt::set_vehicle_controls(rec, steer_bias, 0.0, 1.0, 0.0);
                    }
                    mv.trail.note(false, true, now);
                    return (0, col_hold, col_to, vis_applied);
                }
                mv.trail.note(false, false, now);
                // Continuity: a physics retry is judged by the engine's own speed after 300 ms,
                // so a body that still does not respond goes back to following before it visibly stops.
                let probe_stalled = super::game::sync_stall_smooth_on()
                    && mv.pacer.probe_since.is_some()
                    && {
                        let engine = call(Native::GetEntitySpeed, Args::new().entity(vid)).map(float_of).unwrap_or(f32::NAN);
                        match mv.pacer.probe_result(engine, speed, now) {
                            Some(true) => true,
                            Some(false) => {
                                mv.pacer.physics_ok();
                                false
                            }
                            None => false,
                        }
                    };
                if super::game::sync_ground_on() && on_ground && verified_wheeled && now - mv.rest_probe_ms >= 1_000.0 {
                    mv.rest_probe_ms = now;
                    if let Some(g) = super::vehicles::probe_ground_z([here[0], here[1], here[2] + 2.0]) {
                        let c = here[2] - g;
                        mv.rest_clearance = (0.0..=crate::pool::STALL_GROUND_LEVEL_M).contains(&c).then_some(c);
                    }
                }
                if super::game::sync_trajectory_on() && verified_wheeled && !afloat && (probe_stalled || mv.progress.step(here, slot.pos, now)) {
                    let (moved, want) = mv.progress.last;
                    let driver = call(Native::GetPedInVehicleSeat, Args::new().entity(vid).int(-1)).and_then(entity_of).is_some();
                    let speed_now = call(Native::GetEntitySpeed, Args::new().entity(vid)).map(float_of).unwrap_or(f32::NAN);
                    note_stall(slot.net_id, moved, want, far(here, slot.pos), coords(me).map_or(-1.0, |p| far(here, p)), driver, speed_now, on_ground);
                    let follow_ms = if super::game::sync_stall_smooth_on() { mv.pacer.retry_after_ms() } else { crate::pool::PROGRESS_RETRY_MS };
                    mv.stall_until = Some(now + follow_ms);
                    mv.stall_clearance = (on_ground && verified_wheeled)
                        .then(|| super::vehicles::probe_ground_z([here[0], here[1], here[2] + 2.0]).map(|g| here[2] - g))
                        .flatten()
                        .filter(|c| (0.0..=crate::pool::STALL_GROUND_LEVEL_M).contains(c));
                    freeze(vid, true);
                    return (0, col_hold, col_to, vis_applied);
                }
                let want_hb = handbrake || (!want_engine && (slot.flags & vflag::HANDBRAKE != 0) && speed < 0.5);
                let cur_h = if cur_rot[2].is_finite() { cur_rot[2].rem_euclid(std::f32::consts::TAU) } else { slot.rot[2] };
                let drive = vehicle::proxy_drive_controls(mv.veh_kind, slot.flags, slot.vel, cur_vel, velocity, cur_h, on_ground, want_hb);
                let handbrake_f = if want_hb { 1.0 } else { 0.0 };
                let write = match live_rec {
                    Some(rec) => rt::set_vehicle_controls(rec, steer_bias, drive.throttle, drive.brake, handbrake_f),
                    None => VehicleControlWrite::UnknownOrUnavailable,
                };
                debug_assert!(!vehicle::should_invoke_steer_bias_fallback(write));
                if write == VehicleControlWrite::Applied {
                    mv.handbrake = Some(want_hb);
                }
                // Let the settled suspension sleep. Keep the handbrake but avoid
                // waking the physics body with a velocity write every frame.
                if handbrake && verified_wheeled && matches!(rotation, RotationPlan::Nothing)
                    && cur_vel[0].hypot(cur_vel[1]) < 0.05 && cur_vel[2].abs() < 0.05
                {
                    return (0, col_hold, col_to, vis_applied);
                }
                // Rotation first, wheel wake OR velocity last (never both on the same tick).
                match rotation {
                    RotationPlan::Nothing => {}
                    RotationPlan::Heading(h) => {
                        let want_rot = [slot.rot[0], slot.rot[1], h];
                        let preserved = vehicle::preserve_slope_rotation(cur_rot, want_rot, h, vehicle::DEFAULT_DT_S);
                        call(Native::SetEntityRotation, Args::new().entity(vid).vector(preserved).int(2).flag(true));
                    }
                    RotationPlan::Full(r) => {
                        call(Native::SetEntityRotation, Args::new().entity(vid).vector(r).int(2).flag(true));
                    }
                }
                if wheeled_drivetrain && let Some(fwd_speed) = drive.wheel_wake_speed {
                    call(Native::SetVehicleForwardSpeed, Args::new().entity(vid).float(fwd_speed).flag(false));
                } else {
                    call(Native::SetEntityVelocity, Args::new().entity(vid).vector(velocity));
                }
            }
        }
        (warps, col_hold, col_to, vis_applied)
    }
}

// A newly created or recycled pedestrian may have no task until the next population
// scan. Give live humans a native idle before showing them, including failed boardings.
unsafe fn prime_ped_pose(
    pid: Entity, slot: &PopPedSlot, human: bool, parent: Option<Entity>, shared: bool, now: f64,
) -> Option<(bool, u32)> {
    crate::s3_arbiter::begin_life(pid, now);
    if !human || slot.flags & pop_pflag::DEAD != 0 {
        return None;
    }
    unsafe {
        if let Some(vid) = parent {
            // Seat switch: one placement without a stand-still in the same tick; the planner
            // confirms it on the first check.
            let stand = !super::game::sync_rc8(super::game::RC8_SEAT_ONCE);
            if try_seat_mirror(pid, vid, slot.seat, now, 0.0, stand) {
                return Some((shared, slot.veh_net_id));
            }
        } else {
            call(Native::TaskStandStill, Args::new().entity(pid).int(-1));
            crate::s3_arbiter::note_order(pid, crate::s3_arbiter::Order::StandStill, now);
        }
    }
    None
}

// Check the physical seat, including re-created parents with the same network ID.
// A missing native result is not proof of an empty seat.
unsafe fn try_seat_mirror(pid: Entity, vid: Entity, seat: i8, now: f64, retry_at: f64, stand: bool) -> bool {
    unsafe {
        let args = || Args::new().entity(vid).int(i32::from(seat));
        use crate::s3_occupants::{SeatOutcome, note_seat, note_stand_still_unseated};
        let current = call(Native::GetPedInVehicleSeat, args());
        if current.and_then(entity_of) == Some(pid) {
            note_seat(SeatOutcome::AlreadySeated);
            return true;
        }
        let seat_now = current.is_some_and(|raw| crate::pool::seat_retry_due(entity_of(raw), now, retry_at));
        let fix = super::game::sync_passengers_on() || super::game::sync_rc8(super::game::RC8_SEAT_ONCE);
        let (stand, clear, _) = crate::pool::seat_orders(false, seat_now, stand, fix);
        if stand {
            call(Native::TaskStandStill, Args::new().entity(pid).int(-1));
            note_stand_still_unseated();
            crate::s3_arbiter::note_order(pid, crate::s3_arbiter::Order::StandStill, now);
        }
        if seat_now {
            if clear {
                // Non-immediate clear: drops the on-foot task without ejecting anyone.
                call(Native::ClearPedTasks, Args::new().entity(pid).flag(false));
            }
            call(Native::SetPedIntoVehicle, Args::new().entity(pid).entity(vid).int(i32::from(seat)));
            call(Native::SetPedCanBeKnockedOffVehicle, Args::new().entity(pid).int(1));
            crate::s3_arbiter::note_order(pid, crate::s3_arbiter::Order::Seat, now);
            let ok = call(Native::GetPedInVehicleSeat, args()).and_then(entity_of) == Some(pid);
            note_seat(if ok { SeatOutcome::Placed } else { SeatOutcome::PlaceFailed });
            return ok;
        }
        let busy = current.and_then(entity_of).is_some();
        note_seat(if busy { SeatOutcome::Busy } else { SeatOutcome::NotDue });
        false
    }
}

/// One seat-planner check for a mirrored occupant (RC7 plan step 3). Owner intent, local seat state
/// and the ped's posture are read separately; at most one native order per check.
unsafe fn plan_seat(pid: Entity, vid: Entity, mp: &mut MirrorPed, slot: &PopPedSlot, shared: bool, now: f64) {
    use crate::s3_occupants::{SeatOutcome, note_seat, note_stand_still_unseated};
    use crate::seat::{Action, Note, Occupant, posture_of};
    // SAFETY: script thread; verified natives (same set as `try_seat_mirror`) and the read-only task walk.
    unsafe {
        let task_types = |pid: Entity| -> Option<Vec<u16>> {
            rt::task_tree_snapshot(pid).map(|snap| snap.trees.iter().flat_map(|t| t.nodes.iter().map(|n| n.ty)).collect())
        };
        let occupant = match call(Native::GetPedInVehicleSeat, Args::new().entity(vid).int(i32::from(slot.seat))) {
            None => Occupant::Unknown,
            Some(raw) => match entity_of(raw) {
                Some(e) if e == pid => Occupant::Me,
                Some(_) => Occupant::Other,
                None => Occupant::Empty,
            },
        };
        // The exit check reads the task trees only when an order could follow (seat empty).
        let exiting = occupant == Occupant::Empty
            && task_types(pid).is_some_and(|t| t.contains(&crate::seat::EXIT_TASK));
        let key = slot.veh_net_id ^ (u32::from(shared) << 31);
        let (mut action, note) = mp.seat_plan.step((key, slot.seat), occupant, exiting, now);
        let mut notes = Vec::with_capacity(2);
        notes.extend(note);
        if action == Action::Probe {
            let p = posture_of(task_types(pid).as_deref());
            let (a, n) = mp.seat_plan.posture(p);
            action = a;
            notes.push(n);
        }
        match action {
            Action::Stand => {
                call(Native::TaskStandStill, Args::new().entity(pid).int(-1));
                note_stand_still_unseated();
                crate::s3_arbiter::note_order(pid, crate::s3_arbiter::Order::StandStill, now);
            }
            Action::Seat => {
                // Non-immediate clear (does not eject), then the native seat placement.
                call(Native::ClearPedTasks, Args::new().entity(pid).flag(false));
                call(Native::SetPedIntoVehicle, Args::new().entity(pid).entity(vid).int(i32::from(slot.seat)));
                call(Native::SetPedCanBeKnockedOffVehicle, Args::new().entity(pid).int(1));
                crate::s3_arbiter::note_order(pid, crate::s3_arbiter::Order::Seat, now);
            }
            Action::None | Action::Probe => {}
        }
        for n in notes {
            match n {
                Note::Placed { .. } => note_seat(SeatOutcome::Placed),
                Note::Failed { .. } | Note::Resting => note_seat(SeatOutcome::PlaceFailed),
                Note::Busy => note_seat(SeatOutcome::Busy),
                Note::Posture { .. } | Note::PostureRetry => {}
            }
            note_seat_plan(mp.net_id, slot.seat, n);
        }
        mp.seated_veh = mp.seat_plan.seated().then_some((shared, slot.veh_net_id));
    }
}

/// Bounded seat-planner log (first 800 events): `sync_seat <what> id= seat= ...`.
fn note_seat_plan(id: u16, seat: i8, n: crate::seat::Note) {
    use crate::seat::{Note, Posture};
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Relaxed) >= 800 {
        return;
    }
    let role = if seat < 0 { "driver" } else { "passenger" };
    match n {
        Note::Placed { attempt, waited_ms } => log!("sync_seat placed id={id} seat={seat} role={role} tries={attempt} waited={waited_ms}ms"),
        Note::Failed { attempt } => log!("sync_seat failed id={id} seat={seat} role={role} tries={attempt}"),
        Note::Resting => log!("sync_seat resting id={id} seat={seat} role={role}"),
        Note::Busy => log!("sync_seat busy id={id} seat={seat} role={role}"),
        Note::PostureRetry => log!("sync_seat reseat id={id} seat={seat} role={role} posture=no_vehicle_task"),
        Note::Posture { probe, posture } => log!(
            "sync_seat probe id={id} seat={seat} role={role} probe={probe} posture={}",
            match posture {
                Posture::VehicleTask => "vehicle_task",
                Posture::Exiting => "exiting",
                Posture::NoVehicleTask => "no_vehicle_task",
                Posture::Unknown => "unknown",
            }
        ),
    }
}

unsafe fn drive_mirror_ped(
    pid: Entity,
    mp: &mut MirrorPed,
    slot: &PopPedSlot,
    parent_veh: Option<Entity>,
    is_shared_parent: bool,
    c: &WorldCtx,
) {
    unsafe {
        // 1. Death transition.
        let is_dead = slot.flags & pop_pflag::DEAD != 0;
        if is_dead && !mp.was_dead {
            mp.was_dead = true;
            call(Native::SetEntityInvincible, Args::new().entity(pid).flag(false));
            if rt::can_set_ped_health(pid, false) {
                call(Native::SetEntityHealth, Args::new().entity(pid).int(0).entity([0, 0]).flag(false).int(0));
            }
            return;
        }
        if is_dead {
            return;
        }

        // 2. Detect local player hits on this mirrored ped and send PopEntityImpact to owner!
        let want_hp = i32::from(slot.health.max(1));
        let cur_hp = call(Native::GetEntityHealth, Args::new().entity(pid)).map_or(want_hp, |r| r[0] as i32);
        let by_me = call(Native::HasEntityBeenDamagedByEntity, Args::new().entity(pid).entity(c.me).flag(true).flag(true))
            .is_some_and(|r| r[0] as u8 != 0);
        let seen = mp.hits.observe(want_hp, cur_hp, by_me, false);
        if seen.damage > 0
            && let Some(at) = coords(pid)
        {
            let mut bone: i64 = -1;
            let said = call(Native::GetPedLastDamageBone, Args::new().entity(pid).cell(&raw mut bone as u64))
                .is_some_and(|r| r[0] as u8 != 0);
            let bone = if said && bone > 0 && bone < i64::from(i32::MAX) { bone as i32 } else { -1 };
            push_game_event(IpcEvent::pop_entity_impact(false, mp.net_id, seen.damage, held_weapon(c.me), bone, at));
        }
        if let Some(h) = seen.restore_to {
            // Untouched ambient/mirror peds do not own ECS Component `0x15` (`PedHealthComp`)
            // until damaged; never force `0x15` allocation onto an untouched mirror ped (`!by_me`),
            // which crashes at `+0x1a44954` when `FUN_14052a0c0` rejects attachment.
            if rt::can_set_ped_health(pid, !by_me) {
                call(Native::SetEntityHealth, Args::new().entity(pid).int(h).entity([0, 0]).flag(false).int(0));
            }
        }
        if by_me || seen.restore_to.is_some() {
            call(Native::ClearEntityLastDamageEntity, Args::new().entity(pid));
        }

        // 3. Linked occupant seating (drivers & passengers seated cleanly without on-foot tasks or warps).
        // A mirrored vehicle is steered from the cell owner's stream: its occupants stay strictly
        // passive (no local driving AI such as a chase task, which would fight the authoritative
        // steering until the error forces a warp). Combat tasks are only for peds on foot.
        let hold_on = c.sync_occupant_hold && mp.is_human;
        if let Some(vid) = parent_veh.filter(|_| mp.is_human) {
            let seat_due = c.now >= mp.next_seat_check_ms;
            let act = crate::s3_occupants::occupant_hold_step(hold_on, &mut mp.hold, true, true, seat_due);
            if act.unhide {
                freeze(pid, false);
                rt::set_visible(pid, true);
            }
            if super::game::sync_rc8(super::game::RC8_SEAT_ONCE) {
                if c.now >= mp.next_seat_check_ms {
                    // 10 Hz checks so the confirmation barrier and backoff are honoured.
                    mp.next_seat_check_ms = c.now + 100.0;
                    plan_seat(pid, vid, mp, slot, is_shared_parent, c.now);
                }
                mp.smoother.reset_on_foot();
                return;
            }
            if seat_due {
                let was_seated = mp.seated_veh.is_some();
                let confirmed = try_seat_mirror(pid, vid, slot.seat, c.now, mp.next_seat_check_ms, act.stand);
                mp.next_seat_check_ms = c.now + 500.0;
                mp.seated_veh = confirmed.then_some((is_shared_parent, slot.veh_net_id));
                if super::game::sync_passengers_on() && confirmed && !was_seated {
                    note_seated_tasks(mp.net_id, slot.seat, "seat", pid);
                    mp.pax_probe_at = Some(c.now + 1_500.0);
                }
            }
            if let Some(at) = mp.pax_probe_at
                && c.now >= at
            {
                mp.pax_probe_at = None;
                if mp.seated_veh.is_some() {
                    note_seated_tasks(mp.net_id, slot.seat, "after_1500ms", pid);
                }
            }
            mp.smoother.reset_on_foot();
            return;
        }
        if slot.veh_net_id != 0 {
            // The owner shows it in a vehicle that does not exist here.
            let act = crate::s3_occupants::occupant_hold_step(hold_on, &mut mp.hold, true, false, false);
            if act.hide {
                rt::set_visible(pid, false);
                freeze(pid, true);
            }
            mp.smoother.reset_on_foot();
            return;
        }
        let act = crate::s3_occupants::occupant_hold_step(hold_on, &mut mp.hold, false, false, false);
        if act.unhide {
            freeze(pid, false);
            rt::set_visible(pid, true);
        }
        mp.next_seat_check_ms = 0.0;
        mp.seat_plan.reset();
        if mp.seated_veh.take().is_some() {
            place(pid, slot.pos, slot.heading);
            mp.smoother.reset();
            mp.was_moving = true;
        }

        // 4. Let physics ragdoll / get-up animations finish naturally before resuming tasks.
        let Some(here) = coords(pid) else { return };
        if asks(Native::IsPedRagdoll, pid) || asks(Native::IsPedGettingUp, pid) {
            if walk::far(here, slot.pos) > 22.0 {
                place(pid, slot.pos, slot.heading);
            }
            mp.smoother.reset_on_foot();
            mp.was_moving = true;
            return;
        }

        // 5. Frame-smooth on-foot locomotion & active Police / MissionHostile combat tasking.
        // Verified non-human animals (`!mp.is_human`) NEVER arm weapons, NEVER enter vehicles, and
        // NEVER receive `TaskCombatPed` / `SetPedLawBehaviour`; airborne/aquatic species route to
        // smooth 3D pose tracking while grounded wildlife uses native walk/stand tasks.
        if !mp.is_human {
            let in_air = asks(Native::IsEntityInAir, pid);
            let submerged = call(Native::GetEntitySubmergedLevel, Args::new().entity(pid))
                .map_or(0.0, float_of);
            match classify_animal_locomotion(in_air, submerged, here, slot.pos, slot.vel) {
                AnimalLocomotionMode::Hold => return,
                AnimalLocomotionMode::Kinematic3D => {
                    let (next_pos, next_vel) = animal_kinematic_step(here, slot.pos, slot.vel);
                    place(pid, next_pos, slot.heading);
                    call(Native::SetEntityVelocity, Args::new().entity(pid).vector(next_vel));
                    mp.smoother.reset_on_foot();
                    mp.was_moving = true;
                    return;
                }
                AnimalLocomotionMode::GroundedTask => {}
            }
            let cur_h = heading(pid).unwrap_or(slot.heading);
            let fleeing = slot.flags & pop_pflag::FLEEING != 0;
            match mp.smoother.step(PopPedInput {
                slot_pos: slot.pos,
                slot_vel: slot.vel,
                slot_heading: slot.heading,
                in_vehicle: false,
                aggressive: false,
                fleeing,
                here,
                cur_heading: cur_h,
                now_ms: c.now,
            }) {
                PopPedPlan::Seated | PopPedPlan::Hold | PopPedPlan::Combat { .. } => {}
                PopPedPlan::Warp { pos, heading: h } => {
                    place(pid, pos, h);
                    mp.was_moving = true;
                }
                PopPedPlan::StandStill { heading: h } => {
                    if mp.was_moving {
                        call(Native::TaskStandStill, Args::new().entity(pid).int(-1));
                        mp.was_moving = false;
                    }
                    call(Native::SetPedDesiredHeading, Args::new().entity(pid).float(h));
                }
                PopPedPlan::FaceHeading(h) => {
                    call(Native::SetPedDesiredHeading, Args::new().entity(pid).float(h));
                }
                PopPedPlan::Move { goal, blend_ratio, target_heading, retask } => {
                    mp.was_moving = true;
                    call(Native::SetPedDesiredMoveBlendRatio, Args::new().entity(pid).float(blend_ratio));
                    if retask {
                        let w = walk::Walk {
                            to: goal,
                            pace: blend_ratio,
                            heading: target_heading,
                        };
                        let mut args = Args::new().entity(pid);
                        for cell in walk::walk_cells(&w) {
                            args = args.cell(cell);
                        }
                        call(Native::TaskGoStraightToCoord, args);
                        crate::s3_arbiter::note_order(pid, crate::s3_arbiter::Order::Locomotion, c.now);
                    }
                }
            }
            return;
        }

        // Arm armed human world peds (e.g. patrolling police/guards) cleanly even outside active firefights.
        if slot.weapon != 0 && slot.weapon != combat::UNARMED && mp.armed_weapon != slot.weapon {
            let valid = call(Native::IsWeaponValid, Args::new().cell(u64::from(slot.weapon)))
                .is_some_and(|r| r[0] as u8 != 0);
            if valid {
                let has = call(
                    Native::HasPedGotWeapon,
                    Args::new().entity(pid).cell(u64::from(slot.weapon)).int(0).flag(false),
                )
                .is_some_and(|r| r[0] as u8 != 0);
                if !has {
                    let _ = rt::acquire_weapon(pid, slot.weapon);
                }
                call(Native::SetPedInfiniteAmmoClip, Args::new().entity(pid).flag(true));
                call(
                    Native::SetCurrentPedWeapon,
                    Args::new()
                        .entity(pid)
                        .cell(u64::from(slot.weapon))
                        .flag(true)
                        .int(0)
                        .flag(false)
                        .flag(false)
                        .int(0),
                );
                call(
                    Native::SetPedCurrentWeaponVisible,
                    Args::new().entity(pid).flag(true).flag(false).flag(false).flag(false),
                );
                mp.armed_weapon = slot.weapon;
            }
        }

        let cur_h = heading(pid).unwrap_or(slot.heading);
        // Never force mirrored ambient police (0 stars) or MISSION_FRIENDLY allies to attack the Guest.
        let aggressive = mirror_ped_is_aggressive(
            slot.kind,
            slot.flags,
            c.mission_wingman_on,
            c.police_ai_on,
            c.wanted_level,
        );
        if mp.was_aggressive && !aggressive {
            call(Native::ClearPedTasks, Args::new().entity(pid).flag(false));
            mp.was_moving = true;
            mp.smoother.reset_on_foot();
        }
        mp.was_aggressive = aggressive;
        let fleeing = slot.flags & pop_pflag::FLEEING != 0;

        match mp.smoother.step(PopPedInput {
            slot_pos: slot.pos,
            slot_vel: slot.vel,
            slot_heading: slot.heading,
            in_vehicle: false,
            aggressive,
            fleeing,
            here,
            cur_heading: cur_h,
            now_ms: c.now,
        }) {
            PopPedPlan::Seated | PopPedPlan::Hold => {}
            PopPedPlan::Warp { pos, heading: h } => {
                place(pid, pos, h);
                mp.was_moving = true;
            }
            PopPedPlan::StandStill { heading: h } => {
                if mp.was_moving {
                    call(Native::TaskStandStill, Args::new().entity(pid).int(-1));
                    mp.was_moving = false;
                }
                call(Native::SetPedDesiredHeading, Args::new().entity(pid).float(h));
            }
            PopPedPlan::FaceHeading(h) => {
                call(Native::SetPedDesiredHeading, Args::new().entity(pid).float(h));
            }
            PopPedPlan::Combat { issue_combat } => {
                mp.was_moving = true;
                if issue_combat {
                    // Verified 8-cell TASK_COMBAT_PED ABI: (ped, target, 0, 16, 0, 0).
                    call(
                        Native::TaskCombatPed,
                        Args::new().entity(pid).entity(c.me).int(0).int(16).int(0).int(0),
                    );
                }
            }
            PopPedPlan::Move { goal, blend_ratio, target_heading, retask } => {
                mp.was_moving = true;
                call(Native::SetPedDesiredMoveBlendRatio, Args::new().entity(pid).float(blend_ratio));
                if retask {
                    let w = walk::Walk {
                        to: goal,
                        pace: blend_ratio,
                        heading: target_heading,
                    };
                    let mut args = Args::new().entity(pid);
                    for cell in walk::walk_cells(&w) {
                        args = args.cell(cell);
                    }
                    call(Native::TaskGoStraightToCoord, args);
                    crate::s3_arbiter::note_order(pid, crate::s3_arbiter::Order::Locomotion, c.now);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_pop_allocates_bounded_ids_and_flags_parked_vs_occupied_street_cars() {
        let mut wp = WorldPop::default();
        assert_eq!(wp.alloc_local_id(), 1);
        assert_eq!(wp.alloc_local_id(), 2);

        let parked = street_vehicle_flags(false, false, 0.0, 0.0, false);
        assert_eq!(parked & vflag::ENGINE_ON, 0);
        assert_ne!(parked & vflag::HANDBRAKE, 0);

        let moving_traffic = street_vehicle_flags(true, false, 0.0, 12.0, false);
        assert_ne!(moving_traffic & vflag::ENGINE_ON, 0);
        assert_eq!(moving_traffic & vflag::HANDBRAKE, 0);
    }

    #[test]
    fn world_pop_preserves_promoted_pop_ids_owner_ids_and_defers_session_reset() {
        let mut wp = WorldPop::default();
        // 1. Both Owner-published and recently-promoted handles are reported by `mirror_pop_ids()`.
        wp.owner_veh_ids.insert([0x101, 0], 42);
        wp.promoted_entities.insert([0x202, 0], (77, 1000.0));
        let ids = wp.mirror_pop_ids();
        assert!(ids.contains(&([0x101, 0], 42)));
        assert!(ids.contains(&([0x202, 0], 77)));

        // 2. Prefix reset clears only the active tail without requiring full 90 KiB zeroing.
        let mut snap = LocalPopSnapshot::boxed_default();
        snap.ped_count = 3;
        snap.veh_count = 2;
        snap.peds[2].active = 1;
        snap.vehs[1].active = 1;
        wp.last_local_ped_count = 3;
        wp.last_local_veh_count = 2;
        wp.reset_local_pop_prefix(&mut snap);
        assert_eq!(snap.ped_count, 0);
        assert_eq!(snap.veh_count, 0);
        assert_eq!(snap.peds[2].active, 0);
        assert_eq!(snap.vehs[1].active, 0);

        // 3. `SESSION_RESET` despawn is deferred to `MigrationController` (never destroys live mirrors early).
        let mut dmg = crate::veh_damage::VehDamageLedger::default();
        wp.promoted.insert(99, 1000.0);
        unsafe { wp.on_despawn(true, 99, pop_despawn_reason::SESSION_RESET, None, &mut dmg, 1200.0) };
        assert!(wp.promoted.contains_key(&99));

        // 4. `PROMOTED_SHARED` on Owner retires `owner_id_to_veh` and suppresses re-publish cleanly.
        wp.owner_id_to_veh.insert(42, [0x101, 0]);
        unsafe { wp.on_despawn(true, 42, pop_despawn_reason::PROMOTED_SHARED, None, &mut dmg, 1500.0) };
        assert!(!wp.owner_veh_ids.contains_key(&[0x101, 0]));
        assert!(wp.owner_promoted_vehs.contains_key(&[0x101, 0]));

        // 5. `clear_owner_state` wipes `owner_published_vehs` / `owner_published_peds` so `Owner -> Mirror`
        //    or `Owner -> Solo -> Mirror` never leaves old entities immune to `sweep_ambient`.
        wp.owner_published_vehs.push([0x303, 0]);
        wp.owner_published_peds.push([0x404, 0]);
        wp.owner_published_foot_peds = 1;
        assert!(wp.has_owner_state());
        wp.clear_owner_state();
        assert!(!wp.has_owner_state());
        assert!(wp.owner_published_vehs.is_empty());
        assert!(wp.owner_published_peds.is_empty());
        assert_eq!(wp.owner_published_foot_peds, 0);

        // 6. `release_all` queues sky-parked dormant pool entities for paced eviction (no bulk burst)
        //    and wipes any remaining owner published lists cleanly.
        wp.owner_published_vehs.push([0x505, 0]);
        wp.pool.park_veh(DormantEntity {
            record: 0x2000_0000,
            id: [0x606, 1],
            model_hash: 0x1010,
            kind_code: PopVehKind::Ambient as u8,
            is_vehicle: true,
            parked_at_ms: 1_000.0,
        });
        assert_eq!(wp.pool.dormant_veh_count(), 1);
        unsafe { wp.release_all(None, false, &[], &mut dmg) };
        assert_eq!(wp.pool.dormant_veh_count(), 0);
        assert_eq!(wp.pool.pending_evictions(), 1, "dormant entities drain paced via poll_next_destroy");
        assert!(!wp.has_owner_state());
    }
}
