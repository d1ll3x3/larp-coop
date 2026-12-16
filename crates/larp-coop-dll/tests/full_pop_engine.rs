//! Independent DLL full-population engine tests (`2.0.0-beta.3`).
//!
//! Verifies strict separation of Full-Pool Census Registration (`640` peds / `768` vehs,
//! `> 192/96` & `> 255` `u16` counts + measurable overflow) from Safe Physical
//! Materialization (`VEHICLE_SCRIPT_COUNT <= 80/100` free roam / `<= 70/100` mission,
//! `PENDING_VEH_GUARD = 60`, `MAX_INFLIGHT_MODELS = 2`, `PED_POOL < 75%`), rotation
//! liveness, hysteresis priority replacement, dynamic recycle shrinking, authority
//! migration, and mission/shared protection.

use larp_coop::full_pop::{
    AdaptiveSpawnGate, CENSUS_MAX_PEDS, CENSUS_MAX_VEHS, FullPopFunnel, MigrationController,
    PhysicalPoolState, RegVehCandidate, RoleTransitionAction, VehPriorityBand, ZoneRoleMode,
    classify_ped_band, classify_veh_band, is_hands_off_despawn_reason, matches_spatial_adoption,
    owner_full_pressure_density, owner_scan_radii, partition_census_admission,
    pick_headroom_veh_replacement, should_retire_mirror, should_run_owner_surplus_sweep,
    should_skip_parked_steer,
};
use larp_coop::pool::{
    DormantEntity, EntityRecyclePool, HealthGate, MAX_DORMANT_VEHS, can_sweep_ambient_occupant,
    can_sweep_ambient_ped, can_sweep_ambient_vehicle,
};
use larp_coop::shield::MAX_INFLIGHT_MODELS;
use coop_proto::{PopPedKind, PopVehKind, pop_pflag, vflag};

#[test]
fn full_pool_census_exceeds_192_96_and_255_while_materialization_stays_inside_physical_limits() {
    // 1. Simulate a dense 600-ped / 700-vehicle world inside Owner's pool scan.
    let mut vehs: Vec<(u8, f32, u32)> = (1u32..=700)
        .map(|i| {
            let band = if i <= 6 {
                0 // Mission
            } else if i <= 20 {
                1 // Police
            } else if i <= 180 {
                2 // Moving traffic
            } else {
                3 // Parked ambient
            };
            (band, (i as f32) * 0.22, i)
        })
        .collect();
    let mut peds: Vec<(u8, f32, u32)> = (1u32..=600)
        .map(|i| {
            let band = if i <= 10 {
                0 // Mission
            } else if i <= 34 {
                1 // Police
            } else if i <= 60 {
                2 // Combat
            } else {
                4 // Ambient
            };
            (band, (i as f32) * 0.25, i)
        })
        .collect();

    let (reg_v, ovf_v) = partition_census_admission(&mut vehs, CENSUS_MAX_VEHS, |x| *x);
    let (reg_p, ovf_p) = partition_census_admission(&mut peds, CENSUS_MAX_PEDS, |x| *x);
    assert_eq!(reg_v, 700);
    assert_eq!(ovf_v, 0);
    assert_eq!(reg_p, 600);
    assert_eq!(ovf_p, 0);
    // Mission & Police stay strictly first after sorting.
    assert_eq!(vehs[0].0, 0);
    assert_eq!(vehs[6].0, 1);
    assert_eq!(peds[0].0, 0);
    assert_eq!(peds[10].0, 1);

    // 2. Simulate Mirror materialization over all 700 registered vehicles while respecting
    // build 1.0.2.1's hard 100-script-vehicle limit (`<= 80` free roam ceiling).
    let mut pools = PhysicalPoolState {
        health: HealthGate { ped_pool_pct: 35, veh_pool_pct: 30, alloc_frag_pct: 9, alloc_list_ok: true },
        script_veh_used: 8, // 4 shared + 4 local script vehicles already present
        script_veh_cap: 100,
        pending_veh_used: 0,
        pending_veh_cap: 100,
        ped_pool_used: 210,
        ped_pool_cap: 600,
        veh_pool_used: 210,
        veh_pool_cap: 700,
        in_mission: false,
    };
    let mut gate = AdaptiveSpawnGate::default();
    let mut materialized_vehs: u16 = 0;
    let mut deferred_headroom: u16 = 0;
    let mut now = 1_000.0;
    for _ in 0..reg_v {
        if pools.script_veh_headroom() == 0 {
            deferred_headroom += 1;
            continue;
        }
        now += 150.0;
        if gate.take_veh(true, true, pools, now) {
            materialized_vehs += 1;
            pools.script_veh_used += 1;
        } else {
            now += 400.0;
            if gate.take_veh(true, true, pools, now) {
                materialized_vehs += 1;
                pools.script_veh_used += 1;
            }
        }
    }
    // Exactly 72 mirrored vehicles materialize (`8 + 72 == 80`, reserving 20/100 slots!);
    // all remaining 628 stay registered & explicitly accounted in `defer_script_veh_headroom`.
    assert_eq!(materialized_vehs, 72);
    assert_eq!(pools.script_veh_used, 80);
    assert_eq!(deferred_headroom, 628);

    let mut funnel = FullPopFunnel {
        vehs_detected: 700,
        vehs_eligible: 700,
        vehs_registered: reg_v as u16,
        vehs_materialized: materialized_vehs,
        defer_script_veh_headroom: deferred_headroom,
        peds_detected: 600,
        peds_eligible: 600,
        peds_registered: reg_p as u16,
        peds_materialized: 180,
        ..FullPopFunnel::default()
    };
    funnel.stamp_pools(pools);
    assert_eq!(funnel.vehs_pending(), 628);
    assert_eq!(funnel.peds_pending(), 420);
    assert_eq!(MAX_INFLIGHT_MODELS, 2);
}

