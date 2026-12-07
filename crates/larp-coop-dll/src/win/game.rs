//! The work on the title's script thread (at most 100 Hz):
//!
//! - every 33 ms: the local player's state (position, speed, heading,
//!   health, model, outfit, gait, flags, vehicle) into the shared file;
//! - every second: clock and weather, and (read only) the other protagonist
//!   (`GET_SECONDARY_PLAYER_PED`) with their model and outfit; character
//!   changes of either are logged;
//! - stand-ins (`LARP_COOP_SPAWN=1` or `SPAWN_ENABLED`, with a live bridge):
//!   one person per remote player, walked on foot (left standing to its idle
//!   animations once there, turned when the player turns, put where it should
//!   be when stuck; their jumps copied, [`crate::stance`]), driving their
//!   vehicle ([`crate::vehicle::Car`], glided by a capped velocity, its
//!   rotation eased, warped beyond `car_warp_m`, or 40 m while the local
//!   player rides in it, each by the rules of its kind: ground, bike, boat
//!   or aircraft), or seated as a passenger in a vehicle here; the host's
//!   network vehicle ids keep one vehicle one vehicle (never duplicated,
//!   never merged with another); the local player walking up to or getting
//!   into a remote player's vehicle never collides with it;
//!   destroyed (with their vehicle, unless the local player sits in it) when
//!   the remote player goes;
//! - `DEDUP_SECONDARY`: the other protagonist's NPC is parked while a
//!   stand-in plays them, and always put back ([`crate::protagonist`]);
//! - `MAP_BLIPS`: a blip per remote player, and one per remote player's map
//!   waypoint, on a keeper script ([`crate::map`]);
//! - every 500 ms: the local player's own map waypoint into the shared file
//!   (read only: never set or cleared here);
//! - `BESIDE_HOST` (joined): put beside the host once, safely, after any
//!   automatic character switch and its camera settled ([`crate::beside`]);
//! - `CLOCK_SYNC` (joined): clock (within 5 game seconds), weather, wind and
//!   rain follow the host ([`crate::sky`]); the host sets its derived wind
//!   direction on itself too, so the volumetric clouds drift alike;
//! - the party's wanted level ([`crate::wanted`]): read every 250 ms and sent;
//!   a rise of the party's level raises this player's, the party clearing
//!   clears it; a guest near the host makes no police of its own;
//! - `WORLD_TRAFFIC` ([`crate::traffic`], unless `LARP_COOP_WORLD_TRAFFIC=0`):
//!   the host shares its 8 nearest street vehicles at 5 Hz and fills the
//!   people mirror with passers-by; a guest near the host empties its own
//!   streets and mirrors them (a vehicle at most every 300 ms, a passer-by
//!   every 200 ms), and a mirrored vehicle it gets into becomes its own;
//! - combat ([`crate::combat`], unless `LARP_COOP_COMBAT=0`): the local
//!   player's weapon, shots (counted every tick) and aim point go out with
//!   their state; each stand-in is given the remote player's weapon, aims with
//!   them and shows their shots as zero-damage bullets;
//! - stance ([`crate::stance`]): crouching, climbing, vaulting and diving are
//!   sent as pose bits and copied by the stand-ins;
//! - going down ([`crate::down`], unless `LARP_COOP_DOWN_STATE=0`): with a
//!   partner up, low health puts the local player down instead of dying; a
//!   partner kneeling beside them fills the revive over 3 s (`Alive ->
//!   Downed -> BeingRevived -> Revived -> Alive`, every game seeing the state
//!   and the progress; moving away, a vehicle, a shot or a cutscene interrupts
//!   it cleanly), and the revive crosses the bridge through the shared
//!   file's counters;
//! - hand to hand and explosions ([`crate::combat`]): fists or a melee weapon
//!   in a melee fight send the `MELEE` pose bit (the stand-in keeps that
//!   weapon and faces where they face); an explosion the local player causes
//!   is found and sent, and every other game shows it with zero damage;
//! - every 33 ms: each stand-in's name tag as the local screen shows it
//!   (on screen, where, how far, health, down) into the shared file for an
//!   external overlay (the title has no verified text-drawing command);
//! - story missions and cutscenes ([`crate::mission`]): `IN_MISSION` and
//!   `IN_CUTSCENE` go out as pose bits; local role switch and secondary-NPC
//!   parking yield to the story scripts; a nearby guest waits held through
//!   the host's cutscene and is placed behind them once it ends;
//! - combat mirror ([`crate::mirror`], unless `LARP_COOP_COMBAT_MIRROR=0` or
//!   `--no-combat-mirror`): the host shares up to 12 nearby combat/mission
//!   people; nearby guests mirror them (thinning ambient people meanwhile)
//!   and forward their own hits to the host, who applies the damage;
//! - mission cash ([`crate::economy`], unless `LARP_COOP_SHARE_CASH=0` or
//!   `--no-share-cash`): positive mission payouts on the host are shared
//!   with guests via the title's own reward transaction and confirmed by
//!   balance readback;
//! - `larp-coop-tune.txt` is read again when it changes ([`crate::tune`]).

use std::cell::RefCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use coop_ipc::{
    AppearanceSnapshot, BridgeToGame, ExplosionSnapshot, MAX_EXPLOSIONS, MAX_TRAFFIC, TrafficSnapshot, explosion_slot, new_explosions, Liveness, MAX_MIRROR_NPCS, MAX_NPC_HITS, MAX_OUTFIT_ITEMS, MAX_REMOTES, MirrorNpcSnapshot, NameTagSnapshot,
    NpcHitSnapshot, PlayerSnapshot, RemoteSlot, VehicleSnapshot, WaypointSnapshot, WorldSnapshot, flags as ipc_flags, get_str, hit_slot,
    new_hits, npc_flag,
};

use super::rt::{self, DressOutcome, ModelHold, WeaponTx, call};
use super::{SAMPLED_MS, clock_ms, try_publish};
use crate::beside::{self, Beside, BesideAction, Me, Readiness};
use crate::combat::{self, AimOrder, ExplosionWatch, GunfirePacer, ShotCounter, WeaponClass, WeaponStep, WeaponSync};
use crate::down::{self, DownInput, DownState, DownStep, Partner, Rescuer, RevivedBy, Reviver, ReviverInput};
use crate::economy::{GrantQueue, GrantStep, PayoutWatch};
use crate::map::{BLIP_STYLES, BLIPS_EVERY_MS, Keeper, OnKeeper, STYLES_AGAIN_MS, WaypointBlip, blip_at, plan_waypoint_blips, waypoint_styles};
use crate::mirror::{self, GuestMirror, HitQueue, HitTrap, HostMirror, MirrorMove, ModelStrikes, Seen};
use crate::mission::{self, CutsceneHold, HoldAction, HostView, MeView, RoleGate, Signals, Story, StoryWatch};
use crate::native::{Args, Entity, Native, entity_of, float_of, vector_of};
use crate::outfit::{self, OutfitStep, OutfitSync};
use crate::protagonist::{self, DedupEvent, LocalRoleSwitch, PedWorld, RoleWatch, SecondaryDedup, StandIn, SwitchEvent, SwitchWorld};
use crate::stance::{self, MoveGuard, StanceTracker, pose};
use crate::tune::TuneFile;
use crate::vehicle::{
    self, Boarding, Car, CarWorld, CollisionGate, CollisionMode, DrivePlan, Leave, LeaveTimer, LocalRide, Nearby, Ride, RideGuard, SeatCheck, SeatFix,
    Seatable, VehicleBook, VehicleKind, Wanted,
};
use crate::shield::{self, RateGate};
use crate::sky::{self, Sky, SkyFollow, SkyPlan};
use crate::traffic::{self, HostTraffic, SeenVehicle, TrafficPlanner};
use crate::walk::{self, CurbAssist, Foot, ModelFrom, StuckWatch, Tune, Vec3, Walk};
use crate::wanted::{self, CopsGate, WantedAction, WantedApplier};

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
/// The local map waypoint is read this often (ms), and logged when it moves this far (m).
const WAYPOINT_EVERY_MS: f64 = 500.0;
const WAYPOINT_LOG_MOVE_M: f32 = 2.0;
/// Stand-ins put back on the player's level are logged at most this often (ms).
const LEVEL_LOG_MS: f64 = 5000.0;
const WEATHER_SLACK: f32 = 0.04;
/// A stand-in's weapon is looked at this often (ms).
const WEAPON_EVERY_MS: f64 = 250.0;
/// The local vehicle's network id from the bridge is believed once the
/// local player sat in that same vehicle this long (ms): before that it may
/// still be the previous vehicle's.
const NET_ID_SETTLE_MS: f64 = 400.0;
/// How often a steered ground vehicle's road height is probed (ms).
const GROUND_PROBE_MS: f64 = 250.0;
/// A model whose kind no command nor record could tell is asked again after this (ms).
const KIND_RETRY_MS: f64 = 2_000.0;
/// The bridge's player number before it has one (the protocol's newcomer byte).
const NO_PLAYER_ID: u8 = 0xfe;
/// The explosion types asked about where an explosion was found (0..=this).
const EXPLOSION_TYPES_ASKED: i32 = 40;
/// A name tag sits this high above a stand-in's feet (m).
const NAMETAG_HEAD_M: f32 = 1.1;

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
static WORLD_TRAFFIC_OFF: AtomicU8 = AtomicU8::new(0);
static CLIMB_SYNC_OFF: AtomicU8 = AtomicU8::new(0);
static AUTO_ROLE_SWITCH_OFF: AtomicU8 = AtomicU8::new(0);
/// `LARP_COOP_COMBAT=0`: 1.
static COMBAT_OFF: AtomicU8 = AtomicU8::new(0);
/// `LARP_COOP_DOWN_STATE=0`: 1.
static DOWN_OFF: AtomicU8 = AtomicU8::new(0);
/// `LARP_COOP_COMBAT_MIRROR=0`: 1.
static COMBAT_MIRROR_OFF: AtomicU8 = AtomicU8::new(0);
/// `LARP_COOP_SHARE_CASH=0`: 1.
static SHARE_CASH_OFF: AtomicU8 = AtomicU8::new(0);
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

pub fn set_combat_off(off: bool) {
    COMBAT_OFF.store(u8::from(off), Ordering::Relaxed);
}

pub fn set_down_off(off: bool) {
    DOWN_OFF.store(u8::from(off), Ordering::Relaxed);
}

pub fn set_combat_mirror_off(off: bool) {
    COMBAT_MIRROR_OFF.store(u8::from(off), Ordering::Relaxed);
}

pub fn set_world_traffic_off(off: bool) {
    WORLD_TRAFFIC_OFF.store(u8::from(off), Ordering::Relaxed);
}

fn world_traffic_on() -> bool {
    WORLD_TRAFFIC_OFF.load(Ordering::Relaxed) == 0
}

pub fn set_climb_sync_off(off: bool) {
    CLIMB_SYNC_OFF.store(u8::from(off), Ordering::Relaxed);
}

fn climb_sync_on() -> bool {
    CLIMB_SYNC_OFF.load(Ordering::Relaxed) == 0
}

pub fn set_share_cash_off(off: bool) {
    SHARE_CASH_OFF.store(u8::from(off), Ordering::Relaxed);
}

fn combat_on() -> bool {
    COMBAT_OFF.load(Ordering::Relaxed) == 0
}

fn combat_mirror_on() -> bool {
    COMBAT_MIRROR_OFF.load(Ordering::Relaxed) == 0
}

