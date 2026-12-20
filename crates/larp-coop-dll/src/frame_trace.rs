//! Per-frame diagnostic history of mirrored vehicles (RC7 sync plan, step 1: find the first wrong
//! frame).
//!
//! Pure, passive and FFI-free. The game side pushes one [`Sample`] per steered vehicle and tick
//! using values it already has (the slot it steers towards, the position it already read, the
//! controller that wrote the body on the previous tick). Nothing here feeds back into steering, so
//! enabling the trace cannot change what the controllers do; it only decides when to dump a short
//! history around an anomaly:
//!
//! - **frozen**: the body did not move for [`FROZEN_MS`] while its target kept advancing;
//! - **jump**: a single-tick displacement far beyond the target speed (a visible correction);
//! - **sink**: the body stayed more than [`SINK_M`] below the owner's height at the same spot for
//!   [`SINK_MS`] (the owner's vehicle origin is the same model, so the heights are comparable);
//! - **flap**: [`FLAP_COUNT`] or more changes between coordinate and physics writers within
//!   [`FLAP_WINDOW_MS`].
//!
//! Every writer change is also measured (position step and speed change across the change) so
//! continuity at the controller handover is a number, not an impression.

use crate::walk::Vec3;

/// Samples kept before an anomaly (about half a second at 60 fps).
pub const RING: usize = 32;
/// Samples captured after an anomaly before the second half of the dump is emitted.
pub const POST: usize = 12;
/// A target advancing while the body stands still for this long is a visible freeze.
pub const FROZEN_MS: f64 = 200.0;
/// Below this per-tick move (m) the body counts as standing still.
pub const FROZEN_STEP_M: f32 = 0.02;
/// The target must advance at least this fast (m/s) for a still body to count as frozen.
pub const FROZEN_TARGET_MPS: f32 = 1.0;
/// ...and cover at least this distance (m) during the freeze.
pub const FROZEN_TARGET_M: f32 = 1.0;
/// Single-tick displacement floor (m) for a jump.
pub const JUMP_MIN_M: f32 = 3.0;
/// Allowance over the target speed (m/s) before a single-tick move is a jump.
pub const JUMP_MARGIN_MPS: f32 = 10.0;
/// Depth below the owner's height (m) that counts as sunk.
pub const SINK_M: f32 = 0.35;
/// Horizontal error (m) under which the heights are compared (same spot on the road).
pub const SINK_SAME_SPOT_M: f32 = 1.5;
/// A sink must persist this long (ms) to count (the plan's 200 ms criterion).
pub const SINK_MS: f64 = 200.0;
/// Writer changes counted for alternation.
pub const FLAP_COUNT: usize = 3;
/// Window (ms) for [`FLAP_COUNT`].
pub const FLAP_WINDOW_MS: f64 = 6_000.0;
/// A sample gap longer than this (ms) restarts every episode (vehicle not steered meanwhile).
pub const GAP_MS: f64 = 250.0;
/// Lifetime (ms) after the first sample that counts as the spawn phase.
pub const SPAWN_PHASE_MS: f64 = 5_000.0;
/// Dumps per cause and vehicle life.
pub const DUMPS_PER_CAUSE: u8 = 2;

/// Who wrote the body on the tick that produced the sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Ctl {
    /// Not steered yet (first sample of a life).
    #[default]
    None = 0,
    /// Hybrid kinematic placement on the trajectory.
    Kinematic = 1,
    /// Hybrid kinematic hold (frozen in place: stale trajectory, blocked path or no ground).
    KinHold = 2,
    /// Hybrid handover to physics on this tick.
    EnterPhysics = 3,
    /// Physics controller (Trajectory smoother).
    Physics = 4,
    /// Hybrid handover back to kinematic on this tick.
    LeavePhysics = 5,
    /// Frozen by the collision gate (optionally following by coordinates).
    GateHold = 6,
    /// Stall follow by coordinates while physics is retried later.
    StallFollow = 7,
    /// Corrective warp.
    Warp = 8,
}

