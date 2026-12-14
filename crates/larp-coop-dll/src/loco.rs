//! Pure, entity-agnostic native on-foot locomotion, stance, and task-gate controller.
//!
//! Built strictly on verified build `1.0.2.1` engine commands with zero OS/FFI calls so
//! every state transition can be deterministically unit-tested on Linux and reused across
//! both remote player stand-ins and future synced world NPCs:
//!
//! - [`TaskGate`]: fail-closed readiness predicate refusing task commands on absent,
//!   dead, ragdolling, falling, or getting-up peds.
//! - [`CrouchController`]: drives native `TASK_SET_CROUCH_MOVEMENT(ped, 0|1, true)`
//!   (`0x44c_8120`) with a brief exclusive 1-2 tick hold until `CPedLoco` confirms the
//!   stance change, so walking/standing tasks never overwrite the 1-frame stance task
//!   before it executes.
//! - [`FootWalker`]: long-horizon `TASK_GO_STRAIGHT_TO_COORD` (using the verified
//!   `40000.0` no-final-heading sentinel so runners never brake early), continuous
//!   `SET_PED_DESIRED_MOVE_BLEND_RATIO`, native `SET_PED_MOVE_RATE_OVERRIDE` (up to the
//!   verified `1.15x` engine ceiling during sprint catch-up), native `TASK_ACHIEVE_HEADING`
//!   for standing turns, `GET_SCRIPT_TASK_STATUS` interruption recovery, and bounded
//!   task-preserving soft position convergence (`SET_ENTITY_COORDS_NO_OFFSET <= 19.5 m`).

use crate::walk::{self, Tune, Vec3};

/// Verified `GET_SCRIPT_TASK_STATUS` command IDs on build `1.0.2.1`.
pub const CMD_ID_ACHIEVE_HEADING: u32 = 0x02;
pub const CMD_ID_GO_STRAIGHT: u32 = 0x4E;
pub const CMD_ID_SET_CROUCH: u32 = 0xAB;

/// Verified "no final heading" sentinel for `TASK_GO_STRAIGHT_TO_COORD` (`0x44c_5be0`).
pub const GO_STRAIGHT_NO_HEADING: f32 = 40_000.0;
/// Verified slide tolerance (`+0x1c`) passed in `TASK_GO_STRAIGHT_TO_COORD`'s parameter block.
pub const GO_STRAIGHT_SLIDE_M: f32 = 0.25;

/// Moving vs standing speed hysteresis (m/s) preventing walk/stand-still chatter.
pub const MOVING_ON_MPS: f32 = 0.35;
pub const MOVING_OFF_MPS: f32 = 0.25;
/// Standing arrival / departure radius hysteresis (m).
pub const ARRIVE_M: f32 = 0.28;
pub const LEAVE_STAND_M: f32 = 0.45;
/// Standing vertical error (m) above which the stand-in walks to close a stair/elevation gap.
pub const LEAVE_STAND_DZ_M: f32 = 0.65;

/// Long-horizon lead parameters for moving `TASK_GO_STRAIGHT_TO_COORD`.
pub const HORIZON_S: f32 = 1.4;
pub const HORIZON_MIN_M: f32 = 4.5;
pub const HORIZON_MAX_M: f32 = 9.5;
pub const CROUCH_HORIZON_MAX_M: f32 = 4.5;
/// Minimum interval (ms) between non-urgent `TASK_GO_STRAIGHT_TO_COORD` renewals.
pub const GO_RENEW_MIN_MS: f64 = 110.0;
/// Direction change (radians, ~12 deg) that triggers a fresh horizon task so corners stay tight.
pub const GO_RENEW_DIR_RAD: f32 = 12.0 * std::f32::consts::PI / 180.0;
/// Destination drift (m) that triggers a fresh horizon task.
pub const GO_RENEW_DRIFT_M: f32 = 1.3;
/// Settle-to-spot drift (m) that triggers a fresh settle task.
pub const SETTLE_RENEW_DRIFT_M: f32 = 0.30;
/// Periodic refresh interval (ms) while lagging behind a moving peer so curved paths stay tight.
pub const GO_LAG_REFRESH_MS: f64 = 350.0;
pub const GO_LAG_REFRESH_GAP_M: f32 = 1.0;
/// Exponential smoothing factor for moving travel direction (responsive on 90/180 deg turns).
pub const DIR_EMA_ALPHA: f32 = 0.65;

/// Native sprint/catch-up playback rate boost (`SET_PED_MOVE_RATE_OVERRIDE`, verified engine cap `1.15`).
pub const SPRINT_RATE_ALONG_M: f32 = 0.35;
pub const SPRINT_RATE_ENGINE_MAX: f32 = 1.15;

/// Consecutive ticks of `GET_SCRIPT_TASK_STATUS >= 3` confirming interruption.
pub const TASK_ENDED_CONFIRM_TICKS: u8 = 2;

/// Standing turn parameters (`TASK_ACHIEVE_HEADING`).
/// Hysteresis (`15 deg` start / `8 deg` done) stays comfortably above RAGE's natural heading tolerance.
pub const TURN_START_RAD: f32 = 15.0 * std::f32::consts::PI / 180.0;
pub const TURN_DONE_RAD: f32 = 8.0 * std::f32::consts::PI / 180.0;
pub const TURN_TIMEOUT_MS: i32 = 1_000;
pub const TURN_REISSUE_MS: f64 = 180.0;
pub const TURN_RETRY_MS: f64 = 350.0;

