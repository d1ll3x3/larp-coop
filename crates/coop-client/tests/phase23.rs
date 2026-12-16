//! End-to-end Phase 2 + 3 test: 2 real `coop-client` processes <-> 1 real
//! `coop-server`, with this test playing both games' DLLs over `coop-ipc` v21.
//!
//! Verifies, in order:
//! 1. Vehicle registration: a driven vehicle gets one canonical `net_id`,
//!    the owner binds it by its tag, the peer sees it and its 30 Hz states.
//! 2. Zero duplication: the peer registering the same model right there is
//!    handed the existing `net_id` (never a second vehicle).
//! 3. Driver handoff: the peer takes the wheel and asks for control ->
//!    `VehicleOwnerChanged` reaches both; the new owner's states flow back.
//! 4. `Impact` routing: a melee hit in reach reaches the target's game with
//!    the attacker filled in; one out of reach never does. Explosions are
//!    relayed for the other games to show with zero damage.
//! 5. Revive: a dead player goes `Downed`; a teammate kneeling beside them
//!    brings them back (`Reviving` -> `Alive`).
//! 6. Shared wanted level: one player's crime raises the party; it clears
//!    only when everyone cleared.
//! 7. Despawn by the owner reaches the peer.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use coop_ipc::{ClientState, EventKind, Ipc, IpcEvent, LocalSnapshot, OwnedVehicle};
use coop_proto::{DRIVER_SEAT, ImpactKind, ReviveKind, VehicleKind, pflag, vflag};

const MODEL: u64 = 0x00ca_fe00_1234_5678;
const TAG: u32 = 4242;

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn temp_ipc(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("coop-v21-phase23");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}-{}.ipc", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0").and_then(|s| s.local_addr()).map(|a| a.port()).expect("free port")
}

fn server_bin() -> PathBuf {
    let client = PathBuf::from(env!("CARGO_BIN_EXE_coop-client"));
    client.parent().unwrap().join(if cfg!(windows) { "coop-server.exe" } else { "coop-server" })
}

