//! Server-authoritative party wanted level.
//!
//! Each client reports its local level together with the party `epoch` it
//! last applied. Reports at an older epoch are stale (the client has not
//! applied the latest party level yet) and ignored. The party level is the
//! maximum over everyone's current-epoch report (a player who has not
//! reported at the current epoch counts as the party level itself), so:
//!
//! - one player's crime raises everyone (a new epoch, applied by all);
//! - the party clears only when every player has cleared;
//! - a player leaving can lower or clear it.

use std::collections::BTreeMap;

use coop_proto::MAX_WANTED;

#[derive(Debug, Clone)]
pub struct WantedBook {
    party: u8,
    epoch: u16,
    reports: BTreeMap<u8, Option<u8>>,
}

impl Default for WantedBook {
    fn default() -> WantedBook {
        WantedBook { party: 0, epoch: 1, reports: BTreeMap::new() }
    }
}

impl WantedBook {
    /// `(level, epoch)` now.
    pub fn current(&self) -> (u8, u16) {
        (self.party, self.epoch)
    }

    pub fn add_player(&mut self, id: u8) {
        self.reports.insert(id, None);
    }

    pub fn remove_player(&mut self, id: u8) -> Option<(u8, u16)> {
        self.reports.remove(&id);
        self.recompute(None)
    }

    /// Authoritatively forces the party wanted level (e.g. from `ActivityEngine`),
    /// bumping the epoch and returning the new `(level, epoch)` to broadcast.
    pub fn force_level(&mut self, level: u8) -> (u8, u16) {
        self.party = level.min(MAX_WANTED);
        self.epoch = self.epoch.wrapping_add(1).max(1);
        for r in self.reports.values_mut() {
            *r = None;
        }
        (self.party, self.epoch)
    }

    /// A report from `id`: the new `(level, epoch)` to broadcast, if it changed.
    ///
    /// A report with `(level: 0, epoch: 0)` is treated as an explicit party-wide
    /// clear request (e.g. from the Test Bot `Clear Wanted` control): it bumps
    /// the epoch and broadcasts `WantedLevel { level: 0, epoch }` to every peer.
    pub fn report(&mut self, id: u8, level: u8, epoch: u16) -> Option<(u8, u16)> {
        if !self.reports.contains_key(&id) {
            return None;
        }
        if level == 0 && epoch == 0 {
            self.party = 0;
            self.epoch = self.epoch.wrapping_add(1).max(1);
            for r in self.reports.values_mut() {
                *r = None;
            }
            self.reports.insert(id, Some(0));
            return Some((0, self.epoch));
        }
        if epoch != self.epoch {
            return None;
        }
        let level = level.min(MAX_WANTED);
        self.reports.insert(id, Some(level));
        self.recompute(Some((id, level)))
    }

    fn recompute(&mut self, raiser: Option<(u8, u8)>) -> Option<(u8, u16)> {
        let level = self.reports.values().map(|r| r.unwrap_or(self.party)).max().unwrap_or(0);
        if level == self.party {
            return None;
        }
        self.party = level;
        self.epoch = self.epoch.wrapping_add(1).max(1);
        for r in self.reports.values_mut() {
            *r = None;
        }
        if let Some((id, l)) = raiser
            && l == level
        {
            self.reports.insert(id, Some(l));
        }
        Some((self.party, self.epoch))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_crime_raises_the_party_and_it_clears_only_when_all_clear() {
        let mut w = WantedBook::default();
        w.add_player(1);
        w.add_player(2);
        let (_, e0) = w.current();
        // Player 1 commits a crime.
        assert_eq!(w.report(1, 2, e0), Some((2, e0 + 1)));
        // Player 2's stale report (still at the old epoch) changes nothing.
        assert_eq!(w.report(2, 0, e0), None);
        // Both apply the new epoch: player 2 raised to 2.
        assert_eq!(w.report(2, 2, e0 + 1), None);
        assert_eq!(w.report(1, 2, e0 + 1), None);
        // Player 1 escapes: still wanted, because player 2 is.
        assert_eq!(w.report(1, 0, e0 + 1), None);
        assert_eq!(w.current(), (2, e0 + 1));
        // Player 2 escapes too: the party clears.
        assert_eq!(w.report(2, 0, e0 + 1), Some((0, e0 + 2)));
        // A higher level raises again; levels are capped at the title's maximum.
        assert_eq!(w.report(2, 9, e0 + 2), Some((MAX_WANTED, e0 + 3)));
    }

    #[test]
    fn a_player_who_has_not_applied_counts_as_the_party_level() {
        let mut w = WantedBook::default();
        w.add_player(1);
        let (_, e) = w.current();
        assert_eq!(w.report(1, 3, e), Some((3, e + 1)));
        // A newcomer joins while the party is wanted: it is not cleared by them.
        w.add_player(2);
        assert_eq!(w.report(1, 0, e + 1), None, "player 2 has not applied yet");
        assert_eq!(w.report(2, 3, e + 1), None);
        // The only wanted player leaves: the party clears.
        assert_eq!(w.remove_player(2), Some((0, e + 2)));
        // Unknown players' reports are ignored.
        assert_eq!(w.report(9, 5, e + 2), None);
    }

    #[test]
    fn explicit_zero_epoch_clear_resets_party_wanted_level_for_everyone() {
        let mut w = WantedBook::default();
        w.add_player(1);
        w.add_player(2);
        let (_, e0) = w.current();
        assert_eq!(w.report(1, 3, e0), Some((3, e0 + 1)));
        assert_eq!(w.current(), (3, e0 + 1));
        // Player 2 sends explicit clear (level = 0, epoch = 0): bumps epoch and broadcasts 0.
        let cleared = w.report(2, 0, 0);
        assert_eq!(cleared, Some((0, e0 + 2)));
        assert_eq!(w.current(), (0, e0 + 2));
        // A stale report at the old epoch from Player 1 cannot bounce the party back to 3!
        assert_eq!(w.report(1, 3, e0 + 1), None);
        assert_eq!(w.current(), (0, e0 + 2));
    }
}
