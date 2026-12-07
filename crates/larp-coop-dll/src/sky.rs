//! The sky every game shares, as pure logic: clock, weather, wind and rain.
//!
//! Build 1.0.2.1 draws volumetric clouds from the weather, the time of day
//! and the wind; it has none of the older cloud-hat commands (no cloud
//! layer to load, no opacity to set), and no command to read the wind's
//! direction. So the host's game derives a wind direction from its clock and
//! weather ([`wind_dir`]: the same inputs give the same angle, turning a
//! quarter round over a day) and sets it on itself; the guests follow the
//! host's clock within [`CLOCK_SLACK_S`] game seconds, its weather, wind
//! speed and direction, and its rain ([`sky_plan`]): with those equal, the
//! clouds form, light and drift alike on every screen. Snow is read and
//! shown only (no verified command sets it).
//!
//! When the session ends the rain is given back to the weather
//! (`SET_RAIN(-1)`) and the wind speed to what it was before.

use std::f32::consts::TAU;

/// A guest's clock off the host's by more than this (game seconds) is set
/// again. The bridge moves the host's clock on to the moment it is compared
/// (its measured pace and half the round trip), so a few seconds suffice.
pub const CLOCK_SLACK_S: i32 = 5;
/// The wind speed (m/s), its direction (radians) and the rain level are set
/// again only when they differ by more than this.
pub const WIND_SLACK: f32 = 0.25;
pub const DIR_SLACK: f32 = 0.01;
pub const RAIN_SLACK: f32 = 0.02;

/// Seconds since midnight.
pub fn day_seconds(hour: u8, minute: u8, second: u8) -> i32 {
    i32::from(hour) * 3600 + i32::from(minute) * 60 + i32::from(second)
}

/// Whether two clocks are more than [`CLOCK_SLACK_S`] apart (the short way round midnight).
pub fn clock_off(here: i32, host: i32) -> bool {
    let apart = (here - host).rem_euclid(86_400);
    apart.min(86_400 - apart) > CLOCK_SLACK_S
}

/// The wind's direction (radians, 0..TAU) for a clock and a weather: a base
/// angle from the weather (its hash spread round the circle) turning a
/// quarter round over the day, smoothly with the minutes.
pub fn wind_dir(hour: u8, minute: u8, weather: u32) -> f32 {
    // A 32-bit mix of the weather's hash (the same on every machine).
    let mut h = weather ^ 0x9e37_79b9;
    h ^= h >> 16;
    h = h.wrapping_mul(0x7feb_352d);
    h ^= h >> 15;
    let base = (h as f32 / u32::MAX as f32) * TAU;
    let day = (f32::from(hour % 24) + f32::from(minute % 60) / 60.0) / 24.0;
    (base + day * TAU / 4.0).rem_euclid(TAU)
}

/// The sky as a game reads or is told it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Sky {
    pub wind_speed: f32,
    pub wind_dir: f32,
    /// Below 0: the weather drives the rain.
    pub rain: f32,
}

/// What a guest sets this time to have the host's sky.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SkyPlan {
    pub wind_speed: Option<f32>,
    pub wind_dir: Option<f32>,
    /// `SET_RAIN(level)`; `Some(-1.0)` gives the rain back to the weather.
    pub rain: Option<f32>,
}

/// Remembers what was set, to set only what changed and give it back.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SkyFollow {
    /// The local wind speed before the first change (given back at the end).
    pub wind_before: Option<f32>,
    dir_set: Option<f32>,
    rain_set: bool,
}

impl SkyFollow {
    /// `here`: the local sky as read (its direction is unknown here: none is
    /// read); `host`: the host's.
    pub fn plan(&mut self, here: Sky, host: Sky) -> SkyPlan {
        let mut p = SkyPlan::default();
        if host.wind_speed.is_finite() && (!here.wind_speed.is_finite() || (here.wind_speed - host.wind_speed).abs() > WIND_SLACK) {
            self.wind_before.get_or_insert(here.wind_speed);
            p.wind_speed = Some(host.wind_speed.clamp(0.0, 50.0));
        }
        if host.wind_dir.is_finite() && self.dir_set.is_none_or(|d| angle_apart(d, host.wind_dir) > DIR_SLACK) {
            self.dir_set = Some(host.wind_dir);
            p.wind_dir = Some(host.wind_dir.rem_euclid(TAU));
        }
        if host.rain.is_finite() && host.rain >= 0.0 {
            if !self.rain_set || !here.rain.is_finite() || (here.rain - host.rain).abs() > RAIN_SLACK {
                self.rain_set = true;
                p.rain = Some(host.rain.min(1.0));
            }
        } else if self.rain_set {
            self.rain_set = false;
            p.rain = Some(-1.0);
        }
        p
    }

