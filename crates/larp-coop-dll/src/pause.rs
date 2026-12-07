//! The game paused (its pause menu open), as pure logic.
//!
//! While the title is paused its script thread stops, so no new sample of the
//! local player is taken; the DLL's own worker thread goes on publishing a
//! heartbeat every 500 ms. A player who was in the world, with the DLL riding
//! the script thread, whose samples stopped for [`PAUSE_AFTER_MS`], is
//! **paused**, not gone ([`idle_publish`]): they stay valid, frozen where they
//! were (no speed, standing, nothing under way: no jump, climb, aim or fight),
//! with the `PAUSED` pose bit and a clock that moves on, so the other games
//! keep their stand-in and blip, still. When the script thread runs again its
//! next sample replaces all of it. A player never sampled, or a DLL that no
//! longer rides (stopped, not attached), is not valid any more, as before;
//! and if the game itself goes, the heartbeat stops and the bridge drops the
//! player as it always did.

use coop_ipc::{AttachState, GameToBridge};

use crate::stance::{self, pose};

/// Samples stopped this long (ms): paused (or gone, see [`idle_publish`]).
pub const PAUSE_AFTER_MS: f64 = 1500.0;

/// The pose bits of a move or a fight under way, cleared while paused.
pub const UNDER_WAY: u16 = pose::AIMING | pose::MELEE | pose::CLIMBING | pose::VAULTING | pose::DIVING;

/// What the worker publishes about the local player while it waits: `now`
/// and `sampled_ms` (the last sample, 0 never) on the DLL's clock;
/// `riding`: the DLL still rides the script thread.
pub fn idle_publish(s: &mut GameToBridge, now: f64, sampled_ms: f64, riding: bool) {
    if now - sampled_ms <= PAUSE_AFTER_MS {
        return;
    }
    let attached = s.attach_state == AttachState::Attached as u32;
    if attached && riding && sampled_ms > 0.0 && s.local_valid != 0 {
        freeze(s, now);
    } else {
        s.local_valid = 0;
        s.world_valid = 0;
    }
}

/// The local player frozen where they were, paused, their clock at `now`.
pub fn freeze(s: &mut GameToBridge, now: f64) {
    let l = &mut s.local;
    l.velocity = [0.0; 3];
    l.vehicle.velocity = [0.0; 3];
    l.gait = 0;
    l.flags &= !(stance::JUMPING | stance::IN_AIR);
    l.pose_flags = (l.pose_flags & !UNDER_WAY) | pose::PAUSED;
    l.aim_at = [0.0; 3];
    // A clock that moves on: every game takes each paused state as a new one.
    l.time_ms = (now as u32).max(l.time_ms);
}

/// Whether a player's pose says their game is paused.
pub fn paused(pose_flags: u16) -> bool {
    pose_flags & pose::PAUSED != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playing() -> GameToBridge {
        let mut s = GameToBridge { attach_state: AttachState::Attached as u32, local_valid: 1, world_valid: 1, ..GameToBridge::default() };
        s.local.time_ms = 10_000;
        s.local.position = [100.0, 200.0, 30.0];
        s.local.velocity = [5.0, 0.0, 0.0];
        s.local.vehicle.velocity = [9.0, 0.0, 0.0];
        s.local.gait = 3;
        s.local.flags = stance::JUMPING | stance::IN_AIR;
        s.local.pose_flags = pose::AIMING | pose::MELEE | pose::CLIMBING | pose::DUCKING | pose::IN_MISSION;
        s.local.aim_at = [1.0, 2.0, 3.0];
        s.local.weapon = 0x1234;
        s
    }

    #[test]
    fn a_paused_game_keeps_its_player_valid_frozen_and_marked() {
        let mut s = playing();
        // Samples stopped for less than PAUSE_AFTER_MS: nothing changes.
        idle_publish(&mut s, 10_000.0 + PAUSE_AFTER_MS, 10_000.0, true);
        assert_eq!(s, playing());
        // Past it: paused, never invalid.
        idle_publish(&mut s, 12_000.0, 10_000.0, true);
        assert_eq!((s.local_valid, s.world_valid), (1, 1), "still in the session");
        assert_eq!(s.local.position, [100.0, 200.0, 30.0], "where they were");
        assert_eq!((s.local.velocity, s.local.vehicle.velocity, s.local.gait), ([0.0; 3], [0.0; 3], 0), "still");
        assert_eq!(s.local.flags & (stance::JUMPING | stance::IN_AIR), 0, "no jump under way");
        assert_eq!(s.local.pose_flags, pose::DUCKING | pose::IN_MISSION | pose::PAUSED, "no aim, fight or climb; the rest kept");
        assert_eq!((s.local.aim_at, s.local.weapon), ([0.0; 3], 0x1234));
        assert!(paused(s.local.pose_flags));
        // The clock moves on with each publish (a new state every time), never back.
        assert_eq!(s.local.time_ms, 12_000);
        idle_publish(&mut s, 12_500.0, 10_000.0, true);
        assert_eq!(s.local.time_ms, 12_500);
        freeze(&mut s, 5.0);
        assert_eq!(s.local.time_ms, 12_500);
        // The script thread runs again: its sample replaces all of it.
        let fresh = playing();
        s.local = fresh.local;
        assert!(!paused(s.local.pose_flags));
    }

    #[test]
    fn a_player_never_sampled_or_a_dll_that_no_longer_rides_is_not_valid() {
        for (riding, sampled, attach) in [(false, 10_000.0, AttachState::Attached), (true, 0.0, AttachState::Attached), (true, 10_000.0, AttachState::Stopped)] {
            let mut s = playing();
            s.attach_state = attach as u32;
            idle_publish(&mut s, 20_000.0, sampled, riding);
            assert_eq!((s.local_valid, s.world_valid), (0, 0), "riding {riding}, sampled {sampled}, {attach:?}");
            assert!(!paused(s.local.pose_flags));
        }
        // Already invalid (out of the world: the menu, a loading screen): stays so.
        let mut s = GameToBridge { local_valid: 0, ..playing() };
        idle_publish(&mut s, 20_000.0, 10_000.0, true);
        assert_eq!(s.local_valid, 0);
        assert!(!paused(s.local.pose_flags));
    }
}
