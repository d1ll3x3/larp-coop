//! Sync v3 / S9: shared-vehicle reassignment scenarios on the server registry (public API only).
//! Characterizes current behaviour; a test marked "known limit" pins a risk rather than a goal.

use coop_proto::{DRIVER_SEAT, VehicleKind};
use coop_server::vehicles::{PlayerAt, RegistryEvent, Registered, VehicleRegistry};

fn at(id: u8, x: f32) -> PlayerAt {
    PlayerAt { id, pos: Some([x, 0.0, 0.0]) }
}

fn one_vehicle(owner: u8) -> (VehicleRegistry, u32) {
    let mut r = VehicleRegistry::new();
    let Registered::New(id) = r.register(owner, 1, 0xca5, VehicleKind::Ground, [0.0; 3], 0.0, 0) else {
        panic!("registration");
    };
    (r, id)
}

#[test]
fn old_owner_disconnects_with_a_passenger_inside_passes_to_the_passenger() {
    let (mut r, id) = one_vehicle(1);
    r.set_occupancy(1, Some((id, DRIVER_SEAT)));
    r.set_occupancy(2, Some((id, 0)));
    // Player 1 leaves: only 2 (inside) and 3 (closer but outside) remain.
    let ev = r.migrate(&[at(2, 0.0), at(3, 1.0)], 100);
    assert_eq!(ev, vec![RegistryEvent::OwnerChanged { net_id: id, new_owner_id: 2 }]);
    assert_eq!(r.get(id).map(|e| e.owner_id), Some(2));
}

#[test]
fn absent_pilot_a_passenger_request_takes_control_unless_mission_locked() {
    let (mut r, id) = one_vehicle(1);
    r.set_occupancy(1, None); // the registering owner starts in the driver seat; now on foot
    r.set_occupancy(2, Some((id, 0)));
    // Owner 1 is on foot (no driver): passenger 2 asks from its passenger seat.
    assert_eq!(r.request_control(2, id, 0), Some(2));
    // Repeating the same request is idempotent (already the owner).
    assert_eq!(r.request_control(2, id, 0), None);
    assert_eq!(r.get(id).map(|e| e.owner_id), Some(2));
}

#[test]
fn a_driving_owner_is_never_displaced_by_a_late_or_conflicting_request() {
    let (mut r, id) = one_vehicle(1);
    r.set_occupancy(1, Some((id, DRIVER_SEAT)));
    assert_eq!(r.request_control(2, id, DRIVER_SEAT), None, "the driver seat is taken by the owner");
    // A conflicting PlayerState claiming the driver seat does not evict the active owner-driver.
    r.set_occupancy(2, Some((id, DRIVER_SEAT)));
    assert_eq!(r.get(id).and_then(|e| e.driver()), Some(1));
    assert!(r.migrate(&[at(1, 0.0), at(2, 0.0)], 200).is_empty(), "no ping-pong");
}

#[test]
fn known_limit_reordered_request_from_a_player_now_on_foot_can_take_an_undriven_vehicle() {
    // Player 2 sits as a passenger and owns the vehicle; player 1's older request (sent while it
    // was still inside) arrives late. With no driver, the registry grants it: ownership moves to a
    // player who is no longer in the vehicle. The next migration does not move it back while 1 is
    // near and nobody drives. Requests carry no occupancy proof or sequence on the wire.
    let (mut r, id) = one_vehicle(2);
    r.set_occupancy(2, Some((id, 0)));
    assert_eq!(r.request_control(1, id, 0), Some(1));
    assert!(r.migrate(&[at(1, 0.0), at(2, 0.0)], 300).is_empty());
    assert_eq!(r.get(id).map(|e| e.owner_id), Some(1));
    // As soon as someone drives, the driver wins again.
    r.set_occupancy(2, Some((id, DRIVER_SEAT)));
    let ev = r.migrate(&[at(1, 0.0), at(2, 0.0)], 400);
    assert_eq!(ev, vec![RegistryEvent::OwnerChanged { net_id: id, new_owner_id: 2 }]);
}

#[test]
fn everyone_leaving_despawns_and_a_rejoin_registers_without_duplicates() {
    let (mut r, id) = one_vehicle(1);
    let ev = r.migrate(&[], 100);
    assert_eq!(ev, vec![RegistryEvent::Despawned { net_id: id }]);
    assert!(r.is_empty());
    // The same tag re-registered after the reset is a new canonical id, once.
    let first = r.register(1, 1, 0xca5, VehicleKind::Ground, [0.0; 3], 0.0, 200);
    let again = r.register(1, 1, 0xca5, VehicleKind::Ground, [0.0; 3], 0.0, 201);
    let Registered::New(n) = first else { panic!("{first:?}") };
    assert_eq!(again, Registered::Existing(n));
    assert_eq!(r.len(), 1);
}

#[test]
fn only_the_owner_can_despawn_and_repeated_despawn_is_harmless() {
    let (mut r, id) = one_vehicle(1);
    assert!(!r.despawn(2, id), "a non-owner cannot remove it");
    assert!(r.despawn(1, id));
    assert!(!r.despawn(1, id), "a duplicated despawn is a no-op");
}
