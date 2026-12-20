//! Offline comparison of the mirrored-traffic controller on captured owner traces.
//!
//! The controller code is the real one (`PopVehSmoother`, `CollisionGate::step_traffic`,
//! `CollisionRequestScheduler`, `KinematicHold`). The engine is a stated model, not the engine:
//!
//! - ground collision is loaded within `load_radius_m` of the mirror player, or in a 64 m cell after
//!   `load_ms` of focused `REQUEST_COLLISION_AT_COORD` time (one request slot per tick, the real
//!   scheduler decides which vehicle gets it);
//! - a driven body tracks the commanded velocity with a first-order lag `tau_s`; a frozen body does
//!   not move unless the controller puts it somewhere;
//! - owner samples reach the mirror `delay_ms` after they were captured, every sample, no loss;
//! - no other bodies (no blocked corridors), no ped occupants.
//!
//! So these numbers compare controllers under one shared model; they are not in-game measurements
//! and must never be reported as such.
//!
//! Real traces: `LARP_COOP_NIGHT_TRACES=<a.jsonl>:<b.jsonl>` and
//! `cargo test -p larp-coop-dll --test night_controller -- --ignored --nocapture`.

use std::collections::HashMap;

use coop_proto::VehicleKind;
use coop_proto::sync_eval::{Sample, Track, parse_trace};
use larp_coop::pool::{KinematicHold, PopVehInput, PopVehPlan, PopVehSmoother};
use larp_coop::vehicle::{CollisionGate, CollisionMode, CollisionRequestScheduler};

type Vec3 = [f32; 3];

#[derive(Debug, Clone, Copy)]
struct Model {
    load_radius_m: f32,
    load_ms: f64,
    tau_s: f32,
    delay_ms: f64,
    kinematic_hold: bool,
}

#[derive(Debug, Default, Clone)]
struct Score {
    veh_s: f64,
    warps: u32,
    err: Vec<f32>,
    err_near: Vec<f32>,
    held_moving_frames: u64,
    moving_frames: u64,
    near_frames: u64,
    near_good: u64,
    max_step_m: f32,
}

impl Score {
    fn pct(v: &mut [f32], q: f64) -> f32 {
        if v.is_empty() {
            return 0.0;
        }
        v.sort_by(f32::total_cmp);
        v[((v.len() - 1) as f64 * q).round() as usize]
    }
    fn row(&mut self, name: &str) -> String {
        let per_min = if self.veh_s > 0.0 { f64::from(self.warps) / (self.veh_s / 60.0) } else { 0.0 };
        let mut e = self.err.clone();
        let mut en = self.err_near.clone();
        format!(
            "| {name} | {} | {per_min:.2} | {:.2} | {:.2} | {:.1} | {:.2} | {:.1} % | {:.1} % | {:.1} |",
            self.warps,
            Self::pct(&mut e, 0.5),
            Self::pct(&mut e, 0.95),
            Self::pct(&mut e, 1.0),
            Self::pct(&mut en, 0.95),
            100.0 * self.held_moving_frames as f64 / self.moving_frames.max(1) as f64,
            100.0 * self.near_good as f64 / self.near_frames.max(1) as f64,
            self.max_step_m,
        )
    }
}

fn dist2(a: Vec3, b: Vec3) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

fn heading_of(v: Vec3, fallback: f32) -> f32 {
    if v[0].hypot(v[1]) < 0.3 { fallback } else { (-v[0]).atan2(v[1]).rem_euclid(std::f32::consts::TAU) }
}

fn truth_at(s: &[Sample], t: f64) -> Sample {
    let i = s.partition_point(|x| x.t_ms <= t);
    if i == 0 {
        return s[0];
    }
    if i >= s.len() {
        return s[s.len() - 1];
    }
    let (a, b) = (s[i - 1], s[i]);
    let f = ((t - a.t_ms) / (b.t_ms - a.t_ms).max(1e-6)) as f32;
    let lerp = |x: Vec3, y: Vec3| [x[0] + (y[0] - x[0]) * f, x[1] + (y[1] - x[1]) * f, x[2] + (y[2] - x[2]) * f];
    Sample { t_ms: t, pos: lerp(a.pos, b.pos), vel: lerp(a.vel, b.vel) }
}

struct Body {
    pos: Vec3,
    vel: Vec3,
    heading: f32,
    frozen: bool,
    gate: CollisionGate,
    smoother: PopVehSmoother,
    hold: KinematicHold,
}

