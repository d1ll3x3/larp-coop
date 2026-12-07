//! The shared file between two mappings, threads and processes.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use coop_ipc::*;

fn temp_file(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("coop-ipc-tests");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join(format!("{name}-{}.bin", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

/// A payload whose every field derives from `k`: a torn read mixes two `k`s.
fn game_payload(k: u64) -> GameToBridge {
    let f = k as f32;
    let mut g = GameToBridge {
        game_heartbeat: k,
        game_pid: k as u32,
        attach_state: (k % 8) as u32,
        natives_found: k as u16,
        natives_total: (k as u16).wrapping_add(1),
        secondary_model: k.wrapping_mul(0x9e37_79b9_7f4a_7c15),
        secondary_outfit: !(k as u32),
        local: PlayerSnapshot {
            time_ms: k as u32,
            vehicle: coop_ipc::VehicleSnapshot { seat: -1, kind: (k % 4) as u8, net_id: !(k as u16), ..Default::default() },
            revive_state: (k % 4) as u8,
            revive_progress: (k % 101) as u8,
            reviver_id: (k % 9) as u8,
            reviving_id: (k % 7) as u8,
            position: [f, f + 1.0, f + 2.0],
            velocity: [f; 3],
            heading: f,
            model: k ^ 0xffff,
            ..PlayerSnapshot::default()
        },
        // The version-4 waypoint and the version-5 tail: a torn read of the last bytes shows here.
        local_waypoint: WaypointSnapshot::at([f, -f, 1.0]),
        revive_target_seq: k as u32,
        revive_target_player: (k % 9) as u8,
        ..GameToBridge::default()
    };
    g.local.weapon = !(k as u32);
    g.local.aim_at = [f, f, -f];
    g.nametags[MAX_REMOTES - 1] = NameTagSnapshot { player_id: k as u8, visible: 1, downed: 0, health_pct: (k % 101) as u8, screen_x: f, screen_y: -f, distance_m: f };
    put_str(&mut g.last_error, &format!("error {k}"));
    // The version-6 tail: the last bytes of the payload.
    g.mirror_npcs_seq = k as u32;
    g.mirror_npcs[MAX_MIRROR_NPCS - 1] = MirrorNpcSnapshot {
        model: k,
        position: [f; 3],
        heading: -f,
        weapon: k as u32,
        id: k as u16,
        health_pct: (k % 101) as u8,
        flags: (k % 32) as u8,
        vehicle_net_id: (k % 25) as u32,
        seat_index: if k.is_multiple_of(2) { -1 } else { 0 },
        _pad0: [0; 3],
    };
    g.npc_hits[MAX_NPC_HITS - 1] = NpcHitSnapshot { npc_id: k as u16, damage: (k >> 3) as u16, weapon: !(k as u32) };
    g.party_reward_amount = (k as u32).wrapping_mul(3);
    g.local_cash = k as i64;
    g.cutscene_hold = (k % 2) as u8;
    // The version-7 tail: the last bytes of the payload.
    g.explosion_seq = !(k as u32);
    g.explosions[MAX_EXPLOSIONS - 1] = ExplosionSnapshot { position: [f, -f, 2.0], exp_type: (k % 128) as i32 };
    // The version-8 tail.
    g.world.wind_speed = f;
    g.local.wanted_level = (k % 7) as u8;
    g.traffic_seq = k as u32;
    g.traffic_count = (k % 9) as u8;
    g.traffic[MAX_TRAFFIC - 1] = TrafficSnapshot { model: k, position: [f, 0.0, -f], id: k as u16, ..TrafficSnapshot::default() };
    // The version-9 telemetry tail.
    g.world_npcs_active = (k % 49) as u8;
    g.world_vehs_active = (k % 25) as u8;
    g.ped_pool_pct = (k % 101) as u8;
    g.veh_pool_pct = ((k * 3) % 101) as u8;
    g
}

fn consistent_game(g: &GameToBridge) -> bool {
    *g == game_payload(g.game_heartbeat)
}

fn bridge_payload(k: u64) -> BridgeToGame {
    let mut b = BridgeToGame { bridge_heartbeat: k, rtt_ms: k as u32, revive_received_seq: !(k as u32), remote_count: (k % 9) as u8, ..BridgeToGame::default() };
    for (i, slot) in b.remotes.iter_mut().enumerate() {
        slot.active = 1;
        slot.player_id = i as u8;
        slot.model = k + i as u64;
        slot.outfit = (k as u32).wrapping_add(i as u32);
        slot.state.position = [k as f32, i as f32, -(k as f32)];
        slot.state.shots = (k as u8).wrapping_add(i as u8);
        slot.state.aim_at = [i as f32, k as f32, 1.0];
        // The vehicle kind and network id share the old padding of the vehicle record.
        slot.state.vehicle.kind = (k % 4) as u8;
        slot.state.vehicle.net_id = (k as u16).wrapping_mul(7).wrapping_add(i as u16);
        slot.waypoint = WaypointSnapshot { active: (k % 2) as u8, _pad: [0; 3], position: [k as f32, i as f32, 2.0] };
        put_str(&mut slot.name, &format!("p{k}"));
    }
    // The version-6 tail.
    b.mirror_npcs_seq = !(k as u32);
    b.mirror_npcs[0].model = k;
    b.mirror_npcs[MAX_MIRROR_NPCS - 1].position = [k as f32, 0.0, 1.0];
    b.npc_hit_from[MAX_NPC_HITS - 1] = (k % 9) as u8;
    b.party_reward_seq = k as u32;
    b.mirror_npcs_count = (k % 13) as u8;
    // The very last bytes of the payload: a torn read of the tail shows here.
    b.local_vehicle_net_id = (k as u16) ^ 0xa5a5;
    // The version-7 tail.
    b.explosion_seq = k as u32;
    b.explosion_from[MAX_EXPLOSIONS - 1] = (k % 9) as u8;
    b.explosions[MAX_EXPLOSIONS - 1] = ExplosionSnapshot { position: [k as f32, 1.0, -(k as f32)], exp_type: (k % 128) as i32 };
    // The version-8 tail.
    b.world_target.rain_level = k as f32;
    b.party_wanted = (k % 7) as u8;
    b.traffic_seq = !(k as u32);
    b.traffic[MAX_TRAFFIC - 1] = TrafficSnapshot { model: !k, velocity: [k as f32; 3], id: (k as u16) | 1, ..TrafficSnapshot::default() };
    for slot in b.remotes.iter_mut() {
        slot.state.revive_progress = (k % 101) as u8;
        slot.state.reviver_id = (k % 9) as u8;
    }
    b
}

fn consistent_bridge(b: &BridgeToGame) -> bool {
    *b == bridge_payload(b.bridge_heartbeat)
}

#[test]
fn a_new_file_is_laid_out_and_a_valid_one_is_kept() {
    let path = temp_file("layout");
    let a = Ipc::open(&path).expect("open");
    assert_eq!(a.opened(), Opened::Initialized);
    let h = a.header();
    assert_eq!((h.magic, h.version, h.struct_size), (MAGIC, VERSION, FILE_SIZE as u32));
    assert_eq!(std::fs::metadata(&path).unwrap().len(), FILE_SIZE as u64);
    assert_eq!(a.read_game(), Some(GameToBridge::default()));
    a.write_game(&game_payload(41));
    // The other side opening it later keeps what is there.
    let b = Ipc::open(&path).expect("open again");
    assert_eq!(b.opened(), Opened::Kept);
    assert_eq!(b.read_game(), Some(game_payload(41)));
    // Raw bytes on disk: magic first, as the PE build will find it.
    drop((a, b));
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[..8], b"LARPCOOP");
    assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), VERSION);
    assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().unwrap()), FILE_SIZE as u32);
    // game_heartbeat lives at 64 (region) + 64 (payload start).
    assert_eq!(u64::from_le_bytes(bytes[128..136].try_into().unwrap()), 41);
}

