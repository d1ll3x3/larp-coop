//! Reliable ACK channel layered over sealed UDP datagrams.
//!
//! Each reliable packet carries a 12-byte header:
//! `rel_seq: u32` (monotonic, starts at 1), `ack: u32` (highest remote
//! `rel_seq` seen), and `ack_bits: u32` (bit `k` acknowledges `ack - 1 - k`
//! for `k in 0..32`).
//!
//! Outgoing messages are retransmitted every [`RETRANSMIT_MS`] (150 ms) up to
//! [`MAX_RETRIES`] (20) times until acknowledged. Incoming messages are
//! deduplicated against the received sequence bitmask so retransmissions are
//! never delivered twice.

use std::collections::VecDeque;

/// Retransmit interval for unacknowledged reliable packets (ms).
pub const RETRANSMIT_MS: u64 = 150;
/// Maximum retransmission attempts before declaring the peer unreachable.
pub const MAX_RETRIES: u8 = 20;
/// Standalone ACK flush interval when no reliable traffic piggybacks the ACK (ms).
pub const ACK_FLUSH_MS: u64 = 30;
/// Wire size of the reliable header (`rel_seq` + `ack` + `ack_bits`).
pub const RELIABLE_HEADER_BYTES: usize = 12;

/// One unacknowledged reliable message awaiting delivery confirmation.
#[derive(Debug, Clone)]
struct Pending {
    rel_seq: u32,
    kind: u8,
    payload: Vec<u8>,
    last_sent_ms: Option<u64>,
    retries: u8,
}

/// Outbound reliable frame ready to be sealed and sent over UDP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundReliable {
    pub kind: u8,
    pub rel_seq: u32,
    pub ack: u32,
    pub ack_bits: u32,
    pub payload: Vec<u8>,
}

/// Per-peer reliable ACK channel state (both directions).
#[derive(Debug, Clone)]
pub struct ReliableChannel {
    next_seq: u32,
    pending: VecDeque<Pending>,
    /// Highest remote `rel_seq` received (0 = none yet).
    remote_ack: u32,
    /// Bit `k` (`0..32`) = 1 iff `remote_ack - 1 - k` has been received.
    remote_ack_bits: u32,
    /// Set whenever a remote reliable packet arrives and cleared once we send an ACK.
    ack_dirty: bool,
    last_ack_sent_ms: u64,
    /// Set if any pending packet exceeded [`MAX_RETRIES`].
    failed: bool,
}

impl Default for ReliableChannel {
    fn default() -> ReliableChannel {
        ReliableChannel::new()
    }
}

impl ReliableChannel {
    pub fn new() -> ReliableChannel {
        ReliableChannel {
            next_seq: 1,
            pending: VecDeque::new(),
            remote_ack: 0,
            remote_ack_bits: 0,
            ack_dirty: false,
            last_ack_sent_ms: 0,
            failed: false,
        }
    }

    /// Queues an encoded reliable message body (`kind`, `payload`) for guaranteed delivery.
    pub fn enqueue(&mut self, kind: u8, payload: Vec<u8>) -> u32 {
        let rel_seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        self.pending.push_back(Pending { rel_seq, kind, payload, last_sent_ms: None, retries: 0 });
        rel_seq
    }

    /// Current `(ack, ack_bits)` summarizing all remote reliable sequences received so far.
    pub fn ack_pair(&self) -> (u32, u32) {
        (self.remote_ack, self.remote_ack_bits)
    }

    /// Number of outbound messages still awaiting ACK.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// True if any reliable packet exhausted [`MAX_RETRIES`] without an ACK.
    pub fn has_failed(&self) -> bool {
        self.failed
    }

    /// Processes an incoming `(ack, ack_bits)` pair from the peer, retiring acknowledged packets.
    pub fn on_ack(&mut self, ack: u32, ack_bits: u32) {
        if ack == 0 {
            return;
        }
        self.pending.retain(|p| p.last_sent_ms.is_none() || !is_acked(p.rel_seq, ack, ack_bits));
    }

