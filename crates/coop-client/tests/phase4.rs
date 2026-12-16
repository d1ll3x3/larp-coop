//! End-to-end Phase 4 test: two real `coop-client` processes talking through
//! one real `coop-server` over localhost UDP, covering:
//! 1. OneSync cell authority (`ZoneAssignment`, `solo=false`, single owner).
//! 2. Linked occupant sync + server-paced spawn ramp (`PopVehBatch`/`PopPedBatch`).
//! 3. Mission Wingman `PopEntityImpact` (hostile damage routed back to owner;
//!    friendly mission NPC impact dropped server-side).
//! 4. Co-op `ActivityEngine` lifecycle via launcher IPC mailbox (`ActivityCmd` ->
//!    `ActivityStatus`, shared waypoint, cancel).

use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use coop_ipc::{EventKind, Ipc, IpcEvent, LocalPopSnapshot, LocalSnapshot, PopPedSlot, PopVehSlot};
use coop_proto::{
    DRIVER_SEAT, PRIMARY_MODEL_KEY, PopPedKind, PopProfile, PopVehKind, SECONDARY_MODEL_KEY, VehicleKind, activity,
    pop_pflag, vflag,
};

struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_udp_port() -> u16 {
    let s = UdpSocket::bind("127.0.0.1:0").expect("ephemeral bind");
    s.local_addr().unwrap().port()
}

fn server_exe() -> PathBuf {
    let client = PathBuf::from(env!("CARGO_BIN_EXE_coop-client"));
    let dir = client.parent().expect("bin dir");
    let exe = dir.join(format!("coop-server{}", std::env::consts::EXE_SUFFIX));
    assert!(exe.is_file(), "coop-server binary not built next to coop-client at {}", exe.display());
    exe
}

fn wait_until(ms: u64, what: &str, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out after {ms} ms waiting for: {what}");
}

