//! The open world crosses a real session: street traffic, the party's
//! wanted level, and the sky (wind, rain, the host's clock moved on), with
//! `coop-bridge` processes (a host and guests, headless) and this test
//! playing every game side (it writes `GameToBridge` as the DLL would).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use coop_ipc::{BridgeToGame, GameToBridge, Ipc, SessionPhase, TrafficSnapshot, WorldSnapshot, flags, traffic_flag, vehicle_kind};

fn temp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("coop-bridge-phase45");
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

/// A game side: one write of a live heartbeat and a valid local player at
/// `at` with `wanted`, its world and its traffic list.
struct Game {
    ipc: Ipc,
    beat: u64,
}

impl Game {
    fn write(&mut self, at: [f32; 3], wanted: u8, world: WorldSnapshot, traffic: &[TrafficSnapshot], traffic_seq: u32) {
        self.beat += 1;
        let mut g = GameToBridge { game_heartbeat: self.beat, local_valid: 1, world_valid: u8::from(world.valid != 0), world, ..GameToBridge::default() };
        g.local.time_ms = (self.beat as u32).max(1);
        g.local.health_pct = 100;
        g.local.position = at;
        g.local.wanted_level = wanted;
        g.traffic_seq = traffic_seq;
        g.traffic_count = traffic.len() as u8;
        for (d, t) in g.traffic.iter_mut().zip(traffic) {
            *d = *t;
        }
        self.ipc.write_game(&g);
    }
}

/// One game side and what it writes: (game, place, wanted, world, traffic, traffic counter).
type Playing<'a> = (&'a mut Game, [f32; 3], u8, WorldSnapshot, &'a [TrafficSnapshot], u32);

/// Keeps every game writing while waiting until `ok` holds on `path`.
fn until(games: &mut [Playing], path: &Path, what: &str, ms: u64, ok: impl Fn(&BridgeToGame) -> bool) -> BridgeToGame {
    let ipc = open(path, ms);
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        for (g, at, wanted, world, traffic, seq) in games.iter_mut() {
            g.write(*at, *wanted, *world, traffic, *seq);
        }
        if let Some(b) = ipc.read_bridge().filter(|b| ok(b)) {
            return b;
        }
        std::thread::sleep(Duration::from_millis(33));
    }
    panic!("{what}: not within {ms} ms (last {:?})", ipc.read_bridge().map(|b| (b.session_phase, b.remote_count, b.party_wanted, b.traffic_count)));
}

fn car(id: u16, x: f32) -> TrafficSnapshot {
    TrafficSnapshot {
        model: 0xc0ffee,
        position: [x, 5.0, 1.0],
        rotation: [0.0, 0.0, 1.5],
        velocity: [8.0, 0.0, 0.0],
        id,
        kind: vehicle_kind::GROUND,
        flags: traffic_flag::OCCUPIED,
    }
}

