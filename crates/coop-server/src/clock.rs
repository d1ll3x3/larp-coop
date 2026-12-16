//! Server-authoritative world clock and weather state.
//!
//! Advances independently of any client pausing, reloading, or disconnecting.
//! At `scale = 1.0`, one in-game minute passes every 2 real seconds (matching
//! standard open-world pacing); `scale = 0.0` freezes the clock.

use coop_proto::{WorldTick, joaat};

/// Real milliseconds per in-game minute at `scale = 1.0`.
const BASE_MS_PER_GAME_MIN: f64 = 2000.0;

#[derive(Debug, Clone)]
pub struct AuthoritativeClock {
    /// Total in-game seconds elapsed since midnight (`0.0 .. 86400.0`).
    game_secs: f64,
    scale: f64,
    /// Non-zero scale restored when unfreezing the clock via Co-op Trainer.
    resume_scale: f64,
    weather_hash: u32,
    wind_speed: f32,
    wind_dir: f32,
    rain: f32,
    snow: f32,
}

impl AuthoritativeClock {
    pub fn new(start_hour: u8, start_min: u8, scale: f64, weather: &str) -> AuthoritativeClock {
        let h = u32::from(start_hour % 24);
        let m = u32::from(start_min % 60);
        let (weather_hash, wind_speed, rain, snow) = weather_preset(weather);
        let clamped = scale.clamp(0.0, 120.0);
        AuthoritativeClock {
            game_secs: f64::from(h * 3600 + m * 60),
            scale: clamped,
            resume_scale: if clamped > 0.0 { clamped } else { 1.0 },
            weather_hash,
            wind_speed,
            wind_dir: 1.15,
            rain,
            snow,
        }
    }

    /// Jumps the authoritative server clock to `hour:min:00` (24-hour).
    pub fn set_time(&mut self, hour: u8, min: u8) {
        let h = u32::from(hour % 24);
        let m = u32::from(min % 60);
        self.game_secs = f64::from(h * 3600 + m * 60);
    }

    /// Freezes (`frozen = true`) or resumes (`frozen = false`) authoritative clock progression.
    pub fn set_frozen(&mut self, frozen: bool) {
        self.scale = if frozen { 0.0 } else { self.resume_scale };
    }

    /// Overrides the authoritative weather hash and sets matching wind/rain/snow parameters.
    pub fn set_weather_hash(&mut self, weather_hash: u32) {
        if weather_hash == 0 {
            return;
        }
        self.weather_hash = weather_hash;
        let (wind_speed, rain, snow) = sky_for_weather_hash(weather_hash);
        self.wind_speed = wind_speed;
        self.rain = rain;
        self.snow = snow;
    }

    /// Current `(hour, minute)` of the authoritative clock.
    pub fn hour_min(&self) -> (u8, u8) {
        let total = self.game_secs as u32;
        (((total / 3600) % 24) as u8, ((total / 60) % 60) as u8)
    }

    pub fn is_frozen(&self) -> bool {
        self.scale <= 0.0
    }

    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// Advances the server clock by `dt_ms` real milliseconds.
    pub fn advance(&mut self, dt_ms: f64) {
        if dt_ms <= 0.0 || self.scale <= 0.0 {
            return;
        }
        // At scale 1.0: 2000 real ms = 60 game secs -> 0.03 game secs per real ms.
        let delta_game_secs = (dt_ms / BASE_MS_PER_GAME_MIN) * 60.0 * self.scale;
        self.game_secs = (self.game_secs + delta_game_secs).rem_euclid(86_400.0);
        // Subtle wind direction drift so clouds stay synchronized across all clients.
        self.wind_dir = (self.wind_dir + (dt_ms as f32) * 1.0e-6).rem_euclid(std::f32::consts::TAU);
    }

    pub fn tick_snapshot(&self, server_tick: u32) -> WorldTick {
        let total = self.game_secs as u32;
        let clock_hour = ((total / 3600) % 24) as u8;
        let clock_min = ((total / 60) % 60) as u8;
        let clock_sec = (total % 60) as u8;
        WorldTick {
            server_tick,
            clock_hour,
            clock_min,
            clock_sec,
            weather_hash: self.weather_hash,
            wind_speed: self.wind_speed,
            wind_dir: self.wind_dir,
            rain: self.rain,
            snow: self.snow,
        }
    }
}

