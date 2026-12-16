//! Beta.4 end-to-end world & network integration tests against real `coop-server`
//! and `coop-client` processes over UDP + `coop-ipc` v28.
//!
//! Covers:
//! 1. Natural wanted drop to zero WITHOUT `CMD_HEAL_CLEAR_WANTED` while a bare passive
//!    observer stays connected (never pinning `WantedBook`), active legitimate player
//!    preservation of wanted search, and wanted-raiser cell authority with zero double flip.
//! 2. `qa-peer mirror-host` scenario raising and clearing wanted against a live real-engine
//!    Mirror peer plus a passive observer, cleanly returning authority on exit.
//! 3. Moving-traffic & police priority ahead of nearby parked cars, strict `PARENT_SHARED_VEH`
//!    validation, reciprocal occupant detachment on `VehicleDespawn`, and per-ID `--entities`
//!    JSON diagnostics in `coop-client inspect`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use coop_ipc::{EventKind, Ipc, IpcEvent, LocalPopSnapshot, LocalSnapshot, PopPedSlot, PopVehSlot};
use coop_proto::{PopPedKind, PopVehKind, ReviveKind, VehicleKind, pflag, pop_pflag, vflag};

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|s| s.local_addr())
        .map(|a| a.port())
        .expect("free UDP port")
}

fn server_bin() -> PathBuf {
    let client = PathBuf::from(env!("CARGO_BIN_EXE_coop-client"));
    client
        .parent()
        .unwrap()
        .join(if cfg!(windows) { "coop-server.exe" } else { "coop-server" })
}