    /// Records an incoming reliable sequence number and returns `true` iff it is new
    /// (never processed before). Updates `(remote_ack, remote_ack_bits)` and marks ACK dirty.
    pub fn on_receive(&mut self, rel_seq: u32) -> bool {
        if rel_seq == 0 {
            return false;
        }
        self.ack_dirty = true;
        if self.remote_ack == 0 {
            self.remote_ack = rel_seq;
            self.remote_ack_bits = 0;
            return true;
        }
        if rel_seq == self.remote_ack {
            return false;
        }
        if seq_gt(rel_seq, self.remote_ack) {
            let diff = rel_seq.wrapping_sub(self.remote_ack);
            if diff <= 32 {
                self.remote_ack_bits = self.remote_ack_bits.checked_shl(diff).unwrap_or(0) | (1u32 << (diff - 1));
            } else {
                self.remote_ack_bits = 0;
            }
            self.remote_ack = rel_seq;
            true
        } else {
            let diff = self.remote_ack.wrapping_sub(rel_seq);
            if diff > 32 {
                return false;
            }
            let bit = 1u32 << (diff - 1);
            if self.remote_ack_bits & bit != 0 {
                return false;
            }
            self.remote_ack_bits |= bit;
            true
        }
    }

    /// Returns every queued packet that should be sent now (first send or retransmit).
    /// Marks `ack_dirty = false` whenever at least one packet is emitted (ACK piggybacked).
    pub fn poll_sends(&mut self, now_ms: u64) -> Vec<OutboundReliable> {
        let mut out = Vec::new();
        let (ack, ack_bits) = self.ack_pair();
        let mut drop_failed = false;
        // The peer can only acknowledge its newest packet and 32 predecessors.
        // Count sequence distance, not queue length: selective ACKs leave holes.
        let oldest = self.pending.front().map_or(0, |p| p.rel_seq);
        for p in &mut self.pending {
            if p.rel_seq.wrapping_sub(oldest) > u32::BITS {
                break;
            }
            let due = match p.last_sent_ms {
                None => true,
                Some(t) => now_ms.saturating_sub(t) >= RETRANSMIT_MS,
            };
            if !due {
                continue;
            }
            if p.retries >= MAX_RETRIES {
                self.failed = true;
                drop_failed = true;
                continue;
            }
            p.last_sent_ms = Some(now_ms);
            p.retries = p.retries.saturating_add(1);
            out.push(OutboundReliable { kind: p.kind, rel_seq: p.rel_seq, ack, ack_bits, payload: p.payload.clone() });
        }
        if drop_failed {
            self.pending.retain(|p| p.retries < MAX_RETRIES);
        }
        if !out.is_empty() {
            self.ack_dirty = false;
            self.last_ack_sent_ms = now_ms;
        }
        out
    }

    /// Returns `Some((ack, ack_bits))` when we have unacknowledged received packets
    /// that were not piggybacked onto an outgoing reliable message.
    pub fn poll_standalone_ack(&mut self, now_ms: u64) -> Option<(u32, u32)> {
        if self.ack_dirty && self.remote_ack != 0 && now_ms.saturating_sub(self.last_ack_sent_ms) >= ACK_FLUSH_MS {
            self.ack_dirty = false;
            self.last_ack_sent_ms = now_ms;
            Some((self.remote_ack, self.remote_ack_bits))
        } else {
            None
        }
    }

    /// Forces an immediate standalone ACK check regardless of [`ACK_FLUSH_MS`].
    pub fn take_immediate_ack(&mut self, now_ms: u64) -> Option<(u32, u32)> {
        if self.ack_dirty && self.remote_ack != 0 {
            self.ack_dirty = false;
            self.last_ack_sent_ms = now_ms;
            Some((self.remote_ack, self.remote_ack_bits))
        } else {
            None
        }
    }
}

/// Wrap-safe comparison: `a` strictly newer than `b` in 32-bit sequence space.
pub fn seq_gt(a: u32, b: u32) -> bool {
    a != b && a.wrapping_sub(b) < 0x8000_0000
}

