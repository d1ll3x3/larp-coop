//! The party's shared wanted level, reckoned by the host, as pure logic.
//!
//! Every game sends its own wanted level with its state. The host takes the
//! highest of its own and those of the guests within [`PARTY_RANGE_M`] of it
//! (a guest far away has a chase of their own) and sends it in every
//! `World` (at once when it changes). A rise counts at once; a fall only
//! once it held [`CLEAR_GRACE_MS`], so a reading of 0 for a moment never
//! ends a live chase, while everyone having lost the police clears it.

/// Guests farther than this from the host (m) do not count.
pub const PARTY_RANGE_M: f32 = 150.0;
/// A lower level counts only once it held this long (ms).
pub const CLEAR_GRACE_MS: f64 = 1500.0;
/// The highest level counted.
pub const MAX_WANTED: u8 = 6;

fn far(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PartyWanted {
    level: u8,
    lower_since: Option<f64>,
}

impl PartyWanted {
    /// The party's level now, from the host's own `(level, place)` and each
    /// guest's. A place not known: the host counts; a guest does not.
    pub fn step(&mut self, host: (u8, Option<[f32; 3]>), guests: &[(u8, Option<[f32; 3]>)], now: f64) -> u8 {
        let near = |at: Option<[f32; 3]>| match (host.1, at) {
            (Some(h), Some(g)) => far(h, g) <= PARTY_RANGE_M,
            (None, Some(_)) => true,
            (_, None) => false,
        };
        let reckoned = guests.iter().filter(|(_, at)| near(*at)).map(|(w, _)| *w).chain([host.0]).max().unwrap_or(0).min(MAX_WANTED);
        if reckoned >= self.level {
            self.level = reckoned;
            self.lower_since = None;
        } else {
            let since = *self.lower_since.get_or_insert(now);
            if now - since >= CLEAR_GRACE_MS {
                self.level = reckoned;
                self.lower_since = None;
            }
        }
        self.level
    }

    pub fn level(&self) -> u8 {
        self.level
    }

    /// Everyone left: nobody is wanted by the party any more.
    pub fn reset(&mut self) {
        *self = PartyWanted::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: Option<[f32; 3]> = Some([0.0, 0.0, 0.0]);

    #[test]
    fn a_rise_anywhere_in_the_party_counts_at_once() {
        let mut p = PartyWanted::default();
        assert_eq!(p.step((0, HOST), &[], 0.0), 0);
        // Host to guest: the host's own level.
        assert_eq!(p.step((2, HOST), &[(0, Some([10.0, 0.0, 0.0]))], 100.0), 2);
        // Guest to host: a guest's higher level within range.
        assert_eq!(p.step((2, HOST), &[(4, Some([140.0, 0.0, 0.0]))], 200.0), 4);
        assert_eq!(p.level(), 4);
        // Over the top is capped.
        assert_eq!(p.step((9, HOST), &[], 300.0), MAX_WANTED);
    }

    #[test]
    fn a_guest_beyond_150_m_has_a_chase_of_their_own() {
        let mut p = PartyWanted::default();
        assert_eq!(p.step((0, HOST), &[(5, Some([151.0, 0.0, 0.0]))], 0.0), 0);
        assert_eq!(p.step((1, HOST), &[(5, Some([200.0, 0.0, 0.0])), (3, Some([0.0, 149.0, 0.0]))], 10.0), 3);
        assert_eq!(p.step((0, HOST), &[(5, None)], 20.0), 3, "a guest whose place is unknown does not count (the fall still waits)");
        // A headless host (no place): every guest counts.
        let mut p = PartyWanted::default();
        assert_eq!(p.step((0, None), &[(2, Some([5000.0, 0.0, 0.0]))], 0.0), 2);
    }

    #[test]
    fn a_fall_counts_only_once_it_held_and_then_clears_everyone() {
        let mut p = PartyWanted::default();
        p.step((3, HOST), &[(1, HOST)], 0.0);
        // A transient 0 (a reading between two frames): the chase goes on.
        assert_eq!(p.step((0, HOST), &[(0, HOST)], 100.0), 3);
        assert_eq!(p.step((3, HOST), &[(1, HOST)], 200.0), 3);
        // Everybody lost the police: cleared once it held CLEAR_GRACE_MS.
        assert_eq!(p.step((0, HOST), &[(0, HOST)], 1000.0), 3);
        assert_eq!(p.step((0, HOST), &[(0, HOST)], 1000.0 + CLEAR_GRACE_MS - 1.0), 3);
        assert_eq!(p.step((0, HOST), &[(0, HOST)], 1000.0 + CLEAR_GRACE_MS), 0);
        // A partial fall (one star lost) waits as well, then counts.
        let mut p = PartyWanted::default();
        p.step((4, HOST), &[], 0.0);
        assert_eq!(p.step((2, HOST), &[], 10.0), 4);
        assert_eq!(p.step((2, HOST), &[], 10.0 + CLEAR_GRACE_MS), 2);
        p.reset();
        assert_eq!(p.level(), 0);
    }
}
