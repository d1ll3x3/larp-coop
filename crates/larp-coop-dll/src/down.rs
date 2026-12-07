//! Going down instead of dying while partners can help, and reviving a
//! downed partner, as pure logic.
//!
//! With at least one partner up (in the session, neither dead nor down), the
//! local player whose health falls to [`DOWN_AT_PCT`] % of the most goes
//! down ([`DownState`]): invincible, held in place, crouched, attack and move
//! controls disabled, the pose bit `DOWNED` sent.
//!
//! The revive is one state every game sees ([`RevivePhase`], sent with every
//! state): `Alive -> Downed -> BeingRevived -> Revived -> Alive`. A partner
//! who comes within [`REVIVE_START_M`] of a downed player kneels beside them
//! ([`Reviver`]: no key to press, nothing to conflict with) and fills the
//! revive from 0 to 100 % over [`REVIVE_MS`], sending its progress with its
//! own state; the downed player reads it ([`RevivedBy`]), is `BeingRevived`
//! and their bleed-out pauses. At 100 % the reviver sends the revive (the
//! existing counter, sent three times): the downed player gets up at half
//! health and is `Revived` for [`REVIVED_GRACE_MS`] (nothing puts them down
//! again meanwhile), then `Alive`. The reviver moving beyond
//! [`REVIVE_KEEP_M`], getting into a vehicle, firing, going down, a cutscene,
//! or their progress not moving for [`REVIVE_STALL_MS`] (gone, lost): the
//! progress drops to 0 and the downed player is `Downed` again, bleeding out
//! where they left off. Never stuck. Every partner down too, or no revive in [`BLEED_OUT_MS`]:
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
/// A partner this near (m) starts a revive...
pub const REVIVE_START_M: f32 = 2.5;
/// ...kept while within this (m)...
pub const REVIVE_KEEP_M: f32 = 3.0;
/// ...done after this long (ms): about 33 % a second.
pub const REVIVE_MS: f64 = 3000.0;
/// A revive whose progress did not move for this long (ms) is over (the
/// reviver is gone or their states are lost).
pub const REVIVE_STALL_MS: f64 = 1500.0;
/// After a revive, nothing puts the player down again for this long (ms).
pub const REVIVED_GRACE_MS: f64 = 2000.0;
/// The reviver kneels again this often (ms), for this long each time.
pub const REVIVER_DUCK_EVERY_MS: f64 = 500.0;
pub const REVIVER_DUCK_MS: i32 = 500;
/// A revive sent for a partner still down after this long may be sent again (ms).
pub const REVIVE_AGAIN_MS: f64 = 4000.0;

/// The controls disabled while down (pad group 0), by the title's name hashes.
pub const DOWN_CONTROLS: [u32; 9] = [
    joaat("input_attack"),
    joaat("input_aim"),
    joaat("input_move_lr"),
    joaat("input_move_ud"),
    joaat("input_jump"),
    joaat("input_sprint"),
    joaat("input_enter"),
    joaat("input_melee_attack"),
    joaat("input_select_weapon"),
];
/// The controls disabled while reviving a partner (no shot, no sprint off).
pub const REVIVER_CONTROLS: [u32; 3] = [joaat("input_attack"), joaat("input_sprint"), joaat("input_melee_attack")];

/// Where a player is in being downed and revived (the shared file's
/// `revive_state` values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RevivePhase {
    #[default]
    Alive,
    Downed,
    BeingRevived,
    Revived,
}

impl RevivePhase {
    pub fn as_u8(self) -> u8 {
        match self {
            RevivePhase::Alive => coop_ipc::revive_state::ALIVE,
            RevivePhase::Downed => coop_ipc::revive_state::DOWNED,
            RevivePhase::BeingRevived => coop_ipc::revive_state::BEING_REVIVED,
            RevivePhase::Revived => coop_ipc::revive_state::REVIVED,
        }
    }