#[test]
fn a_file_of_another_version_is_laid_out_afresh() {
    let path = temp_file("version");
    let mut junk = vec![0xabu8; FILE_SIZE];
    junk[..8].copy_from_slice(b"LARPCOOP");
    junk[8..12].copy_from_slice(&99u32.to_le_bytes());
    std::fs::write(&path, &junk).unwrap();
    let ipc = Ipc::open(&path).expect("open");
    assert_eq!(ipc.opened(), Opened::Initialized);
    assert_eq!(ipc.header().version, VERSION);
    assert_eq!(ipc.read_bridge(), Some(BridgeToGame::default()));
    // A short file is grown, never shrunk.
    let path = temp_file("short");
    std::fs::write(&path, b"x").unwrap();
    let _ipc = Ipc::open(&path).expect("open");
    assert_eq!(std::fs::metadata(&path).unwrap().len(), FILE_SIZE as u64);
}

#[test]
fn two_mappings_see_each_other_and_both_directions_are_independent() {
    let path = temp_file("two");
    let dll = Ipc::open(&path).unwrap();
    let bridge = Ipc::open(&path).unwrap();
    dll.write_game(&game_payload(7));
    bridge.write_bridge(&bridge_payload(9));
    assert_eq!(bridge.read_game(), Some(game_payload(7)));
    assert_eq!(dll.read_bridge(), Some(bridge_payload(9)));
    assert_eq!(dll.game().sequence() % 2, 0);
}

