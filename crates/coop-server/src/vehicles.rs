//! Authoritative shared-vehicle registry with atomic network ownership.
//!
//! Every shared vehicle has exactly one owner at any time: the player whose
//! game simulates it for real and streams its `VehicleState`. Everyone else
//! shows a proxy driven by that stream. Ownership moves only here:
//!
//! - [`VehicleRegistry::register`]: a client drives a vehicle with no network
//!   id; it gets a canonical `net_id` (or, when the same model already stands
//!   within [`DEDUP_SAME_M`], that vehicle's id: never a duplicate).
//! - [`VehicleRequestControl`](coop_proto::ReliableMsg::VehicleRequestControl):
//!   [`VehicleRegistry::request_control`] hands it over atomically unless its
//!   owner is the one driving it.
//! - [`VehicleRegistry::migrate`]: the driver always owns; an owner who left
//!   hands over to an occupant or the nearest player; an owner farther than
//!   [`MIGRATE_FAR_M`] hands over to a player clearly closer.
//! - Only the owner's states are accepted ([`VehicleRegistry::apply_state`]).

use std::collections::BTreeMap;

use coop_proto::{DRIVER_SEAT, MAX_VEHICLES, VehicleKind, VehicleState};

/// Two registrations of the same ground/bike/air model this near are the same vehicle (m).
pub const DEDUP_SAME_M: f32 = 3.0;
/// Two registrations of the same boat model this near are the same boat (m),
/// absorbing ocean wave drift between players so hulls never duplicate on water.
pub const DEDUP_BOAT_M: f32 = 6.0;
/// An owner this far from its vehicle hands it over to a closer player (m).
pub const MIGRATE_FAR_M: f32 = 150.0;
/// The closer player must be at least this much closer (m): no ping-pong.
pub const MIGRATE_HYSTERESIS_M: f32 = 10.0;
/// When an empty/driverless vehicle receives zero `VehicleState` updates from its owner for
/// this long (e.g. owner dropped past `MAX_OWNED` or stopped simulating it), hand it over to
/// an occupant or nearby active player instead of freezing collisions for 120 s (ms).
pub const STALE_OWNER_HANDOFF_MS: u64 = 5_000;
/// Minimum cooldown between silent-owner fallback handoffs on the same vehicle (ms),
/// preventing ping-pong if neither peer currently streams it.
pub const HANDOFF_COOLDOWN_MS: u64 = 10_000;
/// A vehicle nobody sits in and nobody streamed for this long is dropped (ms).
pub const STALE_EMPTY_MS: u64 = 120_000;

#[derive(Debug, Clone, PartialEq)]
pub struct VehicleEntry {
    pub net_id: u32,
    pub owner_id: u8,
    pub tag: u32,
    pub model: u64,
    pub kind: VehicleKind,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub rot: [f32; 3],
    pub flags: u16,
    pub last_state_ms: u64,
    pub last_state_time_ms: u32,
    pub last_state_seq: u32,
    pub last_state_owner: u8,
    pub last_handoff_ms: u64,
    /// `(player, seat)` as their own `PlayerState` says.
    pub occupants: Vec<(u8, i8)>,
}

impl VehicleEntry {
    pub fn driver(&self) -> Option<u8> {
        self.occupants.iter().find(|(_, s)| *s == DRIVER_SEAT).map(|(p, _)| *p)
    }
}

/// What [`VehicleRegistry::register`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registered {
    /// A new shared vehicle.
    New(u32),
    /// The vehicle was already shared (same tag, or same model right there).
    Existing(u32),
    /// The registry is full ([`MAX_VEHICLES`]).
    Full,
}

/// A change everyone must hear about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryEvent {
    OwnerChanged { net_id: u32, new_owner_id: u8 },
    Despawned { net_id: u32 },
}

/// A connected player as the registry sees them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayerAt {
    pub id: u8,
    pub pos: Option<[f32; 3]>,
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

#[derive(Debug, Clone, Default)]
pub struct VehicleRegistry {
    next_id: u32,
    map: BTreeMap<u32, VehicleEntry>,
    /// Highest accepted `VehicleState` packet number per `(net_id, owner_id)`
    /// together with the owner `run` that produced it.
    last_state_pkt: BTreeMap<(u32, u8), (u32, u32)>,
}

