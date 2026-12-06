//! The work on the title's script thread (at most 100 Hz):
//!
//! - every 33 ms: the local player's state (position, speed, heading,
//!   health, model, outfit, gait, flags, vehicle) into the shared file;
//! - every second: clock and weather, and (read only) the other protagonist
//!   (`GET_SECONDARY_PLAYER_PED`) with their model and outfit; character
//!   changes of either are logged;
//! - stand-ins (`LARP_COOP_SPAWN=1` or `SPAWN_ENABLED`, with a live bridge):
//!   one person per remote player, walked on foot, driving their vehicle
//!   ([`crate::vehicle::Car`], steered by velocity, warped beyond
//!   `car_warp_m`), or seated as a passenger in a vehicle here; destroyed
//!   (with their vehicle) when the remote player goes;
//! - `DEDUP_SECONDARY`: the other protagonist's NPC is parked while a
//!   stand-in plays them, and always put back ([`crate::protagonist`]);
//! - `MAP_BLIPS`: a blip per remote player, on a keeper script ([`crate::map`]);
//! - `BESIDE_HOST` (joined): put beside the host once, safely ([`crate::beside`]);
//! - `CLOCK_SYNC` (joined): clock and weather follow the host;
//! - `larp-coop-tune.txt` is read again when it changes ([`crate::tune`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use coop_ipc::{
    AppearanceSnapshot, BridgeToGame, Liveness, MAX_OUTFIT_ITEMS, PlayerSnapshot, RemoteSlot, VehicleSnapshot, WorldSnapshot,
    flags as ipc_flags, get_str,
};

use super::rt::{self, ModelHold, call};
use super::{SAMPLED_MS, clock_ms, try_publish};
use crate::beside::{Beside, BesideAction, Me};
use crate::map::{BLIP_STYLES, BLIPS_EVERY_MS, Keeper, OnKeeper, STYLES_AGAIN_MS, blip_at};
use crate::native::{Args, Entity, Native, entity_of, float_of, vector_of};
use crate::outfit::{self, OutfitStep, OutfitSync};
use crate::protagonist::{self, DedupEvent, LocalRoleSwitch, PedWorld, RoleWatch, SecondaryDedup, StandIn, SwitchEvent, SwitchWorld};
use crate::tune::TuneFile;
use crate::vehicle::{self, Car, CarWorld, DrivePlan, Leave, LeaveTimer, LocalRide, Nearby, Ride, SeatCheck, SeatFix, Seatable};
use crate::walk::{self, ModelFrom, Tune, Vec3, Walk};

const SAMPLE_EVERY_MS: f64 = 33.0;
const SLOW_EVERY_MS: f64 = 1000.0;
const DEDUP_EVERY_MS: f64 = 250.0;
const MODEL_WAIT_MS: f64 = 15_000.0;
const RETRY_MS: f64 = 5_000.0;
const TELEMETRY_EVERY_MS: f64 = 30_000.0;
/// Wait this long after the local player enters the playable world before
/// publishing state or requesting remote models (avoids loading-screen asserts).
const WORLD_SETTLE_MS: f64 = 2_000.0;
/// The bridge counts as alive while its heartbeat moved within this long.
const BRIDGE_FRESH_MS: u64 = 2000;
const CLOCK_SLACK_S: i32 = 90;
const WEATHER_SLACK: f32 = 0.04;

/// Flags of `PlayerState` (`coop_proto::flag`), repeated: the DLL does not
/// link the protocol crate.
mod flag {
    pub const IN_VEHICLE: u16 = 1 << 0;
    pub const JUMPING: u16 = 1 << 1;
    pub const IN_AIR: u16 = 1 << 2;
    pub const SWIMMING: u16 = 1 << 3;
    pub const RAGDOLL: u16 = 1 << 4;
    pub const DEAD: u16 = 1 << 5;
}

/// `LARP_COOP_SPAWN`: 0 unset, 1 forced on, 2 forced off.
static SPAWN_FORCED: AtomicU8 = AtomicU8::new(0);
/// `LARP_COOP_DEDUP_SECONDARY=0`: 1.
static DEDUP_OFF: AtomicU8 = AtomicU8::new(0);
/// `LARP_COOP_EXACT_REMOTE_MODEL=1`: 1.
static EXACT_REMOTE_MODEL: AtomicU8 = AtomicU8::new(0);
/// `LARP_COOP_AUTO_ROLE_SWITCH=0`: 1.
static AUTO_ROLE_SWITCH_OFF: AtomicU8 = AtomicU8::new(0);
static STAND_INS: AtomicU32 = AtomicU32::new(0);
/// Where the tuning file is (set by the worker).
pub static TUNE_PATH: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

pub fn set_spawn_override(v: Option<bool>) {
    SPAWN_FORCED.store(
        match v {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        },
        Ordering::Relaxed,
    );
}

pub fn set_dedup_off(off: bool) {
    DEDUP_OFF.store(u8::from(off), Ordering::Relaxed);
}

pub fn set_exact_remote_model(exact: bool) {
    EXACT_REMOTE_MODEL.store(u8::from(exact), Ordering::Relaxed);
}

pub fn set_auto_role_switch_off(off: bool) {
    AUTO_ROLE_SWITCH_OFF.store(u8::from(off), Ordering::Relaxed);
}

