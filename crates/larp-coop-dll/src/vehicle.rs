//! Phase 2 shared vehicles, as pure logic (the title is reached through
//! [`CarWorld`] and driven by `win/game.rs`).
//!
//! Every shared vehicle has one network owner (`coop-server` decides):
//!
//! - **Owner** (`owner_id == local_player_id`): the engine simulates it for
//!   real; its state is published at 30 Hz. Nothing here touches it.
//! - **Proxy** (anyone else's): an empty vehicle of that model right there is
//!   adopted first ([`adoptable`]), else one is asked for ([`Car`]); a new one
//!   waits frozen behind the [`CollisionGate`] until the ground under it is
//!   loaded (3 s at most), then is put on its wheels once (wheeled kinds
//!   only). It is then steered towards the owner's interpolated state:
//!   - by velocity ([`steer`]): the owner's velocity plus a capped pull;
//!     on the ground its vertical speed is its own (never pushed into the
//!     road; a downward floor stops a spike jamming the wheels through it),
//!     and it stands on its handbrake when the owner's stands;
//!   - pitch and roll are left to the suspension on its wheels; only the
//!     heading is eased ([`rotation_plan`]), unless it is airborne, a boat
//!     or an aircraft, or off by more than [`TILT_SNAP_RAD`] (a jump, a
//!     rollover), when the whole rotation is set;
//!   - moving proxies keep full solid hull/body collisions for nearby players
//!     walking up to cars or standing on boat decks/roofs; single-frame
//!     `SET_ENTITY_NO_COLLISION_ENTITY(..., true)` is used ONLY while the local
//!     player is actively executing the door-entry animation into a non-boat
//!     vehicle from ground level ([`boarding`]);
//!   - if the ground under it unloads (far from the camera) it is frozen and
//!     glided by coordinates ([`glide_pos`]), never left to fall through;
//!   - never frozen, warped far, or taken away while the local player sits
//!     in it or gets into it.
//! - **Handoff**: the local player in the driver seat of a proxy asks for
//!   control ([`ControlAsk`]); when ownership arrives the same vehicle simply
//!   stops being steered (unfrozen) and is published: never recreated.
//!
//! Adapted from earlier GPL-3.0-or-later co-op implementations (the capped
//! glide, ground handling and collision gate of their vehicle steering) and
//! `sixm` (GPL-3.0-or-later): the stop for someone ahead and the
//! suspension-friendly rotation rule.

use coop_proto::{VehicleKind, vflag};

use crate::native::Entity;
use crate::walk::{Vec3, far};

/// How long a model may take to load, and a vehicle to appear (ms).
pub const MODEL_WAIT_MS: f64 = 15_000.0;
pub const CAR_WAIT_MS: f64 = 8_000.0;
/// How long after a failure the next try is (ms).
pub const RETRY_MS: f64 = 5_000.0;
/// A proxy is realized only this near the local player (m): the title does
/// not stream a vehicle in much farther.
pub const SPAWN_RANGE_M: f32 = 110.0;
/// A proxy farther than this from the local player is taken away again (m).
pub const DESPAWN_RANGE_M: f32 = 170.0;
/// Wider streaming bubble for fixed-wing aircraft and helicopters so takeoffs,
/// airfield circuits, and landings stay visible without popping out at 170 m (m).
pub const SPAWN_RANGE_AIR_M: f32 = 450.0;
pub const DESPAWN_RANGE_AIR_M: f32 = 600.0;

/// Streaming spawn distance (m) for a shared vehicle of `kind`.
pub fn spawn_range(kind: VehicleKind) -> f32 {
    if kind == VehicleKind::Air { SPAWN_RANGE_AIR_M } else { SPAWN_RANGE_M }
}

/// Streaming despawn distance (m) for a shared vehicle of `kind`.
pub fn despawn_range(kind: VehicleKind) -> f32 {
    if kind == VehicleKind::Air { DESPAWN_RANGE_AIR_M } else { DESPAWN_RANGE_M }
}
/// The new vehicle is looked for this near where it was asked for (m).
pub const FIND_WITHIN_M: f32 = 25.0;
/// An empty vehicle of the model this near is adopted instead of a new one (m).
pub const ADOPT_WITHIN_M: f32 = 12.0;
pub const ADOPT_WITHIN_WIDE_M: f32 = 24.0;
/// Static collision wait before a new proxy is unfrozen anyway (ms).
pub const COLLISION_TIMEOUT_MS: f64 = 3_000.0;
/// Glide share per tick while frozen for collision, and the gap snapped instead (m).
pub const GLIDE_INTERP_ALPHA: f32 = 0.35;
pub const GLIDE_SNAP_M: f32 = 15.0;
/// Default tick step (seconds, 60 Hz) used by fixed-tick callers.
pub const DEFAULT_DT_S: f32 = 1.0 / 60.0;
/// Base pull towards the owner's position (m/s per metre off) inside normal tracking (`0..4 m`).
pub const CAR_PULL: f32 = 2.0;
/// Upper positional velocity gain (1/s, ~0.35 s convergence) in the progressive elastic catch-up band.
pub const CAR_ELASTIC_PULL_MAX: f32 = 3.25;
/// Outer edge of normal tracking (m); beyond this (`4..55 m`) progressive elastic catch-up ramps in.
pub const ELASTIC_TRACK_M: f32 = 4.0;
/// Distance span (m) over which elastic catch-up ramps smoothly to its full gain and speed ceiling.
pub const ELASTIC_SPAN_M: f32 = 14.0;
/// Horizontal error below this (m) applies zero position pull so micro-jitter never oscillates.
pub const CAR_POS_DEADBAND_M: f32 = 0.25;
/// Planar error window (m) where grounded moving wheeled proxies roll organically on native physics.
pub const WHEELED_ORGANIC_ERR_M: f32 = 0.28;
/// Planar error threshold (m) where full horizontal spring and damping authority is reached (`0.28..2.60 m` ramp).
pub const WHEELED_AUTHORITY_ERR_M: f32 = 2.60;
/// Gentle continuous-time horizontal velocity blend rate (1/s) inside [`WHEELED_ORGANIC_ERR_M`].
pub const WHEELED_ORGANIC_VEL_RATE: f32 = 8.5;
/// Exponential smoothing share for horizontal velocity transitions at 60 Hz (`0..=1`).
pub const VEL_DAMP_ALPHA: f32 = 0.38;
/// Continuous-time rate (1/s) corresponding to [`VEL_DAMP_ALPHA`] at 60 Hz (`1 - exp(-k/60) ≈ 0.38`).
pub const VEL_DAMP_RATE: f32 = 28.7;
/// Base catch-up delta speed ceiling inside normal tracking (`0..4 m`, m/s): no slingshot.
pub const CAR_CATCH_UP_MS: f32 = 16.0;
/// Progressive elastic catch-up delta speed ceiling across `4..55 m` (m/s).
pub const CAR_ELASTIC_CATCH_UP_MS: f32 = 28.0;
/// Vertical height window (m) where live grounded suspension velocity is preserved 100% untouched.
pub const SUSPENSION_FREE_DZ_M: f32 = 0.45;
/// Vertical height window (m) over which gentle vertical correction blends in (`0.45..1.50 m`).
pub const SUSPENSION_BLEND_DZ_M: f32 = 1.50;
/// Vertical target speed ceiling (m/s) for pure grounded suspension Z preservation.
pub const SUSPENSION_FREE_VZ_MS: f32 = 1.8;
/// Vertical height window (m) where boat hull wave buoyancy (`cur_vel[2]`) bobs freely untouched.
pub const BOAT_WAVE_FREE_DZ_M: f32 = 0.85;
/// Vertical height window (m) over which gentle boat vertical pull blends in (`0.85..2.20 m`).
pub const BOAT_WAVE_BLEND_DZ_M: f32 = 2.20;
/// Vertical target speed ceiling (m/s) for pure boat wave buoyancy Z preservation.
pub const BOAT_WAVE_FREE_VZ_MS: f32 = 2.2;
pub const BOAT_WAVE_VZ_MIN: f32 = -4.5;
pub const BOAT_WAVE_VZ_MAX: f32 = 6.0;
/// Maximum distance (m) and planar speed (m/s) for adopting an ambient NPC-driven street
/// vehicle (parked or moving city traffic up to ~54 km/h) for ground vehicles and bikes.
pub const ADOPT_NPC_WITHIN_M: f32 = 8.0;
pub const ADOPT_NPC_MAX_SPEED_MS: f32 = 15.0;
/// Minimum normalized engine health (`0.0..=1.0` in build `1.0.2.1`) required to adopt an
/// existing world/mirror vehicle as a live shared proxy (blocks adopting burning/wrecked cars).
pub const ADOPT_MIN_ENGINE_HP: f32 = 0.15;
/// Tie-break distance margin (m) favoring a still-listed world mirror over a street scan match
/// when both are at nearly the same location; a clearly closer promoted street vehicle wins.
pub const ADOPT_MIRROR_TIE_MARGIN_M: f32 = 1.0;
/// Maximum duration (ms) to ignore stale same-tick `VehicleSlot` echoes after a locally owned
/// vehicle disappears and queues `VehicleDespawn` (cleared immediately once the slot disappears).
pub const RECENT_DESPAWN_GUARD_MS: f64 = 5_000.0;
/// Maximum distance (m) within which an unbound vehicle the local player enters or sits in binds in place.
pub const LOCAL_BIND_WITHIN_M: f32 = 8.0;
/// Heuristic height tolerance (m) treating a level wheeled proxy as grounded over curbs/bumps.
pub const GROUNDED_DZ_MAX_M: f32 = 0.85;
/// Heuristic pitch/roll ceiling (radians, 16 degrees) for grounded wheel contact over bumps.
pub const GROUNDED_TILT_MAX_RAD: f32 = 16.0 * std::f32::consts::PI / 180.0;
/// On the ground and within this of the owner's height (m) vertical correction stays bounded.
pub const CAR_GROUND_DZ_M: f32 = 4.5;
/// Downward vertical speed floor on wheels (m/s), when the owner is not clearly lower.
pub const GROUND_VZ_MIN: f32 = -2.0;
pub const GROUND_VZ_DZ_FLOOR: f32 = -0.5;
/// Vertical pull share and bound off the ground, and for boats and aircraft.
pub const CAR_PULL_Z: f32 = 0.5;
pub const CAR_VZ_MAX: f32 = 12.0;
pub const BOAT_PULL_Z: f32 = 0.5;
pub const AIR_PULL_Z: f32 = 1.0;
pub const AIR_VZ_MAX: f32 = 25.0;
/// Below this owner speed (m/s) and within [`PARKED_GAP_M`], a wheeled proxy stands on its handbrake.
pub const PARKED_SPEED_MS: f32 = 0.35;
pub const PARKED_GAP_M: f32 = 0.32;
/// Tighter vertical wave-free tolerance (m) for stopped/empty floating boats so owner and
/// guest empty hulls stay aligned instead of drifting 0.85 m apart on desynced waves.
pub const PARKED_BOAT_FREE_DZ_M: f32 = 0.25;
/// Minimum horizontal error (m) above which a stalled stopped/empty proxy gently glides its
/// visual + physics transform back into exact collider alignment with the owner.
pub const STATIONARY_ALIGN_MIN_GAP_M: f32 = 0.12;
/// Maximum distance (m) handled by smooth stationary collider alignment (larger gaps use
/// velocity steering / warp hysteresis).
pub const STATIONARY_ALIGN_MAX_GAP_M: f32 = 3.5;
/// Maximum proxy speed (m/s) considered stalled/stopped for stationary alignment.
pub const STATIONARY_PROXY_MAX_SPEED_MS: f32 = 0.22;
/// Orientation mismatch threshold (radians, 2.5 degrees) triggering smooth stationary or
/// sleeping-boat collider alignment (`SetEntityRotation(..., bUpdatePhysics = true)`).
pub const STATIONARY_ALIGN_ANG_RAD: f32 = 2.5 * std::f32::consts::PI / 180.0;
/// A motorcycle in a wheelie or stoppie (one wheel up) still holds the road with the
/// other: owner pitch up to ~75 degrees, roll (cornering lean) up to ~58 degrees,
/// within this height (m) and below this vertical speed (m/s).
pub const BIKE_WHEELIE_PITCH_MAX_RAD: f32 = 75.0 * std::f32::consts::PI / 180.0;
pub const BIKE_LEAN_ROLL_MAX_RAD: f32 = 58.0 * std::f32::consts::PI / 180.0;
pub const BIKE_GROUNDED_DZ_MAX_M: f32 = 1.35;
pub const BIKE_GROUNDED_VZ_MAX: f32 = 4.0;
/// A motorcycle's whole rotation eases at this rate (1/s), frame-rate independent.
pub const BIKE_ROT_RATE: f32 = 20.0;
/// Each of a motorcycle's three axes within this (1.5 degrees): its rotation is left alone.
pub const BIKE_ROT_DEADBAND_RAD: f32 = 1.5 * std::f32::consts::PI / 180.0;
/// Pitch or roll off by more than this (22 degrees): airborne or rollover snaps full 3D rotation.
pub const TILT_SNAP_RAD: f32 = 22.0 * std::f32::consts::PI / 180.0;
/// The heading is eased this share of the way each 60 Hz tick, when off by more than [`YAW_DEADBAND_RAD`].
pub const YAW_EASE: f32 = 0.22;
/// Rolling grounded heading deadband (6.5 degrees) letting front wheels & tires turn the chassis
/// naturally with real body roll instead of 60 Hz heading resets fighting the suspension.
pub const YAW_DEADBAND_RAD: f32 = 6.5 * std::f32::consts::PI / 180.0;
/// Tighter heading deadband (1.2 degrees) while actively drifting so slip angle stays visibly held.
pub const DRIFT_YAW_DEADBAND_RAD: f32 = 1.2 * std::f32::consts::PI / 180.0;
/// Exponential yaw blend rates (1/s) for normal tracking and active powerslides/drifts.
pub const YAW_BLEND_RATE_BASE: f32 = 3.8;
pub const YAW_BLEND_RATE_FAST: f32 = 11.0;
pub const YAW_BLEND_RATE_DRIFT: f32 = 13.5;
/// Minimum signed forward speed (m/s) that wakes the wheel/drivetrain motion component on launch.
pub const WHEEL_WAKE_MIN_SPEED_MS: f32 = 1.2;
/// Below this live forward speed (m/s), grounded wheels receive a one-shot launch wake pulse.
pub const WHEEL_WAKE_LAUNCH_SPEED_MS: f32 = 0.45;
/// Bike pitch/roll thresholds (radians) separating normal suspension-free riding from
/// explicit stunts (wheelies, stoppies, deep cornering leans > 16 deg).
pub const BIKE_STUNT_PITCH_RAD: f32 = 14.0 * std::f32::consts::PI / 180.0;
pub const BIKE_STUNT_ROLL_RAD: f32 = 16.0 * std::f32::consts::PI / 180.0;
/// Fast low-pass smoothing rate (1/s) for front-wheel `SET_VEHICLE_STEER_BIAS`.
pub const STEER_SMOOTH_RATE: f32 = 18.0;
/// Minimum horizontal speed (m/s) to evaluate tire slip angle.
pub const SLIP_MIN_SPEED_MS: f32 = 2.0;
/// Minimum horizontal speed (m/s) and slip angle bounds (radians) defining an active forward drift.
pub const DRIFT_MIN_SPEED_MS: f32 = 4.5;
pub const DRIFT_SLIP_MIN_RAD: f32 = 8.0 * std::f32::consts::PI / 180.0;
pub const DRIFT_SLIP_FULL_RAD: f32 = 22.0 * std::f32::consts::PI / 180.0;
pub const DRIFT_SLIP_MAX_RAD: f32 = 125.0 * std::f32::consts::PI / 180.0;
/// Boats and aircraft ease their whole rotation by these shares.
pub const BOAT_EASE: f32 = 0.20;
pub const AIR_EASE: f32 = 0.30;
/// Stationary/slow warp threshold (m), high-speed warp ceiling (m), and passenger ceiling (m).
pub const CAR_WARP_M: f32 = 24.0;
pub const CAR_WARP_HIGH_SPEED_M: f32 = 55.0;
pub const CAR_WARP_FULL_SPEED_MS: f32 = 25.0;
pub const PASSENGER_WARP_M: f32 = 60.0;
/// Continuous divergence duration (ms, `>= 380 ms`) required before executing a hard warp.
pub const WARP_HYSTERESIS_MS: f64 = 400.0;
/// Instantaneous cross-map teleport threshold (m) bypassing hysteresis.
pub const WARP_INSTANT_M: f32 = 85.0;
/// Vertical gap (m) below which wheeled proxies compare horizontal XY distance
/// only for warp decisions, so road slopes/hills never cause false snap warps.
pub const WHEELED_WARP_DZ_M: f32 = 12.0;
/// Someone on foot within this of a proxy's lane stops it (m), within this height (m).
pub const LANE_HALF_M: f32 = 2.0;
pub const LANE_DZ_M: f32 = 3.0;
/// The lane starts past the bonnet (m) and reaches `speed * LOOKAHEAD_S`, clamped (m).
pub const BONNET_M: f32 = 3.5;
pub const LOOKAHEAD_S: f32 = 0.8;
pub const LOOKAHEAD_MIN_M: f32 = 2.0;
pub const LOOKAHEAD_MAX_M: f32 = 12.0;
/// Vertical offset above vehicle origin (m) considered standing on deck or roof:
/// collision with the vehicle is NEVER disabled above this height.
pub const DECK_HEIGHT_OFFSET_M: f32 = 0.35;
/// A vehicle the local player stands this near is never taken out of the world (m).
pub const PRESERVE_NEAR_M: f32 = 6.0;
/// Control is asked for again this often while the local player drives a proxy (ms).
pub const CONTROL_RETRY_MS: f64 = 500.0;
/// A registration is sent again after this long without an answer (ms).
pub const REGISTER_RETRY_MS: f64 = 3_000.0;
/// How often a stand-in's seat is checked (ms).
pub const SEAT_CHECK_MS: f64 = 200.0;
/// A stand-in farther than this from its vehicle is moved beside it before seating (m).
pub const SEAT_TELEPORT_M: f32 = 5.0;

/// Boats and aircraft lag farther behind a report at speed.
pub fn wide(kind: VehicleKind) -> bool {
    matches!(kind, VehicleKind::Boat | VehicleKind::Air)
}

/// Whether `SpawnHold` / `RuntimeHold` (frozen while ground collision streams)
/// must preserve full 3D pitch/roll/yaw instead of flattening to yaw-only heading.
/// Keeps distant aircraft banking/pitching smoothly past ground-collision range (~150 m)
/// and boats keeping wave tilt instead of snapping flat horizontally.
pub fn hold_rotation_3d(kind: VehicleKind) -> bool {
    wide(kind)
}

pub fn adopt_within(kind: VehicleKind) -> f32 {
    if wide(kind) { ADOPT_WITHIN_WIDE_M } else { ADOPT_WITHIN_M }
}

/// An ejected ambient driver is placed this far beside the driver door (m).
pub const NPC_EJECT_BESIDE_M: f32 = 2.2;

/// The spot `beside_m` out from the driver door (the left side) of a vehicle at `at`
/// with yaw `yaw` (radians; forward is `(-sin, cos)`), a little above its origin.
pub fn driver_door_point(at: Vec3, yaw: f32, beside_m: f32) -> Vec3 {
    [at[0] - beside_m * yaw.cos(), at[1] - beside_m * yaw.sin(), at[2] + 0.5]
}

/// How far from the owner's report an NPC-driven vehicle is still the same one (m):
/// [`ADOPT_NPC_WITHIN_M`] on the road, the wider [`ADOPT_WITHIN_M`] for boats and aircraft.
pub fn adopt_npc_within(kind: VehicleKind) -> f32 {
    if wide(kind) { ADOPT_WITHIN_M } else { ADOPT_NPC_WITHIN_M.min(adopt_within(kind)) }
}

/// Owner or proxy, from the registry's word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Owner,
    Proxy,
}

pub fn role(owner_id: u8, local_id: u8) -> Role {
    if owner_id != 0 && owner_id == local_id { Role::Owner } else { Role::Proxy }
}

/// What steering asks of a proxy this tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Steer {
    pub velocity: Vec3,
    /// Stand on the handbrake (the owner's stands).
    pub handbrake: bool,
}

/// Verified presence of ECS Component `0x0C` (Vehicle Control) on a live vehicle record.
///
/// Both `SET_VEHICLE_STEER_BIAS` (`+0x4a94900`) and `SET_VEHICLE_HANDBRAKE` (`+0x4a93540`)
/// dereference the result of `GetVehControlComp` (`+0x4ec2d10`) without a `NULL` check
/// (`title+0x4ec2f65`). Callers must fail closed whenever the component is [`Self::Absent`]
/// or [`Self::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VehicleControlComp {
    /// Verified non-null ECS Component `0x0C` pointer (`>= 0x1_0000`).
    Present,
    /// Verified ECS probe completed, but this vehicle lacks Component `0x0C`
    /// (non-vehicle archetype or component table slot `0xFFFF`).
    Absent,
    /// Record pointer invalid/unreadable or ECS lookup site unavailable.
    Unknown,
}

/// Result of attempting a direct ECS Component `0x0C` vehicle control write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VehicleControlWrite {
    /// `(steer, throttle, brake, handbrake)` written directly into Component `0x0C`.
    Applied,
    /// Vehicle confirmed to lack Component `0x0C` (fail closed: never call unchecked natives).
    NoControlComponent,
    /// Record or ECS sites unavailable/unverified (fail closed: never call unchecked natives).
    UnknownOrUnavailable,
}

/// Local capabilities probed directly from a live vehicle record (never trusting wire defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalVehicleCaps {
    /// Known engine vehicle motion class (`None` when unknown, trailer, rail, or unreadable).
    pub known_kind: Option<VehicleKind>,
    /// Verified presence of ECS Component `0x0C` on the live vehicle record.
    pub control_comp: VehicleControlComp,
}

impl LocalVehicleCaps {
    pub const fn from_probes(known_kind: Option<VehicleKind>, control_comp: VehicleControlComp) -> Self {
        Self { known_kind, control_comp }
    }

    /// True ONLY when ECS Component `0x0C` is confirmed present (fail closed on `Absent` & `Unknown`).
    pub const fn can_use_control_natives(self) -> bool {
        allow_vehicle_control_native(self.control_comp)
    }

    /// True ONLY when the local vehicle is confirmed wheeled (`Ground`/`Bike`) — never assumes
    /// an unknown vehicle type is a car.
    pub fn is_verified_wheeled(self) -> bool {
        self.known_kind.is_some_and(VehicleKind::on_wheels)
    }

    /// True ONLY when confirmed wheeled AND confirmed to own ECS Component `0x0C`.
    pub fn can_use_wheeled_drivetrain(self) -> bool {
        self.is_verified_wheeled() && self.can_use_control_natives()
    }

    /// True ONLY when confirmed to be a boat locally.
    pub const fn is_verified_boat(self) -> bool {
        matches!(self.known_kind, Some(VehicleKind::Boat))
    }
}

/// Fail-closed gate for unchecked vehicle control natives (`SET_VEHICLE_STEER_BIAS` /
/// `SET_VEHICLE_HANDBRAKE`): permits invocation ONLY when Component `0x0C` is confirmed present.
pub const fn allow_vehicle_control_native(comp: VehicleControlComp) -> bool {
    matches!(comp, VehicleControlComp::Present)
}

/// Whether `SET_VEHICLE_STEER_BIAS` fallback may run after `set_vehicle_controls`.
///
/// Always `false` (fail closed): on [`VehicleControlWrite::Applied`], steer/throttle/brake/handbrake
/// were already written directly; on [`VehicleControlWrite::NoControlComponent`] or
/// [`VehicleControlWrite::UnknownOrUnavailable`], invoking `SET_VEHICLE_STEER_BIAS` risks a fatal
/// `NULL + 0x28` read at `+0x4ec2f65`.
pub const fn should_invoke_steer_bias_fallback(_write: VehicleControlWrite) -> bool {
    false
}

/// Whether `SET_VEHICLE_HANDBRAKE` may run:
/// - After `set_vehicle_controls` (`Some(_)`): always `false` (`Applied` already wrote
///   `VEH_PROP_HANDBRAKE`; `NoControlComponent` and `UnknownOrUnavailable` fail closed).
/// - For standalone handbrake calls (`None`, e.g. boarding or local mute-freeze): `true` ONLY
///   when `comp == VehicleControlComp::Present` (fail closed on `Absent` and `Unknown`).
pub const fn should_invoke_handbrake_native(write: Option<VehicleControlWrite>, comp: VehicleControlComp) -> bool {
    match write {
        Some(_) => false,
        None => allow_vehicle_control_native(comp),
    }
}

/// Resolves a vehicle's local motion class from the engine's raw `vehicle_type` field first,
/// else an explicit model probe — NEVER silently assuming `None` is a wheeled car (`Ground`).
pub fn resolve_live_vehicle_kind(raw_vehicle_type: Option<u32>, fallback_model_kind: Option<VehicleKind>) -> Option<VehicleKind> {
    raw_vehicle_type.and_then(VehicleKind::from_vehicle_type).or(fallback_model_kind)
}

/// Validates that a cached vehicle pool record pointer still backs `expected_id`
/// (prevents stale pool-slot reuse mismatches across `Owner -> Mirror` adoption,
/// dormant pool recycling, and shared-vehicle handoffs).
pub fn record_matches_entity(record: usize, record_script_id: Option<Entity>, expected_id: Entity) -> bool {
    record >= 0x1_0000 && expected_id != [0, 0] && record_script_id == Some(expected_id)
}

/// Native drivetrain and wheel-spin controls derived for a vehicle proxy this tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProxyDriveControls {
    /// ECS `throttle` (`-1.0..=1.0`, positive = forward, negative = reverse).
    pub throttle: f32,
    /// ECS `brake` (`0.0..=1.0`).
    pub brake: f32,
    /// Signed forward speed (m/s) for `SET_VEHICLE_FORWARD_SPEED` to wake the
    /// wheel/drivetrain motion component on grounded wheeled proxies, or `None`
    /// when parked, airborne, or non-wheeled.
    pub wheel_wake_speed: Option<f32>,
}