impl VehicleRegistry {
    pub fn new() -> VehicleRegistry {
        VehicleRegistry { next_id: 1, map: BTreeMap::new(), last_state_pkt: BTreeMap::new() }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn get(&self, net_id: u32) -> Option<&VehicleEntry> {
        self.map.get(&net_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &VehicleEntry> {
        self.map.values()
    }

    fn alloc_id(&mut self) -> u32 {
        loop {
            let id = self.next_id.max(1);
            self.next_id = id.wrapping_add(1).max(1);
            if !self.map.contains_key(&id) {
                return id;
            }
        }
    }

    /// `owner` drives a vehicle of `model` with no network id at `pos`.
    #[allow(clippy::too_many_arguments)]
    pub fn register(&mut self, owner: u8, tag: u32, model: u64, kind: VehicleKind, pos: [f32; 3], heading: f32, now_ms: u64) -> Registered {
        if let Some(e) = self.map.values().find(|e| e.owner_id == owner && e.tag == tag && e.model == model && tag != 0) {
            return Registered::Existing(e.net_id);
        }
        let dedup_m = if kind == VehicleKind::Boat { DEDUP_BOAT_M } else { DEDUP_SAME_M };
        if let Some(e) = self.map.values().find(|e| e.model == model && dist(e.pos, pos) < dedup_m) {
            return Registered::Existing(e.net_id);
        }
        if self.map.len() >= MAX_VEHICLES {
            return Registered::Full;
        }
        let net_id = self.alloc_id();
        self.last_state_pkt.retain(|&(vid, _), _| vid != net_id);
        self.map.insert(
            net_id,
            VehicleEntry {
                net_id,
                owner_id: owner,
                tag,
                model,
                kind,
                pos,
                vel: [0.0; 3],
                rot: [0.0, 0.0, heading],
                flags: 0,
                last_state_ms: now_ms,
                last_state_time_ms: 0,
                last_state_seq: 0,
                last_state_owner: 0,
                last_handoff_ms: now_ms,
                occupants: vec![(owner, DRIVER_SEAT)],
            },
        );
        Registered::New(net_id)
    }

    /// `requester` asks to own `net_id`: the new owner, or `None` (unknown,
    /// already theirs, its owner is driving it, another connected player still
    /// reports the driver seat: never a friendly carjack, or mission-locked).
    ///
    /// The open-world rule: whoever sits in an empty driver seat drives and
    /// owns it. A `MISSION_LOCKED` flag (possibly stale, from a mission entity
    /// or an older build) only refuses a request that is not for a free wheel.
    pub fn request_control(&mut self, requester: u8, net_id: u32, seat: i8) -> Option<u8> {
        let e = self.map.get_mut(&net_id)?;
        if e.owner_id == requester {
            return None;
        }
        let other_driver = e.driver().filter(|d| *d != requester);
        if other_driver.is_some() {
            return None;
        }
        let free_wheel = seat == DRIVER_SEAT;
        if e.flags & coop_proto::vflag::MISSION_LOCKED != 0 && !free_wheel {
            return None;
        }
        e.owner_id = requester;
        e.occupants.retain(|(p, _)| *p != requester);
        e.occupants.push((requester, seat));
        Some(requester)
    }

    /// A state from `sender`: kept (and to be relayed) only from the owner.
    pub fn apply_state(&mut self, sender: u8, st: &VehicleState, now_ms: u64) -> bool {
        self.apply_state_inner(sender, None, st, now_ms)
    }

    /// A state from `sender` carrying its authenticated `(owner_run, pkt_num)`:
    /// kept (and to be relayed) only from the current owner and only when
    /// `pkt_num` is wrap-aware newer than the last accepted state for this
    /// vehicle in the same owner run.
    pub fn apply_state_pkt(&mut self, sender: u8, owner_run: u32, pkt_num: u32, st: &VehicleState, now_ms: u64) -> bool {
        self.apply_state_inner(sender, Some((owner_run, pkt_num)), st, now_ms)
    }

    fn apply_state_inner(&mut self, sender: u8, pkt: Option<(u32, u32)>, st: &VehicleState, now_ms: u64) -> bool {
        let Some(e) = self.map.get_mut(&st.net_id) else { return false };
        if e.owner_id != sender {
            return false;
        }
        if let Some((owner_run, pkt_num)) = pkt {
            let key = (st.net_id, sender);
            if let Some(&(prev_run, prev_pkt)) = self.last_state_pkt.get(&key)
                && prev_run == owner_run
                && !coop_proto::reliable::seq_gt(pkt_num, prev_pkt)
            {
                return false;
            }
            self.last_state_pkt.insert(key, (owner_run, pkt_num));
        }
        e.pos = st.pos;
        e.vel = st.vel;
        e.rot = st.rot;
        e.flags = st.flags;
        e.last_state_ms = now_ms;
        e.last_state_time_ms = st.time_ms;
        e.last_state_seq = st.seq;
        e.last_state_owner = sender;
        true
    }

    /// Records a monotonic packet-number floor for `(net_id, owner_id)` in `owner_run`
    /// so delayed `VehicleState` packets from an earlier tenure or before registration
    /// cannot rewind the vehicle even if the owner had never delivered a state before.
    pub fn advance_owner_state_floor(&mut self, net_id: u32, owner_id: u8, owner_run: u32, floor_pkt: u32) {
        if !self.map.contains_key(&net_id) {
            return;
        }
        let key = (net_id, owner_id);
        match self.last_state_pkt.get(&key) {
            Some(&(prev_run, prev_pkt)) if prev_run == owner_run && !coop_proto::reliable::seq_gt(floor_pkt, prev_pkt) => {}
            _ => {
                self.last_state_pkt.insert(key, (owner_run, floor_pkt));
            }
        }
    }

    /// Drops per-vehicle state packet cursors for `owner_id` (on peer
    /// disconnect or same-endpoint reconnect with a fresh run).
    pub fn clear_owner_state_pkt(&mut self, owner_id: u8) {
        self.last_state_pkt.retain(|&(_, pid), _| pid != owner_id);
    }

    #[cfg(test)]
    pub(crate) fn set_next_id_for_test(&mut self, next: u32) {
        self.next_id = next.max(1);
    }

    #[cfg(test)]
    pub(crate) fn state_pkt_len(&self) -> usize {
        self.last_state_pkt.len()
    }

    /// Where `player` sits now (from their `PlayerState`), or `None` on foot.
    pub fn set_occupancy(&mut self, player: u8, seat: Option<(u32, i8)>) {
        for e in self.map.values_mut() {
            e.occupants.retain(|(p, _)| *p != player);
        }
        if let Some((net_id, seat)) = seat
            && let Some(e) = self.map.get_mut(&net_id)
        {
            // Never let a conflicting PlayerState evict the active owner from the driver seat
            // (prevents ownership ping-pong when two peers momentarily claim seat -1).
            if seat == DRIVER_SEAT && e.driver() == Some(e.owner_id) && e.owner_id != player {
                return;
            }
            // A seat holds one player: the newest word wins.
            e.occupants.retain(|(_, s)| *s != seat);
            e.occupants.push((player, seat));
        }
    }

    /// The owner says the vehicle is gone: whether it was removed.
    pub fn despawn(&mut self, sender: u8, net_id: u32) -> bool {
        if self.map.get(&net_id).is_some_and(|e| e.owner_id == sender) {
            self.map.remove(&net_id);
            self.last_state_pkt.retain(|&(vid, _), _| vid != net_id);
            return true;
        }
        false
    }

    /// Ownership migration and stale cleanup, given everyone connected now.
    pub fn migrate(&mut self, players: &[PlayerAt], now_ms: u64) -> Vec<RegistryEvent> {
        let mut out = Vec::new();
        if players.is_empty() {
            self.last_state_pkt.clear();
            for id in std::mem::take(&mut self.map).into_keys() {
                out.push(RegistryEvent::Despawned { net_id: id });
            }
            return out;
        }
        let present = |id: u8| players.iter().any(|p| p.id == id);
        let pos_of = |id: u8| players.iter().find(|p| p.id == id).and_then(|p| p.pos);
        let mut gone = Vec::new();
        for e in self.map.values_mut() {
            e.occupants.retain(|(p, _)| present(*p));
            if e.occupants.is_empty() && now_ms.saturating_sub(e.last_state_ms) >= STALE_EMPTY_MS {
                gone.push(e.net_id);
                continue;
            }
            let nearest = |exclude: Option<u8>| {
                players
                    .iter()
                    .filter(|p| Some(p.id) != exclude)
                    .filter_map(|p| p.pos.map(|at| (p.id, dist(at, e.pos))))
                    .min_by(|a, b| a.1.total_cmp(&b.1))
            };
            let owner_silent = now_ms.saturating_sub(e.last_state_ms) >= STALE_OWNER_HANDOFF_MS
                && now_ms.saturating_sub(e.last_handoff_ms) >= HANDOFF_COOLDOWN_MS;
            let new_owner = if let Some(driver) = e.driver().filter(|d| *d != e.owner_id) {
                Some(driver)
            } else if !present(e.owner_id) {
                e.occupants.first().map(|(p, _)| *p).or_else(|| nearest(None).map(|(id, _)| id)).or_else(|| players.first().map(|p| p.id))
            } else if e.driver().is_none()
                && let Some(owner_d) = pos_of(e.owner_id).map(|at| dist(at, e.pos))
                && owner_d > MIGRATE_FAR_M
            {
                e.occupants
                    .first()
                    .map(|(p, _)| *p)
                    .or_else(|| nearest(Some(e.owner_id)).filter(|(_, d)| *d + MIGRATE_HYSTERESIS_M < owner_d).map(|(id, _)| id))
            } else if e.driver().is_none() && owner_silent {
                e.occupants
                    .first()
                    .map(|(p, _)| *p)
                    .or_else(|| nearest(Some(e.owner_id)).filter(|(_, d)| *d <= MIGRATE_FAR_M).map(|(id, _)| id))
            } else {
                None
            };
            if let Some(owner) = new_owner.filter(|o| *o != e.owner_id) {
                e.owner_id = owner;
                e.last_state_ms = now_ms;
                e.last_handoff_ms = now_ms;
                out.push(RegistryEvent::OwnerChanged { net_id: e.net_id, new_owner_id: owner });
            }
        }
        for id in gone {
            self.map.remove(&id);
            out.push(RegistryEvent::Despawned { net_id: id });
        }
        self.last_state_pkt.retain(|&(vid, pid), _| self.map.contains_key(&vid) && present(pid));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(id: u8, x: f32) -> PlayerAt {
        PlayerAt { id, pos: Some([x, 0.0, 0.0]) }
    }

    #[test]
    fn registration_assigns_canonical_ids_and_never_duplicates() {
        let mut r = VehicleRegistry::new();
        let a = r.register(1, 10, 0xca5, VehicleKind::Ground, [0.0; 3], 0.0, 0);
        assert_eq!(a, Registered::New(1));
        // The same tag again (a retransmitted register) is the same vehicle.
        assert_eq!(r.register(1, 10, 0xca5, VehicleKind::Ground, [50.0, 0.0, 0.0], 0.0, 0), Registered::Existing(1));
        // Another player registering the same model right there gets the same id.
        assert_eq!(r.register(2, 77, 0xca5, VehicleKind::Ground, [1.0, 1.0, 0.0], 0.0, 0), Registered::Existing(1));
        // A different model there, or the same model far away, is a new vehicle.
        assert_eq!(r.register(2, 78, 0xb1e, VehicleKind::Bike, [1.0, 1.0, 0.0], 0.0, 0), Registered::New(2));
        assert_eq!(r.register(2, 79, 0xca5, VehicleKind::Ground, [100.0, 0.0, 0.0], 0.0, 0), Registered::New(3));
        assert_eq!(r.len(), 3);
        for i in 0..20u32 {
            let _ = r.register(3, 100 + i, 0x5000 + u64::from(i), VehicleKind::Ground, [i as f32 * 10.0, 500.0, 0.0], 0.0, 0);
        }
        assert_eq!(r.len(), MAX_VEHICLES);
        assert_eq!(r.register(3, 999, 0x9999, VehicleKind::Air, [0.0, -900.0, 0.0], 0.0, 0), Registered::Full);
    }

    #[test]
    fn the_driver_seat_is_never_taken_from_a_teammate_who_still_drives() {
        let mut r = VehicleRegistry::new();
        let Registered::New(id) = r.register(1, 7, 0xabc, VehicleKind::Ground, [0.0; 3], 0.0, 0) else { panic!() };
        // Player 2 drives (reported), player 1 still owns: player 3 asking for the wheel is refused.
        r.set_occupancy(1, None);
        r.set_occupancy(2, Some((id, DRIVER_SEAT)));
        assert_eq!(r.request_control(3, id, DRIVER_SEAT), None);
        // The driver itself may take control (the usual handoff).
        assert_eq!(r.request_control(2, id, DRIVER_SEAT), Some(2));
        // The owner (2) drives: nobody else gets the wheel.
        assert_eq!(r.request_control(3, id, DRIVER_SEAT), None);
        // The driver steps out: free to take.
        r.set_occupancy(2, None);
        assert_eq!(r.request_control(3, id, DRIVER_SEAT), Some(3));
    }

    #[test]
    fn control_transfers_atomically_unless_the_owner_drives() {
        let mut r = VehicleRegistry::new();
        let Registered::New(id) = r.register(1, 1, 0xca5, VehicleKind::Ground, [0.0; 3], 0.0, 0) else { panic!() };
        // Owner 1 sits in the driver seat: a request from 2 is refused.
        r.set_occupancy(1, Some((id, DRIVER_SEAT)));
        assert_eq!(r.request_control(2, id, DRIVER_SEAT), None);
        assert_eq!(r.get(id).unwrap().owner_id, 1);
        // Owner 1 gets out; 2 takes the wheel and asks: granted, once.
        r.set_occupancy(1, None);
        assert_eq!(r.request_control(2, id, DRIVER_SEAT), Some(2));
        assert_eq!(r.request_control(2, id, DRIVER_SEAT), None, "already theirs");
        assert_eq!(r.get(id).unwrap().owner_id, 2);
        assert_eq!(r.request_control(2, 999, DRIVER_SEAT), None, "unknown vehicle");
        // Only the owner's states count; the old owner's are dropped.
        let st = VehicleState { net_id: id, owner_id: 1, pos: [5.0, 0.0, 0.0], ..VehicleState::default() };
        assert!(!r.apply_state(1, &st, 10));
        assert!(r.apply_state(2, &st, 10));
        assert_eq!(r.get(id).unwrap().pos, [5.0, 0.0, 0.0]);
        // Only the owner may despawn it.
        assert!(!r.despawn(1, id));
        assert!(r.despawn(2, id));
        assert!(r.is_empty());
    }

    #[test]
    fn ownership_migrates_on_disconnect_distance_and_driving() {
        let mut r = VehicleRegistry::new();
        let Registered::New(id) = r.register(1, 1, 0xca5, VehicleKind::Ground, [0.0; 3], 0.0, 0) else { panic!() };
        r.set_occupancy(1, None);
        // Owner nearby: nothing moves.
        assert!(r.migrate(&[at(1, 5.0), at(2, 3.0)], 100).is_empty());
        // Owner 200 m away and player 2 right beside: handed over.
        assert_eq!(r.migrate(&[at(1, 200.0), at(2, 3.0)], 200), vec![RegistryEvent::OwnerChanged { net_id: id, new_owner_id: 2 }]);
        // Player 1 sits down as the driver: the driver always owns.
        r.set_occupancy(1, Some((id, DRIVER_SEAT)));
        assert_eq!(r.migrate(&[at(1, 0.0), at(2, 3.0)], 300), vec![RegistryEvent::OwnerChanged { net_id: id, new_owner_id: 1 }]);
        // The owner disconnects while player 2 is a passenger: 2 inherits it.
        r.set_occupancy(2, Some((id, 0)));
        assert_eq!(r.migrate(&[at(2, 0.0)], 400), vec![RegistryEvent::OwnerChanged { net_id: id, new_owner_id: 2 }]);
        assert_eq!(r.get(id).unwrap().occupants, vec![(2, 0)]);
        // Barely closer is not enough (hysteresis).
        r.set_occupancy(2, None);
        assert!(r.migrate(&[at(2, 151.0), at(3, 145.0)], 500).is_empty());
        // Everyone gone: the registry empties.
        assert_eq!(r.migrate(&[], 600), vec![RegistryEvent::Despawned { net_id: id }]);
        assert!(r.is_empty());
    }

    #[test]
    fn an_empty_driver_seat_is_taken_even_with_a_stale_mission_lock() {
        let mut r = VehicleRegistry::new();
        let Registered::New(id) = r.register(1, 3, 0xb1e, VehicleKind::Bike, [0.0; 3], 0.0, 0) else { panic!() };
        // The owner rode it and published MISSION_LOCKED (stale), then stepped off.
        let st = VehicleState { net_id: id, owner_id: 1, flags: coop_proto::vflag::MISSION_LOCKED, ..VehicleState::default() };
        assert!(r.apply_state(1, &st, 10));
        r.set_occupancy(1, None);
        // A passenger request is still refused on the lock ...
        assert_eq!(r.request_control(2, id, 0), None);
        assert_eq!(r.get(id).unwrap().owner_id, 1);
        // ... but whoever sits at the empty wheel drives and owns it.
        assert_eq!(r.request_control(2, id, DRIVER_SEAT), Some(2));
        assert_eq!(r.get(id).unwrap().owner_id, 2);
        // The requester's own occupancy report arriving first is no obstacle.
        let Registered::New(id2) = r.register(1, 4, 0xca5, VehicleKind::Ground, [50.0, 0.0, 0.0], 0.0, 0) else { panic!() };
        assert!(r.apply_state(1, &VehicleState { net_id: id2, owner_id: 1, flags: coop_proto::vflag::MISSION_LOCKED, ..VehicleState::default() }, 20));
        r.set_occupancy(1, None);
        r.set_occupancy(2, Some((id2, DRIVER_SEAT)));
        assert_eq!(r.request_control(2, id2, DRIVER_SEAT), Some(2));
        // Someone else at the wheel always wins, lock or not.
        r.set_occupancy(3, Some((id, DRIVER_SEAT)));
        assert_eq!(r.request_control(1, id, DRIVER_SEAT), None);
    }

    #[test]
    fn empty_vehicles_nobody_streams_are_dropped() {
        let mut r = VehicleRegistry::new();
        let Registered::New(id) = r.register(1, 1, 0xca5, VehicleKind::Ground, [0.0; 3], 0.0, 0) else { panic!() };
        r.set_occupancy(1, None);
        assert!(r.migrate(&[at(1, 1.0)], STALE_EMPTY_MS - 1).is_empty());
        assert!(r.apply_state(1, &VehicleState { net_id: id, owner_id: 1, ..VehicleState::default() }, STALE_EMPTY_MS));
        assert!(r.migrate(&[at(1, 1.0)], STALE_EMPTY_MS + 10).is_empty(), "fresh state keeps it");
        assert_eq!(r.migrate(&[at(1, 1.0)], 2 * STALE_EMPTY_MS + 10), vec![RegistryEvent::Despawned { net_id: id }]);
    }

    #[test]
    fn active_owner_driver_seat_cannot_be_ping_ponged_by_conflicting_occupancy() {
        let mut r = VehicleRegistry::new();
        let Registered::New(id) = r.register(1, 9, 0xb1e, VehicleKind::Bike, [0.0; 3], 0.0, 0) else { panic!() };
        r.set_occupancy(1, Some((id, DRIVER_SEAT)));
        // Peer 2 sends a conflicting PlayerState claiming seat -1 while owner 1 is actively driving.
        r.set_occupancy(2, Some((id, DRIVER_SEAT)));
        assert_eq!(r.get(id).unwrap().driver(), Some(1));
        assert!(r.migrate(&[at(1, 0.0), at(2, 0.0)], 100).is_empty(), "zero ownership ping-pong");
        assert_eq!(r.get(id).unwrap().owner_id, 1);
    }

    #[test]
    fn vehicle_state_pkt_ordering_isolates_vehicles_runs_transfers_wrap_and_lifetimes() {
        let mut r = VehicleRegistry::new();
        let Registered::New(v1) = r.register(1, 10, 0xca5, VehicleKind::Ground, [0.0; 3], 0.0, 0) else { panic!() };
        let Registered::New(v2) = r.register(1, 11, 0xb1e, VehicleKind::Bike, [50.0, 0.0, 0.0], 0.0, 0) else { panic!() };

        let st = |net_id, x, flags| VehicleState { net_id, owner_id: 1, pos: [x, 0.0, 0.0], flags, ..VehicleState::default() };

        // Same owner, same run: pkt 5 accepted, stale pkt 4 and duplicate pkt 5 rejected.
        assert!(r.apply_state_pkt(1, 10, 5, &st(v1, 50.0, 0x1), 100));
        assert_eq!(r.get(v1).unwrap().pos[0], 50.0);
        assert_eq!(r.get(v1).unwrap().last_state_ms, 100);
        assert!(!r.apply_state_pkt(1, 10, 4, &st(v1, 40.0, 0x2), 110));
        assert!(!r.apply_state_pkt(1, 10, 5, &st(v1, 45.0, 0x2), 115));
        assert_eq!(r.get(v1).unwrap().pos[0], 50.0);
        assert_eq!(r.get(v1).unwrap().flags, 0x1);
        assert_eq!(r.get(v1).unwrap().last_state_ms, 100);
        assert!(r.apply_state_pkt(1, 10, 6, &st(v1, 60.0, 0x3), 120));
        assert_eq!(r.get(v1).unwrap().pos[0], 60.0);

        // Other vehicle from same owner/run accepts lower pkt 3, then rejects pkt 2.
        assert!(r.apply_state_pkt(1, 10, 3, &st(v2, 30.0, 0), 125));
        assert_eq!(r.get(v2).unwrap().pos[0], 30.0);
        assert!(!r.apply_state_pkt(1, 10, 2, &st(v2, 20.0, 0), 130));
        assert_eq!(r.get(v2).unwrap().pos[0], 30.0);
        assert!(r.apply_state_pkt(1, 10, 4, &st(v2, 35.0, 0), 135));
        assert_eq!(r.get(v2).unwrap().pos[0], 35.0);

        // Non-owner and unknown vehicle states never leak ordering metadata.
        assert_eq!(r.state_pkt_len(), 2);
        assert!(!r.apply_state_pkt(2, 20, 1, &st(v1, 99.0, 0), 140));
        assert!(!r.apply_state_pkt(1, 10, 9, &st(999, 99.0, 0), 140));
        assert_eq!(r.state_pkt_len(), 2);

        // Wrap-aware 32-bit sequence ordering on v1 (advance around the ring in valid half-space steps).
        assert!(r.apply_state_pkt(1, 10, 0x7000_0000, &st(v1, 65.0, 0), 145));
        assert!(r.apply_state_pkt(1, 10, 0xd000_0000, &st(v1, 68.0, 0), 148));
        assert!(r.apply_state_pkt(1, 10, u32::MAX - 1, &st(v1, 70.0, 0), 150));
        assert!(r.apply_state_pkt(1, 10, u32::MAX, &st(v1, 71.0, 0), 160));
        assert!(r.apply_state_pkt(1, 10, 1, &st(v1, 72.0, 0), 170));
        assert!(!r.apply_state_pkt(1, 10, u32::MAX, &st(v1, 69.0, 0), 180));
        assert!(!r.apply_state_pkt(1, 10, 0, &st(v1, 68.0, 0), 185));
        assert!(r.apply_state_pkt(1, 10, 2, &st(v1, 73.0, 0), 190));
        assert_eq!(r.get(v1).unwrap().pos[0], 73.0);

        // Owner transfer 1 -> 2: new owner starts fresh in its own run; old owner is rejected.
        r.set_occupancy(1, None);
        assert_eq!(r.request_control(2, v1, DRIVER_SEAT), Some(2));
        assert!(r.apply_state_pkt(2, 20, 2, &st(v1, 80.0, 0), 200));
        assert!(!r.apply_state_pkt(2, 20, 1, &st(v1, 79.0, 0), 205));
        assert!(!r.apply_state_pkt(1, 10, 3, &st(v1, 99.0, 0), 210));
        assert_eq!(r.get(v1).unwrap().pos[0], 80.0);

        // Owner transfer back 2 -> 1 in same run 10: stale pre-transfer pkt 1 is still blocked, pkt 3 accepted.
        r.set_occupancy(2, None);
        assert_eq!(r.request_control(1, v1, DRIVER_SEAT), Some(1));
        assert!(!r.apply_state_pkt(1, 10, 1, &st(v1, 75.0, 0), 220));
        assert!(r.apply_state_pkt(1, 10, 3, &st(v1, 85.0, 0), 225));
        assert_eq!(r.get(v1).unwrap().pos[0], 85.0);

        // Legitimate reconnect with a new owner run resets ordering cleanly without growing metadata.
        let before_reconnect = r.state_pkt_len();
        assert!(r.apply_state_pkt(1, 11, 1, &st(v1, 90.0, 0), 230));
        assert_eq!(r.state_pkt_len(), before_reconnect);
        assert!(!r.apply_state_pkt(1, 11, 1, &st(v1, 89.0, 0), 235));
        assert!(r.apply_state_pkt(1, 11, 2, &st(v1, 91.0, 0), 240));

        // Explicit owner clear (reconnect/disconnect) and despawn/migrate keep metadata bounded.
        r.clear_owner_state_pkt(1);
        assert_eq!(r.state_pkt_len(), 1, "only owner 2's entry for v1 remains");
        assert!(r.apply_state_pkt(1, 12, 1, &st(v1, 92.0, 0), 250));
        assert!(r.despawn(1, v1));
        assert_eq!(r.state_pkt_len(), 0, "despawning v1 drops all owner cursors for v1");

        // Stale empty cleanup and player disconnect in migrate prune remaining cursors.
        assert!(r.apply_state_pkt(1, 12, 2, &st(v2, 40.0, 0), 300));
        assert_eq!(r.state_pkt_len(), 1);
        r.set_occupancy(1, None);
        assert_eq!(r.migrate(&[at(2, 0.0)], 400), vec![RegistryEvent::OwnerChanged { net_id: v2, new_owner_id: 2 }]);
        assert_eq!(r.state_pkt_len(), 0, "disconnected owner 1 pruned during migrate");
        assert!(r.apply_state_pkt(2, 20, 5, &st(v2, 41.0, 0), 410));
        assert_eq!(r.state_pkt_len(), 1);
        assert_eq!(r.migrate(&[], 500), vec![RegistryEvent::Despawned { net_id: v2 }]);
        assert_eq!(r.state_pkt_len(), 0, "empty session clears all cursors");
    }

    #[test]
    fn owner_state_floor_blocks_aba_without_prior_state_preserves_other_vehicle_wraps_and_recycles() {
        let mut r = VehicleRegistry::new();
        let Registered::New(v1) = r.register(1, 10, 0xca5, VehicleKind::Ground, [0.0; 3], 0.0, 0) else { panic!() };
        let Registered::New(v2) = r.register(1, 11, 0xb1e, VehicleKind::Bike, [50.0, 0.0, 0.0], 0.0, 0) else { panic!() };
        let st = |net_id, owner_id, x| VehicleState { net_id, owner_id, pos: [x, 0.0, 0.0], ..VehicleState::default() };

        // A never delivers a VehicleState for v1 before yielding to B, then regains v1 at pkt 20.
        r.set_occupancy(1, None);
        assert_eq!(r.request_control(2, v1, DRIVER_SEAT), Some(2));
        assert!(r.apply_state_pkt(2, 20, 5, &st(v1, 2, 80.0), 100));
        r.set_occupancy(2, None);
        assert_eq!(r.request_control(1, v1, DRIVER_SEAT), Some(1));
        r.advance_owner_state_floor(v1, 1, 10, 20);
        // Delayed first-tenure pkt 11 for v1 is blocked, while interleaved v2 pkt 19 stays accepted.
        assert!(!r.apply_state_pkt(1, 10, 11, &st(v1, 1, 5.0), 110));
        assert_eq!(r.get(v1).unwrap().pos[0], 80.0);
        assert!(r.apply_state_pkt(1, 10, 19, &st(v2, 1, 55.0), 115));
        assert_eq!(r.get(v2).unwrap().pos[0], 55.0);
        assert!(r.apply_state_pkt(1, 10, 21, &st(v1, 1, 85.0), 120));
        assert_eq!(r.get(v1).unwrap().pos[0], 85.0);

        // Wrap-aware floor advancement across u32::MAX -> 2.
        r.advance_owner_state_floor(v1, 1, 10, 0x7000_0000);
        r.advance_owner_state_floor(v1, 1, 10, 0xd000_0000);
        r.advance_owner_state_floor(v1, 1, 10, u32::MAX - 1);
        r.advance_owner_state_floor(v1, 1, 10, 2);
        assert!(!r.apply_state_pkt(1, 10, u32::MAX, &st(v1, 1, 1.0), 130));
        assert!(r.apply_state_pkt(1, 10, 3, &st(v1, 1, 90.0), 135));

        // Despawn + recycled net_id clears prior floor cleanly and accepts new vehicle states.
        assert!(r.despawn(1, v1));
        r.set_next_id_for_test(v1);
        let Registered::New(recycled) = r.register(1, 99, 0x999, VehicleKind::Ground, [10.0, 0.0, 0.0], 0.0, 200) else { panic!() };
        assert_eq!(recycled, v1, "test must force recycled net_id");
        r.advance_owner_state_floor(recycled, 1, 10, 1);
        assert!(r.apply_state_pkt(1, 10, 2, &st(recycled, 1, 15.0), 210));
        assert_eq!(r.get(recycled).unwrap().pos[0], 15.0);
    }

    #[test]
    fn boat_registration_dedups_within_6m_wave_drift_while_ground_keeps_3m() {
        let mut r = VehicleRegistry::new();
        let Registered::New(boat) = r.register(1, 1, 0xb0a7, VehicleKind::Boat, [0.0, 0.0, 1.0], 0.0, 100) else {
            panic!()
        };
        // Same boat drifted 4.8 m on waves -> MUST deduplicate to the same canonical net_id!
        assert_eq!(
            r.register(2, 2, 0xb0a7, VehicleKind::Boat, [4.8, 0.0, 1.2], 0.0, 120),
            Registered::Existing(boat)
        );
        // Same boat model 7.5 m away is a distinct boat.
        assert!(matches!(
            r.register(2, 3, 0xb0a7, VehicleKind::Boat, [7.5, 0.0, 1.0], 0.0, 130),
            Registered::New(_)
        ));
        // Two identical ground cars parked 4.5 m apart remain distinct (>= DEDUP_SAME_M = 3.0 m).
        let Registered::New(car1) = r.register(1, 4, 0xca5, VehicleKind::Ground, [50.0, 0.0, 3.0], 0.0, 140) else {
            panic!()
        };
        let Registered::New(car2) = r.register(2, 5, 0xca5, VehicleKind::Ground, [54.5, 0.0, 3.0], 0.0, 150) else {
            panic!()
        };
        assert_ne!(car1, car2);
    }

    #[test]
    fn silent_empty_owner_hands_over_after_5s_with_10s_cooldown_and_zero_ping_pong() {
        let mut r = VehicleRegistry::new();
        let Registered::New(boat) = r.register(1, 1, 0xb0a7, VehicleKind::Boat, [10.0, 0.0, 1.0], 0.0, 0) else {
            panic!()
        };
        // Owner #1 exits the last seat and stays nearby (15 m), while #2 stands right on deck (11 m).
        r.set_occupancy(1, None);
        let st = VehicleState { net_id: boat, owner_id: 1, pos: [10.0, 0.0, 1.0], ..VehicleState::default() };
        // While Owner #1 keeps streaming (at t=10_000 ms), ownership MUST stay stable on #1 (zero thrash!).
        assert!(r.apply_state(1, &st, 10_000));
        assert!(r.migrate(&[at(1, 15.0), at(2, 11.0)], 12_000).is_empty());
        assert_eq!(r.get(boat).unwrap().owner_id, 1);

        // Owner #1 stops streaming the empty boat for >= 5 s (STALE_OWNER_HANDOFF_MS): hands off cleanly to #2!
        let ev = r.migrate(&[at(1, 15.0), at(2, 11.0)], 15_100);
        assert_eq!(ev, vec![RegistryEvent::OwnerChanged { net_id: boat, new_owner_id: 2 }]);
        assert_eq!(r.get(boat).unwrap().owner_id, 2);

        // Even if #2 is briefly silent during the 10 s cooldown, ownership MUST NOT ping-pong back to #1!
        assert!(r.migrate(&[at(1, 15.0), at(2, 11.0)], 21_000).is_empty());
        assert_eq!(r.get(boat).unwrap().owner_id, 2);
    }
}