/// Runs every track of a trace through the controller under `m`, all vehicles in one world so the
/// single collision request slot is shared the way the real scheduler shares it.
fn run(tracks: &[Track], me: Vec3, m: Model) -> Score {
    const DT_MS: f64 = 1000.0 / 60.0;
    const CELL_M: f32 = 64.0;
    let cell = |p: Vec3| ((p[0] / CELL_M).floor() as i32, (p[1] / CELL_M).floor() as i32);
    let mut focus: HashMap<(i32, i32), f64> = HashMap::new();
    let loaded = |p: Vec3, focus: &HashMap<(i32, i32), f64>| {
        dist2(p, me) <= m.load_radius_m || focus.get(&cell(p)).is_some_and(|&ms| ms >= m.load_ms)
    };
    let t0 = tracks.iter().map(|t| t.samples[0].t_ms).fold(f64::INFINITY, f64::min);
    let t1 = tracks.iter().map(|t| t.samples[t.samples.len() - 1].t_ms).fold(0.0, f64::max) + m.delay_ms;
    let mut bodies: Vec<Option<Body>> = tracks.iter().map(|_| None).collect();
    let mut sched = CollisionRequestScheduler::default();
    let mut sc = Score::default();
    let mut now = t0;
    while now <= t1 {
        sched.begin_tick(Some(me), now);
        for (k, tr) in tracks.iter().enumerate() {
            let s = &tr.samples;
            // Newest sample that has arrived.
            let n = s.partition_point(|x| x.t_ms + m.delay_ms <= now);
            if n == 0 || now > s[s.len() - 1].t_ms + m.delay_ms + 1_000.0 {
                continue;
            }
            let slot = s[n - 1];
            let vid = [k as u64 + 1, 0];
            let body = bodies[k].get_or_insert_with(|| Body {
                pos: slot.pos,
                vel: [0.0; 3],
                heading: heading_of(slot.vel, 0.0),
                frozen: true,
                gate: CollisionGate::traffic_spawn(vid, true),
                smoother: PopVehSmoother::default(),
                hold: KinematicHold::default(),
            });
            let before = body.pos;
            let is_loaded = loaded(body.pos, &focus);
            let gate = body.gate.step_traffic(vid, is_loaded, true, now);
            if let Some(f) = gate.set_frozen {
                body.frozen = f;
            }
            if gate.request_collision {
                sched.consider(k as u64, body.pos);
            }
            let truth_now = truth_at(s, now - m.delay_ms);
            let owner_moving = truth_now.vel[0].hypot(truth_now.vel[1]) > 0.4;
            let slot_heading = heading_of(slot.vel, body.heading);
            if matches!(gate.mode, CollisionMode::SpawnHold | CollisionMode::RuntimeHold) {
                body.smoother.reset();
                if m.kinematic_hold
                    && let Some(p) = body.hold.step(slot.pos, slot.vel, body.pos, now)
                {
                    body.pos = p;
                    body.heading = slot_heading;
                }
                body.vel = [0.0; 3];
                if owner_moving {
                    sc.held_moving_frames += 1;
                }
            } else {
                body.hold.reset();
                let plan = body.smoother.step(PopVehInput {
                    kind: VehicleKind::Ground,
                    slot_pos: slot.pos,
                    slot_vel: slot.vel,
                    slot_rot: [0.0, 0.0, slot_heading],
                    slot_steer_i8: 0,
                    here: body.pos,
                    cur_vel: body.vel,
                    cur_rot: [0.0, 0.0, body.heading],
                    on_ground: true,
                    now_ms: now,
                });
                match plan {
                    PopVehPlan::Warp { pos, heading, vel } => {
                        sc.warps += 1;
                        body.pos = pos;
                        body.heading = heading;
                        if loaded(pos, &focus) {
                            body.vel = vel;
                        } else {
                            body.frozen = true;
                            body.vel = [0.0; 3];
                            body.gate = CollisionGate::traffic_spawn(vid, true);
                            body.smoother.reset();
                        }
                    }
                    PopVehPlan::Drive { velocity, rotation, .. } => {
                        let a = 1.0 - (-(DT_MS as f32 / 1000.0) / m.tau_s).exp();
                        for (bv, cv) in body.vel.iter_mut().zip(velocity).take(2) {
                            *bv += (cv - *bv) * a;
                        }
                        body.vel[2] = 0.0;
                        body.pos[0] += body.vel[0] * (DT_MS as f32 / 1000.0);
                        body.pos[1] += body.vel[1] * (DT_MS as f32 / 1000.0);
                        body.pos[2] = slot.pos[2];
                        if let larp_coop::vehicle::RotationPlan::Heading(h) = rotation {
                            body.heading = h;
                        }
                    }
                }
            }
            // Score against the owner's real position at the same instant, shown `delay_ms` late
            // (the mirror can never be ahead of the network).
            let e = dist2(body.pos, truth_now.pos);
            sc.err.push(e);
            sc.veh_s += DT_MS / 1000.0;
            if owner_moving {
                sc.moving_frames += 1;
            }
            let step = dist2(before, body.pos);
            if !matches!(gate.mode, CollisionMode::Drive) || step < 30.0 {
                sc.max_step_m = sc.max_step_m.max(step);
            }
            if dist2(truth_now.pos, me) <= 50.0 {
                sc.near_frames += 1;
                sc.err_near.push(e);
                if e < 3.0 {
                    sc.near_good += 1;
                }
            }
        }
        if let Some(p) = sched.finish_tick() {
            *focus.entry(cell(p)).or_insert(0.0) += DT_MS;
        }
        now += DT_MS;
    }
    sc
}

const HEADER: &str = "| variant | warps | warps/veh-min | err p50 (m) | err p95 (m) | err max (m) | err p95 <50 m (m) | owner moving, body held | <50 m within 3 m | max step (m) |\n|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|";

fn me_of(text: &str, tracks: &[Track]) -> (Vec3, &'static str) {
    if let Some(i) = text.find("\"me\":[") {
        let nums: Vec<f32> = text[i + 6..].split(']').next().unwrap_or("").split(',').filter_map(|x| x.trim().parse().ok()).collect();
        if nums.len() == 3 {
            return ([nums[0], nums[1], nums[2]], "recorded");
        }
    }
    // Older traces: the population is centred on the player that produced it.
    let t0 = tracks.iter().map(|t| t.samples[0].t_ms).fold(f64::INFINITY, f64::min);
    let mut xs: Vec<f32> = Vec::new();
    let mut ys: Vec<f32> = Vec::new();
    for t in tracks.iter().filter(|t| t.samples[0].t_ms == t0) {
        xs.push(t.samples[0].pos[0]);
        ys.push(t.samples[0].pos[1]);
    }
    xs.sort_by(f32::total_cmp);
    ys.sort_by(f32::total_cmp);
    ([xs[xs.len() / 2], ys[ys.len() / 2], 0.0], "estimated (median of the first frame)")
}

fn base(kinematic_hold: bool) -> Model {
    Model { load_radius_m: 80.0, load_ms: 1_000.0, tau_s: 0.25, delay_ms: 80.0, kinematic_hold }
}

