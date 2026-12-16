//! Real end-to-end Option B (`Wire v27` / `IPC v26` `LARPC26`, `75_584` B)
//! `Server` + 2 `Client` + `Ipc` animation synchronization tests over
//! deterministic in-memory `Datagram` links (`20 / 120 / 250 ms` RTT, jitter,
//! packet loss, reordering, delayed `PlayerJoined`, overlapping brief actions,
//! simultaneous multi-layer hashes, late join, reconnect, sender epoch restart,
//! Fallback A when `LocalAnimSlot.valid == 0`, and clean rejection of Wire `v26`).
//! Zero host sockets, zero game launch, zero save touches.

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use coop_client::client::{
    Client, ClientConfig, remote_anim_slot_to_wire, wire_anim_to_local_slot,
};
use coop_client::inspect::snapshot_json;
use coop_ipc::{Ipc, LocalAnimSlot, LocalSnapshot, RemoteAnimTable, TaskSigSlot};
use coop_proto::anim::{
    ActionKind, AnimLayer, AnimWireSnapshot, LayerCommand, LocalAnimObservation,
    ReceiverAnimReconciler, SenderAnimTracker, TASK_AIM_FIRE_ID, TASK_MELEE_ACTION_ID,
    TASK_MELEE_COMBAT_ID, TASK_RELOAD_ID, TASK_SCENARIO_ID, snap_flag,
};
use coop_proto::transport::Datagram;
use coop_proto::{
    Key, OutboundReliable, Packet, PlayerState, PopProfile, Protagonist, RefuseReason,
    ReliableMsg, TaskSig, encode_reliable_payload, mflag, open_packet, pflag, seal_reliable,
};
use coop_server::server::{
    SNAPSHOT_TRANSIENT_EXPIRY_MS, Server, ServerConfig, sanitize_cached_player_state_for_snapshot,
};

