//! Exercise the session loops and wire codec without binding host ports.
use coop_client::client::{Client, ClientConfig};
use coop_ipc::{EventKind, Ipc, IpcEvent, LocalSnapshot};
use coop_proto::{PopProfile, Protagonist, pflag, transport::Datagram};
use coop_server::server::{Server, ServerConfig};
use std::cell::Cell;
use std::{
    io,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

struct Packet {
    from: SocketAddr,
    to: SocketAddr,
    due: Instant,
    bytes: Vec<u8>,
}
#[derive(Default)]
struct Link {
    pending: Vec<Packet>,
    count: u64,
    isolated: Option<SocketAddr>,
    drop_reliable_from: Option<SocketAddr>,
    drop_player_state_from: Option<SocketAddr>,
    capture_veh_state_from: Option<SocketAddr>,
    captured_veh_states: Vec<(SocketAddr, SocketAddr, Vec<u8>)>,
    delay_veh_look_chunk0: bool,
    dropped: usize,
    drop_next_car: bool,
    capture_dropped_for: Option<SocketAddr>,
    captured_dropped: Vec<(SocketAddr, SocketAddr, Vec<u8>)>,
    observed_runs: Vec<(SocketAddr, u32, u32)>,
    observed_welcomes: Vec<(SocketAddr, u32, u32, u64)>,
}
#[derive(Clone)]
struct Endpoint(SocketAddr, Arc<Mutex<Link>>);
impl Datagram for Endpoint {
    fn send_to(&self, bytes: &[u8], target: SocketAddr) -> io::Result<usize> {
        let mut link = self.1.lock().unwrap();
        link.count += 1;
        let n = link.count;
        let opened = coop_proto::open_packet(&coop_proto::Key::from_secret("test"), bytes).ok();
        if let Some((hdr, pkt)) = &opened {
            match link.observed_runs.iter_mut().find(|(a, r, _)| *a == self.0 && *r == hdr.run) {
                Some((_, _, max_num)) => {
                    if coop_proto::reliable::seq_gt(hdr.number, *max_num) {
                        *max_num = hdr.number;
                    }
                }
                None => link.observed_runs.push((self.0, hdr.run, hdr.number)),
            }
            if let coop_proto::Packet::Reliable {
                msg: coop_proto::ReliableMsg::Welcome { server_time_ms, .. },
                ..
            } = pkt
                && !link.observed_welcomes.iter().any(|&(t, r, _, ms)| t == target && r == hdr.run && ms == *server_time_ms)
            {
                link.observed_welcomes.push((target, hdr.run, hdr.number, *server_time_ms));
            }
        }
        if link.drop_next_car
            && target.port() == 10002
            && let Some((
                _,
                coop_proto::Packet::Unreliable(coop_proto::UnreliableMsg::PopVehBatch {
                    entities,
                    ..
                }),
            )) = &opened
            && entities.iter().any(|e| e.model_hash == 1010)
        {
            link.drop_next_car = false;
            return Ok(bytes.len());
        }
        let drop_reliable = link.drop_reliable_from == Some(self.0)
            && matches!(opened, Some((_, coop_proto::Packet::Reliable { .. })));
        let drop_player_state = link.drop_player_state_from == Some(self.0)
            && matches!(
                opened,
                Some((
                    _,
                    coop_proto::Packet::Unreliable(coop_proto::UnreliableMsg::PlayerState(_)),
                ))
            );
        let capture_veh_state = link.capture_veh_state_from == Some(self.0)
            && matches!(
                opened,
                Some((
                    _,
                    coop_proto::Packet::Unreliable(coop_proto::UnreliableMsg::VehicleState(_)),
                ))
            );
        if capture_veh_state {
            link.dropped += 1;
            if link.captured_veh_states.len() < 32 {
                link.captured_veh_states.push((self.0, target, bytes.to_vec()));
            }
            return Ok(bytes.len());
        }
        if link.isolated.is_some_and(|a| a == self.0 || a == target)
            || drop_reliable
            || drop_player_state
            || n.is_multiple_of(23)
        {
            link.dropped += 1;
            if link.capture_dropped_for.is_some_and(|a| a == self.0 || a == target)
                && link.captured_dropped.len() < 64
            {
                link.captured_dropped.push((self.0, target, bytes.to_vec()));
            }
        } else {
            // 120–240 ms round trip with reordering.
            let mut delay = Duration::from_millis(60 + (n * 37) % 61);
            if link.delay_veh_look_chunk0
                && matches!(
                    opened,
                    Some((
                        _,
                        coop_proto::Packet::Reliable {
                            msg: coop_proto::ReliableMsg::VehicleAppearance { chunk_idx: 0, chunk_count, .. },
                            ..
                        },
                    )) if chunk_count > 1
                )
            {
                delay += Duration::from_millis(260);
            }
            // Deliver the host's outfit and waypoint before the roster record.
            if target.port() == 10002
                && matches!(
                    opened,
                    Some((
                        _,
                        coop_proto::Packet::Reliable {
                            msg: coop_proto::ReliableMsg::PlayerJoined { .. },
                            ..
                        },
                    ))
                )
            {
                delay += Duration::from_millis(140);
            }
            link.pending.push(Packet {
                from: self.0,
                to: target,
                due: Instant::now() + delay,
                bytes: bytes.to_vec(),
            });
        }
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
        let p = link.pending.swap_remove(i);
        bytes[..p.bytes.len()].copy_from_slice(&p.bytes);
        Ok((p.bytes.len(), p.from))
    }
}
struct Stop<'a>(&'a AtomicBool);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

fn read_client_consistent(ipc: &Ipc) -> coop_ipc::ClientState {
    for _ in 0..256 {
        if let Some(snap) = ipc.read_client() {
            return snap;
        }
        thread::yield_now();
    }
    panic!("timed out reading consistent ClientState from IPC")
}

fn read_story_consistent(ipc: &Ipc) -> coop_ipc::StorySnapshot {
    for _ in 0..256 {
        if let Some(snap) = ipc.read_story() {
            return snap;
        }
        thread::yield_now();
    }
    panic!("timed out reading consistent StorySnapshot from IPC")
}