/// Whether `seq` is acknowledged by `(ack, ack_bits)`.
pub fn is_acked(seq: u32, ack: u32, ack_bits: u32) -> bool {
    if seq == ack {
        return true;
    }
    if seq_gt(ack, seq) {
        let diff = ack.wrapping_sub(seq);
        if diff <= 32 {
            return (ack_bits & (1u32 << (diff - 1))) != 0;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_burst_recovers_first_lost_message_after_reordered_acknowledgements() {
        for first in [1, u32::MAX - 15] {
            let mut tx = ReliableChannel { next_seq: first, ..Default::default() };
            let mut rx = ReliableChannel::new();
            for index in 0..128 {
                tx.enqueue(16, vec![index]);
            }
            let mut delivered = Vec::new();
            for step in 0..30 {
                let now = step * 200;
                let batch = tx.poll_sends(now);
                for packet in batch.iter().rev() {
                    if step == 0 && packet.rel_seq == first { continue; }
                    if rx.on_receive(packet.rel_seq) {
                        delivered.push(packet.payload[0]);
                    }
                }
                if let Some((ack, bits)) = rx.take_immediate_ack(now) && step != 1 {
                    tx.on_ack(ack, bits);
                }
                if tx.pending_len() == 0 { break; }
            }
            delivered.sort_unstable();
            assert_eq!(delivered.len(), 128);
            assert_eq!(delivered, (0..128).collect::<Vec<_>>());
            assert!(!tx.has_failed());
            assert_eq!(tx.pending_len(), 0);
        }
    }

    #[test]
    fn ack_jump_by_exactly_32_keeps_only_the_previous_high_bit() {
        let mut rx = ReliableChannel::new();
        assert!(rx.on_receive(1));
        assert!(rx.on_receive(2));
        assert!(rx.on_receive(34));
        assert_eq!(rx.ack_pair(), (34, 1 << 31));
        assert!(!rx.on_receive(2));
        assert!(rx.on_receive(33));
    }

    #[test]
    fn ack_bitmask_retires_in_order_and_out_of_order_packets() {
        let mut tx = ReliableChannel::new();
        let mut rx = ReliableChannel::new();
        let s1 = tx.enqueue(16, vec![1]);
        let s2 = tx.enqueue(16, vec![2]);
        let s3 = tx.enqueue(16, vec![3]);
        assert_eq!((s1, s2, s3), (1, 2, 3));
        let sent = tx.poll_sends(0);
        assert_eq!(sent.len(), 3);

        // Packet 2 dropped; 1 and 3 arrive out of order.
        assert!(rx.on_receive(3));
        assert!(rx.on_receive(1));
        assert!(!rx.on_receive(3), "duplicate suppressed");
        assert!(!rx.on_receive(1), "duplicate suppressed");
        let (ack, bits) = rx.ack_pair();
        assert_eq!(ack, 3);
        assert_eq!(bits, 0b10, "seq 1 is ack-2 -> bit 1");

        tx.on_ack(ack, bits);
        assert_eq!(tx.pending_len(), 1, "only seq 2 remains unacked");

        // Before 150 ms: no retransmit yet.
        assert!(tx.poll_sends(RETRANSMIT_MS - 1).is_empty());
        // At 150 ms: seq 2 retransmits.
        let retry = tx.poll_sends(RETRANSMIT_MS);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].rel_seq, 2);

        // seq 2 arrives and completes delivery.
        assert!(rx.on_receive(2));
        let (ack2, bits2) = rx.take_immediate_ack(RETRANSMIT_MS).unwrap();
        assert_eq!((ack2, bits2), (3, 0b11));
        tx.on_ack(ack2, bits2);
        assert_eq!(tx.pending_len(), 0);
        assert!(!tx.has_failed());
    }

    #[test]
    fn simulated_50_percent_packet_loss_delivers_all_messages_once() {
        let mut a = ReliableChannel::new();
        let mut b = ReliableChannel::new();
        for i in 0..25u8 {
            a.enqueue(21, vec![i, i.wrapping_mul(3)]);
        }
        let mut delivered = Vec::new();
        let mut rng = 0x1234_5678u32;
        let mut next_bit = || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng & 1 == 0
        };

        for step in 0..200u64 {
            let now = step * 50;
            for pkt in a.poll_sends(now) {
                if next_bit() && b.on_receive(pkt.rel_seq) {
                    delivered.push(pkt.payload[0]);
                }
            }
            if let Some((ack, bits)) = b.poll_standalone_ack(now)
                && next_bit()
            {
                a.on_ack(ack, bits);
            }
            if a.pending_len() == 0 {
                break;
            }
        }
        delivered.sort_unstable();
        assert_eq!(delivered, (0..25u8).collect::<Vec<_>>());
        assert!(!a.has_failed());
    }

    #[test]
    fn unacknowledged_packet_fails_after_max_retries() {
        let mut tx = ReliableChannel::new();
        tx.enqueue(16, vec![42]);
        for i in 0..u64::from(MAX_RETRIES) {
            assert_eq!(tx.poll_sends(i * RETRANSMIT_MS).len(), 1);
            assert!(!tx.has_failed());
        }
        assert!(tx.poll_sends(u64::from(MAX_RETRIES) * RETRANSMIT_MS).is_empty());
        assert!(tx.has_failed());
        assert_eq!(tx.pending_len(), 0);
    }
}
