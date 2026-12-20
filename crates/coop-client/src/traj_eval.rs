//! Offline trajectory reproduction from a saved capture with the real send and receive code.
//!
//! Owner side: the real `PopRotationScheduler` with the real tiering (`classify_veh_tier` +
//! `prioritize_veh_tier`), wire sizes and per-tick datagram limits, ticking every `POP_SEND_MS`
//! over the saved frames (vehicles only; the ped scheduler has its own datagrams). Receiver side:
//! the real `PopVehInterp` sampled at 60 Hz. Modelled: a constant one-way delay, no loss, the
//! server relaying each batch unchanged. Output: what the mirror DLL would receive as a slot each
//! frame, next to the owner's real pose, so `larp-coop-dll` can drive its real smoother with it.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use coop_proto::pop::{MAX_POP_BATCH_BODY_BYTES, MAX_POP_VEH_DATAGRAMS_PER_TICK, PopRotationScheduler, RotationCandidate};
use coop_proto::{MAX_POP_VEH_BATCH, PopVehKind, PopVehState, VehicleKind, classify_veh_tier, pop_veh_wire_size, vflag};

use crate::client::{PopVehInterp, prioritize_veh_tier};
use crate::replay::CapturedFrame;

const SEND_MS: u64 = 66;
const FRAME_MS: u64 = 16;

#[derive(Debug, Clone, Copy)]
pub struct Model {
    pub one_way_ms: u64,
    /// Uniform extra delay `0..=jitter_ms` per datagram (seeded).
    pub jitter_ms: u64,
    /// Datagram loss in percent (seeded).
    pub loss_pct: u32,
    pub seed: u64,
}

impl Model {
    pub fn clean(one_way_ms: u64) -> Model {
        Model { one_way_ms, jitter_ms: 0, loss_pct: 0, seed: 1 }
    }
}

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// One receiver frame of one vehicle.
#[derive(Debug, Clone, Copy)]
pub struct Row {
    pub t_ms: u64,
    pub id: u16,
    pub slot_pos: [f32; 3],
    pub slot_vel: [f32; 3],
    pub slot_heading: f32,
    pub age_ms: u64,
    pub truth_pos: [f32; 3],
    pub truth_speed: f32,
    pub dist_m: f32,
}

#[derive(Debug, Default)]
pub struct Out {
    pub rows: Vec<Row>,
    /// Genuine sample intervals (ms) per vehicle, with the owner distance at send time.
    pub intervals: Vec<(f32, f32, u64)>,
}

fn truth(frames: &[CapturedFrame], id: u16, t_ms: f64) -> Option<([f32; 3], f32)> {
    let i = frames.partition_point(|f| f64::from(f.offset_ms) <= t_ms);
    let pick = |f: &CapturedFrame| f.vehs.iter().find(|v| v.net_id == id).map(|v| (v.pos, v.vel));
    let a = frames.get(i.checked_sub(1)?).and_then(pick)?;
    let fa = &frames[i - 1];
    let Some(fb) = frames.get(i) else { return Some((a.0, a.1[0].hypot(a.1[1]))) };
    let Some(b) = pick(fb) else { return Some((a.0, a.1[0].hypot(a.1[1]))) };
    let span = f64::from(fb.offset_ms - fa.offset_ms).max(1.0);
    let f = ((t_ms - f64::from(fa.offset_ms)) / span).clamp(0.0, 1.0) as f32;
    let p = [a.0[0] + (b.0[0] - a.0[0]) * f, a.0[1] + (b.0[1] - a.0[1]) * f, a.0[2] + (b.0[2] - a.0[2]) * f];
    Some((p, a.1[0].hypot(a.1[1])))
}

