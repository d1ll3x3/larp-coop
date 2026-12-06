//! Packets only holders of the session secret can read or make.
//!
//! ```text
//! 0  magic 'L'       4  sender's run (random per process start), LE u32
//! 1  version         8  packet number within that run, LE u32
//! 2  kind           12  body, enciphered
//! 3  sender         ..  16-byte tag over header and enciphered body
//! ```
//!
//! Two keys come from the secret (BLAKE3 `derive_key`, one context each).
//! The body is XORed with the XOF stream of `keyed_hash(cipher, header)`;
//! the header never repeats (numbered packets, a new random run per start),
//! so no stream is reused. The tag is the first 16 bytes of
//! `keyed_hash(tag, header || body)`, compared in constant time.
//! [`ReplayGuard`] then takes each `(sender, run, number)` at most once,
//! with a 64-packet window per `(sender, run)`.
//!
//! This keeps a session private from whoever lacks the secret; it does not
//! stand against a member of the session (all share the secret).

use crate::VERSION;

pub const HEADER: usize = 12;
pub const TAG: usize = 16;
/// The largest packet either end sends or takes.
pub const MAX_PACKET: usize = 1400;
pub const MAGIC: u8 = b'L';

/// The two keys of a session.
#[derive(Clone)]
pub struct Key {
    cipher: [u8; 32],
    tag: [u8; 32],
}

impl Key {
    pub fn from_secret(secret: &str) -> Key {
        Key {
            cipher: blake3::derive_key("larp-coop 2026-12 v1 body cipher", secret.as_bytes()),
            tag: blake3::derive_key("larp-coop 2026-12 v1 packet tag", secret.as_bytes()),
        }
    }
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(..)")
    }
}

/// The clear part of a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: u8,
    pub sender: u8,
    pub run: u32,
    pub number: u32,
}

impl Header {
    pub fn bytes(&self) -> [u8; HEADER] {
        let mut b = [0u8; HEADER];
        b[0] = MAGIC;
        b[1] = VERSION;
        b[2] = self.kind;
        b[3] = self.sender;
        b[4..8].copy_from_slice(&self.run.to_le_bytes());
        b[8..12].copy_from_slice(&self.number.to_le_bytes());
        b
    }
}

fn cipher(key: &Key, header: &[u8; HEADER], body: &mut [u8]) {
    let mut stream = blake3::Hasher::new_keyed(&key.cipher).update(header).finalize_xof();
    let mut pad = [0u8; 64];
    for chunk in body.chunks_mut(64) {
        stream.fill(&mut pad[..chunk.len()]);
        for (b, p) in chunk.iter_mut().zip(pad) {
            *b ^= p;
        }
    }
}

fn tag(key: &Key, header: &[u8; HEADER], body: &[u8]) -> [u8; TAG] {
    let hash = blake3::Hasher::new_keyed(&key.tag).update(header).update(body).finalize();
    let mut out = [0u8; TAG];
    out.copy_from_slice(&hash.as_bytes()[..TAG]);
    out
}

/// Constant-time equality: every byte is looked at whatever differs.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The packet for `body` under `header`.
pub fn seal(key: &Key, header: Header, body: &[u8]) -> Vec<u8> {
    let head = header.bytes();
    let mut packet = Vec::with_capacity(HEADER + body.len() + TAG);
    packet.extend(head);
    packet.extend(body);
    cipher(key, &head, &mut packet[HEADER..]);
    let t = tag(key, &head, &packet[HEADER..]);
    packet.extend(t);
    packet
}

/// Why a datagram was not opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    /// Too short, too long, or not this protocol's magic.
    Malformed,
    /// Another protocol version.
    Version(u8),
    /// The tag does not match: another secret, or a changed packet.
    BadAuth,
}

/// The header and body of `packet`, if it was made with `key`.
pub fn open(key: &Key, packet: &[u8]) -> Result<(Header, Vec<u8>), OpenError> {
    if packet.len() < HEADER + TAG || packet.len() > MAX_PACKET {
        return Err(OpenError::Malformed);
    }
    let (head, rest) = packet.split_first_chunk::<HEADER>().ok_or(OpenError::Malformed)?;
    let (body, given) = rest.split_at(rest.len() - TAG);
    if head[0] != MAGIC {
        return Err(OpenError::Malformed);
    }
    if head[1] != VERSION {
        return Err(OpenError::Version(head[1]));
    }
    if !same(&tag(key, head, body), given) {
        return Err(OpenError::BadAuth);
    }
    let mut body = body.to_vec();
    cipher(key, head, &mut body);
    Ok((
        Header {
            kind: head[2],
            sender: head[3],
            run: u32::from_le_bytes(head[4..8].try_into().expect("4 bytes")),
            number: u32::from_le_bytes(head[8..12].try_into().expect("4 bytes")),
        },
        body,
    ))
}

/// A run for this process: random, so headers never repeat across starts.
pub fn new_run() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    h.write_u32(std::process::id());
    (h.finish() as u32).max(1)
}

/// Which packet numbers of one `(sender, run)` were taken: each at most
/// once, and none 64 or more behind the newest.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReplayWindow {
    newest: u32,
    seen: u64,
    any: bool,
}