#[test]
fn overflow_above_640_768_is_measured_explicitly_without_silent_truncation() {
    let mut peds: Vec<(u8, f32, u32)> = (1u32..=675).map(|i| (4, i as f32 * 0.2, i)).collect();
    let mut vehs: Vec<(u8, f32, u32)> = (1u32..=805).map(|i| (3, i as f32 * 0.2, i)).collect();
    let (reg_p, ovf_p) = partition_census_admission(&mut peds, CENSUS_MAX_PEDS, |x| *x);
    let (reg_v, ovf_v) = partition_census_admission(&mut vehs, CENSUS_MAX_VEHS, |x| *x);
    assert_eq!((reg_p, ovf_p), (640, 35));
    assert_eq!((reg_v, ovf_v), (768, 37));
}

#[test]
fn dynamic_dormant_vehicle_recycle_shrinks_under_script_veh_pressure() {
    let mut recycle = EntityRecyclePool::default();
    for i in 1..=MAX_DORMANT_VEHS {
        recycle.park_veh_with_cap(
            DormantEntity {
                record: 0x10_0000 + i * 0x100,
                id: [i as u64, 0],
                model_hash: 0x1000 + i as u64,
                kind_code: 0,
                is_vehicle: true,
                parked_at_ms: 1000.0,
            },
            MAX_DORMANT_VEHS,
        );
    }
    assert_eq!(recycle.dormant_veh_count(), MAX_DORMANT_VEHS);
    assert_eq!(recycle.pending_evictions(), 0);

    // Mid script-veh pressure (56/80 free roam): trims dormant bin from 8 down to 4.
    let mut pools = PhysicalPoolState {
        script_veh_used: 56,
        script_veh_cap: 100,
        ..PhysicalPoolState::default()
    };
    let mid_cap = pools.dynamic_dormant_veh_cap();
    assert_eq!(mid_cap, 4);
    recycle.trim_dormant_vehs(mid_cap);
    assert_eq!(recycle.dormant_veh_count(), 4);
    assert_eq!(recycle.pending_evictions(), 4);

    // High script-veh pressure (68/80 free roam): shrinks dormant bin to 0 so all slots go to live traffic.
    pools.script_veh_used = 68;
    let hi_cap = pools.dynamic_dormant_veh_cap();
    assert_eq!(hi_cap, 0);
    recycle.trim_dormant_vehs(hi_cap);
    assert_eq!(recycle.dormant_veh_count(), 0);
    assert_eq!(recycle.pending_evictions(), 8);
}

