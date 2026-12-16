//! Isolated end-to-end network test combining simultaneous Story Mission authority,
//! Party Wanted escalation/clear, differentiated Police (on-foot + cruiser) vs. Mission
//! NPCs/vehicles, cutscenes, attempt retries, lossy WAN reconnect, mission outcome, and clean exit.
//!
//! Runs strictly on an in-process simulated WAN link with real `coop-server`, real `coop-client`,
//! and isolated temporary IPC files (zero game launch, zero real UDP ports, zero production edits).

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use coop_client::client::{Client, ClientConfig};
use coop_ipc::{
    EventKind, Ipc, IpcEvent, LocalPopSnapshot, LocalSnapshot, PopPedSlot, PopVehSlot,
    RemotePopSnapshot, StoryOutcome, StoryPhase, StorySnapshot,
};
use coop_proto::transport::Datagram;
use coop_proto::{
    DRIVER_SEAT, PRIMARY_MODEL_KEY, PopPedKind, PopProfile, PopVehKind, Protagonist,
    SECONDARY_MODEL_KEY, VehicleKind, pflag, pop_pflag, vflag,
};
use coop_server::server::{Server, ServerConfig};

const SECRET: &str = "combined-mission-police-qa";
const MODEL_POLICE_CRUISER: u64 = 0x5511_0001_aa00_0001;
const MODEL_MISSION_VAN: u64 = 0x5511_0002_bb00_0002;
const MODEL_COP_DRIVER: u64 = 0x7711_0001_cc00_0001;
const MODEL_COP_FOOT: u64 = 0x7711_0002_cc00_0002;
const MODEL_MISSION_HOSTILE: u64 = 0x8811_0001_dd00_0001;
const MODEL_MISSION_FRIENDLY: u64 = 0x8811_0002_ee00_0002;
const WEAPON_PISTOL: u32 = 0x362c_337e;

struct SimLink {
    inboxes: HashMap<SocketAddr, VecDeque<(Instant, SocketAddr, Vec<u8>)>>,
    /// Deterministic PRNG for WAN jitter and packet loss.
    rng: u64,
    base_one_way_ms: u64,
    jitter_ms: u64,
    loss_pct: u32,
    blackout_addr: Option<SocketAddr>,
    dropped_wan: u64,
    dropped_blackout: u64,
}

impl SimLink {
    fn new(base_one_way_ms: u64, jitter_ms: u64, loss_pct: u32) -> Self {
        Self {
            inboxes: HashMap::new(),
            rng: 0xC00B_1E55_2026_0311,
            base_one_way_ms,
            jitter_ms,
            loss_pct,
            blackout_addr: None,
            dropped_wan: 0,
            dropped_blackout: 0,
        }
    }

    fn next_rand(&mut self) -> u64 {
        self.rng = self
            .rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.rng >> 16
    }

    fn deliver(&mut self, from: SocketAddr, to: SocketAddr, bytes: &[u8]) {
        if self.blackout_addr.is_some_and(|b| b == from || b == to) {
            self.dropped_blackout += 1;
            return;
        }
        if self.loss_pct > 0 && (self.next_rand() % 100) < u64::from(self.loss_pct) {
            self.dropped_wan += 1;
            return;
        }
        let jitter = if self.jitter_ms > 0 {
            self.next_rand() % (self.jitter_ms * 2 + 1)
        } else {
            0
        };
        let delay_ms = self
            .base_one_way_ms
            .saturating_add(jitter)
            .saturating_sub(self.jitter_ms);
        let at = Instant::now() + Duration::from_millis(delay_ms);
        self.inboxes
            .entry(to)
            .or_default()
            .push_back((at, from, bytes.to_vec()));
    }
}

struct SimEndpoint {
    addr: SocketAddr,
    link: Arc<Mutex<SimLink>>,
}

impl Datagram for SimEndpoint {
    fn send_to(&self, bytes: &[u8], target: SocketAddr) -> io::Result<usize> {
        self.link.lock().unwrap().deliver(self.addr, target, bytes);
        Ok(bytes.len())
    }

    fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let mut lk = self.link.lock().unwrap();
        let now = Instant::now();
        let Some(q) = lk.inboxes.get_mut(&self.addr) else {
            return Err(io::ErrorKind::WouldBlock.into());
        };
        let Some(pos) = q.iter().position(|(at, _, _)| *at <= now) else {
            return Err(io::ErrorKind::WouldBlock.into());
        };
        let (_, from, data) = q.remove(pos).unwrap();
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        Ok((n, from))
    }
}

struct StopGuard<'a>(&'a AtomicBool);
impl Drop for StopGuard<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn read_story_consistent(ipc: &Ipc) -> StorySnapshot {
    for _ in 0..64 {
        if let Some(s) = ipc.read_story() {
            return s;
        }
        thread::yield_now();
    }
    panic!("timed out reading consistent StorySnapshot");
}

fn read_pop_remote_consistent(ipc: &Ipc, out: &mut RemotePopSnapshot) {
    for _ in 0..64 {
        if ipc.read_pop_remote_into(out) {
            return;
        }
        thread::yield_now();
    }
    panic!("timed out reading consistent RemotePopSnapshot");
}

fn build_combined_pop_snapshot(include_police: bool, include_mission: bool, t_s: f32) -> Box<LocalPopSnapshot> {
    let mut pop = LocalPopSnapshot::boxed_default();
    let mut v_idx = 0usize;
    let mut p_idx = 0usize;

    if include_police {
        // Police cruiser (local net_id = 10)
        pop.vehs[v_idx] = PopVehSlot {
            active: 1,
            kind: PopVehKind::Police as u8,
            veh_kind: VehicleKind::Ground as u8,
            steer_i8: 12,
            net_id: 10,
            entity_gen: 1,
            flags: vflag::ENGINE_ON | vflag::ON_WHEELS | vflag::POLICE_UNIT | vflag::SIRENS,
            priority_tier: 0,
            pop_type: 5,
            look_hash: 0,
            model_hash: MODEL_POLICE_CRUISER,
            pos: [62.0 + t_s.sin() * 2.0, 64.0, 3.0],
            vel: [4.5, 0.0, 0.0],
            rot: [0.0, 0.0, 0.2],
            age_ms: 0,
        };
        v_idx += 1;

        // Seated police officer driving cruiser #10 (local net_id = 101)
        pop.peds[p_idx] = PopPedSlot {
            active: 1,
            kind: PopPedKind::Police as u8,
            seat: DRIVER_SEAT,
            priority_tier: 0,
            net_id: 101,
            entity_gen: 1,
            flags: pop_pflag::IN_VEH | pop_pflag::COMBAT,
            health: 200,
            veh_net_id: 10,
            weapon: WEAPON_PISTOL,
            variation_hash: 0,
            model_hash: MODEL_COP_DRIVER,
            pos: [62.0 + t_s.sin() * 2.0, 64.0, 3.0],
            vel: [4.5, 0.0, 0.0],
            heading: 0.2,
            age_ms: 0,
        };
        p_idx += 1;

        // On-foot police officer (local net_id = 102)
        pop.peds[p_idx] = PopPedSlot {
            active: 1,
            kind: PopPedKind::Police as u8,
            seat: 0,
            priority_tier: 0,
            net_id: 102,
            entity_gen: 1,
            flags: pop_pflag::COMBAT,
            health: 200,
            veh_net_id: 0,
            weapon: WEAPON_PISTOL,
            variation_hash: 0,
            model_hash: MODEL_COP_FOOT,
            pos: [58.0, 68.0 + t_s.cos() * 1.0, 3.0],
            vel: [1.8, 0.0, 0.0],
            heading: 1.2,
            age_ms: 0,
        };
        p_idx += 1;
    }

    if include_mission {
        // Mission-locked vehicle (local net_id = 20)
        pop.vehs[v_idx] = PopVehSlot {
            active: 1,
            kind: PopVehKind::MissionLocked as u8,
            veh_kind: VehicleKind::Ground as u8,
            steer_i8: 0,
            net_id: 20,
            entity_gen: 1,
            flags: vflag::ENGINE_ON | vflag::ON_WHEELS | vflag::MISSION_LOCKED,
            priority_tier: 0,
            pop_type: 7,
            look_hash: 0,
            model_hash: MODEL_MISSION_VAN,
            pos: [74.0, 60.0, 3.0],
            vel: [0.0; 3],
            rot: [0.0, 0.0, 1.57],
            age_ms: 0,
        };
        v_idx += 1;

        // Mission hostile NPC (local net_id = 201)
        pop.peds[p_idx] = PopPedSlot {
            active: 1,
            kind: PopPedKind::MissionHostile as u8,
            seat: 0,
            priority_tier: 0,
            net_id: 201,
            entity_gen: 1,
            flags: pop_pflag::COMBAT,
            health: 250,
            veh_net_id: 0,
            weapon: WEAPON_PISTOL,
            variation_hash: 0,
            model_hash: MODEL_MISSION_HOSTILE,
            pos: [76.0, 62.0, 3.0],
            vel: [0.5, 0.0, 0.0],
            heading: std::f32::consts::PI,
            age_ms: 0,
        };
        p_idx += 1;

        // Mission friendly companion NPC (local net_id = 202)
        pop.peds[p_idx] = PopPedSlot {
            active: 1,
            kind: PopPedKind::Ambient as u8,
            seat: 0,
            priority_tier: 0,
            net_id: 202,
            entity_gen: 1,
            flags: pop_pflag::MISSION_FRIENDLY,
            health: 300,
            veh_net_id: 0,
            weapon: WEAPON_PISTOL,
            variation_hash: 0,
            model_hash: MODEL_MISSION_FRIENDLY,
            pos: [52.0, 58.0, 3.0],
            vel: [0.0; 3],
            heading: 0.0,
            age_ms: 0,
        };
        p_idx += 1;
    }

    pop.veh_count = v_idx as u16;
    pop.ped_count = p_idx as u16;
    pop.telemetry.vehs_detected = v_idx as u16;
    pop.telemetry.vehs_eligible = v_idx as u16;
    pop.telemetry.peds_detected = p_idx as u16;
    pop.telemetry.peds_eligible = p_idx as u16;
    pop.telemetry.police_detected = if include_police { 3 } else { 0 };
    pop.telemetry.police_synced = if include_police { 3 } else { 0 };
    pop.telemetry.mission_detected = if include_mission { 3 } else { 0 };
    pop.telemetry.mission_synced = if include_mission { 3 } else { 0 };
    pop
}

