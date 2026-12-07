//! Remote players in vehicles, as pure logic.
//!
//! - [`Car`]: one stand-in's vehicle being had: its model loaded, the title
//!   asked for one (`VehicleRequest`), the new vehicle of that model found
//!   among the world's vehicles near where it was asked for, then kept.
//!   `None -> Loading -> Asked -> Here`, or `Failed` (retried later). The
//!   title is reached through [`CarWorld`], so the machine is tested here
//!   with a pretend world and run in the game by `win/game.rs`.
//! - [`steer`]: the velocity that takes a remote driver's vehicle to where
//!   it should be while it moves as it should (their velocity plus a pull,
//!   capped so a burst of packets never slingshots it; on the ground its
//!   vertical speed is left to the wheels), and [`blend_rotation`]: its
//!   rotation eased towards theirs, the short way, instead of snapped every
//!   tick against its suspension (snapped only with a warp).
//! - [`warp_limit`]: a vehicle the local player rides in is warped only far
//!   later ([`PASSENGER_WARP_M`]): glided, not jerked under them.
//! - [`Seatable`] / [`find_seat`]: a passenger is seated in a vehicle here
//!   of the right model within [`SEAT_WITHIN_M`] of where theirs is.
//! - [`plan_ride`]: driver, passenger, or (no vehicle can be had) standing
//!   where the vehicle is.
//! - [`plan_drive`]: for a remote driver, which vehicle here: the one the
//!   local player already sits in (shared, never a duplicate), an empty one
//!   of that model right there (adopted), the stand-in's own, or none while
//!   the remote vehicle is out of streaming range.
//! - [`LeaveTimer`]: the stand-in's own vehicle after its player got out
//!   (kept for a short grace, then removed; handed over to the local player
//!   if they sit in it, are getting into it or stand by it).
//! - [`should_preserve_vehicle`]: no vehicle is ever taken out of the world
//!   while the local player sits in it, is getting into it, or stands within
//!   [`PRESERVE_NEAR_M`] of it: it is let go to the world instead
//!   ([`Car::release`]). A vehicle adopted from the world is never taken out
//!   of it at all: [`Car::drop_in`] only lets it go.
//! - [`SeatCheck`] / [`seat_fix`]: the stand-in's seat is checked against the
//!   game every [`SEAT_CHECK_MS`] and put right when it is not in it; a seat
//!   the title says is not free with nobody in it (someone getting in) is
//!   waited for a moment ([`SEAT_WAIT_CHECKS`]) before it is taken.
//! - [`VehicleKind`]: every vehicle moves by one of four rules (wheels on a
//!   road, two wheels, a hull on water, free in the air): [`steer_typed`],
//!   [`blend_rotation_typed`] and [`safe_warp_pos`] follow the right one, so
//!   a car is never sunk into the road, a boat never dragged to the seabed
//!   and an aircraft never left to fall.
//! - [`same_vehicle`] / [`VehicleBook`]: the host gives every occupied
//!   vehicle one network id; two reports with the same id are the same
//!   vehicle however far apart they are (fast vehicles, late packets), two
//!   different ids never are however close (two players side by side in the
//!   same model), and only reports without an id fall back to distance.
//! - [`RideGuard`]: a one- or two-tick drop of a remote player's in-vehicle
//!   flag never throws their stand-in out of its seat.
//! - [`boarding`]: while the local player walks up to or gets into a remote
//!   player's vehicle, the two never collide and the vehicle holds still: no
//!   false run-over, nobody dragged behind it.
//!
//! Adapted from earlier GPL-3.0-or-later co-op implementations
//! (`Car`, `car_step`, `drop_car`, `steer`, `Seatable`, `ride`; the capped
//! glide, gravity on the ground and eased heading of their vehicle steering).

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
/// A passenger's vehicle here must be this near where theirs is (m), when
/// no network id says which one it is: generous for ~130 ms RTT at speed;
/// wider for boats and aircraft ([`seat_within`]).
pub const SEAT_WITHIN_M: f32 = 18.0;
pub const SEAT_WITHIN_WIDE_M: f32 = 30.0;
/// `PlayerState` flag: in a vehicle.
pub const IN_VEHICLE: u16 = 1 << 0;
/// How long a stand-in's own vehicle stays after its player got out (ms):
/// long enough for them to get back in, or to swap seats, at ~130 ms RTT.
pub const CAR_LEAVE_GRACE_MS: f64 = 4000.0;
/// No vehicle is asked for farther than this from the local player (m): the
/// title does not stream one in there (a request at 150 m timed out live).
pub const SPAWN_RANGE_M: f32 = 110.0;
/// The local player's vehicle counts as the remote one when it is of the
/// same model and this near where the remote one is (m), when no network id
/// says so; wider for boats and aircraft ([`share_within`]).
pub const SHARE_WITHIN_M: f32 = 14.0;
pub const SHARE_WITHIN_WIDE_M: f32 = 24.0;
/// An empty vehicle of the model this near is taken instead of a new one
/// (m); wider for boats and aircraft ([`adopt_within`]).
pub const ADOPT_WITHIN_M: f32 = 14.0;
pub const ADOPT_WITHIN_WIDE_M: f32 = 24.0;
/// How often a seated stand-in's seat is checked against the game (ms).
pub const SEAT_CHECK_MS: f64 = 200.0;
/// A stand-in farther than this from the vehicle it should sit in is moved
/// beside it before it is seated again (m).
pub const SEAT_TELEPORT_M: f32 = 5.0;
/// A steered vehicle's vertical speed is held within this (m/s), and its
/// vertical pull is this share of `car_pull` (no bouncing off the road).
pub const CAR_VZ_MAX: f32 = 12.0;
pub const CAR_PULL_Z: f32 = 0.5;
/// A vehicle the local player stands this near (m) is never taken out of the
/// world: let go to it instead.
pub const PRESERVE_NEAR_M: f32 = 6.0;
/// Two different vehicles nearer than this overlap (m).
pub const OVERLAP_M: f32 = 3.0;
/// A steered vehicle never goes faster than the remote one by more than this
/// (m/s, on the map): a burst of packets never slingshots it.
pub const CAR_CATCH_UP_MS: f32 = 15.0;
/// On the ground and this near the remote one's height (m), a steered
/// vehicle's vertical speed is its own (the wheels hold it on the road).
pub const CAR_GROUND_DZ_M: f32 = 0.8;
/// Each tick a steered vehicle turns this share of the way to the remote
/// one's rotation (pitch, roll and yaw, the short way).
pub const CAR_EASE: f32 = 0.25;
/// A vehicle the local player rides in is warped only this far off (m).
pub const PASSENGER_WARP_M: f32 = 40.0;
/// A seat the title says is not free while nobody sits in it (someone getting
/// in) is waited for this many seat checks before it is taken anyway.
pub const SEAT_WAIT_CHECKS: u32 = 10;
/// A remote player out of their vehicle for less than this (ms) is still
/// taken to be in it ([`RideGuard`]).
pub const EXIT_DEBOUNCE_MS: f64 = 350.0;
/// The local player on foot this near a remote player's vehicle (m) never
/// collides with it; wider for boats and aircraft ([`board_guard_within`]).
pub const BOARD_GUARD_M: f32 = 6.0;
pub const BOARD_GUARD_WIDE_M: f32 = 14.0;
/// A ground vehicle whose remote one stands (slower than this, m/s) within
/// [`PARKED_GAP_M`] of it on the map and [`CAR_GROUND_DZ_M`] in height is
/// held still by its handbrake instead of nudged every tick.
pub const PARKED_SPEED_MS: f32 = 0.35;
pub const PARKED_GAP_M: f32 = 0.75;
/// Safety timeout while waiting for static terrain collision around a newly
/// spawned remote vehicle before unfreezing it (ms).
pub const COLLISION_TIMEOUT_MS: f64 = 3_000.0;
/// Interpolation factor for smooth coordinate gliding while a remote vehicle
/// is frozen during collision streaming.
pub const GLIDE_INTERP_ALPHA: f32 = 0.35;
/// Beyond this gap while frozen for collision streaming, place directly (m).
pub const GLIDE_SNAP_M: f32 = 15.0;
/// Downward vertical velocity floor on wheels when the target height is not
/// significantly below the current road surface (m/s).
pub const GROUND_VZ_MIN: f32 = -2.0;
pub const GROUND_VZ_DZ_FLOOR: f32 = -0.5;
/// A ground vehicle whose middle sank this far below the road (m) is lifted
/// back onto it; only within [`FLOOR_PROBE_M`] of it, so a road far above
/// (an overpass) is never taken for the one under it.
pub const FLOOR_SINK_M: f32 = 0.45;
pub const FLOOR_PROBE_M: f32 = 1.0;
/// A ground vehicle warped this high above the ground at least (m), an
/// aircraft [`WARP_AIR_CLEAR_M`]; the ground is believed only within
/// [`WARP_GROUND_WINDOW_M`] of where the vehicle should be.
pub const WARP_GROUND_CLEAR_M: f32 = 0.5;
pub const WARP_AIR_CLEAR_M: f32 = 1.0;
pub const WARP_GROUND_WINDOW_M: f32 = 3.0;
/// The vertical pull of a boat (buoyant: soft) and of an aircraft (all of
/// it), as shares of `car_pull`, and an aircraft's vertical speed bound (m/s).
pub const BOAT_PULL_Z: f32 = 0.5;
pub const AIR_PULL_Z: f32 = 1.0;
pub const AIR_VZ_MAX: f32 = 25.0;
/// Each tick a steered vehicle turns this share of the way to the remote
/// one's pitch and roll: a car's suspension and a bike's lean are their own
/// at first, a hull's and an aircraft's follow sooner.
pub const GROUND_TILT_EASE: f32 = 0.12;
pub const BIKE_TILT_EASE: f32 = 0.20;
pub const BOAT_EASE: f32 = 0.20;
pub const AIR_EASE: f32 = 0.30;

/// How a vehicle moves: the values of `coop_ipc::vehicle_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VehicleKind {
    /// Four or more wheels on the ground (cars, vans, trucks, quads).
    #[default]
    Ground,
    /// Two wheels (motorcycles, bicycles).
    Bike,
    /// A hull on water.
    Boat,
    /// Helicopters and planes.
    Air,
}

impl VehicleKind {
    /// A kind byte as written to the shared file (unknown values: ground).
    pub fn from_u8(b: u8) -> VehicleKind {
        match b {
            coop_ipc::vehicle_kind::BIKE => VehicleKind::Bike,
            coop_ipc::vehicle_kind::BOAT => VehicleKind::Boat,
            coop_ipc::vehicle_kind::AIR => VehicleKind::Air,
            _ => VehicleKind::Ground,
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            VehicleKind::Ground => coop_ipc::vehicle_kind::GROUND,
            VehicleKind::Bike => coop_ipc::vehicle_kind::BIKE,
            VehicleKind::Boat => coop_ipc::vehicle_kind::BOAT,
            VehicleKind::Air => coop_ipc::vehicle_kind::AIR,
        }
    }

    /// On wheels: the ground holds it (put on it properly, its suspension owns its height).
    pub fn on_wheels(self) -> bool {
        matches!(self, VehicleKind::Ground | VehicleKind::Bike)
    }

    /// Boats and aircraft: they lag farther behind a report at speed.
    pub fn wide(self) -> bool {
        matches!(self, VehicleKind::Boat | VehicleKind::Air)
    }
}

/// A vehicle model's type (the model record's vehicle type field, as the
/// title's `IS_THIS_MODEL_A_*` commands read it) as a kind: 0 (car) and 2
/// (quad) on the ground, 7..=8 two wheels, 9..=11 on water, 1 (plane) and
/// 5 (helicopter) in the air; trains and unknown types are none (the
/// caller falls back to the ground).
pub fn kind_of_vehicle_type(t: u32) -> Option<VehicleKind> {
    match t {
        0 | 2 => Some(VehicleKind::Ground),
        7 | 8 => Some(VehicleKind::Bike),
        9..=11 => Some(VehicleKind::Boat),
        1 | 5 => Some(VehicleKind::Air),
        _ => None,
    }
}