impl Ctl {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Kinematic => "kin",
            Self::KinHold => "kin_hold",
            Self::EnterPhysics => "to_phys",
            Self::Physics => "phys",
            Self::LeavePhysics => "to_kin",
            Self::GateHold => "gate_hold",
            Self::StallFollow => "stall_follow",
            Self::Warp => "warp",
        }
    }

    /// Writer family: coordinates (frozen body) or physics. `None` for warps and unknown.
    pub const fn family(self) -> Option<Family> {
        match self {
            Self::Kinematic | Self::KinHold | Self::LeavePhysics | Self::GateHold | Self::StallFollow => Some(Family::Coords),
            Self::EnterPhysics | Self::Physics => Some(Family::Physics),
            Self::None | Self::Warp => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Coords,
    Physics,
}

/// Why the hybrid arbiter chose its mode (diagnosis only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Reason {
    #[default]
    None = 0,
    PlayerUsing = 1,
    Damage = 2,
    Contact = 3,
    NearLocal = 4,
    NearRemote = 5,
    Stale = 6,
    NoGround = 7,
    /// A local (non-mirrored) body other than the player: residual or duplicate local entity.
    NearLocalBody = 8,
}

impl Reason {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::None => "-",
            Self::PlayerUsing => "player",
            Self::Damage => "damage",
            Self::Contact => "ttc",
            Self::NearLocal => "near_player",
            Self::NearRemote => "near_remote",
            Self::Stale => "stale",
            Self::NoGround => "no_ground",
            Self::NearLocalBody => "near_local_body",
        }
    }
}

/// One steered tick of one vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Sample {
    pub t_ms: f64,
    /// The owner's interpolated pose (the target).
    pub slot: Vec3,
    pub slot_vel: Vec3,
    /// Age (ms) of the newest genuine sample behind the slot.
    pub slot_age_ms: u32,
    /// Where the body actually is.
    pub actual: Vec3,
    /// Writer on the tick that produced `actual`.
    pub ctl: Ctl,
    pub reason: Reason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Frozen = 0,
    Jump = 1,
    Sink = 2,
    Flap = 3,
}

impl Cause {
    pub const ALL: [Cause; 4] = [Cause::Frozen, Cause::Jump, Cause::Sink, Cause::Flap];
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Frozen => "frozen",
            Self::Jump => "jump",
            Self::Sink => "sink",
            Self::Flap => "flap",
        }
    }
}

/// Continuity across one writer change.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transition {
    pub t_ms: f64,
    pub to: Family,
    /// Displacement on the change tick beyond what the target speed explains (m, >= 0).
    pub excess_step_m: f32,
    /// Change of the body's own speed across the change (m/s, absolute).
    pub dv_mps: f32,
    /// Horizontal error to the target just before and just after the change (m).
    pub err_before_m: f32,
    pub err_after_m: f32,
}

/// Something the caller should log.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// An anomaly fired: `rows` is the history leading to it (oldest first).
    Anomaly { cause: Cause, rows: Vec<Sample> },
    /// The samples after an earlier anomaly (oldest first).
    Post { cause: Cause, rows: Vec<Sample> },
    /// A writer change was measured.
    Transition(Transition),
}

/// Passive per-vehicle trace.
#[derive(Debug, Clone, PartialEq)]
pub struct VehTrace {
    ring: [Sample; RING],
    len: usize,
    head: usize,
    born_ms: Option<f64>,
    frozen: Option<(f64, Vec3)>,
    frozen_fired: bool,
    sink_since: Option<f64>,
    sink_fired: bool,
    changes: [f64; FLAP_COUNT],
    n_changes: usize,
    flap_fired: bool,
    last_family: Option<Family>,
    /// A change seen on the previous sample, finalized when the next sample shows its effect.
    pending: Option<(Family, f64, f32, f32, f32)>,
    post: Option<(Cause, usize)>,
    dumps: [u8; 4],
}

impl Default for VehTrace {
    fn default() -> Self {
        Self {
            ring: [Sample::default(); RING],
            len: 0,
            head: 0,
            born_ms: None,
            frozen: None,
            frozen_fired: false,
            sink_since: None,
            sink_fired: false,
            changes: [f64::NEG_INFINITY; FLAP_COUNT],
            n_changes: 0,
            flap_fired: false,
            last_family: None,
            pending: None,
            post: None,
            dumps: [0; 4],
        }
    }
}

fn far2(a: Vec3, b: Vec3) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

fn far3(a: Vec3, b: Vec3) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

fn finite(v: Vec3) -> bool {
    v.iter().all(|c| c.is_finite())
}