    pub fn from_u8(b: u8) -> RevivePhase {
        match b {
            coop_ipc::revive_state::DOWNED => RevivePhase::Downed,
            coop_ipc::revive_state::BEING_REVIVED => RevivePhase::BeingRevived,
            coop_ipc::revive_state::REVIVED => RevivePhase::Revived,
            _ => RevivePhase::Alive,
        }
    }

    /// Down: waiting for a revive or being revived.
    pub fn is_down(self) -> bool {
        matches!(self, RevivePhase::Downed | RevivePhase::BeingRevived)
    }
}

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
    /// A partner kneels beside them now: (who, progress 0..=100), from [`RevivedBy`].
    pub being_revived: Option<(u8, u8)>,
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
    /// `bled_ms`: bleed-out time spent (not counting while being revived),
    /// up to `last`; `by`: who revives them, and how far along.
    Down { bled_ms: f64, last: f64, ducked: f64, by: Option<(u8, u8)> },
    /// Just revived: nothing puts them down before `until`.
    Revived { until: f64 },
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

    /// The shared revive state.
    pub fn phase(&self) -> RevivePhase {
        match self.phase {
            Phase::Up => RevivePhase::Alive,
            Phase::Down { by: None, .. } => RevivePhase::Downed,
            Phase::Down { by: Some(_), .. } => RevivePhase::BeingRevived,
            Phase::Revived { .. } => RevivePhase::Revived,
        }
    }

    /// Who revives them and how far along, while being revived.
    pub fn revived_by(&self) -> Option<(u8, u8)> {
        match self.phase {
            Phase::Down { by, .. } => by,
            _ => None,
        }
    }

    /// How long until bleeding out (ms), while down.
    pub fn bleeds_out_in(&self, now: f64) -> Option<f64> {
        match self.phase {
            Phase::Down { bled_ms, last, by, .. } => {
                let more = if by.is_some() { 0.0 } else { (now - last).max(0.0) };
                Some((BLEED_OUT_MS - bled_ms - more).max(0.0))
            }
            _ => None,
        }
    }

    pub fn step(&mut self, i: &DownInput) -> DownStep {
        let mut out = DownStep::default();
        let can_help = i.partners_up > 0 && !self.bled_out;
        if i.dead {
            if !matches!(self.phase, Phase::Up) {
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
            Phase::Revived { until } => {
                // The grace: a late low-health reading or a late state never puts them down again.
                self.brought_back = false;
                if i.now >= until {
                    self.phase = Phase::Up;
                }
            }
            Phase::Up => {
                if i.partners == 0 || i.max_health <= 0 || i.in_vehicle {
                    self.brought_back = false;
                    return out;
                }
                let low = i64::from(i.health) * 100 <= i64::from(i.max_health) * i64::from(DOWN_AT_PCT);
                if (self.brought_back || low) && can_help {
                    out.why = Some(if self.brought_back { "brought back where they fell: down" } else { "low health: down" });
                    self.brought_back = false;
                    self.phase = Phase::Down { bled_ms: 0.0, last: i.now, ducked: i.now, by: None };
                    out.go_down = true;
                    out.hold = true;
                }
                self.brought_back = false;
            }
            Phase::Down { bled_ms, last, ducked, by } => {
                // The bleed-out runs only while nobody revives them.
                let bled_ms = if by.is_some() { bled_ms } else { bled_ms + (i.now - last).max(0.0) };
                if i.partners == 0 {
                    self.phase = Phase::Up;
                    out.get_up = true;
                    out.why = Some("every partner left: up again");
                } else if i.revived {
                    self.phase = Phase::Revived { until: i.now + REVIVED_GRACE_MS };
                    out.get_up = true;
                    out.why = Some("revived by a partner");
                } else if i.partners_up == 0 || bled_ms >= BLEED_OUT_MS {
                    self.bled_out = i.partners_up > 0;
                    self.phase = Phase::Up;
                    out.let_die = true;
                    out.why = Some(if i.partners_up == 0 { "every partner is down too: the game's own death goes ahead" } else { "no revive in 180 s: the game's own death goes ahead" });
                } else {
                    out.hold = true;
                    let ducked = if i.now - ducked >= DOWN_DUCK_EVERY_MS {
                        out.duck = true;
                        i.now
                    } else {
                        ducked
                    };
                    match (by, i.being_revived) {
                        (None, Some(_)) => out.why = Some("a partner kneels beside them: being revived, the bleed-out paused"),
                        (Some(_), None) => out.why = Some("the revive was interrupted: down again, the bleed-out goes on"),
                        _ => {}
                    }
                    self.phase = Phase::Down { bled_ms, last: i.now, ducked, by: i.being_revived };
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
    /// Down (waiting for a revive or being revived).
    pub downed: bool,
    /// Who revives them, as their own state says.
    pub reviver: Option<u8>,
}

/// What the reviver's game says this tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReviverInput<'a> {
    /// This player's number in the session (`None`: not in one yet).
    pub me_id: Option<u8>,
    /// Up (not down), alive, on foot and not in a cutscene.
    pub able: bool,
    pub in_vehicle: bool,
    /// Fired a shot this tick.
    pub fired: bool,
    pub me: Vec3,
    pub partners: &'a [Partner],
    pub now: f64,
}

/// What the reviver does this tick.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ReviverStep {
    /// Reviving this partner, this far along (0..=99): sent with the local state.
    pub reviving: Option<(u8, u8)>,
    /// Started reviving this partner now.
    pub started: Option<u8>,
    /// Done: send the revive to this partner.
    pub completed: Option<u8>,
    /// Given up on this partner, and why.
    pub interrupted: Option<(u8, &'static str)>,
    /// Kneel ([`REVIVER_DUCK_MS`]).
    pub duck: bool,
}

/// Reviving downed partners by kneeling beside them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reviver {
    /// (partner, since when, last kneel).
    target: Option<(u8, f64, f64)>,
    /// (partner, when) a revive was completed: 100 % is shown until they are
    /// up (at most [`REVIVE_STALL_MS`]), so the revive is never seen to stop
    /// before it arrives.
    done: Option<(u8, f64)>,
    /// (partner, when a revive was last sent).
    sent: Vec<(u8, f64)>,
}

impl Reviver {
    pub fn step(&mut self, i: &ReviverInput) -> ReviverStep {
        let now = i.now;
        let mut out = ReviverStep::default();
        self.sent.retain(|(p, at)| now - at < REVIVE_AGAIN_MS && i.partners.iter().any(|x| x.player == *p && x.downed));
        let taken_by_other = |p: &Partner| p.reviver.is_some_and(|r| Some(r) != i.me_id);
        if let Some((target, at)) = self.done {
            if now - at < REVIVE_STALL_MS && i.partners.iter().any(|p| p.player == target && p.downed) {
                out.reviving = Some((target, 100));
                return out;
            }
            self.done = None;
        }
        if let Some((target, since, ducked)) = self.target {
            let partner = i.partners.iter().find(|p| p.player == target);
            let why = match partner {
                None => Some("the partner left"),
                Some(p) if !p.downed => Some("the partner is up"),
                Some(p) if taken_by_other(p) => Some("another partner revives them"),
                Some(_) if !i.able => Some("the reviver went down, died or is in a cutscene"),
                Some(_) if i.in_vehicle => Some("the reviver got into a vehicle"),
                Some(_) if i.fired => Some("the reviver fired a weapon"),
                Some(p) if far(p.at, i.me) > REVIVE_KEEP_M => Some("the reviver moved away"),
                Some(_) => None,
            };
            if let Some(why) = why {
                self.target = None;
                out.interrupted = Some((target, why));
                return out;
            }
            let progress = (now - since) / REVIVE_MS;
            if progress >= 1.0 {
                self.target = None;
                self.done = Some((target, now));
                self.sent.push((target, now));
                out.completed = Some(target);
                out.reviving = Some((target, 100));
                return out;
            }
            out.reviving = Some((target, (progress * 100.0).clamp(0.0, 99.0) as u8));
            if now - ducked >= REVIVER_DUCK_EVERY_MS {
                out.duck = true;
                self.target = Some((target, since, now));
            }
            return out;
        }
        if !i.able || i.in_vehicle || i.fired {
            return out;
        }
        let next = i
            .partners
            .iter()
            .filter(|p| p.downed && !taken_by_other(p) && far(p.at, i.me) <= REVIVE_START_M && !self.sent.iter().any(|(q, _)| *q == p.player))
            .min_by(|a, b| far(a.at, i.me).total_cmp(&far(b.at, i.me)));
        if let Some(p) = next {
            self.target = Some((p.player, now, now));
            out.started = Some(p.player);
            out.reviving = Some((p.player, 0));
            out.duck = true;
        }
        out
    }

    /// The partner being revived now, if any.
    pub fn target(&self) -> Option<u8> {
        self.target.map(|t| t.0)
    }
}

/// A partner's state as the downed player reads it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rescuer {
    pub player: u8,
    /// Whom they revive, and how far along.
    pub reviving: Option<u8>,
    pub progress: u8,
    /// Since their newest state arrived (ms).
    pub age_ms: f64,
}

/// Who revives the local player, from the partners' states: the furthest
/// along of those reviving them, while their progress moves (a progress
/// standing still for [`REVIVE_STALL_MS`], or a state that old: over).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RevivedBy {
    /// (reviver, progress, when it last moved).
    last: Option<(u8, u8, f64)>,
}