fn spawn_forced() -> Option<bool> {
    match SPAWN_FORCED.load(Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

pub fn stand_ins() -> u32 {
    STAND_INS.load(Ordering::Relaxed)
}

// ---- small command helpers (all: on the script thread) ----

unsafe fn asks(n: Native, e: Entity) -> bool {
    // SAFETY: as the caller's.
    unsafe { call(n, Args::new().entity(e)) }.is_some_and(|r| r[0] as u8 != 0)
}

unsafe fn exists(e: Entity) -> bool {
    // SAFETY: as the caller's.
    unsafe { asks(Native::DoesEntityExist, e) }
}

unsafe fn coords(e: Entity) -> Option<Vec3> {
    // SAFETY: as the caller's.
    let r = unsafe { call(Native::GetEntityCoords, Args::new().entity(e).flag(false)) }?;
    Some(vector_of(r)).filter(|v| v.iter().all(|c| c.is_finite()))
}

unsafe fn heading(e: Entity) -> Option<f32> {
    // SAFETY: as the caller's.
    let r = unsafe { call(Native::GetEntityHeading, Args::new().entity(e)) }?;
    Some(float_of(r)).filter(|h| h.is_finite())
}

unsafe fn model(e: Entity) -> u64 {
    // SAFETY: as the caller's.
    unsafe { call(Native::GetEntityModel, Args::new().entity(e)) }.map_or(0, |r| r[0])
}

unsafe fn velocity_of(e: Entity) -> Option<Vec3> {
    // SAFETY: as the caller's.
    let r = unsafe { call(Native::GetEntitySpeedVector, Args::new().entity(e).flag(false)) }?;
    Some(vector_of(r)).filter(|v| v.iter().all(|c| c.is_finite() && c.abs() < 500.0))
}

unsafe fn put(e: Entity, at: Vec3) {
    // SAFETY: as the caller's.
    unsafe { call(Native::SetEntityCoordsNoOffset, Args::new().entity(e).vector(at).flag(false).flag(false).flag(false).float(0.0)) };
}

unsafe fn place(e: Entity, at: Vec3, h: f32) {
    // SAFETY: as the caller's.
    unsafe {
        put(e, at);
        call(Native::SetEntityHeading, Args::new().entity(e).float(h));
    }
}

unsafe fn freeze(e: Entity, frozen: bool) {
    // SAFETY: as the caller's.
    unsafe { call(Native::FreezeEntityPosition, Args::new().entity(e).flag(frozen)) };
}

/// What nothing may hurt or carry off.
unsafe fn keep(e: Entity) {
    // SAFETY: as the caller's.
    unsafe {
        call(Native::SetEntityAsMissionEntity, Args::new().entity(e).flag(true).flag(true));
        call(Native::SetEntityInvincible, Args::new().entity(e).flag(true));
    }
}

unsafe fn unseat(id: Entity) {
    // SAFETY: as the caller's.
    unsafe { call(Native::ClearPedTasksImmediately, Args::new().entity(id).flag(false).flag(false)) };
}

unsafe fn asks_model(n: Native, model: u64) -> bool {
    // SAFETY: as the caller's.
    unsafe { call(n, Args::new().cell(model)) }.is_some_and(|r| r[0] as u8 != 0)
}

/// The title, as the pure state machines see it.
struct Live;

impl CarWorld for Live {
    fn model_valid(&mut self, m: u64) -> bool {
        // SAFETY (each method): commands of the title on its script thread.
        unsafe { asks_model(Native::IsModelValid, m) }
    }
    fn request_model(&mut self, m: u64) {
        unsafe { call(Native::RequestModel, Args::new().cell(m).flag(false)) };
    }
    fn model_loaded(&mut self, m: u64) -> bool {
        unsafe { asks_model(Native::HasModelLoaded, m) }
    }
    fn release_model(&mut self, m: u64) {
        unsafe { call(Native::SetModelAsNoLongerNeeded, Args::new().cell(m)) };
    }
    fn vehicles(&mut self) -> Vec<usize> {
        let mut out = Vec::with_capacity(256);
        unsafe { rt::each_vehicle(|v| out.push(v)) };
        out
    }
    fn ask_vehicle(&mut self, m: u64, at: Vec3, h: f32) -> bool {
        unsafe { rt::ask_vehicle(m, at, h) }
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
            keep(id);
            call(Native::SetVehicleEngineOn, Args::new().entity(id).flag(true).flag(true).flag(false));
        }
    }
    fn let_go(&mut self, id: Entity) {
        unsafe { call(Native::SetEntityInvincible, Args::new().entity(id).flag(false)) };
    }
    fn destroy(&mut self, record: usize, _id: Entity) {
        unsafe { rt::destroy(record) };
    }
}

/// The world's vehicles of `model` near `at` (for adoption); `taken`: the
/// local player's vehicle and the stand-ins' own.
unsafe fn nearby_vehicles(model: u64, at: Vec3, taken: &[Entity]) -> Vec<Nearby> {
    let mut records = Vec::with_capacity(256);
    // SAFETY (whole body): commands and records of the title on its script thread.
    unsafe {
        rt::each_vehicle(|v| records.push(v));
        let mut out = Vec::new();
        for r in records {
            if rt::model_key(r) != Some(model) {
                continue;
            }
            let Some(id) = rt::script_id(r) else { continue };
            let Some(c) = coords(id).filter(|c| walk::far(*c, at) < 2.0 * vehicle::ADOPT_WITHIN_M) else { continue };
            let driver = call(Native::GetPedInVehicleSeat, Args::new().entity(id).int(-1)).and_then(entity_of);
            out.push(Nearby { record: r, id, model, at: c, free: driver.is_none() && !taken.contains(&id) });
        }
        out
    }
}

/// Who sits in `seat` of vehicle `v`.
unsafe fn in_seat(v: Entity, seat: i8) -> Option<Entity> {
    // SAFETY: as the caller's.
    unsafe { call(Native::GetPedInVehicleSeat, Args::new().entity(v).int(i32::from(seat))) }.and_then(entity_of)
}

impl PedWorld for Live {
    fn secondary(&mut self) -> Option<Entity> {
        // SAFETY (each method): commands of the title on its script thread.
        unsafe { rt::secondary_ped() }
    }
    fn exists(&mut self, id: Entity) -> bool {
        unsafe { exists(id) }
    }
    fn dead(&mut self, id: Entity) -> bool {
        unsafe { asks(Native::IsEntityDead, id) }
    }
    fn coords(&mut self, id: Entity) -> Option<Vec3> {
        unsafe { coords(id) }
    }
    fn freeze(&mut self, id: Entity, frozen: bool) {
        unsafe { freeze(id, frozen) }
    }
    fn place(&mut self, id: Entity, at: Vec3) {
        unsafe { put(id, at) }
    }
}

impl SwitchWorld for Live {
    fn can_switch(&self) -> bool {
        rt::can_people() && rt::has_change_player_ped()
    }
    fn model_number(&mut self, model: u64) -> Option<u32> {
        // SAFETY (each method): commands of the title on its script thread.
        unsafe { rt::model_number(model) }
    }
    fn request_model(&mut self, model: u64) -> bool {
        unsafe { ModelHold::ask(model) }.asked()
    }
    fn model_loaded(&mut self, model: u64) -> bool {
        unsafe { ModelHold::from_parts(model, false).loaded() }
    }
    fn release_model(&mut self, model: u64, asked: bool) {
        let mut h = ModelHold::from_parts(model, asked);
        unsafe { h.release() };
    }
    fn spawn_ped(&mut self, number: u32, pos: Vec3, heading: f32, outfit: u32) -> Option<(usize, Entity)> {
        unsafe {
            let (ped, dress) = rt::make_person(number, pos, heading, 0, outfit)?;
            let id = rt::script_id(ped)?;
            call(Native::SetEntityAsMissionEntity, Args::new().entity(id).flag(true).flag(true));
            rt::set_visible(id, true);
            let vis = rt::is_visible(id);
            log!("auto role switch: spawned local role ped (dress {dress:?}, vis {vis:?}) at {pos:.1?}");
            Some((ped, id))
        }
    }
    fn change_player_ped(&mut self, new_ped: Entity) -> bool {
        unsafe { rt::change_player_ped(new_ped) }
    }
    fn player_ped(&mut self) -> Option<Entity> {
        unsafe { call(Native::PlayerPedId, Args::new()).and_then(entity_of) }
    }
    fn exists(&mut self, id: Entity) -> bool {
        unsafe { exists(id) }
    }
    fn dead(&mut self, id: Entity) -> bool {
        unsafe { asks(Native::IsEntityDead, id) }
    }
    fn coords(&mut self, id: Entity) -> Option<Vec3> {
        unsafe { coords(id) }
    }
    fn park_original(&mut self, id: Entity, at: Vec3) {
        unsafe {
            freeze(id, true);
            rt::set_visible(id, false);
            call(Native::SetEntityInvincible, Args::new().entity(id).flag(true));
            call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(id).flag(true));
            put(id, at);
        }
    }
    fn unpark_original(&mut self, id: Entity, at: Vec3) {
        unsafe {
            put(id, at);
            freeze(id, false);
            rt::set_visible(id, true);
            call(Native::SetEntityInvincible, Args::new().entity(id).flag(false));
            call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(id).flag(false));
        }
    }
    fn destroy_ped(&mut self, ped: usize, id: Entity) {
        unsafe {
            if exists(id) {
                rt::destroy(ped);
            }
        }
    }
}

// ---- stand-ins ----

#[derive(Debug)]
enum Stage {
    None,
    Loading { number: u32, since: f64 },
    Here { ped: usize, id: Entity },
    Failed { until: f64 },
}

struct Avatar {
    player: u8,
    name: String,
    role: u8,
    model: u64,
    outfit: u32,
    hold: ModelHold,
    stage: Stage,
    walk: Option<Walk>,
    told_ms: f64,
    car: Car,
    /// The vehicle the stand-in sits in (its own, or someone else's).
    seated_in: Option<Entity>,
    /// Whether the stand-in was downed to mirror the remote player's `DEAD` flag.
    was_dead: bool,
    /// Last time stand-in visibility/position diagnostics were logged.
    last_diag_ms: f64,
    /// Avoid repeating vehicle-spawn failure logs while in `Car::Failed`.
    car_fail_said: bool,
    /// The remote player's layered items, put on this stand-in a few at a time and read back.
    dressing: OutfitSync,
    /// Earliest time (ms) to try layering synced outfit items onto this stand-in.
    appearance_next_ms: f64,
    /// The grace of its own vehicle after the remote player got out.
    leave: LeaveTimer,
    /// The stand-in's seat, checked against the game.
    seat_check: SeatCheck,
    /// The seat it sits in (or should).
    seat: i8,
    /// The vehicle the local player sits in (any seat), as of this tick.
    local_vehicle: Option<Entity>,
    /// The last vehicle plan logged (by kind).
    plan_said: Option<u8>,
    /// Whether overlapping vehicles were already made not to collide (logged once).
    overlap_said: bool,
}

/// What every stand-in needs to know of this tick.
struct Ctx<'a> {
    local_pos: Option<Vec3>,
    local_ride: Option<LocalRide>,
    /// The local player and every stand-in: never pulled out of a seat.
    protected: &'a [Entity],
    /// The local player's vehicle and the stand-ins' own: never adopted.
    taken: &'a [Entity],
    seats: &'a [Seatable],
    local_last_vehicle: u64,
    can_vehicles: bool,
}

impl Avatar {
    fn new(slot: &RemoteSlot) -> Avatar {
        Avatar {
            player: slot.player_id,
            name: get_str(&slot.name),
            role: slot.role,
            model: 0,
            outfit: 0,
            hold: ModelHold::default(),
            stage: Stage::None,
            walk: None,
            told_ms: f64::MIN,
            car: Car::None,
            seated_in: None,
            was_dead: false,
            last_diag_ms: f64::MIN,
            car_fail_said: false,
            dressing: OutfitSync::default(),
            appearance_next_ms: f64::MIN,
            leave: LeaveTimer::default(),
            seat_check: SeatCheck::default(),
            seat: -1,
            local_vehicle: None,
            plan_said: None,
            overlap_said: false,
        }
    }

    fn here(&self) -> Option<Entity> {
        match self.stage {
            Stage::Here { id, .. } => Some(id),
            _ => None,
        }
    }

    /// The vehicle this stand-in drives here, for passengers.
    fn seatable(&self, state: &PlayerSnapshot) -> Option<Seatable> {
        let id = self.car.here()?;
        (state.flags & flag::IN_VEHICLE != 0 && state.vehicle.seat == -1 && self.seated_in == Some(id))
            .then(|| Seatable { id, model: self.car.model().unwrap_or(0), at: state.vehicle.position })
    }

    unsafe fn remove(&mut self) {
        // SAFETY: on the script thread; touched only while it is there.
        unsafe {
            if let Stage::Here { ped, id } = self.stage
                && exists(id)
            {
                rt::destroy(ped);
            }
            self.hold.release();
        }
        self.let_car_go();
        self.stage = Stage::None;
        self.walk = None;
        self.seated_in = None;
        self.was_dead = false;
        self.car_fail_said = false;
        self.dressing.reset();
        self.appearance_next_ms = f64::MIN;
        self.leave.cancel();
        self.seat_check.clear();
        self.plan_said = None;
    }

