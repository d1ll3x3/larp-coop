//! Remote players in vehicles, as pure logic.
//!
//! - [`Car`]: one stand-in's vehicle being had: its model loaded, the title
//!   asked for one (`VehicleRequest`), the new vehicle of that model found
//!   among the world's vehicles near where it was asked for, then kept.
//!   `None -> Loading -> Asked -> Here`, or `Failed` (retried later). The
//!   title is reached through [`CarWorld`], so the machine is tested here
//!   with a pretend world and run in the game by `win/game.rs`.
//! - [`steer`]: the velocity that takes a remote driver's vehicle to where
//!   it should be while it moves as it should (their velocity plus a pull).
//! - [`Seatable`] / [`find_seat`]: a passenger is seated in a vehicle here
//!   of the right model within [`SEAT_WITHIN_M`] of where theirs is.
//! - [`plan_ride`]: driver, passenger, or (no vehicle can be had) standing
//!   where the vehicle is.
//!
//! Adapted from an earlier GPL-3.0-or-later co-op implementation
//! (`Car`, `car_step`, `drop_car`, `steer`, `Seatable`, `ride`).

use coop_ipc::PlayerSnapshot;

use crate::native::Entity;
use crate::walk::{Tune, Vec3, far};

/// How long a model may take to load, and a vehicle to appear (ms).
pub const MODEL_WAIT_MS: f64 = 15_000.0;
pub const CAR_WAIT_MS: f64 = 8_000.0;
/// How long after a failure the next try is (ms).
pub const RETRY_MS: f64 = 5_000.0;
/// The new vehicle is looked for this near where it was asked for (m).
pub const FIND_WITHIN_M: f32 = 25.0;
/// A passenger's vehicle here must be this near where theirs is (m).
pub const SEAT_WITHIN_M: f32 = 4.0;
/// `PlayerState` flag: in a vehicle.
pub const IN_VEHICLE: u16 = 1 << 0;

/// What [`Car`] needs of the title.
pub trait CarWorld {
    fn model_valid(&mut self, model: u64) -> bool;
    fn request_model(&mut self, model: u64);
    fn model_loaded(&mut self, model: u64) -> bool;
    fn release_model(&mut self, model: u64);
    /// The world's vehicles (their records).
    fn vehicles(&mut self) -> Vec<usize>;
    /// Asks for a vehicle; whether the title took the request.
    fn ask_vehicle(&mut self, model: u64, at: Vec3, heading: f32) -> bool;
    fn vehicle_model(&mut self, record: usize) -> Option<u64>;
    fn script_id(&mut self, record: usize) -> Option<Entity>;
    fn coords(&mut self, id: Entity) -> Option<Vec3>;
    fn exists(&mut self, id: Entity) -> bool;
    /// Nothing may hurt or carry it off; its engine runs.
    fn keep(&mut self, id: Entity);
    fn destroy(&mut self, record: usize, id: Entity);
}

/// A stand-in's vehicle.
#[derive(Debug, Clone, PartialEq)]
pub enum Car {
    None,
    Loading { model: u64, since: f64 },
    Asked { model: u64, since: f64, at: Vec3, before: Vec<usize> },
    Here { model: u64, entity: usize, id: Entity },
    Failed { model: u64, until: f64 },
}

impl Car {
    pub fn model(&self) -> Option<u64> {
        match *self {
            Car::None => None,
            Car::Loading { model, .. } | Car::Asked { model, .. } | Car::Here { model, .. } | Car::Failed { model, .. } => Some(model),
        }
    }

    pub fn here(&self) -> Option<Entity> {
        match *self {
            Car::Here { id, .. } => Some(id),
            _ => None,
        }
    }

