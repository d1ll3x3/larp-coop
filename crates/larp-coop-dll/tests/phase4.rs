//! Phase 4 Open-World Population, Street Vehicle Flagging & Smoother integration tests
//! exercising `larp_coop::pool` pure steering, retask deadbands, and parked/occupied
//! street vehicle discovery invariants on both Linux and Windows.

use coop_proto::{VehicleKind, vflag};
use larp_coop::pool::{
    DormantEntity, EntityRecyclePool, NEARBY_UNBOUND_VEH_RANGE_M, POP_PED_GOAL_DEADBAND_M, PopPedInput, PopPedPlan, PopPedSmoother,
    PopVehInput, PopVehPlan, PopVehSmoother, min_anchor_distance, street_vehicle_flags,
};
use larp_coop::vehicle::RotationPlan;

#[test]
fn parked_vs_occupied_street_vehicles_and_multi_anchor_bot_visibility() {
    // 1. Empty parked street vehicle: engine OFF, handbrake ON (distinguishable by Test Bot).
    let parked = street_vehicle_flags(false, false, 0.0, 0.0, false);
    assert_eq!(parked & vflag::ENGINE_ON, 0, "empty parked car must keep ENGINE_ON cleared");
    assert_ne!(parked & vflag::HANDBRAKE, 0, "empty stationary car must engage HANDBRAKE");
    assert_eq!(parked & vflag::MISSION_LOCKED, 0);

    // 2. Empty rolling vehicle (>= 0.5 m/s): engine OFF, handbrake OFF.
    let coasting = street_vehicle_flags(false, false, 0.0, 1.2, false);
    assert_eq!(coasting & vflag::ENGINE_ON, 0);
    assert_eq!(coasting & vflag::HANDBRAKE, 0);

    // 3. Occupied street traffic vehicle: engine ON, brake lights reflected, handbrake OFF.
    let traffic = street_vehicle_flags(true, false, 0.4, 9.5, false);
    assert_ne!(traffic & vflag::ENGINE_ON, 0);
    assert_ne!(traffic & vflag::BRAKE_LIGHTS, 0);
    assert_eq!(traffic & vflag::HANDBRAKE, 0);

    // 4. Police unit with active siren (even without driver): engine ON + SIRENS + POLICE_UNIT.
    let police = street_vehicle_flags(false, true, 0.0, 0.0, false);
    assert_ne!(police & vflag::ENGINE_ON, 0);
    assert_ne!(police & vflag::SIRENS, 0);
    assert_ne!(police & vflag::POLICE_UNIT, 0);

    // 5. Distant Bot stand-in (115 m from local player) discovers street cars within 80 m of Bot.
    let local_me = [10.0, 20.0, 5.0];
    let bot_stand_in = [125.0, 20.0, 5.0];
    let anchors = [local_me, bot_stand_in];
    let street_car_near_bot = [150.0, 24.0, 5.0];
    let d = min_anchor_distance(street_car_near_bot, &anchors).expect("anchor distance");
    assert!(d <= NEARBY_UNBOUND_VEH_RANGE_M, "car 25.3 m from Bot is within 80 m scan range (d={d})");

    // 6. Dormant pooled entities parked underground are identified and excluded from street scans.
    let mut pool = EntityRecyclePool::default();
    pool.park_veh(DormantEntity {
        record: 0x2_0001,
        id: [77, 1],
        model_hash: 0x1234_5678,
        kind_code: 0,
        is_vehicle: true,
        parked_at_ms: 1_000.0,
    });
    assert!(pool.is_dormant([77, 1]));
    assert!(!pool.is_dormant([88, 1]));
}

