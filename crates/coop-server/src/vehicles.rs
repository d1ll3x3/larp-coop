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

/// Two registrations of the same model this near are the same vehicle (m).
pub const DEDUP_SAME_M: f32 = 3.0;
/// An owner this far from its vehicle hands it over to a closer player (m).
pub const MIGRATE_FAR_M: f32 = 150.0;
/// The closer player must be at least this much closer (m): no ping-pong.
pub const MIGRATE_HYSTERESIS_M: f32 = 10.0;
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
}

impl VehicleRegistry {
    pub fn new() -> VehicleRegistry {
        VehicleRegistry { next_id: 1, map: BTreeMap::new() }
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
        if let Some(e) = self.map.values().find(|e| e.model == model && dist(e.pos, pos) < DEDUP_SAME_M) {
            return Registered::Existing(e.net_id);
        }
        if self.map.len() >= MAX_VEHICLES {
            return Registered::Full;
        }
        let net_id = self.alloc_id();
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
        let Some(e) = self.map.get_mut(&st.net_id) else { return false };
        if e.owner_id != sender {
            return false;
        }
        e.pos = st.pos;
        e.vel = st.vel;
        e.rot = st.rot;
        e.flags = st.flags;
        e.last_state_ms = now_ms;
        true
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
            return true;
        }
        false
    }

    /// Ownership migration and stale cleanup, given everyone connected now.
    pub fn migrate(&mut self, players: &[PlayerAt], now_ms: u64) -> Vec<RegistryEvent> {
        let mut out = Vec::new();
        if players.is_empty() {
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
            } else {
                None
            };
            if let Some(owner) = new_owner.filter(|o| *o != e.owner_id) {
                e.owner_id = owner;
                out.push(RegistryEvent::OwnerChanged { net_id: e.net_id, new_owner_id: owner });
            }
        }
        for id in gone {
            self.map.remove(&id);
            out.push(RegistryEvent::Despawned { net_id: id });
        }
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
}
