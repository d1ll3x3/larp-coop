//! Pause-menu persistence as pure logic (v2).
//!
//! When the local game opens its pause menu, the script thread stops ticking;
//! the DLL worker keeps publishing heartbeats and marks the frozen player with
//! `pflag::PAUSED` after [`PAUSE_AFTER_MS`] so remote peers keep their stand-in
//! and blip visible instead of despawning them.
//!
//! In a live multiplayer session ([`MpUnpause`]) the DLL keeps the game itself
//! unpaused under its menus, so the simulation (and the script thread) runs on
//! and `pflag::PAUSED` only appears if the title stops the scripts anyway.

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

/// Whether a live multiplayer session runs (connected, settled, given a player id):
/// the title's single-player pause must never freeze the local simulation then,
/// because the other players keep moving (the world runs on under the menus).
pub fn live_multiplayer(server_connected: bool, world_settled: bool, local_id: u8) -> bool {
    server_connected && world_settled && local_id != 0
}

/// Whether `fwTimer::StartUserPause(mask)` should return a null handle (`0`) so
/// the title's pause, map, settings, or focus-loss UI opens without freezing the
/// background 3D simulation (`mask == 1` is UI/menu/focus user pause; `mask == 2`
/// is reserved for engine/device suspend and always passes through).
pub fn suppress_user_pause(mask: u8, mp_live: bool) -> bool {
    mp_live && mask == 1
}

/// `fwTimer` time-scale combine modes (`Site::SetTimeScaleCombineMode`):
/// `0` takes the minimum across all 7 slots (weapon/radio wheel slow-mo wins),
/// `1` takes the maximum across all 7 slots (real-time `1.0` wins in co-op).
pub const TIME_SCALE_COMBINE_MIN: u32 = 0;
pub const TIME_SCALE_COMBINE_MAX: u32 = 1;

/// Pure mode selector for `Site::SetTimeScaleCombineMode`: `1` (MAX, no wheel
/// slow-motion) while live co-op gameplay runs, `0` (MIN, normal SP slow-mo)
/// otherwise.
pub fn time_scale_combine_mode(no_slow_mo: bool) -> u32 {
    if no_slow_mo { TIME_SCALE_COMBINE_MAX } else { TIME_SCALE_COMBINE_MIN }
}

/// Tracks whether live multiplayer has switched `fwTimer` to real-time MAX
/// time-scale combination so opening the weapon/radio wheel never desyncs
/// co-op players, and restores MIN mode once multiplayer ends.
#[derive(Debug, Default)]
pub struct MpTimeScale {
    active: bool,
}

impl MpTimeScale {
    /// Returns `Some(true)` on transition to real-time MAX mode, `Some(false)`
    /// on transition back to single-player MIN mode, or `None` if unchanged.
    pub fn step(&mut self, want_real_time: bool) -> Option<bool> {
        if want_real_time == self.active {
            return None;
        }
        self.active = want_real_time;
        Some(want_real_time)
    }

    pub fn active(&self) -> bool {
        self.active
    }

    /// Ends real-time mode immediately (teardown); returns `true` if active.
    pub fn release(&mut self) -> bool {
        std::mem::take(&mut self.active)
    }
}

/// The most scripts remembered as made unpausable (to give pausing back later).
pub const MAX_UNPAUSABLE_SCRIPTS: usize = 64;

/// What [`MpUnpause::step`] asks of the script thread this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpUnpauseStep {
    /// Live multiplayer: keep the game unpaused (`first` the tick it began).
    Hold { first: bool },
    /// The session ended: unpause once more and give pausing back.
    Release,
    /// Single-player pause behaves as the title made it.
    Idle,
}

/// Keeps the game running under its pause/map/settings menus while in a live
/// multiplayer session, and gives single-player pause back afterwards.
#[derive(Debug, Default)]
pub struct MpUnpause {
    held: bool,
    /// Scripts made unpausable while held (by script number), each given pausing
    /// back the next time the DLL runs on it after the session ends.
    scripts: Vec<u32>,
}