fn spawn_client(port: u16, secret: &str, name: &str, ipc: &Path) -> Guard {
    Guard(
        Command::new(env!("CARGO_BIN_EXE_coop-client"))
            .args([
                "--server",
                &format!("127.0.0.1:{port}"),
                "--secret",
                secret,
                "--name",
                name,
                "--ipc",
                ipc.to_str().unwrap(),
                "--interp-delay-ms",
                "40",
                "--duration",
                "30",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn coop-client"),
    )
}

#[test]
fn phase4_zones_population_wingman_impact_and_activities_end_to_end() {
    let port = free_udp_port();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("phase4-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ipc1_path = dir.join("c1.ipc");
    let ipc2_path = dir.join("c2.ipc");
    let secret = "phase4-e2e-secret";

    let _srv = Guard(
        Command::new(server_exe())
            .args([
                "--bind",
                &format!("127.0.0.1:{port}"),
                "--secret",
                secret,
                "--pop-profile",
                "light",
                "--duration",
                "30",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn coop-server"),
    );
    std::thread::sleep(Duration::from_millis(200));

    let _c1 = spawn_client(port, secret, "Owner", &ipc1_path);
    wait_until(4_000, "c1 ipc", || ipc1_path.exists());
    let ipc1 = Ipc::open(&ipc1_path).unwrap();
    wait_until(4_000, "c1 connected", || ipc1.header().server_connected);

    let _c2 = spawn_client(port, secret, "Mirror", &ipc2_path);
    wait_until(4_000, "c2 ipc", || ipc2_path.exists());
    let ipc2 = Ipc::open(&ipc2_path).unwrap();
    wait_until(4_000, "c2 connected", || ipc2.header().server_connected);

    let mut hb1 = 1u64;
    let mut hb2 = 1u64;
    let mut t_ms = 100u32;
    let mut tick_both = |pop1: Option<&LocalPopSnapshot>| {
        hb1 += 1;
        hb2 += 1;
        t_ms += 33;
        let loc1 = LocalSnapshot { valid: 1, time_ms: t_ms, model_key: PRIMARY_MODEL_KEY, pos: [20.0, 20.0, 5.0], health: 200, max_health: 200, ..LocalSnapshot::default() };
        let loc2 = LocalSnapshot { valid: 1, time_ms: t_ms, model_key: SECONDARY_MODEL_KEY, pos: [30.0, 20.0, 5.0], health: 200, max_health: 200, ..LocalSnapshot::default() };
        ipc1.write_local(&loc1);
        ipc2.write_local(&loc2);
        if let Some(p) = pop1 {
            ipc1.write_pop_local(p);
        }
        ipc1.header_raw().ped_pool_pct.store(25, Ordering::Relaxed);
        ipc1.header_raw().veh_pool_pct.store(20, Ordering::Relaxed);
        ipc1.header_raw().alloc_frag_pct.store(12, Ordering::Relaxed);
        ipc2.header_raw().ped_pool_pct.store(25, Ordering::Relaxed);
        ipc2.header_raw().veh_pool_pct.store(20, Ordering::Relaxed);
        ipc2.header_raw().alloc_frag_pct.store(12, Ordering::Relaxed);
        ipc1.header_raw().game_heartbeat.store(hb1, Ordering::Release);
        ipc2.header_raw().game_heartbeat.store(hb2, Ordering::Release);
    };

    // 1. Both players in cell (0,0) -> shared zone, Owner (#1) owns, Mirror (#2) mirrors.
    wait_until(4_000, "shared cell assignment", || {
        tick_both(None);
        let z1 = ipc1.read_pop_remote_boxed().map(|r| r.zone);
        let z2 = ipc2.read_pop_remote_boxed().map(|r| r.zone);
        z1.is_some_and(|z| z.solo == 0 && z.is_owner == 1 && z.owner_id == 1 && z.profile == PopProfile::Light as u8)
            && z2.is_some_and(|z| z.solo == 0 && z.is_owner == 0 && z.owner_id == 1 && z.profile == PopProfile::Light as u8)
    });

    // 2. Owner publishes 1 police vehicle (#100) + seated cop driver (#200) + hostile mission ped (#201) + friendly mission ped (#202).
    let mut pop1 = LocalPopSnapshot::boxed_default();
    pop1.veh_count = 1;
    pop1.vehs[0] = PopVehSlot {
        active: 1,
        kind: PopVehKind::Police as u8,
        veh_kind: VehicleKind::Ground as u8,
        steer_i8: 35,
        net_id: 100,
        entity_gen: 1,
        flags: vflag::SIRENS | vflag::ENGINE_ON | vflag::ON_WHEELS | vflag::POLICE_UNIT,
        priority_tier: 0,
        pop_type: 5,
        look_hash: 0,
        model_hash: 0x3d45_e1e6_9ec0_9232,
        pos: [24.0, 22.0, 5.0],
        vel: [4.0, 0.0, 0.0],
        rot: [0.0, 0.0, 1.0],
        age_ms: 0,
    };
    pop1.ped_count = 3;
    pop1.peds[0] = PopPedSlot {
        active: 1,
        kind: PopPedKind::Police as u8,
        seat: DRIVER_SEAT,
        net_id: 200,
        veh_net_id: 100,
        flags: pop_pflag::COMBAT | pop_pflag::IN_VEH,
        health: 200,
        weapon: 0x1b06_d571,
        model_hash: 0x6b13_b6b4_3f95_9856,
        pos: [24.0, 22.0, 5.0],
        vel: [4.0, 0.0, 0.0],
        heading: 1.0,
        ..PopPedSlot::default()
    };
    pop1.peds[1] = PopPedSlot {
        active: 1,
        kind: PopPedKind::MissionHostile as u8,
        seat: 0,
        net_id: 201,
        veh_net_id: 0,
        flags: pop_pflag::COMBAT,
        health: 150,
        weapon: 0x1b06_d571,
        model_hash: 0x6b13_b6b4_3f95_9856,
        pos: [26.0, 20.0, 5.0],
        ..PopPedSlot::default()
    };
    pop1.peds[2] = PopPedSlot {
        active: 1,
        kind: PopPedKind::Ambient as u8,
        seat: 0,
        net_id: 202,
        veh_net_id: 0,
        flags: pop_pflag::MISSION_FRIENDLY,
        health: 200,
        weapon: 0,
        model_hash: 0xfbf1_dae4_1545_b75d,
        pos: [22.0, 20.0, 5.0],
        ..PopPedSlot::default()
    };

    // Wait for server-paced spawn ramp to deliver the vehicle + all 3 peds cleanly to Mirror (#2).
    let mut veh_canon_id = 0u16;
    let mut hostile_canon_id = 0u16;
    let mut friendly_canon_id = 0u16;
    wait_until(5_000, "Mirror receives linked police car, seated driver, hostile & friendly mission peds", || {
        tick_both(Some(&pop1));
        if let Some(rem) = ipc2.read_pop_remote_boxed() {
            let veh = rem.vehs.iter().find(|v| v.active != 0 && v.kind == PopVehKind::Police as u8);
            let driver = rem.peds.iter().find(|p| p.active != 0 && p.kind == PopPedKind::Police as u8 && p.seat == DRIVER_SEAT);
            let hostile = rem.peds.iter().find(|p| p.active != 0 && p.kind == PopPedKind::MissionHostile as u8);
            let friendly = rem.peds.iter().find(|p| p.active != 0 && p.flags & pop_pflag::MISSION_FRIENDLY != 0);
            if let (Some(v), Some(d), Some(h), Some(f)) = (veh, driver, hostile, friendly)
                && d.veh_net_id == u32::from(v.net_id)
            {
                veh_canon_id = v.net_id;
                hostile_canon_id = h.net_id;
                friendly_canon_id = f.net_id;
                return true;
            }
        }
        false
    });

    // 2b. Exact vehicle recipe appearance sync across Owner -> Server (id translation) -> Mirror (2 chunks).
    let want_recipes: Vec<u32> = (1..=160u32).map(|i| i.wrapping_mul(0x9e37_79b1)).collect();
    let look_out = coop_ipc::VehLookSlot::new(true, 100, coop_proto::VEH_LOOK_FULL, 0xdead_beef, &want_recipes);
    // SAFETY: sole producer for `ipc1.veh_look_g2c` in this test.
    unsafe { assert!(ipc1.push_veh_look_to_client(&look_out)) };
    let mut got_look: Option<coop_ipc::VehLookSlot> = None;
    wait_until(3_000, "Mirror receives reassembled 160-recipe appearance for canonical pop vehicle", || {
        tick_both(Some(&pop1));
        // SAFETY: sole consumer for `ipc2.veh_look_c2g`.
        while let Some(slot) = unsafe { ipc2.pop_veh_look_from_client() } {
            if slot.is_pop != 0 && slot.net_id == u32::from(veh_canon_id) {
                got_look = Some(slot);
            }
        }
        got_look.is_some()
    });
    let got_look = got_look.expect("mirror vehicle look");
    assert_eq!(got_look.mode, coop_proto::VEH_LOOK_FULL);
    assert_eq!(got_look.look_hash, 0xdead_beef);
    assert_eq!(got_look.as_slice(), want_recipes.as_slice());

    // 3. Mission Wingman PopEntityImpact:
    //    - Friendly NPC hit MUST be discarded server-side.
    //    - Hostile mission NPC hit MUST reach Owner (#1) translated back to local net_id = 201!
    // SAFETY: sole producer for `ipc2.game_to_client` in this test.
    unsafe {
        assert!(ipc2.game_to_client().push(IpcEvent::pop_entity_impact(false, friendly_canon_id, 50, 0x1b06_d571, -1, [22.0, 20.0, 5.0])));
        assert!(ipc2.game_to_client().push(IpcEvent::pop_entity_impact(false, hostile_canon_id, 45, 0x1b06_d571, 21030, [26.0, 20.0, 5.0])));
    }
    let mut got_hostile_hit = false;
    let mut got_friendly_hit = false;
    wait_until(3_000, "Owner receives Mission Wingman hostile PopEntityImpact (local id 201)", || {
        tick_both(Some(&pop1));
        // SAFETY: sole consumer for `ipc1.client_to_game`.
        while let Some(ev) = unsafe { ipc1.client_to_game().pop() } {
            if ev.event_kind() == EventKind::PopEntityImpact {
                let (nid, dmg) = ev.pop_impact_net_id_and_damage();
                if nid == 201 && dmg == 45 && ev.bone() == 21030 {
                    got_hostile_hit = true;
                }
                if nid == 202 {
                    got_friendly_hit = true;
                }
            }
        }
        got_hostile_hit
    });
    assert!(!got_friendly_hit, "friendly mission NPC hit must be dropped server-side");

    // 4. Co-op Activity lifecycle via launcher IPC mailbox: Start Holdout -> Countdown -> Cancel.
    ipc1.submit_activity_cmd(activity::ACTION_START, activity::KIND_HOLDOUT, 20);
    wait_until(3_000, "both clients receive Holdout countdown ActivityStatus", || {
        tick_both(Some(&pop1));
        let h1 = ipc1.header();
        let h2 = ipc2.header();
        h1.activity_kind == activity::KIND_HOLDOUT
            && h1.activity_state == 2
            && h2.activity_kind == activity::KIND_HOLDOUT
            && h2.activity_state == 2
    });

    ipc1.submit_activity_cmd(activity::ACTION_STOP, 0, 0);
    wait_until(3_000, "Holdout cancelled -> Idle", || {
        tick_both(Some(&pop1));
        ipc2.header().activity_state == 0
    });
}

#[test]
fn phase4_50hz_ipc_interpolation_eliminates_10hz_batch_staircase_and_snaps_teleports() {
    let port = free_udp_port();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("phase4-smooth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ipc1_path = dir.join("owner.ipc");
    let ipc2_path = dir.join("mirror.ipc");
    let secret = "phase4-smooth-secret";

    let _srv = Guard(
        Command::new(server_exe())
            .args([
                "--bind",
                &format!("127.0.0.1:{port}"),
                "--secret",
                secret,
                "--pop-profile",
                "light",
                "--duration",
                "30",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn coop-server"),
    );
    std::thread::sleep(Duration::from_millis(150));

    let _c1 = spawn_client(port, secret, "OwnerSmooth", &ipc1_path);
    wait_until(4_000, "owner ipc", || ipc1_path.exists());
    let ipc1 = Ipc::open(&ipc1_path).unwrap();
    wait_until(4_000, "owner connected", || ipc1.header().server_connected);

    let _c2 = spawn_client(port, secret, "MirrorSmooth", &ipc2_path);
    wait_until(4_000, "mirror ipc", || ipc2_path.exists());
    let ipc2 = Ipc::open(&ipc2_path).unwrap();
    wait_until(4_000, "mirror connected", || ipc2.header().server_connected);

    let mut hb = 1u64;
    let mut sim_ms = 100u32;
    let publish = |ipc1: &Ipc, ipc2: &Ipc, hb: &mut u64, sim_ms: &mut u32, pop: Option<&LocalPopSnapshot>| {
        *hb += 1;
        *sim_ms = sim_ms.wrapping_add(18);
        let loc1 = LocalSnapshot { valid: 1, time_ms: *sim_ms, model_key: PRIMARY_MODEL_KEY, pos: [40.0, 20.0, 5.0], health: 200, max_health: 200, ..LocalSnapshot::default() };
        let loc2 = LocalSnapshot { valid: 1, time_ms: *sim_ms, model_key: SECONDARY_MODEL_KEY, pos: [45.0, 20.0, 5.0], health: 200, max_health: 200, ..LocalSnapshot::default() };
        ipc1.write_local(&loc1);
        ipc2.write_local(&loc2);
        if let Some(p) = pop {
            ipc1.write_pop_local(p);
        }
        ipc1.header_raw().ped_pool_pct.store(20, Ordering::Relaxed);
        ipc1.header_raw().veh_pool_pct.store(20, Ordering::Relaxed);
        ipc1.header_raw().alloc_frag_pct.store(10, Ordering::Relaxed);
        ipc2.header_raw().ped_pool_pct.store(20, Ordering::Relaxed);
        ipc2.header_raw().veh_pool_pct.store(20, Ordering::Relaxed);
        ipc2.header_raw().alloc_frag_pct.store(10, Ordering::Relaxed);
        ipc1.header_raw().game_heartbeat.store(*hb, Ordering::Release);
        ipc2.header_raw().game_heartbeat.store(*hb, Ordering::Release);
    };

    wait_until(4_000, "shared cell active", || {
        publish(&ipc1, &ipc2, &mut hb, &mut sim_ms, None);
        ipc2.read_pop_remote_boxed().is_some_and(|r| r.zone.solo == 0 && r.zone.is_owner == 0 && r.zone.owner_id == 1)
    });

    let make_pop = |veh_x: f32, veh_vx: f32, ped_x: f32, ped_vx: f32| -> Box<LocalPopSnapshot> {
        let mut pop = LocalPopSnapshot::boxed_default();
        pop.veh_count = 1;
        pop.ped_count = 1;
        pop.vehs[0] = PopVehSlot {
            active: 1,
            kind: PopVehKind::Ambient as u8,
            veh_kind: VehicleKind::Ground as u8,
            steer_i8: 0,
            net_id: 301,
            entity_gen: 1,
            flags: vflag::ENGINE_ON | vflag::ON_WHEELS,
            priority_tier: 0,
            pop_type: 5,
            look_hash: 0,
            model_hash: 0x3d45_e1e6_9ec0_9232,
            pos: [veh_x, 20.0, 5.0],
            vel: [veh_vx, 0.0, 0.0],
            rot: [0.0, 0.0, 4.712],
            age_ms: 0,
        };
        pop.peds[0] = PopPedSlot {
            active: 1,
            kind: PopPedKind::Ambient as u8,
            seat: 0,
            priority_tier: 0,
            net_id: 401,
            entity_gen: 1,
            veh_net_id: 0,
            flags: 0,
            health: 200,
            weapon: 0,
            variation_hash: 0,
            model_hash: 0xfbf1_dae4_1545_b75d,
            pos: [ped_x, 22.0, 5.0],
            vel: [ped_vx, 0.0, 0.0],
            heading: 4.712,
            age_ms: 0,
        };
        pop
    };

    // Wait for both mirrored traffic car and ambient ped to ramp onto Mirror (#2).
    let init_pop = make_pop(15.0, 14.0, 20.0, 2.0);
    wait_until(4_000, "mirror receives initial traffic vehicle and ambient ped", || {
        publish(&ipc1, &ipc2, &mut hb, &mut sim_ms, Some(&init_pop));
        ipc2.read_pop_remote_boxed().is_some_and(|r| {
            r.vehs.iter().any(|v| v.active != 0) && r.peds.iter().any(|p| p.active != 0)
        })
    });

    // Stream continuous motion on Owner (car at 14 m/s, ped at 2 m/s) for 800 ms while polling Mirror IPC at ~55 Hz.
    let drive_start = Instant::now();
    let mut veh_xs: Vec<f32> = Vec::new();
    let mut ped_xs: Vec<f32> = Vec::new();
    while drive_start.elapsed() < Duration::from_millis(800) {
        let dt = drive_start.elapsed().as_secs_f32();
        let cur_pop = make_pop(15.0 + 14.0 * dt, 14.0, 20.0 + 2.0 * dt, 2.0);
        publish(&ipc1, &ipc2, &mut hb, &mut sim_ms, Some(&cur_pop));
        if let Some(rem) = ipc2.read_pop_remote_boxed() {
            if let Some(v) = rem.vehs.iter().find(|v| v.active != 0) {
                veh_xs.push(v.pos[0]);
            }
            if let Some(p) = rem.peds.iter().find(|p| p.active != 0) {
                ped_xs.push(p.pos[0]);
            }
        }
        std::thread::sleep(Duration::from_millis(18));
    }

    // 1. Strictly monotonic forward progress (zero backward sawtooth snaps across 10 Hz batches).
    for pair in veh_xs.windows(2) {
        assert!(
            pair[1] >= pair[0] - 1e-3,
            "mirrored vehicle snapped backward across 10 Hz batch: {} -> {} (all={veh_xs:?})",
            pair[0],
            pair[1]
        );
    }
    for pair in ped_xs.windows(2) {
        assert!(
            pair[1] >= pair[0] - 1e-3,
            "mirrored pedestrian snapped backward across 10 Hz batch: {} -> {} (all={ped_xs:?})",
            pair[0],
            pair[1]
        );
    }

    // 2. Continuous 50 Hz sub-batch interpolation produces many distinct intermediate positions
    //    (far more than the ~7-8 raw 10 Hz network batches sent over 800 ms).
    let count_distinct = |xs: &[f32]| -> usize {
        let mut d = 0usize;
        let mut last = f32::NEG_INFINITY;
        for &x in xs {
            if (x - last).abs() > 1e-3 {
                d += 1;
                last = x;
            }
        }
        d
    };
    let veh_distinct = count_distinct(&veh_xs);
    let ped_distinct = count_distinct(&ped_xs);
    assert!(
        veh_distinct >= 14,
        "expected smooth 50 Hz intermediate vehicle positions (>= 14 distinct), got {veh_distinct}: {veh_xs:?}"
    );
    assert!(
        ped_distinct >= 14,
        "expected smooth 50 Hz intermediate pedestrian positions (>= 14 distinct), got {ped_distinct}: {ped_xs:?}"
    );

    // 3. Large teleport / recycle jump (> 25 m, e.g. -> x = 75.0) snaps cleanly without sliding across the map.
    let last_veh_x = *veh_xs.last().unwrap();
    let teleport_pop = make_pop(75.0, 0.0, 22.0, 0.0);
    let mut saw_mid_map_slide = false;
    wait_until(2_000, "vehicle snaps cleanly across > 25 m jump", || {
        publish(&ipc1, &ipc2, &mut hb, &mut sim_ms, Some(&teleport_pop));
        if let Some(rem) = ipc2.read_pop_remote_boxed()
            && let Some(v) = rem.vehs.iter().find(|v| v.active != 0)
        {
            if v.pos[0] > last_veh_x + 8.0 && v.pos[0] < 70.0 {
                saw_mid_map_slide = true;
            }
            return (v.pos[0] - 75.0).abs() < 0.5;
        }
        false
    });
    assert!(!saw_mid_map_slide, "teleport > 25 m must snap cleanly without interpolating across the map");
}
