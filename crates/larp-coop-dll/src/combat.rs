//! Phase 3 combat, as pure logic.
//!
//! **Impacts** (the damage): each game owns its player's ped, so damage is
//! applied where the victim plays. A remote player's clone keeps their health
//! as a buffer ([`HitWatch`]): health the local player (or the local player's
//! vehicle) takes off it, as the title records it
//! (`HAS_ENTITY_BEEN_DAMAGED_BY_ENTITY`, `GET_PED_LAST_DAMAGE_BONE`), becomes
//! an [`coop_proto::Impact`] for its owner ([`impact_kind`]: melee, bullet,
//! vehicle or explosion), and the buffer is topped up again. An impact that
//! comes in is applied to the local ped by the title's own path
//! (`APPLY_DAMAGE_TO_PED`, [`apply_damage_args`]) with the attacker's clone
//! as the inflictor, so the hit reaction, stagger and knockdown play as the
//! game decides. A struck clone is left alone for [`IMPACT_HOLD_MS`]
//! ([`ImpactHold`]), and never steered while its player is ragdolled, so the
//! reaction plays out instead of the clone being stood straight up.
//!
//! **Visuals** (no damage): the local player sends the weapon in hand, a
//! wrapping count of their shots, and (while aiming a gun) where they aim:
//! what they are locked on to or free-aim at, else a point [`AIM_DIST_M`]
//! along the gameplay camera ([`aim_point_from_cam`]).
//! A clone is given the remote player's weapon ([`WeaponSync`]: the basic
//! loadout collection, then equipped), raises it to the aim point while they
//! aim ([`aim_order`]), and shows each of their shots as the title's own
//! bullet at zero damage ([`GunfirePacer`], [`shot_args`]). A throwable or a
//! fired explosive arms an [`ExplosionWatch`]: an explosion the local game
//! then sees near the player is located ([`locate_explosion`]) and sent; every
//! other game shows it with zero damage.
//!
//! Adapted from earlier GPL-3.0-or-later co-op implementations and `sixm`
//! (GPL-3.0-or-later): its impact model (health buffer, reach, hold).

use crate::native::{Args, Entity};
use crate::walk::{Vec3, far};

/// The camera aim point lies this far along the camera (m).
pub const AIM_DIST_M: f32 = 50.0;
/// A locked or free-aim target this near the player is themselves (their
/// vehicle, their horse): the camera is used instead (m).
pub const AIM_SELF_M: f32 = 1.5;
/// What a weapon is, for what of it is mirrored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeaponClass {
    /// Empty hands (fists).
    Unarmed,
    /// Knives, bats and the like.
    Melee,
    /// Pistols, rifles, shotguns, launchers.
    Firearm,
    /// Grenades, fire bottles, anything thrown.
    Throwable,
    /// Anything else (a tool, a camera): nothing mirrored but the weapon.
    Other,
}

impl WeaponClass {
    /// Fought with hand to hand.
    pub fn hand_to_hand(self) -> bool {
        matches!(self, WeaponClass::Unarmed | WeaponClass::Melee)
    }
}

/// A weapon's class from what the title says of it (`melee`:
/// `IS_WEAPON_MELEE_WEAPON`, `throwable`: `_IS_WEAPON_THROWABLE`, `gun`:
/// `IS_WEAPON_A_GUN`; `group` / `unarmed_group`: `GET_WEAPONTYPE_GROUP` of it
/// and of empty hands, 0 when unknown). Thrown before melee before gun: a
/// thrown knife is thrown.
pub fn weapon_class(weapon: u32, melee: bool, throwable: bool, gun: bool, group: u32, unarmed_group: u32) -> WeaponClass {
    if weapon == 0 || weapon == UNARMED {
        WeaponClass::Unarmed
    } else if throwable {
        WeaponClass::Throwable
    } else if melee || (group != 0 && group == unarmed_group) {
        WeaponClass::Melee
    } else if gun {
        WeaponClass::Firearm
    } else {
        WeaponClass::Other
    }
}

/// Whether the local player fights hand to hand now: fists or a melee weapon
/// in hand, and the title says they are in melee combat or performing a
/// melee action.
pub fn melee_pose(class: WeaponClass, in_melee_combat: bool, performing: bool) -> bool {
    class.hand_to_hand() && (in_melee_combat || performing)
}

/// After a throw, explosions near the player are looked for this long (ms):
/// a fuse and the flight; after a shot (a launcher), this long.
pub const EXPLOSION_WATCH_THROWN_MS: f64 = 7000.0;
pub const EXPLOSION_WATCH_FIRED_MS: f64 = 3000.0;
/// Explosions are looked for this far around the player or their aim (m).
pub const EXPLOSION_PROBE_M: f32 = 40.0;
/// Two sent explosions are at least this far apart in time (ms).
pub const EXPLOSION_COOLDOWN_MS: f64 = 400.0;
/// An explosion this near (m) one sent or shown this recently (ms) is that one.
pub const EXPLOSION_SAME_M: f32 = 6.0;
pub const EXPLOSION_SAME_MS: f64 = 1500.0;
/// Each axis of the search is halved this many times (80 m to 1.25 m).
pub const LOCATE_LEVELS: u32 = 6;
/// How an explosion from another game is shown: zero damage at close range
/// (real damage arrives via `Impact`), full visual fireball scale (`1.0`) when
/// safely outside close blast radius (`>= SHOWN_SAFE_VFX_DIST_M`), audible,
/// visible (`is_invisible = false`), and a crisp camera shake.
pub const SHOWN_DAMAGE_SCALE: f32 = 0.0;
pub const SHOWN_VFX_SCALE: f32 = 1.0;
pub const SHOWN_SAFE_VFX_DIST_M: f32 = 7.5;
pub const SHOWN_CAM_SHAKE: f32 = 0.65;
/// Explosions from other games farther than this from the local player are not shown (m).
pub const SHOWN_WITHIN_M: f32 = 400.0;
/// At most this many explosions from other games are shown in one tick.
pub const SHOWN_PER_TICK: usize = 4;

/// Picks the `ADD_EXPLOSION` size/damage scale for a relayed visual explosion:
/// full `1.0` fireball scale when `>= SHOWN_SAFE_VFX_DIST_M` from the local
/// player (so `0.0` is not clamped to 0.01 invisible scale), else `0.0` at
/// point-blank range so real player damage stays controlled via `Impact`.
pub fn shown_explosion_scale(dist_m: Option<f32>) -> f32 {
    if dist_m.is_none_or(|d| d >= SHOWN_SAFE_VFX_DIST_M) {
        SHOWN_VFX_SCALE
    } else {
        SHOWN_DAMAGE_SCALE
    }
}

/// Minimum cooldown between consecutive `TASK_MELEE` swings on a stand-in (ms).
pub const MELEE_COOLDOWN_MS: f64 = 650.0;
/// Base hold duration for a full punch + follow-through after triggering `TASK_MELEE` (ms).
pub const MELEE_HOLD_MS: f64 = 1_250.0;
/// Minimum visible swing time (ms) before early release if the remote player already stopped
/// swinging and resumed walking/running (prevents post-punch movement lag).
pub const MELEE_MIN_HOLD_MS: f64 = 520.0;
/// Maximum hold cap while `IS_PED_PERFORMING_MELEE_ACTION` remains active (ms).
pub const MELEE_MAX_HOLD_MS: f64 = 1_800.0;
/// Window after a `pflag::MELEE` rising edge during which an unconfirmed `TASK_MELEE` may retry once (ms).
pub const MELEE_RETRY_WINDOW_MS: f64 = 450.0;
/// Interval before retrying an unconfirmed `TASK_MELEE` (ms): long enough that an air/prop
/// swing finishes blending in without being cancelled and restarted from frame 0.
pub const MELEE_RETRY_EVERY_MS: f64 = 260.0;
/// Maximum distance (m) between stand-in and target to play `TASK_MELEE`.
pub const MELEE_PLAY_RANGE_M: f32 = 6.0;
/// Relationship group (`CRIMINAL`) assigned to stand-ins so melee lock-on works reliably
/// while `SET_ENTITY_CAN_BE_DAMAGED_BY_RELATIONSHIP_GROUP(me, false, ...)` blocks raw AI damage.
pub const STAND_IN_REL_GROUP_CRIMINAL: u32 = 0xB94F_C338;
/// Maximum distance (m) within which an on-foot stand-in temporarily uses
/// [`STAND_IN_REL_GROUP_CRIMINAL`] for unarmed/melee lock-on; everywhere else
/// stand-ins share the local player's friendly relationship group to prevent carjacking.
pub const HOSTILE_MELEE_REL_RANGE_M: f32 = 7.0;

/// Whether a stand-in should temporarily use [`STAND_IN_REL_GROUP_CRIMINAL`] instead
/// of the local player's friendly relationship group: ONLY when combat is active,
/// BOTH the local player and stand-in are strictly on foot (never in, boarding, or
/// standing on a vehicle, and not downed), within `7.0 m`, the local player holds
/// fists or a melee weapon, AND a hand-to-hand fight is actually on (`engaged`: the
/// local player swung or is in melee combat lately, or this stand-in's player swings).
/// Merely walking past a teammate with empty hands never turns them hostile.
pub fn want_hostile_melee_rel_group(
    combat_on: bool,
    me_on_foot: bool,
    stand_in_on_foot: bool,
    dist_m: Option<f32>,
    my_class: WeaponClass,
    engaged: bool,
) -> bool {
    combat_on
        && engaged
        && me_on_foot
        && stand_in_on_foot
        && dist_m.is_some_and(|d| d.is_finite() && d <= HOSTILE_MELEE_REL_RANGE_M)
        && matches!(my_class, WeaponClass::Unarmed | WeaponClass::Melee)
}

/// Combat attributes switched OFF on every stand-in so the title's own ped AI never
/// acts for it: `17` always flee, `46` always fight, `5` fight armed peds when
/// unarmed (the "disarm a player who draws a gun" reflex), `0` use cover, `13` aggressive.
pub const STAND_IN_COMBAT_ATTRS_OFF: [i32; 5] = [17, 46, 5, 0, 13];
/// `CPED_CONFIG_FLAG_DontDragMeOutCar` (`3`, verified in build `1.0.2.1` at `+0x167_d3f1`
/// `CanPedJackTarget`, `+0x14e_0784`, `+0x14e_1b30`, `+0xa3_bc8e`): managed dynamically by
/// [`crate::vehicle::PassengerBoardGuard`] — `false` while the local player is idle on foot
/// (so tapping Enter initiates frame-0 entry detection) and `true` the instant passenger
/// boarding starts through the entire shared ride (blocking both external jacking and the
/// 3.17 s `CTaskInVehicleSeatShuffle` jack loop).
pub const STAND_IN_NO_JACK_FLAG: i32 = 3;
/// Static ped config flags held on every stand-in: `294` no shocking events, `208` no
/// explosion reactions (both on), and `128` can be agitated (off).
pub const STAND_IN_CONFIG_FLAGS: [(i32, bool); 3] = [(294, true), (208, true), (128, false)];
/// How often (ms) every live stand-in's obedience lock is applied again
/// (a resurrect or task clear may reset parts of the title's ped intelligence).
pub const OBEDIENCE_EVERY_MS: f64 = 1_500.0;
/// How often (ms) a stand-in is checked for autonomous fleeing or fighting.
pub const OBEDIENCE_CHECK_MS: f64 = 250.0;
/// Minimum interval (ms) between task clears when stopping autonomous AI combat
/// (prevents spamming `ClearPedTasks` every 250 ms while a melee task winds down).
pub const OBEDIENCE_CLEAR_COOLDOWN_MS: f64 = 1_200.0;
/// Whether a stand-in that is fleeing or in combat on its own must be stopped at once:
/// never while its player swings, aims or fires (that combat is ours), and never while it
/// boards, rides or lies downed (a task clear there would cancel the seat or the body).
pub fn stand_in_disobeys(fleeing: bool, in_combat: bool, ordered_combat: bool, vehicle_busy: bool, downed: bool) -> bool {
    !vehicle_busy && !downed && (fleeing || (in_combat && !ordered_combat))
}

/// Parameter block passed by pointer to `TASK_MELEE` (`0x44c_7610`, 1 cell).
/// Layout verified in build 1.0.2.1: `+0x00` attacker entity, `+0x10` target entity,
/// `+0x24` an explicit melee action-result hash (`u32`; 0 = none: with no target either,
/// the task ends on its first tick without a swing).
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeleeSettings {
    pub bytes: [u8; 0x50],
}

impl MeleeSettings {
    pub fn new(attacker: Entity, target: Entity) -> MeleeSettings {
        let mut bytes = [0u8; 0x50];
        bytes[0x00..0x08].copy_from_slice(&attacker[0].to_le_bytes());
        bytes[0x08..0x10].copy_from_slice(&attacker[1].to_le_bytes());
        bytes[0x10..0x18].copy_from_slice(&target[0].to_le_bytes());
        bytes[0x18..0x20].copy_from_slice(&target[1].to_le_bytes());
        MeleeSettings { bytes }
    }

    /// The block for `attacker` playing the action result `action_hash` at once, at `target`
    /// (`[0, 0]`: the air), whatever `target` is (a person, a hanging bag, nothing).
    pub fn with_action(attacker: Entity, target: Entity, action_hash: u32) -> MeleeSettings {
        let mut settings = MeleeSettings::new(attacker, target);
        settings.bytes[0x24..0x28].copy_from_slice(&action_hash.to_le_bytes());
        settings
    }

    /// The explicit action-result hash at `+0x24` (0: none).
    pub fn action_hash(&self) -> u32 {
        u32::from_le_bytes([self.bytes[0x24], self.bytes[0x25], self.bytes[0x26], self.bytes[0x27]])
    }
}

/// The action hash a stand-in's swing plays: the sender's live hash, else the last one seen
/// swinging here, else the title's first default human swing that `valid` (a lookup in the
/// title's action table) accepts; 0 when none does (never a random table entry, which could
/// be a takedown or an animal attack).
pub fn pick_melee_action(preferred: u32, last_seen: u32, defaults: &[u32], mut valid: impl FnMut(u32) -> bool) -> u32 {
    [preferred, last_seen].into_iter().chain(defaults.iter().copied()).filter(|h| *h != 0).find(|h| valid(*h)).unwrap_or(0)
}

/// Whether a swing at a person should still play the plain homing melee (no explicit action):
/// a close, moving person is better met by the title's own facing and reach.
pub fn melee_homes_on_person(distance_m: f32) -> bool {
    distance_m.is_finite() && distance_m <= MELEE_HOMING_RANGE_M
}

/// Within this distance (m) a swing at a person keeps the title's own homing melee.
pub const MELEE_HOMING_RANGE_M: f32 = 1.75;

/// Holds the local player's melee action hash for the whole swing: the hash read on a
/// frame where the action-result task is between moves (0) never blanks the one sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MeleeActionLatch {
    last: u32,
}

impl MeleeActionLatch {
    /// The hash to send this frame (`melee`: `pflag::MELEE` is set; `read`: the live hash, 0 none).
    pub fn step(&mut self, melee: bool, read: u32) -> u32 {
        if !melee {
            self.last = 0;
        } else if read != 0 {
            self.last = read;
        }
        self.last
    }
}

/// A remote player's swing is shown while their stand-in is this near the local
/// player (m): anyone who can see it, whoever (or whatever) it is aimed at.
pub const MELEE_SPECTATOR_RANGE_M: f32 = 120.0;
/// A swing's target is picked within this reach of the stand-in (m) ...
pub const MELEE_CONE_RANGE_M: f32 = 2.6;
/// ... inside this half-angle around the way it faces (degrees) ...
pub const MELEE_CONE_HALF_ANGLE_DEG: f32 = 70.0;
/// ... and within this height of it (m; a hanging bag's origin sits high).
pub const MELEE_CONE_DZ_M: f32 = 3.1;
/// Nearer than this (m), an object is taken for something the stand-in itself carries.
pub const MELEE_PROP_MIN_M: f32 = 0.5;
/// The world object (a punching bag, a prop) is looked for this far ahead of the stand-in (m),
/// this high above its feet (m), within this radius (m).
pub const MELEE_PROP_PROBE_AHEAD_M: f32 = 1.1;
pub const MELEE_PROP_PROBE_Z_M: f32 = 0.95;
pub const MELEE_PROP_PROBE_RADIUS_M: f32 = 2.4;
/// The local player counts as fighting hand to hand this long after their last swing or melee combat (ms).
pub const MELEE_ENGAGED_HOLD_MS: f64 = 5_000.0;

/// The way a ped with `heading` (radians, 0 north, counter-clockwise) faces, on the ground.
pub fn facing(heading: f32) -> [f32; 2] {
    [-heading.sin(), heading.cos()]
}