#[test]
fn police_mission_priority_replacement_rotation_liveness_and_mission_guards() {
    assert_eq!(classify_veh_band(PopVehKind::MissionLocked as u8, 0, 0.0), VehPriorityBand::Mission);
    assert_eq!(classify_veh_band(PopVehKind::Police as u8, 0, 0.0), VehPriorityBand::Police);
    assert_eq!(classify_veh_band(PopVehKind::Ambient as u8, vflag::SIRENS, 0.0), VehPriorityBand::Police);
    assert_eq!(classify_veh_band(PopVehKind::Ambient as u8, vflag::ENGINE_ON, 8.0), VehPriorityBand::ActiveTraffic);
    assert_eq!(classify_veh_band(PopVehKind::Ambient as u8, vflag::HANDBRAKE, 0.0), VehPriorityBand::ParkedAmbient);

    assert_eq!(classify_ped_band(PopPedKind::Ambient as u8, pop_pflag::MISSION_FRIENDLY, false), larp_coop::full_pop::PedPriorityBand::Mission);
    assert_eq!(classify_ped_band(PopPedKind::Police as u8, 0, true), larp_coop::full_pop::PedPriorityBand::Police);

    // Rotation age NEVER despawns a registered entity; explicit removal or out-of-range does.
    assert!(!should_retire_mirror(true, false, Some(150.0), 195.0, 25_000));
    assert!(should_retire_mirror(false, false, Some(10.0), 195.0, 16));

    // In-mission reserve (30/100 -> ceiling 70) triggers replacement for an incoming Police unit.
    let pools = PhysicalPoolState {
        health: HealthGate { ped_pool_pct: 40, veh_pool_pct: 40, alloc_frag_pct: 10, alloc_list_ok: true },
        script_veh_used: 70,
        script_veh_cap: 100,
        in_mission: true,
        ..PhysicalPoolState::default()
    };
    let cands = [
        RegVehCandidate {
            net_id: 500,
            band: VehPriorityBand::ParkedAmbient,
            dist_m: 120.0,
            materialized: true,
            in_flight: false,
            promoted: false,
            has_seated_peds: false,
        },
        RegVehCandidate {
            net_id: 501,
            band: VehPriorityBand::Police,
            dist_m: 30.0,
            materialized: false,
            in_flight: false,
            promoted: false,
            has_seated_peds: false,
        },
    ];
    let rep = pick_headroom_veh_replacement(&cands, pools).expect("police must replace far parked car at mission ceiling");
    assert_eq!(rep.demote_net_id, 500);
    assert_eq!(rep.admit_net_id, 501);

    // Unauthorized mission/permanent entities remain strictly unsweepable.
    assert!(!can_sweep_ambient_vehicle(7, false, false, true, false));
    assert!(!can_sweep_ambient_vehicle(8, true, true, true, false));
    assert!(!can_sweep_ambient_ped(false, false, 7, false, false, false));
    assert!(!can_sweep_ambient_ped(false, false, 8, true, true, false));
    assert!(!can_sweep_ambient_occupant(false, false, 7, false, false));

    // Owner Full policy captures all engine-loaded entities without a radial cap and skips surplus sweep;
    // legacy keeps Beta.2 scan/sweep.
    assert_eq!(owner_scan_radii(true), (f32::INFINITY, f32::INFINITY, larp_coop::full_pop::FULL_OWNER_STICKY_BONUS_M));
    assert_eq!(owner_scan_radii(false), (110.0, 135.0, 18.0));
    assert!(!should_run_owner_surplus_sweep(true, false));
    assert!(should_run_owner_surplus_sweep(false, false));
    assert_eq!(owner_full_pressure_density(55, 60), None);
    assert!(owner_full_pressure_density(55, 76).is_some());

    // Seamless migration + hands-off promotion + parked CPU skip.
    let mut mig = MigrationController::default();
    assert_eq!(mig.observe_role(ZoneRoleMode::Owner, (4, 4), 100.0), RoleTransitionAction::None);
    assert_eq!(mig.observe_role(ZoneRoleMode::Mirror, (4, 4), 200.0), RoleTransitionAction::BeginOwnerToMirrorGrace);
    assert!(mig.in_adoption_grace(2600.0));
    assert!(!mig.in_adoption_grace(2700.0));
    assert!(matches_spatial_adoption(0x42, [1.0, 2.0, 3.0], 0x42, [6.0, 2.0, 3.0]));
    assert!(is_hands_off_despawn_reason(2));
    assert!(should_skip_parked_steer(false, vflag::HANDBRAKE, [0.0; 3], [0.0; 3], [0.1, 0.1, 0.0], false, false, 500.0, 750.0));
}

