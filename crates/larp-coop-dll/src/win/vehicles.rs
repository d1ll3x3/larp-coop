//! Phase 2 shared vehicles on the title's script thread (the logic is
//! [`crate::vehicle`]'s): the local ride, registration and the driver
//! handoff, owned vehicles published at 30 Hz, and every other shared
//! vehicle shown as a zero-clipping proxy (adopted or asked for, held behind
//! the collision gate, steered suspension-friendly with smooth XY catch-up,
//! never frozen or taken away under the local player), plus seating remote
//! players' stand-ins in them.

use coop_ipc::{IpcEvent, MAX_OWNED, OwnedVehicle, VehicleSlot};
use coop_proto::{DRIVER_SEAT, VehicleKind, vflag};

use super::game::{asks, asks_model, collision_loaded, coords, exists, freeze, heading, model_of, place, push_game_event, put, velocity_of};
use super::rt::{self, call};
use crate::crash::{self, phase};
use crate::native::{Args, Entity, Native, entity_of, float_of, vector_of};
use crate::shield::RateGate;
use crate::vehicle::{
    self, AdoptionPick, Boarding, Car, CarWorld, CollisionGate, CollisionMode, ControlAsk, MirrorCandidate, Nearby, OrientationDrive,
    RecentDespawns, Registrar, Role, RotationPlan, SeatFix, VehicleControlWrite, VehicleVisualPlan, VehicleVisualSync, WarpWatch,
};
use crate::walk::{Vec3, far};

/// At most one new proxy asked for this often (ms).
const VEHICLE_SPAWN_MIN_MS: f64 = 750.0;
/// A model whose kind is unknown is asked again after this long (ms).
const KIND_RETRY_MS: f64 = 10_000.0;
/// Passenger seats searched for the local player at most.
const MAX_SEATS: i32 = 8;

/// The vehicle the local player sits in this tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalRide {
    pub id: Entity,
    pub model: u64,
    pub kind: VehicleKind,
    pub seat: i8,
    pub net_id: u32,
}

struct Proxy {
    net_id: u32,
    model: u64,
    kind: VehicleKind,
    /// Verified local motion class from the live vehicle record (`None` when unknown — never assumed to be a car).
    local_kind: Option<VehicleKind>,
    car: Car,
    record: usize,
    gate: CollisionGate,
    warp: WarpWatch,
    steer_bias: f32,
    last_step_ms: Option<f64>,
    prev_rot: Option<Vec3>,
    rot_vel: Vec3,
    handbrake: Option<bool>,
    siren: Option<bool>,
    brake_lights: Option<bool>,
    engine_on: Option<bool>,
    visuals: VehicleVisualSync,
    warps: u32,
    /// The title's boat anchor released on this proxy's current entity.
    unanchored: bool,
    /// When `VehicleOwnerChanged` demoted this vehicle from `owned` -> `proxy` (ms);
    /// blocks stale same-tick `VehicleSlot.owner_id == local_id` from bouncing it right back.
    handed_away_ms: f64,
}

impl Proxy {
    fn new(net_id: u32, model: u64, kind: VehicleKind) -> Proxy {
        Proxy {
            net_id,
            model,
            kind,
            local_kind: None,
            car: Car::None,
            record: 0,
            gate: CollisionGate::default(),
            warp: WarpWatch::default(),
            steer_bias: f32::NAN,
            last_step_ms: None,
            prev_rot: None,
            rot_vel: [0.0; 3],
            handbrake: None,
            siren: None,
            brake_lights: None,
            engine_on: None,
            visuals: VehicleVisualSync::default(),
            warps: 0,
            unanchored: false,
            handed_away_ms: f64::MIN,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Owned {
    net_id: u32,
    id: Entity,
    kind: VehicleKind,
    record: usize,
    prev_yaw: Option<(f32, f64)>,
    yaw_rate: f32,
    /// This mod persisted the entity itself (a proxy it realized or adopted and
    /// marked as a mission entity so streaming keeps it): its mission-entity
    /// bit says nothing about a story mission, so it is never `MISSION_LOCKED`.
    coop_persisted: bool,
    /// The title's boat anchor released (boats only).
    unanchored: bool,
    /// Whether the owned boat had a driver on the previous tick (re-releases auto-anchor on exit).
    had_driver: bool,
    /// When this client became owner (ms), guarding against stale IPC slot echoes.
    owned_since_ms: f64,
}

impl Owned {
    fn new(net_id: u32, id: Entity, kind: VehicleKind, coop_persisted: bool, now: f64) -> Owned {
        Owned {
            net_id,
            id,
            kind,
            record: 0,
            prev_yaw: None,
            yaw_rate: 0.0,
            coop_persisted,
            unanchored: false,
            had_driver: false,
            owned_since_ms: now,
        }
    }
}

/// What one tick needs to know.
pub struct Ctx<'a> {
    pub me: Entity,
    pub local_pos: Option<Vec3>,
    pub local_id: u8,
    /// The `VEHICLES` feature, connected, world settled.
    pub enabled: bool,
    /// The build can ask for vehicles (proxies made here; owners publish regardless).
    pub can_spawn: bool,
    /// The vehicle pool is below its ceiling.
    pub pool_ok: bool,
    pub slots: &'a [VehicleSlot],
    /// Everyone on foot near (the local player, remote players' stand-ins).
    pub on_foot: &'a [Vec3],
    /// A story mission runs: only then may an owned vehicle be `MISSION_LOCKED`.
    pub in_mission: bool,
    /// Open-world mirrored street vehicles here `(entity, record, model)`: a shared
    /// vehicle of the same model right there takes the mirror itself (no duplicate).
    pub mirrors: &'a [(Entity, usize, u64)],
    /// Live `(entity, pop_net_id)` lookup for mirrored world vehicles so boarding one emits
    /// `vehicle_register_promoted` and retires the population mirror atomically on the server.
    pub mirror_pop_ids: &'a [(Entity, u16)],
    /// Vehicle the local player is currently boarding as a passenger via [`crate::vehicle::PassengerBoardGuard`].
    pub boarding_veh: Option<Entity>,
    pub now: f64,
}

/// What a tick gives back for the local snapshot.
#[derive(Debug, Clone, Copy, Default)]
pub struct Published {
    pub owned: [OwnedVehicle; MAX_OWNED],
    pub vehicle_net_id: u32,
    pub seat: i8,
}

/// Per-tick health deltas drained into `SessionHealth`.
#[derive(Debug, Clone, Copy, Default)]
pub struct VehHealthDelta {
    pub warps: u32,
    pub max_warp_gap_m: f32,
    pub col_holds: u32,
    pub col_timeouts: u32,
    pub visual_applies: u32,
}

#[derive(Default)]
pub struct Vehicles {
    registrar: Registrar,
    control: ControlAsk,
    proxies: Vec<Proxy>,
    owned: Vec<Owned>,
    recent_despawns: RecentDespawns,
    asked_models: Vec<u64>,
    kinds: Vec<(u64, Option<VehicleKind>, f64)>,
    spawn_gate: RateGate,
    pub local: Option<LocalRide>,
    pub entering: Option<Entity>,
    local_pos: Option<Vec3>,
    active: bool,
    health_delta: VehHealthDelta,
}

/// The title as [`Car`] sees it.
struct LiveCars<'a> {
    asked: &'a mut Vec<u64>,
}

impl CarWorld for LiveCars<'_> {
    fn model_valid(&mut self, model: u64) -> bool {
        // SAFETY (each method): script commands and records of the title on its script thread.
        unsafe { asks_model(Native::IsModelValid, model) }
    }
    fn request_model(&mut self, model: u64) -> bool {
        unsafe {
            if asks_model(Native::HasModelLoaded, model) {
                return true;
            }
            // The global in-flight RequestModel cap (<= 2) first.
            if !rt::begin_model_load(model) {
                return false;
            }
            call(Native::RequestModel, Args::new().cell(model).flag(false));
        }
        if !self.asked.contains(&model) {
            self.asked.push(model);
        }
        true
    }
    fn model_loaded(&mut self, model: u64) -> bool {
        let ok = unsafe { asks_model(Native::HasModelLoaded, model) };
        if ok {
            rt::finish_model_load(model);
        }
        ok
    }
    fn release_model(&mut self, model: u64) {
        rt::finish_model_load(model);
        if let Some(i) = self.asked.iter().position(|m| *m == model) {
            self.asked.swap_remove(i);
            unsafe { call(Native::SetModelAsNoLongerNeeded, Args::new().cell(model)) };
        }
    }
    fn vehicles(&mut self) -> Vec<usize> {
        let mut out = Vec::with_capacity(128);
        unsafe { rt::each_vehicle(|r| out.push(r)) };
        out
    }
    fn ask_vehicle(&mut self, model: u64, at: Vec3, heading: f32) -> bool {
        unsafe { rt::ask_vehicle(model, at, heading) }
    }
    fn vehicle_model(&mut self, record: usize) -> Option<u64> {
        rt::model_key(record)
    }
    fn script_id(&mut self, record: usize) -> Option<Entity> {
        unsafe { rt::script_id(record) }
    }
    fn coords(&mut self, id: Entity) -> Option<Vec3> {
        unsafe { coords(id) }
    }
    fn exists(&mut self, id: Entity) -> bool {
        unsafe { exists(id) }
    }
    fn keep(&mut self, id: Entity) {
        unsafe {
            call(Native::SetEntityAsMissionEntity, Args::new().entity(id).flag(true).flag(true));
            // `disableAutoStart`: a stand-in seated in a proxy never plays a hotwire or kick-start.
            call(Native::SetVehicleEngineOn, Args::new().entity(id).flag(true).flag(true).flag(true));
        }
    }
    fn let_go(&mut self, id: Entity) {
        unsafe {
            let_go(id);
            release_mission_entity(id);
        }
    }
    fn destroy(&mut self, record: usize, id: Entity) {
        unsafe {
            let live_rec = if id != [0, 0] {
                let rec = rt::live_vehicle_record(record, id);
                release_mission_entity(id);
                rec
            } else if record >= 0x1_0000 {
                Some(record)
            } else {
                None
            };
            if let Some(rec) = live_rec {
                rt::destroy(rec);
            }
        }
    }
}

/// Releases mission/script-entity ownership so the engine decrements its
/// 100-slot script vehicle counter (`VEHICLE_SCRIPT_COUNT`) on the same tick.
/// Re-claiming script ownership right before `SetEntityAsNoLongerNeeded` on the
/// same tick guarantees the engine's current-script handler check succeeds.
///
/// # Safety
/// On the script thread.
pub(super) unsafe fn release_mission_entity(mut id: Entity) {
    unsafe {
        if !exists(id) {
            return;
        }
        call(Native::SetEntityAsMissionEntity, Args::new().entity(id).flag(true).flag(true));
        call(Native::SetEntityAsNoLongerNeeded, Args::new().cell(&raw mut id as u64));
    }
}