    /// Its own vehicle goes; if the local player sits in it, it stays theirs.
    fn let_car_go(&mut self) {
        if self.car.here().is_some() && self.car.here() == self.local_vehicle {
            log!("{}: their vehicle is left to the local player, who sits in it", self.name);
            self.car.detach(&mut Live);
        } else {
            self.car.drop_in(&mut Live);
        }
    }

    unsafe fn update(&mut self, slot: &RemoteSlot, wanted: (u64, u32, ModelFrom), fallback_outfit: u32, now: f64, tune: &Tune, ctx: &Ctx) {
        let state = &slot.state;
        let local_pos = ctx.local_pos;
        self.role = slot.role;
        self.local_vehicle = ctx.local_ride.map(|l| l.id);
        // SAFETY (whole body): on the script thread; entities touched only while there.
        unsafe {
            if wanted.0 != 0 && wanted.0 != self.model {
                if self.model != 0 {
                    log!("{}: another character ({:#x} -> {:#x}, {:?}), made anew", self.name, self.model, wanted.0, wanted.2);
                }
                self.remove();
                self.model = wanted.0;
                self.outfit = wanted.1;
            }
            match self.stage {
                Stage::None => {
                    if self.model == 0 || !rt::can_people() {
                        return;
                    }
                    if !protagonist::is_playable_model(self.model)
                        || (protagonist::known_role_for_model(self.model).is_none() && !asks_model(Native::IsModelValid, self.model))
                    {
                        let fallback = protagonist::known_model_for_role(self.role);
                        if fallback != 0 && fallback != self.model {
                            log!("{}: model {:#x} is not spawnable; falling back to role model {:#x}", self.name, self.model, fallback);
                            self.model = fallback;
                            self.outfit = 0;
                        } else {
                            log!("{}: model {:#x} is not valid in this game; skipping", self.name, self.model);
                            self.stage = Stage::Failed { until: now + 6.0 * RETRY_MS };
                            return;
                        }
                    }
                    let Some(number) = rt::model_number(self.model) else {
                        log!("{}: this game has no model {:#x}", self.name, self.model);
                        self.stage = Stage::Failed { until: now + 6.0 * RETRY_MS };
                        return;
                    };
                    log!("{}: loading model {:#x} ({:?})", self.name, self.model, wanted.2);
                    self.hold = ModelHold::ask(self.model);
                    self.stage = Stage::Loading { number, since: now };
                }
                Stage::Loading { number, since } => {
                    if self.hold.loaded() {
                        match rt::make_person(number, state.position, state.heading, self.outfit, fallback_outfit)
                            .and_then(|(ped, dress)| Some((ped, dress, rt::script_id(ped)?)))
                        {
                            Some((ped, dress, id)) => {
                                keep(id);
                                rt::set_visible(id, true);
                                call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(id).flag(true));
                                call(Native::SetPedKeepTask, Args::new().entity(id).flag(true));
                                call(Native::SetPedCanRagdoll, Args::new().entity(id).flag(false));
                                let actual = coords(id);
                                let vis = rt::is_visible(id);
                                let where_str = match (actual, local_pos) {
                                    (Some(a), Some(me_p)) => format!("at {a:.1?} (dist {:.1} m, dz {:+.1} m)", walk::far(a, me_p), a[2] - me_p[2]),
                                    (Some(a), None) => format!("at {a:.1?}"),
                                    (None, _) => "at <unknown>".into(),
                                };
                                log!(
                                    "{}: stand-in is here ({:?}, model {:#x}, outfit {:#x}, dress {:?}, vis {:?}) {where_str}",
                                    self.name,
                                    wanted.2,
                                    self.model,
                                    self.outfit,
                                    dress,
                                    vis
                                );
                                self.stage = Stage::Here { ped, id };
                                self.walk = None;
                                self.seated_in = None;
                                self.was_dead = false;
                                self.last_diag_ms = now;
                                self.dressing.reset();
                                self.seat_check.clear();
                                self.appearance_next_ms = now + 350.0;
                            }
                            None => {
                                log!("{}: the game did not make the stand-in", self.name);
                                self.hold.release();
                                self.stage = Stage::Failed { until: now + RETRY_MS };
                            }
                        }
                    } else if now - since > MODEL_WAIT_MS {
                        log!("{}: model {:#x} did not load in time", self.name, self.model);
                        self.hold.release();
                        self.stage = Stage::Failed { until: now + RETRY_MS };
                    }
                }
                Stage::Failed { until } => {
                    if now >= until {
                        self.stage = Stage::None;
                    }
                }
                Stage::Here { ped, id } => {
                    if !exists(id) {
                        log!("{}: the game took the stand-in away; made again", self.name);
                        self.hold.release();
                        self.stage = Stage::None;
                        self.seated_in = None;
                        self.was_dead = false;
                        self.dressing.reset();
                        self.seat_check.clear();
                        return;
                    }
                    self.dress_like_remote(ped, &slot.appearance, now);
                    // Mirror remote player death and respawn cleanly.
                    let is_dead = state.flags & flag::DEAD != 0;
                    match walk::death_transition(self.was_dead, is_dead) {
                        walk::DeathAction::Kill => {
                            self.was_dead = true;
                            self.get_out(id, state.position, state.heading);
                            self.let_car_go();
                            call(Native::SetEntityInvincible, Args::new().entity(id).flag(false));
                            call(Native::SetPedCanRagdoll, Args::new().entity(id).flag(true));
                            call(Native::SetEntityHealth, Args::new().entity(id).int(0).entity([0, 0]).flag(false).int(0));
                            log!("{}: remote player died; stand-in downed", self.name);
                            return;
                        }
                        walk::DeathAction::Respawn => {
                            log!("{}: remote player respawned; recreating stand-in", self.name);
                            self.remove();
                            return;
                        }
                        walk::DeathAction::None if is_dead => return,
                        walk::DeathAction::None => {}
                    }
                    if now - self.last_diag_ms >= TELEMETRY_EVERY_MS {
                        self.last_diag_ms = now;
                        let vis = rt::is_visible(id);
                        if vis == Some(false) {
                            rt::set_visible(id, true);
                        }
                        let gap = match (coords(id), local_pos) {
                            (Some(a), Some(me_p)) => format!(
                                "at {a:.1?} (target {:.1?}, dist {:.1} m, dz {:+.1} m)",
                                state.position,
                                walk::far(a, me_p),
                                a[2] - me_p[2]
                            ),
                            _ => format!("target {:.1?}", state.position),
                        };
                        let veh = match self.seated_in {
                            Some(v) => format!(
                                " seat {} seated_ok={:?} veh_pos {:.1?} ped_pos {:.1?} reseats {}",
                                self.seat,
                                self.seat_check.ok,
                                coords(v),
                                coords(id),
                                self.seat_check.fixes
                            ),
                            None => String::new(),
                        };
                        log!("{}: stand-in status vis={vis:?} in_veh={}{veh} {gap}", self.name, self.seated_in.is_some());
                    }
                    match vehicle::plan_ride(state, ctx.can_vehicles, ctx.local_last_vehicle) {
                        Ride::OnFoot => {
                            let has_car = matches!(self.car, Car::Here { .. } | Car::Loading { .. } | Car::Asked { .. });
                            let local_inside = self.car.here().is_some() && self.car.here() == self.local_vehicle;
                            match self.leave.step(has_car, local_inside, now) {
                                Leave::Detach => {
                                    log!("{}: got out; the local player sits in their vehicle, so it is left to them", self.name);
                                    self.car.detach(&mut Live);
                                }
                                Leave::Destroy => {
                                    if self.car.here().is_some() {
                                        log!("{}: got out {} ms ago; their vehicle is removed", self.name, vehicle::CAR_LEAVE_GRACE_MS as u64);
                                    }
                                    self.car.drop_in(&mut Live);
                                }
                                Leave::Wait | Leave::Nothing => {}
                            }
                            self.plan_said = None;
                            self.on_foot(id, state, now, tune);
                        }
                        Ride::Drive { model } => {
                            self.leave.cancel();
                            self.drive(id, state, model, now, tune, ctx);
                        }
                        Ride::Passenger { model, seat } => {
                            self.leave.cancel();
                            self.passenger(id, state, model, seat, now, ctx);
                        }
                        Ride::StandAt(at) => {
                            self.get_out(id, at, state.heading);
                            if coords(id).is_none_or(|here| walk::far(here, at) > 3.0) {
                                place(id, at, state.heading);
                            }
                        }
                    }
                }
            }
        }
    }

    unsafe fn get_out(&mut self, id: Entity, at: Vec3, h: f32) {
        self.seat_check.clear();
        if self.seated_in.take().is_some() {
            // SAFETY: as `update`.
            unsafe {
                unseat(id);
                place(id, at, h);
            }
            self.walk = None;
        }
    }

    unsafe fn on_foot(&mut self, id: Entity, state: &PlayerSnapshot, now: f64, tune: &Tune) {
        // SAFETY (whole body): as `update`.
        unsafe {
            self.get_out(id, state.position, state.heading);
            let (Some(here), Some(facing)) = (coords(id), heading(id)) else { return };
            if walk::far(here, state.position) > tune.warp_m {
                place(id, state.position, state.heading);
                self.walk = None;
                return;
            }
            let Some(next) = walk::walk_for(state, here, facing, tune) else { return };
            let soon = now - self.told_ms < f64::from(tune.every_ms);
            if (soon && !walk::changes_kind(self.walk.as_ref(), &next)) || !walk::worth_telling(self.walk.as_ref(), &next, tune) {
                return;
            }
            let mut args = Args::new().entity(id);
            for cell in walk::walk_cells(&next) {
                args = args.cell(cell);
            }
            call(Native::TaskGoStraightToCoord, args);
            self.walk = Some(next);
            self.told_ms = now;
        }
    }

    /// Layers the remote player's items onto the stand-in: only what it
    /// lacks, within the title's layer cap, a few per tick, then read back.
    unsafe fn dress_like_remote(&mut self, ped: usize, app: &AppearanceSnapshot, now: f64) {
        let count = usize::from(app.count).min(MAX_OUTFIT_ITEMS);
        if !rt::can_outfit_items() || now < self.appearance_next_ms || app.hash == 0 || count == 0 || app.model != self.model {
            return;
        }
        let remote: Vec<(u32, u32)> = app.items[..count].iter().map(|it| (it.item, it.palette)).collect();
        // SAFETY (whole body): as `update`.
        unsafe {
            if self.dressing.wants_plan(app.hash) {
                let here = if rt::has_metaped_layers(ped) { rt::metaped_items(ped) } else { None };
                let Some(here) = here else {
                    self.appearance_next_ms = now + 250.0;
                    return;
                };
                let p = self.dressing.plan(app.hash, &remote, &here.items, here.layers, now);
                log!(
                    "{}: outfit sync (hash {:#x}, pass {}): {} remote items, {} already on the stand-in, {} to layer{}; stand-in has {} items in {} of {} layers",
                    self.name,
                    app.hash,
                    p.pass,
                    p.wanted,
                    p.already,
                    p.to_apply,
                    if p.over_budget > 0 { format!(", {} left out by the layer cap", p.over_budget) } else { String::new() },
                    here.items.len(),
                    p.layers,
                    outfit::MAX_PED_LAYERS
                );
            }
            match self.dressing.step(now) {
                OutfitStep::Nothing => {}
                OutfitStep::Apply(batch) => {
                    let (handed, skipped, capped) = rt::apply_appearance_items(ped, self.model, &batch);
                    if capped {
                        self.dressing.stop(now);
                        log!("{}: outfit sync stopped at the title's {}-layer cap ({handed} of this batch handed over)", self.name, outfit::MAX_PED_LAYERS);
                    } else if skipped > 0 {
                        log!("{}: outfit sync: {skipped} of {} items have no handle in this build", self.name, batch.len());
                    }
                }
                OutfitStep::Verify => {
                    let Some(here) = rt::metaped_items(ped) else {
                        // Unreadable now: settle rather than wait forever.
                        self.dressing.verified(outfit::Verified::default(), outfit::MAX_PED_LAYERS);
                        return;
                    };
                    let v = outfit::verify(&remote, &here.items);
                    let again = self.dressing.verified(v, here.layers);
                    log!(
                        "{}: verified {}/{} remote items present on stand-in ({} in another colour), stand-in total={}, layers {}{}",
                        self.name,
                        v.present,
                        v.wanted,
                        v.wrong_colour,
                        here.items.len(),
                        here.layers,
                        if again { "; trying the rest once more" } else { "" }
                    );
                }
            }
        }
    }

    /// Keeps the stand-in `id` in `seat` of `vid`, checked against the game
    /// at once for a new vehicle and every `SEAT_CHECK_MS`; whether it sits there.
    unsafe fn ensure_seated(&mut self, id: Entity, vid: Entity, seat: i8, now: f64, protected: &[Entity]) -> bool {
        if self.seated_in != Some(vid) {
            self.seat_check.clear();
        }
        if !self.seat_check.due(vid, seat, now) {
            return self.seat_check.ok.unwrap_or(false);
        }
        let first = self.seated_in != Some(vid);
        let mut seat = seat;
        // SAFETY (whole body): as `update`.
        let ok = unsafe {
            loop {
                let occupant = in_seat(vid, seat);
                let apart = match (coords(id), coords(vid)) {
                    (Some(a), Some(b)) => Some(walk::far(a, b)),
                    _ => None,
                };
                match vehicle::seat_fix(occupant, id, protected, apart) {
                    SeatFix::Fine => break true,
                    SeatFix::Blocked => match vehicle::next_seat(seat) {
                        Some(next) => seat = next,
                        None => break false,
                    },
                    SeatFix::Reseat { evict, teleport } => {
                        if evict && let Some(o) = occupant {
                            unseat(o);
                        }
                        unseat(id);
                        if teleport && let Some(at) = coords(vid) {
                            put(id, [at[0], at[1], at[2] + 1.0]);
                        }
                        call(Native::SetPedIntoVehicle, Args::new().entity(id).entity(vid).int(i32::from(seat)));
                        let ok = in_seat(vid, seat) == Some(id);
                        if !first {
                            self.seat_check.fixes += 1;
                            let n = self.seat_check.fixes;
                            if n <= 3 || n.is_multiple_of(25) {
                                log!(
                                    "{}: was not in seat {seat} of its vehicle (apart {:.1?} m{}); seated again (#{n}, now {})",
                                    self.name,
                                    apart,
                                    if evict { ", an NPC sat there" } else { "" },
                                    if ok { "seated" } else { "not yet" }
                                );
                            }
                        }
                        break ok;
                    }
                }
            }
        };
        self.seated_in = Some(vid);
        self.seat = seat;
        self.walk = None;
        self.seat_check.ok = Some(ok);
        ok
    }

    /// Moves vehicle `vid` the way the remote driver's moves.
    unsafe fn steer_vehicle(&mut self, vid: Entity, want: &VehicleSnapshot, tune: &Tune) {
        // SAFETY (whole body): as `update`.
        unsafe {
            let Some(here) = coords(vid) else { return };
            if vehicle::needs_warp(want.position, here, tune) {
                place(vid, want.position, want.rotation[2]);
                call(Native::SetEntityRotation, Args::new().entity(vid).vector(want.rotation).int(2).flag(true));
                call(Native::SetEntityVelocity, Args::new().entity(vid).vector(want.velocity));
                return;
            }
            call(Native::SetEntityRotation, Args::new().entity(vid).vector(want.rotation).int(2).flag(true));
            call(Native::SetEntityVelocity, Args::new().entity(vid).vector(vehicle::steer(want.position, want.velocity, here, tune)));
        }
    }

    unsafe fn drive(&mut self, id: Entity, state: &PlayerSnapshot, model: u64, now: f64, tune: &Tune, ctx: &Ctx) {
        let want = &state.vehicle;
        // SAFETY (whole body): as `update`.
        unsafe {
            let plan = vehicle::plan_drive(model, want.position, &self.car, ctx.local_pos, ctx.local_ride, || nearby_vehicles(model, want.position, ctx.taken));
            let kind = match plan {
                DrivePlan::Own => 0,
                DrivePlan::TooFar => 1,
                DrivePlan::Share { .. } => 2,
                DrivePlan::Adopt { .. } => 3,
            };
            let said = self.plan_said.replace(kind) == Some(kind);
            match plan {
                DrivePlan::TooFar => {
                    if !said {
                        let apart = ctx.local_pos.map_or(0.0, |p| walk::far(p, want.position));
                        log!(
                            "{}: drives a {model:#x} {apart:.0} m away (beyond {:.0} m): standing at its place, no vehicle asked for until nearer",
                            self.name,
                            vehicle::SPAWN_RANGE_M
                        );
                    }
                    self.get_out(id, want.position, state.heading);
                    if coords(id).is_none_or(|here| walk::far(here, want.position) > 3.0) {
                        place(id, want.position, state.heading);
                    }
                    return;
                }
                DrivePlan::Share { id: vid, seat, steer } => {
                    if self.car.here().is_some() && self.car.here() != Some(vid) {
                        log!("{}: the local player sits in the {model:#x} they drive: their duplicate is removed", self.name);
                        self.car.drop_in(&mut Live);
                    }
                    if !said {
                        log!(
                            "{}: shares the local player's {model:#x} (no duplicate): stand-in in seat {seat}{}",
                            self.name,
                            if steer { ", steering it" } else { "" }
                        );
                    }
                    if !exists(vid) {
                        return;
                    }
                    self.ensure_seated(id, vid, seat, now, ctx.protected);
                    if steer && self.seat == -1 {
                        self.steer_vehicle(vid, want, tune);
                    }
                    return;
                }
                DrivePlan::Adopt { record, id: vid } => {
                    log!("{}: takes the empty {model:#x} already there instead of making a duplicate", self.name);
                    if self.seated_in.is_some() && self.seated_in != Some(vid) {
                        self.get_out(id, want.position, state.heading);
                    }
                    self.car.adopt(&mut Live, model, record, vid);
                }
                DrivePlan::Own => {}
            }
            // Sitting in someone else's vehicle: out first.
            if self.seated_in.is_some() && self.seated_in != self.car.here() {
                self.get_out(id, want.position, state.heading);
            }
            let before = self.car.model();
            let Some(vid) = self.car.step(&mut Live, model, want.position, want.rotation[2], now) else {
                if before.is_some() && self.car.model().is_none() && self.seated_in.is_some() {
                    // The title took the vehicle away.
                    self.seated_in = None;
                    self.seat_check.clear();
                }
                if matches!(self.car, Car::Failed { .. }) {
                    if !self.car_fail_said {
                        self.car_fail_said = true;
                        log!("{}: vehicle {model:#x} could not be spawned; standing at vehicle coords until retry", self.name);
                    }
                    if coords(id).is_none_or(|here| walk::far(here, want.position) > 3.0) {
                        self.get_out(id, want.position, state.heading);
                        place(id, want.position, state.heading);
                    }
                }
                return;
            };
            self.car_fail_said = false;
            if !exists(vid) {
                self.seated_in = None;
                self.seat_check.clear();
                return;
            }
            let first = self.seated_in != Some(vid);
            self.ensure_seated(id, vid, -1, now, ctx.protected);
            if first {
                log!("{}: driving a {:#x}", self.name, model);
            }
            // Two players at the wheel of two vehicles on top of each other: no crash between them.
            if let Some(l) = ctx.local_ride
                && l.id != vid
                && coords(vid).is_some_and(|c| walk::far(c, l.at) < vehicle::OVERLAP_M)
            {
                call(Native::SetEntityNoCollisionEntity, Args::new().entity(l.id).entity(vid).flag(false));
                if !self.overlap_said {
                    self.overlap_said = true;
                    log!("{}: their vehicle overlaps the local player's: no collision between the two", self.name);
                }
            }
            if self.seat == -1 {
                self.steer_vehicle(vid, want, tune);
            }
        }
    }

    unsafe fn passenger(&mut self, id: Entity, state: &PlayerSnapshot, model: u64, seat: i8, now: f64, ctx: &Ctx) {
        let at = state.vehicle.position;
        // SAFETY (whole body): as `update`.
        unsafe {
            match vehicle::find_seat(ctx.seats, model, at) {
                Some(host) => {
                    let first = self.seated_in != Some(host.id);
                    if first {
                        // Its own vehicle is not needed any more.
                        if self.car.model().is_some() && self.car.here() != Some(host.id) {
                            if self.seated_in.is_some() && self.seated_in == self.car.here() {
                                unseat(id);
                            }
                            self.let_car_go();
                        }
                        self.walk = None;
                    }
                    let ok = self.ensure_seated(id, host.id, seat, now, ctx.protected);
                    if first {
                        log!("{}: passenger (seat {}, seated {ok})", self.name, self.seat);
                    }
                }
                None => {
                    self.get_out(id, at, state.heading);
                    if coords(id).is_none_or(|here| walk::far(here, at) > 2.0) {
                        place(id, at, state.heading);
                    }
                }
            }
        }
    }
}