const fn joaat(text: &str) -> u32 {
    let bytes = text.as_bytes();
    let mut h: u32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        h = h.wrapping_add(bytes[i].to_ascii_lowercase() as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
        i += 1;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

const VERIFIED_PISTOL: u32 = 0x362c_337e;
const VERIFIED_MELEE_HASH: u32 = 0x1368_4847;
const VERIFIED_SMOKING_HASH: u32 = joaat("world_human_smoking");
const TEST_CLIPSET_HASH: u32 = 0x1122_3344;

struct QueuedPacket {
    from: SocketAddr,
    to: SocketAddr,
    due: Instant,
    bytes: Vec<u8>,
}

struct SimLink {
    one_way_ms: u64,
    jitter_ms: u64,
    drop_every: u64,
    delay_player_joined_ms: u64,
    isolated: Option<SocketAddr>,
    count: u64,
    dropped: u64,
    pending: Vec<QueuedPacket>,
}

impl SimLink {
    fn new(one_way_ms: u64, jitter_ms: u64, drop_every: u64, delay_player_joined_ms: u64) -> Self {
        Self {
            one_way_ms,
            jitter_ms,
            drop_every,
            delay_player_joined_ms,
            isolated: None,
            count: 0,
            dropped: 0,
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
        let mut delay_ms = link.one_way_ms + jitter;
        if link.delay_player_joined_ms > 0
            && let Ok((_, Packet::Reliable { msg: ReliableMsg::PlayerJoined { .. }, .. })) =
                open_packet(&Key::from_secret("anim-test"), bytes)
        {
            delay_ms += link.delay_player_joined_ms;
        }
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

fn read_client_consistent(ipc: &Ipc) -> coop_ipc::ClientState {
    for _ in 0..256 {
        if let Some(c) = ipc.read_client() {
            return c;
        }
        thread::yield_now();
    }
    panic!("timed out reading consistent ClientState");
}

fn read_remote_anim_consistent(ipc: &Ipc) -> RemoteAnimTable {
    for _ in 0..256 {
        if let Some(a) = ipc.read_remote_anim() {
            return a;
        }
        thread::yield_now();
    }
    panic!("timed out reading consistent RemoteAnimTable");
}

fn task_slot(ids: &[u16]) -> TaskSigSlot {
    let mut slot = TaskSigSlot { len: ids.len().min(coop_ipc::MAX_TASK_SIG) as u8, ..TaskSigSlot::default() };
    for (dst, &src) in slot.ids.iter_mut().zip(ids.iter()) {
        *dst = src;
    }
    slot
}

#[test]
fn server_snapshot_sanitizer_strips_expired_transients_and_ages_option_b_anim() {
    let mut tx = SenderAnimTracker::new(5);
    let snap = tx.step(
        1_000,
        &LocalAnimObservation {
            stance_kind: ActionKind::Clipset,
            stance_hash: TEST_CLIPSET_HASH,
            upper_kind: ActionKind::Reload,
            upper_hash: VERIFIED_PISTOL,
            full_kind: ActionKind::MeleeSwing,
            full_hash: VERIFIED_MELEE_HASH,
            ..LocalAnimObservation::default()
        },
    );
    let raw = PlayerState {
        player_id: 1,
        flags: pflag::CROUCH | pflag::JUMPING | pflag::MELEE,
        move_sub: mflag::VAULTING | mflag::IN_COVER,
        scenario_hash: VERIFIED_MELEE_HASH,
        weapon_hash: VERIFIED_PISTOL,
        tasks: TaskSig::from_ids([TASK_AIM_FIRE_ID, TASK_RELOAD_ID, TASK_MELEE_ACTION_ID, TASK_SCENARIO_ID]),
        anim: AnimWireSnapshot::from_snapshot(&snap),
        ..PlayerState::default()
    };

    // Fresh snapshot (<= 550 ms): Beta.1 flags preserved; Option B anim marked INITIAL_SNAPSHOT with cleared edges.
    let fresh = sanitize_cached_player_state_for_snapshot(raw, SNAPSHOT_TRANSIENT_EXPIRY_MS);
    assert_eq!(fresh.flags, raw.flags);
    assert_eq!(fresh.anim.flags & snap_flag::INITIAL_SNAPSHOT, snap_flag::INITIAL_SNAPSHOT);
    assert_eq!(fresh.anim.edge_len, 0);

    // Aged unpaused snapshot (1_500 ms > MeleeSwing & Reload expiry): expired finite impulses stripped on BOTH
    // Beta.1 fields AND Option B `anim`, while sustained Clipset(TEST_CLIPSET_HASH) + CROUCH + IN_COVER stay intact!
    let aged = sanitize_cached_player_state_for_snapshot(raw, 1_500);
    assert_eq!(aged.flags, pflag::CROUCH);
    assert_eq!(aged.move_sub, mflag::IN_COVER);
    assert_eq!(aged.scenario_hash, 0);
    assert_eq!(aged.tasks.as_slice(), &[TASK_AIM_FIRE_ID, TASK_SCENARIO_ID]);
    assert!(aged.anim.active_slice().iter().any(|r| r.kind == ActionKind::Clipset && r.param_hash == TEST_CLIPSET_HASH));
    assert!(!aged.anim.active_slice().iter().any(|r| matches!(r.kind, ActionKind::MeleeSwing | ActionKind::Reload)));
    assert_eq!(aged.anim.edge_len, 0);

    // Stale unpaused snapshot (> 5_000 ms): Option B anim cleared completely (no obsolete snapshot!).
    let stale = sanitize_cached_player_state_for_snapshot(raw, 5_500);
    assert!(stale.anim.is_empty());

    // Paused snapshot even at 3_000 ms: completely preserved without stripping active paused state.
    let paused_snap = tx.step(
        1_020,
        &LocalAnimObservation {
            stance_kind: ActionKind::Clipset,
            stance_hash: TEST_CLIPSET_HASH,
            paused: true,
            ..LocalAnimObservation::default()
        },
    );
    let paused = PlayerState {
        flags: raw.flags | pflag::PAUSED,
        anim: AnimWireSnapshot::from_snapshot(&paused_snap),
        ..raw
    };
    let aged_paused = sanitize_cached_player_state_for_snapshot(paused, 3_000);
    assert_eq!(aged_paused.flags, paused.flags);
    assert!(aged_paused.anim.is_paused());
    assert!(aged_paused.anim.active_slice().iter().any(|r| r.kind == ActionKind::Clipset));
}

fn run_real_two_client_option_b_profile(tag: &str, one_way_ms: u64, jitter_ms: u64, drop_every: u64, delay_joined_ms: u64) {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("anim-optb-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let link = Arc::new(Mutex::new(SimLink::new(one_way_ms, jitter_ms, drop_every, delay_joined_ms)));
    let ep = |port| SimEndpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let srv_ep = ep(14000);
    let bind = srv_ep.0;

    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "anim-test".into(),
            max_players: 2,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Off,
            log_path: None,
        },
        srv_ep,
        bind,
    )
    .unwrap();

    let make_client = |name: &str, role: Protagonist, port: u16| {
        let ipc_path = dir.join(format!("{name}.ipc"));
        let cli = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "anim-test".into(),
                name: name.into(),
                role,
                ipc_path: ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: Some(25),
            },
            ep(port),
            bind,
        )
        .unwrap();
        (cli, Ipc::open_existing(&ipc_path).unwrap())
    };

    let (mut host, host_ipc) = make_client("Host", Protagonist::Primary, 14001);
    let (mut guest, guest_ipc) = make_client("Guest", Protagonist::Secondary, 14002);

    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        let _guard = StopGuard(&stop);
        scope.spawn(|| srv.run(&stop, Some(25)));
        scope.spawn(|| host.run(&stop));
        scope.spawn(|| guest.run(&stop));

        let wait_connected = |ipc: &Ipc, label: &str| {
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                let h = ipc.header();
                if h.server_connected && h.remote_count >= 1 {
                    return;
                }
                thread::sleep(Duration::from_millis(15));
            }
            panic!("{tag}: {label} timed out waiting for peer connection");
        };

        let mut host_local = LocalSnapshot {
            valid: 1,
            role: 1,
            engine_ok: 1,
            time_ms: 100,
            health: 200,
            max_health: 200,
            model_key: coop_proto::PRIMARY_MODEL_KEY,
            pos: [50.0, 60.0, 10.0],
            flags: pflag::CROUCH,
            ..LocalSnapshot::default()
        };
        let mut guest_local = LocalSnapshot {
            valid: 1,
            role: 2,
            engine_ok: 1,
            time_ms: 100,
            health: 200,
            max_health: 200,
            model_key: coop_proto::SECONDARY_MODEL_KEY,
            pos: [54.0, 60.0, 10.0],
            ..LocalSnapshot::default()
        };
        host_ipc.write_local(&host_local);
        guest_ipc.write_local(&guest_local);
        host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
        guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);

        wait_connected(&host_ipc, "host");
        wait_connected(&guest_ipc, "guest");

        // Host runs real Option B `SenderAnimTracker` writing `LocalAnimSlot` into IPC v26!
        // Guest reads `RemoteAnimTable` from IPC v26 and feeds `ReceiverAnimReconciler` (exact DLL path!).
        let mut host_tx = SenderAnimTracker::new(77);
        let mut local_anim_seq = 0u32;
        let mut guest_rx = ReceiverAnimReconciler::new();
        let mut last_ingested_seq = 0u32;
        let mut last_ingested_epoch = 0u32;

        let mut rx_starts_by_id: BTreeMap<(AnimLayer, u16), u32> = BTreeMap::new();
        let mut rx_closes_by_id: BTreeMap<(AnimLayer, u16), u32> = BTreeMap::new();
        let mut rx_started_kinds: BTreeMap<ActionKind, u32> = BTreeMap::new();

        let mut saw_simultaneous_clipset_and_melee_hashes = false;
        let mut saw_three_concurrent_layers_on_wire = false;
        let mut saw_paused_anim_and_task_refresh = false;
        let mut saw_v26_inspect_json = false;
        let mut jump_ids_reconciled: std::collections::BTreeSet<u16> = std::collections::BTreeSet::new();

        let start = Instant::now();
        let pause_frozen_time_ms: u32 = 1_900;
        while start.elapsed() < Duration::from_millis(4_400) {
            let ms = start.elapsed().as_millis() as u64;
            let t_u32 = (ms as u32).max(1) + 200;

            // Phase script exercising true Option B concurrency & brief overlapping impulses:
            //   0..900 ms:   Move + Clipset(0x11223344) + brief FireBurst (240..320ms) -> Reload(PISTOL) (450..900ms)
            // 900..1700 ms:  Clipset(0x11223344) SIMULTANEOUS WITH MeleeSwing(VERIFIED_MELEE_HASH) (impossible in Beta.1!)
            // 1700..3000 ms: PAUSED with frozen time_ms & frozen elapsed_ms; mid-pause task refresh at 2050 ms
            // 3000..4400 ms: Unpause + Sprint + two overlapping brief 120 ms Jumps (3150..3270 & 3650..3770 ms)
            let obs = if ms < 900 {
                host_local.time_ms = t_u32;
                host_local.pos = [50.0 + (ms as f32) * 0.0015, 60.0, 10.0];
                host_local.vel = [1.5, 0.0, 0.0];
                host_local.move_speed = 1.5;
                host_local.flags = pflag::CROUCH | pflag::AIM;
                host_local.move_sub = mflag::IN_COVER | mflag::CLIPSET;
                host_local.weapon_hash = VERIFIED_PISTOL;
                host_local.aim_at = [70.0, 60.0, 11.0];
                host_local.scenario_hash = TEST_CLIPSET_HASH;
                host_local.shots = if ms >= 240 { 1 } else { 0 };
                host_local.tasks = if ms >= 450 {
                    task_slot(&[TASK_AIM_FIRE_ID, TASK_RELOAD_ID])
                } else {
                    task_slot(&[TASK_AIM_FIRE_ID])
                };
                LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    stance_kind: ActionKind::Clipset,
                    stance_hash: TEST_CLIPSET_HASH,
                    upper_kind: if ms >= 450 {
                        ActionKind::Reload
                    } else if (240..320).contains(&ms) {
                        ActionKind::FireBurst
                    } else {
                        ActionKind::Aim
                    },
                    upper_hash: VERIFIED_PISTOL,
                    ..LocalAnimObservation::default()
                }
            } else if ms < 1_700 {
                host_local.time_ms = t_u32;
                host_local.vel = [0.0; 3];
                host_local.move_speed = 0.0;
                host_local.flags = pflag::MELEE;
                host_local.move_sub = mflag::CLIPSET;
                host_local.weapon_hash = 0;
                host_local.scenario_hash = VERIFIED_MELEE_HASH;
                host_local.tasks = task_slot(&[TASK_MELEE_COMBAT_ID, TASK_MELEE_ACTION_ID]);
                LocalAnimObservation {
                    stance_kind: ActionKind::Clipset,
                    stance_hash: TEST_CLIPSET_HASH,
                    full_kind: ActionKind::MeleeSwing,
                    full_hash: VERIFIED_MELEE_HASH,
                    ..LocalAnimObservation::default()
                }
            } else if ms < 3_000 {
                host_local.time_ms = pause_frozen_time_ms;
                host_local.vel = [0.0; 3];
                host_local.move_speed = 0.0;
                host_local.flags = pflag::PAUSED | pflag::CROUCH;
                host_local.move_sub = 0;
                host_local.scenario_hash = 0;
                host_local.tasks = if ms >= 2_050 {
                    task_slot(&[TASK_SCENARIO_ID])
                } else {
                    task_slot(&[TASK_AIM_FIRE_ID])
                };
                LocalAnimObservation {
                    stance_kind: ActionKind::Crouch,
                    paused: true,
                    ..LocalAnimObservation::default()
                }
            } else {
                host_local.time_ms = pause_frozen_time_ms + ((ms - 3_000) as u32).max(16);
                host_local.pos = [52.0 + ((ms - 3_000) as f32) * 0.004, 60.0, 10.0];
                host_local.vel = [4.0, 0.0, 0.0];
                host_local.move_speed = 4.0;
                let jumping = (3_150..3_270).contains(&ms) || (3_650..3_770).contains(&ms);
                host_local.flags = pflag::SPRINT | if jumping { pflag::JUMPING } else { 0 };
                host_local.tasks = TaskSigSlot::default();
                LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    full_kind: if jumping { ActionKind::Jump } else { ActionKind::None },
                    ..LocalAnimObservation::default()
                }
            };

            let tx_snap = host_tx.step(ms, &obs);
            let tx_wire = AnimWireSnapshot::from_snapshot(&tx_snap);
            local_anim_seq = local_anim_seq.wrapping_add(1).max(1);
            let host_anim_slot = wire_anim_to_local_slot(host_local.time_ms, local_anim_seq, &tx_wire);
            host_ipc.write_local(&host_local);
            host_ipc.write_local_anim(&host_anim_slot);

            guest_local.time_ms = t_u32;
            guest_ipc.write_local(&guest_local);
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);

            // Guest reads real IPC v26 `RemoteAnimTable` + `ClientState` (exact DLL consumer path!).
            let cli = read_client_consistent(&guest_ipc);
            let ranim_tbl = read_remote_anim_consistent(&guest_ipc);
            if let Some(slot) = ranim_tbl.slots.iter().find(|s| s.is_valid()) {
                assert_eq!(slot.epoch, 77, "{tag}: wire epoch must arrive intact on Guest IPC");
                if let Some(wire) = remote_anim_slot_to_wire(slot) {
                    let active = wire.active_slice();
                    if active.len() >= 3 {
                        saw_three_concurrent_layers_on_wire = true;
                        let js = snapshot_json(&guest_ipc);
                        if js.contains("\"magic\":\"LARPC27\"")
                            && js.contains("\"version\":27")
                            && js.contains("\"struct_size\":309952")
                            && js.contains("\"anim\":{\"valid\":true,\"epoch\":77")
                        {
                            saw_v26_inspect_json = true;
                        }
                    }
                    // True Option B proof: Clipset(0x11223344) + MeleeSwing(VERIFIED_MELEE_HASH) on ONE snapshot!
                    let has_clipset = active
                        .iter()
                        .any(|r| r.kind == ActionKind::Clipset && r.param_hash == TEST_CLIPSET_HASH);
                    let has_melee = active
                        .iter()
                        .any(|r| r.kind == ActionKind::MeleeSwing && r.param_hash == VERIFIED_MELEE_HASH);
                    if has_clipset && has_melee {
                        saw_simultaneous_clipset_and_melee_hashes = true;
                    }
                    if wire.is_paused()
                        && cli
                            .remotes
                            .iter()
                            .any(|r| r.active != 0 && r.flags & pflag::PAUSED != 0 && r.tasks.as_slice().contains(&TASK_SCENARIO_ID))
                    {
                        saw_paused_anim_and_task_refresh = true;
                    }

                    if slot.seq != last_ingested_seq || slot.epoch != last_ingested_epoch {
                        last_ingested_seq = slot.seq;
                        last_ingested_epoch = slot.epoch;
                        let proto_snap = wire.to_snapshot();
                        let _ = guest_rx.ingest(Some(slot.seq), ms, slot.transit_ms, &proto_snap);
                    }
                }
            }
            let dirs = guest_rx.step(ms);
            for layer in AnimLayer::ALL {
                match dirs.for_layer(layer) {
                    LayerCommand::Start(rec) | LayerCommand::AdoptHold(rec) => {
                        *rx_starts_by_id.entry((layer, rec.instance_id)).or_default() += 1;
                        *rx_started_kinds.entry(rec.kind).or_default() += 1;
                        if rec.kind == ActionKind::Jump {
                            jump_ids_reconciled.insert(rec.instance_id);
                        }
                    }
                    LayerCommand::End(rec) | LayerCommand::Cancel(rec) => {
                        *rx_closes_by_id.entry((layer, rec.instance_id)).or_default() += 1;
                    }
                    LayerCommand::Keep(_) | LayerCommand::Idle => {}
                }
            }

            thread::sleep(Duration::from_millis(20));
        }

        assert!(
            saw_three_concurrent_layers_on_wire,
            "{tag}: must receive >= 3 concurrent active layers via Wire v27 / IPC v26"
        );
        assert!(
            saw_simultaneous_clipset_and_melee_hashes,
            "{tag}: must receive dedicated Clipset(0x11223344) + MeleeSwing(0x13684847) hashes simultaneously without multiplexing collision"
        );
        assert!(
            saw_v26_inspect_json,
            "{tag}: inspect JSON must expose LARPC27 / v27 / 309952 B and live remotes[].anim"
        );
        assert!(
            saw_paused_anim_and_task_refresh,
            "{tag}: paused Option B snapshot + frozen-time_ms task refresh must reach Guest"
        );
        assert!(
            rx_starts_by_id.values().all(|&c| c == 1),
            "{tag}: zero duplicate Start emissions allowed: {rx_starts_by_id:?}"
        );
        assert!(
            rx_closes_by_id.values().all(|&c| c == 1),
            "{tag}: zero duplicate Close emissions allowed: {rx_closes_by_id:?}"
        );
        assert!(
            jump_ids_reconciled.len() >= 2,
            "{tag}: both brief overlapping 120 ms jumps must survive with distinct instance_ids, got {jump_ids_reconciled:?}"
        );
        for required in [
            ActionKind::Move,
            ActionKind::Clipset,
            ActionKind::FireBurst,
            ActionKind::Reload,
            ActionKind::MeleeSwing,
            ActionKind::Jump,
        ] {
            assert!(
                rx_started_kinds.get(&required).copied().unwrap_or(0) >= 1,
                "{tag}: expected {required:?} reconciled via real Wire v27 / IPC v26, got {rx_started_kinds:?}"
            );
        }

        stop.store(true, Relaxed);
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn real_two_client_option_b_ipc_to_wire_to_ipc_across_20_120_250ms_with_brief_overlapping_and_loss() {
    run_real_two_client_option_b_profile("lan20", 10, 4, 0, 120);
    run_real_two_client_option_b_profile("wan120", 60, 20, 19, 150);
    run_real_two_client_option_b_profile("wan250", 125, 30, 17, 160);
}