#[test]
fn mission_and_cutscene_recover_after_guest_link_outage() {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("session-{}", std::process::id()));
    std::fs::create_dir_all(&path).unwrap();
    let link = Arc::new(Mutex::new(Link::default()));
    let endpoint = |port| Endpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let server = endpoint(10000);
    let bind = server.0;
    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "test".into(),
            max_players: 2,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Medium,
            log_path: None,
        },
        server,
        bind,
    )
    .unwrap();
    let make = |name: &str, role, port| {
        let ipc_path = path.join(name).with_extension("ipc");
        let client = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "test".into(),
                name: name.into(),
                role,
                ipc_path: ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: None,
            },
            endpoint(port),
            bind,
        )
        .unwrap();
        (client, Ipc::open_existing(&ipc_path).unwrap())
    };
    let (mut host, a) = make("Host", Protagonist::Primary, 10001);
    let (mut guest, b) = make("Guest", Protagonist::Secondary, 10002);
    let soak_secs: u64 = std::env::var("COOP_LINK_SOAK_SECS").map_or(0, |v| v.parse().unwrap());
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| srv.run(&stop, Some(80 + soak_secs)));
        scope.spawn(|| host.run(&stop));
        scope.spawn(|| guest.run(&stop));
        let _stop = Stop(&stop);
        let start = Instant::now();
        let damage = [Cell::new(None), Cell::new(None)];
        let car = Cell::new(0);
        let host_x = Cell::new(50.0);
        let distance = Cell::new(1.0);
        let push = |ipc: &Ipc, ev| {
            // SAFETY: this test is the only game producer on each channel.
            assert!(unsafe { ipc.game_to_client().push(ev) });
        };
        let pump = |flags: u16, seconds, label: &str, ready: &dyn Fn() -> bool| {
            let since = Instant::now();
            loop {
                for (i, ipc) in [&a, &b].iter().enumerate() {
                    let mut sample = LocalSnapshot {
                        valid: 1,
                        role: i as u8 + 1,
                        time_ms: start.elapsed().as_millis() as u32 + 1,
                        flags: if i == 0 { flags } else { 0 },
                        model_key: 100 + i as u64,
                        pos: [host_x.get() + i as f32 * distance.get(), 60., 3.],
                        health: 200,
                        max_health: 200,
                        ..Default::default()
                    };
                    if i == 0 {
                        let pos = [host_x.get() + 7., 60., 3.];
                        let mut pop = coop_ipc::LocalPopSnapshot::boxed_default();
                        pop.ped_count = 1;
                        pop.veh_count = 1;
                        pop.vehs[0] = coop_ipc::PopVehSlot {
                            active: 1,
                            net_id: 10,
                            model_hash: 1010,
                            pos,
                            kind: coop_proto::PopVehKind::Ambient as u8,
                            veh_kind: coop_proto::VehicleKind::Ground as u8,
                            ..Default::default()
                        };
                        pop.peds[0] = coop_ipc::PopPedSlot {
                            active: 1,
                            net_id: 20,
                            model_hash: 2020,
                            pos,
                            health: 200,
                            kind: coop_proto::PopPedKind::MissionHostile as u8,
                            ..Default::default()
                        };
                        ipc.write_pop_local(&pop);
                        sample.waypoint = coop_ipc::WaypointSnapshot::at([80., 95., 3.]);
                        sample.outfit.hash = 0x1234;
                        sample.outfit.model = sample.model_key;
                        sample.outfit.count = 1;
                        sample.outfit.items[0].item = 25;
                    }
                    if i == 0 && car.get() != 0 {
                        sample.owned[0] = coop_ipc::OwnedVehicle {
                            net_id: car.get(),
                            active: 1,
                            kind: coop_proto::VehicleKind::Ground as u8,
                            time_ms: sample.time_ms,
                            pos: [host_x.get(), 60., 3.],
                            ..Default::default()
                        };
                    }
                    ipc.write_local(&sample);
                    ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                    // SAFETY: this is the sole game consumer of each client queue.
                    while let Some(ev) = unsafe { ipc.client_to_game().pop() } {
                        if ev.event_kind() == EventKind::VehicleDamage {
                            let (pop, id, _, _, _, _, tyres, _, _, _, epoch, open, lock) =
                                ev.decode_vehicle_damage();
                            if !pop && id == car.get() {
                                damage[i].set(Some((tyres, epoch, open, lock)));
                            }
                        }
                    }
                }
                if ready() {
                    break;
                }
                assert!(
                    since.elapsed() < Duration::from_secs(seconds),
                    "timed out: {label}, host={:?}, guest={:?}",
                    a.read_pop_remote_boxed().map(|p| p.zone),
                    b.read_pop_remote_boxed().map(|p| (p.zone, p.vehs[0], p.peds[0]))
                );
                let frame_ms = [16, 25, 33, 50][(start.elapsed().as_secs() % 4) as usize];
                thread::sleep(Duration::from_millis(frame_ms));
            }
        };
        let together = |flags| {
            a.header().remote_count == 1
                && b.header().remote_count == 1
                && b.read_client().is_some_and(|c| {
                    c.remotes.iter().any(|r| {
                        r.active != 0
                            && r.role == 1
                            && r.flags & (pflag::IN_MISSION | pflag::IN_CUTSCENE) == flags
                    })
                })
        };
        pump(pflag::IN_MISSION, 5, "mission start", &|| {
            together(pflag::IN_MISSION)
        });
        let mirrored = || {
            b.read_pop_remote_boxed().is_some_and(|p| {
                p.zone.owner_id == a.header().local_player_id
                    && p.zone.solo == 0
                    && p.zone.veh_count == 1
                    && p.zone.ped_count == 1
                    && p.vehs[0].model_hash == 1010
                    && p.peds[0].model_hash == 2020
                    && (p.vehs[0].pos[0] - host_x.get() - 7.).abs() < 2.
            })
        };
        pump(
            pflag::IN_MISSION,
            5,
            "initial mission population",
            &mirrored,
        );
        host_x.set(145.);
        pump(pflag::IN_MISSION, 5, "cross cell together", &mirrored);
        distance.set(350.);
        pump(
            pflag::IN_MISSION,
            5,
            "separate and release population",
            &|| {
                b.read_pop_remote_boxed().is_some_and(|p| {
                    p.zone.solo != 0 && p.zone.veh_count == 0 && p.zone.ped_count == 0
                })
            },
        );
        link.lock().unwrap().drop_next_car = true;
        distance.set(2.);
        pump(
            pflag::IN_MISSION,
            5,
            "reunite with no duplicate population",
            &mirrored,
        );
        push(
            &a,
            IpcEvent::vehicle_register(
                77,
                12345,
                coop_proto::VehicleKind::Ground as u8,
                [50., 60., 3.],
                0.,
            ),
        );
        assert!(!link.lock().unwrap().drop_next_car);
        let shared = || {
            b.read_client().and_then(|c| {
                c.vehicles
                    .into_iter()
                    .find(|v| v.active != 0 && v.model == 12345)
            })
        };
        pump(pflag::IN_MISSION, 4, "shared car", &|| shared().is_some());
        car.set(shared().unwrap().net_id);
        let hit = |mask, epoch, open, lock| {
            IpcEvent::vehicle_damage(
                false,
                car.get(),
                1000,
                1000,
                1000,
                1000,
                mask,
                0,
                0,
                0,
                epoch,
                open,
                lock,
            )
        };
        push(&a, hit(1, 0, 0x30, coop_proto::door_lock::LOCKED));
        pump(pflag::IN_MISSION, 4, "owner damage + open doors + lock", &|| {
            damage[1].get() == Some((1, 0, 0x30, coop_proto::door_lock::LOCKED))
        });
        push(&b, hit(2, 0, 0, coop_proto::door_lock::LOCKED_PLAYER_INSIDE));
        pump(pflag::IN_MISSION, 4, "guest damage preserves owner doors & lock", &|| {
            damage[0].get() == Some((3, 0, 0x30, coop_proto::door_lock::LOCKED))
        });
        damage[1].set(None);
        link.lock().unwrap().isolated = Some(endpoint(10002).0);
        let both = pflag::IN_MISSION | pflag::IN_CUTSCENE;
        pump(both, 12, "guest timed out", &|| {
            !b.header().server_connected && a.header().remote_count == 0
        });
        link.lock().unwrap().isolated = None;
        pump(both, 8, "guest rejoined during cutscene", &|| {
            together(both)
                && b.read_client().is_some_and(|c| {
                    c.remotes.iter().any(|r| {
                        r.active != 0
                            && r.outfit.hash == 0x1234
                            && r.outfit.items[0].item == 25
                            && r.waypoint.get() == Some([80., 95., 3.])
                    })
                })
                && damage[1].get() == Some((3, 0, 0x30, coop_proto::door_lock::LOCKED))
                && shared().is_some_and(|v| {
                    v.net_id == car.get() && v.owner_id == a.header().local_player_id
                })
        });
        assert_eq!(a.header().assigned_role, 1);
        assert_eq!(b.header().assigned_role, 2);
        pump(pflag::IN_MISSION, 3, "cutscene end", &|| {
            together(pflag::IN_MISSION)
        });
        pump(
            pflag::IN_MISSION,
            5,
            "mission population after reconnect",
            &mirrored,
        );
        push(&a, hit(0, 1, 0, coop_proto::door_lock::UNLOCKED));
        pump(pflag::IN_MISSION, 4, "repair after reconnect", &|| {
            damage[1].get() == Some((0, 1, 0, coop_proto::door_lock::UNLOCKED))
        });
        assert_eq!(b.header().vehicle_count, 1);
        pump(0, 3, "mission end", &|| together(0));
        if soak_secs > 0 {
            let since = Instant::now();
            let last_good = Cell::new(since);
            let samples = Cell::new(0_u64);
            let misses = Cell::new(0_u64);
            // Per-streak diagnostic counters (reset whenever a complete healthy sample passes;
            // strictly observational — threshold, load, and scenario remain unchanged).
            let streak_samples = Cell::new(0_u64);
            let streak_pop_seqlock_none = Cell::new(0_u64);
            let streak_pop_ped_miss = Cell::new(0_u64);
            let streak_pop_veh_miss = Cell::new(0_u64);
            let streak_pop_owner_miss = Cell::new(0_u64);
            let streak_shared_missing = Cell::new(0_u64);
            let streak_shared_stale = Cell::new(0_u64);
            let streak_together_miss = Cell::new(0_u64);
            let streak_max_shared_age_ms = Cell::new(0_u32);
            pump(0, soak_secs + 5, "sustained session", &|| {
                let t = since.elapsed().as_secs_f32();
                host_x.set(145. + 60. * (t * 0.08).sin());
                samples.set(samples.get() + 1);
                for ipc in [&a, &b] {
                    assert!(ipc.header().server_connected);
                    assert_eq!(ipc.header().remote_count, 1);
                    assert_eq!(ipc.game_to_client().dropped(), 0);
                    assert_eq!(ipc.client_to_game().dropped(), 0);
                }
                let host_id = a.header().local_player_id;
                let pop_snap = b.read_pop_remote_boxed();
                let visible = pop_snap.as_ref().is_some_and(|p| {
                    assert!(p.zone.ped_count <= 1 && p.zone.veh_count <= 1);
                    p.zone.ped_count == 1
                        && p.zone.veh_count == 1
                        && p.zone.owner_id == host_id
                });
                let shared_snap = shared();
                let shared_ok = shared_snap.is_some_and(|v| v.net_id == car.get() && v.age_ms < 1000);
                let together_ok = together(0);
                if visible && shared_ok && together_ok {
                    last_good.set(Instant::now());
                    streak_samples.set(0);
                    streak_pop_seqlock_none.set(0);
                    streak_pop_ped_miss.set(0);
                    streak_pop_veh_miss.set(0);
                    streak_pop_owner_miss.set(0);
                    streak_shared_missing.set(0);
                    streak_shared_stale.set(0);
                    streak_together_miss.set(0);
                    streak_max_shared_age_ms.set(0);
                } else {
                    misses.set(misses.get() + 1);
                    streak_samples.set(streak_samples.get() + 1);
                    match pop_snap.as_ref() {
                        None => streak_pop_seqlock_none.set(streak_pop_seqlock_none.get() + 1),
                        Some(p) => {
                            if p.zone.ped_count != 1 {
                                streak_pop_ped_miss.set(streak_pop_ped_miss.get() + 1);
                            }
                            if p.zone.veh_count != 1 {
                                streak_pop_veh_miss.set(streak_pop_veh_miss.get() + 1);
                            }
                            if p.zone.owner_id != host_id {
                                streak_pop_owner_miss.set(streak_pop_owner_miss.get() + 1);
                            }
                        }
                    }
                    match shared_snap {
                        None => streak_shared_missing.set(streak_shared_missing.get() + 1),
                        Some(v) => {
                            if v.net_id != car.get() {
                                streak_shared_missing.set(streak_shared_missing.get() + 1);
                            } else if v.age_ms >= 1000 {
                                streak_shared_stale.set(streak_shared_stale.get() + 1);
                                streak_max_shared_age_ms.set(streak_max_shared_age_ms.get().max(v.age_ms));
                            }
                        }
                    }
                    if !together_ok {
                        streak_together_miss.set(streak_together_miss.get() + 1);
                    }
                }
                if last_good.get().elapsed() >= Duration::from_secs(5) {
                    let host_hdr = a.header();
                    let guest_hdr = b.header();
                    let host_pop = a.read_pop_remote_boxed();
                    let guest_client = b.read_client();
                    let link_diag = {
                        let lk = link.lock().unwrap();
                        (lk.count, lk.dropped, lk.pending.len())
                    };
                    panic!(
                        "world stalled at {t:.5}s | stall_ms={} samples={} total_misses={} streak_samples={} \
                         breakdown[pop_seqlock_none={} pop_ped_miss={} pop_veh_miss={} pop_owner_miss={} \
                         shared_missing={} shared_stale={} max_shared_age_ms={} together_miss={}] \
                         host_x={:.2} host_hdr(id={} conn={} rem={} rtt={}ms) guest_hdr(id={} conn={} rem={} rtt={}ms) \
                         host_zone={:?} guest_zone={:?} guest_funnel_despawns={:?} guest_shared={:?} \
                         guest_remote={:?} link(count={} dropped={} pending={})",
                        last_good.get().elapsed().as_millis(),
                        samples.get(),
                        misses.get(),
                        streak_samples.get(),
                        streak_pop_seqlock_none.get(),
                        streak_pop_ped_miss.get(),
                        streak_pop_veh_miss.get(),
                        streak_pop_owner_miss.get(),
                        streak_shared_missing.get(),
                        streak_shared_stale.get(),
                        streak_max_shared_age_ms.get(),
                        streak_together_miss.get(),
                        host_x.get(),
                        host_hdr.local_player_id,
                        host_hdr.server_connected,
                        host_hdr.remote_count,
                        host_hdr.rtt_ms,
                        guest_hdr.local_player_id,
                        guest_hdr.server_connected,
                        guest_hdr.remote_count,
                        guest_hdr.rtt_ms,
                        host_pop.as_ref().map(|p| p.zone),
                        pop_snap.as_ref().map(|p| p.zone),
                        pop_snap.as_ref().map(|p| (
                            p.telemetry.despawn_explicit_total,
                            p.telemetry.despawn_scope_total,
                            p.telemetry.despawn_manifest_expired_total,
                            p.telemetry.peds_registered,
                            p.telemetry.vehs_registered,
                        )),
                        shared_snap.map(|v| (v.net_id, v.owner_id, v.age_ms, v.pos)),
                        guest_client.and_then(|c| c.remotes.into_iter().find(|r| r.active != 0).map(|r| (r.player_id, r.role, r.flags, r.age_ms))),
                        link_diag.0,
                        link_diag.1,
                        link_diag.2,
                    );
                }
                since.elapsed().as_secs() >= soak_secs
            });
            eprintln!(
                "soak={soak_secs}s samples={} incomplete={} packets={}",
                samples.get(),
                misses.get(),
                link.lock().unwrap().count
            );
            assert!(misses.get() * 100 < samples.get());
        }
        assert!(link.lock().unwrap().dropped > 0);
    });
    drop((host, guest, a, b));
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn same_endpoint_resume_and_ownership_transfer_clean_stale_population() {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("session-resume-{}", std::process::id()));
    std::fs::create_dir_all(&path).unwrap();
    let link = Arc::new(Mutex::new(Link::default()));
    let endpoint = |port| Endpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let server = endpoint(11000);
    let bind = server.0;
    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "test".into(),
            max_players: 2,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Medium,
            log_path: None,
        },
        server,
        bind,
    )
    .unwrap();
    let make = |name: &str, role, port| {
        let ipc_path = path.join(name).with_extension("ipc");
        let client = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "test".into(),
                name: name.into(),
                role,
                ipc_path: ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: None,
            },
            endpoint(port),
            bind,
        )
        .unwrap();
        (client, Ipc::open_existing(&ipc_path).unwrap())
    };
    let (mut host, a) = make("Host", Protagonist::Primary, 11001);
    let (mut guest, b) = make("Guest", Protagonist::Secondary, 11002);
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| srv.run(&stop, Some(40)));
        scope.spawn(|| host.run(&stop));
        scope.spawn(|| guest.run(&stop));
        let _stop = Stop(&stop);
        let start = Instant::now();
        let host_flags = Cell::new(pflag::IN_MISSION);
        let car = Cell::new(0u32);
        let damage = [Cell::new(None), Cell::new(None)];
        let push = |ipc: &Ipc, ev| {
            // SAFETY: this test is the only game producer on each channel.
            assert!(unsafe { ipc.game_to_client().push(ev) });
        };
        let pump = |seconds, label: &str, ready: &dyn Fn() -> bool| {
            let since = Instant::now();
            loop {
                for (i, ipc) in [&a, &b].iter().enumerate() {
                    let mut sample = LocalSnapshot {
                        valid: 1,
                        role: i as u8 + 1,
                        time_ms: start.elapsed().as_millis() as u32 + 1,
                        flags: if i == 0 { host_flags.get() } else { 0 },
                        model_key: 100 + i as u64,
                        pos: [50. + i as f32 * 2., 60., 3.],
                        health: 200,
                        max_health: 200,
                        ..Default::default()
                    };
                    if i == 0 {
                        let mut pop = coop_ipc::LocalPopSnapshot::boxed_default();
                        pop.ped_count = 1;
                        pop.veh_count = 1;
                        pop.vehs[0] = coop_ipc::PopVehSlot {
                            active: 1,
                            net_id: 10,
                            model_hash: 1010,
                            pos: [57., 60., 3.],
                            kind: coop_proto::PopVehKind::Ambient as u8,
                            veh_kind: coop_proto::VehicleKind::Ground as u8,
                            ..Default::default()
                        };
                        pop.peds[0] = coop_ipc::PopPedSlot {
                            active: 1,
                            net_id: 20,
                            model_hash: 2020,
                            pos: [58., 60., 3.],
                            health: 200,
                            kind: coop_proto::PopPedKind::Ambient as u8,
                            ..Default::default()
                        };
                        ipc.write_pop_local(&pop);
                        sample.waypoint = coop_ipc::WaypointSnapshot::at([80., 95., 3.]);
                        sample.outfit.hash = 0x4321;
                        sample.outfit.model = sample.model_key;
                        sample.outfit.count = 1;
                        sample.outfit.items[0].item = 42;
                    } else {
                        let mut pop = coop_ipc::LocalPopSnapshot::boxed_default();
                        pop.ped_count = 1;
                        pop.veh_count = 1;
                        pop.vehs[0] = coop_ipc::PopVehSlot {
                            active: 1,
                            net_id: 30,
                            model_hash: 3030,
                            pos: [54., 60., 3.],
                            kind: coop_proto::PopVehKind::Ambient as u8,
                            veh_kind: coop_proto::VehicleKind::Ground as u8,
                            ..Default::default()
                        };
                        pop.peds[0] = coop_ipc::PopPedSlot {
                            active: 1,
                            net_id: 40,
                            model_hash: 4040,
                            pos: [55., 60., 3.],
                            health: 200,
                            kind: coop_proto::PopPedKind::Ambient as u8,
                            ..Default::default()
                        };
                        ipc.write_pop_local(&pop);
                    }
                    if i == 0 && car.get() != 0 {
                        sample.owned[0] = coop_ipc::OwnedVehicle {
                            net_id: car.get(),
                            active: 1,
                            kind: coop_proto::VehicleKind::Ground as u8,
                            time_ms: sample.time_ms,
                            pos: [50., 60., 3.],
                            ..Default::default()
                        };
                    }
                    ipc.write_local(&sample);
                    ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                    // SAFETY: this is the sole game consumer of each client queue.
                    while let Some(ev) = unsafe { ipc.client_to_game().pop() } {
                        if ev.event_kind() == EventKind::VehicleDamage {
                            let (pop, id, _, _, _, _, tyres, _, _, _, epoch, _, _) =
                                ev.decode_vehicle_damage();
                            if !pop && id == car.get() {
                                damage[i].set(Some((tyres, epoch)));
                            }
                        }
                    }
                }
                if ready() {
                    break;
                }
                assert!(
                    since.elapsed() < Duration::from_secs(seconds),
                    "timed out: {label}, host={:?}, guest={:?}",
                    a.read_pop_remote_boxed().map(|p| (p.zone, p.vehs[0], p.peds[0])),
                    b.read_pop_remote_boxed().map(|p| (p.zone, p.vehs[0], p.peds[0]))
                );
                thread::sleep(Duration::from_millis(20));
            }
        };

        let host_owns = || {
            b.read_pop_remote_boxed().is_some_and(|p| {
                p.zone.owner_id == a.header().local_player_id
                    && p.zone.solo == 0
                    && p.zone.veh_count == 1
                    && p.zone.ped_count == 1
                    && p.vehs[0].model_hash == 1010
                    && p.peds[0].model_hash == 2020
            }) && a
                .read_pop_remote_boxed()
                .is_some_and(|p| p.zone.is_owner != 0 && p.zone.veh_count == 0 && p.zone.ped_count == 0)
        };
        pump(6, "initial host population mirrored on guest", &host_owns);

        // Register a shared vehicle + damage to verify same-endpoint snapshot replay.
        push(
            &a,
            IpcEvent::vehicle_register(
                77,
                54321,
                coop_proto::VehicleKind::Ground as u8,
                [50., 60., 3.],
                0.,
            ),
        );
        let shared = || {
            b.read_client().and_then(|c| {
                c.vehicles
                    .into_iter()
                    .find(|v| v.active != 0 && v.model == 54321)
            })
        };
        pump(4, "shared car registered", &|| shared().is_some());
        car.set(shared().unwrap().net_id);
        push(
            &a,
            IpcEvent::vehicle_damage(false, car.get(), 800, 900, 1000, 900, 0x3, 0, 0, 0, 2, 0x10, 1),
        );
        pump(4, "shared car damage synced", &|| damage[1].get() == Some((0x3, 2)));

        // 1. Ownership transfer (Host pauses -> Guest owns -> Host mirrors Guest's 3030/4040,
        //    Guest clears Host's old 1010/2020 with zero stale entities).
        host_flags.set(pflag::PAUSED);
        pump(6, "ownership transfers to guest without stale host population", &|| {
            b.read_pop_remote_boxed().is_some_and(|p| {
                p.zone.owner_id == b.header().local_player_id
                    && p.zone.is_owner != 0
                    && p.zone.solo == 0
                    && p.zone.veh_count == 0
                    && p.zone.ped_count == 0
            }) && a.read_pop_remote_boxed().is_some_and(|p| {
                p.zone.owner_id == b.header().local_player_id
                    && p.zone.is_owner == 0
                    && p.zone.solo == 0
                    && p.zone.veh_count == 1
                    && p.zone.ped_count == 1
                    && p.vehs[0].model_hash == 3030
                    && p.peds[0].model_hash == 4040
            })
        });

        // 2. Ownership transfers back (Host resumes mission -> Guest's 3030/4040 purged,
        //    Host cleanly re-registers its original local IDs 10/20).
        host_flags.set(pflag::IN_MISSION);
        pump(6, "ownership returns to host and original local IDs re-register", &host_owns);

        // 3. Drop Guest's outbound reliable packets while keeping its RelAcks/PlayerState alive:
        //    Guest's reliable channel resets (~3.1 s) and sends Hello(new_run) on the SAME endpoint
        //    while the server deterministically retains Guest's slot (Host keeps remote_count == 1).
        damage[1].set(None);
        link.lock().unwrap().drop_reliable_from = Some(endpoint(11002).0);
        pump(7, "guest reliable channel resets before server timeout", &|| {
            !b.header().server_connected && a.header().remote_count == 1
        });
        assert_eq!(a.header().remote_count, 1, "server must still hold guest slot for same-endpoint resume");
        link.lock().unwrap().drop_reliable_from = None;
        pump(6, "guest resumes on same endpoint with full snapshot and population", &|| {
            assert_eq!(a.header().remote_count, 1, "same-endpoint resume must never evict guest");
            b.header().server_connected
                && b.header().assigned_role == 2
                && b.header().remote_count == 1
                && b.read_client().is_some_and(|c| {
                    c.remotes.iter().any(|r| {
                        r.active != 0
                            && r.outfit.hash == 0x4321
                            && r.outfit.items[0].item == 42
                            && r.waypoint.get() == Some([80., 95., 3.])
                    })
                })
                && damage[1].get() == Some((0x3, 2))
                && shared().is_some_and(|v| v.net_id == car.get() && v.owner_id == a.header().local_player_id)
                && host_owns()
        });
    });
    drop((host, guest, a, b));
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn repeated_outages_and_stale_previous_run_packets_recover_cleanly() {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("session-repeated-outage-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let link = Arc::new(Mutex::new(Link::default()));
    let endpoint = |port| Endpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let server = endpoint(12000);
    let bind = server.0;
    let guest_addr = endpoint(12002).0;
    let key = coop_proto::Key::from_secret("test");
    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "test".into(),
            max_players: 2,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Medium,
            log_path: None,
        },
        server,
        bind,
    )
    .unwrap();
    let make = |name: &str, role, port| {
        let ipc_path = path.join(name).with_extension("ipc");
        let client = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "test".into(),
                name: name.into(),
                role,
                ipc_path: ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: None,
            },
            endpoint(port),
            bind,
        )
        .unwrap();
        (client, Ipc::open_existing(&ipc_path).unwrap())
    };
    let (mut host, a) = make("Host", Protagonist::Primary, 12001);
    let (mut guest, b) = make("Guest", Protagonist::Secondary, 12002);
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| srv.run(&stop, Some(60)));
        scope.spawn(|| host.run(&stop));
        scope.spawn(|| guest.run(&stop));
        let _stop = Stop(&stop);
        let start = Instant::now();
        let car = Cell::new(0u32);
        let damage = [Cell::new(None), Cell::new(None)];
        let push = |ipc: &Ipc, ev| {
            // SAFETY: this test is the only game producer on each channel.
            assert!(unsafe { ipc.game_to_client().push(ev) });
        };
        let pump = |seconds, label: &str, ready: &dyn Fn() -> bool| {
            let since = Instant::now();
            loop {
                for (i, ipc) in [&a, &b].iter().enumerate() {
                    let mut sample = LocalSnapshot {
                        valid: 1,
                        role: i as u8 + 1,
                        time_ms: start.elapsed().as_millis() as u32 + 1,
                        flags: if i == 0 { pflag::IN_MISSION } else { 0 },
                        model_key: 100 + i as u64,
                        pos: [50. + i as f32 * 2., 60., 3.],
                        health: 200,
                        max_health: 200,
                        ..Default::default()
                    };
                    if i == 0 {
                        let mut pop = coop_ipc::LocalPopSnapshot::boxed_default();
                        pop.ped_count = 1;
                        pop.veh_count = 1;
                        pop.vehs[0] = coop_ipc::PopVehSlot {
                            active: 1,
                            net_id: 10,
                            model_hash: 1010,
                            pos: [57., 60., 3.],
                            kind: coop_proto::PopVehKind::Ambient as u8,
                            veh_kind: coop_proto::VehicleKind::Ground as u8,
                            ..Default::default()
                        };
                        pop.peds[0] = coop_ipc::PopPedSlot {
                            active: 1,
                            net_id: 20,
                            model_hash: 2020,
                            pos: [58., 60., 3.],
                            health: 200,
                            kind: coop_proto::PopPedKind::Ambient as u8,
                            ..Default::default()
                        };
                        ipc.write_pop_local(&pop);
                        sample.waypoint = coop_ipc::WaypointSnapshot::at([90., 95., 3.]);
                        sample.outfit.hash = 0x5678;
                        sample.outfit.model = sample.model_key;
                        sample.outfit.count = 1;
                        sample.outfit.items[0].item = 77;
                    }
                    if i == 0 && car.get() != 0 {
                        sample.owned[0] = coop_ipc::OwnedVehicle {
                            net_id: car.get(),
                            active: 1,
                            kind: coop_proto::VehicleKind::Ground as u8,
                            time_ms: sample.time_ms,
                            pos: [50., 60., 3.],
                            ..Default::default()
                        };
                    }
                    ipc.write_local(&sample);
                    ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                    // SAFETY: this is the sole game consumer of each client queue.
                    while let Some(ev) = unsafe { ipc.client_to_game().pop() } {
                        if ev.event_kind() == EventKind::VehicleDamage {
                            let (pop, id, _, _, _, _, tyres, _, _, _, epoch, _, _) =
                                ev.decode_vehicle_damage();
                            if !pop && id == car.get() {
                                damage[i].set(Some((tyres, epoch)));
                            }
                        }
                    }
                }
                if ready() {
                    break;
                }
                assert!(
                    since.elapsed() < Duration::from_secs(seconds),
                    "timed out: {label}, host_rc={}, guest_conn={}, guest_rc={}, guest_pop={:?}",
                    a.header().remote_count,
                    b.header().server_connected,
                    b.header().remote_count,
                    b.read_pop_remote_boxed().map(|p| (p.zone, p.vehs[0], p.peds[0]))
                );
                thread::sleep(Duration::from_millis(20));
            }
        };

        let shared = || {
            b.read_client().and_then(|c| {
                c.vehicles
                    .into_iter()
                    .find(|v| v.active != 0 && v.model == 67890)
            })
        };
        let guest_synced = |want_dmg| {
            a.header().server_connected
                && a.header().remote_count == 1
                && b.header().server_connected
                && b.header().assigned_role == 2
                && b.header().remote_count == 1
                && b.read_client().is_some_and(|c| {
                    c.remotes.iter().any(|r| {
                        r.active != 0
                            && r.outfit.hash == 0x5678
                            && r.outfit.items[0].item == 77
                            && r.waypoint.get() == Some([90., 95., 3.])
                    })
                })
                && damage[1].get() == Some(want_dmg)
                && shared().is_some_and(|v| v.net_id == car.get() && v.owner_id == a.header().local_player_id)
                && b.read_pop_remote_boxed().is_some_and(|p| {
                    p.zone.owner_id == a.header().local_player_id
                        && p.zone.solo == 0
                        && p.zone.veh_count == 1
                        && p.zone.ped_count == 1
                        && p.vehs[0].model_hash == 1010
                        && p.peds[0].model_hash == 2020
                })
        };

        // Initial session establishment with shared vehicle + damage + mirrored population.
        pump(6, "initial couple", &|| {
            a.header().remote_count == 1
                && b.header().remote_count == 1
                && b.read_pop_remote_boxed().is_some_and(|p| p.zone.veh_count == 1 && p.zone.ped_count == 1)
        });
        push(
            &a,
            IpcEvent::vehicle_register(
                88,
                67890,
                coop_proto::VehicleKind::Ground as u8,
                [50., 60., 3.],
                0.,
            ),
        );
        pump(4, "shared vehicle registered", &|| shared().is_some());
        car.set(shared().unwrap().net_id);
        push(
            &a,
            IpcEvent::vehicle_damage(false, car.get(), 800, 900, 1000, 900, 0x1, 0, 0, 0, 1, 0, 0),
        );
        pump(4, "initial damage synced", &|| guest_synced((0x1, 1)));

        let run1 = {
            let l = link.lock().unwrap();
            l.observed_runs
                .iter()
                .find(|(addr, _, _)| *addr == guest_addr)
                .expect("observed guest run1")
                .1
        };
        let (srv_run, welcome1_ms) = {
            let l = link.lock().unwrap();
            let &(_, r, _, ms) = l
                .observed_welcomes
                .iter()
                .find(|(t, _, _, _)| *t == guest_addr)
                .expect("observed guest initial Welcome");
            (r, ms)
        };

        // Outage 1: same-endpoint resume before server timeout while capturing dropped packets.
        damage[1].set(None);
        {
            let mut l = link.lock().unwrap();
            l.capture_dropped_for = Some(guest_addr);
            l.drop_reliable_from = Some(guest_addr);
        }
        pump(7, "outage 1 guest resets before timeout", &|| {
            !b.header().server_connected && a.header().remote_count == 1
        });
        {
            let mut l = link.lock().unwrap();
            l.drop_reliable_from = None;
            l.capture_dropped_for = None;
        }
        pump(6, "outage 1 recovered on same endpoint", &|| guest_synced((0x1, 1)));
        let run2 = {
            let l = link.lock().unwrap();
            l.observed_runs
                .iter()
                .rev()
                .find(|(addr, r, _)| *addr == guest_addr && *r != run1)
                .expect("observed guest run2")
                .1
        };

        // Outage 2: full link isolation until server evicts Guest, then reconnect on the SAME endpoint.
        damage[1].set(None);
        {
            let mut l = link.lock().unwrap();
            l.capture_dropped_for = Some(guest_addr);
            l.isolated = Some(guest_addr);
        }
        pump(12, "outage 2 guest timed out and evicted", &|| {
            !b.header().server_connected && a.header().remote_count == 0
        });
        {
            let mut l = link.lock().unwrap();
            l.isolated = None;
            l.capture_dropped_for = None;
        }
        pump(8, "outage 2 rejoined on same endpoint", &|| guest_synced((0x1, 1)));
        let run3 = {
            let l = link.lock().unwrap();
            l.observed_runs
                .iter()
                .rev()
                .find(|(addr, r, _)| *addr == guest_addr && *r != run1 && *r != run2)
                .expect("observed guest run3")
                .1
        };

        // Replay captured unseen packets from runs 1 & 2 PLUS fresh-pkt_num stale Hellos,
        // Goodbyes, and RelAcks from retired runs 1 & 2 onto the live run 3 session.
        {
            let mut l = link.lock().unwrap();
            let captured = std::mem::take(&mut l.captured_dropped);
            assert!(!captured.is_empty(), "must have captured real dropped packets from prior outages");
            let now = Instant::now();
            for (from, to, bytes) in captured {
                l.pending.push(Packet { from, to, due: now, bytes });
            }
            for (idx, stale_run) in [run1, run2].into_iter().enumerate() {
                let base_pkt = 900_000 + (idx as u32) * 100;
                let hello = coop_proto::ReliableMsg::Hello {
                    client_ver: coop_proto::VERSION,
                    name: "Guest".into(),
                    requested_role: Protagonist::Secondary,
                };
                let mut ch = coop_proto::ReliableChannel::new();
                ch.enqueue(hello.kind(), coop_proto::encode_reliable_payload(&hello));
                let raw_hello = coop_proto::seal_reliable(&key, 0, stale_run, base_pkt, &ch.poll_sends(0)[0]);
                l.pending.push(Packet { from: guest_addr, to: bind, due: now, bytes: raw_hello });

                let bye = coop_proto::ReliableMsg::Goodbye { player_id: b.header().local_player_id };
                let bye_frame = coop_proto::OutboundReliable {
                    kind: bye.kind(),
                    rel_seq: 99,
                    ack: 1,
                    ack_bits: 0,
                    payload: coop_proto::encode_reliable_payload(&bye),
                };
                let raw_bye = coop_proto::seal_reliable(&key, b.header().local_player_id, stale_run, base_pkt + 1, &bye_frame);
                l.pending.push(Packet { from: guest_addr, to: bind, due: now, bytes: raw_bye });

                let raw_ack = coop_proto::seal_unreliable(
                    &key,
                    b.header().local_player_id,
                    stale_run,
                    base_pkt + 2,
                    &coop_proto::UnreliableMsg::RelAck { ack: 1, ack_bits: 0 },
                );
                l.pending.push(Packet { from: guest_addr, to: bind, due: now, bytes: raw_ack });
            }
        }

        // Verify live run 3 ignores every stale previous-run packet and syncs new damage cleanly.
        push(
            &a,
            IpcEvent::vehicle_damage(false, car.get(), 700, 800, 1000, 850, 0x5, 0, 0, 0, 2, 0, 0),
        );
        pump(5, "live session unaffected by stale previous-run packets", &|| guest_synced((0x5, 2)));

        // Outage 3: another same-endpoint resume while injecting a retransmitted stale-timestamp
        // old-session Welcome (with high pkt_num) and old-session RelAck while Guest is disconnected.
        damage[1].set(None);
        link.lock().unwrap().drop_reliable_from = Some(guest_addr);
        pump(7, "outage 3 guest resets before timeout", &|| {
            !b.header().server_connected && a.header().remote_count == 1
        });
        {
            let mut l = link.lock().unwrap();
            let srv_max_pkt = l
                .observed_runs
                .iter()
                .find(|(addr, r, _)| *addr == bind && *r == srv_run)
                .map_or(10_000, |&(_, _, n)| n);
            let stale_welcome = coop_proto::ReliableMsg::Welcome {
                player_id: 2,
                assigned_role: Protagonist::Secondary,
                max_players: 2,
                tick_hz: coop_proto::DEFAULT_TICK_HZ,
                server_time_ms: welcome1_ms,
            };
            let w_frame = coop_proto::OutboundReliable {
                kind: stale_welcome.kind(),
                rel_seq: 1,
                ack: 1,
                ack_bits: 0,
                payload: coop_proto::encode_reliable_payload(&stale_welcome),
            };
            let now = Instant::now();
            l.pending.push(Packet {
                from: bind,
                to: guest_addr,
                due: now,
                bytes: coop_proto::seal_reliable(&key, 0, srv_run, srv_max_pkt + 200, &w_frame),
            });
            l.pending.push(Packet {
                from: bind,
                to: guest_addr,
                due: now,
                bytes: coop_proto::seal_unreliable(
                    &key,
                    0,
                    srv_run,
                    srv_max_pkt + 201,
                    &coop_proto::UnreliableMsg::RelAck { ack: 1, ack_bits: 0 },
                ),
            });
            l.drop_reliable_from = None;
        }
        pump(6, "outage 3 recovered after stale old-session Welcome/RelAck injection", &|| {
            assert_eq!(a.header().remote_count, 1, "same-endpoint resume must keep guest slot");
            guest_synced((0x5, 2))
        });
        let run4 = {
            let l = link.lock().unwrap();
            l.observed_runs
                .iter()
                .rev()
                .find(|(addr, r, _)| *addr == guest_addr && *r != run1 && *r != run2 && *r != run3)
                .expect("observed guest run4")
                .1
        };
        assert_ne!(run4, run3);
        // Inject a stale Hello from retired run 3 too before verifying final repair.
        {
            let hello = coop_proto::ReliableMsg::Hello {
                client_ver: coop_proto::VERSION,
                name: "Guest".into(),
                requested_role: Protagonist::Secondary,
            };
            let mut ch = coop_proto::ReliableChannel::new();
            ch.enqueue(hello.kind(), coop_proto::encode_reliable_payload(&hello));
            let raw_hello = coop_proto::seal_reliable(&key, 0, run3, 900_500, &ch.poll_sends(0)[0]);
            link.lock().unwrap().pending.push(Packet {
                from: guest_addr,
                to: bind,
                due: Instant::now(),
                bytes: raw_hello,
            });
        }

        // Confirm reliable channel stays healthy after 3 outages with a fresh repair epoch.
        push(
            &a,
            IpcEvent::vehicle_damage(false, car.get(), 1000, 1000, 1000, 1000, 0, 0, 0, 0, 3, 0, 0),
        );
        pump(4, "post-outage repair synced cleanly", &|| guest_synced((0, 3)));
        assert_eq!(b.header().vehicle_count, 1);
        assert_eq!(a.game_to_client().dropped(), 0);
        assert_eq!(b.client_to_game().dropped(), 0);
    });
    drop((host, guest, a, b));
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn free_roam_partial_player_state_outage_brakes_bounded_peer_while_world_and_vehicles_continue() {
    const RUN_SPEED: f32 = 4.2;
    const POP_VEH_SPEED: f32 = 3.5;
    const POP_PED_SPEED: f32 = 1.8;
    const SHARED_CAR_SPEED: f32 = 5.0;

    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("session-free-roam-ps-outage-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let link = Arc::new(Mutex::new(Link::default()));
    let endpoint = |port| Endpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let server = endpoint(13000);
    let bind = server.0;
    let host_addr = endpoint(13001).0;
    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "test".into(),
            max_players: 2,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Medium,
            log_path: None,
        },
        server,
        bind,
    )
    .unwrap();
    let make = |name: &str, role, port| {
        let ipc_path = path.join(name).with_extension("ipc");
        let client = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "test".into(),
                name: name.into(),
                role,
                ipc_path: ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: None,
            },
            endpoint(port),
            bind,
        )
        .unwrap();
        (client, Ipc::open_existing(&ipc_path).unwrap())
    };
    let (mut host, a) = make("Host", Protagonist::Primary, 13001);
    let (mut guest, b) = make("Guest", Protagonist::Secondary, 13002);
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| srv.run(&stop, Some(45)));
        scope.spawn(|| host.run(&stop));
        scope.spawn(|| guest.run(&stop));
        let _stop = Stop(&stop);
        let start = Instant::now();
        let motion_origin = Cell::new(None::<Instant>);
        let host_x = Cell::new(20.0f32);
        let car_id = Cell::new(0u32);
        let car_y = Cell::new(35.0f32);
        let pop_veh_y = Cell::new(40.0f32);
        let pop_ped_y = Cell::new(42.0f32);
        let guest_joined = Cell::new(0u32);
        let guest_left = Cell::new(0u32);
        let push = |ipc: &Ipc, ev| {
            // SAFETY: this test is the only game producer on each channel.
            assert!(unsafe { ipc.game_to_client().push(ev) });
        };

        let pump = |seconds, label: &str, ready: &dyn Fn() -> bool| {
            let since = Instant::now();
            loop {
                let t_move = motion_origin.get().map_or(0.0f32, |m| m.elapsed().as_secs_f32());
                let moving = motion_origin.get().is_some();
                let cur_host_x = 20.0 + RUN_SPEED * t_move;
                let cur_car_y = 35.0 + SHARED_CAR_SPEED * t_move;
                let cur_pop_veh_y = 40.0 + POP_VEH_SPEED * t_move;
                let cur_pop_ped_y = 42.0 + POP_PED_SPEED * t_move;
                host_x.set(cur_host_x);
                car_y.set(cur_car_y);
                pop_veh_y.set(cur_pop_veh_y);
                pop_ped_y.set(cur_pop_ped_y);

                for (i, ipc) in [&a, &b].iter().enumerate() {
                    let is_host = i == 0;
                    let sample_t = start.elapsed().as_millis() as u32 + 1;
                    let mut sample = LocalSnapshot {
                        valid: 1,
                        role: i as u8 + 1,
                        time_ms: sample_t,
                        flags: 0, // Pure free roam: no mission, no cutscene, no pause.
                        model_key: 100 + i as u64,
                        pos: if is_host {
                            [cur_host_x, 60.0, 3.0]
                        } else {
                            [30.0, 60.0, 3.0]
                        },
                        vel: if is_host && moving {
                            [RUN_SPEED, 0.0, 0.0]
                        } else {
                            [0.0; 3]
                        },
                        heading: if is_host { 4.712 } else { 0.0 },
                        move_speed: if is_host && moving { RUN_SPEED } else { 0.0 },
                        health: 200,
                        max_health: 200,
                        ..Default::default()
                    };
                    if is_host {
                        let mut pop = coop_ipc::LocalPopSnapshot::boxed_default();
                        pop.ped_count = 1;
                        pop.veh_count = 1;
                        pop.vehs[0] = coop_ipc::PopVehSlot {
                            active: 1,
                            net_id: 10,
                            model_hash: 1010,
                            pos: [34.0, cur_pop_veh_y, 3.0],
                            vel: if moving { [0.0, POP_VEH_SPEED, 0.0] } else { [0.0; 3] },
                            kind: coop_proto::PopVehKind::Ambient as u8,
                            veh_kind: coop_proto::VehicleKind::Ground as u8,
                            flags: coop_proto::vflag::ENGINE_ON,
                            ..Default::default()
                        };
                        pop.peds[0] = coop_ipc::PopPedSlot {
                            active: 1,
                            net_id: 20,
                            model_hash: 2020,
                            pos: [32.0, cur_pop_ped_y, 3.0],
                            vel: if moving { [0.0, POP_PED_SPEED, 0.0] } else { [0.0; 3] },
                            health: 200,
                            kind: coop_proto::PopPedKind::Ambient as u8,
                            ..Default::default()
                        };
                        ipc.write_pop_local(&pop);
                        if car_id.get() != 0 {
                            sample.owned[0] = coop_ipc::OwnedVehicle {
                                net_id: car_id.get(),
                                active: 1,
                                kind: coop_proto::VehicleKind::Ground as u8,
                                time_ms: sample_t,
                                pos: [25.0, cur_car_y, 3.0],
                                vel: if moving { [0.0, SHARED_CAR_SPEED, 0.0] } else { [0.0; 3] },
                                flags: coop_proto::vflag::ENGINE_ON,
                                ..Default::default()
                            };
                        }
                    }
                    ipc.write_local(&sample);
                    ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                    // SAFETY: this is the sole game consumer of each client queue.
                    while let Some(ev) = unsafe { ipc.client_to_game().pop() } {
                        if !is_host {
                            match ev.event_kind() {
                                EventKind::PlayerJoined => guest_joined.set(guest_joined.get() + 1),
                                EventKind::PlayerLeft => guest_left.set(guest_left.get() + 1),
                                _ => {}
                            }
                        }
                    }
                }
                if ready() {
                    break;
                }
                assert!(
                    since.elapsed() < Duration::from_secs(seconds),
                    "timed out: {label}, host_rc={}, guest_conn={}, guest_rc={}, guest_remote={:?}, guest_car={:?}, guest_pop={:?}",
                    a.header().remote_count,
                    b.header().server_connected,
                    b.header().remote_count,
                    b.read_client().map(|c| c.remotes[0]),
                    b.read_client().map(|c| c.vehicles[0]),
                    b.read_pop_remote_boxed().map(|p| (p.zone, p.vehs[0], p.peds[0]))
                );
                thread::sleep(Duration::from_millis(20));
            }
        };

        let read_client_consistent = |ipc: &Ipc| {
            for _ in 0..64 {
                if let Some(c) = ipc.read_client() {
                    return c;
                }
                thread::yield_now();
            }
            panic!("IPC ClientState seqlock stayed contended")
        };
        let read_pop_consistent = |ipc: &Ipc| {
            for _ in 0..64 {
                if let Some(p) = ipc.read_pop_remote_boxed() {
                    return p;
                }
                thread::yield_now();
            }
            panic!("IPC RemotePopSnapshot seqlock stayed contended")
        };

        let guest_host_slot = || {
            let host_id = a.header().local_player_id;
            let c = read_client_consistent(&b);
            let active: Vec<_> = c.remotes.into_iter().filter(|r| r.active != 0).collect();
            if active.len() == 1 && active[0].player_id == host_id {
                Some(active[0])
            } else {
                None
            }
        };
        let guest_car_slot = || {
            let c = read_client_consistent(&b);
            let active: Vec<_> = c.vehicles.into_iter().filter(|v| v.active != 0).collect();
            if active.len() == 1 && active[0].model == 12345 {
                Some(active[0])
            } else {
                None
            }
        };
        let guest_pop_ready = || {
            let p = read_pop_consistent(&b);
            if p.zone.owner_id == a.header().local_player_id
                && p.zone.solo == 0
                && p.zone.is_owner == 0
                && p.zone.veh_count == 1
                && p.zone.ped_count == 1
                && p.vehs[0].active != 0
                && p.vehs[0].model_hash == 1010
                && p.peds[0].active != 0
                && p.peds[0].model_hash == 2020
            {
                Some(p)
            } else {
                None
            }
        };

        // 1. Establish free-roam session with Host owning ambient traffic + a shared vehicle.
        pump(6, "free-roam couple and initial ambient traffic", &|| {
            a.header().server_connected
                && b.header().server_connected
                && a.header().remote_count == 1
                && b.header().remote_count == 1
                && guest_host_slot().is_some_and(|r| r.age_ms < 500)
                && guest_pop_ready().is_some()
        });
        push(
            &a,
            IpcEvent::vehicle_register(
                77,
                12345,
                coop_proto::VehicleKind::Ground as u8,
                [25.0, 35.0, 3.0],
                0.0,
            ),
        );
        pump(4, "shared vehicle registered in free roam", &|| guest_car_slot().is_some());
        car_id.set(guest_car_slot().unwrap().net_id);
        assert_eq!(guest_joined.get(), 1, "expected exactly one PlayerJoined for Host");
        assert_eq!(guest_left.get(), 0, "expected zero PlayerLeft before outage");

        // 2. Start continuous on-foot run + moving ambient traffic + moving shared vehicle,
        //    and let Guest's IPC observe live running velocity before starting the selective cut.
        motion_origin.set(Some(Instant::now()));
        pump(4, "steady free-roam running motion visible on guest IPC", &|| {
            guest_host_slot().is_some_and(|r| {
                r.age_ms < 500
                    && r.pos[0] > 21.5
                    && r.vel[0] > 3.5
                    && r.move_speed > 3.5
            }) && guest_car_slot().is_some_and(|v| v.pos[1] > 36.5 && v.age_ms < 500)
                && guest_pop_ready().is_some_and(|p| p.vehs[0].pos[1] > 41.0 && p.peds[0].pos[1] > 42.5)
        });

        // 3. Interrupt ONLY Host's PlayerState while keeping ambient traffic, shared VehicleState,
        //    and the reliable connection alive for 0.5-3 s (holding until Guest age_ms >= 2500 ms).
        let cut_host_x = host_x.get();
        let cut_car_y = guest_car_slot().unwrap().pos[1];
        let cut_pop = guest_pop_ready().unwrap();
        let cut_pop_veh_y = cut_pop.vehs[0].pos[1];
        let cut_pop_ped_y = cut_pop.peds[0].pos[1];
        link.lock().unwrap().drop_player_state_from = Some(host_addr);

        let max_bounded_x = cut_host_x + RUN_SPEED * (coop_proto::interp::COAST_MS as f32 / 1000.0) + 0.15;
        let frozen_x = Cell::new(None::<f32>);
        let observed_mid_brake = Cell::new(false);
        let braked_ticks = Cell::new(0u32);
        let mid_car_y = Cell::new(0.0f32);
        let mid_pop_veh_y = Cell::new(0.0f32);
        let mid_pop_ped_y = Cell::new(0.0f32);

        pump(6, "selective PlayerState outage across 0.5-2.6 s with live world/vehicles", &|| {
            assert!(a.header().server_connected && b.header().server_connected, "session link must stay alive");
            assert_eq!(a.header().remote_count, 1, "Host must keep Guest connected");
            assert_eq!(b.header().remote_count, 1, "Host must not disappear or duplicate on Guest");
            assert_eq!(guest_joined.get(), 1, "no duplicate PlayerJoined during selective PlayerState outage");
            assert_eq!(guest_left.get(), 0, "no PlayerLeft during selective PlayerState outage");

            let c = read_client_consistent(&b);
            let active_remotes: Vec<_> = c.remotes.into_iter().filter(|r| r.active != 0).collect();
            assert_eq!(active_remotes.len(), 1, "exactly one active remote slot during outage");
            let r = active_remotes[0];
            assert_eq!(r.player_id, a.header().local_player_id);
            assert!(r.age_ms < u32::MAX, "teammate must not hit STALE_MS disappearance during 0.5-3 s outage");
            assert!(
                r.pos[0] <= max_bounded_x,
                "bounded coast position violated: pos_x={:.3} > max={max_bounded_x:.3} (cut_host_x={cut_host_x:.3})",
                r.pos[0]
            );

            let active_vehs: Vec<_> = c.vehicles.into_iter().filter(|v| v.active != 0).collect();
            assert_eq!(active_vehs.len(), 1, "shared vehicle must remain single-copy during outage");
            assert_eq!(active_vehs[0].net_id, car_id.get());
            assert!(active_vehs[0].age_ms < 1_000, "shared VehicleState must stay fresh: age={}", active_vehs[0].age_ms);

            let pop = guest_pop_ready().expect("mirrored ambient traffic must remain live during outage");

            if r.age_ms >= 500 {
                assert_eq!(
                    r.vel,
                    [0.0; 3],
                    "teammate must brake (clear stale vel) once coast exhausts at age={}ms",
                    r.age_ms
                );
                assert_eq!(
                    r.move_speed,
                    0.0,
                    "teammate must clear stale move_speed once coast exhausts at age={}ms",
                    r.age_ms
                );
                braked_ticks.set(braked_ticks.get() + 1);
                match frozen_x.get() {
                    None => {
                        frozen_x.set(Some(r.pos[0]));
                        mid_car_y.set(active_vehs[0].pos[1]);
                        mid_pop_veh_y.set(pop.vehs[0].pos[1]);
                        mid_pop_ped_y.set(pop.peds[0].pos[1]);
                        observed_mid_brake.set(true);
                    }
                    Some(fx) => {
                        assert!(
                            (r.pos[0] - fx).abs() < 1e-4,
                            "braked teammate position must stay frozen at {fx:.4}, drifted to {:.4} at age={}ms",
                            r.pos[0],
                            r.age_ms
                        );
                    }
                }
            }
            r.age_ms >= 2_500
        });

        let fx = frozen_x.get().expect("must observe braked state past 500 ms");
        assert!(
            fx >= cut_host_x - 1.5 && fx <= max_bounded_x,
            "frozen position must stay tightly bounded near pre-cut location: fx={fx:.2}, cut={cut_host_x:.2}, max={max_bounded_x:.2}"
        );
        assert!(observed_mid_brake.get() && braked_ticks.get() >= 50, "must sustain braked state across 0.5-2.5 s");
        let end_outage_remote = guest_host_slot().unwrap();
        assert!(end_outage_remote.age_ms >= 2_500 && end_outage_remote.age_ms <= 3_300);
        assert!(host_x.get() > fx + 6.0, "Host genuinely kept advancing during blackout: true={:.2} vs frozen={fx:.2}", host_x.get());

        // Confirm shared vehicle and ambient traffic kept advancing throughout the blackout.
        let end_car_y = guest_car_slot().unwrap().pos[1];
        let end_pop = guest_pop_ready().unwrap();
        let end_pop_veh_y = end_pop.vehs[0].pos[1];
        let end_pop_ped_y = end_pop.peds[0].pos[1];
        assert!(
            end_car_y > cut_car_y + 6.0 && end_car_y > mid_car_y.get() + 4.0,
            "shared vehicle must keep advancing during PlayerState blackout: cut={cut_car_y:.2}, mid={:.2}, end={end_car_y:.2}",
            mid_car_y.get()
        );
        assert!(
            end_pop_veh_y > cut_pop_veh_y + 4.0 && end_pop_veh_y > mid_pop_veh_y.get() + 2.5,
            "ambient traffic vehicle must keep advancing during PlayerState blackout: cut={cut_pop_veh_y:.2}, mid={:.2}, end={end_pop_veh_y:.2}",
            mid_pop_veh_y.get()
        );
        assert!(
            end_pop_ped_y > cut_pop_ped_y + 2.0 && end_pop_ped_y > mid_pop_ped_y.get() + 1.2,
            "ambient pedestrian must keep advancing during PlayerState blackout: cut={cut_pop_ped_y:.2}, mid={:.2}, end={end_pop_ped_y:.2}",
            mid_pop_ped_y.get()
        );

        // 4. Restore Host's PlayerState and verify smooth resumption with zero disappear/duplicate churn.
        link.lock().unwrap().drop_player_state_from = None;
        pump(5, "Host PlayerState resumes cleanly on Guest IPC", &|| {
            assert_eq!(b.header().remote_count, 1);
            assert_eq!(guest_joined.get(), 1);
            assert_eq!(guest_left.get(), 0);
            let Some(r) = guest_host_slot() else { return false };
            assert!(r.age_ms < u32::MAX, "must never vanish during resumption");
            let Some(v) = guest_car_slot() else { return false };
            let Some(p) = guest_pop_ready() else { return false };
            r.age_ms < 500
                && r.pos[0] > fx + 7.0
                && r.vel[0] > 3.5
                && r.move_speed > 3.5
                && v.pos[1] > end_car_y + 0.5
                && p.vehs[0].pos[1] > end_pop_veh_y + 0.3
                && p.peds[0].pos[1] > end_pop_ped_y + 0.2
        });

        assert_eq!(b.header().remote_count, 1);
        assert_eq!(b.header().vehicle_count, 1);
        assert_eq!(guest_joined.get(), 1);
        assert_eq!(guest_left.get(), 0);
        assert_eq!(a.game_to_client().dropped(), 0);
        assert_eq!(a.client_to_game().dropped(), 0);
        assert_eq!(b.game_to_client().dropped(), 0);
        assert_eq!(b.client_to_game().dropped(), 0);
    });
    drop((host, guest, a, b));
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn free_roam_handoff_borders_split_pause_reconnect_and_multipart_look() {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("session-free-roam-handoff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let link = Arc::new(Mutex::new(Link::default()));
    let endpoint = |port| Endpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let server = endpoint(14000);
    let bind = server.0;
    let host_addr = endpoint(14001).0;
    let guest_addr = endpoint(14002).0;
    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "test".into(),
            max_players: 2,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Medium,
            log_path: None,
        },
        server,
        bind,
    )
    .unwrap();
    let make = |name: &str, role, port| {
        let ipc_path = path.join(name).with_extension("ipc");
        let client = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "test".into(),
                name: name.into(),
                role,
                ipc_path: ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: None,
            },
            endpoint(port),
            bind,
        )
        .unwrap();
        (client, Ipc::open_existing(&ipc_path).unwrap())
    };
    let (mut host, a) = make("Host", Protagonist::Primary, 14001);
    let (mut guest, b) = make("Guest", Protagonist::Secondary, 14002);
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| srv.run(&stop, Some(90)));
        scope.spawn(|| host.run(&stop));
        scope.spawn(|| guest.run(&stop));
        let _stop = Stop(&stop);
        let start = Instant::now();

        let host_x = Cell::new(122.0f32);
        let guest_x = Cell::new(124.0f32);
        let host_flags = Cell::new(0u16);
        let guest_flags = Cell::new(0u16);
        let car_id = Cell::new(0u32);
        let host_in_car = Cell::new(false);
        let host_publish_car = Cell::new(true);
        let guest_in_car = Cell::new(false);
        let host_car_x = Cell::new(125.0f32);
        let guest_car_x = Cell::new(200.0f32);
        let guest_looks: std::cell::RefCell<Vec<coop_ipc::VehLookSlot>> = std::cell::RefCell::new(Vec::new());

        let push = |ipc: &Ipc, ev| {
            // SAFETY: this test is the sole game producer on each channel.
            assert!(unsafe { ipc.game_to_client().push(ev) });
        };

        let pump = |seconds, label: &str, ready: &dyn Fn() -> bool| {
            let since = Instant::now();
            loop {
                for (i, ipc) in [&a, &b].iter().enumerate() {
                    let is_host = i == 0;
                    let x = if is_host { host_x.get() } else { guest_x.get() };
                    let in_car = if is_host { host_in_car.get() } else { guest_in_car.get() };
                    let mut flags = if is_host { host_flags.get() } else { guest_flags.get() };
                    if in_car && car_id.get() != 0 {
                        flags |= pflag::IN_VEHICLE;
                    }
                    let mut sample = LocalSnapshot {
                        valid: 1,
                        role: i as u8 + 1,
                        time_ms: start.elapsed().as_millis() as u32 + 1,
                        flags,
                        model_key: 100 + i as u64,
                        pos: [x, 60.0, 3.0],
                        health: 200,
                        max_health: 200,
                        vehicle_net_id: if in_car { car_id.get() } else { 0 },
                        seat: if in_car { coop_proto::DRIVER_SEAT } else { 0 },
                        ..Default::default()
                    };
                    if is_host {
                        sample.outfit.hash = 0x9988;
                        sample.outfit.model = sample.model_key;
                        sample.outfit.count = 2;
                        sample.outfit.items[0].item = 11;
                        sample.outfit.items[1].item = 22;
                    }
                    if car_id.get() != 0 && in_car && (!is_host || host_publish_car.get()) {
                        let cx = if is_host { host_car_x.get() } else { guest_car_x.get() };
                        sample.owned[0] = coop_ipc::OwnedVehicle {
                            net_id: car_id.get(),
                            active: 1,
                            kind: coop_proto::VehicleKind::Ground as u8,
                            time_ms: sample.time_ms,
                            pos: [cx, 60.0, 3.0],
                            ..Default::default()
                        };
                    }
                    let mut pop = coop_ipc::LocalPopSnapshot::boxed_default();
                    pop.ped_count = 1;
                    pop.veh_count = 1;
                    pop.vehs[0] = coop_ipc::PopVehSlot {
                        active: 1,
                        net_id: 10,
                        model_hash: if is_host { 1010 } else { 3030 },
                        pos: [x + 4.0, 60.0, 3.0],
                        kind: coop_proto::PopVehKind::Ambient as u8,
                        veh_kind: coop_proto::VehicleKind::Ground as u8,
                        ..Default::default()
                    };
                    pop.peds[0] = coop_ipc::PopPedSlot {
                        active: 1,
                        net_id: 20,
                        model_hash: if is_host { 2020 } else { 4040 },
                        pos: [x + 5.0, 60.0, 3.0],
                        health: 200,
                        kind: coop_proto::PopPedKind::Ambient as u8,
                        ..Default::default()
                    };
                    ipc.write_pop_local(&pop);
                    ipc.write_local(&sample);
                    ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                    // SAFETY: this test is the sole game consumer of each client queue.
                    while unsafe { ipc.client_to_game().pop() }.is_some() {}
                    if !is_host {
                        // SAFETY: this test is the sole game consumer of `veh_look_c2g`.
                        while let Some(slot) = unsafe { ipc.pop_veh_look_from_client() } {
                            guest_looks.borrow_mut().push(slot);
                        }
                    }
                }
                if ready() {
                    break;
                }
                assert!(
                    since.elapsed() < Duration::from_secs(seconds),
                    "timed out: {label}, host_pop={:?}, guest_pop={:?}, guest_veh={:?}",
                    a.read_pop_remote_boxed().map(|p| (p.zone, p.vehs[0].model_hash, p.peds[0].model_hash)),
                    b.read_pop_remote_boxed().map(|p| (p.zone, p.vehs[0].model_hash, p.peds[0].model_hash)),
                    b.read_client().map(|c| (c.vehicles[0].active, c.vehicles[0].owner_id, c.vehicles[0].pos[0]))
                );
                thread::sleep(Duration::from_millis(20));
            }
        };

        let host_owns_pop = || {
            b.read_pop_remote_boxed().is_some_and(|p| {
                p.zone.owner_id == a.header().local_player_id
                    && p.zone.solo == 0
                    && p.zone.veh_count == 1
                    && p.zone.ped_count == 1
                    && p.vehs[0].model_hash == 1010
                    && p.peds[0].model_hash == 2020
            }) && a
                .read_pop_remote_boxed()
                .is_some_and(|p| p.zone.is_owner != 0 && p.zone.solo == 0 && p.zone.veh_count == 0 && p.zone.ped_count == 0)
        };

        pump(6, "initial couple and mirrored host population", &|| {
            a.header().remote_count == 1 && b.header().remote_count == 1 && host_owns_pop()
        });

        // 1. A -> B -> A shared vehicle handoff with delayed/undelivered first-tenure VehicleState.
        link.lock().unwrap().capture_veh_state_from = Some(host_addr);
        push(
            &a,
            IpcEvent::vehicle_register(42, 77777, coop_proto::VehicleKind::Ground as u8, [124.0, 60.0, 3.0], 0.0),
        );
        let guest_car = || {
            read_client_consistent(&b)
                .vehicles
                .into_iter()
                .find(|v| v.active != 0 && v.model == 77777)
        };
        let host_car = || {
            read_client_consistent(&a)
                .vehicles
                .into_iter()
                .find(|v| v.active != 0 && v.model == 77777)
        };
        pump(4, "shared car registered by Host", &|| guest_car().is_some() && host_car().is_some());
        let vid = guest_car().unwrap().net_id;
        car_id.set(vid);
        host_in_car.set(true);
        host_car_x.set(125.0);
        // Wait until Link captures at least one sealed first-tenure VehicleState from Host (never delivered to server!).
        pump(4, "capture undelivered first-tenure VehicleState from Host", &|| {
            !link.lock().unwrap().captured_veh_states.is_empty()
        });
        // Host exits driver seat; Guest takes control (A -> B) and drives v1 to x=200.0.
        host_in_car.set(false);
        link.lock().unwrap().capture_veh_state_from = None;
        let host_id = a.header().local_player_id;
        let guest_id = b.header().local_player_id;
        pump(2, "Host exits driver seat", &|| {
            b.read_client().is_some_and(|c| c.remotes[0].active != 0 && c.remotes[0].flags & pflag::IN_VEHICLE == 0)
        });
        push(&b, IpcEvent::vehicle_request_control(vid, coop_proto::DRIVER_SEAT));
        guest_in_car.set(true);
        guest_car_x.set(200.0);
        pump(5, "Guest takes control and drives shared car to x=200", &|| {
            guest_car().is_some_and(|v| v.owner_id == guest_id)
                && host_car().is_some_and(|v| v.owner_id == guest_id && v.pos[0] > 195.0)
        });
        // Guest exits driver seat; Host regains control (B -> A).
        guest_in_car.set(false);
        pump(2, "Guest exits driver seat", &|| {
            a.read_client().is_some_and(|c| c.remotes[0].active != 0 && c.remotes[0].flags & pflag::IN_VEHICLE == 0)
        });
        host_car_x.set(212.0);
        host_publish_car.set(false);
        host_in_car.set(true);
        push(&a, IpcEvent::vehicle_request_control(vid, coop_proto::DRIVER_SEAT));
        pump(4, "Host regains control (B -> A)", &|| {
            host_car().is_some_and(|v| v.owner_id == host_id)
                && guest_car().is_some_and(|v| v.owner_id == host_id)
        });
        // Inject captured first-tenure VehicleState(x=125.0) right after B -> A!
        {
            let mut l = link.lock().unwrap();
            let late = std::mem::take(&mut l.captured_veh_states);
            assert!(!late.is_empty());
            let now = Instant::now();
            for (from, to, bytes) in late {
                l.pending.push(Packet { from, to, due: now, bytes });
            }
        }
        host_publish_car.set(true);
        pump(4, "late first-tenure VehicleState rejected and fresh tenure-2 advances to x=212", &|| {
            let v = guest_car().expect("shared car must stay active");
            assert_eq!(b.header().vehicle_count, 1, "shared car must never duplicate");
            assert!(
                v.pos[0] >= 195.0,
                "delayed first-tenure VehicleState rewound shared car on Guest IPC: pos_x={:.2}",
                v.pos[0]
            );
            v.owner_id == host_id && v.pos[0] >= 210.0
        });
        host_in_car.set(false);

        // 2. Out-of-order multipart VehicleAppearance (192 recipes -> multiple chunks, chunk 0 delayed +260 ms).
        link.lock().unwrap().delay_veh_look_chunk0 = true;
        let expected_recipes: Vec<u32> = (1..=coop_ipc::MAX_VEH_RECIPES as u32).collect();
        let look_slot = coop_ipc::VehLookSlot::new(false, vid, 1, 0x7788_99aa, &expected_recipes);
        // SAFETY: this test is the sole game producer on `veh_look_g2c`.
        assert!(unsafe { a.push_veh_look_to_client(&look_slot) });
        pump(5, "Guest reassembles out-of-order multipart VehicleAppearance", &|| {
            guest_looks.borrow().iter().any(|s| {
                s.is_pop == 0
                    && s.net_id == vid
                    && s.look_hash == 0x7788_99aa
                    && s.as_slice() == expected_recipes.as_slice()
            })
        });
        link.lock().unwrap().delay_veh_look_chunk0 = false;

        // 3. Repeated 128 m cell border crossings (x = 122 <-> 134): no owner churn or duplicate entities.
        for step in 0..4 {
            let x = if step % 2 == 0 { 134.0 } else { 122.0 };
            host_x.set(x);
            guest_x.set(x + 2.0);
            pump(4, "128 m border crossing keeps Host owner and single pop copy", &|| {
                host_owns_pop()
                    && b.read_pop_remote_boxed().is_some_and(|p| (p.vehs[0].pos[0] - (x + 4.0)).abs() < 3.0)
            });
        }

        // 4. Pause handover A -> B: Guest owns and Host mirrors B's 3030/4040 with zero stale 1010/2020 or duplicates.
        host_flags.set(pflag::PAUSED);
        pump(6, "pause handover A -> B cleanly switches mirrored population", &|| {
            b.read_pop_remote_boxed().is_some_and(|p| {
                p.zone.owner_id == guest_id && p.zone.is_owner != 0 && p.zone.solo == 0 && p.zone.veh_count == 0 && p.zone.ped_count == 0
            }) && a.read_pop_remote_boxed().is_some_and(|p| {
                p.zone.owner_id == guest_id
                    && p.zone.is_owner == 0
                    && p.zone.solo == 0
                    && p.zone.veh_count == 1
                    && p.zone.ped_count == 1
                    && p.vehs[0].model_hash == 3030
                    && p.peds[0].model_hash == 4040
            })
        });

        // 5. >350 m separation -> solo clear on both peers -> reunion -> same-endpoint Guest reconnect.
        host_flags.set(0);
        host_x.set(122.0);
        guest_x.set(520.0);
        pump(6, ">350 m separation clears mirrored population into solo on both peers", &|| {
            a.read_pop_remote_boxed().is_some_and(|p| p.zone.solo != 0 && p.zone.veh_count == 0 && p.zone.ped_count == 0)
                && b.read_pop_remote_boxed().is_some_and(|p| p.zone.solo != 0 && p.zone.veh_count == 0 && p.zone.ped_count == 0)
        });
        host_x.set(518.0);
        pump(6, "reunion after >350 m separation restores coupled population", &|| {
            a.read_pop_remote_boxed().is_some_and(|p| p.zone.solo == 0)
                && b.read_pop_remote_boxed().is_some_and(|p| p.zone.solo == 0 && (p.zone.is_owner != 0 || (p.zone.veh_count == 1 && p.zone.ped_count == 1)))
        });

        // Same-endpoint Guest reconnect must replay non-rewound shared vehicle, full 192-recipe look, outfit, and population.
        guest_looks.borrow_mut().clear();
        link.lock().unwrap().drop_reliable_from = Some(guest_addr);
        pump(7, "Guest reliable reset on same endpoint", &|| !b.header().server_connected && a.header().remote_count == 1);
        link.lock().unwrap().drop_reliable_from = None;
        pump(7, "Guest same-endpoint resume replays vehicle, multipart look, outfit, and population", &|| {
            b.header().server_connected
                && b.header().remote_count == 1
                && b.header().vehicle_count == 1
                && guest_car().is_some_and(|v| v.net_id == vid && v.owner_id == host_id && v.pos[0] >= 210.0)
                && b.read_client().is_some_and(|c| {
                    c.remotes.iter().any(|r| r.active != 0 && r.outfit.hash == 0x9988 && r.outfit.count == 2)
                })
                && guest_looks.borrow().iter().any(|s| {
                    s.is_pop == 0
                        && s.net_id == vid
                        && s.look_hash == 0x7788_99aa
                        && s.as_slice() == expected_recipes.as_slice()
                })
                && b.read_pop_remote_boxed().is_some_and(|p| {
                    p.zone.solo == 0 && (p.zone.is_owner != 0 || (p.zone.veh_count == 1 && p.zone.ped_count == 1))
                })
        });
    });
    drop((host, guest, a, b));
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn two_synthetic_coop_missions_end_to_end_with_retry_abandon_reconnect_and_inspect_json() {
    use coop_ipc::{StoryOutcome, StoryPhase};
    use coop_proto::{PRIMARY_MODEL_KEY, SECONDARY_MODEL_KEY, activity};
    use std::process::Command;

    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("story-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let link = Arc::new(Mutex::new(Link::default()));
    let endpoint = |port| Endpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let server = endpoint(17000);
    let bind = server.0;
    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "test".into(),
            max_players: 2,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Medium,
            log_path: None,
        },
        server,
        bind,
    )
    .unwrap();
    let make = |name: &str, role, port| {
        let ipc_path = path.join(name).with_extension("ipc");
        let client = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "test".into(),
                name: name.into(),
                role,
                ipc_path: ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: None,
            },
            endpoint(port),
            bind,
        )
        .unwrap();
        let ipc = Ipc::open_existing(&ipc_path).unwrap();
        (client, ipc, ipc_path)
    };
    let (mut host, a, host_ipc_path) = make("Host", Protagonist::Primary, 17001);
    let (mut guest, b, guest_ipc_path) = make("Guest", Protagonist::Secondary, 17002);
    let guest_addr = endpoint(17002).0;
    let stop_srv = AtomicBool::new(false);
    let stop_host = AtomicBool::new(false);
    let stop_guest = AtomicBool::new(false);

    let inspect_cli_json = |ipc_path: &std::path::Path| -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_coop-client"))
            .args(["inspect", "--once", "--json", "--ipc"])
            .arg(ipc_path)
            .output()
            .expect("spawn coop-client inspect --once --json");
        assert!(
            out.status.success(),
            "inspect CLI failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("utf8 json")
    };

    thread::scope(|scope| {
        scope.spawn(|| srv.run(&stop_srv, Some(60)));
        scope.spawn(|| host.run(&stop_host));
        scope.spawn(|| guest.run(&stop_guest));
        let _stop_srv = Stop(&stop_srv);
        let _stop_host = Stop(&stop_host);
        let _stop_guest = Stop(&stop_guest);

        let start = Instant::now();
        let host_flags = Cell::new(0u16);
        let guest_flags = Cell::new(0u16);
        let host_alive = Cell::new(true);

        let push = |ipc: &Ipc, ev| {
            // SAFETY: sole test producer on each IPC queue.
            assert!(unsafe { ipc.game_to_client().push(ev) });
        };

        let pump = |seconds, label: &str, ready: &dyn Fn() -> bool| {
            let since = Instant::now();
            loop {
                let t_ms = start.elapsed().as_millis() as u32 + 1;
                if host_alive.get() {
                    a.write_local(&LocalSnapshot {
                        valid: 1,
                        role: 1,
                        time_ms: t_ms,
                        flags: host_flags.get(),
                        model_key: PRIMARY_MODEL_KEY,
                        pos: [50.0, 60.0, 3.0],
                        health: 200,
                        max_health: 200,
                        ..Default::default()
                    });
                    a.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                    // SAFETY: sole consumer.
                    while unsafe { a.client_to_game().pop() }.is_some() {}
                }
                b.write_local(&LocalSnapshot {
                    valid: 1,
                    role: 2,
                    time_ms: t_ms,
                    flags: guest_flags.get(),
                    model_key: SECONDARY_MODEL_KEY,
                    pos: [54.0, 60.0, 3.0],
                    health: 200,
                    max_health: 200,
                    ..Default::default()
                });
                b.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                // SAFETY: sole consumer.
                while unsafe { b.client_to_game().pop() }.is_some() {}
                if ready() {
                    break;
                }
                assert!(
                    since.elapsed() < Duration::from_secs(seconds),
                    "timed out: {label}, host_story={:?}, guest_story={:?}",
                    a.read_story(),
                    b.read_story()
                );
                thread::sleep(Duration::from_millis(20));
            }
        };

        // 0. Both connect cleanly in Idle; free-roam Holdout works normally before any mission.
        pump(5, "both connected in StoryPhase::Idle", &|| {
            a.header().server_connected
                && b.header().server_connected
                && a.read_story().is_some_and(|s| s.is_valid() && s.host_id == a.header().local_player_id && s.story_phase() == StoryPhase::Idle)
                && b.read_story().is_some_and(|s| s.is_valid() && s.host_id == a.header().local_player_id && s.story_phase() == StoryPhase::Idle)
        });
        let host_id = a.header().local_player_id;
        let sess = read_story_consistent(&a).session_id;
        assert!(sess != 0);

        a.submit_activity_cmd(activity::ACTION_START, activity::KIND_HOLDOUT, 30);
        pump(4, "free-roam Holdout starts while StoryPhase::Idle", &|| {
            b.read_pop_remote_boxed().is_some_and(|p| p.activity.state != 0)
        });

        // Guest spoofed IN_MISSION + StoryCmd must never start or mutate story state.
        guest_flags.set(pflag::IN_MISSION);
        push(&b, IpcEvent::story_confirm_complete(sess, 1, 1, 1));
        thread::sleep(Duration::from_millis(120));
        assert_eq!(read_story_consistent(&a).story_phase(), StoryPhase::Idle);
        guest_flags.set(0);

        // ---- MISSION 1: Active -> Objective -> Cutscene -> Out-of-phase guard -> Double-Click Retry -> Guest Reconnect -> Clear Obj -> Pending -> Stale-Attempt Complete Guard -> Complete ----
        host_flags.set(pflag::IN_MISSION);
        pump(5, "Mission 1 enters Active and cancels free-roam Holdout", &|| {
            a.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Active && s.mission_seq == 1 && s.attempt_seq == 1)
                && b.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Active && s.mission_seq == 1 && s.attempt_seq == 1)
                && b.read_pop_remote_boxed().is_some_and(|p| p.activity.state == 0)
        });

        // Host marks explicit waypoint objective from F1 (bound to live snapshot attempt & revision).
        let obj1 = [320.0, -180.0, 14.5];
        let snap_m1_a1 = read_story_consistent(&a);
        push(&a, IpcEvent::story_cmd_for(&snap_m1_a1, coop_ipc::StoryAction::SetObjective, Some(obj1)));
        pump(4, "Mission 1 explicit objective replicated to both IPCs", &|| {
            a.read_story().is_some_and(|s| s.objective() == Some(obj1))
                && b.read_story().is_some_and(|s| s.objective() == Some(obj1))
        });

        // Real CLI `coop-client inspect --once --json` check on Guest IPC during active Mission 1.
        let guest_json = inspect_cli_json(&guest_ipc_path);
        assert!(guest_json.contains("\"version\":28"), "{guest_json}");
        assert!(guest_json.contains("\"magic\":\"LARPC28\""), "{guest_json}");
        assert!(guest_json.contains("\"struct_size\":309952"), "{guest_json}");
        assert!(guest_json.contains("\"pop_funnel\":"), "{guest_json}");
        assert!(guest_json.contains("\"local_anim\":"), "{guest_json}");
        assert!(guest_json.contains("\"story\":{\"valid\":true"), "{guest_json}");
        assert!(guest_json.contains("\"phase\":\"Active\",\"phase_code\":1"), "{guest_json}");
        assert!(guest_json.contains("\"mission_seq\":1,\"attempt_seq\":1"), "{guest_json}");
        assert!(guest_json.contains("\"objective\":[320.000,-180.000,14.500]"), "{guest_json}");
        assert!(!guest_json.contains("cash") && !guest_json.contains("balance") && !guest_json.contains("reward"), "{guest_json}");

        // Host cutscene -> both see Cutscene; back to Active.
        host_flags.set(pflag::IN_MISSION | pflag::IN_CUTSCENE);
        pump(4, "Mission 1 Cutscene", &|| {
            b.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Cutscene && s.mission_seq == 1)
        });
        host_flags.set(pflag::IN_MISSION);
        pump(4, "Mission 1 returns Active after Cutscene", &|| {
            a.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Active && s.mission_seq == 1)
                && b.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Active && s.mission_seq == 1)
        });

        // Out-of-phase ConfirmComplete while Active must be ignored.
        let snap_active = read_story_consistent(&a);
        let rev_before_bad = snap_active.revision;
        push(&a, IpcEvent::story_cmd_for(&snap_active, coop_ipc::StoryAction::ConfirmComplete, None));
        thread::sleep(Duration::from_millis(120));
        let b_after_bad = read_story_consistent(&b);
        assert_eq!(b_after_bad.story_phase(), StoryPhase::Active);
        assert_eq!(b_after_bad.revision, rev_before_bad);

        // Rapid double-click Retry against the SAME (attempt=1, revision): must bump ONLY ONCE (1 -> 2, never 3)!
        let double_retry = IpcEvent::story_cmd_for(&snap_active, coop_ipc::StoryAction::ConfirmRetry, None);
        push(&a, double_retry);
        push(&a, double_retry);
        pump(4, "Mission 1 explicit double-click Retry increments attempt_seq once and clears objective", &|| {
            a.read_story().is_some_and(|s| s.mission_seq == 1 && s.attempt_seq == 2 && s.objective().is_none())
                && b.read_story().is_some_and(|s| s.mission_seq == 1 && s.attempt_seq == 2 && s.objective().is_none())
        });
        thread::sleep(Duration::from_millis(160));
        assert_eq!(read_story_consistent(&b).attempt_seq, 2, "double-click Retry must never jump from attempt 1 to 3");

        // Set fresh post-retry objective, isolate Guest on same endpoint, verify IPC wipe & full reconnect recovery!
        let obj2 = [410.0, -90.0, 12.0];
        let snap_a2 = read_story_consistent(&a);
        push(&a, IpcEvent::story_cmd_for(&snap_a2, coop_ipc::StoryAction::SetObjective, Some(obj2)));
        pump(4, "Mission 1 post-retry objective set", &|| {
            a.read_story().is_some_and(|s| s.objective() == Some(obj2))
                && b.read_story().is_some_and(|s| s.objective() == Some(obj2))
        });

        link.lock().unwrap().drop_reliable_from = Some(guest_addr);
        pump(8, "Guest link outage resets IPC StorySnapshot cleanly", &|| {
            !b.header().server_connected && b.read_story().is_some_and(|s| !s.is_valid() && s.story_phase() == StoryPhase::Idle)
        });
        link.lock().unwrap().drop_reliable_from = None;
        pump(8, "Guest same-endpoint reconnect recovers Mission 1 attempt 2 and objective", &|| {
            b.header().server_connected
                && b.read_story().is_some_and(|s| {
                    s.is_valid()
                        && s.host_id == host_id
                        && s.story_phase() == StoryPhase::Active
                        && s.mission_seq == 1
                        && s.attempt_seq == 2
                        && s.objective() == Some(obj2)
                })
        });

        // Explicit ClearObjective.
        let snap_a2_obj = read_story_consistent(&a);
        push(&a, IpcEvent::story_cmd_for(&snap_a2_obj, coop_ipc::StoryAction::ClearObjective, None));
        pump(4, "Mission 1 ClearObjective", &|| {
            a.read_story().is_some_and(|s| s.objective().is_none())
                && b.read_story().is_some_and(|s| s.objective().is_none())
        });

        // Falling IN_MISSION -> PendingOutcome ONLY (never infers Completed!).
        host_flags.set(0);
        pump(4, "Mission 1 falling flag enters PendingOutcome without inferring Completed", &|| {
            a.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::PendingOutcome && s.mission_seq == 1 && s.story_outcome() == StoryOutcome::None
            }) && b.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::PendingOutcome && s.mission_seq == 1 && s.story_outcome() == StoryOutcome::None
            })
        });

        // Stale Attempt 1 ConfirmComplete arriving while Attempt 2 is PendingOutcome must be rejected!
        let snap_m1_pending = read_story_consistent(&a);
        push(&a, IpcEvent::story_confirm_complete(sess, 1, 1, snap_m1_pending.revision));
        thread::sleep(Duration::from_millis(120));
        assert_eq!(read_story_consistent(&b).story_phase(), StoryPhase::PendingOutcome);

        // Explicit ConfirmComplete bound to Attempt 2 settles Mission 1 cleanly; duplicate confirmation has zero effect.
        let complete_m1 = IpcEvent::story_cmd_for(&snap_m1_pending, coop_ipc::StoryAction::ConfirmComplete, None);
        push(&a, complete_m1);
        pump(4, "Mission 1 Confirmed Completed", &|| {
            a.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::Idle
                    && s.mission_seq == 0
                    && s.story_outcome() == StoryOutcome::Completed
                    && s.last_outcome_mission_seq == 1
                    && s.last_outcome_attempt_seq == 2
            }) && b.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::Idle
                    && s.mission_seq == 0
                    && s.story_outcome() == StoryOutcome::Completed
                    && s.last_outcome_mission_seq == 1
                    && s.last_outcome_attempt_seq == 2
            })
        });
        let rev_m1_done = read_story_consistent(&b).revision;
        push(&a, complete_m1);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(read_story_consistent(&b).revision, rev_m1_done, "duplicate ConfirmComplete must be no-op");

        let host_json = inspect_cli_json(&host_ipc_path);
        assert!(host_json.contains("\"last_outcome\":\"Completed\",\"last_outcome_code\":1,\"last_outcome_mission_seq\":1,\"last_outcome_attempt_seq\":2"), "{host_json}");

        // ---- MISSION 2 (generic second mission): Active -> Paused -> Pending -> Armed Retry -> Active (same m=2, a=2) -> Pending -> Abandon ----
        host_flags.set(pflag::IN_MISSION);
        pump(4, "Mission 2 starts generically at mission_seq=2 attempt=1", &|| {
            a.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Active && s.mission_seq == 2 && s.attempt_seq == 1)
                && b.read_story().is_some_and(|s| {
                    s.story_phase() == StoryPhase::Active
                        && s.mission_seq == 2
                        && s.attempt_seq == 1
                        && s.story_outcome() == StoryOutcome::None
                })
        });
        host_flags.set(pflag::IN_MISSION | pflag::PAUSED);
        pump(4, "Mission 2 Paused", &|| {
            b.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Paused && s.mission_seq == 2)
        });
        host_flags.set(0);
        pump(4, "Mission 2 drops to PendingOutcome", &|| {
            a.read_story().is_some_and(|s| s.story_phase() == StoryPhase::PendingOutcome && s.mission_seq == 2 && !s.retry_armed())
                && b.read_story().is_some_and(|s| s.story_phase() == StoryPhase::PendingOutcome && s.mission_seq == 2 && !s.retry_armed())
        });
        let snap_m2_pend = read_story_consistent(&a);
        push(&a, IpcEvent::story_cmd_for(&snap_m2_pend, coop_ipc::StoryAction::ConfirmRetry, None));
        pump(4, "Mission 2 Retry armed in PendingOutcome", &|| {
            b.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::PendingOutcome && s.mission_seq == 2 && s.attempt_seq == 2 && s.retry_armed()
            })
        });
        host_flags.set(pflag::IN_MISSION);
        pump(4, "Mission 2 resumes same mission_seq=2 at attempt_seq=2", &|| {
            a.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::Active && s.mission_seq == 2 && s.attempt_seq == 2 && !s.retry_armed()
            }) && b.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::Active && s.mission_seq == 2 && s.attempt_seq == 2 && !s.retry_armed()
            })
        });
        host_flags.set(0);
        pump(4, "Mission 2 drops to PendingOutcome before Abandon", &|| {
            a.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::PendingOutcome && s.mission_seq == 2 && s.attempt_seq == 2 && !s.retry_armed()
            }) && b.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::PendingOutcome && s.mission_seq == 2 && s.attempt_seq == 2 && !s.retry_armed()
            })
        });
        let snap_m2_pend2 = read_story_consistent(&a);
        push(&a, IpcEvent::story_cmd_for(&snap_m2_pend2, coop_ipc::StoryAction::ConfirmAbandon, None));
        pump(4, "Mission 2 explicitly Abandoned", &|| {
            b.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::Idle
                    && s.story_outcome() == StoryOutcome::Abandoned
                    && s.last_outcome_mission_seq == 2
                    && s.last_outcome_attempt_seq == 2
            })
        });

        // Free-roam Holdout works again after Mission 2 settles to Idle.
        a.submit_activity_cmd(activity::ACTION_START, activity::KIND_HOLDOUT, 30);
        pump(4, "free-roam Holdout resumes after Mission 2 settles to Idle", &|| {
            b.read_pop_remote_boxed().is_some_and(|p| p.activity.state != 0)
        });

        // ---- MISSION 3 + Clean Host Exit -> Guest sees HostLeft via IPC and inspect JSON ----
        host_flags.set(pflag::IN_MISSION);
        pump(4, "Mission 3 starts at mission_seq=3", &|| {
            b.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Active && s.mission_seq == 3 && s.attempt_seq == 1)
        });
        host_alive.set(false);
        stop_host.store(true, Relaxed);
        pump(5, "Host clean exit transitions Guest StorySnapshot to HostLeft", &|| {
            b.read_story().is_some_and(|s| {
                s.is_valid()
                    && s.host_id == 0
                    && !s.host_connected()
                    && s.story_phase() == StoryPhase::Idle
                    && s.story_outcome() == StoryOutcome::HostLeft
                    && s.last_outcome_mission_seq == 3
                    && s.last_outcome_attempt_seq == 1
            })
        });
        let guest_left_json = inspect_cli_json(&guest_ipc_path);
        assert!(guest_left_json.contains("\"host_id\":0"), "{guest_left_json}");
        assert!(guest_left_json.contains("\"host_connected\":false"), "{guest_left_json}");
        assert!(guest_left_json.contains("\"last_outcome\":\"HostLeft\",\"last_outcome_code\":3,\"last_outcome_mission_seq\":3,\"last_outcome_attempt_seq\":1"), "{guest_left_json}");
    });
    // Clean Guest shutdown resets StorySnapshot in IPC.
    assert_eq!(b.read_story(), Some(coop_ipc::StorySnapshot::default()));
    drop((host, guest, a, b));
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn four_real_clients_any_extra_role_change_and_reconnect_never_duplicate_protagonists() {
    use coop_ipc::{StoryOutcome, StoryPhase};

    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("four-any-clients-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();

    let link = Arc::new(Mutex::new(Link::default()));
    let endpoint = |port| Endpoint(SocketAddr::from(([127, 0, 0, 1], port)), link.clone());
    let server_ep = endpoint(12000);
    let bind = server_ep.0;
    let mut srv = Server::with_transport(
        &ServerConfig {
            bind,
            secret: "test".into(),
            max_players: 4,
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "CLEAR".into(),
            pop_profile: PopProfile::Full,
            log_path: None,
        },
        server_ep,
        bind,
    )
    .unwrap();

    struct LivePeer {
        name: String,
        port: u16,
        ipc: Ipc,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
        flags: u16,
        model_key: u64,
        pos: [f32; 3],
    }

    impl LivePeer {
        fn stop_clean(&mut self) {
            self.stop.store(true, Relaxed);
            if let Some(h) = self.handle.take() {
                h.join().unwrap();
            }
        }

        fn stop_abrupt_drop_goodbye(&mut self, link: &Arc<Mutex<Link>>) {
            let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
            link.lock().unwrap().isolated = Some(addr);
            self.stop.store(true, Relaxed);
            if let Some(h) = self.handle.take() {
                h.join().unwrap();
            }
            link.lock().unwrap().isolated = None;
        }
    }

    let spawn_peer = |name: &str, ipc_tag: &str, role: Protagonist, port: u16, model_key: u64, pos: [f32; 3]| -> LivePeer {
        let ipc_path = path.join(format!("{ipc_tag}.ipc"));
        let mut client = Client::with_transport(
            ClientConfig {
                server: bind.to_string(),
                secret: "test".into(),
                name: name.into(),
                role,
                ipc_path: ipc_path.clone(),
                log_path: None,
                fake_pos: None,
                fake_waypoint: None,
                feature_flags: coop_ipc::feature::DEFAULT,
                interp_delay_ms: None,
                duration_secs: None,
            },
            endpoint(port),
            bind,
        )
        .unwrap();
        let ipc = Ipc::open_existing(&ipc_path).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || client.run(&stop_bg));
        LivePeer {
            name: name.into(),
            port,
            ipc,
            stop,
            handle: Some(handle),
            flags: 0,
            model_key,
            pos,
        }
    };

    let stop_srv = AtomicBool::new(false);
    let _srv_guard = Stop(&stop_srv);
    thread::scope(|scope| {
        scope.spawn(|| srv.run(&stop_srv, Some(60)));
        let start = Instant::now();

        let push_ev = |ipc: &Ipc, ev: IpcEvent| {
            // SAFETY: this test is the sole game producer for each client IPC file.
            assert!(unsafe { ipc.game_to_client().push(ev) });
        };

        let pump = |peers: &[&LivePeer], seconds: u64, label: &str, ready: &dyn Fn(&[&LivePeer]) -> bool| {
            let since = Instant::now();
            loop {
                let now_ms = start.elapsed().as_millis() as u32 + 1;
                for peer in peers {
                    let hdr = peer.ipc.header();
                    let sample = LocalSnapshot {
                        valid: 1,
                        role: hdr.assigned_role,
                        engine_ok: 1,
                        time_ms: now_ms,
                        flags: peer.flags,
                        model_key: peer.model_key,
                        pos: peer.pos,
                        health: 200,
                        max_health: 200,
                        ..Default::default()
                    };
                    peer.ipc.write_local(&sample);
                    peer.ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                    // SAFETY: this test is the sole game consumer on each client IPC file.
                    while unsafe { peer.ipc.client_to_game().pop() }.is_some() {}
                }
                if ready(peers) {
                    return;
                }
                assert!(
                    since.elapsed() < Duration::from_secs(seconds),
                    "timed out: {label}; states={:?}",
                    peers
                        .iter()
                        .map(|p| {
                            let h = p.ipc.header();
                            let c = read_client_consistent(&p.ipc);
                            let r: Vec<(u8, u8)> = c
                                .remotes
                                .iter()
                                .filter(|s| s.active != 0)
                                .map(|s| (s.player_id, s.role))
                                .collect();
                            (p.name.as_str(), h.server_connected, h.local_player_id, h.assigned_role, r)
                        })
                        .collect::<Vec<_>>()
                );
                thread::sleep(Duration::from_millis(20));
            }
        };

        // Checks every live client's own IPC header AND remote table so NO view ever observes
        // a duplicated Primary or Secondary protagonist.
        let roster_matches = |peers: &[&LivePeer], expected: &[(&str, Protagonist)]| -> bool {
            if peers.len() != expected.len() {
                return false;
            }
            let mut own_ids = Vec::with_capacity(peers.len());
            let mut own_p = 0usize;
            let mut own_s = 0usize;
            let mut own_a = 0usize;
            for (peer, &(exp_name, exp_role)) in peers.iter().zip(expected.iter()) {
                assert_eq!(peer.name, exp_name);
                let h = peer.ipc.header();
                if !h.server_connected || h.local_player_id == 0 || h.assigned_role != exp_role as u8 {
                    return false;
                }
                own_ids.push(h.local_player_id);
                match exp_role {
                    Protagonist::Primary => own_p += 1,
                    Protagonist::Secondary => own_s += 1,
                    Protagonist::Any => own_a += 1,
                }
            }
            assert!(own_p <= 1 && own_s <= 1, "duplicate protagonist in expected set");
            // Distinct player IDs across all live peers.
            let mut sorted_ids = own_ids.clone();
            sorted_ids.sort_unstable();
            sorted_ids.dedup();
            if sorted_ids.len() != peers.len() {
                return false;
            }
            for peer in peers {
                let h = peer.ipc.header();
                let cs = read_client_consistent(&peer.ipc);
                let active: Vec<_> = cs.remotes.iter().filter(|r| r.active != 0 && r.player_id != 0).collect();
                if active.len() != peers.len() - 1 || usize::from(h.remote_count) != peers.len() - 1 {
                    return false;
                }
                let mut seen_ids = vec![h.local_player_id];
                let mut p_n = usize::from(h.assigned_role == Protagonist::Primary as u8);
                let mut s_n = usize::from(h.assigned_role == Protagonist::Secondary as u8);
                let mut a_n = usize::from(h.assigned_role == Protagonist::Any as u8);
                for r in active {
                    if seen_ids.contains(&r.player_id) {
                        return false;
                    }
                    seen_ids.push(r.player_id);
                    match r.role {
                        1 => p_n += 1,
                        2 => s_n += 1,
                        0 => a_n += 1,
                        _ => return false,
                    }
                }
                assert!(p_n <= 1, "client '{}' saw duplicate Primary ({p_n})!", peer.name);
                assert!(s_n <= 1, "client '{}' saw duplicate Secondary ({s_n})!", peer.name);
                if (p_n, s_n, a_n) != (own_p, own_s, own_a) {
                    return false;
                }
            }
            true
        };

        // 1. Four real clients join sequentially: Host(auto->Primary), Guest(auto->Secondary),
        //    Extra3(requests Primary->Any!), Extra4(requests Secondary->Any!).
        let mut host = spawn_peer("Host", "host-1", Protagonist::Any, 12001, 0xfbf1_dae4_1545_b75d, [10.0, 20.0, 3.0]);
        pump(&[&host], 5, "Host joins as Primary", &|ps| {
            roster_matches(ps, &[("Host", Protagonist::Primary)])
        });

        let mut guest = spawn_peer("Guest", "guest-1", Protagonist::Any, 12002, 0x6b13_b6b4_3f95_9856, [14.0, 20.0, 3.0]);
        pump(&[&host, &guest], 5, "Guest joins as Secondary", &|ps| {
            roster_matches(ps, &[("Host", Protagonist::Primary), ("Guest", Protagonist::Secondary)])
        });

        let mut extra3 = spawn_peer("Extra3", "extra3-1", Protagonist::Primary, 12003, 0x8a7a_70e9_6c6f_56a8, [18.0, 20.0, 3.0]);
        let mut extra4 = spawn_peer("Extra4", "extra4-1", Protagonist::Secondary, 12004, 0xe6cb_a91c_740f_aa34, [22.0, 20.0, 3.0]);
        pump(
            &[&host, &guest, &extra3, &extra4],
            6,
            "3rd/4th real clients requesting Primary/Secondary both land on Any with zero protagonist duplication",
            &|ps| {
                roster_matches(
                    ps,
                    &[
                        ("Host", Protagonist::Primary),
                        ("Guest", Protagonist::Secondary),
                        ("Extra3", Protagonist::Any),
                        ("Extra4", Protagonist::Any),
                    ],
                )
            },
        );
        let host_id = host.ipc.header().local_player_id;

        // 2. Story isolation: Primary starts a live mission + objective; Extra3 (Any) raises
        //    IN_MISSION and injects StoryCmd -> neither hijacks host authority nor touches StorySnapshot.
        host.flags = pflag::IN_MISSION;
        pump(&[&host, &guest, &extra3, &extra4], 5, "all 4 clients observe Primary's live mission", &|ps| {
            ps.iter().all(|p| {
                p.ipc
                    .read_story()
                    .is_some_and(|s| s.is_valid() && s.host_id == host_id && s.story_phase() == StoryPhase::Active && s.mission_seq == 1)
            })
        });
        let host_obj = [250.0, -110.0, 15.0];
        let snap_m1 = read_story_consistent(&host.ipc);
        push_ev(&host.ipc, IpcEvent::story_cmd_for(&snap_m1, coop_ipc::StoryAction::SetObjective, Some(host_obj)));
        pump(&[&host, &guest, &extra3, &extra4], 5, "all 4 clients replicate Primary's objective", &|ps| {
            ps.iter().all(|p| p.ipc.read_story().is_some_and(|s| s.objective() == Some(host_obj)))
        });

        let extra_snap = read_story_consistent(&extra3.ipc);
        extra3.flags = pflag::IN_MISSION;
        push_ev(&extra3.ipc, IpcEvent::story_cmd_for(&extra_snap, coop_ipc::StoryAction::ConfirmAbandon, None));
        push_ev(&extra3.ipc, IpcEvent::story_cmd_for(&extra_snap, coop_ipc::StoryAction::SetObjective, Some([1.0, 2.0, 3.0])));
        let hold_until = Instant::now() + Duration::from_millis(450);
        pump(&[&host, &guest, &extra3, &extra4], 3, "hold while verifying Extra3 cannot mutate StorySnapshot", &|_| {
            Instant::now() >= hold_until
        });
        for p in [&host, &guest, &extra3, &extra4] {
            let s = read_story_consistent(&p.ipc);
            assert_eq!(s.host_id, host_id, "Extra3 must never hijack story host on '{}'", p.name);
            assert_eq!(s.story_phase(), StoryPhase::Active);
            assert_eq!(s.mission_seq, 1);
            assert_eq!(s.objective(), Some(host_obj));
            assert_eq!(s.story_outcome(), StoryOutcome::None);
        }
        extra3.flags = 0;

        // 3. Role-change attempts by real Extra3 client:
        //    (a) Clean stop + reconnect on new port requesting Primary -> stays Any.
        extra3.stop_clean();
        extra3 = spawn_peer("Extra3", "extra3-2", Protagonist::Primary, 12005, 0x8a7a_70e9_6c6f_56a8, [18.0, 20.0, 3.0]);
        pump(&[&host, &guest, &extra3, &extra4], 6, "Extra3 clean role-change to Primary stays Any", &|ps| {
            roster_matches(
                ps,
                &[
                    ("Host", Protagonist::Primary),
                    ("Guest", Protagonist::Secondary),
                    ("Extra3", Protagonist::Any),
                    ("Extra4", Protagonist::Any),
                ],
            )
        });
        //    (b) Abrupt crash + port-rebind requesting Secondary (evicts live Extra3 via dup_ids!) -> stays Any.
        extra3.stop_abrupt_drop_goodbye(&link);
        extra3 = spawn_peer("Extra3", "extra3-3", Protagonist::Secondary, 12006, 0x8a7a_70e9_6c6f_56a8, [18.0, 20.0, 3.0]);
        pump(&[&host, &guest, &extra3, &extra4], 6, "Extra3 abrupt port-rebind requesting Secondary stays Any", &|ps| {
            roster_matches(
                ps,
                &[
                    ("Host", Protagonist::Primary),
                    ("Guest", Protagonist::Secondary),
                    ("Extra3", Protagonist::Any),
                    ("Extra4", Protagonist::Any),
                ],
            )
        });

        // 4a. Same-endpoint link outage & resume of Extra3 (Any) recovers role Any + live StorySnapshot.
        let extra3_addr = SocketAddr::from(([127, 0, 0, 1], extra3.port));
        link.lock().unwrap().drop_reliable_from = Some(extra3_addr);
        pump(&[&host, &guest, &extra3, &extra4], 8, "Extra3 same-endpoint outage disconnects cleanly", &|ps| {
            !ps[2].ipc.header().server_connected
        });
        link.lock().unwrap().drop_reliable_from = None;
        pump(
            &[&host, &guest, &extra3, &extra4],
            8,
            "Extra3 same-endpoint reconnect resumes as Any with live StorySnapshot",
            &|ps| {
                roster_matches(
                    ps,
                    &[
                        ("Host", Protagonist::Primary),
                        ("Guest", Protagonist::Secondary),
                        ("Extra3", Protagonist::Any),
                        ("Extra4", Protagonist::Any),
                    ],
                ) && ps[2]
                    .ipc
                    .read_story()
                    .is_some_and(|s| s.is_valid() && s.host_id == host_id && s.mission_seq == 1 && s.objective() == Some(host_obj))
            },
        );

        // 4b. Abrupt crash + port-rebind of Host (Primary) requesting auto (Any) while Guest/Extra3/Extra4 live:
        //     Host reclaims Primary without duplicating Secondary or promoting Any extras.
        host.stop_abrupt_drop_goodbye(&link);
        host = spawn_peer("Host", "host-2", Protagonist::Any, 12007, 0xfbf1_dae4_1545_b75d, [10.0, 20.0, 3.0]);
        pump(&[&host, &guest, &extra3, &extra4], 6, "Host port-rebind with auto reclaims Primary with zero duplicates", &|ps| {
            roster_matches(
                ps,
                &[
                    ("Host", Protagonist::Primary),
                    ("Guest", Protagonist::Secondary),
                    ("Extra3", Protagonist::Any),
                    ("Extra4", Protagonist::Any),
                ],
            )
        });

        // 4c. Guest (Secondary) leaves cleanly -> Extra3 abrupt reconnect with auto (Any) stays Any
        //     (never hijacks vacant Secondary unexpectedly); then Extra3 explicitly requesting Secondary
        //     takes vacant Secondary cleanly; finally Guest rejoins requesting Secondary -> gets Any!
        guest.stop_clean();
        pump(&[&host, &extra3, &extra4], 6, "Guest clean leave shrinks roster cleanly", &|ps| {
            roster_matches(
                ps,
                &[
                    ("Host", Protagonist::Primary),
                    ("Extra3", Protagonist::Any),
                    ("Extra4", Protagonist::Any),
                ],
            )
        });

        extra3.stop_abrupt_drop_goodbye(&link);
        extra3 = spawn_peer("Extra3", "extra3-4", Protagonist::Any, 12008, 0x8a7a_70e9_6c6f_56a8, [18.0, 20.0, 3.0]);
        pump(
            &[&host, &extra3, &extra4],
            6,
            "Extra3 port-rebind with auto stays Any even while Secondary is temporarily vacant",
            &|ps| {
                roster_matches(
                    ps,
                    &[
                        ("Host", Protagonist::Primary),
                        ("Extra3", Protagonist::Any),
                        ("Extra4", Protagonist::Any),
                    ],
                )
            },
        );

        extra3.stop_clean();
        extra3 = spawn_peer("Extra3", "extra3-5", Protagonist::Secondary, 12009, 0x6b13_b6b4_3f95_9856, [18.0, 20.0, 3.0]);
        pump(
            &[&host, &extra3, &extra4],
            6,
            "Extra3 explicitly requesting vacant Secondary acquires Secondary cleanly",
            &|ps| {
                roster_matches(
                    ps,
                    &[
                        ("Host", Protagonist::Primary),
                        ("Extra3", Protagonist::Secondary),
                        ("Extra4", Protagonist::Any),
                    ],
                )
            },
        );

        guest = spawn_peer("Guest", "guest-2", Protagonist::Secondary, 12010, 0x1ac3_3233_2a7e_7c3f, [14.0, 20.0, 3.0]);
        pump(
            &[&host, &extra3, &extra4, &guest],
            6,
            "Guest rejoining requesting now-occupied Secondary lands on Any with zero duplicate protagonists",
            &|ps| {
                roster_matches(
                    ps,
                    &[
                        ("Host", Protagonist::Primary),
                        ("Extra3", Protagonist::Secondary),
                        ("Extra4", Protagonist::Any),
                        ("Guest", Protagonist::Any),
                    ],
                )
            },
        );

        host.stop_clean();
        guest.stop_clean();
        extra3.stop_clean();
        extra4.stop_clean();
        stop_srv.store(true, Relaxed);
    });

    std::fs::remove_dir_all(path).unwrap();
}