/// Native crouch stance transition parameters (`TASK_SET_CROUCH_MOVEMENT`).
pub const CROUCH_HOLD_MAX_TICKS: u8 = 2;
pub const CROUCH_HOLD_MAX_MS: f64 = 90.0;
pub const CROUCH_RETRY_MS: f64 = 280.0;
pub const CROUCH_MAX_RETRIES: u8 = 3;

/// Post-climb jump suppression window (ms) preventing trailing `CTaskJump` vault bits
/// from firing a spurious second `TASK_JUMP` right after landing over an obstacle.
pub const POST_CLIMB_JUMP_SUPPRESS_MS: f64 = 450.0;

/// Fail-closed live ped readiness state evaluated before issuing any movement or stance task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskGate {
    pub present: bool,
    pub dead: bool,
    pub in_vehicle: bool,
    pub ragdoll: bool,
    pub falling: bool,
    pub getting_up: bool,
    pub jumping: bool,
    pub climbing: bool,
    pub climbing_ladder: bool,
    pub vaulting: bool,
    pub swimming: bool,
}

impl TaskGate {
    /// Constructs a [`TaskGate`] from a live entity presence check and [`walk::MoveGuard`].
    pub const fn from_guard(present: bool, g: walk::MoveGuard) -> Self {
        Self {
            present,
            dead: g.dead,
            in_vehicle: g.in_vehicle,
            ragdoll: g.ragdoll,
            falling: g.falling,
            getting_up: g.getting_up,
            jumping: g.jumping,
            climbing: g.climbing,
            climbing_ladder: g.climbing_ladder,
            vaulting: g.vaulting,
            swimming: g.swimming,
        }
    }

    /// Strict fail-closed check: ped must be positively present, alive, and settled.
    pub const fn can_take_task(&self) -> bool {
        self.present && !self.dead && !self.ragdoll && !self.falling && !self.getting_up
    }

    /// Safe for ground locomotion, crouch stance transitions, standing turns, or jumping.
    pub const fn allows_locomotion(&self) -> bool {
        self.can_take_task()
            && !self.in_vehicle
            && !self.jumping
            && !self.climbing
            && !self.climbing_ladder
            && !self.vaulting
            && !self.swimming
    }

    pub const fn allows_crouch(&self) -> bool {
        self.allows_locomotion()
    }

    pub const fn allows_jump(&self) -> bool {
        self.allows_locomotion()
    }

    /// Safe for `TASK_CLIMB` / `TASK_CLIMB_LADDER` (permitted while swimming out onto a dock).
    pub const fn allows_climb(&self) -> bool {
        self.present
            && !self.dead
            && !self.in_vehicle
            && !self.ragdoll
            && !self.getting_up
            && !self.jumping
            && !self.falling
            && !self.climbing
            && !self.climbing_ladder
            && !self.vaulting
    }

    /// Safe for mid-jump ledge grabs (permitted while jumping or falling).
    pub const fn allows_parkour_climb(&self) -> bool {
        self.present
            && !self.dead
            && !self.in_vehicle
            && !self.ragdoll
            && !self.getting_up
            && !self.climbing
            && !self.climbing_ladder
            && !self.vaulting
    }
}

/// Output of [`CrouchController::step`] for one tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrouchStep {
    /// Stance already matches (or ped cannot transition now); yield to locomotion.
    Idle,
    /// Issue `TASK_SET_CROUCH_MOVEMENT(ped, stance, true)` (`0` = stand, `1` = crouch)
    /// and hold primary tasks this tick so the 1-frame stance task executes cleanly.
    Apply { stance: i32 },
    /// Hold primary tasks for 1-2 ticks while waiting for `CPedLoco` to commit the stance.
    Hold,
}

impl CrouchStep {
    pub const fn owns_primary_task(self) -> bool {
        !matches!(self, CrouchStep::Idle)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PendingCrouch {
    target_crouch: bool,
    since_ms: f64,
    ticks_held: u8,
}

/// Pure native crouch state machine driving `TASK_SET_CROUCH_MOVEMENT(ped, 0|1, true)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CrouchController {
    applied_crouch: bool,
    last_wanted: bool,
    pending: Option<PendingCrouch>,
    retries: u8,
    last_cmd_ms: f64,
}

impl Default for CrouchController {
    fn default() -> Self {
        Self {
            applied_crouch: false,
            last_wanted: false,
            pending: None,
            retries: 0,
            last_cmd_ms: f64::MIN,
        }
    }
}

impl CrouchController {
    /// Full reset (e.g. stand-in respawn or vehicle exit).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Call whenever external `ClearPedTasks` or teleport runs so crouch re-verifies against
    /// live engine state without assuming the previous stance survived.
    pub fn on_tasks_cleared(&mut self) {
        self.pending = None;
        self.retries = 0;
        self.applied_crouch = false;
    }

