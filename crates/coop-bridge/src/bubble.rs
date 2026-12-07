//! OneSync-style tiered delta-sync and MTU-safe chunking for the world focus
//! bubble (`WorldNpcs` up to 48 people, `WorldVehicles` up to 24 vehicles).
//!
//! - **Tier 1 (10 Hz, [`TIER1_EVERY_MS`])**: entities within [`TIER1_RANGE_M`]
//!   (35 m) of the host, NPCs in combat/aiming/shooting/fleeing/dead or seated
//!   in a mirrored vehicle, and vehicles moving faster than [`TIER1_SPEED_MS`]
//!   (4 m/s) or with sirens on.
//! - **Tier 2 (~3.5 Hz, [`TIER2_EVERY_MS`])**: calm pedestrians and slow or
//!   parked vehicles at 35–120 m.
//! - **Delta suppression**: unchanged entities (position delta < [`DELTA_POS_M`],
//!   heading delta < [`DELTA_HEADING_RAD`], same state/weapon/seat) are skipped
//!   until [`REFRESH_EVERY_MS`] (1.5 s), which guarantees recovery from UDP loss
//!   or late joins.
//! - **Explicit scope-exit despawns**: entities leaving the host's bubble emit
//!   compact `despawns` records immediately instead of waiting for guest TTL.
//! - **MTU-safe chunking**: every emitted [`Message`] fits strictly within
//!   [`coop_proto::MAX_DATAGRAM`] (1100 B sealed).

use std::collections::BTreeMap;

use coop_proto::{
    MAX_MIRROR_NPCS, MAX_NPCS_PER_CHUNK, MAX_TRAFFIC, MAX_VEHICLES_PER_CHUNK, Message, MirrorNpc, TrafficVehicle, npc_flag, traffic_flag,
};

/// Entities within this distance of the host run at Tier 1 (m).
pub const TIER1_RANGE_M: f32 = 35.0;
/// Vehicles moving faster than this run at Tier 1 regardless of distance (m/s).
pub const TIER1_SPEED_MS: f32 = 4.0;
/// Tier 1 update cadence (ms, 10 Hz).
pub const TIER1_EVERY_MS: f64 = 100.0;
/// Tier 2 update cadence (ms, ~3.5 Hz).
pub const TIER2_EVERY_MS: f64 = 280.0;
/// Periodic refresh interval for unchanged entities (ms, loss/late-join recovery).
pub const REFRESH_EVERY_MS: f64 = 1_500.0;
/// Position delta below which an otherwise unchanged entity is suppressed (m).
pub const DELTA_POS_M: f32 = 0.15;
/// Heading/yaw delta below which an otherwise unchanged entity is suppressed (rad, 5 deg).
pub const DELTA_HEADING_RAD: f32 = 5.0_f32 * std::f32::consts::PI / 180.0;
/// Velocity delta below which a vehicle's velocity is treated as unchanged (m/s).
pub const DELTA_VEL_MS: f32 = 0.5;
/// Per-entity TTL on the guest if despawn and periodic refreshes stop arriving (ms).
pub const GUEST_ENTITY_TTL_MS: f64 = 4_500.0;
/// Host-side delta evaluation tick interval (ms, 20 Hz -> clean 100 ms Tier 1 & 280 ms Tier 2).
pub const BUBBLE_TICK_MS: f64 = 50.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Tier1,
    Tier2,
}

impl Tier {
    pub fn interval_ms(self) -> f64 {
        match self {
            Tier::Tier1 => TIER1_EVERY_MS,
            Tier::Tier2 => TIER2_EVERY_MS,
        }
    }
}

fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn angle_diff(a: f32, b: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    ((b - a + PI).rem_euclid(TAU) - PI).abs()
}

/// Classifies an NPC into Tier 1 (10 Hz) or Tier 2 (~3.5 Hz).
pub fn npc_tier(npc: &MirrorNpc, focus: [f32; 3]) -> Tier {
    let active_flags = npc_flag::HOSTILE | npc_flag::SHOOTING | npc_flag::AIMING | npc_flag::FLEEING | npc_flag::DEAD;
    if dist3(npc.position, focus) <= TIER1_RANGE_M || npc.flags & active_flags != 0 || npc.vehicle_net_id != 0 {
        Tier::Tier1
    } else {
        Tier::Tier2
    }
}

