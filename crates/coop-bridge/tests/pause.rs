//! A paused game stays in the session: two `coop-bridge` processes (host and
//! join, headless), with this test playing the joined game side as the DLL
//! does: samples, then a pause (its worker's 500 ms heartbeat with the frozen,
//! `PAUSED` player, longer than any timeout), then the game gone.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use coop_ipc::{BridgeToGame, GameToBridge, Ipc, SessionPhase};
use coop_proto::pose;

fn temp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("coop-bridge-pause");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join(format!("{name}-{}", std::process::id()));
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

fn open(path: &Path) -> Ipc {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match Ipc::open_existing(path) {
            Ok(ipc) => return ipc,
            Err(e) if Instant::now() >= end => panic!("{}: {e}", path.display()),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn the_guest(b: &BridgeToGame) -> Option<coop_ipc::RemoteSlot> {
    b.remotes.iter().take(usize::from(b.remote_count)).find(|r| r.active != 0 && r.player_id != 0).copied()
}

/// The host's status file: its `lost_events` counter.
fn lost_events(status: &Path) -> u64 {
    let text = std::fs::read_to_string(status).unwrap_or_default();
    let key = r#""lost_events":"#;
    let at = text.find(key).expect("lost_events in the status file") + key.len();
    text[at..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().expect("a number")
}

#[test]
fn a_paused_player_is_kept_and_a_gone_game_is_dropped() {
    let port = free_port().to_string();
    let (host_file, join_file, status) = (temp("host.bin"), temp("join.bin"), temp("host-status.json"));
    let _host = bridge(&[
        "host", "--bind", "127.0.0.1", "--port", &port, "--secret", "pause", "--fake-pos", "0,0,0", "--ipc", host_file.to_str().unwrap(),
        "--status-json", status.to_str().unwrap(), "--duration", "60",
    ]);
    std::thread::sleep(Duration::from_millis(300));
    let target = format!("127.0.0.1:{port}");
    let _join = bridge(&["join", &target, "--secret", "pause", "--ipc", join_file.to_str().unwrap(), "--duration", "60"]);
    let game = open(&join_file);
    let host = open(&host_file);
    let started = Instant::now();
    let clock = || started.elapsed().as_millis() as u32 + 1000;
    let mut beat = 0u64;
    let mut write = |g: &mut GameToBridge| {
        beat += 1;
        g.game_heartbeat = beat;
        game.write_game(g);
    };
    let mut g = GameToBridge { local_valid: 1, world_valid: 0, ..GameToBridge::default() };
    g.local.position = [10.0, 0.0, 0.0];
    g.local.velocity = [3.0, 0.0, 0.0];
    g.local.health_pct = 100;

    // Playing: 30 Hz samples until the host shows the guest.
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        g.local.time_ms = clock();
        write(&mut g);
        if host.read_bridge().and_then(|b| the_guest(&b)).is_some() {
            break;
        }
        assert!(Instant::now() < end, "the host never showed the guest");
        std::thread::sleep(Duration::from_millis(33));
    }
    assert!(open(&join_file).read_bridge().is_some_and(|b| b.session_phase == SessionPhase::Joined as u32));

    // Paused for 10 s (beyond the 8 s a silent peer is kept): the worker's heartbeat every
    // 500 ms, the player frozen and marked, their clock moving on.
    let paused_until = Instant::now() + Duration::from_secs(10);
    let mut seen_paused = false;
    while Instant::now() < paused_until {
        g.local.velocity = [0.0; 3];
        g.local.pose_flags = pose::PAUSED;
        g.local.time_ms = clock();
        write(&mut g);
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(50));
            let shown = host.read_bridge().and_then(|b| the_guest(&b));
            assert!(shown.is_some(), "the paused guest stays on the host ({:?} into the pause)", 10.0 - paused_until.saturating_duration_since(Instant::now()).as_secs_f32());
            seen_paused |= shown.is_some_and(|s| s.state.pose_flags & pose::PAUSED != 0);
        }
    }
    assert!(seen_paused, "the host's game is told the guest is paused");
    assert_eq!(lost_events(&status), 0, "never lost");

    // The game is gone (its heartbeat stops): the host stops showing the guest.
    let end = Instant::now() + Duration::from_secs(12);
    while host.read_bridge().and_then(|b| the_guest(&b)).is_some() {
        assert!(Instant::now() < end, "a gone game is dropped");
        std::thread::sleep(Duration::from_millis(100));
    }
    for f in [host_file, join_file, status] {
        let _ = std::fs::remove_file(f);
    }
}