impl RevivedBy {
    pub fn step(&mut self, me_id: Option<u8>, partners: &[Rescuer], now: f64) -> Option<(u8, u8)> {
        let best = me_id.and_then(|me| {
            partners
                .iter()
                .filter(|p| p.reviving == Some(me) && p.age_ms < REVIVE_STALL_MS && Some(p.player) != Some(me))
                .max_by_key(|p| p.progress)
        });
        let Some(p) = best else {
            self.last = None;
            return None;
        };
        let moved = match self.last {
            Some((who, progress, at)) if who == p.player && progress == p.progress => at,
            _ => now,
        };
        if now - moved >= REVIVE_STALL_MS {
            return None;
        }
        self.last = Some((p.player, p.progress, moved));
        Some((p.player, p.progress))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(health: i32, now: f64) -> DownInput {
        DownInput { health, max_health: 200, dead: false, in_vehicle: false, partners: 1, partners_up: 1, revived: false, being_revived: None, now }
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
        // Down since 100, last step at 2200: 3100 ms bled by 3200.
        assert_eq!(d.bleeds_out_in(3200.0), Some(BLEED_OUT_MS - 3100.0));
        let s = d.step(&DownInput { revived: true, ..input(20, 5000.0) });
        assert!(s.get_up && !d.is_down());
        assert_eq!(s.why, Some("revived by a partner"));
        assert_eq!(d.phase(), RevivePhase::Revived);
        assert_eq!(d.step(&input(100, 5100.0)), DownStep::default());
        d.step(&input(100, 5000.0 + REVIVED_GRACE_MS));
        assert_eq!(d.phase(), RevivePhase::Alive);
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

    const ME: u8 = 0;

    fn partner(player: u8, at: Vec3, downed: bool) -> Partner {
        Partner { player, at, downed, reviver: None }
    }

    fn rev<'a>(me: Vec3, partners: &'a [Partner], now: f64) -> ReviverInput<'a> {
        ReviverInput { me_id: Some(ME), able: true, in_vehicle: false, fired: false, me, partners, now }
    }

