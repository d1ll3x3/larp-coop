//! End-to-end Beta.3 Full Shared-Zone World Population (`Wire v28` / `IPC v27` `LARPC27\0`, `309_952` B)
//! network tests using real `Server` + `Client` + `Ipc` over deterministic in-memory `Datagram` links.
//!
//! Verifies:
//! 1. `140` peds + `72` vehicles at `120 ms` RTT + jitter + 2% packet loss: full convergence, zero
//!    turn-wait disappearances over `> 5.5 s`, Tier-0 police priority, mid-run births & explicit
//!    snapshot-diff despawns, atomic shared-vehicle promotion dedup (`PROMOTED_SHARED` before
//!    `VehicleSpawned`), shared-vehicle NPC occupants (`PARENT_SHARED_VEH`), `2.5 s` spatial
//!    authority migration handover, disconnect/reconnect recovery, `inspect --json` `"pop_funnel"`,
//!    strict `<= 1_050 B` pop datagram MTU, and zero IPC drops.
//! 2. Above `192/96` & `> 255` (`u16` counts without wrap): `320` peds + `160` vehicles AND
//!    full-pool `600` peds + `700` vehicles through `LocalPopSnapshot -> Wire v28 -> ZoneAuthority ->
//!    RemotePopSnapshot`, fragmented `PopPresenceManifest` (`3–4` chunks), chunked `PopDespawn`
//!    (`> 128` IDs), bounded per-tick network budget (no saturation), nearest-first sorting, and
//!    measurable capacity overflow (`650 -> 640+10`, `780 -> 768+12`).
//! 3. Dedicated Cosmetic Reliable Lane: `64` multi-chunk (`128+` chunks) population `VehLookSlot`
//!    storm never stalls `Waypoint` or `PopDespawn` control delivery or deadlocks `ReliableChannel`.
//! 4. WAN `20 ms` and `250 ms` (+ jitter/loss) `140/72` convergence, `PopProfile::Full` default,
//!    legacy `Light`/`Heavy` cap preservation, clean `Wire v27` rejection, and Beta.2 Option B
//!    `AnimWireSnapshot` preservation over `Wire v28`.
//!
//! Zero host sockets, zero game launch, zero save/config touches.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use coop_client::client::{Client, ClientConfig, wire_anim_to_local_slot};
use coop_client::inspect::snapshot_json;
use coop_ipc::{
    EventKind, Ipc, IpcEvent, LocalPopSnapshot, LocalSnapshot, MAX_POP_PEDS, MAX_POP_VEHS,
    PopPedSlot, PopVehSlot, RemotePopSnapshot, VehLookSlot,
};
use coop_proto::anim::{ActionKind, AnimWireSnapshot, LocalAnimObservation, SenderAnimTracker};
use coop_proto::transport::Datagram;
use coop_proto::{
    DRIVER_SEAT, Key, MAX_POP_DATAGRAM_BYTES, OutboundReliable, Packet, PopPedKind, PopProfile,
    PopVehKind, Protagonist, RefuseReason, ReliableMsg, UnreliableMsg, VERSION, VehicleKind,
    encode_reliable_payload, open_packet, pflag, pop_despawn_reason, pop_pflag, seal_reliable,
    vflag,
};
use coop_server::server::{Server, ServerConfig};

const SECRET: &str = "full-pop-net-test";
const MODEL_SEDAN: u64 = 0x65a4_6d35_b8a9_cfad;
const MODEL_POLICE: u64 = 0x3d45_e1e6_9ec0_9232;
const MODEL_PED_A: u64 = 0x8a7a_70e9_6c6f_56a8;
const MODEL_PED_COP: u64 = 0xda41_2f9f_9201_73bc;
const WEAPON_PISTOL: u32 = 0x362c_337e;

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
    isolated: Option<SocketAddr>,
    count: u64,
    dropped: u64,
    max_datagram_bytes: usize,
    max_pop_datagram_bytes: usize,
    bytes_from: BTreeMap<SocketAddr, u64>,
    pkts_from: BTreeMap<SocketAddr, u64>,
    pending: Vec<QueuedPacket>,
}

impl SimLink {
    fn new(one_way_ms: u64, jitter_ms: u64, drop_every: u64) -> Self {
        Self {
            key: Key::from_secret(SECRET),
            one_way_ms,
            jitter_ms,
            drop_every,
            isolated: None,
            count: 0,
            dropped: 0,
            max_datagram_bytes: 0,
            max_pop_datagram_bytes: 0,
            bytes_from: BTreeMap::new(),
            pkts_from: BTreeMap::new(),
            pending: Vec::new(),
        }
    }

    fn snapshot_traffic(&self, addr: SocketAddr) -> (u64, u64) {
        (
            self.bytes_from.get(&addr).copied().unwrap_or(0),
            self.pkts_from.get(&addr).copied().unwrap_or(0),
        )
    }
}

#[derive(Clone)]
struct SimEndpoint(SocketAddr, Arc<Mutex<SimLink>>);

impl Datagram for SimEndpoint {
    fn send_to(&self, bytes: &[u8], target: SocketAddr) -> io::Result<usize> {
        let mut link = self.1.lock().unwrap();
        link.count += 1;
        let n = link.count;
        link.max_datagram_bytes = link.max_datagram_bytes.max(bytes.len());
        *link.bytes_from.entry(self.0).or_insert(0) += bytes.len() as u64;
        *link.pkts_from.entry(self.0).or_insert(0) += 1;
        if let Ok((_, Packet::Unreliable(
            UnreliableMsg::PopPedBatch { .. }
            | UnreliableMsg::PopVehBatch { .. }
            | UnreliableMsg::PopPresenceManifest { .. },
        ))) = open_packet(&link.key, bytes)
        {
            link.max_pop_datagram_bytes = link.max_pop_datagram_bytes.max(bytes.len());
        }
        if link.isolated.is_some_and(|a| a == self.0 || a == target)
            || (link.drop_every > 0 && n.is_multiple_of(link.drop_every))
        {
            link.dropped += 1;
            return Ok(bytes.len());
        }
        let jitter = if link.jitter_ms == 0 {
            0
        } else {
            (n * 37) % (link.jitter_ms + 1)
        };
        let delay_ms = link.one_way_ms + jitter;
        link.pending.push(QueuedPacket {
            from: self.0,
            to: target,
            due: Instant::now() + Duration::from_millis(delay_ms),
            bytes: bytes.to_vec(),
        });
        Ok(bytes.len())
    }

    fn recv_from(&self, bytes: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let mut link = self.1.lock().unwrap();
        let now = Instant::now();
        let i = link
            .pending
            .iter()
            .position(|p| p.to == self.0 && p.due <= now)
            .ok_or(io::ErrorKind::WouldBlock)?;
        let pkt = link.pending.swap_remove(i);
        bytes[..pkt.bytes.len()].copy_from_slice(&pkt.bytes);
        Ok((pkt.bytes.len(), pkt.from))
    }
}

struct StopGuard<'a>(&'a AtomicBool);
impl Drop for StopGuard<'_> {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

fn read_pop_remote_consistent(ipc: &Ipc, dst: &mut RemotePopSnapshot) {
    for _ in 0..256 {
        if ipc.read_pop_remote_into(dst) {
            return;
        }
        thread::yield_now();
    }
    panic!("timed out reading consistent RemotePopSnapshot");
}

fn read_client_consistent(ipc: &Ipc) -> coop_ipc::ClientState {
    for _ in 0..256 {
        if let Some(c) = ipc.read_client() {
            return c;
        }
        thread::yield_now();
    }
    panic!("timed out reading consistent ClientState");
}

fn make_local(pos: [f32; 3], time_ms: u32, flags: u16) -> LocalSnapshot {
    LocalSnapshot {
        valid: 1,
        role: 1,
        engine_ok: 1,
        time_ms: time_ms.max(1),
        health: 200,
        max_health: 200,
        pos,
        flags,
        ..LocalSnapshot::default()
    }
}

/// Populates a `LocalPopSnapshot` with `ped_n` peds (`1..=ped_n`) and `veh_n` vehicles
/// (`1..=veh_n`) distributed smoothly inside `<= 155 m` shared scope around `center`.
fn fill_pop_snapshot(
    snap: &mut LocalPopSnapshot,
    center: [f32; 3],
    ped_n: usize,
    veh_n: usize,
    police_vehs: usize,
    police_peds: usize,
    tick_s: f32,
) {
    snap.clear_in_place();
    let vc = veh_n.min(MAX_POP_VEHS);
    let pc = ped_n.min(MAX_POP_PEDS);
    for i in 0..vc {
        let is_police = i < police_vehs;
        let moving = i < (vc / 3).max(police_vehs);
        let frac = i as f32 / vc.max(1) as f32;
        let radius = if is_police {
            10.0 + (i as f32) * 1.5
        } else {
            14.0 + frac * 124.0
        };
        let ang = (i as f32) * 0.73 + if moving { tick_s * 0.15 } else { 0.0 };
        let vx = if moving { -ang.sin() * 6.0 } else { 0.0 };
        let vy = if moving { ang.cos() * 6.0 } else { 0.0 };
        snap.vehs[i] = PopVehSlot {
            active: 1,
            kind: if is_police { PopVehKind::Police as u8 } else { PopVehKind::Ambient as u8 },
            veh_kind: VehicleKind::Ground as u8,
            steer_i8: 0,
            net_id: (i + 1) as u16,
            entity_gen: 1,
            flags: vflag::ENGINE_ON
                | vflag::ON_WHEELS
                | if is_police { vflag::POLICE_UNIT | vflag::SIRENS } else { 0 },
            priority_tier: 0,
            pop_type: 5,
            look_hash: 0,
            model_hash: if is_police { MODEL_POLICE } else { MODEL_SEDAN },
            pos: [center[0] + ang.cos() * radius, center[1] + ang.sin() * radius, center[2]],
            vel: [vx, vy, 0.0],
            rot: [0.0, 0.0, ang.rem_euclid(std::f32::consts::TAU)],
            age_ms: 0,
        };
    }
    for i in 0..pc {
        let is_police = i < police_peds;
        let seated_driver = i < police_vehs.min(vc) || (i >= police_peds && i < (police_peds + 10).min(vc));
        let frac = i as f32 / pc.max(1) as f32;
        let radius = if is_police {
            9.0 + (i as f32) * 1.2
        } else {
            12.0 + frac * 126.0
        };
        let ang = (i as f32) * 1.11 + tick_s * 0.08;
        let (pos, vel, veh_net_id, seat, flags) = if seated_driver {
            let v = snap.vehs[i];
            (v.pos, v.vel, u32::from(v.net_id), DRIVER_SEAT, pop_pflag::IN_VEH)
        } else {
            (
                [center[0] + ang.cos() * radius, center[1] + ang.sin() * radius, center[2]],
                [if i % 3 == 0 { 1.3 } else { 0.0 }, 0.0, 0.0],
                0,
                0,
                if is_police { pop_pflag::COMBAT } else { 0 },
            )
        };
        snap.peds[i] = PopPedSlot {
            active: 1,
            kind: if is_police { PopPedKind::Police as u8 } else { PopPedKind::Ambient as u8 },
            seat,
            priority_tier: 0,
            net_id: (i + 1) as u16,
            entity_gen: 1,
            flags,
            health: 200,
            veh_net_id,
            weapon: if is_police { WEAPON_PISTOL } else { 0 },
            variation_hash: (i as u32).wrapping_mul(0x9e37_79b9),
            model_hash: if is_police { MODEL_PED_COP } else { MODEL_PED_A },
            pos,
            vel,
            heading: ang.rem_euclid(std::f32::consts::TAU),
            age_ms: 0,
        };
    }
    snap.ped_count = pc as u16;
    snap.veh_count = vc as u16;
    snap.telemetry.peds_detected = ped_n.min(u16::MAX as usize) as u16;
    snap.telemetry.peds_eligible = ped_n.min(u16::MAX as usize) as u16;
    snap.telemetry.vehs_detected = veh_n.min(u16::MAX as usize) as u16;
    snap.telemetry.vehs_eligible = veh_n.min(u16::MAX as usize) as u16;
    snap.telemetry.police_detected = (police_vehs + police_peds) as u16;
    snap.telemetry.police_synced = (police_vehs + police_peds) as u16;
    snap.telemetry.excl_census_overflow_peds = ped_n.saturating_sub(MAX_POP_PEDS).min(u16::MAX as usize) as u16;
    snap.telemetry.excl_census_overflow_vehs = veh_n.saturating_sub(MAX_POP_VEHS).min(u16::MAX as usize) as u16;
}

