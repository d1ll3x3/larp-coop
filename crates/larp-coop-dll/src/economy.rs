//! Mission cash shared with the guests, as pure logic.
//!
//! **Host** ([`PayoutWatch`]): the local player's cash is read every
//! [`WATCH_EVERY_MS`] through the title's own balance function. What it grew
//! by while in a story mission (or within [`MISSION_TAIL_MS`] after one ended,
//! when the payout lands) is shared, at most [`MAX_SHARE`] at a time. The
//! starting point follows the balance at every other look, so loading a save,
//! the cash held at the start, purchases and anything earned outside a mission
//! are never shared. Cash this mod granted itself is never shared either: no
//! share is made while one of its grants is under way, and the look after a
//! grant was confirmed only sets the starting point again, so it never goes
//! round in a loop.
//!
//! **Guest** ([`GrantQueue`]): each reward is taken once (by the bridge's
//! counters), and granted in batches of at most [`GRANT_BATCH`] through the
//! title's own reward transaction, one at a time. A batch counts once the
//! balance read back shows it (at most [`CONFIRM_MS`]); a batch the title
//! refuses or never confirms, or a player who changed meanwhile, ends what is
//! owed there and then: nothing is ever granted twice, and the inventory's
//! memory is never written.
//!
//! Adapted from earlier GPL-3.0-or-later co-op and trainer implementations
//! for the same build.

/// The host's cash is read this often (ms).
pub const WATCH_EVERY_MS: f64 = 500.0;
/// Cash that arrives this long after the mission flag cleared still counts (ms).
pub const MISSION_TAIL_MS: f64 = 5000.0;
/// The most one share carries.
pub const MAX_SHARE: u32 = 500_000;
/// The most one grant transaction carries.
pub const GRANT_BATCH: u32 = 100_000;
/// A grant not seen in the balance after this long is given up (ms).
pub const CONFIRM_MS: f64 = 10_000.0;
/// The most a guest takes from one look at the bridge's counters.
pub const MAX_OFFER: u32 = 4_000_000;
/// A balance this large is never added to.
pub const BALANCE_LIMIT: i64 = i64::MAX / 2;

/// The host's watch over its own cash.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PayoutWatch {
    baseline: Option<i64>,
    mission_until: f64,
    /// A grant of this mod's was confirmed since the last look.
    hold_next: bool,
    /// Every grant of this mod's, confirmed.
    granted: u64,
    looked_ms: Option<f64>,
    /// Shares so far, and their running total (the shared file's counters).
    seq: u32,
    total: u32,
}

impl PayoutWatch {
    pub fn due(&self, now: f64) -> bool {
        self.looked_ms.is_none_or(|t| now - t >= WATCH_EVERY_MS)
    }

    /// (shares, running total).
    pub fn counters(&self) -> (u32, u32) {
        (self.seq, self.total)
    }

    /// This mod granted `amount` itself (confirmed in the balance): the next
    /// look shares nothing and only sets the starting point again.
    pub fn note_granted(&mut self, amount: u32) {
        self.granted += u64::from(amount);
        self.hold_next = true;
    }

    /// Cash this mod granted itself so far.
    pub fn granted(&self) -> u64 {
        self.granted
    }

    /// One look at `balance` (`None`: unknown now). `ready`: in the playable
    /// world, no loading screen; `sharing`: hosting with partners and
    /// `SHARE_CASH`; `granting`: a grant of this mod's is under way. The cash
    /// to share now, if any.
    pub fn step(&mut self, balance: Option<i64>, ready: bool, in_mission: bool, sharing: bool, granting: bool, now: f64) -> Option<u32> {
        self.looked_ms = Some(now);
        if in_mission {
            self.mission_until = now + MISSION_TAIL_MS;
        }
        let held = std::mem::take(&mut self.hold_next) || granting;
        let Some(cur) = balance.filter(|_| ready) else {
            self.baseline = None;
            return None;
        };
        let base = self.baseline.replace(cur)?;
        let grown = cur - base;
        if grown <= 0 || held || !sharing || now >= self.mission_until {
            return None;
        }
        let share = grown.min(i64::from(MAX_SHARE)) as u32;
        self.seq = self.seq.wrapping_add(1);
        self.total = self.total.wrapping_add(share);
        Some(share)
    }
}

