//! Showing a remote player smoothly, a moment in the past.
//!
//! Each remote player's states go into a [`Track`] of [`SAMPLES`] samples.
//! A state is shown at `now - skew - delay`: `skew` is this clock minus the
//! sender's, estimated from the least-delayed packet; `delay` leaves room
//! for the next packet to arrive. 160 ms by default, sized for a transatlantic
//! (~130 ms RTT, ~65 ms one way, +-10 ms jitter per direction): eight sends
//! at 20 Hz fit in it, so one or two lost packets are bridged by
//! interpolation instead of extrapolation.
//!
//! - Between two states: position and velocity lerp; heading and vehicle
//!   rotation turn the short way ([`mix_angle`]).
//! - Past the newest state: dead-reckoning along the last velocity, at most
//!   [`COAST_MS`]; then the player stands where the reckoning ended.
//! - What a player does (weapon, shot counter, health percentage, pose bits)
//!   is never blended: the nearer state says, so a shot counter only ever
//!   moves forward as time does. The aim point turns smoothly between two
//!   states that both aim.
//! - Two states more than [`SNAP_M`] apart (a teleport, a respawn): no
//!   sliding across the gap, the newer one is shown as soon as it is due.
//! - Two states either side of getting into or out of a vehicle, or of a
//!   change of character model: nothing is blended, the nearer of the two
//!   is shown whole ([`Shown::Boundary`]), so a player getting out of a car
//!   never slides diagonally through the air from the seat to the kerb.
//! - Silent for [`STALE_MS`]: not shown any more.
//!
//! ## Adaptive playback delay (default)
//!
//! After `coop-anything/playbook/networking.md` §1.2: each packet's
//! *lateness* is how much longer it took than the fast packets of the last
//! [`FASTEST_WINDOW_MS`] (their 10th percentile, [`FAST_PERCENTILE`]: a
//! strict minimum would let one reordered packet that skipped the queue,
//! ~65 ms early on a 130 ms RTT link, make every other packet look late for the
//! whole window); the last [`LATENESS_SAMPLES`] are kept and the target
//! delay is
//!
//! ```text
//! p90(lateness) + SEND_INTERVAL_MS (one send) + LOSS_MARGIN_MS (one more lost send)
//!               + TAIL_FACTOR * p90 (the tail beyond the 90th percentile)
//! ```
//!
//! clamped to `[ADAPTIVE_MIN_MS, ADAPTIVE_MAX_MS]` = `[100, 260]` ms and
//! approached slowly ([`SLEW_UP_MS_PER_S`] up, [`SLEW_DOWN_MS_PER_S`] down)
//! from [`DEFAULT_DELAY_MS`] (160). Clean LAN settles near 110 ms, a 130 ms
//! RTT link with +-15 ms one-way jitter near 175 ms, bad wifi near the cap.
//! `--interp-delay-ms N` selects [`DelayMode::Fixed`] instead.

use std::collections::VecDeque;

use crate::{PlayerState, VehicleState, flag, pose};

/// Samples kept per remote player.
pub const SAMPLES: usize = 32;
/// Default playback delay (ms), calibrated for a ~130 ms RTT link.
pub const DEFAULT_DELAY_MS: f64 = 160.0;
/// Longest dead-reckoning past the newest state (ms).
pub const COAST_MS: f64 = 250.0;
/// A jump between two states longer than this (m) is a teleport: snapped.
pub const SNAP_M: f32 = 25.0;
/// A player not heard from for this long is not shown (ms).
pub const STALE_MS: f64 = 3500.0;

/// Adaptive delay bounds and shape (see the module docs).
pub const ADAPTIVE_MIN_MS: f64 = 100.0;
pub const ADAPTIVE_MAX_MS: f64 = 260.0;
pub const SEND_INTERVAL_MS: f64 = 50.0;
pub const LOSS_MARGIN_MS: f64 = 60.0;
pub const TAIL_FACTOR: f64 = 1.5;
pub const LATENESS_SAMPLES: usize = 40;
pub const FASTEST_WINDOW_MS: f64 = 2500.0;
/// The "fast packets" baseline: this percentile of the window's transit times.
pub const FAST_PERCENTILE: f64 = 0.1;
pub const SLEW_UP_MS_PER_S: f64 = 30.0;
pub const SLEW_DOWN_MS_PER_S: f64 = 10.0;
/// Lateness samples needed before the delay starts to move.
pub const ADAPT_AFTER: usize = 10;