    /// Whether a crouch stance transition currently needs exclusive ownership of the primary task slot.
    pub fn wants_exclusive(&self, want_crouch: bool, live_stance: Option<u32>, able: bool, now_ms: f64) -> bool {
        if !able {
            return false;
        }
        let confirmed = live_stance.map(|s| matches!(s, 1 | 2 | 4));
        if let Some(p) = self.pending
            && p.target_crouch == want_crouch
        {
            if confirmed == Some(p.target_crouch) {
                return false;
            }
            if p.ticks_held < CROUCH_HOLD_MAX_TICKS && (now_ms - p.since_ms) < CROUCH_HOLD_MAX_MS {
                return true;
            }
        }
        let needs_apply = match confirmed {
            Some(c) => c != want_crouch,
            None => self.applied_crouch != want_crouch,
        };
        if !needs_apply {
            return false;
        }
        let toggled = want_crouch != self.last_wanted;
        toggled || (self.retries < CROUCH_MAX_RETRIES && now_ms - self.last_cmd_ms >= CROUCH_RETRY_MS)
    }

    /// Advances the crouch stance controller for one tick.
    pub fn step(&mut self, want_crouch: bool, live_stance: Option<u32>, able: bool, now_ms: f64) -> CrouchStep {
        if want_crouch != self.last_wanted {
            self.last_wanted = want_crouch;
            self.retries = 0;
            if self.pending.is_some_and(|p| p.target_crouch != want_crouch) {
                self.pending = None;
            }
        }
        if !able {
            self.pending = None;
            return CrouchStep::Idle;
        }

        let confirmed = live_stance.map(|s| matches!(s, 1 | 2 | 4));
        if let Some(mut p) = self.pending {
            if confirmed == Some(p.target_crouch) {
                self.applied_crouch = p.target_crouch;
                self.pending = None;
                self.retries = 0;
                return CrouchStep::Idle;
            }
            if p.ticks_held < CROUCH_HOLD_MAX_TICKS && (now_ms - p.since_ms) < CROUCH_HOLD_MAX_MS {
                p.ticks_held = p.ticks_held.saturating_add(1);
                self.pending = Some(p);
                return CrouchStep::Hold;
            }
            // Hold budget elapsed: release primary slot so locomotion never freezes.
            self.pending = None;
            if live_stance.is_none() {
                self.applied_crouch = p.target_crouch;
            }
            return CrouchStep::Idle;
        }

        let needs_apply = match confirmed {
            Some(c) => c != want_crouch,
            None => self.applied_crouch != want_crouch,
        };
        if !needs_apply {
            self.applied_crouch = want_crouch;
            self.retries = 0;
            return CrouchStep::Idle;
        }

        if self.retries >= CROUCH_MAX_RETRIES || now_ms - self.last_cmd_ms < CROUCH_RETRY_MS {
            return CrouchStep::Idle;
        }

        self.retries = self.retries.saturating_add(1);
        self.last_cmd_ms = now_ms;
        self.pending = Some(PendingCrouch { target_crouch: want_crouch, since_ms: now_ms, ticks_held: 0 });
        CrouchStep::Apply { stance: if want_crouch { 1 } else { 0 } }
    }
}

/// Parameters for `TASK_GO_STRAIGHT_TO_COORD` (10 cells packed in 0x50 bytes).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GoOrder {
    pub to: Vec3,
    pub pace: f32,
    pub heading: f32,
    pub slide_m: f32,
}

impl GoOrder {
    /// Packs the verified 10-cell (`0x50` bytes) parameter block for `TASK_GO_STRAIGHT_TO_COORD`.
    pub fn cells(&self) -> [u64; 10] {
        let mut record = [0u8; 0x50];
        for (i, c) in self.to.iter().enumerate() {
            record[4 * i..4 * i + 4].copy_from_slice(&c.to_le_bytes());
        }
        record[0x10..0x14].copy_from_slice(&self.pace.to_le_bytes());
        record[0x14..0x18].copy_from_slice(&(-1i32).to_le_bytes());
        record[0x1c..0x20].copy_from_slice(&self.slide_m.to_le_bytes());
        record[0x20..0x24].copy_from_slice(&self.heading.to_le_bytes());
        let mut out = [0u64; 10];
        let (words, _) = record.as_chunks::<8>();
        for (cell, bytes) in out.iter_mut().zip(words) {
            *cell = u64::from_le_bytes(*bytes);
        }
        out
    }
}

/// Primary task command emitted by [`FootWalker::step`] for one tick.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum FootOrder {
    /// Keep current engine task running untouched.
    #[default]
    None,
    /// Issue `TASK_GO_STRAIGHT_TO_COORD`.
    GoStraight(GoOrder),
    /// Issue `TASK_ACHIEVE_HEADING(ped, heading_rad, timeout_ms)` for a clean in-place turn.
    AchieveHeading { heading: f32, timeout_ms: i32 },
    /// Issue `TASK_STAND_STILL(ped, -1)` once settled and facing the right direction.
    StandStill,
}

/// Complete single-tick output of [`FootWalker::step`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FootPlan {
    pub order: FootOrder,
    /// Continuous `SET_PED_DESIRED_MOVE_BLEND_RATIO` (`1.0..=3.0`) while walking/settling.
    pub desired_blend: Option<f32>,
    /// Native `SET_PED_MOVE_RATE_OVERRIDE` (`1.0..=1.15`, or `Some(1.0)` when restoring).
    pub move_rate: Option<f32>,
    /// Gentle `SET_PED_DESIRED_HEADING` hint during turns.
    pub desired_heading: Option<f32>,
}

