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

    // Verify `coop-client inspect --once --json` works cleanly on current IPC layout.
    let inspect_out = Command::new(env!("CARGO_BIN_EXE_coop-client"))
        .args(["inspect", "--ipc", ipc2_path.to_str().unwrap(), "--once", "--json"])
        .output()
        .expect("inspect runs");
    assert!(inspect_out.status.success());
    let json_text = String::from_utf8_lossy(&inspect_out.stdout);
    let expected_ver = format!("\"version\":{}", coop_ipc::VERSION);
    assert!(
        json_text.contains(&expected_ver)
            && json_text.contains("\"story\":{")
            && json_text.contains("\"name\":\"Alpha\"")
            && json_text.contains("\"paused\":true"),
        "{json_text}"
    );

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

fn spawn_client_role(port: u16, secret: &str, name: &str, role: &str, ipc: &Path) -> Proc {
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
                "--duration",
                "45",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("coop-client starts"),
    )
}

#[test]
fn automated_bot_story_qa_two_missions_restart_host_handover_and_inspect_json() {
    use coop_ipc::{StoryAction, StoryOutcome, StoryPhase};
    use coop_proto::{PRIMARY_MODEL_KEY, SECONDARY_MODEL_KEY};

    let port1 = free_port();
    let secret = "story-bot-qa-secret";
    let srv1 = spawn_server(port1, secret);
    std::thread::sleep(Duration::from_millis(120));

    let ipc_host1 = temp_ipc("story-bot-host1");
    let ipc_guest = temp_ipc("story-bot-guest");
    let ipc_host2 = temp_ipc("story-bot-host2");

    let mut c_host1 = Some(spawn_client_role(port1, secret, "HostBot1", "primary", &ipc_host1));
    let c_guest = spawn_client_role(port1, secret, "GuestBot", "secondary", &ipc_guest);
    let h1 = open_ipc_wait(&ipc_host1, 5_000);
    let g = open_ipc_wait(&ipc_guest, 5_000);

    let mut hb_h1 = 1u64;
    let mut hb_g = 1u64;
    let mut t_ms = 1_000u32;
    let mut h1_flags = 0u16;
    let tick_pair = |h1_on: bool, h1_f: u16, t: &mut u32, h_hb: &mut u64, g_hb: &mut u64| {
        *t += 33;
        if h1_on {
            *h_hb += 1;
            h1.write_local(&LocalSnapshot {
                valid: 1,
                role: Protagonist::Primary as u8,
                time_ms: *t,
                flags: h1_f,
                model_key: PRIMARY_MODEL_KEY,
                pos: [100.0, 200.0, 12.0],
                health: 200,
                max_health: 200,
                ..LocalSnapshot::default()
            });
            h1.header_raw().game_heartbeat.store(*h_hb, Ordering::Release);
            // SAFETY: sole consumer.
            while unsafe { h1.client_to_game().pop() }.is_some() {}
        }
        *g_hb += 1;
        g.write_local(&LocalSnapshot {
            valid: 1,
            role: Protagonist::Secondary as u8,
            time_ms: *t,
            flags: 0,
            model_key: SECONDARY_MODEL_KEY,
            pos: [104.0, 200.0, 12.0],
            health: 200,
            max_health: 200,
            ..LocalSnapshot::default()
        });
        g.header_raw().game_heartbeat.store(*g_hb, Ordering::Release);
        // SAFETY: sole consumer.
        while unsafe { g.client_to_game().pop() }.is_some() {}
    };

    wait_until(5_000, "real HostBot1 and GuestBot connect in StoryPhase::Idle", || {
        tick_pair(true, h1_flags, &mut t_ms, &mut hb_h1, &mut hb_g);
        h1.header().server_connected
            && g.header().server_connected
            && h1.read_story().is_some_and(|s| s.is_valid() && s.is_host(h1.header().local_player_id) && s.story_phase() == StoryPhase::Idle)
            && g.read_story().is_some_and(|s| s.is_valid() && s.host_id == h1.header().local_player_id && s.story_phase() == StoryPhase::Idle)
    });
    let sess1 = h1.read_story().unwrap().session_id;
    assert_ne!(sess1, 0);

    // Mission 1: Active -> explicit waypoint objective -> double-click Retry -> Pending -> stale Attempt 1 Complete rejected -> ConfirmComplete.
    h1_flags = pflag::IN_MISSION;
    wait_until(4_000, "Mission 1 Active over real localhost processes", || {
        tick_pair(true, h1_flags, &mut t_ms, &mut hb_h1, &mut hb_g);
        h1.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Active && s.mission_seq == 1 && s.attempt_seq == 1)
            && g.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Active && s.mission_seq == 1 && s.attempt_seq == 1)
    });

    let snap_m1 = h1.read_story().unwrap();
    let wp = [512.25, -240.5, 18.0];
    // SAFETY: sole producer.
    unsafe {
        assert!(h1.game_to_client().push(IpcEvent::story_cmd_for(&snap_m1, StoryAction::SetObjective, Some(wp))));
    }
    wait_until(4_000, "Mission 1 objective arrives on GuestBot IPC", || {
        tick_pair(true, h1_flags, &mut t_ms, &mut hb_h1, &mut hb_g);
        h1.read_story().is_some_and(|s| s.objective() == Some(wp))
            && g.read_story().is_some_and(|s| s.objective() == Some(wp))
    });

    // Double-click ConfirmRetry bound to same (attempt=1, rev): must advance attempt ONCE (1 -> 2).
    let snap_obj = h1.read_story().unwrap();
    let retry_ev = IpcEvent::story_cmd_for(&snap_obj, StoryAction::ConfirmRetry, None);
    // SAFETY: sole producer.
    unsafe {
        assert!(h1.game_to_client().push(retry_ev));
        assert!(h1.game_to_client().push(retry_ev));
    }
    wait_until(4_000, "double-click Retry advances attempt to 2 and clears objective", || {
        tick_pair(true, h1_flags, &mut t_ms, &mut hb_h1, &mut hb_g);
        g.read_story().is_some_and(|s| s.mission_seq == 1 && s.attempt_seq == 2 && s.objective().is_none())
    });
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(g.read_story().unwrap().attempt_seq, 2);

    // Drop IN_MISSION -> PendingOutcome, attempt stale Complete for attempt 1 (rejected), then valid Complete for attempt 2.
    h1_flags = 0;
    wait_until(4_000, "Mission 1 drops to PendingOutcome", || {
        tick_pair(true, h1_flags, &mut t_ms, &mut hb_h1, &mut hb_g);
        h1.read_story().is_some_and(|s| s.story_phase() == StoryPhase::PendingOutcome && s.attempt_seq == 2)
            && g.read_story().is_some_and(|s| s.story_phase() == StoryPhase::PendingOutcome && s.attempt_seq == 2)
    });
    let snap_p1 = h1.read_story().unwrap();
    // SAFETY: sole producer.
    unsafe {
        assert!(h1.game_to_client().push(IpcEvent::story_confirm_complete(sess1, 1, 1, snap_p1.revision)));
    }
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(g.read_story().unwrap().story_phase(), StoryPhase::PendingOutcome);
    // SAFETY: sole producer.
    unsafe {
        assert!(h1.game_to_client().push(IpcEvent::story_cmd_for(&snap_p1, StoryAction::ConfirmComplete, None)));
    }
    wait_until(4_000, "Mission 1 Confirmed Completed on GuestBot IPC", || {
        tick_pair(true, h1_flags, &mut t_ms, &mut hb_h1, &mut hb_g);
        g.read_story().is_some_and(|s| {
            s.story_phase() == StoryPhase::Idle
                && s.story_outcome() == StoryOutcome::Completed
                && s.last_outcome_mission_seq == 1
                && s.last_outcome_attempt_seq == 2
        })
    });

    // Mission 2: Active -> HostBot1 exits cleanly -> GuestBot sees HostLeft -> HostBot2 takes Primary with NEW session_id!
    h1_flags = pflag::IN_MISSION;
    wait_until(4_000, "Mission 2 starts at mission_seq=2", || {
        tick_pair(true, h1_flags, &mut t_ms, &mut hb_h1, &mut hb_g);
        g.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Active && s.mission_seq == 2)
    });
    #[cfg(unix)]
    if let Some(ref mut proc) = c_host1 {
        // SAFETY: sending SIGTERM to our own child process for clean Goodbye.
        unsafe { libc::kill(proc.0.id() as libc::pid_t, libc::SIGTERM) };
    }
    wait_until(5_000, "GuestBot receives HostLeft after HostBot1 exits mid-Mission 2", || {
        tick_pair(false, 0, &mut t_ms, &mut hb_h1, &mut hb_g);
        g.read_story().is_some_and(|s| {
            s.host_id == 0
                && !s.host_connected()
                && s.story_phase() == StoryPhase::Idle
                && s.story_outcome() == StoryOutcome::HostLeft
                && s.last_outcome_mission_seq == 2
        })
    });
    drop(c_host1.take());

    let _c_host2 = spawn_client_role(port1, secret, "HostBot2", "primary", &ipc_host2);
    let h2 = open_ipc_wait(&ipc_host2, 5_000);
    wait_until(5_000, "HostBot2 takes Primary with fresh advanced session_id", || {
        tick_pair(false, 0, &mut t_ms, &mut hb_h1, &mut hb_g);
        h2.header().server_connected
            && g.read_story().is_some_and(|s| {
                s.host_connected()
                    && s.host_id == h2.header().local_player_id
                    && s.session_id != sess1
                    && s.story_phase() == StoryPhase::Idle
                    && s.story_outcome() == StoryOutcome::None
            })
    });
    let sess2 = g.read_story().unwrap().session_id;
    assert_ne!(sess2, sess1);

    // Real `coop-client inspect --once --json` check on GuestBot after handover.
    let inspect_out = Command::new(env!("CARGO_BIN_EXE_coop-client"))
        .args(["inspect", "--ipc", ipc_guest.to_str().unwrap(), "--once", "--json"])
        .output()
        .expect("inspect runs");
    assert!(inspect_out.status.success());
    let json = String::from_utf8_lossy(&inspect_out.stdout);
    assert!(json.contains(&format!("\"session_id\":{sess2}")), "{json}");
    assert!(json.contains("\"phase\":\"Idle\",\"phase_code\":0"), "{json}");
    assert!(!json.contains("cash") && !json.contains("balance") && !json.contains("reward"), "{json}");

    // Restarted server instance must generate a fresh, non-reused session_id (never constant 1).
    drop((_c_host2, c_guest, srv1));
    let port2 = free_port();
    let _srv2 = spawn_server(port2, secret);
    std::thread::sleep(Duration::from_millis(120));
    let ipc_restart = temp_ipc("story-bot-restart");
    let _c_restart = spawn_client_role(port2, secret, "RestartBot", "primary", &ipc_restart);
    let hr = open_ipc_wait(&ipc_restart, 5_000);
    wait_until(5_000, "restarted server assigns fresh non-reused story session_id", || {
        hr.header().server_connected && hr.read_story().is_some_and(|s| s.is_valid() && s.session_id != 0)
    });
    let sess_restarted = hr.read_story().unwrap().session_id;
    assert_ne!(sess_restarted, sess1, "restarted server must not reuse previous session_id");
    assert_ne!(sess_restarted, sess2, "restarted server must not reuse handover session_id");

    for p in [&ipc_host1, &ipc_guest, &ipc_host2, &ipc_restart] {
        let _ = std::fs::remove_file(p);
        let _ = std::fs::remove_file(coop_ipc::ipc_lock_path(p));
    }
}
