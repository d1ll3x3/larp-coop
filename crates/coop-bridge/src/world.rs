//! The host's clock as it is now, on a guest, as pure logic.
//!
//! The host's `World` comes once a second and is a little old when it
//! arrives; the title's clock runs about 30 game seconds a real second, so a
//! clock taken as it came would be several game seconds behind by the time
//! the guest's game compares it with its own. [`HostClock`] measures how fast
//! the host's clock runs (between two `World`s) and moves the last one on by
//! the time since it came plus half the round trip. The guest then follows
//! it within a few game seconds (`CLOCK_SLACK_S` on the game side).

use coop_proto::WorldState;

/// Before any measurement: the title's usual pace (game seconds a real ms).
pub const DEFAULT_RATE: f64 = 30.0 / 1000.0;
/// The fastest pace believed (game seconds a real ms): anything faster is a jump.
pub const MAX_RATE: f64 = 0.2;
/// Two `World`s this far apart (real ms) measure the pace.
pub const MEASURE_MIN_MS: f64 = 300.0;
pub const MEASURE_MAX_MS: f64 = 10_000.0;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HostClock {
    /// The last `World` and when it came.
    last: Option<(WorldState, f64)>,
    /// The measured pace (`None`: not yet).
    rate: Option<f64>,
}

impl HostClock {
    /// A `World` from the host arrived at `now` (ms).
    pub fn receive(&mut self, w: WorldState, now: f64) {
        if let Some((prev, at)) = self.last {
            let dt = now - at;
            let moved = f64::from((w.seconds() - prev.seconds()).rem_euclid(86_400));
            if (MEASURE_MIN_MS..=MEASURE_MAX_MS).contains(&dt) {
                let pace = moved / dt;
                if pace <= MAX_RATE {
                    self.rate = Some(self.rate.map_or(pace, |r| 0.7 * r + 0.3 * pace));
                }
            }
        }
        self.last = Some((w, now));
    }

    /// The pace used (game seconds a real ms).
    pub fn rate(&self) -> f64 {
        self.rate.unwrap_or(DEFAULT_RATE)
    }

    /// The host's world as it is at `now`: its clock moved on by the time
    /// since it came and `one_way_ms` (half the round trip).
    pub fn now(&self, now: f64, one_way_ms: f64) -> Option<WorldState> {
        let (w, at) = self.last?;
        let ahead = ((now - at).max(0.0) + one_way_ms.max(0.0)) * self.rate();
        Some(advanced(w, ahead.round() as i64))
    }

    #[cfg(test)]
    pub fn last(&self) -> Option<WorldState> {
        self.last.map(|l| l.0)
    }

    pub fn forget(&mut self) {
        *self = HostClock::default();
    }
}

/// `w` with its clock `seconds` later (round midnight).
pub fn advanced(w: WorldState, seconds: i64) -> WorldState {
    let s = (i64::from(w.seconds()) + seconds).rem_euclid(86_400);
    WorldState { hour: (s / 3600) as u8, minute: ((s / 60) % 60) as u8, second: (s % 60) as u8, ..w }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(h: u8, m: u8, s: u8) -> WorldState {
        WorldState { hour: h, minute: m, second: s, wind_speed: 3.0, ..WorldState::default() }
    }

    #[test]
    fn the_hosts_clock_is_moved_on_to_now() {
        let mut c = HostClock::default();
        assert_eq!(c.now(0.0, 0.0), None);
        c.receive(at(12, 0, 0), 1000.0);
        // Before any measurement: the usual pace (half a real second: 15 game seconds).
        assert_eq!(c.now(1500.0, 0.0).map(|w| (w.hour, w.minute, w.second)), Some((12, 0, 15)));
        // A second World a real second later, 30 game seconds on: measured.
        c.receive(at(12, 0, 30), 2000.0);
        assert!((c.rate() - 0.03).abs() < 1e-9);
        // 400 ms later with a 67 ms one-way trip: 14 game seconds on; the rest kept.
        let w = c.now(2400.0, 67.0).unwrap();
        assert_eq!((w.hour, w.minute, w.second, w.wind_speed), (12, 0, 44, 3.0));
        // Round midnight.
        assert_eq!(advanced(at(23, 59, 50), 20).hour, 0);
        assert_eq!(advanced(at(23, 59, 50), 20).second, 10);
        assert_eq!(advanced(at(0, 0, 5), -10).hour, 23);
    }

    #[test]
    fn the_pace_follows_the_host_and_ignores_jumps() {
        let mut c = HostClock::default();
        c.receive(at(10, 0, 0), 0.0);
        // The host's game paused: the clock stands still.
        c.receive(at(10, 0, 0), 1000.0);
        assert_eq!(c.rate(), 0.0);
        assert_eq!(c.now(1900.0, 50.0).map(|w| w.second), Some(0), "a paused host is not run ahead");
        // The host skipped time (sleep, a cutscene): a jump, not a pace.
        c.receive(at(18, 0, 0), 2000.0);
        assert_eq!(c.rate(), 0.0, "8 hours in a second is no pace");
        // Two Worlds too close together (a burst) or too far apart (a stall): no measure.
        let mut c = HostClock::default();
        c.receive(at(10, 0, 0), 0.0);
        c.receive(at(10, 0, 3), 100.0);
        assert_eq!(c.rate(), DEFAULT_RATE);
        c.receive(at(10, 10, 0), 60_000.0);
        assert_eq!(c.rate(), DEFAULT_RATE);
        // A steady faster pace is followed smoothly.
        let mut c = HostClock::default();
        for k in 0..20u8 {
            c.receive(at(9, k, 0), f64::from(k) * 1000.0);
        }
        assert!((c.rate() - 0.06).abs() < 1e-3, "{}", c.rate());
        c.forget();
        assert_eq!(c.last(), None);
    }
}
