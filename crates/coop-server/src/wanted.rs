//! Server-authoritative party wanted level.
//!
//! Each participating client (live game engine, explicit `sim_owner`, or active
//! `WantedReport` sender) reports its local level together with the party `epoch`
//! it last applied. Reports at an older epoch are stale (the client has not
//! applied the latest party level yet) and ignored. Passive observers that never
//! attach a game engine or report wanted state still receive `WantedLevel`
//! broadcasts, but never pin or block party wanted drops.
//!
//! The party level is the maximum over all *participating* players' current-epoch
//! reports (a participating player who has not yet reported at the current epoch
//! counts as the party level itself), so:
//!
//! - one player's crime raises everyone (a new epoch, applied by all);
//! - the party clears only when every participating player has cleared;
//! - passive observers, detached game windows, or leaving players can never pin
//!   wanted stars;
//! - explicit `(level: 0, epoch: 0)` resets the whole party and fences stale
//!   prior-epoch rebounds.

use std::collections::BTreeMap;

use coop_proto::MAX_WANTED;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PlayerWanted {
    /// True when the peer has a live game engine or explicit `sim_owner` claim.
    engine_capable: bool,
    /// True once the peer has actively reported wanted state (supports synthetic
    /// test peers that report wanted levels without engine pool telemetry).
    reported_wanted: bool,
    /// Current-epoch report (`None` = has not reported at `self.epoch` yet).
    report: Option<u8>,
    /// Most recent valid local wanted level reported by this peer.
    last_level: u8,
}

impl PlayerWanted {
    #[inline]
    fn participates(self) -> bool {
        self.engine_capable || self.reported_wanted
    }
}

#[derive(Debug, Clone)]
pub struct WantedBook {
    party: u8,
    epoch: u16,
    /// Peer that most recently raised the active party wanted level (used to
    /// route shared-cell population authority to the chased player).
    raiser_id: Option<u8>,
    players: BTreeMap<u8, PlayerWanted>,
}

impl Default for WantedBook {
    fn default() -> WantedBook {
        WantedBook { party: 0, epoch: 1, raiser_id: None, players: BTreeMap::new() }
    }
}

impl WantedBook {
    /// `(level, epoch)` now.
    pub fn current(&self) -> (u8, u16) {
        (self.party, self.epoch)
    }

    /// Player that most recently raised the active party wanted level (`None` when clear).
    pub fn raiser(&self) -> Option<u8> {
        if self.party == 0 { None } else { self.raiser_id }
    }

    /// Latest local wanted level reported by `id` (`0` for observers or unknown IDs).
    pub fn player_level(&self, id: u8) -> u8 {
        if self.party == 0 {
            return 0;
        }
        self.players
            .get(&id)
            .filter(|p| p.participates())
            .map_or(0, |p| p.report.unwrap_or(p.last_level))
    }

    /// Number of peers currently participating in party wanted quorum.
    pub fn participant_count(&self) -> usize {
        self.players.values().filter(|p| p.participates()).count()
    }

    /// Number of connected peers excluded from wanted quorum as passive observers.
    pub fn observer_count(&self) -> usize {
        self.players.values().filter(|p| !p.participates()).count()
    }

    /// Registers a participating player (used by unit tests and direct callers).
    #[cfg(test)]
    pub fn add_player(&mut self, id: u8) {
        self.players.insert(
            id,
            PlayerWanted { engine_capable: true, reported_wanted: false, report: None, last_level: 0 },
        );
    }

    /// Registers a newly connected peer as a passive observer until it proves
    /// live engine telemetry, claims `sim_owner`, or sends a `WantedReport`.
    pub fn add_observer(&mut self, id: u8) {
        self.players.insert(id, PlayerWanted::default());
    }

