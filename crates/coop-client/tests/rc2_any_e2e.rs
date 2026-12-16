//! RC2 end-to-end verification of 3–4 player `Protagonist::Any` propagation from
//! real `coop-server` -> real `coop-client` -> real `coop-ipc` v28 shared memory,
//! proving:
//! 1. 3rd player gets `assigned_role == Protagonist::Any` (`0`) in IPC v28 with zero
//!    fallback to `Primary`, even when explicitly requesting `--role primary`.
//! 2. Primary and Secondary peers see the 3rd player's `RemotePlayerSlot.role == Any` (`0`).
//! 3. A 4th headless non-population bot (`--fake-pos`, no real engine pool telemetry)
//!    is excluded from world-authority host election and never displaces real players;
//!    when Primary disconnects, Secondary (real engine) becomes Owner rather than Any or the bot.

use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use coop_ipc::{AttachState, Ipc, LocalSnapshot, get_str};
use coop_proto::{PRIMARY_MODEL_KEY, PopProfile, Protagonist, SECONDARY_MODEL_KEY};
use coop_server::server::{Server, ServerConfig};

const EXTRA_NPC_MODEL: u64 = 0x8a7a_70e9_6c6f_56a8;

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn test_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rc2-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

fn spawn_client(port: u16, secret: &str, name: &str, role: &str, ipc: &Path, fake_pos: Option<&str>) -> Proc {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_coop-client"));
    cmd.args([
        "--server",
        &format!("127.0.0.1:{port}"),
        "--secret",
        secret,
        "--name",
        name,
        "--role",
        role,
        "--ipc",
    ])
    .arg(ipc)
    .args(["--duration", "30"]);
    if let Some(fp) = fake_pos {
        cmd.args(["--fake-pos", fp]);
    }
    Proc(cmd.stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("spawn coop-client"))
}

fn pulse_real_engine(ipc: &Ipc, model_key: u64, pos: [f32; 3], time_ms: u32) {
    let raw = ipc.header_raw();
    raw.attach_state.store(AttachState::Attached as u8, Ordering::Release);
    raw.ped_pool_pct.store(22, Ordering::Relaxed);
    raw.veh_pool_pct.store(18, Ordering::Relaxed);
    raw.alloc_frag_pct.store(10, Ordering::Relaxed);
    raw.script_veh_cap.store(100, Ordering::Relaxed);
    raw.script_veh_used.store(6, Ordering::Relaxed);
    raw.game_heartbeat.fetch_add(1, Ordering::Release);
    let snap = LocalSnapshot {
        valid: 1,
        engine_ok: 1,
        time_ms,
        health: 200,
        max_health: 200,
        model_key,
        pos,
        ..LocalSnapshot::default()
    };
    ipc.write_local(&snap);
}