#[test]
fn concurrent_readers_never_see_a_torn_payload() {
    let path = temp_file("concurrent");
    let writer_side = Arc::new(Ipc::open(&path).unwrap());
    writer_side.write_game(&game_payload(0));
    writer_side.write_bridge(&bridge_payload(0));
    let reader_side = Arc::new(Ipc::open(&path).unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = [0usize, 1]
        .into_iter()
        .map(|which| {
            let ipc = writer_side.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut k = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    if which == 0 {
                        ipc.write_game(&game_payload(k));
                    } else {
                        ipc.write_bridge(&bridge_payload(k));
                    }
                    k += 1;
                    // A short pause between writes: still tens of thousands of
                    // writes a second (the real sides write at 30-50 Hz), but a
                    // reader of the 5.7 KB version-5 payload is not starved by a
                    // writer that never stops (back to back, almost every read
                    // overlaps a write and is skipped, as a seqlock should).
                    for _ in 0..2000 {
                        std::hint::spin_loop();
                    }
                }
                k
            })
        })
        .collect();
    let readers: Vec<_> = (0..3)
        .map(|_| {
            let ipc = reader_side.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                let (mut good, mut missed, mut last) = (0u64, 0u64, (0u64, 0u64));
                while !stop.load(Ordering::Relaxed) {
                    match ipc.read_game() {
                        Some(g) => {
                            assert!(consistent_game(&g), "torn game payload at {}", g.game_heartbeat);
                            assert!(g.game_heartbeat >= last.0, "went back in time");
                            last.0 = g.game_heartbeat;
                            good += 1;
                        }
                        None => missed += 1,
                    }
                    match ipc.read_bridge() {
                        Some(b) => {
                            assert!(consistent_bridge(&b), "torn bridge payload at {}", b.bridge_heartbeat);
                            assert!(b.bridge_heartbeat >= last.1);
                            last.1 = b.bridge_heartbeat;
                            good += 1;
                        }
                        None => missed += 1,
                    }
                }
                (good, missed)
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(1500));
    stop.store(true, Ordering::Relaxed);
    let writes: u64 = writers.into_iter().map(|w| w.join().unwrap()).sum();
    let (mut good, mut missed) = (0, 0);
    for r in readers {
        let (g, m) = r.join().expect("a reader saw a torn payload");
        good += g;
        missed += m;
    }
    println!("writes {writes}, good reads {good}, overlapped-and-skipped {missed}");
    assert!(writes > 1000 && good > 1000, "writes {writes} reads {good}");
}