/// Computes native ECS `throttle`, `brake`, and wheel-spin wake speed for a proxy so
/// wheels spin at ground speed, engine revs match motion, and suspension squats/dives
/// naturally instead of sliding like an unpowered rigid body.
///
/// `wheel_wake_speed` is emitted only when wheels actually need a drivetrain wake-up
/// (launch from rest, forward/reverse reversal, or large speed lag), avoiding 60 Hz
/// `SET_VEHICLE_FORWARD_SPEED` impulses that can bounce the suspension during smooth cruising.
#[allow(clippy::too_many_arguments)]
pub fn proxy_drive_controls(
    kind: VehicleKind,
    slot_flags: u16,
    slot_vel: Vec3,
    cur_vel: Vec3,
    steer_vel: Vec3,
    cur_heading: f32,
    on_ground: bool,
    handbrake: bool,
) -> ProxyDriveControls {
    if handbrake {
        return ProxyDriveControls { throttle: 0.0, brake: 0.0, wheel_wake_speed: None };
    }
    let (sh, ch) = if cur_heading.is_finite() { cur_heading.sin_cos() } else { (0.0, 1.0) };
    let v_fwd = if steer_vel[0].is_finite() && steer_vel[1].is_finite() {
        -steer_vel[0] * sh + steer_vel[1] * ch
    } else {
        0.0
    };
    let cur_fwd = if cur_vel[0].is_finite() && cur_vel[1].is_finite() {
        -cur_vel[0] * sh + cur_vel[1] * ch
    } else {
        0.0
    };
    let owner_fwd = if slot_vel[0].is_finite() && slot_vel[1].is_finite() {
        -slot_vel[0] * sh + slot_vel[1] * ch
    } else {
        0.0
    };

    let wire_throttle = vflag::unpack_throttle(slot_flags);
    let reverse_flag = slot_flags & vflag::REVERSE != 0;
    let brake_lights = slot_flags & vflag::BRAKE_LIGHTS != 0;

    // Braking slows and dips the nose; ignore brake lights while actively throttling or reversing.
    let brake = if brake_lights && !reverse_flag && wire_throttle.abs() <= 0.10 { 0.85 } else { 0.0 };

    let throttle = if wire_throttle.abs() > 0.05 {
        wire_throttle
    } else if brake < 0.1 && kind.on_wheels() && on_ground {
        if owner_fwd > WHEEL_WAKE_MIN_SPEED_MS {
            (owner_fwd / 18.0).clamp(0.18, 0.90)
        } else if owner_fwd < -WHEEL_WAKE_MIN_SPEED_MS {
            -((-owner_fwd) / 10.0).clamp(0.20, 0.75)
        } else {
            0.0
        }
    } else {
        0.0
    };

    let needs_wake = cur_fwd.abs() < WHEEL_WAKE_LAUNCH_SPEED_MS || (cur_fwd * v_fwd) < -0.5;
    let wheel_wake_speed = if kind.on_wheels() && on_ground && v_fwd.abs() >= WHEEL_WAKE_MIN_SPEED_MS && needs_wake {
        Some(v_fwd.clamp(-35.0, 90.0))
    } else {
        None
    };

    ProxyDriveControls { throttle, brake, wheel_wake_speed }
}

/// Quantizes steering angle (`-1.0..=1.0`, positive = left) to wire `i8`.
pub fn quantize_steer(steer: f32) -> i8 {
    if !steer.is_finite() {
        return 0;
    }
    (steer.clamp(-1.0, 1.0) * 127.0).round() as i8
}

/// Dequantizes wire `steer_i8` back to `[-1.0, 1.0]` for `SET_VEHICLE_STEER_BIAS`.
pub fn dequantize_steer(steer_i8: i8) -> f32 {
    (f32::from(steer_i8) / 127.0).clamp(-1.0, 1.0)
}

/// Quantizes angular yaw rate (rad/s) to wire `i16` milliradians/s.
pub fn quantize_yaw_rate(rad_s: f32) -> i16 {
    if !rad_s.is_finite() {
        return 0;
    }
    (rad_s * 1000.0).round().clamp(-32_000.0, 32_000.0) as i16
}

/// Smooth progressive positional velocity gain (`1/s`) and catch-up delta speed
/// ceiling (`m/s`) for horizontal tracking error `gap` (m):
/// - `0 .. CAR_POS_DEADBAND_M`: zero pull (suppresses micro-jitter oscillation),
/// - `CAR_POS_DEADBAND_M .. ELASTIC_TRACK_M` (`0.25..4 m`): normal tracking,
/// - `ELASTIC_TRACK_M .. 55 m` (`4..55 m`): smoothstep elastic catch-up ramping
///   gain (`2.0 -> 2.85 /s`, ~0.35-0.55 s glide) and delta cap (`16 -> 28 m/s`).
pub fn elastic_pull_and_cap(gap: f32) -> (f32, f32) {
    if !gap.is_finite() || gap <= CAR_POS_DEADBAND_M {
        return (0.0, CAR_CATCH_UP_MS);
    }
    let eff = gap - CAR_POS_DEADBAND_M;
    if gap <= ELASTIC_TRACK_M {
        let n = (eff / (ELASTIC_TRACK_M - CAR_POS_DEADBAND_M)).clamp(0.0, 1.0);
        let raw_gain = 1.60 + (CAR_PULL - 1.60) * n;
        ((eff / gap) * raw_gain, CAR_CATCH_UP_MS)
    } else {
        let t = ((gap - ELASTIC_TRACK_M) / ELASTIC_SPAN_M).clamp(0.0, 1.0);
        let u = t * t * (3.0 - 2.0 * t);
        let raw_gain = CAR_PULL + (CAR_ELASTIC_PULL_MAX - CAR_PULL) * u;
        let cap = CAR_CATCH_UP_MS + (CAR_ELASTIC_CATCH_UP_MS - CAR_CATCH_UP_MS) * u;
        ((eff / gap) * raw_gain, cap)
    }
}

/// Whether a wheeled vehicle (`Ground` / `Bike`: cars, quads, motorcycles,
/// bicycles) should be treated as grounded so suspension and body roll work freely.
///
/// Remains `true` even if a single wheel briefly unloads over a curb or during
/// hard cornering lean, provided height difference (`< 0.85 m`), target pitch/roll
/// (`< 16 deg`), and vertical speed are consistent with ground contact.
pub fn is_wheeled_grounded(
    kind: VehicleKind,
    all_wheels_down: bool,
    here_z: f32,
    want_z: f32,
    want_rot: Vec3,
    want_vz: f32,
) -> bool {
    if !kind.on_wheels() {
        return false;
    }
    if all_wheels_down {
        return true;
    }
    let dz = (want_z - here_z).abs();
    if kind == VehicleKind::Bike {
        // A wheelie, a stoppie or a deep cornering lean: one wheel is up, the other
        // still drives, so horizontal tracking stays the grounded one.
        return want_rot[0].is_finite()
            && want_rot[1].is_finite()
            && want_rot[0].abs() < BIKE_WHEELIE_PITCH_MAX_RAD
            && want_rot[1].abs() < BIKE_LEAN_ROLL_MAX_RAD
            && dz < BIKE_GROUNDED_DZ_MAX_M
            && want_vz.is_finite()
            && want_vz.abs() < BIKE_GROUNDED_VZ_MAX;
    }
    let level = want_rot[0].is_finite()
        && want_rot[1].is_finite()
        && want_rot[0].abs() < GROUNDED_TILT_MAX_RAD
        && want_rot[1].abs() < GROUNDED_TILT_MAX_RAD;
    dz < GROUNDED_DZ_MAX_M && level && want_vz.is_finite() && want_vz.abs() < 2.5
}

/// The velocity that takes a proxy at `here` (moving at `current`) to
/// `want_pos` while it moves as `want_vel` says, by the rules of `kind`
/// (assuming a 60 Hz default tick; use [`steer_with_dt`] for exact frame `dt_s`).
pub fn steer(kind: VehicleKind, want_pos: Vec3, want_vel: Vec3, here: Vec3, current: Vec3, on_ground: bool) -> Steer {
    steer_with_dt(kind, want_pos, want_vel, here, current, on_ground, DEFAULT_DT_S)
}

/// Frame-rate-independent velocity steering with physics-first micro-dynamics:
/// - Grounded moving wheeled vehicles (`target_speed > 1.0 m/s`) roll organically
///   with gentle velocity blending inside `0.30 m` planar error, smoothly ramping
///   to full spring and velocity authority across `0.30..1.50 m` and progressive
///   elastic catch-up across `4..55 m`.
/// - Grounded wheeled vehicles preserve live suspension Z velocity inside `0.45 m`
///   (`0.45..1.50 m` blend), and boats preserve live wave buoyancy Z velocity
///   inside `0.85 m` (`0.85..2.20 m` blend).
pub fn steer_with_dt(
    kind: VehicleKind,
    want_pos: Vec3,
    want_vel: Vec3,
    here: Vec3,
    current: Vec3,
    on_ground: bool,
    dt_s: f32,
) -> Steer {
    let dz = want_pos[2] - here[2];
    let ex = want_pos[0] - here[0];
    let ey = want_pos[1] - here[1];
    let gap = ex.hypot(ey);
    let dt = if dt_s.is_finite() { dt_s.clamp(0.001, 0.15) } else { DEFAULT_DT_S };
    let damp_alpha = if (dt - DEFAULT_DT_S).abs() < 1e-6 {
        VEL_DAMP_ALPHA
    } else {
        (1.0 - (-VEL_DAMP_RATE * dt).exp()).clamp(0.05, 1.0)
    };
    let flat = |vx: f32, vy: f32, organic_wheeled: bool| {
        let want_speed = vx.hypot(vy);
        let (pull_raw, delta_cap) = elastic_pull_and_cap(gap);
        let (pull_scale, alpha_xy) = if organic_wheeled && want_speed > 1.0 {
            let t_auth = ((gap - WHEELED_ORGANIC_ERR_M) / (WHEELED_AUTHORITY_ERR_M - WHEELED_ORGANIC_ERR_M)).clamp(0.0, 1.0);
            let authority = t_auth * t_auth * (3.0 - 2.0 * t_auth);
            let organic_alpha = (1.0 - (-WHEELED_ORGANIC_VEL_RATE * dt).exp()).clamp(0.02, 1.0);
            (pull_raw * (0.20 + 0.80 * authority), organic_alpha + (damp_alpha - organic_alpha) * authority)
        } else if !kind.on_wheels() && want_speed > 1.0 {
            let t_auth = ((gap - WHEELED_ORGANIC_ERR_M) / (WHEELED_AUTHORITY_ERR_M - WHEELED_ORGANIC_ERR_M)).clamp(0.0, 1.0);
            let authority = t_auth * t_auth * (3.0 - 2.0 * t_auth);
            let fluid_alpha = (1.0 - (-10.5 * dt).exp()).clamp(0.03, 1.0);
            (pull_raw * (0.25 + 0.75 * authority), fluid_alpha + (damp_alpha - fluid_alpha) * authority)
        } else {
            (pull_raw, damp_alpha)
        };
        let mut dvx = ex * pull_scale;
        let mut dvy = ey * pull_scale;
        let dspeed = dvx.hypot(dvy);
        if dspeed > delta_cap && dspeed > 1e-6 {
            let scale = delta_cap / dspeed;
            dvx *= scale;
            dvy *= scale;
        }
        let mut tx = vx + dvx;
        let mut ty = vy + dvy;
        // Prevent slamming into reverse gear if a fast-moving proxy momentarily
        // overshot ahead of the target trajectory: ease off throttle smoothly instead.
        if want_speed > 2.5 && gap < 25.0 {
            let (ux, uy) = (vx / want_speed, vy / want_speed);
            let fwd_proj = tx * ux + ty * uy;
            let min_fwd = 0.20 * want_speed;
            if fwd_proj < min_fwd {
                tx += (min_fwd - fwd_proj) * ux;
                ty += (min_fwd - fwd_proj) * uy;
            }
        }
        let total_cap = want_speed + delta_cap;
        let speed = tx.hypot(ty);
        if speed > total_cap && speed > 1e-6 {
            tx *= total_cap / speed;
            ty *= total_cap / speed;
        }
        if current[0].is_finite() && current[1].is_finite() {
            (current[0] + (tx - current[0]) * alpha_xy, current[1] + (ty - current[1]) * alpha_xy)
        } else {
            (tx, ty)
        }
    };
    match kind {
        VehicleKind::Ground | VehicleKind::Bike => {
            let own_vz = if current[2].is_finite() { current[2] } else { 0.0 };
            if want_vel[0].hypot(want_vel[1]) < PARKED_SPEED_MS && gap < PARKED_GAP_M && dz.abs() < SUSPENSION_BLEND_DZ_M {
                return Steer { velocity: [0.0, 0.0, own_vz.max(GROUND_VZ_MIN)], handbrake: true };
            }
            let (x, y) = flat(want_vel[0], want_vel[1], on_ground);
            let z = if on_ground && dz.abs() < CAR_GROUND_DZ_M {
                let live_vz = if dz >= GROUND_VZ_DZ_FLOOR { own_vz.max(GROUND_VZ_MIN) } else { own_vz };
                if dz.abs() < SUSPENSION_FREE_DZ_M && want_vel[2].abs() < SUSPENSION_FREE_VZ_MS {
                    // Pure suspension & gravity freedom over bumps, curbs, and road camber.
                    live_vz
                } else {
                    // Gentle progressive vertical blend across 0.45..1.50 m (or steep hill climb/descent).
                    let t_dz = ((dz.abs() - SUSPENSION_FREE_DZ_M) / (SUSPENSION_BLEND_DZ_M - SUSPENSION_FREE_DZ_M)).clamp(0.0, 1.0);
                    let w_dz = t_dz * t_dz * (3.0 - 2.0 * t_dz);
                    let t_vz = ((want_vel[2].abs() - SUSPENSION_FREE_VZ_MS) / 2.2).clamp(0.0, 1.0);
                    let w = w_dz.max(t_vz * 0.55);
                    let mut pull_vz = (want_vel[2] + dz * CAR_PULL * CAR_PULL_Z).clamp(-CAR_VZ_MAX, CAR_VZ_MAX);
                    if dz >= GROUND_VZ_DZ_FLOOR {
                        pull_vz = pull_vz.max(GROUND_VZ_MIN);
                    }
                    live_vz + (pull_vz - live_vz) * w
                }
            } else {
                (want_vel[2] + dz * CAR_PULL * CAR_PULL_Z).clamp(-CAR_VZ_MAX, CAR_VZ_MAX)
            };
            Steer { velocity: [x, y, z], handbrake: false }
        }
        VehicleKind::Boat => {
            let want_speed = want_vel[0].hypot(want_vel[1]);
            let wave_free_dz = if want_speed < PARKED_SPEED_MS { PARKED_BOAT_FREE_DZ_M } else { BOAT_WAVE_FREE_DZ_M };
            let (x, y) = flat(want_vel[0], want_vel[1], false);
            let pull_vz = (want_vel[2] + dz * CAR_PULL * BOAT_PULL_Z).clamp(-CAR_VZ_MAX, CAR_VZ_MAX);
            let z = if current[2].is_finite() {
                let live_vz = current[2].clamp(BOAT_WAVE_VZ_MIN, BOAT_WAVE_VZ_MAX);
                if dz.abs() < wave_free_dz && want_vel[2].abs() < BOAT_WAVE_FREE_VZ_MS {
                    // Preserve natural wave buoyancy bobbing inside wave_free_dz.
                    live_vz
                } else if dz.abs() < BOAT_WAVE_BLEND_DZ_M {
                    let t_dz = ((dz.abs() - wave_free_dz) / (BOAT_WAVE_BLEND_DZ_M - wave_free_dz)).clamp(0.0, 1.0);
                    let w_dz = t_dz * t_dz * (3.0 - 2.0 * t_dz);
                    let t_vz = ((want_vel[2].abs() - BOAT_WAVE_FREE_VZ_MS) / 3.0).clamp(0.0, 1.0);
                    let w = w_dz.max(t_vz * 0.60);
                    live_vz + (pull_vz - live_vz) * w
                } else {
                    pull_vz
                }
            } else {
                pull_vz
            };
            Steer { velocity: [x, y, z], handbrake: false }
        }
        VehicleKind::Air => {
            let (x, y) = flat(want_vel[0], want_vel[1], false);
            let pull_vz = (want_vel[2] + dz * CAR_PULL * AIR_PULL_Z).clamp(-AIR_VZ_MAX, AIR_VZ_MAX);
            let z = if current[2].is_finite() && dz.abs() < 1.5 && want_vel[0].hypot(want_vel[1]) > 1.0 {
                let w = ((dz.abs() - 0.30) / 1.20).clamp(0.0, 1.0);
                let alpha_z = damp_alpha + (1.0 - damp_alpha) * w;
                current[2] + (pull_vz - current[2]) * alpha_z
            } else {
                pull_vz
            };
            Steer { velocity: [x, y, z], handbrake: false }
        }
    }
}

/// The signed shortest turn from `a` to `b` (radians, `-pi..pi`).
pub fn turn(a: f32, b: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    (b - a + 3.0 * PI).rem_euclid(TAU) - PI
}

/// Signed horizontal slip angle (radians, `-pi..pi`) between `vel` and chassis
/// `heading` (`0` = North `+Y`, counter-clockwise).
///
/// Positive when the chassis nose points left (CCW) of the velocity vector
/// (rear tail sliding right); returns `0.0` below [`SLIP_MIN_SPEED_MS`].
pub fn slip_angle(vel: Vec3, heading: f32) -> f32 {
    if !vel[0].is_finite() || !vel[1].is_finite() || !heading.is_finite() {
        return 0.0;
    }
    let speed = vel[0].hypot(vel[1]);
    if speed < SLIP_MIN_SPEED_MS {
        return 0.0;
    }
    let (sh, ch) = heading.sin_cos();
    let v_right = vel[0] * ch + vel[1] * sh;
    let v_fwd = -vel[0] * sh + vel[1] * ch;
    v_right.atan2(v_fwd)
}

/// Continuous drift intensity (`0.0..=1.0`) from slip angle and angular yaw rate.
/// Excludes straight reverse driving (`|slip| >= DRIFT_SLIP_MAX_RAD`).
pub fn drift_factor(vel: Vec3, heading: f32, yaw_rate_rad_s: f32) -> f32 {
    let speed = vel[0].hypot(vel[1]);
    if !speed.is_finite() || speed < DRIFT_MIN_SPEED_MS {
        return 0.0;
    }
    let abs_slip = slip_angle(vel, heading).abs();
    let by_slip = if abs_slip < DRIFT_SLIP_MAX_RAD {
        ((abs_slip - DRIFT_SLIP_MIN_RAD) / (DRIFT_SLIP_FULL_RAD - DRIFT_SLIP_MIN_RAD)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let by_yaw = if yaw_rate_rad_s.is_finite() && abs_slip < DRIFT_SLIP_MAX_RAD {
        ((yaw_rate_rad_s.abs() - 0.55) / 0.85).clamp(0.0, 1.0)
    } else {
        0.0
    };
    by_slip.max(by_yaw * 0.75)
}

/// Computes low-pass smoothed front-wheel steering bias (`[-1.0, 1.0]`, positive = left)
/// for `SET_VEHICLE_STEER_BIAS`, combining the owner's `steer_i8` with drift
/// counter-steer and gentle cross-track lane feedback so wheels turn fluidly
/// and steer the chassis naturally inside the heading deadband.
#[allow(clippy::too_many_arguments)]
pub fn smooth_steer_bias(
    prev_bias: f32,
    steer_i8: i8,
    here: Vec3,
    cur_heading: f32,
    want_pos: Vec3,
    want_vel: Vec3,
    want_heading: f32,
    yaw_rate_rad_s: f32,
    dt_s: f32,
) -> f32 {
    let owner_steer = dequantize_steer(steer_i8);
    let speed = want_vel[0].hypot(want_vel[1]);
    let slip = slip_angle(want_vel, want_heading);
    let drift = drift_factor(want_vel, want_heading, yaw_rate_rad_s);

    let mut target = owner_steer;
    if drift > 0.0 && slip.abs() < DRIFT_SLIP_MAX_RAD {
        // Positive slip = nose left of travel (tail sliding right) -> counter-steer right (negative).
        let counter = (-slip * 0.90).clamp(-1.0, 1.0);
        if owner_steer.abs() < 0.08 {
            target = counter * (0.85 * drift);
        } else if owner_steer.signum() == counter.signum() && owner_steer.abs() >= counter.abs() {
            target = owner_steer;
        } else {
            let blend = 0.40 * drift;
            target = owner_steer * (1.0 - blend) + counter * blend;
        }
    } else if owner_steer.abs() < 0.05 && speed > 2.0 && yaw_rate_rad_s.is_finite() {
        target = (yaw_rate_rad_s * 0.22).clamp(-0.60, 0.60);
    }

    // Gentle cross-track & small-angle heading steering when rolling forward so the
    // tire solver naturally guides the chassis within the 4.5-degree yaw deadband.
    if speed > 1.5 && cur_heading.is_finite() && here.iter().all(|c| c.is_finite()) && want_pos.iter().all(|c| c.is_finite()) {
        let (sh, ch) = cur_heading.sin_cos();
        let v_fwd = -want_vel[0] * sh + want_vel[1] * ch;
        if v_fwd > 1.0 {
            let err_right = (want_pos[0] - here[0]) * ch + (want_pos[1] - here[1]) * sh;
            let dh = turn(cur_heading, want_heading);
            let feedback = (-err_right * 0.08 + dh * (1.0 - drift) * 0.35).clamp(-0.28, 0.28);
            target = (target + feedback).clamp(-1.0, 1.0);
        }
    }

    let dt = if dt_s.is_finite() { dt_s.clamp(0.001, 0.15) } else { DEFAULT_DT_S };
    let alpha = (1.0 - (-STEER_SMOOTH_RATE * dt).exp()).clamp(0.05, 1.0);
    let base = if prev_bias.is_finite() { prev_bias } else { target };
    (base + (target.clamp(-1.0, 1.0) - base) * alpha).clamp(-1.0, 1.0)
}

/// What to set of a proxy's rotation this tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RotationPlan {
    /// Leave it (on its wheels and already facing the right way).
    Nothing,
    /// `SET_ENTITY_HEADING` only (radians `0..2pi`): pitch and roll stay the suspension's.
    Heading(f32),
    /// `SET_ENTITY_ROTATION` (pitch, roll, heading).
    Full(Vec3),
}

/// A motorcycle's rotation: all three axes (pitch for wheelies and stoppies, roll for
/// cornering lean, heading) eased together at [`BIKE_ROT_RATE`], frame-rate
/// independent; left alone only when every axis is within [`BIKE_ROT_DEADBAND_RAD`].
/// Never `SET_ENTITY_HEADING`, which stands a tilted bike upright.
pub fn bike_rotation(current: Vec3, want: Vec3, dt_s: f32) -> RotationPlan {
    if !current.iter().all(|c| c.is_finite()) {
        return RotationPlan::Full(want);
    }
    if !want.iter().all(|c| c.is_finite()) {
        return RotationPlan::Nothing;
    }
    let (dp, dr, dh) = (turn(current[0], want[0]), turn(current[1], want[1]), turn(current[2], want[2]));
    if dp.abs() <= BIKE_ROT_DEADBAND_RAD && dr.abs() <= BIKE_ROT_DEADBAND_RAD && dh.abs() <= BIKE_ROT_DEADBAND_RAD {
        return RotationPlan::Nothing;
    }
    let dt = if dt_s.is_finite() { dt_s.clamp(0.001, 0.15) } else { DEFAULT_DT_S };
    let ease = (1.0 - (-BIKE_ROT_RATE * dt).exp()).clamp(0.05, 1.0);
    RotationPlan::Full([
        current[0] + dp * ease,
        current[1] + dr * ease,
        (current[2] + dh * ease).rem_euclid(std::f32::consts::TAU),
    ])
}

/// The suspension-friendly rotation rule: on its wheels and roughly level
/// with the owner's, only the heading is eased (outside [`YAW_DEADBAND_RAD`]);
/// airborne, a boat, an aircraft, or a pitch or roll off by more than
/// [`TILT_SNAP_RAD`] (a jump, a rollover): the whole rotation.
pub fn rotation_plan(kind: VehicleKind, airborne: bool, current: Vec3, want: Vec3) -> RotationPlan {
    if !current.iter().all(|c| c.is_finite()) {
        return RotationPlan::Full(want);
    }
    if kind == VehicleKind::Bike {
        return if airborne { RotationPlan::Full(want) } else { bike_rotation(current, want, DEFAULT_DT_S) };
    }
    let (dp, dr, dh) = (turn(current[0], want[0]), turn(current[1], want[1]), turn(current[2], want[2]));
    match kind {
        VehicleKind::Boat | VehicleKind::Air => {
            let ease = if kind == VehicleKind::Boat { BOAT_EASE } else { AIR_EASE };
            let h = (current[2] + dh * ease).rem_euclid(std::f32::consts::TAU);
            RotationPlan::Full([current[0] + dp * ease, current[1] + dr * ease, h])
        }
        VehicleKind::Ground | VehicleKind::Bike => {
            if airborne || dp.abs() > TILT_SNAP_RAD || dr.abs() > TILT_SNAP_RAD {
                RotationPlan::Full(want)
            } else if dh.abs() > YAW_DEADBAND_RAD {
                RotationPlan::Heading((current[2] + dh * YAW_EASE).rem_euclid(std::f32::consts::TAU))
            } else {
                RotationPlan::Nothing
            }
        }
    }
}

/// Frame-rate-independent, drift-aware rotation rule for grounded wheeled vehicles:
/// - Leaves `pitch` and `roll` 100% free to suspension physics unless airborne or
///   tilted past [`TILT_SNAP_RAD`] (`18 deg`).
/// - Skips `SET_ENTITY_HEADING` completely inside the `4.5 deg` rolling deadband so
///   tires and steering turn the chassis and lean the suspension naturally.
/// - Beyond the deadband (or during active drifts, where deadband tightens to `1.2 deg`),
///   blends heading smoothly via `1.0 - (-k * dt_s).exp()` so yaw never steps in ticks.
pub fn rotation_plan_with_dynamics(
    kind: VehicleKind,
    airborne: bool,
    current: Vec3,
    want: Vec3,
    want_vel: Vec3,
    yaw_rate_rad_s: f32,
    dt_s: f32,
) -> RotationPlan {
    if !current.iter().all(|c| c.is_finite()) {
        return RotationPlan::Full(want);
    }
    if kind == VehicleKind::Bike {
        if !want.iter().all(|c| c.is_finite()) {
            return RotationPlan::Nothing;
        }
        let (dp, dr, dh) = (turn(current[0], want[0]), turn(current[1], want[1]), turn(current[2], want[2]));
        let stunt_or_air = airborne
            || want[0].abs() > BIKE_STUNT_PITCH_RAD
            || want[1].abs() > BIKE_STUNT_ROLL_RAD
            || dp.abs() > TILT_SNAP_RAD
            || dr.abs() > BIKE_STUNT_ROLL_RAD;
        if stunt_or_air {
            return bike_rotation(current, want, dt_s);
        }
        // Normal grounded riding: leave fork pitch and natural cornering lean 100% to
        // the bike's suspension; only gently ease heading (preserving live pitch/roll
        // because SET_ENTITY_HEADING would stand a tilted bike upright).
        if dh.abs() <= YAW_DEADBAND_RAD {
            return RotationPlan::Nothing;
        }
        let dt = if dt_s.is_finite() { dt_s.clamp(0.001, 0.15) } else { DEFAULT_DT_S };
        let excess = ((dh.abs() - YAW_DEADBAND_RAD) / (15.0 * std::f32::consts::PI / 180.0)).clamp(0.0, 1.0);
        let k = YAW_BLEND_RATE_BASE + (YAW_BLEND_RATE_FAST - YAW_BLEND_RATE_BASE) * excess;
        let alpha = (1.0 - (-k * dt).exp()).clamp(0.0, 1.0);
        let dh_eff = dh - dh.signum() * YAW_DEADBAND_RAD * (1.0 - excess);
        let h = (current[2] + dh_eff * alpha).rem_euclid(std::f32::consts::TAU);
        return RotationPlan::Full([current[0], current[1], h]);
    }
    let dt = if dt_s.is_finite() { dt_s.clamp(0.001, 0.15) } else { DEFAULT_DT_S };
    let (dp, dr, dh) = (turn(current[0], want[0]), turn(current[1], want[1]), turn(current[2], want[2]));
    match kind {
        VehicleKind::Boat | VehicleKind::Air => {
            let rate = if kind == VehicleKind::Boat { 13.4 } else { 21.4 };
            let ease = (1.0 - (-rate * dt).exp()).clamp(0.02, 1.0);
            let h = (current[2] + dh * ease).rem_euclid(std::f32::consts::TAU);
            RotationPlan::Full([current[0] + dp * ease, current[1] + dr * ease, h])
        }
        VehicleKind::Ground | VehicleKind::Bike => {
            if airborne || dp.abs() > TILT_SNAP_RAD || dr.abs() > TILT_SNAP_RAD {
                return RotationPlan::Full(want);
            }
            let drift = drift_factor(want_vel, want[2], yaw_rate_rad_s);
            let deadband = YAW_DEADBAND_RAD + (DRIFT_YAW_DEADBAND_RAD - YAW_DEADBAND_RAD) * drift;
            if dh.abs() <= deadband {
                return RotationPlan::Nothing;
            }
            let excess = ((dh.abs() - deadband) / (15.0 * std::f32::consts::PI / 180.0)).clamp(0.0, 1.0);
            let k_track = YAW_BLEND_RATE_BASE + (YAW_BLEND_RATE_FAST - YAW_BLEND_RATE_BASE) * excess;
            let k = k_track + (YAW_BLEND_RATE_DRIFT - k_track).max(0.0) * drift;
            let alpha = (1.0 - (-k * dt).exp()).clamp(0.0, 1.0);
            // Soft deadband-edge ramp eliminates any step when crossing 4.5 degrees,
            // while active drifts and large errors blend full `dh * alpha`.
            let dh_eff = dh - dh.signum() * deadband * (1.0 - drift) * (1.0 - excess);
            let h = (current[2] + dh_eff * alpha).rem_euclid(std::f32::consts::TAU);
            RotationPlan::Heading(h)
        }
    }
}

/// Preserves a grounded vehicle's live local suspension `[pitch, roll]` when steering
/// yaw via `SET_ENTITY_ROTATION`, so yaw adjustments never flatten cars on mountains
/// (which `SET_ENTITY_HEADING` does) AND never shove delayed remote pitch/roll into
/// local hill geometry (which causes wheels to clip through terrain).
pub fn preserve_slope_rotation(current: Vec3, want: Vec3, heading: f32, _dt_s: f32) -> Vec3 {
    if !current.iter().all(|c| c.is_finite()) {
        return [want[0], want[1], heading];
    }
    [current[0], current[1], heading]
}

/// Converts ZXY Euler angular-rate components `(wx = pitch, wy = roll, wz = yaw)` at
/// current `(pitch, roll)` into exact body-local angular velocity `[lx, ly, lz]` (`+X` right,
/// `+Y` forward, `+Z` up) so multi-axis impulses (bike wheelies + turns, boat pitch + roll + yaw)
/// have zero cross-axis coupling.
pub fn euler_rate_to_local(pitch: f32, roll: f32, wx: f32, wy: f32, wz: f32) -> Vec3 {
    let (sp, cp) = if pitch.is_finite() { pitch.sin_cos() } else { (0.0, 1.0) };
    let (sr, cr) = if roll.is_finite() { roll.sin_cos() } else { (0.0, 1.0) };
    [
        wx * cr - wz * cp * sr,
        wy + wz * sp,
        wx * sr + wz * cp * cr,
    ]
}

/// Non-warp orientation convergence plan for a shared vehicle proxy.
///
/// Unlike `SET_ENTITY_ROTATION` (which calls `SetMatrix(..., bWarp = 1)` and resets
/// internal vehicle wheel-contact state / teleports boat decks out from under standing
/// players in build `1.0.2.1`), [`OrientationDrive::AngularImpulse`] and
/// [`OrientationDrive::LocalInertiaImpulse`] route through
/// `APPLY_FORCE_TO_ENTITY_CENTER_OF_MASS` (`forceType = 5`) so tires, suspension springs,
/// wheelies, and boat hulls remain 100% physically continuous.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OrientationDrive {
    /// Leave chassis orientation completely free to native tires, suspension, and gravity.
    Free,
    /// World-Z inertia-scaled angular velocity impulse (`rad/s`) via `forceType = 5`
    /// (`scale_by_inertia = true`), used for grounded cars and flat-riding bikes.
    AngularImpulse {
        delta_rad_s: Vec3,
        /// `false` = world frame (pure world-Z yaw on cars and level bikes).
        local_frame: bool,
    },
    /// Exact 3D body-local angular velocity impulse (`rad/s`) scaled manually by positive
    /// principal inertia `[Ix, Iy, Iz]` from `Site::GetEntityLocalInertia` (`local_frame = true`,
    /// `scale_by_inertia = false`), bypassing the build `1.0.2.1` `R * I_diag` sign flip at
    /// `0x3c2_b2e2` for native bike wheelies/leans and solid-deck boats.
    LocalInertiaImpulse {
        delta_rad_s: Vec3,
    },
    /// Matrix orientation update (`SET_ENTITY_ROTATION`), reserved for aircraft (`Air`),
    /// airborne jumps, rollovers, capsizes, or extreme angular divergence.
    SnapRotation(Vec3),
}