/// Classifies a vehicle into Tier 1 (10 Hz) or Tier 2 (~3.5 Hz).
pub fn vehicle_tier(v: &TrafficVehicle, focus: [f32; 3]) -> Tier {
    let speed = v.velocity[0].hypot(v.velocity[1]);
    if dist3(v.position, focus) <= TIER1_RANGE_M || speed > TIER1_SPEED_MS || v.flags & traffic_flag::SIREN != 0 {
        Tier::Tier1
    } else {
        Tier::Tier2
    }
}

/// Whether `cur` differs meaningfully from `prev` (above delta suppression thresholds).
pub fn npc_changed(prev: &MirrorNpc, cur: &MirrorNpc) -> bool {
    prev.model != cur.model
        || prev.weapon != cur.weapon
        || prev.health_pct != cur.health_pct
        || prev.flags != cur.flags
        || prev.vehicle_net_id != cur.vehicle_net_id
        || prev.seat_index != cur.seat_index
        || dist3(prev.position, cur.position) >= DELTA_POS_M
        || angle_diff(prev.heading, cur.heading) >= DELTA_HEADING_RAD
}

/// Whether `cur` differs meaningfully from `prev` (above delta suppression thresholds).
pub fn vehicle_changed(prev: &TrafficVehicle, cur: &TrafficVehicle) -> bool {
    prev.model != cur.model
        || prev.kind != cur.kind
        || prev.flags != cur.flags
        || dist3(prev.position, cur.position) >= DELTA_POS_M
        || angle_diff(prev.rotation[2], cur.rotation[2]) >= DELTA_HEADING_RAD
        || dist3(prev.velocity, cur.velocity) >= DELTA_VEL_MS
}

/// Wrapping sequence comparison (`seq` strictly ahead of `last` within half-range).
pub fn seq_newer(last: Option<u16>, seq: u16) -> bool {
    last.is_none_or(|l| {
        let ahead = seq.wrapping_sub(l);
        ahead != 0 && ahead < 0x8000
    })
}

#[derive(Debug, Clone, Copy)]
struct Sent<T> {
    state: T,
    sent_ms: f64,
}

/// Host-side tiered delta-sync planner and MTU-safe chunker.
#[derive(Debug, Clone)]
pub struct BubbleSender {
    npc_seq: u16,
    veh_seq: u16,
    sent_npcs: BTreeMap<u16, Sent<MirrorNpc>>,
    sent_vehs: BTreeMap<u16, Sent<TrafficVehicle>>,
    force_npc_refresh: bool,
    force_veh_refresh: bool,
}

impl Default for BubbleSender {
    fn default() -> BubbleSender {
        BubbleSender {
            npc_seq: 1,
            veh_seq: 1,
            sent_npcs: BTreeMap::new(),
            sent_vehs: BTreeMap::new(),
            force_npc_refresh: false,
            force_veh_refresh: false,
        }
    }
}

impl BubbleSender {
    /// Forces all currently active entities to be re-sent on the next tick
    /// (called when a new client joins so it receives the full bubble immediately).
    pub fn force_refresh(&mut self) {
        self.force_npc_refresh = true;
        self.force_veh_refresh = true;
    }

    /// Resets tracked state (e.g. when no peers remain).
    pub fn reset(&mut self) {
        self.sent_npcs.clear();
        self.sent_vehs.clear();
        self.force_npc_refresh = false;
        self.force_veh_refresh = false;
    }