/// Releases the title's water anchor on a boat steered (or simulated) for co-op: an
/// anchored hull is pulled back to its anchor point every physics step, so a proxy
/// turns to its driver's heading but never moves across the water.
///
/// # Safety
/// On the script thread; `vid` is a boat.
pub(super) unsafe fn unanchor_boat(vid: Entity) {
    // SAFETY: as this function's; (vehicle, bool), (vehicle, bool, bool), (vehicle, float).
    unsafe {
        call(Native::SetBoatAnchor, Args::new().entity(vid).flag(false));
        call(Native::SetBoatRemainsAnchoredWhilePlayerIsDriver, Args::new().entity(vid).flag(false).flag(false));
        call(Native::SetBoatLowLodAnchorDistance, Args::new().entity(vid).float(99_999.0));
    }
}

/// Reads build `1.0.2.1` verified vehicle light, indicator, burnout, and horn state flags.
///
/// # Safety
/// On the script thread; `vid` exists.
pub(super) unsafe fn read_vehicle_visual_flags(
    vid: Entity,
    driver: Option<Entity>,
    own_wheeled: bool,
    in_burnout: bool,
) -> u16 {
    // SAFETY: delegated to gated reader with indicators enabled for shared player vehicles.
    unsafe { read_vehicle_visual_flags_gated(vid, driver, own_wheeled, in_burnout, true) }
}

/// Reads build `1.0.2.1` verified vehicle light, indicator (when `poll_indicators`), burnout,
/// and horn state flags. Allows distant empty parked ambient vehicles to skip indicator native
/// queries during 15 Hz Owner scans while preserving full visual fidelity nearby and on drivers.
///
/// # Safety
/// On the script thread; `vid` exists.
pub(super) unsafe fn read_vehicle_visual_flags_gated(
    vid: Entity,
    driver: Option<Entity>,
    own_wheeled: bool,
    in_burnout: bool,
    poll_indicators: bool,
) -> u16 {
    let mut flags = 0u16;
    // SAFETY: build 1.0.2.1 decomp-verified null-checked light/indicator/horn queries.
    unsafe {
        let lights_on = call(
            Native::GetVehicleLightOn,
            Args::new().entity(vid).cell(u64::from(vehicle::LIGHT_HASH_HEADLIGHTS)),
        )
        .is_some_and(|r| r[0] as u8 != 0);
        if lights_on {
            flags |= vflag::LIGHTS_ON;
            if call(
                Native::GetVehicleLightOn,
                Args::new().entity(vid).cell(u64::from(vehicle::LIGHT_HASH_HIGH_BEAMS)),
            )
            .is_some_and(|r| r[0] as u8 != 0)
            {
                flags |= vflag::HIGH_BEAMS;
            }
        }
        if poll_indicators {
            if call(Native::IsVehicleIndicatorLightOn, Args::new().entity(vid).flag(true))
                .is_some_and(|r| r[0] as u8 != 0)
            {
                flags |= vflag::INDICATOR_LEFT;
            }
            if call(Native::IsVehicleIndicatorLightOn, Args::new().entity(vid).flag(false))
                .is_some_and(|r| r[0] as u8 != 0)
            {
                flags |= vflag::INDICATOR_RIGHT;
            }
        }
        if own_wheeled && in_burnout {
            flags |= vflag::BURNOUT;
        }
        if driver.is_some_and(|drv| exists(drv) && asks(Native::IsPedPressingHorn, drv)) {
            flags |= vflag::HORN;
        }
    }
    flags
}

/// Applies a [`VehicleVisualPlan`] to `vid` using build `1.0.2.1` verified natives.
/// Returns the number of native writes issued (for `SyncDiagnostics::veh_visual_applies`).
///
/// # Safety
/// On the script thread; `vid` exists.
pub(super) unsafe fn apply_vehicle_visual_plan(
    vid: Entity,
    plan: VehicleVisualPlan,
    verified_wheeled: bool,
) -> u32 {
    let mut applied = 0u32;
    // SAFETY: build 1.0.2.1 null-checked visual natives; `SetVehicleBurnout` gated on verified wheeled only.
    unsafe {
        if let Some(mode) = plan.headlight_mode {
            call(Native::SetVehicleHeadlightState, Args::new().entity(vid).int(mode).int(0).int(0));
            applied += 1;
        }
        if let Some(on) = plan.fullbeam {
            call(Native::SetVehicleFullbeam, Args::new().entity(vid).flag(on));
            applied += 1;
        }
        if let Some(on) = plan.indicator_left {
            call(Native::SetVehicleIndicatorLights, Args::new().entity(vid).flag(true).flag(on));
            applied += 1;
        }
        if let Some(on) = plan.indicator_right {
            call(Native::SetVehicleIndicatorLights, Args::new().entity(vid).flag(false).flag(on));
            applied += 1;
        }
        if verified_wheeled && let Some(on) = plan.burnout {
            call(Native::SetVehicleBurnout, Args::new().entity(vid).flag(on));
            applied += 1;
        }
        if let Some(ms) = plan.horn_play_ms {
            call(Native::PlayVehicleHornForDuration, Args::new().entity(vid).int(ms));
            applied += 1;
        } else if plan.horn_stop {
            call(Native::StopVehicleHorn, Args::new().entity(vid));
            applied += 1;
        }
    }
    applied
}

/// Restores remote-driven vehicle lights, indicators, horn, and (when `clear_burnout`) wheeled
/// burnout back to native engine defaults (`HeadlightState = 0` Auto, indicators off, horn stopped).
///
/// # Safety
/// On the script thread; `id` exists.
pub(super) unsafe fn clear_vehicle_visuals(id: Entity, clear_burnout: bool) {
    // SAFETY: build 1.0.2.1 null-checked natives; `clear_burnout` only true for confirmed wheeled vehicles.
    unsafe {
        call(Native::SetVehicleHeadlightState, Args::new().entity(id).int(0).int(0).int(0));
        call(Native::SetVehicleFullbeam, Args::new().entity(id).flag(false));
        call(Native::SetVehicleIndicatorLights, Args::new().entity(id).flag(true).flag(false));
        call(Native::SetVehicleIndicatorLights, Args::new().entity(id).flag(false).flag(false));
        call(Native::StopVehicleHorn, Args::new().entity(id));
        if clear_burnout {
            call(Native::SetVehicleBurnout, Args::new().entity(id).flag(false));
        }
    }
}

/// Unlocks `id` back to `UNLOCKED` (`1`) only if it currently holds a safe replicated locked
/// status (`2`/`3`/`7`/`10`), never touching `LOCKED_PLAYER_INSIDE` (`4`), `INDIVIDUAL_DOORS` (`11`),
/// or already-unlocked vehicles.
///
/// # Safety
/// On the script thread; `id` is a live vehicle handle.
pub(super) unsafe fn unlock_vehicle_if_safe_locked(id: Entity) {
    // SAFETY: build 1.0.2.1 null-checked door lock getter/setter on the script thread.
    unsafe {
        if exists(id)
            && call(Native::GetVehicleDoorLockStatus, Args::new().entity(id))
                .is_some_and(|r| crate::veh_damage::is_locked_door_state(coop_proto::door_lock::sanitize_engine_status(r[0] as i32)))
        {
            call(
                Native::SetVehicleDoorsLocked,
                Args::new().entity(id).int(i32::from(coop_proto::door_lock::UNLOCKED)),
            );
        }
    }
}

/// Consumes any co-op-applied remote door lock tracked for `id` and unlocks it ONLY when
/// [`crate::veh_damage::should_unlock_on_vehicle_release`] permits (never altering untouched
/// native/mission cars or erasing locks across passive empty ownership handoffs).
///
/// # Safety
/// On the script thread.
pub(super) unsafe fn maybe_unlock_coop_locked(
    id: Entity,
    veh_damages: &mut crate::veh_damage::VehDamageLedger,
    local_inside_or_entering: bool,
    is_mission_protected: bool,
    is_disconnect_or_solo_release: bool,
) {
    let was_coop_locked = veh_damages.take_remote_lock(id);
    if crate::veh_damage::should_unlock_on_vehicle_release(
        was_coop_locked,
        local_inside_or_entering,
        is_mission_protected,
        is_disconnect_or_solo_release,
    ) {
        // SAFETY: as this function's.
        unsafe { unlock_vehicle_if_safe_locked(id) };
    }
}

/// The world's again, as it would be: unfrozen, visible, no handbrake, throttle, brake or steer bias left on, gravity on.
/// Door locks are never unconditionally altered here (handled strictly via [`maybe_unlock_coop_locked`]).
unsafe fn let_go(id: Entity) {
    // SAFETY: script commands and verified fail-closed ECS control clear on the script thread.
    unsafe {
        freeze(id, false);
        rt::set_visible(id, true);
        let _ = rt::clear_vehicle_controls_safe(None, id);
        call(Native::SetVehicleBrakeLights, Args::new().entity(id).flag(false));
        clear_vehicle_visuals(id, false);
        call(Native::SetVehicleGravity, Args::new().entity(id).flag(true));
    }
}

/// True 3D world-space physics velocity via `GET_ENTITY_VELOCITY(vid, 0)`,
/// falling back to `velocity_of` (`GET_ENTITY_SPEED_VECTOR`) if unavailable.
unsafe fn physics_velocity_of(vid: Entity) -> Option<Vec3> {
    // SAFETY: as the caller's (script thread).
    unsafe {
        call(Native::GetEntityVelocity, Args::new().entity(vid).int(0))
            .map(vector_of)
            .filter(|v| v.iter().all(|c| c.is_finite() && c.abs() < 500.0))
            .or_else(|| velocity_of(vid))
    }
}

/// Who sits in `seat` of vehicle `v`.
unsafe fn in_seat(v: Entity, seat: i8) -> Option<Entity> {
    // SAFETY: as the caller's.
    unsafe { call(Native::GetPedInVehicleSeat, Args::new().entity(v).int(i32::from(seat))) }.and_then(entity_of)
}

/// `a` and `b` pass through each other for this frame only (`thisFrameOnly = true`).
unsafe fn no_collision_this_frame(a: Entity, b: Entity) {
    // SAFETY: as the caller's.
    unsafe {
        call(Native::SetEntityNoCollisionEntity, Args::new().entity(a).entity(b).flag(true));
        call(Native::SetEntityNoCollisionEntity, Args::new().entity(b).entity(a).flag(true));
    }
}

/// Whether the wheels of `vid` hold it (`IS_VEHICLE_ON_ALL_WHEELS`, or not in the air).
unsafe fn wheels_down(vid: Entity) -> bool {
    // SAFETY: as the caller's.
    unsafe { call(Native::IsVehicleOnAllWheels, Args::new().entity(vid)).map_or_else(|| !asks(Native::IsEntityInAir, vid), |r| r[0] as u8 != 0) }
}