/// Center-of-mass force type constants verified in build `1.0.2.1` (`0x3c2_b200`).
pub const FORCE_TYPE_LINEAR_IMPULSE: i32 = 1;
pub const FORCE_TYPE_ANGULAR_IMPULSE: i32 = 5;

const GROUND_YAW_SNAP_RAD: f32 = 65.0 * std::f32::consts::PI / 180.0;
const GROUND_TILT_SNAP_RAD: f32 = 28.0 * std::f32::consts::PI / 180.0;
const GROUND_ANG_DEADBAND_RAD: f32 = 2.0 * std::f32::consts::PI / 180.0;
const GROUND_DRIFT_ANG_DEADBAND_RAD: f32 = 0.8 * std::f32::consts::PI / 180.0;
const BIKE_YAW_SNAP_RAD: f32 = 70.0 * std::f32::consts::PI / 180.0;
const BIKE_EXTREME_TILT_RAD: f32 = 75.0 * std::f32::consts::PI / 180.0;
const BIKE_PITCH_ACTIVE_RAD: f32 = 8.0 * std::f32::consts::PI / 180.0;
const BIKE_ROLL_ACTIVE_RAD: f32 = 10.0 * std::f32::consts::PI / 180.0;
const BOAT_TILT_DEADBAND_RAD: f32 = 2.5 * std::f32::consts::PI / 180.0;
const BOAT_CAPSIZE_SNAP_RAD: f32 = 60.0 * std::f32::consts::PI / 180.0;
const BOAT_YAW_SNAP_RAD: f32 = 85.0 * std::f32::consts::PI / 180.0;

/// Computes a smooth, non-warp PD angular impulse (or `Free` inside micro-deadband) for
/// ground, bike, and boat proxies so grounded cars, bike wheelies/leans, and floating boats
/// never hit `SetEntityRotation(bWarp = 1)` during normal motion, while aircraft ease 3D
/// attitude smoothly.
#[allow(clippy::too_many_arguments)]
pub fn angular_drive_plan(
    kind: VehicleKind,
    airborne: bool,
    current: Vec3,
    cur_rot_vel: Vec3,
    want: Vec3,
    want_vel: Vec3,
    owner_yaw_rate: f32,
    dt_s: f32,
) -> OrientationDrive {
    if !current.iter().all(|c| c.is_finite()) {
        return OrientationDrive::SnapRotation(want);
    }
    if !want.iter().all(|c| c.is_finite()) {
        return OrientationDrive::Free;
    }
    let dt = if dt_s.is_finite() { dt_s.clamp(0.005, 0.10) } else { DEFAULT_DT_S };
    let (dp, dr, dh) = (turn(current[0], want[0]), turn(current[1], want[1]), turn(current[2], want[2]));
    let cur_w = [
        if cur_rot_vel[0].is_finite() { cur_rot_vel[0].clamp(-8.0, 8.0) } else { 0.0 },
        if cur_rot_vel[1].is_finite() { cur_rot_vel[1].clamp(-8.0, 8.0) } else { 0.0 },
        if cur_rot_vel[2].is_finite() { cur_rot_vel[2].clamp(-8.0, 8.0) } else { 0.0 },
    ];
    let owner_wz = if owner_yaw_rate.is_finite() { owner_yaw_rate.clamp(-6.0, 6.0) } else { 0.0 };

    match kind {
        VehicleKind::Ground => {
            if airborne || dp.abs() > GROUND_TILT_SNAP_RAD || dr.abs() > GROUND_TILT_SNAP_RAD || dh.abs() > GROUND_YAW_SNAP_RAD {
                return OrientationDrive::SnapRotation(want);
            }
            let drift = drift_factor(want_vel, want[2], owner_wz);
            let deadband = GROUND_ANG_DEADBAND_RAD + (GROUND_DRIFT_ANG_DEADBAND_RAD - GROUND_ANG_DEADBAND_RAD) * drift;
            let yaw_rate_err = (owner_wz - cur_w[2]).abs();
            if dh.abs() <= deadband && yaw_rate_err < 0.25 {
                return OrientationDrive::Free;
            }
            let kp = 5.5 + 3.0 * drift + 2.0 * (dh.abs() / 0.5).clamp(0.0, 1.0);
            let want_wz = (owner_wz + kp * dh).clamp(-4.8, 4.8);
            let gain = (1.0 - (-18.0 * dt).exp()).clamp(0.15, 0.72);
            let d_wz = ((want_wz - cur_w[2]) * gain).clamp(-2.8, 2.8);
            if d_wz.abs() < 0.015 {
                return OrientationDrive::Free;
            }
            OrientationDrive::AngularImpulse { delta_rad_s: [0.0, 0.0, d_wz], local_frame: false }
        }
        VehicleKind::Bike => {
            // Only fall back to matrix snap when genuinely airborne or wildly overturned.
            if airborne || dp.abs() > BIKE_EXTREME_TILT_RAD || dr.abs() > BIKE_EXTREME_TILT_RAD || dh.abs() > BIKE_YAW_SNAP_RAD {
                return match bike_rotation(current, want, dt) {
                    RotationPlan::Nothing => OrientationDrive::Free,
                    RotationPlan::Full(r) => OrientationDrive::SnapRotation(r),
                    RotationPlan::Heading(h) => OrientationDrive::SnapRotation([current[0], current[1], h]),
                };
            }
            // Wheelies, stoppies, and deep cornering leans: drive all 3 axes smoothly via
            // body-local inertia-multiplied angular impulse (`scale_by_inertia = false`) so
            // rear-wheel traction and front-fork physics stay 100% native with zero warps.
            let stunt_tilt = want[0].abs() > BIKE_STUNT_PITCH_RAD
                || want[1].abs() > BIKE_STUNT_ROLL_RAD
                || dp.abs() > BIKE_PITCH_ACTIVE_RAD
                || dr.abs() > BIKE_ROLL_ACTIVE_RAD;
            if stunt_tilt {
                let want_wx = (7.5 * dp).clamp(-5.5, 5.5);
                let want_wy = (7.0 * dr).clamp(-5.5, 5.5);
                let want_wz = (owner_wz + 6.5 * dh).clamp(-5.2, 5.2);
                let local_err = euler_rate_to_local(
                    current[0],
                    current[1],
                    want_wx - cur_w[0],
                    want_wy - cur_w[1],
                    want_wz - cur_w[2],
                );
                let gain = (1.0 - (-20.0 * dt).exp()).clamp(0.18, 0.72);
                let delta_rad_s = [
                    (local_err[0] * gain).clamp(-3.2, 3.2),
                    (local_err[1] * gain).clamp(-3.2, 3.2),
                    (local_err[2] * gain).clamp(-3.2, 3.2),
                ];
                if delta_rad_s.iter().all(|v| v.abs() < 0.015) {
                    return OrientationDrive::Free;
                }
                return OrientationDrive::LocalInertiaImpulse { delta_rad_s };
            }
            // Normal level riding: leave fork pitch & cornering lean to native bike physics;
            // pure world-Z yaw impulse keeps heading locked.
            let yaw_rate_err = (owner_wz - cur_w[2]).abs();
            if dh.abs() <= GROUND_ANG_DEADBAND_RAD && yaw_rate_err < 0.25 {
                return OrientationDrive::Free;
            }
            let gain_yaw = (1.0 - (-20.0 * dt).exp()).clamp(0.18, 0.75);
            let want_wz = (owner_wz + 6.5 * dh).clamp(-5.2, 5.2);
            let d_wz = ((want_wz - cur_w[2]) * gain_yaw).clamp(-3.0, 3.0);
            if d_wz.abs() < 0.015 {
                return OrientationDrive::Free;
            }
            OrientationDrive::AngularImpulse { delta_rad_s: [0.0, 0.0, d_wz], local_frame: false }
        }
        VehicleKind::Boat => {
            // Boats must NEVER hit `SetEntityRotation(bWarp = 1)` during normal navigation,
            // because warping the hull drops players standing on deck straight through into water.
            // Use exact body-local inertia-multiplied angular impulse (`scale_by_inertia = false`).
            if dp.abs() > BOAT_CAPSIZE_SNAP_RAD || dr.abs() > BOAT_CAPSIZE_SNAP_RAD || dh.abs() > BOAT_YAW_SNAP_RAD {
                let ease = (1.0 - (-13.4 * dt).exp()).clamp(0.02, 1.0);
                let h = (current[2] + dh * ease).rem_euclid(std::f32::consts::TAU);
                return OrientationDrive::SnapRotation([current[0] + dp * ease, current[1] + dr * ease, h]);
            }
            let yaw_rate_err = (owner_wz - cur_w[2]).abs();
            if dp.abs() <= BOAT_TILT_DEADBAND_RAD
                && dr.abs() <= BOAT_TILT_DEADBAND_RAD
                && dh.abs() <= GROUND_ANG_DEADBAND_RAD
                && yaw_rate_err < 0.20
            {
                return OrientationDrive::Free;
            }
            let want_wx = (5.5 * dp).clamp(-3.5, 3.5);
            let want_wy = (5.5 * dr).clamp(-3.5, 3.5);
            let want_wz = (owner_wz + 5.0 * dh).clamp(-4.0, 4.0);
            let local_err = euler_rate_to_local(
                current[0],
                current[1],
                want_wx - cur_w[0],
                want_wy - cur_w[1],
                want_wz - cur_w[2],
            );
            let gain = (1.0 - (-16.0 * dt).exp()).clamp(0.14, 0.65);
            let delta_rad_s = [
                (local_err[0] * gain).clamp(-2.5, 2.5),
                (local_err[1] * gain).clamp(-2.5, 2.5),
                (local_err[2] * gain).clamp(-2.5, 2.5),
            ];
            if delta_rad_s.iter().all(|v| v.abs() < 0.015) {
                return OrientationDrive::Free;
            }
            OrientationDrive::LocalInertiaImpulse { delta_rad_s }
        }
        VehicleKind::Air => {
            // Aircraft have no deck/tire contacts and confirmed silky-smooth 3D attitude tracking.
            let ease = (1.0 - (-21.4 * dt).exp()).clamp(0.02, 1.0);
            let h = (current[2] + dh * ease).rem_euclid(std::f32::consts::TAU);
            OrientationDrive::SnapRotation([current[0] + dp * ease, current[1] + dr * ease, h])
        }
    }
}

/// Computes a non-interrupting center-of-mass linear velocity impulse (`dv` in `m/s`,
/// mass-scaled via `forceType = 1`) for moving grounded wheeled proxies (`Ground` & `Bike`)
/// and floating boats (`Boat`).
///
/// Leaving `dv[2] == 0.0` inside the suspension/wave-buoyancy window lets the physics solver
/// integrate vertical wheel springs and hull buoyancy 100% untouched (never clobbering
/// contacts or dropping players standing on boat decks). Returns `None` when parked, airborne,
/// aircraft, or non-finite `cur_vel` (caller uses `SET_ENTITY_VELOCITY`).
#[allow(clippy::too_many_arguments)]
pub fn linear_impulse_delta(
    kind: VehicleKind,
    on_ground: bool,
    handbrake: bool,
    cur_vel: Vec3,
    steer_vel: Vec3,
    here_z: f32,
    want_z: f32,
    want_vz: f32,
) -> Option<Vec3> {
    let supported = match kind {
        VehicleKind::Ground | VehicleKind::Bike => !handbrake && on_ground,
        VehicleKind::Boat => !handbrake,
        VehicleKind::Air => false,
    };
    if !supported {
        return None;
    }
    if !cur_vel.iter().chain(&steer_vel).all(|c| c.is_finite()) || !here_z.is_finite() || !want_z.is_finite() || !want_vz.is_finite() {
        return None;
    }
    let mut dvx = steer_vel[0] - cur_vel[0];
    let mut dvy = steer_vel[1] - cur_vel[1];
    let dv_xy = dvx.hypot(dvy);
    const MAX_DV_XY: f32 = 12.0;
    if dv_xy > MAX_DV_XY {
        let s = MAX_DV_XY / dv_xy;
        dvx *= s;
        dvy *= s;
    }
    let dz = (want_z - here_z).abs();
    let (free_dz, free_vz) = if kind == VehicleKind::Boat {
        let boat_dz = if steer_vel[0].hypot(steer_vel[1]) < PARKED_SPEED_MS {
            PARKED_BOAT_FREE_DZ_M
        } else {
            BOAT_WAVE_FREE_DZ_M
        };
        (boat_dz, BOAT_WAVE_FREE_VZ_MS)
    } else {
        (SUSPENSION_FREE_DZ_M, SUSPENSION_FREE_VZ_MS)
    };
    let dvz = if dz < free_dz && want_vz.abs() < free_vz {
        0.0
    } else {
        (steer_vel[2] - cur_vel[2]).clamp(-4.0, 4.0)
    };
    Some([dvx, dvy, dvz])
}

/// Whether `CollisionGate` should freeze this vehicle while waiting for static ground
/// collision around it (`HasCollisionLoadedAroundEntity`).
///
/// Floating boats (`VehicleKind::Boat` with `in_water == true`) rely on water buoyancy rather
/// than static seabed geometry; freezing them over open ocean turns them into kinematic
/// gliders whose colliders drift out of sync with buoyancy. Dry-land boats (`!in_water`) and
/// wheeled/air vehicles keep ground collision protection.
pub const fn needs_ground_collision_gate(kind: VehicleKind, in_water: bool) -> bool {
    !(matches!(kind, VehicleKind::Boat) && in_water)
}

/// Returns `true` when any on-foot player (`local` or remote stand-in) is standing above a
/// vehicle's hull/roof deck so transform-updating fallbacks never shift the floor out from
/// under their feet.
pub fn someone_on_vehicle_deck(kind: VehicleKind, veh_pos: Vec3, on_foot: &[Vec3]) -> bool {
    if !veh_pos.iter().all(|c| c.is_finite()) {
        return false;
    }
    let horiz_r = if kind == VehicleKind::Boat { 8.5 } else { 2.8 };
    on_foot.iter().any(|p| {
        p.iter().all(|c| c.is_finite())
            && (p[0] - veh_pos[0]).hypot(p[1] - veh_pos[1]) <= horiz_r
            && p[2] > veh_pos[2] + DECK_HEIGHT_OFFSET_M
            && p[2] < veh_pos[2] + 3.5
    })
}

/// Returns `true` when a boat whose physics rigid-body collider is asleep (no inertia tensor
/// readable) has an orientation error exceeding [`STATIONARY_ALIGN_ANG_RAD`] on pitch, roll,
/// or yaw and no player is standing on deck — allowing smooth eased `SetEntityRotation(..., true)`
/// instead of silently dropping all rotation updates forever.
pub fn boat_asleep_orientation_fallback(someone_on_deck: bool, cur_rot: Vec3, want_rot: Vec3) -> bool {
    if someone_on_deck || !cur_rot.iter().chain(&want_rot).all(|c| c.is_finite()) {
        return false;
    }
    turn(cur_rot[0], want_rot[0]).abs() > STATIONARY_ALIGN_ANG_RAD
        || turn(cur_rot[1], want_rot[1]).abs() > STATIONARY_ALIGN_ANG_RAD
        || turn(cur_rot[2], want_rot[2]).abs() > STATIONARY_ALIGN_ANG_RAD
}

/// Smooth physics+visual alignment step for stopped/empty vehicles (cars, bikes, boats) whose
/// handbrake or sleeping rigid body stalled off-target, locking both visual mesh and physics
/// collider (`SetEntityCoordsNoOffset` + `SetEntityRotation(..., bUpdatePhysics = true)`) into
/// agreement between players without anchoring boats to ground or disturbing deck passengers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StationaryAlignStep {
    pub pos: Option<Vec3>,
    pub rot: Option<Vec3>,
}

#[allow(clippy::too_many_arguments)]
pub fn stationary_align_pose(
    kind: VehicleKind,
    owner_vel: Vec3,
    cur_vel: Vec3,
    here: Vec3,
    want_pos: Vec3,
    cur_rot: Vec3,
    want_rot: Vec3,
    local_inside: bool,
    someone_on_deck: bool,
    dt_s: f32,
) -> Option<StationaryAlignStep> {
    if local_inside || someone_on_deck || kind == VehicleKind::Air {
        return None;
    }
    if !here.iter().chain(&want_pos).chain(&cur_rot).chain(&want_rot).all(|c| c.is_finite()) {
        return None;
    }
    let owner_speed = if owner_vel[0].is_finite() && owner_vel[1].is_finite() {
        owner_vel[0].hypot(owner_vel[1])
    } else {
        return None;
    };
    if owner_speed >= PARKED_SPEED_MS {
        return None;
    }
    let cur_speed = if cur_vel[0].is_finite() && cur_vel[1].is_finite() {
        cur_vel[0].hypot(cur_vel[1])
    } else {
        0.0
    };
    if cur_speed >= STATIONARY_PROXY_MAX_SPEED_MS {
        return None;
    }
    let dx = want_pos[0] - here[0];
    let dy = want_pos[1] - here[1];
    let dz = want_pos[2] - here[2];
    let gap_xy = dx.hypot(dy);
    let gap_3d = (dx * dx + dy * dy + dz * dz).sqrt();
    if gap_3d > STATIONARY_ALIGN_MAX_GAP_M {
        return None;
    }
    let dt = if dt_s.is_finite() { dt_s.clamp(0.004, 0.10) } else { DEFAULT_DT_S };
    let alpha = (1.0 - (-6.0 * dt).exp()).clamp(0.05, 0.35);
    let (dp, dr, dh) = (turn(cur_rot[0], want_rot[0]), turn(cur_rot[1], want_rot[1]), turn(cur_rot[2], want_rot[2]));

    match kind {
        VehicleKind::Ground | VehicleKind::Bike => {
            // Cars/bikes preserve local road Z & slope pitch/roll so wheels never sink or float.
            let pos = if gap_xy > STATIONARY_ALIGN_MIN_GAP_M && dz.abs() < CAR_GROUND_DZ_M {
                let next_z = if dz.abs() < SUSPENSION_BLEND_DZ_M { here[2] } else { here[2] + dz * alpha };
                Some([here[0] + dx * alpha, here[1] + dy * alpha, next_z])
            } else {
                None
            };
            let rot = if dh.abs() > STATIONARY_ALIGN_ANG_RAD {
                let next_h = (cur_rot[2] + dh * alpha).rem_euclid(std::f32::consts::TAU);
                Some(preserve_slope_rotation(cur_rot, want_rot, next_h, dt))
            } else {
                None
            };
            if pos.is_some() || rot.is_some() {
                Some(StationaryAlignStep { pos, rot })
            } else {
                None
            }
        }
        VehicleKind::Boat => {
            // Floating boats align full 3D hull pose (pitch, roll, yaw) and Z beyond wave tolerance
            // without ever grounding or anchoring to seabed.
            let need_z = dz.abs() > PARKED_BOAT_FREE_DZ_M;
            let pos = if gap_xy > STATIONARY_ALIGN_MIN_GAP_M || need_z {
                let next_z = if need_z { here[2] + dz * alpha } else { here[2] };
                Some([here[0] + dx * alpha, here[1] + dy * alpha, next_z])
            } else {
                None
            };
            let rot = if dp.abs() > STATIONARY_ALIGN_ANG_RAD
                || dr.abs() > STATIONARY_ALIGN_ANG_RAD
                || dh.abs() > STATIONARY_ALIGN_ANG_RAD
            {
                let next_h = (cur_rot[2] + dh * alpha).rem_euclid(std::f32::consts::TAU);
                Some([cur_rot[0] + dp * alpha, cur_rot[1] + dr * alpha, next_h])
            } else {
                None
            };
            if pos.is_some() || rot.is_some() {
                Some(StationaryAlignStep { pos, rot })
            } else {
                None
            }
        }
        VehicleKind::Air => None,
    }
}

/// Grace window (ms) ignoring stale IPC `VehicleSlot.owner_id` echoes right after a
/// reliable `VehicleOwnerChanged` handoff so ownership never bounces back on the same tick.
pub const OWNERSHIP_HANDOFF_GRACE_MS: f64 = 600.0;

/// Smooth coordinate glide from `here` towards `want` while frozen for collision streaming.
pub fn glide_pos(here: Vec3, want: Vec3) -> Vec3 {
    if !here.iter().all(|c| c.is_finite()) || far(here, want) > GLIDE_SNAP_M {
        return want;
    }
    let a = GLIDE_INTERP_ALPHA;
    [here[0] + (want[0] - here[0]) * a, here[1] + (want[1] - here[1]) * a, here[2] + (want[2] - here[2]) * a]
}

/// How far off a proxy may be when stationary before it is put in place.
pub fn warp_limit(local_inside: bool) -> f32 {
    if local_inside { PASSENGER_WARP_M } else { CAR_WARP_M }
}

/// Speed-aware warp threshold: minimum `24.0 m` when stationary/slow, scaling
/// smoothly up to `55.0 m` at high speed (`25+ m/s`), and [`PASSENGER_WARP_M`]
/// while the local player rides inside.
pub fn warp_limit_for_speed(local_inside: bool, speed: f32) -> f32 {
    if local_inside {
        PASSENGER_WARP_M
    } else {
        let s = if speed.is_finite() { speed.max(0.0) } else { 0.0 };
        let t = (s / CAR_WARP_FULL_SPEED_MS).clamp(0.0, 1.0);
        let u = t * (2.0 - t);
        CAR_WARP_M + (CAR_WARP_HIGH_SPEED_M - CAR_WARP_M) * u
    }
}

/// Sustained-divergence hysteresis guard preventing transient cornering or
/// jitter spikes from triggering jarring hard-teleport warps.
///
/// Requires `gap > limit` continuously for at least [`WARP_HYSTERESIS_MS`]
/// (`400 ms`), unless `gap > WARP_INSTANT_M` (`85 m` cross-map teleport).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WarpWatch {
    diverged_since: Option<f64>,
}

impl WarpWatch {
    pub fn reset(&mut self) {
        self.diverged_since = None;
    }