/// Synthetic always-on check: one car driving at 12 m/s, 150 m from the player, ground loaded
/// only around the player. The control controller holds it frozen and warps it; the kinematic
/// hold keeps it on the owner's path with no warp.
#[test]
fn kinematic_hold_removes_the_hold_then_warp_cycle_of_a_distant_car() {
    let samples: Vec<Sample> = (0..300)
        .map(|k| {
            let t = f64::from(k) * 100.0;
            Sample { t_ms: t, pos: [150.0, -180.0 + 1.2 * k as f32, 0.0], vel: [0.0, 12.0, 0.0] }
        })
        .collect();
    let tracks = vec![Track { id: 1, generation: 1, segment: 0, samples }];
    // A requested tile loads after 3 s of focus: the car waits, the owner drives on.
    let mut m = Model { load_ms: 3_000.0, ..base(false) };
    let mut control = run(&tracks, [0.0; 3], m);
    m.kinematic_hold = true;
    let mut cand = run(&tracks, [0.0; 3], m);
    // Never loading: control leaves a parked car on the road for the whole life.
    let mut never = Model { load_ms: 1.0e12, ..base(false) };
    let mut control_never = run(&tracks, [0.0; 3], never);
    never.kinematic_hold = true;
    let mut cand_never = run(&tracks, [0.0; 3], never);
    eprintln!(
        "{HEADER}\n{}\n{}\n{}\n{}",
        control.row("control, tile loads after 3 s"),
        cand.row("kinematic hold, tile loads after 3 s"),
        control_never.row("control, tile never loads"),
        cand_never.row("kinematic hold, tile never loads")
    );
    assert!(control.warps >= 1, "control should show the hold-then-warp cycle");
    assert_eq!(cand.warps, 0);
    // The residual is the restart from zero speed when the hold ends (modelled lag), not a jump.
    let (c95, k95) = (Score::pct(&mut control.err, 0.95), Score::pct(&mut cand.err, 0.95));
    assert!(k95 * 5.0 < c95, "control p95 {c95} vs kinematic {k95}");
    assert!(cand.max_step_m < 2.0);
    assert!(Score::pct(&mut control_never.err, 0.95) > 100.0);
    assert!(Score::pct(&mut cand_never.err, 0.95) < 3.0);
}

/// A genuine teleport of the same identity upstream still warps with the candidate: the kinematic
/// hold must never hide a real discontinuity by sliding the car across the map.
#[test]
fn kinematic_hold_still_snaps_on_a_real_teleport() {
    let samples: Vec<Sample> = (0..100)
        .map(|k| {
            let t = f64::from(k) * 100.0;
            let x = if k < 50 { 10.0 } else { 300.0 };
            Sample { t_ms: t, pos: [x, 1.2 * k as f32, 0.0], vel: [0.0, 12.0, 0.0] }
        })
        .collect();
    let tracks = vec![Track { id: 1, generation: 1, segment: 0, samples }];
    let mut cand = run(&tracks, [0.0; 3], Model { load_radius_m: 1_000.0, ..base(true) });
    assert!(cand.warps >= 1, "a 290 m upstream jump is a real discontinuity");
    assert!(Score::pct(&mut cand.err, 0.5) < 2.0);
}

#[test]
#[ignore = "needs captured traces in LARP_COOP_NIGHT_TRACES"]
fn captured_traces_control_vs_kinematic_hold() {
    let Ok(list) = std::env::var("LARP_COOP_NIGHT_TRACES") else {
        eprintln!("LARP_COOP_NIGHT_TRACES not set");
        return;
    };
    for path in list.split(':').filter(|p| !p.is_empty()) {
        let text = std::fs::read_to_string(path).expect("trace");
        let tr = parse_trace(&text).expect("parse");
        let tracks: Vec<Track> = tr.tracks.into_iter().filter(|t| t.samples.len() >= 2).collect();
        let (me, how) = me_of(&text, &tracks);
        let name = std::path::Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or("?");
        println!("\n### {name}: {} tracks, mirror player {how}\n", tracks.len());
        for (radius, load_ms) in [(80.0, 1_000.0), (60.0, 2_000.0), (120.0, 500.0)] {
            println!("model: collision radius {radius} m, requested tile loads after {load_ms} ms of focus, tau 0.25 s, delay 80 ms\n");
            println!("{HEADER}");
            for kin in [false, true] {
                let m = Model { load_radius_m: radius, load_ms, ..base(kin) };
                let mut s = run(&tracks, me, m);
                println!("{}", s.row(if kin { "kinematic hold" } else { "control (RC5 hold)" }));
            }
            println!();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Trajectory stage: slots reproduced by the real owner scheduler and receiver interpolator
// (`coop-client` `traj_eval`, file `larp-slot-trace v1`) drive the real DLL smoother.
// Modelled engine (stated, not measured): collision always loaded, first-order velocity lag,
// the velocity actuator has no effect on bodies farther than `dead_beyond_m` from the player
// (hypothesis under test for the sustained lag), the engine creates an asked vehicle
// `ask_latency_ms` after the request at the requested pose.

use larp_coop::pool::{ProgressWatch, PROGRESS_RETRY_MS, fresh_spawn_target};

#[derive(Debug, Clone, Copy)]
struct SlotModel {
    dead_beyond_m: f32,
    ask_latency_ms: u64,
    trajectory: bool,
    smooth: bool,
}

struct SlotRow {
    t: u64,
    id: u16,
    pos: Vec3,
    vel: Vec3,
    heading: f32,
    truth: Vec3,
    dist: f32,
}

fn parse_slots(text: &str) -> Vec<SlotRow> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let p: Vec<f32> = l.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            (p.len() == 14).then(|| SlotRow {
                t: p[0] as u64,
                id: p[1] as u16,
                pos: [p[2], p[3], p[4]],
                vel: [p[5], p[6], p[7]],
                heading: p[8],
                truth: [p[10], p[11], p[12]],
                dist: p[13],
            })
        })
        .collect()
}

