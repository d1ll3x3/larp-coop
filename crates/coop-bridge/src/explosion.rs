//! Explosions across the session, as pure bookkeeping.
//!
//! The local game puts every explosion it saw its player cause into a ring
//! (`GameToBridge::explosions`, newest number `explosion_seq`). The bridge
//! numbers each one anew (its own `seq`) and sends
//! [`coop_proto::Message::Explosion`] at once and [`RETRIES`] more times
//! [`RETRY_MS`] apart (UDP loses packets). A receiving bridge takes each
//! `(from, seq)` once and puts it into the ring it writes for its own game
//! (`BridgeToGame::explosions`), which shows it with zero damage: the damage
//! stays the game of the player who caused it. The host relays a guest's
//! explosion to the other guests, also three times.

use coop_ipc::{ExplosionSnapshot, MAX_EXPLOSIONS, explosion_slot, new_explosions};

/// Repeats after the first send.
pub const RETRIES: u32 = 2;
/// Between two sends of one explosion (ms).
pub const RETRY_MS: f64 = 250.0;
/// Explosions remembered per sender, for telling repeats apart.
const SEEN_PER_SENDER: usize = 32;
/// At most this many sends wait at once (a burst never grows without end).
const MAX_PENDING: usize = 64;

/// One explosion to send: player `from`'s, numbered `seq` by them; `skip`:
/// a player not to send it to (the one it came from, when relayed).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Outgoing {
    pub from: u8,
    pub seq: u32,
    pub explosion: ExplosionSnapshot,
    pub skip: Option<u8>,
}

#[derive(Debug, Default)]
pub struct ExplosionRelay {
    /// The local game's ring counter as last read (`None`: not read yet).
    local_seq: Option<u32>,
    /// This bridge's own numbering of the local explosions it sent.
    sent_seq: u32,
    /// Sends still to make: (what, when).
    pending: Vec<(Outgoing, f64)>,
    /// Explosions taken: (sender, seq), the newest last.
    seen: Vec<(u8, u32)>,
    /// The ring written for the local game, its newest number, and who each came from.
    ring: [ExplosionSnapshot; MAX_EXPLOSIONS],
    ring_from: [u8; MAX_EXPLOSIONS],
    received: u32,
}

impl ExplosionRelay {
    /// The local game's ring, read at `now`: the explosions new since the last
    /// reading, numbered for sending (each sent now and [`RETRIES`] more
    /// times). `me`: this player's number in the session. The first reading
    /// only sets where counting starts (an explosion seen before this bridge
    /// started is not replayed).
    pub fn observe_local(&mut self, me: u8, seq: u32, ring: &[ExplosionSnapshot; MAX_EXPLOSIONS], now: f64) -> Vec<Outgoing> {
        let before = self.local_seq.replace(seq);
        let mut out = Vec::new();
        for (_, slot) in new_explosions(before, seq) {
            self.sent_seq = self.sent_seq.wrapping_add(1);
            let o = Outgoing { from: me, seq: self.sent_seq, explosion: ring[slot], skip: None };
            self.schedule(o, now);
            out.push(o);
        }
        out
    }

    /// The local game went away: its next ring starts afresh.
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

    /// An explosion of player `from` numbered `seq`: whether it is new (then
    /// it is in the ring for the local game). `relay`: the host also sends
    /// it on to the other guests.
    pub fn accept(&mut self, from: u8, seq: u32, explosion: ExplosionSnapshot, relay: bool, now: f64) -> bool {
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
        let slot = explosion_slot(self.received);
        self.ring[slot] = explosion;
        self.ring_from[slot] = from;
        if relay {
            self.schedule(Outgoing { from, seq, explosion, skip: Some(from) }, now);
        }
        true
    }

    fn schedule(&mut self, o: Outgoing, now: f64) {
        for k in 0..=RETRIES {
            if self.pending.len() >= MAX_PENDING {
                self.pending.remove(0);
            }
            self.pending.push((o, now + f64::from(k) * RETRY_MS));
        }
    }

    /// What the local game is told: the newest number, the ring, and who each came from.
    pub fn received(&self) -> (u32, [ExplosionSnapshot; MAX_EXPLOSIONS], [u8; MAX_EXPLOSIONS]) {
        (self.received, self.ring, self.ring_from)
    }

