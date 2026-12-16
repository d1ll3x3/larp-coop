//! Adaptive jitter-buffer interpolation for remote players and shared vehicles.
//!
//! Each remote player's 30 Hz [`PlayerState`] samples enter a [`Track`] of
//! [`SAMPLES`] entries. Playback happens at `now - skew - delay`, where `skew`
//! tracks the clock offset from the fastest packets and `delay` adapts smoothly
//! between [`ADAPTIVE_MIN_MS`] (50 ms) and [`ADAPTIVE_MAX_MS`] (240 ms) to
//! absorb jitter with minimal delay. On adaptive streams, a gentle bounded
//! horizontal velocity lead (at most [`MAX_LEAD_MS`], zeroed on stop) trims
//! residual buffering lag without rubberbanding.

use std::collections::VecDeque;

use crate::{PlayerState, VehicleState, pflag};

/// Samples kept per remote player.
pub const SAMPLES: usize = 32;
/// Initial adaptive playback delay (ms), settling down quickly on clean links.
pub const DEFAULT_DELAY_MS: f64 = 24.0;
/// Longest dead-reckoning past the newest state (ms).
pub const COAST_MS: f64 = 250.0;
/// Jump distance threshold above which we snap instead of sliding (m).
pub const SNAP_M: f32 = 25.0;
/// Silence threshold after which a track is considered stale (ms).
pub const STALE_MS: f64 = 4500.0;

pub const ADAPTIVE_MIN_MS: f64 = 14.0;
pub const ADAPTIVE_MAX_MS: f64 = 180.0;
pub const SEND_INTERVAL_MS: f64 = 20.0;
pub const LOSS_MARGIN_MS: f64 = 4.0;
pub const TAIL_FACTOR: f64 = 0.85;
pub const LATENESS_SAMPLES: usize = 40;
pub const FASTEST_WINDOW_MS: f64 = 2500.0;
pub const FAST_PERCENTILE: f64 = 0.1;
pub const SLEW_UP_MS_PER_S: f64 = 45.0;
pub const SLEW_DOWN_MS_PER_S: f64 = 30.0;
pub const ADAPT_AFTER: usize = 10;
/// Receiver frame/stall gap (ms) above which an arrival-time spike is treated as
/// a local hitch (shader/disk/alt-tab stall) rather than remote network jitter.
pub const LOCAL_STALL_MS: f64 = 150.0;
/// Maximum horizontal velocity lead applied on adaptive on-foot streams (ms).
pub const MAX_LEAD_MS: f64 = 90.0;
/// Speed below which velocity lead is disabled so stops stay crisp (m/s).
pub const LEAD_STOP_SPEED_MS: f32 = 0.20;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DelayMode {
    Fixed(f64),
    Adaptive,
}

pub fn adaptive_target(p90_lateness_ms: f64) -> f64 {
    let p90 = p90_lateness_ms.max(0.0);
    (p90 * (1.0 + TAIL_FACTOR) + SEND_INTERVAL_MS * 0.65 + LOSS_MARGIN_MS).clamp(ADAPTIVE_MIN_MS, ADAPTIVE_MAX_MS)
}

/// Step threshold (ms) above which clock skew resets immediately (stall / reconnect).
pub const SKEW_STEP_RESET_MS: f64 = 250.0;
/// Maximum downward skew adjustment per packet (ms) so a single bunched UDP packet
/// on high-RTT links never snaps playback prematurely into coasting overshoot.
pub const SKEW_MAX_DOWN_MS: f64 = 3.5;
/// Maximum upward skew drift per packet (ms) tracking slow route/clock drift.
pub const SKEW_MAX_UP_MS: f64 = 0.35;

/// Smooths local-vs-remote clock skew across jittery WAN links: snaps on major
/// step changes (`> 250 ms`), pulls down gently (`<= 3.5 ms/pkt`) on fast packets
/// to resist UDP bunching spikes, and drifts up slowly (`<= 0.35 ms/pkt`) on route shifts.
pub fn smooth_skew(prev: f64, sample: f64) -> f64 {
    let diff = sample - prev;
    if diff.abs() > SKEW_STEP_RESET_MS {
        sample
    } else if diff < 0.0 {
        prev + (diff * 0.35).max(-SKEW_MAX_DOWN_MS)
    } else {
        prev + diff.min(SKEW_MAX_UP_MS)
    }
}

/// Applies a gentle bounded horizontal velocity lead (`<= MAX_LEAD_MS`) on
/// adaptive on-foot streams, disabled when stopped, paused, dead, or reversing.
pub fn apply_bounded_lead(a: &PlayerState, b: &PlayerState, s: &mut PlayerState, delay_ms: f64) {
    if s.has(pflag::PAUSED) || s.has(pflag::DEAD) || s.has(pflag::ON_DECK) {
        return;
    }
    let speed = s.vel[0].hypot(s.vel[1]);
    let end_speed = b.vel[0].hypot(b.vel[1]);
    if speed < LEAD_STOP_SPEED_MS || end_speed < LEAD_STOP_SPEED_MS {
        return;
    }
    // Cancel lead on direction reversal to avoid overshoot/rubberbanding.
    if a.vel[0] * b.vel[0] + a.vel[1] * b.vel[1] < 0.0 {
        return;
    }
    let lead_s = ((delay_ms * 0.72).clamp(0.0, MAX_LEAD_MS) / 1000.0) as f32;
    s.pos[0] += s.vel[0] * lead_s;
    s.pos[1] += s.vel[1] * lead_s;
}

fn percentile(values: &VecDeque<f64>, p: f64) -> f64 {
    let mut v: Vec<f64> = values.iter().copied().collect();
    v.sort_by(f64::total_cmp);
    let i = ((v.len().saturating_sub(1)) as f64 * p).round() as usize;
    v.get(i).copied().unwrap_or(0.0)
}

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [mix(a[0], b[0], t), mix(a[1], b[1], t), mix(a[2], b[2], t)]
}

/// Returns `true` when the arrival-time spike on an incoming packet was caused by a
/// local receiver frame hitch (`>= LOCAL_STALL_MS`) rather than genuine network jitter:
/// either the caller reported an explicit local tick gap `>= LOCAL_STALL_MS`, or local
/// wall time jumped `>= LOCAL_STALL_MS` while the sender's packet timestamp only advanced
/// by a small fraction (packets queued in the local OS socket during a local freeze).
pub fn is_local_receiver_stall(local_gap_ms: f64, remote_dt_ms: f64, explicit_frame_dt_ms: Option<f64>) -> bool {
    if explicit_frame_dt_ms.is_some_and(|dt| dt.is_finite() && dt >= LOCAL_STALL_MS) {
        return true;
    }
    local_gap_ms.is_finite()
        && remote_dt_ms.is_finite()
        && local_gap_ms >= LOCAL_STALL_MS
        && remote_dt_ms >= 0.0
        && remote_dt_ms + 80.0 < local_gap_ms
        && remote_dt_ms < local_gap_ms * 0.65
}

/// Shortest signed angular delta `b - a` wrapped into `(-pi, pi]`.
pub fn shortest_turn(a: f32, b: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    (b - a + 3.0 * PI).rem_euclid(TAU) - PI
}

/// Shortest-arc angular interpolation in radians, normalized to `0..2pi`.
pub fn mix_angle(a: f32, b: f32, t: f32) -> f32 {
    use std::f32::consts::TAU;
    (a + shortest_turn(a, b) * t).rem_euclid(TAU)
}