#[derive(Default)]
struct SlotScore {
    warps: u32,
    veh_s: f64,
    err: Vec<f32>,
    err_near: Vec<f32>,
    birth_err: Vec<f32>,
    stalls: u32,
    max_step: f32,
    /// Per band (<50, 50-120, >120 m): longest stretches (s) with the body still while its target moves.
    still: [Vec<f32>; 3],
    /// Per band: number of visible stops (body still >= 0.5 s while the target moves).
    stops: [u32; 3],
    /// Frames where the body moved faster than its target + 6 m/s (visible rush).
    rush_frames: u64,
}

fn run_slots(rows: &[SlotRow], m: SlotModel) -> SlotScore {
    struct B {
        pos: Vec3,
        vel: Vec3,
        heading: f32,
        sm: PopVehSmoother,
        prog: ProgressWatch,
        hold: KinematicHold,
        stall_until: Option<f64>,
        pacer: larp_coop::pool::StallPacer,
        still_since: Option<f64>,
        born: bool,
        asked_at: u64,
        asked_pos: Vec3,
    }
    let mut by_t: std::collections::BTreeMap<u64, Vec<&SlotRow>> = std::collections::BTreeMap::new();
    for r in rows {
        by_t.entry(r.t).or_default().push(r);
    }
    let mut bodies: HashMap<u16, B> = HashMap::new();
    let mut sc = SlotScore::default();
    let dt = 0.016f32;
    for (&t, frame) in &by_t {
        let now = t as f64;
        for r in frame {
            let b = bodies.entry(r.id).or_insert(B {
                pos: r.pos,
                vel: [0.0; 3],
                heading: r.heading,
                sm: PopVehSmoother::default(),
                prog: ProgressWatch::default(),
                hold: KinematicHold::default(),
                stall_until: None,
                pacer: larp_coop::pool::StallPacer::default(),
                still_since: None,
                born: false,
                asked_at: t,
                asked_pos: r.pos,
            });
            if !b.born {
                if t < b.asked_at + m.ask_latency_ms {
                    continue;
                }
                b.born = true;
                b.pos = b.asked_pos;
                if m.trajectory
                    && let Some(p) = fresh_spawn_target(b.asked_pos, r.pos, true)
                {
                    b.pos = p;
                }
                sc.birth_err.push(dist2(b.pos, r.truth));
            }
            let before = b.pos;
            let actuator_ok = r.dist <= m.dead_beyond_m;
            if let Some(until) = b.stall_until {
                if now < until {
                    let cap = if m.smooth {
                        larp_coop::pool::stall_step_cap(r.vel[0].hypot(r.vel[1]), dt)
                    } else {
                        larp_coop::pool::STALL_FOLLOW_MAX_STEP_M
                    };
                    if let Some(p) = b.hold.step_bounded(r.pos, r.vel, b.pos, now, cap) {
                        b.pos = p;
                    }
                } else {
                    b.stall_until = None;
                    b.sm.reset();
                    b.prog.reset();
                    b.vel = r.vel;
                    if m.smooth {
                        b.pacer.start_probe(now);
                    }
                }
            }
            if b.stall_until.is_none() {
                b.hold.reset();
                match b.sm.step(PopVehInput {
                    kind: VehicleKind::Ground,
                    slot_pos: r.pos,
                    slot_vel: r.vel,
                    slot_rot: [0.0, 0.0, r.heading],
                    slot_steer_i8: 0,
                    here: b.pos,
                    cur_vel: b.vel,
                    cur_rot: [0.0, 0.0, b.heading],
                    on_ground: true,
                    now_ms: now,
                }) {
                    PopVehPlan::Warp { pos, heading, vel } => {
                        sc.warps += 1;
                        b.pos = pos;
                        b.heading = heading;
                        b.vel = vel;
                        b.prog.reset();
                    }
                    PopVehPlan::Drive { velocity, .. } => {
                        let engine = if actuator_ok { b.vel[0].hypot(b.vel[1]) } else { 0.0 };
                        let probe_stalled = m.smooth
                            && match b.pacer.probe_result(engine, r.vel[0].hypot(r.vel[1]), now) {
                                Some(true) => true,
                                Some(false) => {
                                    b.pacer.physics_ok();
                                    false
                                }
                                None => false,
                            };
                        if m.trajectory && (probe_stalled || b.prog.step(b.pos, r.pos, now)) {
                            sc.stalls += 1;
                            let follow = if m.smooth { b.pacer.retry_after_ms() } else { PROGRESS_RETRY_MS };
                            b.stall_until = Some(now + follow);
                        } else if actuator_ok {
                            let a = 1.0 - (-dt / 0.25f32).exp();
                            for (bv, cv) in b.vel.iter_mut().zip(velocity).take(2) {
                                *bv += (cv - *bv) * a;
                            }
                            b.pos[0] += b.vel[0] * dt;
                            b.pos[1] += b.vel[1] * dt;
                        }
                        b.pos[2] = r.pos[2];
                    }
                }
            }
            let step = dist2(before, b.pos);
            if step < 30.0 {
                sc.max_step = sc.max_step.max(step);
            }
            let band = if r.dist < 50.0 { 0 } else if r.dist <= 120.0 { 1 } else { 2 };
            let target_speed = r.vel[0].hypot(r.vel[1]);
            let body_speed = step / dt;
            if target_speed > 3.0 && body_speed < 0.5 {
                b.still_since.get_or_insert(now);
            } else if let Some(t0) = b.still_since.take() {
                let d = ((now - t0) / 1000.0) as f32;
                sc.still[band].push(d);
                if d >= 0.5 {
                    sc.stops[band] += 1;
                }
            }
            if body_speed > target_speed + 6.0 && step < 30.0 {
                sc.rush_frames += 1;
            }
            let e = dist2(b.pos, r.truth);
            sc.err.push(e);
            if r.dist <= 50.0 {
                sc.err_near.push(e);
            }
            sc.veh_s += f64::from(dt);
        }
    }
    sc
}

