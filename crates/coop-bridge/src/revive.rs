//! Revives across the session, as pure bookkeeping.
//!
//! The local game bumps `GameToBridge::revive_target_seq` each time its
//! player revived a downed partner (`revive_target_player`). The bridge sends
//! [`coop_proto::Message::Revive`] at once and [`RETRIES`] more times
//! [`RETRY_MS`] apart (UDP loses packets); the receiving bridge takes each
//! `(from, seq)` once and bumps `BridgeToGame::revive_received_seq`, which
//! the downed player's game follows.

/// Repeats after the first send.
pub const RETRIES: u32 = 2;
/// Between two sends of one revive (ms).
pub const RETRY_MS: f64 = 250.0;
/// Revives remembered per sender, for telling repeats apart.
const SEEN_PER_SENDER: usize = 8;

/// One revive to send: to `target`, numbered `seq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outgoing {
    pub target: u8,
    pub seq: u32,
}

#[derive(Debug, Default)]
pub struct ReviveRelay {
    /// The local game's counter as last seen (`None`: not seen yet).
    local_seq: Option<u32>,
    /// Sends still to make: (revive, when).
    pending: Vec<(Outgoing, f64)>,
    /// What the local game is told: bumped once per revive received.
    received: u32,
    /// Revives taken: (sender, seq), the newest last.
    seen: Vec<(u8, u32)>,
}

impl ReviveRelay {
    /// The local game's counter, read at `now`: a change is a new revive of
    /// `target`, sent now and [`RETRIES`] more times. The first reading only
    /// sets where counting starts (a game that revived before this bridge
    /// started is not replayed).
    pub fn observe_local(&mut self, seq: u32, target: u8, now: f64) -> Option<Outgoing> {
        let before = self.local_seq.replace(seq);
        if before.is_none_or(|b| b == seq) {
            return None;
        }
        let out = Outgoing { target, seq };
        for k in 0..=RETRIES {
            self.pending.push((out, now + f64::from(k) * RETRY_MS));
        }
        Some(out)
    }

    /// The local game went away: its next counter starts afresh (a new game
    /// counts from 0 again, which is no revive).
    pub fn forget_local(&mut self) {
        self.local_seq = None;
    }

    /// The sends due at `now` (each once).
    pub fn due(&mut self, now: f64) -> Vec<Outgoing> {
        let mut out = Vec::new();
        self.pending.retain(|(o, at)| {
            if *at <= now {
                out.push(*o);
                false
            } else {
                true
            }
        });
        out
    }

    /// A revive of this player from `from`, numbered `seq`: whether it is new
    /// (then the counter for the local game moved).
    pub fn accept(&mut self, from: u8, seq: u32) -> bool {
        if self.seen.contains(&(from, seq)) {
            return false;
        }
        self.seen.push((from, seq));
        if self.seen.iter().filter(|(f, _)| *f == from).count() > SEEN_PER_SENDER
            && let Some(oldest) = self.seen.iter().position(|(f, _)| *f == from)
        {
            self.seen.remove(oldest);
        }
        self.received = self.received.wrapping_add(1);
        true
    }

    /// The counter written for the local game.
    pub fn received(&self) -> u32 {
        self.received
    }

    /// Sends still waiting.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_revive_is_sent_three_times_250_ms_apart() {
        let mut r = ReviveRelay::default();
        assert_eq!(r.observe_local(5, 1, 0.0), None, "the first reading only sets the start");
        assert_eq!(r.observe_local(5, 1, 100.0), None, "unchanged");
        assert_eq!(r.pending(), 0);
        let out = r.observe_local(6, 2, 1000.0).expect("a new revive");
        assert_eq!(out, Outgoing { target: 2, seq: 6 });
        assert_eq!(r.due(1000.0), vec![out]);
        assert!(r.due(1100.0).is_empty());
        assert_eq!(r.due(1250.0), vec![out]);
        assert_eq!(r.due(1600.0), vec![out]);
        assert!(r.due(5000.0).is_empty(), "three sends in all");
        // A counter that wrapped is still a change.
        let mut r = ReviveRelay::default();
        r.observe_local(u32::MAX, 1, 0.0);
        assert_eq!(r.observe_local(0, 1, 10.0), Some(Outgoing { target: 1, seq: 0 }));
        // A game that went away and came back counting from 0 again is no revive.
        let mut r = ReviveRelay::default();
        r.observe_local(4, 1, 0.0);
        r.forget_local();
        assert_eq!(r.observe_local(0, 1, 10.0), None);
        assert_eq!(r.observe_local(1, 1, 20.0), Some(Outgoing { target: 1, seq: 1 }));
    }

    #[test]
    fn a_received_revive_counts_once_whatever_the_repeats() {
        let mut r = ReviveRelay::default();
        assert_eq!(r.received(), 0);
        assert!(r.accept(1, 6));
        assert!(!r.accept(1, 6), "the repeat");
        assert!(!r.accept(1, 6));
        assert_eq!(r.received(), 1);
        assert!(r.accept(2, 6), "the same number from someone else is another revive");
        assert!(r.accept(1, 7));
        assert_eq!(r.received(), 3);
        // Only the last few per sender are kept, never growing without end.
        for seq in 100..200 {
            assert!(r.accept(3, seq));
        }
        assert!(r.seen.iter().filter(|(f, _)| *f == 3).count() <= SEEN_PER_SENDER);
        assert!(!r.accept(3, 199), "a recent repeat is still known");
        assert_eq!(r.received(), 103);
    }
}
