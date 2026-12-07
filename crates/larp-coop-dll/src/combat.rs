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
/// Maximum hold cap while `IS_PED_PERFORMING_MELEE_ACTION` remains active (ms).
pub const MELEE_MAX_HOLD_MS: f64 = 1_800.0;
/// Window after a `pflag::MELEE` rising edge during which rejected `TASK_MELEE` calls retry (ms).
pub const MELEE_RETRY_WINDOW_MS: f64 = 550.0;
/// Interval between `TASK_MELEE` retries until the engine confirms melee playback (ms).
pub const MELEE_RETRY_EVERY_MS: f64 = 60.0;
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
/// standing on a vehicle, and not downed), within `7.0 m`, and the local player holds
/// fists or a melee weapon.
pub fn want_hostile_melee_rel_group(
    combat_on: bool,
    me_on_foot: bool,
    stand_in_on_foot: bool,
    dist_m: Option<f32>,
    my_class: WeaponClass,
) -> bool {
    combat_on
        && me_on_foot
        && stand_in_on_foot
        && dist_m.is_some_and(|d| d.is_finite() && d <= HOSTILE_MELEE_REL_RANGE_M)
        && matches!(my_class, WeaponClass::Unarmed | WeaponClass::Melee)
}

/// Parameter block passed by pointer to `TASK_MELEE` (`0x44c_7610`, 1 cell).
/// Layout verified in build 1.0.2.1: `+0x00` attacker entity, `+0x10` target entity.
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
}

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
}

/// Pure rising-edge detector, ~60 ms retry queue, and 1250..1800 ms hold timer for stand-in melee playback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeleeSwingWatch {
    was_melee: bool,
    active: bool,
    confirmed: bool,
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

    /// Full state-machine step with ~60 ms retry queue (up to 550 ms until confirmed),
    /// 1250 ms base hold (extended up to 1800 ms while `performing_melee` stays true),
    /// and a single post-swing clear if AI auto-combat lingered.
    pub fn step_swing(
        &mut self,
        melee_flag: bool,
        in_range: bool,
        performing_melee: bool,
        in_melee_combat: bool,
        in_combat: bool,
        now: f64,
    ) -> MeleeSwingStep {
        let rose = melee_flag && !self.was_melee;
        self.was_melee = melee_flag;

        if rose && in_range && now - self.last_swing_ms >= MELEE_COOLDOWN_MS {
            self.active = true;
            self.confirmed = false;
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
            };
        }

        if !self.active {
            return MeleeSwingStep::default();
        }

        if performing_melee || in_melee_combat {
            self.confirmed = true;
        }

        let still_holding = now < self.hold_until_ms || (performing_melee && now < self.max_hold_until_ms);
        if still_holding {
            let mut issue_task = false;
            if !self.confirmed
                && in_range
                && now <= self.retry_until_ms
                && now - self.last_attempt_ms >= MELEE_RETRY_EVERY_MS
            {
                self.last_attempt_ms = now;
                issue_task = true;
            }
            return MeleeSwingStep {
                clear_first: false,
                issue_task,
                hold_walk: true,
                clear_lingering_combat: false,
            };
        }

        self.active = false;
        self.confirmed = false;
        self.retry_until_ms = f64::MIN;
        self.hold_until_ms = f64::MIN;
        self.max_hold_until_ms = f64::MIN;
        MeleeSwingStep {
            clear_first: false,
            issue_task: false,
            hold_walk: false,
            clear_lingering_combat: in_combat || in_melee_combat || performing_melee,
        }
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
/// `TaskStandStill` / `move_on_foot` never snaps the ped's arms down mid-follow-through.
pub const GUNFIRE_POSTURE_HOLD_MS: f64 = 950.0;
/// Shoot rate (`0..=1000`) configured on armed stand-ins via `SET_PED_SHOOT_RATE`.
pub const STAND_IN_SHOOT_RATE: i32 = 100;
/// The firing pattern passed with an aim order (it never fires by itself).
pub const FIRING_PATTERN_BURST: u32 = 0xd6ff_6d61;
/// The collection and loadout a clone is given to hold the remote player's weapon.
pub const LOADOUT_COLLECTION: u32 = joaat("loadout_cheat_basic_weapons");
pub const LOADOUT: u32 = joaat("loadout");
/// Empty hands.
pub const UNARMED: u32 = joaat("weapon_unarmed");
/// A stand-in aims only this near where it should be (m; farther, it walks first).
pub const AIM_GAP_M: f32 = 10.0;
/// An aim order is given again after this long, or sooner when its points move.
pub const AIM_RETASK_MS: f64 = 400.0;
/// An aim point or destination moved this far is a new order (m).
pub const AIM_MOVED_M: f32 = 1.0;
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