#[test]
fn delayed_player_joined_delivers_reliable_anim_snapshot_and_initial_state() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("anim-optb-delayed-join-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Delay PlayerJoined by 200 ms so initial unreliable PlayerState arrives strictly BEFORE PlayerJoined!
    let link = Arc::new(Mutex::new(SimLink::new(25, 5, 0, 200)));
    let ep = |port| SimEndpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let srv_ep = ep(14100);
    let bind = srv_ep.0;

    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "anim-test".into(),
            max_players: 2,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Off,
            log_path: None,
        },
        srv_ep,
        bind,
    )
    .unwrap();

    let make_client = |name: &str, role: Protagonist, port: u16| {
        let ipc_path = dir.join(format!("{name}.ipc"));
        let cli = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "anim-test".into(),
                name: name.into(),
                role,
                ipc_path: ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: Some(20),
            },
            ep(port),
            bind,
        )
        .unwrap();
        (cli, Ipc::open_existing(&ipc_path).unwrap())
    };

    let (mut host, host_ipc) = make_client("Host", Protagonist::Primary, 14101);
    let (mut guest, guest_ipc) = make_client("Guest", Protagonist::Secondary, 14102);

    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        let _guard = StopGuard(&stop);
        scope.spawn(|| srv.run(&stop, Some(20)));
        scope.spawn(|| host.run(&stop));

        let deadline = Instant::now() + Duration::from_secs(4);
        while !host_ipc.header().server_connected && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(host_ipc.header().server_connected);

        let mut host_tx = SenderAnimTracker::new(33);
        let snap = host_tx.step(
            500,
            &LocalAnimObservation {
                stance_kind: ActionKind::Clipset,
                stance_hash: TEST_CLIPSET_HASH,
                full_kind: ActionKind::Scenario,
                full_hash: VERIFIED_SMOKING_HASH,
                paused: true,
                ..LocalAnimObservation::default()
            },
        );
        let wire = AnimWireSnapshot::from_snapshot(&snap);
        let host_local = LocalSnapshot {
            valid: 1,
            role: 1,
            engine_ok: 1,
            time_ms: 500,
            health: 200,
            max_health: 200,
            model_key: coop_proto::PRIMARY_MODEL_KEY,
            pos: [120.0, 80.0, 12.0],
            flags: pflag::PAUSED | pflag::SCENARIO,
            scenario_hash: VERIFIED_SMOKING_HASH,
            tasks: task_slot(&[TASK_SCENARIO_ID]),
            ..LocalSnapshot::default()
        };
        host_ipc.write_local(&host_local);
        host_ipc.write_local_anim(&wire_anim_to_local_slot(500, 1, &wire));
        host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
        thread::sleep(Duration::from_millis(200));

        scope.spawn(|| guest.run(&stop));

        let mut saw_initial_option_b = false;
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait_deadline {
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            let tbl = read_remote_anim_consistent(&guest_ipc);
            if let Some(slot) = tbl.slots.iter().find(|s| s.is_valid())
                && let Some(rx_wire) = remote_anim_slot_to_wire(slot)
                && rx_wire.epoch == 33
                && rx_wire.is_paused()
                && rx_wire.active_slice().iter().any(|r| r.kind == ActionKind::Clipset && r.param_hash == TEST_CLIPSET_HASH)
                && rx_wire.active_slice().iter().any(|r| r.kind == ActionKind::Scenario && r.param_hash == VERIFIED_SMOKING_HASH)
            {
                saw_initial_option_b = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_initial_option_b,
            "Guest must adopt sustained paused Clipset + Scenario via Wire v27 even when PlayerJoined is delayed"
        );

        stop.store(true, Relaxed);
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mid_session_late_join_and_reconnect_adopts_sustained_anim_without_stale_impulses() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("anim-optb-reconnect-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let link = Arc::new(Mutex::new(SimLink::new(20, 4, 0, 120)));
    let ep = |port| SimEndpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let srv_ep = ep(14200);
    let host_addr = SocketAddr::from(([127, 0, 0, 1], 14201));
    let bind = srv_ep.0;

    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "anim-test".into(),
            max_players: 2,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Off,
            log_path: None,
        },
        srv_ep,
        bind,
    )
    .unwrap();

    let make_client = |name: &str, role: Protagonist, port: u16| {
        let ipc_path = dir.join(format!("{name}.ipc"));
        let cli = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "anim-test".into(),
                name: name.into(),
                role,
                ipc_path: ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: Some(20),
            },
            ep(port),
            bind,
        )
        .unwrap();
        (cli, Ipc::open_existing(&ipc_path).unwrap())
    };

    let (mut host, host_ipc) = make_client("Host", Protagonist::Primary, 14201);
    let (mut guest1, guest1_ipc) = make_client("Guest1", Protagonist::Secondary, 14202);
    let (mut guest2, guest2_ipc) = make_client("Guest2", Protagonist::Secondary, 14203);

    let stop_all = AtomicBool::new(false);
    let stop_guest1 = AtomicBool::new(false);

    thread::scope(|scope| {
        let _guard_all = StopGuard(&stop_all);
        let _guard_g1 = StopGuard(&stop_guest1);
        scope.spawn(|| srv.run(&stop_all, Some(20)));
        scope.spawn(|| host.run(&stop_all));
        let g1_handle = scope.spawn(|| guest1.run(&stop_guest1));

        let mut host_tx = SenderAnimTracker::new(55);
        let mut anim_seq = 0u32;
        let mut host_local = LocalSnapshot {
            valid: 1,
            role: 1,
            engine_ok: 1,
            time_ms: 400,
            health: 200,
            max_health: 200,
            model_key: coop_proto::PRIMARY_MODEL_KEY,
            pos: [90.0, 90.0, 10.0],
            flags: pflag::CROUCH | pflag::JUMPING | pflag::MELEE,
            move_sub: mflag::VAULTING | mflag::IN_COVER,
            scenario_hash: VERIFIED_MELEE_HASH,
            tasks: task_slot(&[TASK_AIM_FIRE_ID, TASK_RELOAD_ID, TASK_MELEE_ACTION_ID]),
            ..LocalSnapshot::default()
        };
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut g1_saw_option_b = false;
        while Instant::now() < deadline {
            host_local.time_ms += 20;
            let snap = host_tx.step(
                u64::from(host_local.time_ms),
                &LocalAnimObservation {
                    stance_kind: ActionKind::Clipset,
                    stance_hash: TEST_CLIPSET_HASH,
                    full_kind: ActionKind::MeleeSwing,
                    full_hash: VERIFIED_MELEE_HASH,
                    ..LocalAnimObservation::default()
                },
            );
            anim_seq += 1;
            host_ipc.write_local(&host_local);
            host_ipc.write_local_anim(&wire_anim_to_local_slot(
                host_local.time_ms,
                anim_seq,
                &AnimWireSnapshot::from_snapshot(&snap),
            ));
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            guest1_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            let tbl = read_remote_anim_consistent(&guest1_ipc);
            if tbl.slots.iter().any(|s| {
                s.is_valid()
                    && s.active_slice().iter().any(|a| a.kind == ActionKind::MeleeSwing as u8)
            }) {
                g1_saw_option_b = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(g1_saw_option_b, "Guest1 must observe live Option B MeleeSwing + Clipset before disconnect");

        // Guest1 disconnects; Host stalls for 1_000 ms (> MeleeSwing 550 ms expiry) before Guest2 joins late!
        stop_guest1.store(true, Relaxed);
        g1_handle.join().unwrap();
        link.lock().unwrap().isolated = Some(host_addr);
        thread::sleep(Duration::from_millis(1_000));

        scope.spawn(|| guest2.run(&stop_all));
        let mut g2_rx = ReceiverAnimReconciler::new();
        let mut saw_clean_adopt = false;
        let snap_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < snap_deadline {
            guest2_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            let c = read_client_consistent(&guest2_ipc);
            let tbl = read_remote_anim_consistent(&guest2_ipc);
            if let Some(r) = c.remotes.iter().find(|r| r.active != 0 && r.age_ms < u32::MAX) {
                assert_eq!(r.flags & (pflag::JUMPING | pflag::MELEE), 0, "expired Beta.1 transients must be stripped");
                assert_eq!(r.move_sub & mflag::VAULTING, 0);
            }
            if let Some(slot) = tbl.slots.iter().find(|s| s.is_valid())
                && let Some(wire) = remote_anim_slot_to_wire(slot)
            {
                assert_eq!(
                    wire.flags & snap_flag::INITIAL_SNAPSHOT,
                    snap_flag::INITIAL_SNAPSHOT,
                    "late-join snapshot must carry INITIAL_SNAPSHOT"
                );
                assert_eq!(wire.edge_len, 0, "late-join snapshot must NOT replay old recent_edges");
                assert!(
                    !wire.active_slice().iter().any(|a| a.kind == ActionKind::MeleeSwing),
                    "expired MeleeSwing must be stripped before Guest2 joins"
                );
                let proto_snap = wire.to_snapshot();
                g2_rx.ingest(Some(slot.seq), 5_000, slot.transit_ms, &proto_snap);
                let dirs = g2_rx.step(5_000);
                if let LayerCommand::AdoptHold(rec) = dirs.stance
                    && rec.kind == ActionKind::Clipset
                    && rec.param_hash == TEST_CLIPSET_HASH
                    && matches!(dirs.full, LayerCommand::Idle)
                {
                    saw_clean_adopt = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_clean_adopt,
            "late-joining Guest2 must AdoptHold sustained Clipset via ReliableMsg::AnimSnapshot with zero stale MeleeSwing"
        );

        // Host resumes live stream -> Guest2 transitions cleanly to live SPRINT + AIM!
        link.lock().unwrap().isolated = None;
        host_local.flags = pflag::SPRINT | pflag::AIM;
        host_local.move_sub = 0;
        host_local.weapon_hash = VERIFIED_PISTOL;
        host_local.scenario_hash = 0;
        host_local.vel = [3.5, 0.0, 0.0];
        host_local.move_speed = 3.5;
        host_local.tasks = task_slot(&[TASK_AIM_FIRE_ID]);

        let mut saw_live_after_reconnect = false;
        let live_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < live_deadline {
            host_local.time_ms += 20;
            let snap = host_tx.step(
                u64::from(host_local.time_ms),
                &LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    upper_kind: ActionKind::Aim,
                    upper_hash: VERIFIED_PISTOL,
                    ..LocalAnimObservation::default()
                },
            );
            anim_seq += 1;
            host_ipc.write_local(&host_local);
            host_ipc.write_local_anim(&wire_anim_to_local_slot(
                host_local.time_ms,
                anim_seq,
                &AnimWireSnapshot::from_snapshot(&snap),
            ));
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            guest2_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            let tbl = read_remote_anim_consistent(&guest2_ipc);
            if let Some(slot) = tbl.slots.iter().find(|s| s.is_valid())
                && let Some(wire) = remote_anim_slot_to_wire(slot)
                && wire.active_slice().iter().any(|a| a.kind == ActionKind::Aim && a.param_hash == VERIFIED_PISTOL)
                && wire.flags & snap_flag::INITIAL_SNAPSHOT == 0
            {
                saw_live_after_reconnect = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_live_after_reconnect,
            "Guest2 must transition seamlessly from reliable AnimSnapshot to live Option B stream"
        );

        stop_all.store(true, Relaxed);
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sender_epoch_restart_fallback_a_toggle_and_incompatible_wire_v26_rejection() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("anim-optb-restart-fallback-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let link = Arc::new(Mutex::new(SimLink::new(15, 3, 0, 0)));
    let ep = |port| SimEndpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let srv_ep = ep(14300);
    let legacy_ep = ep(14399);
    let bind = srv_ep.0;

    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "anim-test".into(),
            max_players: 2,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Off,
            log_path: None,
        },
        srv_ep,
        bind,
    )
    .unwrap();

    let make_client = |name: &str, role: Protagonist, port: u16| {
        let ipc_path = dir.join(format!("{name}.ipc"));
        let cli = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "anim-test".into(),
                name: name.into(),
                role,
                ipc_path: ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: Some(20),
            },
            ep(port),
            bind,
        )
        .unwrap();
        (cli, Ipc::open_existing(&ipc_path).unwrap())
    };

    let (mut host, host_ipc) = make_client("Host", Protagonist::Primary, 14301);
    let (mut guest, guest_ipc) = make_client("Guest", Protagonist::Secondary, 14302);
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        let _guard = StopGuard(&stop);
        scope.spawn(|| srv.run(&stop, Some(20)));
        scope.spawn(|| host.run(&stop));
        scope.spawn(|| guest.run(&stop));

        // Part C (first, while slots are open): Incompatible Wire v26 rejection!
        let key = Key::from_secret("anim-test");
        let bad_ver_hello = ReliableMsg::Hello {
            client_ver: 26,
            name: "LegacyV26".into(),
            requested_role: Protagonist::Any,
        };
        let hello_frame = OutboundReliable {
            rel_seq: 1,
            ack: 0,
            ack_bits: 0,
            kind: bad_ver_hello.kind(),
            payload: encode_reliable_payload(&bad_ver_hello),
        };
        // 1. Sealed with old header version 26 -> dropped cleanly at seal::open.
        let mut raw_v26_header = seal_reliable(&key, 0, 999, 1, &hello_frame);
        raw_v26_header[1] = 26;
        legacy_ep.send_to(&raw_v26_header, bind).unwrap();
        // 2. Sealed with v27 header but client_ver == 26 -> explicit Refuse(BadVersion).
        let bad_client_ver = seal_reliable(&key, 0, 998, 2, &hello_frame);
        legacy_ep.send_to(&bad_client_ver, bind).unwrap();

        let mut got_bad_version_refuse = false;
        let mut rx_buf = [0u8; 1200];
        let ref_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < ref_deadline {
            if let Ok((n, _)) = legacy_ep.recv_from(&mut rx_buf)
                && let Ok((_, Packet::Reliable { msg: ReliableMsg::Refuse { reason: RefuseReason::BadVersion }, .. })) =
                    open_packet(&key, &rx_buf[..n])
            {
                got_bad_version_refuse = true;
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(got_bad_version_refuse, "Wire v27 server must refuse client_ver=26 with RefuseReason::BadVersion");

        // Wait for valid v27 Host & Guest to connect.
        let conn_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < conn_deadline {
            if host_ipc.header().server_connected
                && host_ipc.header().remote_count >= 1
                && guest_ipc.header().server_connected
                && guest_ipc.header().remote_count >= 1
            {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(host_ipc.header().server_connected && guest_ipc.header().server_connected);

        // Part A: Host emits MeleeSwing #1 under epoch = 1, then restarts its tracker at epoch = 2
        // reusing instance_id = 1. Guest's reconciler MUST emit Start twice (once per epoch)!
        let mut host_local = LocalSnapshot {
            valid: 1,
            role: 1,
            engine_ok: 1,
            time_ms: 100,
            health: 200,
            max_health: 200,
            model_key: coop_proto::PRIMARY_MODEL_KEY,
            pos: [10.0, 20.0, 5.0],
            flags: pflag::MELEE,
            scenario_hash: VERIFIED_MELEE_HASH,
            ..LocalSnapshot::default()
        };
        let mut rx = ReceiverAnimReconciler::new();
        let mut last_seq = 0u32;
        let mut last_epoch = 0u32;
        let mut melee_starts = 0u32;
        let mut seq_out = 0u32;

        for epoch in [1u32, 2u32] {
            let mut tx = SenderAnimTracker::new(epoch);
            let step_deadline = Instant::now() + Duration::from_secs(2);
            let mut got_this_epoch = false;
            while Instant::now() < step_deadline {
                host_local.time_ms += 20;
                let snap = tx.step(
                    u64::from(host_local.time_ms),
                    &LocalAnimObservation {
                        full_kind: ActionKind::MeleeSwing,
                        full_hash: VERIFIED_MELEE_HASH,
                        ..LocalAnimObservation::default()
                    },
                );
                seq_out += 1;
                host_ipc.write_local(&host_local);
                host_ipc.write_local_anim(&wire_anim_to_local_slot(
                    host_local.time_ms,
                    seq_out,
                    &AnimWireSnapshot::from_snapshot(&snap),
                ));
                host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);

                let tbl = read_remote_anim_consistent(&guest_ipc);
                if let Some(slot) = tbl.slots.iter().find(|s| s.is_valid())
                    && (slot.seq != last_seq || slot.epoch != last_epoch)
                    && let Some(wire) = remote_anim_slot_to_wire(slot)
                {
                    last_seq = slot.seq;
                    last_epoch = slot.epoch;
                    rx.ingest(Some(slot.seq), u64::from(host_local.time_ms), slot.transit_ms, &wire.to_snapshot());
                    let dirs = rx.step(u64::from(host_local.time_ms));
                    if let LayerCommand::Start(rec) = dirs.full
                        && rec.kind == ActionKind::MeleeSwing
                        && slot.epoch == epoch
                    {
                        melee_starts += 1;
                        got_this_epoch = true;
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            assert!(got_this_epoch, "Guest must trigger Start(MeleeSwing #1) cleanly on epoch {epoch}");
        }
        assert_eq!(melee_starts, 2, "restarting sender with bumped epoch must allow fresh instance_id=1 Start");

        // Part B: Fallback A when Host disables LocalAnimSlot (`valid = 0`, e.g. LARP_COOP_ANIM_V2=0).
        // Guest must clear RemoteAnimSlot.valid -> 0 (`"anim":null`) while Beta.1 CROUCH|AIM keeps flowing!
        host_local.flags = pflag::CROUCH | pflag::AIM;
        host_local.weapon_hash = VERIFIED_PISTOL;
        host_local.scenario_hash = 0;
        host_ipc.write_local_anim(&LocalAnimSlot::default());

        let mut saw_clean_fallback_a = false;
        let fb_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < fb_deadline {
            host_local.time_ms += 20;
            host_ipc.write_local(&host_local);
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);

            let cli = read_client_consistent(&guest_ipc);
            let tbl = read_remote_anim_consistent(&guest_ipc);
            let beta1_ok = cli
                .remotes
                .iter()
                .any(|r| r.active != 0 && r.flags & pflag::CROUCH != 0 && r.flags & pflag::AIM != 0);
            let anim_cleared = tbl.slots.iter().all(|s| !s.is_valid());
            if beta1_ok && anim_cleared {
                let js = snapshot_json(&guest_ipc);
                if js.contains("\"anim\":null") {
                    saw_clean_fallback_a = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_clean_fallback_a,
            "clearing LocalAnimSlot (valid=0) must cleanly drop receiver into Fallback A while Beta.1 continues"
        );

        stop.store(true, Relaxed);
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn same_player_id_leave_and_reconnect_never_bleeds_remote_anim_slot_or_collides_seq() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("anim-optb-slot-reuse-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let link = Arc::new(Mutex::new(SimLink::new(15, 4, 0, 0)));
    let ep = |port| SimEndpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let srv_ep = ep(14300);
    let bind = srv_ep.0;

    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "slot-reuse-secret".into(),
            max_players: 4,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Off,
            log_path: None,
        },
        srv_ep,
        bind,
    )
    .unwrap();

    let host_ipc_path = dir.join("host.ipc");
    let peer_a_ipc_path = dir.join("peer_a.ipc");
    let peer_b_ipc_path = dir.join("peer_b.ipc");
    let mut host = Client::with_transport(
        ClientConfig {
            server: bind.to_string(),
            secret: "slot-reuse-secret".into(),
            name: "Observer".into(),
            role: Protagonist::Primary,
            ipc_path: host_ipc_path.clone(),
            log_path: None,
            fake_pos: None,
            fake_waypoint: None,
            feature_flags: coop_ipc::feature::DEFAULT,
            interp_delay_ms: Some(40.0),
            duration_secs: Some(25),
        },
        ep(14301),
        bind,
    )
    .unwrap();

    let stop_all = Arc::new(AtomicBool::new(false));
    let s_srv = stop_all.clone();
    let s_host = stop_all.clone();

    thread::scope(|scope| {
        scope.spawn(move || srv.run(&s_srv, Some(25)));
        scope.spawn(move || host.run(&s_host));

        let host_ipc = Ipc::open_existing(&host_ipc_path).unwrap();

        // Phase 1: Peer A joins (player_id = 2), publishes epoch = 1 with Clipset + Scenario.
        let stop_a = Arc::new(AtomicBool::new(false));
        let s_a = stop_a.clone();
        let mut peer_a = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "slot-reuse-secret".into(),
                name: "PeerA".into(),
                role: Protagonist::Secondary,
                ipc_path: peer_a_ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: Some(40.0),
                duration_secs: Some(25),
            },
            ep(14302),
            bind,
        )
        .unwrap();
        let peer_a_handle = scope.spawn(move || peer_a.run(&s_a));
        let peer_a_ipc = Ipc::open_existing(&peer_a_ipc_path).unwrap();

        let mut tx_a = SenderAnimTracker::new(1);
        let mut a_local = LocalSnapshot {
            valid: 1,
            role: 2,
            engine_ok: 1,
            time_ms: 100,
            health: 200,
            max_health: 200,
            model_key: coop_proto::SECONDARY_MODEL_KEY,
            pos: [20.0, 20.0, 5.0],
            flags: pflag::SCENARIO,
            move_sub: mflag::CLIPSET,
            scenario_hash: VERIFIED_SMOKING_HASH,
            ..LocalSnapshot::default()
        };
        let mut peer_a_id = 0u8;
        let mut peer_a_last_seq = 0u32;
        let mut seq_a_out = 0u32;
        let deadline_a = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline_a {
            a_local.time_ms += 20;
            let snap = tx_a.step(
                u64::from(a_local.time_ms),
                &LocalAnimObservation {
                    stance_kind: ActionKind::Clipset,
                    stance_hash: TEST_CLIPSET_HASH,
                    full_kind: ActionKind::Scenario,
                    full_hash: VERIFIED_SMOKING_HASH,
                    ..LocalAnimObservation::default()
                },
            );
            seq_a_out += 1;
            peer_a_ipc.write_local(&a_local);
            peer_a_ipc.write_local_anim(&wire_anim_to_local_slot(
                a_local.time_ms,
                seq_a_out,
                &AnimWireSnapshot::from_snapshot(&snap),
            ));
            peer_a_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);

            let tbl = read_remote_anim_consistent(&host_ipc);
            if let Some(slot) = tbl.slots.iter().find(|s| s.is_valid())
                && let Some(wire) = remote_anim_slot_to_wire(slot)
                && wire.active_slice().iter().any(|r| r.kind == ActionKind::Scenario && r.param_hash == VERIFIED_SMOKING_HASH)
            {
                peer_a_id = slot.player_id;
                peer_a_last_seq = slot.seq;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(peer_a_id != 0 && peer_a_last_seq >= 1, "Observer must see Peer A's Option B slot");

        // Peer A disconnects cleanly; Observer must clear RemoteAnimTable before Peer B arrives.
        stop_a.store(true, Relaxed);
        let _ = peer_a_handle.join();

        let mut cleared_after_leave = false;
        let leave_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < leave_deadline {
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            let tbl = read_remote_anim_consistent(&host_ipc);
            if host_ipc.header().remote_count == 0 && tbl.slots.iter().all(|s| s.active_peer == 0 && !s.is_valid()) {
                cleared_after_leave = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(cleared_after_leave, "RemoteAnimTable must be completely cleared once Peer A leaves");

        // Phase 2: Peer B joins on a new UDP port, reuses Peer A's player_id, and ALSO starts at epoch = 1!
        // Peer B emits Crouch ONLY (never Clipset or Scenario).
        let stop_b = Arc::new(AtomicBool::new(false));
        let s_b = stop_b.clone();
        let mut peer_b = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "slot-reuse-secret".into(),
                name: "PeerB".into(),
                role: Protagonist::Secondary,
                ipc_path: peer_b_ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: Some(40.0),
                duration_secs: Some(25),
            },
            ep(14303),
            bind,
        )
        .unwrap();
        let peer_b_handle = scope.spawn(move || peer_b.run(&s_b));
        let peer_b_ipc = Ipc::open_existing(&peer_b_ipc_path).unwrap();

        let mut tx_b = SenderAnimTracker::new(1);
        let mut b_local = LocalSnapshot {
            valid: 1,
            role: 2,
            engine_ok: 1,
            time_ms: 100,
            health: 200,
            max_health: 200,
            model_key: coop_proto::SECONDARY_MODEL_KEY,
            pos: [80.0, 80.0, 5.0],
            flags: pflag::CROUCH,
            ..LocalSnapshot::default()
        };
        let mut saw_peer_b_crouch = false;
        let mut peer_b_seq = 0u32;
        let mut seq_b_out = 0u32;
        let deadline_b = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline_b {
            b_local.time_ms += 20;
            let snap = tx_b.step(
                u64::from(b_local.time_ms),
                &LocalAnimObservation {
                    stance_kind: ActionKind::Crouch,
                    ..LocalAnimObservation::default()
                },
            );
            seq_b_out += 1;
            peer_b_ipc.write_local(&b_local);
            peer_b_ipc.write_local_anim(&wire_anim_to_local_slot(
                b_local.time_ms,
                seq_b_out,
                &AnimWireSnapshot::from_snapshot(&snap),
            ));
            peer_b_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);

            let tbl = read_remote_anim_consistent(&host_ipc);
            for slot in tbl.slots.iter().filter(|s| s.is_valid()) {
                let wire = remote_anim_slot_to_wire(slot).expect("valid wire");
                assert!(
                    wire.active_slice().iter().all(|r| r.kind != ActionKind::Scenario && r.kind != ActionKind::Clipset),
                    "departed Peer A's Scenario/Clipset must NEVER bleed onto Peer B's RemoteAnimSlot!"
                );
                if slot.player_id == peer_a_id
                    && wire.active_slice().iter().any(|r| r.kind == ActionKind::Crouch)
                {
                    peer_b_seq = slot.seq;
                    saw_peer_b_crouch = true;
                    break;
                }
            }
            if saw_peer_b_crouch {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_peer_b_crouch, "Observer must receive Peer B's Crouch on reused player_id {peer_a_id}");
        assert!(
            peer_b_seq > peer_a_last_seq,
            "reused player_id with identical epoch=1 must get strictly higher RemoteAnimSlot.seq ({peer_b_seq} > {peer_a_last_seq})"
        );

        stop_b.store(true, Relaxed);
        let _ = peer_b_handle.join();
        stop_all.store(true, Relaxed);
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn worker_pause_freeze_without_local_anim_update_sanitizes_and_never_replays_pre_pause_jump_late() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("anim-optb-pause-freeze-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let link = Arc::new(Mutex::new(SimLink::new(15, 4, 0, 0)));
    let ep = |port| SimEndpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let srv_ep = ep(14400);
    let bind = srv_ep.0;

    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "pause-freeze-secret".into(),
            max_players: 4,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Off,
            log_path: None,
        },
        srv_ep,
        bind,
    )
    .unwrap();

    let host_ipc_path = dir.join("host.ipc");
    let guest_ipc_path = dir.join("guest.ipc");
    let mut host = Client::with_transport(
        ClientConfig {
            server: bind.to_string(),
            secret: "pause-freeze-secret".into(),
            name: "Host".into(),
            role: Protagonist::Primary,
            ipc_path: host_ipc_path.clone(),
            log_path: None,
            fake_pos: None,
            fake_waypoint: None,
            feature_flags: coop_ipc::feature::DEFAULT,
            interp_delay_ms: Some(40.0),
            duration_secs: Some(25),
        },
        ep(14401),
        bind,
    )
    .unwrap();
    let mut guest = Client::with_transport(
        ClientConfig {
            server: bind.to_string(),
            secret: "pause-freeze-secret".into(),
            name: "Guest".into(),
            role: Protagonist::Secondary,
            ipc_path: guest_ipc_path.clone(),
            log_path: None,
            fake_pos: None,
            fake_waypoint: None,
            feature_flags: coop_ipc::feature::DEFAULT,
            interp_delay_ms: Some(40.0),
            duration_secs: Some(25),
        },
        ep(14402),
        bind,
    )
    .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let s1 = stop.clone();
    let s2 = stop.clone();
    let s3 = stop.clone();

    thread::scope(|scope| {
        scope.spawn(move || srv.run(&s1, Some(25)));
        scope.spawn(move || host.run(&s2));
        scope.spawn(move || guest.run(&s3));

        let host_ipc = Ipc::open_existing(&host_ipc_path).unwrap();
        let guest_ipc = Ipc::open_existing(&guest_ipc_path).unwrap();

        let conn_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < conn_deadline {
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            if host_ipc.header().server_connected
                && host_ipc.header().remote_count >= 1
                && guest_ipc.header().server_connected
                && guest_ipc.header().remote_count >= 1
            {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(host_ipc.header().server_connected && guest_ipc.header().server_connected);

        // Build an unpaused LocalAnimSlot carrying sustained Clipset + finite Jump + Jump onset edge,
        // then freeze ONLY LocalSnapshot (`pflag::PAUSED`) without updating LocalAnimSlot (exact DLL worker pause::freeze behavior!).
        let mut tx = SenderAnimTracker::new(55);
        let jump_snap = tx.step(
            500,
            &LocalAnimObservation {
                stance_kind: ActionKind::Clipset,
                stance_hash: TEST_CLIPSET_HASH,
                full_kind: ActionKind::Jump,
                ..LocalAnimObservation::default()
            },
        );
        let stale_unpaused_slot = wire_anim_to_local_slot(500, 1, &AnimWireSnapshot::from_snapshot(&jump_snap));
        assert!(stale_unpaused_slot.active_len == 2 && stale_unpaused_slot.edge_len >= 1);
        assert_eq!(stale_unpaused_slot.snap_flags & coop_proto::anim::snap_flag::PAUSED, 0);

        let paused_local = LocalSnapshot {
            valid: 1,
            role: 1,
            engine_ok: 1,
            time_ms: 500,
            health: 200,
            max_health: 200,
            model_key: coop_proto::PRIMARY_MODEL_KEY,
            pos: [10.0, 20.0, 5.0],
            flags: pflag::PAUSED,
            ..LocalSnapshot::default()
        };
        host_ipc.write_local(&paused_local);
        host_ipc.write_local_anim(&stale_unpaused_slot);

        let mut saw_sanitized_paused_clipset = false;
        let mut guest_rx = ReceiverAnimReconciler::new();
        let mut last_seq = 0u32;
        let mut late_jump_starts = 0u32;
        let pause_deadline = Instant::now() + Duration::from_secs(3);
        let mut step_ms = 500u64;
        while Instant::now() < pause_deadline {
            step_ms += 20;
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);

            let tbl = read_remote_anim_consistent(&guest_ipc);
            if let Some(slot) = tbl.slots.iter().find(|s| s.is_valid()) {
                let wire = remote_anim_slot_to_wire(slot).expect("valid sanitized wire");
                assert!(wire.is_paused(), "Guest must see snap_flag::PAUSED when Host LocalSnapshot is paused");
                assert!(
                    wire.active_slice().iter().all(|r| r.kind != ActionKind::Jump),
                    "non-sustained Jump must be stripped during worker pause::freeze"
                );
                assert_eq!(wire.edge_len, 0, "pre-pause Jump edge must be cleared while paused");
                assert_eq!(slot.edge_len, 0, "RemoteAnimSlot must expose zero edges while paused");
                if slot.seq != last_seq {
                    last_seq = slot.seq;
                    guest_rx.ingest(Some(slot.seq), step_ms, slot.transit_ms, &wire.to_snapshot());
                }
                let dirs = guest_rx.step(step_ms);
                if matches!(dirs.full, LayerCommand::Start(r) if r.kind == ActionKind::Jump) {
                    late_jump_starts += 1;
                }
                if wire
                    .active_slice()
                    .iter()
                    .any(|r| r.kind == ActionKind::Clipset && r.param_hash == TEST_CLIPSET_HASH && r.flags & coop_proto::anim::anim_flag::PAUSED_FROZEN != 0)
                {
                    saw_sanitized_paused_clipset = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_sanitized_paused_clipset,
            "Guest must receive PAUSED sanitized Clipset with PAUSED_FROZEN and zero Jump/edges"
        );

        // Now Host unpauses cleanly with Clipset only (no Jump): Guest must NEVER replay the old Jump!
        let unpaused_snap = tx.step(
            3_000,
            &LocalAnimObservation {
                stance_kind: ActionKind::Clipset,
                stance_hash: TEST_CLIPSET_HASH,
                ..LocalAnimObservation::default()
            },
        );
        let mut unpaused_local = LocalSnapshot {
            flags: 0,
            time_ms: 3_000,
            ..paused_local
        };
        let mut seq_out = 2u32;
        let mut saw_unpaused = false;
        let unpause_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < unpause_deadline {
            step_ms += 20;
            unpaused_local.time_ms += 20;
            seq_out += 1;
            host_ipc.write_local(&unpaused_local);
            host_ipc.write_local_anim(&wire_anim_to_local_slot(
                unpaused_local.time_ms,
                seq_out,
                &AnimWireSnapshot::from_snapshot(&unpaused_snap),
            ));
            host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
            guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);

            let tbl = read_remote_anim_consistent(&guest_ipc);
            if let Some(slot) = tbl.slots.iter().find(|s| s.is_valid())
                && let Some(wire) = remote_anim_slot_to_wire(slot)
            {
                if slot.seq != last_seq {
                    last_seq = slot.seq;
                    guest_rx.ingest(Some(slot.seq), step_ms, slot.transit_ms, &wire.to_snapshot());
                }
                let dirs = guest_rx.step(step_ms);
                if matches!(dirs.full, LayerCommand::Start(r) if r.kind == ActionKind::Jump) {
                    late_jump_starts += 1;
                }
                if !wire.is_paused() {
                    saw_unpaused = true;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_unpaused, "Guest must transition cleanly to unpaused state");
        assert_eq!(late_jump_starts, 0, "pre-pause Jump must never replay late on pause or unpause");

        stop.store(true, Relaxed);
    });

    let _ = std::fs::remove_dir_all(&dir);
}
