//! End-to-end integration test: 2 real `coop-client` processes <-> 1 real `coop-server`.
//!
//! Verifies:
//! 1. Handshake (`Hello` -> `Welcome`) + deterministic `Primary`/`Secondary` role assignment.
//! 2. Authoritative `WorldTick` (clock & weather) reaches both clients.
//! 3. `PlayerJoined` arrives via SPSC `client_to_game` queue + interpolated `PlayerState` in `ClientState`.
//! 4. Reliable `Waypoint` and `Appearance` (`OutfitSync`) cross client 1 -> server -> client 2.
//! 5. Paused player (`pflag::PAUSED`) stays alive and visible on peer.
//! 6. Clean disconnect -> peer receives `PlayerLeft` -> reconnect cleanly reuses the freed `Primary` role.
//! 7. `coop-client inspect --once --json` outputs valid v21 JSON.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use coop_ipc::{EventKind, Ipc, IpcEvent, LocalSnapshot, OutfitItemSnapshot, WaypointSnapshot, get_str};
use coop_proto::{Protagonist, pflag};

fn temp_ipc(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("coop-v2-e2e");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}-{}.ipc", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0").and_then(|s| s.local_addr()).map(|a| a.port()).expect("free port")
}

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn server_bin() -> PathBuf {
    let client = PathBuf::from(env!("CARGO_BIN_EXE_coop-client"));
    let exe_name = if cfg!(windows) { "coop-server.exe" } else { "coop-server" };
    client.parent().unwrap().join(exe_name)
}

