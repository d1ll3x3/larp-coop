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
/// Post-vehicle-exit jump suppression window (ms) preventing exit/bailout/truck-bed
/// `pflag::JUMPING` bits from firing a spurious `TASK_JUMP` right out of a vehicle door.
pub const POST_VEH_EXIT_JUMP_SUPPRESS_MS: f64 = 600.0;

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
            if live_stance.is_none() {
                return false;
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
        let toggled = want_crouch != self.last_wanted;
        if toggled {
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
            // Hold budget elapsed: clear pending. If retry cooldown has not elapsed yet (or no
            // live stance probe is available), release the primary slot so locomotion never freezes.
            self.pending = None;
            if live_stance.is_none() {
                self.applied_crouch = p.target_crouch;
                return CrouchStep::Idle;
            }
            if now_ms - self.last_cmd_ms < CROUCH_RETRY_MS {
                return CrouchStep::Idle;
            }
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

        if self.retries >= CROUCH_MAX_RETRIES || (!toggled && now_ms - self.last_cmd_ms < CROUCH_RETRY_MS) {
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
        self.was_moving = false;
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
            remote_speed >= MOVING_OFF_MPS
        } else {
            remote_speed >= MOVING_ON_MPS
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

/// Single-tick output of [`SwimWalker::step`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SwimStep {
    /// Issue `TASK_GO_STRAIGHT_TO_COORD` with these parameters when `Some`.
    pub order: Option<walk::Walk>,
    /// Continuous `SET_PED_DESIRED_MOVE_BLEND_RATIO` (`1.0..=3.0`) while actively swimming.
    pub desired_blend: Option<f32>,
}

/// Pure order-memory and interruption tracker for native 3D swimming (`TASK_GO_STRAIGHT_TO_COORD`).
///
/// Mirrors [`FootWalker`]'s cached-order and `GET_SCRIPT_TASK_STATUS` interruption recovery so
/// steady swimming keeps continuous blend updates without re-issuing redundant move tasks,
/// while genuine handoffs, exits, teleports, idle treading, or interrupted native tasks cleanly
/// invalidate the cached order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SwimWalker {
    order: Option<walk::Walk>,
    told_ms: f64,
    age_ticks: u32,
    ended_streak: u8,
}

impl Default for SwimWalker {
    fn default() -> Self {
        Self { order: None, told_ms: f64::MIN, age_ticks: 0, ended_streak: 0 }
    }
}

impl SwimWalker {
    /// Clears cached swim orders (call on teleport, mode handoff, exit, or task clear).
    pub fn forget(&mut self) {
        self.order = None;
        self.told_ms = f64::MIN;
        self.age_ticks = 0;
        self.ended_streak = 0;
    }

    /// Whether a cached `TASK_GO_STRAIGHT_TO_COORD` swim order is currently active.
    pub const fn is_active(&self) -> bool {
        self.order.is_some()
    }

    /// Whether the caller should probe `GET_SCRIPT_TASK_STATUS(ped, CMD_ID_GO_STRAIGHT)` this tick.
    pub const fn wants_go_status(&self) -> bool {
        self.order.is_some() && self.age_ticks >= 2
    }

    /// Plans one tick of native swim task issuance and continuous move-blend updates.
    pub fn step(
        &mut self,
        next: Option<walk::Walk>,
        blend: Option<f32>,
        go_task_ended: bool,
        now_ms: f64,
        tune: &Tune,
    ) -> SwimStep {
        let Some(next) = next else {
            self.forget();
            return SwimStep::default();
        };

        if self.order.is_some() && go_task_ended {
            self.ended_streak = self.ended_streak.saturating_add(1);
        } else {
            self.ended_streak = 0;
        }
        let interrupted = self.ended_streak >= TASK_ENDED_CONFIRM_TICKS;

        let desired_blend = blend.unwrap_or(next.pace).clamp(1.0, 3.0);
        let had_order = self.order.is_some();
        let soon = now_ms - self.told_ms < GO_RENEW_MIN_MS;
        let should_issue = !had_order
            || interrupted
            || ((!soon || walk::changes_kind(self.order.as_ref(), &next))
                && walk::worth_telling(self.order.as_ref(), &next, tune));

        if should_issue {
            self.order = Some(next);
            self.told_ms = now_ms;
            self.age_ticks = 0;
            self.ended_streak = 0;
            SwimStep { order: Some(next), desired_blend: Some(desired_blend) }
        } else {
            self.age_ticks = self.age_ticks.saturating_add(1);
            SwimStep { order: None, desired_blend: Some(desired_blend) }
        }
    }
}

/// Pure single-owner rising-edge jump controller with post-climb suppression and early landing release.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JumpController {
    was_jumping: bool,
    last_wire_instance_id: u16,
    last_jump_ms: f64,
    hold_until_ms: f64,
    suppress_until_ms: f64,
}