#[test]
#[ignore = "needs a slot trace in LARP_COOP_NIGHT_SLOTS"]
fn reproduced_slots_control_vs_trajectory() {
    let Ok(path) = std::env::var("LARP_COOP_NIGHT_SLOTS") else { return };
    let rows = parse_slots(&std::fs::read_to_string(path).expect("read"));
    println!("| actuator model | variant | warps | warps/veh-min | stalls | err p50 (m) | err p95 (m) | err p95 <50 m (m) | birth err p50 (m) | birth err p95 (m) | max step (m) | still p95/max <50 (s) | 50-120 | >120 | visible stops <50/50-120/>120 | rush frames |");
    println!("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for (name, dead) in [("ideal", f32::INFINITY), ("no effect beyond 100 m", 100.0), ("no effect beyond 60 m", 60.0)] {
        for (label, traj, smooth) in [("control", false, false), ("trajectory", true, false), ("trajectory + smooth", true, true)] {
            let mut s = run_slots(&rows, SlotModel { dead_beyond_m: dead, ask_latency_ms: 1_500, trajectory: traj, smooth });
            let pm = f64::from(s.warps) / (s.veh_s / 60.0);
            let r = |v: &mut Vec<f32>, p: f64| Score::pct(v, p);
            let still = |v: &mut Vec<f32>| format!("{:.1}/{:.1}", Score::pct(v, 0.95), Score::pct(v, 1.0));
            let (s0, s1, s2) = (still(&mut s.still[0]), still(&mut s.still[1]), still(&mut s.still[2]));
            println!(
                "| {name} | {label} | {} | {pm:.2} | {} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.1} | {s0} | {s1} | {s2} | {}/{}/{} | {} |",
                s.warps,
                s.stalls,
                r(&mut s.err, 0.5),
                r(&mut s.err, 0.95),
                r(&mut s.err_near, 0.95),
                r(&mut s.birth_err, 0.5),
                r(&mut s.birth_err, 0.95),
                s.max_step,
                s.stops[0],
                s.stops[1],
                s.stops[2],
                s.rush_frames
            );
        }
    }
}

/// Always-on: a body whose velocity writes have no effect stalls, is followed by coordinates and
/// never warps under the trajectory variant; the control variant warps periodically.
#[test]
fn stalled_actuator_is_followed_instead_of_warped() {
    let rows: Vec<SlotRow> = (0..1_000u64)
        .map(|k| {
            let y = 12.0 * (k * 16) as f32 / 1000.0;
            SlotRow { t: k * 16, id: 1, pos: [150.0, y, 0.0], vel: [0.0, 12.0, 0.0], heading: 0.0, truth: [150.0, y, 0.0], dist: 150.0 }
        })
        .collect();
    let mut c = run_slots(&rows, SlotModel { dead_beyond_m: 100.0, ask_latency_ms: 0, trajectory: false, smooth: false });
    let mut t = run_slots(&rows, SlotModel { dead_beyond_m: 100.0, ask_latency_ms: 0, trajectory: true, smooth: false });
    assert!(c.warps >= 2, "control warps {}", c.warps);
    assert_eq!(t.warps, 0);
    assert!(t.stalls >= 1);
    assert!(Score::pct(&mut t.err, 0.95) * 4.0 < Score::pct(&mut c.err, 0.95));
}

/// Always-on: with a body that never responds, the retry cycle (1 s visible stop every 4 s) is
/// replaced by backed-off retries judged after 300 ms, and the catch-up stays near the target speed.
#[test]
fn smoothing_removes_the_periodic_visible_stops_of_a_dead_actuator() {
    let rows: Vec<SlotRow> = (0..2_500u64)
        .map(|k| {
            let y = 11.0 * (k * 16) as f32 / 1000.0;
            SlotRow { t: k * 16, id: 1, pos: [150.0, y, 0.0], vel: [0.0, 11.0, 0.0], heading: 0.0, truth: [150.0, y, 0.0], dist: 150.0 }
        })
        .collect();
    let base = SlotModel { dead_beyond_m: 100.0, ask_latency_ms: 0, trajectory: true, smooth: false };
    let t = run_slots(&rows, base);
    let sm = run_slots(&rows, SlotModel { smooth: true, ..base });
    eprintln!("stops trajectory {:?} smooth {:?}; rush {} vs {}", t.stops, sm.stops, t.rush_frames, sm.rush_frames);
    assert!(t.stops[2] >= 5, "control-of-this-round shows the 4 s cycle");
    assert!(sm.stops[2] * 3 <= t.stops[2], "smoothing removes most visible stops");
    assert!(sm.rush_frames < t.rush_frames);
    assert_eq!(sm.warps, 0);
}

/// Always-on: braking to a stop at a crossing, waiting 6 s and pulling away again with a working
/// actuator is never judged as a stall (no coordinate follow, no warp), with or without smoothing.
#[test]
fn braking_and_queueing_at_a_crossing_is_never_a_stall() {
    let mut rows = Vec::new();
    let (mut y, mut v) = (0.0f32, 12.0f32);
    for k in 0..1_200u64 {
        let t = k * 16;
        let ts = t as f32 / 1000.0;
        // 0-3 s cruise, 3-5 s brake to 0, 5-11 s queue, 11-14 s pull away to 10 m/s.
        v = if ts < 3.0 {
            12.0
        } else if ts < 5.0 {
            (12.0 - 6.0 * (ts - 3.0)).max(0.0)
        } else if ts < 11.0 {
            0.0
        } else {
            (3.4 * (ts - 11.0)).min(10.0)
        };
        y += v * 0.016;
        rows.push(SlotRow { t, id: 1, pos: [40.0, y, 0.0], vel: [0.0, v, 0.0], heading: 0.0, truth: [40.0, y, 0.0], dist: 40.0 });
    }
    let _ = v;
    for smooth in [false, true] {
        let s = run_slots(&rows, SlotModel { dead_beyond_m: f32::INFINITY, ask_latency_ms: 0, trajectory: true, smooth });
        assert_eq!((s.stalls, s.warps), (0, 0), "smooth={smooth}");
    }
}