    #[test]
    fn the_four_states_go_round_alive_downed_being_revived_revived_alive() {
        let mut d = DownState::default();
        assert_eq!(d.phase(), RevivePhase::Alive);
        d.step(&input(10, 0.0));
        assert_eq!(d.phase(), RevivePhase::Downed);
        // A partner kneels: being revived, the bleed-out paused.
        let s = d.step(&DownInput { being_revived: Some((1, 10)), ..input(10, 10_000.0) });
        assert_eq!(s.why, Some("a partner kneels beside them: being revived, the bleed-out paused"));
        assert_eq!((d.phase(), d.revived_by()), (RevivePhase::BeingRevived, Some((1, 10))));
        let left = d.bleeds_out_in(10_000.0).unwrap();
        d.step(&DownInput { being_revived: Some((1, 60)), ..input(10, 40_000.0) });
        assert_eq!(d.bleeds_out_in(40_000.0), Some(left), "paused for 30 s");
        // Interrupted: downed again, and the bleed-out goes on from where it stopped.
        let s = d.step(&input(10, 41_000.0));
        assert_eq!(s.why, Some("the revive was interrupted: down again, the bleed-out goes on"));
        assert_eq!(d.phase(), RevivePhase::Downed);
        assert!((d.bleeds_out_in(51_000.0).unwrap() - (left - 10_000.0)).abs() < 1.0);
        // Being revived again, then revived: up, a grace, then alive.
        d.step(&DownInput { being_revived: Some((1, 50)), ..input(10, 52_000.0) });
        let s = d.step(&DownInput { revived: true, being_revived: Some((1, 100)), ..input(10, 53_000.0) });
        assert!(s.get_up);
        assert_eq!(d.phase(), RevivePhase::Revived);
        // A late low reading during the grace never puts them down again.
        assert!(!d.step(&input(10, 53_500.0)).go_down);
        assert_eq!(d.phase(), RevivePhase::Revived);
        // A second revive (the other partner's, or a repeat) changes nothing.
        assert_eq!(d.step(&DownInput { revived: true, ..input(100, 54_000.0) }), DownStep::default());
        d.step(&input(100, 53_000.0 + REVIVED_GRACE_MS));
        assert_eq!(d.phase(), RevivePhase::Alive);
        // The bleed-out still ends a revive that never comes, counting only unrevived time.
        let mut d = DownState::default();
        d.step(&input(10, 0.0));
        d.step(&DownInput { being_revived: Some((1, 1)), ..input(10, 1.0) });
        assert!(!d.step(&DownInput { being_revived: Some((1, 2)), ..input(10, BLEED_OUT_MS + 10.0) }).let_die, "paused all along");
        d.step(&input(10, BLEED_OUT_MS + 20.0));
        assert!(!d.step(&input(10, 2.0 * BLEED_OUT_MS)).let_die, "1 ms bled before the pause, 19 ms short");
        assert!(d.step(&input(10, 2.0 * BLEED_OUT_MS + 100.0)).let_die);
    }