// ---- blips ----

#[derive(Default)]
struct OnMap {
    keeper: Keeper,
    style: Option<u32>,
    tried_ms: f64,
    blips: Vec<(u8, i32)>,
    moved_ms: f64,
}

unsafe fn remove_blip(blip: i32) {
    let mut handle = blip as u32 as u64;
    // SAFETY: the command reads the blip's number from where it is told and writes 0 there.
    unsafe { call(Native::RemoveBlip, Args::new().cell(&raw mut handle as u64)) };
}

unsafe fn blip_exists(blip: i32) -> bool {
    // SAFETY: a command of the title.
    unsafe { call(Native::DoesBlipExist, Args::new().int(blip)) }.is_some_and(|r| r[0] & 1 != 0)
}

unsafe fn add_blip(map: &mut OnMap, at: Vec3, now: f64) -> Option<i32> {
    // SAFETY (whole body): commands of the title on its script thread.
    unsafe {
        let make = |style: u32| -> Option<i32> {
            let blip = call(Native::BlipAddForCoords, Args::new().cell(u64::from(style)).vector(at))?[0] as i32;
            if blip == 0 {
                return None;
            }
            if blip_exists(blip) {
                Some(blip)
            } else {
                remove_blip(blip);
                None
            }
        };
        if let Some(style) = map.style {
            return make(style);
        }
        if now - map.tried_ms < STYLES_AGAIN_MS {
            return None;
        }
        for (name, style) in BLIP_STYLES {
            if let Some(blip) = make(style) {
                log!("remote players on the map with blip style {name}");
                map.style = Some(style);
                return Some(blip);
            }
        }
        map.tried_ms = now;
        log!("no blip style this build has was found: no blips");
        None
    }
}