fn test_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("beta4-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn_server(port: u16, secret: &str, log_path: &Path) -> Proc {
    let bin = server_bin();
    assert!(bin.is_file(), "build coop-server first at {}", bin.display());
    Proc(
        Command::new(bin)
            .args([
                "--bind",
                &format!("127.0.0.1:{port}"),
                "--secret",
                secret,
                "--max-players",
                "4",
                "--pop-profile",
                "full",
                "--log",
                log_path.to_str().unwrap(),
                "--duration",
                "90",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("coop-server starts"),
    )
}

fn spawn_client(port: u16, secret: &str, name: &str, role: &str, ipc: &Path, log: &Path) -> Proc {
    Proc(
        Command::new(env!("CARGO_BIN_EXE_coop-client"))
            .args([
                "--server",
                &format!("127.0.0.1:{port}"),
                "--secret",
                secret,
                "--name",
                name,
                "--role",
                role,
                "--ipc",
                ipc.to_str().unwrap(),
                "--log",
                log.to_str().unwrap(),
                "--duration",
                "80",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("coop-client starts"),
    )
}

struct SimGame {
    ipc: Ipc,
    loc: LocalSnapshot,
    hb: u64,
    real_engine: bool,
    events: Vec<IpcEvent>,
}

impl SimGame {
    fn open(path: &Path, pos: [f32; 3], real_engine: bool) -> SimGame {
        let end = Instant::now() + Duration::from_secs(6);
        loop {
            if let Ok(ipc) = Ipc::open_existing(path) {
                let mut loc = LocalSnapshot {
                    valid: 1,
                    health: 200,
                    max_health: 200,
                    pos,
                    heading: 1.0,
                    model_key: coop_proto::PRIMARY_MODEL_KEY,
                    ..LocalSnapshot::default()
                };
                loc.outfit.model = coop_proto::PRIMARY_MODEL_KEY;
                return SimGame { ipc, loc, hb: 0, real_engine, events: Vec::new() };
            }
            assert!(Instant::now() < end, "IPC {} did not appear", path.display());
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn tick(&mut self) {
        self.hb += 1;
        let hdr = self.ipc.header_raw();
        if self.real_engine {
            hdr.ped_pool_pct.store(22, Ordering::Relaxed);
            hdr.veh_pool_pct.store(18, Ordering::Relaxed);
            hdr.alloc_frag_pct.store(10, Ordering::Relaxed);
            hdr.script_veh_used.store(4, Ordering::Relaxed);
            hdr.script_veh_cap.store(100, Ordering::Relaxed);
            hdr.pending_veh_used.store(0, Ordering::Relaxed);
        }
        hdr.game_heartbeat.store(self.hb, Ordering::Release);
        self.loc.time_ms = (self.hb as u32) * 30;
        self.ipc.write_local(&self.loc);
        // SAFETY: test is the sole consumer of `client_to_game` for this simulated game.
        while let Some(ev) = unsafe { self.ipc.client_to_game().pop() } {
            self.events.push(ev);
        }
    }

    fn apply_party_wanted(&mut self) {
        if let Some(c) = self.ipc.read_client() {
            let p = c.party;
            if p.wanted_epoch != 0 && p.wanted_epoch != self.loc.wanted_epoch {
                self.loc.wanted_level = if p.party_wanted == 0 {
                    0
                } else {
                    self.loc.wanted_level.max(p.party_wanted)
                };
                self.loc.wanted_epoch = p.wanted_epoch;
            }
        }
    }

    fn party_wanted(&self) -> u8 {
        self.ipc.header().party_wanted
    }

    fn is_owner(&self) -> bool {
        self.ipc
            .read_pop_remote_boxed()
            .is_some_and(|r| r.zone.solo == 0 && r.zone.is_owner != 0)
    }

    fn is_mirror(&self) -> bool {
        self.ipc
            .read_pop_remote_boxed()
            .is_some_and(|r| r.zone.solo == 0 && r.zone.is_owner == 0)
    }
}

fn wait_until(games: &mut [&mut SimGame], timeout_ms: u64, what: &str, mut cond: impl FnMut(&mut [&mut SimGame]) -> bool) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        for g in games.iter_mut() {
            g.tick();
        }
        if cond(games) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn natural_wanted_clear_without_cmd_heal_with_passive_observer_and_active_peer_preservation() {
    let dir = test_dir("wanted-natural");
    let port = free_port();
    let secret = "beta4-natural-wanted";
    let srv_log = dir.join("server.log");
    let _srv = spawn_server(port, secret, &srv_log);

    let p1_ipc = dir.join("p1.ipc");
    let p2_ipc = dir.join("p2.ipc");
    let obs_ipc = dir.join("obs.ipc");
    let _c1 = spawn_client(port, secret, "RealPrimary", "primary", &p1_ipc, &dir.join("p1.log"));
    let mut g1 = SimGame::open(&p1_ipc, [40.0, 40.0, 5.0], true);
    let _c2 = spawn_client(port, secret, "RealSecondary", "secondary", &p2_ipc, &dir.join("p2.log"));
    let mut g2 = SimGame::open(&p2_ipc, [48.0, 40.0, 5.0], true);
    // Ensure Primary and Secondary claim their story slots before the `auto` passive observer joins.
    wait_until(&mut [&mut g1, &mut g2], 6_000, "Primary and Secondary connected", |gs| {
        gs[0].ipc.header().server_connected && gs[1].ipc.header().server_connected
    });
    // Bare passive observer: connects with no game engine and NEVER sends WantedReport!
    let _obs = Proc(
        Command::new(env!("CARGO_BIN_EXE_coop-client"))
            .args([
                "--server",
                &format!("127.0.0.1:{port}"),
                "--secret",
                secret,
                "--name",
                "PassiveObserver",
                "--role",
                "auto",
                "--ipc",
                obs_ipc.to_str().unwrap(),
                "--log",
                dir.join("obs.log").to_str().unwrap(),
                "--duration",
                "80",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("observer coop-client starts"),
    );

    // Wait for all 3 clients to connect and for g1/g2 to establish shared Owner/Mirror zone & initial wanted epoch.
    wait_until(&mut [&mut g1, &mut g2], 8_000, "initial connection and shared zone", |gs| {
        for g in gs.iter_mut() {
            g.apply_party_wanted();
        }
        let obs_connected = Ipc::open_existing(&obs_ipc).is_ok_and(|i| i.header().server_connected);
        obs_connected
            && gs[0].ipc.header().server_connected
            && gs[1].ipc.header().server_connected
            && gs[0].loc.wanted_epoch != 0
            && gs[1].loc.wanted_epoch != 0
            && gs[0].is_owner()
            && gs[1].is_mirror()
    });

    // 1. Real Primary #1 commits a crime naturally -> party wanted rises to 2; Secondary #2 mirrors 2.
    g1.loc.wanted_level = 2;
    wait_until(&mut [&mut g1, &mut g2], 6_000, "party wanted rises to 2 on both active peers and observer", |gs| {
        for g in gs.iter_mut() {
            g.apply_party_wanted();
        }
        let obs_w = Ipc::open_existing(&obs_ipc).map_or(0, |i| i.header().party_wanted);
        gs[0].party_wanted() == 2
            && gs[1].party_wanted() == 2
            && gs[1].loc.wanted_level == 2
            && gs[0].loc.wanted_epoch == gs[1].loc.wanted_epoch
            && obs_w == 2
    });

    // 2. Active legitimate player preservation: #1 drops naturally to 0 while #2 STILL has 2 stars.
    //    NO CMD_HEAL_CLEAR_WANTED is ever sent! Party wanted MUST stay 2 because #2 is actively wanted.
    g1.loc.wanted_level = 0;
    let hold_until = Instant::now() + Duration::from_millis(1_100);
    while Instant::now() < hold_until {
        g1.tick();
        g2.tick();
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(g1.party_wanted(), 2, "active legitimate player #2 must keep party wanted at 2");
    assert_eq!(g2.party_wanted(), 2, "player #2 must preserve its active wanted level");

    // 3. Natural drop to zero WITHOUT CMD_HEAL_CLEAR_WANTED while PassiveObserver never reports:
    //    Once #2 also drops naturally to 0 at the current epoch, party wanted MUST clear to 0!
    g2.loc.wanted_level = 0;
    wait_until(
        &mut [&mut g1, &mut g2],
        5_000,
        "party wanted clears naturally to 0 without CMD_HEAL_CLEAR_WANTED despite passive observer",
        |gs| {
            for g in gs.iter_mut() {
                g.apply_party_wanted();
            }
            let obs_w = Ipc::open_existing(&obs_ipc).map_or(99, |i| i.header().party_wanted);
            gs[0].party_wanted() == 0 && gs[1].party_wanted() == 0 && obs_w == 0
        },
    );

    // 4. Secondary #2 commits a crime naturally -> takes cell authority via WantedPriority,
    //    and keeps ownership without a double flip when both naturally drop back to 0!
    g2.loc.wanted_level = 2;
    wait_until(&mut [&mut g1, &mut g2], 6_000, "wanted raiser #2 takes cell authority", |gs| {
        for g in gs.iter_mut() {
            g.apply_party_wanted();
        }
        gs[0].party_wanted() == 2
            && gs[1].party_wanted() == 2
            && gs[1].is_owner()
            && gs[0].is_mirror()
    });

    g1.loc.wanted_level = 0;
    g2.loc.wanted_level = 0;
    wait_until(&mut [&mut g1, &mut g2], 6_000, "natural clear keeps #2 as owner without double handover", |gs| {
        for g in gs.iter_mut() {
            g.apply_party_wanted();
        }
        gs[0].party_wanted() == 0 && gs[1].party_wanted() == 0
    });
    let stable_until = Instant::now() + Duration::from_millis(600);
    while Instant::now() < stable_until {
        g1.tick();
        g2.tick();
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(g2.is_owner(), "clearing wanted naturally must not force a double handover back to #1");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mirror_host_scenario_clears_wanted_against_real_peer_and_observer() {
    let dir = test_dir("mirror-host-live");
    let port = free_port();
    let secret = "beta4-mirror-host";
    let srv_log = dir.join("server.log");
    let _srv = spawn_server(port, secret, &srv_log);

    let real_ipc = dir.join("real.ipc");
    let bot_ipc = dir.join("bot.ipc");
    let obs_ipc = dir.join("obs.ipc");
    let _c_real = spawn_client(port, secret, "RealGuest", "secondary", &real_ipc, &dir.join("real.log"));
    let _c_bot = spawn_client(port, secret, "QABot", "primary", &bot_ipc, &dir.join("bot.log"));
    let _c_obs = spawn_client(port, secret, "PassiveObs", "auto", &obs_ipc, &dir.join("obs.log"));

    let mut real = SimGame::open(&real_ipc, [100.0, 100.0, 5.0], true);
    wait_until(&mut [&mut real], 6_000, "real guest connected", |gs| gs[0].ipc.header().server_connected);

    // Wait for bot IPC to exist before spawning qa-peer bridge.
    let end = Instant::now() + Duration::from_secs(5);
    while Ipc::open_existing(&bot_ipc).is_err() {
        real.tick();
        assert!(Instant::now() < end, "bot IPC did not appear");
        std::thread::sleep(Duration::from_millis(30));
    }

    let mut qa = Command::new(env!("CARGO_BIN_EXE_coop-client"))
        .args([
            "bridge",
            "--ipc",
            bot_ipc.to_str().unwrap(),
            "qa-peer",
            "--scenario",
            "mirror-host",
            "--origin",
            "100,100,5",
            "--duration",
            "26",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("qa-peer mirror-host starts");

    let mut saw_wanted_two = false;
    let mut saw_cleared_zero = false;
    let deadline = Instant::now() + Duration::from_secs(34);
    let status = loop {
        real.tick();
        // Real game applies server WantedLevel epochs faithfully (stays at 2 until server broadcasts 0!).
        real.apply_party_wanted();
        let pw = real.party_wanted();
        if pw == 2 {
            saw_wanted_two = true;
        }
        if saw_wanted_two && pw == 0 {
            saw_cleared_zero = true;
        }
        if let Some(st) = qa.try_wait().expect("poll qa-peer") {
            break st;
        }
        assert!(Instant::now() < deadline, "qa-peer mirror-host timed out");
        std::thread::sleep(Duration::from_millis(30));
    };

    let mut stderr = String::new();
    if let Some(mut err) = qa.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut err, &mut stderr);
    }
    assert!(status.success(), "mirror-host qa-peer must pass against real peer holding stars; stderr:\n{stderr}");
    assert!(saw_wanted_two, "real peer must observe party_wanted=2 during mirror-host");
    assert!(saw_cleared_zero, "real peer must observe party_wanted=0 after mirror-host explicit clear");

    // Once mirror-host releases sim_owner on exit, authority returns cleanly to real player!
    wait_until(&mut [&mut real], 5_000, "authority returns to real game after mirror-host exit", |gs| {
        gs[0].is_owner() || gs[0].ipc.read_pop_remote_boxed().is_some_and(|r| r.zone.solo != 0)
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn traffic_priority_shared_parent_cleanup_and_per_id_inspect_end_to_end() {
    let dir = test_dir("traffic-parent-inspect");
    let port = free_port();
    let secret = "beta4-traffic-inspect";
    let srv_log = dir.join("server.log");
    let _srv = spawn_server(port, secret, &srv_log);

    let host_ipc = dir.join("host.ipc");
    let guest_ipc = dir.join("guest.ipc");
    let _c1 = spawn_client(port, secret, "HostOwner", "primary", &host_ipc, &dir.join("host.log"));
    let _c2 = spawn_client(port, secret, "GuestMirror", "secondary", &guest_ipc, &dir.join("guest.log"));

    let mut host = SimGame::open(&host_ipc, [40.0, 40.0, 5.0], true);
    let mut guest = SimGame::open(&guest_ipc, [46.0, 40.0, 5.0], true);

    wait_until(&mut [&mut host, &mut guest], 8_000, "shared Owner/Mirror zone ready", |gs| {
        gs[0].is_owner() && gs[1].is_mirror()
    });

    // Register one real SharedVehicle on Host so we can test valid vs invalid PARENT_SHARED_VEH & reciprocal detach.
    // SAFETY: test is the sole producer for host `game_to_client`.
    unsafe {
        let _ = host
            .ipc
            .game_to_client()
            .push(IpcEvent::vehicle_register(707, 0xCAFE_1111, VehicleKind::Ground as u8, [43.0, 42.0, 5.0], 0.0));
    }
    let mut shared_veh_id = 0u32;
    wait_until(&mut [&mut host, &mut guest], 5_000, "shared vehicle registered on both peers", |gs| {
        if let Some(ev) = gs[0].events.iter().find(|e| e.event_kind() == coop_ipc::EventKind::VehicleSpawned && e.u32_a != 0) {
            shared_veh_id = ev.u32_a;
        }
        shared_veh_id != 0 && gs[1].ipc.header().vehicle_count >= 1
    });

    // Populate Host LocalPopSnapshot with:
    // - 40 nearby empty parked cars (ids 1..=40, HANDBRAKE)
    // - 2 moving street cars (ids 201..=202, ENGINE_ON, 10 m/s)
    // - 1 police cruiser (id 203, POLICE_UNIT | SIRENS)
    // - 1 ped seated in live SharedVehicle (id 301, PARENT_SHARED_VEH)
    // - 1 ped claiming nonexistent SharedVehicle #9999 (id 302, PARENT_SHARED_VEH, full pose -> must strip!)
    let mut pop = LocalPopSnapshot::boxed_default();
    for i in 0..40usize {
        pop.vehs[i] = PopVehSlot {
            active: 1,
            kind: PopVehKind::Ambient as u8,
            veh_kind: VehicleKind::Ground as u8,
            net_id: (i + 1) as u16,
            entity_gen: 1,
            flags: vflag::HANDBRAKE,
            model_hash: 0x1000 + i as u64,
            pos: [45.0 + (i % 8) as f32, 42.0 + (i / 8) as f32, 5.0],
            vel: [0.0; 3],
            ..PopVehSlot::default()
        };
    }
    pop.vehs[40] = PopVehSlot {
        active: 1,
        kind: PopVehKind::Ambient as u8,
        veh_kind: VehicleKind::Ground as u8,
        net_id: 201,
        entity_gen: 1,
        flags: vflag::ENGINE_ON,
        model_hash: 0x2001,
        pos: [70.0, 40.0, 5.0],
        vel: [10.0, 0.0, 0.0],
        ..PopVehSlot::default()
    };
    pop.vehs[41] = PopVehSlot {
        active: 1,
        kind: PopVehKind::Ambient as u8,
        veh_kind: VehicleKind::Ground as u8,
        net_id: 202,
        entity_gen: 1,
        flags: vflag::ENGINE_ON,
        model_hash: 0x2002,
        pos: [76.0, 40.0, 5.0],
        vel: [9.0, 0.0, 0.0],
        ..PopVehSlot::default()
    };
    pop.vehs[42] = PopVehSlot {
        active: 1,
        kind: PopVehKind::Police as u8,
        veh_kind: VehicleKind::Ground as u8,
        net_id: 203,
        entity_gen: 1,
        flags: vflag::POLICE_UNIT | vflag::SIRENS | vflag::ENGINE_ON,
        model_hash: 0x2003,
        pos: [88.0, 40.0, 5.0],
        vel: [11.0, 0.0, 0.0],
        ..PopVehSlot::default()
    };
    pop.veh_count = 43;

    pop.peds[0] = PopPedSlot {
        active: 1,
        kind: PopPedKind::Ambient as u8,
        net_id: 301,
        entity_gen: 1,
        flags: pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH,
        health: 200,
        veh_net_id: shared_veh_id,
        seat: 0,
        model_hash: 0x3001,
        pos: [43.0, 42.0, 5.0],
        ..PopPedSlot::default()
    };
    pop.peds[1] = PopPedSlot {
        active: 1,
        kind: PopPedKind::Ambient as u8,
        net_id: 302,
        entity_gen: 1,
        flags: pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH,
        health: 200,
        veh_net_id: 9999,
        seat: 0,
        model_hash: 0x3002,
        pos: [44.0, 42.0, 5.0],
        ..PopPedSlot::default()
    };
    pop.ped_count = 2;

    let mut first_moving_seen: Option<Instant> = None;
    let mut all_vehs_seen = false;
    let start_stream = Instant::now();
    wait_until(&mut [&mut host, &mut guest], 10_000, "all 43 vehicles + 2 peds arrive on Guest Mirror", |gs| {
        gs[0].ipc.write_pop_local(&pop);
        if let Some(rem) = gs[1].ipc.read_pop_remote_boxed() {
            let vc = usize::from(rem.zone.veh_count).min(rem.vehs.len());
            let pc = usize::from(rem.zone.ped_count).min(rem.peds.len());
            let has_moving_and_cop = rem.vehs[..vc].iter().any(|v| v.model_hash == 0x2001)
                && rem.vehs[..vc].iter().any(|v| v.model_hash == 0x2003);
            if has_moving_and_cop && first_moving_seen.is_none() {
                first_moving_seen = Some(Instant::now());
            }
            if vc == 43 && pc == 2 {
                all_vehs_seen = true;
                return true;
            }
        }
        false
    });
    assert!(all_vehs_seen);
    assert!(
        first_moving_seen.unwrap().duration_since(start_stream) < Duration::from_secs(3),
        "moving cars and police cruiser must hydrate rapidly ahead of parked backlog"
    );

    // Check per-ID `coop-client inspect --once --json --entities` on Guest Mirror:
    let inspect_out = Command::new(env!("CARGO_BIN_EXE_coop-client"))
        .args(["inspect", "--ipc", guest_ipc.to_str().unwrap(), "--once", "--json", "--entities"])
        .output()
        .expect("coop-client inspect --entities runs");
    assert!(inspect_out.status.success());
    let json = String::from_utf8_lossy(&inspect_out.stdout);
    assert!(json.contains("\"pop_entities\":{"), "{json}");
    assert!(json.contains("\"remote_moving_vehs\":3"), "{json}");
    assert!(json.contains("\"remote_parked_vehs\":40"), "{json}");
    assert!(json.contains("\"remote_police_vehs\":1"), "{json}");
    // Exactly ONE ped (#301) retains valid parent_shared=true; bogus #302 had its invalid parent stripped!
    assert!(json.contains("\"remote_shared_parent_peds\":1"), "{json}");
    assert!(json.contains("\"model\":\"0x2003\""), "{json}");

    // Now despawn the real SharedVehicle -> ped #301 MUST detach reciprocally on Guest Mirror!
    // SAFETY: test is the sole producer for host `game_to_client`.
    unsafe {
        let _ = host.ipc.game_to_client().push(IpcEvent::vehicle_despawn(shared_veh_id));
    }
    // Keep streaming ped #301 without changing Host snapshot yet; server & client must reject/strip dead shared parent!
    wait_until(&mut [&mut host, &mut guest], 5_000, "shared vehicle despawn reciprocally detaches seated ped", |gs| {
        gs[0].ipc.write_pop_local(&pop);
        gs[1].ipc.header().vehicle_count == 0
            && gs[1].ipc.read_pop_remote_boxed().is_some_and(|rem| {
                let pc = usize::from(rem.zone.ped_count).min(rem.peds.len());
                rem.peds[..pc]
                    .iter()
                    .filter(|p| p.active != 0)
                    .all(|p| (p.flags & pop_pflag::PARENT_SHARED_VEH) == 0 && p.veh_net_id == 0)
            })
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rc3_three_peers_full_beyond_400m_far_solo_owner_only_mech_hp_and_revive_hospital() {
    let dir = test_dir("rc3-three-peers-e2e");
    let port = free_port();
    let secret = "rc3-e2e-secret";
    let srv_log = dir.join("server.log");
    let _srv = spawn_server(port, secret, &srv_log);

    let p1_ipc = dir.join("p1.ipc");
    let p2_ipc = dir.join("p2.ipc");
    let p3_ipc = dir.join("p3.ipc");
    let _c1 = spawn_client(port, secret, "Host1", "primary", &p1_ipc, &dir.join("p1.log"));
    let mut g1 = SimGame::open(&p1_ipc, [0.0, 0.0, 5.0], true);
    let _c2 = spawn_client(port, secret, "Guest2", "secondary", &p2_ipc, &dir.join("p2.log"));
    let mut g2 = SimGame::open(&p2_ipc, [40.0, 0.0, 5.0], true);
    // Ensure Host1 claims Primary and Guest2 claims Secondary before `auto` Far3 joins.
    wait_until(&mut [&mut g1, &mut g2], 6_000, "Host1 and Guest2 connected", |gs| {
        gs[0].ipc.header().server_connected && gs[1].ipc.header().server_connected
    });
    let _c3 = spawn_client(port, secret, "Far3", "auto", &p3_ipc, &dir.join("p3.log"));
    // P3 starts far separated at x=950 m (Solo!).
    let mut g3 = SimGame::open(&p3_ipc, [950.0, 0.0, 5.0], true);

    wait_until(&mut [&mut g1, &mut g2, &mut g3], 8_000, "3 peers connected with P1 owner, P2 mirror, P3 solo", |gs| {
        gs.iter().all(|g| g.ipc.header().server_connected)
            && gs[0].is_owner()
            && gs[1].ipc.read_pop_remote_boxed().is_some_and(|r| r.zone.solo == 0 && r.zone.is_owner == 0)
            && gs[2].ipc.read_pop_remote_boxed().is_some_and(|r| r.zone.solo != 0 && r.zone.is_owner != 0)
    });

    // 1. P1 publishes vehicles at 30 m (near), 450 m (>400 m!), and 660 m (ultra-far).
    //    Solo P3 publishes vehicles at 960 m (local) and 1,400 m (>400 m!) to keep the global registry warm.
    let mk_veh = |net_id: u16, model_hash: u64, x: f32| PopVehSlot {
        active: 1,
        kind: PopVehKind::Ambient as u8,
        veh_kind: VehicleKind::Ground as u8,
        net_id,
        entity_gen: 1,
        model_hash,
        pos: [x, 0.0, 5.0],
        flags: vflag::ENGINE_ON,
        ..PopVehSlot::default()
    };
    let mut pop1 = LocalPopSnapshot::boxed_default();
    pop1.vehs[0] = mk_veh(1, 0x5001, 30.0);
    pop1.vehs[1] = mk_veh(2, 0x5002, 450.0);
    pop1.vehs[2] = mk_veh(3, 0x5003, 660.0);
    pop1.veh_count = 3;

    let mut pop3 = LocalPopSnapshot::boxed_default();
    pop3.vehs[0] = mk_veh(1, 0x6001, 960.0);
    pop3.vehs[1] = mk_veh(2, 0x6002, 1_400.0);
    pop3.veh_count = 2;

    // Wait for P2 (Mirror at x=40) to receive ONLY in-window 0x5001 (<= 260 m), while Solo P3
    // (x=950) excludes far >450 m cars (0x5001 at 920 m, 0x5002 at 500 m) and self cars (0x6001/0x6002),
    // pre-promoting ONLY P1's approaching foreign 0x5003 (290 m <= 450 m) for model pre-warming!
    wait_until(&mut [&mut g1, &mut g2, &mut g3], 8_000, "P2 receives only in-window car while Solo P3 pre-warms only <=450m foreign", |gs| {
        gs[0].ipc.write_pop_local(&pop1);
        gs[2].ipc.write_pop_local(&pop3);
        let p2_ok = gs[1].ipc.read_pop_remote_boxed().is_some_and(|r| {
            let vc = usize::from(r.zone.veh_count).min(r.vehs.len());
            let models: Vec<u64> = r.vehs[..vc].iter().filter(|v| v.active != 0).map(|v| v.model_hash).collect();
            models == vec![0x5001]
        });
        let p3_ok = gs[2].ipc.read_pop_remote_boxed().is_some_and(|r| {
            let vc = usize::from(r.zone.veh_count).min(r.vehs.len());
            let models: Vec<u64> = r.vehs[..vc].iter().filter(|v| v.active != 0).map(|v| v.model_hash).collect();
            r.zone.solo != 0
                && models == vec![0x5003]
                && !models.contains(&0x5001)
                && !models.contains(&0x5002)
                && !models.contains(&0x6001)
                && !models.contains(&0x6002)
        });
        p2_ok && p3_ok
    });

    // Advance P1 to x=220 and P2 to x=420: previously >400 m vehicles 0x5002 (450 m) & 0x5003 (660 m)
    // MUST stream immediately to P2 from the warm global registry, while 0x5001 (x=30, 390 m > 320 m) despawns!
    g1.loc.pos = [220.0, 0.0, 5.0];
    g2.loc.pos = [420.0, 0.0, 5.0];
    wait_until(&mut [&mut g1, &mut g2, &mut g3], 8_000, "P2 receives warm >400m vehicles upon approach", |gs| {
        gs[0].ipc.write_pop_local(&pop1);
        gs[2].ipc.write_pop_local(&pop3);
        gs[1].ipc.read_pop_remote_boxed().is_some_and(|r| {
            let vc = usize::from(r.zone.veh_count).min(r.vehs.len());
            let models: Vec<u64> = r.vehs[..vc].iter().filter(|v| v.active != 0).map(|v| v.model_hash).collect();
            models.contains(&0x5002) && models.contains(&0x5003) && !models.contains(&0x5001)
        })
    });

    // Converge Solo P3 to x=600 (180 m from P2 -> joins cluster as Mirror): P3 receives P1's warm cluster cars
    // with ZERO echoes/duplicates of P3's old solo cars (0x6001/0x6002)!
    g3.loc.pos = [600.0, 0.0, 5.0];
    wait_until(&mut [&mut g1, &mut g2, &mut g3], 8_000, "converging Solo P3 joins as Mirror without solo duplicates", |gs| {
        gs[0].ipc.write_pop_local(&pop1);
        gs[2].ipc.read_pop_remote_boxed().is_some_and(|r| {
            let vc = usize::from(r.zone.veh_count).min(r.vehs.len());
            let models: Vec<u64> = r.vehs[..vc].iter().filter(|v| v.active != 0).map(|v| v.model_hash).collect();
            r.zone.solo == 0
                && r.zone.is_owner == 0
                && models.contains(&0x5002)
                && models.contains(&0x5003)
                && !models.contains(&0x6001)
                && !models.contains(&0x6002)
        })
    });

    // 2. Owner-only mechanical HP E2E (Boat #10 reproduction, ZERO invulnerability):
    //    P1 registers Boat, sends initial Owner damage (eng=960, body=954, petrol=1000, ent=960).
    // SAFETY: test is the sole producer for g1 `game_to_client`.
    unsafe {
        let _ = g1.ipc.game_to_client().push(IpcEvent::vehicle_register(
            10,
            0xc82c_4aba_ac78_97a2,
            VehicleKind::Boat as u8,
            [225.0, 0.0, 2.0],
            0.0,
        ));
    }
    let mut boat_id = 0u32;
    wait_until(&mut [&mut g1, &mut g2, &mut g3], 6_000, "boat spawns on P1 and P2", |gs| {
        for ev in &gs[0].events {
            if ev.kind == EventKind::VehicleSpawned as u8 && ev.u32_a != 0 {
                boat_id = ev.u32_a;
            }
        }
        boat_id != 0
            && gs[1]
                .events
                .iter()
                .any(|e| e.kind == EventKind::VehicleSpawned as u8 && e.u32_a == boat_id)
    });
    // SAFETY: sole producer for g1 `game_to_client`.
    unsafe {
        let _ = g1.ipc.game_to_client().push(IpcEvent::vehicle_damage(
            false, boat_id, 960, 954, 1000, 960, 0, 0, 0, 0, 0, 0, 1,
        ));
    }
    wait_until(&mut [&mut g1, &mut g2, &mut g3], 4_000, "P2 receives initial owner boat damage", |gs| {
        gs[1].events.iter().any(|e| {
            e.kind == EventKind::VehicleDamage as u8 && e.decode_vehicle_damage().1 == boat_id
        })
    });
    // Guest P2 sends wrecked HP + visual hits immediately (without needing a post-spawn dead window):
    // server preserves Owner's mechanical HP while forwarding visual hits!
    g1.events.clear();
    g2.events.clear();
    // SAFETY: sole producer for g2 `game_to_client`.
    unsafe {
        let _ = g2.ipc.game_to_client().push(IpcEvent::vehicle_damage(
            false, boat_id, 350, 350, 0, 350, 0x01, 0x40, 0, 0, 0, 0, 1,
        ));
    }
    wait_until(&mut [&mut g1, &mut g2, &mut g3], 4_000, "Owner P1 gets visual hits with mech HP strictly preserved", |gs| {
        gs[0].events.iter().any(|e| {
            if e.kind != EventKind::VehicleDamage as u8 {
                return false;
            }
            let (is_pop, nid, eng, body, petrol, ent, tyres, win, ..) = e.decode_vehicle_damage();
            !is_pop && nid == boat_id && eng == 960 && body == 954 && petrol == 1000 && ent == 960 && tyres == 0x01 && win == 0x40
        })
    });
    // Owner's own fatal damage STILL destroys the boat cleanly (proving ZERO invulnerability!).
    // SAFETY: sole producer for g1 `game_to_client`.
    unsafe {
        let _ = g1.ipc.game_to_client().push(IpcEvent::vehicle_damage(
            false, boat_id, 0, 150, 0, 0, 0x01, 0x40, 0, 0, 0, 0, 1,
        ));
    }
    wait_until(&mut [&mut g1, &mut g2, &mut g3], 4_000, "Owner fatal damage destroys boat on P2", |gs| {
        gs[1].events.iter().any(|e| {
            if e.kind != EventKind::VehicleDamage as u8 {
                return false;
            }
            let (is_pop, nid, eng, body, petrol, ent, ..) = e.decode_vehicle_damage();
            !is_pop && nid == boat_id && eng == 0 && body == 150 && petrol == 0 && ent == 0
        })
    });

    // 3. Downed/Alive flicker burst vs Hospital 2,289.2 m respawn E2E:
    //    Place P1 & P2 1.4 m apart; P2 goes Downed, P1 crouches to start Reviving.
    g1.loc.pos = [220.0, 0.0, 5.0];
    g2.loc.pos = [221.4, 0.0, 5.0];
    g2.loc.flags = pflag::DEAD;
    g2.loc.health = 0;
    g2.loc.max_health = 100;
    g1.loc.flags = pflag::CROUCH;
    wait_until(&mut [&mut g1, &mut g2, &mut g3], 4_000, "P2 enters Reviving", |gs| {
        gs[1].ipc.header().local_revive == ReviveKind::Reviving as u8
    });
    g2.events.clear();
    // Inject 4 rapid 90 ms `!DEAD` flickers at low health (10 HP) interleaved with `DEAD` at the same spot:
    // P2 MUST NOT flap to Alive or receive fake 100%!
    for _ in 0..4 {
        g2.loc.flags = 0;
        g2.loc.health = 10;
        let t_end = Instant::now() + Duration::from_millis(90);
        while Instant::now() < t_end {
            g1.tick();
            g2.tick();
            g3.tick();
            std::thread::sleep(Duration::from_millis(25));
        }
        g2.loc.flags = pflag::DEAD;
        g2.loc.health = 0;
        let t_end2 = Instant::now() + Duration::from_millis(90);
        while Instant::now() < t_end2 {
            g1.tick();
            g2.tick();
            g3.tick();
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    assert_ne!(g2.ipc.header().local_revive, ReviveKind::Alive as u8, "flicker burst must not flap P2 back to Alive");
    assert!(
        !g2.events.iter().any(|e| {
            e.kind == EventKind::ReviveState as u8 && e.flags == ReviveKind::Alive as u8
        }),
        "flicker burst must emit 0 premature Alive events"
    );

    // Real hospital respawn jump (+2,289.2 m with !DEAD, health=100): clears immediately to Alive at 0% (not fake 100%)!
    g2.loc.flags = 0;
    g2.loc.health = 100;
    g2.loc.pos = [2_510.6, 0.0, 5.0];
    wait_until(&mut [&mut g1, &mut g2, &mut g3], 4_000, "hospital respawn jump clears immediately at 0%", |gs| {
        gs[1].ipc.header().local_revive == ReviveKind::Alive as u8
            && gs[1].events.iter().any(|e| {
                e.kind == EventKind::ReviveState as u8
                    && e.flags == ReviveKind::Alive as u8
                    && e.u32_a == 0
            })
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rc3_three_peers_full_distant_disconnect_and_reconnect_recovery() {
    let dir = test_dir("rc3-3p-reconnect");
    let port = free_port();
    let secret = "rc3-3p-reconnect-secret";

    let _srv = spawn_server(port, secret, &dir.join("server.log"));
    std::thread::sleep(Duration::from_millis(200));

    let ipc1 = dir.join("p1.ipc");
    let ipc2 = dir.join("p2.ipc");
    let ipc3 = dir.join("p3.ipc");
    let c1 = spawn_client(port, secret, "P1", "primary", &ipc1, &dir.join("p1.log"));
    let mut g1 = SimGame::open(&ipc1, [0.0, 0.0, 5.0], true);
    wait_until(&mut [&mut g1], 6_000, "P1 connected", |gs| {
        gs[0].ipc.header().server_connected
    });

    let _c2 = spawn_client(port, secret, "P2", "secondary", &ipc2, &dir.join("p2.log"));
    let mut g2 = SimGame::open(&ipc2, [120.0, 0.0, 5.0], true);
    let c3 = spawn_client(port, secret, "P3", "any", &ipc3, &dir.join("p3.log"));
    let mut g3 = SimGame::open(&ipc3, [1_200.0, 0.0, 5.0], true);

    wait_until(&mut [&mut g1, &mut g2, &mut g3], 10_000, "P1 Owner + P2 Mirror + P3 distant Solo", |gs| {
        gs.iter().all(|g| g.ipc.header().server_connected)
            && gs[0].ipc.read_pop_remote_boxed().is_some_and(|r| r.zone.solo == 0 && r.zone.is_owner != 0)
            && gs[1].ipc.read_pop_remote_boxed().is_some_and(|r| r.zone.solo == 0 && r.zone.is_owner == 0)
            && gs[2].ipc.read_pop_remote_boxed().is_some_and(|r| r.zone.solo != 0 && r.zone.is_owner != 0)
    });

    let mk_veh = |net_id: u16, model_hash: u64, x: f32| PopVehSlot {
        active: 1,
        kind: PopVehKind::Ambient as u8,
        veh_kind: VehicleKind::Ground as u8,
        net_id,
        entity_gen: 1,
        model_hash,
        pos: [x, 0.0, 5.0],
        flags: vflag::ENGINE_ON,
        ..PopVehSlot::default()
    };
    let mut pop1 = LocalPopSnapshot::boxed_default();
    pop1.vehs[0] = mk_veh(1, 0x7001, 40.0);
    pop1.vehs[1] = mk_veh(2, 0x7002, 480.0); // > 400 m from P1!
    pop1.veh_count = 2;

    let mut pop3 = LocalPopSnapshot::boxed_default();
    pop3.vehs[0] = mk_veh(1, 0x7003, 1_230.0);
    pop3.vehs[1] = mk_veh(2, 0x7004, 1_650.0); // > 400 m from P3!
    pop3.veh_count = 2;

    wait_until(&mut [&mut g1, &mut g2, &mut g3], 8_000, "P2 receives P1 near car while distant P3 gets 0", |gs| {
        gs[0].ipc.write_pop_local(&pop1);
        gs[2].ipc.write_pop_local(&pop3);
        let p2_has = gs[1].ipc.read_pop_remote_boxed().is_some_and(|r| {
            let vc = usize::from(r.zone.veh_count).min(r.vehs.len());
            r.vehs[..vc].iter().any(|v| v.active != 0 && v.model_hash == 0x7001)
        });
        let p3_zero = gs[2].ipc.read_pop_remote_boxed().is_some_and(|r| r.zone.veh_count == 0);
        p2_has && p3_zero
    });

    // Converge P3 into the P1/P2 cluster as Mirror; P3 must not leak old solo cars 0x7003/0x7004.
    g3.loc.pos = [240.0, 0.0, 5.0];
    wait_until(&mut [&mut g1, &mut g2, &mut g3], 8_000, "P3 converges into 3-peer cluster", |gs| {
        gs[0].ipc.write_pop_local(&pop1);
        gs[2].ipc.read_pop_remote_boxed().is_some_and(|r| {
            let vc = usize::from(r.zone.veh_count).min(r.vehs.len());
            let models: Vec<u64> = r.vehs[..vc].iter().filter(|v| v.active != 0).map(|v| v.model_hash).collect();
            r.zone.solo == 0
                && r.zone.is_owner == 0
                && models.contains(&0x7001)
                && models.contains(&0x7002)
                && !models.contains(&0x7003)
                && !models.contains(&0x7004)
        })
    });

    // 1. Owner P1 disconnects abruptly (process killed -> server times out / evicts P1 cleanly).
    drop(g1);
    drop(c1);

    // Remaining cluster (P2 + P3) must elect exactly ONE new Owner cleanly after P1's disconnect.
    let mut new_owner_idx = 0usize;
    wait_until(&mut [&mut g2, &mut g3], 15_000, "single new Owner elected after P1 disconnect", |gs| {
        let p2_own = gs[0].ipc.read_pop_remote_boxed().is_some_and(|r| r.zone.solo == 0 && r.zone.is_owner != 0);
        let p3_own = gs[1].ipc.read_pop_remote_boxed().is_some_and(|r| r.zone.solo == 0 && r.zone.is_owner != 0);
        if p2_own && !p3_own {
            new_owner_idx = 0;
            true
        } else if p3_own && !p2_own {
            new_owner_idx = 1;
            true
        } else {
            false
        }
    });

    let mut pop_new = LocalPopSnapshot::boxed_default();
    pop_new.vehs[0] = mk_veh(1, 0x7010, 150.0);
    pop_new.vehs[1] = mk_veh(2, 0x7011, 560.0); // > 400 m!
    pop_new.veh_count = 2;
    let mirror_idx = 1 - new_owner_idx;
    wait_until(&mut [&mut g2, &mut g3], 8_000, "remaining Mirror gets new Owner traffic with 0 stale P1 cars", |gs| {
        gs[new_owner_idx].ipc.write_pop_local(&pop_new);
        gs[mirror_idx].ipc.read_pop_remote_boxed().is_some_and(|r| {
            let vc = usize::from(r.zone.veh_count).min(r.vehs.len());
            let models: Vec<u64> = r.vehs[..vc].iter().filter(|v| v.active != 0).map(|v| v.model_hash).collect();
            models.contains(&0x7010) && !models.contains(&0x7001) && !models.contains(&0x7002)
        })
    });

    // 2. Primary P1 reconnects on a fresh client process inside the cluster: under host-pinned
    //    authority P1 cleanly reclaims Owner, publishes fresh traffic 0x7020, and both P2 & P3
    //    converge as Mirrors receiving 0x7020 with 0 stale P2/old-P1 cars and 0 duplicates!
    let ipc1_re = dir.join("p1-re.ipc");
    let _c1_re = spawn_client(port, secret, "P1", "primary", &ipc1_re, &dir.join("p1-re.log"));
    let mut g1_re = SimGame::open(&ipc1_re, [140.0, 0.0, 5.0], true);
    let mut pop_re = LocalPopSnapshot::boxed_default();
    pop_re.vehs[0] = mk_veh(1, 0x7020, 160.0);
    pop_re.vehs[1] = mk_veh(2, 0x7021, 580.0); // > 400 m!
    pop_re.veh_count = 2;
    wait_until(&mut [&mut g2, &mut g3, &mut g1_re], 10_000, "reconnected Primary P1 reclaims Owner and streams 0x7020 cleanly", |gs| {
        gs[2].ipc.write_pop_local(&pop_re);
        let p1_own = gs[2].ipc.header().server_connected
            && gs[2].ipc.read_pop_remote_boxed().is_some_and(|r| r.zone.solo == 0 && r.zone.is_owner != 0);
        let mirror_ok = |g: &SimGame| {
            g.ipc.read_pop_remote_boxed().is_some_and(|r| {
                let vc = usize::from(r.zone.veh_count).min(r.vehs.len());
                let models: Vec<u64> = r.vehs[..vc].iter().filter(|v| v.active != 0).map(|v| v.model_hash).collect();
                let count_7020 = models.iter().filter(|&&m| m == 0x7020).count();
                r.zone.solo == 0
                    && r.zone.is_owner == 0
                    && count_7020 == 1
                    && !models.contains(&0x7001)
                    && !models.contains(&0x7010)
            })
        };
        p1_own && mirror_ok(gs[0]) && mirror_ok(gs[1])
    });

    // 3. Mirror P3 decouples far away (Solo at x=1_500), disconnects abruptly, and reconnects
    //    back into the cluster: P3 rejoins cleanly as Mirror without disturbing Primary P1's
    //    ownership and immediately receives live traffic 0x7020 with 0 duplicates!
    g3.loc.pos = [1_500.0, 0.0, 5.0];
    wait_until(&mut [&mut g2, &mut g3, &mut g1_re], 8_000, "P3 decouples to distant Solo", |gs| {
        gs[2].ipc.write_pop_local(&pop_re);
        gs[1].ipc.read_pop_remote_boxed().is_some_and(|r| r.zone.solo != 0 && r.zone.veh_count == 0)
    });
    drop(g3);
    drop(c3);
    let ipc3_re = dir.join("p3-re.ipc");
    let _c3_re = spawn_client(port, secret, "P3", "any", &ipc3_re, &dir.join("p3-re.log"));
    let mut g3_re = SimGame::open(&ipc3_re, [180.0, 0.0, 5.0], true);
    wait_until(&mut [&mut g2, &mut g1_re, &mut g3_re], 10_000, "reconnected P3 rejoins as Mirror without disturbing P1", |gs| {
        gs[1].ipc.write_pop_local(&pop_re);
        let p1_still_own = gs[1].ipc.read_pop_remote_boxed().is_some_and(|r| r.zone.solo == 0 && r.zone.is_owner != 0);
        let p3_ok = gs[2].ipc.header().server_connected
            && gs[2].ipc.read_pop_remote_boxed().is_some_and(|r| {
                let vc = usize::from(r.zone.veh_count).min(r.vehs.len());
                let models: Vec<u64> = r.vehs[..vc].iter().filter(|v| v.active != 0).map(|v| v.model_hash).collect();
                let count_7020 = models.iter().filter(|&&m| m == 0x7020).count();
                r.zone.solo == 0 && r.zone.is_owner == 0 && count_7020 == 1
            });
        p1_still_own && p3_ok
    });

    let _ = std::fs::remove_dir_all(&dir);
}
