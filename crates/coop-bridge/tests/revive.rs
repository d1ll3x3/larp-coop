//! A revive crosses a real session both ways: two `coop-bridge` processes
//! (host and join, headless) and their shared files, with this test playing
//! each game side (it writes `GameToBridge` as the DLL would).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use coop_ipc::{GameToBridge, Ipc, SessionPhase};

fn temp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("coop-bridge-revive");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join(format!("{name}-{}.bin", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0").and_then(|s| s.local_addr()).map(|a| a.port()).expect("a free port")
}

struct Bridge(Child);

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn bridge(args: &[&str]) -> Bridge {
    Bridge(Command::new(env!("CARGO_BIN_EXE_coop-bridge")).args(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("coop-bridge starts"))
}

/// Plays a game side on `ipc` for `ms`: a live heartbeat, a valid local
/// player, and the revive counter `seq` aimed at `target`.
fn play(ipc: &Ipc, beat: &mut u64, seq: u32, target: u8, ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        *beat += 1;
        let mut g = GameToBridge { game_heartbeat: *beat, local_valid: 1, revive_target_seq: seq, revive_target_player: target, ..GameToBridge::default() };
        g.local.time_ms = (*beat as u32).max(1);
        g.local.health_pct = 100;
        ipc.write_game(&g);
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn wait_for(path: &Path, what: &str, ms: u64, ok: impl Fn(&coop_ipc::BridgeToGame) -> bool) {
    let end = Instant::now() + Duration::from_millis(ms);
    // The bridge makes its file a moment after it starts.
    let ipc = loop {
        match Ipc::open_existing(path) {
            Ok(ipc) => break ipc,
            Err(e) if Instant::now() >= end => panic!("{what}: the bridge's file: {e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    while Instant::now() < end {
        if ipc.read_bridge().is_some_and(|b| ok(&b)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("{what}: not within {ms} ms (last {:?})", ipc.read_bridge().map(|b| (b.session_phase, b.remote_count, b.revive_received_seq)));
}

#[test]
fn a_revive_reaches_the_downed_player_once_both_ways() {
    let port = free_port().to_string();
    let (host_file, join_file) = (temp("host"), temp("join"));
    let _host = bridge(&[
        "host", "--bind", "127.0.0.1", "--port", &port, "--secret", "revive-test", "--fake-pos", "1,2,3",
        "--ipc", host_file.to_str().unwrap(), "--duration", "30",
    ]);
    std::thread::sleep(Duration::from_millis(300));
    let target = format!("127.0.0.1:{port}");
    let _join = bridge(&[
        "join", &target, "--secret", "revive-test", "--fake-pos", "4,5,6", "--ipc", join_file.to_str().unwrap(), "--duration", "30",
    ]);
    wait_for(&join_file, "the join is welcomed", 10_000, |b| b.session_phase == SessionPhase::Joined as u32 && b.remote_count >= 1);
    wait_for(&host_file, "the host lists the join", 10_000, |b| b.remote_count >= 1);
    let join_id = Ipc::open_existing(&join_file).unwrap().read_bridge().unwrap().local_player_id;
    assert_ne!(join_id, 0);

    // The joined game revives the host (player 0): the first counter only sets the start.
    let join_game = Ipc::open_existing(&join_file).unwrap();
    let mut beat = 0;
    play(&join_game, &mut beat, 5, 0, 400);
    play(&join_game, &mut beat, 6, 0, 1500);
    wait_for(&host_file, "the host's game is told it was revived", 5000, |b| b.revive_received_seq == 1);
    // Sent three times: counted once.
    play(&join_game, &mut beat, 6, 0, 1000);
    assert_eq!(Ipc::open_existing(&host_file).unwrap().read_bridge().unwrap().revive_received_seq, 1, "repeats are not new revives");

    // The host's game revives the joined player.
    let host_game = Ipc::open_existing(&host_file).unwrap();
    let mut beat = 0;
    play(&host_game, &mut beat, 0, join_id, 400);
    play(&host_game, &mut beat, 1, join_id, 1500);
    wait_for(&join_file, "the joined game is told it was revived", 5000, |b| b.revive_received_seq == 1);
    let _ = std::fs::remove_file(host_file);
    let _ = std::fs::remove_file(join_file);
}
