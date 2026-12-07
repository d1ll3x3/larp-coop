//! Pause-menu persistence as pure logic (v2).
//!
//! When the local game opens its pause menu, the script thread stops ticking;
//! the DLL worker keeps publishing heartbeats and marks the frozen player with
//! `pflag::PAUSED` after [`PAUSE_AFTER_MS`] so remote peers keep their stand-in
//! and blip visible instead of despawning them.

use coop_ipc::{AttachState, LocalSnapshot};
use coop_proto::pflag;

/// Samples stopped this long (ms): paused (or invalid if not riding).
pub const PAUSE_AFTER_MS: f64 = 1500.0;

/// Transient action bits cleared while paused.
pub const UNDER_WAY: u16 = pflag::AIM | pflag::SPRINT | pflag::JUMPING | pflag::FALLING;

pub fn idle_publish(s: &mut LocalSnapshot, attach: AttachState, now: f64, sampled_ms: f64, riding: bool) {
    if now - sampled_ms <= PAUSE_AFTER_MS {
        return;
    }
    if attach == AttachState::Attached && riding && sampled_ms > 0.0 && s.valid != 0 {
        freeze(s, now);
    } else {
        s.valid = 0;
    }
}

pub fn freeze(s: &mut LocalSnapshot, now: f64) {
    s.vel = [0.0; 3];
    s.move_speed = 0.0;
    s.flags = (s.flags & !UNDER_WAY) | pflag::PAUSED;
    s.aim_at = [0.0; 3];
    s.time_ms = (now as u32).max(s.time_ms);
}

pub fn paused(flags: u16) -> bool {
    flags & pflag::PAUSED != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playing() -> LocalSnapshot {
        LocalSnapshot {
            valid: 1,
            time_ms: 10_000,
            pos: [100.0, 200.0, 30.0],
            vel: [5.0, 0.0, 0.0],
            move_speed: 5.0,
            flags: pflag::AIM | pflag::SPRINT | pflag::CROUCH | pflag::IN_MISSION,
            aim_at: [1.0, 2.0, 3.0],
            ..LocalSnapshot::default()
        }
    }

    #[test]
    fn paused_game_keeps_player_valid_frozen_and_marked() {
        let mut s = playing();
        idle_publish(&mut s, AttachState::Attached, 10_000.0 + PAUSE_AFTER_MS, 10_000.0, true);
        assert_eq!(s, playing());

        idle_publish(&mut s, AttachState::Attached, 12_000.0, 10_000.0, true);
        assert_eq!(s.valid, 1);
        assert_eq!(s.pos, [100.0, 200.0, 30.0]);
        assert_eq!(s.vel, [0.0; 3]);
        assert_eq!(s.move_speed, 0.0);
        assert_eq!(s.flags, pflag::CROUCH | pflag::IN_MISSION | pflag::PAUSED);
        assert!(paused(s.flags));
        assert_eq!(s.time_ms, 12_000);
    }

    #[test]
    fn stopped_or_unsampled_game_becomes_invalid() {
        for (riding, sampled, attach) in [
            (false, 10_000.0, AttachState::Attached),
            (true, 0.0, AttachState::Attached),
            (true, 10_000.0, AttachState::Stopped),
        ] {
            let mut s = playing();
            idle_publish(&mut s, attach, 20_000.0, sampled, riding);
            assert_eq!(s.valid, 0);
        }
    }
}