    /// Sends still waiting.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boom(x: f32) -> ExplosionSnapshot {
        ExplosionSnapshot { position: [x, 0.0, 1.0], exp_type: 2 }
    }

    fn ring_with(entries: &[(u32, f32)]) -> [ExplosionSnapshot; MAX_EXPLOSIONS] {
        let mut ring = [ExplosionSnapshot::default(); MAX_EXPLOSIONS];
        for (n, x) in entries {
            ring[explosion_slot(*n)] = boom(*x);
        }
        ring
    }

    #[test]
    fn local_explosions_are_numbered_and_sent_three_times_250_ms_apart() {
        let mut r = ExplosionRelay::default();
        let ring = ring_with(&[(1, 1.0), (2, 2.0), (3, 3.0)]);
        assert!(r.observe_local(1, 1, &ring, 0.0).is_empty(), "the first reading only sets the start");
        assert!(r.observe_local(1, 1, &ring, 10.0).is_empty(), "unchanged");
        let out = r.observe_local(1, 3, &ring, 1000.0);
        assert_eq!(out.iter().map(|o| (o.seq, o.explosion.position[0])).collect::<Vec<_>>(), vec![(1, 2.0), (2, 3.0)], "oldest first");
        assert!(out.iter().all(|o| o.from == 1 && o.skip.is_none()));
        assert_eq!(r.due(1000.0).len(), 2);
        assert!(r.due(1100.0).is_empty());
        assert_eq!(r.due(1250.0).len(), 2);
        assert_eq!(r.due(1500.0).len(), 2);
        assert!(r.due(9000.0).is_empty(), "three sends each, no more");
        // A game that restarts counting from 0 is not replayed.
        r.forget_local();
        assert!(r.observe_local(1, 0, &ring, 2000.0).is_empty());
        assert_eq!(r.observe_local(1, 1, &ring, 2010.0).len(), 1);
    }

    #[test]
    fn a_received_explosion_is_shown_once_whatever_the_repeats() {
        let mut r = ExplosionRelay::default();
        assert!(r.accept(2, 7, boom(5.0), false, 0.0));
        assert!(!r.accept(2, 7, boom(5.0), false, 10.0), "the repeat");
        assert!(!r.accept(2, 7, boom(5.0), false, 260.0), "the second repeat");
        assert!(r.accept(3, 7, boom(6.0), false, 300.0), "the same number from someone else");
        let (seq, ring, from) = r.received();
        assert_eq!(seq, 2);
        assert_eq!((ring[explosion_slot(1)], from[explosion_slot(1)]), (boom(5.0), 2));
        assert_eq!((ring[explosion_slot(2)], from[explosion_slot(2)]), (boom(6.0), 3));
        assert_eq!(r.pending(), 0, "a guest never relays");
        // Only the last few per sender are kept, never growing without end.
        for seq in 100..300 {
            assert!(r.accept(4, seq, boom(0.0), false, 0.0));
        }
        assert!(r.seen.iter().filter(|(f, _)| *f == 4).count() <= SEEN_PER_SENDER);
        assert!(!r.accept(4, 299, boom(0.0), false, 0.0), "a recent repeat is still known");
    }

    #[test]
    fn the_host_relays_a_guests_explosion_to_the_others_three_times() {
        let mut r = ExplosionRelay::default();
        assert!(r.accept(2, 1, boom(1.0), true, 100.0));
        let first = r.due(100.0);
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].from, first[0].seq, first[0].skip), (2, 1, Some(2)), "never back to the one it came from");
        assert_eq!(r.due(350.0).len(), 1);
        assert_eq!(r.due(600.0).len(), 1);
        assert!(r.due(10_000.0).is_empty());
        // Its repeats are not relayed again.
        assert!(!r.accept(2, 1, boom(1.0), true, 700.0));
        assert_eq!(r.pending(), 0);
        // A burst never makes the queue grow without end.
        for seq in 0..500 {
            r.accept(5, seq, boom(0.0), true, 0.0);
        }
        assert!(r.pending() <= MAX_PENDING);
    }
}