// ---------------------------------------------------------------------------------------------
// Hybrid stage: control (Trajectory), Continuity smoothing and the hybrid arbiter on the same
// reproduced slots, same clock. Modelled engine as above; the local player stands at `me`.
// Kinematic bodies are placed by the arbiter (no actuator involved); physics bodies use the real
// smoother with the actuator model. Bodies of other vehicles are taken from the previous tick.

use larp_coop::hybrid::{HybridState, Mode, Other, Plan as HPlan, Triggers, interaction_risk};

#[derive(Default)]
struct HybScore {
    warps: u32,
    veh_s: f64,
    err: [Vec<f32>; 3],
    stops: [u32; 3],
    handovers: u32,
    handover_step_max: f32,
    physics_s: f64,
    /// Frames where two bodies overlap (< 2.2 m, same level): pass-through proxy.
    overlaps: u64,
    max_step: f32,
    /// RC7 plan: kinematic placements written, and those a resting body would skip (rest switch).
    kin_writes: u64,
    rest_skips: u64,
    /// RC7 plan: frame-trace anomalies on the simulated bodies (frozen, jump) and writer changes.
    trace_frozen: u32,
    trace_jump: u32,
    trace_trans: u32,
}

#[derive(Clone, Copy, PartialEq)]
enum Variant {
    Control,
    Smooth,
    /// Hybrid with local risk only (`LARP_COOP_SYNC_HYBRID_LOCAL_RISK`, what the offline model always did).
    Hybrid,
    /// Hybrid as RC7 ships it: every pool body within range counts, mirrored neighbours included.
    HybridPool,
}

/// Vehicle kind per owner-local id from a saved capture (`larp-replay-capture v1`).
fn capture_kinds(path: &str) -> HashMap<u16, u8> {
    let mut out = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(path) {
        for l in text.lines().filter(|l| l.starts_with("V ")) {
            let p: Vec<&str> = l.split_whitespace().collect();
            if let (Some(k), Some(id)) = (p.get(3).and_then(|x| x.parse().ok()), p.get(5).and_then(|x| x.parse().ok())) {
                out.entry(id).or_insert(k);
            }
        }
    }
    out
}