/// An aim order for a stand-in: walk to `go_to` (or stay) aiming at `aim_at`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AimOrder {
    pub go_to: Vec3,
    pub aim_at: Vec3,
    /// 0 standing, 1 walking, 2 running.
    pub blend: f32,
    pub still: bool,
}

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
        return Some(AimOrder { go_to: here, aim_at, blend: 0.0, still });
    }
    // As the walk does: to a little ahead of them, walking or jogging (nobody sprints aiming).
    let go_to = [pos[0] + vel[0] * 0.5, pos[1] + vel[1] * 0.5, pos[2]];
    Some(AimOrder { go_to, aim_at, blend: if speed > 2.2 { 2.0 } else { 1.0 }, still })
}

/// Whether `next` is worth ordering after `last` was ordered `since_ms` ago.
pub fn aim_retask(last: Option<&AimOrder>, next: &AimOrder, since_ms: f64) -> bool {
    match last {
        None => true,
        Some(l) => {
            l.still != next.still
                || far(l.aim_at, next.aim_at) > AIM_MOVED_M
                || (!next.still && (far(l.go_to, next.go_to) > AIM_MOVED_M || since_ms >= AIM_RETASK_MS))
        }
    }
}

/// `TASK_GO_TO_COORD_WHILE_AIMING_AT_COORD` for `order`: 13 cells.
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

/// What to do about a stand-in's weapon this time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeaponStep {
    Nothing,
    /// Give the basic loadout collection (script commands only).
    Collection,
    /// Put `weapon` in its hands.
    Equip(u32),
    /// Empty hands.
    Holster,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Weapon {
    Idle,
    Acquiring { weapon: u32, since: f64 },
    Equipping { weapon: u32, misses: u8 },
    Equipped { weapon: u32 },
}

/// A wait for a weapon to arrive before the next fallback (ms).
pub const ACQUIRE_MS: f64 = 3000.0;
/// Equip tries before a weapon counts as refused.
pub const EQUIP_TRIES: u8 = 4;
/// A refused weapon is not asked for again for this long (ms).
pub const REFUSED_MS: f64 = 30_000.0;

/// One stand-in's weapon, kept like the remote player's: given, then
/// equipped, every step checked against what the title says it has.
#[derive(Debug, Clone, PartialEq)]
pub struct WeaponSync {
    state: Weapon,
    /// (weapon, refused until).
    refused: Vec<(u32, f64)>,
}

impl Default for WeaponSync {
    fn default() -> WeaponSync {
        WeaponSync { state: Weapon::Idle, refused: Vec::new() }
    }
}

