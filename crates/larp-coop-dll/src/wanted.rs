//! The party's shared wanted level on one game, as pure logic.
//!
//! Every game reads its own wanted level ([`READ_EVERY_MS`]) and sends it
//! with its state; the host reckons the party's level (the highest within
//! 150 m of it, a fall only once it held 1.5 s) and sends it back. Here
//! ([`WantedApplier`]):
//!
//! - A **rise** of the party's level above this player's is applied at once
//!   (`RAISE_PLAYER_WANTED_LEVEL`), once per level: a player who then loses
//!   the police in their own game is never raised again to that same level
//!   (so the party can actually escape), only to a higher one.
//! - The party's level **falling to 0** (everyone lost the police) clears
//!   this player's own (`CLEAR_PLAYER_WANTED_LEVEL`).
//! - Only while this player is in the party (the host, or a guest within
//!   [`PARTY_RANGE_M`] of the host); at most once per [`APPLY_EVERY_MS`].
//!
//! [`CopsGate`]: a guest near the host ([`COPS_OFF_M`], until beyond
//! [`COPS_ON_M`]) makes no police of its own (`SET_CREATE_RANDOM_COPS`
//! false): the host's police, mirrored when they fight, are the party's.
//! Always put back when the guest leaves, the session ends or the switch is
//! turned off.
//!
//! Build 1.0.2.1 takes the player's person (an entity, two cells) in every
//! wanted command, not a player number.

use crate::walk::{Vec3, far};

/// The local wanted level is read this often (ms).
pub const READ_EVERY_MS: f64 = 250.0;
/// A raise or a clear at most this often (ms).
pub const APPLY_EVERY_MS: f64 = 500.0;
/// A guest within this distance of the host is in the party (m).
pub const PARTY_RANGE_M: f32 = 150.0;
/// A guest this near the host makes no police of its own (m) ...
pub const COPS_OFF_M: f32 = 120.0;
/// ... until it is farther than this.
pub const COPS_ON_M: f32 = 150.0;
/// The highest wanted level.
pub const MAX_WANTED: u8 = 6;

/// What to do about the local wanted level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WantedAction {
    /// `RAISE_PLAYER_WANTED_LEVEL(me, level)`.
    Raise(u8),
    /// `CLEAR_PLAYER_WANTED_LEVEL(me)`.
    Clear,
}

/// Whether the local player is in the party: the host always; a guest
/// within [`PARTY_RANGE_M`] of the host (where both are known).
pub fn in_party(is_host: bool, me: Option<Vec3>, host: Option<Vec3>) -> bool {
    is_host || matches!((me, host), (Some(m), Some(h)) if far(m, h) <= PARTY_RANGE_M)
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WantedApplier {
    /// The party level this player was last raised to (0: none since the party was clear).
    raised_to: u8,
    /// The party level as last seen.
    party: u8,
    /// The party fell to 0 while this player was wanted: a clear is owed.
    clear_owed: bool,
    applied_ms: Option<f64>,
}

impl WantedApplier {
    /// `included`: in the party ([`in_party`]); `mine`: the local level read
    /// last; `party`: the party's level from the host.
    pub fn step(&mut self, included: bool, mine: u8, party: u8, now: f64) -> Option<WantedAction> {
        let party = party.min(MAX_WANTED);
        if party == 0 {
            if self.party > 0 && included {
                self.clear_owed = true;
            }
            self.raised_to = 0;
        } else {
            self.clear_owed = false;
        }
        self.party = party;
        if mine == 0 {
            self.clear_owed = false;
        }
        let ready = self.applied_ms.is_none_or(|t| now - t >= APPLY_EVERY_MS);
        if !included || !ready {
            return None;
        }
        if self.clear_owed {
            self.clear_owed = false;
            self.applied_ms = Some(now);
            return Some(WantedAction::Clear);
        }
        if party > mine && party > self.raised_to {
            self.raised_to = party;
            self.applied_ms = Some(now);
            return Some(WantedAction::Raise(party));
        }
        None
    }

    /// The session ended: nothing is owed or remembered.
    pub fn reset(&mut self) {
        *self = WantedApplier::default();
    }
}

/// Whether the local game makes police of its own.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CopsGate {
    off: bool,
}

impl CopsGate {
    /// `active`: a guest in a live session with the switch on; `to_host`: its
    /// distance to the host. `Some(on)`: call `SET_CREATE_RANDOM_COPS(on)` now.
    pub fn step(&mut self, active: bool, to_host: Option<f32>) -> Option<bool> {
        let want_off = active && to_host.is_some_and(|d| d <= if self.off { COPS_ON_M } else { COPS_OFF_M });
        if want_off == self.off {
            return None;
        }
        self.off = want_off;
        Some(!want_off)
    }

    /// Puts the local police back if they were off (session over).
    pub fn release(&mut self) -> Option<bool> {
        self.step(false, None)
    }