fn run_variant_k(rows: &[SlotRow], me: Vec3, dead_beyond_m: f32, v: Variant, kinds: &HashMap<u16, u8>) -> HybScore {
    struct B {
        pos: Vec3,
        vel: Vec3,
        heading: f32,
        sm: PopVehSmoother,
        prog: ProgressWatch,
        hold: KinematicHold,
        pacer: larp_coop::pool::StallPacer,
        stall_until: Option<f64>,
        hyb: HybridState,
        still_since: Option<f64>,
        trace: larp_coop::frame_trace::VehTrace,
        last_write: Option<(Vec3, Vec3)>,
    }
    let mut by_t: std::collections::BTreeMap<u64, Vec<&SlotRow>> = std::collections::BTreeMap::new();
    for r in rows {
        by_t.entry(r.t).or_default().push(r);
    }
    let mut bodies: HashMap<u16, B> = HashMap::new();
    let mut sc = HybScore::default();
    let dt = 0.016f32;
    for (&t, frame) in &by_t {
        let now = t as f64;
        let snapshot: Vec<(u16, Vec3)> = bodies.iter().map(|(&id, b)| (id, b.pos)).collect();
        for r in frame {
            let b = bodies.entry(r.id).or_insert(B {
                pos: r.pos,
                vel: [0.0; 3],
                heading: r.heading,
                sm: PopVehSmoother::default(),
                prog: ProgressWatch::default(),
                hold: KinematicHold::default(),
                pacer: larp_coop::pool::StallPacer::default(),
                stall_until: None,
                hyb: HybridState::default(),
                still_since: None,
                trace: larp_coop::frame_trace::VehTrace::default(),
                last_write: None,
            });
            let before = b.pos;
            let actuator_ok = r.dist <= dead_beyond_m;
            let mut physics = true;
            // Same eligibility as the DLL: ground or bike only (kinds from the capture when given).
            let eligible = kinds.get(&r.id).is_none_or(|&k| k <= 1);
            let mut ctl = larp_coop::frame_trace::Ctl::Physics;
            if matches!(v, Variant::Hybrid | Variant::HybridPool) && eligible {
                // Same filter as the DLL: the local player standing at `me` plus the other bodies of
                // the previous tick (all mirrored here); `Hybrid` drops mirrored bodies.
                let pool: Vec<(Option<usize>, Vec3)> = snapshot.iter().map(|&(id, p)| (Some(usize::from(id)), p)).collect();
                let (others, _) = larp_coop::hybrid::risk_bodies(
                    Some(Other { pos: me, vel: [0.0; 3] }),
                    &pool,
                    Some(usize::from(r.id)),
                    |_| true,
                    v == Variant::Hybrid,
                    b.pos,
                );
                let risk = interaction_risk(b.pos, r.vel, &others);
                let was = b.hyb.mode;
                let (plan, _) = b.hyb.step((r.id, 1, 0), r.pos, r.vel, r.heading, 0.0, b.pos, risk, Triggers { ground_loaded: true, ..Triggers::default() }, now);
                match plan {
                    HPlan::Place { pos, heading, .. } => {
                        let rot = [0.0, 0.0, heading];
                        if larp_coop::hybrid::rest_skip(b.last_write, b.pos, pos, rot) {
                            sc.rest_skips += 1;
                        } else {
                            b.last_write = Some((pos, rot));
                        }
                        sc.kin_writes += 1;
                        b.pos = pos;
                        physics = false;
                        ctl = larp_coop::frame_trace::Ctl::Kinematic;
                    }
                    HPlan::Hold | HPlan::LeavePhysics => {
                        physics = false;
                        ctl = larp_coop::frame_trace::Ctl::KinHold;
                    }
                    HPlan::EnterPhysics { vel } => {
                        b.vel = vel;
                        b.sm.reset();
                        b.last_write = None;
                        physics = false;
                        ctl = larp_coop::frame_trace::Ctl::EnterPhysics;
                    }
                    HPlan::Physics => {}
                }
                if was != b.hyb.mode {
                    sc.handovers += 1;
                    sc.handover_step_max = sc.handover_step_max.max(dist2(before, b.pos));
                }
                if b.hyb.mode == Mode::Physics {
                    sc.physics_s += f64::from(dt);
                }
            }
            if physics {
                let smooth = v == Variant::Smooth;
                if let Some(until) = b.stall_until {
                    if now < until {
                        let cap = if smooth { larp_coop::pool::stall_step_cap(r.vel[0].hypot(r.vel[1]), dt) } else { larp_coop::pool::STALL_FOLLOW_MAX_STEP_M };
                        if let Some(p) = b.hold.step_bounded(r.pos, r.vel, b.pos, now, cap) {
                            b.pos = p;
                        }
                    } else {
                        b.stall_until = None;
                        b.sm.reset();
                        b.prog.reset();
                        b.vel = r.vel;
                        if smooth {
                            b.pacer.start_probe(now);
                        }
                    }
                }
                if b.stall_until.is_none() {
                    b.hold.reset();
                    match b.sm.step(PopVehInput {
                        kind: VehicleKind::Ground,
                        slot_pos: r.pos,
                        slot_vel: r.vel,
                        slot_rot: [0.0, 0.0, r.heading],
                        slot_steer_i8: 0,
                        here: b.pos,
                        cur_vel: b.vel,
                        cur_rot: [0.0, 0.0, b.heading],
                        on_ground: true,
                        now_ms: now,
                    }) {
                        PopVehPlan::Warp { pos, heading, vel } => {
                            sc.warps += 1;
                            b.pos = pos;
                            b.heading = heading;
                            b.vel = vel;
                            b.prog.reset();
                        }
                        PopVehPlan::Drive { velocity, .. } => {
                            let engine = if actuator_ok { b.vel[0].hypot(b.vel[1]) } else { 0.0 };
                            let probe_stalled = smooth
                                && match b.pacer.probe_result(engine, r.vel[0].hypot(r.vel[1]), now) {
                                    Some(true) => true,
                                    Some(false) => {
                                        b.pacer.physics_ok();
                                        false
                                    }
                                    None => false,
                                };
                            if probe_stalled || b.prog.step(b.pos, r.pos, now) {
                                b.stall_until = Some(now + if smooth { b.pacer.retry_after_ms() } else { PROGRESS_RETRY_MS });
                            } else if actuator_ok {
                                let a = 1.0 - (-dt / 0.25f32).exp();
                                for (bv, cv) in b.vel.iter_mut().zip(velocity).take(2) {
                                    *bv += (cv - *bv) * a;
                                }
                                b.pos[0] += b.vel[0] * dt;
                                b.pos[1] += b.vel[1] * dt;
                            }
                            b.pos[2] = r.pos[2];
                        }
                    }
                }
            }
            if physics && b.stall_until.is_some() {
                ctl = larp_coop::frame_trace::Ctl::StallFollow;
            }
            let mut evs = Vec::new();
            b.trace.push(
                larp_coop::frame_trace::Sample { t_ms: now, slot: r.pos, slot_vel: r.vel, actual: b.pos, ctl, ..Default::default() },
                &mut evs,
            );
            for e in &evs {
                match e {
                    larp_coop::frame_trace::Event::Anomaly { cause: larp_coop::frame_trace::Cause::Frozen, .. } => sc.trace_frozen += 1,
                    larp_coop::frame_trace::Event::Anomaly { cause: larp_coop::frame_trace::Cause::Jump, .. } => sc.trace_jump += 1,
                    larp_coop::frame_trace::Event::Transition(_) => sc.trace_trans += 1,
                    _ => {}
                }
            }
            let step = dist2(before, b.pos);
            if step < 30.0 {
                sc.max_step = sc.max_step.max(step);
            }
            let band = if r.dist < 50.0 { 0 } else if r.dist <= 120.0 { 1 } else { 2 };
            sc.err[band].push(dist2(b.pos, r.truth));
            let ts = r.vel[0].hypot(r.vel[1]);
            if ts > 3.0 && step / dt < 0.5 {
                b.still_since.get_or_insert(now);
            } else if let Some(t0) = b.still_since.take()
                && now - t0 >= 500.0
            {
                sc.stops[band] += 1;
            }
            sc.veh_s += f64::from(dt);
        }
        // Overlaps that the owner's world does not have (same level, < 2.2 m between centres while
        // the owners' vehicles are >= 3 m apart): pass-through proxy.
        let ps: Vec<(Vec3, Vec3)> = frame.iter().filter_map(|r| bodies.get(&r.id).map(|b| (b.pos, r.truth))).collect();
        for i in 0..ps.len() {
            for j in (i + 1)..ps.len() {
                if (ps[i].0[2] - ps[j].0[2]).abs() < 1.6 && dist2(ps[i].0, ps[j].0) < 2.2 && dist2(ps[i].1, ps[j].1) >= 3.0 {
                    sc.overlaps += 1;
                }
            }
        }
    }
    sc
}

fn hyb_row(name: &str, label: &str, s: &mut HybScore) -> String {
    let pm = f64::from(s.warps) / (s.veh_s / 60.0).max(1e-9);
    let e = |v: &mut Vec<f32>| format!("{:.1}/{:.1}", Score::pct(v, 0.95), Score::pct(v, 1.0));
    let (a, b, c) = (e(&mut s.err[0]), e(&mut s.err[1]), e(&mut s.err[2]));
    format!(
        "| {name} | {label} | {} | {pm:.2} | {a} | {b} | {c} | {}/{}/{} | {} | {:.1} | {:.0} | {} | {:.1} |",
        s.warps, s.stops[0], s.stops[1], s.stops[2], s.handovers, s.handover_step_max, s.physics_s, s.overlaps, s.max_step
    )
}

