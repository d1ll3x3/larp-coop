//! Going down instead of dying while partners can help, and reviving a
//! downed partner, as pure logic.
//!
//! With at least one partner up (in the session, neither dead nor down), the
//! local player whose health falls to [`DOWN_AT_PCT`] % of the most goes
//! down ([`DownState`]): invincible, held in place, crouched, attack and move
//! controls disabled, the pose bit `DOWNED` sent. A partner who stands within
//! [`REVIVE_RANGE_M`] of them for [`REVIVE_HOLD_MS`] revives them
//! ([`ReviveWatch`]: no key to press, nothing to conflict with); they get up
//! at half health. Every partner down too, or no revive in [`BLEED_OUT_MS`]:
//! the hold is let go and the title's own death goes ahead (a story mission
//! fails, the title respawns them). A one-shot death while a partner could
//! help is undone for at most [`BRING_BACK_MS`] (then the title's respawn goes
//! ahead: never stuck dead).
//!
//! Build 1.0.2.1 has no verified command to take player control or ragdoll a
//! person, so being down is invincibility, a frozen position, a crouch and
//! disabled controls.
//!
//! Adapted from an earlier GPL-3.0-or-later co-op implementation.

use crate::combat::joaat;
use crate::walk::{Vec3, far};

/// Down at or below this percentage of the most health.
pub const DOWN_AT_PCT: i32 = 15;
/// Health when going down: this percentage of the most (at least 1).
pub const DOWN_HEALTH_PCT: i32 = 10;
/// Health after a revive: this percentage of the most.
pub const REVIVED_HEALTH_PCT: i32 = 50;
/// Down this long without a revive: the title's own death (ms).
pub const BLEED_OUT_MS: f64 = 180_000.0;
/// A death the title dealt is undone for at most this long (ms).
pub const BRING_BACK_MS: f64 = 5000.0;
/// Between two tries at undoing a death (ms).
pub const BRING_BACK_EVERY_MS: f64 = 250.0;
/// The crouch while down is ordered again this often (ms).
pub const DOWN_DUCK_EVERY_MS: f64 = 2000.0;
/// How long one crouch order lasts (ms).
pub const DOWN_DUCK_MS: i32 = 2000;
/// A partner this near (m)...
pub const REVIVE_RANGE_M: f32 = 2.5;
/// ...for this long (ms) revives.
pub const REVIVE_HOLD_MS: f64 = 2000.0;
/// A revive sent for a partner still down after this long may be sent again (ms).
pub const REVIVE_AGAIN_MS: f64 = 4000.0;

/// The controls disabled while down (pad group 0), by the title's name hashes.
pub const DOWN_CONTROLS: [u32; 8] = [
    joaat("input_attack"),
    joaat("input_aim"),
    joaat("input_move_lr"),
    joaat("input_move_ud"),
    joaat("input_jump"),
    joaat("input_sprint"),
    joaat("input_enter"),
    joaat("input_melee_attack"),
];

/// Health as a percentage of the most (0..=100; 0 when the most is unknown).
pub fn health_pct(health: i32, max: i32) -> u8 {
    if max <= 0 {
        return 0;
    }
    (i64::from(health.max(0)) * 100 / i64::from(max)).clamp(0, 100) as u8
}

/// What the local player's game says this tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DownInput {
    pub health: i32,
    pub max_health: i32,
    pub dead: bool,
    /// In a vehicle (never put down there; waits until out).
    pub in_vehicle: bool,
    /// Partners in the session.
    pub partners: usize,
    /// Of them, up (neither dead nor down).
    pub partners_up: usize,
    /// A partner's revive arrived this tick.
    pub revived: bool,
    pub now: f64,
}