    #[test]
    fn kneeling_beside_a_downed_partner_fills_the_revive_in_3_s() {
        let mut r = Reviver::default();
        let down = [partner(1, [0.0, 2.0, 0.0], true), partner(2, [50.0, 0.0, 0.0], false)];
        let s = r.step(&rev([0.0; 3], &down, 0.0));
        assert_eq!((s.started, s.reviving, s.duck), (Some(1), Some((1, 0)), true));
        let s = r.step(&rev([0.0; 3], &down, 1500.0));
        assert_eq!(s.reviving, Some((1, 50)));
        assert!(s.duck, "kneels again every 500 ms");
        assert!(!r.step(&rev([0.0; 3], &down, 1600.0)).duck);
        let s = r.step(&rev([0.0; 3], &down, REVIVE_MS));
        assert_eq!((s.completed, s.reviving), (Some(1), Some((1, 100))));
        // 100 % stays shown until they are up (at most REVIVE_STALL_MS); never sent twice.
        assert_eq!(r.step(&rev([0.0; 3], &down, REVIVE_MS + 100.0)).reviving, Some((1, 100)));
        assert_eq!(r.step(&rev([0.0; 3], &down, REVIVE_MS + REVIVE_STALL_MS)), ReviverStep::default());
        // Up: nothing more to show.
        let mut up_now = Reviver::default();
        up_now.step(&rev([0.0; 3], &down, 0.0));
        up_now.step(&rev([0.0; 3], &down, REVIVE_MS));
        let up = [partner(1, [0.0, 2.0, 0.0], false)];
        assert_eq!(up_now.step(&rev([0.0; 3], &up, REVIVE_MS + 100.0)), ReviverStep::default());
        // Still down long after (the revive was lost): started and sent again later.
        let mut again = None;
        let mut now = REVIVE_MS + REVIVE_STALL_MS;
        while now < 30_000.0 && again.is_none() {
            now += 100.0;
            again = r.step(&rev([0.0; 3], &down, now)).completed;
        }
        assert_eq!(again, Some(1));
        assert!(now >= REVIVE_MS + REVIVE_AGAIN_MS);
        // Starting needs 2.5 m; a partner farther, or up, is never revived.
        let mut r = Reviver::default();
        assert_eq!(r.step(&rev([0.0; 3], &[partner(1, [2.6, 0.0, 0.0], true)], 0.0)), ReviverStep::default());
        assert_eq!(r.step(&rev([0.0; 3], &[partner(1, [1.0, 0.0, 0.0], false)], 0.0)), ReviverStep::default());
    }