impl WeaponSync {
    /// `want`: the remote player's weapon (`valid`: the title knows it, not
    /// empty hands); `has`: the stand-in has it; `held`: what it holds now.
    pub fn step(&mut self, want: u32, valid: bool, has: bool, held: u32, now: f64) -> WeaponStep {
        self.refused.retain(|(_, until)| *until > now);
        if want == 0 || want == UNARMED || !valid {
            let armed = matches!(self.state, Weapon::Equipped { .. } | Weapon::Equipping { .. });
            self.state = Weapon::Idle;
            return if armed && held != 0 && held != UNARMED { WeaponStep::Holster } else { WeaponStep::Nothing };
        }
        if self.refused.iter().any(|(w, _)| *w == want) {
            return WeaponStep::Nothing;
        }
        match self.state {
            Weapon::Equipped { weapon } if weapon == want => {
                if held == want {
                    WeaponStep::Nothing
                } else {
                    self.state = Weapon::Equipping { weapon: want, misses: 0 };
                    WeaponStep::Equip(want)
                }
            }
            Weapon::Acquiring { weapon, since } if weapon == want => {
                if has {
                    self.state = Weapon::Equipping { weapon: want, misses: 0 };
                    WeaponStep::Equip(want)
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
                    WeaponStep::Nothing
                } else if misses + 1 >= EQUIP_TRIES {
                    self.refuse(want, now);
                    WeaponStep::Nothing
                } else {
                    self.state = Weapon::Equipping { weapon: want, misses: misses + 1 };
                    WeaponStep::Equip(want)
                }
            }
            _ if has => {
                self.state = Weapon::Equipping { weapon: want, misses: 0 };
                WeaponStep::Equip(want)
            }
            _ => {
                self.state = Weapon::Acquiring { weapon: want, since: now };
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

    pub fn is_idle(&self) -> bool {
        matches!(self.state, Weapon::Idle)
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
        assert!(still.still && still.blend == 0.0 && still.go_to == [0.2, 0.0, 0.0]);
        let walking = aim_order([0.0; 3], [1.5, 0.0, 0.0], [0.0, 30.0, 1.0], [0.0; 3]).expect("aims");
        assert!(!walking.still && walking.blend == 1.0 && (walking.go_to[0] - 0.75).abs() < 1e-6);
        let running = aim_order([0.0; 3], [4.0, 0.0, 0.0], [0.0, 30.0, 1.0], [1.0, 0.0, 0.0]).expect("aims");
        assert_eq!(running.blend, 2.0);
        assert_eq!(aim_order([0.0; 3], [0.0; 3], [0.0, 30.0, 1.0], [20.0, 0.0, 0.0]), None, "far behind: walks first");
        assert_eq!(aim_order([0.0; 3], [0.0; 3], [0.3, 0.0, 0.0], [0.0; 3]), None, "the point is on the stand-in");
        // Retold only when something changed enough.
        assert!(aim_retask(None, &still, 0.0));
        assert!(!aim_retask(Some(&still), &still, 5000.0), "standing: never again unless it moves");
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
        // Equipping that never takes: refused after EQUIP_TRIES.
        let mut s = WeaponSync::default();
        let mut steps = Vec::new();
        for k in 0..8 {
            steps.push(s.step(w, true, true, 0, f64::from(k) * 300.0));
        }
        assert_eq!(steps.iter().filter(|x| **x == WeaponStep::Equip(w)).count(), usize::from(EQUIP_TRIES));
        assert!(s.is_refused(w));
        // Another weapon meanwhile is asked for at once.
        assert_eq!(s.step(0x2222, true, false, 0, 3000.0), WeaponStep::Collection);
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
            MeleeSwingStep { clear_first: true, issue_task: true, hold_walk: true, clear_lingering_combat: false }
        );
        // Before 60 ms: holds walk without spamming TaskMelee.
        let s1 = w.step_swing(true, true, false, false, false, 1_030.0);
        assert!(s1.hold_walk && !s1.issue_task && !s1.clear_first);
        // At +60 ms while engine has not yet confirmed melee: retries TaskMelee WITHOUT ClearPedTasks!
        let s2 = w.step_swing(false, true, false, false, false, 1_060.0);
        assert_eq!(
            s2,
            MeleeSwingStep { clear_first: false, issue_task: true, hold_walk: true, clear_lingering_combat: false }
        );
        // Engine confirms IsPedPerformingMeleeAction -> stops retrying while keeping 1250 ms hold active!
        let s3 = w.step_swing(false, true, true, false, true, 1_120.0);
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
            MeleeSwingStep { clear_first: false, issue_task: false, hold_walk: false, clear_lingering_combat: true }
        );
        // Next tick is completely idle (no repeated clear).
        assert_eq!(w.step_swing(false, true, false, false, true, 2_550.0), MeleeSwingStep::default());
    }

    #[test]
    fn gunfire_pacer_waits_for_weapon_equip_and_holds_aim_posture_for_950ms() {
        assert_eq!(GUNFIRE_POSTURE_HOLD_MS, 950.0);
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
        assert!(want_hostile_melee_rel_group(true, true, true, Some(3.5), WeaponClass::Unarmed));
        assert!(want_hostile_melee_rel_group(true, true, true, Some(7.0), WeaponClass::Melee));

        // Stand-in in/entering/on-deck of a vehicle or downed -> false (friendly group, zero carjacking!).
        assert!(!want_hostile_melee_rel_group(true, true, false, Some(2.0), WeaponClass::Unarmed));
        // Local player in or entering a vehicle -> false.
        assert!(!want_hostile_melee_rel_group(true, false, true, Some(2.0), WeaponClass::Unarmed));
        // Farther than 7.0 m or unknown distance -> false.
        assert!(!want_hostile_melee_rel_group(true, true, true, Some(7.1), WeaponClass::Unarmed));
        assert!(!want_hostile_melee_rel_group(true, true, true, None, WeaponClass::Unarmed));
        // Holding a firearm, throwable, or tool -> false.
        assert!(!want_hostile_melee_rel_group(true, true, true, Some(2.5), WeaponClass::Firearm));
        assert!(!want_hostile_melee_rel_group(true, true, true, Some(2.5), WeaponClass::Throwable));
        assert!(!want_hostile_melee_rel_group(true, true, true, Some(2.5), WeaponClass::Other));
        // Combat feature off -> false.
        assert!(!want_hostile_melee_rel_group(false, true, true, Some(2.0), WeaponClass::Unarmed));
    }
}