/// Whether `target` is within [`MELEE_CONE_RANGE_M`] of `here` and inside the
/// forward cone of `heading` (and not on top of the stand-in itself).
pub fn in_melee_cone(here: Vec3, heading: f32, target: Vec3, min_m: f32) -> bool {
    if !target.iter().chain(here.iter()).all(|c| c.is_finite()) || !heading.is_finite() {
        return false;
    }
    let (dx, dy) = (target[0] - here[0], target[1] - here[1]);
    let d = dx.hypot(dy);
    if d > MELEE_CONE_RANGE_M || d < min_m || (target[2] - here[2]).abs() > MELEE_CONE_DZ_M {
        return false;
    }
    if d <= 1e-3 {
        return true;
    }
    let f = facing(heading);
    let cos = (dx * f[0] + dy * f[1]) / d;
    cos >= MELEE_CONE_HALF_ANGLE_DEG.to_radians().cos()
}

/// Ranking score for candidate world props inside the melee cone (lower is better).
/// Uses horizontal distance plus a forward-alignment penalty so a hanging punching bag
/// straight ahead (whose origin sits ~1.5–2.0 m high) beats off-axis floor props.
pub fn melee_prop_score(here: Vec3, heading: f32, target: Vec3) -> f32 {
    if !target.iter().chain(here.iter()).all(|c| c.is_finite()) || !heading.is_finite() {
        return f32::INFINITY;
    }
    let (dx, dy) = (target[0] - here[0], target[1] - here[1]);
    let d = dx.hypot(dy);
    if d <= 1e-3 {
        return 0.0;
    }
    let f = facing(heading);
    let cos = ((dx * f[0] + dy * f[1]) / d).clamp(-1.0, 1.0);
    d + 1.25 * (1.0 - cos)
}

/// Where a world object in front of the stand-in is looked for (`GET_CLOSEST_OBJECT_OF_TYPE`).
pub fn melee_prop_probe(here: Vec3, heading: f32) -> Vec3 {
    let f = facing(heading);
    [here[0] + f[0] * MELEE_PROP_PROBE_AHEAD_M, here[1] + f[1] * MELEE_PROP_PROBE_AHEAD_M, here[2] + MELEE_PROP_PROBE_Z_M]
}

/// `GET_CLOSEST_OBJECT_OF_TYPE(probe, radius, any model, 0, false)`: six cells.
pub fn closest_object_args(probe: Vec3) -> Args {
    Args::new().vector(probe).float(MELEE_PROP_PROBE_RADIUS_M).cell(0).cell(0).flag(false)
}

/// What a stand-in's swing is aimed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeleePick {
    /// The local player, right in front of it.
    Player,
    /// Another person (a passer-by, another teammate's stand-in).
    Ped(Entity),
    /// A world object: a punching bag, a prop.
    Prop(Entity),
    /// Nothing: an untargeted swing the way it faces (shadowboxing).
    Air,
}

impl MeleePick {
    /// The `TASK_MELEE` target entity (`[0, 0]` for an air swing).
    pub fn entity(self, me: Entity) -> Entity {
        match self {
            MeleePick::Player => me,
            MeleePick::Ped(e) | MeleePick::Prop(e) => e,
            MeleePick::Air => [0, 0],
        }
    }
}

/// The target of a swing by a stand-in at `here` facing `heading`, inside its
/// forward cone: the local player first, else the nearest other person, else a
/// world object (`prop()`, asked only when no person is there), else the air.
/// The local player is never picked from behind or from afar: a swing at a
/// punching bag or at a passer-by stays theirs.
pub fn pick_melee_target(
    here: Vec3,
    heading: f32,
    me: Option<Vec3>,
    peds: &[(Entity, Vec3)],
    prop: impl FnOnce() -> Option<(Entity, Vec3)>,
) -> MeleePick {
    if me.is_some_and(|m| in_melee_cone(here, heading, m, 0.0)) {
        return MeleePick::Player;
    }
    let nearest = peds
        .iter()
        .filter(|(e, p)| *e != [0, 0] && in_melee_cone(here, heading, *p, 0.0))
        .min_by(|a, b| far(here, a.1).total_cmp(&far(here, b.1)));
    if let Some((e, _)) = nearest {
        return MeleePick::Ped(*e);
    }
    match prop() {
        Some((e, p)) if e != [0, 0] && in_melee_cone(here, heading, p, MELEE_PROP_MIN_M) => MeleePick::Prop(e),
        _ => MeleePick::Air,
    }
}

/// Minimum interval (ms) before a distinct `action_hash` combo move re-triggers `TASK_MELEE`
/// while `pflag::MELEE` stays continuously set (e.g. rapid punching-bag combos).
pub const MELEE_COMBO_COOLDOWN_MS: f64 = 280.0;
/// Unconfirmed attempt index after which a prop/bag-bound swing falls back to an untargeted
/// verified default human punch (`DEFAULT_HUMAN_MELEE_ACTIONS`) so punching bags always play visible hits.
pub const MELEE_FALLBACK_AFTER_ATTEMPTS: u8 = 1;

/// Per-tick melee swing actions returned by [`MeleeSwingWatch::step_swing`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MeleeSwingStep {
    /// Call `CLEAR_PED_TASKS` once before the initial `TASK_MELEE` attempt.
    pub clear_first: bool,
    /// Issue `TASK_MELEE` (initial attempt or ~60 ms retry within `MELEE_RETRY_WINDOW_MS`).
    pub issue_task: bool,
    /// Hold walk / stand-still orders so the full 1250..1800 ms punch animation finishes.
    pub hold_walk: bool,
    /// Gently clear lingering AI combat (`IsPedInCombat`) once when the swing hold ends.
    pub clear_lingering_combat: bool,
    /// Initial prop/bag-bound `TASK_MELEE` did not confirm: retry untargeted with a verified
    /// action hash so air swings and punching bags always reach native `0x08b`.
    pub use_fallback_untargeted: bool,
    /// Monotonic swing counter used to cycle left/right/hook default punches cleanly.
    pub combo_index: u8,
    /// True when this step started from a distinct combo `action_hash` change while already
    /// in melee (allowing clean `SetPedMeleeAction` chaining onto active `CTaskMelee`).
    pub is_combo_reentry: bool,
}

/// Pure melee dispatch decision for one stand-in swing attempt (verified against build `1.0.2.1`
/// `TaskMelee` `0x44c_7610` and `SetPedMeleeAction` `0x4bd_9c20`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeleeDispatchPlan {
    /// Target passed to `MeleeSettings` (`[0, 0]` for untargeted air swings and untargeted fallbacks).
    pub target: Entity,
    /// Verified action-result hash (`0` only for hostile close-range person homing).
    pub action: u32,
    /// Snap heading immediately before issuing an explicit-action swing.
    pub snap_heading: bool,
    /// Try `SetPedMeleeAction(ped, action)` first to chain cleanly onto an active `CTaskMelee` (`0x089`).
    pub try_chain_native: bool,
    /// Call `ClearPedTasks` before falling back to `TaskMelee` (skipped if chaining succeeds).
    pub clear_before_task: bool,
}

/// Decides target, action hash, heading snap, and `SetPedMeleeAction` chaining for one swing.
///
/// Always prefers the sender's resolved live melee action hash (`resolved_live_action`) even on
/// untargeted/air swings (build `1.0.2.1` logs proved hardcoded defaults alone fail to enter
/// `0x08b`, whereas live resolved hashes confirm in ~48 ms). Chains onto an active `CTaskMelee`
/// on retries AND combo re-entries before tearing down with `ClearPedTasks` + `TaskMelee`.
#[allow(clippy::too_many_arguments)]
pub fn plan_melee_dispatch(
    raw_target: Entity,
    is_person: bool,
    person_dist_m: f32,
    hostile_ready: bool,
    resolved_live_action: u32,
    fallback_default: u32,
    in_melee_combat: bool,
    clear_first: bool,
    is_combo_reentry: bool,
    use_fallback_untargeted: bool,
    native_strike_active: bool,
) -> MeleeDispatchPlan {
    let pick_explicit = |prefer_live: bool| -> u32 {
        if prefer_live && resolved_live_action != 0 {
            resolved_live_action
        } else if fallback_default != 0 {
            fallback_default
        } else {
            resolved_live_action
        }
    };

    let (target, action, snap_heading) = if use_fallback_untargeted {
        // Untargeted fallback actually clears target to `[0, 0]` and keeps a verified live action
        // hash when `raw_target` was targeted (switching target first before discarding a live hash).
        let prefer_live = raw_target != [0, 0] && resolved_live_action != 0;
        ([0, 0], pick_explicit(prefer_live), true)
    } else if is_person {
        let a = if hostile_ready && melee_homes_on_person(person_dist_m) {
            0
        } else {
            pick_explicit(true)
        };
        (raw_target, a, a != 0)
    } else {
        // Air swings (`raw_target == [0, 0]`) and prop/bag swings BOTH preserve the sender's
        // verified live action hash instead of discarding it for a hardcoded default.
        (raw_target, pick_explicit(true), true)
    };

    let try_chain_native = in_melee_combat
        && action != 0
        && !native_strike_active
        && (!clear_first || is_combo_reentry);
    let clear_before_task = clear_first && !native_strike_active;

    MeleeDispatchPlan { target, action, snap_heading, try_chain_native, clear_before_task }
}

/// Pure rising-edge + combo-hash detector, ~60 ms retry queue, and 1250..1800 ms hold timer
/// for stand-in melee playback (including punching-bag combos).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeleeSwingWatch {
    was_melee: bool,
    active: bool,
    confirmed: bool,
    last_action_hash: u32,
    last_instance_id: u16,
    attempt_count: u8,
    combo_index: u8,
    last_swing_ms: f64,
    last_attempt_ms: f64,
    retry_until_ms: f64,
    hold_until_ms: f64,
    max_hold_until_ms: f64,
}

impl Default for MeleeSwingWatch {
    fn default() -> MeleeSwingWatch {
        MeleeSwingWatch {
            was_melee: false,
            active: false,
            confirmed: false,
            last_action_hash: 0,
            last_instance_id: 0,
            attempt_count: 0,
            combo_index: 0,
            last_swing_ms: f64::MIN,
            last_attempt_ms: f64::MIN,
            retry_until_ms: f64::MIN,
            hold_until_ms: f64::MIN,
            max_hold_until_ms: f64::MIN,
        }
    }
}

impl MeleeSwingWatch {
    pub fn reset(&mut self) {
        *self = MeleeSwingWatch::default();
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Whether the current swing has been confirmed playing by the engine (`IsPedPerformingMeleeAction`
    /// or `IsPedInMeleeCombat` or live action hash).
    pub fn is_confirmed(&self) -> bool {
        self.confirmed
    }

    /// Full state-machine step with motion-aware early release when the remote player resumes walking.
    #[allow(clippy::too_many_arguments)]
    pub fn step_swing_with_motion(
        &mut self,
        melee_flag: bool,
        action_hash: u32,
        in_range: bool,
        performing_melee: bool,
        in_melee_combat: bool,
        in_combat: bool,
        remote_moving: bool,
        now: f64,
    ) -> MeleeSwingStep {
        self.step_swing_layered(
            melee_flag,
            action_hash,
            None,
            false,
            in_range,
            performing_melee,
            in_melee_combat,
            in_combat,
            remote_moving,
            now,
        )
    }

    /// Option B / layered melee state-machine step: accepts an explicit reconciler trigger
    /// `directive_trigger: Option<(instance_id, action_hash)>` (allowing back-to-back swings with
    /// the SAME action hash and brief swings recovered from `recent_edges` to fire cleanly with zero
    /// duplicates) and `directive_cancel` (releasing stale holds cleanly on bounded expiry).
    #[allow(clippy::too_many_arguments)]
    pub fn step_swing_layered(
        &mut self,
        melee_flag: bool,
        action_hash: u32,
        directive_trigger: Option<(u16, u32)>,
        directive_cancel: bool,
        in_range: bool,
        performing_melee: bool,
        in_melee_combat: bool,
        in_combat: bool,
        remote_moving: bool,
        now: f64,
    ) -> MeleeSwingStep {
        let rose = melee_flag && !self.was_melee;
        let effective_hash = directive_trigger.map(|(_, h)| h).filter(|&h| h != 0).unwrap_or(action_hash);
        let new_instance = directive_trigger.is_some_and(|(id, _)| id != 0 && id != self.last_instance_id);
        let combo_changed = melee_flag
            && self.was_melee
            && effective_hash != 0
            && effective_hash != self.last_action_hash
            && now - self.last_swing_ms >= MELEE_COMBO_COOLDOWN_MS;
        let instance_reentry = new_instance && (self.active || self.was_melee);
        self.was_melee = melee_flag || new_instance;
        if !melee_flag && !new_instance {
            self.last_action_hash = 0;
        }

        let start_fresh = (rose && now - self.last_swing_ms >= MELEE_COOLDOWN_MS)
            || combo_changed
            || (new_instance && now - self.last_swing_ms >= MELEE_COMBO_COOLDOWN_MS);
        if start_fresh && in_range {
            let is_reentry = combo_changed || instance_reentry;
            self.active = true;
            self.confirmed = false;
            self.last_action_hash = effective_hash;
            if let Some((id, _)) = directive_trigger
                && id != 0
            {
                self.last_instance_id = id;
            }
            self.attempt_count = 1;
            self.combo_index = self.combo_index.wrapping_add(1);
            self.last_swing_ms = now;
            self.last_attempt_ms = now;
            self.retry_until_ms = now + MELEE_RETRY_WINDOW_MS;
            self.hold_until_ms = now + MELEE_HOLD_MS;
            self.max_hold_until_ms = now + MELEE_MAX_HOLD_MS;
            return MeleeSwingStep {
                clear_first: true,
                issue_task: true,
                hold_walk: true,
                clear_lingering_combat: false,
                use_fallback_untargeted: false,
                combo_index: self.combo_index,
                is_combo_reentry: is_reentry,
            };
        }

        if !self.active {
            return MeleeSwingStep::default();
        }

        // Confirm only when an actual melee strike action (`0x08b` / `IsPedPerformingMeleeAction`)
        // is playing — bare `in_melee_combat` (`0x089` boxing guard) means the ped entered stance
        // without throwing a punch, so the untargeted fallback retry must stay enabled.
        if performing_melee {
            self.confirmed = true;
        }

        let cancelled_expired = directive_cancel && !performing_melee;
        let early_release = remote_moving
            && !melee_flag
            && !performing_melee
            && now - self.last_swing_ms >= MELEE_MIN_HOLD_MS;
        let still_holding = !cancelled_expired
            && !early_release
            && (now < self.hold_until_ms || (performing_melee && now < self.max_hold_until_ms));
        if still_holding {
            let mut issue_task = false;
            let mut use_fallback_untargeted = false;
            if !self.confirmed
                && in_range
                && now <= self.retry_until_ms
                && now - self.last_attempt_ms >= MELEE_RETRY_EVERY_MS
            {
                self.last_attempt_ms = now;
                self.attempt_count = self.attempt_count.saturating_add(1);
                issue_task = true;
                use_fallback_untargeted = self.attempt_count > MELEE_FALLBACK_AFTER_ATTEMPTS;
            }
            return MeleeSwingStep {
                clear_first: false,
                issue_task,
                hold_walk: true,
                clear_lingering_combat: false,
                use_fallback_untargeted,
                combo_index: self.combo_index,
                is_combo_reentry: false,
            };
        }

        self.active = false;
        self.confirmed = false;
        self.attempt_count = 0;
        self.retry_until_ms = f64::MIN;
        self.hold_until_ms = f64::MIN;
        self.max_hold_until_ms = f64::MIN;
        MeleeSwingStep {
            clear_first: false,
            issue_task: false,
            hold_walk: false,
            clear_lingering_combat: in_combat || in_melee_combat || performing_melee,
            use_fallback_untargeted: false,
            combo_index: self.combo_index,
            is_combo_reentry: false,
        }
    }

    /// Backwards-compatible wrapper with `remote_moving = false`.
    #[allow(clippy::too_many_arguments)]
    pub fn step_swing_with_action(
        &mut self,
        melee_flag: bool,
        action_hash: u32,
        in_range: bool,
        performing_melee: bool,
        in_melee_combat: bool,
        in_combat: bool,
        now: f64,
    ) -> MeleeSwingStep {
        self.step_swing_with_motion(melee_flag, action_hash, in_range, performing_melee, in_melee_combat, in_combat, false, now)
    }

    /// Backwards-compatible wrapper with `action_hash = 0`.
    pub fn step_swing(
        &mut self,
        melee_flag: bool,
        in_range: bool,
        performing_melee: bool,
        in_melee_combat: bool,
        in_combat: bool,
        now: f64,
    ) -> MeleeSwingStep {
        self.step_swing_with_action(melee_flag, 0, in_range, performing_melee, in_melee_combat, in_combat, now)
    }

    /// Returns `true` on the tick a fresh melee swing should fire.
    pub fn step(&mut self, melee_flag: bool, now: f64) -> bool {
        self.step_swing(melee_flag, true, false, false, false, now).clear_first
    }

    /// Whether a melee swing animation is currently playing (hold walk/stand tasks).
    pub fn holding(&self, now: f64) -> bool {
        self.active && now < self.hold_until_ms
    }
}

/// Watches for the explosions the local player causes, and tells apart the
/// ones already sent or shown (never sent twice, never echoed back).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExplosionWatch {
    armed_until: f64,
    sent_ms: Option<f64>,
    /// Explosions sent or shown lately: (where, when).
    known: Vec<(Vec3, f64)>,
}

impl ExplosionWatch {
    /// The local player threw or fired `class` at `now`.
    pub fn arm(&mut self, class: WeaponClass, now: f64) {
        let until = match class {
            WeaponClass::Throwable => now + EXPLOSION_WATCH_THROWN_MS,
            WeaponClass::Firearm => now + EXPLOSION_WATCH_FIRED_MS,
            _ => return,
        };
        self.armed_until = self.armed_until.max(until);
    }