    /// Updates whether `id` has a live engine / `sim_owner` capability.
    /// Returns a new `(level, epoch)` to broadcast if losing participation lowers/clears party wanted.
    pub fn set_engine_capable(&mut self, id: u8, capable: bool) -> Option<(u8, u16)> {
        let entry = self.players.get_mut(&id)?;
        if entry.engine_capable == capable {
            return None;
        }
        let was_participating = entry.participates();
        entry.engine_capable = capable;
        if capable && !was_participating {
            // Joining an active pursuit as a capable player: require applying current epoch.
            entry.report = None;
            return None;
        }
        if was_participating && !entry.participates() {
            entry.report = None;
            entry.last_level = 0;
            if self.raiser_id == Some(id) {
                self.raiser_id = None;
            }
            return self.recompute(None);
        }
        None
    }

    /// Explicitly removes `id` from wanted participation (e.g. live game detached,
    /// stale game window > 5 s, or `ACTION_CLAIM_SIM_OWNER(0)` release) while keeping
    /// the peer connected as a passive observer.
    pub fn detach_participation(&mut self, id: u8) -> Option<(u8, u16)> {
        let entry = self.players.get_mut(&id)?;
        let was_participating = entry.participates();
        entry.engine_capable = false;
        entry.reported_wanted = false;
        entry.report = None;
        entry.last_level = 0;
        if self.raiser_id == Some(id) {
            self.raiser_id = None;
        }
        if was_participating {
            self.recompute(None)
        } else {
            None
        }
    }

    pub fn remove_player(&mut self, id: u8) -> Option<(u8, u16)> {
        let removed = self.players.remove(&id)?;
        if self.raiser_id == Some(id) {
            self.raiser_id = None;
        }
        if removed.participates() {
            self.recompute(None)
        } else {
            None
        }
    }

    /// Authoritatively forces the party wanted level (e.g. from `ActivityEngine`),
    /// bumping the epoch and returning the new `(level, epoch)` to broadcast.
    pub fn force_level(&mut self, level: u8) -> (u8, u16) {
        self.party = level.min(MAX_WANTED);
        self.epoch = self.epoch.wrapping_add(1).max(1);
        if self.party == 0 {
            self.raiser_id = None;
        }
        for p in self.players.values_mut() {
            p.report = None;
            if self.party == 0 {
                p.last_level = 0;
            }
        }
        (self.party, self.epoch)
    }

    /// A report from `id`: the new `(level, epoch)` to broadcast, if it changed.
    ///
    /// A report with `(level: 0, epoch: 0)` is treated as an explicit party-wide
    /// clear request (e.g. from the Test Bot `Clear Wanted` control or `mirror-host`):
    /// it bumps the epoch and broadcasts `WantedLevel { level: 0, epoch }` to every peer.
    pub fn report(&mut self, id: u8, level: u8, epoch: u16) -> Option<(u8, u16)> {
        if !self.players.contains_key(&id) {
            return None;
        }
        if level == 0 && epoch == 0 {
            let already_clear = self.party == 0
                && self.raiser_id.is_none()
                && self.players.values().all(|p| !p.participates() || p.last_level == 0);
            if already_clear {
                if let Some(entry) = self.players.get_mut(&id)
                    && entry.participates()
                {
                    entry.report = Some(0);
                    entry.last_level = 0;
                }
                return None;
            }
            self.party = 0;
            self.epoch = self.epoch.wrapping_add(1).max(1);
            self.raiser_id = None;
            for p in self.players.values_mut() {
                p.report = None;
                p.last_level = 0;
            }
            if let Some(entry) = self.players.get_mut(&id)
                && entry.participates()
            {
                entry.report = Some(0);
            }
            return Some((0, self.epoch));
        }
        let entry = self.players.get_mut(&id)?;
        // Any non-zero-epoch WantedReport proves this peer actively participates in wanted sync
        // (not a bare passive observer), even if the report lost a race against a newer epoch.
        entry.reported_wanted = true;
        if epoch != self.epoch {
            return None;
        }
        let level = level.min(MAX_WANTED);
        entry.report = Some(level);
        entry.last_level = level;
        self.recompute(Some((id, level)))
    }