/// `GET_ENTITY_ROTATION(vid, 2)`: radians (pitch, roll, yaw).
unsafe fn rotation(vid: Entity) -> Vec3 {
    // SAFETY: as the caller's.
    unsafe { call(Native::GetEntityRotation, Args::new().entity(vid).int(2)) }.map_or([f32::NAN; 3], vector_of)
}

unsafe fn set_rotation(vid: Entity, r: Vec3) {
    // SAFETY: as the caller's; (entity, vector, order, bool).
    unsafe { call(Native::SetEntityRotation, Args::new().entity(vid).vector(r).int(2).flag(true)) };
}

unsafe fn set_velocity(vid: Entity, v: Vec3) {
    // SAFETY: as the caller's.
    unsafe { call(Native::SetEntityVelocity, Args::new().entity(vid).vector(v)) };
}

/// Applies a non-warp linear (`force_type = 1`) or angular (`force_type = 5`) impulse
/// directly to `vid`'s physics collider via `APPLY_FORCE_TO_ENTITY_CENTER_OF_MASS` (9 cells).
/// Returns `true` when the native resolved and executed cleanly.
unsafe fn apply_force_com(vid: Entity, force_type: i32, v: Vec3, local_frame: bool, scale_by_inertia: bool) -> bool {
    // SAFETY: script thread; 9-cell handler verified at 0x3c0_57c0 -> 0x3c2_b200 in build 1.0.2.1.
    unsafe {
        call(
            Native::ApplyForceToEntityCenterOfMass,
            Args::new()
                .entity(vid)
                .int(force_type)
                .vector(v)
                .int(0)
                .flag(local_frame)
                .flag(scale_by_inertia)
                .flag(false),
        )
        .is_some()
    }
}

impl Vehicles {
    /// The vehicle here bound to `net_id` (owned or a proxy).
    pub fn bound(&self, net_id: u32) -> Option<Entity> {
        if net_id == 0 {
            return None;
        }
        self.owned.iter().find(|o| o.net_id == net_id).map(|o| o.id).or_else(|| self.proxies.iter().find(|p| p.net_id == net_id).and_then(|p| p.car.here()))
    }

    /// How the shared vehicle `net_id` moves, when it is here.
    pub fn kind_of_net(&self, net_id: u32) -> Option<VehicleKind> {
        self.owned.iter().find(|o| o.net_id == net_id).map(|o| o.kind).or_else(|| self.proxies.iter().find(|p| p.net_id == net_id).map(|p| p.kind))
    }

    /// The shared vehicle id of a vehicle here (0: not shared).
    pub fn net_id_of(&self, id: Entity) -> u32 {
        self.owned
            .iter()
            .find(|o| o.id == id)
            .map(|o| o.net_id)
            .or_else(|| self.proxies.iter().find(|p| p.car.here() == Some(id)).map(|p| p.net_id))
            .unwrap_or(0)
    }

    pub fn shared_count(&self) -> usize {
        self.owned.len() + self.proxies.iter().filter(|p| p.car.here().is_some()).count()
    }

    /// Drains per-tick warp and collision-gate deltas for the session health meter.
    pub fn take_health_delta(&mut self) -> VehHealthDelta {
        std::mem::take(&mut self.health_delta)
    }

    /// Live 3D position errors (metres) for active shared vehicle proxies (sampled at 2 Hz).
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn proxy_pos_errors(&self, slots: &[VehicleSlot]) -> Vec<f32> {
        let mut out = Vec::with_capacity(self.proxies.len());
        for p in &self.proxies {
            let Some(vid) = p.car.here() else { continue };
            let Some(slot) = slots.iter().find(|s| s.active != 0 && s.net_id == p.net_id && s.age_ms != u32::MAX) else {
                continue;
            };
            // SAFETY: script thread.
            if unsafe { exists(vid) }
                && let Some(here) = unsafe { coords(vid) }
            {
                let d = far(here, slot.pos);
                if d.is_finite() {
                    out.push(d);
                }
            }
        }
        out
    }

    /// Vehicles asked of the title for proxies and not yet taken (model, where).
    pub fn pending_asks(&self) -> Vec<(u64, Vec3)> {
        self.proxies.iter().filter_map(|p| p.car.pending_ask()).collect()
    }

    /// All vehicle entities currently tracked by Phase 2 shared vehicles (owned + proxies).
    pub fn bound_entities(&self) -> Vec<Entity> {
        self.owned.iter().map(|o| o.id).chain(self.proxies.iter().filter_map(|p| p.car.here())).collect()
    }

    /// Live `(entity, shared_net_id)` bindings for all owned and proxy shared vehicles
    /// so NPC occupants seated inside a shared vehicle link via `pop_pflag::PARENT_SHARED_VEH`.
    pub fn shared_bindings(&self) -> Vec<(Entity, u32)> {
        self.owned
            .iter()
            .filter(|o| o.net_id != 0)
            .map(|o| (o.id, o.net_id))
            .chain(self.proxies.iter().filter_map(|p| p.car.here().map(|id| (id, p.net_id))))
            .collect()
    }

    /// Live owned shared vehicles `(net_id, entity, record)` eligible for appearance capture.
    pub fn owned_entities(&self) -> Vec<(u32, Entity, usize)> {
        self.owned.iter().filter(|o| o.net_id != 0).map(|o| (o.net_id, o.id, o.record)).collect()
    }

    /// Live proxy shared vehicles `(net_id, entity, record)` eligible for appearance apply.
    pub fn proxy_entities(&self) -> Vec<(u32, Entity, usize)> {
        self.proxies.iter().filter_map(|p| p.car.here().map(|id| (p.net_id, id, p.record))).collect()
    }

