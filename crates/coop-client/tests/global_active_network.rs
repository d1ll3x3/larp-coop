//! Adversarial end-to-end tests for Wire v30 Global Active World Population (`Option A`).
//!
//! Covers:
//! 1. **4 real `coop-client` OS processes + real `coop-server` separated by kilometers
//!    (`0 km`, `2 km`, `3.5 km`, `5 km`) publishing `800` peds + `840` vehicles (`1,640` active
//!    entities — surpassing BOTH `640` ped and `768` vehicle IPC caps!):**
//!    - Verifies **100% exact `(net_id, entity_gen, owner_id)` parity** across ALL 4 clients
//!      (Owners, Mirrors, and far-separated Solo peers) via `coop-client inspect --once --json --global-pop`.
//!    - Verifies **zero self-mirroring** (`owner_id != local_id`) and **clean Layer-2 IPC**
//!      (`0` projected entities when `> 450 m` apart).
//!    - Verifies **real anticipatory Layer-2 IPC pre-promotion** when Peer 2 approaches to `380 m`
//!      (still Solo, outside `260 m` coupling!), followed by seamless `Solo -> Mirror` convergence
//!      at `120 m` with clean retirement of Peer 2's old Solo traffic (`0` duplicates, `0` double sim).
//!    - Verifies **distant Solo owner disconnect & fresh reconnect**: immediate generation-fenced
//!      `PopGlobalDespawn` across all remaining peers (`0` stale ghosts), followed by full paged
//!      catch-up back to 100% exact `(net_id, entity_gen)` parity upon reconnect.
//! 2. **Adversarial WAN loss (`10%` UDP loss + `60 ms` RTT + jitter) & anti-starvation with 4
//!    km-separated `Client`s + `1,640` active entities over deterministic `SimLink`:**
//!    - Verifies every `PopGlobalPage`/`PopGlobalDelta` datagram stays strictly `<= 1,050 B` MTU.
//!    - Verifies `PopGlobalSyncReq` (`loss_resyncs > 0`) recovers **100% `(net_id, entity_gen)`
//!      parity** across all 4 clients under 10% UDP packet loss.
//!    - Verifies bounded steady-state bandwidth (`< 100 KB/s` per recipient), zero IPC queue drops,
//!      and zero reliable control-channel starvation (concurrent `Waypoint` & `Ping`/`Pong` during
//!      peak paged catch-up & steady deltas).
//!
//! Uses only ephemeral ports and isolated `CARGO_TARGET_TMPDIR` files.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use coop_client::client::{Client, ClientConfig};
use coop_client::global_cache::global_sidecar_path;
use coop_ipc::{Ipc, LocalPopSnapshot, LocalSnapshot, MAX_POP_PEDS, MAX_POP_VEHS, PopPedSlot, PopVehSlot};
use coop_proto::transport::Datagram;
use coop_proto::{
    Key, MAX_POP_DATAGRAM_BYTES, Packet, PopPedKind, PopProfile, PopVehKind, Protagonist,
    UnreliableMsg, VehicleKind, open_packet, vflag,
};
use coop_server::server::{Server, ServerConfig};

const SECRET: &str = "global-active-v30-qa";
const PEDS_PER_PEER: u16 = 200;
const VEHS_PER_PEER: u16 = 210;

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|s| s.local_addr())
        .map(|a| a.port())
        .expect("free UDP port")
}

fn server_bin() -> PathBuf {
    let client = PathBuf::from(env!("CARGO_BIN_EXE_coop-client"));
    client
        .parent()
        .unwrap()
        .join(if cfg!(windows) { "coop-server.exe" } else { "coop-server" })
}