    /// Evaluates the host's current NPC bubble and emits zero or more MTU-safe
    /// [`Message::WorldNpcs`] delta chunks.
    pub fn step_npcs(&mut self, focus: [f32; 3], current: &[MirrorNpc], now: f64) -> Vec<Message> {
        let current = &current[..current.len().min(MAX_MIRROR_NPCS)];
        let despawns: Vec<u16> = self.sent_npcs.keys().copied().filter(|id| !current.iter().any(|n| n.id == *id)).collect();
        for id in &despawns {
            self.sent_npcs.remove(id);
        }
        if current.is_empty() {
            self.force_npc_refresh = false;
            if despawns.is_empty() {
                return Vec::new();
            }
            let seq = self.next_npc_seq();
            return vec![Message::WorldNpcs { seq, full: true, npcs: Vec::new(), despawns: Vec::new() }];
        }

        let force = std::mem::take(&mut self.force_npc_refresh);
        let mut upserts: Vec<MirrorNpc> = Vec::new();
        for npc in current {
            let send = match self.sent_npcs.get(&npc.id) {
                None => true,
                Some(_) if force => true,
                Some(prev) if now - prev.sent_ms >= REFRESH_EVERY_MS => true,
                Some(prev) => {
                    let every = npc_tier(npc, focus).interval_ms();
                    now - prev.sent_ms >= every && npc_changed(&prev.state, npc)
                }
            };
            if send {
                self.sent_npcs.insert(npc.id, Sent { state: *npc, sent_ms: now });
                upserts.push(*npc);
            }
        }
        if upserts.is_empty() && despawns.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if upserts.is_empty() {
            let seq = self.next_npc_seq();
            out.push(Message::WorldNpcs { seq, full: false, npcs: Vec::new(), despawns });
            return out;
        }
        let mut despawns = Some(despawns);
        for chunk in upserts.chunks(MAX_NPCS_PER_CHUNK) {
            let seq = self.next_npc_seq();
            out.push(Message::WorldNpcs {
                seq,
                full: false,
                npcs: chunk.to_vec(),
                despawns: despawns.take().unwrap_or_default(),
            });
        }
        out
    }

    /// Evaluates the host's current vehicle bubble and emits zero or more
    /// MTU-safe [`Message::WorldVehicles`] delta chunks.
    pub fn step_vehicles(&mut self, focus: [f32; 3], current: &[TrafficVehicle], now: f64) -> Vec<Message> {
        let current = &current[..current.len().min(MAX_TRAFFIC)];
        let despawns: Vec<u16> = self.sent_vehs.keys().copied().filter(|id| !current.iter().any(|v| v.id == *id)).collect();
        for id in &despawns {
            self.sent_vehs.remove(id);
        }
        if current.is_empty() {
            self.force_veh_refresh = false;
            if despawns.is_empty() {
                return Vec::new();
            }
            let seq = self.next_veh_seq();
            return vec![Message::WorldVehicles { seq, full: true, vehicles: Vec::new(), despawns: Vec::new() }];
        }

        let force = std::mem::take(&mut self.force_veh_refresh);
        let mut upserts: Vec<TrafficVehicle> = Vec::new();
        for v in current {
            let send = match self.sent_vehs.get(&v.id) {
                None => true,
                Some(_) if force => true,
                Some(prev) if now - prev.sent_ms >= REFRESH_EVERY_MS => true,
                Some(prev) => {
                    let every = vehicle_tier(v, focus).interval_ms();
                    now - prev.sent_ms >= every && vehicle_changed(&prev.state, v)
                }
            };
            if send {
                self.sent_vehs.insert(v.id, Sent { state: *v, sent_ms: now });
                upserts.push(*v);
            }
        }
        if upserts.is_empty() && despawns.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if upserts.is_empty() {
            let seq = self.next_veh_seq();
            out.push(Message::WorldVehicles { seq, full: false, vehicles: Vec::new(), despawns });
            return out;
        }
        let mut despawns = Some(despawns);
        for chunk in upserts.chunks(MAX_VEHICLES_PER_CHUNK) {
            let seq = self.next_veh_seq();
            out.push(Message::WorldVehicles {
                seq,
                full: false,
                vehicles: chunk.to_vec(),
                despawns: despawns.take().unwrap_or_default(),
            });
        }
        out
    }

    fn next_npc_seq(&mut self) -> u16 {
        let s = self.npc_seq;
        self.npc_seq = self.npc_seq.wrapping_add(1);
        s
    }

    fn next_veh_seq(&mut self) -> u16 {
        let s = self.veh_seq;
        self.veh_seq = self.veh_seq.wrapping_add(1);
        s
    }
}

#[derive(Debug, Clone, Copy)]
struct Recv<T> {
    state: T,
    seq: u16,
    heard_ms: f64,
}

/// Guest-side delta reassembler: handles reordered chunks cleanly via
/// per-entity sequence numbers, explicit scope-exit despawns, and TTL expiry.
#[derive(Debug, Clone, Default)]
pub struct BubbleReceiver {
    npcs: BTreeMap<u16, Recv<MirrorNpc>>,
    npc_full_seq: Option<u16>,
    vehs: BTreeMap<u16, Recv<TrafficVehicle>>,
    veh_full_seq: Option<u16>,
}