/// How the playback delay is chosen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DelayMode {
    /// Always this many ms (`--interp-delay-ms`).
    Fixed(f64),
    /// From the measured lateness, starting at [`DEFAULT_DELAY_MS`].
    Adaptive,
}

/// The delay the adaptive mode aims for, given the 90th percentile of lateness.
pub fn adaptive_target(p90_lateness_ms: f64) -> f64 {
    let p90 = p90_lateness_ms.max(0.0);
    (p90 * (1.0 + TAIL_FACTOR) + SEND_INTERVAL_MS + LOSS_MARGIN_MS).clamp(ADAPTIVE_MIN_MS, ADAPTIVE_MAX_MS)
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

/// Between two angles in radians, the short way round; result in `0..2pi`.
pub fn mix_angle(a: f32, b: f32, t: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    let turn = (b - a + 3.0 * PI).rem_euclid(TAU) - PI;
    (a + turn * t).rem_euclid(TAU)
}

fn mix_angles(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [mix_angle(a[0], b[0], t), mix_angle(a[1], b[1], t), mix_angle(a[2], b[2], t)]
}

fn step(p: [f32; 3], v: [f32; 3], seconds: f32) -> [f32; 3] {
    [p[0] + v[0] * seconds, p[1] + v[1] * seconds, p[2] + v[2] * seconds]
}

pub fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// How a shown state was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// Between two received states.
    Between,
    /// Before the oldest state kept (only right after the first packets).
    Oldest,
    /// Dead-reckoned past the newest state by this many ms (at most [`COAST_MS`]).
    Coasting(u32),
    /// A teleport between the two states around the moment: snapped.
    Snapped,
    /// Into or out of a vehicle, or another character model, between the
    /// two states around the moment: the nearer one, unblended.
    Boundary,
}

/// Whether two consecutive states cannot be blended: the player got into or
/// out of a vehicle, switched vehicle/seat, or became another character.
pub fn is_boundary(a: &PlayerState, b: &PlayerState) -> bool {
    let a_veh = a.has(flag::IN_VEHICLE);
    let b_veh = b.has(flag::IN_VEHICLE);
    a_veh != b_veh
        || a.model != b.model
        || (a_veh && (a.vehicle.seat != b.vehicle.seat || a.vehicle.net_id != b.vehicle.net_id || a.vehicle.model != b.vehicle.model))
}

/// One remote player's received states.
#[derive(Debug, Clone)]
pub struct Track {
    samples: VecDeque<PlayerState>,
    /// This clock minus theirs, from the least-delayed packet.
    skew: f64,
    heard_ms: f64,
    delay_ms: f64,
    mode: DelayMode,
    /// (arrival, arrival - sender time) of the last FASTEST_WINDOW_MS.
    recent: VecDeque<(f64, f64)>,
    /// Lateness of the last LATENESS_SAMPLES packets.
    lateness: VecDeque<f64>,
    adapted_ms: f64,
}

impl Default for Track {
    fn default() -> Track {
        Track::with_mode(DelayMode::Adaptive)
    }
}

impl Track {
    /// A track with a fixed playback delay.
    pub fn new(delay_ms: f64) -> Track {
        Track::with_mode(DelayMode::Fixed(delay_ms))
    }