    /// One step towards having a vehicle of `model` at `at`; the vehicle,
    /// once it is here.
    pub fn step(&mut self, w: &mut impl CarWorld, model: u64, at: Vec3, heading: f32, now: f64) -> Option<Entity> {
        if self.model().is_some_and(|m| m != model) {
            self.drop_in(w);
        }
        match self {
            Car::None => {
                if model == 0 || !w.model_valid(model) {
                    *self = Car::Failed { model, until: now + 6.0 * RETRY_MS };
                    return None;
                }
                w.request_model(model);
                *self = Car::Loading { model, since: now };
                None
            }
            Car::Loading { since, .. } => {
                let since = *since;
                if w.model_loaded(model) {
                    let before = w.vehicles();
                    let at = [at[0], at[1], at[2] + 0.3];
                    *self = if w.ask_vehicle(model, at, heading) {
                        Car::Asked { model, since: now, at, before }
                    } else {
                        w.release_model(model);
                        Car::Failed { model, until: now + RETRY_MS }
                    };
                } else if now - since > MODEL_WAIT_MS {
                    w.release_model(model);
                    *self = Car::Failed { model, until: now + RETRY_MS };
                }
                None
            }
            Car::Asked { since, at, before, .. } => {
                let (since, at) = (*since, *at);
                let mut found = None;
                for v in w.vehicles() {
                    if before.contains(&v) || w.vehicle_model(v) != Some(model) {
                        continue;
                    }
                    if let Some(id) = w.script_id(v)
                        && w.coords(id).is_some_and(|c| far(c, at) < FIND_WITHIN_M)
                    {
                        found = Some((v, id));
                        break;
                    }
                }
                if let Some((entity, id)) = found {
                    w.keep(id);
                    *self = Car::Here { model, entity, id };
                } else if now - since > CAR_WAIT_MS {
                    w.release_model(model);
                    *self = Car::Failed { model, until: now + RETRY_MS };
                }
                None
            }
            Car::Here { id, .. } => {
                let id = *id;
                if !w.exists(id) {
                    // The title took it away: asked for anew next time.
                    *self = Car::None;
                    return None;
                }
                Some(id)
            }
            Car::Failed { until, .. } => {
                if now >= *until {
                    *self = Car::None;
                }
                None
            }
        }
    }

    /// Takes the vehicle out of the world, or lets go of what was asked for it.
    pub fn drop_in(&mut self, w: &mut impl CarWorld) {
        match *self {
            Car::Here { model, entity, id } => {
                if w.exists(id) {
                    w.destroy(entity, id);
                }
                w.release_model(model);
            }
            Car::Loading { model, .. } | Car::Asked { model, .. } => w.release_model(model),
            Car::None | Car::Failed { .. } => {}
        }
        *self = Car::None;
    }
}

/// The velocity that takes a vehicle at `here` to `want.position` while it
/// moves as `want.velocity` says.
pub fn steer(want_position: Vec3, want_velocity: Vec3, here: Vec3, tune: &Tune) -> Vec3 {
    [
        want_velocity[0] + (want_position[0] - here[0]) * tune.car_pull,
        want_velocity[1] + (want_position[1] - here[1]) * tune.car_pull,
        want_velocity[2] + (want_position[2] - here[2]) * tune.car_pull,
    ]
}

/// Whether a remote driver's vehicle is too far off to be steered there (warped instead).
pub fn needs_warp(want_position: Vec3, here: Vec3, tune: &Tune) -> bool {
    far(want_position, here) > tune.car_warp_m
}

/// A vehicle here that a player drives: where a passenger can be seated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Seatable {
    pub id: Entity,
    pub model: u64,
    pub at: Vec3,
}

/// The nearest vehicle of `model` within [`SEAT_WITHIN_M`] of `at`.
pub fn find_seat(seats: &[Seatable], model: u64, at: Vec3) -> Option<Seatable> {
    seats
        .iter()
        .filter(|s| s.model == model && far(s.at, at) < SEAT_WITHIN_M)
        .min_by(|a, b| far(a.at, at).total_cmp(&far(b.at, at)))
        .copied()
}