fn spawn_pair_config(
    dir: &std::path::Path,
    link: &Arc<Mutex<SimLink>>,
    srv_port: u16,
    c1_port: u16,
    c2_port: u16,
    profile: PopProfile,
    duration_secs: u64,
) -> (SocketAddr, Server<SimEndpoint>, Client<SimEndpoint>, Ipc, Client<SimEndpoint>, Ipc) {
    let ep = |port| SimEndpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let srv_ep = ep(srv_port);
    let bind = srv_ep.0;
    let srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: SECRET.into(),
            max_players: 4,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "CLEAR".into(),
            pop_profile: profile,
            log_path: None,
        },
        srv_ep,
        bind,
    )
    .unwrap();
    let make_cli = |name: &str, role: Protagonist, port: u16| {
        let ipc_path = dir.join(format!("{name}.ipc"));
        let cli = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: SECRET.into(),
                name: name.into(),
                role,
                ipc_path: ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: Some(duration_secs),
            },
            ep(port),
            bind,
        )
        .unwrap();
        let ipc = Ipc::open_existing(&ipc_path).unwrap();
        (cli, ipc)
    };
    let (host, host_ipc) = make_cli("Host", Protagonist::Primary, c1_port);
    let (guest, guest_ipc) = make_cli("Guest", Protagonist::Secondary, c2_port);
    (bind, srv, host, host_ipc, guest, guest_ipc)
}

fn wait_client_connected(ipc: &Ipc) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if ipc.header().server_connected {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for first client to connect");
}

