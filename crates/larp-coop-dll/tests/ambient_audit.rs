//! Pure offline regression & performance tests for Phase 4 ambient sweeping,
//! entity protection, Owner-return restoration, and live-vs-peak pool telemetry.
//!
//! Directly drives the production pure helpers in `larp_coop::pool`,
//! `larp_coop::health`, `larp_coop::shield`, and `larp_coop::layout` against a
//! faithful deterministic world harness reproducing the Dec 15 `2.0.0-alpha.56`
//! anomalies before vs. after the localized Option A hardening.

use coop_ipc::{POOL_PCT_UNKNOWN, ZoneControlState};
use larp_coop::health::{ENGINE_PED_CAP, ENGINE_SCRIPT_VEH_CAP, PoolSample, SessionHealth};
use larp_coop::layout::{DestroyRoute, destroy_route};
use larp_coop::native::Entity;
use larp_coop::pool::{
    AMBIENT_SWEEP_ASK_GUARD_M, AMBIENT_SWEEP_EVERY_MS, AMBIENT_SWEEP_MAX_PER_PASS, AMBIENT_SWEEP_RANGE_M,
    AMBIENT_TRANSITION_HOLD_MS, AmbientSuppressionGate, AmbientSweepTracker, DORMANT_TTL_MS, DestroyOutcome, DestroyReadiness,
    DormantEntity, EntityRecyclePool, HealthGate, POP_EVICT_EARLY_PCT, POP_WATERMARK_HALT_PCT, SweepEntityKey, SweepPassCounts,
    SweepTotals, SweepTrackKind, ambient_sweep_due, can_sweep_ambient_occupant, can_sweep_ambient_ped, can_sweep_ambient_vehicle,
    is_ambient_population, is_same_cell_owner_promotion, owner_density_multiplier, owner_ped_density_multiplier,
    owner_ped_density_with_pressure, reserved_foot_ped_quota, should_run_ambient_sweep, should_suppress_local_ambient,
    should_suppress_local_cops,
};
use larp_coop::shield;
use larp_coop::walk::{Vec3, far};

const ORPHAN_ASK_MATCH_M: f32 = 18.0;
const ORPHAN_ASK_TTL_MS: f64 = 6_000.0;
const SWEEP_MAX_SEATS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DestroyBehavior {
    Immediate,
    Deferred { passes_to_free: u8 },
    AlreadyPendingEngine,
    NotDestroyable,
}

#[derive(Debug, Clone)]
struct SimPed {
    record: usize,
    id: Entity,
    entity_num: u32,
    pos: Vec3,
    pop_type: u32,
    is_player: bool,
    is_mission_entity: bool,
    in_vehicle: bool,
    destroy_behavior: DestroyBehavior,
    pending_passes_left: Option<u8>,
    marked_mission_calls: u32,
    alive: bool,
}

#[derive(Debug, Clone)]
struct SimVeh {
    record: usize,
    id: Entity,
    entity_num: u32,
    model: u64,
    pos: Vec3,
    pop_type: u32,
    is_mission_entity: bool,
    occupants: Vec<Entity>,
    destroy_behavior: DestroyBehavior,
    pending_passes_left: Option<u8>,
    marked_mission_calls: u32,
    alive: bool,
}

struct SweepContext<'a> {
    me: Entity,
    center: Vec3,
    in_mission: bool,
    protected_peds: &'a [Entity],
    mirror_peds: &'a [Entity],
    owner_published_peds: &'a [Entity],
    hands_off: &'a [Entity],
    last_local_veh: Option<Entity>,
    mirror_vehs: &'a [Entity],
    owner_published_vehs: &'a [Entity],
    pending_asks: &'a [(u64, Vec3)],
    orphaned_asks: &'a [(u64, Vec3, f64)],
    now_ms: f64,
}

#[derive(Debug, Default)]
struct RunMetrics {
    passes: u32,
    totals: SweepTotals,
    ffi_calls: u64,
    mission_marks_on_non_destroyable: u32,
    mission_marks_on_pending: u32,
    unique_freed: Vec<Entity>,
}

impl RunMetrics {
    fn mark_freed(&mut self, id: Entity) {
        if !self.unique_freed.contains(&id) {
            self.unique_freed.push(id);
        }
    }
}

fn sim_readiness(entity_num: u32, behavior: DestroyBehavior, pending_passes_left: Option<u8>) -> DestroyReadiness {
    if matches!(destroy_route(entity_num), DestroyRoute::Unsupported) {
        return DestroyReadiness::NotDestroyable;
    }
    if pending_passes_left.is_some() || matches!(behavior, DestroyBehavior::AlreadyPendingEngine) {
        return DestroyReadiness::AlreadyPending;
    }
    match behavior {
        DestroyBehavior::Immediate | DestroyBehavior::Deferred { .. } => DestroyReadiness::Ready,
        DestroyBehavior::AlreadyPendingEngine => DestroyReadiness::AlreadyPending,
        DestroyBehavior::NotDestroyable => DestroyReadiness::NotDestroyable,
    }
}

