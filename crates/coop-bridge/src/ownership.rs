//! Host-authoritative network vehicle registry and explicit ownership tracking.
//!
//! Every vehicle occupied by any player in the session is assigned one unique
//! canonical `net_id: u16` (never 0) by the host, along with an explicit
//! driver `owner: Option<u8>`. When a player enters an existing nearby vehicle
//! of the same model (within a class-appropriate radius), they reconcile onto
//! its canonical `net_id` instead of creating a duplicate. Ownership transfers
//! cleanly when a new player takes the driver seat after the prior owner exits
//! or moves to a passenger seat.

use coop_proto::{PlayerState, VehicleKind, flag};

/// An abandoned vehicle (no occupants) is forgotten after this long (ms).
pub const VEHICLE_STALE_MS: f64 = 30_000.0;
/// Driver ownership is considered vacant if the owner has not reported
/// driving this vehicle for this long (ms).
pub const OWNER_TIMEOUT_MS: f64 = 2_000.0;

/// Maximum distance (m) within which two reports of the same vehicle model
/// reconcile onto the same canonical network vehicle ID.
pub fn reconcile_radius(kind: VehicleKind) -> f32 {
    match kind {
        VehicleKind::Ground | VehicleKind::Bike => 18.0,
        VehicleKind::Boat | VehicleKind::Air => 32.0,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NetVehicle {
    pub net_id: u16,
    pub model: u64,
    pub kind: VehicleKind,
    pub owner: Option<u8>,
    pub owner_seen_ms: f64,
    pub last_pos: [f32; 3],
    pub last_seen_ms: f64,
}

/// Host-authoritative table of networked vehicles.
#[derive(Debug, Default)]
pub struct VehicleRegistry {
    next_id: u16,
    vehicles: Vec<NetVehicle>,
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

impl VehicleRegistry {
    /// Reconciles `player`'s reported `state` on the host, stamping the
    /// authoritative `vehicle.net_id` onto `state` (or releasing ownership when
    /// the player is on foot).
    pub fn observe(&mut self, player: u8, state: &mut PlayerState, now_ms: f64) {
        self.prune(now_ms);
        if !state.has(flag::IN_VEHICLE) || state.vehicle.model == 0 {
            self.release_player(player);
            return;
        }
        let v = &mut state.vehicle;
        let radius = reconcile_radius(v.kind);

        // A driver never lands on a vehicle someone else is driving right now:
        // two players at two wheels are two vehicles, however close they are.
        let driving = v.seat == -1;
        let taken = |e: &NetVehicle| driving && e.owner.is_some_and(|o| o != player) && now_ms - e.owner_seen_ms <= OWNER_TIMEOUT_MS;

        // 1. Exact net_id match (if known & same model) or nearest same-model vehicle within radius.
        let found_idx = if v.net_id != 0 {
            self.vehicles.iter().position(|e| e.net_id == v.net_id && e.model == v.model && !taken(e))
        } else {
            None
        }
        .or_else(|| {
            self.vehicles
                .iter()
                .enumerate()
                // The wider of the two kinds: a passenger whose game calls a known boat a car still finds it.
                .filter(|(_, e)| e.model == v.model && !taken(e) && dist(e.last_pos, v.position) <= radius.max(reconcile_radius(e.kind)))
                .min_by(|(_, a), (_, b)| dist(a.last_pos, v.position).total_cmp(&dist(b.last_pos, v.position)))
                .map(|(i, _)| i)
        });

        let idx = match found_idx {
            Some(i) => i,
            None => {
                let net_id = self.alloc_id();
                self.vehicles.push(NetVehicle {
                    net_id,
                    model: v.model,
                    kind: v.kind,
                    owner: None,
                    owner_seen_ms: now_ms,
                    last_pos: v.position,
                    last_seen_ms: now_ms,
                });
                self.vehicles.len() - 1
            }
        };

        let chosen_id = self.vehicles[idx].net_id;
        // Release any other vehicle this player previously owned.
        for other in &mut self.vehicles {
            if other.net_id != chosen_id && other.owner == Some(player) {
                other.owner = None;
            }
        }

        let entry = &mut self.vehicles[idx];
        entry.last_seen_ms = now_ms;
        // Prefer non-ground classification if either occupant detects Boat/Air/Bike.
        if v.kind != VehicleKind::Ground {
            entry.kind = v.kind;
        } else {
            v.kind = entry.kind;
        }

        let owner_stale = entry.owner.is_some() && now_ms - entry.owner_seen_ms > OWNER_TIMEOUT_MS;
        if owner_stale {
            entry.owner = None;
        }

        if v.seat == -1 {
            // Driver seat: claim ownership if vacant, or refresh if already owner.
            if entry.owner.is_none() || entry.owner == Some(player) {
                entry.owner = Some(player);
                entry.owner_seen_ms = now_ms;
                entry.last_pos = v.position;
            }
        } else {
            // Passenger seat: release driver ownership if this player previously drove it.
            if entry.owner == Some(player) {
                entry.owner = None;
            }
            if entry.owner.is_none() {
                entry.last_pos = v.position;
            }
        }

        v.net_id = chosen_id;
    }

    /// Releases driver ownership when a player disconnects or leaves their vehicle.
    pub fn release_player(&mut self, player: u8) {
        for v in &mut self.vehicles {
            if v.owner == Some(player) {
                v.owner = None;
            }
        }
    }

    #[cfg(test)]
    pub fn get(&self, net_id: u16) -> Option<&NetVehicle> {
        self.vehicles.iter().find(|v| v.net_id == net_id)
    }

    /// How many network vehicles the host knows of (for the status file).
    pub fn len(&self) -> usize {
        self.vehicles.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.vehicles.is_empty()
    }

    fn prune(&mut self, now_ms: f64) {
        self.vehicles.retain(|v| now_ms - v.last_seen_ms <= VEHICLE_STALE_MS);
    }

    fn alloc_id(&mut self) -> u16 {
        loop {
            self.next_id = self.next_id.wrapping_add(1);
            let id = self.next_id;
            if id != 0 && !self.vehicles.iter().any(|v| v.net_id == id) {
                return id;
            }
        }
    }
}

/// A guest's bridge never hears its own vehicle's network id from the host,
/// but it hears the host-stamped states of everyone riding in that same
/// vehicle: the id of the nearest remote vehicle of the same model within
/// [`reconcile_radius`] of the local one (`0`: nobody rides with the local
/// player, so nobody here needs the id).
pub fn infer_local_net_id<'a>(local: &PlayerState, remotes: impl IntoIterator<Item = &'a PlayerState>) -> u16 {
    if !local.has(flag::IN_VEHICLE) || local.vehicle.model == 0 {
        return 0;
    }
    let mine = &local.vehicle;
    remotes
        .into_iter()
        .filter(|r| r.has(flag::IN_VEHICLE) && r.vehicle.net_id != 0 && r.vehicle.model == mine.model)
        .map(|r| (r.vehicle.net_id, dist(r.vehicle.position, mine.position), r.vehicle.kind))
        .filter(|(_, d, kind)| *d <= reconcile_radius(if mine.kind != VehicleKind::Ground { mine.kind } else { *kind }))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map_or(0, |(id, _, _)| id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use coop_proto::VehicleState;

    fn driving(model: u64, pos: [f32; 3], seat: i8, kind: VehicleKind) -> PlayerState {
        PlayerState {
            flags: flag::IN_VEHICLE,
            position: pos,
            vehicle: VehicleState { model, position: pos, seat, kind, ..VehicleState::default() },
            ..PlayerState::default()
        }
    }

    #[test]
    fn two_players_in_same_vehicle_reconcile_to_one_net_id_and_transfer_ownership() {
        let mut reg = VehicleRegistry::default();
        let mut host = driving(0xabc, [100.0, 200.0, 10.0], -1, VehicleKind::Ground);
        reg.observe(0, &mut host, 1000.0);
        let id = host.vehicle.net_id;
        assert_ne!(id, 0);
        assert_eq!(reg.get(id).unwrap().owner, Some(0));

        // Guest boards as passenger 12 m off (moving car at 134 ms RTT): same net_id, no duplicate!
        let mut guest = driving(0xabc, [112.0, 200.0, 10.0], 0, VehicleKind::Ground);
        reg.observe(1, &mut guest, 1050.0);
        assert_eq!(guest.vehicle.net_id, id);
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.get(id).unwrap().owner, Some(0));

        // Host exits; guest moves to driver seat -> clean ownership transfer to player 1!
        let mut host_foot = PlayerState::default();
        reg.observe(0, &mut host_foot, 1100.0);
        assert_eq!(reg.get(id).unwrap().owner, None);

        guest.vehicle.seat = -1;
        reg.observe(1, &mut guest, 1150.0);
        assert_eq!(guest.vehicle.net_id, id);
        assert_eq!(reg.get(id).unwrap().owner, Some(1));
    }

    #[test]
    fn boats_and_aircraft_reconcile_with_wider_radius_and_preserve_kind() {
        let mut reg = VehicleRegistry::default();
        let mut p0 = driving(0xb0a7, [0.0, 0.0, 0.5], -1, VehicleKind::Boat);
        reg.observe(0, &mut p0, 0.0);
        let id = p0.vehicle.net_id;

        let mut p1 = driving(0xb0a7, [25.0, 0.0, 0.5], 0, VehicleKind::Ground);
        reg.observe(1, &mut p1, 100.0);
        assert_eq!(p1.vehicle.net_id, id);
        assert_eq!(p1.vehicle.kind, VehicleKind::Boat);

        // Abandoned vehicle expires cleanly after VEHICLE_STALE_MS.
        reg.observe(0, &mut PlayerState::default(), VEHICLE_STALE_MS + 500.0);
        assert!(reg.is_empty());
    }

    #[test]
    fn two_drivers_side_by_side_in_the_same_model_get_two_net_ids() {
        let mut reg = VehicleRegistry::default();
        let mut host = driving(0xabc, [0.0, 0.0, 0.0], -1, VehicleKind::Ground);
        reg.observe(0, &mut host, 0.0);
        // The guest drives their own car of the same model 4 m away: never merged.
        let mut guest = driving(0xabc, [4.0, 0.0, 0.0], -1, VehicleKind::Ground);
        reg.observe(1, &mut guest, 30.0);
        assert_ne!(guest.vehicle.net_id, host.vehicle.net_id);
        assert_eq!(reg.len(), 2);
        assert_eq!(reg.get(guest.vehicle.net_id).unwrap().owner, Some(1));
        // Both keep their own ids tick after tick, even when they pass each other.
        for t in 1..20 {
            let now = 30.0 + f64::from(t) * 33.0;
            host.vehicle.position[0] = t as f32;
            guest.vehicle.position[0] = 4.0 - t as f32;
            let (h, g) = (host.vehicle.net_id, guest.vehicle.net_id);
            reg.observe(0, &mut host, now);
            reg.observe(1, &mut guest, now + 1.0);
            assert_eq!((host.vehicle.net_id, guest.vehicle.net_id), (h, g), "tick {t}");
        }
        // A guest claiming the host's id at the wheel is not handed the host's car either.
        let mut claim = driving(0xabc, [0.0, 0.0, 0.0], -1, VehicleKind::Ground);
        claim.vehicle.net_id = host.vehicle.net_id;
        reg.observe(2, &mut claim, 700.0);
        assert_ne!(claim.vehicle.net_id, host.vehicle.net_id);
        // Once the host's ownership goes stale (they stopped reporting it), the wheel is free.
        let mut late = driving(0xabc, [19.0, 0.0, 0.0], -1, VehicleKind::Ground);
        late.vehicle.net_id = host.vehicle.net_id;
        reg.observe(3, &mut late, 700.0 + OWNER_TIMEOUT_MS + 100.0);
        assert_eq!(late.vehicle.net_id, host.vehicle.net_id);
    }

    #[test]
    fn a_known_net_id_is_kept_beyond_the_reconcile_radius() {
        let mut reg = VehicleRegistry::default();
        let mut heli = driving(0x4e11, [0.0, 0.0, 120.0], -1, VehicleKind::Air);
        reg.observe(1, &mut heli, 0.0);
        let id = heli.vehicle.net_id;
        // A passenger whose report lags 60 m behind (fast aircraft, late packet) but carries the id.
        let mut rider = driving(0x4e11, [-60.0, 0.0, 118.0], 0, VehicleKind::Air);
        rider.vehicle.net_id = id;
        reg.observe(2, &mut rider, 40.0);
        assert_eq!(rider.vehicle.net_id, id);
        assert_eq!(reg.len(), 1);
        // Another model never matches an id.
        let mut other = driving(0x9999, [0.0, 0.0, 120.0], 0, VehicleKind::Air);
        other.vehicle.net_id = id;
        reg.observe(3, &mut other, 50.0);
        assert_ne!(other.vehicle.net_id, id);
    }

    #[test]
    fn a_guest_learns_its_own_net_id_from_the_people_riding_with_it() {
        let mut me = driving(0xabc, [100.0, 0.0, 0.0], -1, VehicleKind::Ground);
        let mut rider = driving(0xabc, [103.0, 0.0, 0.0], 0, VehicleKind::Ground);
        rider.vehicle.net_id = 42;
        let mut far_one = driving(0xabc, [300.0, 0.0, 0.0], -1, VehicleKind::Ground);
        far_one.vehicle.net_id = 7;
        let other_model = PlayerState { vehicle: VehicleState { model: 0xdef, net_id: 9, ..rider.vehicle }, ..rider };
        assert_eq!(infer_local_net_id(&me, [&far_one, &rider, &other_model]), 42);
        assert_eq!(infer_local_net_id(&me, [&far_one]), 0, "nobody rides with the local player");
        assert_eq!(infer_local_net_id(&PlayerState::default(), [&rider]), 0, "on foot");
        // Boats and aircraft reconcile wider (a 25 m lag is still the same hull).
        me.vehicle.kind = VehicleKind::Boat;
        rider.vehicle.position = [125.0, 0.0, 0.0];
        assert_eq!(infer_local_net_id(&me, [&rider]), 42);
    }
}