#[test]
fn traffic_wanted_and_sky_reach_the_guests() {
    let port = free_port().to_string();
    let (host_file, guest_file, off_file) = (temp("host"), temp("guest"), temp("off"));
    // The host and guest read their players from the game sides (this test).
    let _host = bridge(&["host", "--bind", "127.0.0.1", "--port", &port, "--secret", "p45", "--ipc", host_file.to_str().unwrap(), "--duration", "40"]);
    std::thread::sleep(Duration::from_millis(300));
    let target = format!("127.0.0.1:{port}");
    let _guest = bridge(&["join", &target, "--secret", "p45", "--ipc", guest_file.to_str().unwrap(), "--duration", "40", "--name", "Guest"]);
    // A guest that turned the street traffic off.
    let _off = bridge(&[
        "join", &target, "--secret", "p45", "--fake-pos", "9,9,9", "--ipc", off_file.to_str().unwrap(), "--duration", "40", "--name", "NoTraffic",
        "--no-world-traffic",
    ]);
    let mut host = Game { ipc: open(&host_file, 5000), beat: 0 };
    let mut guest = Game { ipc: open(&guest_file, 5000), beat: 0 };
    let sky = WorldSnapshot {
        hour: 14,
        minute: 20,
        second: 0,
        valid: 1,
        weather: 0xabcd,
        weather_next: 0xabcd,
        weather_mix: 0.0,
        wind_speed: 7.5,
        wind_dir: 1.25,
        rain_level: 0.4,
        snow_level: 0.0,
    };
    let none = WorldSnapshot::default();
    let traffic = [car(11, 10.0), car(12, 20.0), car(13, 30.0)];
    let (h_at, g_at) = ([0.0, 0.0, 0.0], [40.0, 0.0, 0.0]);

    // Everyone joins and the guest is given the host's traffic, sky and switch.
    let joined = |b: &BridgeToGame| b.session_phase == SessionPhase::Joined as u32 && b.remote_count >= 1;
    let b = until(&mut [(&mut host, h_at, 0, sky, &traffic, 1), (&mut guest, g_at, 0, none, &[], 0)], &guest_file, "the guest gets the host's traffic", 15_000, |b| {
        // The flag waits for the host's World (its own switch) as well.
        joined(b) && b.traffic_count == 3 && b.flags & flags::WORLD_TRAFFIC != 0
    });
    let ids: Vec<u16> = b.traffic[..3].iter().map(|t| t.id).collect();
    assert_eq!(ids, vec![11, 12, 13]);
    assert_eq!(b.traffic[1], traffic[1], "a traffic vehicle crossed the wire and both files intact");
    // The sky: wind, its direction and the rain; the clock moved on from 14:20:00.
    let b = until(&mut [(&mut host, h_at, 0, sky, &traffic, 1), (&mut guest, g_at, 0, none, &[], 0)], &guest_file, "the guest gets the host's sky", 5000, |b| {
        b.world_target.valid != 0 && b.world_target.wind_speed == 7.5
    });
    assert_eq!((b.world_target.wind_dir, b.world_target.rain_level), (1.25, 0.4));
    assert_eq!((b.world_target.hour, b.world_target.minute), (14, 20));

    // A guest with the switch off: no traffic, the flag off, and still the sky.
    let off = until(&mut [(&mut host, h_at, 0, sky, &traffic, 2), (&mut guest, g_at, 0, none, &[], 0)], &off_file, "the guest without traffic is joined", 10_000, |b| {
        joined(b) && b.world_target.valid != 0
    });
    assert_eq!((off.traffic_count, off.flags & flags::WORLD_TRAFFIC), (0, 0));

    // The guest's chase (3 stars, 40 m from the host): the party is wanted, both ways.
    let h = until(&mut [(&mut host, h_at, 0, sky, &traffic, 2), (&mut guest, g_at, 3, none, &[], 0)], &host_file, "the host reckons the party wanted", 5000, |b| b.party_wanted == 3);
    assert_eq!(h.party_wanted, 3);
    until(&mut [(&mut host, h_at, 3, sky, &traffic, 2), (&mut guest, g_at, 3, none, &[], 0)], &guest_file, "the guest is told the party's level", 5000, |b| b.party_wanted == 3);
    // Everybody lost the police: cleared after the grace, everywhere.
    let start = Instant::now();
    until(&mut [(&mut host, h_at, 0, sky, &traffic, 2), (&mut guest, g_at, 0, none, &[], 0)], &guest_file, "the party clears", 8000, |b| b.party_wanted == 0);
    assert!(start.elapsed() >= Duration::from_millis(1400), "not before the grace ({:?})", start.elapsed());

    // The host's traffic list emptied (nothing near): the guest's empties too.
    until(&mut [(&mut host, h_at, 0, sky, &[], 3), (&mut guest, g_at, 0, none, &[], 0)], &guest_file, "an empty list empties the guest's", 5000, |b| b.traffic_count == 0);
    for f in [host_file, guest_file, off_file] {
        let _ = std::fs::remove_file(f);
    }
}