    /// What to set to give the sky back (session over): the rain to the
    /// weather, the wind speed to what it was.
    pub fn release(&mut self) -> SkyPlan {
        let p = SkyPlan { wind_speed: self.wind_before.filter(|w| w.is_finite()), wind_dir: None, rain: self.rain_set.then_some(-1.0) };
        *self = SkyFollow::default();
        p
    }
}

/// Two angles apart, the short way round (radians).
pub fn angle_apart(a: f32, b: f32) -> f32 {
    let d = (a - b).rem_euclid(TAU);
    d.min(TAU - d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_slack_is_five_game_seconds_round_midnight() {
        assert_eq!(CLOCK_SLACK_S, 5);
        assert!(!clock_off(day_seconds(12, 0, 0), day_seconds(12, 0, 5)));
        assert!(clock_off(day_seconds(12, 0, 0), day_seconds(12, 0, 6)));
        assert!(!clock_off(day_seconds(23, 59, 58), day_seconds(0, 0, 2)), "4 s across midnight");
        assert!(clock_off(day_seconds(23, 59, 50), day_seconds(0, 0, 2)));
        assert_eq!(day_seconds(1, 2, 3), 3723);
    }

    #[test]
    fn the_wind_direction_is_the_same_everywhere_and_turns_smoothly() {
        // Deterministic: the same inputs, the same angle (on every machine).
        assert_eq!(wind_dir(14, 30, 0xdead_beef), wind_dir(14, 30, 0xdead_beef));
        // Always an angle.
        for (h, m, w) in [(0, 0, 0), (23, 59, u32::MAX), (12, 0, 7), (25, 70, 1)] {
            let d = wind_dir(h, m, w);
            assert!((0.0..TAU).contains(&d), "{d}");
        }
        // Smooth: a minute turns it a hair; a day a quarter round.
        assert!(angle_apart(wind_dir(10, 0, 5), wind_dir(10, 1, 5)) < 0.002);
        assert!((angle_apart(wind_dir(0, 0, 5), wind_dir(12, 0, 5)) - TAU / 8.0).abs() < 1e-4);
        // Another weather blows from elsewhere.
        assert!(angle_apart(wind_dir(10, 0, 1), wind_dir(10, 0, 2)) > 0.01);
    }

    #[test]
    fn a_guest_sets_only_what_differs_and_gives_it_all_back() {
        let mut f = SkyFollow::default();
        let host = Sky { wind_speed: 8.0, wind_dir: 1.0, rain: 0.4 };
        let p = f.plan(Sky { wind_speed: 2.0, wind_dir: 0.0, rain: 0.0 }, host);
        assert_eq!(p, SkyPlan { wind_speed: Some(8.0), wind_dir: Some(1.0), rain: Some(0.4) });
        // Applied: nothing more while it holds.
        assert_eq!(f.plan(Sky { wind_speed: 8.1, wind_dir: 0.0, rain: 0.41 }, host), SkyPlan::default());
        // The host's wind turns a little: the direction again (it cannot be read here).
        let p = f.plan(Sky { wind_speed: 8.0, ..Sky::default() }, Sky { wind_dir: 1.05, ..host });
        assert_eq!(p.wind_dir, Some(1.05));
        // The host's weather drives its rain again: given back here too, once.
        let dry = Sky { rain: -1.0, ..host };
        assert_eq!(f.plan(Sky { wind_speed: 8.0, rain: 0.4, ..Sky::default() }, dry).rain, Some(-1.0));
        assert_eq!(f.plan(Sky { wind_speed: 8.0, rain: 0.1, ..Sky::default() }, dry).rain, None);
        // The end: the rain to the weather (if set), the wind to what it was.
        f.plan(Sky::default(), host);
        assert_eq!(f.release(), SkyPlan { wind_speed: Some(2.0), wind_dir: None, rain: Some(-1.0) });
        assert_eq!(f.release(), SkyPlan::default(), "once");
        // Non-finite numbers from anywhere are never set.
        let mut f = SkyFollow::default();
        let p = f.plan(Sky { wind_speed: f32::NAN, ..Sky::default() }, Sky { wind_speed: f32::NAN, wind_dir: f32::INFINITY, rain: f32::NAN });
        assert_eq!(p, SkyPlan::default());
        // A wild host wind speed is bounded.
        assert_eq!(SkyFollow::default().plan(Sky::default(), Sky { wind_speed: 999.0, ..host }).wind_speed, Some(50.0));
    }
}