fn share_cash_on() -> bool {
    SHARE_CASH_OFF.load(Ordering::Relaxed) == 0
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

unsafe fn asks0(n: Native) -> bool {
    // SAFETY: as the caller's.
    unsafe { call(n, Args::new()) }.is_some_and(|r| r[0] as u8 != 0)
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

/// `SET_ENTITY_HEALTH(entity, health, attacker, false, false)`: 7 cells.
unsafe fn set_health_by(e: Entity, health: i32, attacker: Entity) {
    // SAFETY: as the caller's.
    unsafe { call(Native::SetEntityHealth, Args::new().entity(e).int(health).entity(attacker).flag(false).int(0)) };
}

/// `SET_ENTITY_HEALTH(entity, health, no attacker, false, false)`: 7 cells.
unsafe fn set_health(e: Entity, health: i32) {
    // SAFETY: as the caller's.
    unsafe { set_health_by(e, health, [0, 0]) };
}

/// Maximum health of a person (0 if unknown).
unsafe fn ped_max_health(e: Entity) -> i32 {
    // SAFETY: as the caller's.
    unsafe {
        call(Native::GetPedMaxHealth, Args::new().entity(e))
            .map(|r| r[0] as i32)
            .filter(|m| *m > 0)
            .or_else(|| call(Native::GetEntityMaxHealth, Args::new().entity(e)).map(|r| r[0] as i32))
            .unwrap_or(0)
    }
}

/// Whether `weapon` is a gun the title knows (never empty hands).
unsafe fn is_gun(weapon: u32) -> bool {
    // SAFETY: as the caller's; the command takes the hash alone.
    weapon != 0 && weapon != combat::UNARMED && unsafe { call(Native::IsWeaponAGun, Args::new().cell(u64::from(weapon))) }.is_some_and(|r| r[0] as u8 != 0)
}

/// The weapon in `e`'s hands (0 none or unknown).
unsafe fn held_weapon(e: Entity) -> u32 {
    // SAFETY: as the caller's.
    unsafe { call(Native::GetPedCurrentHeldWeapon, Args::new().entity(e)) }.map_or(0, |r| r[0] as u32)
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
        unsafe {
            if !asks_model(Native::HasModelLoaded, m) && rt::begin_model_load(m) {
                call(Native::RequestModel, Args::new().cell(m).flag(false));
            }
        }
    }
    fn model_loaded(&mut self, m: u64) -> bool {
        let ok = unsafe { asks_model(Native::HasModelLoaded, m) };
        if ok {
            rt::finish_model_load(m);
        }
        ok
    }
    fn release_model(&mut self, m: u64) {
        rt::finish_model_load(m);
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
        // The world's again, as it would be: unfrozen, hurtable, no handbrake left on, gravity on.
        unsafe {
            freeze(id, false);
            call(Native::SetEntityInvincible, Args::new().entity(id).flag(false));
            call(Native::SetVehicleHandbrake, Args::new().entity(id).flag(false));
            call(Native::SetVehicleGravity, Args::new().entity(id).flag(true));
        }
    }
    fn destroy(&mut self, record: usize, _id: Entity) {
        unsafe { rt::destroy(record) };
    }
}

/// The world's vehicles of `model` near `at` (for adoption); `taken`: the
/// local player's vehicle and the stand-ins' own.
unsafe fn nearby_vehicles(model: u64, at: Vec3, kind: VehicleKind, taken: &[Entity]) -> Vec<Nearby> {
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
            let Some(c) = coords(id).filter(|c| walk::far(*c, at) < 2.0 * vehicle::adopt_within(kind)) else { continue };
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

/// Vehicle kinds by model (`None`: not known yet, asked again after [`KIND_RETRY_MS`]).
static KINDS: Mutex<Vec<(u64, Option<VehicleKind>, f64)>> = Mutex::new(Vec::new());

/// How vehicles of `model` move: as this game's own commands say (once per
/// model), else as the remote game reported (`reported`), else on the ground.
unsafe fn kind_of(model: u64, reported: u8, now: f64) -> VehicleKind {
    let mut kinds = KINDS.lock().unwrap_or_else(|e| e.into_inner());
    let known = match kinds.iter().position(|k| k.0 == model) {
        Some(i) if kinds[i].1.is_some() || now - kinds[i].2 < KIND_RETRY_MS => kinds[i].1,
        found => {
            // SAFETY: as the caller's.
            let kind = unsafe { rt::vehicle_kind_of_model(model) };
            match found {
                Some(i) => kinds[i] = (model, kind, now),
                None => {
                    if kinds.len() >= 256 {
                        kinds.remove(0);
                    }
                    kinds.push((model, kind, now));
                }
            }
            if let Some(k) = kind {
                log!("vehicle model {model:#x} moves as {k:?}");
            }
            kind
        }
    };
    known.unwrap_or_else(|| VehicleKind::from_u8(reported))
}

/// Weapon classes by weapon hash (asked of the title once per weapon).
static CLASSES: Mutex<Vec<(u32, WeaponClass)>> = Mutex::new(Vec::new());

/// What `weapon` is: fists, a melee weapon, a firearm, a throwable or other
/// (`IS_WEAPON_MELEE_WEAPON`, `_IS_WEAPON_THROWABLE`, `IS_WEAPON_A_GUN`, each
/// one cell: the hash; `GET_WEAPONTYPE_GROUP` against empty hands' group).
unsafe fn class_of(weapon: u32) -> WeaponClass {
    if weapon == 0 || weapon == combat::UNARMED {
        return WeaponClass::Unarmed;
    }
    let mut classes = CLASSES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = classes.iter().find(|c| c.0 == weapon) {
        return c.1;
    }
    // SAFETY: as the caller's.
    let class = unsafe {
        let ask = |n| call(n, Args::new().cell(u64::from(weapon))).is_some_and(|r| r[0] as u8 != 0);
        let group = |w: u32| call(Native::GetWeaponTypeGroup, Args::new().cell(u64::from(w))).map_or(0, |r| r[0] as u32);
        combat::weapon_class(
            weapon,
            ask(Native::IsWeaponMeleeWeapon),
            ask(Native::IsWeaponThrowable),
            is_gun(weapon),
            group(weapon),
            group(combat::UNARMED),
        )
    };
    if classes.len() >= 256 {
        classes.remove(0);
    }
    classes.push((weapon, class));
    log!("weapon {weapon:#x} is {class:?}");
    class
}

/// `IS_EXPLOSION_IN_SPHERE(-1 any, at, radius)`: four cells.
unsafe fn explosion_near(exp_type: i32, at: Vec3, radius: f32) -> bool {
    // SAFETY: as the caller's.
    unsafe { call(Native::IsExplosionInSphere, Args::new().int(exp_type).vector(at).float(radius)) }.is_some_and(|r| r[0] as u8 != 0)
}

/// The type of the explosion found at `at` (the first of the title's types
/// that answers there; 0 when none does).
unsafe fn explosion_type_at(at: Vec3) -> i32 {
    // SAFETY: as the caller's.
    (0..=EXPLOSION_TYPES_ASKED).find(|t| unsafe { explosion_near(*t, at, 3.0) }).unwrap_or(0)
}

/// The ground under `at`, probed from `above` metres over it.
unsafe fn ground_z(at: Vec3, above: f32) -> Option<f32> {
    let (mut height, mut normal) = (0f32, [0f32; 4]);
    // SAFETY: as the caller's; GET_GROUND_Z_AND_NORMAL_FOR_3D_COORD (vector, *mut f32, *mut vector).
    let found = unsafe {
        call(
            Native::GetGroundZAndNormalFor3dCoord,
            Args::new().vector([at[0], at[1], at[2] + above]).cell(&raw mut height as u64).cell(&raw mut normal as u64),
        )
    }?;
    (found[0] & 1 != 0 && height.is_finite()).then_some(height)
}

/// `SET_VEHICLE_ON_GROUND_PROPERLY(vehicle, false, 0, false)`: on its wheels, none in the road.
unsafe fn on_ground_properly(vid: Entity) {
    // SAFETY: as the caller's; five cells as the handler reads them.
    unsafe { call(Native::SetVehicleOnGroundProperly, Args::new().entity(vid).flag(false).int(0).flag(false)) };
}

/// `a` and `b` pass through each other (both ways, this frame).
unsafe fn no_collision(a: Entity, b: Entity) {
    // SAFETY: as the caller's.
    unsafe {
        call(Native::SetEntityNoCollisionEntity, Args::new().entity(a).entity(b).flag(false));
        call(Native::SetEntityNoCollisionEntity, Args::new().entity(b).entity(a).flag(false));
    }
}

/// `REQUEST_COLLISION_AT_COORD(at)`: the ground there is loaded soon.
unsafe fn request_collision(at: Vec3) {
    // SAFETY: as the caller's.
    unsafe { call(Native::RequestCollisionAtCoord, Args::new().vector(at)) };
}

/// `SET_ENTITY_LOAD_COLLISION_FLAG(vid, on)`: keeps static road collision
/// streamed around a remote or mirrored vehicle even far from the local camera.
unsafe fn set_load_collision(vid: Entity, on: bool) {
    // SAFETY: as the caller's; three cells `(Entity, bool)`.
    unsafe { call(Native::SetEntityLoadCollisionFlag, Args::new().entity(vid).flag(on)) };
}

/// `HAS_COLLISION_LOADED_AROUND_ENTITY(e)`.
unsafe fn collision_loaded(e: Entity) -> bool {
    // SAFETY: as the caller's.
    unsafe { call(Native::HasCollisionLoadedAroundEntity, Args::new().entity(e)).is_some_and(|r| r[0] & 1 != 0) }
}

/// Whether `model` is already loaded in memory or the global in-flight
/// `RequestModel` cap (`<= 2`) has room to start streaming it now.
unsafe fn model_ready_or_budget(model: u64) -> bool {
    // SAFETY: as the caller's.
    unsafe { asks_model(Native::HasModelLoaded, model) || rt::can_request_model(model) }
}

/// Whether the wheels of `vid` hold it (`IS_VEHICLE_ON_ALL_WHEELS`, or not in the air).
unsafe fn wheels_down(vid: Entity) -> bool {
    // SAFETY: as the caller's.
    unsafe { call(Native::IsVehicleOnAllWheels, Args::new().entity(vid)).map_or_else(|| !asks(Native::IsEntityInAir, vid), |r| r[0] as u8 != 0) }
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
        unsafe { ModelHold::ask(model) }.into_raw_asked()
    }
    fn model_loaded(&mut self, model: u64) -> bool {
        let ok = unsafe { asks_model(Native::HasModelLoaded, model) };
        if ok {
            rt::finish_model_load(model);
        }
        ok
    }
    fn release_model(&mut self, model: u64, asked: bool) {
        rt::finish_model_load(model);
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
    /// It has its one stand-still order (left to its idle animations).
    standing: bool,
    /// Walking into something only this game has.
    stuck: StuckWatch,
    /// The remote player's moves (jumps) and the level checks after them.
    stance: StanceTracker,
    /// The first copied jump was logged.
    jump_said: bool,
    /// When a level fix was last logged, and how many since.
    level_said_ms: f64,
    level_fixes: u32,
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
    /// The vehicle the local player sits in (any seat), the one they are
    /// getting into, and where they are, as of this tick.
    local_vehicle: Option<Entity>,
    entering: Option<Entity>,
    local_pos: Option<Vec3>,
    /// The last vehicle plan logged (by kind).
    plan_said: Option<u8>,
    /// Whether overlapping vehicles were already made not to collide (logged once).
    overlap_said: bool,
    /// Its weapon, kept like the remote player's, when last looked at, and what it holds.
    weapons: WeaponSync,
    weapon_ms: f64,
    held: u32,
    /// The weapon whose arrival, and the weapon whose refusal, were last logged.
    weapon_said: u32,
    refused_said: u32,
    /// The remote player's shots, shown one by one.
    gunfire: GunfirePacer,
    shot_said: bool,
    /// Its aim order (while the remote player aims), and when it was given.
    aim: Option<AimOrder>,
    aim_ms: f64,
    aim_said: bool,
    climb_said: bool,
    /// A brief drop of the remote player's in-vehicle flag never unseats it;
    /// their vehicle as last reported, followed meanwhile.
    ride_guard: RideGuard,
    last_ride: Option<VehicleSnapshot>,
    /// The kind of the vehicle it rides or drives.
    kind: VehicleKind,
    /// The vehicle last put on its wheels (once per vehicle).
    grounded: Option<Entity>,
    /// Zero-clipping collision streaming gate for this stand-in's vehicle.
    car_gate: CollisionGate,
    /// The handbrake it set, and whether it was set this tick (else let off).
    handbrake: Option<Entity>,
    handbrake_touched: bool,
    /// The road height under its vehicle, and when it was probed.
    ground_probe: (f64, Option<f32>),
    /// The vehicle it was last made never to be knocked off.
    knock_set: Option<Entity>,
    /// The boarding guard was logged for this vehicle.
    board_said: Option<Entity>,
    /// A climb order for a stand-in stalled at a curb, and whether one was logged.
    curb: CurbAssist,
    curb_said: bool,
    /// The remote player fights hand to hand (logged once per fight).
    melee_said: bool,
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
    /// Weapons, aiming and gunfire are mirrored.
    combat: bool,
    /// The local player, on foot or not, and the vehicle the title says they
    /// are getting into.
    me: Entity,
    local_on_foot: bool,
    entering: Option<Entity>,
    /// Network ids and the vehicles here they were found to be.
    book: &'a RefCell<VehicleBook>,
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
            standing: false,
            stuck: StuckWatch::default(),
            stance: StanceTracker::default(),
            jump_said: false,
            level_said_ms: f64::MIN,
            level_fixes: 0,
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
            entering: None,
            local_pos: None,
            plan_said: None,
            overlap_said: false,
            weapons: WeaponSync::default(),
            weapon_ms: f64::MIN,
            held: 0,
            weapon_said: 0,
            refused_said: 0,
            gunfire: GunfirePacer::default(),
            shot_said: false,
            aim: None,
            aim_ms: f64::MIN,
            aim_said: false,
            climb_said: false,
            ride_guard: RideGuard::default(),
            last_ride: None,
            kind: VehicleKind::Ground,
            grounded: None,
            car_gate: CollisionGate::default(),
            handbrake: None,
            handbrake_touched: false,
            ground_probe: (f64::MIN, None),
            knock_set: None,
            board_said: None,
            curb: CurbAssist::default(),
            curb_said: false,
            melee_said: false,
        }
    }

    /// Whatever it was told on foot is over (it was seated, put, made anew).
    fn forget_orders(&mut self) {
        self.walk = None;
        self.standing = false;
        self.aim = None;
        self.stuck.reset();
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
            .then(|| Seatable { id, model: self.car.model().unwrap_or(0), at: state.vehicle.position, net_id: state.vehicle.net_id })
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
        self.forget_orders();
        self.stance.reset();
        self.seated_in = None;
        self.was_dead = false;
        self.car_fail_said = false;
        self.dressing.reset();
        self.appearance_next_ms = f64::MIN;
        self.leave.cancel();
        self.seat_check.clear();
        self.plan_said = None;
        self.weapons.reset();
        self.weapon_ms = f64::MIN;
        self.held = 0;
        self.gunfire = GunfirePacer::default();
        self.ride_guard.reset();
        self.last_ride = None;
        self.grounded = None;
        self.car_gate.reset();
        self.knock_set = None;
        self.board_said = None;
    }

    /// Whether its own vehicle must stay in the world (the local player sits
    /// in it, is getting into it, or stands by it).
    fn preserve_car(&self) -> bool {
        let here = self.car.here();
        // SAFETY: on the script thread (every caller is).
        let at = here.and_then(|v| unsafe { coords(v) });
        vehicle::should_preserve_vehicle(here, self.local_vehicle, self.entering, self.local_pos, at)
    }

    /// Its own vehicle goes; if the local player sits in it, is getting into
    /// it or stands by it, it is left to them (never destroyed); one adopted
    /// from the world is always only let go.
    fn let_car_go(&mut self) {
        // SAFETY: on the script thread (every caller is).
        unsafe {
            self.let_off_handbrake();
            if self.car_gate.is_frozen()
                && let Some(vid) = self.car_gate.entity()
                && exists(vid)
            {
                freeze(vid, false);
            }
        }
        self.car_gate.reset();
        let preserve = self.preserve_car();
        if preserve || self.car.adopted() {
            log!("{}: their vehicle is left to the world{}", self.name, if preserve { " (the local player is in it, getting in or beside it)" } else { " (it was the world's)" });
        }
        self.car.release(&mut Live, preserve);
    }

    unsafe fn update(&mut self, slot: &RemoteSlot, wanted: (u64, u32, ModelFrom), fallback_outfit: u32, now: f64, tune: &Tune, ctx: &Ctx) {
        let state = &slot.state;
        let local_pos = ctx.local_pos;
        self.role = slot.role;
        self.local_vehicle = ctx.local_ride.map(|l| l.id);
        self.entering = ctx.entering;
        self.local_pos = ctx.local_pos;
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
                    if !model_ready_or_budget(self.model) {
                        return;
                    }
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
                                // Release script model ref immediately on completion: the live ped holds it.
                                self.hold.release();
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
                                self.forget_orders();
                                self.stance.reset();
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
                    if ctx.combat {
                        // Weapons change hands on foot only (a seated stand-in keeps what it has);
                        // shots are shown wherever they are fired from.
                        if state.flags & flag::IN_VEHICLE == 0 {
                            self.arm(id, state, now);
                        }
                        self.fire(id, state, now);
                    }
                    // A one- or two-tick drop of the in-vehicle flag: still in their vehicle.
                    let in_veh = state.flags & flag::IN_VEHICLE != 0;
                    if in_veh {
                        self.last_ride = Some(state.vehicle);
                    }
                    let riding = self.ride_guard.step(in_veh, now);
                    let held_ride;
                    let state = match self.last_ride.filter(|_| riding && !in_veh) {
                        Some(mut v) => {
                            let dt = (self.ride_guard.held_ms(now) / 1000.0) as f32;
                            v.position = [v.position[0] + v.velocity[0] * dt, v.position[1] + v.velocity[1] * dt, v.position[2] + v.velocity[2] * dt];
                            held_ride = PlayerSnapshot { flags: state.flags | flag::IN_VEHICLE, vehicle: v, ..*state };
                            &held_ride
                        }
                        None => state,
                    };
                    if !riding {
                        self.last_ride = None;
                    }
                    self.handbrake_touched = false;
                    match vehicle::plan_ride(state, ctx.can_vehicles, ctx.local_last_vehicle) {
                        Ride::OnFoot => {
                            let has_car = matches!(self.car, Car::Here { .. } | Car::Loading { .. } | Car::Asked { .. });
                            let local_inside = self.car.here().is_some() && self.car.here() == self.local_vehicle;
                            // The local player beside its vehicle, or getting into it: kept, and never run over.
                            let mut hold = false;
                            if let Some(vid) = self.car.here().filter(|_| !local_inside) {
                                let apart = ctx.local_pos.zip(coords(vid)).map(|(a, b)| walk::far(a, b));
                                if vehicle::boarding(self.kind, ctx.local_on_foot, apart, ctx.entering == Some(vid)) != Boarding::Apart {
                                    no_collision(ctx.me, vid);
                                    hold = true;
                                }
                            }
                            let preserve = hold || self.preserve_car();
                            match self.leave.step(has_car, local_inside, preserve, now) {
                                Leave::Detach => {
                                    log!("{}: got out; the local player is in, getting into or beside their vehicle, so it is left to them", self.name);
                                    self.let_off_handbrake();
                                    self.car.detach(&mut Live);
                                }
                                Leave::Destroy => {
                                    if self.car.here().is_some() {
                                        log!("{}: got out {} ms ago; their vehicle is removed", self.name, vehicle::CAR_LEAVE_GRACE_MS as u64);
                                    }
                                    // Never under the local player, never one of the world's.
                                    self.let_car_go();
                                }
                                Leave::Wait | Leave::Nothing => {}
                            }
                            self.plan_said = None;
                            self.on_foot(id, state, now, tune, ctx.combat);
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
                    // A handbrake this stand-in set and did not keep set this tick is let off:
                    // never left on under the local player.
                    if !self.handbrake_touched {
                        self.let_off_handbrake();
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
            self.forget_orders();
            self.stance.reset();
        }
    }

    unsafe fn on_foot(&mut self, id: Entity, state: &PlayerSnapshot, now: f64, tune: &Tune, combat: bool) {
        // SAFETY (whole body): as `update`. TASK_JUMP (entity), TASK_CLIMB
        // (entity), TASK_DUCK (entity, ms), TASK_STAND_STILL (entity, ms) and
        // SET_PED_DESIRED_HEADING (entity, radians) as their handlers read them
        // in build 1.0.2.1.
        unsafe {
            self.get_out(id, state.position, state.heading);
            let (Some(here), Some(facing)) = (coords(id), heading(id)) else { return };
            if walk::far(here, state.position) > tune.warp_m {
                place(id, state.position, state.heading);
                self.forget_orders();
                self.stance.reset();
                return;
            }
            // Their moves: a jump, climb or vault is copied as it starts; walking
            // waits while it plays, and while they crouch standing still or are down.
            let still = state.velocity[0].hypot(state.velocity[1]) < walk::STAND_SPEED;
            let step = self.stance.update_posed(state.flags, state.pose_flags, stance::near(here, state.position), still, now);
            let may_move = |id: Entity, seated: bool| -> bool {
                stance::may_take_move(&MoveGuard {
                    dead: asks(Native::IsEntityDead, id) || asks(Native::IsPedDeadOrDying, id),
                    seated,
                    climbing: asks(Native::IsPedClimbing, id),
                    vaulting: asks(Native::IsPedVaulting, id),
                    jumping: asks(Native::IsPedJumping, id),
                    falling: asks(Native::IsPedFalling, id),
                    ragdoll: asks(Native::IsPedRagdoll, id),
                })
            };
            if step.jump && may_move(id, self.seated_in.is_some()) {
                call(Native::TaskJump, Args::new().entity(id));
                self.forget_orders();
                if !self.jump_said {
                    self.jump_said = true;
                    log!("{}: jumps as the remote player jumps (walking held {} ms)", self.name, stance::JUMP_MS as u64);
                }
            }
            if step.climb && climb_sync_on() && may_move(id, self.seated_in.is_some()) {
                call(Native::TaskClimb, Args::new().entity(id));
                self.forget_orders();
                if !self.climb_said {
                    self.climb_said = true;
                    log!("{}: climbs as the remote player climbs or vaults (walking held {} ms)", self.name, stance::CLIMB_MS as u64);
                }
            }
            if step.duck {
                call(Native::TaskDuck, Args::new().entity(id).int(stance::DUCK_MS));
                self.walk = None;
                self.standing = false;
                self.aim = None;
            }
            if step.check_level && stance::off_level(here, state.position) {
                place(id, state.position, state.heading);
                self.forget_orders();
                self.level_fixes += 1;
                if now - self.level_said_ms >= LEVEL_LOG_MS {
                    log!(
                        "{}: left on another level after a move ({:+.1} m): put beside the remote player ({} time(s) since the last line)",
                        self.name,
                        here[2] - state.position[2],
                        self.level_fixes
                    );
                    self.level_said_ms = now;
                    self.level_fixes = 0;
                }
                return;
            }
            if step.hold {
                self.stuck.reset();
                return;
            }
            // Aiming with them: the aim order walks it too.
            if combat && self.aiming(id, state, here, now) {
                self.stuck.reset();
                return;
            }
            // Hand to hand: the weapon is kept like theirs (fists stay fists); it
            // faces where they face. No swing is ordered: this build's melee
            // tasks take a parameter block nobody has read.
            if state.pose_flags & pose::MELEE != 0 {
                call(Native::SetPedDesiredHeading, Args::new().entity(id).float(state.heading));
                if !self.melee_said {
                    self.melee_said = true;
                    log!("{}: the remote player fights hand to hand (weapon {:#x}): facing with them", self.name, state.weapon);
                }
            } else {
                self.melee_said = false;
            }
            // A curb or a low ledge it walked up to: climbed before it counts as stuck.
            let speed = velocity_of(id).map_or(0.0, |v| v[0].hypot(v[1]));
            if climb_sync_on()
                && self.curb.step(here, state.position, speed, self.walk.is_some(), step.hold, now)
                && may_move(id, self.seated_in.is_some())
            {
                call(Native::TaskClimb, Args::new().entity(id));
                self.forget_orders();
                if !self.curb_said {
                    self.curb_said = true;
                    log!("{}: stalled at a curb or ledge ({:+.2} m): climbs it", self.name, state.position[2] - here[2]);
                }
                return;
            }
            // Walking into something only this game has: put where it should be.
            if self.stuck.step(here, state.position, self.walk.is_some(), now) {
                place(id, state.position, state.heading);
                self.forget_orders();
                if let Some(n) = self.stuck.log_due(now) {
                    log!(
                        "{}: stuck {:.1} m short of the remote player (a door or something only in this game?): put there ({n} time(s) since the last line)",
                        self.name,
                        walk::far(here, state.position)
                    );
                }
                return;
            }
            let (next, turning) = match walk::foot_plan(state, here, facing, self.standing, tune) {
                Foot::Nothing => return,
                Foot::StandStill => {
                    // Once: then left to the title's own idle animations.
                    call(Native::TaskStandStill, Args::new().entity(id).int(-1));
                    self.walk = None;
                    self.standing = true;
                    self.told_ms = now;
                    return;
                }
                Foot::Walk(w) => (w, false),
                Foot::Turn(w) => (w, true),
            };
            let soon = now - self.told_ms < f64::from(tune.every_ms);
            if (soon && !walk::changes_kind(self.walk.as_ref(), &next)) || !walk::worth_telling(self.walk.as_ref(), &next, tune) {
                return;
            }
            if turning {
                call(Native::SetPedDesiredHeading, Args::new().entity(id).float(next.heading));
            }
            let mut args = Args::new().entity(id);
            for cell in walk::walk_cells(&next) {
                args = args.cell(cell);
            }
            call(Native::TaskGoStraightToCoord, args);
            self.walk = Some(next);
            self.standing = false;
            self.told_ms = now;
        }
    }

    /// Keeps the stand-in's weapon like the remote player's: given through the
    /// title's own transaction (the basic loadout collection when refused),
    /// then put in its hands, every step checked against the title.
    unsafe fn arm(&mut self, id: Entity, state: &PlayerSnapshot, now: f64) {
        if now - self.weapon_ms < WEAPON_EVERY_MS {
            return;
        }
        self.weapon_ms = now;
        let want = state.weapon;
        // SAFETY (whole body): as `update`. IS_WEAPON_VALID (hash), HAS_PED_GOT_WEAPON
        // (entity, hash, int, bool), SET_CURRENT_PED_WEAPON (entity, hash, bool, int,
        // bool, bool, int), SET_PED_INFINITE_AMMO_CLIP (entity, bool) and
        // _GIVE_WEAPON_COLLECTION_TO_PED (entity, hash, hash) as their handlers read
        // them in build 1.0.2.1.
        unsafe {
            self.held = held_weapon(id);
            let valid = want != 0
                && want != combat::UNARMED
                && call(Native::IsWeaponValid, Args::new().cell(u64::from(want))).is_some_and(|r| r[0] as u8 != 0);
            let has = valid && call(Native::HasPedGotWeapon, Args::new().entity(id).cell(u64::from(want)).int(0).flag(false)).is_some_and(|r| r[0] as u8 != 0);
            let mut step = self.weapons.step(want, valid, has, self.held, now);
            if let WeaponStep::Submit(w) = step {
                let tx = rt::submit_weapon(id, w);
                if tx != WeaponTx::Submitted {
                    log!("{}: weapon {w:#x} not given by the title's transaction ({tx:?}): basic loadout collection instead", self.name);
                }
                step = self.weapons.submitted(tx == WeaponTx::Submitted, now);
            }
            let equip = |w: u32| {
                call(Native::SetCurrentPedWeapon, Args::new().entity(id).cell(u64::from(w)).flag(true).int(0).flag(false).flag(false).int(0));
            };
            match step {
                WeaponStep::Collection => {
                    call(Native::GiveWeaponCollectionToPed, Args::new().entity(id).cell(u64::from(combat::LOADOUT_COLLECTION)).cell(u64::from(combat::LOADOUT)));
                }
                WeaponStep::Equip(w) => {
                    equip(w);
                    call(Native::SetPedInfiniteAmmoClip, Args::new().entity(id).flag(true));
                }
                WeaponStep::Holster => equip(combat::UNARMED),
                WeaponStep::Nothing | WeaponStep::Submit(_) => {}
            }
            if let Some(w) = self.weapons.equipped()
                && w != self.weapon_said
            {
                self.weapon_said = w;
                log!("{}: holds the remote player's weapon {w:#x}", self.name);
            }
            if self.weapons.is_refused(want) && want != self.refused_said {
                self.refused_said = want;
                log!("{}: weapon {want:#x} could not be given or equipped; asked again in {} s (shots are still shown)", self.name, combat::REFUSED_MS as u64 / 1000);
            }
        }
    }

    /// Shows the remote player's new shots as the title's own bullets at zero
    /// damage, paced, from the stand-in's weapon to where they aim (or ahead).
    unsafe fn fire(&mut self, id: Entity, state: &PlayerSnapshot, now: f64) {
        self.gunfire.observe(state.shots);
        if self.gunfire.pending() == 0 {
            return;
        }
        // SAFETY (whole body): as `update`. GET_CURRENT_PED_WEAPON_ENTITY_INDEX
        // (entity, int) and SHOOT_SINGLE_BULLET_BETWEEN_COORDS (12 cells) as
        // their handlers read them in build 1.0.2.1.
        unsafe {
            let weapon = if is_gun(self.held) {
                self.held
            } else if is_gun(state.weapon) {
                state.weapon
            } else {
                self.gunfire.clear();
                return;
            };
            if !self.gunfire.tick(now) {
                return;
            }
            let muzzle = call(Native::GetCurrentPedWeaponEntityIndex, Args::new().entity(id).int(0)).and_then(entity_of).and_then(|w| coords(w));
            let Some(from) = muzzle.or_else(|| coords(id).map(combat::muzzle_fallback)) else { return };
            let to = if state.pose_flags & pose::AIMING != 0 { state.aim_at } else { combat::hip_fire_target(state.position, state.heading) };
            call(Native::ShootSingleBulletBetweenCoords, combat::shot_args(from, to, weapon, id));
            if !self.shot_said {
                self.shot_said = true;
                log!(
                    "{}: shows the remote player's shots as zero-damage bullets (weapon {weapon:#x}, from the {})",
                    self.name,
                    if muzzle.is_some() { "weapon" } else { "stand-in" }
                );
            }
        }
    }

    /// While the remote player aims a gun the stand-in holds: aim with them
    /// (and walk with them); whether it aims.
    unsafe fn aiming(&mut self, id: Entity, state: &PlayerSnapshot, here: Vec3, now: f64) -> bool {
        // SAFETY (whole body): as `update`. TASK_GO_TO_COORD_WHILE_AIMING_AT_COORD
        // (13 cells) as its handler reads it in build 1.0.2.1.
        unsafe {
            let wants = state.pose_flags & pose::AIMING != 0 && is_gun(state.weapon) && is_gun(self.held);
            let order = if wants { combat::aim_order(state.position, state.velocity, state.aim_at, here) } else { None };
            let Some(order) = order else {
                if self.aim.take().is_some() {
                    // Walking orders at once: the next one ends the aim.
                    self.walk = None;
                    self.standing = false;
                    self.told_ms = f64::MIN;
                }
                return false;
            };
            if combat::aim_retask(self.aim.as_ref(), &order, now - self.aim_ms) {
                call(Native::TaskGoToCoordWhileAimingAtCoord, combat::aim_args(id, &order));
                self.aim = Some(order);
                self.aim_ms = now;
                self.walk = None;
                self.standing = false;
                if !self.aim_said {
                    self.aim_said = true;
                    log!("{}: aims with the remote player (weapon {:#x})", self.name, self.held);
                }
            }
            true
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
                // IS_VEHICLE_SEAT_FREE (vehicle, seat) as its handler reads it in build 1.0.2.1.
                let free = if occupant.is_none() {
                    call(Native::IsVehicleSeatFree, Args::new().entity(vid).int(i32::from(seat))).map(|r| r[0] as u8 != 0)
                } else {
                    None
                };
                let mut fix = vehicle::seat_fix(occupant, id, protected, apart, free);
                if fix == SeatFix::Wait {
                    if self.seat_check.wait_more() {
                        break false;
                    }
                    log!("{}: seat {seat} stayed taken with nobody in it for {} checks: seated anyway", self.name, vehicle::SEAT_WAIT_CHECKS);
                    fix = SeatFix::Reseat { evict: false, teleport: apart.is_none_or(|d| d > vehicle::SEAT_TELEPORT_M) };
                } else {
                    self.seat_check.settled();
                }
                match fix {
                    SeatFix::Wait => break false,
                    SeatFix::Fine => break true,
                    SeatFix::Blocked => match vehicle::next_seat(seat) {
                        Some(next) => seat = next,
                        None => break false,
                    },
                    SeatFix::Reseat { evict, teleport } => {
                        if evict && let Some(o) = occupant {
                            unseat(o);
                        }
                        // Already in (or getting into) that vehicle: seated straight from
                        // there, never pulled out and dropped beside it first.
                        let using = call(Native::GetVehiclePedIsUsing, Args::new().entity(id).flag(false)).and_then(entity_of) == Some(vid);
                        if !using {
                            unseat(id);
                            if teleport && let Some(at) = coords(vid) {
                                put(id, [at[0], at[1], at[2] + 1.0]);
                            }
                            // Moving with the vehicle: no fling when the seat takes it.
                            if let Some(v) = velocity_of(vid) {
                                call(Native::SetEntityVelocity, Args::new().entity(id).vector(v));
                            }
                        }
                        if self.knock_set != Some(vid) {
                            // SET_PED_CAN_BE_KNOCKED_OFF_VEHICLE (ped, 1): never thrown off by a jolt.
                            call(Native::SetPedCanBeKnockedOffVehicle, Args::new().entity(id).int(1));
                            self.knock_set = Some(vid);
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
        self.forget_orders();
        self.seat_check.ok = Some(ok);
        ok
    }

    /// Sets the handbrake of `vid` (a vehicle on wheels this stand-in steers).
    unsafe fn set_handbrake(&mut self, vid: Entity, on: bool) {
        self.handbrake_touched = true;
        if on == (self.handbrake == Some(vid)) {
            return;
        }
        // SAFETY (whole body): as `update`; SET_VEHICLE_HANDBRAKE (vehicle, bool).
        unsafe {
            if on && self.handbrake.is_some() {
                self.let_off_handbrake();
            }
            call(Native::SetVehicleHandbrake, Args::new().entity(vid).flag(on));
        }
        self.handbrake = on.then_some(vid);
    }

    /// Lets off the handbrake this stand-in set, if any.
    unsafe fn let_off_handbrake(&mut self) {
        if let Some(vid) = self.handbrake.take() {
            // SAFETY: as `update`.
            unsafe {
                if exists(vid) {
                    call(Native::SetVehicleHandbrake, Args::new().entity(vid).flag(false));
                }
            }
        }
    }

    /// Holds `vid` still while the local player gets into it.
    unsafe fn hold_still(&mut self, vid: Entity) {
        // SAFETY (whole body): as `update`.
        unsafe {
            if self.kind.on_wheels() {
                self.set_handbrake(vid, true);
                let vz = velocity_of(vid).map_or(0.0, |v| v[2]);
                call(Native::SetEntityVelocity, Args::new().entity(vid).vector([0.0, 0.0, vz]));
            } else {
                call(Native::SetEntityVelocity, Args::new().entity(vid).vector([0.0; 3]));
            }
        }
    }

    /// Puts a vehicle on wheels this stand-in made (a new one) on the road,
    /// once: never one adopted from the world, nor one the local player sits
    /// in or is getting into.
    unsafe fn ground_once(&mut self, vid: Entity) {
        if self.grounded == Some(vid) {
            return;
        }
        self.grounded = Some(vid);
        if vehicle::may_ground(self.kind, self.car.adopted(), vid, self.local_vehicle, self.entering) {
            // SAFETY: as `update`.
            unsafe { on_ground_properly(vid) };
        }
    }

    /// Moves vehicle `vid` the way the remote driver's moves, by the rules of
    /// its kind; `local_inside`: the local player rides in it (glided much
    /// longer before a warp).
    unsafe fn steer_vehicle(&mut self, vid: Entity, want: &VehicleSnapshot, tune: &Tune, local_inside: bool, now: f64) {
        let kind = self.kind;
        // SAFETY (whole body): as `update`. IS_ENTITY_IN_AIR (entity) and
        // GET_ENTITY_ROTATION (entity, order; radians) as their handlers read
        // them in build 1.0.2.1.
        unsafe {
            let Some(here) = coords(vid) else { return };
            if vehicle::needs_warp(want.position, here, tune, local_inside) {
                let ground = if kind == VehicleKind::Boat { None } else { ground_z(want.position, 2.0) };
                let to = vehicle::safe_warp_pos(kind, want.position, ground);
                request_collision(to);
                place(vid, to, want.rotation[2]);
                if kind.on_wheels() {
                    on_ground_properly(vid);
                } else {
                    call(Native::SetEntityRotation, Args::new().entity(vid).vector(want.rotation).int(2).flag(true));
                }
                call(Native::SetEntityVelocity, Args::new().entity(vid).vector(want.velocity));
                return;
            }
            let current = velocity_of(vid).unwrap_or([0.0, 0.0, f32::NAN]);
            let on_ground = if kind.on_wheels() { wheels_down(vid) } else { !asks(Native::IsEntityInAir, vid) };
            let ground = if kind.on_wheels() {
                if now - self.ground_probe.0 >= GROUND_PROBE_MS {
                    self.ground_probe = (now, ground_z(here, vehicle::FLOOR_PROBE_M));
                }
                self.ground_probe.1
            } else {
                None
            };
            // On wheels on the ground: ease yaw only (`SetEntityHeading`) so wheel
            // suspension owns pitch, roll and vertical physics without clipping the road.
            if vehicle::use_yaw_only(kind, on_ground) {
                let cur_h = heading(vid).unwrap_or(f32::NAN);
                call(Native::SetEntityHeading, Args::new().entity(vid).float(vehicle::ease_yaw(cur_h, want.rotation[2])));
            } else {
                let rotation = call(Native::GetEntityRotation, Args::new().entity(vid).int(2)).map_or([f32::NAN; 3], vector_of);
                call(Native::SetEntityRotation, Args::new().entity(vid).vector(vehicle::blend_rotation_typed(kind, rotation, want.rotation)).int(2).flag(true));
            }
            let s = vehicle::steer_typed(kind, want.position, want.velocity, here, current, on_ground, ground, tune);
            if let Some(z) = s.lift_to {
                put(vid, [here[0], here[1], z]);
                on_ground_properly(vid);
                self.ground_probe.0 = f64::MIN;
                log!("{}: their vehicle sank into the road ({:.2} m): lifted back onto it", self.name, z - here[2]);
            }
            if kind.on_wheels() {
                self.set_handbrake(vid, s.handbrake);
            }
            call(Native::SetEntityVelocity, Args::new().entity(vid).vector(s.velocity));
        }
    }

    /// The local player near or getting into `vid` (a remote player's vehicle
    /// on foot): no collision between them; `true` while getting in (the
    /// vehicle then holds still).
    unsafe fn guard_boarding(&mut self, vid: Entity, ctx: &Ctx) -> bool {
        // SAFETY (whole body): as `update`.
        unsafe {
            let apart = ctx.local_pos.zip(coords(vid)).map(|(a, b)| walk::far(a, b));
            let b = vehicle::boarding(self.kind, ctx.local_on_foot, apart, ctx.entering == Some(vid));
            if b == Boarding::Apart {
                return false;
            }
            no_collision(ctx.me, vid);
            if self.board_said != Some(vid) {
                self.board_said = Some(vid);
                log!(
                    "{}: the local player {} their {:?} vehicle: no collision between them{}",
                    self.name,
                    if b == Boarding::Entering { "gets into" } else { "stands by" },
                    self.kind,
                    if b == Boarding::Entering { ", held still" } else { "" }
                );
            }
            b == Boarding::Entering
        }
    }

    unsafe fn drive(&mut self, id: Entity, state: &PlayerSnapshot, model: u64, now: f64, tune: &Tune, ctx: &Ctx) {
        let want = &state.vehicle;
        // SAFETY (whole body): as `update`.
        unsafe {
            self.kind = kind_of(model, want.kind, now);
            let wanted = Wanted { model, net_id: want.net_id, kind: self.kind, at: want.position };
            let kind = self.kind;
            let plan = {
                let book = ctx.book.borrow();
                vehicle::plan_drive(wanted, &self.car, ctx.local_pos, ctx.local_ride, &book, || nearby_vehicles(model, want.position, kind, ctx.taken))
            };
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
                        log!("{}: the local player sits in the {model:#x} they drive: their duplicate goes", self.name);
                        self.let_car_go();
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
                    ctx.book.borrow_mut().bind(want.net_id, model, vid);
                    self.ensure_seated(id, vid, seat, now, ctx.protected);
                    if steer && self.seat == -1 {
                        let cstep = self.car_gate.step(vid, collision_loaded(vid), false, now);
                        if cstep.set_load_flag {
                            set_load_collision(vid, true);
                        }
                        if cstep.request_collision {
                            request_collision(want.position);
                        }
                        if let Some(f) = cstep.set_frozen {
                            freeze(vid, f);
                        }
                        self.steer_vehicle(vid, want, tune, true, now);
                    }
                    return;
                }
                DrivePlan::Adopt { record, id: vid } => {
                    log!("{}: takes the empty {model:#x} already there instead of making a duplicate", self.name);
                    if self.seated_in.is_some() && self.seated_in != Some(vid) {
                        self.get_out(id, want.position, state.heading);
                    }
                    if self.car.model().is_some() && self.car.here() != Some(vid) {
                        // Its old one goes first, guarded (never under or beside the local player).
                        self.let_car_go();
                    }
                    self.car.adopt(&mut Live, model, record, vid);
                    ctx.book.borrow_mut().bind(want.net_id, model, vid);
                }
                DrivePlan::Own => {}
            }
            // Sitting in someone else's vehicle: out first.
            if self.seated_in.is_some() && self.seated_in != self.car.here() {
                self.get_out(id, want.position, state.heading);
            }
            // Another model now: the old one goes, guarded (left to the local player
            // if they are in it, getting into it or beside it; the world's if adopted).
            if self.car.model().is_some_and(|m| m != model) {
                self.let_car_go();
            }
            if matches!(self.car, Car::None) && !model_ready_or_budget(model) {
                return;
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
                self.car_gate.reset();
                return;
            }
            ctx.book.borrow_mut().bind(want.net_id, model, vid);
            let local_inside = ctx.local_ride.is_some_and(|l| l.id == vid);
            // The local player walking up to it or getting into it: never run over.
            let entering = self.guard_boarding(vid, ctx);
            let cstep = self.car_gate.step(vid, collision_loaded(vid), !local_inside && !entering, now);
            if cstep.set_load_flag {
                set_load_collision(vid, true);
            }
            if cstep.request_collision {
                request_collision(want.position);
            }
            if let Some(f) = cstep.set_frozen {
                freeze(vid, f);
            }
            if cstep.ground_now {
                self.ground_once(vid);
            }
            let first = self.seated_in != Some(vid);
            self.ensure_seated(id, vid, -1, now, ctx.protected);
            if first {
                log!("{}: driving a {:#x} ({:?}, network id {})", self.name, model, self.kind, want.net_id);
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
                if entering {
                    self.hold_still(vid);
                } else if cstep.mode != CollisionMode::Drive {
                    // Frozen while static road bounds stream in: glide smoothly without gravity drop.
                    let next_pos = coords(vid).map_or(want.position, |h| vehicle::glide_pos(h, want.position));
                    let next_yaw = vehicle::ease_yaw(heading(vid).unwrap_or(f32::NAN), want.rotation[2]);
                    place(vid, next_pos, next_yaw);
                } else {
                    self.steer_vehicle(vid, want, tune, local_inside, now);
                }
            }
        }
    }

    unsafe fn passenger(&mut self, id: Entity, state: &PlayerSnapshot, model: u64, seat: i8, now: f64, ctx: &Ctx) {
        let at = state.vehicle.position;
        // SAFETY (whole body): as `update`.
        unsafe {
            self.kind = kind_of(model, state.vehicle.kind, now);
            let wanted = Wanted { model, net_id: state.vehicle.net_id, kind: self.kind, at };
            let found = vehicle::find_seat(ctx.seats, wanted, &ctx.book.borrow()).or_else(|| {
                // Seated in a vehicle of that model that is still here: kept in it
                // (a report that drifted out of reach never throws it out).
                self.seated_in
                    .filter(|v| exists(*v) && self::model(*v) == model)
                    .and_then(|v| Some(Seatable { id: v, model, at: coords(v)?, net_id: state.vehicle.net_id }))
            });
            match found {
                Some(host) => {
                    ctx.book.borrow_mut().bind(state.vehicle.net_id, model, host.id);
                    let first = self.seated_in != Some(host.id);
                    if first {
                        // Its own vehicle is not needed any more.
                        if self.car.model().is_some() && self.car.here() != Some(host.id) {
                            if self.seated_in.is_some() && self.seated_in == self.car.here() {
                                unseat(id);
                            }
                            self.let_car_go();
                        }
                        self.forget_orders();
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
    /// The remote players' waypoints: style, when styles were last tried,
    /// and (player, blip, place) of each blip made.
    waypoint_style: Option<u32>,
    waypoint_tried_ms: f64,
    waypoints: Vec<(u8, i32, Vec3)>,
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

/// A blip for a remote player's waypoint, in a style of its own.
unsafe fn add_waypoint_blip(map: &mut OnMap, at: Vec3, now: f64) -> Option<i32> {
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
        if let Some(style) = map.waypoint_style {
            return make(style);
        }
        if now - map.waypoint_tried_ms < STYLES_AGAIN_MS {
            return None;
        }
        for (name, style) in waypoint_styles(map.style) {
            if let Some(blip) = make(style) {
                log!("remote players' map waypoints shown with blip style {name}");
                map.waypoint_style = Some(style);
                return Some(blip);
            }
        }
        map.waypoint_tried_ms = now;
        log!("no waypoint blip style this build has was found: remote waypoints not shown");
        None
    }
}

/// Keeps one blip per remote player's map waypoint (`wanted`: shown at all).
/// Only blips made here are touched, never the local player's own waypoint.
unsafe fn show_waypoints(map: &mut OnMap, slots: &[RemoteSlot], wanted: bool, now: f64) {
    // SAFETY (whole body): commands of the title on its script thread, on the keeper.
    unsafe {
        // Blips the title took away are made again.
        map.waypoints.retain(|(player, blip, _)| {
            let there = blip_exists(*blip);
            if !there {
                log!("waypoint blip of remote player {player} was removed by the game; made again");
            }
            there
        });
        let want: Vec<(u8, Vec3)> = if wanted { slots.iter().filter_map(|s| s.waypoint.get().map(|at| (s.player_id, at))).collect() } else { Vec::new() };
        let have: Vec<(u8, Vec3)> = map.waypoints.iter().map(|(player, _, at)| (*player, *at)).collect();
        for step in plan_waypoint_blips(&have, &want) {
            match step {
                WaypointBlip::Add { player, at } => {
                    if let Some(blip) = add_waypoint_blip(map, at, now) {
                        let name = slots.iter().find(|s| s.player_id == player).map_or_else(String::new, |s| get_str(&s.name));
                        log!("{name}: map waypoint shown at {at:.0?}");
                        map.waypoints.push((player, blip, at));
                    }
                }
                WaypointBlip::Move { index, at } => {
                    call(Native::SetBlipCoords, Args::new().int(map.waypoints[index].1).vector(at));
                    map.waypoints[index].2 = at;
                }
                WaypointBlip::Remove { index } => {
                    let (player, blip, _) = map.waypoints.remove(index);
                    remove_blip(blip);
                    log!("map waypoint of remote player {player} removed ({})", if wanted { "cleared or gone" } else { "blips off or bridge gone" });
                }
            }
        }
    }
}

/// Keeps a blip where each remote player is (and one where each one's
/// waypoint is); with `wanted` off or no slots, takes them away.
unsafe fn show_on_map(map: &mut OnMap, slots: &[RemoteSlot], wanted: bool, now: f64) {
    if !wanted && map.blips.is_empty() && map.waypoints.is_empty() {
        return;
    }
    // SAFETY (whole body): commands of the title on its script thread.
    unsafe {
        let Some(script) = rt::script_now() else { return };
        match map.keeper.ride(script, now) {
            OnKeeper::No => return,
            OnKeeper::Yes { fresh: true } => {
                map.blips.clear();
                map.waypoints.clear();
            }
            OnKeeper::Yes { fresh: false } => {}
        }
        let shown = |player: u8| wanted && slots.iter().any(|s| s.player_id == player);
        for (player, blip) in &map.blips {
            if !shown(*player) {
                remove_blip(*blip);
            }
        }
        map.blips.retain(|(player, _)| shown(*player));
        if !wanted {
            show_waypoints(map, slots, false, now);
            return;
        }
        if now - map.moved_ms < BLIPS_EVERY_MS {
            return;
        }
        map.moved_ms = now;
        show_waypoints(map, slots, true, now);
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

// ---- combat mirror (guest) ----

#[derive(Debug)]
enum MirrorStage {
    Loading { number: u32, since: f64 },
    Here { ped: usize, id: Entity },
    Failed { until: f64 },
}

struct MirroredPed {
    npc_id: u16,
    model: u64,
    hold: ModelHold,
    stage: MirrorStage,
    trap: HitTrap,
    dead_here_since: Option<f64>,
    was_dead: bool,
    told_ms: f64,
    standing: bool,
    shot_ms: f64,
    weapons: WeaponSync,
    weapon_ms: f64,
    held: u32,
    aim_ms: f64,
    /// `(traffic_net_id, vehicle_entity, seat_index)` when seated inside a mirrored vehicle.
    seated_veh: Option<(u16, Entity, i8)>,
}

impl MirroredPed {
    unsafe fn start(npc: &MirrorNpcSnapshot, now: f64) -> Result<MirroredPed, &'static str> {
        // SAFETY: commands and engine lookups on the script thread.
        unsafe {
            if !rt::can_people() {
                return Err("people creation unavailable");
            }
            if !asks_model(Native::IsModelValid, npc.model) {
                return Err("model invalid");
            }
            let Some(number) = rt::model_number(npc.model) else {
                return Err("model number not found");
            };
            Ok(MirroredPed {
                npc_id: npc.id,
                model: npc.model,
                hold: ModelHold::ask(npc.model),
                stage: MirrorStage::Loading { number, since: now },
                trap: HitTrap::new(200),
                dead_here_since: None,
                was_dead: false,
                told_ms: f64::MIN,
                standing: false,
                shot_ms: f64::MIN,
                weapons: WeaponSync::default(),
                weapon_ms: f64::MIN,
                held: 0,
                aim_ms: f64::MIN,
                seated_veh: None,
            })
        }
    }

    unsafe fn remove(&mut self) {
        // SAFETY: on the script thread; touched only while it is there.
        unsafe {
            if let MirrorStage::Here { ped, id } = self.stage
                && exists(id)
            {
                rt::destroy(ped);
            }
            self.hold.release();
        }
        self.stage = MirrorStage::Failed { until: f64::MAX };
    }

    unsafe fn arm(&mut self, id: Entity, want: u32, now: f64) {
        if now - self.weapon_ms < WEAPON_EVERY_MS {
            return;
        }
        self.weapon_ms = now;
        // SAFETY: as `Avatar::arm`.
        unsafe {
            self.held = held_weapon(id);
            let valid = want != 0
                && want != combat::UNARMED
                && call(Native::IsWeaponValid, Args::new().cell(u64::from(want))).is_some_and(|r| r[0] as u8 != 0);
            let has = valid && call(Native::HasPedGotWeapon, Args::new().entity(id).cell(u64::from(want)).int(0).flag(false)).is_some_and(|r| r[0] as u8 != 0);
            let mut step = self.weapons.step(want, valid, has, self.held, now);
            if let WeaponStep::Submit(w) = step {
                let tx = rt::submit_weapon(id, w);
                step = self.weapons.submitted(tx == WeaponTx::Submitted, now);
            }
            let equip = |w: u32| {
                call(Native::SetCurrentPedWeapon, Args::new().entity(id).cell(u64::from(w)).flag(true).int(0).flag(false).flag(false).int(0));
            };
            match step {
                WeaponStep::Collection => {
                    call(Native::GiveWeaponCollectionToPed, Args::new().entity(id).cell(u64::from(combat::LOADOUT_COLLECTION)).cell(u64::from(combat::LOADOUT)));
                }
                WeaponStep::Equip(w) => {
                    equip(w);
                    call(Native::SetPedInfiniteAmmoClip, Args::new().entity(id).flag(true));
                }
                WeaponStep::Holster => equip(combat::UNARMED),
                WeaponStep::Nothing | WeaponStep::Submit(_) => {}
            }
        }
    }
}

/// Drops every guest mirror ped cleanly.
unsafe fn clear_mirrors(mirrors: &mut Vec<MirroredPed>) {
    // SAFETY: on the script thread.
    unsafe {
        for m in mirrors.iter_mut() {
            m.remove();
        }
    }
    mirrors.clear();
}

/// Host: collects nearby combat/mission people and applies incoming guest hits.
unsafe fn step_host_mirror(g: &mut Game, me: Entity, b: Option<&BridgeToGame>, slots: &[RemoteSlot], world_settled: bool, now: f64) {
    let active = world_settled
        && combat_mirror_on()
        && b.is_some_and(|b| b.is_host != 0 && b.flags & ipc_flags::COMBAT_MIRROR != 0)
        && !slots.is_empty();
    if !active {
        if g.host_mirror.clear(now) {
            g.mirror_out = [MirrorNpcSnapshot::default(); MAX_MIRROR_NPCS];
            g.mirror_out_count = 0;
            g.mirror_out_seq = g.host_mirror.seq();
            if g.mirror_host_said > 0 {
                g.mirror_host_said = 0;
                log!("combat mirror (host): cleared shared people");
            }
        }
        if b.is_none() {
            g.host_hits_seen = None;
        }
        return;
    }
    // SAFETY (whole body): commands and pool reads on the script thread.
    unsafe {
        if let Some(b) = b {
            if g.host_hits_seen.is_none() {
                g.host_hits_seen = Some(b.npc_hit_seq);
            }
            for (_n, slot_idx) in new_hits(g.host_hits_seen, b.npc_hit_seq) {
                let hit = b.npc_hits[slot_idx];
                let from_player = b.npc_hit_from[slot_idx];
                let Some(real_id) = g.host_mirror.entity_of(hit.npc_id) else { continue };
                if !exists(real_id) || asks(Native::IsEntityDead, real_id) {
                    continue;
                }
                let cur_hp = call(Native::GetEntityHealth, Args::new().entity(real_id)).map_or(0, |r| r[0] as i32);
                let next_hp = mirror::damaged_health(cur_hp, hit.damage);
                let attacker = g.avatars.iter().find(|a| a.player == from_player).and_then(Avatar::here).unwrap_or([0, 0]);
                set_health_by(real_id, next_hp, attacker);
                if !g.host_hit_said || next_hp == 0 {
                    g.host_hit_said = true;
                    log!(
                        "combat mirror (host): applied player {from_player}'s hit on npc #{} (-{} hp -> {})",
                        hit.npc_id,
                        hit.damage,
                        next_hp
                    );
                }
            }
            g.host_hits_seen = Some(b.npc_hit_seq);
        }

        if !g.host_mirror.due(now) {
            return;
        }
        let Some(me_pos) = g.local.map(|l| l.position) else { return };
        let mut skip: Vec<Entity> = Vec::with_capacity(g.avatars.len() + 3);
        skip.push(me);
        if let Some(sec) = rt::secondary_ped() {
            skip.push(sec);
        }
        if let Some(orig) = g.role_switch.parked_orig() {
            skip.push(orig);
        }
        skip.extend(g.avatars.iter().filter_map(Avatar::here));

        // Passers-by too, while the street traffic is shared.
        let ambient = world_traffic_on() && b.is_some_and(|b| b.flags & ipc_flags::WORLD_TRAFFIC != 0);
        let mut records: Vec<(u16, u16, usize)> = Vec::with_capacity(128);
        rt::each_ped_at(|slot, generation, record| records.push((slot, generation, record)));

        let mut seen: Vec<Seen> = Vec::new();
        let max_host_reach = mirror::HOST_RANGE_M + mirror::STICKY_EXTRA_M;
        let max_ambient_reach = mirror::AMBIENT_RANGE_M + mirror::STICKY_EXTRA_M;
        for (slot, generation, record) in records {
            let Some(id) = rt::script_id(record) else { continue };
            if skip.contains(&id) || !exists(id) {
                continue;
            }
            let Some(at) = coords(id) else { continue };
            let dist = walk::far(at, me_pos);
            if dist > max_host_reach {
                continue;
            }
            if !asks(Native::IsPedHuman, id) || asks(Native::IsPedAPlayer, id) {
                continue;
            }
            let in_veh = call(Native::IsPedInAnyVehicle, Args::new().entity(id).flag(false).flag(false).flag(false)).is_some_and(|r| r[0] as u8 != 0);
            let (vehicle_net_id, seat_index) = if in_veh {
                let Some(veh) = call(Native::GetVehiclePedIsUsing, Args::new().entity(id).flag(false)).and_then(entity_of) else {
                    continue;
                };
                let Some(vid_net) = g.host_traffic.id_of_entity(veh) else {
                    continue;
                };
                let Some(seat) = (-1i8..=7i8).find(|&s| in_seat(veh, s) == Some(id)) else {
                    continue;
                };
                (u32::from(vid_net), seat)
            } else {
                (0, -1)
            };
            let in_combat = call(Native::IsPedInCombat, Args::new().entity(id).entity([0, 0])).is_some_and(|r| r[0] as u8 != 0);
            let fleeing = asks(Native::IsPedFleeing, id);
            let mission = asks(Native::IsEntityAMissionEntity, id);
            let relationship = call(Native::GetRelationshipBetweenPeds, Args::new().entity(id).entity(me)).map_or(255, |r| r[0] as u32);
            let fights = in_combat || fleeing || mission || mirror::hostile_relationship(relationship);
            if !fights && vehicle_net_id == 0 && !(ambient && dist <= max_ambient_reach) {
                continue;
            }
            let m = {
                let m = model(id);
                if m != 0 { m } else { rt::model_key(record).unwrap_or(0) }
            };
            if m == 0 || rt::is_visible(id) == Some(false) || !asks_model(Native::IsModelValid, m) || rt::model_number(m).is_none() {
                continue;
            }
            let dead = asks(Native::IsEntityDead, id) || asks(Native::IsPedDeadOrDying, id);
            let hp = call(Native::GetEntityHealth, Args::new().entity(id)).map_or(0, |r| r[0] as i32);
            let max_hp = ped_max_health(id).max(100);
            let w = held_weapon(id);
            let shooting = !dead && asks(Native::IsPedShooting, id);
            let aiming = !dead && (shooting || (in_combat && is_gun(w)));
            seen.push(Seen {
                key: (slot, generation),
                entity: id,
                model: m,
                at,
                heading: heading(id).unwrap_or(0.0),
                weapon: w,
                health_pct: if dead { 0 } else { down::health_pct(hp, max_hp) },
                dead,
                in_vehicle: in_veh,
                vehicle_net_id,
                seat_index,
                in_combat,
                fleeing,
                mission,
                relationship,
                shooting,
                aiming,
            });
        }
        let list = g.host_mirror.select(me_pos, &seen, ambient, now);
        g.mirror_out = [MirrorNpcSnapshot::default(); MAX_MIRROR_NPCS];
        for (dst, src) in g.mirror_out.iter_mut().zip(&list) {
            *dst = *src;
        }
        g.mirror_out_count = list.len() as u8;
        g.mirror_out_seq = g.host_mirror.seq();
        if (list.is_empty()) != (g.mirror_host_said == 0) {
            g.mirror_host_said = list.len();
            log!(
                "combat mirror (host): sharing {} nearby person(s) ({} passer(s)-by)",
                list.len(),
                list.iter().filter(|n| n.flags & npc_flag::AMBIENT != 0).count()
            );
        }
    }
}

/// Guest: mirrors the host's combat/mission people, thins ambient people while
/// mirroring, and traps local player hits to send back to the host.
unsafe fn step_guest_mirror(g: &mut Game, me: Entity, b: Option<&BridgeToGame>, slots: &[RemoteSlot], world_settled: bool, pause_mirrors: bool, now: f64) {
    if let Some(b) = b.filter(|b| b.is_host == 0) {
        let count = usize::from(b.mirror_npcs_count).min(MAX_MIRROR_NPCS);
        g.guest_mirror.take(b.mirror_npcs_seq, &b.mirror_npcs[..count]);
    } else {
        g.guest_mirror.reset();
        g.hit_queue.drop_pending();
    }
    let host_pos = slots.iter().find(|s| s.player_id == 0).map(|s| blip_at(&s.state));
    let me_pos = g.local.map(|l| l.position);
    let enabled = world_settled && combat_mirror_on() && b.is_some_and(|b| b.is_host == 0 && b.flags & ipc_flags::COMBAT_MIRROR != 0);
    let active = mirror::guest_active(g.guest_mirror.active, enabled, host_pos, me_pos, !g.guest_mirror.npcs.is_empty());
    if active != g.guest_mirror.active {
        g.guest_mirror.active = active;
        log!(
            "combat mirror (guest): {}",
            if active { "active near host (thinning ambient people)" } else { "inactive; clearing mirrored people" }
        );
    }
    // SAFETY (whole body): commands and engine lookups on the script thread.
    unsafe {
        if !active {
            if !g.mirrors.is_empty() {
                clear_mirrors(&mut g.mirrors);
            }
            g.mirror_diag_last = (0, 0, 0);
            return;
        }

        let existing: Vec<(u16, u64)> = g.mirrors.iter().map(|m| (m.npc_id, m.model)).collect();
        // Passers-by only with the street traffic on here too, one per AMBIENT_EVERY_MS.
        let traffic_here = world_traffic_on() && b.is_some_and(|b| b.flags & ipc_flags::WORLD_TRAFFIC != 0);
        if !traffic_here {
            g.guest_mirror.npcs.retain(|n| n.flags & npc_flag::AMBIENT == 0);
        }
        let busy = g.mirrors.iter().any(|m| matches!(m.stage, MirrorStage::Loading { .. }));
        let ambient_ready = now - g.ambient_made_ms >= mirror::AMBIENT_EVERY_MS;
        let ped_cap = shield::ped_bubble_cap(rt::ped_pool_fill());
        let ready_vehicles: Vec<u16> = g.traffic_cars.iter().filter_map(|t| t.car.here().map(|_| t.id)).collect();
        let (remove_ids, make_idx) =
            mirror::plan_mirrors(&existing, busy, &g.guest_mirror.npcs, ambient_ready, g.bad_mirror_models.bad(), ped_cap, &ready_vehicles);
        if !remove_ids.is_empty() {
            g.mirrors.retain_mut(|m| {
                if remove_ids.contains(&m.npc_id) {
                    m.remove();
                    false
                } else {
                    true
                }
            });
        }
        if !pause_mirrors
            && let Some(idx) = make_idx
            && let Some(npc) = g.guest_mirror.npcs.get(idx).copied()
            && g.ped_spawn_gate.ready(now, shield::PED_SPAWN_MIN_MS)
            && model_ready_or_budget(npc.model)
        {
            let pool_fill = rt::ped_pool_fill();
            if !shield::pool_allows_spawn(pool_fill) {
                if let Some((used, cap)) = pool_fill
                    && g.ped_pool_log.take(now, shield::POOL_LOG_EVERY_MS)
                {
                    log!(
                        "crash shield: ped pool at {}% ({used}/{cap}); pausing new mirrored people",
                        shield::pool_fill_pct(used, cap)
                    );
                }
            } else {
                if npc.flags & npc_flag::AMBIENT != 0 {
                    g.ambient_made_ms = now;
                }
                match MirroredPed::start(&npc, now) {
                    Ok(m) => g.mirrors.push(m),
                    Err(why) => {
                        if g.bad_mirror_models.strike(npc.model, 1) {
                            log!("combat mirror (guest): skipped model {:#x} ({why})", npc.model);
                        }
                    }
                }
            }
        }

        let local_weapon = g.local.map_or(0, |l| l.weapon);
        let combat = combat_on();
        let mut spawned_this_tick = false;
        let mut drop_ids: Vec<u16> = Vec::new();
        for m in &mut g.mirrors {
            let Some(npc) = g.guest_mirror.npc(m.npc_id).copied() else {
                drop_ids.push(m.npc_id);
                continue;
            };
            match m.stage {
                MirrorStage::Loading { number, since } => {
                    if !pause_mirrors
                        && !spawned_this_tick
                        && m.hold.loaded()
                        && g.ped_spawn_gate.ready(now, shield::PED_SPAWN_MIN_MS)
                        && shield::pool_allows_spawn(rt::ped_pool_fill())
                    {
                        spawned_this_tick = true;
                        g.ped_spawn_gate.mark(now);
                        match rt::make_person(number, npc.position, npc.heading, 0, 0).and_then(|(ped, dress)| Some((ped, dress, rt::script_id(ped)?))) {
                            Some((ped, dress, id)) => {
                                // Release script model ref immediately on completion: the live ped holds it.
                                m.hold.release();
                                call(Native::SetEntityAsMissionEntity, Args::new().entity(id).flag(true).flag(true));
                                rt::set_visible(id, true);
                                let vis = rt::is_visible(id);
                                // A MetaPed with no outfit handle has no body mesh to draw: drop and skip its model
                                // so we never leave invisible ghosts while thinning local pedestrians.
                                if matches!(dress, DressOutcome::NoOutfitHandle) || (matches!(dress, DressOutcome::NoMetaPedData) && vis == Some(false)) {
                                    rt::destroy(ped);
                                    m.hold.release();
                                    if g.bad_mirror_models.strike(m.model, 1) {
                                        log!("combat mirror (guest): skipped model {:#x} (dress {dress:?}, vis {vis:?})", m.model);
                                    }
                                    drop_ids.push(m.npc_id);
                                    continue;
                                }
                                call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(id).flag(true));
                                call(Native::SetPedKeepTask, Args::new().entity(id).flag(true));
                                let trap_hp = ped_max_health(id).max(200);
                                set_health(id, trap_hp);
                                call(Native::ClearEntityLastDamageEntity, Args::new().entity(id));
                                m.trap = HitTrap::new(trap_hp);
                                m.dead_here_since = None;
                                m.was_dead = false;
                                m.stage = MirrorStage::Here { ped, id };
                                if !g.mirror_first_said {
                                    g.mirror_first_said = true;
                                    let dist = me_pos.map_or(0.0, |p| walk::far(p, npc.position));
                                    log!(
                                        "combat mirror (guest): first mirrored person #{} is here (model {:#x}, dress {dress:?}, vis {vis:?}, dist {dist:.1} m)",
                                        m.npc_id,
                                        m.model
                                    );
                                }
                            }
                            None => {
                                m.hold.release();
                                if g.bad_mirror_models.strike(m.model, 1) {
                                    log!("combat mirror (guest): skipped model {:#x} (could not be created)", m.model);
                                }
                                drop_ids.push(m.npc_id);
                            }
                        }
                    } else if now - since > MODEL_WAIT_MS {
                        m.hold.release();
                        if g.bad_mirror_models.strike(m.model, 1) {
                            log!("combat mirror (guest): skipped model {:#x} (model did not load in time)", m.model);
                        }
                        drop_ids.push(m.npc_id);
                    }
                }
                MirrorStage::Failed { until } => {
                    if now >= until {
                        drop_ids.push(m.npc_id);
                    }
                }
                MirrorStage::Here { id, .. } => {
                    if !exists(id) {
                        drop_ids.push(m.npc_id);
                        continue;
                    }
                    let host_dead = npc.flags & npc_flag::DEAD != 0;
                    if host_dead {
                        if !m.was_dead {
                            m.was_dead = true;
                            call(Native::SetPedCanRagdoll, Args::new().entity(id).flag(true));
                            set_health(id, 0);
                        }
                        continue;
                    }
                    let dead_here = asks(Native::IsEntityDead, id) || asks(Native::IsPedDeadOrDying, id);
                    // HAS_ENTITY_BEEN_DAMAGED_BY_ENTITY(entity, damager, true, true): 6 cells in build 1.0.2.1.
                    let by_me = call(Native::HasEntityBeenDamagedByEntity, Args::new().entity(id).entity(me).flag(true).flag(true))
                        .is_some_and(|r| r[0] as u8 != 0);
                    let cur_hp = call(Native::GetEntityHealth, Args::new().entity(id)).map_or(m.trap.baseline, |r| r[0] as i32);
                    if by_me {
                        call(Native::ClearEntityLastDamageEntity, Args::new().entity(id));
                        if let Some(dmg) = m.trap.observe(cur_hp, true, dead_here) {
                            g.hit_queue.add(m.npc_id, dmg, local_weapon);
                            if !g.guest_hit_said {
                                g.guest_hit_said = true;
                                log!("combat mirror (guest): forwarded local hit on npc #{} (-{} hp)", m.npc_id, dmg);
                            }
                        }
                        if !dead_here {
                            set_health(id, m.trap.baseline);
                        }
                    } else if !dead_here && cur_hp < m.trap.baseline {
                        set_health(id, m.trap.baseline);
                    }
                    if dead_here {
                        let since = *m.dead_here_since.get_or_insert(now);
                        if now - since >= mirror::DEAD_HERE_MS {
                            drop_ids.push(m.npc_id);
                        }
                        continue;
                    }
                    m.dead_here_since = None;
                    if combat {
                        m.arm(id, npc.weapon, now);
                    }
                    // Linked vehicle occupant: seat directly inside the mirrored vehicle instead of walking on the road.
                    if npc.vehicle_net_id != 0 {
                        let target_veh = u16::try_from(npc.vehicle_net_id).ok().and_then(|nid| {
                            g.traffic_cars.iter().find(|t| t.id == nid).and_then(|t| t.car.here().map(|v| (nid, v)))
                        });
                        if let Some((nid, vid)) = target_veh {
                            let already = m.seated_veh == Some((nid, vid, npc.seat_index)) && in_seat(vid, npc.seat_index) == Some(id);
                            if !already && now - m.told_ms >= shield::PED_RETASK_MIN_MS {
                                call(Native::SetPedCanBeKnockedOffVehicle, Args::new().entity(id).int(1));
                                call(Native::SetPedIntoVehicle, Args::new().entity(id).entity(vid).int(i32::from(npc.seat_index)));
                                m.seated_veh = Some((nid, vid, npc.seat_index));
                                m.told_ms = now;
                                m.standing = false;
                            }
                        } else {
                            m.seated_veh = None;
                        }
                        continue;
                    }
                    if m.seated_veh.take().is_some() {
                        call(Native::SetPedCanBeKnockedOffVehicle, Args::new().entity(id).int(0));
                        unseat(id);
                        m.standing = false;
                        m.told_ms = now;
                    }
                    let Some(here) = coords(id) else { continue };
                    let aim_target = if npc.flags & npc_flag::HOSTILE != 0 {
                        me_pos
                            .filter(|p| walk::far(here, *p) <= 60.0)
                            .map(|p| [p[0], p[1], p[2] + 1.0])
                            .unwrap_or_else(|| combat::hip_fire_target(npc.position, npc.heading))
                    } else {
                        combat::hip_fire_target(npc.position, npc.heading)
                    };
                    let aiming_gun = combat && (npc.flags & (npc_flag::AIMING | npc_flag::SHOOTING) != 0) && is_gun(m.held);
                    match mirror::mirror_move(here, &npc) {
                        MirrorMove::Warp => {
                            place(id, npc.position, npc.heading);
                            m.standing = false;
                            m.told_ms = now;
                        }
                        MirrorMove::Go { fast } => {
                            if now - m.told_ms >= 350.0 {
                                if aiming_gun {
                                    let order = AimOrder { go_to: npc.position, aim_at: aim_target, blend: if fast { 2.0 } else { 1.0 }, still: false };
                                    call(Native::TaskGoToCoordWhileAimingAtCoord, combat::aim_args(id, &order));
                                } else {
                                    let w = Walk { to: npc.position, pace: if fast { 2.0 } else { 1.0 }, heading: npc.heading };
                                    let mut args = Args::new().entity(id);
                                    for cell in walk::walk_cells(&w) {
                                        args = args.cell(cell);
                                    }
                                    call(Native::TaskGoStraightToCoord, args);
                                }
                                m.told_ms = now;
                                m.standing = false;
                            }
                        }
                        MirrorMove::Stand => {
                            if aiming_gun {
                                if now - m.aim_ms >= 400.0 {
                                    let order = AimOrder { go_to: here, aim_at: aim_target, blend: 0.0, still: true };
                                    call(Native::TaskGoToCoordWhileAimingAtCoord, combat::aim_args(id, &order));
                                    m.aim_ms = now;
                                    m.standing = false;
                                }
                            } else if !m.standing && now - m.told_ms >= shield::PED_RETASK_MIN_MS {
                                call(Native::SetPedDesiredHeading, Args::new().entity(id).float(npc.heading));
                                call(Native::TaskStandStill, Args::new().entity(id).int(-1));
                                m.standing = true;
                                m.told_ms = now;
                            }
                        }
                    }
                    if combat && npc.flags & npc_flag::SHOOTING != 0 && now - m.shot_ms >= mirror::SHOT_EVERY_MS {
                        let w = if is_gun(m.held) {
                            m.held
                        } else if is_gun(npc.weapon) {
                            npc.weapon
                        } else {
                            0
                        };
                        if w != 0 {
                            let muzzle = call(Native::GetCurrentPedWeaponEntityIndex, Args::new().entity(id).int(0))
                                .and_then(entity_of)
                                .and_then(|e| coords(e));
                            let from = muzzle.unwrap_or_else(|| combat::muzzle_fallback(here));
                            call(Native::ShootSingleBulletBetweenCoords, combat::shot_args(from, aim_target, w, id));
                            m.shot_ms = now;
                        }
                    }
                }
            }
        }
        if !drop_ids.is_empty() {
            g.mirrors.retain_mut(|m| {
                if drop_ids.contains(&m.npc_id) {
                    m.remove();
                    false
                } else {
                    true
                }
            });
        }
        // Only thin local pedestrians once mirrored people are actually here and drawn
        // (and never while paused for a story mission, cutscene or character switch).
        let live = g.mirrors.iter().filter(|m| matches!(m.stage, MirrorStage::Here { .. })).count();
        let loading = g.mirrors.iter().filter(|m| matches!(m.stage, MirrorStage::Loading { .. })).count();
        let skipped = g.bad_mirror_models.bad().len();
        let density = if pause_mirrors { None } else { mirror::ped_density_for(live) };
        if let Some(d) = density {
            for n in [
                Native::SetPedDensityMultiplierThisFrame,
                Native::SetScenarioPedDensityMultiplierThisFrame,
                Native::SetAmbientPedDensityMultiplierThisFrame,
            ] {
                call(n, Args::new().float(d));
            }
        }
        let wanted = g.guest_mirror.npcs.len();
        let summary = (live, wanted, skipped);
        if (summary != g.mirror_diag_last && now - g.mirror_diag_ms >= 3_000.0) || now - g.mirror_diag_ms >= 30_000.0 {
            g.mirror_diag_last = summary;
            g.mirror_diag_ms = now;
            let dens_str = match density {
                Some(d) => format!("{d:.2}"),
                None => "untouched".into(),
            };
            log!("combat mirror (guest): {live}/{wanted} here ({loading} loading, {skipped} skipped model(s)), ped density {dens_str}");
        }
        for (seq, hit) in g.hit_queue.flush(now) {
            g.hit_ring[hit_slot(seq)] = hit;
            g.hit_seq = seq;
        }
    }
}

/// Releases the guest cutscene hold if active, restoring control unless downed.
unsafe fn release_cutscene_hold(g: &mut Game, me: Entity, why: &str) {
    if g.cutscene_hold.reset() {
        // SAFETY: commands of the title on its script thread.
        unsafe {
            if !g.down.is_down() {
                freeze(me, false);
                call(Native::SetEntityInvincible, Args::new().entity(me).flag(false));
            }
        }
        log!("cutscene hold: released ({why})");
    }
}

// ---- the whole ----

/// A guest's copy of one of the host's street vehicles.
struct TrafficCar {
    id: u16,
    model: u64,
    kind: VehicleKind,
    car: Car,
    gate: CollisionGate,
    grounded: bool,
    handbrake: bool,
    failed_counted: bool,
}

/// Moves `vid` the way the host's traffic vehicle `want` moves, by the rules
/// of its kind (yaw-only on wheels so suspension owns pitch/roll and vertical
/// physics, handbrake engaged while parked).
unsafe fn glide(vid: Entity, kind: VehicleKind, want: &TrafficSnapshot, tune: &Tune, handbrake: &mut bool) {
    // SAFETY (whole body): commands of the title on its script thread.
    unsafe {
        let Some(here) = coords(vid) else { return };
        if vehicle::needs_warp(want.position, here, tune, false) {
            let ground = if kind == VehicleKind::Boat { None } else { ground_z(want.position, 2.0) };
            let to = vehicle::safe_warp_pos(kind, want.position, ground);
            request_collision(to);
            place(vid, to, want.rotation[2]);
            if kind.on_wheels() {
                on_ground_properly(vid);
            } else {
                call(Native::SetEntityRotation, Args::new().entity(vid).vector(want.rotation).int(2).flag(true));
            }
            call(Native::SetEntityVelocity, Args::new().entity(vid).vector(want.velocity));
            return;
        }
        let current = velocity_of(vid).unwrap_or([0.0, 0.0, f32::NAN]);
        let on_ground = if kind.on_wheels() { wheels_down(vid) } else { !asks(Native::IsEntityInAir, vid) };
        if vehicle::use_yaw_only(kind, on_ground) {
            let cur_h = heading(vid).unwrap_or(f32::NAN);
            call(Native::SetEntityHeading, Args::new().entity(vid).float(vehicle::ease_yaw(cur_h, want.rotation[2])));
        } else {
            let rotation = call(Native::GetEntityRotation, Args::new().entity(vid).int(2)).map_or([f32::NAN; 3], vector_of);
            call(Native::SetEntityRotation, Args::new().entity(vid).vector(vehicle::blend_rotation_typed(kind, rotation, want.rotation)).int(2).flag(true));
        }
        let s = vehicle::steer_typed(kind, want.position, want.velocity, here, current, on_ground, None, tune);
        if kind.on_wheels() && s.handbrake != *handbrake {
            *handbrake = s.handbrake;
            call(Native::SetVehicleHandbrake, Args::new().entity(vid).flag(s.handbrake));
        }
        call(Native::SetEntityVelocity, Args::new().entity(vid).vector(s.velocity));
    }
}

/// Host: shares its street traffic (the nearest 8 vehicles, never a player's) at 5 Hz.
unsafe fn step_host_traffic(g: &mut Game, b: Option<&BridgeToGame>, slots: &[RemoteSlot], world_settled: bool, now: f64) {
    let active = world_settled
        && world_traffic_on()
        && b.is_some_and(|b| b.is_host != 0 && b.flags & ipc_flags::WORLD_TRAFFIC != 0)
        && !slots.is_empty();
    if !active {
        if g.host_traffic.clear(now) {
            g.traffic_out_count = 0;
            g.traffic_out_seq = g.host_traffic.seq();
            log!("street traffic (host): no longer shared");
        }
        return;
    }
    if !g.host_traffic.due(now) {
        return;
    }
    let Some(me_pos) = g.local.map(|l| l.position) else { return };
    // The players' own vehicles: never shared as traffic.
    let mut players: Vec<Entity> = g.local_vehicle.into_iter().collect();
    for a in &g.avatars {
        players.extend(a.car.here());
        players.extend(a.seated_in);
    }
    // SAFETY (whole body): pool reads and commands on the script thread.
    unsafe {
        let mut records: Vec<(u16, usize)> = Vec::with_capacity(256);
        rt::each_vehicle_at(|slot, record| records.push((slot, record)));
        let mut seen = Vec::new();
        let max_traffic_reach = traffic::TRAFFIC_RANGE_M + traffic::TRAFFIC_STICKY_EXTRA_M;
        for (slot, record) in records {
            let Some(model) = rt::model_key(record) else { continue };
            let Some(id) = rt::script_id(record) else { continue };
            let Some(at) = coords(id).filter(|c| walk::far(*c, me_pos) <= max_traffic_reach) else { continue };
            let driver = in_seat(id, -1);
            let player_driven = driver.is_some_and(|d| asks(Native::IsPedAPlayer, d) || g.avatars.iter().any(|a| a.here() == Some(d)));
            let Some(rotation) = call(Native::GetEntityRotation, Args::new().entity(id).int(2)).map(vector_of).filter(|r| r.iter().all(|c| c.is_finite())) else { continue };
            seen.push(SeenVehicle {
                key: (slot, model),
                entity: id,
                kind: kind_of(model, 0, now),
                at,
                rotation,
                velocity: velocity_of(id).unwrap_or([0.0; 3]),
                occupied: driver.is_some(),
                siren: false,
                players: players.contains(&id) || player_driven,
            });
        }
        let list = g.host_traffic.select(me_pos, &seen, now);
        g.traffic_out = [TrafficSnapshot::default(); MAX_TRAFFIC];
        for (dst, src) in g.traffic_out.iter_mut().zip(&list) {
            *dst = *src;
        }
        g.traffic_out_count = list.len() as u8;
        g.traffic_out_seq = g.host_traffic.seq();
        if list.is_empty() != (g.traffic_said == 0) {
            g.traffic_said = list.len();
            log!("street traffic (host): sharing {} nearby vehicle(s)", list.len());
        }
    }
}

/// Whether a traffic copy must stay in the world (the local player is in it,
/// getting into it or beside it).
fn preserve_traffic(g: &Game, t: &TrafficCar) -> bool {
    let here = t.car.here();
    // SAFETY: on the script thread (every caller is).
    let at = here.and_then(|v| unsafe { coords(v) });
    vehicle::should_preserve_vehicle(here, g.local_vehicle, g.entering, g.local.map(|l| l.position), at)
}

/// Removes every traffic copy: destroyed, but the ones the local player is
/// in, getting into or beside are let go to the world.
fn clear_traffic(g: &mut Game) {
    let mut cars = std::mem::take(&mut g.traffic_cars);
    for t in &mut cars {
        let preserve = preserve_traffic(g, t);
        t.car.release(&mut Live, preserve);
    }
    g.traffic_planner.reset();
}

/// Guest: near the host, empties its own streets and mirrors the host's traffic.
#[allow(clippy::too_many_arguments)]
unsafe fn step_guest_traffic(g: &mut Game, me: Entity, b: Option<&BridgeToGame>, slots: &[RemoteSlot], world_settled: bool, pause_mirrors: bool, tune: &Tune, now: f64) {
    let enabled = world_settled && world_traffic_on() && b.is_some_and(|b| b.is_host == 0 && b.flags & ipc_flags::WORLD_TRAFFIC != 0);
    let host_pos = slots.iter().find(|s| s.player_id == 0).map(|s| blip_at(&s.state));
    let on = traffic::suppress(g.suppress_on, enabled, host_pos, g.local.map(|l| l.position));
    if on != g.suppress_on {
        g.suppress_on = on;
        log!("street traffic (guest): {}", if on { "near the host: own streets emptied, the host's traffic mirrored" } else { "streets are the game's own again" });
    }
    if !on {
        if !g.traffic_cars.is_empty() {
            clear_traffic(g);
        }
        g.traffic_diag_last = (0, 0, 0);
        return;
    }
    let Some(b) = b else { return };
    // SAFETY (whole body): commands of the title on its script thread.
    unsafe {
        let wanted: Vec<TrafficSnapshot> = b.traffic[..usize::from(b.traffic_count).min(MAX_TRAFFIC)].to_vec();
        // A copy the local player got into is theirs now: let go, never made again while listed.
        if let Some(v) = g.local_vehicle
            && let Some(k) = g.traffic_cars.iter().position(|t| t.car.here() == Some(v))
        {
            let mut t = g.traffic_cars.remove(k);
            t.car.detach(&mut Live);
            g.traffic_planner.release(t.id);
            log!("street traffic (guest): the local player got into mirrored vehicle #{}: it is theirs now", t.id);
        }
        let existing: Vec<(u16, u64)> = g.traffic_cars.iter().map(|t| (t.id, t.model)).collect();
        let busy = g.traffic_cars.iter().any(|t| matches!(t.car, Car::None | Car::Loading { .. } | Car::Asked { .. }));
        let veh_cap = shield::veh_bubble_cap(rt::vehicle_pool_fill());
        let plan = g.traffic_planner.plan(&existing, busy, &wanted, g.bad_traffic_models.bad(), veh_cap, now);
        if !plan.remove.is_empty() {
            let mut cars = std::mem::take(&mut g.traffic_cars);
            cars.retain_mut(|t| {
                if !plan.remove.contains(&t.id) {
                    return true;
                }
                // Never taken away under, into or beside the local player: let go to the world.
                if preserve_traffic(g, t) {
                    g.traffic_planner.release(t.id);
                    log!("street traffic (guest): mirrored vehicle #{} is left to the world (the local player is at it)", t.id);
                    t.car.detach(&mut Live);
                } else {
                    t.car.drop_in(&mut Live);
                }
                false
            });
            g.traffic_cars = cars;
        }
        if !pause_mirrors
            && let Some(w) = plan.spawn.and_then(|i| wanted.get(i))
            && g.veh_spawn_gate.ready(now, shield::VEH_SPAWN_MIN_MS)
            && model_ready_or_budget(w.model)
        {
            let pool_fill = rt::vehicle_pool_fill();
            if !shield::pool_allows_spawn(pool_fill) {
                if let Some((used, cap)) = pool_fill
                    && g.veh_pool_log.take(now, shield::POOL_LOG_EVERY_MS)
                {
                    log!(
                        "crash shield: vehicle pool at {}% ({used}/{cap}); pausing new mirrored street vehicles",
                        shield::pool_fill_pct(used, cap)
                    );
                }
            } else {
                let kind = kind_of(w.model, w.kind, now);
                g.veh_spawn_gate.mark(now);
                g.traffic_cars.push(TrafficCar {
                    id: w.id,
                    model: w.model,
                    kind,
                    car: Car::None,
                    gate: CollisionGate::default(),
                    grounded: false,
                    handbrake: false,
                    failed_counted: false,
                });
            }
        }
        let me_at = g.local.map(|l| l.position);
        let on_foot = g.local.is_some_and(|l| l.flags & flag::IN_VEHICLE == 0);
        let entering = g.entering;
        let mut drop_bad: Vec<u16> = Vec::new();
        for t in &mut g.traffic_cars {
            let Some(w) = wanted.iter().find(|w| w.id == t.id) else { continue };
            if matches!(t.car, Car::None) && (pause_mirrors || !model_ready_or_budget(t.model)) {
                continue;
            }
            let Some(vid) = t.car.step(&mut Live, t.model, w.position, w.rotation[2], now) else {
                if matches!(t.car, Car::Failed { .. }) && !t.failed_counted {
                    t.failed_counted = true;
                    if g.bad_traffic_models.strike(t.model, traffic::BAD_AFTER_FAILURES) {
                        log!("street traffic (guest): skipped vehicle model {:#x} after {} failed spawns", t.model, traffic::BAD_AFTER_FAILURES);
                        drop_bad.push(t.id);
                    }
                } else if !matches!(t.car, Car::Failed { .. }) {
                    t.failed_counted = false;
                }
                continue;
            };
            t.failed_counted = false;
            // The local player beside it or getting into it: no collision, and it holds still.
            let apart = me_at.zip(coords(vid)).map(|(a, c)| walk::far(a, c));
            let board = vehicle::boarding(t.kind, on_foot, apart, entering == Some(vid));
            let local_near = board == Boarding::Entering || g.local_vehicle == Some(vid);
            let cstep = t.gate.step(vid, collision_loaded(vid), !local_near, now);
            if cstep.set_load_flag {
                set_load_collision(vid, true);
            }
            if cstep.request_collision {
                request_collision(w.position);
            }
            if let Some(f) = cstep.set_frozen {
                freeze(vid, f);
            }
            if cstep.ground_now && !t.grounded {
                t.grounded = true;
                if vehicle::may_ground(t.kind, t.car.adopted(), vid, g.local_vehicle, entering) {
                    on_ground_properly(vid);
                }
            }
            match board {
                Boarding::Entering => {
                    no_collision(me, vid);
                    call(Native::SetEntityVelocity, Args::new().entity(vid).vector([0.0; 3]));
                    continue;
                }
                Boarding::Near => no_collision(me, vid),
                Boarding::Apart => {}
            }
            if cstep.mode != CollisionMode::Drive {
                let next_pos = coords(vid).map_or(w.position, |h| vehicle::glide_pos(h, w.position));
                let next_yaw = vehicle::ease_yaw(heading(vid).unwrap_or(f32::NAN), w.rotation[2]);
                place(vid, next_pos, next_yaw);
                continue;
            }
            glide(vid, t.kind, w, tune, &mut t.handbrake);
        }
        if !drop_bad.is_empty() {
            g.traffic_cars.retain_mut(|t| {
                if drop_bad.contains(&t.id) {
                    t.car.drop_in(&mut Live);
                    false
                } else {
                    true
                }
            });
        }
        // Only thin local vehicles (never pedestrians: that belongs to step_guest_mirror)
        // once mirrored street vehicles are actually present (and never while paused).
        let live = g.traffic_cars.iter().filter(|t| t.car.here().is_some()).count();
        let loading = g.traffic_cars.iter().filter(|t| matches!(t.car, Car::None | Car::Loading { .. } | Car::Asked { .. })).count();
        let skipped = g.bad_traffic_models.bad().len();
        let density = if pause_mirrors { None } else { traffic::vehicle_density_for(live) };
        if let Some(d) = density {
            for n in [
                Native::SetVehicleDensityMultiplierThisFrame,
                Native::SetRandomVehicleDensityMultiplierThisFrame,
                Native::SetParkedVehicleDensityMultiplierThisFrame,
            ] {
                call(n, Args::new().float(d));
            }
        }
        let summary = (live, wanted.len(), skipped);
        if (summary != g.traffic_diag_last && now - g.traffic_diag_ms >= 3_000.0) || now - g.traffic_diag_ms >= 30_000.0 {
            g.traffic_diag_last = summary;
            g.traffic_diag_ms = now;
            let dens_str = match density {
                Some(d) => format!("{d:.2}"),
                None => "untouched".into(),
            };
            log!("street traffic (guest): {live}/{} here ({loading} loading, {skipped} skipped model(s)), vehicle density {dens_str}", wanted.len());
        }
    }
}

/// Sets what the sky plan says (a guest following the host, or giving it back).
unsafe fn apply_sky(p: SkyPlan) {
    // SAFETY (whole body): commands of the title on its script thread; one cell each.
    unsafe {
        if let Some(w) = p.wind_speed {
            call(Native::SetWindSpeed, Args::new().float(w));
        }
        if let Some(d) = p.wind_dir {
            call(Native::SetWindDirection, Args::new().float(d));
        }
        if let Some(r) = p.rain {
            call(Native::SetRain, Args::new().float(r));
        }
    }
}

struct Game {
    avatars: Vec<Avatar>,
    sampled_ms: f64,
    slow_ms: f64,
    dedup_ms: f64,
    was: Option<(f64, Vec3)>,
    car_was: Option<(f64, Vec3)>,
    local: Option<PlayerSnapshot>,
    /// The vehicle the local player sits in, in any seat (protected from
    /// removal and never duplicated), and that seat (-1 the driver's); the one
    /// they are getting into, as of this tick.
    local_vehicle: Option<Entity>,
    entering: Option<Entity>,
    local_seat: i8,
    local_last_vehicle: u64,
    /// The network id of the local vehicle: (that vehicle, since when it was
    /// sat in, the id believed for it).
    local_net: (Option<Entity>, f64, u16),
    /// Network ids and the vehicles here they were found to be.
    book: VehicleBook,
    /// When the last character switch (or switch back) ended.
    last_switch_ms: Option<f64>,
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
    /// The local player's own map waypoint (read only), when last read and logged.
    local_waypoint: Option<Vec3>,
    waypoint_ms: f64,
    waypoint_said: Option<Vec3>,
    /// Latest equipped layered MetaPed clothing items read from the local player.
    local_appearance: AppearanceSnapshot,
    /// Last local appearance hash logged.
    last_appearance_hash: u32,
    /// The local player's shots, counted every tick.
    shots: ShotCounter,
    /// The local player's health and most health, as last read.
    local_health: i32,
    local_max_health: i32,
    /// Down instead of dead, and reviving downed partners: the local revive
    /// state, the revive this player gives, who revives them, and the shot
    /// counter as the reviver last saw it.
    down: DownState,
    reviver: Reviver,
    revived_by: RevivedBy,
    reviving: Option<(u8, u8)>,
    revive_shots: u8,
    /// Explosions this player causes (found, numbered, put in the ring for the
    /// bridge), and those of the other games as last shown.
    explosion_watch: ExplosionWatch,
    explosion_seq: u32,
    explosion_ring: [ExplosionSnapshot; MAX_EXPLOSIONS],
    explosions_seen: Option<u32>,
    explosion_shots: u8,
    explosion_said: bool,
    /// Revives the local player gave (the counter for the bridge) and to whom.
    revive_seq: u32,
    revive_target: u8,
    /// The bridge's count of revives received, as last seen (`None`: no bridge).
    revive_seen: Option<u32>,
    /// The remote players' name tags as this screen shows them.
    nametags: [NameTagSnapshot; MAX_REMOTES],
    /// The local weapon last logged.
    weapon_said: u32,
    /// Story mission and cutscene detection (debounced) + guest cutscene hold.
    story: StoryWatch,
    cutscene_hold: CutsceneHold,
    /// Combat mirror (host selection + guest mirrored peds + hit ring).
    host_mirror: HostMirror,
    mirror_out: [MirrorNpcSnapshot; MAX_MIRROR_NPCS],
    mirror_out_count: u8,
    mirror_out_seq: u32,
    mirror_host_said: usize,
    host_hits_seen: Option<u32>,
    host_hit_said: bool,
    guest_mirror: GuestMirror,
    mirrors: Vec<MirroredPed>,
    bad_mirror_models: ModelStrikes,
    mirror_first_said: bool,
    mirror_diag_ms: f64,
    mirror_diag_last: (usize, usize, usize),
    hit_queue: HitQueue,
    hit_ring: [NpcHitSnapshot; MAX_NPC_HITS],
    hit_seq: u32,
    guest_hit_said: bool,
    /// The local wanted level as last read, and when; the party's level applied
    /// here; whether this game makes police of its own.
    wanted_level: u8,
    wanted_ms: f64,
    wanted_apply: WantedApplier,
    cops: CopsGate,
    /// Host: the street traffic shared (the list for the bridge).
    host_traffic: HostTraffic,
    traffic_out: [TrafficSnapshot; MAX_TRAFFIC],
    traffic_out_count: u8,
    traffic_out_seq: u32,
    traffic_said: usize,
    /// Guest: the host's traffic kept here, what is made next, and whether the
    /// local streets are emptied; when a passer-by was last made.
    traffic_cars: Vec<TrafficCar>,
    traffic_planner: TrafficPlanner,
    bad_traffic_models: ModelStrikes,
    traffic_diag_ms: f64,
    traffic_diag_last: (usize, usize, usize),
    suppress_on: bool,
    ambient_made_ms: f64,
    /// The sky: a guest following the host's; the host's own wind direction as set.
    sky: SkyFollow,
    wind_dir_set: Option<f32>,
    /// Shared mission cash (host payout watch + guest grant queue + balance read).
    payout: PayoutWatch,
    grant_queue: GrantQueue,
    local_cash: i64,
    /// Hard crash shields: global spawn pacing, pool ceiling log throttles, transition pause state.
    ped_spawn_gate: RateGate,
    veh_spawn_gate: RateGate,
    ped_pool_log: RateGate,
    veh_pool_log: RateGate,
    mirrors_pause_said: bool,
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
            entering: None,
            local_seat: -1,
            local_last_vehicle: 0,
            local_net: (None, 0.0, 0),
            book: VehicleBook::default(),
            last_switch_ms: None,
            world: None,
            secondary: None,
            bridge_live: Liveness::new(),
            last_bridge: None,
            session_on: false,
            weather_held: false,
            tune,
            said_spawn: None,
            map: Some(OnMap { tried_ms: f64::MIN, moved_ms: f64::MIN, waypoint_tried_ms: f64::MIN, ..OnMap::default() }),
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
            local_waypoint: None,
            waypoint_ms: f64::MIN,
            waypoint_said: None,
            local_appearance: AppearanceSnapshot::default(),
            last_appearance_hash: 0,
            shots: ShotCounter::default(),
            local_health: 0,
            local_max_health: 0,
            down: DownState::default(),
            reviver: Reviver::default(),
            revived_by: RevivedBy::default(),
            reviving: None,
            revive_shots: 0,
            explosion_watch: ExplosionWatch::default(),
            explosion_seq: 0,
            explosion_ring: [ExplosionSnapshot::default(); MAX_EXPLOSIONS],
            explosions_seen: None,
            explosion_shots: 0,
            explosion_said: false,
            wanted_level: 0,
            wanted_ms: f64::MIN,
            wanted_apply: WantedApplier::default(),
            cops: CopsGate::default(),
            host_traffic: HostTraffic::default(),
            traffic_out: [TrafficSnapshot::default(); MAX_TRAFFIC],
            traffic_out_count: 0,
            traffic_out_seq: 0,
            traffic_said: 0,
            traffic_cars: Vec::new(),
            traffic_planner: TrafficPlanner::default(),
            bad_traffic_models: ModelStrikes::default(),
            traffic_diag_ms: f64::MIN,
            traffic_diag_last: (0, 0, 0),
            suppress_on: false,
            ambient_made_ms: f64::MIN,
            sky: SkyFollow::default(),
            wind_dir_set: None,
            revive_seq: 0,
            revive_target: 0,
            revive_seen: None,
            nametags: [NameTagSnapshot::default(); MAX_REMOTES],
            weapon_said: 0,
            story: StoryWatch::default(),
            cutscene_hold: CutsceneHold::default(),
            host_mirror: HostMirror::default(),
            mirror_out: [MirrorNpcSnapshot::default(); MAX_MIRROR_NPCS],
            mirror_out_count: 0,
            mirror_out_seq: 0,
            mirror_host_said: 0,
            host_hits_seen: None,
            host_hit_said: false,
            guest_mirror: GuestMirror::default(),
            mirrors: Vec::new(),
            bad_mirror_models: ModelStrikes::default(),
            mirror_first_said: false,
            mirror_diag_ms: f64::MIN,
            mirror_diag_last: (0, 0, 0),
            hit_queue: HitQueue::default(),
            hit_ring: [NpcHitSnapshot::default(); MAX_NPC_HITS],
            hit_seq: 0,
            guest_hit_said: false,
            payout: PayoutWatch::default(),
            grant_queue: GrantQueue::default(),
            local_cash: -1,
            ped_spawn_gate: RateGate::default(),
            veh_spawn_gate: RateGate::default(),
            ped_pool_log: RateGate::default(),
            veh_pool_log: RateGate::default(),
            mirrors_pause_said: false,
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
        let health = call(Native::GetEntityHealth, Args::new().entity(me)).map_or(0, |r| r[0] as i32);
        let max_health = call(Native::GetPedMaxHealth, Args::new().entity(me))
            .map(|r| r[0] as i32)
            .filter(|m| *m > 0)
            .or_else(|| call(Native::GetEntityMaxHealth, Args::new().entity(me)).map(|r| r[0] as i32))
            .unwrap_or(0);
        g.local_health = health;
        g.local_max_health = max_health;
        let mut s = PlayerSnapshot {
            time_ms: (now as u32).max(1),
            position,
            velocity: velocity_of(me).unwrap_or(gone),
            heading: heading(me)?,
            health: health.clamp(0, 65535) as u16,
            health_pct: down::health_pct(health, max_health),
            shots: g.shots.shots(),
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
        // Stance: IS_PED_DUCKING / _CLIMBING / _VAULTING / _DIVING (entity) in build 1.0.2.1.
        for (n, bit) in [
            (Native::IsPedDucking, pose::DUCKING),
            (Native::IsPedClimbing, pose::CLIMBING),
            (Native::IsPedVaulting, pose::VAULTING),
            (Native::IsPedDiving, pose::DIVING),
        ] {
            if asks(n, me) {
                s.pose_flags |= bit;
            }
        }
        if g.down.is_down() {
            s.pose_flags |= pose::DOWNED;
        }
        aim_now(g, me, &mut s);
        // The wanted level: GET_PLAYER_WANTED_LEVEL (ped, two cells), every 250 ms.
        if now - g.wanted_ms >= wanted::READ_EVERY_MS {
            g.wanted_ms = now;
            if let Some(level) = call(Native::GetPlayerWantedLevel, Args::new().entity(me)).map(|r| (r[0] as i32).clamp(0, i32::from(wanted::MAX_WANTED)) as u8) {
                if level != g.wanted_level {
                    log!("local wanted level {} -> {level}", g.wanted_level);
                }
                g.wanted_level = level;
            }
        }
        s.wanted_level = g.wanted_level;
        // Hand to hand: IS_PED_IN_MELEE_COMBAT (ped) or IS_PED_PERFORMING_MELEE_ACTION
        // (ped, any action 0, flags 0: four cells), with fists or a melee weapon.
        let class = class_of(s.weapon);
        if class.hand_to_hand() {
            let fighting = asks(Native::IsPedInMeleeCombat, me);
            let acting = !fighting && call(Native::IsPedPerformingMeleeAction, Args::new().entity(me).int(0).cell(0)).is_some_and(|r| r[0] as u8 != 0);
            if combat::melee_pose(class, fighting, acting) {
                s.pose_flags |= pose::MELEE;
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
                if g.local_net.0 != Some(v) {
                    g.local_net = (Some(v), now, g.book.net_id_of(v));
                }
                let kind = kind_of(vmodel, 0, now).as_u8();
                s.vehicle = VehicleSnapshot { model: vmodel, position: at, rotation, velocity: velocity_of(v).unwrap_or(gone), seat, kind, net_id: g.local_net.2 };
                if vmodel != 0 && g.local_last_vehicle != vmodel {
                    g.local_last_vehicle = vmodel;
                    log!("local player in vehicle model {vmodel:#x} (used for bots that send no vehicle model)");
                }
                g.local_vehicle = Some(v);
                g.local_seat = seat;
            }
            None => {
                g.car_was = None;
                g.local_net = (None, now, 0);
            }
        }
        Some(s)
    }
}

/// The local player's weapon, and while they aim a gun, where.
unsafe fn aim_now(g: &mut Game, me: Entity, s: &mut PlayerSnapshot) {
    // SAFETY (whole body): commands of the title on its script thread, each
    // with the cells its handler reads in build 1.0.2.1; the target commands
    // write one 16-byte entity id where they are told.
    unsafe {
        s.weapon = held_weapon(me);
        if s.weapon != g.weapon_said {
            g.weapon_said = s.weapon;
            log!("local weapon in hand: {:#x}", s.weapon);
        }
        if !is_gun(s.weapon) {
            return;
        }
        let player = call(Native::GetPlayerIndex, Args::new()).map_or(0, |r| r[0] as i32);
        let locked = asks_player(Native::IsPlayerTargettingAnything, player);
        if !locked && !asks_player(Native::IsPlayerFreeAiming, player) {
            return;
        }
        let mut target: Entity = [0, 0];
        let how = if locked { Native::GetPlayerTargetEntity } else { Native::GetEntityPlayerIsFreeAimingAt };
        let on = call(how, Args::new().int(player).cell(&raw mut target as u64)).is_some_and(|r| r[0] as u8 != 0);
        let target_at = if on && target != [0, 0] && exists(target) { coords(target) } else { None };
        let cam = call(Native::GetGameplayCamCoord, Args::new())
            .map(vector_of)
            .zip(call(Native::GetGameplayCamRot, Args::new().int(2)).map(vector_of));
        if let Some(at) = combat::local_aim_point(target_at, s.position, cam).filter(|a| a.iter().all(|c| c.abs() <= 20_000.0)) {
            s.pose_flags |= pose::AIMING;
            s.aim_at = at;
        }
    }
}

unsafe fn asks_player(n: Native, player: i32) -> bool {
    // SAFETY: as the caller's; the command takes the player index alone.
    unsafe { call(n, Args::new().int(player)) }.is_some_and(|r| r[0] as u8 != 0)
}

/// Not down any more: vulnerable and free to move again.
unsafe fn release_down(me: Entity) {
    // SAFETY: commands of the title on its script thread.
    unsafe {
        call(Native::SetEntityInvincible, Args::new().entity(me).flag(false));
        freeze(me, false);
    }
}

/// Does what the down state asks this tick.
unsafe fn apply_down(me: Entity, step: DownStep, max_health: i32) {
    if let Some(why) = step.why {
        log!("down: {why}");
    }
    // SAFETY (whole body): commands of the title on its script thread, each
    // with the cells its handler reads in build 1.0.2.1.
    unsafe {
        if step.resurrect {
            call(Native::ResurrectPed, Args::new().entity(me));
            call(Native::ReviveInjuredPed, Args::new().entity(me));
            call(Native::AnimpostfxStopAll, Args::new());
        }
        if step.go_down {
            set_health(me, (max_health * down::DOWN_HEALTH_PCT / 100).max(1));
            call(Native::SetEntityInvincible, Args::new().entity(me).flag(true));
            freeze(me, true);
            call(Native::TaskDuck, Args::new().entity(me).int(down::DOWN_DUCK_MS));
        }
        if step.duck {
            call(Native::TaskDuck, Args::new().entity(me).int(down::DOWN_DUCK_MS));
        }
        if step.get_up {
            release_down(me);
            set_health(me, (max_health * down::REVIVED_HEALTH_PCT / 100).max(1));
            call(Native::ClearPedTasksImmediately, Args::new().entity(me).flag(false).flag(false));
        }
        if step.let_die {
            release_down(me);
            set_health(me, 0);
        }
    }
}

/// A stand-in's name tag as this screen shows it.
unsafe fn nametag(id: Entity, player: u8, state: &PlayerSnapshot, me: Vec3) -> NameTagSnapshot {
    let mut t = NameTagSnapshot {
        player_id: player,
        downed: u8::from(state.pose_flags & pose::DOWNED != 0),
        health_pct: state.health_pct.min(100),
        ..NameTagSnapshot::default()
    };
    // SAFETY (whole body): commands of the title on its script thread;
    // GET_SCREEN_COORD_FROM_WORLD_COORD writes one float to each place it is told.
    unsafe {
        let Some(at) = coords(id) else { return t };
        t.distance_m = walk::far(at, me);
        if !asks(Native::IsEntityOnScreen, id) {
            return t;
        }
        let (mut x, mut y) = (0f32, 0f32);
        let head = [at[0], at[1], at[2] + NAMETAG_HEAD_M];
        let ok = call(Native::GetScreenCoordFromWorldCoord, Args::new().vector(head).cell(&raw mut x as u64).cell(&raw mut y as u64))
            .is_some_and(|r| r[0] & 1 != 0);
        if ok && (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) {
            t.visible = 1;
            t.screen_x = x;
            t.screen_y = y;
        }
    }
    t
}

unsafe fn world_now() -> Option<WorldSnapshot> {
    // SAFETY (whole body): commands of the title; the weather command writes
    // into the three places it is given.
    unsafe {
        let clock = |n| call(n, Args::new()).map(|r| r[0] as i32);
        let (h, m, s) = (clock(Native::GetClockHours)?, clock(Native::GetClockMinutes)?, clock(Native::GetClockSeconds)?);
        let (mut weather, mut next, mut mix) = (0u32, 0u32, 0f32);
        call(Native::GetCurrWeatherState, Args::new().cell(&raw mut weather as u64).cell(&raw mut next as u64).cell(&raw mut mix as u64))?;
        // The sky: GET_WIND_SPEED, GET_RAIN_LEVEL, GET_SNOW_LEVEL (no cells). No command
        // reads the wind's direction: it is derived from the clock and weather.
        let level = |n| call(n, Args::new()).map(float_of).filter(|v| v.is_finite());
        ((0..24).contains(&h) && (0..60).contains(&m) && (0..60).contains(&s) && mix.is_finite()).then(|| WorldSnapshot {
            hour: h as u8,
            minute: m as u8,
            second: s as u8,
            valid: 1,
            weather,
            weather_next: next,
            weather_mix: mix.clamp(0.0, 1.0),
            wind_speed: level(Native::GetWindSpeed).map_or(0.0, |w| w.clamp(0.0, 50.0)),
            wind_dir: sky::wind_dir(h as u8, m as u8, weather),
            rain_level: level(Native::GetRainLevel).map_or(-1.0, |r| r.clamp(0.0, 1.0)),
            snow_level: level(Native::GetSnowLevel).unwrap_or(0.0),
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
        if sky::clock_off(seconds(&here), seconds(host)) {
            call(Native::SetClockTime, Args::new().int(i32::from(host.hour)).int(i32::from(host.minute)).int(i32::from(host.second)).flag(false));
        }
        // Wind and rain: what the clouds are drawn from, with the clock and the weather.
        let plan = g.sky.plan(
            Sky { wind_speed: here.wind_speed, wind_dir: f32::NAN, rain: here.rain_level },
            Sky { wind_speed: host.wind_speed, wind_dir: host.wind_dir, rain: host.rain_level },
        );
        apply_sky(plan);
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
    // The rain back to the weather, the wind to what it was.
    // SAFETY: commands of the title on its script thread.
    unsafe { apply_sky(g.sky.release()) };
    log!("clock, weather, wind and rain are the game's own again");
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
        // IS_PED_SHOOTING is true only around the frame a shot leaves: looked at every tick.
        g.shots.observe(asks(Native::IsPedShooting, me));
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
            log!("the bridge is gone: stand-ins, vehicles, mirrors, parking, freezing, role switch and weather given back");
            if matches!(g.beside, Beside::Held { .. }) {
                freeze(me, false);
            }
            g.beside.reset();
            release_cutscene_hold(g, me, "bridge disconnected");
            clear_mirrors(&mut g.mirrors);
            g.guest_mirror.reset();
            g.hit_queue.drop_pending();
            g.host_hits_seen = None;
            g.grant_queue.forget_bridge();
            let dropped_cash = g.grant_queue.drop_owed();
            if dropped_cash > 0 {
                log!("shared cash: bridge disconnected; dropped {dropped_cash} unsubmitted");
            }
            let me_pos = g.local.map(|l| l.position);
            log_switch(g.role_switch.restore(&mut Live, me_pos, "bridge disconnected"));
            if let Some(new_me) = call(Native::PlayerPedId, Args::new()).and_then(entity_of) {
                me = new_me;
            }
            log_dedup(g.dedup.release(&mut Live, me_pos));
            if g.down.is_down() {
                release_down(me);
                log!("down: the bridge is gone: up again");
            }
            g.down = DownState::default();
            g.reviver = Reviver::default();
            g.revived_by = RevivedBy::default();
            g.reviving = None;
            g.explosions_seen = None;
            // The police, the streets and the street traffic are the game's own again.
            if let Some(on) = g.cops.release() {
                call(Native::SetCreateRandomCops, Args::new().flag(on));
                log!("the local game makes its own police again");
            }
            g.wanted_apply.reset();
            clear_traffic(g);
            g.suppress_on = false;
            g.wind_dir_set = None;
            g.mirrors_pause_said = false;
        }
        g.session_on = b.is_some();
        // Down: the controls are disabled every tick (the command lasts one frame);
        // reviving a partner: no shot and no sprint while kneeling.
        if g.down.is_down() {
            for action in down::DOWN_CONTROLS {
                call(Native::DisableControlAction, Args::new().int(0).cell(u64::from(action)).flag(true));
            }
        } else if g.reviving.is_some() {
            for action in down::REVIVER_CONTROLS {
                call(Native::DisableControlAction, Args::new().int(0).cell(u64::from(action)).flag(true));
            }
        }

        // Slow: clock, weather, the other protagonist, character changes.
        let slow = now - g.slow_ms >= SLOW_EVERY_MS;
        if slow {
            g.slow_ms = now;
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

        // The local player's own map waypoint (read only), twice a second.
        if now - g.waypoint_ms >= WAYPOINT_EVERY_MS {
            g.waypoint_ms = now;
            g.local_waypoint = rt::waypoint();
            let said = match (g.waypoint_said, g.local_waypoint) {
                (None, None) => true,
                (Some(a), Some(b)) => walk::far([a[0], a[1], 0.0], [b[0], b[1], 0.0]) <= WAYPOINT_LOG_MOVE_M,
                _ => false,
            };
            if !said {
                match (g.waypoint_said, g.local_waypoint) {
                    (None, Some(at)) => log!("local map waypoint set at {at:.1?} (shared with the other players)"),
                    (Some(_), Some(at)) => log!("local map waypoint moved to {at:.1?}"),
                    _ => log!("local map waypoint cleared"),
                }
                g.waypoint_said = g.local_waypoint;
            }
        }

        // The local player.
        if now - g.sampled_ms >= SAMPLE_EVERY_MS {
            g.sampled_ms = now;
            g.local = sample(g, me, now);
            // The clock every sample: the host's goes out fresh, a guest compares a fresh one.
            g.world = world_now();
            let signals = Signals {
                mission_flag: asks0(Native::GetMissionFlag),
                gameplay_cam: asks0(Native::IsGameplayCamRendering),
                cinematic_cam: asks0(Native::IsCinematicCamRendering),
                faded_out: asks0(Native::IsScreenFadedOut),
                fading_out: asks0(Native::IsScreenFadingOut),
                loading: asks0(Native::GetIsLoadingScreenActive),
                in_vehicle: g.local.is_some_and(|l| l.flags & flag::IN_VEHICLE != 0),
            };
            let (story, story_changed) = g.story.step(signals, now);
            if story_changed {
                log!("story state: mission={} cutscene={}", story.in_mission, story.in_cutscene);
            }
            if let Some(l) = g.local.as_mut() {
                l.role = local_role;
                l.pose_flags |= story.pose_bits();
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
                release_cutscene_hold(g, me, "left playable world");
                clear_mirrors(&mut g.mirrors);
                g.story.reset();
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
            let story = g.story.story();
            // Down instead of dead, and reviving downed partners.
            let revived = match (g.revive_seen, b.map(|b| b.revive_received_seq)) {
                (Some(before), Some(seq)) => before != seq,
                _ => false,
            };
            g.revive_seen = b.map(|b| b.revive_received_seq);
            if revived && !g.down.is_down() {
                log!("down: a partner's revive arrived while not down: nothing to do");
            }
            let down_on = world_settled && b.is_some() && DOWN_OFF.load(Ordering::Relaxed) == 0 && !g.cutscene_hold.holding();
            let me_id = b.map(|b| b.local_player_id).filter(|id| *id != NO_PLAYER_ID);
            let downed_slot = |s: &RemoteSlot| {
                s.state.flags & flag::DEAD == 0
                    && (s.state.pose_flags & pose::DOWNED != 0 || down::RevivePhase::from_u8(s.state.revive_state).is_down())
            };
            g.reviving = None;
            match g.local.filter(|_| down_on) {
                Some(l) => {
                    let dead = l.flags & flag::DEAD != 0 || asks(Native::IsPedDeadOrDying, me);
                    let up = slots.iter().filter(|s| s.state.flags & flag::DEAD == 0 && !downed_slot(s)).count();
                    // Who kneels beside the local player, as their states say.
                    let rescuers: Vec<Rescuer> = slots
                        .iter()
                        .map(|s| Rescuer { player: s.player_id, reviving: s.state.reviving(), progress: s.state.revive_progress, age_ms: f64::from(s.age_ms) })
                        .collect();
                    let being_revived = if g.down.is_down() { g.revived_by.step(me_id, &rescuers, now) } else { None };
                    let step = g.down.step(&DownInput {
                        health: g.local_health,
                        max_health: g.local_max_health,
                        dead,
                        in_vehicle: l.flags & flag::IN_VEHICLE != 0,
                        partners: slots.len(),
                        partners_up: up,
                        revived,
                        being_revived,
                        now,
                    });
                    apply_down(me, step, g.local_max_health);
                    let partners: Vec<Partner> = slots
                        .iter()
                        .map(|s| Partner { player: s.player_id, at: s.state.position, downed: downed_slot(s), reviver: s.state.reviver() })
                        .collect();
                    let shots = g.shots.shots();
                    let fired = shots != g.revive_shots;
                    g.revive_shots = shots;
                    let r = g.reviver.step(&ReviverInput {
                        me_id,
                        able: !g.down.is_down() && !dead && !story.in_cutscene,
                        in_vehicle: l.flags & flag::IN_VEHICLE != 0,
                        fired,
                        me: l.position,
                        partners: &partners,
                        now,
                    });
                    let name_of = |p: u8| slots.iter().find(|s| s.player_id == p).map_or_else(|| format!("player {p}"), |s| get_str(&s.name));
                    if let Some(p) = r.started {
                        log!("reviving {} (player {p}): kneeling beside them for {} s", name_of(p), down::REVIVE_MS / 1000.0);
                    }
                    if let Some((p, why)) = r.interrupted {
                        log!("revive of {} (player {p}) interrupted: {why}", name_of(p));
                    }
                    if r.duck {
                        call(Native::TaskDuck, Args::new().entity(me).int(down::REVIVER_DUCK_MS));
                    }
                    if let Some(target) = r.completed {
                        g.revive_seq = g.revive_seq.wrapping_add(1);
                        g.revive_target = target;
                        log!("revived {} (player {target})", name_of(target));
                    }
                    g.reviving = r.reviving;
                }
                None => {
                    if g.down.is_down() {
                        release_down(me);
                        log!("down: no session, world or down state any more: up again");
                    }
                    g.down = DownState::default();
                }
            }
            if let Some(l) = g.local.as_mut() {
                if g.down.is_down() {
                    l.pose_flags |= pose::DOWNED;
                } else {
                    l.pose_flags &= !pose::DOWNED;
                }
                // The revive, as every game sees it.
                l.revive_state = g.down.phase().as_u8();
                l.set_reviver(g.down.revived_by().map(|r| r.0));
                l.set_reviving(g.reviving.map(|r| r.0));
                l.revive_progress = g.down.revived_by().or(g.reviving).map_or(0, |r| r.1);
            }
            // Explosions: the local player's, found and put in the ring for the bridge
            // (after a throw or a shot); the other games', shown here with zero damage.
            if world_settled && b.is_some() && let Some(l) = g.local {
                let shots = g.shots.shots();
                if shots != g.explosion_shots {
                    g.explosion_shots = shots;
                    g.explosion_watch.arm(class_of(l.weapon), now);
                }
                if g.explosion_watch.watching(now) {
                    let center = if l.pose_flags & pose::AIMING != 0 && walk::far(l.aim_at, l.position) <= combat::EXPLOSION_PROBE_M {
                        l.aim_at
                    } else {
                        l.position
                    };
                    if let Some(at) = combat::locate_explosion(|c, r| explosion_near(-1, c, r), center, combat::EXPLOSION_PROBE_M, combat::LOCATE_LEVELS)
                        && g.explosion_watch.found(at, now)
                    {
                        let exp_type = explosion_type_at(at);
                        g.explosion_seq = g.explosion_seq.wrapping_add(1);
                        g.explosion_ring[explosion_slot(g.explosion_seq)] = ExplosionSnapshot { position: at, exp_type };
                        if !g.explosion_said {
                            g.explosion_said = true;
                            log!("an explosion the local player caused (type {exp_type}) at {at:.1?}: shown to the other players with zero damage");
                        }
                    }
                }
            }
            match b.filter(|_| world_settled) {
                Some(b) => {
                    let fresh = new_explosions(g.explosions_seen, b.explosion_seq);
                    g.explosions_seen = Some(b.explosion_seq);
                    let me_at = g.local.map(|l| l.position);
                    for (_, slot) in fresh.into_iter().rev().take(combat::SHOWN_PER_TICK) {
                        let e = b.explosions[slot];
                        if me_at.is_some_and(|m| walk::far(m, e.position) > combat::SHOWN_WITHIN_M) {
                            continue;
                        }
                        // ADD_EXPLOSION (vector, type, damage scale, audible, invisible, camera shake): 7 cells.
                        call(
                            Native::AddExplosion,
                            Args::new()
                                .vector(e.position)
                                .int(e.exp_type)
                                .float(combat::SHOWN_DAMAGE_SCALE)
                                .flag(true)
                                .flag(false)
                                .float(combat::SHOWN_CAM_SHAKE),
                        );
                        g.explosion_watch.shown(e.position, now);
                        log!("shows player {}'s explosion (type {}) at {:.1?} with zero damage", b.explosion_from[slot], e.exp_type, e.position);
                    }
                }
                None => g.explosions_seen = None,
            }
            // Automatically switch the local ped to the assigned protagonist role
            // (e.g. secondary protagonist when joining as `secondary` from a primary save)
            // via CHANGE_PLAYER_PED, yielding whenever a story mission or cutscene plays.
            let switch_enabled = world_settled && b.is_some() && AUTO_ROLE_SWITCH_OFF.load(Ordering::Relaxed) == 0;
            if let Some(l) = g.local {
                // Never mid-death, behind a black screen, in a cutscene or a switch: after a
                // death the switch back comes SWITCH_RESPAWN_MS after all of it is over.
                let busy = protagonist::switch_busy(&protagonist::SwitchBusy {
                    in_vehicle: l.flags & flag::IN_VEHICLE != 0,
                    dead: l.flags & flag::DEAD != 0 || asks(Native::IsPedDeadOrDying, me),
                    ragdoll: l.flags & flag::RAGDOLL != 0,
                    down: g.down.is_down(),
                    held: matches!(g.beside, Beside::Held { .. }) || g.cutscene_hold.holding(),
                    faded: asks0(Native::IsScreenFadedOut) || asks0(Native::IsScreenFadingOut),
                    in_cutscene: story.in_cutscene,
                    player_switching: asks0(Native::IsPlayerSwitchInProgress),
                    unsettled: !world_settled,
                    moving: l.pose_flags & (pose::CLIMBING | pose::VAULTING) != 0
                        || l.flags & (flag::JUMPING | flag::IN_AIR) != 0
                        || asks(Native::IsPedClimbing, me)
                        || asks(Native::IsPedVaulting, me),
                });
                let target_m = protagonist::known_model_for_role(local_role);
                let fb_outfit = g.fallback_outfit(target_m);
                let ev = match mission::role_switch_gate(switch_enabled, story, g.role_switch.is_active()) {
                    RoleGate::Hold => SwitchEvent::Nothing,
                    RoleGate::Restore => g.role_switch.restore(&mut Live, Some(l.position), "story mission started"),
                    RoleGate::Run { enabled } => {
                        g.role_switch.step(&mut Live, enabled, local_role, l.model, me, l.position, l.heading, busy, fb_outfit, now)
                    }
                };
                log_switch(ev);
                if matches!(ev, SwitchEvent::Switched { .. } | SwitchEvent::Restored { .. }) {
                    g.last_switch_ms = Some(now);
                }
                if matches!(ev, SwitchEvent::Switched { .. } | SwitchEvent::Restored { .. })
                    && let Some(new_me) = call(Native::PlayerPedId, Args::new()).and_then(entity_of)
                {
                    me = new_me;
                    g.slow_ms = f64::MIN;
                    if let Some(mut fresh) = sample(g, me, now) {
                        fresh.role = local_role;
                        fresh.pose_flags |= story.pose_bits();
                        if g.down.is_down() {
                            fresh.pose_flags |= pose::DOWNED;
                        }
                        g.local = Some(fresh);
                    }
                }
            }
            if world_settled && g.local.is_some() {
                SAMPLED_MS.store(now as u64, Ordering::Relaxed);
            }
            // Beside the host (joined games), on the same rhythm: only once the world, the camera and
            // any automatic character switch (which comes first) settled.
            let host = slots.iter().find(|s| s.player_id == 0).map(|s| (blip_at(&s.state), s.state.heading));
            let enabled = b.is_none_or(|b| b.is_host == 0 && b.flags & ipc_flags::BESIDE_HOST != 0);
            let readiness = Readiness {
                world_settled,
                settled_ms: g.world_ready_since.map_or(now, |t| t + WORLD_SETTLE_MS),
                gameplay_cam: asks0(Native::IsGameplayCamRendering),
                player_switching: asks0(Native::IsPlayerSwitchInProgress),
                role_switch_loading: g.role_switch.is_loading(),
                role_switch_wanted: g.role_switch.wants_to_switch(switch_enabled, local_role, g.local.map_or(0, |l| l.model)),
                last_switch_ms: g.last_switch_ms,
            };
            let ready = b.is_some() && beside::ready(&readiness, now);
            let mine = g.local.map(|l| Me {
                at: l.position,
                heading: l.heading,
                busy: l.flags & (flag::IN_VEHICLE | flag::DEAD) != 0 || g.down.is_down() || g.cutscene_hold.holding(),
            });
            if let Some(to) = g.beside.held_at() {
                request_collision(to);
            }
            match g.beside.step(
                now,
                enabled,
                ready,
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
                    ground_z(to, 2.0)
                },
            ) {
                BesideAction::Nothing => {}
                BesideAction::FreezeAndPlace { to, heading, apart_m } => {
                    // Their own heading is kept (never the host's): the camera stays behind them.
                    request_collision(to);
                    freeze(me, true);
                    put(me, to);
                    log!("put beside the host ({apart_m:.0} m away, heading {heading:.2} kept); held until the ground is loaded");
                }
                BesideAction::Relocate { to, tried, .. } => {
                    request_collision(to);
                    put(me, to);
                    log!("beside the host: spot occupied; trying spot {tried}");
                }
                BesideAction::Release { to, ground, .. } => {
                    if ground.is_some() {
                        put(me, beside::release_at(to, ground));
                    }
                    freeze(me, false);
                    log!(
                        "beside the host: let go {}",
                        if ground.is_some() { "just above the ground" } else { "(ground not found in 12 s)" }
                    );
                }
            }
            // Guest cutscene hold: wait safely while the host watches a cutscene, then regroup behind them.
            let host_view = slots.iter().find(|s| s.player_id == 0).map(|s| {
                let hs = Story::of_pose(s.state.pose_flags);
                HostView {
                    at: blip_at(&s.state),
                    heading: s.state.heading,
                    cutscene: hs.in_cutscene,
                    down: s.state.flags & flag::DEAD != 0 || s.state.pose_flags & pose::DOWNED != 0,
                }
            });
            let me_view = g.local.map(|l| MeView {
                at: l.position,
                own_cutscene: story.in_cutscene,
                busy: l.flags & (flag::IN_VEHICLE | flag::DEAD) != 0 || g.down.is_down() || matches!(g.beside, Beside::Held { .. }),
            });
            let hold_enabled = world_settled && b.is_some_and(|b| b.is_host == 0);
            match g.cutscene_hold.step(
                now,
                hold_enabled,
                host_view,
                me_view,
                || call(Native::HasCollisionLoadedAroundEntity, Args::new().entity(me)).is_some_and(|r| r[0] & 1 != 0),
                |to| {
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
                    let (mut height, mut normal) = (0f32, [0f32; 4]);
                    let found = call(
                        Native::GetGroundZAndNormalFor3dCoord,
                        Args::new().vector([to[0], to[1], to[2] + 2.0]).cell(&raw mut height as u64).cell(&raw mut normal as u64),
                    )?;
                    (found[0] & 1 != 0 && height.is_finite()).then_some(height)
                },
            ) {
                HoldAction::Nothing => {}
                HoldAction::Freeze => {
                    freeze(me, true);
                    call(Native::SetEntityInvincible, Args::new().entity(me).flag(true));
                    log!("cutscene hold: host is in a cutscene; holding local player in place");
                }
                HoldAction::Warp { to, heading } => {
                    call(Native::RequestCollisionAtCoord, Args::new().vector(to));
                    place(me, to, heading);
                    log!("cutscene hold: host cutscene ended; moving behind host at {to:.1?} while collision loads");
                }
                HoldAction::Collision { at } => {
                    call(Native::RequestCollisionAtCoord, Args::new().vector(at));
                }
                HoldAction::Release { to, ground } => {
                    if let Some(at) = to {
                        let z = ground.map_or(at[2], |gz| gz + 1.0);
                        let h = heading(me).unwrap_or(0.0);
                        place(me, [at[0], at[1], z], h);
                    }
                    if !g.down.is_down() {
                        freeze(me, false);
                        call(Native::SetEntityInvincible, Args::new().entity(me).flag(false));
                    }
                    log!(
                        "cutscene hold: released{}",
                        if to.is_some() {
                            if ground.is_some() { " on the ground behind host" } else { " behind host (ground not found)" }
                        } else {
                            ""
                        }
                    );
                }
            }
            // Shared mission cash: watch balance every 500 ms (host shares mission deltas; guest grants via transaction).
            if let Some(br) = b.filter(|br| br.is_host == 0) {
                let offered = g.grant_queue.offer(br.party_reward_seq, br.party_reward_amount);
                if offered > 0 {
                    log!("shared cash: queued mission reward +{offered} from host (owed {})", g.grant_queue.owed());
                }
            }
            if g.payout.due(now) {
                let inv = if world_settled && rt::can_cash() { rt::local_inventory() } else { None };
                let bal = if inv.is_some() { rt::read_cash_balance() } else { None };
                g.local_cash = bal.unwrap_or(-1);
                let grant_ready = world_settled
                    && !story.in_cutscene
                    && rt::can_cash()
                    && share_cash_on()
                    && b.is_some_and(|br| br.is_host == 0 && br.flags & ipc_flags::SHARE_CASH != 0);
                match g.grant_queue.step(grant_ready, bal, inv, now) {
                    GrantStep::Nothing => {}
                    GrantStep::Submit(amount) => {
                        if let (Some(before), Some(inv_ptr)) = (bal, inv) {
                            let ok = rt::submit_cash_grant(amount);
                            log!("shared cash: submitted grant +{amount} (ok={ok}, balance before={before})");
                            if let GrantStep::GaveUp { amount: a, owed, why } = g.grant_queue.submitted(amount, ok, before, inv_ptr, now) {
                                log!("shared cash: gave up grant of {a} ({owed} remaining dropped): {why}");
                            }
                        }
                    }
                    GrantStep::Confirmed(amount) => {
                        g.payout.note_granted(amount);
                        log!("shared cash: confirmed +{amount} in balance (total granted {})", g.grant_queue.granted());
                    }
                    GrantStep::GaveUp { amount, owed, why } => {
                        log!("shared cash: gave up grant of {amount} ({owed} remaining dropped): {why}");
                    }
                }
                let sharing = share_cash_on() && b.is_some_and(|br| br.is_host != 0 && br.flags & ipc_flags::SHARE_CASH != 0) && !slots.is_empty();
                let payout_ready = world_settled && !story.in_cutscene;
                if let Some(share) = g.payout.step(bal, payout_ready, story.in_mission, sharing, g.grant_queue.busy(), now) {
                    log!("shared cash: mission payout +{share} shared with {} partner(s)", slots.len());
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
            let local_waypoint = g.local_waypoint.filter(|_| world_settled && local.is_some()).map_or_else(WaypointSnapshot::default, WaypointSnapshot::at);
            let count = g.avatars.iter().filter(|a| a.here().is_some()).count() as u32;
            let vehicles = g.avatars.iter().filter(|a| a.car.here().is_some()).count();
            let blips = g.map.as_ref().map_or(0, |m| m.blips.len());
            let (parked, warning) = (g.dedup.is_parked(), g.role_warning);
            // The stand-ins' name tags on this screen.
            g.nametags = [NameTagSnapshot::default(); MAX_REMOTES];
            if let Some(me_at) = local.filter(|_| world_settled).map(|l| l.position) {
                for (tag, a) in g.nametags.iter_mut().zip(g.avatars.iter().filter(|a| a.here().is_some())) {
                    if let (Some(id), Some(slot)) = (a.here(), slots.iter().find(|s| s.player_id == a.player)) {
                        *tag = nametag(id, a.player, &slot.state, me_at);
                    }
                }
            }
            let (nametags, revive_seq, revive_target) = (g.nametags, g.revive_seq, g.revive_target);
            let (reward_seq, reward_amount) = g.payout.counters();
            let (mirror_seq, mirror_count, mirror_npcs) = (g.mirror_out_seq, g.mirror_out_count, g.mirror_out);
            let (hit_seq, hit_ring) = (g.hit_seq, g.hit_ring);
            let local_cash = g.local_cash;
            let cutscene_hold = u8::from(g.cutscene_hold.holding());
            let (explosion_seq, explosions) = (g.explosion_seq, g.explosion_ring);
            let (traffic_seq, traffic_count, traffic_list) = (g.traffic_out_seq, g.traffic_out_count, g.traffic_out);
            let is_host = b.is_some_and(|b| b.is_host != 0);
            let world_npcs_active = if is_host {
                mirror_count
            } else {
                g.mirrors.iter().filter(|m| matches!(m.stage, MirrorStage::Here { .. })).count().min(255) as u8
            };
            let world_vehs_active = if is_host {
                traffic_count
            } else {
                g.traffic_cars.iter().filter(|t| t.car.here().is_some()).count().min(255) as u8
            };
            let ped_pool_pct = shield::pool_pct_byte(rt::ped_pool_fill());
            let veh_pool_pct = shield::pool_pct_byte(rt::vehicle_pool_fill());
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
                s.local_waypoint = local_waypoint;
                s.nametags = nametags;
                s.revive_target_seq = revive_seq;
                s.revive_target_player = revive_target;
                s.mirror_npcs_seq = mirror_seq;
                s.mirror_npcs_count = mirror_count;
                s.mirror_npcs = mirror_npcs;
                s.npc_hit_seq = hit_seq;
                s.npc_hits = hit_ring;
                s.party_reward_seq = reward_seq;
                s.party_reward_amount = reward_amount;
                s.local_cash = local_cash;
                s.cutscene_hold = cutscene_hold;
                s.explosion_seq = explosion_seq;
                s.explosions = explosions;
                s.traffic_seq = traffic_seq;
                s.traffic_count = traffic_count;
                s.traffic = traffic_list;
                s.world_npcs_active = world_npcs_active;
                s.world_vehs_active = world_vehs_active;
                s.ped_pool_pct = ped_pool_pct;
                s.veh_pool_pct = veh_pool_pct;
            });
        }

        let world_settled = g.world_ready_since.is_some_and(|t| now - t >= WORLD_SETTLE_MS);

        // Clock and weather.
        match b.filter(|b| world_settled && b.is_host == 0 && b.flags & ipc_flags::CLOCK_SYNC != 0 && b.world_target.valid != 0) {
            Some(b) if slow => follow_world(g, &b.world_target),
            Some(_) => {}
            None => let_weather_go(g),
        }
        // The host sets its own derived wind direction too: the clouds drift alike everywhere.
        if slow
            && world_settled
            && b.is_some_and(|b| b.is_host != 0)
            && let Some(w) = g.world
            && g.wind_dir_set.is_none_or(|d| sky::angle_apart(d, w.wind_dir) > sky::DIR_SLACK)
        {
            g.wind_dir_set = Some(w.wind_dir);
            call(Native::SetWindDirection, Args::new().float(w.wind_dir));
        }

        // The party's wanted level, and a guest's police near the host.
        let host_at = slots.iter().find(|s| s.player_id == 0).map(|s| blip_at(&s.state));
        match (b.filter(|_| world_settled), g.local) {
            (Some(b), Some(l)) => {
                let included = wanted::in_party(b.is_host != 0, Some(l.position), host_at);
                match g.wanted_apply.step(included, g.wanted_level, b.party_wanted, now) {
                    Some(WantedAction::Raise(level)) => {
                        // RAISE_PLAYER_WANTED_LEVEL (ped, level): three cells.
                        call(Native::RaisePlayerWantedLevel, Args::new().entity(me).int(i32::from(level)));
                        log!("the party is wanted ({level}): raised to it");
                    }
                    Some(WantedAction::Clear) => {
                        call(Native::ClearPlayerWantedLevel, Args::new().entity(me));
                        log!("the party lost the police: wanted level cleared");
                    }
                    None => {}
                }
                let to_host = host_at.map(|h| walk::far(h, l.position));
                if let Some(on) = g.cops.step(b.is_host == 0, to_host) {
                    call(Native::SetCreateRandomCops, Args::new().flag(on));
                    log!("{}", if on { "away from the host: the local game makes its own police again" } else { "near the host: no police of this game's own (the host's are the party's)" });
                }
            }
            _ => {
                g.wanted_apply.reset();
                if let Some(on) = g.cops.release() {
                    call(Native::SetCreateRandomCops, Args::new().flag(on));
                }
            }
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
        // The vehicle the local player is getting into (IS_PED_GETTING_INTO_A_VEHICLE (ped),
        // GET_VEHICLE_PED_IS_ENTERING (ped, false)), if any: never taken away under them.
        g.entering = if (slots.is_empty() && g.traffic_cars.is_empty())
            || call(Native::IsPedGettingIntoAVehicle, Args::new().entity(me)).is_some_and(|r| r[0] as u8 == 0)
        {
            None
        } else {
            call(Native::GetVehiclePedIsEntering, Args::new().entity(me).flag(false)).and_then(entity_of)
        };
        let (entering, local_pos) = (g.entering, g.local.map(|l| l.position));
        g.avatars.retain_mut(|a| {
            a.local_vehicle = local_vehicle;
            a.entering = entering;
            a.local_pos = local_pos;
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
        // The local vehicle's network id: the bridge's, once the local player sat in it long
        // enough for that to be this vehicle's (else what the book learned for it).
        if let (Some(v), Some(b)) = (g.local_net.0, b)
            && b.local_vehicle_net_id != 0
            && now - g.local_net.1 >= NET_ID_SETTLE_MS
            && g.local_net.2 != b.local_vehicle_net_id
        {
            g.local_net.2 = b.local_vehicle_net_id;
            if let Some(model) = g.local.filter(|l| l.flags & flag::IN_VEHICLE != 0).map(|l| l.vehicle.model) {
                g.book.bind(b.local_vehicle_net_id, model, v);
            }
            log!("local vehicle has network id {}", b.local_vehicle_net_id);
        }
        if slow {
            g.book.retain(|id| exists(id));
        }
        // Seats for passengers: the local player's vehicle (any seat), and the stand-ins' own.
        let local_ride = match (g.local_vehicle, g.local) {
            (Some(v), Some(l)) if l.flags & flag::IN_VEHICLE != 0 => Some(LocalRide {
                id: v,
                model: l.vehicle.model,
                at: l.vehicle.position,
                seat: g.local_seat,
                kind: VehicleKind::from_u8(l.vehicle.kind),
                net_id: g.local_net.2,
            }),
            _ => None,
        };
        let mut seats: Vec<Seatable> = Vec::new();
        if let Some(l) = local_ride {
            seats.push(Seatable { id: l.id, model: l.model, at: l.at, net_id: l.net_id });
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
        taken.extend(g.traffic_cars.iter().filter_map(|t| t.car.here()));
        let entering = g.entering;
        let book = RefCell::new(std::mem::take(&mut g.book));
        let ctx = Ctx {
            local_pos: g.local.map(|l| l.position),
            local_ride,
            protected: &protected,
            taken: &taken,
            seats: &seats,
            local_last_vehicle: g.local_last_vehicle,
            can_vehicles: rt::can_vehicles(),
            combat: combat_on(),
            me,
            local_on_foot: g.local.is_some_and(|l| l.flags & flag::IN_VEHICLE == 0),
            entering,
            book: &book,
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
        g.book = book.into_inner();

        // Combat mirror & street traffic: pause new ambient mirror creation/streaming during
        // story missions, cutscenes, or character switches so story scripts run undisturbed.
        let story_now = g.story.story();
        let player_switching = asks0(Native::IsPlayerSwitchInProgress);
        let pause_mirrors = shield::mirrors_paused(story_now.in_mission, story_now.in_cutscene, player_switching);
        if b.is_some() && world_settled && pause_mirrors != g.mirrors_pause_said {
            g.mirrors_pause_said = pause_mirrors;
            log!(
                "crash shield: ambient mirror streaming {}",
                if pause_mirrors { "paused (mission, cutscene or character switch)" } else { "resumed" }
            );
        }
        // Run street traffic before people mirror so host vehicle-occupant links and guest
        // ready-vehicle checks always see this tick's mirrored vehicles.
        step_host_traffic(g, b.as_ref(), &slots, world_settled, now);
        step_guest_traffic(g, me, b.as_ref(), &slots, world_settled, pause_mirrors, &tune, now);
        step_host_mirror(g, me, b.as_ref(), &slots, world_settled, now);
        step_guest_mirror(g, me, b.as_ref(), &slots, world_settled, pause_mirrors, now);

        // Never two of one protagonist: park the NPC while a stand-in plays them (never during a mission or cutscene).
        if now - g.dedup_ms >= DEDUP_EVERY_MS {
            g.dedup_ms = now;
            let stand_ins: Vec<StandIn> = g.avatars.iter().map(|a| StandIn { role: a.role, model: a.model, here: a.here().is_some() }).collect();
            let on = world_settled && bflags & ipc_flags::DEDUP_SECONDARY != 0 && DEDUP_OFF.load(Ordering::Relaxed) == 0;
            let local_model = g.local.map_or(0, |l| l.model);
            let want = mission::dedup_allowed(
                protagonist::should_dedup(on, local_role, local_model, &stand_ins, g.secondary.map(|s| s.0)),
                g.story.story(),
            );
            let me_pos = g.local.map(|l| l.position);
            log_dedup(g.dedup.step(&mut Live, want, me, me_pos, g.role_switch.parked_orig(), now));
        }
    }
}