impl VehTrace {
    /// Clears the history (identity change, release).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Time since the first sample of this life (ms); `0` before any sample.
    pub fn age_ms(&self, now_ms: f64) -> f64 {
        self.born_ms.map_or(0.0, |b| (now_ms - b).max(0.0))
    }

    /// `true` while the life is in its spawn phase.
    pub fn in_spawn_phase(&self, now_ms: f64) -> bool {
        self.age_ms(now_ms) < SPAWN_PHASE_MS
    }

    fn last(&self) -> Option<Sample> {
        (self.len > 0).then(|| self.ring[(self.head + RING - 1) % RING])
    }

    fn rows(&self, n: usize) -> Vec<Sample> {
        let n = n.min(self.len);
        (0..n).map(|k| self.ring[(self.head + RING - n + k) % RING]).collect()
    }

    fn fire(&mut self, cause: Cause, out: &mut Vec<Event>) {
        if self.post.is_some() || self.dumps[cause as usize] >= DUMPS_PER_CAUSE {
            return;
        }
        self.dumps[cause as usize] += 1;
        out.push(Event::Anomaly { cause, rows: self.rows(RING) });
        self.post = Some((cause, POST));
    }

    /// Records one sample; appends what should be logged to `out` (usually nothing).
    pub fn push(&mut self, s: Sample, out: &mut Vec<Event>) {
        if !finite(s.actual) || !finite(s.slot) || !s.t_ms.is_finite() {
            return;
        }
        let prev = self.last();
        self.born_ms.get_or_insert(s.t_ms);
        self.ring[self.head] = s;
        self.head = (self.head + 1) % RING;
        self.len = (self.len + 1).min(RING);

        if let Some((cause, left)) = self.post {
            if left <= 1 {
                self.post = None;
                out.push(Event::Post { cause, rows: self.rows(POST) });
            } else {
                self.post = Some((cause, left - 1));
            }
        }

        let Some(p) = prev else {
            self.last_family = s.ctl.family();
            return;
        };
        let dt_ms = s.t_ms - p.t_ms;
        if dt_ms <= 0.0 || dt_ms > GAP_MS {
            self.frozen = None;
            self.sink_since = None;
            self.pending = None;
            self.last_family = s.ctl.family();
            return;
        }
        let dt = (dt_ms / 1000.0) as f32;
        let step = far3(s.actual, p.actual);
        let target_speed = p.slot_vel[0].hypot(p.slot_vel[1]).max(far2(s.slot, p.slot) / dt);

        // Finalize a writer change seen on the previous sample: its effect is this step.
        if let Some((to, t, step_change, v_before, err_before)) = self.pending.take() {
            let v_after = step / dt;
            out.push(Event::Transition(Transition {
                t_ms: t,
                to,
                excess_step_m: step_change,
                dv_mps: (v_after - v_before).abs(),
                err_before_m: err_before,
                err_after_m: far2(s.actual, s.slot),
            }));
        }
        if let (Some(f), Some(last)) = (s.ctl.family(), self.last_family)
            && f != last
        {
            let excess = (step - target_speed * dt).max(0.0);
            // Speed before the change: the step that led to `p` (sample before it, if any).
            let v_before = if self.len >= 3 {
                let pp = self.ring[(self.head + RING - 3) % RING];
                let dtp = ((p.t_ms - pp.t_ms) / 1000.0) as f32;
                if dtp > 0.0 { far3(p.actual, pp.actual) / dtp } else { step / dt }
            } else {
                step / dt
            };
            self.pending = Some((f, s.t_ms, excess, v_before, far2(p.actual, p.slot)));
            self.changes[self.n_changes % FLAP_COUNT] = s.t_ms;
            self.n_changes += 1;
        }
        if s.ctl.family().is_some() {
            self.last_family = s.ctl.family();
        }

        // Jump: one tick far beyond the target speed.
        if step > JUMP_MIN_M.max((target_speed + JUMP_MARGIN_MPS) * dt) {
            self.fire(Cause::Jump, out);
        }

        // Frozen while the target advances.
        let target_moving = far2(s.slot, p.slot) / dt >= FROZEN_TARGET_MPS;
        if step < FROZEN_STEP_M && target_moving {
            let (since, from) = *self.frozen.get_or_insert((p.t_ms, p.slot));
            if !self.frozen_fired && s.t_ms - since >= FROZEN_MS && far2(s.slot, from) >= FROZEN_TARGET_M {
                self.frozen_fired = true;
                self.fire(Cause::Frozen, out);
            }
        } else if step >= FROZEN_STEP_M {
            self.frozen = None;
            self.frozen_fired = false;
        }

        // Sunk below the owner's height at the same spot.
        let sunk = far2(s.actual, s.slot) <= SINK_SAME_SPOT_M && s.slot[2] - s.actual[2] > SINK_M;
        if sunk {
            let since = *self.sink_since.get_or_insert(s.t_ms);
            if !self.sink_fired && s.t_ms - since >= SINK_MS {
                self.sink_fired = true;
                self.fire(Cause::Sink, out);
            }
        } else {
            self.sink_since = None;
            self.sink_fired = false;
        }

        // Alternation between writers.
        let recent = self.changes.iter().filter(|&&t| s.t_ms - t <= FLAP_WINDOW_MS).count();
        if recent >= FLAP_COUNT {
            if !self.flap_fired {
                self.flap_fired = true;
                self.fire(Cause::Flap, out);
            }
        } else {
            self.flap_fired = false;
        }
    }
}