/// [`SHARE_WITHIN_M`] for `kind`.
pub fn share_within(kind: VehicleKind) -> f32 {
    if kind.wide() { SHARE_WITHIN_WIDE_M } else { SHARE_WITHIN_M }
}

/// [`ADOPT_WITHIN_M`] for `kind`.
pub fn adopt_within(kind: VehicleKind) -> f32 {
    if kind.wide() { ADOPT_WITHIN_WIDE_M } else { ADOPT_WITHIN_M }
}

/// [`SEAT_WITHIN_M`] for `kind`.
pub fn seat_within(kind: VehicleKind) -> f32 {
    if kind.wide() { SEAT_WITHIN_WIDE_M } else { SEAT_WITHIN_M }
}

/// [`BOARD_GUARD_M`] for `kind`.
pub fn board_guard_within(kind: VehicleKind) -> f32 {
    if kind.wide() { BOARD_GUARD_WIDE_M } else { BOARD_GUARD_M }
}

/// Which local vehicle each network id was last found to be (learned when a
/// remote vehicle with an id is matched to one here): from then on the id
/// alone finds it, wherever the reports put it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VehicleBook {
    entries: Vec<(u16, u64, Entity)>,
}

impl VehicleBook {
    /// `net_id` (of `model`) is `id` here; any older binding of either goes.
    pub fn bind(&mut self, net_id: u16, model: u64, id: Entity) {
        if net_id == 0 || model == 0 {
            return;
        }
        self.entries.retain(|e| e.0 != net_id && e.2 != id);
        self.entries.push((net_id, model, id));
    }

    /// The vehicle here that is `net_id`, when it is of `model`.
    pub fn entity_of(&self, net_id: u16, model: u64) -> Option<Entity> {
        self.entries.iter().find(|e| net_id != 0 && e.0 == net_id && e.1 == model).map(|e| e.2)
    }

    /// The network id of the vehicle `id` here (0: none known).
    pub fn net_id_of(&self, id: Entity) -> u16 {
        self.entries.iter().find(|e| e.2 == id).map_or(0, |e| e.0)
    }

    /// Forgets every vehicle that is no longer here.
    pub fn retain(&mut self, mut here: impl FnMut(Entity) -> bool) {
        self.entries.retain(|e| here(e.2));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Whether a remote vehicle (`model`, `net_id`, at `at`) is the local one
/// `here` (`id`, `here_model`, `here_net_id`, at `here_at`): the same model,
/// and the same network id (both known: they decide; two that differ are
/// two vehicles however close), or the one the `book` learned for that id,
/// or, with no id to go by, within `within` metres.
#[allow(clippy::too_many_arguments)]
pub fn same_vehicle(model: u64, net_id: u16, at: Vec3, id: Entity, here_model: u64, here_net_id: u16, here_at: Vec3, within: f32, book: &VehicleBook) -> bool {
    if model == 0 || model != here_model {
        return false;
    }
    if net_id != 0 && here_net_id != 0 {
        return net_id == here_net_id;
    }
    if net_id != 0
        && let Some(known) = book.entity_of(net_id, model)
    {
        return known == id;
    }
    far(at, here_at) < within
}

/// Debounces a remote player's in-vehicle flag: getting in counts at once,
/// getting out only once it held [`EXIT_DEBOUNCE_MS`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RideGuard {
    riding: bool,
    out_since: Option<f64>,
}

impl RideGuard {
    /// Whether the stand-in rides now, given the flag this tick.
    pub fn step(&mut self, in_vehicle: bool, now: f64) -> bool {
        if in_vehicle {
            self.riding = true;
            self.out_since = None;
            return true;
        }
        if !self.riding {
            return false;
        }
        let since = *self.out_since.get_or_insert(now);
        if now - since >= EXIT_DEBOUNCE_MS {
            *self = RideGuard::default();
            return false;
        }
        true
    }

    /// How long the flag has been off while still taken to be on (ms; 0 if not).
    pub fn held_ms(&self, now: f64) -> f64 {
        self.out_since.map_or(0.0, |t| (now - t).max(0.0))
    }

    pub fn reset(&mut self) {
        *self = RideGuard::default();
    }
}

/// What a remote player's vehicle does about the local player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boarding {
    /// Far, or the local player rides somewhere: as usual.
    Apart,
    /// The local player stands near it on foot: the two never collide.
    Near,
    /// The local player is getting into it: no collision, and it holds still
    /// (no steering push) so they get in smoothly.
    Entering,
}

/// Whether vehicle `vid` must stay in the world: the local player sits in it
/// (`local_vehicle`), is getting into it (`entering`), or stands within
/// [`PRESERVE_NEAR_M`] of it (`local_pos`, `vehicle_pos`). Every place that
/// is done with a vehicle asks this first.
pub fn should_preserve_vehicle(vid: Option<Entity>, local_vehicle: Option<Entity>, entering: Option<Entity>, local_pos: Option<Vec3>, vehicle_pos: Option<Vec3>) -> bool {
    let Some(v) = vid else { return false };
    local_vehicle == Some(v) || entering == Some(v) || matches!((local_pos, vehicle_pos), (Some(a), Some(b)) if far(a, b) < PRESERVE_NEAR_M)
}

/// Whether a freshly had vehicle may be put on its wheels
/// (`SET_VEHICLE_ON_GROUND_PROPERLY`): only one this side made (never one
/// adopted from the world), on wheels, and never one the local player sits
/// in or is getting into (it would jolt under them).
pub fn may_ground(kind: VehicleKind, adopted: bool, vid: Entity, local_vehicle: Option<Entity>, entering: Option<Entity>) -> bool {
    kind.on_wheels() && !adopted && local_vehicle != Some(vid) && entering != Some(vid)
}

/// `entering`: the title says the local player is getting into this very
/// vehicle; `on_foot`: they are on foot; `apart`: their distance to it.
pub fn boarding(kind: VehicleKind, on_foot: bool, apart: Option<f32>, entering: bool) -> Boarding {
    if entering {
        Boarding::Entering
    } else if on_foot && apart.is_some_and(|d| d < board_guard_within(kind)) {
        Boarding::Near
    } else {
        Boarding::Apart
    }
}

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
    /// Undoes [`CarWorld::keep`]'s protection: the vehicle is the world's again.
    fn let_go(&mut self, id: Entity);
    fn destroy(&mut self, record: usize, id: Entity);
}

/// A stand-in's vehicle.
#[derive(Debug, Clone, PartialEq)]
pub enum Car {
    None,
    Loading { model: u64, since: f64 },
    Asked { model: u64, since: f64, at: Vec3, before: Vec<usize> },
    /// `held`: this side asked for the model (and lets go of it with the vehicle);
    /// `adopted`: a vehicle of the world taken over (never destroyed, only let go).
    Here { model: u64, entity: usize, id: Entity, held: bool, adopted: bool },
    /// `late`: where a request that timed out was made (and what was there
    /// before): if its vehicle shows up after all, it is taken, not left.
    Failed { model: u64, until: f64, late: Option<(Vec3, Vec<usize>)> },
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
                    *self = Car::Failed { model, until: now + 6.0 * RETRY_MS, late: None };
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
                        Car::Failed { model, until: now + RETRY_MS, late: None }
                    };
                } else if now - since > MODEL_WAIT_MS {
                    w.release_model(model);
                    *self = Car::Failed { model, until: now + RETRY_MS, late: None };
                }
                None
            }
            Car::Asked { since, at, before, .. } => {
                let (since, at) = (*since, *at);
                if let Some((entity, id)) = new_vehicle(w, model, at, before) {
                    w.keep(id);
                    // Release the script model reference immediately on completion:
                    // the live vehicle entity holds its own streaming reference.
                    w.release_model(model);
                    *self = Car::Here { model, entity, id, held: false, adopted: false };
                } else if now - since > CAR_WAIT_MS {
                    w.release_model(model);
                    let before = std::mem::take(before);
                    *self = Car::Failed { model, until: now + RETRY_MS, late: Some((at, before)) };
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
            Car::Failed { until, late, .. } => {
                // The vehicle of a request that timed out came after all: it is
                // taken (not left behind as a duplicate, not asked for again).
                if let Some((at, before)) = late
                    && let Some((entity, id)) = new_vehicle(w, model, *at, before)
                {
                    w.keep(id);
                    *self = Car::Here { model, entity, id, held: false, adopted: false };
                    return Some(id);
                }
                if now >= *until {
                    *self = Car::None;
                }
                None
            }
        }
    }

    /// Takes `id` (an empty vehicle of `model` already in the world) as this
    /// stand-in's own, letting go of whatever it had.
    pub fn adopt(&mut self, w: &mut impl CarWorld, model: u64, record: usize, id: Entity) {
        if self.here() == Some(id) {
            return;
        }
        self.drop_in(w);
        w.keep(id);
        *self = Car::Here { model, entity: record, id, held: false, adopted: true };
    }

    /// A vehicle of the world taken over (never destroyed).
    pub fn adopted(&self) -> bool {
        matches!(self, Car::Here { adopted: true, .. })
    }

    /// Done with the vehicle: let go to the world when `preserve` (see
    /// [`should_preserve_vehicle`]), otherwise [`Car::drop_in`].
    pub fn release(&mut self, w: &mut impl CarWorld, preserve: bool) {
        if preserve { self.detach(w) } else { self.drop_in(w) }
    }

    /// Lets go of the vehicle without taking it out of the world (the local
    /// player sits in it now: it is theirs).
    pub fn detach(&mut self, w: &mut impl CarWorld) {
        match *self {
            Car::Here { model, id, held, .. } => {
                if w.exists(id) {
                    w.let_go(id);
                }
                if held {
                    w.release_model(model);
                }
                *self = Car::None;
            }
            _ => self.drop_in(w),
        }
    }

    /// Takes the vehicle out of the world, or lets go of what was asked for
    /// it. A vehicle adopted from the world is only let go, never destroyed.
    pub fn drop_in(&mut self, w: &mut impl CarWorld) {
        match *self {
            Car::Here { model, entity, id, held, adopted } => {
                if w.exists(id) {
                    if adopted {
                        w.let_go(id);
                    } else {
                        w.destroy(entity, id);
                    }
                }
                if held {
                    w.release_model(model);
                }
            }
            Car::Loading { model, .. } | Car::Asked { model, .. } => w.release_model(model),
            Car::None | Car::Failed { .. } => {}
        }
        *self = Car::None;
    }
}

/// A vehicle of `model` near `at` that was not among `before`.
fn new_vehicle(w: &mut impl CarWorld, model: u64, at: Vec3, before: &[usize]) -> Option<(usize, Entity)> {
    for v in w.vehicles() {
        if before.contains(&v) || w.vehicle_model(v) != Some(model) {
            continue;
        }
        if let Some(id) = w.script_id(v)
            && w.coords(id).is_some_and(|c| far(c, at) < FIND_WITHIN_M)
        {
            return Some((v, id));
        }
    }
    None
}

/// The velocity that takes a vehicle at `here` (moving at `current`) to
/// `want_position` while it moves as `want_velocity` says.
///
/// - On the map: their velocity plus a pull of `car_pull` per metre off,
///   never faster than their speed plus [`CAR_CATCH_UP_MS`].
/// - Vertically: on the ground and within [`CAR_GROUND_DZ_M`] of their
///   height, its own vertical speed (the suspension and gravity keep it on
///   the road; a pull made it bounce off it or sink through it); otherwise
///   their vertical speed plus a softer pull ([`CAR_PULL_Z`]), bounded by
///   [`CAR_VZ_MAX`].
pub fn steer(want_position: Vec3, want_velocity: Vec3, here: Vec3, current: Vec3, on_ground: bool, tune: &Tune) -> Vec3 {
    let mut x = want_velocity[0] + (want_position[0] - here[0]) * tune.car_pull;
    let mut y = want_velocity[1] + (want_position[1] - here[1]) * tune.car_pull;
    let cap = want_velocity[0].hypot(want_velocity[1]) + CAR_CATCH_UP_MS;
    let speed = x.hypot(y);
    if speed > cap {
        x *= cap / speed;
        y *= cap / speed;
    }
    let dz = want_position[2] - here[2];
    let z = if on_ground && dz.abs() < CAR_GROUND_DZ_M && current[2].is_finite() {
        if dz >= GROUND_VZ_DZ_FLOOR { current[2].max(GROUND_VZ_MIN) } else { current[2] }
    } else {
        (want_velocity[2] + dz * tune.car_pull * CAR_PULL_Z).clamp(-CAR_VZ_MAX, CAR_VZ_MAX)
    };
    [x, y, z]
}