fn sim_destroy_checked(
    entity_num: u32,
    behavior: DestroyBehavior,
    pending_passes_left: &mut Option<u8>,
    alive: &mut bool,
) -> DestroyOutcome {
    match sim_readiness(entity_num, behavior, *pending_passes_left) {
        DestroyReadiness::AlreadyPending => DestroyOutcome::AlreadyPending,
        DestroyReadiness::NotDestroyable => DestroyOutcome::NotDestroyable,
        DestroyReadiness::Ready => match behavior {
            DestroyBehavior::Immediate => {
                *alive = false;
                DestroyOutcome::Queued
            }
            DestroyBehavior::Deferred { passes_to_free } => {
                *pending_passes_left = Some(passes_to_free);
                DestroyOutcome::Queued
            }
            DestroyBehavior::AlreadyPendingEngine => DestroyOutcome::AlreadyPending,
            DestroyBehavior::NotDestroyable => DestroyOutcome::NotDestroyable,
        },
    }
}

fn advance_deferred_deletes(vehs: &mut [SimVeh], peds: &mut [SimPed], metrics: &mut RunMetrics) {
    for v in vehs.iter_mut() {
        if let Some(left) = v.pending_passes_left.as_mut() {
            if *left <= 1 {
                v.alive = false;
                v.pending_passes_left = None;
                metrics.mark_freed(v.id);
            } else {
                *left -= 1;
            }
        }
    }
    for p in peds.iter_mut() {
        if let Some(left) = p.pending_passes_left.as_mut() {
            if *left <= 1 {
                p.alive = false;
                p.pending_passes_left = None;
                metrics.mark_freed(p.id);
            } else {
                *left -= 1;
            }
        }
    }
}