/// Distance band to the local player.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Band {
    Near = 0,
    Mid = 1,
    Far = 2,
}

impl Band {
    pub fn of(dist_m: f32) -> Band {
        if dist_m < 50.0 {
            Band::Near
        } else if dist_m < 120.0 {
            Band::Mid
        } else {
            Band::Far
        }
    }
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Near => "lt50",
            Self::Mid => "50-120",
            Self::Far => "gt120",
        }
    }
}

/// Vehicle family for the report (cars, bikes, boats separated as the plan asks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Car = 0,
    Bike = 1,
    Boat = 2,
    Other = 3,
}

impl Kind {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Car => "car",
            Self::Bike => "bike",
            Self::Boat => "boat",
            Self::Other => "other",
        }
    }
}

const KINDS: usize = 4;
const BANDS: usize = 3;

/// Session aggregate: observed vehicle-seconds and anomaly counts per kind, band and phase, plus
/// transition continuity. Gives failures per visible minute and per transition.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TraceStats {
    /// `[kind][band][spawn?]` vehicle-seconds observed.
    pub secs: [[[f64; 2]; BANDS]; KINDS],
    /// `[cause][kind][band][spawn?]`.
    pub events: [[[[u32; 2]; BANDS]; KINDS]; 4],
    pub transitions: u32,
    pub trans_excess: Vec<f32>,
    pub trans_dv: Vec<f32>,
    /// Transitions whose excess step exceeds 0.5 m (a visible hop at the change).
    pub trans_hops: u32,
    /// Age (ms) of the newest genuine sample behind moving targets, per distance band (bounded):
    /// network cadence per entity before any radius is widened.
    pub ages: [Vec<u32>; BANDS],
}

impl TraceStats {
    pub fn observe(&mut self, kind: Kind, band: Band, spawn: bool, dt_s: f64) {
        if dt_s.is_finite() && dt_s > 0.0 && dt_s < GAP_MS / 1000.0 {
            self.secs[kind as usize][band as usize][usize::from(spawn)] += dt_s;
        }
    }

    /// Records the sample age of a moving target (bounded memory: first 4096 per band).
    pub fn age(&mut self, band: Band, moving: bool, age_ms: u32) {
        let v = &mut self.ages[band as usize];
        if moving && age_ms != u32::MAX && v.len() < 4096 {
            v.push(age_ms);
        }
    }

    pub fn note(&mut self, ev: &Event, kind: Kind, band: Band, spawn: bool) {
        match ev {
            Event::Anomaly { cause, .. } => self.events[*cause as usize][kind as usize][band as usize][usize::from(spawn)] += 1,
            Event::Post { .. } => {}
            Event::Transition(t) => {
                self.transitions += 1;
                if t.excess_step_m > 0.5 {
                    self.trans_hops += 1;
                }
                // Bounded memory: keep the first 4096 measurements for percentiles.
                if self.trans_excess.len() < 4096 {
                    self.trans_excess.push(t.excess_step_m);
                    self.trans_dv.push(t.dv_mps);
                }
            }
        }
    }