impl BubbleReceiver {
    /// Applies an incoming `WorldNpcs` chunk; returns `true` if the guest's
    /// visible NPC set changed.
    pub fn apply_npcs(&mut self, seq: u16, full: bool, npcs: &[MirrorNpc], despawns: &[u16], now: f64) -> bool {
        if full {
            if !seq_newer(self.npc_full_seq, seq) {
                return false;
            }
            self.npc_full_seq = Some(seq);
            self.npcs.clear();
            for &npc in npcs.iter().take(MAX_MIRROR_NPCS) {
                self.npcs.insert(npc.id, Recv { state: npc, seq, heard_ms: now });
            }
            return true;
        }
        if self.npc_full_seq.is_some_and(|f| !seq_newer(Some(f), seq)) {
            return false;
        }
        let mut changed = false;
        for &id in despawns {
            if self.npcs.get(&id).is_some_and(|e| seq_newer(Some(e.seq), seq)) {
                self.npcs.remove(&id);
                changed = true;
            }
        }
        for &npc in npcs {
            match self.npcs.get_mut(&npc.id) {
                Some(entry) if seq_newer(Some(entry.seq), seq) => {
                    entry.state = npc;
                    entry.seq = seq;
                    entry.heard_ms = now;
                    changed = true;
                }
                Some(_) => {}
                None => {
                    if self.npcs.len() >= MAX_MIRROR_NPCS
                        && let Some(&oldest_id) = self.npcs.iter().min_by(|a, b| a.1.heard_ms.total_cmp(&b.1.heard_ms)).map(|(k, _)| k)
                    {
                        self.npcs.remove(&oldest_id);
                    }
                    self.npcs.insert(npc.id, Recv { state: npc, seq, heard_ms: now });
                    changed = true;
                }
            }
        }
        changed
    }

    /// Applies an incoming `WorldVehicles` chunk; returns `true` if the guest's
    /// visible vehicle set changed.
    pub fn apply_vehicles(&mut self, seq: u16, full: bool, vehicles: &[TrafficVehicle], despawns: &[u16], now: f64) -> bool {
        if full {
            if !seq_newer(self.veh_full_seq, seq) {
                return false;
            }
            self.veh_full_seq = Some(seq);
            self.vehs.clear();
            for &v in vehicles.iter().take(MAX_TRAFFIC) {
                self.vehs.insert(v.id, Recv { state: v, seq, heard_ms: now });
            }
            return true;
        }
        if self.veh_full_seq.is_some_and(|f| !seq_newer(Some(f), seq)) {
            return false;
        }
        let mut changed = false;
        for &id in despawns {
            if self.vehs.get(&id).is_some_and(|e| seq_newer(Some(e.seq), seq)) {
                self.vehs.remove(&id);
                changed = true;
            }
        }
        for &v in vehicles {
            match self.vehs.get_mut(&v.id) {
                Some(entry) if seq_newer(Some(entry.seq), seq) => {
                    entry.state = v;
                    entry.seq = seq;
                    entry.heard_ms = now;
                    changed = true;
                }
                Some(_) => {}
                None => {
                    if self.vehs.len() >= MAX_TRAFFIC
                        && let Some(&oldest_id) = self.vehs.iter().min_by(|a, b| a.1.heard_ms.total_cmp(&b.1.heard_ms)).map(|(k, _)| k)
                    {
                        self.vehs.remove(&oldest_id);
                    }
                    self.vehs.insert(v.id, Recv { state: v, seq, heard_ms: now });
                    changed = true;
                }
            }
        }
        changed
    }

    /// Drops entities that have not been refreshed for [`GUEST_ENTITY_TTL_MS`];
    /// returns `(npcs_changed, vehicles_changed)`.
    pub fn expire(&mut self, now: f64) -> (bool, bool) {
        let nb = self.npcs.len();
        self.npcs.retain(|_, e| now - e.heard_ms <= GUEST_ENTITY_TTL_MS);
        let vb = self.vehs.len();
        self.vehs.retain(|_, e| now - e.heard_ms <= GUEST_ENTITY_TTL_MS);
        (self.npcs.len() != nb, self.vehs.len() != vb)
    }

    pub fn clear(&mut self) {
        self.npcs.clear();
        self.vehs.clear();
        self.npc_full_seq = None;
        self.veh_full_seq = None;
    }

    pub fn npcs_list(&self) -> Vec<MirrorNpc> {
        self.npcs.values().map(|e| e.state).collect()
    }

