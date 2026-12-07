//! Smooth on-foot stand-in movement and protagonist selection (v2 Phase 1).
//!
//! Pure logic driven by interpolated [`RemotePlayerSlot`] snapshots from
//! `coop-client`. Intentionally excludes `TaskClimb` / `CurbAssist` in Phase 1
//! for maximum crash safety.

use coop_ipc::RemotePlayerSlot;
use coop_proto::pflag;

pub type Vec3 = [f32; 3];

pub const ANY_HEADING: f32 = 40_000.0;
pub const TURN: f32 = 0.2;
pub const STAND_WITHIN_M: f32 = 0.28;
pub const STAND_SPEED: f32 = 0.25;
pub const STAND_TURN: f32 = 0.28;
pub const LEAD_MAX_M: f32 = 5.5;
pub const STUCK_GAP_M: f32 = 1.5;
pub const STUCK_MOVED_M: f32 = 0.3;
pub const STUCK_MS: f64 = 1500.0;
pub const STUCK_LOG_MS: f64 = 5000.0;
/// After a melee swing, an aim, a burst or a boarding ends, stuck recovery
/// waits this long (ms) so the stand-in walks back from its footwork instead
/// of being warped mid-punch (the `stuck recovery warp (2x, gap 2.7 m)` bug).
pub const STUCK_COMBAT_GRACE_MS: f64 = 1_500.0;
/// During (and right after) combat footwork a stand-in is only warped back to
/// its slot beyond this gap (m), whatever the tuning file says.
pub const MELEE_WARP_M: f32 = 12.0;
/// Minimum cooldown between consecutive `TASK_JUMP` invocations (ms).
pub const JUMP_COOLDOWN_MS: f64 = 950.0;
/// Maximum hold on walking/stand-still tasks after `TASK_JUMP` (ms).
pub const JUMP_HOLD_MS: f64 = 1_150.0;
/// Minimum hold after `TASK_JUMP` before landing (`!jumping && !falling`) can release early (ms).
pub const JUMP_MIN_HOLD_MS: f64 = 380.0;
/// Duration passed to `TASK_DUCK` (ms).
pub const DUCK_DURATION_MS: i32 = 1_800;
/// Retask interval while the remote player stays crouched (ms).
pub const DUCK_RETASK_MS: f64 = 900.0;
/// Maximum distance (m) from the remote target to mirror jump/crouch stance actions.
pub const STANCE_NEAR_M: f32 = 12.0;
/// Distance (m) within which an approaching stand-in settles before kneeling in `TASK_DUCK`.
pub const CROUCH_SETTLE_M: f32 = 0.85;
/// Speed threshold (m/s) below which stationary crouch (`TASK_DUCK`) holds walk tasks.
pub const CROUCH_STILL_SPEED_MS: f32 = 0.85;
/// Maximum distance (m) from the revived position to resurrect an existing stand-in in place.
pub const IN_PLACE_REVIVE_MAX_M: f32 = 20.0;
/// Maximum ped-to-vehicle distance (m) for animated `TASK_ENTER_VEHICLE` boarding.
pub const BOARD_MAX_DIST_M: f32 = 14.0;
/// Maximum vehicle speed (m/s) for animated boarding or normal door exit (`> 9.0` warps in / bails out).
pub const BOARD_MAX_VEH_SPEED_MS: f32 = 9.0;
/// Distance (m) above which animated boarding jogs (`2.0`) instead of walking (`1.0`) to the door.
pub const BOARD_RUN_DIST_M: f32 = 3.5;
/// Engine timeout (ms) passed to `TASK_ENTER_VEHICLE`.
pub const BOARD_TASK_TIMEOUT_MS: i32 = 5_000;
/// Delay (ms) before retrying `TASK_ENTER_VEHICLE` once if `!IsPedGettingIntoAVehicle`.
pub const BOARD_RETRY_MS: f64 = 1_200.0;
/// Elapsed boarding duration (ms) after which `SetPedIntoVehicle` seats the stand-in directly.
pub const BOARD_FALLBACK_MS: f64 = 4_800.0;
/// Maximum duration (ms) to wait for animated `TASK_LEAVE_VEHICLE` before warping beside `slot.pos`.
pub const EXIT_TIMEOUT_MS: f64 = 3_200.0;
/// Maximum gap (m) from `slot.pos` allowed while waiting for `TASK_LEAVE_VEHICLE` to finish.
pub const EXIT_MAX_GAP_M: f32 = 16.0;
/// `TASK_LEAVE_VEHICLE` flag for normal door/climb exit.
pub const LEAVE_FLAGS_NORMAL: i32 = 0;
/// `TASK_LEAVE_VEHICLE` flag for high-speed jump/bail out (`> 9.0 m/s`).
pub const LEAVE_FLAGS_BAILOUT: i32 = 4_160;
/// Maximum horizontal distance (m) from a ground/air vehicle origin to count as standing on deck/roof.
pub const DECK_HORIZ_MAX_M: f32 = 5.5;
/// Maximum horizontal distance (m) from a boat origin to count as standing on deck.
pub const DECK_BOAT_HORIZ_MAX_M: f32 = 8.5;
/// Minimum vertical offset above vehicle origin (m) to count as standing on deck/roof.
pub const DECK_DZ_MIN_M: f32 = 0.15;
/// Maximum vertical offset above vehicle origin (m) to count as standing on deck/roof.
pub const DECK_DZ_MAX_M: f32 = 3.2;
/// Vehicle horizontal speed (m/s) above which a deck-standing stand-in locks directly to the deck transform.
pub const DECK_LOCK_SPEED_MS: f32 = 0.35;
/// Smooth per-tick blend share when deck-locking a stand-in on a slowly drifting vehicle (`> DECK_SNAP_M` snaps).
pub const DECK_BLEND_ALPHA: f32 = 0.65;
pub const DECK_SNAP_M: f32 = 3.0;
/// Above this vehicle speed (m/s) a deck-standing stand-in is held exactly on the
/// live deck point every tick (`alpha = 1.0`): a 25 m/s boat moves 0.75 m per
/// frame, so any blend left the stand-in behind the stern, in the water.
pub const DECK_HARD_LOCK_SPEED_MS: f32 = 1.2;
/// A boat moving faster than this (m/s) is never boarded by walking to its door:
/// the stand-in is seated directly (the boat would leave it in the water).
pub const BOAT_BOARD_MAX_SPEED_MS: f32 = 2.5;