fn spawn_client(port: u16, name: &str, ipc: &Path) -> Proc {
    Proc(
        Command::new(env!("CARGO_BIN_EXE_coop-client"))
            .args(["--server", &format!("127.0.0.1:{port}"), "--secret", "p23", "--name", name, "--ipc", ipc.to_str().unwrap(), "--duration", "70"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("coop-client starts"),
    )
}

/// One pretend game: its DLL side of the shared file.
struct Game {
    ipc: Ipc,
    loc: LocalSnapshot,
    hb: u64,
    events: Vec<IpcEvent>,
}

impl Game {
    fn open(path: &Path) -> Game {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(ipc) = Ipc::open_existing(path) {
                let loc = LocalSnapshot { valid: 1, health: 200, max_health: 200, ..LocalSnapshot::default() };
                return Game { ipc, loc, hb: 0, events: Vec::new() };
            }
            assert!(Instant::now() < end, "IPC {} did not appear", path.display());
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn tick(&mut self) {
        self.hb += 1;
        self.loc.time_ms += 25;
        for o in self.loc.owned.iter_mut().filter(|o| o.active != 0) {
            o.time_ms = self.loc.time_ms;
        }
        self.ipc.write_local(&self.loc);
        self.ipc.header_raw().game_heartbeat.store(self.hb, Ordering::Release);
        // SAFETY: this test is the only consumer of `client_to_game`.
        while let Some(ev) = unsafe { self.ipc.client_to_game().pop() } {
            self.events.push(ev);
        }
    }

    fn push(&self, ev: IpcEvent) {
        // SAFETY: this test is the only producer of `game_to_client`.
        assert!(unsafe { self.ipc.game_to_client().push(ev) });
    }

    fn client(&self) -> ClientState {
        for _ in 0..8 {
            if let Some(c) = self.ipc.read_client() {
                return c;
            }
            std::thread::yield_now();
        }
        self.ipc.read_client().expect("client state")
    }

    fn saw(&self, kind: EventKind, f: impl Fn(&IpcEvent) -> bool) -> bool {
        self.events.iter().any(|e| e.event_kind() == kind && f(e))
    }
}

fn wait(games: &mut [&mut Game], ms: u64, what: &str, mut cond: impl FnMut(&mut [&mut Game]) -> bool) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        for g in games.iter_mut() {
            g.tick();
        }
        if cond(games) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("{what}: timed out after {ms} ms");
}

#[test]
fn vehicles_ownership_impacts_revive_and_wanted_end_to_end() {
    let port = free_port();
    let bin = server_bin();
    assert!(bin.is_file(), "expected coop-server next to coop-client at {}", bin.display());
    let _srv = Proc(
        Command::new(bin)
            .args(["--bind", &format!("127.0.0.1:{port}"), "--secret", "p23", "--duration", "75"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("coop-server starts"),
    );
    std::thread::sleep(Duration::from_millis(200));
    let (p1, p2) = (temp_ipc("a"), temp_ipc("b"));
    let _c1 = spawn_client(port, "Alpha", &p1);
    let mut a = Game::open(&p1);
    wait(&mut [&mut a], 5_000, "Alpha connects", |g| g[0].ipc.header().server_connected && g[0].ipc.header().local_player_id == 1);
    let _c2 = spawn_client(port, "Bravo", &p2);
    let mut b = Game::open(&p2);
    a.loc.pos = [100.0, 0.0, 10.0];
    b.loc.pos = [103.0, 0.0, 10.0];
    wait(&mut [&mut a, &mut b], 5_000, "both connected and seeing each other", |g| {
        g[1].ipc.header().local_player_id == 2 && g.iter().all(|x| x.client().remotes.iter().any(|r| r.active != 0 && r.age_ms < u32::MAX))
    });

    // 1. Alpha drives an unregistered vehicle: register it.
    a.loc.flags = pflag::IN_VEHICLE;
    a.loc.seat = DRIVER_SEAT;
    a.push(IpcEvent::vehicle_register(TAG, MODEL, VehicleKind::Ground as u8, [100.0, 0.0, 10.0], 1.0));
    let mut net_id = 0;
    wait(&mut [&mut a, &mut b], 5_000, "VehicleSpawned reaches the owner (by tag) and the peer", |g| {
        if let Some(e) = g[0].events.iter().find(|e| e.event_kind() == EventKind::VehicleSpawned && e.u32_b == TAG && e.player_id == 1) {
            net_id = e.u32_a;
        }
        net_id != 0 && g[1].saw(EventKind::VehicleSpawned, |e| e.u32_a == net_id && e.player_id == 1 && e.u64_a == MODEL)
    });
    a.loc.vehicle_net_id = net_id;
    a.loc.owned[0] = OwnedVehicle {
        net_id,
        active: 1,
        kind: VehicleKind::Ground as u8,
        flags: vflag::ENGINE_ON | vflag::ON_WHEELS,
        pos: [100.0, 0.0, 10.0],
        vel: [12.0, 0.0, 0.0],
        rot: [0.0, 0.0, 1.0],
        ..OwnedVehicle::default()
    };
    wait(&mut [&mut a, &mut b], 5_000, "the peer interpolates the owner's vehicle states", |g| {
        g[0].loc.owned[0].pos[0] += 0.3;
        g[0].loc.pos = g[0].loc.owned[0].pos;
        g[1].client().vehicles.iter().any(|v| v.active != 0 && v.net_id == net_id && v.owner_id == 1 && v.age_ms < 1_000 && v.pos[0] > 101.0 && v.vel[0] > 5.0)
    });

    // 2. Bravo (its game failed to bind) registers the same model right there: same net id.
    let bx = a.loc.owned[0].pos;
    b.loc.pos = [bx[0] + 1.0, bx[1], bx[2]];
    b.push(IpcEvent::vehicle_register(77, MODEL, VehicleKind::Ground as u8, b.loc.pos, 1.0));
    wait(&mut [&mut a, &mut b], 5_000, "a duplicate register is handed the existing net id", |g| {
        g[1].saw(EventKind::VehicleSpawned, |e| e.u32_b == 77 && e.u32_a == net_id)
    });
    assert_eq!(b.client().party.vehicle_count, 1, "never a second vehicle");
    assert_eq!(a.client().party.vehicle_count, 1);
    assert!(!b.saw(EventKind::VehicleOwnerChanged, |e| e.u32_a == net_id && e.player_id == 2), "the owner drives it: no handoff");

    // 3. Alpha gets out; Bravo takes the wheel and asks for control.
    a.loc.flags = 0;
    a.loc.vehicle_net_id = 0;
    b.loc.flags = pflag::IN_VEHICLE;
    b.loc.vehicle_net_id = net_id;
    b.loc.seat = DRIVER_SEAT;
    let mut asked = Instant::now() - Duration::from_secs(1);
    wait(&mut [&mut a, &mut b], 6_000, "VehicleOwnerChanged reaches both games", |g| {
        if asked.elapsed() >= Duration::from_millis(500) {
            asked = Instant::now();
            g[1].push(IpcEvent::vehicle_request_control(net_id, DRIVER_SEAT));
        }
        g.iter().all(|x| x.saw(EventKind::VehicleOwnerChanged, |e| e.u32_a == net_id && e.player_id == 2))
    });
    a.loc.owned[0] = OwnedVehicle::default();
    b.loc.owned[0] = OwnedVehicle { net_id, active: 1, flags: vflag::ON_WHEELS, pos: [bx[0], 5.0, bx[2]], ..OwnedVehicle::default() };
    wait(&mut [&mut a, &mut b], 5_000, "the new owner's states reach the old owner", |g| {
        g[1].loc.owned[0].pos[1] += 0.2;
        g[0].client().vehicles.iter().any(|v| v.active != 0 && v.net_id == net_id && v.owner_id == 2 && v.age_ms < 1_000 && v.pos[1] > 6.0)
    });
    assert!(a.client().party.vehicle_count == 1 && b.client().party.vehicle_count == 1, "handoff without duplication");

    // 4. Impacts: Bravo's melee hit in reach reaches Alpha; one out of reach never does.
    b.loc.flags = 0;
    b.loc.vehicle_net_id = 0;
    b.loc.pos = [a.loc.pos[0] + 2.0, a.loc.pos[1], a.loc.pos[2]];
    for g in [&mut a, &mut b] {
        g.tick();
    }
    std::thread::sleep(Duration::from_millis(150));
    b.push(IpcEvent::impact(1, 0, ImpactKind::Melee as u8, 25, 0, 21030, a.loc.pos));
    wait(&mut [&mut a, &mut b], 5_000, "the impact reaches its target with the attacker filled in", |g| {
        g[0].saw(EventKind::Impact, |e| e.player_id == 1 && e.role == 2 && e.u32_a == 25 && e.bone() == 21030 && e.flags == ImpactKind::Melee as u8)
    });
    b.loc.pos = [a.loc.pos[0] + 60.0, a.loc.pos[1], a.loc.pos[2]];
    let far_end = Instant::now() + Duration::from_millis(400);
    while Instant::now() < far_end {
        a.tick();
        b.tick();
        std::thread::sleep(Duration::from_millis(25));
    }
    b.push(IpcEvent::impact(1, 0, ImpactKind::Melee as u8, 99, 0, -1, a.loc.pos));
    let end = Instant::now() + Duration::from_millis(1_500);
    while Instant::now() < end {
        a.tick();
        b.tick();
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!a.saw(EventKind::Impact, |e| e.u32_a == 99), "a melee hit from 60 m is dropped by the server");
    // An explosion Bravo caused is relayed for Alpha's game to show (zero damage).
    b.push(IpcEvent::explosion(0, 7, [b.loc.pos[0], b.loc.pos[1], b.loc.pos[2]]));
    wait(&mut [&mut a, &mut b], 5_000, "the explosion reaches the other game", |g| {
        g[0].saw(EventKind::Explosion, |e| e.player_id == 2 && e.exp_type() == 7)
    });

    // 5. Revive: Alpha dies; Bravo kneels at 3.2 m (<= 3.5 m), survives ragdoll drift to 4.1 m
    //    (<= 4.5 m sticky keep range) and a brief crouch-flag flicker (< 650 ms grace), with 2% steps.
    let pre_revive_events = a.events.len();
    a.loc.flags = pflag::DEAD;
    wait(&mut [&mut a, &mut b], 5_000, "Alpha is Downed on both sides", |g| {
        g[0].client().party.local_revive == ReviveKind::Downed as u8 && g[1].client().remotes.iter().any(|r| r.player_id == 1 && r.revive == ReviveKind::Downed as u8)
    });
    b.loc.pos = [a.loc.pos[0] + 3.2, a.loc.pos[1], a.loc.pos[2]];
    b.loc.flags = pflag::CROUCH;
    wait(&mut [&mut a, &mut b], 5_000, "Bravo is fast-reviving Alpha with frame-1 HUD progress", |g| {
        g[1].client().remotes.iter().any(|r| r.player_id == 1 && r.revive == ReviveKind::Reviving as u8 && r.reviver == 2 && r.revive_pct >= 1)
            && g[1].ipc.header().revive_pct >= 1
    });
    // Ragdoll drifts out to 4.1 m (> 3.5 m start range, <= 4.5 m sticky keep range) + 200 ms crouch flicker.
    let events_after_start = a.events.len();
    a.loc.pos[0] -= 0.9;
    b.loc.flags = 0;
    let flicker_end = Instant::now() + Duration::from_millis(200);
    while Instant::now() < flicker_end {
        a.tick();
        b.tick();
        std::thread::sleep(Duration::from_millis(25));
    }
    b.loc.flags = pflag::CROUCH;
    assert!(
        !a.events[events_after_start..].iter().any(|e| e.event_kind() == EventKind::ReviveState && e.player_id == 1 && e.flags == ReviveKind::Downed as u8),
        "crouch-grace and sticky hysteresis must prevent dropping back to Downed"
    );
    wait(&mut [&mut a, &mut b], 10_000, "Alpha is revived", |g| {
        g[0].saw(EventKind::ReviveState, |e| e.player_id == 1 && e.flags == ReviveKind::Alive as u8 && e.u32_a == 100)
            && g[0].client().party.local_revive == ReviveKind::Alive as u8
    });
    let reviving_steps = a.events[pre_revive_events..]
        .iter()
        .filter(|e| e.event_kind() == EventKind::ReviveState && e.player_id == 1 && e.flags == ReviveKind::Reviving as u8)
        .count();
    assert!(reviving_steps >= 25, "expected smooth ~2% live progress updates, got {reviving_steps}");
    a.loc.flags = 0;
    b.loc.flags = 0;

    // 6. Shared wanted level: both games apply the party epoch they hear.
    let ack = |g: &mut Game| {
        let p = g.client().party;
        if p.wanted_epoch != 0 && p.wanted_epoch != g.loc.wanted_epoch {
            // A raise brings the local level up to the party's; a clear clears it.
            g.loc.wanted_level = if p.party_wanted == 0 { 0 } else { g.loc.wanted_level.max(p.party_wanted) };
            g.loc.wanted_epoch = p.wanted_epoch;
        }
    };
    wait(&mut [&mut a, &mut b], 5_000, "both games applied the initial party epoch", |g| {
        for x in g.iter_mut() {
            ack(x);
        }
        g.iter().all(|x| x.loc.wanted_epoch != 0)
    });
    a.loc.wanted_level = 3;
    wait(&mut [&mut a, &mut b], 5_000, "Alpha's crime raises the whole party", |g| {
        for x in g.iter_mut() {
            ack(x);
        }
        g.iter().all(|x| x.ipc.header().party_wanted == 3 && x.loc.wanted_level == 3)
            && g[0].loc.wanted_epoch == g[1].loc.wanted_epoch
            && g[1].saw(EventKind::WantedLevel, |e| e.flags == 3)
    });
    a.loc.wanted_level = 0;
    let end = Instant::now() + Duration::from_millis(1_000);
    while Instant::now() < end {
        a.tick();
        b.tick();
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(a.client().party.party_wanted, 3, "Bravo is still wanted: the party stays wanted");
    b.loc.wanted_level = 0;
    wait(&mut [&mut a, &mut b], 5_000, "the party clears once everyone cleared", |g| g.iter().all(|x| x.ipc.header().party_wanted == 0));

    // 7. The owner despawns the vehicle.
    b.loc.owned[0] = OwnedVehicle::default();
    b.push(IpcEvent::vehicle_despawn(net_id));
    wait(&mut [&mut a, &mut b], 5_000, "the despawn reaches the other game", |g| {
        g[0].saw(EventKind::VehicleDespawn, |e| e.u32_a == net_id) && g.iter().all(|x| x.ipc.header().vehicle_count == 0)
    });

    // `inspect --json` shows the current IPC Phase 2/3/4/Story fields.
    let out = Command::new(env!("CARGO_BIN_EXE_coop-client")).args(["inspect", "--ipc", p1.to_str().unwrap(), "--once", "--json"]).output().expect("inspect runs");
    let json = String::from_utf8_lossy(&out.stdout);
    let expected_ver = format!("\"version\":{}", coop_ipc::VERSION);
    assert!(json.contains(&expected_ver) && json.contains("\"party\":{") && json.contains("\"vehicles\":[") && json.contains("\"story\":{"), "{json}");

    let _ = std::fs::remove_file(p1);
    let _ = std::fs::remove_file(p2);
}

#[test]
fn stand_beside_auto_revive_and_sticky_hysteresis_end_to_end() {
    let port = free_port();
    let bin = server_bin();
    assert!(bin.is_file(), "expected coop-server next to coop-client at {}", bin.display());
    let _srv = Proc(
        Command::new(bin)
            .args(["--bind", &format!("127.0.0.1:{port}"), "--secret", "p23", "--duration", "45"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("coop-server starts"),
    );
    std::thread::sleep(Duration::from_millis(200));
    let (p1, p2) = (temp_ipc("rev-a"), temp_ipc("rev-b"));
    let _c1 = spawn_client(port, "Alpha", &p1);
    let mut a = Game::open(&p1);
    wait(&mut [&mut a], 5_000, "Alpha connects", |g| g[0].ipc.header().server_connected && g[0].ipc.header().local_player_id == 1);
    let _c2 = spawn_client(port, "Bravo", &p2);
    let mut b = Game::open(&p2);
    a.loc.pos = [70.0, 0.0, 10.0];
    b.loc.pos = [50.0, 0.0, 10.0];
    wait(&mut [&mut a, &mut b], 5_000, "both connected and seeing each other", |g| {
        g[1].ipc.header().local_player_id == 2 && g.iter().all(|x| x.client().remotes.iter().any(|r| r.active != 0 && r.age_ms < u32::MAX))
    });

    // Bravo goes down; Alpha runs up to 2.3 m (<= 2.6 m) and stands still WITHOUT crouching.
    b.loc.flags = pflag::DEAD;
    wait(&mut [&mut a, &mut b], 5_000, "Bravo is Downed on both sides", |g| {
        g[1].client().party.local_revive == ReviveKind::Downed as u8
            && g[0].client().remotes.iter().any(|r| r.player_id == 2 && r.revive == ReviveKind::Downed as u8)
    });
    a.loc.pos = [52.3, 0.0, 10.0];
    a.loc.flags = 0;
    wait(&mut [&mut a, &mut b], 5_000, "standing still beside Bravo auto-starts Reviving with >= 1% HUD progress", |g| {
        g[1].client().party.local_revive == ReviveKind::Reviving as u8
            && g[1].client().party.local_reviver == 1
            && g[1].client().party.local_revive_pct >= 1
            && g[0].ipc.header().revive_pct >= 1
    });

    // Bravo's ragdoll slides to 49.1 (distance 3.2 m > 2.6 m start range, <= 3.4 m sticky stand keep range).
    let after_start = b.events.len();
    b.loc.pos = [49.1, 0.0, 10.0];
    wait(&mut [&mut a, &mut b], 10_000, "stand-beside auto-revive completes to 100% without crouching", |g| {
        g[1].saw(EventKind::ReviveState, |e| e.player_id == 2 && e.flags == ReviveKind::Alive as u8 && e.u32_a == 100)
            && g[1].client().party.local_revive == ReviveKind::Alive as u8
    });
    assert!(
        !b.events[after_start..].iter().any(|e| e.event_kind() == EventKind::ReviveState && e.player_id == 2 && e.flags == ReviveKind::Downed as u8),
        "sticky 3.4 m stand-revive hysteresis must not drop an active rescue during ragdoll drift"
    );
    let steps = b
        .events
        .iter()
        .filter(|e| e.event_kind() == EventKind::ReviveState && e.player_id == 2 && e.flags == ReviveKind::Reviving as u8)
        .count();
    assert!(steps >= 25, "expected smooth ~2% progress broadcasts for stand-beside revive, got {steps}");

    let _ = std::fs::remove_file(p1);
    let _ = std::fs::remove_file(p2);
}