/// Keeps a blip where each remote player is; with `wanted` off or no slots, takes them away.
unsafe fn show_on_map(map: &mut OnMap, slots: &[RemoteSlot], wanted: bool, now: f64) {
    if !wanted && map.blips.is_empty() {
        return;
    }
    // SAFETY (whole body): commands of the title on its script thread.
    unsafe {
        let Some(script) = rt::script_now() else { return };
        match map.keeper.ride(script, now) {
            OnKeeper::No => return,
            OnKeeper::Yes { fresh: true } => map.blips.clear(),
            OnKeeper::Yes { fresh: false } => {}
        }
        let shown = |player: u8| wanted && slots.iter().any(|s| s.player_id == player);
        for (player, blip) in &map.blips {
            if !shown(*player) {
                remove_blip(*blip);
            }
        }
        map.blips.retain(|(player, _)| shown(*player));
        if !wanted || now - map.moved_ms < BLIPS_EVERY_MS {
            return;
        }
        map.moved_ms = now;
        for slot in slots {
            let at = blip_at(&slot.state);
            let known = map.blips.iter().position(|(p, _)| *p == slot.player_id);
            match known {
                Some(i) if blip_exists(map.blips[i].1) => {
                    call(Native::SetBlipCoords, Args::new().int(map.blips[i].1).vector(at));
                }
                Some(i) => match add_blip(map, at, now) {
                    Some(blip) => map.blips[i].1 = blip,
                    None => {
                        map.blips.remove(i);
                    }
                },
                None => {
                    if let Some(blip) = add_blip(map, at, now) {
                        map.blips.push((slot.player_id, blip));
                    }
                }
            }
        }
    }
}

// ---- the whole ----

struct Game {
    avatars: Vec<Avatar>,
    sampled_ms: f64,
    slow_ms: f64,
    dedup_ms: f64,
    was: Option<(f64, Vec3)>,
    car_was: Option<(f64, Vec3)>,
    local: Option<PlayerSnapshot>,
    /// The vehicle the local player sits in, in any seat (protected from
    /// removal and never duplicated), and that seat (-1 the driver's).
    local_vehicle: Option<Entity>,
    local_seat: i8,
    local_last_vehicle: u64,
    world: Option<WorldSnapshot>,
    secondary: Option<(u64, u32)>,
    bridge_live: Liveness,
    last_bridge: Option<BridgeToGame>,
    session_on: bool,
    weather_held: bool,
    tune: Option<TuneFile>,
    said_spawn: Option<bool>,
    map: Option<OnMap>,
    beside: Beside,
    dedup: SecondaryDedup,
    role_switch: LocalRoleSwitch,
    roles: RoleWatch,
    role_warning: bool,
    mismatch_said: bool,
    /// When the local player first entered the live playable world (`None` on loading/menu).
    world_ready_since: Option<f64>,
    world_settled_said: bool,
    /// Character models whose outfit reading was already explained in the log.
    outfits_said: Vec<u64>,
    /// Last non-zero named outfit observed per character model (fallback for `dress`).
    named_outfits: Vec<(u64, u32)>,
    /// Last active map waypoint observed for the local player.
    last_waypoint: Option<Vec3>,
    /// Latest equipped layered MetaPed clothing items read from the local player.
    local_appearance: AppearanceSnapshot,
    /// Last local appearance hash logged.
    last_appearance_hash: u32,
}

static GAME: Mutex<Option<Game>> = Mutex::new(None);

impl Game {
    fn new() -> Game {
        let tune = TUNE_PATH.lock().unwrap_or_else(|e| e.into_inner()).clone().map(TuneFile::new);
        Game {
            avatars: Vec::new(),
            sampled_ms: f64::MIN,
            slow_ms: f64::MIN,
            dedup_ms: f64::MIN,
            was: None,
            car_was: None,
            local: None,
            local_vehicle: None,
            local_seat: -1,
            local_last_vehicle: 0,
            world: None,
            secondary: None,
            bridge_live: Liveness::new(),
            last_bridge: None,
            session_on: false,
            weather_held: false,
            tune,
            said_spawn: None,
            map: Some(OnMap { tried_ms: f64::MIN, moved_ms: f64::MIN, ..OnMap::default() }),
            beside: Beside::default(),
            dedup: SecondaryDedup::default(),
            role_switch: LocalRoleSwitch::default(),
            roles: RoleWatch::default(),
            role_warning: false,
            mismatch_said: false,
            world_ready_since: None,
            world_settled_said: false,
            outfits_said: Vec::new(),
            named_outfits: Vec::new(),
            last_waypoint: None,
            local_appearance: AppearanceSnapshot::default(),
            last_appearance_hash: 0,
        }
    }