pub fn run(frames: &[CapturedFrame], m: Model) -> Out {
    let mut out = Out::default();
    let Some(last) = frames.last() else { return out };
    let end_ms = u64::from(last.offset_ms);
    let mut sched = PopRotationScheduler::new();
    let mut prev: BTreeMap<u16, (u16, u16)> = BTreeMap::new();
    let mut last_sent: HashMap<u16, u64> = HashMap::new();
    // (arrival ms, state)
    let mut inflight: Vec<(u64, PopVehState)> = Vec::new();
    let mut rx: BTreeMap<u16, (PopVehInterp, u64)> = BTreeMap::new();
    let mut next_send = 0u64;
    let mut rng = m.seed;
    let mut t = 0u64;
    while t <= end_ms + 1_000 {
        if t >= next_send && t <= end_ms {
            next_send += SEND_MS;
            let fi = frames.partition_point(|f| u64::from(f.offset_ms) <= t).saturating_sub(1);
            let f = &frames[fi];
            let anchor = f.anchor_pos;
            let mut cands = Vec::new();
            let mut states: HashMap<u16, PopVehState> = HashMap::new();
            let mut cur = BTreeMap::new();
            for v in f.vehs.iter().filter(|v| v.active != 0 && v.net_id != 0) {
                let kind = PopVehKind::from_u8(v.kind).unwrap_or_default();
                let flags = v.flags & vflag::KNOWN;
                let egen = v.entity_gen.max(1);
                let d = (v.pos[0] - anchor[0]).hypot(v.pos[1] - anchor[1]);
                let speed = v.vel[0].hypot(v.vel[1]);
                let edge = prev.get(&v.net_id).is_some_and(|&(g, _)| g != egen);
                let tier = prioritize_veh_tier(classify_veh_tier(d, speed, kind, flags, edge), d, speed, kind, flags, false, edge);
                let st = PopVehState {
                    net_id: v.net_id,
                    entity_gen: egen,
                    kind,
                    veh_kind: VehicleKind::from_u8(v.veh_kind).unwrap_or_default(),
                    priority_tier: tier.as_u8(),
                    pop_type: v.pop_type,
                    model_hash: if prev.contains_key(&v.net_id) { 0 } else { v.model_hash },
                    look_hash: 0,
                    pos: v.pos,
                    vel: v.vel,
                    rot: v.rot,
                    steer_i8: v.steer_i8,
                    flags,
                };
                cands.push(RotationCandidate { net_id: v.net_id, tier, dist_m: d, urgent: edge, est_bytes: pop_veh_wire_size(&st) });
                states.insert(v.net_id, st);
                cur.insert(v.net_id, (egen, flags));
            }
            for id in prev.keys().filter(|id| !cur.contains_key(id)).copied().collect::<Vec<_>>() {
                sched.remove(id);
            }
            prev = cur;
            for id in sched.select_batch(t, &cands, MAX_POP_VEH_DATAGRAMS_PER_TICK, MAX_POP_VEH_BATCH, MAX_POP_BATCH_BODY_BYTES) {
                if let Some(st) = states.get(&id) {
                    if let Some(p) = last_sent.insert(id, t) {
                        let d = (st.pos[0] - anchor[0]).hypot(st.pos[1] - anchor[1]);
                        out.intervals.push((d, st.vel[0].hypot(st.vel[1]), t - p));
                    }
                    let lost = m.loss_pct > 0 && splitmix(&mut rng) % 100 < u64::from(m.loss_pct);
                    let jitter = if m.jitter_ms > 0 { splitmix(&mut rng) % (m.jitter_ms + 1) } else { 0 };
                    if !lost {
                        inflight.push((t + m.one_way_ms + jitter, *st));
                    }
                }
            }
        }
        inflight.retain(|&(arr, st)| {
            if arr > t {
                return true;
            }
            match rx.get_mut(&st.net_id) {
                Some((interp, heard)) => {
                    interp.push(st, arr);
                    *heard = arr;
                }
                None => {
                    rx.insert(st.net_id, (PopVehInterp::new(st, arr), arr));
                }
            }
            false
        });
        let anchor = frames[frames.partition_point(|f| u64::from(f.offset_ms) <= t.min(end_ms)).saturating_sub(1)].anchor_pos;
        for (&id, (interp, heard)) in &rx {
            let s = interp.sample(t);
            let truth_t = t as f64 - m.one_way_ms as f64;
            let Some((tp, ts)) = truth(frames, id, truth_t) else { continue };
            out.rows.push(Row {
                t_ms: t,
                id,
                slot_pos: s.pos,
                slot_vel: s.vel,
                slot_heading: s.rot[2],
                age_ms: t - *heard,
                truth_pos: tp,
                truth_speed: ts,
                dist_m: (tp[0] - anchor[0]).hypot(tp[1] - anchor[1]),
            });
        }
        t += FRAME_MS;
    }
    out
}

/// Slot trace text consumed by `larp-coop-dll/tests/night_controller.rs`.
pub fn slot_trace_text(o: &Out) -> String {
    let mut s = String::from("larp-slot-trace v1\n");
    for r in &o.rows {
        let _ = writeln!(
            s,
            "{} {} {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} {:.4} {} {:.3} {:.3} {:.3} {:.2}",
            r.t_ms, r.id, r.slot_pos[0], r.slot_pos[1], r.slot_pos[2], r.slot_vel[0], r.slot_vel[1], r.slot_vel[2],
            r.slot_heading, r.age_ms, r.truth_pos[0], r.truth_pos[1], r.truth_pos[2], r.dist_m
        );
    }
    s
}

fn q(v: &mut [f32], p: f64) -> f32 {
    if v.is_empty() {
        return f32::NAN;
    }
    v.sort_by(f32::total_cmp);
    v[((v.len() - 1) as f64 * p).round() as usize]
}