    fn recompute(&mut self, reporter: Option<(u8, u8)>) -> Option<(u8, u16)> {
        let level = self
            .players
            .values()
            .filter(|p| p.participates())
            .map(|p| p.report.unwrap_or(self.party))
            .max()
            .unwrap_or(0);
        if level == self.party {
            // Keep `raiser_id` pointing at a live participating player who still holds heat.
            if self.party > 0 {
                let raiser_valid = self.raiser_id.is_some_and(|rid| {
                    self.players
                        .get(&rid)
                        .is_some_and(|p| p.participates() && p.report.unwrap_or(self.party) > 0)
                });
                if !raiser_valid {
                    self.raiser_id = self.pick_highest_holder();
                }
            } else {
                self.raiser_id = None;
            }
            return None;
        }
        let raised = level > self.party;
        self.party = level;
        self.epoch = self.epoch.wrapping_add(1).max(1);
        for p in self.players.values_mut() {
            p.report = None;
            if level == 0 {
                p.last_level = 0;
            }
        }
        if level == 0 {
            self.raiser_id = None;
        } else if raised
            && let Some((id, l)) = reporter
            && l == level
        {
            self.raiser_id = Some(id);
            if let Some(entry) = self.players.get_mut(&id) {
                entry.report = Some(l);
                entry.last_level = l;
            }
        } else {
            if let Some((id, l)) = reporter
                && l == level
                && let Some(entry) = self.players.get_mut(&id)
            {
                entry.report = Some(l);
                entry.last_level = l;
            }
            self.raiser_id = self.pick_highest_holder();
        }
        Some((self.party, self.epoch))
    }

    fn pick_highest_holder(&self) -> Option<u8> {
        self.players
            .iter()
            .filter(|(_, p)| p.participates())
            .filter_map(|(&id, p)| {
                let eff = p.report.unwrap_or(p.last_level);
                (eff > 0).then_some((id, eff))
            })
            .max_by(|&(aid, al), &(bid, bl)| al.cmp(&bl).then_with(|| bid.cmp(&aid)))
            .map(|(id, _)| id)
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
        assert_eq!(w.raiser(), Some(1));
        // Player 2's stale report (still at the old epoch) changes nothing.
        assert_eq!(w.report(2, 0, e0), None);
        // Both apply the new epoch: player 2 raised to 2.
        assert_eq!(w.report(2, 2, e0 + 1), None);
        assert_eq!(w.report(1, 2, e0 + 1), None);
        // Player 1 escapes: still wanted, because player 2 is, and raiser transfers to 2.
        assert_eq!(w.report(1, 0, e0 + 1), None);
        assert_eq!(w.current(), (2, e0 + 1));
        assert_eq!(w.raiser(), Some(2));
        // Player 2 escapes too: the party clears.
        assert_eq!(w.report(2, 0, e0 + 1), Some((0, e0 + 2)));
        assert_eq!(w.raiser(), None);
        // A higher level raises again; levels are capped at the title's maximum.
        assert_eq!(w.report(2, 9, e0 + 2), Some((MAX_WANTED, e0 + 3)));
        assert_eq!(w.raiser(), Some(2));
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
        assert_eq!(w.raiser(), None);
        // A stale report at the old epoch from Player 1 cannot bounce the party back to 3!
        assert_eq!(w.report(1, 3, e0 + 1), None);
        assert_eq!(w.current(), (0, e0 + 2));
    }

    #[test]
    fn passive_observer_never_pins_wanted_clear() {
        let mut w = WantedBook::default();
        w.add_observer(1);
        w.add_observer(2);
        assert_eq!(w.set_engine_capable(1, true), None);
        assert_eq!((w.participant_count(), w.observer_count()), (1, 1));

        let (_, e0) = w.current();
        assert_eq!(w.report(1, 2, e0), Some((2, e0 + 1)));
        assert_eq!(w.raiser(), Some(1));

        // Player 1 escapes while bare observer #2 never reports: party clears immediately!
        assert_eq!(w.report(1, 0, e0 + 1), Some((0, e0 + 2)));
        assert_eq!(w.current(), (0, e0 + 2));
        assert_eq!(w.raiser(), None);
    }