    #[test]
    fn a_revive_is_interrupted_cleanly_whatever_happens() {
        let down = [partner(1, [0.0, 2.0, 0.0], true)];
        let up = [partner(1, [0.0, 2.0, 0.0], false)];
        let cases: [(&str, ReviverInput); 6] = [
            ("the reviver moved away", ReviverInput { me: [0.0, 5.1, 0.0], ..rev([0.0; 3], &down, 1000.0) }),
            ("the reviver got into a vehicle", ReviverInput { in_vehicle: true, ..rev([0.0; 3], &down, 1000.0) }),
            ("the reviver fired a weapon", ReviverInput { fired: true, ..rev([0.0; 3], &down, 1000.0) }),
            ("the reviver went down, died or is in a cutscene", ReviverInput { able: false, ..rev([0.0; 3], &down, 1000.0) }),
            ("the partner left", rev([0.0; 3], &[], 1000.0)),
            ("the partner is up", rev([0.0; 3], &up, 1000.0)),
        ];
        for (why, input) in cases {
            let mut r = Reviver::default();
            r.step(&rev([0.0; 3], &down, 0.0));
            let s = r.step(&input);
            assert_eq!(s.interrupted, Some((1, why)));
            assert_eq!((s.reviving, s.completed, r.target()), (None, None, None), "{why}: nothing left over");
        }
        // Within 3 m (moving a little while kneeling) it goes on.
        let mut r = Reviver::default();
        r.step(&rev([0.0; 3], &down, 0.0));
        assert_eq!(r.step(&rev([0.0, -0.9, 0.0], &down, 500.0)).interrupted, None);
        // Another partner already revives them: never two at once.
        let mut r = Reviver::default();
        let taken = [Partner { reviver: Some(5), ..down[0] }];
        assert_eq!(r.step(&rev([0.0; 3], &taken, 0.0)), ReviverStep::default());
        let mut r = Reviver::default();
        r.step(&rev([0.0; 3], &down, 0.0));
        assert_eq!(r.step(&rev([0.0; 3], &taken, 100.0)).interrupted, Some((1, "another partner revives them")));
        // Their state naming this player as the reviver is no other.
        let mine = [Partner { reviver: Some(ME), ..down[0] }];
        let mut r = Reviver::default();
        assert_eq!(r.step(&rev([0.0; 3], &mine, 0.0)).started, Some(1));
        assert_eq!(r.step(&rev([0.0; 3], &mine, 100.0)).interrupted, None);
    }