/// Whether a vehicle should adjust yaw only (`SetEntityHeading`) instead of
/// writing full 3-axis rotation (`SetEntityRotation`): true for ground and
/// two-wheeled vehicles on their wheels so suspension owns pitch and roll.
pub fn use_yaw_only(kind: VehicleKind, on_ground: bool) -> bool {
    kind.on_wheels() && on_ground
}

/// Eases heading `current` towards `want` (radians) by [`CAR_EASE`] the short
/// way round; falls back to `want` if `current` is not finite.
pub fn ease_yaw(current: f32, want: f32) -> f32 {
    if !current.is_finite() { want } else { lerp_angle(current, want, CAR_EASE) }
}

/// Smooth coordinate glide from `here` towards `want` while a remote vehicle is
/// frozen awaiting static collision streaming.
pub fn glide_pos(here: Vec3, want: Vec3) -> Vec3 {
    if !here.iter().all(|c| c.is_finite()) || far(here, want) > GLIDE_SNAP_M {
        return want;
    }
    let a = GLIDE_INTERP_ALPHA;
    [here[0] + (want[0] - here[0]) * a, here[1] + (want[1] - here[1]) * a, here[2] + (want[2] - here[2]) * a]
}

/// How a remote vehicle moves under the collision gate this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollisionMode {
    /// Initial spawn wait: frozen while static terrain bounds stream in.
    SpawnHold,
    /// Runtime collision loss (e.g. remote vehicle in an unloaded tile):
    /// frozen and glided via coordinates so gravity never drops it through the map.
    RuntimeHold,
    /// Collision ready and loaded: physics active and normal steering applies.
    Drive,
}

/// Actions emitted by [`CollisionGate::step`] for one tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollisionStep {
    /// First tick for this entity: set `SET_ENTITY_LOAD_COLLISION_FLAG(vid, true)`.
    pub set_load_flag: bool,
    /// Call `REQUEST_COLLISION_AT_COORD` at the target position this tick.
    pub request_collision: bool,
    /// Transition the entity's frozen state (`Some(true)` freeze, `Some(false)` unfreeze).
    pub set_frozen: Option<bool>,
    /// Initial collision gate just cleared: ground wheeled vehicles once via
    /// `SET_VEHICLE_ON_GROUND_PROPERLY` (subject to [`may_ground`]).
    pub ground_now: bool,
    /// Movement mode for this tick.
    pub mode: CollisionMode,
}

/// Zero-clipping collision gate for a remote or mirrored vehicle.
///
/// Tracks `collision_ready` from spawn through runtime streaming: holds newly
/// spawned vehicles frozen until static collision loads (with a
/// [`COLLISION_TIMEOUT_MS`] safety timeout), then unfreezes and triggers a
/// one-time ground settle; re-freezes and glides smoothly if collision ever
/// unloads at runtime (e.g. 80–120 m away).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CollisionGate {
    entity: Option<Entity>,
    ready: bool,
    frozen: bool,
    wait_since: Option<f64>,
}

impl CollisionGate {
    /// Advances the gate for vehicle `vid`.
    ///
    /// `collision_loaded`: result of `HAS_COLLISION_LOADED_AROUND_ENTITY(vid)`.
    /// `allow_freeze`: `false` when the local player sits in or is entering the
    /// vehicle (never freeze under the local player).
    pub fn step(&mut self, vid: Entity, collision_loaded: bool, allow_freeze: bool, now: f64) -> CollisionStep {
        let fresh = self.entity != Some(vid);
        if fresh {
            self.entity = Some(vid);
            self.ready = false;
            self.frozen = false;
            self.wait_since = None;
        }
        if !allow_freeze {
            self.ready = true;
            self.wait_since = None;
            let set_frozen = self.frozen.then_some(false);
            self.frozen = false;
            return CollisionStep {
                set_load_flag: fresh,
                request_collision: fresh || !collision_loaded,
                set_frozen,
                ground_now: false,
                mode: CollisionMode::Drive,
            };
        }
        if !self.ready {
            let since = *self.wait_since.get_or_insert(now);
            let timed_out = now - since >= COLLISION_TIMEOUT_MS;
            if collision_loaded || timed_out {
                self.ready = true;
                self.wait_since = None;
                let set_frozen = self.frozen.then_some(false);
                self.frozen = false;
                return CollisionStep {
                    set_load_flag: fresh,
                    request_collision: fresh || !collision_loaded,
                    set_frozen,
                    ground_now: true,
                    mode: CollisionMode::Drive,
                };
            }
            let set_frozen = (!self.frozen).then_some(true);
            self.frozen = true;
            return CollisionStep {
                set_load_flag: fresh,
                request_collision: true,
                set_frozen,
                ground_now: false,
                mode: CollisionMode::SpawnHold,
            };
        }
        if !collision_loaded {
            let set_frozen = (!self.frozen).then_some(true);
            self.frozen = true;
            return CollisionStep {
                set_load_flag: false,
                request_collision: true,
                set_frozen,
                ground_now: false,
                mode: CollisionMode::RuntimeHold,
            };
        }
        let set_frozen = self.frozen.then_some(false);
        self.frozen = false;
        CollisionStep {
            set_load_flag: false,
            request_collision: false,
            set_frozen,
            ground_now: false,
            mode: CollisionMode::Drive,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    pub fn entity(&self) -> Option<Entity> {
        self.entity
    }

    pub fn reset(&mut self) {
        *self = CollisionGate::default();
    }
}

/// From angle `a` towards `b` (radians), `t` of the way, the short way
/// round; the result in `-pi..=pi`.
pub fn lerp_angle(a: f32, b: f32, t: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    let turn = (b - a + PI).rem_euclid(TAU) - PI;
    let r = (a + turn * t + PI).rem_euclid(TAU) - PI;
    if r <= -PI { r + TAU } else { r }
}

/// A steered vehicle's rotation (pitch, roll, yaw; radians) eased from
/// `current` towards `want` by [`CAR_EASE`].
pub fn blend_rotation(current: Vec3, want: Vec3) -> Vec3 {
    if !current.iter().all(|c| c.is_finite()) {
        return want;
    }
    [lerp_angle(current[0], want[0], CAR_EASE), lerp_angle(current[1], want[1], CAR_EASE), lerp_angle(current[2], want[2], CAR_EASE)]
}

/// What steering asks of a vehicle this tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Steer {
    pub velocity: Vec3,
    /// Its handbrake on (parked: no micro-drift) or off.
    pub handbrake: bool,
    /// Sunk below the road: put at this height first (and on its wheels).
    pub lift_to: Option<f32>,
}

/// [`steer`], by the rules of `kind`:
///
/// - On wheels: [`steer`] (the suspension owns the vertical speed on the
///   road); held still by the handbrake while the remote vehicle stands
///   ([`PARKED_SPEED_MS`], [`PARKED_GAP_M`]); lifted back onto the road
///   (`ground_z`, probed just above it) when it sank [`FLOOR_SINK_M`] below.
/// - A boat: the same on the water's plane, its height pulled softly
///   ([`BOAT_PULL_Z`]) towards the remote one's: never to any ground.
/// - An aircraft: all three axes followed ([`AIR_PULL_Z`], up to
///   [`AIR_VZ_MAX`]): never left to gravity.
#[allow(clippy::too_many_arguments)]
pub fn steer_typed(
    kind: VehicleKind,
    want_position: Vec3,
    want_velocity: Vec3,
    here: Vec3,
    current: Vec3,
    on_ground: bool,
    ground_z: Option<f32>,
    tune: &Tune,
) -> Steer {
    let dz = want_position[2] - here[2];
    match kind {
        VehicleKind::Ground | VehicleKind::Bike => {
            let lift_to = ground_z.filter(|g| here[2] < g - FLOOR_SINK_M && g - here[2] <= FLOOR_PROBE_M + FLOOR_SINK_M).map(|g| g + FLOOR_SINK_M);
            let gap = (want_position[0] - here[0]).hypot(want_position[1] - here[1]);
            let parked = want_velocity[0].hypot(want_velocity[1]) < PARKED_SPEED_MS && gap < PARKED_GAP_M && dz.abs() < CAR_GROUND_DZ_M;
            if parked {
                let vz = if current[2].is_finite() { current[2] } else { 0.0 };
                return Steer { velocity: [0.0, 0.0, vz], handbrake: true, lift_to };
            }
            Steer { velocity: steer(want_position, want_velocity, here, current, on_ground, tune), handbrake: false, lift_to }
        }
        VehicleKind::Boat | VehicleKind::Air => {
            let flat = steer(want_position, [want_velocity[0], want_velocity[1], 0.0], here, current, false, tune);
            let (share, bound) = if kind == VehicleKind::Boat { (BOAT_PULL_Z, CAR_VZ_MAX) } else { (AIR_PULL_Z, AIR_VZ_MAX) };
            let vz = (want_velocity[2] + dz * tune.car_pull * share).clamp(-bound, bound);
            Steer { velocity: [flat[0], flat[1], vz], handbrake: false, lift_to: None }
        }
    }
}

/// Where a vehicle of `kind` is warped to instead of `want`: on wheels never
/// below [`WARP_GROUND_CLEAR_M`] over the ground, an aircraft never below
/// [`WARP_AIR_CLEAR_M`], a boat where it floats (the ground under water is
/// the seabed). The ground counts only within [`WARP_GROUND_WINDOW_M`] of
/// `want` (a probe that found a roof or a cave floor is not believed).
pub fn safe_warp_pos(kind: VehicleKind, want: Vec3, ground_z: Option<f32>) -> Vec3 {
    let clear = match kind {
        VehicleKind::Ground | VehicleKind::Bike => WARP_GROUND_CLEAR_M,
        VehicleKind::Air => WARP_AIR_CLEAR_M,
        VehicleKind::Boat => return want,
    };
    match ground_z.filter(|g| g.is_finite() && (g - want[2]).abs() <= WARP_GROUND_WINDOW_M) {
        Some(g) => [want[0], want[1], want[2].max(g + clear)],
        None => want,
    }
}

/// [`blend_rotation`] by the rules of `kind`: on wheels the pitch and roll
/// ease in slowly ([`GROUND_TILT_EASE`], [`BIKE_TILT_EASE`]: the suspension
/// and the lean are the vehicle's own), the heading at [`CAR_EASE`]; a
/// hull all three at [`BOAT_EASE`]; an aircraft all three at [`AIR_EASE`].
pub fn blend_rotation_typed(kind: VehicleKind, current: Vec3, want: Vec3) -> Vec3 {
    if !current.iter().all(|c| c.is_finite()) {
        return want;
    }
    let (tilt, yaw) = match kind {
        VehicleKind::Ground => (GROUND_TILT_EASE, CAR_EASE),
        VehicleKind::Bike => (BIKE_TILT_EASE, CAR_EASE),
        VehicleKind::Boat => (BOAT_EASE, BOAT_EASE),
        VehicleKind::Air => (AIR_EASE, AIR_EASE),
    };
    [lerp_angle(current[0], want[0], tilt), lerp_angle(current[1], want[1], tilt), lerp_angle(current[2], want[2], yaw)]
}

/// How far off a steered vehicle may be before it is warped: farther while
/// the local player rides in it ([`PASSENGER_WARP_M`]), never nearer than
/// `car_warp_m`.
pub fn warp_limit(tune: &Tune, local_inside: bool) -> f32 {
    if local_inside { tune.car_warp_m.max(PASSENGER_WARP_M) } else { tune.car_warp_m }
}

/// The vehicle the local player sits in, and where.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalRide {
    pub id: Entity,
    pub model: u64,
    pub at: Vec3,
    /// -1 the driver's seat, 0.. a passenger's.
    pub seat: i8,
    pub kind: VehicleKind,
    /// Its network id (0: not known).
    pub net_id: u16,
}