/// The vehicle model to make for a remote driver: theirs, or (a test bot
/// sends 0) the last vehicle this player was in.
pub fn choose_vehicle_model(remote: u64, local_last: u64) -> u64 {
    if remote != 0 { remote } else { local_last }
}

/// What a remote player's stand-in does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ride {
    OnFoot,
    Drive { model: u64 },
    Passenger { model: u64, seat: i8 },
    /// In a vehicle that cannot be had here: stand where it is.
    StandAt(Vec3),
}

pub fn plan_ride(state: &PlayerSnapshot, can_vehicles: bool, local_last_model: u64) -> Ride {
    if state.flags & IN_VEHICLE == 0 {
        return Ride::OnFoot;
    }
    let v = &state.vehicle;
    if v.seat != -1 {
        return Ride::Passenger { model: v.model, seat: v.seat };
    }
    match choose_vehicle_model(v.model, local_last_model) {
        0 => Ride::StandAt(v.position),
        _ if !can_vehicles => Ride::StandAt(v.position),
        model => Ride::Drive { model },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A pretend title: valid models, loading that takes `load_steps`
    /// polls, vehicles appearing `appear_steps` polls after a request.
    #[derive(Default)]
    struct World {
        valid: Vec<u64>,
        load_steps: u32,
        loads: BTreeMap<u64, u32>,
        released: Vec<u64>,
        accept: bool,
        appear_steps: u32,
        pending: Option<(u64, Vec3, u32)>,
        /// record -> (model, id, coords, exists)
        vehicles: BTreeMap<usize, (u64, Entity, Vec3, bool)>,
        next: usize,
        kept: Vec<Entity>,
        destroyed: Vec<usize>,
    }

    impl World {
        fn add(&mut self, model: u64, at: Vec3) -> usize {
            self.next += 1;
            let r = 0x1000 + self.next;
            self.vehicles.insert(r, (model, [r as u64, 1], at, true));
            r
        }
    }

    impl CarWorld for World {
        fn model_valid(&mut self, model: u64) -> bool {
            self.valid.contains(&model)
        }
        fn request_model(&mut self, model: u64) {
            self.loads.entry(model).or_insert(0);
        }
        fn model_loaded(&mut self, model: u64) -> bool {
            let n = self.loads.entry(model).or_insert(0);
            *n += 1;
            *n > self.load_steps
        }
        fn release_model(&mut self, model: u64) {
            self.released.push(model);
        }
        fn vehicles(&mut self) -> Vec<usize> {
            if let Some((m, at, n)) = self.pending.as_mut() {
                if *n == 0 {
                    let (m, at) = (*m, *at);
                    self.pending = None;
                    self.add(m, [at[0] + 2.0, at[1], at[2]]);
                } else {
                    *n -= 1;
                }
            }
            self.vehicles.iter().filter(|(_, v)| v.3).map(|(r, _)| *r).collect()
        }
        fn ask_vehicle(&mut self, model: u64, at: Vec3, _heading: f32) -> bool {
            if self.accept {
                self.pending = Some((model, at, self.appear_steps));
            }
            self.accept
        }
        fn vehicle_model(&mut self, record: usize) -> Option<u64> {
            self.vehicles.get(&record).map(|v| v.0)
        }
        fn script_id(&mut self, record: usize) -> Option<Entity> {
            self.vehicles.get(&record).map(|v| v.1)
        }
        fn coords(&mut self, id: Entity) -> Option<Vec3> {
            self.vehicles.values().find(|v| v.1 == id).map(|v| v.2)
        }
        fn exists(&mut self, id: Entity) -> bool {
            self.vehicles.values().any(|v| v.1 == id && v.3)
        }
        fn keep(&mut self, id: Entity) {
            self.kept.push(id);
        }
        fn destroy(&mut self, record: usize, _id: Entity) {
            self.destroyed.push(record);
            if let Some(v) = self.vehicles.get_mut(&record) {
                v.3 = false;
            }
        }
    }

    fn world() -> World {
        World { valid: vec![7, 8], load_steps: 2, accept: true, appear_steps: 1, ..World::default() }
    }

    #[test]
    fn a_vehicle_is_loaded_asked_for_found_and_kept() {
        let mut w = world();
        // Vehicles already there (same model, same place) are not taken for it.
        let old = w.add(7, [10.0, 0.0, 0.0]);
        let mut car = Car::None;
        let at = [10.0, 0.0, 0.0];
        let mut got = None;
        for step in 0..10 {
            got = car.step(&mut w, 7, at, 0.0, f64::from(step) * 30.0);
            if got.is_some() {
                break;
            }
        }
        let id = got.expect("a vehicle");
        let Car::Here { entity, model, .. } = car else { panic!("{car:?}") };
        assert_ne!(entity, old, "the new one, not the one that was there");
        assert_eq!(model, 7);
        assert_eq!(w.kept, vec![id]);
        assert_eq!(car.step(&mut w, 7, at, 0.0, 400.0), Some(id), "kept while it exists");
        // The title takes it away: asked for anew.
        w.vehicles.get_mut(&entity).unwrap().3 = false;
        assert_eq!(car.step(&mut w, 7, at, 0.0, 500.0), None);
        assert_eq!(car, Car::None);
    }

    #[test]
    fn an_unknown_model_fails_and_is_retried_later() {
        let mut w = world();
        let mut car = Car::None;
        assert_eq!(car.step(&mut w, 99, [0.0; 3], 0.0, 0.0), None);
        assert!(matches!(car, Car::Failed { model: 99, .. }));
        assert_eq!(car.step(&mut w, 99, [0.0; 3], 0.0, 1000.0), None);
        assert!(matches!(car, Car::Failed { .. }), "not before the retry time");
        car.step(&mut w, 99, [0.0; 3], 0.0, 6.0 * RETRY_MS + 1.0);
        assert_eq!(car, Car::None);
        // Model 0 never asks the title.
        car.step(&mut w, 0, [0.0; 3], 0.0, 0.0);
        assert!(matches!(car, Car::Failed { model: 0, .. }));
    }

    #[test]
    fn slow_models_and_vehicles_that_never_appear_time_out_and_let_go() {
        let mut w = World { load_steps: u32::MAX, ..world() };
        let mut car = Car::None;
        car.step(&mut w, 7, [0.0; 3], 0.0, 0.0);
        car.step(&mut w, 7, [0.0; 3], 0.0, MODEL_WAIT_MS + 1.0);
        assert!(matches!(car, Car::Failed { .. }));
        assert_eq!(w.released, vec![7]);
        let mut w = World { appear_steps: u32::MAX, ..world() };
        let mut car = Car::None;
        for t in [0.0, 10.0, 20.0, 30.0] {
            car.step(&mut w, 7, [0.0; 3], 0.0, t);
        }
        assert!(matches!(car, Car::Asked { .. }), "{car:?}");
        car.step(&mut w, 7, [0.0; 3], 0.0, 30.0 + CAR_WAIT_MS + 1.0);
        assert!(matches!(car, Car::Failed { .. }));
        assert_eq!(w.released, vec![7]);
        // A refused request lets go at once.
        let mut w = World { accept: false, ..world() };
        let mut car = Car::None;
        for t in [0.0, 10.0, 20.0, 30.0] {
            car.step(&mut w, 7, [0.0; 3], 0.0, t);
        }
        assert!(matches!(car, Car::Failed { .. }));
    }

    #[test]
    fn a_vehicle_too_far_from_the_request_is_not_taken() {
        let mut w = world();
        let mut car = Car::None;
        for t in [0.0, 10.0, 20.0, 30.0] {
            car.step(&mut w, 7, [0.0; 3], 0.0, t);
        }
        // Someone else's new vehicle of the same model, far away.
        w.pending = None;
        w.add(7, [200.0, 0.0, 0.0]);
        assert_eq!(car.step(&mut w, 7, [0.0; 3], 0.0, 40.0), None);
        assert!(matches!(car, Car::Asked { .. }));
    }

    #[test]
    fn another_model_or_leaving_destroys_the_old_vehicle() {
        let mut w = world();
        let mut car = Car::None;
        let mut t = 0.0;
        while car.here().is_none() {
            car.step(&mut w, 7, [0.0; 3], 0.0, t);
            t += 10.0;
        }
        let Car::Here { entity, .. } = car else { unreachable!() };
        car.step(&mut w, 8, [0.0; 3], 0.0, t);
        assert_eq!(w.destroyed, vec![entity], "the old vehicle goes");
        assert!(matches!(car, Car::Loading { model: 8, .. }));
        car.drop_in(&mut w);
        assert_eq!(car, Car::None);
        assert!(w.released.contains(&7) && w.released.contains(&8));
    }

    #[test]
    fn a_vehicle_is_pulled_to_where_it_should_be() {
        let t = Tune::DEFAULT;
        let v = steer([10.0, 0.0, 0.0], [5.0, 0.0, 0.0], [9.0, 0.5, 0.0], &t);
        assert_eq!(v, [5.0 + t.car_pull, -0.5 * t.car_pull, 0.0]);
        assert_eq!(steer([1.0; 3], [2.0, 3.0, 4.0], [1.0; 3], &t), [2.0, 3.0, 4.0], "on the spot: their speed");
        assert!(!needs_warp([0.0; 3], [t.car_warp_m - 0.1, 0.0, 0.0], &t));
        assert!(needs_warp([0.0; 3], [t.car_warp_m + 0.1, 0.0, 0.0], &t));
        assert!((12.0..=20.0).contains(&t.car_warp_m));
    }

    #[test]
    fn a_passenger_is_seated_in_the_nearest_vehicle_of_their_model() {
        let seats = [
            Seatable { id: [1, 0], model: 5, at: [0.0, 0.0, 0.0] },
            Seatable { id: [2, 0], model: 5, at: [3.0, 0.0, 0.0] },
            Seatable { id: [3, 0], model: 6, at: [2.9, 0.0, 0.0] },
        ];
        assert_eq!(find_seat(&seats, 5, [2.8, 0.0, 0.0]).map(|s| s.id), Some([2, 0]));
        assert_eq!(find_seat(&seats, 6, [2.8, 0.0, 0.0]).map(|s| s.id), Some([3, 0]));
        assert_eq!(find_seat(&seats, 5, [20.0, 0.0, 0.0]), None, "too far");
        assert_eq!(find_seat(&seats, 9, [0.0; 3]), None, "no such model");
    }

    #[test]
    fn rides_are_planned_from_the_remote_state() {
        let mut s = PlayerSnapshot::default();
        assert_eq!(plan_ride(&s, true, 0), Ride::OnFoot);
        s.flags = IN_VEHICLE;
        s.vehicle.seat = -1;
        s.vehicle.model = 0x55;
        s.vehicle.position = [1.0, 2.0, 3.0];
        assert_eq!(plan_ride(&s, true, 0), Ride::Drive { model: 0x55 });
        assert_eq!(plan_ride(&s, false, 0), Ride::StandAt([1.0, 2.0, 3.0]), "no vehicles in this build");
        s.vehicle.model = 0;
        assert_eq!(plan_ride(&s, true, 0x77), Ride::Drive { model: 0x77 }, "a bot's model 0: the local player's last");
        assert_eq!(plan_ride(&s, true, 0), Ride::StandAt([1.0, 2.0, 3.0]));
        s.vehicle.seat = 0;
        s.vehicle.model = 0x55;
        assert_eq!(plan_ride(&s, true, 0), Ride::Passenger { model: 0x55, seat: 0 });
        assert_eq!(choose_vehicle_model(3, 4), 3);
        assert_eq!(choose_vehicle_model(0, 4), 4);
    }
}
