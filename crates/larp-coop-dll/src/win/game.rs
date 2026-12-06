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

use coop_ipc::{BridgeToGame, Liveness, PlayerSnapshot, RemoteSlot, VehicleSnapshot, WorldSnapshot, flags as ipc_flags, get_str};

use super::rt::{self, ModelHold, call};
use super::{SAMPLED_MS, clock_ms, try_publish};
use crate::beside::{Beside, BesideAction, Me};
use crate::map::{BLIP_STYLES, BLIPS_EVERY_MS, Keeper, OnKeeper, STYLES_AGAIN_MS, blip_at};
use crate::native::{Args, Entity, Native, entity_of, float_of, vector_of};
use crate::protagonist::{self, DedupEvent, PedWorld, RoleWatch, SecondaryDedup, StandIn};
use crate::tune::TuneFile;
use crate::vehicle::{self, Car, CarWorld, Ride, Seatable};
use crate::walk::{self, ModelFrom, Tune, Vec3, Walk};

const SAMPLE_EVERY_MS: f64 = 33.0;
const SLOW_EVERY_MS: f64 = 1000.0;
const DEDUP_EVERY_MS: f64 = 250.0;
const MODEL_WAIT_MS: f64 = 15_000.0;
const RETRY_MS: f64 = 5_000.0;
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
    fn destroy(&mut self, record: usize, _id: Entity) {
        unsafe { rt::destroy(record) };
    }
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
        self.car.drop_in(&mut Live);
        self.stage = Stage::None;
        self.walk = None;
        self.seated_in = None;
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn update(&mut self, slot: &RemoteSlot, wanted: (u64, u32, ModelFrom), now: f64, tune: &Tune, seats: &[Seatable], local_last_vehicle: u64, can_vehicles: bool) {
        let state = &slot.state;
        self.role = slot.role;
        // SAFETY (whole body): on the script thread; entities touched only while there.
        unsafe {
            if wanted.0 != 0 && wanted.0 != self.model {
                if self.model != 0 {
                    log!("{}: another character ({:#x} -> {:#x}), made anew", self.name, self.model, wanted.0);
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
                    let Some(number) = rt::model_number(self.model) else {
                        log!("{}: this game has no model {:#x}", self.name, self.model);
                        self.stage = Stage::Failed { until: now + 6.0 * RETRY_MS };
                        return;
                    };
                    log!("{}: loading model {:#x} ({:?})", self.name, self.model, wanted.2);
                    self.hold = ModelHold::ask(number);
                    self.stage = Stage::Loading { number, since: now };
                }
                Stage::Loading { number, since } => {
                    if self.hold.loaded() {
                        match rt::make_person(number, state.position, state.heading, self.outfit).and_then(|ped| Some((ped, rt::script_id(ped)?))) {
                            Some((ped, id)) => {
                                keep(id);
                                call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(id).flag(true));
                                call(Native::SetPedKeepTask, Args::new().entity(id).flag(true));
                                call(Native::SetPedCanRagdoll, Args::new().entity(id).flag(false));
                                log!("{}: stand-in is here ({:?})", self.name, wanted.2);
                                self.stage = Stage::Here { ped, id };
                                self.walk = None;
                                self.seated_in = None;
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
                Stage::Here { id, .. } => {
                    if !exists(id) {
                        log!("{}: the game took the stand-in away; made again", self.name);
                        self.hold.release();
                        self.stage = Stage::None;
                        self.seated_in = None;
                        return;
                    }
                    match vehicle::plan_ride(state, can_vehicles, local_last_vehicle) {
                        Ride::OnFoot => self.on_foot(id, state, now, tune),
                        Ride::Drive { model } => self.drive(id, state, model, now, tune),
                        Ride::Passenger { model, seat } => self.passenger(id, state, model, seat, seats),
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

    unsafe fn drive(&mut self, id: Entity, state: &PlayerSnapshot, model: u64, now: f64, tune: &Tune) {
        let want = &state.vehicle;
        // SAFETY (whole body): as `update`.
        unsafe {
            // Sitting in someone else's vehicle: out first.
            if self.seated_in.is_some() && self.seated_in != self.car.here() {
                self.get_out(id, want.position, state.heading);
            }
            let before = self.car.model();
            let Some(vid) = self.car.step(&mut Live, model, want.position, want.rotation[2], now) else {
                if before.is_some() && self.car.model().is_none() && self.seated_in.is_some() {
                    // The title took the vehicle away.
                    self.seated_in = None;
                }
                if matches!(self.car, Car::Failed { .. }) && coords(id).is_none_or(|here| walk::far(here, want.position) > 3.0) {
                    self.get_out(id, want.position, state.heading);
                    place(id, want.position, state.heading);
                }
                return;
            };
            if self.seated_in != Some(vid) {
                call(Native::SetPedIntoVehicle, Args::new().entity(id).entity(vid).int(-1));
                self.seated_in = Some(vid);
                self.walk = None;
                log!("{}: driving a {:#x}", self.name, model);
            }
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

    unsafe fn passenger(&mut self, id: Entity, state: &PlayerSnapshot, model: u64, seat: i8, seats: &[Seatable]) {
        let at = state.vehicle.position;
        // SAFETY (whole body): as `update`.
        unsafe {
            match vehicle::find_seat(seats, model, at) {
                Some(host) if self.seated_in != Some(host.id) => {
                    // Its own vehicle is not needed any more.
                    if self.car.model().is_some() {
                        if self.seated_in == self.car.here() {
                            unseat(id);
                        }
                        self.car.drop_in(&mut Live);
                    }
                    call(Native::SetPedIntoVehicle, Args::new().entity(id).entity(host.id).int(i32::from(seat)));
                    self.seated_in = Some(host.id);
                    self.walk = None;
                    log!("{}: passenger (seat {seat})", self.name);
                }
                Some(_) => {}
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
    local_vehicle: Option<Entity>,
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
    roles: RoleWatch,
    role_warning: bool,
    mismatch_said: bool,
    /// Character models whose outfit reading was already explained in the log.
    outfits_said: Vec<u64>,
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
            roles: RoleWatch::default(),
            role_warning: false,
            mismatch_said: false,
            outfits_said: Vec::new(),
        }
    }

    fn tune(&self) -> Tune {
        self.tune.as_ref().map_or(Tune::DEFAULT, TuneFile::current)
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
                let drives = call(Native::GetPedInVehicleSeat, Args::new().entity(v).int(-1)).and_then(entity_of) == Some(me);
                s.flags |= flag::IN_VEHICLE;
                let gone = speed(&mut g.car_was, now, at);
                let vmodel = model(v);
                s.vehicle = VehicleSnapshot { model: vmodel, position: at, rotation, velocity: velocity_of(v).unwrap_or(gone), seat: if drives { -1 } else { 0 }, _pad: [0; 3] };
                if vmodel != 0 && g.local_last_vehicle != vmodel {
                    g.local_last_vehicle = vmodel;
                    log!("local player in vehicle model {vmodel:#x} (used for bots that send no vehicle model)");
                }
                if drives {
                    g.local_vehicle = Some(v);
                }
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

/// One step on the title's script thread.
///
/// # Safety
/// On a thread of the title's scripts, between two of their commands.
pub unsafe fn tick() {
    let Ok(mut guard) = GAME.try_lock() else { return };
    let g = guard.get_or_insert_with(Game::new);
    let now = clock_ms();
    let Some(ipc) = super::IPC.get() else { return };
    // SAFETY (whole body): as this function's.
    unsafe {
        let Some(me) = call(Native::PlayerPedId, Args::new()).and_then(entity_of) else { return };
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
            log!("the bridge is gone: stand-ins, vehicles, parking, freezing and weather given back");
            if matches!(g.beside, Beside::Held { .. }) {
                freeze(me, false);
            }
            g.beside.reset();
            let me_pos = g.local.map(|l| l.position);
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
            if g.local.is_some() {
                SAMPLED_MS.store(now as u64, Ordering::Relaxed);
            }
            // Beside the host (joined games), on the same rhythm.
            let host = slots.iter().find(|s| s.player_id == 0).map(|s| (blip_at(&s.state), s.state.heading));
            let enabled = b.is_some_and(|b| b.is_host == 0 && b.flags & ipc_flags::BESIDE_HOST != 0);
            let mine = g.local.map(|l| Me { at: l.position, busy: l.flags & (flag::IN_VEHICLE | flag::DEAD) != 0 });
            match g.beside.step(now, enabled, mine, host, |to| {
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
            }) {
                BesideAction::Nothing => {}
                BesideAction::FreezeAndPlace { to, heading, apart_m } => {
                    freeze(me, true);
                    place(me, to, heading);
                    log!("put beside the host ({apart_m:.0} m away); held until the ground is loaded");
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
            let warn = protagonist::role_warning(local_role, g.local.map_or(0, |l| l.model), &remotes);
            if warn != g.role_warning {
                g.role_warning = warn;
                if warn {
                    log!("role warning: a remote player plays the same protagonist (role or model) as this player");
                }
            }
            let (local, world, secondary) = (g.local, g.world, g.secondary);
            let count = g.avatars.iter().filter(|a| a.here().is_some()).count() as u32;
            let vehicles = g.avatars.iter().filter(|a| a.car.here().is_some()).count();
            let blips = g.map.as_ref().map_or(0, |m| m.blips.len());
            let (parked, warning) = (g.dedup.is_parked(), g.role_warning);
            STAND_INS.store(count, Ordering::Relaxed);
            try_publish(|s| {
                s.local_valid = u8::from(local.is_some());
                if let Some(l) = local {
                    s.local = l;
                }
                s.world_valid = u8::from(world.is_some());
                if let Some(w) = world {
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
            });
        }

        // Clock and weather.
        match b.filter(|b| b.is_host == 0 && b.flags & ipc_flags::CLOCK_SYNC != 0 && b.world_target.valid != 0) {
            Some(b) if slow => follow_world(g, &b.world_target),
            Some(_) => {}
            None => let_weather_go(g),
        }

        // Blips (on every ride: the keeper is chosen by how often each script is ridden on).
        if let Some(mut map) = g.map.take() {
            show_on_map(&mut map, &slots, b.is_some() && bflags & ipc_flags::MAP_BLIPS != 0, now);
            g.map = Some(map);
        }

        // Stand-ins.
        let enabled = crate::spawn_enabled(spawn_forced(), alive, bflags);
        if g.said_spawn != Some(enabled) {
            g.said_spawn = Some(enabled);
            log!("stand-ins {}", if enabled { "enabled" } else { "disabled (no live bridge, or not asked)" });
        }
        let slots = if enabled { slots } else { Vec::new() };
        g.avatars.retain_mut(|a| {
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
        // Seats for passengers: the local player's vehicle, and the stand-ins' own.
        let mut seats: Vec<Seatable> = Vec::new();
        if let (Some(v), Some(l)) = (g.local_vehicle, g.local) {
            seats.push(Seatable { id: v, model: l.vehicle.model, at: l.vehicle.position });
        }
        for s in &slots {
            if let Some(seat) = g.avatars.iter().find(|a| a.player == s.player_id).and_then(|a| a.seatable(&s.state)) {
                seats.push(seat);
            }
        }
        let local = g.local.map_or((0, 0), |l| (l.model, l.outfit));
        let (secondary, last_vehicle, can_vehicles) = (g.secondary, g.local_last_vehicle, rt::can_vehicles());
        for s in &slots {
            if let Some(a) = g.avatars.iter_mut().find(|a| a.player == s.player_id) {
                let wanted = walk::choose_model((s.model, s.outfit), s.role, secondary, local);
                a.update(s, wanted, now, &tune, &seats, last_vehicle, can_vehicles);
            }
        }

        // Never two of one protagonist: park the NPC while a stand-in plays them.
        if now - g.dedup_ms >= DEDUP_EVERY_MS {
            g.dedup_ms = now;
            let stand_ins: Vec<StandIn> = g.avatars.iter().map(|a| StandIn { role: a.role, model: a.model, here: a.here().is_some() }).collect();
            let on = bflags & ipc_flags::DEDUP_SECONDARY != 0 && DEDUP_OFF.load(Ordering::Relaxed) == 0;
            let want = protagonist::should_dedup(on, local_role, &stand_ins, g.secondary.map(|s| s.0));
            let me_pos = g.local.map(|l| l.position);
            log_dedup(g.dedup.step(&mut Live, want, me, me_pos, now));
        }
    }
}
