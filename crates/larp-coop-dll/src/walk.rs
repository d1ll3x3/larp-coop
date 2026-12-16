//! Smooth on-foot stand-in movement and protagonist selection (v2 Phase 1).
//!
//! Pure logic driven by interpolated [`RemotePlayerSlot`] snapshots from
//! `coop-client`. Climbs (`pflag::CLIMBING`) are copied with `TASK_CLIMB` only
//! through [`StanceController::step_climb`]: a rising edge, a 1.5 s cooldown and a
//! [`MoveGuard`] (never on a ped already climbing, jumping, falling, ragdolled,
//! swimming, seated or dead), so the task pool is never flooded.

use coop_ipc::RemotePlayerSlot;
use coop_proto::{mflag, pflag};

pub type Vec3 = [f32; 3];

pub const ANY_HEADING: f32 = 40_000.0;
pub const TURN: f32 = 0.2;
pub const STAND_WITHIN_M: f32 = 0.28;
pub const STAND_SPEED: f32 = 0.25;
pub const STAND_TURN: f32 = 0.28;
pub const LEAD_MAX_M: f32 = 5.5;
pub const STUCK_GAP_M: f32 = 1.5;
/// Closer blocked-settle gap (m) above `LEAVE_STAND_M` (`0.45 m`) where a ped blocked by a railing or doorframe still recovers.
pub const STUCK_CLOSE_GAP_M: f32 = 0.45;
pub const STUCK_MOVED_M: f32 = 0.3;
/// Close-band progress credit (m) so legitimate short settles (`0.72 -> 0.46 m`) reset the anchor while micro-oscillation still recovers.
pub const STUCK_CLOSE_MOVED_M: f32 = 0.22;
/// Vertical error window (m) ignored by `FootWalker` (`LEAVE_STAND_DZ_M`) so sloped curbs never false-arm 3D stuck recovery.
pub const STUCK_SLOPE_IGNORE_DZ_M: f32 = 0.65;
/// Vertical elevation gain (m) toward the target floor that counts as genuine stair progress on switchback/spiral stairs.
pub const STUCK_STAIR_PROGRESS_DZ_M: f32 = 0.25;
/// Live ped horizontal speed (m/s) and sustained displacement (m) crediting curved paths / obstacle skirting without drifting far away.
pub const STUCK_CURVE_SPEED_MS: f32 = 0.55;
pub const STUCK_CURVE_MOVED_M: f32 = 1.25;
pub const STUCK_CURVE_MAX_DRIFT_M: f32 = 0.90;
/// Ped-capsule collision suppression radii (m) when another friendly ped physically occupies `target` in doorways/elevators.
pub const STUCK_CAPSULE_OCCUPIED_M: f32 = 0.85;
pub const STUCK_CAPSULE_CLEAR_M: f32 = 1.05;
pub const STUCK_CAPSULE_MAX_DZ_M: f32 = 1.2;
pub const STUCK_MS: f64 = 1500.0;
/// Longer patience (ms) inside the `0.45..1.49 m` close-settle band so normal settling/turning never false-warps.
pub const STUCK_CLOSE_MS: f64 = 2_400.0;
/// Faster stuck recovery (ms) when separated vertically across floors/stairs (`|dz| >= 1.35 m`).
pub const STUCK_FLOOR_MS: f64 = 750.0;
pub const STUCK_FLOOR_DZ_M: f32 = 1.35;
/// Minimum cooldown (ms) after a relocation before `StuckWatch` can fire another stuck warp.
pub const STUCK_RELOCATE_COOLDOWN_MS: f64 = 1_500.0;
/// Grace window (ms) after leaving a vehicle or deck during which stuck recovery is suppressed.
pub const POST_VEH_EXIT_GRACE_MS: f64 = 1_800.0;
/// Brief hold (ms) after `IsPedInAnyVehicle` flips false so the door-step-out / roll tail of `CTaskExitVehicle` finishes natively.
pub const EXIT_SETTLE_HOLD_MS: f64 = 350.0;
/// Expanded soft/hard warp radius (m) during post-vehicle-exit grace so bailout tumbles never snap back prematurely.
pub const EXIT_GRACE_WARP_M: f32 = 28.0;
/// Gap threshold (m) below which `LargeGapRecovery` holds off during post-vehicle-exit grace (true cross-map teleports still recover).
pub const EXIT_GRACE_HARD_TP_M: f32 = 45.0;
pub const STUCK_LOG_MS: f64 = 5000.0;
/// Maximum distance (m) at which melee playback may hold on-foot catch-up (farther walks/warps first).
pub const MELEE_CATCHUP_MAX_GAP_M: f32 = 3.0;
/// Elastic on-foot horizontal velocity assist window (m) for tight tracking without cutting leg anims.
pub const FOOT_ASSIST_MIN_GAP_M: f32 = 0.14;
pub const FOOT_ASSIST_MAX_GAP_M: f32 = 8.0;
pub const FOOT_ASSIST_MAX_DZ_M: f32 = 2.1;
pub const FOOT_ASSIST_KP: f32 = 4.5;
pub const FOOT_ASSIST_BLEND: f32 = 0.72;
pub const FOOT_ASSIST_MAX_SPEED_MS: f32 = 9.5;
/// Gap (m) above which horizontal velocity assist still gently closes residual stopping lag.
pub const FOOT_ASSIST_STOP_GAP_M: f32 = 0.25;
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
pub const CROUCH_SETTLE_M: f32 = 1.40;
/// Speed threshold (m/s) below which stationary crouch (`TASK_DUCK`) holds walk tasks when
/// no movement clipset override is active.
pub const CROUCH_STILL_SPEED_MS: f32 = 1.35;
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
/// A new walk to the door (`TASK_ENTER_VEHICLE`) only starts while the vehicle is this slow
/// (m/s): a car already driving off seats its occupant directly. Once the walk has begun, it
/// is kept up to [`BOARD_MAX_VEH_SPEED_MS`] so a car rolling as they climb in does not abort it.
pub const BOARD_START_MAX_SPEED_MS: f32 = 4.5;
/// Elapsed boarding duration (ms) after which `SetPedIntoVehicle` seats the stand-in directly.
pub const BOARD_FALLBACK_MS: f64 = 4_800.0;
/// Elapsed interior seat-shuffle duration (ms) after which `SetPedIntoVehicle` completes the seat swap directly.
pub const SHUFFLE_FALLBACK_MS: f64 = 2_000.0;
/// Maximum duration (ms) to wait for animated `TASK_LEAVE_VEHICLE` before warping beside `slot.pos`.
pub const EXIT_TIMEOUT_MS: f64 = 3_200.0;
/// Maximum gap (m) from `slot.pos` allowed while waiting for normal low-speed `TASK_LEAVE_VEHICLE` to finish.
pub const EXIT_MAX_GAP_M: f32 = 16.0;
/// Larger gap allowance (m) during high-speed bailouts (`> BOARD_MAX_VEH_SPEED_MS`) so `TASK_LEAVE_VEHICLE(4160)` animates cleanly.
pub const EXIT_BAILOUT_MAX_GAP_M: f32 = 35.0;
/// `TASK_LEAVE_VEHICLE` flag for normal door/climb exit.
pub const LEAVE_FLAGS_NORMAL: i32 = 0;
/// `TASK_LEAVE_VEHICLE` flag for high-speed jump/bail out (`> 9.0 m/s`).
pub const LEAVE_FLAGS_BAILOUT: i32 = 4_160;
/// Maximum horizontal distance (m) from a ground/air vehicle origin to count as standing on
/// its roof or truck bed (tightened so nearby porches, curbs, and stairs never trigger `ON_DECK`).
pub const DECK_HORIZ_MAX_M: f32 = 2.4;
/// Maximum horizontal distance (m) from a boat origin to count as standing on deck.
pub const DECK_BOAT_HORIZ_MAX_M: f32 = 8.5;
/// Minimum vertical offset above a boat origin (m) to count as standing on deck.
pub const DECK_DZ_MIN_M: f32 = 0.15;
/// Maximum vertical offset above a boat origin (m) to count as standing on deck.
pub const DECK_DZ_MAX_M: f32 = 3.2;
/// Vertical offset window above a ground vehicle origin (m) for roof / truck-bed standing.
pub const DECK_GROUND_DZ_MIN_M: f32 = 0.45;
pub const DECK_GROUND_DZ_MAX_M: f32 = 2.2;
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
        lead_s: 0.60,
        lead_min_m: 1.0,
        every_ms: 50.0,
        retell_m: 0.22,
        walk_ms: 1.75,
        run_ms: 4.2,
        sprint_ms: 7.0,
        catch_up: 0.95,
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
    if speed >= STAND_SPEED {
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
        let blend = (base + (behind * tune.catch_up).clamp(-0.35, 1.5)).clamp(1.0, 3.0);
        return Some(blend);
    }
    let off = far(here, slot.pos);
    (off > STAND_WITHIN_M).then_some(if off > 4.0 {
        2.6
    } else if off > 1.6 {
        1.85
    } else {
        1.0
    })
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
    if speed >= STAND_SPEED {
        let way = if vel_speed > STAND_SPEED {
            [slot.vel[0] / vel_speed, slot.vel[1] / vel_speed]
        } else {
            [-slot.heading.sin(), slot.heading.cos()]
        };
        let lead = (speed * tune.lead_s).clamp(tune.lead_min_m, LEAD_MAX_M);
        let lead_z = if slot.vel[2].is_finite() {
            (slot.vel[2] * (lead / speed.max(0.5))).clamp(-1.5, 1.5)
        } else {
            0.0
        };
        let to = [slot.pos[0] + way[0] * lead, slot.pos[1] + way[1] * lead, slot.pos[2] + lead_z];
        let pace = move_blend(slot, here, tune).unwrap_or(1.0);
        return Some(Walk { to, pace: (pace * 4.0).round() / 4.0, heading: ANY_HEADING });
    }
    let off = far(here, slot.pos);
    (off > STAND_WITHIN_M || turn(facing, slot.heading) > TURN).then_some(Walk {
        to: slot.pos,
        pace: if off > 4.0 {
            2.5
        } else if off > 1.6 {
            1.75
        } else {
            1.0
        },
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
    let still = (slot.flags & pflag::PAUSED != 0) || speed < STAND_SPEED;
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

#[derive(Debug, Clone, Copy, PartialEq)]
struct StuckAnchor {
    at: Vec3,
    target_at: Vec3,
    start_gap: f32,
    since: f64,
}

/// Live observations fed to [`StuckWatch::step_observed`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StuckObs {
    pub here: Vec3,
    pub target: Vec3,
    pub walking: bool,
    /// Live stand-in horizontal ground speed (m/s) when available (`GET_ENTITY_VELOCITY`).
    pub live_speed: Option<f32>,
    /// Friendly ped capsule position (e.g. local player) that may physically occupy `target`.
    pub blocker_pos: Option<Vec3>,
}

/// Effective on-foot warp radius (m), expanded during combat footwork and post-vehicle-exit grace.
pub fn effective_warp_limit(base_warp_m: f32, combat_paused: bool, veh_grace_active: bool) -> f32 {
    let mut limit = base_warp_m;
    if combat_paused {
        limit = limit.max(MELEE_WARP_M);
    }
    if veh_grace_active {
        limit = limit.max(EXIT_GRACE_WARP_M);
    }
    limit
}

/// Whether `LargeGapRecovery` teleports should hold off during post-vehicle-exit grace
/// (suppresses high-speed bailout drift below [`EXIT_GRACE_HARD_TP_M`] while allowing true cross-map teleports).
pub fn suppress_large_gap_during_veh_grace(gap: f32, veh_grace_active: bool) -> bool {
    veh_grace_active && gap.is_finite() && gap < EXIT_GRACE_HARD_TP_M
}

/// Whether curb-assist `TASK_CLIMB` is permitted in `OnFootMode::Locomotion`.
pub const fn allow_curb_assist(near_vehicle: bool, veh_grace_active: bool) -> bool {
    !near_vehicle && !veh_grace_active
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StuckWatch {
    anchor: Option<StuckAnchor>,
    logged_ms: Option<f64>,
    paused_until: f64,
    cooldown_until: f64,
    veh_grace_until: f64,
    pub unlogged: u32,
}

impl Default for StuckWatch {
    fn default() -> Self {
        Self {
            anchor: None,
            logged_ms: None,
            paused_until: f64::MIN,
            cooldown_until: f64::MIN,
            veh_grace_until: f64::MIN,
            unlogged: 0,
        }
    }
}

fn forward_progress(disp: Vec3, origin: Vec3, goal: Vec3) -> f32 {
    let to_goal = [goal[0] - origin[0], goal[1] - origin[1], goal[2] - origin[2]];
    let dist = (to_goal[0] * to_goal[0] + to_goal[1] * to_goal[1] + to_goal[2] * to_goal[2]).sqrt();
    if dist <= 1e-4 || !dist.is_finite() {
        return 0.0;
    }
    (disp[0] * to_goal[0] + disp[1] * to_goal[1] + disp[2] * to_goal[2]) / dist
}

impl StuckWatch {
    /// A combat action (or a boarding) plays now: no stuck recovery until
    /// [`STUCK_COMBAT_GRACE_MS`] after it ends, and the anchor starts over.
    pub fn pause_for_action(&mut self, now: f64) {
        self.anchor = None;
        if now.is_finite() {
            self.paused_until = self.paused_until.max(now + STUCK_COMBAT_GRACE_MS);
        }
    }

    /// Whether a combat action (or its grace) holds stuck recovery now.
    pub fn paused(&self, now: f64) -> bool {
        now.is_finite() && now < self.paused_until
    }

    /// Suppresses stuck recovery briefly while leaving a vehicle or deck so
    /// `TASK_LEAVE_VEHICLE` is never interrupted by a sideways relocation.
    pub fn pause_for_vehicle_exit(&mut self, now: f64) {
        self.anchor = None;
        if now.is_finite() {
            self.veh_grace_until = self.veh_grace_until.max(now + POST_VEH_EXIT_GRACE_MS);
        }
    }

    /// Whether post-vehicle-exit grace is currently suppressing stuck recovery.
    pub fn vehicle_grace_active(&self, now: f64) -> bool {
        now.is_finite() && now < self.veh_grace_until
    }

    /// Records an external relocation (soft/hard warp or climb settle) so stuck recovery
    /// does not immediately chain a consecutive warp on the next ticks.
    pub fn note_relocate(&mut self, now: f64) {
        self.anchor = None;
        if now.is_finite() {
            self.cooldown_until = self.cooldown_until.max(now + STUCK_RELOCATE_COOLDOWN_MS);
        }
    }

    pub fn step(&mut self, here: Vec3, target: Vec3, walking: bool, now: f64) -> bool {
        self.step_observed(StuckObs { here, target, walking, live_speed: None, blocker_pos: None }, now)
    }

    pub fn step_observed(&mut self, obs: StuckObs, now: f64) -> bool {
        let StuckObs { here, target, walking, live_speed, blocker_pos } = obs;
        if !now.is_finite() || !here.iter().chain(target.iter()).all(|c| c.is_finite()) {
            self.anchor = None;
            return false;
        }
        if now < self.paused_until || now < self.veh_grace_until || now < self.cooldown_until {
            self.anchor = None;
            return false;
        }
        let gap_xy = far_xy(here, target);
        let dz = target[2] - here[2];
        let gap_3d = far(here, target);
        // Align with FootWalker (`LEAVE_STAND_DZ_M = 0.65 m`): ignore vertical slope/curb offset <= 0.65 m.
        let effective_gap = if dz.abs() <= STUCK_SLOPE_IGNORE_DZ_M { gap_xy } else { gap_3d };
        if !walking || !effective_gap.is_finite() || effective_gap < STUCK_CLOSE_GAP_M {
            self.anchor = None;
            return false;
        }
        // Two adult ped capsules naturally hold ~0.65-0.95 m separation when sharing a doorway/elevator:
        // do not warp onto a target physically occupied by the local player's capsule.
        if effective_gap < STUCK_GAP_M
            && gap_xy <= STUCK_CAPSULE_CLEAR_M
            && let Some(blocker) = blocker_pos
            && blocker.iter().all(|c| c.is_finite())
            && far_xy(blocker, target) <= STUCK_CAPSULE_OCCUPIED_M
            && (blocker[2] - target[2]).abs() <= STUCK_CAPSULE_MAX_DZ_M
        {
            self.anchor = None;
            return false;
        }
        let Some(anchor) = self.anchor else {
            self.anchor = Some(StuckAnchor { at: here, target_at: target, start_gap: gap_3d, since: now });
            return false;
        };
        if now < anchor.since {
            self.anchor = Some(StuckAnchor { at: here, target_at: target, start_gap: gap_3d, since: now });
            return false;
        }
        // Reset the timer only on genuine progress:
        // 1) Direct forward projection toward the anchor or current target (tighter 0.22 m credit in close band);
        // 2) Vertical stair climb progress toward the target floor (handles 180-deg switchback & spiral stairs);
        // 3) Active curve/prop skirting at real walking speed without drifting steadily away from target.
        let disp = [here[0] - anchor.at[0], here[1] - anchor.at[1], here[2] - anchor.at[2]];
        let move_thresh = if effective_gap >= STUCK_GAP_M { STUCK_MOVED_M } else { STUCK_CLOSE_MOVED_M };
        let progress_old = forward_progress(disp, anchor.at, anchor.target_at);
        let progress_cur = forward_progress(disp, anchor.at, target);
        let target_dz = target[2] - anchor.at[2];
        let stair_z_progress = target_dz.abs() > STUCK_SLOPE_IGNORE_DZ_M
            && (disp[2] * target_dz.signum()) >= STUCK_STAIR_PROGRESS_DZ_M;
        let moved_xy = disp[0].hypot(disp[1]);
        let curve_skirting = live_speed.is_some_and(|s| s.is_finite() && s >= STUCK_CURVE_SPEED_MS)
            && moved_xy >= STUCK_CURVE_MOVED_M
            && gap_3d <= anchor.start_gap + STUCK_CURVE_MAX_DRIFT_M;
        if progress_old >= move_thresh || progress_cur >= move_thresh || stair_z_progress || curve_skirting {
            self.anchor = Some(StuckAnchor { at: here, target_at: target, start_gap: gap_3d, since: now });
            return false;
        }
        let limit_ms = if dz.abs() >= STUCK_FLOOR_DZ_M && gap_3d >= 2.2 {
            STUCK_FLOOR_MS
        } else if effective_gap >= STUCK_GAP_M {
            STUCK_MS
        } else {
            STUCK_CLOSE_MS
        };
        if now - anchor.since < limit_ms {
            return false;
        }
        self.anchor = None;
        self.cooldown_until = now + STUCK_RELOCATE_COOLDOWN_MS;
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

/// Whether a stand-in is too far from its player to play melee swings in place
/// (walk or warp beside the player/bag first so swings never play 11 m away upstairs).
pub fn melee_too_far(here: Vec3, target: Vec3) -> bool {
    let g = far(here, target);
    g.is_finite() && g > MELEE_CATCHUP_MAX_GAP_M
}

/// Maximum distance (m) for build `1.0.2.1` `PedSetCoordsNoOffset_Inner` (`0x59bf440`)
/// to update position + physics capsule WITHOUT cancelling active tasks or animations.
pub const SOFT_CONVERGE_MAX_GAP_M: f32 = 19.5;

/// Gentle horizontal velocity assist for a walking/running stand-in on foot:
/// trims locomotion inertia lag down toward centimeters while preserving live
/// vertical velocity `current_vel[2]` and full leg animations.
pub fn on_foot_vel_assist(here: Vec3, current_vel: Vec3, slot: &RemotePlayerSlot) -> Option<Vec3> {
    if slot.flags & (pflag::PAUSED | pflag::DEAD | pflag::IN_VEHICLE | pflag::ON_DECK) != 0 {
        return None;
    }
    if !here.iter().chain(current_vel.iter()).chain(slot.pos.iter()).chain(slot.vel.iter()).all(|c| c.is_finite()) {
        return None;
    }
    let dx = slot.pos[0] - here[0];
    let dy = slot.pos[1] - here[1];
    let dz = (slot.pos[2] - here[2]).abs();
    let gap_xy = dx.hypot(dy);
    let remote_speed = slot.vel[0].hypot(slot.vel[1]).max(slot.move_speed);
    if remote_speed < 0.25 && gap_xy < FOOT_ASSIST_STOP_GAP_M {
        return None;
    }
    if !(FOOT_ASSIST_MIN_GAP_M..=FOOT_ASSIST_MAX_GAP_M).contains(&gap_xy) || dz > FOOT_ASSIST_MAX_DZ_M {
        return None;
    }
    let mut vx = slot.vel[0] + dx * FOOT_ASSIST_KP;
    let mut vy = slot.vel[1] + dy * FOOT_ASSIST_KP;
    let mag = vx.hypot(vy);
    if mag > FOOT_ASSIST_MAX_SPEED_MS {
        let s = FOOT_ASSIST_MAX_SPEED_MS / mag;
        vx *= s;
        vy *= s;
    }
    let bx = current_vel[0] + (vx - current_vel[0]) * FOOT_ASSIST_BLEND;
    let by = current_vel[1] + (vy - current_vel[1]) * FOOT_ASSIST_BLEND;
    Some([bx, by, current_vel[2]])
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
    ExtraNpc,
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
    choose_model_with_extra(remote, remote_role, 0, secondary, local, local_role, prefer_role_model)
}

/// Selects the stand-in model for a remote peer.
///
/// For 3rd/4th extra (`ROLE_ANY`) peers, never spawns a story protagonist (`MODEL_PRIMARY` /
/// `MODEL_SECONDARY`) or copies `local`/`secondary` when `extra_fallback` is a verified
/// non-protagonist NPC model (preventing duplicate protagonists during join or hospital respawn).
pub fn choose_model_with_extra(
    remote: (u64, u32),
    remote_role: u8,
    extra_fallback: u64,
    secondary: Option<(u64, u32)>,
    local: (u64, u32),
    local_role: u8,
    prefer_role_model: bool,
) -> (u64, u32, ModelFrom) {
    use crate::protagonist::{
        ROLE_ANY, complement, is_non_protagonist_playable_model, is_playable_model, known_model_for_role,
        known_role_for_model,
    };
    if remote_role == ROLE_ANY {
        if is_non_protagonist_playable_model(remote.0) {
            return (remote.0, remote.1, ModelFrom::Remote);
        }
        if prefer_role_model && is_non_protagonist_playable_model(extra_fallback) {
            return (extra_fallback, 0, ModelFrom::ExtraNpc);
        }
    }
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

/// Continuous alive confirmation (ms) required before standing a collapsed stand-in back
/// up in place (`<= IN_PLACE_REVIVE_MAX_M`) when the transition did not come from a completed
/// teammate revive (`revive == 2`). Absorbs 1-tick death/fade/role-switch flickers while keeping
/// far hospital respawns (`> 20 m`) and real teammate revives instantaneous (0 ms).
pub const DOWNED_REVIVE_DEBOUNCE_MS: f64 = 300.0;

/// Debounced mirror-side downed/revive transition latch preventing single-tick `DEAD = 0`
/// flickers from standing a collapsed remote stand-in up and sliding it across the ground.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DownedMirrorLatch {
    downed: bool,
    last_revive: u8,
    alive_since_ms: Option<f64>,
}

impl DownedMirrorLatch {
    pub fn is_downed(&self) -> bool {
        self.downed
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn step(
        &mut self,
        flags: u16,
        revive: u8,
        entity_exists: bool,
        here: Option<Vec3>,
        target_pos: Vec3,
        now: f64,
    ) -> DownedAction {
        let raw_downed = remote_is_downed(flags, revive);
        if !self.downed {
            self.last_revive = revive;
            if raw_downed {
                self.downed = true;
                self.alive_since_ms = None;
                return DownedAction::Down;
            }
            return DownedAction::None;
        }
        if raw_downed {
            self.last_revive = revive;
            self.alive_since_ms = None;
            return DownedAction::StayDown;
        }
        // Raw state reports alive while stand-in is collapsed.
        if !entity_exists || here.is_none_or(|h| far(h, target_pos) > IN_PLACE_REVIVE_MAX_M) {
            self.downed = false;
            self.last_revive = revive;
            self.alive_since_ms = None;
            return DownedAction::RecreateFar;
        }
        if self.last_revive == 2 {
            // Teammate revive just completed: stand up immediately without debounce.
            self.downed = false;
            self.last_revive = revive;
            self.alive_since_ms = None;
            return DownedAction::ReviveInPlace;
        }
        let since = *self.alive_since_ms.get_or_insert(now);
        if now - since < DOWNED_REVIVE_DEBOUNCE_MS {
            return DownedAction::StayDown;
        }
        self.downed = false;
        self.last_revive = revive;
        self.alive_since_ms = None;
        DownedAction::ReviveInPlace
    }
}

/// Returns `true` when short-range stand-in teleport / stuck relocation must be suppressed
/// so legitimate physical impulses (downed body, explosion ragdoll knockback, getting-up
/// animation) play out cleanly without sliding or snapping the ped, while still allowing
/// true large-gap teleports (`> LARGE_GAP_M`) once alive.
pub fn should_suppress_standin_relocate(
    downed: bool,
    ragdoll: bool,
    getting_up: bool,
    gap: f32,
) -> bool {
    if downed {
        return true;
    }
    if ragdoll || getting_up {
        return !gap.is_finite() || gap <= LARGE_GAP_M;
    }
    false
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
    pub climbing_ladder: bool,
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
            || self.climbing_ladder
            || self.vaulting
            || self.swimming)
    }

    pub fn allows_crouch(&self) -> bool {
        self.allows_jump()
    }

    /// Climbing out of water onto a ledge/dock is valid even while `swimming`, whereas
    /// generic ground jump/crouch is not.
    pub fn allows_climb(&self) -> bool {
        !(self.dead
            || self.in_vehicle
            || self.ragdoll
            || self.getting_up
            || self.jumping
            || self.falling
            || self.climbing
            || self.climbing_ladder
            || self.vaulting)
    }

    /// Parkour sprint-jump-to-ledge grabs: a remote player can latch onto a wall/ledge while
    /// mid-jump or falling, so `TASK_CLIMB` is allowed to interrupt `jumping` / `falling`.
    pub fn allows_parkour_climb(&self) -> bool {
        !(self.dead
            || self.in_vehicle
            || self.ragdoll
            || self.getting_up
            || self.climbing
            || self.climbing_ladder
            || self.vaulting)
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

/// Pure state machine driving safe jump, crouch and climb playback for one stand-in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StanceController {
    was_jumping: bool,
    was_crouching: bool,
    last_jump_ms: f64,
    jump_hold_until: f64,
    last_duck_ms: f64,
    was_climbing: bool,
    last_climb_ms: f64,
    climb_hold_until_ms: f64,
    pre_climb_pos: Option<Vec3>,
    ladder_since_ms: Option<f64>,
    last_ladder_cmd_ms: f64,
    settle_due_ms: Option<f64>,
    settle_stall_since_ms: Option<f64>,
    stall_since_ms: Option<f64>,
    last_assist_ms: f64,
}

impl Default for StanceController {
    fn default() -> StanceController {
        StanceController {
            was_jumping: false,
            was_crouching: false,
            last_jump_ms: f64::MIN,
            jump_hold_until: f64::MIN,
            last_duck_ms: f64::MIN,
            was_climbing: false,
            last_climb_ms: f64::MIN,
            climb_hold_until_ms: f64::MIN,
            pre_climb_pos: None,
            ladder_since_ms: None,
            last_ladder_cmd_ms: f64::MIN,
            settle_due_ms: None,
            settle_stall_since_ms: None,
            stall_since_ms: None,
            last_assist_ms: f64::MIN,
        }
    }
}

impl StanceController {
    /// Starts over, keeping the climb cooldowns: a reset (a warp, a boarding) never lets
    /// `TASK_CLIMB` be ordered again sooner than [`CLIMB_COOLDOWN_MS`].
    pub fn reset(&mut self) {
        let (last_climb_ms, last_assist_ms) = (self.last_climb_ms, self.last_assist_ms);
        *self = StanceController { last_climb_ms, last_assist_ms, ..StanceController::default() };
    }

    /// Whether a climb was ordered lately or its hold still runs.
    pub fn climb_holding(&self, now: f64) -> bool {
        now < self.climb_hold_until_ms
    }

    /// Whether a jump was ordered lately and its airborne hold still runs.
    pub fn jump_holding(&self, now: f64) -> bool {
        now < self.jump_hold_until
    }

    /// Whether the post-climb settle watcher needs live stand-in ground speed this tick.
    pub fn needs_speed_probe(&self) -> bool {
        self.settle_due_ms.is_some()
    }

    /// Keeps climb/ladder transition state and the grounded pre-climb takeoff spot fresh on
    /// non-climb ticks so consecutive ladders/climbs never inherit stale mount timers and
    /// long (> 1.1 s) climbs still arm post-climb settle when exiting directly to ground locomotion.
    pub fn observe_approach(&mut self, flags: u16, target: Vec3, now: f64) {
        if flags & pflag::CLIMBING != 0 {
            return;
        }
        let fell = self.was_climbing;
        self.was_climbing = false;
        self.ladder_since_ms = None;
        self.last_ladder_cmd_ms = f64::MIN;
        if flags & pflag::SWIMMING != 0 {
            self.settle_due_ms = None;
            self.settle_stall_since_ms = None;
        } else if fell && now.is_finite() {
            self.settle_due_ms = Some(now + CLIMB_SETTLE_DELAY_MS);
            self.settle_stall_since_ms = None;
        }
        if target.iter().all(|c| c.is_finite()) {
            if flags & pflag::JUMPING == 0 {
                self.pre_climb_pos = Some(target);
            } else if let Some(prev) = self.pre_climb_pos
                && target[2] <= prev[2] + CLIMB_PRE_JUMP_MAX_DZ_M
            {
                self.pre_climb_pos = Some([target[0], target[1], prev[2].min(target[2])]);
            }
        }
    }

    /// Climb playback for one tick: records the last grounded takeoff spot while neither
    /// climbing nor jumping, aligns to that takeoff spot and issues `TASK_CLIMB` on a rising
    /// edge of `pflag::CLIMBING` (again after [`CLIMB_COOLDOWN_MS`] while its player still
    /// climbs and the stand-in does not), holds walking while either climbs, waits
    /// [`CLIMB_SETTLE_DELAY_MS`] after climbing/vaulting/falling ends before ever settling
    /// (and only if the stand-in is genuinely stuck behind the obstacle), plus a curb assist.
    pub fn step_climb(&mut self, o: ClimbObs, now: f64) -> ClimbAction {
        let climbing = o.flags & pflag::CLIMBING != 0;
        let ladder = climbing && (o.move_sub & mflag::LADDER != 0);
        let rose = climbing && !self.was_climbing;
        let fell = !climbing && self.was_climbing;
        self.was_climbing = climbing;
        let busy = o.guard.climbing || o.guard.vaulting;
        let settle_busy = busy || o.guard.falling;
        let climbing_out_of_water = o.guard.swimming && o.target[2] - o.here[2] > 0.35;
        let can_start = if ladder || climbing_out_of_water { o.guard.allows_climb() } else { o.guard.allows_jump() };
        let gap_xy = far_xy(o.here, o.target);
        let near = gap_xy.is_finite() && gap_xy < CLIMB_ALIGN_MAX_M;
        let mut act = ClimbAction::default();

        // Remember the player's grounded takeoff spot before CLIMBING begins. During a
        // sprint-jump into a high wall, keep updating horizontal approach right up to
        // the wall face while preserving the lower grounded height.
        if !climbing && o.target.iter().all(|c| c.is_finite()) {
            if o.flags & pflag::JUMPING == 0 {
                self.pre_climb_pos = Some(o.target);
            } else if let Some(prev) = self.pre_climb_pos
                && o.target[2] <= prev[2] + CLIMB_PRE_JUMP_MAX_DZ_M
            {
                self.pre_climb_pos = Some([o.target[0], o.target[1], prev[2].min(o.target[2])]);
            }
        }

        if ladder {
            self.settle_due_ms = None;
            self.settle_stall_since_ms = None;
            self.stall_since_ms = None;
            let on_ladder = o.guard.climbing_ladder;
            // While still farther than `CLIMB_ALIGN_MAX_M` and not yet on the ladder, keep
            // swimming/walking briskly toward it without starting mount retry/fallback timers!
            if !on_ladder && !near {
                self.ladder_since_ms = None;
                return act;
            }
            let since = *self.ladder_since_ms.get_or_insert(now);
            let mut cmd = ladder_command(o.here, o.target, o.vel, o.flags);
            if !on_ladder && cmd.blend == 0.0 && o.target.iter().all(|c| c.is_finite()) {
                // Never issue an initial `TASK_CLIMB_LADDER` mount with `blend = 0.0`: on top-mount
                // descending ladders that immediately triggers a top dismount, and in water it stalls.
                let vz = if o.vel[2].is_finite() { o.vel[2] } else { 0.0 };
                let dz = if o.here[2].is_finite() { o.target[2] - o.here[2] } else { 0.0 };
                let dir: f32 = if o.guard.swimming || (vz >= -0.05 && dz >= -0.10) { 1.0 } else { -1.0 };
                cmd.blend = 1.5;
                cmd.target = [o.target[0], o.target[1], o.target[2] + dir * LADDER_GOAL_LEAD_M];
            }
            if on_ladder {
                // Already natively latched onto the ladder: update `TASK_CLIMB_LADDER` params
                // in-place (0x1440e0890) so UP / DOWN / PAUSE / FAST track smoothly without
                // cancelling the ladder task, and NEVER call `put()` unless 3D gap diverges > 2.5 m.
                if now - self.last_ladder_cmd_ms >= LADDER_UPDATE_MS {
                    act.ladder_cmd = Some(cmd);
                    self.last_ladder_cmd_ms = now;
                }
                let gap_3d = far(o.here, o.target);
                if gap_3d.is_finite() && gap_3d > LADDER_NATIVE_MAX_GAP_M {
                    act.ladder_track = Some(ladder_blend_pos(o.here, o.target));
                }
            } else {
                let elapsed = now - since;
                let first_mount = now - self.last_climb_ms >= CLIMB_COOLDOWN_MS && elapsed < LADDER_RETRY_INSTANT_MS;
                let instant_retry = !first_mount && elapsed >= LADDER_RETRY_INSTANT_MS;
                if can_start && now - self.last_climb_ms >= CLIMB_COOLDOWN_MS && elapsed < LADDER_TRACK_DELAY_MS {
                    cmd.instant = instant_retry;
                    act.climb = true;
                    act.ladder_cmd = Some(cmd);
                    // Only align before mounting when far (> 1.2 m) or on the instant retry;
                    // within 1.2 m let `FindNearestLadder(10 m)` mount naturally without `put()` aborting it.
                    // In water, never lift Z above water surface on mount (that puts a swimming ped mid-air).
                    act.align_to = if first_mount && o.guard.swimming {
                        (gap_xy > LADDER_MOUNT_ALIGN_MIN_M && o.target.iter().all(|c| c.is_finite()))
                            .then_some([o.target[0], o.target[1], o.here[2]])
                    } else if first_mount {
                        (gap_xy > LADDER_MOUNT_ALIGN_MIN_M)
                            .then(|| climb_takeoff_align(o.here, self.pre_climb_pos, o.target))
                            .flatten()
                    } else if (instant_retry || gap_xy > LADDER_MOUNT_ALIGN_MIN_M) && o.target.iter().all(|c| c.is_finite()) {
                        let z = if o.guard.swimming && !instant_retry { o.here[2] } else { o.target[2] };
                        Some([o.target[0], o.target[1], z])
                    } else {
                        None
                    };
                    self.last_climb_ms = now;
                    self.last_ladder_cmd_ms = now;
                    self.climb_hold_until_ms = now + CLIMB_HOLD_MS;
                }
                // Never fire `ladder_track` (`put()`) on the same tick as `act.climb` or right after
                // a mount attempt, otherwise `SetEntityCoordsNoOffset` aborts `TASK_CLIMB_LADDER`.
                if !act.climb
                    && elapsed >= LADDER_TRACK_DELAY_MS
                    && now - self.last_climb_ms >= 900.0
                    && o.target.iter().all(|c| c.is_finite())
                {
                    act.ladder_track = Some(ladder_blend_pos(o.here, o.target));
                }
            }
            act.hold_walk = act.climb || act.ladder_cmd.is_some() || act.ladder_track.is_some() || on_ladder || near || now < self.climb_hold_until_ms;
            return act;
        }
        self.ladder_since_ms = None;
        self.last_ladder_cmd_ms = f64::MIN;

        if climbing {
            self.settle_due_ms = None;
            self.settle_stall_since_ms = None;
            self.stall_since_ms = None;
            let can_parkour = o.guard.allows_parkour_climb() && (!o.guard.swimming || climbing_out_of_water);
            if near && can_parkour && !busy && now - self.last_climb_ms >= CLIMB_COOLDOWN_MS {
                act.climb = true;
                act.align_to = if o.guard.jumping || o.guard.falling {
                    climb_align(o.here, o.target)
                } else if rose {
                    climb_takeoff_align(o.here, self.pre_climb_pos, o.target)
                } else {
                    climb_retry_align(o.here, o.target, o.heading)
                };
                self.last_climb_ms = now;
                self.climb_hold_until_ms = now + CLIMB_HOLD_MS;
                self.jump_hold_until = f64::MIN;
            }
        } else if fell {
            self.settle_due_ms = Some(now + CLIMB_SETTLE_DELAY_MS);
            self.settle_stall_since_ms = None;
        }

        if !climbing
            && let Some(due) = self.settle_due_ms
        {
            if settle_busy {
                // Keep postponing while the stand-in is still physically climbing, vaulting, or landing.
                self.settle_due_ms = Some(now + CLIMB_SETTLE_DELAY_MS);
                self.settle_stall_since_ms = None;
            } else if now >= due {
                let gap = far(o.here, o.target);
                if o.guard.dead || o.guard.in_vehicle || !gap.is_finite() || gap <= CLIMB_SETTLE_M {
                    self.settle_due_ms = None;
                    self.settle_stall_since_ms = None;
                } else if o.actual_speed < CLIMB_SETTLE_STALL_SPEED_MS {
                    let since = *self.settle_stall_since_ms.get_or_insert(now);
                    if now - since >= CLIMB_SETTLE_STALL_MS {
                        act.settle = true;
                        self.settle_due_ms = None;
                        self.settle_stall_since_ms = None;
                        self.climb_hold_until_ms = f64::MIN;
                    }
                } else {
                    // Moving smoothly on foot toward its player (no premature teleport!).
                    self.settle_stall_since_ms = None;
                    if gap < CLIMB_SETTLE_WALK_MAX_M && now - due >= CLIMB_SETTLE_EXPIRE_MS {
                        self.settle_due_ms = None;
                    }
                }
            }
        }

        // Curb / low-wall assist: only without the flag, while walking and stalled in front of a step,
        // and never while the remote player is briskly running on stairs/porches.
        let remote_brisk = o.vel[0].hypot(o.vel[1]) > 2.2;
        if !climbing && !busy && !act.settle && !remote_brisk && o.walking && curb_candidate(o.here, o.target) && o.actual_speed < CURB_STALL_SPEED_MS {
            let since = *self.stall_since_ms.get_or_insert(now);
            if now - since >= CURB_STALL_MS
                && now - self.last_assist_ms >= CURB_COOLDOWN_MS
                && now - self.last_climb_ms >= CLIMB_COOLDOWN_MS
                && can_start
                && !o.guard.swimming
            {
                act.climb = true;
                act.assist = true;
                self.last_assist_ms = now;
                self.last_climb_ms = now;
                self.climb_hold_until_ms = now + CLIMB_HOLD_MS;
                self.stall_since_ms = None;
            }
        } else if !climbing {
            self.stall_since_ms = None;
        }

        act.hold_walk = act.climb || busy || (climbing && near) || now < self.climb_hold_until_ms;
        act
    }

    pub fn step(&mut self, flags: u16, speed: f32, near: bool, guard: MoveGuard, now: f64) -> StanceAction {
        self.step_with_clipset(flags, speed, near, guard, false, now)
    }

    /// Jump and crouch step aware of an active crouch movement clipset (`SET_PED_MOVEMENT_CLIPSET`):
    /// when a crouch clipset is active and the ped is walking (`speed >= STAND_SPEED`), locomotion
    /// walks natively crouched instead of cancelling movement with stationary `TASK_DUCK`.
    pub fn step_with_clipset(
        &mut self,
        flags: u16,
        speed: f32,
        near: bool,
        guard: MoveGuard,
        has_crouch_clipset: bool,
        now: f64,
    ) -> StanceAction {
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

        // 2. Crouch: with a live crouch movement clipset, let walking run crouched and only
        // hold stationary `TASK_DUCK` when standing still; without a clipset, hold `TASK_DUCK`
        // while stationary/slow (`speed < CROUCH_STILL_SPEED_MS`).
        let duck_speed_limit = if has_crouch_clipset { STAND_SPEED } else { CROUCH_STILL_SPEED_MS };
        if crouching && near && guard.allows_crouch() && speed < duck_speed_limit {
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
        } else if crouching && has_crouch_clipset && self.last_duck_ms != f64::MIN {
            // Transitioning from stationary duck into clipset crouch-walk: release TaskDuck cleanly.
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

/// `TASK_CLIMB` is never ordered again sooner than this on one stand-in (ms): it traps
/// when the task pool runs out, so it is never spammed.
pub const CLIMB_COOLDOWN_MS: f64 = 900.0;
/// After a climb is ordered, walking and standing orders wait this long (ms) so the
/// climb is never cancelled before the title has started it.
pub const CLIMB_HOLD_MS: f64 = 1_100.0;
/// A climb is copied only while the stand-in is this near its player, horizontally (m);
/// farther it keeps walking to catch up instead.
pub const CLIMB_ALIGN_MAX_M: f32 = 4.5;
/// At a climb's start, a stand-in farther than this from its player horizontally (m) is first
/// put at their spot so the title's climb probe meets the same obstacle.
pub const CLIMB_ALIGN_MIN_M: f32 = 0.9;
/// When its player's spot is this much higher (m; already on the wall), the stand-in keeps its own height.
pub const CLIMB_ALIGN_KEEP_Z_M: f32 = 0.6;
/// At a climb's start, align to the recorded grounded takeoff spot when horizontal
/// separation lies inside `(CLIMB_TAKEOFF_MIN_M..=CLIMB_TAKEOFF_MAX_M)`.
pub const CLIMB_TAKEOFF_MIN_M: f32 = 0.25;
pub const CLIMB_TAKEOFF_MAX_M: f32 = 3.5;
/// Grace delay (ms) after `pflag::CLIMBING` clears and the stand-in finishes
/// climbing/vaulting/falling before evaluating post-climb stuck settle.
pub const CLIMB_SETTLE_DELAY_MS: f64 = 1_500.0;
/// After a climb, a stand-in farther than this (m) AND stalled behind the obstacle
/// for [`CLIMB_SETTLE_STALL_MS`] is settled once at its player's spot.
pub const CLIMB_SETTLE_M: f32 = 2.2;
/// Within this distance (m) after the settle delay, a freely walking stand-in catches up on foot.
pub const CLIMB_SETTLE_WALK_MAX_M: f32 = 5.0;
/// Speed threshold (m/s) below which a stand-in after a climb counts as blocked by the obstacle.
pub const CLIMB_SETTLE_STALL_SPEED_MS: f32 = 0.25;
/// Continuous stalled time (ms) after [`CLIMB_SETTLE_DELAY_MS`] before issuing a one-off settle.
pub const CLIMB_SETTLE_STALL_MS: f64 = 900.0;
/// Once the stand-in has been freely walking toward its player this long (ms) after the delay, stop watching.
pub const CLIMB_SETTLE_EXPIRE_MS: f64 = 4_000.0;
/// Maximum vertical rise (m) during a sprint-jump approach that still updates the
/// horizontal pre-climb takeoff point (prevents freezing `pre_climb_pos` 2+ m back
/// from a high wall when jumping into a ledge grab).
pub const CLIMB_PRE_JUMP_MAX_DZ_M: f32 = 0.65;
/// Stand-off distance (m) before a wall face used when repositioning on a climb retry.
pub const CLIMB_RETRY_STANDOFF_M: f32 = 0.55;
/// Grace delay (ms) after `mflag::LADDER` rises before smooth 3D ladder tracking kicks in
/// if the engine's `TASK_CLIMB_LADDER` did not latch onto the ladder natively (long enough
/// that the ped's approach and rung grab finish without premature `SetEntityCoordsNoOffset`).
pub const LADDER_TRACK_DELAY_MS: f64 = 2_200.0;
/// Delay (ms) before retrying `TASK_CLIMB_LADDER` once with `instant = true` if the first
/// natural mount attempt has not latched yet.
pub const LADDER_RETRY_INSTANT_MS: f64 = 1_100.0;
/// Horizontal distance (m) beyond which a stand-in aligns to the ladder entry before mounting.
pub const LADDER_MOUNT_ALIGN_MIN_M: f32 = 1.2;
/// In-place `TASK_CLIMB_LADDER` parameter refresh interval (ms) while natively climbing.
pub const LADDER_UPDATE_MS: f64 = 180.0;
/// Maximum 3D drift (m) tolerated while natively climbing a ladder before gentle correction.
pub const LADDER_NATIVE_MAX_GAP_M: f32 = 2.5;
/// Vertical lead (m) added to `TASK_CLIMB_LADDER`'s `p6` target point so the AI keeps
/// climbing cleanly up or down instead of pausing one rung early.
pub const LADDER_GOAL_LEAD_M: f32 = 2.5;
/// Smooth per-tick blend alpha during fallback 3D ladder tracking (`> 3.5 m` snaps).
pub const LADDER_BLEND_ALPHA: f32 = 0.45;
pub const LADDER_SNAP_M: f32 = 3.5;

/// Verified `TASK_CLIMB_LADDER` (`0x44c_4690`) steering parameters for one tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LadderCmd {
    /// `p1` (`[rsi+0x290]`): move blend ratio (`0.0` pause, `1.5` normal climb, `3.0` fast/slide).
    pub blend: f32,
    /// `p2` (`[rsi+0x29c]`): fast-climb / slide-down flag.
    pub fast: bool,
    /// `p3` (`[rsi+0x29d]`): instant-mount retry flag when initial natural mount did not latch.
    pub instant: bool,
    /// `p6` (`[rsi+0x2b0]`): world climb target coordinate (`Z` drives UP vs DOWN cleanly).
    pub target: Vec3,
}

/// Computes native `TASK_CLIMB_LADDER` speed, fast/slide flag, and vertical lead target
/// from the remote player's live position, vertical velocity, and `pflag::SPRINT`.
pub fn ladder_command(here: Vec3, target: Vec3, vel: Vec3, flags: u16) -> LadderCmd {
    let vz = if vel[2].is_finite() { vel[2] } else { 0.0 };
    let dz = if here[2].is_finite() && target[2].is_finite() { target[2] - here[2] } else { 0.0 };
    let dir: f32 = if vz > 0.15 || dz > 0.25 {
        1.0
    } else if vz < -0.15 || dz < -0.25 {
        -1.0
    } else {
        0.0
    };
    let fast = flags & pflag::SPRINT != 0 || vz.abs() > 2.2;
    let blend = if dir == 0.0 {
        0.0
    } else if fast {
        3.0
    } else {
        1.5
    };
    let goal = if target.iter().all(|c| c.is_finite()) {
        [target[0], target[1], target[2] + dir * LADDER_GOAL_LEAD_M]
    } else {
        [0.0; 3]
    };
    LadderCmd { blend, fast, instant: false, target: goal }
}
/// Curb / low-wall assist: a walking stand-in within `(CURB_GAP_MIN_M..CURB_GAP_MAX_M)`
/// horizontally (m) — ignoring `< 0.65 m` micro-offsets beside parked vehicles ...
pub const CURB_GAP_MIN_M: f32 = 0.65;
pub const CURB_GAP_MAX_M: f32 = 2.0;
/// ... whose player stands this much higher (m; ignores normal 0.40 m porch/stair steps) ...
pub const CURB_DZ_MIN_M: f32 = 0.75;
pub const CURB_DZ_MAX_M: f32 = 2.65;
/// ... and that moves slower than this (m/s) ...
pub const CURB_STALL_SPEED_MS: f32 = 0.35;
/// ... for this long (ms) tries one climb, at most once per cooldown (ms), before stuck recovery warps it.
pub const CURB_STALL_MS: f64 = 950.0;
pub const CURB_COOLDOWN_MS: f64 = 4_500.0;

/// What a stand-in's climb step looks at this tick.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ClimbObs {
    /// Its player's flags (`pflag::CLIMBING`).
    pub flags: u16,
    /// Optional movement sub-state bitmask (`mflag::LADDER`, `mflag::VAULTING`).
    pub move_sub: u8,
    pub guard: MoveGuard,
    /// Where the stand-in is, and where its player is.
    pub here: Vec3,
    pub target: Vec3,
    /// Its player's 3D velocity (m/s), used to detect ladder up/down/slide speed.
    pub vel: Vec3,
    /// Its player's heading (radians) used to align retries flush against high walls.
    pub heading: f32,
    /// A walking order is active.
    pub walking: bool,
    /// The stand-in's own ground speed (m/s).
    pub actual_speed: f32,
}

/// What to do about climbing this tick.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ClimbAction {
    /// Order `TASK_CLIMB` once (copied from its player, or a curb assist).
    pub climb: bool,
    /// The climb is a curb / low-wall assist (no flag seen).
    pub assist: bool,
    /// Put the stand-in here first (horizontally at its player's spot) so the climb meets the obstacle.
    pub align_to: Option<Vec3>,
    /// Native `TASK_CLIMB_LADDER` initial latch or in-place up/down/fast parameter update.
    pub ladder_cmd: Option<LadderCmd>,
    /// Smooth 3D ladder follow target when `mflag::LADDER` is active and native latch did not engage.
    pub ladder_track: Option<Vec3>,
    /// After a climb: put the stand-in at its player's spot (left on the wrong side of a fence).
    pub settle: bool,
    /// Skip walking / stand-still orders (they would abort the climb) and pause stuck recovery.
    pub hold_walk: bool,
}

/// The horizontal distance between two points.
pub fn far_xy(a: Vec3, b: Vec3) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

/// Where a stand-in at `here` is put before copying a climb its player starts at `target`:
/// `None` when it is already near enough (or too far to copy the climb at all).
pub fn climb_align(here: Vec3, target: Vec3) -> Option<Vec3> {
    let gap = far_xy(here, target);
    if !gap.is_finite() || gap <= CLIMB_ALIGN_MIN_M || gap >= CLIMB_ALIGN_MAX_M {
        return None;
    }
    let z = if target[2] - here[2] > CLIMB_ALIGN_KEEP_Z_M { here[2] } else { target[2] };
    Some([target[0], target[1], z])
}

/// Takeoff alignment on `pflag::CLIMBING` rising edge: prefers the recorded grounded
/// `pre_climb_pos` (within `0.25..=3.5 m`) so the stand-in faces the obstacle from the
/// takeoff side instead of snapping on top of the wall/fence; falls back to `climb_align`
/// only when no prior grounded position was recorded yet.
pub fn climb_takeoff_align(here: Vec3, pre_climb_pos: Option<Vec3>, target: Vec3) -> Option<Vec3> {
    if let Some(takeoff) = pre_climb_pos {
        let gap = far_xy(here, takeoff);
        if gap.is_finite() && (CLIMB_TAKEOFF_MIN_M..=CLIMB_TAKEOFF_MAX_M).contains(&gap) {
            return Some(takeoff);
        }
        return None;
    }
    climb_align(here, target)
}

/// Retry alignment when a previous `TASK_CLIMB` did not engage (e.g. a high wall where the
/// stand-in stopped slightly short): steps `CLIMB_RETRY_STANDOFF_M` in front of `target` along
/// `-forward(heading)`, preserving the stand-in's lower grounded Z if its player is already up.
pub fn climb_retry_align(here: Vec3, target: Vec3, heading: f32) -> Option<Vec3> {
    let gap = far_xy(here, target);
    if !gap.is_finite() || gap <= 0.60 || gap >= CLIMB_ALIGN_MAX_M || !heading.is_finite() {
        return None;
    }
    let fwd = [-heading.sin(), heading.cos()];
    let z = if target[2] - here[2] > CLIMB_ALIGN_KEEP_Z_M { here[2] } else { target[2] };
    Some([target[0] - fwd[0] * CLIMB_RETRY_STANDOFF_M, target[1] - fwd[1] * CLIMB_RETRY_STANDOFF_M, z])
}

/// Smoothly blends a stand-in along a ladder toward `target` (snapping above `LADDER_SNAP_M`).
pub fn ladder_blend_pos(here: Vec3, target: Vec3) -> Vec3 {
    if !here.iter().all(|c| c.is_finite()) || far(here, target) > LADDER_SNAP_M {
        return target;
    }
    let a = LADDER_BLEND_ALPHA;
    [here[0] + (target[0] - here[0]) * a, here[1] + (target[1] - here[1]) * a, here[2] + (target[2] - here[2]) * a]
}

// ---- Smooth 3D swimming & underwater diving ----

pub const SWIM_IDLE_SPEED_MS: f32 = 0.25;
pub const SWIM_IDLE_GAP_M: f32 = 0.65;
pub const SWIM_LEAD_S: f32 = 0.60;
pub const SWIM_LEAD_MIN_M: f32 = 0.90;
pub const SWIM_LEAD_MAX_M: f32 = 4.20;
/// Vertical error (m) above which underwater/diving swimming applies 3D velocity assist.
pub const SWIM_UNDERWATER_DZ_VEL_M: f32 = 0.25;
/// Vertical error (m) above which underwater/diving applies a gentle Z position blend
/// when surface buoyancy fights velocity steering.
pub const SWIM_UNDERWATER_DZ_SNAP_M: f32 = 2.40;
/// Maximum 3D velocity assist magnitude (m/s) applied while diving/swimming underwater.
pub const SWIM_MAX_VEL_MS: f32 = 4.50;
/// Horizontal submerged threshold above which `sample_local` considers a swimming ped underwater.
pub const SWIM_SUBMERGED_UNDERWATER: f32 = 0.92;

/// Output of [`swim_plan`] for one tick of surface swimming or underwater diving.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SwimAction {
    /// 3D `TASK_GO_STRAIGHT_TO_COORD` swim order (`None` while treading water idle on surface).
    pub walk: Option<Walk>,
    /// Continuous move-blend ratio (`1.0..=3.0`) while actively swimming.
    pub blend: Option<f32>,
    /// Desired heading (radians) when treading water in place.
    pub face_heading: Option<f32>,
    /// Gentle 3D velocity assist when diving / swimming underwater so buoyancy does not float the stand-in up.
    pub vel_assist: Option<Vec3>,
    /// Gentle position blend when underwater Z drift exceeds [`SWIM_UNDERWATER_DZ_SNAP_M`].
    pub z_blend_pos: Option<Vec3>,
    /// Pause ground stuck-recovery while actively underwater/diving.
    pub pause_stuck: bool,
}

/// Pure 3D swimming & underwater diving planner.
/// Never issues `TASK_STAND_STILL(-1)` in water (treading water cleanly when idle) and
/// provides smooth 3D Z-tracking when `mflag::UNDERWATER` or `mflag::DIVING` is active.
/// Within this 3D gap (m) a stand-in the engine already swims is left to the engine:
/// position and velocity pushes only return as a catch-up beyond it.
pub const SWIM_ENGINE_GAP_M: f32 = 3.0;

/// Whether a natively swimming stand-in at `here` is close enough to its player's `to`
/// for the engine alone to keep it in step.
pub fn swim_engine_owns(here: Vec3, to: Vec3) -> bool {
    far(here, to) <= SWIM_ENGINE_GAP_M
}

pub fn swim_plan(slot: &RemotePlayerSlot, here: Vec3, facing: f32, tune: &Tune) -> SwimAction {
    let mut act = SwimAction::default();
    if !here.iter().all(|c| c.is_finite()) || !slot.pos.iter().all(|c| c.is_finite()) {
        return act;
    }
    let underwater = slot.move_sub & (mflag::UNDERWATER | mflag::DIVING) != 0;
    let diving = slot.move_sub & mflag::DIVING != 0;
    let paused = slot.flags & pflag::PAUSED != 0;
    let vel_xy = slot.vel[0].hypot(slot.vel[1]);
    let speed = vel_xy.max(slot.move_speed);
    let gap_xy = far_xy(here, slot.pos);
    let dz = slot.pos[2] - here[2];

    if underwater {
        act.pause_stuck = true;
    }

    let moving = !paused && speed >= SWIM_IDLE_SPEED_MS;
    if moving || gap_xy > SWIM_IDLE_GAP_M || (underwater && dz.abs() > SWIM_UNDERWATER_DZ_VEL_M) {
        let way = if vel_xy > SWIM_IDLE_SPEED_MS {
            [slot.vel[0] / vel_xy, slot.vel[1] / vel_xy]
        } else if gap_xy > 0.25 {
            [(slot.pos[0] - here[0]) / gap_xy, (slot.pos[1] - here[1]) / gap_xy]
        } else {
            [-slot.heading.sin(), slot.heading.cos()]
        };
        let to = if moving {
            let lead = (speed * SWIM_LEAD_S).clamp(SWIM_LEAD_MIN_M, SWIM_LEAD_MAX_M);
            [slot.pos[0] + way[0] * lead, slot.pos[1] + way[1] * lead, slot.pos[2]]
        } else {
            slot.pos
        };
        let mut pace = if moving && slot.flags & pflag::SPRINT != 0 {
            3.0
        } else if speed > 1.8 || gap_xy > 3.0 {
            2.0
        } else {
            tune.pace(speed).clamp(1.2, 2.5)
        };
        pace = (pace * 4.0).round() / 4.0;
        let heading = if moving { ANY_HEADING } else { slot.heading };
        act.walk = Some(Walk { to, pace, heading });
        act.blend = Some(pace.clamp(1.0, 3.0));
    } else if turn(facing, slot.heading) > TURN {
        act.face_heading = Some(slot.heading);
    }

    if underwater && !paused {
        let gap3 = far(here, slot.pos);
        if dz.abs() > SWIM_UNDERWATER_DZ_SNAP_M {
            let a = 0.40;
            act.z_blend_pos = Some([
                here[0] + (slot.pos[0] - here[0]) * a,
                here[1] + (slot.pos[1] - here[1]) * a,
                here[2] + dz * a,
            ]);
        } else if dz.abs() > SWIM_UNDERWATER_DZ_VEL_M || diving || gap3 > 0.55 {
            let vx = (slot.vel[0] + (slot.pos[0] - here[0]) * 1.6).clamp(-SWIM_MAX_VEL_MS, SWIM_MAX_VEL_MS);
            let vy = (slot.vel[1] + (slot.pos[1] - here[1]) * 1.6).clamp(-SWIM_MAX_VEL_MS, SWIM_MAX_VEL_MS);
            let vz_bias = if diving && dz < 0.0 { -0.6 } else { 0.0 };
            let vz = (slot.vel[2] + dz * 2.4 + vz_bias).clamp(-SWIM_MAX_VEL_MS, SWIM_MAX_VEL_MS);
            act.vel_assist = Some([vx, vy, vz]);
        }
    } else if !paused && gap_xy > 0.75 && gap_xy < 14.0 {
        // Gentle surface horizontal velocity catch-up so a swimming stand-in keeps pace and
        // arrives right beside dock ladders instead of lagging 4+ m behind in water.
        let vx = (slot.vel[0] + (slot.pos[0] - here[0]) * 1.4).clamp(-SWIM_MAX_VEL_MS, SWIM_MAX_VEL_MS);
        let vy = (slot.vel[1] + (slot.pos[1] - here[1]) * 1.4).clamp(-SWIM_MAX_VEL_MS, SWIM_MAX_VEL_MS);
        let vz = slot.vel[2].clamp(-1.5, 1.5);
        act.vel_assist = Some([vx, vy, vz]);
    }

    act
}

/// Whether a stand-in at `here` walking toward `target` could be stopped by a curb or a
/// low wall (near horizontally, its player standing a step to a wall higher).
pub fn curb_candidate(here: Vec3, target: Vec3) -> bool {
    let dz = target[2] - here[2];
    let xy = far_xy(here, target);
    (CURB_GAP_MIN_M..CURB_GAP_MAX_M).contains(&xy) && (CURB_DZ_MIN_M..=CURB_DZ_MAX_M).contains(&dz)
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
        let (dz_min, dz_max, limit) = if v.is_boat {
            (DECK_DZ_MIN_M, DECK_DZ_MAX_M, DECK_BOAT_HORIZ_MAX_M)
        } else {
            (DECK_GROUND_DZ_MIN_M, DECK_GROUND_DZ_MAX_M, DECK_HORIZ_MAX_M)
        };
        if !(dz_min..=dz_max).contains(&dz) {
            continue;
        }
        let horiz = (ped_pos[0] - v.pos[0]).hypot(ped_pos[1] - v.pos[1]);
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

/// `SetEntityProofs` collision-damage proof bit (`0x08`, verified in build `1.0.2.1`
/// at `+0x5bf_2bd0` via `0x1461780b0` lane 3 -> proof slot `0x2` `COLLISION`).
/// Leaves bullets (`0x01`), fire (`0x02`), explosions (`0x04`), and melee (`0x10`) intact.
pub const ENTITY_PROOF_COLLISION: i32 = 0x08;
/// Re-assert interval (ms) while the local player stands on a shared boat deck.
pub const BOAT_DECK_GUARD_REAPPLY_MS: f64 = 1_000.0;
/// Lower Z tolerance (m) for local boat-deck protection so a player who stumbles down
/// into a moving boat cockpit/hull stays protected against proxy hull-ram damage.
pub const BOAT_DECK_GUARD_DZ_MIN_M: f32 = -0.35;

/// Whether the local on-foot player is standing or stumbling on a shared boat deck
/// (boats ONLY — never activates on road cars/trucks, so PvP car ramming stays intact).
pub fn on_shared_boat_deck(ped_pos: Vec3, on_foot: bool, swimming: bool, vehicles: &[DeckCandidate]) -> bool {
    if !on_foot || swimming || !ped_pos.iter().all(|c| c.is_finite()) {
        return false;
    }
    vehicles.iter().any(|v| {
        v.net_id != 0
            && v.is_boat
            && v.pos.iter().all(|c| c.is_finite())
            && (BOAT_DECK_GUARD_DZ_MIN_M..=DECK_DZ_MAX_M).contains(&(ped_pos[2] - v.pos[2]))
            && (ped_pos[0] - v.pos[0]).hypot(ped_pos[1] - v.pos[1]) < DECK_BOAT_HORIZ_MAX_M
    })
}

/// Actions returned by [`LocalBoatDeckGuard::step`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocalBoatDeckStep {
    /// Restore normal collision proof (`0`) and ragdoll (`true`) on this ped.
    pub clear: Option<crate::native::Entity>,
    /// Assert boat-deck collision proof (`ENTITY_PROOF_COLLISION`) and steady footing (`can_ragdoll = false`).
    pub set: Option<crate::native::Entity>,
}

/// Protects the local player against proxy boat-hull velocity bumps and crush damage
/// while standing on a shared moving boat, and restores normal collision/ragdoll the
/// instant they jump into water, sit down, switch character, or disconnect.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalBoatDeckGuard {
    guarded: Option<crate::native::Entity>,
    last_set_ms: f64,
}

impl Default for LocalBoatDeckGuard {
    fn default() -> Self {
        Self { guarded: None, last_set_ms: f64::MIN }
    }
}

impl LocalBoatDeckGuard {
    pub fn step(&mut self, ped: crate::native::Entity, want_guard: bool, now: f64) -> LocalBoatDeckStep {
        let mut out = LocalBoatDeckStep::default();
        if !want_guard {
            out.clear = self.guarded.take();
            self.last_set_ms = f64::MIN;
            return out;
        }
        if self.guarded != Some(ped) {
            out.clear = self.guarded.replace(ped);
            out.set = Some(ped);
            self.last_set_ms = now;
        } else if now - self.last_set_ms >= BOAT_DECK_GUARD_REAPPLY_MS {
            out.set = Some(ped);
            self.last_set_ms = now;
        }
        out
    }

    pub fn guarded(&self) -> Option<crate::native::Entity> {
        self.guarded
    }

    pub fn release(&mut self) -> Option<crate::native::Entity> {
        self.last_set_ms = f64::MIN;
        self.guarded.take()
    }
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
    /// Seated stand-in switches to an adjacent interior seat in the same vehicle:
    /// issue 5-cell `TASK_SHUFFLE_TO_NEXT_VEHICLE_SEAT(ped, veh, seat)` once.
    StartShuffle {
        net_id: u32,
        seat: i8,
    },
    /// Interior seat-shuffle animation is playing; hold enter/exit tasks until seated or timeout.
    Shuffling {
        net_id: u32,
        seat: i8,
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
    Shuffling {
        net_id: u32,
        seat: i8,
        started_ms: f64,
    },
    Exiting {
        started_ms: f64,
        bailout: bool,
    },
    /// The remote player sits in `net_id` but its vehicle is not here yet (still streaming or
    /// spawning): when it appears, they are already inside, so they are seated at once.
    WaitingVehicle {
        net_id: u32,
        seat: i8,
    },
}

/// Whether two seats in the same cabin share a native horizontal seat-shuffle link
/// (`-1 <-> 0`, `1 <-> 2`, `3 <-> 4`, `5 <-> 6` on enclosed vehicles, never boats).
pub const fn seats_can_shuffle(from_seat: i8, to_seat: i8, is_boat: bool) -> bool {
    if is_boat || from_seat == to_seat {
        return false;
    }
    matches!((from_seat, to_seat), (-1, 0) | (0, -1) | (1, 2) | (2, 1) | (3, 4) | (4, 3) | (5, 6) | (6, 5))
}

/// Pure state machine driving animated vehicle enter & exit for cars, bikes, boats, and aircraft.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VehicleBoarding {
    phase: BoardingPhase,
    /// Whether the remote player was seen on foot since this stand-in began (or was reset):
    /// someone first seen already in a vehicle never walks up to its door.
    seen_on_foot: bool,
    /// Brief post-detach hold so the door-step-out / roll tail of `CTaskExitVehicle` finishes natively.
    exit_settle_until_ms: f64,
}

impl Default for VehicleBoarding {
    fn default() -> Self {
        Self {
            phase: BoardingPhase::OnFoot,
            seen_on_foot: false,
            exit_settle_until_ms: f64::MIN,
        }
    }
}

impl VehicleBoarding {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.phase, BoardingPhase::OnFoot | BoardingPhase::WaitingVehicle { .. })
    }

    /// Whether the ped just detached from a vehicle seat via animated `TASK_LEAVE_VEHICLE`
    /// and should let the door-step-out / stand-up animation tail finish before issuing walk/stand tasks.
    pub fn exit_settle_holding(&self, now: f64) -> bool {
        now.is_finite() && now < self.exit_settle_until_ms
    }

    /// Currently confirmed `(vehicle_net_id, seat)` when fully seated.
    pub fn seated_in(&self) -> Option<(u32, i8)> {
        match self.phase {
            BoardingPhase::Seated { net_id, seat } => Some((net_id, seat)),
            _ => None,
        }
    }

    /// Returns the shared vehicle `net_id` whose doors are actively involved in an enter
    /// or exit animation (including post-detach exit settle) so door/repair sync holds off.
    pub fn door_busy_net_id(&self, riding_net_id: Option<u32>, now: f64) -> Option<u32> {
        match self.phase {
            BoardingPhase::Entering { net_id, .. } => Some(net_id),
            BoardingPhase::Exiting { .. } => riding_net_id,
            _ if self.exit_settle_holding(now) => riding_net_id,
            _ => None,
        }
    }

    pub fn step(&mut self, obs: BoardingObs, now: f64) -> BoardingStep {
        if !obs.want_in_vehicle || obs.vehicle_net_id == 0 {
            self.seen_on_foot = true;
        }
        if obs.want_in_vehicle && obs.vehicle_net_id != 0 {
            self.exit_settle_until_ms = f64::MIN;
            if !obs.vehicle_present {
                self.phase = BoardingPhase::WaitingVehicle { net_id: obs.vehicle_net_id, seat: obs.seat };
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

            // Interior seat change inside the SAME vehicle: slide natively via
            // `TASK_SHUFFLE_TO_NEXT_VEHICLE_SEAT` for adjacent cabin seats instead of
            // climbing out onto the street with `TASK_ENTER_VEHICLE`.
            if obs.in_any_vehicle {
                match self.phase {
                    BoardingPhase::Shuffling { net_id, seat, started_ms }
                        if net_id == obs.vehicle_net_id && seat == obs.seat =>
                    {
                        if now - started_ms >= SHUFFLE_FALLBACK_MS {
                            return BoardingStep::SeatImmediate { net_id, seat };
                        }
                        return BoardingStep::Shuffling { net_id, seat };
                    }
                    BoardingPhase::Seated { net_id, seat: prev_seat }
                        if net_id == obs.vehicle_net_id && prev_seat != obs.seat =>
                    {
                        if seats_can_shuffle(prev_seat, obs.seat, obs.is_boat) {
                            self.phase = BoardingPhase::Shuffling {
                                net_id: obs.vehicle_net_id,
                                seat: obs.seat,
                                started_ms: now,
                            };
                            return BoardingStep::StartShuffle {
                                net_id: obs.vehicle_net_id,
                                seat: obs.seat,
                            };
                        }
                        return BoardingStep::SeatImmediate {
                            net_id: obs.vehicle_net_id,
                            seat: obs.seat,
                        };
                    }
                    _ => {}
                }
            }

            // Already inside before the vehicle got here (or when first seen): seated at once,
            // never walked to the door of a car that is already driving. Kept until confirmed.
            let waited = matches!(self.phase, BoardingPhase::WaitingVehicle { net_id, .. } if net_id == obs.vehicle_net_id);
            if !self.seen_on_foot || waited {
                self.phase = BoardingPhase::WaitingVehicle { net_id: obs.vehicle_net_id, seat: obs.seat };
                return BoardingStep::SeatImmediate { net_id: obs.vehicle_net_id, seat: obs.seat };
            }

            let dist = obs.dist_to_vehicle.unwrap_or(f32::INFINITY);
            let entering = matches!(
                self.phase,
                BoardingPhase::Entering { net_id, seat, .. } if net_id == obs.vehicle_net_id && seat == obs.seat
            );
            let max_speed = if obs.is_boat {
                BOAT_BOARD_MAX_SPEED_MS
            } else if entering {
                BOARD_MAX_VEH_SPEED_MS
            } else {
                BOARD_START_MAX_SPEED_MS
            };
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
            let bailout_now = obs.vehicle_speed > BOARD_MAX_VEH_SPEED_MS;
            let exit_gap_limit = |bailout: bool| if bailout { EXIT_BAILOUT_MAX_GAP_M } else { EXIT_MAX_GAP_M };
            match self.phase {
                BoardingPhase::Exiting { started_ms, bailout } => {
                    let is_bailout = bailout || bailout_now;
                    if !obs.in_any_vehicle {
                        self.phase = BoardingPhase::OnFoot;
                        if now.is_finite() {
                            self.exit_settle_until_ms = now + EXIT_SETTLE_HOLD_MS;
                        }
                        BoardingStep::FinishExit { warp_out: false, cancel_entry: false }
                    } else if now - started_ms >= EXIT_TIMEOUT_MS || obs.gap_to_slot > exit_gap_limit(is_bailout) {
                        self.phase = BoardingPhase::OnFoot;
                        self.exit_settle_until_ms = f64::MIN;
                        BoardingStep::FinishExit { warp_out: true, cancel_entry: false }
                    } else {
                        BoardingStep::Exiting
                    }
                }
                BoardingPhase::Seated { .. } | BoardingPhase::Shuffling { .. } => {
                    if !obs.in_any_vehicle {
                        self.phase = BoardingPhase::OnFoot;
                        if now.is_finite() {
                            self.exit_settle_until_ms = now + EXIT_SETTLE_HOLD_MS;
                        }
                        BoardingStep::FinishExit { warp_out: false, cancel_entry: false }
                    } else if obs.gap_to_slot > exit_gap_limit(bailout_now) {
                        self.phase = BoardingPhase::OnFoot;
                        self.exit_settle_until_ms = f64::MIN;
                        BoardingStep::FinishExit { warp_out: true, cancel_entry: false }
                    } else {
                        let leave_flags = if bailout_now { LEAVE_FLAGS_BAILOUT } else { LEAVE_FLAGS_NORMAL };
                        self.phase = BoardingPhase::Exiting { started_ms: now, bailout: bailout_now };
                        BoardingStep::StartExit { leave_flags }
                    }
                }
                BoardingPhase::Entering { .. } => {
                    self.phase = BoardingPhase::OnFoot;
                    if obs.in_any_vehicle {
                        if obs.gap_to_slot > exit_gap_limit(bailout_now) {
                            self.exit_settle_until_ms = f64::MIN;
                            BoardingStep::FinishExit { warp_out: true, cancel_entry: false }
                        } else {
                            let leave_flags = if bailout_now { LEAVE_FLAGS_BAILOUT } else { LEAVE_FLAGS_NORMAL };
                            self.phase = BoardingPhase::Exiting { started_ms: now, bailout: bailout_now };
                            BoardingStep::StartExit { leave_flags }
                        }
                    } else if obs.getting_in {
                        self.exit_settle_until_ms = f64::MIN;
                        BoardingStep::FinishExit { warp_out: false, cancel_entry: true }
                    } else {
                        BoardingStep::OnFoot
                    }
                }
                BoardingPhase::OnFoot | BoardingPhase::WaitingVehicle { .. } => {
                    self.phase = BoardingPhase::OnFoot;
                    if obs.in_any_vehicle {
                        if obs.gap_to_slot > exit_gap_limit(bailout_now) {
                            self.exit_settle_until_ms = f64::MIN;
                            BoardingStep::FinishExit { warp_out: true, cancel_entry: false }
                        } else {
                            let leave_flags = if bailout_now { LEAVE_FLAGS_BAILOUT } else { LEAVE_FLAGS_NORMAL };
                            self.phase = BoardingPhase::Exiting { started_ms: now, bailout: bailout_now };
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

/// Gap (m) above which a stand-in performs a full in-place teleport with task
/// and obedience reset instead of a normal catch-up warp (never destroying and
/// recreating the ped unless repeated teleports fail to move it).
pub const LARGE_GAP_M: f32 = 25.0;
/// Minimum interval (ms) between consecutive large-gap teleport attempts while
/// waiting for the engine to apply the new coordinates.
pub const LARGE_GAP_RETRY_MS: f64 = 500.0;
/// Number of failed large-gap in-place teleport attempts before falling back to
/// stand-in recreation.
pub const LARGE_GAP_FAIL_LIMIT: u8 = 3;

/// Decision returned by [`LargeGapRecovery::step`] for an on-foot stand-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LargeGapAction {
    /// Gap is within [`LARGE_GAP_M`] (recovery state cleared).
    None,
    /// Teleport the existing stand-in in place with task/visibility reset.
    Teleport,
    /// A large-gap teleport was just issued; wait briefly for coords to settle.
    Hold,
    /// Repeated in-place teleports failed to move the stand-in; recreate it.
    Recreate,
}

/// Tracks in-place large-gap teleport attempts so a stand-in is never destroyed
/// and recreated on transient teleports or lag spikes unless teleporting genuinely
/// fails [`LARGE_GAP_FAIL_LIMIT`] times in a row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LargeGapRecovery {
    attempts: u8,
    last_tp_ms: f64,
}

impl Default for LargeGapRecovery {
    fn default() -> Self {
        Self { attempts: 0, last_tp_ms: f64::MIN }
    }
}

impl LargeGapRecovery {
    pub fn reset(&mut self) {
        self.attempts = 0;
        self.last_tp_ms = f64::MIN;
    }

    pub fn attempts(&self) -> u8 {
        self.attempts
    }

    pub fn step(&mut self, gap: f32, now: f64) -> LargeGapAction {
        if !gap.is_finite() || gap <= LARGE_GAP_M {
            self.reset();
            return LargeGapAction::None;
        }
        if self.attempts > 0 && now - self.last_tp_ms < LARGE_GAP_RETRY_MS {
            return LargeGapAction::Hold;
        }
        if self.attempts >= LARGE_GAP_FAIL_LIMIT {
            self.reset();
            return LargeGapAction::Recreate;
        }
        self.attempts = self.attempts.saturating_add(1);
        self.last_tp_ms = now;
        LargeGapAction::Teleport
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_natively_swimming_stand_in_is_left_alone_until_it_falls_behind() {
        assert!(swim_engine_owns([0.0, 0.0, 0.0], [2.0, 1.0, -1.0]));
        assert!(swim_engine_owns([0.0, 0.0, 0.0], [0.0, 0.0, -SWIM_ENGINE_GAP_M]));
        assert!(!swim_engine_owns([0.0, 0.0, 0.0], [3.0, 0.0, -1.0]), "catch-up returns beyond the gap");
    }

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
        let fast = slot([0.0, 0.0, 0.0], [0.0, 10.0, 0.0], 0.0, pflag::SPRINT);
        let w = walk_for(&fast, [0.0, -1.0, 0.0], 0.0, &t).unwrap();
        assert!((w.to[1] - LEAD_MAX_M).abs() < 1e-4);
        let blend = move_blend(&fast, [0.0, -1.0, 0.0], &t).unwrap();
        assert!((2.75..=3.0).contains(&blend));
    }

    /// The same observation with the remote player on foot.
    fn on_foot(base: BoardingObs) -> BoardingObs {
        BoardingObs { want_in_vehicle: false, vehicle_net_id: 0, in_target_seat: false, in_any_vehicle: false, ..base }
    }

    /// A stand-in whose player was seen on foot, walking up to `base`'s vehicle.
    fn walked_up(base: BoardingObs) -> VehicleBoarding {
        let mut vb = VehicleBoarding::default();
        assert_eq!(vb.step(on_foot(base), 0.0), BoardingStep::OnFoot);
        vb
    }

    #[test]
    fn a_player_already_inside_is_seated_at_once_and_a_walk_up_still_animates() {
        let base = BoardingObs {
            want_in_vehicle: true,
            vehicle_net_id: 7,
            seat: -1,
            vehicle_present: true,
            in_target_seat: false,
            getting_in: false,
            in_any_vehicle: false,
            dist_to_vehicle: Some(4.0),
            vehicle_speed: 0.0,
            gap_to_slot: 0.5,
            is_boat: false,
            swimming: false,
        };
        let seat_now = BoardingStep::SeatImmediate { net_id: 7, seat: -1 };
        // First seen already driving (joined mid-ride): seated on the very first tick, even parked.
        let mut vb = VehicleBoarding::default();
        assert_eq!(vb.step(base, 0.0), seat_now);
        assert_eq!(vb.step(BoardingObs { in_target_seat: true, in_any_vehicle: true, ..base }, 16.0), BoardingStep::Seated { net_id: 7, seat: -1, newly_seated: true });

        // Seen on foot, then inside a car that has not streamed in yet: waits, then seats at once
        // the tick the car appears (0 ms), however slow it moves; repeated until confirmed.
        let mut vb = walked_up(base);
        let missing = BoardingObs { vehicle_present: false, dist_to_vehicle: None, ..base };
        assert_eq!(vb.step(missing, 100.0), BoardingStep::WaitVehicleMissing);
        assert!(!vb.is_active(), "waiting for the car is not boarding");
        assert_eq!(vb.step(missing, 2_000.0), BoardingStep::WaitVehicleMissing);
        assert_eq!(vb.step(BoardingObs { vehicle_speed: 1.0, ..base }, 2_016.0), seat_now);
        assert_eq!(vb.step(BoardingObs { vehicle_speed: 1.0, ..base }, 2_032.0), seat_now, "kept until seated");
        assert_eq!(vb.step(BoardingObs { in_target_seat: true, in_any_vehicle: true, ..base }, 2_048.0), BoardingStep::Seated { net_id: 7, seat: -1, newly_seated: true });
        // A different car appearing than the one awaited is not taken for it.
        let mut vb = walked_up(base);
        let _ = vb.step(BoardingObs { vehicle_net_id: 8, vehicle_present: false, ..base }, 100.0);
        assert!(matches!(vb.step(base, 200.0), BoardingStep::StartEnter { .. }));

        // Walking up to a stopped/slow car (<= 4.5 m/s): the animated door entry.
        assert_eq!(walked_up(base).step(BoardingObs { vehicle_speed: 4.5, ..base }, 0.0), BoardingStep::StartEnter { net_id: 7, seat: -1, move_blend: 2.0 });
        // A car already pulling away (> 4.5 m/s): never a walk after it; seated directly.
        assert_eq!(walked_up(base).step(BoardingObs { vehicle_speed: 5.0, ..base }, 0.0), seat_now);
        // Once the walk began, the car rolling (up to 9 m/s) does not abort it.
        let mut vb = walked_up(base);
        assert!(matches!(vb.step(base, 0.0), BoardingStep::StartEnter { .. }));
        assert_eq!(vb.step(BoardingObs { vehicle_speed: 6.0, getting_in: true, ..base }, 300.0), BoardingStep::Entering { net_id: 7, seat: -1 });
        assert_eq!(vb.step(BoardingObs { vehicle_speed: 9.5, getting_in: true, ..base }, 400.0), seat_now);
        // A reset (a new stand-in) forgets having seen them on foot.
        let mut vb = walked_up(base);
        vb.reset();
        assert_eq!(vb.step(base, 0.0), seat_now);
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

        // 0. They are seen on foot first (walking up to the car, not already inside it).
        assert_eq!(vb.step(on_foot(base), 900.0), BoardingStep::OnFoot);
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
        // Standing on deck 7.0 m from boat center triggers for Boat (< 8.5 m) but NOT for a Car (< 2.4 m).
        let long_boat = [DeckCandidate { net_id: 7, is_boat: true, pos: boat_p0, heading: boat_h0 }];
        let car_only = [DeckCandidate { net_id: 8, is_boat: false, pos: boat_p0, heading: boat_h0 }];
        assert!(detect_standing_on_deck([100.0, 207.0, 1.9], true, false, false, &long_boat).is_some());
        assert_eq!(detect_standing_on_deck([100.0, 207.0, 1.9], true, false, false, &car_only), None);
        // Walking on a porch 3.5 m beside a parked pickup truck never falsely triggers ON_DECK,
        // while standing directly in the bed / on the roof (1.2 m away, +0.9 m up) still does.
        assert_eq!(detect_standing_on_deck([100.0, 203.5, 1.9], true, false, false, &car_only), None);
        assert!(detect_standing_on_deck([100.0, 201.2, 1.9], true, false, false, &car_only).is_some());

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
        let expected = [90.0 - 2.5, 230.0 + 0.4, 1.2 + 0.9];
        assert!(far(locked_from_local, expected) < 1e-3, "local->world glued to turning boat: {locked_from_local:?}");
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
        assert!(matches!(walked_up(base).step(base, 0.0), BoardingStep::StartEnter { .. }));
        // Pulling away at 3 m/s (a car still starts its walk up to 3 m/s): seated directly.
        assert_eq!(
            walked_up(base).step(BoardingObs { vehicle_speed: 3.0, ..base }, 0.0),
            BoardingStep::SeatImmediate { net_id: 4, seat: 0 }
        );
        assert!(matches!(walked_up(base).step(BoardingObs { vehicle_speed: 3.0, is_boat: false, ..base }, 0.0), BoardingStep::StartEnter { .. }));
        // Swimming next to it: seated directly.
        assert_eq!(
            walked_up(base).step(BoardingObs { swimming: true, ..base }, 0.0),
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

    #[test]
    fn a_climb_is_copied_once_on_its_rising_edge_with_a_cooldown_and_a_hold() {
        let safe = MoveGuard::default();
        let at_fence = [10.0, 10.0, 1.0];
        let obs = |flags: u16, guard: MoveGuard, here: Vec3| ClimbObs { flags, guard, here, target: at_fence, walking: true, actual_speed: 2.0, ..ClimbObs::default() };
        let mut sc = StanceController::default();
        // Rising edge 1.5 m behind its player: one climb, put at the fence first, walk held.
        let a = sc.step_climb(obs(pflag::CLIMBING, safe, [10.0, 8.5, 1.0]), 1_000.0);
        assert!(a.climb && !a.assist && a.hold_walk && !a.settle);
        assert_eq!(a.align_to, Some(at_fence));
        // The stand-in climbs now: held, never ordered again.
        let climbing = MoveGuard { climbing: true, ..safe };
        for t in [1_050.0, 1_400.0, 2_000.0, 2_450.0] {
            let a = sc.step_climb(obs(pflag::CLIMBING, climbing, at_fence), t);
            assert!(!a.climb && a.hold_walk, "t={t}");
        }
        // Its player still climbs but the stand-in stopped: not before the cooldown ...
        let a = sc.step_climb(obs(pflag::CLIMBING, safe, at_fence), 1_000.0 + CLIMB_COOLDOWN_MS - 100.0);
        assert!(!a.climb && a.hold_walk, "inside CLIMB_COOLDOWN_MS");
        // ... then ordered again (no alignment: not a rising edge).
        let t_retry = 1_000.0 + CLIMB_COOLDOWN_MS;
        let a = sc.step_climb(obs(pflag::CLIMBING, safe, at_fence), t_retry);
        assert!(a.climb && a.align_to.is_none() && a.hold_walk);
        let a = sc.step_climb(obs(pflag::CLIMBING, safe, at_fence), t_retry + 100.0);
        assert!(!a.climb && a.hold_walk, "never twice inside CLIMB_COOLDOWN_MS");
        // Flapping flag (drop + rise) inside the cooldown: no spam.
        let _ = sc.step_climb(obs(0, safe, at_fence), t_retry + 150.0);
        let a = sc.step_climb(obs(pflag::CLIMBING, safe, at_fence), t_retry + 200.0);
        assert!(!a.climb, "a new rising edge still waits for the cooldown");
        // The hold runs CLIMB_HOLD_MS after the last order, then walking resumes.
        let mut sc = StanceController::default();
        let _ = sc.step_climb(obs(pflag::CLIMBING, safe, at_fence), 10_000.0);
        let a = sc.step_climb(obs(0, safe, at_fence), 10_200.0);
        assert!(a.hold_walk && !a.settle, "inside the hold, beside its player");
        let a = sc.step_climb(obs(0, safe, at_fence), 10_000.0 + CLIMB_HOLD_MS);
        assert!(!a.hold_walk && !a.climb);
    }

    #[test]
    fn a_climb_is_never_ordered_on_a_busy_or_far_stand_in() {
        let target = [0.0, 0.0, 0.0];
        let o = |guard: MoveGuard, here: Vec3| ClimbObs { flags: pflag::CLIMBING, guard, here, target, walking: true, actual_speed: 1.0, ..ClimbObs::default() };
        let safe = MoveGuard::default();
        for guard in [
            MoveGuard { dead: true, ..safe },
            MoveGuard { in_vehicle: true, ..safe },
            MoveGuard { ragdoll: true, ..safe },
            MoveGuard { getting_up: true, ..safe },
            MoveGuard { climbing: true, ..safe },
            MoveGuard { vaulting: true, ..safe },
            MoveGuard { swimming: true, ..safe },
        ] {
            let mut sc = StanceController::default();
            assert!(!sc.step_climb(o(guard, [0.0, 1.0, 0.0]), 1_000.0).climb, "{guard:?}");
        }
        // Too far behind to copy it: keeps walking (no hold) to catch up.
        let mut sc = StanceController::default();
        let a = sc.step_climb(o(safe, [0.0, -6.0, 0.0]), 1_000.0);
        assert!(!a.climb && !a.hold_walk);
        // A reset (a warp, a boarding) keeps the cooldown.
        let mut sc = StanceController::default();
        assert!(sc.step_climb(o(safe, [0.0, 0.5, 0.0]), 1_000.0).climb);
        sc.reset();
        assert!(!sc.step_climb(o(safe, [0.0, 0.5, 0.0]), 1_100.0).climb, "reset never re-arms TASK_CLIMB");
        assert!(sc.step_climb(o(safe, [0.0, 0.5, 0.0]), 1_000.0 + CLIMB_COOLDOWN_MS).climb);
        // Alignment: only between 0.9 and 4.5 m, keeping its own height when its player is up the wall.
        assert_eq!(climb_align([0.0, 0.0, 1.0], [0.0, 0.5, 1.0]), None, "already there");
        assert_eq!(climb_align([0.0, 0.0, 1.0], [0.0, 5.0, 1.0]), None, "too far");
        assert_eq!(climb_align([0.0, 0.0, 1.0], [0.0, 2.0, 2.2]), Some([0.0, 2.0, 1.0]), "player already on the wall");
        assert_eq!(climb_align([0.0, 0.0, 1.0], [0.0, 2.0, 1.3]), Some([0.0, 2.0, 1.3]));
    }

    #[test]
    fn after_a_climb_a_stand_in_left_behind_the_fence_is_put_beside_its_player_once() {
        let safe = MoveGuard::default();
        let over = [0.0, 3.5, 0.0];
        let o = |flags: u16, guard: MoveGuard, here: Vec3, speed: f32| ClimbObs {
            flags,
            guard,
            here,
            target: over,
            walking: true,
            actual_speed: speed,
            ..ClimbObs::default()
        };
        let mut sc = StanceController::default();
        // Record grounded takeoff point before the climb starts.
        let _ = sc.step_climb(
            ClimbObs { flags: 0, guard: safe, here: [0.0, 0.2, 0.0], target: [0.0, 1.0, 0.0], walking: true, actual_speed: 2.0, ..ClimbObs::default() },
            0.0,
        );
        // Rising edge aligns to recorded takeoff spot [0, 1, 0], NOT `over` [0, 3.5, 0].
        let rise = sc.step_climb(o(pflag::CLIMBING, safe, [0.0, 0.2, 0.0], 1.0), 100.0);
        assert!(rise.climb);
        assert_eq!(rise.align_to, Some([0.0, 1.0, 0.0]));
        // The flag falls while the stand-in still climbs/falls: no premature teleport.
        let a = sc.step_climb(o(0, MoveGuard { climbing: true, ..safe }, [0.0, 0.8, 0.5], 0.0), 900.0);
        assert!(!a.settle && a.hold_walk);
        let a = sc.step_climb(o(0, MoveGuard { falling: true, ..safe }, [0.0, 0.8, 0.3], 0.0), 1_200.0);
        assert!(!a.settle && sc.needs_speed_probe());
        // Still within CLIMB_SETTLE_DELAY_MS (1500 ms after 1200 -> 2700 ms): zero teleport.
        let a = sc.step_climb(o(0, safe, [0.0, 0.8, 0.0], 0.0), 2_600.0);
        assert!(!a.settle);
        // Past 2700 ms and stalled (speed < 0.25, gap 2.7 m > 2.2 m): waits CLIMB_SETTLE_STALL_MS (900 ms).
        let a = sc.step_climb(o(0, safe, [0.0, 0.8, 0.0], 0.05), 2_700.0);
        assert!(!a.settle, "stall timer starts at 2700 ms");
        let a = sc.step_climb(o(0, safe, [0.0, 0.8, 0.0], 0.05), 3_500.0);
        assert!(!a.settle, "800 ms < 900 ms");
        let a = sc.step_climb(o(0, safe, [0.0, 0.8, 0.0], 0.05), 3_600.0);
        assert!(a.settle && !a.hold_walk, "settled once after 1500 ms delay + 900 ms stuck");
        let a = sc.step_climb(o(0, safe, [0.0, 0.8, 0.0], 0.05), 3_650.0);
        assert!(!a.settle, "only once");

        // Freely walking toward its player (speed >= 0.25, gap < 5.0 m): zero teleport!
        let mut sc2 = StanceController::default();
        let _ = sc2.step_climb(o(pflag::CLIMBING, safe, [0.0, 2.5, 0.0], 1.0), 0.0);
        let _ = sc2.step_climb(o(0, safe, [0.0, 0.8, 0.0], 1.5), 1_000.0);
        for t in [2_500.0, 3_500.0, 4_500.0] {
            let a = sc2.step_climb(o(0, safe, [0.0, 0.8, 0.0], 1.8), t);
            assert!(!a.settle, "walking stand-in must not be teleported at t={t}");
        }
    }

    #[test]
    fn a_stalled_stand_in_below_a_low_wall_tries_one_climb_before_stuck_recovery() {
        let safe = MoveGuard::default();
        let up = [0.0, 1.2, 1.0];
        let o = |here: Vec3, speed: f32, walking: bool| ClimbObs { flags: 0, guard: safe, here, target: up, walking, actual_speed: speed, ..ClimbObs::default() };
        assert!(curb_candidate([0.0, 0.0, 0.0], up));
        assert!(!curb_candidate([0.0, 0.0, 0.0], [0.0, 1.2, 0.2]), "a step too low to matter");
        assert!(!curb_candidate([0.0, 0.0, 0.0], [0.0, 1.2, 3.0]), "too high for a climb");
        assert!(!curb_candidate([0.0, 0.0, 0.0], [0.0, 3.0, 1.0]), "too far");
        let mut sc = StanceController::default();
        assert!(!sc.step_climb(o([0.0, 0.0, 0.0], 0.1, true), 0.0).climb, "stalled, not yet long enough");
        assert!(!sc.step_climb(o([0.0, 0.0, 0.0], 0.1, true), 400.0).climb);
        let a = sc.step_climb(o([0.0, 0.0, 0.0], 0.1, true), CURB_STALL_MS);
        assert!(a.climb && a.assist && a.hold_walk && a.align_to.is_none());
        // Never again inside its cooldown, however long it stays stalled.
        for t in [1_000.0, 1_500.0, 2_000.0, 2_400.0] {
            assert!(!sc.step_climb(o([0.0, 0.0, 0.0], 0.1, true), CURB_STALL_MS + t).climb, "t={t}");
        }
        assert!(sc.step_climb(o([0.0, 0.0, 0.0], 0.1, true), CURB_STALL_MS + CURB_COOLDOWN_MS + CURB_STALL_MS).climb);
        // Moving (climbing the stairs on its own), or not walking: no assist.
        let mut sc = StanceController::default();
        for t in [0.0, 300.0, 600.0, 900.0] {
            assert!(!sc.step_climb(o([0.0, 0.0, 0.0], 1.5, true), t).climb);
            assert!(!sc.step_climb(o([0.0, 0.0, 0.0], 0.0, false), t + 1.0).climb);
        }
    }

    #[test]
    fn local_boat_deck_guard_protects_only_on_shared_boats_and_restores_cleanly() {
        assert_eq!(ENTITY_PROOF_COLLISION, 0x08);
        let boat = DeckCandidate { net_id: 9, is_boat: true, pos: [100.0, 200.0, 1.0], heading: 0.0 };
        let car = DeckCandidate { net_id: 1, is_boat: false, pos: [10.0, 20.0, 1.0], heading: 0.0 };

        // Standing or stumbling inside the boat hull/deck triggers protection.
        assert!(on_shared_boat_deck([100.5, 201.0, 1.6], true, false, &[boat, car]));
        assert!(on_shared_boat_deck([100.5, 201.0, 0.75], true, false, &[boat, car]));
        // Swimming in water, sitting in vehicle, or standing on a road car never triggers boat-deck guard.
        assert!(!on_shared_boat_deck([100.5, 201.0, 1.6], true, true, &[boat, car]));
        assert!(!on_shared_boat_deck([100.5, 201.0, 1.6], false, false, &[boat, car]));
        assert!(!on_shared_boat_deck([10.0, 20.0, 1.8], true, false, &[boat, car]));

        let p1: crate::native::Entity = [11, 0];
        let p2: crate::native::Entity = [22, 0];
        let mut g = LocalBoatDeckGuard::default();
        assert_eq!(g.step(p1, false, 0.0), LocalBoatDeckStep::default());
        assert_eq!(g.step(p1, true, 100.0), LocalBoatDeckStep { clear: None, set: Some(p1) });
        assert_eq!(g.guarded(), Some(p1));
        assert_eq!(g.step(p1, true, 500.0), LocalBoatDeckStep::default());
        assert_eq!(g.step(p1, true, 100.0 + BOAT_DECK_GUARD_REAPPLY_MS), LocalBoatDeckStep { clear: None, set: Some(p1) });
        assert_eq!(g.step(p2, true, 1_200.0), LocalBoatDeckStep { clear: Some(p1), set: Some(p2) });
        assert_eq!(g.step(p2, false, 1_300.0), LocalBoatDeckStep { clear: Some(p2), set: None });
        assert_eq!(g.release(), None);
    }

    #[test]
    fn high_wall_sprint_jump_approach_and_retry_align_flush_to_wall() {
        let safe = MoveGuard::default();
        let mut sc = StanceController::default();
        // Grounded approach far from wall at y = 0.0.
        let _ = sc.step_climb(
            ClimbObs { flags: 0, guard: safe, here: [0.0, -0.5, 0.0], target: [0.0, 0.0, 0.0], ..ClimbObs::default() },
            0.0,
        );
        // Sprint-jump closes right up to wall base (y = 1.9, z = 0.4 <= +0.65): updates pre_climb_pos XY while keeping ground Z.
        let _ = sc.step_climb(
            ClimbObs { flags: pflag::JUMPING, guard: safe, here: [0.0, 0.5, 0.0], target: [0.0, 1.9, 0.4], ..ClimbObs::default() },
            100.0,
        );
        // Rising edge of CLIMBING at top of wall (z = 2.0): aligns to updated base [0, 1.9, 0.0], NOT stale [0, 0, 0].
        let rise = sc.step_climb(
            ClimbObs { flags: pflag::CLIMBING, guard: safe, here: [0.0, 0.6, 0.0], target: [0.0, 2.2, 2.0], heading: 0.0, ..ClimbObs::default() },
            200.0,
        );
        assert!(rise.climb);
        assert_eq!(rise.align_to, Some([0.0, 1.9, 0.0]));

        // If the first climb missed and stand-in is still 1.2 m back, cooldown retry repositions CLIMB_RETRY_STANDOFF_M in front of wall!
        let retry = sc.step_climb(
            ClimbObs { flags: pflag::CLIMBING, guard: safe, here: [0.0, 1.0, 0.0], target: [0.0, 2.2, 2.0], heading: 0.0, ..ClimbObs::default() },
            200.0 + CLIMB_COOLDOWN_MS,
        );
        assert!(retry.climb);
        let at = retry.align_to.expect("retry aligns closer to high wall");
        assert!((at[1] - (2.2 - CLIMB_RETRY_STANDOFF_M)).abs() < 1e-4);
        assert!((at[2] - 0.0).abs() < 1e-4, "keeps grounded Z");

        // Climbing UP onto a dock from water is allowed when target is > 0.35 m above stand-in.
        let mut sc_water = StanceController::default();
        let out = sc_water.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING,
                guard: MoveGuard { swimming: true, ..safe },
                here: [0.0, 0.0, 0.0],
                target: [0.0, 0.8, 1.1],
                ..ClimbObs::default()
            },
            1_000.0,
        );
        assert!(out.climb);
    }

    #[test]
    fn ladder_climb_tries_native_climb_then_smooth_tracks_without_premature_settle() {
        let safe = MoveGuard::default();
        let mut sc = StanceController::default();
        let rise = sc.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING,
                move_sub: mflag::LADDER,
                guard: safe,
                here: [0.0, 0.0, 0.0],
                target: [0.0, 0.4, 0.6],
                ..ClimbObs::default()
            },
            1_000.0,
        );
        assert!(rise.climb && rise.hold_walk && rise.ladder_track.is_none());

        // Before LADDER_TRACK_DELAY_MS: waits for native ladder latch.
        let wait = sc.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING,
                move_sub: mflag::LADDER,
                guard: safe,
                here: [0.0, 0.0, 0.0],
                target: [0.0, 0.4, 1.4],
                ..ClimbObs::default()
            },
            1_300.0,
        );
        assert!(!wait.climb && wait.hold_walk && wait.ladder_track.is_none());

        // Past LADDER_TRACK_DELAY_MS while not natively climbing: smooth 3D blend tracks upward, zero settle warp.
        let track = sc.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING,
                move_sub: mflag::LADDER,
                guard: safe,
                here: [0.0, 0.0, 0.0],
                target: [0.0, 0.4, 2.0],
                ..ClimbObs::default()
            },
            1_000.0 + LADDER_TRACK_DELAY_MS,
        );
        assert!(track.hold_walk && !track.settle);
        let p = track.ladder_track.expect("smooth ladder track active");
        assert!(p[2] > 0.5 && p[2] < 2.0);

        // Climbing a dock ladder directly out of water (`guard.swimming == true`, even at `vz == 0.0`):
        // starts `TASK_CLIMB_LADDER` immediately with upward blend (`> 0`) and never lifts Z out of water.
        let mut sc_water = StanceController::default();
        let swim_guard = MoveGuard { swimming: true, ..MoveGuard::default() };
        let w_rise = sc_water.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING | pflag::SWIMMING,
                move_sub: mflag::LADDER,
                guard: swim_guard,
                here: [-2375.3, -5542.7, -0.09],
                target: [-2374.8, -5543.7, -0.05],
                vel: [0.0, 0.0, 0.0],
                ..ClimbObs::default()
            },
            2_000.0,
        );
        let w_cmd = w_rise.ladder_cmd.expect("water ladder mount issues command");
        assert!(w_rise.climb && w_rise.hold_walk && w_rise.align_to.is_none());
        assert!(w_cmd.blend >= 1.5 && w_cmd.target[2] > 1.0);

        // Farther than 1.2 m in water aligns horizontally while keeping water surface Z.
        let mut sc_water_far = StanceController::default();
        let wf_rise = sc_water_far.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING | pflag::SWIMMING,
                move_sub: mflag::LADDER,
                guard: swim_guard,
                here: [-2376.5, -5542.0, -0.10],
                target: [-2374.8, -5543.7, 0.55],
                vel: [0.0, 0.0, 0.4],
                ..ClimbObs::default()
            },
            2_000.0,
        );
        assert_eq!(wf_rise.align_to, Some([-2374.8, -5543.7, -0.10]));

        // Mounting a downward ladder from the top with small initial negative velocity never sends blend 0.0.
        let mut sc_down = StanceController::default();
        let d_rise = sc_down.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING,
                move_sub: mflag::LADDER,
                guard: safe,
                here: [0.0, 0.0, 5.0],
                target: [0.0, 0.2, 4.92],
                vel: [0.0, 0.0, -0.08],
                ..ClimbObs::default()
            },
            3_000.0,
        );
        let d_cmd = d_rise.ladder_cmd.expect("downward ladder mount issues command");
        assert!(d_rise.climb && d_cmd.blend >= 1.5 && d_cmd.target[2] < 4.92);
    }

    #[test]
    fn swim_plan_treads_water_smoothly_and_tracks_underwater_diving_depth() {
        let tune = Tune::DEFAULT;
        // Idle on water surface: never produces a walk or TaskStandStill; only faces heading if turned.
        let idle = RemotePlayerSlot {
            pos: [10.0, 20.0, 0.0],
            heading: 1.5,
            flags: pflag::SWIMMING,
            ..RemotePlayerSlot::default()
        };
        let a = swim_plan(&idle, [10.1, 20.1, 0.0], 0.0, &tune);
        assert!(a.walk.is_none() && a.vel_assist.is_none() && !a.pause_stuck);
        assert_eq!(a.face_heading, Some(1.5));

        // Surface sprint swimming: 3D lead waypoint + sprint pace 3.0.
        let sprint = RemotePlayerSlot {
            pos: [10.0, 20.0, 0.0],
            vel: [0.0, 3.0, 0.0],
            heading: 0.0,
            move_speed: 3.0,
            flags: pflag::SWIMMING | pflag::SPRINT,
            ..RemotePlayerSlot::default()
        };
        // Surface sprint swimming: 3D lead waypoint + sprint pace 3.0; no velocity nudge when
        // already close (< 0.75 m), and gentle horizontal catch-up when lagging (> 0.75 m).
        let a_close = swim_plan(&sprint, [10.0, 19.6, 0.0], 0.0, &tune);
        let w = a_close.walk.expect("surface swim walk");
        assert!(w.to[1] > 21.0 && w.pace >= 2.75);
        assert!(a_close.vel_assist.is_none());
        let a_lag = swim_plan(&sprint, [10.0, 18.5, 0.0], 0.0, &tune);
        let v_lag = a_lag.vel_assist.expect("surface swim catch-up assist");
        assert!(v_lag[1] > 3.0);

        // Underwater diving: pauses stuck watch and applies downward Z velocity assist.
        let dive = RemotePlayerSlot {
            pos: [10.0, 20.0, -2.0],
            vel: [0.0, 1.5, -1.0],
            heading: 0.0,
            move_speed: 1.8,
            flags: pflag::SWIMMING,
            move_sub: mflag::UNDERWATER | mflag::DIVING,
            ..RemotePlayerSlot::default()
        };
        let a = swim_plan(&dive, [10.0, 20.0, -0.5], 0.0, &tune);
        assert!(a.pause_stuck);
        let v = a.vel_assist.expect("underwater velocity assist");
        assert!(v[2] < -2.0, "pushes smoothly downward against buoyancy: {v:?}");

        // Large buoyancy drift (> SWIM_UNDERWATER_DZ_SNAP_M): gentle Z blend instead of sudden snap.
        let deep = RemotePlayerSlot {
            pos: [10.0, 20.0, -5.0],
            flags: pflag::SWIMMING,
            move_sub: mflag::UNDERWATER,
            ..RemotePlayerSlot::default()
        };
        let a = swim_plan(&deep, [10.0, 20.0, 0.0], 0.0, &tune);
        let z = a.z_blend_pos.expect("gentle underwater depth blend");
        assert!(z[2] < -1.0 && z[2] > -5.0);
    }

    #[test]
    fn elastic_on_foot_assist_floor_stuck_and_melee_reach_behave_cleanly() {
        let s = RemotePlayerSlot {
            pos: [10.0, 12.0, 1.0],
            vel: [0.0, 4.0, 0.0],
            move_speed: 4.0,
            ..RemotePlayerSlot::default()
        };
        // 1.5 m behind while running: produces gentle horizontal catch-up velocity preserving live vz.
        let v = on_foot_vel_assist([10.0, 10.5, 1.0], [0.0, 2.0, -0.4], &s).expect("assist active");
        assert!(v[1] > 3.5 && v[1] <= FOOT_ASSIST_MAX_SPEED_MS, "vel={v:?}");
        assert!((v[2] - (-0.4)).abs() < 1e-6, "live vz preserved");
        // Stairs (|dz| = 1.4 m <= 2.1 m) keep velocity assist active; true different floor (|dz| = 2.5 m) disables it.
        assert!(on_foot_vel_assist([10.0, 10.5, 2.4], [0.0, 2.0, 0.5], &s).is_some());
        // Within deadband (< 0.14 m) or different floor (|dz| > 2.1 m): no assist.
        assert_eq!(on_foot_vel_assist([10.0, 11.9, 1.0], [0.0, 3.0, 0.0], &s), None);
        assert_eq!(on_foot_vel_assist([10.0, 10.5, 3.5], [0.0, 2.0, 0.0], &s), None);
        // 3D slope-aware lead climbs upward along vel[2] on stairs instead of targeting flat Z into steps.
        let stairs_slot = RemotePlayerSlot {
            pos: [0.0, 0.0, 1.0],
            vel: [0.0, 2.0, 1.2],
            move_speed: 2.0,
            ..RemotePlayerSlot::default()
        };
        let stairs_walk = walk_for(&stairs_slot, [0.0, -0.5, 0.7], 0.0, &Tune::DEFAULT).expect("walks");
        assert!(stairs_walk.to[2] > 1.4, "3D stair lead aims upward: {:?}", stairs_walk.to);

        // Floor separation (|dz| >= 1.35 m) triggers stuck warp in 750 ms instead of 1500 ms.
        let mut sw = StuckWatch::default();
        assert!(!sw.step([0.0, 0.0, 8.5], [2.0, 2.0, 3.2], true, 0.0));
        assert!(!sw.step([0.0, 0.0, 8.5], [2.0, 2.0, 3.2], true, 700.0));
        assert!(sw.step([0.0, 0.0, 8.5], [2.0, 2.0, 3.2], true, 800.0));

        // Melee catch-up reach prevents swinging upstairs 11 m from the punching bag.
        assert!(melee_too_far([0.0, 0.0, 8.5], [0.0, 5.0, 3.2]));
        assert!(!melee_too_far([0.0, 0.0, 3.2], [0.0, 2.0, 3.2]));
    }

    #[test]
    fn parkour_mid_air_ledge_grab_triggers_while_jumping_or_falling() {
        let mut sc = StanceController::default();
        let jump_guard = MoveGuard { jumping: true, ..MoveGuard::default() };
        // Start a sprint jump first (arms jump_hold_until).
        let j = sc.step(pflag::JUMPING | pflag::SPRINT, 6.5, true, MoveGuard::default(), 1_000.0);
        assert!(j.jump);
        assert!(j.hold_walk);

        // 200 ms later while still mid-jump, remote grabs a ledge (`pflag::CLIMBING`).
        let act = sc.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING | pflag::SPRINT,
                move_sub: 0,
                guard: jump_guard,
                here: [0.0, 0.0, 1.4],
                target: [0.0, 1.2, 2.2],
                heading: 0.0,
                walking: true,
                actual_speed: 5.0,
                ..ClimbObs::default()
            },
            1_200.0,
        );
        assert!(act.climb, "mid-jump ledge grab must fire TASK_CLIMB instead of being blocked by guard.jumping");
        assert!(act.hold_walk);
        assert!(act.align_to.is_some());
    }

    #[test]
    fn ladder_command_steers_up_down_pause_and_fast_without_fighting_native_latch() {
        // Normal climb UP.
        let up = ladder_command([0.0, 0.0, 1.0], [0.0, 0.0, 1.5], [0.0, 0.0, 1.1], pflag::CLIMBING);
        assert_eq!((up.blend, up.fast), (1.5, false));
        assert!(up.target[2] > 1.5);
        // Fast climb / slide DOWN.
        let fast_down = ladder_command([0.0, 0.0, 5.0], [0.0, 0.0, 4.0], [0.0, 0.0, -3.2], pflag::CLIMBING | pflag::SPRINT);
        assert_eq!((fast_down.blend, fast_down.fast), (3.0, true));
        assert!(fast_down.target[2] < 4.0);
        // Paused on rungs.
        let pause = ladder_command([0.0, 0.0, 3.0], [0.0, 0.0, 3.1], [0.0, 0.0, 0.0], pflag::CLIMBING);
        assert_eq!(pause.blend, 0.0);

        // Once natively latched (`guard.climbing_ladder == true`), updates `ladder_cmd` in-place every
        // LADDER_UPDATE_MS without calling `put()` (`ladder_track == None`) inside 2.5 m!
        let mut sc = StanceController::default();
        let latched = MoveGuard { climbing: true, climbing_ladder: true, ..MoveGuard::default() };
        let step1 = sc.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING | pflag::SPRINT,
                move_sub: mflag::LADDER,
                guard: latched,
                here: [0.0, 0.0, 3.0],
                target: [0.0, 0.0, 2.2],
                vel: [0.0, 0.0, -2.5],
                ..ClimbObs::default()
            },
            2_000.0,
        );
        assert!(!step1.climb && step1.ladder_track.is_none());
        let cmd = step1.ladder_cmd.expect("in-place ladder update");
        assert_eq!((cmd.blend, cmd.fast), (3.0, true));
        assert!(cmd.target[2] < 2.2);

        // Farther than CLIMB_ALIGN_MAX_M from a ladder: never holds walk or starts fallback timers.
        let mut sc_far = StanceController::default();
        let far_step = sc_far.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING | pflag::SWIMMING,
                move_sub: mflag::LADDER,
                guard: MoveGuard { swimming: true, ..MoveGuard::default() },
                here: [0.0, 0.0, -0.1],
                target: [0.0, 6.0, 0.2],
                ..ClimbObs::default()
            },
            1_000.0,
        );
        assert!(!far_step.climb && !far_step.hold_walk && far_step.ladder_track.is_none());
    }

    #[test]
    fn large_gap_recovery_teleports_in_place_and_only_recreates_after_retries() {
        let mut r = LargeGapRecovery::default();
        assert_eq!(r.step(20.0, 100.0), LargeGapAction::None);
        assert_eq!(r.attempts(), 0);

        // First large gap: teleport in place, then hold during settle window.
        assert_eq!(r.step(80.0, 1_000.0), LargeGapAction::Teleport);
        assert_eq!(r.attempts(), 1);
        assert_eq!(r.step(80.0, 1_100.0), LargeGapAction::Hold);

        // Once ped arrives at destination, counter resets cleanly.
        assert_eq!(r.step(1.2, 1_200.0), LargeGapAction::None);
        assert_eq!(r.attempts(), 0);

        // If teleport genuinely fails to move the ped across LARGE_GAP_FAIL_LIMIT
        // spaced attempts, fall back to Recreate.
        assert_eq!(r.step(277.0, 2_000.0), LargeGapAction::Teleport);
        assert_eq!(r.step(277.0, 2_500.0), LargeGapAction::Teleport);
        assert_eq!(r.step(277.0, 3_000.0), LargeGapAction::Teleport);
        assert_eq!(r.step(277.0, 3_200.0), LargeGapAction::Hold);
        assert_eq!(r.step(277.0, 3_500.0), LargeGapAction::Recreate);
        assert_eq!(r.attempts(), 0);
    }

    #[test]
    fn stuck_watch_recovers_in_close_band_and_clears_stale_idle_anchor() {
        let mut sw = StuckWatch::default();
        // Standing idle for 5 s (walking = false) must never leave a stale anchor that triggers on tick 1.
        for i in 0..=300 {
            let t = f64::from(i) * (1_000.0 / 60.0);
            assert!(!sw.step([0.0, 0.0, 1.0], [2.5, 0.0, 1.0], false, t));
        }
        assert!(!sw.step([0.0, 0.0, 1.0], [2.5, 0.0, 1.0], true, 6_000.0), "tick 1 of walking must arm a fresh anchor");

        // Sub-0.45 m settle band never triggers stuck recovery.
        let mut sw_near = StuckWatch::default();
        for i in 0..=300 {
            let t = f64::from(i) * (1_000.0 / 60.0);
            assert!(!sw_near.step([0.0, 0.0, 1.0], [0.38, 0.0, 1.0], true, t));
        }

        // Blocked in 0.45..1.49 m dead zone (e.g., 0.85 m behind a railing): recovers at STUCK_CLOSE_MS.
        let mut sw_close = StuckWatch::default();
        assert!(!sw_close.step([0.0, 0.0, 1.0], [0.85, 0.0, 1.0], true, 1_000.0));
        assert!(!sw_close.step([0.05, 0.0, 1.0], [0.85, 0.0, 1.0], true, 1_000.0 + STUCK_CLOSE_MS - 1.0));
        assert!(sw_close.step([0.05, 0.0, 1.0], [0.85, 0.0, 1.0], true, 1_000.0 + STUCK_CLOSE_MS));
    }

    #[test]
    fn stuck_watch_distinguishes_slow_legitimate_progress_from_sideways_or_oscillation() {
        let dt = 1_000.0 / 60.0;

        // 1. Slow legitimate advance (0.35 m/s crawl toward 3.0 m target): never false-warps.
        let mut sw_slow = StuckWatch::default();
        for i in 0..240 {
            let t = f64::from(i) * dt;
            let y = (0.35 * (t / 1_000.0) as f32).min(2.4);
            assert!(!sw_slow.step([0.0, y, 1.0], [0.0, 3.0, 1.0], true, t), "slow crawl must not false-warp at t={t}");
        }

        // 2. Chasing a moving peer at constant 2.2 m gap (3.5 m/s): never false-warps.
        let mut sw_chase = StuckWatch::default();
        for i in 0..240 {
            let t = f64::from(i) * dt;
            let y = 3.5 * (t / 1_000.0) as f32;
            assert!(
                !sw_chase.step([0.0, y, 1.0], [0.0, y + 2.2, 1.0], true, t),
                "steady chase at constant gap must not false-warp at t={t}"
            );
        }

        // 3. Climbing stairs with |dz| >= STUCK_FLOOR_DZ_M while making steady 3D progress: never false-warps.
        let mut sw_stairs = StuckWatch::default();
        for i in 0..180 {
            let t = f64::from(i) * dt;
            let s = (t / 1_000.0) as f32;
            let here = [0.0, 0.7 * s, 0.55 * s];
            assert!(
                !sw_stairs.step(here, [0.0, 4.5, 3.5], true, t),
                "steady stair climb must not false-warp at t={t}"
            );
        }

        // 4. Sideways fence pacing (sliding +/- 1.0 m along X with zero progress toward +Y): recovers at STUCK_MS.
        let mut sw_side = StuckWatch::default();
        let mut side_trigger = None;
        for i in 0..180 {
            let t = f64::from(i) * dt;
            let x = ((t / 250.0) as f32).sin();
            if sw_side.step([x, 0.0, 1.0], [0.0, 3.0, 1.0], true, t) {
                side_trigger = Some(t);
                break;
            }
        }
        let side_t = side_trigger.expect("sideways fence slide must trigger stuck recovery");
        assert!((STUCK_MS..=(STUCK_MS + dt)).contains(&side_t), "unexpected trigger time {side_t}");

        // 5. Back-and-forth oscillation inside close band (0.9 m gap, +/- 0.18 m): recovers at STUCK_CLOSE_MS.
        let mut sw_osc = StuckWatch::default();
        let mut osc_trigger = None;
        for i in 0..240 {
            let t = f64::from(i) * dt;
            let y = 0.18 * ((t / 180.0) as f32).sin();
            if sw_osc.step([0.0, y, 1.0], [0.0, 0.9, 1.0], true, t) {
                osc_trigger = Some(t);
                break;
            }
        }
        let osc_t = osc_trigger.expect("close-band oscillation must trigger stuck recovery");
        assert!((STUCK_CLOSE_MS..=(STUCK_CLOSE_MS + dt)).contains(&osc_t), "unexpected close trigger {osc_t}");

        // 6. Floor/elevation block (|dz| = 2.0 m, gap = 2.5 m) with sideways jitter: recovers fast in STUCK_FLOOR_MS.
        let mut sw_floor = StuckWatch::default();
        let mut floor_trigger = None;
        for i in 0..120 {
            let t = f64::from(i) * dt;
            let x = 0.6 * ((t / 150.0) as f32).sin();
            if sw_floor.step([x, 0.0, 1.0], [0.0, 1.5, 3.0], true, t) {
                floor_trigger = Some(t);
                break;
            }
        }
        let floor_t = floor_trigger.expect("elevation block must trigger fast floor recovery");
        assert!((STUCK_FLOOR_MS..=(STUCK_FLOOR_MS + dt)).contains(&floor_t), "unexpected floor trigger {floor_t}");
    }

    #[test]
    fn stuck_watch_enforces_relocate_cooldown_and_vehicle_exit_grace() {
        let mut sw = StuckWatch::default();
        assert!(!sw.step([0.0; 3], [4.0, 0.0, 0.0], true, 1_000.0));
        assert!(sw.step([0.0; 3], [4.0, 0.0, 0.0], true, 1_000.0 + STUCK_MS));

        // Immediate consecutive relocation is blocked across STUCK_RELOCATE_COOLDOWN_MS, then requires a fresh STUCK_MS.
        let t_reloc = 1_000.0 + STUCK_MS;
        assert!(!sw.step([0.0; 3], [4.0, 0.0, 0.0], true, t_reloc + 100.0));
        assert!(!sw.step([0.0; 3], [4.0, 0.0, 0.0], true, t_reloc + STUCK_RELOCATE_COOLDOWN_MS - 1.0));
        // Cooldown expires -> arms a fresh anchor, does not fire until another full STUCK_MS passes.
        let t_cool = t_reloc + STUCK_RELOCATE_COOLDOWN_MS;
        assert!(!sw.step([0.0; 3], [4.0, 0.0, 0.0], true, t_cool));
        assert!(!sw.step([0.0; 3], [4.0, 0.0, 0.0], true, t_cool + STUCK_MS - 1.0));
        assert!(sw.step([0.0; 3], [4.0, 0.0, 0.0], true, t_cool + STUCK_MS));

        // External relocation (e.g., soft warp) also arms the relocate cooldown.
        let mut sw_ext = StuckWatch::default();
        sw_ext.note_relocate(5_000.0);
        assert!(!sw_ext.step([0.0; 3], [4.0, 0.0, 0.0], true, 5_000.0 + STUCK_RELOCATE_COOLDOWN_MS - 1.0));
        assert!(!sw_ext.step([0.0; 3], [4.0, 0.0, 0.0], true, 5_000.0 + STUCK_RELOCATE_COOLDOWN_MS));
        assert!(sw_ext.step([0.0; 3], [4.0, 0.0, 0.0], true, 5_000.0 + STUCK_RELOCATE_COOLDOWN_MS + STUCK_MS));

        // Vehicle-exit grace suppresses stuck recovery independently of combat pause_for_action().
        let mut sw_veh = StuckWatch::default();
        sw_veh.pause_for_vehicle_exit(10_000.0);
        assert!(sw_veh.vehicle_grace_active(10_000.0));
        assert!(!sw_veh.paused(10_000.0), "vehicle grace is independent of combat pause");
        assert!(!sw_veh.step([0.0; 3], [5.0, 0.0, 0.0], true, 10_000.0 + POST_VEH_EXIT_GRACE_MS - 1.0));
        assert!(!sw_veh.vehicle_grace_active(10_000.0 + POST_VEH_EXIT_GRACE_MS));
        let t_after = 10_000.0 + POST_VEH_EXIT_GRACE_MS;
        assert!(!sw_veh.step([0.0; 3], [5.0, 0.0, 0.0], true, t_after));
        assert!(sw_veh.step([0.0; 3], [5.0, 0.0, 0.0], true, t_after + STUCK_MS));
    }

    #[test]
    fn consecutive_long_ladder_climbs_and_long_wall_settle_reset_via_observe_approach() {
        let mut sc = StanceController::default();

        // 1. Ladder #1 lasts 3.0 s (> CLIMB_HOLD_MS=1.1 s), then exits directly to Locomotion via observe_approach.
        let l1 = sc.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING,
                move_sub: mflag::LADDER,
                here: [0.0, 0.0, 1.0],
                target: [0.0, 0.4, 1.5],
                vel: [0.0, 0.0, 1.2],
                ..ClimbObs::default()
            },
            1_000.0,
        );
        assert!(l1.climb && l1.ladder_cmd.is_some() && l1.ladder_track.is_none());
        // Still on ladder at t=4000 ms (past CLIMB_HOLD_MS).
        let _ = sc.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING,
                move_sub: mflag::LADDER,
                guard: MoveGuard { climbing: true, climbing_ladder: true, ..MoveGuard::default() },
                here: [0.0, 0.0, 4.5],
                target: [0.0, 0.0, 4.8],
                vel: [0.0, 0.0, 1.0],
                ..ClimbObs::default()
            },
            4_000.0,
        );
        assert!(!sc.climb_holding(4_000.0));

        // Dismount directly into Swim (or Locomotion): observe_approach must clear stale ladder_since_ms!
        sc.observe_approach(pflag::SWIMMING, [0.0, 1.0, 0.0], 4_050.0);
        assert!(!sc.needs_speed_probe(), "dropping into water must not arm ground post-climb settle");

        // 2. Ladder #2 starts 50 s later: must issue native TASK_CLIMB_LADDER on tick 0 (NOT skip to 3D glide!).
        let l2 = sc.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING,
                move_sub: mflag::LADDER,
                here: [10.0, 0.0, 1.0],
                target: [10.0, 0.4, 1.5],
                vel: [0.0, 0.0, 1.2],
                ..ClimbObs::default()
            },
            54_000.0,
        );
        assert!(l2.climb && l2.ladder_cmd.is_some(), "Ladder #2 must attempt native TASK_CLIMB_LADDER first");
        assert!(l2.ladder_track.is_none(), "Ladder #2 must not jump straight to 3D fallback glide on tick 0");

        // 3. Long (> 1.1 s) Parkour wall climb exiting directly to Locomotion arms post-climb settle if left behind.
        let mut sc_wall = StanceController::default();
        let w1 = sc_wall.step_climb(
            ClimbObs {
                flags: pflag::CLIMBING,
                here: [0.0, 0.0, 1.0],
                target: [0.0, 0.6, 2.2],
                ..ClimbObs::default()
            },
            1_000.0,
        );
        assert!(w1.climb);
        // Remote finishes climbing at t=2500 ms (> CLIMB_HOLD_MS); arbiter jumps straight to Locomotion.
        sc_wall.observe_approach(0, [0.0, 3.5, 2.2], 2_500.0);
        assert!(sc_wall.needs_speed_probe(), "long wall climb exit must arm post-climb settle probe");
        // After CLIMB_SETTLE_DELAY_MS + CLIMB_SETTLE_STALL_MS stalled behind wall -> settles once!
        let _ = sc_wall.step_climb(
            ClimbObs {
                here: [0.0, 0.0, 1.0],
                target: [0.0, 3.5, 2.2],
                actual_speed: 0.0,
                ..ClimbObs::default()
            },
            2_500.0 + CLIMB_SETTLE_DELAY_MS,
        );
        let settle = sc_wall.step_climb(
            ClimbObs {
                here: [0.0, 0.0, 1.0],
                target: [0.0, 3.5, 2.2],
                actual_speed: 0.0,
                ..ClimbObs::default()
            },
            2_500.0 + CLIMB_SETTLE_DELAY_MS + CLIMB_SETTLE_STALL_MS,
        );
        assert!(settle.settle, "stand-in stranded behind tall wall after > 1.1 s climb must settle cleanly");
    }

    #[test]
    fn stuck_watch_avoids_false_relocations_on_sloped_curbs_and_micro_settle() {
        let dt = 1_000.0 / 60.0;

        // Finding #2a: sloped curb/porch (gap_xy = 0.30 m, |dz| = 0.40 m <= 0.65 m, gap_3d = 0.50 m).
        // FootWalker ignores |dz| <= 0.65 m, so StuckWatch must not false-warp on vertical slope error.
        let mut sw_curb = StuckWatch::default();
        for i in 0..200 {
            let t = f64::from(i) * dt;
            assert!(
                !sw_curb.step([0.0, 0.0, 0.0], [0.0, 0.30, 0.40], true, t),
                "sloped curb (gap_xy=0.30, dz=0.40) must not trigger close-band warp at t={t}"
            );
        }

        // Finding #2b: legitimate close-band settle from 0.72 m to 0.46 m (0.26 m progress) resets anchor cleanly.
        let mut sw_micro = StuckWatch::default();
        assert!(!sw_micro.step([0.0, 0.0, 0.0], [0.0, 0.72, 0.0], true, 0.0));
        assert!(!sw_micro.step([0.0, 0.26, 0.0], [0.0, 0.72, 0.0], true, STUCK_CLOSE_MS - 100.0));
        assert!(
            !sw_micro.step([0.0, 0.26, 0.0], [0.0, 0.72, 0.0], true, STUCK_CLOSE_MS + 100.0),
            "legitimate 0.26 m close-band settle must reset anchor instead of micro-warping at 2.4 s"
        );
    }

    #[test]
    fn stuck_watch_avoids_false_relocations_on_switchback_stairs() {
        let dt = 1_000.0 / 60.0;
        // Finding #3: 180-degree switchback staircase (|dz| = 3.0 m, gap = 3.16 m >= 2.2 m).
        // Ped climbs lower flight heading South (-Y) while steadily gaining Z toward upper landing.
        let mut sw_switchback = StuckWatch::default();
        for i in 0..120 {
            let t = f64::from(i) * dt;
            let s = (t / 1_000.0) as f32;
            let here = [0.0, -1.4 * s, 0.55 * s];
            assert!(
                !sw_switchback.step(here, [0.0, 1.0, 3.0], true, t),
                "180-deg switchback stair climb gaining elevation must not false-warp at t={t}"
            );
        }
    }

    #[test]
    fn vehicle_boarding_high_speed_bailout_animates_beyond_normal_exit_gap() {
        // Finding #6b: high-speed bail-out (> 9 m/s, gap 20 m > EXIT_MAX_GAP_M=16 m) must still
        // issue animated LEAVE_FLAGS_BAILOUT instead of skipping straight to warp_out=true.
        let mut vb = VehicleBoarding::default();
        let seated = BoardingObs {
            want_in_vehicle: true,
            vehicle_net_id: 9,
            seat: -1,
            vehicle_present: true,
            in_target_seat: true,
            getting_in: false,
            in_any_vehicle: true,
            dist_to_vehicle: Some(0.0),
            vehicle_speed: 22.0,
            gap_to_slot: 0.2,
            is_boat: false,
            swimming: false,
        };
        assert_eq!(vb.step(seated, 1_000.0), BoardingStep::Seated { net_id: 9, seat: -1, newly_seated: true });
        let bailout = vb.step(
            BoardingObs {
                want_in_vehicle: false,
                vehicle_net_id: 0,
                in_target_seat: false,
                in_any_vehicle: true,
                vehicle_speed: 22.0,
                gap_to_slot: 20.0,
                ..seated
            },
            1_100.0,
        );
        assert_eq!(
            bailout,
            BoardingStep::StartExit { leave_flags: LEAVE_FLAGS_BAILOUT },
            "high-speed bail-out at 20 m gap must animate bailout rather than instant warp_out"
        );
    }

    #[test]
    fn stuck_watch_suppresses_capsule_loop_and_curve_skirting_while_keeping_genuine_recovery() {
        let dt = 1_000.0 / 60.0;

        // Finding #1: local player's ped capsule stands on `target` while stand-in waits 0.72 m away.
        // Over 10 s at 60 Hz, capsule separation must produce 0 false relocations.
        let target = [10.0, 10.0, 1.0];
        let mut sw = StuckWatch::default();
        for i in 0..600 {
            let t = f64::from(i) * dt;
            let obs = StuckObs {
                here: [10.0, 9.28, 1.0],
                target,
                walking: true,
                live_speed: Some(0.05),
                blocker_pos: Some([10.0, 10.0, 1.0]),
            };
            assert!(
                !sw.step_observed(obs, t),
                "ped-capsule separation with local player occupying target must not warp at t={t}"
            );
        }
        // Once local player steps away (4 m), genuine close-band block at 0.85 m MUST still recover!
        let mut recovered_at = None;
        for i in 0..300 {
            let t = 12_000.0 + f64::from(i) * dt;
            let obs = StuckObs {
                here: [10.0, 9.15, 1.0],
                target,
                walking: true,
                live_speed: Some(0.0),
                blocker_pos: Some([14.0, 10.0, 1.0]),
            };
            if sw.step_observed(obs, t) {
                recovered_at = Some(t);
                break;
            }
        }
        let rec = recovered_at.expect("genuine close-band block once local player moves away must recover");
        assert!(
            (12_000.0 + STUCK_CLOSE_MS..=12_000.0 + STUCK_CLOSE_MS + 50.0).contains(&rec),
            "expected close-band recovery near {} ms, got {rec}",
            12_000.0 + STUCK_CLOSE_MS
        );

        // Finding #3a: curved prop skirting at real walking speed (1.6 m/s) around a circular arc
        // whose distance to target stays within `start_gap + STUCK_CURVE_MAX_DRIFT_M` must NOT false-warp.
        let mut sw_curve = StuckWatch::default();
        let center = [0.0f32, 3.0f32];
        let radius = 3.0f32;
        let curve_target = [0.0, 6.0, 0.0];
        for i in 0..240 {
            let t = f64::from(i) * dt;
            let theta = -std::f32::consts::FRAC_PI_2 + ((t as f32 / 1_000.0) * 1.6 / radius);
            let here = [center[0] + radius * theta.cos(), center[1] + radius * theta.sin(), 0.0];
            let obs = StuckObs {
                here,
                target: curve_target,
                walking: true,
                live_speed: Some(1.6),
                blocker_pos: None,
            };
            assert!(
                !sw_curve.step_observed(obs, t),
                "active curved prop skirting at 1.6 m/s must not false-warp at t={t}"
            );
        }

        // Finding #3b: endless sideways wall drift where gap grows beyond `start_gap + STUCK_CURVE_MAX_DRIFT_M`
        // (even at high live_speed) MUST still trigger genuine recovery!
        let mut sw_drift = StuckWatch::default();
        let mut drift_recovered = false;
        for i in 0..300 {
            let t = f64::from(i) * dt;
            let s = (t / 1_000.0) as f32;
            let obs = StuckObs {
                here: [2.2 * s, 0.0, 0.0], // drifting away perpendicularly along a long wall
                target: [0.0, 2.0, 0.0],
                walking: true,
                live_speed: Some(2.2),
                blocker_pos: None,
            };
            if sw_drift.step_observed(obs, t) {
                drift_recovered = true;
                break;
            }
        }
        assert!(drift_recovered, "endless wall drift increasing gap beyond drift cap must still recover");

        // Finding #3c: short sideways oscillation (+/- 0.45 m) with live_speed still recovers (moved_xy < 1.25 m).
        let mut sw_osc = StuckWatch::default();
        let mut osc_recovered = false;
        for i in 0..300 {
            let t = f64::from(i) * dt;
            let phase = ((t / 250.0) as f32).sin();
            let obs = StuckObs {
                here: [0.45 * phase, 0.0, 0.0],
                target: [0.0, 3.0, 0.0],
                walking: true,
                live_speed: Some(1.4),
                blocker_pos: None,
            };
            if sw_osc.step_observed(obs, t) {
                osc_recovered = true;
                break;
            }
        }
        assert!(osc_recovered, "sideways oscillation without net progress must still trigger stuck recovery");
    }

    #[test]
    fn vehicle_exit_settle_hold_warp_grace_and_curb_assist_guards() {
        // Finding #5: natural FinishExit arms exit_settle_holding for EXIT_SETTLE_HOLD_MS (350 ms).
        let mut vb = VehicleBoarding::default();
        let base = BoardingObs {
            want_in_vehicle: true,
            vehicle_net_id: 4,
            seat: 0,
            vehicle_present: true,
            in_target_seat: true,
            getting_in: false,
            in_any_vehicle: true,
            dist_to_vehicle: Some(0.0),
            vehicle_speed: 0.0,
            gap_to_slot: 0.2,
            is_boat: false,
            swimming: false,
        };
        assert_eq!(vb.step(base, 1_000.0), BoardingStep::Seated { net_id: 4, seat: 0, newly_seated: true });
        assert_eq!(
            vb.step(BoardingObs { want_in_vehicle: false, vehicle_net_id: 0, in_target_seat: false, ..base }, 1_100.0),
            BoardingStep::StartExit { leave_flags: LEAVE_FLAGS_NORMAL }
        );
        assert!(!vb.exit_settle_holding(1_100.0));
        assert_eq!(
            vb.step(
                BoardingObs { want_in_vehicle: false, vehicle_net_id: 0, in_target_seat: false, in_any_vehicle: false, ..base },
                1_500.0
            ),
            BoardingStep::FinishExit { warp_out: false, cancel_entry: false }
        );
        assert!(vb.exit_settle_holding(1_500.0));
        assert!(vb.exit_settle_holding(1_500.0 + EXIT_SETTLE_HOLD_MS - 1.0));
        assert!(!vb.exit_settle_holding(1_500.0 + EXIT_SETTLE_HOLD_MS));

        // Re-entering a vehicle immediately clears exit_settle_holding.
        let mut vb_reenter = VehicleBoarding::default();
        let _ = vb_reenter.step(base, 1_000.0);
        let _ = vb_reenter.step(BoardingObs { want_in_vehicle: false, vehicle_net_id: 0, in_target_seat: false, ..base }, 1_100.0);
        let _ = vb_reenter.step(
            BoardingObs { want_in_vehicle: false, vehicle_net_id: 0, in_target_seat: false, in_any_vehicle: false, ..base },
            1_500.0,
        );
        assert!(vb_reenter.exit_settle_holding(1_520.0));
        let _ = vb_reenter.step(BoardingObs { in_target_seat: false, in_any_vehicle: false, dist_to_vehicle: Some(2.0), ..base }, 1_550.0);
        assert!(!vb_reenter.exit_settle_holding(1_550.0), "starting re-entry clears exit settle hold");

        // Timeout warp_out=true must NOT arm exit_settle_holding.
        let mut vb_warp = VehicleBoarding::default();
        let _ = vb_warp.step(base, 1_000.0);
        let _ = vb_warp.step(BoardingObs { want_in_vehicle: false, vehicle_net_id: 0, in_target_seat: false, ..base }, 1_100.0);
        assert_eq!(
            vb_warp.step(
                BoardingObs { want_in_vehicle: false, vehicle_net_id: 0, in_target_seat: false, in_any_vehicle: true, ..base },
                1_100.0 + EXIT_TIMEOUT_MS + 10.0,
            ),
            BoardingStep::FinishExit { warp_out: true, cancel_entry: false }
        );
        assert!(!vb_warp.exit_settle_holding(1_100.0 + EXIT_TIMEOUT_MS + 10.0));

        // Finding #6: effective warp limit and LargeGapRecovery suppression during vehicle grace.
        assert_eq!(effective_warp_limit(15.0, false, false), 15.0);
        assert_eq!(effective_warp_limit(8.0, true, false), MELEE_WARP_M);
        assert_eq!(effective_warp_limit(15.0, true, false), 15.0);
        assert_eq!(effective_warp_limit(15.0, false, true), EXIT_GRACE_WARP_M);
        assert_eq!(effective_warp_limit(35.0, false, true), 35.0);
        assert!(suppress_large_gap_during_veh_grace(26.0, true));
        assert!(suppress_large_gap_during_veh_grace(EXIT_GRACE_HARD_TP_M - 0.1, true));
        assert!(!suppress_large_gap_during_veh_grace(EXIT_GRACE_HARD_TP_M, true), "cross-map TP >= 45 m still runs");
        assert!(!suppress_large_gap_during_veh_grace(26.0, false));

        // Finding #7: curb assist blocked both near vehicles AND during vehicle exit grace.
        assert!(allow_curb_assist(false, false));
        assert!(!allow_curb_assist(true, false));
        assert!(!allow_curb_assist(false, true));
        assert!(!allow_curb_assist(true, true));
    }

    #[test]
    fn boarding_shuffles_adjacent_cabin_seats_natively_and_falls_back_on_timeout() {
        assert!(seats_can_shuffle(0, -1, false));
        assert!(seats_can_shuffle(-1, 0, false));
        assert!(seats_can_shuffle(1, 2, false));
        assert!(!seats_can_shuffle(0, 2, false), "front-to-rear has no cabin shuffle link");
        assert!(!seats_can_shuffle(0, -1, true), "boats do not use cabin shuffle");

        let mut vb = VehicleBoarding::default();
        let on_foot = BoardingObs {
            want_in_vehicle: false,
            vehicle_net_id: 0,
            seat: 0,
            vehicle_present: true,
            in_target_seat: false,
            getting_in: false,
            in_any_vehicle: false,
            dist_to_vehicle: Some(1.5),
            vehicle_speed: 0.0,
            gap_to_slot: 0.1,
            is_boat: false,
            swimming: false,
        };
        assert_eq!(vb.step(on_foot, 500.0), BoardingStep::OnFoot);

        // Seated in front passenger seat (0) of vehicle #7.
        let seated_pass = BoardingObs {
            want_in_vehicle: true,
            vehicle_net_id: 7,
            seat: 0,
            in_target_seat: true,
            in_any_vehicle: true,
            dist_to_vehicle: Some(0.0),
            ..on_foot
        };
        assert_eq!(vb.step(seated_pass, 1_000.0), BoardingStep::Seated { net_id: 7, seat: 0, newly_seated: true });

        // Remote player slides from front passenger (0) to driver (-1) inside the SAME car:
        // must issue StartShuffle (NOT StartEnter!), hold while Shuffling, then confirm Seated.
        let to_driver = BoardingObs { seat: -1, in_target_seat: false, ..seated_pass };
        assert_eq!(vb.step(to_driver, 1_100.0), BoardingStep::StartShuffle { net_id: 7, seat: -1 });
        assert!(vb.is_active());
        assert_eq!(vb.door_busy_net_id(Some(7), 1_200.0), None, "interior shuffle opens no exterior door");
        assert_eq!(vb.step(to_driver, 1_500.0), BoardingStep::Shuffling { net_id: 7, seat: -1 });
        assert_eq!(
            vb.step(BoardingObs { in_target_seat: true, ..to_driver }, 1_900.0),
            BoardingStep::Seated { net_id: 7, seat: -1, newly_seated: true }
        );

        // If shuffle stalls past SHUFFLE_FALLBACK_MS, fall back cleanly to SeatImmediate.
        let to_pass = BoardingObs { seat: 0, in_target_seat: false, ..seated_pass };
        assert_eq!(vb.step(to_pass, 2_000.0), BoardingStep::StartShuffle { net_id: 7, seat: 0 });
        assert_eq!(
            vb.step(to_pass, 2_000.0 + SHUFFLE_FALLBACK_MS),
            BoardingStep::SeatImmediate { net_id: 7, seat: 0 }
        );

        // Non-adjacent seat swap (front passenger 0 -> rear right 2) seats immediately without walking outside.
        let mut vb2 = VehicleBoarding::default();
        let _ = vb2.step(on_foot, 100.0);
        let _ = vb2.step(seated_pass, 200.0);
        assert_eq!(
            vb2.step(BoardingObs { seat: 2, in_target_seat: false, ..seated_pass }, 300.0),
            BoardingStep::SeatImmediate { net_id: 7, seat: 2 }
        );
    }

    #[test]
    fn downed_mirror_latch_filters_flicker_while_keeping_revive_and_hospital_instant() {
        let mut latch = DownedMirrorLatch::default();
        let body = Some([100.0, 200.0, 10.0]);
        let near_spot = [101.4, 200.0, 10.0];
        let hospital_spot = [2389.2, 200.0, 18.0];

        // 1. Go down -> instant Down.
        assert_eq!(latch.step(pflag::DEAD, 1, true, body, near_spot, 1_000.0), DownedAction::Down);
        assert!(latch.is_downed());

        // 2. Rapid 10x alive/downed flickers (150 ms alive spikes) within 1.4 m NEVER stand the body up!
        for i in 0..10 {
            let t = 1_100.0 + f64::from(i) * 350.0;
            assert_eq!(latch.step(0, 0, true, body, near_spot, t), DownedAction::StayDown);
            assert_eq!(latch.step(0, 0, true, body, near_spot, t + 150.0), DownedAction::StayDown);
            assert_eq!(latch.step(pflag::DEAD, 1, true, body, near_spot, t + 200.0), DownedAction::StayDown);
        }
        assert!(latch.is_downed());

        // 3. Hospital respawn jump (> 20 m) fires RecreateFar IMMEDIATELY (0 ms delay)!
        assert_eq!(latch.step(0, 0, true, body, hospital_spot, 5_000.0), DownedAction::RecreateFar);
        assert!(!latch.is_downed());

        // 4. Genuine teammate revive (revive == 2 -> alive nearby) fires ReviveInPlace IMMEDIATELY (0 ms delay)!
        assert_eq!(latch.step(pflag::DEAD, 1, true, body, near_spot, 6_000.0), DownedAction::Down);
        assert_eq!(latch.step(pflag::DEAD, 2, true, body, near_spot, 6_500.0), DownedAction::StayDown);
        assert_eq!(latch.step(0, 0, true, body, near_spot, 6_550.0), DownedAction::ReviveInPlace);
        assert!(!latch.is_downed());

        // 5. Sustained non-revive alive signal (>= 300 ms) still stands up cleanly.
        assert_eq!(latch.step(pflag::DEAD, 0, true, body, near_spot, 7_000.0), DownedAction::Down);
        assert_eq!(latch.step(0, 0, true, body, near_spot, 7_100.0), DownedAction::StayDown);
        assert_eq!(latch.step(0, 0, true, body, near_spot, 7_100.0 + DOWNED_REVIVE_DEBOUNCE_MS), DownedAction::ReviveInPlace);
    }

    #[test]
    fn standin_relocate_guard_protects_downed_and_ragdoll_without_blocking_far_travel() {
        // Downed body is NEVER relocated at any gap.
        assert!(should_suppress_standin_relocate(true, false, false, 8.0));
        assert!(should_suppress_standin_relocate(true, true, false, 500.0));
        // Explosion ragdoll / getting up within <= LARGE_GAP_M (25 m) plays out natively without snapping.
        assert!(should_suppress_standin_relocate(false, true, false, 12.0));
        assert!(should_suppress_standin_relocate(false, false, true, 12.0));
        // Legitimate far travel (> 25 m) when alive is NEVER blocked.
        assert!(!should_suppress_standin_relocate(false, true, false, 35.0));
        assert!(!should_suppress_standin_relocate(false, false, false, 12.0));
    }
}