/// Where a deck-standing stand-in goes this tick on a vehicle moving at `veh_speed` m/s:
/// exactly on the deck point when fast, a gentle blend when drifting, `None` when
/// (nearly) still so it walks on deck normally.
pub fn deck_lock_pos(here: Option<Vec3>, deck: Vec3, veh_speed: f32) -> Option<Vec3> {
    if veh_speed > DECK_HARD_LOCK_SPEED_MS {
        return Some(deck);
    }
    if veh_speed > DECK_LOCK_SPEED_MS {
        return Some(here.map_or(deck, |h| deck_blend_pos(h, deck)));
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tune {
    pub lead_s: f32,
    pub lead_min_m: f32,
    pub every_ms: f32,
    pub retell_m: f32,
    pub walk_ms: f32,
    pub run_ms: f32,
    pub sprint_ms: f32,
    pub catch_up: f32,
    pub warp_m: f32,
}

impl Tune {
    pub const DEFAULT: Tune = Tune {
        lead_s: 0.75,
        lead_min_m: 1.2,
        every_ms: 120.0,
        retell_m: 0.45,
        walk_ms: 1.75,
        run_ms: 4.2,
        sprint_ms: 7.0,
        catch_up: 0.50,
        warp_m: 15.0,
    };

    pub fn with(mut self, text: &str) -> Tune {
        for (name, value) in text.lines().filter_map(|l| l.split_once('=')) {
            let Ok(value) = value.trim().parse::<f32>() else { continue };
            if !value.is_finite() {
                continue;
            }
            match name.trim() {
                "lead_s" => self.lead_s = value,
                "lead_min_m" => self.lead_min_m = value,
                "every_ms" => self.every_ms = value,
                "retell_m" => self.retell_m = value,
                "walk_ms" => self.walk_ms = value,
                "run_ms" => self.run_ms = value,
                "sprint_ms" => self.sprint_ms = value,
                "catch_up" => self.catch_up = value,
                "warp_m" => self.warp_m = value,
                _ => {}
            }
        }
        self
    }

    pub fn pace(&self, speed: f32) -> f32 {
        let marks = [(0.0, 0.0), (self.walk_ms, 1.0), (self.run_ms, 2.0), (self.sprint_ms, 3.0)];
        for pair in marks.windows(2) {
            let ((s0, p0), (s1, p1)) = (pair[0], pair[1]);
            if speed <= s1 && s1 > s0 {
                return p0 + (p1 - p0) * ((speed - s0) / (s1 - s0)).max(0.0);
            }
        }
        3.0
    }
}

pub fn far(a: Vec3, b: Vec3) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

pub fn turn(a: f32, b: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    ((b - a + 3.0 * PI).rem_euclid(TAU) - PI).abs()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Walk {
    pub to: Vec3,
    pub pace: f32,
    pub heading: f32,
}

/// Smooth continuous move-blend ratio (`1.0..=3.0`) fed via
/// `SET_PED_DESIRED_MOVE_BLEND_RATIO` every tick while moving or settling into position.
pub fn move_blend(slot: &RemotePlayerSlot, here: Vec3, tune: &Tune) -> Option<f32> {
    if slot.flags & pflag::PAUSED != 0 {
        let off = far(here, slot.pos);
        return (off > STAND_WITHIN_M).then_some(if off > 3.5 { 2.0 } else { 1.0 });
    }
    let vel_speed = slot.vel[0].hypot(slot.vel[1]);
    let speed = vel_speed.max(slot.move_speed);
    if speed >= STAND_SPEED || slot.flags & pflag::SPRINT != 0 {
        let way = if vel_speed > STAND_SPEED {
            [slot.vel[0] / vel_speed, slot.vel[1] / vel_speed]
        } else {
            [-slot.heading.sin(), slot.heading.cos()]
        };
        let behind = (slot.pos[0] - here[0]) * way[0] + (slot.pos[1] - here[1]) * way[1];
        let mut base = tune.pace(speed).max(1.0);
        if slot.flags & pflag::SPRINT != 0 {
            base = base.max(2.75);
        }
        let blend = (base + (behind * tune.catch_up).clamp(-0.35, 1.0)).clamp(1.0, 3.0);
        return Some(blend);
    }
    let off = far(here, slot.pos);
    (off > STAND_WITHIN_M).then_some(if off > 3.5 { 2.0 } else { 1.0 })
}

pub fn walk_for(slot: &RemotePlayerSlot, here: Vec3, facing: f32, tune: &Tune) -> Option<Walk> {
    if slot.flags & pflag::PAUSED != 0 {
        let off = far(here, slot.pos);
        return (off > STAND_WITHIN_M || turn(facing, slot.heading) > TURN).then_some(Walk {
            to: slot.pos,
            pace: if off > 3.5 { 2.0 } else { 1.0 },
            heading: slot.heading,
        });
    }
    let vel_speed = slot.vel[0].hypot(slot.vel[1]);
    let speed = vel_speed.max(slot.move_speed);
    if speed >= STAND_SPEED || slot.flags & pflag::SPRINT != 0 {
        let way = if vel_speed > STAND_SPEED {
            [slot.vel[0] / vel_speed, slot.vel[1] / vel_speed]
        } else {
            [-slot.heading.sin(), slot.heading.cos()]
        };
        let lead = (speed * tune.lead_s).clamp(tune.lead_min_m, LEAD_MAX_M);
        let to = [slot.pos[0] + way[0] * lead, slot.pos[1] + way[1] * lead, slot.pos[2]];
        let pace = move_blend(slot, here, tune).unwrap_or(1.0);
        return Some(Walk { to, pace: (pace * 4.0).round() / 4.0, heading: ANY_HEADING });
    }
    let off = far(here, slot.pos);
    (off > STAND_WITHIN_M || turn(facing, slot.heading) > TURN).then_some(Walk {
        to: slot.pos,
        pace: if off > 3.5 { 2.0 } else { 1.0 },
        heading: slot.heading,
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Foot {
    Walk(Walk),
    Turn(Walk),
    StandStill,
    Nothing,
}

pub fn foot_plan(slot: &RemotePlayerSlot, here: Vec3, facing: f32, standing: bool, tune: &Tune) -> Foot {
    let speed = slot.vel[0].hypot(slot.vel[1]).max(slot.move_speed);
    let still = (slot.flags & pflag::PAUSED != 0) || (speed < STAND_SPEED && slot.flags & pflag::SPRINT == 0);
    if !still || far(here, slot.pos) > STAND_WITHIN_M {
        return match walk_for(slot, here, facing, tune) {
            Some(w) => Foot::Walk(w),
            None if standing => Foot::Nothing,
            None => Foot::StandStill,
        };
    }
    if turn(facing, slot.heading) > STAND_TURN {
        return Foot::Turn(Walk { to: slot.pos, pace: 1.0, heading: slot.heading });
    }
    if standing { Foot::Nothing } else { Foot::StandStill }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StuckWatch {
    anchor: Option<(Vec3, f64)>,
    logged_ms: Option<f64>,
    paused_until: f64,
    pub unlogged: u32,
}

impl StuckWatch {
    /// A combat action (or a boarding) plays now: no stuck recovery until
    /// [`STUCK_COMBAT_GRACE_MS`] after it ends, and the anchor starts over.
    pub fn pause_for_action(&mut self, now: f64) {
        self.anchor = None;
        self.paused_until = now + STUCK_COMBAT_GRACE_MS;
    }

    /// Whether a combat action (or its grace) holds stuck recovery now.
    pub fn paused(&self, now: f64) -> bool {
        now < self.paused_until
    }

    pub fn step(&mut self, here: Vec3, target: Vec3, walking: bool, now: f64) -> bool {
        if now < self.paused_until {
            self.anchor = None;
            return false;
        }
        let anchor = match self.anchor {
            Some((at, since)) if walking && far(here, target) >= STUCK_GAP_M && far(here, at) <= STUCK_MOVED_M => (at, since),
            _ => {
                self.anchor = Some((here, now));
                return false;
            }
        };
        if now - anchor.1 < STUCK_MS {
            return false;
        }
        self.anchor = None;
        self.unlogged += 1;
        true
    }

    pub fn reset(&mut self) {
        self.anchor = None;
    }

    pub fn log_due(&mut self, now: f64) -> Option<u32> {
        if self.unlogged == 0 || self.logged_ms.is_some_and(|t| now - t < STUCK_LOG_MS) {
            return None;
        }
        self.logged_ms = Some(now);
        Some(std::mem::take(&mut self.unlogged))
    }
}

pub fn worth_telling(last: Option<&Walk>, next: &Walk, tune: &Tune) -> bool {
    let Some(last) = last else { return true };
    let moving = next.heading == ANY_HEADING;
    far(last.to, next.to) > if moving { tune.retell_m } else { 0.18 }
        || (last.pace - next.pace).abs() >= 0.25
        || (last.heading == ANY_HEADING) != moving
        || (!moving && turn(last.heading, next.heading) > TURN)
}

pub fn changes_kind(last: Option<&Walk>, next: &Walk) -> bool {
    last.is_some_and(|l| (l.heading == ANY_HEADING) != (next.heading == ANY_HEADING))
}

/// Ten 8-byte cells for `TASK_GO_STRAIGHT_TO_COORD` (build 1.0.2.1).
pub fn walk_cells(walk: &Walk) -> [u64; 10] {
    let mut record = [0u8; 0x50];
    for (i, c) in walk.to.iter().enumerate() {
        record[4 * i..4 * i + 4].copy_from_slice(&c.to_le_bytes());
    }
    record[0x10..0x14].copy_from_slice(&walk.pace.to_le_bytes());
    record[0x14..0x18].copy_from_slice(&(-1i32).to_le_bytes());
    record[0x1c..0x20].copy_from_slice(&0.5f32.to_le_bytes());
    record[0x20..0x24].copy_from_slice(&walk.heading.to_le_bytes());
    let mut cells = [0u64; 10];
    let (words, _) = record.as_chunks::<8>();
    for (cell, bytes) in cells.iter_mut().zip(words) {
        *cell = u64::from_le_bytes(*bytes);
    }
    cells
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelFrom {
    Remote,
    RoleOverride,
    Secondary,
    KnownRole,
    Local,
    None,
}

pub fn choose_model(
    remote: (u64, u32),
    remote_role: u8,
    secondary: Option<(u64, u32)>,
    local: (u64, u32),
    local_role: u8,
    prefer_role_model: bool,
) -> (u64, u32, ModelFrom) {
    use crate::protagonist::{ROLE_ANY, complement, is_playable_model, known_model_for_role, known_role_for_model};
    if prefer_role_model
        && is_playable_model(remote.0)
        && is_playable_model(local.0)
        && remote.0 == local.0
        && local_role != ROLE_ANY
        && remote_role == complement(local_role)
    {
        let known = known_model_for_role(remote_role);
        if known != 0 && known != local.0 {
            let outfit = secondary.filter(|s| s.0 == known).map_or(0, |s| s.1);
            return (known, outfit, ModelFrom::RoleOverride);
        }
    }
    if is_playable_model(remote.0) {
        return (remote.0, remote.1, ModelFrom::Remote);
    }
    if let Some((m, o)) = secondary.filter(|s| is_playable_model(s.0) && (remote_role == ROLE_ANY || known_role_for_model(s.0) == Some(remote_role))) {
        return (m, o, ModelFrom::Secondary);
    }
    let known = known_model_for_role(remote_role);
    if known != 0 {
        return (known, 0, ModelFrom::KnownRole);
    }
    if remote_role == ROLE_ANY && is_playable_model(local.0) {
        return (local.0, local.1, ModelFrom::Local);
    }
    (0, 0, ModelFrom::None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeathAction {
    None,
    Kill,
    Respawn,
}

pub fn death_transition(was_dead: bool, is_dead: bool) -> DeathAction {
    match (was_dead, is_dead) {
        (false, true) => DeathAction::Kill,
        (true, false) => DeathAction::Respawn,
        _ => DeathAction::None,
    }
}

/// Whether a remote player is currently downed, being revived, or bled out (`DEAD` flag or `revive` in `1..=3`).
pub fn remote_is_downed(flags: u16, revive: u8) -> bool {
    (flags & pflag::DEAD != 0) || matches!(revive, 1..=3)
}

/// Stand-in lifecycle decision across downed / reviving / revived transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownedAction {
    /// Alive and continuing normal sync.
    None,
    /// Transitioned from alive into downed/dead: collapse naturally in place as a body.
    Down,
    /// Still downed or being revived on the ground: leave the body untouched.
    StayDown,
    /// Revived back to alive nearby (`entity_exists` and `gap <= IN_PLACE_REVIVE_MAX_M`):
    /// resurrect and revive the existing stand-in ped in place without destroying it.
    ReviveInPlace,
    /// Respawned far away (`> IN_PLACE_REVIVE_MAX_M`) or stand-in entity no longer exists:
    /// recreate the stand-in at the new spawn point.
    RecreateFar,
}

pub fn downed_transition(
    was_downed: bool,
    is_downed: bool,
    entity_exists: bool,
    here: Option<Vec3>,
    target_pos: Vec3,
) -> DownedAction {
    match (was_downed, is_downed) {
        (false, true) => DownedAction::Down,
        (true, true) => DownedAction::StayDown,
        (true, false) => {
            if entity_exists && here.is_some_and(|h| far(h, target_pos) <= IN_PLACE_REVIVE_MAX_M) {
                DownedAction::ReviveInPlace
            } else {
                DownedAction::RecreateFar
            }
        }
        (false, false) => DownedAction::None,
    }
}

pub fn secondary_in_play(z: f32) -> bool {
    z.is_finite() && (-100.0..=3000.0).contains(&z)
}

/// Live engine state of a remote stand-in checked before issuing jump/crouch
/// tasks, preventing task-pool spam and unsafe `TaskClimb` overlaps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MoveGuard {
    pub dead: bool,
    pub in_vehicle: bool,
    pub ragdoll: bool,
    pub getting_up: bool,
    pub jumping: bool,
    pub falling: bool,
    pub climbing: bool,
    pub vaulting: bool,
    pub swimming: bool,
}

impl MoveGuard {
    pub fn allows_jump(&self) -> bool {
        !(self.dead
            || self.in_vehicle
            || self.ragdoll
            || self.getting_up
            || self.jumping
            || self.falling
            || self.climbing
            || self.vaulting
            || self.swimming)
    }

    pub fn allows_crouch(&self) -> bool {
        self.allows_jump()
    }
}

/// Stance actions to execute for a remote stand-in on the current tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StanceAction {
    /// Invoke `TASK_JUMP(id)` once on a rising edge of `pflag::JUMPING`.
    pub jump: bool,
    /// Invoke `TASK_DUCK(id, DUCK_DURATION_MS)` while crouched.
    pub duck: bool,
    /// Release `TASK_DUCK` cleanly via `CLEAR_PED_TASKS(id)` when `pflag::CROUCH` clears.
    pub stand_up: bool,
    /// Skip walking / stand-still tasks this tick so jump/crouch animations are not cancelled.
    pub hold_walk: bool,
}

/// Pure state machine driving safe jump & crouch playback for one stand-in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StanceController {
    was_jumping: bool,
    was_crouching: bool,
    last_jump_ms: f64,
    jump_hold_until: f64,
    last_duck_ms: f64,
}

impl Default for StanceController {
    fn default() -> StanceController {
        StanceController {
            was_jumping: false,
            was_crouching: false,
            last_jump_ms: f64::MIN,
            jump_hold_until: f64::MIN,
            last_duck_ms: f64::MIN,
        }
    }
}

impl StanceController {
    pub fn reset(&mut self) {
        *self = StanceController::default();
    }

    pub fn step(&mut self, flags: u16, speed: f32, near: bool, guard: MoveGuard, now: f64) -> StanceAction {
        let jumping = flags & pflag::JUMPING != 0;
        let crouching = flags & pflag::CROUCH != 0;
        let jump_rose = jumping && !self.was_jumping;
        let crouch_fell = !crouching && self.was_crouching;
        self.was_jumping = jumping;
        self.was_crouching = crouching;

        let mut act = StanceAction::default();

        // 1. Jump on rising edge with >= JUMP_COOLDOWN_MS cooldown and MoveGuard safety.
        if jump_rose && near && guard.allows_jump() && now - self.last_jump_ms >= JUMP_COOLDOWN_MS {
            act.jump = true;
            self.last_jump_ms = now;
            self.jump_hold_until = now + JUMP_HOLD_MS;
            self.last_duck_ms = f64::MIN;
        } else if now < self.jump_hold_until
            && now - self.last_jump_ms >= JUMP_MIN_HOLD_MS
            && !guard.jumping
            && !guard.falling
        {
            // Early release once landed so running/walking resumes without a post-landing pause.
            self.jump_hold_until = f64::MIN;
        }
        if now < self.jump_hold_until {
            act.hold_walk = true;
            return act;
        }

        // 2. Crouch while stationary/slow; release cleanly the moment CROUCH clears.
        if crouching && near && guard.allows_crouch() && speed < CROUCH_STILL_SPEED_MS {
            act.hold_walk = true;
            if now - self.last_duck_ms >= DUCK_RETASK_MS {
                act.duck = true;
                self.last_duck_ms = now;
            }
        } else if crouch_fell || (!crouching && self.last_duck_ms != f64::MIN) {
            self.last_duck_ms = f64::MIN;
            if guard.allows_crouch() {
                act.stand_up = true;
            }
        } else if !crouching {
            self.last_duck_ms = f64::MIN;
        }

        act
    }
}

/// A live shared vehicle checked when detecting whether an on-foot player is standing on its deck/roof.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeckCandidate {
    pub net_id: u32,
    pub is_boat: bool,
    pub pos: Vec3,
    pub heading: f32,
}

/// Converts a world coordinate into a vehicle's local `[right, forward, up]` frame
/// (title heading convention: `0` = North `+Y`, counter-clockwise).
pub fn world_to_deck_local(world_pos: Vec3, veh_pos: Vec3, veh_heading: f32) -> Vec3 {
    let dx = world_pos[0] - veh_pos[0];
    let dy = world_pos[1] - veh_pos[1];
    let dz = world_pos[2] - veh_pos[2];
    let (sh, ch) = veh_heading.sin_cos();
    let local_right = dx * ch + dy * sh;
    let local_fwd = -dx * sh + dy * ch;
    [local_right, local_fwd, dz]
}

/// Converts a vehicle-local `[right, forward, up]` offset back into world coordinates
/// using the vehicle's current-frame `(veh_pos, veh_heading)`.
pub fn deck_local_to_world(veh_pos: Vec3, veh_heading: f32, local_offset: Vec3) -> Vec3 {
    let (sh, ch) = veh_heading.sin_cos();
    let wx = veh_pos[0] + local_offset[0] * ch - local_offset[1] * sh;
    let wy = veh_pos[1] + local_offset[0] * sh + local_offset[1] * ch;
    let wz = veh_pos[2] + local_offset[2];
    [wx, wy, wz]
}

/// Converts a vehicle-local `[right, forward, up]` offset into world coordinates
/// using the vehicle's full 3D `[pitch, roll, yaw]` rotation in radians (rotation order 2:
/// intrinsic Z-X-Y / Roll -> Pitch -> Yaw), falling back to [`deck_local_to_world`] if any
/// rotation component is non-finite.
pub fn deck_local_to_world_3d(veh_pos: Vec3, veh_rot: Vec3, local_off: Vec3) -> Vec3 {
    if !veh_rot.iter().all(|r| r.is_finite()) {
        let yaw = if veh_rot[2].is_finite() { veh_rot[2] } else { 0.0 };
        return deck_local_to_world(veh_pos, yaw, local_off);
    }
    let (sp, cp) = veh_rot[0].sin_cos();
    let (sr, cr) = veh_rot[1].sin_cos();
    let (sy, cy) = veh_rot[2].sin_cos();
    let x1 = local_off[0] * cr + local_off[2] * sr;
    let y1 = local_off[1];
    let z1 = -local_off[0] * sr + local_off[2] * cr;
    let x2 = x1;
    let y2 = y1 * cp - z1 * sp;
    let z2 = y1 * sp + z1 * cp;
    [
        veh_pos[0] + x2 * cy - y2 * sy,
        veh_pos[1] + x2 * sy + y2 * cy,
        veh_pos[2] + z2,
    ]
}

/// Resolves a deck-locked world target from the local vehicle's current-frame transform
/// and the remote vehicle's reported transform (`local_veh_pos + rotate(remote_pos - remote_veh_pos, dh)`).
pub fn deck_world_target(
    local_veh_pos: Vec3,
    local_veh_heading: f32,
    remote_veh_pos: Vec3,
    remote_veh_heading: f32,
    remote_pos: Vec3,
) -> Vec3 {
    let local_offset = world_to_deck_local(remote_pos, remote_veh_pos, remote_veh_heading);
    deck_local_to_world(local_veh_pos, local_veh_heading, local_offset)
}

/// Detects whether an on-foot player (not swimming or ragdolled) is standing on top
/// of a shared vehicle, returning `(net_id, vehicle_local_offset)` for the closest match.
pub fn detect_standing_on_deck(
    ped_pos: Vec3,
    on_foot: bool,
    swimming: bool,
    ragdoll: bool,
    vehicles: &[DeckCandidate],
) -> Option<(u32, Vec3)> {
    if !on_foot || swimming || ragdoll || !ped_pos.iter().all(|c| c.is_finite()) {
        return None;
    }
    let mut best: Option<(f32, u32, Vec3)> = None;
    for v in vehicles {
        if v.net_id == 0 || !v.pos.iter().all(|c| c.is_finite()) || !v.heading.is_finite() {
            continue;
        }
        let dz = ped_pos[2] - v.pos[2];
        if !(DECK_DZ_MIN_M..=DECK_DZ_MAX_M).contains(&dz) {
            continue;
        }
        let horiz = (ped_pos[0] - v.pos[0]).hypot(ped_pos[1] - v.pos[1]);
        let limit = if v.is_boat { DECK_BOAT_HORIZ_MAX_M } else { DECK_HORIZ_MAX_M };
        if horiz >= limit {
            continue;
        }
        if best.is_none_or(|(d, _, _)| horiz < d) {
            let local_off = world_to_deck_local(ped_pos, v.pos, v.heading);
            best = Some((horiz, v.net_id, local_off));
        }
    }
    best.map(|(_, id, off)| (id, off))
}

/// Smoothly blends a stand-in toward its live deck-locked world target (snapping above `DECK_SNAP_M`).
pub fn deck_blend_pos(here: Vec3, target: Vec3) -> Vec3 {
    if !here.iter().all(|c| c.is_finite()) || far(here, target) > DECK_SNAP_M {
        return target;
    }
    let a = DECK_BLEND_ALPHA;
    [here[0] + (target[0] - here[0]) * a, here[1] + (target[1] - here[1]) * a, here[2] + (target[2] - here[2]) * a]
}

/// Live engine and wire observations driving [`VehicleBoarding::step`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoardingObs {
    /// Whether the remote player's snapshot reports `IN_VEHICLE` with a non-zero `vehicle_net_id`.
    pub want_in_vehicle: bool,
    /// Target shared vehicle `net_id` when `want_in_vehicle` is true.
    pub vehicle_net_id: u32,
    /// Target seat (`-1` driver, `0..` passenger).
    pub seat: i8,
    /// Whether the shared vehicle entity exists locally (`Vehicles::bound` resolved & exists).
    pub vehicle_present: bool,
    /// Whether `GetPedInVehicleSeat(vid, seat) == Some(id)` is already true.
    pub in_target_seat: bool,
    /// Whether `IsPedGettingIntoAVehicle(id)` is currently true.
    pub getting_in: bool,
    /// Whether `IsPedInAnyVehicle(id)` is currently true (remains true until exit animation finishes).
    pub in_any_vehicle: bool,
    /// Distance (m) between stand-in and target vehicle (`None` when vehicle is missing).
    pub dist_to_vehicle: Option<f32>,
    /// Speed (m/s) of the target (when entering) or current (when exiting) vehicle.
    pub vehicle_speed: f32,
    /// Distance (m) between stand-in and `slot.pos` (caps exit drift at `EXIT_MAX_GAP_M`).
    pub gap_to_slot: f32,
    /// The target vehicle is a boat (boarded directly above [`BOAT_BOARD_MAX_SPEED_MS`]).
    pub is_boat: bool,
    /// The stand-in is swimming (never walked to a door through the water).
    pub swimming: bool,
}

/// Action returned by [`VehicleBoarding::step`] for `Avatar::act` to execute this tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BoardingStep {
    /// Normal on-foot state; run weapons, combat, and on-foot sync.
    OnFoot,
    /// Target shared vehicle is not bound/streamed locally yet; keep stand-in near `slot.pos`.
    WaitVehicleMissing,
    /// Issue `TASK_ENTER_VEHICLE` once (or 1 retry after `BOARD_RETRY_MS` if `!getting_in`).
    StartEnter {
        net_id: u32,
        seat: i8,
        move_blend: f32,
    },
    /// Boarding animation is playing; hold on-foot walk/stand orders.
    Entering {
        net_id: u32,
        seat: i8,
    },
    /// Fallback to `SetPedIntoVehicle` (`>= BOARD_FALLBACK_MS`, `dist > 14.0 m`, or `veh_speed > 9.0 m/s`).
    SeatImmediate {
        net_id: u32,
        seat: i8,
    },
    /// Stand-in is seated in `(net_id, seat)` (`newly_seated` true on entry transition).
    Seated {
        net_id: u32,
        seat: i8,
        newly_seated: bool,
    },
    /// Remote player exited: issue 9-cell `TASK_LEAVE_VEHICLE` once (`0` normal, `4160` bailout at speed).
    StartExit {
        leave_flags: i32,
    },
    /// Exit animation is still playing (`in_any_vehicle`, `< EXIT_TIMEOUT_MS`, `gap <= EXIT_MAX_GAP_M`); hold walk/warp.
    Exiting,
    /// Exit completed (`warp_out = false`) or hit timeout/drift fallback (`warp_out = true`);
    /// clear `SetPedCanBeKnockedOffVehicle(0)` and resume on-foot sync.
    FinishExit {
        warp_out: bool,
        cancel_entry: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum BoardingPhase {
    #[default]
    OnFoot,
    Entering {
        net_id: u32,
        seat: i8,
        started_ms: f64,
        last_task_ms: f64,
        retried: bool,
    },
    Seated {
        net_id: u32,
        seat: i8,
    },
    Exiting {
        started_ms: f64,
    },
}

/// Pure state machine driving animated vehicle enter & exit for cars, bikes, boats, and aircraft.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct VehicleBoarding {
    phase: BoardingPhase,
}

impl VehicleBoarding {
    pub fn reset(&mut self) {
        self.phase = BoardingPhase::OnFoot;
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.phase, BoardingPhase::OnFoot)
    }

    /// Currently confirmed `(vehicle_net_id, seat)` when fully seated.
    pub fn seated_in(&self) -> Option<(u32, i8)> {
        match self.phase {
            BoardingPhase::Seated { net_id, seat } => Some((net_id, seat)),
            _ => None,
        }
    }

    pub fn step(&mut self, obs: BoardingObs, now: f64) -> BoardingStep {
        if obs.want_in_vehicle && obs.vehicle_net_id != 0 {
            if !obs.vehicle_present {
                self.phase = BoardingPhase::OnFoot;
                return BoardingStep::WaitVehicleMissing;
            }
            if obs.in_target_seat {
                let newly_seated = !matches!(
                    self.phase,
                    BoardingPhase::Seated { net_id, seat } if net_id == obs.vehicle_net_id && seat == obs.seat
                );
                self.phase = BoardingPhase::Seated { net_id: obs.vehicle_net_id, seat: obs.seat };
                return BoardingStep::Seated {
                    net_id: obs.vehicle_net_id,
                    seat: obs.seat,
                    newly_seated,
                };
            }

            let dist = obs.dist_to_vehicle.unwrap_or(f32::INFINITY);
            let max_speed = if obs.is_boat { BOAT_BOARD_MAX_SPEED_MS } else { BOARD_MAX_VEH_SPEED_MS };
            let can_animate = dist <= BOARD_MAX_DIST_M && obs.vehicle_speed <= max_speed && !obs.swimming;
            if !can_animate {
                self.phase = BoardingPhase::OnFoot;
                return BoardingStep::SeatImmediate { net_id: obs.vehicle_net_id, seat: obs.seat };
            }

            let move_blend = if dist > BOARD_RUN_DIST_M { 2.0 } else { 1.0 };
            match self.phase {
                BoardingPhase::Entering { net_id, seat, started_ms, last_task_ms, retried }
                    if net_id == obs.vehicle_net_id && seat == obs.seat =>
                {
                    if now - started_ms >= BOARD_FALLBACK_MS {
                        return BoardingStep::SeatImmediate { net_id, seat };
                    }
                    if !obs.getting_in && !retried && now - last_task_ms >= BOARD_RETRY_MS {
                        self.phase = BoardingPhase::Entering {
                            net_id,
                            seat,
                            started_ms,
                            last_task_ms: now,
                            retried: true,
                        };
                        return BoardingStep::StartEnter { net_id, seat, move_blend };
                    }
                    BoardingStep::Entering { net_id, seat }
                }
                _ => {
                    self.phase = BoardingPhase::Entering {
                        net_id: obs.vehicle_net_id,
                        seat: obs.seat,
                        started_ms: now,
                        last_task_ms: now,
                        retried: false,
                    };
                    BoardingStep::StartEnter {
                        net_id: obs.vehicle_net_id,
                        seat: obs.seat,
                        move_blend,
                    }
                }
            }
        } else {
            match self.phase {
                BoardingPhase::Exiting { started_ms } => {
                    if !obs.in_any_vehicle {
                        self.phase = BoardingPhase::OnFoot;
                        BoardingStep::FinishExit { warp_out: false, cancel_entry: false }
                    } else if now - started_ms >= EXIT_TIMEOUT_MS || obs.gap_to_slot > EXIT_MAX_GAP_M {
                        self.phase = BoardingPhase::OnFoot;
                        BoardingStep::FinishExit { warp_out: true, cancel_entry: false }
                    } else {
                        BoardingStep::Exiting
                    }
                }
                BoardingPhase::Seated { .. } => {
                    if !obs.in_any_vehicle {
                        self.phase = BoardingPhase::OnFoot;
                        BoardingStep::FinishExit { warp_out: false, cancel_entry: false }
                    } else if obs.gap_to_slot > EXIT_MAX_GAP_M {
                        self.phase = BoardingPhase::OnFoot;
                        BoardingStep::FinishExit { warp_out: true, cancel_entry: false }
                    } else {
                        let leave_flags = if obs.vehicle_speed > BOARD_MAX_VEH_SPEED_MS {
                            LEAVE_FLAGS_BAILOUT
                        } else {
                            LEAVE_FLAGS_NORMAL
                        };
                        self.phase = BoardingPhase::Exiting { started_ms: now };
                        BoardingStep::StartExit { leave_flags }
                    }
                }
                BoardingPhase::Entering { .. } => {
                    self.phase = BoardingPhase::OnFoot;
                    if obs.in_any_vehicle {
                        if obs.gap_to_slot > EXIT_MAX_GAP_M {
                            BoardingStep::FinishExit { warp_out: true, cancel_entry: false }
                        } else {
                            let leave_flags = if obs.vehicle_speed > BOARD_MAX_VEH_SPEED_MS {
                                LEAVE_FLAGS_BAILOUT
                            } else {
                                LEAVE_FLAGS_NORMAL
                            };
                            self.phase = BoardingPhase::Exiting { started_ms: now };
                            BoardingStep::StartExit { leave_flags }
                        }
                    } else if obs.getting_in {
                        BoardingStep::FinishExit { warp_out: false, cancel_entry: true }
                    } else {
                        BoardingStep::OnFoot
                    }
                }
                BoardingPhase::OnFoot => {
                    if obs.in_any_vehicle {
                        if obs.gap_to_slot > EXIT_MAX_GAP_M {
                            BoardingStep::FinishExit { warp_out: true, cancel_entry: false }
                        } else {
                            let leave_flags = if obs.vehicle_speed > BOARD_MAX_VEH_SPEED_MS {
                                LEAVE_FLAGS_BAILOUT
                            } else {
                                LEAVE_FLAGS_NORMAL
                            };
                            self.phase = BoardingPhase::Exiting { started_ms: now };
                            BoardingStep::StartExit { leave_flags }
                        }
                    } else {
                        BoardingStep::OnFoot
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(pos: Vec3, vel: Vec3, heading: f32, flags: u16) -> RemotePlayerSlot {
        let speed = vel[0].hypot(vel[1]);
        RemotePlayerSlot { active: 1, pos, vel, heading, move_speed: speed, flags, ..RemotePlayerSlot::default() }
    }

    #[test]
    fn moving_player_is_led_ahead_at_their_pace() {
        let t = Tune::DEFAULT;
        let s = slot([0.0, 0.0, 10.0], [0.0, 4.2, 0.0], 0.0, 0);
        let w = walk_for(&s, [0.0, 0.0, 10.0], 0.0, &t).unwrap();
        assert_eq!(w.heading, ANY_HEADING);
        assert!((w.to[1] - 4.2 * t.lead_s).abs() < 1e-4);
        assert_eq!(w.pace, 2.0);
        // Sprinting forces high pace.
        let sp = slot([0.0, 0.0, 10.0], [0.0, 3.0, 0.0], 0.0, pflag::SPRINT);
        assert!(walk_for(&sp, [0.0, 0.0, 10.0], 0.0, &t).unwrap().pace >= 2.75);
    }

    #[test]
    fn still_and_paused_players_stand_idle() {
        let t = Tune::DEFAULT;
        let s = slot([5.0, 0.0, 0.0], [0.0; 3], 1.0, pflag::PAUSED);
        assert_eq!(foot_plan(&s, [5.0, 0.0, 0.0], 1.0, false, &t), Foot::StandStill);
        assert_eq!(foot_plan(&s, [5.0, 0.0, 0.0], 1.0, true, &t), Foot::Nothing);
    }

    #[test]
    fn stuck_watch_never_warps_during_or_right_after_a_punch() {
        let mut sw = StuckWatch::default();
        assert!(!sw.step([0.0; 3], [2.7, 0.0, 0.0], true, 0.0));
        // TaskMelee footwork: 2.7 m off its slot, barely moving, for 2 s of swing.
        for t in [100.0, 600.0, 1_100.0, 1_600.0, 2_000.0] {
            sw.pause_for_action(t);
            assert!(sw.paused(t));
            assert!(!sw.step([0.1, 0.0, 0.0], [2.7, 0.0, 0.0], true, t));
        }
        // Within the grace after the swing: still nothing.
        assert!(!sw.step([0.1, 0.0, 0.0], [2.7, 0.0, 0.0], true, 2_000.0 + STUCK_COMBAT_GRACE_MS - 1.0));
        // Truly stuck long after: recovered as before (a fresh anchor, then STUCK_MS).
        let t0 = 2_000.0 + STUCK_COMBAT_GRACE_MS;
        assert!(!sw.step([0.1, 0.0, 0.0], [2.7, 0.0, 0.0], true, t0));
        assert!(sw.step([0.1, 0.0, 0.0], [2.7, 0.0, 0.0], true, t0 + STUCK_MS));
    }

    #[test]
    fn stuck_watch_triggers_warp_after_timeout() {
        let mut sw = StuckWatch::default();
        assert!(!sw.step([0.0; 3], [5.0, 0.0, 0.0], true, 0.0));
        assert!(!sw.step([0.1, 0.0, 0.0], [5.0, 0.0, 0.0], true, STUCK_MS - 1.0));
        assert!(sw.step([0.1, 0.0, 0.0], [5.0, 0.0, 0.0], true, STUCK_MS));
        assert_eq!(sw.log_due(STUCK_MS), Some(1));
    }

    #[test]
    fn stance_controller_handles_jump_cooldown_move_guard_and_crouch_transitions() {
        let mut sc = StanceController::default();
        let safe = MoveGuard::default();
        let airborne = MoveGuard { jumping: true, ..safe };

        // Rising edge of JUMPING fires once, holds walk while airborne, and enforces cooldown.
        let a = sc.step(pflag::JUMPING, 2.0, true, safe, 1_000.0);
        assert!(a.jump && a.hold_walk && !a.duck);
        let a = sc.step(pflag::JUMPING, 2.0, true, airborne, 1_100.0);
        assert!(!a.jump && a.hold_walk, "sustained flag does not re-trigger jump");
        // Drop and immediately re-raise while still airborne before cooldown -> blocked, still holding.
        let _ = sc.step(0, 2.0, true, airborne, 1_400.0);
        let a = sc.step(pflag::JUMPING, 2.0, true, airborne, 1_500.0);
        assert!(!a.jump && a.hold_walk, "cooldown prevents spam while airborne");
        // Landing after >= JUMP_MIN_HOLD_MS (380 ms) releases hold_walk early so running resumes immediately!
        let landed = sc.step(0, 2.0, true, safe, 1_550.0);
        assert!(!landed.hold_walk && !landed.jump, "early landing release resumes locomotion smoothly");
        // Re-raising before JUMP_COOLDOWN_MS (950 ms) is still blocked even after early landing release.
        let early = sc.step(pflag::JUMPING, 2.0, true, safe, 1_800.0);
        assert!(!early.jump && !early.hold_walk);
        // After cooldown window, a new jump fires.
        let _ = sc.step(0, 0.0, true, safe, 1_900.0);
        let a = sc.step(pflag::JUMPING, 0.0, true, safe, 2_000.0);
        assert!(a.jump && a.hold_walk);

        // MoveGuard blocks jump when in vehicle, ragdolled, climbing, or already jumping.
        let mut sc2 = StanceController::default();
        assert!(!sc2.step(pflag::JUMPING, 0.0, true, MoveGuard { in_vehicle: true, ..safe }, 1_000.0).jump);
        sc2.reset();
        assert!(!sc2.step(pflag::JUMPING, 0.0, true, MoveGuard { ragdoll: true, ..safe }, 1_000.0).jump);
        sc2.reset();
        assert!(!sc2.step(pflag::JUMPING, 0.0, true, MoveGuard { climbing: true, ..safe }, 1_000.0).jump);

        // Crouch applies TaskDuck, holds walk so TaskStandStill never cancels it, and releases cleanly.
        let mut sc3 = StanceController::default();
        let c1 = sc3.step(pflag::CROUCH, 0.0, true, safe, 5_000.0);
        assert!(c1.duck && c1.hold_walk && !c1.stand_up);
        let c2 = sc3.step(pflag::CROUCH, 0.0, true, safe, 5_300.0);
        assert!(!c2.duck && c2.hold_walk && !c2.stand_up, "held without retask spam");
        let c3 = sc3.step(pflag::CROUCH, 0.0, true, safe, 5_000.0 + DUCK_RETASK_MS);
        assert!(c3.duck && c3.hold_walk, "retasked after DUCK_RETASK_MS");
        let c4 = sc3.step(0, 0.0, true, safe, 6_000.0);
        assert!(c4.stand_up && !c4.duck && !c4.hold_walk, "stands up cleanly when crouch clears");
        let c5 = sc3.step(0, 0.0, true, safe, 6_100.0);
        assert!(!c5.stand_up && !c5.hold_walk);
    }

    #[test]
    fn stopping_player_walks_into_exact_spot_before_standing_still_and_clamps_lead() {
        let t = Tune::DEFAULT;
        // Stopped remote player 0.50 m away (> 0.28 m): walks smoothly into exact position with final heading.
        let stopped = slot([10.0, 20.0, 1.0], [0.0; 3], 1.2, 0);
        let plan = foot_plan(&stopped, [10.5, 20.0, 1.0], 0.5, false, &t);
        assert_eq!(plan, Foot::Walk(Walk { to: [10.0, 20.0, 1.0], pace: 1.0, heading: 1.2 }));
        // Once settled within 0.28 m and aligned, issues StandStill once.
        assert_eq!(foot_plan(&stopped, [10.15, 20.0, 1.0], 1.2, false, &t), Foot::StandStill);
        assert_eq!(foot_plan(&stopped, [10.15, 20.0, 1.0], 1.2, true, &t), Foot::Nothing);

        // High-speed sprint clamps lead at LEAD_MAX_M (5.5 m) and smooth blend in 1.0..=3.0.
        let fast = slot([0.0, 0.0, 0.0], [0.0, 9.0, 0.0], 0.0, pflag::SPRINT);
        let w = walk_for(&fast, [0.0, -1.0, 0.0], 0.0, &t).unwrap();
        assert!((w.to[1] - LEAD_MAX_M).abs() < 1e-4);
        let blend = move_blend(&fast, [0.0, -1.0, 0.0], &t).unwrap();
        assert!((2.75..=3.0).contains(&blend));
    }

    #[test]
    fn vehicle_boarding_animates_enter_retries_once_falls_back_and_animates_exit() {
        let mut vb = VehicleBoarding::default();
        let base = BoardingObs {
            want_in_vehicle: true,
            vehicle_net_id: 42,
            seat: -1,
            vehicle_present: true,
            in_target_seat: false,
            getting_in: false,
            in_any_vehicle: false,
            dist_to_vehicle: Some(5.0),
            vehicle_speed: 0.0,
            gap_to_slot: 0.5,
            is_boat: false,
            swimming: false,
        };

        // 1. Nearby parked vehicle (5.0 m > 3.5 m): issues StartEnter once with jog blend 2.0.
        assert_eq!(vb.step(base, 1_000.0), BoardingStep::StartEnter { net_id: 42, seat: -1, move_blend: 2.0 });
        // Does NOT spam while getting_in is true.
        assert_eq!(vb.step(BoardingObs { getting_in: true, ..base }, 1_200.0), BoardingStep::Entering { net_id: 42, seat: -1 });
        assert_eq!(vb.step(BoardingObs { getting_in: true, ..base }, 2_500.0), BoardingStep::Entering { net_id: 42, seat: -1 });
        // If getting_in drops before seating, retries at most once after 1_200 ms.
        assert_eq!(
            vb.step(BoardingObs { getting_in: false, dist_to_vehicle: Some(2.0), ..base }, 2_500.0),
            BoardingStep::StartEnter { net_id: 42, seat: -1, move_blend: 1.0 }
        );
        // No second retry even if getting_in stays false at 4_000 ms.
        assert_eq!(vb.step(BoardingObs { getting_in: false, ..base }, 4_000.0), BoardingStep::Entering { net_id: 42, seat: -1 });
        // Fallback to SeatImmediate after >= 4_800 ms elapsed without reaching seat.
        assert_eq!(vb.step(base, 5_800.0), BoardingStep::SeatImmediate { net_id: 42, seat: -1 });

        // Once seated in target seat, marks Seated (newly_seated = true once, then false).
        assert_eq!(
            vb.step(BoardingObs { in_target_seat: true, in_any_vehicle: true, ..base }, 5_900.0),
            BoardingStep::Seated { net_id: 42, seat: -1, newly_seated: true }
        );
        assert_eq!(vb.seated_in(), Some((42, -1)));
        assert_eq!(
            vb.step(BoardingObs { in_target_seat: true, in_any_vehicle: true, ..base }, 6_100.0),
            BoardingStep::Seated { net_id: 42, seat: -1, newly_seated: false }
        );

        // 2. Animated exit when remote leaves vehicle at low speed (flags = 0).
        let exit_obs = BoardingObs {
            want_in_vehicle: false,
            vehicle_net_id: 0,
            in_target_seat: false,
            in_any_vehicle: true,
            vehicle_speed: 2.0,
            gap_to_slot: 1.5,
            ..base
        };
        assert_eq!(vb.step(exit_obs, 7_000.0), BoardingStep::StartExit { leave_flags: LEAVE_FLAGS_NORMAL });
        assert_eq!(vb.step(exit_obs, 7_500.0), BoardingStep::Exiting);
        // Door exit completes (!in_any_vehicle) -> FinishExit without warp.
        assert_eq!(
            vb.step(BoardingObs { in_any_vehicle: false, ..exit_obs }, 8_100.0),
            BoardingStep::FinishExit { warp_out: false, cancel_entry: false }
        );
        assert_eq!(vb.step(BoardingObs { in_any_vehicle: false, ..exit_obs }, 8_200.0), BoardingStep::OnFoot);

        // 3. High-speed getaway (> 9.0 m/s) or far distance (> 14.0 m) falls back directly to SeatImmediate,
        // and high-speed exit uses bailout flag 4160 with 3_200 ms timeout fallback warp.
        let mut fast_vb = VehicleBoarding::default();
        assert_eq!(
            fast_vb.step(BoardingObs { vehicle_speed: 12.0, ..base }, 100.0),
            BoardingStep::SeatImmediate { net_id: 42, seat: -1 }
        );
        assert_eq!(
            fast_vb.step(BoardingObs { dist_to_vehicle: Some(18.0), ..base }, 200.0),
            BoardingStep::SeatImmediate { net_id: 42, seat: -1 }
        );
        let _ = fast_vb.step(BoardingObs { in_target_seat: true, in_any_vehicle: true, ..base }, 300.0);
        assert_eq!(
            fast_vb.step(BoardingObs { want_in_vehicle: false, in_target_seat: false, in_any_vehicle: true, vehicle_speed: 14.0, ..base }, 400.0),
            BoardingStep::StartExit { leave_flags: LEAVE_FLAGS_BAILOUT }
        );
        assert_eq!(
            fast_vb.step(BoardingObs { want_in_vehicle: false, in_target_seat: false, in_any_vehicle: true, vehicle_speed: 14.0, ..base }, 400.0 + EXIT_TIMEOUT_MS),
            BoardingStep::FinishExit { warp_out: true, cancel_entry: false }
        );
    }

    #[test]
    fn downed_stand_in_stays_as_body_revives_in_place_nearby_and_recreates_only_when_far() {
        assert!(!remote_is_downed(0, 0));
        assert!(remote_is_downed(pflag::DEAD, 0));
        assert!(remote_is_downed(0, 1)); // Downed
        assert!(remote_is_downed(0, 2)); // Reviving
        assert!(remote_is_downed(0, 3)); // Dead

        let body = Some([100.0, 200.0, 10.0]);
        assert_eq!(downed_transition(false, true, true, body, [100.0, 200.0, 10.0]), DownedAction::Down);
        assert_eq!(downed_transition(true, true, true, body, [100.0, 200.0, 10.0]), DownedAction::StayDown);
        // Revived within 20.0 m -> ReviveInPlace without destroying the stand-in!
        assert_eq!(downed_transition(true, false, true, body, [101.5, 200.5, 10.0]), DownedAction::ReviveInPlace);
        // Respawned > 20.0 m away (hospital / far spawn) -> RecreateFar.
        assert_eq!(downed_transition(true, false, true, body, [150.0, 200.0, 10.0]), DownedAction::RecreateFar);
        // Missing entity -> RecreateFar.
        assert_eq!(downed_transition(true, false, false, body, [100.0, 200.0, 10.0]), DownedAction::RecreateFar);
    }

    #[test]
    fn standing_on_deck_detects_boats_and_trucks_and_stays_glued_while_moving_and_turning() {
        let boat_h0 = 0.0f32; // facing North (+Y)
        let boat_p0 = [100.0, 200.0, 1.0];
        // Player standing 2.5 m forward of boat center, 0.4 m starboard, +0.9 m up on deck.
        let ped_p0 = [100.4, 202.5, 1.9];
        let cands = [
            DeckCandidate { net_id: 7, is_boat: true, pos: boat_p0, heading: boat_h0 },
            DeckCandidate { net_id: 8, is_boat: false, pos: [100.0, 200.0, 1.0], heading: 0.0 },
        ];
        // Swimming or ragdolled or seated never triggers ON_DECK.
        assert_eq!(detect_standing_on_deck(ped_p0, false, false, false, &cands), None);
        assert_eq!(detect_standing_on_deck(ped_p0, true, true, false, &cands), None);
        assert_eq!(detect_standing_on_deck(ped_p0, true, false, true, &cands), None);
        // Standing beside boat at water level (dz < 0.15) does not trigger ON_DECK.
        assert_eq!(detect_standing_on_deck([100.4, 202.5, 1.05], true, false, false, &cands), None);
        // Standing on deck 7.0 m from boat center triggers for Boat (< 8.5 m) but NOT for a Car (< 5.5 m).
        let long_boat = [DeckCandidate { net_id: 7, is_boat: true, pos: boat_p0, heading: boat_h0 }];
        let car_only = [DeckCandidate { net_id: 8, is_boat: false, pos: boat_p0, heading: boat_h0 }];
        assert!(detect_standing_on_deck([100.0, 207.0, 1.9], true, false, false, &long_boat).is_some());
        assert_eq!(detect_standing_on_deck([100.0, 207.0, 1.9], true, false, false, &car_only), None);

        // Exact local offset extraction.
        let (nid, local_off) = detect_standing_on_deck(ped_p0, true, false, false, &long_boat).unwrap();
        assert_eq!(nid, 7);
        assert!((local_off[0] - 0.4).abs() < 1e-4);
        assert!((local_off[1] - 2.5).abs() < 1e-4);
        assert!((local_off[2] - 0.9).abs() < 1e-4);

        // 135 ms later, boat moved 30 m ahead AND turned 90° CCW to face West (-X, heading = PI/2).
        // Starboard (local +X) now points North (+Y); Bow (local +Y) now points West (-X).
        let boat_p1 = [90.0, 230.0, 1.2];
        let boat_h1 = std::f32::consts::FRAC_PI_2;
        let locked_from_local = deck_local_to_world(boat_p1, boat_h1, local_off);
        let locked_from_delta = deck_world_target(boat_p1, boat_h1, boat_p0, boat_h0, ped_p0);
        let expected = [90.0 - 2.5, 230.0 + 0.4, 1.2 + 0.9];
        assert!(far(locked_from_local, expected) < 1e-3, "local->world glued to turning boat: {locked_from_local:?}");
        assert!(far(locked_from_delta, expected) < 1e-3, "delta->world glued to turning boat: {locked_from_delta:?}");
    }
    #[test]
    fn a_fast_boat_seats_its_passenger_directly_and_never_walks_it_through_the_water() {
        let base = BoardingObs {
            want_in_vehicle: true,
            vehicle_net_id: 4,
            seat: 0,
            vehicle_present: true,
            in_target_seat: false,
            getting_in: false,
            in_any_vehicle: false,
            dist_to_vehicle: Some(4.0),
            vehicle_speed: 0.5,
            gap_to_slot: 0.5,
            is_boat: true,
            swimming: false,
        };
        // A docked boat: the normal animated entry.
        assert!(matches!(VehicleBoarding::default().step(base, 0.0), BoardingStep::StartEnter { .. }));
        // Pulling away at 3 m/s (a car would still animate up to 9 m/s): seated directly.
        assert_eq!(
            VehicleBoarding::default().step(BoardingObs { vehicle_speed: 3.0, ..base }, 0.0),
            BoardingStep::SeatImmediate { net_id: 4, seat: 0 }
        );
        assert!(matches!(VehicleBoarding::default().step(BoardingObs { vehicle_speed: 3.0, is_boat: false, ..base }, 0.0), BoardingStep::StartEnter { .. }));
        // Swimming next to it: seated directly.
        assert_eq!(
            VehicleBoarding::default().step(BoardingObs { swimming: true, ..base }, 0.0),
            BoardingStep::SeatImmediate { net_id: 4, seat: 0 }
        );
    }

    #[test]
    fn deck_lock_holds_exactly_on_a_fast_boat_and_blends_only_when_drifting() {
        let deck = [100.0, 50.0, 2.0];
        let behind = [100.0, 48.2, 2.0];
        // 25 m/s: exactly on the deck point, never 1.8 m behind the stern.
        assert_eq!(deck_lock_pos(Some(behind), deck, 25.0), Some(deck));
        assert_eq!(deck_lock_pos(None, deck, 1.3), Some(deck));
        // Drifting at 0.8 m/s: the gentle blend.
        let p = deck_lock_pos(Some(behind), deck, 0.8).unwrap();
        assert!(p[1] > behind[1] && p[1] < deck[1]);
        // Docked: walks on deck normally.
        assert_eq!(deck_lock_pos(Some(behind), deck, 0.1), None);
    }

    #[test]
    fn deck_local_to_world_3d_tracks_pitch_roll_yaw_and_falls_back_on_nan() {
        let origin = [50.0, 120.0, 4.0];
        let off = [0.8, 3.0, 1.0];

        // Level attitude (pitch = 0, roll = 0) matches 2D yaw transform exactly.
        let yaw = 1.15f32;
        let flat_3d = deck_local_to_world_3d(origin, [0.0, 0.0, yaw], off);
        let flat_2d = deck_local_to_world(origin, yaw, off);
        assert!(far(flat_3d, flat_2d) < 1e-5);

        // Bow pitched up (+30 deg) facing North (yaw = 0): forward +3.0 m rises in Z.
        let pitch = std::f32::consts::FRAC_PI_6;
        let pitched = deck_local_to_world_3d(origin, [pitch, 0.0, 0.0], [0.0, 3.0, 0.0]);
        assert!((pitched[0] - origin[0]).abs() < 1e-5);
        assert!((pitched[1] - (origin[1] + 3.0 * pitch.cos())).abs() < 1e-5);
        assert!((pitched[2] - (origin[2] + 3.0 * pitch.sin())).abs() < 1e-5);

        // Starboard roll (+30 deg) facing North: starboard (+X) dips in Z while +Z tilts starboard.
        let roll = std::f32::consts::FRAC_PI_6;
        let rolled = deck_local_to_world_3d(origin, [0.0, roll, 0.0], [2.0, 0.0, 1.0]);
        assert!((rolled[0] - (origin[0] + 2.0 * roll.cos() + 1.0 * roll.sin())).abs() < 1e-5);
        assert!((rolled[2] - (origin[2] - 2.0 * roll.sin() + 1.0 * roll.cos())).abs() < 1e-5);

        // Full 3D rotation is rigid (distance from vehicle origin is invariant).
        let full = deck_local_to_world_3d(origin, [0.28, -0.22, 2.1], off);
        assert!((far(full, origin) - far(off, [0.0; 3])).abs() < 1e-4);

        // Non-finite pitch/roll falls back cleanly to 2D yaw transform.
        let fallback = deck_local_to_world_3d(origin, [f32::NAN, 0.2, yaw], off);
        assert!(far(fallback, flat_2d) < 1e-5);
    }

}
