//! Adaptive jitter-buffer interpolation for remote players.
//!
//! Each remote player's 30 Hz [`PlayerState`] samples enter a [`Track`] of
//! [`SAMPLES`] entries. Playback happens at `now - skew - delay`, where `skew`
//! tracks the clock offset from the fastest packets and `delay` adapts smoothly
//! between [`ADAPTIVE_MIN_MS`] (100 ms) and [`ADAPTIVE_MAX_MS`] (260 ms) to
//! absorb jitter without unnecessary lag.

use std::collections::VecDeque;

use crate::{PlayerState, pflag};

/// Samples kept per remote player.
pub const SAMPLES: usize = 32;
/// Default playback delay (ms), calibrated for transatlantic links.
pub const DEFAULT_DELAY_MS: f64 = 150.0;
/// Longest dead-reckoning past the newest state (ms).
pub const COAST_MS: f64 = 250.0;
/// Jump distance threshold above which we snap instead of sliding (m).
pub const SNAP_M: f32 = 25.0;
/// Silence threshold after which a track is considered stale (ms).
pub const STALE_MS: f64 = 4500.0;

pub const ADAPTIVE_MIN_MS: f64 = 90.0;
pub const ADAPTIVE_MAX_MS: f64 = 260.0;
pub const SEND_INTERVAL_MS: f64 = 33.3;
pub const LOSS_MARGIN_MS: f64 = 55.0;
pub const TAIL_FACTOR: f64 = 1.5;
pub const LATENESS_SAMPLES: usize = 40;
pub const FASTEST_WINDOW_MS: f64 = 2500.0;
pub const FAST_PERCENTILE: f64 = 0.1;
pub const SLEW_UP_MS_PER_S: f64 = 30.0;
pub const SLEW_DOWN_MS_PER_S: f64 = 10.0;
pub const ADAPT_AFTER: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DelayMode {
    Fixed(f64),
    Adaptive,
}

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

/// Shortest-arc angular interpolation in radians, normalized to `0..2pi`.
pub fn mix_angle(a: f32, b: f32, t: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    let turn = (b - a + 3.0 * PI).rem_euclid(TAU) - PI;
    (a + turn * t).rem_euclid(TAU)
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

pub fn is_boundary(a: &PlayerState, b: &PlayerState) -> bool {
    a.has(pflag::IN_VEHICLE) != b.has(pflag::IN_VEHICLE) || a.model_key != b.model_key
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
        }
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
                    // Paused player resending frozen sample: refresh liveness and flags.
                    if state.time_ms == last.time_ms {
                        if let Some(back) = self.samples.back_mut() {
                            back.flags = state.flags;
                        }
                        self.heard_ms = now_ms;
                    }
                    return;
                }
                self.samples.clear();
                self.skew = skew;
            }
            Some(_) => self.skew = skew.min(self.skew + 0.2),
            None => self.skew = skew,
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
            let ms = (when - f64::from(newest.time_ms)).min(COAST_MS);
            let mut s = newest;
            if !s.has(pflag::PAUSED) {
                s.pos = step(s.pos, s.vel, (ms / 1000.0) as f32);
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
        Some((s, Shown::Between))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