    /// Whether explosions are looked for now (and the cooldown is over).
    pub fn watching(&self, now: f64) -> bool {
        now < self.armed_until && self.sent_ms.is_none_or(|t| now - t >= EXPLOSION_COOLDOWN_MS)
    }

    /// An explosion from another game was shown at `at`: if the local game
    /// sees it, it is not this player's.
    pub fn shown(&mut self, at: Vec3, now: f64) {
        self.forget_old(now);
        self.known.push((at, now));
    }

    /// An explosion was found at `at`: whether it is a new one to send.
    pub fn found(&mut self, at: Vec3, now: f64) -> bool {
        self.forget_old(now);
        if !self.watching(now) || self.known.iter().any(|(p, _)| far(*p, at) <= EXPLOSION_SAME_M) {
            return false;
        }
        self.sent_ms = Some(now);
        self.known.push((at, now));
        true
    }

    fn forget_old(&mut self, now: f64) {
        self.known.retain(|(_, t)| now - t < EXPLOSION_SAME_MS);
    }
}

/// The radius of the spheres used as half-spaces by [`locate_explosion`] (m):
/// within 40 m of the centre their surface strays from the plane by under
/// 0.2 m.
pub const HALF_SPACE_M: f32 = 8000.0;

/// Where an explosion is, from a yes-or-no test (`probe(center, radius)`:
/// is there one within `radius` of `center`), searched within `radius` of
/// `center`. `None` when there is none there. Otherwise each axis in turn
/// is halved `steps` times: a sphere of [`HALF_SPACE_M`] whose surface
/// passes through the middle of what is left stands for "this side of the
/// middle" (the other axes at their best value so far). Six steps from 40 m
/// put it within about half a metre, with 3 · 6 + 1 tests.
pub fn locate_explosion(mut probe: impl FnMut(Vec3, f32) -> bool, center: Vec3, radius: f32, steps: u32) -> Option<Vec3> {
    if !probe(center, radius) {
        return None;
    }
    let mut best = center;
    for axis in 0..3 {
        let (mut lo, mut hi) = (center[axis] - radius, center[axis] + radius);
        for _ in 0..steps {
            let mid = 0.5 * (lo + hi);
            let mut at = best;
            at[axis] = mid + HALF_SPACE_M;
            if probe(at, HALF_SPACE_M) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        best[axis] = 0.5 * (lo + hi);
    }
    Some(best)
}

/// One shown shot every this many ms at most (a repeater's ~8 shots a second).
pub const GUNFIRE_INTERVAL_MS: f64 = 90.0;
/// Shots queued at most (a long burst arrives as a burst, never minutes of it).
pub const MAX_QUEUED_SHOTS: u8 = 12;
/// Maximum wait (ms) for `WeaponSync` to equip a newly drawn firearm before firing queued shots.
pub const GUNFIRE_EQUIP_WAIT_MS: f64 = 750.0;
/// Upper-body aiming/shooting stance hold (ms) after any queued or emitted shot so
/// `TaskStandStill` / `move_on_foot` never snaps the ped's arms down between shots in a burst.
pub const GUNFIRE_POSTURE_HOLD_MS: f64 = 1_600.0;
/// Duration (ms) passed to stationary `TASK_AIM_GUN_AT_COORD` (`0x44c_5010`); refreshed
/// every `AIM_RETASK_MS` (350 ms) so arms stay continuously raised without ever dropping.
pub const AIM_STATIONARY_DURATION_MS: i32 = 1_500;
/// Grace window (ms) after starting an animated weapon draw or holster (`bForceInHand = false`)
/// so the full native draw/holster animation completes smoothly before checking for a forced retry.
pub const DRAW_ANIM_GRACE_MS: f64 = 1_150.0;
/// Shoot rate (`0..=1000`) configured on armed stand-ins via `SET_PED_SHOOT_RATE`.
pub const STAND_IN_SHOOT_RATE: i32 = 100;
/// The firing pattern passed with an aim order (it never fires by itself).
pub const FIRING_PATTERN_BURST: u32 = 0xd6ff_6d61;
/// Single-shot firing pattern (`joaat("FIRING_PATTERN_SINGLE_SHOT")`) for `TASK_SHOOT_WITH_WEAPON`.
pub const FIRING_PATTERN_SINGLE_SHOT: u32 = 0x5d60_e4e0;
/// Muzzle bone JOAAT hash (`joaat("gun_muzzle")`) on weapon entities.
pub const GUN_MUZZLE_BONE: u32 = 0x614c_6a44;
/// `TASK_SHOOT_WITH_WEAPON` mode constants (build `1.0.2.1`, verified in `0x44dbe60`).
pub const SHOOT_MODE_AIM: u32 = 0;
pub const SHOOT_MODE_FIRE: u32 = 1;
/// Duration (ms) of a single native recoil shot via `TASK_SHOOT_WITH_WEAPON(MODE_FIRE)`.
pub const SHOOT_FIRE_TASK_MS: i32 = 300;
/// Hold window (ms) after a native shot before re-asserting continuous aim so recoil finishes cleanly.
pub const SHOOT_FIRE_HOLD_MS: f64 = 400.0;
/// Minimum settle interval (ms) before re-issuing an aim task (never restarts aim-raise intro).
pub const AIM_RETASK_MIN_MS: f64 = 320.0;
/// Keepalive refresh interval (ms) for steady aim tasks.
pub const AIM_RETASK_KEEPALIVE_MS: f64 = 3_000.0;
/// Angular shift (rad, ~4.5 deg) required to retask a stationary `TASK_SHOOT_WITH_WEAPON` aim.
pub const AIM_TURN_RAD_STILL: f32 = 0.08;
/// Angular shift (rad, ~11.5 deg) required to retask a moving `TaskGoToCoordWhileAimingAtCoord`.
pub const AIM_TURN_RAD_MOVING: f32 = 0.20;
/// Destination shift (m) required to retask a moving aim order.
pub const AIM_GO_MOVED_M: f32 = 1.25;
/// The collection and loadout a clone is given to hold the remote player's weapon.
pub const LOADOUT_COLLECTION: u32 = joaat("loadout_cheat_basic_weapons");
pub const LOADOUT: u32 = joaat("loadout");
/// Standard fallback pistol (`0x362c_337e`, verified live in build `1.0.2.1`) from the basic
/// collection when a remote firearm hash cannot be acquired directly, so aiming/shooting never
/// aborts empty-handed.
pub const FALLBACK_PISTOL: u32 = 0x362c_337e;
/// Empty hands (`joaat("weapon_unarmed")` and build `1.0.2.1`'s default unarmed hash).
pub const UNARMED: u32 = joaat("weapon_unarmed");
pub const DEFAULT_UNARMED: u32 = 0x5595_784f;

/// Whether `weapon` is empty hands (`0`, [`UNARMED`], or [`DEFAULT_UNARMED`]).
pub const fn is_unarmed(weapon: u32) -> bool {
    weapon == 0 || weapon == UNARMED || weapon == DEFAULT_UNARMED
}
/// A stand-in aims only this near where it should be (m; farther, it walks first).
pub const AIM_GAP_M: f32 = 10.0;
/// An aim order is given again after this long, or sooner when its points move.
pub const AIM_RETASK_MS: f64 = 350.0;
/// An aim point or destination moved this far is a new order (m).
pub const AIM_MOVED_M: f32 = 0.40;
/// Still (no walking while aiming): slower than this (m/s) and this near (m).
pub const AIM_STILL_SPEED: f32 = 0.3;
pub const AIM_STILL_GAP_M: f32 = 0.6;
/// A hip shot (not aiming) goes this far ahead of the shooter (m).
pub const HIP_FIRE_M: f32 = 30.0;
/// Without the weapon's own entity: shots start this high above the feet (m).
pub const MUZZLE_Z_M: f32 = 1.4;

/// The title's 32-bit name hash (lower case, one-at-a-time).
pub const fn joaat(text: &str) -> u32 {
    let bytes = text.as_bytes();
    let mut h: u32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        h = h.wrapping_add(bytes[i].to_ascii_lowercase() as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
        i += 1;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

/// The point `dist` m along a camera at `pos` with rotation `rot` (radians:
/// pitch, roll, yaw; yaw 0 north, counter-clockwise, as build 1.0.2.1 gives it).
pub fn aim_point_from_cam(pos: Vec3, rot: Vec3, dist: f32) -> Vec3 {
    let (pitch, yaw) = (rot[0], rot[2]);
    let dir = [-yaw.sin() * pitch.cos(), yaw.cos() * pitch.cos(), pitch.sin()];
    [pos[0] + dir[0] * dist, pos[1] + dir[1] * dist, pos[2] + dir[2] * dist]
}

/// Where the local player aims: the target's place unless it is the player
/// themselves, else along the camera; `None` without either.
pub fn local_aim_point(target: Option<Vec3>, me: Vec3, cam: Option<(Vec3, Vec3)>) -> Option<Vec3> {
    let finite = |v: &Vec3| v.iter().all(|c| c.is_finite());
    target
        .filter(finite)
        .filter(|t| far(*t, me) >= AIM_SELF_M)
        .or_else(|| cam.map(|(pos, rot)| aim_point_from_cam(pos, rot, AIM_DIST_M)).filter(finite))
}

/// The local shot counter: one per rising edge of "shooting" (true only
/// around the frame a shot leaves), wrapping.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShotCounter {
    shots: u8,
    was: bool,
}

impl ShotCounter {
    pub fn observe(&mut self, shooting: bool) -> u8 {
        if shooting && !self.was {
            self.shots = self.shots.wrapping_add(1);
        }
        self.was = shooting;
        self.shots
    }

    pub fn shots(&self) -> u8 {
        self.shots
    }
}

/// New shots between two readings of a wrapping counter: a counter that
/// seems to go back (a reordered state) is none.
pub fn new_shots(last: Option<u8>, now: u8) -> u8 {
    match last {
        None => 0,
        Some(l) => {
            let d = now.wrapping_sub(l);
            if d >= 128 { 0 } else { d }
        }
    }
}

/// One stand-in's shots, paced so a burst arrives as a burst, with an equip-wait
/// buffer and a 950 ms post-shot aiming posture hold.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GunfirePacer {
    last: Option<u8>,
    pending: u8,
    next_ms: f64,
    equip_wait_until_ms: f64,
    posture_until_ms: f64,
}

impl Default for GunfirePacer {
    fn default() -> GunfirePacer {
        GunfirePacer {
            last: None,
            pending: 0,
            next_ms: f64::MIN,
            equip_wait_until_ms: f64::MIN,
            posture_until_ms: f64::MIN,
        }
    }
}

impl GunfirePacer {
    /// The remote counter as shown now: its new shots are queued (at most
    /// [`MAX_QUEUED_SHOTS`]). The first reading only sets the start.
    pub fn observe(&mut self, shots: u8) {
        let fresh = new_shots(self.last, shots);
        if self.last.is_none() || fresh > 0 {
            self.last = Some(shots);
        }
        self.pending = self.pending.saturating_add(fresh).min(MAX_QUEUED_SHOTS);
    }

    /// Timestamped observation: queues new shots and arms the 750 ms weapon-equip
    /// wait window plus the 950 ms shooting posture hold whenever fresh shots arrive.
    pub fn observe_at(&mut self, shots: u8, now: f64) {
        let was_pending = self.pending;
        let fresh = new_shots(self.last, shots);
        if self.last.is_none() || fresh > 0 {
            self.last = Some(shots);
        }
        self.pending = self.pending.saturating_add(fresh).min(MAX_QUEUED_SHOTS);
        if fresh > 0 {
            if was_pending == 0 {
                self.equip_wait_until_ms = now + GUNFIRE_EQUIP_WAIT_MS;
            }
            self.posture_until_ms = self.posture_until_ms.max(now + GUNFIRE_POSTURE_HOLD_MS);
        }
    }

    /// Whether one shot is shown now (extends the 950 ms shooting posture hold on fire).
    pub fn tick(&mut self, now: f64) -> bool {
        if self.pending == 0 || now < self.next_ms {
            return false;
        }
        self.pending -= 1;
        self.next_ms = now + GUNFIRE_INTERVAL_MS;
        self.posture_until_ms = self.posture_until_ms.max(now + GUNFIRE_POSTURE_HOLD_MS);
        true
    }

    /// Whether the 750 ms wait for `WeaponSync` to equip the gun has elapsed.
    pub fn equip_wait_expired(&self, now: f64) -> bool {
        now >= self.equip_wait_until_ms
    }

    /// Whether the stand-in should stay in its upper-body aiming/shooting stance
    /// (`pending > 0` or within `GUNFIRE_POSTURE_HOLD_MS` of the last shot).
    pub fn holding_posture(&self, now: f64) -> bool {
        self.pending > 0 || now < self.posture_until_ms
    }

    /// Queued shots are dropped (truly unarmed); the counter stays.
    pub fn clear(&mut self) {
        self.pending = 0;
        self.equip_wait_until_ms = f64::MIN;
        self.posture_until_ms = f64::MIN;
    }

    pub fn pending(&self) -> u8 {
        self.pending
    }
}

/// Where a shot not aimed goes: ahead of the shooter at chest height.
pub fn hip_fire_target(pos: Vec3, heading: f32) -> Vec3 {
    [pos[0] - heading.sin() * HIP_FIRE_M, pos[1] + heading.cos() * HIP_FIRE_M, pos[2] + 1.0]
}

/// Resolves a valid world aim target for stand-in aiming and zero-damage bullets:
/// prefers `aim_at` when finite, non-zero, and at least `1.0 m` from `here`,
/// else `fallback_aim` if valid, else `hip_fire_target(pos, heading)`.
pub fn resolve_aim_target(
    aim_at: Vec3,
    fallback_aim: Option<Vec3>,
    pos: Vec3,
    heading: f32,
    here: Vec3,
) -> Vec3 {
    let valid = |pt: Vec3| {
        pt != [0.0, 0.0, 0.0] && pt.iter().all(|c| c.is_finite()) && far(here, pt) >= 1.0
    };
    if valid(aim_at) {
        return aim_at;
    }
    if let Some(prev) = fallback_aim.filter(|p| valid(*p)) {
        return prev;
    }
    let hip = hip_fire_target(pos, heading);
    if far(here, hip) >= 1.0 { hip } else { hip_fire_target(here, heading) }
}

/// Where a shot starts without the weapon's own entity.
pub fn muzzle_fallback(pos: Vec3) -> Vec3 {
    [pos[0], pos[1], pos[2] + MUZZLE_Z_M]
}

/// `SHOOT_SINGLE_BULLET_BETWEEN_COORDS` at zero damage, audible and seen,
/// at the weapon's own speed: 12 cells.
pub fn shot_args(from: Vec3, to: Vec3, weapon: u32, owner: Entity) -> Args {
    Args::new()
        .vector(from)
        .vector(to)
        .int(0)
        .flag(true)
        .cell(u64::from(weapon))
        .entity(owner)
        .flag(true)
        .float(-1.0)
        .flag(false)
}

/// A shot leaves this far ahead of the weapon's own entity (m): clear of the barrel's collider.
pub const MUZZLE_PUSH_WEAPON_M: f32 = 0.32;
/// A shot from the chest-height fallback leaves this far ahead (m): clear of the shooter's capsule.
pub const MUZZLE_PUSH_BODY_M: f32 = 0.65;
/// A real engine shot (`SET_PED_SHOOTS_AT_COORD`) is only fired when its path passes
/// farther than this from the local player and every other protected ped (m); nearer,
/// the zero-damage tracer is shown instead (real damage arrives as an `Impact`).
pub const SHOT_SAFE_RADIUS_M: f32 = 2.5;
/// A real engine shot is only fired when it ends at least this far from the local player (m):
/// a launcher's round explodes where it lands, and its blast must never reach them for real.
pub const SHOT_REAL_END_MIN_M: f32 = 12.0;
/// The weapon type group of launchers and other heavy weapons: never fired for real.
pub const HEAVY_WEAPON_GROUP: u32 = joaat("group_heavy");

/// Whether a stand-in's shot `from..to` may be fired with its own gun (real bullet, muzzle
/// flash, recoil): only with the local player known (`me`), the path passing farther than
/// [`SHOT_SAFE_RADIUS_M`] from them and from every other guarded ped, and the shot ending
/// at least [`SHOT_REAL_END_MIN_M`] from them. Everything else is the zero-damage tracer.
pub fn real_shot_allowed(from: Vec3, to: Vec3, me: Option<Vec3>, others: &[Vec3]) -> bool {
    let Some(me) = me else { return false };
    let end = far(to, me);
    end.is_finite()
        && end >= SHOT_REAL_END_MIN_M
        && ray_clears_point(from, to, me, SHOT_SAFE_RADIUS_M)
        && others.iter().all(|p| ray_clears_point(from, to, *p, SHOT_SAFE_RADIUS_M))
}

/// After a shot, the local player keeps sending where they aim this long even
/// when firing from the hip (ms), so stand-ins raise the gun for every shot.
pub const HIP_FIRE_AIM_HOLD_MS: f64 = 400.0;

/// `from` pushed `push_m` along the line to `to`, never reaching `to` (stays at
/// least 0.1 m short of it): the bullet starts clear of the shooter's own colliders.
pub fn offset_muzzle_toward(from: Vec3, to: Vec3, push_m: f32) -> Vec3 {
    let d = [to[0] - from[0], to[1] - from[1], to[2] - from[2]];
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    if !len.is_finite() || len <= 1e-4 || !push_m.is_finite() || push_m <= 0.0 {
        return from;
    }
    let push = push_m.min((len - 0.1).max(0.0));
    [from[0] + d[0] / len * push, from[1] + d[1] / len * push, from[2] + d[2] / len * push]
}

/// The shortest distance from `pt` to the segment `from..to`.
pub fn segment_distance(from: Vec3, to: Vec3, pt: Vec3) -> f32 {
    let d = [to[0] - from[0], to[1] - from[1], to[2] - from[2]];
    let w = [pt[0] - from[0], pt[1] - from[1], pt[2] - from[2]];
    let dd = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
    let t = if dd <= 1e-8 { 0.0 } else { ((w[0] * d[0] + w[1] * d[1] + w[2] * d[2]) / dd).clamp(0.0, 1.0) };
    far(pt, [from[0] + d[0] * t, from[1] + d[1] * t, from[2] + d[2] * t])
}

/// Whether the shot `from..to` passes farther than `safe_radius_m` from `pt`
/// (anything not finite never clears: the safe path is taken).
pub fn ray_clears_point(from: Vec3, to: Vec3, pt: Vec3, safe_radius_m: f32) -> bool {
    let d = segment_distance(from, to, pt);
    d.is_finite() && d > safe_radius_m
}

/// `SHOOT_SINGLE_BULLET_BETWEEN_COORDS_IGNORE_ENTITY` at zero damage, audible,
/// visible (a tracer), at the weapon's own speed, never striking `ignore` (the
/// shooter itself): 16 cells (title+0x3E843B0).
pub fn shot_ignore_args(from: Vec3, to: Vec3, weapon: u32, owner: Entity, ignore: Entity) -> Args {
    Args::new()
        .vector(from)
        .vector(to)
        .int(0)
        .flag(true)
        .cell(u64::from(weapon))
        .entity(owner)
        .flag(true)
        .float(-1.0)
        .flag(false)
        .entity(ignore)
        .entity([0, 0])
}

/// Whether the local player's aim point is sent now: while aiming, or while
/// shooting a gun from the hip and for [`HIP_FIRE_AIM_HOLD_MS`] after the last shot.
pub fn sends_aim(aiming: bool, holding_gun: bool, shooting: bool, since_last_shot_ms: f64) -> bool {
    aiming || (holding_gun && (shooting || (0.0..HIP_FIRE_AIM_HOLD_MS).contains(&since_last_shot_ms)))
}

/// An aim order for a stand-in: walk to `go_to` (or stay) aiming at `aim_at`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AimOrder {
    pub go_to: Vec3,
    pub aim_at: Vec3,
    /// 0 standing, 1 walking, 2 running.
    pub blend: f32,
    pub still: bool,
}

/// Anchor offset (m) placed ahead of a stationary aiming stand-in (`blend = 0.0`) so
/// `TASK_GO_TO_COORD_WHILE_AIMING_AT_COORD`'s `0.2 m` stop radius is never already satisfied
/// on tick 1 (keeps arms continuously raised while planted in place).
pub const AIM_STILL_ANCHOR_M: f32 = 0.55;

/// The order for a stand-in at `here` mirroring a player at `pos` moving at
/// `vel` who aims at `aim_at`; `None` when it should not aim (too far behind,
/// or the point is on the stand-in itself).
pub fn aim_order(pos: Vec3, vel: Vec3, aim_at: Vec3, here: Vec3) -> Option<AimOrder> {
    let gap = far(here, pos);
    if gap > AIM_GAP_M || far(here, aim_at) < 1.0 || !aim_at.iter().all(|c| c.is_finite()) {
        return None;
    }
    let speed = (vel[0] * vel[0] + vel[1] * vel[1]).sqrt();
    let still = speed < AIM_STILL_SPEED && gap < AIM_STILL_GAP_M;
    if still {
        // Place `go_to` slightly ahead along the aim direction while keeping `blend = 0.0`:
        // the ped stays planted in place (zero walk speed) and `CTaskGoToPointAiming` never
        // self-terminates on frame 1 from already being within its 0.2 m arrival radius.
        let dx = aim_at[0] - here[0];
        let dy = aim_at[1] - here[1];
        let d_xy = dx.hypot(dy);
        let go_to = if d_xy > 1e-3 {
            [here[0] + (dx / d_xy) * AIM_STILL_ANCHOR_M, here[1] + (dy / d_xy) * AIM_STILL_ANCHOR_M, here[2]]
        } else {
            [here[0], here[1] + AIM_STILL_ANCHOR_M, here[2]]
        };
        return Some(AimOrder { go_to, aim_at, blend: 0.0, still });
    }
    // As the walk does: to a little ahead of them, walking or jogging (nobody sprints aiming).
    let go_to = [pos[0] + vel[0] * 0.5, pos[1] + vel[1] * 0.5, pos[2]];
    Some(AimOrder { go_to, aim_at, blend: if speed > 2.2 { 2.0 } else { 1.0 }, still })
}

/// Builds the verified `0x68`-byte parameter block (`14` 8-byte cells) for build `1.0.2.1`
/// `TASK_SHOOT_WITH_WEAPON(ped, &params)` (`0xD675188DF7556A17`, handler `0x44c8cf0`).
///
/// `duration_ms` MUST be `-1` (hold indefinitely) or `>= 1` (handler returns silently on `0`).
pub fn shoot_weapon_params(mode: u32, at: Vec3, duration_ms: i32, pattern: u32) -> [u64; 14] {
    let mut b = [0u8; 0x70];
    let put32 = |buf: &mut [u8; 0x70], off: usize, v: u32| buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    put32(&mut b, 0x00, mode);
    let xy = u64::from(at[0].to_bits()) | (u64::from(at[1].to_bits()) << 32);
    b[0x30..0x38].copy_from_slice(&xy.to_le_bytes());
    put32(&mut b, 0x38, at[2].to_bits());
    put32(&mut b, 0x40, duration_ms as u32);
    put32(&mut b, 0x44, pattern);
    if mode == SHOOT_MODE_FIRE {
        b[0x4C] = 1;
        b[0x4D] = 1;
    }
    put32(&mut b, 0x50, 1.0f32.to_bits());
    put32(&mut b, 0x5C, 1);
    let mut cells = [0u64; 14];
    for (i, c) in cells.iter_mut().enumerate() {
        *c = u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
    }
    cells
}

/// Angle (radians) between two 3D aim rays starting from `from`.
pub fn aim_angle_delta(from: Vec3, a: Vec3, b: Vec3) -> f32 {
    let da = [a[0] - from[0], a[1] - from[1], a[2] - from[2]];
    let db = [b[0] - from[0], b[1] - from[1], b[2] - from[2]];
    let la = (da[0] * da[0] + da[1] * da[1] + da[2] * da[2]).sqrt();
    let lb = (db[0] * db[0] + db[1] * db[1] + db[2] * db[2]).sqrt();
    if !la.is_finite() || !lb.is_finite() || la < 0.05 || lb < 0.05 {
        return std::f32::consts::PI;
    }
    let cos = ((da[0] * db[0] + da[1] * db[1] + da[2] * db[2]) / (la * lb)).clamp(-1.0, 1.0);
    cos.acos()
}

/// Angular, anti-twitch retask rule for aiming:
/// - Immediate on first aim or standing <-> moving transition.
/// - Never re-issues faster than [`AIM_RETASK_MIN_MS`] so the aim-raise intro finishes cleanly.
/// - Refreshes on angular turn (`> 4.5 deg` still / `> 11.5 deg` moving), large walk destination
///   shift (`> 1.25 m`), or [`AIM_RETASK_KEEPALIVE_MS`] (3 s) keepalive.
pub fn aim_retask_angular(last: Option<&AimOrder>, next: &AimOrder, here: Vec3, since_ms: f64) -> bool {
    let Some(l) = last else { return true };
    if l.still != next.still {
        return true;
    }
    if since_ms < AIM_RETASK_MIN_MS {
        return false;
    }
    if since_ms >= AIM_RETASK_KEEPALIVE_MS {
        return true;
    }
    let turn_limit = if next.still { AIM_TURN_RAD_STILL } else { AIM_TURN_RAD_MOVING };
    if aim_angle_delta(here, l.aim_at, next.aim_at) > turn_limit {
        return true;
    }
    !next.still && far(l.go_to, next.go_to) > AIM_GO_MOVED_M
}

/// Whether `next` is worth ordering after `last` was ordered `since_ms` ago.
pub fn aim_retask(last: Option<&AimOrder>, next: &AimOrder, since_ms: f64) -> bool {
    match last {
        None => true,
        Some(l) => {
            l.still != next.still
                || far(l.aim_at, next.aim_at) > AIM_MOVED_M
                || since_ms >= AIM_RETASK_MS
                || (!next.still && far(l.go_to, next.go_to) > AIM_MOVED_M)
        }
    }
}

/// `TASK_GO_TO_COORD_WHILE_AIMING_AT_COORD` for `order`: 13 cells (moving aim).
pub fn aim_args(ped: Entity, order: &AimOrder) -> Args {
    Args::new()
        .entity(ped)
        .vector(order.go_to)
        .vector(order.aim_at)
        .float(order.blend)
        .float(0.2)
        .int(0)
        .int(0)
        .cell(u64::from(FIRING_PATTERN_BURST))
        .entity([0, 0])
}

/// `TASK_AIM_GUN_AT_COORD` (`0x44c_5010`) for continuous stationary aiming: 6 cells
/// `(ped: Entity, target: Vec3, duration_ms: i32, flags: u64)`.
pub fn aim_still_args(ped: Entity, aim_at: Vec3) -> Args {
    Args::new()
        .entity(ped)
        .vector(aim_at)
        .int(AIM_STATIONARY_DURATION_MS)
        .cell(0)
}

/// Whether `SET_CURRENT_PED_WEAPON` should skip the draw/holster animation (`bForceInHand`):
/// `true` when aiming or urgent shots are queued (or on a recovery retry `attempt >= 1`) so
/// combat never stalls empty-handed, `false` on relaxed non-aiming draw transitions.
pub const fn equip_force_in_hand(aiming_or_urgent: bool, retry_attempt: u8) -> bool {
    aiming_or_urgent || retry_attempt >= 1
}

/// Whether it is safe to spawn `CTaskGun` (`0xcf`: `TaskAimGunAtCoord`,
/// `TaskGoToCoordWhileAimingAtCoord`, `SetPedShootsAtCoord`) on a stand-in.
///
/// Build `1.0.2.1`'s task snapshot (`+0x41e0a4`) dereferences the ped's live weapon object
/// (`[CPedWeaponManager + slot*8 + 0x88]`) unchecked when `CTaskGun` is active. Right after
/// spawn/teleport, `GET_SELECTED_PED_WEAPON` can already report the gun hash while the 3D
/// weapon entity is still streaming (`GET_CURRENT_PED_WEAPON_ENTITY_INDEX == 0`), causing an
/// instant `0xc0000005` if `CTaskGun` starts early.
pub const fn can_run_gun_task(held_is_gun: bool, weapon_entity_ready: bool, holstered: bool) -> bool {
    held_is_gun && weapon_entity_ready && !holstered
}

/// What to do about a stand-in's weapon this time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeaponStep {
    Nothing,
    /// Give exactly `weapon` with `ammo` rounds (`GIVE_WEAPON_TO_PED`, [`give_weapon_args`]):
    /// only while the current script thread may own entities.
    GiveDirect { weapon: u32, ammo: u32 },
    /// Give the basic loadout collection (script commands only).
    Collection,
    /// Put `weapon` in its hands (and make it visible).
    Equip(u32),
    /// Empty hands.
    Holster,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Weapon {
    Idle,
    Acquiring { weapon: u32, since: f64, direct_sent: bool, collection_sent: bool },
    Equipping { weapon: u32, misses: u8 },
    Equipped { weapon: u32 },
}

/// A wait for a weapon to arrive before the next fallback (ms).
pub const ACQUIRE_MS: f64 = 3000.0;
/// After a direct grant, the loadout collection is also tried this long later
/// when the weapon has still not arrived (ms).
pub const DIRECT_GRACE_MS: f64 = 350.0;
/// Rounds given with a direct grant (the clip is infinite on a stand-in anyway).
pub const GIVE_AMMO: u32 = 250;
/// A weapon held but holstered is drawn again at most this often (ms).
pub const REDRAW_MS: f64 = 1_000.0;
/// Equip tries before a weapon counts as refused.
pub const EQUIP_TRIES: u8 = 4;
/// A refused weapon is not asked for again for this long (ms).
pub const REFUSED_MS: f64 = 30_000.0;

/// `GIVE_WEAPON_TO_PED` as its handler (title+0x4A87F20) reads it: ten cells.
/// `(ped [2], item guid 0 [2], weapon [1], (ammo << 32) | 1 [1], 0 [1], equip_now [1], promise tag 0 [1], promise type 0 [1])`.
/// The low half of cell 5 is the literal-ammo mode (1), the high half the round count;
/// `draw_now` puts the weapon straight into the hand instead of only the inventory.
pub fn give_weapon_args(ped: Entity, weapon: u32, ammo: u32, draw_now: bool) -> Args {
    Args::new()
        .entity(ped)
        .cell(0)
        .cell(0)
        .cell(u64::from(weapon))
        .cell((u64::from(ammo) << 32) | 1)
        .cell(0)
        .cell(u64::from(draw_now))
        .cell(0)
        .cell(0)
}

/// What the title says of a stand-in's weapon this time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WeaponObs {
    /// The remote player's weapon.
    pub want: u32,
    /// The title knows `want` (and it is not empty hands).
    pub valid: bool,
    /// The stand-in has `want`.
    pub has: bool,
    /// What the stand-in holds now.
    pub held: u32,
    /// What it holds is holstered (not in the hand, not drawn).
    pub holstered: bool,
    /// The current script thread may own entities: a direct grant may be asked for now.
    pub can_direct: bool,
}