    pub fn should_warp(&mut self, gap: f32, limit: f32, now_ms: f64) -> bool {
        if !gap.is_finite() || !limit.is_finite() {
            self.diverged_since = None;
            return true;
        }
        let instant_ceiling = WARP_INSTANT_M.max(limit);
        if gap > instant_ceiling {
            self.diverged_since = None;
            return true;
        }
        if gap > limit {
            let since = *self.diverged_since.get_or_insert(now_ms);
            if now_ms - since >= WARP_HYSTERESIS_MS {
                self.diverged_since = None;
                return true;
            }
            false
        } else {
            self.diverged_since = None;
            false
        }
    }
}

/// Position error (m) compared against [`warp_limit_for_speed`].
///
/// Wheeled vehicles (`Ground`, `Bike`) measure horizontal XY distance whenever
/// the height gap is within [`WHEELED_WARP_DZ_M`], so road hills and gentle
/// elevation differences never trigger a snap warp.
pub fn warp_error(kind: VehicleKind, here: Vec3, want: Vec3) -> f32 {
    if kind.on_wheels() && (here[2] - want[2]).abs() < WHEELED_WARP_DZ_M {
        (here[0] - want[0]).hypot(here[1] - want[1])
    } else {
        far(here, want)
    }
}

/// Someone on foot (`on_foot`: positions) within [`LANE_HALF_M`] of `at` (and [`LANE_DZ_M`] in height).
pub fn someone_at(at: Vec3, radius: f32, on_foot: &[Vec3]) -> bool {
    on_foot.iter().any(|c| (c[0] - at[0]).hypot(c[1] - at[1]) <= radius && (c[2] - at[2]).abs() < LANE_DZ_M)
}

/// Whether someone on foot stands in the way of a vehicle at `at` about to
/// be pushed at `push` (the push, not its velocity now: that is zero while it
/// stands for someone): in its lane from past the bonnet to where it gets in
/// the next [`LOOKAHEAD_S`].
pub fn someone_ahead(push: Vec3, at: Vec3, on_foot: &[Vec3]) -> bool {
    let speed = push[0].hypot(push[1]);
    if speed < 0.5 || on_foot.is_empty() {
        return false;
    }
    let (dx, dy) = (push[0] / speed, push[1] / speed);
    let reach = (speed * LOOKAHEAD_S).clamp(LOOKAHEAD_MIN_M, LOOKAHEAD_MAX_M);
    let steps = (reach / 2.0).ceil() as i32;
    (0..=steps).any(|i| {
        let d = BONNET_M + reach * i as f32 / steps as f32;
        someone_at([at[0] + dx * d, at[1] + dy * d, at[2]], LANE_HALF_M, on_foot)
    })
}

/// What a proxy does about the local player's entry animation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boarding {
    /// Full solid collision and normal steering (never disabled merely for standing near).
    Solid,
    /// Local player is actively getting into this vehicle (`IS_PED_GETTING_INTO_A_VEHICLE`
    /// && `GET_VEHICLE_PED_IS_ENTERING == vid`): hold the proxy still.
    /// `disable_collision` is `true` ONLY for non-`Boat` vehicles when the local player
    /// is not standing on deck or roof (`local_pos.z <= veh_pos.z + DECK_HEIGHT_OFFSET_M`).
    Entering { disable_collision: bool },
}

pub fn boarding(kind: VehicleKind, entering: bool, local_pos: Option<Vec3>, veh_pos: Vec3) -> Boarding {
    if !entering {
        return Boarding::Solid;
    }
    let on_deck_or_roof = local_pos.is_some_and(|p| p[2] > veh_pos[2] + DECK_HEIGHT_OFFSET_M);
    Boarding::Entering { disable_collision: kind != VehicleKind::Boat && !on_deck_or_roof }
}

/// Whether vehicle `vid` must stay in the world: the local player sits in it,
/// is getting into it, or stands within [`PRESERVE_NEAR_M`] of it.
pub fn should_preserve_vehicle(vid: Entity, local_vehicle: Option<Entity>, entering: Option<Entity>, apart: Option<f32>) -> bool {
    local_vehicle == Some(vid) || entering == Some(vid) || apart.is_some_and(|d| d < PRESERVE_NEAR_M)
}

/// Whether a freshly had proxy may be put on its wheels once
/// (`SET_VEHICLE_ON_GROUND_PROPERLY`): wheeled, made here (never adopted),
/// and never one the local player sits in or gets into.
/// A new proxy on already-loaded ground is set on its wheels only below this speed (m/s):
/// a moving car keeps the pose its owner sent.
pub const SETTLE_GROUND_MAX_SPEED_MS: f32 = 1.5;

pub fn may_ground(kind: VehicleKind, adopted: bool, local_inside: bool) -> bool {
    kind.on_wheels() && !adopted && !local_inside
}

/// How a proxy moves under the collision gate this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollisionMode {
    /// Just made: frozen while the ground under it streams in.
    SpawnHold,
    /// The ground under it unloaded: frozen and glided by coordinates.
    RuntimeHold,
    /// Ground loaded: physics on, steering as usual.
    Drive,
}

/// What [`CollisionGate::step`] asks for this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollisionStep {
    /// First tick for this entity: `SET_ENTITY_LOAD_COLLISION_FLAG(vid, true)`.
    pub set_load_flag: bool,
    /// `REQUEST_COLLISION_AT_COORD(target)` this tick.
    pub request_collision: bool,
    /// `FREEZE_ENTITY_POSITION(vid, ..)` when `Some`.
    pub set_frozen: Option<bool>,
    /// The spawn wait just ended: put a wheeled proxy on its wheels once.
    pub ground_now: bool,
    /// `true` on the tick a spawn wait released because [`COLLISION_TIMEOUT_MS`] elapsed before ground loaded.
    pub timed_out: bool,
    pub mode: CollisionMode,
}

/// The zero-clipping collision gate of one proxy.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CollisionGate {
    entity: Option<Entity>,
    ready: bool,
    frozen: bool,
    load_flag_set: bool,
    wait_since: Option<f64>,
}

impl CollisionGate {
    /// Match the engine freeze applied before the first steering tick.
    pub fn traffic_spawn(vid: Entity, frozen: bool) -> Self {
        Self { entity: Some(vid), frozen, ..Self::default() }
    }

    /// Pre-settled gate for an adopted street vehicle whose surrounding ground
    /// collision is already loaded: enters [`CollisionMode::Drive`] immediately
    /// without freezing or re-grounding the car while still arming
    /// `SET_ENTITY_LOAD_COLLISION_FLAG` on its first tick.
    pub fn adopted_settled(vid: Entity) -> CollisionGate {
        CollisionGate {
            entity: Some(vid),
            ready: true,
            frozen: false,
            load_flag_set: false,
            wait_since: None,
        }
    }

    /// Traffic has no local driver to release on timeout. Retry the request without
    /// ever giving gravity one frame on an unloaded road. Preserve the shared-car policy.
    pub fn step_traffic(&mut self, vid: Entity, loaded: bool, needs_road: bool, now: f64) -> CollisionStep {
        let was_frozen = self.entity == Some(vid) && self.frozen;
        let mut step = self.step(vid, loaded, needs_road, now);
        if step.timed_out {
            self.ready = false;
            self.wait_since = Some(now);
            self.frozen = true;
            step.mode = CollisionMode::SpawnHold;
            step.set_frozen = (!was_frozen).then_some(true);
            step.ground_now = false;
        }
        step
    }

    /// `loaded`: `HAS_COLLISION_LOADED_AROUND_ENTITY(vid)`; `allow_freeze`:
    /// false while the local player sits in or gets into it.
    pub fn step(&mut self, vid: Entity, loaded: bool, allow_freeze: bool, now: f64) -> CollisionStep {
        let fresh = self.entity != Some(vid);
        if fresh {
            *self = CollisionGate { entity: Some(vid), ..CollisionGate::default() };
        }
        let set_load_flag = !self.load_flag_set;
        self.load_flag_set = true;
        if !allow_freeze {
            self.ready = true;
            self.wait_since = None;
            let set_frozen = self.frozen.then_some(false);
            self.frozen = false;
            return CollisionStep { set_load_flag, request_collision: set_load_flag || !loaded, set_frozen, ground_now: false, timed_out: false, mode: CollisionMode::Drive };
        }
        if !self.ready {
            let since = *self.wait_since.get_or_insert(now);
            let expired = now - since >= COLLISION_TIMEOUT_MS;
            if loaded || expired {
                self.ready = true;
                self.wait_since = None;
                let set_frozen = self.frozen.then_some(false);
                self.frozen = false;
                return CollisionStep {
                    set_load_flag,
                    request_collision: set_load_flag || !loaded,
                    set_frozen,
                    ground_now: true,
                    timed_out: !loaded && expired,
                    mode: CollisionMode::Drive,
                };
            }
            let set_frozen = (!self.frozen).then_some(true);
            self.frozen = true;
            return CollisionStep { set_load_flag, request_collision: true, set_frozen, ground_now: false, timed_out: false, mode: CollisionMode::SpawnHold };
        }
        if !loaded {
            let set_frozen = (!self.frozen).then_some(true);
            self.frozen = true;
            return CollisionStep { set_load_flag, request_collision: true, set_frozen, ground_now: false, timed_out: false, mode: CollisionMode::RuntimeHold };
        }
        let set_frozen = self.frozen.then_some(false);
        self.frozen = false;
        CollisionStep { set_load_flag, request_collision: false, set_frozen, ground_now: false, timed_out: false, mode: CollisionMode::Drive }
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen
    }
}

/// Uninterrupted focus slice (ms) given to one waiting vehicle's ground-collision
/// request before rotating to another waiting vehicle. Because build 1.0.2.1's
/// `RequestCollisionAtCoord` writes to a single global engine slot, issuing more
/// than one request per tick overwrites earlier vehicles and starves them until
/// the 3 s collision-gate timeout.
pub const COLLISION_SLICE_MS: f64 = 150.0;

/// Single-slot per-tick scheduler for `RequestCollisionAtCoord` shared across
/// Phase 2 proxies and Phase 4 mirrored vehicles (zero allocations).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CollisionRequestScheduler {
    active_key: Option<u64>,
    active_since_ms: f64,
    local_pos: Option<Vec3>,
    now_ms: f64,
    active_pos: Option<Vec3>,
    nearest: Option<(u64, Vec3, f32)>,
    other_nearest: Option<(u64, Vec3, f32)>,
}

impl CollisionRequestScheduler {
    pub fn begin_tick(&mut self, local_pos: Option<Vec3>, now_ms: f64) {
        self.local_pos = local_pos;
        self.now_ms = now_ms;
        self.active_pos = None;
        self.nearest = None;
        self.other_nearest = None;
    }

    pub fn consider(&mut self, key: u64, pos: Vec3) {
        if !pos.iter().all(|c| c.is_finite()) {
            return;
        }
        let d2 = match self.local_pos {
            Some(lp) => {
                let dx = pos[0] - lp[0];
                let dy = pos[1] - lp[1];
                let dz = pos[2] - lp[2];
                dx * dx + dy * dy + dz * dz
            }
            None => 0.0,
        };
        if self.active_key == Some(key) {
            self.active_pos = Some(pos);
        } else if self.other_nearest.is_none_or(|(_, _, best)| d2 < best) {
            self.other_nearest = Some((key, pos, d2));
        }
        if self.nearest.is_none_or(|(_, _, best)| d2 < best) {
            self.nearest = Some((key, pos, d2));
        }
    }

    /// Selects at most ONE coordinate to pass to `RequestCollisionAtCoord` this tick.
    pub fn finish_tick(&mut self) -> Option<Vec3> {
        if let Some(pos) = self.active_pos
            && (self.now_ms - self.active_since_ms < COLLISION_SLICE_MS || self.other_nearest.is_none())
        {
            return Some(pos);
        }
        if let Some((k, pos, _)) = self.other_nearest {
            self.active_key = Some(k);
            self.active_since_ms = self.now_ms;
            return Some(pos);
        }
        if let Some((k, pos, _)) = self.nearest {
            self.active_key = Some(k);
            self.active_since_ms = self.now_ms;
            return Some(pos);
        }
        self.active_key = None;
        None
    }
}

/// Asks for control while the local player drives a proxy: at once, then
/// every [`CONTROL_RETRY_MS`] until ownership arrives.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ControlAsk {
    asked: Option<(u32, f64)>,
}

impl ControlAsk {
    /// `driving_proxy`: the net id of the proxy the local player drives now.
    pub fn due(&mut self, driving_proxy: Option<u32>, now: f64) -> Option<u32> {
        let Some(net_id) = driving_proxy else {
            self.asked = None;
            return None;
        };
        match self.asked {
            Some((id, at)) if id == net_id && now - at < CONTROL_RETRY_MS => None,
            _ => {
                self.asked = Some((net_id, now));
                Some(net_id)
            }
        }
    }
}

/// Tags for vehicles the local player drives that have no network id yet.
/// A tag carries the local player's id in its top byte, so the server's
/// echo of another client's registration never matches one of ours.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Registrar {
    next_tag: u32,
    /// (tag, the vehicle here, its model, when sent).
    pending: Vec<(u32, Entity, u64, f64)>,
}

impl Registrar {
    /// The tag to register `vid` (of `model`) with now, if one is due (never
    /// more often than [`REGISTER_RETRY_MS`] for the same vehicle).
    pub fn due(&mut self, local_id: u8, vid: Entity, model: u64, now: f64) -> Option<u32> {
        self.pending.retain(|p| now - p.3 < 4.0 * REGISTER_RETRY_MS);
        if let Some(p) = self.pending.iter_mut().find(|p| p.1 == vid) {
            if now - p.3 < REGISTER_RETRY_MS {
                return None;
            }
            p.3 = now;
            return Some(p.0);
        }
        self.next_tag = (self.next_tag.wrapping_add(1) & 0x00ff_ffff).max(1);
        let tag = (u32::from(local_id) << 24) | self.next_tag;
        self.pending.push((tag, vid, model, now));
        Some(tag)
    }

    /// The vehicle registered with `tag` (once).
    pub fn take(&mut self, tag: u32) -> Option<(Entity, u64)> {
        let i = self.pending.iter().position(|p| p.0 == tag && tag != 0)?;
        let p = self.pending.remove(i);
        Some((p.1, p.2))
    }

    pub fn clear(&mut self) {
        self.pending.clear();
    }
}

/// What [`Car`] needs of the title.
pub trait CarWorld {
    fn model_valid(&mut self, model: u64) -> bool;
    /// Whether the model may be requested now (global cap, pool room).
    fn request_model(&mut self, model: u64) -> bool;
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
    /// A proxy now: nothing may carry it off.
    fn keep(&mut self, id: Entity);
    /// The world's again: unfrozen, no handbrake left on.
    fn let_go(&mut self, id: Entity);
    fn destroy(&mut self, record: usize, id: Entity);
}

/// A proxy's vehicle here.
#[derive(Debug, Clone, PartialEq)]
pub enum Car {
    None,
    Loading { model: u64, since: f64 },
    Asked { model: u64, since: f64, at: Vec3, before: Vec<usize> },
    /// `adopted`: a vehicle of the world taken over (never destroyed, only let go).
    Here { model: u64, entity: usize, id: Entity, adopted: bool },
    /// `late`: where a request that timed out was made: if its vehicle shows
    /// up after all, it is taken, not left behind as a duplicate.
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

    pub fn record(&self) -> Option<usize> {
        match *self {
            Car::Here { entity, .. } if entity >= 0x1_0000 => Some(entity),
            _ => None,
        }
    }

    pub fn adopted(&self) -> bool {
        matches!(self, Car::Here { adopted: true, .. })
    }

    /// A vehicle asked of the title and not yet taken (model and where): the
    /// vehicle that shows up there must be left for this car to adopt.
    pub fn pending_ask(&self) -> Option<(u64, Vec3)> {
        match self {
            Car::Asked { model, at, .. } => Some((*model, *at)),
            Car::Failed { model, late: Some((at, _)), .. } => Some((*model, *at)),
            _ => None,
        }
    }

    /// One step towards having a vehicle of `model` at `at`; the vehicle once here.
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
                if w.request_model(model) {
                    *self = Car::Loading { model, since: now };
                }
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
                    // The live vehicle holds its own streaming reference.
                    w.release_model(model);
                    *self = Car::Here { model, entity, id, adopted: false };
                    return Some(id);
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
                    *self = Car::None;
                    return None;
                }
                Some(id)
            }
            Car::Failed { until, late, .. } => {
                if let Some((at, before)) = late
                    && let Some((entity, id)) = new_vehicle(w, model, *at, before)
                {
                    w.keep(id);
                    *self = Car::Here { model, entity, id, adopted: false };
                    return Some(id);
                }
                if now >= *until {
                    *self = Car::None;
                }
                None
            }
        }
    }

    /// Takes `id` (an empty vehicle of `model` already in the world) as the proxy.
    pub fn adopt(&mut self, w: &mut impl CarWorld, model: u64, record: usize, id: Entity) {
        if self.here() == Some(id) {
            return;
        }
        self.drop_in(w);
        w.keep(id);
        *self = Car::Here { model, entity: record, id, adopted: true };
    }

    /// Done with it: let go to the world when `preserve`, else [`Car::drop_in`].
    pub fn release(&mut self, w: &mut impl CarWorld, preserve: bool) {
        if preserve { self.detach(w) } else { self.drop_in(w) }
    }

    /// Lets go of the vehicle without taking it out of the world.
    pub fn detach(&mut self, w: &mut impl CarWorld) {
        match *self {
            Car::Here { id, .. } => {
                if w.exists(id) {
                    w.let_go(id);
                }
                *self = Car::None;
            }
            _ => self.drop_in(w),
        }
    }

    /// Takes the vehicle out of the world (an adopted one is only let go).
    pub fn drop_in(&mut self, w: &mut impl CarWorld) {
        match *self {
            Car::Here { entity, id, adopted, .. } => {
                if w.exists(id) {
                    if adopted {
                        w.let_go(id);
                    } else {
                        w.destroy(entity, id);
                    }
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

/// Whether an unbound street vehicle (`net_id == 0`, `model != 0`) that the
/// local player is actively entering (`trying_seat` from
/// `GET_SEAT_PED_IS_TRYING_TO_ENTER`) should be pre-registered immediately on
/// the first door-grab frame.
pub fn should_preregister_entering(net_id: u32, model: u64, trying_seat: i32) -> bool {
    net_id == 0 && model != 0 && trying_seat == i32::from(DRIVER_SEAT_INDEX)
}

/// Whether an unbound vehicle entity the local player sits in or is actively
/// entering matches an incoming shared vehicle slot closely enough to bind in
/// place without spawning a duplicate proxy.
pub fn matches_local_bind(net_id: u32, local_model: u64, local_pos: Vec3, slot_model: u64, slot_pos: Vec3) -> bool {
    net_id == 0
        && local_model != 0
        && local_model == slot_model
        && local_pos.iter().all(|c| c.is_finite())
        && slot_pos.iter().all(|c| c.is_finite())
        && far(local_pos, slot_pos) < LOCAL_BIND_WITHIN_M
}

/// A vehicle of the world near a proxy's place.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Nearby {
    pub record: usize,
    pub id: Entity,
    pub model: u64,
    pub at: Vec3,
    /// Nobody at the wheel, and not bound to another shared vehicle.
    pub free: bool,
    /// Unbound to any shared vehicle and not used/entered by the local player.
    pub unbound: bool,
    /// Non-player ambient NPC driver currently in `DRIVER_SEAT`, if any.
    pub npc_driver: Option<Entity>,
    /// Current horizontal XY speed (m/s) when `npc_driver` is `Some`.
    pub planar_speed: f32,
}

impl Nearby {
    pub const fn empty(record: usize, id: Entity, model: u64, at: Vec3, free: bool) -> Nearby {
        Nearby {
            record,
            id,
            model,
            at,
            free,
            unbound: free,
            npc_driver: None,
            planar_speed: 0.0,
        }
    }

    pub const fn with_npc(record: usize, id: Entity, model: u64, at: Vec3, unbound: bool, driver: Entity, planar_speed: f32) -> Nearby {
        Nearby {
            record,
            id,
            model,
            at,
            free: false,
            unbound,
            npc_driver: Some(driver),
            planar_speed,
        }
    }
}

/// Returns `true` when an existing world vehicle is healthy enough to adopt as a live proxy
/// (rejects dead, burning, or destroyed wrecks).
pub fn is_adoptable_health(dead: bool, engine_hp: Option<f32>) -> bool {
    !dead && engine_hp.is_none_or(|hp| hp.is_finite() && hp > ADOPT_MIN_ENGINE_HP)
}

/// An open-world mirrored vehicle candidate considered for in-place shared promotion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MirrorCandidate {
    pub record: usize,
    pub id: Entity,
    pub model: u64,
    pub at: Vec3,
    pub alive: bool,
}

/// Unified adoption winner chosen between live open-world mirrors and nearby street vehicles.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AdoptionPick {
    Mirror { record: usize, id: Entity, dist: f32 },
    Street(Nearby),
}

/// Chooses the single closest eligible alive vehicle to adopt for a shared proxy slot:
/// - Both open-world mirrors and street vehicles are strictly bounded by [`adopt_within`]
///   (`12 m` ground/bike, `24 m` boat/air — never grabbing an unrelated car `17+ m` away).
/// - Compares the nearest alive mirror against [`adoptable`] street vehicles by true 3D distance
///   so a vehicle just removed from `mirror_vehs` by `PopDespawn(PROMOTED_SHARED)` sitting at
///   `~0 m` always beats a different remaining mirror car parked farther down the block.
pub fn select_proxy_adoption(
    mirrors: &[MirrorCandidate],
    near: &[Nearby],
    model: u64,
    at: Vec3,
    kind: VehicleKind,
) -> Option<AdoptionPick> {
    let max_r = adopt_within(kind);
    let best_mirror = mirrors
        .iter()
        .filter(|m| m.alive && m.model == model && m.at.iter().all(|c| c.is_finite()))
        .map(|m| (far(m.at, at), *m))
        .filter(|(d, _)| d.is_finite() && *d < max_r)
        .min_by(|a, b| a.0.total_cmp(&b.0));
    let best_street = adoptable(near, model, at, kind).map(|n| (far(n.at, at), n));
    match (best_mirror, best_street) {
        (Some((dm, m)), Some((ds, n))) => {
            if ds + ADOPT_MIRROR_TIE_MARGIN_M < dm {
                Some(AdoptionPick::Street(n))
            } else {
                Some(AdoptionPick::Mirror { record: m.record, id: m.id, dist: dm })
            }
        }
        (Some((dm, m)), None) => Some(AdoptionPick::Mirror { record: m.record, id: m.id, dist: dm }),
        (None, Some((_, n))) => Some(AdoptionPick::Street(n)),
        (None, None) => None,
    }
}

/// Tracks shared vehicle `net_id`s that just disappeared locally and emitted `VehicleDespawn`
/// so `run_proxies` on the same tick does not read the stale IPC `VehicleSlot` snapshot and
/// re-adopt a different nearby street car as a ghost owned vehicle.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecentDespawns {
    entries: Vec<(u32, f64)>,
}

impl RecentDespawns {
    pub fn record(&mut self, net_id: u32, now: f64) {
        if net_id == 0 {
            return;
        }
        if let Some(e) = self.entries.iter_mut().find(|e| e.0 == net_id) {
            e.1 = now;
        } else {
            self.entries.push((net_id, now));
        }
    }

    /// Drops entries once the server's `VehicleSlot` table no longer lists `net_id` (so future
    /// recycled `net_id`s work immediately) or after [`RECENT_DESPAWN_GUARD_MS`].
    pub fn prune(&mut self, slot_still_active: impl Fn(u32) -> bool, now: f64) {
        self.entries
            .retain(|&(id, at)| slot_still_active(id) && now - at < RECENT_DESPAWN_GUARD_MS);
    }

    pub fn contains(&self, net_id: u32) -> bool {
        net_id != 0 && self.entries.iter().any(|&(id, _)| id == net_id)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Selects a world vehicle of `model` near `at` to adopt in place:
/// 1. Prefers the nearest empty unbound vehicle within [`adopt_within`] of `at`.
/// 2. Falls back to the nearest parked or moving (`< 15 m/s`) unbound ambient
///    NPC-driven vehicle within [`adopt_npc_within`] (`8 m` on the road) of `at` so
///    street carjacks/entries adopt the existing car instead of duplicating it.
pub fn adoptable(near: &[Nearby], model: u64, at: Vec3, kind: VehicleKind) -> Option<Nearby> {
    let empty = near
        .iter()
        .filter(|n| n.free && n.model == model && far(n.at, at) < adopt_within(kind))
        .min_by(|a, b| far(a.at, at).total_cmp(&far(b.at, at)))
        .copied();
    if empty.is_some() {
        return empty;
    }
    near.iter()
        .filter(|n| {
            n.unbound
                && n.npc_driver.is_some()
                && n.model == model
                && n.planar_speed.is_finite()
                && n.planar_speed < ADOPT_NPC_MAX_SPEED_MS
                && far(n.at, at) <= adopt_npc_within(kind)
        })
        .min_by(|a, b| far(a.at, at).total_cmp(&far(b.at, at)))
        .copied()
}

/// What to do about a stand-in that should sit in a seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatFix {
    Fine,
    /// Seat it again (`teleport`: beside the vehicle first).
    Reseat { teleport: bool },
    /// The local player or another stand-in sits there.
    Blocked,
}

/// `occupant`: who the game says sits in the seat; `me`: the stand-in;
/// `protected`: the local player and the other stand-ins; `apart`: the
/// stand-in's distance to the vehicle.
pub fn seat_fix(occupant: Option<Entity>, me: Entity, protected: &[Entity], apart: Option<f32>) -> SeatFix {
    let teleport = apart.is_none_or(|d| d > SEAT_TELEPORT_M);
    match occupant {
        Some(o) if o == me => SeatFix::Fine,
        Some(o) if protected.contains(&o) => SeatFix::Blocked,
        _ => SeatFix::Reseat { teleport },
    }
}

/// The driver seat as the title numbers seats.
pub const DRIVER_SEAT_INDEX: i8 = -1;
/// Passenger seats searched at most (beyond any real vehicle).
pub const MAX_PASSENGER_SEATS: i32 = 8;
/// After redirecting the local player to a free seat (or cancelling an entry),
/// the same fix is not ordered again for this long (ms): the new task is taking.
pub const ENTER_FIX_DEBOUNCE_MS: f64 = 1_200.0;

/// Who sits in one seat, as the anti-carjack logic sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatHolder {
    Empty,
    /// The ped being placed itself.
    Itself,
    /// The local player or a teammate's stand-in (never pulled out).
    Teammate,
    /// Anyone else (a story NPC, traffic).
    Other,
}

/// The seat a teammate's stand-in takes: its player's reported seat, or, when
/// that seat holds the local player (or another teammate), the first free
/// passenger seat; `None` when none is free (it waits on foot). Never a jack.
pub fn stand_in_seat(wanted: i8, holder: impl Fn(i8) -> SeatHolder, max_passengers: i32) -> Option<i8> {
    if holder(wanted) != SeatHolder::Teammate {
        return Some(wanted);
    }
    (0..max_passengers.clamp(0, MAX_PASSENGER_SEATS))
        .map(|s| s as i8)
        .find(|s| matches!(holder(*s), SeatHolder::Empty | SeatHolder::Itself))
}

/// What to do about the local player's vehicle entry this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnterFix {
    Nothing,
    /// Re-order the entry to this free passenger seat (normal entry flags, no jack).
    Redirect { seat: i8 },
    /// No free passenger seat: cancel the entry (never pull a teammate out).
    Cancel,
}