fn spawn_server(port: u16, secret: &str) -> Proc {
    let bin = server_bin();
    assert!(bin.is_file(), "expected coop-server binary next to coop-client at {}", bin.display());
    Proc(
        Command::new(bin)
            .args([
                "--bind",
                &format!("127.0.0.1:{port}"),
                "--secret",
                secret,
                "--max-players",
                "4",
                "--clock-start",
                "14:30",
                "--weather",
                "rain",
                "--duration",
                "40",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("coop-server starts"),
    )
}

fn spawn_client(port: u16, secret: &str, name: &str, ipc: &Path) -> Proc {
    Proc(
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
                "--duration",
                "40",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("coop-client starts"),
    )
}

fn open_ipc_wait(path: &Path, ms: u64) -> Ipc {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        if let Ok(ipc) = Ipc::open_existing(path) {
            return ipc;
        }
        assert!(Instant::now() < end, "IPC {} did not appear within {ms} ms", path.display());
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn wait_until(ms: u64, what: &str, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("{what}: timed out after {ms} ms");
}

#[test]
fn two_clients_and_one_dedicated_server_full_lifecycle() {
    let port = free_port();
    let secret = "v2-e2e-secret";
    let ipc1_path = temp_ipc("c1");
    let ipc2_path = temp_ipc("c2");

    let _srv = spawn_server(port, secret);
    std::thread::sleep(Duration::from_millis(200));

    let c1 = spawn_client(port, secret, "Alpha", &ipc1_path);
    let ipc1 = open_ipc_wait(&ipc1_path, 5_000);
    wait_until(5_000, "client 1 connects as Primary", || {
        let h = ipc1.header();
        h.server_connected && h.local_player_id == 1 && h.assigned_role == Protagonist::Primary as u8
    });

    let _c2 = spawn_client(port, secret, "Bravo", &ipc2_path);
    let ipc2 = open_ipc_wait(&ipc2_path, 5_000);
    wait_until(5_000, "client 2 connects as Secondary", || {
        let h = ipc2.header();
        h.server_connected && h.local_player_id == 2 && h.assigned_role == Protagonist::Secondary as u8
    });

    // Both receive authoritative WorldTick (14:30, rain).
    wait_until(3_000, "client 2 gets authoritative world clock", || {
        ipc2.read_client().is_some_and(|c| c.world.valid != 0 && c.world.clock_hour == 14 && c.world.rain > 0.5)
    });

    // Simulate game DLL on client 1 writing player state + outfit + waypoint.
    let mut loc1 = LocalSnapshot {
        valid: 1,
        time_ms: 1000,
        pos: [120.0, -45.0, 12.0],
        heading: 1.2,
        health: 190,
        max_health: 200,
        model_key: 0xfbf1_dae4_1545_b75d,
        outfit_hash: 0x1234_5678,
        waypoint: WaypointSnapshot::at([300.0, -400.0, 20.0]),
        ..LocalSnapshot::default()
    };
    loc1.outfit.model = loc1.model_key;
    loc1.outfit.hash = loc1.outfit_hash;
    loc1.outfit.count = 2;
    loc1.outfit.items[0] = OutfitItemSnapshot { item: 0x1111, palette: 0xaaaa };
    loc1.outfit.items[1] = OutfitItemSnapshot { item: 0x2222, palette: 0xbbbb };

    let mut hb1 = 1u64;
    let mut tick_c1 = |snap: &LocalSnapshot| {
        hb1 += 1;
        ipc1.write_local(snap);
        ipc1.header_raw().game_heartbeat.store(hb1, Ordering::Release);
    };

    // Wait for client 2 to receive Alpha's state, outfit, and waypoint!
    let mut saw_joined = false;
    let mut saw_outfit = false;
    let mut saw_wp = false;
    wait_until(5_000, "client 2 receives Alpha state, outfit, and waypoint", || {
        loc1.time_ms += 33;
        tick_c1(&loc1);
        // SAFETY: test acts as DLL consumer for `ipc2.client_to_game`.
        while let Some(ev) = unsafe { ipc2.client_to_game().pop() } {
            match ev.event_kind() {
                EventKind::PlayerJoined if ev.player_id == 1 && get_str(&ev.name) == "Alpha" => saw_joined = true,
                EventKind::OutfitSync if ev.player_id == 1 && ev.u32_a == 0x1234_5678 => saw_outfit = true,
                EventKind::Waypoint if ev.player_id == 1 && ev.flags == 1 => saw_wp = true,
                _ => {}
            }
        }
        let ok_state = ipc2.read_client().is_some_and(|c| {
            c.remotes.iter().any(|r| {
                r.active != 0
                    && r.player_id == 1
                    && (r.pos[0] - 120.0).abs() < 1.0
                    && r.outfit.hash == 0x1234_5678
                    && r.outfit.count == 2
                    && r.waypoint.get() == Some([300.0, -400.0, 20.0])
            })
        });
        saw_joined && saw_outfit && saw_wp && ok_state
    });

    // Pause Alpha: Bravo must see `paused == true` and Alpha stays visible.
    loc1.flags = pflag::PAUSED;
    wait_until(3_000, "client 2 sees Alpha paused without disappearing", || {
        tick_c1(&loc1);
        ipc2.read_client().is_some_and(|c| c.remotes.iter().any(|r| r.active != 0 && r.player_id == 1 && r.flags & pflag::PAUSED != 0))
    });

    // Verify `coop-client inspect --once --json` works cleanly on IPC v24.
    let inspect_out = Command::new(env!("CARGO_BIN_EXE_coop-client"))
        .args(["inspect", "--ipc", ipc2_path.to_str().unwrap(), "--once", "--json"])
        .output()
        .expect("inspect runs");
    assert!(inspect_out.status.success());
    let json_text = String::from_utf8_lossy(&inspect_out.stdout);
    assert!(json_text.contains("\"version\":24") && json_text.contains("\"name\":\"Alpha\"") && json_text.contains("\"paused\":true"), "{json_text}");

    // Gracefully disconnect client 1 -> client 2 receives PlayerLeft immediately -> newcomer reuses freed Primary role!
    #[cfg(unix)]
    {
        // SAFETY: sending SIGTERM to our own child process.
        unsafe { libc::kill(c1.0.id() as libc::pid_t, libc::SIGTERM) };
        let mut saw_left = false;
        wait_until(4_000, "client 2 receives PlayerLeft for Alpha", || {
            // SAFETY: sole consumer for `ipc2.client_to_game`.
            while let Some(ev) = unsafe { ipc2.client_to_game().pop() } {
                if ev.event_kind() == EventKind::PlayerLeft && ev.player_id == 1 {
                    saw_left = true;
                }
            }
            saw_left && ipc2.header().remote_count == 0
        });
    }
    drop(c1);

    let ipc3_path = temp_ipc("c3");
    let _c3 = spawn_client(port, secret, "Charlie", &ipc3_path);
    let ipc3 = open_ipc_wait(&ipc3_path, 5_000);
    wait_until(5_000, "reconnecting client reuses freed Primary slot", || {
        let h = ipc3.header();
        h.server_connected && h.local_player_id == 1 && h.assigned_role == Protagonist::Primary as u8
    });
    // Also verify pushing an explicit SPSC Waypoint from game -> client works.
    // SAFETY: sole producer for `ipc3.game_to_client`.
    unsafe {
        assert!(ipc3.game_to_client().push(IpcEvent::waypoint(0, true, [10.0, 20.0, 30.0])));
    }
    wait_until(4_000, "client 2 receives Charlie's SPSC waypoint", || {
        ipc2.read_client()
            .is_some_and(|c| c.remotes.iter().any(|r| r.active != 0 && get_str(&r.name) == "Charlie" && r.waypoint.get() == Some([10.0, 20.0, 30.0])))
    });

    let _ = std::fs::remove_file(ipc1_path);
    let _ = std::fs::remove_file(ipc2_path);
    let _ = std::fs::remove_file(ipc3_path);
}

#[test]
fn duplicate_ipc_client_is_blocked_and_same_name_reconnect_evicts_old_peer() {
    let port = free_port();
    let secret = "dedup-secret-v2";
    let _srv = spawn_server(port, secret);
    std::thread::sleep(Duration::from_millis(120));

    let ipc_a = temp_ipc("dedup-a");
    let ipc_b1 = temp_ipc("dedup-b1");
    let ipc_b2 = temp_ipc("dedup-b2");
    let _ca = spawn_client(port, secret, "HostPlayer", &ipc_a);
    let _cb1 = spawn_client(port, secret, "Friend", &ipc_b1);

    let a = open_ipc_wait(&ipc_a, 5_000);
    let b1 = open_ipc_wait(&ipc_b1, 5_000);
    wait_until(5_000, "both HostPlayer and Friend connect", || {
        a.header().server_connected && b1.header().server_connected && a.header().remote_count == 1
    });

    // 1. A second `coop-client` targeting the SAME IPC file must fail fast via exclusive OS lock.
    let dup_ipc = Command::new(env!("CARGO_BIN_EXE_coop-client"))
        .args([
            "--server",
            &format!("127.0.0.1:{port}"),
            "--secret",
            secret,
            "--name",
            "Friend",
            "--ipc",
            ipc_b1.to_str().unwrap(),
        ])
        .output()
        .expect("spawn duplicate ipc client");
    assert!(!dup_ipc.status.success(), "duplicate client on same IPC must be rejected");
    let err_txt = String::from_utf8_lossy(&dup_ipc.stderr);
    assert!(err_txt.contains("already active"), "unexpected stderr: {err_txt}");

    // 2. A second `Friend` connecting from the same IP on a fresh IPC must evict the old `Friend`
    //    so HostPlayer NEVER sees two `Friend` stand-ins simultaneously.
    let _cb2 = spawn_client(port, secret, "Friend", &ipc_b2);
    let b2 = open_ipc_wait(&ipc_b2, 5_000);
    wait_until(5_000, "new Friend connects and replaces old Friend without duplicating", || {
        let h_a = a.header();
        let h_b2 = b2.header();
        let friends = a
            .read_client()
            .map(|c| c.remotes.iter().filter(|r| r.active != 0 && get_str(&r.name) == "Friend").count())
            .unwrap_or(0);
        h_b2.server_connected && h_a.remote_count == 1 && friends == 1
    });

    // 3. `coop-client bridge` submits sandbox commands cleanly over live IPC.
    let seq_before = a.header_raw().sandbox_cmd_seq.load(std::sync::atomic::Ordering::Acquire);
    let bridge_out = Command::new(env!("CARGO_BIN_EXE_coop-client"))
        .args(["bridge", "--ipc", ipc_a.to_str().unwrap(), "heal"])
        .output()
        .expect("bridge heal runs");
    assert!(bridge_out.status.success(), "bridge failed: {}", String::from_utf8_lossy(&bridge_out.stderr));
    let seq_after = a.header_raw().sandbox_cmd_seq.load(std::sync::atomic::Ordering::Acquire);
    assert_eq!(seq_after, seq_before + 1);

    let _ = std::fs::remove_file(&ipc_a);
    let _ = std::fs::remove_file(coop_ipc::ipc_lock_path(&ipc_a));
    let _ = std::fs::remove_file(&ipc_b1);
    let _ = std::fs::remove_file(coop_ipc::ipc_lock_path(&ipc_b1));
    let _ = std::fs::remove_file(&ipc_b2);
    let _ = std::fs::remove_file(coop_ipc::ipc_lock_path(&ipc_b2));
}