/// One stand-in's weapon, kept like the remote player's: given (exactly that
/// weapon first, the loadout collection as the fallback), then equipped and
/// drawn, every step checked against what the title says it has.
#[derive(Debug, Clone, PartialEq)]
pub struct WeaponSync {
    state: Weapon,
    /// (weapon, refused until).
    refused: Vec<(u32, f64)>,
    last_draw_ms: f64,
    last_holster_ms: f64,
}

impl Default for WeaponSync {
    fn default() -> WeaponSync {
        WeaponSync { state: Weapon::Idle, refused: Vec::new(), last_draw_ms: f64::MIN, last_holster_ms: f64::MIN }
    }
}

impl WeaponSync {
    /// `want`: the remote player's weapon (`valid`: the title knows it, not
    /// empty hands); `has`: the stand-in has it; `held`: what it holds now.
    /// Never a direct grant (the collection only) and never a redraw.
    pub fn step(&mut self, want: u32, valid: bool, has: bool, held: u32, now: f64) -> WeaponStep {
        self.observe(WeaponObs { want, valid, has, held, holstered: false, can_direct: false }, now)
    }

    /// The full step: a direct grant first (when the thread may own entities), the
    /// collection [`DIRECT_GRACE_MS`] later as the fallback, the weapon equipped the
    /// moment it arrives, and drawn again when it is held but holstered.
    pub fn observe(&mut self, o: WeaponObs, now: f64) -> WeaponStep {
        let WeaponObs { want, valid, has, held, holstered, can_direct } = o;
        self.refused.retain(|(_, until)| *until > now);
        if is_unarmed(want) || !valid {
            let armed = matches!(self.state, Weapon::Equipped { .. } | Weapon::Equipping { .. });
            self.state = Weapon::Idle;
            return if (armed || !is_unarmed(held)) && !is_unarmed(held) && now - self.last_holster_ms >= DRAW_ANIM_GRACE_MS {
                self.last_holster_ms = now;
                WeaponStep::Holster
            } else {
                WeaponStep::Nothing
            };
        }
        if self.refused.iter().any(|(w, _)| *w == want) {
            return WeaponStep::Nothing;
        }
        match self.state {
            Weapon::Equipped { weapon } if weapon == want => {
                if held != want {
                    self.state = Weapon::Equipping { weapon: want, misses: 0 };
                    self.last_draw_ms = now;
                    WeaponStep::Equip(want)
                } else if holstered && now - self.last_draw_ms >= REDRAW_MS {
                    self.last_draw_ms = now;
                    WeaponStep::Equip(want)
                } else {
                    WeaponStep::Nothing
                }
            }
            Weapon::Acquiring { weapon, since, direct_sent, collection_sent } if weapon == want => {
                if has {
                    self.state = Weapon::Equipping { weapon: want, misses: 0 };
                    self.last_draw_ms = now;
                    WeaponStep::Equip(want)
                } else if !direct_sent && can_direct && now - since < ACQUIRE_MS {
                    self.state = Weapon::Acquiring { weapon, since, direct_sent: true, collection_sent };
                    WeaponStep::GiveDirect { weapon: want, ammo: GIVE_AMMO }
                } else if !collection_sent && now - since >= DIRECT_GRACE_MS && now - since < ACQUIRE_MS {
                    self.state = Weapon::Acquiring { weapon, since, direct_sent, collection_sent: true };
                    WeaponStep::Collection
                } else if now - since < ACQUIRE_MS {
                    WeaponStep::Nothing
                } else {
                    self.refuse(want, now);
                    WeaponStep::Nothing
                }
            }
            Weapon::Equipping { weapon, misses } if weapon == want => {
                if held == want {
                    self.state = Weapon::Equipped { weapon: want };
                    if holstered && now - self.last_draw_ms >= REDRAW_MS {
                        self.last_draw_ms = now;
                        return WeaponStep::Equip(want);
                    }
                    WeaponStep::Nothing
                } else if now - self.last_draw_ms < DRAW_ANIM_GRACE_MS {
                    // Let the native draw animation finish before retrying.
                    WeaponStep::Nothing
                } else if misses + 1 >= EQUIP_TRIES {
                    self.refuse(want, now);
                    WeaponStep::Nothing
                } else {
                    self.state = Weapon::Equipping { weapon: want, misses: misses + 1 };
                    self.last_draw_ms = now;
                    WeaponStep::Equip(want)
                }
            }
            _ if has => {
                self.state = Weapon::Equipping { weapon: want, misses: 0 };
                self.last_draw_ms = now;
                WeaponStep::Equip(want)
            }
            _ if can_direct => {
                self.state = Weapon::Acquiring { weapon: want, since: now, direct_sent: true, collection_sent: false };
                WeaponStep::GiveDirect { weapon: want, ammo: GIVE_AMMO }
            }
            _ => {
                // No entity-owning thread now: the collection meanwhile, the direct grant on a later tick.
                self.state = Weapon::Acquiring { weapon: want, since: now, direct_sent: false, collection_sent: true };
                WeaponStep::Collection
            }
        }
    }