/// Zero friendly carjacking: the local player pressing Enter at a vehicle a
/// teammate drives (or sits in at the targeted seat) is sent to the first free
/// passenger seat instead, or the entry is cancelled.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EnterGuard {
    last: Option<(Entity, EnterFix, f64)>,
}

impl EnterGuard {
    /// `entering`: the vehicle the local player is getting into (`None` when not);
    /// `trying_seat`: `GET_SEAT_PED_IS_TRYING_TO_ENTER` (anything below `-1` counts as the driver's);
    /// `holder`: who sits in a seat now; `claimed`: a teammate's own report claims that seat.
    pub fn step(
        &mut self,
        entering: Option<Entity>,
        trying_seat: i32,
        holder: impl Fn(i8) -> SeatHolder,
        claimed: impl Fn(i8) -> bool,
        max_passengers: i32,
        now: f64,
    ) -> EnterFix {
        let Some(vid) = entering else {
            self.last = None;
            return EnterFix::Nothing;
        };
        // Sentinel values below `-2` ("any seat"), such as `-3` ("not actively entering a seat"),
        // must NEVER be remapped to DRIVER_SEAT: doing so re-triggers the guard right after
        // seating into passenger seat 0 (bumping cars to rear seat 1 and looping Cancel on bikes).
        if trying_seat < -2 {
            return EnterFix::Nothing;
        }
        let seat = if trying_seat <= i32::from(DRIVER_SEAT_INDEX) { DRIVER_SEAT_INDEX } else { trying_seat.min(i32::from(i8::MAX)) as i8 };
        let capped_max = max_passengers.clamp(0, MAX_PASSENGER_SEATS);
        if holder(seat) == SeatHolder::Itself || (0..capped_max).any(|s| holder(s as i8) == SeatHolder::Itself) {
            return EnterFix::Nothing;
        }
        let teammate_there = |s: i8| holder(s) == SeatHolder::Teammate || claimed(s);
        if !teammate_there(seat) {
            return EnterFix::Nothing;
        }
        let fix = (0..capped_max)
            .map(|s| s as i8)
            .find(|s| holder(*s) == SeatHolder::Empty && !claimed(*s))
            .map_or(EnterFix::Cancel, |seat| EnterFix::Redirect { seat });
        if let Some((v, f, at)) = self.last
            && v == vid
            && f == fix
            && now - at < ENTER_FIX_DEBOUNCE_MS
        {
            return EnterFix::Nothing;
        }
        self.last = Some((vid, fix, now));
        fix
    }
}

/// Task timeout (ms) passed to `TASK_ENTER_VEHICLE` for animated local passenger boarding.
pub const PASSENGER_BOARD_TASK_TIMEOUT_MS: i32 = 8_000;
/// Movement blend speed passed to `TASK_ENTER_VEHICLE` (`2.0` = brisk jog to passenger door).
pub const PASSENGER_BOARD_MOVE_BLEND: f32 = 2.0;
/// Grace window (ms) for `TASK_ENTER_VEHICLE` to flip `IS_PED_GETTING_INTO_A_VEHICLE` to `true`
/// before falling back to direct `SET_PED_INTO_VEHICLE` (when the player has not walked away).
pub const PASSENGER_BOARD_GRACE_MS: f64 = 550.0;
/// Brief settle window (ms) after an active `TASK_ENTER_VEHICLE` stops reporting `getting_in`
/// before treating the attempt as cancelled by player input.
pub const PASSENGER_BOARD_ABORT_SETTLE_MS: f64 = 250.0;
/// Hard timeout (ms) for an obstructed animated boarding attempt before seating directly.
pub const PASSENGER_BOARD_TIMEOUT_MS: f64 = 5_500.0;
/// Grace window (ms) after exiting or cancelling before clearing `STAND_IN_NO_JACK_FLAG` (`3`)
/// on stand-ins so the next Enter tap initiates frame-0 detection again.
pub const PASSENGER_EXIT_GRACE_MS: f64 = 1_000.0;
/// Maximum distance from the vehicle (m) to keep an animated passenger boarding attempt alive
/// (covers the title's ~10-12 m Enter-key run-up radius).
pub const PASSENGER_BOARD_MAX_DIST_M: f32 = 14.0;
/// Maximum distance from the vehicle (m) to execute direct-seat fallback.
pub const PASSENGER_FALLBACK_MAX_DIST_M: f32 = 5.5;
/// If the player moved farther than this (m) from where they pressed Enter without
/// `IS_PED_GETTING_INTO_A_VEHICLE` ever engaging, treat it as walking away and cancel.
pub const PASSENGER_WALKED_AWAY_M: f32 = 1.25;

/// Per-tick observation fed into [`PassengerBoardGuard::step`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PassengerBoardObs {
    /// Vehicle the local player currently rides as a passenger (`seat >= 0`) alongside a teammate.
    pub seated_passenger_with_teammate: Option<Entity>,
    /// Whether `IS_PED_GETTING_INTO_A_VEHICLE(me)` is currently true.
    pub me_getting_in: bool,
    /// Current local player world coordinates.
    pub me_pos: Option<Vec3>,
    /// Current world coordinates of the targeted boarding vehicle (`None` if vanished/not boarding).
    pub target_veh_pos: Option<Vec3>,
    /// Whether the targeted passenger seat is still empty/available (or already holds `me`).
    pub target_seat_free: bool,
}

/// Action emitted by [`PassengerBoardGuard`] for the script-thread caller to execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassengerBoardAction {
    None,
    /// Set `STAND_IN_NO_JACK_FLAG = true` on all stand-ins first, then
    /// `ClearPedTasksImmediately(me)` + `TaskEnterVehicle(me, vid, timeout, seat, blend, 1)`.
    StartTask { vid: Entity, seat: i8 },
    /// `TaskEnterVehicle` did not start or timed out while the player stood beside the vehicle:
    /// `ClearPedTasksImmediately(me)` + `SetPedIntoVehicle(me, vid, seat)` (with `Flag 3` held).
    SeatFallback { vid: Entity, seat: i8 },
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
enum PassengerBoardState {
    #[default]
    Idle,
    Boarding {
        vid: Entity,
        seat: i8,
        started_ms: f64,
        start_pos: Option<Vec3>,
        seen_getting_in: bool,
        not_getting_in_since: Option<f64>,
        fallback_used: bool,
    },
    Seated {
        vid: Entity,
    },
    ExitGrace {
        until_ms: f64,
    },
}

/// Coordinates animated local passenger boarding into teammate-driven vehicles with dynamic
/// `CPED_CONFIG_FLAG_DontDragMeOutCar` (`3`) management:
/// - `Idle`: `want_no_jack() == false` so single-player Enter still triggers frame-0 detection
///   on cars, bikes, boats, and aircraft.
/// - `Boarding`: `want_no_jack() == true` immediately on frame 0; plays native `TASK_ENTER_VEHICLE`
///   to the free passenger seat, with an automatic `SET_PED_INTO_VEHICLE` fallback if the engine
///   rejects or obstructs the entry while the player remains beside the vehicle.
/// - `Seated`: holds `want_no_jack() == true` for the entire shared ride, eliminating the 3.17 s
///   `CTaskInVehicleSeatShuffle` jack loop while leaving native passenger exit untouched.
/// - `ExitGrace`: holds `want_no_jack() == true` for [`PASSENGER_EXIT_GRACE_MS`] after exit or
///   cancel before returning to `Idle`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PassengerBoardGuard {
    state: PassengerBoardState,
}

impl PassengerBoardGuard {
    /// Whether live stand-ins should hold `STAND_IN_NO_JACK_FLAG` (`3`) = `true` right now.
    pub fn want_no_jack(&self) -> bool {
        !matches!(self.state, PassengerBoardState::Idle)
    }

    /// Active `(vehicle, seat)` while animated local passenger boarding is in progress.
    pub fn boarding_target(&self) -> Option<(Entity, i8)> {
        match self.state {
            PassengerBoardState::Boarding { vid, seat, .. } => Some((vid, seat)),
            _ => None,
        }
    }

    /// Active vehicle being boarded as a local passenger (held steady by proxy steering).
    pub fn boarding_veh(&self) -> Option<Entity> {
        self.boarding_target().map(|(vid, _)| vid)
    }

    /// Resets immediately to `Idle` (used on mute/downed/cleanup).
    pub fn reset(&mut self) {
        self.state = PassengerBoardState::Idle;
    }

    /// Begins animated local passenger boarding into `(vid, seat)` on frame 0.
    pub fn start_boarding(&mut self, vid: Entity, seat: i8, me_pos: Option<Vec3>, now: f64) -> PassengerBoardAction {
        self.state = PassengerBoardState::Boarding {
            vid,
            seat,
            started_ms: now,
            start_pos: me_pos,
            seen_getting_in: false,
            not_getting_in_since: None,
            fallback_used: false,
        };
        PassengerBoardAction::StartTask { vid, seat }
    }

    /// Holds `want_no_jack() == true` briefly after cancelling a full-vehicle entry (e.g., 1-seater).
    pub fn hold_cancel(&mut self, now: f64) {
        if !matches!(self.state, PassengerBoardState::Seated { .. }) {
            self.state = PassengerBoardState::ExitGrace { until_ms: now + PASSENGER_EXIT_GRACE_MS };
        }
    }

    /// Advances the state machine one tick.
    pub fn step(&mut self, obs: PassengerBoardObs, now: f64) -> PassengerBoardAction {
        if let Some(vid) = obs.seated_passenger_with_teammate {
            self.state = PassengerBoardState::Seated { vid };
            return PassengerBoardAction::None;
        }
        match self.state {
            PassengerBoardState::Idle => PassengerBoardAction::None,
            PassengerBoardState::Seated { .. } => {
                self.state = PassengerBoardState::ExitGrace { until_ms: now + PASSENGER_EXIT_GRACE_MS };
                PassengerBoardAction::None
            }
            PassengerBoardState::ExitGrace { until_ms } => {
                if now >= until_ms {
                    self.state = PassengerBoardState::Idle;
                }
                PassengerBoardAction::None
            }
            PassengerBoardState::Boarding {
                vid,
                seat,
                started_ms,
                start_pos,
                mut seen_getting_in,
                mut not_getting_in_since,
                mut fallback_used,
            } => {
                let dist = obs.me_pos.zip(obs.target_veh_pos).map(|(a, b)| far(a, b));
                if obs.target_veh_pos.is_none() || !obs.target_seat_free || dist.is_none_or(|d| d > PASSENGER_BOARD_MAX_DIST_M) {
                    self.state = PassengerBoardState::ExitGrace { until_ms: now + PASSENGER_EXIT_GRACE_MS };
                    return PassengerBoardAction::None;
                }
                if obs.me_getting_in {
                    seen_getting_in = true;
                    not_getting_in_since = None;
                }
                let elapsed = now - started_ms;
                let walked_away = start_pos.zip(obs.me_pos).is_some_and(|(s, p)| far(s, p) > PASSENGER_WALKED_AWAY_M);
                let mut action = PassengerBoardAction::None;
                let mut cancel = false;

                if !obs.me_getting_in {
                    if !seen_getting_in {
                        if elapsed >= PASSENGER_BOARD_GRACE_MS {
                            if !fallback_used && !walked_away && dist.is_some_and(|d| d <= PASSENGER_FALLBACK_MAX_DIST_M) {
                                fallback_used = true;
                                action = PassengerBoardAction::SeatFallback { vid, seat };
                            } else if (fallback_used && elapsed >= PASSENGER_BOARD_GRACE_MS + 450.0)
                                || walked_away
                                || dist.is_none_or(|d| d > PASSENGER_FALLBACK_MAX_DIST_M)
                            {
                                cancel = true;
                            }
                        }
                    } else {
                        let since = *not_getting_in_since.get_or_insert(now);
                        if now - since >= PASSENGER_BOARD_ABORT_SETTLE_MS {
                            cancel = true;
                        }
                    }
                } else if elapsed >= PASSENGER_BOARD_TIMEOUT_MS {
                    if !fallback_used && dist.is_some_and(|d| d <= PASSENGER_FALLBACK_MAX_DIST_M) {
                        fallback_used = true;
                        action = PassengerBoardAction::SeatFallback { vid, seat };
                    } else {
                        cancel = true;
                    }
                }

                if cancel {
                    self.state = PassengerBoardState::ExitGrace { until_ms: now + PASSENGER_EXIT_GRACE_MS };
                } else {
                    self.state = PassengerBoardState::Boarding {
                        vid,
                        seat,
                        started_ms,
                        start_pos,
                        seen_getting_in,
                        not_getting_in_since,
                        fallback_used,
                    };
                }
                action
            }
        }
    }
}

/// Build `1.0.2.1` PE `.rdata`-verified vehicle light hashes (`GetVehicleLightOn`).
pub const LIGHT_HASH_HEADLIGHTS: u32 = 0xc6a2_c4f2;
pub const LIGHT_HASH_HIGH_BEAMS: u32 = 0xe3a0_bac9;
pub const LIGHT_HASH_INDICATOR_LEFT: u32 = 0xe91d_4563;
pub const LIGHT_HASH_INDICATOR_RIGHT: u32 = 0xf9c8_d7fc;

/// Periodic re-verification cadence (ms) for active remote vehicle lights so the engine's
/// day/night auto-headlight logic does not drift away from the owner's explicit state.
pub const LIGHT_VERIFY_MS: f64 = 2_000.0;
/// Duration (ms) passed to `PlayVehicleHornForDuration` on each rising edge / sustained refresh.
pub const HORN_PLAY_MS: i32 = 600;
/// Refresh cadence (ms) while `vflag::HORN` stays held (`< HORN_PLAY_MS` for gap-free audio).
pub const HORN_REFRESH_MS: f64 = 400.0;

/// Native vehicle visual state writes planned for one tick by [`VehicleVisualSync`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VehicleVisualPlan {
    /// `Some(1)` = Off, `Some(2)` = On for `SetVehicleHeadlightState(veh, mode, 0, 0)`.
    pub headlight_mode: Option<i32>,
    /// `SetVehicleFullbeam(veh, on)`.
    pub fullbeam: Option<bool>,
    /// `SetVehicleIndicatorLights(veh, true, on)`.
    pub indicator_left: Option<bool>,
    /// `SetVehicleIndicatorLights(veh, false, on)`.
    pub indicator_right: Option<bool>,
    /// `SetVehicleBurnout(veh, on)` — emitted ONLY when `verified_wheeled` is true (fail closed).
    pub burnout: Option<bool>,
    /// `PlayVehicleHornForDuration(veh, ms)` on rising edge or sustained hold refresh.
    pub horn_play_ms: Option<i32>,
    /// `StopVehicleHorn(veh)` on falling edge.
    pub horn_stop: bool,
}

impl VehicleVisualPlan {
    pub const fn is_empty(self) -> bool {
        self.headlight_mode.is_none()
            && self.fullbeam.is_none()
            && self.indicator_left.is_none()
            && self.indicator_right.is_none()
            && self.burnout.is_none()
            && self.horn_play_ms.is_none()
            && !self.horn_stop
    }
}

/// Edge-cached & periodic re-verified visual sync controller for shared vehicle proxies
/// and mirrored street vehicles (headlights, high beams, left/right/hazard indicators,
/// horn audio pulse/stop, and wheeled-only burnout).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VehicleVisualSync {
    headlight_mode: Option<i32>,
    fullbeam: Option<bool>,
    indicator_left: Option<bool>,
    indicator_right: Option<bool>,
    burnout: Option<bool>,
    horn_active: bool,
    last_horn_ms: f64,
    last_light_verify_ms: f64,
}

impl Default for VehicleVisualSync {
    fn default() -> Self {
        Self {
            headlight_mode: None,
            fullbeam: None,
            indicator_left: None,
            indicator_right: None,
            burnout: None,
            horn_active: false,
            last_horn_ms: f64::MIN,
            last_light_verify_ms: f64::MIN,
        }
    }
}

impl VehicleVisualSync {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// True if this controller ever asserted `SetVehicleBurnout(true)` on the current entity.
    pub const fn burnout_asserted(&self) -> bool {
        matches!(self.burnout, Some(true))
    }

