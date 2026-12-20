//! Server relay cadence on a saved capture, with the real `ZoneAuthority` full-profile planner.
//!
//! The owner (player 1) publishes every saved frame; the recipient (player 2) stands at the
//! capturing player's position. `plan_recipient_ops` runs every `POP_SYNC_MS` (66 ms) like the
//! server loop. Measured: the interval between two pose updates of the same moving vehicle that
//! reach the recipient, by distance. Modelled: no network, owner data every saved frame.
//!
//! `LARP_COOP_TRAJ_CAPTURE=<captura.txt> cargo test -p coop-server --test trajectory_relay -- --ignored --nocapture`

use std::collections::HashMap;

use coop_server::zones::{PlayerZoneInput, PopulationProfile, WorldEntityKind, WorldEntitySpec, WorldWireOp, ZoneAuthority};

struct Veh {
    id: u16,
    model: u64,
    pos: [f32; 3],
    vel: [f32; 3],
    heading: f32,
    flags: u16,
}

fn parse(text: &str) -> Vec<(u64, [f32; 3], Vec<Veh>)> {
    let mut out: Vec<(u64, [f32; 3], Vec<Veh>)> = Vec::new();
    for l in text.lines().skip(1) {
        let p: Vec<&str> = l.split_whitespace().collect();
        match p.first() {
            Some(&"F") => {
                let f = |i: usize| p[i].parse::<f32>().unwrap_or(0.0);
                out.push((p[1].parse().unwrap_or(0), [f(5), f(6), f(7)], Vec::new()));
            }
            Some(&"V") if p.len() == 22 => {
                let f = |i: usize| p[i].parse::<f32>().unwrap_or(0.0);
                if let Some(fr) = out.last_mut() {
                    fr.2.push(Veh {
                        id: p[5].parse().unwrap_or(0),
                        model: p[11].parse().unwrap_or(0),
                        pos: [f(12), f(13), f(14)],
                        vel: [f(15), f(16), f(17)],
                        heading: f(20),
                        flags: p[7].parse().unwrap_or(0),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn player(id: u8, pos: [f32; 3]) -> PlayerZoneInput {
    PlayerZoneInput {
        player_id: id,
        pos,
        vel: [0.0; 3],
        ped_pool_pct: 40,
        veh_pool_pct: 20,
        fps_ok: true,
        paused: false,
        in_cutscene: false,
        world_pop_capable: true,
        has_real_engine: true,
        script_veh_used: 0,
        script_veh_cap: 100,
        pending_veh_used: 0,
        ped_pool_used: 0,
    }
}

fn q(v: &mut [f32], p: f64) -> f32 {
    if v.is_empty() {
        return f32::NAN;
    }
    v.sort_by(f32::total_cmp);
    v[((v.len() - 1) as f64 * p).round() as usize]
}

/// Returns per-update `(distance, speed, interval ms)` for moving vehicles at the recipient.
fn relay(frames: &[(u64, [f32; 3], Vec<Veh>)], recipient_fps_ok: bool) -> Vec<(f32, f32, u64)> {
    let mut z = ZoneAuthority::new(PopulationProfile::Full);
    let anchor = frames[0].1;
    let owner = player(1, [anchor[0] + 4.5, anchor[1] + 2.0, anchor[2]]);
    let mut recip = player(2, anchor);
    recip.fps_ok = recipient_fps_ok;
    z.update_players(&[owner, recip], 1);
    let mut canon: HashMap<u16, u32> = HashMap::new();
    let mut by_canon: HashMap<u32, usize> = HashMap::new();
    let mut last_seen: HashMap<u32, u64> = HashMap::new();
    let mut out = Vec::new();
    let end = frames.last().map_or(0, |f| f.0);
    let mut next_pump = 0u64;
    let mut next_zone = 0u64;
    let mut fi = 0usize;
    let mut now = 0u64;
    while now <= end {
        while fi < frames.len() && frames[fi].0 <= now {
            for v in &frames[fi].2 {
                let kind = WorldEntityKind::TrafficVehicle;
                match canon.get(&v.id) {
                    Some(&cid) => {
                        z.update_entity(1, cid, v.pos, v.vel, v.heading, None, 0, false, now + 1);
                    }
                    None => {
                        let spec = WorldEntitySpec {
                            entity_gen: 1,
                            kind,
                            model: v.model,
                            pos: v.pos,
                            vel: v.vel,
                            heading: v.heading,
                            vehicle_net_id: None,
                            parent_is_shared_veh: false,
                            seat_index: 0,
                            in_combat: false,
                            flags: v.flags,
                        };
                        if let Some(cid) = z.register_entity(1, spec, now + 1) {
                            canon.insert(v.id, cid);
                            by_canon.insert(cid, fi);
                        }
                    }
                }
            }
            fi += 1;
        }
        if now >= next_zone {
            next_zone += 200;
            z.update_players(&[owner, recip], now + 1);
        }
        if now >= next_pump {
            next_pump += 66;
            for op in z.plan_recipient_ops(2, now + 1) {
                let (id, pos, vel) = match op {
                    WorldWireOp::Update { id, pos, vel, .. } => (id, pos, vel),
                    WorldWireOp::Spawn(e) => (e.id, e.pos, e.vel),
                    WorldWireOp::Despawn { .. } => continue,
                };
                let speed = vel[0].hypot(vel[1]);
                if let Some(prev) = last_seen.insert(id, now)
                    && speed > 1.0
                {
                    out.push(((pos[0] - anchor[0]).hypot(pos[1] - anchor[1]), speed, now - prev));
                }
            }
        }
        now += 2;
    }
    out
}

fn table(name: &str, iv: &[(f32, f32, u64)]) {
    println!("\n{name}\n\n| distance | moving updates | interval p50 (ms) | p95 | max | updates > 1 s |\n|---|---:|---:|---:|---:|---:|");
    for (lo, hi) in [(0.0f32, 60.0f32), (60.0, 85.0), (85.0, 160.0), (160.0, 280.0), (280.0, 450.0)] {
        let mut v: Vec<f32> = iv.iter().filter(|x| x.0 >= lo && x.0 < hi).map(|x| x.2 as f32).collect();
        let over = v.iter().filter(|&&x| x > 1_000.0).count();
        let n = v.len();
        println!(
            "| {lo:.0}-{hi:.0} m | {n} | {:.0} | {:.0} | {:.0} | {over} |",
            q(&mut v, 0.5),
            q(&mut v, 0.95),
            q(&mut v, 1.0)
        );
    }
}

#[test]
#[ignore = "needs a saved capture in LARP_COOP_TRAJ_CAPTURE"]
fn saved_capture_server_relay_cadence() {
    let Ok(path) = std::env::var("LARP_COOP_TRAJ_CAPTURE") else { return };
    let frames = parse(&std::fs::read_to_string(path).expect("read"));
    table("recipient healthy (fps_ok)", &relay(&frames, true));
    table("recipient under frame-time pressure (fps_ok = false)", &relay(&frames, false));
}