    /// One summary line (no paths, no identities).
    pub fn line(&self) -> String {
        let mut secs = Vec::new();
        let mut evs = Vec::new();
        for k in [Kind::Car, Kind::Bike, Kind::Boat, Kind::Other] {
            for b in [Band::Near, Band::Mid, Band::Far] {
                for (ph, tag) in [(1usize, "spawn"), (0usize, "steady")] {
                    let s = self.secs[k as usize][b as usize][ph];
                    if s >= 0.05 {
                        secs.push(format!("{}/{}/{}={:.1}", k.tag(), b.tag(), tag, s));
                    }
                    for c in Cause::ALL {
                        let n = self.events[c as usize][k as usize][b as usize][ph];
                        if n > 0 {
                            evs.push(format!("{}/{}/{}/{}={}", c.tag(), k.tag(), b.tag(), tag, n));
                        }
                    }
                }
            }
        }
        let age = |b: Band| {
            let v: Vec<f32> = self.ages[b as usize].iter().map(|&a| a as f32).collect();
            format!("{}={:.0}/{:.0}", b.tag(), pct(&v, 50), pct(&v, 95))
        };
        format!(
            "secs[{}] events[{}] trans n={} hops_gt0.5m={} excess_p95={:.2}m dv_p50={:.1} dv_p95={:.1}m/s age_p50/p95[{} {} {}]ms",
            secs.join(" "),
            evs.join(" "),
            self.transitions,
            self.trans_hops,
            pct(&self.trans_excess, 95),
            pct(&self.trans_dv, 50),
            pct(&self.trans_dv, 95),
            age(Band::Near),
            age(Band::Mid),
            age(Band::Far)
        )
    }
}

fn pct(v: &[f32], p: usize) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let mut a = v.to_vec();
    a.sort_by(f32::total_cmp);
    a[((a.len() - 1) * p) / 100]
}