/// Parses `HH:MM` (24-hour) into `(hour, minute)`.
pub fn parse_clock_start(s: &str) -> Result<(u8, u8), String> {
    let (h, m) = s.trim().split_once(':').ok_or_else(|| format!("expected HH:MM, got '{s}'"))?;
    let hour: u8 = h.parse().map_err(|_| format!("invalid hour in '{s}'"))?;
    let min: u8 = m.parse().map_err(|_| format!("invalid minute in '{s}'"))?;
    if hour >= 24 || min >= 60 {
        return Err(format!("clock out of range: '{s}'"));
    }
    Ok((hour, min))
}

/// Maps a friendly weather preset name (or `0x...` hex hash) to `(hash, wind_speed, rain, snow)`.
pub fn weather_preset(name: &str) -> (u32, f32, f32, f32) {
    let trimmed = name.trim();
    if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X"))
        && let Ok(h) = u32::from_str_radix(hex, 16)
    {
        let (wind_speed, rain, snow) = sky_for_weather_hash(h);
        return (h, wind_speed, rain, snow);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "extrasunny" | "sunny" => (joaat("EXTRASUNNY"), 2.0, 0.0, 0.0),
        "clouds" | "cloudy" => (joaat("CLOUDS"), 4.5, 0.0, 0.0),
        "overcast" => (joaat("OVERCAST"), 6.0, 0.0, 0.0),
        "rain" => (joaat("RAIN"), 8.5, 0.75, 0.0),
        "thunder" | "storm" => (joaat("THUNDER"), 14.0, 1.0, 0.0),
        "foggy" | "fog" => (joaat("FOGGY"), 2.5, 0.0, 0.0),
        "snow" => (joaat("SNOW"), 5.0, 0.0, 0.8),
        _ => (joaat("CLEAR"), 3.0, 0.0, 0.0),
    }
}

/// Derives sensible `(wind_speed, rain, snow)` for a weather hash.
pub fn sky_for_weather_hash(hash: u32) -> (f32, f32, f32) {
    if hash == joaat("EXTRASUNNY") {
        (2.0, 0.0, 0.0)
    } else if hash == joaat("CLEAR") {
        (3.0, 0.0, 0.0)
    } else if hash == joaat("CLOUDS") {
        (4.5, 0.0, 0.0)
    } else if hash == joaat("OVERCAST") {
        (6.0, 0.0, 0.0)
    } else if hash == joaat("RAIN") {
        (8.5, 0.75, 0.0)
    } else if hash == joaat("THUNDER") {
        (14.0, 1.0, 0.0)
    } else if hash == joaat("FOGGY") {
        (2.5, 0.0, 0.0)
    } else if hash == joaat("SNOW") {
        (5.0, 0.0, 0.8)
    } else {
        (3.5, 0.0, 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_advances_independently_and_wraps_at_midnight() {
        assert_eq!(parse_clock_start("12:30"), Ok((12, 30)));
        assert!(parse_clock_start("25:00").is_err());
        let mut c = AuthoritativeClock::new(23, 59, 1.0, "clear");
        c.advance(2000.0); // +1 game minute -> 00:00
        let t = c.tick_snapshot(10);
        assert_eq!((t.clock_hour, t.clock_min, t.clock_sec), (0, 0, 0));
        assert_eq!(t.weather_hash, joaat("CLEAR"));
    }

    #[test]
    fn admin_overrides_update_clock_freeze_and_weather_hash() {
        let mut c = AuthoritativeClock::new(12, 0, 1.0, "clear");
        c.set_time(19, 30);
        c.set_frozen(true);
        c.set_weather_hash(joaat("RAIN"));
        assert!(c.is_frozen());
        c.advance(60_000.0); // frozen: time does not move
        let t = c.tick_snapshot(1);
        assert_eq!((t.clock_hour, t.clock_min), (19, 30));
        assert_eq!(t.weather_hash, joaat("RAIN"));
        assert!(t.rain > 0.5);
        c.set_frozen(false);
        assert!(!c.is_frozen());
        c.advance(2000.0);
        assert_eq!(c.hour_min(), (19, 31));
    }

    #[test]
    fn weather_presets_and_hex_hashes_parse() {
        let (h_rain, _, rain, _) = weather_preset("rain");
        assert_eq!(h_rain, joaat("RAIN"));
        assert!(rain > 0.5);
        let (h_hex, _, _, _) = weather_preset("0x1234abcd");
        assert_eq!(h_hex, 0x1234_abcd);
        let rain_hex = format!("0x{:08x}", joaat("RAIN"));
        let (h_rain_hex, wind, rain_from_hex, _) = weather_preset(&rain_hex);
        assert_eq!(h_rain_hex, joaat("RAIN"));
        assert!(wind > 5.0 && rain_from_hex > 0.5, "known hex weather hash must restore sky params");
    }
}