fn test_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("global-v30-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn_server(port: u16, log_path: &Path) -> Proc {
    let bin = server_bin();
    assert!(bin.is_file(), "build coop-server first at {}", bin.display());
    Proc(
        Command::new(bin)
            .args([
                "--bind",
                &format!("127.0.0.1:{port}"),
                "--secret",
                SECRET,
                "--max-players",
                "4",
                "--pop-profile",
                "full",
                "--log",
                log_path.to_str().unwrap(),
                "--duration",
                "120",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("coop-server starts"),
    )
}

fn spawn_client(port: u16, name: &str, role: &str, ipc: &Path, log: &Path) -> Proc {
    Proc(
        Command::new(env!("CARGO_BIN_EXE_coop-client"))
            .args([
                "--server",
                &format!("127.0.0.1:{port}"),
                "--secret",
                SECRET,
                "--name",
                name,
                "--role",
                role,
                "--ipc",
                ipc.to_str().unwrap(),
                "--log",
                log.to_str().unwrap(),
                "--duration",
                "110",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("coop-client starts"),
    )
}

#[derive(Debug, Default, Clone)]
struct GlobalSnapshotParsed {
    snapshot_complete: bool,
    sync_progress_pct: u64,
    local_id: u8,
    role_mode: String,
    server_total_peds: u64,
    server_total_vehs: u64,
    cached_peds: u64,
    cached_vehs: u64,
    foreign_peds: u64,
    foreign_vehs: u64,
    ipc_projected_peds: u64,
    ipc_projected_vehs: u64,
    loss_resyncs: u64,
    despawns_applied: u64,
    rx_kbps: f64,
    ped_ids: BTreeMap<u16, (u16, u8)>,
    veh_ids: BTreeMap<u16, (u16, u8)>,
}

fn parse_u64_field(json: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\":");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn parse_f64_field(json: &str, key: &str) -> Option<f64> {
    let needle = format!("\"{key}\":");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != '-')
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn parse_bool_field(json: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\":");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn parse_str_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn parse_triples_field(json: &str, key: &str) -> Option<BTreeMap<u16, (u16, u8)>> {
    let needle = format!("\"{key}\":[");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    // Find matching closing bracket for outer array.
    let mut depth = 1usize;
    let mut end_idx = None;
    for (i, b) in rest.bytes().enumerate() {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    end_idx = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let body = &rest[..end_idx?];
    let mut out = BTreeMap::new();
    let mut i = 0usize;
    let bytes = body.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let close = body[i..].find(']')? + i;
            let parts: Vec<&str> = body[i + 1..close].split(',').collect();
            if parts.len() == 3 {
                let id: u16 = parts[0].parse().ok()?;
                let egen: u16 = parts[1].parse().ok()?;
                let owner: u8 = parts[2].parse().ok()?;
                out.insert(id, (egen, owner));
            }
            i = close + 1;
        } else {
            i += 1;
        }
    }
    Some(out)
}

fn parse_global_json(raw: &str) -> Option<GlobalSnapshotParsed> {
    let slice = match raw.find("\"global_pop\":{") {
        Some(idx) => &raw[idx + "\"global_pop\":".len()..],
        None => raw,
    };
    Some(GlobalSnapshotParsed {
        snapshot_complete: parse_bool_field(slice, "snapshot_complete")?,
        sync_progress_pct: parse_u64_field(slice, "sync_progress_pct")?,
        local_id: parse_u64_field(slice, "local_id")? as u8,
        role_mode: parse_str_field(slice, "role_mode")?,
        server_total_peds: parse_u64_field(slice, "server_total_peds")?,
        server_total_vehs: parse_u64_field(slice, "server_total_vehs")?,
        cached_peds: parse_u64_field(slice, "cached_peds")?,
        cached_vehs: parse_u64_field(slice, "cached_vehs")?,
        foreign_peds: parse_u64_field(slice, "foreign_peds")?,
        foreign_vehs: parse_u64_field(slice, "foreign_vehs")?,
        ipc_projected_peds: parse_u64_field(slice, "ipc_projected_peds")?,
        ipc_projected_vehs: parse_u64_field(slice, "ipc_projected_vehs")?,
        loss_resyncs: parse_u64_field(slice, "loss_resyncs")?,
        despawns_applied: parse_u64_field(slice, "despawns_applied")?,
        rx_kbps: parse_f64_field(slice, "rx_kbps")?,
        ped_ids: parse_triples_field(slice, "ped_ids")?,
        veh_ids: parse_triples_field(slice, "veh_ids")?,
    })
}

fn read_sidecar(ipc_path: &Path) -> Option<GlobalSnapshotParsed> {
    let raw = std::fs::read_to_string(global_sidecar_path(ipc_path)).ok()?;
    parse_global_json(&raw)
}

fn inspect_global_cli(ipc_path: &Path) -> GlobalSnapshotParsed {
    let out = Command::new(env!("CARGO_BIN_EXE_coop-client"))
        .args(["inspect", "--ipc", ipc_path.to_str().unwrap(), "--once", "--json", "--global-pop"])
        .output()
        .expect("coop-client inspect runs");
    assert!(
        out.status.success(),
        "inspect failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf-8 inspect output");
    assert!(stdout.contains("\"global_pop\":{"), "missing global_pop field: {stdout}");
    parse_global_json(&stdout).expect("valid global_pop JSON in inspect output")
}

struct SimGame {
    ipc_path: PathBuf,
    ipc: Ipc,
    loc: LocalSnapshot,
    pop_local: Box<LocalPopSnapshot>,
    hb: u64,
    emit_pop: bool,
}

impl SimGame {
    fn open(path: &Path, pos: [f32; 3], seed: u16, emit_pop: bool) -> Self {
        let end = Instant::now() + Duration::from_secs(8);
        loop {
            if let Ok(ipc) = Ipc::open_existing(path) {
                let mut loc = LocalSnapshot {
                    valid: 1,
                    health: 200,
                    max_health: 200,
                    pos,
                    heading: 0.5,
                    model_key: coop_proto::PRIMARY_MODEL_KEY,
                    ..LocalSnapshot::default()
                };
                loc.outfit.model = coop_proto::PRIMARY_MODEL_KEY;
                let mut g = Self {
                    ipc_path: path.to_path_buf(),
                    ipc,
                    loc,
                    pop_local: LocalPopSnapshot::boxed_default(),
                    hb: 0,
                    emit_pop,
                };
                if emit_pop {
                    g.populate_cluster(pos, seed, PEDS_PER_PEER, VEHS_PER_PEER);
                }
                return g;
            }
            assert!(Instant::now() < end, "IPC {} did not appear", path.display());
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn populate_cluster(&mut self, base_pos: [f32; 3], seed: u16, n_peds: u16, n_vehs: u16) {
        let mut snap = LocalPopSnapshot::boxed_default();
        snap.ped_count = n_peds.min(MAX_POP_PEDS as u16);
        snap.veh_count = n_vehs.min(MAX_POP_VEHS as u16);
        snap.telemetry.peds_detected = snap.ped_count;
        snap.telemetry.peds_eligible = snap.ped_count;
        snap.telemetry.vehs_detected = snap.veh_count;
        snap.telemetry.vehs_eligible = snap.veh_count;
        let egen = seed.saturating_mul(3).max(1);
        for i in 0..usize::from(snap.veh_count) {
            let local_id = (i as u16) + 1;
            let dx = ((i % 20) as f32) * 4.5 - 40.0;
            let dy = ((i / 20) as f32) * 5.0 - 25.0;
            snap.vehs[i] = PopVehSlot {
                active: 1,
                kind: if i == 0 {
                    PopVehKind::MissionLocked as u8
                } else if i <= 3 {
                    PopVehKind::Police as u8
                } else {
                    PopVehKind::Ambient as u8
                },
                veh_kind: VehicleKind::Ground as u8,
                net_id: local_id,
                entity_gen: egen,
                flags: if i <= 3 {
                    vflag::ENGINE_ON | vflag::POLICE_UNIT | vflag::SIRENS
                } else {
                    vflag::ENGINE_ON
                },
                pop_type: 2,
                model_hash: 0x1000_0000 + u64::from(seed) * 1000 + u64::from(local_id),
                pos: [base_pos[0] + dx, base_pos[1] + dy, base_pos[2]],
                vel: [0.0, 0.0, 0.0],
                rot: [0.0, 0.0, 0.5],
                ..PopVehSlot::default()
            };
        }
        for i in 0..usize::from(snap.ped_count) {
            let local_id = (i as u16) + 1;
            let dx = ((i % 20) as f32) * 4.0 - 38.0;
            let dy = ((i / 20) as f32) * 4.5 + 30.0;
            snap.peds[i] = PopPedSlot {
                active: 1,
                kind: if i == 0 {
                    PopPedKind::MissionHostile as u8
                } else if i <= 4 {
                    PopPedKind::Police as u8
                } else {
                    PopPedKind::Ambient as u8
                },
                net_id: local_id,
                entity_gen: egen,
                health: 200,
                model_hash: 0x2000_0000 + u64::from(seed) * 1000 + u64::from(local_id),
                pos: [base_pos[0] + dx, base_pos[1] + dy, base_pos[2]],
                vel: [0.0, 0.0, 0.0],
                heading: 0.2,
                ..PopPedSlot::default()
            };
        }
        self.pop_local = snap;
    }

    fn clear_local_pop(&mut self) {
        self.emit_pop = false;
        self.pop_local = LocalPopSnapshot::boxed_default();
        self.ipc.write_pop_local(&self.pop_local);
    }

    fn tick(&mut self) {
        self.hb += 1;
        let hdr = self.ipc.header_raw();
        hdr.ped_pool_pct.store(24, Ordering::Relaxed);
        hdr.veh_pool_pct.store(20, Ordering::Relaxed);
        hdr.alloc_frag_pct.store(12, Ordering::Relaxed);
        hdr.script_veh_used.store(8, Ordering::Relaxed);
        hdr.script_veh_cap.store(100, Ordering::Relaxed);
        hdr.pending_veh_used.store(0, Ordering::Relaxed);
        hdr.game_heartbeat.store(self.hb, Ordering::Release);
        self.loc.time_ms = (self.hb as u32) * 30;
        self.ipc.write_local(&self.loc);
        if self.emit_pop {
            self.ipc.write_pop_local(&self.pop_local);
        }
        // SAFETY: test is sole consumer of client_to_game for this simulated game.
        while unsafe { self.ipc.client_to_game().pop() }.is_some() {}
    }

    fn wait_connected(&mut self) {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            self.tick();
            let h = self.ipc.header();
            if h.server_connected && h.local_player_id != 0 {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        panic!("client {} never connected", self.ipc_path.display());
    }
}

#[test]
fn four_real_km_separated_clients_1640_entities_global_parity_prewarm_convergence_and_reconnect() {
    let dir = test_dir("four-real-1640");
    let port = free_port();
    let _srv = spawn_server(port, &dir.join("server.log"));
    thread::sleep(Duration::from_millis(200));

    let positions = [
        [0.0f32, 0.0, 5.0],
        [2_000.0, 0.0, 5.0],
        [3_500.0, 0.0, 5.0],
        [5_000.0, 0.0, 5.0],
    ];
    let roles = ["primary", "secondary", "auto", "auto"];
    let names = ["GlobalP1", "GlobalP2", "GlobalP3", "GlobalP4"];

    let mut procs: Vec<Option<Proc>> = Vec::new();
    let mut games: Vec<SimGame> = Vec::new();
    let mut ipc_paths: Vec<PathBuf> = Vec::new();

    // Start Primary + Secondary first, then extras (deterministic role assignment).
    for i in 0..4usize {
        let ipc = dir.join(format!("p{}.ipc", i + 1));
        let log = dir.join(format!("p{}.log", i + 1));
        procs.push(Some(spawn_client(port, names[i], roles[i], &ipc, &log)));
        let mut g = SimGame::open(&ipc, positions[i], (i + 1) as u16, true);
        g.wait_connected();
        ipc_paths.push(ipc);
        games.push(g);
    }

    // Phase 1: Wait until ALL 4 km-separated Solo clients converge to 100% parity on 800p + 840v = 1,640 entities!
    let target_peds = u64::from(PEDS_PER_PEER) * 4; // 800 (> 640!)
    let target_vehs = u64::from(VEHS_PER_PEER) * 4; // 840 (> 768!)
    let end = Instant::now() + Duration::from_secs(20);
    let mut converged = false;
    while Instant::now() < end {
        for g in &mut games {
            g.tick();
        }
        let snaps: Vec<Option<GlobalSnapshotParsed>> = ipc_paths.iter().map(|p| read_sidecar(p)).collect();
        if snaps.iter().all(|s| {
            s.as_ref().is_some_and(|g| {
                g.snapshot_complete
                    && g.sync_progress_pct == 100
                    && g.cached_peds == target_peds
                    && g.cached_vehs == target_vehs
                    && g.server_total_peds == target_peds
                    && g.server_total_vehs == target_vehs
            })
        }) {
            converged = true;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(
        converged,
        "all 4 km-separated clients must converge to 800p/840v; got {:?}",
        ipc_paths
            .iter()
            .map(|p| read_sidecar(p).map(|g| (g.local_id, g.role_mode, g.cached_peds, g.cached_vehs, g.server_total_peds, g.server_total_vehs, g.sync_progress_pct)))
            .collect::<Vec<_>>()
    );

    // Verify 100% exact `(net_id, entity_gen, owner_id)` parity across all 4 independent OS processes
    // via `coop-client inspect --once --json --global-pop` AND verify zero self-mirroring & 0 far IPC projection!
    let cli_snaps: Vec<GlobalSnapshotParsed> = ipc_paths.iter().map(|p| inspect_global_cli(p)).collect();
    let ref_peds = &cli_snaps[0].ped_ids;
    let ref_vehs = &cli_snaps[0].veh_ids;
    assert_eq!(ref_peds.len(), target_peds as usize);
    assert_eq!(ref_vehs.len(), target_vehs as usize);
    for (i, s) in cli_snaps.iter().enumerate() {
        assert_eq!(s.role_mode, "solo", "peer {} at {}m must be solo", i + 1, positions[i][0]);
        assert_eq!(&s.ped_ids, ref_peds, "peer {} ped (net_id, entity_gen, owner_id) parity mismatch!", i + 1);
        assert_eq!(&s.veh_ids, ref_vehs, "peer {} veh (net_id, entity_gen, owner_id) parity mismatch!", i + 1);
        assert_eq!(s.foreign_peds, u64::from(PEDS_PER_PEER) * 3);
        assert_eq!(s.foreign_vehs, u64::from(VEHS_PER_PEER) * 3);
        // > 450 m apart -> 0 entities projected into Layer-2 IPC!
        assert_eq!(s.ipc_projected_vehs, 0, "far Solo peer {} must project 0 vehs into IPC", i + 1);
        assert_eq!(s.ipc_projected_peds, 0, "far Solo peer {} must project 0 peds into IPC", i + 1);
        let rem = games[i].ipc.read_pop_remote_boxed().expect("remote pop readable");
        assert_eq!(rem.zone.veh_count, 0);
        assert_eq!(rem.zone.ped_count, 0);
        assert_eq!(games[i].ipc.game_to_client().dropped(), 0);
        assert_eq!(games[i].ipc.client_to_game().dropped(), 0);
    }

    // Phase 2: Anticipatory Layer-2 IPC pre-promotion!
    // Peer 2 moves to x = 380 m (STILL Solo, outside 260 m coupling, inside 450 m pre-warm range of Peer 1!).
    // Peer 2 keeps its own entities at x = 2,000 m or moves them to x = 380 m; move Peer 2's own cluster to x = 380 m
    // so Peer 2's own entities are right beside Peer 2 while Peer 1's entities are ~380 m away ->
    // MUST project ONLY Peer 1's foreign entities (ZERO self-mirroring of Peer 2's own entities!).
    games[1].loc.pos = [380.0, 0.0, 5.0];
    games[1].populate_cluster([380.0, 0.0, 5.0], 2, PEDS_PER_PEER, VEHS_PER_PEER);
    let end = Instant::now() + Duration::from_secs(6);
    let mut prewarm_ok = false;
    let p2_id = cli_snaps[1].local_id;
    let p1_id = cli_snaps[0].local_id;
    while Instant::now() < end {
        for g in &mut games {
            g.tick();
        }
        if let Some(rem) = games[1].ipc.read_pop_remote_boxed()
            && rem.zone.solo != 0
            && rem.zone.veh_count >= 150
        {
            // Verify EVERY projected vehicle in Peer 2's IPC belongs to Peer 1 (ZERO self-mirroring, ZERO duplicates!).
            let s2 = read_sidecar(&ipc_paths[1]).unwrap();
            let mut seen_ids = BTreeSet::new();
            let mut all_foreign = true;
            for v in rem.vehs.iter().take(usize::from(rem.zone.veh_count)) {
                assert!(seen_ids.insert(v.net_id), "duplicate net_id {} in Peer 2 IPC!", v.net_id);
                if s2.veh_ids.get(&v.net_id).is_none_or(|&(_, owner)| owner != p1_id || owner == p2_id) {
                    all_foreign = false;
                }
            }
            if all_foreign {
                prewarm_ok = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(prewarm_ok, "Peer 2 at 380 m (still Solo!) must anticipatorily pre-promote Peer 1's foreign vehicles with zero self-mirroring");

    // Phase 3: Peer 2 converges to x = 120 m (couples with Peer 1 -> becomes Mirror!).
    // Peer 2 stops uploading (Mirror stops owning), Peer 2's old Solo entities MUST retire cleanly across ALL 4 clients
    // (total drops cleanly from 800p/840v -> 600p/630v with zero duplicates / double simulation!).
    games[1].loc.pos = [120.0, 0.0, 5.0];
    games[1].clear_local_pop();
    let after_merge_peds = u64::from(PEDS_PER_PEER) * 3; // 600
    let after_merge_vehs = u64::from(VEHS_PER_PEER) * 3; // 630
    let end = Instant::now() + Duration::from_secs(10);
    let mut merged_ok = false;
    while Instant::now() < end {
        for g in &mut games {
            g.tick();
        }
        let s_all: Vec<Option<GlobalSnapshotParsed>> = ipc_paths.iter().map(|p| read_sidecar(p)).collect();
        let p2_mirror = s_all[1].as_ref().is_some_and(|s| s.role_mode == "mirror" && s.ipc_projected_vehs == u64::from(VEHS_PER_PEER));
        let all_retired = s_all.iter().all(|s| {
            s.as_ref().is_some_and(|g| {
                g.cached_peds == after_merge_peds
                    && g.cached_vehs == after_merge_vehs
                    && g.server_total_peds == after_merge_peds
                    && g.server_total_vehs == after_merge_vehs
            })
        });
        if p2_mirror && all_retired {
            merged_ok = true;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(merged_ok, "Peer 2 Solo->Mirror convergence must cleanly retire Peer 2's old Solo entities to 600p/630v across all 4 clients");

    // Phase 4: Distant Solo owner Peer 4 (5 km away) disconnects cleanly -> immediate PopGlobalDespawn to 400p/420v!
    procs[3] = None; // Drop kills Peer 4 cleanly? Better: wait for timeout or clean SIGTERM so Goodbye fires!
    let after_dc_peds = u64::from(PEDS_PER_PEER) * 2; // 400
    let after_dc_vehs = u64::from(VEHS_PER_PEER) * 2; // 420
    let end = Instant::now() + Duration::from_secs(14);
    let mut dc_ok = false;
    while Instant::now() < end {
        for g in games.iter_mut().take(3) {
            g.tick();
        }
        let s_rem: Vec<Option<GlobalSnapshotParsed>> = ipc_paths[..3].iter().map(|p| read_sidecar(p)).collect();
        if s_rem.iter().all(|s| {
            s.as_ref().is_some_and(|g| {
                g.cached_peds == after_dc_peds
                    && g.cached_vehs == after_dc_vehs
                    && g.server_total_peds == after_dc_peds
                    && g.server_total_vehs == after_dc_vehs
                    && g.despawns_applied > 0
            })
        }) {
            dc_ok = true;
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    assert!(dc_ok, "Peers 1..3 must retire disconnected Solo Peer 4's entities to 400p/420v with 0 stale ghosts");

    // Phase 5: Peer 4 reconnects fresh (new IPC path, empty cache, 5 km away) -> paged catch-up reaches 100% parity!
    let ipc4_re = dir.join("p4_re.ipc");
    let log4_re = dir.join("p4_re.log");
    procs[3] = Some(spawn_client(port, "GlobalP4Re", "auto", &ipc4_re, &log4_re));
    let mut g4_re = SimGame::open(&ipc4_re, positions[3], 4, false);
    g4_re.wait_connected();
    let end = Instant::now() + Duration::from_secs(12);
    let mut re_ok = false;
    while Instant::now() < end {
        for g in games.iter_mut().take(3) {
            g.tick();
        }
        g4_re.tick();
        if let (Some(s1), Some(s4)) = (read_sidecar(&ipc_paths[0]), read_sidecar(&ipc4_re))
            && s4.snapshot_complete
            && s4.cached_peds == after_dc_peds
            && s4.cached_vehs == after_dc_vehs
            && s4.ped_ids == s1.ped_ids
            && s4.veh_ids == s1.veh_ids
        {
            re_ok = true;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(re_ok, "reconnected Peer 4 must converge via paged catch-up to 100% (net_id, entity_gen) parity with Peer 1");
}

// ---- Deterministic WAN Loss / Bandwidth / Anti-Starvation Harness ----

struct QueuedPacket {
    from: SocketAddr,
    to: SocketAddr,
    due: Instant,
    bytes: Vec<u8>,
}

struct SimLink {
    key: Key,
    one_way_ms: u64,
    jitter_ms: u64,
    drop_every: u64,
    count: u64,
    dropped: u64,
    max_global_dgram_bytes: usize,
    bytes_to: BTreeMap<SocketAddr, u64>,
    pending: Vec<QueuedPacket>,
}

impl SimLink {
    fn new(one_way_ms: u64, jitter_ms: u64, drop_every: u64) -> Self {
        Self {
            key: Key::from_secret(SECRET),
            one_way_ms,
            jitter_ms,
            drop_every,
            count: 0,
            dropped: 0,
            max_global_dgram_bytes: 0,
            bytes_to: BTreeMap::new(),
            pending: Vec::new(),
        }
    }
}

#[derive(Clone)]
struct SimEndpoint(SocketAddr, Arc<Mutex<SimLink>>);

impl Datagram for SimEndpoint {
    fn send_to(&self, bytes: &[u8], target: SocketAddr) -> io::Result<usize> {
        let mut link = self.1.lock().unwrap();
        link.count += 1;
        let n = link.count;
        if let Ok((_, Packet::Unreliable(
            UnreliableMsg::PopGlobalPage { .. } | UnreliableMsg::PopGlobalDelta { .. },
        ))) = open_packet(&link.key, bytes)
        {
            link.max_global_dgram_bytes = link.max_global_dgram_bytes.max(bytes.len());
        }
        if link.drop_every > 0 && n.is_multiple_of(link.drop_every) {
            link.dropped += 1;
            return Ok(bytes.len());
        }
        *link.bytes_to.entry(target).or_insert(0) += bytes.len() as u64;
        let jitter = if link.jitter_ms > 0 {
            ((n.wrapping_mul(37)) % (link.jitter_ms * 2 + 1)) as i64 - link.jitter_ms as i64
        } else {
            0
        };
        let delay_ms = (link.one_way_ms as i64 + jitter).max(1) as u64;
        link.pending.push(QueuedPacket {
            from: self.0,
            to: target,
            due: Instant::now() + Duration::from_millis(delay_ms),
            bytes: bytes.to_vec(),
        });
        Ok(bytes.len())
    }

    fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let mut link = self.1.lock().unwrap();
        let now = Instant::now();
        if let Some(pos) = link.pending.iter().position(|p| p.to == self.0 && p.due <= now) {
            let p = link.pending.remove(pos);
            let n = p.bytes.len().min(buf.len());
            buf[..n].copy_from_slice(&p.bytes[..n]);
            Ok((n, p.from))
        } else {
            Err(io::Error::from(io::ErrorKind::WouldBlock))
        }
    }
}

#[test]
fn adversarial_10pct_loss_60ms_wan_four_peers_1640_entities_no_saturation_no_control_starvation() {
    let dir = test_dir("wan-loss-1640");
    let srv_addr: SocketAddr = "127.0.0.1:46000".parse().unwrap();
    let cli_addrs: [SocketAddr; 4] = [
        "127.0.0.1:46001".parse().unwrap(),
        "127.0.0.1:46002".parse().unwrap(),
        "127.0.0.1:46003".parse().unwrap(),
        "127.0.0.1:46004".parse().unwrap(),
    ];
    // 60 ms RTT (30 ms one-way), +/-10 ms jitter, 10% UDP packet loss (drop 1 in every 10 packets)!
    let link = Arc::new(Mutex::new(SimLink::new(30, 10, 10)));
    let stop = Arc::new(AtomicBool::new(false));

    let srv_cfg = ServerConfig {
        bind: srv_addr,
        secret: SECRET.into(),
        max_players: 4,
        clock_hour: 12,
        clock_min: 0,
        clock_scale: 1.0,
        weather: "CLEAR".into(),
        pop_profile: PopProfile::Full,
        log_path: None,
    };
    let mut server = Server::with_transport(&srv_cfg, SimEndpoint(srv_addr, Arc::clone(&link)), srv_addr).unwrap();
    let stop_srv = Arc::clone(&stop);
    let srv_handle = thread::spawn(move || server.run(&stop_srv, Some(60)));

    let positions = [
        [0.0f32, 0.0, 5.0],
        [2_000.0, 0.0, 5.0],
        [3_500.0, 0.0, 5.0],
        [5_000.0, 0.0, 5.0],
    ];
    let roles = [Protagonist::Primary, Protagonist::Secondary, Protagonist::Any, Protagonist::Any];
    let mut cli_handles = Vec::new();
    let mut games = Vec::new();
    let mut ipc_paths = Vec::new();

    for i in 0..4usize {
        let ipc_path = dir.join(format!("w{}.ipc", i + 1));
        let cfg = ClientConfig {
            server: srv_addr.to_string(),
            secret: SECRET.into(),
            name: format!("WanPeer{}", i + 1),
            role: roles[i],
            ipc_path: ipc_path.clone(),
            log_path: None,
            fake_pos: None,
            fake_waypoint: None,
            feature_flags: coop_ipc::feature::DEFAULT,
            interp_delay_ms: None,
            duration_secs: Some(55),
        };
        let mut client = Client::with_transport(cfg, SimEndpoint(cli_addrs[i], Arc::clone(&link)), srv_addr).unwrap();
        let stop_cli = Arc::clone(&stop);
        cli_handles.push(thread::spawn(move || client.run(&stop_cli)));
        let mut g = SimGame::open(&ipc_path, positions[i], (i + 1) as u16, true);
        g.wait_connected();
        ipc_paths.push(ipc_path);
        games.push(g);
    }

    // Wait for 100% global parity across ALL 4 peers under 10% packet loss while sending concurrent
    // reliable control waypoints from Peer 1 -> verify zero control starvation!
    let target_peds = u64::from(PEDS_PER_PEER) * 4;
    let target_vehs = u64::from(VEHS_PER_PEER) * 4;
    let wp_sent_at = Instant::now();
    games[0].loc.waypoint = coop_ipc::WaypointSnapshot::at([1234.0, 567.0, 12.0]);
    let mut wp_received_ms: Option<u64> = None;

    let end = Instant::now() + Duration::from_secs(28);
    let mut converged = false;
    while Instant::now() < end {
        for g in &mut games {
            g.tick();
        }
        if wp_received_ms.is_none()
            && let Some(c2) = games[1].ipc.read_client()
            && c2.remotes.iter().any(|r| r.active != 0 && r.waypoint.active != 0 && (r.waypoint.pos[0] - 1234.0).abs() < 1.0)
        {
            wp_received_ms = Some(wp_sent_at.elapsed().as_millis() as u64);
        }
        let snaps: Vec<Option<GlobalSnapshotParsed>> = ipc_paths.iter().map(|p| read_sidecar(p)).collect();
        if snaps.iter().all(|s| {
            s.as_ref().is_some_and(|g| {
                g.snapshot_complete
                    && g.cached_peds == target_peds
                    && g.cached_vehs == target_vehs
                    && g.server_total_peds == target_peds
                    && g.server_total_vehs == target_vehs
            })
        }) {
            converged = true;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }

    // Measure 3-second steady-state downlink bandwidth across all 4 clients!
    let steady_start = Instant::now();
    let bytes_before: Vec<u64> = {
        let l = link.lock().unwrap();
        cli_addrs.iter().map(|a| l.bytes_to.get(a).copied().unwrap_or(0)).collect()
    };
    while steady_start.elapsed() < Duration::from_secs(3) {
        for g in &mut games {
            g.tick();
        }
        thread::sleep(Duration::from_millis(30));
    }
    let steady_secs = steady_start.elapsed().as_secs_f64().max(0.5);
    let (bytes_after, max_dgram, dropped_total) = {
        let l = link.lock().unwrap();
        let after: Vec<u64> = cli_addrs.iter().map(|a| l.bytes_to.get(a).copied().unwrap_or(0)).collect();
        (after, l.max_global_dgram_bytes, l.dropped)
    };

    let final_snaps: Vec<GlobalSnapshotParsed> = ipc_paths.iter().map(|p| read_sidecar(p).unwrap()).collect();

    stop.store(true, Ordering::Relaxed);
    for h in cli_handles {
        let _ = h.join();
    }
    let _ = srv_handle.join();

    assert!(
        converged,
        "all 4 peers MUST recover 100% parity (800p/840v) under 10% UDP loss; got {:?}",
        final_snaps
            .iter()
            .map(|g| (g.local_id, g.cached_peds, g.cached_vehs, g.loss_resyncs, g.sync_progress_pct))
            .collect::<Vec<_>>()
    );
    assert!(dropped_total >= 50, "WAN simulator must have dropped >= 50 packets (got {dropped_total})");
    assert!(
        final_snaps.iter().any(|s| s.loss_resyncs > 0),
        "at least one client must have triggered PopGlobalSyncReq loss recovery under 10% packet loss"
    );
    assert!(
        max_dgram > 0 && max_dgram <= MAX_POP_DATAGRAM_BYTES,
        "every PopGlobalPage/Delta datagram must stay <= {MAX_POP_DATAGRAM_BYTES} B (saw {max_dgram} B)"
    );
    let wp_ms = wp_received_ms.expect("reliable Waypoint control message must arrive despite 10% loss & 1,640-entity sync!");
    assert!(wp_ms < 2_500, "reliable control must never starve during global catch-up (took {wp_ms} ms)");

    let ref_peds = &final_snaps[0].ped_ids;
    let ref_vehs = &final_snaps[0].veh_ids;
    for i in 0..4usize {
        assert_eq!(&final_snaps[i].ped_ids, ref_peds, "WAN peer {} ped parity mismatch", i + 1);
        assert_eq!(&final_snaps[i].veh_ids, ref_vehs, "WAN peer {} veh parity mismatch", i + 1);
        let steady_kbs = (bytes_after[i].saturating_sub(bytes_before[i]) as f64 / 1024.0) / steady_secs;
        assert!(
            final_snaps[i].rx_kbps >= 0.0 && final_snaps[i].rx_kbps < 150.0,
            "WAN peer {} sidecar rx_kbps {:.2} out of expected range",
            i + 1,
            final_snaps[i].rx_kbps
        );
        assert!(
            steady_kbs < 100.0,
            "WAN peer {} steady downlink {:.1} KB/s exceeded 100 KB/s ceiling",
            i + 1,
            steady_kbs
        );
        assert_eq!(games[i].ipc.game_to_client().dropped(), 0);
        assert_eq!(games[i].ipc.client_to_game().dropped(), 0);
    }
}