    fn tune(&self) -> Tune {
        self.tune.as_ref().map_or(Tune::DEFAULT, TuneFile::current)
    }

    fn remember_outfit(&mut self, model: u64, outfit: u32) {
        if model == 0 || outfit == 0 {
            return;
        }
        if let Some((_, saved)) = self.named_outfits.iter_mut().find(|(m, _)| *m == model) {
            *saved = outfit;
        } else {
            self.named_outfits.push((model, outfit));
        }
    }

    fn fallback_outfit(&self, model: u64) -> u32 {
        self.named_outfits
            .iter()
            .find(|(m, _)| *m == model)
            .or_else(|| self.named_outfits.first())
            .map_or(0, |(_, o)| *o)
    }
}

fn speed(was: &mut Option<(f64, Vec3)>, now: f64, at: Vec3) -> Vec3 {
    let out = match *was {
        Some((then, there)) if now > then && now - then < 500.0 && walk::far(at, there) < 60.0 => {
            let dt = ((now - then) / 1000.0) as f32;
            [(at[0] - there[0]) / dt, (at[1] - there[1]) / dt, (at[2] - there[2]) / dt]
        }
        _ => [0.0; 3],
    };
    *was = Some((now, at));
    out
}

/// The local player's state (and the vehicle they are in).
unsafe fn sample(g: &mut Game, me: Entity, now: f64) -> Option<PlayerSnapshot> {
    // SAFETY (whole body): on the script thread with the player's id.
    unsafe {
        let position = coords(me)?;
        let gone = speed(&mut g.was, now, position);
        let mut s = PlayerSnapshot {
            time_ms: (now as u32).max(1),
            position,
            velocity: velocity_of(me).unwrap_or(gone),
            heading: heading(me)?,
            health: call(Native::GetEntityHealth, Args::new().entity(me)).map_or(0, |r| (r[0] as i32).clamp(0, 65535) as u16),
            model: model(me),
            outfit: rt::ped_of(me).map_or(0, |ped| rt::outfit_of(ped)),
            gait: if asks(Native::IsPedSprinting, me) {
                3
            } else if asks(Native::IsPedRunning, me) {
                2
            } else if asks(Native::IsPedWalking, me) {
                1
            } else {
                0
            },
            ..PlayerSnapshot::default()
        };
        for (n, bit) in [
            (Native::IsPedJumping, flag::JUMPING),
            (Native::IsPedFalling, flag::IN_AIR),
            (Native::IsPedSwimming, flag::SWIMMING),
            (Native::IsPedRagdoll, flag::RAGDOLL),
            (Native::IsEntityDead, flag::DEAD),
        ] {
            if asks(n, me) {
                s.flags |= bit;
            }
        }
        let seated = call(Native::IsPedInAnyVehicle, Args::new().entity(me).flag(false).flag(false).flag(false)).is_some_and(|r| r[0] as u8 != 0);
        let vehicle = call(Native::GetVehiclePedIsUsing, Args::new().entity(me).flag(false)).and_then(entity_of).filter(|_| seated);
        g.local_vehicle = None;
        match vehicle {
            Some(v) => {
                let at = coords(v)?;
                let rotation = call(Native::GetEntityRotation, Args::new().entity(v).int(2)).map(vector_of).filter(|r| r.iter().all(|c| c.is_finite()))?;
                // Every seat, not only the driver's: a passenger's vehicle is
                // theirs too (never removed, never duplicated).
                let seat = [-1i8, 0, 1, 2].into_iter().find(|&k| in_seat(v, k) == Some(me)).unwrap_or(0);
                s.flags |= flag::IN_VEHICLE;
                let gone = speed(&mut g.car_was, now, at);
                let vmodel = model(v);
                s.vehicle = VehicleSnapshot { model: vmodel, position: at, rotation, velocity: velocity_of(v).unwrap_or(gone), seat, _pad: [0; 3] };
                if vmodel != 0 && g.local_last_vehicle != vmodel {
                    g.local_last_vehicle = vmodel;
                    log!("local player in vehicle model {vmodel:#x} (used for bots that send no vehicle model)");
                }
                g.local_vehicle = Some(v);
                g.local_seat = seat;
            }
            None => g.car_was = None,
        }
        Some(s)
    }
}

unsafe fn world_now() -> Option<WorldSnapshot> {
    // SAFETY (whole body): commands of the title; the weather command writes
    // into the three places it is given.
    unsafe {
        let clock = |n| call(n, Args::new()).map(|r| r[0] as i32);
        let (h, m, s) = (clock(Native::GetClockHours)?, clock(Native::GetClockMinutes)?, clock(Native::GetClockSeconds)?);
        let (mut weather, mut next, mut mix) = (0u32, 0u32, 0f32);
        call(Native::GetCurrWeatherState, Args::new().cell(&raw mut weather as u64).cell(&raw mut next as u64).cell(&raw mut mix as u64))?;
        ((0..24).contains(&h) && (0..60).contains(&m) && (0..60).contains(&s) && mix.is_finite()).then_some(WorldSnapshot {
            hour: h as u8,
            minute: m as u8,
            second: s as u8,
            valid: 1,
            weather,
            weather_next: next,
            weather_mix: mix.clamp(0.0, 1.0),
        })
    }
}

/// The other protagonist, read only, wherever the game keeps them (in play,
/// or in its own holding area km away): (entity, model, outfit, place).
/// Whether they may be parked is decided separately
/// ([`protagonist::eligible_to_park`]).
unsafe fn secondary(me: Entity) -> Option<(Entity, u64, u32, Option<Vec3>)> {
    // SAFETY (whole body): commands of the title on its script thread.
    unsafe {
        let other = rt::secondary_ped()?;
        if other == me || !exists(other) {
            return None;
        }
        let m = model(other);
        (m != 0).then(|| (other, m, rt::ped_of(other).map_or(0, |p| rt::outfit_of(p)), coords(other)))
    }
}

/// Logs, once per character model, why its outfit reads as it does.
unsafe fn diagnose_outfit(g: &mut Game, who: &str, id: Entity, m: u64) {
    if g.outfits_said.contains(&m) {
        return;
    }
    g.outfits_said.push(m);
    // SAFETY: reads only, on the script thread.
    let probe = unsafe { rt::ped_of(id).map(|p| rt::outfit_probe(p)) };
    match probe {
        Some(p) => log!("{who} {}: outfit {}", protagonist::character_name(m), p.describe()),
        None => log!("{who} {}: outfit not read (no person record)", protagonist::character_name(m)),
    }
}

fn seconds(w: &WorldSnapshot) -> i32 {
    i32::from(w.hour) * 3600 + i32::from(w.minute) * 60 + i32::from(w.second)
}

unsafe fn follow_world(g: &mut Game, host: &WorldSnapshot) {
    let Some(here) = g.world else { return };
    // SAFETY (whole body): commands of the title on its script thread.
    unsafe {
        let apart = (seconds(&here) - seconds(host)).rem_euclid(86_400);
        if apart.min(86_400 - apart) > CLOCK_SLACK_S {
            call(Native::SetClockTime, Args::new().int(i32::from(host.hour)).int(i32::from(host.minute)).int(i32::from(host.second)).flag(false));
        }
        let differs = here.weather != host.weather || here.weather_next != host.weather_next || (here.weather_mix - host.weather_mix).abs() > WEATHER_SLACK;
        if differs || !g.weather_held {
            if !g.weather_held {
                log!("clock and weather follow the host's ({:02}:{:02})", host.hour, host.minute);
            }
            call(Native::SetCurrWeatherState, Args::new().cell(u64::from(host.weather)).cell(u64::from(host.weather_next)).float(host.weather_mix).flag(true));
            g.weather_held = true;
        }
    }
}

unsafe fn let_weather_go(g: &mut Game) {
    if !g.weather_held {
        return;
    }
    g.weather_held = false;
    if let Some(w) = g.world {
        // SAFETY: a command of the title on its script thread.
        unsafe { call(Native::SetCurrWeatherState, Args::new().cell(u64::from(w.weather)).cell(u64::from(w.weather_next)).float(w.weather_mix).flag(false)) };
    }
    log!("clock and weather are the game's own again");
}

fn log_dedup(e: DedupEvent) {
    match e {
        DedupEvent::Nothing => {}
        DedupEvent::Parked { saved, .. } => log!("other protagonist's NPC parked (was at {saved:.1?}): a remote player plays them"),
        DedupEvent::Restored { to, .. } => log!("other protagonist's NPC put back at {to:.1?}"),
        DedupEvent::Vanished { .. } => log!("the parked NPC was removed by the game"),
        DedupEvent::Reclaimed { .. } => log!("the game took the parked NPC back into play: left alone for a while"),
    }
}

fn log_switch(e: SwitchEvent) {
    match e {
        SwitchEvent::Nothing => {}
        SwitchEvent::Loading { role, model } => {
            log!("auto role switch: loading {} ({model:#x}) to match assigned role", protagonist::role_name(role));
        }
        SwitchEvent::Switched { role, model, .. } => {
            log!(
                "auto role switch: local player is now {} ({model:#x}); original story ped safely parked",
                protagonist::role_name(role)
            );
        }
        SwitchEvent::Restored { reason, .. } => {
            log!("auto role switch: original story ped restored ({reason})");
        }
        SwitchEvent::Failed { reason } => {
            log!("auto role switch: skipped ({reason}); keeping current protagonist");
        }
    }
}

