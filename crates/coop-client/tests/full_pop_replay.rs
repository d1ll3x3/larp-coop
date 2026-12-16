//! Offline multi-process UDP+IPC E2E verification for `coop-client bridge full-pop-replay`.
//!
//! Strictly ephemeral loopback (`port != 27060`), random secret via `--secret-stdin`, zero live
//! game launch, and zero user-file touches. Supports optional `COOP_TEST_SERVER_BIN` /
//! `COOP_TEST_CLIENT_BIN` overrides so packaged `dist/linux` builds can be validated identically.

use std::fs;
use std::io::Write as _;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use coop_ipc::{
    AttachState, Ipc, LocalPopSnapshot, LocalSnapshot, MAX_POP_PEDS, MAX_POP_VEHS, PopPedSlot,
    PopVehSlot, RemotePopSnapshot,
};
use coop_proto::{DRIVER_SEAT, PopPedKind, PopVehKind, SECONDARY_MODEL_KEY, VehicleKind, vflag};

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port_not_27060() -> u16 {
    for _ in 0..32 {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral UDP port");
        let port = sock.local_addr().unwrap().port();
        if port != 27060 {
            return port;
        }
    }
    panic!("failed to allocate ephemeral UDP port != 27060");
}

fn client_bin() -> PathBuf {
    if let Ok(p) = std::env::var("COOP_TEST_CLIENT_BIN")
        && !p.trim().is_empty()
    {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_BIN_EXE_coop-client"))
}

fn server_bin() -> PathBuf {
    if let Ok(p) = std::env::var("COOP_TEST_SERVER_BIN")
        && !p.trim().is_empty()
    {
        return PathBuf::from(p);
    }
    client_bin().parent().unwrap().join("coop-server")
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("coop-fpreplay-e2e-{tag}-{}-{nanos}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn_client(port: u16, secret: &str, name: &str, role: &str, ipc: &Path) -> ChildGuard {
    let mut child = Command::new(client_bin())
        .args([
            "--server",
            &format!("127.0.0.1:{port}"),
            "--secret-stdin",
            "--name",
            name,
            "--role",
            role,
            "--ipc",
            ipc.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn coop-client");
    if let Some(mut stdin) = child.stdin.take() {
        writeln!(stdin, "{secret}").expect("write secret to stdin");
    }
    ChildGuard(child)
}

fn wait_ipc_connected(ipc_path: &Path, expected_role: Option<u8>, timeout: Duration) {
    let t0 = Instant::now();
    while t0.elapsed() < timeout {
        if let Ok(ipc) = Ipc::open_existing(ipc_path) {
            let h = ipc.header();
            if h.server_connected
                && expected_role.is_none_or(|r| h.assigned_role == r)
            {
                return;
            }
        }
        thread::sleep(Duration::from_millis(40));
    }
    panic!("timed out waiting for {} to connect", ipc_path.display());
}

/// Simulates a live Secondary game engine over `host_ipc`:
/// - Owner mode: publishes `ped_count` peds + `veh_count` vehs (`4` police, half moving + drivers).
/// - Mirror mode: simulates realistic progressive materialization ramp (`95%` / `100%`) and
///   elevated `script_veh_used`, then drains `script_veh_used` cleanly after returning to Owner.
fn spawn_secondary_engine_thread(
    host_ipc_path: PathBuf,
    ped_count: u16,
    veh_count: u16,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let ipc = Ipc::open_existing(&host_ipc_path).expect("open host ipc");
        let hdr = ipc.header_raw();
        hdr.game_pid.store(std::process::id(), Ordering::Release);
        hdr.attach_state.store(AttachState::Attached as u8, Ordering::Release);
        hdr.ped_pool_pct.store(45, Ordering::Release);
        hdr.veh_pool_pct.store(40, Ordering::Release);
        hdr.alloc_frag_pct.store(3, Ordering::Release);
        hdr.script_veh_used.store(6, Ordering::Release);
        hdr.script_veh_cap.store(100, Ordering::Release);

        let origin = [1650.0_f32, 2255.0_f32, 3.2_f32];
        let mut pop_out = LocalPopSnapshot::boxed_default();
        let mut pop_in = RemotePopSnapshot::boxed_default();
        let start = Instant::now();
        let mut scan_seq: u32 = 0;
        let mut mirror_entered_at: Option<Instant> = None;
        let mut cur_mat_vehs: u16 = 0;
        let mut cur_mat_peds: u16 = 0;
        let mut cur_script_vehs: u16 = 6;

        while !stop.load(Ordering::Relaxed) {
            let t = start.elapsed().as_secs_f32();
            let t_ms = (start.elapsed().as_millis() as u32).max(1);
            // SAFETY: sole simulated game-side consumer of `host_ipc`'s client->game ring.
            while unsafe { ipc.client_to_game().pop() }.is_some() {}
            hdr.game_heartbeat.fetch_add(1, Ordering::Release);
            hdr.attach_state.store(AttachState::Attached as u8, Ordering::Release);

            let local = LocalSnapshot {
                valid: 1,
                role: 2, // Secondary real engine
                engine_ok: 1,
                natives_found: 299,
                natives_total: 299,
                time_ms: t_ms,
                health: 200,
                max_health: 200,
                model_key: SECONDARY_MODEL_KEY,
                pos: origin,
                heading: 0.0,
                wanted_level: 0,
                wanted_epoch: 1,
                ..LocalSnapshot::default()
            };
            ipc.write_local(&local);

            if ipc.read_pop_remote_into(&mut pop_in) {
                if pop_in.zone.is_owner != 0 && pop_in.zone.solo == 0 {
                    // Post-exit drain simulation (Beta.4 `adopt_mirrors_to_owner` release)
                    if mirror_entered_at.take().is_some() || cur_script_vehs > 6 {
                        cur_script_vehs = cur_script_vehs.saturating_sub(4).max(6);
                    }
                    cur_mat_vehs = 0;
                    cur_mat_peds = 0;
                    hdr.script_veh_used.store(cur_script_vehs, Ordering::Release);
                    hdr.world_pop_vehs_live.store(veh_count, Ordering::Release);
                    hdr.world_pop_peds_live.store(ped_count, Ordering::Release);

                    scan_seq = scan_seq.wrapping_add(1).max(1);
                    pop_out.clear_in_place();
                    pop_out.pop_epoch = pop_in.zone.pop_epoch.max(1);
                    pop_out.scan_seq = scan_seq;
                    let vc = usize::from(veh_count).min(MAX_POP_VEHS);
                    for idx in 0..vc {
                        let is_pol = idx < 4;
                        let moving = idx < vc / 2;
                        let rad = 12.0 + (idx as f32) * 3.1;
                        let ang = if moving { t * (4.5 / rad) } else { 0.0 } + (idx as f32) * 0.22;
                        let x = origin[0] + ang.cos() * rad;
                        let y = origin[1] + ang.sin() * rad;
                        let vx = if moving { -ang.sin() * 4.5 } else { 0.0 };
                        let vy = if moving { ang.cos() * 4.5 } else { 0.0 };
                        pop_out.vehs[idx] = PopVehSlot {
                            active: 1,
                            kind: if is_pol { PopVehKind::Police as u8 } else { PopVehKind::Ambient as u8 },
                            veh_kind: VehicleKind::Ground as u8,
                            steer_i8: 0,
                            net_id: (idx + 1) as u16,
                            entity_gen: 1,
                            flags: if moving { vflag::ENGINE_ON } else { vflag::HANDBRAKE },
                            priority_tier: if is_pol { 1 } else { 2 },
                            pop_type: 5,
                            look_hash: 0x1000 + (idx as u32),
                            model_hash: if is_pol { 0x65a4_6d35_b8a9_cfad } else { 0x3d45_e1e6_9ec0_9232 },
                            pos: [x, y, origin[2]],
                            vel: [vx, vy, 0.0],
                            rot: [0.0, 0.0, ang],
                            age_ms: 0,
                        };
                    }
                    pop_out.veh_count = vc as u16;
                    let pc = usize::from(ped_count).min(MAX_POP_PEDS);
                    for idx in 0..pc {
                        let is_driver = idx < vc / 2;
                        let is_pol = idx < 4;
                        let (px, py, vx, vy, veh_nid, seat) = if is_driver {
                            let v = pop_out.vehs[idx];
                            (v.pos[0], v.pos[1], v.vel[0], v.vel[1], u32::from(v.net_id), DRIVER_SEAT)
                        } else {
                            let rad = 8.0 + ((idx % 45) as f32) * 2.4;
                            let ang = t * (1.4 / rad) + (idx as f32) * 0.17;
                            (
                                origin[0] + ang.cos() * rad,
                                origin[1] + ang.sin() * rad,
                                -ang.sin() * 1.4,
                                ang.cos() * 1.4,
                                0,
                                0,
                            )
                        };
                        pop_out.peds[idx] = PopPedSlot {
                            active: 1,
                            kind: if is_pol { PopPedKind::Police as u8 } else { PopPedKind::Ambient as u8 },
                            seat,
                            priority_tier: if is_pol { 1 } else { 3 },
                            net_id: (idx + 1) as u16,
                            entity_gen: 1,
                            flags: 0,
                            health: 200,
                            veh_net_id: veh_nid,
                            weapon: 0,
                            variation_hash: 0x5000 + (idx as u32),
                            model_hash: 0x8a7a_70e9_6c6f_56a8 + ((idx % 4) as u64),
                            pos: [px, py, origin[2]],
                            vel: [vx, vy, 0.0],
                            heading: 0.0,
                            age_ms: 0,
                        };
                    }
                    pop_out.ped_count = pc as u16;
                    pop_out.telemetry.pop_epoch = pop_out.pop_epoch;
                    pop_out.telemetry.peds_detected = pc as u16;
                    pop_out.telemetry.peds_eligible = pc as u16;
                    pop_out.telemetry.peds_registered = pc as u16;
                    pop_out.telemetry.peds_materialized = pc as u16;
                    pop_out.telemetry.vehs_detected = vc as u16;
                    pop_out.telemetry.vehs_eligible = vc as u16;
                    pop_out.telemetry.vehs_registered = vc as u16;
                    pop_out.telemetry.vehs_materialized = vc as u16;
                    ipc.write_pop_local(&pop_out);
                } else if pop_in.zone.is_owner == 0 && pop_in.zone.solo == 0 {
                    // Mirror mode: progressive warm ramp (2 veh/tick, 12 ped/tick) so 95%/100% are measurable.
                    mirror_entered_at.get_or_insert_with(Instant::now);
                    let target_v = pop_in.zone.veh_count;
                    let target_p = pop_in.zone.ped_count;
                    cur_mat_vehs = (cur_mat_vehs + 2).min(target_v);
                    cur_mat_peds = (cur_mat_peds + 12).min(target_p);
                    cur_script_vehs = 6 + cur_mat_vehs;
                    hdr.script_veh_used.store(cur_script_vehs, Ordering::Release);
                    hdr.world_pop_vehs_live.store(cur_mat_vehs, Ordering::Release);
                    hdr.world_pop_peds_live.store(cur_mat_peds, Ordering::Release);

                    pop_out.clear_in_place();
                    pop_out.pop_epoch = pop_in.zone.pop_epoch;
                    pop_out.telemetry.pop_epoch = pop_in.zone.pop_epoch;
                    pop_out.telemetry.peds_registered = target_p;
                    pop_out.telemetry.peds_materialized = cur_mat_peds;
                    pop_out.telemetry.vehs_registered = target_v;
                    pop_out.telemetry.vehs_materialized = cur_mat_vehs;
                    ipc.write_pop_local(&pop_out);
                }
            }
            thread::sleep(Duration::from_millis(40));
        }

        ipc.write_local(&LocalSnapshot::default());
        hdr.attach_state.store(AttachState::Stopped as u8, Ordering::Release);
        hdr.game_pid.store(0, Ordering::Release);
    })
}

fn json_u64(json: &str, key: &str) -> u64 {
    let needle = format!("\"{key}\":");
    let start = json.find(&needle).unwrap_or_else(|| panic!("missing key {key} in {json}")) + needle.len();
    let rest = json[start..].trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse::<u64>().unwrap_or_else(|e| panic!("bad u64 for {key}: {e} in {json}"))
}

fn json_bool(json: &str, key: &str) -> bool {
    let needle = format!("\"{key}\":");
    let start = json.find(&needle).unwrap_or_else(|| panic!("missing key {key} in {json}")) + needle.len();
    let rest = json[start..].trim_start();
    if rest.starts_with("true") {
        true
    } else if rest.starts_with("false") {
        false
    } else {
        panic!("bad bool for {key} in {json}");
    }
}

fn json_non_null_f64(json: &str, key: &str) -> f64 {
    let needle = format!("\"{key}\":");
    let start = json.find(&needle).unwrap_or_else(|| panic!("missing key {key} in {json}")) + needle.len();
    let rest = json[start..].trim_start();
    assert!(!rest.starts_with("null"), "expected numeric value for {key}, got null in {json}");
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .unwrap_or(rest.len());
    rest[..end].parse::<f64>().unwrap_or_else(|e| panic!("bad f64 for {key}: {e} in {json}"))
}

struct CaseOutcome {
    status_ok: bool,
    stdout_json: String,
    sim_owner_claims: usize,
    sim_owner_releases: usize,
    wanted_changes: usize,
    g2c_dropped: u32,
    c2g_dropped: u32,
}

fn run_replay_case(
    tag: &str,
    peds: u16,
    vehs: u16,
    capture_secs: u64,
    playback_secs: u64,
    drain_secs: u64,
    force_stale_ms: u64,
) -> CaseOutcome {
    let port = free_port_not_27060();
    let secret = format!("fpreplay-{tag}-{}", std::process::id());
    let dir = unique_dir(tag);
    let host_ipc = dir.join("host.ipc");
    let peer_ipc = dir.join("peer.ipc");
    let srv_log = dir.join("server.log");

    let _srv = ChildGuard(
        Command::new(server_bin())
            .args([
                "--bind",
                &format!("127.0.0.1:{port}"),
                "--secret",
                &secret,
                "--pop-profile",
                "full",
                "--log",
                srv_log.to_str().unwrap(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn coop-server"),
    );
    thread::sleep(Duration::from_millis(250));

    let _host_cli = spawn_client(port, &secret, "SimSecondary", "secondary", &host_ipc);
    wait_ipc_connected(&host_ipc, Some(2), Duration::from_secs(6));

    let stop_sim = Arc::new(AtomicBool::new(false));
    let sim_thread = spawn_secondary_engine_thread(host_ipc.clone(), peds, vehs, Arc::clone(&stop_sim));
    thread::sleep(Duration::from_millis(250));

    let _peer_cli = spawn_client(port, &secret, "ReplayPrimaryBot", "primary", &peer_ipc);
    wait_ipc_connected(&peer_ipc, Some(1), Duration::from_secs(6));

    let output = Command::new(client_bin())
        .args([
            "bridge",
            "--ipc",
            peer_ipc.to_str().unwrap(),
            "full-pop-replay",
            "--host-ipc",
            host_ipc.to_str().unwrap(),
            "--capture-secs",
            &capture_secs.to_string(),
            "--playback-secs",
            &playback_secs.to_string(),
            "--drain-secs",
            &drain_secs.to_string(),
            "--force-stale-ms",
            &force_stale_ms.to_string(),
        ])
        .output()
        .expect("run coop-client bridge full-pop-replay");

    stop_sim.store(true, Ordering::Relaxed);
    let _ = sim_thread.join();

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let stdout_json = stdout_text.lines().last().unwrap_or("").trim().to_owned();
    let log_text = fs::read_to_string(&srv_log).unwrap_or_default();
    let sim_owner_claims = log_text.lines().filter(|l| l.contains("sim-owner -> true")).count();
    let sim_owner_releases = log_text.lines().filter(|l| l.contains("sim-owner -> false")).count();
    let wanted_changes = log_text.lines().filter(|l| l.contains("party wanted level ->")).count();

    let (g2c_dropped, c2g_dropped) = Ipc::open_existing(&host_ipc)
        .map(|ipc| (ipc.game_to_client().dropped(), ipc.client_to_game().dropped()))
        .unwrap_or((0, 0));

    let _ = fs::remove_dir_all(&dir);
    CaseOutcome {
        status_ok: output.status.success(),
        stdout_json,
        sim_owner_claims,
        sim_owner_releases,
        wanted_changes,
        g2c_dropped,
        c2g_dropped,
    }
}

#[test]
fn positive_180p_28v_records_95_100_ids_police_and_script_veh_drain() {
    let res = run_replay_case("pos180", 180, 28, 5, 8, 3, 0);
    assert!(res.status_ok, "positive replay failed: {}", res.stdout_json);
    assert!(res.stdout_json.contains("\"status\":\"PASS\""), "{}", res.stdout_json);
    assert!(json_bool(&res.stdout_json, "sim_owner_claimed"));
    assert_eq!(json_u64(&res.stdout_json, "cap_max_peds"), 180);
    assert_eq!(json_u64(&res.stdout_json, "cap_max_vehs"), 28);
    assert!(json_bool(&res.stdout_json, "host_mirror_saw_non_owner"));
    assert_eq!(json_u64(&res.stdout_json, "matched_peds_exact_model_pos"), 180, "{}", res.stdout_json);
    assert_eq!(json_u64(&res.stdout_json, "matched_vehs_exact_model_pos"), 28, "{}", res.stdout_json);
    assert_eq!(json_u64(&res.stdout_json, "peak_unique_veh_ids"), 28);
    assert_eq!(json_u64(&res.stdout_json, "peak_unique_ped_ids"), 180);
    assert_eq!(json_u64(&res.stdout_json, "dup_veh_ids_max"), 0);
    assert_eq!(json_u64(&res.stdout_json, "dup_ped_ids_max"), 0);
    assert_eq!(json_u64(&res.stdout_json, "peak_police_vehs"), 4);
    assert_eq!(json_u64(&res.stdout_json, "peak_police_peds"), 4);
    assert!(json_u64(&res.stdout_json, "peak_moving_vehs") >= 10);

    // 95% and 100% convergence milestones recorded and ordered.
    let v95 = json_non_null_f64(&res.stdout_json, "veh_95pct_s");
    let v100 = json_non_null_f64(&res.stdout_json, "veh_100pct_s");
    let p95 = json_non_null_f64(&res.stdout_json, "ped_95pct_s");
    let p100 = json_non_null_f64(&res.stdout_json, "ped_100pct_s");
    assert!(v95 <= v100 && p95 <= p100, "95% must precede or equal 100%: {}", res.stdout_json);

    // Post-exit script_veh_used drain verified after sim_owner release.
    assert!(json_u64(&res.stdout_json, "peak_script_veh_mirror") >= 30);
    assert_eq!(json_u64(&res.stdout_json, "post_exit_script_veh_last"), 6);
    assert!(json_u64(&res.stdout_json, "post_exit_script_veh_drained") >= 24);
    assert!(json_bool(&res.stdout_json, "host_regained_owner"));

    assert_eq!(res.sim_owner_claims, 1);
    assert_eq!(res.sim_owner_releases, 1);
    assert_eq!(res.wanted_changes, 0);
    assert_eq!(res.g2c_dropped, 0);
    assert_eq!(res.c2g_dropped, 0);
}

#[test]
fn fail_closed_aborts_before_sim_owner_claim_on_empty_and_stale_captures() {
    // 1. Empty capture (0 peds / 0 vehs) -> MUST NOT claim sim_owner!
    let empty = run_replay_case("empty", 0, 0, 3, 4, 3, 0);
    assert!(!empty.status_ok, "empty capture must fail closed");
    assert!(empty.stdout_json.contains("\"status\":\"REJECTED_BEFORE_CLAIM\""), "{}", empty.stdout_json);
    assert!(!json_bool(&empty.stdout_json, "sim_owner_claimed"));
    assert_eq!(empty.sim_owner_claims, 0, "empty capture MUST NEVER claim sim_owner");

    // 2. Stale capture (> 25 s) -> MUST NOT claim sim_owner!
    let stale = run_replay_case("stale", 60, 10, 3, 4, 3, 30_000);
    assert!(!stale.status_ok, "stale capture must fail closed");
    assert!(stale.stdout_json.contains("\"status\":\"REJECTED_BEFORE_CLAIM\""), "{}", stale.stdout_json);
    assert!(!json_bool(&stale.stdout_json, "sim_owner_claimed"));
    assert_eq!(stale.sim_owner_claims, 0, "stale capture MUST NEVER claim sim_owner");
}