    fn refuse(&mut self, weapon: u32, now: f64) {
        self.state = Weapon::Idle;
        self.refused.push((weapon, now + REFUSED_MS));
    }

    /// Whether `weapon` is refused for now.
    pub fn is_refused(&self, weapon: u32) -> bool {
        self.refused.iter().any(|(w, _)| *w == weapon)
    }

    /// The weapon it holds, as far as this knows.
    pub fn equipped(&self) -> Option<u32> {
        match self.state {
            Weapon::Equipped { weapon } => Some(weapon),
            _ => None,
        }
    }

    /// Waiting for a given weapon to arrive (polled quickly so it is equipped at once).
    pub fn is_acquiring(&self) -> bool {
        matches!(self.state, Weapon::Acquiring { .. })
    }

    pub fn is_idle(&self) -> bool {
        matches!(self.state, Weapon::Idle)
    }

    /// Current retry attempt (`0` on the initial animated draw, `>= 1` on forced retries).
    pub fn equip_attempt(&self) -> u8 {
        match self.state {
            Weapon::Equipping { misses, .. } => misses,
            _ => 0,
        }
    }

    pub fn reset(&mut self) {
        *self = WeaponSync::default();
    }
}

// ---- impacts: the damage ----

/// A struck clone's own reaction plays this long before it is steered again (ms).
pub const IMPACT_HOLD_MS: f64 = 600.0;
/// Farther than this from the clone, a hit (not by a vehicle) is a bullet (m).
pub const MELEE_RANGE_M: f32 = 6.0;
/// A clone near the local player reacts to events (its hits play); farther it ignores them (m).
pub const REACT_RANGE_M: f32 = 8.0;

/// How the local player hurt a clone: by the vehicle they drive, by an
/// explosive they threw or fired, from afar (a bullet) or up close (melee).
pub fn impact_kind(by_vehicle: bool, class: WeaponClass, dist: f32) -> coop_proto::ImpactKind {
    use coop_proto::ImpactKind;
    if by_vehicle {
        ImpactKind::Vehicle
    } else if class == WeaponClass::Throwable {
        ImpactKind::Explosion
    } else if dist > MELEE_RANGE_M || class == WeaponClass::Firearm && dist > 2.0 {
        ImpactKind::Bullet
    } else {
        ImpactKind::Melee
    }
}

/// A clone's health buffer: it holds its player's health; what the local
/// player takes off it is counted as an impact and the health is put back.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HitWatch {
    base: Option<i32>,
}

/// What [`HitWatch::observe`] saw this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observed {
    /// Health the local player (or their vehicle) took off (0: none).
    pub damage: u16,
    pub by_vehicle: bool,
    /// Set the clone's health back to this (its player's), then clear its damage record.
    pub restore_to: Option<i32>,
}

impl HitWatch {
    /// `want`: its player's health; `now`: the clone's; `by_me` / `by_my_vehicle`:
    /// whether the title says the local ped / vehicle damaged it.
    pub fn observe(&mut self, want: i32, now: i32, by_me: bool, by_my_vehicle: bool) -> Observed {
        let want = want.max(1);
        let Some(base) = self.base else {
            self.base = Some(want);
            return Observed { damage: 0, by_vehicle: false, restore_to: (now != want).then_some(want) };
        };
        let mut damage = 0u16;
        let by = by_me || by_my_vehicle;
        if now < base && by {
            // Never more than the health it had.
            damage = (base - now.max(0)).clamp(1, i32::from(coop_proto::MAX_IMPACT_DAMAGE)) as u16;
        }
        let restore_to = (now != want).then_some(want);
        self.base = Some(want);
        Observed { damage, by_vehicle: by_my_vehicle && damage > 0, restore_to }
    }

    pub fn reset(&mut self) {
        self.base = None;
    }
}

/// When a clone was last struck here: its reaction plays until [`IMPACT_HOLD_MS`] after.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ImpactHold {
    struck_ms: Option<f64>,
}

impl ImpactHold {
    pub fn struck(&mut self, now: f64) {
        self.struck_ms = Some(now);
    }

    /// Whether steering waits: the hit reaction still plays, or its player is ragdolled.
    pub fn holding(&self, now: f64, ragdoll: bool) -> bool {
        ragdoll || self.struck_ms.is_some_and(|t| now - t < IMPACT_HOLD_MS)
    }
}

/// `APPLY_DAMAGE_TO_PED(ped, amount, bone, source, false, weapon)`: eight
/// cells, the two entities two each (handler title+0x4BD88B0). A weapon of 0 is sent as -1 (the title's
/// default damage type), never as weapon 0.
pub fn apply_damage_args(ped: Entity, amount: u16, bone: i32, source: Option<Entity>, weapon: u32) -> Args {
    let weapon = if weapon == 0 { -1 } else { weapon as i32 };
    let bone = if bone > 0 { bone } else { -1 };
    Args::new().entity(ped).int(i32::from(amount)).int(bone).entity(source.unwrap_or([0, 0])).flag(false).int(weapon)
}

/// Target displacement (m) that triggers an immediate drive-by aim retask.
pub const DRIVEBY_RETARGET_M: f32 = 2.5;
/// Gentle liveness refresh interval (ms) while continuously aiming from a vehicle seat.
pub const DRIVEBY_REFRESH_MS: f64 = 650.0;

/// Action emitted by [`DriveByController::step`] for a seated stand-in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DriveByAction {
    None,
    /// Issue `TASK_VEHICLE_AIM_AT_COORD(ped, target)`.
    Aim(Vec3),
    /// Aiming ended: clear upper-body secondary aim task so the ped returns cleanly to seat posture.
    Stop,
}

/// Deterministic drive-by aim controller preventing 220 ms re-task stutter on stationary
/// targets and cleanly clearing lingering lean-out postures when aiming stops.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DriveByController {
    active: bool,
    last_target: Option<Vec3>,
    last_issue_ms: f64,
}

impl DriveByController {
    pub fn reset(&mut self) {
        *self = DriveByController::default();
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Notes that a native `TASK_VEHICLE_SHOOT_AT_COORD` ran at `target`, advancing the aim
    /// timestamp so `TaskVehicleAimAtCoord` does not fight the firing task on the same tick.
    pub fn note_shot(&mut self, target: Vec3, now_ms: f64) {
        self.active = true;
        self.last_target = Some(target);
        self.last_issue_ms = now_ms;
    }

    pub fn step(&mut self, aiming: bool, target: Vec3, now_ms: f64) -> DriveByAction {
        if !aiming {
            if self.active {
                self.reset();
                return DriveByAction::Stop;
            }
            return DriveByAction::None;
        }
        let target_moved = self.last_target.is_none_or(|prev| far(prev, target) >= DRIVEBY_RETARGET_M);
        let refresh_due = !self.active || now_ms - self.last_issue_ms >= DRIVEBY_REFRESH_MS;
        if target_moved || refresh_due {
            self.active = true;
            self.last_target = Some(target);
            self.last_issue_ms = now_ms;
            DriveByAction::Aim(target)
        } else {
            DriveByAction::None
        }
    }
}

#[cfg(test)]
mod impact_tests {
    use super::*;
    use coop_proto::ImpactKind;

    #[test]
    fn the_health_buffer_counts_only_the_local_players_hits() {
        let mut h = HitWatch::default();
        // First look: its player's health is put on it.
        assert_eq!(h.observe(180, 200, false, false), Observed { damage: 0, by_vehicle: false, restore_to: Some(180) });
        // Hurt by someone else (an NPC, a fall): nothing sent, health restored.
        assert_eq!(h.observe(180, 150, false, false), Observed { damage: 0, by_vehicle: false, restore_to: Some(180) });
        // Hurt by the local player: 40 sent, health restored to its player's.
        assert_eq!(h.observe(180, 140, true, false), Observed { damage: 40, by_vehicle: false, restore_to: Some(180) });
        // Run over: a vehicle impact.
        assert_eq!(h.observe(180, 100, false, true), Observed { damage: 80, by_vehicle: true, restore_to: Some(180) });
        // Its player was hurt for real: the buffer follows, nothing sent.
        assert_eq!(h.observe(120, 180, false, false), Observed { damage: 0, by_vehicle: false, restore_to: Some(120) });
        assert_eq!(h.observe(120, 120, false, false), Observed { damage: 0, by_vehicle: false, restore_to: None });
        // A blow bigger than its health takes all of it, no more.
        let o = h.observe(120, -5000, true, false);
        assert_eq!(o.damage, 120);
    }

    #[test]
    fn impact_kinds_and_the_hold() {
        assert_eq!(impact_kind(true, WeaponClass::Firearm, 2.0), ImpactKind::Vehicle);
        assert_eq!(impact_kind(false, WeaponClass::Throwable, 20.0), ImpactKind::Explosion);
        assert_eq!(impact_kind(false, WeaponClass::Firearm, 30.0), ImpactKind::Bullet);
        assert_eq!(impact_kind(false, WeaponClass::Unarmed, 1.0), ImpactKind::Melee);
        assert_eq!(impact_kind(false, WeaponClass::Melee, 8.0), ImpactKind::Bullet, "beyond reach of a swing");
        let mut hold = ImpactHold::default();
        assert!(!hold.holding(0.0, false));
        assert!(hold.holding(0.0, true), "ragdolled: never steered");
        hold.struck(1_000.0);
        assert!(hold.holding(1_000.0 + IMPACT_HOLD_MS - 1.0, false));
        assert!(!hold.holding(1_000.0 + IMPACT_HOLD_MS, false));
    }