/// One step on the title's script thread, held under the title's script lock
/// as the title's own script commands do.
///
/// # Safety
/// On a thread of the title's scripts, between two of their commands.
pub unsafe fn tick() {
    // SAFETY: as this function's; the lock is re-entrant for commands called within.
    unsafe { rt::locked(|| tick_inner()) };
}

unsafe fn tick_inner() {
    let Ok(mut guard) = GAME.try_lock() else { return };
    let g = guard.get_or_insert_with(Game::new);
    let now = clock_ms();
    let Some(ipc) = super::IPC.get() else { return };
    // SAFETY (whole body): as this function's.
    unsafe {
        let Some(mut me) = call(Native::PlayerPedId, Args::new()).and_then(entity_of) else { return };
        if let Some(t) = g.tune.as_mut()
            && let Some(new) = t.poll(now)
        {
            log!("tuning ({}): {new:?}", t.path().display());
            for a in &mut g.avatars {
                a.walk = None;
                a.told_ms = f64::MIN;
            }
        }
        let tune = g.tune();
        let bridge: Option<BridgeToGame> = ipc.read_bridge().or(g.last_bridge);
        g.last_bridge = bridge;
        let alive = bridge.is_some_and(|b| g.bridge_live.observe(b.bridge_heartbeat, BRIDGE_FRESH_MS));
        let b = bridge.filter(|_| alive);
        let bflags = b.map_or(0, |b| b.flags);
        let local_role = b.map_or(0, |b| b.local_role);
        let slots: Vec<RemoteSlot> = b
            .map(|b| b.remotes.iter().take(usize::from(b.remote_count).min(b.remotes.len())).filter(|r| r.active != 0).copied().collect())
            .unwrap_or_default();

        // The session ends: everything this DLL changed is given back.
        if g.session_on && b.is_none() {
            log!("the bridge is gone: stand-ins, vehicles, parking, freezing, role switch and weather given back");
            if matches!(g.beside, Beside::Held { .. }) {
                freeze(me, false);
            }
            g.beside.reset();
            let me_pos = g.local.map(|l| l.position);
            log_switch(g.role_switch.restore(&mut Live, me_pos, "bridge disconnected"));
            if let Some(new_me) = call(Native::PlayerPedId, Args::new()).and_then(entity_of) {
                me = new_me;
            }
            log_dedup(g.dedup.release(&mut Live, me_pos));
        }
        g.session_on = b.is_some();

        // Slow: clock, weather, the other protagonist, character changes.
        let slow = now - g.slow_ms >= SLOW_EVERY_MS;
        if slow {
            g.slow_ms = now;
            g.world = world_now();
            let seen = secondary(me);
            g.secondary = seen.map(|(_, m, o, _)| (m, o));
            if let Some((_, m, o, _)) = seen {
                g.remember_outfit(m, o);
            }
            if let Some(l) = g.local {
                g.remember_outfit(l.model, l.outfit);
                if protagonist::is_playable_model(l.model) {
                    let read = rt::ped_of(me).and_then(|p| rt::metaped_items(p));
                    let app = read.as_ref().map_or_else(AppearanceSnapshot::default, |r| rt::appearance_of(l.model, &r.items));
                    if app.hash != g.last_appearance_hash {
                        g.last_appearance_hash = app.hash;
                        let n = usize::from(app.count).min(MAX_OUTFIT_ITEMS);
                        let (distinct, listed, layers) = read.as_ref().map_or((0, 0, 0), |r| (r.items.len(), r.listed, r.layers));
                        let first: Vec<String> = app.items[..n.min(4)]
                            .iter()
                            .map(|it| format!("{:#x}:{:#x}", it.item, it.palette))
                            .collect();
                        let last = n.checked_sub(1).map(|i| format!("{:#x}:{:#x}", app.items[i].item, app.items[i].palette)).unwrap_or_default();
                        log!(
                            "local appearance: kept {n}/{distinct} items ({listed} listed, {layers} layers; model {:#x}, hash {:#x}, first [{}], last {last})",
                            l.model,
                            app.hash,
                            first.join(", ")
                        );
                        if distinct > MAX_OUTFIT_ITEMS {
                            log!(
                                "local appearance: {} items do not fit the {MAX_OUTFIT_ITEMS}-item snapshot and are not synced",
                                distinct - MAX_OUTFIT_ITEMS
                            );
                        }
                    }
                    g.local_appearance = app;
                }
            }
            let wp = rt::waypoint();
            let wp_changed = match (g.last_waypoint, wp) {
                (None, Some(_)) | (Some(_), None) => true,
                (Some(a), Some(b)) => walk::far(a, b) > 5.0,
                (None, None) => false,
            };
            if wp_changed {
                g.last_waypoint = wp;
                match wp {
                    Some(at) => log!("local map waypoint set at {at:.1?}"),
                    None => log!("local map waypoint cleared"),
                }
            }
            if let Some(prev) = g.roles.secondary(g.secondary) {
                match seen {
                    Some((id, m, o, at)) => {
                        let place = match (at, g.local.map(|l| l.position)) {
                            (Some(a), me_pos) if protagonist::eligible_to_park(a, me_pos) => format!("near the player at {a:.0?}"),
                            (Some(a), _) => format!("out of reach at {a:.0?} (never parked there)"),
                            (None, _) => "place unknown".into(),
                        };
                        log!("other protagonist: {} outfit {o:#x}, {place} (was {prev:x?})", protagonist::character_name(m));
                        diagnose_outfit(g, "other protagonist", id, m);
                    }
                    None => log!("other protagonist: none (was {prev:x?})"),
                }
            }
            if let Some(l) = g.local
                && let Some(prev) = g.roles.local((l.model, l.outfit))
            {
                log!(
                    "local character: {} outfit {:#x} (was {prev:x?}); this player's role is {}",
                    protagonist::character_name(l.model),
                    l.outfit,
                    protagonist::role_name(local_role)
                );
                diagnose_outfit(g, "local character", me, l.model);
            }
            let mismatch = g.local.is_some_and(|l| protagonist::role_mismatch(local_role, l.model));
            if mismatch && !g.mismatch_said {
                let l = g.local.map_or(0, |l| l.model);
                log!(
                    "role mismatch: this player was assigned {} but plays {}; switch with the game's own character wheel (nothing is forced)",
                    protagonist::role_name(local_role),
                    protagonist::character_name(l)
                );
            }
            g.mismatch_said = mismatch;
        }

        // The local player.
        if now - g.sampled_ms >= SAMPLE_EVERY_MS {
            g.sampled_ms = now;
            g.local = sample(g, me, now);
            if let Some(l) = g.local.as_mut() {
                l.role = local_role;
            }
            let col_ok = call(Native::HasCollisionLoadedAroundEntity, Args::new().entity(me)).is_some_and(|r| r[0] & 1 != 0);
            let ready_now = g.local.is_some_and(|l| protagonist::local_in_world(l.model, l.position, col_ok));
            if ready_now {
                if g.world_ready_since.is_none() {
                    g.world_ready_since = Some(now);
                    g.world_settled_said = false;
                    if let Some(l) = g.local {
                        log!(
                            "playable world entered: {} at {:.1?}; settling {} ms before co-op actions",
                            protagonist::character_name(l.model),
                            l.position,
                            WORLD_SETTLE_MS as u64
                        );
                    }
                }
            } else if g.world_ready_since.is_some() {
                log!("left playable world (loading screen or menu); pausing co-op actions");
                log_switch(g.role_switch.restore(&mut Live, None, "left playable world"));
                if let Some(new_me) = call(Native::PlayerPedId, Args::new()).and_then(entity_of) {
                    me = new_me;
                }
                g.world_ready_since = None;
                g.world_settled_said = false;
            }
            let world_settled = g.world_ready_since.is_some_and(|t| now - t >= WORLD_SETTLE_MS);
            if world_settled && !g.world_settled_said {
                g.world_settled_said = true;
                log!("world ready: publishing local state and enabling stand-ins");
            }
            // Automatically switch the local ped to the assigned protagonist role
            // (e.g. secondary protagonist when joining as `secondary` from a primary save)
            // via CHANGE_PLAYER_PED, keeping the original story ped parked and restoring
            // it cleanly on death, disconnect, or game takeover.
            let switch_enabled = world_settled && b.is_some() && AUTO_ROLE_SWITCH_OFF.load(Ordering::Relaxed) == 0;
            if let Some(l) = g.local {
                let busy = l.flags & (flag::IN_VEHICLE | flag::DEAD | flag::RAGDOLL) != 0 || matches!(g.beside, Beside::Held { .. });
                let target_m = protagonist::known_model_for_role(local_role);
                let fb_outfit = g.fallback_outfit(target_m);
                let ev = g.role_switch.step(&mut Live, switch_enabled, local_role, l.model, me, l.position, l.heading, busy, fb_outfit, now);
                log_switch(ev);
                if matches!(ev, SwitchEvent::Switched { .. } | SwitchEvent::Restored { .. })
                    && let Some(new_me) = call(Native::PlayerPedId, Args::new()).and_then(entity_of)
                {
                    me = new_me;
                    g.slow_ms = f64::MIN;
                    if let Some(mut fresh) = sample(g, me, now) {
                        fresh.role = local_role;
                        g.local = Some(fresh);
                    }
                }
            }
            if world_settled && g.local.is_some() {
                SAMPLED_MS.store(now as u64, Ordering::Relaxed);
            }
            // Beside the host (joined games), on the same rhythm (wait briefly while role model loads).
            let host = slots.iter().find(|s| s.player_id == 0).map(|s| (blip_at(&s.state), s.state.heading));
            let enabled = world_settled && !g.role_switch.is_loading() && b.is_some_and(|b| b.is_host == 0 && b.flags & ipc_flags::BESIDE_HOST != 0);
            let mine = g.local.map(|l| Me { at: l.position, busy: l.flags & (flag::IN_VEHICLE | flag::DEAD) != 0 });
            match g.beside.step(
                now,
                enabled,
                mine,
                host,
                |to| {
                    let loaded = call(Native::HasCollisionLoadedAroundEntity, Args::new().entity(me)).is_some_and(|r| r[0] & 1 != 0);
                    if !loaded {
                        return false;
                    }
                    call(
                        Native::IsPositionOccupied,
                        Args::new()
                            .vector(to)
                            .float(crate::beside::BESIDE_CLEAR_M)
                            .flag(false)
                            .flag(true)
                            .flag(false)
                            .flag(false)
                            .flag(false)
                            .entity(me)
                            .flag(false),
                    )
                    .is_some_and(|r| r[0] & 1 != 0)
                },
                |to| {
                    let loaded = call(Native::HasCollisionLoadedAroundEntity, Args::new().entity(me)).is_some_and(|r| r[0] & 1 != 0);
                    if !loaded {
                        return None;
                    }
                    let (mut height, mut normal) = (0f32, [0f32; 4]);
                    let found = call(
                        Native::GetGroundZAndNormalFor3dCoord,
                        Args::new().vector([to[0], to[1], to[2] + 2.0]).cell(&raw mut height as u64).cell(&raw mut normal as u64),
                    )?;
                    (found[0] & 1 != 0 && height.is_finite()).then_some(height)
                },
            ) {
                BesideAction::Nothing => {}
                BesideAction::FreezeAndPlace { to, heading, apart_m } => {
                    freeze(me, true);
                    place(me, to, heading);
                    log!("put beside the host ({apart_m:.0} m away); held until the ground is loaded");
                }
                BesideAction::Relocate { to, heading, tried } => {
                    place(me, to, heading);
                    log!("beside the host: spot occupied; trying spot {tried}");
                }
                BesideAction::Release { to, ground } => {
                    if let Some(z) = ground {
                        let h = heading(me).unwrap_or(0.0);
                        place(me, [to[0], to[1], z + 1.0], h);
                    }
                    freeze(me, false);
                    log!("beside the host: let go {}", if ground.is_some() { "on the ground" } else { "(ground not found in 12 s)" });
                }
            }
            let remotes: Vec<(u8, u64)> = slots.iter().map(|s| (s.role, s.model)).collect();
            let warn = world_settled && protagonist::role_warning(local_role, g.local.map_or(0, |l| l.model), &remotes);
            if warn != g.role_warning {
                g.role_warning = warn;
                if warn {
                    log!("role warning: a remote player plays the same protagonist (role or model) as this player");
                }
            }
            let (local, world, secondary, local_appearance) = (g.local, g.world, g.secondary, g.local_appearance);
            let count = g.avatars.iter().filter(|a| a.here().is_some()).count() as u32;
            let vehicles = g.avatars.iter().filter(|a| a.car.here().is_some()).count();
            let blips = g.map.as_ref().map_or(0, |m| m.blips.len());
            let (parked, warning) = (g.dedup.is_parked(), g.role_warning);
            STAND_INS.store(count, Ordering::Relaxed);
            try_publish(|s| {
                s.local_valid = u8::from(world_settled && local.is_some());
                if let Some(l) = local.filter(|_| world_settled) {
                    s.local = l;
                }
                s.world_valid = u8::from(world_settled && world.is_some());
                if let Some(w) = world.filter(|_| world_settled) {
                    s.world = w;
                }
                s.secondary_ped_present = u8::from(secondary.is_some());
                s.secondary_model = secondary.map_or(0, |x| x.0);
                s.secondary_outfit = secondary.map_or(0, |x| x.1);
                s.stand_ins = count;
                s.spawn_active = u8::from(count > 0);
                s.secondary_parked = u8::from(parked);
                s.active_vehicles = vehicles.min(255) as u8;
                s.blips_active = blips.min(255) as u8;
                s.role_warning = u8::from(warning);
                s.local_appearance = if world_settled && local.is_some() {
                    local_appearance
                } else {
                    AppearanceSnapshot::default()
                };
            });
        }

        let world_settled = g.world_ready_since.is_some_and(|t| now - t >= WORLD_SETTLE_MS);

        // Clock and weather.
        match b.filter(|b| world_settled && b.is_host == 0 && b.flags & ipc_flags::CLOCK_SYNC != 0 && b.world_target.valid != 0) {
            Some(b) if slow => follow_world(g, &b.world_target),
            Some(_) => {}
            None => let_weather_go(g),
        }

        // Blips (on every ride: the keeper is chosen by how often each script is ridden on).
        if let Some(mut map) = g.map.take() {
            show_on_map(&mut map, &slots, world_settled && b.is_some() && bflags & ipc_flags::MAP_BLIPS != 0, now);
            g.map = Some(map);
        }

        // Stand-ins.
        let enabled = world_settled && crate::spawn_enabled(spawn_forced(), alive, bflags);
        if g.said_spawn != Some(enabled) {
            g.said_spawn = Some(enabled);
            log!("stand-ins {}", if enabled { "enabled" } else { "disabled (no live bridge, or not asked)" });
        }
        let slots = if enabled { slots } else { Vec::new() };
        let local_vehicle = g.local_vehicle;
        g.avatars.retain_mut(|a| {
            a.local_vehicle = local_vehicle;
            let stays = slots.iter().any(|s| s.player_id == a.player);
            if !stays {
                log!("{}: gone; stand-in and vehicle removed", a.name);
                a.remove();
            }
            stays
        });
        for s in &slots {
            if !g.avatars.iter().any(|a| a.player == s.player_id) {
                log!("{}: remote player {} appears", get_str(&s.name), s.player_id);
                g.avatars.push(Avatar::new(s));
            }
        }
        // Seats for passengers: the local player's vehicle (any seat), and the stand-ins' own.
        let local_ride = match (g.local_vehicle, g.local) {
            (Some(v), Some(l)) if l.flags & flag::IN_VEHICLE != 0 => Some(LocalRide { id: v, model: l.vehicle.model, at: l.vehicle.position, seat: g.local_seat }),
            _ => None,
        };
        let mut seats: Vec<Seatable> = Vec::new();
        if let Some(l) = local_ride {
            seats.push(Seatable { id: l.id, model: l.model, at: l.at });
        }
        for s in &slots {
            if let Some(seat) = g.avatars.iter().find(|a| a.player == s.player_id).and_then(|a| a.seatable(&s.state)) {
                seats.push(seat);
            }
        }
        let mut protected: Vec<Entity> = vec![me];
        protected.extend(g.avatars.iter().filter_map(Avatar::here));
        let mut taken: Vec<Entity> = local_ride.map(|l| l.id).into_iter().collect();
        taken.extend(g.avatars.iter().filter_map(|a| a.car.here()));
        let ctx = Ctx {
            local_pos: g.local.map(|l| l.position),
            local_ride,
            protected: &protected,
            taken: &taken,
            seats: &seats,
            local_last_vehicle: g.local_last_vehicle,
            can_vehicles: rt::can_vehicles(),
        };
        let local = g.local.map_or((0, 0), |l| (l.model, l.outfit));
        let prefer_role_model = EXACT_REMOTE_MODEL.load(Ordering::Relaxed) == 0;
        let secondary = g.secondary;
        for s in &slots {
            g.remember_outfit(s.model, s.outfit);
            let wanted = walk::choose_model((s.model, s.outfit), s.role, secondary, local, local_role, prefer_role_model);
            let fallback_outfit = g.fallback_outfit(wanted.0);
            if let Some(a) = g.avatars.iter_mut().find(|a| a.player == s.player_id) {
                a.update(s, wanted, fallback_outfit, now, &tune, &ctx);
            }
        }

        // Never two of one protagonist: park the NPC while a stand-in plays them.
        if now - g.dedup_ms >= DEDUP_EVERY_MS {
            g.dedup_ms = now;
            let stand_ins: Vec<StandIn> = g.avatars.iter().map(|a| StandIn { role: a.role, model: a.model, here: a.here().is_some() }).collect();
            let on = world_settled && bflags & ipc_flags::DEDUP_SECONDARY != 0 && DEDUP_OFF.load(Ordering::Relaxed) == 0;
            let local_model = g.local.map_or(0, |l| l.model);
            let want = protagonist::should_dedup(on, local_role, local_model, &stand_ins, g.secondary.map(|s| s.0));
            let me_pos = g.local.map(|l| l.position);
            log_dedup(g.dedup.step(&mut Live, want, me, me_pos, g.role_switch.parked_orig(), now));
        }
    }
}