/// A vehicle of the world near a remote driver's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Nearby {
    pub record: usize,
    pub id: Entity,
    pub model: u64,
    pub at: Vec3,
    /// Nobody at the wheel, and neither the local player's nor a stand-in's.
    pub free: bool,
}

/// Which vehicle here a remote driver's stand-in uses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DrivePlan {
    /// Its own (kept, or asked for).
    Own,
    /// The remote vehicle is beyond [`SPAWN_RANGE_M`]: nothing is asked for;
    /// the stand-in stands where the vehicle is.
    TooFar,
    /// The local player sits in that very vehicle here: no second one. The
    /// stand-in sits in `seat`; with the wheel (`steer`) it moves it.
    Share { id: Entity, seat: i8, steer: bool },
    /// An empty vehicle of that model is right there: it becomes the stand-in's.
    Adopt { record: usize, id: Entity },
}

/// A remote driver's vehicle as reported: model, network id, kind, where.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Wanted {
    pub model: u64,
    pub net_id: u16,
    pub kind: VehicleKind,
    pub at: Vec3,
}

/// The local player's vehicle, when it is the remote driver's one here
/// ([`same_vehicle`] within [`share_within`]).
pub fn shared_ride(want: Wanted, local: Option<LocalRide>, book: &VehicleBook) -> Option<DrivePlan> {
    let l = local.filter(|l| same_vehicle(want.model, want.net_id, want.at, l.id, l.model, l.net_id, l.at, share_within(want.kind), book))?;
    Some(if l.seat == -1 {
        // Both at the wheel of one vehicle: the stand-in rides beside the local player.
        DrivePlan::Share { id: l.id, seat: 0, steer: false }
    } else {
        // The local player is a passenger: the stand-in drives that vehicle.
        DrivePlan::Share { id: l.id, seat: -1, steer: true }
    })
}

/// The nearest free vehicle of `model` within [`adopt_within`] of `at`.
pub fn adoptable(near: &[Nearby], model: u64, at: Vec3, kind: VehicleKind) -> Option<Nearby> {
    near.iter()
        .filter(|n| n.free && n.model == model && far(n.at, at) < adopt_within(kind))
        .min_by(|a, b| far(a.at, at).total_cmp(&far(b.at, at)))
        .copied()
}

/// Decides which vehicle a remote driver's stand-in uses; `near` (the
/// world's vehicles around, costly to list) is asked only when needed.
pub fn plan_drive(
    want: Wanted,
    car: &Car,
    local_pos: Option<Vec3>,
    local: Option<LocalRide>,
    book: &VehicleBook,
    near: impl FnOnce() -> Vec<Nearby>,
) -> DrivePlan {
    let (model, want_at) = (want.model, want.at);
    if let Some(share) = shared_ride(want, local, book) {
        return share;
    }
    let underway = car.model() == Some(model) && matches!(car, Car::Here { .. } | Car::Loading { .. } | Car::Asked { .. });
    if underway {
        return DrivePlan::Own;
    }
    if local_pos.is_some_and(|p| far(p, want_at) > SPAWN_RANGE_M) {
        return DrivePlan::TooFar;
    }
    if matches!(car, Car::Failed { .. }) {
        // Waiting to try again (a late arrival is taken by `Car::step`): the
        // world is looked through once per attempt, not every tick.
        return DrivePlan::Own;
    }
    match adoptable(&near(), model, want_at, want.kind) {
        Some(n) => DrivePlan::Adopt { record: n.record, id: n.id },
        None => DrivePlan::Own,
    }
}

/// What becomes of a stand-in's own vehicle while its player is on foot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leave {
    Nothing,
    /// Within the grace: the player may get back in.
    Wait,
    /// Out of the world with it.
    Destroy,
    /// The local player sits in it: theirs now, left in the world.
    Detach,
}

/// The grace after a remote player got out of their vehicle.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LeaveTimer {
    since: Option<f64>,
}

impl LeaveTimer {
    /// The remote player is in a vehicle again.
    pub fn cancel(&mut self) {
        self.since = None;
    }

    /// `preserve`: the local player stands right by it or is getting into it
    /// ([`should_preserve_vehicle`]): when the grace ends it is handed over to
    /// the world ([`Leave::Detach`]), never removed under them.
    pub fn step(&mut self, has_car: bool, local_inside: bool, preserve: bool, now: f64) -> Leave {
        if !has_car {
            self.since = None;
            return Leave::Nothing;
        }
        if local_inside {
            self.since = None;
            return Leave::Detach;
        }
        let since = *self.since.get_or_insert(now);
        if now - since >= CAR_LEAVE_GRACE_MS {
            self.since = None;
            if preserve { Leave::Detach } else { Leave::Destroy }
        } else {
            Leave::Wait
        }
    }
}

/// What to do about a stand-in that should sit in a seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatFix {
    /// It sits there.
    Fine,
    /// Seat it again: `evict` an NPC sitting there first; `teleport` it
    /// beside the vehicle first (too far away, or where it is unknown).
    Reseat { evict: bool, teleport: bool },
    /// The local player or another stand-in sits there: another seat is needed.
    Blocked,
    /// Nobody sits there, yet the title says it is not free: someone is
    /// getting in. Left alone for now.
    Wait,
}

/// `occupant`: who the game says sits in the seat; `me`: the stand-in;
/// `protected`: the local player and the other stand-ins; `apart`: the
/// stand-in's distance to the vehicle; `free`: whether the title says the
/// seat is free (`None`: not asked).
pub fn seat_fix(occupant: Option<Entity>, me: Entity, protected: &[Entity], apart: Option<f32>, free: Option<bool>) -> SeatFix {
    let teleport = apart.is_none_or(|d| d > SEAT_TELEPORT_M);
    match occupant {
        Some(o) if o == me => SeatFix::Fine,
        Some(o) if protected.contains(&o) => SeatFix::Blocked,
        Some(_) => SeatFix::Reseat { evict: true, teleport },
        None if free == Some(false) => SeatFix::Wait,
        None => SeatFix::Reseat { evict: false, teleport },
    }
}

/// The next passenger seat to try when one is blocked (none for the driver's).
pub fn next_seat(seat: i8) -> Option<i8> {
    (0..2).contains(&seat).then_some(seat + 1)
}

/// When a stand-in's seat is checked: at once for a new vehicle or seat,
/// then every [`SEAT_CHECK_MS`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SeatCheck {
    vehicle: Option<Entity>,
    seat: i8,
    next_ms: f64,
    /// The last check's answer (for the log).
    pub ok: Option<bool>,
    /// Times the stand-in had to be seated again.
    pub fixes: u32,
    /// Checks in a row that found its seat being got into.
    waits: u32,
}

impl SeatCheck {
    pub fn due(&mut self, vehicle: Entity, seat: i8, now: f64) -> bool {
        if self.vehicle != Some(vehicle) || self.seat != seat || now >= self.next_ms {
            self.vehicle = Some(vehicle);
            self.seat = seat;
            self.next_ms = now + SEAT_CHECK_MS;
            return true;
        }
        false
    }

    pub fn clear(&mut self) {
        *self = SeatCheck { fixes: self.fixes, ..SeatCheck::default() };
    }

    /// The seat is being got into ([`SeatFix::Wait`]): whether to keep
    /// waiting (up to [`SEAT_WAIT_CHECKS`] checks in a row) rather than seat
    /// the stand-in anyway.
    pub fn wait_more(&mut self) -> bool {
        self.waits += 1;
        self.waits <= SEAT_WAIT_CHECKS
    }

    /// The seat was not being got into this check.
    pub fn settled(&mut self) {
        self.waits = 0;
    }
}

/// Whether a remote driver's vehicle is too far off to be steered there
/// (warped instead); see [`warp_limit`].
pub fn needs_warp(want_position: Vec3, here: Vec3, tune: &Tune, local_inside: bool) -> bool {
    far(want_position, here) > warp_limit(tune, local_inside)
}

/// A vehicle here that a player drives: where a passenger can be seated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Seatable {
    pub id: Entity,
    pub model: u64,
    pub at: Vec3,
    /// Its network id (0: not known).
    pub net_id: u16,
}