    /// Live shared vehicles formatted for standing-on-deck detection.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn deck_candidates(&self) -> Vec<crate::walk::DeckCandidate> {
        let mut out = Vec::with_capacity(self.owned.len() + self.proxies.len());
        // SAFETY: script thread.
        unsafe {
            for o in &self.owned {
                if o.kind != VehicleKind::Bike
                    && exists(o.id)
                    && let (Some(pos), Some(h)) = (coords(o.id), heading(o.id))
                {
                    out.push(crate::walk::DeckCandidate {
                        net_id: o.net_id,
                        is_boat: o.kind == VehicleKind::Boat,
                        pos,
                        heading: h,
                    });
                }
            }
            for p in &self.proxies {
                if p.kind != VehicleKind::Bike
                    && let Some(id) = p.car.here()
                    && exists(id)
                    && let (Some(pos), Some(h)) = (coords(id), heading(id))
                {
                    out.push(crate::walk::DeckCandidate {
                        net_id: p.net_id,
                        is_boat: p.kind == VehicleKind::Boat,
                        pos,
                        heading: h,
                    });
                }
            }
        }
        out
    }

    /// Immediately prepares a freshly spawned sandbox vehicle (mission persistence,
    /// ground placement, engine ready) and registers it with `coop-server` as an owned
    /// shared vehicle so every remote player sees it right away.
    ///
    /// # Safety
    /// On the script thread; `vid` exists.
    pub unsafe fn register_spawned(&mut self, vid: Entity, model: u64, local_id: u8, at: Vec3, h: f32, now: f64) {
        // SAFETY: script thread; verified handlers in build 1.0.2.1.
        unsafe {
            let kind = self.kind_of(model, 0, now);
            call(Native::SetEntityAsMissionEntity, Args::new().entity(vid).flag(true).flag(true));
            if kind.on_wheels() {
                call(Native::SetVehicleOnGroundProperly, Args::new().entity(vid).flag(false).int(0).flag(false));
            } else if kind == VehicleKind::Boat {
                unanchor_boat(vid);
            }
            call(Native::SetVehicleEngineOn, Args::new().entity(vid).flag(true).flag(true).flag(false));
            if local_id != 0
                && let Some(tag) = self.registrar.due(local_id, vid, model, now)
            {
                let live_pos = coords(vid).unwrap_or(at);
                let live_h = heading(vid).unwrap_or(h);
                push_game_event(IpcEvent::vehicle_register(tag, model, kind as u8, live_pos, live_h));
                log!("sandbox: spawned shared vehicle (model {model:#x}, {}) at {live_pos:.1?}; registering with server", kind.name());
            } else {
                log!("sandbox: spawned local vehicle (model {model:#x}, {}) at {at:.1?}", kind.name());
            }
        }
    }

    /// Current-frame `(pos, heading, vel)` of the live shared vehicle bound to `net_id`.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn live_transform(&self, net_id: u32) -> Option<(Vec3, f32, Vec3)> {
        let vid = self.bound(net_id)?;
        // SAFETY: script thread.
        unsafe {
            if !exists(vid) {
                return None;
            }
            let pos = coords(vid)?;
            let h = heading(vid)?;
            let vel = physics_velocity_of(vid).unwrap_or([0.0; 3]);
            Some((pos, h, vel))
        }
    }

    /// How vehicles of `model` move: this game's own commands (once per
    /// model), else as the owner reported.
    unsafe fn kind_of(&mut self, model: u64, reported: u8, now: f64) -> VehicleKind {
        let known = match self.kinds.iter().position(|k| k.0 == model) {
            Some(i) if self.kinds[i].1.is_some() || now - self.kinds[i].2 < KIND_RETRY_MS => self.kinds[i].1,
            found => {
                // SAFETY: as the caller's.
                let kind = unsafe { rt::vehicle_kind_of_model(model) };
                match found {
                    Some(i) => self.kinds[i] = (model, kind, now),
                    None => {
                        if self.kinds.len() >= 128 {
                            self.kinds.remove(0);
                        }
                        self.kinds.push((model, kind, now));
                    }
                }
                kind
            }
        };
        known.or_else(|| VehicleKind::from_u8(reported)).unwrap_or_default()
    }

    /// A reliable vehicle event from `coop-client`.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn on_event(
        &mut self,
        ev: &IpcEvent,
        local_id: u8,
        in_mission: bool,
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
        now: f64,
    ) {
        match ev.event_kind() {
            coop_ipc::EventKind::VehicleSpawned => {
                let (net_id, owner, tag) = (ev.u32_a, ev.player_id, ev.u32_b);
                if tag >> 24 != u32::from(local_id) {
                    return;
                }
                let Some((vid, model)) = self.registrar.take(tag) else { return };
                // SAFETY: as this function's.
                if unsafe { !exists(vid) } || self.bound(net_id).is_some() {
                    return;
                }
                // SAFETY: as this function's.
                let kind = unsafe { self.kind_of(model, ev.role, now) };
                if owner == local_id {
                    log!("vehicle #{net_id}: registered (model {model:#x}, {}); this game owns it", kind.name());
                    self.owned.push(Owned::new(net_id, vid, kind, false, now));
                } else {
                    // Already shared by someone else (never a duplicate): the same
                    // vehicle here, a proxy until control is handed over.
                    log!("vehicle #{net_id}: already shared (owner #{owner}); bound to the local one, asking for control");
                    let mut p = Proxy::new(net_id, model, kind);
                    p.car = Car::Here { model, entity: 0, id: vid, adopted: true };
                    // SAFETY: as this function's.
                    if unsafe { collision_loaded(vid) } {
                        p.gate = CollisionGate::adopted_settled(vid);
                    }
                    self.proxies.push(p);
                }
            }
            coop_ipc::EventKind::VehicleOwnerChanged => {
                let (net_id, new_owner) = (ev.u32_a, ev.player_id);
                if new_owner == local_id {
                    if let Some(i) = self.proxies.iter().position(|p| p.net_id == net_id)
                        && let Some(id) = self.proxies[i].car.here()
                    {
                        let p = self.proxies.remove(i);
                        // Seamless handoff: the same vehicle, unfrozen, simulated here from now on.
                        // SAFETY: as this function's.
                        unsafe {
                            if exists(id) {
                                if p.visuals.burnout_asserted()
                                    && rt::local_vehicle_caps(rt::live_vehicle_record(p.record, id), p.local_kind)
                                        .is_verified_wheeled()
                                {
                                    call(Native::SetVehicleBurnout, Args::new().entity(id).flag(false));
                                }
                                let_go(id);
                                let local_in = self.local.is_some_and(|l| l.id == id) || self.entering == Some(id);
                                let is_mission = in_mission && asks(Native::IsEntityAMissionEntity, id);
                                maybe_unlock_coop_locked(id, veh_damages, local_in, is_mission, false);
                            }
                        }
                        log!("vehicle #{net_id}: control handed to this game (no recreation)");
                        self.owned.push(Owned::new(net_id, id, p.kind, true, now));
                    }
                } else if let Some(i) = self.owned.iter().position(|o| o.net_id == net_id) {
                    let o = self.owned.remove(i);
                    log!("vehicle #{net_id}: player #{new_owner} owns it now; shown as a proxy here");
                    let mut p = Proxy::new(net_id, 0, o.kind);
                    p.handed_away_ms = now;
                    // SAFETY: as this function's.
                    p.model = unsafe { model_of(o.id) };
                    p.car = Car::Here { model: p.model, entity: 0, id: o.id, adopted: true };
                    // SAFETY: as this function's.
                    if unsafe { exists(o.id) && collision_loaded(o.id) } {
                        p.gate = CollisionGate::adopted_settled(o.id);
                    }
                    self.proxies.push(p);
                }
            }
            coop_ipc::EventKind::VehicleDespawn => {
                let net_id = ev.u32_a;
                let mut i = 0;
                while i < self.owned.len() {
                    if self.owned[i].net_id == net_id {
                        let o = self.owned.remove(i);
                        if o.coop_persisted {
                            unsafe { release_mission_entity(o.id) };
                        }
                    } else {
                        i += 1;
                    }
                }
                if let Some(i) = self.proxies.iter().position(|p| p.net_id == net_id) {
                    let mut p = self.proxies.remove(i);
                    // SAFETY: as this function's.
                    unsafe { self.release_proxy(&mut p, in_mission, veh_damages) };
                }
            }
            _ => {}
        }
    }

    /// Lets a proxy go: never out of the world while the local player sits
    /// in it, gets into it or stands beside it (it is left to the world).
    unsafe fn release_proxy(
        &mut self,
        p: &mut Proxy,
        in_mission: bool,
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
    ) {
        let local_pos = self.local_pos;
        let preserve = p.car.here().is_some_and(|id| {
            // SAFETY: as the caller's.
            let apart = unsafe { coords(id) }.zip(local_pos).map(|(a, b)| far(a, b));
            vehicle::should_preserve_vehicle(id, self.local.map(|l| l.id), self.entering, apart)
        });
        if let Some(id) = p.car.here() {
            if p.visuals.burnout_asserted()
                && unsafe {
                    exists(id)
                        && rt::local_vehicle_caps(rt::live_vehicle_record(p.record, id), p.local_kind)
                            .is_verified_wheeled()
                }
            {
                unsafe { call(Native::SetVehicleBurnout, Args::new().entity(id).flag(false)) };
            }
            if preserve {
                let local_in = self.local.is_some_and(|l| l.id == id) || self.entering == Some(id);
                let is_mission = in_mission && unsafe { exists(id) && asks(Native::IsEntityAMissionEntity, id) };
                // SAFETY: as the caller's.
                unsafe { maybe_unlock_coop_locked(id, veh_damages, local_in, is_mission, true) };
            } else {
                let _ = veh_damages.take_remote_lock(id);
            }
        }
        p.visuals.reset();
        let mut w = LiveCars { asked: &mut self.asked_models };
        p.car.release(&mut w, preserve);
    }

    /// Everything let go (the feature off, the session over).
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn release_all(
        &mut self,
        local_pos: Option<Vec3>,
        in_mission: bool,
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
    ) {
        self.local_pos = local_pos;
        let mut proxies = std::mem::take(&mut self.proxies);
        for p in &mut proxies {
            // SAFETY: as this function's.
            unsafe { self.release_proxy(p, in_mission, veh_damages) };
        }
        if !proxies.is_empty() || !self.owned.is_empty() {
            log!("vehicles: {} proxies and {} owned vehicles let go", proxies.len(), self.owned.len());
        }
        for o in self.owned.drain(..) {
            if o.coop_persisted {
                unsafe { release_mission_entity(o.id) };
            }
        }
        self.registrar.clear();
        self.control = ControlAsk::default();
        self.recent_despawns.clear();
        let models = std::mem::take(&mut self.asked_models);
        for m in models {
            rt::finish_model_load(m);
            // SAFETY: as this function's.
            unsafe { call(Native::SetModelAsNoLongerNeeded, Args::new().cell(m)) };
        }
        self.active = false;
    }

    /// Cleanly drops all non-ridden proxy vehicles so they re-stream fresh from server slots
    /// during a Co-op Trainer `Resync` command (never touches owned vehicles or the local ride).
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn release_proxies_for_resync(
        &mut self,
        local_pos: Option<Vec3>,
        in_mission: bool,
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
    ) {
        self.local_pos = local_pos;
        let local_vid = self.local.map(|l| l.id);
        let mut keep = Vec::new();
        let mut dropped = 0usize;
        for mut p in std::mem::take(&mut self.proxies) {
            if p.car.here().is_some() && p.car.here() == local_vid {
                keep.push(p);
            } else {
                // SAFETY: as this function's.
                unsafe { self.release_proxy(&mut p, in_mission, veh_damages) };
                dropped += 1;
            }
        }
        self.proxies = keep;
        if dropped > 0 {
            log!("vehicles: resync released {dropped} proxy vehicles for fresh streaming");
        }
    }

    /// One tick on the script thread.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn tick(
        &mut self,
        c: &Ctx,
        col_req: &mut vehicle::CollisionRequestScheduler,
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
    ) -> Published {
        // SAFETY (whole body): script commands and records of the title on its script thread.
        unsafe {
            self.local_pos = c.local_pos;
            self.read_local_ride(c);
            if !c.enabled {
                if self.active || !self.proxies.is_empty() || !self.owned.is_empty() {
                    self.release_all(c.local_pos, c.in_mission, veh_damages);
                }
                return self.published(c);
            }
            if !self.active {
                self.active = true;
                log!("vehicles: shared vehicles on (owner simulates, proxies elsewhere)");
            }
            self.drive_handoff(c);
            self.keep_owned(c, veh_damages);
            self.run_proxies(c, col_req, veh_damages);
            self.published(c)
        }
    }

    unsafe fn read_local_ride(&mut self, c: &Ctx) {
        // SAFETY (whole body): as `tick`.
        unsafe {
            let seated = call(Native::IsPedInAnyVehicle, Args::new().entity(c.me).flag(false).flag(false).flag(false)).is_some_and(|r| r[0] as u8 != 0);
            let vid = if seated { call(Native::GetVehiclePedIsUsing, Args::new().entity(c.me).flag(false)).and_then(entity_of).filter(|v| exists(*v)) } else { None };
            self.local = match vid {
                Some(id) => {
                    let model = model_of(id);
                    let seat = if in_seat(id, DRIVER_SEAT) == Some(c.me) {
                        DRIVER_SEAT
                    } else {
                        let max = call(Native::GetVehicleMaxNumberOfPassengers, Args::new().entity(id)).map_or(3, |r| r[0] as i32).clamp(0, MAX_SEATS);
                        (0..max).find(|s| in_seat(id, *s as i8) == Some(c.me)).map_or(0, |s| s as i8)
                    };
                    let kind = self.kind_of(model, 0, c.now);
                    Some(LocalRide { id, model, kind, seat, net_id: self.net_id_of(id) })
                }
                None => None,
            };
            self.entering = if call(Native::IsPedGettingIntoAVehicle, Args::new().entity(c.me)).is_some_and(|r| r[0] as u8 != 0) {
                call(Native::GetVehiclePedIsEntering, Args::new().entity(c.me).flag(false))
                    .and_then(entity_of)
                    .filter(|v| exists(*v))
            } else {
                None
            };
        }
    }

    /// The local player at (or entering) the wheel: pre-register/register an
    /// unshared street vehicle from the very first door-grab frame, or ask for
    /// control of a proxy (seamless handoff).
    ///
    /// The open-world rule: whoever sits in an empty driver seat drives and
    /// owns it, so a (possibly stale) `MISSION_LOCKED` never blocks the ask;
    /// the server still refuses while a teammate holds the wheel.
    unsafe fn drive_handoff(&mut self, c: &Ctx) {
        let driving = self.local.filter(|l| l.seat == DRIVER_SEAT && l.model != 0);
        let seated_proxy = driving
            .filter(|l| l.net_id != 0 && !self.owned.iter().any(|o| o.net_id == l.net_id))
            .map(|l| l.net_id);
        // Entering a proxy's empty driver seat: ask from the door-grab frame on.
        let entering_proxy = || {
            let vid = self.entering?;
            let net_id = self.net_id_of(vid);
            if net_id == 0 || self.owned.iter().any(|o| o.net_id == net_id) {
                return None;
            }
            // SAFETY: as `tick`.
            unsafe {
                let trying_seat = call(Native::GetSeatPedIsTryingToEnter, Args::new().entity(c.me)).map_or(0, |r| r[0] as i32);
                (exists(vid) && trying_seat == i32::from(DRIVER_SEAT) && in_seat(vid, DRIVER_SEAT).is_none()).then_some(net_id)
            }
        };
        let proxy_driven = seated_proxy.or_else(entering_proxy);
        if let Some(net_id) = self.control.due(proxy_driven, c.now) {
            push_game_event(IpcEvent::vehicle_request_control(net_id, DRIVER_SEAT));
        }
        if c.local_id == 0 {
            return;
        }
        let seated_unshared = driving.filter(|l| l.net_id == 0).map(|l| (l.id, l.model, l.kind));
        let candidate = seated_unshared.or_else(|| {
            let vid = self.entering?;
            let net_id = self.net_id_of(vid);
            // SAFETY: as `tick`.
            unsafe {
                if !exists(vid) {
                    return None;
                }
                let trying_seat = call(Native::GetSeatPedIsTryingToEnter, Args::new().entity(c.me)).map_or(-1, |r| r[0] as i32);
                let model = model_of(vid);
                if !vehicle::should_preregister_entering(net_id, model, trying_seat) {
                    return None;
                }
                let kind = self.kind_of(model, 0, c.now);
                Some((vid, model, kind))
            }
        });
        let Some((vid, model, kind)) = candidate else { return };
        if let Some(tag) = self.registrar.due(c.local_id, vid, model, c.now) {
            // SAFETY: as `tick`.
            let (at, h) = unsafe { (coords(vid), heading(vid)) };
            if let Some(at) = at {
                let promoted_pop_net_id = c
                    .mirror_pop_ids
                    .iter()
                    .find_map(|&(e, nid)| (e == vid).then_some(nid))
                    .unwrap_or(0);
                push_game_event(IpcEvent::vehicle_register_promoted(
                    tag,
                    model,
                    kind as u8,
                    at,
                    h.unwrap_or(0.0),
                    promoted_pop_net_id,
                ));
            }
        }
    }

    /// Owned vehicles: still here (else despawned), still ours (the slots say).
    unsafe fn keep_owned(&mut self, c: &Ctx, veh_damages: &mut crate::veh_damage::VehDamageLedger) {
        let mut gone = Vec::new();
        for o in &mut self.owned {
            crash::push(c.now as u32, phase::VEHICLE_OWNED, u64::from(o.net_id), o.id[0]);
            // SAFETY: as `tick`.
            if unsafe { !exists(o.id) } {
                gone.push(o.net_id);
            } else if o.kind == VehicleKind::Boat {
                // SAFETY: as `tick`.
                let has_driver = unsafe { in_seat(o.id, DRIVER_SEAT) }.is_some();
                if o.had_driver && !has_driver {
                    // The engine can auto-anchor an empty boat on driver exit; release immediately.
                    o.unanchored = false;
                }
                o.had_driver = has_driver;
                if !o.unanchored {
                    // SAFETY: as `tick`.
                    unsafe { unanchor_boat(o.id) };
                    o.unanchored = true;
                }
            }
        }
        for net_id in gone {
            self.owned.retain(|o| o.net_id != net_id);
            self.recent_despawns.record(net_id, c.now);
            log!("vehicle #{net_id}: gone from this world; despawned");
            push_game_event(IpcEvent::vehicle_despawn(net_id));
        }
        // Symmetric safety net: if the authoritative VehicleSlot table says another player
        // owns this vehicle after our handoff grace window elapsed, demote to proxy so this
        // client never simulates a frozen duplicate while the real owner drives away.
        let mut idx = 0;
        while idx < self.owned.len() {
            let o = self.owned[idx];
            let remote_owner = c
                .slots
                .iter()
                .find(|s| s.active != 0 && s.net_id == o.net_id && s.owner_id != 0 && s.owner_id != c.local_id)
                .map(|s| s.owner_id);
            if let Some(new_owner) = remote_owner
                && c.now - o.owned_since_ms >= vehicle::OWNERSHIP_HANDOFF_GRACE_MS
            {
                let o = self.owned.remove(idx);
                veh_damages.change_owner(o.net_id, false, c.now);
                log!("vehicle #{}: registry confirms player #{new_owner} owns it; demoted to proxy", o.net_id);
                let mut p = Proxy::new(o.net_id, 0, o.kind);
                // SAFETY: as `tick`.
                p.model = unsafe { model_of(o.id) };
                p.car = Car::Here { model: p.model, entity: 0, id: o.id, adopted: true };
                // SAFETY: as `tick`.
                if unsafe { exists(o.id) && collision_loaded(o.id) } {
                    p.gate = CollisionGate::adopted_settled(o.id);
                }
                self.proxies.push(p);
                continue;
            }
            idx += 1;
        }
    }

    /// Every shared vehicle not simulated here: realized near, steered, let go far.
    unsafe fn run_proxies(
        &mut self,
        c: &Ctx,
        col_req: &mut vehicle::CollisionRequestScheduler,
        veh_damages: &mut crate::veh_damage::VehDamageLedger,
    ) {
        self.recent_despawns
            .prune(|nid| c.slots.iter().any(|s| s.active != 0 && s.net_id == nid), c.now);
        // Forget proxies the registry no longer lists.
        let mut i = 0;
        while i < self.proxies.len() {
            let listed = c.slots.iter().any(|s| s.active != 0 && s.net_id == self.proxies[i].net_id);
            let far_away = self.proxies[i].car.here().is_some_and(|id| {
                // SAFETY: as `tick`.
                let d = unsafe { coords(id) }.zip(c.local_pos).map(|(a, b)| far(a, b));
                d.is_some_and(|d| d > vehicle::despawn_range(self.proxies[i].kind))
                    && self.local.map(|l| l.id) != Some(id)
                    && self.entering != Some(id)
                    && c.boarding_veh != Some(id)
            });
            if !listed || far_away {
                let mut p = self.proxies.remove(i);
                // SAFETY: as `tick`.
                unsafe { self.release_proxy(&mut p, c.in_mission, veh_damages) };
                continue;
            }
            i += 1;
        }
        for slot in c.slots.iter().filter(|s| s.active != 0 && s.net_id != 0 && s.model != 0) {
            if self.owned.iter().any(|o| o.net_id == slot.net_id) || self.recent_despawns.contains(slot.net_id) {
                continue;
            }
            // Never a duplicate of the vehicle the local player sits in or is entering:
            // a registration whose answer was missed (or a vehicle already shared) binds it here.
            if self.bound(slot.net_id).is_none() && !self.proxies.iter().any(|p| p.net_id == slot.net_id) {
                let mine = vehicle::role(slot.owner_id, c.local_id) == Role::Owner;
                let by_tag = if mine && slot.tag >> 24 == u32::from(c.local_id) { self.registrar.take(slot.tag) } else { None };
                // SAFETY: as `tick`.
                let ride = self.local.filter(|l| {
                    unsafe { coords(l.id) }.is_some_and(|p| vehicle::matches_local_bind(l.net_id, l.model, p, slot.model, slot.pos))
                });
                let entering_ride = self.entering.filter(|&vid| {
                    let net_id = self.net_id_of(vid);
                    // SAFETY: as `tick`.
                    unsafe {
                        exists(vid)
                            && coords(vid).is_some_and(|p| vehicle::matches_local_bind(net_id, model_of(vid), p, slot.model, slot.pos))
                    }
                });
                let found = by_tag
                    .map(|(id, _)| id)
                    .or(ride.map(|l| l.id))
                    .or(entering_ride)
                    .filter(|id| unsafe { exists(*id) });
                if let Some(id) = found {
                    // SAFETY: as `tick`.
                    let kind = unsafe { self.kind_of(slot.model, slot.kind, c.now) };
                    if mine {
                        log!("vehicle #{}: bound to the local vehicle (owned here)", slot.net_id);
                        self.owned.push(Owned::new(slot.net_id, id, kind, false, c.now));
                    } else {
                        log!("vehicle #{}: bound to the local vehicle (a proxy until control is handed over)", slot.net_id);
                        let mut p = Proxy::new(slot.net_id, slot.model, kind);
                        p.car = Car::Here { model: slot.model, entity: 0, id, adopted: true };
                        // SAFETY: as `tick`.
                        if unsafe { collision_loaded(id) } {
                            p.gate = CollisionGate::adopted_settled(id);
                        }
                        self.proxies.push(p);
                    }
                    continue;
                }
            }
            let slot_kind = VehicleKind::from_u8(slot.kind).unwrap_or_default();
            let near = c.local_pos.is_some_and(|p| far(p, slot.pos) < vehicle::spawn_range(slot_kind));
            let idx = match self.proxies.iter().position(|p| p.net_id == slot.net_id) {
                Some(i) => i,
                None if near => {
                    // SAFETY: as `tick`.
                    let kind = unsafe { self.kind_of(slot.model, slot.kind, c.now) };
                    self.proxies.push(Proxy::new(slot.net_id, slot.model, kind));
                    self.proxies.len() - 1
                }
                None => continue,
            };
            crash::push(c.now as u32, phase::VEHICLE_PROXY, u64::from(slot.net_id), slot.model);
            // SAFETY: as `tick`.
            unsafe { self.step_proxy(idx, slot, c, col_req) };
        }
        // A proxy the registry says is ours now (migration) and is here: owned.
        // Skip stale same-tick slot echoes right after `VehicleOwnerChanged` handed it away.
        let mut i = 0;
        while i < self.proxies.len() {
            let slot_opt = c.slots.iter().find(|s| s.active != 0 && s.net_id == self.proxies[i].net_id);
            let ours = slot_opt.is_some_and(|s| vehicle::role(s.owner_id, c.local_id) == Role::Owner);
            if self.proxies[i].handed_away_ms != f64::MIN {
                if !ours {
                    // The IPC slot table caught up with the remote owner: clear the guard.
                    self.proxies[i].handed_away_ms = f64::MIN;
                } else if c.now - self.proxies[i].handed_away_ms < vehicle::OWNERSHIP_HANDOFF_GRACE_MS {
                    i += 1;
                    continue;
                } else {
                    self.proxies[i].handed_away_ms = f64::MIN;
                }
            }
            if let (true, Some(id)) = (ours, self.proxies[i].car.here()) {
                let p = self.proxies.remove(i);
                // SAFETY: as `tick`.
                unsafe {
                    if p.visuals.burnout_asserted()
                        && rt::local_vehicle_caps(rt::live_vehicle_record(p.record, id), p.local_kind)
                            .is_verified_wheeled()
                    {
                        call(Native::SetVehicleBurnout, Args::new().entity(id).flag(false));
                    }
                    let_go(id);
                    let local_in = self.local.is_some_and(|l| l.id == id)
                        || self.entering == Some(id)
                        || c.boarding_veh == Some(id);
                    let is_mission = c.in_mission && asks(Native::IsEntityAMissionEntity, id);
                    maybe_unlock_coop_locked(id, veh_damages, local_in, is_mission, false);
                }
                veh_damages.change_owner(p.net_id, true, c.now);
                log!("vehicle #{}: owned by this game now; simulated here", p.net_id);
                self.owned.push(Owned::new(p.net_id, id, p.kind, true, c.now));
                continue;
            }
            i += 1;
        }
    }

    unsafe fn step_proxy(&mut self, idx: usize, slot: &VehicleSlot, c: &Ctx, col_req: &mut vehicle::CollisionRequestScheduler) {
        // SAFETY (whole body): as `tick`.
        unsafe {
            let bound: Vec<Entity> = self.owned.iter().map(|o| o.id).chain(self.proxies.iter().filter_map(|p| p.car.here())).collect();
            let local_vid = self.local.map(|l| l.id);
            let target_heading = slot.rot[2].rem_euclid(std::f32::consts::TAU);
            if self.proxies[idx].car.here().is_none() {
                if !c.can_spawn {
                    return;
                }
                // Adopt the closest alive matching vehicle (comparing open-world mirrors and
                // nearby street cars by true distance so a just-promoted mirror sitting at 0 m
                // always beats an unrelated mirror parked farther down the block); ask for a new
                // vehicle only when none is eligible.
                if matches!(self.proxies[idx].car, Car::None) {
                    let kind = self.proxies[idx].kind;
                    let mirror_candidates: Vec<MirrorCandidate> = c
                        .mirrors
                        .iter()
                        .filter(|(id, _, model)| {
                            *model == slot.model
                                && !bound.contains(id)
                                && local_vid != Some(*id)
                                && self.entering != Some(*id)
                                && exists(*id)
                        })
                        .filter_map(|&(id, record, model)| {
                            let at = coords(id)?;
                            let alive = vehicle_adoptable_alive(id);
                            Some(MirrorCandidate { record, id, model, at, alive })
                        })
                        .collect();
                    let near = nearby_vehicles(slot.model, slot.pos, kind, &bound, local_vid, self.entering, c.me);
                    match vehicle::select_proxy_adoption(&mirror_candidates, &near, slot.model, slot.pos, kind) {
                        Some(AdoptionPick::Mirror { record, id, dist: d }) => {
                            let p = &mut self.proxies[idx];
                            let mut w = LiveCars { asked: &mut self.asked_models };
                            p.car.adopt(&mut w, slot.model, record, id);
                            p.record = record;
                            p.warp.reset();
                            p.steer_bias = f32::NAN;
                            p.last_step_ms = None;
                            p.prev_rot = None;
                            p.rot_vel = [0.0; 3];
                            p.handbrake = None;
                            p.siren = None;
                            p.engine_on = None;
                            p.visuals.reset();
                            p.unanchored = false;
                            p.gate = if collision_loaded(id) { CollisionGate::adopted_settled(id) } else { CollisionGate::default() };
                            log!("vehicle #{}: promoted the open-world mirror {:#x} {d:.1} m away in place (no duplicate)", p.net_id, slot.model);
                        }
                        Some(AdoptionPick::Street(n)) => {
                            if let Some(drv) = n.npc_driver
                                && exists(drv)
                                && drv != c.me
                                && !asks(Native::IsPedAPlayer, drv)
                            {
                                // The wheel is vacant on this very frame: out of the seat and
                                // beside the driver door, never dragging the car down the block.
                                call(Native::ClearPedTasksImmediately, Args::new().entity(drv).flag(false).flag(true));
                                let yaw = rotation(n.id)[2];
                                if yaw.is_finite() {
                                    put(drv, vehicle::driver_door_point(n.at, yaw, vehicle::NPC_EJECT_BESIDE_M));
                                }
                                if slot.vel[0].hypot(slot.vel[1]) < vehicle::PARKED_SPEED_MS {
                                    set_velocity(n.id, [0.0; 3]);
                                }
                            }
                            let p = &mut self.proxies[idx];
                            let mut w = LiveCars { asked: &mut self.asked_models };
                            p.car.adopt(&mut w, slot.model, n.record, n.id);
                            p.record = n.record;
                            p.warp.reset();
                            p.steer_bias = f32::NAN;
                            p.last_step_ms = None;
                            p.prev_rot = None;
                            p.rot_vel = [0.0; 3];
                            p.handbrake = None;
                            p.siren = None;
                            p.engine_on = None;
                            p.visuals.reset();
                            p.unanchored = false;
                            p.gate = if collision_loaded(n.id) {
                                CollisionGate::adopted_settled(n.id)
                            } else {
                                CollisionGate::default()
                            };
                            log!(
                                "vehicle #{}: adopted street {:#x} already here ({}, no duplicate)",
                                p.net_id,
                                slot.model,
                                if n.npc_driver.is_some() { "ejected ambient driver" } else { "empty" }
                            );
                        }
                        None => {
                            if !c.pool_ok || !self.spawn_gate.take(c.now, VEHICLE_SPAWN_MIN_MS) {
                                return;
                            }
                        }
                    }
                }
                if self.proxies[idx].car.here().is_none() {
                    let p = &mut self.proxies[idx];
                    let mut w = LiveCars { asked: &mut self.asked_models };
                    let Some(id) = p.car.step(&mut w, slot.model, slot.pos, target_heading, c.now) else { return };
                    p.record = p.car.record().unwrap_or(0);
                    p.warp.reset();
                    p.steer_bias = f32::NAN;
                    p.last_step_ms = None;
                    p.prev_rot = None;
                    p.rot_vel = [0.0; 3];
                    p.visuals.reset();
                    p.unanchored = false;
                    let spawn_in_water = p.kind == VehicleKind::Boat
                        && call(Native::GetEntitySubmergedLevel, Args::new().entity(id))
                            .map(float_of)
                            .is_some_and(|s| s > 0.01);
                    if !collision_loaded(id) && vehicle::needs_ground_collision_gate(p.kind, spawn_in_water) {
                        log!("vehicle #{}: proxy here ({:#x}, {}), held until its ground loads", p.net_id, slot.model, p.kind.name());
                        p.gate = CollisionGate::default();
                        return;
                    }
                    // Its ground is already loaded (usual near the local player): no freeze and no
                    // hold, physics from this very tick (engine, rotation, velocity below), so the
                    // car moves with real wheel spin and suspension from frame 0.
                    call(Native::SetEntityLoadCollisionFlag, Args::new().entity(id).flag(true));
                    let spawn_rec = rt::live_vehicle_record(p.record, id);
                    p.record = spawn_rec.unwrap_or(0);
                    let spawn_caps = rt::local_vehicle_caps(spawn_rec, p.local_kind);
                    if spawn_caps.known_kind.is_some() {
                        p.local_kind = spawn_caps.known_kind;
                    }
                    if spawn_caps.is_verified_wheeled()
                        && vehicle::may_ground(p.kind, false, false)
                        && slot.vel[0].hypot(slot.vel[1]) < vehicle::SETTLE_GROUND_MAX_SPEED_MS
                    {
                        call(Native::SetVehicleOnGroundProperly, Args::new().entity(id).flag(false).int(0).flag(false));
                    }
                    p.gate = CollisionGate::adopted_settled(id);
                    log!("vehicle #{}: proxy here ({:#x}, {}), ground already loaded: driving at once", p.net_id, slot.model, p.kind.name());
                }
            }
            let p = &mut self.proxies[idx];
            let Some(vid) = p.car.here() else { return };
            if !exists(vid) {
                p.car = Car::None;
                p.record = 0;
                p.local_kind = None;
                p.warp.reset();
                p.steer_bias = f32::NAN;
                p.last_step_ms = None;
                p.prev_rot = None;
                p.rot_vel = [0.0; 3];
                p.visuals.reset();
                p.unanchored = false;
                return;
            }
            let live_rec = rt::live_vehicle_record(p.record.max(p.car.record().unwrap_or(0)), vid);
            p.record = live_rec.unwrap_or(0);
            let caps = rt::local_vehicle_caps(live_rec, p.local_kind);
            if caps.known_kind.is_some() {
                p.local_kind = caps.known_kind;
            }
            let verified_wheeled = caps.is_verified_wheeled();
            let wheeled_drivetrain = caps.can_use_wheeled_drivetrain();
            let Some(here) = coords(vid) else { return };
            let dt_s = match p.last_step_ms.replace(c.now) {
                Some(prev) if c.now > prev => ((c.now - prev) / 1000.0).clamp(0.001, 0.10) as f32,
                _ => vehicle::DEFAULT_DT_S,
            };
            let local_inside = local_vid == Some(vid);
            let entering = self.entering == Some(vid) || c.boarding_veh == Some(vid);
            let local_driver = local_inside && self.local.is_some_and(|l| l.seat == DRIVER_SEAT);
            let want_siren = slot.flags & vflag::SIRENS != 0;
            let want_engine = (slot.flags & vflag::ENGINE_ON != 0) || want_siren;
            if p.engine_on != Some(want_engine) {
                if p.engine_on == Some(true) && !want_engine && (p.kind == VehicleKind::Boat || caps.is_verified_boat()) {
                    // Driver exited the boat: re-release any engine auto-anchor so the hull floats in sync.
                    p.unanchored = false;
                }
                p.engine_on = Some(want_engine);
                // `disableAutoStart`: no hotwire / kick-start animation for a seated stand-in.
                call(
                    Native::SetVehicleEngineOn,
                    Args::new().entity(vid).flag(want_engine).flag(true).flag(!want_engine),
                );
            }
            if caps.is_verified_boat() && !p.unanchored {
                unanchor_boat(vid);
                p.unanchored = true;
            }

            // 1. The zero-clipping collision gate (never frozen under the local player, and
            // never ground-frozen for boats floating in open water where seabed mesh is absent).
            let in_water = (p.kind == VehicleKind::Boat || caps.is_verified_boat())
                && call(Native::GetEntitySubmergedLevel, Args::new().entity(vid))
                    .map(float_of)
                    .is_some_and(|s| s > 0.01);
            let allow_ground_freeze =
                !(local_inside || entering) && vehicle::needs_ground_collision_gate(p.kind, in_water);
            let gate = p.gate.step(vid, collision_loaded(vid), allow_ground_freeze, c.now);
            if gate.set_frozen == Some(true) {
                self.health_delta.col_holds = self.health_delta.col_holds.saturating_add(1);
            }
            if gate.timed_out {
                self.health_delta.col_timeouts = self.health_delta.col_timeouts.saturating_add(1);
            }
            if gate.set_load_flag {
                call(Native::SetEntityLoadCollisionFlag, Args::new().entity(vid).flag(true));
            }
            if gate.request_collision {
                col_req.consider(u64::from(slot.net_id), slot.pos);
            }
            if let Some(f) = gate.set_frozen {
                freeze(vid, f);
            }
            if gate.ground_now && verified_wheeled && vehicle::may_ground(p.kind, p.car.adopted(), local_inside) {
                call(Native::SetVehicleOnGroundProperly, Args::new().entity(vid).flag(false).int(0).flag(false));
            }
            if matches!(gate.mode, CollisionMode::SpawnHold | CollisionMode::RuntimeHold) {
                p.warp.reset();
                // Frozen: glided by coordinates, never dropped through an unloaded road.
                // Aircraft and boats keep full 3D pitch/roll/yaw so distant planes keep
                // banking and climbing even past ground-collision range (~150 m).
                if slot.age_ms != u32::MAX {
                    put(vid, vehicle::glide_pos(here, slot.pos));
                    if vehicle::hold_rotation_3d(p.kind) {
                        set_rotation(vid, [slot.rot[0], slot.rot[1], target_heading]);
                    } else {
                        call(Native::SetEntityHeading, Args::new().entity(vid).float(target_heading));
                    }
                }
                return;
            }

            // 2. The local player drives it: control is being handed over; clear ECS controls & remote visuals.
            if local_driver {
                p.warp.reset();
                let _ = rt::clear_vehicle_controls_safe(live_rec, vid);
                if p.visuals != VehicleVisualSync::default() {
                    clear_vehicle_visuals(vid, p.visuals.burnout_asserted() && verified_wheeled);
                    p.visuals.reset();
                }
                p.steer_bias = 0.0;
                p.handbrake = Some(false);
                return;
            }

            // 3. Boarding: solid collisions stay intact when walking up to cars or standing
            // on boat decks/roofs. Only disable collision (for this frame only) while the local
            // player is actively executing the door-entry animation into a non-boat vehicle from
            // ground level, and hold the proxy still while they climb in.
            match vehicle::boarding(p.kind, entering, c.local_pos, here) {
                Boarding::Solid => {}
                Boarding::Entering { disable_collision } => {
                    p.warp.reset();
                    if disable_collision {
                        no_collision_this_frame(c.me, vid);
                    }
                    set_velocity(vid, [0.0, 0.0, 0.0]);
                    set_handbrake(p, vid, true);
                    return;
                }
            }
            if slot.age_ms == u32::MAX {
                // No state from its owner yet: hold where it is.
                p.warp.reset();
                set_handbrake(p, vid, true);
                return;
            }

            // 4. Far off: put in place only after sustained divergence hysteresis (>= 400 ms)
            // or instantaneous (> 85 m) cross-map teleport; progressive elastic catch-up glides
            // 4..55 m cornering offsets smoothly back onto trajectory without teleporting.
            let speed = slot.vel[0].hypot(slot.vel[1]);
            let warp_gap = vehicle::warp_error(p.kind, here, slot.pos);
            let warp_limit = vehicle::warp_limit_for_speed(local_inside, speed);
            if p.warp.should_warp(warp_gap, warp_limit, c.now) {
                let on_deck_or_roof = c.local_pos.is_some_and(|l| l[2] > here[2] + vehicle::DECK_HEIGHT_OFFSET_M);
                if p.kind != VehicleKind::Boat
                    && !on_deck_or_roof
                    && vehicle::someone_at(slot.pos, 3.0, c.on_foot)
                    && !local_inside
                {
                    no_collision_this_frame(c.me, vid);
                }
                p.warps += 1;
                self.health_delta.warps = self.health_delta.warps.saturating_add(1);
                if warp_gap.is_finite() && warp_gap > self.health_delta.max_warp_gap_m {
                    self.health_delta.max_warp_gap_m = warp_gap;
                }
                if p.warps <= 3 || p.warps.is_multiple_of(50) {
                    log!("vehicle #{}: proxy {:.1} m off; put in place ({}x)", p.net_id, warp_gap, p.warps);
                }
                let mut target_pos = slot.pos;
                if verified_wheeled
                    && let Some(gz) = probe_ground_z([slot.pos[0], slot.pos[1], slot.pos[2] + 1.5])
                    && (gz - slot.pos[2]).abs() < 4.0
                {
                    target_pos[2] = gz + 0.15;
                }
                p.steer_bias = vehicle::dequantize_steer(slot.steer_i8);
                place(vid, target_pos, target_heading);
                if verified_wheeled && vehicle::may_ground(p.kind, false, local_inside) {
                    call(Native::SetVehicleOnGroundProperly, Args::new().entity(vid).flag(false).int(0).flag(false));
                }
                set_rotation(vid, [slot.rot[0], slot.rot[1], target_heading]);
                set_velocity(vid, slot.vel);
                p.prev_rot = None;
                p.rot_vel = [0.0; 3];
                return;
            }

            // 5. Compute smoothed front-wheel steering, live angular velocity, native ECS
            // drivetrain controls (`steering`, `throttle`, `brake`, `handbrake`), and
            // non-warp physics convergence (angular + linear impulses).
            let cur_rot = rotation(vid);
            if cur_rot.iter().all(|r| r.is_finite()) {
                if let Some(pr) = p.prev_rot
                    && dt_s >= 0.004
                {
                    let inst = [
                        (vehicle::turn(pr[0], cur_rot[0]) / dt_s).clamp(-8.0, 8.0),
                        (vehicle::turn(pr[1], cur_rot[1]) / dt_s).clamp(-8.0, 8.0),
                        (vehicle::turn(pr[2], cur_rot[2]) / dt_s).clamp(-8.0, 8.0),
                    ];
                    let alpha = (1.0 - (-20.0 * dt_s).exp()).clamp(0.08, 1.0);
                    for (dst, src) in p.rot_vel.iter_mut().zip(inst) {
                        *dst += (src - *dst) * alpha;
                    }
                }
                p.prev_rot = Some(cur_rot);
            } else {
                p.prev_rot = None;
                p.rot_vel = [0.0; 3];
            }
            let cur_heading = if cur_rot[2].is_finite() {
                cur_rot[2].rem_euclid(std::f32::consts::TAU)
            } else {
                heading(vid).unwrap_or(target_heading)
            };
            let yaw_rate = f32::from(slot.yaw_rate_mrad) / 1000.0;
            p.steer_bias = vehicle::smooth_steer_bias(
                p.steer_bias,
                slot.steer_i8,
                here,
                cur_heading,
                slot.pos,
                slot.vel,
                target_heading,
                yaw_rate,
                dt_s,
            );
            let want_brake_lights = slot.flags & vflag::BRAKE_LIGHTS != 0;
            if want_brake_lights || p.brake_lights == Some(true) {
                call(Native::SetVehicleBrakeLights, Args::new().entity(vid).flag(want_brake_lights));
                p.brake_lights = Some(want_brake_lights);
            }
            if p.siren != Some(want_siren) {
                p.siren = Some(want_siren);
                call(Native::SetVehicleSiren, Args::new().entity(vid).flag(want_siren));
                call(Native::SetSirenWithNoDriver, Args::new().entity(vid).flag(want_siren));
            }
            let vis_plan = p.visuals.step(slot.flags, verified_wheeled, c.now);
            if !vis_plan.is_empty() {
                let applied = apply_vehicle_visual_plan(vid, vis_plan, verified_wheeled);
                self.health_delta.visual_applies = self.health_delta.visual_applies.saturating_add(applied);
            }

            // 6. Drive wheeled proxies natively: inject ECS controls (`steering`, `throttle`,
            // `brake`, `handbrake`) fail-closed, wake wheel spin via `SET_VEHICLE_FORWARD_SPEED`,
            // then apply 3D velocity preserving grounded suspension Z bounce and lateral drift velocity.
            let on_ground = if verified_wheeled {
                vehicle::is_wheeled_grounded(p.kind, wheels_down(vid), here[2], slot.pos[2], slot.rot, slot.vel[2])
            } else {
                true
            };
            let current = physics_velocity_of(vid).unwrap_or([f32::NAN; 3]);
            let s = vehicle::steer_with_dt(p.kind, slot.pos, slot.vel, here, current, on_ground, dt_s);
            let drive = vehicle::proxy_drive_controls(p.kind, slot.flags, slot.vel, current, s.velocity, cur_heading, on_ground, s.handbrake);
            let handbrake_f = if s.handbrake { 1.0 } else { 0.0 };
            let write = match live_rec {
                Some(rec) => rt::set_vehicle_controls(rec, p.steer_bias, drive.throttle, drive.brake, handbrake_f),
                None => VehicleControlWrite::UnknownOrUnavailable,
            };
            debug_assert!(!vehicle::should_invoke_steer_bias_fallback(write));
            if write == VehicleControlWrite::Applied {
                p.handbrake = Some(s.handbrake);
            }
            let airborne = verified_wheeled && !on_ground;
            // Orientation via non-warp inertia-scaled angular impulse (`forceType = 5`) so
            // grounded cars & bikes never hit `SetEntityRotation(bWarp = 1)` (which resets
            // vehicle wheel-contact state in 1.0.2.1); falls back to `SetEntityRotation`
            // only for airborne jumps, rollovers, extreme spinouts, or unavailable native.
            let want_rot = [slot.rot[0], slot.rot[1], target_heading];
            let someone_on_deck = vehicle::someone_on_vehicle_deck(p.kind, here, c.on_foot);
            let mut applied_orientation = true;
            match vehicle::angular_drive_plan(p.kind, airborne, cur_rot, p.rot_vel, want_rot, slot.vel, yaw_rate, dt_s) {
                OrientationDrive::Free => {}
                OrientationDrive::AngularImpulse { delta_rad_s, local_frame } => {
                    applied_orientation = apply_force_com(vid, vehicle::FORCE_TYPE_ANGULAR_IMPULSE, delta_rad_s, local_frame, true);
                }
                OrientationDrive::LocalInertiaImpulse { delta_rad_s } => {
                    if let Some(inertia) = rt::entity_local_inertia(p.record) {
                        let impulse = [
                            delta_rad_s[0] * inertia[0],
                            delta_rad_s[1] * inertia[1],
                            delta_rad_s[2] * inertia[2],
                        ];
                        applied_orientation = apply_force_com(vid, vehicle::FORCE_TYPE_ANGULAR_IMPULSE, impulse, true, false);
                    } else if p.kind == VehicleKind::Boat {
                        // Boat rigid body asleep: keep deck safe while anyone stands on it,
                        // otherwise fall back to smooth `SetEntityRotation(..., bUpdatePhysics=true)`
                        // so empty stopped boats never get stuck rotated off-heading/pitch/roll.
                        applied_orientation = !vehicle::boat_asleep_orientation_fallback(someone_on_deck, cur_rot, want_rot);
                    } else {
                        applied_orientation = false;
                    }
                }
                OrientationDrive::SnapRotation(r) => {
                    set_rotation(vid, r);
                    p.prev_rot = Some(r);
                    p.rot_vel = [0.0; 3];
                }
            }
            if !applied_orientation {
                match vehicle::rotation_plan_with_dynamics(p.kind, airborne, cur_rot, want_rot, slot.vel, yaw_rate, dt_s) {
                    RotationPlan::Nothing => {}
                    RotationPlan::Heading(h) => {
                        let preserved = vehicle::preserve_slope_rotation(cur_rot, want_rot, h, dt_s);
                        set_rotation(vid, preserved);
                    }
                    RotationPlan::Full(r) => set_rotation(vid, r),
                }
            }
            // Stopped/empty vehicle collider alignment: when handbrake or a sleeping rigid body
            // stalls a parked car or floating boat off-target (with no player inside or on deck),
            // smoothly lock BOTH visual mesh and physics collider into agreement with the owner.
            if let Some(align) = vehicle::stationary_align_pose(
                p.kind,
                slot.vel,
                current,
                here,
                slot.pos,
                cur_rot,
                want_rot,
                local_inside,
                someone_on_deck,
                dt_s,
            ) {
                if let Some(next_pos) = align.pos {
                    put(vid, next_pos);
                }
                if let Some(next_rot) = align.rot {
                    set_rotation(vid, next_rot);
                }
            }
            // Linear convergence: wake drivetrain from dead stop once; while rolling on wheels
            // or floating on water, apply a non-interrupting linear impulse (`dvz = 0` inside
            // the suspension/buoyancy window) so wheel springs, hull buoyancy & deck footing run untouched.
            if wheeled_drivetrain && let Some(fwd_speed) = drive.wheel_wake_speed {
                call(Native::SetVehicleForwardSpeed, Args::new().entity(vid).float(fwd_speed).flag(false));
            } else if let Some(dv) = vehicle::linear_impulse_delta(
                p.kind,
                on_ground,
                s.handbrake,
                current,
                s.velocity,
                here[2],
                slot.pos[2],
                slot.vel[2],
            ) {
                if !apply_force_com(vid, vehicle::FORCE_TYPE_LINEAR_IMPULSE, dv, false, true) {
                    set_velocity(vid, s.velocity);
                }
            } else {
                set_velocity(vid, s.velocity);
            }
        }
    }

    /// The local snapshot's vehicle part: owned vehicles (the one ridden
    /// first, then the nearest) and the local seat (including frame-0 boarding
    /// into a shared vehicle so teammates see the full door-opening animation).
    unsafe fn published(&mut self, c: &Ctx) -> Published {
        let mut out = Published::default();
        if let Some(l) = self.local {
            out.vehicle_net_id = l.net_id;
            out.seat = l.seat;
        } else if let Some(vid) = self.entering {
            let net_id = self.net_id_of(vid);
            if net_id != 0 {
                // SAFETY: script thread; verified 2-cell GET_SEAT_PED_IS_TRYING_TO_ENTER.
                let trying = unsafe { call(Native::GetSeatPedIsTryingToEnter, Args::new().entity(c.me)) }.map_or(-3, |r| r[0] as i32);
                if (-1..=MAX_SEATS).contains(&trying) {
                    out.vehicle_net_id = net_id;
                    out.seat = trying as i8;
                }
            }
        }
        if !c.enabled {
            return out;
        }
        let mut order: Vec<(f32, usize)> = self
            .owned
            .iter()
            .enumerate()
            .map(|(idx, o)| {
                let ridden = self.local.is_some_and(|l| l.id == o.id) || self.entering == Some(o.id);
                // SAFETY: as `tick`.
                let d = unsafe { coords(o.id) }.zip(c.local_pos).map_or(f32::MAX, |(a, b)| far(a, b));
                (if ridden { -1.0 } else { d }, idx)
            })
            .collect();
        order.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (dst, (_, idx)) in out.owned.iter_mut().zip(order) {
            let o = &mut self.owned[idx];
            // SAFETY: as `tick`.
            unsafe {
                let Some(pos) = coords(o.id) else { continue };
                let vel = physics_velocity_of(o.id).unwrap_or([0.0; 3]);
                let rot = rotation(o.id);
                if !rot.iter().all(|r| r.is_finite()) {
                    continue;
                }
                let yaw = rot[2].rem_euclid(std::f32::consts::TAU);
                match o.prev_yaw {
                    Some((prev_y, prev_t)) => {
                        let dt = (c.now - prev_t) / 1000.0;
                        if (0.004..0.5).contains(&dt) {
                            let inst_rate = (vehicle::turn(prev_y, yaw) / dt as f32).clamp(-8.0, 8.0);
                            let alpha = (1.0 - (-22.0 * dt as f32).exp()).clamp(0.05, 1.0);
                            o.yaw_rate += (inst_rate - o.yaw_rate) * alpha;
                            o.prev_yaw = Some((yaw, c.now));
                        } else if !(0.0..0.004).contains(&dt) {
                            o.yaw_rate = 0.0;
                            o.prev_yaw = Some((yaw, c.now));
                        }
                    }
                    None => {
                        o.prev_yaw = Some((yaw, c.now));
                    }
                }

                let live_rec = rt::live_vehicle_record(o.record, o.id);
                o.record = live_rec.unwrap_or(0);
                let own_caps = rt::local_vehicle_caps(live_rec, None);
                let own_wheeled = own_caps.is_verified_wheeled();
                let (steer_f, throttle_f, brake_f) = if let Some(rec) = live_rec { rt::vehicle_controls(rec) } else { (0.0, 0.0, 0.0) };
                let driver = in_seat(o.id, DRIVER_SEAT);
                let in_burnout = own_wheeled && asks(Native::IsVehicleInBurnout, o.id);

                let mut flags = vflag::pack_throttle(throttle_f);
                if own_wheeled && wheels_down(o.id) {
                    flags |= vflag::ON_WHEELS;
                }
                if driver.is_some() || in_burnout {
                    flags |= vflag::ENGINE_ON;
                }
                if vel[0].hypot(vel[1]) < vehicle::PARKED_SPEED_MS && !in_burnout && throttle_f.abs() < 0.08 {
                    flags |= vflag::HANDBRAKE;
                }
                if brake_f > 0.10 || in_burnout {
                    flags |= vflag::BRAKE_LIGHTS;
                }
                if asks(Native::IsVehicleSirenOn, o.id) {
                    flags |= vflag::SIRENS;
                }
                flags |= read_vehicle_visual_flags(o.id, driver, own_wheeled, in_burnout);
                // Only a story mission's own vehicle is locked: never one this mod
                // persisted, and never anything in free roam (the title and this mod
                // both mark ordinary player cars as mission entities to keep them).
                if c.in_mission && !o.coop_persisted && asks(Native::IsEntityAMissionEntity, o.id) {
                    flags |= vflag::MISSION_LOCKED;
                }
                *dst = OwnedVehicle {
                    net_id: o.net_id,
                    flags,
                    kind: o.kind as u8,
                    active: 1,
                    time_ms: (c.now as u32).max(1),
                    pos,
                    vel,
                    rot: [rot[0], rot[1], yaw],
                    steer_i8: vehicle::quantize_steer(steer_f),
                    _pad0: 0,
                    yaw_rate_mrad: vehicle::quantize_yaw_rate(o.yaw_rate),
                    _pad1: 0,
                };
            }
        }
        out
    }

    /// Seats a remote player's stand-in `ped` in the shared vehicle `net_id`
    /// (`seat`): whether that vehicle is here (the stand-in rides; it is not
    /// walked). `protected`: the local player and the other stand-ins.
    ///
    /// # Safety
    /// On the script thread; `ped` exists.
    pub unsafe fn seat(&self, ped: Entity, net_id: u32, seat: i8, protected: &[Entity], now: f64) -> bool {
        let Some(vid) = self.bound(net_id) else { return false };
        crash::push(now as u32, phase::VEHICLE_SEAT, u64::from(net_id), ped[0]);
        // SAFETY (whole body): as this function's.
        unsafe {
            if !exists(vid) {
                return false;
            }
            let apart = coords(ped).zip(coords(vid)).map(|(a, b)| far(a, b));
            match vehicle::seat_fix(in_seat(vid, seat), ped, protected, apart) {
                SeatFix::Fine | SeatFix::Blocked => {}
                SeatFix::Reseat { teleport } => {
                    if teleport && let Some(at) = coords(vid) {
                        put(ped, [at[0], at[1], at[2] + 1.0]);
                    }
                    // No entry task (a motorcycle's leg swing / kick-start) may loop on the seated rider.
                    call(Native::ClearPedTasksImmediately, Args::new().entity(ped).flag(false).flag(true));
                    call(Native::SetPedIntoVehicle, Args::new().entity(ped).entity(vid).int(i32::from(seat)));
                    call(Native::SetPedCanBeKnockedOffVehicle, Args::new().entity(ped).int(1));
                }
            }
            true
        }
    }
}