    #[test]
    fn damage_is_applied_with_the_cells_the_handler_reads() {
        let a = apply_damage_args([1, 2], 25, 21030, Some([7, 8]), 0);
        let c = a.cells();
        assert_eq!(c.len(), 8);
        assert_eq!((c[0], c[1]), (1, 2));
        assert_eq!(c[2], 25);
        assert_eq!(c[3], 21030);
        assert_eq!((c[4], c[5]), (7, 8), "the attacker's clone is the inflictor");
        assert_eq!(c[6], 0, "p4 false");
        assert_eq!(c[7], 0xffff_ffff, "weapon 0 goes as the default (-1)");
        let c = apply_damage_args([1, 2], 5, -1, None, 0x1b06_d571).cells().to_vec();
        assert_eq!((c[3], c[4], c[5], c[7]), (0xffff_ffff, 0, 0, 0x1b06_d571));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stand_in_obedience_lock() {
        use super::*;
        // Never flee, never fight on its own, never disarm an armed player.
        for attr in [17, 46, 5] {
            assert!(STAND_IN_COMBAT_ATTRS_OFF.contains(&attr));
        }
        assert!(STAND_IN_CONFIG_FLAGS.contains(&(294, true)));
        assert!(STAND_IN_CONFIG_FLAGS.contains(&(128, false)));
        assert_eq!(STAND_IN_NO_JACK_FLAG, 3);
        assert!(
            !STAND_IN_CONFIG_FLAGS.iter().any(|(f, _)| *f == STAND_IN_NO_JACK_FLAG),
            "Flag 3 is managed dynamically by PassengerBoardGuard so idle Enter still triggers frame-0 detection"
        );
        // Autonomous flee / fight is stopped; ordered combat, boarding and downed bodies are not.
        assert!(stand_in_disobeys(true, false, false, false, false));
        assert!(stand_in_disobeys(false, true, false, false, false));
        assert!(!stand_in_disobeys(false, true, true, false, false));
        assert!(stand_in_disobeys(true, true, true, false, false));
        assert!(!stand_in_disobeys(true, true, false, true, false));
        assert!(!stand_in_disobeys(true, true, false, false, true));
        assert!(!stand_in_disobeys(false, false, false, false, false));
    }

    use super::*;

    #[test]
    fn names_hash_as_the_title_hashes_them() {
        assert_eq!(joaat("adder"), 0xb779_a091);
        assert_eq!(joaat("ADDER"), joaat("adder"), "case is ignored");
        assert_eq!(joaat(""), 0);
        assert_ne!(LOADOUT_COLLECTION, LOADOUT);
        assert_ne!(UNARMED, 0);
    }

    #[test]
    fn the_camera_aim_point_follows_the_radian_rotation() {
        let at = aim_point_from_cam([10.0, 20.0, 5.0], [0.0, 0.0, 0.0], AIM_DIST_M);
        assert!((at[0] - 10.0).abs() < 1e-4 && (at[1] - 70.0).abs() < 1e-4 && (at[2] - 5.0).abs() < 1e-4, "north: {at:?}");
        let west = aim_point_from_cam([0.0; 3], [0.0, 0.0, std::f32::consts::FRAC_PI_2], 10.0);
        assert!((west[0] + 10.0).abs() < 1e-4 && west[1].abs() < 1e-4, "yaw +90 deg turns to -x: {west:?}");
        let up = aim_point_from_cam([0.0; 3], [std::f32::consts::FRAC_PI_6, 0.0, 0.0], 10.0);
        assert!((up[2] - 5.0).abs() < 1e-4 && (up[1] - 8.660_254).abs() < 1e-3, "pitch 30 deg: {up:?}");
        // The distance along the camera is the distance asked for.
        let p = aim_point_from_cam([1.0, 2.0, 3.0], [0.4, 0.0, 2.0], AIM_DIST_M);
        assert!((far(p, [1.0, 2.0, 3.0]) - AIM_DIST_M).abs() < 1e-3);
    }

    #[test]
    fn a_target_on_the_player_falls_back_to_the_camera() {
        let me = [0.0, 0.0, 0.0];
        let cam = Some(([0.0, -3.0, 1.5], [0.0, 0.0, 0.0]));
        assert_eq!(local_aim_point(Some([5.0, 5.0, 0.0]), me, cam), Some([5.0, 5.0, 0.0]));
        let own = local_aim_point(Some([0.5, 0.5, 0.0]), me, cam).expect("camera");
        assert!((own[1] - 47.0).abs() < 1e-3, "{own:?}");
        assert_eq!(local_aim_point(None, me, None), None);
        assert_eq!(local_aim_point(Some([f32::NAN, 0.0, 0.0]), me, None), None);
    }

    #[test]
    fn shots_count_on_rising_edges_and_wrap() {
        let mut c = ShotCounter::default();
        assert_eq!(c.observe(true), 1);
        assert_eq!(c.observe(true), 1, "held: one shot");
        assert_eq!(c.observe(false), 1);
        assert_eq!(c.observe(true), 2);
        let mut c = ShotCounter { shots: 255, was: false };
        assert_eq!(c.observe(true), 0, "wraps");
        assert_eq!(new_shots(None, 9), 0);
        assert_eq!(new_shots(Some(254), 1), 3);
        assert_eq!(new_shots(Some(10), 9), 0, "backwards is no shot");
        assert_eq!(new_shots(Some(10), 10), 0);
    }

    #[test]
    fn gunfire_is_paced_and_capped() {
        let mut g = GunfirePacer::default();
        g.observe(200);
        assert_eq!(g.pending(), 0, "the first reading only sets the start");
        g.observe(203);
        assert_eq!(g.pending(), 3);
        assert!(g.tick(1000.0));
        assert!(!g.tick(1050.0), "90 ms apart");
        assert!(g.tick(1090.0));
        assert!(g.tick(1180.0));
        assert!(!g.tick(2000.0), "all shown");
        // A long burst is capped; a reordered (older) counter adds nothing and is not taken.
        g.observe(203u8.wrapping_add(40));
        assert_eq!(g.pending(), MAX_QUEUED_SHOTS);
        g.observe(203);
        assert_eq!(g.pending(), MAX_QUEUED_SHOTS);
        g.observe(203u8.wrapping_add(41));
        assert_eq!(g.pending(), MAX_QUEUED_SHOTS);
        g.clear();
        assert!(!g.tick(9000.0));
    }

    #[test]
    fn aiming_stands_or_walks_with_them() {
        let still = aim_order([0.0; 3], [0.0; 3], [0.0, 30.0, 1.0], [0.2, 0.0, 0.0]).expect("aims");
        assert!(still.still && still.blend == 0.0);
        assert!(
            (far([0.2, 0.0, 0.0], still.go_to) - AIM_STILL_ANCHOR_M).abs() < 1e-4,
            "stationary anchor clears 0.2 m stop radius while blend stays 0.0"
        );
        let walking = aim_order([0.0; 3], [1.5, 0.0, 0.0], [0.0, 30.0, 1.0], [0.0; 3]).expect("aims");
        assert!(!walking.still && walking.blend == 1.0 && (walking.go_to[0] - 0.75).abs() < 1e-6);
        let running = aim_order([0.0; 3], [4.0, 0.0, 0.0], [0.0, 30.0, 1.0], [1.0, 0.0, 0.0]).expect("aims");
        assert_eq!(running.blend, 2.0);
        assert_eq!(aim_order([0.0; 3], [0.0; 3], [0.0, 30.0, 1.0], [20.0, 0.0, 0.0]), None, "far behind: walks first");
        assert_eq!(aim_order([0.0; 3], [0.0; 3], [0.3, 0.0, 0.0], [0.0; 3]), None, "the point is on the stand-in");
        // Retold when target moved enough or refresh cadence elapsed so standing aim stays raised.
        assert!(aim_retask(None, &still, 0.0));
        assert!(!aim_retask(Some(&still), &still, 100.0), "standing: quiet inside refresh window");
        assert!(aim_retask(Some(&still), &still, AIM_RETASK_MS), "standing: refreshes cleanly to keep gun raised");
        let turned = AimOrder { aim_at: [5.0, 30.0, 1.0], ..still };
        assert!(aim_retask(Some(&still), &turned, 10.0));
        assert!(!aim_retask(Some(&walking), &walking, 100.0));
        assert!(aim_retask(Some(&walking), &walking, AIM_RETASK_MS));
        assert!(aim_retask(Some(&still), &walking, 0.0), "starts walking");
    }

    #[test]
    fn the_cells_are_those_the_handlers_read() {
        let order = AimOrder { go_to: [1.0, 2.0, 3.0], aim_at: [4.0, 5.0, 6.0], blend: 1.0, still: false };
        let a = aim_args([7, 8], &order);
        assert_eq!(a.cells().len(), 13);
        assert_eq!(&a.cells()[..2], &[7, 8]);
        assert_eq!(a.cells()[10], u64::from(FIRING_PATTERN_BURST));
        assert_eq!(&a.cells()[11..], &[0, 0], "no target entity");
        let s = shot_args([1.0; 3], [2.0; 3], 0xabcd, [3, 4]);
        let c = s.cells();
        assert_eq!(c.len(), 12);
        assert_eq!(c[4], 0, "zero damage");
        assert_eq!(c[5], 1);
        assert_eq!(c[6], 0xabcd);
        assert_eq!(&c[7..9], &[3, 4], "owner");
        assert_eq!(c[9], 1, "audible");
        assert_eq!(f32::from_bits(c[10] as u32), -1.0, "the weapon's own speed");
        assert_eq!(c[11], 0, "seen");
        let hip = hip_fire_target([0.0; 3], 0.0);
        assert!((hip[1] - HIP_FIRE_M).abs() < 1e-4 && hip[2] == 1.0);
        assert_eq!(muzzle_fallback([1.0, 1.0, 1.0])[2], 1.0 + MUZZLE_Z_M);
    }

    #[test]
    fn a_weapon_is_given_then_equipped_and_checked() {
        let w = 0x1b06_d571;
        let mut s = WeaponSync::default();
        assert_eq!(s.step(w, true, false, 0, 0.0), WeaponStep::Collection);
        assert_eq!(s.step(w, true, false, 0, 500.0), WeaponStep::Nothing, "waiting for it");
        assert_eq!(s.step(w, true, true, 0, 900.0), WeaponStep::Equip(w));
        assert_eq!(s.step(w, true, true, w, 1200.0), WeaponStep::Nothing);
        assert_eq!(s.equipped(), Some(w));
        assert_eq!(s.step(w, true, true, w, 1500.0), WeaponStep::Nothing);
        // The title put something else in its hands: equipped again.
        assert_eq!(s.step(w, true, true, UNARMED, 1800.0), WeaponStep::Equip(w));
        assert_eq!(s.step(w, true, true, w, 2100.0), WeaponStep::Nothing);
        // Empty hands: holstered once.
        assert_eq!(s.step(UNARMED, true, false, w, 2400.0), WeaponStep::Holster);
        assert_eq!(s.step(0, false, false, UNARMED, 2700.0), WeaponStep::Nothing);
        // A weapon it already has is equipped at once.
        let mut s = WeaponSync::default();
        assert_eq!(s.step(w, true, true, 0, 0.0), WeaponStep::Equip(w));
        // An unknown hash is never asked for.
        let mut s = WeaponSync::default();
        assert_eq!(s.step(0x1234, false, false, 0, 0.0), WeaponStep::Nothing);
    }

    #[test]
    fn a_refused_weapon_falls_back_then_backs_off() {
        let w = 0x1b06_d571;
        let mut s = WeaponSync::default();
        assert_eq!(s.step(w, true, false, 0, 0.0), WeaponStep::Collection);
        assert_eq!(s.step(w, true, false, 0, ACQUIRE_MS - 1.0), WeaponStep::Nothing);
        // Still nothing after the collection: refused for a while.
        assert_eq!(s.step(w, true, false, 0, ACQUIRE_MS + 1.0), WeaponStep::Nothing);
        assert!(s.is_refused(w));
        assert_eq!(s.step(w, true, false, 0, ACQUIRE_MS + 1000.0), WeaponStep::Nothing);
        // After the back-off: asked again.
        assert_eq!(s.step(w, true, false, 0, ACQUIRE_MS + REFUSED_MS + 2.0), WeaponStep::Collection);
        // The collection had it: equipped.
        let mut s = WeaponSync::default();
        s.step(w, true, false, 0, 0.0);
        assert_eq!(s.step(w, true, true, 0, 300.0), WeaponStep::Equip(w), "the collection had it");
        // Equipping that never takes: waits DRAW_ANIM_GRACE_MS for the draw anim, then refuses after EQUIP_TRIES.
        let mut s = WeaponSync::default();
        assert_eq!(s.step(w, true, true, 0, 0.0), WeaponStep::Equip(w));
        assert_eq!(s.equip_attempt(), 0);
        assert!(!equip_force_in_hand(false, s.equip_attempt()));
        assert_eq!(s.step(w, true, true, 0, 200.0), WeaponStep::Nothing, "lets draw animation finish");
        let mut steps = vec![WeaponStep::Equip(w)];
        for k in 1..8 {
            steps.push(s.step(w, true, true, 0, f64::from(k) * (DRAW_ANIM_GRACE_MS + 50.0)));
        }
        assert_eq!(steps.iter().filter(|x| **x == WeaponStep::Equip(w)).count(), usize::from(EQUIP_TRIES));
        assert!(s.is_refused(w));
        assert!(equip_force_in_hand(true, 0));
        assert!(equip_force_in_hand(false, 1));
        // Another weapon meanwhile is asked for at once.
        assert_eq!(s.step(0x2222, true, false, 0, 10_000.0), WeaponStep::Collection);
        s.reset();
        assert_eq!(s, WeaponSync::default());
    }

    #[test]
    fn every_weapon_falls_in_one_class() {
        let class = |w, m, t, g| weapon_class(w, m, t, g, 0, 0);
        assert_eq!(class(0, false, false, false), WeaponClass::Unarmed);
        assert_eq!(class(UNARMED, true, false, false), WeaponClass::Unarmed, "fists, whatever the title says");
        assert_eq!(class(7, true, false, false), WeaponClass::Melee);
        assert_eq!(class(7, false, false, true), WeaponClass::Firearm);
        assert_eq!(class(7, false, true, false), WeaponClass::Throwable);
        assert_eq!(class(7, true, true, false), WeaponClass::Throwable, "a thrown knife is thrown");
        assert_eq!(class(7, false, false, false), WeaponClass::Other);
        // The group of empty hands marks a melee weapon the melee check missed.
        assert_eq!(weapon_class(7, false, false, false, 0x55, 0x55), WeaponClass::Melee);
        assert_eq!(weapon_class(7, false, false, true, 0x66, 0x55), WeaponClass::Firearm);
        assert_eq!(weapon_class(7, false, false, false, 0, 0), WeaponClass::Other, "an unknown group is no group");
        assert!(WeaponClass::Unarmed.hand_to_hand() && WeaponClass::Melee.hand_to_hand());
        assert!(!WeaponClass::Firearm.hand_to_hand() && !WeaponClass::Throwable.hand_to_hand());
    }

    #[test]
    fn hand_to_hand_is_sent_only_with_fists_or_a_melee_weapon() {
        assert!(melee_pose(WeaponClass::Unarmed, true, false));
        assert!(melee_pose(WeaponClass::Melee, false, true));
        assert!(!melee_pose(WeaponClass::Melee, false, false), "holding a knife is not fighting");
        assert!(!melee_pose(WeaponClass::Firearm, true, true), "a pistol whip stays gunplay");
        assert!(!melee_pose(WeaponClass::Throwable, true, false));
    }

    #[test]
    fn only_a_throw_or_a_shot_arms_the_watch_for_a_while() {
        let mut w = ExplosionWatch::default();
        assert!(!w.watching(0.0));
        w.arm(WeaponClass::Melee, 0.0);
        w.arm(WeaponClass::Unarmed, 0.0);
        w.arm(WeaponClass::Other, 0.0);
        assert!(!w.watching(1.0), "no explosion from fists");
        w.arm(WeaponClass::Firearm, 1000.0);
        assert!(w.watching(1000.0 + EXPLOSION_WATCH_FIRED_MS - 1.0));
        assert!(!w.watching(1000.0 + EXPLOSION_WATCH_FIRED_MS));
        w.arm(WeaponClass::Throwable, 10_000.0);
        assert!(w.watching(10_000.0 + EXPLOSION_WATCH_THROWN_MS - 1.0), "a grenade's fuse");
        // A shot right after a throw never shortens the watch.
        w.arm(WeaponClass::Firearm, 10_100.0);
        assert!(w.watching(10_000.0 + EXPLOSION_WATCH_FIRED_MS + 200.0));
    }

    #[test]
    fn an_explosion_is_sent_once_never_spammed_and_never_echoed() {
        let mut w = ExplosionWatch::default();
        assert!(!w.found([0.0; 3], 0.0), "not armed: not this player's");
        w.arm(WeaponClass::Throwable, 0.0);
        assert!(w.found([10.0, 0.0, 0.0], 3000.0));
        // The same fireball, seen again on the next ticks: once.
        assert!(!w.found([10.5, 0.0, 0.0], 3020.0), "cooldown");
        assert!(!w.found([11.0, 0.0, 0.0], 3500.0), "the same explosion (6 m)");
        // A second grenade elsewhere after the cooldown: a new one.
        assert!(w.found([30.0, 0.0, 0.0], 3500.0));
        // The first one's place is free again after EXPLOSION_SAME_MS.
        assert!(w.found([10.0, 0.0, 0.0], 3000.0 + EXPLOSION_SAME_MS + 1.0));
        // An explosion another game sent, shown here, is never sent back.
        let mut w = ExplosionWatch::default();
        w.arm(WeaponClass::Firearm, 0.0);
        w.shown([50.0, 50.0, 0.0], 100.0);
        assert!(!w.found([51.0, 50.0, 0.0], 150.0), "the echo of a shown explosion");
        assert!(w.found([90.0, 50.0, 0.0], 150.0), "another one is still this player's");
        // At most one per cooldown, however many are around.
        let mut w = ExplosionWatch::default();
        w.arm(WeaponClass::Throwable, 0.0);
        let sent = (0..100).filter(|k| w.found([f32::from(*k as u8) * 10.0, 0.0, 0.0], f64::from(*k) * 20.0)).count();
        assert!(sent <= (100.0 * 20.0 / EXPLOSION_COOLDOWN_MS) as usize + 1, "{sent}");
    }

    #[test]
    fn an_explosion_is_found_within_a_metre_from_a_yes_or_no_test() {
        let truths = [[12.3, -7.9, 0.4], [-39.0, 0.5, 0.0], [0.0, 0.0, 0.0], [20.0, 20.0, 15.0], [-3.3, 25.1, -2.2]];
        let center = [100.0, 200.0, 30.0];
        for t in truths {
            let truth = [center[0] + t[0], center[1] + t[1], center[2] + t[2]];
            let mut calls = 0;
            let probe = |c: Vec3, r: f32| {
                calls += 1;
                far(c, truth) <= r
            };
            let at = locate_explosion(probe, center, EXPLOSION_PROBE_M, LOCATE_LEVELS).expect("inside the first sphere");
            assert!(far(at, truth) <= 1.2, "{t:?}: found at {at:?}, {:.2} m off", far(at, truth));
            assert_eq!(calls, 1 + 3 * LOCATE_LEVELS as usize, "{calls} probes");
        }
        // Nothing there: one probe, nothing found.
        let mut calls = 0;
        assert_eq!(
            locate_explosion(
                |_, _| {
                    calls += 1;
                    false
                },
                center,
                EXPLOSION_PROBE_M,
                LOCATE_LEVELS
            ),
            None
        );
        assert_eq!(calls, 1);
        // An explosion that ends mid-search: still a place within the first sphere's cube.
        let mut left = 5;
        let at = locate_explosion(
            |_, _| {
                left -= 1;
                left >= 0
            },
            [0.0; 3],
            40.0,
            LOCATE_LEVELS,
        );
        assert!(at.is_some());
    }

    #[test]
    fn melee_settings_layout_and_swing_watch_trigger_once_per_cooldown() {
        assert_eq!(std::mem::size_of::<MeleeSettings>(), 0x50);
        assert_eq!(std::mem::align_of::<MeleeSettings>(), 16);
        let ms = MeleeSettings::new([11, 22], [33, 44]);
        assert_eq!(u64::from_le_bytes(ms.bytes[0x00..0x08].try_into().unwrap()), 11);
        assert_eq!(u64::from_le_bytes(ms.bytes[0x08..0x10].try_into().unwrap()), 22);
        assert_eq!(u64::from_le_bytes(ms.bytes[0x10..0x18].try_into().unwrap()), 33);
        assert_eq!(u64::from_le_bytes(ms.bytes[0x18..0x20].try_into().unwrap()), 44);
        assert_eq!(ms.action_hash(), 0, "no explicit action by default");
        let air = MeleeSettings::with_action([11, 22], [0, 0], 0x820c_f16f);
        assert_eq!(&air.bytes[0x24..0x28], &0x820c_f16fu32.to_le_bytes());
        assert_eq!(air.action_hash(), 0x820c_f16f);
        assert_eq!(&air.bytes[..0x24], &MeleeSettings::new([11, 22], [0, 0]).bytes[..0x24], "the entities are untouched");
        assert!(air.bytes[0x28..].iter().all(|b| *b == 0), "nothing past the hash");
        // A hanging punching bag straight ahead (high Z) scores better than an off-axis floor prop.
        let bag = [0.0, 1.1, 1.8];
        let floor_plate = [0.7, 0.7, 0.0];
        assert!(melee_prop_score([0.0, 0.0, 0.0], 0.0, bag) < melee_prop_score([0.0, 0.0, 0.0], 0.0, floor_plate));
        // Action choice: preferred, then last seen, then the defaults; never an unvalidated one.
        let defaults = [0x820c_f16f, 0xc286_b52a];
        assert_eq!(pick_melee_action(0x1111, 0x2222, &defaults, |_| true), 0x1111);
        assert_eq!(pick_melee_action(0x1111, 0x2222, &defaults, |h| h != 0x1111), 0x2222);
        assert_eq!(pick_melee_action(0, 0, &defaults, |h| h == 0xc286_b52a), 0xc286_b52a);
        assert_eq!(pick_melee_action(0x1111, 0, &defaults, |_| false), 0, "nothing validated: none");
        let mut asked = Vec::new();
        let _ = pick_melee_action(0, 0, &defaults, |h| {
            asked.push(h);
            false
        });
        assert_eq!(asked, defaults.to_vec(), "zero is never looked up");
        // The sent hash is latched across the swing and cleared when it ends.
        let mut latch = MeleeActionLatch::default();
        assert_eq!(latch.step(true, 0), 0);
        assert_eq!(latch.step(true, 0xabc), 0xabc);
        assert_eq!(latch.step(true, 0), 0xabc, "a frame between moves keeps it");
        assert_eq!(latch.step(true, 0xdef), 0xdef, "a combo's next move replaces it");
        assert_eq!(latch.step(false, 0xdef), 0, "the swing ended");
        assert_eq!(latch.step(true, 0), 0);
        assert!(melee_homes_on_person(1.2) && melee_homes_on_person(1.75));
        assert!(!melee_homes_on_person(2.0) && !melee_homes_on_person(f32::NAN));

        let mut w = MeleeSwingWatch::default();
        assert!(!w.holding(0.0));
        // Rising edge triggers swing and holds walk tasks.
        assert!(w.step(true, 100.0));
        assert!(w.holding(200.0));
        // Held flag does not re-trigger.
        assert!(!w.step(true, 200.0));
        // Release + re-press within cooldown does not re-trigger.
        assert!(!w.step(false, 300.0));
        assert!(!w.step(true, 400.0));
        // After cooldown elapses, new rising edge fires again.
        assert!(!w.step(false, 800.0));
        assert!(w.step(true, 850.0));
        // Explosion VFX scale uses full visible blast at safe range and tiny safe fallback when close.
        assert_eq!(shown_explosion_scale(Some(10.0)), SHOWN_VFX_SCALE);
        assert_eq!(shown_explosion_scale(None), SHOWN_VFX_SCALE);
        assert_eq!(shown_explosion_scale(Some(2.0)), SHOWN_DAMAGE_SCALE);
    }

    #[test]
    fn melee_swing_retries_until_confirmed_holds_1250_to_1800ms_and_clears_lingering_combat() {
        assert_eq!(MELEE_HOLD_MS, 1_250.0);
        let mut w = MeleeSwingWatch::default();
        // Attempt 1 on rising edge clears ped tasks once and issues TaskMelee.
        let s0 = w.step_swing(true, true, false, false, false, 1_000.0);
        assert_eq!(
            s0,
            MeleeSwingStep {
                clear_first: true,
                issue_task: true,
                hold_walk: true,
                clear_lingering_combat: false,
                use_fallback_untargeted: false,
                combo_index: 1,
                is_combo_reentry: false,
            }
        );
        // Before 260 ms: holds walk without cancelling/restarting an air or prop swing during blend-in.
        for t in [1_030.0, 1_060.0, 1_120.0, 1_240.0] {
            let s = w.step_swing(true, true, false, false, false, t);
            assert!(s.hold_walk && !s.issue_task && !s.clear_first, "no early retry at t={t}");
        }
        // At +260 ms while engine has still not confirmed melee: retries TaskMelee once WITHOUT ClearPedTasks
        // (escalating to untargeted verified punch fallback for props/punching bags).
        let s2 = w.step_swing(false, true, false, false, false, 1_260.0);
        assert_eq!(
            s2,
            MeleeSwingStep {
                clear_first: false,
                issue_task: true,
                hold_walk: true,
                clear_lingering_combat: false,
                use_fallback_untargeted: true,
                combo_index: 1,
                is_combo_reentry: false,
            }
        );
        // Never retries a second time within the 450 ms window (260 + 260 > 450).
        let s2b = w.step_swing(false, true, false, false, false, 1_440.0);
        assert!(s2b.hold_walk && !s2b.issue_task && !s2b.clear_first);
        // Engine confirms live melee action -> stays confirmed while keeping 1250 ms hold active.
        let s3 = w.step_swing(false, true, true, false, true, 1_460.0);
        assert!(s3.hold_walk && !s3.issue_task && !s3.clear_first);
        let s4 = w.step_swing(false, true, false, false, true, 1_900.0);
        assert!(s4.hold_walk && !s4.issue_task, "900 ms in (< 1250 ms): still holding punch follow-through");
        // If performing_melee is still true past 1250 ms, extends hold up to 1800 ms cap.
        let s5 = w.step_swing(false, true, true, false, true, 2_400.0);
        assert!(s5.hold_walk && !s5.issue_task);
        // Once performing_melee finishes after 1250 ms while AI combat lingers, releases hold and clears once.
        let s6 = w.step_swing(false, true, false, false, true, 2_500.0);
        assert_eq!(
            s6,
            MeleeSwingStep {
                clear_first: false,
                issue_task: false,
                hold_walk: false,
                clear_lingering_combat: true,
                use_fallback_untargeted: false,
                combo_index: 1,
                is_combo_reentry: false,
            }
        );
        // Next tick is completely idle (no repeated clear).
        assert_eq!(w.step_swing(false, true, false, false, true, 2_550.0), MeleeSwingStep::default());
        // If confirmed early (e.g. live CTask melee action hash != 0 at +60 ms), zero retries ever fire.
        let mut w2 = MeleeSwingWatch::default();
        assert!(w2.step_swing(true, true, false, false, false, 5_000.0).issue_task);
        assert!(!w2.step_swing(true, true, true, false, false, 5_060.0).issue_task);
        assert!(!w2.step_swing(false, true, false, false, false, 5_300.0).issue_task);
    }

    #[test]
    fn gunfire_pacer_waits_for_weapon_equip_and_holds_aim_posture_for_burst() {
        assert_eq!(GUNFIRE_POSTURE_HOLD_MS, 1_600.0);
        let still = aim_still_args([7, 8], [10.0, 20.0, 3.0]);
        assert_eq!(still.cells().len(), 6);
        assert_eq!(still.cells()[4], u64::from(AIM_STATIONARY_DURATION_MS as u32));
        assert_eq!(still.cells()[5], 0);
        let mut g = GunfirePacer::default();
        g.observe_at(10, 0.0);
        assert_eq!(g.pending(), 0);
        assert!(!g.holding_posture(0.0));

        // Remote fires 2 shots at t = 1_000 ms while weapon is still equipping.
        g.observe_at(12, 1_000.0);
        assert_eq!(g.pending(), 2);
        assert!(!g.equip_wait_expired(1_400.0), "waits up to 750 ms for WeaponSync to equip firearm");
        assert!(g.holding_posture(1_400.0), "holds shooting posture while queued");

        // Weapon equips at t = 1_300 ms: first shot fires and refreshes 950 ms posture hold.
        assert!(g.tick(1_300.0));
        assert_eq!(g.pending(), 1);
        assert!(g.tick(1_390.0));
        assert_eq!(g.pending(), 0);
        assert!(g.holding_posture(1_390.0 + GUNFIRE_POSTURE_HOLD_MS - 1.0));
        assert!(!g.holding_posture(1_390.0 + GUNFIRE_POSTURE_HOLD_MS));

        // Aim target resolver uses valid aim_at, falls back to last valid aim, then hip_fire_target.
        let here = [10.0, 20.0, 1.0];
        assert_eq!(
            resolve_aim_target([15.0, 35.0, 2.0], None, here, 0.0, here),
            [15.0, 35.0, 2.0]
        );
        assert_eq!(
            resolve_aim_target([0.0; 3], Some([12.0, 40.0, 1.5]), here, 0.0, here),
            [12.0, 40.0, 1.5]
        );
        assert_eq!(
            resolve_aim_target([0.0; 3], None, here, 0.0, here),
            hip_fire_target(here, 0.0)
        );
    }

    #[test]
    fn hostile_melee_rel_group_activates_only_for_close_on_foot_hand_to_hand() {
        // Close on-foot unarmed or melee combat -> true (enables melee lock-on).
        assert!(want_hostile_melee_rel_group(true, true, true, Some(3.5), WeaponClass::Unarmed, true));
        assert!(want_hostile_melee_rel_group(true, true, true, Some(7.0), WeaponClass::Melee, true));

        // Stand-in in/entering/on-deck of a vehicle or downed -> false (friendly group, zero carjacking!).
        assert!(!want_hostile_melee_rel_group(true, true, false, Some(2.0), WeaponClass::Unarmed, true));
        // Local player in or entering a vehicle -> false.
        assert!(!want_hostile_melee_rel_group(true, false, true, Some(2.0), WeaponClass::Unarmed, true));
        // Farther than 7.0 m or unknown distance -> false.
        assert!(!want_hostile_melee_rel_group(true, true, true, Some(7.1), WeaponClass::Unarmed, true));
        assert!(!want_hostile_melee_rel_group(true, true, true, None, WeaponClass::Unarmed, true));
        // Holding a firearm, throwable, or tool -> false.
        assert!(!want_hostile_melee_rel_group(true, true, true, Some(2.5), WeaponClass::Firearm, true));
        assert!(!want_hostile_melee_rel_group(true, true, true, Some(2.5), WeaponClass::Throwable, true));
        assert!(!want_hostile_melee_rel_group(true, true, true, Some(2.5), WeaponClass::Other, true));
        // Combat feature off -> false.
        assert!(!want_hostile_melee_rel_group(false, true, true, Some(2.0), WeaponClass::Unarmed, true));
        // Not actually fighting (just walking past with empty hands) -> stays friendly.
        assert!(!want_hostile_melee_rel_group(true, true, true, Some(2.0), WeaponClass::Unarmed, false));
        assert!(!want_hostile_melee_rel_group(true, true, true, Some(1.0), WeaponClass::Melee, false));
    }

    #[test]
    fn a_weapon_is_given_directly_with_the_ten_cells_the_handler_reads() {
        let a = give_weapon_args([0x11, 0x22], 0x1b06_d571, 250, true);
        let c = a.cells();
        assert_eq!(c.len(), 10, "GIVE_WEAPON_TO_PED takes ten cells");
        assert_eq!(&c[..2], &[0x11, 0x22], "the ped");
        assert_eq!(&c[2..4], &[0, 0], "no item guid");
        assert_eq!(c[4], 0x1b06_d571, "the weapon hash in the low half, zero above");
        assert_eq!(c[5] & 0xffff_ffff, 1, "literal ammo mode");
        assert_eq!(c[5] >> 32, 250, "the round count in the high half");
        assert_eq!(c[6], 0);
        assert_eq!(c[7], 1, "drawn straight into the hand");
        assert_eq!(&c[8..], &[0, 0], "promise tag and type 0");
        assert_eq!(give_weapon_args([1, 2], 7, 0, false).cells()[7], 0, "inventory only");
    }

    #[test]
    fn a_weapon_is_granted_directly_then_falls_back_to_the_collection_then_equips_and_redraws() {
        let w = 0x1b06_d571;
        let obs = |has: bool, held: u32, holstered: bool, can_direct: bool| WeaponObs { want: w, valid: true, has, held, holstered, can_direct };
        let mut s = WeaponSync::default();
        // Stage 1: exactly the weapon, directly.
        assert_eq!(s.observe(obs(false, UNARMED, false, true), 0.0), WeaponStep::GiveDirect { weapon: w, ammo: GIVE_AMMO });
        assert!(s.is_acquiring());
        // Polled quickly while it resolves (1-2 frames): nothing more is asked for meanwhile.
        assert_eq!(s.observe(obs(false, UNARMED, false, true), 50.0), WeaponStep::Nothing);
        assert_eq!(s.observe(obs(false, UNARMED, false, true), 300.0), WeaponStep::Nothing);
        // Still not there after the grace: the loadout collection as the fallback, once.
        assert_eq!(s.observe(obs(false, UNARMED, false, true), DIRECT_GRACE_MS), WeaponStep::Collection);
        assert_eq!(s.observe(obs(false, UNARMED, false, true), DIRECT_GRACE_MS + 50.0), WeaponStep::Nothing);
        // The instant it has it: equipped (and drawn).
        assert_eq!(s.observe(obs(true, UNARMED, false, true), 450.0), WeaponStep::Equip(w));
        assert_eq!(s.observe(obs(true, w, false, true), 500.0), WeaponStep::Nothing);
        assert_eq!(s.equipped(), Some(w));
        // Held but holstered: drawn again, at most once per REDRAW_MS.
        assert_eq!(s.observe(obs(true, w, true, true), 500.0 + REDRAW_MS), WeaponStep::Equip(w));
        assert_eq!(s.observe(obs(true, w, true, true), 600.0 + REDRAW_MS), WeaponStep::Nothing, "never spammed");
        assert_eq!(s.observe(obs(true, w, true, true), 500.0 + 2.0 * REDRAW_MS), WeaponStep::Equip(w));
        assert_eq!(s.observe(obs(true, w, false, true), 3_000.0), WeaponStep::Nothing, "drawn: left alone");
        // Empty hands: holstered once.
        assert_eq!(s.observe(WeaponObs { want: UNARMED, valid: false, has: false, held: w, holstered: false, can_direct: true }, 3_500.0), WeaponStep::Holster);

        // The direct grant arrives first: no collection at all.
        let mut s = WeaponSync::default();
        assert_eq!(s.observe(obs(false, 0, false, true), 0.0), WeaponStep::GiveDirect { weapon: w, ammo: GIVE_AMMO });
        assert_eq!(s.observe(obs(true, 0, false, true), 50.0), WeaponStep::Equip(w), "chained into the equip at once");

        // No entity-owning script thread now: the collection meanwhile, the direct grant on a later tick.
        let mut s = WeaponSync::default();
        assert_eq!(s.observe(obs(false, 0, false, false), 0.0), WeaponStep::Collection);
        assert_eq!(s.observe(obs(false, 0, false, false), 50.0), WeaponStep::Nothing, "waits for a keeper tick");
        assert_eq!(s.observe(obs(false, 0, false, true), 100.0), WeaponStep::GiveDirect { weapon: w, ammo: GIVE_AMMO });
        assert_eq!(s.observe(obs(false, 0, false, true), 150.0), WeaponStep::Nothing, "asked for once");
        // Neither ever arrives: refused after ACQUIRE_MS, then backed off.
        assert_eq!(s.observe(obs(false, 0, false, true), ACQUIRE_MS + 1.0), WeaponStep::Nothing);
        assert!(s.is_refused(w));
        assert_eq!(s.observe(obs(false, 0, false, true), ACQUIRE_MS + 100.0), WeaponStep::Nothing);
    }

    #[test]
    fn shots_start_outside_the_shooter_and_never_hit_it() {
        // Pushed along the line, never past the target.
        let from = [0.0, 0.0, 1.4];
        let to = [0.0, 10.0, 1.4];
        let m = offset_muzzle_toward(from, to, MUZZLE_PUSH_BODY_M);
        assert!((m[1] - MUZZLE_PUSH_BODY_M).abs() < 1e-5 && m[0] == 0.0 && (m[2] - 1.4).abs() < 1e-6, "{m:?}");
        let w = offset_muzzle_toward(from, to, MUZZLE_PUSH_WEAPON_M);
        assert!((w[1] - MUZZLE_PUSH_WEAPON_M).abs() < 1e-5);
        let short = offset_muzzle_toward(from, [0.0, 0.5, 1.4], MUZZLE_PUSH_BODY_M);
        assert!(short[1] < 0.5 && (short[1] - 0.4).abs() < 1e-5, "clamped short of the target: {short:?}");
        assert_eq!(offset_muzzle_toward(from, from, 1.0), from, "no direction: unchanged");
        assert_eq!(offset_muzzle_toward(from, [f32::NAN, 0.0, 0.0], 1.0), from);
        // The path clears a point only when it passes farther than the radius.
        assert!(ray_clears_point(from, to, [3.0, 5.0, 1.4], SHOT_SAFE_RADIUS_M));
        assert!(!ray_clears_point(from, to, [2.0, 5.0, 1.4], SHOT_SAFE_RADIUS_M), "2 m beside the path");
        assert!(!ray_clears_point(from, to, [0.0, 11.0, 1.4], SHOT_SAFE_RADIUS_M), "1 m past the target");
        assert!(ray_clears_point(from, to, [0.0, 13.0, 1.4], SHOT_SAFE_RADIUS_M), "well past the target");
        assert!(!ray_clears_point(from, to, [0.0, -2.0, 1.4], SHOT_SAFE_RADIUS_M), "right behind the shooter");
        assert!(!ray_clears_point(from, to, [f32::NAN, 0.0, 0.0], SHOT_SAFE_RADIUS_M), "unknown: never clear");
        assert!((segment_distance(from, to, [4.0, 5.0, 1.4]) - 4.0).abs() < 1e-5);
        // The ignore-entity tracer: 16 cells, zero damage, visible, the shooter ignored.
        let c = shot_ignore_args([1.0, 2.0, 3.0], [4.0, 5.0, 6.0], 0xabcd, [7, 8], [9, 10]).cells().to_vec();
        assert_eq!(c.len(), 16);
        assert_eq!(c[4], 0, "zero damage");
        assert_eq!(c[5], 1);
        assert_eq!(c[6], 0xabcd);
        assert_eq!(&c[7..9], &[7, 8], "owner");
        assert_eq!(c[9], 1, "audible");
        assert_eq!(f32::from_bits(c[10] as u32), -1.0, "the weapon's own speed");
        assert_eq!(c[11], 0, "visible tracer");
        assert_eq!(&c[12..14], &[9, 10], "the shooter is ignored");
        assert_eq!(&c[14..], &[0, 0], "no target entity");
        // Real engine shots only far from the local player and every teammate's stand-in.
        let me = Some([20.0, 0.0, 1.4]);
        assert!(real_shot_allowed(from, [0.0, 40.0, 1.4], me, &[]), "a shot away from everyone");
        assert!(!real_shot_allowed(from, [20.0, 0.0, 1.4], me, &[]), "a shot at the local player");
        assert!(!real_shot_allowed(from, [0.0, 40.0, 1.4], None, &[]), "local player unknown");
        assert!(!real_shot_allowed(from, [18.0, 8.0, 1.4], me, &[]), "ends 8 m from them: a blast could reach");
        assert!(!real_shot_allowed(from, [0.0, 40.0, 1.4], me, &[[0.5, 20.0, 1.0]]), "a teammate's stand-in on the path");
        assert!(real_shot_allowed(from, [0.0, 40.0, 1.4], me, &[[6.0, 20.0, 1.0]]));
        const { assert!(HEAVY_WEAPON_GROUP != 0) };
        // Hip fire sends the aim point with every shot and briefly after.
        assert!(sends_aim(true, false, false, f64::MAX));
        assert!(sends_aim(false, true, true, f64::MAX), "shooting from the hip");
        assert!(sends_aim(false, true, false, 399.0));
        assert!(!sends_aim(false, true, false, HIP_FIRE_AIM_HOLD_MS));
        assert!(!sends_aim(false, false, true, 0.0), "no gun in hand: nothing to aim");
    }

    #[test]
    fn shoot_weapon_params_angular_retask_and_melee_confirm_behave_cleanly() {
        // 1. TASK_SHOOT_WITH_WEAPON param block layout matches build 1.0.2.1 (`0x44dbe60`).
        let aim = shoot_weapon_params(SHOOT_MODE_AIM, [1.5, -2.0, 3.25], -1, 0);
        assert_eq!(aim[0] as u32, SHOOT_MODE_AIM);
        assert_eq!(aim[6], u64::from(1.5f32.to_bits()) | (u64::from((-2.0f32).to_bits()) << 32));
        assert_eq!(f32::from_bits(aim[7] as u32), 3.25);
        assert_eq!(aim[8] as i32, -1);
        assert_eq!((aim[8] >> 32) as u32, 0);
        assert_eq!(aim[9] & 0xFFFF_0000_0000, 0, "+0x4C/+0x4D clear on aim");
        assert_eq!(f32::from_bits(aim[10] as u32), 1.0);
        assert_eq!((aim[11] >> 32) as u32, 1);

        let fire = shoot_weapon_params(SHOOT_MODE_FIRE, [0.0, 50.0, 2.0], SHOOT_FIRE_TASK_MS, FIRING_PATTERN_SINGLE_SHOT);
        assert_eq!(fire[0] as u32, SHOOT_MODE_FIRE);
        assert_eq!(fire[8] as i32, SHOOT_FIRE_TASK_MS);
        assert_eq!((fire[8] >> 32) as u32, FIRING_PATTERN_SINGLE_SHOT);
        assert_eq!((fire[9] >> 32) as u16, 0x0101, "+0x4C and +0x4D set on fire");

        // 2. Angular retask ignores micro-shifts at 50 m (0.5 m = 0.57 deg) instead of restarting aim.
        let here = [0.0, 0.0, 1.0];
        let o1 = AimOrder { go_to: [0.0, 0.55, 1.0], aim_at: [0.0, 50.0, 1.5], blend: 0.0, still: true };
        let o_micro = AimOrder { aim_at: [0.5, 50.0, 1.5], ..o1 };
        let o_turn = AimOrder { aim_at: [6.0, 50.0, 1.5], ..o1 };
        assert!(aim_retask_angular(None, &o1, here, 0.0));
        assert!(!aim_retask_angular(Some(&o1), &o_micro, here, 500.0), "0.57 deg shift must not restart aim");
        assert!(!aim_retask_angular(Some(&o1), &o_turn, here, 200.0), "respects min settle cooldown");
        assert!(aim_retask_angular(Some(&o1), &o_turn, here, 350.0), "~6.8 deg turn retasks cleanly");
        assert!(aim_retask_angular(Some(&o1), &o_micro, here, AIM_RETASK_KEEPALIVE_MS), "3 s keepalive refreshes");

        // 3. Bare `in_melee_combat` (`0x089` guard) never falsely confirms a swing without `performing_melee`.
        let mut mw = MeleeSwingWatch::default();
        let s1 = mw.step_swing_with_motion(true, 0, true, false, false, false, false, 1_000.0);
        assert!(s1.issue_task && !mw.is_confirmed());
        let s2 = mw.step_swing_with_motion(true, 0, true, false, true, true, false, 1_100.0);
        assert!(!mw.is_confirmed(), "idle 0x089 boxing guard must not confirm swing");
        assert!(!s2.issue_task);
        let s3 = mw.step_swing_with_motion(true, 0, true, false, true, true, false, 1_300.0);
        assert!(s3.issue_task && s3.use_fallback_untargeted, "fallback untargeted retry fires when 0x08b never started");
        let _ = mw.step_swing_with_motion(true, 0, true, true, true, true, false, 1_350.0);
        assert!(mw.is_confirmed(), "real performing_melee confirms swing");
    }

    #[test]
    fn a_swing_targets_what_is_in_front_never_the_local_player_from_afar() {
        let here = [100.0, 100.0, 10.0];
        let north = 0.0;
        // The cone: 2.6 m ahead, 70 deg either side.
        assert!(in_melee_cone(here, north, [100.0, 102.0, 10.0], 0.0));
        assert!(in_melee_cone(here, north, [101.5, 101.0, 10.0], 0.0), "56 deg off: inside");
        assert!(!in_melee_cone(here, north, [102.0, 100.3, 10.0], 0.0), "81 deg off: outside");
        assert!(!in_melee_cone(here, north, [100.0, 98.0, 10.0], 0.0), "behind");
        assert!(!in_melee_cone(here, north, [100.0, 103.0, 10.0], 0.0), "beyond reach");
        assert!(!in_melee_cone(here, north, [100.0, 101.0, 14.0], 0.0), "far above");
        // A ceiling-hung bag: its origin up at the chain, 3 m above the feet, is still in the cone.
        assert!(in_melee_cone(here, north, [100.0, 101.2, 13.0], MELEE_PROP_MIN_M), "hanging bag pivot");
        assert!(!in_melee_cone(here, north, [100.0, 101.2, 13.2], MELEE_PROP_MIN_M), "beyond 3.1 m up");
        const { assert!(MELEE_PROP_PROBE_Z_M == 0.95 && MELEE_PROP_PROBE_RADIUS_M == 2.4 && MELEE_CONE_DZ_M == 3.1) };
        assert!(in_melee_cone(here, std::f32::consts::FRAC_PI_2, [98.0, 100.0, 10.0], 0.0), "heading +90 deg faces -x");
        let p = melee_prop_probe(here, north);
        assert!((p[1] - 101.1).abs() < 1e-4 && (p[2] - 10.95).abs() < 1e-5);
        assert_eq!(closest_object_args(p).cells().len(), 6);

        let ped = ([5, 5], [100.3, 101.8, 10.0]);
        let bag = || Some(([9, 9], [100.0, 101.2, 11.8]));
        // The local player in front: them.
        assert_eq!(pick_melee_target(here, north, Some([100.0, 101.0, 10.0]), &[ped], bag), MeleePick::Player);
        // The local player 50 m away (a spectator): never them. A passer-by in front is.
        assert_eq!(pick_melee_target(here, north, Some([150.0, 100.0, 10.0]), &[ped], bag), MeleePick::Ped([5, 5]));
        // The nearest of two people.
        let near = ([6, 6], [100.0, 100.9, 10.0]);
        assert_eq!(pick_melee_target(here, north, None, &[ped, near], bag), MeleePick::Ped([6, 6]));
        // The local player right behind it: the punching bag in front is the target.
        assert_eq!(pick_melee_target(here, north, Some([100.0, 99.0, 10.0]), &[], bag), MeleePick::Prop([9, 9]));
        // Its own weapon or a carried prop (on top of it) is not a target; nothing: an air swing.
        assert_eq!(pick_melee_target(here, north, None, &[], || Some(([3, 3], [100.0, 100.2, 11.0]))), MeleePick::Air);
        assert_eq!(pick_melee_target(here, north, None, &[], || None), MeleePick::Air);
        assert_eq!(MeleePick::Air.entity([1, 1]), [0, 0], "an untargeted swing");
        assert_eq!(MeleePick::Player.entity([1, 1]), [1, 1]);
        assert_eq!(MeleePick::Prop([2, 3]).entity([1, 1]), [2, 3]);
        // The prop is only looked for when no person is in front.
        let mut asked = false;
        let _ = pick_melee_target(here, north, Some([100.0, 101.0, 10.0]), &[], || {
            asked = true;
            None
        });
        assert!(!asked, "no object query when the local player is the target");
        // A spectator 100 m away still sees the swing play.
        const { assert!(MELEE_SPECTATOR_RANGE_M >= 100.0) };
        let mut w = MeleeSwingWatch::default();
        let in_range = far(here, [190.0, 150.0, 10.0]) <= MELEE_SPECTATOR_RANGE_M;
        assert!(w.step_swing(true, in_range, false, false, false, 1_000.0).issue_task);
    }

    #[test]
    fn melee_watch_retriggers_combos_on_action_hash_and_falls_back_untargeted_for_props() {
        let mut w = MeleeSwingWatch::default();
        // Punch 1 on a punching bag with a prop-bound action hash: attempt 1 tries prop target.
        let s1 = w.step_swing_with_action(true, 0xaaaa_0001, true, false, false, false, 1_000.0);
        assert!(s1.clear_first && s1.issue_task && !s1.use_fallback_untargeted);
        // Retry 2 (+260 ms later): still unconfirmed -> falls back to untargeted verified human punch!
        let s2 = w.step_swing_with_action(true, 0xaaaa_0001, true, false, false, false, 1_260.0);
        assert!(s2.issue_task && s2.use_fallback_untargeted);
        // Confirmed playing!
        let s3 = w.step_swing_with_action(true, 0xaaaa_0001, true, true, false, false, 1_300.0);
        assert!(!s3.issue_task && s3.hold_walk);
        // Combo punch 2 arrives while `melee_flag` stays continuously `true` with a new action hash!
        let c2 = w.step_swing_with_action(true, 0xaaaa_0002, true, true, false, false, 1_350.0);
        assert!(c2.clear_first && c2.issue_task && c2.combo_index > s1.combo_index);

        // Early release once the remote player stops punching and walks away after MELEE_MIN_HOLD_MS.
        let mut w_move = MeleeSwingWatch::default();
        assert!(w_move.step_swing_with_motion(true, 0x1111, true, false, false, false, false, 1_000.0).hold_walk);
        assert!(w_move.step_swing_with_motion(false, 0, true, false, false, false, true, 1_300.0).hold_walk, "inside min hold");
        let rel = w_move.step_swing_with_motion(false, 0, true, false, false, false, true, 1_000.0 + MELEE_MIN_HOLD_MS);
        assert!(!rel.hold_walk, "releases promptly so locomotion catches up without 1.25 s freeze");
    }

    #[test]
    fn can_run_gun_task_requires_live_3d_weapon_entity_and_unholstered() {
        assert!(!can_run_gun_task(false, true, false));
        assert!(!can_run_gun_task(true, false, false), "never spawn CTaskGun while 3D weapon entity is NULL");
        assert!(!can_run_gun_task(true, true, true), "never spawn CTaskGun while holstered");
        assert!(can_run_gun_task(true, true, false));
    }

    #[test]
    fn plan_melee_dispatch_preserves_live_hash_on_air_swings_and_chains_combos() {
        // Air swing (`target == [0, 0]`) MUST keep sender's resolved live action hash (fixes S33 0/4 0x08b loss).
        let air = plan_melee_dispatch([0, 0], false, f32::INFINITY, false, 0x22f2_c915, 0xf1cd_ead7, false, true, false, false, false);
        assert_eq!(air.target, [0, 0]);
        assert_eq!(air.action, 0x22f2_c915);
        assert!(air.snap_heading);
        assert!(!air.try_chain_native);
        assert!(air.clear_before_task);

        // Combo re-entry while already inside `CTaskMelee` (`0x089`) tries `SetPedMeleeAction` chaining first!
        let combo = plan_melee_dispatch([0, 0], false, f32::INFINITY, false, 0x0af1_f4f2, 0xd36b_5cd6, true, true, true, false, false);
        assert_eq!(combo.action, 0x0af1_f4f2);
        assert!(combo.try_chain_native);

        // Fallback untargeted retry from a targeted prop actually clears target to `[0, 0]` and keeps verified live hash.
        let fb = plan_melee_dispatch([77, 1], false, 1.2, false, 0x2c94_7c06, 0x1368_4847, true, false, false, true, false);
        assert_eq!(fb.target, [0, 0]);
        assert_eq!(fb.action, 0x2c94_7c06);
        assert!(fb.try_chain_native);

        // Fallback untargeted retry from an air swing switches to fallback default if live hash failed to confirm.
        let fb_air = plan_melee_dispatch([0, 0], false, f32::INFINITY, false, 0x22f2_c915, 0x1368_4847, true, false, false, true, false);
        assert_eq!(fb_air.target, [0, 0]);
        assert_eq!(fb_air.action, 0x1368_4847);

        // Active native `0x08b` strike blocks both chaining and `ClearPedTasks`.
        let guarded = plan_melee_dispatch([0, 0], false, f32::INFINITY, false, 0x22f2_c915, 0x1368_4847, true, true, true, false, true);
        assert!(!guarded.try_chain_native);
        assert!(!guarded.clear_before_task);
    }

    #[test]
    fn driveby_controller_avoids_stationary_stutter_retargets_on_move_and_stops_cleanly() {
        let mut db = DriveByController::default();
        let t0 = [10.0, 20.0, 5.0];
        let t_near = [11.0, 20.5, 5.0];
        let t_far = [15.0, 20.0, 5.0];

        // Idle -> no action.
        assert_eq!(db.step(false, t0, 1_000.0), DriveByAction::None);
        // Aim rising edge -> immediate Aim.
        assert_eq!(db.step(true, t0, 1_000.0), DriveByAction::Aim(t0));
        // Small target jitter within 2.5 m inside 650 ms -> no re-task stutter.
        assert_eq!(db.step(true, t_near, 1_250.0), DriveByAction::None);
        // Target moves >= 2.5 m -> immediate retarget.
        assert_eq!(db.step(true, t_far, 1_300.0), DriveByAction::Aim(t_far));
        // Shot updates timestamp so aim does not re-issue immediately after.
        db.note_shot(t_far, 1_400.0);
        assert_eq!(db.step(true, t_far, 1_900.0), DriveByAction::None);
        // Liveness refresh at >= 650 ms.
        assert_eq!(db.step(true, t_far, 2_050.0), DriveByAction::Aim(t_far));
        // Aim ends -> single Stop action (ClearPedSecondaryTask), then idle.
        assert_eq!(db.step(false, t_far, 2_100.0), DriveByAction::Stop);
        assert_eq!(db.step(false, t_far, 2_150.0), DriveByAction::None);
    }
}