#[test]
fn combined_story_mission_and_police_wanted_authority_reconnect_clear_wanted_and_exit() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("combined-mission-police-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Realistic lossy WAN: 65 ms +/- 15 ms one-way (~130 ms RTT) + 3% packet loss.
    let link = Arc::new(Mutex::new(SimLink::new(65, 15, 3)));
    let make_ep = |port| SimEndpoint {
        addr: SocketAddr::from(([127, 0, 0, 1], port)),
        link: link.clone(),
    };
    let srv_ep = make_ep(18100);
    let bind = srv_ep.addr;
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

    let make_cli = |name: &str, role: Protagonist, port: u16| {
        let ipc_path = dir.join(name).with_extension("ipc");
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
                duration_secs: None,
            },
            make_ep(port),
            bind,
        )
        .unwrap();
        let ipc = Ipc::open_existing(&ipc_path).unwrap();
        (cli, ipc)
    };

    let (mut host, host_ipc) = make_cli("Host", Protagonist::Primary, 18101);
    let (mut guest, guest_ipc) = make_cli("Guest", Protagonist::Secondary, 18102);
    let guest_addr = SocketAddr::from(([127, 0, 0, 1], 18102));

    let stop_srv = AtomicBool::new(false);
    let stop_host = AtomicBool::new(false);
    let stop_guest = AtomicBool::new(false);

    type ImpactEntry = (bool, u16, u16);
    let mut host_impacts_received: Vec<ImpactEntry> = Vec::new();
    let mut guest_rem = RemotePopSnapshot::boxed_default();

    thread::scope(|scope| {
        scope.spawn(|| srv.run(&stop_srv, Some(90)));
        let host_handle = scope.spawn(|| host.run(&stop_host));
        scope.spawn(|| guest.run(&stop_guest));
        let _gsrv = StopGuard(&stop_srv);
        let _ghost = StopGuard(&stop_host);
        let _gguest = StopGuard(&stop_guest);

        let started = Instant::now();
        let host_flags = Cell::new(0u16);
        let guest_flags = Cell::new(0u16);
        let host_wanted = Cell::new(0u8);
        let guest_wanted = Cell::new(0u8);
        let host_alive = Cell::new(true);
        let include_police = Cell::new(false);
        let include_mission = Cell::new(false);

        let push_ev = |ipc: &Ipc, ev: IpcEvent| {
            // SAFETY: sole test producer on each IPC `game_to_client` queue.
            assert!(unsafe { ipc.game_to_client().push(ev) });
        };

        let mut pump = |timeout_s: u64, label: &str, ready: &mut dyn FnMut(&mut RemotePopSnapshot, &[ImpactEntry]) -> bool| {
            let since = Instant::now();
            loop {
                let elapsed = started.elapsed();
                let t_ms = elapsed.as_millis() as u32 + 1;
                let t_s = elapsed.as_secs_f32();
                if host_alive.get() {
                    let h_wep = host_ipc
                        .read_client()
                        .map_or(0, |c| c.party.wanted_epoch);
                    host_ipc.header_raw().ped_pool_pct.store(34, Relaxed);
                    host_ipc.header_raw().veh_pool_pct.store(28, Relaxed);
                    host_ipc.header_raw().script_veh_cap.store(100, Relaxed);
                    host_ipc.write_local(&LocalSnapshot {
                        valid: 1,
                        role: 1,
                        time_ms: t_ms,
                        flags: host_flags.get(),
                        model_key: PRIMARY_MODEL_KEY,
                        pos: [50.0, 60.0, 3.0],
                        health: 200,
                        max_health: 200,
                        wanted_level: host_wanted.get(),
                        wanted_epoch: h_wep,
                        ..Default::default()
                    });
                    let pop = build_combined_pop_snapshot(include_police.get(), include_mission.get(), t_s);
                    host_ipc.write_pop_local(&pop);
                    host_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                    // SAFETY: sole consumer on `host_ipc.client_to_game()`.
                    while let Some(ev) = unsafe { host_ipc.client_to_game().pop() } {
                        if ev.event_kind() == EventKind::PopEntityImpact {
                            let (nid, dmg) = ev.pop_impact_net_id_and_damage();
                            host_impacts_received.push((ev.flags != 0, nid, dmg));
                        }
                    }
                }
                let g_wep = guest_ipc
                    .read_client()
                    .map_or(0, |c| c.party.wanted_epoch);
                guest_ipc.header_raw().ped_pool_pct.store(30, Relaxed);
                guest_ipc.header_raw().veh_pool_pct.store(26, Relaxed);
                guest_ipc.header_raw().script_veh_cap.store(100, Relaxed);
                guest_ipc.write_local(&LocalSnapshot {
                    valid: 1,
                    role: 2,
                    time_ms: t_ms,
                    flags: guest_flags.get(),
                    model_key: SECONDARY_MODEL_KEY,
                    pos: [56.0, 60.0, 3.0],
                    health: 200,
                    max_health: 200,
                    wanted_level: guest_wanted.get(),
                    wanted_epoch: g_wep,
                    ..Default::default()
                });
                guest_ipc.header_raw().game_heartbeat.fetch_add(1, Relaxed);
                // SAFETY: sole consumer on `guest_ipc.client_to_game()`.
                while unsafe { guest_ipc.client_to_game().pop() }.is_some() {}

                read_pop_remote_consistent(&guest_ipc, &mut guest_rem);
                if ready(&mut guest_rem, &host_impacts_received) {
                    break;
                }
                assert!(
                    since.elapsed() < Duration::from_secs(timeout_s),
                    "timed out waiting for '{label}' | host_story={:?} guest_story={:?} guest_wanted={} guest_zone={:?}",
                    host_ipc.read_story(),
                    guest_ipc.read_story(),
                    guest_ipc.header().party_wanted,
                    guest_rem.zone,
                );
                thread::sleep(Duration::from_millis(25));
            }
        };

        // 1. Both connect in Full profile: Host = Primary/Owner, Guest = Secondary/Mirror, Story = Idle, Wanted = 0.
        let mut initial_owner_id = 0u8;
        pump(8, "initial Full connection and Story Idle", &mut |rem, _| {
            let ok = host_ipc.header().server_connected
                && guest_ipc.header().server_connected
                && rem.zone.solo == 0
                && rem.zone.is_owner == 0
                && rem.zone.profile == PopProfile::Full as u8
                && host_ipc.read_story().is_some_and(|s| s.is_valid() && s.story_phase() == StoryPhase::Idle)
                && guest_ipc.read_story().is_some_and(|s| s.is_valid() && s.story_phase() == StoryPhase::Idle);
            if ok {
                initial_owner_id = rem.zone.owner_id;
            }
            ok
        });
        let host_id = host_ipc.header().local_player_id;
        let session_id = read_story_consistent(&host_ipc).session_id;
        assert_ne!(session_id, 0);
        assert_eq!(initial_owner_id, host_id);

        // 2. Mission activation (Host Primary) + explicit objective; Guest spoofed authority MUST be ignored.
        host_flags.set(pflag::IN_MISSION);
        pump(6, "Mission 1 enters Active", &mut |_, _| {
            host_ipc.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::Active && s.mission_seq == 1 && s.attempt_seq == 1
            }) && guest_ipc.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::Active && s.mission_seq == 1 && s.attempt_seq == 1 && s.host_id == host_id
            })
        });

        let obj1 = [420.0, -80.0, 14.0];
        let snap1 = read_story_consistent(&host_ipc);
        push_ev(&host_ipc, IpcEvent::story_cmd_for(&snap1, coop_ipc::StoryAction::SetObjective, Some(obj1)));
        pump(6, "Objective 1 replicated to Guest", &mut |_, _| {
            guest_ipc.read_story().is_some_and(|s| s.objective() == Some(obj1))
        });

        // Guest attempts to hijack Story (spoofed IN_MISSION + ConfirmComplete) -> strictly ignored!
        let snap_g = read_story_consistent(&guest_ipc);
        guest_flags.set(pflag::IN_MISSION);
        push_ev(&guest_ipc, IpcEvent::story_confirm_complete(session_id, 1, 1, snap_g.revision));
        thread::sleep(Duration::from_millis(250));
        assert_eq!(read_story_consistent(&guest_ipc).story_phase(), StoryPhase::Active);
        assert_eq!(read_story_consistent(&guest_ipc).mission_seq, 1);
        guest_flags.set(0);

        // 3. Simultaneous Wanted escalation (0 -> 3 stars) + differentiated Police (cruiser + driver + foot)
        //    AND Mission NPCs/vehicle (MissionHostile, MissionFriendly, MissionLocked)!
        host_wanted.set(3);
        guest_wanted.set(3); // simulate Guest mirroring party wanted once applied
        include_police.set(true);
        include_mission.set(true);
        let mut canon_police_cruiser = 0u16;
        let mut canon_cop_foot = 0u16;
        let mut canon_mission_hostile = 0u16;
        let mut canon_mission_friendly = 0u16;

        pump(8, "Simultaneous Wanted=3 + Police + Mission entities + Active Story", &mut |rem, _| {
            if guest_ipc.header().party_wanted != 3 {
                return false;
            }
            let Some(st) = guest_ipc.read_story() else { return false };
            if st.story_phase() != StoryPhase::Active || st.mission_seq != 1 || st.attempt_seq != 1 || st.objective() != Some(obj1) {
                return false;
            }
            let vehs = &rem.vehs[..usize::from(rem.zone.veh_count)];
            let peds = &rem.peds[..usize::from(rem.zone.ped_count)];

            let police_car = vehs.iter().find(|v| {
                v.active != 0
                    && v.kind == PopVehKind::Police as u8
                    && v.model_hash == MODEL_POLICE_CRUISER
                    && (v.flags & (vflag::POLICE_UNIT | vflag::SIRENS)) == (vflag::POLICE_UNIT | vflag::SIRENS)
            });
            let mission_car = vehs.iter().find(|v| {
                v.active != 0
                    && v.kind == PopVehKind::MissionLocked as u8
                    && v.model_hash == MODEL_MISSION_VAN
                    && (v.flags & vflag::MISSION_LOCKED) != 0
            });
            let Some(pcar) = police_car else { return false };
            if mission_car.is_none() {
                return false;
            }
            let cop_driver = peds.iter().find(|p| {
                p.active != 0
                    && p.kind == PopPedKind::Police as u8
                    && p.model_hash == MODEL_COP_DRIVER
                    && p.seat == DRIVER_SEAT
                    && p.veh_net_id == u32::from(pcar.net_id)
            });
            let cop_foot = peds.iter().find(|p| {
                p.active != 0
                    && p.kind == PopPedKind::Police as u8
                    && p.model_hash == MODEL_COP_FOOT
                    && p.veh_net_id == 0
                    && (p.flags & pop_pflag::COMBAT) != 0
            });
            let m_hostile = peds.iter().find(|p| {
                p.active != 0
                    && p.kind == PopPedKind::MissionHostile as u8
                    && p.model_hash == MODEL_MISSION_HOSTILE
                    && (p.flags & pop_pflag::COMBAT) != 0
            });
            let m_friendly = peds.iter().find(|p| {
                p.active != 0
                    && p.kind == PopPedKind::Ambient as u8
                    && p.model_hash == MODEL_MISSION_FRIENDLY
                    && (p.flags & pop_pflag::MISSION_FRIENDLY) != 0
            });
            if let (Some(_), Some(cf), Some(mh), Some(mf)) = (cop_driver, cop_foot, m_hostile, m_friendly) {
                canon_police_cruiser = pcar.net_id;
                canon_cop_foot = cf.net_id;
                canon_mission_hostile = mh.net_id;
                canon_mission_friendly = mf.net_id;
                return true;
            }
            false
        });
        assert_ne!(canon_police_cruiser, 0);
        assert_ne!(canon_cop_foot, canon_mission_hostile);
        assert_ne!(canon_mission_hostile, canon_mission_friendly);

        // Verify differentiated combat rules: Guest hit on MissionFriendly is BLOCKED by server,
        // while Guest hits on Police (foot) and MissionHostile forward cleanly to Host (local IDs 102 & 201)!
        push_ev(&guest_ipc, IpcEvent::pop_entity_impact(false, canon_mission_friendly, 50, WEAPON_PISTOL, 0, [52.0, 58.0, 3.0]));
        push_ev(&guest_ipc, IpcEvent::pop_entity_impact(false, canon_cop_foot, 35, WEAPON_PISTOL, 0, [58.0, 68.0, 3.0]));
        push_ev(&guest_ipc, IpcEvent::pop_entity_impact(false, canon_mission_hostile, 45, WEAPON_PISTOL, 0, [76.0, 62.0, 3.0]));
        let mut friendly_hit_forwarded = false;
        let mut total_hits_forwarded = 0usize;
        pump(6, "Host receives forwarded impacts for Police(102) and MissionHostile(201) only", &mut |_, hits| {
            friendly_hit_forwarded = hits.iter().any(|&(is_v, id, _)| !is_v && id == 202);
            total_hits_forwarded = hits.len();
            hits.iter().any(|&(is_v, id, dmg)| !is_v && id == 102 && dmg == 35)
                && hits.iter().any(|&(is_v, id, dmg)| !is_v && id == 201 && dmg == 45)
        });
        assert!(
            !friendly_hit_forwarded,
            "MissionFriendly NPC (#202) impact must never be forwarded"
        );

        // 4. Cutscene (brief < 4 s -> Host keeps zone & mission authority) + Attempt Retry (1 -> 2) + obj2.
        host_flags.set(pflag::IN_MISSION | pflag::IN_CUTSCENE);
        pump(6, "Mission Cutscene replicated while Wanted=3 and Host stays Owner", &mut |rem, _| {
            guest_ipc.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Cutscene && s.mission_seq == 1)
                && guest_ipc.header().party_wanted == 3
                && rem.zone.owner_id == host_id
        });
        host_flags.set(pflag::IN_MISSION);
        pump(6, "Mission returns Active after Cutscene", &mut |_, _| {
            host_ipc.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Active && s.mission_seq == 1)
                && guest_ipc.read_story().is_some_and(|s| s.story_phase() == StoryPhase::Active && s.mission_seq == 1)
        });

        let snap_before_retry = read_story_consistent(&host_ipc);
        push_ev(&host_ipc, IpcEvent::story_cmd_for(&snap_before_retry, coop_ipc::StoryAction::ConfirmRetry, None));
        pump(6, "Attempt Retry increments attempt_seq 1 -> 2 while Wanted=3 persists", &mut |_, _| {
            host_ipc.read_story().is_some_and(|s| s.mission_seq == 1 && s.attempt_seq == 2 && s.objective().is_none())
                && guest_ipc.read_story().is_some_and(|s| s.mission_seq == 1 && s.attempt_seq == 2 && s.objective().is_none())
                && guest_ipc.header().party_wanted == 3
        });

        let obj2 = [510.0, -45.0, 15.0];
        let snap_a2 = read_story_consistent(&host_ipc);
        push_ev(&host_ipc, IpcEvent::story_cmd_for(&snap_a2, coop_ipc::StoryAction::SetObjective, Some(obj2)));
        pump(6, "Post-retry Objective 2 replicated", &mut |_, _| {
            guest_ipc.read_story().is_some_and(|s| s.objective() == Some(obj2))
        });

        // 5. Guest blackout & reconnect under 130 ms RTT + 3% WAN loss:
        //    Verify ZERO loss of mission state (Active, m=1, a=2, obj2), Wanted=3, AND all 6 Police+Mission entities!
        link.lock().unwrap().blackout_addr = Some(guest_addr);
        pump(10, "Guest link blackout times out and clears stale IPC", &mut |_, _| {
            !guest_ipc.header().server_connected
                && guest_ipc.read_story().is_some_and(|s| !s.is_valid() && s.story_phase() == StoryPhase::Idle)
        });
        link.lock().unwrap().blackout_addr = None;
        pump(12, "Guest reconnects under lossy WAN and recovers Mission+Wanted+Police+MissionPop", &mut |rem, _| {
            if !guest_ipc.header().server_connected || guest_ipc.header().party_wanted != 3 {
                return false;
            }
            let Some(st) = guest_ipc.read_story() else { return false };
            if !st.is_valid()
                || st.session_id != session_id
                || st.host_id != host_id
                || st.story_phase() != StoryPhase::Active
                || st.mission_seq != 1
                || st.attempt_seq != 2
                || st.objective() != Some(obj2)
            {
                return false;
            }
            if rem.zone.solo != 0 || rem.zone.is_owner != 0 || rem.zone.owner_id != host_id {
                return false;
            }
            let vehs = &rem.vehs[..usize::from(rem.zone.veh_count)];
            let peds = &rem.peds[..usize::from(rem.zone.ped_count)];
            let has_police_veh = vehs.iter().any(|v| v.active != 0 && v.kind == PopVehKind::Police as u8 && v.model_hash == MODEL_POLICE_CRUISER);
            let has_mission_veh = vehs.iter().any(|v| v.active != 0 && v.kind == PopVehKind::MissionLocked as u8 && v.model_hash == MODEL_MISSION_VAN);
            let police_peds = peds.iter().filter(|p| p.active != 0 && p.kind == PopPedKind::Police as u8 && p.model_hash != 0).count();
            let has_mh = peds.iter().any(|p| p.active != 0 && p.kind == PopPedKind::MissionHostile as u8 && p.model_hash == MODEL_MISSION_HOSTILE);
            let has_mf = peds.iter().any(|p| {
                p.active != 0
                    && (p.flags & pop_pflag::MISSION_FRIENDLY) != 0
                    && p.model_hash == MODEL_MISSION_FRIENDLY
            });
            has_police_veh && has_mission_veh && police_peds == 2 && has_mh && has_mf
        });

        // 6. Clear Wanted stars (3 -> 0) and remove Police while Mission stays Active:
        //    MUST NOT reset mission, attempt, objective, or mission NPCs/vehicle!
        host_wanted.set(0);
        guest_wanted.set(0);
        include_police.set(false);
        host_ipc.submit_sandbox_cmd(coop_ipc::sandbox::CMD_HEAL_CLEAR_WANTED, 0);
        pump(8, "Wanted cleared to 0 & Police despawned WITHOUT resetting Active Mission or Mission entities", &mut |rem, _| {
            if guest_ipc.header().party_wanted != 0 {
                return false;
            }
            let vehs = &rem.vehs[..usize::from(rem.zone.veh_count)];
            let peds = &rem.peds[..usize::from(rem.zone.ped_count)];
            let police_vehs = vehs.iter().filter(|v| v.active != 0 && v.kind == PopVehKind::Police as u8).count();
            let police_peds = peds.iter().filter(|p| p.active != 0 && p.kind == PopPedKind::Police as u8).count();
            let mission_vehs = vehs.iter().filter(|v| v.active != 0 && v.kind == PopVehKind::MissionLocked as u8).count();
            let mission_peds = peds.iter().filter(|p| {
                p.active != 0
                    && (p.kind == PopPedKind::MissionHostile as u8
                        || (p.flags & pop_pflag::MISSION_FRIENDLY) != 0)
            }).count();
            police_vehs == 0 && police_peds == 0 && mission_vehs == 1 && mission_peds == 2
        });
        let st_after_clear = read_story_consistent(&guest_ipc);
        assert_eq!(st_after_clear.session_id, session_id, "clearing wanted must not reset Story session_id");
        assert_eq!(st_after_clear.story_phase(), StoryPhase::Active, "clearing wanted must keep Story Active");
        assert_eq!(st_after_clear.mission_seq, 1, "clearing wanted must not reset mission_seq");
        assert_eq!(st_after_clear.attempt_seq, 2, "clearing wanted must not reset attempt_seq");
        assert_eq!(st_after_clear.objective(), Some(obj2), "clearing wanted must preserve live mission objective");

        // 7. Mission outcome (PendingOutcome -> ConfirmComplete) + clean Host exit (Goodbye).
        host_flags.set(0);
        pump(6, "Falling IN_MISSION enters PendingOutcome", &mut |_, _| {
            host_ipc.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::PendingOutcome && s.mission_seq == 1 && s.story_outcome() == StoryOutcome::None
            }) && guest_ipc.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::PendingOutcome && s.mission_seq == 1 && s.story_outcome() == StoryOutcome::None
            })
        });
        let snap_pending = read_story_consistent(&host_ipc);
        push_ev(&host_ipc, IpcEvent::story_cmd_for(&snap_pending, coop_ipc::StoryAction::ConfirmComplete, None));
        pump(6, "ConfirmComplete settles Mission 1 Completed cleanly", &mut |_, _| {
            guest_ipc.read_story().is_some_and(|s| {
                s.story_phase() == StoryPhase::Idle
                    && s.story_outcome() == StoryOutcome::Completed
                    && s.last_outcome_mission_seq == 1
                    && s.last_outcome_attempt_seq == 2
                    && s.objective().is_none()
            })
        });

        // Clean Host shutdown -> Guest sees Host leave, shifts to Solo, clears mirrored pop with 0 IPC drops!
        host_alive.set(false);
        stop_host.store(true, Relaxed);
        host_handle.join().unwrap();
        pump(6, "Guest observes clean Host exit and transitions to Solo with empty mirrored pop", &mut |rem, _| {
            guest_ipc.header().remote_count == 0
                && rem.zone.solo == 1
                && rem.zone.veh_count == 0
                && rem.zone.ped_count == 0
        });

        assert_eq!(host_ipc.game_to_client().dropped(), 0);
        assert_eq!(host_ipc.client_to_game().dropped(), 0);
        assert_eq!(guest_ipc.game_to_client().dropped(), 0);
        assert_eq!(guest_ipc.client_to_game().dropped(), 0);

        let lk = link.lock().unwrap();
        eprintln!(
            "[combined-mission-police] PASS | wan_drops={} blackout_drops={} | impacts_forwarded={}",
            lk.dropped_wan,
            lk.dropped_blackout,
            total_hits_forwarded
        );
    });

    let _ = std::fs::remove_dir_all(&dir);
}