#[test]
fn real_two_client_140_peds_72_vehs_wan_births_despawns_police_migration_promotion_and_reconnect() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("fullpop-140-72-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Realistic WAN link: 120 ms RTT (60 ms one-way), 15 ms jitter, 2% packet loss.
    let link = Arc::new(Mutex::new(SimLink::new(60, 15, 50)));
    let (bind, mut srv, mut host, host_ipc, mut guest, guest_ipc) =
        spawn_pair_config(&dir, &link, 16100, 16101, 16102, PopProfile::default(), 45);
    assert_eq!(PopProfile::default(), PopProfile::Full);

    let stop = AtomicBool::new(false);
    let host_stop = AtomicBool::new(false);

    thread::scope(|scope| {
        let _guard = StopGuard(&stop);
        let _host_guard = StopGuard(&host_stop);
        scope.spawn(|| srv.run(&stop, Some(45)));
        let host_thread = scope.spawn(|| host.run(&host_stop));
        wait_client_connected(&host_ipc);
        scope.spawn(|| guest.run(&stop));

        let center = [200.0, 200.0, 20.0];
        let mut t_ms = 100u32;
        let mut tick_locals = |h_ipc: &Ipc, h_flags: u16, g_flags: u16| {
            t_ms = t_ms.wrapping_add(33);
            h_ipc.write_local(&make_local(center, t_ms, h_flags));
            guest_ipc.write_local(&make_local([center[0] + 6.0, center[1], center[2]], t_ms, g_flags));
            h_ipc.header_raw().ped_pool_pct.store(30, Relaxed);
            h_ipc.header_raw().veh_pool_pct.store(28, Relaxed);
            guest_ipc.header_raw().ped_pool_pct.store(32, Relaxed);
            guest_ipc.header_raw().veh_pool_pct.store(30, Relaxed);
            h_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
        };

        // 1. Wait for shared Full cell assignment: Host = Owner, Guest = Mirror.
        let mut rem_h = RemotePopSnapshot::boxed_default();
        let mut rem_g = RemotePopSnapshot::boxed_default();
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            tick_locals(&host_ipc, 0, 0);
            read_pop_remote_consistent(&host_ipc, &mut rem_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_h.zone.solo == 0
                && rem_h.zone.is_owner == 1
                && rem_h.zone.profile == PopProfile::Full as u8
                && rem_g.zone.solo == 0
                && rem_g.zone.is_owner == 0
                && rem_g.zone.profile == PopProfile::Full as u8
            {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for Full zone assignment");
            thread::sleep(Duration::from_millis(25));
        }
        let initial_epoch = rem_g.zone.pop_epoch;
        assert!(initial_epoch >= 1);

        // 2. Owner publishes 140 peds + 72 vehicles (including 8 police cruisers + 8 cop drivers + 10 seated occupants).
        let mut pop_h = LocalPopSnapshot::boxed_default();
        fill_pop_snapshot(&mut pop_h, center, 140, 72, 8, 8, 0.0);
        host_ipc.write_pop_local(&pop_h);

        let mut saw_early_police_priority = false;
        let conv_start = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let dt_s = conv_start.elapsed().as_secs_f32();
            tick_locals(&host_ipc, 0, 0);
            fill_pop_snapshot(&mut pop_h, center, 140, 72, 8, 8, dt_s);
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if !saw_early_police_priority && rem_g.zone.veh_count >= 8 && rem_g.zone.veh_count < 60 {
                let top_police = rem_g.vehs[..8]
                    .iter()
                    .filter(|v| v.kind == PopVehKind::Police as u8)
                    .count();
                if top_police >= 4 {
                    saw_early_police_priority = true;
                }
            }
            if rem_g.zone.ped_count == 140 && rem_g.zone.veh_count == 72 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "140/72 convergence timed out: got peds={} vehs={}",
                rem_g.zone.ped_count,
                rem_g.zone.veh_count
            );
            thread::sleep(Duration::from_millis(25));
        }
        let conv_ms = conv_start.elapsed().as_millis();
        assert_eq!(guest_ipc.header().world_pop_peds_registered, 140);
        assert_eq!(guest_ipc.header().world_pop_vehs_registered, 72);
        // Verify all 8 Police cruisers classify as Tier 0 and rank strictly ahead of all Tier 1/2/3 vehicles.
        let police_positions: Vec<usize> = rem_g.vehs[..72]
            .iter()
            .enumerate()
            .filter(|(_, v)| v.kind == PopVehKind::Police as u8)
            .map(|(idx, v)| {
                assert_eq!(v.priority_tier, 0, "Police cruiser #{} must be Tier 0", v.net_id);
                idx
            })
            .collect();
        assert_eq!(police_positions.len(), 8, "all 8 Police cruisers must be present on Mirror");
        let first_non_tier0 = rem_g.vehs[..72]
            .iter()
            .position(|v| v.priority_tier > 0)
            .unwrap_or(72);
        assert!(
            police_positions.iter().all(|&idx| idx < first_non_tier0),
            "all 8 Police cruisers ({police_positions:?}) must rank strictly ahead of Tier 1/2/3 vehicles (start={first_non_tier0})"
        );

        // Verify `inspect --json` exposes LARPC28 + `"pop_funnel"` + 140/72 cleanly.
        let json = snapshot_json(&guest_ipc);
        assert!(json.contains("\"magic\":\"LARPC28\""));
        assert!(json.contains("\"version\":28"));
        assert!(json.contains("\"struct_size\":309952"));
        assert!(json.contains("\"pop_profile\":4"));
        assert!(json.contains("\"peds\":140"));
        assert!(json.contains("\"vehs\":72"));
        assert!(json.contains("\"pop_funnel\":{"));

        // 3. Steady-state 5.5 s hold (> 4.5 s legacy POP_STALE_MS!) at 120 ms RTT + 2% loss:
        //    ZERO entities may vanish while waiting for rotation turns!
        let steady_start = Instant::now();
        let (srv_bytes_0, srv_pkts_0) = link.lock().unwrap().snapshot_traffic(bind);
        while steady_start.elapsed() < Duration::from_millis(5_500) {
            let dt_s = conv_start.elapsed().as_secs_f32();
            tick_locals(&host_ipc, 0, 0);
            fill_pop_snapshot(&mut pop_h, center, 140, 72, 8, 8, dt_s);
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            assert_eq!(
                (rem_g.zone.ped_count, rem_g.zone.veh_count),
                (140, 72),
                "turn-wait disappearance detected under Full profile during 5.5 s steady state!"
            );
            assert_eq!(
                rem_g.telemetry.despawn_manifest_expired_total, 0,
                "steady-state Full entities must never expire via orphan lease"
            );
            thread::sleep(Duration::from_millis(33));
        }
        let (srv_bytes_1, srv_pkts_1) = link.lock().unwrap().snapshot_traffic(bind);
        let steady_s = steady_start.elapsed().as_secs_f64();
        let steady_kbps = ((srv_bytes_1 - srv_bytes_0) as f64 * 8.0) / (steady_s * 1000.0);
        let steady_pps = (srv_pkts_1 - srv_pkts_0) as f64 / steady_s;
        eprintln!(
            "[full-pop-140/72@120ms+2%loss] conv={conv_ms} ms early_police={saw_early_police_priority} steady_srv_tx={steady_kbps:.1} kbps ({steady_pps:.1} pkt/s)"
        );

        // 4. Mid-run births (+12 peds -> 152, +6 vehicles -> 78).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            tick_locals(&host_ipc, 0, 0);
            fill_pop_snapshot(&mut pop_h, center, 152, 78, 8, 8, 6.0);
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_g.zone.ped_count == 152 && rem_g.zone.veh_count == 78 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "mid-run births timed out: peds={} vehs={}",
                rem_g.zone.ped_count,
                rem_g.zone.veh_count
            );
            thread::sleep(Duration::from_millis(25));
        }

        // 5. Explicit snapshot-diff despawns (-20 peds -> 132, -10 vehicles -> 68).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            tick_locals(&host_ipc, 0, 0);
            fill_pop_snapshot(&mut pop_h, center, 132, 68, 8, 8, 7.0);
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_g.zone.ped_count == 132 && rem_g.zone.veh_count == 68 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "explicit despawns timed out: peds={} vehs={}",
                rem_g.zone.ped_count,
                rem_g.zone.veh_count
            );
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            rem_g.telemetry.despawn_explicit_total >= 30,
            "expected >= 30 explicit despawns recorded, got {}",
            rem_g.telemetry.despawn_explicit_total
        );

        // 6. Atomic Shared-Vehicle Promotion Deduplication + NPC seated in SharedVehicle (`PARENT_SHARED_VEH`).
        // Drain pre-existing guest events so we assert strict causal order on promotion!
        // SAFETY: sole consumer of `guest_ipc.client_to_game()` in test.
        while unsafe { guest_ipc.client_to_game().pop() }.is_some() {}
        let promo_slot = rem_g.vehs[..usize::from(rem_g.zone.veh_count)]
            .iter()
            .copied()
            .find(|v| v.kind == PopVehKind::Ambient as u8)
            .expect("ambient pop vehicle available for promotion");
        let promo_pop_id = promo_slot.net_id;
        // SAFETY: sole producer of `guest_ipc.game_to_client()` in test.
        assert!(unsafe {
            guest_ipc.game_to_client().push(IpcEvent::vehicle_register_promoted(
                777,
                promo_slot.model_hash,
                VehicleKind::Ground as u8,
                promo_slot.pos,
                promo_slot.rot[2],
                promo_pop_id,
            ))
        });

        let mut saw_despawn_promoted = false;
        let mut saw_veh_spawned = false;
        let mut despawn_before_spawn = false;
        let mut shared_veh_id = 0u32;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(saw_despawn_promoted && saw_veh_spawned) {
            tick_locals(&host_ipc, 0, 0);
            // SAFETY: sole consumer of `guest_ipc.client_to_game()` in test.
            while let Some(ev) = unsafe { guest_ipc.client_to_game().pop() } {
                match ev.event_kind() {
                    EventKind::PopDespawn if ev.flags == 1 && ev.u32_a as u16 == promo_pop_id => {
                        assert_eq!(ev.role, pop_despawn_reason::PROMOTED_SHARED);
                        saw_despawn_promoted = true;
                        if !saw_veh_spawned {
                            despawn_before_spawn = true;
                        }
                    }
                    EventKind::VehicleSpawned if ev.u32_b == 777 && ev.u32_a != 0 => {
                        saw_veh_spawned = true;
                        shared_veh_id = ev.u32_a;
                    }
                    _ => {}
                }
            }
            assert!(Instant::now() < deadline, "shared-vehicle promotion timed out");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            despawn_before_spawn,
            "PopDespawn(PROMOTED_SHARED) must reach Mirror strictly BEFORE VehicleSpawned (zero duplicate)"
        );
        read_pop_remote_consistent(&guest_ipc, &mut rem_g);
        assert!(
            !rem_g.vehs[..usize::from(rem_g.zone.veh_count)]
                .iter()
                .any(|v| v.net_id == promo_pop_id),
            "promoted pop vehicle #{promo_pop_id} must be gone from Mirror population census"
        );
        let cli_g = read_client_consistent(&guest_ipc);
        assert!(
            cli_g.vehicles.iter().any(|v| v.active != 0 && v.net_id == shared_veh_id),
            "promoted vehicle #{shared_veh_id} must exist in SharedVehicle table"
        );

        // Owner attaches an NPC passenger inside the live SharedVehicle (`PARENT_SHARED_VEH`)!
        let mut pop_shared_occ = LocalPopSnapshot::boxed_default();
        fill_pop_snapshot(&mut pop_shared_occ, center, 132, 67, 8, 8, 8.0);
        let shared_npc_idx = 132;
        pop_shared_occ.peds[shared_npc_idx] = PopPedSlot {
            active: 1,
            kind: PopPedKind::Ambient as u8,
            seat: 0, // front passenger
            priority_tier: 0,
            net_id: 400,
            entity_gen: 1,
            flags: pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH,
            health: 200,
            veh_net_id: shared_veh_id,
            weapon: 0,
            variation_hash: 0x1234,
            model_hash: MODEL_PED_A,
            pos: promo_slot.pos,
            vel: [0.0; 3],
            heading: promo_slot.rot[2],
            age_ms: 0,
        };
        pop_shared_occ.ped_count = 133;
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            tick_locals(&host_ipc, 0, 0);
            host_ipc.write_pop_local(&pop_shared_occ);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_g.peds[..usize::from(rem_g.zone.ped_count)].iter().any(|p| {
                (p.flags & pop_pflag::PARENT_SHARED_VEH != 0) && p.veh_net_id == shared_veh_id
            }) {
                break;
            }
            assert!(Instant::now() < deadline, "NPC seated in SharedVehicle did not replicate");
            thread::sleep(Duration::from_millis(25));
        }

        // 7. Authority Migration (`Host` pauses -> `Guest` becomes Owner under new `pop_epoch`, adopts 20v/20p in place!).
        let pre_mig_vehs: Vec<PopVehSlot> = rem_g.vehs[..20].to_vec();
        let pre_mig_peds: Vec<PopPedSlot> = rem_g.peds[..20].to_vec();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            tick_locals(&host_ipc, pflag::PAUSED, 0);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_g.zone.is_owner == 1 && rem_g.zone.pop_epoch > initial_epoch {
                break;
            }
            assert!(Instant::now() < deadline, "authority migration to Guest timed out");
            thread::sleep(Duration::from_millis(25));
        }
        let migrated_epoch = rem_g.zone.pop_epoch;

        // Guest (new Owner) publishes the 20 adopted vehicles + 20 adopted peds (preserving canonical net_id for 19,
        // and assigning a fresh local ID 999 for #19 at the same coords/model to exercise spatial <= 8 m handover!).
        let mut pop_g = LocalPopSnapshot::boxed_default();
        for (i, mut v) in pre_mig_vehs.into_iter().enumerate() {
            if i == 19 {
                v.net_id = 999; // spatial match against old canonical vehicle at same coords + model!
            }
            pop_g.vehs[i] = v;
        }
        pop_g.veh_count = 20;
        for (i, p) in pre_mig_peds.into_iter().enumerate() {
            pop_g.peds[i] = p;
        }
        pop_g.ped_count = 20;
        guest_ipc.write_pop_local(&pop_g);

        // Host unpauses -> becomes Mirror under `migrated_epoch`, receives the 20 adopted vehs & 20 adopted peds,
        // and unmatched remnants from before handover retire cleanly after the 2.5 s grace!
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            tick_locals(&host_ipc, 0, 0);
            guest_ipc.write_pop_local(&pop_g);
            read_pop_remote_consistent(&host_ipc, &mut rem_h);
            if rem_h.zone.is_owner == 0
                && rem_h.zone.pop_epoch == migrated_epoch
                && rem_h.zone.veh_count == 20
                && rem_h.zone.ped_count == 20
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "migrated Mirror Host did not converge to 20v/20p (got is_owner={} ep={} veh={} ped={})",
                rem_h.zone.is_owner,
                rem_h.zone.pop_epoch,
                rem_h.zone.veh_count,
                rem_h.zone.ped_count
            );
            thread::sleep(Duration::from_millis(30));
        }

        // 8. Disconnect & Reconnect: stop old Host client cleanly and spawn a brand-new Host client run
        //    on a new port with the same player name -> server evicts stale peer and delivers full population!
        host_stop.store(true, Relaxed);
        host_thread.join().unwrap();

        let host2_ipc_path = dir.join("HostReconnect.ipc");
        let mut host2 = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: SECRET.into(),
                name: "Host".into(),
                role: Protagonist::Primary,
                ipc_path: host2_ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: Some(15),
            },
            SimEndpoint(SocketAddr::from(([127, 0, 0, 1], 16103)), link.clone()),
            bind,
        )
        .unwrap();
        let host2_ipc = Ipc::open_existing(&host2_ipc_path).unwrap();
        let stop_ref = &stop;
        scope.spawn(move || host2.run(stop_ref));

        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            tick_locals(&host2_ipc, 0, 0);
            guest_ipc.write_pop_local(&pop_g);
            read_pop_remote_consistent(&host2_ipc, &mut rem_h);
            if host2_ipc.header().server_connected
                && rem_h.zone.solo == 0
                && rem_h.zone.is_owner == 0
                && rem_h.zone.veh_count == 20
                && rem_h.zone.ped_count == 20
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "reconnected Host did not restore 20v/20p population (conn={} veh={} ped={})",
                host2_ipc.header().server_connected,
                rem_h.zone.veh_count,
                rem_h.zone.ped_count
            );
            thread::sleep(Duration::from_millis(25));
        }

        // 9. Zero IPC queue drops & strict <= 1,050 B pop datagram MTU!
        assert_eq!(host_ipc.game_to_client().dropped(), 0);
        assert_eq!(host_ipc.client_to_game().dropped(), 0);
        assert_eq!(host2_ipc.game_to_client().dropped(), 0);
        assert_eq!(host2_ipc.client_to_game().dropped(), 0);
        assert_eq!(guest_ipc.game_to_client().dropped(), 0);
        assert_eq!(guest_ipc.client_to_game().dropped(), 0);
        let max_pop_dgram = link.lock().unwrap().max_pop_datagram_bytes;
        assert!(
            max_pop_dgram > 0 && max_pop_dgram <= MAX_POP_DATAGRAM_BYTES,
            "pop datagram exceeded safe MTU budget: {max_pop_dgram} B > {MAX_POP_DATAGRAM_BYTES} B"
        );
        eprintln!("[full-pop-140/72] max_pop_datagram={max_pop_dgram} B | all lifecycle checks PASSED");
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn real_two_client_above_192_96_320_160_and_full_pool_600_700_u16_counts_and_overflow() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("fullpop-600-700-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 40 ms RTT (20 ms one-way), 5 ms jitter, 1% packet loss.
    let link = Arc::new(Mutex::new(SimLink::new(20, 5, 100)));
    let (bind, mut srv, mut host, host_ipc, mut guest, guest_ipc) =
        spawn_pair_config(&dir, &link, 16200, 16201, 16202, PopProfile::Full, 45);
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        let _guard = StopGuard(&stop);
        scope.spawn(|| srv.run(&stop, Some(45)));
        scope.spawn(|| host.run(&stop));
        wait_client_connected(&host_ipc);
        scope.spawn(|| guest.run(&stop));

        let center = [300.0, 300.0, 25.0];
        let mut t_ms = 100u32;
        let mut tick_locals = || {
            t_ms = t_ms.wrapping_add(33);
            host_ipc.write_local(&make_local(center, t_ms, 0));
            guest_ipc.write_local(&make_local([center[0] + 4.0, center[1], center[2]], t_ms, 0));
            host_ipc.header_raw().ped_pool_pct.store(45, Relaxed);
            host_ipc.header_raw().veh_pool_pct.store(45, Relaxed);
            guest_ipc.header_raw().ped_pool_pct.store(45, Relaxed);
            guest_ipc.header_raw().veh_pool_pct.store(45, Relaxed);
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
        };

        let mut rem_h = RemotePopSnapshot::boxed_default();
        let mut rem_g = RemotePopSnapshot::boxed_default();
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            tick_locals();
            read_pop_remote_consistent(&host_ipc, &mut rem_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_h.zone.solo == 0 && rem_h.zone.is_owner == 1 && rem_g.zone.solo == 0 && rem_g.zone.is_owner == 0 {
                break;
            }
            assert!(Instant::now() < deadline, "zone assignment timed out");
            thread::sleep(Duration::from_millis(25));
        }

        // Phase A: Above 192/96 AND > 255 (`u16` counts without u8 wrap!): 320 peds + 160 vehicles!
        let mut pop_h = LocalPopSnapshot::boxed_default();
        let t_320 = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            tick_locals();
            fill_pop_snapshot(&mut pop_h, center, 320, 160, 10, 10, 0.5);
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_g.zone.ped_count == 320 && rem_g.zone.veh_count == 160 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "320/160 (>192/96 & >255) timed out: peds={} vehs={}",
                rem_g.zone.ped_count,
                rem_g.zone.veh_count
            );
            thread::sleep(Duration::from_millis(25));
        }
        let conv_320_ms = t_320.elapsed().as_millis();
        assert_eq!(guest_ipc.header().world_pop_peds_registered, 320);
        assert_eq!(guest_ipc.header().world_pop_vehs_registered, 160);
        // Verify nearest/priority ordering: first vehicle is Tier-0 Police closer than last vehicle!
        let d_first = (rem_g.vehs[0].pos[0] - center[0]).hypot(rem_g.vehs[0].pos[1] - center[1]);
        let d_last = (rem_g.vehs[159].pos[0] - center[0]).hypot(rem_g.vehs[159].pos[1] - center[1]);
        assert_eq!(rem_g.vehs[0].priority_tier, 0);
        assert!(d_first < d_last, "expected nearest/priority ordering on Mirror: first={d_first:.1} m last={d_last:.1} m");
        let json_320 = snapshot_json(&guest_ipc);
        assert!(json_320.contains("\"peds\":320") && json_320.contains("\"vehs\":160"));
        assert!(json_320.contains("\"world_pop_peds_registered\":320") && json_320.contains("\"world_pop_vehs_registered\":160"));

        // Phase B: Full Engine Pool scale — 600 peds + 700 vehicles (> 255 on BOTH!) with fragmented manifests!
        let t_600 = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            tick_locals();
            fill_pop_snapshot(&mut pop_h, center, 600, 700, 10, 10, 1.0);
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_g.zone.ped_count == 600 && rem_g.zone.veh_count == 700 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "full-pool 600/700 timed out: peds={} vehs={}",
                rem_g.zone.ped_count,
                rem_g.zone.veh_count
            );
            thread::sleep(Duration::from_millis(25));
        }
        let conv_600_ms = t_600.elapsed().as_millis();
        assert_eq!(guest_ipc.header().world_pop_peds_registered, 600);
        assert_eq!(guest_ipc.header().world_pop_vehs_registered, 700);
        // Unique net_ids across all 600 peds & 700 vehicles (zero duplicate or truncated u8 IDs).
        let uniq_peds: HashSet<u16> = rem_g.peds[..600].iter().map(|p| p.net_id).collect();
        let uniq_vehs: HashSet<u16> = rem_g.vehs[..700].iter().map(|v| v.net_id).collect();
        assert_eq!(uniq_peds.len(), 600);
        assert_eq!(uniq_vehs.len(), 700);

        // Hold steady for 2.6 s across fragmented 3-chunk ped + 4-chunk veh PopPresenceManifest cycles
        // and measure bounded steady-state server->mirror network rate (must never saturate!).
        let hold_start = Instant::now();
        let (srv_b0, srv_p0) = link.lock().unwrap().snapshot_traffic(bind);
        while hold_start.elapsed() < Duration::from_millis(2_600) {
            tick_locals();
            fill_pop_snapshot(&mut pop_h, center, 600, 700, 10, 10, 1.5);
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            assert_eq!(
                (rem_g.zone.ped_count, rem_g.zone.veh_count),
                (600, 700),
                "full-pool 600/700 must not drop entities across fragmented manifest cycle"
            );
            thread::sleep(Duration::from_millis(33));
        }
        let (srv_b1, srv_p1) = link.lock().unwrap().snapshot_traffic(bind);
        let hold_s = hold_start.elapsed().as_secs_f64();
        let full_kbps = ((srv_b1 - srv_b0) as f64 * 8.0) / (hold_s * 1000.0);
        let full_pps = (srv_p1 - srv_p0) as f64 / hold_s;
        assert!(
            full_kbps < 1_500.0,
            "full-pool 600/700 network rate exceeded bounded budget: {full_kbps:.1} kbps"
        );
        eprintln!(
            "[full-pop-pool] 320/160 conv={conv_320_ms} ms | 600/700 conv={conv_600_ms} ms | 600/700 steady_srv_tx={full_kbps:.1} kbps ({full_pps:.1} pkt/s)"
        );

        // Bulk chunked PopDespawn (> 128 IDs in one shot: -200 peds & -200 vehicles = 400 IDs across 4 chunks!).
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            tick_locals();
            fill_pop_snapshot(&mut pop_h, center, 400, 500, 10, 10, 2.0);
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_g.zone.ped_count == 400 && rem_g.zone.veh_count == 500 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "bulk 400-entity chunked PopDespawn timed out: peds={} vehs={}",
                rem_g.zone.ped_count,
                rem_g.zone.veh_count
            );
            thread::sleep(Duration::from_millis(25));
        }

        // Phase C: Measurable Census Capacity Overflow (`650 -> 640 + 10`, `780 -> 768 + 12`).
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            tick_locals();
            fill_pop_snapshot(&mut pop_h, center, 650, 780, 10, 10, 2.5);
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&host_ipc, &mut rem_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_h.telemetry.excl_census_overflow_peds == 10
                && rem_h.telemetry.excl_census_overflow_vehs == 12
                && host_ipc.header().world_pop_overflow_peds == 10
                && host_ipc.header().world_pop_overflow_vehs == 12
                && rem_g.zone.ped_count == MAX_POP_PEDS as u16
                && rem_g.zone.veh_count == MAX_POP_VEHS as u16
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "overflow census proof timed out: host_ov=({},{}) mirror=({},{})",
                host_ipc.header().world_pop_overflow_peds,
                host_ipc.header().world_pop_overflow_vehs,
                rem_g.zone.ped_count,
                rem_g.zone.veh_count
            );
            thread::sleep(Duration::from_millis(25));
        }
        let host_json = snapshot_json(&host_ipc);
        assert!(host_json.contains("\"world_pop_overflow_peds\":10"));
        assert!(host_json.contains("\"world_pop_overflow_vehs\":12"));
        assert!(host_json.contains("\"excl_census_overflow_peds\":10"));
        assert!(host_json.contains("\"excl_census_overflow_vehs\":12"));

        let max_pop_dgram = link.lock().unwrap().max_pop_datagram_bytes;
        assert!(
            max_pop_dgram <= MAX_POP_DATAGRAM_BYTES,
            "full-pool pop datagram exceeded safe MTU budget: {max_pop_dgram} B > {MAX_POP_DATAGRAM_BYTES} B"
        );
        assert_eq!(host_ipc.game_to_client().dropped(), 0);
        assert_eq!(guest_ipc.client_to_game().dropped(), 0);
        eprintln!("[full-pop-pool] max_pop_datagram={max_pop_dgram} B | 640p/768v + (10p/12v) overflow PASSED");
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cosmetic_reliable_lane_64_vehicle_looks_never_stalls_control_or_despawns() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("fullpop-cosmetic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 40 ms RTT (20 ms one-way), 0% loss so every paced cosmetic chunk finishes cleanly.
    let link = Arc::new(Mutex::new(SimLink::new(20, 4, 0)));
    let (_bind, mut srv, mut host, host_ipc, mut guest, guest_ipc) =
        spawn_pair_config(&dir, &link, 16300, 16301, 16302, PopProfile::Full, 30);
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        let _guard = StopGuard(&stop);
        scope.spawn(|| srv.run(&stop, Some(30)));
        scope.spawn(|| host.run(&stop));
        wait_client_connected(&host_ipc);
        scope.spawn(|| guest.run(&stop));

        let center = [100.0, 100.0, 15.0];
        let mut t_ms = 100u32;
        let mut tick_locals = || {
            t_ms = t_ms.wrapping_add(33);
            host_ipc.write_local(&make_local(center, t_ms, 0));
            guest_ipc.write_local(&make_local([center[0] + 5.0, center[1], center[2]], t_ms, 0));
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
        };

        let mut rem_g = RemotePopSnapshot::boxed_default();
        let mut pop_h = LocalPopSnapshot::boxed_default();
        fill_pop_snapshot(&mut pop_h, center, 10, 64, 4, 4, 0.0);

        // Wait for all 64 population vehicles to register on Mirror.
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            tick_locals();
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_g.zone.veh_count == 64 {
                break;
            }
            assert!(Instant::now() < deadline, "64 veh setup timed out: got {}", rem_g.zone.veh_count);
            thread::sleep(Duration::from_millis(25));
        }

        // Push 64 multi-chunk population vehicle appearances (`is_pop = 1`, 100 recipes each -> 2 chunks = 128 cosmetic chunks!)
        // in ONE burst into `host_ipc` (`VEH_LOOK_QUEUE_CAP = 64`).
        for i in 1u32..=64 {
            let mut slot = VehLookSlot {
                net_id: i,
                look_hash: 0x1000_0000 + i,
                is_pop: 1,
                mode: 1,
                count: 100,
                _pad0: 0,
                recipes: [0; coop_ipc::MAX_VEH_RECIPES],
            };
            for (r_idx, r) in slot.recipes[..100].iter_mut().enumerate() {
                *r = 0x5000_0000 + (i << 8) + r_idx as u32;
            }
            // SAFETY: sole producer of `veh_look_g2c` in test.
            assert!(
                unsafe { host_ipc.push_veh_look_to_client(&slot) },
                "64-slot veh_look_g2c must absorb 64 looks with zero drops (failed at #{i})"
            );
        }

        // Immediately inject control messages (Waypoint + 10 vehicle despawns) during the cosmetic storm!
        let ctrl_t0 = Instant::now();
        // SAFETY: sole producer of `host_ipc.game_to_client()` in test.
        assert!(unsafe {
            host_ipc
                .game_to_client()
                .push(IpcEvent::waypoint(1, true, [450.0, -120.0, 22.0]))
        });
        fill_pop_snapshot(&mut pop_h, center, 10, 54, 4, 4, 1.0);
        host_ipc.write_pop_local(&pop_h);

        let mut saw_waypoint = false;
        let mut saw_despawn_54 = false;
        let mut looks_received = HashSet::new();
        let deadline = Instant::now() + Duration::from_secs(16);
        while !(saw_waypoint && saw_despawn_54 && looks_received.len() >= 54) {
            tick_locals();
            host_ipc.write_pop_local(&pop_h);
            // SAFETY: sole consumer of `veh_look_c2g` in test.
            while let Some(look) = unsafe { guest_ipc.pop_veh_look_from_client() } {
                if look.is_pop != 0 && look.count == 100 {
                    looks_received.insert(look.look_hash);
                }
            }
            if !saw_waypoint {
                let cli_g = read_client_consistent(&guest_ipc);
                if cli_g.remotes.iter().any(|r| r.active != 0 && r.waypoint.get().is_some()) {
                    let wp_ms = ctrl_t0.elapsed().as_millis();
                    assert!(
                        wp_ms < 800,
                        "Waypoint stalled behind 128-chunk cosmetic storm: {wp_ms} ms"
                    );
                    saw_waypoint = true;
                }
            }
            if !saw_despawn_54 {
                read_pop_remote_consistent(&guest_ipc, &mut rem_g);
                if rem_g.zone.veh_count == 54 {
                    let dsp_ms = ctrl_t0.elapsed().as_millis();
                    assert!(
                        dsp_ms < 800,
                        "PopDespawn stalled behind 128-chunk cosmetic storm: {dsp_ms} ms"
                    );
                    saw_despawn_54 = true;
                }
            }
            assert!(
                Instant::now() < deadline,
                "cosmetic lane drain timed out: wp={saw_waypoint} despawn={saw_despawn_54} looks={}",
                looks_received.len()
            );
            thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(host_ipc.game_to_client().dropped(), 0);
        assert_eq!(guest_ipc.client_to_game().dropped(), 0);
        assert!(host_ipc.header().server_connected && guest_ipc.header().server_connected);
        eprintln!(
            "[full-pop-cosmetic] 64-look storm (128 chunks) drained {} looks cleanly with zero control stall",
            looks_received.len()
        );
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wan_20ms_and_250ms_loss_140_72_legacy_profiles_wire_v27_reject_and_beta2_anim_preserved() {
    // 1. WAN 20 ms RTT and 250 ms RTT (+ jitter & 2% loss) 140/72 convergence.
    for (tag, one_way_ms, jitter_ms, drop_every, base_port) in [
        ("20ms", 10u64, 2u64, 0u64, 16400u16),
        ("250ms-loss", 125u64, 25u64, 50u64, 16410u16),
    ] {
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("fullpop-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let link = Arc::new(Mutex::new(SimLink::new(one_way_ms, jitter_ms, drop_every)));
        let (_bind, mut srv, mut host, host_ipc, mut guest, guest_ipc) =
            spawn_pair_config(&dir, &link, base_port, base_port + 1, base_port + 2, PopProfile::Full, 20);
        let stop = AtomicBool::new(false);

        thread::scope(|scope| {
            let _guard = StopGuard(&stop);
            scope.spawn(|| srv.run(&stop, Some(20)));
            scope.spawn(|| host.run(&stop));
            wait_client_connected(&host_ipc);
            scope.spawn(|| guest.run(&stop));

            let center = [400.0, 400.0, 10.0];
            let mut pop_h = LocalPopSnapshot::boxed_default();
            fill_pop_snapshot(&mut pop_h, center, 140, 72, 6, 6, 0.0);
            let mut rem_g = RemotePopSnapshot::boxed_default();
            let mut anim_tx = SenderAnimTracker::new(55);
            let mut anim_seq = 0u32;
            let mut saw_beta2_anim = false;
            let mut t_ms = 100u32;

            let started = Instant::now();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                t_ms = t_ms.wrapping_add(33);
                host_ipc.write_local(&make_local(center, t_ms, pflag::CROUCH));
                guest_ipc.write_local(&make_local([center[0] + 4.0, center[1], center[2]], t_ms, 0));
                host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                host_ipc.write_pop_local(&pop_h);

                // Stream Beta.2 Option B `LocalAnimSlot` simultaneously with Full 140/72 population!
                let snap = anim_tx.step(
                    u64::from(t_ms),
                    &LocalAnimObservation {
                        stance_kind: ActionKind::Crouch,
                        ..LocalAnimObservation::default()
                    },
                );
                anim_seq = anim_seq.wrapping_add(1);
                let wire_anim = AnimWireSnapshot::from_snapshot(&snap);
                let lslot = wire_anim_to_local_slot(t_ms, anim_seq, &wire_anim);
                host_ipc.write_local_anim(&lslot);

                if let Some(rtbl) = guest_ipc.read_remote_anim()
                    && rtbl.slots.iter().any(|s| {
                        s.active_peer != 0
                            && s.is_valid()
                            && s.active_slice().iter().any(|a| a.kind == ActionKind::Crouch as u8)
                    })
                {
                    saw_beta2_anim = true;
                }

                read_pop_remote_consistent(&guest_ipc, &mut rem_g);
                if rem_g.zone.ped_count == 140 && rem_g.zone.veh_count == 72 && saw_beta2_anim {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "{tag}: timed out (peds={} vehs={} anim={saw_beta2_anim})",
                    rem_g.zone.ped_count,
                    rem_g.zone.veh_count
                );
                thread::sleep(Duration::from_millis(25));
            }
            let max_pop_dgram = link.lock().unwrap().max_pop_datagram_bytes;
            assert!(
                max_pop_dgram <= MAX_POP_DATAGRAM_BYTES,
                "{tag}: pop datagram exceeded safe MTU budget: {max_pop_dgram} B > {MAX_POP_DATAGRAM_BYTES} B"
            );
            eprintln!(
                "[full-pop-{tag}] 140p/72v + Beta.2 AnimWireSnapshot converged in {} ms (max_pop_dgram={max_pop_dgram} B)",
                started.elapsed().as_millis()
            );
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    // 2. Legacy `PopProfile::Light` (6 vehs / 12 peds) preserves exact legacy caps.
    {
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("fullpop-legacy-light-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let link = Arc::new(Mutex::new(SimLink::new(10, 0, 0)));
        let (_bind, mut srv, mut host, host_ipc, mut guest, guest_ipc) =
            spawn_pair_config(&dir, &link, 16420, 16421, 16422, PopProfile::Light, 15);
        let stop = AtomicBool::new(false);

        thread::scope(|scope| {
            let _guard = StopGuard(&stop);
            scope.spawn(|| srv.run(&stop, Some(15)));
            scope.spawn(|| host.run(&stop));
            wait_client_connected(&host_ipc);
            scope.spawn(|| guest.run(&stop));

            let center = [50.0, 50.0, 5.0];
            let mut pop_h = LocalPopSnapshot::boxed_default();
            fill_pop_snapshot(&mut pop_h, center, 40, 20, 2, 2, 0.0);
            let mut rem_g = RemotePopSnapshot::boxed_default();
            let mut t_ms = 100u32;

            let hold_end = Instant::now() + Duration::from_secs(3);
            let mut max_p = 0u16;
            let mut max_v = 0u16;
            while Instant::now() < hold_end {
                t_ms = t_ms.wrapping_add(33);
                host_ipc.write_local(&make_local(center, t_ms, 0));
                guest_ipc.write_local(&make_local([center[0] + 4.0, center[1], center[2]], t_ms, 0));
                host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                host_ipc.write_pop_local(&pop_h);
                read_pop_remote_consistent(&guest_ipc, &mut rem_g);
                max_p = max_p.max(rem_g.zone.ped_count);
                max_v = max_v.max(rem_g.zone.veh_count);
                thread::sleep(Duration::from_millis(30));
            }
            assert_eq!(rem_g.zone.profile, PopProfile::Light as u8);
            assert!(max_v > 0 && max_v <= 6, "Light profile must stay capped at <= 6 vehs, got {max_v}");
            assert!(max_p > 0 && max_p <= 12, "Light profile must stay capped at <= 12 peds, got {max_p}");
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3. Incompatible Wire `v27` Hello is rejected cleanly by Wire `v28` Server.
    {
        let key = Key::from_secret(SECRET);
        let legacy_hello = ReliableMsg::Hello {
            client_ver: VERSION.saturating_sub(1),
            name: "OldBeta2".into(),
            requested_role: Protagonist::Primary,
        };
        let frame = OutboundReliable {
            rel_seq: 1,
            ack: 0,
            ack_bits: 0,
            kind: legacy_hello.kind(),
            payload: encode_reliable_payload(&legacy_hello),
        };
        let mut wire_v27_pkt = seal_reliable(&key, 0, 99, 1, &frame);
        // Header byte 1 holds the wire version (`28`); rewrite to `27` to prove version gate rejects it.
        wire_v27_pkt[1] = VERSION - 1;
        assert_eq!(
            open_packet(&key, &wire_v27_pkt).unwrap_err(),
            coop_proto::PacketError::Open(coop_proto::OpenError::Version(VERSION - 1))
        );

        // And a v28-framed Hello carrying `client_ver = 27` gets an explicit `Refuse { reason: BadVersion }`!
        let link = Arc::new(Mutex::new(SimLink::new(5, 0, 0)));
        let srv_ep = SimEndpoint(SocketAddr::from(([127, 0, 0, 1], 16430)), link.clone());
        let bad_ep = SimEndpoint(SocketAddr::from(([127, 0, 0, 1], 16431)), link.clone());
        let bind = srv_ep.0;
        let mut srv = Server::with_transport(
            &ServerConfig {
                bind,
                secret: SECRET.into(),
                max_players: 2,
                clock_hour: 12,
                clock_min: 0,
                clock_scale: 1.0,
                weather: "CLEAR".into(),
                pop_profile: PopProfile::Full,
                log_path: None,
            },
            srv_ep,
            bind,
        )
        .unwrap();
        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            let _guard = StopGuard(&stop);
            scope.spawn(|| srv.run(&stop, Some(5)));
            let framed_bad_ver = seal_reliable(&key, 0, 101, 1, &frame);
            bad_ep.send_to(&framed_bad_ver, bind).unwrap();
            let mut buf = [0u8; 2048];
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut refused = false;
            while Instant::now() < deadline {
                if let Ok((n, _)) = bad_ep.recv_from(&mut buf)
                    && let Ok((_, Packet::Reliable { msg: ReliableMsg::Refuse { reason: RefuseReason::BadVersion }, .. })) =
                        open_packet(&key, &buf[..n])
                {
                    refused = true;
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            assert!(refused, "Wire v28 server must refuse client_ver=27 Hello with RefuseReason::BadVersion");
        });
    }
}

#[test]
fn full_640_768_exact_limits_id_overflow_ttl_and_identity_reregistration() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("fullpop-640-768-id-ttl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 30 ms RTT (15 ms one-way), 4 ms jitter, 1% loss.
    let link = Arc::new(Mutex::new(SimLink::new(15, 4, 100)));
    let (_bind, mut srv, mut host, host_ipc, mut guest, guest_ipc) =
        spawn_pair_config(&dir, &link, 16500, 16501, 16502, PopProfile::Full, 45);
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        let _guard = StopGuard(&stop);
        scope.spawn(|| srv.run(&stop, Some(45)));
        scope.spawn(|| host.run(&stop));
        wait_client_connected(&host_ipc);
        scope.spawn(|| guest.run(&stop));

        let center = [260.0, 260.0, 18.0];
        let mut t_ms = 100u32;
        let mut tick_locals = || {
            t_ms = t_ms.wrapping_add(33);
            host_ipc.write_local(&make_local(center, t_ms, 0));
            guest_ipc.write_local(&make_local([center[0] + 4.0, center[1], center[2]], t_ms, 0));
            host_ipc.header_raw().ped_pool_pct.store(40, Relaxed);
            host_ipc.header_raw().veh_pool_pct.store(40, Relaxed);
            guest_ipc.header_raw().ped_pool_pct.store(40, Relaxed);
            guest_ipc.header_raw().veh_pool_pct.store(40, Relaxed);
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
        };

        let mut rem_h = RemotePopSnapshot::boxed_default();
        let mut rem_g = RemotePopSnapshot::boxed_default();
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            tick_locals();
            read_pop_remote_consistent(&host_ipc, &mut rem_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_h.zone.solo == 0 && rem_h.zone.is_owner == 1 && rem_g.zone.solo == 0 && rem_g.zone.is_owner == 0 {
                break;
            }
            assert!(Instant::now() < deadline, "zone assignment timed out");
            thread::sleep(Duration::from_millis(25));
        }

        // 1. Exact full hard limits: 640 peds (IDs 1..=640) + 768 vehicles using high u16 IDs up to u16::MAX (64_768..=65_535)!
        //    Also verify out-of-range `ped_count = 650` / `veh_count = 780` clamp safely without panic or truncation.
        let mut pop_h = LocalPopSnapshot::boxed_default();
        fill_pop_snapshot(&mut pop_h, center, MAX_POP_PEDS, MAX_POP_VEHS, 10, 10, 0.2);
        // Remap vehicle local IDs to exact u16 upper boundary `64_768..=65_535` (including `u16::MAX = 65_535`!)
        // and update seated ped `veh_net_id` links to match!
        for i in 0..MAX_POP_VEHS {
            pop_h.vehs[i].net_id = (u16::MAX - (MAX_POP_VEHS as u16 - 1)) + i as u16;
        }
        assert_eq!(pop_h.vehs[MAX_POP_VEHS - 1].net_id, u16::MAX);
        for i in 0..MAX_POP_PEDS {
            if pop_h.peds[i].veh_net_id != 0 {
                let v_idx = (pop_h.peds[i].veh_net_id as usize) - 1;
                pop_h.peds[i].veh_net_id = u32::from(pop_h.vehs[v_idx].net_id);
            }
        }
        // Deliberately write > MAX counts into header to verify client clamps safely to 640/768.
        pop_h.ped_count = 650;
        pop_h.veh_count = 780;
        pop_h.telemetry.excl_census_overflow_peds = 10;
        pop_h.telemetry.excl_census_overflow_vehs = 12;

        let t0 = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(14);
        loop {
            tick_locals();
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_g.zone.ped_count == MAX_POP_PEDS as u16 && rem_g.zone.veh_count == MAX_POP_VEHS as u16 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "640/768 exact limit timed out: peds={} vehs={}",
                rem_g.zone.ped_count,
                rem_g.zone.veh_count
            );
            thread::sleep(Duration::from_millis(25));
        }
        let conv_640_768_ms = t0.elapsed().as_millis();
        let uniq_p: HashSet<u16> = rem_g.peds[..MAX_POP_PEDS].iter().map(|p| p.net_id).collect();
        let uniq_v: HashSet<u16> = rem_g.vehs[..MAX_POP_VEHS].iter().map(|v| v.net_id).collect();
        assert_eq!(uniq_p.len(), MAX_POP_PEDS);
        assert_eq!(uniq_v.len(), MAX_POP_VEHS);
        assert!(!uniq_p.contains(&0) && !uniq_v.contains(&0));
        assert_eq!(guest_ipc.header().world_pop_peds_registered, MAX_POP_PEDS as u16);
        assert_eq!(guest_ipc.header().world_pop_vehs_registered, MAX_POP_VEHS as u16);
        assert_eq!(host_ipc.header().world_pop_overflow_peds, 10);
        assert_eq!(host_ipc.header().world_pop_overflow_vehs, 12);
        let json = snapshot_json(&guest_ipc);
        assert!(json.contains("\"peds\":640") && json.contains("\"vehs\":768"));

        // 2. Malformed input resilience: `net_id == 0` and duplicate `net_id` slots in `LocalPopSnapshot`
        //    must be ignored/deduplicated without inflating Mirror counts or creating duplicates!
        pop_h.clear_in_place();
        fill_pop_snapshot(&mut pop_h, center, 40, 40, 4, 4, 1.0);
        // Append invalid `net_id = 0` and duplicate `net_id = 1` at slots 40..42.
        pop_h.vehs[40] = PopVehSlot { active: 1, net_id: 0, model_hash: MODEL_SEDAN, pos: center, ..PopVehSlot::default() };
        pop_h.vehs[41] = pop_h.vehs[0]; // duplicate net_id = 1
        pop_h.veh_count = 42;
        pop_h.peds[40] = PopPedSlot { active: 1, net_id: 0, model_hash: MODEL_PED_A, pos: center, ..PopPedSlot::default() };
        pop_h.peds[41] = pop_h.peds[0]; // duplicate net_id = 1
        pop_h.ped_count = 42;
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            tick_locals();
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_g.zone.ped_count == 40 && rem_g.zone.veh_count == 40 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "malformed/dedup shrink to 40/40 timed out: peds={} vehs={}",
                rem_g.zone.ped_count,
                rem_g.zone.veh_count
            );
            thread::sleep(Duration::from_millis(25));
        }

        // 3. Identity Re-registration via `entity_gen` ABA + `u16::MAX -> 1` wrap!
        //    Recycle local vehicle IDs 1..=20 with `entity_gen = u16::MAX` & `MODEL_POLICE`,
        //    and local ped IDs 1..=20 with `entity_gen = u16::MAX` & `MODEL_PED_COP`.
        fill_pop_snapshot(&mut pop_h, center, 40, 40, 4, 4, 1.5);
        for i in 0..20 {
            pop_h.vehs[i].entity_gen = u16::MAX;
            pop_h.vehs[i].model_hash = MODEL_POLICE;
            pop_h.vehs[i].kind = PopVehKind::Police as u8;
            pop_h.peds[i].entity_gen = u16::MAX;
            pop_h.peds[i].model_hash = MODEL_PED_COP;
            pop_h.peds[i].kind = PopPedKind::Police as u8;
        }
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            tick_locals();
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            let v_max = rem_g.vehs[..usize::from(rem_g.zone.veh_count)]
                .iter()
                .filter(|v| v.entity_gen == u16::MAX && v.model_hash == MODEL_POLICE)
                .count();
            let p_max = rem_g.peds[..usize::from(rem_g.zone.ped_count)]
                .iter()
                .filter(|p| p.entity_gen == u16::MAX && p.model_hash == MODEL_PED_COP)
                .count();
            if rem_g.zone.veh_count == 40 && rem_g.zone.ped_count == 40 && v_max == 20 && p_max == 20 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "entity_gen=u16::MAX re-registration timed out: vehs={} (gen_max={v_max}) peds={} (gen_max={p_max})",
                rem_g.zone.veh_count,
                rem_g.zone.ped_count
            );
            thread::sleep(Duration::from_millis(25));
        }

        // Now wrap `entity_gen: u16::MAX -> 1` with fresh `MODEL_SEDAN` / `MODEL_PED_A`!
        for i in 0..20 {
            pop_h.vehs[i].entity_gen = 1;
            pop_h.vehs[i].model_hash = MODEL_SEDAN;
            pop_h.vehs[i].kind = PopVehKind::Ambient as u8;
            pop_h.peds[i].entity_gen = 1;
            pop_h.peds[i].model_hash = MODEL_PED_A;
            pop_h.peds[i].kind = PopPedKind::Ambient as u8;
        }
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            tick_locals();
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            let v_wrapped = rem_g.vehs[..usize::from(rem_g.zone.veh_count)]
                .iter()
                .filter(|v| v.entity_gen == 1 && v.model_hash == MODEL_SEDAN)
                .count();
            let p_wrapped = rem_g.peds[..usize::from(rem_g.zone.ped_count)]
                .iter()
                .filter(|p| p.entity_gen == 1 && p.model_hash == MODEL_PED_A)
                .count();
            if rem_g.zone.veh_count == 40 && rem_g.zone.ped_count == 40 && v_wrapped >= 20 && p_wrapped >= 20 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "entity_gen u16::MAX->1 wrap timed out: vehs={} (wrapped={v_wrapped}) peds={} (wrapped={p_wrapped})",
                rem_g.zone.veh_count,
                rem_g.zone.ped_count
            );
            thread::sleep(Duration::from_millis(25));
        }

        // 4. Explicit Despawn -> Immediate Re-registration of the EXACT same local IDs (`1..=10`) inside tombstone TTL!
        let mut pop_30 = LocalPopSnapshot::boxed_default();
        for i in 10..40 {
            pop_30.vehs[i - 10] = pop_h.vehs[i];
            pop_30.peds[i - 10] = pop_h.peds[i];
            if pop_30.peds[i - 10].veh_net_id <= 10 {
                pop_30.peds[i - 10].veh_net_id = 0;
                pop_30.peds[i - 10].flags &= !pop_pflag::IN_VEH;
            }
        }
        pop_30.veh_count = 30;
        pop_30.ped_count = 30;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            tick_locals();
            host_ipc.write_pop_local(&pop_30);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_g.zone.veh_count == 30 && rem_g.zone.ped_count == 30 {
                break;
            }
            assert!(Instant::now() < deadline, "explicit despawn of local IDs 1..=10 timed out");
            thread::sleep(Duration::from_millis(25));
        }

        // Immediately re-register local IDs `1..=10` with `entity_gen = 3` (well inside 40s/50s tombstone TTL!).
        for i in 0..10 {
            pop_h.vehs[i].entity_gen = 3;
            pop_h.peds[i].entity_gen = 3;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            tick_locals();
            host_ipc.write_pop_local(&pop_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            let v_gen3 = rem_g.vehs[..usize::from(rem_g.zone.veh_count)]
                .iter()
                .filter(|v| v.entity_gen == 3)
                .count();
            let p_gen3 = rem_g.peds[..usize::from(rem_g.zone.ped_count)]
                .iter()
                .filter(|p| p.entity_gen == 3)
                .count();
            if rem_g.zone.veh_count == 40 && rem_g.zone.ped_count == 40 && v_gen3 == 10 && p_gen3 == 10 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "immediate re-registration of local IDs 1..=10 timed out: veh={} (g3={v_gen3}) ped={} (g3={p_gen3})",
                rem_g.zone.veh_count,
                rem_g.zone.ped_count
            );
            thread::sleep(Duration::from_millis(25));
        }

        let max_pop_dgram = link.lock().unwrap().max_pop_datagram_bytes;
        assert!(max_pop_dgram <= MAX_POP_DATAGRAM_BYTES);
        assert_eq!(host_ipc.game_to_client().dropped(), 0);
        assert_eq!(guest_ipc.client_to_game().dropped(), 0);
        eprintln!(
            "[full-pop-640/768-id-ttl] exact 640p/768v (u16::MAX IDs) conv={conv_640_768_ms} ms | malform dedup + entity_gen u16::MAX->1 wrap + immediate rereg PASSED (max_pop_dgram={max_pop_dgram} B)"
        );
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sustained_full_pop_140_72_wan_churn_handover_and_bandwidth_profile() {
    let soak_secs: u64 = std::env::var("COOP_FULL_POP_SOAK_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&s| s >= 12)
        .unwrap_or(18);

    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("fullpop-soak-140-72-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Realistic lossy WAN link: 120 ms RTT (60 ms one-way), 18 ms jitter, 2% packet loss.
    let link = Arc::new(Mutex::new(SimLink::new(60, 18, 50)));
    let srv_port = 16600u16;
    let host_port = 16601u16;
    let guest_port = 16602u16;
    let duration_cap = soak_secs + 25;
    let (bind, mut srv, mut host, host_ipc, mut guest, guest_ipc) = spawn_pair_config(
        &dir,
        &link,
        srv_port,
        host_port,
        guest_port,
        PopProfile::Full,
        duration_cap,
    );
    let host_addr = SocketAddr::from(([127, 0, 0, 1], host_port));
    let guest_addr = SocketAddr::from(([127, 0, 0, 1], guest_port));
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        let _guard = StopGuard(&stop);
        scope.spawn(|| srv.run(&stop, Some(duration_cap)));
        scope.spawn(|| host.run(&stop));
        scope.spawn(|| guest.run(&stop));

        let center = [200.0, 200.0, 20.0];
        let mut t_ms = 100u32;
        let write_both_locals = |t_ms: u32, h_flags: u16, g_flags: u16| {
            host_ipc.write_local(&make_local(center, t_ms, h_flags));
            guest_ipc.write_local(&make_local([center[0] + 6.0, center[1], center[2]], t_ms, g_flags));
            host_ipc.header_raw().ped_pool_pct.store(36, Relaxed);
            host_ipc.header_raw().veh_pool_pct.store(34, Relaxed);
            guest_ipc.header_raw().ped_pool_pct.store(38, Relaxed);
            guest_ipc.header_raw().veh_pool_pct.store(36, Relaxed);
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
        };

        let mut rem_h = RemotePopSnapshot::boxed_default();
        let mut rem_g = RemotePopSnapshot::boxed_default();
        let mut host_is_owner;
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            t_ms = t_ms.wrapping_add(33);
            write_both_locals(t_ms, 0, 0);
            read_pop_remote_consistent(&host_ipc, &mut rem_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_h.zone.solo == 0
                && rem_g.zone.solo == 0
                && rem_h.zone.profile == PopProfile::Full as u8
                && rem_g.zone.profile == PopProfile::Full as u8
                && (rem_h.zone.is_owner ^ rem_g.zone.is_owner) == 1
            {
                host_is_owner = rem_h.zone.is_owner == 1;
                break;
            }
            assert!(Instant::now() < deadline, "sustained Full soak zone setup timed out");
            thread::sleep(Duration::from_millis(25));
        }

        // Helper building 140 peds (110 persistent anchors + 30 rotating churn) +
        // 72 vehicles (54 persistent anchors + 18 rotating churn) with advancing wave IDs & gens!
        let build_wave = |dst: &mut LocalPopSnapshot, wave: u32, sim_s: f32| {
            fill_pop_snapshot(dst, center, 140, 72, 8, 8, sim_s);
            let churn_base_v = 1_000u16.wrapping_add(((wave % 2000) as u16).wrapping_mul(20));
            let churn_base_p = 1_000u16.wrapping_add(((wave % 2000) as u16).wrapping_mul(32));
            let gen_val = ((wave % 60_000) as u16).saturating_add(1);
            for i in 54..72 {
                dst.vehs[i].net_id = churn_base_v.wrapping_add((i - 54) as u16).max(1);
                dst.vehs[i].entity_gen = gen_val;
            }
            for i in 110..140 {
                dst.peds[i].net_id = churn_base_p.wrapping_add((i - 110) as u16).max(1);
                dst.peds[i].entity_gen = gen_val;
                dst.peds[i].veh_net_id = 0;
                dst.peds[i].flags &= !pop_pflag::IN_VEH;
            }
        };

        // Initial 140/72 convergence before starting bandwidth & continuity timer.
        let mut owner_pop = LocalPopSnapshot::boxed_default();
        build_wave(&mut owner_pop, 0, 0.0);
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            t_ms = t_ms.wrapping_add(33);
            write_both_locals(t_ms, 0, 0);
            if host_is_owner {
                host_ipc.write_pop_local(&owner_pop);
                read_pop_remote_consistent(&guest_ipc, &mut rem_g);
                if rem_g.zone.ped_count == 140 && rem_g.zone.veh_count == 72 {
                    break;
                }
            } else {
                guest_ipc.write_pop_local(&owner_pop);
                read_pop_remote_consistent(&host_ipc, &mut rem_h);
                if rem_h.zone.ped_count == 140 && rem_h.zone.veh_count == 72 {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "initial 140/72 convergence timed out");
            thread::sleep(Duration::from_millis(25));
        }

        let soak_start = Instant::now();
        let mut last_sec_at = Instant::now();
        let (mut prev_srv_b, mut prev_srv_p) = link.lock().unwrap().snapshot_traffic(bind);
        let (mut prev_h_b, _) = link.lock().unwrap().snapshot_traffic(host_addr);
        let (mut prev_g_b, _) = link.lock().unwrap().snapshot_traffic(guest_addr);
        let total_srv_b0 = prev_srv_b;
        let total_cli_b0 = prev_h_b + prev_g_b;

        let mut peak_srv_kbps = 0.0_f64;
        let mut peak_cli_kbps = 0.0_f64;
        let mut peak_srv_pps = 0.0_f64;
        let mut sec_samples = 0u64;
        let mut steady_ticks = 0u64;
        let mut min_steady_peds = u16::MAX;
        let mut min_steady_vehs = u16::MAX;
        let mut handovers_completed = 0u32;
        let mut waves_cycled = 0u32;
        let mut looks_injected = 0u32;

        // Owner tracking: `host_is_owner` tracks whichever peer currently holds the cell.
        let mut next_handover_s = if soak_secs >= 24 { 15.0_f32 } else { 8.0_f32 };
        let handover_period_s = if soak_secs >= 24 { 18.0_f32 } else { 10.0_f32 };
        let mut pausing_until_s = -1.0_f32;
        let mut settled_after_s = 0.0_f32;
        let mut last_wave = 0u32;
        let mut last_epoch = if host_is_owner { rem_g.zone.pop_epoch } else { rem_h.zone.pop_epoch };

        while soak_start.elapsed() < Duration::from_secs(soak_secs) {
            let sim_s = soak_start.elapsed().as_secs_f32();
            t_ms = t_ms.wrapping_add(33);

            // Trigger periodic authority handover (`Host <-> Guest`) via active Owner pause.
            if sim_s >= next_handover_s && pausing_until_s < 0.0 {
                pausing_until_s = sim_s + 2.2;
                next_handover_s = sim_s + handover_period_s;
            }
            let h_flags = if host_is_owner && sim_s < pausing_until_s { pflag::PAUSED } else { 0 };
            let g_flags = if !host_is_owner && sim_s < pausing_until_s { pflag::PAUSED } else { 0 };
            write_both_locals(t_ms, h_flags, g_flags);

            // Detect real Server zone authority handover and switch active publisher cleanly!
            read_pop_remote_consistent(&host_ipc, &mut rem_h);
            read_pop_remote_consistent(&guest_ipc, &mut rem_g);
            if rem_h.zone.is_owner == 1 && !host_is_owner && rem_h.zone.pop_epoch > last_epoch {
                host_is_owner = true;
                last_epoch = rem_h.zone.pop_epoch;
                handovers_completed += 1;
                pausing_until_s = -1.0;
                settled_after_s = sim_s + 4.0;
            } else if rem_g.zone.is_owner == 1 && host_is_owner && rem_g.zone.pop_epoch > last_epoch {
                host_is_owner = false;
                last_epoch = rem_g.zone.pop_epoch;
                handovers_completed += 1;
                pausing_until_s = -1.0;
                settled_after_s = sim_s + 4.0;
            }

            // Continuous entity churn every 3.0 s (`30` peds + `18` vehicles rotated).
            let wave = (sim_s / 3.0) as u32;
            if wave > last_wave {
                last_wave = wave;
                waves_cycled += 1;
                settled_after_s = settled_after_s.max(sim_s + 1.5);
                // Also inject a multi-chunk cosmetic look on the active Owner during churn.
                let active_ipc = if host_is_owner { &host_ipc } else { &guest_ipc };
                let look = VehLookSlot {
                    net_id: 1 + (wave % 16),
                    look_hash: 0x3000_0000 + wave,
                    is_pop: 1,
                    mode: 1,
                    count: 80,
                    _pad0: 0,
                    recipes: [0x1234_5678; coop_ipc::MAX_VEH_RECIPES],
                };
                // SAFETY: sole producer of `veh_look_g2c` for active owner in test.
                let _ = unsafe { active_ipc.push_veh_look_to_client(&look) };
                looks_injected += 1;
            }
            build_wave(&mut owner_pop, wave, sim_s);
            if host_is_owner {
                host_ipc.write_pop_local(&owner_pop);
            } else {
                guest_ipc.write_pop_local(&owner_pop);
            }
            // Drain incoming events & looks just like the live DLL script thread does.
            // SAFETY: sole consumer of `client_to_game` and `veh_look_c2g` in test.
            while unsafe { host_ipc.client_to_game().pop() }.is_some() {}
            while unsafe { guest_ipc.client_to_game().pop() }.is_some() {}
            while unsafe { host_ipc.pop_veh_look_from_client() }.is_some() {}
            while unsafe { guest_ipc.pop_veh_look_from_client() }.is_some() {}

            // Strict per-tick invariants on Mirror:
            // 1. Both peers stay connected.
            assert!(host_ipc.header().server_connected, "Host disconnected at t={sim_s:.1}s");
            assert!(guest_ipc.header().server_connected, "Guest disconnected at t={sim_s:.1}s");

            // 2. Zero duplicates & zero net_id == 0 on active Mirror snapshot!
            let mirror = if host_is_owner { &*rem_g } else { &*rem_h };
            let pc = usize::from(mirror.zone.ped_count);
            let vc = usize::from(mirror.zone.veh_count);
            assert!(pc <= MAX_POP_PEDS && vc <= MAX_POP_VEHS);
            let mut seen_p = HashSet::with_capacity(pc);
            for p in &mirror.peds[..pc] {
                assert_ne!(p.net_id, 0, "zero ped net_id at t={sim_s:.1}s");
                assert!(seen_p.insert(p.net_id), "duplicate ped net_id {} at t={sim_s:.1}s", p.net_id);
            }
            let mut seen_v = HashSet::with_capacity(vc);
            for v in &mirror.vehs[..vc] {
                assert_ne!(v.net_id, 0, "zero veh net_id at t={sim_s:.1}s");
                assert!(seen_v.insert(v.net_id), "duplicate veh net_id {} at t={sim_s:.1}s", v.net_id);
            }

            // 3. Continuity check in settled windows (outside brief handover/churn transition):
            //    ALL 110 persistent peds & 54 persistent vehicles (and converged 140/72) must be intact!
            if sim_s >= settled_after_s && pausing_until_s < 0.0 && mirror.zone.is_owner == 0 && mirror.zone.solo == 0 {
                steady_ticks += 1;
                min_steady_peds = min_steady_peds.min(mirror.zone.ped_count);
                min_steady_vehs = min_steady_vehs.min(mirror.zone.veh_count);
                assert!(
                    mirror.zone.ped_count >= 110 && mirror.zone.veh_count >= 54,
                    "continuity drop at t={sim_s:.1}s: got peds={} vehs={} (expected >= 110/54 persistent)",
                    mirror.zone.ped_count,
                    mirror.zone.veh_count
                );
                assert_eq!(
                    mirror.telemetry.despawn_manifest_expired_total, 0,
                    "unexpected manifest/orphan expiration during steady Full soak at t={sim_s:.1}s"
                );
            }

            // 4. Per-second real bandwidth & packet-rate sampling.
            if last_sec_at.elapsed() >= Duration::from_secs(1) {
                let dt = last_sec_at.elapsed().as_secs_f64();
                let (sb, sp, hb, gb) = {
                    let l = link.lock().unwrap();
                    let (sb, sp) = l.snapshot_traffic(bind);
                    let (hb, _) = l.snapshot_traffic(host_addr);
                    let (gb, _) = l.snapshot_traffic(guest_addr);
                    (sb, sp, hb, gb)
                };
                let srv_kbps = ((sb - prev_srv_b) as f64 * 8.0) / (dt * 1000.0);
                let cli_kbps = (((hb + gb) - (prev_h_b + prev_g_b)) as f64 * 8.0) / (dt * 1000.0);
                let srv_pps = (sp - prev_srv_p) as f64 / dt;
                peak_srv_kbps = peak_srv_kbps.max(srv_kbps);
                peak_cli_kbps = peak_cli_kbps.max(cli_kbps);
                peak_srv_pps = peak_srv_pps.max(srv_pps);
                prev_srv_b = sb;
                prev_srv_p = sp;
                prev_h_b = hb;
                prev_g_b = gb;
                sec_samples += 1;
                last_sec_at = Instant::now();
            }

            thread::sleep(Duration::from_millis(33));
        }

        let total_s = soak_start.elapsed().as_secs_f64();
        let (end_srv_b, end_h_b, end_g_b, max_pop_dgram, max_all_dgram, total_dropped_pkts) = {
            let l = link.lock().unwrap();
            let (sb, _) = l.snapshot_traffic(bind);
            let (hb, _) = l.snapshot_traffic(host_addr);
            let (gb, _) = l.snapshot_traffic(guest_addr);
            (sb, hb, gb, l.max_pop_datagram_bytes, l.max_datagram_bytes, l.dropped)
        };
        let avg_srv_kbps = ((end_srv_b - total_srv_b0) as f64 * 8.0) / (total_s * 1000.0);
        let avg_cli_kbps = (((end_h_b + end_g_b) - total_cli_b0) as f64 * 8.0) / (total_s * 1000.0);

        assert!(handovers_completed >= 1, "must execute >= 1 live authority handover during soak");
        assert!(waves_cycled >= 4, "must execute >= 4 entity churn waves during soak");
        assert!(steady_ticks >= 30, "must accumulate steady-state continuity samples");
        assert!(max_pop_dgram <= MAX_POP_DATAGRAM_BYTES, "max_pop_dgram={max_pop_dgram} > {MAX_POP_DATAGRAM_BYTES}");
        assert!(max_all_dgram <= 1_200, "max_all_dgram={max_all_dgram} > 1200");
        assert!(avg_srv_kbps < 550.0, "average server TX exceeded Full budget: {avg_srv_kbps:.1} kbps");
        assert!(peak_srv_kbps < 1_050.0, "peak 1s server TX exceeded bounded burst: {peak_srv_kbps:.1} kbps");
        assert_eq!(host_ipc.game_to_client().dropped(), 0);
        assert_eq!(host_ipc.client_to_game().dropped(), 0);
        assert_eq!(guest_ipc.game_to_client().dropped(), 0);
        assert_eq!(guest_ipc.client_to_game().dropped(), 0);

        eprintln!(
            "[full-pop-soak-140/72] dur={total_s:.1}s samples={sec_samples} waves={waves_cycled} handovers={handovers_completed} looks={looks_injected} dropped_wan_pkts={total_dropped_pkts} | srv_tx avg={avg_srv_kbps:.1} kbps peak_1s={peak_srv_kbps:.1} kbps (peak_pps={peak_srv_pps:.1}) | cli_tx avg={avg_cli_kbps:.1} kbps peak_1s={peak_cli_kbps:.1} kbps | min_steady=({min_steady_peds}p/{min_steady_vehs}v) | max_pop_dgram={max_pop_dgram} B max_all_dgram={max_all_dgram} B | ipc_drops=0"
        );
    });

    let _ = std::fs::remove_dir_all(&dir);
}