#[test]
fn ipc_v27_full_pool_snapshot_exceeds_255_and_roundtrips_heap_safely() {
    use std::sync::atomic::Ordering;

    use coop_ipc::{FILE_SIZE, Ipc, IpcEvent, LocalPopSnapshot, MAGIC, MAX_POP_PEDS, MAX_POP_VEHS, RemotePopSnapshot, VERSION};
    use coop_proto::pop_despawn_reason;

    assert_eq!(MAGIC, *b"LARPC28\0");
    assert_eq!(VERSION, 28);
    assert_eq!(FILE_SIZE, 309_952);
    assert_eq!(MAX_POP_PEDS, 640);
    assert_eq!(MAX_POP_VEHS, 768);

    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("full-pop-ipc27");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("ipc27-{}.bin", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let ipc = Ipc::open(&path).expect("open IPC v27");

    // 1. Write 320 peds and 420 vehicles (> 192/96 AND > 255 u8 limit!) via heap Box + read_into.
    let mut local = LocalPopSnapshot::boxed_default();
    local.pop_epoch = 17;
    local.scan_seq = 99;
    local.ped_count = 320;
    local.veh_count = 420;
    for i in 0..320usize {
        local.peds[i].active = 1;
        local.peds[i].net_id = (i + 1) as u16;
        local.peds[i].entity_gen = 3;
        local.peds[i].model_hash = 0x1000 + i as u64;
        if i == 319 {
            local.peds[i].flags = pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH;
            local.peds[i].veh_net_id = 77_001;
            local.peds[i].seat = 0;
        }
    }
    for i in 0..420usize {
        local.vehs[i].active = 1;
        local.vehs[i].net_id = (i + 1) as u16;
        local.vehs[i].entity_gen = 5;
        local.vehs[i].model_hash = 0x2000 + i as u64;
    }
    let funnel = FullPopFunnel {
        snapshot_seq: 99,
        pop_epoch: 17,
        peds_detected: 340,
        peds_eligible: 320,
        peds_registered: 320,
        peds_materialized: 320,
        vehs_detected: 440,
        vehs_eligible: 420,
        vehs_registered: 420,
        vehs_materialized: 76,
        defer_script_veh_headroom: 344,
        script_veh_used: 80,
        script_veh_cap: 100,
        pending_veh_used: 4,
        pending_veh_cap: 100,
        ..FullPopFunnel::default()
    };
    local.telemetry = funnel.to_ipc();
    ipc.write_pop_local(&local);

    let mut local_back = LocalPopSnapshot::boxed_default();
    assert!(ipc.read_pop_local_into(&mut local_back));
    assert_eq!(local_back.ped_count, 320);
    assert_eq!(local_back.veh_count, 420);
    assert_eq!(local_back.peds[319].net_id, 320);
    assert_eq!(local_back.peds[319].veh_net_id, 77_001);
    assert_ne!(local_back.peds[319].flags & pop_pflag::PARENT_SHARED_VEH, 0);
    assert_eq!(local_back.vehs[419].net_id, 420);
    assert_eq!(local_back.telemetry.vehs_registered, 420);
    assert_eq!(local_back.telemetry.defer_script_veh_headroom, 344);

    // 2. Write RemotePopSnapshot + Header u16 counts > 255 (no u8 truncation).
    let mut remote = RemotePopSnapshot::boxed_default();
    remote.zone.profile = coop_proto::PopProfile::Full as u8;
    remote.zone.ped_count = 320;
    remote.zone.veh_count = 420;
    remote.zone.pop_epoch = 17;
    remote.telemetry = funnel.to_ipc();
    remote.vehs[419] = local.vehs[419];
    ipc.write_pop_remote(&remote);
    let hdr = ipc.header_raw();
    hdr.world_pop_peds_live.store(320, Ordering::Relaxed);
    hdr.world_pop_vehs_live.store(76, Ordering::Relaxed);
    hdr.world_pop_peds_registered.store(320, Ordering::Relaxed);
    hdr.world_pop_vehs_registered.store(420, Ordering::Relaxed);
    hdr.world_pop_vehs_pending.store(344, Ordering::Relaxed);
    hdr.script_veh_used.store(80, Ordering::Relaxed);
    hdr.script_veh_cap.store(100, Ordering::Relaxed);
    let snap_hdr = ipc.header();
    assert_eq!(snap_hdr.world_pop_peds_live, 320);
    assert_eq!(snap_hdr.world_pop_vehs_registered, 420);
    assert_eq!(snap_hdr.world_pop_vehs_pending, 344);
    assert_eq!(snap_hdr.script_veh_used, 80);
    assert_eq!(snap_hdr.script_veh_cap, 100);

    let mut remote_back = RemotePopSnapshot::boxed_default();
    assert!(ipc.read_pop_remote_into(&mut remote_back));
    assert_eq!(remote_back.zone.veh_count, 420);
    assert_eq!(remote_back.vehs[419].net_id, 420);

    // 3. Verify promoted vehicle register & hands-off despawn events.
    let reg = IpcEvent::vehicle_register_promoted(9, 0xdead, 0, [1.0, 2.0, 3.0], 0.5, 420);
    assert_eq!(reg.promoted_pop_net_id(), 420);
    let desp = IpcEvent::pop_despawn_with_reason(true, 420, pop_despawn_reason::PROMOTED_SHARED);
    assert!(is_hands_off_despawn_reason(desp.pop_despawn_reason()));

    let _ = std::fs::remove_file(&path);
}

#[test]
fn adversarial_saturation_ped_priority_seated_compact_and_session_reset_guards() {
    use coop_proto::pop_despawn_reason;
    use larp_coop::full_pop::{
        PedPriorityBand, RegPedCandidate, active_slot_scan_len, pick_headroom_ped_replacement,
        resolve_seated_ped_pos, should_defer_despawn_for_session_reset,
    };

    // 1. Under PED_POOL >= 75% saturation, nearby NPC/Police replaces distant (>= 85 m) ambient
    //    ped WITHOUT ever evicting player/stand-in (`protected: true`), Mission, Police, Combat,
    //    or SeatedOccupant peds.
    let mut pools = PhysicalPoolState {
        health: HealthGate {
            ped_pool_pct: 76,
            veh_pool_pct: 40,
            alloc_frag_pct: 12,
            alloc_list_ok: true,
        },
        script_veh_used: 40,
        script_veh_cap: 100,
        pending_veh_used: 2,
        pending_veh_cap: 100,
        ped_pool_used: 456,
        ped_pool_cap: 600,
        veh_pool_used: 280,
        veh_pool_cap: 700,
        in_mission: false,
    };
    let cands = [
        RegPedCandidate {
            net_id: 1,
            band: PedPriorityBand::OnFootAmbient,
            dist_m: 145.0,
            materialized: true,
            in_flight: false,
            waiting_parent: false,
            protected: true,
        },
        RegPedCandidate {
            net_id: 2,
            band: PedPriorityBand::Police,
            dist_m: 140.0,
            materialized: true,
            in_flight: false,
            waiting_parent: false,
            protected: false,
        },
        RegPedCandidate {
            net_id: 3,
            band: PedPriorityBand::OnFootAmbient,
            dist_m: 120.0,
            materialized: true,
            in_flight: false,
            waiting_parent: false,
            protected: false,
        },
        RegPedCandidate {
            net_id: 4,
            band: PedPriorityBand::OnFootAmbient,
            dist_m: 18.0,
            materialized: false,
            in_flight: false,
            waiting_parent: false,
            protected: false,
        },
    ];
    let rep = pick_headroom_ped_replacement(&cands, pools).expect("18 m ped must replace 120 m ambient ped");
    assert_eq!(rep.demote_net_id, 3);
    assert_eq!(rep.admit_net_id, 4);

    // Allocator blocked -> do not thrash evictions while allocator cannot spawn anyway.
    pools.health.alloc_frag_pct = 80;
    assert_eq!(pick_headroom_ped_replacement(&cands, pools), None);

    // 2. SEATED_COMPACT / late-loading vehicle occupant resolves live parent vehicle position.
    assert_eq!(resolve_seated_ped_pos([0.0, 0.0, 0.0], Some([120.0, -55.0, 4.0])), [120.0, -55.0, 4.0]);

    // 3. SESSION_RESET bursts are deferred to MigrationController so Mirror -> Owner adopts in place.
    assert!(should_defer_despawn_for_session_reset(pop_despawn_reason::SESSION_RESET));
    assert!(!should_defer_despawn_for_session_reset(pop_despawn_reason::PROMOTED_SHARED));

    // 4. Bounded RemotePopSnapshot scan prefix handles > 255 counts cleanly without scanning empty tails.
    assert_eq!(active_slot_scan_len(420, true, 768), 420);
    assert_eq!(active_slot_scan_len(640, true, 640), 640);
    assert_eq!(active_slot_scan_len(0, false, 640), 0);
}
