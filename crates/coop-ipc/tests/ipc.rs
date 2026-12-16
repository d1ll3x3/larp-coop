//! Integration & multi-threaded stress tests for `coop-ipc` v21 seqlocks and SPSC queues.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;

use coop_ipc::{
    ActivityState, AttachState, ClientState, EventKind, FILE_SIZE, Ipc, IpcEvent, LocalPopSnapshot, LocalSnapshot, Opened, OwnedVehicle, PopPedSlot,
    PopVehSlot, QUEUE_CAP, RemotePopSnapshot, StoryAction, StoryCmdEvent, StoryOutcome, StoryPhase, StorySnapshot, VERSION, VehicleSlot,
    ZoneControlState, feature, get_str, put_str, story_flag,
};

fn temp_ipc(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("coop-ipc-v21");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{name}-{}.bin", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

#[test]
fn creates_attaches_and_roundtrips_header_seqlocks_and_events() {
    let path = temp_ipc("roundtrip");
    let a = Ipc::open(&path).unwrap();
    assert_eq!(a.opened(), Opened::Created);
    let b = Ipc::open_existing(&path).unwrap();
    assert_eq!(b.opened(), Opened::Attached);

    let h = b.header();
    assert_eq!(h.version, VERSION);
    assert_eq!(h.struct_size, FILE_SIZE as u32);
    assert_eq!(h.feature_flags, feature::DEFAULT);

    // Header atomics cross between handles.
    a.header_raw().attach_state.store(AttachState::Attached as u8, Ordering::Release);
    a.header_raw().veh_guard_armed.store(1, Ordering::Release);
    a.header_raw().ped_pool_pct.store(38, Ordering::Relaxed);
    a.header_raw().veh_pool_pct.store(22, Ordering::Relaxed);
    let h = b.header();
    assert_eq!(h.attach_state, AttachState::Attached);
    assert!(h.veh_guard_armed);
    assert_eq!((h.ped_pool_pct, h.veh_pool_pct), (38, 22));

    // Seqlock snapshots.
    let loc = LocalSnapshot { valid: 1, pos: [10.0, -20.5, 3.0], heading: 1.5, health: 200, max_health: 200, ..LocalSnapshot::default() };
    a.write_local(&loc);
    assert_eq!(b.read_local(), Some(loc));

    let mut cli = ClientState::default();
    cli.world.valid = 1;
    cli.world.clock_hour = 15;
    cli.remotes[0].active = 1;
    cli.remotes[0].player_id = 2;
    cli.remotes[0].vehicle_net_id = 7;
    cli.remotes[0].seat = -1;
    cli.remotes[0].revive = 2;
    cli.remotes[0].revive_pct = 60;
    cli.party.party_wanted = 3;
    cli.party.wanted_epoch = 4;
    cli.vehicles[7] = VehicleSlot { active: 1, kind: 2, owner_id: 2, net_id: 7, model: 0xabc, tag: 11, pos: [1.0, 2.0, 3.0], rot: [0.1, -0.1, 3.0], ..VehicleSlot::default() };
    b.write_client(&cli);
    assert_eq!(a.read_client(), Some(cli));

    // Owned vehicles published by the game side round-trip whole.
    let mut loc2 = loc;
    loc2.vehicle_net_id = 7;
    loc2.seat = -1;
    loc2.wanted_level = 2;
    loc2.wanted_epoch = 4;
    loc2.owned[3] = OwnedVehicle { net_id: 7, active: 1, kind: 1, flags: 0b1101, time_ms: 99, pos: [5.0, 6.0, 7.0], ..OwnedVehicle::default() };
    a.write_local(&loc2);
    assert_eq!(b.read_local(), Some(loc2));

    // Phase 2/3/4 telemetry atomics in the header.
    a.header_raw().vehicle_count.store(3, Ordering::Relaxed);
    a.header_raw().party_wanted.store(5, Ordering::Relaxed);
    a.header_raw().local_revive.store(1, Ordering::Relaxed);
    a.header_raw().revive_pct.store(42, Ordering::Relaxed);
    a.header_raw().alloc_frag_pct.store(27, Ordering::Relaxed);
    a.header_raw().alloc_list_ok.store(1, Ordering::Relaxed);
    a.header_raw().pop_profile.store(2, Ordering::Relaxed);
    a.header_raw().zone_role.store(2, Ordering::Relaxed);
    a.header_raw().world_pop_peds_live.store(11, Ordering::Relaxed);
    a.header_raw().world_pop_vehs_live.store(5, Ordering::Relaxed);
    a.header_raw().pop_pool_hits.store(19, Ordering::Relaxed);
    let h = b.header();
    assert_eq!((h.vehicle_count, h.party_wanted, h.local_revive, h.revive_pct), (3, 5, 1, 42));
    assert_eq!((h.alloc_frag_pct, h.alloc_list_ok, h.pop_profile, h.zone_role), (27, true, 2, 2));
    assert_eq!((h.world_pop_peds_live, h.world_pop_vehs_live, h.pop_pool_hits), (11, 5, 19));

    // Full-pool seqlock population regions + activity mailbox (stack-safe heap read_into / boxed).
    let mut pop_loc = LocalPopSnapshot::boxed_default();
    pop_loc.ped_count = 1;
    pop_loc.veh_count = 1;
    pop_loc.pop_epoch = 3;
    pop_loc.peds[0] = PopPedSlot { active: 1, kind: 1, seat: -1, net_id: 7, entity_gen: 1, veh_net_id: 3, model_hash: 0x1234, pos: [1.0, 2.0, 3.0], ..PopPedSlot::default() };
    pop_loc.vehs[0] = PopVehSlot { active: 1, kind: 1, veh_kind: 0, steer_i8: -30, net_id: 3, entity_gen: 1, model_hash: 0x5678, pos: [1.0, 2.0, 3.0], ..PopVehSlot::default() };
    a.write_pop_local(&pop_loc);
    assert_eq!(b.read_pop_local_boxed().as_deref(), Some(&*pop_loc));

    let mut pop_rem = RemotePopSnapshot::boxed_default();
    pop_rem.zone = ZoneControlState { cell_x: -2, cell_y: 5, owner_id: 1, profile: 4, solo: 0, is_owner: 0, ped_count: 1, veh_count: 1, pop_epoch: 3 };
    pop_rem.activity = ActivityState { state: 3, kind: 2, progress_pct: 50, timer_sec: 18, score: 500, target_pos: [10.0, 20.0, 3.0], ..ActivityState::default() };
    put_str(&mut pop_rem.activity.label, "Checkpoint 2/3");
    pop_rem.peds[0] = pop_loc.peds[0];
    pop_rem.vehs[0] = pop_loc.vehs[0];
    b.write_pop_remote(&pop_rem);
    assert_eq!(a.read_pop_remote_boxed().as_deref(), Some(&*pop_rem));

    assert_eq!(a.poll_activity_cmd(0), None);
    b.submit_activity_cmd(1, 3, 42);
    assert_eq!(a.poll_activity_cmd(0), Some((1, 1, 3, 42)));
    assert_eq!(a.poll_activity_cmd(1), None);

    assert_eq!(a.poll_sandbox_cmd(0), None);
    b.submit_sandbox_cmd(coop_ipc::sandbox::CMD_SPAWN_VEHICLE, 0x3d45_e1e6_9ec0_9232);
    assert_eq!(a.poll_sandbox_cmd(0), Some((1, coop_ipc::sandbox::CMD_SPAWN_VEHICLE, 0x3d45_e1e6_9ec0_9232)));
    assert_eq!(a.poll_sandbox_cmd(1), None);

    assert_eq!(a.poll_world_cmd(0), None);
    b.submit_world_cmd(Some(19), Some(30), Some(true), Some(0x36a8_3d84), Some(false));
    assert_eq!(
        a.poll_world_cmd(0),
        Some(coop_ipc::WorldCmd {
            seq: 1,
            clock_hour: Some(19),
            clock_minute: Some(30),
            freeze_clock: Some(true),
            weather_hash: Some(0x36a8_3d84),
            friendly_fire: Some(false),
        })
    );
    assert!(a.friendly_fire() && a.nameplates_enabled(), "defaults ON");
    b.set_friendly_fire(false);
    b.set_nameplates_enabled(false);
    assert!(!a.friendly_fire() && !a.nameplates_enabled());
    assert_eq!(a.poll_world_cmd(1), None);

    // Test Bot camera orbit through the header (no IPC version bump, same 22,016 B file).
    assert_eq!(a.bot_cam_orbit(), (0.0, 0.0));
    b.set_bot_cam_orbit(-1.25, 0.3);
    let (yaw, pitch) = a.bot_cam_orbit();
    assert!((yaw + 1.25).abs() < 1e-3 && (pitch - 0.3).abs() < 1e-3);
    b.set_bot_cam_orbit(9.0, -9.0);
    let (yaw, pitch) = a.bot_cam_orbit();
    assert!((yaw - std::f32::consts::PI).abs() < 1e-3 && (pitch + coop_ipc::BOT_CAM_PITCH_MAX).abs() < 1e-3, "clamped");
    b.set_bot_cam_orbit(0.0, 0.0);

    // SPSC events both ways.
    // SAFETY: single producer/consumer in test.
    unsafe {
        assert!(a.game_to_client().push(IpcEvent::waypoint(1, true, [100.0, 200.0, 30.0])));
        let ev = b.game_to_client().pop().unwrap();
        assert_eq!(ev.event_kind(), EventKind::Waypoint);
        assert_eq!((ev.player_id, ev.flags, ev.f32_a), (1, 1, [100.0, 200.0, 30.0]));

        assert!(b.client_to_game().push(IpcEvent::player_joined(2, 2, "Partner")));
        let ev2 = a.client_to_game().pop().unwrap();
        assert_eq!(ev2.event_kind(), EventKind::PlayerJoined);
        assert_eq!((ev2.player_id, ev2.role, get_str(&ev2.name)), (2, 2, "Partner".to_owned()));
    }

    // Live local-input mute + dead-man heartbeat across handles.
    assert_eq!(a.mute_local_input_raw(), (false, 0));
    b.set_mute_local_input(true);
    let (m1, hb1) = a.mute_local_input_raw();
    assert!(m1 && hb1 == 1);
    b.set_mute_local_input(true);
    let (m2, hb2) = a.mute_local_input_raw();
    assert!(m2 && hb2 == 2);
    b.set_mute_local_input(false);
    let (m3, hb3) = a.mute_local_input_raw();
    assert!(!m3 && hb3 == 2);

    // Beta.1 StorySnapshot seqlock region + StoryCmd SPSC roundtrip.
    let story = StorySnapshot {
        valid: 1,
        host_id: 1,
        phase: StoryPhase::Active as u8,
        last_outcome: StoryOutcome::None as u8,
        objective_active: 1,
        flags: story_flag::HOST_CONNECTED,
        session_id: 9,
        mission_seq: 2,
        attempt_seq: 3,
        revision: 11,
        last_outcome_mission_seq: 0,
        last_outcome_attempt_seq: 0,
        objective_pos: [320.5, -140.25, 19.0],
        ..StorySnapshot::default()
    };
    b.write_story(&story);
    assert_eq!(a.read_story(), Some(story));
    assert!(story.is_host(1) && !story.is_host(2));
    assert_eq!(story.objective(), Some([320.5, -140.25, 19.0]));

    // SAFETY: single producer/consumer in test.
    unsafe {
        assert!(a.game_to_client().push(IpcEvent::story_cmd_for(&story, StoryAction::SetObjective, Some([320.5, -140.25, 19.0]))));
        let ev = b.game_to_client().pop().unwrap();
        assert_eq!(
            ev.decode_story_cmd(),
            Some(StoryCmdEvent {
                action: StoryAction::SetObjective,
                session_id: 9,
                mission_seq: 2,
                attempt_seq: 3,
                expected_revision: 11,
                objective_pos: Some([320.5, -140.25, 19.0]),
            })
        );
    }

    let _ = std::fs::remove_file(path);
}

#[test]
fn rejects_incompatible_v24_ipc_file_on_open_existing_and_upgrades_on_open() {
    let path = temp_ipc("compat-v24");
    let mut legacy = vec![0u8; 74_688];
    legacy[0..8].copy_from_slice(b"LARPC24\0");
    legacy[8..12].copy_from_slice(&24u32.to_le_bytes());
    legacy[12..16].copy_from_slice(&(74_688u32).to_le_bytes());
    std::fs::write(&path, &legacy).unwrap();

    let err = Ipc::open_existing(&path).err().expect("v24 file must be rejected by v25 open_existing");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

    let upgraded = Ipc::open(&path).unwrap();
    assert_eq!(upgraded.header().version, VERSION);
    assert_eq!(upgraded.header().struct_size, FILE_SIZE as u32);
    assert_eq!(upgraded.read_story(), Some(StorySnapshot::default()));
    let _ = std::fs::remove_file(path);
}

#[test]
fn spsc_queue_overflow_counts_drops_without_corrupting_fifo() {
    let path = temp_ipc("overflow");
    let ipc = Ipc::open(&path).unwrap();
    // SAFETY: single producer/consumer in test.
    unsafe {
        for i in 0..QUEUE_CAP as u32 {
            assert!(ipc.client_to_game().push(IpcEvent { kind: EventKind::Waypoint as u8, u32_a: i, ..IpcEvent::default() }));
        }
        assert!(!ipc.client_to_game().push(IpcEvent { kind: EventKind::Waypoint as u8, u32_a: 999, ..IpcEvent::default() }));
        assert_eq!(ipc.client_to_game().dropped(), 1);
        for i in 0..QUEUE_CAP as u32 {
            let ev = ipc.client_to_game().pop().unwrap();
            assert_eq!(ev.u32_a, i);
        }
        assert!(ipc.client_to_game().pop().is_none());
    }
    let _ = std::fs::remove_file(path);
}

#[test]
fn multithreaded_spsc_and_seqlock_stress_has_zero_corruption() {
    let path = temp_ipc("stress");
    let a = Arc::new(Ipc::open(&path).unwrap());
    let b = Arc::new(Ipc::open_existing(&path).unwrap());

    const TOTAL_EVENTS: u32 = 50_000;
    let prod_ipc = Arc::clone(&a);
    let producer = thread::spawn(move || {
        for seq in 0..TOTAL_EVENTS {
            let snap = LocalSnapshot {
                valid: 1,
                time_ms: seq,
                pos: [seq as f32, -(seq as f32), (seq % 100) as f32],
                health: (seq % 200) as u16,
                ..LocalSnapshot::default()
            };
            prod_ipc.write_local(&snap);
            let ev = IpcEvent {
                kind: EventKind::OutfitSync as u8,
                player_id: (seq % 4) as u8,
                u32_a: seq,
                u32_b: seq.wrapping_mul(2654435761),
                u64_a: u64::from(seq) << 32 | u64::from(seq ^ 0x5a5a_a5a5),
                ..IpcEvent::default()
            };
            // Spin-yield until room in the 64-slot ring.
            loop {
                // SAFETY: sole producer on `game_to_client`.
                if unsafe { prod_ipc.game_to_client().push(ev) } {
                    break;
                }
                thread::yield_now();
            }
        }
    });

    let cons_ipc = Arc::clone(&b);
    let consumer = thread::spawn(move || {
        let mut expected = 0u32;
        while expected < TOTAL_EVENTS {
            if let Some(snap) = cons_ipc.read_local()
                && snap.valid != 0
            {
                assert_eq!(snap.pos[0], snap.time_ms as f32, "torn seqlock read!");
                assert_eq!(snap.pos[1], -(snap.time_ms as f32), "torn seqlock read!");
            }
            // SAFETY: sole consumer on `game_to_client`.
            if let Some(ev) = unsafe { cons_ipc.game_to_client().pop() } {
                assert_eq!(ev.u32_a, expected, "SPSC FIFO order broken");
                assert_eq!(ev.u32_b, expected.wrapping_mul(2654435761), "corrupt payload");
                assert_eq!(ev.u64_a, u64::from(expected) << 32 | u64::from(expected ^ 0x5a5a_a5a5));
                expected += 1;
            } else {
                thread::yield_now();
            }
        }
    });

    producer.join().unwrap();
    consumer.join().unwrap();
    let _ = std::fs::remove_file(path);
}