    /// A track with the adaptive delay, starting at [`DEFAULT_DELAY_MS`].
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
        }
    }

    pub fn delay_ms(&self) -> f64 {
        self.delay_ms
    }

    pub fn mode(&self) -> DelayMode {
        self.mode
    }

    /// Fixes the delay (leaves the adaptive mode).
    pub fn set_delay_ms(&mut self, delay_ms: f64) {
        self.delay_ms = delay_ms.clamp(0.0, 2000.0);
        self.mode = DelayMode::Fixed(self.delay_ms);
    }

    /// The 90th percentile of the lateness kept (ms), if enough was measured.
    pub fn lateness_p90(&self) -> Option<f64> {
        (self.lateness.len() >= ADAPT_AFTER).then(|| percentile(&self.lateness, 0.9))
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
        if let Some(p90) = self.lateness_p90() {
            let target = adaptive_target(p90);
            let step = (target - self.delay_ms).clamp(-SLEW_DOWN_MS_PER_S * dt_s, SLEW_UP_MS_PER_S * dt_s);
            self.delay_ms = (self.delay_ms + step).clamp(ADAPTIVE_MIN_MS, ADAPTIVE_MAX_MS);
        }
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn newest(&self) -> Option<&PlayerState> {
        self.samples.back()
    }

    /// When the newest packet arrived (this clock, ms).
    pub fn heard_ms(&self) -> f64 {
        self.heard_ms
    }

    pub fn skew(&self) -> f64 {
        self.skew
    }

    /// Forgets everything (a restarted sender).
    pub fn clear(&mut self) {
        self.samples.clear();
        self.recent.clear();
        self.lateness.clear();
        self.heard_ms = f64::MIN;
    }

    /// Takes a state that arrived at `now_ms` of this clock. Late
    /// (reordered) and duplicate states never move the player back.
    pub fn push(&mut self, state: PlayerState, now_ms: f64) {
        let skew = now_ms - f64::from(state.time_ms);
        let restarted = self.samples.back().is_some_and(|last| state.time_ms < last.time_ms && last.time_ms - state.time_ms >= 10_000);
        if restarted {
            self.recent.clear();
            self.lateness.clear();
        }
        self.measure(skew, now_ms);
        match self.samples.back() {
            Some(last) if state.time_ms <= last.time_ms => {
                if last.time_ms - state.time_ms < 10_000 {
                    // The same reading again (a paused or loading game, or a
                    // duplicated packet): still there.
                    if state.time_ms == last.time_ms {
                        self.heard_ms = now_ms;
                    }
                    return;
                }
                // Their clock started again far back: start over.
                self.samples.clear();
                self.skew = skew;
            }
            // The least delayed packet tells the clocks apart; the estimate
            // may creep up slowly for clocks that drift.
            Some(_) => self.skew = skew.min(self.skew + 0.2),
            None => self.skew = skew,
        }
        if self.samples.len() == SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(state);
        self.heard_ms = now_ms;
    }

    /// The player as shown at `now_ms`; `None` when silent for [`STALE_MS`].
    pub fn at(&self, now_ms: f64) -> Option<PlayerState> {
        self.sample(now_ms).map(|(s, _)| s)
    }

    /// [`Track::at`], and how the state was made.
    pub fn sample(&self, now_ms: f64) -> Option<(PlayerState, Shown)> {
        if now_ms - self.heard_ms > STALE_MS {
            return None;
        }
        let newest = *self.samples.back()?;
        let when = now_ms - self.skew - self.delay_ms;
        if when >= f64::from(newest.time_ms) {
            let ms = (when - f64::from(newest.time_ms)).min(COAST_MS);
            let seconds = (ms / 1000.0) as f32;
            let mut s = newest;
            s.position = step(s.position, s.velocity, seconds);
            s.vehicle.position = step(s.vehicle.position, s.vehicle.velocity, seconds);
            return Some((s, Shown::Coasting(ms as u32)));
        }
        let after = self.samples.iter().position(|s| f64::from(s.time_ms) > when).unwrap_or(self.samples.len() - 1);
        if after == 0 {
            return Some((self.samples[0], Shown::Oldest));
        }
        let (a, b) = (self.samples[after - 1], self.samples[after]);
        if distance(a.position, b.position) > SNAP_M {
            // A teleport: no sliding across the gap.
            return Some((b, Shown::Snapped));
        }
        let span = f64::from(b.time_ms - a.time_ms).max(1.0);
        let t = ((when - f64::from(a.time_ms)) / span).clamp(0.0, 1.0) as f32;
        if is_boundary(&a, &b) {
            return Some((if t < 0.5 { a } else { b }, Shown::Boundary));
        }
        // What a player is doing does not blend: the nearer state says.
        let mut s = if t < 0.5 { a } else { b };
        s.position = mix3(a.position, b.position, t);
        s.velocity = mix3(a.velocity, b.velocity, t);
        s.heading = mix_angle(a.heading, b.heading, t);
        if a.has(flag::IN_VEHICLE) && b.has(flag::IN_VEHICLE) && a.vehicle.model == b.vehicle.model {
            s.vehicle = VehicleState {
                position: mix3(a.vehicle.position, b.vehicle.position, t),
                rotation: mix_angles(a.vehicle.rotation, b.vehicle.rotation, t),
                velocity: mix3(a.vehicle.velocity, b.vehicle.velocity, t),
                ..s.vehicle
            };
        }
        if a.posed(pose::AIMING) && b.posed(pose::AIMING) {
            s.aim_at = mix3(a.aim_at, b.aim_at, t);
        }
        Some((s, Shown::Between))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Gait;

    /// `heading` in degrees for the tests' sake.
    fn at(time: u32, x: f32, heading: f32) -> PlayerState {
        PlayerState {
            time_ms: time,
            position: [x, 0.0, 0.0],
            velocity: [10.0, 0.0, 0.0],
            heading: heading.to_radians(),
            gait: Gait::Run,
            ..PlayerState::default()
        }
    }

    #[test]
    fn shown_between_the_states_around_the_moment() {
        // Their clock is 5000 ms behind, packets take 65 ms (130 ms RTT link).
        let mut r = Track::new(160.0);
        for k in 0..10u32 {
            let theirs = 1000 + 50 * k;
            r.push(at(theirs, k as f32 * 0.5, 350.0 + 2.0 * k as f32), f64::from(theirs) + 5065.0);
        }
        // Now = their 1470 as it arrives; shown is their 1310, between 1300
        // (x 3.0) and 1350 (x 3.5).
        let (s, how) = r.sample(1470.0 + 5065.0).expect("shown");
        assert_eq!(how, Shown::Between);
        assert!((s.position[0] - 3.1).abs() < 1e-3, "{}", s.position[0]);
        assert_eq!(s.gait, Gait::Run);
    }

    #[test]
    fn interpolation_converges_on_a_moving_player_despite_jitter_and_loss() {
        // A player running at 4 m/s along x, sampled at 20 Hz, packets
        // delayed 65 +- 10 ms (pseudo-random), every 7th lost.
        let mut r = Track::new(DEFAULT_DELAY_MS);
        let mut arrivals: Vec<(f64, PlayerState)> = Vec::new();
        let mut seed = 42u32;
        for k in 0..200u32 {
            if k % 7 == 3 {
                continue;
            }
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let jitter = f64::from(seed >> 16) / 65_535.0 * 20.0 - 10.0;
            let t = 50 * k;
            let s = PlayerState {
                time_ms: t,
                position: [4.0 * t as f32 / 1000.0, 0.0, 0.0],
                velocity: [4.0, 0.0, 0.0],
                ..PlayerState::default()
            };
            arrivals.push((f64::from(t) + 65.0 + jitter, s));
        }
        arrivals.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut worst: f32 = 0.0;
        let mut next = 0;
        let mut now = 2000.0;
        while now < 9500.0 {
            while next < arrivals.len() && arrivals[next].0 <= now {
                r.push(arrivals[next].1, arrivals[next].0);
                next += 1;
            }
            let s = r.at(now).expect("shown");
            // The truth at the moment shown (now - skew - delay).
            let when = now - r.skew() - DEFAULT_DELAY_MS;
            let truth = 4.0 * when as f32 / 1000.0;
            worst = worst.max((s.position[0] - truth).abs());
            now += 16.0;
        }
        assert!(worst < 0.05, "worst error {worst} m");
        // The skew settles on the least-delayed packet (65 - 10 ms).
        assert!((r.skew() - 55.0).abs() < 4.0, "{}", r.skew());
    }

    #[test]
    fn past_the_newest_state_a_player_coasts_at_most_250_ms() {
        let mut r = Track::new(100.0);
        r.push(at(1000, 0.0, 0.0), 1000.0);
        r.push(at(1050, 0.5, 0.0), 1050.0);
        // 150 ms after the newest is due: 100 ms of coasting at 10 m/s.
        let (s, how) = r.sample(1250.0).expect("shown");
        assert_eq!(how, Shown::Coasting(100));
        assert!((s.position[0] - 1.5).abs() < 1e-3, "{}", s.position[0]);
        // Coasting stops after COAST_MS.
        let (s, how) = r.sample(2900.0).expect("shown");
        assert_eq!(how, Shown::Coasting(COAST_MS as u32));
        assert!((s.position[0] - 3.0).abs() < 1e-3, "{}", s.position[0]);
        assert_eq!(r.at(1050.0 + STALE_MS + 1.0), None, "stale");
        assert!(r.at(1050.0 + STALE_MS - 1.0).is_some());
    }

    #[test]
    fn late_and_duplicate_packets_never_move_a_player_back() {
        let mut r = Track::new(100.0);
        r.push(at(1000, 0.0, 0.0), 1000.0);
        r.push(at(1100, 1.0, 0.0), 1100.0);
        r.push(at(1050, 0.5, 0.0), 1101.0);
        r.push(at(1100, 1.0, 0.0), 1102.0);
        assert_eq!(r.len(), 2);
        // A jitter-delayed packet does not shift the clocks either.
        r.push(at(1150, 1.5, 0.0), 1230.0);
        assert!(r.skew() < 1.0, "{}", r.skew());
        // Their clock restarting far back starts over.
        r.push(at(30_000, 9.0, 0.0), 1300.0);
        assert_eq!(r.len(), 4);
        r.push(at(10, 9.0, 0.0), 1400.0);
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn angles_turn_the_short_way_across_zero() {
        let mix = |a: f32, b: f32| mix_angle(a.to_radians(), b.to_radians(), 0.5).to_degrees();
        let near = |got: f32, want: f32| (got - want).abs() < 1e-3 || (got - want).abs() > 359.999;
        assert!(near(mix(350.0, 10.0), 0.0), "{}", mix(350.0, 10.0));
        assert!(near(mix(10.0, 350.0), 0.0), "{}", mix(10.0, 350.0));
        assert!(near(mix(90.0, 180.0), 135.0));
        assert!(near(mix(-170.0, 170.0), 180.0));
        // Crossing 0/2pi in an interpolated track: 359 -> 3 degrees.
        let mut r = Track::new(0.0);
        r.push(at(1000, 0.0, 359.0), 1000.0);
        r.push(at(1100, 1.0, 3.0), 1100.0);
        let s = r.at(1050.0).expect("shown");
        let deg = s.heading.to_degrees();
        assert!(near(deg, 1.0), "{deg}");
        assert!((0.0..std::f32::consts::TAU).contains(&s.heading));
    }

    #[test]
    fn a_teleport_is_snapped_not_slid() {
        let mut r = Track::new(0.0);
        r.push(at(1000, 0.0, 0.0), 1000.0);
        r.push(at(1100, 100.0, 0.0), 1100.0);
        let (s, how) = r.sample(1010.0).expect("shown");
        assert_eq!(how, Shown::Snapped);
        assert_eq!(s.position[0], 100.0);
        // A 20 m step is a fast player, interpolated.
        let mut r = Track::new(0.0);
        r.push(at(1000, 0.0, 0.0), 1000.0);
        r.push(at(1100, 20.0, 0.0), 1100.0);
        let (s, how) = r.sample(1050.0).expect("shown");
        assert_eq!(how, Shown::Between);
        assert!((s.position[0] - 10.0).abs() < 1e-3);
    }

    #[test]
    fn combat_fields_follow_the_nearer_state_and_the_aim_turns_smoothly() {
        let aim = |time: u32, x: f32, shots: u8, aim_x: f32, posed: u16| PlayerState {
            weapon: 0xabcd,
            shots,
            health_pct: if time < 1050 { 90 } else { 40 },
            pose: posed,
            aim_at: [aim_x, 50.0, 1.0],
            ..at(time, x, 0.0)
        };
        let mut r = Track::new(0.0);
        r.push(aim(1000, 0.0, 254, 10.0, pose::AIMING), 1000.0);
        r.push(aim(1100, 1.0, 1, 20.0, pose::AIMING | pose::DUCKING), 1100.0);
        let (s, how) = r.sample(1025.0).expect("shown");
        assert_eq!(how, Shown::Between);
        assert_eq!((s.shots, s.health_pct, s.pose), (254, 90, pose::AIMING), "the earlier state, whole");
        assert!((s.aim_at[0] - 12.5).abs() < 1e-3, "aim blended: {:?}", s.aim_at);
        let s = r.at(1075.0).expect("shown");
        assert_eq!((s.shots, s.health_pct, s.pose), (1, 40, pose::AIMING | pose::DUCKING), "never a blend of 254 and 1");
        assert!((s.aim_at[0] - 17.5).abs() < 1e-3);
        // Starting to aim: the aim point is the aiming state's, not a blend from zero.
        let mut r = Track::new(0.0);
        r.push(aim(1000, 0.0, 0, 0.0, 0), 1000.0);
        r.push(aim(1100, 1.0, 0, 20.0, pose::AIMING), 1100.0);
        let s = r.at(1075.0).expect("shown");
        assert_eq!(s.aim_at, [20.0, 50.0, 1.0]);
        assert!(s.posed(pose::AIMING));
    }

    #[test]
    fn vehicles_blend_only_within_the_same_vehicle() {
        let car = |time: u32, x: f32, yaw: f32, model: u64| PlayerState {
            time_ms: time,
            flags: flag::IN_VEHICLE,
            vehicle: VehicleState { model, position: [x, 0.0, 0.0], rotation: [0.0, 0.0, yaw], ..VehicleState::default() },
            ..PlayerState::default()
        };
        let mut r = Track::new(0.0);
        r.push(car(1000, 0.0, 6.2, 5), 1000.0);
        r.push(car(1100, 2.0, 0.1, 5), 1100.0);
        let s = r.at(1050.0).expect("shown");
        assert!((s.vehicle.position[0] - 1.0).abs() < 1e-3);
        let yaw = s.vehicle.rotation[2];
        assert!(!(0.5..5.8).contains(&yaw), "short way: {yaw}");
        let mut r = Track::new(0.0);
        r.push(car(1000, 0.0, 0.0, 5), 1000.0);
        r.push(car(1100, 2.0, 0.0, 6), 1100.0);
        let s = r.at(1020.0).expect("shown");
        assert_eq!(s.vehicle.model, 5);
        assert_eq!(s.vehicle.position[0], 0.0);
    }

    #[test]
    fn getting_into_or_out_of_a_vehicle_or_changing_model_is_never_blended() {
        let on_foot = |time: u32, x: f32| PlayerState {
            time_ms: time,
            position: [x, 0.0, 0.0],
            velocity: [1.0, 0.0, 0.0],
            model: 7,
            ..PlayerState::default()
        };
        let in_car = |time: u32, x: f32| PlayerState {
            flags: flag::IN_VEHICLE,
            position: [x, 0.0, 3.0],
            velocity: [12.0, 0.0, 0.0],
            vehicle: VehicleState { model: 5, position: [x, 0.0, 3.0], ..VehicleState::default() },
            ..on_foot(time, x)
        };
        // Getting out: the seat (x 10, z 3) and the kerb (x 12, z 0).
        let mut r = Track::new(0.0);
        r.push(in_car(1000, 10.0), 1000.0);
        r.push(on_foot(1100, 12.0), 1100.0);
        let (s, how) = r.sample(1040.0).expect("shown");
        assert_eq!(how, Shown::Boundary);
        assert_eq!((s.position, s.velocity), ([10.0, 0.0, 3.0], [12.0, 0.0, 0.0]), "the seat, whole");
        assert!(s.has(flag::IN_VEHICLE));
        let (s, how) = r.sample(1060.0).expect("shown");
        assert_eq!(how, Shown::Boundary);
        assert_eq!((s.position, s.velocity), ([12.0, 0.0, 0.0], [1.0, 0.0, 0.0]), "the kerb, whole");
        assert!(!s.has(flag::IN_VEHICLE));
        // Getting in.
        let mut r = Track::new(0.0);
        r.push(on_foot(1000, 0.0), 1000.0);
        r.push(in_car(1100, 1.0), 1100.0);
        assert_eq!(r.sample(1049.0).map(|(s, how)| (s.position, how)), Some(([0.0; 3], Shown::Boundary)));
        assert_eq!(r.sample(1051.0).map(|(s, how)| (s.position, how)), Some(([1.0, 0.0, 3.0], Shown::Boundary)));
        // Another character model.
        let mut r = Track::new(0.0);
        r.push(on_foot(1000, 0.0), 1000.0);
        r.push(PlayerState { model: 8, ..on_foot(1100, 1.0) }, 1100.0);
        let (s, how) = r.sample(1030.0).expect("shown");
        assert_eq!((s.position[0], s.model, how), (0.0, 7, Shown::Boundary));
        // The same vehicle state on both sides still blends.
        let mut r = Track::new(0.0);
        r.push(in_car(1000, 0.0), 1000.0);
        r.push(in_car(1100, 2.0), 1100.0);
        let (s, how) = r.sample(1050.0).expect("shown");
        assert_eq!(how, Shown::Between);
        assert!((s.position[0] - 1.0).abs() < 1e-4 && (s.vehicle.position[0] - 1.0).abs() < 1e-4);
        assert!(!is_boundary(&in_car(0, 0.0), &in_car(1, 5.0)));
        assert!(is_boundary(&in_car(0, 0.0), &on_foot(1, 0.0)));
    }

    /// Feeds 20 Hz states for `seconds`: one-way delay `base +- jitter`
    /// (uniform, seeded), packets `lost(k)` dropped, packets `early(k)`
    /// overtaking (no latency, as the chaos relay's reorder). Returns the
    /// delay after each second and the largest change between two pushes.
    fn feed(track: &mut Track, seconds: u32, base: f64, jitter: f64, lost: impl Fn(u32) -> bool, early: impl Fn(u32) -> bool) -> (Vec<f64>, f64) {
        let mut seed = 0x2545_f491u32;
        let mut arrivals = Vec::new();
        for k in 0..seconds * 20 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            if lost(k) {
                continue;
            }
            let t = 1000 + 50 * k;
            let j = (f64::from(seed) / f64::from(u32::MAX)) * 2.0 * jitter - jitter;
            let latency = if early(k) { 1.0 } else { (base + j).max(0.0) };
            let s = PlayerState { time_ms: t, position: [k as f32 * 0.1, 0.0, 0.0], ..PlayerState::default() };
            arrivals.push((f64::from(t) + 7000.0 + latency, s));
        }
        arrivals.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (mut per_second, mut biggest, mut last, mut next_second) = (Vec::new(), 0.0f64, track.delay_ms(), 8000.0 + 1000.0);
        for (at, s) in arrivals {
            track.push(s, at);
            biggest = biggest.max((track.delay_ms() - last).abs());
            last = track.delay_ms();
            if at >= next_second {
                per_second.push(last);
                next_second += 1000.0;
            }
        }
        (per_second, biggest)
    }

    #[test]
    fn the_adaptive_delay_settles_low_on_a_clean_lan() {
        let mut t = Track::adaptive();
        assert_eq!(t.delay_ms(), DEFAULT_DELAY_MS);
        let (delays, biggest) = feed(&mut t, 30, 0.5, 0.2, |_| false, |_| false);
        let end = *delays.last().unwrap();
        assert!((100.0..=120.0).contains(&end), "LAN settles at {end}");
        // It came down slowly: at most 10 ms per second.
        assert!(delays[0] > 145.0, "first second {}", delays[0]);
        assert!(biggest <= SLEW_UP_MS_PER_S * 0.06, "step {biggest}");
        assert!(t.lateness_p90().unwrap() < 1.0);
    }

    #[test]
    fn the_adaptive_delay_fits_high_latency_jitter() {
        let mut t = Track::adaptive();
        let (delays, _) = feed(&mut t, 30, 65.0, 15.0, |k| k % 100 == 7, |_| false);
        let end = *delays.last().unwrap();
        assert!((150.0..=190.0).contains(&end), "130 ms RTT (+-15 ms) settles at {end}");
        // Steady: the last 10 seconds stay within 15 ms.
        let tail = &delays[delays.len() - 10..];
        let (lo, hi) = tail.iter().fold((f64::MAX, f64::MIN), |(a, b), d| (a.min(*d), b.max(*d)));
        assert!(hi - lo < 15.0, "{tail:?}");
    }

    #[test]
    fn the_adaptive_delay_rises_smoothly_on_bad_wifi_and_never_passes_260() {
        let mut t = Track::adaptive();
        // 35 +- 25 ms, bursts of 6 lost every ~5 s, 2 % overtaking.
        let (delays, biggest) = feed(&mut t, 40, 35.0, 25.0, |k| k % 97 < 6, |k| k % 50 == 13);
        let peak = delays.iter().copied().fold(0.0, f64::max);
        assert!(peak <= ADAPTIVE_MAX_MS, "{peak}");
        assert!(*delays.last().unwrap() > 190.0, "rose to {}", delays.last().unwrap());
        // Smooth: never more than the slew allows between two 50 ms sends
        // (a burst gap lets a little more through, bounded by 1 s of slew).
        assert!(biggest <= SLEW_UP_MS_PER_S * 0.4, "step {biggest}");
        // Samples are taken at the first arrival of each second: after a
        // burst of 6 lost sends they can be up to 1.35 s apart.
        for pair in delays.windows(2) {
            assert!(pair[1] - pair[0] <= SLEW_UP_MS_PER_S * 1.35, "{pair:?}");
        }
    }

    #[test]
    fn a_reordered_packet_that_skips_the_queue_does_not_inflate_the_delay() {
        // 130 ms RTT (65 +- 10 ms) with 0.5 % of packets overtaking (~65 ms early).
        let mut t = Track::adaptive();
        let (delays, _) = feed(&mut t, 40, 65.0, 10.0, |k| k % 100 == 7, |k| k % 200 == 31);
        let peak = delays[10..].iter().copied().fold(0.0, f64::max);
        assert!(peak <= 190.0, "peak {peak} ({delays:?})");
        assert!((140.0..=180.0).contains(delays.last().unwrap()), "{}", delays.last().unwrap());
    }

    #[test]
    fn a_fixed_delay_stays_fixed_and_targets_are_clamped() {
        let mut t = Track::new(200.0);
        feed(&mut t, 10, 35.0, 25.0, |_| false, |_| false);
        assert_eq!(t.delay_ms(), 200.0);
        assert_eq!(t.mode(), DelayMode::Fixed(200.0));
        assert!(t.lateness_p90().is_some(), "lateness is measured in either mode");
        assert_eq!(adaptive_target(0.0), 110.0);
        assert_eq!(adaptive_target(-5.0), 110.0);
        assert_eq!(adaptive_target(1000.0), ADAPTIVE_MAX_MS);
        assert!((adaptive_target(27.0) - 177.5).abs() < 1e-9);
        let mut a = Track::adaptive();
        a.set_delay_ms(120.0);
        assert_eq!(a.mode(), DelayMode::Fixed(120.0));
    }
}