/// Tangent-clamped cubic Hermite interpolation for heading (`0..2pi`) and angular
/// yaw rate (`rad/s`), falling back to linear [`mix_angle`] on incoherent rates,
/// reversals, or out-of-range spans so headings never overshoot or snap backward.
pub fn hermite_angle_yaw(
    a_rad: f32,
    rate_a_rad_s: f32,
    b_rad: f32,
    rate_b_rad_s: f32,
    span_ms: u32,
    t: f32,
) -> (f32, f32) {
    use std::f32::consts::TAU;
    let delta = shortest_turn(a_rad, b_rad);
    let lin_h = (a_rad + delta * t).rem_euclid(TAU);
    let lin_r = mix(rate_a_rad_s, rate_b_rad_s, t);
    if !(8..=400).contains(&span_ms)
        || !a_rad.is_finite()
        || !b_rad.is_finite()
        || !rate_a_rad_s.is_finite()
        || !rate_b_rad_s.is_finite()
        || !t.is_finite()
    {
        return (lin_h, lin_r);
    }
    let span_s = span_ms as f32 / 1000.0;
    let r0 = rate_a_rad_s.clamp(-MAX_EXTRAPOLATE_YAW_RAD_S, MAX_EXTRAPOLATE_YAW_RAD_S);
    let r1 = rate_b_rad_s.clamp(-MAX_EXTRAPOLATE_YAW_RAD_S, MAX_EXTRAPOLATE_YAW_RAD_S);
    let m0_raw = r0 * span_s;
    let m1_raw = r1 * span_s;
    let d_abs = delta.abs();

    // Reject sign conflicts or negligible turns where linear blend is already exact.
    if d_abs < 1e-4 && m0_raw.abs() < 1e-3 && m1_raw.abs() < 1e-3 {
        return (lin_h, lin_r);
    }
    if d_abs >= 1e-4 && (m0_raw * delta < -0.04 * d_abs || m1_raw * delta < -0.04 * d_abs) {
        return (lin_h, lin_r);
    }
    // Check average rate coherence against actual shortest-arc displacement.
    let avg_m = 0.5 * (m0_raw + m1_raw);
    if d_abs >= 0.02 && (avg_m.abs() < d_abs * 0.35 || avg_m.abs() > d_abs * 2.2 + 0.15) {
        return (lin_h, lin_r);
    }

    // Monotonic Fritsch-Carlson tangent clamp (<= 2.2 * |delta|) prevents overshoot.
    let max_m = (2.2 * d_abs).max(0.05);
    let m0 = m0_raw.clamp(-max_m, max_m);
    let m1 = m1_raw.clamp(-max_m, max_m);

    let t = t.clamp(0.0, 1.0);
    let t2 = t * t;
    let t3 = t2 * t;
    let h10 = t3 - 2.0 * t2 + t;
    let h01 = -2.0 * t3 + 3.0 * t2;
    let h11 = t3 - t2;

    let dh10 = 3.0 * t2 - 4.0 * t + 1.0;
    let dh01 = -6.0 * t2 + 6.0 * t;
    let dh11 = 3.0 * t2 - 2.0 * t;

    let offset = h10 * m0 + h01 * delta + h11 * m1;
    // Hard monotonicity guard: interpolated angle stays inside `[min(0, delta), max(0, delta)]`.
    let clamped_off = if delta >= 0.0 {
        offset.clamp(0.0, delta)
    } else {
        offset.clamp(delta, 0.0)
    };
    let rate = ((dh10 * m0 + dh01 * delta + dh11 * m1) / span_s)
        .clamp(-MAX_EXTRAPOLATE_YAW_RAD_S, MAX_EXTRAPOLATE_YAW_RAD_S);
    ((a_rad + clamped_off).rem_euclid(TAU), rate)
}

/// Shortest-arc angular interpolation in radians, normalized to `-pi..pi`
/// (pitch and roll, which sit around zero).
pub fn mix_signed_angle(a: f32, b: f32, t: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    let turn = (b - a + 3.0 * PI).rem_euclid(TAU) - PI;
    (a + turn * t + PI).rem_euclid(TAU) - PI
}

fn step(p: [f32; 3], v: [f32; 3], seconds: f32) -> [f32; 3] {
    [p[0] + v[0] * seconds, p[1] + v[1] * seconds, p[2] + v[2] * seconds]
}

pub fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    Between,
    Oldest,
    Coasting(u32),
    Snapped,
    Boundary,
}

/// Flags identifying non-ground-locomotion states whose coasted velocity and
/// `move_speed` are preserved even once position extrapolation hits [`COAST_MS`].
const NON_GROUND_COAST_FLAGS: u16 = pflag::PAUSED
    | pflag::DEAD
    | pflag::RAGDOLL
    | pflag::IN_VEHICLE
    | pflag::ON_DECK
    | pflag::SWIMMING
    | pflag::JUMPING
    | pflag::FALLING;

pub fn is_boundary(a: &PlayerState, b: &PlayerState) -> bool {
    a.has(pflag::IN_VEHICLE) != b.has(pflag::IN_VEHICLE)
        || a.has(pflag::ON_DECK) != b.has(pflag::ON_DECK)
        || (a.has(pflag::ON_DECK) && a.vehicle_net_id != b.vehicle_net_id)
        || a.model_key != b.model_key
}

#[derive(Debug, Clone)]
pub struct Track {
    samples: VecDeque<PlayerState>,
    skew: f64,
    heard_ms: f64,
    delay_ms: f64,
    mode: DelayMode,
    recent: VecDeque<(f64, f64)>,
    lateness: VecDeque<f64>,
    adapted_ms: f64,
    stall_ignored_count: u32,
}

impl Default for Track {
    fn default() -> Track {
        Track::with_mode(DelayMode::Adaptive)
    }
}

impl Track {
    pub fn new(delay_ms: f64) -> Track {
        Track::with_mode(DelayMode::Fixed(delay_ms))
    }

    pub fn adaptive() -> Track {
        Track::with_mode(DelayMode::Adaptive)
    }

    pub fn with_mode(mode: DelayMode) -> Track {
        let delay_ms = match mode {
            DelayMode::Fixed(ms) => ms.clamp(0.0, 2000.0),
            DelayMode::Adaptive => DEFAULT_DELAY_MS,
        };
        Track {
            samples: VecDeque::with_capacity(SAMPLES),
            skew: 0.0,
            heard_ms: f64::MIN,
            delay_ms,
            mode,
            recent: VecDeque::with_capacity(64),
            lateness: VecDeque::with_capacity(LATENESS_SAMPLES),
            adapted_ms: f64::MIN,
            stall_ignored_count: 0,
        }
    }

    pub fn stall_ignored_count(&self) -> u32 {
        self.stall_ignored_count
    }

    pub fn delay_ms(&self) -> f64 {
        self.delay_ms
    }

    pub fn heard_ms(&self) -> f64 {
        self.heard_ms
    }