/// Executes one sweep pass mirroring the hardened `win/world.rs::sweep_ambient` path using
/// the real production `AmbientSweepTracker` and `can_sweep_ambient_*` policies.
fn run_hardened_sweep_pass(
    vehs: &mut [SimVeh],
    peds: &mut [SimPed],
    pool: &EntityRecyclePool,
    tracker: &mut AmbientSweepTracker,
    ctx: &SweepContext<'_>,
    metrics: &mut RunMetrics,
) -> SweepPassCounts {
    metrics.passes += 1;
    let mut budget = AMBIENT_SWEEP_MAX_PER_PASS;
    let mut pass = SweepPassCounts::default();
    tracker.begin_pass();
    let mut scanned_peds = false;
    let is_protected_ped = |p: Entity| {
        p == ctx.me
            || ctx.protected_peds.contains(&p)
            || ctx.mirror_peds.contains(&p)
            || ctx.owner_published_peds.contains(&p)
    };

    // 1. Vehicles nearest-first.
    let mut veh_cands: Vec<(f32, usize, SweepEntityKey, bool)> = Vec::new();
    for (idx, v) in vehs.iter().enumerate() {
        if !v.alive {
            continue;
        }
        let key = (v.record, v.entity_num);
        if tracker.observe_tracked_veh(key).is_some() {
            pass.redundant_skipped = pass.redundant_skipped.saturating_add(1);
            continue;
        }
        metrics.ffi_calls += 3; // script_id + exists + coords
        if ctx.hands_off.contains(&v.id)
            || ctx.last_local_veh == Some(v.id)
            || ctx.mirror_vehs.contains(&v.id)
            || ctx.owner_published_vehs.contains(&v.id)
            || pool.is_dormant(v.id)
        {
            continue;
        }
        let d = far(v.pos, ctx.center);
        if d > AMBIENT_SWEEP_RANGE_M {
            continue;
        }
        if ctx.pending_asks.iter().any(|&(m, at)| m == v.model && far(v.pos, at) < AMBIENT_SWEEP_ASK_GUARD_M) {
            continue;
        }
        let is_orphan_ask = ctx
            .orphaned_asks
            .iter()
            .any(|&(om, oat, at_ms)| ctx.now_ms - at_ms < ORPHAN_ASK_TTL_MS && om == v.model && far(v.pos, oat) < ORPHAN_ASK_MATCH_M);
        veh_cands.push((d, idx, key, is_orphan_ask));
    }
    veh_cands.sort_by(|a, b| a.0.total_cmp(&b.0));

    for (_, vidx, veh_key, is_orphan_ask) in veh_cands {
        if budget == 0 {
            break;
        }
        if !vehs[vidx].alive {
            continue;
        }
        metrics.ffi_calls += 2; // exists + pop_type
        let veh_pop = vehs[vidx].pop_type;
        let veh_mission = ctx.in_mission && vehs[vidx].is_mission_entity;
        if !can_sweep_ambient_vehicle(veh_pop, ctx.in_mission, veh_mission, is_orphan_ask, false) {
            continue;
        }
        match sim_readiness(vehs[vidx].entity_num, vehs[vidx].destroy_behavior, vehs[vidx].pending_passes_left) {
            DestroyReadiness::Ready => {}
            DestroyReadiness::AlreadyPending => {
                tracker.track_veh(veh_key, SweepTrackKind::AlreadyPending);
                pass.already_pending = pass.already_pending.saturating_add(1);
                continue;
            }
            DestroyReadiness::NotDestroyable => {
                tracker.track_veh(veh_key, SweepTrackKind::NotDestroyable);
                pass.not_destroyable = pass.not_destroyable.saturating_add(1);
                continue;
            }
        }
        metrics.ffi_calls += (1 + SWEEP_MAX_SEATS) as u64;
        let mut ready_occupants: Vec<(usize, SweepEntityKey)> = Vec::new();
        let mut seen_occupants: Vec<Entity> = Vec::new();
        let mut keep = false;
        let occ_ids = vehs[vidx].occupants.clone();
        for occ in occ_ids {
            let Some(pidx) = peds.iter().position(|p| p.alive && p.id == occ) else {
                continue;
            };
            if seen_occupants.contains(&occ) {
                continue;
            }
            seen_occupants.push(occ);
            let op = &peds[pidx];
            let occ_mission = ctx.in_mission && op.is_mission_entity;
            if !can_sweep_ambient_occupant(is_protected_ped(op.id), op.is_player, op.pop_type, ctx.in_mission, occ_mission) {
                keep = true;
                break;
            }
            let occ_key = (op.record, op.entity_num);
            match tracker.observe_tracked_ped(occ_key) {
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
            match sim_readiness(op.entity_num, op.destroy_behavior, op.pending_passes_left) {
                DestroyReadiness::Ready => ready_occupants.push((pidx, occ_key)),
                DestroyReadiness::AlreadyPending => {
                    tracker.track_ped(occ_key, SweepTrackKind::AlreadyPending);
                    pass.already_pending = pass.already_pending.saturating_add(1);
                }
                DestroyReadiness::NotDestroyable => {
                    tracker.track_ped(occ_key, SweepTrackKind::NotDestroyable);
                    pass.not_destroyable = pass.not_destroyable.saturating_add(1);
                    keep = true;
                    break;
                }
            }
        }
        if !keep && !can_sweep_ambient_vehicle(veh_pop, ctx.in_mission, veh_mission, is_orphan_ask, !seen_occupants.is_empty()) {
            keep = true;
        }
        if keep || ready_occupants.len() + 1 > budget {
            continue;
        }
        for (pidx, occ_key) in ready_occupants {
            let p = &mut peds[pidx];
            p.is_mission_entity = true;
            p.marked_mission_calls += 1;
            pass.attempted = pass.attempted.saturating_add(1);
            metrics.ffi_calls += 2;
            match sim_destroy_checked(p.entity_num, p.destroy_behavior, &mut p.pending_passes_left, &mut p.alive) {
                DestroyOutcome::Queued => {
                    tracker.track_ped(occ_key, SweepTrackKind::Queued);
                    budget -= 1;
                    pass.queued = pass.queued.saturating_add(1);
                    if !p.alive {
                        metrics.mark_freed(p.id);
                    }
                }
                DestroyOutcome::AlreadyPending => {
                    tracker.track_ped(occ_key, SweepTrackKind::AlreadyPending);
                    pass.already_pending = pass.already_pending.saturating_add(1);
                    metrics.mission_marks_on_pending += 1;
                }
                DestroyOutcome::NotDestroyable => {
                    tracker.track_ped(occ_key, SweepTrackKind::NotDestroyable);
                    pass.not_destroyable = pass.not_destroyable.saturating_add(1);
                    metrics.mission_marks_on_non_destroyable += 1;
                }
            }
        }
        let v = &mut vehs[vidx];
        v.is_mission_entity = true;
        v.marked_mission_calls += 1;
        pass.attempted = pass.attempted.saturating_add(1);
        metrics.ffi_calls += 2;
        match sim_destroy_checked(v.entity_num, v.destroy_behavior, &mut v.pending_passes_left, &mut v.alive) {
            DestroyOutcome::Queued => {
                tracker.track_veh(veh_key, SweepTrackKind::Queued);
                budget -= 1;
                pass.queued = pass.queued.saturating_add(1);
                if !v.alive {
                    metrics.mark_freed(v.id);
                }
            }
            DestroyOutcome::AlreadyPending => {
                tracker.track_veh(veh_key, SweepTrackKind::AlreadyPending);
                pass.already_pending = pass.already_pending.saturating_add(1);
                metrics.mission_marks_on_pending += 1;
            }
            DestroyOutcome::NotDestroyable => {
                tracker.track_veh(veh_key, SweepTrackKind::NotDestroyable);
                pass.not_destroyable = pass.not_destroyable.saturating_add(1);
                metrics.mission_marks_on_non_destroyable += 1;
            }
        }
    }

    // 2. On-foot peds nearest-first.
    if budget > 0 {
        scanned_peds = true;
        let mut ped_cands: Vec<(f32, usize, SweepEntityKey)> = Vec::new();
        for (idx, p) in peds.iter().enumerate() {
            if !p.alive {
                continue;
            }
            let key = (p.record, p.entity_num);
            if tracker.observe_tracked_ped(key).is_some() {
                pass.redundant_skipped = pass.redundant_skipped.saturating_add(1);
                continue;
            }
            metrics.ffi_calls += 3;
            if is_protected_ped(p.id) || pool.is_dormant(p.id) {
                continue;
            }
            let d = far(p.pos, ctx.center);
            if d > AMBIENT_SWEEP_RANGE_M {
                continue;
            }
            ped_cands.push((d, idx, key));
        }
        ped_cands.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (_, pidx, ped_key) in ped_cands {
            if budget == 0 {
                break;
            }
            let p = &mut peds[pidx];
            if !p.alive {
                continue;
            }
            metrics.ffi_calls += 4;
            let is_mission = ctx.in_mission && p.is_mission_entity;
            if !can_sweep_ambient_ped(is_protected_ped(p.id), p.is_player, p.pop_type, ctx.in_mission, is_mission, p.in_vehicle) {
                continue;
            }
            match sim_readiness(p.entity_num, p.destroy_behavior, p.pending_passes_left) {
                DestroyReadiness::Ready => {}
                DestroyReadiness::AlreadyPending => {
                    tracker.track_ped(ped_key, SweepTrackKind::AlreadyPending);
                    pass.already_pending = pass.already_pending.saturating_add(1);
                    continue;
                }
                DestroyReadiness::NotDestroyable => {
                    tracker.track_ped(ped_key, SweepTrackKind::NotDestroyable);
                    pass.not_destroyable = pass.not_destroyable.saturating_add(1);
                    continue;
                }
            }
            p.is_mission_entity = true;
            p.marked_mission_calls += 1;
            pass.attempted = pass.attempted.saturating_add(1);
            metrics.ffi_calls += 2;
            match sim_destroy_checked(p.entity_num, p.destroy_behavior, &mut p.pending_passes_left, &mut p.alive) {
                DestroyOutcome::Queued => {
                    tracker.track_ped(ped_key, SweepTrackKind::Queued);
                    budget -= 1;
                    pass.queued = pass.queued.saturating_add(1);
                    if !p.alive {
                        metrics.mark_freed(p.id);
                    }
                }
                DestroyOutcome::AlreadyPending => {
                    tracker.track_ped(ped_key, SweepTrackKind::AlreadyPending);
                    pass.already_pending = pass.already_pending.saturating_add(1);
                    metrics.mission_marks_on_pending += 1;
                }
                DestroyOutcome::NotDestroyable => {
                    tracker.track_ped(ped_key, SweepTrackKind::NotDestroyable);
                    pass.not_destroyable = pass.not_destroyable.saturating_add(1);
                    metrics.mission_marks_on_non_destroyable += 1;
                }
            }
        }
    }

    tracker.finish_pass(true, scanned_peds);
    metrics.totals.record_pass(pass);
    pass
}

fn make_ped(slot: u64, dist_m: f32, behavior: DestroyBehavior) -> SimPed {
    SimPed {
        record: 0x20_0000 + (slot as usize) * 0x200,
        id: [slot, 1],
        entity_num: 0x0006_0000 | (slot as u32 & 0xffff),
        pos: [dist_m, 0.0, 5.0],
        pop_type: 6,
        is_player: false,
        is_mission_entity: false,
        in_vehicle: false,
        destroy_behavior: behavior,
        pending_passes_left: None,
        marked_mission_calls: 0,
        alive: true,
    }
}

fn make_veh(slot: u64, model: u64, dist_m: f32, behavior: DestroyBehavior) -> SimVeh {
    SimVeh {
        record: 0x10_0000 + (slot as usize) * 0x100,
        id: [slot, 2],
        entity_num: 0x0004_0000 | (slot as u32 & 0xffff),
        model,
        pos: [dist_m, 0.0, 5.0],
        pop_type: 4,
        is_mission_entity: false,
        occupants: Vec::new(),
        destroy_behavior: behavior,
        pending_passes_left: None,
        marked_mission_calls: 0,
        alive: true,
    }
}

#[test]
fn protection_regression_preserves_players_protagonists_shared_and_mission_entities() {
    let me: Entity = [1, 1];
    let stand_in: Entity = [2, 1];
    let parked_orig_protagonist: Entity = [3, 1];
    let dedup_companion: Entity = [4, 1];
    let mirrored_ped: Entity = [5, 1];
    let owner_published_ped: Entity = [6, 1];
    let story_occ_near_orphan: Entity = [7, 1];
    let unremovable_occ: Entity = [8, 1];
    let normal_occ: Entity = [9, 1];

    let shared_veh: Entity = [10, 2];
    let local_veh: Entity = [11, 2];
    let entering_veh: Entity = [12, 2];
    let last_local_veh: Entity = [13, 2];
    let mirrored_veh: Entity = [14, 2];
    let dormant_veh: Entity = [15, 2];
    let pending_ask_veh: Entity = [16, 2];
    let stand_in_car: Entity = [17, 2];
    let owner_published_car: Entity = [18, 2];
    let mission_veh_near_orphan: Entity = [19, 2];
    let permanent_veh_near_orphan: Entity = [20, 2];
    let occupied_script_veh_near_orphan: Entity = [21, 2];
    let empty_orphan_ask_shell: Entity = [22, 2];
    let veh_with_unremovable_occ: Entity = [23, 2];
    let normal_ambient_car: Entity = [24, 2];

    let mut pool = EntityRecyclePool::default();
    pool.park_veh(DormantEntity {
        record: 0x10_0f00,
        id: dormant_veh,
        model_hash: 0x9999,
        kind_code: 0,
        is_vehicle: true,
        parked_at_ms: 1_000.0,
    });

    let mut vehs = vec![
        make_veh(shared_veh[0], 0x101, 10.0, DestroyBehavior::Immediate),
        make_veh(local_veh[0], 0x102, 5.0, DestroyBehavior::Immediate),
        make_veh(entering_veh[0], 0x103, 6.0, DestroyBehavior::Immediate),
        make_veh(last_local_veh[0], 0x104, 7.0, DestroyBehavior::Immediate),
        make_veh(mirrored_veh[0], 0x105, 12.0, DestroyBehavior::Immediate),
        make_veh(dormant_veh[0], 0x9999, 15.0, DestroyBehavior::Immediate),
        make_veh(pending_ask_veh[0], 0x2222, 20.0, DestroyBehavior::Immediate),
        SimVeh { occupants: vec![stand_in], ..make_veh(stand_in_car[0], 0x3333, 18.0, DestroyBehavior::Immediate) },
        make_veh(owner_published_car[0], 0x5555, 22.0, DestroyBehavior::Immediate),
        // Non-ambient / story / occupied vehicles within 18 m of an orphaned mirror ask (model 0x4444):
        SimVeh {
            pop_type: 8,
            is_mission_entity: true,
            occupants: vec![story_occ_near_orphan],
            ..make_veh(mission_veh_near_orphan[0], 0x4444, 24.0, DestroyBehavior::Immediate)
        },
        SimVeh {
            pop_type: 7, // POPTYPE_PERMANENT story vehicle
            ..make_veh(permanent_veh_near_orphan[0], 0x4444, 25.0, DestroyBehavior::Immediate)
        },
        SimVeh {
            pop_type: 8,
            occupants: vec![normal_occ],
            ..make_veh(occupied_script_veh_near_orphan[0], 0x4444, 26.0, DestroyBehavior::Immediate)
        },
        // Genuine empty cancelled VehicleAsk shell (pop_type 8, 0 occupants, !in_mission): MAY be reaped!
        SimVeh {
            pop_type: 8,
            ..make_veh(empty_orphan_ask_shell[0], 0x4444, 27.0, DestroyBehavior::Immediate)
        },
        // Ambient car carrying a NotDestroyable occupant: must NOT be destroyed under the occupant!
        SimVeh {
            occupants: vec![unremovable_occ],
            ..make_veh(veh_with_unremovable_occ[0], 0x6666, 28.0, DestroyBehavior::Immediate)
        },
        // Ordinary empty ambient car: cleanly swept.
        make_veh(normal_ambient_car[0], 0x7777, 29.0, DestroyBehavior::Immediate),
    ];

    let mut peds = vec![
        SimPed { id: me, pop_type: 7, is_player: true, ..make_ped(1, 0.0, DestroyBehavior::Immediate) },
        SimPed { id: stand_in, pop_type: 8, in_vehicle: true, ..make_ped(2, 18.0, DestroyBehavior::Immediate) },
        // Custom-swapped parked protagonist & dedup companion explicitly included in `protected_peds` even if pop_type == 6!
        SimPed { id: parked_orig_protagonist, pop_type: 6, ..make_ped(3, 12.0, DestroyBehavior::Immediate) },
        SimPed { id: dedup_companion, pop_type: 6, ..make_ped(4, 14.0, DestroyBehavior::Immediate) },
        SimPed { id: mirrored_ped, pop_type: 8, ..make_ped(5, 16.0, DestroyBehavior::Immediate) },
        SimPed { id: owner_published_ped, pop_type: 6, ..make_ped(6, 17.0, DestroyBehavior::Immediate) },
        SimPed {
            id: story_occ_near_orphan,
            pop_type: 7,
            is_mission_entity: true,
            in_vehicle: true,
            ..make_ped(7, 24.0, DestroyBehavior::Immediate)
        },
        SimPed { id: unremovable_occ, in_vehicle: true, ..make_ped(8, 28.0, DestroyBehavior::NotDestroyable) },
        SimPed { id: normal_occ, in_vehicle: true, ..make_ped(9, 26.0, DestroyBehavior::Immediate) },
    ];

    let hands_off = [shared_veh, local_veh, entering_veh, last_local_veh];
    let ctx = SweepContext {
        me,
        center: [0.0, 0.0, 5.0],
        in_mission: false,
        protected_peds: &[me, stand_in, parked_orig_protagonist, dedup_companion],
        mirror_peds: &[mirrored_ped],
        owner_published_peds: &[owner_published_ped],
        hands_off: &hands_off,
        last_local_veh: Some(last_local_veh),
        mirror_vehs: &[mirrored_veh],
        owner_published_vehs: &[owner_published_car],
        pending_asks: &[(0x2222, [20.0, 0.0, 5.0])],
        orphaned_asks: &[(0x4444, [25.0, 0.0, 5.0], 5_000.0)],
        now_ms: 6_000.0,
    };

    let mut tracker = AmbientSweepTracker::default();
    let mut metrics = RunMetrics::default();
    // Run 3 consecutive passes to verify tracked NotDestroyable occupant ALSO stays protected on Pass 2 & 3!
    for _ in 0..3 {
        run_hardened_sweep_pass(&mut vehs, &mut peds, &pool, &mut tracker, &ctx, &mut metrics);
    }

    for safe_vid in [
        shared_veh,
        local_veh,
        entering_veh,
        last_local_veh,
        mirrored_veh,
        dormant_veh,
        pending_ask_veh,
        stand_in_car,
        owner_published_car,
        mission_veh_near_orphan,
        permanent_veh_near_orphan,
        occupied_script_veh_near_orphan,
        veh_with_unremovable_occ,
    ] {
        assert!(
            vehs.iter().find(|v| v.id == safe_vid).unwrap().alive,
            "protected vehicle {safe_vid:?} must NEVER be swept"
        );
    }
    for safe_pid in [
        me,
        stand_in,
        parked_orig_protagonist,
        dedup_companion,
        mirrored_ped,
        owner_published_ped,
        story_occ_near_orphan,
        unremovable_occ,
        normal_occ,
    ] {
        assert!(
            peds.iter().find(|p| p.id == safe_pid).unwrap().alive,
            "protected ped {safe_pid:?} must NEVER be swept"
        );
    }

    // Only the empty orphaned VehicleAsk shell and the normal ambient car were queued once.
    assert!(!vehs.iter().find(|v| v.id == empty_orphan_ask_shell).unwrap().alive);
    assert!(!vehs.iter().find(|v| v.id == normal_ambient_car).unwrap().alive);
    assert_eq!(metrics.totals.queued, 2);
    assert_eq!(metrics.totals.not_destroyable, 1, "unremovable occupant recorded once");
    assert_eq!(
        metrics.totals.redundant_skipped, 5,
        "unremovable occupant deduped on pass-1 ped scan plus passes 2 & 3 (vehicle seat + ped scan)"
    );
    assert_eq!(
        peds.iter().find(|p| p.id == unremovable_occ).unwrap().marked_mission_calls,
        0,
        "unremovable occupant was NEVER pinned with SetEntityAsMissionEntity"
    );
    assert_eq!(
        vehs.iter().find(|v| v.id == veh_with_unremovable_occ).unwrap().marked_mission_calls,
        0,
        "vehicle carrying unremovable occupant was NEVER pinned with SetEntityAsMissionEntity"
    );

    // Slot-reuse safety: a brand-new ambient car allocated at the SAME record pointer with a new
    // generation/entity_num is NOT suppressed by the earlier tracked key and gets cleanly swept.
    let reused_record = vehs.iter().find(|v| v.id == normal_ambient_car).unwrap().record;
    vehs.push(SimVeh {
        record: reused_record,
        id: [99, 2],
        entity_num: 0x0104_0018, // new generation at same record slot
        ..make_veh(99, 0x8888, 30.0, DestroyBehavior::Immediate)
    });
    let pass4 = run_hardened_sweep_pass(&mut vehs, &mut peds, &pool, &mut tracker, &ctx, &mut metrics);
    assert_eq!(pass4.queued, 1, "reused pool slot with new entity_num must be swept normally");
    assert!(!vehs.iter().find(|v| v.id == [99, 2]).unwrap().alive);
}

#[test]
fn performance_and_dedup_regression_eliminates_redundant_attempts_and_mission_leaks() {
    let me: Entity = [1, 1];
    let pool = EntityRecyclePool::default();
    let tick_ms = 1_000.0 / 37.5; // Dec 15 observed 37.5 Hz script rate.
    let mirror_start_ms = 187_684.0;
    let owner_return_ms = 203_692.0; // 16.0 s Mirror -> same-cell Owner promotion!

    let mirror_zone = ZoneControlState { cell_x: 16, cell_y: 12, owner_id: 2, is_owner: 0, solo: 0, profile: 1, ..Default::default() };
    let owner_zone = ZoneControlState { cell_x: 16, cell_y: 12, owner_id: 1, is_owner: 1, solo: 0, profile: 1, ..Default::default() };

    // Populate a harsh stress world inside 280 m:
    // - 6 NotDestroyable vehicles + 10 NotDestroyable peds (null destroy comp / unsupported route)
    // - 6 AlreadyPending vehicles + 10 AlreadyPending peds (pending-destroy flag already set by engine)
    // - 40 Deferred vehicles + 120 Deferred peds (taking 2 sweep passes to free after enqueue)
    let mut vehs = Vec::new();
    let mut peds = vec![SimPed { id: me, pop_type: 7, is_player: true, ..make_ped(1, 0.0, DestroyBehavior::Immediate) }];
    for i in 0..6u64 {
        vehs.push(make_veh(100 + i, 0x1000, 15.0 + i as f32 * 4.0, DestroyBehavior::NotDestroyable));
    }
    for i in 0..6u64 {
        vehs.push(make_veh(200 + i, 0x1000, 40.0 + i as f32 * 4.0, DestroyBehavior::AlreadyPendingEngine));
    }
    for i in 0..40u64 {
        vehs.push(make_veh(300 + i, 0x1000, 70.0 + i as f32 * 4.5, DestroyBehavior::Deferred { passes_to_free: 2 }));
    }
    for i in 0..10u64 {
        peds.push(make_ped(400 + i, 10.0 + i as f32 * 3.0, DestroyBehavior::NotDestroyable));
    }
    for i in 0..10u64 {
        peds.push(make_ped(500 + i, 45.0 + i as f32 * 3.0, DestroyBehavior::AlreadyPendingEngine));
    }
    for i in 0..120u64 {
        peds.push(make_ped(600 + i, 80.0 + i as f32 * 1.5, DestroyBehavior::Deferred { passes_to_free: 2 }));
    }

    let mut gate = AmbientSuppressionGate::default();
    let mut tracker = AmbientSweepTracker::default();
    let mut last_zone = mirror_zone;
    let mut last_sweep = f64::MIN;
    let mut metrics = RunMetrics::default();
    let mut post_owner_sweeps = 0u32;
    let mut restored_at_ms = None;

    let mut now = mirror_start_ms;
    while now <= 207_500.0 {
        let is_owner = now >= owner_return_ms;
        let cur_zone = if is_owner { owner_zone } else { mirror_zone };
        let want_suppress = should_suppress_local_ambient(true, true, false, is_owner);
        let immediate_release = is_same_cell_owner_promotion(last_zone, cur_zone, true);
        let suppress = gate.step_with_release(true, want_suppress, immediate_release, now);
        if !suppress {
            if restored_at_ms.is_none() && is_owner {
                restored_at_ms = Some(now);
            }
            tracker.reset();
        } else if should_run_ambient_sweep(suppress, want_suppress, false) && ambient_sweep_due(last_sweep, now) {
            last_sweep = now;
            advance_deferred_deletes(&mut vehs, &mut peds, &mut metrics);
            let ctx = SweepContext {
                me,
                center: [0.0, 0.0, 5.0],
                in_mission: false,
                protected_peds: &[me],
                mirror_peds: &[],
                owner_published_peds: &[],
                hands_off: &[],
                last_local_veh: None,
                mirror_vehs: &[],
                owner_published_vehs: &[],
                pending_asks: &[],
                orphaned_asks: &[],
                now_ms: now,
            };
            let pass = run_hardened_sweep_pass(&mut vehs, &mut peds, &pool, &mut tracker, &ctx, &mut metrics);
            if is_owner {
                post_owner_sweeps += pass.queued + pass.attempted;
            }
        }
        last_zone = cur_zone;
        now += tick_ms;
    }

    // 1. Exact queued count matches the 40 + 120 = 160 genuinely destroyable entities (ZERO double-counting!).
    assert_eq!(metrics.totals.queued, 160, "each destroyable entity queued exactly once");
    assert_eq!(metrics.totals.attempted, 160, "zero wasted attempts on pending or non-destroyable records");
    assert_eq!(metrics.unique_freed.len(), 160, "all 160 deferred entities freed cleanly");

    // 2. Stubborn NotDestroyable (16) and AlreadyPending (16) entities are classified ONCE and deduped thereafter.
    assert_eq!(metrics.totals.not_destroyable, 16);
    assert_eq!(metrics.totals.already_pending, 16);
    assert!(
        metrics.totals.redundant_skipped > 3_000,
        "tracker intercepted >3,000 redundant per-pass inspections before FFI calls: {}",
        metrics.totals.redundant_skipped
    );

    // 3. ZERO mission-entity pins on any non-destroyable or already-pending entity!
    assert_eq!(metrics.mission_marks_on_non_destroyable, 0);
    assert_eq!(metrics.mission_marks_on_pending, 0);
    for v in vehs.iter().filter(|v| !matches!(v.destroy_behavior, DestroyBehavior::Deferred { .. })) {
        assert_eq!(v.marked_mission_calls, 0, "unremovable/pending vehicle never marked mission");
    }
    for p in peds.iter().filter(|p| !p.is_player && !matches!(p.destroy_behavior, DestroyBehavior::Deferred { .. })) {
        assert_eq!(p.marked_mission_calls, 0, "unremovable/pending ped never marked mission");
    }

    // 4. Same-cell Mirror -> Owner restores on the exact same tick (0 ms lag, 0 post-owner sweeps!).
    let restore_delay_ms = restored_at_ms.expect("restored on Owner return") - owner_return_ms;
    assert!(restore_delay_ms < tick_ms, "immediate same-cell Owner restore (got {restore_delay_ms:.1} ms)");
    assert_eq!(post_owner_sweeps, 0);

    // 5. FFI call efficiency: after initial 160-entity drain + 32 one-time classifications, steady-state
    //    passes spend 0 FFI calls on tracked stubborn entities!
    let avg_ffi_per_pass = metrics.ffi_calls / u64::from(metrics.passes);
    assert!(
        avg_ffi_per_pass < 60,
        "dedup keeps average FFI calls/pass under 60 even with 32 stubborn entities live: {avg_ffi_per_pass}"
    );
    eprintln!(
        "HARDENED_PERF: passes={} queued={} attempted={} pending={} not_destroyable={} redundant_skipped={} avg_ffi_per_pass={} restore_delay_ms={:.1}",
        metrics.passes,
        metrics.totals.queued,
        metrics.totals.attempted,
        metrics.totals.already_pending,
        metrics.totals.not_destroyable,
        metrics.totals.redundant_skipped,
        avg_ffi_per_pass,
        restore_delay_ms,
    );
}

#[test]
fn owner_transition_same_cell_vs_cross_cell_seam_and_cop_alignment() {
    let cell_a_mirror = ZoneControlState { cell_x: 16, cell_y: 12, owner_id: 2, is_owner: 0, solo: 0, profile: 1, ..Default::default() };
    let cell_a_owner = ZoneControlState { cell_x: 16, cell_y: 12, owner_id: 1, is_owner: 1, solo: 0, profile: 1, ..Default::default() };
    let cell_b_owner = ZoneControlState { cell_x: 17, cell_y: 12, owner_id: 1, is_owner: 1, solo: 0, profile: 1, ..Default::default() };

    // A. Same-cell Owner promotion (like Dec 15 `sim-owner -> false`):
    //    Road suppression, local cops, and sweeper all align at 0 ms!
    let mut gate_same = AmbientSuppressionGate::default();
    assert!(gate_same.step_with_release(true, true, false, 187_684.0));
    assert!(should_suppress_local_cops(true, true, false, false, 0));
    let immediate = is_same_cell_owner_promotion(cell_a_mirror, cell_a_owner, true);
    assert!(immediate);
    let sup_now = gate_same.step_with_release(true, false, immediate, 203_692.0);
    assert!(!sup_now, "same-cell Owner promotion restores ambient density at 0 ms");
    assert!(!should_suppress_local_cops(true, true, false, true, 0));
    assert!(!should_run_ambient_sweep(sup_now, false, false));

    // B. Cross-cell 128 m seam crossing (Cell A Mirror -> Cell B Owner):
    //    Road population keeps 3.5 s seam dwell, YET active sweeping stops immediately (0 sweeps)!
    let mut gate_seam = AmbientSuppressionGate::default();
    assert!(gate_seam.step_with_release(true, true, false, 187_684.0));
    let seam_immediate = is_same_cell_owner_promotion(cell_a_mirror, cell_b_owner, true);
    assert!(!seam_immediate);
    let mut sweeps_during_dwell = 0u32;
    let mut restored_at = None;
    let mut t = 203_692.0;
    let mut last_sweep = t - AMBIENT_SWEEP_EVERY_MS;
    while t <= 207_500.0 {
        let want_suppress = should_suppress_local_ambient(true, true, false, true);
        let sup = gate_seam.step_with_release(true, want_suppress, false, t);
        if !sup && restored_at.is_none() {
            restored_at = Some(t);
        }
        if should_run_ambient_sweep(sup, want_suppress, false) && ambient_sweep_due(last_sweep, t) {
            last_sweep = t;
            sweeps_during_dwell += 1;
        }
        t += 26.67;
    }
    let seam_delay = restored_at.expect("seam dwell eventually restores") - 203_692.0;
    assert!((AMBIENT_TRANSITION_HOLD_MS..AMBIENT_TRANSITION_HOLD_MS + 40.0).contains(&seam_delay));
    assert_eq!(sweeps_during_dwell, 0, "zero active sweeps while Owner during seam dwell");
}

#[test]
fn live_vs_peak_pool_health_and_owner_ped_pressure_throttle() {
    let mut health = SessionHealth::default();
    health.begin(23_681.0);

    // 1. Live peak at 546/600 (91%): BOTH peak and live warnings are active -> `[POOL_WARN]`.
    health.observe_pools(PoolSample {
        script_vehs: Some(7),
        pending_veh_reqs: Some(0),
        pending_veh_set: Some(0),
        ref_pool: Some((570, 1_000)),
        veh_pool: Some((371, 700)),
        ped_pool: Some((546, ENGINE_PED_CAP)),
        alloc_frag_pct: 4,
    });
    assert!(health.near_entity_ceiling());
    assert!(health.currently_near_entity_ceiling());
    let live_report = health.format_report("periodic", 143_696.0);
    assert!(live_report.contains("ped=546/600(cur 546,limit 600)"));
    assert!(live_report.ends_with(" [POOL_WARN]"));

    // At 91%, HealthGate halts Mirror spawns, shield blocks stand-ins, and Owner ped density drops to 0.0!
    let peak_pct = shield::pool_pct_byte(Some((546, ENGINE_PED_CAP)));
    assert_eq!(peak_pct, 91);
    assert!(!shield::pool_allows_spawn(Some((546, ENGINE_PED_CAP))));
    assert!(!HealthGate { ped_pool_pct: peak_pct, veh_pool_pct: 53, alloc_frag_pct: 4, alloc_list_ok: true }.allows_new_spawn());
    assert_eq!(owner_ped_density_with_pressure(11, reserved_foot_ped_quota(12), peak_pct), 0.0);

    // 2. Live occupancy recovers to 300/600 (50% < 65%):
    //    `currently_near_entity_ceiling()` clears -> `[POOL_WARN_PEAK]` + live `cur 300`,
    //    and Owner ped density returns to full native sidewalk multiplier (0.50 at 11/12).
    let live_pct = shield::pool_pct_byte(Some((300, ENGINE_PED_CAP)));
    assert_eq!(live_pct, 50);
    assert!(shield::pool_allows_spawn(Some((300, ENGINE_PED_CAP))));
    let live_gate = HealthGate { ped_pool_pct: live_pct, veh_pool_pct: 30, alloc_frag_pct: 4, alloc_list_ok: true };
    assert!(live_gate.allows_new_spawn());
    assert_eq!(owner_ped_density_with_pressure(11, reserved_foot_ped_quota(12), live_pct), 0.50);
    assert_eq!(owner_ped_density_with_pressure(11, reserved_foot_ped_quota(12), POP_EVICT_EARLY_PCT), 0.20);
    assert_eq!(owner_ped_density_with_pressure(0, reserved_foot_ped_quota(12), POP_WATERMARK_HALT_PCT), 0.0);
    assert_eq!(owner_ped_density_with_pressure(11, reserved_foot_ped_quota(12), POOL_PCT_UNKNOWN), owner_ped_density_multiplier(11, 6));
    assert_eq!(owner_density_multiplier(6, 6), 0.0);

    health.observe_pools(PoolSample {
        script_vehs: Some(11),
        pending_veh_reqs: Some(0),
        pending_veh_set: Some(0),
        ref_pool: Some((400, 1_000)),
        veh_pool: Some((210, 700)),
        ped_pool: Some((300, ENGINE_PED_CAP)),
        alloc_frag_pct: 4,
    });
    assert!(health.near_entity_ceiling());
    assert!(!health.currently_near_entity_ceiling());
    let final_report = health.format_report("final", 238_001.0);
    assert!(final_report.contains("ped=546/600(cur 300,limit 600)"));
    assert!(final_report.contains("veh=371/700(cur 210)"));
    assert!(final_report.contains("ref_pool=57%(cur 40%)"));
    assert!(final_report.contains("script_veh=11/100(cur 11,+0req)"));
    assert!(final_report.ends_with(" [POOL_WARN_PEAK]"));
    assert_eq!(ENGINE_SCRIPT_VEH_CAP, 100);

    // Dormant recycle pool still explains `script_veh` 7 -> 11 (+4 parked mirrored vehicles < 45 s TTL).
    let mut recycle = EntityRecyclePool::default();
    for i in 0..4u64 {
        recycle.park_veh(DormantEntity {
            record: 0x5_0000 + i as usize,
            id: [900 + i, 2],
            model_hash: 0x7000 + i,
            kind_code: 0,
            is_vehicle: true,
            parked_at_ms: 203_692.0,
        });
    }
    const {
        assert!(238_001.0 - 203_692.0 < DORMANT_TTL_MS);
    }
    assert!(recycle.poll_next_destroy(live_gate, 238_001.0).is_none());
    assert_eq!(recycle.dormant_veh_count(), 4);
    assert!(is_ambient_population(6));
}
