//! Explosions and the revive cross a real session: three `coop-bridge`
//! processes (a host and two guests, headless) and their shared files, with
//! this test playing the game sides (it writes `GameToBridge` as the DLL would).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use coop_ipc::{BridgeToGame, ExplosionSnapshot, GameToBridge, Ipc, SessionPhase, explosion_slot, revive_state};

fn temp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("coop-bridge-phase3");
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

fn open(path: &Path, ms: u64) -> Ipc {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        match Ipc::open_existing(path) {
            Ok(ipc) => return ipc,
            Err(e) if Instant::now() >= end => panic!("the bridge's file {}: {e}", path.display()),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn wait_for(path: &Path, what: &str, ms: u64, ok: impl Fn(&BridgeToGame) -> bool) -> BridgeToGame {
    let ipc = open(path, ms);
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        if let Some(b) = ipc.read_bridge().filter(|b| ok(b)) {
            return b;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("{what}: not within {ms} ms (last {:?})", ipc.read_bridge().map(|b| (b.session_phase, b.remote_count, b.explosion_seq)));
}

/// Plays a game side on `ipc` for `ms`: a live heartbeat, a valid local
/// player (`edit` sets the rest), the explosion ring holding `explosions`.
fn play(ipc: &Ipc, beat: &mut u64, explosions: &[ExplosionSnapshot], ms: u64, edit: impl Fn(&mut GameToBridge)) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        *beat += 1;
        let mut g = GameToBridge { game_heartbeat: *beat, local_valid: 1, ..GameToBridge::default() };
        g.local.time_ms = (*beat as u32).max(1);
        g.local.health_pct = 100;
        g.explosion_seq = explosions.len() as u32;
        for (k, e) in explosions.iter().enumerate() {
            g.explosions[explosion_slot(k as u32 + 1)] = *e;
        }
        edit(&mut g);
        ipc.write_game(&g);
        std::thread::sleep(Duration::from_millis(33));
    }
}

#[test]
fn explosions_reach_every_other_game_once_and_the_revive_is_seen() {
    let port = free_port().to_string();
    let (host_file, a_file, b_file) = (temp("host"), temp("a"), temp("b"));
    let _host = bridge(&[
        "host", "--bind", "127.0.0.1", "--port", &port, "--secret", "phase3-test", "--fake-pos", "1,2,3",
        "--ipc", host_file.to_str().unwrap(), "--duration", "40",
    ]);
    std::thread::sleep(Duration::from_millis(300));
    let target = format!("127.0.0.1:{port}");
    // Guest A reads its local player from the game side (this test), guest B stands still.
    let _a = bridge(&["join", &target, "--secret", "phase3-test", "--ipc", a_file.to_str().unwrap(), "--duration", "40", "--name", "GuestA"]);
    let _b = bridge(&[
        "join", &target, "--secret", "phase3-test", "--fake-pos", "4,5,6", "--ipc", b_file.to_str().unwrap(), "--duration", "40", "--name", "GuestB",
    ]);
    // A sends no state until its game plays: B sees the host only, A sees the host and B.
    let joined = |n: u8| move |b: &BridgeToGame| b.session_phase == SessionPhase::Joined as u32 && b.remote_count >= n;
    let a_id = wait_for(&a_file, "guest A is welcomed and sees both others", 15_000, joined(2)).local_player_id;
    let b_id = wait_for(&b_file, "guest B is welcomed", 15_000, joined(1)).local_player_id;

    // Guest A's game: its first reading only sets the start; then one grenade, and A is
    // being revived by the host at 40 %.
    let a_game = open(&a_file, 2000);
    let mut beat = 0;
    let grenade = ExplosionSnapshot { position: [10.0, -20.0, 30.5], exp_type: 2 };
    let revived = |g: &mut GameToBridge| {
        g.local.revive_state = revive_state::BEING_REVIVED;
        g.local.revive_progress = 40;
        g.local.set_reviver(Some(0));
    };
    play(&a_game, &mut beat, &[], 500, revived);
    play(&a_game, &mut beat, &[grenade], 1500, revived);
    // The host's game shows it (from A), and the host relays it to B: once each.
    let host = wait_for(&host_file, "the host's game is given A's explosion", 5000, |b| b.explosion_seq >= 1);
    let b_side = wait_for(&b_file, "the host relays A's explosion to B", 5000, |b| b.explosion_seq >= 1);
    for (who, seen) in [("host", host), ("B", b_side)] {
        assert_eq!(seen.explosions[explosion_slot(1)], grenade, "{who}");
        assert_eq!(seen.explosion_from[explosion_slot(1)], a_id, "{who}: from A");
    }
    // Every repeat has arrived by now: still one explosion each, and none back to A.
    play(&a_game, &mut beat, &[grenade], 1200, revived);
    assert_eq!(open(&host_file, 500).read_bridge().unwrap().explosion_seq, 1, "the host's game shows it once");
    assert_eq!(open(&b_file, 500).read_bridge().unwrap().explosion_seq, 1, "B's game shows it once");
    assert_eq!(open(&a_file, 500).read_bridge().unwrap().explosion_seq, 0, "never echoed to the game it came from");

    // A's revive is in the host's file: being revived by the host, 40 %.
    let host = wait_for(&host_file, "the host's game sees A being revived", 5000, |b| {
        b.remotes.iter().any(|r| r.active != 0 && r.player_id == a_id && r.state.revive_state == revive_state::BEING_REVIVED)
    });
    let slot = host.remotes.iter().find(|r| r.active != 0 && r.player_id == a_id).unwrap();
    assert_eq!((slot.state.revive_progress, slot.state.reviver()), (40, Some(0)));
    assert_eq!(coop_ipc::revive_text(&slot.state, false).as_deref(), Some("Partner being revived... 40%"));

    // The host's own explosion reaches both guests.
    let host_game = open(&host_file, 500);
    let mut hbeat = 0;
    let rocket = ExplosionSnapshot { position: [-5.0, 6.0, 7.0], exp_type: 4 };
    play(&host_game, &mut hbeat, &[], 400, |_| {});
    play(&host_game, &mut hbeat, &[rocket], 1200, |_| {});
    for (who, file) in [("A", &a_file), ("B", &b_file)] {
        let seen = wait_for(file, "a guest's game is given the host's explosion", 5000, |b| b.explosion_seq >= 2 || (who == "A" && b.explosion_seq >= 1));
        let n = seen.explosion_seq;
        assert_eq!(seen.explosions[explosion_slot(n)], rocket, "{who}");
        assert_eq!(seen.explosion_from[explosion_slot(n)], 0, "{who}: from the host");
    }
    assert_ne!(a_id, b_id);
    for f in [host_file, a_file, b_file] {
        let _ = std::fs::remove_file(f);
    }
}