/// What the guest's queue asks for this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantStep {
    Nothing,
    /// Submit a grant of this much now (the balance before it is known).
    Submit(u32),
    /// The batch under way showed in the balance.
    Confirmed(u32),
    /// The batch under way (and everything still owed) was given up.
    GaveUp { amount: u32, owed: u64, why: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Pending {
    amount: u32,
    expected: i64,
    since: f64,
    inventory: usize,
}

/// The guest's grants, one batch at a time.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct GrantQueue {
    /// The bridge's counters as last seen (`None`: not yet).
    last: Option<(u32, u32)>,
    owed: u64,
    pending: Option<Pending>,
    granted_total: u64,
}

impl GrantQueue {
    /// Owed and not yet submitted.
    pub fn owed(&self) -> u64 {
        self.owed
    }

    /// A batch is under way.
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    /// Granted and confirmed so far.
    pub fn granted(&self) -> u64 {
        self.granted_total
    }

    /// The bridge's counters (rewards received, running total): what they
    /// grew by is owed now. The first look only sets where counting starts
    /// (rewards from before this game started are not granted again).
    pub fn offer(&mut self, seq: u32, total: u32) -> u32 {
        let Some((last_seq, last_total)) = self.last.replace((seq, total)) else { return 0 };
        if last_seq == seq {
            return 0;
        }
        let grown = total.wrapping_sub(last_total);
        if grown == 0 || grown > MAX_OFFER {
            // Nothing, a counter that went back (a new bridge), or garbage.
            return 0;
        }
        self.owed += u64::from(grown);
        grown
    }

    /// The bridge went away: its next counters start afresh.
    pub fn forget_bridge(&mut self) {
        self.last = None;
    }

    /// One step. `ready`: in the playable world, no loading screen, cash
    /// transactions available; `balance` and `inventory` as read now.
    pub fn step(&mut self, ready: bool, balance: Option<i64>, inventory: Option<usize>, now: f64) -> GrantStep {
        if let Some(p) = self.pending {
            if inventory != Some(p.inventory) && inventory.is_some() {
                return self.give_up(p.amount, "the local player changed");
            }
            if let Some(b) = balance
                && b >= p.expected
            {
                self.pending = None;
                self.granted_total += u64::from(p.amount);
                return GrantStep::Confirmed(p.amount);
            }
            if now - p.since > CONFIRM_MS {
                return self.give_up(p.amount, "not seen in the balance in time");
            }
            return GrantStep::Nothing;
        }
        if self.owed == 0 || !ready {
            return GrantStep::Nothing;
        }
        match balance {
            Some(b) if b < BALANCE_LIMIT => GrantStep::Submit(self.owed.min(u64::from(GRANT_BATCH)) as u32),
            Some(_) => self.give_up(0, "the balance is already at its limit"),
            None => GrantStep::Nothing,
        }
    }

    /// How the submit of [`GrantStep::Submit`] went: `before` the balance
    /// read just before it, `inventory` the one it went to.
    pub fn submitted(&mut self, amount: u32, ok: bool, before: i64, inventory: usize, now: f64) -> GrantStep {
        if !ok {
            return self.give_up(amount, "the title refused the transaction");
        }
        self.owed = self.owed.saturating_sub(u64::from(amount));
        self.pending = Some(Pending { amount, expected: before.saturating_add(i64::from(amount)), since: now, inventory });
        GrantStep::Nothing
    }

    fn give_up(&mut self, amount: u32, why: &'static str) -> GrantStep {
        let owed = std::mem::take(&mut self.owed);
        self.pending = None;
        GrantStep::GaveUp { amount, owed, why }
    }

