//! Exercise the real bridge executable with an isolated IPC consumer.
//! No game, network, or graphics device required.
use coop_ipc::{AttachState, EventKind, Ipc, IpcEvent};
use std::process::Command;
use std::sync::atomic::Ordering::Release;
use std::time::{Duration, Instant};

fn scenario(name: &str, seconds: u32, connected: bool) {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("qa-{name}-{}-{connected}.ipc", std::process::id()));
    let ipc = Ipc::open(&path).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_coop-client"))
        .args(["bridge", "--ipc"])
        .arg(&path)
        .args([
            "qa-peer",
            "--scenario",
            name,
            "--duration",
            &seconds.to_string(),
            "--origin",
            "10,20,30",
        ])
        .spawn()
        .unwrap();
    let start = Instant::now();
    let h = ipc.header_raw();
    let mut epochs = Vec::new();
    let mut traffic = false;
    let mut seen_vehicle = false;
    let mut exited = false;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed().as_secs() > u64::from(seconds) + 3 {
            let _ = child.kill();
            let _ = child.wait();
            panic!("bridge timed out");
        }
        if connected {
            h.local_player_id.store(2, Release);
            h.remote_count.store(1, Release);
            h.server_connected.store(1, Release);
            h.server_tick.fetch_add(1, Release);
            h.client_heartbeat.fetch_add(1, Release);
            if let Some(l) = ipc.read_local().filter(|l| l.valid != 0) {
                h.party_wanted.store(l.wanted_level, Release);
                seen_vehicle |= l.vehicle_net_id == 42;
                exited |= seen_vehicle && l.vehicle_net_id == 0;
            }
            traffic |= ipc
                .read_pop_local_boxed()
                .is_some_and(|p| p.veh_count == 2 && p.ped_count == 4);
            // SAFETY: this test is the only client-side reader and writer.
            while let Some(ev) = unsafe { ipc.game_to_client().pop() } {
                match ev.event_kind() {
                    EventKind::VehicleRegister => {
                        let ack =
                            IpcEvent::vehicle_spawned(42, 2, 77, ev.u64_a, ev.role, ev.f32_a, 0.);
                        assert!(unsafe { ipc.client_to_game().push(ack) });
                    }
                    EventKind::VehicleDamage => {
                        let (pop, id, _, _, _, _, _, _, _, _, epoch, _, _) = ev.decode_vehicle_damage();
                        epochs.push((pop, id, epoch));
                    }
                    _ => {}
                }
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    assert_eq!(ipc.header().attach_state, AttachState::Stopped);
    assert_eq!(ipc.header().game_pid, 0);
    assert_eq!(ipc.read_local().unwrap().valid, 0);
    drop(ipc);
    std::fs::remove_file(path).unwrap();
    assert_eq!(status.success(), connected);
    if !connected {
        return;
    }
    if name == "mirror-host" {
        assert!(traffic);
        assert_eq!(epochs, [(true, 2, 0)]);
    } else {
        assert!(exited);
        assert_eq!(epochs, [(false, 42, 0), (false, 42, 1)]);
    }
}

#[test]
fn disconnected_client_fails_closed() {
    scenario("mirror-host", 26, false);
}

#[test]
fn mirror_sends_traffic_and_observes_wanted_cycle() {
    scenario("mirror-host", 26, true);
}

#[test]
fn shared_vehicle_registers_takes_damage_repairs_and_exits() {
    scenario("standin-combat", 31, true);
}

#[test]
fn movement_matrix_follow_ipc_anchors_relocates_over_12m_and_drops_player_state() {
    use coop_ipc::LocalSnapshot;
    let base = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let pid = std::process::id();
    let bot_path = base.join(format!("qa-matrix-follow-bot-{pid}.ipc"));
    let host_path = base.join(format!("qa-matrix-follow-host-{pid}.ipc"));
    let bot_ipc = Ipc::open(&bot_path).unwrap();
    let host_ipc = Ipc::open(&host_path).unwrap();

    // Publish initial live host snapshot at [50, 60, 12] (distinct from CLI --origin 10,20,30).
    let mut host_local = LocalSnapshot {
        valid: 1,
        pos: [50.0, 60.0, 12.0],
        heading: 0.0,
        ..LocalSnapshot::default()
    };
    host_ipc.write_local(&host_local);
    host_ipc.header_raw().attach_state.store(AttachState::Attached as u8, Release);
    host_ipc.header_raw().game_heartbeat.store(1, Release);

    let mut child = Command::new(env!("CARGO_BIN_EXE_coop-client"))
        .args(["bridge", "--ipc"])
        .arg(&bot_path)
        .args([
            "qa-peer",
            "--scenario",
            "movement-matrix",
            "--duration",
            "34",
            "--origin",
            "10,20,30",
            "--follow-ipc",
        ])
        .arg(&host_path)
        .spawn()
        .unwrap();

    let start = Instant::now();
    let bh = bot_ipc.header_raw();
    let hh = host_ipc.header_raw();
    let mut saw_initial_anchor = false;
    let mut saw_coast_drop = false;
    let mut saw_relocated_anchor = false;
    let mut saw_scenario_gap_drop = false;
    let mut seen_vehicle = false;
    let mut exited = false;

    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        let elapsed = start.elapsed().as_secs_f32();
        if elapsed > 40.0 {
            let _ = child.kill();
            let _ = child.wait();
            panic!("movement-matrix --follow-ipc bridge timed out");
        }
        // Keep simulated host advancing heartbeats; relocate > 12 m at t = 11 s.
        if elapsed >= 11.0 {
            host_local.pos = [120.0, 60.0, 12.0];
        }
        host_ipc.write_local(&host_local);
        hh.game_heartbeat.fetch_add(1, Release);

        bh.local_player_id.store(2, Release);
        bh.remote_count.store(1, Release);
        bh.server_connected.store(1, Release);
        bh.server_tick.fetch_add(1, Release);
        bh.client_heartbeat.fetch_add(1, Release);

        if let Some(l) = bot_ipc.read_local() {
            if l.valid != 0 {
                if elapsed < 4.5 && (l.pos[1] - 64.5).abs() < 0.5 && (l.pos[2] - 12.0).abs() < 0.05 {
                    saw_initial_anchor = true;
                }
                if elapsed > 12.0 && l.pos[0] > 100.0 && (l.pos[2] - 12.0).abs() < 0.05 {
                    saw_relocated_anchor = true;
                }
                seen_vehicle |= l.vehicle_net_id == 42;
                exited |= seen_vehicle && l.vehicle_net_id == 0;
            } else {
                if (5.1..5.9).contains(&elapsed) {
                    saw_coast_drop = true;
                }
                if (21.18..21.42).contains(&elapsed) {
                    saw_scenario_gap_drop = true;
                }
            }
        }
        // SAFETY: this test is the only client-side queue consumer/producer.
        while let Some(ev) = unsafe { bot_ipc.game_to_client().pop() } {
            if ev.event_kind() == EventKind::VehicleRegister {
                let ack = IpcEvent::vehicle_spawned(42, 2, 77, ev.u64_a, ev.role, ev.f32_a, 0.0);
                assert!(unsafe { bot_ipc.client_to_game().push(ack) });
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    };

    assert!(status.success(), "movement-matrix --follow-ipc failed: {status}");
    assert!(saw_initial_anchor, "did not anchor on first live --follow-ipc host sample");
    assert!(saw_coast_drop, "did not emit local.valid=0 packet drop for COAST_MS");
    assert!(saw_relocated_anchor, "did not re-anchor after host moved > 12 m");
    assert!(saw_scenario_gap_drop, "did not emit local.valid=0 hold for ScenarioStep::Approach gap");
    assert!(seen_vehicle && exited, "parked sedan ride/exit incomplete");
    assert_eq!(bot_ipc.header().attach_state, AttachState::Stopped);
    assert_eq!(bot_ipc.header().game_pid, 0);
    drop(bot_ipc);
    drop(host_ipc);
    std::fs::remove_file(bot_path).unwrap();
    std::fs::remove_file(host_path).unwrap();
}

#[cfg(target_os = "linux")]
mod mirror_host_localhost {
    use coop_ipc::{AttachState, Ipc, RemotePopSnapshot};
    use coop_proto::{PopPedKind, PopProfile, Protagonist};
    use std::collections::{HashMap, HashSet};
    use std::fs;
    use std::io::{Read, Write};
    use std::net::UdpSocket;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    const ZONE_ROLE_SOLO: u8 = 0;
    const ZONE_ROLE_OWNER: u8 = 1;
    const ZONE_ROLE_MIRROR: u8 = 2;

    fn is_executable(path: &Path) -> bool {
        fs::metadata(path)
            .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
    }

    fn find_linux_binaries() -> (PathBuf, PathBuf) {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("repo root from CARGO_MANIFEST_DIR");
        let dist_dir = repo_root.join("dist").join("linux");
        let dist_client = dist_dir.join("coop-client");
        let dist_server = dist_dir.join("coop-server");
        if std::env::var_os("COOP_QA_USE_DIST").is_some_and(|v| v == "1") {
            assert!(
                is_executable(&dist_client) && is_executable(&dist_server),
                "COOP_QA_USE_DIST=1 requested, but packaged binaries were not found in {}",
                dist_dir.display()
            );
            return (dist_client, dist_server);
        }

        // Prefer the freshly compiled workspace binaries so `cargo test` always exercises the
        // current IPC/protocol build rather than a stale pre-packaged `dist/linux/` snapshot.
        let target_client = PathBuf::from(env!("CARGO_BIN_EXE_coop-client"));
        let target_server = target_client
            .parent()
            .expect("coop-client parent dir")
            .join("coop-server");
        if is_executable(&target_client) && is_executable(&target_server) {
            return (target_client, target_server);
        }
        panic!(
            "coop-server binary not found beside coop-client at {} (build with `cargo build --locked --offline -p coop-server -p coop-client`, or set COOP_QA_USE_DIST=1 for dist/linux)",
            target_server.display()
        );
    }

    fn ephemeral_secret() -> String {
        let mut bytes = [0u8; 16];
        let mut f = fs::File::open("/dev/urandom").expect("open /dev/urandom");
        f.read_exact(&mut bytes).expect("read ephemeral secret");
        let mut out = String::from("qa-ephem-");
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    fn allocate_loopback_udp_port() -> u16 {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral loopback UDP port");
        sock.local_addr().expect("local addr").port()
    }

    fn stop_child(child: &mut Option<Child>, grace: Duration) -> Option<ExitStatus> {
        let mut proc = child.take()?;
        if let Ok(Some(status)) = proc.try_wait() {
            return Some(status);
        }
        if let Ok(pid) = i32::try_from(proc.id()) {
            // SAFETY: `pid` is the live direct child process spawned by this test.
            let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = proc.try_wait() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = proc.kill();
        proc.wait().ok()
    }

    fn read_pop_remote_consistent(ipc: &Ipc) -> Box<RemotePopSnapshot> {
        for _ in 0..64 {
            if let Some(snap) = ipc.read_pop_remote_boxed() {
                return snap;
            }
            std::thread::yield_now();
        }
        panic!("timed out reading consistent RemotePopSnapshot from IPC")
    }

    fn wait_for_ipc_ready(path: &Path, child: &mut Child, timeout: Duration) -> Ipc {
        let deadline = Instant::now() + timeout;
        let mut last_err: Option<String> = None;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().expect("poll child") {
                panic!("coop-client exited early before IPC ready: {status}");
            }
            if path.is_file() {
                match Ipc::open_existing(path) {
                    Ok(ipc) => {
                        let h = ipc.header();
                        if h.server_connected && h.local_player_id > 0 {
                            return ipc;
                        }
                    }
                    Err(err) => last_err = Some(err.to_string()),
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for connected IPC at {} (last open error: {:?})",
            path.display(),
            last_err
        );
    }

    fn spawn_client_with_stdin_secret(
        client_bin: &Path,
        args: &[&str],
        secret: &str,
        iso_dir: &Path,
    ) -> Child {
        let mut cmd = Command::new(client_bin);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("TMPDIR", iso_dir)
            .env("HOME", iso_dir)
            .env("XDG_CONFIG_HOME", iso_dir);
        let mut child = cmd.spawn().expect("spawn coop-client");
        {
            let mut stdin = child.stdin.take().expect("client stdin pipe");
            writeln!(stdin, "{secret}").expect("write ephemeral secret to stdin");
            stdin.flush().expect("flush secret stdin");
        }
        child
    }

    fn dist_to(a: [f32; 3], b: [f32; 3]) -> f32 {
        let dx = a[0] - b[0];
        let dy = a[1] - b[1];
        let dz = a[2] - b[2];
        (dx * dx + dy * dy + dz * dz).sqrt()
    }

    struct LocalhostRig {
        temp_dir: PathBuf,
        bridge: Option<Child>,
        bot: Option<Child>,
        secondary: Option<Child>,
        server: Option<Child>,
    }

    impl LocalhostRig {
        fn new() -> Self {
            let token = ephemeral_secret();
            let temp_dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("qa-mirror-pop-{}-{}", std::process::id(), &token[9..21]));
            fs::create_dir_all(&temp_dir).expect("create isolated temp dir");
            fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o700))
                .expect("chmod 0700 temp dir");
            Self {
                temp_dir,
                bridge: None,
                bot: None,
                secondary: None,
                server: None,
            }
        }
    }

    impl Drop for LocalhostRig {
        fn drop(&mut self) {
            let _ = stop_child(&mut self.bridge, Duration::from_secs(3));
            let _ = stop_child(&mut self.bot, Duration::from_secs(3));
            let _ = stop_child(&mut self.secondary, Duration::from_secs(3));
            let _ = stop_child(&mut self.server, Duration::from_secs(3));
            let _ = fs::remove_dir_all(&self.temp_dir);
        }
    }

    /// Real-binary Linux localhost verification of `mirror-host` population streaming:
    /// 1) Separates server role assignment (`Secondary` / `Primary`) from effective
    ///    population authority (`Solo` until the `Primary` bot runs `bridge qa-peer mirror-host`).
    /// 2) Proves that with `--pop-profile medium`, the headless `--fake-pos` secondary receiver
    ///    transitions to `zone_role == Mirror (2)` with `owner_id == QABot`, and receives active,
    ///    finite, moving traffic vehicles (2) and pedestrians (3 Ambient + 1 armed Police)
    ///    without simulating game counters (`world_pop_*_live == 0`, `attach_state == None`).
    /// 3) Proves clean disconnect clears Mirror state and leaves zero temp artifacts.
    #[test]
    fn mirror_host_receives_active_population_over_real_localhost_bridge() {
        let (client_bin, server_bin) = find_linux_binaries();
        let secret = ephemeral_secret();
        let origin = [10.0_f32, 20.0, 30.0];
        let mut rig = LocalhostRig::new();
        let temp_dir = rig.temp_dir.clone();
        let sec_ipc_path = temp_dir.join("secondary.ipc");
        let bot_dir = temp_dir.join("bot");
        fs::create_dir_all(&bot_dir).expect("create isolated bot dir");
        fs::set_permissions(&bot_dir, fs::Permissions::from_mode(0o700))
            .expect("chmod 0700 bot dir");
        let bot_ipc_path = bot_dir.join("primary-bot.ipc");

        // Start real coop-server on an ephemeral loopback port with `--pop-profile medium`.
        let mut server_addr = String::new();
        for _ in 0..3 {
            let port = allocate_loopback_udp_port();
            let addr = format!("127.0.0.1:{port}");
            let mut proc = Command::new(&server_bin)
                .args([
                    "--bind",
                    &addr,
                    "--secret",
                    &secret,
                    "--pop-profile",
                    "medium",
                    "--duration",
                    "45",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("TMPDIR", &temp_dir)
                .env("HOME", &temp_dir)
                .env("XDG_CONFIG_HOME", &temp_dir)
                .spawn()
                .expect("spawn coop-server");
            std::thread::sleep(Duration::from_millis(250));
            if proc.try_wait().expect("poll coop-server").is_none() {
                server_addr = addr;
                rig.server = Some(proc);
                break;
            }
        }
        assert!(rig.server.is_some(), "failed to start real coop-server on loopback");

        // Stage 1a: Secondary receiver joins FIRST with `--role secondary --fake-pos 10,20,30`.
        let sec_ipc_str = sec_ipc_path.to_str().expect("utf-8 sec ipc path");
        rig.secondary = Some(spawn_client_with_stdin_secret(
            &client_bin,
            &[
                "--server",
                &server_addr,
                "--secret-stdin",
                "--name",
                "SecondaryQA",
                "--role",
                "secondary",
                "--ipc",
                sec_ipc_str,
                "--fake-pos",
                "10,20,30",
                "--duration",
                "45",
            ],
            &secret,
            &temp_dir,
        ));
        let sec_ipc = wait_for_ipc_ready(
            &sec_ipc_path,
            rig.secondary.as_mut().expect("secondary child"),
            Duration::from_secs(8),
        );
        let sec_initial = sec_ipc.header();
        assert_eq!(sec_initial.assigned_role, Protagonist::Secondary as u8);
        assert_eq!(sec_initial.attach_state, AttachState::None);
        let sec_id = sec_initial.local_player_id;

        // Stage 1b: Primary QABot joins SECOND WITHOUT `bridge qa-peer` yet.
        // Role assignment alone (`Primary`) must NOT confer effective population authority.
        let bot_ipc_str = bot_ipc_path.to_str().expect("utf-8 bot ipc path");
        rig.bot = Some(spawn_client_with_stdin_secret(
            &client_bin,
            &[
                "--server",
                &server_addr,
                "--secret-stdin",
                "--name",
                "QABot",
                "--role",
                "primary",
                "--ipc",
                bot_ipc_str,
                "--duration",
                "45",
            ],
            &secret,
            &temp_dir,
        ));
        let bot_ipc = wait_for_ipc_ready(
            &bot_ipc_path,
            rig.bot.as_mut().expect("bot child"),
            Duration::from_secs(8),
        );
        let bot_initial = bot_ipc.header();
        assert_eq!(bot_initial.assigned_role, Protagonist::Primary as u8);
        assert_ne!(bot_initial.local_player_id, sec_id);
        let bot_id = bot_initial.local_player_id;

        // Wait past a server zone tick while QABot has no live game/bridge state.
        std::thread::sleep(Duration::from_millis(650));
        let sec_before_bridge = sec_ipc.header();
        let sec_pop_before = read_pop_remote_consistent(&sec_ipc);
        let bot_before_bridge = bot_ipc.header();
        let bot_pop_before = read_pop_remote_consistent(&bot_ipc);
        assert_eq!(sec_before_bridge.assigned_role, Protagonist::Secondary as u8);
        assert_eq!(bot_before_bridge.assigned_role, Protagonist::Primary as u8);
        assert_eq!(
            sec_before_bridge.zone_role, ZONE_ROLE_SOLO,
            "secondary must stay Solo before primary bot publishes live state"
        );
        assert_eq!(
            bot_before_bridge.zone_role, ZONE_ROLE_SOLO,
            "primary role assignment alone must not grant Owner authority without live state"
        );
        assert_eq!(bot_pop_before.zone.is_owner, 0);
        assert_eq!(sec_pop_before.zone.ped_count, 0);
        assert_eq!(sec_pop_before.zone.veh_count, 0);

        // Stage 2: Start real `coop-client bridge --ipc <bot_ipc> qa-peer --scenario mirror-host`.
        rig.bridge = Some(
            Command::new(&client_bin)
                .args([
                    "bridge",
                    "--ipc",
                    bot_ipc_str,
                    "qa-peer",
                    "--scenario",
                    "mirror-host",
                    "--origin",
                    "10,20,30",
                    "--duration",
                    "26",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("TMPDIR", &temp_dir)
                .env("HOME", &temp_dir)
                .env("XDG_CONFIG_HOME", &temp_dir)
                .spawn()
                .expect("spawn real mirror-host bridge"),
        );

        let deadline = Instant::now() + Duration::from_secs(8);
        let first_pop = loop {
            if let Some(status) = rig.bridge.as_mut().expect("bridge").try_wait().expect("poll bridge") {
                panic!("mirror-host bridge exited early before population received: {status}");
            }
            let sh = sec_ipc.header();
            let bh = bot_ipc.header();
            let sp = read_pop_remote_consistent(&sec_ipc);
            let bp = read_pop_remote_consistent(&bot_ipc);
            if sh.zone_role == ZONE_ROLE_MIRROR
                && bh.zone_role == ZONE_ROLE_OWNER
                && sp.zone.owner_id == bot_id
                && sp.zone.solo == 0
                && sp.zone.is_owner == 0
                && bp.zone.owner_id == bot_id
                && bp.zone.solo == 0
                && bp.zone.is_owner == 1
                && sp.zone.veh_count >= 2
                && sp.zone.ped_count >= 4
            {
                break sp;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Mirror population (sec zone_role={} pop={:?}, bot zone_role={} pop={:?})",
                sh.zone_role,
                sp.zone,
                bh.zone_role,
                bp.zone,
            );
            std::thread::sleep(Duration::from_millis(80));
        };

        // Verify Mirror role, medium profile, owner authority, and honest no-game counters.
        let sec_hdr = sec_ipc.header();
        let bot_hdr = bot_ipc.header();
        assert_eq!(sec_hdr.assigned_role, Protagonist::Secondary as u8);
        assert_eq!(sec_hdr.zone_role, ZONE_ROLE_MIRROR);
        assert_eq!(sec_hdr.pop_profile, PopProfile::Medium as u8);
        assert_eq!(sec_hdr.attach_state, AttachState::None);
        assert_eq!(sec_hdr.world_pop_peds_live, 0, "must not simulate live game ped counters");
        assert_eq!(sec_hdr.world_pop_vehs_live, 0, "must not simulate live game veh counters");
        assert_eq!(bot_hdr.assigned_role, Protagonist::Primary as u8);
        assert_eq!(bot_hdr.zone_role, ZONE_ROLE_OWNER);
        assert_eq!(bot_hdr.pop_profile, PopProfile::Medium as u8);

        // Verify active traffic vehicles with valid, distinct non-zero data near origin.
        let active_vehs: Vec<_> = first_pop.vehs.iter().filter(|v| v.active != 0).collect();
        assert_eq!(active_vehs.len(), 2, "expected 2 active mirrored vehicles");
        let mut veh_ids = HashSet::new();
        let mut first_veh_pos = HashMap::new();
        for v in &active_vehs {
            assert_ne!(v.net_id, 0, "vehicle net_id must be non-zero");
            assert!(veh_ids.insert(v.net_id), "duplicate mirrored vehicle net_id {}", v.net_id);
            assert_ne!(v.model_hash, 0, "vehicle model_hash must be non-zero");
            assert!(v.pos.iter().all(|c| c.is_finite()), "vehicle pos must be finite");
            assert!(
                dist_to(v.pos, origin) < 30.0,
                "mirrored vehicle #{} unexpectedly far from origin: {:?}",
                v.net_id,
                v.pos
            );
            first_veh_pos.insert(v.net_id, v.pos);
        }

        // Verify active pedestrians (3 Ambient walking + 1 armed Police) near origin.
        let active_peds: Vec<_> = first_pop.peds.iter().filter(|p| p.active != 0).collect();
        assert_eq!(active_peds.len(), 4, "expected 4 active mirrored pedestrians");
        let mut ped_ids = HashSet::new();
        let mut first_ped_pos = HashMap::new();
        let mut ambient_count = 0usize;
        let mut police_armed_count = 0usize;
        for p in &active_peds {
            assert_ne!(p.net_id, 0, "ped net_id must be non-zero");
            assert!(ped_ids.insert(p.net_id), "duplicate mirrored ped net_id {}", p.net_id);
            assert_ne!(p.model_hash, 0, "ped model_hash must be non-zero");
            assert!(p.pos.iter().all(|c| c.is_finite()), "ped pos must be finite");
            assert!(
                dist_to(p.pos, origin) < 30.0,
                "mirrored ped #{} unexpectedly far from origin: {:?}",
                p.net_id,
                p.pos
            );
            if p.kind == PopPedKind::Ambient as u8 {
                ambient_count += 1;
            } else if p.kind == PopPedKind::Police as u8 && p.weapon != 0 {
                police_armed_count += 1;
            }
            first_ped_pos.insert(p.net_id, p.pos);
        }
        assert_eq!(ambient_count, 3, "expected 3 ambient walking pedestrians");
        assert_eq!(police_armed_count, 1, "expected 1 armed police pedestrian");

        // Confirm traffic and pedestrians actively update positions across time (not frozen).
        std::thread::sleep(Duration::from_millis(500));
        let second_pop = read_pop_remote_consistent(&sec_ipc);
        assert_eq!(sec_ipc.header().zone_role, ZONE_ROLE_MIRROR);
        assert_eq!(second_pop.zone.owner_id, bot_id);
        let veh_moved = second_pop
            .vehs
            .iter()
            .filter(|v| v.active != 0)
            .any(|v| first_veh_pos.get(&v.net_id).is_some_and(|p0| dist_to(v.pos, *p0) > 0.05));
        let ped_moved = second_pop
            .peds
            .iter()
            .filter(|p| p.active != 0)
            .any(|p| first_ped_pos.get(&p.net_id).is_some_and(|p0| dist_to(p.pos, *p0) > 0.05));
        assert!(veh_moved, "expected moving mirrored street vehicle to advance position");
        assert!(ped_moved, "expected walking mirrored sidewalk pedestrians to advance position");

        // Stage 3: Clean shutdown of bridge and primary bot clears Mirror and remote population.
        let _ = stop_child(&mut rig.bridge, Duration::from_secs(3));
        let bot_status = stop_child(&mut rig.bot, Duration::from_secs(5))
            .expect("primary bot should exit cleanly on SIGTERM");
        assert!(bot_status.success(), "primary bot exited non-zero: {bot_status}");

        let clear_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let sh = sec_ipc.header();
            let sp = read_pop_remote_consistent(&sec_ipc);
            if sh.remote_count == 0
                && sh.zone_role == ZONE_ROLE_SOLO
                && sp.zone.solo != 0
                && sp.zone.ped_count == 0
                && sp.zone.veh_count == 0
            {
                break;
            }
            assert!(
                Instant::now() < clear_deadline,
                "secondary did not clear Mirror state after primary bot disconnected (remote_count={} zone_role={} pop={:?})",
                sh.remote_count,
                sh.zone_role,
                sp.zone,
            );
            std::thread::sleep(Duration::from_millis(80));
        }
        assert_eq!(sec_ipc.header().assigned_role, Protagonist::Secondary as u8);

        drop(bot_ipc);
        drop(sec_ipc);
        drop(rig);
        assert!(!temp_dir.exists(), "temporary IPC directory must be removed on cleanup");
    }

    fn find_target_debug_server_bin() -> PathBuf {
        let target_client = PathBuf::from(env!("CARGO_BIN_EXE_coop-client"));
        let target_server = target_client
            .parent()
            .expect("coop-client parent dir")
            .join("coop-server");
        assert!(
            is_executable(&target_server),
            "freshly compiled target/debug/coop-server not found at {} (run `cargo build --locked --offline -p coop-server`)",
            target_server.display()
        );
        target_server
    }

    fn joaat(text: &str) -> u32 {
        let mut h: u32 = 0;
        for &b in text.as_bytes() {
            h = h.wrapping_add(u32::from(b.to_ascii_lowercase()));
            h = h.wrapping_add(h << 10);
            h ^= h >> 6;
        }
        h = h.wrapping_add(h << 3);
        h ^= h >> 11;
        h.wrapping_add(h << 15)
    }

    fn read_client_consistent(ipc: &Ipc) -> coop_ipc::ClientState {
        for _ in 0..64 {
            if let Some(snap) = ipc.read_client() {
                return snap;
            }
            std::thread::yield_now();
        }
        panic!("timed out reading consistent ClientState from IPC")
    }

    /// Real-binary Linux loopback verification of `movement-matrix` over freshly built
    /// `target/debug/coop-server` and two `target/debug/coop-client` instances (`--secret-stdin`),
    /// without launching a game or fabricating attachment (`attach_state == None`, `world_pop_*_live == 0`).
    ///
    /// Proves every resolved `movement-matrix` behavior arrives intact in the primary receiver's
    /// live `ClientState::remotes[0]`, `vehicles`, and `coop-client inspect --json`:
    /// - 5 s straight sprint (`pflag::SPRINT` + speed >= 5.0 m/s)
    /// - real 1.0 s `PlayerState` packet drop -> live `COAST_MS = 250 ms` expiry clearing velocity while preserving `SPRINT`
    /// - `PAUSED` -> resume + sharp turn (`>= 1.2 rad`)
    /// - slow walk (`0.30..0.85 m/s`, `flags == 0`)
    /// - standing crouch ON -> standing crouch OFF -> crouch-walk (`pflag::CROUCH`)
    /// - standing jump & running jump (`pflag::JUMPING`)
    /// - two distinct `WORLD_HUMAN_SMOKING` scenario pulses: `>= 3.0 m` `ScenarioStep::Approach` -> cancel -> in-place hold -> normal exit
    /// - unarmed parked shared sedan (`weapon_hash == 0`, `shots == 0`, zero Z snap) + clean on-foot exit
    /// - zero fabricated geometry-dependent ladder (`CLIMBING`) or dry-land swim (`SWIMMING`) flags
    /// - `coop-client inspect --once --json` exporting `flags`, `vel`, `move_speed`, `scenario_hash`, `weapon_hash`, and `shots`.
    #[test]
    fn movement_matrix_streams_all_viable_flags_over_real_localhost_bridge() {
        use coop_proto::{DRIVER_SEAT, pflag};

        let client_bin = PathBuf::from(env!("CARGO_BIN_EXE_coop-client"));
        let server_bin = find_target_debug_server_bin();
        let secret = ephemeral_secret();
        let smoking_hash = joaat("world_human_smoking");

        let mut rig = LocalhostRig::new();
        let temp_dir = rig.temp_dir.clone();
        let pri_ipc_path = temp_dir.join("primary.ipc");
        let bot_dir = temp_dir.join("bot");
        fs::create_dir_all(&bot_dir).expect("create isolated bot dir");
        fs::set_permissions(&bot_dir, fs::Permissions::from_mode(0o700))
            .expect("chmod 0700 bot dir");
        let bot_ipc_path = bot_dir.join("secondary-bot.ipc");

        // Start real coop-server on an ephemeral loopback port.
        let mut server_addr = String::new();
        for _ in 0..3 {
            let port = allocate_loopback_udp_port();
            let addr = format!("127.0.0.1:{port}");
            let mut proc = Command::new(&server_bin)
                .args([
                    "--bind",
                    &addr,
                    "--secret",
                    &secret,
                    "--duration",
                    "55",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("TMPDIR", &temp_dir)
                .env("HOME", &temp_dir)
                .env("XDG_CONFIG_HOME", &temp_dir)
                .spawn()
                .expect("spawn coop-server");
            std::thread::sleep(Duration::from_millis(250));
            if proc.try_wait().expect("poll coop-server").is_none() {
                server_addr = addr;
                rig.server = Some(proc);
                break;
            }
        }
        assert!(rig.server.is_some(), "failed to start real coop-server on loopback");

        // Primary receiver (headless `--fake-pos 10,20,30`, honest `attach_state == None`).
        let pri_ipc_str = pri_ipc_path.to_str().expect("utf-8 pri ipc path");
        rig.secondary = Some(spawn_client_with_stdin_secret(
            &client_bin,
            &[
                "--server",
                &server_addr,
                "--secret-stdin",
                "--name",
                "PrimaryQA",
                "--role",
                "primary",
                "--ipc",
                pri_ipc_str,
                "--fake-pos",
                "10,20,30",
                "--duration",
                "55",
            ],
            &secret,
            &temp_dir,
        ));
        let pri_ipc = wait_for_ipc_ready(
            &pri_ipc_path,
            rig.secondary.as_mut().expect("primary child"),
            Duration::from_secs(8),
        );
        assert_eq!(pri_ipc.header().assigned_role, Protagonist::Primary as u8);
        assert_eq!(pri_ipc.header().attach_state, AttachState::None);

        // Secondary QA bot connected via `--secret-stdin`.
        let bot_ipc_str = bot_ipc_path.to_str().expect("utf-8 bot ipc path");
        rig.bot = Some(spawn_client_with_stdin_secret(
            &client_bin,
            &[
                "--server",
                &server_addr,
                "--secret-stdin",
                "--name",
                "MatrixBot",
                "--role",
                "secondary",
                "--ipc",
                bot_ipc_str,
                "--duration",
                "55",
            ],
            &secret,
            &temp_dir,
        ));
        let bot_ipc = wait_for_ipc_ready(
            &bot_ipc_path,
            rig.bot.as_mut().expect("bot child"),
            Duration::from_secs(8),
        );
        let bot_id = bot_ipc.header().local_player_id;
        assert_eq!(bot_ipc.header().assigned_role, Protagonist::Secondary as u8);
        assert_ne!(bot_id, pri_ipc.header().local_player_id);

        // Launch real `coop-client bridge --ipc <bot_ipc> qa-peer --scenario movement-matrix`
        // honestly WITHOUT `--follow-ipc` because PrimaryQA has no attached game.
        rig.bridge = Some(
            Command::new(&client_bin)
                .args([
                    "bridge",
                    "--ipc",
                    bot_ipc_str,
                    "qa-peer",
                    "--scenario",
                    "movement-matrix",
                    "--origin",
                    "10,20,30",
                    "--duration",
                    "34",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("TMPDIR", &temp_dir)
                .env("HOME", &temp_dir)
                .env("XDG_CONFIG_HOME", &temp_dir)
                .spawn()
                .expect("spawn movement-matrix bridge"),
        );

        let mut saw_sprint_moving = false;
        let mut saw_sprint_stopped = false;
        let mut saw_paused = false;
        let mut saw_resumed = false;
        let mut saw_slow_walk = false;
        let mut saw_crouch_still = false;
        let mut saw_crouch_cleared = false;
        let mut saw_crouch_walk = false;
        let mut saw_jump_still = false;
        let mut saw_jump_moving = false;
        let mut saw_scenario_approach = false;
        let mut saw_scenario_cancel = false;
        let mut saw_scenario_hold = false;
        let mut saw_scenario_exit = false;
        let mut pre_scenario_pos: Option<[f32; 3]> = None;
        let mut scenario_approach_gap_m = 0.0_f32;
        let mut saw_vehicle_ride = false;
        let mut saw_vehicle_exit = false;
        let mut verified_inspect_json = false;
        let mut prev_pos: Option<[f32; 3]> = None;
        let mut travel_m = 0.0_f32;
        let mut prev_heading: Option<f32> = None;
        let mut max_turn_step = 0.0_f32;

        let deadline = Instant::now() + Duration::from_secs(44);
        let bridge_status = loop {
            let cli = read_client_consistent(&pri_ipc);
            let hdr = pri_ipc.header();
            assert_eq!(hdr.attach_state, AttachState::None, "must not fabricate game attachment");
            assert_eq!(hdr.world_pop_peds_live, 0, "must not fabricate game ped counters");
            assert_eq!(hdr.world_pop_vehs_live, 0, "must not fabricate game veh counters");

            if let Some(r) = cli.remotes.iter().find(|r| r.active != 0 && r.player_id == bot_id) {
                assert_eq!(r.weapon_hash, 0, "movement-matrix must stay unarmed (combat-OFF safe)");
                assert_eq!(r.shots, 0, "movement-matrix must fire zero shots");
                assert_eq!(
                    r.flags & (pflag::CLIMBING | pflag::SWIMMING),
                    0,
                    "movement-matrix must not fabricate geometry-dependent ladder/swim flags"
                );
                if (r.pos[0].abs() + r.pos[1].abs() + r.pos[2].abs() > 0.01)
                    && (r.flags & pflag::JUMPING == 0)
                {
                    assert!(
                        (r.pos[2] - 30.0).abs() < 0.05,
                        "unexpected vertical Z snap on flat ground/vehicle transition: z={} flags={:#x}",
                        r.pos[2],
                        r.flags
                    );
                }
                let spd = r.vel[0].hypot(r.vel[1]).max(r.move_speed);
                if let Some(p0) = prev_pos {
                    travel_m += dist_to(r.pos, p0);
                }
                prev_pos = Some(r.pos);
                if let Some(h0) = prev_heading {
                    let dh = ((r.heading - h0 + 3.0 * std::f32::consts::PI)
                        .rem_euclid(std::f32::consts::TAU)
                        - std::f32::consts::PI)
                        .abs();
                    if dh > max_turn_step {
                        max_turn_step = dh;
                    }
                }
                prev_heading = Some(r.heading);

                if !verified_inspect_json && r.flags & pflag::SPRINT != 0 && spd >= 5.0 {
                    let out = Command::new(&client_bin)
                        .args(["inspect", "--ipc", pri_ipc_str, "--once", "--json"])
                        .output()
                        .expect("run inspect --once --json");
                    assert!(out.status.success(), "inspect failed");
                    let js = String::from_utf8(out.stdout).expect("utf-8 inspect json");
                    assert!(js.contains("\"flags\":"), "inspect JSON missing flags: {js}");
                    assert!(js.contains("\"vel\":["), "inspect JSON missing vel: {js}");
                    assert!(js.contains("\"move_speed\":"), "inspect JSON missing move_speed: {js}");
                    assert!(js.contains("\"scenario_hash\":"), "inspect JSON missing scenario_hash: {js}");
                    assert!(js.contains("\"weapon_hash\":\"0x0\""), "inspect JSON missing weapon_hash: {js}");
                    assert!(js.contains("\"shots\":0"), "inspect JSON missing shots: {js}");
                    verified_inspect_json = true;
                }

                if r.flags & pflag::SPRINT != 0 && spd >= 5.0 {
                    saw_sprint_moving = true;
                }
                if saw_sprint_moving && r.flags & pflag::SPRINT != 0 && spd < 0.25 {
                    saw_sprint_stopped = true;
                }
                if r.flags & pflag::PAUSED != 0 {
                    saw_paused = true;
                } else if saw_paused {
                    saw_resumed = true;
                }
                if r.flags == 0 && (0.30..=0.85).contains(&spd) {
                    saw_slow_walk = true;
                }
                if r.flags & pflag::CROUCH != 0 {
                    if spd < 0.25 {
                        saw_crouch_still = true;
                    } else if spd >= 0.8 {
                        saw_crouch_walk = true;
                    }
                } else if saw_crouch_still && !saw_crouch_walk && r.flags == 0 {
                    saw_crouch_cleared = true;
                }
                if r.flags & pflag::JUMPING != 0 {
                    if spd < 0.35 {
                        saw_jump_still = true;
                    } else if spd >= 1.5 {
                        saw_jump_moving = true;
                    }
                }
                if saw_jump_moving && !saw_scenario_approach && r.flags == 0 && spd < 0.25 {
                    pre_scenario_pos = Some(r.pos);
                }
                if r.flags & pflag::SCENARIO != 0 && r.scenario_hash == smoking_hash {
                    if !saw_scenario_approach {
                        if let Some(p0) = pre_scenario_pos {
                            let gap = dist_to(r.pos, p0);
                            if gap > scenario_approach_gap_m {
                                scenario_approach_gap_m = gap;
                            }
                        }
                        saw_scenario_approach = true;
                    } else if !saw_scenario_cancel {
                        if let Some(p0) = pre_scenario_pos {
                            let gap = dist_to(r.pos, p0);
                            if gap > scenario_approach_gap_m {
                                scenario_approach_gap_m = gap;
                            }
                        }
                    } else {
                        saw_scenario_hold = true;
                    }
                } else if r.flags & pflag::SCENARIO == 0 {
                    if saw_scenario_approach && !saw_scenario_cancel && spd >= 0.8 {
                        saw_scenario_cancel = true;
                    } else if saw_scenario_hold {
                        saw_scenario_exit = true;
                    }
                }
                if r.flags & pflag::IN_VEHICLE != 0 && r.vehicle_net_id != 0 && r.seat == DRIVER_SEAT {
                    let veh_streamed = cli
                        .vehicles
                        .iter()
                        .any(|v| v.active != 0 && v.net_id == r.vehicle_net_id && v.owner_id == bot_id && v.age_ms != u32::MAX);
                    if veh_streamed {
                        saw_vehicle_ride = true;
                    }
                } else if saw_vehicle_ride && r.flags & pflag::IN_VEHICLE == 0 && r.vehicle_net_id == 0 {
                    saw_vehicle_exit = true;
                }
            }

            if let Some(status) = rig.bridge.as_mut().expect("bridge").try_wait().expect("poll bridge") {
                break status;
            }
            assert!(Instant::now() < deadline, "movement-matrix bridge timed out");
            std::thread::sleep(Duration::from_millis(40));
        };

        assert!(bridge_status.success(), "movement-matrix bridge exited non-zero: {bridge_status}");
        assert!(verified_inspect_json, "never verified inspect --json remote movement fields");
        assert!(travel_m >= 30.0, "expected continuous locomotion travel >= 30 m, got {travel_m:.2}");
        assert!(max_turn_step >= 1.2, "expected sharp turn >= 1.2 rad, got {max_turn_step:.2}");
        assert!(saw_sprint_moving, "receiver never saw active SPRINT motion (>= 5.0 m/s)");
        assert!(saw_sprint_stopped, "receiver never saw post-COAST_MS zero-speed preserved SPRINT");
        assert!(saw_paused && saw_resumed, "receiver never saw PAUSED -> resume cycle");
        assert!(saw_slow_walk, "receiver never saw slow 0.45 m/s walk");
        assert!(saw_crouch_still && saw_crouch_cleared && saw_crouch_walk, "receiver never saw standing crouch ON -> OFF -> crouch-walk");
        assert!(saw_jump_still && saw_jump_moving, "receiver never saw standing jump + running jump");
        assert!(saw_scenario_approach, "receiver never saw ScenarioStep::Approach smoking pulse");
        assert!(
            scenario_approach_gap_m >= 3.0,
            "scenario approach gap must exceed START_WITHIN_M (1.6 m), observed {scenario_approach_gap_m:.2} m"
        );
        assert!(saw_scenario_cancel, "receiver never saw cancelled ScenarioStep::Approach walk");
        assert!(saw_scenario_hold && saw_scenario_exit, "receiver never saw in-place WORLD_HUMAN_SMOKING hold + clean exit");
        assert!(saw_vehicle_ride && saw_vehicle_exit, "receiver never saw unarmed parked sedan ride + clean exit");

        let bot_status = stop_child(&mut rig.bot, Duration::from_secs(5))
            .expect("secondary bot should exit cleanly on SIGTERM");
        assert!(bot_status.success(), "secondary bot exited non-zero: {bot_status}");
        assert_eq!(bot_ipc.header().attach_state, AttachState::Stopped);
        assert_eq!(bot_ipc.header().game_pid, 0);

        drop(bot_ipc);
        drop(pri_ipc);
        drop(rig);
        assert!(!temp_dir.exists(), "temporary IPC directory must be removed on cleanup");
    }

    /// Real-binary fail-closed regression: passing `--follow-ipc` pointing at an unattached
    /// client IPC (`attach_state == None`, `local.valid == 0`) must abort `movement-matrix`
    /// within ~4 s instead of silently falling back to static `--origin`.
    #[test]
    fn movement_matrix_follow_ipc_fails_closed_when_host_ipc_is_unattached() {
        let client_bin = PathBuf::from(env!("CARGO_BIN_EXE_coop-client"));
        let server_bin = find_target_debug_server_bin();
        let secret = ephemeral_secret();

        let mut rig = LocalhostRig::new();
        let temp_dir = rig.temp_dir.clone();
        let pri_ipc_path = temp_dir.join("primary.ipc");
        let bot_dir = temp_dir.join("bot");
        fs::create_dir_all(&bot_dir).expect("create isolated bot dir");
        fs::set_permissions(&bot_dir, fs::Permissions::from_mode(0o700))
            .expect("chmod 0700 bot dir");
        let bot_ipc_path = bot_dir.join("secondary-bot.ipc");

        let mut server_addr = String::new();
        for _ in 0..3 {
            let port = allocate_loopback_udp_port();
            let addr = format!("127.0.0.1:{port}");
            let mut proc = Command::new(&server_bin)
                .args(["--bind", &addr, "--secret", &secret, "--duration", "25"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("TMPDIR", &temp_dir)
                .env("HOME", &temp_dir)
                .env("XDG_CONFIG_HOME", &temp_dir)
                .spawn()
                .expect("spawn coop-server");
            std::thread::sleep(Duration::from_millis(250));
            if proc.try_wait().expect("poll coop-server").is_none() {
                server_addr = addr;
                rig.server = Some(proc);
                break;
            }
        }
        assert!(rig.server.is_some());

        let pri_ipc_str = pri_ipc_path.to_str().expect("utf-8 pri ipc");
        rig.secondary = Some(spawn_client_with_stdin_secret(
            &client_bin,
            &[
                "--server", &server_addr,
                "--secret-stdin",
                "--name", "UnattachedPri",
                "--role", "primary",
                "--ipc", pri_ipc_str,
                "--fake-pos", "10,20,30",
                "--duration", "25",
            ],
            &secret,
            &temp_dir,
        ));
        let pri_ipc = wait_for_ipc_ready(&pri_ipc_path, rig.secondary.as_mut().unwrap(), Duration::from_secs(8));
        assert_eq!(pri_ipc.header().attach_state, AttachState::None);

        let bot_ipc_str = bot_ipc_path.to_str().expect("utf-8 bot ipc");
        rig.bot = Some(spawn_client_with_stdin_secret(
            &client_bin,
            &[
                "--server", &server_addr,
                "--secret-stdin",
                "--name", "MatrixBotFailClosed",
                "--role", "secondary",
                "--ipc", bot_ipc_str,
                "--duration", "25",
            ],
            &secret,
            &temp_dir,
        ));
        let bot_ipc = wait_for_ipc_ready(&bot_ipc_path, rig.bot.as_mut().unwrap(), Duration::from_secs(8));

        let started = Instant::now();
        let output = Command::new(&client_bin)
            .args([
                "bridge",
                "--ipc", bot_ipc_str,
                "qa-peer",
                "--scenario", "movement-matrix",
                "--origin", "10,20,30",
                "--duration", "34",
                "--follow-ipc", pri_ipc_str,
            ])
            .stdin(Stdio::null())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("TMPDIR", &temp_dir)
            .env("HOME", &temp_dir)
            .env("XDG_CONFIG_HOME", &temp_dir)
            .output()
            .expect("run fail-closed movement-matrix bridge");

        let elapsed = started.elapsed();
        assert!(
            !output.status.success(),
            "movement-matrix with unattached --follow-ipc must fail closed, got {output:?}"
        );
        assert!(
            elapsed < Duration::from_secs(12),
            "fail-closed abort should trigger near 4 s, took {elapsed:.1?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("owner stopped publishing valid positions"),
            "unexpected stderr: {stderr}"
        );
        assert_eq!(bot_ipc.header().attach_state, AttachState::Stopped);
        assert_eq!(bot_ipc.header().game_pid, 0);

        drop(bot_ipc);
        drop(pri_ipc);
        drop(rig);
        assert!(!temp_dir.exists());
    }

    /// Real-binary regression for the `2.0.0-beta.3.1` capability-based election fix:
    /// 1) A real-engine host reporting `ped_pool_pct = 81% (> 75%)`, `veh_pool_pct = 52%`,
    ///    `script_veh_cap = 100` joined by a non-pop `QABot` (`follow-owner`, any name, even
    ///    with `role=primary`) MUST stay `Owner` (`0` flips to `QABot`, `0` `OwnerPoolPressure`
    ///    migrations in server log).
    /// 2) Starting `bridge qa-peer --scenario mirror-host` on that same bot explicitly claims
    ///    `ACTION_CLAIM_SIM_OWNER(1)`, cleanly becomes `Owner` streaming mirrored traffic to the
    ///    real game client, and cleanly returns authority on exit (`ACTION_CLAIM_SIM_OWNER(0)`).
    #[test]
    fn pressured_real_host_keeps_authority_against_qabot_while_mirror_host_takes_and_returns_it() {
        use coop_ipc::LocalSnapshot;
        use std::sync::atomic::Ordering::Relaxed;

        let client_bin = PathBuf::from(env!("CARGO_BIN_EXE_coop-client"));
        let server_bin = find_target_debug_server_bin();
        let secret = ephemeral_secret();

        let mut rig = LocalhostRig::new();
        let temp_dir = rig.temp_dir.clone();
        let srv_log = temp_dir.join("server.log");
        let host_ipc_path = temp_dir.join("real-host.ipc");
        let bot_dir = temp_dir.join("bot");
        fs::create_dir_all(&bot_dir).expect("create isolated bot dir");
        fs::set_permissions(&bot_dir, fs::Permissions::from_mode(0o700))
            .expect("chmod 0700 bot dir");
        let bot_ipc_path = bot_dir.join("qabot.ipc");

        let mut server_addr = String::new();
        let srv_log_str = srv_log.to_str().expect("utf-8 srv log");
        for _ in 0..3 {
            let port = allocate_loopback_udp_port();
            let addr = format!("127.0.0.1:{port}");
            let mut proc = Command::new(&server_bin)
                .args([
                    "--bind", &addr,
                    "--secret", &secret,
                    "--pop-profile", "full",
                    "--log", srv_log_str,
                    "--duration", "50",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("TMPDIR", &temp_dir)
                .env("HOME", &temp_dir)
                .env("XDG_CONFIG_HOME", &temp_dir)
                .spawn()
                .expect("spawn coop-server");
            std::thread::sleep(Duration::from_millis(250));
            if proc.try_wait().expect("poll coop-server").is_none() {
                server_addr = addr;
                rig.server = Some(proc);
                break;
            }
        }
        assert!(rig.server.is_some());

        let host_ipc_str = host_ipc_path.to_str().expect("utf-8 host ipc");
        rig.secondary = Some(spawn_client_with_stdin_secret(
            &client_bin,
            &[
                "--server", &server_addr,
                "--secret-stdin",
                "--name", "RealGame",
                "--role", "secondary",
                "--ipc", host_ipc_str,
                "--duration", "50",
            ],
            &secret,
            &temp_dir,
        ));
        let host_ipc = wait_for_ipc_ready(&host_ipc_path, rig.secondary.as_mut().unwrap(), Duration::from_secs(8));
        let host_id = host_ipc.header().local_player_id;

        // Publish live real-engine telemetry at 81% ped pool (> 75% OWNER_POOL_PRESSURE_PCT!).
        let mut t_ms = 100u32;
        let mut tick_real_host = |ped_pct: u8| -> u32 {
            t_ms = t_ms.wrapping_add(40);
            let h = host_ipc.header_raw();
            h.attach_state.store(AttachState::Attached as u8, Relaxed);
            h.ped_pool_pct.store(ped_pct, Relaxed);
            h.veh_pool_pct.store(52, Relaxed);
            h.alloc_frag_pct.store(4, Relaxed);
            h.script_veh_used.store(14, Relaxed);
            h.script_veh_cap.store(100, Relaxed);
            host_ipc.write_local(&LocalSnapshot {
                valid: 1,
                time_ms: t_ms,
                pos: [120.0, 220.0, 20.0],
                heading: 0.0,
                health: 200,
                max_health: 200,
                model_key: 0x6b13_b6b4_3f95_9856,
                ..LocalSnapshot::default()
            });
            h.game_heartbeat.fetch_add(1, Relaxed);
            t_ms
        };
        for _ in 0..10 {
            tick_real_host(81);
            std::thread::sleep(Duration::from_millis(35));
        }

        // Launch non-pop QABot with Primary role (previously stole authority via OwnerPoolPressure!).
        let bot_ipc_str = bot_ipc_path.to_str().expect("utf-8 bot ipc");
        rig.bot = Some(spawn_client_with_stdin_secret(
            &client_bin,
            &[
                "--server", &server_addr,
                "--secret-stdin",
                "--name", "QABot",
                "--role", "primary",
                "--ipc", bot_ipc_str,
                "--duration", "50",
            ],
            &secret,
            &temp_dir,
        ));
        let bot_ipc = wait_for_ipc_ready(&bot_ipc_path, rig.bot.as_mut().unwrap(), Duration::from_secs(8));
        let bot_id = bot_ipc.header().local_player_id;

        // Stage 1: Run non-pop `follow-owner` for 6 s -> pressured real game MUST remain Owner the entire time!
        rig.bridge = Some(
            Command::new(&client_bin)
                .args([
                    "bridge",
                    "--ipc", bot_ipc_str,
                    "qa-peer",
                    "--scenario", "follow-owner",
                    "--origin", "120,220,20",
                    "--duration", "6",
                    "--follow-ipc", host_ipc_str,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("TMPDIR", &temp_dir)
                .env("HOME", &temp_dir)
                .env("XDG_CONFIG_HOME", &temp_dir)
                .spawn()
                .expect("spawn follow-owner bridge"),
        );

        let mut saw_shared_owner = false;
        let deadline = Instant::now() + Duration::from_secs(12);
        let follow_status = loop {
            tick_real_host(81);
            let hh = host_ipc.header();
            let bh = bot_ipc.header();
            let hp = read_pop_remote_consistent(&host_ipc);
            assert_ne!(
                hh.zone_role, ZONE_ROLE_MIRROR,
                "pressured real host (81% ped pool) flipped to Mirror against non-pop QABot!"
            );
            assert_ne!(
                bh.zone_role, ZONE_ROLE_OWNER,
                "non-pop QABot stole Owner role from pressured real host!"
            );
            if hh.zone_role == ZONE_ROLE_OWNER && bh.zone_role == ZONE_ROLE_MIRROR && hp.zone.owner_id == host_id && hp.zone.solo == 0 {
                saw_shared_owner = true;
            }
            if let Some(status) = rig.bridge.as_mut().expect("bridge").try_wait().expect("poll follow-owner") {
                break status;
            }
            assert!(Instant::now() < deadline, "follow-owner timed out");
            std::thread::sleep(Duration::from_millis(40));
        };
        rig.bridge = None;
        assert!(follow_status.success(), "follow-owner failed: {follow_status}");
        assert!(saw_shared_owner, "real host never entered shared Owner while QABot stayed Mirror");

        // Stage 2: Start `mirror-host` on the same QABot -> explicit ACTION_CLAIM_SIM_OWNER(1) MUST
        // grant Owner to QABot and stream active population to the real game client (now healthy Mirror)!
        rig.bridge = Some(
            Command::new(&client_bin)
                .args([
                    "bridge",
                    "--ipc", bot_ipc_str,
                    "qa-peer",
                    "--scenario", "mirror-host",
                    "--origin", "120,220,20",
                    "--duration", "26",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("TMPDIR", &temp_dir)
                .env("HOME", &temp_dir)
                .env("XDG_CONFIG_HOME", &temp_dir)
                .spawn()
                .expect("spawn mirror-host bridge"),
        );
        let mirror_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            tick_real_host(35);
            let hh = host_ipc.header();
            let bh = bot_ipc.header();
            let hp = read_pop_remote_consistent(&host_ipc);
            if hh.zone_role == ZONE_ROLE_MIRROR
                && bh.zone_role == ZONE_ROLE_OWNER
                && hp.zone.owner_id == bot_id
                && hp.zone.veh_count >= 2
                && hp.zone.ped_count >= 4
            {
                break;
            }
            assert!(
                Instant::now() < mirror_deadline,
                "mirror-host failed to take over and stream to real client (host role={}, bot role={}, pop={:?})",
                hh.zone_role,
                bh.zone_role,
                hp.zone
            );
            std::thread::sleep(Duration::from_millis(40));
        }

        // Stop mirror-host, release explicit sim-owner (same IPC mailbox call Lease::drop issues
        // on clean exit), and keep QABot publishing live non-pop state alongside pressured RealGame
        // (81% ped pool): authority MUST return straight back to RealGame (`RealPlayerPriority`)!
        let _ = stop_child(&mut rig.bridge, Duration::from_secs(3));
        bot_ipc.submit_activity_cmd(coop_proto::activity::ACTION_CLAIM_SIM_OWNER, 0, 0);
        let return_deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let now_t = tick_real_host(81);
            let bh = bot_ipc.header_raw();
            bh.attach_state.store(AttachState::Attached as u8, Relaxed);
            bot_ipc.write_local(&LocalSnapshot {
                valid: 1,
                time_ms: now_t,
                pos: [124.0, 220.0, 20.0],
                heading: 0.0,
                health: 200,
                max_health: 200,
                model_key: 0x6b13_b6b4_3f95_9856,
                ..LocalSnapshot::default()
            });
            bh.game_heartbeat.fetch_add(1, Relaxed);
            let hh = host_ipc.header();
            let bh_snap = bot_ipc.header();
            let hp = read_pop_remote_consistent(&host_ipc);
            if hh.zone_role == ZONE_ROLE_OWNER
                && bh_snap.zone_role == ZONE_ROLE_MIRROR
                && hp.zone.owner_id == host_id
                && hp.zone.solo == 0
            {
                break;
            }
            assert!(
                Instant::now() < return_deadline,
                "authority did not return to pressured real host after sim-owner release (host={}, bot={})",
                hh.zone_role,
                bh_snap.zone_role
            );
            std::thread::sleep(Duration::from_millis(40));
        }

        let _ = stop_child(&mut rig.bot, Duration::from_secs(3));
        let _ = stop_child(&mut rig.secondary, Duration::from_secs(3));
        let _ = stop_child(&mut rig.server, Duration::from_secs(3));
        let log_txt = fs::read_to_string(&srv_log).unwrap_or_default();
        assert!(
            !log_txt.contains("OwnerPoolPressure"),
            "unexpected OwnerPoolPressure migration in server log:\n{log_txt}"
        );
        assert!(
            log_txt.contains("sim-owner -> true") && log_txt.contains("sim-owner -> false"),
            "mirror-host must explicitly claim and release sim-owner:\n{log_txt}"
        );
        assert!(
            log_txt.contains("RealPlayerPriority"),
            "releasing sim-owner must return authority via RealPlayerPriority:\n{log_txt}"
        );

        drop(bot_ipc);
        drop(host_ipc);
        drop(rig);
        assert!(!temp_dir.exists());
    }
}