/// Per-tick observation fed to [`FootWalker::step`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FootObs {
    pub here: Vec3,
    pub facing: f32,
    pub target_pos: Vec3,
    pub target_vel: Vec3,
    pub target_heading: f32,
    pub target_move_speed: f32,
    pub sprinting: bool,
    pub crouching: bool,
    pub paused: bool,
    /// True if `GET_SCRIPT_TASK_STATUS(ped, CMD_ID_GO_STRAIGHT) >= 3`.
    pub go_task_ended: bool,
    /// True if `GET_SCRIPT_TASK_STATUS(ped, CMD_ID_ACHIEVE_HEADING) >= 3`.
    pub turn_task_ended: bool,
    pub now_ms: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum WalkerMode {
    Idle,
    Moving {
        order: GoOrder,
        dir: [f32; 2],
        issued_ms: f64,
        age_ticks: u32,
    },
    Settling {
        order: GoOrder,
        issued_ms: f64,
        age_ticks: u32,
    },
    Turning {
        heading: f32,
        issued_ms: f64,
    },
    Standing,
}

/// Pure, deterministic on-foot locomotion planner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FootWalker {
    mode: WalkerMode,
    was_moving: bool,
    dir_ema: Option<[f32; 2]>,
    ended_streak: u8,
    boosted_rate: bool,
}

impl Default for FootWalker {
    fn default() -> Self {
        Self {
            mode: WalkerMode::Idle,
            was_moving: false,
            dir_ema: None,
            ended_streak: 0,
            boosted_rate: false,
        }
    }
}

impl FootWalker {
    /// Clears cached orders (call on teleport, vehicle entry, or mode handoff).
    pub fn forget(&mut self) {
        self.mode = WalkerMode::Idle;
        self.ended_streak = 0;
        self.dir_ema = None;
    }

    /// Whether the walker currently owns an active `TASK_GO_STRAIGHT_TO_COORD` order.
    pub fn is_walking(&self) -> bool {
        matches!(self.mode, WalkerMode::Moving { .. } | WalkerMode::Settling { .. })
    }

    /// Whether the walker currently holds `TASK_STAND_STILL(-1)`.
    pub fn is_standing(&self) -> bool {
        matches!(self.mode, WalkerMode::Standing)
    }

    /// Whether the walker currently holds `TASK_ACHIEVE_HEADING`.
    pub fn is_turning(&self) -> bool {
        matches!(self.mode, WalkerMode::Turning { .. })
    }

    /// Whether the caller should probe `GET_SCRIPT_TASK_STATUS(ped, CMD_ID_GO_STRAIGHT)` this tick.
    pub fn wants_go_status(&self) -> bool {
        matches!(self.mode, WalkerMode::Moving { age_ticks, .. } | WalkerMode::Settling { age_ticks, .. } if age_ticks >= 2)
    }

    /// Whether the caller should probe `GET_SCRIPT_TASK_STATUS(ped, CMD_ID_ACHIEVE_HEADING)` this tick.
    pub fn wants_turn_status(&self) -> bool {
        matches!(self.mode, WalkerMode::Turning { .. })
    }