    /// Everything still owed is dropped (the session ends); a batch under way
    /// is still watched for its confirmation.
    pub fn drop_owed(&mut self) -> u64 {
        std::mem::take(&mut self.owed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_cash_earned_in_a_mission_is_shared() {
        let mut w = PayoutWatch::default();
        assert!(w.due(0.0));
        // The first look sets the start: the cash held is never shared.
        assert_eq!(w.step(Some(50_000), true, false, true, false, 0.0), None);
        assert!(!w.due(100.0) && w.due(WATCH_EVERY_MS));
        // Earned outside a mission: not shared, the start moves.
        assert_eq!(w.step(Some(51_000), true, false, true, false, 500.0), None);
        // In a mission: shared.
        assert_eq!(w.step(Some(51_000), true, true, true, false, 1000.0), None);
        assert_eq!(w.step(Some(53_500), true, true, true, false, 1500.0), Some(2500));
        assert_eq!(w.counters(), (1, 2500));
        // Spent: nothing, and the start follows.
        assert_eq!(w.step(Some(40_000), true, true, true, false, 2000.0), None);
        assert_eq!(w.step(Some(41_000), true, true, true, false, 2500.0), Some(1000));
        // The payout landing just after the mission flag cleared still counts...
        assert_eq!(w.step(Some(141_000), true, false, true, false, 2500.0 + MISSION_TAIL_MS - 1.0), Some(100_000));
        // ...but not later.
        assert_eq!(w.step(Some(150_000), true, false, true, false, 2500.0 + MISSION_TAIL_MS), None);
        assert_eq!(w.counters(), (3, 103_500));
    }

    #[test]
    fn a_loaded_save_or_an_unknown_balance_is_never_shared() {
        let mut w = PayoutWatch::default();
        w.step(Some(1_000), true, true, true, false, 0.0);
        // A loading screen: nothing known; the start is set again after it.
        assert_eq!(w.step(Some(900_000), false, true, true, false, 500.0), None);
        assert_eq!(w.step(Some(900_000), true, true, true, false, 1000.0), None);
        assert_eq!(w.step(Some(901_000), true, true, true, false, 1500.0), Some(1000));
        assert_eq!(w.step(None, true, true, true, false, 2000.0), None);
        assert_eq!(w.step(Some(5_000_000), true, true, true, false, 2500.0), None, "the first look after an unknown one");
        // Not sharing (no partners, or turned off): the start follows anyway.
        assert_eq!(w.step(Some(5_100_000), true, true, false, false, 3000.0), None);
        assert_eq!(w.step(Some(5_100_000), true, true, true, false, 3500.0), None);
    }

    #[test]
    fn a_share_is_capped_and_the_mods_own_grants_are_never_shared() {
        let mut w = PayoutWatch::default();
        w.step(Some(0), true, true, true, false, 0.0);
        assert_eq!(w.step(Some(2_000_000), true, true, true, false, 500.0), Some(MAX_SHARE));
        // While a grant of this mod's is under way nothing is shared...
        assert_eq!(w.step(Some(2_100_000), true, true, true, true, 1000.0), None);
        // ...nor at the look after it was confirmed: it only sets the start.
        w.note_granted(100_000);
        assert_eq!(w.step(Some(2_200_000), true, true, true, false, 1500.0), None);
        assert_eq!(w.granted(), 100_000);
        // Then the host's own mission cash is shared again.
        assert_eq!(w.step(Some(2_200_300), true, true, true, false, 2000.0), Some(300));
    }

    #[test]
    fn a_reward_is_owed_once_whatever_the_looks() {
        let mut q = GrantQueue::default();
        assert_eq!(q.offer(3, 70_000), 0, "the first look only sets the start");
        assert_eq!(q.offer(3, 70_000), 0);
        assert_eq!(q.offer(4, 320_000), 250_000);
        assert_eq!(q.offer(4, 320_000), 0, "the same counters again");
        assert_eq!(q.owed(), 250_000);
        // Two rewards seen as one look.
        assert_eq!(q.offer(6, 320_300), 300);
        // A new bridge counting from 0: nothing; nor garbage.
        assert_eq!(q.offer(0, 0), 0);
        assert_eq!(q.offer(1, MAX_OFFER + 1), 0);
        q.forget_bridge();
        assert_eq!(q.offer(1, 500), 0);
        assert_eq!(q.owed(), 250_300);
        // The running total wraps.
        let mut q = GrantQueue::default();
        q.offer(1, u32::MAX - 9);
        assert_eq!(q.offer(2, 10), 20);
    }

    #[test]
    fn grants_go_in_batches_and_count_once_the_balance_shows_them() {
        let mut q = GrantQueue::default();
        q.offer(0, 0);
        q.offer(1, 250_000);
        assert_eq!(q.step(false, Some(1000), Some(0x5000), 0.0), GrantStep::Nothing, "not ready");
        assert_eq!(q.step(true, None, Some(0x5000), 0.0), GrantStep::Nothing, "balance unknown");
        assert_eq!(q.step(true, Some(1000), Some(0x5000), 0.0), GrantStep::Submit(GRANT_BATCH));
        assert_eq!(q.submitted(GRANT_BATCH, true, 1000, 0x5000, 0.0), GrantStep::Nothing);
        assert!(q.busy());
        assert_eq!(q.owed(), 150_000);
        assert_eq!(q.step(true, Some(1000), Some(0x5000), 100.0), GrantStep::Nothing, "not in the balance yet");
        assert_eq!(q.step(true, Some(101_000), Some(0x5000), 300.0), GrantStep::Confirmed(GRANT_BATCH));
        assert!(!q.busy());
        assert_eq!(q.step(true, Some(101_000), Some(0x5000), 400.0), GrantStep::Submit(GRANT_BATCH));
        q.submitted(GRANT_BATCH, true, 101_000, 0x5000, 400.0);
        // Other cash arriving at the same time still confirms it.
        assert_eq!(q.step(true, Some(205_000), Some(0x5000), 500.0), GrantStep::Confirmed(GRANT_BATCH));
        assert_eq!(q.step(true, Some(205_000), Some(0x5000), 600.0), GrantStep::Submit(50_000));
        q.submitted(50_000, true, 205_000, 0x5000, 600.0);
        assert_eq!(q.step(true, Some(255_000), Some(0x5000), 700.0), GrantStep::Confirmed(50_000));
        assert_eq!(q.granted(), 250_000);
        assert_eq!(q.step(true, Some(255_000), Some(0x5000), 800.0), GrantStep::Nothing, "nothing owed");
    }

    #[test]
    fn a_refused_unconfirmed_or_interrupted_grant_ends_what_is_owed() {
        let mut q = GrantQueue::default();
        q.offer(0, 0);
        q.offer(1, 300_000);
        let GrantStep::Submit(a) = q.step(true, Some(0), Some(0x5000), 0.0) else { panic!() };
        assert_eq!(q.submitted(a, false, 0, 0x5000, 0.0), GrantStep::GaveUp { amount: a, owed: 300_000, why: "the title refused the transaction" });
        assert_eq!((q.owed(), q.busy()), (0, false));
        // Never confirmed in time.
        q.offer(2, 600_000);
        let GrantStep::Submit(a) = q.step(true, Some(0), Some(0x5000), 1000.0) else { panic!() };
        q.submitted(a, true, 0, 0x5000, 1000.0);
        assert_eq!(q.step(true, Some(0), Some(0x5000), 1000.0 + CONFIRM_MS), GrantStep::Nothing);
        assert_eq!(
            q.step(true, Some(0), Some(0x5000), 1001.0 + CONFIRM_MS),
            GrantStep::GaveUp { amount: a, owed: 200_000, why: "not seen in the balance in time" }
        );
        // Another player (or a reloaded game) meanwhile.
        q.offer(3, 650_000);
        let GrantStep::Submit(a) = q.step(true, Some(0), Some(0x5000), 20_000.0) else { panic!() };
        q.submitted(a, true, 0, 0x5000, 20_000.0);
        assert_eq!(q.step(true, Some(0), Some(0x6000), 20_100.0), GrantStep::GaveUp { amount: a, owed: 0, why: "the local player changed" });
        // A balance at its limit is never added to.
        q.offer(4, 650_100);
        assert_eq!(q.step(true, Some(BALANCE_LIMIT), Some(0x6000), 30_000.0), GrantStep::GaveUp { amount: 0, owed: 100, why: "the balance is already at its limit" });
        // The session ends: what is owed is dropped.
        q.offer(5, 650_200);
        assert_eq!(q.drop_owed(), 100);
        assert_eq!(q.owed(), 0);
    }
}
