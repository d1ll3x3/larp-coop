//! Block 3 end-to-end across two real `coop-bridge` processes (host and join)
//! and their IPC v6 shared files, with this test playing both game sides:
//!  1. `WorldNpcs` (host -> guest): combat/mission people cross UDP into the guest file;
//!  2. `NpcHit` (guest -> host): a guest's hit crosses UDP into the host file with player id;
//!  3. `PartyReward` (host -> guest): mission cash crosses UDP (3x retries) and is counted once.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use coop_ipc::{GameToBridge, Ipc, MirrorNpcSnapshot, NpcHitSnapshot, SessionPhase, hit_slot, npc_flag};

fn temp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("coop-bridge-block3");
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

fn wait_for(path: &Path, what: &str, ms: u64, ok: impl Fn(&coop_ipc::BridgeToGame) -> bool) -> coop_ipc::BridgeToGame {
    let end = Instant::now() + Duration::from_millis(ms);
    let ipc = loop {
        match Ipc::open_existing(path) {
            Ok(ipc) => break ipc,
            Err(e) if Instant::now() >= end => panic!("{what}: the bridge's file: {e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    while Instant::now() < end {
        if let Some(b) = ipc.read_bridge()
            && ok(&b)
        {
            return b;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    panic!(
        "{what}: not within {ms} ms (last {:?})",
        ipc.read_bridge().map(|b| (b.session_phase, b.remote_count, b.mirror_npcs_count, b.npc_hit_seq, b.party_reward_seq, b.party_reward_amount))
    );
}

fn pump(ipc: &Ipc, beat: &mut u64, g: &mut GameToBridge, ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        *beat += 1;
        g.game_heartbeat = *beat;
        g.local_valid = 1;
        g.local.time_ms = (*beat as u32).max(1);
        g.local.health_pct = 100;
        ipc.write_game(g);
        std::thread::sleep(Duration::from_millis(40));
    }
}

#[test]
fn world_npcs_hits_and_mission_cash_cross_a_real_session() {
    let port = free_port().to_string();
    let (host_file, join_file) = (temp("host"), temp("join"));
    let _host = bridge(&[
        "host", "--bind", "127.0.0.1", "--port", &port, "--secret", "block3-test",
        "--ipc", host_file.to_str().unwrap(), "--duration", "30",
    ]);
    std::thread::sleep(Duration::from_millis(300));
    let target = format!("127.0.0.1:{port}");
    let _join = bridge(&[
        "join", &target, "--secret", "block3-test",
        "--ipc", join_file.to_str().unwrap(), "--duration", "30",
    ]);

    let joined = wait_for(&join_file, "join welcomed", 10_000, |b| b.session_phase == SessionPhase::Joined as u32 && b.local_player_id != 0);
    let join_id = joined.local_player_id;

    let host_ipc = Ipc::open_existing(&host_file).unwrap();
    let join_ipc = Ipc::open_existing(&join_file).unwrap();
    let (mut hbeat, mut jbeat) = (0u64, 0u64);
    let mut hg = GameToBridge { local_cash: 1000, ..GameToBridge::default() };
    hg.local.position = [10.0, 20.0, 5.0];
    let mut jg = GameToBridge { local_cash: 500, ..GameToBridge::default() };
    jg.local.position = [12.0, 20.0, 5.0];

    // Pump both game sides so both bridges send live State packets and establish baseline counters.
    pump(&host_ipc, &mut hbeat, &mut hg, 350);
    pump(&join_ipc, &mut jbeat, &mut jg, 350);
    wait_for(&host_file, "host sees peer", 10_000, |b| b.remote_count >= 1);

    // 1. Host shares 2 combat NPCs (one seated as driver of mirrored vehicle #11) -> guest receives them in BridgeToGame.
    hg.mirror_npcs_seq = 1;
    hg.mirror_npcs_count = 2;
    hg.mirror_npcs[0] = MirrorNpcSnapshot {
        model: 0xdead_beef_0001,
        position: [15.0, 25.0, 5.0],
        heading: 1.25,
        weapon: 0x1b06_d571,
        id: 7,
        health_pct: 85,
        flags: npc_flag::HOSTILE | npc_flag::AIMING,
        vehicle_net_id: 11,
        seat_index: -1,
        _pad0: [0; 3],
    };
    hg.mirror_npcs[1] = MirrorNpcSnapshot {
        model: 0xdead_beef_0002,
        position: [18.0, 22.0, 5.0],
        heading: -0.5,
        weapon: 0x1b06_d571,
        id: 8,
        health_pct: 40,
        flags: npc_flag::HOSTILE | npc_flag::SHOOTING,
        vehicle_net_id: 0,
        seat_index: -1,
        _pad0: [0; 3],
    };
    pump(&host_ipc, &mut hbeat, &mut hg, 400);
    let jb = wait_for(&join_file, "guest receives host mirror NPCs", 5000, |b| b.mirror_npcs_count == 2 && b.mirror_npcs[0].id == 7);
    assert_eq!(jb.mirror_npcs[0].model, 0xdead_beef_0001);
    assert_eq!((jb.mirror_npcs[0].vehicle_net_id, jb.mirror_npcs[0].seat_index), (11, -1));
    assert_eq!(jb.mirror_npcs[1].id, 8);
    assert_eq!(jb.mirror_npcs[1].flags, npc_flag::HOSTILE | npc_flag::SHOOTING);

    // Explicit scope-exit despawn: host drops NPC #8 and guest removes it immediately without waiting for TTL.
    hg.mirror_npcs_seq = 2;
    hg.mirror_npcs_count = 1;
    pump(&host_ipc, &mut hbeat, &mut hg, 300);
    let jb = wait_for(&join_file, "guest removes despawned NPC", 5000, |b| b.mirror_npcs_count == 1 && b.mirror_npcs[0].id == 7);
    assert_eq!(jb.mirror_npcs[0].vehicle_net_id, 11);

    // 2. Guest reports a hit on NPC #7 -> host receives it attributed to `join_id`.
    jg.npc_hit_seq = 1;
    jg.npc_hits[hit_slot(1)] = NpcHitSnapshot { npc_id: 7, damage: 45, weapon: 0x1b06_d571 };
    pump(&join_ipc, &mut jbeat, &mut jg, 400);
    let hb = wait_for(&host_file, "host receives guest npc hit", 5000, |b| b.npc_hit_seq == 1);
    let idx = hit_slot(hb.npc_hit_seq);
    assert_eq!(hb.npc_hits[idx], NpcHitSnapshot { npc_id: 7, damage: 45, weapon: 0x1b06_d571 });
    assert_eq!(hb.npc_hit_from[idx], join_id);

    // 3. Host shares a mission cash payout -> guest receives it once despite 3x retries.
    hg.party_reward_seq = 1;
    hg.party_reward_amount = 25_000;
    pump(&host_ipc, &mut hbeat, &mut hg, 1100);
    let jb = wait_for(&join_file, "guest receives mission reward", 5000, |b| b.party_reward_seq == 1 && b.party_reward_amount == 25_000);
    // Keep pumping past all 3 retries (750 ms+): must still be counted exactly once.
    pump(&host_ipc, &mut hbeat, &mut hg, 900);
    let jb2 = join_ipc.read_bridge().unwrap();
    assert_eq!((jb2.party_reward_seq, jb2.party_reward_amount), (jb.party_reward_seq, jb.party_reward_amount));

    let _ = std::fs::remove_file(host_file);
    let _ = std::fs::remove_file(join_file);
}