pub fn report(o: &Out) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "| owner distance | moving samples | genuine interval p50 (ms) | p95 | max | slot error vs owner p95 (m) | max (m) | frames with slot age > 1 s |");
    let _ = writeln!(s, "|---|---:|---:|---:|---:|---:|---:|---:|");
    for (lo, hi) in [(0.0f32, 60.0f32), (60.0, 85.0), (85.0, 160.0), (160.0, 280.0), (280.0, 450.0)] {
        let mut iv: Vec<f32> = o.intervals.iter().filter(|x| x.0 >= lo && x.0 < hi && x.1 > 1.0).map(|x| x.2 as f32).collect();
        let rows: Vec<&Row> = o.rows.iter().filter(|r| r.dist_m >= lo && r.dist_m < hi && r.truth_speed > 1.0).collect();
        let mut err: Vec<f32> = rows
            .iter()
            .map(|r| (r.slot_pos[0] - r.truth_pos[0]).hypot(r.slot_pos[1] - r.truth_pos[1]))
            .collect();
        let stale = rows.iter().filter(|r| r.age_ms > 1_000).count();
        let n = iv.len();
        let (a, b, c) = (q(&mut iv, 0.5), q(&mut iv, 0.95), q(&mut iv, 1.0));
        let (e95, emax) = (q(&mut err, 0.95), q(&mut err, 1.0));
        let _ = writeln!(
            s,
            "| {lo:.0}-{hi:.0} m | {n} | {a:.0} | {b:.0} | {c:.0} | {e95:.1} | {emax:.1} | {:.1} % |",
            100.0 * stale as f64 / rows.len().max(1) as f64
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use coop_ipc::PopVehSlot;

    fn frames_line(n: u32, speed: f32, dist: f32) -> Vec<CapturedFrame> {
        (0..n)
            .map(|k| CapturedFrame {
                offset_ms: k * 100,
                pop_epoch: 1,
                cell: [0, 0],
                anchor_pos: [0.0; 3],
                peds: Vec::new(),
                vehs: vec![PopVehSlot {
                    active: 1,
                    net_id: 7,
                    entity_gen: 1,
                    flags: vflag::ENGINE_ON,
                    model_hash: 99,
                    pos: [dist, speed * (k as f32) / 10.0, 0.0],
                    vel: [0.0, speed, 0.0],
                    rot: [0.0, 0.0, 0.0],
                    ..PopVehSlot::default()
                }],
            })
            .collect()
    }

    #[test]
    fn moving_vehicles_get_dense_genuine_samples_near_and_far() {
        // Hypothesis tested and refuted on the real scheduler: a moving car 200 m away is NOT left on
        // the 2 s tier-3 period; `prioritize_veh_tier` promotes moving vehicles, so the slot the mirror
        // receives stays within a few metres of the owner at any distance (no stop-go leaps).
        let far = run(&frames_line(300, 12.0, 200.0), Model::clean(40));
        let near = run(&frames_line(300, 12.0, 40.0), Model::clean(40));
        let p50 = |o: &Out| {
            let mut v: Vec<f32> = o.intervals.iter().map(|x| x.2 as f32).collect();
            q(&mut v, 0.5)
        };
        let err95 = |o: &Out| {
            let mut v: Vec<f32> = o.rows.iter().map(|r| (r.slot_pos[1] - r.truth_pos[1]).abs()).collect();
            q(&mut v, 0.95)
        };
        assert!(p50(&far) <= 300.0, "far interval {}", p50(&far));
        assert!(p50(&near) <= 300.0, "near interval {}", p50(&near));
        assert!(err95(&far) < 6.0 && err95(&near) < 6.0, "{} {}", err95(&far), err95(&near));
    }

    #[test]
    #[ignore = "needs a saved capture in LARP_COOP_TRAJ_CAPTURE"]
    fn saved_capture_slot_trajectories() {
        let Ok(path) = std::env::var("LARP_COOP_TRAJ_CAPTURE") else { return };
        let frames = crate::replay::parse_capture_file(&std::fs::read_to_string(&path).expect("read")).expect("parse");
        let loss: u32 = std::env::var("LARP_COOP_TRAJ_LOSS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let jitter: u64 = std::env::var("LARP_COOP_TRAJ_JITTER").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let o = run(&frames, Model { one_way_ms: 40, jitter_ms: jitter, loss_pct: loss, seed: 7 });
        println!("loss {loss} % jitter 0..{jitter} ms\n{}", report(&o));
        if let Ok(out) = std::env::var("LARP_COOP_TRAJ_OUT") {
            std::fs::write(out, slot_trace_text(&o)).expect("write");
        }
    }
}