    /// Computes minimal native visual writes for `flags` at `now_ms`.
    ///
    /// - Never emits `burnout` when `!verified_wheeled` (protects against unchecked `FUN_144a9ed00`).
    /// - Re-verifies headlights & active light flags every [`LIGHT_VERIFY_MS`] when running or lit,
    ///   while staying completely silent on dark parked cars (`0` native calls/tick after init).
    pub fn step(&mut self, flags: u16, verified_wheeled: bool, now_ms: f64) -> VehicleVisualPlan {
        let mut plan = VehicleVisualPlan::default();
        let want_lights = flags & vflag::LIGHTS_ON != 0;
        let want_fullbeam = want_lights && (flags & vflag::HIGH_BEAMS != 0);
        let want_ind_l = flags & vflag::INDICATOR_LEFT != 0;
        let want_ind_r = flags & vflag::INDICATOR_RIGHT != 0;
        let want_engine = flags & (vflag::ENGINE_ON | vflag::SIRENS) != 0;
        let want_burnout = verified_wheeled && (flags & vflag::BURNOUT != 0);
        let want_horn = flags & vflag::HORN != 0;
        let want_hl_mode = if want_lights { 2 } else { 1 };

        let verify_due = now_ms.is_finite()
            && (now_ms - self.last_light_verify_ms >= LIGHT_VERIFY_MS)
            && (want_engine || want_lights || want_fullbeam || want_ind_l || want_ind_r);

        if self.headlight_mode != Some(want_hl_mode) || verify_due {
            plan.headlight_mode = Some(want_hl_mode);
            self.headlight_mode = Some(want_hl_mode);
        }
        if self.fullbeam.map_or(want_fullbeam, |prev| prev != want_fullbeam) || (verify_due && want_fullbeam) {
            plan.fullbeam = Some(want_fullbeam);
            self.fullbeam = Some(want_fullbeam);
        }
        if self.indicator_left.map_or(want_ind_l, |prev| prev != want_ind_l) || (verify_due && want_ind_l) {
            plan.indicator_left = Some(want_ind_l);
            self.indicator_left = Some(want_ind_l);
        }
        if self.indicator_right.map_or(want_ind_r, |prev| prev != want_ind_r) || (verify_due && want_ind_r) {
            plan.indicator_right = Some(want_ind_r);
            self.indicator_right = Some(want_ind_r);
        }
        if verify_due || (self.last_light_verify_ms == f64::MIN && now_ms.is_finite()) {
            self.last_light_verify_ms = now_ms;
        }

        if verified_wheeled {
            if self.burnout.map_or(want_burnout, |prev| prev != want_burnout) {
                plan.burnout = Some(want_burnout);
                self.burnout = Some(want_burnout);
            }
        } else {
            self.burnout = None;
        }

        if want_horn {
            if !self.horn_active || !now_ms.is_finite() || (now_ms - self.last_horn_ms >= HORN_REFRESH_MS) {
                plan.horn_play_ms = Some(HORN_PLAY_MS);
                self.horn_active = true;
                if now_ms.is_finite() {
                    self.last_horn_ms = now_ms;
                }
            }
        } else if self.horn_active {
            plan.horn_stop = true;
            self.horn_active = false;
            self.last_horn_ms = f64::MIN;
        }

        plan
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steering_follows_the_owner_without_slingshot_or_sinking() {
        // On the road, on its wheels: smooth exponential damping toward owner vel + progressive pull,
        // converging cleanly to owner speed + elastic delta cap without single-frame velocity bangs.
        let (_, cap_10m) = elastic_pull_and_cap(10.0);
        let mut vel = [0.0, 0.0, -0.3];
        let s0 = steer(VehicleKind::Ground, [10.0, 0.0, 0.0], [5.0, 0.0, 0.0], [0.0, 0.0, 0.0], vel, true);
        assert!(!s0.handbrake);
        let expected_first = (5.0 + cap_10m) * VEL_DAMP_ALPHA;
        assert!((s0.velocity[0] - expected_first).abs() < 1e-3, "damped first tick: {:?}", s0.velocity);
        // Vertical speed is its own on the road, floored so a spike never jams it through.
        assert_eq!(s0.velocity[2], -0.3);
        for _ in 0..30 {
            let s = steer(VehicleKind::Ground, [10.0, 0.0, 0.0], [5.0, 0.0, 0.0], [0.0, 0.0, 0.0], vel, true);
            vel = s.velocity;
        }
        assert!((vel[0] - (5.0 + cap_10m)).abs() < 1e-2, "converges to owner speed + catch-up: {vel:?}");
        let s = steer(VehicleKind::Ground, [1.0, 0.0, 0.0], [5.0, 0.0, 0.0], [0.0, 0.0, 0.0], [0.0, 0.0, -9.0], true);
        assert_eq!(s.velocity[2], GROUND_VZ_MIN);
        // Inside the micro-jitter deadband (< CAR_POS_DEADBAND_M), no extra pull is added.
        let s_dead = steer(VehicleKind::Ground, [0.15, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0, 0.0, 0.0], [10.0, 0.0, 0.0], true);
        assert!((s_dead.velocity[0] - 10.0).abs() < 1e-4, "deadband suppresses jitter pull: {:?}", s_dead.velocity);
        // The owner stands: the proxy stands on its handbrake.
        let s = steer(VehicleKind::Bike, [0.3, 0.0, 0.0], [0.1, 0.0, 0.0], [0.0, 0.0, 0.0], [2.0, 0.0, 0.0], true);
        assert!(s.handbrake);
        assert_eq!((s.velocity[0], s.velocity[1]), (0.0, 0.0));
        // Off the ground (a jump), the height is pulled.
        let s = steer(VehicleKind::Ground, [0.0, 0.0, 5.0], [0.0, 3.0, 0.0], [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], false);
        assert!(s.velocity[2] > 0.0);
        // A boat keeps to its own height pull; an aircraft follows all three axes.
        let s = steer(VehicleKind::Air, [0.0, 0.0, 100.0], [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], [0.0; 3], false);
        assert_eq!(s.velocity[2], AIR_VZ_MAX);
    }

    #[test]
    fn steer_yaw_quantization_and_speed_scaled_warp_limits_behave_smoothly() {
        assert_eq!(quantize_steer(1.0), 127);
        assert_eq!(quantize_steer(-1.0), -127);
        assert_eq!(quantize_steer(0.0), 0);
        assert!((dequantize_steer(quantize_steer(0.5)) - 0.5).abs() < 0.01);
        assert!((dequantize_steer(quantize_steer(-0.75)) + 0.75).abs() < 0.01);
        assert_eq!(quantize_yaw_rate(1.5), 1500);
        assert_eq!(quantize_yaw_rate(-2.25), -2250);
        assert_eq!(quantize_yaw_rate(f32::NAN), 0);
        // Warp limit relaxes at highway speed and when local player is riding inside.
        assert!(warp_limit_for_speed(false, 0.0) <= CAR_WARP_M);
        assert!(warp_limit_for_speed(false, 40.0) > warp_limit_for_speed(false, 0.0));
        assert!(warp_limit_for_speed(true, 10.0) >= PASSENGER_WARP_M);
    }

    #[test]
    fn motorcycle_wheelies_stoppies_and_leans_stay_grounded_and_glide_in_3d() {
        let deg = std::f32::consts::PI / 180.0;
        // A 35 degree wheelie: front wheel up (not all wheels down), 0.35 m off: still grounded.
        assert!(is_wheeled_grounded(VehicleKind::Bike, false, 10.0, 10.35, [35.0 * deg, 0.0, 1.0], 0.4));
        // A 30 degree cornering lean and a stoppie.
        assert!(is_wheeled_grounded(VehicleKind::Bike, false, 10.0, 10.1, [0.0, 30.0 * deg, 1.0], 0.0));
        assert!(is_wheeled_grounded(VehicleKind::Bike, false, 10.0, 9.8, [-25.0 * deg, 5.0 * deg, 1.0], -0.5));
        // A car at the same tilt is not (rollover / jump), nor a bike truly in the air.
        assert!(!is_wheeled_grounded(VehicleKind::Ground, false, 10.0, 10.35, [35.0 * deg, 0.0, 1.0], 0.4));
        assert!(!is_wheeled_grounded(VehicleKind::Bike, false, 10.0, 12.0, [35.0 * deg, 0.0, 1.0], 0.4));
        assert!(!is_wheeled_grounded(VehicleKind::Bike, false, 10.0, 10.3, [80.0 * deg, 0.0, 1.0], 0.0));
        assert!(!is_wheeled_grounded(VehicleKind::Bike, false, 10.0, 10.3, [10.0 * deg, 0.0, 1.0], 6.0));

        // Rotation during the wheelie: the full 3D rotation eases (never a heading-only write).
        let dt = 1.0 / 60.0;
        let ease = 1.0 - (-BIKE_ROT_RATE * dt).exp();
        let current = [0.0, 0.0, 1.0];
        let want = [35.0 * deg, 0.0, 1.0];
        for plan in [
            rotation_plan_with_dynamics(VehicleKind::Bike, false, current, want, [8.0, 0.0, 0.0], 0.0, dt),
            rotation_plan_with_dynamics(VehicleKind::Bike, true, current, want, [8.0, 0.0, 0.0], 0.0, dt),
            rotation_plan(VehicleKind::Bike, false, current, want),
        ] {
            match plan {
                RotationPlan::Full(r) => {
                    assert!((r[0] - 35.0 * deg * ease).abs() < 1e-4, "{r:?}");
                    assert!(r[1].abs() < 1e-6 && (r[2] - 1.0).abs() < 1e-6, "{r:?}");
                }
                other => panic!("{other:?}"),
            }
        }
        // A 30 degree lean below the old 18 degree snap is kept (never flattened by a heading write).
        match rotation_plan_with_dynamics(VehicleKind::Bike, false, [0.0, 10.0 * deg, 1.0], [0.0, 30.0 * deg, 1.2], [8.0, 0.0, 0.0], 0.0, dt) {
            RotationPlan::Full(r) => {
                assert!(r[1] > 10.0 * deg && r[1] < 30.0 * deg, "{r:?}");
                assert!(r[2] > 1.0 && r[2] < 1.2, "{r:?}");
            }
            other => panic!("{other:?}"),
        }
        // Everything within 1.5 degrees: left alone. Converges, frame-rate independent.
        assert_eq!(bike_rotation([0.01, 0.01, 1.0], [0.0, 0.0, 1.01], dt), RotationPlan::Nothing);
        let mut cur = [0.0, 0.0, 1.0];
        for _ in 0..60 {
            if let RotationPlan::Full(r) = bike_rotation(cur, [35.0 * deg, 20.0 * deg, 1.5], dt) {
                cur = r;
            }
        }
        assert!((cur[0] - 35.0 * deg).abs() < 1.5 * deg && (cur[1] - 20.0 * deg).abs() < 1.5 * deg && (cur[2] - 1.5).abs() < 1.5 * deg, "{cur:?}");
        // Ground vehicles keep the suspension-friendly heading-only rule.
        assert!(matches!(
            rotation_plan_with_dynamics(VehicleKind::Ground, false, [0.0, 0.0, 1.0], [0.0, 0.0, 1.4], [8.0, 0.0, 0.0], 0.0, dt),
            RotationPlan::Heading(_)
        ));
        // Normal grounded bike riding within YAW_DEADBAND_RAD leaves fork pitch & corner lean 100% free.
        assert_eq!(
            rotation_plan_with_dynamics(VehicleKind::Bike, false, [0.06, -0.10, 1.0], [0.0, 0.0, 1.05], [10.0, 0.0, 0.0], 0.0, dt),
            RotationPlan::Nothing
        );
        // When grounded bike heading diverges past deadband without a stunt, live pitch/roll stay untouched.
        match rotation_plan_with_dynamics(VehicleKind::Bike, false, [0.07, -0.12, 1.0], [0.0, 0.0, 1.35], [10.0, 0.0, 0.0], 0.0, dt) {
            RotationPlan::Full(r) => {
                assert!((r[0] - 0.07).abs() < 1e-6 && (r[1] + 0.12).abs() < 1e-6 && r[2] > 1.0 && r[2] < 1.35, "{r:?}");
            }
            other => panic!("expected pitch/roll-preserving Full on grounded bike heading ease, got {other:?}"),
        }
    }

    #[test]
    fn pitch_and_roll_stay_with_the_suspension_on_wheels() {
        // Small tilt differences on the road: only the heading eases.
        match rotation_plan(VehicleKind::Ground, false, [0.05, -0.05, 1.0], [0.0, 0.0, 1.4]) {
            RotationPlan::Heading(h) => assert!((h - (1.0 + 0.4 * YAW_EASE)).abs() < 1e-4, "{h}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(rotation_plan(VehicleKind::Ground, false, [0.0, 0.0, 1.0], [0.1, 0.1, 1.01]), RotationPlan::Nothing);
        // A rollover (roll off by > 15 degrees) or a jump: the whole rotation.
        assert_eq!(rotation_plan(VehicleKind::Ground, false, [0.0, 0.0, 1.0], [0.0, 0.5, 1.0]), RotationPlan::Full([0.0, 0.5, 1.0]));
        assert_eq!(rotation_plan(VehicleKind::Bike, true, [0.0, 0.0, 1.0], [0.1, 0.0, 1.0]), RotationPlan::Full([0.1, 0.0, 1.0]));
        // Heading crosses north the short way.
        match rotation_plan(VehicleKind::Ground, false, [0.0, 0.0, 6.2], [0.0, 0.0, 0.2]) {
            RotationPlan::Heading(h) => assert!(!(0.3..6.1).contains(&h), "{h}"),
            other => panic!("{other:?}"),
        }
        // A boat eases all three.
        assert!(matches!(rotation_plan(VehicleKind::Boat, false, [0.0; 3], [0.2, 0.2, 1.0]), RotationPlan::Full(_)));
    }

    #[test]
    fn a_proxy_stops_for_someone_ahead_but_not_beside_or_behind() {
        let at = [0.0, 0.0, 0.0];
        let push = [0.0, 10.0, 0.0];
        assert!(someone_ahead(push, at, &[[0.5, 7.0, 0.0]]), "in the lane ahead");
        assert!(!someone_ahead(push, at, &[[5.0, 7.0, 0.0]]), "beside the lane");
        assert!(!someone_ahead(push, at, &[[0.0, -6.0, 0.0]]), "behind");
        assert!(!someone_ahead(push, at, &[[0.0, 7.0, 8.0]]), "on a bridge above");
        assert!(!someone_ahead([0.1, 0.1, 0.0], at, &[[0.0, 4.0, 0.0]]), "standing still");
        assert!(!someone_ahead(push, at, &[]));
        // Faster reaches farther (but at most LOOKAHEAD_MAX_M past the bonnet).
        assert!(someone_ahead([0.0, 15.0, 0.0], at, &[[0.0, 14.0, 0.0]]));
        assert!(!someone_ahead([0.0, 15.0, 0.0], at, &[[0.0, BONNET_M + LOOKAHEAD_MAX_M + 3.0, 0.0]]));
    }

    #[test]
    fn traffic_never_drives_on_unloaded_mesh_even_after_multiple_timeouts() {
        let mut gate = CollisionGate::default();
        let id = [1, 2];
        assert_eq!(gate.step_traffic(id, false, true, 0.0).set_frozen, Some(true));
        for n in 1..=3 {
            let step = gate.step_traffic(id, false, true, n as f64 * COLLISION_TIMEOUT_MS);
            assert!(step.timed_out && step.request_collision && gate.is_frozen());
            assert!(!step.ground_now && step.set_frozen.is_none());
            assert!(matches!(step.mode, CollisionMode::SpawnHold));
        }
        let ready = gate.step_traffic(id, true, true, 10_000.0);
        assert!(ready.ground_now && ready.set_frozen == Some(false));
        assert!(!gate.step_traffic(id, true, true, 10_020.0).ground_now);
        assert!(matches!(gate.step_traffic(id, false, true, 10_040.0).mode, CollisionMode::RuntimeHold));
        assert_eq!(gate.step_traffic(id, false, false, 10_060.0).set_frozen, Some(false));
    }

    #[test]
    fn the_collision_gate_holds_new_proxies_and_never_freezes_under_the_player() {
        let mut g = CollisionGate::default();
        let v = [1, 1];
        let s = g.step(v, false, true, 0.0);
        assert!(s.set_load_flag && s.request_collision);
        assert_eq!((s.set_frozen, s.mode), (Some(true), CollisionMode::SpawnHold));
        let s = g.step(v, false, true, 1_000.0);
        assert_eq!((s.set_frozen, s.mode), (None, CollisionMode::SpawnHold));
        // The ground loaded: unfrozen and grounded once.
        let s = g.step(v, true, true, 1_500.0);
        assert_eq!((s.set_frozen, s.ground_now, s.mode), (Some(false), true, CollisionMode::Drive));
        let s = g.step(v, true, true, 1_600.0);
        assert!(!s.ground_now && s.set_frozen.is_none());
        // The ground unloads at runtime: frozen and glided.
        let s = g.step(v, false, true, 2_000.0);
        assert_eq!((s.set_frozen, s.mode), (Some(true), CollisionMode::RuntimeHold));
        // The local player gets in: unfrozen at once, steered (never frozen under them).
        let s = g.step(v, false, false, 2_100.0);
        assert_eq!((s.set_frozen, s.mode), (Some(false), CollisionMode::Drive));
        // Timeout: a new proxy whose ground never loads is let go after 3 s.
        let mut g = CollisionGate::default();
        g.step([2, 2], false, true, 0.0);
        let s = g.step([2, 2], false, true, COLLISION_TIMEOUT_MS);
        assert!(s.ground_now && s.set_frozen == Some(false));
        assert!(may_ground(VehicleKind::Ground, false, false));
        assert!(!may_ground(VehicleKind::Boat, false, false), "only wheeled kinds are grounded");
        assert!(!may_ground(VehicleKind::Ground, true, false), "never an adopted one");
        assert!(!may_ground(VehicleKind::Bike, false, true), "never under the player");
    }

    #[test]
    fn handoff_registration_and_boarding_rules() {
        let mut ask = ControlAsk::default();
        assert_eq!(ask.due(Some(7), 0.0), Some(7));
        assert_eq!(ask.due(Some(7), 100.0), None);
        assert_eq!(ask.due(Some(7), CONTROL_RETRY_MS + 1.0), Some(7));
        assert_eq!(ask.due(None, 900.0), None);
        assert_eq!(ask.due(Some(7), 950.0), Some(7), "asked at once after getting back in");
        let mut r = Registrar::default();
        let t = r.due(2, [5, 5], 0xabc, 0.0).unwrap();
        assert_eq!(t >> 24, 2, "the local player's id in the top byte");
        assert_eq!(r.due(2, [5, 5], 0xabc, 100.0), None);
        assert_eq!(r.due(2, [5, 5], 0xabc, REGISTER_RETRY_MS + 1.0), Some(t), "the same tag again");
        assert_eq!(r.take((1 << 24) | (t & 0x00ff_ffff)), None, "another player's echo never matches");
        assert_eq!(r.take(t), Some(([5, 5], 0xabc)));
        assert_eq!(r.take(t), None);
        assert_eq!(role(2, 2), Role::Owner);
        assert_eq!(role(1, 2), Role::Proxy);
        assert_eq!(role(0, 0), Role::Proxy);
        // Solid collisions: standing near a car/boat NEVER disables collision!
        assert_eq!(boarding(VehicleKind::Ground, false, Some([1.0, 0.0, 5.0]), [0.0, 0.0, 5.0]), Boarding::Solid);
        assert_eq!(boarding(VehicleKind::Boat, false, Some([1.0, 0.0, 5.8]), [0.0, 0.0, 5.0]), Boarding::Solid);
        // Entering a boat NEVER disables collision (keeps hull & deck 100% solid).
        assert_eq!(
            boarding(VehicleKind::Boat, true, Some([1.0, 0.0, 5.0]), [0.0, 0.0, 5.0]),
            Boarding::Entering { disable_collision: false }
        );
        // Standing on a car roof / truck bed (> veh.z + 0.35 m) NEVER disables collision.
        assert_eq!(
            boarding(VehicleKind::Ground, true, Some([0.0, 0.0, 5.5]), [0.0, 0.0, 5.0]),
            Boarding::Entering { disable_collision: false }
        );
        // Actively opening a car door at ground level disables collision for this frame only.
        assert_eq!(
            boarding(VehicleKind::Ground, true, Some([1.5, 0.0, 5.2]), [0.0, 0.0, 5.0]),
            Boarding::Entering { disable_collision: true }
        );
        assert!(should_preserve_vehicle([1, 1], Some([1, 1]), None, None));
        assert!(should_preserve_vehicle([1, 1], None, Some([1, 1]), None));
        assert!(should_preserve_vehicle([1, 1], None, None, Some(2.0)));
        assert!(!should_preserve_vehicle([1, 1], Some([2, 2]), None, Some(30.0)));
        assert_eq!(warp_limit(true), PASSENGER_WARP_M);
        assert!(warp_limit(false) >= 18.0);
        // Wheeled vehicles use XY distance on road hills (never warping over a 3 m slope).
        let hill_err = warp_error(VehicleKind::Ground, [0.0, 0.0, 10.0], [3.0, 4.0, 13.5]);
        assert!((hill_err - 5.0).abs() < 1e-4, "wheeled hill error should be XY only: {hill_err}");
        // Huge vertical gap (> WHEELED_WARP_DZ_M) still counts in 3D so cliff/roof teleports snap.
        assert!(warp_error(VehicleKind::Ground, [0.0, 0.0, 0.0], [0.0, 0.0, 30.0]) > warp_limit(false));
        // Aircraft always compare full 3D distance.
        assert!((warp_error(VehicleKind::Air, [0.0, 0.0, 0.0], [3.0, 4.0, 12.0]) - 13.0).abs() < 1e-4);
        assert_eq!(glide_pos([0.0; 3], [10.0, 0.0, 0.0]), [3.5, 0.0, 0.0]);
        assert_eq!(glide_pos([0.0; 3], [100.0, 0.0, 0.0]), [100.0, 0.0, 0.0]);
        assert_eq!(seat_fix(Some([3, 3]), [3, 3], &[], Some(1.0)), SeatFix::Fine);
        assert_eq!(seat_fix(Some([9, 9]), [3, 3], &[[9, 9]], Some(1.0)), SeatFix::Blocked);
        assert_eq!(seat_fix(None, [3, 3], &[], Some(10.0)), SeatFix::Reseat { teleport: true });
    }

    /// A pretend world: vehicles appear a tick after they are asked for.
    #[derive(Default)]
    struct World {
        vehicles: Vec<(usize, u64, Vec3, bool)>,
        asked: Vec<(u64, Vec3)>,
        loaded: bool,
        requests: u32,
        releases: u32,
        destroyed: Vec<usize>,
        let_go: Vec<Entity>,
    }

    impl CarWorld for World {
        fn model_valid(&mut self, model: u64) -> bool {
            model != 0xbad
        }
        fn request_model(&mut self, _: u64) -> bool {
            self.requests += 1;
            true
        }
        fn model_loaded(&mut self, _: u64) -> bool {
            self.loaded
        }
        fn release_model(&mut self, _: u64) {
            self.releases += 1;
        }
        fn vehicles(&mut self) -> Vec<usize> {
            let new = std::mem::take(&mut self.asked);
            for (i, (model, at)) in new.into_iter().enumerate() {
                self.vehicles.push((0x1000 + i + self.vehicles.len(), model, at, true));
            }
            self.vehicles.iter().filter(|v| v.3).map(|v| v.0).collect()
        }
        fn ask_vehicle(&mut self, model: u64, at: Vec3, _: f32) -> bool {
            self.asked.push((model, at));
            true
        }
        fn vehicle_model(&mut self, record: usize) -> Option<u64> {
            self.vehicles.iter().find(|v| v.0 == record).map(|v| v.1)
        }
        fn script_id(&mut self, record: usize) -> Option<Entity> {
            Some([record as u64, 1])
        }
        fn coords(&mut self, id: Entity) -> Option<Vec3> {
            self.vehicles.iter().find(|v| v.0 as u64 == id[0]).map(|v| v.2)
        }
        fn exists(&mut self, id: Entity) -> bool {
            self.vehicles.iter().any(|v| v.0 as u64 == id[0] && v.3)
        }
        fn keep(&mut self, _: Entity) {}
        fn let_go(&mut self, id: Entity) {
            self.let_go.push(id);
        }
        fn destroy(&mut self, record: usize, _: Entity) {
            self.destroyed.push(record);
            if let Some(v) = self.vehicles.iter_mut().find(|v| v.0 == record) {
                v.3 = false;
            }
        }
    }

    #[test]
    fn a_proxy_is_asked_for_found_and_never_left_behind() {
        let mut w = World { vehicles: vec![(0x10, 0xca5, [0.0; 3], true)], ..World::default() };
        let mut car = Car::None;
        assert_eq!(car.step(&mut w, 0xca5, [50.0, 0.0, 0.0], 0.0, 0.0), None);
        assert!(matches!(car, Car::Loading { .. }));
        w.loaded = true;
        assert_eq!(car.step(&mut w, 0xca5, [50.0, 0.0, 0.0], 0.0, 10.0), None);
        assert!(matches!(car, Car::Asked { .. }));
        // The new one (not the old one of the same model at the origin) is taken.
        let id = car.step(&mut w, 0xca5, [50.0, 0.0, 0.0], 0.0, 20.0).expect("found");
        assert_ne!(id[0], 0x10);
        assert_eq!(w.releases, 1, "model released once the vehicle exists");
        // Taken away: a made one is destroyed, an adopted one only let go.
        car.drop_in(&mut w);
        assert_eq!(w.destroyed.len(), 1);
        car.adopt(&mut w, 0xca5, 0x10, [0x10, 1]);
        assert!(car.adopted());
        car.release(&mut w, false);
        assert_eq!(w.destroyed.len(), 1, "an adopted vehicle is never destroyed");
        assert_eq!(w.let_go, vec![[0x10, 1]]);
        // A model the title does not know waits before trying again.
        let mut bad = Car::None;
        bad.step(&mut w, 0xbad, [0.0; 3], 0.0, 0.0);
        assert!(matches!(bad, Car::Failed { .. }));
        // Adoption picks the nearest free one of the model within reach.
        let near = [
            Nearby::empty(1, [1, 1], 0xca5, [5.0, 0.0, 0.0], true),
            Nearby::empty(2, [2, 2], 0xca5, [2.0, 0.0, 0.0], false),
            Nearby::empty(3, [3, 3], 0xca5, [3.0, 0.0, 0.0], true),
            Nearby::empty(4, [4, 4], 0xb1e, [1.0, 0.0, 0.0], true),
        ];
        assert_eq!(adoptable(&near, 0xca5, [0.0; 3], VehicleKind::Ground).map(|n| n.record), Some(3));
        assert_eq!(adoptable(&near, 0xca5, [40.0, 0.0, 0.0], VehicleKind::Ground), None);
    }

    #[test]
    fn sustained_hysteresis_anti_warp_and_progressive_elastic_catch_up_at_13_to_30m() {
        // 1. Speed-scaled warp threshold: 24.0 m stationary -> 55.0 m at 25+ m/s.
        assert!((warp_limit_for_speed(false, 0.0) - 24.0).abs() < 1e-4);
        let mid_limit = warp_limit_for_speed(false, 12.5);
        assert!(mid_limit > 40.0 && mid_limit < 55.0, "12.5 m/s limit: {mid_limit}");
        assert!((warp_limit_for_speed(false, 25.0) - 55.0).abs() < 1e-4);
        assert!((warp_limit_for_speed(false, 40.0) - 55.0).abs() < 1e-4);

        // 2. 13.3 m and 28.0 m cornering spikes NEVER trigger a hard warp while driving!
        let mut watch = WarpWatch::default();
        let drive_limit = warp_limit_for_speed(false, 20.0);
        for step in 0..60 {
            assert!(!watch.should_warp(13.3, drive_limit, f64::from(step) * 16.0));
            assert!(!watch.should_warp(28.0, drive_limit, f64::from(step) * 16.0));
        }

        // 3. Even above the stationary 24 m limit (e.g. 27 m spike), hysteresis suppresses
        // warping for < 380 ms, resets cleanly once elastic catch-up pulls inside the limit,
        // and only triggers when divergence persists continuously >= WARP_HYSTERESIS_MS.
        let slow_limit = warp_limit_for_speed(false, 0.0);
        assert!(!watch.should_warp(27.0, slow_limit, 1000.0));
        assert!(!watch.should_warp(27.0, slow_limit, 1250.0), "250 ms < hysteresis");
        assert!(!watch.should_warp(22.0, slow_limit, 1300.0), "recovered inside 24 m");
        // Fresh spike at 2000 ms must wait a full hysteresis window again.
        assert!(!watch.should_warp(29.0, slow_limit, 2000.0));
        assert!(!watch.should_warp(29.0, slow_limit, 2370.0), "370 ms still suppressed");
        assert!(watch.should_warp(29.0, slow_limit, 2405.0), ">= 400 ms sustained divergence warps");

        // 4. Instantaneous > 85 m cross-map teleport warps on the very first tick.
        assert!(watch.should_warp(90.0, drive_limit, 3000.0));

        // 5. Closed-loop simulation: a car moving at 20 m/s with a 13.3 m gap glides smoothly
        // back within normal tracking (< 4 m) in ~0.55 s without ever exceeding warp threshold
        // or slamming into reverse on overshoot.
        let dt = 1.0 / 60.0f32;
        let mut target_pos = [13.3f32, 0.0, 0.0];
        let target_vel = [20.0f32, 0.0, 0.0];
        let mut proxy_pos = [0.0f32, 0.0, 0.0];
        let mut proxy_vel = [20.0f32, 0.0, 0.0];
        for _ in 0..36 {
            let s = steer_with_dt(VehicleKind::Ground, target_pos, target_vel, proxy_pos, proxy_vel, true, dt);
            proxy_vel = s.velocity;
            proxy_pos[0] += proxy_vel[0] * dt;
            target_pos[0] += target_vel[0] * dt;
        }
        let rem_gap = (target_pos[0] - proxy_pos[0]).abs();
        assert!(rem_gap < 4.0, "13.3 m gap caught up into < 4 m tracking within 0.60 s: rem={rem_gap}");

        // Forward-overshoot anti-reverse guard: proxy 6 m AHEAD of a 20 m/s car slows down
        // smoothly (velocity stays positive) instead of flying backward in reverse gear.
        let s_ahead = steer_with_dt(
            VehicleKind::Ground,
            [0.0, 0.0, 0.0],
            [0.0, 20.0, 0.0],
            [0.0, 6.0, 0.0],
            [0.0, 20.0, 0.0],
            true,
            dt,
        );
        assert!(s_ahead.velocity[1] >= 3.5, "never slams into reverse while driving forward: {:?}", s_ahead.velocity);
    }

    #[test]
    fn grounded_suspension_z_velocity_is_preserved_and_blends_smoothly_beyond_45cm() {
        // Heuristic ground contact stays true when one wheel briefly unloads over a curb
        // (|dz| < 0.85 m and pitch/roll < 16 deg), but turns false on a real ramp launch.
        assert!(is_wheeled_grounded(VehicleKind::Ground, false, 10.0, 10.35, [0.05, -0.08, 1.0], 0.4));
        assert!(!is_wheeled_grounded(VehicleKind::Ground, false, 10.0, 11.4, [0.35, 0.0, 1.0], 3.5));

        // When grounded with |dz| < 0.45 m and |want_vel[2]| < 1.8 m/s, live cur_vel[2]
        // (suspension compression +0.65 m/s or rebound -0.85 m/s) is preserved 100% untouched.
        let s_comp = steer_with_dt(
            VehicleKind::Ground,
            [0.0, 5.0, 10.30],
            [0.0, 15.0, 0.4],
            [0.0, 4.8, 10.0],
            [0.0, 15.0, 0.65],
            true,
            1.0 / 60.0,
        );
        assert!((s_comp.velocity[2] - 0.65).abs() < 1e-6, "compression Z vel preserved: {}", s_comp.velocity[2]);

        let s_reb = steer_with_dt(
            VehicleKind::Ground,
            [0.0, 5.0, 9.72],
            [0.0, 15.0, -0.5],
            [0.0, 4.8, 10.0],
            [0.0, 15.0, -0.85],
            true,
            1.0 / 60.0,
        );
        assert!((s_reb.velocity[2] + 0.85).abs() < 1e-6, "rebound Z vel preserved: {}", s_reb.velocity[2]);

        // As |dz| grows from 0.45 m to 1.50 m, vertical correction blends smoothly monotonically.
        let vz_at = |dz: f32| {
            steer_with_dt(
                VehicleKind::Ground,
                [0.0, 0.0, 10.0 + dz],
                [0.0, 12.0, 0.2],
                [0.0, 0.0, 10.0],
                [0.0, 12.0, 0.0],
                true,
                1.0 / 60.0,
            )
            .velocity[2]
        };
        let v04 = vz_at(0.40);
        let v08 = vz_at(0.80);
        let v12 = vz_at(1.20);
        let v15 = vz_at(1.50);
        assert_eq!(v04, 0.0);
        assert!(v08 > 0.0 && v12 > v08 && v15 > v12, "progressive Z blend: {v04}, {v08}, {v12}, {v15}");
    }

    #[test]
    fn drift_slip_angle_counter_steer_and_dt_independent_heading_smoothing() {
        // Car travelling North (+Y at 16 m/s) with chassis pitched into a 30-degree left drift
        // (nose pointed +0.52 rad CCW / West of North -> tail kicked out to the right).
        let vel = [0.0f32, 16.0, 0.0];
        let drift_heading = 0.52f32;
        let slip = slip_angle(vel, drift_heading);
        assert!((slip - 0.52).abs() < 1e-3, "slip angle matches 30 deg tail-right slide: {slip}");
        assert!(drift_factor(vel, drift_heading, 0.9) > 0.95, "recognized as full drift");

        // Straight reverse driving (chassis North 0.0, velocity South -8 m/s) has |slip| = pi
        // and must NOT be misclassified as a forward drift.
        assert_eq!(drift_factor([0.0, -8.0, 0.0], 0.0, 0.0), 0.0);

        // Front wheels counter-steer smoothly right (negative) into a tail-right drift,
        // and low-pass filter avoids single-tick jumps.
        let b1 = smooth_steer_bias(0.0, 0, [0.0; 3], 0.45, [0.0; 3], vel, drift_heading, 0.9, 1.0 / 60.0);
        let b2 = smooth_steer_bias(b1, 0, [0.0; 3], 0.48, [0.0; 3], vel, drift_heading, 0.9, 1.0 / 60.0);
        assert!(b1 < -0.05 && b2 < b1, "front wheels smoothly counter-steer right into drift: {b1} -> {b2}");

        // Normal rolling (velocity aligned with 1.06 rad heading) within < 4.5 deg (0.06 rad = 3.4 deg)
        // and 12 deg body roll (0.21 rad < 18 deg): returns RotationPlan::Nothing so SetEntityHeading
        // is NOT hammered and suspension body roll stays free!
        let aligned_vel = [-18.0 * 1.06f32.sin(), 18.0 * 1.06f32.cos(), 0.0];
        let r_small = rotation_plan_with_dynamics(
            VehicleKind::Ground,
            false,
            [0.04, 0.21, 1.00],
            [0.0, 0.0, 1.06],
            aligned_vel,
            0.05,
            1.0 / 60.0,
        );
        assert_eq!(r_small, RotationPlan::Nothing);

        // Active drift with a 3 deg (0.052 rad) yaw delta DOES blend heading smoothly (because
        // drift deadband tightens to 1.2 deg), while STILL leaving pitch/roll untouched (`Heading`).
        let r_drift = rotation_plan_with_dynamics(
            VehicleKind::Ground,
            false,
            [0.05, -0.22, 0.468],
            [0.0, 0.0, drift_heading],
            vel,
            0.9,
            1.0 / 60.0,
        );
        match r_drift {
            RotationPlan::Heading(h) => assert!(h > 0.468 && h < drift_heading, "smooth drift yaw step: {h}"),
            other => panic!("expected Heading during grounded drift, got {other:?}"),
        }

        // Frame-rate independence: two 120 Hz steps (dt = 1/120) match one 60 Hz step (dt = 1/60) closely.
        let step_60 = match rotation_plan_with_dynamics(
            VehicleKind::Ground,
            false,
            [0.0, 0.0, 0.20],
            [0.0, 0.0, drift_heading],
            vel,
            0.9,
            1.0 / 60.0,
        ) {
            RotationPlan::Heading(h) => h,
            other => panic!("{other:?}"),
        };
        let mut h_120 = 0.20f32;
        for _ in 0..2 {
            if let RotationPlan::Heading(h) = rotation_plan_with_dynamics(
                VehicleKind::Ground,
                false,
                [0.0, 0.0, h_120],
                [0.0, 0.0, drift_heading],
                vel,
                0.9,
                1.0 / 120.0,
            ) {
                h_120 = h;
            }
        }
        assert!((step_60 - h_120).abs() < 1e-3, "dt-independent exponential yaw: 60Hz={step_60} vs 2x120Hz={h_120}");
    }
    #[test]
    fn the_local_player_is_sent_to_a_free_passenger_seat_never_jacking_a_teammate() {
        let car: Entity = [42, 1];
        let mut g = EnterGuard::default();
        // A teammate drives; passenger 0 free: redirected there (once, debounced).
        let holder = |s: i8| if s == -1 { SeatHolder::Teammate } else { SeatHolder::Empty };
        assert_eq!(g.step(Some(car), -1, holder, |_| false, 3, 0.0), EnterFix::Redirect { seat: 0 });
        assert_eq!(g.step(Some(car), -1, holder, |_| false, 3, 100.0), EnterFix::Nothing, "the new task is taking");
        // Now trying passenger 0: nothing to fix.
        assert_eq!(g.step(Some(car), 0, holder, |_| false, 3, 200.0), EnterFix::Nothing);
        // "Any seat" (-2) counts as the driver's.
        let mut g = EnterGuard::default();
        assert_eq!(g.step(Some(car), -2, holder, |_| false, 3, 0.0), EnterFix::Redirect { seat: 0 });
        // Passenger 0 taken by a teammate, 1 by a stranger, 2 free.
        let holder = |s: i8| match s {
            -1 | 0 => SeatHolder::Teammate,
            1 => SeatHolder::Other,
            _ => SeatHolder::Empty,
        };
        let mut g = EnterGuard::default();
        assert_eq!(g.step(Some(car), 0, holder, |_| false, 3, 0.0), EnterFix::Redirect { seat: 2 });
        // A teammate's own report claims passenger 2 (its stand-in is still walking up).
        let mut g = EnterGuard::default();
        assert_eq!(g.step(Some(car), -1, holder, |s| s == 2, 3, 0.0), EnterFix::Cancel);
        // A one-seat vehicle a teammate rides: cancelled, never a jack.
        let mut g = EnterGuard::default();
        assert_eq!(g.step(Some(car), -1, |s: i8| if s == -1 { SeatHolder::Teammate } else { SeatHolder::Empty }, |_| false, 0, 0.0), EnterFix::Cancel);
        assert_eq!(g.step(Some(car), -1, |s: i8| if s == -1 { SeatHolder::Teammate } else { SeatHolder::Empty }, |_| false, 0, 50.0), EnterFix::Nothing);
        // A stranger drives (a story NPC): the title's own rules.
        let mut g = EnterGuard::default();
        assert_eq!(g.step(Some(car), -1, |s: i8| if s == -1 { SeatHolder::Other } else { SeatHolder::Empty }, |_| false, 3, 0.0), EnterFix::Nothing);
        // A teammate claims the driver seat by report alone (its stand-in not seated yet).
        let mut g = EnterGuard::default();
        assert_eq!(g.step(Some(car), -1, |_| SeatHolder::Empty, |s| s == -1, 3, 0.0), EnterFix::Redirect { seat: 0 });
        // Not entering: forgotten.
        assert_eq!(g.step(None, -1, holder, |_| false, 3, 10.0), EnterFix::Nothing);
    }

    #[test]
    fn a_stand_in_never_takes_the_local_players_seat() {
        // Its player reports the driver seat, but the local player drives here: passenger 0.
        let holder = |s: i8| match s {
            -1 => SeatHolder::Teammate,
            _ => SeatHolder::Empty,
        };
        assert_eq!(stand_in_seat(-1, holder, 3), Some(0));
        // Already in its fallback seat: kept.
        let holder = |s: i8| match s {
            -1 => SeatHolder::Teammate,
            0 => SeatHolder::Itself,
            _ => SeatHolder::Empty,
        };
        assert_eq!(stand_in_seat(-1, holder, 3), Some(0));
        // Free or a stranger's seat: as reported (the seat fix decides about strangers).
        assert_eq!(stand_in_seat(1, |_| SeatHolder::Empty, 3), Some(1));
        assert_eq!(stand_in_seat(1, |_| SeatHolder::Other, 3), Some(1));
        // Nowhere free: waits on foot.
        assert_eq!(stand_in_seat(-1, |_| SeatHolder::Teammate, 1), None);
    }

    #[test]
    fn early_entering_preregistration_npc_street_adoption_and_settled_collision_gate() {
        // 1. Early entering pre-registration triggers on first door-grab frame of an unshared
        // driver seat across all vehicle classes, never on passenger seats or already-shared ids.
        assert!(should_preregister_entering(0, 0xca5, -1));
        assert!(!should_preregister_entering(7, 0xca5, -1), "already shared");
        assert!(!should_preregister_entering(0, 0, -1), "invalid model");
        assert!(!should_preregister_entering(0, 0xca5, 0), "passenger entry");

        // Door-grab binding matches unbound local ride/entering entity within 8.0 m.
        assert!(matches_local_bind(0, 0xbe1, [10.0, 20.0, 1.0], 0xbe1, [12.5, 19.0, 1.2]));
        assert!(!matches_local_bind(3, 0xbe1, [10.0, 20.0, 1.0], 0xbe1, [10.5, 20.0, 1.0]));
        assert!(!matches_local_bind(0, 0xbe1, [10.0, 20.0, 1.0], 0xca5, [10.5, 20.0, 1.0]));
        assert!(!matches_local_bind(0, 0xbe1, [10.0, 20.0, 1.0], 0xbe1, [25.0, 20.0, 1.0]));

        // 2. Street-car adoption prefers empty unbound vehicles first, then adopts a parked or
        // moving (< 15 m/s) unbound ambient NPC vehicle within 8 m, rejecting fast/far/bound ones.
        let npc: Entity = [99, 1];
        let with_empty = [
            Nearby::with_npc(10, [10, 1], 0xca5, [1.5, 0.0, 0.0], true, npc, 0.5),
            Nearby::empty(11, [11, 1], 0xca5, [6.0, 0.0, 0.0], true),
        ];
        let pick_empty = adoptable(&with_empty, 0xca5, [0.0; 3], VehicleKind::Ground).expect("empty preferred");
        assert_eq!(pick_empty.record, 11);
        assert_eq!(pick_empty.npc_driver, None);

        let npc_only = [
            Nearby::with_npc(20, [20, 1], 0xca5, [2.8, 0.0, 0.0], true, npc, 16.0), // too fast (>= 15 m/s)
            Nearby::with_npc(21, [21, 1], 0xca5, [9.0, 0.0, 0.0], true, npc, 0.0),  // too far (> 8 m)
            Nearby::with_npc(22, [22, 1], 0xca5, [1.2, 0.0, 0.0], false, npc, 0.0), // bound/local
            Nearby::with_npc(23, [23, 1], 0xca5, [2.4, 0.0, 0.0], true, npc, 1.2),  // eligible slow street car!
        ];
        let pick_npc = adoptable(&npc_only, 0xca5, [0.0; 3], VehicleKind::Ground).expect("slow NPC street car adopted");
        assert_eq!(pick_npc.record, 23);
        assert_eq!(pick_npc.npc_driver, Some(npc));
        // The ejected driver lands 2.2 m out from the driver (left) door.
        let door = driver_door_point([10.0, 20.0, 1.0], 0.0, NPC_EJECT_BESIDE_M);
        assert!((door[0] - 7.8).abs() < 1e-4 && (door[1] - 20.0).abs() < 1e-4 && (door[2] - 1.5).abs() < 1e-4);
        let door_east = driver_door_point([0.0; 3], -std::f32::consts::FRAC_PI_2, NPC_EJECT_BESIDE_M);
        assert!(door_east[0].abs() < 1e-4 && (door_east[1] - 2.2).abs() < 1e-4, "facing east, the left door faces north");
        // Moving city traffic (12 m/s, ~43 km/h) 6.5 m from the owner's report is still adopted.
        let traffic = [Nearby::with_npc(30, [30, 1], 0xca5, [6.5, 0.0, 0.0], true, npc, 12.0)];
        assert_eq!(adoptable(&traffic, 0xca5, [0.0; 3], VehicleKind::Ground).map(|n| n.record), Some(30));
        assert_eq!(adopt_npc_within(VehicleKind::Ground), 8.0);
        assert!(adopt_npc_within(VehicleKind::Boat) > adopt_npc_within(VehicleKind::Ground));

        // 3. Settled CollisionGate on an adopted street car with loaded collision enters Drive
        // immediately without ever freezing or re-grounding, while arming set_load_flag once.
        let vid: Entity = [23, 1];
        let mut gate = CollisionGate::adopted_settled(vid);
        let s0 = gate.step(vid, true, true, 100.0);
        assert_eq!(
            s0,
            CollisionStep {
                set_load_flag: true,
                request_collision: false,
                set_frozen: None,
                ground_now: false,
                timed_out: false,
                mode: CollisionMode::Drive,
            }
        );
        let s1 = gate.step(vid, true, true, 116.0);
        assert!(!s1.set_load_flag && s1.set_frozen.is_none() && s1.mode == CollisionMode::Drive);
        // If ground later streams out far away, RuntimeHold still protects it from falling through.
        let s2 = gate.step(vid, false, true, 500.0);
        assert_eq!((s2.set_frozen, s2.mode), (Some(true), CollisionMode::RuntimeHold));
    }

    #[test]
    fn wheeled_organic_velocity_blend_and_boat_wave_buoyancy_z_preservation() {
        // 1. Grounded moving wheeled vehicle within < 0.30 m planar error blends horizontal
        // velocity gently (~11.8% at 60 Hz) instead of hard-snapping, while ramping smoothly
        // up to full spring & damping authority across 0.30..1.50 m so error never accumulates.
        let dt = 1.0 / 60.0f32;
        let cur_vel = [0.0f32, 16.0, -0.2];
        let want_vel = [0.0f32, 18.0, 0.0];
        let s_close = steer_with_dt(
            VehicleKind::Ground,
            [0.0, 0.15, 0.0],
            want_vel,
            [0.0, 0.0, 0.0],
            cur_vel,
            true,
            dt,
        );
        let delta_close = s_close.velocity[1] - cur_vel[1];
        // Gentle organic lerp (~0.145 m/s step on a 2 m/s diff, well below 0.38 * 2.0 = 0.76 m/s snap).
        assert!(delta_close > 0.08 && delta_close < 0.30, "gentle organic XY blend at 0.15 m: {delta_close}");

        let s_mid = steer_with_dt(
            VehicleKind::Ground,
            [0.0, 1.40, 0.0],
            want_vel,
            [0.0, 0.0, 0.0],
            cur_vel,
            true,
            dt,
        );
        let s_full = steer_with_dt(
            VehicleKind::Ground,
            [0.0, 3.30, 0.0],
            want_vel,
            [0.0, 0.0, 0.0],
            cur_vel,
            true,
            dt,
        );
        assert!(
            s_mid.velocity[1] > s_close.velocity[1] && s_full.velocity[1] > s_mid.velocity[1],
            "smooth authority ramp 0.15m -> 0.90m -> 1.60m: {} < {} < {}",
            s_close.velocity[1],
            s_mid.velocity[1],
            s_full.velocity[1]
        );

        // 2. Boat wave buoyancy Z preservation: when |z_err| < 0.85 m, live cur_vel[2]
        // (wave crest rise +1.15 m/s or trough drop -0.95 m/s) is preserved untouched,
        // and blends smoothly across 0.85..2.20 m.
        let b_rise = steer_with_dt(
            VehicleKind::Boat,
            [0.0, 10.0, 0.55],
            [0.0, 14.0, 0.2],
            [0.0, 9.8, 0.0],
            [0.0, 14.0, 1.15],
            true,
            dt,
        );
        assert!((b_rise.velocity[2] - 1.15).abs() < 1e-6, "boat wave rise preserved: {}", b_rise.velocity[2]);

        let b_drop = steer_with_dt(
            VehicleKind::Boat,
            [0.0, 10.0, -0.70],
            [0.0, 14.0, -0.3],
            [0.0, 9.8, 0.0],
            [0.0, 14.0, -0.95],
            true,
            dt,
        );
        assert!((b_drop.velocity[2] + 0.95).abs() < 1e-6, "boat wave trough preserved: {}", b_drop.velocity[2]);

        let b_blend = steer_with_dt(
            VehicleKind::Boat,
            [0.0, 10.0, 1.50],
            [0.0, 14.0, 0.5],
            [0.0, 10.0, 0.0],
            [0.0, 14.0, 0.0],
            true,
            dt,
        );
        assert!(b_blend.velocity[2] > 0.4, "boat vertical correction blends in past 0.85 m: {}", b_blend.velocity[2]);
    }

    #[test]
    fn enter_guard_ignores_sentinel_seat_minus_three_on_cars_and_bikes() {
        let car: Entity = [42, 1];
        let bike: Entity = [43, 1];
        let mut g = EnterGuard::default();

        // Car: teammate drives (-1), player enters -> redirected to front passenger seat 0.
        let before = |s: i8| if s == -1 { SeatHolder::Teammate } else { SeatHolder::Empty };
        assert_eq!(g.step(Some(car), -1, before, |_| false, 3, 100.0), EnterFix::Redirect { seat: 0 });
        // 60 ms later: player is now seated in 0 and engine reports sentinel trying_seat = -3.
        // Must NEVER bump player to rear seat 1!
        let after_car = |s: i8| match s {
            -1 => SeatHolder::Teammate,
            0 => SeatHolder::Itself,
            _ => SeatHolder::Empty,
        };
        assert_eq!(g.step(Some(car), -3, after_car, |_| false, 3, 160.0), EnterFix::Nothing);

        // Bike (1 passenger seat): teammate drives (-1), player enters -> seat 0, then -3 stays Nothing (no Cancel loop!).
        let mut gb = EnterGuard::default();
        assert_eq!(gb.step(Some(bike), -1, before, |_| false, 1, 100.0), EnterFix::Redirect { seat: 0 });
        assert_eq!(gb.step(Some(bike), -3, after_car, |_| false, 1, 160.0), EnterFix::Nothing);

        // Air vehicles get the wider airfield streaming bubble while road/water vehicles keep standard ranges.
        assert_eq!((spawn_range(VehicleKind::Air), despawn_range(VehicleKind::Air)), (450.0, 600.0));
        assert_eq!((spawn_range(VehicleKind::Ground), despawn_range(VehicleKind::Ground)), (110.0, 170.0));
        assert_eq!((spawn_range(VehicleKind::Boat), despawn_range(VehicleKind::Boat)), (110.0, 170.0));
    }

    #[test]
    fn proxy_drive_controls_spin_wheels_and_preserve_braking_and_reverse() {
        // Heading 0 = +Y north: launching from dead stop (< 0.45 m/s) wakes wheels + injects throttle.
        let fwd_flags = vflag::ENGINE_ON | vflag::ON_WHEELS | vflag::pack_throttle(0.85);
        let launch = proxy_drive_controls(VehicleKind::Ground, fwd_flags, [0.0, 15.0, 0.0], [0.0, 0.2, 0.0], [0.0, 14.5, 0.0], 0.0, true, false);
        assert!(launch.throttle > 0.65 && launch.brake == 0.0);
        assert_eq!(launch.wheel_wake_speed, Some(14.5));

        // Smooth cruising at matching forward speed keeps ECS throttle alive WITHOUT per-tick wheel wake bounce!
        let cruise = proxy_drive_controls(VehicleKind::Ground, fwd_flags, [0.0, 15.0, 0.0], [0.0, 14.2, 0.0], [0.0, 14.5, 0.0], 0.0, true, false);
        assert!(cruise.throttle > 0.65 && cruise.brake == 0.0);
        assert_eq!(cruise.wheel_wake_speed, None);

        // Moving proxy without wire throttle bits still derives gentle throttle WITHOUT mid-drive wheel-wake slam.
        let inferred = proxy_drive_controls(VehicleKind::Ground, vflag::ENGINE_ON | vflag::ON_WHEELS, [0.0, 9.0, 0.0], [0.0, 5.0, 0.0], [0.0, 9.0, 0.0], 0.0, true, false);
        assert!((inferred.throttle - 0.5).abs() < 1e-5 && inferred.brake == 0.0);
        assert_eq!(inferred.wheel_wake_speed, None);

        // Reverse driving from forward/rest injects negative throttle, zero brake, and negative wheel wake speed.
        let rev_flags = vflag::ENGINE_ON | vflag::ON_WHEELS | vflag::BRAKE_LIGHTS | vflag::pack_throttle(-0.7);
        let rev = proxy_drive_controls(VehicleKind::Ground, rev_flags, [0.0, -5.0, 0.0], [0.0, 0.5, 0.0], [0.0, -4.8, 0.0], 0.0, true, false);
        assert!(rev.throttle < -0.5 && rev.brake == 0.0);
        assert_eq!(rev.wheel_wake_speed, Some(-4.8));

        // Forward braking with BRAKE_LIGHTS injects brake dive and drops inferred throttle.
        let brk = proxy_drive_controls(VehicleKind::Ground, vflag::ENGINE_ON | vflag::ON_WHEELS | vflag::BRAKE_LIGHTS, [0.0, 8.0, 0.0], [0.0, 7.0, 0.0], [0.0, 6.0, 0.0], 0.0, true, false);
        assert!(brk.brake > 0.8 && brk.throttle == 0.0);
        assert_eq!(brk.wheel_wake_speed, None);

        // Parked (handbrake) and airborne / boat vehicles never wake ground wheels.
        let parked = proxy_drive_controls(VehicleKind::Ground, vflag::HANDBRAKE, [0.0; 3], [0.0; 3], [0.0; 3], 0.0, true, true);
        assert_eq!(parked, ProxyDriveControls { throttle: 0.0, brake: 0.0, wheel_wake_speed: None });

        let air = proxy_drive_controls(VehicleKind::Ground, fwd_flags, [0.0, 18.0, 2.0], [0.0; 3], [0.0, 18.0, 2.0], 0.0, false, false);
        assert_eq!(air.wheel_wake_speed, None);

        let boat = proxy_drive_controls(VehicleKind::Boat, fwd_flags, [0.0, 12.0, 0.0], [0.0; 3], [0.0, 12.0, 0.0], 0.0, true, false);
        assert_eq!(boat.wheel_wake_speed, None);
    }

    #[test]
    fn runtime_hold_keeps_3d_rotation_for_aircraft_and_boats() {
        assert!(hold_rotation_3d(VehicleKind::Air));
        assert!(hold_rotation_3d(VehicleKind::Boat));
        assert!(!hold_rotation_3d(VehicleKind::Ground));
        assert!(!hold_rotation_3d(VehicleKind::Bike));
    }

    #[test]
    fn passenger_board_guard_manages_dynamic_flag3_animated_entry_and_fallback() {
        let car: Entity = [55, 1];
        let bike: Entity = [56, 1];
        let mut g = PassengerBoardGuard::default();

        // 1. Idle: Flag 3 is OFF so pressing Enter on foot triggers frame-0 detection.
        assert!(!g.want_no_jack());
        assert_eq!(g.boarding_veh(), None);

        // 2. Frame 0 redirect: immediately locks Flag 3 ON and starts TaskEnterVehicle.
        assert_eq!(
            g.start_boarding(car, 0, Some([0.0, 0.0, 0.0]), 1_000.0),
            PassengerBoardAction::StartTask { vid: car, seat: 0 }
        );
        assert!(g.want_no_jack());
        assert_eq!(g.boarding_veh(), Some(car));

        // Native animation walks around car (me_getting_in == true) -> lets full animation play.
        let walk_obs = PassengerBoardObs {
            seated_passenger_with_teammate: None,
            me_getting_in: true,
            me_pos: Some([2.5, 0.0, 0.0]),
            target_veh_pos: Some([1.0, 0.0, 0.0]),
            target_seat_free: true,
        };
        assert_eq!(g.step(walk_obs, 1_100.0), PassengerBoardAction::None);
        assert_eq!(g.step(walk_obs, 3_000.0), PassengerBoardAction::None);
        assert!(g.want_no_jack());

        // Seated in passenger seat -> holds Flag 3 ON for the whole ride (blocks 3.17 s shuffle).
        let seated_obs = PassengerBoardObs {
            seated_passenger_with_teammate: Some(car),
            me_getting_in: false,
            me_pos: Some([1.0, 0.0, 0.0]),
            target_veh_pos: None,
            target_seat_free: false,
        };
        assert_eq!(g.step(seated_obs, 3_200.0), PassengerBoardAction::None);
        assert!(g.want_no_jack());
        assert_eq!(g.boarding_veh(), None);
        assert_eq!(g.step(seated_obs, 20_000.0), PassengerBoardAction::None);
        assert!(g.want_no_jack());

        // Local player exits passenger seat -> holds Flag 3 during 1.0 s exit grace, then clears to Idle.
        let out_obs = PassengerBoardObs::default();
        assert_eq!(g.step(out_obs, 20_100.0), PassengerBoardAction::None);
        assert!(g.want_no_jack(), "held during exit grace");
        assert_eq!(g.step(out_obs, 20_900.0), PassengerBoardAction::None);
        assert!(g.want_no_jack());
        assert_eq!(g.step(out_obs, 21_100.0), PassengerBoardAction::None);
        assert!(!g.want_no_jack(), "cleared after exit grace so next Enter works");

        // 3. Fallback when TaskEnterVehicle never engages (me_getting_in stays false for 550 ms)
        // while the player stays right beside the bike.
        assert_eq!(
            g.start_boarding(bike, 0, Some([0.0, 0.0, 0.0]), 30_000.0),
            PassengerBoardAction::StartTask { vid: bike, seat: 0 }
        );
        let stuck_obs = PassengerBoardObs {
            seated_passenger_with_teammate: None,
            me_getting_in: false,
            me_pos: Some([0.2, 0.0, 0.0]),
            target_veh_pos: Some([1.8, 0.0, 0.0]),
            target_seat_free: true,
        };
        assert_eq!(g.step(stuck_obs, 30_400.0), PassengerBoardAction::None);
        assert_eq!(g.step(stuck_obs, 30_550.0), PassengerBoardAction::SeatFallback { vid: bike, seat: 0 });
        assert!(g.want_no_jack(), "Flag 3 stays ON through fallback");
        // Never repeats SeatFallback twice for the same attempt.
        assert_eq!(g.step(stuck_obs, 30_700.0), PassengerBoardAction::None);

        // 4. Walking away cancels cleanly without warping the player back into the vehicle.
        g.reset();
        let _ = g.start_boarding(car, 0, Some([0.0, 0.0, 0.0]), 40_000.0);
        let walked_obs = PassengerBoardObs {
            seated_passenger_with_teammate: None,
            me_getting_in: false,
            me_pos: Some([2.0, 0.0, 0.0]),
            target_veh_pos: Some([0.0, 2.0, 0.0]),
            target_seat_free: true,
        };
        assert_eq!(g.step(walked_obs, 40_600.0), PassengerBoardAction::None);
        assert_eq!(g.boarding_veh(), None, "cancelled instead of fallback warp");

        // 5. Player cancels mid-walk (WASD after getting_in was true) -> cancels after settle, no warp.
        g.reset();
        let _ = g.start_boarding(car, 0, Some([0.0, 0.0, 0.0]), 50_000.0);
        assert_eq!(g.step(walk_obs, 50_100.0), PassengerBoardAction::None);
        let aborted_obs = PassengerBoardObs { me_getting_in: false, ..walk_obs };
        assert_eq!(g.step(aborted_obs, 50_200.0), PassengerBoardAction::None);
        assert_eq!(g.boarding_veh(), Some(car), "brief settle protects against 1-frame flicker");
        assert_eq!(g.step(aborted_obs, 50_460.0), PassengerBoardAction::None);
        assert_eq!(g.boarding_veh(), None, "player-aborted animation cancels cleanly without warp");

        // 6. Obstructed door timeout (5.5 s) falls back cleanly.
        g.reset();
        let _ = g.start_boarding(car, 0, Some([0.0, 0.0, 0.0]), 60_000.0);
        assert_eq!(g.step(walk_obs, 60_100.0), PassengerBoardAction::None);
        assert_eq!(g.step(walk_obs, 65_500.0), PassengerBoardAction::SeatFallback { vid: car, seat: 0 });

        // 7. Already seated as passenger directly from Idle locks Flag 3 immediately.
        g.reset();
        assert!(!g.want_no_jack());
        assert_eq!(g.step(seated_obs, 70_000.0), PassengerBoardAction::None);
        assert!(g.want_no_jack());

        // 8. Full 1-seater cancel holds Flag 3 briefly then returns to Idle.
        g.reset();
        g.hold_cancel(80_000.0);
        assert!(g.want_no_jack());
        assert_eq!(g.step(out_obs, 80_500.0), PassengerBoardAction::None);
        assert!(g.want_no_jack());
        assert_eq!(g.step(out_obs, 81_000.0), PassengerBoardAction::None);
        assert!(!g.want_no_jack());
    }

    #[test]
    fn mountain_slope_rotation_preserves_live_suspension_and_wake_only_on_launch() {
        let deg = std::f32::consts::PI / 180.0;
        let live_hill = [14.0 * deg, -8.0 * deg, 1.0];
        let delayed_remote = [4.0 * deg, -2.0 * deg, 1.2];
        // Turning on a mountain preserves 100% of live local suspension pitch & roll so wheels never clip terrain.
        let r = preserve_slope_rotation(live_hill, delayed_remote, 1.15, 0.033);
        assert!((r[0] - live_hill[0]).abs() < 1e-6);
        assert!((r[1] - live_hill[1]).abs() < 1e-6);
        assert!((r[2] - 1.15).abs() < 1e-6);

        // Rolling steadily never fires SetVehicleForwardSpeed (avoids fighting SetEntityVelocity).
        let rolling = proxy_drive_controls(
            VehicleKind::Ground,
            vflag::pack_throttle(0.6),
            [0.0, 18.0, 0.0],
            [0.0, 14.0, 0.0],
            [0.0, 18.0, 0.0],
            0.0,
            true,
            false,
        );
        assert_eq!(rolling.wheel_wake_speed, None);

        // Launching from dead stop wakes the drivetrain once.
        let launch = proxy_drive_controls(
            VehicleKind::Ground,
            vflag::pack_throttle(0.8),
            [0.0, 3.0, 0.0],
            [0.0, 0.1, 0.0],
            [0.0, 3.0, 0.0],
            0.0,
            true,
            false,
        );
        assert!(launch.wheel_wake_speed.is_some());
    }

    #[test]
    fn non_warp_angular_and_linear_impulse_preserve_grounded_suspension_and_steer_cleanly() {
        let deg = std::f32::consts::PI / 180.0;
        // Grounded car turning 12 degrees: uses pure world-Z angular impulse (pitch=0, roll=0), NEVER SnapRotation.
        let plan = angular_drive_plan(
            VehicleKind::Ground,
            false,
            [10.0 * deg, -5.0 * deg, 1.0],
            [0.0, 0.0, 0.1],
            [12.0 * deg, -4.0 * deg, 1.0 + 12.0 * deg],
            [-12.0, 6.0, 0.0],
            0.5,
            0.033,
        );
        match plan {
            OrientationDrive::AngularImpulse { delta_rad_s, local_frame } => {
                assert!(!local_frame, "cars apply pure world-Z yaw impulse");
                assert_eq!(delta_rad_s[0], 0.0, "pitch untouched");
                assert_eq!(delta_rad_s[1], 0.0, "roll untouched");
                assert!(delta_rad_s[2] > 0.1, "positive CCW yaw impulse: {}", delta_rad_s[2]);
            }
            other => panic!("expected AngularImpulse for grounded car turn, got {other:?}"),
        }

        // Grounded car driving straight inside 2 deg micro-deadband with matching yaw rate stays 100% Free.
        let free = angular_drive_plan(
            VehicleKind::Ground,
            false,
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0 * deg],
            [0.0, 10.0, 0.0],
            0.05,
            0.033,
        );
        assert_eq!(free, OrientationDrive::Free);

        // Grounded car flipped upside down falls back cleanly to SnapRotation.
        let flip = angular_drive_plan(
            VehicleKind::Ground,
            false,
            [0.0, 0.0, 1.0],
            [0.0; 3],
            [0.0, 80.0 * deg, 1.0],
            [0.0; 3],
            0.0,
            0.033,
        );
        assert!(matches!(flip, OrientationDrive::SnapRotation(_)));

        // Grounded bike turning normally uses pure world-Z yaw impulse (immune to R * I_diag X/Y sign flips).
        let bike_turn = angular_drive_plan(
            VehicleKind::Bike,
            false,
            [0.0, -5.0 * deg, 1.0],
            [0.0; 3],
            [0.0, -10.0 * deg, 1.0 + 10.0 * deg],
            [-10.0, 5.0, 0.0],
            0.6,
            0.033,
        );
        match bike_turn {
            OrientationDrive::AngularImpulse { delta_rad_s, local_frame } => {
                assert!(!local_frame, "normal bike turns use pure world-Z yaw impulse");
                assert_eq!(delta_rad_s[0], 0.0);
                assert_eq!(delta_rad_s[1], 0.0);
                assert!(delta_rad_s[2] > 0.1, "positive yaw impulse turns bike left");
            }
            other => panic!("expected AngularImpulse for normal bike turn, got {other:?}"),
        }

        // Deep bike wheelie / lean uses exact body-local inertia impulse (ZERO SetEntityRotation warp).
        let bike_wheelie = angular_drive_plan(
            VehicleKind::Bike,
            false,
            [5.0 * deg, 0.0, 1.0],
            [0.0; 3],
            [35.0 * deg, 0.0, 1.0],
            [-10.0, 5.0, 0.0],
            0.0,
            0.033,
        );
        match bike_wheelie {
            OrientationDrive::LocalInertiaImpulse { delta_rad_s } => {
                assert!(delta_rad_s[0] > 0.2, "positive local pitch impulse lifts front wheel: {}", delta_rad_s[0]);
            }
            other => panic!("expected LocalInertiaImpulse for bike wheelie, got {other:?}"),
        }

        // Euler-to-local rate conversion cleanly decomposes world-Z yaw during a 30-degree wheelie.
        let loc = euler_rate_to_local(30.0 * deg, 0.0, 0.0, 0.0, 2.0);
        assert!(loc[0].abs() < 1e-5);
        assert!((loc[1] - 1.0).abs() < 1e-4, "sin(30 deg) * 2 = 1.0, got {}", loc[1]);
        assert!((loc[2] - 3.0f32.sqrt()).abs() < 1e-4, "cos(30 deg) * 2 = sqrt(3), got {}", loc[2]);

        // Boats use non-warp LocalInertiaImpulse + linear_impulse_delta (dvz=0 inside wave window)
        // so players standing on the deck never clip through the hull.
        let boat = angular_drive_plan(
            VehicleKind::Boat,
            false,
            [0.0, 0.0, 1.0],
            [0.0; 3],
            [8.0 * deg, -5.0 * deg, 1.1],
            [0.0, 12.0, 0.0],
            0.2,
            0.033,
        );
        match boat {
            OrientationDrive::LocalInertiaImpulse { delta_rad_s } => {
                assert!(delta_rad_s[0] > 0.05 && delta_rad_s[1] < -0.05 && delta_rad_s[2] > 0.05);
            }
            other => panic!("expected LocalInertiaImpulse for floating boat, got {other:?}"),
        }
        let boat_dv = linear_impulse_delta(VehicleKind::Boat, true, false, [0.0, 10.0, 0.3], [0.0, 12.0, -0.2], 0.0, 0.3, 0.1)
            .expect("floating boat uses non-warp linear impulse");
        assert!((boat_dv[1] - 2.0).abs() < 1e-4);
        assert_eq!(boat_dv[2], 0.0, "boat wave buoyancy Z left untouched");

        // Aircraft keep smooth 3D SnapRotation and SetEntityVelocity (linear_impulse_delta == None).
        let air = angular_drive_plan(
            VehicleKind::Air,
            false,
            [0.0, 0.0, 1.0],
            [0.0; 3],
            [12.0 * deg, -25.0 * deg, 1.1],
            [0.0, 60.0, 5.0],
            0.2,
            0.033,
        );
        assert!(matches!(air, OrientationDrive::SnapRotation(_)));
        assert_eq!(
            linear_impulse_delta(VehicleKind::Air, true, false, [0.0; 3], [0.0, 60.0, 5.0], 100.0, 100.0, 5.0),
            None
        );

        // Grounded linear impulse leaves vertical dvz == 0.0 inside suspension window.
        let dv = linear_impulse_delta(
            VehicleKind::Ground,
            true,
            false,
            [0.0, 10.0, -0.4],
            [1.2, 11.5, 0.2],
            10.0,
            10.1,
            0.1,
        )
        .expect("grounded moving car uses linear impulse");
        assert!((dv[0] - 1.2).abs() < 1e-4);
        assert!((dv[1] - 1.5).abs() < 1e-4);
        assert_eq!(dv[2], 0.0, "vertical suspension velocity left 100% untouched");

        // Parked handbrake returns None so SetEntityVelocity holds crisp zero speed.
        assert_eq!(
            linear_impulse_delta(VehicleKind::Ground, true, true, [0.0; 3], [0.0; 3], 10.0, 10.0, 0.0),
            None
        );
    }

    #[test]
    fn collision_gate_flags_timeout_only_when_unloaded_at_deadline() {
        let vid = [0x1234, 1];
        let mut g = CollisionGate::default();
        let s1 = g.step(vid, false, true, 1_000.0);
        assert_eq!(s1.mode, CollisionMode::SpawnHold);
        assert!(!s1.timed_out);
        let s2 = g.step(vid, false, true, 1_000.0 + COLLISION_TIMEOUT_MS);
        assert_eq!(s2.mode, CollisionMode::Drive);
        assert!(s2.timed_out);

        let mut g2 = CollisionGate::default();
        let _ = g2.step(vid, false, true, 1_000.0);
        let ok = g2.step(vid, true, true, 1_500.0);
        assert_eq!(ok.mode, CollisionMode::Drive);
        assert!(!ok.timed_out);
    }

    #[test]
    fn collision_request_scheduler_focuses_nearest_then_rotates_without_starving() {
        let mut sched = CollisionRequestScheduler::default();
        let me = Some([0.0, 0.0, 0.0]);
        let near = [10.0, 0.0, 5.0];
        let far = [90.0, 0.0, 5.0];

        // First tick picks the closest waiting vehicle.
        sched.begin_tick(me, 1_000.0);
        sched.consider(2, far);
        sched.consider(1, near);
        assert_eq!(sched.finish_tick(), Some(near));

        // Within COLLISION_SLICE_MS (150 ms), keeps uninterrupted focus on key 1.
        sched.begin_tick(me, 1_060.0);
        sched.consider(2, far);
        sched.consider(1, near);
        assert_eq!(sched.finish_tick(), Some(near));

        // Once slice elapses, rotates to key 2 so distant/other vehicles never starve.
        sched.begin_tick(me, 1_000.0 + COLLISION_SLICE_MS);
        sched.consider(2, far);
        sched.consider(1, near);
        assert_eq!(sched.finish_tick(), Some(far));

        // When no vehicles wait, clears active key and returns None.
        sched.begin_tick(me, 1_300.0);
        assert_eq!(sched.finish_tick(), None);
    }

    #[test]
    fn vehicle_control_native_policy_fails_closed_on_absent_and_unknown_component() {
        // 1. Standalone handbrake native (boarding / mute-freeze): ONLY Present allows it.
        assert!(allow_vehicle_control_native(VehicleControlComp::Present));
        assert!(!allow_vehicle_control_native(VehicleControlComp::Absent));
        assert!(!allow_vehicle_control_native(VehicleControlComp::Unknown));

        assert!(should_invoke_handbrake_native(None, VehicleControlComp::Present));
        assert!(!should_invoke_handbrake_native(None, VehicleControlComp::Absent));
        assert!(!should_invoke_handbrake_native(None, VehicleControlComp::Unknown));

        // 2. Post-ECS steer/handbrake fallback: NEVER invokes SetVehicleSteerBias or redundant/unsafe SetVehicleHandbrake.
        for write in [
            VehicleControlWrite::Applied,
            VehicleControlWrite::NoControlComponent,
            VehicleControlWrite::UnknownOrUnavailable,
        ] {
            assert!(!should_invoke_steer_bias_fallback(write), "SteerBias fallback must stay disabled for {write:?}");
            for comp in [VehicleControlComp::Present, VehicleControlComp::Absent, VehicleControlComp::Unknown] {
                assert!(
                    !should_invoke_handbrake_native(Some(write), comp),
                    "Post-ECS handbrake native must never run for ({write:?}, {comp:?})"
                );
            }
        }
    }

    #[test]
    fn unknown_vehicle_type_is_never_assumed_to_be_a_wheeled_car() {
        // Known engine vehicle types resolve accurately without losing valid controls.
        assert_eq!(resolve_live_vehicle_kind(Some(0), None), Some(VehicleKind::Ground));
        assert_eq!(resolve_live_vehicle_kind(Some(2), None), Some(VehicleKind::Ground));
        assert_eq!(resolve_live_vehicle_kind(Some(7), None), Some(VehicleKind::Bike));
        assert_eq!(resolve_live_vehicle_kind(Some(10), None), Some(VehicleKind::Boat));
        assert_eq!(resolve_live_vehicle_kind(Some(5), None), Some(VehicleKind::Air));

        // Unknown types (trailers, rail cars = 14, unreadable = None) stay None — never Ground!
        assert_eq!(resolve_live_vehicle_kind(Some(3), None), None);
        assert_eq!(resolve_live_vehicle_kind(Some(12), None), None);
        assert_eq!(resolve_live_vehicle_kind(Some(14), None), None);
        assert_eq!(resolve_live_vehicle_kind(None, None), None);

        // Capability checks fail closed on unknown type OR absent/unknown Component 0x0C.
        let valid_car = LocalVehicleCaps::from_probes(Some(VehicleKind::Ground), VehicleControlComp::Present);
        assert!(valid_car.can_use_control_natives());
        assert!(valid_car.is_verified_wheeled());
        assert!(valid_car.can_use_wheeled_drivetrain());
        assert!(!valid_car.is_verified_boat());

        let valid_boat = LocalVehicleCaps::from_probes(Some(VehicleKind::Boat), VehicleControlComp::Present);
        assert!(valid_boat.can_use_control_natives());
        assert!(!valid_boat.is_verified_wheeled());
        assert!(!valid_boat.can_use_wheeled_drivetrain());
        assert!(valid_boat.is_verified_boat());

        let unknown_type_with_comp = LocalVehicleCaps::from_probes(None, VehicleControlComp::Present);
        assert!(!unknown_type_with_comp.is_verified_wheeled(), "unknown vehicle must not be treated as wheeled car");
        assert!(!unknown_type_with_comp.can_use_wheeled_drivetrain());
        assert!(!unknown_type_with_comp.is_verified_boat());

        let car_without_comp = LocalVehicleCaps::from_probes(Some(VehicleKind::Ground), VehicleControlComp::Absent);
        assert!(car_without_comp.is_verified_wheeled());
        assert!(!car_without_comp.can_use_control_natives());
        assert!(!car_without_comp.can_use_wheeled_drivetrain());

        let car_unknown_comp = LocalVehicleCaps::from_probes(Some(VehicleKind::Ground), VehicleControlComp::Unknown);
        assert!(!car_unknown_comp.can_use_control_natives());
        assert!(!car_unknown_comp.can_use_wheeled_drivetrain());
    }

    #[test]
    fn record_matches_entity_rejects_null_zero_and_reused_pool_slots() {
        let target: Entity = [0x305a_ea23_6207_7106, 0x0002_0014_6b22_818b];
        let intruder: Entity = [0x305a_ea23_6207_7106, 0x0002_0014_9999_0001];

        assert!(record_matches_entity(0x20_0000, Some(target), target));
        assert!(!record_matches_entity(0, Some(target), target), "null record rejected");
        assert!(!record_matches_entity(0xffff, Some(target), target), "below valid pointer floor rejected");
        assert!(!record_matches_entity(0x20_0000, Some(intruder), target), "reused pool slot rejected");
        assert!(!record_matches_entity(0x20_0000, None, target), "unreadable script id rejected");
        assert!(!record_matches_entity(0x20_0000, Some([0, 0]), [0, 0]), "zero entity handle rejected");
    }

    #[test]
    fn owner_to_mirror_rotation_and_shared_vehicle_transitions_never_invoke_unsafe_control_natives() {
        #[derive(Clone, Copy)]
        struct SimVeh {
            record: usize,
            id: Entity,
            raw_type: Option<u32>,
            comp: VehicleControlComp,
            sites_ok: bool,
        }

        let mut ecs_writes = 0usize;
        let mut steer_bias_calls = 0usize;
        let mut handbrake_native_calls = 0usize;
        let mut wheeled_drivetrain_wakes = 0usize;
        let mut stale_slot_rejections = 0usize;

        // Build a 66-vehicle Owner -> Mirror batch:
        // - 63 normal wheeled cars (type 0, Component 0x0C Present)
        // - 1 normal car whose cached record was reused by another entity (stale prev_rec!)
        // - 1 trailer / non-0x0C vehicle (type 12 -> None, Component 0x0C Absent)
        // - 1 vehicle under unavailable ECS sites (Component 0x0C Unknown)
        let mut pool: Vec<SimVeh> = (0..63u64)
            .map(|i| SimVeh {
                record: 0x20_0000 + (i as usize) * 0x100,
                id: [0x305a_ea23_6207_7106, 0x1000 + i],
                raw_type: Some(0),
                comp: VehicleControlComp::Present,
                sites_ok: true,
            })
            .collect();
        let trailer = SimVeh {
            record: 0x30_0000,
            id: [0x305a_ea23_6207_7106, 0x0002_0014_6b22_818b],
            raw_type: Some(12),
            comp: VehicleControlComp::Absent,
            sites_ok: true,
        };
        let unknown_sites = SimVeh {
            record: 0x30_0100,
            id: [0x305a_ea23_6207_7106, 0x2002],
            raw_type: Some(0),
            comp: VehicleControlComp::Unknown,
            sites_ok: false,
        };
        pool.push(trailer);
        pool.push(unknown_sites);

        // Simulate stale prev_rec slot reuse for vehicle 0:
        let intruder_id: Entity = [0x305a_ea23_6207_7106, 0x9999];
        if !record_matches_entity(pool[0].record, Some(intruder_id), pool[0].id) {
            stale_slot_rejections += 1;
        }

        for v in &pool {
            let live_kind = resolve_live_vehicle_kind(v.raw_type, None);
            let caps = LocalVehicleCaps::from_probes(live_kind, v.comp);
            let write = if !v.sites_ok || v.record < 0x1_0000 {
                VehicleControlWrite::UnknownOrUnavailable
            } else if v.comp != VehicleControlComp::Present {
                VehicleControlWrite::NoControlComponent
            } else {
                ecs_writes += 1;
                VehicleControlWrite::Applied
            };

            if should_invoke_steer_bias_fallback(write) {
                steer_bias_calls += 1;
            }
            if should_invoke_handbrake_native(Some(write), v.comp) {
                handbrake_native_calls += 1;
            }
            if caps.can_use_wheeled_drivetrain() {
                wheeled_drivetrain_wakes += 1;
            }

            // Standalone mute-freeze / boarding handbrake check:
            if should_invoke_handbrake_native(None, v.comp) {
                assert_eq!(v.comp, VehicleControlComp::Present, "standalone handbrake only allowed on Present");
            }
        }

        assert_eq!(stale_slot_rejections, 1);
        assert_eq!(ecs_writes, 63, "all 63 valid cars keep full ECS controls");
        assert_eq!(wheeled_drivetrain_wakes, 63, "only verified wheeled cars with Component 0x0C wake drivetrain");
        assert_eq!(steer_bias_calls, 0, "zero SetVehicleSteerBias fallbacks");
        assert_eq!(handbrake_native_calls, 0, "zero redundant or unsafe SetVehicleHandbrake calls after ECS write");
    }

    #[test]
    fn vehicle_visual_sync_tracks_lights_hazards_horn_and_guards_burnout() {
        let mut vis = VehicleVisualSync::default();

        // Dark parked car: sets headlights Off once, then stays completely idle across ticks.
        let p0 = vis.step(vflag::HANDBRAKE, true, 1_000.0);
        assert_eq!(p0.headlight_mode, Some(1));
        assert_eq!(p0.fullbeam, None);
        assert_eq!(p0.indicator_left, None);
        assert_eq!(p0.indicator_right, None);
        assert_eq!(p0.burnout, None);
        assert_eq!(p0.horn_play_ms, None);
        assert!(!p0.horn_stop);

        assert!(vis.step(vflag::HANDBRAKE, true, 5_000.0).is_empty(), "dark parked car should stay silent");

        // Headlights + high beams + hazards (both indicators) + horn press + burnout on a verified car.
        let active_flags = vflag::ENGINE_ON
            | vflag::LIGHTS_ON
            | vflag::HIGH_BEAMS
            | vflag::INDICATOR_LEFT
            | vflag::INDICATOR_RIGHT
            | vflag::BURNOUT
            | vflag::HORN;
        let p1 = vis.step(active_flags, true, 5_100.0);
        assert_eq!(p1.headlight_mode, Some(2));
        assert_eq!(p1.fullbeam, Some(true));
        assert_eq!(p1.indicator_left, Some(true));
        assert_eq!(p1.indicator_right, Some(true));
        assert_eq!(p1.burnout, Some(true));
        assert_eq!(p1.horn_play_ms, Some(HORN_PLAY_MS));
        assert!(!p1.horn_stop);
        assert!(vis.burnout_asserted());

        // 200 ms later: still steady, no redundant calls.
        assert!(vis.step(active_flags, true, 5_300.0).is_empty());

        // 400 ms after horn start: refreshes horn seamlessly while lights stay cached.
        let p_horn = vis.step(active_flags, true, 5_500.0);
        assert_eq!(p_horn.horn_play_ms, Some(HORN_PLAY_MS));
        assert_eq!(p_horn.headlight_mode, None);

        // 2000 ms after last light verify: re-verifies active lights against engine auto-light override.
        let p_verify = vis.step(active_flags & !vflag::HORN, true, 7_100.0);
        assert_eq!(p_verify.headlight_mode, Some(2));
        assert_eq!(p_verify.fullbeam, Some(true));
        assert_eq!(p_verify.indicator_left, Some(true));
        assert_eq!(p_verify.indicator_right, Some(true));
        assert!(p_verify.horn_stop, "releasing horn must stop immediately");
        assert_eq!(p_verify.horn_play_ms, None);

        // Clearing high beams, right indicator, and burnout emits clean falling edges.
        let p_clear = vis.step(vflag::ENGINE_ON | vflag::LIGHTS_ON | vflag::INDICATOR_LEFT, true, 7_200.0);
        assert_eq!(p_clear.headlight_mode, None);
        assert_eq!(p_clear.fullbeam, Some(false));
        assert_eq!(p_clear.indicator_left, None);
        assert_eq!(p_clear.indicator_right, Some(false));
        assert_eq!(p_clear.burnout, Some(false));
        assert!(!vis.burnout_asserted());

        // Non-wheeled vehicle (boat/aircraft/unknown) MUST NEVER emit burnout even if wire sets BURNOUT!
        let mut boat_vis = VehicleVisualSync::default();
        let p_boat = boat_vis.step(vflag::ENGINE_ON | vflag::LIGHTS_ON | vflag::BURNOUT | vflag::HORN, false, 1_000.0);
        assert_eq!(p_boat.headlight_mode, Some(2));
        assert_eq!(p_boat.burnout, None, "non-wheeled vehicle must fail closed for SetVehicleBurnout");
        assert_eq!(p_boat.horn_play_ms, Some(HORN_PLAY_MS));
        assert!(!boat_vis.burnout_asserted());
    }

    #[test]
    fn select_proxy_adoption_prefers_closer_promoted_street_car_and_rejects_wrecked() {
        // Reproduces incident veh #6: promoted mirror #390 was removed from `c.mirrors` by
        // `PopDespawn(PROMOTED_SHARED)` and sits at 0.4 m in `nearby_vehicles`, while a different
        // police car #389 remains in `c.mirrors` at 17.4 m (and another mirror #388 sits at 7.5 m).
        let model = 0x90032e09079f6feu64;
        let slot_pos = [100.0, 200.0, 10.0];
        let mirrors = [
            MirrorCandidate { record: 389, id: [389, 1], model, at: [117.4, 200.0, 10.0], alive: true },
            MirrorCandidate { record: 388, id: [388, 1], model, at: [107.5, 200.0, 10.0], alive: true },
        ];
        let promoted_street = Nearby::empty(390, [390, 1], model, [100.4, 200.0, 10.0], true);
        let pick = select_proxy_adoption(&mirrors, &[promoted_street], model, slot_pos, VehicleKind::Ground)
            .expect("promoted street car at 0.4 m must win");
        assert_eq!(pick, AdoptionPick::Street(promoted_street));

        // Mirror #389 at 17.4 m alone (beyond adopt_within(Ground) = 12 m) MUST NOT be grabbed!
        assert_eq!(
            select_proxy_adoption(&mirrors[..1], &[], model, slot_pos, VehicleKind::Ground),
            None,
            "unrelated mirror 17.4 m away must never be promoted in place"
        );

        // Wrecked/dead mirrors or burning cars (engine_hp <= 0.15) are rejected.
        assert!(!is_adoptable_health(true, Some(1.0)));
        assert!(!is_adoptable_health(false, Some(0.0)));
        assert!(!is_adoptable_health(false, Some(0.15)));
        assert!(is_adoptable_health(false, Some(0.50)));
        assert!(is_adoptable_health(false, None));

        let dead_mirror = [MirrorCandidate {
            record: 400,
            id: [400, 1],
            model,
            at: [100.2, 200.0, 10.0],
            alive: false,
        }];
        assert_eq!(
            select_proxy_adoption(&dead_mirror, &[], model, slot_pos, VehicleKind::Ground),
            None,
            "dead/burning mirror must never be adopted"
        );
    }

    #[test]
    fn recent_despawns_blocks_same_tick_stale_slot_until_server_clears_or_ttl() {
        let mut guard = RecentDespawns::default();
        guard.record(4, 10_000.0);
        // Same tick: stale IPC slot still lists net_id 4 -> stays blocked!
        guard.prune(|id| id == 4, 10_016.0);
        assert!(guard.contains(4));

        // Server processes VehicleDespawn and removes slot #4 -> immediately unblocked for future reuse!
        guard.prune(|_| false, 10_100.0);
        assert!(!guard.contains(4));

        // If slot remains stuck past RECENT_DESPAWN_GUARD_MS, TTL expires cleanly.
        guard.record(9, 20_000.0);
        guard.prune(|id| id == 9, 24_999.0);
        assert!(guard.contains(9));
        guard.prune(|id| id == 9, 25_000.0);
        assert!(!guard.contains(9));
    }

    #[test]
    fn stopped_car_and_boat_collision_alignment_converges_without_anchoring_boats_or_shifting_decks() {
        let deg = std::f32::consts::PI / 180.0;

        // 1. Floating boats over open water NEVER freeze in ground CollisionGate (and never ground),
        //    while dry-land boats and wheeled cars retain ground collision protection.
        assert!(!needs_ground_collision_gate(VehicleKind::Boat, true));
        assert!(needs_ground_collision_gate(VehicleKind::Boat, false));
        assert!(needs_ground_collision_gate(VehicleKind::Ground, false));
        assert!(needs_ground_collision_gate(VehicleKind::Ground, true));
        assert!(!may_ground(VehicleKind::Boat, false, false));

        // 2. Stopped wheeled car 0.60 m off + 8 deg rotated no longer freezes on handbrake at 0.75 m:
        //    steer_with_dt pulls it in, and stationary_align_pose converges visual + physics pose
        //    down to < 0.12 m & < 2.5 deg while preserving local hill pitch/roll & road Z!
        let s_far = steer(VehicleKind::Ground, [10.60, 20.0, 5.0], [0.0; 3], [10.0, 20.0, 5.0], [0.0; 3], true);
        assert!(!s_far.handbrake, "0.60 m offset must not slam handbrake prematurely");
        let mut car_pos = [10.0, 20.0, 5.02];
        let mut car_rot = [5.0 * deg, -3.0 * deg, 0.0];
        let want_car_pos = [10.60, 20.0, 5.10];
        let want_car_rot = [0.0, 0.0, 12.0 * deg];
        for _ in 0..40 {
            if let Some(step) = stationary_align_pose(
                VehicleKind::Ground,
                [0.0; 3],
                [0.0; 3],
                car_pos,
                want_car_pos,
                car_rot,
                want_car_rot,
                false,
                false,
                1.0 / 60.0,
            ) {
                if let Some(p) = step.pos {
                    assert!((p[2] - 5.02).abs() < 1e-5, "cars preserve local road Z inside suspension window");
                    car_pos = p;
                }
                if let Some(r) = step.rot {
                    assert!((r[0] - 5.0 * deg).abs() < 1e-5 && (r[1] + 3.0 * deg).abs() < 1e-5, "cars preserve hill slope");
                    car_rot = r;
                }
            }
        }
        assert!((car_pos[0] - want_car_pos[0]).abs() <= STATIONARY_ALIGN_MIN_GAP_M + 1e-3);
        assert!(turn(car_rot[2], want_car_rot[2]).abs() <= STATIONARY_ALIGN_ANG_RAD + 1e-3);

        // 3. Stopped empty boat with asleep collider aligns full 3D pitch, roll, yaw & Z > 0.25 m
        //    without ever grounding, AND yields safely whenever anyone stands on deck!
        assert!(boat_asleep_orientation_fallback(false, [0.0, 0.0, 0.0], [6.0 * deg, -5.0 * deg, 15.0 * deg]));
        assert!(!boat_asleep_orientation_fallback(true, [0.0, 0.0, 0.0], [6.0 * deg, -5.0 * deg, 15.0 * deg]));
        assert!(someone_on_vehicle_deck(VehicleKind::Boat, [100.0, 200.0, 1.0], &[[101.0, 202.0, 1.9]]));
        assert!(!someone_on_vehicle_deck(VehicleKind::Boat, [100.0, 200.0, 1.0], &[[115.0, 200.0, 1.9]]));
        assert_eq!(
            stationary_align_pose(
                VehicleKind::Boat,
                [0.0; 3],
                [0.0; 3],
                [100.0, 200.0, 1.0],
                [100.8, 200.0, 1.6],
                [0.0; 3],
                [8.0 * deg, -6.0 * deg, 20.0 * deg],
                false,
                true,
                1.0 / 60.0,
            ),
            None,
            "must never warp boat hull under a player standing on deck"
        );
        let mut boat_pos = [100.0, 200.0, 1.0];
        let mut boat_rot = [0.0, 0.0, 0.0];
        let want_boat_pos = [100.8, 200.0, 1.65];
        let want_boat_rot = [8.0 * deg, -6.0 * deg, 20.0 * deg];
        for _ in 0..45 {
            if let Some(step) = stationary_align_pose(
                VehicleKind::Boat,
                [0.0; 3],
                [0.0; 3],
                boat_pos,
                want_boat_pos,
                boat_rot,
                want_boat_rot,
                false,
                false,
                1.0 / 60.0,
            ) {
                if let Some(p) = step.pos {
                    boat_pos = p;
                }
                if let Some(r) = step.rot {
                    boat_rot = r;
                }
            }
        }
        assert!((boat_pos[0] - want_boat_pos[0]).abs() <= STATIONARY_ALIGN_MIN_GAP_M + 1e-3);
        assert!((boat_pos[2] - want_boat_pos[2]).abs() <= PARKED_BOAT_FREE_DZ_M + 1e-3);
        assert!(turn(boat_rot[0], want_boat_rot[0]).abs() <= STATIONARY_ALIGN_ANG_RAD + 1e-3);
        assert!(turn(boat_rot[1], want_boat_rot[1]).abs() <= STATIONARY_ALIGN_ANG_RAD + 1e-3);
        assert!(turn(boat_rot[2], want_boat_rot[2]).abs() <= STATIONARY_ALIGN_ANG_RAD + 1e-3);
    }
}