    /// Plans one tick of native on-foot locomotion.
    pub fn step(&mut self, o: &FootObs, tune: &Tune) -> FootPlan {
        let mut plan = FootPlan::default();
        if !o.here.iter().chain(o.target_pos.iter()).all(|c| c.is_finite()) {
            return plan;
        }

        let vel_xy = if o.target_vel[0].is_finite() && o.target_vel[1].is_finite() {
            o.target_vel[0].hypot(o.target_vel[1])
        } else {
            0.0
        };
        let remote_speed = vel_xy.max(if o.target_move_speed.is_finite() { o.target_move_speed } else { 0.0 });
        let remote_moving = if o.paused {
            false
        } else if self.was_moving {
            remote_speed >= MOVING_OFF_MPS || o.sprinting
        } else {
            remote_speed >= MOVING_ON_MPS || o.sprinting
        };
        self.was_moving = remote_moving;

        let gap_xy = walk::far_xy(o.here, o.target_pos);
        let dz = o.target_pos[2] - o.here[2];
        let gap_3d = walk::far(o.here, o.target_pos);

        // Track consecutive engine task-ended confirmations.
        let task_ended_now = match self.mode {
            WalkerMode::Moving { .. } | WalkerMode::Settling { .. } => o.go_task_ended,
            WalkerMode::Turning { .. } => o.turn_task_ended,
            _ => false,
        };
        if task_ended_now {
            self.ended_streak = self.ended_streak.saturating_add(1);
        } else {
            self.ended_streak = 0;
        }
        let interrupted = self.ended_streak >= TASK_ENDED_CONFIRM_TICKS;

        // 1. Remote player is actively moving -> long-horizon TASK_GO_STRAIGHT_TO_COORD.
        if remote_moving {
            let raw_dir = if vel_xy >= MOVING_ON_MPS {
                [o.target_vel[0] / vel_xy, o.target_vel[1] / vel_xy]
            } else {
                [-o.target_heading.sin(), o.target_heading.cos()]
            };
            let dir = smooth_dir(self.dir_ema, raw_dir);
            self.dir_ema = Some(dir);

            let max_h = if o.crouching { CROUCH_HORIZON_MAX_M } else { HORIZON_MAX_M };
            let min_h = if o.crouching { 3.5 } else { HORIZON_MIN_M };
            let horizon = (remote_speed * HORIZON_S).clamp(min_h, max_h);
            let lead_z = if o.target_vel[2].is_finite() {
                (o.target_vel[2] * (horizon / remote_speed.max(0.5))).clamp(-1.8, 1.8)
            } else {
                0.0
            };
            let to = [o.target_pos[0] + dir[0] * horizon, o.target_pos[1] + dir[1] * horizon, o.target_pos[2] + lead_z];

            let along = (o.target_pos[0] - o.here[0]) * dir[0] + (o.target_pos[1] - o.here[1]) * dir[1];
            let mut base = tune.pace(remote_speed).max(1.0);
            if o.sprinting && !o.crouching {
                base = base.max(2.75);
            }
            let catch = (along * 0.55).clamp(-0.4, 1.2);
            let max_blend = if o.crouching { 2.0 } else { 3.0 };
            let blend = (base + catch).clamp(1.0, max_blend);
            let quantized_pace = ((blend * 4.0).round() / 4.0).clamp(1.0, max_blend);

            plan.desired_blend = Some(blend);
            plan.move_rate = self.update_move_rate(sprint_move_rate(o.sprinting, o.crouching, blend, along));

            let next_order = GoOrder {
                to,
                pace: quantized_pace,
                heading: GO_STRAIGHT_NO_HEADING,
                slide_m: GO_STRAIGHT_SLIDE_M,
            };

            let (issue, age_ticks) = match self.mode {
                WalkerMode::Moving { order, dir: prev_dir, issued_ms, age_ticks } => {
                    let elapsed = o.now_ms - issued_ms;
                    let dir_delta = angle_between(prev_dir, dir);
                    let drift = walk::far_xy(order.to, next_order.to);
                    let pace_jump = (order.pace - next_order.pace).abs() >= 0.5;
                    let lag_refresh = elapsed >= GO_LAG_REFRESH_MS && gap_xy > GO_LAG_REFRESH_GAP_M;
                    let should_renew = interrupted
                        || (elapsed >= GO_RENEW_MIN_MS
                            && (dir_delta >= GO_RENEW_DIR_RAD || drift >= GO_RENEW_DRIFT_M || pace_jump || lag_refresh));
                    (should_renew, age_ticks.saturating_add(1))
                }
                _ => (true, 0),
            };

            if issue {
                plan.order = FootOrder::GoStraight(next_order);
                self.mode = WalkerMode::Moving { order: next_order, dir, issued_ms: o.now_ms, age_ticks: 0 };
                self.ended_streak = 0;
            } else if let WalkerMode::Moving { order, dir: prev_dir, issued_ms, .. } = self.mode {
                self.mode = WalkerMode::Moving { order, dir: prev_dir, issued_ms, age_ticks };
            }
            return plan;
        }

        // Not moving remotely: clear EMA and restore normal playback rate.
        self.dir_ema = None;
        plan.move_rate = self.update_move_rate(None);

        // 2. Remote is stopped, but stand-in still needs to walk into its final spot.
        let need_settle = match self.mode {
            WalkerMode::Standing | WalkerMode::Turning { .. } => {
                gap_xy > LEAVE_STAND_M || (dz.abs() > LEAVE_STAND_DZ_M && gap_3d > LEAVE_STAND_M)
            }
            _ => gap_xy > ARRIVE_M || (dz.abs() > LEAVE_STAND_DZ_M && gap_3d > ARRIVE_M),
        };
        if need_settle {
            let max_blend = if o.crouching { 2.0 } else { 2.6 };
            let blend = if gap_3d > 3.5 {
                max_blend
            } else if gap_3d > 1.5 {
                1.8_f32.min(max_blend)
            } else {
                1.0
            };
            plan.desired_blend = Some(blend);
            let next_order = GoOrder {
                to: o.target_pos,
                pace: ((blend * 4.0).round() / 4.0).clamp(1.0, max_blend),
                heading: o.target_heading,
                slide_m: GO_STRAIGHT_SLIDE_M,
            };
            let (issue, age_ticks) = match self.mode {
                WalkerMode::Settling { order, issued_ms, age_ticks } => {
                    let elapsed = o.now_ms - issued_ms;
                    let drift = walk::far(order.to, next_order.to);
                    let heading_changed = walk::turn(order.heading, next_order.heading) > TURN_START_RAD;
                    let should_renew = interrupted
                        || (elapsed >= GO_RENEW_MIN_MS && (drift >= SETTLE_RENEW_DRIFT_M || heading_changed));
                    (should_renew, age_ticks.saturating_add(1))
                }
                _ => (true, 0),
            };
            if issue {
                plan.order = FootOrder::GoStraight(next_order);
                self.mode = WalkerMode::Settling { order: next_order, issued_ms: o.now_ms, age_ticks: 0 };
                self.ended_streak = 0;
            } else if let WalkerMode::Settling { order, issued_ms, .. } = self.mode {
                self.mode = WalkerMode::Settling { order, issued_ms, age_ticks };
            }
            return plan;
        }

        // 3. Standing in place: native TASK_ACHIEVE_HEADING for clean in-place turns.
        let yaw_err = walk::turn(o.facing, o.target_heading);
        let want_turn = match self.mode {
            WalkerMode::Turning { .. } => yaw_err > TURN_DONE_RAD,
            _ => yaw_err > TURN_START_RAD,
        };
        if want_turn {
            let issue_turn = match self.mode {
                WalkerMode::Turning { heading, issued_ms } => {
                    let elapsed = o.now_ms - issued_ms;
                    let target_moved = walk::turn(heading, o.target_heading) > TURN_START_RAD && elapsed >= TURN_REISSUE_MS;
                    let retry = interrupted && elapsed >= TURN_RETRY_MS;
                    target_moved || retry
                }
                _ => true,
            };
            plan.desired_heading = Some(o.target_heading);
            if issue_turn {
                plan.order = FootOrder::AchieveHeading { heading: o.target_heading, timeout_ms: TURN_TIMEOUT_MS };
                self.mode = WalkerMode::Turning { heading: o.target_heading, issued_ms: o.now_ms };
                self.ended_streak = 0;
            }
            return plan;
        }

        // 4. Settled and facing the target direction -> TASK_STAND_STILL(-1) once.
        if !matches!(self.mode, WalkerMode::Standing) {
            plan.order = FootOrder::StandStill;
            self.mode = WalkerMode::Standing;
            self.ended_streak = 0;
        }
        plan
    }