impl Default for JumpController {
    fn default() -> Self {
        Self {
            was_jumping: false,
            last_wire_instance_id: 0,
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

    /// Clears wire-jump `instance_id` deduplication on peer reconnect, epoch reset, or slot
    /// invalidation so a reconnected peer's first jump (`instance_id == 1`) triggers cleanly.
    pub fn clear_wire_dedup(&mut self) {
        self.last_wire_instance_id = 0;
    }

    /// Suppresses trailing `CTaskJump` bits for [`POST_CLIMB_JUMP_SUPPRESS_MS`] right after a climb/vault.
    pub fn note_climb_activity(&mut self, now_ms: f64) {
        self.hold_until_ms = f64::MIN;
        if now_ms.is_finite() {
            self.suppress_until_ms = self.suppress_until_ms.max(now_ms + POST_CLIMB_JUMP_SUPPRESS_MS);
        }
    }

    /// Syncs jump rising-edge state and suppresses exit/bailout jump bits for
    /// [`POST_VEH_EXIT_JUMP_SUPPRESS_MS`] when leaving a vehicle or deck.
    pub fn note_vehicle_exit(&mut self, now_ms: f64, remote_jumping: bool) {
        self.was_jumping = remote_jumping;
        self.hold_until_ms = f64::MIN;
        if now_ms.is_finite() {
            self.suppress_until_ms = self.suppress_until_ms.max(now_ms + POST_VEH_EXIT_JUMP_SUPPRESS_MS);
        }
    }

    pub fn is_holding(&self, now_ms: f64) -> bool {
        now_ms < self.hold_until_ms
    }

    /// Keeps rising-edge state in sync on non-Jump ticks so consecutive jumps
    /// (Jump #1 -> land -> Locomotion -> Jump #2) never stay latched and overlap bits
    /// during Parkour/Ladder/Swim/Ragdoll never fire a delayed jump on mode exit.
    pub fn observe_remote(&mut self, remote_jumping: bool) {
        self.was_jumping = remote_jumping;
    }

    /// Layered non-Jump sync: tracks both Beta.1 `pflag::JUMPING` and Option B active jump state
    /// so transitioning between Option B and Beta.1 mid-air never fires a phantom rising edge.
    pub fn observe_remote_layered(&mut self, remote_jumping: bool, wire_jump_active: bool) {
        self.was_jumping = remote_jumping || wire_jump_active;
    }

    pub fn step(&mut self, remote_jumping: bool, near: bool, gate: TaskGate, now_ms: f64) -> JumpAction {
        self.step_layered(remote_jumping, false, None, false, near, gate, now_ms)
    }

    /// Option B / layered jump controller: when `wire_mode == true`, trusts ONLY deduplicated
    /// `wire_jump_trigger: Some(instance_id)` (never double-triggering if `pflag::JUMPING`
    /// overlaps or flickers on the same jump), while keeping `was_jumping` synchronized for
    /// seamless Beta.1 fallback. When `wire_mode == false`, behaves identically to Beta.1 [`step`].
    #[allow(clippy::too_many_arguments)]
    pub fn step_layered(
        &mut self,
        remote_jumping: bool,
        wire_mode: bool,
        wire_jump_trigger: Option<u16>,
        wire_jump_active: bool,
        near: bool,
        gate: TaskGate,
        now_ms: f64,
    ) -> JumpAction {
        let rose = if wire_mode {
            let fresh = wire_jump_trigger.is_some_and(|id| id != 0 && id != self.last_wire_instance_id);
            self.was_jumping = remote_jumping || wire_jump_active || wire_jump_trigger.is_some();
            fresh
        } else {
            self.last_wire_instance_id = 0;
            let r = remote_jumping && !self.was_jumping;
            self.was_jumping = remote_jumping;
            r
        };

        let mut act = JumpAction::default();
        if rose
            && near
            && gate.allows_jump()
            && now_ms >= self.suppress_until_ms
            && now_ms - self.last_jump_ms >= walk::JUMP_COOLDOWN_MS
        {
            if let Some(id) = wire_jump_trigger
                && id != 0
            {
                self.last_wire_instance_id = id;
            }
            act.trigger = true;
            act.hold_walk = true;
            self.last_jump_ms = now_ms;
            self.hold_until_ms = now_ms + walk::JUMP_HOLD_MS;
            return act;
        }
        if wire_mode
            && let Some(id) = wire_jump_trigger
            && id != 0
            && (now_ms < self.hold_until_ms || gate.jumping)
        {
            self.last_wire_instance_id = id;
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

    #[test]
    fn swim_walker_preserves_steady_order_recovers_interruption_and_clears_on_idle_or_forget() {
        let mut sw = SwimWalker::default();
        let tune = Tune::DEFAULT;
        let order = walk::Walk { to: [0.0, 3.0, 0.0], pace: 2.0, heading: 0.0 };

        // Tick 0: issues initial swim order immediately with continuous blend.
        let s0 = sw.step(Some(order), Some(2.0), false, 1_000.0, &tune);
        assert_eq!(s0.order, Some(order));
        assert_eq!(s0.desired_blend, Some(2.0));
        assert!(sw.is_active());
        assert!(!sw.wants_go_status());

        // Ticks 1..2: preserves cached order, emits continuous blend, arms task-status probe at age >= 2.
        let s1 = sw.step(Some(order), Some(2.0), false, 1_016.0, &tune);
        assert_eq!(s1.order, None);
        assert_eq!(s1.desired_blend, Some(2.0));
        assert!(!sw.wants_go_status());
        let s2 = sw.step(Some(order), Some(2.0), false, 1_033.0, &tune);
        assert_eq!(s2.order, None);
        assert!(sw.wants_go_status(), "probe armed after 2 ticks");

        // Single-tick status glitch does not reissue; 2 consecutive ticks recover immediately even inside GO_RENEW_MIN_MS.
        let s3 = sw.step(Some(order), Some(2.0), true, 1_050.0, &tune);
        assert_eq!(s3.order, None, "waits for 2nd confirmation tick");
        let s4 = sw.step(Some(order), Some(2.0), false, 1_066.0, &tune);
        assert_eq!(s4.order, None, "glitch resets streak");
        let s5 = sw.step(Some(order), Some(2.0), true, 1_083.0, &tune);
        assert_eq!(s5.order, None);
        let s6 = sw.step(Some(order), Some(2.0), true, 1_090.0, &tune);
        assert_eq!(s6.order, Some(order), "confirmed interruption reissues immediately");

        // Target drift past GO_RENEW_MIN_MS renews cleanly.
        let moved = walk::Walk { to: [0.0, 4.0, 0.0], pace: 2.0, heading: 0.0 };
        let s7 = sw.step(Some(moved), Some(2.0), false, 1_250.0, &tune);
        assert_eq!(s7.order, Some(moved));

        // Idle treading clears cached order so resuming to the exact same destination reissues immediately.
        let idle = sw.step(None, None, false, 1_270.0, &tune);
        assert_eq!(idle, SwimStep::default());
        assert!(!sw.is_active());
        let resumed = sw.step(Some(moved), Some(2.0), false, 1_285.0, &tune);
        assert_eq!(resumed.order, Some(moved));

        // Explicit forget() (teleport / handoff / exit) invalidates cached order and allows immediate reissue.
        sw.forget();
        assert!(!sw.is_active());
        let after_tp = sw.step(Some(moved), Some(2.0), false, 1_300.0, &tune);
        assert_eq!(after_tp.order, Some(moved));
    }

    #[test]
    fn foot_walker_ends_motion_cleanly_after_coast_zeroes_velocity_even_with_sprint_flag() {
        let mut w = FootWalker::default();
        let tune = Tune::DEFAULT;

        // Remote sprints North -> FootWalker enters Moving with sprint move-rate boost.
        let sprint = w.step(
            &FootObs {
                here: [0.0, 0.0, 1.0],
                facing: 0.0,
                target_pos: [0.0, 2.5, 1.0],
                target_vel: [0.0, 7.0, 0.0],
                target_heading: 0.0,
                target_move_speed: 7.0,
                sprinting: true,
                now_ms: 1_000.0,
                ..FootObs::default()
            },
            &tune,
        );
        assert!(matches!(sprint.order, FootOrder::GoStraight(_)));
        assert!(sprint.move_rate.is_some_and(|r| r > 1.0));

        // Packet stall hits COAST_MS (250 ms): interp clears vel & move_speed to 0 while keeping pflag::SPRINT intact.
        let frozen_pos = [0.0, 4.25, 1.0];
        let coast_end = w.step(
            &FootObs {
                here: [0.0, 3.35, 1.0],
                facing: 0.0,
                target_pos: frozen_pos,
                target_vel: [0.0, 0.0, 0.0],
                target_heading: 0.0,
                target_move_speed: 0.0,
                sprinting: true,
                now_ms: 1_250.0,
                ..FootObs::default()
            },
            &tune,
        );
        assert_eq!(coast_end.move_rate, Some(1.0), "sprint boost must reset immediately when coast ends");
        match coast_end.order {
            FootOrder::GoStraight(go) => {
                assert_eq!(go.to, frozen_pos, "must settle to exact frozen point, not project a 4.5 m phantom sprint horizon");
                assert_eq!(go.heading, 0.0);
                assert!(go.pace <= 1.25, "close settle pace must be calm, got {}", go.pace);
            }
            other => panic!("expected Settling GoStraight to frozen spot, got {other:?}"),
        }

        // Once the stand-in reaches the frozen spot, it stops once and emits zero further tasks over 1 s at 60 Hz.
        let arrived = w.step(
            &FootObs {
                here: [0.0, 4.10, 1.0],
                facing: 0.0,
                target_pos: frozen_pos,
                target_vel: [0.0, 0.0, 0.0],
                target_heading: 0.0,
                target_move_speed: 0.0,
                sprinting: true,
                now_ms: 1_500.0,
                ..FootObs::default()
            },
            &tune,
        );
        assert_eq!(arrived.order, FootOrder::StandStill);
        assert!(w.is_standing());
        for i in 1..=60 {
            let t = 1_500.0 + f64::from(i) * (1_000.0 / 60.0);
            let idle = w.step(
                &FootObs {
                    here: [0.0, 4.10, 1.0],
                    facing: 0.0,
                    target_pos: frozen_pos,
                    target_vel: [0.0, 0.0, 0.0],
                    target_heading: 0.0,
                    target_move_speed: 0.0,
                    sprinting: true,
                    now_ms: t,
                    ..FootObs::default()
                },
                &tune,
            );
            assert_eq!(idle.order, FootOrder::None, "must stay settled after coast expiry at t={t}");
        }
    }

    #[test]
    fn put_keep_tasks_forget_reconciles_walker_and_respects_relocate_cooldown() {
        let mut walker = FootWalker::default();
        let mut stuck = walk::StuckWatch::default();
        let tune = Tune::DEFAULT;
        let target = [0.0, 0.90, 1.0];
        let mut here = [0.0, 0.0, 1.0];
        let dt = 1_000.0 / 60.0;

        // Blocked behind a railing at 0.90 m (inside 0.45..1.49 m close band) until StuckWatch triggers.
        let mut relocated_at = None;
        for i in 0..200 {
            let now = 1_000.0 + f64::from(i) * dt;
            if stuck.step(here, target, walker.is_walking(), now) {
                // Mirrors win/game.rs: put_keep_tasks(id, slot.pos) + self.forget_orders().
                here = target;
                walker.forget();
                relocated_at = Some(now);
                break;
            }
            let _ = walker.step(
                &FootObs { here, facing: 0.0, target_pos: target, target_heading: 0.0, now_ms: now, ..FootObs::default() },
                &tune,
            );
        }
        let t_reloc = relocated_at.expect("close-band stuck recovery must fire");
        assert!((walk::STUCK_CLOSE_MS..=(walk::STUCK_CLOSE_MS + 2.0 * dt)).contains(&(t_reloc - 1_000.0)));
        assert!(!walker.is_walking(), "forget() clears cached Settling order after put_keep_tasks");

        // Next tick at relocated spot immediately reconciles to StandStill (replacing task preserved by put_keep_tasks).
        let after = walker.step(
            &FootObs { here, facing: 0.0, target_pos: target, target_heading: 0.0, now_ms: t_reloc + dt, ..FootObs::default() },
            &tune,
        );
        assert_eq!(after.order, FootOrder::StandStill);
        assert!(walker.is_standing());

        // Even if the ped immediately falls 3 m behind again, relocate cooldown blocks back-to-back warps.
        assert!(!stuck.step([0.0, -3.0, 1.0], target, true, t_reloc + walk::STUCK_RELOCATE_COOLDOWN_MS - 1.0));
    }

    #[test]
    fn crouch_fast_tap_toggle_and_retry_match_wants_exclusive_without_idle_waste() {
        let mut cc = CrouchController::default();

        // Crouch ON at t=1000, confirmed at t=1033.
        assert!(cc.wants_exclusive(true, Some(0), true, 1_000.0));
        assert_eq!(cc.step(true, Some(0), true, 1_000.0), CrouchStep::Apply { stance: 1 });
        assert!(!cc.wants_exclusive(true, Some(1), true, 1_033.0));

        // Fast crouch-tap release at t=1150 (150 ms < CROUCH_RETRY_MS=280 ms):
        // wants_exclusive and step must agree and immediately emit Apply(0), never Idle.
        assert!(cc.wants_exclusive(false, Some(1), true, 1_150.0));
        assert_eq!(
            cc.step(false, Some(1), true, 1_150.0),
            CrouchStep::Apply { stance: 0 },
            "fast crouch release must not be blocked by CROUCH_RETRY_MS"
        );
        assert!(!cc.wants_exclusive(false, Some(0), true, 1_183.0));

        // Retry path when caller only invokes step() while wants_exclusive() is true:
        // after hold budget expires, retry at t=2280 must emit Apply(1) immediately on first tick.
        let mut cc_retry = CrouchController::default();
        assert!(cc_retry.wants_exclusive(true, Some(0), true, 2_000.0));
        assert_eq!(cc_retry.step(true, Some(0), true, 2_000.0), CrouchStep::Apply { stance: 1 });
        assert!(cc_retry.wants_exclusive(true, Some(0), true, 2_016.0));
        assert_eq!(cc_retry.step(true, Some(0), true, 2_016.0), CrouchStep::Hold);
        assert!(cc_retry.wants_exclusive(true, Some(0), true, 2_032.0));
        assert_eq!(cc_retry.step(true, Some(0), true, 2_032.0), CrouchStep::Hold);
        assert!(!cc_retry.wants_exclusive(true, Some(0), true, 2_048.0), "yields to locomotion after 2 hold ticks");
        assert!(cc_retry.wants_exclusive(true, Some(0), true, 2_280.0), "retry due at 280 ms");
        assert_eq!(
            cc_retry.step(true, Some(0), true, 2_280.0),
            CrouchStep::Apply { stance: 1 },
            "retry fires on the exact tick wants_exclusive re-entered CrouchTransition"
        );

        // When live_stance is None (no CPedLoco probe), never re-enter CrouchTransition 280 ms later.
        let mut cc_noprobe = CrouchController::default();
        assert_eq!(cc_noprobe.step(true, None, true, 3_000.0), CrouchStep::Apply { stance: 1 });
        assert_eq!(cc_noprobe.step(true, None, true, 3_016.0), CrouchStep::Hold);
        assert_eq!(cc_noprobe.step(true, None, true, 3_032.0), CrouchStep::Hold);
        assert!(!cc_noprobe.wants_exclusive(true, None, true, 3_048.0));
        assert!(!cc_noprobe.wants_exclusive(true, None, true, 3_400.0), "must not re-flip mode without live probe");
    }

    #[test]
    fn jump_observe_remote_ignores_overlap_bit_and_sharp_turns_renew_cleanly() {
        let mut jc = JumpController::default();
        let g = settled_gate();

        // Overlapping pflag::JUMPING during a long climb/swim (> POST_CLIMB_JUMP_SUPPRESS_MS)
        // must NOT fire a phantom delayed jump when the climb/swim mode exits.
        jc.note_climb_activity(1_000.0);
        jc.observe_remote(true);
        let delayed = jc.step(true, true, g, 1_600.0);
        assert!(!delayed.trigger, "trailing overlap jump bit must not trigger delayed TASK_JUMP");

        // Once pflag::JUMPING drops and rises again genuinely, the new jump fires cleanly.
        jc.observe_remote(false);
        let real_jump = jc.step(true, true, g, 1_800.0);
        assert!(real_jump.trigger && real_jump.hold_walk);

        // Sharp 180-degree running reversal renews once GO_RENEW_MIN_MS elapses and reverses horizon cleanly.
        let mut w = FootWalker::default();
        let tune = Tune::DEFAULT;
        let north = w.step(
            &FootObs {
                here: [0.0, 0.0, 1.0],
                target_pos: [0.0, 1.0, 1.0],
                target_vel: [0.0, 4.5, 0.0],
                target_move_speed: 4.5,
                now_ms: 1_000.0,
                ..FootObs::default()
            },
            &tune,
        );
        match north.order {
            FootOrder::GoStraight(g) => assert!(g.to[1] > 5.0),
            other => panic!("expected North GoStraight, got {other:?}"),
        }
        // Inside GO_RENEW_MIN_MS (50 ms): throttled against single-frame jitter.
        let early_rev = w.step(
            &FootObs {
                here: [0.0, 0.5, 1.0],
                target_pos: [0.0, 1.0, 1.0],
                target_vel: [0.0, -4.5, 0.0],
                target_move_speed: 4.5,
                target_heading: std::f32::consts::PI,
                now_ms: 1_050.0,
                ..FootObs::default()
            },
            &tune,
        );
        assert_eq!(early_rev.order, FootOrder::None);
        // At GO_RENEW_MIN_MS (110 ms): immediately flips horizon South.
        let rev = w.step(
            &FootObs {
                here: [0.0, 0.8, 1.0],
                target_pos: [0.0, 0.6, 1.0],
                target_vel: [0.0, -4.5, 0.0],
                target_move_speed: 4.5,
                target_heading: std::f32::consts::PI,
                now_ms: 1_110.0,
                ..FootObs::default()
            },
            &tune,
        );
        match rev.order {
            FootOrder::GoStraight(g) => assert!(g.to[1] < -3.0, "180 deg turn projects South: {:?}", g.to),
            other => panic!("expected South GoStraight on 180 deg turn, got {other:?}"),
        }

        // Standing heading wrap across 0 / 2*PI does NOT falsely trigger TASK_ACHIEVE_HEADING.
        let mut w_wrap = FootWalker::default();
        let wrap = w_wrap.step(
            &FootObs {
                here: [0.0, 0.0, 1.0],
                facing: 0.05,
                target_pos: [0.0, 0.0, 1.0],
                target_heading: std::f32::consts::TAU - 0.05,
                now_ms: 2_000.0,
                ..FootObs::default()
            },
            &tune,
        );
        assert_eq!(wrap.order, FootOrder::StandStill, "0.10 rad wraparound delta must stand still, not spin");
    }

    #[test]
    fn jump_controller_suppresses_spurious_jump_on_vehicle_exit_and_same_tick_put_reconcile() {
        // Finding #4: JumpController::note_vehicle_exit suppresses pflag::JUMPING on the exact exit tick
        // AND for POST_VEH_EXIT_JUMP_SUPPRESS_MS (600 ms), then fires cleanly on a genuine later jump.
        let mut jc = JumpController::default();
        let g = settled_gate();
        jc.note_vehicle_exit(1_000.0, true);
        // Exact exit tick with pflag::JUMPING high -> must NOT trigger.
        let on_exit = jc.step(true, true, g, 1_000.0);
        assert!(!on_exit.trigger && !on_exit.hold_walk, "exit tick jump bit must be suppressed");
        // Even a fresh rising edge inside POST_VEH_EXIT_JUMP_SUPPRESS_MS (e.g. bailout tumble) -> suppressed.
        jc.observe_remote(false);
        let mid_grace = jc.step(true, true, g, 1_000.0 + POST_VEH_EXIT_JUMP_SUPPRESS_MS - 50.0);
        assert!(!mid_grace.trigger && !mid_grace.hold_walk, "jump inside 600 ms post-exit window must be suppressed");
        // Still high after suppression window -> no delayed phantom jump because was_jumping stayed synced.
        let trailing = jc.step(true, true, g, 1_000.0 + POST_VEH_EXIT_JUMP_SUPPRESS_MS + 50.0);
        assert!(!trailing.trigger, "trailing jump bit after exit suppression must not fire delayed jump");
        // Drops and rises genuinely after suppression -> fires cleanly!
        jc.observe_remote(false);
        let genuine = jc.step(true, true, g, 1_000.0 + POST_VEH_EXIT_JUMP_SUPPRESS_MS + 100.0);
        assert!(genuine.trigger && genuine.hold_walk, "genuine post-exit jump must fire cleanly");

        // Finding #8: close-band put_keep_tasks reconcile updates FootWalker on the SAME tick (no 1-tick pop)
        // and turns smoothly via AchieveHeading when heading differs instead of hard snapping.
        let mut w = FootWalker::default();
        let mut sw = walk::StuckWatch::default();
        let tune = Tune::DEFAULT;
        let blocked = [0.0, 0.0, 1.0];
        let target = [0.0, 0.85, 1.0];
        // Arm walker with a GoStraight toward target, then stay blocked until close-band stuck recovery triggers.
        let init = w.step(
            &FootObs { here: blocked, facing: 0.0, target_pos: target, target_heading: 0.0, now_ms: 1_000.0, ..FootObs::default() },
            &tune,
        );
        assert!(matches!(init.order, FootOrder::GoStraight(_)));
        assert!(!sw.step(blocked, target, w.is_walking(), 1_000.0));
        let relocate_t = 1_000.0 + walk::STUCK_CLOSE_MS;
        assert!(sw.step(blocked, target, w.is_walking(), relocate_t));
        // Same-tick reconcile after put_keep_tasks(target): forget() + step(here = target) -> immediate StandStill.
        w.forget();
        let reconciled = w.step(
            &FootObs { here: target, facing: 0.0, target_pos: target, target_heading: 0.0, now_ms: relocate_t, ..FootObs::default() },
            &tune,
        );
        assert_eq!(reconciled.order, FootOrder::StandStill, "same-tick reconcile must replace stale GoStraight immediately");

        // If facing differs by > 0.48 rad after close-band put_keep_tasks (no hard heading snap), same-tick
        // reconcile emits native AchieveHeading instead of teleport-snapping orientation.
        w.forget();
        let turn_reconcile = w.step(
            &FootObs { here: target, facing: 0.0, target_pos: target, target_heading: 1.5, now_ms: relocate_t + 16.0, ..FootObs::default() },
            &tune,
        );
        assert!(
            matches!(turn_reconcile.order, FootOrder::AchieveHeading { heading, timeout_ms } if (heading - 1.5).abs() < 1e-4 && timeout_ms > 0),
            "expected AchieveHeading(1.5), got {:?}",
            turn_reconcile.order
        );
    }

    #[test]
    fn jump_controller_layered_prevents_double_trigger_on_flag_overlap_and_recovers_after_reconnect() {
        let mut jc = JumpController::default();
        let g = settled_gate();

        // 1. Wire jump #1 arrives simultaneously with pflag::JUMPING -> triggers strictly once.
        let t0 = jc.step_layered(true, true, Some(5), true, true, g, 1_000.0);
        assert!(t0.trigger && t0.hold_walk, "fresh wire jump instance must trigger once");

        // 2. Duplicate wire instance_id or flickering pflag::JUMPING (1 -> 0 -> 1) past cooldown -> NEVER double-triggers.
        let dup = jc.step_layered(true, true, Some(5), true, true, g, 1_500.0);
        assert!(!dup.trigger, "duplicate wire instance_id must not double-trigger");
        jc.observe_remote_layered(false, false);
        let flicker = jc.step_layered(true, true, None, false, true, g, 1_900.0);
        assert!(!flicker.trigger, "flickering pflag::JUMPING in wire mode must not double-trigger");

        // 3. Mid-air fallback from wire mode to Beta.1 while pflag::JUMPING stays high -> no phantom rising edge.
        jc.observe_remote_layered(true, true);
        let fallback_midair = jc.step_layered(true, false, None, false, true, g, 2_400.0);
        assert!(!fallback_midair.trigger, "wire->Beta.1 fallback while airborne must not double-trigger");

        // 4. Genuine Beta.1 fallback jump after landing works identically to Beta.1.
        jc.observe_remote(false);
        let beta1_jump = jc.step_layered(true, false, None, false, true, g, 2_900.0);
        assert!(beta1_jump.trigger, "Beta.1 fallback rising edge must still fire cleanly");

        // 5. Reconnect on same slot: clear_wire_dedup lets fresh wire instance_id 5 trigger again.
        let _ = jc.step_layered(true, true, Some(5), true, true, g, 3_600.0);
        jc.clear_wire_dedup();
        let after_reconnect = jc.step_layered(true, true, Some(5), true, true, g, 4_300.0);
        assert!(after_reconnect.trigger, "reconnected peer reusing instance_id must trigger after dedup clear");
    }
}
