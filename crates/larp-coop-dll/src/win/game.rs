//! Phase 1 script-thread game loop (at most 100 Hz, held under `SCRIPT_LOCK`).
//!
//! Intentionally scoped to the rock-solid Phase 1 baseline:
//! - Safe startup settle (`WORLD_SETTLE_MS`), `SCRIPT_LOCK`, `ModelHold` (`<= 2`
//!   concurrent `RequestModel` loads), `PED_POOL` `< 80%` ceiling, `RateGate`.
//! - Forensic breadcrumbs recorded at every phase & native call into [`crate::crash`].
//! - Equal client role switch (`CHANGE_PLAYER_PED` to match server's `assigned_role`,
//!   safe 500 ms post-respawn restore, paused during missions/cutscenes/switches).
//! - Up to 3 remote player stand-ins driven by `coop-client` SPSC events
//!   (`PlayerJoined`/`PlayerLeft`) + jitter-buffered `ClientState`: smooth
//!   walking/jogging/sprinting, crouch, aim facing, death/respawn, stuck recovery.
//!   **NO** ambient NPC mirroring, **NO** street traffic cloning, **NO** forced
//!   `TaskClimb`, **NO** remote vehicle driving in Phase 1.
//! - MetaPed outfit sync (`<= 23` layers, diff-only, via reliable `Appearance`).
//! - Friendly map/minimap blips + shared waypoints + `PAUSED` heartbeat.
//! - Server-authoritative clock & weather sync (`WorldTick`).
//! - Live `PED_POOL` & `VEHICLE_POOL` occupancy + `veh_guard_armed` telemetry.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use coop_ipc::{
    AuthoritativeWorld, EventKind, IpcEvent, Liveness, LocalSnapshot, MAX_OUTFIT_ITEMS, MAX_REMOTES, OutfitSnapshot, RemotePlayerSlot,
    WaypointSnapshot, feature, get_str,
};
use coop_proto::pflag;

use super::rt::{self, ModelHold, call};
use super::{IPC, SAMPLED_MS, clock_ms, set_pool_pcts, try_publish};
use crate::crash::{self, phase};
use crate::map::{BLIP_STYLES, BLIPS_EVERY_MS, Keeper, OnKeeper, STYLES_AGAIN_MS, WaypointBlip, blip_at, plan_waypoint_blips, waypoint_styles};
use crate::mission::{self, RoleGate, Signals, Story, StoryWatch};
use crate::native::{Args, Entity, Native, entity_of, float_of, vector_of};
use crate::outfit::{self, OutfitStep, OutfitSync};
use crate::protagonist::{
    self, DedupEvent, LocalRoleSwitch, PedWorld, SecondaryDedup, StandIn, SwitchBusy, SwitchEvent, SwitchWorld,
};
use crate::shield::{self, PED_SPAWN_MIN_MS, RateGate};
use crate::sky::{self, Sky, SkyFollow, SkyPlan};
use crate::tune::TuneFile;
use crate::walk::{self, Foot, ModelFrom, StuckWatch, Tune, Vec3, Walk};

const SAMPLE_EVERY_MS: f64 = 33.0;
const SLOW_EVERY_MS: f64 = 1_000.0;
const DEDUP_EVERY_MS: f64 = 250.0;
const WAYPOINT_EVERY_MS: f64 = 500.0;
const MODEL_WAIT_MS: f64 = 15_000.0;
const RETRY_MS: f64 = 5_000.0;
const TELEMETRY_EVERY_MS: f64 = 30_000.0;
const WORLD_SETTLE_MS: f64 = 2_000.0;
const CLIENT_FRESH_MS: u64 = 2_500;
const MAX_STAND_INS: usize = 3;
const DUCK_DURATION_MS: i32 = 1_500;
const DUCK_RETASK_MS: f64 = 900.0;
const AIM_DIST_M: f32 = 50.0;
const AIM_SELF_M: f32 = 1.5;

static SPAWN_FORCED: AtomicU8 = AtomicU8::new(0);
static DEDUP_OFF: AtomicU8 = AtomicU8::new(0);
static EXACT_REMOTE_MODEL: AtomicU8 = AtomicU8::new(0);
static AUTO_ROLE_SWITCH_OFF: AtomicU8 = AtomicU8::new(0);
static STAND_INS: AtomicU32 = AtomicU32::new(0);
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