    pub fn is_off(&self) -> bool {
        self.off
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rise_of_the_party_raises_the_player_once_per_level() {
        let mut w = WantedApplier::default();
        assert_eq!(w.step(true, 0, 0, 0.0), None);
        // Host to guest (or guest to host): the party went to 2.
        assert_eq!(w.step(true, 0, 2, 100.0), Some(WantedAction::Raise(2)));
        // Applied; the game says 2 now: nothing more.
        assert_eq!(w.step(true, 2, 2, 700.0), None);
        // The player loses the police while the partner still has them: never raised again to 2.
        assert_eq!(w.step(true, 0, 2, 1300.0), None, "free to escape");
        // The partner's chase worsens: raised to the new level.
        assert_eq!(w.step(true, 0, 4, 1900.0), Some(WantedAction::Raise(4)));
        // Already higher than the party: never lowered by a raise.
        let mut w = WantedApplier::default();
        assert_eq!(w.step(true, 5, 3, 0.0), None);
        // Over the top is capped.
        let mut w = WantedApplier::default();
        assert_eq!(w.step(true, 0, 9, 0.0), Some(WantedAction::Raise(MAX_WANTED)));
    }

    #[test]
    fn the_party_clearing_clears_the_player_once() {
        let mut w = WantedApplier::default();
        w.step(true, 0, 3, 0.0);
        assert_eq!(w.step(true, 3, 0, 1000.0), Some(WantedAction::Clear));
        assert_eq!(w.step(true, 3, 0, 2000.0), None, "once");
        // Already at 0 when the party clears: nothing to do.
        let mut w = WantedApplier::default();
        w.step(true, 0, 2, 0.0);
        assert_eq!(w.step(true, 0, 0, 1000.0), None);
        // A clear due during the rate limit waits for it, then happens.
        let mut w = WantedApplier::default();
        w.step(true, 0, 2, 0.0);
        assert_eq!(w.step(true, 2, 0, 100.0), None, "rate limited");
        assert_eq!(w.step(true, 2, 0, APPLY_EVERY_MS), Some(WantedAction::Clear));
        // A new chase cancels a clear still owed.
        let mut w = WantedApplier::default();
        w.step(true, 0, 2, 0.0);
        w.step(true, 2, 0, 100.0);
        assert_eq!(w.step(true, 2, 1, 200.0), None);
        assert_eq!(w.step(true, 2, 1, APPLY_EVERY_MS + 200.0), None, "no clear: the party is wanted again");
        // After a clear, the same level raises again (a new chase).
        let mut w = WantedApplier::default();
        w.step(true, 0, 2, 0.0);
        w.step(true, 2, 0, 1000.0);
        assert_eq!(w.step(true, 0, 2, 2000.0), Some(WantedAction::Raise(2)));
    }

    #[test]
    fn a_guest_away_from_the_host_keeps_its_own_chase() {
        assert!(in_party(true, None, None), "the host always");
        assert!(in_party(false, Some([0.0; 3]), Some([150.0, 0.0, 0.0])));
        assert!(!in_party(false, Some([0.0; 3]), Some([151.0, 0.0, 0.0])), "beyond 150 m");
        assert!(!in_party(false, None, Some([0.0; 3])));
        let mut w = WantedApplier::default();
        assert_eq!(w.step(false, 0, 4, 0.0), None, "not raised from afar");
        // Its own chase is never cleared by the party clearing.
        let mut w = WantedApplier::default();
        w.step(false, 0, 2, 0.0);
        assert_eq!(w.step(false, 3, 0, 1000.0), None);
        // Coming back within range: raised then.
        let mut w = WantedApplier::default();
        w.step(false, 0, 3, 0.0);
        assert_eq!(w.step(true, 0, 3, 100.0), Some(WantedAction::Raise(3)));
        w.reset();
        assert_eq!(w, WantedApplier::default());
    }

    #[test]
    fn a_raise_or_clear_happens_at_most_every_500_ms() {
        let mut w = WantedApplier::default();
        assert_eq!(w.step(true, 0, 1, 0.0), Some(WantedAction::Raise(1)));
        assert_eq!(w.step(true, 1, 2, 100.0), None);
        assert_eq!(w.step(true, 1, 2, APPLY_EVERY_MS - 1.0), None);
        assert_eq!(w.step(true, 1, 2, APPLY_EVERY_MS), Some(WantedAction::Raise(2)));
    }

    #[test]
    fn a_guest_near_the_host_makes_no_police_and_always_gets_them_back() {
        let mut c = CopsGate::default();
        assert_eq!(c.step(true, Some(200.0)), None, "far: its own police");
        assert_eq!(c.step(true, Some(119.0)), Some(false), "near: none of its own");
        assert!(c.is_off());
        assert_eq!(c.step(true, Some(140.0)), None, "hysteresis up to 150 m");
        assert_eq!(c.step(true, Some(151.0)), Some(true), "far again: back");
        assert_eq!(c.step(true, Some(130.0)), None, "not back off until 120 m");
        c.step(true, Some(50.0));
        // The session ends, the switch goes off, or the host is lost: back at once.
        assert_eq!(c.release(), Some(true));
        assert_eq!(c.release(), None, "once");
        c.step(true, Some(50.0));
        assert_eq!(c.step(false, Some(50.0)), Some(true));
        c.step(true, Some(50.0));
        assert_eq!(c.step(true, None), Some(true), "the host's place unknown");
    }
}