    pub fn newest(&self) -> Option<&PlayerState> {
        self.samples.back()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn clear(&mut self) {
        self.samples.clear();
        self.recent.clear();
        self.lateness.clear();
        self.heard_ms = f64::MIN;
        self.adapted_ms = f64::MIN;
    }

    fn measure(&mut self, raw: f64, now_ms: f64) {
        self.recent.push_back((now_ms, raw));
        while self.recent.len() > 1 && self.recent.front().is_some_and(|(t, _)| now_ms - t > FASTEST_WINDOW_MS) {
            self.recent.pop_front();
        }
        let mut raws: Vec<f64> = self.recent.iter().map(|(_, r)| *r).collect();
        raws.sort_by(f64::total_cmp);
        let fastest = raws[((raws.len() - 1) as f64 * FAST_PERCENTILE).floor() as usize];
        if self.lateness.len() == LATENESS_SAMPLES {
            self.lateness.pop_front();
        }
        self.lateness.push_back((raw - fastest).max(0.0));
        if self.mode != DelayMode::Adaptive {
            return;
        }
        let dt_s = if self.adapted_ms == f64::MIN { 0.0 } else { ((now_ms - self.adapted_ms) / 1000.0).clamp(0.0, 1.0) };
        self.adapted_ms = now_ms;
        if self.lateness.len() >= ADAPT_AFTER {
            let target = adaptive_target(percentile(&self.lateness, 0.9));
            let delta = (target - self.delay_ms).clamp(-SLEW_DOWN_MS_PER_S * dt_s, SLEW_UP_MS_PER_S * dt_s);
            self.delay_ms = (self.delay_ms + delta).clamp(ADAPTIVE_MIN_MS, ADAPTIVE_MAX_MS);
        }
    }

    pub fn push(&mut self, state: PlayerState, now_ms: f64) {
        self.push_with_frame_dt(state, now_ms, None);
    }

    /// Pushes one sample while optionally passing the receiver's own main-loop frame
    /// duration `local_frame_dt_ms` so local disk/shader stalls (`>= LOCAL_STALL_MS`)
    /// do not pollute remote jitter delay estimation.
    pub fn push_with_frame_dt(&mut self, state: PlayerState, now_ms: f64, local_frame_dt_ms: Option<f64>) {
        let skew = now_ms - f64::from(state.time_ms);
        let prev_heard = self.heard_ms;
        let mut local_stall = false;
        match self.samples.back() {
            Some(last) if state.time_ms <= last.time_ms => {
                if last.time_ms - state.time_ms < 10_000 {
                    // Only a genuinely paused player refreshes liveness on a frozen
                    // timestamp; never feed duplicate or older samples into jitter.
                    if state.time_ms == last.time_ms && state.has(pflag::PAUSED) {
                        if let Some(back) = self.samples.back_mut() {
                            back.flags = state.flags;
                            back.vel = state.vel;
                            back.move_speed = state.move_speed;
                            back.move_sub = state.move_sub;
                            back.scenario_hash = state.scenario_hash;
                            back.weapon_hash = state.weapon_hash;
                            back.shots = state.shots;
                            back.tasks = state.tasks;
                            back.anim = state.anim;
                        }
                        self.heard_ms = now_ms;
                    }
                    return;
                }
                self.samples.clear();
                self.recent.clear();
                self.lateness.clear();
                self.adapted_ms = f64::MIN;
                self.skew = skew;
            }
            Some(last) => {
                let remote_dt = f64::from(state.time_ms.saturating_sub(last.time_ms));
                let local_gap = if prev_heard == f64::MIN { 0.0 } else { (now_ms - prev_heard).max(0.0) };
                local_stall = is_local_receiver_stall(local_gap, remote_dt, local_frame_dt_ms);
                if last.has(pflag::PAUSED) && !state.has(pflag::PAUSED) && (skew - self.skew).abs() > SKEW_STEP_RESET_MS {
                    self.recent.clear();
                    self.lateness.clear();
                    self.adapted_ms = f64::MIN;
                }
                if !local_stall {
                    self.skew = smooth_skew(self.skew, skew);
                }
            }
            None => self.skew = skew,
        }
        if local_stall {
            self.stall_ignored_count = self.stall_ignored_count.saturating_add(1);
            self.adapted_ms = now_ms;
        } else {
            self.measure(skew, now_ms);
        }
        if self.samples.len() == SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(state);
        self.heard_ms = now_ms;
    }

    pub fn at(&self, now_ms: f64) -> Option<PlayerState> {
        self.sample(now_ms).map(|(s, _)| s)
    }

    pub fn sample(&self, now_ms: f64) -> Option<(PlayerState, Shown)> {
        if now_ms - self.heard_ms > STALE_MS {
            return None;
        }
        let newest = *self.samples.back()?;
        let when = now_ms - self.skew - self.delay_ms;
        if when >= f64::from(newest.time_ms) {
            let over_ms = when - f64::from(newest.time_ms);
            let ms = over_ms.min(COAST_MS);
            let mut s = newest;
            if !s.has(pflag::PAUSED) {
                // Keep coasting continuous with bounded lead without stacking full lead + full coast.
                let lead_ms = if self.mode == DelayMode::Adaptive
                    && !s.has(pflag::DEAD)
                    && !s.has(pflag::ON_DECK)
                    && s.vel[0].hypot(s.vel[1]) >= LEAD_STOP_SPEED_MS
                {
                    let prev = self.samples.get(self.samples.len().saturating_sub(2)).unwrap_or(&newest);
                    if prev.vel[0] * newest.vel[0] + prev.vel[1] * newest.vel[1] >= 0.0 {
                        (self.delay_ms * 0.72).clamp(0.0, MAX_LEAD_MS)
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };
                let raw_total_ms = over_ms + lead_ms;
                let total_ms = raw_total_ms.min(COAST_MS);
                s.pos = step(s.pos, s.vel, (total_ms / 1000.0) as f32);
                // Once on-foot coasting hits its ceiling, position is frozen; clear stale
                // linear velocity and move_speed without mutating or inferring any flags.
                if raw_total_ms >= COAST_MS && (s.flags & NON_GROUND_COAST_FLAGS) == 0 {
                    s.vel = [0.0; 3];
                    s.move_speed = 0.0;
                }
            }
            return Some((s, Shown::Coasting(ms as u32)));
        }
        let after = self.samples.iter().position(|s| f64::from(s.time_ms) > when).unwrap_or(self.samples.len() - 1);
        if after == 0 {
            return Some((self.samples[0], Shown::Oldest));
        }
        let (a, b) = (self.samples[after - 1], self.samples[after]);
        if distance(a.pos, b.pos) > SNAP_M {
            return Some((b, Shown::Snapped));
        }
        let span = f64::from(b.time_ms - a.time_ms).max(1.0);
        let t = ((when - f64::from(a.time_ms)) / span).clamp(0.0, 1.0) as f32;
        if is_boundary(&a, &b) {
            return Some((if t < 0.5 { a } else { b }, Shown::Boundary));
        }
        let mut s = if t < 0.5 { a } else { b };
        s.pos = mix3(a.pos, b.pos, t);
        s.vel = mix3(a.vel, b.vel, t);
        s.heading = mix_angle(a.heading, b.heading, t);
        s.move_speed = mix(a.move_speed, b.move_speed, t);
        if a.has(pflag::AIM) && b.has(pflag::AIM) {
            s.aim_at = mix3(a.aim_at, b.aim_at, t);
        }
        if a.has(pflag::ON_DECK) && b.has(pflag::ON_DECK) && a.vehicle_net_id == b.vehicle_net_id {
            s.deck_offset = mix3(a.deck_offset, b.deck_offset, t);
        }
        if self.mode == DelayMode::Adaptive {
            apply_bounded_lead(&a, &b, &mut s, self.delay_ms);
        }
        Some((s, Shown::Between))
    }
}

/// Longest dead-reckoning past the newest vehicle state (ms).
pub const VEHICLE_COAST_MS: f64 = 180.0;
/// Alias for the maximum vehicle extrapolation window past the newest packet (ms).
pub const MAX_EXTRAPOLATE_MS: f64 = VEHICLE_COAST_MS;
/// Default adaptive playback delay for shared vehicles (ms).
pub const VEHICLE_DELAY_MS: f64 = 36.0;
/// Low-latency floor for adaptive shared vehicle interpolation (ms).
pub const VEHICLE_ADAPTIVE_MIN_MS: f64 = 28.0;
/// Upper ceiling for adaptive shared vehicle interpolation (ms).
pub const VEHICLE_ADAPTIVE_MAX_MS: f64 = 180.0;
/// Maximum bounded arc/velocity lead applied on adaptive vehicle streams (ms).
pub const VEHICLE_MAX_LEAD_MS: f64 = 45.0;
/// Minimum planar speed (m/s) before applying bounded lead on adaptive vehicle streams.
pub const VEHICLE_LEAD_MIN_SPEED_MS: f32 = 0.8;
/// Samples kept per shared vehicle.
pub const VEHICLE_SAMPLES: usize = 24;
/// Gentle exponential angular-rate damping (1/s) during short vehicle extrapolation.
pub const EXTRAPOLATE_YAW_DAMP_RATE: f32 = 1.2;
/// Safety ceiling on angular yaw rate (rad/s) used during vehicle extrapolation.
pub const MAX_EXTRAPOLATE_YAW_RAD_S: f32 = 6.0;

/// Evaluates cubic Hermite position and velocity between `(a, b)` when their
/// timestamps and endpoint velocities form a coherent driving trajectory,
/// falling back to linear blending on discontinuities or stationary states.
pub fn hermite_vehicle_kinematics(a: &VehicleState, b: &VehicleState, span_ms: u32, t: f32) -> ([f32; 3], [f32; 3]) {
    let linear = (mix3(a.pos, b.pos, t), mix3(a.vel, b.vel, t));
    if !(8..=400).contains(&span_ms)
        || a.pos.iter().chain(&b.pos).chain(&a.vel).chain(&b.vel).any(|c| !c.is_finite())
    {
        return linear;
    }
    let span_s = span_ms as f32 / 1000.0;
    let chord = distance(a.pos, b.pos);
    let speed_a = (a.vel[0] * a.vel[0] + a.vel[1] * a.vel[1] + a.vel[2] * a.vel[2]).sqrt();
    let speed_b = (b.vel[0] * b.vel[0] + b.vel[1] * b.vel[1] + b.vel[2] * b.vel[2]).sqrt();
    let avg_speed = 0.5 * (speed_a + speed_b);
    let expected = avg_speed * span_s;
    let dot_v = a.vel[0] * b.vel[0] + a.vel[1] * b.vel[1] + a.vel[2] * b.vel[2];
    let coherent = chord >= 0.02
        && expected >= 0.02
        && chord >= expected * 0.35
        && chord <= expected * 2.2 + 0.5
        && dot_v >= -0.25 * speed_a * speed_b;
    if !coherent {
        return linear;
    }

    let chord_xy = (b.pos[0] - a.pos[0]).hypot(b.pos[1] - a.pos[1]);
    let dz_abs = (b.pos[2] - a.pos[2]).abs();
    let max_xy = (1.6 * chord_xy).max(1.6 * chord * 0.25);
    let max_z = 1.6 * dz_abs;
    let clamp_xy = |vx: f32, vy: f32| {
        let (mx, my) = (vx * span_s, vy * span_s);
        let len = mx.hypot(my);
        if len > max_xy && len > 1e-6 {
            let s = max_xy / len;
            (mx * s, my * s)
        } else {
            (mx, my)
        }
    };
    let (m0x, m0y) = clamp_xy(a.vel[0], a.vel[1]);
    let (m1x, m1y) = clamp_xy(b.vel[0], b.vel[1]);
    let m0 = [m0x, m0y, (a.vel[2] * span_s).clamp(-max_z, max_z)];
    let m1 = [m1x, m1y, (b.vel[2] * span_s).clamp(-max_z, max_z)];

    let t2 = t * t;
    let t3 = t2 * t;
    let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
    let h10 = t3 - 2.0 * t2 + t;
    let h01 = -2.0 * t3 + 3.0 * t2;
    let h11 = t3 - t2;

    let dh00 = 6.0 * t2 - 6.0 * t;
    let dh10 = 3.0 * t2 - 4.0 * t + 1.0;
    let dh01 = -6.0 * t2 + 6.0 * t;
    let dh11 = 3.0 * t2 - 2.0 * t;
    let inv_span = 1.0 / span_s;

    let mut pos = [0.0f32; 3];
    let mut vel = [0.0f32; 3];
    for i in 0..3 {
        pos[i] = h00 * a.pos[i] + h10 * m0[i] + h01 * b.pos[i] + h11 * m1[i];
        vel[i] = (dh00 * a.pos[i] + dh10 * m0[i] + dh01 * b.pos[i] + dh11 * m1[i]) * inv_span;
    }
    // When vertical displacement is negligible compared to reported transient Z bounce
    // (e.g. tire bump or wave bobbing on level ground/water), avoid derivative sign-flip.
    let expected_dz = 0.5 * (a.vel[2].abs() + b.vel[2].abs()) * span_s;
    if dz_abs < expected_dz * 0.35 {
        vel[2] = mix(a.vel[2], b.vel[2], t);
    }
    (pos, vel)
}

/// Extrapolates a vehicle forward by `dt` seconds along a damped circular arc
/// using its angular `yaw_rate` (`yaw_rate_mrad / 1000.0` rad/s, counter-clockwise),
/// rotating horizontal velocity and advancing heading smoothly instead of
/// coasting on a straight tangent.
pub fn extrapolate_vehicle_arc(s: &mut VehicleState, dt: f32) {
    if !dt.is_finite() || dt <= 0.0 {
        return;
    }
    let raw_rate = f32::from(s.yaw_rate_mrad) / 1000.0;
    let yaw_rate = if raw_rate.is_finite() {
        raw_rate.clamp(-MAX_EXTRAPOLATE_YAW_RAD_S, MAX_EXTRAPOLATE_YAW_RAD_S)
    } else {
        0.0
    };
    let k = EXTRAPOLATE_YAW_DAMP_RATE;
    let decay = (-k * dt).exp();
    let eff_dt = if k * dt > 1e-4 { (1.0 - decay) / k } else { dt * (1.0 - 0.5 * k * dt) };
    let vz_decay = (-1.5 * dt).exp();
    if yaw_rate.abs() > 1e-3 {
        let theta = yaw_rate * eff_dt;
        let half = 0.5 * theta;
        let sinc = if half.abs() > 1e-4 { half.sin() / half } else { 1.0 - half * half / 6.0 };
        let (sh, ch) = half.sin_cos();
        let rx = s.vel[0] * ch - s.vel[1] * sh;
        let ry = s.vel[0] * sh + s.vel[1] * ch;
        s.pos[0] += rx * dt * sinc;
        s.pos[1] += ry * dt * sinc;
        s.pos[2] += s.vel[2] * 0.5 * (1.0 + vz_decay) * dt;
        s.vel[2] *= vz_decay;
        let (st, ct) = theta.sin_cos();
        let nvx = s.vel[0] * ct - s.vel[1] * st;
        let nvy = s.vel[0] * st + s.vel[1] * ct;
        s.vel[0] = nvx;
        s.vel[1] = nvy;
        s.rot[2] = (s.rot[2] + theta).rem_euclid(std::f32::consts::TAU);
        s.yaw_rate_mrad = (f32::from(s.yaw_rate_mrad) * decay).round().clamp(-32_000.0, 32_000.0) as i16;
    } else {
        s.pos[0] += s.vel[0] * dt;
        s.pos[1] += s.vel[1] * dt;
        s.pos[2] += s.vel[2] * 0.5 * (1.0 + vz_decay) * dt;
        s.vel[2] *= vz_decay;
    }
}

pub fn vehicle_adaptive_target(p90_lateness_ms: f64) -> f64 {
    let p90 = p90_lateness_ms.max(0.0);
    (p90 * (1.0 + TAIL_FACTOR) + SEND_INTERVAL_MS * 0.9 + 6.0).clamp(VEHICLE_ADAPTIVE_MIN_MS, VEHICLE_ADAPTIVE_MAX_MS)
}

/// Applies a gentle bounded forward arc lead (`<= VEHICLE_MAX_LEAD_MS`) on
/// adaptive shared vehicle streams to trim residual buffer lag without overshoot
/// when braking, reversing, or parked.
pub fn apply_vehicle_bounded_lead(a: &VehicleState, b: &VehicleState, s: &mut VehicleState, delay_ms: f64) {
    let speed = s.vel[0].hypot(s.vel[1]);
    let end_speed = b.vel[0].hypot(b.vel[1]);
    if !speed.is_finite() || !end_speed.is_finite() || speed < VEHICLE_LEAD_MIN_SPEED_MS || end_speed < VEHICLE_LEAD_MIN_SPEED_MS {
        return;
    }
    // Cancel lead on direction reversal or sharp impact deceleration.
    if a.vel[0] * b.vel[0] + a.vel[1] * b.vel[1] <= 0.0 || end_speed < speed * 0.55 {
        return;
    }
    let lead_s = ((delay_ms * 0.65).clamp(0.0, VEHICLE_MAX_LEAD_MS) / 1000.0) as f32;
    let saved_z = s.pos[2];
    let saved_vz = s.vel[2];
    extrapolate_vehicle_arc(s, lead_s);
    // Keep interpolated Z height untouched so ground suspension & hills never extrapolate upward/downward.
    s.pos[2] = saved_z;
    s.vel[2] = saved_vz;
}

/// Jitter buffer for one shared vehicle's [`VehicleState`] stream (owner ->
/// server -> here). Owner changes restart it: a new owner's clock is a new
/// time base.
#[derive(Debug, Clone)]
pub struct VehicleTrack {
    samples: VecDeque<VehicleState>,
    skew: f64,
    heard_ms: f64,
    delay_ms: f64,
    mode: DelayMode,
    recent: VecDeque<(f64, f64)>,
    lateness: VecDeque<f64>,
    adapted_ms: f64,
    stall_ignored_count: u32,
}

impl Default for VehicleTrack {
    fn default() -> VehicleTrack {
        VehicleTrack::adaptive()
    }
}

impl VehicleTrack {
    pub fn new(delay_ms: f64) -> VehicleTrack {
        VehicleTrack::with_mode(DelayMode::Fixed(delay_ms))
    }

    pub fn adaptive() -> VehicleTrack {
        VehicleTrack::with_mode(DelayMode::Adaptive)
    }

    pub fn with_mode(mode: DelayMode) -> VehicleTrack {
        let delay_ms = match mode {
            DelayMode::Fixed(ms) => ms.clamp(0.0, 2000.0),
            DelayMode::Adaptive => VEHICLE_DELAY_MS,
        };
        VehicleTrack {
            samples: VecDeque::with_capacity(VEHICLE_SAMPLES),
            skew: 0.0,
            heard_ms: f64::MIN,
            delay_ms,
            mode,
            recent: VecDeque::with_capacity(64),
            lateness: VecDeque::with_capacity(LATENESS_SAMPLES),
            adapted_ms: f64::MIN,
            stall_ignored_count: 0,
        }
    }

    pub fn stall_ignored_count(&self) -> u32 {
        self.stall_ignored_count
    }

    pub fn delay_ms(&self) -> f64 {
        self.delay_ms
    }

    pub fn heard_ms(&self) -> f64 {
        self.heard_ms
    }

    pub fn newest(&self) -> Option<&VehicleState> {
        self.samples.back()
    }

    pub fn clear(&mut self) {
        self.samples.clear();
        self.recent.clear();
        self.lateness.clear();
        self.heard_ms = f64::MIN;
        self.adapted_ms = f64::MIN;
    }

    fn measure(&mut self, raw: f64, now_ms: f64) {
        self.recent.push_back((now_ms, raw));
        while self.recent.len() > 1 && self.recent.front().is_some_and(|(t, _)| now_ms - t > FASTEST_WINDOW_MS) {
            self.recent.pop_front();
        }
        let mut raws: Vec<f64> = self.recent.iter().map(|(_, r)| *r).collect();
        raws.sort_by(f64::total_cmp);
        let fastest = raws[((raws.len() - 1) as f64 * FAST_PERCENTILE).floor() as usize];
        if self.lateness.len() == LATENESS_SAMPLES {
            self.lateness.pop_front();
        }
        self.lateness.push_back((raw - fastest).max(0.0));
        if self.mode != DelayMode::Adaptive {
            return;
        }
        let dt_s = if self.adapted_ms == f64::MIN { 0.0 } else { ((now_ms - self.adapted_ms) / 1000.0).clamp(0.0, 1.0) };
        self.adapted_ms = now_ms;
        if self.lateness.len() >= ADAPT_AFTER {
            let target = vehicle_adaptive_target(percentile(&self.lateness, 0.9));
            let delta = (target - self.delay_ms).clamp(-SLEW_DOWN_MS_PER_S * dt_s, SLEW_UP_MS_PER_S * dt_s);
            self.delay_ms = (self.delay_ms + delta).clamp(VEHICLE_ADAPTIVE_MIN_MS, VEHICLE_ADAPTIVE_MAX_MS);
        }
    }

    pub fn push(&mut self, state: VehicleState, now_ms: f64) {
        self.push_with_frame_dt(state, now_ms, None);
    }

    /// Pushes one vehicle sample while optionally passing the receiver's own main-loop
    /// frame duration `local_frame_dt_ms` so local hitches never inflate remote delay.
    pub fn push_with_frame_dt(&mut self, state: VehicleState, now_ms: f64, local_frame_dt_ms: Option<f64>) {
        let skew = now_ms - f64::from(state.time_ms);
        let prev_heard = self.heard_ms;
        let mut local_stall = false;
        match self.samples.back() {
            Some(last) if last.owner_id != state.owner_id => {
                self.samples.clear();
                self.recent.clear();
                self.lateness.clear();
                self.adapted_ms = f64::MIN;
                self.skew = skew;
            }
            Some(last) if state.time_ms <= last.time_ms => {
                if last.time_ms - state.time_ms < 10_000 {
                    // Late or duplicate: refresh liveness (and flags on frozen timer)
                    // without feeding stale timestamps into jitter estimation.
                    if state.time_ms == last.time_ms
                        && let Some(back) = self.samples.back_mut()
                    {
                        back.flags = state.flags;
                    }
                    self.heard_ms = now_ms;
                    return;
                }
                // The owner's clock restarted.
                self.samples.clear();
                self.recent.clear();
                self.lateness.clear();
                self.adapted_ms = f64::MIN;
                self.skew = skew;
            }
            Some(last) => {
                let remote_dt = f64::from(state.time_ms.saturating_sub(last.time_ms));
                let local_gap = if prev_heard == f64::MIN { 0.0 } else { (now_ms - prev_heard).max(0.0) };
                local_stall = is_local_receiver_stall(local_gap, remote_dt, local_frame_dt_ms);
                if !local_stall {
                    self.skew = smooth_skew(self.skew, skew);
                }
            }
            None => self.skew = skew,
        }
        if local_stall {
            self.stall_ignored_count = self.stall_ignored_count.saturating_add(1);
            self.adapted_ms = now_ms;
        } else {
            self.measure(skew, now_ms);
        }
        if self.samples.len() == VEHICLE_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(state);
        self.heard_ms = now_ms;
    }

    /// The vehicle as it should be shown at `now_ms` (`None` once stale).
    pub fn sample(&self, now_ms: f64) -> Option<(VehicleState, Shown)> {
        if now_ms - self.heard_ms > STALE_MS {
            return None;
        }
        let newest = *self.samples.back()?;
        let when = now_ms - self.skew - self.delay_ms;
        if when >= f64::from(newest.time_ms) {
            let ms = (when - f64::from(newest.time_ms)).min(MAX_EXTRAPOLATE_MS);
            let mut s = newest;
            let lead_ms = if self.mode == DelayMode::Adaptive {
                let prev = self.samples.get(self.samples.len().saturating_sub(2)).unwrap_or(&newest);
                let speed = s.vel[0].hypot(s.vel[1]);
                let prev_speed = prev.vel[0].hypot(prev.vel[1]);
                if speed.is_finite()
                    && prev_speed.is_finite()
                    && speed >= VEHICLE_LEAD_MIN_SPEED_MS
                    && prev.vel[0] * newest.vel[0] + prev.vel[1] * newest.vel[1] > 0.0
                    && speed >= prev_speed * 0.55
                {
                    (self.delay_ms * 0.65).clamp(0.0, VEHICLE_MAX_LEAD_MS)
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let total_ms = (ms + lead_ms).min(MAX_EXTRAPOLATE_MS);
            extrapolate_vehicle_arc(&mut s, (total_ms / 1000.0) as f32);
            return Some((s, Shown::Coasting(ms as u32)));
        }
        let after = self.samples.iter().position(|s| f64::from(s.time_ms) > when).unwrap_or(self.samples.len() - 1);
        if after == 0 {
            return Some((self.samples[0], Shown::Oldest));
        }
        let (a, b) = (self.samples[after - 1], self.samples[after]);
        if distance(a.pos, b.pos) > SNAP_M * 2.0 {
            return Some((b, Shown::Snapped));
        }
        let span_ms = b.time_ms.saturating_sub(a.time_ms);
        let span = f64::from(span_ms).max(1.0);
        let t = ((when - f64::from(a.time_ms)) / span).clamp(0.0, 1.0) as f32;
        let mut s = if t < 0.5 { a } else { b };
        let (pos, vel) = hermite_vehicle_kinematics(&a, &b, span_ms, t);
        s.pos = pos;
        s.vel = vel;
        let (yaw_h, _yaw_rate) = hermite_angle_yaw(
            a.rot[2],
            f32::from(a.yaw_rate_mrad) / 1000.0,
            b.rot[2],
            f32::from(b.yaw_rate_mrad) / 1000.0,
            span_ms,
            t,
        );
        s.rot = [mix_signed_angle(a.rot[0], b.rot[0], t), mix_signed_angle(a.rot[1], b.rot[1], t), yaw_h];
        s.steer_i8 = mix(f32::from(a.steer_i8), f32::from(b.steer_i8), t).round().clamp(-127.0, 127.0) as i8;
        s.yaw_rate_mrad = mix(f32::from(a.yaw_rate_mrad), f32::from(b.yaw_rate_mrad), t).round().clamp(-32_000.0, 32_000.0) as i16;
        if self.mode == DelayMode::Adaptive {
            apply_vehicle_bounded_lead(&a, &b, &mut s, self.delay_ms);
        }
        Some((s, Shown::Between))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vstate(owner: u8, t: u32, x: f32, vx: f32, heading: f32) -> VehicleState {
        VehicleState { net_id: 1, owner_id: owner, time_ms: t, pos: [x, 0.0, 0.0], vel: [vx, 0.0, 0.0], rot: [0.0, 0.0, heading], ..VehicleState::default() }
    }

    #[test]
    fn vehicle_track_interpolates_wraps_heading_and_restarts_on_owner_change() {
        let mut tr = VehicleTrack::new(100.0);
        tr.push(vstate(1, 1000, 0.0, 20.0, 6.2), 1050.0);
        tr.push(vstate(1, 1100, 2.0, 20.0, 0.1), 1150.0);
        let (s, how) = tr.sample(1200.0).unwrap();
        assert_eq!(how, Shown::Between);
        assert!((s.pos[0] - 1.0).abs() < 1e-3);
        // 6.2 -> 0.1 rad crosses north the short way, never sweeping the long way round.
        let h = s.rot[2];
        assert!(!(0.2..6.1).contains(&h), "heading {h}");
        // Coasting extrapolates along the owner's velocity, at most VEHICLE_COAST_MS.
        let (s, how) = tr.sample(1400.0).unwrap();
        assert!(matches!(how, Shown::Coasting(_)));
        assert!(s.pos[0] > 2.0 && s.pos[0] <= 2.0 + 20.0 * (VEHICLE_COAST_MS as f32 / 1000.0) + 1e-3);
        // A new owner restarts the time base (no mixing two clocks).
        tr.push(vstate(2, 50, 3.0, 0.0, 0.0), 1450.0);
        let (s, _) = tr.sample(1500.0).unwrap();
        assert_eq!(s.owner_id, 2);
        assert_eq!(s.pos[0], 3.0);
        // Silence makes it stale.
        assert!(tr.sample(1450.0 + STALE_MS + 1.0).is_none());
    }

    #[test]
    fn signed_angles_mix_around_zero() {
        let m = mix_signed_angle(-0.1, 0.1, 0.5);
        assert!(m.abs() < 1e-6);
        let m = mix_signed_angle(3.1, -3.1, 0.5);
        assert!(m.abs() > 3.0, "{m}");
    }

    fn state(t: u32, x: f32, vx: f32) -> PlayerState {
        PlayerState { time_ms: t, pos: [x, 0.0, 0.0], vel: [vx, 0.0, 0.0], ..PlayerState::default() }
    }

    #[test]
    fn interpolates_between_samples_coasts_and_snaps_on_teleport() {
        let mut tr = Track::new(100.0);
        tr.push(state(1000, 0.0, 10.0), 1050.0);
        tr.push(state(1100, 1.0, 10.0), 1150.0);
        let (s, how) = tr.sample(1200.0).unwrap();
        assert_eq!(how, Shown::Between);
        assert!((s.pos[0] - 0.5).abs() < 1e-4);

        let (s, how) = tr.sample(1300.0).unwrap();
        assert!(matches!(how, Shown::Coasting(_)));
        assert!(s.pos[0] > 1.0);

        // Teleport > 25 m snaps cleanly.
        tr.push(state(1200, 100.0, 0.0), 1250.0);
        let (s, how) = tr.sample(1300.0).unwrap();
        assert_eq!(how, Shown::Snapped);
        assert_eq!(s.pos[0], 100.0);
    }

    #[test]
    fn paused_player_refreshes_liveness_without_drifting() {
        let mut tr = Track::new(100.0);
        let paused = PlayerState { time_ms: 500, pos: [10.0, 2.0, 1.0], vel: [5.0, 0.0, 0.0], flags: pflag::PAUSED, ..PlayerState::default() };
        tr.push(paused, 1000.0);
        tr.push(paused, 3000.0);
        let (s, _) = tr.sample(3500.0).unwrap();
        assert!(s.has(pflag::PAUSED));
        assert_eq!(s.pos, [10.0, 2.0, 1.0], "paused player does not coast away");
    }

    #[test]
    fn low_latency_adaptive_track_and_vehicle_track_settle_near_floor_with_bounded_lead() {
        let mut tr = Track::adaptive();
        let mut vtr = VehicleTrack::adaptive();
        // Feed 60 clean 30 Hz packets (2 seconds, zero jitter).
        for i in 0..60u32 {
            let t = i * 33;
            let x = i as f32 * 0.15;
            tr.push(state(t, x, 4.5), f64::from(t) + 20.0);
            vtr.push(vstate(1, t, x * 2.0, 9.0, 0.0), f64::from(t) + 20.0);
        }
        assert!(tr.delay_ms() >= ADAPTIVE_MIN_MS && tr.delay_ms() <= 55.0, "on-foot delay {}", tr.delay_ms());
        assert!(vtr.delay_ms() >= VEHICLE_ADAPTIVE_MIN_MS && vtr.delay_ms() <= 65.0, "vehicle delay {}", vtr.delay_ms());

        // Bounded velocity lead advances moving player smoothly (<= MAX_LEAD_MS) and zeroes on stop.
        let a = state(1000, 0.0, 5.0);
        let b_move = state(1100, 0.5, 5.0);
        let mut s_move = state(1050, 0.25, 5.0);
        apply_bounded_lead(&a, &b_move, &mut s_move, 200.0);
        assert!(s_move.pos[0] > 0.25 && s_move.pos[0] <= 0.25 + 5.0 * (MAX_LEAD_MS as f32 / 1000.0) + 1e-4);

        let b_stop = state(1100, 0.5, 0.0);
        let mut s_stop = state(1050, 0.25, 2.5);
        apply_bounded_lead(&a, &b_stop, &mut s_stop, 100.0);
        assert_eq!(s_stop.pos[0], 0.25, "lead cancels cleanly when stopping");
    }

    #[test]
    fn centripetal_arc_extrapolation_curves_smoothly_and_interpolates_steer_and_yaw_rate() {
        // Car driving north (+Y) at 10 m/s turning left (CCW) at omega = +1.0 rad/s (R = 10 m).
        let mut tr = VehicleTrack::new(50.0);
        let mut s0 = vstate(1, 1000, 0.0, 0.0, 0.0);
        s0.vel = [0.0, 10.0, 0.0];
        s0.steer_i8 = 40;
        s0.yaw_rate_mrad = 800;
        let mut s1 = vstate(1, 1100, -0.5, 0.0, 0.1);
        s1.pos = [-0.5, 1.0, 0.0];
        s1.vel = [-1.0, 9.95, 0.0];
        s1.steer_i8 = 100;
        s1.yaw_rate_mrad = 1000;
        tr.push(s0, 1050.0);
        tr.push(s1, 1150.0);

        // Midpoint interpolation blends steer_i8 and yaw_rate_mrad.
        let (mid, how) = tr.sample(1150.0).unwrap();
        assert_eq!(how, Shown::Between);
        assert!((mid.steer_i8 - 70).abs() <= 1, "interpolated steer_i8: {}", mid.steer_i8);
        assert!((mid.yaw_rate_mrad - 900).abs() <= 2, "interpolated yaw_rate_mrad: {}", mid.yaw_rate_mrad);

        // Coasting 150 ms ahead curves inward (-X) and advances yaw by omega * dt.
        let (coast, how) = tr.sample(1350.0).unwrap();
        assert!(matches!(how, Shown::Coasting(_)));
        assert!(coast.rot[2] > s1.rot[2] + 0.1, "heading turns along arc: {}", coast.rot[2]);
        assert!(coast.pos[0] < s1.pos[0] - 0.2, "position bends inward on circular arc: {:?}", coast.pos);
        // Pure linear extrapolation would leave velocity unchanged; arc rotates velocity too.
        assert!(coast.vel[0] < s1.vel[0] - 1.0, "velocity rotates with heading: {:?}", coast.vel);
    }

    #[test]
    fn cubic_hermite_corner_spline_hugs_circular_arc_and_falls_back_on_wall_impact() {
        // Vehicle rounding a circular corner of radius R = 20 m at V = 30 m/s (omega = 1.5 rad/s)
        // across a 200 ms jitter gap (angle from -0.15 rad to +0.15 rad around +X apex).
        let r = 20.0f32;
        let v = 30.0f32;
        let alpha = 0.15f32;
        let (sa, ca) = alpha.sin_cos();
        let a = VehicleState {
            net_id: 7,
            owner_id: 1,
            time_ms: 1000,
            pos: [r * ca, -r * sa, 0.0],
            vel: [v * sa, v * ca, 0.0],
            rot: [0.0, 0.0, alpha],
            yaw_rate_mrad: 1500,
            ..VehicleState::default()
        };
        let b = VehicleState {
            net_id: 7,
            owner_id: 1,
            time_ms: 1200,
            pos: [r * ca, r * sa, 0.0],
            vel: [-v * sa, v * ca, 0.0],
            rot: [0.0, 0.0, std::f32::consts::TAU - alpha],
            yaw_rate_mrad: 1500,
            ..VehicleState::default()
        };

        let mut tr = VehicleTrack::new(100.0);
        tr.push(a, 1050.0);
        tr.push(b, 1250.0);

        // Sample exactly at midpoint (when = 1100 ms -> now_ms = 1250 ms).
        let (mid, how) = tr.sample(1250.0).unwrap();
        assert_eq!(how, Shown::Between);
        // Linear chord would cut inside to x = R * cos(0.15) = 19.775 m (22.5 cm error).
        // Cubic Hermite hugs the true circle apex x = 20.0 m within < 2 mm!
        let chord_x = r * ca;
        assert!(mid.pos[0] > chord_x + 0.20, "Hermite curves outward past chord ({chord_x}): {:?}", mid.pos);
        assert!((mid.pos[0] - r).abs() < 0.005, "Hermite matches true circle radius {r}: {:?}", mid.pos);
        let mid_speed = mid.vel[0].hypot(mid.vel[1]);
        assert!((mid_speed - v).abs() < 0.05, "Hermite preserves cornering speed {v}: {mid_speed}");

        // Incoherent wall impact (30 m/s slamming into a wall with near-zero displacement)
        // safely falls back to linear interpolation without overshooting past the wall.
        let wall_a = VehicleState { time_ms: 2000, pos: [10.0, 0.0, 0.0], vel: [35.0, 0.0, 0.0], ..a };
        let wall_b = VehicleState { time_ms: 2200, pos: [10.01, 0.0, 0.0], vel: [0.0, 0.0, 0.0], ..b };
        let (wpos, _) = hermite_vehicle_kinematics(&wall_a, &wall_b, 200, 0.5);
        assert!(wpos[0] >= 10.0 && wpos[0] <= 10.01, "no overshoot past wall impact: {wpos:?}");
    }

    #[test]
    fn damped_curvilinear_extrapolation_tracks_high_speed_corner_without_tangent_runaway() {
        // Car at (R, 0) moving +Y at V = 25 m/s in a tight R = 25 m left turn (omega = 1.0 rad/s).
        let r = 25.0f32;
        let v = 25.0f32;
        let omega = 1.0f32;
        let dt = 0.16f32;
        let mut arc = VehicleState {
            net_id: 3,
            owner_id: 1,
            time_ms: 5000,
            pos: [r, 0.0, 1.0],
            vel: [0.0, v, 0.0],
            rot: [0.0, 0.0, 0.0],
            yaw_rate_mrad: (omega * 1000.0) as i16,
            ..VehicleState::default()
        };
        let mut tangent = arc;
        tangent.yaw_rate_mrad = 0;

        extrapolate_vehicle_arc(&mut arc, dt);
        extrapolate_vehicle_arc(&mut tangent, dt);

        // True circular position after dt = 0.16 s: (R * cos(theta), R * sin(theta)).
        let true_theta = omega * dt;
        let true_pos = [r * true_theta.cos(), r * true_theta.sin(), 1.0];
        let arc_err = distance(arc.pos, true_pos);
        let tangent_err = distance(tangent.pos, true_pos);
        assert!(arc_err < 0.06, "curvilinear extrapolation stays within 6 cm of circle: {arc_err}");
        assert!(tangent_err > 0.30, "straight tangent diverges >5x more: {tangent_err}");
        // Horizontal speed magnitude is preserved while velocity direction rotates left (-X)
        // and yaw_rate gently damps.
        assert!((arc.vel[0].hypot(arc.vel[1]) - v).abs() < 1e-3);
        assert!(arc.vel[0] < -3.0, "velocity rotated into turn: {:?}", arc.vel);
        assert!(arc.yaw_rate_mrad > 0 && arc.yaw_rate_mrad < 1000, "gentle yaw damping: {}", arc.yaw_rate_mrad);
    }

    #[test]
    fn hermite_vertical_tangent_guard_prevents_level_road_or_wave_z_wiggle() {
        // Moving forward on level ground/water (dz = 0) while transient suspension/wave
        // bounce reports upward velocity at both samples: Z must stay flat without S-wiggle
        // or midpoint velocity sign-flip.
        let a = VehicleState {
            net_id: 9,
            owner_id: 1,
            time_ms: 1000,
            pos: [0.0, 0.0, 5.0],
            vel: [0.0, 20.0, 1.8],
            ..VehicleState::default()
        };
        let b = VehicleState {
            net_id: 9,
            owner_id: 1,
            time_ms: 1100,
            pos: [0.0, 2.0, 5.0],
            vel: [0.0, 20.0, 1.8],
            ..VehicleState::default()
        };
        for &t in &[0.25f32, 0.50, 0.75] {
            let (p, v) = hermite_vehicle_kinematics(&a, &b, 100, t);
            assert!((p[2] - 5.0).abs() < 1e-5, "level Z never wiggles at t={t}: {p:?}");
            assert!(v[2] > 0.0, "Z velocity never sign-flips at t={t}: {v:?}");
        }
    }

    #[test]
    fn adaptive_vehicle_bounded_lead_advances_xy_and_preserves_z() {
        let a = VehicleState {
            net_id: 1,
            owner_id: 2,
            time_ms: 1000,
            pos: [0.0, 0.0, 7.5],
            vel: [0.0, 20.0, 0.4],
            ..VehicleState::default()
        };
        let b = VehicleState {
            net_id: 1,
            owner_id: 2,
            time_ms: 1033,
            pos: [0.0, 0.66, 7.52],
            vel: [0.0, 20.0, 0.4],
            ..VehicleState::default()
        };
        let mut s = a;
        apply_vehicle_bounded_lead(&a, &b, &mut s, 60.0);
        // 60 ms * 0.65 = 39 ms -> +0.78 m along +Y, Z untouched.
        assert!((s.pos[1] - 0.78).abs() < 0.05, "expected ~0.78 m lead, got {:?}", s.pos);
        assert!((s.pos[2] - 7.5).abs() < 1e-6, "Z height preserved: {:?}", s.pos);

        // Parked / sharp braking disables vehicle lead.
        let parked_ref = VehicleState { vel: [0.0, 0.5, 0.0], ..a };
        let mut parked = parked_ref;
        apply_vehicle_bounded_lead(&parked_ref, &parked_ref, &mut parked, 60.0);
        assert!((parked.pos[1]).abs() < 1e-6);

        // Strict C0 continuity across Between -> Coasting boundary (zero backwards jump).
        let mut vt = VehicleTrack::adaptive();
        vt.push(a, 1000.0);
        vt.push(b, 1033.0);
        let boundary_now = 1033.0 + vt.delay_ms();
        let (before, how_before) = vt.sample(boundary_now - 1.0).unwrap();
        let (after, how_after) = vt.sample(boundary_now + 1.0).unwrap();
        assert_eq!(how_before, Shown::Between);
        assert!(matches!(how_after, Shown::Coasting(_)));
        let step_y = after.pos[1] - before.pos[1];
        assert!(step_y > 0.0 && step_y < 0.12, "smooth forward step across Between->Coasting: {step_y}");
    }

    #[test]
    fn smooth_skew_resists_udp_bunching_and_caps_total_coast() {
        // Single bunched fast packet (-30 ms) never snaps skew down instantaneously.
        let s = smooth_skew(100.0, 70.0);
        assert!((100.0 - SKEW_MAX_DOWN_MS - 1e-6..100.0).contains(&s), "bounded pull-down: {s}");
        // Slow baseline drift (+20 ms) advances gently per packet.
        let up = smooth_skew(100.0, 120.0);
        assert!((up - (100.0 + SKEW_MAX_UP_MS)).abs() < 1e-6, "gentle upward drift: {up}");
        // Major stall / reconnect step (> 250 ms) resets immediately.
        assert_eq!(smooth_skew(100.0, 500.0), 500.0);

        // Adaptive coasting never stacks full lead on top of full COAST_MS.
        let mut tr = Track::adaptive();
        tr.push(state(1000, 0.0, 10.0), 1050.0);
        tr.push(state(1033, 0.33, 10.0), 1083.0);
        let (far_coast, how) = tr.sample(2000.0).unwrap();
        assert!(matches!(how, Shown::Coasting(_)));
        let max_x = 0.33 + 10.0 * (COAST_MS as f32 / 1000.0) + 1e-3;
        assert!(far_coast.pos[0] <= max_x, "capped coast+lead: {} <= {max_x}", far_coast.pos[0]);
        assert_eq!(far_coast.vel, [0.0; 3], "exhausted on-foot coast clears stale velocity");
        assert_eq!(far_coast.move_speed, 0.0, "exhausted on-foot coast clears stale move_speed");
    }

    #[test]
    fn duplicate_and_old_timestamps_do_not_inflate_jitter_or_keep_unpaused_alive() {
        let mut tr = Track::adaptive();
        for i in 0..40u32 {
            let t = 1_000 + i * 20;
            let mut s = state(t, i as f32 * 0.08, 4.0);
            s.move_speed = 4.0;
            tr.push(s, f64::from(t) + 20.0);
        }
        let settled = tr.delay_ms();
        let newest = *tr.newest().unwrap();
        let last_recv = tr.heard_ms();
        // Old packet and unpaused duplicate packet must neither bump heard_ms nor inflate delay_ms.
        tr.push(PlayerState { time_ms: newest.time_ms - 40, ..newest }, last_recv + 45.0);
        tr.push(newest, last_recv + 2_000.0);
        assert_eq!(tr.heard_ms(), last_recv);
        assert!((tr.delay_ms() - settled).abs() < 1e-6);
        assert!(tr.sample(last_recv + STALE_MS + 1.0).is_none());

        // Genuinely paused duplicate refreshes liveness without inflating delay_ms.
        let paused = PlayerState { flags: pflag::PAUSED, vel: [0.0; 3], move_speed: 0.0, ..newest };
        tr.push(paused, last_recv + 2_500.0);
        assert_eq!(tr.heard_ms(), last_recv + 2_500.0);
        assert!((tr.delay_ms() - settled).abs() < 1e-6);
        let (s, _) = tr.sample(last_recv + 5_000.0).unwrap();
        assert!(s.has(pflag::PAUSED));
        assert_eq!(s.pos, newest.pos);
    }

    #[test]
    fn hermite_angular_yaw_cuts_turning_error_by_over_15_pct_without_overshoot() {
        // Accelerating turn entry across a 200 ms WAN gap: theta(t) = 0.5 * alpha * t^2,
        // omega(t) = alpha * t with alpha = 10.0 rad/s^2 (0.0 -> 2.0 rad/s, total turn 0.20 rad).
        let span_s = 0.20f32;
        let alpha = 10.0f32;
        let a_rad = 6.20f32; // crosses 2*pi wrap cleanly!
        let b_rad = (a_rad + 0.5 * alpha * span_s * span_s).rem_euclid(std::f32::consts::TAU);
        let rate_a = 0.0f32;
        let rate_b = alpha * span_s;

        let mut linear_err_sum = 0.0f32;
        let mut hermite_err_sum = 0.0f32;
        for &t in &[0.25f32, 0.50, 0.75] {
            let tau = t * span_s;
            let truth = (a_rad + 0.5 * alpha * tau * tau).rem_euclid(std::f32::consts::TAU);
            let lin = mix_angle(a_rad, b_rad, t);
            let (her, rate) = hermite_angle_yaw(a_rad, rate_a, b_rad, rate_b, 200, t);
            linear_err_sum += shortest_turn(truth, lin).abs();
            hermite_err_sum += shortest_turn(truth, her).abs();
            // Monotonic progress along the turn and coherent angular derivative.
            let prog = shortest_turn(a_rad, her);
            assert!((-1e-4..=0.20 + 1e-4).contains(&prog), "no overshoot at t={t}: {prog}");
            assert!((rate - alpha * tau).abs() < 0.05, "rate tracks alpha*tau at t={t}: {rate}");
        }
        assert!(
            hermite_err_sum < linear_err_sum * 0.20,
            "Hermite angular error ({hermite_err_sum:.5}) should beat linear ({linear_err_sum:.5}) by >80%"
        );

        // Opposite-sign rate safely falls back to linear without kicking backward.
        let (fb_h, _) = hermite_angle_yaw(0.0, -2.0, 0.20, -2.0, 200, 0.5);
        assert!((fb_h - 0.10).abs() < 1e-4);
    }

    #[test]
    fn local_receiver_stall_does_not_inflate_adaptive_delay_above_threshold() {
        let mut tr = Track::adaptive();
        let mut vtr = VehicleTrack::adaptive();
        // Settle both tracks over 50 clean 20 ms packets (50 Hz).
        for i in 0..50u32 {
            let t = 1_000 + i * 20;
            let recv = f64::from(t) + 25.0;
            tr.push(state(t, i as f32 * 0.1, 5.0), recv);
            vtr.push(vstate(1, t, i as f32 * 0.4, 20.0, 0.0), recv);
        }
        let base_ped_delay = tr.delay_ms();
        let base_veh_delay = vtr.delay_ms();

        // Inject a 250 ms local receiver freeze: remote packet advanced only 20 ms while
        // local wall clock jumped +250 ms (socket queued packets during the local hitch).
        let t_stall = 1_000 + 50 * 20;
        let stall_recv = f64::from(t_stall) + 25.0 + 250.0;
        tr.push(state(t_stall, 5.0, 5.0), stall_recv);
        vtr.push(vstate(1, t_stall, 20.0, 20.0, 0.0), stall_recv);

        // Also test explicit local frame dt reporting on a burst of 3 packets drained right after a 250 ms hitch.
        for k in 1..=3u32 {
            let tk = t_stall + k * 20;
            let rk = stall_recv + f64::from(k);
            tr.push_with_frame_dt(state(tk, 5.0 + k as f32 * 0.1, 5.0), rk, Some(250.0));
            vtr.push_with_frame_dt(vstate(1, tk, 20.0 + k as f32 * 0.4, 20.0, 0.0), rk, Some(250.0));
        }

        assert!(tr.stall_ignored_count() >= 4);
        assert!(vtr.stall_ignored_count() >= 4);
        assert!(
            (tr.delay_ms() - base_ped_delay).abs() < 5.0,
            "ped delay stayed flat across 250 ms local stall: {base_ped_delay} -> {}",
            tr.delay_ms()
        );
        assert!(
            (vtr.delay_ms() - base_veh_delay).abs() < 5.0,
            "veh delay stayed flat across 250 ms local stall: {base_veh_delay} -> {}",
            vtr.delay_ms()
        );
    }
}
