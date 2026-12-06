//! Shared mission cash across the session, as pure bookkeeping.
//!
//! The host's game counts the mission cash it shares in
//! `GameToBridge::party_reward_seq` (how many rewards) and
//! `party_reward_amount` (their running total, wrapping). The host's bridge
//! takes the difference from what it saw last, splits it into
//! [`coop_proto::Message::PartyReward`]s of at most
//! [`coop_proto::MAX_PARTY_REWARD`], and sends each to every guest at once and
//! [`RETRIES`] more times [`RETRY_MS`] apart (UDP loses packets). A guest's
//! bridge takes each `seq` once and adds it to the counters its game follows
//! (`BridgeToGame::party_reward_seq` / `party_reward_amount`, same meaning).
//!
//! The host numbers its rewards from a random start, so a restarted host is
//! never taken for a repeat of the one before.

use coop_proto::MAX_PARTY_REWARD;

/// Repeats after the first send.
pub const RETRIES: u32 = 2;
/// Between two sends of one reward (ms).
pub const RETRY_MS: f64 = 250.0;
/// Rewards remembered, for telling repeats apart.
const SEEN: usize = 64;

/// One reward to send to every guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outgoing {
    pub seq: u32,
    pub amount: u32,
}

#[derive(Debug, Default)]
pub struct RewardRelay {
    /// Host: the local game's counters as last seen (`None`: not yet).
    local: Option<(u32, u32)>,
    /// Host: the number of the next reward sent.
    next_seq: u32,
    /// Host: sends still to make: (reward, when).
    pending: Vec<(Outgoing, f64)>,
    /// Host: every reward shared (each counted once).
    shared_count: u64,
    shared_total: u64,
    /// Guest: rewards taken, the newest last.
    seen: Vec<u32>,
    /// Guest: what the local game is told (count, running total).
    received_count: u32,
    received_total: u32,
}

/// `amount` in rewards of at most [`MAX_PARTY_REWARD`].
pub fn split(amount: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut left = amount;
    while left > 0 {
        let take = left.min(MAX_PARTY_REWARD);
        out.push(take);
        left -= take;
    }
    out
}

impl RewardRelay {
    /// A relay numbering its own rewards from `start`.
    pub fn starting_at(start: u32) -> RewardRelay {
        RewardRelay { next_seq: start, ..RewardRelay::default() }
    }

    /// Host: the local game's counters, read at `now`. What they grew by is
    /// new cash to share (sent now and [`RETRIES`] more times). The first
    /// reading only sets where counting starts.
    pub fn observe_local(&mut self, seq: u32, total: u32, now: f64) -> Vec<Outgoing> {
        let before = self.local.replace((seq, total));
        let Some((before_seq, before_total)) = before else { return Vec::new() };
        if before_seq == seq {
            return Vec::new();
        }
        let grown = total.wrapping_sub(before_total);
        if grown == 0 || grown > u32::MAX / 2 {
            // Nothing, or a counter that went back (a new game): no cash.
            return Vec::new();
        }
        let mut out = Vec::new();
        for amount in split(grown) {
            let o = Outgoing { seq: self.next_seq, amount };
            self.next_seq = self.next_seq.wrapping_add(1);
            for k in 0..=RETRIES {
                self.pending.push((o, now + f64::from(k) * RETRY_MS));
            }
            self.shared_count += 1;
            self.shared_total += u64::from(amount);
            out.push(o);
        }
        out
    }

    /// Host: the local game went away; its next counters start afresh.
    pub fn forget_local(&mut self) {
        self.local = None;
    }

    /// Host: the sends due at `now` (each once).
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

    /// Host: sends still waiting.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Host: rewards shared so far, and their sum.
    pub fn shared(&self) -> (u64, u64) {
        (self.shared_count, self.shared_total)
    }