#[test]
#[ignore = "needs a slot trace in LARP_COOP_NIGHT_SLOTS"]
fn reproduced_slots_control_continuity_hybrid() {
    let Ok(path) = std::env::var("LARP_COOP_NIGHT_SLOTS") else { return };
    let rows = parse_slots(&std::fs::read_to_string(path).expect("read"));
    let me = [-414.95, 1375.79, 2.85]; // capturing player's position (saved capture, first frame)
    println!("| actuator model | variant | warps | warps/veh-min | err p95/max <50 (m) | 50-120 | >120 | visible stops <50/50-120/>120 | handovers | handover step max (m) | physics s | overlap frames | max step (m) |");
    println!("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    let kinds = std::env::var("LARP_COOP_NIGHT_CAPTURE").map(|p| capture_kinds(&p)).unwrap_or_default();
    println!("vehicle kinds from capture: {}", kinds.len());
    for (name, dead) in [("ideal", f32::INFINITY), ("no effect beyond 100 m", 100.0), ("no effect beyond 60 m", 60.0)] {
        for (label, v) in [("control (Trajectory)", Variant::Control), ("Continuity smoothing", Variant::Smooth), ("hybrid", Variant::Hybrid)] {
            let mut s = run_variant_k(&rows, me, dead, v, &kinds);
            println!("{}", hyb_row(name, label, &mut s));
        }
    }
}

/// RC7 plan steps 2/4: RC7 hybrid (pool neighbours count) vs local-risk hybrid, with frame-trace
/// anomaly counts and the rest-switch write audit. Trace anomalies are capped per life (2 per
/// cause), so they count lives with at least one anomaly rather than every occurrence.
#[test]
#[ignore = "needs a slot trace in LARP_COOP_NIGHT_SLOTS"]
fn reproduced_slots_rc7_pool_vs_local_risk() {
    let Ok(path) = std::env::var("LARP_COOP_NIGHT_SLOTS") else { return };
    let rows = parse_slots(&std::fs::read_to_string(path).expect("read"));
    let me = [-414.95, 1375.79, 2.85];
    let kinds = std::env::var("LARP_COOP_NIGHT_CAPTURE").map(|p| capture_kinds(&p)).unwrap_or_default();
    println!("| actuator model | variant | warps | stops <50/50-120/>120 | handovers | physics s | overlap frames | trace frozen | trace jump | writer changes | kinematic writes | rest skips |");
    println!("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for (name, dead) in [("ideal", f32::INFINITY), ("no effect beyond 100 m", 100.0), ("no effect beyond 60 m", 60.0)] {
        for (label, v) in [("control (Trajectory)", Variant::Control), ("RC7 hybrid (pool risk)", Variant::HybridPool), ("hybrid + local risk", Variant::Hybrid)] {
            let s = run_variant_k(&rows, me, dead, v, &kinds);
            println!(
                "| {name} | {label} | {} | {}/{}/{} | {} | {:.0} | {} | {} | {} | {} | {} | {} |",
                s.warps, s.stops[0], s.stops[1], s.stops[2], s.handovers, s.physics_s, s.overlaps, s.trace_frozen, s.trace_jump, s.trace_trans, s.kin_writes, s.rest_skips
            );
        }
    }
}

#[test]
#[ignore = "diagnosis: needs LARP_COOP_NIGHT_SLOTS"]
fn hybrid_far_error_diagnosis() {
    let Ok(path) = std::env::var("LARP_COOP_NIGHT_SLOTS") else { return };
    let rows = parse_slots(&std::fs::read_to_string(path).expect("read"));
    let me = [-414.95, 1375.79, 2.85];
    // Per-vehicle kinematic error: run only the arbiter, record error vs truth and vs slot.
    type Diag = (HybridState, Vec3, f32, f32, f32, u32, u32);
    let mut st: HashMap<u16, Diag> = HashMap::new();
    let mut by_t: std::collections::BTreeMap<u64, Vec<&SlotRow>> = std::collections::BTreeMap::new();
    for r in &rows {
        by_t.entry(r.t).or_default().push(r);
    }
    for (&t, frame) in &by_t {
        for r in frame {
            let e = st.entry(r.id).or_insert((HybridState::default(), r.pos, 0.0, 0.0, 0.0, 0, 0));
            let risk = interaction_risk(e.1, r.vel, &[Other { pos: me, vel: [0.0; 3] }]);
            let (plan, reset) = e.0.step((r.id, 1, 0), r.pos, r.vel, r.heading, 0.0, e.1, risk, Triggers { ground_loaded: true, ..Triggers::default() }, t as f64);
            match plan {
                HPlan::Place { pos, teleport, .. } => {
                    e.1 = pos;
                    if teleport {
                        e.5 += 1;
                    }
                }
                HPlan::Physics | HPlan::EnterPhysics { .. } => e.1 = r.pos, // ideal physics
                HPlan::Hold | HPlan::LeavePhysics => {}
            }
            if reset.is_some() {
                e.6 += 1;
            }
            if r.dist > 120.0 {
                e.2 = e.2.max(dist2(e.1, r.truth));
                e.3 = e.3.max(dist2(r.pos, r.truth));
                e.4 = e.4.max(r.vel[0].hypot(r.vel[1]));
            }
        }
    }
    let mut v: Vec<_> = st.iter().map(|(id, e)| (e.2, *id, e.3, e.4, e.5, e.6)).collect();
    v.sort_by(|a, b| b.0.total_cmp(&a.0));
    println!("id | body err max | slot err max | max speed | teleports | resets");
    for (err, id, serr, sp, tp, rs) in v.iter().take(12) {
        println!("{id} | {err:.1} | {serr:.1} | {sp:.1} | {tp} | {rs}");
    }
}
