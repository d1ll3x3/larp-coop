//! A remote player's moves, mirrored by their stand-in, as pure logic.
//!
//! Of the moves `PlayerSnapshot::flags` carries (jumping, in the air,
//! swimming, ragdoll), the stand-in copies the jump as it starts: only while
//! it is within [`NEAR_M`] of the player and no other move plays, so wrong or
//! hostile flags cannot make it twitch. While a move plays ([`JUMP_MS`]),
//! walking orders wait ([`StanceStep::hold`]): a "go straight" order given
//! mid-air would cancel the jump. A second after a jump, a fall or a ragdoll
//! ends ([`SETTLE_MS`]), the stand-in's level is checked ([`off_level`]):
//! left below the ledge they jumped onto, or up where they fell from, it is
//! put beside them.
//!
//! The pose bits ([`pose`]) add crouching, climbing, vaulting and diving: a
//! climb or vault is copied as it starts (`TASK_CLIMB`, the walk held
//! [`CLIMB_MS`]); while the player crouches standing still, or is down, the
//! stand-in crouches (`TASK_DUCK` for [`DUCK_MS`], ordered again every
//! [`DUCK_EVERY_MS`]) and is given no walking orders; a dive is a move whose
//! end is followed by the level check.
//!
//! Only commands whose argument layout was read in build 1.0.2.1 are used by
//! the game side (`TASK_JUMP` and `TASK_CLIMB` take the entity alone,
//! `TASK_DUCK` the entity and a duration); ragdolls and cover are not
//! mirrored: no verified command for them.
//!
//! Adapted from an earlier GPL-3.0-or-later co-op implementation.

use crate::walk::Vec3;

/// `PlayerState` flags, repeated (the DLL does not link the protocol crate).
pub const JUMPING: u16 = 1 << 1;
pub const IN_AIR: u16 = 1 << 2;
pub const RAGDOLL: u16 = 1 << 4;
/// The flags that are moves: their end is followed by a level check.
pub const MOVES: u16 = JUMPING | IN_AIR | RAGDOLL;

/// `PlayerState` pose bits (`coop_proto::pose`), repeated.
pub mod pose {
    pub const DUCKING: u16 = 1 << 0;
    pub const CLIMBING: u16 = 1 << 1;
    pub const VAULTING: u16 = 1 << 2;
    pub const DIVING: u16 = 1 << 3;
    pub const AIMING: u16 = 1 << 4;
    pub const DOWNED: u16 = 1 << 5;
    pub const IN_MISSION: u16 = 1 << 6;
    pub const IN_CUTSCENE: u16 = 1 << 7;
    /// Fighting hand to hand (protocol version 3).
    pub const MELEE: u16 = 1 << 8;
    /// The game is paused (protocol version 4).
    pub const PAUSED: u16 = 1 << 9;
    /// The pose bits that are moves: their end is followed by a level check.
    pub const MOVES: u16 = CLIMBING | VAULTING | DIVING;
}

/// How long a climb or vault plays before walking orders are given again (ms).
pub const CLIMB_MS: f64 = 1200.0;
/// A crouch order lasts this long (ms)...
pub const DUCK_MS: i32 = 1500;
/// ...and is given again this often while the player stays crouched (ms).
pub const DUCK_EVERY_MS: f64 = 1000.0;

/// How long a jump plays before walking orders are given again (ms).
pub const JUMP_MS: f64 = 800.0;
/// After a move ends: then see whether the stand-in made their level (ms).
pub const SETTLE_MS: f64 = 1000.0;
/// Not looked at for this long (in a vehicle, gone): the pose then only sets the start (ms).
pub const BREAK_MS: f64 = 1000.0;
/// A move is copied only by a stand-in this near the player (m).
pub const NEAR_M: f32 = 3.5;
/// Off their level: more than this above or below them (m)...
pub const LEVEL_DZ_M: f32 = 1.5;
/// ...while nearly under or over them (m, on the map; farther off, the walk catches it up).
pub const LEVEL_WITHIN_M: f32 = 6.0;

/// What the stand-in does this tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StanceStep {
    /// Jump, once.
    pub jump: bool,
    /// A move ended a second ago: put it beside them if it is on another level.
    pub check_level: bool,
    /// A move plays, or the stand-in crouches: no walking orders.
    pub hold: bool,
    /// Climb (or vault), once.
    pub climb: bool,
    /// Crouch ([`DUCK_MS`]).
    pub duck: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StanceTracker {
    last: u16,
    last_pose: u16,
    last_ms: f64,
    hold_until: f64,
    check_at: Option<f64>,
    ducked_ms: f64,
}