impl MpUnpause {
    pub fn step(&mut self, live: bool) -> MpUnpauseStep {
        match (live, self.held) {
            (true, held) => {
                self.held = true;
                MpUnpauseStep::Hold { first: !held }
            }
            (false, true) => {
                self.held = false;
                MpUnpauseStep::Release
            }
            (false, false) => MpUnpauseStep::Idle,
        }
    }

    pub fn held(&self) -> bool {
        self.held
    }

    /// Ends the hold at once (teardown); `true` if it was held.
    pub fn release(&mut self) -> bool {
        std::mem::take(&mut self.held)
    }

    /// Remembers that `script` was made unpausable; `false` if already remembered
    /// (or the list is full: that script is still made unpausable, only not given back).
    pub fn mark_script(&mut self, script: u32) -> bool {
        if self.scripts.contains(&script) || self.scripts.len() >= MAX_UNPAUSABLE_SCRIPTS {
            return false;
        }
        self.scripts.push(script);
        true
    }

    /// Whether `script` must be given pausing back now (it is then forgotten).
    pub fn restore_script(&mut self, script: u32) -> bool {
        if self.held {
            return false;
        }
        match self.scripts.iter().position(|s| *s == script) {
            Some(i) => {
                self.scripts.swap_remove(i);
                true
            }
            None => false,
        }
    }

    pub fn scripts_to_restore(&self) -> usize {
        self.scripts.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiplayer_keeps_the_world_running_and_gives_pause_back_after() {
        assert!(live_multiplayer(true, true, 2));
        assert!(!live_multiplayer(true, true, 0), "no player id yet");
        assert!(!live_multiplayer(false, true, 2), "disconnected: single-player pause");
        assert!(!live_multiplayer(true, false, 2), "still loading");
        assert!(suppress_user_pause(1, true), "UI/menu user pause (mask 1) suppressed in live multiplayer");
        assert!(!suppress_user_pause(2, true), "device/system pause (mask 2) never suppressed");
        assert!(!suppress_user_pause(1, false), "single-player keeps normal user pause");

        let mut mp = MpUnpause::default();
        assert_eq!(mp.step(false), MpUnpauseStep::Idle);
        assert_eq!(mp.step(true), MpUnpauseStep::Hold { first: true });
        assert_eq!(mp.step(true), MpUnpauseStep::Hold { first: false });
        assert!(mp.held());
        assert!(mp.mark_script(7));
        assert!(!mp.mark_script(7));
        assert!(mp.mark_script(9));
        assert!(!mp.restore_script(7), "never given back while held");
        assert_eq!(mp.step(false), MpUnpauseStep::Release);
        assert_eq!(mp.step(false), MpUnpauseStep::Idle);
        assert!(mp.restore_script(7));
        assert!(!mp.restore_script(7));
        assert_eq!(mp.scripts_to_restore(), 1);
        assert_eq!(mp.step(true), MpUnpauseStep::Hold { first: true });
        assert!(mp.release());
        assert!(!mp.release());
        for n in 100..100 + MAX_UNPAUSABLE_SCRIPTS as u32 {
            mp.mark_script(n);
        }
        assert_eq!(mp.scripts_to_restore(), MAX_UNPAUSABLE_SCRIPTS);

        assert_eq!(time_scale_combine_mode(false), TIME_SCALE_COMBINE_MIN);
        assert_eq!(time_scale_combine_mode(true), TIME_SCALE_COMBINE_MAX);
        let mut ts = MpTimeScale::default();
        assert!(!ts.active());
        assert_eq!(ts.step(false), None);
        assert_eq!(ts.step(true), Some(true));
        assert!(ts.active());
        assert_eq!(ts.step(true), None);
        assert_eq!(ts.step(false), Some(false));
        assert!(!ts.active());
        assert_eq!(ts.step(true), Some(true));
        assert!(ts.release());
        assert!(!ts.release());
    }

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