    pub fn vehicles_list(&self) -> Vec<TrafficVehicle> {
        self.vehs.values().map(|e| e.state).collect()
    }

    #[cfg(test)]
    pub fn npc_count(&self) -> usize {
        self.npcs.len()
    }

    #[cfg(test)]
    pub fn vehicle_count(&self) -> usize {
        self.vehs.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coop_proto::seal;

    fn npc(id: u16, x: f32, flags: u8) -> MirrorNpc {
        MirrorNpc {
            id,
            model: 0x1000 + u64::from(id),
            position: [x, 0.0, 0.0],
            heading: 0.5,
            weapon: 0,
            health_pct: 100,
            flags,
            vehicle_net_id: 0,
            seat_index: -1,
        }
    }

    fn veh(id: u16, x: f32, speed: f32) -> TrafficVehicle {
        TrafficVehicle {
            id,
            model: 0x2000 + u64::from(id),
            kind: coop_proto::VehicleKind::Ground,
            flags: traffic_flag::OCCUPIED,
            position: [x, 0.0, 0.0],
            rotation: [0.0, 0.0, 1.0],
            velocity: [speed, 0.0, 0.0],
        }
    }

    #[test]
    fn tier_classification_matches_distance_combat_and_speed_rules() {
        let focus = [0.0; 3];
        assert_eq!(npc_tier(&npc(1, 30.0, npc_flag::AMBIENT), focus), Tier::Tier1, "within 35 m");
        assert_eq!(npc_tier(&npc(2, 80.0, npc_flag::AMBIENT), focus), Tier::Tier2, "calm far ped");
        assert_eq!(npc_tier(&npc(3, 80.0, npc_flag::HOSTILE), focus), Tier::Tier1, "combat at 80 m");
        assert_eq!(npc_tier(&npc(4, 80.0, npc_flag::FLEEING), focus), Tier::Tier1, "fleeing at 80 m");
        assert_eq!(npc_tier(&MirrorNpc { vehicle_net_id: 5, ..npc(5, 80.0, npc_flag::AMBIENT) }, focus), Tier::Tier1, "vehicle occupant");

        assert_eq!(vehicle_tier(&veh(1, 20.0, 0.0), focus), Tier::Tier1, "near parked car");
        assert_eq!(vehicle_tier(&veh(2, 80.0, 0.5), focus), Tier::Tier2, "far slow car");
        assert_eq!(vehicle_tier(&veh(3, 80.0, 10.0), focus), Tier::Tier1, "far fast car");
        assert_eq!(vehicle_tier(&TrafficVehicle { flags: traffic_flag::SIREN, ..veh(4, 90.0, 0.0) }, focus), Tier::Tier1, "siren");
    }

    #[test]
    fn delta_suppression_skips_tiny_changes_and_refreshes_at_1500_ms() {
        let mut sender = BubbleSender::default();
        let focus = [0.0; 3];
        let a = npc(1, 10.0, npc_flag::AMBIENT);
        // First time: sent immediately.
        assert_eq!(sender.step_npcs(focus, &[a], 0.0).len(), 1);
        // Tiny move (< 0.15 m) and tiny turn (< 5 deg): suppressed even past Tier 1 interval.
        let tiny = MirrorNpc { position: [10.10, 0.0, 0.0], heading: 0.5 + 0.04, ..a };
        assert!(sender.step_npcs(focus, &[tiny], 150.0).is_empty());
        // Meaningful move (>= 0.15 m) at 150 ms (>= 100 ms Tier 1): sent.
        let moved = MirrorNpc { position: [10.25, 0.0, 0.0], ..a };
        assert_eq!(sender.step_npcs(focus, &[moved], 150.0).len(), 1);
        // Calm Tier 2 ped moved at 150 ms (< 280 ms): waits until 280 ms.
        let far = npc(2, 70.0, npc_flag::AMBIENT);
        assert_eq!(sender.step_npcs(focus, &[moved, far], 150.0).len(), 1);
        let far_moved = MirrorNpc { position: [71.0, 0.0, 0.0], ..far };
        assert!(sender.step_npcs(focus, &[moved, far_moved], 300.0).is_empty(), "only 150 ms since last Tier 2 send");
        assert_eq!(sender.step_npcs(focus, &[moved, far_moved], 430.0).len(), 1, "280 ms elapsed for Tier 2");
        // Unchanged entity refreshes at 1500 ms for UDP loss recovery.
        assert!(sender.step_npcs(focus, &[moved, far_moved], 1649.0).is_empty());
        assert_eq!(sender.step_npcs(focus, &[moved, far_moved], 1650.0).len(), 1, "periodic 1.5 s refresh of npc 1");
    }

    #[test]
    fn full_48_npcs_and_24_vehicles_chunk_under_1100_bytes_and_reassemble_even_reordered() {
        let key = seal::Key::from_secret("chunk-test");
        let mut sender = BubbleSender::default();
        let mut recv = BubbleReceiver::default();
        let all_npcs: Vec<MirrorNpc> = (1..=MAX_MIRROR_NPCS as u16).map(|id| npc(id, f32::from(id) * 2.0, npc_flag::AMBIENT)).collect();
        let all_vehs: Vec<TrafficVehicle> = (1..=MAX_TRAFFIC as u16).map(|id| veh(id, f32::from(id) * 4.0, 6.0)).collect();

        let npc_msgs = sender.step_npcs([0.0; 3], &all_npcs, 0.0);
        let veh_msgs = sender.step_vehicles([0.0; 3], &all_vehs, 0.0);
        assert_eq!(npc_msgs.len(), 2, "48 NPCs split into 2 chunks of 24");
        assert_eq!(veh_msgs.len(), 2, "24 vehicles split into 2 chunks (18 + 6)");

        // Verify every single sealed datagram is <= 1100 B, and deliver chunks in REVERSE order!
        for m in npc_msgs.iter().chain(&veh_msgs).rev() {
            let (kind, body) = m.encode();
            let pkt = seal::seal(&key, seal::Header { kind, sender: 0, run: 1, number: 1 }, &body);
            assert!(pkt.len() <= coop_proto::MAX_DATAGRAM, "kind {kind}: {} B > 1100 B", pkt.len());
            let decoded = Message::decode(kind, &body).expect("valid v5 chunk");
            match decoded {
                Message::WorldNpcs { seq, full, npcs, despawns } => {
                    assert!(recv.apply_npcs(seq, full, &npcs, &despawns, 10.0));
                }
                Message::WorldVehicles { seq, full, vehicles, despawns } => {
                    assert!(recv.apply_vehicles(seq, full, &vehicles, &despawns, 10.0));
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(recv.npc_count(), MAX_MIRROR_NPCS);
        assert_eq!(recv.vehicle_count(), MAX_TRAFFIC);

        // Explicit scope-exit despawn: drop half the NPCs and 4 vehicles -> removed immediately!
        let remaining_npcs = &all_npcs[..24];
        let remaining_vehs = &all_vehs[..20];
        for m in sender.step_npcs([0.0; 3], remaining_npcs, 50.0) {
            let Message::WorldNpcs { seq, full, npcs, despawns } = m else { panic!() };
            assert!(!full && despawns.len() == 24);
            assert!(recv.apply_npcs(seq, full, &npcs, &despawns, 60.0));
        }
        for m in sender.step_vehicles([0.0; 3], remaining_vehs, 50.0) {
            let Message::WorldVehicles { seq, full, vehicles, despawns } = m else { panic!() };
            assert!(!full && despawns.len() == 4);
            assert!(recv.apply_vehicles(seq, full, &vehicles, &despawns, 60.0));
        }
        assert_eq!(recv.npc_count(), 24);
        assert_eq!(recv.vehicle_count(), 20);

        // Empty list sends a single `full: true` clear packet.
        let clear = sender.step_npcs([0.0; 3], &[], 100.0);
        assert_eq!(clear.len(), 1);
        let Message::WorldNpcs { seq, full, npcs, despawns } = &clear[0] else { panic!() };
        assert!(*full && npcs.is_empty() && despawns.is_empty());
        assert!(recv.apply_npcs(*seq, *full, npcs, despawns, 110.0));
        assert_eq!(recv.npc_count(), 0);

        // TTL expiry cleans up orphaned vehicles if the host stops refreshing.
        assert_eq!(recv.expire(10.0 + GUEST_ENTITY_TTL_MS), (false, false));
        assert_eq!(recv.expire(10.0 + GUEST_ENTITY_TTL_MS + 1.0), (false, true));
        assert_eq!(recv.vehicle_count(), 0);
    }
}