fn set_handbrake(p: &mut Proxy, vid: Entity, on: bool) {
    if p.handbrake != Some(on) {
        // SAFETY: on the script thread (every caller is); fail-closed on absent/unknown Component 0x0C.
        if unsafe { rt::set_vehicle_handbrake_safe((p.record >= 0x1_0000).then_some(p.record), vid, on) } {
            p.handbrake = Some(on);
        }
    }
}

/// Probes ground Z at `at` via `GET_GROUND_Z_AND_NORMAL_FOR_3D_COORD` (4 cells).
pub(super) unsafe fn probe_ground_z(at: Vec3) -> Option<f32> {
    let mut gz = 0.0f32;
    let mut norm = [0.0f32; 4];
    // SAFETY: script thread; verified 4-cell handler at `0x3e8_5910`.
    let ok = unsafe {
        call(
            Native::GetGroundZAndNormalFor3dCoord,
            Args::new().vector(at).cell(&raw mut gz as u64).cell(&raw mut norm as u64),
        )
    }
    .is_some_and(|r| r[0] as u8 != 0);
    (ok && gz.is_finite()).then_some(gz)
}

/// True when `id` is alive and not burning/wrecked (safe to adopt as a live proxy).
unsafe fn vehicle_adoptable_alive(id: Entity) -> bool {
    // SAFETY: script thread; `id` is a live vehicle handle.
    unsafe {
        let dead = asks(Native::IsEntityDead, id);
        let eng = call(Native::GetVehicleEngineHealth, Args::new().entity(id)).map(float_of);
        vehicle::is_adoptable_health(dead, eng)
    }
}