    fn update_move_rate(&mut self, desired: Option<f32>) -> Option<f32> {
        match desired {
            Some(r) if r > 1.005 => {
                self.boosted_rate = true;
                Some(r.clamp(1.0, SPRINT_RATE_ENGINE_MAX))
            }
            _ if self.boosted_rate => {
                self.boosted_rate = false;
                Some(1.0)
            }
            _ => None,
        }
    }
}

/// Computes native `SET_PED_MOVE_RATE_OVERRIDE` (`1.0..=1.15`) when trailing a running/sprinting peer.
pub fn sprint_move_rate(sprinting: bool, crouching: bool, blend: f32, along_m: f32) -> Option<f32> {
    if crouching || (!sprinting && blend < 1.8) || !along_m.is_finite() || along_m <= SPRINT_RATE_ALONG_M {
        return None;
    }
    let extra = ((along_m - SPRINT_RATE_ALONG_M) * 0.18).clamp(0.0, SPRINT_RATE_ENGINE_MAX - 1.0);
    (extra > 0.01).then_some(1.0 + extra)
}

/// Pure single-owner rising-edge jump controller with post-climb suppression and early landing release.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JumpController {
    was_jumping: bool,
    last_jump_ms: f64,
    hold_until_ms: f64,
    suppress_until_ms: f64,
}

impl Default for JumpController {
    fn default() -> Self {
        Self {
            was_jumping: false,
            last_jump_ms: f64::MIN,
            hold_until_ms: f64::MIN,
            suppress_until_ms: f64::MIN,
        }
    }
}

/// Single-tick output of [`JumpController::step`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JumpAction {
    pub trigger: bool,
    pub hold_walk: bool,
}

impl JumpController {
    pub fn reset(&mut self) {
        let suppress = self.suppress_until_ms;
        *self = Self { suppress_until_ms: suppress, ..Self::default() };
    }

    /// Suppresses trailing `CTaskJump` bits for [`POST_CLIMB_JUMP_SUPPRESS_MS`] right after a climb/vault.
    pub fn note_climb_activity(&mut self, now_ms: f64) {
        self.hold_until_ms = f64::MIN;
        self.suppress_until_ms = now_ms + POST_CLIMB_JUMP_SUPPRESS_MS;
    }

    pub fn is_holding(&self, now_ms: f64) -> bool {
        now_ms < self.hold_until_ms
    }

    /// Keeps rising-edge state in sync on non-Jump ticks so consecutive jumps
    /// (Jump #1 -> land -> Locomotion -> Jump #2) never stay latched at `was_jumping = true`.
    pub fn observe_remote(&mut self, remote_jumping: bool) {
        if !remote_jumping {
            self.was_jumping = false;
        }
    }

    pub fn step(&mut self, remote_jumping: bool, near: bool, gate: TaskGate, now_ms: f64) -> JumpAction {
        let rose = remote_jumping && !self.was_jumping;
        self.was_jumping = remote_jumping;

        let mut act = JumpAction::default();
        if rose
            && near
            && gate.allows_jump()
            && now_ms >= self.suppress_until_ms
            && now_ms - self.last_jump_ms >= walk::JUMP_COOLDOWN_MS
        {
            act.trigger = true;
            act.hold_walk = true;
            self.last_jump_ms = now_ms;
            self.hold_until_ms = now_ms + walk::JUMP_HOLD_MS;
            return act;
        }

        if now_ms < self.hold_until_ms {
            let min_done = now_ms - self.last_jump_ms >= walk::JUMP_MIN_HOLD_MS;
            if min_done && !gate.jumping && !gate.falling {
                self.hold_until_ms = f64::MIN;
            } else {
                act.hold_walk = true;
            }
        }
        act
    }
}