    /// Guest: a reward numbered `seq`: whether it is new (then the counters
    /// for the local game moved).
    pub fn accept(&mut self, seq: u32, amount: u32) -> bool {
        if amount == 0 || amount > MAX_PARTY_REWARD || self.seen.contains(&seq) {
            return false;
        }
        self.seen.push(seq);
        if self.seen.len() > SEEN {
            self.seen.remove(0);
        }
        self.received_count = self.received_count.wrapping_add(1);
        self.received_total = self.received_total.wrapping_add(amount);
        true
    }

    /// Guest: the counters written for the local game (count, running total).
    pub fn received(&self) -> (u32, u32) {
        (self.received_count, self.received_total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewards_are_split_at_the_cap() {
        assert!(split(0).is_empty());
        assert_eq!(split(1), vec![1]);
        assert_eq!(split(MAX_PARTY_REWARD), vec![MAX_PARTY_REWARD]);
        assert_eq!(split(MAX_PARTY_REWARD * 2 + 7), vec![MAX_PARTY_REWARD, MAX_PARTY_REWARD, 7]);
    }

    #[test]
    fn the_hosts_cash_is_shared_once_each_and_sent_three_times() {
        let mut r = RewardRelay::starting_at(100);
        assert!(r.observe_local(3, 9000, 0.0).is_empty(), "the first reading only sets the start");
        assert!(r.observe_local(3, 9000, 50.0).is_empty(), "unchanged");
        let out = r.observe_local(4, 9250, 1000.0);
        assert_eq!(out, vec![Outgoing { seq: 100, amount: 250 }]);
        assert_eq!(r.due(1000.0), out);
        assert!(r.due(1100.0).is_empty());
        assert_eq!(r.due(1250.0), out);
        assert_eq!(r.due(1500.0), out);
        assert!(r.due(9000.0).is_empty(), "three sends in all");
        // Two rewards the bridge saw as one reading, over the cap: split.
        let out = r.observe_local(6, 9250 + MAX_PARTY_REWARD + 10, 2000.0);
        assert_eq!(out, vec![Outgoing { seq: 101, amount: MAX_PARTY_REWARD }, Outgoing { seq: 102, amount: 10 }]);
        assert_eq!(r.pending(), 6);
        assert_eq!(r.shared(), (3, 250 + u64::from(MAX_PARTY_REWARD) + 10));
        // The running total wraps.
        let mut r = RewardRelay::starting_at(0);
        r.observe_local(1, u32::MAX - 4, 0.0);
        assert_eq!(r.observe_local(2, 5, 10.0), vec![Outgoing { seq: 0, amount: 10 }]);
        // A game that went away and came back counting from 0 again shares nothing.
        let mut r = RewardRelay::starting_at(0);
        r.observe_local(5, 70_000, 0.0);
        r.forget_local();
        assert!(r.observe_local(0, 0, 10.0).is_empty());
        assert_eq!(r.observe_local(1, 300, 20.0), vec![Outgoing { seq: 0, amount: 300 }]);
        // A counter that went back is no cash.
        let mut r = RewardRelay::starting_at(0);
        r.observe_local(5, 70_000, 0.0);
        assert!(r.observe_local(6, 60_000, 10.0).is_empty());
    }

    #[test]
    fn a_guest_takes_each_reward_once_whatever_the_repeats() {
        let mut r = RewardRelay::default();
        assert_eq!(r.received(), (0, 0));
        assert!(r.accept(100, 250));
        assert!(!r.accept(100, 250), "the repeat");
        assert!(!r.accept(100, 250));
        assert_eq!(r.received(), (1, 250));
        assert!(r.accept(101, MAX_PARTY_REWARD));
        assert_eq!(r.received(), (2, 250 + MAX_PARTY_REWARD));
        assert!(!r.accept(102, 0), "nothing is no reward");
        assert!(!r.accept(103, MAX_PARTY_REWARD + 1), "over the cap");
        // Only the last few are remembered, never growing without end.
        for seq in 1000..1200 {
            assert!(r.accept(seq, 1));
        }
        assert!(r.seen.len() <= SEEN);
        assert!(!r.accept(1199, 1), "a recent repeat is still known");
        assert_eq!(r.received().0, 202);
    }
}