#[test]
fn a_writer_that_died_mid_write_is_taken_over_and_readers_do_not_hang() {
    let path = temp_file("crash");
    let a = Ipc::open(&path).unwrap();
    a.write_game(&game_payload(3));
    a.game().simulate_crash_mid_write();
    assert_eq!(a.game().sequence() % 2, 1);
    // Readers give up quickly instead of spinning forever.
    let t = Instant::now();
    assert_eq!(a.read_game(), None);
    assert!(t.elapsed() < Duration::from_millis(200));
    // The restarted writer (another mapping, as after a game restart) takes over.
    drop(a);
    let restarted = Ipc::open(&path).unwrap();
    assert_eq!(restarted.opened(), Opened::Kept);
    restarted.write_game(&game_payload(4));
    assert_eq!(restarted.game().sequence() % 2, 0);
    assert_eq!(restarted.read_game(), Some(game_payload(4)));
}

#[test]
fn both_sides_restart_in_any_order() {
    let path = temp_file("restart");
    // Bridge first, alone.
    let bridge = Ipc::open(&path).unwrap();
    bridge.write_bridge(&bridge_payload(1));
    // Game comes, writes, goes.
    let game = Ipc::open(&path).unwrap();
    assert_eq!(game.read_bridge(), Some(bridge_payload(1)));
    game.write_game(&game_payload(10));
    drop(game);
    // Bridge restarts while the game is gone: the game's last words stay.
    drop(bridge);
    let bridge = Ipc::open(&path).unwrap();
    assert_eq!(bridge.read_game(), Some(game_payload(10)));
    bridge.write_bridge(&bridge_payload(2));
    // Game restarts.
    let game = Ipc::open(&path).unwrap();
    assert_eq!(game.read_bridge(), Some(bridge_payload(2)));
    // The file removed under both (cleanup by the user): reopening recreates it.
    drop((game, bridge));
    std::fs::remove_file(&path).unwrap();
    let again = Ipc::open(&path).unwrap();
    assert_eq!(again.opened(), Opened::Initialized);
}

#[test]
fn liveness_tells_a_live_writer_from_a_gone_one() {
    let path = temp_file("live");
    let ipc = Ipc::open(&path).unwrap();
    let mut live = Liveness::default();
    for k in 1..5 {
        ipc.write_game(&game_payload(k));
        assert!(live.observe(ipc.read_game().unwrap().game_heartbeat, 100));
    }
    std::thread::sleep(Duration::from_millis(150));
    assert!(!live.observe(ipc.read_game().unwrap().game_heartbeat, 100));
}

const CHILD_ENV: &str = "COOP_IPC_TEST_CHILD_FILE";

/// Run as a separate process by `another_process_writes_while_this_one_reads`.
#[test]
#[ignore = "child half of a cross-process test"]
fn child_writer_process() {
    let Some(path) = std::env::var_os(CHILD_ENV) else { return };
    let ipc = Ipc::open(std::path::Path::new(&path)).unwrap();
    let end = Instant::now() + Duration::from_millis(1200);
    let mut k = 1u64;
    while Instant::now() < end {
        ipc.write_game(&game_payload(k));
        ipc.write_bridge(&bridge_payload(k));
        k += 1;
    }
    // Leave the last value marked so the parent knows the end.
    ipc.write_game(&game_payload(u64::from(u32::MAX)));
}

#[test]
fn another_process_writes_while_this_one_reads() {
    let path = temp_file("process");
    let ipc = Ipc::open(&path).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_writer_process", "--ignored", "--quiet", "--test-threads=1"])
        .env(CHILD_ENV, &path)
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn child");
    let (mut seen, mut distinct, mut last) = (0u64, 0u64, 0u64);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(g) = ipc.read_game().filter(|g| g.game_heartbeat != 0) {
            assert!(consistent_game(&g), "torn cross-process payload {}", g.game_heartbeat);
            seen += 1;
            if g.game_heartbeat != last {
                distinct += 1;
                last = g.game_heartbeat;
            }
            if g.game_heartbeat == u64::from(u32::MAX) {
                break;
            }
        }
        if let Some(b) = ipc.read_bridge().filter(|b| b.bridge_heartbeat != 0) {
            assert!(consistent_bridge(&b), "torn cross-process bridge payload");
        }
        assert!(Instant::now() < deadline, "child never finished");
    }
    assert!(child.wait().unwrap().success());
    println!("cross-process: {seen} consistent reads, {distinct} distinct values");
    assert!(distinct > 100, "{distinct}");
}