impl ReplayWindow {
    /// Whether packet `number` is new; if so it is now taken.
    pub fn take(&mut self, number: u32) -> bool {
        if !self.any {
            *self = ReplayWindow { newest: number, seen: 1, any: true };
            return true;
        }
        if number > self.newest {
            let ahead = number - self.newest;
            self.seen = if ahead >= 64 { 0 } else { self.seen << ahead };
            self.seen |= 1;
            self.newest = number;
            return true;
        }
        let behind = self.newest - number;
        if behind >= 64 || self.seen & (1 << behind) != 0 {
            return false;
        }
        self.seen |= 1 << behind;
        true
    }
}

/// Replay windows for every `(sender, run)` heard from, at most
/// [`ReplayGuard::CAPACITY`] (the least recently used goes first).
#[derive(Debug, Default)]
pub struct ReplayGuard {
    windows: Vec<((u8, u32), ReplayWindow, u64)>,
    clock: u64,
}

impl ReplayGuard {
    pub const CAPACITY: usize = 64;

    /// Whether the packet `header` names is new; if so it is now taken.
    pub fn take(&mut self, header: &Header) -> bool {
        self.clock += 1;
        let key = (header.sender, header.run);
        if let Some(entry) = self.windows.iter_mut().find(|e| e.0 == key) {
            entry.2 = self.clock;
            return entry.1.take(header.number);
        }
        if self.windows.len() >= Self::CAPACITY
            && let Some(oldest) = self.windows.iter().enumerate().min_by_key(|(_, e)| e.2).map(|(i, _)| i)
        {
            self.windows.swap_remove(oldest);
        }
        let mut window = ReplayWindow::default();
        let fresh = window.take(header.number);
        self.windows.push((key, window, self.clock));
        fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(number: u32) -> Header {
        Header { kind: 3, sender: 2, run: 0x1234_5678, number }
    }

    #[test]
    fn a_packet_opens_with_its_secret_only() {
        let key = Key::from_secret("friends only");
        let body: Vec<u8> = (0..200u8).collect();
        let packet = seal(&key, header(9), &body);
        assert_eq!(packet.len(), HEADER + 200 + TAG);
        assert!(!packet.windows(16).any(|w| w == &body[..16]), "body in the clear");
        assert_eq!(open(&key, &packet), Ok((header(9), body)));
        assert_eq!(open(&Key::from_secret("friends only "), &packet), Err(OpenError::BadAuth));
        assert_eq!(open(&Key::from_secret(""), &packet), Err(OpenError::BadAuth));
    }

    #[test]
    fn every_single_bit_flip_is_refused() {
        let key = Key::from_secret("pw");
        let packet = seal(&key, header(1), b"where I am, 20 times a second");
        for i in 0..packet.len() {
            for bit in 0..8 {
                let mut bad = packet.clone();
                bad[i] ^= 1 << bit;
                assert!(open(&key, &bad).is_err(), "byte {i} bit {bit}");
            }
        }
        assert_eq!(open(&key, &packet[..packet.len() - 1]), Err(OpenError::BadAuth));
        assert_eq!(open(&key, &[]), Err(OpenError::Malformed));
        assert_eq!(open(&key, &[0u8; MAX_PACKET + 1]), Err(OpenError::Malformed));
        let mut other_version = packet.clone();
        other_version[1] = VERSION + 1;
        assert_eq!(open(&key, &other_version), Err(OpenError::Version(VERSION + 1)));
    }

    #[test]
    fn no_two_packets_share_a_stream() {
        let key = Key::from_secret("pw");
        let a = seal(&key, header(1), &[0u8; 32]);
        let b = seal(&key, header(2), &[0u8; 32]);
        assert_ne!(a[HEADER..HEADER + 32], b[HEADER..HEADER + 32]);
        let other_run = seal(&key, Header { run: 1, ..header(1) }, &[0u8; 32]);
        assert_ne!(a[HEADER..HEADER + 32], other_run[HEADER..HEADER + 32]);
    }

    #[test]
    fn a_number_is_taken_once_and_late_ones_within_the_window() {
        let mut w = ReplayWindow::default();
        assert!(w.take(10));
        assert!(!w.take(10), "duplicate");
        assert!(w.take(12));
        assert!(w.take(11), "late but new (reordered)");
        assert!(!w.take(11));
        assert!(w.take(500));
        assert!(!w.take(12), "too old to tell");
        assert!(!w.take(436), "64 behind");
        assert!(w.take(437));
        assert!(!w.take(437));
    }

    #[test]
    fn the_guard_keeps_one_window_per_sender_and_run() {
        let mut g = ReplayGuard::default();
        let h = |sender, run, number| Header { kind: 1, sender, run, number };
        assert!(g.take(&h(1, 7, 5)));
        assert!(!g.take(&h(1, 7, 5)));
        // Same number from another sender or another run is its own packet.
        assert!(g.take(&h(2, 7, 5)));
        assert!(g.take(&h(1, 8, 5)));
        assert!(!g.take(&h(1, 8, 5)));
        // Reordering within one run.
        assert!(g.take(&h(1, 7, 9)));
        assert!(g.take(&h(1, 7, 6)));
        assert!(!g.take(&h(1, 7, 6)));
        // Capacity is bounded.
        for run in 100..300 {
            g.take(&h(3, run, 1));
        }
        assert!(g.windows.len() <= ReplayGuard::CAPACITY);
    }

    #[test]
    fn new_runs_differ() {
        let runs: std::collections::HashSet<u32> = (0..64).map(|_| new_run()).collect();
        assert!(runs.len() > 60);
        assert!(!runs.contains(&0));
    }
}