// ---- small native helpers (script thread only) ----

unsafe fn asks(n: Native, e: Entity) -> bool {
    // SAFETY: script thread.
    unsafe { call(n, Args::new().entity(e)) }.is_some_and(|r| r[0] as u8 != 0)
}

unsafe fn asks0(n: Native) -> bool {
    // SAFETY: script thread.
    unsafe { call(n, Args::new()) }.is_some_and(|r| r[0] as u8 != 0)
}

unsafe fn asks_model(n: Native, model: u64) -> bool {
    // SAFETY: script thread.
    unsafe { call(n, Args::new().cell(model)) }.is_some_and(|r| r[0] as u8 != 0)
}

unsafe fn asks_player(n: Native, player: i32) -> bool {
    // SAFETY: script thread.
    unsafe { call(n, Args::new().int(player)) }.is_some_and(|r| r[0] as u8 != 0)
}

unsafe fn exists(e: Entity) -> bool {
    // SAFETY: script thread.
    unsafe { asks(Native::DoesEntityExist, e) }
}

unsafe fn coords(e: Entity) -> Option<Vec3> {
    // SAFETY: script thread.
    let r = unsafe { call(Native::GetEntityCoords, Args::new().entity(e).flag(false)) }?;
    Some(vector_of(r)).filter(|v| v.iter().all(|c| c.is_finite()))
}

unsafe fn heading(e: Entity) -> Option<f32> {
    // SAFETY: script thread.
    let r = unsafe { call(Native::GetEntityHeading, Args::new().entity(e)) }?;
    Some(float_of(r)).filter(|h| h.is_finite())
}

unsafe fn model_of(e: Entity) -> u64 {
    // SAFETY: script thread.
    unsafe { call(Native::GetEntityModel, Args::new().entity(e)) }.map_or(0, |r| r[0])
}

unsafe fn velocity_of(e: Entity) -> Option<Vec3> {
    // SAFETY: script thread.
    let r = unsafe { call(Native::GetEntitySpeedVector, Args::new().entity(e).flag(false)) }?;
    Some(vector_of(r)).filter(|v| v.iter().all(|c| c.is_finite() && c.abs() < 500.0))
}

unsafe fn put(e: Entity, at: Vec3) {
    // SAFETY: script thread.
    unsafe { call(Native::SetEntityCoordsNoOffset, Args::new().entity(e).vector(at).flag(false).flag(false).flag(false).float(0.0)) };
}

unsafe fn place(e: Entity, at: Vec3, h: f32) {
    // SAFETY: script thread.
    unsafe {
        put(e, at);
        call(Native::SetEntityHeading, Args::new().entity(e).float(h));
    }
}

unsafe fn freeze(e: Entity, frozen: bool) {
    // SAFETY: script thread.
    unsafe { call(Native::FreezeEntityPosition, Args::new().entity(e).flag(frozen)) };
}

unsafe fn keep(e: Entity) {
    // SAFETY: script thread.
    unsafe {
        call(Native::SetEntityAsMissionEntity, Args::new().entity(e).flag(true).flag(true));
        call(Native::SetEntityInvincible, Args::new().entity(e).flag(true));
    }
}

unsafe fn collision_loaded(e: Entity) -> bool {
    // SAFETY: script thread.
    unsafe { call(Native::HasCollisionLoadedAroundEntity, Args::new().entity(e)).is_some_and(|r| r[0] & 1 != 0) }
}

unsafe fn model_ready_or_budget(model: u64) -> bool {
    // SAFETY: script thread.
    unsafe { asks_model(Native::HasModelLoaded, model) || rt::can_request_model(model) }
}

unsafe fn held_weapon(e: Entity) -> u32 {
    // SAFETY: script thread.
    unsafe { call(Native::GetPedCurrentHeldWeapon, Args::new().entity(e)) }.map_or(0, |r| r[0] as u32)
}