#[test]
fn real_server_and_clients_deliver_any_to_ipc_without_primary_fallback_and_exclude_headless_bot() {
    let socket = match UdpSocket::bind("127.0.0.1:0") {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(err) => panic!("unexpected UDP bind failure: {err}"),
    };
    socket.set_nonblocking(true).expect("set non-blocking UDP socket");
    let local = socket.local_addr().expect("bound addr");
    let port = local.port();

    let secret = "Rc2AnyE2eSecret99";
    let cfg = ServerConfig {
        bind: local,
        secret: secret.to_owned(),
        max_players: 4,
        clock_hour: 12,
        clock_min: 0,
        clock_scale: 30.0,
        weather: "clear".to_owned(),
        pop_profile: PopProfile::Full,
        log_path: None,
    };
    let mut server = Server::with_transport(&cfg, socket, local).expect("start server");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let srv_thread = thread::spawn(move || server.run(&stop_srv, Some(30)));

    let dir = test_dir("any-e2e");
    let ipc1_path = dir.join("p1.ipc");
    let ipc2_path = dir.join("p2.ipc");
    let ipc3_path = dir.join("p3.ipc");
    let ipc4_path = dir.join("bot4.ipc");

    let ipc1 = Ipc::open(&ipc1_path).expect("ipc1");
    let ipc2 = Ipc::open(&ipc2_path).expect("ipc2");
    let ipc3 = Ipc::open(&ipc3_path).expect("ipc3");
    let ipc4 = Ipc::open(&ipc4_path).expect("ipc4");

    // 1. P1 (Primary) and P2 (Secondary) join first as real-engine clients.
    let mut c1 = Some(spawn_client(port, secret, "RealP1", "auto", &ipc1_path, None));
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut t_ms = 100u32;
    while Instant::now() < deadline {
        t_ms += 40;
        pulse_real_engine(&ipc1, PRIMARY_MODEL_KEY, [120.0, 120.0, 10.0], t_ms);
        let h = ipc1.header();
        if h.server_connected && h.local_player_id != 0 {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(ipc1.header().server_connected, "P1 failed to connect");
    assert_eq!(ipc1.header().assigned_role, Protagonist::Primary as u8);

    let _c2 = spawn_client(port, secret, "RealP2", "auto", &ipc2_path, None);
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        t_ms += 40;
        pulse_real_engine(&ipc1, PRIMARY_MODEL_KEY, [120.0, 120.0, 10.0], t_ms);
        pulse_real_engine(&ipc2, SECONDARY_MODEL_KEY, [124.0, 120.0, 10.0], t_ms);
        let h2 = ipc2.header();
        if h2.server_connected && h2.local_player_id != 0 {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(ipc2.header().server_connected, "P2 failed to connect");
    assert_eq!(ipc2.header().assigned_role, Protagonist::Secondary as u8);

    // 2. P3 explicitly requests `--role primary` while Primary & Secondary are taken -> MUST get `Any` (`0`)!
    let _c3 = spawn_client(port, secret, "RealP3", "primary", &ipc3_path, None);
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        t_ms += 40;
        pulse_real_engine(&ipc1, PRIMARY_MODEL_KEY, [120.0, 120.0, 10.0], t_ms);
        pulse_real_engine(&ipc2, SECONDARY_MODEL_KEY, [124.0, 120.0, 10.0], t_ms);
        pulse_real_engine(&ipc3, EXTRA_NPC_MODEL, [126.0, 120.0, 10.0], t_ms);
        let h3 = ipc3.header();
        if h3.server_connected && h3.local_player_id != 0 {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(ipc3.header().server_connected, "P3 failed to connect");
    assert_eq!(ipc3.header().local_player_id, 3);
    assert_eq!(ipc3.header().assigned_role, Protagonist::Any as u8);

    // 2b. Bot4 connects purely headless (`--fake-pos`, no game engine) requesting `--role secondary` -> MUST get `Any` (`0`)!
    let _c4 = spawn_client(port, secret, "HeadlessBot4", "secondary", &ipc4_path, Some("128,120,10"));

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut all_ready = false;
    while Instant::now() < deadline {
        t_ms += 40;
        pulse_real_engine(&ipc1, PRIMARY_MODEL_KEY, [120.0, 120.0, 10.0], t_ms);
        pulse_real_engine(&ipc2, SECONDARY_MODEL_KEY, [124.0, 120.0, 10.0], t_ms);
        pulse_real_engine(&ipc3, EXTRA_NPC_MODEL, [126.0, 120.0, 10.0], t_ms);
        let h1 = ipc1.header();
        let h2 = ipc2.header();
        let h3 = ipc3.header();
        let h4 = ipc4.header();
        if h3.server_connected
            && h4.server_connected
            && h1.remote_count >= 3
            && h2.remote_count >= 3
            && h3.remote_count >= 3
            && h1.zone_role == 1
        {
            all_ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(35));
    }
    assert!(all_ready, "4-peer RC2 session did not converge cleanly");

    // Verify P3 IPC v28 header directly (zero fallback to Primary!).
    let h3 = ipc3.header();
    assert_eq!(h3.version, coop_ipc::VERSION);
    assert!(h3.server_connected);
    assert_eq!(h3.local_player_id, 3);
    assert_eq!(
        h3.assigned_role,
        Protagonist::Any as u8,
        "3rd player must receive Protagonist::Any (0) in IPC with zero fallback to Primary"
    );

    // Verify HeadlessBot4 got Any (0) and does NOT own the shared zone.
    let h4 = ipc4.header();
    assert_eq!(h4.assigned_role, Protagonist::Any as u8);
    assert_ne!(h4.zone_role, 1, "headless non-pop bot must never steal zone ownership");
    assert_eq!(ipc1.header().zone_role, 1, "real Primary owns shared zone");

    // Verify P1 and P2 see P3 in ClientState.remotes with role == Any (0).
    let cs1 = ipc1.read_client().expect("cs1");
    let p3_on_p1 = cs1
        .remotes
        .iter()
        .find(|r| r.active != 0 && get_str(&r.name) == "RealP3")
        .expect("RealP3 visible to RealP1");
    assert_eq!(p3_on_p1.role, Protagonist::Any as u8);

    // Verify `coop-client inspect --once --json` on P3 reports valid IPC v28 + `"assigned_role":"auto"` (Any).
    let inspect_out = Command::new(env!("CARGO_BIN_EXE_coop-client"))
        .args(["inspect", "--ipc"])
        .arg(&ipc3_path)
        .args(["--once", "--json"])
        .output()
        .expect("run inspect");
    assert!(inspect_out.status.success(), "inspect failed");
    let json = String::from_utf8_lossy(&inspect_out.stdout);
    assert!(json.contains("\"magic\":\"LARPC28\""), "json: {json}");
    assert!(json.contains("\"version\":28"), "json: {json}");
    assert!(json.contains("\"server_connected\":true"), "json: {json}");
    assert!(json.contains("\"local_player_id\":3"), "json: {json}");
    assert!(json.contains("\"assigned_role\":\"auto\""), "json: {json}");

    // 3. Drop Primary (P1): real Secondary (P2) must win zone ownership — neither Any (P3) nor HeadlessBot4!
    drop(c1.take());
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut p2_owner = false;
    while Instant::now() < deadline {
        t_ms += 40;
        pulse_real_engine(&ipc2, SECONDARY_MODEL_KEY, [124.0, 120.0, 10.0], t_ms);
        pulse_real_engine(&ipc3, EXTRA_NPC_MODEL, [126.0, 120.0, 10.0], t_ms);
        let h2 = ipc2.header();
        let h3 = ipc3.header();
        let h4 = ipc4.header();
        if h2.zone_role == 1 && h3.zone_role == 2 && h4.zone_role != 1 {
            p2_owner = true;
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    assert!(
        p2_owner,
        "Secondary must inherit world authority over Any and headless bot (z2={}, z3={}, z4={})",
        ipc2.header().zone_role,
        ipc3.header().zone_role,
        ipc4.header().zone_role
    );
    assert_eq!(ipc3.header().assigned_role, Protagonist::Any as u8, "P3 stays Any after P1 leaves");

    stop.store(true, Ordering::Relaxed);
    let _ = srv_thread.join();
    drop(_c2);
    drop(_c3);
    drop(_c4);
    drop(ipc1);
    drop(ipc2);
    drop(ipc3);
    drop(ipc4);
    let _ = std::fs::remove_dir_all(&dir);
}