    #[test]
    fn the_downed_player_follows_the_revive_and_drops_it_when_it_stalls() {
        let me = Some(2);
        let rescuer = |player, reviving, progress, age_ms| Rescuer { player, reviving, progress, age_ms };
        let mut b = RevivedBy::default();
        assert_eq!(b.step(me, &[rescuer(1, None, 0, 0.0)], 0.0), None);
        assert_eq!(b.step(me, &[rescuer(1, Some(3), 40, 0.0)], 0.0), None, "reviving someone else");
        assert_eq!(b.step(me, &[rescuer(1, Some(2), 10, 0.0)], 0.0), Some((1, 10)));
        assert_eq!(b.step(me, &[rescuer(1, Some(2), 20, 30.0)], 300.0), Some((1, 20)));
        // Its progress stops moving (lost states, a frozen game): over after REVIVE_STALL_MS.
        assert_eq!(b.step(me, &[rescuer(1, Some(2), 20, 30.0)], 300.0 + REVIVE_STALL_MS - 1.0), Some((1, 20)));
        assert_eq!(b.step(me, &[rescuer(1, Some(2), 20, 30.0)], 300.0 + REVIVE_STALL_MS), None);
        // Its states stop coming (disconnect): over.
        let mut b = RevivedBy::default();
        assert_eq!(b.step(me, &[rescuer(1, Some(2), 50, REVIVE_STALL_MS)], 0.0), None);
        // Two at once: the furthest along counts.
        let mut b = RevivedBy::default();
        assert_eq!(b.step(me, &[rescuer(1, Some(2), 30, 0.0), rescuer(4, Some(2), 70, 0.0)], 0.0), Some((4, 70)));
        // Not in a session yet: nobody revives this player.
        assert_eq!(RevivedBy::default().step(None, &[rescuer(1, Some(2), 30, 0.0)], 0.0), None);
    }

    #[test]
    fn a_full_revive_crosses_both_machines() {
        // Reviver (player 0) beside the downed player (player 1), states passed each tick.
        let mut reviver = Reviver::default();
        let mut downed = DownState::default();
        let mut by = RevivedBy::default();
        let downed_input = |now, revived, being_revived, up: bool| DownInput { revived, being_revived, ..input(if up { 100 } else { 10 }, now) };
        downed.step(&downed_input(0.0, false, None, false));
        let mut revived_at = None;
        let mut phases = vec![downed.phase()];
        let mut sent = None;
        for k in 1..200 {
            let now = f64::from(k) * 33.0;
            let them = [Partner { player: 1, at: [0.0, 1.0, 0.0], downed: downed.phase().is_down(), reviver: downed.revived_by().map(|b| b.0) }];
            let r = reviver.step(&rev([0.0; 3], &them, now));
            sent = sent.or(r.completed.map(|_| now));
            let seen = by.step(Some(1), &[Rescuer { player: ME, reviving: r.reviving.map(|x| x.0), progress: r.reviving.map_or(0, |x| x.1), age_ms: 33.0 }], now);
            // The revive event arrives one round trip after it was sent.
            let arrived = sent.is_some_and(|t| now - t >= 130.0) && revived_at.is_none();
            // Once up, the game set their health to half (REVIVED_HEALTH_PCT).
            if downed.step(&downed_input(now, arrived, seen, revived_at.is_some())).get_up {
                revived_at = Some(now);
            }
            if phases.last() != Some(&downed.phase()) {
                phases.push(downed.phase());
            }
        }
        assert_eq!(phases, vec![RevivePhase::Downed, RevivePhase::BeingRevived, RevivePhase::Revived, RevivePhase::Alive], "never back to Downed while the revive lands");
        assert!(revived_at.is_some_and(|t| (REVIVE_MS..REVIVE_MS + 400.0).contains(&t)), "{revived_at:?}");
    }
}