unsafe fn is_gun(weapon: u32) -> bool {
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
    walk: Option<Walk>,
    told_ms: f64,
    standing: bool,
    stuck: StuckWatch,
    duck_ms: f64,
    was_dead: bool,
    last_diag_ms: f64,
    dressing: OutfitSync,
    appearance_next_ms: f64,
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
            walk: None,
            told_ms: f64::MIN,
            standing: false,
            stuck: StuckWatch::default(),
            duck_ms: f64::MIN,
            was_dead: false,
            last_diag_ms: f64::MIN,
            dressing: OutfitSync::default(),
            appearance_next_ms: f64::MIN,
        }
    }

    fn forget_orders(&mut self) {
        self.walk = None;
        self.standing = false;
        self.stuck.reset();
    }

    fn is_here(&self) -> bool {
        matches!(self.stage, Stage::Here { .. })
    }

    unsafe fn remove(&mut self) {
        unsafe {
            if let Stage::Here { ped, id } = self.stage
                && exists(id)
            {
                rt::destroy(ped);
            }
            self.hold.release();
        }
        self.stage = Stage::None;
        self.forget_orders();
        self.duck_ms = f64::MIN;
        self.was_dead = false;
        self.dressing.reset();
        self.appearance_next_ms = f64::MIN;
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
                }
                self.remove();
                self.model = wanted.0;
                self.outfit = wanted.1;
            }
            match self.stage {
                Stage::None => {
                    if self.model == 0 || !rt::can_people() || !ped_pool_ok {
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
                                rt::set_visible(id, true);
                                call(Native::SetBlockingOfNonTemporaryEvents, Args::new().entity(id).flag(true));
                                call(Native::SetPedKeepTask, Args::new().entity(id).flag(true));
                                call(Native::SetPedCanRagdoll, Args::new().entity(id).flag(false));
                                let actual = coords(id);
                                let vis = rt::is_visible(id);
                                log!(
                                    "{}: stand-in spawned ({:?}, model {:#x}, dress {dress:?}, vis {vis:?}) at {actual:.1?}",
                                    self.name,
                                    wanted.2,
                                    self.model
                                );
                                self.stage = Stage::Here { ped, id };
                                self.forget_orders();
                                self.was_dead = false;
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
                        self.hold.release();
                        self.stage = Stage::None;
                        self.was_dead = false;
                        self.dressing.reset();
                        return;
                    }
                    if outfits_on {
                        crash::push(now as u32, phase::OUTFIT_SYNC, u64::from(slot.outfit.hash), u64::from(self.player_id));
                        self.dress_like_remote(ped, &slot.outfit, now);
                    }

                    // Death / respawn mirroring
                    let is_dead = slot.flags & pflag::DEAD != 0;
                    match walk::death_transition(self.was_dead, is_dead) {
                        walk::DeathAction::Kill => {
                            self.was_dead = true;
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
                        let dist = coords(id).zip(local_pos).map(|(a, b)| walk::far(a, b));
                        log!("{}: stand-in ok vis={vis:?} paused={} dist={dist:.1?} m", self.name, slot.flags & pflag::PAUSED != 0);
                    }

                    self.move_on_foot(id, slot, now, tune);
                }
            }
        }
    }

    unsafe fn move_on_foot(&mut self, id: Entity, slot: &RemotePlayerSlot, now: f64, tune: &Tune) {
        unsafe {
            let (Some(here), Some(facing)) = (coords(id), heading(id)) else { return };
            if walk::far(here, slot.pos) > tune.warp_m {
                place(id, slot.pos, slot.heading);
                self.forget_orders();
                return;
            }

            // Crouch sync (safe TaskDuck, paced)
            if slot.flags & pflag::CROUCH != 0 && now - self.duck_ms >= DUCK_RETASK_MS {
                call(Native::TaskDuck, Args::new().entity(id).int(DUCK_DURATION_MS));
                self.duck_ms = now;
                self.walk = None;
                self.standing = false;
            }

            // Aim facing hint (Phase 1 safe: desired heading toward aim_at without combat/weapons)
            if slot.flags & pflag::AIM != 0 && slot.aim_at.iter().all(|c| c.is_finite()) {
                let dx = slot.aim_at[0] - here[0];
                let dy = slot.aim_at[1] - here[1];
                if dx.hypot(dy) > 0.5 {
                    let aim_heading = (-dx).atan2(dy);
                    call(Native::SetPedDesiredHeading, Args::new().entity(id).float(aim_heading));
                }
            }

            // Stuck recovery (NO TaskClimb in Phase 1)
            if self.stuck.step(here, slot.pos, self.walk.is_some(), now) {
                place(id, slot.pos, slot.heading);
                self.forget_orders();
                if let Some(n) = self.stuck.log_due(now) {
                    log!("{}: stuck recovery warp ({n}x, gap {:.1} m)", self.name, walk::far(here, slot.pos));
                }
                return;
            }

            let (next, turning) = match walk::foot_plan(slot, here, facing, self.standing, tune) {
                Foot::Nothing => return,
                Foot::StandStill => {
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

    unsafe fn dress_like_remote(&mut self, ped: usize, app: &OutfitSnapshot, now: f64) {
        let count = usize::from(app.count).min(MAX_OUTFIT_ITEMS);
        if !rt::can_outfit_items() || now < self.appearance_next_ms || app.hash == 0 || count == 0 || app.model != self.model {
            return;
        }
        let remote: Vec<(u32, u32)> = app.items[..count].iter().map(|it| (it.item, it.palette)).collect();
        unsafe {
            if self.dressing.wants_plan(app.hash) {
                let here = if rt::has_metaped_layers(ped) { rt::metaped_items(ped) } else { None };
                let Some(here) = here else {
                    self.appearance_next_ms = now + 250.0;
                    return;
                };
                let p = self.dressing.plan(app.hash, &remote, &here.items, here.layers, now);
                log!(
                    "{}: outfit sync (hash {:#x}, pass {}): {} remote, {} present, {} to layer (layers {}/{})",
                    self.name,
                    app.hash,
                    p.pass,
                    p.wanted,
                    p.already,
                    p.to_apply,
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
                        self.dressing.verified(outfit::Verified::default(), outfit::MAX_PED_LAYERS);
                        return;
                    };
                    let v = outfit::verify(&remote, &here.items);
                    let _ = self.dressing.verified(v, here.layers);
                    log!("{}: outfit verified {}/{} items ({} layers)", self.name, v.present, v.wanted, here.layers);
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
    hour: u8,
    min: u8,
    sec: u8,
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
        ((0..24).contains(&h) && (0..60).contains(&m) && (0..60).contains(&s)).then(|| LocalSky {
            hour: h as u8,
            min: m as u8,
            sec: s as u8,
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
    unsafe {
        let here_sec = sky::day_seconds(here.hour, here.min, here.sec);
        let srv_sec = sky::day_seconds(world.clock_hour, world.clock_min, world.clock_sec);
        if sky::clock_off(here_sec, srv_sec) {
            call(
                Native::SetClockTime,
                Args::new()
                    .int(i32::from(world.clock_hour))
                    .int(i32::from(world.clock_min))
                    .int(i32::from(world.clock_sec))
                    .flag(false),
            );
        }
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

unsafe fn sample_local(g: &mut Game, me: Entity, story: Story, now: f64) -> Option<LocalSnapshot> {
    unsafe {
        let pos = coords(me)?;
        let heading = heading(me)?;
        let gone = compute_speed(&mut g.was_pos, now, pos);
        let vel = velocity_of(me).unwrap_or(gone);
        let move_speed = vel[0].hypot(vel[1]);
        let health = call(Native::GetEntityHealth, Args::new().entity(me)).map_or(0, |r| r[0] as i32);
        let max_health = call(Native::GetPedMaxHealth, Args::new().entity(me))
            .map(|r| r[0] as i32)
            .filter(|m| *m > 0)
            .or_else(|| call(Native::GetEntityMaxHealth, Args::new().entity(me)).map(|r| r[0] as i32))
            .unwrap_or(0);
        let model_key = model_of(me);
        let outfit_hash = rt::ped_of(me).map_or(0, |ped| rt::outfit_of(ped));
        let weapon_hash = held_weapon(me);

        let mut flags = 0u16;
        if asks(Native::IsPedDucking, me) {
            flags |= pflag::CROUCH;
        }
        if asks(Native::IsPedSprinting, me) {
            flags |= pflag::SPRINT;
        }
        if asks(Native::IsEntityDead, me) {
            flags |= pflag::DEAD;
        }
        if asks(Native::IsPedJumping, me) {
            flags |= pflag::JUMPING;
        }
        if asks(Native::IsPedFalling, me) {
            flags |= pflag::FALLING;
        }
        if asks(Native::IsPedSwimming, me) {
            flags |= pflag::SWIMMING;
        }
        if call(Native::IsPedInAnyVehicle, Args::new().entity(me).flag(false).flag(false).flag(false)).is_some_and(|r| r[0] as u8 != 0) {
            flags |= pflag::IN_VEHICLE;
        }
        if story.in_mission {
            flags |= pflag::IN_MISSION;
        }
        if story.in_cutscene {
            flags |= pflag::IN_CUTSCENE;
        }

        let mut aim_at = [0.0f32; 3];
        if is_gun(weapon_hash) {
            let player = call(Native::GetPlayerIndex, Args::new()).map_or(0, |r| r[0] as i32);
            let locked = asks_player(Native::IsPlayerTargettingAnything, player);
            if locked || asks_player(Native::IsPlayerFreeAiming, player) {
                let mut target: Entity = [0, 0];
                let how = if locked { Native::GetPlayerTargetEntity } else { Native::GetEntityPlayerIsFreeAimingAt };
                let on = call(how, Args::new().int(player).cell(&raw mut target as u64)).is_some_and(|r| r[0] as u8 != 0);
                let target_at = if on && target != [0, 0] && exists(target) {
                    coords(target).filter(|t| walk::far(*t, pos) >= AIM_SELF_M)
                } else {
                    None
                };
                let cam_at = call(Native::GetGameplayCamCoord, Args::new())
                    .map(vector_of)
                    .zip(call(Native::GetGameplayCamRot, Args::new().int(2)).map(vector_of))
                    .map(|(p, r)| aim_point_from_cam(p, r, AIM_DIST_M));
                if let Some(pt) = target_at.or(cam_at).filter(|v| v.iter().all(|c| c.is_finite() && c.abs() <= 20_000.0)) {
                    flags |= pflag::AIM;
                    aim_at = pt;
                }
            }
        }

        Some(LocalSnapshot {
            valid: 1,
            time_ms: (now as u32).max(1),
            flags,
            health: health.clamp(0, 65535) as u16,
            max_health: max_health.clamp(0, 65535) as u16,
            weapon_hash,
            pos,
            vel,
            heading,
            move_speed,
            aim_at,
            outfit_hash,
            model_key,
            ..LocalSnapshot::default()
        })
    }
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

// ---- Script-thread game state ----

struct Game {
    sample_ms: f64,
    slow_ms: f64,
    dedup_ms: f64,
    waypoint_ms: f64,
    was_pos: Option<(f64, Vec3)>,
    world_ready_since: Option<f64>,
    world_settled_logged: bool,
    client_live: Liveness,
    avatars: Vec<Avatar>,
    spawn_gate: RateGate,
    map: OnMap,
    dedup: SecondaryDedup,
    role_switch: LocalRoleSwitch,
    story: StoryWatch,
    sky: SkyFollow,
    local_sky: Option<LocalSky>,
    weather_held: bool,
    secondary: Option<(u64, u32)>,
    local_outfit: OutfitSnapshot,
    local_waypoint: WaypointSnapshot,
    ped_pool_ok: bool,
    tune_file: Option<TuneFile>,
    tune: Tune,
}

impl Default for Game {
    fn default() -> Game {
        Game {
            sample_ms: f64::MIN,
            slow_ms: f64::MIN,
            dedup_ms: f64::MIN,
            waypoint_ms: f64::MIN,
            was_pos: None,
            world_ready_since: None,
            world_settled_logged: false,
            client_live: Liveness::new(),
            avatars: Vec::new(),
            spawn_gate: RateGate::default(),
            map: OnMap::default(),
            dedup: SecondaryDedup::default(),
            role_switch: LocalRoleSwitch::default(),
            story: StoryWatch::default(),
            sky: SkyFollow::default(),
            local_sky: None,
            weather_held: false,
            secondary: None,
            local_outfit: OutfitSnapshot::default(),
            local_waypoint: WaypointSnapshot::default(),
            ped_pool_ok: true,
            tune_file: None,
            tune: Tune::DEFAULT,
        }
    }
}

static GAME: Mutex<Option<Game>> = Mutex::new(None);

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
        return;
    };
    if unsafe { !exists(me) } {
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
        false
    };

    // 3. Read story/mission/cutscene signals.
    let in_veh = unsafe {
        call(Native::IsPedInAnyVehicle, Args::new().entity(me).flag(false).flag(false).flag(false)).is_some_and(|r| r[0] as u8 != 0)
    };
    let player_switching = unsafe { asks0(Native::IsPlayerSwitchInProgress) };
    let signals = Signals {
        mission_flag: unsafe { asks0(Native::GetMissionFlag) },
        gameplay_cam: unsafe { asks0(Native::IsGameplayCamRendering) },
        cinematic_cam: unsafe { asks0(Native::IsCinematicCamRendering) },
        faded_out: unsafe { asks0(Native::IsScreenFadedOut) },
        fading_out: unsafe { asks0(Native::IsScreenFadingOut) },
        loading: unsafe { asks0(Native::GetIsLoadingScreenActive) },
        in_vehicle: in_veh,
    };
    let (story, _) = g.story.step(signals, now);

    // 4. Poll IPC header, ClientState, and SPSC `client_to_game` queue.
    crash::push(now as u32, phase::IPC_POLL, 0, 0);
    let (client_alive, server_connected, assigned_role, feature_flags, client_state) = match IPC.get() {
        Some(ipc) => {
            // Drain discrete events from coop-client first.
            // SAFETY: DLL script thread is the sole consumer of `client_to_game`.
            while let Some(ev) = unsafe { ipc.client_to_game().pop() } {
                match ev.event_kind() {
                    EventKind::PlayerJoined => {
                        log!("event: player #{} '{}' joined (role {})", ev.player_id, get_str(&ev.name), protagonist::role_name(ev.role));
                    }
                    EventKind::PlayerLeft => {
                        log!("event: player #{} left (reason {})", ev.player_id, ev.flags);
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
                    _ => {}
                }
            }
            let hdr = ipc.header();
            let alive = g.client_live.observe(hdr.client_heartbeat, CLIENT_FRESH_MS);
            let cs = if alive && hdr.server_connected { ipc.read_client() } else { None };
            (alive, alive && hdr.server_connected, hdr.assigned_role, hdr.feature_flags, cs)
        }
        None => (false, false, 0, 0, None),
    };

    // 5. Slow tick (1 Hz): pool occupancy, secondary ped, local sky, local MetaPed outfit.
    if now - g.slow_ms >= SLOW_EVERY_MS {
        g.slow_ms = now;
        crash::push(now as u32, phase::POOL_READ, 0, 0);
        let ped_fill = unsafe { rt::ped_pool_fill() };
        let veh_fill = unsafe { rt::vehicle_pool_fill() };
        g.ped_pool_ok = shield::pool_allows_spawn(ped_fill);
        set_pool_pcts(shield::pool_pct_byte(ped_fill), shield::pool_pct_byte(veh_fill));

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

    // 7. Equal client role switch (CHANGE_PLAYER_PED to match server's assigned_role).
    let switch_enabled = world_settled
        && server_connected
        && feature_flags & feature::ROLE_SWITCH != 0
        && AUTO_ROLE_SWITCH_OFF.load(Ordering::Relaxed) == 0;
    let role_gate = mission::role_switch_gate(switch_enabled, story, g.role_switch.is_active());
    if let (Some(pos), Some(h)) = (local_pos, unsafe { heading(me) }) {
        crash::push(now as u32, phase::ROLE_SWITCH, u64::from(assigned_role), local_model);
        let moving = unsafe {
            asks(Native::IsPedJumping, me)
                || asks(Native::IsPedFalling, me)
                || asks(Native::IsPedClimbing, me)
                || asks(Native::IsPedVaulting, me)
        };
        let busy = protagonist::switch_busy(&SwitchBusy {
            in_vehicle: in_veh,
            dead: unsafe { asks(Native::IsEntityDead, me) || asks(Native::IsPedDeadOrDying, me) },
            ragdoll: unsafe { asks(Native::IsPedRagdoll, me) },
            down: false,
            held: false,
            faded: signals.faded_out || signals.fading_out,
            in_cutscene: story.in_cutscene,
            player_switching,
            unsettled: !world_settled,
            moving,
        });
        let fallback_outfit = g.secondary.map_or(0, |s| s.1);
        match role_gate {
            RoleGate::Run { enabled } => {
                let ev = g.role_switch.step(&mut Live, enabled, assigned_role, local_model, me, pos, h, busy, fallback_outfit, now);
                log_switch(ev);
            }
            RoleGate::Hold => {}
            RoleGate::Restore => {
                let ev = g.role_switch.step(&mut Live, false, assigned_role, local_model, me, pos, h, false, fallback_outfit, now);
                log_switch(ev);
            }
        }
    }

    // 8. Remote stand-ins (Phase 1: up to 3 active remote players, on-foot + outfits).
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

        for slot in active_slots.iter().take(MAX_STAND_INS) {
            if !g.avatars.iter().any(|a| a.player_id == slot.player_id) && g.avatars.len() < MAX_STAND_INS {
                g.avatars.push(Avatar::new(slot));
            }
            if let Some(av) = g.avatars.iter_mut().find(|a| a.player_id == slot.player_id) {
                crash::push(now as u32, phase::AVATAR_UPDATE, slot.model_key, u64::from(slot.player_id));
                let wanted = walk::choose_model(
                    (slot.model_key, slot.outfit_hash),
                    slot.role,
                    g.secondary,
                    local_pair,
                    assigned_role,
                    prefer_role_model,
                );
                unsafe {
                    av.update(slot, wanted, fallback_outfit, outfits_on, local_pos, &mut g.spawn_gate, g.ped_pool_ok, now, &g.tune);
                }
            }
        }
    }
    let live_stand_ins = g.avatars.iter().filter(|a| a.is_here()).count() as u32;
    STAND_INS.store(live_stand_ins, Ordering::Relaxed);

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
        let ev = g.dedup.step(&mut Live, want_dedup, me, local_pos, owned, now);
        log_dedup(ev);
    }

    // 10. Friendly map/minimap blips & shared waypoints.
    crash::push(now as u32, phase::BLIPS, active_slots.len() as u64, 0);
    let blips_on = world_settled && server_connected && feature_flags & feature::BLIPS != 0;
    let waypoints_on = world_settled && server_connected && feature_flags & feature::WAYPOINTS != 0;
    unsafe { show_on_map(&mut g.map, &active_slots, blips_on, waypoints_on, now) };

    // 11. Server-authoritative clock & weather sync.
    crash::push(now as u32, phase::WORLD_CLOCK, 0, 0);
    let clock_on = world_settled && server_connected && feature_flags & feature::CLOCK_WEATHER != 0;
    if clock_on
        && let Some(cs) = &client_state
        && cs.world.valid != 0
    {
        unsafe { sync_authoritative_world(g, &cs.world) };
    } else {
        unsafe { release_authoritative_world(g) };
    }

    // 12. Sample & publish local player state at 30 Hz (33 ms).
    if now - g.sample_ms >= SAMPLE_EVERY_MS {
        g.sample_ms = now;
        crash::push(now as u32, phase::READ_LOCAL, 0, 0);
        if world_settled && let Some(mut snap) = unsafe { sample_local(g, me, story, now) } {
            let remote_roles: Vec<(u8, u64)> = active_slots.iter().map(|s| (s.role, s.model_key)).collect();
            let role_warn = protagonist::role_warning(assigned_role, snap.model_key, &remote_roles);

            snap.role = assigned_role;
            snap.stand_ins = live_stand_ins.min(255) as u8;
            snap.secondary_model = g.secondary.map_or(0, |s| s.0);
            snap.secondary_outfit = g.secondary.map_or(0, |s| s.1);
            snap.secondary_ped_present = u8::from(g.secondary.is_some());
            snap.secondary_parked = u8::from(g.dedup.is_parked());
            snap.blips_active = g.map.blips.len().min(255) as u8;
            snap.role_warning = u8::from(role_warn);
            snap.waypoint = g.local_waypoint;
            snap.outfit = g.local_outfit;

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
}