#[test]
fn ped_smoother_enforces_goal_deadband_and_single_stand_still_without_stutter() {
    let mut sm = PopPedSmoother::default();

    // Initial walk order issues TaskGoStraightToCoord once.
    let p0 = sm.step(PopPedInput {
        slot_pos: [0.0, 0.0, 0.0],
        slot_vel: [0.0, 0.6, 0.0],
        slot_heading: 0.0,
        in_vehicle: false,
        aggressive: false,
        fleeing: false,
        here: [0.0, -0.2, 0.0],
        cur_heading: 0.0,
        now_ms: 1_000.0,
    });
    assert!(matches!(p0, PopPedPlan::Move { blend_ratio: 1.0, retask: true, .. }));

    // Even after 600 ms (> 500 ms retask timer), if projected walk target moved < 0.55 m and speed tier
    // is unchanged, TaskGoStraightToCoord is NOT re-issued (preventing locomotion blend reset stutter).
    let p1 = sm.step(PopPedInput {
        slot_pos: [0.0, 0.35, 0.0], // < POP_PED_GOAL_DEADBAND_M (0.55 m)
        slot_vel: [0.0, 0.6, 0.0],
        slot_heading: 0.0,
        in_vehicle: false,
        aggressive: false,
        fleeing: false,
        here: [0.0, 0.15, 0.0],
        cur_heading: 0.0,
        now_ms: 1_600.0,
    });
    const { assert!(POP_PED_GOAL_DEADBAND_M >= 0.55 - 1e-5) };
    assert!(
        matches!(p1, PopPedPlan::Move { blend_ratio: 1.0, retask: false, .. }),
        "projected target shift < 0.55 m must not retask: {p1:?}"
    );

    // Once projected walk target advances >= 0.55 m (at +750 ms), retask fires cleanly.
    let p2 = sm.step(PopPedInput {
        slot_pos: [0.0, 0.70, 0.0],
        slot_vel: [0.0, 0.6, 0.0],
        slot_heading: 0.0,
        in_vehicle: false,
        aggressive: false,
        fleeing: false,
        here: [0.0, 0.50, 0.0],
        cur_heading: 0.0,
        now_ms: 1_750.0,
    });
    assert!(matches!(p2, PopPedPlan::Move { blend_ratio: 1.0, retask: true, .. }));

    // Stopping issues StandStill once, then Hold across subsequent 750 ms+ intervals (zero StandStill spam).
    let s0 = sm.step(PopPedInput {
        slot_pos: [0.0, 1.0, 0.0],
        slot_vel: [0.0, 0.0, 0.0],
        slot_heading: 0.5,
        in_vehicle: false,
        aggressive: false,
        fleeing: false,
        here: [0.0, 0.85, 0.0],
        cur_heading: 0.5,
        now_ms: 2_500.0,
    });
    assert!(matches!(s0, PopPedPlan::StandStill { .. }));
    for dt in [250.0, 750.0, 1_500.0, 2_250.0] {
        let sh = sm.step(PopPedInput {
            slot_pos: [0.0, 1.0, 0.0],
            slot_vel: [0.0, 0.0, 0.0],
            slot_heading: 0.5,
            in_vehicle: false,
            aggressive: false,
            fleeing: false,
            here: [0.0, 0.85, 0.0],
            cur_heading: 0.5,
            now_ms: 2_500.0 + dt,
        });
        assert_eq!(sh, PopPedPlan::Hold, "must hold without re-issuing StandStill at +{dt} ms");
    }
}

#[test]
fn veh_smoother_softens_micro_error_cruising_keeps_strong_catchup_and_rides_boat_waves() {
    // 1. Small horizontal error (< 0.25 m) at cruising speed (> 1.0 m/s) applies softened pull,
    //    whereas large lag (> 0.80 m) applies full catch-up pull.
    let mut sm_micro = PopVehSmoother::default();
    let micro = sm_micro.step(PopVehInput {
        kind: VehicleKind::Ground,
        slot_pos: [0.0, 0.22, 5.0], // 0.22 m (< 0.25 m)
        slot_vel: [0.0, 12.0, 0.0],
        slot_rot: [0.0, 0.0, 0.0],
        slot_steer_i8: 0,
        here: [0.0, 0.0, 5.0],
        cur_vel: [0.0, 12.0, -0.15],
        cur_rot: [0.0, 0.0, 0.01],
        on_ground: true,
        now_ms: 1_000.0,
    });
    let mut sm_far = PopVehSmoother::default();
    let far_catchup = sm_far.step(PopVehInput {
        kind: VehicleKind::Ground,
        slot_pos: [0.0, 2.0, 5.0], // 2.0 m (> 0.80 m)
        slot_vel: [0.0, 12.0, 0.0],
        slot_rot: [0.0, 0.0, 0.0],
        slot_steer_i8: 0,
        here: [0.0, 0.0, 5.0],
        cur_vel: [0.0, 12.0, -0.15],
        cur_rot: [0.0, 0.0, 0.01],
        on_ground: true,
        now_ms: 1_000.0,
    });
    match (micro, far_catchup) {
        (
            PopVehPlan::Drive { velocity: v_micro, rotation: r_micro, .. },
            PopVehPlan::Drive { velocity: v_far, .. },
        ) => {
            assert_eq!(r_micro, RotationPlan::Nothing);
            assert!(v_micro[1] > 12.0 && v_micro[1] < 12.03, "gentle micro-error pull: {}", v_micro[1]);
            assert!(v_far[1] > 12.7, "strong catch-up pull above 0.8 m: {}", v_far[1]);
            assert!((v_micro[2] - (-0.15)).abs() < 1e-5);
        }
        other => panic!("expected Drive plans, got {other:?}"),
    }

    // 2. Boat wave allowance: |err_z| < 0.75 m preserves natural wave vertical velocity.
    let mut boat_sm = PopVehSmoother::default();
    let boat_plan = boat_sm.step(PopVehInput {
        kind: VehicleKind::Boat,
        slot_pos: [10.0, 30.0, 0.60],
        slot_vel: [0.0, 9.0, 0.0],
        slot_rot: [0.02, -0.01, 0.0],
        slot_steer_i8: 0,
        here: [10.0, 29.8, 0.0], // dz = 0.60 m < 0.75 m
        cur_vel: [0.0, 9.0, -0.33],
        cur_rot: [0.02, -0.01, 0.0],
        on_ground: false,
        now_ms: 2_000.0,
    });
    match boat_plan {
        PopVehPlan::Drive { velocity, .. } => {
            assert!((velocity[2] - (-0.33)).abs() < 1e-5, "boat wave vz must not be slammed: {}", velocity[2]);
        }
        other => panic!("expected boat Drive, got {other:?}"),
    }
}