impl Default for StanceTracker {
    fn default() -> StanceTracker {
        StanceTracker { last: 0, last_pose: 0, last_ms: f64::MIN, hold_until: f64::MIN, check_at: None, ducked_ms: f64::MIN }
    }
}

impl StanceTracker {
    /// `flags`: the player's now; `near`: the stand-in is within [`NEAR_M`] of them.
    pub fn update(&mut self, flags: u16, near: bool, now: f64) -> StanceStep {
        self.update_posed(flags, 0, near, false, now)
    }

    /// [`StanceTracker::update`] with the player's pose bits; `still`: the
    /// player stands still (a crouch is copied only then).
    pub fn update_posed(&mut self, flags: u16, pose_bits: u16, near: bool, still: bool, now: f64) -> StanceStep {
        let flags = flags & MOVES;
        let moving_pose = pose_bits & pose::MOVES;
        if now - self.last_ms > BREAK_MS {
            // After a break, a move under way is where things start, not a new one.
            self.last = flags;
            self.last_pose = moving_pose;
            self.hold_until = f64::MIN;
            self.check_at = None;
            self.ducked_ms = f64::MIN;
        }
        let rose = flags & !self.last;
        let fell = self.last & !flags;
        let pose_rose = moving_pose & !self.last_pose;
        let pose_fell = self.last_pose & !moving_pose;
        self.last = flags;
        self.last_pose = moving_pose;
        self.last_ms = now;
        let mut step = StanceStep::default();
        if rose & JUMPING != 0 && near && now >= self.hold_until {
            step.jump = true;
            self.hold_until = now + JUMP_MS;
        }
        if pose_rose & (pose::CLIMBING | pose::VAULTING) != 0 && near && now >= self.hold_until {
            step.climb = true;
            self.hold_until = now + CLIMB_MS;
        }
        if fell != 0 || pose_fell != 0 {
            self.check_at = Some(now + SETTLE_MS);
        }
        if flags == 0
            && moving_pose == 0
            && let Some(at) = self.check_at
            && now >= at
        {
            step.check_level = true;
            self.check_at = None;
        }
        let crouch = near && (pose_bits & pose::DOWNED != 0 || (pose_bits & pose::DUCKING != 0 && still));
        if crouch {
            if now - self.ducked_ms >= DUCK_EVERY_MS {
                step.duck = true;
                self.ducked_ms = now;
            }
        } else {
            self.ducked_ms = f64::MIN;
        }
        step.hold = now < self.hold_until || crouch;
        step
    }

    /// Forgets everything (the stand-in was made anew, or put elsewhere).
    pub fn reset(&mut self) {
        *self = StanceTracker::default();
    }
}

/// What a stand-in is doing, as the title says, before it is given a jump or
/// a climb (`TASK_JUMP`, `TASK_CLIMB`): an order on top of a move under way
/// makes the title take another task from a pool it never gives back in time
/// (a climb order on a full pool stops the game).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MoveGuard {
    pub dead: bool,
    /// Sitting in a vehicle.
    pub seated: bool,
    pub climbing: bool,
    pub vaulting: bool,
    pub jumping: bool,
    pub falling: bool,
    pub ragdoll: bool,
}

/// Whether a stand-in may be given a jump or a climb now: alive, on foot, and
/// no move under way.
pub fn may_take_move(g: &MoveGuard) -> bool {
    !(g.dead || g.seated || g.climbing || g.vaulting || g.jumping || g.falling || g.ragdoll)
}

/// Whether the stand-in at `stand_in` was left on another level than the
/// player at `them`: more than [`LEVEL_DZ_M`] above or below, within
/// [`LEVEL_WITHIN_M`] on the map.
pub fn off_level(stand_in: Vec3, them: Vec3) -> bool {
    let (dx, dy) = (them[0] - stand_in[0], them[1] - stand_in[1]);
    (them[2] - stand_in[2]).abs() > LEVEL_DZ_M && dx * dx + dy * dy < LEVEL_WITHIN_M * LEVEL_WITHIN_M
}