/// The vehicle here a remote passenger rides in: the one with their
/// vehicle's network id whatever the distance, else the nearest of `model`
/// within [`seat_within`] of `at` that is not known to be another vehicle.
pub fn find_seat(seats: &[Seatable], want: Wanted, book: &VehicleBook) -> Option<Seatable> {
    let exact = |s: &&Seatable| {
        want.net_id != 0 && s.model == want.model && (s.net_id == want.net_id || book.entity_of(want.net_id, want.model) == Some(s.id))
    };
    if let Some(s) = seats.iter().find(exact) {
        return Some(*s);
    }
    seats
        .iter()
        .filter(|s| same_vehicle(want.model, want.net_id, want.at, s.id, s.model, s.net_id, s.at, seat_within(want.kind), book))
        .min_by(|a, b| far(a.at, want.at).total_cmp(&far(b.at, want.at)))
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
        let_go: Vec<Entity>,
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
        fn let_go(&mut self, id: Entity) {
            self.let_go.push(id);
        }
        fn destroy(&mut self, record: usize, _id: Entity) {
            self.destroyed.push(record);
            if let Some(v) = self.vehicles.get_mut(&record) {
                v.3 = false;
            }
        }
    }

    fn want(model: u64, at: Vec3) -> Wanted {
        Wanted { model, net_id: 0, kind: VehicleKind::Ground, at }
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
        let v = steer([10.0, 0.0, 0.0], [5.0, 0.0, 0.0], [9.0, 0.5, 0.0], [0.0; 3], false, &t);
        assert_eq!(v, [5.0 + t.car_pull, -0.5 * t.car_pull, 0.0]);
        assert_eq!(steer([1.0; 3], [2.0, 3.0, 4.0], [1.0; 3], [0.0; 3], false, &t), [2.0, 3.0, 4.0], "on the spot: their speed");
        // In the air: half the pull, and never faster than CAR_VZ_MAX (live: dz +0.7..+1.2 m bounces).
        let v = steer([0.0, 0.0, 2.4], [0.0; 3], [0.0, 0.0, 3.4], [0.0; 3], false, &t);
        assert!((v[2] + t.car_pull * CAR_PULL_Z).abs() < 1e-6, "{v:?}");
        assert_eq!(steer([0.0, 0.0, 100.0], [0.0; 3], [0.0; 3], [0.0; 3], false, &t)[2], CAR_VZ_MAX);
        assert_eq!(steer([0.0, 0.0, -100.0], [0.0, 0.0, -30.0], [0.0; 3], [0.0; 3], false, &t)[2], -CAR_VZ_MAX);
        assert!(!needs_warp([0.0; 3], [t.car_warp_m - 0.1, 0.0, 0.0], &t, false));
        assert!(needs_warp([0.0; 3], [t.car_warp_m + 0.1, 0.0, 0.0], &t, false));
        assert!((12.0..=20.0).contains(&t.car_warp_m));
    }

    #[test]
    fn a_burst_of_packets_never_slingshots_the_vehicle() {
        let t = Tune::DEFAULT;
        // 30 m behind a car doing 10 m/s: the pull alone would ask 130 m/s.
        let v = steer([30.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0; 3], [0.0; 3], true, &t);
        assert!((v[0].hypot(v[1]) - (10.0 + CAR_CATCH_UP_MS)).abs() < 1e-4, "{v:?}");
        assert!(v[0] > 0.0 && v[1].abs() < 1e-6, "still towards it: {v:?}");
        // Diagonal: the cap is on the map speed, the direction kept.
        let v = steer([20.0, 20.0, 0.0], [0.0; 3], [0.0; 3], [0.0; 3], true, &t);
        assert!((v[0].hypot(v[1]) - CAR_CATCH_UP_MS).abs() < 1e-4 && (v[0] - v[1]).abs() < 1e-4, "{v:?}");
        // Within the cap nothing changes.
        let v = steer([1.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0; 3], [0.0; 3], true, &t);
        assert_eq!(v[0], 10.0 + t.car_pull);
    }

    #[test]
    fn on_the_ground_the_wheels_keep_their_own_vertical_speed() {
        let t = Tune::DEFAULT;
        // On the road, 0.5 m off their height: gravity and the suspension decide.
        let v = steer([0.0, 0.0, 10.5], [5.0, 0.0, 1.0], [0.0, 0.0, 10.0], [5.0, 0.0, -0.3], true, &t);
        assert_eq!(v[2], -0.3);
        // A metre off (a ramp, a drop): pulled gently.
        let v = steer([0.0, 0.0, 11.0], [0.0; 3], [0.0, 0.0, 10.0], [0.0, 0.0, -0.3], true, &t);
        assert!((v[2] - t.car_pull * CAR_PULL_Z).abs() < 1e-6, "{v:?}");
        // In the air: pulled, whatever its own speed.
        let v = steer([0.0, 0.0, 10.5], [0.0, 0.0, 2.0], [0.0, 0.0, 10.0], [0.0, 0.0, -9.0], false, &t);
        assert!((v[2] - (2.0 + 0.5 * t.car_pull * CAR_PULL_Z)).abs() < 1e-6, "{v:?}");
        // A non-finite own speed is never passed on.
        let v = steer([0.0, 0.0, 10.0], [0.0; 3], [0.0, 0.0, 10.0], [0.0, 0.0, f32::NAN], true, &t);
        assert_eq!(v[2], 0.0);
    }

    #[test]
    fn rotation_is_eased_the_short_way_not_snapped() {
        use std::f32::consts::PI;
        let r = blend_rotation([0.0, 0.0, 0.0], [0.4, -0.4, 1.0]);
        assert!((r[0] - 0.1).abs() < 1e-6 && (r[1] + 0.1).abs() < 1e-6 && (r[2] - 0.25).abs() < 1e-6, "{r:?}");
        // Across the seam: from 3.1 to -3.1 is 0.083 rad the short way, not 6.2 the long way.
        let yaw = blend_rotation([0.0, 0.0, 3.1], [0.0, 0.0, -3.1])[2];
        assert!(yaw.abs() > 3.1 && yaw.abs() <= PI, "{yaw}");
        // Repeated, it converges on theirs.
        let mut cur = [0.2, -0.1, -2.9];
        for _ in 0..60 {
            cur = blend_rotation(cur, [0.0, 0.0, 2.9]);
        }
        assert!(cur[0].abs() < 1e-4 && cur[1].abs() < 1e-4 && (cur[2] - 2.9).abs() < 1e-4, "{cur:?}");
        // Unknown current rotation: theirs.
        assert_eq!(blend_rotation([f32::NAN, 0.0, 0.0], [0.1, 0.2, 0.3]), [0.1, 0.2, 0.3]);
        assert!((lerp_angle(-PI + 0.05, PI - 0.05, 0.5).abs() - PI).abs() < 1e-5);
        assert!((lerp_angle(1.0, 2.0, 1.0) - 2.0).abs() < 1e-6);
    }

    #[test]
    fn a_vehicle_the_local_player_rides_in_glides_instead_of_warping() {
        let t = Tune::DEFAULT;
        assert_eq!(warp_limit(&t, false), t.car_warp_m);
        assert_eq!(warp_limit(&t, true), PASSENGER_WARP_M);
        let at = [30.0, 0.0, 0.0];
        assert!(needs_warp(at, [0.0; 3], &t, false), "30 m off: warped when nobody rides in it");
        assert!(!needs_warp(at, [0.0; 3], &t, true), "glided while the local player rides in it");
        assert!(needs_warp([41.0, 0.0, 0.0], [0.0; 3], &t, true), "beyond 40 m: warped even then");
        // A tuning above 40 m is kept.
        let wide = Tune { car_warp_m: 60.0, ..t };
        assert_eq!(warp_limit(&wide, true), 60.0);
    }

    #[test]
    fn a_passenger_is_seated_in_the_nearest_vehicle_of_their_model() {
        let seats = [
            Seatable { id: [1, 0], model: 5, at: [0.0, 0.0, 0.0], net_id: 0 },
            Seatable { id: [2, 0], model: 5, at: [3.0, 0.0, 0.0], net_id: 0 },
            Seatable { id: [3, 0], model: 6, at: [2.9, 0.0, 0.0], net_id: 0 },
        ];
        let book = VehicleBook::default();
        assert_eq!(find_seat(&seats, want(5, [2.8, 0.0, 0.0]), &book).map(|s| s.id), Some([2, 0]));
        assert_eq!(find_seat(&seats, want(6, [2.8, 0.0, 0.0]), &book).map(|s| s.id), Some([3, 0]));
        assert_eq!(find_seat(&seats, want(5, [40.0, 0.0, 0.0]), &book), None, "too far");
        assert_eq!(find_seat(&seats, want(9, [0.0; 3]), &book), None, "no such model");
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

    #[test]
    fn a_stand_ins_vehicle_goes_after_the_grace_unless_its_player_gets_back_in() {
        let mut l = LeaveTimer::default();
        assert_eq!(l.step(false, false, false, 0.0), Leave::Nothing, "no vehicle: nothing to do");
        assert_eq!(l.step(true, false, false, 100.0), Leave::Wait);
        assert_eq!(l.step(true, false, false, 100.0 + CAR_LEAVE_GRACE_MS - 1.0), Leave::Wait);
        assert_eq!(l.step(true, false, false, 100.0 + CAR_LEAVE_GRACE_MS), Leave::Destroy);
        // Getting back in within the grace cancels it; the next exit starts over.
        let mut l = LeaveTimer::default();
        assert_eq!(l.step(true, false, false, 0.0), Leave::Wait);
        l.cancel();
        assert_eq!(l.step(true, false, false, 1400.0), Leave::Wait, "a fresh grace");
        assert_eq!(l.step(true, false, false, 1400.0 + CAR_LEAVE_GRACE_MS), Leave::Destroy);
        // The dropped vehicle really goes, and its model is let go.
        let mut w = world();
        let mut car = Car::None;
        let mut t = 0.0;
        while car.here().is_none() {
            car.step(&mut w, 7, [0.0; 3], 0.0, t);
            t += 10.0;
        }
        let Car::Here { entity, .. } = car else { unreachable!() };
        car.drop_in(&mut w);
        assert_eq!(w.destroyed, vec![entity]);
        assert_eq!(w.released, vec![7]);
    }

    #[test]
    fn a_vehicle_the_local_player_sits_in_is_handed_over_not_destroyed() {
        let mut l = LeaveTimer::default();
        assert_eq!(l.step(true, false, false, 0.0), Leave::Wait);
        assert_eq!(l.step(true, true, false, 500.0), Leave::Detach, "the local player got in during the grace");
        let mut w = world();
        let mut car = Car::None;
        let mut t = 0.0;
        while car.here().is_none() {
            car.step(&mut w, 7, [0.0; 3], 0.0, t);
            t += 10.0;
        }
        let id = car.here().unwrap();
        car.detach(&mut w);
        assert_eq!(car, Car::None);
        assert!(w.destroyed.is_empty(), "left in the world");
        assert_eq!(w.let_go, vec![id]);
        assert_eq!(w.released, vec![7]);
        assert!(w.exists(id));
        // Detaching while it was only asked for simply lets go.
        let mut car = Car::Loading { model: 8, since: 0.0 };
        car.detach(&mut w);
        assert_eq!(car, Car::None);
        assert!(w.released.contains(&8));
    }

    #[test]
    fn no_duplicate_when_the_local_player_sits_in_that_vehicle_or_an_empty_one_stands_there() {
        let at = [100.0, 0.0, 5.0];
        let mine = LocalRide { id: [50, 0], model: 7, at: [101.0, 0.0, 5.0], seat: -1, kind: VehicleKind::Ground, net_id: 0 };
        let book = VehicleBook::default();
        let nothing = || -> Vec<Nearby> { panic!("not looked at") };
        // Live case: the local player drives the car the remote player is reported in.
        assert_eq!(plan_drive(want(7, at), &Car::None, Some(at), Some(mine), &book, nothing), DrivePlan::Share { id: [50, 0], seat: 0, steer: false });
        // The local player is a passenger: the stand-in drives that same vehicle.
        let passenger = LocalRide { seat: 0, ..mine };
        assert_eq!(
            plan_drive(want(7, at), &Car::None, Some(at), Some(passenger), &book, nothing),
            DrivePlan::Share { id: [50, 0], seat: -1, steer: true }
        );
        // Even with a vehicle of its own already here, no second one is driven on top.
        let own = Car::Here { model: 7, entity: 1, id: [9, 0], held: true, adopted: false };
        assert!(matches!(plan_drive(want(7, at), &own, Some(at), Some(mine), &book, nothing), DrivePlan::Share { .. }));
        // Another model, or too far: not shared.
        assert_eq!(shared_ride(want(8, at), Some(mine), &book), None);
        assert_eq!(shared_ride(want(7, [120.0, 0.0, 5.0]), Some(mine), &book), None);
        assert_eq!(shared_ride(want(0, at), Some(LocalRide { model: 0, ..mine }), &book), None, "an unknown model is never shared");
        // An empty vehicle of the model right there is adopted.
        let near = vec![
            Nearby { record: 1, id: [1, 0], model: 7, at: [103.0, 0.0, 5.0], free: true },
            Nearby { record: 2, id: [2, 0], model: 7, at: [100.5, 0.0, 5.0], free: false },
            Nearby { record: 3, id: [3, 0], model: 9, at: [100.0, 0.0, 5.0], free: true },
            Nearby { record: 4, id: [4, 0], model: 7, at: [101.0, 0.5, 5.0], free: true },
        ];
        assert_eq!(plan_drive(want(7, at), &Car::None, Some(at), None, &book, || near.clone()), DrivePlan::Adopt { record: 4, id: [4, 0] });
        assert_eq!(adoptable(&near, 7, [120.0, 0.0, 5.0], VehicleKind::Ground), None, "farther than ADOPT_WITHIN_M");
        assert_eq!(plan_drive(want(7, at), &Car::None, Some(at), None, &book, Vec::new), DrivePlan::Own, "nothing to take: ask for one");
        // A vehicle of its own on its way is not second-guessed.
        assert_eq!(plan_drive(want(7, at), &Car::Loading { model: 7, since: 0.0 }, Some(at), None, &book, nothing), DrivePlan::Own);
        // Adopting keeps it (protected), without holding a model request.
        let mut w = world();
        let r = w.add(7, [101.0, 0.5, 5.0]);
        let id = w.script_id(r).unwrap();
        let mut car = Car::None;
        car.adopt(&mut w, 7, r, id);
        assert_eq!(car, Car::Here { model: 7, entity: r, id, held: false, adopted: true });
        assert_eq!(w.kept, vec![id]);
        car.drop_in(&mut w);
        assert!(w.released.is_empty(), "never asked for, never released");
        assert!(w.destroyed.is_empty(), "an adopted vehicle of the world is never destroyed");
        assert_eq!(w.let_go.last(), Some(&id), "only let go");
    }

    #[test]
    fn nothing_is_asked_for_beyond_streaming_range() {
        let at = [150.0, 0.0, 0.0];
        let none = Vec::new;
        let b = VehicleBook::default();
        let w = want(7, at);
        assert_eq!(plan_drive(w, &Car::None, Some([0.0; 3]), None, &b, none), DrivePlan::TooFar, "150 m (live: the request timed out)");
        assert_eq!(plan_drive(w, &Car::Failed { model: 7, until: 0.0, late: None }, Some([0.0; 3]), None, &b, none), DrivePlan::TooFar);
        assert_eq!(plan_drive(w, &Car::None, Some([45.0, 0.0, 0.0]), None, &b, none), DrivePlan::Own, "105 m: asked for");
        assert_eq!(plan_drive(w, &Car::None, None, None, &b, none), DrivePlan::Own, "the local player's place unknown");
        let waiting = Car::Failed { model: 7, until: 0.0, late: None };
        assert_eq!(plan_drive(w, &waiting, Some([45.0, 0.0, 0.0]), None, &b, || panic!("not every tick")), DrivePlan::Own);
        // Its own vehicle that it already has follows it out of range.
        let own = Car::Here { model: 7, entity: 1, id: [9, 0], held: true, adopted: false };
        assert_eq!(plan_drive(w, &own, Some([0.0; 3]), None, &b, none), DrivePlan::Own);
    }

    #[test]
    fn a_vehicle_that_arrives_after_its_request_timed_out_is_taken_not_asked_for_again() {
        let mut w = World { appear_steps: u32::MAX, ..world() };
        let mut car = Car::None;
        let at = [10.0, 0.0, 0.0];
        for t in [0.0, 10.0, 20.0, 30.0] {
            car.step(&mut w, 7, at, 0.0, t);
        }
        assert!(matches!(car, Car::Asked { .. }));
        car.step(&mut w, 7, at, 0.0, 30.0 + CAR_WAIT_MS + 1.0);
        assert!(matches!(car, Car::Failed { late: Some(_), .. }), "{car:?}");
        // It comes late, near where it was asked for.
        w.pending = None;
        let late = w.add(7, [11.0, 0.0, 0.0]);
        let got = car.step(&mut w, 7, at, 0.0, 30.0 + CAR_WAIT_MS + 100.0);
        assert_eq!(got, w.script_id(late));
        assert!(matches!(car, Car::Here { held: false, .. }), "{car:?}");
        assert_eq!(w.kept.last().copied(), got);
    }

    #[test]
    fn a_stand_in_not_in_its_seat_is_seated_again() {
        let me = [7, 0];
        let local = [1, 0];
        let other_stand_in = [2, 0];
        let protected = [local, other_stand_in];
        assert_eq!(seat_fix(Some(me), me, &protected, Some(0.5), None), SeatFix::Fine);
        // Live: in_veh=true but beside the vehicle (dz +0.7..+1.2 m): seat again.
        assert_eq!(seat_fix(None, me, &protected, Some(1.2), Some(true)), SeatFix::Reseat { evict: false, teleport: false });
        assert_eq!(seat_fix(None, me, &protected, Some(40.0), Some(true)), SeatFix::Reseat { evict: false, teleport: true });
        assert_eq!(seat_fix(None, me, &protected, None, None), SeatFix::Reseat { evict: false, teleport: true });
        // An NPC took the seat: out with it (whatever the title says of the seat).
        assert_eq!(seat_fix(Some([9, 9]), me, &protected, Some(1.0), Some(false)), SeatFix::Reseat { evict: true, teleport: false });
        // The local player (or another stand-in) is never pulled out.
        assert_eq!(seat_fix(Some(local), me, &protected, Some(1.0), Some(false)), SeatFix::Blocked);
        assert_eq!(seat_fix(Some(other_stand_in), me, &protected, Some(1.0), Some(false)), SeatFix::Blocked);
        // Nobody in it but not free: someone is getting in; waited for, up to SEAT_WAIT_CHECKS checks.
        assert_eq!(seat_fix(None, me, &protected, Some(1.0), Some(false)), SeatFix::Wait);
        let mut c = SeatCheck::default();
        for _ in 0..SEAT_WAIT_CHECKS {
            assert!(c.wait_more());
        }
        assert!(!c.wait_more(), "then taken anyway");
        c.settled();
        assert!(c.wait_more(), "a new wait starts over");
        c.clear();
        assert!(c.wait_more());
        assert_eq!((next_seat(0), next_seat(1), next_seat(2), next_seat(-1)), (Some(1), Some(2), None, None));
        // Checked at once for a new vehicle or seat, then every SEAT_CHECK_MS.
        let mut c = SeatCheck::default();
        assert!(c.due([5, 0], -1, 0.0));
        assert!(!c.due([5, 0], -1, SEAT_CHECK_MS - 1.0));
        assert!(c.due([5, 0], -1, SEAT_CHECK_MS));
        assert!(c.due([5, 0], 0, SEAT_CHECK_MS + 1.0), "another seat");
        assert!(c.due([6, 0], 0, SEAT_CHECK_MS + 2.0), "another vehicle");
        c.fixes = 3;
        c.clear();
        assert_eq!(c.fixes, 3, "the count survives");
        assert!(c.due([6, 0], 0, SEAT_CHECK_MS + 3.0));
    }

    const KINDS: [VehicleKind; 4] = [VehicleKind::Ground, VehicleKind::Bike, VehicleKind::Boat, VehicleKind::Air];

    #[test]
    fn every_kind_crosses_the_shared_file_and_types_map_to_kinds() {
        for k in KINDS {
            assert_eq!(VehicleKind::from_u8(k.as_u8()), k);
        }
        assert_eq!(VehicleKind::from_u8(200), VehicleKind::Ground, "an unknown byte is the safe default");
        assert_eq!(
            (KINDS.map(|k| k.on_wheels()), KINDS.map(|k| k.wide())),
            ([true, true, false, false], [false, false, true, true])
        );
        assert_eq!(kind_of_vehicle_type(0), Some(VehicleKind::Ground), "car");
        assert_eq!(kind_of_vehicle_type(2), Some(VehicleKind::Ground), "quad");
        assert_eq!(kind_of_vehicle_type(7), Some(VehicleKind::Bike));
        assert_eq!(kind_of_vehicle_type(8), Some(VehicleKind::Bike), "bicycle");
        for t in 9..=11 {
            assert_eq!(kind_of_vehicle_type(t), Some(VehicleKind::Boat), "type {t}");
        }
        assert_eq!(kind_of_vehicle_type(1), Some(VehicleKind::Air), "plane");
        assert_eq!(kind_of_vehicle_type(5), Some(VehicleKind::Air), "helicopter");
        assert_eq!((kind_of_vehicle_type(12), kind_of_vehicle_type(13), kind_of_vehicle_type(99)), (None, None, None), "trains, unknown");
        // Radii: generous on the road, wider on water and in the air.
        assert_eq!(KINDS.map(share_within), [14.0, 14.0, 24.0, 24.0]);
        assert_eq!(KINDS.map(adopt_within), [14.0, 14.0, 24.0, 24.0]);
        assert_eq!(KINDS.map(seat_within), [18.0, 18.0, 30.0, 30.0]);
        assert_eq!(KINDS.map(board_guard_within), [6.0, 6.0, 14.0, 14.0]);
    }

    #[test]
    fn network_ids_decide_before_distance_does() {
        let book = VehicleBook::default();
        let (here, there) = ([0.0; 3], [200.0, 0.0, 0.0]);
        // The same id: the same vehicle, 200 m apart (a late report of a fast one).
        assert!(same_vehicle(7, 5, there, [1, 0], 7, 5, here, 14.0, &book));
        // Two known ids that differ: two vehicles, side by side.
        assert!(!same_vehicle(7, 5, [1.0, 0.0, 0.0], [1, 0], 7, 6, here, 14.0, &book));
        // Ids unknown on either side: by distance.
        assert!(same_vehicle(7, 5, [10.0, 0.0, 0.0], [1, 0], 7, 0, here, 14.0, &book));
        assert!(same_vehicle(7, 0, [10.0, 0.0, 0.0], [1, 0], 7, 6, here, 14.0, &book));
        assert!(!same_vehicle(7, 0, [15.0, 0.0, 0.0], [1, 0], 7, 0, here, 14.0, &book));
        // Never another model, never model 0.
        assert!(!same_vehicle(8, 5, here, [1, 0], 7, 5, here, 14.0, &book));
        assert!(!same_vehicle(0, 0, here, [1, 0], 0, 0, here, 14.0, &book));
        // The book: id 5 learned as vehicle [1, 0] finds it at any distance, and only it.
        let mut book = VehicleBook::default();
        book.bind(5, 7, [1, 0]);
        assert!(same_vehicle(7, 5, there, [1, 0], 7, 0, here, 14.0, &book));
        assert!(!same_vehicle(7, 5, [1.0, 0.0, 0.0], [2, 0], 7, 0, here, 14.0, &book), "id 5 is known to be another vehicle");
        // Known ids on both sides overrule an older binding.
        assert!(!same_vehicle(7, 5, here, [1, 0], 7, 9, here, 14.0, &book));
    }

    #[test]
    fn the_book_keeps_one_binding_per_id_and_per_vehicle() {
        let mut book = VehicleBook::default();
        book.bind(0, 7, [1, 0]);
        book.bind(3, 0, [1, 0]);
        assert!(book.is_empty(), "no id or no model: nothing learned");
        book.bind(3, 7, [1, 0]);
        book.bind(4, 7, [2, 0]);
        assert_eq!((book.entity_of(3, 7), book.entity_of(3, 8), book.net_id_of([2, 0])), (Some([1, 0]), None, 4));
        // The id moves to another vehicle (the old one was left): one binding each.
        book.bind(3, 7, [5, 0]);
        assert_eq!((book.entity_of(3, 7), book.net_id_of([1, 0]), book.len()), (Some([5, 0]), 0, 2));
        // The vehicle gets a new id: the old id is forgotten.
        book.bind(9, 7, [5, 0]);
        assert_eq!((book.entity_of(3, 7), book.entity_of(9, 7)), (None, Some([5, 0])));
        book.retain(|id| id != [5, 0]);
        assert_eq!((book.len(), book.entity_of(9, 7)), (1, None));
    }

    #[test]
    fn zero_duplication_with_network_ids_at_any_distance() {
        let book = VehicleBook::default();
        let mine = LocalRide { id: [50, 0], model: 7, at: [0.0; 3], seat: -1, kind: VehicleKind::Ground, net_id: 12 };
        // The remote report of the very car the local player drives lags 30 m behind (fast, late): shared.
        let w = Wanted { model: 7, net_id: 12, kind: VehicleKind::Ground, at: [-30.0, 0.0, 0.0] };
        assert_eq!(shared_ride(w, Some(mine), &book), Some(DrivePlan::Share { id: [50, 0], seat: 0, steer: false }));
        // Another player's own car of the same model 3 m off: never merged into the local one.
        let other = Wanted { net_id: 13, at: [3.0, 0.0, 0.0], ..w };
        assert_eq!(shared_ride(other, Some(mine), &book), None);
        assert_eq!(plan_drive(other, &Car::None, Some([0.0; 3]), Some(mine), &book, Vec::new), DrivePlan::Own);
        // Without ids, the generous radius still shares a car 12 m off at speed (was 6 m).
        let noid = LocalRide { net_id: 0, ..mine };
        assert!(shared_ride(Wanted { net_id: 0, at: [12.0, 0.0, 0.0], ..w }, Some(noid), &book).is_some());
        // Boats and aircraft: 20 m off still the same hull.
        let boat = LocalRide { kind: VehicleKind::Boat, ..noid };
        assert!(shared_ride(Wanted { net_id: 0, kind: VehicleKind::Boat, at: [20.0, 0.0, 0.0], ..w }, Some(boat), &book).is_some());
        assert!(shared_ride(Wanted { net_id: 0, kind: VehicleKind::Ground, at: [20.0, 0.0, 0.0], ..w }, Some(noid), &book).is_none());
        // A passenger finds its driver's vehicle by id first, whatever the distance.
        let seats = [
            Seatable { id: [1, 0], model: 7, at: [2.0, 0.0, 0.0], net_id: 13 },
            Seatable { id: [2, 0], model: 7, at: [60.0, 0.0, 0.0], net_id: 12 },
        ];
        assert_eq!(find_seat(&seats, Wanted { at: [0.0; 3], ..w }, &book).map(|s| s.id), Some([2, 0]));
        // An id nobody here has: the nearest vehicle not known to be another one, within reach.
        let seats = [Seatable { id: [1, 0], model: 7, at: [2.0, 0.0, 0.0], net_id: 13 }, Seatable { id: [3, 0], model: 7, at: [5.0, 0.0, 0.0], net_id: 0 }];
        assert_eq!(find_seat(&seats, Wanted { net_id: 99, at: [0.0; 3], ..w }, &book).map(|s| s.id), Some([3, 0]));
        // The book bridges the gap when the local side has no id.
        let mut learned = VehicleBook::default();
        learned.bind(99, 7, [1, 0]);
        assert_eq!(find_seat(&seats, Wanted { net_id: 99, at: [100.0, 0.0, 0.0], ..w }, &learned).map(|s| s.id), Some([1, 0]));
    }

    #[test]
    fn a_short_drop_of_the_in_vehicle_flag_never_ejects_the_stand_in() {
        let mut g = RideGuard::default();
        assert!(!g.step(false, 0.0), "on foot from the start");
        assert!(g.step(true, 10.0), "getting in counts at once");
        // One and two ticks without the flag (a late or reordered packet): still riding.
        assert!(g.step(false, 43.0));
        assert!(g.step(false, 76.0));
        assert!((g.held_ms(76.0) - 33.0).abs() < 1e-9);
        assert!(g.step(true, 109.0));
        assert_eq!(g.held_ms(109.0), 0.0, "back in: the hold is over");
        // A real exit: out once it held EXIT_DEBOUNCE_MS.
        assert!(g.step(false, 200.0));
        assert!(g.step(false, 200.0 + EXIT_DEBOUNCE_MS - 1.0));
        assert!(!g.step(false, 200.0 + EXIT_DEBOUNCE_MS));
        assert!(!g.step(false, 1000.0));
        assert!(g.step(true, 1100.0));
        g.reset();
        assert!(!g.step(false, 1101.0));
    }

    #[test]
    fn boarding_a_remote_vehicle_never_collides_with_it() {
        assert_eq!(boarding(VehicleKind::Ground, true, Some(5.0), false), Boarding::Near);
        assert_eq!(boarding(VehicleKind::Ground, true, Some(7.0), false), Boarding::Apart);
        assert_eq!(boarding(VehicleKind::Boat, true, Some(12.0), false), Boarding::Near, "wider on water");
        assert_eq!(boarding(VehicleKind::Air, true, Some(13.9), false), Boarding::Near, "and under rotors");
        assert_eq!(boarding(VehicleKind::Ground, false, Some(1.0), false), Boarding::Apart, "riding something else");
        assert_eq!(boarding(VehicleKind::Ground, true, None, false), Boarding::Apart, "where it is unknown");
        // Getting into it, from any distance the title allows: entering wins.
        assert_eq!(boarding(VehicleKind::Bike, true, Some(9.0), true), Boarding::Entering);
        assert_eq!(boarding(VehicleKind::Ground, false, None, true), Boarding::Entering);
        // The vehicle is never removed while they stand by it: when the grace ends it is handed over.
        let mut l = LeaveTimer::default();
        assert_eq!(l.step(true, false, false, 0.0), Leave::Wait);
        assert_eq!(l.step(true, false, true, CAR_LEAVE_GRACE_MS - 1.0), Leave::Wait);
        assert_eq!(l.step(true, false, true, CAR_LEAVE_GRACE_MS), Leave::Detach, "beside it when the grace ends: theirs");
        // Nobody near when the grace ends: removed.
        let mut l = LeaveTimer::default();
        assert_eq!(l.step(true, false, true, 0.0), Leave::Wait);
        assert_eq!(l.step(true, false, false, CAR_LEAVE_GRACE_MS), Leave::Destroy);
        const { assert!(CAR_LEAVE_GRACE_MS >= 4000.0) };
    }

    #[test]
    fn an_adopted_world_vehicle_is_never_destroyed_only_let_go() {
        // Adopted (a parked car of the world the remote driver got into), then: dropped,
        // released, its model swapped, the grace over: always let go, never destroyed.
        for how in 0..4 {
            let mut w = world();
            let r = w.add(7, [0.0; 3]);
            let id = w.script_id(r).unwrap();
            let mut car = Car::None;
            car.adopt(&mut w, 7, r, id);
            assert!(car.adopted());
            match how {
                0 => car.drop_in(&mut w),
                1 => car.release(&mut w, false),
                2 => {
                    // Another model: the old one goes the way of drop_in.
                    car.step(&mut w, 8, [0.0; 3], 0.0, 0.0);
                }
                _ => {
                    let mut l = LeaveTimer::default();
                    l.step(true, false, false, 0.0);
                    assert_eq!(l.step(true, false, false, CAR_LEAVE_GRACE_MS), Leave::Destroy);
                    car.drop_in(&mut w);
                }
            }
            assert!(w.destroyed.is_empty(), "case {how}: never destroyed");
            assert_eq!(w.let_go, vec![id], "case {how}: let go to the world");
            assert!(w.exists(id), "case {how}: still in the world");
        }
        // One this side made is still removed when nobody is near.
        let mut w = world();
        let mut car = Car::None;
        let mut t = 0.0;
        while car.here().is_none() {
            car.step(&mut w, 7, [0.0; 3], 0.0, t);
            t += 10.0;
        }
        assert!(!car.adopted());
        let Car::Here { entity, .. } = car else { unreachable!() };
        car.release(&mut w, false);
        assert_eq!(w.destroyed, vec![entity]);
    }

    #[test]
    fn a_vehicle_the_local_player_is_in_getting_into_or_beside_is_never_destroyed() {
        let v = Some([5, 0]);
        let other = Some([6, 0]);
        let here = Some([0.0; 3]);
        assert!(should_preserve_vehicle(v, v, None, None, None), "sits in it");
        assert!(should_preserve_vehicle(v, None, v, None, None), "getting into it");
        assert!(should_preserve_vehicle(v, None, None, here, Some([5.9, 0.0, 0.0])), "beside it");
        assert!(!should_preserve_vehicle(v, other, other, here, Some([6.1, 0.0, 0.0])), "another vehicle, 6.1 m away");
        assert!(!should_preserve_vehicle(None, v, v, here, here), "no vehicle");
        assert!(!should_preserve_vehicle(v, None, None, None, Some([0.0; 3])), "the local player's place unknown");
        // Preserved: let go, never destroyed (a spawned one included).
        let mut w = world();
        let mut car = Car::None;
        let mut t = 0.0;
        while car.here().is_none() {
            car.step(&mut w, 7, [0.0; 3], 0.0, t);
            t += 10.0;
        }
        let id = car.here().unwrap();
        car.release(&mut w, should_preserve_vehicle(Some(id), None, Some(id), None, None));
        assert!(w.destroyed.is_empty());
        assert_eq!(w.let_go, vec![id]);
        assert_eq!(car, Car::None);
        // Grounding: only this side's own vehicles, never under or into the local player.
        let id = [5, 0];
        assert!(may_ground(VehicleKind::Ground, false, id, None, None));
        assert!(!may_ground(VehicleKind::Ground, true, id, None, None), "adopted from the world");
        assert!(!may_ground(VehicleKind::Ground, false, id, Some(id), None), "the local player sits in it");
        assert!(!may_ground(VehicleKind::Bike, false, id, None, Some(id)), "the local player gets into it");
        assert!(!may_ground(VehicleKind::Boat, false, id, None, None), "a boat");
    }

    #[test]
    fn ground_vehicles_park_on_the_handbrake_and_climb_out_of_the_road() {
        let t = Tune::DEFAULT;
        for kind in [VehicleKind::Ground, VehicleKind::Bike] {
            // Parked: still, handbrake on, its own vertical speed kept.
            let s = steer_typed(kind, [0.3, 0.2, 10.1], [0.1, 0.0, 0.0], [0.0, 0.0, 10.0], [0.2, 0.1, -0.05], true, None, &t);
            assert_eq!(s, Steer { velocity: [0.0, 0.0, -0.05], handbrake: true, lift_to: None }, "{kind:?}");
            // Moving: exactly the ground steering, handbrake off.
            let s = steer_typed(kind, [10.0, 0.0, 0.0], [5.0, 0.0, 0.0], [9.0, 0.5, 0.0], [0.0; 3], false, None, &t);
            assert_eq!(s.velocity, steer([10.0, 0.0, 0.0], [5.0, 0.0, 0.0], [9.0, 0.5, 0.0], [0.0; 3], false, &t));
            assert!(!s.handbrake);
            // Standing but a metre off: pulled there, not parked.
            assert!(!steer_typed(kind, [1.0, 0.0, 10.0], [0.0; 3], [0.0, 0.0, 10.0], [0.0; 3], true, None, &t).handbrake);
            // Sunk 0.6 m into the road: lifted back onto it.
            let s = steer_typed(kind, [0.0, 0.0, 10.0], [5.0, 0.0, 0.0], [0.0, 0.0, 9.4], [0.0; 3], true, Some(10.0), &t);
            assert_eq!(s.lift_to, Some(10.0 + FLOOR_SINK_M));
            // A road 4 m above (an overpass) is never taken for the one under it.
            assert_eq!(steer_typed(kind, [0.0, 0.0, 10.0], [5.0, 0.0, 0.0], [0.0, 0.0, 10.0], [0.0; 3], true, Some(14.0), &t).lift_to, None);
            // On the road as it should be: nothing lifted.
            assert_eq!(steer_typed(kind, [0.0, 0.0, 10.0], [5.0, 0.0, 0.0], [0.0, 0.0, 10.5], [0.0; 3], true, Some(10.0), &t).lift_to, None);
        }
        // A non-finite own vertical speed is never passed on, even parked.
        let s = steer_typed(VehicleKind::Ground, [0.0; 3], [0.0; 3], [0.0; 3], [0.0, 0.0, f32::NAN], true, None, &t);
        assert_eq!(s.velocity, [0.0; 3]);
    }

    #[test]
    fn boats_float_and_aircraft_follow_all_three_axes() {
        let t = Tune::DEFAULT;
        // A boat 1 m below the remote one (a wave): pulled up softly, never to the seabed, never parked.
        let s = steer_typed(VehicleKind::Boat, [0.0, 0.0, 1.0], [0.0; 3], [0.0, 0.0, 0.0], [0.0; 3], true, Some(-20.0), &t);
        assert!((s.velocity[2] - t.car_pull * BOAT_PULL_Z).abs() < 1e-6, "{s:?}");
        assert_eq!((s.handbrake, s.lift_to), (false, None));
        // On the map it is driven like a car (their speed plus a capped pull).
        let s = steer_typed(VehicleKind::Boat, [30.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0; 3], [0.0; 3], false, None, &t);
        assert!((s.velocity[0].hypot(s.velocity[1]) - (10.0 + CAR_CATCH_UP_MS)).abs() < 1e-4, "{s:?}");
        // An aircraft climbing at 8 m/s, 2 m low: all of it followed, never left to gravity.
        let s = steer_typed(VehicleKind::Air, [0.0, 0.0, 102.0], [0.0, 0.0, 8.0], [0.0, 0.0, 100.0], [0.0, 0.0, -3.0], false, Some(0.0), &t);
        assert!((s.velocity[2] - (8.0 + 2.0 * t.car_pull * AIR_PULL_Z)).abs() < 1e-5, "{s:?}");
        // Even when the title says it touches the ground (a landing skid), its height is steered.
        let s = steer_typed(VehicleKind::Air, [0.0, 0.0, 10.5], [0.0; 3], [0.0, 0.0, 10.0], [0.0, 0.0, -1.0], true, None, &t);
        assert!(s.velocity[2] > 0.0, "{s:?}");
        // Bounds: a dive is followed up to AIR_VZ_MAX, a boat's bob only up to CAR_VZ_MAX.
        assert_eq!(steer_typed(VehicleKind::Air, [0.0, 0.0, -500.0], [0.0, 0.0, -60.0], [0.0; 3], [0.0; 3], false, None, &t).velocity[2], -AIR_VZ_MAX);
        assert_eq!(steer_typed(VehicleKind::Boat, [0.0, 0.0, 50.0], [0.0; 3], [0.0; 3], [0.0; 3], false, None, &t).velocity[2], CAR_VZ_MAX);
        // A parked aircraft or boat is never put on a handbrake.
        assert!(!steer_typed(VehicleKind::Air, [0.0; 3], [0.0; 3], [0.0; 3], [0.0; 3], true, None, &t).handbrake);
    }

    #[test]
    fn warps_never_embed_a_vehicle_in_the_ground_nor_drag_a_boat_down() {
        let want = [10.0, 20.0, 30.0];
        // On wheels: never below the ground's clearance; a lower ground leaves the height alone.
        for k in [VehicleKind::Ground, VehicleKind::Bike] {
            assert_eq!(safe_warp_pos(k, want, Some(30.2)), [10.0, 20.0, 30.2 + WARP_GROUND_CLEAR_M]);
            assert_eq!(safe_warp_pos(k, want, Some(29.0)), want);
            // A probe that found a roof 10 m up, or nothing: not believed.
            assert_eq!(safe_warp_pos(k, want, Some(40.0)), want);
            assert_eq!(safe_warp_pos(k, want, None), want);
            assert_eq!(safe_warp_pos(k, want, Some(f32::NAN)), want);
        }
        // A boat: where it floats, whatever the seabed or a pier says.
        assert_eq!(safe_warp_pos(VehicleKind::Boat, [0.0, 0.0, 0.2], Some(1.0)), [0.0, 0.0, 0.2]);
        // An aircraft: at least a metre up.
        assert_eq!(safe_warp_pos(VehicleKind::Air, [0.0, 0.0, 5.2], Some(5.0)), [0.0, 0.0, 6.0]);
        assert_eq!(safe_warp_pos(VehicleKind::Air, [0.0, 0.0, 150.0], Some(5.0)), [0.0, 0.0, 150.0]);
    }

    #[test]
    fn each_kind_eases_its_rotation_by_its_own_rules() {
        let want = [0.4, -0.4, 1.0];
        let eased = |k| blend_rotation_typed(k, [0.0; 3], want);
        let close = |a: Vec3, b: Vec3| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-6);
        assert!(close(eased(VehicleKind::Ground), [0.4 * GROUND_TILT_EASE, -0.4 * GROUND_TILT_EASE, CAR_EASE]));
        assert!(close(eased(VehicleKind::Bike), [0.4 * BIKE_TILT_EASE, -0.4 * BIKE_TILT_EASE, CAR_EASE]));
        assert!(close(eased(VehicleKind::Boat), [0.4 * BOAT_EASE, -0.4 * BOAT_EASE, BOAT_EASE]));
        assert!(close(eased(VehicleKind::Air), [0.4 * AIR_EASE, -0.4 * AIR_EASE, AIR_EASE]));
        // Every kind converges, the short way across the seam, and an unknown rotation takes theirs.
        for k in KINDS {
            let mut cur = [0.2, -0.1, -3.0];
            for _ in 0..200 {
                cur = blend_rotation_typed(k, cur, [0.0, 0.0, 3.0]);
            }
            assert!(cur[0].abs() < 1e-3 && cur[1].abs() < 1e-3 && (cur[2] - 3.0).abs() < 1e-3, "{k:?} {cur:?}");
            assert_eq!(blend_rotation_typed(k, [f32::NAN; 3], want), want);
        }
    }

    #[test]
    fn a_traffic_copy_the_local_player_boards_is_handed_over_never_destroyed() {
        use crate::traffic::TrafficPlanner;
        use coop_ipc::{MAX_TRAFFIC, TrafficSnapshot};
        let mut w = world();
        let mut planner = TrafficPlanner::default();
        let listed = [TrafficSnapshot { id: 4, model: 7, ..TrafficSnapshot::default() }];
        assert_eq!(planner.plan(&[], false, &listed, &[], MAX_TRAFFIC, 0.0).spawn, Some(0));
        let mut copy = Car::None;
        let mut t = 0.0;
        while copy.here().is_none() {
            copy.step(&mut w, 7, [0.0; 3], 0.0, t);
            t += 10.0;
        }
        let vid = copy.here().unwrap();
        // The host stops listing it (it drove off there) just as the local player gets in here.
        let removal = planner.plan(&[(4, 7)], false, &[], &[], MAX_TRAFFIC, 1000.0);
        assert_eq!(removal.remove, vec![4]);
        let preserve = should_preserve_vehicle(Some(vid), None, Some(vid), Some([0.0; 3]), Some([2.0, 0.0, 0.0]));
        assert!(preserve);
        planner.release(4);
        copy.release(&mut w, preserve);
        assert!(w.destroyed.is_empty(), "never destroyed under the player");
        assert_eq!(w.let_go, vec![vid], "left to the world: theirs");
        // Listed again: never made a second time while it is the player's.
        assert_eq!(planner.plan(&[], false, &listed, &[], MAX_TRAFFIC, 2000.0).spawn, None);
        // A copy nobody is near is still removed.
        let mut far_copy = Car::None;
        let mut t = 3000.0;
        while far_copy.here().is_none() {
            far_copy.step(&mut w, 8, [500.0, 0.0, 0.0], 0.0, t);
            t += 10.0;
        }
        let far_vid = far_copy.here();
        far_copy.release(&mut w, should_preserve_vehicle(far_vid, None, None, Some([0.0; 3]), Some([500.0, 0.0, 0.0])));
        assert_eq!(w.destroyed.len(), 1);
    }

    #[test]
    fn collision_gate_freezes_until_loaded_and_recovers_from_runtime_unloads() {
        let mut gate = CollisionGate::default();
        let vid = [42, 1];
        // Fresh vehicle without collision: set load flag, request collision, freeze.
        let s1 = gate.step(vid, false, true, 100.0);
        assert_eq!(
            s1,
            CollisionStep { set_load_flag: true, request_collision: true, set_frozen: Some(true), ground_now: false, mode: CollisionMode::SpawnHold }
        );
        assert!(!gate.is_ready() && gate.is_frozen());
        // Still waiting: keeps requesting collision, does not re-emit set_frozen or load_flag.
        let s2 = gate.step(vid, false, true, 500.0);
        assert_eq!(
            s2,
            CollisionStep { set_load_flag: false, request_collision: true, set_frozen: None, ground_now: false, mode: CollisionMode::SpawnHold }
        );
        // Collision loads: unfreezes, triggers one-time ground settle, enters Drive.
        let s3 = gate.step(vid, true, true, 650.0);
        assert_eq!(
            s3,
            CollisionStep { set_load_flag: false, request_collision: false, set_frozen: Some(false), ground_now: true, mode: CollisionMode::Drive }
        );
        assert!(gate.is_ready() && !gate.is_frozen());
        // Normal driving tick: no extra calls.
        let s4 = gate.step(vid, true, true, 700.0);
        assert_eq!(
            s4,
            CollisionStep { set_load_flag: false, request_collision: false, set_frozen: None, ground_now: false, mode: CollisionMode::Drive }
        );
        // Runtime collision loss (e.g. remote vehicle 100 m away in an unloaded tile): freeze & glide!
        let s5 = gate.step(vid, false, true, 1000.0);
        assert_eq!(
            s5,
            CollisionStep { set_load_flag: false, request_collision: true, set_frozen: Some(true), ground_now: false, mode: CollisionMode::RuntimeHold }
        );
        assert!(gate.is_frozen());
        // Collision reloads: unfreezes back into Drive (does not re-ground).
        let s6 = gate.step(vid, true, true, 1200.0);
        assert_eq!(
            s6,
            CollisionStep { set_load_flag: false, request_collision: false, set_frozen: Some(false), ground_now: false, mode: CollisionMode::Drive }
        );
        assert!(!gate.is_frozen());
    }

    #[test]
    fn collision_gate_times_out_after_three_seconds_and_never_freezes_under_local_player() {
        let mut gate = CollisionGate::default();
        let vid = [7, 2];
        assert_eq!(gate.step(vid, false, true, 0.0).mode, CollisionMode::SpawnHold);
        assert_eq!(gate.step(vid, false, true, COLLISION_TIMEOUT_MS - 1.0).mode, CollisionMode::SpawnHold);
        // Safety timeout clears spawn wait, unfreezes, and triggers ground settle.
        let timed = gate.step(vid, false, true, COLLISION_TIMEOUT_MS);
        assert_eq!(timed.mode, CollisionMode::Drive);
        assert_eq!(timed.set_frozen, Some(false));
        assert!(timed.ground_now);
        assert!(gate.is_ready());
        // Never freezes while local player is inside/entering (`allow_freeze == false`).
        let mut g2 = CollisionGate::default();
        let s = g2.step(vid, false, true, 0.0);
        assert!(s.set_frozen == Some(true) && g2.is_frozen());
        let local_in = g2.step(vid, false, false, 100.0);
        assert_eq!(local_in.set_frozen, Some(false));
        assert_eq!(local_in.mode, CollisionMode::Drive);
        assert!(!g2.is_frozen());
        // New entity resets the gate cleanly.
        let fresh = g2.step([8, 2], true, true, 200.0);
        assert!(fresh.set_load_flag && fresh.ground_now && fresh.mode == CollisionMode::Drive);
        assert_eq!(g2.entity(), Some([8, 2]));
        g2.reset();
        assert_eq!(g2.entity(), None);
    }

    #[test]
    fn yaw_only_and_glide_and_downward_vz_clamp_protect_ground_vehicles() {
        assert!(use_yaw_only(VehicleKind::Ground, true));
        assert!(use_yaw_only(VehicleKind::Bike, true));
        assert!(!use_yaw_only(VehicleKind::Ground, false), "airborne car blends full 3-axis rotation");
        assert!(!use_yaw_only(VehicleKind::Boat, true), "boat always keeps 3-axis roll/pitch");
        assert!(!use_yaw_only(VehicleKind::Air, true), "aircraft always keeps 3-axis pitch/roll");
        assert!((ease_yaw(0.0, 1.0) - CAR_EASE).abs() < 1e-6);
        assert_eq!(ease_yaw(f32::NAN, 1.5), 1.5);
        // Glide interpolates smoothly when close and snaps when far or non-finite.
        let mid = glide_pos([0.0, 0.0, 10.0], [10.0, 0.0, 10.0]);
        assert!((mid[0] - 10.0 * GLIDE_INTERP_ALPHA).abs() < 1e-5 && (mid[2] - 10.0).abs() < 1e-5);
        assert_eq!(glide_pos([0.0; 3], [50.0, 0.0, 0.0]), [50.0, 0.0, 0.0]);
        assert_eq!(glide_pos([f32::NAN, 0.0, 0.0], [1.0, 2.0, 3.0]), [1.0, 2.0, 3.0]);
        // Downward vz clamp on wheels when target is at or above road level.
        let t = Tune::DEFAULT;
        let v = steer([0.0, 0.0, 10.0], [5.0, 0.0, 0.0], [0.0, 0.0, 10.0], [5.0, 0.0, -9.0], true, &t);
        assert_eq!(v[2], GROUND_VZ_MIN, "transient downward physics spike clamped on wheels");
        // Parked threshold is 0.35 m/s.
        const { assert!(PARKED_SPEED_MS == 0.35) };
        assert!(steer_typed(VehicleKind::Ground, [0.1, 0.0, 10.0], [0.34, 0.0, 0.0], [0.0, 0.0, 10.0], [0.0; 3], true, None, &t).handbrake);
        assert!(!steer_typed(VehicleKind::Ground, [0.1, 0.0, 10.0], [0.36, 0.0, 0.0], [0.0, 0.0, 10.0], [0.0; 3], true, None, &t).handbrake);
    }
}