/// What to do this tick (several may be set).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DownStep {
    /// Invincible, frozen, crouched, health at [`DOWN_HEALTH_PCT`].
    pub go_down: bool,
    /// Down: disable [`DOWN_CONTROLS`] this tick.
    pub hold: bool,
    /// Down: crouch again ([`DOWN_DUCK_MS`]).
    pub duck: bool,
    /// Up again: not invincible, not frozen, health at [`REVIVED_HEALTH_PCT`], tasks cleared.
    pub get_up: bool,
    /// Let go of the hold and of the health: the title's own death.
    pub let_die: bool,
    /// Try to undo the title's death (resurrect, revive, lift its screen effect).
    pub resurrect: bool,
    /// Why, for the log (only on a change).
    pub why: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Up,
    Down { since: f64, ducked: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DownState {
    phase: Phase,
    dead_since: Option<f64>,
    tried_ms: f64,
    gave_up: bool,
    bled_out: bool,
    /// A death was undone: down at once when alive again.
    brought_back: bool,
}

impl Default for DownState {
    fn default() -> DownState {
        DownState { phase: Phase::Up, dead_since: None, tried_ms: f64::MIN, gave_up: false, bled_out: false, brought_back: false }
    }
}

impl DownState {
    pub fn is_down(&self) -> bool {
        matches!(self.phase, Phase::Down { .. })
    }

    /// How long until bleeding out (ms), while down.
    pub fn bleeds_out_in(&self, now: f64) -> Option<f64> {
        match self.phase {
            Phase::Down { since, .. } => Some((BLEED_OUT_MS - (now - since)).max(0.0)),
            Phase::Up => None,
        }
    }

    pub fn step(&mut self, i: &DownInput) -> DownStep {
        let mut out = DownStep::default();
        let can_help = i.partners_up > 0 && !self.bled_out;
        if i.dead {
            if self.is_down() {
                // Killed through the hold (another mod, a script): no longer held.
                self.phase = Phase::Up;
            }
            let since = *self.dead_since.get_or_insert(i.now);
            if can_help && !self.gave_up && i.now - since < BRING_BACK_MS {
                if i.now - self.tried_ms >= BRING_BACK_EVERY_MS {
                    self.tried_ms = i.now;
                    out.resurrect = true;
                    if since == i.now {
                        out.why = Some("the game killed the player while a partner could help: bringing them back");
                    }
                    self.brought_back = true;
                }
            } else if can_help && !self.gave_up {
                self.gave_up = true;
                self.brought_back = false;
                out.why = Some("could not bring the player back in 5 s: the game's own respawn goes ahead");
            }
            return out;
        }
        if self.dead_since.take().is_some() && !self.brought_back {
            // Alive after the title's own respawn: a fresh start.
            self.bled_out = false;
        }
        self.gave_up = false;
        match self.phase {
            Phase::Up => {
                if i.partners == 0 || i.max_health <= 0 || i.in_vehicle {
                    self.brought_back = false;
                    return out;
                }
                let low = i64::from(i.health) * 100 <= i64::from(i.max_health) * i64::from(DOWN_AT_PCT);
                if (self.brought_back || low) && can_help {
                    out.why = Some(if self.brought_back { "brought back where they fell: down" } else { "low health: down" });
                    self.brought_back = false;
                    self.phase = Phase::Down { since: i.now, ducked: i.now };
                    out.go_down = true;
                    out.hold = true;
                }
                self.brought_back = false;
            }
            Phase::Down { since, ducked } => {
                if i.partners == 0 {
                    self.phase = Phase::Up;
                    out.get_up = true;
                    out.why = Some("every partner left: up again");
                } else if i.revived {
                    self.phase = Phase::Up;
                    out.get_up = true;
                    out.why = Some("revived by a partner");
                } else if i.partners_up == 0 || i.now - since >= BLEED_OUT_MS {
                    self.bled_out = i.partners_up > 0;
                    self.phase = Phase::Up;
                    out.let_die = true;
                    out.why = Some(if i.partners_up == 0 { "every partner is down too: the game's own death goes ahead" } else { "no revive in 180 s: the game's own death goes ahead" });
                } else {
                    out.hold = true;
                    if i.now - ducked >= DOWN_DUCK_EVERY_MS {
                        out.duck = true;
                        self.phase = Phase::Down { since, ducked: i.now };
                    }
                }
            }
        }
        out
    }
}

/// A partner as the reviver sees them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Partner {
    pub player: u8,
    pub at: Vec3,
    pub downed: bool,
}

/// Revives by standing beside a downed partner.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReviveWatch {
    /// (partner, since when the local player stands beside them).
    near_since: Vec<(u8, f64)>,
    /// (partner, when a revive was last sent).
    sent: Vec<(u8, f64)>,
}