fn smooth_dir(prev: Option<[f32; 2]>, raw: [f32; 2]) -> [f32; 2] {
    let Some(p) = prev else { return norm2(raw) };
    let bx = p[0] + (raw[0] - p[0]) * DIR_EMA_ALPHA;
    let by = p[1] + (raw[1] - p[1]) * DIR_EMA_ALPHA;
    norm2([bx, by])
}

fn norm2(v: [f32; 2]) -> [f32; 2] {
    let m = v[0].hypot(v[1]);
    if m > 1e-4 && m.is_finite() { [v[0] / m, v[1] / m] } else { [0.0, 1.0] }
}

fn angle_between(a: [f32; 2], b: [f32; 2]) -> f32 {
    (a[0] * b[0] + a[1] * b[1]).clamp(-1.0, 1.0).acos()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settled_gate() -> TaskGate {
        TaskGate { present: true, ..TaskGate::default() }
    }

    #[test]
    fn task_gate_is_fail_closed() {
        assert!(!TaskGate::default().can_take_task(), "absent ped must be refused");
        assert!(settled_gate().allows_locomotion());
        assert!(!TaskGate { dead: true, ..settled_gate() }.can_take_task());
        assert!(!TaskGate { ragdoll: true, ..settled_gate() }.can_take_task());
        assert!(!TaskGate { falling: true, ..settled_gate() }.can_take_task());
        assert!(!TaskGate { getting_up: true, ..settled_gate() }.can_take_task());
        assert!(!TaskGate { swimming: true, ..settled_gate() }.allows_locomotion());
        assert!(TaskGate { swimming: true, ..settled_gate() }.allows_climb(), "water-to-dock climb permitted");
        assert!(TaskGate { jumping: true, ..settled_gate() }.allows_parkour_climb(), "mid-air ledge grab permitted");
    }

    #[test]
    fn crouch_controller_holds_exclusively_until_engine_confirms_then_releases() {
        let mut cc = CrouchController::default();

        // Idle standing: no work.
        assert_eq!(cc.step(false, Some(0), true, 100.0), CrouchStep::Idle);

        // Toggle crouch ON -> emits Apply(1) and holds primary task slot.
        assert!(cc.wants_exclusive(true, Some(0), true, 200.0));
        assert_eq!(cc.step(true, Some(0), true, 200.0), CrouchStep::Apply { stance: 1 });

        // Next tick (16 ms later): engine still transitioning (stance=0) -> holds primary slot!
        assert!(cc.wants_exclusive(true, Some(0), true, 216.0));
        assert_eq!(cc.step(true, Some(0), true, 216.0), CrouchStep::Hold);

        // Next tick (33 ms later): CPedLoco confirms stance=1 -> immediately yields to crouch-walk!
        assert!(!cc.wants_exclusive(true, Some(1), true, 233.0));
        assert_eq!(cc.step(true, Some(1), true, 233.0), CrouchStep::Idle);

        // Standing back up -> emits Apply(0) immediately on toggle.
        assert!(cc.wants_exclusive(false, Some(1), true, 500.0));
        assert_eq!(cc.step(false, Some(1), true, 500.0), CrouchStep::Apply { stance: 0 });
        assert_eq!(cc.step(false, Some(0), true, 516.0), CrouchStep::Idle);
    }

    #[test]
    fn crouch_controller_never_freezes_if_engine_refuses_and_bounds_retries() {
        let mut cc = CrouchController::default();
        assert_eq!(cc.step(true, Some(0), true, 0.0), CrouchStep::Apply { stance: 1 });
        assert_eq!(cc.step(true, Some(0), true, 16.0), CrouchStep::Hold);
        assert_eq!(cc.step(true, Some(0), true, 32.0), CrouchStep::Hold);
        // After 2 hold ticks, yields so walking is never frozen.
        assert_eq!(cc.step(true, Some(0), true, 48.0), CrouchStep::Idle);
        // Inside retry cooldown -> stays idle.
        assert_eq!(cc.step(true, Some(0), true, 150.0), CrouchStep::Idle);
        // Retry #2 after cooldown.
        assert_eq!(cc.step(true, Some(0), true, 300.0), CrouchStep::Apply { stance: 1 });
        // Finish hold, retry #3, then stop retrying until user toggles.
        assert_eq!(cc.step(true, Some(0), true, 400.0), CrouchStep::Idle);
        assert_eq!(cc.step(true, Some(0), true, 600.0), CrouchStep::Apply { stance: 1 });
        assert_eq!(cc.step(true, Some(0), true, 700.0), CrouchStep::Idle);
        assert_eq!(cc.step(true, Some(0), true, 2_000.0), CrouchStep::Idle, "capped at max retries");
    }

    #[test]
    fn foot_walker_uses_long_horizon_without_spamming_orders_and_boosts_sprint_rate() {
        let mut w = FootWalker::default();
        let tune = Tune::DEFAULT;
        let base = FootObs {
            here: [0.0, 0.0, 1.0],
            facing: 0.0,
            target_pos: [0.0, 2.0, 1.0],
            target_vel: [0.0, 7.0, 0.0],
            target_heading: 0.0,
            target_move_speed: 7.0,
            sprinting: true,
            now_ms: 1_000.0,
            ..FootObs::default()
        };

        // Tick 0: issues one long-horizon GoStraight with NO_HEADING sentinel and sprint boost.
        let p0 = w.step(&base, &tune);
        match p0.order {
            FootOrder::GoStraight(g) => {
                assert_eq!(g.heading, GO_STRAIGHT_NO_HEADING);
                assert!((g.slide_m - GO_STRAIGHT_SLIDE_M).abs() < 1e-6);
                assert!(g.to[1] >= 10.0, "long horizon ahead of runner: {:?}", g.to);
            }
            other => panic!("expected GoStraight, got {other:?}"),
        }
        let rate = p0.move_rate.expect("sprint boost active while 2 m behind");
        assert!(rate > 1.0 && rate <= SPRINT_RATE_ENGINE_MAX);

        // 50 ms later along same line: NO task spam, continuous blend stays active!
        let p1 = w.step(&FootObs { now_ms: 1_016.0, ..base }, &tune);
        assert_eq!(p1.order, FootOrder::None);
        let p2 = w.step(&FootObs { now_ms: 1_033.0, ..base }, &tune);
        assert_eq!(p2.order, FootOrder::None);
        assert!(p2.desired_blend.is_some());

        // Two consecutive ticks of engine task ended -> renews immediately even inside 120 ms!
        let p3 = w.step(&FootObs { now_ms: 1_050.0, go_task_ended: true, ..base }, &tune);
        assert_eq!(p3.order, FootOrder::None, "waits for 2nd confirmation tick");
        let p4 = w.step(&FootObs { now_ms: 1_066.0, go_task_ended: true, ..base }, &tune);
        assert!(matches!(p4.order, FootOrder::GoStraight(_)), "renews on confirmed interruption");
    }

    #[test]
    fn foot_walker_turns_in_place_natively_and_restores_move_rate() {
        let mut w = FootWalker::default();
        let tune = Tune::DEFAULT;
        // First trigger a sprint rate boost, then stop in place facing East while peer faces North.
        let _ = w.step(
            &FootObs {
                here: [0.0, 0.0, 1.0],
                target_pos: [0.0, 2.5, 1.0],
                target_vel: [0.0, 7.0, 0.0],
                target_move_speed: 7.0,
                sprinting: true,
                now_ms: 100.0,
                ..FootObs::default()
            },
            &tune,
        );
        let turn_plan = w.step(
            &FootObs {
                here: [0.0, 2.4, 1.0],
                facing: 1.0,
                target_pos: [0.0, 2.5, 1.0],
                target_vel: [0.0, 0.0, 0.0],
                target_heading: 0.0,
                now_ms: 500.0,
                ..FootObs::default()
            },
            &tune,
        );
        assert_eq!(turn_plan.move_rate, Some(1.0), "restores normal move rate when stopping");
        assert_eq!(turn_plan.order, FootOrder::AchieveHeading { heading: 0.0, timeout_ms: TURN_TIMEOUT_MS });

        // Once facing within TURN_DONE_RAD, switches cleanly to StandStill once.
        let stand_plan = w.step(
            &FootObs {
                here: [0.0, 2.4, 1.0],
                facing: 0.03,
                target_pos: [0.0, 2.5, 1.0],
                target_heading: 0.0,
                now_ms: 700.0,
                ..FootObs::default()
            },
            &tune,
        );
        assert_eq!(stand_plan.order, FootOrder::StandStill);
        let idle_plan = w.step(
            &FootObs {
                here: [0.0, 2.4, 1.0],
                facing: 0.03,
                target_pos: [0.0, 2.5, 1.0],
                target_heading: 0.0,
                now_ms: 800.0,
                ..FootObs::default()
            },
            &tune,
        );
        assert_eq!(idle_plan.order, FootOrder::None);
    }

    #[test]
    fn jump_controller_triggers_once_releases_on_landing_and_suppresses_post_climb_hop() {
        let mut jc = JumpController::default();
        let g = settled_gate();

        let j0 = jc.step(true, true, g, 1_000.0);
        assert!(j0.trigger && j0.hold_walk);
        let j1 = jc.step(true, true, TaskGate { jumping: true, ..g }, 1_100.0);
        assert!(!j1.trigger && j1.hold_walk);
        // Landed after JUMP_MIN_HOLD_MS -> releases early!
        let j2 = jc.step(false, true, g, 1_450.0);
        assert!(!j2.trigger && !j2.hold_walk);

        // Trailing jump bit right after a climb/vault is suppressed.
        jc.note_climb_activity(2_000.0);
        let j3 = jc.step(true, true, g, 2_200.0);
        assert!(!j3.trigger && !j3.hold_walk, "post-climb trailing jump bit suppressed");

        // Consecutive jump after arbiter left Jump mode while remote_jumping fell to false:
        // observe_remote(false) clears was_jumping so Jump #2 fires cleanly!
        jc.observe_remote(false);
        let j4 = jc.step(true, true, g, 3_000.0);
        assert!(j4.trigger && j4.hold_walk, "second jump must fire cleanly after observe_remote(false)");
    }
}