/// One dump row (compact, positions rounded to cm).
pub fn row_line(id: u16, t0: f64, s: &Sample) -> String {
    format!(
        "sync_frame row id={id} dt={:+.0}ms ctl={} why={} slot=({:.2},{:.2},{:.2}) act=({:.2},{:.2},{:.2}) err={:.2}m dz={:+.2}m v={:.1} age={}ms",
        s.t_ms - t0,
        s.ctl.tag(),
        s.reason.tag(),
        s.slot[0],
        s.slot[1],
        s.slot[2],
        s.actual[0],
        s.actual[1],
        s.actual[2],
        far2(s.actual, s.slot),
        s.actual[2] - s.slot[2],
        s.slot_vel[0].hypot(s.slot_vel[1]),
        s.slot_age_ms
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(t: f64, slot: Vec3, actual: Vec3, ctl: Ctl) -> Sample {
        Sample { t_ms: t, slot, slot_vel: [0.0, 10.0, 0.0], actual, ctl, ..Sample::default() }
    }

    fn run(tr: &mut VehTrace, samples: impl IntoIterator<Item = Sample>) -> Vec<Event> {
        let mut out = Vec::new();
        for x in samples {
            tr.push(x, &mut out);
        }
        out
    }

    fn causes(ev: &[Event]) -> Vec<Cause> {
        ev.iter().filter_map(|e| if let Event::Anomaly { cause, .. } = e { Some(*cause) } else { None }).collect()
    }

    #[test]
    fn a_smoothly_followed_vehicle_produces_no_anomaly() {
        let mut tr = VehTrace::default();
        let ev = run(&mut tr, (0..600).map(|k| {
            let t = f64::from(k) * 16.0;
            let y = 10.0 * t as f32 / 1000.0;
            s(t, [0.0, y, 0.0], [0.0, y - 0.3, 0.0], Ctl::Kinematic)
        }));
        assert!(ev.is_empty(), "{ev:?}");
    }

    #[test]
    fn a_body_standing_still_while_its_target_advances_is_frozen_once_with_history() {
        let mut tr = VehTrace::default();
        let mut ev = run(&mut tr, (0..60).map(|k| {
            let t = f64::from(k) * 16.0;
            let y = 10.0 * t as f32 / 1000.0;
            s(t, [0.0, y, 0.0], [0.0, y, 0.0], Ctl::Physics)
        }));
        assert!(ev.is_empty());
        // Body stops at y = 9.44 while the target keeps going for 0.5 s.
        ev = run(&mut tr, (60..92).map(|k| {
            let t = f64::from(k) * 16.0;
            let y = 10.0 * t as f32 / 1000.0;
            s(t, [0.0, y, 0.0], [0.0, 9.44, 0.0], Ctl::Physics)
        }));
        assert_eq!(causes(&ev), vec![Cause::Frozen]);
        let Event::Anomaly { rows, .. } = &ev[0] else { panic!() };
        assert_eq!(rows.len(), RING);
        assert!(rows.windows(2).all(|w| w[0].t_ms < w[1].t_ms), "oldest first");
        // The post half follows after POST samples.
        assert!(ev.iter().any(|e| matches!(e, Event::Post { cause: Cause::Frozen, rows } if rows.len() == POST)));
    }

    #[test]
    fn a_parked_car_with_a_still_target_is_never_frozen() {
        let mut tr = VehTrace::default();
        let ev = run(&mut tr, (0..300).map(|k| s(f64::from(k) * 16.0, [3.0, 3.0, 0.0], [3.0, 3.0, 0.0], Ctl::Physics)));
        assert!(ev.is_empty());
    }

    #[test]
    fn a_single_tick_teleport_is_a_jump_but_fast_driving_is_not() {
        let mut tr = VehTrace::default();
        // 40 m/s driving: 0.64 m per tick, well under the jump threshold.
        let mut v: Vec<Sample> = (0..30)
            .map(|k| {
                let t = f64::from(k) * 16.0;
                let y = 40.0 * t as f32 / 1000.0;
                Sample { slot_vel: [0.0, 40.0, 0.0], ..s(t, [0.0, y, 0.0], [0.0, y, 0.0], Ctl::Physics) }
            })
            .collect();
        assert!(run(&mut tr, v.clone()).is_empty());
        let last = v.last().copied().unwrap();
        v = vec![Sample { t_ms: last.t_ms + 16.0, actual: [0.0, last.actual[1] + 12.0, 0.0], ..last }];
        assert_eq!(causes(&run(&mut tr, v)), vec![Cause::Jump]);
    }

    #[test]
    fn a_sink_must_persist_200_ms_at_the_same_spot() {
        let mut tr = VehTrace::default();
        // 150 ms sunk by 0.5 m: not enough.
        let short = run(&mut tr, (0..10).map(|k| s(f64::from(k) * 16.0, [0.0, 0.0, 10.0], [0.0, 0.0, 9.5], Ctl::Physics)));
        assert!(short.is_empty());
        let ok = run(&mut tr, (10..14).map(|k| s(f64::from(k) * 16.0, [0.0, 0.0, 10.0], [0.0, 0.0, 10.0], Ctl::Physics)));
        assert!(ok.is_empty());
        // 300 ms sunk: fires once.
        let long = run(&mut tr, (14..34).map(|k| s(f64::from(k) * 16.0, [0.0, 0.0, 10.0], [0.0, 0.0, 9.5], Ctl::Physics)));
        assert_eq!(causes(&long), vec![Cause::Sink]);
        // A body far from its target is not compared (different spot on a slope).
        let mut tr = VehTrace::default();
        let far = run(&mut tr, (0..40).map(|k| s(f64::from(k) * 16.0, [0.0, 0.0, 10.0], [4.0, 0.0, 9.0], Ctl::Physics)));
        assert!(causes(&far).is_empty());
    }

    #[test]
    fn writer_changes_are_measured_and_alternation_is_flagged() {
        let mut tr = VehTrace::default();
        let mut out = Vec::new();
        let mut t = 0.0;
        let mut y = 0.0f32;
        for (n, ctl) in [(30, Ctl::Kinematic), (30, Ctl::Physics), (30, Ctl::Kinematic), (30, Ctl::Physics)] {
            for _ in 0..n {
                t += 16.0;
                y += 0.16;
                tr.push(s(t, [0.0, y, 0.0], [0.0, y, 0.0], ctl), &mut out);
            }
        }
        let trans: Vec<&Transition> = out.iter().filter_map(|e| if let Event::Transition(t) = e { Some(t) } else { None }).collect();
        assert_eq!(trans.len(), 3);
        assert!(trans.iter().all(|t| t.excess_step_m < 0.01 && t.dv_mps < 0.5), "{trans:?}");
        assert_eq!(causes(&out), vec![Cause::Flap]);
    }

    #[test]
    fn a_hop_at_the_handover_is_measured() {
        let mut tr = VehTrace::default();
        let mut out = Vec::new();
        for k in 0..20 {
            let t = f64::from(k) * 16.0;
            let y = 0.16 * k as f32;
            tr.push(s(t, [0.0, y, 0.0], [0.0, y, 0.0], Ctl::Kinematic), &mut out);
        }
        // Handover tick: the body lands 1.5 m off; then it stands still (dead actuator).
        tr.push(s(320.0, [0.0, 3.2, 0.0], [1.5, 3.2, 0.0], Ctl::EnterPhysics), &mut out);
        tr.push(s(336.0, [0.0, 3.36, 0.0], [1.5, 3.2, 0.0], Ctl::Physics), &mut out);
        let t = out.iter().find_map(|e| if let Event::Transition(t) = e { Some(*t) } else { None }).unwrap();
        assert_eq!(t.to, Family::Physics);
        assert!(t.excess_step_m > 1.0, "{t:?}");
        assert!(t.dv_mps > 5.0, "speed collapses across the change: {t:?}");
    }

    #[test]
    fn dumps_are_bounded_per_cause_and_life_and_a_gap_restarts_episodes() {
        let mut tr = VehTrace::default();
        let mut out = Vec::new();
        let mut t = 0.0;
        for _ in 0..5 {
            // Five separate jumps, spaced so every post capture completes.
            for _ in 0..20 {
                t += 16.0;
                tr.push(s(t, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], Ctl::Physics), &mut out);
            }
            t += 16.0;
            tr.push(s(t, [0.0, 0.0, 0.0], [20.0, 0.0, 0.0], Ctl::Physics), &mut out);
            t += 16.0;
            tr.push(s(t, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], Ctl::Physics), &mut out);
        }
        assert_eq!(causes(&out).len(), usize::from(DUMPS_PER_CAUSE));
        // A long gap never counts as a step.
        let mut tr = VehTrace::default();
        let mut out = Vec::new();
        tr.push(s(0.0, [0.0; 3], [0.0; 3], Ctl::Physics), &mut out);
        tr.push(s(5_000.0, [0.0; 3], [50.0, 0.0, 0.0], Ctl::Physics), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn the_trace_is_passive_the_same_samples_give_the_same_events() {
        let make = || {
            (0..400).map(|k| {
                let t = f64::from(k) * 16.0;
                let y = 10.0 * t as f32 / 1000.0;
                let ctl = if (k / 50) % 2 == 0 { Ctl::Kinematic } else { Ctl::Physics };
                let actual = if k % 97 == 0 { [5.0, y, 0.0] } else { [0.0, y, 0.0] };
                s(t, [0.0, y, 0.0], actual, ctl)
            })
        };
        let mut a = VehTrace::default();
        let mut b = VehTrace::default();
        assert_eq!(run(&mut a, make()), run(&mut b, make()));
    }

    #[test]
    fn stats_split_by_kind_band_and_phase_and_summarise_transitions() {
        let mut st = TraceStats::default();
        st.observe(Kind::Car, Band::of(30.0), false, 0.1);
        st.observe(Kind::Boat, Band::of(200.0), true, 0.2);
        st.observe(Kind::Car, Band::of(30.0), false, 5.0); // gap: ignored
        st.note(&Event::Anomaly { cause: Cause::Frozen, rows: vec![] }, Kind::Car, Band::Near, false);
        st.note(
            &Event::Transition(Transition { t_ms: 0.0, to: Family::Physics, excess_step_m: 0.8, dv_mps: 3.0, err_before_m: 0.0, err_after_m: 0.0 }),
            Kind::Car,
            Band::Near,
            false,
        );
        let line = st.line();
        assert!(line.contains("car/lt50/steady=0.1"), "{line}");
        assert!(line.contains("boat/gt120/spawn=0.2"), "{line}");
        assert!(line.contains("frozen/car/lt50/steady=1"), "{line}");
        assert!(line.contains("trans n=1 hops_gt0.5m=1"), "{line}");
        st.age(Band::Near, true, 120);
        st.age(Band::Near, false, 9_000); // parked: not a cadence sample
        st.age(Band::Near, true, u32::MAX); // no sample yet
        assert!(st.line().contains("age_p50/p95[lt50=120/120"), "{}", st.line());
        assert!(!line.contains('/') || !line.contains("home"), "no paths");
        assert_eq!(Band::of(49.9), Band::Near);
        assert_eq!(Band::of(50.0), Band::Mid);
        assert_eq!(Band::of(120.0), Band::Far);
    }
}