impl ReviveWatch {
    /// `able`: the local player can revive (up, alive, on foot); the partner
    /// revived now, if any.
    pub fn step(&mut self, able: bool, me: Vec3, partners: &[Partner], now: f64) -> Option<u8> {
        self.sent.retain(|(p, at)| now - at < REVIVE_AGAIN_MS && partners.iter().any(|x| x.player == *p && x.downed));
        let near: Vec<u8> = if able {
            partners.iter().filter(|p| p.downed && far(p.at, me) <= REVIVE_RANGE_M).map(|p| p.player).collect()
        } else {
            Vec::new()
        };
        self.near_since.retain(|(p, _)| near.contains(p));
        for p in &near {
            if !self.near_since.iter().any(|(q, _)| q == p) {
                self.near_since.push((*p, now));
            }
        }
        let due = self
            .near_since
            .iter()
            .find(|(p, since)| now - since >= REVIVE_HOLD_MS && !self.sent.iter().any(|(q, _)| q == p))
            .map(|(p, _)| *p)?;
        self.sent.push((due, now));
        self.near_since.retain(|(p, _)| *p != due);
        Some(due)
    }

    /// The partner being revived now and how far along (0..1), for the log.
    pub fn progress(&self, now: f64) -> Option<(u8, f32)> {
        self.near_since.first().map(|(p, since)| (*p, ((now - since) / REVIVE_HOLD_MS).clamp(0.0, 1.0) as f32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(health: i32, now: f64) -> DownInput {
        DownInput { health, max_health: 200, dead: false, in_vehicle: false, partners: 1, partners_up: 1, revived: false, now }
    }

    #[test]
    fn health_is_a_percentage_of_the_most() {
        assert_eq!(health_pct(100, 200), 50);
        assert_eq!(health_pct(250, 200), 100);
        assert_eq!(health_pct(-5, 200), 0);
        assert_eq!(health_pct(50, 0), 0);
        assert!(DOWN_CONTROLS.iter().all(|c| *c != 0));
    }

    #[test]
    fn low_health_with_a_partner_goes_down_and_a_revive_gets_up() {
        let mut d = DownState::default();
        assert_eq!(d.step(&input(150, 0.0)), DownStep::default());
        let s = d.step(&input(30, 100.0));
        assert!(s.go_down && s.hold && d.is_down(), "15 % of 200");
        assert_eq!(s.why, Some("low health: down"));
        // Held every tick, crouched again every 2 s.
        let s = d.step(&input(20, 500.0));
        assert!(s.hold && !s.duck && !s.go_down);
        assert!(d.step(&input(20, 100.0 + DOWN_DUCK_EVERY_MS)).duck);
        assert!(!d.step(&input(20, 200.0 + DOWN_DUCK_EVERY_MS)).duck);
        assert_eq!(d.bleeds_out_in(100.0 + 1000.0), Some(BLEED_OUT_MS - 1000.0));
        let s = d.step(&DownInput { revived: true, ..input(20, 5000.0) });
        assert!(s.get_up && !d.is_down());
        assert_eq!(s.why, Some("revived by a partner"));
        assert_eq!(d.step(&input(100, 5100.0)), DownStep::default());
    }

    #[test]
    fn no_partner_no_down_and_never_in_a_vehicle() {
        let mut d = DownState::default();
        assert_eq!(d.step(&DownInput { partners: 0, partners_up: 0, ..input(5, 0.0) }), DownStep::default());
        assert_eq!(d.step(&DownInput { partners_up: 0, ..input(5, 0.0) }), DownStep::default(), "every partner down: nobody can help");
        assert_eq!(d.step(&DownInput { in_vehicle: true, ..input(5, 0.0) }), DownStep::default());
        assert_eq!(d.step(&DownInput { max_health: 0, ..input(5, 0.0) }), DownStep::default());
        assert!(d.step(&input(5, 100.0)).go_down, "out of the vehicle: down");
        // Every partner leaves: up again.
        let s = d.step(&DownInput { partners: 0, partners_up: 0, ..input(5, 200.0) });
        assert!(s.get_up && !d.is_down());
    }

    #[test]
    fn bleeding_out_or_a_team_wipe_lets_the_game_kill() {
        let mut d = DownState::default();
        d.step(&input(10, 0.0));
        assert!(d.is_down());
        let s = d.step(&input(10, BLEED_OUT_MS));
        assert!(s.let_die && !d.is_down());
        // Bled out: no going down again until the title respawned the player.
        assert!(!d.step(&input(10, BLEED_OUT_MS + 100.0)).go_down);
        let dead = DownInput { dead: true, ..input(0, BLEED_OUT_MS + 200.0) };
        assert!(!d.step(&dead).resurrect, "the death is let through");
        assert!(!d.step(&input(200, BLEED_OUT_MS + 9000.0)).go_down, "respawned at full health");
        assert!(d.step(&input(20, BLEED_OUT_MS + 9100.0)).go_down, "a fresh start");
        // Every partner down too.
        let mut d = DownState::default();
        d.step(&input(10, 0.0));
        let s = d.step(&DownInput { partners_up: 0, ..input(10, 500.0) });
        assert!(s.let_die);
        assert_eq!(s.why, Some("every partner is down too: the game's own death goes ahead"));
    }

    #[test]
    fn a_one_shot_death_is_undone_for_5_s_at_most() {
        let mut d = DownState::default();
        let dead = |now| DownInput { dead: true, ..input(0, now) };
        let s = d.step(&dead(1000.0));
        assert!(s.resurrect && s.why.is_some());
        assert!(!d.step(&dead(1100.0)).resurrect, "250 ms between tries");
        assert!(d.step(&dead(1250.0)).resurrect);
        // Alive again: down where they fell.
        let s = d.step(&input(1, 1300.0));
        assert!(s.go_down && d.is_down());
        assert_eq!(s.why, Some("brought back where they fell: down"));
        // A death that cannot be undone: the title's respawn after 5 s, never stuck.
        let mut d = DownState::default();
        let mut tries = 0;
        let mut gave_up = None;
        for k in 0..40 {
            let s = d.step(&dead(f64::from(k) * 200.0));
            tries += usize::from(s.resurrect);
            if s.why == Some("could not bring the player back in 5 s: the game's own respawn goes ahead") {
                gave_up = Some(k);
            }
        }
        assert!(tries == 13 && gave_up == Some(25), "{tries} tries, gave up at {gave_up:?}");
        // Respawned by the title: up, and not put down for that.
        let s = d.step(&input(200, 9000.0));
        assert!(!s.go_down && !d.is_down());
        // Alone (no partner): the title's death, untouched.
        let mut d = DownState::default();
        assert_eq!(d.step(&DownInput { dead: true, partners: 0, partners_up: 0, ..input(0, 0.0) }), DownStep::default());
    }

    #[test]
    fn standing_beside_a_downed_partner_for_2_s_revives_once() {
        let mut w = ReviveWatch::default();
        let down = [Partner { player: 1, at: [0.0, 2.0, 0.0], downed: true }, Partner { player: 2, at: [50.0, 0.0, 0.0], downed: false }];
        assert_eq!(w.step(true, [0.0; 3], &down, 0.0), None);
        assert_eq!(w.progress(1000.0), Some((1, 0.5)));
        assert_eq!(w.step(true, [0.0; 3], &down, 1000.0), None);
        assert_eq!(w.step(true, [0.0; 3], &down, REVIVE_HOLD_MS), Some(1));
        assert_eq!(w.step(true, [0.0; 3], &down, REVIVE_HOLD_MS + 100.0), None, "sent once");
        // Still down long after (the revive was lost): sent again.
        let mut again = None;
        let mut now = REVIVE_HOLD_MS;
        while now < 20_000.0 && again.is_none() {
            now += 100.0;
            again = w.step(true, [0.0; 3], &down, now);
        }
        assert_eq!(again, Some(1));
        assert!(now >= REVIVE_HOLD_MS + REVIVE_AGAIN_MS);
        // Stepping away resets the time; unable (down or in a vehicle) never revives.
        let mut w = ReviveWatch::default();
        w.step(true, [0.0; 3], &down, 0.0);
        w.step(true, [10.0, 0.0, 0.0], &down, 1500.0);
        assert_eq!(w.step(true, [0.0; 3], &down, 2500.0), None, "the time starts again");
        assert_eq!(w.step(true, [0.0; 3], &down, 4500.0), Some(1));
        let mut w = ReviveWatch::default();
        for k in 0..50 {
            assert_eq!(w.step(false, [0.0; 3], &down, f64::from(k) * 100.0), None);
        }
        // A partner who is not down is never revived.
        let up = [Partner { downed: false, ..down[0] }];
        let mut w = ReviveWatch::default();
        for k in 0..50 {
            assert_eq!(w.step(true, [0.0; 3], &up, f64::from(k) * 100.0), None);
        }
    }
}