/// The world's vehicles of `model` near `at` (for adoption: empty alive ones first,
/// plus stopped/slow ambient NPC-driven alive street cars right at `at`).
unsafe fn nearby_vehicles(
    model: u64,
    at: Vec3,
    kind: VehicleKind,
    bound: &[Entity],
    local: Option<Entity>,
    entering: Option<Entity>,
    me: Entity,
) -> Vec<Nearby> {
    let mut records = Vec::with_capacity(128);
    // SAFETY (whole body): commands and records of the title on its script thread.
    unsafe {
        rt::each_vehicle(|v| {
            if rt::model_key(v) == Some(model) {
                records.push(v);
            }
        });
        let mut out = Vec::new();
        let search_r = 2.0 * vehicle::adopt_within(kind);
        for r in records {
            let Some(id) = rt::script_id(r) else { continue };
            let Some(c) = coords(id).filter(|c| far(*c, at) < search_r) else { continue };
            if !vehicle_adoptable_alive(id) {
                continue;
            }
            let unbound = !bound.contains(&id) && local != Some(id) && entering != Some(id);
            let driver = in_seat(id, DRIVER_SEAT);
            match driver {
                None => out.push(Nearby::empty(r, id, model, c, unbound)),
                Some(drv)
                    if unbound
                        && drv != me
                        && far(c, at) <= vehicle::adopt_npc_within(kind)
                        && exists(drv)
                        && !asks(Native::IsPedAPlayer, drv) =>
                {
                    let v = physics_velocity_of(id).unwrap_or([f32::INFINITY; 3]);
                    out.push(Nearby::with_npc(r, id, model, c, true, drv, v[0].hypot(v[1])));
                }
                Some(_) => out.push(Nearby::empty(r, id, model, c, false)),
            }
        }
        out
    }
}
