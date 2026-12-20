//! Script-thread game loop (at most 100 Hz, held under `SCRIPT_LOCK`).
//!
//! Phase 1 baseline:
//! - Safe startup settle (`WORLD_SETTLE_MS`), `SCRIPT_LOCK`, `ModelHold` (`<= 2`
//!   concurrent `RequestModel` loads), `PED_POOL` `< 80%` ceiling, `RateGate`.
//! - Forensic breadcrumbs recorded at every phase & native call into [`crate::crash`].
//! - Equal client role switch (`CHANGE_PLAYER_PED` to match server's `assigned_role`,
//!   safe 500 ms post-respawn restore, paused during missions/cutscenes/switches).
//! - Up to 3 remote player stand-ins driven by `coop-client` SPSC events
//!   (`PlayerJoined`/`PlayerLeft`) + jitter-buffered `ClientState`: smooth
//!   walking/jogging/sprinting, crouch, aim facing, death/respawn, stuck recovery.
//!   **NO** ambient NPC mirroring, **NO** street traffic cloning, **NO** forced
//!   `TaskClimb`, **NO** remote vehicle driving in Phase 1 (climbs: see below).
//! - MetaPed outfit sync (`<= 23` layers, diff-only, via reliable `Appearance`).
//! - Friendly map/minimap blips + shared waypoints + `PAUSED` heartbeat.
//! - Server-authoritative clock & weather sync (`WorldTick`).
//! - Live `PED_POOL` & `VEHICLE_POOL` occupancy + `veh_guard_armed` telemetry.
//!
//! Phase 2 ([`super::vehicles`], `VEHICLES` flag): shared vehicles with
//! network ownership; remote players' stand-ins seated in them.
//! Phase 3 ([`super::fight`], `COMBAT` / `REVIVE` / `SHARED_WANTED` flags):
//! clones keep a health buffer and send the local player's hits as impacts;
//! impacts on the local player are applied with the title's damage event;
//! clones hold still while a hit reaction or their player's ragdoll plays;
//! weapons, aiming, gunfire and explosions are shown with zero damage;
//! revive & clean respawn; the party wanted level; the paused server clock.
//!
//! Stand-in fidelity (alpha.11): the exact weapon given directly
//! (`GIVE_WEAPON_TO_PED`, only on the keeper script) and drawn visible; hip-fire
//! aim sent with every shot; tracers that start clear of the shooter and ignore
//! it, or its own gun fired for real when the shot passes well clear of the local
//! player and every stand-in; swings at whatever is in front (a player, a person,
//! a punching bag, the air) for any spectator within 120 m; copied climbs
//! (`pflag::CLIMBING`, `TASK_CLIMB` with a 1.5 s cooldown, a post-climb settle and
//! a curb assist; `LARP_COOP_CLIMB_SYNC=0` turns them off); and ped scenarios
//! (`pflag::SCENARIO`: smoking, drinking, leaning, sitting) played where the
//! remote player is and left through the title's own exit.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

use coop_ipc::{
    AuthoritativeWorld, CONTROL_MUTE_TIMEOUT_MS, EventKind, InputMuteGuard, IpcEvent, Liveness, LocalSnapshot, MAX_OUTFIT_ITEMS, MAX_REMOTES,
    OutfitSnapshot, PartyState, RemotePlayerSlot, VehicleSlot, WaypointSnapshot, feature, get_str, sandbox as ipc_sandbox,
};
use coop_proto::{ReviveKind, mflag, pflag};

use super::fight::{Fight, PartyCtx};
use super::rt::{self, ModelHold, call};
use super::vehicles::{self, Vehicles};
use super::world::{WorldCtx, WorldPop};
use super::{IPC, SAMPLED_MS, clock_ms, set_phase4_telemetry, set_pool_pcts, try_publish};
use crate::anim_cov::{AnimCoverageTracker, AnimSample};
use crate::anim_layer::{
    ClimbDirective, HandsOffMask, LayeredAnimController, LayeredStepInput, LocalAnimProducer, LocalNativeSample,
    NativeGuardDecision, NativeGuardInput, PlaybackActuation, RemoteAnimSource, find_remote_anim_slot,
    remote_ipc_slot_to_snapshot, seed_anim_epoch, snapshot_to_local_ipc_slot,
};
use crate::bot_cam::{BotCam, BotCamTarget, CamWorld, ControlSafety, MUTE_RESUME_MS, SafetyObs};
use crate::combat::{
    self, AimOrder, GunfirePacer, HitWatch, ImpactHold, MeleePick, MeleeSettings, MeleeSwingWatch, WeaponClass, WeaponObs, WeaponStep, WeaponSync,
};
use crate::crash::{self, phase};
use crate::health::{self, PoolSample, RecreateReason, SessionHealth};
use crate::loco::{self, CrouchController, CrouchStep, FootObs, FootOrder, FootWalker, JumpController, SwimWalker, TaskGate};
use crate::map::{BLIP_STYLES, BLIPS_EVERY_MS, Keeper, OnKeeper, STYLES_AGAIN_MS, WaypointBlip, blip_at, plan_waypoint_blips, waypoint_styles};
use crate::mission::{self, RoleGate, Signals, Story, StoryWatch};
use crate::native::{Args, Entity, Native, entity_of, float_of, vector_of};
use crate::outfit::{self, OutfitStep, OutfitSync};
use crate::ped_anim::{self, ClipsetAction, ClipsetSync, OnFootInput, OnFootMode};
use crate::pool::HealthGate;
use crate::protagonist::{
    self, DedupEvent, LocalRoleSwitch, PedWorld, SecondaryDedup, StandIn, SwitchBusy, SwitchEvent, SwitchWorld,
};
use crate::sandbox::{self, SandboxSpawnWorld, SpawnOutcome, TeleportOutcome, VehicleSpawnQueue, WaypointTeleportWorld, WaypointTeleporter};
use crate::scenario::{self, LocalScenario, ScenarioPlayback, ScenarioStep};
use crate::shield::{self, PED_SPAWN_MIN_MS, RateGate};
use crate::sky::{Sky, SkyFollow, SkyPlan};
use crate::task_mirror::{self, TaskMirrorDiff};
use crate::task_tree::TaskTreeLogger;
use crate::tune::TuneFile;
use crate::walk::{self, ModelFrom, StuckWatch, Tune, Vec3};

const SAMPLE_EVERY_MS: f64 = 16.0;
const SLOW_EVERY_MS: f64 = 1_000.0;
const DEDUP_EVERY_MS: f64 = 250.0;
const WAYPOINT_EVERY_MS: f64 = 500.0;
const MODEL_WAIT_MS: f64 = 15_000.0;
const RETRY_MS: f64 = 5_000.0;
const TELEMETRY_EVERY_MS: f64 = 30_000.0;
const WORLD_SETTLE_MS: f64 = 2_000.0;
const CLIENT_FRESH_MS: u64 = 2_500;
const MAX_STAND_INS: usize = 3;
const AIM_DIST_M: f32 = 50.0;
const AIM_SELF_M: f32 = 1.5;

static SPAWN_FORCED: AtomicU8 = AtomicU8::new(0);
static DEDUP_OFF: AtomicU8 = AtomicU8::new(0);

fn health_report_every_ms() -> f64 {
    static INTERVAL: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *INTERVAL.get_or_init(|| {
        let raw = crate::env::var_any(crate::env::HEALTH_EVERY_MS, crate::env::HEALTH_EVERY_MS_ALT);
        health::parse_report_interval_ms(raw.as_deref())
    })
}
static EXACT_REMOTE_MODEL: AtomicU8 = AtomicU8::new(0);
static AUTO_ROLE_SWITCH_OFF: AtomicU8 = AtomicU8::new(0);
static STAND_INS: AtomicU32 = AtomicU32::new(0);
static SHARED_VEHICLES: AtomicU32 = AtomicU32::new(0);
/// How often a clone's weapon is checked (ms) when steady vs while it is given or equipped
/// (a direct grant resolves one or two frames later: polled so it is equipped at once).
const WEAPON_EVERY_MS: f64 = 250.0;
const WEAPON_EQUIP_EVERY_MS: f64 = 50.0;
static CLIMB_SYNC_OFF: AtomicU8 = AtomicU8::new(0);
static TASK_PROBE_OFF: AtomicU8 = AtomicU8::new(0);
static STORY_PROBE_ON: AtomicU8 = AtomicU8::new(0);
static SYNC_S0_ON: AtomicU8 = AtomicU8::new(0);
static SYNC_S1_GUARD_ON: AtomicU8 = AtomicU8::new(0);
static SYNC_S3_OCC_ON: AtomicU8 = AtomicU8::new(0);
static SYNC_ORIENTED_ON: AtomicU8 = AtomicU8::new(0);
static SYNC_KINEMATIC_HOLD_ON: AtomicU8 = AtomicU8::new(0);
static SYNC_TRAJECTORY_ON: AtomicU8 = AtomicU8::new(0);
static SYNC_STALL_SMOOTH_ON: AtomicU8 = AtomicU8::new(0);
static SYNC_PASSENGERS_ON: AtomicU8 = AtomicU8::new(0);
static SYNC_GROUND_ON: AtomicU8 = AtomicU8::new(0);
static SYNC_HYBRID_ON: AtomicU8 = AtomicU8::new(0);
/// RC7 sync plan switches (bits): see [`RC8_TRACE`] and the following constants.
static SYNC_RC8_BITS: AtomicU8 = AtomicU8::new(0);
/// Passive per-frame trace of mirrored vehicles.
pub const RC8_TRACE: u8 = 1;
/// Hybrid kinematic pose: full owner orientation and release only on a surface at the body's level.
pub const RC8_POSE: u8 = 2;
/// Hybrid risk only from local bodies (mirrored bodies on their owners' trajectories never count).
pub const RC8_LOCAL_RISK: u8 = 4;
/// Single native seat transition with a confirmation barrier and bounded retries.
pub const RC8_SEAT_ONCE: u8 = 8;
/// No re-placement of a resting frozen body (micro-corrections at rest).
pub const RC8_REST: u8 = 16;
static SYNC_HOLD_ON: AtomicU8 = AtomicU8::new(0);
/// How often the read-only local task-tree probe samples (ms).
const TASK_PROBE_EVERY_MS: f64 = 50.0;
/// At most this many explosions from other games are shown per tick.
const EXPLOSIONS_PER_TICK: usize = combat::SHOWN_PER_TICK;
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

pub fn set_climb_sync_off(off: bool) {
    CLIMB_SYNC_OFF.store(u8::from(off), Ordering::Relaxed);
}

fn climb_sync_on() -> bool {
    CLIMB_SYNC_OFF.load(Ordering::Relaxed) == 0
}

pub fn set_task_probe_off(off: bool) {
    TASK_PROBE_OFF.store(u8::from(off), Ordering::Relaxed);
}

fn task_probe_on() -> bool {
    TASK_PROBE_OFF.load(Ordering::Relaxed) == 0
}

pub fn set_sync_occupant_hold_on(on: bool) {
    SYNC_HOLD_ON.store(u8::from(on), Ordering::Relaxed);
}

fn sync_occupant_hold_on() -> bool {
    SYNC_HOLD_ON.load(Ordering::Relaxed) != 0
}

pub fn set_sync_stall_smooth_on(on: bool) {
    SYNC_STALL_SMOOTH_ON.store(u8::from(on), Ordering::Relaxed);
}

pub(super) fn sync_stall_smooth_on() -> bool {
    SYNC_STALL_SMOOTH_ON.load(Ordering::Relaxed) != 0
}

pub fn set_sync_passengers_on(on: bool) {
    SYNC_PASSENGERS_ON.store(u8::from(on), Ordering::Relaxed);
}

pub(super) fn sync_passengers_on() -> bool {
    SYNC_PASSENGERS_ON.load(Ordering::Relaxed) != 0
}

pub fn set_sync_ground_on(on: bool) {
    SYNC_GROUND_ON.store(u8::from(on), Ordering::Relaxed);
}

pub(super) fn sync_ground_on() -> bool {
    SYNC_GROUND_ON.load(Ordering::Relaxed) != 0
}

/// Sets or clears one RC7 sync plan switch.
pub fn set_sync_rc8(bit: u8, on: bool) {
    if on {
        SYNC_RC8_BITS.fetch_or(bit, Ordering::Relaxed);
    } else {
        SYNC_RC8_BITS.fetch_and(!bit, Ordering::Relaxed);
    }
}

pub(super) fn sync_rc8(bit: u8) -> bool {
    SYNC_RC8_BITS.load(Ordering::Relaxed) & bit != 0
}

pub fn set_sync_hybrid_on(on: bool) {
    SYNC_HYBRID_ON.store(u8::from(on), Ordering::Relaxed);
}

pub(super) fn sync_hybrid_on() -> bool {
    SYNC_HYBRID_ON.load(Ordering::Relaxed) != 0
}

pub fn set_sync_trajectory_on(on: bool) {
    SYNC_TRAJECTORY_ON.store(u8::from(on), Ordering::Relaxed);
}

pub(super) fn sync_trajectory_on() -> bool {
    SYNC_TRAJECTORY_ON.load(Ordering::Relaxed) != 0
}

pub fn set_sync_kinematic_hold_on(on: bool) {
    SYNC_KINEMATIC_HOLD_ON.store(u8::from(on), Ordering::Relaxed);
}

pub(super) fn sync_kinematic_hold_on() -> bool {
    SYNC_KINEMATIC_HOLD_ON.load(Ordering::Relaxed) != 0
}

pub fn set_sync_oriented_clearance_on(on: bool) {
    SYNC_ORIENTED_ON.store(u8::from(on), Ordering::Relaxed);
}

fn sync_oriented_clearance_on() -> bool {
    SYNC_ORIENTED_ON.load(Ordering::Relaxed) != 0
}

pub fn set_sync_s3_occupant_guard_on(on: bool) {
    SYNC_S3_OCC_ON.store(u8::from(on), Ordering::Relaxed);
}

fn sync_s3_occupant_guard_on() -> bool {
    SYNC_S3_OCC_ON.load(Ordering::Relaxed) != 0
}

pub fn set_sync_s1_guard_on(on: bool) {
    SYNC_S1_GUARD_ON.store(u8::from(on), Ordering::Relaxed);
}

fn sync_s1_guard_on() -> bool {
    SYNC_S1_GUARD_ON.load(Ordering::Relaxed) != 0
}

pub fn set_sync_s0_on(on: bool) {
    crate::s3_occupants::set_on(on);
    SYNC_S0_ON.store(u8::from(on), Ordering::Relaxed);
}

fn sync_s0_on() -> bool {
    SYNC_S0_ON.load(Ordering::Relaxed) != 0
}

pub fn set_story_probe_on(on: bool) {
    STORY_PROBE_ON.store(u8::from(on), Ordering::Relaxed);
}

fn story_probe_on() -> bool {
    STORY_PROBE_ON.load(Ordering::Relaxed) != 0
}

/// Hands-off switches `[activity hold, melee, swim, reload mirror]` (bit set = on).
static HANDS_OFF: AtomicU8 = AtomicU8::new(0b1111);
/// `1` turns off the Beta.2 layered animation controller (exact Beta.1 `PedAnimArbiter` fallback).
static ANIM_V2_OFF: AtomicU8 = AtomicU8::new(0);

pub fn set_hands_off(on: [bool; 4]) {
    HANDS_OFF.store(on.iter().enumerate().fold(0, |m, (i, b)| m | (u8::from(*b) << i)), Ordering::Relaxed);
}

pub fn set_anim_v2_off(off: bool) {
    ANIM_V2_OFF.store(u8::from(off), Ordering::Relaxed);
}

fn anim_v2_on() -> bool {
    ANIM_V2_OFF.load(Ordering::Relaxed) == 0
}

fn hands_off_mask() -> HandsOffMask {
    HandsOffMask {
        activity: hands_off(HANDS_OFF_ACTIVITY),
        melee: hands_off(HANDS_OFF_MELEE),
        swim: hands_off(HANDS_OFF_SWIM),
        reload: hands_off(MIRROR_RELOAD),
    }
}

/// A hands-off family is active only while the task probe feeds it live task trees.
fn hands_off(family: u8) -> bool {
    task_probe_on() && HANDS_OFF.load(Ordering::Relaxed) & (1 << family) != 0
}

const HANDS_OFF_ACTIVITY: u8 = 0;
const HANDS_OFF_MELEE: u8 = 1;
const HANDS_OFF_SWIM: u8 = 2;
const MIRROR_RELOAD: u8 = 3;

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

pub fn shared_vehicles() -> u32 {
    SHARED_VEHICLES.load(Ordering::Relaxed)
}

/// Pushes one discrete event to `coop-client` (the DLL's script thread is the
/// only producer of `game_to_client`).
pub(super) fn push_game_event(ev: IpcEvent) {
    if let Some(ipc) = IPC.get() {
        // SAFETY: the script thread is the sole producer of `game_to_client`.
        let _ = unsafe { ipc.game_to_client().push(ev) };
    }
}

// ---- small native helpers (script thread only) ----

pub(super) unsafe fn asks(n: Native, e: Entity) -> bool {
    // SAFETY: script thread.
    unsafe { call(n, Args::new().entity(e)) }.is_some_and(|r| r[0] as u8 != 0)
}

pub(super) unsafe fn asks0(n: Native) -> bool {
    // SAFETY: script thread.
    unsafe { call(n, Args::new()) }.is_some_and(|r| r[0] as u8 != 0)
}

pub(super) unsafe fn asks_model(n: Native, model: u64) -> bool {
    // SAFETY: script thread.
    unsafe { call(n, Args::new().cell(model)) }.is_some_and(|r| r[0] as u8 != 0)
}

pub(super) unsafe fn asks_player(n: Native, player: i32) -> bool {
    // SAFETY: script thread.
    unsafe { call(n, Args::new().int(player)) }.is_some_and(|r| r[0] as u8 != 0)
}

pub(super) unsafe fn exists(e: Entity) -> bool {
    // SAFETY: script thread.
    unsafe { asks(Native::DoesEntityExist, e) }
}

pub(super) unsafe fn coords(e: Entity) -> Option<Vec3> {
    // SAFETY: script thread.
    let r = unsafe { call(Native::GetEntityCoords, Args::new().entity(e).flag(false)) }?;
    Some(vector_of(r)).filter(|v| v.iter().all(|c| c.is_finite()))
}

pub(super) unsafe fn heading(e: Entity) -> Option<f32> {
    // SAFETY: script thread.
    let r = unsafe { call(Native::GetEntityHeading, Args::new().entity(e)) }?;
    Some(float_of(r)).filter(|h| h.is_finite())
}

pub(super) unsafe fn model_of(e: Entity) -> u64 {
    // SAFETY: script thread.
    unsafe { call(Native::GetEntityModel, Args::new().entity(e)) }.map_or(0, |r| r[0])
}

pub(super) unsafe fn physics_velocity_of(e: Entity) -> Option<Vec3> {
    // SAFETY: script thread; verified 3-cell GET_ENTITY_VELOCITY(entity, 0) in world space.
    let r = unsafe { call(Native::GetEntityVelocity, Args::new().entity(e).int(0)) }?;
    Some(vector_of(r)).filter(|v| v.iter().all(|c| c.is_finite() && c.abs() < 500.0))
}

pub(super) unsafe fn velocity_of(e: Entity) -> Option<Vec3> {
    // SAFETY: script thread.
    if let Some(v) = unsafe { physics_velocity_of(e) } {
        return Some(v);
    }
    let r = unsafe { call(Native::GetEntitySpeedVector, Args::new().entity(e).flag(false)) }?;
    Some(vector_of(r)).filter(|v| v.iter().all(|c| c.is_finite() && c.abs() < 500.0))
}

pub(super) unsafe fn put(e: Entity, at: Vec3) {
    // SAFETY: script thread; verified 8-cell SET_ENTITY_COORDS_NO_OFFSET (`keep_tasks = false`).
    unsafe { call(Native::SetEntityCoordsNoOffset, Args::new().entity(e).vector(at).flag(false).flag(false).flag(false).float(0.0)) };
}

/// Task-preserving relocate (`keep_tasks = true`, arg 3 -> bit `0x10` in `141b74440`/`1459bf440`):
/// skips `ClearPedTasksImmediately` inside `141caad90` when relocating within `<= 19.5 m`.
pub(super) unsafe fn put_keep_tasks(e: Entity, at: Vec3) {
    // SAFETY: script thread; verified 8-cell SET_ENTITY_COORDS_NO_OFFSET (`keep_tasks = true`).
    unsafe { call(Native::SetEntityCoordsNoOffset, Args::new().entity(e).vector(at).flag(true).flag(false).flag(false).float(0.0)) };
}

pub(super) unsafe fn place(e: Entity, at: Vec3, h: f32) {
    // SAFETY: script thread.
    unsafe {
        put(e, at);
        call(Native::SetEntityHeading, Args::new().entity(e).float(h));
    }
}

/// Teleports a ped across interior/exterior MLO doorways or streets, forcing RAGE's
/// portal tracker (`SetEntityCoords` + `ClearRoomForEntity`) to re-register room visibility
/// while pinning exact foot coordinates (`SetEntityCoordsNoOffset`).
pub(super) unsafe fn teleport_ped(e: Entity, at: Vec3, h: f32) {
    // SAFETY: script thread; verified 9-cell SetEntityCoords and 2-cell ClearRoomForEntity.
    unsafe {
        call(
            Native::SetEntityCoords,
            Args::new().entity(e).vector(at).flag(false).flag(false).int(0).int(0).float(0.0),
        );
        call(Native::ClearRoomForEntity, Args::new().entity(e));
        put(e, at);
        call(Native::SetEntityHeading, Args::new().entity(e).float(h));
        rt::set_visible(e, true);
    }
}

pub(super) unsafe fn freeze(e: Entity, frozen: bool) {
    // SAFETY: script thread.
    unsafe { call(Native::FreezeEntityPosition, Args::new().entity(e).flag(frozen)) };
}

/// Locks a stand-in out of the title's own ped AI: no temporary-event reactions,
/// no flee, no autonomous combat (never disarms or attacks an armed player), no
/// shocking-event or explosion reactions, never agitated; keeps its given task.
///
/// # Safety
/// On the script thread.
pub(super) unsafe fn lock_stand_in_obedience(id: Entity) {
    // SAFETY: script thread; four-cell (ped, int, bool) handlers verified in build 1.0.2.1.
    unsafe {
        call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(id).flag(true));
        call(Native::SetPedFleeAttributes, Args::new().entity(id).int(0).flag(false));
        for attr in combat::STAND_IN_COMBAT_ATTRS_OFF {
            call(Native::SetPedCombatAttributes, Args::new().entity(id).int(attr).flag(false));
        }
        for (flag, value) in combat::STAND_IN_CONFIG_FLAGS {
            call(Native::SetPedConfigFlag, Args::new().entity(id).int(flag).flag(value));
        }
        call(Native::SetPedKeepTask, Args::new().entity(id).flag(true));
    }
}

pub(super) unsafe fn keep(e: Entity) {
    // SAFETY: script thread.
    unsafe {
        call(Native::SetEntityAsMissionEntity, Args::new().entity(e).flag(true).flag(true));
        call(Native::SetEntityInvincible, Args::new().entity(e).flag(true));
    }
}

/// Releases mission-entity ownership (`CScriptEntityExtension`) and destroys `id`
/// only after re-verifying that the live ped pool record still matches `cached_ped`
/// and has not already entered engine deletion.
unsafe fn release_and_destroy_ped(cached_ped: usize, id: Entity) {
    // SAFETY: script thread; strictly re-validates pointer identity before and after release.
    unsafe {
        if id == [0, 0] || cached_ped < 0x1_0000 || !exists(id) {
            return;
        }
        let Some(rec) = rt::ped_of(id).filter(|&r| r == cached_ped) else {
            return;
        };
        if rt::is_entity_being_destroyed(rec) {
            return;
        }
        super::vehicles::release_mission_entity(id);
        let after_exists = exists(id);
        let after_rec = if after_exists { rt::ped_of(id) } else { None };
        let after_deleting = after_rec.is_none_or(|r| rt::is_entity_being_destroyed(r));
        if let Some(live) = crate::shield::can_destroy_after_release(Some(rec), after_exists, after_rec, after_deleting) {
            let _ = rt::destroy_checked(live);
        }
    }
}

pub(super) unsafe fn collision_loaded(e: Entity) -> bool {
    // SAFETY: script thread.
    unsafe { call(Native::HasCollisionLoadedAroundEntity, Args::new().entity(e)).is_some_and(|r| r[0] & 1 != 0) }
}

pub(super) unsafe fn model_ready_or_budget(model: u64) -> bool {
    // SAFETY: script thread.
    unsafe { asks_model(Native::HasModelLoaded, model) || rt::can_request_model(model) }
}

pub(super) unsafe fn held_weapon(e: Entity) -> u32 {
    // SAFETY: script thread.
    unsafe { call(Native::GetPedCurrentHeldWeapon, Args::new().entity(e)) }.map_or(0, |r| r[0] as u32)
}

pub(super) unsafe fn is_gun(weapon: u32) -> bool {
    // SAFETY: script thread.
    weapon != 0 && unsafe { call(Native::IsWeaponAGun, Args::new().cell(u64::from(weapon))) }.is_some_and(|r| r[0] as u8 != 0)
}

// ---- PedWorld & SwitchWorld adapters ----

struct Live;

impl PedWorld for Live {
    fn secondary(&mut self) -> Option<Entity> {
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
    fn set_parked_protection(&mut self, id: Entity, parked: bool) {
        unsafe {
            rt::set_visible(id, !parked);
            call(Native::SetEntityInvincible, Args::new().entity(id).flag(parked));
            call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(id).flag(parked));
        }
    }
}

thread_local! {
    /// Holds `(rel_heading_rad, rel_pitch_rad, ticks_left)` right after `change_player_ped`
    /// so the third-person gameplay camera stays at the exact viewing angle (e.g. facing the ped).
    static CAM_SWITCH_HOLD: std::cell::Cell<Option<(f32, f32, u8)>> = const { std::cell::Cell::new(None) };
}

impl SwitchWorld for Live {
    fn can_switch(&self) -> bool {
        rt::can_people() && rt::has_change_player_ped()
    }
    fn model_number(&mut self, model: u64) -> Option<u32> {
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
            call(Native::ClearRoomForEntity, Args::new().entity(id));
            call(
                Native::GiveWeaponCollectionToPed,
                Args::new().entity(id).cell(u64::from(combat::LOADOUT_COLLECTION)).cell(u64::from(combat::LOADOUT)),
            );
            rt::set_visible(id, true);
            let vis = rt::is_visible(id);
            if matches!(dress, rt::DressOutcome::NoOutfitHandle) || vis == Some(false) {
                log!("character switch: rejecting model {number:#x} with unusable outfit/visibility (dress {dress:?}, vis {vis:?})");
                release_and_destroy_ped(ped, id);
                return None;
            }
            log!("character switch: spawned ped (dress {dress:?}, vis {vis:?}) at {pos:.1?}");
            Some((ped, id))
        }
    }
    fn request_story_protagonist(&mut self, target_model: u64) -> bool {
        if protagonist::known_role_for_model(target_model).is_none() {
            return false;
        }
        let ok = unsafe { rt::request_story_protagonist_switch() };
        if ok {
            log!(
                "auto role switch: streaming real story protagonist ({:#018x}, preserving phone, weapon wheel & aiming)",
                target_model
            );
        }
        ok
    }
    fn story_protagonist_ped(&mut self, target_model: u64) -> Option<Entity> {
        unsafe {
            let sec = rt::secondary_ped()?;
            (exists(sec) && model_of(sec) == target_model).then_some(sec)
        }
    }
    fn place_protagonist(&mut self, id: Entity, pos: Vec3, heading: f32) {
        unsafe {
            teleport_ped(id, pos, heading);
            let vis = rt::is_visible(id);
            log!("auto role switch: placed real story protagonist ped (vis {vis:?}) at {pos:.1?}");
        }
    }
    fn change_player_ped(&mut self, new_ped: Entity) -> bool {
        unsafe {
            let saved_cam = (
                call(Native::GetGameplayCamRelativeHeading, Args::new()).map(float_of),
                call(Native::GetGameplayCamRelativePitch, Args::new()).map(float_of),
            );
            let ok = rt::change_player_ped(new_ped);
            if ok
                && let (Some(ch), Some(cp)) = saved_cam
                && ch.is_finite()
                && cp.is_finite()
            {
                let _ = call(Native::SetGameplayCamRelativeRotation, Args::new().float(ch).float(cp));
                CAM_SWITCH_HOLD.with(|c| c.set(Some((ch, cp, 4))));
            }
            ok
        }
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
            release_and_destroy_ped(ped, id);
        }
    }
}

// ---- Phase 1 Remote Stand-In (On-Foot + Outfit + Crouch + Aim Facing) ----

#[derive(Debug)]
enum Stage {
    None,
    Loading { number: u32, since: f64 },
    Here { ped: usize, id: Entity },
    Failed { until: f64 },
}

struct Avatar {
    player_id: u8,
    name: String,
    role: u8,
    model: u64,
    outfit: u32,
    hold: ModelHold,
    stage: Stage,
    walker: FootWalker,
    crouch: CrouchController,
    jump: JumpController,
    swim_walker: SwimWalker,
    stuck: StuckWatch,
    stance: walk::StanceController,
    was_dead: bool,
    downed_latch: walk::DownedMirrorLatch,
    last_diag_ms: f64,
    dressing: OutfitSync,
    appearance_next_ms: f64,
    // Phase 2: the shared vehicle it is seated in, animated boarding state, and seat check timer.
    riding: Option<u32>,
    boarding: walk::VehicleBoarding,
    seat_ms: f64,
    /// `(net_id, reported seat, seat taken)` when the reported seat holds the local
    /// player or another teammate (never a jack: the first free passenger seat).
    seat_remap: Option<(u32, i8, i8)>,
    /// Standing on a shared vehicle's deck (ragdoll held off while there).
    on_deck: bool,
    /// Last time a stand-in that fell off the deck was cleared and put back (ms).
    deck_recover_ms: f64,
    /// Currently assigned relationship group hash on this stand-in (`my_rel_group` friendly by default).
    rel_group: Option<u32>,
    /// Live shared vehicle whose front-left driver door (`0`) is locked while this stand-in drives/claims seat `-1`.
    driver_locked_veh: Option<Entity>,
    driver_lock_ms: f64,
    /// Cached dynamic `STAND_IN_NO_JACK_FLAG` (`3`) state on this stand-in (`None` = uninitialized).
    no_jack_flag: Option<bool>,
    no_jack_ms: f64,
    // Phase 3: the health buffer, the hit hold, in-place revive grace, and weapon/combat visuals.
    revive_grace_until_ms: f64,
    veh_invincible: bool,
    hits: HitWatch,
    impact_hold: ImpactHold,
    fightable: Option<bool>,
    hits_given: u32,
    weapons: WeaponSync,
    gunfire: GunfirePacer,
    melee_swing: MeleeSwingWatch,
    held: u32,
    last_want_weapon: u32,
    weapon_ms: f64,
    aim: Option<AimOrder>,
    last_valid_aim: Option<Vec3>,
    aim_ms: f64,
    /// Hold window after a native `TASK_SHOOT_WITH_WEAPON(MODE_FIRE)` shot so recoil finishes cleanly.
    fire_hold_until_ms: f64,
    crouch_said: bool,
    shot_said: bool,
    /// When the obedience lock was last applied, the last flee/fight check, and the last clear (ms).
    obedience_ms: f64,
    obedience_check_ms: f64,
    obedience_clear_ms: f64,
    /// The target picked for the swing that plays now (`[0, 0]`: an air swing).
    melee_target: Option<Entity>,
    /// What that target is (a person, a world object, the air): picks how the swing is played.
    last_pick: Option<MeleePick>,
    /// Swings played (the first few and every 50th are logged).
    swings: u32,
    /// Its player's scenario (a cigarette, a coffee, a bench) as the stand-in plays it.
    scenario: ScenarioPlayback,
    /// Unified Beta.2 native layered animation controller (with exact Beta.1 fallback via `LARP_COOP_ANIM_V2=0`).
    anim: LayeredAnimController,
    /// Active movement clipset synchronizer (`SET/RESET_PED_MOVEMENT_CLIPSET`).
    clipset: ClipsetSync,
    /// Orthogonal movement clipset preserved by `anim` across transient hash-multiplexed actions.
    layered_clipset: u32,
    /// Latest bounded native-task guard decision from `anim` (single source of truth when Beta.2 is active).
    last_guard: NativeGuardDecision,
    /// Latest concrete playback actuation commands from `ReceiverAnimReconciler` (empty in Beta.1 fallback).
    last_actuation: PlaybackActuation,
    /// Whether combat action mode (`SET_PED_USING_ACTION_MODE`) is currently asserted.
    action_mode: bool,
    climb_said: bool,
    ladder_said: bool,
    ladder_latched_said: bool,
    ladder_track_said: bool,
    swim_said: bool,
    /// Diagnostic task mirror: the stand-in's own task trees vs. its player's task signature.
    task_diff: TaskMirrorDiff,
    /// Temporal coverage diagnostics by action family, transitions, cancellations, and overlaps (telemetry-only).
    anim_cov: AnimCoverageTracker,
    task_logger: TaskTreeLogger,
    task_probe_ms: f64,
    /// The stand-in's own latest task signature (hands-off decisions).
    standin_sig: coop_proto::TaskSig,
    /// Whether the stand-in's secondary task tree (`+0x658`) was active on the last probe tick.
    standin_sec_active: bool,
    /// An activity hold is running (logged once per hold).
    activity_held: bool,
    /// Hands-off log lines already written `[activity, melee, swim, reload]`.
    hands_off_said: [u32; 4],
    reload: task_mirror::ReloadMirror,
    /// In-place teleport retry state for gaps > 25 m before falling back to recreate.
    large_gap: walk::LargeGapRecovery,
    /// Cached `SKEL_Head` bone index on the current stand-in entity (reset on ped spawn).
    head_bone: Option<i32>,
    /// Last timestamp (ms) when MLO/interior portal room visibility was verified.
    last_interior_ms: f64,
    /// Deterministic seated drive-by aim controller (eliminates 220 ms stutter and clears lean-out on stop).
    driveby_ctrl: combat::DriveByController,
    /// Per-tick warp and recreation deltas drained into `SessionHealth`.
    health_delta: AvatarHealthDelta,
    /// Per-tick combat/reload/drive-by telemetry drained into `Game::sync_diag`.
    diag_delta: crate::health::SyncDiagnostics,
}

#[derive(Debug, Clone, Copy, Default)]
struct AvatarHealthDelta {
    ped_warps: u32,
    stuck_warps: u32,
    recreate_tp: u32,
    recreate_other: u32,
    max_gap_m: f32,
}

impl AvatarHealthDelta {
    fn note_gap(&mut self, gap: f32) {
        if gap.is_finite() && gap > self.max_gap_m {
            self.max_gap_m = gap;
        }
    }
}

/// What a stand-in needs to know of the local game this tick.
struct AvatarCtx<'a> {
    me: Entity,
    local_pos: Option<Vec3>,
    my_rel_group: Option<u32>,
    my_vehicle: Option<Entity>,
    me_entering_veh: bool,
    my_weapon: u32,
    my_class: WeaponClass,
    combat_on: bool,
    vehicles_on: bool,
    vehicles: &'a Vehicles,
    vehicle_slots: &'a [VehicleSlot],
    /// Live ambient/mirrored `PopVeh` handles (checked lazily for curb-assist suppression).
    pop_vehicles: &'a [Entity],
    /// The local player and every stand-in (seats they hold are never taken).
    protected: &'a [Entity],
    /// Vehicles whose driver door `0` is currently locked by other teammates.
    other_driver_locked: &'a [Entity],
    /// World position of a downed teammate this living remote player is actively reviving (if any).
    reviving_target: Option<Vec3>,
    /// Active gameplay (or pause/map menu): safe to spawn stand-ins and mutate their inventory.
    /// False during Replay playback, loading screens, fades, or character switches.
    allow_mutations: bool,
    /// The local player swung or was in melee combat lately.
    me_melee_engaged: bool,
    /// Latest IPC v26 remote layered animation table (None when peer/client uses Fallback A).
    remote_anim: Option<&'a coop_ipc::RemoteAnimTable>,
}

impl Avatar {
    fn new(slot: &RemotePlayerSlot) -> Avatar {
        Avatar {
            player_id: slot.player_id,
            name: get_str(&slot.name),
            role: slot.role,
            model: 0,
            outfit: 0,
            hold: ModelHold::default(),
            stage: Stage::None,
            walker: FootWalker::default(),
            crouch: CrouchController::default(),
            jump: JumpController::default(),
            swim_walker: SwimWalker::default(),
            stuck: StuckWatch::default(),
            stance: walk::StanceController::default(),
            was_dead: false,
            downed_latch: walk::DownedMirrorLatch::default(),
            last_diag_ms: f64::MIN,
            dressing: OutfitSync::default(),
            appearance_next_ms: f64::MIN,
            riding: None,
            boarding: walk::VehicleBoarding::default(),
            seat_ms: f64::MIN,
            seat_remap: None,
            on_deck: false,
            deck_recover_ms: f64::MIN,
            rel_group: None,
            driver_locked_veh: None,
            driver_lock_ms: f64::MIN,
            no_jack_flag: None,
            no_jack_ms: f64::MIN,
            revive_grace_until_ms: f64::MIN,
            veh_invincible: false,
            hits: HitWatch::default(),
            impact_hold: ImpactHold::default(),
            fightable: None,
            hits_given: 0,
            weapons: WeaponSync::default(),
            gunfire: GunfirePacer::default(),
            melee_swing: MeleeSwingWatch::default(),
            held: 0,
            last_want_weapon: 0,
            weapon_ms: f64::MIN,
            aim: None,
            last_valid_aim: None,
            aim_ms: f64::MIN,
            fire_hold_until_ms: f64::MIN,
            crouch_said: false,
            shot_said: false,
            obedience_ms: f64::MIN,
            obedience_check_ms: f64::MIN,
            obedience_clear_ms: f64::MIN,
            melee_target: None,
            last_pick: None,
            swings: 0,
            scenario: ScenarioPlayback::default(),
            anim: LayeredAnimController::default(),
            clipset: ClipsetSync::default(),
            layered_clipset: 0,
            last_guard: NativeGuardDecision::default(),
            last_actuation: PlaybackActuation::default(),
            action_mode: false,
            climb_said: false,
            ladder_said: false,
            ladder_latched_said: false,
            ladder_track_said: false,
            swim_said: false,
            task_diff: TaskMirrorDiff::default(),
            anim_cov: AnimCoverageTracker::default(),
            task_logger: TaskTreeLogger::default(),
            task_probe_ms: f64::MIN,
            standin_sig: coop_proto::TaskSig::default(),
            standin_sec_active: false,
            hands_off_said: [0; 4],
            reload: task_mirror::ReloadMirror::default(),
            large_gap: walk::LargeGapRecovery::default(),
            activity_held: false,
            head_bone: None,
            last_interior_ms: f64::MIN,
            driveby_ctrl: combat::DriveByController::default(),
            health_delta: AvatarHealthDelta::default(),
            diag_delta: crate::health::SyncDiagnostics::default(),
        }
    }

    fn id(&self) -> Option<Entity> {
        match self.stage {
            Stage::Here { id, .. } => Some(id),
            _ => None,
        }
    }

    fn forget_orders(&mut self) {
        self.walker.forget();
        self.swim_walker.forget();
        self.stuck.reset();
    }

    fn on_tasks_cleared(&mut self) {
        self.forget_orders();
        self.crouch.on_tasks_cleared();
    }

    /// Resets animation, layered reconciler, and clipset state when a reconnecting remote player
    /// reuses the same `player_id` slot without tearing down the stand-in first.
    unsafe fn reset_for_reconnect(&mut self) {
        if let Stage::Here { id, .. } = self.stage
            && unsafe { exists(id) }
            && self.clipset.has_active()
        {
            unsafe { call(Native::ResetPedMovementClipset, Args::new().entity(id)) };
        }
        self.anim.reset();
        self.clipset.reset();
        self.layered_clipset = 0;
        self.last_guard = NativeGuardDecision::default();
        self.last_actuation = PlaybackActuation::default();
        self.jump.reset();
        self.crouch.reset();
        self.stance.reset();
        self.melee_swing.reset();
        self.melee_target = None;
        self.last_pick = None;
        self.reload.reset();
        self.scenario.reset();
        self.activity_held = false;
        self.aim = None;
        self.last_valid_aim = None;
        self.forget_orders();
    }

    fn is_here(&self) -> bool {
        matches!(self.stage, Stage::Here { .. })
    }

    /// Unlocks front-left driver door `0` (`lock_status = 1`) on any vehicle previously
    /// locked by this stand-in unless another teammate still holds driver lock on it.
    unsafe fn release_driver_door_lock(&mut self, keep_locked: &[Entity]) {
        self.driver_lock_ms = f64::MIN;
        let Some(prev_vid) = self.driver_locked_veh.take() else { return };
        if keep_locked.contains(&prev_vid) {
            return;
        }
        // SAFETY: script thread; verified 4-cell SET_VEHICLE_INDIVIDUAL_DOORS_LOCKED(veh, 0, 1).
        unsafe {
            if exists(prev_vid) {
                call(Native::SetVehicleIndividualDoorsLocked, Args::new().entity(prev_vid).int(0).int(1));
            }
        }
    }

    unsafe fn remove(&mut self) {
        if self.task_diff.has_news() {
            for line in self.task_diff.report(&self.name, clock_ms()) {
                log!("{line}");
            }
        }
        if self.anim_cov.has_news() {
            for line in self.anim_cov.report(&self.name, clock_ms()) {
                log!("{line}");
            }
        }
        self.task_diff.reset();
        self.anim_cov.reset();
        self.task_logger.reset();
        self.task_probe_ms = f64::MIN;
        self.standin_sig = coop_proto::TaskSig::default();
        self.standin_sec_active = false;
        self.activity_held = false;
        self.reload.reset();
        unsafe {
            self.release_driver_door_lock(&[]);
            if let Stage::Here { ped, id } = self.stage {
                release_and_destroy_ped(ped, id);
            }
            self.hold.release();
        }
        self.stage = Stage::None;
        self.large_gap.reset();
        self.forget_orders();
        self.crouch.reset();
        self.jump.reset();
        self.stance.reset();
        self.anim.reset();
        self.clipset.reset();
        self.layered_clipset = 0;
        self.last_guard = NativeGuardDecision::default();
        self.last_actuation = PlaybackActuation::default();
        self.action_mode = false;
        self.fire_hold_until_ms = f64::MIN;
        self.crouch_said = false;
        self.was_dead = false;
        self.downed_latch.reset();
        self.dressing.reset();
        self.appearance_next_ms = f64::MIN;
        self.riding = None;
        self.boarding.reset();
        self.seat_remap = None;
        self.on_deck = false;
        self.rel_group = None;
        self.no_jack_flag = None;
        self.no_jack_ms = f64::MIN;
        self.revive_grace_until_ms = f64::MIN;
        self.veh_invincible = false;
        self.hits.reset();
        self.impact_hold = ImpactHold::default();
        self.fightable = None;
        self.weapons.reset();
        self.gunfire = GunfirePacer::default();
        self.melee_swing.reset();
        self.melee_target = None;
        self.last_pick = None;
        self.scenario.reset();
        self.held = 0;
        self.last_want_weapon = 0;
        self.aim = None;
        self.last_valid_aim = None;
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn update(
        &mut self,
        slot: &RemotePlayerSlot,
        wanted: (u64, u32, ModelFrom),
        fallback_outfit: u32,
        outfits_on: bool,
        local_pos: Option<Vec3>,
        spawn_gate: &mut RateGate,
        ped_pool_ok: bool,
        now: f64,
        tune: &Tune,
        ctx: &AvatarCtx,
    ) {
        self.role = slot.role;
        let name = get_str(&slot.name);
        if !name.is_empty() {
            self.name = name;
        }
        unsafe {
            if wanted.0 != 0 && wanted.0 != self.model {
                if self.model != 0 {
                    log!("{}: character changed ({:#x} -> {:#x}, {:?}); recreating stand-in", self.name, self.model, wanted.0, wanted.2);
                    self.health_delta.recreate_other = self.health_delta.recreate_other.saturating_add(1);
                }
                self.remove();
                self.model = wanted.0;
                self.outfit = wanted.1;
            }
            match self.stage {
                Stage::None => {
                    if !ctx.allow_mutations || self.model == 0 || !rt::can_people() || !ped_pool_ok {
                        return;
                    }
                    if !protagonist::is_playable_model(self.model)
                        || (protagonist::known_role_for_model(self.model).is_none() && !asks_model(Native::IsModelValid, self.model))
                    {
                        let fallback = protagonist::known_model_for_role(self.role);
                        if fallback != 0 && fallback != self.model {
                            self.model = fallback;
                            self.outfit = 0;
                        } else {
                            self.stage = Stage::Failed { until: now + 6.0 * RETRY_MS };
                            return;
                        }
                    }
                    let Some(number) = rt::model_number(self.model) else {
                        log!("{}: build lacks model {:#x}", self.name, self.model);
                        self.stage = Stage::Failed { until: now + 6.0 * RETRY_MS };
                        return;
                    };
                    if !model_ready_or_budget(self.model) || !spawn_gate.take(now, PED_SPAWN_MIN_MS) {
                        return;
                    }
                    log!("{}: loading model {:#x} ({:?})", self.name, self.model, wanted.2);
                    self.hold = ModelHold::ask(self.model);
                    self.stage = Stage::Loading { number, since: now };
                }
                Stage::Loading { number, since } => {
                    if !ctx.allow_mutations {
                        return;
                    }
                    if self.hold.loaded() {
                        if !ped_pool_ok {
                            self.hold.release();
                            self.stage = Stage::Failed { until: now + RETRY_MS };
                            return;
                        }
                        match rt::make_person(number, slot.pos, slot.heading, self.outfit, fallback_outfit)
                            .and_then(|(ped, dress)| Some((ped, dress, rt::script_id(ped)?)))
                        {
                            Some((ped, dress, id)) => {
                                self.hold.release();
                                keep(id);
                                call(Native::ClearRoomForEntity, Args::new().entity(id));
                                rt::set_visible(id, true);
                                lock_stand_in_obedience(id);
                                self.obedience_ms = now;
                                call(Native::SetPedCanRagdoll, Args::new().entity(id).flag(false));
                                if let Some(grp) = ctx.my_rel_group {
                                    call(Native::SetPedRelationshipGroupHash, Args::new().entity(id).cell(u64::from(grp)));
                                    self.rel_group = Some(grp);
                                } else {
                                    self.rel_group = None;
                                }
                                call(Native::SetPedShootRate, Args::new().entity(id).int(combat::STAND_IN_SHOOT_RATE));
                                let actual = coords(id);
                                let vis = rt::is_visible(id);
                                log!(
                                    "{}: stand-in spawned ({:?}, model {:#x}, dress {dress:?}, vis {vis:?}) at {actual:.1?}",
                                    self.name,
                                    wanted.2,
                                    self.model
                                );
                                self.stage = Stage::Here { ped, id };
                                self.head_bone = None;
                                self.last_interior_ms = f64::MIN;
                                self.driveby_ctrl.reset();
                                self.forget_orders();
                                self.boarding.reset();
                                self.riding = None;
                                self.seat_remap = None;
                                self.on_deck = false;
                                self.no_jack_flag = None;
                                self.no_jack_ms = f64::MIN;
                                self.was_dead = false;
                                self.downed_latch.reset();
                                self.revive_grace_until_ms = f64::MIN;
                                self.last_diag_ms = now;
                                self.dressing.reset();
                                self.appearance_next_ms = now + 350.0;
                            }
                            None => {
                                log!("{}: CreatePed failed; retrying", self.name);
                                self.hold.release();
                                self.stage = Stage::Failed { until: now + RETRY_MS };
                            }
                        }
                    } else if now - since > MODEL_WAIT_MS {
                        log!("{}: model {:#x} timed out loading", self.name, self.model);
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
                        log!("{}: stand-in removed by game; recreating", self.name);
                        self.health_delta.recreate_other = self.health_delta.recreate_other.saturating_add(1);
                        self.release_driver_door_lock(ctx.other_driver_locked);
                        self.hold.release();
                        self.stage = Stage::None;
                        self.was_dead = false;
                        self.downed_latch.reset();
                        self.rel_group = None;
                        self.no_jack_flag = None;
                        self.no_jack_ms = f64::MIN;
                        self.on_deck = false;
                        self.dressing.reset();
                        self.jump.reset();
                        self.anim.reset();
                        self.clipset.reset();
                        self.layered_clipset = 0;
                        self.last_guard = NativeGuardDecision::default();
                        self.last_actuation = PlaybackActuation::default();
                        return;
                    }
                    if outfits_on {
                        crash::push(now as u32, phase::OUTFIT_SYNC, u64::from(slot.outfit.hash), u64::from(self.player_id));
                        self.dress_like_remote(ped, &slot.outfit, now);
                    }

                    // Downed / reviving / in-place revive mirroring (preserves body & revives in place <= 20 m,
                    // debouncing single-tick alive flickers while keeping teammate revive & far hospital respawn instant).
                    let here_now = coords(id);
                    let downed_act = self.downed_latch.step(slot.flags, slot.revive, exists(id), here_now, slot.pos, now);
                    self.was_dead = self.downed_latch.is_downed();
                    match downed_act {
                        walk::DownedAction::Down => {
                            self.was_dead = true;
                            self.release_driver_door_lock(ctx.other_driver_locked);
                            self.riding = None;
                            self.boarding.reset();
                            self.on_deck = false;
                            self.stuck.reset();
                            self.large_gap.reset();
                            self.on_tasks_cleared();
                            self.stance.reset();
                            self.jump.reset();
                            self.anim.reset();
                            self.layered_clipset = 0;
                            self.last_guard = NativeGuardDecision::default();
                            self.last_actuation = PlaybackActuation::default();
                            self.melee_swing.reset();
                            self.melee_target = None;
                            self.last_pick = None;
                            self.scenario.reset();
                            self.aim = None;
                            self.last_valid_aim = None;
                            self.gunfire.clear();
                            if let Some(grp) = ctx.my_rel_group
                                && self.rel_group != Some(grp)
                            {
                                call(Native::SetPedRelationshipGroupHash, Args::new().entity(id).cell(u64::from(grp)));
                                self.rel_group = Some(grp);
                            }
                            call(Native::SetEntityInvincible, Args::new().entity(id).flag(false));
                            call(Native::SetPedCanRagdoll, Args::new().entity(id).flag(true));
                            call(Native::SetEntityHealth, Args::new().entity(id).int(0).entity([0, 0]).flag(false).int(0));
                            log!("{}: remote player downed (revive={}); stand-in collapsed in place", self.name, slot.revive);
                            return;
                        }
                        walk::DownedAction::StayDown => return,
                        walk::DownedAction::ReviveInPlace => {
                            call(Native::ResurrectPed, Args::new().entity(id));
                            call(Native::ReviveInjuredPed, Args::new().entity(id));
                            let max_h = i32::from(slot.max_health.max(slot.health)).max(200);
                            let full_h = i32::from(slot.health).max(max_h);
                            call(Native::SetPedMaxHealth, Args::new().entity(id).int(max_h));
                            call(Native::SetEntityMaxHealth, Args::new().entity(id).int(max_h));
                            call(Native::SetEntityHealth, Args::new().entity(id).int(full_h).entity([0, 0]).flag(false).int(0));
                            call(Native::ClearEntityLastDamageEntity, Args::new().entity(id));
                            call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                            call(Native::SetEntityInvincible, Args::new().entity(id).flag(!ctx.combat_on));
                            call(Native::SetPedCanRagdoll, Args::new().entity(id).flag(ctx.combat_on));
                            lock_stand_in_obedience(id);
                            self.obedience_ms = now;
                            self.no_jack_flag = None;
                            self.no_jack_ms = f64::MIN;
                            self.rel_group = None;
                            self.sync_rel_group(id, slot, ctx);
                            self.was_dead = false;
                            self.revive_grace_until_ms = now + 750.0;
                            self.hits.reset();
                            self.fightable = Some(ctx.combat_on);
                            self.on_tasks_cleared();
                            self.stance.reset();
                            self.jump.reset();
                            self.anim.reset();
                            self.layered_clipset = 0;
                            self.last_guard = NativeGuardDecision::default();
                            self.last_actuation = PlaybackActuation::default();
                            self.boarding.reset();
                            self.riding = None;
                            self.on_deck = false;
                            self.melee_swing.reset();
                            self.melee_target = None;
                            self.last_pick = None;
                            self.scenario.reset();
                            self.aim = None;
                            self.last_valid_aim = None;
                            log!(
                                "{}: remote player revived in place (gap {:.1} m); stand-in restored without despawn",
                                self.name,
                                here_now.map_or(0.0, |h| walk::far(h, slot.pos))
                            );
                            return;
                        }
                        walk::DownedAction::RecreateFar => {
                            log!("{}: remote player respawned far away; recreating stand-in", self.name);
                            self.health_delta.recreate_other = self.health_delta.recreate_other.saturating_add(1);
                            self.remove();
                            return;
                        }
                        walk::DownedAction::None => {}
                    }

                    if now - self.last_diag_ms >= TELEMETRY_EVERY_MS {
                        self.last_diag_ms = now;
                        let vis = rt::is_visible(id);
                        if vis == Some(false) {
                            rt::set_visible(id, true);
                        }
                        let dist = coords(id).zip(local_pos).map(|(a, b)| walk::far(a, b));
                        log!("{}: stand-in ok vis={vis:?} paused={} dist={dist:.1?} m", self.name, slot.flags & pflag::PAUSED != 0);
                    }

                    self.mirror_probe(id, slot, now);
                    self.keep_obedient(id, slot, now);
                    self.act(id, slot, now, tune, ctx);
                }
            }
        }
    }

    /// Logs a hands-off decision (first few per family, then every 50th).
    fn said_hands_off(&mut self, family: u8, what: &str) {
        let n = &mut self.hands_off_said[usize::from(family)];
        *n += 1;
        if *n <= 3 || n.is_multiple_of(50) {
            log!("{}: hands off ({what}; {} times)", self.name, *n);
        }
    }

    /// Starts a reload on the stand-in when its player's reload task starts (or Option B
    /// reconciler recovers a brief reload edge), and restores reserve ammo cleanly after.
    unsafe fn mirror_reload(&mut self, id: Entity, slot: &RemotePlayerSlot, force_start: bool, force_cancel: bool, now: f64) {
        // SAFETY: script thread; SET_PED_INFINITE_AMMO_ALL (3 cells), SET_PED_INFINITE_AMMO_CLIP (3 cells),
        // GET_CURRENT_PED_WEAPON_GUID (3 cells), GET_CURRENT_PED_WEAPON_ENTITY_INDEX (3 cells),
        // GET_WEAPON_OBJECT_GUID (3 cells -> bool), GET_PED_INVENTORY_WEAPON_GUID (5 cells),
        // SET_AMMO_IN_CLIP (4 cells -> bool), MAKE_PED_RELOAD (2 cells -> bool),
        // TASK_RELOAD_WEAPON (2 cells), and IS_PED_RELOADING (2 cells -> bool), all verified against build 1.0.2.1.
        unsafe {
            let standin_reloading = asks(Native::IsPedReloading, id) || self.standin_sig.contains(task_mirror::TASK_RELOAD);
            match self.reload.step_layered(
                slot.tasks.as_slice(),
                is_gun(self.held),
                standin_reloading,
                force_start,
                force_cancel,
                now,
            ) {
                task_mirror::ReloadStep::None => {}
                task_mirror::ReloadStep::Start => {
                    call(Native::SetPedInfiniteAmmoAll, Args::new().entity(id).flag(true));
                    call(Native::SetPedInfiniteAmmoClip, Args::new().entity(id).flag(false));
                    // Build 1.0.2.1 `SET_AMMO_IN_CLIP` (`0x4a8_e1c0`) takes the 16-byte inventory GUID pointer
                    // of the held weapon. AI stand-ins armed via `SubmitWeaponAcq` have a zeroed player-wheel
                    // GUID (`GetCurrentPedWeaponGuid`), so fall back through the held weapon object
                    // (`GetWeaponObjectGuid` `0x4a9_6890`) and ped inventory (`GetPedInventoryWeaponGuid` `0x4a8_5740`).
                    let mut guid = [0u32; 4];
                    let mut guid_src = "none";
                    call(Native::GetCurrentPedWeaponGuid, Args::new().entity(id).cell(guid.as_mut_ptr() as u64));
                    if guid != [0u32; 4] {
                        guid_src = "wheel";
                    }
                    if guid == [0u32; 4]
                        && let Some(weapon_obj) = call(Native::GetCurrentPedWeaponEntityIndex, Args::new().entity(id).int(0))
                            .and_then(entity_of)
                        && call(Native::GetWeaponObjectGuid, Args::new().entity(weapon_obj).cell(guid.as_mut_ptr() as u64))
                            .is_some_and(|r| r[0] as u8 != 0)
                        && guid != [0u32; 4]
                    {
                        guid_src = "weapon_obj";
                    }
                    if guid == [0u32; 4] {
                        call(
                            Native::GetPedInventoryWeaponGuid,
                            Args::new().entity(id).cell(guid.as_mut_ptr() as u64).cell(u64::from(self.held)).flag(false),
                        );
                        if guid == [0u32; 4] {
                            call(
                                Native::GetPedInventoryWeaponGuid,
                                Args::new().entity(id).cell(guid.as_mut_ptr() as u64).cell(0).flag(false),
                            );
                        }
                        if guid != [0u32; 4] {
                            guid_src = "inventory";
                        }
                    }
                    let guid_ok = guid != [0u32; 4];
                    let clip_zeroed = guid_ok
                        && call(Native::SetAmmoInClip, Args::new().entity(id).cell(guid.as_ptr() as u64).int(0))
                            .is_some_and(|r| r[0] as u8 != 0);
                    let made = call(Native::MakePedReload, Args::new().entity(id)).is_some_and(|r| r[0] as u8 != 0);
                    if !made {
                        call(Native::TaskReloadWeapon, Args::new().entity(id).flag(true));
                    }
                    let now_reloading = asks(Native::IsPedReloading, id);
                    self.diag_delta.reloads_started = self.diag_delta.reloads_started.saturating_add(1);
                    if now_reloading || made {
                        self.diag_delta.reloads_confirmed = self.diag_delta.reloads_confirmed.saturating_add(1);
                    }
                    let what = format!(
                        "mirrors its player's reload (guid={guid_ok}/{guid_src}, clip0={clip_zeroed}, MAKE_PED_RELOAD={made}, reloading={now_reloading})"
                    );
                    self.said_hands_off(MIRROR_RELOAD, &what);
                }
                task_mirror::ReloadStep::Restore => {
                    // Keep infinite reserve ammo (`SetPedInfiniteAmmoAll`) active with a normal finite
                    // clip so subsequent tactical reloads after gunfire also succeed natively.
                    call(Native::SetPedInfiniteAmmoAll, Args::new().entity(id).flag(true));
                }
            }
        }
    }

    /// Read-only task mirror probe: reads the stand-in's own task trees, logs their
    /// changes, and compares them with its player's task signature (periodic task-mirror
    /// and temporal family/transition/overlap coverage reports). Never writes to the game.
    unsafe fn mirror_probe(&mut self, id: Entity, slot: &RemotePlayerSlot, now: f64) {
        if !task_probe_on() || now - self.task_probe_ms < TASK_PROBE_EVERY_MS {
            return;
        }
        self.task_probe_ms = now;
        // SAFETY: script thread; strictly read-only task-tree and native predicate reads.
        let snap = unsafe { rt::task_tree_snapshot(id) };
        let mine = snap.as_ref().map(task_mirror::signature).unwrap_or_default();
        self.standin_sig = mine;
        self.standin_sec_active = snap.as_ref().is_some_and(|s| s.has_secondary_active());
        if let Some(snap) = &snap
            && let Some(line) = self.task_logger.observe(now, slot.flags, slot.move_speed, snap)
        {
            log!("{}: stand-in {line}", self.name);
        }
        self.task_diff.step(now, slot.tasks.as_slice(), mine.as_slice());
        if self.task_diff.report_due(now) {
            for line in self.task_diff.report(&self.name, now) {
                log!("{line}");
            }
        }
        let sender_tasks = slot.tasks.as_slice();
        let sender_moving = slot.vel[0].hypot(slot.vel[1]).max(slot.move_speed) >= walk::STAND_SPEED;
        let sender_sample = AnimSample {
            flags: slot.flags,
            move_sub: slot.move_sub,
            moving: sender_moving,
            tasks: sender_tasks,
            secondary_active: sender_tasks.iter().any(|t| matches!(*t, 0x162 | 0x163)),
            reloading_native: sender_tasks.contains(&task_mirror::TASK_RELOAD),
        };
        let standin_moving = unsafe { velocity_of(id) }.is_some_and(|v| v[0].hypot(v[1]) >= walk::STAND_SPEED)
            || self.walker.is_walking()
            || self.swim_walker.is_active();
        let mut standin_flags = 0u16;
        if unsafe { asks(Native::IsPedDucking, id) } || unsafe { rt::ped_loco_stance(id) }.is_some_and(|st| matches!(st, 1 | 2 | 4)) {
            standin_flags |= pflag::CROUCH;
        }
        if self.aim.is_some() {
            standin_flags |= pflag::AIM;
        }
        if self.scenario.active().is_some() || self.activity_held {
            standin_flags |= pflag::SCENARIO;
        }
        if unsafe { asks(Native::IsPedSwimming, id) || asks(Native::IsPedSwimmingUnderWater, id) } {
            standin_flags |= pflag::SWIMMING;
        }
        if unsafe { asks(Native::IsPedJumping, id) } {
            standin_flags |= pflag::JUMPING;
        }
        if unsafe { asks(Native::IsPedClimbing, id) || asks(Native::IsPedVaulting, id) || asks(Native::IsPedClimbingLadder, id) } {
            standin_flags |= pflag::CLIMBING;
        }
        if self.riding.is_some() {
            standin_flags |= pflag::IN_VEHICLE;
        }
        let standin_reloading = unsafe { asks(Native::IsPedReloading, id) } || mine.contains(task_mirror::TASK_RELOAD);
        let standin_sample = AnimSample {
            flags: standin_flags,
            move_sub: if self.clipset.has_active() { mflag::CLIPSET } else { 0 },
            moving: standin_moving,
            tasks: mine.as_slice(),
            secondary_active: self.standin_sec_active,
            reloading_native: standin_reloading,
        };
        self.anim_cov.step(now, &sender_sample, &standin_sample);
        if self.anim_cov.report_due(now) {
            for line in self.anim_cov.report(&self.name, now) {
                log!("{line}");
            }
        }
    }

    /// Re-applies the obedience lock every [`combat::OBEDIENCE_EVERY_MS`], and stops at
    /// once any flee or fight the title's ped AI started on its own (a shocking event, a
    /// player drawing a gun nearby): only its player's swings, aims and shots move it.
    unsafe fn keep_obedient(&mut self, id: Entity, slot: &RemotePlayerSlot, now: f64) {
        // SAFETY: script thread.
        unsafe {
            if now - self.obedience_ms >= combat::OBEDIENCE_EVERY_MS {
                self.obedience_ms = now;
                lock_stand_in_obedience(id);
            }
            if now - self.obedience_check_ms < combat::OBEDIENCE_CHECK_MS {
                return;
            }
            self.obedience_check_ms = now;
            let vehicle_busy = slot.flags & (pflag::IN_VEHICLE | pflag::ON_DECK) != 0
                || self.riding.is_some()
                || self.boarding.is_active()
                || self.boarding.exit_settle_holding(now)
                || self.on_deck;
            let downed = self.was_dead || walk::remote_is_downed(slot.flags, slot.revive);
            let mode_busy = matches!(
                self.anim.mode(),
                OnFootMode::Swim
                    | OnFootMode::Ladder
                    | OnFootMode::Parkour
                    | OnFootMode::Scenario
                    | OnFootMode::CrouchTransition
            ) || self.reload.holding();
            if vehicle_busy || downed || mode_busy {
                return;
            }
            let ordered_combat = self.melee_swing.is_active()
                || self.aim.is_some()
                || self.gunfire.holding_posture(now)
                || slot.flags & (pflag::MELEE | pflag::AIM) != 0
                || (!combat::is_unarmed(slot.weapon_hash) && self.held != slot.weapon_hash);
            let fleeing = asks(Native::IsPedFleeing, id);
            let in_combat = !ordered_combat
                && now - self.obedience_clear_ms >= combat::OBEDIENCE_CLEAR_COOLDOWN_MS
                && call(Native::IsPedInCombat, Args::new().entity(id).entity([0, 0])).is_some_and(|r| r[0] as u8 != 0);
            if combat::stand_in_disobeys(fleeing, in_combat, ordered_combat, vehicle_busy, downed) {
                call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                lock_stand_in_obedience(id);
                self.obedience_ms = now;
                self.obedience_clear_ms = now;
                self.on_tasks_cleared();
                self.jump.reset();
                self.anim.reset();
                log!("{}: stand-in started to {} on its own; stopped and locked obedient again", self.name, if fleeing { "flee" } else { "fight" });
            }
        }
    }

    /// Dynamically keeps the stand-in in the local player's friendly relationship group
    /// (`my_rel_group`) so pressing Enter near a teammate's vehicle never triggers a carjack,
    /// switching to `STAND_IN_REL_GROUP_CRIMINAL` ONLY for close (`<= 7.0 m`) on-foot melee.
    unsafe fn sync_rel_group(&mut self, id: Entity, slot: &RemotePlayerSlot, ctx: &AvatarCtx) {
        let in_vehicle_flag = slot.flags & pflag::IN_VEHICLE != 0 && slot.vehicle_net_id != 0;
        let on_deck_flag = self.on_deck || (slot.flags & pflag::ON_DECK != 0);
        let downed = walk::remote_is_downed(slot.flags, slot.revive);
        let me_on_foot = ctx.my_vehicle.is_none() && !ctx.me_entering_veh;
        let potential_melee = ctx.combat_on
            && me_on_foot
            && !in_vehicle_flag
            && self.riding.is_none()
            && !self.boarding.is_active()
            && !on_deck_flag
            && !downed
            && matches!(ctx.my_class, WeaponClass::Unarmed | WeaponClass::Melee);
        // SAFETY: script thread.
        unsafe {
            let (stand_in_on_foot, dist_m) = if potential_melee {
                let busy_veh = asks(Native::IsPedGettingIntoAVehicle, id)
                    || call(Native::IsPedInAnyVehicle, Args::new().entity(id).flag(false).flag(false).flag(false))
                        .is_some_and(|r| r[0] as u8 != 0);
                (!busy_veh, coords(id).zip(ctx.local_pos).map(|(a, b)| walk::far(a, b)))
            } else {
                (false, None)
            };
            // A fight is on only when the local player swings (or fought lately) or this stand-in's player swings.
            let engaged = ctx.me_melee_engaged || self.melee_swing.is_active() || slot.flags & pflag::MELEE != 0;
            let want_hostile = combat::want_hostile_melee_rel_group(
                ctx.combat_on,
                me_on_foot,
                stand_in_on_foot,
                dist_m,
                ctx.my_class,
                engaged,
            );
            let target_group = if want_hostile {
                Some(combat::STAND_IN_REL_GROUP_CRIMINAL)
            } else {
                ctx.my_rel_group
            };
            if let Some(grp) = target_group
                && self.rel_group != Some(grp)
            {
                call(Native::SetPedRelationshipGroupHash, Args::new().entity(id).cell(u64::from(grp)));
                self.rel_group = Some(grp);
            }
        }
    }

    /// Locks ONLY front-left driver door `0` (`lock_status = 2`) in two anti-jacking cases:
    /// 1. This stand-in claims or sits in `DRIVER_SEAT` (`-1`), leaving passenger doors `1..3`
    ///    unlocked so the local player naturally boards a passenger door;
    /// 2. The local player drives (`DRIVER_SEAT`) while this stand-in is actively boarding a
    ///    passenger seat (`eff_seat >= 0`), forcing `TASK_ENTER_VEHICLE` to walk straight around
    ///    to passenger door `1` instead of opening/jacking the local player's driver door.
    ///
    /// Immediately restores `lock_status = 1` once seated or vacated.
    unsafe fn sync_driver_door_lock(&mut self, id: Entity, slot: &RemotePlayerSlot, now: f64, ctx: &AvatarCtx) {
        // SAFETY: script thread; verified 4-cell SET_VEHICLE_INDIVIDUAL_DOORS_LOCKED(veh, door_id, lock_status).
        unsafe {
            let mut want_lock_vid: Option<Entity> = None;
            if ctx.vehicles_on && slot.flags & pflag::IN_VEHICLE != 0 && slot.vehicle_net_id != 0 {
                let eff_seat = self
                    .seat_remap
                    .filter(|(n, w, _)| *n == slot.vehicle_net_id && *w == slot.seat)
                    .map_or(slot.seat, |(_, _, e)| e);
                if let Some(vid) = ctx.vehicles.bound(slot.vehicle_net_id).filter(|v| exists(*v)) {
                    let driver_occ = call(
                        Native::GetPedInVehicleSeat,
                        Args::new().entity(vid).int(i32::from(coop_proto::DRIVER_SEAT)),
                    )
                    .and_then(entity_of);
                    let teammate_driving = driver_occ != Some(ctx.me) && (eff_seat == coop_proto::DRIVER_SEAT || driver_occ == Some(id));
                    let boarding_my_car_as_passenger = driver_occ == Some(ctx.me)
                        && eff_seat >= 0
                        && self.boarding.seated_in().is_none()
                        && self.riding != Some(slot.vehicle_net_id);
                    if teammate_driving || boarding_my_car_as_passenger {
                        want_lock_vid = Some(vid);
                    }
                }
            }
            if self.driver_locked_veh != want_lock_vid {
                self.release_driver_door_lock(ctx.other_driver_locked);
                if let Some(vid) = want_lock_vid {
                    call(Native::SetVehicleIndividualDoorsLocked, Args::new().entity(vid).int(0).int(2));
                    self.driver_locked_veh = Some(vid);
                    self.driver_lock_ms = now;
                }
            } else if let Some(vid) = want_lock_vid
                && now - self.driver_lock_ms >= 500.0
            {
                call(Native::SetVehicleIndividualDoorsLocked, Args::new().entity(vid).int(0).int(2));
                self.driver_lock_ms = now;
            }
        }
    }

    /// Phase 2/3 for a stand-in that is here: its health buffer and hits,
    /// its seat, its weapon and shots, then (unless a hit reaction or a
    /// ragdoll plays) walking or aiming with its player.
    unsafe fn act(&mut self, id: Entity, slot: &RemotePlayerSlot, now: f64, tune: &Tune, ctx: &AvatarCtx) {
        unsafe {
            self.sync_rel_group(id, slot, ctx);
            self.sync_driver_door_lock(id, slot, now, ctx);

            // Single source of truth for post-vehicle-exit grace (active regardless of combat_on):
            // refreshes while seated, boarding, exiting, or on a moving deck so the full 1800 ms
            // window protects invulnerability, warp limits, stuck recovery, and curb assist.
            if self.on_deck
                || self.riding.is_some()
                || self.boarding.is_active()
                || (slot.flags & (pflag::ON_DECK | pflag::IN_VEHICLE) != 0)
            {
                self.stuck.pause_for_vehicle_exit(now);
            }

            // MLO/interior portal sync: keep stand-ins visible when walking into buildings.
            self.sync_interior(id, slot, now, ctx);

            if ctx.combat_on {
                if !self.fight(id, slot, now, ctx) {
                    return;
                }
            } else if self.fightable == Some(true) {
                call(Native::SetEntityInvincible, Args::new().entity(id).flag(true));
                call(Native::SetPedCanRagdoll, Args::new().entity(id).flag(false));
                self.fightable = Some(false);
            }

            // Seated or boarding: any swing in progress ends here (the vehicle paths below
            // return before the melee step, which would otherwise keep it alive).
            if (slot.flags & pflag::IN_VEHICLE != 0 || self.riding.is_some() || self.boarding.is_active()) && self.melee_swing.is_active() {
                self.melee_swing.reset();
            }

            // Animated vehicle boarding & exit for shared cars, bikes, boats, and aircraft.
            let in_vehicle = slot.flags & pflag::IN_VEHICLE != 0 && slot.vehicle_net_id != 0;
            if ctx.vehicles_on {
                // Fast path while cruising in the already-confirmed target seat.
                let eff_seat = self
                    .seat_remap
                    .filter(|(n, w, _)| *n == slot.vehicle_net_id && *w == slot.seat)
                    .map_or(slot.seat, |(_, _, e)| e);
                if in_vehicle
                    && self.boarding.seated_in() == Some((slot.vehicle_net_id, eff_seat))
                    && self.riding == Some(slot.vehicle_net_id)
                    && now - self.seat_ms < crate::vehicle::SEAT_CHECK_MS
                {
                    self.driveby(id, slot, now, ctx);
                    return;
                }
                let in_any_vehicle = call(
                    Native::IsPedInAnyVehicle,
                    Args::new().entity(id).flag(false).flag(false).flag(false),
                )
                .is_some_and(|r| r[0] as u8 != 0);

                if in_vehicle
                    || in_any_vehicle
                    || self.riding.is_some()
                    || self.boarding.is_active()
                    || asks(Native::IsPedGettingIntoAVehicle, id)
                {
                    if in_vehicle {
                        self.seat_ms = now;
                    }
                    let here_ped = coords(id);
                    let bound_vid = if in_vehicle {
                        ctx.vehicles.bound(slot.vehicle_net_id).filter(|v| exists(*v))
                    } else {
                        None
                    };
                    let cur_vid = if in_any_vehicle {
                        call(Native::GetVehiclePedIsUsing, Args::new().entity(id).flag(false))
                            .and_then(entity_of)
                            .filter(|v| exists(*v))
                            .or_else(|| self.riding.and_then(|nid| ctx.vehicles.bound(nid)).filter(|v| exists(*v)))
                    } else {
                        self.riding.and_then(|nid| ctx.vehicles.bound(nid)).filter(|v| exists(*v))
                    };
                    // Never a jack: when the reported seat holds the local player or another
                    // teammate here, the stand-in takes the first free passenger seat instead.
                    let seat = match bound_vid {
                        Some(vid) => {
                            let max = call(Native::GetVehicleMaxNumberOfPassengers, Args::new().entity(vid))
                                .map_or(3, |r| r[0] as i32)
                                .clamp(0, crate::vehicle::MAX_PASSENGER_SEATS);
                            // The local player no longer riding this vehicle (out, or on the way
                            // out) does not hold its wheel: the teammate who reports the driver
                            // seat gets it at once, never a stale remap to a passenger seat.
                            let me_left = ctx.my_vehicle != Some(vid);
                            let holder = |s: i8| match call(Native::GetPedInVehicleSeat, Args::new().entity(vid).int(i32::from(s))).and_then(entity_of) {
                                None => crate::vehicle::SeatHolder::Empty,
                                Some(p) if p == ctx.me && s == crate::vehicle::DRIVER_SEAT_INDEX && me_left => crate::vehicle::SeatHolder::Empty,
                                Some(p) if p == id => crate::vehicle::SeatHolder::Itself,
                                Some(p) if ctx.protected.contains(&p) => crate::vehicle::SeatHolder::Teammate,
                                Some(_) => crate::vehicle::SeatHolder::Other,
                            };
                            let picked = crate::vehicle::stand_in_seat(slot.seat, holder, max);
                            let remap = picked.filter(|s| *s != slot.seat).map(|s| (slot.vehicle_net_id, slot.seat, s));
                            if remap != self.seat_remap {
                                if let Some((n, w, e)) = remap {
                                    log!("{}: seat {w} of vehicle #{n} holds a teammate here; taking free seat {e} (never a jack)", self.name);
                                } else if picked.is_none() {
                                    log!("{}: no free seat in vehicle #{} without pulling a teammate out; waiting on foot", self.name, slot.vehicle_net_id);
                                }
                                self.seat_remap = remap;
                            }
                            picked
                        }
                        None => Some(slot.seat),
                    };
                    let want_in = in_vehicle && seat.is_some();
                    let seat = seat.unwrap_or(slot.seat);
                    let ref_vid = bound_vid.or(cur_vid);
                    let veh_pos = ref_vid.and_then(|v| coords(v));
                    let dist_to_vehicle = here_ped.zip(veh_pos).map(|(p, v)| walk::far(p, v));
                    let entity_veh_speed = ref_vid
                        .and_then(|v| velocity_of(v))
                        .map_or(0.0, |v| (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt());
                    // A proxy still frozen by its collision gate reads 0 m/s: the wire speed of the
                    // vehicle (else its occupant's own) says how fast it really goes.
                    let wire_veh_speed = if slot.vehicle_net_id == 0 {
                        0.0
                    } else {
                        ctx.vehicle_slots
                            .iter()
                            .find(|v| v.active != 0 && v.net_id == slot.vehicle_net_id)
                            .map_or_else(|| slot.vel[0].hypot(slot.vel[1]), |v| (v.vel[0] * v.vel[0] + v.vel[1] * v.vel[1] + v.vel[2] * v.vel[2]).sqrt())
                    };
                    let vehicle_speed = entity_veh_speed.max(if wire_veh_speed.is_finite() { wire_veh_speed } else { 0.0 });
                    let in_target_seat = bound_vid.is_some_and(|vid| {
                        call(Native::GetPedInVehicleSeat, Args::new().entity(vid).int(i32::from(seat)))
                            .and_then(entity_of)
                            == Some(id)
                    });
                    let getting_in = asks(Native::IsPedGettingIntoAVehicle, id);
                    let gap_to_slot = here_ped.map_or(0.0, |p| walk::far(p, slot.pos));

                    let obs = walk::BoardingObs {
                        want_in_vehicle: want_in,
                        vehicle_net_id: slot.vehicle_net_id,
                        seat,
                        vehicle_present: bound_vid.is_some(),
                        in_target_seat,
                        getting_in,
                        in_any_vehicle,
                        dist_to_vehicle,
                        vehicle_speed,
                        gap_to_slot,
                        is_boat: ctx.vehicles.kind_of_net(slot.vehicle_net_id) == Some(coop_proto::VehicleKind::Boat),
                        swimming: asks(Native::IsPedSwimming, id),
                    };
                    match self.boarding.step(obs, now) {
                        walk::BoardingStep::OnFoot => {}
                        walk::BoardingStep::WaitVehicleMissing => {
                            if here_ped.is_some_and(|h| walk::far(h, slot.pos) > 3.0) {
                                place(id, slot.pos, slot.heading);
                                self.forget_orders();
                            }
                            return;
                        }
                        walk::BoardingStep::StartEnter { net_id, seat, move_blend } => {
                            if let Some(vid) = bound_vid {
                                let occupant = call(Native::GetPedInVehicleSeat, Args::new().entity(vid).int(i32::from(seat)))
                                    .and_then(entity_of);
                                if occupant.is_none_or(|occ| occ == id || !ctx.protected.contains(&occ)) {
                                    // If the local player drives a car/aircraft/boat while the stand-in boards a
                                    // passenger seat, lock driver door 0 right before TaskEnterVehicle so AI
                                    // walks around to passenger door 1 and never attempts to pull the player out.
                                    // Never lock door 0 on motorcycles (bikes share entry mount geometry).
                                    let veh_kind = ctx.vehicles.kind_of_net(net_id);
                                    if seat >= 0
                                        && veh_kind != Some(coop_proto::VehicleKind::Bike)
                                        && call(
                                            Native::GetPedInVehicleSeat,
                                            Args::new().entity(vid).int(i32::from(coop_proto::DRIVER_SEAT)),
                                        )
                                        .and_then(entity_of)
                                            == Some(ctx.me)
                                    {
                                        call(Native::SetVehicleIndividualDoorsLocked, Args::new().entity(vid).int(0).int(2));
                                        self.driver_locked_veh = Some(vid);
                                        self.driver_lock_ms = now;
                                    }
                                    if self.walker.is_standing() || asks(Native::IsPedDucking, id) {
                                        call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                                        self.on_tasks_cleared();
                                    }
                                    // Verified 8-cell TASK_ENTER_VEHICLE(ped, veh, timeout_ms, seat, speed, flags).
                                    call(
                                        Native::TaskEnterVehicle,
                                        Args::new()
                                            .entity(id)
                                            .entity(vid)
                                            .int(walk::BOARD_TASK_TIMEOUT_MS)
                                            .int(i32::from(seat))
                                            .float(move_blend)
                                            .int(1),
                                    );
                                    log!("{}: boarding shared vehicle #{net_id} (seat {seat}, blend {move_blend:.1})", self.name);
                                }
                            }
                            self.on_tasks_cleared();
                            self.stance.reset();
                            self.jump.reset();
                            self.aim = None;
                            return;
                        }
                        walk::BoardingStep::Entering { .. } => {
                            // Prevent gently moving ground proxy hull from bumping a boarding ped away from the door.
                            if getting_in
                                && vehicle_speed > 0.5
                                && let (Some(vid), Some(p), Some(vp)) = (bound_vid, here_ped, veh_pos)
                                && p[2] - vp[2] < 0.35
                            {
                                call(Native::SetEntityNoCollisionEntity, Args::new().entity(id).entity(vid).flag(true));
                            }
                            self.forget_orders();
                            return;
                        }
                        walk::BoardingStep::SeatImmediate { net_id, seat } => {
                            if ctx.vehicles.seat(id, net_id, seat, ctx.protected, now) && self.riding != Some(net_id) {
                                log!("{}: seated in shared vehicle #{net_id} (seat {seat}, direct)", self.name);
                                self.riding = Some(net_id);
                                self.forget_orders();
                                self.stance.reset();
                                self.aim = None;
                            }
                            self.driveby(id, slot, now, ctx);
                            return;
                        }
                        walk::BoardingStep::Seated { net_id, seat, newly_seated } => {
                            if newly_seated || self.riding != Some(net_id) {
                                call(Native::SetPedCanBeKnockedOffVehicle, Args::new().entity(id).int(1));
                                log!("{}: seated in shared vehicle #{net_id} (seat {seat})", self.name);
                                self.riding = Some(net_id);
                                self.forget_orders();
                                self.stance.reset();
                                self.aim = None;
                            }
                            self.driveby(id, slot, now, ctx);
                            return;
                        }
                        walk::BoardingStep::StartShuffle { net_id, seat } => {
                            let veh_kind = ctx.vehicles.kind_of_net(net_id);
                            if veh_kind == Some(coop_proto::VehicleKind::Bike) {
                                if ctx.vehicles.seat(id, net_id, seat, ctx.protected, now) {
                                    self.riding = Some(net_id);
                                    self.forget_orders();
                                    self.stance.reset();
                                    self.aim = None;
                                }
                            } else if let Some(vid) = bound_vid {
                                let occupant = call(Native::GetPedInVehicleSeat, Args::new().entity(vid).int(i32::from(seat)))
                                    .and_then(entity_of);
                                if occupant.is_none_or(|occ| occ == id || !ctx.protected.contains(&occ)) {
                                    // Verified 5-cell TASK_SHUFFLE_TO_NEXT_VEHICLE_SEAT(ped, veh, target_seat).
                                    call(
                                        Native::TaskShuffleToNextVehicleSeat,
                                        Args::new().entity(id).entity(vid).int(i32::from(seat)),
                                    );
                                    self.diag_delta.seat_shuffles = self.diag_delta.seat_shuffles.saturating_add(1);
                                    log!("{}: shuffling inside shared vehicle #{net_id} -> seat {seat}", self.name);
                                }
                                self.riding = Some(net_id);
                                self.forget_orders();
                                self.stance.reset();
                                self.aim = None;
                            }
                            self.driveby(id, slot, now, ctx);
                            return;
                        }
                        walk::BoardingStep::Shuffling { net_id, .. } => {
                            self.riding = Some(net_id);
                            self.forget_orders();
                            self.driveby(id, slot, now, ctx);
                            return;
                        }
                        walk::BoardingStep::StartExit { leave_flags } => {
                            self.riding = None;
                            self.driveby_ctrl.reset();
                            self.stuck.pause_for_vehicle_exit(now);
                            self.jump.note_vehicle_exit(now, slot.flags & pflag::JUMPING != 0);
                            if let Some(vid) = cur_vid {
                                // Verified 9-cell TASK_LEAVE_VEHICLE(ped, veh, flags, [0, 0], 0, 0) in 1.0.2.1.
                                call(
                                    Native::TaskLeaveVehicle,
                                    Args::new()
                                        .entity(id)
                                        .entity(vid)
                                        .int(leave_flags)
                                        .entity([0, 0])
                                        .cell(0)
                                        .int(0),
                                );
                                self.forget_orders();
                                self.stance.reset();
                                self.aim = None;
                                return;
                            }
                            if in_any_vehicle {
                                place(id, slot.pos, slot.heading);
                            }
                            call(Native::SetPedCanBeKnockedOffVehicle, Args::new().entity(id).int(0));
                            self.boarding.reset();
                            self.forget_orders();
                        }
                        walk::BoardingStep::Exiting => {
                            self.stuck.pause_for_vehicle_exit(now);
                            self.jump.observe_remote(slot.flags & pflag::JUMPING != 0);
                            self.forget_orders();
                            return;
                        }
                        walk::BoardingStep::FinishExit { warp_out, cancel_entry } => {
                            self.riding = None;
                            self.driveby_ctrl.reset();
                            self.stuck.pause_for_vehicle_exit(now);
                            if warp_out && in_any_vehicle {
                                place(id, slot.pos, slot.heading);
                            } else if cancel_entry {
                                call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                            }
                            call(Native::SetPedCanBeKnockedOffVehicle, Args::new().entity(id).int(0));
                            self.on_tasks_cleared();
                            self.stance.reset();
                            self.jump.note_vehicle_exit(now, slot.flags & pflag::JUMPING != 0);
                            if !warp_out && !cancel_entry {
                                return;
                            }
                        }
                    }
                }
            } else if self.riding.take().is_some() {
                self.driveby_ctrl.reset();
                self.boarding.reset();
                self.stuck.pause_for_vehicle_exit(now);
                self.jump.note_vehicle_exit(now, slot.flags & pflag::JUMPING != 0);
                if call(Native::IsPedInAnyVehicle, Args::new().entity(id).flag(false).flag(false).flag(false)).is_some_and(|r| r[0] as u8 != 0) {
                    place(id, slot.pos, slot.heading);
                }
                call(Native::SetPedCanBeKnockedOffVehicle, Args::new().entity(id).int(0));
                self.forget_orders();
            }

            if ctx.combat_on {
                crash::push(now as u32, phase::WEAPONS, u64::from(slot.weapon_hash), u64::from(self.player_id));
                self.gunfire.observe_at(slot.shots, now);
                if ctx.allow_mutations {
                    self.arm(id, slot, now, ctx);
                }
                self.fire(id, slot, now, ctx);
                if ctx.allow_mutations && hands_off(MIRROR_RELOAD) && (!anim_v2_on() || self.on_deck) {
                    self.mirror_reload(id, slot, false, false, now);
                }
            }

            // Standing-on-deck relative sync, BEFORE any ragdoll/hit early return: keep remote
            // stand-ins glued to moving, turning shared boats/trucks using the local vehicle's
            // current-frame transform (a ragdolled stand-in used to stop updating and fall
            // off the stern, then warp back in a loop).
            let want_on_deck = ctx.vehicles_on
                && slot.flags & pflag::ON_DECK != 0
                && slot.flags & pflag::IN_VEHICLE == 0
                && slot.vehicle_net_id != 0;
            let deck_vid = if want_on_deck {
                ctx.vehicles.bound(slot.vehicle_net_id).filter(|v| exists(*v))
            } else {
                None
            };
            let deck_live = if want_on_deck {
                ctx.vehicles.live_transform(slot.vehicle_net_id)
            } else {
                None
            };
            if let Some((veh_pos, veh_h, veh_vel)) = deck_live {
                if !self.on_deck {
                    self.on_deck = true;
                    self.last_actuation = PlaybackActuation::default();
                    log!("{}: standing on vehicle #{} deck (ragdoll & hull collision held off while there)", self.name, slot.vehicle_net_id);
                }
                // Bilateral per-frame no-collision (`thisFrameOnly = true`) so the pinned stand-in
                // capsule never rams or torques the boat hull collider during turns/waves, and
                // normal solid collision automatically restores the instant ON_DECK clears.
                let mut veh_rot: Option<Vec3> = None;
                if let Some(vid) = deck_vid {
                    call(Native::SetEntityNoCollisionEntity, Args::new().entity(id).entity(vid).flag(true));
                    call(Native::SetEntityNoCollisionEntity, Args::new().entity(vid).entity(id).flag(true));
                    veh_rot = call(Native::GetEntityRotation, Args::new().entity(vid).int(2))
                        .map(vector_of)
                        .filter(|r| r.iter().all(|c| c.is_finite()));
                }
                // Wave slaps never ragdoll-eject a deck passenger.
                call(Native::SetPedCanRagdoll, Args::new().entity(id).flag(false));
                let has_local_off = slot.deck_offset != [0.0; 3] && slot.deck_offset.iter().all(|c| c.is_finite());
                let deck_pos = if has_local_off {
                    match veh_rot {
                        Some(rot) => walk::deck_local_to_world_3d(veh_pos, rot, slot.deck_offset),
                        None => walk::deck_local_to_world(veh_pos, veh_h, slot.deck_offset),
                    }
                } else if let Some(vs) = ctx.vehicle_slots.iter().find(|v| v.active != 0 && v.net_id == slot.vehicle_net_id) {
                    let local_off = walk::world_to_deck_local(slot.pos, vs.pos, vs.rot[2]);
                    match veh_rot {
                        Some(rot) => walk::deck_local_to_world_3d(veh_pos, rot, local_off),
                        None => walk::deck_local_to_world(veh_pos, veh_h, local_off),
                    }
                } else {
                    slot.pos
                };
                let fell = asks(Native::IsPedSwimming, id) || asks(Native::IsPedRagdoll, id) || asks(Native::IsPedFalling, id);
                if fell && now - self.deck_recover_ms >= 750.0 {
                    self.deck_recover_ms = now;
                    call(Native::ClearPedTasksImmediately, Args::new().entity(id).flag(false).flag(true));
                    lock_stand_in_obedience(id);
                    self.obedience_ms = now;
                    place(id, deck_pos, slot.heading);
                    call(Native::SetEntityVelocity, Args::new().entity(id).vector(veh_vel));
                    self.on_tasks_cleared();
                    self.stance.reset();
                    self.jump.reset();
                    return;
                }
                let speed = veh_vel[0].hypot(veh_vel[1]);
                if let Some(target) = walk::deck_lock_pos(coords(id), deck_pos, speed) {
                    put_keep_tasks(id, target);
                    call(Native::SetEntityVelocity, Args::new().entity(id).vector(veh_vel));
                    call(Native::SetPedDesiredHeading, Args::new().entity(id).float(slot.heading));
                    self.stuck.reset();
                    self.forget_orders();
                    if ctx.combat_on && !self.was_dead && !walk::remote_is_downed(slot.flags, slot.revive) {
                        let _ = self.melee_swing(id, slot, now, ctx);
                    }
                    return;
                }
                if self.impact_hold.holding(now, slot.flags & pflag::RAGDOLL != 0) || asks(Native::IsPedGettingUp, id) {
                    return;
                }
                let mut deck_slot = *slot;
                deck_slot.pos = deck_pos;
                if deck_slot.flags & pflag::CROUCH == 0 {
                    self.sync_clipset(id, &deck_slot, !self.was_dead);
                }
                let holding_melee = if ctx.combat_on && !self.was_dead && !walk::remote_is_downed(deck_slot.flags, deck_slot.revive) {
                    self.melee_swing(id, &deck_slot, now, ctx)
                } else {
                    false
                };
                if !holding_melee && let Some(here) = coords(id) {
                    let gate = TaskGate {
                        present: true,
                        dead: asks(Native::IsEntityDead, id),
                        in_vehicle: false,
                        ragdoll: asks(Native::IsPedRagdoll, id),
                        getting_up: asks(Native::IsPedGettingUp, id),
                        jumping: asks(Native::IsPedJumping, id),
                        falling: asks(Native::IsPedFalling, id),
                        climbing: false,
                        climbing_ladder: false,
                        vaulting: false,
                        swimming: false,
                    };
                    let gap = walk::far(here, deck_slot.pos);
                    let want_crouch = !self.was_dead
                        && !walk::remote_is_downed(deck_slot.flags, deck_slot.revive)
                        && ((deck_slot.flags & pflag::CROUCH != 0) || ctx.reviving_target.is_some());
                    let live_stance = rt::ped_loco_stance(id);
                    let prev_orders = ped_anim::OrderSnapshot {
                        standing: self.walker.is_standing(),
                        walking: self.walker.is_walking(),
                        swimming: self.swim_walker.is_active(),
                    };
                    if self.crouch.wants_exclusive(want_crouch, live_stance, gate.allows_crouch(), now) {
                        self.run_crouch_transition(id, want_crouch, live_stance, gate, prev_orders, now);
                    } else if (deck_slot.flags & pflag::JUMPING != 0) || self.jump.is_holding(now) || gate.jumping {
                        self.run_jump_mode(id, &deck_slot, here, gap, gate, prev_orders, now, tune);
                    } else {
                        self.jump.observe_remote(deck_slot.flags & pflag::JUMPING != 0);
                        self.drive_locomotion(id, &deck_slot, here, gap, gate, now, tune, ctx.reviving_target, ctx.local_pos, true);
                    }
                }
                return;
            }
            if self.on_deck {
                self.on_deck = false;
                self.stuck.pause_for_vehicle_exit(now);
                self.jump.note_vehicle_exit(now, slot.flags & pflag::JUMPING != 0);
                call(Native::SetPedCanRagdoll, Args::new().entity(id).flag(ctx.combat_on));
            }

            // Synchronize non-crouch movement clipsets (Beta.1 fallback path; Beta.2 applies
            // clipsets once per tick right after `self.anim.step` and `clear_clipset`).
            let want_in = slot.flags & pflag::IN_VEHICLE != 0 || self.riding.is_some() || self.boarding.is_active();
            if !anim_v2_on() && slot.flags & pflag::CROUCH == 0 {
                self.sync_clipset(id, slot, !want_in && !self.was_dead);
            }
            let want_action_mode = ctx.combat_on
                && !want_in
                && !self.was_dead
                && !walk::remote_is_downed(slot.flags, slot.revive)
                && (slot.move_sub & mflag::ACTION_MODE != 0
                    || is_gun(self.held)
                    || is_gun(slot.weapon_hash)
                    || slot.flags & (pflag::AIM | pflag::MELEE) != 0
                    || self.gunfire.holding_posture(now));
            if want_action_mode != self.action_mode {
                call(Native::SetPedUsingActionMode, Args::new().entity(id).flag(want_action_mode).int(-1));
                self.action_mode = want_action_mode;
            }

            // Unified Layer-1 single-owner on-foot state machine: exactly one mode owns
            // primary ped tasks this tick so aim, ladder, climb, swim, melee, scenario,
            // jump, crouch transition, and locomotion never fight or cancel each other.
            if !protagonist::is_playable_pos(slot.pos) {
                // Remote player is briefly in an off-map holding area or underground
                // during a character switch/load: hold the stand-in in place instead of
                // dragging it 277 m under the map.
                self.large_gap.reset();
                return;
            }
            let Some(here) = coords(id) else { return };
            let gap = walk::far(here, slot.pos);
            let veh_grace = self.stuck.vehicle_grace_active(now);
            if walk::suppress_large_gap_during_veh_grace(gap, veh_grace) {
                self.large_gap.reset();
            } else {
                match self.large_gap.step(gap, now) {
                    walk::LargeGapAction::None => {}
                    walk::LargeGapAction::Teleport => {
                        log!("{}: teleported {gap:.1} m in place (attempt {})", self.name, self.large_gap.attempts());
                        call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                        teleport_ped(id, slot.pos, slot.heading);
                        call(Native::SetEntityVelocity, Args::new().entity(id).vector([0.0, 0.0, 0.0]));
                        lock_stand_in_obedience(id);
                        self.obedience_ms = now;
                        self.health_delta.ped_warps = self.health_delta.ped_warps.saturating_add(1);
                        self.health_delta.note_gap(gap);
                        self.stuck.note_relocate(now);
                        self.on_tasks_cleared();
                        self.stance.reset();
                        self.jump.reset();
                        self.anim.reset();
                        self.layered_clipset = 0;
                        self.last_guard = NativeGuardDecision::default();
                        self.last_actuation = PlaybackActuation::default();
                        self.scenario.reset();
                        self.aim = None;
                        self.melee_swing.reset();
                        return;
                    }
                    walk::LargeGapAction::Hold => return,
                    walk::LargeGapAction::Recreate => {
                        log!("{}: in-place teleport stuck at {gap:.1} m after retries; recreating stand-in", self.name);
                        self.health_delta.recreate_tp = self.health_delta.recreate_tp.saturating_add(1);
                        self.health_delta.note_gap(gap);
                        self.remove();
                        return;
                    }
                }
            }
            let warp_m = walk::effective_warp_limit(tune.warp_m, self.stuck.paused(now), veh_grace);
            let relocate_downed = self.was_dead || walk::remote_is_downed(slot.flags, slot.revive);
            let suppress_relocate = walk::should_suppress_standin_relocate(
                relocate_downed,
                asks(Native::IsPedRagdoll, id),
                asks(Native::IsPedGettingUp, id),
                gap,
            );
            if gap > warp_m && !suppress_relocate {
                if gap <= walk::SOFT_CONVERGE_MAX_GAP_M && !self.was_dead {
                    // Inside build 1.0.2.1's <= 20 m task-preserving radius (`keep_tasks = true`):
                    // relocate without calling ClearPedTasksImmediately, and invalidate cached
                    // locomotion/swim orders so the next tick plans from the new position.
                    put_keep_tasks(id, slot.pos);
                    call(Native::SetEntityHeading, Args::new().entity(id).float(slot.heading));
                    self.forget_orders();
                } else {
                    teleport_ped(id, slot.pos, slot.heading);
                    self.on_tasks_cleared();
                    self.stance.reset();
                    self.jump.reset();
                    self.anim.reset();
                    self.layered_clipset = 0;
                    self.last_guard = NativeGuardDecision::default();
                    self.last_actuation = PlaybackActuation::default();
                }
                self.stuck.note_relocate(now);
                self.health_delta.ped_warps = self.health_delta.ped_warps.saturating_add(1);
                self.health_delta.note_gap(gap);
                return;
            }

            let climbing_ladder = asks(Native::IsPedClimbingLadder, id);
            let guard = walk::MoveGuard {
                dead: asks(Native::IsEntityDead, id),
                in_vehicle: call(Native::IsPedInAnyVehicle, Args::new().entity(id).flag(false).flag(false).flag(false))
                    .is_some_and(|r| r[0] as u8 != 0),
                ragdoll: asks(Native::IsPedRagdoll, id),
                getting_up: asks(Native::IsPedGettingUp, id),
                jumping: asks(Native::IsPedJumping, id),
                falling: asks(Native::IsPedFalling, id),
                climbing: asks(Native::IsPedClimbing, id),
                climbing_ladder,
                vaulting: asks(Native::IsPedVaulting, id),
                swimming: asks(Native::IsPedSwimming, id) || asks(Native::IsPedSwimmingUnderWater, id),
            };
            let gate = TaskGate::from_guard(true, guard);
            let posture_hold = self.gunfire.holding_posture(now);
            let aim_armed_ready = is_gun(self.held) || ((slot.flags & pflag::AIM != 0 || posture_hold) && is_gun(slot.weapon_hash));
            let impact_held = self.impact_hold.holding(now, slot.flags & pflag::RAGDOLL != 0);
            let downed = walk::remote_is_downed(slot.flags, slot.revive);
            // Brief post-detach settle hold so CTaskExitVehicle's finishing door-step / roll animation
            // completes natively before locomotion, crouch, or jump tasks replace it.
            if !want_in
                && !self.was_dead
                && !downed
                && !guard.dead
                && !guard.ragdoll
                && !guard.getting_up
                && self.boarding.exit_settle_holding(now)
            {
                self.jump.observe_remote(slot.flags & pflag::JUMPING != 0);
                self.stance.observe_approach(slot.flags, slot.pos, now);
                return;
            }
            let want_crouch = !want_in
                && !self.was_dead
                && !downed
                && ((slot.flags & pflag::CROUCH != 0) || ctx.reviving_target.is_some());
            let live_stance = rt::ped_loco_stance(id);
            let crouch_transition = self.crouch.wants_exclusive(want_crouch, live_stance, gate.allows_crouch() && !self.on_deck, now);
            let standin_reloading = asks(Native::IsPedReloading, id) || self.standin_sig.contains(task_mirror::TASK_RELOAD);
            let reloading = self.reload.holding() || standin_reloading;
            let remote_speed = slot.vel[0].hypot(slot.vel[1]).max(slot.move_speed);
            let wire_anim = if anim_v2_on() {
                ctx.remote_anim
                    .and_then(|t| find_remote_anim_slot(t, slot.player_id))
                    .and_then(|s| remote_ipc_slot_to_snapshot(s).map(|snap| (s.seq, s.transit_ms, snap)))
            } else {
                None
            };
            let source = match &wire_anim {
                Some((seq, transit_ms, snap)) => RemoteAnimSource::WireSnapshot {
                    pkt_num: Some(*seq),
                    est_one_way_ms: *transit_ms,
                    snapshot: snap,
                },
                None => RemoteAnimSource::Beta1Fallback {
                    slot_time_ms: slot.time_ms,
                    est_one_way_ms: slot.age_ms.min(u32::from(u16::MAX)) as u16,
                },
            };
            let layered = self.anim.step(
                anim_v2_on(),
                now,
                &LayeredStepInput {
                    on_foot: OnFootInput {
                        flags: slot.flags,
                        move_sub: slot.move_sub,
                        downed,
                        ragdoll_or_getting_up: guard.ragdoll || guard.getting_up,
                        impact_held,
                        on_deck: self.on_deck,
                        want_in_vehicle: want_in,
                        combat_on: ctx.combat_on,
                        climb_sync_on: climb_sync_on(),
                        melee_active: self.melee_swing.is_active(),
                        melee_in_range: !walk::melee_too_far(here, slot.pos),
                        aim_posture_hold: posture_hold,
                        aim_armed_ready,
                        aim_in_range: gap <= combat::AIM_GAP_M,
                        reloading,
                        scenario_active: self.scenario.active().is_some(),
                        guard,
                        climb_holding: self.stance.climb_holding(now),
                        jump_holding: self.jump.is_holding(now),
                        crouch_transition,
                    },
                    guard_in: NativeGuardInput {
                        mask: hands_off_mask(),
                        sender_flags: slot.flags,
                        sender_tasks: slot.tasks.as_slice(),
                        standin_tasks: self.standin_sig.as_slice(),
                        standin_reloading,
                        standin_swimming: guard.swimming,
                        standin_climbing: guard.climbing || guard.vaulting || guard.climbing_ladder,
                        standin_pos: here,
                        remote_pos: slot.pos,
                        remote_speed,
                        scenario_was_active: self.scenario.active().is_some() || self.activity_held,
                        reload_mirror_holding: self.reload.holding(),
                    },
                    source,
                    weapon_hash: slot.weapon_hash,
                    scenario_hash: slot.scenario_hash,
                    cached_crouch_clipset: rt::cached_crouch_clipset(),
                    remote_moving: remote_speed >= walk::STAND_SPEED,
                    remote_firing: self.gunfire.pending() > 0 || now < self.fire_hold_until_ms,
                    paused: slot.flags & pflag::PAUSED != 0,
                },
            );
            self.layered_clipset = layered.effective_clipset_hash;
            self.last_guard = layered.guard;
            self.last_actuation = layered.actuation;
            if anim_v2_on() && layered.actuation.reset_jump_dedup {
                self.jump.clear_wire_dedup();
            }
            if ctx.combat_on && ctx.allow_mutations && hands_off(MIRROR_RELOAD) && anim_v2_on() {
                self.mirror_reload(
                    id,
                    slot,
                    layered.actuation.trigger_reload,
                    layered.actuation.cancel_reload,
                    now,
                );
            }
            let want_crouch = match layered.actuation.want_crouch_override {
                Some(override_crouch) if anim_v2_on() && !want_in && !self.was_dead && !downed => {
                    override_crouch || ctx.reviving_target.is_some()
                }
                _ => want_crouch,
            };
            if anim_v2_on() && layered.actuation.clear_clipset && self.clipset.has_active() {
                call(Native::ResetPedMovementClipset, Args::new().entity(id));
                self.clipset.reset();
            }
            if !want_crouch || (anim_v2_on() && layered.actuation.effective_clipset_hash != 0) {
                self.sync_clipset(id, slot, !want_in && !self.was_dead);
            }
            let decision = layered.decision;

            // Capture active locomotion/swim order state BEFORE `forget_walk` wipes cached orders so
            // crouch, jump, climb/ladder, and swim-idle transitions accurately clear `TaskStandStill(-1)`
            // or active walks only when those tasks were actually running.
            let mut prev_orders = ped_anim::OrderSnapshot {
                standing: self.walker.is_standing(),
                walking: self.walker.is_walking(),
                swimming: self.swim_walker.is_active(),
            };
            if decision.pause_stuck {
                self.stuck.pause_for_action(now);
            }
            if decision.exit_scenario {
                if ped_anim::should_clear_scenario_on_exit(self.scenario.active().is_some(), self.activity_held) {
                    if !layered.abrupt_cancel_scenario {
                        call(Native::SetPedShouldPlayNormalScenarioExit, Args::new().entity(id));
                    }
                    call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                    self.on_tasks_cleared();
                    prev_orders = ped_anim::OrderSnapshot::default();
                }
                self.scenario.reset();
                self.activity_held = false;
            }
            if decision.clear_tasks_on_exit {
                if ped_anim::should_clear_aim_on_exit(self.aim.is_some(), now < self.fire_hold_until_ms) {
                    call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                    self.on_tasks_cleared();
                    prev_orders = ped_anim::OrderSnapshot::default();
                }
                self.aim = None;
            }
            if decision.forget_walk {
                self.forget_orders();
                if decision.mode != OnFootMode::Aim {
                    self.aim = None;
                }
            }
            if want_in {
                if self.melee_swing.is_active() {
                    self.melee_swing.reset();
                }
                self.melee_target = None;
                self.last_pick = None;
            }

            let near_vehicle = ctx
                .vehicle_slots
                .iter()
                .any(|v| v.active != 0 && v.pos.iter().all(|c| c.is_finite()) && walk::far(slot.pos, v.pos) < 6.5);

            if decision.mode != OnFootMode::Jump {
                self.jump.observe_remote_layered(
                    slot.flags & pflag::JUMPING != 0,
                    anim_v2_on() && self.last_actuation.jump_active_from_wire,
                );
            }
            if !matches!(decision.mode, OnFootMode::Ladder | OnFootMode::Parkour) {
                self.stance.observe_approach(slot.flags, slot.pos, now);
            }

            match decision.mode {
                OnFootMode::Downed | OnFootMode::Ragdoll => {}
                OnFootMode::Ladder | OnFootMode::Parkour => {
                    self.jump.note_climb_activity(now);
                    let allow_curb = walk::allow_curb_assist(near_vehicle, veh_grace)
                        && (prev_orders.walking || self.walker.is_walking())
                        && walk::curb_candidate(here, slot.pos)
                        && !self.near_any_vehicle(here, slot.pos, ctx);
                    if self.run_climb_mode(id, slot, here, gap, guard, near_vehicle, allow_curb, prev_orders, now) {
                        return;
                    }
                    // Stand-in is still farther than `CLIMB_ALIGN_MAX_M` from the ladder/wall:
                    // keep swimming or walking briskly toward the obstacle (never re-run climb this tick).
                    if guard.swimming || slot.flags & pflag::SWIMMING != 0 {
                        if let Some(facing) = heading(id) {
                            self.run_swim_mode(id, slot, here, facing, gap, prev_orders, now, tune);
                        }
                        return;
                    }
                    self.drive_locomotion(id, slot, here, gap, gate, now, tune, ctx.reviving_target, ctx.local_pos, false);
                }
                OnFootMode::Swim => {
                    if let Some(facing) = heading(id) {
                        self.run_swim_mode(id, slot, here, facing, gap, prev_orders, now, tune);
                    }
                }
                OnFootMode::Melee => {
                    let _ = self.melee_swing(id, slot, now, ctx);
                }
                OnFootMode::Reload => {
                    // Hands off primary task while native reload animation completes cleanly.
                    call(Native::SetPedDesiredHeading, Args::new().entity(id).float(slot.heading));
                }
                OnFootMode::Aim => {
                    if !self.aiming(id, slot, here, now) {
                        self.drive_locomotion(id, slot, here, gap, gate, now, tune, ctx.reviving_target, ctx.local_pos, false);
                    }
                }
                OnFootMode::Scenario => {
                    if !self.scenario(id, slot, now, want_in) {
                        self.drive_locomotion(id, slot, here, gap, gate, now, tune, ctx.reviving_target, ctx.local_pos, false);
                    }
                }
                OnFootMode::Jump => {
                    self.run_jump_mode(id, slot, here, gap, gate, prev_orders, now, tune);
                }
                OnFootMode::CrouchTransition => {
                    self.run_crouch_transition(id, want_crouch, live_stance, gate, prev_orders, now);
                }
                OnFootMode::Locomotion => {
                    // Post-climb settle or curb assist runs strictly once per tick in Locomotion mode.
                    let post_climb_probe = !near_vehicle && self.stance.needs_speed_probe();
                    let curb_probe = walk::allow_curb_assist(near_vehicle, veh_grace)
                        && self.walker.is_walking()
                        && walk::curb_candidate(here, slot.pos)
                        && !self.near_any_vehicle(here, slot.pos, ctx);
                    if (post_climb_probe || curb_probe)
                        && self.run_climb_mode(id, slot, here, gap, guard, near_vehicle, curb_probe, prev_orders, now)
                    {
                        self.jump.note_climb_activity(now);
                        return;
                    }
                    self.drive_locomotion(id, slot, here, gap, gate, now, tune, ctx.reviving_target, ctx.local_pos, false);
                }
            }
        }
    }

    /// Synchronizes active movement clipset overrides (`SET/RESET_PED_MOVEMENT_CLIPSET`) on transitions.
    unsafe fn sync_clipset(&mut self, id: Entity, slot: &RemotePlayerSlot, on_foot: bool) {
        // SAFETY: script thread; verified 3-cell `SetPedMovementClipset` (`0x4bd_a2a0`) and 2-cell `ResetPedMovementClipset` (`0x4bc_8360`).
        unsafe {
            let layered_override = if anim_v2_on() { self.layered_clipset } else { 0 };
            match self.clipset.step_layered(
                slot.flags,
                slot.move_sub,
                slot.scenario_hash,
                rt::cached_crouch_clipset(),
                layered_override,
                on_foot,
            ) {
                ClipsetAction::None => {}
                ClipsetAction::Apply(hash) => {
                    call(Native::SetPedMovementClipset, Args::new().entity(id).cell(u64::from(hash)));
                }
                ClipsetAction::Reset => {
                    call(Native::ResetPedMovementClipset, Args::new().entity(id));
                }
            }
        }
    }

    /// The clone's health buffer: the local player's hits become impacts for
    /// its player. `false` when it died here (removed; a new one stands in).
    unsafe fn fight(&mut self, id: Entity, slot: &RemotePlayerSlot, now: f64, ctx: &AvatarCtx) -> bool {
        unsafe {
            crash::push(now as u32, phase::COMBAT_HITS, u64::from(slot.health), u64::from(self.player_id));
            if self.fightable != Some(true) {
                let max = i32::from(slot.max_health.max(slot.health)).max(100);
                call(Native::SetEntityInvincible, Args::new().entity(id).flag(false));
                call(Native::SetPedCanRagdoll, Args::new().entity(id).flag(true));
                call(Native::SetPedMaxHealth, Args::new().entity(id).int(max));
                call(Native::SetEntityMaxHealth, Args::new().entity(id).int(max));
                self.fightable = Some(true);
                self.hits.reset();
            }
            if walk::remote_is_downed(slot.flags, slot.revive) {
                return true;
            }
            let want = i32::from(slot.health);
            let died_here = asks(Native::IsEntityDead, id);
            let health = if died_here { 0 } else { call(Native::GetEntityHealth, Args::new().entity(id)).map_or(want, |r| r[0] as i32) };
            let damaged_by = |by: Entity| {
                call(Native::HasEntityBeenDamagedByEntity, Args::new().entity(id).entity(by).flag(true).flag(true)).is_some_and(|r| r[0] as u8 != 0)
            };
            let by_me = damaged_by(ctx.me);
            let raw_by_vehicle = ctx.my_vehicle.is_some_and(damaged_by);
            let suppress_veh_damage = self.on_deck
                || self.riding.is_some()
                || self.boarding.is_active()
                || (slot.flags & (pflag::ON_DECK | pflag::IN_VEHICLE) != 0);
            let veh_protected = suppress_veh_damage || self.stuck.vehicle_grace_active(now);
            if veh_protected != self.veh_invincible {
                call(Native::SetEntityInvincible, Args::new().entity(id).flag(veh_protected));
                self.veh_invincible = veh_protected;
            }
            let by_vehicle = raw_by_vehicle && !suppress_veh_damage && !veh_protected;
            let seen = self.hits.observe(want, health, by_me, by_vehicle);
            if seen.damage > 0
                && let Some(at) = coords(id)
            {
                let dist = coords(ctx.me).map_or(0.0, |m| walk::far(m, at));
                let kind = combat::impact_kind(seen.by_vehicle, ctx.my_class, dist);
                let mut bone: i64 = -1;
                let said = call(Native::GetPedLastDamageBone, Args::new().entity(id).cell(&raw mut bone as u64)).is_some_and(|r| r[0] as u8 != 0);
                let bone = if said && bone > 0 && bone < i64::from(i32::MAX) { bone as i32 } else { -1 };
                let weapon = if seen.by_vehicle { 0 } else { ctx.my_weapon };
                push_game_event(IpcEvent::impact(slot.player_id, 0, kind as u8, seen.damage, weapon, bone, at));
                self.impact_hold.struck(now);
                self.hits_given += 1;
                if self.hits_given <= 5 || self.hits_given.is_multiple_of(50) {
                    log!("{}: hit for {} ({}, bone {bone}); sent to its player ({} hits given)", self.name, seen.damage, kind.name(), self.hits_given);
                }
            }
            if died_here {
                if now < self.revive_grace_until_ms || veh_protected {
                    call(Native::ResurrectPed, Args::new().entity(id));
                    call(Native::ReviveInjuredPed, Args::new().entity(id));
                    call(Native::SetEntityHealth, Args::new().entity(id).int(want.max(200)).entity([0, 0]).flag(false).int(0));
                    lock_stand_in_obedience(id);
                    self.obedience_ms = now;
                    self.hits.reset();
                    return true;
                }
                log!("{}: died here while its player lives; a new stand-in comes", self.name);
                self.health_delta.recreate_other = self.health_delta.recreate_other.saturating_add(1);
                self.remove();
                return false;
            }
            if let Some(h) = seen.restore_to {
                call(Native::SetEntityHealth, Args::new().entity(id).int(h).entity([0, 0]).flag(false).int(0));
            }
            if by_me || raw_by_vehicle || seen.restore_to.is_some() {
                call(Native::ClearEntityLastDamageEntity, Args::new().entity(id));
            }
            true
        }
    }

    /// Keeps the clone's weapon like its player's: exactly that weapon given directly
    /// (`GIVE_WEAPON_TO_PED`, only while the script ridden on may own entities), the basic
    /// loadout collection as the fallback, then equipped, drawn and made visible, and drawn
    /// again whenever the title holsters it while its player still holds it.
    unsafe fn arm(&mut self, id: Entity, slot: &RemotePlayerSlot, now: f64, ctx: &AvatarCtx) {
        let want = slot.weapon_hash;
        // SAFETY (whole body): IS_WEAPON_VALID (hash), HAS_PED_GOT_WEAPON (entity, hash, int, bool),
        // IS_PED_CURRENT_WEAPON_HOLSTERED (entity), GIVE_WEAPON_TO_PED (10 cells), GIVE_WEAPON_COLLECTION_TO_PED
        // (entity, hash, hash), SET_CURRENT_PED_WEAPON (entity, hash, bool, int, bool, bool, int),
        // SET_PED_CURRENT_WEAPON_VISIBLE (entity, bool, bool, bool), SET_PED_INFINITE_AMMO_CLIP (entity, bool)
        // and SET_PED_SHOOT_RATE (entity, int), as their handlers read them.
        unsafe {
            let armed_want = !combat::is_unarmed(want);
            let urgent = self.gunfire.pending() > 0 && armed_want && self.held != want;
            if urgent {
                self.held = held_weapon(id);
            }
            let changed = want != self.last_want_weapon;
            let interval = if (self.held != want && armed_want) || self.weapons.is_acquiring() {
                WEAPON_EQUIP_EVERY_MS
            } else {
                WEAPON_EVERY_MS
            };
            if !changed && !(urgent && self.weapons.is_idle()) && now - self.weapon_ms < interval {
                return;
            }
            self.last_want_weapon = want;
            self.weapon_ms = now;
            self.held = held_weapon(id);
            let valid = armed_want && call(Native::IsWeaponValid, Args::new().cell(u64::from(want))).is_some_and(|r| r[0] as u8 != 0);
            let has_it = || {
                call(Native::HasPedGotWeapon, Args::new().entity(id).cell(u64::from(want)).int(0).flag(false)).is_some_and(|r| r[0] as u8 != 0)
            };
            let has = valid && has_it();
            let holstered = valid && self.held == want && asks(Native::IsPedCurrentWeaponHolstered, id);
            let obs = WeaponObs {
                want,
                valid,
                has,
                held: self.held,
                holstered,
                // Direct C++ weapon acquisition via `Site::SubmitWeaponAcq` (zero script-VM GC promise).
                can_direct: rt::can_weapons(),
            };
            let _ = ctx;
            let mut step = self.weapons.observe(obs, now);
            if let WeaponStep::GiveDirect { weapon, .. } = step
                && rt::acquire_weapon(id, weapon)
                && valid
                && has_it()
            {
                step = self.weapons.observe(WeaponObs { has: true, ..obs }, now);
            }
            if matches!(step, WeaponStep::Collection) {
                call(
                    Native::GiveWeaponCollectionToPed,
                    Args::new().entity(id).cell(u64::from(combat::LOADOUT_COLLECTION)).cell(u64::from(combat::LOADOUT)),
                );
                // Chain at once into the equip on the same tick when the grant already landed.
                step = if valid && has_it() { self.weapons.observe(WeaponObs { has: true, ..obs }, now) } else { WeaponStep::Nothing };
            }
            // Fallback: if the exact remote gun hash still could not be acquired, equip a valid
            // pistol from the basic collection so aiming/shooting never silently aborts empty-handed.
            if matches!(step, WeaponStep::Nothing)
                && is_gun(want)
                && !is_gun(self.held)
                && call(Native::HasPedGotWeapon, Args::new().entity(id).cell(u64::from(combat::FALLBACK_PISTOL)).int(0).flag(false))
                    .is_some_and(|r| r[0] as u8 != 0)
            {
                step = WeaponStep::Equip(combat::FALLBACK_PISTOL);
            }
            match step {
                WeaponStep::Equip(w) => {
                    // Only force straight into hand when shots are already queued (or on a retry);
                    // normal draws (including raising to aim) use `bForceInHand = false` so the
                    // real native holster-to-hand draw animation plays out cleanly. Cell 7 = 4
                    // matches the title's own script weapon-equip mode.
                    let force = combat::equip_force_in_hand(urgent, self.weapons.equip_attempt());
                    call(
                        Native::SetCurrentPedWeapon,
                        Args::new().entity(id).cell(u64::from(w)).flag(force).int(0).flag(false).flag(false).int(4),
                    );
                    call(Native::SetPedCurrentWeaponVisible, Args::new().entity(id).flag(true).flag(false).flag(false));
                    // Infinite reserve ammo with a normal finite clip lets the stand-in shoot forever
                    // while allowing native `MakePedReload` to trigger tactical reloads after gunfire.
                    call(Native::SetPedInfiniteAmmoAll, Args::new().entity(id).flag(true));
                    call(Native::SetPedInfiniteAmmoClip, Args::new().entity(id).flag(false));
                    call(Native::SetPedShootRate, Args::new().entity(id).int(combat::STAND_IN_SHOOT_RATE));
                    self.held = held_weapon(id);
                }
                WeaponStep::Holster => {
                    let unarmed = if call(Native::IsWeaponValid, Args::new().cell(u64::from(combat::DEFAULT_UNARMED))).is_some_and(|r| r[0] as u8 != 0) {
                        combat::DEFAULT_UNARMED
                    } else {
                        combat::UNARMED
                    };
                    // `SetCurrentPedWeapon(UNARMED)` alone leaves pistols visually stuck in hand
                    // on build 1.0.2.1: pair it with `HidePedWeapons` + visibility clear.
                    call(
                        Native::SetCurrentPedWeapon,
                        Args::new().entity(id).cell(u64::from(unarmed)).flag(false).int(0).flag(false).flag(false).int(4),
                    );
                    call(Native::HidePedWeapons, Args::new().entity(id).int(2).flag(true));
                    call(Native::SetPedCurrentWeaponVisible, Args::new().entity(id).flag(false).flag(true).flag(false));
                    self.held = held_weapon(id);
                }
                WeaponStep::GiveDirect { .. } | WeaponStep::Collection | WeaponStep::Nothing => {}
            }
        }
    }

    /// The target of a swing by this stand-in at `here` facing `heading`, inside its forward
    /// cone: the local player, else the nearest other person, else a world object (a punching
    /// bag, a prop: `GET_CLOSEST_OBJECT_OF_TYPE`), else the air (an untargeted swing).
    unsafe fn pick_melee_target(&self, id: Entity, here: Vec3, heading: f32, ctx: &AvatarCtx) -> MeleePick {
        // SAFETY (whole body): script thread; DOES_ENTITY_EXIST, IS_ENTITY_DEAD, GET_ENTITY_COORDS,
        // GET_CURRENT_PED_WEAPON_ENTITY_INDEX (3 cells) and GET_CLOSEST_OBJECT_OF_TYPE (6 cells).
        unsafe {
            let me_pos = ctx.local_pos.filter(|_| ctx.my_vehicle.is_none());
            if me_pos.is_some_and(|m| combat::in_melee_cone(here, heading, m, 0.0)) {
                return MeleePick::Player;
            }
            let mut peds: Vec<(Entity, Vec3)> = Vec::new();
            rt::each_ped(|rec| {
                let Some(pid) = rt::script_id(rec) else { return };
                if pid == id || pid == ctx.me || !exists(pid) || asks(Native::IsEntityDead, pid) {
                    return;
                }
                if let Some(p) = coords(pid).filter(|p| combat::in_melee_cone(here, heading, *p, 0.0)) {
                    peds.push((pid, p));
                }
            });
            let own_weapon = call(Native::GetCurrentPedWeaponEntityIndex, Args::new().entity(id).int(0)).and_then(entity_of);
            combat::pick_melee_target(here, heading, None, &peds, || {
                // `GET_CLOSEST_OBJECT_OF_TYPE(..., model_hash = 0)` compares every object's model
                // index against `-1` in build 1.0.2.1 and always returns NULL; walk `OBJECT_POOL`
                // directly with pure-Rust position pre-filtering so punching bags and props resolve
                // without allocating handles for distant world objects.
                let mut candidates: Vec<(usize, Vec3, f32)> = Vec::new();
                rt::each_object_near(here, combat::MELEE_CONE_RANGE_M + 0.5, combat::MELEE_CONE_DZ_M, |rec, pos| {
                    if combat::in_melee_cone(here, heading, pos, combat::MELEE_PROP_MIN_M) {
                        candidates.push((rec, pos, combat::melee_prop_score(here, heading, pos)));
                    }
                });
                candidates.sort_by(|a, b| a.2.total_cmp(&b.2));
                for (rec, pos, _) in candidates {
                    let Some(obj) = rt::script_id(rec) else { continue };
                    if Some(obj) == own_weapon || !exists(obj) {
                        continue;
                    }
                    return Some((obj, coords(obj).unwrap_or(pos)));
                }
                None
            })
        }
    }

    /// Plays a complete visible melee swing (`TASK_MELEE`) on `pflag::MELEE` rising edge for
    /// anyone within [`combat::MELEE_SPECTATOR_RANGE_M`] to see, aimed at what is in front of
    /// the stand-in (the local player, a passer-by, a punching bag, or the air) the way its
    /// player faces; retries ~60 ms (up to 550 ms) until confirmed, holds walk/stand-still
    /// orders for 1250..1800 ms, and gently clears lingering AI auto-combat once finished.
    unsafe fn melee_swing(&mut self, id: Entity, slot: &RemotePlayerSlot, now: f64, ctx: &AvatarCtx) -> bool {
        let directive_trigger = if anim_v2_on() {
            self.last_actuation.trigger_melee.map(|t| (t.instance_id, t.action_hash))
        } else {
            None
        };
        let directive_cancel = anim_v2_on() && self.last_actuation.cancel_melee;
        let melee_flag = (slot.flags & pflag::MELEE != 0) || directive_trigger.is_some();
        if !melee_flag && !self.melee_swing.is_active() {
            let _ = self.melee_swing.step_swing_layered(false, 0, None, directive_cancel, false, false, false, false, false, now);
            self.melee_target = None;
            self.last_pick = None;
            return false;
        }
        // SAFETY: script thread; verified handlers for IsPedPerformingMeleeAction (4 cells),
        // IsPedInMeleeCombat (2 cells), IsPedInCombat (4 cells), and TaskMelee (1-cell MeleeSettings ptr).
        unsafe {
            let here = coords(id);
            let in_range = here.zip(ctx.local_pos).is_some_and(|(h, m)| walk::far(h, m) <= combat::MELEE_SPECTATOR_RANGE_M);
            let live_action = rt::active_melee_action_hash(id) != 0;
            let performing = live_action
                || call(Native::IsPedPerformingMeleeAction, Args::new().entity(id).int(-1).int(0))
                    .is_some_and(|r| r[0] as u8 != 0);
            let in_melee_combat = asks(Native::IsPedInMeleeCombat, id);
            let in_combat = call(Native::IsPedInCombat, Args::new().entity(id).entity([0, 0]))
                .is_some_and(|r| r[0] as u8 != 0);
            let was_confirmed = self.melee_swing.is_confirmed();
            let remote_moving = slot.vel[0].hypot(slot.vel[1]).max(slot.move_speed) >= 0.90;
            let preferred_hash = directive_trigger.map(|(_, h)| h).filter(|&h| h != 0).unwrap_or(slot.scenario_hash);
            let step = self.melee_swing.step_swing_layered(
                melee_flag,
                preferred_hash,
                directive_trigger,
                directive_cancel,
                in_range,
                performing,
                in_melee_combat,
                in_combat,
                remote_moving,
                now,
            );
            if !was_confirmed && self.melee_swing.is_confirmed() && self.swings <= 5 {
                log!("{}: swing #{} confirmed playing natively (live_action={live_action}, performing={performing})", self.name, self.swings);
            }
            // Hands off ONLY while an actual melee swing action (`0x08b`) is actively playing
            // (bounded by `NativeTaskGuard` when Beta.2 is enabled) — never block on bare `0x089` guard.
            let native_swing = if anim_v2_on() {
                self.last_guard.protect_melee_strike
            } else {
                hands_off(HANDS_OFF_MELEE) && self.standin_sig.contains(task_mirror::TASK_MELEE_ACTION)
            };
            let retry_over_native = step.issue_task && !step.clear_first && native_swing;
            if retry_over_native {
                self.said_hands_off(HANDS_OFF_MELEE, "no swing retry over active melee action");
            }
            if step.issue_task
                && !retry_over_native
                && let Some(here) = here
            {
                // Face the way its player faces: the swing (and its target) is what is in front of them.
                call(Native::SetPedDesiredHeading, Args::new().entity(id).float(slot.heading));
                if step.clear_first || self.melee_target.is_none() {
                    let pick = self.pick_melee_target(id, here, slot.heading, ctx);
                    self.melee_target = Some(pick.entity(ctx.me));
                    self.last_pick = Some(pick);
                    self.swings += 1;
                    if self.swings <= 5 || self.swings.is_multiple_of(50) {
                        let what = match pick {
                            MeleePick::Player => "the local player",
                            MeleePick::Ped(_) => "a person in front",
                            MeleePick::Prop(_) => "a world object in front",
                            MeleePick::Air => "the air (untargeted)",
                        };
                        log!("{}: swing at {what} ({} swings)", self.name, self.swings);
                    }
                }
                let raw_target = self.melee_target.filter(|t| *t == [0, 0] || exists(*t)).unwrap_or([0, 0]);
                // Preserve the sender's verified live melee action hash (even on untargeted air swings),
                // chain combo/retry actions directly onto active `CTaskMelee` via `_SET_PED_MELEE_ACTION`,
                // and only call `ClearPedTasks` + `TaskMelee` when chaining cannot handle the transition.
                let person = raw_target != [0, 0] && matches!(self.last_pick, Some(MeleePick::Player | MeleePick::Ped(_)));
                let person_dist = if person {
                    coords(raw_target).map_or(f32::INFINITY, |p| walk::far(here, p))
                } else {
                    f32::INFINITY
                };
                let hostile_ready = self.rel_group == Some(combat::STAND_IN_REL_GROUP_CRIMINAL);
                let default_strike = crate::layout::DEFAULT_HUMAN_MELEE_ACTIONS
                    [usize::from(step.combo_index) % crate::layout::DEFAULT_HUMAN_MELEE_ACTIONS.len()];
                let resolved_live = rt::resolve_melee_action_hash(preferred_hash);
                let plan = combat::plan_melee_dispatch(
                    raw_target,
                    person,
                    person_dist,
                    hostile_ready,
                    resolved_live,
                    default_strike,
                    in_melee_combat,
                    step.clear_first,
                    step.is_combo_reentry,
                    step.use_fallback_untargeted,
                    native_swing,
                );
                if plan.snap_heading {
                    call(Native::SetEntityHeading, Args::new().entity(id).float(slot.heading));
                }
                if self.swings <= 5 && (step.clear_first || step.use_fallback_untargeted) {
                    log!(
                        "{}: swing action {:#010x} (sent {:#010x}{})",
                        self.name,
                        plan.action,
                        slot.scenario_hash,
                        if step.use_fallback_untargeted { ", fallback untargeted retry" } else { "" }
                    );
                }
                let chained = plan.try_chain_native
                    && call(Native::SetPedMeleeAction, Args::new().entity(id).cell(u64::from(plan.action)))
                        .is_some_and(|r| r[0] as u8 != 0);
                if !chained {
                    if step.clear_first {
                        if !plan.clear_before_task {
                            self.said_hands_off(HANDS_OFF_MELEE, "no task clear before a swing while melee action is playing");
                        } else {
                            call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                        }
                    }
                    let mut settings = MeleeSettings::with_action(id, plan.target, plan.action);
                    call(Native::TaskMelee, Args::new().cell(settings.bytes.as_mut_ptr() as u64));
                }
                self.forget_orders();
                self.aim = None;
            }
            if step.clear_lingering_combat {
                call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                self.forget_orders();
            }
            if !step.hold_walk {
                self.melee_target = None;
                self.last_pick = None;
            }
            step.hold_walk
        }
    }

    /// Shows its player's new shots: the stand-in's own gun fires for real (muzzle flash,
    /// recoil, shell, tracer: `SET_PED_SHOOTS_AT_COORD`) only when the shot passes well clear
    /// of the local player and every teammate's stand-in; otherwise a zero-damage tracer that
    /// starts clear of the shooter and ignores it (`..._IGNORE_ENTITY`), so it flies all the
    /// way instead of striking the stand-in's own capsule. Queued shots wait up to 750 ms
    /// while `WeaponSync` equips a newly drawn gun.
    unsafe fn fire(&mut self, id: Entity, slot: &RemotePlayerSlot, now: f64, ctx: &AvatarCtx) {
        if self.gunfire.pending() == 0 {
            return;
        }
        // SAFETY (whole body): GET_CURRENT_PED_WEAPON_ENTITY_INDEX (entity, int), IS_PED_CURRENT_WEAPON_HOLSTERED
        // (entity), GET_WEAPONTYPE_GROUP (hash), SET_PED_SHOOTS_AT_COORD (4 cells),
        // SHOOT_SINGLE_BULLET_BETWEEN_COORDS_IGNORE_ENTITY (16 cells) and SHOOT_SINGLE_BULLET_BETWEEN_COORDS
        // (12 cells) as their handlers read them.
        unsafe {
            let here_opt = coords(id);
            if let Some(here) = here_opt
                && slot.aim_at != [0.0; 3]
                && slot.aim_at.iter().all(|c| c.is_finite())
                && walk::far(here, slot.aim_at) >= 1.0
            {
                self.last_valid_aim = Some(slot.aim_at);
            }
            let weapon = if is_gun(self.held) {
                self.held
            } else if !combat::is_unarmed(slot.weapon_hash) {
                self.held = held_weapon(id);
                if is_gun(self.held) {
                    self.held
                } else if !self.gunfire.equip_wait_expired(now) {
                    // Wait up to 750 ms for WeaponSync to put the gun in hand instead of clearing!
                    return;
                } else if is_gun(slot.weapon_hash) {
                    slot.weapon_hash
                } else {
                    self.diag_delta.shots_skipped_unarmed =
                        self.diag_delta.shots_skipped_unarmed.saturating_add(u32::from(self.gunfire.pending()));
                    self.gunfire.clear();
                    return;
                }
            } else {
                self.diag_delta.shots_skipped_unarmed =
                    self.diag_delta.shots_skipped_unarmed.saturating_add(u32::from(self.gunfire.pending()));
                self.gunfire.clear();
                return;
            };
            if !self.gunfire.tick(now) {
                return;
            }
            self.diag_delta.shots_rx = self.diag_delta.shots_rx.saturating_add(1);
            let Some(here) = here_opt else { return };
            let to = combat::resolve_aim_target(slot.aim_at, self.last_valid_aim, slot.pos, slot.heading, here);
            let weapon_ent = call(Native::GetCurrentPedWeaponEntityIndex, Args::new().entity(id).int(0)).and_then(entity_of);
            // Resolve exact `gun_muzzle` bone world coordinates on the weapon entity when available
            // so tracers and muzzle origins align strictly with the barrel tip.
            let muzzle_bone = weapon_ent.and_then(|w| {
                let bone_idx = call(
                    Native::GetEntityBoneIndexByName,
                    Args::new().entity(w).cell(u64::from(combat::GUN_MUZZLE_BONE)),
                )
                .map_or(-1, |r| r[0] as i32);
                if bone_idx >= 0 {
                    call(Native::GetWorldPositionOfEntityBone, Args::new().entity(w).int(bone_idx))
                        .map(vector_of)
                        .filter(|p| p.iter().all(|c| c.is_finite()) && walk::far(*p, here) < 4.0)
                } else {
                    None
                }
            });
            let (raw_from, push) = match (muzzle_bone, weapon_ent.and_then(|w| coords(w))) {
                (Some(mb), _) => (mb, 0.06),
                (None, Some(m)) => (m, combat::MUZZLE_PUSH_WEAPON_M),
                (None, None) => (combat::muzzle_fallback(here), combat::MUZZLE_PUSH_BODY_M),
            };
            let from = combat::offset_muzzle_toward(raw_from, to, push);
            let in_hand = weapon == self.held
                && combat::can_run_gun_task(is_gun(self.held), weapon_ent.is_some(), asks(Native::IsPedCurrentWeaponHolstered, id));
            let real = in_hand && {
                let group = call(Native::GetWeaponTypeGroup, Args::new().cell(u64::from(weapon))).map_or(0, |r| r[0] as u32);
                let others: Vec<Vec3> = ctx.protected.iter().filter(|e| **e != id && **e != ctx.me).filter_map(|e| coords(*e)).collect();
                group != combat::HEAVY_WEAPON_GROUP && combat::real_shot_allowed(raw_from, to, ctx.local_pos, &others)
            };
            let fired_real = if real {
                let mut params = combat::shoot_weapon_params(
                    combat::SHOOT_MODE_FIRE,
                    to,
                    combat::SHOOT_FIRE_TASK_MS,
                    combat::FIRING_PATTERN_SINGLE_SHOT,
                );
                let ok = call(Native::TaskShootWithWeapon, Args::new().entity(id).cell(params.as_mut_ptr() as u64)).is_some()
                    || call(Native::SetPedShootsAtCoord, Args::new().entity(id).vector(to)).is_some();
                if ok {
                    // Hold off re-issuing aim for 400 ms so the full native recoil & muzzle flash plays
                    // smoothly instead of snapping arms back into aim-raise intro on the next frame.
                    self.fire_hold_until_ms = now + combat::SHOOT_FIRE_HOLD_MS;
                    self.aim_ms = now;
                }
                ok
            } else {
                false
            };
            if fired_real {
                self.diag_delta.shots_native = self.diag_delta.shots_native.saturating_add(1);
            } else {
                self.diag_delta.shots_tracer = self.diag_delta.shots_tracer.saturating_add(1);
                if call(Native::ShootSingleBulletBetweenCoordsIgnoreEntity, combat::shot_ignore_args(from, to, weapon, [0, 0], id)).is_none() {
                    call(Native::ShootSingleBulletBetweenCoords, combat::shot_args(from, to, weapon, [0, 0]));
                }
            }
            if !self.shot_said {
                self.shot_said = true;
                log!(
                    "{}: shows its player's shots (weapon {weapon:#x}): {}",
                    self.name,
                    if fired_real { "its own gun fires (native recoil + muzzle flash)" } else { "exact muzzle-bone zero-damage tracer" }
                );
            }
        }
    }

    /// Synchronizes drive-by weapon aim & firing while seated in a shared vehicle, and always
    /// consumes `slot.shots` so exiting a vehicle never unleashes a phantom burst on foot.
    unsafe fn driveby(&mut self, id: Entity, slot: &RemotePlayerSlot, now: f64, ctx: &AvatarCtx) {
        unsafe {
            if !ctx.combat_on || self.was_dead || walk::remote_is_downed(slot.flags, slot.revive) {
                if self.driveby_ctrl.is_active() {
                    self.driveby_ctrl.reset();
                    call(Native::ClearPedSecondaryTask, Args::new().entity(id));
                    self.diag_delta.driveby_stops = self.diag_delta.driveby_stops.saturating_add(1);
                }
                self.gunfire.observe_at(slot.shots, now);
                self.gunfire.clear();
                return;
            }
            self.gunfire.observe_at(slot.shots, now);
            if ctx.allow_mutations {
                self.arm(id, slot, now, ctx);
            }
            let Some(here) = coords(id) else {
                self.gunfire.clear();
                return;
            };
            let aim_ok = |a: Vec3| a != [0.0; 3] && a.iter().all(|c| c.is_finite()) && walk::far(here, a) >= 1.0;
            let target = if aim_ok(slot.aim_at) {
                self.last_valid_aim = Some(slot.aim_at);
                slot.aim_at
            } else if let Some(prev) = self.last_valid_aim.filter(|a| aim_ok(*a)) {
                prev
            } else {
                // `slot.heading` is already in radians.
                let rad = slot.heading;
                [here[0] - rad.sin() * 25.0, here[1] + rad.cos() * 25.0, here[2] + 0.5]
            };
            let weapon = if is_gun(slot.weapon_hash) { slot.weapon_hash } else { self.held };
            if !is_gun(weapon) {
                if self.driveby_ctrl.is_active() {
                    self.driveby_ctrl.reset();
                    call(Native::ClearPedSecondaryTask, Args::new().entity(id));
                    self.diag_delta.driveby_stops = self.diag_delta.driveby_stops.saturating_add(1);
                }
                self.diag_delta.shots_skipped_unarmed =
                    self.diag_delta.shots_skipped_unarmed.saturating_add(u32::from(self.gunfire.pending()));
                self.gunfire.clear();
                return;
            }
            let aiming = (slot.flags & pflag::AIM != 0) || self.gunfire.holding_posture(now);
            match self.driveby_ctrl.step(aiming, target, now) {
                combat::DriveByAction::None => {}
                combat::DriveByAction::Aim(t) => {
                    call(Native::TaskVehicleAimAtCoord, Args::new().entity(id).vector(t));
                    self.diag_delta.driveby_aims = self.diag_delta.driveby_aims.saturating_add(1);
                }
                combat::DriveByAction::Stop => {
                    call(Native::ClearPedSecondaryTask, Args::new().entity(id));
                    self.diag_delta.driveby_stops = self.diag_delta.driveby_stops.saturating_add(1);
                }
            }
            if self.gunfire.pending() > 0 && self.gunfire.tick(now) {
                self.driveby_ctrl.note_shot(target, now);
                self.diag_delta.shots_rx = self.diag_delta.shots_rx.saturating_add(1);
                self.diag_delta.driveby_shots = self.diag_delta.driveby_shots.saturating_add(1);
                let fired_native = call(
                    Native::TaskVehicleShootAtCoord,
                    Args::new().entity(id).vector(target).float(1.0),
                )
                .is_some();
                if fired_native {
                    self.diag_delta.shots_native = self.diag_delta.shots_native.saturating_add(1);
                } else {
                    self.diag_delta.shots_tracer = self.diag_delta.shots_tracer.saturating_add(1);
                    let from = combat::offset_muzzle_toward(combat::muzzle_fallback(here), target, combat::MUZZLE_PUSH_BODY_M);
                    if call(Native::ShootSingleBulletBetweenCoordsIgnoreEntity, combat::shot_ignore_args(from, target, weapon, [0, 0], id)).is_none() {
                        call(Native::ShootSingleBulletBetweenCoords, combat::shot_args(from, target, weapon, [0, 0]));
                    }
                }
            }
        }
    }

    /// Synchronizes MLO/interior portal room visibility so stand-ins walking into buildings
    /// do not get portal-culled when the local player is inside the same interior.
    unsafe fn sync_interior(&mut self, id: Entity, slot: &RemotePlayerSlot, now: f64, ctx: &AvatarCtx) {
        if now - self.last_interior_ms < 450.0 {
            return;
        }
        self.last_interior_ms = now;
        let Some(lp) = ctx.local_pos else { return };
        unsafe {
            let local_int = call(Native::GetInteriorFromEntity, Args::new().entity(ctx.me))
                .map_or(0, |r| r[0] as i32);
            let av_int = call(Native::GetInteriorFromEntity, Args::new().entity(id))
                .map_or(0, |r| r[0] as i32);
            if local_int != 0 && walk::far(lp, slot.pos) <= 45.0 {
                if av_int != local_int {
                    // Verified 3-cell FORCE_ROOM_FOR_ENTITY (`FUN_143eb37f0`): (entity[2], interiorHandle[1]).
                    call(Native::ForceRoomForEntity, Args::new().entity(id).int(local_int));
                }
            } else if local_int == 0 && av_int != 0 {
                call(Native::ClearRoomForEntity, Args::new().entity(id));
            }
        }
    }

    /// Resolves and caches the stand-in's real `SKEL_Head` world coordinates for nameplate anchoring.
    unsafe fn head_world_pos(&mut self, id: Entity) -> Option<Vec3> {
        unsafe {
            let bone = match self.head_bone {
                Some(b) => b,
                None => {
                    let b = call(
                        Native::GetEntityBoneIndexByName,
                        Args::new().entity(id).cell(c"SKEL_Head".as_ptr() as u64),
                    )
                    .map_or(-1, |r| r[0] as i32);
                    self.head_bone = Some(b);
                    b
                }
            };
            if bone < 0 {
                return None;
            }
            call(Native::GetWorldPositionOfEntityBone, Args::new().entity(id).int(bone))
                .map(vector_of)
                .filter(|v| v.iter().all(|c| c.is_finite()) && (v[0] != 0.0 || v[1] != 0.0 || v[2] != 0.0))
        }
    }

    /// Holds upper-body aiming/shooting posture while `pflag::AIM` is set OR during the
    /// 950 ms post-shot follow-through (`GUNFIRE_POSTURE_HOLD_MS`), preventing `TaskStandStill`
    /// or `move_on_foot` from snapping the stand-in's arms down mid-burst.
    unsafe fn aiming(&mut self, id: Entity, slot: &RemotePlayerSlot, here: Vec3, now: f64) -> bool {
        // SAFETY (whole body): TASK_GO_TO_COORD_WHILE_AIMING_AT_COORD (13 cells) and
        // SET_PED_SHOOT_RATE (3 cells) as their handlers read them.
        unsafe {
            if slot.aim_at != [0.0; 3] && slot.aim_at.iter().all(|c| c.is_finite()) && walk::far(here, slot.aim_at) >= 1.0 {
                self.last_valid_aim = Some(slot.aim_at);
            }
            if anim_v2_on() && self.last_actuation.suppress_aim_for_reload {
                return false;
            }
            let posture_hold = self.gunfire.holding_posture(now) || (anim_v2_on() && self.last_actuation.hold_aim_posture);
            let wants_aim = (slot.flags & pflag::AIM != 0) || posture_hold;
            if !wants_aim {
                self.last_valid_aim = None;
                if self.aim.take().is_some() {
                    self.forget_orders();
                }
                return false;
            }
            let held_is_gun = is_gun(self.held);
            let want_is_gun = is_gun(slot.weapon_hash);
            let weapon_entity_ready = held_is_gun
                && call(Native::GetCurrentPedWeaponEntityIndex, Args::new().entity(id).int(0))
                    .and_then(entity_of)
                    .is_some();
            let holstered = held_is_gun && asks(Native::IsPedCurrentWeaponHolstered, id);
            let gun_ready = combat::can_run_gun_task(held_is_gun, weapon_entity_ready, holstered);
            if !gun_ready && !(wants_aim && (held_is_gun || want_is_gun)) {
                if self.aim.take().is_some() {
                    self.forget_orders();
                }
                return false;
            }
            let target_at = combat::resolve_aim_target(slot.aim_at, self.last_valid_aim, slot.pos, slot.heading, here);
            if !gun_ready {
                // While waiting for WeaponSync + 3D weapon object streaming (`GetCurrentPedWeaponEntityIndex != 0`),
                // never spawn `CTaskGun` (`0xcf` crashes at `+0x41e0a4` if the weapon object is NULL);
                // hold walk/stand-still and face the target so `aim_retask` raises the gun the instant it exists.
                if walk::far(here, slot.pos) <= combat::AIM_GAP_M {
                    let dx = target_at[0] - here[0];
                    let dy = target_at[1] - here[1];
                    if dx.hypot(dy) > 0.5 {
                        call(Native::SetPedDesiredHeading, Args::new().entity(id).float((-dx).atan2(dy)));
                    }
                    self.walker.forget();
                    self.swim_walker.forget();
                    return true;
                }
                if self.aim.take().is_some() {
                    self.forget_orders();
                }
                return false;
            }
            let Some(order) = combat::aim_order(slot.pos, slot.vel, target_at, here) else {
                if self.aim.take().is_some() {
                    self.forget_orders();
                }
                return false;
            };
            // While a native `TASK_SHOOT_WITH_WEAPON(MODE_FIRE)` recoil shot is playing out,
            // keep the aiming mode active without overwriting the recoil animation.
            if now < self.fire_hold_until_ms {
                self.walker.forget();
                self.swim_walker.forget();
                return true;
            }
            let expired_fire = self.fire_hold_until_ms != f64::MIN;
            if expired_fire {
                self.fire_hold_until_ms = f64::MIN;
            }
            if expired_fire || combat::aim_retask_angular(self.aim.as_ref(), &order, here, now - self.aim_ms) {
                call(Native::SetPedShootRate, Args::new().entity(id).int(combat::STAND_IN_SHOOT_RATE));
                let issued = if order.still {
                    // Dedicated `TASK_SHOOT_WITH_WEAPON(MODE_AIM, duration=-1)` creates a rock-steady
                    // `CTaskGun` (`0x152` / cmd `199`) with zero arrival-cancel weapon drop.
                    let mut params = combat::shoot_weapon_params(combat::SHOOT_MODE_AIM, order.aim_at, -1, 0);
                    call(Native::TaskShootWithWeapon, Args::new().entity(id).cell(params.as_mut_ptr() as u64)).is_some()
                } else {
                    false
                };
                if !issued {
                    // Moving/strafing aim (or fallback): `TaskGoToCoordWhileAimingAtCoord` (`+0x44c_5f80`)
                    // with angular retask so the arms never restart mid-aim on micro-turns.
                    call(Native::TaskGoToCoordWhileAimingAtCoord, combat::aim_args(id, &order));
                }
                self.aim = Some(order);
                self.aim_ms = now;
            }
            self.walker.forget();
            self.swim_walker.forget();
            true
        }
    }

    /// Its player's scenario (smoking, drinking, leaning, sitting, a workout): the stand-in walks
    /// to their spot, starts the same one there (by hash in place, or the nearest world scenario
    /// point to the spot), holds every walking order while it plays (they would cancel it),
    /// starts it again when it stopped, and leaves it through the title's own exit the moment
    /// its player leaves theirs. `true` while walking orders must wait.
    unsafe fn scenario(&mut self, id: Entity, slot: &RemotePlayerSlot, now: f64, want_in: bool) -> bool {
        let scenario_override = if anim_v2_on() { self.last_actuation.scenario_hash_override } else { None };
        let abrupt_cancel = anim_v2_on() && self.last_actuation.abrupt_cancel_scenario;
        let using = !abrupt_cancel && ((slot.flags & pflag::SCENARIO != 0) || scenario_override.is_some());
        if !using && self.scenario.active().is_none() {
            return false;
        }
        // Hands off: its player's scenario flag drops when a title activity hands over from
        // its scenario to an anim scene; while both peds still run an action, keep the
        // stand-in's own native activity instead of clearing it.
        if !using && hands_off(HANDS_OFF_ACTIVITY) {
            let keep_activity = if anim_v2_on() {
                self.last_guard.hold_activity
            } else {
                // SAFETY: script thread; GET_ENTITY_COORDS reads the stand-in.
                let gap = unsafe { coords(id) }.map_or(f32::INFINITY, |h| walk::far(h, slot.pos));
                let speed = slot.vel[0].hypot(slot.vel[1]).max(slot.move_speed);
                task_mirror::hold_native_activity(slot.tasks.as_slice(), self.standin_sig.as_slice(), speed, gap)
            };
            if keep_activity {
                self.stuck.pause_for_action(now);
                self.walker.forget();
                self.swim_walker.forget();
                if !self.activity_held {
                    self.activity_held = true;
                    self.said_hands_off(HANDS_OFF_ACTIVITY, "keeps its native activity after its player's scenario handed over");
                }
                return true;
            }
        }
        self.activity_held = false;
        // SAFETY (whole body): IS_PED_USING_ANY_SCENARIO (3 cells), PED_HAS_USE_SCENARIO_TASK (2),
        // SET_ENTITY_HEADING (3), TASK_START_SCENARIO_IN_PLACE_HASH (8), TASK_USE_NEAREST_SCENARIO_TO_COORD (10),
        // SET_PED_SHOULD_PLAY_NORMAL_SCENARIO_EXIT (2) and CLEAR_PED_TASKS (3), as their handlers read them.
        unsafe {
            let Some(here) = coords(id) else { return false };
            let busy_flags = pflag::IN_VEHICLE | pflag::ON_DECK | pflag::RAGDOLL | pflag::CLIMBING | pflag::MELEE | pflag::DEAD;
            let able = !want_in
                && slot.flags & busy_flags == 0
                && !walk::remote_is_downed(slot.flags, slot.revive)
                && !self.was_dead
                && !self.on_deck
                && !self.melee_swing.is_active()
                && !asks(Native::IsPedRagdoll, id)
                && !asks(Native::IsPedClimbing, id);
            let still_running = || {
                call(Native::IsPedUsingAnyScenario, Args::new().entity(id).int(0)).is_some_and(|r| r[0] as u8 != 0)
                    || asks(Native::PedHasUseScenarioTask, id)
            };
            let obs = scenario::ScenarioObs {
                using,
                hash: scenario_override.unwrap_or(slot.scenario_hash),
                able,
                here,
                spot: slot.pos,
            };
            let before = self.scenario.active();
            match self.scenario.step(obs, now, still_running) {
                ScenarioStep::None | ScenarioStep::Approach => false,
                ScenarioStep::Exit => {
                    if !abrupt_cancel {
                        call(Native::SetPedShouldPlayNormalScenarioExit, Args::new().entity(id));
                    }
                    call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                    self.on_tasks_cleared();
                    log!("{}: left its player's scenario", self.name);
                    true
                }
                ScenarioStep::Start(hash) => {
                    self.stuck.pause_for_action(now);
                    call(Native::SetEntityHeading, Args::new().entity(id).float(slot.heading));
                    if hash != 0 {
                        call(
                            Native::TaskStartScenarioInPlaceHash,
                            Args::new().entity(id).cell(u64::from(hash)).int(-1).flag(true).int(0).float(slot.heading).flag(false),
                        );
                    } else {
                        call(
                            Native::TaskUseNearestScenarioToCoord,
                            Args::new()
                                .entity(id)
                                .vector(slot.pos)
                                .float(scenario::NEAREST_RADIUS_M)
                                .int(-1)
                                .flag(false)
                                .flag(false)
                                .flag(false)
                                .flag(false),
                        );
                    }
                    self.forget_orders();
                    self.aim = None;
                    if before != Some(hash) {
                        log!("{}: plays its player's scenario {hash:#x}{}", self.name, if hash == 0 { " (nearest world point)" } else { "" });
                    }
                    true
                }
                ScenarioStep::Hold => {
                    self.stuck.pause_for_action(now);
                    self.walker.forget();
                    self.swim_walker.forget();
                    true
                }
            }
        }
    }

    /// Lazy check for ambient/mirrored `PopVeh` or local-player vehicle proximity (`< 6.5 m`)
    /// so curb assist never vaults over parked or passing traffic hoods.
    unsafe fn near_any_vehicle(&self, here: Vec3, target: Vec3, ctx: &AvatarCtx) -> bool {
        const RADIUS_M: f32 = 6.5;
        // SAFETY: script thread; `exists` and `coords` only read live entity transforms.
        unsafe {
            let mut check = |vid: Entity| -> bool {
                exists(vid)
                    && coords(vid).is_some_and(|vp| walk::far(here, vp) < RADIUS_M || walk::far(target, vp) < RADIUS_M)
            };
            if ctx.my_vehicle.is_some_and(&mut check) {
                return true;
            }
            ctx.pop_vehicles.iter().copied().any(check)
        }
    }

    /// Exclusive `OnFootMode::Ladder` / `OnFootMode::Parkour` executor (also invoked from
    /// locomotion for post-climb settle and curb assist). Returns `true` when climb owns the tick.
    #[allow(clippy::too_many_arguments)]
    unsafe fn run_climb_mode(
        &mut self,
        id: Entity,
        slot: &RemotePlayerSlot,
        here: Vec3,
        gap: f32,
        guard: walk::MoveGuard,
        near_vehicle: bool,
        allow_curb: bool,
        prev_orders: ped_anim::OrderSnapshot,
        now: f64,
    ) -> bool {
        if !climb_sync_on() || self.on_deck {
            return false;
        }
        unsafe {
            let mut eff_flags = slot.flags;
            let mut eff_move_sub = slot.move_sub;
            if anim_v2_on()
                && let Some(dir) = self.last_actuation.trigger_climb
            {
                eff_flags |= pflag::CLIMBING;
                match dir {
                    ClimbDirective::Ladder => eff_move_sub |= mflag::LADDER,
                    ClimbDirective::Vault => eff_move_sub |= mflag::VAULTING,
                    ClimbDirective::Climb => {}
                }
            }
            let walking = allow_curb && (prev_orders.walking || self.walker.is_walking());
            let actual_speed = if eff_flags & pflag::CLIMBING == 0
                && ((!near_vehicle && self.stance.needs_speed_probe()) || (walking && walk::curb_candidate(here, slot.pos)))
            {
                velocity_of(id).map_or(f32::MAX, |v| v[0].hypot(v[1]))
            } else {
                f32::MAX
            };
            let climb = self.stance.step_climb(
                walk::ClimbObs {
                    flags: eff_flags,
                    move_sub: eff_move_sub,
                    guard,
                    here,
                    target: slot.pos,
                    vel: slot.vel,
                    heading: slot.heading,
                    walking,
                    actual_speed,
                },
                now,
            );
            if climb.settle {
                place(id, slot.pos, slot.heading);
                self.health_delta.ped_warps = self.health_delta.ped_warps.saturating_add(1);
                self.health_delta.note_gap(gap);
                self.stuck.note_relocate(now);
                self.on_tasks_cleared();
                log!("{}: left behind the obstacle after a climb (gap {gap:.1} m); put beside its player", self.name);
                return true;
            }
            if climb.climb {
                crash::push(now as u32, phase::STANCE, 0xbcae_ed0e_7626_033d, id[0]);
                if let Some(at) = climb.align_to {
                    put_keep_tasks(id, at);
                }
                if climb.ladder_cmd.is_none() || climb.align_to.is_some() {
                    call(Native::SetEntityHeading, Args::new().entity(id).float(slot.heading));
                }
                let clear_before = ped_anim::should_clear_before_climb(
                    prev_orders,
                    climb.ladder_cmd.is_some(),
                    climb.ladder_cmd.is_some_and(|c| c.instant),
                    guard.swimming,
                    asks(Native::IsPedDucking, id),
                );
                if clear_before {
                    call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                    self.crouch.on_tasks_cleared();
                }
                if let Some(lcmd) = climb.ladder_cmd {
                    // Verified 9-cell TASK_CLIMB_LADDER (`0x44c_4690`): blend (p1), fast/slide (p2),
                    // instant retry (p3), and world target vector (p6) for native up/down climbing.
                    call(
                        Native::TaskClimbLadder,
                        Args::new()
                            .entity(id)
                            .float(lcmd.blend)
                            .flag(lcmd.fast)
                            .flag(lcmd.instant)
                            .float(0.0)
                            .flag(false)
                            .vector(lcmd.target),
                    );
                } else {
                    let climb_blend = if slot.flags & pflag::SPRINT != 0 || guard.jumping || guard.falling { 3.0 } else { 2.0 };
                    call(Native::SetPedDesiredMoveBlendRatio, Args::new().entity(id).float(climb_blend));
                    call(Native::TaskClimb, Args::new().entity(id));
                }
                self.walker.forget();
                self.swim_walker.forget();
                if let Some(lcmd) = climb.ladder_cmd {
                    if !self.ladder_said || lcmd.instant {
                        self.ladder_said = true;
                        log!(
                            "{}: copies its player's ladder climb (TASK_CLIMB_LADDER, gap {gap:.1} m, swim={}, instant={}, blend={:.1}, dz={:.2})",
                            self.name,
                            guard.swimming,
                            lcmd.instant,
                            lcmd.blend,
                            slot.pos[2] - here[2],
                        );
                    }
                } else if !self.climb_said || climb.assist {
                    self.climb_said = true;
                    let kind = if climb.assist { "curb assist climb" } else { "copies its player's climb" };
                    log!("{}: {kind} (TASK_CLIMB, gap {gap:.1} m)", self.name);
                }
            } else if let Some(lcmd) = climb.ladder_cmd {
                if !self.ladder_latched_said {
                    self.ladder_latched_said = true;
                    log!("{}: ladder climb confirmed natively (blend={:.1}, fast={})", self.name, lcmd.blend, lcmd.fast);
                }
                // Already latched on the ladder: update blend/fast/direction in-place (`0x1440e0890`).
                call(
                    Native::TaskClimbLadder,
                    Args::new()
                        .entity(id)
                        .float(lcmd.blend)
                        .flag(lcmd.fast)
                        .flag(false)
                        .float(0.0)
                        .flag(false)
                        .vector(lcmd.target),
                );
                self.walker.forget();
                self.swim_walker.forget();
            }
            if let Some(at) = climb.ladder_track {
                if !self.ladder_track_said {
                    self.ladder_track_said = true;
                    log!("{}: ladder fallback 3D track engaged (gap {gap:.1} m, climbing={})", self.name, guard.climbing);
                }
                put_keep_tasks(id, at);
                call(Native::SetEntityHeading, Args::new().entity(id).float(slot.heading));
                self.walker.forget();
                self.swim_walker.forget();
            }
            if guard.climbing || guard.climbing_ladder || guard.vaulting {
                self.walker.forget();
                self.swim_walker.forget();
            }
            if climb.hold_walk {
                self.stuck.pause_for_action(now);
                return true;
            }
            false
        }
    }

    /// Exclusive `OnFootMode::Swim` executor: 3D surface, underwater, and diving sync.
    #[allow(clippy::too_many_arguments)]
    unsafe fn run_swim_mode(
        &mut self,
        id: Entity,
        slot: &RemotePlayerSlot,
        here: Vec3,
        facing: f32,
        gap: f32,
        prev_orders: ped_anim::OrderSnapshot,
        now: f64,
        tune: &Tune,
    ) {
        unsafe {
            let remote_swimming = slot.flags & pflag::SWIMMING != 0;
            let mut swim = walk::swim_plan(slot, here, facing, tune);
            // Hands off: once the engine swims the stand-in itself, stop pushing its position
            // and velocity unless it fell well behind (only while BOTH sides swim, so a stand-in
            // left in water after its player climbed out still gets pulled ashore cleanly).
            let protect_swim = if anim_v2_on() {
                self.last_guard.protect_swim
            } else {
                hands_off(HANDS_OFF_SWIM)
                    && remote_swimming
                    && (asks(Native::IsPedSwimming, id) || asks(Native::IsPedSwimmingUnderWater, id))
                    && walk::swim_engine_owns(here, slot.pos)
            };
            if protect_swim && (swim.z_blend_pos.is_some() || swim.vel_assist.is_some()) {
                swim.z_blend_pos = None;
                swim.vel_assist = None;
                self.said_hands_off(HANDS_OFF_SWIM, "the engine swims it: no position or velocity push");
            }
            if swim.pause_stuck {
                self.stuck.pause_for_action(now);
            }
            if let Some(at) = swim.z_blend_pos {
                put_keep_tasks(id, at);
                call(Native::SetEntityHeading, Args::new().entity(id).float(slot.heading));
            } else if let Some(vel) = swim.vel_assist {
                call(Native::SetEntityVelocity, Args::new().entity(id).vector(vel));
            }
            if let Some(h) = swim.face_heading {
                call(Native::SetPedDesiredHeading, Args::new().entity(id).float(h));
            }
            let go_task_ended = self.swim_walker.wants_go_status()
                && call(Native::GetScriptTaskStatus, Args::new().entity(id).cell(u64::from(loco::CMD_ID_GO_STRAIGHT)))
                    .is_some_and(|r| (r[0] as i32) >= 3);
            if swim.walk.is_none() && ped_anim::should_clear_before_swim_idle(prev_orders) {
                call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                self.on_tasks_cleared();
            } else {
                self.walker.forget();
            }
            let step = self.swim_walker.step(swim.walk, swim.blend, go_task_ended, now, tune);
            if let Some(next) = step.order {
                let mut args = Args::new().entity(id);
                for cell in walk::walk_cells(&next) {
                    args = args.cell(cell);
                }
                call(Native::TaskGoStraightToCoord, args);
            }
            if let Some(desired_blend) = step.desired_blend {
                call(Native::SetPedDesiredMoveBlendRatio, Args::new().entity(id).float(desired_blend));
            }
            if !self.swim_said && remote_swimming {
                self.swim_said = true;
                let mode = if slot.move_sub & (mflag::UNDERWATER | mflag::DIVING) != 0 { "underwater/diving" } else { "surface" };
                log!("{}: 3D swimming sync active ({mode}, gap {gap:.1} m)", self.name);
            }
        }
    }

    /// Exclusive `OnFootMode::CrouchTransition` executor: issues native
    /// `TASK_SET_CROUCH_MOVEMENT(ped, stance, true)` (`0x44c_8120`) and holds the primary
    /// task slot for 1-2 ticks until `CPedLoco` commits the stance (standing or crouching).
    unsafe fn run_crouch_transition(
        &mut self,
        id: Entity,
        want_crouch: bool,
        live_stance: Option<u32>,
        gate: TaskGate,
        prev_orders: ped_anim::OrderSnapshot,
        now: f64,
    ) {
        unsafe {
            match self.crouch.step(want_crouch, live_stance, gate.allows_crouch(), now) {
                CrouchStep::Apply { stance } => {
                    crash::push(now as u32, phase::STANCE, 0x1979_0927_da74_ab5d, id[0]);
                    if ped_anim::should_clear_before_crouch(prev_orders) {
                        call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                    }
                    call(Native::TaskSetCrouchMovement, Args::new().entity(id).int(stance).flag(true));
                    self.walker.forget();
                    if stance == 1 && !self.crouch_said {
                        self.crouch_said = true;
                        log!("{}: native crouch stance engaged (TASK_SET_CROUCH_MOVEMENT, live={live_stance:?})", self.name);
                    }
                }
                CrouchStep::Hold | CrouchStep::Idle => {}
            }
        }
    }

    /// Exclusive `OnFootMode::Jump` executor: rising-edge `TASK_JUMP` with post-climb
    /// suppression and airborne hold (never re-tasks walking mid-jump).
    #[allow(clippy::too_many_arguments)]
    unsafe fn run_jump_mode(
        &mut self,
        id: Entity,
        slot: &RemotePlayerSlot,
        here: Vec3,
        gap: f32,
        gate: TaskGate,
        prev_orders: ped_anim::OrderSnapshot,
        now: f64,
        tune: &Tune,
    ) {
        unsafe {
            let speed = slot.vel[0].hypot(slot.vel[1]).max(slot.move_speed);
            let near = gap <= walk::STANCE_NEAR_M;
            let act = if !self.on_deck && anim_v2_on() && self.last_actuation.wire_mode {
                self.jump.step_layered(
                    slot.flags & pflag::JUMPING != 0,
                    true,
                    self.last_actuation.trigger_jump_id,
                    self.last_actuation.jump_active_from_wire,
                    near,
                    gate,
                    now,
                )
            } else {
                self.jump.step(slot.flags & pflag::JUMPING != 0, near, gate, now)
            };
            let live_blend = walk::move_blend(slot, here, tune);
            if act.trigger {
                crash::push(now as u32, phase::STANCE, 0xfb1f_984e_f51b_f79e, id[0]);
                // Break only TaskStandStill(-1) before TASK_JUMP; clearing while running zeroes momentum.
                if ped_anim::should_clear_before_jump(prev_orders) {
                    call(Native::ClearPedTasks, Args::new().entity(id).flag(false));
                }
                if let Some(blend) = live_blend
                    && speed >= walk::STAND_SPEED
                {
                    call(Native::SetPedDesiredMoveBlendRatio, Args::new().entity(id).float(blend));
                }
                call(Native::TaskJump, Args::new().entity(id));
                self.walker.forget();
                self.crouch.on_tasks_cleared();
            }
            if (act.hold_walk || gate.jumping)
                && speed >= walk::STAND_SPEED
                && let Some(blend) = live_blend
            {
                call(Native::SetPedDesiredMoveBlendRatio, Args::new().entity(id).float(blend));
            }
        }
    }

    /// Exclusive `OnFootMode::Locomotion` executor: long-horizon native `TASK_GO_STRAIGHT_TO_COORD`,
    /// continuous blend, `SET_PED_MOVE_RATE_OVERRIDE` (`<= 1.15x`), native `TASK_ACHIEVE_HEADING`
    /// in-place turns, `GET_SCRIPT_TASK_STATUS` liveness, and bounded task-preserving soft convergence.
    #[allow(clippy::too_many_arguments)]
    unsafe fn drive_locomotion(
        &mut self,
        id: Entity,
        slot: &RemotePlayerSlot,
        mut here: Vec3,
        _gap: f32,
        gate: TaskGate,
        now: f64,
        tune: &Tune,
        reviving_target: Option<Vec3>,
        local_pos: Option<Vec3>,
        on_deck: bool,
    ) {
        unsafe {
            if !gate.allows_locomotion() {
                return;
            }
            let Some(mut facing) = heading(id) else { return };

            // Stuck recovery (suppressed during post-vehicle-exit grace so TaskLeaveVehicle never warps sideways).
            if self.stuck.vehicle_grace_active(now) {
                self.stuck.reset();
            } else {
                let live_speed = velocity_of(id).map(|v| v[0].hypot(v[1]));
                let stuck_obs = walk::StuckObs {
                    here,
                    target: slot.pos,
                    walking: self.walker.is_walking(),
                    live_speed,
                    blocker_pos: local_pos,
                };
                if self.stuck.step_observed(stuck_obs, now) {
                    let stuck_gap = walk::far(here, slot.pos);
                    if stuck_gap <= walk::SOFT_CONVERGE_MAX_GAP_M {
                        put_keep_tasks(id, slot.pos);
                        if stuck_gap >= walk::STUCK_GAP_M {
                            call(Native::SetEntityHeading, Args::new().entity(id).float(slot.heading));
                            facing = slot.heading;
                        }
                        self.forget_orders();
                        self.health_delta.stuck_warps = self.health_delta.stuck_warps.saturating_add(1);
                        self.health_delta.note_gap(stuck_gap);
                        if let Some(n) = self.stuck.log_due(now) {
                            log!("{}: stuck recovery relocate ({n}x, gap {stuck_gap:.1} m)", self.name);
                        }
                        // Same-tick FootWalker reconcile from the relocated spot so stale GoStraight
                        // orders do not pull backward or pop for one frame.
                        here = slot.pos;
                    } else {
                        teleport_ped(id, slot.pos, slot.heading);
                        self.on_tasks_cleared();
                        self.health_delta.stuck_warps = self.health_delta.stuck_warps.saturating_add(1);
                        self.health_delta.note_gap(stuck_gap);
                        if let Some(n) = self.stuck.log_due(now) {
                            log!("{}: stuck recovery relocate ({n}x, gap {stuck_gap:.1} m)", self.name);
                        }
                        return;
                    }
                }
            }

            let _ = on_deck;
            self.swim_walker.forget();
            let go_task_ended = self.walker.wants_go_status()
                && call(Native::GetScriptTaskStatus, Args::new().entity(id).cell(u64::from(loco::CMD_ID_GO_STRAIGHT)))
                    .is_some_and(|r| (r[0] as i32) >= 3);
            let turn_task_ended = self.walker.wants_turn_status()
                && call(Native::GetScriptTaskStatus, Args::new().entity(id).cell(u64::from(loco::CMD_ID_ACHIEVE_HEADING)))
                    .is_some_and(|r| (r[0] as i32) >= 3);

            // Face downed teammate cleanly while reviving, otherwise follow remote heading.
            let target_heading = reviving_target
                .and_then(|downed_pos| {
                    let dx = downed_pos[0] - here[0];
                    let dy = downed_pos[1] - here[1];
                    (dx.hypot(dy) > 0.15).then(|| (-dx).atan2(dy))
                })
                .unwrap_or(slot.heading);

            let plan = self.walker.step(
                &FootObs {
                    here,
                    facing,
                    target_pos: slot.pos,
                    target_vel: slot.vel,
                    target_heading,
                    target_move_speed: slot.move_speed,
                    sprinting: slot.flags & pflag::SPRINT != 0,
                    crouching: (slot.flags & pflag::CROUCH != 0)
                        || (anim_v2_on() && self.last_actuation.want_crouch_override == Some(true))
                        || reviving_target.is_some(),
                    paused: (slot.flags & pflag::PAUSED != 0) || (anim_v2_on() && self.last_actuation.paused_frozen),
                    go_task_ended,
                    turn_task_ended,
                    now_ms: now,
                },
                tune,
            );

            if let Some(rate) = plan.move_rate {
                call(Native::SetPedMoveRateOverride, Args::new().entity(id).float(rate));
            }
            if let Some(blend) = plan.desired_blend {
                call(Native::SetPedDesiredMoveBlendRatio, Args::new().entity(id).float(blend));
            }
            match plan.order {
                FootOrder::None => {}
                FootOrder::GoStraight(go) => {
                    let mut args = Args::new().entity(id);
                    for cell in go.cells() {
                        args = args.cell(cell);
                    }
                    call(Native::TaskGoStraightToCoord, args);
                    if let Some(blend) = plan.desired_blend {
                        call(Native::SetPedDesiredMoveBlendRatio, Args::new().entity(id).float(blend));
                    }
                }
                FootOrder::AchieveHeading { heading: h, timeout_ms } => {
                    call(Native::TaskAchieveHeading, Args::new().entity(id).float(h).int(timeout_ms));
                }
                FootOrder::StandStill => {
                    call(Native::TaskStandStill, Args::new().entity(id).int(-1));
                }
            }
            if let Some(h) = plan.desired_heading {
                call(Native::SetPedDesiredHeading, Args::new().entity(id).float(h));
            }
        }
    }

    unsafe fn dress_like_remote(&mut self, ped: usize, app: &OutfitSnapshot, now: f64) {
        let count = usize::from(app.count).min(MAX_OUTFIT_ITEMS);
        if !rt::can_outfit_items() || now < self.appearance_next_ms || app.hash == 0 || count == 0 || app.model != self.model {
            return;
        }
        let remote: Vec<(u32, u32)> = app.items[..count].iter().map(|it| (it.item, it.palette)).collect();
        unsafe {
            if self.dressing.wants_plan(app.hash, now) {
                let here = if rt::has_metaped_layers(ped) { rt::metaped_items(ped) } else { None };
                let Some(here) = here else {
                    self.appearance_next_ms = now + 250.0;
                    return;
                };
                let kinds = rt::probe_outfit_item_kinds(self.model, &remote);
                let p = self.dressing.plan_with_kinds(app.hash, &remote, &here.items, here.layers, now, |item| {
                    remote
                        .iter()
                        .position(|&r| r == item)
                        .and_then(|i| kinds.get(i).copied())
                        .unwrap_or(outfit::ItemKind::Unapplicable)
                });
                log!(
                    "{}: outfit sync (hash {:#x}, pass {}): {} remote, {} present, {} to layer, {} over budget, {} unapplicable (layers {}/{})",
                    self.name,
                    app.hash,
                    p.pass,
                    p.wanted,
                    p.already,
                    p.to_apply,
                    p.over_budget,
                    p.skipped_unapplicable,
                    p.layers,
                    outfit::MAX_PED_LAYERS
                );
            }
            match self.dressing.step(now) {
                OutfitStep::Nothing => {}
                OutfitStep::Apply(batch) => {
                    let (handed, _skipped, capped) = rt::apply_appearance_items(ped, self.model, &batch);
                    if capped {
                        self.dressing.stop(now);
                        log!("{}: outfit sync stopped at {}-layer cap ({handed} applied)", self.name, outfit::MAX_PED_LAYERS);
                    }
                }
                OutfitStep::Verify => {
                    let Some(here) = rt::metaped_items(ped) else {
                        let _ = self.dressing.verified(outfit::Verified::default(), outfit::MAX_PED_LAYERS, now);
                        return;
                    };
                    let v = outfit::verify(&remote, &here.items);
                    match self.dressing.verified(v, here.layers, now) {
                        outfit::VerifyOutcome::Verified => {
                            log!("{}: outfit verified {}/{} items ({} layers)", self.name, v.present, v.wanted, here.layers);
                        }
                        outfit::VerifyOutcome::RetryScheduled { next_pass, present, wanted, missing, wrong_colour, layers, .. } => {
                            log!(
                                "{}: outfit partial {present}/{wanted} items ({missing} missing, {wrong_colour} wrong colour, {layers}/{} layers); scheduling bounded retry pass {next_pass}/{}",
                                self.name,
                                outfit::MAX_PED_LAYERS,
                                outfit::MAX_PASSES
                            );
                        }
                        outfit::VerifyOutcome::CappedRecheckScheduled { present, wanted, missing, wrong_colour, layers, .. } => {
                            log!(
                                "{}: outfit capped at {layers}/{} layers ({present}/{wanted} items, {missing} missing, {wrong_colour} wrong colour); scheduling 1 read-only settle recheck",
                                self.name,
                                outfit::MAX_PED_LAYERS
                            );
                        }
                        outfit::VerifyOutcome::CappedIncomplete {
                            present,
                            wanted,
                            missing,
                            wrong_colour,
                            skipped_unapplicable,
                            layers,
                        } => {
                            log!(
                                "{}: outfit incomplete (layer-capped {layers}/{}): {present}/{wanted} items ({missing} missing, {wrong_colour} wrong colour, {skipped_unapplicable} unapplicable)",
                                self.name,
                                outfit::MAX_PED_LAYERS
                            );
                        }
                        outfit::VerifyOutcome::IncompleteExhausted {
                            present,
                            wanted,
                            missing,
                            wrong_colour,
                            skipped_unapplicable,
                            layers,
                        } => {
                            log!(
                                "{}: outfit incomplete (bounded retries exhausted): {present}/{wanted} items ({missing} missing, {wrong_colour} wrong colour, {skipped_unapplicable} unapplicable, {layers}/{} layers)",
                                self.name,
                                outfit::MAX_PED_LAYERS
                            );
                        }
                    }
                }
            }
        }
    }
}

// ---- Map blips & shared waypoints ----

struct OnMap {
    keeper: Keeper,
    style: Option<u32>,
    tried_ms: f64,
    blips: Vec<(u8, i32)>,
    waypoint_style: Option<u32>,
    waypoint_tried_ms: f64,
    waypoints: Vec<(u8, i32, Vec3)>,
    moved_ms: f64,
}

impl Default for OnMap {
    fn default() -> OnMap {
        OnMap {
            keeper: Keeper::default(),
            style: None,
            tried_ms: f64::MIN,
            blips: Vec::new(),
            waypoint_style: None,
            waypoint_tried_ms: f64::MIN,
            waypoints: Vec::new(),
            moved_ms: f64::MIN,
        }
    }
}

unsafe fn remove_blip(blip: i32) {
    let mut handle = blip as u32 as u64;
    unsafe { call(Native::RemoveBlip, Args::new().cell(&raw mut handle as u64)) };
}

unsafe fn blip_exists(blip: i32) -> bool {
    unsafe { call(Native::DoesBlipExist, Args::new().int(blip)) }.is_some_and(|r| r[0] & 1 != 0)
}

unsafe fn make_blip(style: u32, at: Vec3) -> Option<i32> {
    unsafe {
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
    }
}

unsafe fn add_blip(map: &mut OnMap, at: Vec3, now: f64) -> Option<i32> {
    unsafe {
        if let Some(style) = map.style {
            return make_blip(style, at);
        }
        if now - map.tried_ms < STYLES_AGAIN_MS {
            return None;
        }
        for (name, style) in BLIP_STYLES {
            if let Some(blip) = make_blip(style, at) {
                log!("remote players on map using blip style {name}");
                map.style = Some(style);
                return Some(blip);
            }
        }
        map.tried_ms = now;
        None
    }
}

unsafe fn add_waypoint_blip(map: &mut OnMap, at: Vec3, now: f64) -> Option<i32> {
    unsafe {
        if let Some(style) = map.waypoint_style {
            return make_blip(style, at);
        }
        if now - map.waypoint_tried_ms < STYLES_AGAIN_MS {
            return None;
        }
        for (name, style) in waypoint_styles(map.style) {
            if let Some(blip) = make_blip(style, at) {
                log!("remote waypoints on map using blip style {name}");
                map.waypoint_style = Some(style);
                return Some(blip);
            }
        }
        map.waypoint_tried_ms = now;
        None
    }
}

unsafe fn show_waypoints(map: &mut OnMap, slots: &[RemotePlayerSlot], wanted: bool, now: f64) {
    unsafe {
        map.waypoints.retain(|(_, blip, _)| blip_exists(*blip));
        let want: Vec<(u8, Vec3)> = if wanted {
            slots.iter().filter_map(|s| s.waypoint.get().map(|at| (s.player_id, at))).collect()
        } else {
            Vec::new()
        };
        let have: Vec<(u8, Vec3)> = map.waypoints.iter().map(|(p, _, at)| (*p, *at)).collect();
        for step in plan_waypoint_blips(&have, &want) {
            match step {
                WaypointBlip::Add { player, at } => {
                    if let Some(blip) = add_waypoint_blip(map, at, now) {
                        map.waypoints.push((player, blip, at));
                    }
                }
                WaypointBlip::Move { index, at } => {
                    call(Native::SetBlipCoords, Args::new().int(map.waypoints[index].1).vector(at));
                    map.waypoints[index].2 = at;
                }
                WaypointBlip::Remove { index } => {
                    let (_, blip, _) = map.waypoints.remove(index);
                    remove_blip(blip);
                }
            }
        }
    }
}

unsafe fn show_on_map(map: &mut OnMap, slots: &[RemotePlayerSlot], blips_on: bool, waypoints_on: bool, now: f64) {
    if !blips_on && !waypoints_on && map.blips.is_empty() && map.waypoints.is_empty() {
        return;
    }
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
        let shown = |player: u8| blips_on && slots.iter().any(|s| s.player_id == player);
        for (player, blip) in &map.blips {
            if !shown(*player) {
                remove_blip(*blip);
            }
        }
        map.blips.retain(|(p, _)| shown(*p));
        if now - map.moved_ms < BLIPS_EVERY_MS {
            return;
        }
        map.moved_ms = now;
        crash::push(now as u32, phase::WAYPOINTS, slots.len() as u64, u64::from(waypoints_on));
        show_waypoints(map, slots, waypoints_on, now);
        if !blips_on {
            return;
        }
        for slot in slots {
            let at = blip_at(slot);
            match map.blips.iter().position(|(p, _)| *p == slot.player_id) {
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

// ---- Authoritative world clock & weather ----

struct LocalSky {
    weather: u32,
    wind_speed: f32,
    rain: f32,
}

unsafe fn read_local_sky() -> Option<LocalSky> {
    unsafe {
        let clock = |n| call(n, Args::new()).map(|r| r[0] as i32);
        let (h, m, s) = (clock(Native::GetClockHours)?, clock(Native::GetClockMinutes)?, clock(Native::GetClockSeconds)?);
        let (mut weather, mut next, mut mix) = (0u32, 0u32, 0f32);
        call(
            Native::GetCurrWeatherState,
            Args::new().cell(&raw mut weather as u64).cell(&raw mut next as u64).cell(&raw mut mix as u64),
        )?;
        let level = |n| call(n, Args::new()).map(float_of).filter(|v| v.is_finite());
        // A sane clock read tells the title's world is up (the clock itself is held by PAUSE_CLOCK).
        ((0..24).contains(&h) && (0..60).contains(&m) && (0..60).contains(&s)).then(|| LocalSky {
            weather,
            wind_speed: level(Native::GetWindSpeed).map_or(0.0, |w| w.clamp(0.0, 50.0)),
            rain: level(Native::GetRainLevel).map_or(-1.0, |r| r.clamp(0.0, 1.0)),
        })
    }
}

unsafe fn apply_sky(p: SkyPlan) {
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

unsafe fn sync_authoritative_world(g: &mut Game, world: &AuthoritativeWorld) {
    let Some(here) = &g.local_sky else { return };
    // The clock itself is held by `Fight::clock_tick` (paused, set once a second).
    unsafe {
        let plan = g.sky.plan(
            Sky { wind_speed: here.wind_speed, wind_dir: f32::NAN, rain: here.rain },
            Sky { wind_speed: world.wind_speed, wind_dir: world.wind_dir, rain: world.rain },
        );
        apply_sky(plan);
        if world.weather_hash != 0 && (here.weather != world.weather_hash || !g.weather_held) {
            if !g.weather_held {
                log!("clock & weather synced to coop-server ({:02}:{:02}, weather {:#x})", world.clock_hour, world.clock_min, world.weather_hash);
            }
            call(
                Native::SetCurrWeatherState,
                Args::new()
                    .cell(u64::from(world.weather_hash))
                    .cell(u64::from(world.weather_hash))
                    .float(0.0)
                    .flag(true),
            );
            g.weather_held = true;
        }
    }
}

unsafe fn release_authoritative_world(g: &mut Game) {
    if !g.weather_held {
        return;
    }
    g.weather_held = false;
    if let Some(here) = &g.local_sky {
        unsafe {
            call(
                Native::SetCurrWeatherState,
                Args::new()
                    .cell(u64::from(here.weather))
                    .cell(u64::from(here.weather))
                    .float(0.0)
                    .flag(false),
            );
        }
    }
    unsafe { apply_sky(g.sky.release()) };
    log!("clock & weather returned to local game");
}

// ---- Local player sampling ----

fn compute_speed(was: &mut Option<(f64, Vec3)>, now: f64, at: Vec3) -> Vec3 {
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

fn aim_point_from_cam(pos: Vec3, rot_rad: Vec3, dist: f32) -> Vec3 {
    let cp = rot_rad[0].cos();
    let dir = [-rot_rad[2].sin() * cp, rot_rad[2].cos() * cp, rot_rad[0].sin()];
    [pos[0] + dir[0] * dist, pos[1] + dir[1] * dist, pos[2] + dir[2] * dist]
}

/// Where the local player aims (or fires from the hip): what they are locked on to or
/// free-aim at (`aiming`), else a point [`AIM_DIST_M`] along the gameplay camera.
///
/// # Safety
/// On the script thread.
unsafe fn sample_aim(player: i32, locked: bool, aiming: bool, pos: Vec3) -> Option<Vec3> {
    // SAFETY: script thread; the player-target and camera commands as their handlers read them.
    unsafe {
        let target_at = if aiming {
            let mut target: Entity = [0, 0];
            let how = if locked { Native::GetPlayerTargetEntity } else { Native::GetEntityPlayerIsFreeAimingAt };
            let on = call(how, Args::new().int(player).cell(&raw mut target as u64)).is_some_and(|r| r[0] as u8 != 0);
            if on && target != [0, 0] && exists(target) { coords(target).filter(|t| walk::far(*t, pos) >= AIM_SELF_M) } else { None }
        } else {
            None
        };
        let cam_at = call(Native::GetGameplayCamCoord, Args::new())
            .map(vector_of)
            .zip(call(Native::GetGameplayCamRot, Args::new().int(2)).map(vector_of))
            .map(|(p, r)| aim_point_from_cam(p, r, AIM_DIST_M));
        target_at.or(cam_at).filter(|v| v.iter().all(|c| c.is_finite() && c.abs() <= 20_000.0))
    }
}

/// The local player's scenario, looked at every [`scenario::SAMPLE_EVERY_MS`] (cached between
/// looks): `Some(hash)` while one runs (0: an unnamed world scenario point).
///
/// # Safety
/// On the script thread.
unsafe fn sample_scenario(local: &mut LocalScenario, me: Entity, able: bool, now: f64) -> Option<u32> {
    if !able {
        local.clear();
        return None;
    }
    if !local.due(now) {
        return local.current();
    }
    // SAFETY: script thread; IS_PED_USING_ANY_SCENARIO (3 cells), PED_HAS_USE_SCENARIO_TASK (2),
    // GET_SCENARIO_POINT_TYPE_PED_IS_USING (2) and IS_PED_USING_SCENARIO_HASH (3).
    unsafe {
        let using = call(Native::IsPedUsingAnyScenario, Args::new().entity(me).int(0)).is_some_and(|r| r[0] as u8 != 0)
            || asks(Native::PedHasUseScenarioTask, me);
        let seen = using.then(|| {
            let h = call(Native::GetScenarioPointTypePedIsUsing, Args::new().entity(me)).map_or(0, |r| r[0] as u32);
            if h != 0 {
                return h;
            }
            scenario::probe_order(local.last_probed())
                .find(|cand| call(Native::IsPedUsingScenarioHash, Args::new().entity(me).cell(u64::from(*cand))).is_some_and(|r| r[0] as u8 != 0))
                .unwrap_or(0)
        });
        let before = local.current();
        local.seen(seen, now);
        if seen != before {
            match seen {
                Some(h) => log!("local player: scenario {h:#x}{} (shown to the others)", if h == 0 { " (unnamed world point)" } else { "" }),
                None => log!("local player: scenario ended"),
            }
        }
        seen
    }
}

/// Separate-hash native layer fields sampled alongside [`LocalSnapshot`] so Option B's
/// [`LocalAnimProducer`] never suffers `scenario_hash` multiplexing collisions at the source.
#[derive(Debug, Clone, Copy, Default)]
struct LocalAnimExtra {
    live_clipset: u32,
    in_cover: bool,
    reloading: bool,
    shooting: bool,
    live_melee_hash: u32,
    scenario_active: bool,
    scenario_hash: u32,
    climbing_ladder: bool,
    vaulting: bool,
    climbing: bool,
    underwater: bool,
    diving: bool,
}

unsafe fn sample_local(g: &mut Game, me: Entity, story: Story, now: f64) -> Option<(LocalSnapshot, LocalAnimExtra)> {
    unsafe {
        let raw_pos = coords(me)?;
        // Never publish transient sky-park coordinates (`z >= 1000 m`) during custom
        // character swaps when the original story ped is briefly restored from `PARK_Z`.
        let pos = if protagonist::is_playable_pos(raw_pos) {
            g.last_playable_pos = Some(raw_pos);
            raw_pos
        } else if let Some(last) = g.last_playable_pos {
            last
        } else {
            raw_pos
        };
        let heading = heading(me)?;
        let gone = compute_speed(&mut g.was_pos, now, pos);
        let vel = physics_velocity_of(me).or_else(|| velocity_of(me)).unwrap_or(gone);
        let move_speed = vel[0].hypot(vel[1]);
        let health = call(Native::GetEntityHealth, Args::new().entity(me)).map_or(0, |r| r[0] as i32);
        let max_health = call(Native::GetPedMaxHealth, Args::new().entity(me))
            .map(|r| r[0] as i32)
            .filter(|m| *m > 0)
            .or_else(|| call(Native::GetEntityMaxHealth, Args::new().entity(me)).map(|r| r[0] as i32))
            .unwrap_or(0);
        // The hidden co-op cushion never shows: teammates see 0..most like the bar.
        let (health, max_health) = g.fight.visible_health(me, health, max_health);
        let downed = g.fight.is_downed();
        let model_key = model_of(me);
        let outfit_hash = rt::ped_of(me).map_or(0, |ped| rt::outfit_of(ped));
        let weapon_hash = held_weapon(me);

        let mut flags = 0u16;
        let mut move_sub = 0u8;
        let in_any_veh = call(Native::IsPedInAnyVehicle, Args::new().entity(me).flag(false).flag(false).flag(false))
            .is_some_and(|r| r[0] as u8 != 0);
        let loco_crouched = !in_any_veh && rt::ped_loco_stance(me).is_some_and(|st| matches!(st, 1 | 2 | 4));
        if loco_crouched || asks(Native::IsPedDucking, me) {
            flags |= pflag::CROUCH;
        }
        if asks(Native::IsPedSprinting, me) {
            flags |= pflag::SPRINT;
        }
        let dead_or_fading = downed
            || asks(Native::IsEntityDead, me)
            || asks(Native::IsPedDeadOrDying, me)
            || g.fight.respawn_fade_holding();
        if dead_or_fading {
            // Co-op Downed, engine death/dying, and post-death hospital black-fade gap are all
            // published consistently as DEAD with health 0 so peers never see 1-tick alive flaps.
            flags |= pflag::DEAD;
        }
        if asks(Native::IsPedJumping, me) || (!in_any_veh && asks(Native::IsEntityInAir, me) && vel[2] > 1.8) {
            flags |= pflag::JUMPING;
        }
        if asks(Native::IsPedFalling, me) {
            flags |= pflag::FALLING;
        }
        let swimming = !in_any_veh
            && (asks(Native::IsPedSwimming, me)
                || asks(Native::IsPedSwimmingUnderWater, me)
                || asks(Native::IsPedDiving, me));
        if swimming {
            flags |= pflag::SWIMMING;
            let submerged = call(Native::GetEntitySubmergedLevel, Args::new().entity(me)).map_or(0.0, float_of);
            if asks(Native::IsPedSwimmingUnderWater, me) || submerged >= walk::SWIM_SUBMERGED_UNDERWATER {
                move_sub |= mflag::UNDERWATER;
            }
            if asks(Native::IsPedDiving, me) {
                move_sub |= mflag::DIVING;
            }
        }
        if in_any_veh {
            flags |= pflag::IN_VEHICLE;
        }
        flags |= story.pose_bits();
        let live_melee_hash_raw = if !in_any_veh { rt::active_melee_action_hash(me) } else { 0 };
        if live_melee_hash_raw != 0
            || call(Native::IsPedPerformingMeleeAction, Args::new().entity(me).int(-1).int(0)).is_some_and(|r| r[0] as u8 != 0)
        {
            flags |= pflag::MELEE;
        }
        // Fences, high walls, ledges and ladders: copied by the stand-ins (TASK_CLIMB / TASK_CLIMB_LADDER).
        let ped_climbing = !in_any_veh && asks(Native::IsPedClimbing, me);
        let vaulting = !in_any_veh && asks(Native::IsPedVaulting, me);
        // Use the native ladder predicate only (never a vertical-velocity heuristic, which
        // misclassifies wall/porch vaults as ladders and sends `TASK_CLIMB_LADDER` on fences).
        let climbing_ladder = !in_any_veh && !vaulting && asks(Native::IsPedClimbingLadder, me);
        let climbing = climbing_ladder || vaulting || ped_climbing;
        if climbing {
            flags |= pflag::CLIMBING;
            if climbing_ladder {
                move_sub |= mflag::LADDER;
            }
            if vaulting {
                move_sub |= mflag::VAULTING;
            }
        }

        let in_cover = !in_any_veh
            && !downed
            && call(Native::IsPedInCover, Args::new().entity(me).flag(false).flag(false))
                .is_some_and(|r| r[0] as u8 != 0);
        if in_cover {
            move_sub |= mflag::IN_COVER;
        }
        if !in_any_veh && !downed && asks(Native::IsPedUsingActionMode, me) {
            move_sub |= mflag::ACTION_MODE;
        }
        let gun = is_gun(weapon_hash);
        if flags & pflag::MELEE != 0 || (!gun && asks(Native::IsPedInMeleeCombat, me)) {
            g.local_melee_ms = now;
        }
        let mut aim_at = [0.0f32; 3];
        let mut shooting = false;
        let reloading_native = !downed && gun && asks(Native::IsPedReloading, me);
        if gun {
            let player = call(Native::GetPlayerIndex, Args::new()).map_or(0, |r| r[0] as i32);
            let locked = asks_player(Native::IsPlayerTargettingAnything, player);
            let aiming = locked || asks_player(Native::IsPlayerFreeAiming, player);
            // Hip fire too: every shot (and 400 ms after) carries where it went, so stand-ins raise the gun.
            shooting = asks(Native::IsPedShooting, me);
            if combat::sends_aim(aiming, true, shooting, now - g.last_local_shot_ms)
                && let Some(pt) = sample_aim(player, locked, aiming, pos)
            {
                flags |= pflag::AIM;
                aim_at = pt;
            }
        }

        // The exact move being thrown (jab, hook, kick, bat swing, bag combo): its action-result
        // hash rides `scenario_hash` while MELEE is set (the two flags never coexist).
        let melee = flags & pflag::MELEE != 0;
        let live_melee_hash = if melee { live_melee_hash_raw } else { 0 };
        if melee && live_melee_hash != 0 && g.last_logged_melee_hash != live_melee_hash && g.melee_hashes_logged < 8 {
            g.last_logged_melee_hash = live_melee_hash;
            g.melee_hashes_logged += 1;
            log!("local melee action hash: {live_melee_hash:#010x} (weapon {weapon_hash:#010x})");
        }
        if melee && combat::is_unarmed(weapon_hash) {
            rt::observe_unarmed_melee_action(live_melee_hash);
        }
        let melee_hash = g.local_melee_action.step(melee, live_melee_hash);

        // Cigarettes, coffee, phones, benches, workouts: the title's ped scenarios.
        let scenario_able = !in_any_veh && !downed && flags & (pflag::DEAD | pflag::SWIMMING | pflag::CLIMBING | pflag::MELEE) == 0;
        let sampled_scenario = sample_scenario(&mut g.local_scenario, me, scenario_able, now);
        let mut scenario_hash = match sampled_scenario {
            Some(h) => {
                flags |= pflag::SCENARIO;
                h
            }
            None if melee => melee_hash,
            None => 0,
        };

        // Active movement clipset (`CPedMotionData` -> `SET_PED_MOVEMENT_CLIPSET`):
        // carries crouch-walk, stealth, injured, or custom locomotion clipsets cleanly.
        let live_clipset = if !in_any_veh && !downed { rt::ped_movement_clipset(me) } else { 0 };
        if live_clipset != 0 {
            let crouching = flags & pflag::CROUCH != 0;
            if crouching {
                rt::observe_crouch_clipset(live_clipset);
            }
            if g.last_logged_clipset != live_clipset && g.clipsets_logged < 8 {
                g.last_logged_clipset = live_clipset;
                g.clipsets_logged += 1;
                log!("local movement clipset: {live_clipset:#010x} (crouch={crouching})");
            }
            if flags & pflag::HASH_CARRIERS == 0 {
                move_sub |= mflag::CLIPSET;
                scenario_hash = live_clipset;
            }
        }

        // Read-only task-tree probe: logs which native tasks the local player's ped runs
        // (evidence for native task replication). Never writes to the game.
        if task_probe_on() && now - g.task_probe_last_ms >= TASK_PROBE_EVERY_MS {
            g.task_probe_last_ms = now;
            let snap = rt::task_tree_snapshot(me);
            g.task_sig = snap.as_ref().map(task_mirror::signature).unwrap_or_default();
            if let Some(snap) = &snap
                && let Some(line) = g.task_logger.observe(now, flags, move_speed, snap)
            {
                log!("{line}");
            }
        } else if !task_probe_on() {
            g.task_sig = coop_proto::TaskSig::default();
        }

        let extra = LocalAnimExtra {
            live_clipset,
            in_cover,
            reloading: reloading_native || g.task_sig.contains(task_mirror::TASK_RELOAD),
            shooting,
            live_melee_hash: melee_hash,
            scenario_active: sampled_scenario.is_some(),
            scenario_hash: sampled_scenario.unwrap_or(0),
            climbing_ladder,
            vaulting,
            climbing: ped_climbing,
            underwater: move_sub & mflag::UNDERWATER != 0,
            diving: move_sub & mflag::DIVING != 0,
        };
        Some((
            LocalSnapshot {
                valid: 1,
                time_ms: (now as u32).max(1),
                flags,
                health: if dead_or_fading { 0 } else { health.clamp(0, 65535) as u16 },
                max_health: max_health.clamp(0, 65535) as u16,
                weapon_hash,
                pos,
                vel,
                heading,
                move_speed,
                aim_at,
                outfit_hash,
                model_key,
                scenario_hash,
                move_sub,
                tasks: task_slot(&g.task_sig),
                ..LocalSnapshot::default()
            },
            extra,
        ))
    }
}

/// Copies a task signature into its shared-memory slot.
fn task_slot(sig: &coop_proto::TaskSig) -> coop_ipc::TaskSigSlot {
    const _: () = assert!(coop_proto::MAX_TASK_SIG == coop_ipc::MAX_TASK_SIG);
    let ids = sig.as_slice();
    let mut slot = coop_ipc::TaskSigSlot { len: ids.len() as u8, ..coop_ipc::TaskSigSlot::default() };
    slot.ids[..ids.len()].copy_from_slice(ids);
    slot
}

unsafe fn secondary_info(me: Entity) -> Option<(Entity, u64, u32)> {
    unsafe {
        let other = rt::secondary_ped()?;
        if other == me || !exists(other) {
            return None;
        }
        let m = model_of(other);
        (m != 0).then(|| (other, m, rt::ped_of(other).map_or(0, |p| rt::outfit_of(p))))
    }
}

fn log_dedup(e: DedupEvent) {
    match e {
        DedupEvent::Nothing => {}
        DedupEvent::Parked { saved, .. } => log!("secondary NPC parked (was at {saved:.1?})"),
        DedupEvent::Restored { to, .. } => log!("secondary NPC restored at {to:.1?}"),
        DedupEvent::Vanished { .. } => log!("parked secondary NPC vanished"),
        DedupEvent::Reclaimed { .. } => log!("game reclaimed parked secondary NPC; backing off"),
    }
}

fn log_switch(e: SwitchEvent) {
    match e {
        SwitchEvent::Nothing => {}
        SwitchEvent::Loading { role, model } => log!("role switch: loading {} ({model:#x})", protagonist::role_name(role)),
        SwitchEvent::Switched { role, model, .. } => log!("role switch: active as {} ({model:#x})", protagonist::role_name(role)),
        SwitchEvent::Restored { reason, .. } => log!("role switch: original ped restored ({reason})"),
        SwitchEvent::Failed { reason } => log!("role switch: skipped ({reason})"),
    }
}

// ---- Script-thread 3rd-person Bot camera adapter ----

struct LiveCam;

impl CamWorld for LiveCam {
    fn create_camera(&mut self, cam_hash: u32, active: bool) -> i32 {
        // SAFETY: script thread; verified 2-cell CREATE_CAMERA handler (`0x3cc_fe80`).
        unsafe { call(Native::CreateCamera, Args::new().cell(u64::from(cam_hash)).flag(active)) }
            .map_or(-1, |r| r[0] as i32)
    }

    fn does_cam_exist(&mut self, cam: i32) -> bool {
        // SAFETY: script thread; verified 1-cell DOES_CAM_EXIST handler (`0x3cd_0250`).
        unsafe { call(Native::DoesCamExist, Args::new().int(cam)) }.is_some_and(|r| r[0] as u8 != 0)
    }

    fn set_cam_active(&mut self, cam: i32, active: bool) {
        // SAFETY: script thread; verified 2-cell SET_CAM_ACTIVE handler (`0x3cd_64a0`).
        unsafe { call(Native::SetCamActive, Args::new().int(cam).flag(active)) };
    }

    fn set_cam_coord(&mut self, cam: i32, pos: Vec3, cut_pos: bool) {
        // SAFETY: script thread; verified 4-cell SET_CAM_COORD handler (`0x3cd_6540`).
        unsafe { call(Native::SetCamCoord, Args::new().int(cam).vector(pos).flag(cut_pos)) };
    }

    fn set_cam_fov(&mut self, cam: i32, fov_deg: f32) {
        // SAFETY: script thread; verified 2-cell SET_CAM_FOV handler (`0x3cd_6640`).
        unsafe { call(Native::SetCamFov, Args::new().int(cam).float(fov_deg)) };
    }

    fn point_cam_at_coord(&mut self, cam: i32, look_at: Vec3) {
        // SAFETY: script thread; verified 3-cell POINT_CAM_AT_COORD handler (`0x3cd_5500`).
        unsafe { call(Native::PointCamAtCoord, Args::new().int(cam).vector(look_at)) };
    }

    fn render_script_cams(&mut self, render: bool, ease: bool, ease_ms: i32) {
        // SAFETY: script thread; verified 6-cell RENDER_SCRIPT_CAMS handler (`0x3cd_5ee0`).
        unsafe {
            call(
                Native::RenderScriptCams,
                Args::new().flag(render).flag(ease).int(ease_ms).flag(true).flag(false).int(0),
            );
        }
    }

    fn destroy_cam(&mut self, cam: i32, destroy_globally: bool) {
        // SAFETY: script thread; verified 2-cell DESTROY_CAM handler (`0x3cd_00e0`).
        unsafe { call(Native::DestroyCam, Args::new().int(cam).flag(destroy_globally)) };
    }

    fn gameplay_cam_fov(&mut self) -> Option<f32> {
        // SAFETY: script thread; verified 0-cell GET_GAMEPLAY_CAM_FOV handler (`0x3cd_1ea0`).
        unsafe { call(Native::GetGameplayCamFov, Args::new()) }.map(float_of)
    }

    fn set_focus_entity(&mut self, entity: Entity) {
        // SAFETY: script thread; verified 2-cell SET_FOCUS_ENTITY handler (`0x446_a1c0`).
        unsafe { call(Native::SetFocusEntity, Args::new().entity(entity)) };
    }

    fn clear_focus(&mut self) {
        // SAFETY: script thread; verified 0-cell CLEAR_FOCUS handler (`0x445_c750`).
        unsafe { call(Native::ClearFocus, Args::new()) };
    }
}

/// Resolves the live Bot spectate target entity (Bot's vehicle if seated, else Bot's ped).
unsafe fn bot_cam_target(avatars: &[Avatar]) -> Option<BotCamTarget> {
    // SAFETY: script thread.
    unsafe {
        let bot_ped = avatars.iter().find_map(|av| av.id().filter(|id| exists(*id)))?;
        let seated = call(Native::IsPedInAnyVehicle, Args::new().entity(bot_ped).flag(false).flag(false).flag(false))
            .is_some_and(|r| r[0] as u8 != 0);
        let bot_veh = if seated {
            call(Native::GetVehiclePedIsUsing, Args::new().entity(bot_ped).flag(false))
                .and_then(entity_of)
                .filter(|v| exists(*v))
        } else {
            None
        };
        let (entity, in_vehicle) = match bot_veh {
            Some(v) => (v, true),
            None => (bot_ped, false),
        };
        let pos = coords(entity)?;
        let h = heading(entity)?;
        Some(BotCamTarget { entity, pos, heading: h, in_vehicle })
    }
}

// ---- Script-thread game state ----

struct Game {
    sample_ms: f64,
    slow_ms: f64,
    dedup_ms: f64,
    waypoint_ms: f64,
    was_pos: Option<(f64, Vec3)>,
    last_playable_pos: Option<Vec3>,
    world_ready_since: Option<f64>,
    world_settled_logged: bool,
    client_live: Liveness,
    avatars: Vec<Avatar>,
    spawn_gate: RateGate,
    map: OnMap,
    dedup: SecondaryDedup,
    role_switch: LocalRoleSwitch,
    story: StoryWatch,
    story_guide: crate::mission::GuestStoryGuide,
    story_probe: crate::mission::StoryProbe,
    last_dual_mission_peer: Option<u8>,
    last_regroup_ms: f64,
    sky: SkyFollow,
    local_sky: Option<LocalSky>,
    weather_held: bool,
    secondary: Option<(u64, u32)>,
    local_outfit: OutfitSnapshot,
    local_waypoint: WaypointSnapshot,
    ped_pool_ok: bool,
    veh_pool_ok: bool,
    tune_file: Option<TuneFile>,
    tune: Tune,
    vehicles: Vehicles,
    veh_looks: crate::veh_look::VehLookLedger,
    veh_damages: crate::veh_damage::VehDamageLedger,
    last_zone_authority: Option<(u8, u8)>,
    ped_catalog_exported: bool,
    fight: Fight,
    world_pop: WorldPop,
    hud: super::hud::Hud,
    health_gate: HealthGate,
    alloc_probe_ms: f64,
    party: PartyState,
    shots: u8,
    /// When the local player's shot counter last moved (ms): hip fire keeps sending the aim point.
    last_local_shot_ms: f64,
    /// When the local player last swung or was in melee combat (ms).
    local_melee_ms: f64,
    /// The local player's scenario, sampled every 200 ms.
    local_scenario: LocalScenario,
    /// The local swing's action hash, held for the whole swing.
    local_melee_action: combat::MeleeActionLatch,
    last_logged_melee_hash: u32,
    melee_hashes_logged: u8,
    last_logged_clipset: u32,
    clipsets_logged: u8,
    /// Read-only local task-tree probe (change-detecting log formatter) and its last sample time.
    task_logger: TaskTreeLogger,
    task_probe_last_ms: f64,
    /// The local ped's latest task signature (sent to the other players).
    task_sig: coop_proto::TaskSig,
    /// Option B sender-side multi-layer animation producer (separate hashes from origin).
    local_anim: LocalAnimProducer,
    /// Monotonic local animation epoch (seeded per process, bumped on reconnect / ped switch).
    local_anim_epoch: u32,
    /// Monotonic local animation publish sequence (ready for IPC v26 `LocalAnimSlot::seq`).
    local_anim_seq: u32,
    /// Whether `LocalAnimSlot` on IPC currently holds `valid == 1` (invalidated cleanly on disconnect).
    local_anim_published: bool,
    /// Last observed `(server_connected, local_player_id)` to bump sender epoch cleanly on reconnect.
    was_connected_id: (bool, u8),
    local_aim: Option<Vec3>,
    local_jump_latched: bool,
    input_mute: InputMuteGuard,
    input_muted_logged: bool,
    mute_frozen_ped: Option<Entity>,
    mute_frozen_veh: Option<Entity>,
    rel_damage_guarded_ped: Option<Entity>,
    rel_damage_guard_ms: f64,
    bot_cam: BotCam,
    bot_cam_logged: bool,
    /// The player ped last tick (a change releases every freeze, mute and focus).
    last_me: Option<Entity>,
    /// Never Bot control during death, Downed, fades, loads or switches.
    safety: ControlSafety,
    /// Friendly-carjack guard for the local player entering a teammate's vehicle.
    enter_guard: crate::vehicle::EnterGuard,
    /// Coordinates animated local passenger boarding and dynamic `STAND_IN_NO_JACK_FLAG` (`3`).
    passenger_board: crate::vehicle::PassengerBoardGuard,
    /// Protects the local player from proxy boat-hull velocity bumps and crush damage while standing on a shared boat.
    boat_deck_guard: crate::walk::LocalBoatDeckGuard,
    /// Cooldown timestamp for anti-carjack cancel log messages (ms).
    enter_cancel_log_ms: f64,
    /// Cooldown timestamp for clearing a stuck `IsPedBeingJacked` task on a seated stand-in (ms).
    jack_victim_clear_ms: f64,
    /// Live multiplayer: the title's pause never freezes the local simulation.
    mp_unpause: crate::pause::MpUnpause,
    /// Live multiplayer: switches `fwTimer` time-scale combine mode to MAX so weapon/radio wheels never slow time.
    mp_time_scale: crate::pause::MpTimeScale,
    /// Co-op Trainer async shared vehicle spawner.
    sandbox_spawn: VehicleSpawnQueue,
    /// Co-op Trainer collision-safe waypoint teleporter.
    waypoint_tp: WaypointTeleporter,
    /// Deferred post-warp passenger seat controller for cross-map voluntary regroup.
    deferred_seat: crate::mission::DeferredRegroupSeat,
    /// Cached last valid `ClientState` & heap-allocated `RemotePopSnapshot` / `LocalPopSnapshot`
    /// (zero bytes of the 90 KiB IPC v27 full-pool snapshots ever touch the script-thread stack).
    last_client_state: Option<coop_ipc::ClientState>,
    pop_remote_scratch: Box<coop_ipc::RemotePopSnapshot>,
    last_pop_remote: Box<coop_ipc::RemotePopSnapshot>,
    has_pop_remote: bool,
    pop_local_buf: Box<coop_ipc::LocalPopSnapshot>,
    last_story_snap: Option<coop_ipc::StorySnapshot>,
    last_anim_remote: Option<coop_ipc::RemoteAnimTable>,
    /// In-game `F1` Co-op / Trainer overlay menu state.
    coop_menu: crate::menu::CoopMenu,
    /// Session-wide stability & entity-cap health meter (periodic + final log report).
    session_health: SessionHealth,
    /// Boarding-safe door hold suppressing repair/door-break slams during entry/exit animations.
    door_hold: crate::veh_damage::BoardingDoorHold,
    /// Structured combat/reload/drive-by/veh-look/guard diagnostics logged alongside `session_health`.
    sync_diag: crate::health::SyncDiagnostics,
    /// Single-slot per-tick scheduler for `RequestCollisionAtCoord` across proxies & mirrors.
    col_scheduler: crate::vehicle::CollisionRequestScheduler,
    /// Opt-in local persistent co-op wardrobe (stored beside IPC, never inside game saves).
    wardrobe_init: bool,
    wardrobe_profile: String,
    wardrobe_store: crate::wardrobe::WardrobeStore,
    wardrobe_writer: Option<crate::wardrobe::WardrobeWriter>,
    wardrobe_job: crate::wardrobe::LocalRestoreJob,
    /// Stability latch confirming an authoritative connected 3rd/4th extra (`ROLE_ANY`) assignment.
    extra_role_gate: protagonist::ExtraRoleGate,
    /// One-shot log flag for active remote-only extra (`ROLE_ANY`) representation.
    extra_role_logged: bool,
    /// Rate-limiter for passive phone-guard warning if an external tool swapped to a non-protagonist ped.
    extra_phone_warn_ms: f64,
    /// Retained flag (always `false` while unsafe local NPC `CHANGE_PLAYER_PED` is disabled).
    exp_npc_opt_in: bool,
}

impl Default for Game {
    fn default() -> Game {
        let init_anim_epoch = seed_anim_epoch(
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(1, |d| d.as_nanos() as u64),
        );
        Game {
            sample_ms: f64::MIN,
            slow_ms: f64::MIN,
            dedup_ms: f64::MIN,
            waypoint_ms: f64::MIN,
            was_pos: None,
            last_playable_pos: None,
            world_ready_since: None,
            world_settled_logged: false,
            client_live: Liveness::new(),
            avatars: Vec::new(),
            spawn_gate: RateGate::default(),
            map: OnMap::default(),
            dedup: SecondaryDedup::default(),
            role_switch: LocalRoleSwitch::default(),
            story: StoryWatch::default(),
            story_guide: crate::mission::GuestStoryGuide::default(),
            story_probe: crate::mission::StoryProbe::default(),
            last_dual_mission_peer: None,
            last_regroup_ms: f64::MIN,
            sky: SkyFollow::default(),
            local_sky: None,
            weather_held: false,
            secondary: None,
            local_outfit: OutfitSnapshot::default(),
            local_waypoint: WaypointSnapshot::default(),
            ped_pool_ok: true,
            veh_pool_ok: true,
            tune_file: None,
            tune: Tune::DEFAULT,
            vehicles: Vehicles::default(),
            veh_looks: crate::veh_look::VehLookLedger::default(),
            veh_damages: crate::veh_damage::VehDamageLedger::default(),
            last_zone_authority: None,
            ped_catalog_exported: false,
            fight: Fight::default(),
            world_pop: WorldPop::default(),
            hud: super::hud::Hud::default(),
            health_gate: HealthGate::default(),
            alloc_probe_ms: f64::MIN,
            party: PartyState::default(),
            shots: 0,
            last_local_shot_ms: f64::MIN,
            local_melee_ms: f64::MIN,
            local_scenario: LocalScenario::default(),
            local_melee_action: combat::MeleeActionLatch::default(),
            last_logged_melee_hash: 0,
            melee_hashes_logged: 0,
            last_logged_clipset: 0,
            clipsets_logged: 0,
            task_logger: TaskTreeLogger::default(),
            task_probe_last_ms: 0.0,
            task_sig: coop_proto::TaskSig::default(),
            local_anim: LocalAnimProducer::new(init_anim_epoch),
            local_anim_epoch: init_anim_epoch,
            local_anim_seq: 0,
            local_anim_published: false,
            was_connected_id: (false, 0),
            local_aim: None,
            local_jump_latched: false,
            input_mute: InputMuteGuard::default(),
            input_muted_logged: false,
            mute_frozen_ped: None,
            mute_frozen_veh: None,
            rel_damage_guarded_ped: None,
            rel_damage_guard_ms: f64::MIN,
            bot_cam: BotCam::default(),
            bot_cam_logged: false,
            last_me: None,
            safety: ControlSafety::default(),
            enter_guard: crate::vehicle::EnterGuard::default(),
            passenger_board: crate::vehicle::PassengerBoardGuard::default(),
            boat_deck_guard: crate::walk::LocalBoatDeckGuard::default(),
            enter_cancel_log_ms: f64::MIN,
            jack_victim_clear_ms: f64::MIN,
            mp_unpause: crate::pause::MpUnpause::default(),
            mp_time_scale: crate::pause::MpTimeScale::default(),
            sandbox_spawn: VehicleSpawnQueue::default(),
            waypoint_tp: WaypointTeleporter::default(),
            deferred_seat: crate::mission::DeferredRegroupSeat::default(),
            last_client_state: None,
            pop_remote_scratch: coop_ipc::RemotePopSnapshot::boxed_default(),
            last_pop_remote: coop_ipc::RemotePopSnapshot::boxed_default(),
            has_pop_remote: false,
            pop_local_buf: coop_ipc::LocalPopSnapshot::boxed_default(),
            last_story_snap: None,
            last_anim_remote: None,
            coop_menu: crate::menu::CoopMenu::default(),
            session_health: SessionHealth::default(),
            door_hold: crate::veh_damage::BoardingDoorHold::default(),
            sync_diag: crate::health::SyncDiagnostics::default(),
            col_scheduler: crate::vehicle::CollisionRequestScheduler::default(),
            wardrobe_init: false,
            wardrobe_profile: "default".to_owned(),
            wardrobe_store: crate::wardrobe::WardrobeStore::default(),
            wardrobe_writer: None,
            wardrobe_job: crate::wardrobe::LocalRestoreJob::default(),
            extra_role_gate: protagonist::ExtraRoleGate::default(),
            extra_role_logged: false,
            extra_phone_warn_ms: f64::MIN,
            exp_npc_opt_in: false,
        }
    }
}

struct LiveSandboxSpawn;

impl SandboxSpawnWorld for LiveSandboxSpawn {
    fn can_spawn(&self) -> bool {
        rt::can_vehicles()
    }
    fn model_valid(&mut self, model: u64) -> bool {
        unsafe { asks_model(Native::IsModelValid, model) }
    }
    fn request_model(&mut self, model: u64) -> bool {
        unsafe {
            if asks_model(Native::HasModelLoaded, model) {
                return true;
            }
            if !rt::begin_model_load(model) {
                return false;
            }
            call(Native::RequestModel, Args::new().cell(model).flag(false));
            true
        }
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
        unsafe { call(Native::SetModelAsNoLongerNeeded, Args::new().cell(model)) };
    }
    fn vehicles(&mut self) -> Vec<usize> {
        let mut out = Vec::with_capacity(128);
        unsafe { rt::each_vehicle(|r| out.push(r)) };
        out
    }
    fn ask_vehicle(&mut self, model: u64, at: Vec3, h: f32) -> bool {
        unsafe { rt::ask_vehicle(model, at, h) }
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
}

struct LiveWaypointTp;

impl WaypointTeleportWorld for LiveWaypointTp {
    fn request_collision(&mut self, at: Vec3) {
        unsafe { call(Native::RequestCollisionAtCoord, Args::new().vector(at)) };
    }
    fn probe_ground(&mut self, at: Vec3) -> Option<f32> {
        unsafe { super::vehicles::probe_ground_z(at) }
    }
    fn set_coords(&mut self, entity: Entity, at: Vec3) {
        unsafe {
            if exists(entity) {
                call(
                    Native::SetEntityCoords,
                    Args::new().entity(entity).vector(at).flag(false).flag(false).int(0).int(0).float(0.0),
                );
                call(Native::ClearRoomForEntity, Args::new().entity(entity));
            }
        }
    }
    fn set_frozen(&mut self, entity: Entity, frozen: bool) {
        unsafe {
            if exists(entity) {
                freeze(entity, frozen);
            }
        }
    }
    fn ground_vehicle(&mut self, entity: Entity) {
        unsafe {
            if exists(entity) {
                call(Native::SetVehicleOnGroundProperly, Args::new().entity(entity).flag(false).int(0).flag(false));
            }
        }
    }
}

/// Immediately unfreezes any local ped/vehicle held by the 1-gamepad mute guard
/// and restores relationship-group damage rules if guarded.
///
/// # Safety
/// On the script thread.
unsafe fn restore_muted_entities(g: &mut Game, me: Option<Entity>) {
    // SAFETY: script thread.
    unsafe {
        if let Some(ped) = g.mute_frozen_ped.take()
            && exists(ped)
        {
            freeze(ped, false);
        }
        if let Some(cur_me) = me
            && exists(cur_me)
        {
            freeze(cur_me, false);
        }
        if let Some(veh) = g.mute_frozen_veh.take()
            && exists(veh)
        {
            freeze(veh, false);
            let _ = rt::set_vehicle_handbrake_safe(None, veh, false);
        }
    }
}

/// Restores `SET_ENTITY_CAN_BE_DAMAGED_BY_RELATIONSHIP_GROUP(..., true, CRIMINAL)` on any guarded local ped.
///
/// # Safety
/// On the script thread.
unsafe fn restore_rel_group_damage(g: &mut Game, me: Option<Entity>) {
    // SAFETY: script thread; verified 4-cell handler at `0x3c1_32b0`.
    unsafe {
        if let Some(guarded) = g.rel_damage_guarded_ped.take() {
            if exists(guarded) {
                call(
                    Native::SetEntityCanBeDamagedByRelationshipGroup,
                    Args::new().entity(guarded).flag(true).cell(u64::from(combat::STAND_IN_REL_GROUP_CRIMINAL)),
                );
            }
            if let Some(cur_me) = me
                && cur_me != guarded
                && exists(cur_me)
            {
                call(
                    Native::SetEntityCanBeDamagedByRelationshipGroup,
                    Args::new().entity(cur_me).flag(true).cell(u64::from(combat::STAND_IN_REL_GROUP_CRIMINAL)),
                );
            }
        }
        g.rel_damage_guard_ms = f64::MIN;
    }
}

/// Foreground-guarded Win32 virtual-key reader for the in-game `F1` Co-op Menu.
/// Resolves `user32.dll` dynamically via `GetModuleHandleA` + `GetProcAddress` (zero
/// link-time `user32.lib` dependency, works on both Windows 11 and Wine/Proton).
fn poll_menu_keys() -> crate::menu::MenuKeys {
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;

    type FnAsyncKey = unsafe extern "system" fn(i32) -> i16;
    type FnFgWin = unsafe extern "system" fn() -> *mut c_void;
    type FnWinPid = unsafe extern "system" fn(*mut c_void, *mut u32) -> u32;

    #[derive(Clone, Copy)]
    struct User32Keys {
        async_key: FnAsyncKey,
        fg_win: FnFgWin,
        win_pid: FnWinPid,
    }
    static USER32: OnceLock<Option<User32Keys>> = OnceLock::new();
    let Some(u) = *USER32.get_or_init(|| unsafe {
        let h = GetModuleHandleA(c"user32.dll".as_ptr().cast());
        if h.is_null() {
            return None;
        }
        let p_key = GetProcAddress(h, c"GetAsyncKeyState".as_ptr().cast())?;
        let p_fg = GetProcAddress(h, c"GetForegroundWindow".as_ptr().cast())?;
        let p_pid = GetProcAddress(h, c"GetWindowThreadProcessId".as_ptr().cast())?;
        Some(User32Keys {
            async_key: std::mem::transmute::<*const (), FnAsyncKey>(p_key as *const ()),
            fg_win: std::mem::transmute::<*const (), FnFgWin>(p_fg as *const ()),
            win_pid: std::mem::transmute::<*const (), FnWinPid>(p_pid as *const ()),
        })
    }) else {
        return crate::menu::MenuKeys::default();
    };

    unsafe {
        let hwnd = (u.fg_win)();
        if hwnd.is_null() {
            return crate::menu::MenuKeys::default();
        }
        let mut fg_pid = 0u32;
        (u.win_pid)(hwnd, &mut fg_pid);
        if fg_pid != GetCurrentProcessId() {
            return crate::menu::MenuKeys::default();
        }
        let down = |vk: i32| ((u.async_key)(vk) as u16 & 0x8000) != 0;
        crate::menu::MenuKeys {
            toggle: down(0x70) || down(0x6A), // VK_F1 || VK_MULTIPLY
            up: down(0x26) || down(0x68),     // VK_UP || VK_NUMPAD8
            down: down(0x28) || down(0x62),   // VK_DOWN || VK_NUMPAD2
            left: down(0x25) || down(0x64),   // VK_LEFT || VK_NUMPAD4
            right: down(0x27) || down(0x66),  // VK_RIGHT || VK_NUMPAD6
            accept: down(0x0D) || down(0x65), // VK_RETURN || VK_NUMPAD5
            back: down(0x08) || down(0x60),   // VK_BACK || VK_NUMPAD0
        }
    }
}

/// Authoritatively synchronizes `CPED_CONFIG_FLAG_DontDragMeOutCar` (`3`) on all live
/// stand-ins: `false` while the local player is idle on foot (so tapping Enter initiates
/// frame-0 entry detection), and `true` while boarding or riding alongside a teammate
/// (blocking both external carjacking and the 3.17 s seat-shuffle jack loop).
///
/// # Safety
/// On the script thread.
unsafe fn sync_stand_ins_no_jack(avatars: &mut [Avatar], want: bool, now: f64) {
    // SAFETY: script thread; verified 4-cell SET_PED_CONFIG_FLAG(ped, 3, bool).
    unsafe {
        for av in avatars.iter_mut() {
            let Some(id) = av.id().filter(|id| exists(*id)) else {
                av.no_jack_flag = None;
                av.no_jack_ms = f64::MIN;
                continue;
            };
            if av.no_jack_flag != Some(want) || (want && now - av.no_jack_ms >= 500.0) {
                call(
                    Native::SetPedConfigFlag,
                    Args::new().entity(id).int(combat::STAND_IN_NO_JACK_FLAG).flag(want),
                );
                av.no_jack_flag = Some(want);
                av.no_jack_ms = now;
            }
        }
    }
}

/// Instant script-thread recovery called if a tick panics: cuts immediately
/// back to gameplay cam (`ease=false, 0`), destroys the Bot camera globally,
/// clears streaming focus, and unfreezes any muted entities.
///
/// # Safety
/// On the title's script thread under `SCRIPT_LOCK`.
pub unsafe fn emergency_teardown_on_script_thread() {
    if let Ok(mut guard) = GAME.try_lock()
        && let Some(g) = guard.as_mut()
    {
        g.bot_cam.teardown(&mut LiveCam, false);
        g.bot_cam_logged = false;
        g.story_guide.reset();
        g.story_probe.reset();
        g.wardrobe_job.cancel();
        if let Some(mut w) = g.wardrobe_writer.take() {
            w.shutdown();
        }
        g.extra_role_gate.reset();
        g.extra_role_logged = false;
        g.exp_npc_opt_in = false;
        g.role_switch.set_extra_npc_model(None);
        g.last_story_snap = None;
        g.deferred_seat.clear();
        g.sandbox_spawn.cancel(&mut LiveSandboxSpawn);
        g.waypoint_tp.cancel(&mut LiveWaypointTp);
        // SAFETY: script thread.
        unsafe {
            g.hud.clear();
            sync_hud_ride_state(&g.hud);
            restore_muted_entities(g, None);
            restore_rel_group_damage(g, None);
            for av in &mut g.avatars {
                av.release_driver_door_lock(&[]);
            }
            g.passenger_board.reset();
            sync_stand_ins_no_jack(&mut g.avatars, false, clock_ms());
            if let Some(ped) = g.boat_deck_guard.release()
                && exists(ped)
            {
                call(Native::SetEntityProofs, Args::new().entity(ped).int(0).flag(false));
                call(Native::SetPedCanRagdoll, Args::new().entity(ped).flag(true));
            }
            g.fight.party_release();
            g.world_pop.restore_road_population();
            super::ride::set_mp_unpause_live(false);
            if g.mp_unpause.release() {
                call(Native::SetGamePaused, Args::new().flag(false));
            }
            if g.mp_time_scale.release() {
                rt::set_time_scale_combine_mode(false);
            }
        }
        g.input_mute.reset();
        g.input_muted_logged = false;
    }
}

/// Best-effort restoration called if the script-thread ride stops or DLL detaches,
/// ensuring the local player can never stay frozen or stuck on a script camera.
pub fn clear_mute_state_on_stop() {
    if let Ok(mut guard) = GAME.try_lock()
        && let Some(g) = guard.as_mut()
    {
        let has_locked_doors = g.avatars.iter().any(|av| av.driver_locked_veh.is_some());
        let has_no_jack_flags = g.passenger_board.want_no_jack() || g.avatars.iter().any(|av| av.no_jack_flag == Some(true));
        if g.bot_cam.has_resources()
            || g.rel_damage_guarded_ped.is_some()
            || g.hud.has_resources()
            || g.fight.holds_party()
            || has_locked_doors
            || has_no_jack_flags
            || g.world_pop.road_pop_disabled()
            || g.mp_unpause.held()
            || g.mp_time_scale.active()
            || g.boat_deck_guard.guarded().is_some()
            || g.waypoint_tp.is_active()
            || g.sandbox_spawn.is_busy()
        {
            // Instant teardown (`ease=false, 0`, `destroy_globally=true`, `ClearFocus`).
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                rt::locked(|| {
                    g.sandbox_spawn.cancel(&mut LiveSandboxSpawn);
                    g.waypoint_tp.cancel(&mut LiveWaypointTp);
                    if g.bot_cam.has_resources() {
                        g.bot_cam.teardown(&mut LiveCam, false);
                    }
                    if g.hud.has_resources() {
                        g.hud.clear();
                    }
                    sync_hud_ride_state(&g.hud);
                    restore_muted_entities(g, None);
                    restore_rel_group_damage(g, None);
                    for av in &mut g.avatars {
                        av.release_driver_door_lock(&[]);
                    }
                    g.passenger_board.reset();
                    sync_stand_ins_no_jack(&mut g.avatars, false, clock_ms());
                    if let Some(ped) = g.boat_deck_guard.release()
                        && exists(ped)
                    {
                        call(Native::SetEntityProofs, Args::new().entity(ped).int(0).flag(false));
                        call(Native::SetPedCanRagdoll, Args::new().entity(ped).flag(true));
                    }
                    g.fight.party_release();
                    g.world_pop.restore_road_population();
                    if g.mp_unpause.release() {
                        call(Native::SetGamePaused, Args::new().flag(false));
                    }
                    if g.mp_time_scale.release() {
                        rt::set_time_scale_combine_mode(false);
                    }
                });
            }));
        }
        if let Some(report) = g.session_health.finish(clock_ms()) {
            log!("{report}");
        }
        let (dup, stale) = g.world_pop.delete_ledger_stats();
        let (hangs, max_hang_ms) = crash::hang_stats();
        g.sync_diag.delete_ledger_dups = dup;
        g.sync_diag.delete_ledger_stale_skips = stale;
        g.sync_diag.hang_events = hangs;
        g.sync_diag.max_hang_ms = max_hang_ms;
        if g.sync_diag.has_activity() {
            log!("{}", g.sync_diag.format_summary("final"));
        }
        g.sync_diag.reset();
        g.door_hold.clear();
        crash::set_hang_watch_paused(true);
        g.bot_cam.reset_local();
        g.bot_cam_logged = false;
        g.story_guide.reset();
        g.story_probe.reset();
        g.wardrobe_job.cancel();
        if let Some(mut w) = g.wardrobe_writer.take() {
            w.shutdown();
        }
        g.extra_role_gate.reset();
        g.extra_role_logged = false;
        g.exp_npc_opt_in = false;
        g.role_switch.set_extra_npc_model(None);
        g.last_story_snap = None;
        g.deferred_seat.clear();
        g.input_mute.reset();
        g.input_muted_logged = false;
        g.mute_frozen_ped = None;
        g.mute_frozen_veh = None;
        g.rel_damage_guarded_ped = None;
        g.rel_damage_guard_ms = f64::MIN;
        g.passenger_board.reset();
        for av in &mut g.avatars {
            av.driver_locked_veh = None;
            av.driver_lock_ms = f64::MIN;
            av.no_jack_flag = None;
            av.no_jack_ms = f64::MIN;
        }
    }
}

static GAME: Mutex<Option<Game>> = Mutex::new(None);
/// Lock-free mirror of live HUD state for `win/ride.rs` so buffer wipes (`FUN_1406ae930`)
/// and double-buffer flips (`DAT_14a210d10`) trigger immediate same-frame HUD re-submission
/// with a single relaxed atomic check on the hot path when HUD is hidden.
static HUD_ACTIVE: AtomicBool = AtomicBool::new(false);
static HUD_LAST_FRAME: AtomicU32 = AtomicU32::new(0);
static HUD_LAST_WRITE_IDX: AtomicU32 = AtomicU32::new(u32::MAX);
static HUD_LAST_END_SLOT: AtomicU32 = AtomicU32::new(0);
static HUD_MIN_BUDGET: AtomicU32 = AtomicU32::new(0);

fn sync_hud_ride_state(hud: &super::hud::Hud) {
    let active = hud.has_drawables();
    HUD_ACTIVE.store(active, Ordering::Relaxed);
    HUD_MIN_BUDGET.store(hud.min_resubmit_budget().min(u32::MAX as usize) as u32, Ordering::Relaxed);
    if let Some(rec) = hud.last_submit() {
        HUD_LAST_FRAME.store(rec.frame_count, Ordering::Relaxed);
        HUD_LAST_WRITE_IDX.store(rec.write_idx, Ordering::Relaxed);
        HUD_LAST_END_SLOT.store(rec.end_slot, Ordering::Relaxed);
    } else {
        HUD_LAST_FRAME.store(0, Ordering::Relaxed);
        HUD_LAST_WRITE_IDX.store(u32::MAX, Ordering::Relaxed);
        HUD_LAST_END_SLOT.store(0, Ordering::Relaxed);
    }
}

/// Fast lock-free check used by `win/ride.rs`: returns `true` when active HUD drawables are
/// missing from the engine's current `DrawRectRt` write buffer (new frame, double-buffer flip
/// `DAT_14a210d10`, or post-submission buffer clear `FUN_1406ae930`).
pub fn hud_needs_resubmit(frame_count: u32) -> bool {
    if !HUD_ACTIVE.load(Ordering::Relaxed) || frame_count == 0 {
        return false;
    }
    let buf_state = rt::hud_rect_buffer_state();
    if let Some((_, cur_used)) = buf_state {
        let avail = crate::hud::compute_frame_rect_budget(cur_used);
        let min_needed = HUD_MIN_BUDGET.load(Ordering::Relaxed) as usize;
        if avail < min_needed || (min_needed == 0 && avail == 0 && HUD_LAST_FRAME.load(Ordering::Relaxed) == frame_count) {
            // Engine buffer cannot fit even the first complete widget; wait until FUN_1406ae930 clears or flips it.
            return false;
        }
    }
    if HUD_LAST_FRAME.load(Ordering::Relaxed) != frame_count {
        return true;
    }
    if let Some((write_idx, cur_used)) = buf_state {
        let prev_idx = HUD_LAST_WRITE_IDX.load(Ordering::Relaxed);
        let prev_end = HUD_LAST_END_SLOT.load(Ordering::Relaxed);
        return write_idx != prev_idx || cur_used < prev_end;
    }
    false
}

/// Lightweight per-render-frame callback (>100 FPS intermediate frames between 100 Hz `tick()`s)
/// that keeps immediate-mode HUD quads/3D beacons and `DisableAllControlActions` completely flicker-free.
///
/// # Safety
/// On the title's script thread, between two of its script commands.
pub unsafe fn on_new_render_frame(frame_count: u32) {
    // SAFETY: script thread; wrap in the title's script lock.
    unsafe {
        rt::locked(|| {
            let Ok(mut guard) = GAME.try_lock() else { return };
            let Some(g) = guard.as_mut() else { return };
            if g.input_muted_logged || g.coop_menu.is_open() {
                call(Native::DisableAllControlActions, Args::new().int(0));
                call(Native::DisableAllControlActions, Args::new().int(2));
            }
            g.fight.hold_downed_controls();
            if g.mp_unpause.held() {
                call(Native::SetGamePaused, Args::new().flag(false));
            }
            g.world_pop.hold_zero_density();
            if g.hud.has_drawables() {
                crash::push(clock_ms() as u32, phase::HUD, u64::from(frame_count), 1);
                g.hud.draw_cached_for_frame(Some(frame_count));
            }
            sync_hud_ride_state(&g.hud);
        });
    }
}

/// Entry point invoked on the title's script thread (paced up to 100 Hz).
///
/// # Safety
/// On the title's script thread, between two of its script commands.
pub unsafe fn tick() {
    // SAFETY: script thread; wrap the entire tick in the title's script lock.
    unsafe {
        rt::locked(|| tick_inner());
    }
}

unsafe fn tick_inner() {
    let Ok(mut guard) = GAME.try_lock() else { return };
    let g = guard.get_or_insert_with(Game::default);
    let now = clock_ms();
    crash::push(now as u32, phase::TICK_START, 0, 0);
    crash::beat(now as u64, phase::TICK_START);

    // 0. Poll optional tuning file.
    if g.tune_file.is_none()
        && let Some(p) = TUNE_PATH.lock().unwrap_or_else(|e| e.into_inner()).clone()
    {
        g.tune_file = Some(TuneFile::new(p));
    }
    if let Some(tf) = g.tune_file.as_mut()
        && let Some(next) = tf.poll(now)
    {
        g.tune = next;
        log!("tuning reloaded: {next:?}");
    }

    // 1. Acquire local player entity.
    let Some(me) = (unsafe { call(Native::PlayerPedId, Args::new()).and_then(entity_of) }) else {
        crash::set_hang_watch_paused(true);
        g.waypoint_tp.cancel(&mut LiveWaypointTp);
        g.deferred_seat.clear();
        g.story.reset();
        g.story_guide.reset();
        return;
    };
    if unsafe { !exists(me) } {
        crash::set_hang_watch_paused(true);
        g.waypoint_tp.cancel(&mut LiveWaypointTp);
        g.deferred_seat.clear();
        g.story.reset();
        g.story_guide.reset();
        return;
    }

    // 2. Startup settle check (never spawn or switch during loading screen).
    let local_model = unsafe { model_of(me) };
    let local_pos = unsafe { coords(me) };
    let col_loaded = unsafe { collision_loaded(me) };
    let in_world = local_pos.is_some_and(|p| protagonist::local_in_world(local_model, p, col_loaded));
    let world_settled = if in_world {
        let since = *g.world_ready_since.get_or_insert(now);
        let settled = now - since >= WORLD_SETTLE_MS;
        if settled && !g.world_settled_logged {
            g.world_settled_logged = true;
            log!("world settled (model {local_model:#x} at {local_pos:.1?}); Phase 1 co-op active");
        }
        settled
    } else {
        g.world_ready_since = None;
        g.story.reset();
        g.story_guide.reset();
        false
    };

    // 3. Read story/mission/cutscene signals.
    let in_veh = unsafe {
        call(Native::IsPedInAnyVehicle, Args::new().entity(me).flag(false).flag(false).flag(false)).is_some_and(|r| r[0] as u8 != 0)
    };
    let player_switching = unsafe { asks0(Native::IsPlayerSwitchInProgress) };
    let gameplay_cam_raw = unsafe { asks0(Native::IsGameplayCamRendering) };
    let pause_or_frontend = rt::is_pause_or_frontend_active();
    let mission_flag = unsafe { asks0(Native::GetMissionFlag) };
    let free_roam_scenario = !mission_flag && g.local_scenario.current().is_some();
    let phone_active = unsafe {
        call(Native::IsPedInItemInteraction, Args::new().entity(me).flag(false))
            .is_some_and(|r| r[0] as u8 != 0)
    };
    let signals = Signals {
        mission_flag,
        // Neither our Bot spectate script camera, nor opening the `Esc` pause/map/settings
        // menu, nor free-roam world scenarios (workouts, benches, leaning), nor pulling out
        // the mobile phone is a story cutscene (real cutscenes still trigger via faded/loading/mission cameras).
        gameplay_cam: gameplay_cam_raw || g.bot_cam.is_rendering() || pause_or_frontend || free_roam_scenario || phone_active,
        cinematic_cam: mission_flag && unsafe { asks0(Native::IsCinematicCamRendering) },
        faded_out: unsafe { asks0(Native::IsScreenFadedOut) },
        fading_out: unsafe { asks0(Native::IsScreenFadingOut) },
        loading: unsafe { asks0(Native::GetIsLoadingScreenActive) },
        in_vehicle: in_veh,
    };
    let (story, _) = g.story.step(signals, now);
    crash::set_hang_watch_paused(
        !world_settled || signals.loading || signals.faded_out || signals.fading_out || pause_or_frontend || player_switching,
    );

    // 4. Poll IPC header, ClientState, RemotePopSnapshot, and SPSC `client_to_game` queue.
    crash::push(now as u32, phase::IPC_POLL, 0, 0);
    let mut impacts: Vec<IpcEvent> = Vec::new();
    let mut pop_impacts: Vec<IpcEvent> = Vec::new();
    let mut explosions: Vec<IpcEvent> = Vec::new();
    let mut sandbox_cmds: Vec<(u8, u64)> = Vec::new();
    let local_id = IPC.get().map_or(0, |ipc| ipc.header().local_player_id);
    let (client_alive, server_connected, assigned_role, feature_flags, client_state) = match IPC.get() {
        Some(ipc) => {
            // Drain discrete events from coop-client first.
            // SAFETY: DLL script thread is the sole consumer of `client_to_game`.
            while let Some(ev) = unsafe { ipc.client_to_game().pop() } {
                match ev.event_kind() {
                    EventKind::PlayerJoined => {
                        log!("event: player #{} '{}' joined (role {})", ev.player_id, get_str(&ev.name), protagonist::role_name(ev.role));
                        if let Some(tbl) = g.last_anim_remote.as_mut() {
                            for slot in &mut tbl.slots {
                                if slot.player_id == ev.player_id {
                                    *slot = coop_ipc::RemoteAnimSlot::default();
                                }
                            }
                        }
                        if let Some(av) = g.avatars.iter_mut().find(|a| a.player_id == ev.player_id) {
                            unsafe { av.reset_for_reconnect() };
                        }
                    }
                    EventKind::PlayerLeft => {
                        log!("event: player #{} left (reason {})", ev.player_id, ev.flags);
                        if let Some(tbl) = g.last_anim_remote.as_mut() {
                            for slot in &mut tbl.slots {
                                if slot.player_id == ev.player_id {
                                    *slot = coop_ipc::RemoteAnimSlot::default();
                                }
                            }
                        }
                        if g.deferred_seat.on_player_left(ev.player_id) {
                            log!("regroup: deferred vehicle seating aborted (target #{} left)", ev.player_id);
                        }
                        if let Some(idx) = g.avatars.iter().position(|a| a.player_id == ev.player_id) {
                            let mut av = g.avatars.remove(idx);
                            unsafe { av.remove() };
                        }
                    }
                    EventKind::OutfitSync => {
                        if let Some(av) = g.avatars.iter_mut().find(|a| a.player_id == ev.player_id) {
                            av.appearance_next_ms = now;
                        }
                    }
                    EventKind::VehicleSpawned | EventKind::VehicleOwnerChanged | EventKind::VehicleDespawn => {
                        if ev.event_kind() == EventKind::VehicleDespawn
                            || (ev.event_kind() == EventKind::VehicleOwnerChanged && ev.player_id == local_id)
                        {
                            g.veh_looks.forget(crate::veh_look::VehLookKey::shared(ev.u32_a));
                        }
                        match ev.event_kind() {
                            EventKind::VehicleDespawn => {
                                g.veh_damages.forget(false, ev.u32_a);
                                if g.deferred_seat.on_vehicle_despawn(ev.u32_a) {
                                    log!("regroup: deferred vehicle seating aborted (vehicle #{} despawned)", ev.u32_a);
                                }
                            }
                            EventKind::VehicleOwnerChanged => g.veh_damages.change_owner(ev.u32_a, ev.player_id == local_id, now),
                            _ => {}
                        }
                        unsafe { g.vehicles.on_event(&ev, local_id, story.in_mission, &mut g.veh_damages, now) };
                    }
                    EventKind::VehicleDamage => {
                        let (
                            is_pop,
                            net_id,
                            engine_hp,
                            body_hp,
                            petrol_hp,
                            entity_hp,
                            tyre_burst_mask,
                            window_broken_mask,
                            door_broken_mask,
                            dirt_tenths,
                            fixed_epoch,
                            door_open_mask,
                            door_lock_status,
                        ) = ev.decode_vehicle_damage();
                        if net_id != 0 {
                            let dmg = coop_proto::VehicleDamageState {
                                engine_hp,
                                body_hp,
                                petrol_hp,
                                entity_hp,
                                tyre_burst_mask,
                                window_broken_mask,
                                door_broken_mask,
                                dirt_tenths,
                                fixed_epoch,
                                door_open_mask,
                                door_lock_status,
                            };
                            if !is_pop
                                && let Some(&(_, vid, _)) = g.vehicles.owned_entities().iter().find(|&&(nid, ..)| nid == net_id)
                                && unsafe { exists(vid) }
                            {
                                let (plan, deferred) = g.veh_damages.apply_guest_damage_on_owner_with_door_hold(
                                    net_id,
                                    vid,
                                    dmg,
                                    g.door_hold.is_busy(vid, now),
                                    now,
                                );
                                if deferred && g.door_hold.note_deferred_for(vid) {
                                    g.sync_diag.veh_door_holds_deferred =
                                        g.sync_diag.veh_door_holds_deferred.saturating_add(1);
                                }
                                if let Some(plan) = plan {
                                    log!(
                                        "vehicle #{net_id}: applied visual guest damage on owner (tyres={:#x} win={:#x} door={:#x})",
                                        plan.burst_tyres,
                                        plan.smash_windows,
                                        plan.break_doors
                                    );
                                    let ops = unsafe { apply_vehicle_damage_plan(vid, plan) };
                                    g.sync_diag.veh_door_ops = g.sync_diag.veh_door_ops.saturating_add(ops);
                                }
                            } else {
                                g.veh_damages.receive_remote(is_pop, net_id, dmg);
                            }
                        }
                    }
                    EventKind::Impact => impacts.push(ev),
                    EventKind::ZoneAssignment => {
                        // Only wipe OneSync paint/damage caches when ownership or solo status
                        // actually changed (crossing a 128 m border under Host-Pinned mode keeps
                        // the same owner and must preserve cached looks & damages).
                        let next_auth = (ev.player_id, ev.flags);
                        if g.last_zone_authority != Some(next_auth) {
                            g.last_zone_authority = Some(next_auth);
                            g.veh_looks.clear_pop();
                            g.veh_damages.retain_active(true, &[]);
                        }
                    }
                    EventKind::PopDespawn => {
                        if ev.flags != 0 {
                            g.veh_looks.forget(crate::veh_look::VehLookKey::pop(ev.u32_a as u16));
                            g.veh_damages.forget(true, u32::from(ev.u32_a as u16));
                        }
                        unsafe {
                            g.world_pop.on_despawn(
                                ev.flags != 0,
                                ev.u32_a as u16,
                                ev.pop_despawn_reason(),
                                local_pos,
                                &mut g.veh_damages,
                                now,
                            );
                        }
                    }
                    EventKind::PopEntityImpact => pop_impacts.push(ev),
                    EventKind::Explosion => {
                        if explosions.len() < EXPLOSIONS_PER_TICK {
                            explosions.push(ev);
                        }
                    }
                    EventKind::ReviveState => {
                        if ev.player_id == local_id {
                            log!("event: local revive state {} (reviver #{}, {}%)", ev.flags, ev.role, ev.u32_a);
                        }
                    }
                    EventKind::WantedLevel => log!("event: party wanted level {} (epoch {})", ev.flags, ev.u32_a),
                    EventKind::LocalSandboxCmd => sandbox_cmds.push((ev.flags, ev.u64_a)),
                    _ => {}
                }
            }
            // Drain inbound remote vehicle appearance snapshots from coop-client.
            // SAFETY: DLL script thread is the sole consumer of `veh_look_c2g`.
            while let Some(slot) = unsafe { ipc.pop_veh_look_from_client() } {
                g.veh_looks.ingest_desired(&slot);
            }
            let hdr = ipc.header();
            let alive = g.client_live.observe(hdr.client_heartbeat, CLIENT_FRESH_MS);
            let connected = alive && hdr.server_connected;
            let cs = if connected {
                if let Some(fresh) = ipc.read_client() {
                    g.last_client_state = Some(fresh);
                }
                if ipc.read_pop_remote_into(&mut g.pop_remote_scratch) {
                    std::mem::swap(&mut g.last_pop_remote, &mut g.pop_remote_scratch);
                    g.has_pop_remote = true;
                }
                if let Some(fresh_story) = ipc.read_story() {
                    g.last_story_snap = Some(fresh_story);
                }
                if let Some(fresh_anim) = ipc.read_remote_anim() {
                    g.last_anim_remote = Some(fresh_anim);
                }
                g.last_client_state
            } else {
                g.last_client_state = None;
                g.has_pop_remote = false;
                g.last_story_snap = None;
                g.last_anim_remote = None;
                g.veh_looks.clear();
                let local_vid_now = g.vehicles.local.map(|l| l.id);
                let entering_vid_now = g.vehicles.entering;
                for locked_vid in g.veh_damages.drain_remote_locks() {
                    let local_in = local_vid_now == Some(locked_vid) || entering_vid_now == Some(locked_vid);
                    let is_mission_prot =
                        story.in_mission && unsafe { exists(locked_vid) && asks(Native::IsEntityAMissionEntity, locked_vid) };
                    if crate::veh_damage::should_unlock_on_vehicle_release(true, local_in, is_mission_prot, true) {
                        unsafe { vehicles::unlock_vehicle_if_safe_locked(locked_vid) };
                    }
                }
                g.veh_damages.clear();
                None
            };
            (alive, connected, hdr.assigned_role, hdr.feature_flags, cs)
        }
        None => {
            g.last_client_state = None;
            g.has_pop_remote = false;
            g.last_story_snap = None;
            g.last_anim_remote = None;
            (false, false, 0, 0, None)
        }
    };
    let remote_pop_zone = g.has_pop_remote.then_some(g.last_pop_remote.zone);
    let remote_activity = g.has_pop_remote.then_some(g.last_pop_remote.activity);

    let conn_pair = (server_connected, local_id);
    if conn_pair != g.was_connected_id {
        g.was_connected_id = conn_pair;
        if server_connected {
            g.local_anim_epoch = g.local_anim_epoch.wrapping_add(1).max(1);
            g.local_anim.reset(g.local_anim_epoch);
            g.local_anim_seq = 0;
        } else if g.local_anim_published
            && let Some(ipc) = IPC.get()
        {
            ipc.write_local_anim(&coop_ipc::LocalAnimSlot::default());
            g.local_anim_published = false;
        }
    }
    if !world_settled
        && g.local_anim_published
        && let Some(ipc) = IPC.get()
    {
        ipc.write_local_anim(&coop_ipc::LocalAnimSlot::default());
        g.local_anim_published = false;
    }

    // 4b. A new player ped (character switch, resurrect): unfrozen, visible, and
    // never parked by the dedup again while it is the player.
    let me_changed = g.last_me != Some(me);
    if me_changed {
        unsafe {
            freeze(me, false);
            rt::set_visible(me, true);
            if let Some(saved) = g.dedup.take_parked_if(me) {
                call(Native::SetEntityInvincible, Args::new().entity(me).flag(false));
                call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(me).flag(false));
                if local_pos.is_some_and(|p| !protagonist::is_playable_pos(p)) {
                    put(me, saved);
                    log!("dedup: the player switched into the parked character off-map; restored on ground");
                } else {
                    log!("dedup: the player switched into the parked character; let go in place");
                }
            }
        }
        if let Some(prev) = g.last_me {
            log!("player ped changed ({:#x} -> {:#x}); freezes, Bot control and focus released", prev[0], me[0]);
            g.local_anim_epoch = g.local_anim_epoch.wrapping_add(1).max(1);
            g.local_anim.reset(g.local_anim_epoch);
            g.local_anim_seq = 0;
        }
        g.last_me = Some(me);
    }

    // 4b-pause. Live multiplayer: the title's single-player pause (pause menu, map,
    // settings) never freezes the local simulation while the other players keep
    // moving. The script this tick rides on is made unpausable too; once the session
    // ends each such script gets pausing back and single-player pause works again.
    let script_number = unsafe { rt::script_now() };
    let mp_live = !signals.loading && crate::pause::live_multiplayer(server_connected, world_settled, local_id);
    match g.mp_unpause.step(mp_live) {
        crate::pause::MpUnpauseStep::Hold { first } => unsafe {
            super::ride::set_mp_unpause_live(true);
            if first {
                rt::release_active_menu_pauses();
                log!("multiplayer: the game keeps running under its pause and map menus");
            }
            if let Some(n) = script_number {
                g.mp_unpause.mark_script(n);
            }
            call(Native::SetThisScriptCanBePaused, Args::new().flag(false));
            call(Native::SetGamePaused, Args::new().flag(false));
        },
        crate::pause::MpUnpauseStep::Release => unsafe {
            super::ride::set_mp_unpause_live(false);
            call(Native::SetGamePaused, Args::new().flag(false));
            log!("multiplayer ended: single-player pause restored");
        },
        crate::pause::MpUnpauseStep::Idle => {
            super::ride::set_mp_unpause_live(false);
        }
    }
    if let Some(n) = script_number
        && g.mp_unpause.restore_script(n)
    {
        unsafe { call(Native::SetThisScriptCanBePaused, Args::new().flag(true)) };
    }
    let want_real_time = mp_live && !story.in_cutscene;
    if let Some(max_mode) = g.mp_time_scale.step(want_real_time) {
        // SAFETY: verified 7-byte setter `Site::SetTimeScaleCombineMode` (`+0x222_6a90`).
        let ok = unsafe { rt::set_time_scale_combine_mode(max_mode) };
        if ok {
            log!(
                "multiplayer time-scale: {}",
                if max_mode {
                    "real-time MAX mode (weapon/radio wheel slow-motion disabled)"
                } else {
                    "restored normal single-player MIN mode"
                }
            );
        }
    }

    // 4c. Exclusive 1-gamepad isolation: combine PAD::DISABLE_ALL_CONTROL_ACTIONS(0 + 2)
    // with FREEZE_ENTITY_POSITION(me, true) (and vehicle freeze + handbrake if seated)
    // while `mute_local_input` is live, with 1 s dead-man auto-unmute and guaranteed
    // instant unfreeze/restore the moment mute clears, times out, or disconnects.
    // Hard safety: never while the player is dead/dying/Downed, during a load, a
    // fade, a character switch or a ped change (the 30 s main-thread hang at
    // `0x2215c35`: hospital streaming waiting on a frozen ped and a far focus).
    let (mute_flag, mute_hb) = IPC.get().map_or((false, 0), |ipc| ipc.mute_local_input_raw());
    let mute_wanted = world_settled && g.input_mute.step(mute_flag, mute_hb, client_alive, now, CONTROL_MUTE_TIMEOUT_MS as f64);
    let me_dead = unsafe { asks(Native::IsEntityDead, me) || asks(Native::IsPedDeadOrDying, me) };
    let safety = g.safety.step(
        SafetyObs {
            dead_or_down: me_dead || g.fight.is_downed(),
            loading: signals.loading,
            faded_out: signals.faded_out,
            fading_out: signals.fading_out,
            player_switching,
            me_changed,
            story_busy: story.in_mission || story.in_cutscene,
        },
        mute_wanted,
        now,
    );
    if let Some(why) = safety.why
        && (mute_wanted || g.bot_cam.has_resources() || g.mute_frozen_ped.is_some())
    {
        log!("bot control: released at once ({why}); resumes {:.1} s after it ends", MUTE_RESUME_MS / 1000.0);
    }
    if safety.release_now && (g.bot_cam.has_resources() || g.mute_frozen_ped.is_some() || g.mute_frozen_veh.is_some()) {
        crash::push(now as u32, phase::BOT_CAMERA, 0xdead, me[0]);
        g.bot_cam.teardown(&mut LiveCam, false);
        unsafe { restore_muted_entities(g, Some(me)) };
    }
    if safety.unfreeze_me {
        unsafe { freeze(me, false) };
    }
    let mute_active = safety.allow_mute;
    if mute_active {
        crash::push(now as u32, phase::INPUT_MUTE, 0xef83_5089_d654_67a5, 0);
        unsafe {
            call(Native::DisableAllControlActions, Args::new().int(0));
            call(Native::DisableAllControlActions, Args::new().int(2));
            if g.mute_frozen_ped != Some(me) {
                if let Some(old_ped) = g.mute_frozen_ped.take()
                    && exists(old_ped)
                {
                    freeze(old_ped, false);
                }
                g.mute_frozen_ped = Some(me);
            }
            freeze(me, true);
            let cur_veh = if in_veh {
                call(Native::GetVehiclePedIsUsing, Args::new().entity(me).flag(false))
                    .and_then(entity_of)
                    .filter(|v| exists(*v))
            } else {
                None
            };
            if g.mute_frozen_veh != cur_veh {
                if let Some(old_veh) = g.mute_frozen_veh.take()
                    && exists(old_veh)
                {
                    freeze(old_veh, false);
                    let _ = rt::set_vehicle_handbrake_safe(None, old_veh, false);
                }
                g.mute_frozen_veh = cur_veh;
            }
            if let Some(veh) = cur_veh {
                freeze(veh, true);
                let _ = rt::set_vehicle_handbrake_safe(None, veh, true);
            }
        }
    } else if g.mute_frozen_ped.is_some() || g.mute_frozen_veh.is_some() || g.input_muted_logged {
        unsafe { restore_muted_entities(g, Some(me)) };
    }
    if mute_active != g.input_muted_logged {
        g.input_muted_logged = mute_active;
        log!(
            "local player input: {}",
            if mute_active {
                "MUTED (controls disabled + entity frozen; auto-restores on switch or timeout)"
            } else {
                "RESTORED (controls enabled + entity unfrozen)"
            }
        );
    }

    // 5. Slow tick (1 Hz): pool occupancy, allocator probe (2 s), secondary ped, local sky, local MetaPed outfit.
    if now - g.slow_ms >= SLOW_EVERY_MS {
        g.slow_ms = now;
        crash::push(now as u32, phase::POOL_READ, 0, 0);
        let ped_fill = unsafe { rt::ped_pool_fill() };
        let veh_fill = unsafe { rt::vehicle_pool_fill() };
        let script_vehs = rt::script_vehicle_count();
        g.ped_pool_ok = shield::pool_allows_spawn(ped_fill);
        g.veh_pool_ok = shield::pool_allows_spawn(veh_fill);
        let ped_pct = shield::pool_pct_byte(ped_fill);
        let veh_pct = shield::pool_pct_byte(veh_fill);
        set_pool_pcts(ped_pct, veh_pct);
        g.health_gate.ped_pool_pct = ped_pct;
        g.health_gate.veh_pool_pct = veh_pct;
        if now - g.alloc_probe_ms >= 2_000.0 {
            g.alloc_probe_ms = now;
            crash::push(now as u32, phase::ALLOC_PROBE, 0, 0);
            let (frag_pct, list_ok) = rt::alloc_frag_probe();
            g.health_gate.alloc_frag_pct = frag_pct;
            g.health_gate.alloc_list_ok = list_ok;
        }
        let pending_veh_set = rt::pending_vehicle_count().map(|(c, _)| c);
        let ref_pool = rt::script_ref_pool_usage();
        g.session_health.observe_pools(PoolSample {
            script_vehs: script_vehs.map(|(s, _)| s),
            pending_veh_reqs: script_vehs.map(|(_, p)| p),
            pending_veh_set,
            ref_pool,
            veh_pool: veh_fill,
            ped_pool: ped_fill,
            alloc_frag_pct: g.health_gate.alloc_frag_pct,
        });

        g.secondary = unsafe { secondary_info(me) }.map(|(_, m, o)| (m, o));
        g.local_sky = unsafe { read_local_sky() };

        // Read local MetaPed outfit items and push OutfitSync event when changed.
        if world_settled
            && rt::can_outfit_items()
            && let Some(ped) = unsafe { rt::ped_of(me) }
            && let Some(items) = unsafe { rt::metaped_items(ped) }
        {
            let snap = rt::appearance_of(local_model, &items.items);
            if snap.hash != 0 && snap.hash != g.local_outfit.hash {
                g.local_outfit = snap;
                if let Some(ipc) = IPC.get() {
                    // SAFETY: DLL script thread is the sole producer of `game_to_client`.
                    let _ = unsafe { ipc.game_to_client().push(IpcEvent::outfit_sync(0, snap.model, snap.hash, u32::from(snap.count))) };
                }
            }
        }
    }

    // 6. Local map waypoint poll (500 ms) -> push SPSC Waypoint event when changed.
    if now - g.waypoint_ms >= WAYPOINT_EVERY_MS {
        g.waypoint_ms = now;
        let wp = match unsafe { rt::waypoint() } {
            Some(pos) => WaypointSnapshot::at(pos),
            None => WaypointSnapshot::default(),
        };
        if wp != g.local_waypoint {
            g.local_waypoint = wp;
            if let Some(ipc) = IPC.get() {
                // SAFETY: DLL script thread is the sole producer of `game_to_client`.
                let _ = unsafe { ipc.game_to_client().push(IpcEvent::waypoint(0, wp.active != 0, wp.pos)) };
            }
        }
    }

    // 7. Equal client story-protagonist role switch (Extra `ROLE_ANY` stays natively on local protagonist
    //    and publishes a remote-only civilian NPC via `remote_published_model` — zero local NPC `CHANGE_PLAYER_PED`).
    let is_extra_role = g.extra_role_gate.is_extra_active(server_connected, local_id, assigned_role, now);
    g.role_switch.set_extra_npc_model(None);
    if !server_connected || !is_extra_role {
        g.extra_role_logged = false;
    } else if !g.extra_role_logged && world_settled && !signals.loading {
        g.extra_role_logged = true;
        let pub_npc = protagonist::fallback_extra_npc_for_peer(local_id);
        log!(
            "extra role (any): keeping native local story protagonist (phone & melee intact); publishing remote NPC {pub_npc:#018x} for player #{local_id}"
        );
    }

    // Passive phone safety guard: never forces a character swap (`CHANGE_PLAYER_PED`).
    // Only cancels secondary item interaction if an external tool placed a non-protagonist ped in
    // control (which lacks `PlayerCharacterComponent` and crashes Phone -> Contacts at `0x3de5770`).
    if protagonist::known_role_for_model(local_model).is_none()
        && unsafe {
            call(Native::IsPedInItemInteraction, Args::new().entity(me).flag(false))
                .is_some_and(|r| r[0] as u8 != 0)
        }
    {
        unsafe {
            call(Native::ClearPedSecondaryTask, Args::new().entity(me));
        }
        if now - g.extra_phone_warn_ms > 2_500.0 {
            g.extra_phone_warn_ms = now;
            g.coop_menu.set_toast("NON-PROTAGONIST: NO PHONE", now);
            log!("phone guard: passively cancelled secondary item task on non-protagonist ped ({local_model:#018x}) without swapping");
        }
    }
    let role_switch_auto = server_connected
        && feature_flags & feature::ROLE_SWITCH != 0
        && AUTO_ROLE_SWITCH_OFF.load(Ordering::Relaxed) == 0;
    let switch_enabled = world_settled && role_switch_auto && !is_extra_role;
    let role_gate = mission::role_switch_gate(switch_enabled, story, g.role_switch.is_active());
    if let (Some(pos), Some(h)) = (local_pos, unsafe { heading(me) }) {
        crash::push(now as u32, phase::ROLE_SWITCH, u64::from(assigned_role), local_model);
        let moving = unsafe {
            asks(Native::IsPedJumping, me)
                || asks(Native::IsPedFalling, me)
                || asks(Native::IsPedClimbing, me)
                || asks(Native::IsPedVaulting, me)
                || asks(Native::IsPedClimbingLadder, me)
        };
        let busy = protagonist::switch_busy(&SwitchBusy {
            in_vehicle: in_veh,
            dead: unsafe { asks(Native::IsEntityDead, me) || asks(Native::IsPedDeadOrDying, me) },
            ragdoll: unsafe { asks(Native::IsPedRagdoll, me) },
            down: g.fight.is_downed(),
            held: false,
            faded: signals.faded_out || signals.fading_out,
            in_cutscene: story.in_cutscene,
            player_switching,
            unsettled: !world_settled,
            moving,
        });
        let fallback_outfit = g.secondary.map_or(0, |s| s.1);
        let revive_active_pre = world_settled
            && server_connected
            && feature_flags & feature::REVIVE != 0
            && client_state
                .as_ref()
                .is_some_and(|cs| cs.remotes.iter().any(|s| s.active != 0 && s.player_id != 0));
        match role_gate {
            RoleGate::Run { enabled } => {
                let ev = g.role_switch.step_with_revive(
                    &mut Live,
                    enabled,
                    assigned_role,
                    local_model,
                    me,
                    pos,
                    h,
                    busy,
                    fallback_outfit,
                    revive_active_pre,
                    now,
                );
                log_switch(ev);
            }
            RoleGate::Hold => {}
            RoleGate::Restore => {
                let ev = g.role_switch.step(&mut Live, false, assigned_role, local_model, me, pos, h, false, fallback_outfit, now);
                log_switch(ev);
            }
        }
    }
    CAM_SWITCH_HOLD.with(|cell| {
        if let Some((ch, cp, rem)) = cell.get() {
            unsafe {
                let _ = call(Native::SetGameplayCamRelativeRotation, Args::new().float(ch).float(cp));
            }
            cell.set(if rem > 1 { Some((ch, cp, rem - 1)) } else { None });
        }
    });

    // 8. Remote stand-ins (up to 3 active remote players, on-foot + outfits + seats + combat).
    if world_settled && server_connected {
        g.session_health.begin(now);
    } else if !server_connected
        && let Some(report) = g.session_health.finish(now)
    {
        log!("{report}");
        let (dup, stale) = g.world_pop.delete_ledger_stats();
        let (hangs, max_hang_ms) = crash::hang_stats();
        g.sync_diag.delete_ledger_dups = dup;
        g.sync_diag.delete_ledger_stale_skips = stale;
        g.sync_diag.hang_events = hangs;
        g.sync_diag.max_hang_ms = max_hang_ms;
        if g.sync_diag.has_activity() {
            log!("{}", g.sync_diag.format_summary("final"));
        }
        g.sync_diag.reset();
        g.door_hold.clear();
    }
    let allow_spawn = world_settled && server_connected && crate::spawn_enabled(spawn_forced(), client_alive, feature_flags);
    let outfits_on = feature_flags & feature::OUTFITS != 0;
    let mut active_slots: Vec<RemotePlayerSlot> = Vec::with_capacity(MAX_REMOTES);
    if let Some(cs) = &client_state {
        for slot in &cs.remotes {
            if slot.active != 0 && slot.player_id != 0 && slot.pos.iter().all(|c| c.is_finite()) && slot.age_ms < u32::MAX {
                active_slots.push(*slot);
            }
        }
    }
    g.party = client_state.as_ref().map_or_else(PartyState::default, |cs| cs.party);
    let combat_on = world_settled && server_connected && feature_flags & feature::COMBAT != 0;
    let vehicles_on = world_settled && server_connected && feature_flags & feature::VEHICLES != 0;
    let in_cutscene = story.in_cutscene || player_switching;
    // Only freeze shared vehicle ticks & Phase 4 mirroring during real screen blocks,
    // character switches, or story-mission cutscenes — never on free-roam camera angles.
    let hard_cutscene = signals.loading
        || signals.faded_out
        || signals.fading_out
        || player_switching
        || (story.in_mission && story.in_cutscene);

    // 8a. Phase 2 shared vehicles (owner publishes; everyone else steers a proxy).
    g.col_scheduler.begin_tick(local_pos, now);
    let vehicle_slots: Vec<VehicleSlot> = client_state.as_ref().map(|cs| cs.vehicles.iter().filter(|v| v.active != 0).copied().collect()).unwrap_or_default();
    let mut on_foot: Vec<Vec3> = active_slots.iter().filter(|s| s.flags & pflag::IN_VEHICLE == 0).map(|s| s.pos).collect();
    if !in_veh && let Some(p) = local_pos {
        on_foot.push(p);
    }
    let published = if hard_cutscene && vehicles_on {
        // A cutscene or character switch: proxies wait where they are.
        vehicles::Published::default()
    } else {
        let mirrors = g.world_pop.mirror_vehicles();
        let mirror_pop_ids = g.world_pop.mirror_pop_ids();
        let ctx = vehicles::Ctx {
            me,
            local_pos,
            local_id,
            enabled: vehicles_on,
            can_spawn: rt::can_vehicles(),
            pool_ok: g.veh_pool_ok,
            slots: &vehicle_slots,
            on_foot: &on_foot,
            in_mission: story.in_mission,
            mirrors: &mirrors,
            mirror_pop_ids: &mirror_pop_ids,
            boarding_veh: g.passenger_board.boarding_veh(),
            now,
        };
        unsafe { g.vehicles.tick(&ctx, &mut g.col_scheduler, &mut g.veh_damages) }
    };
    SHARED_VEHICLES.store(g.vehicles.shared_count() as u32, Ordering::Relaxed);
    {
        let vd = g.vehicles.take_health_delta();
        for _ in 0..vd.warps {
            g.session_health.record_veh_warp(vd.max_warp_gap_m);
        }
        for _ in 0..vd.col_holds {
            g.session_health.record_veh_col_hold();
        }
        for _ in 0..vd.col_timeouts {
            g.session_health.record_veh_col_timeout();
        }
        g.sync_diag.veh_visual_applies = g.sync_diag.veh_visual_applies.saturating_add(vd.visual_applies);
    }

    if !allow_spawn {
        for mut av in g.avatars.drain(..) {
            unsafe { av.remove() };
        }
    } else {
        // Remove stand-ins whose remote player is no longer in `active_slots`.
        let mut keep_avatars = Vec::with_capacity(g.avatars.len());
        for mut av in g.avatars.drain(..) {
            if active_slots.iter().any(|s| s.player_id == av.player_id) {
                keep_avatars.push(av);
            } else {
                unsafe { av.remove() };
            }
        }
        g.avatars = keep_avatars;

        let local_pair = (local_model, g.local_outfit.hash);
        let prefer_role_model = EXACT_REMOTE_MODEL.load(Ordering::Relaxed) == 0;
        let fallback_outfit = g.secondary.map_or(0, |s| s.1);
        let my_weapon = unsafe { held_weapon(me) };
        let my_class = unsafe { g.fight.class_of(my_weapon) };
        let my_rel_group = unsafe {
            call(Native::GetPedRelationshipGroupHash, Args::new().entity(me))
                .map(|r| r[0] as u32)
                .filter(|h| *h != 0)
        };
        let me_entering_veh = g.vehicles.entering.is_some() || unsafe { asks(Native::IsPedGettingIntoAVehicle, me) };
        let allow_mutations = mission::allows_stand_in_mutations(
            gameplay_cam_raw,
            g.bot_cam.is_rendering(),
            pause_or_frontend,
            signals.loading,
            signals.faded_out || signals.fading_out,
            player_switching,
        );
        let me_melee_engaged = combat_on && now - g.local_melee_ms < combat::MELEE_ENGAGED_HOLD_MS;
        let mut protected: Vec<Entity> = g.avatars.iter().filter_map(Avatar::id).collect();
        protected.push(me);
        let pop_vehicles: Vec<Entity> = if active_slots.is_empty() {
            Vec::new()
        } else {
            let mut list: Vec<Entity> = g.world_pop.mirror_vehicles().into_iter().map(|(id, _, _)| id).collect();
            list.extend(g.world_pop.owner_published_vehicle_entries().into_iter().map(|(_, id, _)| id));
            list
        };

        for slot in active_slots.iter().take(MAX_STAND_INS) {
            if !g.avatars.iter().any(|a| a.player_id == slot.player_id) && g.avatars.len() < MAX_STAND_INS {
                g.avatars.push(Avatar::new(slot));
            }
            let other_driver_locked: Vec<Entity> = g
                .avatars
                .iter()
                .filter(|a| a.player_id != slot.player_id)
                .filter_map(|a| a.driver_locked_veh)
                .collect();
            if let Some(av) = g.avatars.iter_mut().find(|a| a.player_id == slot.player_id) {
                crash::push(now as u32, phase::AVATAR_UPDATE, slot.model_key, u64::from(slot.player_id));
                let extra_fallback = if slot.role == protagonist::ROLE_ANY {
                    protagonist::fallback_extra_npc_for_peer(slot.player_id)
                } else {
                    0
                };
                let wanted = walk::choose_model_with_extra(
                    (slot.model_key, slot.outfit_hash),
                    slot.role,
                    extra_fallback,
                    g.secondary,
                    local_pair,
                    assigned_role,
                    prefer_role_model,
                );
                let reviving_target = if !walk::remote_is_downed(slot.flags, slot.revive) {
                    if g.party.local_revive == ReviveKind::Reviving as u8 && g.party.local_reviver == slot.player_id {
                        local_pos
                    } else if let Some(downed_peer) = active_slots.iter().find(|other| {
                        other.player_id != slot.player_id
                            && other.revive == ReviveKind::Reviving as u8
                            && other.reviver == slot.player_id
                    }) {
                        Some(downed_peer.pos)
                    } else if slot.reviver != 0 {
                        local_pos.or(Some(slot.pos))
                    } else {
                        None
                    }
                } else {
                    None
                };
                let ctx = AvatarCtx {
                    me,
                    local_pos,
                    my_rel_group,
                    my_vehicle: g.vehicles.local.map(|l| l.id),
                    me_entering_veh,
                    my_weapon,
                    my_class,
                    combat_on,
                    vehicles_on,
                    vehicles: &g.vehicles,
                    vehicle_slots: &vehicle_slots,
                    pop_vehicles: &pop_vehicles,
                    protected: &protected,
                    other_driver_locked: &other_driver_locked,
                    reviving_target,
                    allow_mutations,
                    me_melee_engaged,
                    remote_anim: g.last_anim_remote.as_ref(),
                };
                unsafe {
                    av.update(slot, wanted, fallback_outfit, outfits_on, local_pos, &mut g.spawn_gate, g.ped_pool_ok, now, &g.tune, &ctx);
                }
                let ad = std::mem::take(&mut av.health_delta);
                for _ in 0..ad.ped_warps {
                    g.session_health.record_ped_warp(ad.max_gap_m);
                }
                for _ in 0..ad.stuck_warps {
                    g.session_health.record_stuck_warp(ad.max_gap_m);
                }
                for _ in 0..ad.recreate_tp {
                    g.session_health.record_stand_in_recreate(RecreateReason::TeleportGap, Some(ad.max_gap_m));
                }
                for _ in 0..ad.recreate_other {
                    g.session_health.record_stand_in_recreate(RecreateReason::Other, None);
                }
                let dd = std::mem::take(&mut av.diag_delta);
                g.sync_diag.shots_rx = g.sync_diag.shots_rx.saturating_add(dd.shots_rx);
                g.sync_diag.shots_native = g.sync_diag.shots_native.saturating_add(dd.shots_native);
                g.sync_diag.shots_tracer = g.sync_diag.shots_tracer.saturating_add(dd.shots_tracer);
                g.sync_diag.shots_skipped_unarmed =
                    g.sync_diag.shots_skipped_unarmed.saturating_add(dd.shots_skipped_unarmed);
                g.sync_diag.reloads_started = g.sync_diag.reloads_started.saturating_add(dd.reloads_started);
                g.sync_diag.reloads_confirmed = g.sync_diag.reloads_confirmed.saturating_add(dd.reloads_confirmed);
                g.sync_diag.driveby_aims = g.sync_diag.driveby_aims.saturating_add(dd.driveby_aims);
                g.sync_diag.driveby_stops = g.sync_diag.driveby_stops.saturating_add(dd.driveby_stops);
                g.sync_diag.driveby_shots = g.sync_diag.driveby_shots.saturating_add(dd.driveby_shots);
                g.sync_diag.seat_shuffles = g.sync_diag.seat_shuffles.saturating_add(dd.seat_shuffles);
                if let Some(busy_net) = av.boarding.door_busy_net_id(av.riding, now)
                    && let Some(vid) = g.vehicles.bound(busy_net)
                {
                    g.door_hold.mark_busy(vid, now);
                }
            }
        }
    }
    if g.session_health.pos_sample_due(now) {
        for slot in &active_slots {
            if slot.flags & (pflag::IN_VEHICLE | pflag::DEAD) != 0 {
                continue;
            }
            if let Some(av) = g.avatars.iter().find(|a| a.player_id == slot.player_id)
                && let Some(id) = av.id()
                && unsafe { exists(id) }
                && let Some(here) = unsafe { coords(id) }
            {
                g.session_health.record_ped_error(walk::far(here, slot.pos));
            }
        }
        for err in unsafe { g.vehicles.proxy_pos_errors(&vehicle_slots) } {
            g.session_health.record_veh_error(err);
        }
    }
    let live_stand_ins = g.avatars.iter().filter(|a| a.is_here()).count() as u32;
    STAND_INS.store(live_stand_ins, Ordering::Relaxed);

    // 8a-enter. Zero friendly carjacking (Layer 3 hard fallback for doorless bikes/boats/quads
    // and any edge case where the player entry controller targets an occupied teammate seat):
    // break active jack/entry immediately via CLEAR_PED_TASKS_IMMEDIATELY (never TASK_ENTER_VEHICLE
    // on PlayerPedId, which the player entry controller ignores) and seat directly into the free
    // passenger seat when within 5.5 m.
    let can_guard_enter = !mute_active && !g.fight.is_downed() && (live_stand_ins > 0 || !active_slots.is_empty());
    // Local boat-deck safety: when the local player stands or stumbles on a shared moving
    // boat deck, suppress proxy hull-collision crush damage (`ENTITY_PROOF_COLLISION = 0x08`)
    // and velocity-correction ragdoll loops while keeping bullets/melee/explosions intact.
    let want_boat_deck_guard = vehicles_on
        && !in_veh
        && !mute_active
        && !g.fight.is_downed()
        && !signals.loading
        && !player_switching
        && local_pos.is_some_and(|lp| unsafe {
            let swimming = asks(Native::IsPedSwimming, me);
            if swimming {
                return false;
            }
            let cands = g.vehicles.deck_candidates();
            walk::on_shared_boat_deck(lp, true, false, &cands)
        });
    let deck_guard_step = g.boat_deck_guard.step(me, want_boat_deck_guard, now);
    unsafe {
        if let Some(old_ped) = deck_guard_step.clear
            && exists(old_ped)
        {
            call(Native::SetEntityProofs, Args::new().entity(old_ped).int(0).flag(false));
            call(Native::SetPedCanRagdoll, Args::new().entity(old_ped).flag(true));
        }
        if let Some(new_ped) = deck_guard_step.set {
            call(
                Native::SetEntityProofs,
                Args::new().entity(new_ped).int(walk::ENTITY_PROOF_COLLISION).flag(false),
            );
            call(Native::SetPedCanRagdoll, Args::new().entity(new_ped).flag(false));
        }
    }
    let me_jacking = can_guard_enter && unsafe { asks(Native::IsPedJacking, me) };
    let jacked_teammate = if can_guard_enter {
        g.avatars
            .iter()
            .filter_map(Avatar::id)
            .find(|t| unsafe { exists(*t) && asks(Native::IsPedBeingJacked, *t) })
    } else {
        None
    };
    let entering = if can_guard_enter {
        g.vehicles
            .entering
            .filter(|v| unsafe { exists(*v) })
            .or_else(|| {
                if !me_jacking && jacked_teammate.is_none() {
                    return None;
                }
                unsafe {
                    call(Native::GetVehiclePedIsEntering, Args::new().entity(me).flag(false))
                        .and_then(entity_of)
                        .filter(|v| exists(*v))
                        .or_else(|| {
                            jacked_teammate.and_then(|t| {
                                call(Native::GetVehiclePedIsUsing, Args::new().entity(t).flag(false))
                                    .and_then(entity_of)
                                    .filter(|v| exists(*v))
                            })
                        })
                        .or_else(|| {
                            call(Native::GetVehiclePedIsUsing, Args::new().entity(me).flag(false))
                                .and_then(entity_of)
                                .filter(|v| exists(*v))
                        })
                        .or_else(|| g.avatars.iter().find_map(|av| av.driver_locked_veh).filter(|v| exists(*v)))
                }
            })
    } else {
        None
    };
    match entering {
        Some(vid) => unsafe {
            let teammates: Vec<Entity> = g.avatars.iter().filter_map(Avatar::id).collect();
            let net = g.vehicles.net_id_of(vid);
            let trying = call(Native::GetSeatPedIsTryingToEnter, Args::new().entity(me)).map_or(-1, |r| r[0] as i32);
            let max = call(Native::GetVehicleMaxNumberOfPassengers, Args::new().entity(vid))
                .map_or(3, |r| r[0] as i32)
                .clamp(0, crate::vehicle::MAX_PASSENGER_SEATS);
            let holder = |s: i8| match call(Native::GetPedInVehicleSeat, Args::new().entity(vid).int(i32::from(s))).and_then(entity_of) {
                None => crate::vehicle::SeatHolder::Empty,
                Some(p) if p == me => crate::vehicle::SeatHolder::Itself,
                Some(p) if teammates.contains(&p) => crate::vehicle::SeatHolder::Teammate,
                Some(_) => crate::vehicle::SeatHolder::Other,
            };
            let claimed = |s: i8| {
                net != 0
                    && active_slots
                        .iter()
                        .any(|sl| sl.flags & pflag::IN_VEHICLE != 0 && sl.vehicle_net_id == net && sl.seat == s)
            };
            let local_already_passenger = g.vehicles.local.is_some_and(|l| l.id == vid && l.seat >= 0)
                || (0..(max as i8)).any(|s| matches!(holder(s), crate::vehicle::SeatHolder::Itself));
            let clear_stuck_victim = |victim: Entity, last_clear_ms: &mut f64| {
                if now - *last_clear_ms < 500.0 || !exists(victim) {
                    return;
                }
                *last_clear_ms = now;
                let victim_seat = (-1..(max as i8))
                    .find(|&s| {
                        call(Native::GetPedInVehicleSeat, Args::new().entity(vid).int(i32::from(s)))
                            .and_then(entity_of)
                            == Some(victim)
                    })
                    .unwrap_or(coop_proto::DRIVER_SEAT);
                call(Native::ClearPedTasksImmediately, Args::new().entity(victim).flag(false).flag(true));
                call(Native::SetPedConfigFlag, Args::new().entity(victim).int(combat::STAND_IN_NO_JACK_FLAG).flag(true));
                call(Native::SetPedIntoVehicle, Args::new().entity(victim).entity(vid).int(i32::from(victim_seat)));
                call(Native::SetPedCanBeKnockedOffVehicle, Args::new().entity(victim).int(1));
            };
            let mut fix = if local_already_passenger {
                // Once seated in a passenger seat, NEVER bounce the local player between seats or cancel
                // their tasks. If the stand-in's `IsPedBeingJacked` reaction stayed stuck, clear it cleanly.
                if let Some(victim) = jacked_teammate {
                    clear_stuck_victim(victim, &mut g.jack_victim_clear_ms);
                }
                crate::vehicle::EnterFix::Nothing
            } else {
                g.enter_guard.step(Some(vid), trying, holder, claimed, max, now)
            };
            if matches!(fix, crate::vehicle::EnterFix::Nothing) && !local_already_passenger && (me_jacking || jacked_teammate.is_some()) {
                let teammate_in_vid = jacked_teammate.is_some()
                    || (-1..=(max as i8)).any(|s| matches!(holder(s), crate::vehicle::SeatHolder::Teammate) || claimed(s));
                if teammate_in_vid {
                    let free_seat = (0..(max as i8)).find(|&s| matches!(holder(s), crate::vehicle::SeatHolder::Empty) && !claimed(s));
                    fix = match free_seat {
                        Some(seat) => crate::vehicle::EnterFix::Redirect { seat },
                        None => crate::vehicle::EnterFix::Cancel,
                    };
                }
            }
            match fix {
                crate::vehicle::EnterFix::Nothing => {}
                crate::vehicle::EnterFix::Redirect { seat } => {
                    crash::push(now as u32, phase::VEHICLE_SEAT, u64::from(net), 0xc1ea);
                    // Lock Flag 3 ON on all live stand-ins FIRST so neither external jacking nor
                    // the 3.17 s CTaskInVehicleSeatShuffle can ever fire while boarding or riding.
                    let action = g.passenger_board.start_boarding(vid, seat, local_pos, now);
                    sync_stand_ins_no_jack(&mut g.avatars, true, now);
                    call(Native::ClearPedTasksImmediately, Args::new().entity(me).flag(false).flag(true));
                    if let crate::vehicle::PassengerBoardAction::StartTask { vid: bvid, seat: bseat } = action
                        && coords(me)
                            .zip(coords(bvid))
                            .is_some_and(|(a, b)| walk::far(a, b) <= crate::vehicle::PASSENGER_BOARD_MAX_DIST_M)
                    {
                        call(
                            Native::TaskEnterVehicle,
                            Args::new()
                                .entity(me)
                                .entity(bvid)
                                .int(crate::vehicle::PASSENGER_BOARD_TASK_TIMEOUT_MS)
                                .int(i32::from(bseat))
                                .float(crate::vehicle::PASSENGER_BOARD_MOVE_BLEND)
                                .int(1),
                        );
                    }
                    if let Some(victim) = jacked_teammate {
                        clear_stuck_victim(victim, &mut g.jack_victim_clear_ms);
                    }
                    for av in &mut g.avatars {
                        av.seat_ms = f64::MIN;
                    }
                    log!(
                        "vehicle #{net}: a teammate holds seat {trying}; starting animated passenger entry into seat {seat} (Flag 3 locked)"
                    );
                }
                crate::vehicle::EnterFix::Cancel => {
                    crash::push(now as u32, phase::VEHICLE_SEAT, u64::from(net), 0xc1eb);
                    g.passenger_board.hold_cancel(now);
                    sync_stand_ins_no_jack(&mut g.avatars, true, now);
                    call(Native::ClearPedTasksImmediately, Args::new().entity(me).flag(false).flag(true));
                    if let Some(victim) = jacked_teammate {
                        clear_stuck_victim(victim, &mut g.jack_victim_clear_ms);
                    }
                    for av in &mut g.avatars {
                        av.seat_ms = f64::MIN;
                    }
                    if now - g.enter_cancel_log_ms >= 2_000.0 {
                        g.enter_cancel_log_ms = now;
                        log!("vehicle #{net}: no free seat without pulling a teammate out; entry cancelled immediately");
                    }
                }
            }
        },
        None => {
            if me_jacking && jacked_teammate.is_some() {
                unsafe {
                    g.passenger_board.hold_cancel(now);
                    sync_stand_ins_no_jack(&mut g.avatars, true, now);
                    call(Native::ClearPedTasksImmediately, Args::new().entity(me).flag(false).flag(true));
                }
                for av in &mut g.avatars {
                    av.seat_ms = f64::MIN;
                }
            }
            let _ = g.enter_guard.step(None, -1, |_| crate::vehicle::SeatHolder::Empty, |_| false, 0, now);
        }
    }
    if can_guard_enter {
        unsafe {
            let seated_passenger_with_teammate = g.vehicles.local.and_then(|l| {
                if l.seat < 0 || !exists(l.id) {
                    return None;
                }
                let teammate_in_same = g.avatars.iter().any(|av| {
                    if l.net_id != 0 && av.riding == Some(l.net_id) {
                        return true;
                    }
                    av.id().is_some_and(|tid| {
                        exists(tid)
                            && call(Native::GetVehiclePedIsUsing, Args::new().entity(tid).flag(false))
                                .and_then(entity_of)
                                == Some(l.id)
                    })
                }) || (l.net_id != 0
                    && active_slots
                        .iter()
                        .any(|sl| sl.flags & pflag::IN_VEHICLE != 0 && sl.vehicle_net_id == l.net_id));
                teammate_in_same.then_some(l.id)
            });
            let (target_veh_pos, target_seat_free) = match g.passenger_board.boarding_target() {
                Some((bvid, bseat)) if exists(bvid) => {
                    let occ = call(
                        Native::GetPedInVehicleSeat,
                        Args::new().entity(bvid).int(i32::from(bseat)),
                    )
                    .and_then(entity_of);
                    (coords(bvid), occ.is_none() || occ == Some(me))
                }
                _ => (None, false),
            };
            let obs = crate::vehicle::PassengerBoardObs {
                seated_passenger_with_teammate,
                me_getting_in: asks(Native::IsPedGettingIntoAVehicle, me),
                me_pos: local_pos,
                target_veh_pos,
                target_seat_free,
            };
            if let crate::vehicle::PassengerBoardAction::SeatFallback { vid, seat } = g.passenger_board.step(obs, now)
                && exists(vid)
            {
                sync_stand_ins_no_jack(&mut g.avatars, true, now);
                call(Native::ClearPedTasksImmediately, Args::new().entity(me).flag(false).flag(true));
                call(Native::SetPedIntoVehicle, Args::new().entity(me).entity(vid).int(i32::from(seat)));
                let net = g.vehicles.net_id_of(vid);
                log!("vehicle #{net}: animated passenger entry fell back to direct seat {seat} (Flag 3 held, no jack)");
            }
            sync_stand_ins_no_jack(&mut g.avatars, g.passenger_board.want_no_jack(), now);
        }
    } else {
        g.passenger_board.reset();
        unsafe { sync_stand_ins_no_jack(&mut g.avatars, false, now) };
    }

    // 8a-cam. 3rd-person Bot spectate/control camera (tied to live `mute_local_input`).
    let want_bot_cam = mute_active && allow_spawn && !in_cutscene && !signals.loading && !player_switching;
    let cam_target = if want_bot_cam { unsafe { bot_cam_target(&g.avatars) } } else { None };
    if want_bot_cam && let Some(ipc) = IPC.get() {
        let (yaw, pitch) = ipc.bot_cam_orbit();
        g.bot_cam.set_orbit(yaw, pitch);
    }
    if want_bot_cam || g.bot_cam.has_resources() {
        crash::push(now as u32, phase::BOT_CAMERA, u64::from(want_bot_cam), cam_target.map_or(0, |t| t.entity[0]));
        let cam_active = g.bot_cam.step(&mut LiveCam, want_bot_cam, cam_target, now);
        if cam_active != g.bot_cam_logged {
            g.bot_cam_logged = cam_active;
            log!(
                "bot 3rd-person camera: {}",
                if cam_active {
                    "ACTIVE (following Bot + streaming focus)"
                } else {
                    "RESTORED (gameplay camera + local focus)"
                }
            );
        }
    }

    // 8b. Phase 3: impacts on the local player (the title's own damage event,
    // the attacker's clone as the inflictor), other players' explosions
    // (visible fireball VFX, close-range zero damage), revive & clean respawn,
    // the party wanted level, plus blocking raw AI damage from stand-in CRIMINAL group.
    unsafe {
        g.fight.sync_ai_melee_damage(combat_on);
        if combat_on {
            if g.rel_damage_guarded_ped != Some(me) || now - g.rel_damage_guard_ms >= 1_000.0 {
                if let Some(prev_me) = g.rel_damage_guarded_ped
                    && prev_me != me
                    && exists(prev_me)
                {
                    call(
                        Native::SetEntityCanBeDamagedByRelationshipGroup,
                        Args::new().entity(prev_me).flag(true).cell(u64::from(combat::STAND_IN_REL_GROUP_CRIMINAL)),
                    );
                }
                call(
                    Native::SetEntityCanBeDamagedByRelationshipGroup,
                    Args::new().entity(me).flag(false).cell(u64::from(combat::STAND_IN_REL_GROUP_CRIMINAL)),
                );
                g.rel_damage_guarded_ped = Some(me);
                g.rel_damage_guard_ms = now;
            }
        } else if g.rel_damage_guarded_ped.is_some() {
            restore_rel_group_damage(g, Some(me));
        }
    }
    // Co-op Downed & revive: never gated on cutscenes (the title's death camera looks
    // like one, which used to disable the revive and hand the player to the hospital).
    let revive_on = world_settled && server_connected && feature_flags & feature::REVIVE != 0;
    let revive_active = revive_on && !active_slots.is_empty();
    if combat_on {
        for ev in &impacts {
            let source = g.avatars.iter().find(|a| a.player_id == ev.role).and_then(Avatar::id);
            unsafe { g.fight.apply_impact(me, ev, source, revive_active, now) };
        }
        for ev in &explosions {
            unsafe { g.fight.show_explosion(ev, local_pos, now) };
        }
    }
    let server_revive = ReviveKind::from_u8(g.party.local_revive).unwrap_or_default();
    let is_secondary = assigned_role == coop_proto::Protagonist::Secondary as u8;
    let primary_spot = active_slots
        .iter()
        .find(|s| s.role == coop_proto::Protagonist::Primary as u8)
        .or_else(|| active_slots.first())
        .map(|s| {
            let p_alive = s.flags & pflag::DEAD == 0 && s.revive == ReviveKind::Alive as u8;
            (s.pos, s.heading, p_alive)
        });
    let party_ctx = PartyCtx {
        me,
        enabled: revive_on,
        loading: signals.loading,
        faded: signals.faded_out || signals.fading_out,
        local_pos,
        partners: active_slots.len(),
        server: server_revive,
        in_vehicle: in_veh,
        is_secondary,
        primary_spot,
        now,
    };
    let party_out = unsafe { g.fight.party_tick(&party_ctx) };
    let wanted_on = world_settled && server_connected && feature_flags & feature::SHARED_WANTED != 0;
    let (wanted_level, wanted_epoch) = unsafe { g.fight.wanted_tick(me, g.party.party_wanted, g.party.wanted_epoch, wanted_on, now) };

    // 8c. Phase 4: Open-World OneSync population, entity object pooling, police AI & Mission Wingman.
    let open_world_on = world_settled && server_connected && feature_flags & feature::OPEN_WORLD != 0;
    let police_ai_on = open_world_on && feature_flags & feature::POLICE_AI != 0;
    let mission_wingman_on = open_world_on && feature_flags & feature::MISSION_WINGMAN != 0;
    if open_world_on {
        for ev in &pop_impacts {
            unsafe { g.world_pop.on_entity_impact(me, ev, now) };
        }
    }
    let mut protected_peds: Vec<Entity> = g.avatars.iter().filter_map(Avatar::id).collect();
    protected_peds.push(me);
    if let Some(orig) = g.role_switch.parked_orig()
        && !protected_peds.contains(&orig)
    {
        protected_peds.push(orig);
    }
    if let Some(parked) = g.dedup.parked()
        && !protected_peds.contains(&parked.id)
    {
        protected_peds.push(parked.id);
    }
    let protected_vehs = g.vehicles.bound_entities();
    let shared_vehs = g.vehicles.shared_bindings();
    let pending_vehicle_asks = g.vehicles.pending_asks();
    let (script_veh_used, script_veh_cap) = rt::script_vehicle_count()
        .map_or((0, crate::health::ENGINE_SCRIPT_VEH_CAP as u16), |(u, c)| (u.min(u32::from(u16::MAX)) as u16, c.min(u32::from(u16::MAX)) as u16));
    let (pending_veh_used, pending_veh_cap) = rt::pending_vehicle_count()
        .map_or((0, crate::layout::PENDING_VEH_CAP as u16), |(u, c)| (u.min(u32::from(u16::MAX)) as u16, c.min(u32::from(u16::MAX)) as u16));
    let (ped_pool_used, ped_pool_cap) = unsafe { rt::ped_pool_fill() }
        .map_or((0, crate::health::ENGINE_PED_CAP as u16), |(u, c)| (u.min(u32::from(u16::MAX)) as u16, c.min(u32::from(u16::MAX)) as u16));
    let (veh_pool_used, veh_pool_cap) = unsafe { rt::vehicle_pool_fill() }
        .map_or((0, 700), |(u, c)| (u.min(u32::from(u16::MAX)) as u16, c.min(u32::from(u16::MAX)) as u16));
    let pools = crate::full_pop::PhysicalPoolState {
        health: g.health_gate,
        script_veh_used,
        script_veh_cap,
        pending_veh_used,
        pending_veh_cap,
        ped_pool_used,
        ped_pool_cap,
        veh_pool_used,
        veh_pool_cap,
        in_mission: story.in_mission,
    };
    let (wrote_pop_local, pop_tel) = {
        let remote_pop_ref = g.has_pop_remote.then_some(g.last_pop_remote.as_ref());
        let wctx = WorldCtx {
            me,
            local_pos,
            server_connected: world_settled && server_connected,
            local_veh: g.vehicles.local.map(|l| l.id),
            entering_veh: g.vehicles.entering,
            pending_vehicle_asks: &pending_vehicle_asks,
            open_world_on,
            police_ai_on,
            wanted_level: wanted_level.max(g.party.party_wanted),
            mission_wingman_on,
            in_mission: story.in_mission,
            in_cutscene: hard_cutscene,
            story_probe_on: story_probe_on(),
            sync_s0_on: sync_s0_on(),
            sync_s1_cascade_guard: sync_s1_guard_on(),
            sync_s3_occupant_guard: sync_s3_occupant_guard_on(),
            sync_oriented_clearance: sync_oriented_clearance_on(),
            sync_occupant_hold: sync_occupant_hold_on(),
            health: g.health_gate,
            pools,
            protected_peds: &protected_peds,
            protected_vehs: &protected_vehs,
            shared_vehs: &shared_vehs,
            fallback_outfit: g.secondary.map_or(0, |s| s.1),
            remote_pop: remote_pop_ref,
            now,
        };
        unsafe { g.world_pop.tick(&wctx, &mut g.pop_local_buf, &mut g.col_scheduler, &mut g.veh_damages) }
    };
    let zone_owner_shared = remote_pop_zone.is_some_and(|z| z.is_owner != 0 && z.solo == 0);
    if let Some(vid) = g.passenger_board.boarding_veh() {
        g.door_hold.mark_busy(vid, now);
    }
    if let Some(vid) = g.vehicles.entering {
        g.door_hold.mark_busy(vid, now);
    }
    g.door_hold.prune(now);
    if world_settled && server_connected && !hard_cutscene {
        unsafe { step_vehicle_looks(g, zone_owner_shared, now) };
        unsafe { step_vehicle_damages(g, zone_owner_shared, now) };
    }
    if let Some(col_pos) = g.col_scheduler.finish_tick() {
        unsafe { call(Native::RequestCollisionAtCoord, Args::new().vector(col_pos)) };
    }
    if let Some(z) = remote_pop_zone {
        g.session_health.observe_zone(z.cell_x, z.cell_y, z.owner_id, z.is_owner != 0, z.solo != 0);
    }
    for _ in 0..pop_tel.mirror_veh_warps {
        g.session_health.record_veh_warp(0.0);
    }
    for _ in 0..pop_tel.mirror_col_holds {
        g.session_health.record_veh_col_hold();
    }
    for _ in 0..pop_tel.mirror_col_timeouts {
        g.session_health.record_veh_col_timeout();
    }
    g.sync_diag.veh_visual_applies = g.sync_diag.veh_visual_applies.saturating_add(pop_tel.mirror_visual_applies);
    if wrote_pop_local && let Some(ipc) = IPC.get() {
        ipc.write_pop_local(&g.pop_local_buf);
    }
    set_phase4_telemetry(g.health_gate.alloc_frag_pct, g.health_gate.alloc_list_ok, &pop_tel);

    // 9. Secondary protagonist NPC dedup (paused during missions/cutscenes).
    if now - g.dedup_ms >= DEDUP_EVERY_MS {
        g.dedup_ms = now;
        crash::push(now as u32, phase::DEDUP_SECONDARY, 0, 0);
        let stand_in_info: Vec<StandIn> =
            g.avatars.iter().map(|a| StandIn { role: a.role, model: a.model, here: a.is_here() }).collect();
        let dedup_flag = server_connected && feature_flags & feature::DEDUP_SECONDARY != 0 && DEDUP_OFF.load(Ordering::Relaxed) == 0;
        let want_dedup = mission::dedup_allowed(
            protagonist::should_dedup(dedup_flag, assigned_role, local_model, &stand_in_info, g.secondary.map(|s| s.0)),
            story,
        );
        let owned = g.role_switch.parked_orig();
        let urgent_release = !dedup_flag || story.in_mission;
        let ev = g.dedup.step_with_grace(&mut Live, want_dedup, urgent_release, me, local_pos, owned, now);
        match ev {
            DedupEvent::Parked { .. } => g.session_health.record_secondary_park(),
            DedupEvent::Reclaimed { .. } => g.session_health.record_secondary_reclaim(),
            DedupEvent::Restored { .. } => g.session_health.record_secondary_restore(),
            DedupEvent::Nothing | DedupEvent::Vanished { .. } => {}
        }
        log_dedup(ev);
    }

    // 10. Friendly map/minimap blips & shared waypoints.
    crash::push(now as u32, phase::BLIPS, active_slots.len() as u64, 0);
    let blips_on = world_settled && server_connected && feature_flags & feature::BLIPS != 0;
    let waypoints_on = world_settled && server_connected && feature_flags & feature::WAYPOINTS != 0;
    unsafe { show_on_map(&mut g.map, &active_slots, blips_on, waypoints_on, now) };

    // 10b. Export discovered playable ped catalog once for the launcher list, load opt-in co-op wardrobe, and tick `F1` menu + HUD.
    if !g.wardrobe_init
        && let Some(ipc) = IPC.get()
    {
        g.wardrobe_init = true;
        let env_profile = std::env::var("LARP_COOP_WARDROBE_PROFILE").ok();
        g.wardrobe_profile = crate::wardrobe::stable_profile_id(env_profile.as_deref(), Some(ipc.path()));
        let wpath = coop_ipc::wardrobe_path(ipc.path());
        match crate::wardrobe::WardrobeStore::load_file(&wpath) {
            Ok((store, rejected)) => {
                log!(
                    "wardrobe: loaded {} saved looks (profile={}, auto_restore={}, rejected_lines={rejected})",
                    store.len(),
                    g.wardrobe_profile,
                    store.auto_restore
                );
                g.wardrobe_store = store;
            }
            Err(err) => {
                log!("wardrobe: starting clean (could not load sidecar file: {err})");
            }
        }
        g.wardrobe_writer = Some(crate::wardrobe::WardrobeWriter::spawn(wpath));
    }
    if let Some(writer) = &g.wardrobe_writer
        && let Some(err) = writer.take_last_error()
    {
        log!("wardrobe: off-thread atomic write failed: {err}");
        g.coop_menu.set_toast("WARDROBE SAVE ERR", now);
    }
    let wardrobe_role = crate::wardrobe::effective_wardrobe_role_in_session(server_connected, assigned_role, local_model);
    let wardrobe_key = crate::wardrobe::WardrobeKey::new(&g.wardrobe_profile, wardrobe_role, local_model);
    g.coop_menu
        .sync_wardrobe(g.wardrobe_store.has_saved(&wardrobe_key), g.wardrobe_store.auto_restore);
    g.coop_menu.sync_identity_mode(is_extra_role, g.exp_npc_opt_in);

    if world_settled && !g.ped_catalog_exported && !signals.loading {
        g.ped_catalog_exported = true;
        if let Some(ipc) = IPC.get() {
            let roster_path = coop_ipc::ped_roster_path(ipc.path());
            unsafe { rt::refresh_user_roster(&roster_path) };
            let cat_path = coop_ipc::ped_catalog_path(ipc.path());
            if let Some(n) = unsafe { rt::export_ped_catalog(&cat_path) } {
                log!("sandbox: exported {n} verified playable ped models to {}", cat_path.display());
            }
        }
    }
    let (synced_ff, synced_nameplates) = IPC.get().map_or((true, true), |ipc| (ipc.friendly_fire(), ipc.nameplates_enabled()));
    let local_veh_net = if published.vehicle_net_id != 0 {
        published.vehicle_net_id
    } else {
        g.vehicles.local.map_or(0, |r| r.net_id)
    };
    let story_snap = g.last_story_snap;
    if story_probe_on() {
        let probe_in = mission::StoryProbeInput {
            mission_flag: signals.mission_flag,
            debounced_in_mission: story.in_mission,
            debounced_in_cutscene: story.in_cutscene,
            raw_cutscene: signals.cutscene_now(),
            gameplay_cam_raw,
            cinematic_cam: signals.cinematic_cam,
            faded_out: signals.faded_out,
            fading_out: signals.fading_out,
            loading: signals.loading,
            player_switching,
            pause_or_frontend,
            in_vehicle: signals.in_vehicle,
            local_dead: me_dead,
            local_pos,
            waypoint_active: g.local_waypoint.active != 0,
            waypoint_pos: g.local_waypoint.pos,
            world: pop_tel.story_probe,
            contract_valid: story_snap.is_some_and(|s| s.is_valid()),
            contract_phase: story_snap.map_or(coop_ipc::StoryPhase::Idle, |s| s.story_phase()),
            contract_mission_seq: story_snap.map_or(0, |s| s.mission_seq),
            contract_attempt_seq: story_snap.map_or(0, |s| s.attempt_seq),
            contract_outcome: story_snap.map_or(coop_ipc::StoryOutcome::None, |s| s.story_outcome()),
            contract_objective_active: story_snap.is_some_and(|s| s.objective_active != 0),
        };
        if let Some(line) = g.story_probe.step(true, &probe_in, now) {
            log!("{line}");
        }
    }
    let dual_mission_peer = if server_connected && world_settled {
        mission::detect_dual_mission_conflict(local_id, story.in_mission, &active_slots)
    } else {
        None
    };
    if dual_mission_peer != g.last_dual_mission_peer {
        if let Some(peer_id) = dual_mission_peer {
            log!(
                "story: dual local mission active (local + player #{peer_id}) — keeping all local cutscene/mission/wardrobe guards active"
            );
        } else if g.last_dual_mission_peer.is_some() {
            log!("story: dual local mission conflict cleared");
        }
        g.last_dual_mission_peer = dual_mission_peer;
    }
    let story_guidance = g.story_guide.step_with_contract(
        server_connected,
        world_settled,
        local_id,
        assigned_role,
        story,
        local_pos,
        local_veh_net,
        &active_slots,
        story_snap.as_ref(),
        now,
    );
    let story_objective = story_snap
        .as_ref()
        .and_then(|s| mission::guest_story_objective(server_connected, world_settled, local_id, s));
    let regroup_hint = mission::regroup_menu_hint(
        server_connected,
        local_id,
        assigned_role,
        story.in_mission,
        local_pos,
        local_veh_net,
        &active_slots,
    );
    g.coop_menu.sync_regroup(regroup_hint);
    let menu_waypoint_active = if g.coop_menu.is_open()
        && world_settled
        && !signals.loading
        && !in_cutscene
        && !player_switching
        && !mute_active
        && story_snap.as_ref().is_some_and(|s| s.is_host(local_id) && s.story_phase().is_live_mission())
    {
        unsafe { rt::waypoint() }.is_some()
    } else {
        g.local_waypoint.active != 0
    };
    g.coop_menu.sync_story(mission::StoryMenuState::from_snapshot(
        server_connected,
        local_id,
        story_snap.as_ref(),
        menu_waypoint_active,
    ));
    if world_settled && !signals.loading && !in_cutscene && !player_switching && !mute_active {
        let keys = poll_menu_keys();
        match g.coop_menu.step(keys, synced_ff, synced_nameplates, now) {
            crate::menu::MenuAction::None => {}
            crate::menu::MenuAction::TeleportTeammate => sandbox_cmds.push((ipc_sandbox::CMD_TELEPORT_TEAMMATE, 0)),
            crate::menu::MenuAction::TeleportWaypoint => sandbox_cmds.push((ipc_sandbox::CMD_TELEPORT_WAYPOINT, 0)),
            crate::menu::MenuAction::HealClearWanted => {
                if let Some(ipc) = IPC.get() {
                    ipc.submit_sandbox_cmd(ipc_sandbox::CMD_HEAL_CLEAR_WANTED, 0);
                } else {
                    sandbox_cmds.push((ipc_sandbox::CMD_HEAL_CLEAR_WANTED, 0));
                }
            }
            crate::menu::MenuAction::SpawnVehicle(model) => sandbox_cmds.push((ipc_sandbox::CMD_SPAWN_VEHICLE, model)),
            crate::menu::MenuAction::EnableExperimentalNpc
            | crate::menu::MenuAction::PrevCharacter
            | crate::menu::MenuAction::NextCharacter
            | crate::menu::MenuAction::RandomCharacter
            | crate::menu::MenuAction::AdoptNearbyNpc => {
                g.exp_npc_opt_in = false;
                log!("menu: local non-protagonist NPC swap disabled (safe mode; use F1->LOOK for compatible wardrobe)");
                g.coop_menu.set_toast("NPC SWAP DISABLED (SAFE)", now);
            }
            crate::menu::MenuAction::RestoreCharacter => sandbox_cmds.push((ipc_sandbox::CMD_RESTORE_CHARACTER, 0)),
            crate::menu::MenuAction::SetTime { hour, minute } => {
                if let Some(ipc) = IPC.get() {
                    ipc.submit_world_cmd(Some(hour), Some(minute), None, None, None);
                }
            }
            crate::menu::MenuAction::SetFreezeClock(frozen) => {
                if let Some(ipc) = IPC.get() {
                    ipc.submit_world_cmd(None, None, Some(frozen), None, None);
                }
            }
            crate::menu::MenuAction::SetWeather(hash) => {
                if let Some(ipc) = IPC.get() {
                    ipc.submit_world_cmd(None, None, None, Some(hash), None);
                }
            }
            crate::menu::MenuAction::SetFriendlyFire(ff) => {
                if let Some(ipc) = IPC.get() {
                    ipc.set_friendly_fire(ff);
                    ipc.submit_world_cmd(None, None, None, None, Some(ff));
                }
            }
            crate::menu::MenuAction::SetNameplates(on) => {
                if let Some(ipc) = IPC.get() {
                    ipc.set_nameplates_enabled(on);
                }
            }
            crate::menu::MenuAction::Resync => sandbox_cmds.push((ipc_sandbox::CMD_RESYNC, 0)),
            crate::menu::MenuAction::WardrobeSave => {
                sandbox_cmds.push((ipc_sandbox::CMD_WARDROBE, ipc_sandbox::WARDROBE_SAVE));
            }
            crate::menu::MenuAction::WardrobeRestore => {
                sandbox_cmds.push((ipc_sandbox::CMD_WARDROBE, ipc_sandbox::WARDROBE_RESTORE));
            }
            crate::menu::MenuAction::WardrobeToggleAuto => {
                let arg = if g.wardrobe_store.auto_restore {
                    ipc_sandbox::WARDROBE_AUTO_OFF
                } else {
                    ipc_sandbox::WARDROBE_AUTO_ON
                };
                sandbox_cmds.push((ipc_sandbox::CMD_WARDROBE, arg));
            }
            crate::menu::MenuAction::WardrobeClear => {
                sandbox_cmds.push((ipc_sandbox::CMD_WARDROBE, ipc_sandbox::WARDROBE_CLEAR));
            }
            crate::menu::MenuAction::Story(action) => {
                let host_wp = if action == coop_ipc::StoryAction::SetObjective {
                    unsafe { rt::waypoint() }
                } else {
                    None
                };
                if let Some(ipc) = IPC.get() {
                    let outcome = mission::submit_story_host_action(
                        server_connected,
                        local_id,
                        story_snap.as_ref(),
                        action,
                        host_wp,
                        // SAFETY: script thread is the sole producer of `game_to_client`.
                        |ev| unsafe { ipc.game_to_client().push(ev) },
                    );
                    match outcome {
                        mission::StorySubmitOutcome::Queued(cmd) => {
                            log!(
                                "story: host submitted {} (session={}, m={}, a={}, rev={})",
                                cmd.action.name(),
                                cmd.session_id,
                                cmd.mission_seq,
                                cmd.attempt_seq,
                                cmd.expected_revision,
                            );
                        }
                        mission::StorySubmitOutcome::QueueFull(cmd) => {
                            log!(
                                "story: host {} NOT sent (game_to_client queue full; session={}, m={}, a={}, rev={})",
                                cmd.action.name(),
                                cmd.session_id,
                                cmd.mission_seq,
                                cmd.attempt_seq,
                                cmd.expected_revision,
                            );
                        }
                        mission::StorySubmitOutcome::Rejected(reason) => {
                            log!("story: host F1 action {} declined ({reason:?})", action.name());
                        }
                    }
                    g.coop_menu.set_toast(outcome.toast(), now);
                } else {
                    log!("story: host F1 action {} NOT sent (IPC unavailable)", action.name());
                    g.coop_menu.set_toast("NO LINK", now);
                }
            }
        }
    } else if in_cutscene || signals.loading {
        g.coop_menu.close();
    }
    let (cat_cur, cat_total) = rt::ped_catalog_status();
    g.coop_menu.sync_catalog(cat_cur, cat_total);
    let menu_view = g.coop_menu.view(now);
    let nameplates_on = IPC.get().map_or(synced_nameplates, |ipc| ipc.nameplates_enabled());
    crash::push(
        now as u32,
        phase::HUD,
        u64::from(g.party.local_revive),
        remote_activity.as_ref().map_or(0, |a| u64::from(a.state)),
    );
    let hud_on = world_settled && !signals.loading && !(signals.faded_out || signals.fading_out) && (server_connected || menu_view.open);
    // Anchor 3D teammate nameplates directly to each live stand-in ped's real head bone
    // (falling back to entity coords or network pos if unspawned).
    let mut hud_remotes = active_slots.clone();
    for slot in &mut hud_remotes {
        if let Some(av) = g.avatars.iter_mut().find(|a| a.player_id == slot.player_id)
            && let Some(id) = av.id()
        {
            let hud_z_off = if slot.flags & pflag::IN_VEHICLE != 0 {
                1.45
            } else if slot.flags & pflag::CROUCH != 0 {
                0.72
            } else {
                1.12
            };
            if let Some(head) = unsafe { av.head_world_pos(id) } {
                slot.pos = [head[0], head[1], head[2] + 0.36 - hud_z_off];
            } else if let Some(live_pos) = unsafe { coords(id) }
                && live_pos.iter().all(|c| c.is_finite())
            {
                slot.pos = live_pos;
            }
        }
    }
    let hud_ctx = super::hud::HudCtx {
        enabled: hud_on,
        in_cutscene,
        local_pos,
        party: &g.party,
        remotes: &hud_remotes,
        activity: remote_activity.as_ref(),
        nameplates_enabled: server_connected && nameplates_on,
        menu: Some(&menu_view),
        story_guidance,
        story_objective,
        now,
    };
    unsafe { g.hud.tick(&hud_ctx) };
    sync_hud_ride_state(&g.hud);

    // 11. Server-authoritative clock & weather sync.
    crash::push(now as u32, phase::WORLD_CLOCK, 0, 0);
    let clock_on = world_settled && server_connected && feature_flags & feature::CLOCK_WEATHER != 0;
    let server_clock = client_state.as_ref().filter(|cs| clock_on && cs.world.valid != 0).map(|cs| (cs.world.clock_hour, cs.world.clock_min, cs.world.clock_sec));
    unsafe { g.fight.clock_tick(server_clock, now) };
    if clock_on
        && let Some(cs) = &client_state
        && cs.world.valid != 0
    {
        unsafe { sync_authoritative_world(g, &cs.world) };
    } else {
        unsafe { release_authoritative_world(g) };
    }

    // 11b. Co-op Trainer local sandbox commands (shared vehicle spawn, heal & clear wanted, waypoint TP, voluntary regroup).
    let me_dead_now = me_dead
        || g.fight.is_downed()
        || server_revive != ReviveKind::Alive
        || unsafe { !exists(me) || asks(Native::IsEntityDead, me) || asks(Native::IsPedDeadOrDying, me) };
    let reviving_ally = local_id != 0
        && active_slots
            .iter()
            .any(|s| s.revive == ReviveKind::Reviving as u8 && s.reviver == local_id);
    let local_cutscene_now = in_cutscene || signals.cutscene_now();
    let regroup_safety = mission::RegroupSafety {
        world_settled,
        server_connected,
        local_id,
        assigned_role,
        local_in_mission: story.in_mission,
        local_cutscene: local_cutscene_now,
        loading: signals.loading,
        faded: signals.faded_out || signals.fading_out,
        local_dead_or_down: me_dead_now,
        revival_active: party_out.revive_transition || party_out.wipe_rejoin_active || reviving_ally,
        ped_changed: me_changed || party_out.ped_replaced,
        muted: mute_active,
        local_in_vehicle: in_veh || g.vehicles.local.is_some(),
    };
    let mut started_wp_this_tick = false;
    let mut armed_deferred_this_tick = false;
    if world_settled && !signals.loading && !in_cutscene && !player_switching {
        for (cmd, arg) in sandbox_cmds {
            match cmd {
                ipc_sandbox::CMD_SPAWN_VEHICLE => {
                    if !g.veh_pool_ok {
                        log!("sandbox: vehicle spawn skipped (vehicle pool near capacity)");
                    } else if let (Some(pos), Some(h)) = (local_pos, unsafe { heading(me) }) {
                        let resolved_model = if arg == ipc_sandbox::MODEL_ANY_HELI {
                            match unsafe { rt::next_discovered_heli_model() } {
                                Some((model, num, total)) => {
                                    log!("sandbox: selected verified helicopter #{num}/{total} ({model:#x})");
                                    g.coop_menu.set_toast(&format!("SPAWN HELI #{num}/{total}"), now);
                                    Some(model)
                                }
                                None => {
                                    log!("sandbox: no verified helicopter models found in title registry");
                                    g.coop_menu.set_toast("NO HELI MODEL FOUND", now);
                                    None
                                }
                            }
                        } else {
                            Some(arg)
                        };
                        if let Some(model) = resolved_model {
                            let dist = if arg == ipc_sandbox::MODEL_ANY_HELI
                                || unsafe { rt::vehicle_kind_of_model(model) } == Some(coop_proto::VehicleKind::Air)
                            {
                                sandbox::SPAWN_AHEAD_AIR_M
                            } else {
                                sandbox::SPAWN_AHEAD_M
                            };
                            let at = sandbox::ahead_spawn_point(pos, h, dist);
                            if let Some(err) = g.sandbox_spawn.start(&mut LiveSandboxSpawn, model, at, h, now) {
                                log!("sandbox: vehicle spawn {model:#x} failed ({err})");
                            } else {
                                log!("sandbox: loading vehicle model {model:#x} ahead at {at:.1?}...");
                            }
                        }
                    }
                }
                ipc_sandbox::CMD_HEAL_CLEAR_WANTED => unsafe {
                    g.fight.heal_and_clear_wanted(me);
                    let repair_vid = g
                        .vehicles
                        .local
                        .filter(|r| exists(r.id))
                        .map(|r| r.id)
                        .or_else(|| {
                            let lp = local_pos?;
                            g.vehicles
                                .owned_entities()
                                .into_iter()
                                .find(|&(_, id, _)| exists(id) && coords(id).is_some_and(|p| walk::far(lp, p) <= 15.0))
                                .map(|(_, id, _)| id)
                        });
                    if let Some(vid) = repair_vid {
                        call(Native::SetVehicleFixed, Args::new().entity(vid));
                        // Build 1.0.2.1 engine/body/petrol health are normalized 0.0..=1.0 (`DAT_145fc6ed8 = 1.0`).
                        call(Native::SetVehicleEngineHealth, Args::new().entity(vid).float(1.0));
                        call(Native::SetVehicleBodyHealth, Args::new().entity(vid).float(1.0));
                        call(Native::SetVehiclePetrolTankHealth, Args::new().entity(vid).float(1.0));
                        call(Native::SetVehicleDirtLevel, Args::new().entity(vid).float(0.0));
                    }
                },
                ipc_sandbox::CMD_TELEPORT_WAYPOINT => {
                    if !regroup_safety.allows_waypoint_tp() {
                        let toast = if me_dead_now { "UNAVAILABLE DOWN" } else { "BUSY - TRY LATER" };
                        log!("sandbox: waypoint teleport skipped (local state busy/unsafe)");
                        g.coop_menu.set_toast(toast, now);
                        continue;
                    }
                    if let Some(wp) = unsafe { rt::waypoint() } {
                        // Starting a manual map-waypoint warp supersedes any pending regroup vehicle seat.
                        g.deferred_seat.clear();
                        let (ent, is_veh) = match g.vehicles.local {
                            Some(ride) if ride.seat == coop_proto::DRIVER_SEAT && unsafe { exists(ride.id) } => (ride.id, true),
                            _ => (me, false),
                        };
                        match g.waypoint_tp.start(&mut LiveWaypointTp, ent, is_veh, wp, now) {
                            TeleportOutcome::Landed { at } => {
                                log!("sandbox: teleported to waypoint at {at:.1?}");
                            }
                            TeleportOutcome::Streaming => {
                                started_wp_this_tick = true;
                                log!("sandbox: streaming ground collision at waypoint {wp:.1?}...");
                            }
                            TeleportOutcome::TimedOut { at } => {
                                log!("sandbox: waypoint teleport released at {at:.1?}");
                            }
                            TeleportOutcome::Idle | TeleportOutcome::Cancelled => {}
                        }
                    } else {
                        log!("sandbox: no active map waypoint set");
                        g.coop_menu.set_toast("NO WAYPOINT SET", now);
                    }
                }
                ipc_sandbox::CMD_TELEPORT_TEAMMATE => unsafe {
                    let local_regroup = mission::LocalRegroupState {
                        local_id,
                        assigned_role,
                        world_settled,
                        server_connected,
                        loading: signals.loading,
                        faded: signals.faded_out || signals.fading_out,
                        player_switching,
                        in_cutscene: local_cutscene_now,
                        in_mission: story.in_mission,
                        dead_or_down: me_dead_now,
                        reviving: regroup_safety.revival_active || regroup_safety.ped_changed,
                        muted: mute_active,
                        pos: local_pos,
                        in_vehicle_driver: g
                            .vehicles
                            .local
                            .is_some_and(|ride| ride.seat == coop_proto::DRIVER_SEAT && exists(ride.id)),
                        local_vehicle_net_id: local_veh_net,
                    };
                    let requested = u8::try_from(arg).ok().filter(|&id| id != 0);
                    let plan = match mission::evaluate_voluntary_regroup(&local_regroup, requested, &active_slots, g.last_regroup_ms, now) {
                        Ok(plan) => plan,
                        Err(reason) => {
                            log!("regroup: voluntary F1 regroup declined ({reason:?})");
                            g.coop_menu.set_toast(reason.toast(), now);
                            continue;
                        }
                    };
                    g.last_regroup_ms = now;
                    g.story_guide.on_voluntary_regroup();
                    let mate_name = active_slots
                        .iter()
                        .find(|s| s.player_id == plan.player_id)
                        .map_or_else(String::new, |s| get_str(&s.name));
                    let mut seated_directly = false;
                    let mut vehicle_known_full = false;
                    if plan.host_vehicle_net_id != 0
                        && let Some(vid) = g.vehicles.bound(plan.host_vehicle_net_id).filter(|v| exists(*v) && !asks(Native::IsEntityDead, *v))
                    {
                        let max = call(Native::GetVehicleMaxNumberOfPassengers, Args::new().entity(vid))
                            .map_or(3, |r| r[0] as i32);
                        let free_seat = mission::pick_free_passenger_seat(max, plan.host_vehicle_net_id, &active_slots, |s| {
                            call(Native::GetPedInVehicleSeat, Args::new().entity(vid).int(i32::from(s)))
                                .and_then(entity_of)
                                .is_some()
                        });
                        if let Some(seat) = free_seat {
                            g.waypoint_tp.cancel(&mut LiveWaypointTp);
                            g.deferred_seat.clear();
                            sync_stand_ins_no_jack(&mut g.avatars, true, now);
                            call(Native::ClearPedTasksImmediately, Args::new().entity(me).flag(false).flag(true));
                            call(Native::SetPedIntoVehicle, Args::new().entity(me).entity(vid).int(i32::from(seat)));
                            seated_directly = true;
                            log!(
                                "regroup: voluntarily seated with '{}' (host={}) in vehicle #{} (seat {seat})",
                                mate_name,
                                plan.is_host,
                                plan.host_vehicle_net_id
                            );
                            g.coop_menu.set_toast(if plan.is_host { "SEATED WITH HOST" } else { "SEATED WITH TEAMMATE" }, now);
                        } else {
                            vehicle_known_full = true;
                        }
                    }
                    if !seated_directly {
                        let mut veh_records = Vec::with_capacity(64);
                        rt::each_vehicle(|rec| veh_records.push(rec));
                        let mut nearby_vehs = Vec::new();
                        for rec in veh_records {
                            if let Some(vid) = rt::script_id(rec)
                                && exists(vid)
                                && let Some(vp) = coords(vid)
                                && walk::far(vp, plan.host_pos) <= 20.0
                            {
                                nearby_vehs.push(vp);
                            }
                        }
                        let dest = mission::pick_clear_regroup_spot_for_slot(
                            plan.host_pos,
                            plan.host_heading,
                            plan.bring_local_vehicle,
                            &nearby_vehs,
                            plan.regroup_slot,
                        );
                        let (ent, is_veh) = if plan.bring_local_vehicle {
                            match g.vehicles.local {
                                Some(ride) if ride.seat == coop_proto::DRIVER_SEAT && exists(ride.id) => (ride.id, true),
                                _ => (me, false),
                            }
                        } else {
                            (me, false)
                        };
                        if in_veh && !is_veh {
                            call(Native::ClearPedTasksImmediately, Args::new().entity(me).flag(false).flag(true));
                        }
                        let outcome = g.waypoint_tp.start_near_z_with_mission(
                            &mut LiveWaypointTp,
                            ent,
                            is_veh,
                            dest,
                            story.in_mission,
                            now,
                        );
                        if plan.host_vehicle_net_id != 0
                            && !vehicle_known_full
                            && !matches!(outcome, TeleportOutcome::Idle | TeleportOutcome::Cancelled)
                        {
                            g.deferred_seat.arm(plan.player_id, plan.is_host, plan.host_vehicle_net_id, story.in_mission, now);
                            armed_deferred_this_tick = true;
                        } else {
                            g.deferred_seat.clear();
                        }
                        match outcome {
                            TeleportOutcome::Landed { at } => {
                                log!(
                                    "regroup: landed beside '{}' (host={}, vehicle_full={vehicle_known_full}) at {at:.1?}",
                                    mate_name,
                                    plan.is_host
                                );
                                let toast = if vehicle_known_full {
                                    "FULL - BESIDE HOST"
                                } else if plan.is_host {
                                    "REGROUPED WITH HOST"
                                } else {
                                    "WARPED TO TEAMMATE"
                                };
                                g.coop_menu.set_toast(toast, now);
                            }
                            TeleportOutcome::Streaming => {
                                started_wp_this_tick = true;
                                log!("regroup: streaming ground beside '{}' (host={}) at {dest:.1?}...", mate_name, plan.is_host);
                                g.coop_menu.set_toast(if plan.is_host { "REGROUPING WITH HOST..." } else { "WARPING TO TEAMMATE..." }, now);
                            }
                            TeleportOutcome::TimedOut { at } => {
                                log!("regroup: released beside '{}' (host={}) at {at:.1?}", mate_name, plan.is_host);
                            }
                            TeleportOutcome::Idle | TeleportOutcome::Cancelled => {}
                        }
                    }
                },
                ipc_sandbox::CMD_RESYNC => unsafe {
                    g.sandbox_spawn.cancel(&mut LiveSandboxSpawn);
                    g.waypoint_tp.cancel(&mut LiveWaypointTp);
                    g.deferred_seat.clear();
                    g.passenger_board.reset();
                    for mut av in g.avatars.drain(..) {
                        av.remove();
                    }
                    g.vehicles.release_proxies_for_resync(local_pos, story.in_mission, &mut g.veh_damages);
                    if let Some(ped) = g.boat_deck_guard.release()
                        && exists(ped)
                    {
                        call(Native::SetEntityProofs, Args::new().entity(ped).int(0).flag(false));
                        call(Native::SetPedCanRagdoll, Args::new().entity(ped).flag(true));
                    }
                    log!("sandbox: co-op resync complete (stand-ins and proxy vehicles refreshed cleanly)");
                    g.coop_menu.set_toast("CO-OP RESYNCED", now);
                },
                ipc_sandbox::CMD_SET_CHARACTER => {
                    if story.in_mission {
                        log!("sandbox: character switch skipped during active story mission");
                        g.coop_menu.set_toast("DISABLED IN MISSION", now);
                    } else if !rt::can_people() || !rt::has_change_player_ped() {
                        log!("sandbox: character switch unavailable (missing engine switch support)");
                        g.coop_menu.set_toast("SWITCH UNAVAILABLE", now);
                    } else if arg == ipc_sandbox::MODEL_ANY_CHARACTER
                        || arg == ipc_sandbox::MODEL_PREV_CHARACTER
                        || arg == ipc_sandbox::MODEL_RANDOM_CHARACTER
                        || arg == ipc_sandbox::MODEL_CAPTURE_NEAREST
                    {
                        log!(
                            "sandbox: blocked unsafe local NPC swap command ({arg:#018x}) to prevent +0x56fac50 crash & preserve native phone/melee"
                        );
                        g.coop_menu.set_toast("NPC SWAP DISABLED (SAFE)", now);
                    } else if protagonist::is_playable_model(arg)
                        && unsafe { asks_model(Native::IsModelValid, arg) }
                    {
                        match protagonist::check_character_swap_policy(is_extra_role, false, arg) {
                            Ok(_) => {
                                if AUTO_ROLE_SWITCH_OFF.load(Ordering::Relaxed) != 0 {
                                    log!("sandbox: character switch {arg:#018x} skipped because auto role switch is OFF");
                                    g.coop_menu.set_toast("AUTO ROLE SWITCH IS OFF", now);
                                } else if g.role_switch.set_custom_model(Some(arg)) {
                                    log!("sandbox: switching to story protagonist {arg:#018x}");
                                    g.coop_menu.set_toast("SWITCHING PROTAGONIST", now);
                                }
                            }
                            Err(denial) => {
                                log!(
                                    "sandbox: blocked unsafe local character swap {arg:#018x} ({denial:?}) to prevent +0x56fac50 crash & preserve native phone/melee"
                                );
                                g.coop_menu.set_toast(denial.toast(), now);
                            }
                        }
                    } else {
                        log!("sandbox: character model {arg:#018x} is not valid in this build");
                        g.coop_menu.set_toast("INVALID CHARACTER MODEL", now);
                    }
                }
                ipc_sandbox::CMD_RESTORE_CHARACTER => {
                    g.role_switch.clear_custom_model();
                    g.exp_npc_opt_in = false;
                    log!("sandbox: restoring original story protagonist");
                    g.coop_menu.set_toast("PROTAGONIST RESTORED", now);
                }
                ipc_sandbox::CMD_DAMAGE_VEHICLE => unsafe {
                    let target_veh = g
                        .vehicles
                        .local
                        .filter(|r| exists(r.id))
                        .map(|r| (r.net_id, r.id))
                        .or_else(|| {
                            g.vehicles
                                .owned_entities()
                                .into_iter()
                                .find(|&(_, id, _)| exists(id))
                                .map(|(nid, id, _)| (nid, id))
                        });
                    if let Some((nid, vid)) = target_veh {
                        if arg & 0x01 != 0 {
                            call(Native::SetVehicleTyreBurst, Args::new().entity(vid).int(0).flag(true).float(1000.0));
                            call(Native::SetVehicleTyreBurst, Args::new().entity(vid).int(1).flag(true).float(1000.0));
                        }
                        if arg & 0x02 != 0 {
                            call(Native::SmashVehicleWindow, Args::new().entity(vid).int(0));
                            call(Native::SmashVehicleWindow, Args::new().entity(vid).int(6));
                        }
                        if arg & 0x04 != 0 {
                            call(Native::SetVehicleDoorBroken, Args::new().entity(vid).int(0).flag(false));
                        }
                        if arg & 0x08 != 0 {
                            // Build 1.0.2.1 engine/body/petrol health are normalized 0.0..=1.0 (`DAT_145fc6ed8 = 1.0`).
                            call(Native::SetVehicleBodyHealth, Args::new().entity(vid).float(0.35));
                            call(Native::SetVehicleEngineHealth, Args::new().entity(vid).float(0.32));
                            call(Native::SetVehiclePetrolTankHealth, Args::new().entity(vid).float(0.40));
                            call(
                                Native::SetEntityHealth,
                                Args::new().entity(vid).int(400).entity([0, 0]).flag(false).int(0),
                            );
                            call(Native::SetVehicleDirtLevel, Args::new().entity(vid).float(12.0));
                        }
                        log!("sandbox: applied test vehicle damage mask {arg:#x} on shared vehicle #{nid}");
                    }
                },
                ipc_sandbox::CMD_SET_WANTED => unsafe {
                    let lv = (arg as i32).clamp(0, i32::from(coop_proto::MAX_WANTED));
                    call(Native::ClearPlayerWantedLevel, Args::new().entity(me));
                    if lv > 0 {
                        call(Native::RaisePlayerWantedLevel, Args::new().entity(me).int(lv));
                    }
                    log!("sandbox: set local wanted level -> {lv}");
                },
                ipc_sandbox::CMD_TOGGLE_MENU => {
                    match arg {
                        1 => g.coop_menu.set_open(true),
                        2 => g.coop_menu.set_open(false),
                        _ => g.coop_menu.toggle(),
                    }
                    log!("sandbox: F1 menu open={}", g.coop_menu.is_open());
                }
                ipc_sandbox::CMD_QA_TAP_KEY if super::qa_autoboot_enabled() => {
                    let vk = (arg & 0xff) as u8;
                    let raw_ms = arg >> 8;
                    let hold_ms = if raw_ms == 0 { 120 } else { raw_ms.clamp(50, 8_000) };
                    log!("sandbox: qa key vk={vk:#x} hold_ms={hold_ms}");
                    let _ = std::thread::Builder::new()
                        .name("coop-qa-key".into())
                        .spawn(move || super::qa_hold_vk(vk, hold_ms));
                }
                ipc_sandbox::CMD_WARDROBE => {
                    let ped_rec = unsafe { rt::ped_of(me) };
                    let ped_deleting = ped_rec.is_none_or(|r| unsafe { rt::is_entity_being_destroyed(r) });
                    let has_layers = ped_rec.is_some_and(|r| unsafe { rt::has_metaped_layers(r) });
                    let wctx = crate::wardrobe::WardrobeContext {
                        world_settled,
                        has_ped: ped_rec.is_some(),
                        ped_deleting,
                        has_metaped_layers: has_layers,
                        model: local_model,
                        in_mission: story.in_mission || mission_flag,
                        in_cutscene: story.in_cutscene,
                        loading: signals.loading,
                        faded: signals.faded_out || signals.fading_out,
                        player_switching,
                        role_switch_loading: g.role_switch.is_loading(),
                        gameplay_cam_raw,
                        pause_or_frontend,
                        in_item_interaction: phone_active,
                        in_vehicle: in_veh,
                        dead_or_downed: me_dead || g.fight.is_downed(),
                        ragdoll: unsafe { asks(Native::IsPedRagdoll, me) },
                    };
                    match arg {
                        ipc_sandbox::WARDROBE_SAVE => {
                            let items_opt = ped_rec.and_then(|r| unsafe { rt::metaped_items(r) });
                            let raw_items: Vec<(u32, u32)> = items_opt.map(|m| m.items).unwrap_or_default();
                            match g.wardrobe_store.save_explicit(wctx, wardrobe_key.clone(), &raw_items) {
                                Ok(entry) => {
                                    let count = entry.items.len();
                                    let hash = entry.hash;
                                    let queued = g
                                        .wardrobe_writer
                                        .as_ref()
                                        .is_some_and(|w| w.try_enqueue(g.wardrobe_store.serialize()));
                                    log!(
                                        "wardrobe: saved {count} items (hash {hash:#x}) for profile={} role={} model={:#018x} (disk_queued={queued})",
                                        wardrobe_key.profile,
                                        protagonist::role_name(wardrobe_key.role),
                                        wardrobe_key.model
                                    );
                                    g.coop_menu.set_toast(if queued { "LOOK SAVED" } else { "SAVED (MEM ONLY)" }, now);
                                }
                                Err(err) => {
                                    log!("wardrobe: save declined ({err:?})");
                                    g.coop_menu.set_toast(err.toast(), now);
                                }
                            }
                        }
                        ipc_sandbox::WARDROBE_RESTORE => {
                            if !rt::can_outfit_items() {
                                log!("wardrobe: restore unavailable (outfit item sites missing)");
                                g.coop_menu.set_toast("RESTORE UNAVAIL", now);
                            } else {
                                match g.wardrobe_store.lookup_for_restore(wctx, &wardrobe_key).cloned() {
                                    Ok(entry) => {
                                        match g.wardrobe_job.begin(me, wctx, &entry) {
                                            Ok(()) => {
                                                log!(
                                                    "wardrobe: explicit restore started ({} items, hash {:#x}, model {:#018x})",
                                                    entry.items.len(),
                                                    entry.hash,
                                                    entry.key.model
                                                );
                                                g.coop_menu.set_toast("RESTORING LOOK...", now);
                                            }
                                            Err(err) => {
                                                log!("wardrobe: restore declined ({err:?})");
                                                g.coop_menu.set_toast(err.toast(), now);
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        log!("wardrobe: restore declined ({err:?})");
                                        g.coop_menu.set_toast(err.toast(), now);
                                    }
                                }
                            }
                        }
                        ipc_sandbox::WARDROBE_CLEAR => {
                            g.wardrobe_job.cancel();
                            g.wardrobe_job.reset_auto_latch();
                            if g.wardrobe_store.clear_entry(&wardrobe_key) {
                                let queued = g
                                    .wardrobe_writer
                                    .as_ref()
                                    .is_some_and(|w| w.try_enqueue(g.wardrobe_store.serialize()));
                                log!(
                                    "wardrobe: cleared saved look for profile={} role={} model={:#018x} (disk_queued={queued})",
                                    wardrobe_key.profile,
                                    protagonist::role_name(wardrobe_key.role),
                                    wardrobe_key.model
                                );
                                g.coop_menu.set_toast("SAVED LOOK CLEARED", now);
                            } else {
                                g.coop_menu.set_toast("NO SAVED LOOK", now);
                            }
                        }
                        ipc_sandbox::WARDROBE_AUTO_ON | ipc_sandbox::WARDROBE_AUTO_OFF => {
                            let want = arg == ipc_sandbox::WARDROBE_AUTO_ON;
                            g.wardrobe_store.auto_restore = want;
                            if !want {
                                g.wardrobe_job.reset_auto_latch();
                            }
                            let queued = g
                                .wardrobe_writer
                                .as_ref()
                                .is_some_and(|w| w.try_enqueue(g.wardrobe_store.serialize()));
                            log!("wardrobe: opt-in auto_restore={want} (disk_queued={queued})");
                            g.coop_menu.set_toast(if want { "AUTO LOOK ON" } else { "AUTO LOOK OFF" }, now);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        // 11c. Advance opt-in local co-op wardrobe restore job (reuses bounded 23/24 layer OutfitSync;
        // aborts immediately on mission, cutscene, shop/wardrobe preview, phone, vehicle, or model change).
        if rt::can_outfit_items() && (g.wardrobe_job.is_active() || (g.wardrobe_init && g.wardrobe_store.auto_restore)) {
            let ped_rec = unsafe { rt::ped_of(me) };
            let ped_deleting = ped_rec.is_none_or(|r| unsafe { rt::is_entity_being_destroyed(r) });
            let has_layers = ped_rec.is_some_and(|r| unsafe { rt::has_metaped_layers(r) });
            let wctx = crate::wardrobe::WardrobeContext {
                world_settled,
                has_ped: ped_rec.is_some(),
                ped_deleting,
                has_metaped_layers: has_layers,
                model: local_model,
                in_mission: story.in_mission || mission_flag,
                in_cutscene: story.in_cutscene,
                loading: signals.loading,
                faded: signals.faded_out || signals.fading_out,
                player_switching,
                role_switch_loading: g.role_switch.is_loading(),
                gameplay_cam_raw,
                pause_or_frontend,
                in_item_interaction: phone_active,
                in_vehicle: in_veh,
                dead_or_downed: me_dead || g.fight.is_downed(),
                ragdoll: unsafe { asks(Native::IsPedRagdoll, me) },
            };
            if !g.wardrobe_job.is_active()
                && g.wardrobe_job.maybe_begin_auto(me, wctx, &g.wardrobe_store, &wardrobe_key)
            {
                log!(
                    "wardrobe: opt-in auto-restore started ({} items, model {:#018x})",
                    g.wardrobe_job.items().len(),
                    local_model
                );
            }
            match g.wardrobe_job.step(me, wctx, now) {
                crate::wardrobe::LocalRestoreStep::Idle => {}
                crate::wardrobe::LocalRestoreStep::Aborted(reason) => {
                    log!("wardrobe: local restore aborted ({reason:?})");
                }
                crate::wardrobe::LocalRestoreStep::NeedPlan { model, hash } => {
                    if let Some(rec) = ped_rec
                        && let Some(here) = unsafe { rt::metaped_items(rec) }
                    {
                        let target_items: Vec<(u32, u32)> = g.wardrobe_job.items().to_vec();
                        let kinds = unsafe { rt::probe_outfit_item_kinds(model, &target_items) };
                        let was_explicit = g.wardrobe_job.is_explicit();
                        let p = g.wardrobe_job.plan(&here.items, here.layers, now, |item| {
                            target_items
                                .iter()
                                .position(|&r| r == item)
                                .and_then(|i| kinds.get(i).copied())
                                .unwrap_or(crate::outfit::ItemKind::Unapplicable)
                        });
                        log!(
                            "wardrobe: restore plan (hash {hash:#x}, pass {}): {} saved, {} present, {} to layer, {} over budget, {} unapplicable (layers {}/{})",
                            p.pass,
                            p.wanted,
                            p.already,
                            p.to_apply,
                            p.over_budget,
                            p.skipped_unapplicable,
                            p.layers,
                            outfit::MAX_PED_LAYERS
                        );
                        if p.to_apply == 0 && was_explicit {
                            let toast = if p.over_budget > 0 {
                                "LOOK CAPPED 23/24"
                            } else if p.skipped_unapplicable > 0 && p.already < p.wanted {
                                "LOOK PARTIAL"
                            } else {
                                "LOOK ALREADY SET"
                            };
                            g.coop_menu.set_toast(toast, now);
                        }
                    } else {
                        g.wardrobe_job.cancel();
                    }
                }
                crate::wardrobe::LocalRestoreStep::Apply(batch) => {
                    if let Some(rec) = ped_rec {
                        let (handed, _skipped, capped) = unsafe { rt::apply_appearance_items(rec, g.wardrobe_job.model(), &batch) };
                        if capped {
                            g.wardrobe_job.stop_at_cap(now);
                            log!("wardrobe: local restore stopped at {}-layer cap ({handed} applied)", outfit::MAX_PED_LAYERS);
                        }
                    } else {
                        g.wardrobe_job.cancel();
                    }
                }
                crate::wardrobe::LocalRestoreStep::Verify => {
                    if let Some(rec) = ped_rec
                        && let Some(here) = unsafe { rt::metaped_items(rec) }
                    {
                        let (v, outcome) = g.wardrobe_job.verified(&here.items, here.layers, now);
                        match outcome {
                            crate::outfit::VerifyOutcome::Verified => {
                                log!("wardrobe: local look verified {}/{} items ({} layers)", v.present, v.wanted, here.layers);
                                g.coop_menu.set_toast("LOOK RESTORED", now);
                            }
                            crate::outfit::VerifyOutcome::RetryScheduled { next_pass, present, wanted, missing, wrong_colour, layers, .. } => {
                                log!(
                                    "wardrobe: local look partial {present}/{wanted} ({missing} missing, {wrong_colour} wrong colour, {layers}/{} layers); bounded retry {next_pass}/{}",
                                    outfit::MAX_PED_LAYERS,
                                    outfit::MAX_PASSES
                                );
                            }
                            crate::outfit::VerifyOutcome::CappedRecheckScheduled { present, wanted, missing, wrong_colour, layers, .. } => {
                                log!(
                                    "wardrobe: local look capped at {layers}/{} ({present}/{wanted}, {missing} missing, {wrong_colour} wrong colour); 1 read-only recheck",
                                    outfit::MAX_PED_LAYERS
                                );
                            }
                            crate::outfit::VerifyOutcome::CappedIncomplete {
                                present,
                                wanted,
                                missing,
                                wrong_colour,
                                skipped_unapplicable,
                                layers,
                            } => {
                                log!(
                                    "wardrobe: local look incomplete (layer-capped {layers}/{}): {present}/{wanted} ({missing} missing, {wrong_colour} wrong colour, {skipped_unapplicable} unapplicable)",
                                    outfit::MAX_PED_LAYERS
                                );
                                g.coop_menu.set_toast("LOOK PARTIAL (CAP)", now);
                            }
                            crate::outfit::VerifyOutcome::IncompleteExhausted {
                                present,
                                wanted,
                                missing,
                                wrong_colour,
                                skipped_unapplicable,
                                layers,
                            } => {
                                log!(
                                    "wardrobe: local look incomplete (bounded retries exhausted): {present}/{wanted} ({missing} missing, {wrong_colour} wrong colour, {skipped_unapplicable} unapplicable, {layers}/{} layers)",
                                    outfit::MAX_PED_LAYERS
                                );
                                g.coop_menu.set_toast("LOOK PARTIAL", now);
                            }
                        }
                    } else {
                        g.wardrobe_job.cancel();
                    }
                }
            }
        }
        match g.sandbox_spawn.tick(&mut LiveSandboxSpawn, now) {
            SpawnOutcome::Spawned { id, model, at, heading } => unsafe {
                g.vehicles.register_spawned(id, model, local_id, at, heading, now);
            },
            SpawnOutcome::Failed { model, reason } => {
                log!("sandbox: vehicle spawn {model:#x} aborted ({reason})");
            }
            SpawnOutcome::Idle | SpawnOutcome::Working => {}
        }
    }
    if !started_wp_this_tick {
        let wp_entity_owned = match g.waypoint_tp.pending_entity() {
            Some((ent, true)) => {
                (unsafe { exists(ent) && !asks(Native::IsEntityDead, ent) })
                    && g.vehicles
                        .local
                        .is_some_and(|ride| ride.id == ent && ride.seat == coop_proto::DRIVER_SEAT)
            }
            Some((ent, false)) => ent == me && unsafe { exists(ent) },
            None => true,
        };
        let wp_allowed = !regroup_safety.must_cancel_waypoint_tp(
            g.waypoint_tp.is_regroup(),
            g.waypoint_tp.started_in_mission(),
        );
        match g.waypoint_tp.tick_guarded(&mut LiveWaypointTp, wp_allowed, wp_entity_owned, now) {
            TeleportOutcome::Landed { at } => {
                log!("sandbox: waypoint teleport landed cleanly at {at:.1?}");
            }
            TeleportOutcome::TimedOut { at } => {
                log!("sandbox: waypoint ground probe timed out; released at {at:.1?}");
            }
            TeleportOutcome::Cancelled => {
                log!("sandbox: waypoint/regroup teleport cancelled safely (unfrozen)");
            }
            TeleportOutcome::Idle | TeleportOutcome::Streaming => {}
        }
    }
    if !armed_deferred_this_tick {
        match g.deferred_seat.step(&regroup_safety, &active_slots, g.waypoint_tp.is_active(), now) {
            mission::DeferredSeatStep::TrySeat { target_player_id, is_host, vehicle_net_id } => {
                if let Some(vid) = g
                    .vehicles
                    .bound(vehicle_net_id)
                    .filter(|v| unsafe { exists(*v) && !asks(Native::IsEntityDead, *v) })
                {
                    unsafe {
                        let max = call(Native::GetVehicleMaxNumberOfPassengers, Args::new().entity(vid))
                            .map_or(3, |r| r[0] as i32);
                        let free_seat = mission::pick_free_passenger_seat(max, vehicle_net_id, &active_slots, |s| {
                            call(Native::GetPedInVehicleSeat, Args::new().entity(vid).int(i32::from(s)))
                                .and_then(entity_of)
                                .is_some()
                        });
                        if let Some(seat) = free_seat {
                            sync_stand_ins_no_jack(&mut g.avatars, true, now);
                            call(Native::ClearPedTasksImmediately, Args::new().entity(me).flag(false).flag(true));
                            call(Native::SetPedIntoVehicle, Args::new().entity(me).entity(vid).int(i32::from(seat)));
                            g.deferred_seat.mark_seated();
                            log!(
                                "regroup: seated into target #{target_player_id} vehicle #{vehicle_net_id} (seat {seat}) after cross-map regroup"
                            );
                            g.coop_menu.set_toast(if is_host { "SEATED WITH HOST" } else { "SEATED WITH TEAMMATE" }, now);
                        }
                    }
                }
            }
            mission::DeferredSeatStep::Aborted(reason) => {
                log!("regroup: deferred vehicle seating aborted ({reason:?})");
            }
            mission::DeferredSeatStep::Idle | mission::DeferredSeatStep::Waiting => {}
        }
    }

    // The shot counter and brief jump edge are observed every tick so 30 Hz sampling never misses them.
    let aim_hint = g.local_aim;
    let shots_before = g.shots;
    g.shots = unsafe { g.fight.local_shots(me, held_weapon(me), aim_hint, local_pos, combat_on, now) };
    if g.shots != shots_before {
        g.last_local_shot_ms = now;
    }
    let me_vz = unsafe { physics_velocity_of(me).map_or(0.0, |v| v[2]) };
    if unsafe { asks(Native::IsPedJumping, me) || (!in_veh && asks(Native::IsEntityInAir, me) && me_vz > 1.8) } {
        g.local_jump_latched = true;
    }

    // 12. Sample & publish local player state at 30 Hz (33 ms).
    if now - g.sample_ms >= SAMPLE_EVERY_MS {
        g.sample_ms = now;
        crash::push(now as u32, phase::READ_LOCAL, 0, 0);
        let wire_story = Story { in_mission: story.in_mission, in_cutscene: hard_cutscene };
        if world_settled && let Some((mut snap, anim_extra)) = unsafe { sample_local(g, me, wire_story, now) } {
            if std::mem::take(&mut g.local_jump_latched) {
                snap.flags |= pflag::JUMPING;
            }
            let (pub_model, clear_outfit) = protagonist::remote_published_model(is_extra_role, local_id, snap.model_key);
            snap.model_key = pub_model;
            if clear_outfit {
                snap.outfit_hash = 0;
            }
            let remote_roles: Vec<(u8, u64)> = active_slots.iter().map(|s| (s.role, s.model_key)).collect();
            let role_warn = protagonist::role_warning_in_session(server_connected, assigned_role, snap.model_key, &remote_roles);

            snap.role = assigned_role;
            snap.stand_ins = live_stand_ins.min(255) as u8;
            snap.secondary_model = g.secondary.map_or(0, |s| s.0);
            snap.secondary_outfit = g.secondary.map_or(0, |s| s.1);
            snap.secondary_ped_present = u8::from(g.secondary.is_some());
            snap.secondary_parked = u8::from(g.dedup.is_parked());
            snap.blips_active = g.map.blips.len().min(255) as u8;
            snap.role_warning = u8::from(role_warn);
            snap.waypoint = g.local_waypoint;
            snap.outfit = if clear_outfit { OutfitSnapshot::default() } else { g.local_outfit };
            snap.flags |= unsafe { Fight::ragdoll_flag(me) };
            snap.shots = g.shots;
            snap.vehicle_net_id = published.vehicle_net_id;
            snap.seat = published.seat;
            if published.vehicle_net_id != 0 {
                snap.flags |= pflag::IN_VEHICLE;
            }
            snap.deck_offset = [0.0; 3];
            if vehicles_on && snap.flags & pflag::IN_VEHICLE == 0 && snap.vehicle_net_id == 0 {
                let on_foot = snap.flags & pflag::DEAD == 0;
                let swimming = snap.flags & pflag::SWIMMING != 0;
                let ragdoll = snap.flags & pflag::RAGDOLL != 0;
                let cands = unsafe { g.vehicles.deck_candidates() };
                if let Some((deck_net_id, deck_off)) = walk::detect_standing_on_deck(snap.pos, on_foot, swimming, ragdoll, &cands) {
                    snap.flags |= pflag::ON_DECK;
                    snap.vehicle_net_id = deck_net_id;
                    snap.seat = coop_proto::DECK_SEAT;
                    snap.deck_offset = deck_off;
                }
            }
            snap.owned = published.owned;
            snap.wanted_level = wanted_level;
            snap.wanted_epoch = wanted_epoch;
            g.local_aim = (snap.flags & pflag::AIM != 0).then_some(snap.aim_at);

            if anim_v2_on() {
                let native_sample = LocalNativeSample {
                    in_vehicle: snap.flags & pflag::IN_VEHICLE != 0,
                    seat: snap.seat,
                    on_deck: snap.flags & pflag::ON_DECK != 0,
                    downed: snap.flags & pflag::DEAD != 0,
                    ragdoll: snap.flags & pflag::RAGDOLL != 0,
                    swimming: snap.flags & pflag::SWIMMING != 0,
                    underwater: anim_extra.underwater,
                    diving: anim_extra.diving,
                    moving: snap.vel[0].hypot(snap.vel[1]).max(snap.move_speed) >= walk::STAND_SPEED,
                    sprinting: snap.flags & pflag::SPRINT != 0,
                    paused: snap.flags & pflag::PAUSED != 0,
                    live_clipset: anim_extra.live_clipset,
                    in_cover: anim_extra.in_cover,
                    crouched: snap.flags & pflag::CROUCH != 0,
                    weapon_hash: snap.weapon_hash,
                    reloading: anim_extra.reloading,
                    shooting: anim_extra.shooting,
                    aiming: snap.flags & pflag::AIM != 0,
                    climbing_ladder: anim_extra.climbing_ladder,
                    vaulting: anim_extra.vaulting,
                    climbing: anim_extra.climbing,
                    melee_active: snap.flags & pflag::MELEE != 0,
                    live_melee_hash: anim_extra.live_melee_hash,
                    scenario_active: anim_extra.scenario_active,
                    scenario_hash: anim_extra.scenario_hash,
                    jumping: snap.flags & pflag::JUMPING != 0,
                    tasks: g.task_sig.as_slice(),
                };
                let (_obs, anim_snap) = g.local_anim.step(now, &native_sample);
                g.local_anim_seq = g.local_anim_seq.wrapping_add(1).max(1);
                if let Some(ipc) = IPC.get() {
                    let local_anim_slot = snapshot_to_local_ipc_slot(&anim_snap, snap.time_ms, g.local_anim_seq);
                    ipc.write_local_anim(&local_anim_slot);
                    g.local_anim_published = local_anim_slot.is_valid();
                }
            } else if g.local_anim_published
                && let Some(ipc) = IPC.get()
            {
                // `LARP_COOP_ANIM_V2=0`: publish `valid == 0` so coop-client emits Fallback A (0 extra wire bytes).
                ipc.write_local_anim(&coop_ipc::LocalAnimSlot::default());
                g.local_anim_published = false;
            }

            if try_publish(|dst| {
                let err = dst.last_error;
                let nf = dst.natives_found;
                let nt = dst.natives_total;
                let eok = dst.engine_ok;
                *dst = snap;
                dst.last_error = err;
                dst.natives_found = nf;
                dst.natives_total = nt;
                dst.engine_ok = eok;
            }) {
                SAMPLED_MS.store(now as u64, Ordering::Relaxed);
            }
        }
    }

    if let Some(report) = g.session_health.poll_periodic(now, health_report_every_ms()) {
        log!("{report}");
        let (dup, stale) = g.world_pop.delete_ledger_stats();
        let (hangs, max_hang_ms) = crash::hang_stats();
        g.sync_diag.delete_ledger_dups = dup;
        g.sync_diag.delete_ledger_stale_skips = stale;
        g.sync_diag.hang_events = hangs;
        g.sync_diag.max_hang_ms = max_hang_ms;
        if g.sync_diag.has_activity() {
            log!("{}", g.sync_diag.format_summary("periodic"));
        }
    }
}

/// Captures exact vehicle visual variations for owned shared vehicles and owned
/// OneSync world vehicles, and applies minimal native recipe diffs to remote
/// proxies and mirrored world vehicles (budgeted per tick for zero hitching).
///
/// # Safety
/// On the title's script thread with settled world state.
unsafe fn step_vehicle_looks(g: &mut Game, zone_owner_shared: bool, now: f64) {
    use std::collections::HashSet;

    use crate::veh_look::{MAX_APPLIES_PER_TICK, MAX_CAPTURES_PER_TICK, VehLookKey};

    // 1. Outbound capture pass (shared owned vehicles + zone-owner world vehicles).
    let mut owned_shared = g.vehicles.owned_entities();
    let live_shared: HashSet<VehLookKey> = owned_shared.iter().map(|&(nid, ..)| VehLookKey::shared(nid)).collect();
    g.veh_looks.retain_captured(false, &live_shared);

    let mut owned_pop = if zone_owner_shared { g.world_pop.owner_published_vehicle_entries() } else { Vec::new() };
    let live_pop: HashSet<VehLookKey> = owned_pop.iter().map(|&(nid, ..)| VehLookKey::pop(nid)).collect();
    g.veh_looks.retain_captured(true, &live_pop);

    let mut captures = 0usize;
    if let Some(ipc) = IPC.get() {
        for (nid, id, rec) in owned_shared.drain(..) {
            if captures >= MAX_CAPTURES_PER_TICK {
                break;
            }
            let key = VehLookKey::shared(nid);
            if !g.veh_looks.needs_capture(key, now) || !unsafe { exists(id) } {
                continue;
            }
            captures += 1;
            if let Some((mode, raw)) = unsafe { rt::capture_vehicle_look(id, rec) }
                && let Some(slot) = g.veh_looks.record_capture(key, mode, &raw, now)
            {
                g.sync_diag.veh_look_captures = g.sync_diag.veh_look_captures.saturating_add(1);
                // SAFETY: DLL script thread is the sole producer of `veh_look_g2c`.
                let _ = unsafe { ipc.push_veh_look_to_client(&slot) };
            }
        }
        for (nid, id, rec) in owned_pop.drain(..) {
            if captures >= MAX_CAPTURES_PER_TICK {
                break;
            }
            let key = VehLookKey::pop(nid);
            if !g.veh_looks.needs_capture(key, now) || !unsafe { exists(id) } {
                continue;
            }
            captures += 1;
            if let Some((mode, raw)) = unsafe { rt::capture_vehicle_look(id, rec) }
                && let Some(slot) = g.veh_looks.record_capture(key, mode, &raw, now)
            {
                g.sync_diag.veh_look_captures = g.sync_diag.veh_look_captures.saturating_add(1);
                // SAFETY: DLL script thread is the sole producer of `veh_look_g2c`.
                let _ = unsafe { ipc.push_veh_look_to_client(&slot) };
            }
        }
    }

    // 2. Inbound apply pass (shared proxies + mirrored OneSync world vehicles).
    let mut applies = 0usize;
    for (nid, id, rec) in g.vehicles.proxy_entities() {
        if applies >= MAX_APPLIES_PER_TICK {
            break;
        }
        let key = VehLookKey::shared(nid);
        if !unsafe { exists(id) } {
            continue;
        }
        let Some((want, is_verify)) = g.veh_looks.pending_apply(key, id, now).map(|(w, v)| (w.clone(), v)) else {
            continue;
        };
        applies += 1;
        if let Some((rem, add)) = unsafe { rt::apply_vehicle_look(id, rec, &want) } {
            g.veh_looks.mark_applied(key, id, want.hash, is_verify, now);
            g.sync_diag.veh_look_applies = g.sync_diag.veh_look_applies.saturating_add(1);
            if is_verify && (rem > 0 || add > 0) {
                g.sync_diag.veh_look_verify_fixes = g.sync_diag.veh_look_verify_fixes.saturating_add(1);
            }
            if !is_verify || rem > 0 || add > 0 {
                let kind = if want.mode == coop_proto::VEH_LOOK_FULL { "full" } else { "cat5" };
                let pass = if is_verify { "verify" } else { "apply" };
                log!("veh_look: {pass} shared #{nid} ({kind}, -{rem}/+{add}, {} recipes)", want.recipes.len());
            }
        }
    }
    for (nid, id, rec) in g.world_pop.mirror_vehicle_entries() {
        if applies >= MAX_APPLIES_PER_TICK {
            break;
        }
        let key = VehLookKey::pop(nid);
        if !unsafe { exists(id) } {
            continue;
        }
        let Some((want, is_verify)) = g.veh_looks.pending_apply(key, id, now).map(|(w, v)| (w.clone(), v)) else {
            continue;
        };
        applies += 1;
        if let Some((rem, add)) = unsafe { rt::apply_vehicle_look(id, rec, &want) } {
            g.veh_looks.mark_applied(key, id, want.hash, is_verify, now);
            g.sync_diag.veh_look_applies = g.sync_diag.veh_look_applies.saturating_add(1);
            if is_verify && (rem > 0 || add > 0) {
                g.sync_diag.veh_look_verify_fixes = g.sync_diag.veh_look_verify_fixes.saturating_add(1);
            }
            if !is_verify || rem > 0 || add > 0 {
                let kind = if want.mode == coop_proto::VEH_LOOK_FULL { "full" } else { "cat5" };
                let pass = if is_verify { "verify" } else { "apply" };
                log!("veh_look: {pass} pop #{nid} ({kind}, -{rem}/+{add}, {} recipes)", want.recipes.len());
            }
        }
    }
}

unsafe fn sample_vehicle_damage(vid: Entity) -> coop_proto::VehicleDamageState {
    // SAFETY: as this function's (script thread).
    unsafe { sample_vehicle_damage_inner(vid, true) }
}

unsafe fn sample_vehicle_damage_for_proxy(vid: Entity) -> coop_proto::VehicleDamageState {
    // Guest->Owner damage relay never reads or forwards open-door or lock state, so skip
    // all 18 door-angle and door-lock native queries on proxy polls.
    // SAFETY: as this function's (script thread).
    unsafe { sample_vehicle_damage_inner(vid, false) }
}

unsafe fn sample_vehicle_damage_inner(vid: Entity, include_doors: bool) -> coop_proto::VehicleDamageState {
    use crate::veh_damage::{quantize_dirt, quantize_entity_hp, quantize_signed_hp};
    unsafe {
        let engine_hp = call(Native::GetVehicleEngineHealth, Args::new().entity(vid))
            .map(float_of)
            .map_or(1000, quantize_signed_hp);
        let body_hp = call(Native::GetVehicleBodyHealth, Args::new().entity(vid))
            .map(float_of)
            .map_or(1000, quantize_signed_hp);
        let petrol_hp = call(Native::GetVehiclePetrolTankHealth, Args::new().entity(vid))
            .map(float_of)
            .map_or(1000, quantize_signed_hp);
        let entity_hp = call(Native::GetEntityHealth, Args::new().entity(vid))
            .map_or(1000, |r| quantize_entity_hp(r[0] as i32));
        let dirt_tenths = call(Native::GetVehicleDirtLevel, Args::new().entity(vid))
            .map(float_of)
            .map_or(0, quantize_dirt);

        let mut tyre_burst_mask = 0u8;
        let mut window_broken_mask = 0u8;
        let mut door_broken_mask = 0u8;
        let mut door_open_mask = 0u8;
        let door_count = if include_doors {
            call(Native::GetNumberOfVehicleDoors, Args::new().entity(vid))
                .map_or(0, |r| (r[0] as i32).clamp(0, 8))
        } else {
            0
        };
        for idx in 0..8i32 {
            if call(Native::IsVehicleTyreBurst, Args::new().entity(vid).int(idx).flag(false))
                .is_some_and(|r| r[0] as u8 != 0)
            {
                tyre_burst_mask |= 1u8 << idx;
            }
            if call(Native::IsVehicleWindowIntact, Args::new().entity(vid).int(idx))
                .is_some_and(|r| r[0] as u8 == 0)
            {
                window_broken_mask |= 1u8 << idx;
            }
            let door_broken = call(Native::IsVehicleDoorDamaged, Args::new().entity(vid).int(idx))
                .is_some_and(|r| r[0] as u8 != 0);
            if door_broken {
                door_broken_mask |= 1u8 << idx;
            } else if include_doors
                && door_count > 0
                && call(Native::DoesVehicleHaveDoor, Args::new().entity(vid).int(idx))
                    .is_some_and(|r| r[0] as u8 != 0)
                && call(Native::GetVehicleDoorAngleRatio, Args::new().entity(vid).int(idx))
                    .map(float_of)
                    .is_some_and(|ratio| ratio.is_finite() && ratio >= crate::veh_damage::DOOR_OPEN_ANGLE_MIN)
            {
                door_open_mask |= 1u8 << idx;
            }
        }
        let door_lock_status = if include_doors {
            call(Native::GetVehicleDoorLockStatus, Args::new().entity(vid))
                .map_or(coop_proto::door_lock::NONE, |r| coop_proto::door_lock::sanitize_engine_status(r[0] as i32))
        } else {
            coop_proto::door_lock::NONE
        };
        coop_proto::VehicleDamageState {
            engine_hp,
            body_hp,
            petrol_hp,
            entity_hp,
            tyre_burst_mask,
            window_broken_mask,
            door_broken_mask,
            dirt_tenths,
            fixed_epoch: 0,
            door_open_mask,
            door_lock_status,
        }
    }
}

unsafe fn apply_vehicle_damage_plan(vid: Entity, plan: crate::veh_damage::VehDamagePlan) -> u32 {
    let mut door_ops = 0u32;
    unsafe {
        if plan.call_fixed_first {
            call(Native::SetVehicleFixed, Args::new().entity(vid));
        }
        if let Some(hp) = plan.set_engine_hp {
            call(
                Native::SetVehicleEngineHealth,
                Args::new().entity(vid).float(crate::veh_damage::dequantize_signed_hp(hp)),
            );
        }
        if let Some(hp) = plan.set_body_hp {
            call(
                Native::SetVehicleBodyHealth,
                Args::new().entity(vid).float(crate::veh_damage::dequantize_signed_hp(hp)),
            );
        }
        if let Some(hp) = plan.set_petrol_hp {
            call(
                Native::SetVehiclePetrolTankHealth,
                Args::new().entity(vid).float(crate::veh_damage::dequantize_signed_hp(hp)),
            );
        }
        if let Some(hp) = plan.set_entity_hp {
            call(
                Native::SetEntityHealth,
                Args::new().entity(vid).int(i32::from(hp)).entity([0, 0]).flag(false).int(0),
            );
        }
        let need_door_motion = (plan.open_doors | plan.shut_doors) != 0;
        let has_doors = need_door_motion
            && call(Native::GetNumberOfVehicleDoors, Args::new().entity(vid))
                .is_some_and(|r| (r[0] as i32) > 0);
        for idx in 0..8i32 {
            let bit = 1u8 << idx;
            if plan.burst_tyres & bit != 0 {
                call(Native::SetVehicleTyreBurst, Args::new().entity(vid).int(idx).flag(true).float(1000.0));
            } else if plan.fix_tyres & bit != 0 {
                call(Native::SetVehicleTyreFixed, Args::new().entity(vid).int(idx));
            }
            if plan.smash_windows & bit != 0 {
                call(Native::SmashVehicleWindow, Args::new().entity(vid).int(idx));
            }
            if plan.break_doors & bit != 0 {
                call(Native::SetVehicleDoorBroken, Args::new().entity(vid).int(idx).flag(false));
            } else if has_doors
                && (plan.open_doors & bit != 0 || plan.shut_doors & bit != 0)
                && call(Native::DoesVehicleHaveDoor, Args::new().entity(vid).int(idx))
                    .is_some_and(|r| r[0] as u8 != 0)
            {
                if plan.open_doors & bit != 0 {
                    // Guarded by `DoesVehicleHaveDoor` so `FUN_144a9db30` never touches unchecked `FUN_14047d150`.
                    call(Native::SetVehicleDoorOpen, Args::new().entity(vid).int(idx).flag(false).flag(false));
                    door_ops += 1;
                } else if plan.shut_doors & bit != 0 {
                    call(Native::SetVehicleDoorShut, Args::new().entity(vid).int(idx).flag(false));
                    door_ops += 1;
                }
            }
        }
        if let Some(lock_status) = plan.set_door_lock
            && coop_proto::door_lock::is_safe_replicated(lock_status)
        {
            call(Native::SetVehicleDoorsLocked, Args::new().entity(vid).int(i32::from(lock_status)));
            door_ops += 1;
        }
        if let Some(dirt) = plan.set_dirt_tenths {
            call(Native::SetVehicleDirtLevel, Args::new().entity(vid).float(f32::from(dirt) * 0.1));
        }
        if plan.explode_vehicle {
            log!("vehicle: remote damage sync invoking ExplodeVehicle on handle {:#x}", vid[0]);
            // Verified 6-cell EXPLODE_VEHICLE (`0x4a8_1600`): (veh[2], p1: u64, audible: bool, owner[2]).
            call(Native::ExplodeVehicle, Args::new().entity(vid).cell(0).flag(true).entity([0, 0]));
        }
    }
    door_ops
}

/// Captures owner mechanical/visual vehicle damage (shared + OneSync world vehicles)
/// and applies remote damage snapshots natively onto proxies and mirrored traffic.
///
/// # Safety
/// On the title's script thread with settled world state.
unsafe fn step_vehicle_damages(g: &mut Game, zone_owner_shared: bool, now: f64) {
    use crate::veh_damage::{MAX_APPLIES_PER_TICK, MAX_CAPTURES_PER_TICK};

    let owned_shared = g.vehicles.owned_entities();
    let proxy_shared = g.vehicles.proxy_entities();
    let live_owned_shared: Vec<u32> = owned_shared.iter().map(|&(nid, ..)| nid).collect();
    let live_proxy_shared: Vec<u32> = proxy_shared.iter().map(|&(nid, ..)| nid).collect();
    g.veh_damages.retain_streaming(false, &live_owned_shared, &live_proxy_shared, now);

    let owned_pop = if zone_owner_shared { g.world_pop.owner_published_vehicle_entries() } else { Vec::new() };
    let mirror_pop = g.world_pop.mirror_vehicle_entries();
    let live_owned_pop: Vec<u32> = owned_pop.iter().map(|&(nid, ..)| u32::from(nid)).collect();
    let live_mirror_pop: Vec<u32> = mirror_pop.iter().map(|&(nid, ..)| u32::from(nid)).collect();
    g.veh_damages.retain_streaming(true, &live_owned_pop, &live_mirror_pop, now);

    let mut captures = 0usize;
    for (nid, id, _) in &owned_shared {
        let (nid, id) = (*nid, *id);
        if !unsafe { exists(id) } {
            continue;
        }
        if let Some(deferred_plan) =
            g.veh_damages.take_deferred_owner_doors(nid, id, g.door_hold.is_busy(id, now), now)
        {
            let ops = unsafe { apply_vehicle_damage_plan(id, deferred_plan) };
            g.sync_diag.veh_door_ops = g.sync_diag.veh_door_ops.saturating_add(ops);
        }
        if captures >= MAX_CAPTURES_PER_TICK {
            continue;
        }
        if !g.veh_damages.should_poll_owner(false, nid, id, now) {
            continue;
        }
        captures += 1;
        let sampled = unsafe { sample_vehicle_damage(id) };
        if let Some(dmg) = g.veh_damages.observe_owner(false, nid, id, sampled, now) {
            push_game_event(IpcEvent::vehicle_damage(
                false,
                nid,
                dmg.engine_hp,
                dmg.body_hp,
                dmg.petrol_hp,
                dmg.entity_hp,
                dmg.tyre_burst_mask,
                dmg.window_broken_mask,
                dmg.door_broken_mask,
                dmg.dirt_tenths,
                dmg.fixed_epoch,
                dmg.door_open_mask,
                dmg.door_lock_status,
            ));
        }
    }
    for (nid, id, _) in &owned_pop {
        let (nid, id) = (*nid, *id);
        if captures >= MAX_CAPTURES_PER_TICK {
            break;
        }
        let nid32 = u32::from(nid);
        if !g.veh_damages.should_poll_owner(true, nid32, id, now) || !unsafe { exists(id) } {
            continue;
        }
        captures += 1;
        let sampled = unsafe { sample_vehicle_damage(id) };
        if let Some(dmg) = g.veh_damages.observe_owner(true, nid32, id, sampled, now) {
            push_game_event(IpcEvent::vehicle_damage(
                true,
                nid32,
                dmg.engine_hp,
                dmg.body_hp,
                dmg.petrol_hp,
                dmg.entity_hp,
                dmg.tyre_burst_mask,
                dmg.window_broken_mask,
                dmg.door_broken_mask,
                dmg.dirt_tenths,
                dmg.fixed_epoch,
                dmg.door_open_mask,
                dmg.door_lock_status,
            ));
        }
    }

    let local_veh = g.vehicles.local.map(|l| l.id);
    let mut applies = 0usize;
    for &(nid, id, _) in &proxy_shared {
        if !unsafe { exists(id) } {
            continue;
        }
        let local_inside = local_veh == Some(id);
        if applies < MAX_APPLIES_PER_TICK
            && let Some((plan, target, deferred)) = g.veh_damages.next_apply_with_door_policy(
                false,
                nid,
                id,
                g.door_hold.is_busy(id, now),
                local_inside,
                now,
            )
        {
            if deferred && g.door_hold.note_deferred_for(id) {
                g.sync_diag.veh_door_holds_deferred = g.sync_diag.veh_door_holds_deferred.saturating_add(1);
            }
            if !plan.is_empty() {
                applies += 1;
                let ops = unsafe { apply_vehicle_damage_plan(id, plan) };
                g.sync_diag.veh_door_ops = g.sync_diag.veh_door_ops.saturating_add(ops);
                g.veh_damages.mark_applied(false, nid, id, target, now);
                continue;
            } else if !deferred {
                g.veh_damages.mark_applied(false, nid, id, target, now);
            }
        }
        // Guest -> Owner damage relay: if the local guest shot tyres/windows or rammed this
        // shared proxy vehicle beyond the owner's last snapshot, forward the monotonic delta
        // paced strictly at 4 Hz (`DAMAGE_POLL_MS`), never sampling at 60 FPS.
        if captures < MAX_CAPTURES_PER_TICK && g.veh_damages.should_poll_proxy(nid, id, now) {
            captures += 1;
            let sampled = unsafe { sample_vehicle_damage_for_proxy(id) };
            if let Some(worse) = g.veh_damages.observe_proxy_damage(nid, id, sampled, now) {
                log!(
                    "vehicle #{nid}: proxy reported visual guest damage (tyres={:#x} win={:#x} door={:#x})",
                    worse.tyre_burst_mask,
                    worse.window_broken_mask,
                    worse.door_broken_mask
                );
                push_game_event(IpcEvent::vehicle_damage(
                    false,
                    nid,
                    worse.engine_hp,
                    worse.body_hp,
                    worse.petrol_hp,
                    worse.entity_hp,
                    worse.tyre_burst_mask,
                    worse.window_broken_mask,
                    worse.door_broken_mask,
                    worse.dirt_tenths,
                    worse.fixed_epoch,
                    worse.door_open_mask,
                    worse.door_lock_status,
                ));
            }
        }
    }
    for &(nid, id, _) in &mirror_pop {
        if applies >= MAX_APPLIES_PER_TICK {
            break;
        }
        if !unsafe { exists(id) } {
            continue;
        }
        let nid32 = u32::from(nid);
        let local_inside = local_veh == Some(id);
        let Some((plan, target, deferred)) = g.veh_damages.next_apply_with_door_policy(
            true,
            nid32,
            id,
            g.door_hold.is_busy(id, now),
            local_inside,
            now,
        ) else {
            continue;
        };
        if deferred && g.door_hold.note_deferred_for(id) {
            g.sync_diag.veh_door_holds_deferred = g.sync_diag.veh_door_holds_deferred.saturating_add(1);
        }
        if !plan.is_empty() {
            applies += 1;
            let ops = unsafe { apply_vehicle_damage_plan(id, plan) };
            g.sync_diag.veh_door_ops = g.sync_diag.veh_door_ops.saturating_add(ops);
            g.veh_damages.mark_applied(true, nid32, id, target, now);
        } else if !deferred {
            g.veh_damages.mark_applied(true, nid32, id, target, now);
        }
    }
}