    #[test]
    fn detached_game_or_released_sim_owner_unblocks_party_clear() {
        let mut w = WantedBook::default();
        w.add_observer(1);
        w.add_observer(2);
        w.set_engine_capable(1, true);
        w.set_engine_capable(2, true);
        let (_, e0) = w.current();
        assert_eq!(w.report(1, 3, e0), Some((3, e0 + 1)));
        assert_eq!(w.report(2, 3, e0 + 1), None);
        assert_eq!(w.report(1, 0, e0 + 1), None, "player 2 still holds 3 stars");

        // Player 2's game window detaches or releases sim_owner -> party clears immediately.
        assert_eq!(w.detach_participation(2), Some((0, e0 + 2)));
        assert_eq!(w.current(), (0, e0 + 2));
        assert_eq!((w.participant_count(), w.observer_count()), (1, 1));
    }

    #[test]
    fn active_synthetic_reporter_auto_promotes_without_engine_telemetry() {
        let mut w = WantedBook::default();
        w.add_observer(1);
        w.add_observer(2);
        let (_, e0) = w.current();
        // Both synthetic clients actively apply/report initial epoch.
        assert_eq!(w.report(1, 0, e0), None);
        assert_eq!(w.report(2, 0, e0), None);
        assert_eq!((w.participant_count(), w.observer_count()), (2, 0));

        assert_eq!(w.report(1, 2, e0), Some((2, e0 + 1)));
        assert_eq!(w.report(2, 2, e0 + 1), None);
        assert_eq!(w.report(1, 0, e0 + 1), None);
        assert_eq!(w.report(2, 0, e0 + 1), Some((0, e0 + 2)));
    }

    #[test]
    fn stale_epoch_report_still_promotes_active_peer_so_it_keeps_wanted_protection() {
        let mut w = WantedBook::default();
        w.add_observer(1);
        w.add_observer(2);
        let (_, e0) = w.current();
        // Peer 1 raises wanted to 3 (epoch e0 -> e0+1) BEFORE Peer 2's initial (0, e0) arrives.
        assert_eq!(w.report(1, 3, e0), Some((3, e0 + 1)));
        // Peer 2's slightly delayed (0, e0) arrives at superseded epoch: does not change party,
        // yet proves Peer 2 is an active wanted participant (not a bare observer)!
        assert_eq!(w.report(2, 0, e0), None);
        assert_eq!((w.participant_count(), w.observer_count()), (2, 0));
        // Peer 1 drops to 0 before Peer 2's (3, e0+1) arrives -> party MUST stay 3!
        assert_eq!(w.report(1, 0, e0 + 1), None);
        assert_eq!(w.current(), (3, e0 + 1));
        // Once Peer 2 clears at e0+1, party clears cleanly.
        assert_eq!(w.report(2, 0, e0 + 1), Some((0, e0 + 2)));
    }

    #[test]
    fn repeated_zero_clear_when_already_clear_is_idempotent_without_epoch_spam() {
        let mut w = WantedBook::default();
        w.add_player(1);
        w.add_player(2);
        let (_, e0) = w.current();
        assert_eq!(w.report(1, 3, e0), Some((3, e0 + 1)));
        // First explicit clear from 3 -> 0 bumps epoch once.
        assert_eq!(w.report(2, 0, 0), Some((0, e0 + 2)));
        // 40 repeated (0, 0) clears while already at 0 MUST be idempotent (0 epoch bumps!).
        for _ in 0..40 {
            assert_eq!(w.report(1, 0, 0), None);
            assert_eq!(w.report(2, 0, 0), None);
        }
        assert_eq!(w.current(), (0, e0 + 2));
    }
}