/// Whether the stand-in at `here` is near enough the player at `them` to copy their moves.
pub fn near(here: Vec3, them: Vec3) -> bool {
    crate::walk::far(here, them) < NEAR_M
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `flags` every 33 ms from `from` to `to` (ms); the steps seen.
    fn run(t: &mut StanceTracker, flags: u16, near: bool, from: f64, to: f64) -> Vec<(f64, StanceStep)> {
        let mut out = Vec::new();
        let mut now = from;
        while now < to {
            out.push((now, t.update(flags, near, now)));
            now += 33.0;
        }
        out
    }

    #[test]
    fn a_jump_is_copied_once_and_holds_the_walk_for_800_ms() {
        let mut t = StanceTracker::default();
        run(&mut t, 0, true, 0.0, 500.0);
        let steps = run(&mut t, JUMPING, true, 500.0, 1100.0);
        assert!(steps[0].1.jump && steps[0].1.hold, "rising edge: jump and hold");
        assert!(steps[1..].iter().all(|(_, s)| !s.jump), "once per jump");
        // Still flagged as jumping and then in the air: held until 800 ms after the start.
        let steps = run(&mut t, IN_AIR, true, 1100.0, 1400.0);
        assert!(steps.iter().all(|(now, s)| s.hold == (*now < 500.0 + JUMP_MS)));
        assert!(steps.iter().all(|(_, s)| !s.jump), "falling is no jump");
    }

    #[test]
    fn a_far_stand_in_or_one_mid_move_does_not_jump() {
        let mut t = StanceTracker::default();
        run(&mut t, 0, false, 0.0, 200.0);
        let steps = run(&mut t, JUMPING, false, 200.0, 400.0);
        assert!(steps.iter().all(|(_, s)| !s.jump && !s.hold), "far: walked, not jumped");
        // A second jump while the first still holds is not copied.
        let mut t = StanceTracker::default();
        run(&mut t, 0, true, 0.0, 100.0);
        assert!(t.update(JUMPING, true, 100.0).jump);
        assert!(!t.update(0, true, 300.0).jump);
        assert!(!t.update(JUMPING, true, 400.0).jump, "still holding the first");
        assert!(!t.update(0, true, 1000.0).jump);
        assert!(t.update(JUMPING, true, 1100.0).jump, "after the hold: a new jump");
    }

    #[test]
    fn the_level_is_checked_a_second_after_a_move_ends() {
        let mut t = StanceTracker::default();
        run(&mut t, 0, true, 0.0, 100.0);
        run(&mut t, JUMPING | IN_AIR, true, 100.0, 700.0);
        let steps = run(&mut t, 0, true, 700.0, 2000.0);
        let checks: Vec<f64> = steps.iter().filter(|(_, s)| s.check_level).map(|(now, _)| *now).collect();
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert!(checks[0] >= 700.0 + SETTLE_MS && checks[0] < 700.0 + SETTLE_MS + 34.0);
        // A ragdoll that ends is followed by a check too; swimming is no move.
        let mut t = StanceTracker::default();
        run(&mut t, RAGDOLL, true, 0.0, 300.0);
        assert!(run(&mut t, 0, true, 300.0, 1500.0).iter().any(|(_, s)| s.check_level));
        let mut t = StanceTracker::default();
        run(&mut t, 1 << 3, true, 0.0, 300.0);
        assert!(run(&mut t, 0, true, 300.0, 1500.0).iter().all(|(_, s)| !s.check_level && !s.jump));
        // Another move before the check: the check waits for that one to end.
        let mut t = StanceTracker::default();
        run(&mut t, JUMPING, true, 0.0, 300.0);
        run(&mut t, 0, true, 300.0, 900.0);
        assert!(run(&mut t, IN_AIR, true, 900.0, 1500.0).iter().all(|(_, s)| !s.check_level), "none mid-fall");
        let steps = run(&mut t, 0, true, 1500.0, 2600.0);
        let first = steps.iter().find(|(_, s)| s.check_level).map(|(now, _)| *now);
        assert!(first.is_some_and(|at| at >= 1500.0 + SETTLE_MS), "{first:?}");
    }

    #[test]
    fn after_a_break_a_move_under_way_is_not_a_new_one() {
        let mut t = StanceTracker::default();
        run(&mut t, 0, true, 0.0, 100.0);
        // Not looked at for 2 s (in a vehicle); back with the player mid-jump.
        let s = t.update(JUMPING, true, 2100.0);
        assert!(!s.jump && !s.hold);
        t.reset();
        assert_eq!(t, StanceTracker::default());
    }

    /// Feeds `flags`/`pose` every 33 ms from `from` to `to` (ms); the steps seen.
    fn run_posed(t: &mut StanceTracker, pose_bits: u16, still: bool, from: f64, to: f64) -> Vec<(f64, StanceStep)> {
        let mut out = Vec::new();
        let mut now = from;
        while now < to {
            out.push((now, t.update_posed(0, pose_bits, true, still, now)));
            now += 33.0;
        }
        out
    }

    #[test]
    fn a_climb_or_vault_is_copied_once_and_holds_the_walk() {
        let mut t = StanceTracker::default();
        run_posed(&mut t, 0, false, 0.0, 300.0);
        let steps = run_posed(&mut t, pose::CLIMBING, false, 300.0, 1300.0);
        assert!(steps[0].1.climb && steps[0].1.hold);
        assert_eq!(steps.iter().filter(|(_, s)| s.climb).count(), 1);
        assert!(steps.iter().all(|(now, s)| s.hold == (*now < 300.0 + CLIMB_MS)));
        // A vault right after, while the climb still holds: not copied.
        let steps = run_posed(&mut t, pose::VAULTING, false, 1300.0, 1400.0);
        assert!(steps.iter().all(|(_, s)| !s.climb));
        // Its end is followed by a level check, as a jump's.
        let steps = run_posed(&mut t, 0, false, 1400.0, 3000.0);
        assert_eq!(steps.iter().filter(|(_, s)| s.check_level).count(), 1);
        // A far stand-in never climbs.
        let mut t = StanceTracker::default();
        assert!(!t.update_posed(0, pose::VAULTING, false, false, 0.0).climb);
        assert!(!t.update_posed(0, pose::VAULTING, false, false, 33.0).climb);
        // A dive is a move: checked after it, nothing copied.
        let mut t = StanceTracker::default();
        let steps = run_posed(&mut t, pose::DIVING, false, 0.0, 500.0);
        assert!(steps.iter().all(|(_, s)| !s.climb && !s.jump && !s.hold));
        assert!(run_posed(&mut t, 0, false, 500.0, 2000.0).iter().any(|(_, s)| s.check_level));
    }

    #[test]
    fn a_still_crouch_or_a_downed_player_is_copied_every_second() {
        let mut t = StanceTracker::default();
        let steps = run_posed(&mut t, pose::DUCKING, true, 0.0, 2500.0);
        let ducks: Vec<f64> = steps.iter().filter(|(_, s)| s.duck).map(|(now, _)| *now).collect();
        assert_eq!(ducks.len(), 3, "{ducks:?}");
        assert!(ducks[1] - ducks[0] >= DUCK_EVERY_MS && ducks[1] - ducks[0] < DUCK_EVERY_MS + 34.0);
        assert!(steps.iter().all(|(_, s)| s.hold), "no walking orders while crouched");
        // Crouch-walking: walked upright (no verified crouch-walk), no hold.
        let steps = run_posed(&mut t, pose::DUCKING, false, 2500.0, 3500.0);
        assert!(steps.iter().all(|(_, s)| !s.duck && !s.hold));
        // Standing up again ends it at once.
        let s = t.update_posed(0, 0, true, true, 3600.0);
        assert!(!s.duck && !s.hold);
        // Down: crouched whatever the speed (they are held in place).
        let steps = run_posed(&mut t, pose::DOWNED, false, 3700.0, 4800.0);
        assert_eq!(steps.iter().filter(|(_, s)| s.duck).count(), 2);
        // Aiming alone is no move and no crouch.
        let mut t = StanceTracker::default();
        assert!(run_posed(&mut t, pose::AIMING, true, 0.0, 2000.0).iter().all(|(_, s)| *s == StanceStep::default()));
        assert_eq!(pose::MOVES, pose::CLIMBING | pose::VAULTING | pose::DIVING);
    }

    #[test]
    fn left_on_another_level_only_when_nearly_under_or_over_them() {
        assert!(off_level([0.0, 0.0, 10.0], [1.0, 1.0, 13.0]), "below the ledge they jumped onto");
        assert!(off_level([0.0, 0.0, 13.0], [2.0, 0.0, 10.0]), "up where they fell from");
        assert!(!off_level([0.0, 0.0, 10.0], [1.0, 1.0, 11.0]), "a step");
        assert!(!off_level([0.0, 0.0, 10.0], [7.0, 0.0, 20.0]), "farther off: the walk catches it up");
        assert!(near([0.0; 3], [3.0, 1.0, 0.0]));
        assert!(!near([0.0; 3], [3.0, 2.0, 0.0]));
    }

    #[test]
    fn a_jump_or_climb_is_never_ordered_on_top_of_a_move_under_way() {
        assert!(may_take_move(&MoveGuard::default()));
        for g in [
            MoveGuard { dead: true, ..MoveGuard::default() },
            MoveGuard { seated: true, ..MoveGuard::default() },
            MoveGuard { climbing: true, ..MoveGuard::default() },
            MoveGuard { vaulting: true, ..MoveGuard::default() },
            MoveGuard { jumping: true, ..MoveGuard::default() },
            MoveGuard { falling: true, ..MoveGuard::default() },
            MoveGuard { ragdoll: true, ..MoveGuard::default() },
        ] {
            assert!(!may_take_move(&g), "{g:?}");
        }
    }
}
