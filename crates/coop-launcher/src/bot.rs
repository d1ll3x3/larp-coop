//! Built-in interactive Test Bot for solo single-window testing against `coop-server`.
//!
//! Connects as a real `coop-proto` v2.1 client over BLAKE3-sealed UDP so one
//! developer with a single running `larp.exe` window can test walking, jumping,
//! shared vehicles & atomic ownership transfer, real combat impacts, revive,
//! wanted levels, pause persistence, and record/replay routes.
//!
//! Input modes (can be combined freely):
//! - **Exclusive 1-Gamepad Isolation** (`/dev/input/js0` on Linux): toggle
//!   `Player` ↔ `Bot` from the UI button or directly on the gamepad (`Back/Select + RB`
//!   or `Back/Select + LB`, 500 ms debounce). When targeting `Bot`, `larp_coop.dll`
//!   mutes local player controls via `PAD::DISABLE_ALL_CONTROL_ACTIONS(0)` with a
//!   1 s dead-man auto-restore; when targeting `Player`, the bot ignores all gamepad
//!   movement/action inputs.
//! - **Keyboard & On-Screen D-Pad** (captured in the `Test Bot` tab).
//! - **1-Click Presets, Auto-Demo & Record/Replay** (`Drive to Me`, `Cruise Straight`,
//!   `Drive Circle` with speed slider, `Auto-Demo`, `Follow Me`, and route replay).

use std::collections::{BTreeMap, VecDeque};
use std::fs;
#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::io::Read;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use coop_ipc::Ipc;
use coop_proto::anim::{
    ActionKind, ActionPhase, ActionRecord, AnimLayer, AnimWireSnapshot, EDGE_REDUNDANCY_MS, LAYER_COUNT,
    LocalAnimObservation, MAX_ACTION_ELAPSED_MS, MAX_ANIM_WIRE_BYTES, MAX_RECENT_EDGES, SenderAnimTracker, anim_flag,
    snap_flag,
};
use coop_proto::{
    DECK_SEAT, DRIVER_SEAT, Impact, ImpactKind, Key, Packet, PlayerState, PopPedKind, PopPedState, PopVehKind, PopVehState,
    Protagonist, ReliableChannel, ReliableMsg, ReplayGuard, ReviveKind, UnreliableMsg, VERSION, VehicleKind, VehicleState,
    activity, encode_reliable_payload, new_run, open_packet, pflag, pop_ped_batches, pop_pflag, pop_veh_batches, seal_reliable,
    seal_unreliable, vflag,
};

/// Verified wheeled vehicle model for `1.0.2.1` used when no real player vehicle has been seen yet.
pub const DEFAULT_BOT_VEHICLE_MODEL: u64 = 0x3d45_e1e6_9ec0_9232;
/// Default secondary protagonist model key.
const SECONDARY_MODEL_KEY: u64 = 0x6b13_b6b4_3f95_9856;
/// Default primary protagonist model key.
const PRIMARY_MODEL_KEY: u64 = 0xfbf1_dae4_1545_b75d;
/// Verified build `1.0.2.1` non-protagonist civilian human NPC model used if TestBot is assigned `Any`.
const EXTRA_NPC_MODEL_KEY: u64 = 0x8a7a_70e9_6c6f_56a8;
/// Pistol weapon hash for visual gunfire testing.
/// Verified live build `1.0.2.1` pistol hash (`0x362c_337e`).
const WEAPON_PISTOL: u32 = 0x362c_337e;
/// Verified lower-case Joaat hash for `"world_human_smoking"` (`0xe6b7_7638`).
pub const SCENARIO_SMOKING_HASH: u32 = 0xe6b7_7638;
/// Initial stationary `pflag::CLIMBING` lead-in so the stand-in receives `TASK_CLIMB` right at the fence (ms).
pub const CLIMB_LEAD_IN_MS: u64 = 250;
/// Total duration `pflag::CLIMBING` is held while vaulting/climbing real walls and fences (ms).
pub const CLIMB_TOTAL_MS: u64 = 1_850;
/// Forward speed while advancing across a fence/wall after the lead-in (`~1.92 m` over `1.6 s`, m/s).
pub const CLIMB_ADVANCE_SPEED_MS: f32 = 1.2;

/// Legacy recordings (movement and vehicle model/rotation only); still read.
const RECORDING_MAGIC_V1: &[u8; 8] = b"LCRBOT01";
/// Full-fidelity recordings (every player and vehicle state field).
const RECORDING_MAGIC_V2: &[u8; 8] = b"LCRBOT02";
/// Universal skeletal pose recordings (`LCRBOT02` + per-frame `RecordedPose`).
const RECORDING_MAGIC_V3: &[u8; 8] = b"LCRBOT03";
/// Retired per-frame animation clip recordings (`LCRBOT02` + 12 trailing bytes); still read,
/// the trailing bytes are skipped. Never written.
const RECORDING_MAGIC_V4_RETIRED: &[u8; 8] = b"LCRBOT04";
/// Task-signature recordings (`LCRBOT03` frame + per-frame native task signature).
const RECORDING_MAGIC_V5: &[u8; 8] = b"LCRBOT05";
/// Layered Option B animation recordings (`LCRBOT05` frame + `[anim_len: u8][encoded AnimWireSnapshot]`).
const RECORDING_MAGIC_V6: &[u8; 8] = b"LCRBOT06";
/// Hard upper bound on frames accepted or saved in a single recording (~55 min at 30 Hz).
pub const MAX_RECORDING_FRAMES: usize = 100_000;
/// Maximum allowed clock skew between `PlayerState::time_ms` and IPC `LocalAnimSlot::time_ms` when
/// pairing a direct IPC snapshot during recording (matches `coop-client`'s 2 s window).
const IPC_ANIM_MAX_SKEW_MS: u32 = 2_000;
/// Explicit `ActionPhase::Cancelled` tail sent after `StopReplay` on Option B recordings (~130 ms at 30 Hz).
const STOP_REPLAY_CANCEL_TICKS: u8 = 4;
/// Verified live unarmed melee action hash (build `1.0.2.1`): sent while the Bot
/// swings without a recorded one, so stand-ins play a real punch at props or air.
pub const DEFAULT_MELEE_ACTION_HASH: u32 = 0x1368_4847;
const TICK_MS: u64 = 33;
const HELLO_EVERY_MS: u64 = 500;
const PING_EVERY_MS: u64 = 1000;
const WALK_SPEED_MS: f32 = 3.2;
const SPRINT_SPEED_MS: f32 = 7.4;
const FOOT_ACCEL_MS2: f32 = 12.0;
const FOOT_DECEL_MS2: f32 = 16.0;
const CAR_CRUISE_DEFAULT_MS: f32 = 12.0;
const CAR_BOOST_SPEED_MS: f32 = 26.0;
pub const CAR_ACCEL_MS2: f32 = 8.0;
const CAR_BOOST_ACCEL_MS2: f32 = 13.0;
pub const CAR_BRAKE_MS2: f32 = 14.0;
pub const CAR_DRAG_MS2: f32 = 4.5;
const CAR_REVERSE_MAX_MS: f32 = 6.5;
const CAR_STEER_SMOOTH_RATE: f32 = 7.0;
const TURN_RATE_RAD_S: f32 = 2.4;
const CAR_STEER_RATE_RAD_S: f32 = 1.65;
const CIRCLE_RADIUS_M: f32 = 18.0;
const Z_TRACK_MAX_DIST_M: f32 = 120.0;
pub const GAMEPAD_TOGGLE_DEBOUNCE_MS: f64 = 500.0;
/// Realistic aft-deck standing offset `[right, forward, up]` in vehicle-local metres.
pub const DEFAULT_DECK_OFFSET: [f32; 3] = [0.0, -2.2, 1.15];
pub const DECK_RIGHT_LIMIT_M: f32 = 1.5;
pub const DECK_FWD_MIN_M: f32 = -4.5;
pub const DECK_FWD_MAX_M: f32 = 2.5;
const DECK_WALK_SPEED_MS: f32 = 1.6;
pub const DECK_SEARCH_RADIUS_M: f32 = 120.0;
pub const NO_DECK_VEHICLE_HINT: &str = "No shared boat/vehicle nearby — board a boat or vehicle first";
/// Dynamic vehicle slip-angle & spring-damper suspension limits.
pub const MAX_SLIP_ANGLE_RAD: f32 = 28.0 * std::f32::consts::PI / 180.0;
pub const DRIFT_SLIP_THRESHOLD_RAD: f32 = 10.0 * std::f32::consts::PI / 180.0;
pub const MAX_BODY_PITCH_RAD: f32 = 0.06;
pub const MAX_BODY_ROLL_RAD: f32 = 0.09;
const SUSP_OMEGA_N: f32 = 11.5;
const SUSP_ZETA: f32 = 0.85;
const LAT_GRIP_STRAIGHT: f32 = 18.0;
const LAT_GRIP_DRIFT: f32 = 2.65;
const LAT_GRIP_HANDBRAKE: f32 = 2.15;

/// Which entity currently receives live physical gamepad input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GamepadTarget {
    #[default]
    Player,
    Bot,
}

impl GamepadTarget {
    pub fn flipped(self) -> GamepadTarget {
        match self {
            GamepadTarget::Player => GamepadTarget::Bot,
            GamepadTarget::Bot => GamepadTarget::Player,
        }
    }
}

/// Active automated vehicle preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DriveMode {
    #[default]
    Manual,
    Circle,
    CruiseStraight,
    DriveToMe,
}

/// Smooth physics state for vehicle acceleration, braking, coasting, dynamic tire slip angle
/// (powerslides), front-wheel steer / counter-steer, and spring-damped suspension pitch & roll.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VehicleKinematics {
    pub speed: f32,
    pub throttle: f32,
    pub steer: f32,
    pub vel_xy: [f32; 2],
    pub vel_seeded: bool,
    pub yaw_rate: f32,
    pub slip_angle: f32,
    pub wheel_steer_bias: f32,
    pub pitch: f32,
    pub pitch_vel: f32,
    pub roll: f32,
    pub roll_vel: f32,
    pub braking: bool,
    pub drifting: bool,
}

impl VehicleKinematics {
    /// Builds an authoritative 30 Hz [`VehicleState`] snapshot with spring-damped `[pitch, roll, heading]`,
    /// smoothed wheel/counter-steer `steer_i8`, `yaw_rate_mrad`, throttle/reverse bits, brake lights, and handbrake/drift flags.
    #[allow(clippy::too_many_arguments)]
    pub fn to_vehicle_state(
        self,
        net_id: u32,
        owner_id: u8,
        seq: u32,
        time_ms: u32,
        pos: [f32; 3],
        vel: [f32; 3],
        heading: f32,
    ) -> VehicleState {
        let horiz_speed = vel[0].hypot(vel[1]);
        let mut flags = vflag::ENGINE_ON | vflag::ON_WHEELS;
        if horiz_speed < 0.25 || self.drifting {
            flags |= vflag::HANDBRAKE;
        }
        if self.braking {
            flags |= vflag::BRAKE_LIGHTS;
        } else if horiz_speed >= 0.25 || self.throttle.abs() >= 0.08 {
            flags |= vflag::pack_throttle(self.throttle);
        }
        VehicleState {
            net_id,
            owner_id,
            seq,
            time_ms,
            pos,
            vel,
            rot: [self.pitch, self.roll, heading],
            flags,
            steer_i8: (self.wheel_steer_bias.clamp(-1.0, 1.0) * 127.0).round() as i8,
            yaw_rate_mrad: (self.yaw_rate * 1000.0).round().clamp(-32_000.0, 32_000.0) as i16,
        }
    }
}

/// Live keyboard / on-screen D-pad input sampled from `egui` while the `Test Bot` tab is open.
#[derive(Debug, Clone, Copy, Default)]
pub struct BotKeyboardInput {
    /// `-1.0..=1.0` (`W` = +1, `S` = -1).
    pub forward: f32,
    /// `-1.0..=1.0` (`D` = +1, `A` = -1).
    pub strafe: f32,
    /// `-1.0..=1.0` (`Q` = +1 counter-clockwise, `E` = -1 clockwise).
    pub turn: f32,
    pub sprint: bool,
    pub handbrake: bool,
    /// `K` held: aim the equipped pistol (lock onto you when in front).
    pub aim: bool,
}

/// Physical gamepad live state (Linux `/dev/input/jsN`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GamepadState {
    pub move_x: f32,
    pub move_y: f32,
    pub look_x: f32,
    /// Right stick vertical (`+1.0` = up): camera pitch.
    pub look_y: f32,
    /// D-pad horizontal (`-1.0` left, `+1.0` right).
    pub dpad_x: f32,
    /// `Y` / `Triangle` held (short press: smart enter/exit; long hold: boat deck).
    pub y_held: bool,
    /// Right trigger (`0.0..=1.0`, throttle).
    pub rt: f32,
    /// Left trigger (`0.0..=1.0`, brake/reverse).
    pub lt: f32,
    pub sprint: bool,
    pub lb_held: bool,
    pub rb_held: bool,
    pub select_held: bool,
    pub crouch_edge: bool,
    pub jump_edge: bool,
    pub attack_edge: bool,
    pub vehicle_edge: bool,
}

/// Exclusive 1-gamepad router (`Player` ↔ `Bot`) with `Select + RB` / `Select + LB`
/// toggle combo and 500 ms debounce.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GamepadRouter {
    target: GamepadTarget,
    combo_held: bool,
    last_toggle_ms: f64,
}

impl Default for GamepadRouter {
    fn default() -> GamepadRouter {
        GamepadRouter { target: GamepadTarget::Player, combo_held: false, last_toggle_ms: f64::MIN }
    }
}

impl GamepadRouter {
    pub fn target(&self) -> GamepadTarget {
        self.target
    }

    pub fn set_target(&mut self, target: GamepadTarget) {
        self.target = target;
    }

    /// Processes a raw gamepad snapshot, handling the `Select + RB` / `Select + LB`
    /// toggle combo, and returns `(toggled, input_for_bot)`.
    ///
    /// When `target == GamepadTarget::Player`, `input_for_bot` is always all-zero
    /// so the bot never reacts to gameplay inputs meant for `larp.exe`.
    pub fn route(&mut self, raw: GamepadState, now_ms: f64) -> (bool, GamepadState) {
        let combo_now = raw.select_held && (raw.rb_held || raw.lb_held);
        let mut toggled = false;
        if combo_now && !self.combo_held && now_ms - self.last_toggle_ms >= GAMEPAD_TOGGLE_DEBOUNCE_MS {
            self.target = self.target.flipped();
            self.last_toggle_ms = now_ms;
            toggled = true;
        }
        self.combo_held = combo_now;

        if self.target == GamepadTarget::Player || toggled {
            return (toggled, GamepadState::default());
        }
        let mut out = raw;
        out.sprint = raw.lb_held && !raw.select_held;
        if raw.select_held {
            out.jump_edge = false;
            out.crouch_edge = false;
            out.attack_edge = false;
            out.vehicle_edge = false;
            out.y_held = false;
        }
        (false, out)
    }
}

/// Discrete commands triggered from the UI or gamepad buttons.
#[derive(Debug, Clone)]
pub enum BotAction {
    TeleportBeside,
    /// Places the Bot 1.5 m beside the player facing the exact same direction (ideal for testing Climb Fence on a real wall).
    PlaceBesideCopyFacing,
    SetFollow(bool),
    ToggleCrouch,
    TriggerJump,
    /// `V` / `Climb Fence`: pulse `pflag::CLIMBING` and advance smoothly over a fence/wall/curb in front.
    TriggerClimb,
    /// `B` / `Smoke (Scenario)`: toggle `pflag::SCENARIO` (`world_human_smoking`, `0xe6b7_7638`) in place.
    ToggleScenario,
    TogglePause,
    SpawnVehicle,
    SetDriveCircle(bool),
    SetCruiseStraight(bool),
    DriveToMe,
    SetCruiseSpeed(f32),
    SetAutoDemo(bool),
    RideWithMe,
    StandOnBoatDeck,
    StepOffDeck,
    ExitVehicle,
    DespawnVehicle,
    PunchPlayer,
    /// `U` / `Punch Prop / Air`: throw an untargeted forward melee swing at a world prop (e.g. punching bag), NPC, or air without hitting you.
    PunchForward,
    ShootPlayer,
    ExplosionNear,
    SetDowned(bool),
    SetWanted(u8),
    PlaceWaypoint,
    SetSimLatencyMs(u16),
    StartRecording,
    StopRecording,
    StartReplay,
    StopReplay,
    SetGamepadTarget(GamepadTarget),
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    SelectGamepad(Option<u8>),
    /// Phase 4: claim zone ownership and stream a simulated open-world bubble around the real player.
    SetSimulateOpenWorld(bool),
    /// Phase 4: send a co-op activity control command (`start` / `stop`).
    ActivityCmd { action: u8, kind: u8, param: u16 },
    /// `Y` / `F` / `Enter` short press: exit, step off the deck, or enter the
    /// nearest shared vehicle (driver if free, passenger if you drive it) or spawn one.
    SmartVehicle,
    /// `Y` held / `G`: stand on (or step off) the nearest boat/vehicle deck.
    ToggleDeck,
    /// `1` / `2`: equip fists or the pistol.
    SetWeapon(BotWeapon),
    /// `D-pad` left/right or `RB` on foot: cycle fists <-> pistol.
    CycleWeapon,
    /// `RT` / `X` / `J`: punch (fists) or fire one shot (pistol).
    Attack,
    /// Override the Bot's 64-bit character model key (`0` = automatic role model).
    SetModel(u64),
}

/// What the Test Bot holds in its hands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BotWeapon {
    #[default]
    Unarmed,
    Pistol,
}

impl BotWeapon {
    pub fn name(self) -> &'static str {
        match self {
            BotWeapon::Unarmed => "Fists",
            BotWeapon::Pistol => "Pistol",
        }
    }

    pub fn flipped(self) -> BotWeapon {
        match self {
            BotWeapon::Unarmed => BotWeapon::Pistol,
            BotWeapon::Pistol => BotWeapon::Unarmed,
        }
    }
}

/// `Punch Me`: run up to this far from you (m) and stop...
pub const PUNCH_STOP_M: f32 = 1.25;
/// ...and swing once within this range (m)...
pub const PUNCH_SWING_RANGE_M: f32 = 1.55;
/// ...or give up approaching after this long (ms).
pub const PUNCH_APPROACH_TIMEOUT_MS: u64 = 2_500;
/// A free punch (`RT`/`X`/`J`) lands on you within this range (m).
pub const FREE_PUNCH_RANGE_M: f32 = 2.0;
/// `pflag::MELEE` is held this long for one swing (ms)...
pub const PUNCH_MELEE_HOLD_MS: u64 = 550;
/// ...and the hit lands this long after it rises (ms): the visible fist impact.
pub const PUNCH_IMPACT_DELAY_MS: u64 = 280;
/// The Bot steps this far forward with the punch (m).
pub const PUNCH_LUNGE_M: f32 = 0.25;
/// Approach run speed (m/s).
pub const PUNCH_RUN_SPEED_MS: f32 = 4.6;
/// `Shoot Me`: the pistol is drawn and raised this long before the first shot (ms)...
pub const SHOOT_PRE_AIM_MS: u64 = 420;
/// ...shots are spaced this far apart (ms)...
pub const SHOOT_GAP_MS: u64 = 220;
/// ...this many of them...
pub const SHOOT_BURST: u8 = 3;
/// ...and the aim is held this long after the last one (ms).
pub const SHOOT_FOLLOW_MS: u64 = 650;
/// A free shot (not locked on) hits you when you are within this cone of the Bot's facing (radians)...
pub const SHOT_CONE_RAD: f32 = 0.11;
/// ...and this near (m).
pub const SHOT_RANGE_M: f32 = 60.0;
pub const MELEE_DAMAGE: u16 = 10;
pub const BULLET_DAMAGE: u16 = 15;

/// One step of a choreographed Bot attack.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum BotCombatAction {
    #[default]
    Idle,
    /// Running up to the player before swinging.
    PunchApproach { started_ms: u64 },
    /// `pflag::MELEE` held; the impact lands `PUNCH_IMPACT_DELAY_MS` in.
    PunchSwing { started_ms: u64, impact_sent: bool, lands: bool },
    /// Pistol drawn and aimed; `shots_left` fired `SHOOT_GAP_MS` apart.
    ShootBurst { shots_left: u8, next_shot_ms: u64, at_player: bool },
    /// Aim held after the last shot.
    ShootFollow { until_ms: u64, at_player: bool },
}

/// What a combat step asks of the Bot this tick.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CombatOut {
    /// `pflag::MELEE` / `pflag::AIM` to publish.
    pub flags: u16,
    /// The pistol must be in hand.
    pub armed: bool,
    /// Run toward this point (approach).
    pub run_to: Option<[f32; 3]>,
    /// Stand still (no stick movement).
    pub hold_still: bool,
    /// Face this point.
    pub face: Option<[f32; 3]>,
    /// Step this far forward now (the punch lunge).
    pub lunge_m: f32,
    /// Send this impact to the player now.
    pub impact: Option<ImpactKind>,
    /// Count one more shot now (the stand-in shows a bullet).
    pub shot: bool,
    /// A line for the status bar.
    pub event: Option<&'static str>,
}

fn dist2d(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

/// Whether a shot fired along `heading` from `from` hits a player at `target`.
pub fn shot_hits(from: [f32; 3], heading: f32, target: [f32; 3]) -> bool {
    let d = dist2d(from, target);
    if d > SHOT_RANGE_M || d < 0.05 {
        return d < 0.05;
    }
    let want = (-(target[0] - from[0])).atan2(target[1] - from[1]);
    angle_diff(heading, want).abs() <= SHOT_CONE_RAD
}

/// An aiming Bot locks onto you when you are within this range (m) and this
/// far either side of its facing (radians).
pub const AIM_LOCK_RANGE_M: f32 = 35.0;
pub const AIM_LOCK_CONE_RAD: f32 = 1.05;

/// Whether an aiming Bot at `from` facing `heading` locks onto a player at `target`.
pub fn aim_lock_on(from: [f32; 3], heading: f32, target: [f32; 3]) -> bool {
    let d = dist2d(from, target);
    if !(0.3..=AIM_LOCK_RANGE_M).contains(&d) {
        return false;
    }
    let want = (-(target[0] - from[0])).atan2(target[1] - from[1]);
    angle_diff(heading, want).abs() <= AIM_LOCK_CONE_RAD
}

impl BotCombatAction {
    pub fn is_idle(&self) -> bool {
        matches!(self, BotCombatAction::Idle)
    }

    /// `Punch Me`: approach, then one timed swing.
    pub fn punch_me(now_ms: u64) -> BotCombatAction {
        BotCombatAction::PunchApproach { started_ms: now_ms }
    }

    /// A free punch where the Bot stands (lands only within [`FREE_PUNCH_RANGE_M`]).
    pub fn free_punch(now_ms: u64, bot: [f32; 3], player: Option<[f32; 3]>) -> BotCombatAction {
        let lands = player.is_some_and(|p| dist2d(bot, p) <= FREE_PUNCH_RANGE_M);
        BotCombatAction::PunchSwing { started_ms: now_ms, impact_sent: false, lands }
    }

    /// Untargeted forward melee swing where the Bot stands (`Punch Prop / Air` / `U`):
    /// holds `pflag::MELEE` along the Bot's current facing without turning toward or damaging
    /// the human player, letting the stand-in strike a world prop (e.g. punching bag), NPC, or air.
    pub fn punch_forward(now_ms: u64) -> BotCombatAction {
        BotCombatAction::PunchSwing { started_ms: now_ms, impact_sent: true, lands: false }
    }

    /// `Shoot Me` (`shots = 3`, at the player) or one trigger pull; `aimed` skips the pre-aim.
    pub fn shoot(now_ms: u64, shots: u8, at_player: bool, aimed: bool) -> BotCombatAction {
        let next_shot_ms = if aimed { now_ms } else { now_ms + SHOOT_PRE_AIM_MS };
        BotCombatAction::ShootBurst { shots_left: shots.max(1), next_shot_ms, at_player }
    }

    /// One 30 Hz step. `bot`/`heading`: where the Bot is and faces; `player`: the human player.
    pub fn step(&mut self, now_ms: u64, bot: [f32; 3], heading: f32, player: Option<[f32; 3]>) -> CombatOut {
        let mut out = CombatOut::default();
        match *self {
            BotCombatAction::Idle => {}
            BotCombatAction::PunchApproach { started_ms } => {
                let Some(p) = player else {
                    *self = BotCombatAction::Idle;
                    out.event = Some("Punch cancelled: no player to punch");
                    return out;
                };
                let d = dist2d(bot, p);
                out.face = Some(p);
                if d <= PUNCH_SWING_RANGE_M {
                    *self = BotCombatAction::PunchSwing { started_ms: now_ms, impact_sent: false, lands: true };
                    out.flags |= pflag::MELEE;
                    out.hold_still = true;
                    out.lunge_m = PUNCH_LUNGE_M;
                    out.event = Some("Punch: swinging (impact lands with the fist)");
                } else if now_ms.saturating_sub(started_ms) >= PUNCH_APPROACH_TIMEOUT_MS {
                    if d <= FREE_PUNCH_RANGE_M {
                        *self = BotCombatAction::PunchSwing { started_ms: now_ms, impact_sent: false, lands: true };
                        out.flags |= pflag::MELEE;
                        out.hold_still = true;
                        out.lunge_m = PUNCH_LUNGE_M;
                    } else {
                        *self = BotCombatAction::Idle;
                        out.hold_still = true;
                        out.event = Some("Punch aborted: could not reach you in 2.5 s");
                    }
                } else {
                    let dir = [(p[0] - bot[0]) / d, (p[1] - bot[1]) / d];
                    out.run_to = Some([p[0] - dir[0] * PUNCH_STOP_M, p[1] - dir[1] * PUNCH_STOP_M, p[2]]);
                }
            }
            BotCombatAction::PunchSwing { started_ms, impact_sent, lands } => {
                let t = now_ms.saturating_sub(started_ms);
                out.hold_still = true;
                if lands {
                    out.face = player;
                }
                if t >= PUNCH_MELEE_HOLD_MS {
                    *self = BotCombatAction::Idle;
                    return out;
                }
                out.flags |= pflag::MELEE;
                if !impact_sent && t >= PUNCH_IMPACT_DELAY_MS {
                    if lands && player.is_some() {
                        out.impact = Some(ImpactKind::Melee);
                    }
                    *self = BotCombatAction::PunchSwing { started_ms, impact_sent: true, lands };
                }
            }
            BotCombatAction::ShootBurst { shots_left, next_shot_ms, at_player } => {
                out.armed = true;
                out.flags |= pflag::AIM;
                out.hold_still = true;
                if at_player {
                    out.face = player;
                }
                if now_ms >= next_shot_ms {
                    out.shot = true;
                    let hits = player.is_some_and(|p| at_player || shot_hits(bot, heading, p));
                    if hits {
                        out.impact = Some(ImpactKind::Bullet);
                    }
                    *self = if shots_left > 1 {
                        BotCombatAction::ShootBurst { shots_left: shots_left - 1, next_shot_ms: next_shot_ms + SHOOT_GAP_MS, at_player }
                    } else {
                        BotCombatAction::ShootFollow { until_ms: now_ms + SHOOT_FOLLOW_MS, at_player }
                    };
                }
            }
            BotCombatAction::ShootFollow { until_ms, at_player } => {
                out.armed = true;
                out.hold_still = true;
                if at_player {
                    out.face = player;
                }
                if now_ms >= until_ms {
                    *self = BotCombatAction::Idle;
                } else {
                    out.flags |= pflag::AIM;
                }
            }
        }
        out
    }
}

/// Timed on-foot climb sequence (`Climb Fence` / `V`): holds `pflag::CLIMBING` stationary
/// for [`CLIMB_LEAD_IN_MS`] so the stand-in receives `TASK_CLIMB` directly in front of the
/// fence/wall/curb, then advances smoothly across it (`~1.62 m`) over the remaining window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BotClimbAction {
    started_ms: Option<u64>,
}

impl BotClimbAction {
    pub fn is_active(&self) -> bool {
        self.started_ms.is_some()
    }

    pub fn start(&mut self, now_ms: u64) {
        self.started_ms = Some(now_ms);
    }

    pub fn cancel(&mut self) {
        self.started_ms = None;
    }

    /// Advances one tick of the climb sequence, returning `(new_pos, new_vel, move_speed)`
    /// while `pflag::CLIMBING` should remain raised, or `None` once finished.
    pub fn step(&mut self, now_ms: u64, pos: [f32; 3], heading: f32, dt: f32) -> Option<([f32; 3], [f32; 3], f32)> {
        let started = self.started_ms?;
        let elapsed = now_ms.saturating_sub(started);
        if elapsed >= CLIMB_TOTAL_MS {
            self.started_ms = None;
            return None;
        }
        if elapsed < CLIMB_LEAD_IN_MS {
            return Some((pos, [0.0; 3], 0.0));
        }
        let step_dt = dt.clamp(0.0, 0.1);
        let npos = beside_point(pos, heading, CLIMB_ADVANCE_SPEED_MS * step_dt);
        let nvel = [-heading.sin() * CLIMB_ADVANCE_SPEED_MS, heading.cos() * CLIMB_ADVANCE_SPEED_MS, 0.0];
        Some((npos, nvel, CLIMB_ADVANCE_SPEED_MS))
    }
}

/// Whether an active in-place scenario (`pflag::SCENARIO`) must exit automatically this tick.
pub fn scenario_should_cancel(
    manual_walk: bool,
    on_foot: bool,
    crouching: bool,
    jumping: bool,
    climbing: bool,
    combat_busy: bool,
    aim_held: bool,
) -> bool {
    manual_walk || !on_foot || crouching || jumping || climbing || combat_busy || aim_held
}

/// `Y` held at least this long is a long press (boat deck), else a short press (ms).
pub const Y_LONG_PRESS_MS: f64 = 420.0;

/// A button told apart as a short press (on release) or a long hold (once, while held).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct HoldButton {
    down_since: Option<f64>,
    long_fired: bool,
}

/// What [`HoldButton::step`] saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Short,
    Long,
}

impl HoldButton {
    pub fn step(&mut self, held: bool, now_ms: f64) -> Option<Press> {
        match (held, self.down_since) {
            (true, None) => {
                self.down_since = Some(now_ms);
                self.long_fired = false;
                None
            }
            (true, Some(t)) => {
                if !self.long_fired && now_ms - t >= Y_LONG_PRESS_MS {
                    self.long_fired = true;
                    Some(Press::Long)
                } else {
                    None
                }
            }
            (false, Some(_)) => {
                self.down_since = None;
                (!self.long_fired).then_some(Press::Short)
            }
            (false, None) => None,
        }
    }
}

/// Vehicles within this range of the Bot are entered/adopted by `Y` / `F` (m).
pub const SMART_ENTER_RADIUS_M: f32 = 15.0;
/// Maximum horizontal speed (m/s) of an occupied traffic vehicle the Bot may adopt (~50 km/h city traffic).
pub const STREET_ADOPT_MAX_SPEED_MS: f32 = 14.0;
/// Effective-distance priority bonus (m) given to empty/parked street vehicles over occupied traffic.
pub const STREET_EMPTY_PRIORITY_BONUS_M: f32 = 2.5;
/// Effective-distance bonus (m) for a vehicle in front of the Bot (`cos(angle) > SMART_FACING_COS`).
pub const SMART_FACING_BONUS_M: f32 = 2.5;
/// A vehicle counts as "in front" when the cosine of its bearing off the Bot's heading exceeds this.
pub const SMART_FACING_COS: f32 = 0.35;
/// Riding as your passenger only wins over a drivable vehicle when your car is this close (m).
pub const SMART_PASSENGER_MAX_M: f32 = 6.5;
/// Minimum distance (m) from any already-shared vehicle to treat a world vehicle slot as unbound.
pub const SHARED_VEH_DEDUP_RADIUS_M: f32 = 1.5;
/// Search radius (m) for adopting an unbound nearby boat when `Stand on My Boat Deck` is triggered.
pub const STREET_BOAT_DECK_RADIUS_M: f32 = 20.0;

/// What `Y` / `F` does now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SmartVehiclePlan {
    ExitVehicle,
    StepOffDeck,
    /// The nearest shared vehicle has no driver: take the wheel.
    EnterDriver(u32),
    /// You drive the nearest shared vehicle: ride along, never kicking you out.
    EnterPassenger(u32),
    /// Nearest valid vehicle is an unbound street/world vehicle: register & adopt it in-place.
    AdoptStreet {
        model: u64,
        kind: VehicleKind,
        pos: [f32; 3],
        heading: f32,
    },
    /// Nothing near: spawn a car beside the Bot and drive it.
    SpawnAndBoard,
}

/// Whether `real_player` sits at the wheel of shared vehicle `net_id`.
pub fn player_drives(real_player: Option<&PlayerState>, net_id: u32) -> bool {
    net_id != 0 && real_player.is_some_and(|rp| rp.has(pflag::IN_VEHICLE) && rp.vehicle_net_id == net_id && rp.seat == DRIVER_SEAT)
}

/// The Bot at the wheel without owning the vehicle yet asks for control again this often (ms).
pub const DRIVER_CLAIM_RETRY_MS: u64 = 350;
/// At most this many re-asks per claim.
pub const DRIVER_CLAIM_MAX_RETRIES: u8 = 4;
/// Still unowned (and nobody else driving) this long after taking the wheel: exit cleanly (ms).
pub const DRIVER_CLAIM_TIMEOUT_MS: u64 = 1_600;

/// What [`DriverClaim::step`] asks of the Bot this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimStep {
    /// Nothing to do (not claiming, or the vehicle is ours).
    Idle,
    /// Waiting for the server's answer.
    Wait,
    /// Send `VehicleRequestControl { seat: DRIVER_SEAT }` again.
    Resend,
    /// The real player actually holds the driver seat: ride as a passenger.
    Passenger,
    /// Still unowned after [`DRIVER_CLAIM_TIMEOUT_MS`]: get out.
    GiveUp,
}

/// Retries the Bot's driver-seat claim so a one-packet race (you stepped out
/// 20 ms before the Bot asked) never leaves it stuck or demoted to passenger.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DriverClaim {
    net_id: u32,
    started_ms: u64,
    last_ms: u64,
    retries: u8,
}

impl DriverClaim {
    /// `veh`/`seat`: the Bot's vehicle and seat; `owns`: the registry says it is the Bot's;
    /// `player_drives`: the real player reports that vehicle's driver seat.
    pub fn step(&mut self, veh: u32, seat: i8, owns: bool, player_drives: bool, now_ms: u64) -> ClaimStep {
        if veh == 0 || seat != DRIVER_SEAT || owns {
            *self = DriverClaim::default();
            return ClaimStep::Idle;
        }
        if player_drives {
            *self = DriverClaim::default();
            return ClaimStep::Passenger;
        }
        if self.net_id != veh {
            // The first ask went out with the entry itself.
            *self = DriverClaim { net_id: veh, started_ms: now_ms, last_ms: now_ms, retries: 0 };
            return ClaimStep::Wait;
        }
        if now_ms.saturating_sub(self.started_ms) >= DRIVER_CLAIM_TIMEOUT_MS {
            *self = DriverClaim::default();
            return ClaimStep::GiveUp;
        }
        if self.retries < DRIVER_CLAIM_MAX_RETRIES && now_ms.saturating_sub(self.last_ms) >= DRIVER_CLAIM_RETRY_MS {
            self.retries += 1;
            self.last_ms = now_ms;
            return ClaimStep::Resend;
        }
        ClaimStep::Wait
    }
}

/// Horizontal `[dx, dy]` step from vehicle center to the exit door of `seat` (1.5 m):
/// driver (`-1`) and left-side seats (`1, 3, ...`) exit on the LEFT (`-cos, -sin`),
/// while front-right (`0`) and right-side seats (`2, 4, ...`) exit on the RIGHT (`+cos, +sin`).
pub fn exit_door_offset(seat: i8, heading: f32) -> (f32, f32) {
    let side = if seat == DRIVER_SEAT || (seat > 0 && seat % 2 == 1) { -1.5 } else { 1.5 };
    (side * heading.cos(), side * heading.sin())
}

/// The Bot's seat after the server says `net_id` (the Bot's vehicle) is owned by someone
/// else: only a player who actually sits at the wheel moves the Bot to the passenger seat.
/// An echo of the old owner (you stepped out a moment ago) keeps the Bot at the free wheel.
pub fn seat_after_owner_change(bot_seat: i8, real_player: Option<&PlayerState>, net_id: u32) -> i8 {
    if player_drives(real_player, net_id) { 0 } else { bot_seat }
}

/// `SMART_FACING_BONUS_M` when `target` lies in front of a Bot at `from` facing `heading`.
fn facing_bonus(from: [f32; 3], heading: f32, target: [f32; 3]) -> f32 {
    let (dx, dy) = (target[0] - from[0], target[1] - from[1]);
    let d = dx.hypot(dy);
    if d < 1e-3 {
        return SMART_FACING_BONUS_M;
    }
    // Forward is (-sin, cos) for a heading of 0 north, counter-clockwise.
    let cos = (-dx * heading.sin() + dy * heading.cos()) / d;
    if cos > SMART_FACING_COS { SMART_FACING_BONUS_M } else { 0.0 }
}

/// Decides `Y` / `F` for the Bot at `bot_pos` facing `bot_heading`, considering both
/// already-shared `vehicles` and unbound nearby world vehicles from `LocalPopSnapshot.vehs`
/// (`street_vehs`, parked or moving traffic up to [`STREET_ADOPT_MAX_SPEED_MS`]).
///
/// Every candidate gets an effective distance (raw distance, minus
/// [`SMART_FACING_BONUS_M`] when in front, plus [`STREET_EMPTY_PRIORITY_BONUS_M`] for
/// occupied traffic). Drivable vehicles (a shared one nobody drives, or a street one)
/// come first: the Bot only rides in your passenger seat when your car is the
/// immediate target (within [`SMART_PASSENGER_MAX_M`] and better scored than every
/// drivable one), or when nothing drivable is near at all.
pub fn plan_smart_vehicle(
    in_vehicle: bool,
    on_deck: bool,
    bot_pos: [f32; 3],
    bot_heading: f32,
    vehicles: &BTreeMap<u32, KnownVehicle>,
    street_vehs: &[coop_ipc::PopVehSlot],
    real_player: Option<&PlayerState>,
) -> SmartVehiclePlan {
    if in_vehicle {
        return SmartVehiclePlan::ExitVehicle;
    }
    if on_deck {
        return SmartVehiclePlan::StepOffDeck;
    }
    let heading = if bot_heading.is_finite() { bot_heading } else { 0.0 };
    let score = |target: [f32; 3], raw: f32| raw - facing_bonus(bot_pos, heading, target);

    // (net id, raw distance, effective distance, the real player drives it)
    let shared: Vec<(u32, f32, f32, bool)> = vehicles
        .iter()
        .filter(|(_, v)| v.pos.iter().all(|c| c.is_finite()))
        .map(|(&nid, v)| (nid, v.pos, dist3(v.pos, bot_pos)))
        .filter(|(_, _, d)| *d <= SMART_ENTER_RADIUS_M)
        .map(|(nid, at, d)| (nid, d, score(at, d), player_drives(real_player, nid)))
        .collect();
    let best_shared_drivable = shared.iter().filter(|c| !c.3).min_by(|a, b| a.2.total_cmp(&b.2)).copied();
    let best_passenger = shared.iter().filter(|c| c.3).min_by(|a, b| a.2.total_cmp(&b.2)).copied();

    let best_street = street_vehs
        .iter()
        .filter(|v| {
            v.active != 0
                && v.model_hash != 0
                && (v.flags & vflag::MISSION_LOCKED) == 0
                && v.pos.iter().chain(&v.vel).chain(&v.rot).all(|c| c.is_finite())
        })
        .filter(|v| {
            let is_empty = (v.flags & vflag::ENGINE_ON) == 0;
            let slow = v.vel[0].hypot(v.vel[1]) < STREET_ADOPT_MAX_SPEED_MS;
            is_empty || slow
        })
        .filter(|v| {
            !vehicles
                .values()
                .any(|sv| sv.pos.iter().all(|c| c.is_finite()) && dist3(sv.pos, v.pos) <= SHARED_VEH_DEDUP_RADIUS_M)
        })
        .filter_map(|v| {
            let raw_d = dist3(v.pos, bot_pos);
            if raw_d > SMART_ENTER_RADIUS_M {
                return None;
            }
            let is_empty = (v.flags & vflag::ENGINE_ON) == 0;
            let eff_d = score(v.pos, raw_d) + if is_empty { 0.0 } else { STREET_EMPTY_PRIORITY_BONUS_M };
            Some((v, eff_d))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1));

    let adopt = |sv: &coop_ipc::PopVehSlot| SmartVehiclePlan::AdoptStreet {
        model: sv.model_hash,
        kind: VehicleKind::from_u8(sv.veh_kind).unwrap_or(VehicleKind::Ground),
        pos: sv.pos,
        heading: sv.rot[2].rem_euclid(std::f32::consts::TAU),
    };
    // The best drivable vehicle (ties go to the already-shared one: never a duplicate).
    let drivable = match (best_shared_drivable, best_street) {
        (Some(sh), Some((sv, street_eff))) => {
            if street_eff + 1e-4 < sh.2 {
                Some((adopt(sv), street_eff))
            } else {
                Some((SmartVehiclePlan::EnterDriver(sh.0), sh.2))
            }
        }
        (Some(sh), None) => Some((SmartVehiclePlan::EnterDriver(sh.0), sh.2)),
        (None, Some((sv, street_eff))) => Some((adopt(sv), street_eff)),
        (None, None) => None,
    };
    match (drivable, best_passenger) {
        (Some((plan, eff)), Some(p)) => {
            if p.1 <= SMART_PASSENGER_MAX_M && p.2 < eff {
                SmartVehiclePlan::EnterPassenger(p.0)
            } else {
                plan
            }
        }
        (Some((plan, _)), None) => plan,
        (None, Some(p)) => SmartVehiclePlan::EnterPassenger(p.0),
        (None, None) => SmartVehiclePlan::SpawnAndBoard,
    }
}

/// Finds the nearest adoptable unbound [`VehicleKind::Boat`] in `street_vehs` within `max_radius_m`
/// of `bot_pos` or `player_pos` (excluding slots overlapping an already-shared vehicle).
pub fn select_nearby_street_boat(
    street_vehs: &[coop_ipc::PopVehSlot],
    vehicles: &BTreeMap<u32, KnownVehicle>,
    bot_pos: [f32; 3],
    player_pos: Option<[f32; 3]>,
    max_radius_m: f32,
) -> Option<(u64, [f32; 3], f32)> {
    street_vehs
        .iter()
        .filter(|v| {
            v.active != 0
                && v.model_hash != 0
                && (v.flags & vflag::MISSION_LOCKED) == 0
                && VehicleKind::from_u8(v.veh_kind) == Some(VehicleKind::Boat)
                && v.pos.iter().chain(&v.rot).all(|c| c.is_finite())
        })
        .filter(|v| {
            !vehicles
                .values()
                .any(|sv| sv.pos.iter().all(|c| c.is_finite()) && dist3(sv.pos, v.pos) <= SHARED_VEH_DEDUP_RADIUS_M)
        })
        .filter_map(|v| {
            let ok_for = |anchor: [f32; 3]| {
                let xy = dist2d(v.pos, anchor);
                let dz = (v.pos[2] - anchor[2]).abs();
                (xy <= max_radius_m && dz <= 25.0).then_some(xy)
            };
            let d = match (ok_for(bot_pos), player_pos.and_then(ok_for)) {
                (Some(a), Some(b)) => a.min(b),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => return None,
            };
            Some((v.model_hash, v.pos, v.rot[2].rem_euclid(std::f32::consts::TAU), d))
        })
        .min_by(|a, b| a.3.total_cmp(&b.3))
        .map(|(m, p, h, _)| (m, p, h))
}

fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// Right-stick camera orbit speed (rad/s) and how fast it swings back when released (rad/s).
pub const ORBIT_RATE_RAD_S: f32 = 2.6;
pub const ORBIT_RECENTER_RAD_S: f32 = 2.2;

/// Advances the Bot camera orbit `(yaw, pitch)` from the right stick: in a vehicle the
/// stick X swings the camera around (back to behind when released); on foot the stick X
/// turns the Bot itself, so only the pitch moves here.
pub fn step_cam_orbit(orbit: (f32, f32), look_x: f32, look_y: f32, in_vehicle: bool, dt: f32) -> (f32, f32) {
    let toward = |v: f32, target: f32, rate: f32| approach(v, target, rate * dt);
    let yaw = if in_vehicle && look_x.abs() > 0.05 {
        (orbit.0 + look_x * ORBIT_RATE_RAD_S * dt).clamp(-std::f32::consts::PI, std::f32::consts::PI)
    } else {
        toward(orbit.0, 0.0, ORBIT_RECENTER_RAD_S)
    };
    let pitch = if look_y.abs() > 0.05 {
        (orbit.1 + look_y * ORBIT_RATE_RAD_S * 0.5 * dt).clamp(-coop_ipc::BOT_CAM_PITCH_MAX, coop_ipc::BOT_CAM_PITCH_MAX)
    } else {
        toward(orbit.1, 0.0, ORBIT_RECENTER_RAD_S * 0.5)
    };
    (yaw, pitch)
}

/// Snapshot shown in the launcher UI.
#[derive(Debug, Clone)]
pub struct BotStatus {
    pub running: bool,
    pub connected: bool,
    pub player_id: u8,
    pub role: Protagonist,
    pub rtt_ms: Option<u32>,
    pub pos: [f32; 3],
    pub speed_ms: f32,
    pub heading_deg: f32,
    pub in_vehicle: bool,
    pub vehicle_net_id: u32,
    pub vehicle_owned: bool,
    pub on_deck: bool,
    pub deck_vehicle_net_id: u32,
    pub deck_is_boat: bool,
    pub deck_offset: [f32; 3],
    pub following: bool,
    pub drive_mode: DriveMode,
    pub cruise_speed_ms: f32,
    pub auto_demo: bool,
    pub crouching: bool,
    pub climbing: bool,
    pub smoking: bool,
    pub paused: bool,
    pub downed: bool,
    pub revive_state: ReviveKind,
    pub revive_pct: u8,
    pub wanted_level: u8,
    pub sim_latency_ms: u16,
    pub real_player_seen: bool,
    pub real_player_id: u8,
    pub real_player_pos: [f32; 3],
    pub real_player_in_vehicle: bool,
    pub real_player_vehicle_net_id: u32,
    pub recording: bool,
    pub recorded_frames: usize,
    /// Number of frames in the active recording carrying verified Option B layered animation snapshots (`LCRBOT06`).
    pub recorded_anim_frames: usize,
    pub replaying: bool,
    /// True when the Bot is currently emitting verified Option B layered animation snapshots over Wire v27.
    pub replay_anim_v2_active: bool,
    pub replay_progress: (usize, usize),
    pub gamepad_target: GamepadTarget,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub gamepad_index: Option<u8>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub gamepad_connected: bool,
    pub sim_open_world: bool,
    pub sim_pop_hits: u32,
    /// What the Bot holds (fists or pistol).
    pub weapon: BotWeapon,
    /// Active 64-bit model key sent by the Bot (`0` before connecting).
    pub model_key: u64,
    pub last_event: String,
}

impl Default for BotStatus {
    fn default() -> BotStatus {
        BotStatus {
            running: false,
            connected: false,
            player_id: 0,
            role: Protagonist::Any,
            rtt_ms: None,
            pos: [0.0; 3],
            speed_ms: 0.0,
            heading_deg: 0.0,
            in_vehicle: false,
            vehicle_net_id: 0,
            vehicle_owned: false,
            on_deck: false,
            deck_vehicle_net_id: 0,
            deck_is_boat: false,
            deck_offset: [0.0; 3],
            following: false,
            drive_mode: DriveMode::Manual,
            cruise_speed_ms: CAR_CRUISE_DEFAULT_MS,
            auto_demo: false,
            crouching: false,
            climbing: false,
            smoking: false,
            paused: false,
            downed: false,
            revive_state: ReviveKind::Alive,
            revive_pct: 0,
            wanted_level: 0,
            sim_latency_ms: 0,
            real_player_seen: false,
            real_player_id: 0,
            real_player_pos: [0.0; 3],
            real_player_in_vehicle: false,
            real_player_vehicle_net_id: 0,
            recording: false,
            recorded_frames: 0,
            recorded_anim_frames: 0,
            replaying: false,
            replay_anim_v2_active: false,
            replay_progress: (0, 0),
            gamepad_target: GamepadTarget::Player,
            gamepad_index: if cfg!(target_os = "linux") { Some(0) } else { None },
            gamepad_connected: false,
            sim_open_world: false,
            sim_pop_hits: 0,
            weapon: BotWeapon::Unarmed,
            model_key: 0,
            last_event: "Idle".into(),
        }
    }
}

/// One recorded sample of the real player: everything their [`PlayerState`] carries (movement,
/// weapon, shots, aim, scenario or melee action, deck) and, while they ride, the real engine
/// [`VehicleState`] of their vehicle (suspension pitch/roll, steering, yaw rate).
/// Compact fixed-size skeletal pose snapshot stored inside [`RecordedFrame`] (`LCRBOT03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedPose {
    pub active: u8,
    pub count: u8,
    pub root_bone_id: u32,
    pub root_delta_mm: [i16; 3],
    pub pelvis_bone_id: u32,
    pub pelvis_delta_mm: [i16; 3],
    pub bones: [coop_proto::PackedBone; coop_proto::MAX_POSE_BONES],
}

impl Default for RecordedPose {
    fn default() -> RecordedPose {
        RecordedPose {
            active: 0,
            count: 0,
            root_bone_id: u32::MAX,
            root_delta_mm: [0; 3],
            pelvis_bone_id: u32::MAX,
            pelvis_delta_mm: [0; 3],
            bones: [coop_proto::PackedBone::default(); coop_proto::MAX_POSE_BONES],
        }
    }
}

impl RecordedPose {
    const HEADER_BYTES: usize = 28;
    const WIRE_BYTES: usize = Self::HEADER_BYTES + coop_proto::MAX_POSE_BONES * 8;
    /// Legacy alpha.34 `LCRBOT03` pose slice (truncated by 4 bytes on the final bone).
    const WIRE_BYTES_LEGACY: usize = Self::WIRE_BYTES - 4;

    pub fn from_proto(p: &coop_proto::PedPoseState) -> RecordedPose {
        let count = p.bones.len().min(coop_proto::MAX_POSE_BONES);
        let mut bones = [coop_proto::PackedBone::default(); coop_proto::MAX_POSE_BONES];
        for (dst, src) in bones.iter_mut().zip(p.bones.iter().take(count)) {
            *dst = *src;
        }
        RecordedPose {
            active: u8::from(count > 0),
            count: count as u8,
            root_bone_id: p.root_bone_id,
            root_delta_mm: p.root_delta_mm,
            pelvis_bone_id: p.pelvis_bone_id,
            pelvis_delta_mm: p.pelvis_delta_mm,
            bones,
        }
    }

    pub fn to_proto(self, player_id: u8, seq: u32, time_ms: u32) -> coop_proto::PedPoseState {
        let cnt = usize::from(self.count).min(coop_proto::MAX_POSE_BONES);
        coop_proto::PedPoseState {
            entity_kind: coop_proto::PoseEntityKind::Player,
            net_id: u32::from(player_id),
            seq,
            time_ms,
            root_bone_id: self.root_bone_id,
            root_delta_mm: self.root_delta_mm,
            pelvis_bone_id: self.pelvis_bone_id,
            pelvis_delta_mm: self.pelvis_delta_mm,
            bones: self.bones[..cnt].to_vec(),
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.push(self.active);
        out.push(self.count.min(coop_proto::MAX_POSE_BONES as u8));
        out.extend_from_slice(&[0u8; 2]);
        out.extend_from_slice(&self.root_bone_id.to_le_bytes());
        for d in self.root_delta_mm {
            out.extend_from_slice(&d.to_le_bytes());
        }
        out.extend_from_slice(&[0u8; 2]);
        out.extend_from_slice(&self.pelvis_bone_id.to_le_bytes());
        for d in self.pelvis_delta_mm {
            out.extend_from_slice(&d.to_le_bytes());
        }
        out.extend_from_slice(&[0u8; 2]);
        for b in &self.bones {
            out.extend_from_slice(&b.bone_id.to_le_bytes());
            out.extend_from_slice(&b.quat.to_le_bytes());
        }
        out.resize(start + Self::WIRE_BYTES, 0);
    }

    fn decode(b: &[u8]) -> Option<RecordedPose> {
        if b.len() < Self::HEADER_BYTES {
            return None;
        }
        let max_bones = ((b.len() - Self::HEADER_BYTES) / 8).min(coop_proto::MAX_POSE_BONES);
        let active = b[0];
        let count = b[1].min(max_bones as u8);
        let root_bone_id = u32::from_le_bytes(b[4..8].try_into().ok()?);
        let root_delta_mm = [
            i16::from_le_bytes(b[8..10].try_into().ok()?),
            i16::from_le_bytes(b[10..12].try_into().ok()?),
            i16::from_le_bytes(b[12..14].try_into().ok()?),
        ];
        let pelvis_bone_id = u32::from_le_bytes(b[16..20].try_into().ok()?);
        let pelvis_delta_mm = [
            i16::from_le_bytes(b[20..22].try_into().ok()?),
            i16::from_le_bytes(b[22..24].try_into().ok()?),
            i16::from_le_bytes(b[24..26].try_into().ok()?),
        ];
        let mut bones = [coop_proto::PackedBone::default(); coop_proto::MAX_POSE_BONES];
        let mut off = Self::HEADER_BYTES;
        for slot in &mut bones[..max_bones] {
            let bone_id = u32::from_le_bytes(b[off..off + 4].try_into().ok()?);
            let quat = u32::from_le_bytes(b[off + 4..off + 8].try_into().ok()?);
            *slot = coop_proto::PackedBone { bone_id, quat };
            off += 8;
        }
        Some(RecordedPose { active, count, root_bone_id, root_delta_mm, pelvis_bone_id, pelvis_delta_mm, bones })
    }

    fn slerp(a: RecordedPose, b: RecordedPose, t: f32) -> RecordedPose {
        if a.active == 0 || b.active == 0 {
            return if t < 0.5 { a } else { b };
        }
        let pa = a.to_proto(0, 0, 0);
        let pb = b.to_proto(0, 0, 0);
        RecordedPose::from_proto(&coop_proto::pose::interpolate_pose(&pa, &pb, t))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecordedFrame {
    pub dt_ms: u32,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub flags: u16,
    /// Optional on-foot movement sub-state bitmask (`coop_proto::mflag`).
    pub move_sub: u8,
    pub move_speed: f32,
    pub weapon_hash: u32,
    /// Shots fired since the previous recorded frame (wrapping delta of `PlayerState::shots`).
    pub shots_delta: u8,
    pub seat: i8,
    pub aim_at: [f32; 3],
    /// The scenario hash while `pflag::SCENARIO`, or the melee action hash while `pflag::MELEE`.
    pub scenario_hash: u32,
    pub deck_offset: [f32; 3],
    /// The vehicle stood on while `pflag::ON_DECK` (0 = none).
    pub deck_vehicle_net_id: u32,
    pub in_vehicle: bool,
    pub vehicle_model: u64,
    pub vehicle_kind: VehicleKind,
    pub vehicle_pos: [f32; 3],
    pub vehicle_vel: [f32; 3],
    /// `[pitch, roll, heading]` in radians, as the title reported them.
    pub vehicle_rot: [f32; 3],
    pub vehicle_flags: u16,
    pub vehicle_steer_i8: i8,
    pub vehicle_yaw_rate_mrad: i16,
    /// Full skeletal pose snapshot for on-foot universal animation replay (`LCRBOT03`).
    pub pose: RecordedPose,
    /// Native task type ids the real player's ped ran (`LCRBOT05`; empty in older recordings).
    pub tasks: coop_proto::TaskSig,
    /// Verified Option B concurrent layered animation snapshot (`LCRBOT06`; always empty in `LCRBOT01..05`).
    pub anim: AnimWireSnapshot,
}

impl Default for RecordedFrame {
    fn default() -> RecordedFrame {
        RecordedFrame {
            dt_ms: TICK_MS as u32,
            pos: [0.0; 3],
            vel: [0.0; 3],
            heading: 0.0,
            flags: 0,
            move_sub: 0,
            move_speed: 0.0,
            weapon_hash: 0,
            shots_delta: 0,
            seat: DRIVER_SEAT,
            aim_at: [0.0; 3],
            scenario_hash: 0,
            deck_offset: [0.0; 3],
            deck_vehicle_net_id: 0,
            in_vehicle: false,
            vehicle_model: 0,
            vehicle_kind: VehicleKind::Ground,
            vehicle_pos: [0.0; 3],
            vehicle_vel: [0.0; 3],
            vehicle_rot: [0.0; 3],
            vehicle_flags: 0,
            vehicle_steer_i8: 0,
            vehicle_yaw_rate_mrad: 0,
            pose: RecordedPose::default(),
            tasks: coop_proto::TaskSig::default(),
            anim: AnimWireSnapshot::default(),
        }
    }
}

/// The flags a replayed frame keeps from the recording (the rest, such as pause, death, mission
/// or cutscene, belong to the moment it was recorded, not to the Bot replaying it).
pub const REPLAY_KEPT_FLAGS: u16 = pflag::MELEE
    | pflag::CLIMBING
    | pflag::SWIMMING
    | pflag::SCENARIO
    | pflag::AIM
    | pflag::CROUCH
    | pflag::JUMPING
    | pflag::SPRINT
    | pflag::ON_DECK;

/// The `scenario_hash` the Bot sends. Replaying (`recorded` is `Some`): the recorded scenario
/// hash as is (0 = the nearest world scenario point), or the recorded melee action hash (the
/// engine's default human swing when none was read). Otherwise its own defaults: smoking, and
/// the default swing.
pub fn bot_scenario_hash(flags: u16, recorded: Option<u32>) -> u32 {
    if flags & pflag::SCENARIO != 0 {
        recorded.unwrap_or(SCENARIO_SMOKING_HASH)
    } else if flags & pflag::MELEE != 0 {
        recorded.filter(|h| *h != 0).unwrap_or(DEFAULT_MELEE_ACTION_HASH)
    } else {
        0
    }
}

/// Carried `scenario_hash` for Bot playback, preserving recorded movement clipsets (`mflag::CLIPSET`)
/// alongside scenario and melee hashes.
pub fn bot_carried_hash(flags: u16, move_sub: u8, recorded: Option<u32>) -> u32 {
    if flags & pflag::HASH_CARRIERS != 0 {
        bot_scenario_hash(flags, recorded)
    } else if move_sub & coop_proto::mflag::CLIPSET != 0 {
        recorded.unwrap_or(0)
    } else {
        0
    }
}

/// Strictly converts a live IPC v26 [`coop_ipc::LocalAnimSlot`] into a validated [`AnimWireSnapshot`].
///
/// Rejects invalid slots, zero epochs, unknown flags, unknown enum variants, layer/kind mismatches,
/// duplicate layers, out-of-range elapsed durations, or disallowed parameter hashes (zero arbitrary actions).
pub fn local_ipc_slot_to_wire(slot: &coop_ipc::LocalAnimSlot) -> Option<AnimWireSnapshot> {
    if !slot.is_valid()
        || slot.epoch == 0
        || slot.snap_flags & !snap_flag::KNOWN != 0
        || usize::from(slot.active_len) > LAYER_COUNT
        || usize::from(slot.edge_len) > MAX_RECENT_EDGES
    {
        return None;
    }
    let convert_action = |raw: &coop_ipc::AnimActionSlot| -> Option<ActionRecord> {
        let layer = AnimLayer::from_u8(raw.layer)?;
        let kind = ActionKind::from_u8(raw.kind)?;
        let phase = ActionPhase::from_u8(raw.phase)?;
        let rec = ActionRecord {
            layer,
            kind,
            instance_id: raw.instance_id,
            phase,
            elapsed_ms: raw.elapsed_ms,
            param_hash: raw.param_hash,
            flags: raw.flags,
        };
        rec.is_well_formed().then_some(rec)
    };
    let mut out = AnimWireSnapshot {
        epoch: slot.epoch,
        flags: slot.snap_flags & snap_flag::KNOWN,
        active_len: slot.active_len,
        edge_len: slot.edge_len,
        active: [ActionRecord::default(); LAYER_COUNT],
        edges: [ActionRecord::default(); MAX_RECENT_EDGES],
    };
    for (idx, raw) in slot.active_slice().iter().enumerate() {
        out.active[idx] = convert_action(raw)?;
    }
    for (idx, raw) in slot.edge_slice().iter().enumerate() {
        out.edges[idx] = convert_action(raw)?;
    }
    (!out.is_empty() && out.is_well_formed()).then_some(out)
}

/// Resolves the Option B animation snapshot to record for `ps`, enforcing player identity,
/// IPC clock freshness, pause sanitization, and strict well-formedness.
///
/// - Prefers a validated `ps.anim` already attached to the player's Wire v27 `PlayerState`.
/// - Falls back to reading the local game's IPC v26 `LocalAnimSlot` ONLY when the IPC header
///   confirms `server_connected` and `local_player_id == ps.player_id` (never mixing peers)
///   and the slot is fresh relative to `ps.time_ms` (or paused).
/// - Never invents Option B data when neither source carries a valid snapshot.
pub fn resolve_recorded_anim(
    ps: &PlayerState,
    ipc_local_player_id: u8,
    ipc_connected: bool,
    ipc_local_anim: Option<&coop_ipc::LocalAnimSlot>,
) -> AnimWireSnapshot {
    let paused = ps.has(pflag::PAUSED);
    let mut anim = if !ps.anim.is_empty() && ps.anim.is_well_formed() {
        ps.anim
    } else if ipc_connected
        && ipc_local_player_id != 0
        && ipc_local_player_id == ps.player_id
        && let Some(la) = ipc_local_anim
        && la.is_valid()
        && (paused
            || (la.snap_flags & snap_flag::PAUSED == 0
                && (ps.time_ms == 0 || la.time_ms == 0 || ps.time_ms.wrapping_sub(la.time_ms) <= IPC_ANIM_MAX_SKEW_MS)))
    {
        local_ipc_slot_to_wire(la).unwrap_or_default()
    } else {
        AnimWireSnapshot::default()
    };
    if paused && !anim.is_empty() && !anim.is_paused() {
        anim = anim.freeze_for_pause();
    }
    if !anim.is_empty() && anim.is_well_formed() {
        anim
    } else {
        AnimWireSnapshot::default()
    }
}

/// One recorded frame of the real player's state `ps`, with the engine state of the vehicle
/// they ride (from `vehicles`; else `fallback` model and kind, riding where they are).
pub fn record_frame(
    ps: &PlayerState,
    dt_ms: u32,
    shots_delta: u8,
    vehicles: &BTreeMap<u32, KnownVehicle>,
    fallback: (u64, VehicleKind),
) -> RecordedFrame {
    let in_vehicle = ps.has(pflag::IN_VEHICLE) && ps.vehicle_net_id != 0;
    let on_deck = ps.has(pflag::ON_DECK) && !in_vehicle && ps.vehicle_net_id != 0;
    let anim = resolve_recorded_anim(ps, 0, false, None);
    let mut f = RecordedFrame {
        dt_ms,
        pos: ps.pos,
        vel: ps.vel,
        heading: ps.heading,
        flags: ps.flags,
        move_sub: ps.move_sub & coop_proto::mflag::KNOWN,
        move_speed: ps.move_speed,
        weapon_hash: ps.weapon_hash,
        shots_delta,
        seat: ps.seat,
        aim_at: ps.aim_at,
        scenario_hash: if coop_proto::carries_hash(ps.flags, ps.move_sub) { ps.scenario_hash } else { 0 },
        deck_offset: if on_deck { ps.deck_offset } else { [0.0; 3] },
        deck_vehicle_net_id: if on_deck { ps.vehicle_net_id } else { 0 },
        in_vehicle,
        tasks: ps.tasks,
        anim,
        ..RecordedFrame::default()
    };
    if in_vehicle {
        match vehicles.get(&ps.vehicle_net_id) {
            Some(v) => {
                f.vehicle_model = v.model;
                f.vehicle_kind = v.kind;
                f.vehicle_pos = v.pos;
                f.vehicle_vel = v.vel;
                f.vehicle_rot = v.rot;
                f.vehicle_flags = v.flags;
                f.vehicle_steer_i8 = v.steer_i8;
                f.vehicle_yaw_rate_mrad = v.yaw_rate_mrad;
            }
            None => {
                (f.vehicle_model, f.vehicle_kind) = fallback;
                f.vehicle_pos = ps.pos;
                f.vehicle_vel = ps.vel;
                f.vehicle_rot = [0.0, 0.0, ps.heading];
                f.vehicle_flags = vflag::ENGINE_ON | if fallback.1.on_wheels() { vflag::ON_WHEELS } else { 0 };
            }
        }
    }
    f
}

struct FrameWriter<'a>(&'a mut Vec<u8>);

impl FrameWriter<'_> {
    fn bytes(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }
    fn v3(&mut self, v: [f32; 3]) {
        for c in v {
            self.bytes(&c.to_le_bytes());
        }
    }
}

struct FrameReader<'a> {
    b: &'a [u8],
    at: usize,
}

impl FrameReader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let out = self.b.get(self.at..self.at + N)?.try_into().ok()?;
        self.at += N;
        Some(out)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take::<1>()?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take()?))
    }
    fn i16(&mut self) -> Option<i16> {
        Some(i16::from_le_bytes(self.take()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take()?))
    }
    fn f32(&mut self) -> Option<f32> {
        Some(f32::from_le_bytes(self.take()?))
    }
    fn v3(&mut self) -> Option<[f32; 3]> {
        Some([self.f32()?, self.f32()?, self.f32()?])
    }
}

impl RecordedFrame {
    /// Bytes of one legacy `LCRBOT01` frame (movement and vehicle model, kind, rotation, flags).
    const WIRE_BYTES_V1: usize = 68;
    /// Bytes of one `LCRBOT02` frame (full player and vehicle state).
    const WIRE_BYTES: usize = 128;

    pub fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        let mut w = FrameWriter(out);
        w.bytes(&self.dt_ms.to_le_bytes());
        w.v3(self.pos);
        w.v3(self.vel);
        w.bytes(&self.heading.to_le_bytes());
        w.bytes(&self.flags.to_le_bytes());
        w.bytes(&self.move_speed.to_le_bytes());
        w.bytes(&self.weapon_hash.to_le_bytes());
        w.bytes(&[self.shots_delta, self.seat as u8]);
        w.v3(self.aim_at);
        w.bytes(&self.scenario_hash.to_le_bytes());
        w.v3(self.deck_offset);
        w.bytes(&[u8::from(self.in_vehicle), self.vehicle_kind as u8]);
        w.bytes(&self.vehicle_flags.to_le_bytes());
        w.bytes(&self.vehicle_model.to_le_bytes());
        w.v3(self.vehicle_pos);
        w.v3(self.vehicle_vel);
        w.v3(self.vehicle_rot);
        w.bytes(&[self.vehicle_steer_i8 as u8, self.move_sub & coop_proto::mflag::KNOWN]);
        w.bytes(&self.vehicle_yaw_rate_mrad.to_le_bytes());
        w.bytes(&self.deck_vehicle_net_id.to_le_bytes());
        out.resize(start + Self::WIRE_BYTES, 0);
    }

    pub fn decode(b: &[u8]) -> Option<RecordedFrame> {
        if b.len() < Self::WIRE_BYTES {
            return None;
        }
        let mut r = FrameReader { b, at: 0 };
        let dt_ms = r.u32()?;
        let pos = r.v3()?;
        let vel = r.v3()?;
        let heading = r.f32()?;
        let flags = r.u16()?;
        let move_speed = r.f32()?;
        let weapon_hash = r.u32()?;
        let shots_delta = r.u8()?;
        let seat = (r.u8()? as i8).clamp(DRIVER_SEAT, coop_proto::MAX_SEAT);
        let aim_at = r.v3()?;
        let scenario_hash = r.u32()?;
        let deck_offset = r.v3()?;
        let in_vehicle = r.u8()? != 0;
        let vehicle_kind = VehicleKind::from_u8(r.u8()?).unwrap_or(VehicleKind::Ground);
        let vehicle_flags = r.u16()?;
        let vehicle_model = r.u64()?;
        let vehicle_pos = r.v3()?;
        let vehicle_vel = r.v3()?;
        let vehicle_rot = r.v3()?;
        let vehicle_steer_i8 = r.u8()? as i8;
        let move_sub = r.u8()? & coop_proto::mflag::KNOWN;
        let vehicle_yaw_rate_mrad = r.i16()?;
        let deck_vehicle_net_id = r.u32()?;
        Some(RecordedFrame {
            dt_ms,
            pos,
            vel,
            heading,
            flags,
            move_sub,
            move_speed,
            weapon_hash,
            shots_delta,
            seat,
            aim_at,
            scenario_hash,
            deck_offset,
            deck_vehicle_net_id,
            in_vehicle,
            vehicle_model,
            vehicle_kind,
            vehicle_pos,
            vehicle_vel,
            vehicle_rot,
            vehicle_flags,
            vehicle_steer_i8,
            vehicle_yaw_rate_mrad,
            pose: RecordedPose::default(),
            tasks: coop_proto::TaskSig::default(),
            anim: AnimWireSnapshot::default(),
        })
    }

    const WIRE_BYTES_V3: usize = Self::WIRE_BYTES + RecordedPose::WIRE_BYTES;
    const WIRE_BYTES_V3_LEGACY: usize = Self::WIRE_BYTES + RecordedPose::WIRE_BYTES_LEGACY;
    const WIRE_BYTES_V4_RETIRED: usize = Self::WIRE_BYTES + 12;
    /// Bytes of a task signature in an `LCRBOT05` frame (count + ids).
    const TASK_BYTES: usize = 1 + coop_proto::MAX_TASK_SIG * 2;
    const WIRE_BYTES_V5: usize = Self::WIRE_BYTES_V3 + Self::TASK_BYTES;

    pub fn encode_v5(&self, out: &mut Vec<u8>) {
        self.encode_v3(out);
        let ids = self.tasks.as_slice();
        out.push(ids.len() as u8);
        for k in 0..coop_proto::MAX_TASK_SIG {
            out.extend_from_slice(&ids.get(k).copied().unwrap_or(0).to_le_bytes());
        }
    }

    pub fn decode_v5(b: &[u8]) -> Option<RecordedFrame> {
        if b.len() < Self::WIRE_BYTES_V5 {
            return None;
        }
        let mut frame = Self::decode_v3(&b[..Self::WIRE_BYTES_V3])?;
        let t = &b[Self::WIRE_BYTES_V3..Self::WIRE_BYTES_V5];
        let n = usize::from(t[0]).min(coop_proto::MAX_TASK_SIG);
        frame.tasks = coop_proto::TaskSig::from_ids((0..n).map(|k| u16::from_le_bytes([t[1 + 2 * k], t[2 + 2 * k]])));
        Some(frame)
    }

    /// Encodes one `LCRBOT06` frame: `LCRBOT05` payload followed by `[anim_len: u8][encoded AnimWireSnapshot]`.
    /// Only well-formed non-empty Option B snapshots are written; empty/invalid snapshots write `0u8`.
    pub fn encode_v6(&self, out: &mut Vec<u8>) {
        self.encode_v5(out);
        if let Some(encoded) = self.anim.encode()
            && encoded.len() <= MAX_ANIM_WIRE_BYTES
        {
            out.push(encoded.len() as u8);
            out.extend_from_slice(&encoded);
        } else {
            out.push(0);
        }
    }

    /// Strictly decodes one `LCRBOT06` frame and returns `(frame, bytes_consumed)`.
    /// Rejects truncated buffers, non-finite kinematics, oversized `anim_len`, malformed snapshots,
    /// unknown enums, or any trailing garbage inside the Option B slice.
    pub fn decode_v6(b: &[u8]) -> Option<(RecordedFrame, usize)> {
        if b.len() < Self::WIRE_BYTES_V5 + 1 {
            return None;
        }
        let mut frame = Self::decode_v5(&b[..Self::WIRE_BYTES_V5])?;
        let finite_ok = frame.pos.iter().all(|c| c.is_finite())
            && frame.vel.iter().all(|c| c.is_finite())
            && frame.heading.is_finite()
            && frame.move_speed.is_finite()
            && frame.aim_at.iter().all(|c| c.is_finite())
            && frame.deck_offset.iter().all(|c| c.is_finite())
            && frame.vehicle_pos.iter().all(|c| c.is_finite())
            && frame.vehicle_vel.iter().all(|c| c.is_finite())
            && frame.vehicle_rot.iter().all(|c| c.is_finite());
        if !finite_ok {
            return None;
        }
        let anim_len = usize::from(b[Self::WIRE_BYTES_V5]);
        if anim_len > MAX_ANIM_WIRE_BYTES {
            return None;
        }
        let total = Self::WIRE_BYTES_V5 + 1 + anim_len;
        if b.len() < total {
            return None;
        }
        if anim_len > 0 {
            let anim = AnimWireSnapshot::decode(&b[Self::WIRE_BYTES_V5 + 1..total]).ok()?;
            if anim.is_empty() || !anim.is_well_formed() {
                return None;
            }
            frame.anim = anim;
        }
        Some((frame, total))
    }

    /// One retired `LCRBOT04` frame: the full `LCRBOT02` frame followed by 12 bytes that
    /// are no longer used and are skipped.
    pub fn decode_v4_retired(b: &[u8]) -> Option<RecordedFrame> {
        if b.len() < Self::WIRE_BYTES_V4_RETIRED {
            return None;
        }
        Self::decode(&b[..Self::WIRE_BYTES])
    }

    pub fn encode_v3(&self, out: &mut Vec<u8>) {
        self.encode(out);
        self.pose.encode(out);
    }

    pub fn decode_v3(b: &[u8]) -> Option<RecordedFrame> {
        if b.len() < Self::WIRE_BYTES + RecordedPose::HEADER_BYTES {
            return None;
        }
        let mut frame = Self::decode(&b[..Self::WIRE_BYTES])?;
        frame.pose = RecordedPose::decode(&b[Self::WIRE_BYTES..])?;
        Some(frame)
    }

    /// One legacy `LCRBOT01` frame: what it lacks is left neutral (unarmed, no shots, no aim,
    /// no scenario), and its vehicle rides where the player was.
    pub fn decode_v1(b: &[u8]) -> Option<RecordedFrame> {
        if b.len() < Self::WIRE_BYTES_V1 {
            return None;
        }
        let mut r = FrameReader { b, at: 0 };
        let dt_ms = r.u32()?;
        let pos = r.v3()?;
        let vel = r.v3()?;
        let heading = r.f32()?;
        let flags = r.u16()?;
        let move_speed = r.f32()?;
        let in_vehicle = r.u8()? != 0;
        let vehicle_kind = VehicleKind::from_u8(r.u8()?).unwrap_or(VehicleKind::Ground);
        let vehicle_flags = r.u16()?;
        let vehicle_model = r.u64()?;
        let vehicle_rot = r.v3()?;
        Some(RecordedFrame {
            dt_ms,
            pos,
            vel,
            heading,
            flags,
            move_speed,
            in_vehicle,
            vehicle_model,
            vehicle_kind,
            vehicle_pos: pos,
            vehicle_vel: vel,
            vehicle_rot,
            vehicle_flags,
            ..RecordedFrame::default()
        })
    }

    /// The recorded engine state of the vehicle, sent as the Bot's own vehicle `net_id`.
    pub fn vehicle_state(&self, net_id: u32, owner_id: u8, seq: u32, time_ms: u32) -> VehicleState {
        VehicleState {
            net_id,
            owner_id,
            seq,
            time_ms,
            pos: self.vehicle_pos,
            vel: self.vehicle_vel,
            rot: self.vehicle_rot,
            flags: self.vehicle_flags,
            steer_i8: self.vehicle_steer_i8,
            yaw_rate_mrad: self.vehicle_yaw_rate_mrad,
        }
    }
}

fn mix_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn mix_vec3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [mix_f32(a[0], b[0], t), mix_f32(a[1], b[1], t), mix_f32(a[2], b[2], t)]
}

fn mix_angle_rad(a: f32, b: f32, t: f32) -> f32 {
    let tau = std::f32::consts::TAU;
    let d = (b - a + 3.0 * std::f32::consts::PI).rem_euclid(tau) - std::f32::consts::PI;
    (a + d * t).rem_euclid(tau)
}

fn mix_signed_angle_rad(a: f32, b: f32, t: f32) -> f32 {
    let pi = std::f32::consts::PI;
    let tau = std::f32::consts::TAU;
    let d = (b - a + 3.0 * pi).rem_euclid(tau) - pi;
    let out = a + d * t;
    ((out + pi).rem_euclid(tau)) - pi
}

/// True when `next` repeats the exact same moving vehicle coordinates (`< 2 mm`) as `prev`,
/// which happens if a `PlayerState` was sampled before the matching `VehicleState` arrived.
/// Never coalesces frames that carry Option B animation edges or active-layer changes.
pub fn is_frozen_vehicle_duplicate(prev: &RecordedFrame, next: &RecordedFrame) -> bool {
    if !prev.in_vehicle || !next.in_vehicle || prev.vehicle_model != next.vehicle_model {
        return false;
    }
    if !next.anim.edge_slice().is_empty()
        || prev.anim.active_slice() != next.anim.active_slice()
        || prev.anim.is_empty() != next.anim.is_empty()
    {
        return false;
    }
    let speed = next.vehicle_vel[0].hypot(next.vehicle_vel[1]);
    speed > 1.5 && dist3(prev.vehicle_pos, next.vehicle_pos) < 0.002
}

/// Strips frozen `d = 0.00 m` moving-vehicle duplicate frames from a recording by rolling
/// their `dt_ms` into the next advancing frame (preserving total duration and `shots_delta`).
pub fn clean_replay_frames(frames: &[RecordedFrame]) -> Vec<RecordedFrame> {
    let mut out: Vec<RecordedFrame> = Vec::with_capacity(frames.len());
    let mut carry_dt_ms: u32 = 0;
    let mut carry_shots: u8 = 0;
    for &f in frames {
        if let Some(prev) = out.last()
            && is_frozen_vehicle_duplicate(prev, &f)
        {
            carry_dt_ms = carry_dt_ms.saturating_add(f.dt_ms.max(1)).min(500);
            carry_shots = carry_shots.saturating_add(f.shots_delta);
            continue;
        }
        let mut kept = f;
        kept.dt_ms = kept.dt_ms.max(1).saturating_add(carry_dt_ms).min(500);
        kept.shots_delta = kept.shots_delta.saturating_add(carry_shots);
        carry_dt_ms = 0;
        carry_shots = 0;
        out.push(kept);
    }
    if carry_shots > 0
        && let Some(last) = out.last_mut()
    {
        last.shots_delta = last.shots_delta.saturating_add(carry_shots);
    }
    out
}

/// Exact `1.00x` wall-clock timeline resampler for [`RecordedFrame`] playback: advances
/// continuously at real elapsed `dt_ms` (never capped to 1 frame per 33 ms tick) and
/// smoothly interpolates between neighboring frames so `pos` always matches `vel * dt`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReplayTimeline {
    pub idx: usize,
    pub offset_ms: f64,
    started: bool,
}

impl ReplayTimeline {
    pub fn reset(&mut self) {
        self.idx = 0;
        self.offset_ms = 0.0;
        self.started = false;
    }

    /// Advances playback by `advance_ms` and returns `(resampled_frame, shots_delta, wrapped)`.
    ///
    /// Preserves Option B `recent_edges` from any skipped intermediate frames (cleared on loop wrap
    /// so Loop #1 edges never leak into Loop #2) and keeps `out.anim` anchored strictly to `self.idx`
    /// so monotonic `elapsed_ms` advancement never oscillates across frame boundaries.
    pub fn step(&mut self, frames: &[RecordedFrame], advance_ms: f64) -> Option<(RecordedFrame, u8, bool)> {
        if frames.is_empty() {
            return None;
        }
        if self.idx >= frames.len() {
            self.idx = 0;
            self.offset_ms = 0.0;
        }
        let mut shots: u8 = 0;
        let mut wrapped = false;
        let mut skipped_edges: Vec<(u32, ActionRecord)> = Vec::new();
        if !self.started {
            self.started = true;
            shots = frames[self.idx].shots_delta;
        } else {
            self.offset_ms += advance_ms.clamp(0.0, 250.0);
            let mut guard = 0usize;
            while guard < frames.len() {
                let next_idx = (self.idx + 1) % frames.len();
                let step_ms_u32 = frames[next_idx].dt_ms.clamp(8, 500);
                let step_ms = f64::from(step_ms_u32);
                if self.offset_ms < step_ms {
                    break;
                }
                self.offset_ms -= step_ms;
                self.idx = next_idx;
                if self.idx == 0 {
                    wrapped = true;
                    skipped_edges.clear();
                } else {
                    for (_, rec) in &mut skipped_edges {
                        rec.elapsed_ms = rec
                            .elapsed_ms
                            .saturating_add(step_ms_u32.min(u32::from(MAX_ACTION_ELAPSED_MS)) as u16)
                            .min(MAX_ACTION_ELAPSED_MS);
                    }
                    let cur_anim = frames[self.idx].anim;
                    if !cur_anim.is_empty() && cur_anim.is_well_formed() {
                        for &edge in cur_anim.edge_slice() {
                            if let Some((_, existing)) = skipped_edges.iter_mut().find(|(ep, e)| {
                                *ep == cur_anim.epoch
                                    && e.layer == edge.layer
                                    && e.instance_id == edge.instance_id
                                    && e.phase == edge.phase
                            }) {
                                existing.elapsed_ms = existing.elapsed_ms.max(edge.elapsed_ms);
                            } else {
                                skipped_edges.push((cur_anim.epoch, edge));
                            }
                        }
                    }
                }
                shots = shots.wrapping_add(frames[self.idx].shots_delta);
                guard += 1;
            }
        }
        let mut a = frames[self.idx];
        if !a.anim.is_empty() && a.anim.is_well_formed() && !skipped_edges.is_empty() {
            let mut merged = a.anim;
            for (ep, edge) in skipped_edges {
                if ep != merged.epoch || u64::from(edge.elapsed_ms) > EDGE_REDUNDANCY_MS || !edge.is_well_formed() {
                    continue;
                }
                let dup = merged
                    .edge_slice()
                    .iter()
                    .any(|e| e.layer == edge.layer && e.instance_id == edge.instance_id && e.phase == edge.phase);
                if !dup && usize::from(merged.edge_len) < MAX_RECENT_EDGES {
                    merged.edges[usize::from(merged.edge_len)] = edge;
                    merged.edge_len += 1;
                }
            }
            if merged.is_well_formed() {
                a.anim = merged;
            }
        }
        let next_idx = (self.idx + 1) % frames.len();
        let step_ms = f64::from(frames[next_idx].dt_ms.clamp(8, 500));
        let t = (self.offset_ms / step_ms).clamp(0.0, 1.0) as f32;
        if next_idx == 0 || frames.len() == 1 || t <= 1e-4 {
            return Some((a, shots, wrapped));
        }
        let b = frames[next_idx];
        let same_veh = a.in_vehicle == b.in_vehicle && a.vehicle_model == b.vehicle_model;
        if !same_veh || dist3(a.pos, b.pos) > 20.0 {
            return Some((a, shots, wrapped));
        }
        let mut out = if t < 0.5 { a } else { b };
        out.anim = a.anim;
        out.pos = mix_vec3(a.pos, b.pos, t);
        out.vel = mix_vec3(a.vel, b.vel, t);
        out.heading = mix_angle_rad(a.heading, b.heading, t);
        out.move_speed = mix_f32(a.move_speed, b.move_speed, t);
        if a.flags & pflag::AIM != 0 && b.flags & pflag::AIM != 0 {
            out.aim_at = mix_vec3(a.aim_at, b.aim_at, t);
        }
        if a.flags & pflag::ON_DECK != 0 && b.flags & pflag::ON_DECK != 0 && a.deck_vehicle_net_id == b.deck_vehicle_net_id {
            out.deck_offset = mix_vec3(a.deck_offset, b.deck_offset, t);
        }
        if a.in_vehicle && b.in_vehicle && dist3(a.vehicle_pos, b.vehicle_pos) <= 20.0 {
            out.vehicle_pos = mix_vec3(a.vehicle_pos, b.vehicle_pos, t);
            out.vehicle_vel = mix_vec3(a.vehicle_vel, b.vehicle_vel, t);
            out.vehicle_rot = [
                mix_signed_angle_rad(a.vehicle_rot[0], b.vehicle_rot[0], t),
                mix_signed_angle_rad(a.vehicle_rot[1], b.vehicle_rot[1], t),
                mix_angle_rad(a.vehicle_rot[2], b.vehicle_rot[2], t),
            ];
            out.vehicle_steer_i8 = mix_f32(f32::from(a.vehicle_steer_i8), f32::from(b.vehicle_steer_i8), t)
                .round()
                .clamp(-127.0, 127.0) as i8;
            out.vehicle_yaw_rate_mrad = mix_f32(f32::from(a.vehicle_yaw_rate_mrad), f32::from(b.vehicle_yaw_rate_mrad), t)
                .round()
                .clamp(-32_000.0, 32_000.0) as i16;
        }
        if !a.in_vehicle && !b.in_vehicle && (a.pose.active != 0 || b.pose.active != 0) {
            out.pose = RecordedPose::slerp(a.pose, b.pose, t);
        }
        Some((out, shots, wrapped))
    }
}

/// Seeds a non-zero initial animation epoch from the Bot's session `run_id`.
pub const fn seed_bot_anim_epoch(run_id: u32) -> u32 {
    let mixed = run_id ^ 0x5a3c_91d7;
    if mixed == 0 { 1 } else { mixed }
}

/// Pure, deterministic Option B animation replay projector for `TestBot`.
///
/// Guarantees coherent identity, monotonic session/loop epochs, monotonic `elapsed_ms` clock
/// progression, pause freezing/resume without stale edge replay, explicit cancellation tails
/// on `StopReplay`, strict `AnimWireSnapshot::is_well_formed()` bounds, and exact Fallback A
/// (`AnimWireSnapshot::default()`) for legacy `LCRBOT01..05` recordings without inventing data.
#[derive(Debug, Clone)]
pub struct ReplayAnimProjector {
    epoch: u32,
    prev_source_epoch: Option<u32>,
    last_active: [Option<ActionRecord>; LAYER_COUNT],
    last_emitted: Option<AnimWireSnapshot>,
    paused_frozen: Option<AnimWireSnapshot>,
    paused_at_idx: Option<usize>,
    cancel_tail: Option<(AnimWireSnapshot, u8)>,
    was_downed: bool,
}

impl ReplayAnimProjector {
    pub fn new(seed_epoch: u32) -> Self {
        Self {
            epoch: seed_epoch.max(1),
            prev_source_epoch: None,
            last_active: [None; LAYER_COUNT],
            last_emitted: None,
            paused_frozen: None,
            paused_at_idx: None,
            cancel_tail: None,
            was_downed: false,
        }
    }

    pub const fn epoch(&self) -> u32 {
        self.epoch
    }

    pub fn bump_epoch(&mut self) -> u32 {
        self.epoch = self.epoch.wrapping_add(1).max(1);
        self.prev_source_epoch = None;
        self.last_active = [None; LAYER_COUNT];
        self.last_emitted = None;
        self.paused_frozen = None;
        self.paused_at_idx = None;
        self.cancel_tail = None;
        self.epoch
    }

    /// Starts a fresh replay loop with a guaranteed new epoch so receivers reset cleanly.
    pub fn start_replay(&mut self) {
        self.was_downed = false;
        let _ = self.bump_epoch();
    }

    /// Stops replay and arms a brief bounded `ActionPhase::Cancelled` tail for any active layers
    /// on the current replay epoch so receivers cancel scenarios/clipsets/melee/reloads immediately.
    pub fn stop_replay(&mut self) {
        let mut cancel = AnimWireSnapshot {
            epoch: self.epoch,
            flags: 0,
            active_len: 0,
            edge_len: 0,
            active: [ActionRecord::default(); LAYER_COUNT],
            edges: [ActionRecord::default(); MAX_RECENT_EDGES],
        };
        let order = [
            AnimLayer::FullBodyAction,
            AnimLayer::UpperBodyAction,
            AnimLayer::StanceModifier,
            AnimLayer::BaseLocomotion,
        ];
        for layer in order {
            if let Some(prev) = self.last_active[layer.index()]
                && usize::from(cancel.edge_len) < MAX_RECENT_EDGES
            {
                let mut rec = prev;
                rec.phase = ActionPhase::Cancelled;
                rec.flags &= !(anim_flag::PAUSED_FROZEN | anim_flag::FROM_SNAPSHOT);
                if rec.is_well_formed() {
                    cancel.edges[usize::from(cancel.edge_len)] = rec;
                    cancel.edge_len += 1;
                }
            }
        }
        self.prev_source_epoch = None;
        self.last_active = [None; LAYER_COUNT];
        self.last_emitted = None;
        self.paused_frozen = None;
        self.paused_at_idx = None;
        self.was_downed = false;
        if cancel.edge_len > 0 && cancel.is_well_formed() {
            self.cancel_tail = Some((cancel, STOP_REPLAY_CANCEL_TICKS));
        } else {
            self.cancel_tail = None;
        }
    }

    /// Emits the next tick of the `StopReplay` explicit cancellation tail, or `None` once done.
    pub fn step_stop_tail(&mut self) -> Option<AnimWireSnapshot> {
        let (snap, left) = self.cancel_tail?;
        if left <= 1 {
            self.cancel_tail = None;
        } else {
            self.cancel_tail = Some((snap, left - 1));
        }
        Some(snap)
    }

    /// Projects one replayed [`RecordedFrame`] into a coherent, validated [`AnimWireSnapshot`].
    #[allow(clippy::too_many_arguments)]
    pub fn project_replay(
        &mut self,
        frame: &RecordedFrame,
        frame_idx: usize,
        offset_ms: f64,
        wrapped: bool,
        bot_flags: u16,
        bot_in_vehicle: bool,
        bot_paused: bool,
        bot_downed: bool,
    ) -> AnimWireSnapshot {
        self.cancel_tail = None;
        if bot_downed {
            self.was_downed = true;
            self.last_active = [None; LAYER_COUNT];
            self.last_emitted = None;
            self.paused_frozen = None;
            self.paused_at_idx = None;
            return AnimWireSnapshot::default();
        }
        if self.was_downed {
            self.was_downed = false;
            let _ = self.bump_epoch();
        }
        if bot_paused {
            self.paused_at_idx = Some(frame_idx);
            if let Some(frozen) = self.paused_frozen {
                return frozen;
            }
            let base = self.last_emitted.or_else(|| {
                (!frame.anim.is_empty() && frame.anim.is_well_formed()).then(|| {
                    let mut s = frame.anim;
                    s.epoch = self.epoch;
                    s
                })
            });
            let frozen = base.map(|s| s.freeze_for_pause()).unwrap_or_default();
            if !frozen.is_empty() && frozen.is_well_formed() {
                self.paused_frozen = Some(frozen);
                return frozen;
            }
            return AnimWireSnapshot::default();
        }

        let suppress_pre_pause_edges = self.paused_at_idx == Some(frame_idx);
        if self.paused_frozen.is_some() {
            self.paused_frozen = None;
        }
        if !suppress_pre_pause_edges {
            self.paused_at_idx = None;
        }

        // Legacy LCRBOT01..05 or empty frames: strict Fallback A, never invent Option B data!
        if frame.anim.is_empty() || !frame.anim.is_well_formed() {
            self.prev_source_epoch = None;
            self.last_active = [None; LAYER_COUNT];
            self.last_emitted = None;
            return AnimWireSnapshot::default();
        }

        let source_epoch_changed = self.prev_source_epoch.is_some_and(|prev| prev != frame.anim.epoch);
        if wrapped || source_epoch_changed {
            self.epoch = self.epoch.wrapping_add(1).max(1);
            self.last_active = [None; LAYER_COUNT];
        }
        self.prev_source_epoch = Some(frame.anim.epoch);

        let extra_ms = offset_ms.clamp(0.0, 500.0).round() as u16;
        let allow_record = |rec: &ActionRecord| -> bool {
            match rec.kind {
                ActionKind::Downed | ActionKind::Ragdoll => false,
                ActionKind::OnDeck => bot_flags & pflag::ON_DECK != 0,
                ActionKind::VehicleSeat => bot_in_vehicle,
                _ => true,
            }
        };

        let mut out = AnimWireSnapshot {
            epoch: self.epoch,
            flags: frame.anim.flags & snap_flag::KNOWN & !(snap_flag::PAUSED | snap_flag::INITIAL_SNAPSHOT),
            active_len: 0,
            edge_len: 0,
            active: [ActionRecord::default(); LAYER_COUNT],
            edges: [ActionRecord::default(); MAX_RECENT_EDGES],
        };

        let mut next_active = [None; LAYER_COUNT];
        for &src in frame.anim.active_slice() {
            if !allow_record(&src) || src.phase != ActionPhase::Active {
                continue;
            }
            let mut rec = src;
            rec.flags &= !(anim_flag::PAUSED_FROZEN | anim_flag::FROM_SNAPSHOT);
            let mut elapsed = rec.elapsed_ms.saturating_add(extra_ms).min(MAX_ACTION_ELAPSED_MS);
            if let Some(prev) = self.last_active[rec.layer.index()]
                && prev.kind == rec.kind
                && prev.instance_id == rec.instance_id
            {
                elapsed = elapsed.max(prev.elapsed_ms);
            }
            rec.elapsed_ms = elapsed;
            if rec.is_well_formed() && usize::from(out.active_len) < LAYER_COUNT {
                next_active[rec.layer.index()] = Some(rec);
                out.active[usize::from(out.active_len)] = rec;
                out.active_len += 1;
            }
        }

        if !suppress_pre_pause_edges {
            for &src in frame.anim.edge_slice() {
                if !allow_record(&src) {
                    continue;
                }
                if wrapped && src.elapsed_ms > 100 {
                    continue;
                }
                let mut edge = src;
                edge.flags &= !(anim_flag::PAUSED_FROZEN | anim_flag::FROM_SNAPSHOT);
                edge.elapsed_ms = edge.elapsed_ms.saturating_add(extra_ms).min(MAX_ACTION_ELAPSED_MS);
                if u64::from(edge.elapsed_ms) > EDGE_REDUNDANCY_MS || !edge.is_well_formed() {
                    continue;
                }
                let dup = out
                    .edge_slice()
                    .iter()
                    .any(|e| e.layer == edge.layer && e.instance_id == edge.instance_id && e.phase == edge.phase);
                if !dup && usize::from(out.edge_len) < MAX_RECENT_EDGES {
                    out.edges[usize::from(out.edge_len)] = edge;
                    out.edge_len += 1;
                }
            }
        }

        self.last_active = next_active;
        if out.is_well_formed() {
            self.last_emitted = Some(out);
            out
        } else {
            self.last_emitted = None;
            AnimWireSnapshot::default()
        }
    }
}

pub fn save_recording(path: &Path, frames: &[RecordedFrame]) -> Result<(), String> {
    if frames.len() > MAX_RECORDING_FRAMES {
        return Err(format!("recording exceeds maximum frame limit ({MAX_RECORDING_FRAMES})"));
    }
    if frames.iter().any(|f| !f.anim.is_empty() && f.anim.is_well_formed()) {
        let mut bytes = Vec::with_capacity(12 + frames.len() * (RecordedFrame::WIRE_BYTES_V5 + 16));
        bytes.extend_from_slice(RECORDING_MAGIC_V6);
        bytes.extend_from_slice(&(frames.len() as u32).to_le_bytes());
        for f in frames {
            f.encode_v6(&mut bytes);
        }
        return fs::write(path, bytes).map_err(|e| format!("failed to save recording: {e}"));
    }
    if frames.iter().any(|f| !f.tasks.is_empty()) {
        let mut bytes = Vec::with_capacity(12 + frames.len() * RecordedFrame::WIRE_BYTES_V5);
        bytes.extend_from_slice(RECORDING_MAGIC_V5);
        bytes.extend_from_slice(&(frames.len() as u32).to_le_bytes());
        for f in frames {
            f.encode_v5(&mut bytes);
        }
        return fs::write(path, bytes).map_err(|e| format!("failed to save recording: {e}"));
    }
    let has_pose = frames.iter().any(|f| f.pose.active != 0);
    if has_pose {
        let mut bytes = Vec::with_capacity(12 + frames.len() * RecordedFrame::WIRE_BYTES_V3);
        bytes.extend_from_slice(RECORDING_MAGIC_V3);
        bytes.extend_from_slice(&(frames.len() as u32).to_le_bytes());
        for f in frames {
            f.encode_v3(&mut bytes);
        }
        return fs::write(path, bytes).map_err(|e| format!("failed to save recording: {e}"));
    }
    let mut bytes = Vec::with_capacity(12 + frames.len() * RecordedFrame::WIRE_BYTES);
    bytes.extend_from_slice(RECORDING_MAGIC_V2);
    bytes.extend_from_slice(&(frames.len() as u32).to_le_bytes());
    for f in frames {
        f.encode(&mut bytes);
    }
    fs::write(path, bytes).map_err(|e| format!("failed to save recording: {e}"))
}

/// Reads a recording: `LCRBOT06` (with strictly validated Option B layered animation snapshots),
/// `LCRBOT05` (with native task signatures), retired `LCRBOT04` (trailing per-frame bytes skipped),
/// `LCRBOT03` (with universal skeletal pose), `LCRBOT02` (full fidelity), or legacy `LCRBOT01`.
///
/// Legacy `LCRBOT01..05` frames ALWAYS decode with empty `anim` (`AnimWireSnapshot::default()`);
/// Option B data is never invented for older recordings.
pub fn load_recording(path: &Path) -> Result<Vec<RecordedFrame>, String> {
    let bytes = fs::read(path).map_err(|e| format!("failed to read recording: {e}"))?;
    if bytes.len() < 12 {
        return Err("invalid recording file".into());
    }
    let count = u32::from_le_bytes(bytes[8..12].try_into().unwrap_or([0; 4])) as usize;
    if &bytes[0..8] == RECORDING_MAGIC_V6 {
        if count == 0 || count > MAX_RECORDING_FRAMES {
            return Err("invalid LCRBOT06 frame count".into());
        }
        let mut out = Vec::with_capacity(count.min(4_096));
        let mut off = 12usize;
        for idx in 0..count {
            let (frame, used) = RecordedFrame::decode_v6(&bytes[off..])
                .ok_or_else(|| format!("malformed or truncated LCRBOT06 frame #{idx}"))?;
            out.push(frame);
            off += used;
        }
        if off != bytes.len() {
            return Err("unexpected trailing bytes in LCRBOT06 recording".into());
        }
        return Ok(out);
    }
    let payload = bytes.len() - 12;
    type Decode = fn(&[u8]) -> Option<RecordedFrame>;
    let (frame_bytes, decode): (usize, Decode) = match &bytes[0..8] {
        m if m == RECORDING_MAGIC_V5 => (RecordedFrame::WIRE_BYTES_V5, RecordedFrame::decode_v5),
        m if m == RECORDING_MAGIC_V4_RETIRED => (RecordedFrame::WIRE_BYTES_V4_RETIRED, RecordedFrame::decode_v4_retired),
        m if m == RECORDING_MAGIC_V3 => {
            let stride = if count > 0 && payload == count.saturating_mul(RecordedFrame::WIRE_BYTES_V3_LEGACY) {
                RecordedFrame::WIRE_BYTES_V3_LEGACY
            } else {
                RecordedFrame::WIRE_BYTES_V3
            };
            (stride, RecordedFrame::decode_v3)
        }
        m if m == RECORDING_MAGIC_V2 => (RecordedFrame::WIRE_BYTES, RecordedFrame::decode),
        m if m == RECORDING_MAGIC_V1 => (RecordedFrame::WIRE_BYTES_V1, RecordedFrame::decode_v1),
        _ => return Err("invalid recording file".into()),
    };
    let mut out = Vec::with_capacity(count.min(MAX_RECORDING_FRAMES));
    let mut off = 12;
    for _ in 0..count {
        if off + frame_bytes > bytes.len() {
            break;
        }
        if let Some(frame) = decode(&bytes[off..off + frame_bytes]) {
            out.push(frame);
        }
        off += frame_bytes;
    }
    if out.is_empty() {
        return Err("recording has no frames".into());
    }
    Ok(out)
}

/// Parses one raw 8-byte Linux `/dev/input/jsN` event (`struct js_event`) into `GamepadState`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn apply_linux_js_event(raw: [u8; 8], gp: &mut GamepadState) {
    let value = i16::from_le_bytes([raw[4], raw[5]]);
    let is_init = raw[6] & 0x80 != 0;
    let ev_type = raw[6] & 0x7f; // mask JS_EVENT_INIT (0x80)
    let number = raw[7];
    let norm = |v: i16| {
        let f = (f32::from(v) / 32767.0).clamp(-1.0, 1.0);
        if f.abs() < 0.16 { 0.0 } else { f }
    };
    let norm_trigger = |v: i16| {
        let f = ((f32::from(v) + 32767.0) / 65534.0).clamp(0.0, 1.0);
        if f < 0.08 { 0.0 } else { f }
    };
    match ev_type {
        // JS_EVENT_BUTTON = 1
        1 => {
            let pressed = value != 0;
            match number {
                0 if pressed && !is_init => gp.jump_edge = true,    // A / Cross
                1 if pressed && !is_init => gp.crouch_edge = true,  // B / Circle
                2 if pressed && !is_init => gp.attack_edge = true,  // X / Square
                3 => {
                    if pressed && !is_init {
                        gp.vehicle_edge = true;
                    }
                    gp.y_held = pressed;
                } // Y / Triangle
                4 => {
                    gp.lb_held = pressed;
                    gp.sprint = pressed;
                } // LB / L1
                5 => gp.rb_held = pressed, // RB / R1
                6 => gp.select_held = pressed, // Back / Select / Share
                _ => {}
            }
        }
        // JS_EVENT_AXIS = 2
        2 => match number {
            0 => gp.move_x = norm(value),
            1 => gp.move_y = -norm(value), // stick up is negative in Linux joydev
            2 => gp.lt = norm_trigger(value),
            3 => gp.look_x = -norm(value),
            4 => gp.look_y = -norm(value), // stick up is negative in Linux joydev
            5 => gp.rt = norm_trigger(value),
            6 => gp.dpad_x = (f32::from(value) / 32767.0).clamp(-1.0, 1.0).round(),
            _ => {}
        },
        _ => {}
    }
}

/// Clears `mute_local_input` in an existing IPC file (best-effort safety guard).
pub fn clear_ipc_input_mute(ipc_path: &Path) {
    if let Ok(ipc) = Ipc::open_existing(ipc_path) {
        ipc.set_mute_local_input(false);
    }
}

struct SharedControl {
    kb: BotKeyboardInput,
    actions: VecDeque<BotAction>,
    status: BotStatus,
}

/// Handle owned by `LauncherApp` to run and control the built-in Test Bot.
pub struct BotController {
    shared: Arc<Mutex<SharedControl>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    recording_path: PathBuf,
    ipc_path: Option<PathBuf>,
}

impl BotController {
    pub fn new(launcher_dir: &Path) -> BotController {
        let recording_path = launcher_dir.join("bot-recording.bin");
        let existing = load_recording(&recording_path).unwrap_or_default();
        let existing_frames = existing.len();
        let existing_anim_frames = existing.iter().filter(|f| !f.anim.is_empty()).count();
        let status = BotStatus {
            recorded_frames: existing_frames,
            recorded_anim_frames: existing_anim_frames,
            ..Default::default()
        };
        BotController {
            shared: Arc::new(Mutex::new(SharedControl {
                kb: BotKeyboardInput::default(),
                actions: VecDeque::new(),
                status,
            })),
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
            recording_path,
            ipc_path: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.worker.is_some()
    }

    pub fn status(&self) -> BotStatus {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).status.clone()
    }

    pub fn set_keyboard(&self, kb: BotKeyboardInput) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).kb = kb;
    }

    pub fn send_action(&self, action: BotAction) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).actions.push_back(action);
    }

    pub fn start(&mut self, server_addr: String, secret: String, name: String, ipc_path: PathBuf) -> Result<(), String> {
        self.stop();
        let addr: SocketAddr = server_addr
            .to_socket_addrs()
            .map_err(|e| format!("cannot resolve {server_addr}: {e}"))?
            .next()
            .ok_or_else(|| format!("no address for {server_addr}"))?;
        let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("udp bind failed: {e}"))?;
        sock.set_nonblocking(true).map_err(|e| format!("nonblocking failed: {e}"))?;

        self.ipc_path = Some(ipc_path.clone());
        self.stop.store(false, Ordering::Relaxed);
        {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            g.actions.clear();
            g.status.running = true;
            g.status.connected = false;
            g.status.gamepad_target = GamepadTarget::Player;
            g.status.last_event = format!("Connecting to {addr}...");
        }
        let shared = Arc::clone(&self.shared);
        let stop = Arc::clone(&self.stop);
        let rec_path = self.recording_path.clone();
        let handle = thread::Builder::new()
            .name("coop-test-bot".into())
            .spawn(move || run_bot_loop(sock, addr, secret, name, rec_path, ipc_path, shared, stop))
            .map_err(|e| format!("failed to spawn bot thread: {e}"))?;
        self.worker = Some(handle);
        Ok(())
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        if let Some(p) = &self.ipc_path {
            clear_ipc_input_mute(p);
        }
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.status.running = false;
        g.status.connected = false;
        g.status.recording = false;
        g.status.replaying = false;
        g.status.replay_anim_v2_active = false;
        g.status.in_vehicle = false;
        g.status.vehicle_net_id = 0;
        g.status.vehicle_owned = false;
        g.status.on_deck = false;
        g.status.deck_vehicle_net_id = 0;
        g.status.deck_is_boat = false;
        g.status.deck_offset = [0.0; 3];
        g.status.following = false;
        g.status.drive_mode = DriveMode::Manual;
        g.status.auto_demo = false;
        g.status.recording = false;
        g.status.replaying = false;
        g.status.speed_ms = 0.0;
        g.status.gamepad_target = GamepadTarget::Player;
        g.status.last_event = "Stopped".into();
    }
}

impl Drop for BotController {
    fn drop(&mut self) {
        self.stop();
    }
}

struct LinuxGamepadReader {
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<GamepadState>>,
    connected: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LinuxGamepadReader {
    fn start(index: u8) -> LinuxGamepadReader {
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(GamepadState::default()));
        let connected = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let state_t = Arc::clone(&state);
        let conn_t = Arc::clone(&connected);
        let handle = thread::Builder::new()
            .name(format!("bot-js{index}"))
            .spawn(move || {
                #[cfg(target_os = "linux")]
                {
                    let dev = format!("/dev/input/js{index}");
                    while !stop_t.load(Ordering::Relaxed) {
                        match File::open(&dev) {
                            Ok(mut f) => {
                                conn_t.store(true, Ordering::Relaxed);
                                let mut buf = [0u8; 8];
                                while !stop_t.load(Ordering::Relaxed) {
                                    match f.read_exact(&mut buf) {
                                        Ok(()) => {
                                            let mut g = state_t.lock().unwrap_or_else(|e| e.into_inner());
                                            apply_linux_js_event(buf, &mut g);
                                        }
                                        Err(_) => break,
                                    }
                                }
                                conn_t.store(false, Ordering::Relaxed);
                            }
                            Err(_) => {
                                conn_t.store(false, Ordering::Relaxed);
                                thread::sleep(Duration::from_millis(500));
                            }
                        }
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (index, stop_t, state_t, conn_t);
                }
            })
            .ok();
        LinuxGamepadReader { stop, state, connected, handle }
    }

    fn take_state(&self) -> (bool, GamepadState) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let snap = *g;
        g.crouch_edge = false;
        g.jump_edge = false;
        g.attack_edge = false;
        g.vehicle_edge = false;
        (self.connected.load(Ordering::Relaxed), snap)
    }
}

impl Drop for LinuxGamepadReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Do not block forever on a blocking read if no gamepad event arrives; thread exits on next event or process exit.
        let _ = self.handle.take();
    }
}

/// Outbound packet queue supporting optional artificial latency simulation.
struct OutboundQueue {
    delay_ms: u16,
    queued: VecDeque<(Instant, Vec<u8>)>,
}

impl OutboundQueue {
    fn new() -> OutboundQueue {
        OutboundQueue { delay_ms: 0, queued: VecDeque::new() }
    }

    fn push(&mut self, now: Instant, bytes: Vec<u8>) {
        let due = now + Duration::from_millis(u64::from(self.delay_ms));
        self.queued.push_back((due, bytes));
    }

    fn flush(&mut self, now: Instant, sock: &UdpSocket, addr: SocketAddr) {
        while let Some((due, _)) = self.queued.front() {
            if *due > now {
                break;
            }
            if let Some((_, bytes)) = self.queued.pop_front() {
                let _ = sock.send_to(&bytes, addr);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct KnownVehicle {
    pub owner_id: u8,
    pub model: u64,
    pub kind: VehicleKind,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub rot: [f32; 3],
    pub flags: u16,
    /// Quantized front-wheel steering from the newest state (`-127..=127`, positive = left).
    pub steer_i8: i8,
    /// Angular yaw rate from the newest state (milliradians/second).
    pub yaw_rate_mrad: i16,
}

/// How replay acquires its vehicle for a recorded `in_vehicle` frame without
/// stacking duplicate vehicles across repeated replays or loop wraps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayVehiclePlan {
    /// Keep reusing the existing bot-owned replay vehicle (`net_id`).
    Reuse(u32),
    /// Despawn stale replay vehicle `net_id` first, then register a fresh one.
    DespawnAndSpawn(u32),
    /// Register a fresh replay vehicle (nothing stale to despawn).
    SpawnNew,
}

/// Returns the replay vehicle `net_id` to despawn when starting/stopping a replay or
/// shutting down, or `None` if there is no bot-owned replay vehicle safe to remove
/// (never despawns a vehicle the real player is currently sitting inside).
pub fn replay_vehicle_to_despawn(
    replay_veh_id: u32,
    bot_player_id: u8,
    vehicles: &BTreeMap<u32, KnownVehicle>,
    real_player: Option<&PlayerState>,
) -> Option<u32> {
    if replay_veh_id == 0 {
        return None;
    }
    let v = vehicles.get(&replay_veh_id)?;
    if v.owner_id != bot_player_id {
        return None;
    }
    let real_inside = real_player.is_some_and(|rp| rp.has(pflag::IN_VEHICLE) && rp.vehicle_net_id == replay_veh_id);
    if real_inside {
        return None;
    }
    Some(replay_veh_id)
}

/// Decides whether replay can reuse `replay_veh_id` or must despawn it and register
/// a fresh one for `(want_model, want_kind)`.
pub fn plan_replay_vehicle(
    replay_veh_id: u32,
    want_model: u64,
    want_kind: VehicleKind,
    bot_player_id: u8,
    vehicles: &BTreeMap<u32, KnownVehicle>,
    real_player: Option<&PlayerState>,
) -> ReplayVehiclePlan {
    if replay_veh_id != 0
        && let Some(v) = vehicles.get(&replay_veh_id)
        && v.owner_id == bot_player_id
    {
        if v.model == want_model && v.kind == want_kind {
            return ReplayVehiclePlan::Reuse(replay_veh_id);
        }
        if let Some(old_id) = replay_vehicle_to_despawn(replay_veh_id, bot_player_id, vehicles, real_player) {
            return ReplayVehiclePlan::DespawnAndSpawn(old_id);
        }
    }
    ReplayVehiclePlan::SpawnNew
}

/// Active state while the Test Bot stands on foot atop a shared boat or vehicle deck (`pflag::ON_DECK`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeckRideState {
    pub vehicle_net_id: u32,
    pub is_boat: bool,
    /// Vehicle-local `[right, forward, up]` offset in metres.
    pub deck_offset: [f32; 3],
    /// Manual facing offset relative to `veh.rot[2]` in radians (`0.0` = aligned with bow/front).
    pub heading_offset: f32,
}

impl DeckRideState {
    pub fn new(vehicle_net_id: u32, kind: VehicleKind) -> DeckRideState {
        DeckRideState {
            vehicle_net_id,
            is_boat: kind == VehicleKind::Boat,
            deck_offset: DEFAULT_DECK_OFFSET,
            heading_offset: 0.0,
        }
    }

    /// Advances optional WASD/gamepad deck micro-walking (clamped within `[-1.5..1.5, -4.5..2.5]`)
    /// and transforms `(veh.pos, veh.rot[2], deck_offset)` into world `(pos, vel, heading, local_walk_speed)`.
    pub fn step(
        &mut self,
        veh: &KnownVehicle,
        forward_in: f32,
        strafe_in: f32,
        turn_in: f32,
        dt: f32,
    ) -> ([f32; 3], [f32; 3], f32, f32) {
        self.is_boat = veh.kind == VehicleKind::Boat;
        let mut walk_speed = 0.0;
        if dt > 0.0 && (forward_in.abs() > 0.05 || strafe_in.abs() > 0.05) {
            let mag = forward_in.hypot(strafe_in).max(1.0);
            let df = (forward_in / mag) * DECK_WALK_SPEED_MS;
            let dr = (strafe_in / mag) * DECK_WALK_SPEED_MS;
            let prev = self.deck_offset;
            self.deck_offset[0] = (self.deck_offset[0] + dr * dt).clamp(-DECK_RIGHT_LIMIT_M, DECK_RIGHT_LIMIT_M);
            self.deck_offset[1] = (self.deck_offset[1] + df * dt).clamp(DECK_FWD_MIN_M, DECK_FWD_MAX_M);
            walk_speed = (self.deck_offset[0] - prev[0]).hypot(self.deck_offset[1] - prev[1]) / dt.max(1e-4);
            if turn_in.abs() <= 0.05 {
                let want_off = (-strafe_in).atan2(forward_in).rem_euclid(std::f32::consts::TAU);
                let diff = angle_diff(self.heading_offset, want_off);
                self.heading_offset = (self.heading_offset + diff * (dt * 8.0).min(1.0)).rem_euclid(std::f32::consts::TAU);
            }
        }
        if dt > 0.0 && turn_in.abs() > 0.05 {
            self.heading_offset = (self.heading_offset + turn_in * TURN_RATE_RAD_S * dt).rem_euclid(std::f32::consts::TAU);
        }
        let world_pos = deck_local_to_world(veh.pos, veh.rot[2], self.deck_offset);
        let world_heading = (veh.rot[2] + self.heading_offset).rem_euclid(std::f32::consts::TAU);
        (world_pos, veh.vel, world_heading, walk_speed)
    }

    /// Publishes standing-on-deck wire fields (`pflag::ON_DECK`, `!pflag::IN_VEHICLE`, `DECK_SEAT`, `deck_offset`).
    pub fn apply_to_player_state(&self, ps: &mut PlayerState) {
        ps.flags = (ps.flags | pflag::ON_DECK) & !pflag::IN_VEHICLE;
        ps.vehicle_net_id = self.vehicle_net_id;
        ps.seat = DECK_SEAT;
        ps.deck_offset = self.deck_offset;
    }

    /// Returns `true` when `action` must cleanly exit `Stand on My Boat Deck` mode.
    pub fn should_exit_on_action(action: &BotAction) -> bool {
        matches!(
            action,
            BotAction::StepOffDeck
                | BotAction::TeleportBeside
                | BotAction::PlaceBesideCopyFacing
                | BotAction::SetFollow(_)
                | BotAction::DriveToMe
                | BotAction::RideWithMe
                | BotAction::SpawnVehicle
                | BotAction::ExitVehicle
                | BotAction::DespawnVehicle
                | BotAction::SetAutoDemo(true)
                | BotAction::StartReplay
        )
    }
}

/// Returns a point `right_m` metres to the right of `pos` relative to `heading`
/// (`right = [cos(h), sin(h)]`), keeping the same elevation so two characters stand
/// side-by-side facing the exact same fence or wall.
pub fn side_by_side_point(pos: [f32; 3], heading: f32, right_m: f32) -> [f32; 3] {
    let (sh, ch) = heading.sin_cos();
    [pos[0] + right_m * ch, pos[1] + right_m * sh, pos[2]]
}

/// Converts a vehicle-local `[right, forward, up]` offset into world coordinates using RAGE's
/// heading convention (`forward = [-sin(h), cos(h)]`, `right = [cos(h), sin(h)]`).
pub fn deck_local_to_world(veh_pos: [f32; 3], veh_heading: f32, local_offset: [f32; 3]) -> [f32; 3] {
    let (sh, ch) = veh_heading.sin_cos();
    [
        veh_pos[0] + local_offset[0] * ch - local_offset[1] * sh,
        veh_pos[1] + local_offset[0] * sh + local_offset[1] * ch,
        veh_pos[2] + local_offset[2],
    ]
}

/// Selects the target shared vehicle for `Stand on My Boat Deck`:
/// 1. The shared vehicle the local human player is currently riding/driving (`vehicle_net_id != 0`),
/// 2. Else the nearest shared [`VehicleKind::Boat`],
/// 3. Else any nearest active shared vehicle within `120 m` of the human player.
pub fn select_deck_target_vehicle(
    vehicles: &BTreeMap<u32, KnownVehicle>,
    real_player: Option<&PlayerState>,
    fallback_pos: [f32; 3],
) -> Option<(u32, VehicleKind)> {
    if let Some(rp) = real_player
        && rp.vehicle_net_id != 0
        && let Some(v) = vehicles.get(&rp.vehicle_net_id)
        && v.kind != VehicleKind::Bike
    {
        return Some((rp.vehicle_net_id, v.kind));
    }
    let anchor = real_player.map_or(fallback_pos, |rp| rp.pos);
    let dist_sq = |p: [f32; 3]| {
        let dx = p[0] - anchor[0];
        let dy = p[1] - anchor[1];
        let dz = p[2] - anchor[2];
        dx * dx + dy * dy + dz * dz
    };
    if let Some((&nid, v)) = vehicles
        .iter()
        .filter(|(_, v)| v.kind == VehicleKind::Boat)
        .min_by(|(_, a), (_, b)| dist_sq(a.pos).total_cmp(&dist_sq(b.pos)))
    {
        return Some((nid, v.kind));
    }
    let max_d2 = DECK_SEARCH_RADIUS_M * DECK_SEARCH_RADIUS_M;
    vehicles
        .iter()
        .filter(|(_, v)| v.kind != VehicleKind::Bike && dist_sq(v.pos) <= max_d2)
        .min_by(|(_, a), (_, b)| dist_sq(a.pos).total_cmp(&dist_sq(b.pos)))
        .map(|(&nid, v)| (nid, v.kind))
}

#[allow(clippy::too_many_arguments)]
fn run_bot_loop(
    sock: UdpSocket,
    addr: SocketAddr,
    secret: String,
    name: String,
    rec_path: PathBuf,
    ipc_path: PathBuf,
    shared: Arc<Mutex<SharedControl>>,
    stop: Arc<AtomicBool>,
) {
    let key = Key::from_secret(&secret);
    let run_id = new_run();
    let mut wire_seq: u32 = 1;
    let mut replay_guard = ReplayGuard::default();
    let mut reliable = ReliableChannel::new();
    let mut outq = OutboundQueue::new();
    let mut ipc_handle: Option<Ipc> = Ipc::open_existing(&ipc_path).ok();

    let start_instant = Instant::now();
    let mut last_hello = Instant::now() - Duration::from_secs(5);
    let mut last_ping = Instant::now();
    let mut last_tick = Instant::now();
    let mut state_seq: u32 = 1;
    let mut veh_seq: u32 = 1;

    let mut player_id: u8 = 0;
    let mut role = Protagonist::Secondary;
    let mut connected = false;
    let mut rtt_ms: Option<u32> = None;

    // Bot kinematic state
    let mut pos = [0.0f32; 3];
    let mut vel = [0.0f32; 3];
    let mut heading: f32 = 0.0;
    let mut bot_cam_ref_heading: Option<f32> = None;
    let mut car_kin = VehicleKinematics::default();
    let mut crouching = false;
    let mut climb = BotClimbAction::default();
    let mut smoking = false;
    let mut paused = false;
    let mut downed = false;
    let mut jump_until: Option<Instant> = None;
    let mut weapon_until: Option<Instant> = None;
    let mut shots: u8 = 0;
    // Hands, choreographed attacks and the gamepad's held/edge buttons.
    let mut bot_weapon = BotWeapon::Unarmed;
    let mut custom_model_key: u64 = 0;
    let mut combat = BotCombatAction::Idle;
    let mut y_button = HoldButton::default();
    let mut prev_rt: f32 = 0.0;
    let mut prev_dpad_x: f32 = 0.0;
    let mut prev_rb = false;
    let mut aim_since_ms: Option<u64> = None;
    let mut cam_orbit: (f32, f32) = (0.0, 0.0);
    let mut last_parked_ms: u64 = 0;
    let mut following = false;
    let mut drive_mode = DriveMode::Manual;
    let mut pending_drive_to_me = false;
    let mut cruise_speed_ms: f32 = CAR_CRUISE_DEFAULT_MS;
    let mut circle_center = [0.0f32; 3];
    let mut circle_angle: f32 = 0.0;
    let mut auto_demo = false;
    let mut demo_elapsed_s: f32 = 0.0;
    let mut demo_stage: u8 = 0;
    let mut wanted_level: u8 = 0;
    let mut wanted_epoch: u16 = 0;
    let mut revive_state = ReviveKind::Alive;
    let mut revive_pct: u8 = 0;

    // Shared vehicle state
    let mut vehicles: BTreeMap<u32, KnownVehicle> = BTreeMap::new();
    let mut bot_veh_id: u32 = 0;
    let mut bot_seat: i8 = DRIVER_SEAT;
    let mut driver_claim = DriverClaim::default();
    let mut deck_ride: Option<DeckRideState> = None;
    let mut pending_reg_tag: Option<u32> = None;
    let mut pending_deck_on_spawn = false;
    let mut next_reg_tag: u32 = 1;
    let mut last_real_veh_model: u64 = DEFAULT_BOT_VEHICLE_MODEL;
    let mut last_real_veh_kind = VehicleKind::Ground;

    // Real player tracking (first non-bot player observed)
    let mut real_player_id: u8 = 0;
    let mut real_player: Option<PlayerState> = None;
    let mut last_real_pose = RecordedPose::default();
    let mut pose_seq: u32 = 1;
    let mut real_teleported_once = false;

    // Recording / Replay
    let mut recording = false;
    let mut rec_source_player_id: Option<u8> = None;
    let mut recorded: Vec<RecordedFrame> = load_recording(&rec_path).map(|f| clean_replay_frames(&f)).unwrap_or_default();
    let mut rec_last_at: Option<Instant> = None;
    let mut rec_last_ps_time_ms: Option<u32> = None;
    let mut rec_skipped_dt_ms: u32 = 0;
    let mut rec_skipped_shots: u8 = 0;
    let mut pending_rec: Option<(PlayerState, u8, Instant)> = None;
    let mut veh_time_ms: BTreeMap<u32, u32> = BTreeMap::new();
    let mut replaying = false;
    let mut replay_timeline = ReplayTimeline::default();
    // The frame being replayed now (its weapon, aim, scenario/melee hash, deck, vehicle state, Option B anim).
    let mut replay_frame: Option<RecordedFrame> = None;
    let mut replay_wrapped = false;
    let mut replay_veh_id: u32 = 0;
    let mut pending_replay_spawn = false;
    let mut rec_last_shots: Option<u8> = None;
    // Option B animation state: coherent ReplayAnimProjector + live TestBot SenderAnimTracker.
    let mut replay_anim = ReplayAnimProjector::new(seed_bot_anim_epoch(run_id));
    let mut live_anim_tracker = SenderAnimTracker::new(replay_anim.epoch());
    let mut live_anim_needs_epoch_bump = false;
    let mut prev_live_shots: Option<u8> = None;
    let mut prev_live_smoking = false;
    let mut last_sent_anim_v2 = false;

    // Exclusive 1-gamepad isolation (`/dev/input/js0` default on Linux, target defaults to Player)
    let mut gamepad_index: Option<u8> = if cfg!(target_os = "linux") { Some(0) } else { None };
    let mut gamepad_reader: Option<LinuxGamepadReader> = gamepad_index.map(LinuxGamepadReader::start);
    let mut gamepad_router = GamepadRouter::default();

    // Phase 4: Simulated Open-World bubble for solo 1-window testing
    let mut sim_open_world = false;
    let mut sim_world = SimWorldBubble::new();
    let mut last_sim_world = Instant::now();
    let mut sim_pop_seq: u16 = 1;
    let mut sim_pop_epoch: u32 = 0;
    let mut sim_pop_hits: u32 = 0;

    let mut last_event = format!("Connecting to {addr}...");
    let mut recv_buf = [0u8; 2048];

    let send_unrel = |sender: u8, msg: &UnreliableMsg, wire_seq: &mut u32, outq: &mut OutboundQueue, now: Instant| {
        let bytes = seal_unreliable(&key, sender, run_id, *wire_seq, msg);
        *wire_seq = wire_seq.wrapping_add(1);
        outq.push(now, bytes);
    };

    let queue_rel = |msg: &ReliableMsg, reliable: &mut ReliableChannel| {
        let payload = encode_reliable_payload(msg);
        let _ = reliable.enqueue(msg.kind(), payload);
    };

    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let now_ms = now.duration_since(start_instant).as_millis() as u64;

        // 1. Drain UDP packets from coop-server.
        loop {
            match sock.recv_from(&mut recv_buf) {
                Ok((n, _from)) => {
                    if let Ok((hdr, pkt)) = open_packet(&key, &recv_buf[..n])
                        && replay_guard.take(&hdr)
                    {
                        match pkt {
                            Packet::Unreliable(u) => match u {
                                UnreliableMsg::PlayerState(mut ps) => {
                                    if ps.player_id != 0 && ps.player_id != player_id {
                                        real_player_id = ps.player_id;
                                        real_player = Some(ps);
                                        if !real_teleported_once {
                                            pos = beside_point(ps.pos, ps.heading, 3.5);
                                            heading = (ps.heading + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU);
                                            real_teleported_once = true;
                                            last_event = format!("Placed beside Player #{}", ps.player_id);
                                        }
                                        if recording && recorded.len() < MAX_RECORDING_FRAMES {
                                            // Lock recording identity to one remote player so multi-player
                                            // sessions never interleave packets or mix local IPC into another peer.
                                            let src_id = *rec_source_player_id.get_or_insert(ps.player_id);
                                            if ps.player_id == src_id {
                                                if ipc_handle.is_none() {
                                                    ipc_handle = Ipc::open_existing(&ipc_path).ok();
                                                }
                                                let (ipc_local_id, ipc_connected, ipc_local_anim) = match &ipc_handle {
                                                    Some(ipc) => {
                                                        let h = ipc.header();
                                                        (h.local_player_id, h.server_connected, ipc.read_local_anim())
                                                    }
                                                    None => (0, false, None),
                                                };
                                                ps.anim = resolve_recorded_anim(
                                                    &ps,
                                                    ipc_local_id,
                                                    ipc_connected,
                                                    ipc_local_anim.as_ref(),
                                                );
                                                let shots_delta = rec_last_shots.map_or(0, |prev| ps.shots.wrapping_sub(prev));
                                                rec_last_shots = Some(ps.shots);
                                                if let Some((old_ps, old_shots, _)) = pending_rec.take() {
                                                    let dt_base = rec_last_ps_time_ms
                                                        .and_then(|pt| {
                                                            let d = old_ps.time_ms.wrapping_sub(pt);
                                                            (10..=250).contains(&d).then_some(d)
                                                        })
                                                        .or_else(|| {
                                                            rec_last_at.map(|t| now.duration_since(t).as_millis().clamp(16, 250) as u32)
                                                        })
                                                        .unwrap_or(TICK_MS as u32);
                                                    rec_last_ps_time_ms = Some(old_ps.time_ms);
                                                    rec_last_at = Some(now);
                                                    let dt_ms = dt_base.saturating_add(rec_skipped_dt_ms).min(500);
                                                    let mut f = record_frame(
                                                        &old_ps,
                                                        dt_ms,
                                                        old_shots.saturating_add(rec_skipped_shots),
                                                        &vehicles,
                                                        (last_real_veh_model, last_real_veh_kind),
                                                    );
                                                    if !f.in_vehicle && last_real_pose.active != 0 {
                                                        f.pose = last_real_pose;
                                                    }
                                                    if recorded.last().is_some_and(|prev| is_frozen_vehicle_duplicate(prev, &f)) {
                                                        rec_skipped_dt_ms = dt_ms;
                                                        rec_skipped_shots = f.shots_delta;
                                                    } else if recorded.len() < MAX_RECORDING_FRAMES {
                                                        rec_skipped_dt_ms = 0;
                                                        rec_skipped_shots = 0;
                                                        recorded.push(f);
                                                    }
                                                }
                                                let need_veh = ps.has(pflag::IN_VEHICLE)
                                                    && ps.vehicle_net_id != 0
                                                    && veh_time_ms.get(&ps.vehicle_net_id).copied().unwrap_or(0) < ps.time_ms;
                                                if need_veh {
                                                    pending_rec = Some((ps, shots_delta, now));
                                                } else {
                                                    let dt_base = rec_last_ps_time_ms
                                                        .and_then(|pt| {
                                                            let d = ps.time_ms.wrapping_sub(pt);
                                                            (10..=250).contains(&d).then_some(d)
                                                        })
                                                        .or_else(|| {
                                                            rec_last_at.map(|t| now.duration_since(t).as_millis().clamp(16, 250) as u32)
                                                        })
                                                        .unwrap_or(TICK_MS as u32);
                                                    rec_last_ps_time_ms = Some(ps.time_ms);
                                                    rec_last_at = Some(now);
                                                    let dt_ms = dt_base.saturating_add(rec_skipped_dt_ms).min(500);
                                                    let mut f = record_frame(
                                                        &ps,
                                                        dt_ms,
                                                        shots_delta.saturating_add(rec_skipped_shots),
                                                        &vehicles,
                                                        (last_real_veh_model, last_real_veh_kind),
                                                    );
                                                    if !f.in_vehicle && last_real_pose.active != 0 {
                                                        f.pose = last_real_pose;
                                                    }
                                                    if recorded.last().is_some_and(|prev| is_frozen_vehicle_duplicate(prev, &f)) {
                                                        rec_skipped_dt_ms = dt_ms;
                                                        rec_skipped_shots = f.shots_delta;
                                                    } else if recorded.len() < MAX_RECORDING_FRAMES {
                                                        rec_skipped_dt_ms = 0;
                                                        rec_skipped_shots = 0;
                                                        recorded.push(f);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                UnreliableMsg::VehicleState(vs) => {
                                    veh_time_ms.insert(vs.net_id, vs.time_ms);
                                    if let Some(v) = vehicles.get_mut(&vs.net_id) {
                                        v.owner_id = vs.owner_id;
                                        v.pos = vs.pos;
                                        v.vel = vs.vel;
                                        v.rot = vs.rot;
                                        v.flags = vs.flags;
                                        v.steer_i8 = vs.steer_i8;
                                        v.yaw_rate_mrad = vs.yaw_rate_mrad;
                                        if bot_veh_id == vs.net_id && vs.owner_id != player_id {
                                            pos = vs.pos;
                                            vel = vs.vel;
                                            heading = vs.rot[2];
                                        } else if let Some(dr) = &mut deck_ride
                                            && dr.vehicle_net_id == vs.net_id
                                        {
                                            dr.is_boat = v.kind == VehicleKind::Boat;
                                            pos = deck_local_to_world(v.pos, v.rot[2], dr.deck_offset);
                                            vel = v.vel;
                                            heading = (v.rot[2] + dr.heading_offset).rem_euclid(std::f32::consts::TAU);
                                        }
                                    }
                                    if recording
                                        && pending_rec.as_ref().is_some_and(|(p, _, _)| p.vehicle_net_id == vs.net_id)
                                        && let Some((ps, shots_delta, _)) = pending_rec.take()
                                    {
                                        let dt_base = rec_last_ps_time_ms
                                            .and_then(|pt| {
                                                let d = ps.time_ms.wrapping_sub(pt);
                                                (10..=250).contains(&d).then_some(d)
                                            })
                                            .or_else(|| {
                                                rec_last_at.map(|t| now.duration_since(t).as_millis().clamp(16, 250) as u32)
                                            })
                                            .unwrap_or(TICK_MS as u32);
                                        rec_last_ps_time_ms = Some(ps.time_ms);
                                        rec_last_at = Some(now);
                                        let dt_ms = dt_base.saturating_add(rec_skipped_dt_ms).min(500);
                                        let f = record_frame(
                                            &ps,
                                            dt_ms,
                                            shots_delta.saturating_add(rec_skipped_shots),
                                            &vehicles,
                                            (last_real_veh_model, last_real_veh_kind),
                                        );
                                        if recorded.last().is_some_and(|prev| is_frozen_vehicle_duplicate(prev, &f)) {
                                            rec_skipped_dt_ms = dt_ms;
                                            rec_skipped_shots = f.shots_delta;
                                        } else if recorded.len() < MAX_RECORDING_FRAMES {
                                            rec_skipped_dt_ms = 0;
                                            rec_skipped_shots = 0;
                                            recorded.push(f);
                                        }
                                    }
                                }
                                UnreliableMsg::RelAck { ack, ack_bits } => {
                                    reliable.on_ack(ack, ack_bits);
                                }
                                UnreliableMsg::PedPose(p) => {
                                    if p.entity_kind == coop_proto::PoseEntityKind::Player
                                        && p.net_id != 0
                                        && p.net_id != u32::from(player_id)
                                        && (real_player_id == 0 || p.net_id == u32::from(real_player_id))
                                    {
                                        last_real_pose = RecordedPose::from_proto(&p);
                                    }
                                }
                                UnreliableMsg::WorldTick(_)
                                | UnreliableMsg::PopPedBatch { .. }
                                | UnreliableMsg::PopVehBatch { .. }
                                | UnreliableMsg::PopPresenceManifest { .. }
                                | UnreliableMsg::PopGlobalPage { .. }
                                | UnreliableMsg::PopGlobalDelta { .. } => {}
                            },
                            Packet::Reliable { rel_seq, ack, ack_bits, msg } => {
                                reliable.on_ack(ack, ack_bits);
                                if reliable.on_receive(rel_seq) {
                                    match msg {
                                        ReliableMsg::Welcome { player_id: pid, assigned_role, .. } => {
                                            player_id = pid;
                                            role = assigned_role;
                                            connected = true;
                                            let ep = replay_anim.bump_epoch();
                                            live_anim_tracker.reset(ep);
                                            live_anim_needs_epoch_bump = false;
                                            last_event = format!("Connected as #{pid} ({})", assigned_role.name());
                                        }
                                        ReliableMsg::Refuse { reason } => {
                                            connected = false;
                                            last_event = format!("Refused: {}", reason.name());
                                        }
                                        ReliableMsg::Pong { sent_ms, .. } => {
                                            rtt_ms = Some(now_ms.saturating_sub(sent_ms) as u32);
                                        }
                                        ReliableMsg::VehicleSpawned { net_id, owner_id, tag, model, kind, pos: vp, heading: vh } => {
                                            let vh_norm = vh.rem_euclid(std::f32::consts::TAU);
                                            vehicles.insert(
                                                net_id,
                                                KnownVehicle {
                                                    owner_id,
                                                    model,
                                                    kind,
                                                    pos: vp,
                                                    vel: [0.0; 3],
                                                    rot: [0.0, 0.0, vh_norm],
                                                    flags: vflag::ENGINE_ON | if kind.on_wheels() { vflag::ON_WHEELS } else { 0 },
                                                    steer_i8: 0,
                                                    yaw_rate_mrad: 0,
                                                },
                                            );
                                            if owner_id != player_id {
                                                last_real_veh_model = model;
                                                last_real_veh_kind = kind;
                                            }
                                            if pending_reg_tag == Some(tag) && owner_id != player_id {
                                                pending_reg_tag = None;
                                                pending_replay_spawn = false;
                                            }
                                            if pending_reg_tag == Some(tag) && owner_id == player_id {
                                                pending_reg_tag = None;
                                                following = false;
                                                auto_demo = false;
                                                let was_replay_spawn = std::mem::take(&mut pending_replay_spawn);
                                                if !was_replay_spawn {
                                                    replaying = false;
                                                }
                                                combat = BotCombatAction::Idle;
                                                car_kin = VehicleKinematics::default();
                                                if pending_deck_on_spawn {
                                                    pending_deck_on_spawn = false;
                                                    pending_drive_to_me = false;
                                                    drive_mode = DriveMode::Manual;
                                                    bot_veh_id = 0;
                                                    bot_seat = DRIVER_SEAT;
                                                    let mut dr = DeckRideState::new(net_id, kind);
                                                    if let Some(v) = vehicles.get(&net_id) {
                                                        let (wp, wv, wh, _) = dr.step(v, 0.0, 0.0, 0.0, 0.0);
                                                        pos = wp;
                                                        vel = wv;
                                                        heading = wh;
                                                    }
                                                    deck_ride = Some(dr);
                                                    let kind_lbl = if kind == VehicleKind::Boat { "Boat" } else { "Vehicle" };
                                                    last_event = format!("Standing on {kind_lbl} #{net_id} deck (hold Y / G to step off)");
                                                } else {
                                                    deck_ride = None;
                                                    bot_veh_id = net_id;
                                                    bot_seat = DRIVER_SEAT;
                                                    if was_replay_spawn {
                                                        replay_veh_id = net_id;
                                                        drive_mode = DriveMode::Manual;
                                                        last_event = format!("Replay {} #{net_id} active", kind.name());
                                                    } else {
                                                        pos = vp;
                                                        heading = vh_norm;
                                                        vel = [0.0; 3];
                                                        circle_center = [vp[0] + CIRCLE_RADIUS_M * vh_norm.cos(), vp[1] + CIRCLE_RADIUS_M * vh_norm.sin(), vp[2]];
                                                        circle_angle = (vp[1] - circle_center[1]).atan2(vp[0] - circle_center[0]);
                                                        if pending_drive_to_me {
                                                            pending_drive_to_me = false;
                                                            drive_mode = DriveMode::DriveToMe;
                                                            last_event = format!("Shared car #{net_id} driving to pick you up!");
                                                        } else {
                                                            drive_mode = DriveMode::Manual;
                                                            last_event = format!("Shared {} #{net_id} ready (bot driving)", kind.name());
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        ReliableMsg::VehicleOwnerChanged { net_id, new_owner_id } => {
                                            if let Some(v) = vehicles.get_mut(&net_id) {
                                                v.owner_id = new_owner_id;
                                            }
                                            if bot_veh_id == net_id && new_owner_id != player_id {
                                                drive_mode = DriveMode::Manual;
                                                pending_drive_to_me = false;
                                                car_kin = VehicleKinematics::default();
                                                // Only yield the wheel to a player who actually sits at it: an
                                                // echo of the old owner (you just stepped out) is no reason to
                                                // move over; the driver-seat claim retries instead.
                                                let was = bot_seat;
                                                bot_seat = seat_after_owner_change(bot_seat, real_player.as_ref(), net_id);
                                                if bot_seat != was {
                                                    last_event = format!("Player #{new_owner_id} drives car #{net_id} (bot -> passenger)");
                                                } else if bot_seat == DRIVER_SEAT {
                                                    last_event = format!("Car #{net_id}: wheel is free, claiming control again");
                                                }
                                            } else if bot_veh_id == net_id && new_owner_id == player_id {
                                                bot_seat = DRIVER_SEAT;
                                                last_event = format!("Bot regained ownership of car #{net_id}");
                                            }
                                        }
                                        ReliableMsg::VehicleDespawn { net_id } => {
                                            vehicles.remove(&net_id);
                                            if replay_veh_id == net_id {
                                                replay_veh_id = 0;
                                            }
                                            if bot_veh_id == net_id {
                                                bot_veh_id = 0;
                                                drive_mode = DriveMode::Manual;
                                                pending_drive_to_me = false;
                                                car_kin = VehicleKinematics::default();
                                                last_event = format!("Shared vehicle #{net_id} despawned");
                                            }
                                            if deck_ride.is_some_and(|d| d.vehicle_net_id == net_id) {
                                                deck_ride = None;
                                                vel = [0.0; 3];
                                                last_event = format!("Deck vehicle #{net_id} despawned — stepped off deck");
                                            }
                                        }
                                        ReliableMsg::ReviveState { player_id: pid, state, progress_pct, .. } => {
                                            if pid == player_id {
                                                revive_state = state;
                                                revive_pct = progress_pct;
                                                if state == ReviveKind::Alive && downed {
                                                    downed = false;
                                                    last_event = "Bot revived by teammate!".into();
                                                }
                                            }
                                        }
                                        ReliableMsg::WantedLevel { level, epoch } => {
                                            wanted_level = level;
                                            wanted_epoch = epoch;
                                        }
                                        ReliableMsg::Impact(imp) if imp.target_id == player_id => {
                                            last_event = format!("Hit by Player #{} ({}, {} dmg)", imp.attacker_id, imp.kind.name(), imp.damage);
                                        }
                                        ReliableMsg::ZoneAssignment { pop_epoch, .. } => {
                                            sim_pop_epoch = pop_epoch;
                                        }
                                        ReliableMsg::PopEntityImpact { is_vehicle, net_id, damage, .. } => {
                                            if sim_open_world {
                                                sim_pop_hits = sim_pop_hits.saturating_add(1);
                                                if let Some(msg) = sim_world.apply_impact(is_vehicle, net_id, damage, now_ms) {
                                                    last_event = msg;
                                                }
                                            }
                                        }
                                        ReliableMsg::ActivityStatus { state, progress_pct, score, label, .. }
                                            if state != 0 && !label.is_empty() =>
                                        {
                                            last_event = format!("Activity: {label} ({progress_pct}%, score {score})");
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        if recording
            && pending_rec.as_ref().is_some_and(|(_, _, at)| now.duration_since(*at) >= Duration::from_millis(25))
            && let Some((ps, shots_delta, _)) = pending_rec.take()
        {
            let dt_base = rec_last_ps_time_ms
                .and_then(|pt| {
                    let d = ps.time_ms.wrapping_sub(pt);
                    (10..=250).contains(&d).then_some(d)
                })
                .or_else(|| rec_last_at.map(|t| now.duration_since(t).as_millis().clamp(16, 250) as u32))
                .unwrap_or(TICK_MS as u32);
            rec_last_ps_time_ms = Some(ps.time_ms);
            rec_last_at = Some(now);
            let dt_ms = dt_base.saturating_add(rec_skipped_dt_ms).min(500);
            let f = record_frame(
                &ps,
                dt_ms,
                shots_delta.saturating_add(rec_skipped_shots),
                &vehicles,
                (last_real_veh_model, last_real_veh_kind),
            );
            if recorded.last().is_some_and(|prev| is_frozen_vehicle_duplicate(prev, &f)) {
                rec_skipped_dt_ms = dt_ms;
                rec_skipped_shots = f.shots_delta;
            } else if recorded.len() < MAX_RECORDING_FRAMES {
                rec_skipped_dt_ms = 0;
                rec_skipped_shots = 0;
                recorded.push(f);
            }
        }

        // 2. Handshake / Ping
        if !connected && last_hello.elapsed() >= Duration::from_millis(HELLO_EVERY_MS) {
            queue_rel(
                &ReliableMsg::Hello {
                    client_ver: VERSION,
                    name: name.clone(),
                    requested_role: Protagonist::Any,
                },
                &mut reliable,
            );
            last_hello = now;
        }
        if connected && last_ping.elapsed() >= Duration::from_millis(PING_EVERY_MS) {
            queue_rel(&ReliableMsg::Ping { sent_ms: now_ms }, &mut reliable);
            last_ping = now;
        }

        // 3. Consume UI actions and exclusive 1-gamepad inputs.
        let (kb, mut actions) = {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            (g.kb, std::mem::take(&mut g.actions))
        };
        let (gp_connected, raw_gp) = gamepad_reader.as_ref().map_or((false, GamepadState::default()), |r| r.take_state());
        let (gp_toggled, gp) = gamepad_router.route(raw_gp, now_ms as f64);
        if gp_toggled {
            last_event = match gamepad_router.target() {
                GamepadTarget::Bot => "Gamepad -> BOT (local Player muted)".into(),
                GamepadTarget::Player => "Gamepad -> PLAYER (Bot ignores gamepad)".into(),
            };
        }
        if gp.jump_edge {
            actions.push_back(BotAction::TriggerJump);
        }
        if gp.crouch_edge {
            actions.push_back(BotAction::ToggleCrouch);
        }
        let on_foot_now = bot_veh_id == 0 && deck_ride.is_none();
        if gp_toggled || gamepad_router.target() == GamepadTarget::Player {
            // Never a phantom short press from a button held across the toggle.
            y_button = HoldButton::default();
            prev_rt = 0.0;
            prev_dpad_x = 0.0;
            prev_rb = false;
        } else {
            // `Y` / `Triangle`: short press = smart enter/exit, long hold = boat deck.
            match y_button.step(gp.y_held, now_ms as f64) {
                Some(Press::Short) => actions.push_back(BotAction::SmartVehicle),
                Some(Press::Long) => actions.push_back(BotAction::ToggleDeck),
                None => {}
            }
            // `X` or a full `RT` pull on foot: punch or shoot (in a car `RT` is the throttle).
            let rt_edge = gp.rt >= 0.6 && prev_rt < 0.6;
            if gp.attack_edge || (rt_edge && on_foot_now) {
                actions.push_back(BotAction::Attack);
            }
            // `D-pad` left/right, or `RB` on foot: fists <-> pistol.
            let dpad_edge = gp.dpad_x.abs() >= 0.5 && prev_dpad_x.abs() < 0.5;
            let rb_edge = gp.rb_held && !prev_rb && !gp.select_held;
            if on_foot_now && (dpad_edge || rb_edge) {
                actions.push_back(BotAction::CycleWeapon);
            }
            prev_rt = gp.rt;
            prev_dpad_x = gp.dpad_x;
            prev_rb = gp.rb_held;
        }

        if !actions.is_empty() && ipc_handle.is_none() {
            ipc_handle = Ipc::open_existing(&ipc_path).ok();
        }

        for act in actions {
            if !matches!(act, BotAction::StepOffDeck) && DeckRideState::should_exit_on_action(&act) {
                deck_ride = None;
                pending_deck_on_spawn = false;
            }
            match act {
                BotAction::TeleportBeside => {
                    if let Some(rp) = real_player {
                        following = false;
                        drive_mode = DriveMode::Manual;
                        pending_drive_to_me = false;
                        auto_demo = false;
                        replaying = false;
                        pos = beside_point(rp.pos, rp.heading, 3.5);
                        heading = (rp.heading + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU);
                        vel = [0.0; 3];
                        car_kin = VehicleKinematics::default();
                        if bot_veh_id != 0
                            && let Some(v) = vehicles.get_mut(&bot_veh_id)
                            && v.owner_id == player_id
                        {
                            v.pos = pos;
                            v.rot = [0.0, 0.0, heading];
                        }
                        last_event = "Teleported beside player".into();
                    } else {
                        last_event = "Waiting for real player position...".into();
                    }
                }
                BotAction::PlaceBesideCopyFacing => {
                    if let Some(rp) = real_player {
                        following = false;
                        drive_mode = DriveMode::Manual;
                        pending_drive_to_me = false;
                        auto_demo = false;
                        replaying = false;
                        smoking = false;
                        climb.cancel();
                        pos = side_by_side_point(rp.pos, rp.heading, 1.5);
                        heading = rp.heading.rem_euclid(std::f32::consts::TAU);
                        vel = [0.0; 3];
                        car_kin = VehicleKinematics::default();
                        last_event = "Placed beside player copying exact facing (ready for Climb Fence)".into();
                    } else {
                        last_event = "Waiting for real player position...".into();
                    }
                }
                BotAction::SetFollow(on) => {
                    following = on;
                    if on {
                        drive_mode = DriveMode::Manual;
                        pending_drive_to_me = false;
                        auto_demo = false;
                        replaying = false;
                    }
                    last_event = if on { "Following player" } else { "Stopped following" }.into();
                }
                BotAction::ToggleCrouch => {
                    crouching = !crouching;
                    if crouching {
                        smoking = false;
                        climb.cancel();
                    }
                    last_event = if crouching { "Crouching" } else { "Standing" }.into();
                }
                BotAction::TriggerJump => {
                    smoking = false;
                    climb.cancel();
                    jump_until = Some(now + Duration::from_millis(650));
                    last_event = "Jump".into();
                }
                BotAction::TriggerClimb => {
                    if bot_veh_id != 0 || deck_ride.is_some() {
                        last_event = "Climb Fence: on foot only (exit vehicle / deck first)".into();
                    } else if paused || downed {
                        last_event = "Climb Fence: stand up / unpause first".into();
                    } else {
                        following = false;
                        auto_demo = false;
                        replaying = false;
                        crouching = false;
                        smoking = false;
                        jump_until = None;
                        combat = BotCombatAction::Idle;
                        climb.start(now_ms);
                        last_event = "Climb Fence: pulsing pflag::CLIMBING & vaulting forward (face a fence/wall/ledge)".into();
                    }
                }
                BotAction::ToggleScenario => {
                    if smoking {
                        smoking = false;
                        last_event = "Scenario stopped (playing normal exit)".into();
                    } else if bot_veh_id != 0 || deck_ride.is_some() {
                        last_event = "Smoke (Scenario): on foot only (exit vehicle / deck first)".into();
                    } else if paused || downed {
                        last_event = "Smoke (Scenario): stand up / unpause first".into();
                    } else {
                        following = false;
                        auto_demo = false;
                        replaying = false;
                        crouching = false;
                        jump_until = None;
                        climb.cancel();
                        combat = BotCombatAction::Idle;
                        bot_weapon = BotWeapon::Unarmed;
                        weapon_until = None;
                        vel = [0.0; 3];
                        smoking = true;
                        last_event = "Scenario: smoking cigarette (0xe6b77638 — click again, press B, or walk to exit)".into();
                    }
                }
                BotAction::TogglePause => {
                    paused = !paused;
                    last_event = if paused { "Bot paused" } else { "Bot resumed" }.into();
                }
                BotAction::SpawnVehicle => {
                    if connected && bot_veh_id == 0 {
                        let local_snap = ipc_handle.as_ref().and_then(|i| i.read_local());
                        let pop_snap = ipc_handle.as_ref().and_then(|i| i.read_pop_local_boxed());
                        let mut spawn_pos = if gamepad_router.target() == GamepadTarget::Bot {
                            beside_point(pos, heading + std::f32::consts::FRAC_PI_2, 3.5)
                        } else {
                            real_player.map_or(beside_point(pos, heading, 4.5), |rp| beside_point(rp.pos, rp.heading, 5.5))
                        };
                        if let Some(hz) = sample_ground_z_hint(spawn_pos, local_snap.as_ref(), pop_snap.as_deref(), real_player.as_ref()) {
                            spawn_pos[2] = hz;
                        }
                        let spawn_h = if gamepad_router.target() == GamepadTarget::Bot {
                            heading
                        } else {
                            real_player.map_or(heading, |rp| rp.heading)
                        };
                        let tag = (u32::from(player_id) << 24) | next_reg_tag;
                        next_reg_tag = next_reg_tag.wrapping_add(1).max(1);
                        pending_reg_tag = Some(tag);
                        pending_deck_on_spawn = false;
                        queue_rel(
                            &ReliableMsg::VehicleRegister {
                                tag,
                                model: last_real_veh_model,
                                kind: last_real_veh_kind,
                                pos: spawn_pos,
                                heading: spawn_h,
                                promoted_pop_net_id: 0,
                            },
                            &mut reliable,
                        );
                        last_event = format!("Registering shared car (model {last_real_veh_model:016x})...");
                    }
                }
                BotAction::SetDriveCircle(on) => {
                    if on && bot_veh_id != 0 {
                        drive_mode = DriveMode::Circle;
                        pending_drive_to_me = false;
                        following = false;
                        auto_demo = false;
                        replaying = false;
                        circle_center = [pos[0] + CIRCLE_RADIUS_M * heading.cos(), pos[1] + CIRCLE_RADIUS_M * heading.sin(), pos[2]];
                        circle_angle = (pos[1] - circle_center[1]).atan2(pos[0] - circle_center[0]);
                        last_event = format!("Driving smooth circle at {:.0} km/h", cruise_speed_ms * 3.6);
                    } else {
                        if drive_mode == DriveMode::Circle {
                            drive_mode = DriveMode::Manual;
                        }
                        last_event = "Stopped circle drive".into();
                    }
                }
                BotAction::SetCruiseStraight(on) => {
                    if on && bot_veh_id != 0 {
                        drive_mode = DriveMode::CruiseStraight;
                        pending_drive_to_me = false;
                        following = false;
                        auto_demo = false;
                        replaying = false;
                        last_event = format!("Cruising straight at {:.0} km/h", cruise_speed_ms * 3.6);
                    } else {
                        if drive_mode == DriveMode::CruiseStraight {
                            drive_mode = DriveMode::Manual;
                        }
                        last_event = "Stopped straight cruise".into();
                    }
                }
                BotAction::DriveToMe => {
                    following = false;
                    auto_demo = false;
                    replaying = false;
                    if let Some(rp) = real_player {
                        if bot_veh_id != 0 {
                            drive_mode = DriveMode::DriveToMe;
                            last_event = "Driving car smoothly to 4 m beside you...".into();
                        } else if connected {
                            let spawn_pos = beside_point(rp.pos, rp.heading, 18.0);
                            let spawn_h = (rp.heading + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU);
                            let tag = (u32::from(player_id) << 24) | next_reg_tag;
                            next_reg_tag = next_reg_tag.wrapping_add(1).max(1);
                            pending_reg_tag = Some(tag);
                            pending_drive_to_me = true;
                            queue_rel(
                                &ReliableMsg::VehicleRegister {
                                    tag,
                                    model: last_real_veh_model,
                                    kind: last_real_veh_kind,
                                    pos: spawn_pos,
                                    heading: spawn_h,
                                    promoted_pop_net_id: 0,
                                },
                                &mut reliable,
                            );
                            last_event = "Spawning car 18 m ahead to come pick you up...".into();
                        }
                    } else {
                        last_event = "Waiting for real player position...".into();
                    }
                }
                BotAction::SetCruiseSpeed(spd) => {
                    cruise_speed_ms = spd.clamp(5.0, 25.0);
                }
                BotAction::SetAutoDemo(on) => {
                    auto_demo = on;
                    demo_elapsed_s = 0.0;
                    demo_stage = 0;
                    if on {
                        following = false;
                        drive_mode = DriveMode::Manual;
                        pending_drive_to_me = false;
                        replaying = false;
                        crouching = false;
                        last_event = "Auto-Demo started (walk -> jump -> crouch -> car loop)".into();
                    } else {
                        drive_mode = DriveMode::Manual;
                        crouching = false;
                        last_event = "Auto-Demo stopped".into();
                    }
                }
                BotAction::RideWithMe => {
                    let target_veh = real_player
                        .filter(|rp| rp.has(pflag::IN_VEHICLE) && rp.vehicle_net_id != 0)
                        .map(|rp| (rp.vehicle_net_id, rp.pos, rp.vel, rp.heading))
                        .or_else(|| {
                            vehicles
                                .iter()
                                .find(|(_, v)| v.owner_id == real_player_id && real_player_id != 0)
                                .map(|(&nid, v)| (nid, v.pos, v.vel, v.rot[2]))
                        });
                    if let Some((nid, vp, vv, vh)) = target_veh {
                        following = false;
                        drive_mode = DriveMode::Manual;
                        pending_drive_to_me = false;
                        auto_demo = false;
                        replaying = false;
                        crouching = false;
                        car_kin = VehicleKinematics::default();
                        bot_veh_id = nid;
                        bot_seat = 0; // front passenger seat
                        pos = vp;
                        vel = vv;
                        heading = vh;
                        last_event = format!("Hopped into your vehicle #{nid} as front passenger");
                    } else {
                        last_event = "Get into a vehicle first so the bot can ride with you".into();
                    }
                }
                BotAction::StandOnBoatDeck => {
                    if let Some((target_net_id, kind)) = select_deck_target_vehicle(&vehicles, real_player.as_ref(), pos) {
                        following = false;
                        drive_mode = DriveMode::Manual;
                        pending_drive_to_me = false;
                        pending_deck_on_spawn = false;
                        auto_demo = false;
                        replaying = false;
                        combat = BotCombatAction::Idle;
                        car_kin = VehicleKinematics::default();
                        bot_veh_id = 0;
                        let mut dr = DeckRideState::new(target_net_id, kind);
                        if let Some(v) = vehicles.get(&target_net_id) {
                            let (wp, wv, wh, _) = dr.step(v, 0.0, 0.0, 0.0, 0.0);
                            pos = wp;
                            vel = wv;
                            heading = wh;
                        }
                        deck_ride = Some(dr);
                        let kind_lbl = if kind == VehicleKind::Boat { "Boat" } else { "Vehicle" };
                        last_event = format!("Standing on {kind_lbl} #{target_net_id} deck");
                    } else {
                        let pop_snap = ipc_handle.as_ref().and_then(|i| i.read_pop_local_boxed());
                        let street_slice: &[coop_ipc::PopVehSlot] = pop_snap
                            .as_ref()
                            .map_or(&[], |p| &p.vehs[..usize::from(p.veh_count).min(coop_ipc::MAX_POP_VEHS).min(p.vehs.len())]);
                        if connected
                            && pending_reg_tag.is_none()
                            && let Some((b_model, b_pos, b_h)) = select_nearby_street_boat(
                                street_slice,
                                &vehicles,
                                pos,
                                real_player.map(|rp| rp.pos),
                                STREET_BOAT_DECK_RADIUS_M,
                            )
                        {
                            following = false;
                            drive_mode = DriveMode::Manual;
                            pending_drive_to_me = false;
                            auto_demo = false;
                            replaying = false;
                            combat = BotCombatAction::Idle;
                            car_kin = VehicleKinematics::default();
                            bot_veh_id = 0;
                            let tag = (u32::from(player_id) << 24) | next_reg_tag;
                            next_reg_tag = next_reg_tag.wrapping_add(1).max(1);
                            pending_reg_tag = Some(tag);
                            pending_deck_on_spawn = true;
                            queue_rel(
                                &ReliableMsg::VehicleRegister {
                                    tag,
                                    model: b_model,
                                    kind: VehicleKind::Boat,
                                    pos: b_pos,
                                    heading: b_h,
                                    promoted_pop_net_id: 0,
                                },
                                &mut reliable,
                            );
                            last_event = "Adopting nearby boat & stepping onto deck...".into();
                        } else {
                            last_event = NO_DECK_VEHICLE_HINT.into();
                        }
                    }
                }
                BotAction::StepOffDeck => {
                    pending_deck_on_spawn = false;
                    if let Some(prev) = deck_ride.take() {
                        vel = [0.0; 3];
                        pos[0] += 2.0 * heading.cos();
                        pos[1] += 2.0 * heading.sin();
                        last_event = format!("Stepped off #{} deck", prev.vehicle_net_id);
                    }
                }
                BotAction::ExitVehicle => {
                    if bot_veh_id != 0 {
                        drive_mode = DriveMode::Manual;
                        pending_drive_to_me = false;
                        car_kin = VehicleKinematics::default();
                        if let Some(v) = vehicles.get_mut(&bot_veh_id)
                            && v.owner_id == player_id
                        {
                            // Parked where it stands: still shared, either player can get back in.
                            v.vel = [0.0; 3];
                            v.flags |= vflag::HANDBRAKE;
                        }
                        let (dx, dy) = exit_door_offset(bot_seat, heading);
                        pos[0] += dx;
                        pos[1] += dy;
                        vel = [0.0; 3];
                        bot_veh_id = 0;
                        bot_seat = DRIVER_SEAT;
                        last_event = "Bot exited vehicle (vehicle stays in world)".into();
                    }
                }
                BotAction::DespawnVehicle => {
                    if bot_veh_id != 0 {
                        let id = bot_veh_id;
                        drive_mode = DriveMode::Manual;
                        pending_drive_to_me = false;
                        car_kin = VehicleKinematics::default();
                        bot_veh_id = 0;
                        vel = [0.0; 3];
                        queue_rel(&ReliableMsg::VehicleDespawn { net_id: id }, &mut reliable);
                        vehicles.remove(&id);
                        last_event = format!("Despawned shared vehicle #{id}");
                    }
                }
                BotAction::PunchPlayer => {
                    if connected && real_player_id != 0 && bot_veh_id == 0 {
                        following = false;
                        drive_mode = DriveMode::Manual;
                        auto_demo = false;
                        replaying = false;
                        smoking = false;
                        climb.cancel();
                        deck_ride = None;
                        combat = BotCombatAction::punch_me(now_ms);
                        last_event = format!("Punch Me: running up to Player #{real_player_id}...");
                    } else if bot_veh_id != 0 {
                        last_event = "Punch Me: exit the vehicle first (Y / F)".into();
                    } else {
                        last_event = "No real player connected to hit".into();
                    }
                }
                BotAction::PunchForward => {
                    if bot_veh_id != 0 || deck_ride.is_some() {
                        last_event = "Punch Prop / Air: on foot only (exit vehicle / deck first)".into();
                    } else if paused || downed {
                        last_event = "Punch Prop / Air: stand up / unpause first".into();
                    } else if !combat.is_idle() {
                        // One swing/burst at a time.
                    } else {
                        following = false;
                        auto_demo = false;
                        replaying = false;
                        crouching = false;
                        smoking = false;
                        climb.cancel();
                        bot_weapon = BotWeapon::Unarmed;
                        weapon_until = None;
                        combat = BotCombatAction::punch_forward(now_ms);
                        last_event = "Punch Prop / Air: swinging forward (hits punching bag / prop / NPC in front)".into();
                    }
                }
                BotAction::ShootPlayer => {
                    if connected && real_player_id != 0 && bot_veh_id == 0 {
                        following = false;
                        drive_mode = DriveMode::Manual;
                        auto_demo = false;
                        replaying = false;
                        let aimed = aim_since_ms.is_some_and(|t| now_ms.saturating_sub(t) >= SHOOT_PRE_AIM_MS) && bot_weapon == BotWeapon::Pistol;
                        combat = BotCombatAction::shoot(now_ms, SHOOT_BURST, true, aimed);
                        weapon_until = Some(now + Duration::from_millis(4_500));
                        last_event = format!("Shoot Me: drawing pistol & aiming at Player #{real_player_id} (3-shot burst)...");
                    } else if bot_veh_id != 0 {
                        last_event = "Shoot Me: exit the vehicle first (Y / F)".into();
                    } else {
                        last_event = "No real player connected to shoot".into();
                    }
                }
                BotAction::SmartVehicle => {
                    let pop_snap = ipc_handle.as_ref().and_then(|i| i.read_pop_local_boxed());
                    let street_slice: &[coop_ipc::PopVehSlot] = pop_snap
                        .as_ref()
                        .map_or(&[], |p| &p.vehs[..usize::from(p.veh_count).min(coop_ipc::MAX_POP_VEHS).min(p.vehs.len())]);
                    match plan_smart_vehicle(bot_veh_id != 0, deck_ride.is_some(), pos, heading, &vehicles, street_slice, real_player.as_ref()) {
                        SmartVehiclePlan::ExitVehicle => {
                            let was_driving = bot_veh_id != 0 && vehicles.get(&bot_veh_id).is_some_and(|v| v.owner_id == player_id);
                            let id = bot_veh_id;
                            drive_mode = DriveMode::Manual;
                            pending_drive_to_me = false;
                            car_kin = VehicleKinematics::default();
                            if let Some(v) = vehicles.get_mut(&id)
                                && v.owner_id == player_id
                            {
                                // Parked where it stands: still shared, either player can get back in.
                                v.vel = [0.0; 3];
                                v.flags |= vflag::HANDBRAKE;
                            }
                            let (dx, dy) = exit_door_offset(bot_seat, heading);
                            pos[0] += dx;
                            pos[1] += dy;
                            vel = [0.0; 3];
                            bot_veh_id = 0;
                            bot_seat = DRIVER_SEAT;
                            last_event = if was_driving {
                                format!("Exited car #{id} (parked & shared: Y / F to get back in)")
                            } else {
                                format!("Exited vehicle #{id}")
                            };
                        }
                        SmartVehiclePlan::StepOffDeck => {
                            pending_deck_on_spawn = false;
                            if let Some(prev) = deck_ride.take() {
                                vel = [0.0; 3];
                                pos[0] += 2.0 * heading.cos();
                                pos[1] += 2.0 * heading.sin();
                                last_event = format!("Stepped off #{} deck", prev.vehicle_net_id);
                            }
                        }
                        SmartVehiclePlan::EnterDriver(nid) => {
                            following = false;
                            drive_mode = DriveMode::Manual;
                            pending_drive_to_me = false;
                            pending_deck_on_spawn = false;
                            auto_demo = false;
                            replaying = false;
                            crouching = false;
                            combat = BotCombatAction::Idle;
                            car_kin = VehicleKinematics::default();
                            bot_veh_id = nid;
                            bot_seat = DRIVER_SEAT;
                            if let Some(v) = vehicles.get(&nid) {
                                pos = v.pos;
                                vel = [0.0; 3];
                                heading = v.rot[2].rem_euclid(std::f32::consts::TAU);
                                if v.owner_id != player_id {
                                    queue_rel(&ReliableMsg::VehicleRequestControl { net_id: nid, seat: DRIVER_SEAT }, &mut reliable);
                                }
                            }
                            last_event = format!("Took the wheel of shared vehicle #{nid} (drive: RT/W, brake: LT/S, exit: Y/F)");
                        }
                        SmartVehiclePlan::EnterPassenger(nid) => {
                            following = false;
                            drive_mode = DriveMode::Manual;
                            pending_drive_to_me = false;
                            pending_deck_on_spawn = false;
                            auto_demo = false;
                            replaying = false;
                            crouching = false;
                            combat = BotCombatAction::Idle;
                            car_kin = VehicleKinematics::default();
                            bot_veh_id = nid;
                            bot_seat = 0;
                            if let Some(v) = vehicles.get(&nid) {
                                pos = v.pos;
                                vel = v.vel;
                                heading = v.rot[2].rem_euclid(std::f32::consts::TAU);
                            }
                            last_event = format!("You drive #{nid}: Bot rides as front passenger (never kicks you out)");
                        }
                        SmartVehiclePlan::AdoptStreet { model, kind, pos: veh_pos, heading: veh_h } => {
                            if connected && pending_reg_tag.is_none() {
                                following = false;
                                drive_mode = DriveMode::Manual;
                                pending_drive_to_me = false;
                                pending_deck_on_spawn = false;
                                auto_demo = false;
                                replaying = false;
                                crouching = false;
                                combat = BotCombatAction::Idle;
                                car_kin = VehicleKinematics::default();
                                let tag = (u32::from(player_id) << 24) | next_reg_tag;
                                next_reg_tag = next_reg_tag.wrapping_add(1).max(1);
                                pending_reg_tag = Some(tag);
                                queue_rel(
                                    &ReliableMsg::VehicleRegister {
                                        tag,
                                        model,
                                        kind,
                                        pos: veh_pos,
                                        heading: veh_h,
                                        promoted_pop_net_id: 0,
                                    },
                                    &mut reliable,
                                );
                                last_event = format!("Adopting nearby street {} (boarding driver seat)...", kind.name());
                            }
                        }
                        SmartVehiclePlan::SpawnAndBoard => {
                            if connected && pending_reg_tag.is_none() {
                                following = false;
                                drive_mode = DriveMode::Manual;
                                pending_drive_to_me = false;
                                pending_deck_on_spawn = false;
                                auto_demo = false;
                                replaying = false;
                                crouching = false;
                                combat = BotCombatAction::Idle;
                                car_kin = VehicleKinematics::default();
                                let local_snap = ipc_handle.as_ref().and_then(|i| i.read_local());
                                let mut spawn_pos = beside_point(pos, heading + std::f32::consts::FRAC_PI_2, 3.0);
                                if let Some(hz) = sample_ground_z_hint(spawn_pos, local_snap.as_ref(), pop_snap.as_deref(), real_player.as_ref()) {
                                    spawn_pos[2] = hz;
                                }
                                let tag = (u32::from(player_id) << 24) | next_reg_tag;
                                next_reg_tag = next_reg_tag.wrapping_add(1).max(1);
                                pending_reg_tag = Some(tag);
                                queue_rel(
                                    &ReliableMsg::VehicleRegister {
                                        tag,
                                        model: last_real_veh_model,
                                        kind: last_real_veh_kind,
                                        pos: spawn_pos,
                                        heading,
                                        promoted_pop_net_id: 0,
                                    },
                                    &mut reliable,
                                );
                                last_event = "No vehicle within 15 m: spawning a car beside the Bot...".into();
                            }
                        }
                    }
                }
                BotAction::ToggleDeck => {
                    pending_deck_on_spawn = false;
                    if let Some(prev) = deck_ride.take() {
                        vel = [0.0; 3];
                        pos[0] += 2.0 * heading.cos();
                        pos[1] += 2.0 * heading.sin();
                        last_event = format!("Stepped off #{} deck", prev.vehicle_net_id);
                    } else {
                        let near_bot = vehicles
                            .iter()
                            .filter(|(nid, _)| **nid != bot_veh_id)
                            .map(|(&nid, v)| (nid, v.kind, dist3(v.pos, pos)))
                            .filter(|(_, _, d)| *d <= SMART_ENTER_RADIUS_M)
                            .min_by(|a, b| a.2.total_cmp(&b.2))
                            .map(|(nid, kind, _)| (nid, kind));
                        if let Some((target_net_id, kind)) = near_bot.or_else(|| select_deck_target_vehicle(&vehicles, real_player.as_ref(), pos)) {
                            following = false;
                            drive_mode = DriveMode::Manual;
                            pending_drive_to_me = false;
                            auto_demo = false;
                            replaying = false;
                            combat = BotCombatAction::Idle;
                            car_kin = VehicleKinematics::default();
                            bot_veh_id = 0;
                            let mut dr = DeckRideState::new(target_net_id, kind);
                            if let Some(v) = vehicles.get(&target_net_id) {
                                let (wp, wv, wh, _) = dr.step(v, 0.0, 0.0, 0.0, 0.0);
                                pos = wp;
                                vel = wv;
                                heading = wh;
                            }
                            deck_ride = Some(dr);
                            let kind_lbl = if kind == VehicleKind::Boat { "Boat" } else { "Vehicle" };
                            last_event = format!("Standing on {kind_lbl} #{target_net_id} deck (hold Y / G to step off)");
                        } else {
                            let pop_snap = ipc_handle.as_ref().and_then(|i| i.read_pop_local_boxed());
                            let street_slice: &[coop_ipc::PopVehSlot] = pop_snap
                                .as_ref()
                                .map_or(&[], |p| &p.vehs[..usize::from(p.veh_count).min(coop_ipc::MAX_POP_VEHS).min(p.vehs.len())]);
                            if connected
                                && pending_reg_tag.is_none()
                                && let Some((b_model, b_pos, b_h)) = select_nearby_street_boat(
                                    street_slice,
                                    &vehicles,
                                    pos,
                                    real_player.map(|rp| rp.pos),
                                    STREET_BOAT_DECK_RADIUS_M,
                                )
                            {
                                following = false;
                                drive_mode = DriveMode::Manual;
                                pending_drive_to_me = false;
                                auto_demo = false;
                                replaying = false;
                                combat = BotCombatAction::Idle;
                                car_kin = VehicleKinematics::default();
                                bot_veh_id = 0;
                                let tag = (u32::from(player_id) << 24) | next_reg_tag;
                                next_reg_tag = next_reg_tag.wrapping_add(1).max(1);
                                pending_reg_tag = Some(tag);
                                pending_deck_on_spawn = true;
                                queue_rel(
                                    &ReliableMsg::VehicleRegister {
                                        tag,
                                        model: b_model,
                                        kind: VehicleKind::Boat,
                                        pos: b_pos,
                                        heading: b_h,
                                        promoted_pop_net_id: 0,
                                    },
                                    &mut reliable,
                                );
                                last_event = "Adopting nearby boat & stepping onto deck...".into();
                            } else {
                                last_event = NO_DECK_VEHICLE_HINT.into();
                            }
                        }
                    }
                }
                BotAction::SetWeapon(w) => {
                    bot_weapon = w;
                    if w == BotWeapon::Unarmed {
                        weapon_until = None;
                    }
                    last_event = format!("Bot weapon: {}", w.name());
                }
                BotAction::SetModel(k) => {
                    custom_model_key = k;
                    last_event = if k == 0 {
                        "Bot character: Auto role".into()
                    } else {
                        format!("Bot character: {k:#018x}")
                    };
                }
                BotAction::CycleWeapon => {
                    bot_weapon = bot_weapon.flipped();
                    if bot_weapon == BotWeapon::Unarmed {
                        weapon_until = None;
                    }
                    last_event = format!("Bot weapon: {}", bot_weapon.name());
                }
                BotAction::Attack => {
                    if bot_veh_id != 0 || deck_ride.is_some() {
                        last_event = "Attack: on foot only".into();
                    } else if !combat.is_idle() {
                        // One attack at a time: the current swing/burst plays out.
                    } else if bot_weapon == BotWeapon::Unarmed {
                        let target = real_player.map(|rp| rp.pos);
                        combat = BotCombatAction::free_punch(now_ms, pos, target);
                        last_event = if target.is_some_and(|p| dist2d(pos, p) <= FREE_PUNCH_RANGE_M) {
                            "Punch! (lands on you)".into()
                        } else {
                            "Punch (swing)".into()
                        };
                    } else {
                        let aimed = aim_since_ms.is_some_and(|t| now_ms.saturating_sub(t) >= SHOOT_PRE_AIM_MS);
                        let locked = aim_since_ms.is_some() && real_player.is_some_and(|rp| aim_lock_on(pos, heading, rp.pos));
                        combat = BotCombatAction::shoot(now_ms, 1, locked, aimed);
                        weapon_until = Some(now + Duration::from_millis(4_500));
                        last_event = if locked { "Bang! (locked on you)".into() } else { "Bang!".into() };
                    }
                }
                BotAction::ExplosionNear => {
                    if connected {
                        let mut at = real_player.map_or(beside_point(pos, heading, 8.0), |rp| beside_point(rp.pos, rp.heading, 10.0));
                        at[2] += 0.35;
                        // Type 0: standard fiery grenade fireball/smoke explosion.
                        queue_rel(&ReliableMsg::Explosion { player_id, exp_type: 0, at }, &mut reliable);
                        last_event = "Sent visible fireball explosion 10 m ahead".into();
                    }
                }
                BotAction::SetDowned(d) => {
                    downed = d;
                    following = false;
                    drive_mode = DriveMode::Manual;
                    auto_demo = false;
                    last_event = if d { "Bot downed (crouch beside bot for 4 s to test revive)" } else { "Bot stood up (HP 200)" }.into();
                }
                BotAction::SetWanted(lvl) => {
                    if connected {
                        wanted_level = lvl.min(6);
                        // Epoch 0 with level 0 asks coop-server for an explicit party-wide clear.
                        let report_epoch = if wanted_level == 0 { 0 } else { wanted_epoch };
                        queue_rel(&ReliableMsg::WantedReport { level: wanted_level, epoch: report_epoch }, &mut reliable);
                        last_event = if wanted_level == 0 {
                            "Cleared party wanted level (0★)".into()
                        } else {
                            format!("Reported party wanted level {wanted_level}★")
                        };
                    }
                }
                BotAction::PlaceWaypoint => {
                    if connected {
                        queue_rel(&ReliableMsg::Waypoint { player_id, active: true, x: pos[0], y: pos[1], z: pos[2] }, &mut reliable);
                        last_event = "Placed shared waypoint at bot position".into();
                    }
                }
                BotAction::SetSimLatencyMs(ms) => {
                    outq.delay_ms = ms;
                    last_event = format!("Simulated outbound latency: {ms} ms");
                }
                BotAction::StartRecording => {
                    if replaying {
                        replay_anim.stop_replay();
                        live_anim_needs_epoch_bump = true;
                    }
                    recorded.clear();
                    rec_source_player_id = None;
                    rec_last_at = None;
                    rec_last_ps_time_ms = None;
                    rec_skipped_dt_ms = 0;
                    rec_skipped_shots = 0;
                    pending_rec = None;
                    rec_last_shots = None;
                    recording = true;
                    replaying = false;
                    replay_frame = None;
                    replay_wrapped = false;
                    last_event = "Recording real player movement & Option B layers...".into();
                }
                BotAction::StopRecording => {
                    recording = false;
                    rec_source_player_id = None;
                    if let Some((ps, shots_delta, _)) = pending_rec.take()
                        && recorded.len() < MAX_RECORDING_FRAMES
                    {
                        let dt_ms = rec_skipped_dt_ms.max(TICK_MS as u32);
                        recorded.push(record_frame(
                            &ps,
                            dt_ms,
                            shots_delta.saturating_add(rec_skipped_shots),
                            &vehicles,
                            (last_real_veh_model, last_real_veh_kind),
                        ));
                    }
                    recorded = clean_replay_frames(&recorded);
                    if !recorded.is_empty() {
                        let anim_n = recorded.iter().filter(|f| !f.anim.is_empty()).count();
                        match save_recording(&rec_path, &recorded) {
                            Ok(()) if anim_n > 0 => {
                                last_event = format!("Saved {} frames (LCRBOT06, {anim_n} Option B anim)", recorded.len());
                            }
                            Ok(()) => {
                                last_event = format!("Saved {} recorded frames (Fallback A)", recorded.len());
                            }
                            Err(e) => last_event = e,
                        }
                    } else {
                        last_event = "Stopped recording (0 frames captured)".into();
                    }
                }
                BotAction::StartReplay => {
                    if recorded.is_empty()
                        && let Ok(loaded) = load_recording(&rec_path)
                    {
                        recorded = clean_replay_frames(&loaded);
                    }
                    if !recorded.is_empty() {
                        if connected
                            && let Some(old_id) = replay_vehicle_to_despawn(replay_veh_id, player_id, &vehicles, real_player.as_ref())
                        {
                            queue_rel(&ReliableMsg::VehicleDespawn { net_id: old_id }, &mut reliable);
                            vehicles.remove(&old_id);
                            if bot_veh_id == old_id {
                                bot_veh_id = 0;
                            }
                            replay_veh_id = 0;
                        }
                        recording = false;
                        rec_source_player_id = None;
                        pending_rec = None;
                        following = false;
                        deck_ride = None;
                        drive_mode = DriveMode::Manual;
                        auto_demo = false;
                        replaying = true;
                        pending_replay_spawn = false;
                        replay_timeline.reset();
                        replay_anim.start_replay();
                        live_anim_needs_epoch_bump = true;
                        replay_frame = None;
                        replay_wrapped = false;
                        let anim_n = recorded.iter().filter(|f| !f.anim.is_empty()).count();
                        last_event = if anim_n > 0 {
                            format!("Replaying {} frames at 1.00x (LCRBOT06 Option B, {anim_n}f)", recorded.len())
                        } else {
                            format!("Replaying {} frames at 1.00x (legacy Fallback A)", recorded.len())
                        };
                    } else {
                        last_event = "No recording found — click Record first".into();
                    }
                }
                BotAction::StopReplay => {
                    if replaying {
                        replay_anim.stop_replay();
                        live_anim_needs_epoch_bump = true;
                    }
                    replaying = false;
                    pending_replay_spawn = false;
                    replay_frame = None;
                    replay_wrapped = false;
                    deck_ride = None;
                    if connected
                        && let Some(old_id) = replay_vehicle_to_despawn(replay_veh_id, player_id, &vehicles, real_player.as_ref())
                    {
                        queue_rel(&ReliableMsg::VehicleDespawn { net_id: old_id }, &mut reliable);
                        vehicles.remove(&old_id);
                        if bot_veh_id == old_id {
                            bot_veh_id = 0;
                        }
                        replay_veh_id = 0;
                        last_event = format!("Stopped replay (cleaned up vehicle #{old_id})");
                    } else {
                        last_event = "Stopped replay".into();
                    }
                }
                BotAction::SetGamepadTarget(target) => {
                    gamepad_router.set_target(target);
                    last_event = match target {
                        GamepadTarget::Bot => "Gamepad -> BOT (local Player muted)".into(),
                        GamepadTarget::Player => "Gamepad -> PLAYER (Bot ignores gamepad)".into(),
                    };
                }
                BotAction::SelectGamepad(idx) => {
                    gamepad_index = idx;
                    gamepad_reader = idx.map(LinuxGamepadReader::start);
                    if idx.is_none() {
                        gamepad_router.set_target(GamepadTarget::Player);
                    }
                    last_event = match idx {
                        Some(i) => format!("Listening on /dev/input/js{i}"),
                        None => "Gamepad disabled (Control: Player)".into(),
                    };
                }
                BotAction::SetSimulateOpenWorld(on) => {
                    if on && !sim_open_world {
                        sim_open_world = true;
                        sim_world = SimWorldBubble::new();
                        last_sim_world = now.checked_sub(Duration::from_millis(200)).unwrap_or(now);
                        if connected {
                            queue_rel(
                                &ReliableMsg::ActivityCmd { action: activity::ACTION_CLAIM_SIM_OWNER, kind: 0, param: 1 },
                                &mut reliable,
                            );
                        }
                        last_event = "Simulate Open World ON (4 cars + 8 NPCs streaming as Zone Owner)".into();
                    } else if !on && sim_open_world {
                        sim_open_world = false;
                        if connected {
                            let (peds, vehicles) = sim_world.all_ids();
                            if !peds.is_empty() || !vehicles.is_empty() {
                                queue_rel(
                                    &ReliableMsg::PopDespawn {
                                        pop_epoch: sim_pop_epoch,
                                        reason: coop_proto::pop_despawn_reason::EXPLICIT_OWNER,
                                        peds,
                                        vehicles,
                                    },
                                    &mut reliable,
                                );
                            }
                            queue_rel(
                                &ReliableMsg::ActivityCmd { action: activity::ACTION_CLAIM_SIM_OWNER, kind: 0, param: 0 },
                                &mut reliable,
                            );
                        }
                        last_event = "Simulate Open World OFF (released Zone Owner)".into();
                    }
                }
                BotAction::ActivityCmd { action, kind, param } => {
                    if connected {
                        queue_rel(&ReliableMsg::ActivityCmd { action, kind, param }, &mut reliable);
                        last_event = format!("Sent activity cmd (action={action}, kind={kind})");
                    }
                }
            }
        }

        // 4. Advance kinematics at 30 Hz, refresh IPC mute flag, and emit state packets.
        if last_tick.elapsed() >= Duration::from_millis(TICK_MS) {
            let dt = last_tick.elapsed().as_secs_f32().clamp(0.005, 0.1);
            last_tick = now;

            // Keep live IPC `mute_local_input` synchronized with exclusive gamepad target.
            if ipc_handle.is_none() {
                ipc_handle = Ipc::open_existing(&ipc_path).ok();
            }
            let bot_in_vehicle = bot_veh_id != 0;
            cam_orbit = if gamepad_router.target() == GamepadTarget::Bot {
                step_cam_orbit(cam_orbit, gp.look_x, gp.look_y, bot_in_vehicle, dt)
            } else {
                (0.0, 0.0)
            };
            if let Some(ipc) = &ipc_handle {
                ipc.set_mute_local_input(gamepad_router.target() == GamepadTarget::Bot);
                ipc.set_bot_cam_orbit(cam_orbit.0, cam_orbit.1);
            }
            let local_snap = ipc_handle.as_ref().and_then(|i| i.read_local());
            let pop_local = ipc_handle.as_ref().and_then(|i| i.read_pop_local_boxed());

            // The driver-seat claim: re-ask while the wheel is free, ride along only when
            // you actually drive, get out cleanly if the server never hands it over.
            let owns_now = bot_veh_id != 0 && vehicles.get(&bot_veh_id).is_some_and(|v| v.owner_id == player_id);
            match driver_claim.step(bot_veh_id, bot_seat, owns_now, player_drives(real_player.as_ref(), bot_veh_id), now_ms) {
                ClaimStep::Idle | ClaimStep::Wait => {}
                ClaimStep::Resend => {
                    if connected {
                        queue_rel(&ReliableMsg::VehicleRequestControl { net_id: bot_veh_id, seat: DRIVER_SEAT }, &mut reliable);
                    }
                }
                ClaimStep::Passenger => {
                    bot_seat = 0;
                    drive_mode = DriveMode::Manual;
                    car_kin = VehicleKinematics::default();
                    last_event = format!("You drive car #{bot_veh_id}: Bot rides as front passenger");
                }
                ClaimStep::GiveUp => {
                    let id = bot_veh_id;
                    drive_mode = DriveMode::Manual;
                    pending_drive_to_me = false;
                    car_kin = VehicleKinematics::default();
                    let (dx, dy) = exit_door_offset(bot_seat, heading);
                    pos[0] += dx;
                    pos[1] += dy;
                    vel = [0.0; 3];
                    bot_veh_id = 0;
                    bot_seat = DRIVER_SEAT;
                    last_event = format!("Car #{id}: the server never handed over the wheel; Bot got out");
                }
            }
            let bot_owns_vehicle = bot_veh_id != 0 && vehicles.get(&bot_veh_id).is_some_and(|v| v.owner_id == player_id);
            let bot_veh_wheeled = bot_veh_id != 0 && vehicles.get(&bot_veh_id).is_none_or(|v| v.kind.on_wheels());

            let trigger_throttle = gp.rt - gp.lt;
            let gp_forward = if bot_owns_vehicle && trigger_throttle.abs() > 0.05 { trigger_throttle } else { gp.move_y };
            let forward_in = (kb.forward + gp_forward).clamp(-1.0, 1.0);
            let strafe_in = (kb.strafe + gp.move_x).clamp(-1.0, 1.0);
            // On foot the right stick turns the Bot; in a vehicle it orbits the camera.
            let turn_in = (kb.turn + if bot_veh_id == 0 { gp.look_x } else { 0.0 }).clamp(-1.0, 1.0);
            let sprint_in = kb.sprint || gp.sprint;
            let handbrake_in = kb.handbrake || (gp.rb_held && !gp.select_held);
            let manual_active = forward_in.abs() > 0.05 || strafe_in.abs() > 0.05 || turn_in.abs() > 0.05;
            if manual_active {
                following = false;
                drive_mode = DriveMode::Manual;
                pending_drive_to_me = false;
                auto_demo = false;
                replaying = false;
            }

            // Hands-free Auto-Demo sequence: walk -> jump -> crouch -> car circle -> drive to pickup.
            let mut demo_fwd: f32 = 0.0;
            if auto_demo && !paused && !downed {
                demo_elapsed_s += dt;
                if demo_elapsed_s < 4.0 {
                    crouching = false;
                    demo_fwd = if demo_elapsed_s < 2.0 { 0.85 } else { -0.85 };
                    if demo_stage != 1 {
                        demo_stage = 1;
                        last_event = "Auto-Demo: walking".into();
                    }
                } else if demo_elapsed_s < 6.6 {
                    if demo_stage < 2 {
                        demo_stage = 2;
                        jump_until = Some(now + Duration::from_millis(550));
                        last_event = "Auto-Demo: jump 1".into();
                    } else if demo_elapsed_s >= 5.3 && demo_stage < 3 {
                        demo_stage = 3;
                        jump_until = Some(now + Duration::from_millis(550));
                        last_event = "Auto-Demo: jump 2".into();
                    }
                } else if demo_elapsed_s < 9.5 {
                    let want_crouch = demo_elapsed_s < 8.6;
                    if crouching != want_crouch {
                        crouching = want_crouch;
                        last_event = if crouching { "Auto-Demo: crouch" } else { "Auto-Demo: stand up" }.into();
                    }
                } else if demo_elapsed_s < 11.5 {
                    crouching = false;
                    if demo_stage < 4 {
                        demo_stage = 4;
                        if bot_veh_id == 0 && connected && pending_reg_tag.is_none() {
                            let spawn_pos = real_player.map_or(beside_point(pos, heading, 6.0), |rp| beside_point(rp.pos, rp.heading, 8.0));
                            let spawn_h = real_player.map_or(heading, |rp| rp.heading);
                            let tag = (u32::from(player_id) << 24) | next_reg_tag;
                            next_reg_tag = next_reg_tag.wrapping_add(1).max(1);
                            pending_reg_tag = Some(tag);
                            queue_rel(
                                &ReliableMsg::VehicleRegister {
                                    tag,
                                    model: last_real_veh_model,
                                    kind: last_real_veh_kind,
                                    pos: spawn_pos,
                                    heading: spawn_h,
                                    promoted_pop_net_id: 0,
                                },
                                &mut reliable,
                            );
                            last_event = "Auto-Demo: spawning shared car".into();
                        }
                    }
                } else if demo_elapsed_s < 23.0 {
                    if bot_owns_vehicle && drive_mode != DriveMode::Circle {
                        drive_mode = DriveMode::Circle;
                        circle_center = [pos[0] + CIRCLE_RADIUS_M * heading.cos(), pos[1] + CIRCLE_RADIUS_M * heading.sin(), pos[2]];
                        circle_angle = (pos[1] - circle_center[1]).atan2(pos[0] - circle_center[0]);
                        last_event = "Auto-Demo: driving smooth car loop".into();
                    }
                } else if demo_elapsed_s < 30.0 {
                    if bot_owns_vehicle && drive_mode != DriveMode::DriveToMe {
                        drive_mode = DriveMode::DriveToMe;
                        last_event = "Auto-Demo: pulling up beside you".into();
                    }
                } else {
                    demo_elapsed_s = 0.0;
                    demo_stage = 0;
                }
            }

            let mut move_speed: f32 = 0.0;
            let mut flags: u16 = 0;

            // Aim (`LT` / `K`) with the pistol on foot; choreographed attacks (`Punch Me`,
            // `Shoot Me`, `RT`/`X`/`J`) drive the Bot's feet, facing, flags and impacts.
            let on_foot = bot_veh_id == 0 && deck_ride.is_none() && !paused && !downed;
            let aim_held = on_foot && bot_weapon == BotWeapon::Pistol && (kb.aim || gp.lt >= 0.5);
            if aim_held {
                aim_since_ms.get_or_insert(now_ms);
            } else {
                aim_since_ms = None;
            }
            if !on_foot {
                combat = BotCombatAction::Idle;
                climb.cancel();
            }
            let manual_walk = forward_in.abs() > 0.05 || strafe_in.abs() > 0.05;
            if manual_walk {
                climb.cancel();
            }
            let jumping_now = jump_until.is_some_and(|t| now < t);
            if smoking
                && scenario_should_cancel(
                    manual_walk || following || auto_demo || replaying,
                    on_foot,
                    crouching,
                    jumping_now,
                    climb.is_active(),
                    !combat.is_idle(),
                    aim_held || bot_weapon == BotWeapon::Pistol,
                )
            {
                smoking = false;
                if manual_walk {
                    last_event = "Scenario exited (walking)".into();
                }
            }
            let player_pos = real_player.map(|rp| rp.pos);
            let locked_on = aim_held && player_pos.is_some_and(|p| aim_lock_on(pos, heading, p));
            let combat_out = combat.step(now_ms, pos, heading, player_pos);
            if let Some(ev) = combat_out.event {
                last_event = ev.into();
            }
            if let Some(kind) = combat_out.impact
                && connected
                && real_player_id != 0
            {
                let at = player_pos.unwrap_or(pos);
                let (damage, weapon, bone) = match kind {
                    ImpactKind::Bullet => (BULLET_DAMAGE, WEAPON_PISTOL, 24818),
                    _ => (MELEE_DAMAGE, 0, 31086),
                };
                queue_rel(&ReliableMsg::Impact(Impact { target_id: real_player_id, attacker_id: player_id, kind, damage, weapon, bone, at }), &mut reliable);
                last_event = format!("{} Impact ({damage} dmg) -> Player #{real_player_id}", if kind == ImpactKind::Bullet { "Bullet" } else { "Melee" });
            }
            if combat_out.shot {
                shots = shots.wrapping_add(1);
            }
            let face_point = combat_out.face.or_else(|| locked_on.then_some(player_pos).flatten());
            if let Some(f) = face_point {
                let dx = f[0] - pos[0];
                let dy = f[1] - pos[1];
                if dx.hypot(dy) > 0.1 {
                    heading = (-dx).atan2(dy).rem_euclid(std::f32::consts::TAU);
                }
            }
            if combat_out.lunge_m > 0.0 {
                pos = beside_point(pos, heading, combat_out.lunge_m);
            }
            let combat_drives_feet = combat_out.run_to.is_some() || combat_out.hold_still;
            if combat_drives_feet {
                following = false;
            }

            if paused {
                flags |= pflag::PAUSED;
                car_kin = VehicleKinematics::default();
                if let Some(dr) = &mut deck_ride {
                    if let Some(v) = vehicles.get(&dr.vehicle_net_id) {
                        let (wp, wv, wh, _) = dr.step(v, 0.0, 0.0, 0.0, 0.0);
                        pos = wp;
                        vel = wv;
                        heading = wh;
                    } else {
                        deck_ride = None;
                        vel = [0.0; 3];
                    }
                } else {
                    vel = [0.0; 3];
                }
            } else if downed {
                flags |= pflag::DEAD;
                car_kin = VehicleKinematics::default();
                if let Some(dr) = &mut deck_ride {
                    if let Some(v) = vehicles.get(&dr.vehicle_net_id) {
                        let (wp, wv, wh, _) = dr.step(v, 0.0, 0.0, 0.0, 0.0);
                        pos = wp;
                        vel = wv;
                        heading = wh;
                    } else {
                        deck_ride = None;
                        vel = [0.0; 3];
                    }
                } else {
                    vel = [0.0; 3];
                }
            } else if replaying && !recorded.is_empty() {
                replay_wrapped = false;
                if let Some((f, shot_delta, wrapped)) = replay_timeline.step(&recorded, f64::from(dt) * 1000.0) {
                    replay_wrapped = wrapped;
                    pos = f.pos;
                    vel = f.vel;
                    heading = f.heading;
                    move_speed = f.move_speed;
                    shots = shots.wrapping_add(shot_delta);
                    replay_frame = Some(f);
                    if f.in_vehicle && bot_veh_id == 0 && pending_reg_tag.is_none() && connected {
                        let m = if f.vehicle_model != 0 { f.vehicle_model } else { DEFAULT_BOT_VEHICLE_MODEL };
                        // Offset spawn slightly if a teammate's vehicle of the same model sits
                        // within server dedup range so replay gets its own vehicle cleanly.
                        let mut spawn_pos = f.vehicle_pos;
                        if spawn_pos == [0.0; 3] {
                            spawn_pos = f.pos;
                        }
                        if vehicles.values().any(|v| v.owner_id != player_id && v.model == m && dist3(v.pos, spawn_pos) < 4.5) {
                            spawn_pos[0] += 5.0 * f.heading.cos();
                            spawn_pos[1] += 5.0 * f.heading.sin();
                        }
                        match plan_replay_vehicle(replay_veh_id, m, f.vehicle_kind, player_id, &vehicles, real_player.as_ref()) {
                            ReplayVehiclePlan::Reuse(existing_id) => {
                                bot_veh_id = existing_id;
                                bot_seat = DRIVER_SEAT;
                            }
                            ReplayVehiclePlan::DespawnAndSpawn(old_id) => {
                                queue_rel(&ReliableMsg::VehicleDespawn { net_id: old_id }, &mut reliable);
                                vehicles.remove(&old_id);
                                replay_veh_id = 0;
                                let tag = (u32::from(player_id) << 24) | next_reg_tag;
                                next_reg_tag = next_reg_tag.wrapping_add(1).max(1);
                                pending_reg_tag = Some(tag);
                                pending_replay_spawn = true;
                                queue_rel(
                                    &ReliableMsg::VehicleRegister {
                                        tag,
                                        model: m,
                                        kind: f.vehicle_kind,
                                        pos: spawn_pos,
                                        heading: f.heading,
                                        promoted_pop_net_id: 0,
                                    },
                                    &mut reliable,
                                );
                            }
                            ReplayVehiclePlan::SpawnNew => {
                                let tag = (u32::from(player_id) << 24) | next_reg_tag;
                                next_reg_tag = next_reg_tag.wrapping_add(1).max(1);
                                pending_reg_tag = Some(tag);
                                pending_replay_spawn = true;
                                queue_rel(
                                    &ReliableMsg::VehicleRegister {
                                        tag,
                                        model: m,
                                        kind: f.vehicle_kind,
                                        pos: spawn_pos,
                                        heading: f.heading,
                                        promoted_pop_net_id: 0,
                                    },
                                    &mut reliable,
                                );
                            }
                        }
                    } else if !f.in_vehicle && bot_veh_id != 0 {
                        bot_veh_id = 0;
                    }
                }
                if let Some(f) = replay_frame {
                    // Swings, climbs, scenarios, aim, crouch, jumps, sprint as recorded; a deck only
                    // while the recorded boat still exists in this session (never stick to a bike).
                    flags |= f.flags & REPLAY_KEPT_FLAGS & !pflag::ON_DECK;
                    if f.flags & pflag::ON_DECK != 0
                        && bot_veh_id == 0
                        && vehicles.get(&f.deck_vehicle_net_id).is_some_and(|v| v.kind == VehicleKind::Boat)
                    {
                        flags |= pflag::ON_DECK;
                    }
                }
            } else if let Some(mut dr) = deck_ride {
                if let Some(v) = vehicles.get(&dr.vehicle_net_id) {
                    let (wp, wv, wh, walk_spd) = dr.step(v, forward_in, strafe_in, turn_in, dt);
                    pos = wp;
                    vel = wv;
                    heading = wh;
                    move_speed = walk_spd;
                    deck_ride = Some(dr);
                } else {
                    let gone_id = dr.vehicle_net_id;
                    deck_ride = None;
                    vel = [0.0; 3];
                    last_event = format!("Deck vehicle #{gone_id} no longer active");
                }
            } else if bot_owns_vehicle && drive_mode == DriveMode::Circle {
                let (npos, nvel, nh, nangle) = step_circle_drive_dynamic(circle_center, circle_angle, CIRCLE_RADIUS_M, cruise_speed_ms, &mut car_kin, dt);
                pos = npos;
                vel = nvel;
                heading = nh;
                circle_angle = nangle;
                move_speed = car_kin.speed.abs();
                if bot_veh_wheeled {
                    let z_hint = sample_ground_z_hint(pos, local_snap.as_ref(), pop_local.as_deref(), real_player.as_ref());
                    pos[2] = slew_ground_z(pos[2], z_hint, move_speed, dt);
                    circle_center[2] = pos[2];
                }
            } else if bot_owns_vehicle && drive_mode == DriveMode::CruiseStraight {
                let (npos, nvel, nh, spd) = step_vehicle_drive_smooth(pos, heading, &mut car_kin, 1.0, 0.0, cruise_speed_ms, false, dt);
                pos = npos;
                vel = nvel;
                heading = nh;
                move_speed = spd;
                if bot_veh_wheeled {
                    let z_hint = sample_ground_z_hint(pos, local_snap.as_ref(), pop_local.as_deref(), real_player.as_ref());
                    pos[2] = slew_ground_z(pos[2], z_hint, move_speed, dt);
                }
            } else if bot_owns_vehicle && drive_mode == DriveMode::DriveToMe {
                if let Some(rp) = real_player {
                    let pickup = beside_point(rp.pos, rp.heading + std::f32::consts::FRAC_PI_2, 4.0);
                    let (npos, nvel, nh, spd, arrived) = step_drive_to_target(pos, heading, &mut car_kin, pickup, cruise_speed_ms.min(14.0), dt);
                    pos = npos;
                    vel = nvel;
                    heading = nh;
                    move_speed = spd;
                    if bot_veh_wheeled {
                        let z_hint = sample_ground_z_hint(pos, local_snap.as_ref(), pop_local.as_deref(), real_player.as_ref());
                        pos[2] = slew_ground_z(pos[2], z_hint, move_speed, dt);
                    }
                    if arrived {
                        drive_mode = DriveMode::Manual;
                        last_event = "Arrived 4 m beside you (handbrake on — hop in!)".into();
                    }
                }
            } else if bot_owns_vehicle {
                let speed_cap = if sprint_in { CAR_BOOST_SPEED_MS } else { cruise_speed_ms.max(CAR_CRUISE_DEFAULT_MS) };
                let (npos, nvel, nh, spd) = step_vehicle_dynamics(pos, heading, &mut car_kin, forward_in, strafe_in, speed_cap, sprint_in, handbrake_in, dt);
                pos = npos;
                vel = nvel;
                heading = nh;
                move_speed = spd;
                if bot_veh_wheeled {
                    let z_hint = sample_ground_z_hint(pos, local_snap.as_ref(), pop_local.as_deref(), real_player.as_ref());
                    pos[2] = slew_ground_z(pos[2], z_hint, move_speed, dt);
                }
            } else if bot_veh_id != 0 {
                // Riding as passenger in another player's shared vehicle: track its position cleanly.
                if let Some(v) = vehicles.get(&bot_veh_id) {
                    pos = v.pos;
                    vel = v.vel;
                    heading = v.rot[2];
                    move_speed = vel[0].hypot(vel[1]);
                } else if let Some(rp) = real_player.filter(|rp| rp.vehicle_net_id == bot_veh_id) {
                    pos = rp.pos;
                    vel = rp.vel;
                    heading = rp.heading;
                    move_speed = vel[0].hypot(vel[1]);
                }
            } else if bot_veh_id == 0
                && let Some((npos, nvel, spd)) = climb.step(now_ms, pos, heading, dt)
            {
                pos = npos;
                vel = nvel;
                move_speed = spd;
                flags |= pflag::CLIMBING;
                let z_hint = sample_ground_z_hint(pos, local_snap.as_ref(), pop_local.as_deref(), real_player.as_ref());
                pos[2] = slew_ground_z(pos[2], z_hint, move_speed, dt);
            } else if bot_veh_id == 0 && following {
                if let Some(rp) = real_player {
                    let goal = beside_point(rp.pos, rp.heading + std::f32::consts::PI, 3.0);
                    let (npos, nvel, nh, spd) = step_follow(pos, heading, goal, dt);
                    pos = npos;
                    vel = nvel;
                    heading = nh;
                    move_speed = spd;
                    if spd > 4.5 {
                        flags |= pflag::SPRINT;
                    }
                }
            } else if bot_veh_id == 0 && combat_drives_feet {
                if let Some(goal) = combat_out.run_to {
                    let d = dist2d(pos, goal);
                    let step_m = (PUNCH_RUN_SPEED_MS * dt).min(d);
                    if d > 0.01 {
                        let dir = [(goal[0] - pos[0]) / d, (goal[1] - pos[1]) / d];
                        pos[0] += dir[0] * step_m;
                        pos[1] += dir[1] * step_m;
                        vel = [dir[0] * PUNCH_RUN_SPEED_MS, dir[1] * PUNCH_RUN_SPEED_MS, 0.0];
                        move_speed = PUNCH_RUN_SPEED_MS;
                        if face_point.is_none() {
                            heading = (-dir[0]).atan2(dir[1]).rem_euclid(std::f32::consts::TAU);
                        }
                    } else {
                        vel = [0.0; 3];
                    }
                } else {
                    vel = [0.0; 3];
                }
                let z_hint = sample_ground_z_hint(pos, local_snap.as_ref(), pop_local.as_deref(), real_player.as_ref());
                pos[2] = slew_ground_z(pos[2], z_hint, move_speed, dt);
            } else if bot_veh_id == 0 {
                let eff_fwd = if demo_fwd.abs() > 0.01 { demo_fwd } else { forward_in };
                let ref_heading = resolve_on_foot_ref_heading(
                    gamepad_router.target(),
                    heading,
                    real_player.map(|rp| rp.heading),
                    demo_fwd.abs() > 0.01,
                    &mut bot_cam_ref_heading,
                    eff_fwd,
                    strafe_in,
                    turn_in,
                    dt,
                );
                let (npos, nvel, nh, spd) = step_on_foot_relative(pos, vel, heading, ref_heading, eff_fwd, strafe_in, turn_in, sprint_in, dt);
                pos = npos;
                vel = nvel;
                heading = nh;
                move_speed = spd;
                let z_hint = sample_ground_z_hint(pos, local_snap.as_ref(), pop_local.as_deref(), real_player.as_ref());
                pos[2] = slew_ground_z(pos[2], z_hint, move_speed, dt);
                if sprint_in && spd > 0.2 {
                    flags |= pflag::SPRINT;
                }
            }

            if smoking && on_foot {
                vel = [0.0; 3];
                move_speed = 0.0;
                flags |= pflag::SCENARIO;
            }
            if crouching && bot_veh_id == 0 {
                flags |= pflag::CROUCH;
            }
            if jump_until.is_some_and(|t| now < t) && bot_veh_id == 0 {
                flags |= pflag::JUMPING;
            }
            if bot_veh_id == 0 {
                flags |= combat_out.flags & (pflag::MELEE | pflag::AIM);
                if aim_held {
                    flags |= pflag::AIM;
                }
            }
            if bot_veh_id != 0 {
                flags |= pflag::IN_VEHICLE;
            }

            let active_model_key = if custom_model_key != 0 {
                custom_model_key
            } else {
                match role {
                    Protagonist::Primary => PRIMARY_MODEL_KEY,
                    Protagonist::Secondary => SECONDARY_MODEL_KEY,
                    Protagonist::Any => EXTRA_NPC_MODEL_KEY,
                }
            };

            if connected {
                let model_key = active_model_key;
                let at_player = locked_on
                    || matches!(combat, BotCombatAction::ShootBurst { at_player: true, .. } | BotCombatAction::ShootFollow { at_player: true, .. })
                    || (combat_out.armed && combat_out.face.is_some());
                let aim_at = match real_player {
                    Some(rp) if at_player => [rp.pos[0], rp.pos[1], rp.pos[2] + 0.35],
                    _ => {
                        let ahead = beside_point(pos, heading, 30.0);
                        [ahead[0], ahead[1], pos[2] + 1.2]
                    }
                };
                let punching = matches!(combat, BotCombatAction::PunchApproach { .. } | BotCombatAction::PunchSwing { .. });
                let armed_now = !punching
                    && !smoking
                    && !climb.is_active()
                    && (bot_weapon == BotWeapon::Pistol || combat_out.armed || weapon_until.is_some_and(|t| now < t));
                // Replaying: the recorded weapon, aim, seat, deck and scenario/melee hash, never the
                // Bot's own defaults.
                let replay_now = if replaying { replay_frame } else { None };
                let mut ps = PlayerState {
                    player_id,
                    seq: state_seq,
                    time_ms: now_ms as u32,
                    pos,
                    vel,
                    heading,
                    flags,
                    weapon_hash: match replay_now {
                        Some(f) => f.weapon_hash,
                        None if armed_now && bot_veh_id == 0 => WEAPON_PISTOL,
                        None => 0,
                    },
                    health: if downed { 0 } else { 200 },
                    max_health: 200,
                    move_speed,
                    model_key,
                    outfit_hash: 0,
                    shots,
                    aim_at: replay_now.map_or(aim_at, |f| f.aim_at),
                    vehicle_net_id: bot_veh_id,
                    seat: match replay_now {
                        Some(f) if bot_veh_id != 0 && f.in_vehicle && bot_owns_vehicle => f.seat,
                        _ if bot_veh_id != 0 => bot_seat,
                        _ => DRIVER_SEAT,
                    },
                    deck_offset: [0.0; 3],
                    move_sub: replay_now.map_or(0, |f| f.move_sub & coop_proto::mflag::KNOWN),
                    scenario_hash: bot_carried_hash(
                        flags,
                        replay_now.map_or(0, |f| f.move_sub & coop_proto::mflag::KNOWN),
                        replay_now.map(|f| f.scenario_hash),
                    ),
                    tasks: replay_now.map_or(coop_proto::TaskSig::default(), |f| f.tasks),
                    anim: coop_proto::anim::AnimWireSnapshot::default(),
                };
                if let Some(f) = replay_now
                    && flags & pflag::ON_DECK != 0
                {
                    ps.vehicle_net_id = f.deck_vehicle_net_id;
                    ps.seat = DECK_SEAT;
                    ps.deck_offset = f.deck_offset;
                }
                if let Some(dr) = &deck_ride {
                    dr.apply_to_player_state(&mut ps);
                }
                // Populate Option B layered animation snapshot:
                // - During LCRBOT06 replay: project recorded Option B snapshots via ReplayAnimProjector
                //   (coherent epoch on start/loop, monotonic elapsed_ms, pause freeze, clean cancel).
                // - During legacy LCRBOT01..05 replay: strictly empty (Fallback A, zero invented data).
                // - After StopReplay: brief explicit cancellation tail, then bump epoch for live TestBot.
                // - During live TestBot: drive SenderAnimTracker directly from the Bot's live state.
                ps.anim = if replaying {
                    prev_live_shots = Some(ps.shots);
                    prev_live_smoking = false;
                    if let Some(f) = replay_now {
                        replay_anim.project_replay(
                            &f,
                            replay_timeline.idx,
                            replay_timeline.offset_ms,
                            replay_wrapped,
                            ps.flags,
                            ps.has(pflag::IN_VEHICLE) && ps.vehicle_net_id != 0,
                            paused,
                            downed,
                        )
                    } else {
                        AnimWireSnapshot::default()
                    }
                } else if let Some(cancel_snap) = replay_anim.step_stop_tail() {
                    prev_live_shots = Some(ps.shots);
                    prev_live_smoking = false;
                    cancel_snap
                } else {
                    if live_anim_needs_epoch_bump {
                        let ep = replay_anim.bump_epoch();
                        live_anim_tracker.reset(ep);
                        live_anim_needs_epoch_bump = false;
                    }
                    let mut obs = LocalAnimObservation::from_beta1_player_state(&ps, prev_live_shots);
                    obs.full_abrupt_cancel |= prev_live_smoking && !smoking && (punching || armed_now || crouching);
                    prev_live_shots = Some(ps.shots);
                    prev_live_smoking = smoking;
                    let snap = live_anim_tracker.step(now_ms, &obs);
                    let wire = AnimWireSnapshot::from_snapshot(&snap);
                    if paused && !wire.is_paused() {
                        wire.freeze_for_pause()
                    } else if wire.is_well_formed() {
                        wire
                    } else {
                        AnimWireSnapshot::default()
                    }
                };
                replay_wrapped = false;
                last_sent_anim_v2 = !ps.anim.is_empty();
                state_seq = state_seq.wrapping_add(1);
                send_unrel(player_id, &UnreliableMsg::PlayerState(ps), &mut wire_seq, &mut outq, now);
                if let Some(f) = replay_now
                    && !f.in_vehicle
                    && bot_veh_id == 0
                    && f.pose.active != 0
                    && f.pose.count > 0
                {
                    let pose = f.pose.to_proto(player_id, pose_seq, now_ms as u32);
                    pose_seq = pose_seq.wrapping_add(1);
                    send_unrel(player_id, &UnreliableMsg::PedPose(pose), &mut wire_seq, &mut outq, now);
                }

                if bot_owns_vehicle {
                    // Replaying a ride: the real engine state recorded (suspension pitch/roll, wheel
                    // steer, yaw rate), not the Bot's synthetic kinematics.
                    let vs = match replay_now.filter(|f| f.in_vehicle) {
                        Some(f) => f.vehicle_state(bot_veh_id, player_id, veh_seq, now_ms as u32),
                        None => car_kin.to_vehicle_state(bot_veh_id, player_id, veh_seq, now_ms as u32, pos, vel, heading),
                    };
                    veh_seq = veh_seq.wrapping_add(1);
                    if let Some(v) = vehicles.get_mut(&bot_veh_id) {
                        v.pos = vs.pos;
                        v.vel = vs.vel;
                        v.rot = vs.rot;
                        v.flags = vs.flags;
                    }
                    send_unrel(player_id, &UnreliableMsg::VehicleState(vs), &mut wire_seq, &mut outq, now);
                }

                // Cars the Bot parked (exited) stay shared and still: streamed at 2 Hz while it owns them.
                if now_ms.saturating_sub(last_parked_ms) >= 500 {
                    last_parked_ms = now_ms;
                    let parked: Vec<(u32, KnownVehicle)> = vehicles
                        .iter()
                        .filter(|(nid, v)| **nid != bot_veh_id && v.owner_id == player_id)
                        .map(|(&nid, v)| (nid, v.clone()))
                        .collect();
                    for (nid, v) in parked {
                        let vs = VehicleState {
                            net_id: nid,
                            owner_id: player_id,
                            seq: veh_seq,
                            time_ms: now_ms as u32,
                            pos: v.pos,
                            vel: [0.0; 3],
                            rot: v.rot,
                            flags: (v.flags | vflag::HANDBRAKE | vflag::ON_WHEELS) & !vflag::BRAKE_LIGHTS,
                            steer_i8: 0,
                            yaw_rate_mrad: 0,
                        };
                        veh_seq = veh_seq.wrapping_add(1);
                        send_unrel(player_id, &UnreliableMsg::VehicleState(vs), &mut wire_seq, &mut outq, now);
                    }
                }

                // Phase 4: stream simulated open-world bubble around the real player at 10 Hz.
                if sim_open_world && last_sim_world.elapsed() >= Duration::from_millis(100) {
                    let sim_dt = last_sim_world.elapsed().as_secs_f32().clamp(0.05, 0.25);
                    last_sim_world = now;
                    let (anchor, anchor_heading) = real_player.map_or((pos, heading), |rp| (rp.pos, rp.heading));
                    let street = if sim_world.corridor().is_none_or(|c| dist2d(c.origin, anchor) > SIM_RELATCH_M) {
                        nearest_street_lane(pop_local.as_deref(), anchor)
                    } else {
                        None
                    };
                    let ground = |at: [f32; 3]| sample_ground_z_hint(at, local_snap.as_ref(), pop_local.as_deref(), real_player.as_ref());
                    let (sim_vehs, sim_peds, despawn_peds, despawn_vehs) =
                        sim_world.step(anchor, anchor_heading, street, &ground, sim_dt, now_ms);
                    let anchor = sim_world.corridor().map_or(anchor, |c| c.origin);
                    if !despawn_peds.is_empty() || !despawn_vehs.is_empty() {
                        queue_rel(
                            &ReliableMsg::PopDespawn {
                                pop_epoch: sim_pop_epoch,
                                reason: coop_proto::pop_despawn_reason::EXPLICIT_OWNER,
                                peds: despawn_peds,
                                vehicles: despawn_vehs,
                            },
                            &mut reliable,
                        );
                    }
                    let (cx, cy) = sim_cell_of(anchor);
                    let seq = sim_pop_seq;
                    sim_pop_seq = sim_pop_seq.wrapping_add(1);
                    for batch in pop_veh_batches(sim_pop_epoch, cx, cy, seq, &sim_vehs) {
                        send_unrel(player_id, &batch, &mut wire_seq, &mut outq, now);
                    }
                    for batch in pop_ped_batches(sim_pop_epoch, cx, cy, seq, &sim_peds) {
                        send_unrel(player_id, &batch, &mut wire_seq, &mut outq, now);
                    }
                }
            }

            // 5. Pump reliable retransmits & ACKs.
            for frame in reliable.poll_sends(now_ms) {
                let bytes = seal_reliable(&key, player_id, run_id, wire_seq, &frame);
                wire_seq = wire_seq.wrapping_add(1);
                outq.push(now, bytes);
            }
            if let Some((ack, ack_bits)) = reliable.poll_standalone_ack(now_ms) {
                send_unrel(player_id, &UnreliableMsg::RelAck { ack, ack_bits }, &mut wire_seq, &mut outq, now);
            }

            // 6. Publish UI status.
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.status = BotStatus {
                running: true,
                connected,
                player_id,
                role,
                rtt_ms,
                pos,
                speed_ms: if deck_ride.is_some() { vel[0].hypot(vel[1]) } else { move_speed },
                heading_deg: heading.to_degrees().rem_euclid(360.0),
                in_vehicle: bot_veh_id != 0,
                vehicle_net_id: bot_veh_id,
                vehicle_owned: bot_owns_vehicle,
                on_deck: deck_ride.is_some(),
                deck_vehicle_net_id: deck_ride.map_or(0, |d| d.vehicle_net_id),
                deck_is_boat: deck_ride.is_some_and(|d| d.is_boat),
                deck_offset: deck_ride.map_or([0.0; 3], |d| d.deck_offset),
                following,
                drive_mode,
                cruise_speed_ms,
                auto_demo,
                crouching,
                climbing: climb.is_active(),
                smoking,
                paused,
                downed,
                revive_state,
                revive_pct,
                wanted_level,
                sim_latency_ms: outq.delay_ms,
                real_player_seen: real_player.is_some(),
                real_player_id,
                real_player_pos: real_player.map_or([0.0; 3], |rp| rp.pos),
                real_player_in_vehicle: real_player.is_some_and(|rp| rp.has(pflag::IN_VEHICLE) && rp.vehicle_net_id != 0),
                real_player_vehicle_net_id: real_player
                    .filter(|rp| rp.has(pflag::IN_VEHICLE))
                    .map_or(0, |rp| rp.vehicle_net_id),
                recording,
                recorded_frames: recorded.len(),
                recorded_anim_frames: recorded.iter().filter(|f| !f.anim.is_empty()).count(),
                replaying,
                replay_anim_v2_active: last_sent_anim_v2,
                replay_progress: (replay_timeline.idx, recorded.len()),
                gamepad_target: gamepad_router.target(),
                gamepad_index,
                gamepad_connected: gp_connected,
                sim_open_world,
                sim_pop_hits,
                weapon: bot_weapon,
                model_key: if connected { active_model_key } else { custom_model_key },
                last_event: last_event.clone(),
            };
        }

        outq.flush(now, &sock, addr);
        thread::sleep(Duration::from_millis(8));
    }

    // Always restore local player gamepad controls immediately on stop.
    if let Some(ipc) = &ipc_handle {
        ipc.set_mute_local_input(false);
    } else {
        clear_ipc_input_mute(&ipc_path);
    }

    // Clean goodbye on stop.
    if connected {
        let now = Instant::now();
        let now_ms = now.duration_since(start_instant).as_millis() as u64;
        if sim_open_world {
            let (peds, vehicles) = sim_world.all_ids();
            if !peds.is_empty() || !vehicles.is_empty() {
                queue_rel(
                    &ReliableMsg::PopDespawn {
                        pop_epoch: sim_pop_epoch,
                        reason: coop_proto::pop_despawn_reason::SESSION_RESET,
                        peds,
                        vehicles,
                    },
                    &mut reliable,
                );
            }
            queue_rel(
                &ReliableMsg::ActivityCmd { action: activity::ACTION_CLAIM_SIM_OWNER, kind: 0, param: 0 },
                &mut reliable,
            );
        }
        if bot_veh_id != 0 && vehicles.get(&bot_veh_id).is_some_and(|v| v.owner_id == player_id) {
            queue_rel(&ReliableMsg::VehicleDespawn { net_id: bot_veh_id }, &mut reliable);
        }
        if replay_veh_id != 0
            && replay_veh_id != bot_veh_id
            && let Some(old_id) = replay_vehicle_to_despawn(replay_veh_id, player_id, &vehicles, real_player.as_ref())
        {
            queue_rel(&ReliableMsg::VehicleDespawn { net_id: old_id }, &mut reliable);
        }
        queue_rel(&ReliableMsg::Goodbye { player_id }, &mut reliable);
        for frame in reliable.poll_sends(now_ms) {
            let bytes = seal_reliable(&key, player_id, run_id, wire_seq, &frame);
            wire_seq = wire_seq.wrapping_add(1);
            let _ = sock.send_to(&bytes, addr);
        }
    }
}

/// Moves `current` toward `target` by at most `max_delta`.
fn approach(current: f32, target: f32, max_delta: f32) -> f32 {
    let diff = target - current;
    if diff.abs() <= max_delta { target } else { current + diff.signum() * max_delta }
}

/// Shortest signed angle delta (`-pi..pi`).
fn angle_diff(from: f32, to: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    (to - from + 3.0 * PI).rem_euclid(TAU) - PI
}

/// Gently tracks the real player's Z height while nearby so the bot does not stay locked at a stale elevation on hills.
#[cfg_attr(not(test), allow(dead_code))]
pub fn track_ground_z(pos_z: f32, ref_pos: [f32; 3], cur_pos: [f32; 3], dt: f32) -> f32 {
    let xy = (ref_pos[0] - cur_pos[0]).hypot(ref_pos[1] - cur_pos[1]);
    if xy <= Z_TRACK_MAX_DIST_M && ref_pos[2].is_finite() {
        pos_z + (ref_pos[2] - pos_z) * (dt * 2.5).min(1.0)
    } else {
        pos_z
    }
}

pub const GROUND_Z_MAX_XY_M: f32 = 40.0;
pub const GROUND_Z_BLEND_WINDOW_M: f32 = 35.0;
pub const GROUND_Z_MAX_DZ_M: f32 = 18.0;
pub const GROUND_Z_MAX_VZ_MS: f32 = 4.0;
pub const GROUND_Z_SLEW_MS: f32 = 6.0;

/// Samples a live ground elevation `Z` hint near `pos` from grounded nearby references within `40 m` XY:
/// `local_snap` (when valid and not airborne), `real_player`, and grounded `PopVehSlot` / `PopPedSlot`
/// entries in `pop`, rejecting airborne entities (`|vz| > 4.0`) and overpasses/underpasses (`|dz| >= 18.0`).
pub fn sample_ground_z_hint(
    pos: [f32; 3],
    local_snap: Option<&coop_ipc::LocalSnapshot>,
    pop: Option<&coop_ipc::LocalPopSnapshot>,
    real_player: Option<&PlayerState>,
) -> Option<f32> {
    if !pos.iter().all(|c| c.is_finite()) {
        return None;
    }
    let mut refs: Vec<(f32, f32)> = Vec::with_capacity(36);
    let mut push_ref = |ref_pos: [f32; 3], ref_vz: f32| {
        if !ref_pos.iter().all(|c| c.is_finite()) || !ref_vz.is_finite() || ref_vz.abs() > GROUND_Z_MAX_VZ_MS {
            return;
        }
        if (ref_pos[2] - pos[2]).abs() >= GROUND_Z_MAX_DZ_M {
            return;
        }
        let xy = (ref_pos[0] - pos[0]).hypot(ref_pos[1] - pos[1]);
        if xy <= GROUND_Z_MAX_XY_M {
            refs.push((xy, ref_pos[2]));
        }
    };

    if let Some(loc) = local_snap
        && (loc.pos[0] != 0.0 || loc.pos[1] != 0.0 || loc.pos[2] != 0.0)
        && (loc.flags & (pflag::FALLING | pflag::JUMPING)) == 0
    {
        push_ref(loc.pos, loc.vel[2]);
    }
    if let Some(rp) = real_player
        && (rp.pos[0] != 0.0 || rp.pos[1] != 0.0 || rp.pos[2] != 0.0)
        && !rp.has(pflag::FALLING)
        && !rp.has(pflag::JUMPING)
    {
        push_ref(rp.pos, rp.vel[2]);
    }
    if let Some(p) = pop {
        let v_cnt = usize::from(p.veh_count).min(p.vehs.len());
        for v in &p.vehs[..v_cnt] {
            if v.active != 0 && VehicleKind::from_u8(v.veh_kind) != Some(VehicleKind::Air) {
                push_ref(v.pos, v.vel[2]);
            }
        }
        let p_cnt = usize::from(p.ped_count).min(p.peds.len());
        for ped in &p.peds[..p_cnt] {
            if ped.active != 0 {
                push_ref(ped.pos, ped.vel[2]);
            }
        }
    }

    if refs.is_empty() {
        return None;
    }
    refs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let min_d = refs[0].0;
    let max_blend_d = (min_d + 12.0).min(GROUND_Z_BLEND_WINDOW_M).max(min_d);
    let mut sum_wz = 0.0f32;
    let mut sum_w = 0.0f32;
    for &(d, z) in refs.iter().take(4) {
        if d > max_blend_d {
            break;
        }
        let denom = d + 0.75;
        let w = 1.0 / (denom * denom);
        sum_wz += w * z;
        sum_w += w;
    }
    if sum_w > 0.0 { Some(sum_wz / sum_w) } else { Some(refs[0].1) }
}

/// Smoothly slews `cur_z` toward `hint_z` at up to `6.0 * dt` m/s while moving (`horiz_speed > 0.1`).
pub fn slew_ground_z(cur_z: f32, hint_z: Option<f32>, horiz_speed: f32, dt: f32) -> f32 {
    let Some(target_z) = hint_z.filter(|z| z.is_finite()) else {
        return cur_z;
    };
    if !cur_z.is_finite() {
        return target_z;
    }
    if horiz_speed <= 0.1 {
        return cur_z;
    }
    let dt = dt.clamp(0.001, 0.25);
    let max_delta = GROUND_Z_SLEW_MS * dt;
    let desired = (target_z - cur_z) * (dt * 5.0).min(1.0);
    cur_z + desired.clamp(-max_delta, max_delta)
}

/// Returns a crisp compass arrow + cardinal label for heading degrees (`0°` = North `+Y`, counter-clockwise).
pub fn compass_label(heading_deg: f32) -> &'static str {
    // Convert counter-clockwise heading (0=N, 90=W, 180=S, 270=E) to 8-way compass sector.
    let sector = (((heading_deg.rem_euclid(360.0) + 22.5) / 45.0).floor() as usize) % 8;
    const SECTORS: [&str; 8] = ["↑ N", "↖ NW", "← W", "↙ SW", "↓ S", "↘ SE", "→ E", "↗ NE"];
    SECTORS[sector]
}

/// Point `dist_m` in front of `(origin, heading_rad)` (title convention: heading 0 = north `+Y`, counter-clockwise).
pub fn beside_point(origin: [f32; 3], heading_rad: f32, dist_m: f32) -> [f32; 3] {
    [origin[0] - heading_rad.sin() * dist_m, origin[1] + heading_rad.cos() * dist_m, origin[2]]
}

/// Chooses the movement reference heading for on-foot `WASD` / left-stick input.
///
/// - When `GamepadTarget::Bot` is active (3rd-person chase camera sits behind the Bot),
///   movement is relative to the Bot's own facing / chase camera. A gesture latch keeps
///   holding `S` or pure `A`/`D` smooth without spinning in circles, while `W+A`/`W+D`
///   gently steers around corners at a natural 3rd-person turn rate.
/// - When `GamepadTarget::Player` is active (keyboard-only while looking from the real
///   player's camera), movement stays relative to the real player's heading.
#[allow(clippy::too_many_arguments)]
pub fn resolve_on_foot_ref_heading(
    target: GamepadTarget,
    bot_heading: f32,
    real_player_heading: Option<f32>,
    demo_active: bool,
    latched_ref: &mut Option<f32>,
    forward: f32,
    strafe: f32,
    turn: f32,
    dt: f32,
) -> f32 {
    if demo_active {
        *latched_ref = None;
        return bot_heading;
    }
    if target == GamepadTarget::Player {
        *latched_ref = None;
        return real_player_heading.unwrap_or(bot_heading);
    }
    let moving = forward.abs() > 0.05 || strafe.abs() > 0.05;
    if turn.abs() > 0.05 || !moving {
        *latched_ref = None;
        return bot_heading;
    }
    let ref_h = *latched_ref.get_or_insert(bot_heading);
    if forward > 0.05 && strafe.abs() > 0.05 {
        // Gentle 3rd-person curve steering while walking forward-left or forward-right.
        let diff = angle_diff(ref_h, bot_heading);
        let max_step = 1.8 * dt;
        let next = (ref_h + diff.clamp(-max_step, max_step)).rem_euclid(std::f32::consts::TAU);
        *latched_ref = Some(next);
        next
    } else {
        ref_h
    }
}

/// Smooth on-foot movement relative to `ref_heading` (normally the real player's
/// screen/camera heading) so `W` always moves away/forward along the user's view,
/// `S` toward the user, `D` to the user's right, `A` to the user's left, and the
/// bot smoothly faces its direction of travel.
#[allow(clippy::too_many_arguments)]
pub fn step_on_foot_relative(
    pos: [f32; 3],
    vel: [f32; 3],
    heading: f32,
    ref_heading: f32,
    forward: f32,
    strafe: f32,
    turn: f32,
    sprint: bool,
    dt: f32,
) -> ([f32; 3], [f32; 3], f32, f32) {
    let fx = -ref_heading.sin();
    let fy = ref_heading.cos();
    let rx = ref_heading.cos();
    let ry = ref_heading.sin();
    let mut dx = fx * forward + rx * strafe;
    let mut dy = fy * forward + ry * strafe;
    let mag = (dx * dx + dy * dy).sqrt();
    if mag > 1.0 {
        dx /= mag;
        dy /= mag;
    }
    let nh = if turn.abs() > 0.05 {
        (heading + turn * TURN_RATE_RAD_S * dt).rem_euclid(std::f32::consts::TAU)
    } else if mag > 0.05 {
        let travel_h = (-dx).atan2(dy).rem_euclid(std::f32::consts::TAU);
        let diff = angle_diff(heading, travel_h);
        (heading + diff * (dt * 10.0).min(1.0)).rem_euclid(std::f32::consts::TAU)
    } else {
        heading.rem_euclid(std::f32::consts::TAU)
    };
    let cap = if sprint { SPRINT_SPEED_MS } else { WALK_SPEED_MS };
    let tvx = dx * cap;
    let tvy = dy * cap;
    let dvx = tvx - vel[0];
    let dvy = tvy - vel[1];
    let dmag = dvx.hypot(dvy);
    let rate = if mag > 0.05 { FOOT_ACCEL_MS2 } else { FOOT_DECEL_MS2 };
    let max_step = rate * dt;
    let (vx, vy) = if dmag <= max_step || dmag < 1e-4 {
        (tvx, tvy)
    } else {
        (vel[0] + dvx / dmag * max_step, vel[1] + dvy / dmag * max_step)
    };
    let spd = vx.hypot(vy);
    ([pos[0] + vx * dt, pos[1] + vy * dt, pos[2]], [vx, vy, 0.0], nh, spd)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn step_on_foot_smooth(
    pos: [f32; 3],
    vel: [f32; 3],
    heading: f32,
    forward: f32,
    strafe: f32,
    turn: f32,
    sprint: bool,
    dt: f32,
) -> ([f32; 3], [f32; 3], f32, f32) {
    step_on_foot_relative(pos, vel, heading, heading, forward, strafe, turn, sprint, dt)
}

/// Computes lateral tire friction rate ($s^{-1}$): tight Ackermann grip (`18.0`) at low speeds
/// (`< 7 m/s`) and on straightaways, saturating smoothly down to drift grip (`2.65` or `2.15` on
/// handbrake) during high-speed cornering (`> 10 m/s`) so the chassis establishes a realistic
/// `10°–28°` slip angle ahead of the travel velocity vector.
pub fn compute_lateral_tire_grip(speed_abs: f32, a_lat_abs: f32, handbrake_drift: bool) -> f32 {
    if handbrake_drift {
        return LAT_GRIP_HANDBRAKE;
    }
    let speed_blend = ((speed_abs - 7.0) / 4.5).clamp(0.0, 1.0);
    let lat_load = ((a_lat_abs - 3.5) / 6.5).clamp(0.0, 1.0);
    let saturation = (speed_blend * lat_load).clamp(0.0, 1.0);
    LAT_GRIP_STRAIGHT - saturation * (LAT_GRIP_STRAIGHT - LAT_GRIP_DRIFT)
}

/// Computes realistic front-wheel steer bias (`-1.0..=1.0`, positive = left): points into the turn
/// at low slip angles, then smoothly unwinds into opposite-lock counter-steer during powerslides.
pub fn compute_counter_steer(base_wheel_steer: f32, slip_angle: f32) -> f32 {
    let onset = 0.16; // ~9.2 deg
    let span = (MAX_SLIP_ANGLE_RAD - onset).max(0.05);
    let drift_excess = ((slip_angle.abs() - onset) / span).clamp(0.0, 1.0);
    (base_wheel_steer - slip_angle.signum() * drift_excess * 1.35).clamp(-1.0, 1.0)
}

/// Advances 2nd-order spring-damper suspension body pitch (`rot[0]`, nose-dive under braking,
/// rear squat under throttle, clamped `±0.06 rad`) and body roll (`rot[1]`, leaning outward under
/// lateral centripetal acceleration `a_lat = forward_speed * yaw_rate`, clamped `±0.09 rad`).
pub fn step_suspension_pitch_roll(kin: &mut VehicleKinematics, a_long: f32, a_lat: f32, dt: f32) {
    let target_pitch = (a_long * 0.0043).clamp(-MAX_BODY_PITCH_RAD, MAX_BODY_PITCH_RAD);
    let target_roll = (a_lat * 0.0056).clamp(-MAX_BODY_ROLL_RAD, MAX_BODY_ROLL_RAD);
    let steps = ((dt / 0.02).ceil() as usize).clamp(1, 8);
    let sub_dt = dt / (steps as f32);
    let k = SUSP_OMEGA_N * SUSP_OMEGA_N;
    let c = 2.0 * SUSP_ZETA * SUSP_OMEGA_N;
    for _ in 0..steps {
        let p_acc = k * (target_pitch - kin.pitch) - c * kin.pitch_vel;
        kin.pitch_vel += p_acc * sub_dt;
        kin.pitch = (kin.pitch + kin.pitch_vel * sub_dt).clamp(-MAX_BODY_PITCH_RAD, MAX_BODY_PITCH_RAD);

        let r_acc = k * (target_roll - kin.roll) - c * kin.roll_vel;
        kin.roll_vel += r_acc * sub_dt;
        kin.roll = (kin.roll + kin.roll_vel * sub_dt).clamp(-MAX_BODY_ROLL_RAD, MAX_BODY_ROLL_RAD);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn step_vehicle_drive_smooth(
    pos: [f32; 3],
    heading: f32,
    kin: &mut VehicleKinematics,
    throttle: f32,
    steer_in: f32,
    max_speed: f32,
    boost: bool,
    dt: f32,
) -> ([f32; 3], [f32; 3], f32, f32) {
    step_vehicle_dynamics(pos, heading, kin, throttle, steer_in, max_speed, boost, false, dt)
}

#[allow(clippy::too_many_arguments)]
pub fn step_vehicle_dynamics(
    pos: [f32; 3],
    heading: f32,
    kin: &mut VehicleKinematics,
    throttle: f32,
    steer_in: f32,
    max_speed: f32,
    boost: bool,
    handbrake: bool,
    dt: f32,
) -> ([f32; 3], [f32; 3], f32, f32) {
    let dt = dt.clamp(0.001, 0.25);
    if !kin.vel_seeded {
        kin.vel_xy = [-heading.sin() * kin.speed, heading.cos() * kin.speed];
        kin.vel_seeded = true;
    }
    let prev_speed = kin.speed;
    let target_speed = if handbrake {
        0.0
    } else if throttle > 0.05 {
        throttle * max_speed
    } else if throttle < -0.05 {
        throttle * CAR_REVERSE_MAX_MS
    } else {
        0.0
    };
    let actively_braking = handbrake
        || (throttle < -0.05 && prev_speed > 0.15)
        || (throttle > 0.05 && prev_speed < -0.15)
        || (throttle.abs() > 0.05 && target_speed.abs() + 0.3 < prev_speed.abs());
    let accel_rate = if handbrake {
        CAR_BRAKE_MS2 * 0.85
    } else if throttle.abs() <= 0.05 {
        CAR_DRAG_MS2
    } else if prev_speed.signum() != target_speed.signum() && prev_speed.abs() > 0.25 {
        CAR_BRAKE_MS2
    } else if target_speed.abs() < prev_speed.abs() {
        CAR_BRAKE_MS2 * 0.7
    } else if boost {
        CAR_BOOST_ACCEL_MS2
    } else {
        CAR_ACCEL_MS2
    };
    kin.speed = approach(kin.speed, target_speed, accel_rate * dt).clamp(-CAR_REVERSE_MAX_MS, max_speed);
    kin.steer = approach(kin.steer, steer_in.clamp(-1.0, 1.0), CAR_STEER_SMOOTH_RATE * dt);

    let speed_abs = kin.speed.abs();
    let a_long = (kin.speed - prev_speed) / dt;
    kin.braking = actively_braking || (prev_speed > 0.4 && a_long < -5.5);
    kin.throttle = if handbrake || kin.braking {
        0.0
    } else {
        throttle.clamp(-1.0, 1.0)
    };

    let steer_dir = if kin.speed < -0.15 { kin.steer } else { -kin.steer };
    let yaw_boost = if handbrake && speed_abs > 5.0 { 1.25 } else { 1.0 };
    let yaw_rate = if speed_abs < 0.05 {
        0.0
    } else {
        let speed_factor = (speed_abs / 3.5).clamp(0.15, 1.0);
        steer_dir * CAR_STEER_RATE_RAD_S * speed_factor * yaw_boost
    };
    kin.yaw_rate = yaw_rate;
    let nh = (heading + yaw_rate * dt).rem_euclid(std::f32::consts::TAU);

    let (sh, ch) = nh.sin_cos();
    let fwd = [-sh, ch];
    let right = [ch, sh];

    let v_lat_raw = kin.vel_xy[0] * right[0] + kin.vel_xy[1] * right[1];
    let a_lat = kin.speed * yaw_rate;
    let handbrake_drift = handbrake && speed_abs > 4.5 && yaw_rate.abs() > 0.15;
    let grip = compute_lateral_tire_grip(speed_abs, a_lat.abs(), handbrake_drift);
    let max_lat = speed_abs * MAX_SLIP_ANGLE_RAD.tan();
    let v_lat = if speed_abs < 0.15 {
        0.0
    } else {
        (v_lat_raw * (-grip * dt).exp()).clamp(-max_lat, max_lat)
    };
    let fwd_mag = (kin.speed * kin.speed - v_lat * v_lat).max(0.0).sqrt();
    let v_fwd = fwd_mag * kin.speed.signum();
    kin.vel_xy = [fwd[0] * v_fwd + right[0] * v_lat, fwd[1] * v_fwd + right[1] * v_lat];

    kin.slip_angle = if speed_abs > 0.4 && kin.speed >= 0.0 {
        v_lat.atan2(fwd_mag.max(0.1)).clamp(-MAX_SLIP_ANGLE_RAD, MAX_SLIP_ANGLE_RAD)
    } else {
        0.0
    };
    kin.drifting = handbrake_drift || (speed_abs > 8.0 && kin.slip_angle.abs() >= DRIFT_SLIP_THRESHOLD_RAD);

    let base_wheel_steer = (-kin.steer).clamp(-1.0, 1.0);
    let target_wheel_steer = compute_counter_steer(base_wheel_steer, kin.slip_angle);
    kin.wheel_steer_bias = approach(kin.wheel_steer_bias, target_wheel_steer, 9.0 * dt);

    step_suspension_pitch_roll(kin, a_long, a_lat, dt);

    let vx = kin.vel_xy[0];
    let vy = kin.vel_xy[1];
    ([pos[0] + vx * dt, pos[1] + vy * dt, pos[2]], [vx, vy, 0.0], nh, speed_abs)
}

/// Smoothly steers and brakes a shared car toward `goal`, stopping with handbrake once arrived.
pub fn step_drive_to_target(
    pos: [f32; 3],
    heading: f32,
    kin: &mut VehicleKinematics,
    goal: [f32; 3],
    max_speed: f32,
    dt: f32,
) -> ([f32; 3], [f32; 3], f32, f32, bool) {
    let dt = dt.clamp(0.001, 0.25);
    let dx = goal[0] - pos[0];
    let dy = goal[1] - pos[1];
    let dist = dx.hypot(dy);
    if dist < 1.3 {
        let prev_spd = kin.speed;
        kin.speed = approach(kin.speed, 0.0, CAR_BRAKE_MS2 * dt);
        let a_long = (kin.speed - prev_spd) / dt;
        kin.yaw_rate = 0.0;
        kin.slip_angle *= (-LAT_GRIP_STRAIGHT * dt).exp();
        kin.drifting = false;
        kin.braking = true;
        kin.throttle = 0.0;
        kin.wheel_steer_bias = approach(kin.wheel_steer_bias, 0.0, 9.0 * dt);
        step_suspension_pitch_roll(kin, a_long, 0.0, dt);
        let vx = -heading.sin() * kin.speed;
        let vy = heading.cos() * kin.speed;
        kin.vel_xy = [vx, vy];
        kin.vel_seeded = true;
        let arrived = kin.speed.abs() < 0.25;
        return ([pos[0] + vx * dt, pos[1] + vy * dt, pos[2]], [vx, vy, 0.0], heading, kin.speed.abs(), arrived);
    }
    let desired_h = (-dx).atan2(dy).rem_euclid(std::f32::consts::TAU);
    let err = angle_diff(heading, desired_h);
    let steer_in = (-err / 0.85).clamp(-1.0, 1.0);
    // Smooth speed taper as we approach the pickup point so braking feels natural.
    let desired_speed = (dist * 0.9).clamp(2.2, max_speed) * (1.0 - (err.abs() / std::f32::consts::PI) * 0.6);
    let throttle = (desired_speed / max_speed.max(1.0)).clamp(0.1, 1.0);
    let (npos, nvel, nh, spd) = step_vehicle_drive_smooth(pos, heading, kin, throttle, steer_in, desired_speed, false, dt);
    (npos, nvel, nh, spd, false)
}

/// Advances a bot-driven shared car around a fixed-radius circle with dynamic tire slip angle
/// (`10°–28°` powerslide attitude at high speed), spring-damped outward body roll & pitch, and
/// front-wheel steer / counter-steer while keeping the trajectory locked to `radius`.
pub fn step_circle_drive_dynamic(
    center: [f32; 3],
    angle: f32,
    radius: f32,
    target_speed: f32,
    kin: &mut VehicleKinematics,
    dt: f32,
) -> ([f32; 3], [f32; 3], f32, f32) {
    let dt = dt.clamp(0.001, 0.25);
    let prev_speed = kin.speed;
    let rate = if target_speed < prev_speed { CAR_BRAKE_MS2 * 0.7 } else { CAR_ACCEL_MS2 };
    kin.speed = approach(kin.speed, target_speed.max(0.0), rate * dt);
    let a_long = (kin.speed - prev_speed) / dt;
    kin.braking = prev_speed > 0.4 && a_long < -1.5;
    kin.throttle = if kin.braking { 0.0 } else { (target_speed / 22.0).clamp(0.25, 1.0) };

    let travel_speed = kin.speed.max(0.5);
    let r = radius.max(1.0);
    let omega = travel_speed / r;
    let (npos, nvel, travel_heading, nangle) = step_circle_drive(center, angle, r, travel_speed, dt);

    let a_lat = travel_speed * omega;
    let grip = compute_lateral_tire_grip(travel_speed, a_lat.abs(), false);
    let target_slip = (omega / grip).atan().clamp(-MAX_SLIP_ANGLE_RAD, MAX_SLIP_ANGLE_RAD);
    let blend = 1.0 - (-grip * dt).exp();
    let prev_slip = kin.slip_angle;
    kin.slip_angle += (target_slip - kin.slip_angle) * blend;
    let slip_rate = (kin.slip_angle - prev_slip) / dt;

    let chassis_heading = (travel_heading + kin.slip_angle).rem_euclid(std::f32::consts::TAU);
    kin.yaw_rate = omega + slip_rate;
    kin.vel_xy = [nvel[0], nvel[1]];
    kin.vel_seeded = true;
    kin.drifting = travel_speed > 8.0 && kin.slip_angle.abs() >= DRIFT_SLIP_THRESHOLD_RAD;

    let base_wheel_steer = (4.5 / r).clamp(0.25, 0.75);
    kin.steer = -base_wheel_steer;
    let target_wheel_steer = compute_counter_steer(base_wheel_steer, kin.slip_angle);
    kin.wheel_steer_bias = approach(kin.wheel_steer_bias, target_wheel_steer, 9.0 * dt);

    step_suspension_pitch_roll(kin, a_long, a_lat, dt);

    (npos, nvel, chassis_heading, nangle)
}

pub fn step_circle_drive(center: [f32; 3], angle: f32, radius: f32, speed: f32, dt: f32) -> ([f32; 3], [f32; 3], f32, f32) {
    let omega = speed / radius.max(1.0);
    let na = (angle + omega * dt).rem_euclid(std::f32::consts::TAU);
    let nx = center[0] + radius * na.cos();
    let ny = center[1] + radius * na.sin();
    let vx = -radius * omega * na.sin();
    let vy = radius * omega * na.cos();
    let heading = (-vx).atan2(vy).rem_euclid(std::f32::consts::TAU);
    ([nx, ny, center[2]], [vx, vy, 0.0], heading, na)
}

pub fn step_follow(pos: [f32; 3], heading: f32, goal: [f32; 3], dt: f32) -> ([f32; 3], [f32; 3], f32, f32) {
    let dx = goal[0] - pos[0];
    let dy = goal[1] - pos[1];
    let dist = (dx * dx + dy * dy).sqrt();
    if dist < 0.7 {
        return ([pos[0], pos[1], goal[2]], [0.0; 3], heading, 0.0);
    }
    let speed = if dist > 7.0 { SPRINT_SPEED_MS } else { WALK_SPEED_MS }.min(dist / dt.max(0.05));
    let vx = (dx / dist) * speed;
    let vy = (dy / dist) * speed;
    let nh = (-vx).atan2(vy).rem_euclid(std::f32::consts::TAU);
    let nz = pos[2] + (goal[2] - pos[2]) * (dt * 4.0).min(1.0);
    ([pos[0] + vx * dt, pos[1] + vy * dt, nz], [vx, vy, 0.0], nh, speed)
}

/// Cell coordinates matching `coop-server`'s 128 m × 128 m OneSync grid.
pub fn sim_cell_of(pos: [f32; 3]) -> (i16, i16) {
    let cx = (pos[0] / 128.0).floor().clamp(-32_000.0, 32_000.0) as i16;
    let cy = (pos[1] / 128.0).floor().clamp(-32_000.0, 32_000.0) as i16;
    (cx, cy)
}

/// Straight length (m) on each side of the corridor origin along the road.
pub const SIM_HALF_STRAIGHT_M: f32 = 20.0;
/// Lane offset from the road's center line (m), also the U-turn radius: the loop is 6.4 m wide.
pub const SIM_LANE_OFFSET_M: f32 = 3.2;
/// Cruise speed at the middle of each straight (m/s) and the U-turn speed (m/s).
pub const SIM_CRUISE_MS: f32 = 11.5;
pub const SIM_UTURN_MS: f32 = 4.5;
/// The corridor is latched again only when the player is this far from its origin (m).
pub const SIM_RELATCH_M: f32 = 95.0;
/// A street vehicle within this range of the player seeds the corridor (m).
pub const SIM_SEED_STREET_M: f32 = 35.0;
/// The reference street vehicle drives in the right lane: the road's center is this far to its left (m).
pub const SIM_LANE_CENTER_SHIFT_M: f32 = 1.6;
/// Pedestrians walk a wider loop along the sidewalks (m): straights and end radius.
pub const SIM_PED_HALF_STRAIGHT_M: f32 = 12.0;
pub const SIM_PED_LOOP_RADIUS_M: f32 = 6.5;

/// A latched road corridor: the center of a street and its direction (heading 0 north,
/// counter-clockwise; forward `(-sin, cos)`). Never re-centered as the player walks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SimCorridor {
    pub origin: [f32; 3],
    pub road_heading: f32,
}

impl SimCorridor {
    /// Seeds a corridor: from the nearest real street vehicle (which sits on an asphalt
    /// lane aligned with the street) when one is near, else from the player.
    pub fn seed(player_pos: [f32; 3], player_heading: f32, street: Option<([f32; 3], f32)>) -> SimCorridor {
        match street.filter(|(p, h)| p.iter().all(|c| c.is_finite()) && h.is_finite()) {
            Some((at, h)) => {
                let (left_x, left_y) = (-h.cos(), -h.sin());
                SimCorridor {
                    origin: [at[0] + SIM_LANE_CENTER_SHIFT_M * left_x, at[1] + SIM_LANE_CENTER_SHIFT_M * left_y, at[2]],
                    road_heading: h.rem_euclid(std::f32::consts::TAU),
                }
            }
            None => SimCorridor {
                origin: player_pos,
                road_heading: if player_heading.is_finite() { player_heading.rem_euclid(std::f32::consts::TAU) } else { 0.0 },
            },
        }
    }

    /// `(u, w)` road-local coordinates (along, left of the center line) to world XY at the origin's Z.
    pub fn to_world(self, u: f32, w: f32) -> [f32; 3] {
        let (sh, ch) = self.road_heading.sin_cos();
        // forward (-sin, cos), left (-cos, -sin)
        [self.origin[0] - u * sh - w * ch, self.origin[1] + u * ch - w * sh, self.origin[2]]
    }

    /// A road-local direction `(du, dw)` as a world XY vector.
    pub fn dir_to_world(self, du: f32, dw: f32) -> [f32; 2] {
        let (sh, ch) = self.road_heading.sin_cos();
        [-du * sh - dw * ch, du * ch - dw * sh]
    }

    /// World point to road-local `(u, w)`.
    #[cfg(test)]
    pub fn to_local(self, at: [f32; 3]) -> (f32, f32) {
        let (sh, ch) = self.road_heading.sin_cos();
        let (dx, dy) = (at[0] - self.origin[0], at[1] - self.origin[1]);
        (-dx * sh + dy * ch, -dx * ch - dy * sh)
    }
}

/// A closed stadium loop: two straights of `2 * half` joined by semicircular U-turns of
/// `radius`, driven counter-clockwise (right lane first, a left U-turn at each end).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stadium {
    pub half: f32,
    pub radius: f32,
}

/// Where a point on a [`Stadium`] is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StadiumPoint {
    /// Road-local `(u, w)`.
    pub at: (f32, f32),
    /// Unit tangent `(du, dw)` in the driving direction.
    pub tangent: (f32, f32),
    /// Inside a U-turn.
    pub turning: bool,
    /// Distance along the current straight (`0..2 * half`), when on one.
    pub along_straight: Option<f32>,
}

impl Stadium {
    pub fn perimeter(&self) -> f32 {
        4.0 * self.half + 2.0 * std::f32::consts::PI * self.radius
    }

    pub fn point(&self, s: f32) -> StadiumPoint {
        let (h, r) = (self.half, self.radius);
        let straight = 2.0 * h;
        let arc = std::f32::consts::PI * r;
        let s = s.rem_euclid(self.perimeter());
        if s < straight {
            // Right lane, driving +u.
            StadiumPoint { at: (-h + s, -r), tangent: (1.0, 0.0), turning: false, along_straight: Some(s) }
        } else if s < straight + arc {
            let phi = -std::f32::consts::FRAC_PI_2 + (s - straight) / r;
            StadiumPoint { at: (h + r * phi.cos(), r * phi.sin()), tangent: (-phi.sin(), phi.cos()), turning: true, along_straight: None }
        } else if s < 2.0 * straight + arc {
            // Other lane, driving -u.
            let x = s - straight - arc;
            StadiumPoint { at: (h - x, r), tangent: (-1.0, 0.0), turning: false, along_straight: Some(x) }
        } else {
            let phi = std::f32::consts::FRAC_PI_2 + (s - 2.0 * straight - arc) / r;
            StadiumPoint { at: (-h + r * phi.cos(), r * phi.sin()), tangent: (-phi.sin(), phi.cos()), turning: true, along_straight: None }
        }
    }
}

/// Speed profile along the car loop: [`SIM_UTURN_MS`] through each U-turn, a smooth
/// `sin^2` rise to `cruise` at the middle of each straight and back (continuous, no jumps).
/// Also whether the car is braking (decelerating on a straight, or turning).
pub fn sim_car_speed(p: &StadiumPoint, straight_len: f32, cruise: f32) -> (f32, bool) {
    match p.along_straight {
        Some(x) => {
            let k = (std::f32::consts::PI * (x / straight_len).clamp(0.0, 1.0)).sin();
            (SIM_UTURN_MS + (cruise - SIM_UTURN_MS) * k * k, x > 0.5 * straight_len)
        }
        None => (SIM_UTURN_MS, true),
    }
}

#[derive(Debug, Clone)]
struct SimVeh {
    net_id: u16,
    driver_id: u16,
    kind: PopVehKind,
    /// Arc length along the car loop (m).
    s: f32,
    z: Option<f32>,
    hp: u16,
}

#[derive(Debug, Clone)]
struct SimPed {
    net_id: u16,
    kind: PopPedKind,
    model_hash: u64,
    speed_ms: f32,
    /// Arc length along the sidewalk loop (m).
    s: f32,
    last: ([f32; 3], f32),
    hp: u16,
    dead_since_ms: Option<u64>,
}

/// What one [`SimWorldBubble::step`] streams: vehicles, pedestrians, and the ped / vehicle
/// ids to despawn first.
pub type SimStep = (Vec<PopVehState>, Vec<PopPedState>, Vec<u16>, Vec<u16>);

/// Phase 4 solo-testing open-world bubble generator:
/// streams 3 moving ambient street cars (with turning wheels & brake lights),
/// 1 siren police cruiser, 4 seated drivers, and 4 walking/patrolling NPCs
/// (2 ambient, 1 foot police officer, 1 mission hostile) on a latched street corridor.
/// The cars drive a 6.4 m wide two-lane stadium loop along the street (never through
/// buildings); the corridor stays put while the player walks, and is latched again
/// (fresh ids) only when the player is [`SIM_RELATCH_M`] away from it.
/// Also handles incoming `PopEntityImpact` damage with death -> despawn -> fresh-ID
/// respawn cycles so object-pool recycling can be verified in 1 window.
#[derive(Debug, Clone)]
pub struct SimWorldBubble {
    vehs: Vec<SimVeh>,
    peds: Vec<SimPed>,
    corridor: Option<SimCorridor>,
    next_id: u16,
    tick: u32,
}

impl SimWorldBubble {
    pub const CAR_LOOP: Stadium = Stadium { half: SIM_HALF_STRAIGHT_M, radius: SIM_LANE_OFFSET_M };
    pub const PED_LOOP: Stadium = Stadium { half: SIM_PED_HALF_STRAIGHT_M, radius: SIM_PED_LOOP_RADIUS_M };

    pub fn new() -> SimWorldBubble {
        let car_gap = Self::CAR_LOOP.perimeter() / 4.0;
        let ped_gap = Self::PED_LOOP.perimeter() / 4.0;
        let ped = |net_id: u16, kind: PopPedKind, model_hash: u64, speed_ms: f32, i: u8| SimPed {
            net_id,
            kind,
            model_hash,
            speed_ms,
            s: f32::from(i) * ped_gap,
            last: ([0.0; 3], 0.0),
            hp: 200,
            dead_since_ms: None,
        };
        SimWorldBubble {
            vehs: vec![
                SimVeh { net_id: 1, driver_id: 11, kind: PopVehKind::Ambient, s: 0.0, z: None, hp: 1000 },
                SimVeh { net_id: 2, driver_id: 12, kind: PopVehKind::Ambient, s: car_gap, z: None, hp: 1000 },
                SimVeh { net_id: 3, driver_id: 13, kind: PopVehKind::Ambient, s: 2.0 * car_gap, z: None, hp: 1000 },
                SimVeh { net_id: 4, driver_id: 14, kind: PopVehKind::Police, s: 3.0 * car_gap, z: None, hp: 1000 },
            ],
            peds: vec![
                ped(21, PopPedKind::Ambient, PRIMARY_MODEL_KEY, 1.6, 0),
                ped(22, PopPedKind::Ambient, SECONDARY_MODEL_KEY, 1.9, 1),
                ped(23, PopPedKind::Police, PRIMARY_MODEL_KEY, 2.4, 2),
                ped(24, PopPedKind::MissionHostile, SECONDARY_MODEL_KEY, 2.8, 3),
            ],
            corridor: None,
            next_id: 100,
            tick: 0,
        }
    }

    /// The latched road corridor, once the first step has seeded it.
    pub fn corridor(&self) -> Option<SimCorridor> {
        self.corridor
    }

    pub fn all_ids(&self) -> (Vec<u16>, Vec<u16>) {
        let mut ped_ids = Vec::with_capacity(self.vehs.len() + self.peds.len());
        let mut veh_ids = Vec::with_capacity(self.vehs.len());
        for v in &self.vehs {
            veh_ids.push(v.net_id);
            ped_ids.push(v.driver_id);
        }
        for p in &self.peds {
            ped_ids.push(p.net_id);
        }
        (ped_ids, veh_ids)
    }

    fn fresh_id(&mut self) -> u16 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(100);
        id
    }

    pub fn apply_impact(&mut self, is_vehicle: bool, net_id: u16, damage: u16, now_ms: u64) -> Option<String> {
        if is_vehicle {
            if let Some(v) = self.vehs.iter_mut().find(|v| v.net_id == net_id) {
                v.hp = v.hp.saturating_sub(damage);
                return Some(format!("Sim World hit: car #{net_id} -{damage} dmg (hp {}/1000)", v.hp));
            }
            return None;
        }
        if let Some(p) = self.peds.iter_mut().find(|p| p.net_id == net_id) {
            p.hp = p.hp.saturating_sub(damage);
            if p.hp == 0 && p.dead_since_ms.is_none() {
                p.dead_since_ms = Some(now_ms);
                return Some(format!("Sim World hit: {:?} ped #{net_id} eliminated (recycling in 3s)", p.kind));
            }
            return Some(format!("Sim World hit: {:?} ped #{net_id} -{damage} dmg (hp {}/200)", p.kind, p.hp));
        }
        if let Some(v) = self.vehs.iter_mut().find(|v| v.driver_id == net_id) {
            v.hp = v.hp.saturating_sub(damage);
            return Some(format!("Sim World hit: driver #{net_id} (car #{}) -{damage} dmg", v.net_id));
        }
        None
    }

    /// One 10 Hz step. `player_pos` / `player_heading`: the live player; `street`: the
    /// nearest real street vehicle `(pos, heading)` (seeds a new corridor); `ground_z`:
    /// a ground height hint near a point (cars and the corridor follow it gently).
    pub fn step(
        &mut self,
        player_pos: [f32; 3],
        player_heading: f32,
        street: Option<([f32; 3], f32)>,
        ground_z: &dyn Fn([f32; 3]) -> Option<f32>,
        dt_s: f32,
        now_ms: u64,
    ) -> SimStep {
        self.tick = self.tick.wrapping_add(1);
        let mut despawn_peds = Vec::new();
        let mut despawn_vehs = Vec::new();

        // 1. The corridor: latched once, latched again (fresh ids) only far away.
        let relatch = match self.corridor {
            None => true,
            Some(c) => dist2d(c.origin, player_pos) > SIM_RELATCH_M,
        };
        if relatch {
            if self.corridor.is_some() {
                let (peds, vehs) = self.all_ids();
                despawn_peds = peds;
                despawn_vehs = vehs;
                for i in 0..self.vehs.len() {
                    self.vehs[i].net_id = self.fresh_id();
                    self.vehs[i].driver_id = self.fresh_id();
                    self.vehs[i].z = None;
                    self.vehs[i].hp = 1000;
                }
                for i in 0..self.peds.len() {
                    self.peds[i].net_id = self.fresh_id();
                    self.peds[i].hp = 200;
                    self.peds[i].dead_since_ms = None;
                }
                // Re-sent models on the next few ticks for the fresh ids.
                self.tick = 1;
            }
            self.corridor = Some(SimCorridor::seed(player_pos, player_heading, street));
        }
        let Some(mut corridor) = self.corridor else { return (Vec::new(), Vec::new(), despawn_peds, despawn_vehs) };
        // Only the height follows the ground, gently; never the XY.
        if let Some(gz) = ground_z(corridor.origin).filter(|z| z.is_finite()) {
            let a = 1.0 - (-dt_s.max(0.0) / 0.5).exp();
            corridor.origin[2] += (gz - corridor.origin[2]) * a;
            self.corridor = Some(corridor);
        }

        let send_model = self.tick <= 5 || self.tick.is_multiple_of(5);
        let mut out_vehs = Vec::with_capacity(self.vehs.len());
        let mut out_peds = Vec::with_capacity(self.vehs.len() + self.peds.len());
        let car_loop = Self::CAR_LOOP;
        let straight_len = 2.0 * car_loop.half;

        for v in &mut self.vehs {
            // Advance by the speed at the current point (midpoint rule keeps it smooth).
            let (v0, _) = sim_car_speed(&car_loop.point(v.s), straight_len, SIM_CRUISE_MS);
            let (v_mid, _) = sim_car_speed(&car_loop.point(v.s + 0.5 * v0 * dt_s), straight_len, SIM_CRUISE_MS);
            v.s = (v.s + v_mid * dt_s).rem_euclid(car_loop.perimeter());
            let pt = car_loop.point(v.s);
            let (speed, braking) = sim_car_speed(&pt, straight_len, SIM_CRUISE_MS);
            let mut vp = corridor.to_world(pt.at.0, pt.at.1);
            let want_z = ground_z(vp).filter(|z| z.is_finite()).unwrap_or(corridor.origin[2]);
            let z = match v.z {
                Some(z) => z + (want_z - z) * (1.0 - (-dt_s.max(0.0) / 0.4).exp()),
                None => want_z,
            };
            v.z = Some(z);
            vp[2] = z;
            let dir = corridor.dir_to_world(pt.tangent.0, pt.tangent.1);
            let vv = [dir[0] * speed, dir[1] * speed, 0.0];
            let vh = (-dir[0]).atan2(dir[1]).rem_euclid(std::f32::consts::TAU);
            let mut flags = vflag::ENGINE_ON | vflag::ON_WHEELS;
            if braking {
                flags |= vflag::BRAKE_LIGHTS;
            }
            if v.kind == PopVehKind::Police {
                flags |= vflag::SIRENS | vflag::POLICE_UNIT;
            }
            out_vehs.push(PopVehState {
                net_id: v.net_id,
                entity_gen: 1,
                kind: v.kind,
                veh_kind: VehicleKind::Ground,
                priority_tier: 0,
                pop_type: 0,
                model_hash: if send_model { DEFAULT_BOT_VEHICLE_MODEL } else { 0 },
                look_hash: 0,
                pos: vp,
                vel: vv,
                rot: [0.0, 0.0, vh],
                // Full left lock through the U-turns, wheels straight on the straights.
                steer_i8: if pt.turning { 127 } else { 0 },
                flags,
            });
            let (driver_kind, driver_weapon, driver_flags) = if v.kind == PopVehKind::Police {
                (PopPedKind::Police, WEAPON_PISTOL, pop_pflag::IN_VEH | pop_pflag::COMBAT)
            } else {
                (PopPedKind::Ambient, 0, pop_pflag::IN_VEH)
            };
            out_peds.push(PopPedState {
                net_id: v.driver_id,
                entity_gen: 1,
                kind: driver_kind,
                priority_tier: 0,
                model_hash: if send_model { PRIMARY_MODEL_KEY } else { 0 },
                pos: vp,
                vel: vv,
                heading: vh,
                health: 200,
                weapon: driver_weapon,
                variation_hash: 0,
                flags: driver_flags,
                veh_net_id: u32::from(v.net_id),
                seat: DRIVER_SEAT,
            });
        }

        let ped_loop = Self::PED_LOOP;
        for i in 0..self.peds.len() {
            if let Some(dead_at) = self.peds[i].dead_since_ms
                && now_ms.saturating_sub(dead_at) >= 3_000
            {
                despawn_peds.push(self.peds[i].net_id);
                let id = self.fresh_id();
                let p = &mut self.peds[i];
                p.net_id = id;
                p.hp = 200;
                p.dead_since_ms = None;
            }
            let p = &mut self.peds[i];
            let alive = p.hp > 0;
            let (pp, pv, ph) = if alive {
                p.s = (p.s + p.speed_ms * dt_s).rem_euclid(ped_loop.perimeter());
                let pt = ped_loop.point(p.s);
                let mut at = corridor.to_world(pt.at.0, pt.at.1);
                at[2] = ground_z(at).filter(|z| z.is_finite()).unwrap_or(corridor.origin[2]);
                let dir = corridor.dir_to_world(pt.tangent.0, pt.tangent.1);
                let h = (-dir[0]).atan2(dir[1]).rem_euclid(std::f32::consts::TAU);
                p.last = (at, h);
                (at, [dir[0] * p.speed_ms, dir[1] * p.speed_ms, 0.0], h)
            } else {
                (p.last.0, [0.0; 3], p.last.1)
            };
            let mut flags = 0u16;
            let mut weapon = 0u32;
            if !alive {
                flags |= pop_pflag::DEAD;
            } else if matches!(p.kind, PopPedKind::Police | PopPedKind::MissionHostile) {
                flags |= pop_pflag::COMBAT;
                weapon = WEAPON_PISTOL;
            }
            out_peds.push(PopPedState {
                net_id: p.net_id,
                entity_gen: 1,
                kind: p.kind,
                priority_tier: 0,
                model_hash: if send_model { p.model_hash } else { 0 },
                pos: pp,
                vel: pv,
                heading: ph,
                health: p.hp,
                weapon,
                variation_hash: 0,
                flags,
                veh_net_id: 0,
                seat: -1,
            });
        }

        (out_vehs, out_peds, despawn_peds, despawn_vehs)
    }
}

/// The nearest real street vehicle (ground or bike) within [`SIM_SEED_STREET_M`] of `at`,
/// as `(pos, heading)`: it sits on an asphalt lane aligned with the street.
pub fn nearest_street_lane(pop: Option<&coop_ipc::LocalPopSnapshot>, at: [f32; 3]) -> Option<([f32; 3], f32)> {
    let p = pop?;
    let n = usize::from(p.veh_count).min(p.vehs.len());
    p.vehs[..n]
        .iter()
        .filter(|v| {
            v.active != 0
                && matches!(VehicleKind::from_u8(v.veh_kind), Some(VehicleKind::Ground | VehicleKind::Bike))
                && v.pos.iter().chain(&v.rot).all(|c| c.is_finite())
                && (v.pos[2] - at[2]).abs() < 12.0
        })
        .map(|v| (dist2d(v.pos, at), v))
        .filter(|(d, _)| *d <= SIM_SEED_STREET_M)
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, v)| (v.pos, v.rot[2]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_round_trips_frames_cleanly() {
        let dir = std::env::temp_dir().join(format!("coop-bot-rec-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("test.bin");
        let frames = vec![
            RecordedFrame {
                dt_ms: 33,
                pos: [10.5, -20.25, 3.0],
                vel: [1.0, 2.0, 0.0],
                heading: 1.25,
                flags: pflag::MELEE | pflag::SPRINT,
                move_speed: 6.5,
                weapon_hash: 0xa2719263,
                shots_delta: 0,
                seat: DRIVER_SEAT,
                aim_at: [11.0, -19.0, 4.0],
                scenario_hash: 0xc286_b52a,
                ..RecordedFrame::default()
            },
            RecordedFrame {
                dt_ms: 40,
                pos: [11.0, -20.0, 3.0],
                heading: 1.3,
                flags: pflag::AIM,
                weapon_hash: WEAPON_PISTOL,
                shots_delta: 3,
                aim_at: [30.0, 5.0, 2.5],
                ..RecordedFrame::default()
            },
            RecordedFrame {
                dt_ms: 33,
                pos: [5.0, 6.0, 2.0],
                flags: pflag::ON_DECK,
                seat: DECK_SEAT,
                deck_offset: [0.5, -1.25, 1.5],
                deck_vehicle_net_id: 9,
                ..RecordedFrame::default()
            },
            RecordedFrame {
                dt_ms: 33,
                pos: [12.0, -18.0, 3.1],
                vel: [8.0, 4.0, 0.0],
                heading: 0.75,
                flags: pflag::IN_VEHICLE,
                move_speed: 8.9,
                seat: 0,
                in_vehicle: true,
                vehicle_model: DEFAULT_BOT_VEHICLE_MODEL,
                vehicle_kind: VehicleKind::Bike,
                vehicle_pos: [12.1, -18.2, 3.0],
                vehicle_vel: [8.1, 4.1, 0.2],
                vehicle_rot: [0.21, -0.35, 0.75],
                vehicle_flags: vflag::ENGINE_ON | vflag::ON_WHEELS,
                vehicle_steer_i8: -90,
                vehicle_yaw_rate_mrad: -1_250,
                ..RecordedFrame::default()
            },
        ];
        save_recording(&path, &frames).unwrap();
        let raw = fs::read(&path).unwrap();
        assert_eq!(&raw[0..8], b"LCRBOT02");
        assert_eq!(raw.len(), 12 + frames.len() * RecordedFrame::WIRE_BYTES);
        let loaded = load_recording(&path).unwrap();
        assert_eq!(loaded, frames);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_signature_recordings_save_and_load_as_v5() {
        let dir = std::env::temp_dir().join(format!("coop-bot-rec-v5-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("tasks.bin");
        let sig = coop_proto::TaskSig::from_ids([0x010, 0x089, 0x08b]);
        let ps = PlayerState { flags: pflag::MELEE, tasks: sig, ..PlayerState::default() };
        let vehicles = BTreeMap::new();
        let swing = record_frame(&ps, 33, 0, &vehicles, (0, VehicleKind::Ground));
        assert_eq!(swing.tasks, sig, "the recorder keeps the live task signature");
        let frames = vec![swing, RecordedFrame { dt_ms: 33, pos: [1.0, 2.0, 3.0], ..RecordedFrame::default() }];
        save_recording(&path, &frames).unwrap();
        let raw = fs::read(&path).unwrap();
        assert_eq!(&raw[0..8], b"LCRBOT05");
        assert_eq!(raw.len(), 12 + frames.len() * RecordedFrame::WIRE_BYTES_V5);
        assert_eq!(load_recording(&path).unwrap(), frames);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_legacy_recording_still_loads_and_replays() {
        let dir = std::env::temp_dir().join(format!("coop-bot-rec-v1-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("legacy.bin");
        // A 68-byte LCRBOT01 frame, as earlier versions wrote it.
        let mut bytes = b"LCRBOT01".to_vec();
        bytes.extend_from_slice(&1u32.to_le_bytes());
        let start = bytes.len();
        bytes.extend_from_slice(&33u32.to_le_bytes());
        for v in [12.0f32, -18.0, 3.1, 8.0, 4.0, 0.0, 0.75] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes.extend_from_slice(&pflag::IN_VEHICLE.to_le_bytes());
        bytes.extend_from_slice(&8.9f32.to_le_bytes());
        bytes.extend_from_slice(&[1, VehicleKind::Ground as u8]);
        bytes.extend_from_slice(&(vflag::ENGINE_ON | vflag::ON_WHEELS).to_le_bytes());
        bytes.extend_from_slice(&DEFAULT_BOT_VEHICLE_MODEL.to_le_bytes());
        for v in [0.01f32, -0.02, 0.75] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes.resize(start + 68, 0);
        fs::write(&path, &bytes).unwrap();
        let loaded = load_recording(&path).unwrap();
        assert_eq!(loaded.len(), 1);
        let f = loaded[0];
        assert_eq!((f.dt_ms, f.pos, f.vel, f.heading, f.flags), (33, [12.0, -18.0, 3.1], [8.0, 4.0, 0.0], 0.75, pflag::IN_VEHICLE));
        assert!(f.in_vehicle && f.vehicle_model == DEFAULT_BOT_VEHICLE_MODEL);
        assert_eq!(f.vehicle_rot, [0.01, -0.02, 0.75]);
        assert_eq!((f.vehicle_pos, f.vehicle_vel), (f.pos, f.vel), "its vehicle rides where the player was");
        assert_eq!((f.weapon_hash, f.shots_delta, f.scenario_hash, f.seat), (0, 0, 0, DRIVER_SEAT));
        let vs = f.vehicle_state(4, 2, 7, 1_000);
        assert_eq!((vs.net_id, vs.owner_id, vs.pos, vs.rot, vs.steer_i8), (4, 2, f.pos, f.vehicle_rot, 0));
        // Neither magic: refused.
        bytes[0..8].copy_from_slice(b"LCRBOT09");
        fs::write(&path, &bytes).unwrap();
        assert!(load_recording(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v3_recording_roundtrips_all_44_bones_and_loads_legacy_504b_files() {
        let mut frame = RecordedFrame { dt_ms: 33, ..RecordedFrame::default() };
        frame.pose.active = 1;
        frame.pose.count = coop_proto::MAX_POSE_BONES as u8;
        frame.pose.root_bone_id = 0x1111_2222;
        frame.pose.root_delta_mm = [-12, 34, -500];
        frame.pose.pelvis_bone_id = 0x3333_4444;
        frame.pose.pelvis_delta_mm = [1, -2, 3];
        for (i, b) in frame.pose.bones.iter_mut().enumerate() {
            b.bone_id = 0x1000 + i as u32;
            b.quat = 0x2000 + i as u32;
        }
        let mut buf = Vec::new();
        frame.encode_v3(&mut buf);
        assert_eq!(buf.len(), RecordedFrame::WIRE_BYTES_V3);
        let back = RecordedFrame::decode_v3(&buf).expect("decode full v3");
        assert_eq!(back.pose, frame.pose);

        // Legacy 504-byte alpha.34 recording (last 4 bytes truncated) loads cleanly without panicking.
        let dir = std::env::temp_dir().join(format!("larp_v3_legacy_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("legacy-v3.bin");
        let mut legacy = Vec::new();
        legacy.extend_from_slice(RECORDING_MAGIC_V3);
        legacy.extend_from_slice(&1u32.to_le_bytes());
        legacy.extend_from_slice(&buf[..RecordedFrame::WIRE_BYTES_V3_LEGACY]);
        fs::write(&path, &legacy).unwrap();
        let loaded = load_recording(&path).expect("load legacy 504B v3");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].pose.count, 43);
        assert_eq!(loaded[0].pose.bones[42], frame.pose.bones[42]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retired_v4_recordings_still_load_and_skip_trailing_bytes() {
        let frame = RecordedFrame {
            dt_ms: 33,
            pos: [10.0, -20.0, 3.5],
            heading: 1.25,
            flags: pflag::MELEE,
            scenario_hash: DEFAULT_MELEE_ACTION_HASH,
            ..RecordedFrame::default()
        };
        let mut base = Vec::new();
        frame.encode(&mut base);
        assert_eq!(base.len(), RecordedFrame::WIRE_BYTES);
        let dir = std::env::temp_dir().join(format!("larp_v4_retired_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("retired-v4.bin");
        let mut file = Vec::new();
        file.extend_from_slice(RECORDING_MAGIC_V4_RETIRED);
        file.extend_from_slice(&2u32.to_le_bytes());
        for _ in 0..2 {
            file.extend_from_slice(&base);
            file.extend_from_slice(&[0xab; 12]);
        }
        fs::write(&path, &file).unwrap();
        let loaded = load_recording(&path).expect("load retired v4");
        assert_eq!(loaded, vec![frame, frame]);
        // Saving never produces the retired format again.
        save_recording(&path, &loaded).unwrap();
        let saved = fs::read(&path).unwrap();
        assert_ne!(&saved[0..8], RECORDING_MAGIC_V4_RETIRED);
        assert_eq!(load_recording(&path).unwrap(), loaded);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recorded_frame_keeps_every_player_and_vehicle_field() {
        let mut vehicles = BTreeMap::new();
        vehicles.insert(
            7,
            KnownVehicle {
                owner_id: 1,
                model: 0xdead_beef,
                kind: VehicleKind::Bike,
                pos: [100.0, 50.0, 2.0],
                vel: [12.0, 0.0, 0.5],
                rot: [0.3, -0.2, 1.5],
                flags: vflag::ENGINE_ON | vflag::ON_WHEELS,
                steer_i8: 64,
                yaw_rate_mrad: 900,
            },
        );
        let riding = PlayerState {
            player_id: 1,
            pos: [100.0, 50.5, 2.6],
            vel: [12.0, 0.0, 0.5],
            heading: 1.5,
            flags: pflag::IN_VEHICLE | pflag::AIM,
            weapon_hash: WEAPON_PISTOL,
            aim_at: [120.0, 60.0, 3.0],
            vehicle_net_id: 7,
            seat: 0,
            ..PlayerState::default()
        };
        let f = record_frame(&riding, 33, 2, &vehicles, (DEFAULT_BOT_VEHICLE_MODEL, VehicleKind::Ground));
        assert!(f.in_vehicle);
        assert_eq!((f.weapon_hash, f.shots_delta, f.aim_at, f.seat), (WEAPON_PISTOL, 2, [120.0, 60.0, 3.0], 0));
        assert_eq!((f.vehicle_model, f.vehicle_kind), (0xdead_beef, VehicleKind::Bike));
        assert_eq!((f.vehicle_pos, f.vehicle_vel, f.vehicle_rot), ([100.0, 50.0, 2.0], [12.0, 0.0, 0.5], [0.3, -0.2, 1.5]));
        assert_eq!((f.vehicle_steer_i8, f.vehicle_yaw_rate_mrad), (64, 900));
        let vs = f.vehicle_state(3, 2, 11, 5_000);
        assert_eq!((vs.rot, vs.steer_i8, vs.yaw_rate_mrad, vs.flags), ([0.3, -0.2, 1.5], 64, 900, vflag::ENGINE_ON | vflag::ON_WHEELS));
        // An unknown vehicle: the fallback model, riding where the player is.
        let f = record_frame(&PlayerState { vehicle_net_id: 8, ..riding }, 33, 0, &vehicles, (DEFAULT_BOT_VEHICLE_MODEL, VehicleKind::Ground));
        assert_eq!((f.vehicle_model, f.vehicle_pos, f.vehicle_rot), (DEFAULT_BOT_VEHICLE_MODEL, riding.pos, [0.0, 0.0, 1.5]));
        // A swing: its action hash; a deck: its offset and vehicle; a stray hash without a carrier: dropped.
        let swing = PlayerState { flags: pflag::MELEE, scenario_hash: 0x820c_f16f, ..PlayerState::default() };
        assert_eq!(record_frame(&swing, 33, 0, &vehicles, (0, VehicleKind::Ground)).scenario_hash, 0x820c_f16f);
        let stray = PlayerState { scenario_hash: 0x1234, ..PlayerState::default() };
        assert_eq!(record_frame(&stray, 33, 0, &vehicles, (0, VehicleKind::Ground)).scenario_hash, 0);
        let deck = PlayerState { flags: pflag::ON_DECK, vehicle_net_id: 7, seat: DECK_SEAT, deck_offset: [0.2, -2.0, 1.4], ..PlayerState::default() };
        let f = record_frame(&deck, 33, 0, &vehicles, (0, VehicleKind::Ground));
        assert!(!f.in_vehicle);
        assert_eq!((f.deck_vehicle_net_id, f.deck_offset), (7, [0.2, -2.0, 1.4]));
        // What the Bot sends as scenario_hash, replaying or not.
        assert_eq!(bot_scenario_hash(pflag::MELEE, None), DEFAULT_MELEE_ACTION_HASH);
        assert_eq!(bot_scenario_hash(pflag::MELEE, Some(0)), DEFAULT_MELEE_ACTION_HASH);
        assert_eq!(bot_scenario_hash(pflag::MELEE, Some(0xc286_b52a)), 0xc286_b52a);
        assert_eq!(bot_scenario_hash(pflag::SCENARIO, None), SCENARIO_SMOKING_HASH);
        assert_eq!(bot_scenario_hash(pflag::SCENARIO, Some(0)), 0, "a recorded world scenario point stays 0");
        assert_eq!(bot_scenario_hash(pflag::SPRINT, Some(0x1234)), 0);
        assert_eq!(DEFAULT_MELEE_ACTION_HASH, 0x1368_4847);
        // A replayed frame keeps its moves, never pause/death/mission or the vehicle bit.
        for keep in [pflag::MELEE, pflag::CLIMBING, pflag::SCENARIO, pflag::AIM, pflag::CROUCH, pflag::JUMPING, pflag::SPRINT, pflag::ON_DECK] {
            assert_eq!(REPLAY_KEPT_FLAGS & keep, keep);
        }
        for drop in [pflag::PAUSED, pflag::DEAD, pflag::IN_MISSION, pflag::IN_CUTSCENE, pflag::IN_VEHICLE] {
            assert_eq!(REPLAY_KEPT_FLAGS & drop, 0);
        }
    }

    #[test]
    fn linux_js_event_maps_sticks_triggers_and_buttons() {
        let mut gp = GamepadState::default();
        // Axis 1 full up (-32767 -> move_y = +1.0)
        let ev_up = [0, 0, 0, 0, 0x01, 0x80, 2, 1];
        apply_linux_js_event(ev_up, &mut gp);
        assert!(gp.move_y > 0.99);
        // Axis 5 RT full pressed (+32767 -> rt = 1.0), Axis 2 LT resting (-32767 -> lt = 0.0)
        apply_linux_js_event([0, 0, 0, 0, 0xff, 0x7f, 2, 5], &mut gp);
        apply_linux_js_event([0, 0, 0, 0, 0x01, 0x80, 2, 2], &mut gp);
        assert!(gp.rt > 0.99 && gp.lt < 0.01);
        // Button 0 pressed -> jump_edge; init event (0x81) does NOT fire edge
        apply_linux_js_event([0, 0, 0, 0, 1, 0, 0x81, 0], &mut gp);
        assert!(!gp.jump_edge);
        apply_linux_js_event([0, 0, 0, 0, 1, 0, 1, 0], &mut gp);
        assert!(gp.jump_edge);
        // Button 3 pressed -> vehicle_edge
        apply_linux_js_event([0, 0, 0, 0, 1, 0, 1, 3], &mut gp);
        assert!(gp.vehicle_edge);
        // Button 6 (Select) + Button 5 (RB) held
        apply_linux_js_event([0, 0, 0, 0, 1, 0, 1, 6], &mut gp);
        apply_linux_js_event([0, 0, 0, 0, 1, 0, 1, 5], &mut gp);
        assert!(gp.select_held && gp.rb_held);
        // Y held then released (short/long press timing lives in HoldButton).
        assert!(gp.y_held);
        apply_linux_js_event([0, 0, 0, 0, 0, 0, 1, 3], &mut gp);
        assert!(!gp.y_held);
        // Right stick up (axis 4) -> look_y +1; D-pad right (axis 6) -> +1, left -> -1.
        apply_linux_js_event([0, 0, 0, 0, 0x01, 0x80, 2, 4], &mut gp);
        assert!(gp.look_y > 0.99);
        apply_linux_js_event([0, 0, 0, 0, 0xff, 0x7f, 2, 6], &mut gp);
        assert_eq!(gp.dpad_x, 1.0);
        apply_linux_js_event([0, 0, 0, 0, 0x01, 0x80, 2, 6], &mut gp);
        assert_eq!(gp.dpad_x, -1.0);
        apply_linux_js_event([0, 0, 0, 0, 0, 0, 2, 6], &mut gp);
        assert_eq!(gp.dpad_x, 0.0);
    }

    #[test]
    fn punch_me_runs_up_stops_and_lands_the_hit_with_the_fist() {
        let player = [0.0, 10.0, 0.0];
        let mut bot = [0.0, 0.0, 0.0];
        let mut c = BotCombatAction::punch_me(0);
        // Approach: runs toward a point 1.25 m short of the player, no impact yet.
        let out = c.step(0, bot, 0.0, Some(player));
        let goal = out.run_to.expect("approaching");
        assert!((goal[1] - (10.0 - PUNCH_STOP_M)).abs() < 1e-3 && out.impact.is_none() && out.flags & pflag::MELEE == 0);
        bot = [0.0, 8.6, 0.0];
        let out = c.step(1_000, bot, 0.0, Some(player));
        assert!(out.flags & pflag::MELEE != 0 && out.hold_still && out.lunge_m == PUNCH_LUNGE_M);
        // MELEE held; the impact lands PUNCH_IMPACT_DELAY_MS into the swing, exactly once.
        assert!(c.step(1_100, bot, 0.0, Some(player)).impact.is_none());
        let hit = c.step(1_000 + PUNCH_IMPACT_DELAY_MS, bot, 0.0, Some(player));
        assert_eq!(hit.impact, Some(ImpactKind::Melee));
        assert!(hit.flags & pflag::MELEE != 0);
        assert!(c.step(1_400, bot, 0.0, Some(player)).impact.is_none());
        assert!(c.step(1_000 + PUNCH_MELEE_HOLD_MS - 1, bot, 0.0, Some(player)).flags & pflag::MELEE != 0);
        let done = c.step(1_000 + PUNCH_MELEE_HOLD_MS, bot, 0.0, Some(player));
        assert!(done.flags & pflag::MELEE == 0 && c.is_idle());
        // Unreachable: gives up after 2.5 s without a hit.
        let mut c = BotCombatAction::punch_me(0);
        let out = c.step(PUNCH_APPROACH_TIMEOUT_MS, [0.0, 0.0, 0.0], 0.0, Some(player));
        assert!(out.impact.is_none() && c.is_idle());
        // A free punch out of reach swings without hurting anyone.
        let mut c = BotCombatAction::free_punch(0, [0.0, 0.0, 0.0], Some(player));
        assert!(c.step(PUNCH_IMPACT_DELAY_MS, [0.0, 0.0, 0.0], 0.0, Some(player)).impact.is_none());
        let mut c = BotCombatAction::free_punch(0, [0.0, 8.5, 0.0], Some(player));
        assert_eq!(c.step(PUNCH_IMPACT_DELAY_MS, [0.0, 8.5, 0.0], 0.0, Some(player)).impact, Some(ImpactKind::Melee));
    }

    #[test]
    fn shoot_me_pre_aims_then_fires_three_spaced_shots_and_holds_the_aim() {
        let player = [5.0, 5.0, 0.0];
        let bot = [0.0, 0.0, 0.0];
        let mut c = BotCombatAction::shoot(0, SHOOT_BURST, true, false);
        // Pre-aim: pistol drawn, AIM held, no shot for 420 ms.
        let out = c.step(0, bot, 0.0, Some(player));
        assert!(out.armed && out.flags & pflag::AIM != 0 && !out.shot && out.face == Some(player));
        assert!(!c.step(SHOOT_PRE_AIM_MS - 1, bot, 0.0, Some(player)).shot);
        let mut shot_times = Vec::new();
        for t in (SHOOT_PRE_AIM_MS..SHOOT_PRE_AIM_MS + 1_000).step_by(33) {
            let out = c.step(t, bot, 0.0, Some(player));
            if out.shot {
                assert_eq!(out.impact, Some(ImpactKind::Bullet));
                shot_times.push(t);
            }
        }
        assert_eq!(shot_times.len(), usize::from(SHOOT_BURST));
        assert!(shot_times.windows(2).all(|w| w[1] - w[0] >= SHOOT_GAP_MS - 33 && w[1] - w[0] <= SHOOT_GAP_MS + 33));
        // Follow-through: aim held, then idle.
        let last = *shot_times.last().unwrap();
        assert!(c.step(last + SHOOT_FOLLOW_MS - 50, bot, 0.0, Some(player)).flags & pflag::AIM != 0);
        assert!(c.step(last + SHOOT_FOLLOW_MS + 1, bot, 0.0, Some(player)).flags & pflag::AIM == 0);
        assert!(c.is_idle());
        // A free shot only hits when you stand in the Bot's sights.
        assert!(shot_hits(bot, 0.0, [0.0, 20.0, 0.0]));
        assert!(!shot_hits(bot, 0.0, [10.0, 10.0, 0.0]));
        assert!(!shot_hits(bot, 0.0, [0.0, 80.0, 0.0]));
        let mut c = BotCombatAction::shoot(0, 1, false, true);
        let out = c.step(0, bot, 0.0, Some([10.0, 10.0, 0.0]));
        assert!(out.shot && out.impact.is_none());
        assert!(aim_lock_on(bot, 0.0, [3.0, 10.0, 0.0]) && !aim_lock_on(bot, 0.0, [0.0, -10.0, 0.0]));
    }

    #[test]
    fn y_short_press_and_long_hold_are_told_apart() {
        let mut y = HoldButton::default();
        assert_eq!(y.step(true, 0.0), None);
        assert_eq!(y.step(true, 200.0), None);
        assert_eq!(y.step(false, 250.0), Some(Press::Short));
        assert_eq!(y.step(false, 300.0), None);
        assert_eq!(y.step(true, 1_000.0), None);
        assert_eq!(y.step(true, 1_000.0 + Y_LONG_PRESS_MS), Some(Press::Long));
        assert_eq!(y.step(true, 2_000.0), None, "fires once per hold");
        assert_eq!(y.step(false, 2_100.0), None, "no short press after a long hold");
    }

    #[test]
    fn smart_vehicle_enters_as_driver_or_passenger_never_kicking_you_out() {
        let car = |pos: [f32; 3], owner: u8| KnownVehicle {
            owner_id: owner,
            model: DEFAULT_BOT_VEHICLE_MODEL,
            kind: VehicleKind::Ground,
            pos,
            vel: [0.0; 3],
            rot: [0.0; 3],
            flags: 0,
            steer_i8: 0,
            yaw_rate_mrad: 0,
        };
        let mut vehicles = BTreeMap::new();
        vehicles.insert(3, car([5.0, 0.0, 0.0], 1));
        vehicles.insert(4, car([40.0, 0.0, 0.0], 2));
        let bot = [0.0, 0.0, 0.0];
        assert_eq!(plan_smart_vehicle(true, false, bot, 0.0, &vehicles, &[], None), SmartVehiclePlan::ExitVehicle);
        assert_eq!(plan_smart_vehicle(false, true, bot, 0.0, &vehicles, &[], None), SmartVehiclePlan::StepOffDeck);
        // Nobody drives car #3 (5 m away): the Bot takes the wheel.
        assert_eq!(plan_smart_vehicle(false, false, bot, 0.0, &vehicles, &[], None), SmartVehiclePlan::EnterDriver(3));
        // You drive car #3: the Bot rides along as passenger.
        let you = PlayerState { player_id: 1, flags: pflag::IN_VEHICLE, vehicle_net_id: 3, seat: DRIVER_SEAT, ..PlayerState::default() };
        assert_eq!(plan_smart_vehicle(false, false, bot, 0.0, &vehicles, &[], Some(&you)), SmartVehiclePlan::EnterPassenger(3));
        // You sit as a passenger: the wheel is free.
        let you_pass = PlayerState { seat: 0, ..you };
        assert_eq!(plan_smart_vehicle(false, false, bot, 0.0, &vehicles, &[], Some(&you_pass)), SmartVehiclePlan::EnterDriver(3));
        // Nothing within 15 m: spawn one.
        assert_eq!(plan_smart_vehicle(false, false, [100.0, 100.0, 0.0], 0.0, &vehicles, &[], None), SmartVehiclePlan::SpawnAndBoard);
    }

    #[test]
    fn smart_vehicle_prefers_drivable_cars_in_front_and_moving_city_traffic() {
        let street_slot = |model_hash: u64, pos: [f32; 3], vel: [f32; 3], flags: u16| coop_ipc::PopVehSlot {
            active: 1,
            veh_kind: VehicleKind::Ground as u8,
            model_hash,
            pos,
            vel,
            rot: [0.0, 0.0, 0.3],
            flags,
            ..Default::default()
        };
        let shared_car = |pos: [f32; 3]| KnownVehicle {
            owner_id: 1,
            model: DEFAULT_BOT_VEHICLE_MODEL,
            kind: VehicleKind::Ground,
            pos,
            vel: [0.0; 3],
            rot: [0.0; 3],
            flags: vflag::ENGINE_ON,
            steer_i8: 0,
            yaw_rate_mrad: 0,
        };
        let bot = [0.0, 0.0, 0.0];
        // Bot faces east (heading -pi/2: forward (-sin, cos) = (+1, 0)).
        let east = -std::f32::consts::FRAC_PI_2;

        // 1. Moving city traffic at 12 m/s (~43 km/h) is adoptable now (was 3.5 m/s).
        let traffic = street_slot(0x7777, [6.0, 0.0, 0.0], [12.0, 0.0, 0.0], vflag::ENGINE_ON);
        assert!(matches!(
            plan_smart_vehicle(false, false, bot, east, &BTreeMap::new(), &[traffic], None),
            SmartVehiclePlan::AdoptStreet { model: 0x7777, .. }
        ));
        let too_fast = street_slot(0x7778, [6.0, 0.0, 0.0], [14.5, 0.0, 0.0], vflag::ENGINE_ON);
        assert_eq!(plan_smart_vehicle(false, false, bot, east, &BTreeMap::new(), &[too_fast], None), SmartVehiclePlan::SpawnAndBoard);

        // 2. Facing: an empty car 7 m in front beats an empty car 6 m behind.
        let ahead = street_slot(0xa1, [7.0, 0.0, 0.0], [0.0; 3], 0);
        let behind = street_slot(0xb1, [-6.0, 0.0, 0.0], [0.0; 3], 0);
        assert!(matches!(
            plan_smart_vehicle(false, false, bot, east, &BTreeMap::new(), &[behind, ahead], None),
            SmartVehiclePlan::AdoptStreet { model: 0xa1, .. }
        ));
        // Turned around (facing west), the other one is in front.
        assert!(matches!(
            plan_smart_vehicle(false, false, bot, std::f32::consts::FRAC_PI_2, &BTreeMap::new(), &[behind, ahead], None),
            SmartVehiclePlan::AdoptStreet { model: 0xb1, .. }
        ));

        // 3. You sit at the wheel of shared car #5, 6 m behind the Bot; a street car is 7 m in front:
        // the Bot takes the street car instead of your passenger seat.
        let mut shared = BTreeMap::new();
        shared.insert(5, shared_car([-6.0, 0.0, 0.0]));
        let you = PlayerState { player_id: 1, flags: pflag::IN_VEHICLE, vehicle_net_id: 5, seat: DRIVER_SEAT, ..PlayerState::default() };
        assert!(matches!(
            plan_smart_vehicle(false, false, bot, east, &shared, &[ahead], Some(&you)),
            SmartVehiclePlan::AdoptStreet { model: 0xa1, .. }
        ));
        // Your car right in front (3 m) is the immediate target: ride along.
        shared.insert(5, shared_car([3.0, 0.0, 0.0]));
        assert_eq!(plan_smart_vehicle(false, false, bot, east, &shared, &[ahead], Some(&you)), SmartVehiclePlan::EnterPassenger(5));
        // Your car 9 m away (beyond 6.5 m) never wins over a drivable car, even a farther one.
        shared.insert(5, shared_car([9.0, 0.0, 0.0]));
        let far_ahead = street_slot(0xa2, [12.0, 0.5, 0.0], [0.0; 3], 0);
        assert!(matches!(
            plan_smart_vehicle(false, false, bot, east, &shared, &[far_ahead], Some(&you)),
            SmartVehiclePlan::AdoptStreet { model: 0xa2, .. }
        ));
        // With nothing drivable near, the Bot still rides along with you.
        assert_eq!(plan_smart_vehicle(false, false, bot, east, &shared, &[], Some(&you)), SmartVehiclePlan::EnterPassenger(5));
        // A shared car nobody drives is drivable and preferred over your passenger seat.
        shared.insert(6, shared_car([5.0, 1.0, 0.0]));
        assert_eq!(plan_smart_vehicle(false, false, bot, east, &shared, &[], Some(&you)), SmartVehiclePlan::EnterDriver(6));
    }

    #[test]
    fn owner_echo_never_demotes_the_bot_and_the_driver_claim_retries_then_exits() {
        let you_driving = PlayerState { player_id: 1, flags: pflag::IN_VEHICLE, vehicle_net_id: 2, seat: DRIVER_SEAT, ..PlayerState::default() };
        let you_on_foot = PlayerState { player_id: 1, ..PlayerState::default() };
        let you_passenger = PlayerState { seat: 0, ..you_driving };
        // VehicleOwnerChanged { net_id: 2, new_owner_id: 1 } right after you stepped off: the wheel is empty.
        assert_eq!(seat_after_owner_change(DRIVER_SEAT, Some(&you_on_foot), 2), DRIVER_SEAT);
        assert_eq!(seat_after_owner_change(DRIVER_SEAT, None, 2), DRIVER_SEAT);
        assert_eq!(seat_after_owner_change(DRIVER_SEAT, Some(&you_passenger), 2), DRIVER_SEAT);
        // You really sit at the wheel of #2: the Bot moves over.
        assert_eq!(seat_after_owner_change(DRIVER_SEAT, Some(&you_driving), 2), 0);
        // Driving another car does not count.
        assert_eq!(seat_after_owner_change(DRIVER_SEAT, Some(&you_driving), 3), DRIVER_SEAT);

        // The claim: first ask goes with the entry, then every 350 ms (at most 4), out at 1.6 s.
        let mut claim = DriverClaim::default();
        assert_eq!(claim.step(2, DRIVER_SEAT, false, false, 1_000), ClaimStep::Wait);
        assert_eq!(claim.step(2, DRIVER_SEAT, false, false, 1_200), ClaimStep::Wait);
        assert_eq!(claim.step(2, DRIVER_SEAT, false, false, 1_350), ClaimStep::Resend);
        assert_eq!(claim.step(2, DRIVER_SEAT, false, false, 1_500), ClaimStep::Wait);
        assert_eq!(claim.step(2, DRIVER_SEAT, false, false, 1_700), ClaimStep::Resend);
        assert_eq!(claim.step(2, DRIVER_SEAT, false, false, 2_050), ClaimStep::Resend);
        assert_eq!(claim.step(2, DRIVER_SEAT, false, false, 2_400), ClaimStep::Resend);
        assert_eq!(claim.step(2, DRIVER_SEAT, false, false, 2_550), ClaimStep::Wait, "at most 4 re-asks");
        assert_eq!(claim.step(2, DRIVER_SEAT, false, false, 2_600), ClaimStep::GiveUp);
        // Granted in time: nothing more to do.
        let mut claim = DriverClaim::default();
        assert_eq!(claim.step(2, DRIVER_SEAT, false, false, 0), ClaimStep::Wait);
        assert_eq!(claim.step(2, DRIVER_SEAT, true, false, 300), ClaimStep::Idle);
        assert_eq!(claim.step(2, DRIVER_SEAT, true, false, 5_000), ClaimStep::Idle);
        // You take the wheel meanwhile: passenger, never a fight.
        let mut claim = DriverClaim::default();
        assert_eq!(claim.step(2, DRIVER_SEAT, false, false, 0), ClaimStep::Wait);
        assert_eq!(claim.step(2, DRIVER_SEAT, false, true, 100), ClaimStep::Passenger);
        // Riding as a passenger or on foot: no claim at all.
        assert_eq!(claim.step(2, 0, false, false, 200), ClaimStep::Idle);
        assert_eq!(claim.step(0, DRIVER_SEAT, false, false, 300), ClaimStep::Idle);
    }

    #[test]
    fn smart_vehicle_adopts_nearby_street_cars_prioritizes_empty_and_dedups_shared() {
        let street_slot = |model_hash: u64, kind: VehicleKind, pos: [f32; 3], vel: [f32; 3], heading: f32, flags: u16| coop_ipc::PopVehSlot {
            active: 1,
            veh_kind: kind as u8,
            model_hash,
            pos,
            vel,
            rot: [0.0, 0.0, heading],
            flags,
            ..Default::default()
        };
        let bot = [100.0, 200.0, 14.5];
        let mut shared = BTreeMap::new();

        // 1. Empty street car at 6.0 m beats occupied slow traffic car at 4.5 m via empty-car priority bonus,
        // while fast occupied traffic (16 m/s, above the 14 m/s ceiling) and mission-locked cars are rejected.
        let fast_traffic = street_slot(0x1111, VehicleKind::Ground, [102.5, 200.0, 14.5], [0.0, 16.0, 0.0], 0.4, vflag::ENGINE_ON);
        let locked_car = street_slot(0x2222, VehicleKind::Ground, [101.8, 200.0, 14.5], [0.0; 3], 0.2, vflag::MISSION_LOCKED);
        let slow_occupied = street_slot(0x3333, VehicleKind::Ground, [104.5, 200.0, 14.5], [0.0, 1.8, 0.0], 0.8, vflag::ENGINE_ON);
        let empty_parked = street_slot(0x4444, VehicleKind::Bike, [106.0, 200.0, 14.8], [0.0; 3], 1.25, 0);
        let street = [fast_traffic, locked_car, slow_occupied, empty_parked];

        assert_eq!(
            plan_smart_vehicle(false, false, bot, 0.0, &shared, &street, None),
            SmartVehiclePlan::AdoptStreet {
                model: 0x4444,
                kind: VehicleKind::Bike,
                pos: [106.0, 200.0, 14.8],
                heading: 1.25,
            }
        );

        // 2. Shared vehicle at 11.0 m loses to closer unbound street car at 6.0 m -> AdoptStreet.
        shared.insert(
            7,
            KnownVehicle {
                owner_id: 1,
                model: DEFAULT_BOT_VEHICLE_MODEL,
                kind: VehicleKind::Ground,
                pos: [111.0, 200.0, 14.5],
                vel: [0.0; 3],
                rot: [0.0, 0.0, 0.5],
                flags: 0,
                steer_i8: 0,
                yaw_rate_mrad: 0,
            },
        );
        assert_eq!(
            plan_smart_vehicle(false, false, bot, 0.0, &shared, &[empty_parked], None),
            SmartVehiclePlan::AdoptStreet {
                model: 0x4444,
                kind: VehicleKind::Bike,
                pos: [106.0, 200.0, 14.8],
                heading: 1.25,
            }
        );

        // 3. Shared vehicle at 5.0 m wins over unbound street car at 6.0 m -> EnterDriver(7).
        shared.get_mut(&7).unwrap().pos = [105.0, 200.0, 14.5];
        assert_eq!(
            plan_smart_vehicle(false, false, bot, 0.0, &shared, &[empty_parked], None),
            SmartVehiclePlan::EnterDriver(7)
        );

        // 4. Street slot sitting within 1.5 m of already-shared vehicle #7 is deduplicated (never re-registered!).
        let duplicate_slot = street_slot(0x9999, VehicleKind::Ground, [104.3, 200.2, 14.5], [0.0; 3], 0.5, 0);
        assert_eq!(
            plan_smart_vehicle(false, false, bot, 0.0, &shared, &[duplicate_slot], None),
            SmartVehiclePlan::EnterDriver(7)
        );

        // 5. Only rejected/far (> 15 m) street cars and no shared car within 15 m -> SpawnAndBoard fallback.
        shared.clear();
        let far_street = street_slot(0x5555, VehicleKind::Ground, [120.0, 200.0, 14.5], [0.0; 3], 0.0, 0);
        assert_eq!(
            plan_smart_vehicle(false, false, bot, 0.0, &shared, &[fast_traffic, locked_car, far_street], None),
            SmartVehiclePlan::SpawnAndBoard
        );

        // 6. Nearby unbound marina boat within 20 m is discovered for ToggleDeck / StandOnBoatDeck.
        let marina_boat = street_slot(0xB0A7, VehicleKind::Boat, [114.0, 206.0, 0.4], [0.0; 3], 2.1, 0);
        assert_eq!(
            select_nearby_street_boat(&[far_street, marina_boat], &shared, bot, None, STREET_BOAT_DECK_RADIUS_M),
            Some((0xB0A7, [114.0, 206.0, 0.4], 2.1))
        );
    }

    #[test]
    fn sample_ground_z_hint_follows_slopes_and_rejects_overpasses_and_airborne() {
        let mut pop = coop_ipc::LocalPopSnapshot::default();
        // Overpass car 26 m overhead at XY distance 2 m -> MUST be rejected (|dz| >= 18 m)!
        pop.vehs[0] = coop_ipc::PopVehSlot {
            active: 1,
            veh_kind: VehicleKind::Ground as u8,
            model_hash: 0x1111,
            pos: [52.0, 100.0, 38.0],
            vel: [0.0, 12.0, 0.0],
            ..Default::default()
        };
        // Helicopter at Z = 22 m -> MUST be rejected (VehicleKind::Air)!
        pop.vehs[1] = coop_ipc::PopVehSlot {
            active: 1,
            veh_kind: VehicleKind::Air as u8,
            model_hash: 0x2222,
            pos: [51.0, 100.0, 22.0],
            vel: [0.0; 3],
            ..Default::default()
        };
        // Airborne jumping car with vz = 6.5 m/s -> MUST be rejected (|vz| > 4.0)!
        pop.vehs[2] = coop_ipc::PopVehSlot {
            active: 1,
            veh_kind: VehicleKind::Ground as u8,
            model_hash: 0x3333,
            pos: [51.0, 101.0, 19.0],
            vel: [0.0, 8.0, 6.5],
            ..Default::default()
        };
        // Grounded street car on uphill ramp 4 m ahead at Z = 16.4 m -> ACCEPTED!
        pop.vehs[3] = coop_ipc::PopVehSlot {
            active: 1,
            veh_kind: VehicleKind::Ground as u8,
            model_hash: 0x4444,
            pos: [50.0, 104.0, 16.4],
            vel: [0.0, 5.0, 0.4],
            ..Default::default()
        };
        pop.veh_count = 4;

        // Grounded sidewalk ped on ramp 5 m ahead at Z = 16.8 m -> ACCEPTED!
        pop.peds[0] = coop_ipc::PopPedSlot {
            active: 1,
            pos: [51.0, 105.0, 16.8],
            vel: [0.0, 1.4, 0.1],
            ..Default::default()
        };
        pop.ped_count = 1;

        // Real player is 32 m behind at flat base Z = 10.0 m (outside nearest+12 m blend window, so no downhill drag!).
        let rp_behind = PlayerState {
            player_id: 1,
            pos: [50.0, 68.0, 10.0],
            vel: [0.0; 3],
            ..Default::default()
        };

        let mut bot_pos = [50.0, 100.0, 12.0];
        let hint = sample_ground_z_hint(bot_pos, None, Some(&pop), Some(&rp_behind)).expect("slope Z hint");
        assert!(
            (16.3..=16.8).contains(&hint),
            "expected uphill ramp Z ~16.55 m (ignoring 38 m overpass & 10 m base), got {hint:.3}"
        );

        // Stationary car does not bob vertically; moving car slews smoothly up to 6.0 * dt m/s toward hint_z.
        assert_eq!(slew_ground_z(bot_pos[2], Some(hint), 0.0, 0.033), 12.0);
        let z_one_tick = slew_ground_z(bot_pos[2], Some(hint), 12.0, 0.033);
        assert!(
            (z_one_tick - (12.0 + 6.0 * 0.033)).abs() < 1e-4,
            "1 tick slew capped at 6.0*dt: {z_one_tick}"
        );
        for _ in 0..45 {
            bot_pos[2] = slew_ground_z(bot_pos[2], Some(hint), 12.0, 0.033);
        }
        assert!((bot_pos[2] - hint).abs() < 0.05, "converges smoothly to hill elevation: {}", bot_pos[2]);

        // Beyond 40 m XY with no nearby pop references -> None (never drags Z across the map!).
        let far_player = PlayerState { player_id: 1, pos: [200.0, 200.0, 2.0], ..Default::default() };
        assert_eq!(sample_ground_z_hint(bot_pos, None, None, Some(&far_player)), None);
    }

    #[test]
    fn right_stick_orbits_the_car_camera_and_recentres_when_released() {
        let mut o = (0.0, 0.0);
        for _ in 0..30 {
            o = step_cam_orbit(o, 1.0, 1.0, true, 0.033);
        }
        assert!(o.0 > 1.5 && o.1 > 0.3 && o.1 <= coop_ipc::BOT_CAM_PITCH_MAX);
        for _ in 0..90 {
            o = step_cam_orbit(o, 0.0, 0.0, true, 0.033);
        }
        assert_eq!(o, (0.0, 0.0));
        // On foot the stick X turns the Bot, not the camera.
        assert_eq!(step_cam_orbit((0.0, 0.0), 1.0, 0.0, false, 0.033).0, 0.0);
    }

    #[test]
    fn exclusive_gamepad_router_isolates_player_and_bot_with_debounced_combo() {
        let mut r = GamepadRouter::default();
        assert_eq!(r.target(), GamepadTarget::Player);

        // In Player mode, bot receives zero stick/trigger/action inputs.
        let moving = GamepadState { move_y: 1.0, rt: 1.0, jump_edge: true, ..Default::default() };
        let (toggled, bot_in) = r.route(moving, 100.0);
        assert!(!toggled);
        assert_eq!(bot_in, GamepadState::default());

        // Select + RB toggles Player -> Bot (with zero bot leakage on toggle frame).
        let combo = GamepadState { select_held: true, rb_held: true, move_y: 1.0, ..Default::default() };
        let (toggled, bot_in) = r.route(combo, 200.0);
        assert!(toggled && r.target() == GamepadTarget::Bot);
        assert_eq!(bot_in, GamepadState::default());

        // Release combo, then normal inputs flow to Bot.
        let _ = r.route(GamepadState::default(), 250.0);
        let (toggled, bot_in) = r.route(moving, 300.0);
        assert!(!toggled && bot_in.move_y == 1.0 && bot_in.rt == 1.0 && bot_in.jump_edge);

        // Debounce blocks toggling again within 500 ms.
        let (toggled, _) = r.route(combo, 500.0);
        assert!(!toggled && r.target() == GamepadTarget::Bot);
        let _ = r.route(GamepadState::default(), 650.0);

        // After 500 ms, Select + LB toggles cleanly back to Player.
        let combo_lb = GamepadState { select_held: true, lb_held: true, ..Default::default() };
        let (toggled, bot_in) = r.route(combo_lb, 750.0);
        assert!(toggled && r.target() == GamepadTarget::Player);
        assert_eq!(bot_in, GamepadState::default());
    }

    #[test]
    fn smooth_bot_vehicle_inertia_accelerates_brakes_and_coasts_realistically() {
        let mut kin = VehicleKinematics::default();
        let mut pos = [0.0f32; 3];
        let mut h = 0.0f32;
        // One 33 ms tick of full throttle accelerates smoothly (~8 m/s^2), NOT jumping to 12 m/s!
        let (p1, _, h1, spd1) = step_vehicle_drive_smooth(pos, h, &mut kin, 1.0, 0.0, 12.0, false, 0.033);
        pos = p1;
        h = h1;
        assert!(spd1 > 0.2 && spd1 < 0.35, "smooth initial accel, got {spd1}");
        // After 2 seconds of throttle, reaches cruise speed 12 m/s.
        for _ in 0..60 {
            let (np, _, nh, _) = step_vehicle_drive_smooth(pos, h, &mut kin, 1.0, 0.0, 12.0, false, 0.033);
            pos = np;
            h = nh;
        }
        assert!((kin.speed - 12.0).abs() < 0.05);
        // Releasing throttle coasts down smoothly via drag instead of instantly halting.
        let (_, _, _, spd_coast) = step_vehicle_drive_smooth(pos, h, &mut kin, 0.0, 0.0, 12.0, false, 0.1);
        assert!(spd_coast > 11.0 && spd_coast < 11.9, "coasting drag: {spd_coast}");
        // Braking decelerates faster than coasting.
        let before_brake = kin.speed;
        let (_, _, _, spd_brake) = step_vehicle_drive_smooth(pos, h, &mut kin, -1.0, 0.0, 12.0, false, 0.1);
        assert!(before_brake - spd_brake > 1.0, "braking decelerates briskly");
    }

    #[test]
    fn circle_drive_keeps_constant_radius_and_tangential_speed() {
        let center = [100.0, 200.0, 5.0];
        let (p, v, _h, _a) = step_circle_drive(center, 0.0, 16.0, 10.0, 0.033);
        let r = ((p[0] - center[0]).powi(2) + (p[1] - center[1]).powi(2)).sqrt();
        let spd = (v[0] * v[0] + v[1] * v[1]).sqrt();
        assert!((r - 16.0).abs() < 0.01);
        assert!((spd - 10.0).abs() < 0.05);
    }

    #[test]
    fn on_foot_smooth_accelerates_north_and_tracks_ground_z() {
        let mut pos = [0.0, 0.0, 2.0];
        let mut vel = [0.0; 3];
        let mut h = 0.0;
        let mut spd = 0.0;
        for _ in 0..30 {
            let (np, nv, nh, s) = step_on_foot_smooth(pos, vel, h, 1.0, 0.0, 0.0, false, 0.033);
            pos = np;
            vel = nv;
            h = nh;
            spd = s;
        }
        assert!(pos[0].abs() < 1e-4);
        assert!(pos[1] > 2.0 && (spd - WALK_SPEED_MS).abs() < 0.05);
        let z = track_ground_z(2.0, [5.0, 5.0, 6.0], pos, 0.1);
        assert!(z > 2.5 && z < 6.0, "smooth Z tracking on hills: {z}");
        assert_eq!(compass_label(0.0), "↑ N");
        assert_eq!(compass_label(270.0), "→ E");
    }

    #[test]
    fn camera_relative_wasd_moves_intuitively_even_when_bot_faces_opposite_player() {
        // Real player faces North (heading = 0 -> fwd=(0,1), right=(1,0)),
        // while Bot spawned facing South (heading = PI, looking at the player).
        let player_h = 0.0f32;
        let bot_h = std::f32::consts::PI;

        // Pressing W (fwd_in = +1.0) MUST move Bot North (+Y, away from player's camera)
        // and turn Bot toward North (not South!).
        let mut pos = [0.0, 5.0, 2.0];
        let mut vel = [0.0; 3];
        let mut h = bot_h;
        for _ in 0..20 {
            let (np, nv, nh, _) = step_on_foot_relative(pos, vel, h, player_h, 1.0, 0.0, 0.0, false, 0.033);
            pos = np;
            vel = nv;
            h = nh;
        }
        assert!(pos[1] > 6.0 && pos[0].abs() < 1e-3, "W moves away/North (+Y): {pos:?}");

        // Pressing D (right_in = +1.0) MUST move Bot East (+X, to player's screen right).
        let mut pos_d = [0.0, 5.0, 2.0];
        let mut vel_d = [0.0; 3];
        let mut h_d = bot_h;
        for _ in 0..20 {
            let (np, nv, nh, _) = step_on_foot_relative(pos_d, vel_d, h_d, player_h, 0.0, 1.0, 0.0, false, 0.033);
            pos_d = np;
            vel_d = nv;
            h_d = nh;
        }
        assert!(pos_d[0] > 1.0 && (pos_d[1] - 5.0).abs() < 1e-3, "D moves screen-right (+X): {pos_d:?}");
        // Bot faces East (~3*PI/2 where fwd = (-sin h, cos h)).
        assert!((-h_d.sin()) > 0.9, "bot turns to face East travel dir: h={h_d}");
    }

    #[test]
    fn bot_camera_target_moves_relative_to_bot_facing_without_spinning() {
        // Real player faces North (0), Bot faces East (3*PI/2 -> fwd=(+1,0), right=(0,-1)).
        let player_h = 0.0f32;
        let east_h = 3.0 * std::f32::consts::FRAC_PI_2;

        // In GamepadTarget::Bot mode, pressing W walks East (+X, straight ahead of Bot's camera).
        let mut pos = [0.0, 0.0, 2.0];
        let mut vel = [0.0; 3];
        let mut h = east_h;
        let mut latch = None;
        for _ in 0..20 {
            let ref_h = resolve_on_foot_ref_heading(GamepadTarget::Bot, h, Some(player_h), false, &mut latch, 1.0, 0.0, 0.0, 0.033);
            let (np, nv, nh, _) = step_on_foot_relative(pos, vel, h, ref_h, 1.0, 0.0, 0.0, false, 0.033);
            pos = np;
            vel = nv;
            h = nh;
        }
        assert!(pos[0] > 1.0 && pos[1].abs() < 1e-2, "W moves Bot forward (+X East): {pos:?}");

        // Holding S walks steadily West (-X, toward Bot's chase camera) without spinning in circles.
        let mut pos_s = [0.0, 0.0, 2.0];
        let mut vel_s = [0.0; 3];
        let mut h_s = east_h;
        let mut latch_s = None;
        for _ in 0..30 {
            let ref_h = resolve_on_foot_ref_heading(GamepadTarget::Bot, h_s, Some(player_h), false, &mut latch_s, -1.0, 0.0, 0.0, 0.033);
            let (np, nv, nh, _) = step_on_foot_relative(pos_s, vel_s, h_s, ref_h, -1.0, 0.0, 0.0, false, 0.033);
            pos_s = np;
            vel_s = nv;
            h_s = nh;
        }
        assert!(pos_s[0] < -1.5 && pos_s[1].abs() < 1e-2, "S walks straight back (-X West): {pos_s:?}");

        // Switching back to GamepadTarget::Player clears latch and uses real player's heading.
        let ref_player = resolve_on_foot_ref_heading(GamepadTarget::Player, east_h, Some(player_h), false, &mut latch_s, 1.0, 0.0, 0.0, 0.033);
        assert_eq!(ref_player, player_h);
        assert!(latch_s.is_none());
    }

    #[test]
    fn vehicle_steering_sign_matches_left_ccw_and_right_cw() {
        // Car starts facing North (h = 0, nose along +Y).
        // Pressing A (steer_in = -1.0 -> steer left) MUST rotate CCW (+heading -> nose bends toward -X West).
        let mut kin_l = VehicleKinematics { speed: 10.0, ..Default::default() };
        let mut pos_l = [0.0f32; 3];
        let mut h_l = 0.0f32;
        for _ in 0..15 {
            let (np, _, nh, _) = step_vehicle_drive_smooth(pos_l, h_l, &mut kin_l, 1.0, -1.0, 15.0, false, 0.033);
            pos_l = np;
            h_l = nh;
        }
        assert!(h_l > 0.2 && h_l < std::f32::consts::PI, "A steers left (+heading CCW): {h_l}");
        assert!(pos_l[0] < -0.5, "A curves left (-X): {pos_l:?}");
        assert!(kin_l.steer < -0.3, "left wheel steer angle negative: {}", kin_l.steer);

        // Pressing D (steer_in = +1.0 -> steer right) MUST rotate CW (-heading -> wraps near TAU, nose bends toward +X East).
        let mut kin_r = VehicleKinematics { speed: 10.0, ..Default::default() };
        let mut pos_r = [0.0f32; 3];
        let mut h_r = 0.0f32;
        for _ in 0..15 {
            let (np, _, nh, _) = step_vehicle_drive_smooth(pos_r, h_r, &mut kin_r, 1.0, 1.0, 15.0, false, 0.033);
            pos_r = np;
            h_r = nh;
        }
        assert!(h_r > std::f32::consts::PI && h_r < std::f32::consts::TAU - 0.2, "D steers right (-heading CW): {h_r}");
        assert!(pos_r[0] > 0.5, "D curves right (+X): {pos_r:?}");
        assert!(kin_r.steer > 0.3, "right wheel steer angle positive: {}", kin_r.steer);
    }

    #[test]
    fn sim_open_world_bubble_streams_mtu_safe_cars_police_and_recycles_killed_peds() {
        let mut sim = SimWorldBubble::new();
        let anchor = [120.0, -45.0, 12.0];
        let no_ground = |_: [f32; 3]| None;
        let (vehs, peds, dp, dv) = sim.step(anchor, 0.0, None, &no_ground, 0.1, 1_000);
        assert!(dp.is_empty() && dv.is_empty());
        assert_eq!(vehs.len(), 4);
        assert_eq!(peds.len(), 8);
        assert_eq!(vehs.iter().filter(|v| v.kind == PopVehKind::Police && (v.flags & vflag::SIRENS) != 0).count(), 1);
        assert!(vehs.iter().all(|v| v.steer_i8 >= 0 && v.model_hash == DEFAULT_BOT_VEHICLE_MODEL));
        assert_eq!(peds.iter().filter(|p| p.veh_net_id != 0 && p.seat == DRIVER_SEAT).count(), 4);
        assert!(peds.iter().any(|p| p.kind == PopPedKind::MissionHostile && (p.flags & pop_pflag::COMBAT) != 0));

        // Verify MTU safety of sealed batches.
        let key = Key::from_secret("sim-world-test");
        let (cx, cy) = sim_cell_of(anchor);
        for b in pop_veh_batches(1, cx, cy, 1, &vehs) {
            let wire = seal_unreliable(&key, 2, 1, 1, &b);
            assert!(wire.len() <= 1050, "veh batch {} B > 1050 B", wire.len());
        }
        for b in pop_ped_batches(1, cx, cy, 2, &peds) {
            let wire = seal_unreliable(&key, 2, 1, 2, &b);
            assert!(wire.len() <= 1050, "ped batch {} B > 1050 B", wire.len());
        }

        // Verify brake lights trigger across the cycle.
        let mut saw_brake = false;
        for step in 1..40 {
            let (vs, _, _, _) = sim.step(anchor, 0.0, None, &no_ground, 0.2, 1_000 + step * 200);
            if vs.iter().any(|v| (v.flags & vflag::BRAKE_LIGHTS) != 0) {
                saw_brake = true;
                break;
            }
        }
        assert!(saw_brake, "simulated street cars should visibly cycle brake lights");

        // Verify impact reduces HP -> kills -> despawns & respawns with fresh ID after 3 s.
        let msg = sim.apply_impact(false, 24, 200, 10_000).unwrap();
        assert!(msg.contains("eliminated"));
        let (_, peds_dead, dp_before, _) = sim.step(anchor, 0.0, None, &no_ground, 0.1, 11_000);
        assert!(dp_before.is_empty());
        assert!(peds_dead.iter().any(|p| p.net_id == 24 && (p.flags & pop_pflag::DEAD) != 0));
        let (_, peds_respawned, dp_after, _) = sim.step(anchor, 0.0, None, &no_ground, 0.1, 13_500);
        assert_eq!(dp_after, vec![24]);
        assert!(peds_respawned.iter().any(|p| p.net_id >= 100 && p.kind == PopPedKind::MissionHostile && p.health == 200));
    }

    #[test]
    fn sim_world_cars_drive_a_latched_two_lane_stadium_that_is_c1_and_stays_in_the_street() {
        let no_ground = |_: [f32; 3]| None;
        let mut sim = SimWorldBubble::new();
        // A real street car 20 m away heading east (-pi/2) seeds the corridor on its road.
        let street_h = -std::f32::consts::FRAC_PI_2;
        let street_car = [140.0, -45.0, 12.0];
        let player = [120.0, -45.0, 12.0];
        let _ = sim.step(player, 1.0, Some((street_car, street_h)), &no_ground, 0.1, 0);
        let c = sim.corridor().expect("latched");
        assert!((c.road_heading - street_h.rem_euclid(std::f32::consts::TAU)).abs() < 1e-5);
        // The road's center lies 1.6 m left of the car's lane (north, facing east).
        assert!((c.origin[0] - 140.0).abs() < 1e-4 && (c.origin[1] - (-45.0 + SIM_LANE_CENTER_SHIFT_M)).abs() < 1e-4, "{c:?}");

        // 60 s of 10 Hz steps while the player wanders up to 80 m around: the corridor never moves,
        // every car stays inside the 2-lane width, speeds stay realistic, and the motion is C1.
        let dt = 0.1f32;
        let mut prev: Option<Vec<PopVehState>> = None;
        let mut saw_uturn_brake = false;
        let mut saw_straight_cruise = false;
        for k in 1..600u64 {
            let wander = [c.origin[0] + 70.0 * (k as f32 * 0.01).sin(), c.origin[1] + 30.0 * (k as f32 * 0.013).cos(), 12.0];
            let (vehs, _, dp, dv) = sim.step(wander, 0.0, None, &no_ground, dt, k * 100);
            assert!(dp.is_empty() && dv.is_empty(), "no re-latch inside 95 m");
            assert_eq!(sim.corridor().unwrap().origin, c.origin, "never re-centered as the player walks");
            for v in &vehs {
                let (u, w) = c.to_local(v.pos);
                assert!(w.abs() <= 3.5 + 1e-3, "lateral {w:.3} m outside the street lanes");
                assert!(u.abs() <= SIM_HALF_STRAIGHT_M + SIM_LANE_OFFSET_M + 1e-3, "along {u:.3} m");
                let speed = v.vel[0].hypot(v.vel[1]);
                assert!((SIM_UTURN_MS - 1e-3..=SIM_CRUISE_MS + 1e-3).contains(&speed), "speed {speed}");
                // The heading is the velocity's (forward = (-sin, cos)).
                assert!((-v.rot[2].sin() * speed - v.vel[0]).abs() < 1e-3 && (v.rot[2].cos() * speed - v.vel[1]).abs() < 1e-3);
                if v.steer_i8 == 127 && v.flags & vflag::BRAKE_LIGHTS != 0 && speed < SIM_UTURN_MS + 0.01 {
                    saw_uturn_brake = true;
                }
                if v.steer_i8 == 0 && speed > 11.0 {
                    saw_straight_cruise = true;
                }
            }
            if let Some(prev) = &prev {
                for (a, b) in prev.iter().zip(&vehs) {
                    // Position advances by ~ the mean reported velocity (no teleport) ...
                    let fd = [(b.pos[0] - a.pos[0]) / dt, (b.pos[1] - a.pos[1]) / dt];
                    let mean = [0.5 * (a.vel[0] + b.vel[0]), 0.5 * (a.vel[1] + b.vel[1])];
                    assert!((fd[0] - mean[0]).hypot(fd[1] - mean[1]) < 0.8, "car #{} jumped: fd {fd:?} vs {mean:?}", b.net_id);
                    // ... and the velocity turns / changes smoothly (bounded acceleration).
                    let accel = (b.vel[0] - a.vel[0]).hypot(b.vel[1] - a.vel[1]) / dt;
                    assert!(accel < 18.0, "car #{} velocity jump {accel:.2} m/s^2", b.net_id);
                }
            }
            prev = Some(vehs);
        }
        assert!(saw_uturn_brake, "U-turns brake to 4.5 m/s with full lock");
        assert!(saw_straight_cruise, "straights cruise above 11 m/s with straight wheels");

        // Walking 100 m away latches a new corridor: the old ids are despawned, fresh ones streamed.
        let (old_peds, old_vehs) = sim.all_ids();
        let far = [c.origin[0] + 100.0, c.origin[1] + 10.0, 12.0];
        let (vehs, _, dp, dv) = sim.step(far, 0.5, None, &no_ground, dt, 70_000);
        assert_eq!(dv, old_vehs);
        assert_eq!(dp, old_peds);
        assert!(vehs.iter().all(|v| !old_vehs.contains(&v.net_id) && v.model_hash != 0));
        let c2 = sim.corridor().unwrap();
        assert_eq!(c2.origin, far, "no street car near: seeded from the player");
        assert!((c2.road_heading - 0.5).abs() < 1e-5);
    }

    #[test]
    fn stand_on_boat_deck_selects_priority_vehicle_and_transforms_world_pose_on_turning_boat() {
        let mut vehicles = BTreeMap::new();
        assert_eq!(select_deck_target_vehicle(&vehicles, None, [0.0; 3]), None);
        assert_eq!(NO_DECK_VEHICLE_HINT, "No shared boat/vehicle nearby — board a boat or vehicle first");

        // Vehicle farther than 120 m (non-boat) is ignored.
        vehicles.insert(
            2,
            KnownVehicle {
                owner_id: 1,
                model: DEFAULT_BOT_VEHICLE_MODEL,
                kind: VehicleKind::Ground,
                pos: [0.0, 150.0, 2.0],
                vel: [0.0; 3],
                rot: [0.0; 3],
                flags: vflag::ENGINE_ON,
                steer_i8: 0,
                yaw_rate_mrad: 0,
            },
        );
        let rp_on_foot = PlayerState { player_id: 1, pos: [0.0, 0.0, 2.0], ..Default::default() };
        assert_eq!(select_deck_target_vehicle(&vehicles, Some(&rp_on_foot), [0.0; 3]), None);

        // Priority 3: nearest active shared vehicle within 120 m when no boat exists.
        vehicles.insert(
            3,
            KnownVehicle {
                owner_id: 1,
                model: DEFAULT_BOT_VEHICLE_MODEL,
                kind: VehicleKind::Ground,
                pos: [10.0, 25.0, 2.0],
                vel: [0.0; 3],
                rot: [0.0; 3],
                flags: vflag::ENGINE_ON,
                steer_i8: 0,
                yaw_rate_mrad: 0,
            },
        );
        assert_eq!(select_deck_target_vehicle(&vehicles, Some(&rp_on_foot), [0.0; 3]), Some((3, VehicleKind::Ground)));

        // Priority 2: nearest shared Boat beats closer ground car when human player is on foot.
        vehicles.insert(
            4,
            KnownVehicle {
                owner_id: 1,
                model: DEFAULT_BOT_VEHICLE_MODEL,
                kind: VehicleKind::Boat,
                pos: [40.0, 60.0, 0.5],
                vel: [0.0, 9.0, 0.0],
                rot: [0.0, 0.0, 0.0],
                flags: vflag::ENGINE_ON,
                steer_i8: 0,
                yaw_rate_mrad: 0,
            },
        );
        assert_eq!(select_deck_target_vehicle(&vehicles, Some(&rp_on_foot), [0.0; 3]), Some((4, VehicleKind::Boat)));

        // Priority 1: human player's currently ridden shared vehicle wins directly.
        let rp_in_truck = PlayerState {
            player_id: 1,
            pos: [10.0, 25.0, 2.0],
            flags: pflag::IN_VEHICLE,
            vehicle_net_id: 3,
            ..Default::default()
        };
        assert_eq!(select_deck_target_vehicle(&vehicles, Some(&rp_in_truck), [0.0; 3]), Some((3, VehicleKind::Ground)));

        let rp_in_boat = PlayerState {
            player_id: 1,
            pos: [40.0, 60.0, 0.5],
            flags: pflag::IN_VEHICLE,
            vehicle_net_id: 4,
            ..Default::default()
        };
        assert_eq!(select_deck_target_vehicle(&vehicles, Some(&rp_in_boat), [0.0; 3]), Some((4, VehicleKind::Boat)));

        // Latch onto boat #4 and verify wire PlayerState + world transform on moving & turning boat.
        let mut deck = DeckRideState::new(4, VehicleKind::Boat);
        assert_eq!(deck.deck_offset, [0.0, -2.2, 1.15]);

        // Boat facing North (heading = 0): forward=(0, 1), right=(1, 0) -> aft offset -2.2 sits at Y - 2.2.
        let boat_north = vehicles.get(&4).unwrap().clone();
        let (wp0, wv0, wh0, spd0) = deck.step(&boat_north, 0.0, 0.0, 0.0, 0.033);
        assert!((wp0[0] - 40.0).abs() < 1e-4 && (wp0[1] - 57.8).abs() < 1e-4 && (wp0[2] - 1.65).abs() < 1e-4);
        assert_eq!(wv0, [0.0, 9.0, 0.0]);
        assert!(wh0.abs() < 1e-4 && spd0 == 0.0);

        let mut ps = PlayerState { flags: pflag::IN_VEHICLE | pflag::CROUCH, ..Default::default() };
        deck.apply_to_player_state(&mut ps);
        assert!(ps.has(pflag::ON_DECK) && !ps.has(pflag::IN_VEHICLE) && ps.has(pflag::CROUCH));
        assert_eq!(ps.vehicle_net_id, 4);
        assert_eq!(ps.seat, DECK_SEAT);
        assert_eq!(DECK_SEAT, 15);
        assert_eq!(ps.deck_offset, [0.0, -2.2, 1.15]);

        // Boat advances and turns 90 deg CCW to face West (heading = PI/2 -> forward=(-1, 0), right=(0, 1)).
        // Default offset [0.0, -2.2, 1.15] now places bot 2.2 m East (+X) of boat origin!
        let mut boat_west = boat_north;
        boat_west.pos = [100.0, 200.0, 0.8];
        boat_west.vel = [-11.0, 0.0, 0.0];
        boat_west.rot = [0.02, -0.03, std::f32::consts::FRAC_PI_2];
        let (wp1, wv1, wh1, _) = deck.step(&boat_west, 0.0, 0.0, 0.0, 0.033);
        assert!((wp1[0] - 102.2).abs() < 1e-3 && (wp1[1] - 200.0).abs() < 1e-3 && (wp1[2] - 1.95).abs() < 1e-3);
        assert_eq!(wv1, [-11.0, 0.0, 0.0]);
        assert!((wh1 - std::f32::consts::FRAC_PI_2).abs() < 1e-4);

        // Micro-walking on deck stays clamped within [-1.5..1.5, -4.5..2.5].
        for _ in 0..80 {
            let _ = deck.step(&boat_west, 1.0, 1.0, 0.0, 0.1);
        }
        assert!((deck.deck_offset[0] - DECK_RIGHT_LIMIT_M).abs() < 1e-4);
        assert!((deck.deck_offset[1] - DECK_FWD_MAX_M).abs() < 1e-4);

        // Verify clean exit triggers for all required movement/vehicle commands.
        for exit_act in [
            BotAction::StepOffDeck,
            BotAction::TeleportBeside,
            BotAction::SetFollow(true),
            BotAction::DriveToMe,
            BotAction::RideWithMe,
            BotAction::SpawnVehicle,
            BotAction::ExitVehicle,
            BotAction::DespawnVehicle,
        ] {
            assert!(DeckRideState::should_exit_on_action(&exit_act), "{exit_act:?} must exit deck mode");
        }
        assert!(!DeckRideState::should_exit_on_action(&BotAction::ToggleCrouch));
        assert!(!DeckRideState::should_exit_on_action(&BotAction::TriggerJump));
    }

    #[test]
    fn bot_car_physics_produces_realistic_slip_angle_body_roll_pitch_and_brake_flags() {
        let center = [0.0, 0.0, 1.0];

        // 1. Low-speed Drive Circle (< 7 m/s): tight Ackermann tracking (< 5 deg slip angle).
        let mut low_kin = VehicleKinematics::default();
        let mut angle = 0.0;
        let mut vel = [0.0; 3];
        let mut heading = 0.0;
        for _ in 0..60 {
            let (_, nv, nh, na) = step_circle_drive_dynamic(center, angle, CIRCLE_RADIUS_M, 5.5, &mut low_kin, 0.033);
            vel = nv;
            heading = nh;
            angle = na;
        }
        let low_travel_h = (-vel[0]).atan2(vel[1]).rem_euclid(std::f32::consts::TAU);
        let low_slip_deg = angle_diff(low_travel_h, heading).to_degrees().abs();
        assert!(low_slip_deg < 4.5, "low-speed circle should track Ackermann tightly, got {low_slip_deg:.2} deg");
        assert!(!low_kin.drifting);

        // 2. Fast Drive Circle (> 10 m/s): 10-28 deg powerslide slip angle + outward body roll + handbrake/drift flag.
        let mut fast_kin = VehicleKinematics::default();
        let mut pos = [CIRCLE_RADIUS_M, 0.0, 1.0];
        angle = 0.0;
        for _ in 0..90 {
            let (np, nv, nh, na) = step_circle_drive_dynamic(center, angle, CIRCLE_RADIUS_M, 17.0, &mut fast_kin, 0.033);
            pos = np;
            vel = nv;
            heading = nh;
            angle = na;
        }
        let fast_travel_h = (-vel[0]).atan2(vel[1]).rem_euclid(std::f32::consts::TAU);
        let fast_slip_deg = angle_diff(fast_travel_h, heading).to_degrees();
        assert!(
            (10.0..=28.0).contains(&fast_slip_deg),
            "fast circle should hold 10-28 deg inward slip angle, got {fast_slip_deg:.2} deg"
        );
        assert!(
            fast_kin.roll > 0.05 && fast_kin.roll <= MAX_BODY_ROLL_RAD + 1e-5,
            "CCW circle leans chassis outward (+roll): {:.4} rad",
            fast_kin.roll
        );
        let vs_drift = fast_kin.to_vehicle_state(9, 2, 10, 500, pos, vel, heading);
        assert!(vs_drift.has(vflag::HANDBRAKE), "drifting car sets vflag::HANDBRAKE");
        assert_eq!(vs_drift.rot, [fast_kin.pitch, fast_kin.roll, heading]);
        assert!(vs_drift.yaw_rate_mrad > 700, "yaw_rate_mrad populated: {}", vs_drift.yaw_rate_mrad);
        // Deep powerslide unwinds front wheels into opposite-lock counter-steer (negative steer_i8 on left drift).
        assert!(vs_drift.steer_i8 < 0, "counter-steer during high-slip left drift: steer_i8={}", vs_drift.steer_i8);

        // 3. Longitudinal acceleration squat (+pitch) -> hard braking nose-dive (-pitch & BRAKE_LIGHTS) -> parked HANDBRAKE.
        let mut brk_kin = VehicleKinematics::default();
        let mut p = [0.0; 3];
        let mut h = 0.0;
        let mut v = [0.0; 3];
        for _ in 0..12 {
            let (np, nv, nh, _) = step_vehicle_dynamics(p, h, &mut brk_kin, 1.0, 0.0, 18.0, true, false, 0.033);
            p = np;
            v = nv;
            h = nh;
        }
        assert!(
            brk_kin.pitch > 0.015 && brk_kin.pitch <= MAX_BODY_PITCH_RAD,
            "hard throttle produces rear squat (+pitch): {:.4}",
            brk_kin.pitch
        );
        for _ in 0..35 {
            let (np, nv, nh, _) = step_vehicle_dynamics(p, h, &mut brk_kin, 1.0, 0.0, 16.0, false, false, 0.033);
            p = np;
            v = nv;
            h = nh;
        }
        // Slam the brakes from ~16 m/s.
        for _ in 0..8 {
            let (np, nv, nh, _) = step_vehicle_dynamics(p, h, &mut brk_kin, -1.0, 0.0, 16.0, false, false, 0.033);
            p = np;
            v = nv;
            h = nh;
        }
        assert!(
            brk_kin.pitch < -0.025 && brk_kin.pitch >= -MAX_BODY_PITCH_RAD,
            "hard braking produces nose-dive (-pitch): {:.4}",
            brk_kin.pitch
        );
        let vs_brake = brk_kin.to_vehicle_state(9, 2, 11, 900, p, v, h);
        assert!(vs_brake.has(vflag::BRAKE_LIGHTS), "braking sets vflag::BRAKE_LIGHTS");
        assert_eq!(vflag::unpack_throttle(vs_brake.flags), 0.0, "braking clears throttle bits");

        // Hold handbrake to full stop and verify HANDBRAKE flag + pitch return toward zero.
        for _ in 0..60 {
            let (np, nv, nh, _) = step_vehicle_dynamics(p, h, &mut brk_kin, 0.0, 0.0, 16.0, false, true, 0.033);
            p = np;
            v = nv;
            h = nh;
        }
        let vs_parked = brk_kin.to_vehicle_state(9, 2, 12, 3_000, p, v, h);
        assert!(vs_parked.has(vflag::HANDBRAKE));
        assert_eq!(vflag::unpack_throttle(vs_parked.flags), 0.0, "parked clears throttle bits");
        assert!(brk_kin.pitch.abs() < 0.005, "pitch settles level when parked: {:.4}", brk_kin.pitch);

        // Reverse driving packs negative throttle + vflag::REVERSE.
        for _ in 0..15 {
            let (np, nv, nh, _) = step_vehicle_dynamics(p, h, &mut brk_kin, -0.8, 0.0, 16.0, false, false, 0.033);
            p = np;
            v = nv;
            h = nh;
        }
        let vs_rev = brk_kin.to_vehicle_state(9, 2, 13, 3_500, p, v, h);
        assert!(vflag::unpack_throttle(vs_rev.flags) < -0.5 && vs_rev.has(vflag::REVERSE));
    }

    #[test]
    fn wave_b_bot_climb_smoke_scenario_and_forward_prop_punch_behave_cleanly() {
        // 1. Climb Fence: stationary lead-in right at the fence, then smooth ~1.62 m forward advance, then finishes.
        let mut climb = BotClimbAction::default();
        assert!(!climb.is_active());
        climb.start(1_000);
        assert!(climb.is_active());
        let mut pos = [10.0, 20.0, 1.5];
        let heading = 0.0; // north (+Y)
        let (p0, v0, s0) = climb.step(1_050, pos, heading, 0.033).expect("lead-in active");
        assert_eq!(p0, pos);
        assert_eq!(v0, [0.0; 3]);
        assert_eq!(s0, 0.0);

        for t in (1_000 + CLIMB_LEAD_IN_MS..1_000 + CLIMB_TOTAL_MS).step_by(30) {
            let (np, nv, spd) = climb.step(t, pos, heading, 0.03).expect("advancing across obstacle");
            pos = np;
            assert!((nv[1] - CLIMB_ADVANCE_SPEED_MS).abs() < 1e-4);
            assert!((spd - CLIMB_ADVANCE_SPEED_MS).abs() < 1e-4);
        }
        let expected_advance = CLIMB_ADVANCE_SPEED_MS * ((CLIMB_TOTAL_MS - CLIMB_LEAD_IN_MS) as f32 / 1000.0);
        assert!(
            (pos[1] - 20.0 - expected_advance).abs() < 0.15,
            "advanced ~{expected_advance:.2} m north past the fence: {:?}",
            pos
        );
        assert!(climb.step(1_000 + CLIMB_TOTAL_MS, pos, heading, 0.033).is_none());
        assert!(!climb.is_active());
        assert_eq!(side_by_side_point([10.0, 20.0, 1.5], 0.0, 1.5), [11.5, 20.0, 1.5]);

        // 2. Smoke (Scenario): verified Joaat hash + stays active while standing idle, cancels on walk/action.
        assert_eq!(SCENARIO_SMOKING_HASH, 0xe6b7_7638);
        assert!(!scenario_should_cancel(false, true, false, false, false, false, false));
        assert!(scenario_should_cancel(true, true, false, false, false, false, false));
        assert!(scenario_should_cancel(false, false, false, false, false, false, false));
        assert!(scenario_should_cancel(false, true, true, false, false, false, false));
        assert!(scenario_should_cancel(false, true, false, true, false, false, false));
        assert!(scenario_should_cancel(false, true, false, false, true, false, false));
        assert!(scenario_should_cancel(false, true, false, false, false, true, false));
        assert!(scenario_should_cancel(false, true, false, false, false, false, true));

        // 3. Punch Prop / Air: holds pflag::MELEE along Bot's own facing without turning toward or damaging nearby player.
        let nearby_player = [1.0, 0.0, 0.0]; // 1.0 m to the right of the Bot while Bot faces north at a punching bag
        let mut pf = BotCombatAction::punch_forward(5_000);
        let o0 = pf.step(5_000, [0.0, 0.0, 0.0], 0.0, Some(nearby_player));
        assert!(o0.flags & pflag::MELEE != 0);
        assert!(o0.hold_still);
        assert_eq!(o0.face, None, "PunchForward must never spin the Bot away from the punching bag toward the player");
        assert!(o0.impact.is_none());
        let o_mid = pf.step(5_000 + PUNCH_IMPACT_DELAY_MS + 10, [0.0, 0.0, 0.0], 0.0, Some(nearby_player));
        assert!(o_mid.flags & pflag::MELEE != 0);
        assert!(o_mid.impact.is_none(), "PunchForward must never deal melee damage to the human player");
        assert_eq!(o_mid.face, None);
        let o_end = pf.step(5_000 + PUNCH_MELEE_HOLD_MS, [0.0, 0.0, 0.0], 0.0, Some(nearby_player));
        assert!(o_end.flags & pflag::MELEE == 0 && pf.is_idle());
    }

    #[test]
    fn replay_vehicle_reuses_same_model_and_cleans_up_without_stacking() {
        let mut vehicles = BTreeMap::new();
        let biplane = 0xa445_99a2_25b9_44eeu64;
        let car = 0x3d45_e1e6_9ec0_9232u64;
        let bot_id = 2u8;

        // First replay with no prior vehicle -> SpawnNew.
        assert_eq!(plan_replay_vehicle(0, biplane, VehicleKind::Air, bot_id, &vehicles, None), ReplayVehiclePlan::SpawnNew);
        assert_eq!(replay_vehicle_to_despawn(0, bot_id, &vehicles, None), None);

        vehicles.insert(
            5,
            KnownVehicle {
                owner_id: bot_id,
                model: biplane,
                kind: VehicleKind::Air,
                pos: [0.0; 3],
                vel: [0.0; 3],
                rot: [0.0; 3],
                flags: 0,
                steer_i8: 0,
                yaw_rate_mrad: 0,
            },
        );

        // Looping replay with the same biplane model reuses vehicle #5 instead of stacking duplicates.
        assert_eq!(plan_replay_vehicle(5, biplane, VehicleKind::Air, bot_id, &vehicles, None), ReplayVehiclePlan::Reuse(5));
        assert_eq!(replay_vehicle_to_despawn(5, bot_id, &vehicles, None), Some(5));

        // Switching to a different vehicle model despawns #5 first, then spawns fresh.
        assert_eq!(
            plan_replay_vehicle(5, car, VehicleKind::Ground, bot_id, &vehicles, None),
            ReplayVehiclePlan::DespawnAndSpawn(5)
        );

        // Never despawn while the real player is riding inside the replay vehicle.
        let real_inside = PlayerState { flags: pflag::IN_VEHICLE, vehicle_net_id: 5, ..PlayerState::default() };
        assert_eq!(replay_vehicle_to_despawn(5, bot_id, &vehicles, Some(&real_inside)), None);
        assert_eq!(
            plan_replay_vehicle(5, car, VehicleKind::Ground, bot_id, &vehicles, Some(&real_inside)),
            ReplayVehiclePlan::SpawnNew
        );

        // Never despawn if ownership already transferred to the real player.
        vehicles.get_mut(&5).unwrap().owner_id = 1;
        assert_eq!(replay_vehicle_to_despawn(5, bot_id, &vehicles, None), None);
        assert_eq!(plan_replay_vehicle(5, biplane, VehicleKind::Air, bot_id, &vehicles, None), ReplayVehiclePlan::SpawnNew);

        // Motorbikes are never valid walkable deck targets even when the human player rides one.
        let mut bike_only = BTreeMap::new();
        bike_only.insert(
            4,
            KnownVehicle {
                owner_id: 1,
                model: 0x5021_84dc_cead_ec47,
                kind: VehicleKind::Bike,
                pos: [0.0; 3],
                vel: [0.0; 3],
                rot: [0.0; 3],
                flags: 0,
                steer_i8: 0,
                yaw_rate_mrad: 0,
            },
        );
        let riding_bike = PlayerState { flags: pflag::IN_VEHICLE, vehicle_net_id: 4, ..PlayerState::default() };
        assert_eq!(select_deck_target_vehicle(&bike_only, Some(&riding_bike), [0.0; 3]), None);
    }

    #[test]
    fn clean_replay_frames_strips_frozen_moving_vehicle_duplicates_preserving_duration() {
        let mk = |dt_ms: u32, x: f32, vx: f32, shots: u8| RecordedFrame {
            dt_ms,
            pos: [x, 0.0, 0.0],
            vel: [vx, 0.0, 0.0],
            in_vehicle: true,
            vehicle_model: 0x1234,
            vehicle_pos: [x, 0.0, 0.0],
            vehicle_vel: [vx, 0.0, 0.0],
            shots_delta: shots,
            ..RecordedFrame::default()
        };
        let raw = vec![
            mk(28, 0.0, 10.0, 0),
            mk(28, 0.28, 10.0, 1),
            mk(24, 0.28, 10.0, 2), // frozen duplicate while moving at 10 m/s
            mk(24, 0.76, 10.0, 0),
        ];
        let cleaned = clean_replay_frames(&raw);
        assert_eq!(cleaned.len(), 3);
        assert_eq!(cleaned[2].dt_ms, 48, "merged dt preserves exact elapsed duration");
        assert_eq!(cleaned[2].shots_delta, 2, "shots from skipped duplicate are preserved");
        assert!((cleaned[2].vehicle_pos[0] - 0.76).abs() < 1e-4);
    }

    #[test]
    fn replay_timeline_plays_28ms_recording_at_exact_realtime_on_33ms_ticks() {
        // 100 frames recorded every 28 ms at 10.0 m/s (total 2.8 s, 28.0 m).
        let frames: Vec<RecordedFrame> = (0..100)
            .map(|i| {
                let x = i as f32 * 0.28;
                RecordedFrame {
                    dt_ms: 28,
                    pos: [x, 0.0, 0.0],
                    vel: [10.0, 0.0, 0.0],
                    in_vehicle: true,
                    vehicle_model: 0xabcd,
                    vehicle_pos: [x, 0.0, 0.0],
                    vehicle_vel: [10.0, 0.0, 0.0],
                    ..RecordedFrame::default()
                }
            })
            .collect();
        let mut tl = ReplayTimeline::default();
        let (f0, _, _) = tl.step(&frames, 33.0).unwrap();
        assert!((f0.vehicle_pos[0] - 0.0).abs() < 1e-4);
        // After 50 ticks of 33 ms (= 1.650 s), exact position must be 16.50 m (1.00x, never 0.85x).
        let mut last = f0;
        for _ in 0..50 {
            let (f, _, wrapped) = tl.step(&frames, 33.0).unwrap();
            assert!(!wrapped);
            assert!(f.vehicle_pos[0] > last.vehicle_pos[0], "monotonic motion, never frozen");
            last = f;
        }
        assert!(
            (last.vehicle_pos[0] - 16.50).abs() < 0.02,
            "expected 16.50 m at 1.65 s real time, got {:.3} m",
            last.vehicle_pos[0]
        );
    }

    #[test]
    fn exit_door_offset_uses_left_door_for_driver_and_right_door_for_front_passenger() {
        // Facing North (heading = 0): right is +X, left is -X.
        let (dx_drv, dy_drv) = exit_door_offset(DRIVER_SEAT, 0.0);
        assert!(dx_drv < -1.0 && dy_drv.abs() < 1e-4, "driver exits left door: ({dx_drv}, {dy_drv})");
        let (dx_pass, dy_pass) = exit_door_offset(0, 0.0);
        assert!(dx_pass > 1.0 && dy_pass.abs() < 1e-4, "front passenger exits right door: ({dx_pass}, {dy_pass})");
    }

    fn sample_option_b_snapshot(epoch: u32, clipset: u32, melee_hash: u32, melee_id: u16, elapsed_ms: u16) -> AnimWireSnapshot {
        let mut active = [ActionRecord::default(); LAYER_COUNT];
        active[0] = ActionRecord {
            layer: AnimLayer::BaseLocomotion,
            kind: ActionKind::Move,
            instance_id: 1,
            phase: ActionPhase::Active,
            elapsed_ms,
            param_hash: 0,
            flags: 0,
        };
        active[1] = ActionRecord {
            layer: AnimLayer::StanceModifier,
            kind: ActionKind::Clipset,
            instance_id: 2,
            phase: ActionPhase::Active,
            elapsed_ms,
            param_hash: clipset,
            flags: anim_flag::HAS_PARAM,
        };
        active[2] = ActionRecord {
            layer: AnimLayer::FullBodyAction,
            kind: ActionKind::MeleeSwing,
            instance_id: melee_id,
            phase: ActionPhase::Active,
            elapsed_ms,
            param_hash: melee_hash,
            flags: anim_flag::HAS_PARAM,
        };
        let mut edges = [ActionRecord::default(); MAX_RECENT_EDGES];
        edges[0] = active[2];
        let snap = AnimWireSnapshot {
            epoch,
            flags: 0,
            active_len: 3,
            edge_len: 1,
            active,
            edges,
        };
        assert!(snap.is_well_formed());
        snap
    }

    #[test]
    fn lcrbot06_roundtrip_and_legacy_v1_to_v5_import_without_inventing_anim() {
        let dir = std::env::temp_dir().join(format!("larp-coop-v6-rt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let clip = 0xCAFE_1122;
        let melee = 0xBEEF_3344;
        let snap1 = sample_option_b_snapshot(42, clip, melee, 3, 25);
        let mut snap2 = sample_option_b_snapshot(42, clip, melee, 4, 80);
        snap2.edges[1] = ActionRecord {
            layer: AnimLayer::StanceModifier,
            kind: ActionKind::Clipset,
            instance_id: 2,
            phase: ActionPhase::Cancelled,
            elapsed_ms: 80,
            param_hash: clip,
            flags: anim_flag::HAS_PARAM,
        };
        snap2.edge_len = 2;
        assert!(snap2.is_well_formed());

        let frames = vec![
            RecordedFrame {
                dt_ms: 33,
                pos: [10.0, 20.0, 2.0],
                vel: [2.0, 0.0, 0.0],
                flags: pflag::MELEE,
                scenario_hash: melee,
                tasks: coop_proto::TaskSig::from_ids([0x010, 0x035]),
                anim: snap1,
                ..RecordedFrame::default()
            },
            // Mixed empty-anim frame inside LCRBOT06 must stay strictly empty (0 extra bytes).
            RecordedFrame {
                dt_ms: 33,
                pos: [11.0, 20.0, 2.0],
                anim: AnimWireSnapshot::default(),
                ..RecordedFrame::default()
            },
            RecordedFrame {
                dt_ms: 33,
                pos: [12.0, 20.0, 2.0],
                flags: pflag::MELEE,
                scenario_hash: melee,
                anim: snap2,
                ..RecordedFrame::default()
            },
        ];

        let p6 = dir.join("rec-v6.bin");
        save_recording(&p6, &frames).unwrap();
        let raw = fs::read(&p6).unwrap();
        assert_eq!(&raw[0..8], b"LCRBOT06");
        let loaded = load_recording(&p6).unwrap();
        assert_eq!(loaded, frames);
        assert!(loaded[1].anim.is_empty(), "empty frame in LCRBOT06 must remain empty");
        assert_eq!(loaded[0].anim.active_slice()[1].param_hash, clip);
        assert_eq!(loaded[0].anim.active_slice()[2].param_hash, melee);

        // Legacy LCRBOT05 without anim stays LCRBOT05 and never invents Option B data on load or save.
        let legacy_frames = vec![RecordedFrame {
            dt_ms: 33,
            pos: [1.0, 2.0, 3.0],
            flags: pflag::MELEE | pflag::CROUCH,
            scenario_hash: melee,
            tasks: coop_proto::TaskSig::from_ids([0x010, 0x035]),
            anim: AnimWireSnapshot::default(),
            ..RecordedFrame::default()
        }];
        let p5 = dir.join("rec-v5.bin");
        save_recording(&p5, &legacy_frames).unwrap();
        let raw5 = fs::read(&p5).unwrap();
        assert_eq!(&raw5[0..8], b"LCRBOT05", "legacy recording without Option B data must remain LCRBOT05");
        let loaded5 = load_recording(&p5).unwrap();
        assert!(loaded5.iter().all(|f| f.anim.is_empty()), "LCRBOT05 import must never invent Option B anim");

        // clean_replay_frames must never coalesce moving-vehicle frames that carry Option B edges or active changes.
        let veh_base = RecordedFrame {
            dt_ms: 28,
            pos: [0.0, 0.0, 0.0],
            vel: [10.0, 0.0, 0.0],
            in_vehicle: true,
            vehicle_model: 0x1234,
            vehicle_pos: [0.0, 0.0, 0.0],
            vehicle_vel: [10.0, 0.0, 0.0],
            anim: AnimWireSnapshot::default(),
            ..RecordedFrame::default()
        };
        let veh_with_edge = RecordedFrame { anim: snap1, ..veh_base };
        assert!(!is_frozen_vehicle_duplicate(&veh_base, &veh_with_edge));
        assert_eq!(clean_replay_frames(&[veh_base, veh_with_edge]).len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lcrbot06_rejects_malformed_truncated_oversized_and_arbitrary_actions() {
        let dir = std::env::temp_dir().join(format!("larp-coop-v6-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let valid_frame = RecordedFrame {
            dt_ms: 33,
            pos: [5.0, 6.0, 1.0],
            anim: sample_option_b_snapshot(9, 0x1234_5678, 0x8765_4321, 1, 10),
            ..RecordedFrame::default()
        };
        let p = dir.join("good.bin");
        save_recording(&p, &[valid_frame]).unwrap();
        let good = fs::read(&p).unwrap();

        let check_err = |name: &str, data: &[u8]| {
            let path = dir.join(name);
            fs::write(&path, data).unwrap();
            assert!(load_recording(&path).is_err(), "expected Err for malformed case '{name}'");
        };

        // 1. Zero frame count & oversized frame count (> MAX_RECORDING_FRAMES).
        let mut zero_cnt = good.clone();
        zero_cnt[8..12].copy_from_slice(&0u32.to_le_bytes());
        check_err("zero-count.bin", &zero_cnt);

        let mut huge_cnt = good.clone();
        huge_cnt[8..12].copy_from_slice(&((MAX_RECORDING_FRAMES as u32) + 1).to_le_bytes());
        check_err("huge-count.bin", &huge_cnt);

        // 2. Truncated mid-anim payload.
        check_err("truncated.bin", &good[..good.len() - 3]);

        // 3. Trailing unconsumed garbage bytes.
        let mut trailing = good.clone();
        trailing.push(0xAA);
        check_err("trailing.bin", &trailing);

        // 4. Oversized anim_len (> MAX_ANIM_WIRE_BYTES = 94).
        let mut huge_anim = Vec::new();
        huge_anim.extend_from_slice(RECORDING_MAGIC_V6);
        huge_anim.extend_from_slice(&1u32.to_le_bytes());
        valid_frame.encode_v5(&mut huge_anim);
        huge_anim.push((MAX_ANIM_WIRE_BYTES as u8) + 1);
        huge_anim.extend_from_slice(&[0u8; MAX_ANIM_WIRE_BYTES + 1]);
        check_err("oversized-anim.bin", &huge_anim);

        // 5. Arbitrary / unknown ActionKind inside encoded Option B payload.
        let anim_len_off = 12 + RecordedFrame::WIRE_BYTES_V5;
        let anim_off = anim_len_off + 1;
        let mut bad_kind = good.clone();
        // Anim wire header: [epoch:4][flags:1][counts:1] -> first ActionRecord starts at +6: [layer_phase:1][kind:1]
        bad_kind[anim_off + 7] = 0xFF;
        check_err("arbitrary-kind.bin", &bad_kind);

        // 6. Zero epoch inside Option B payload.
        let mut bad_epoch = good.clone();
        bad_epoch[anim_off..anim_off + 4].copy_from_slice(&0u32.to_le_bytes());
        check_err("zero-epoch.bin", &bad_epoch);

        // 7. Non-finite float inside LCRBOT06 frame (NaN pos.x at offset 16).
        let mut nan_pos = good.clone();
        nan_pos[16..20].copy_from_slice(&f32::NAN.to_le_bytes());
        check_err("nan-pos.bin", &nan_pos);

        // 8. Oversized save_recording frame count rejected.
        let mut bogus_slot = coop_ipc::LocalAnimSlot {
            valid: 1,
            epoch: 5,
            active_len: 1,
            ..Default::default()
        };
        bogus_slot.active[0] = coop_ipc::AnimActionSlot {
            layer: AnimLayer::FullBodyAction as u8,
            kind: 250, // unknown arbitrary action kind
            phase: ActionPhase::Active as u8,
            flags: 0,
            instance_id: 1,
            elapsed_ms: 0,
            param_hash: 0,
        };
        assert!(local_ipc_slot_to_wire(&bogus_slot).is_none(), "IPC converter must reject arbitrary ActionKind");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_anim_enforces_ipc_identity_freshness_pause_and_rejects_malformed_slots() {
        let clip = 0x55AA_1122;
        let mut valid_ipc = coop_ipc::LocalAnimSlot {
            valid: 1,
            snap_flags: 0,
            active_len: 1,
            edge_len: 0,
            epoch: 12,
            time_ms: 5_000,
            seq: 7,
            active: [coop_ipc::AnimActionSlot::default(); coop_ipc::MAX_ANIM_LAYERS],
            edges: [coop_ipc::AnimActionSlot::default(); coop_ipc::MAX_ANIM_EDGES],
            _reserved: [0; 16],
        };
        valid_ipc.active[0] = coop_ipc::AnimActionSlot {
            layer: AnimLayer::StanceModifier as u8,
            kind: ActionKind::Clipset as u8,
            phase: ActionPhase::Active as u8,
            flags: anim_flag::HAS_PARAM,
            instance_id: 4,
            elapsed_ms: 150,
            param_hash: clip,
        };

        let ps_p1 = PlayerState { player_id: 1, time_ms: 5_200, ..PlayerState::default() };

        // 1. Matching local_player_id + connected + fresh (200 ms skew <= 2000 ms) -> captured cleanly.
        let ok = resolve_recorded_anim(&ps_p1, 1, true, Some(&valid_ipc));
        assert!(!ok.is_empty() && ok.is_well_formed());
        assert_eq!(ok.active_slice()[0].param_hash, clip);

        // 2. Identity mismatch (recording player #2 while local IPC belongs to player #1) -> NEVER mixes!
        let ps_p2 = PlayerState { player_id: 2, time_ms: 5_200, ..PlayerState::default() };
        assert!(resolve_recorded_anim(&ps_p2, 1, true, Some(&valid_ipc)).is_empty());

        // 3. Disconnected IPC -> rejected.
        assert!(resolve_recorded_anim(&ps_p1, 1, false, Some(&valid_ipc)).is_empty());

        // 4. Stale unpaused IPC slot (> 2_000 ms skew) -> rejected.
        let ps_stale = PlayerState { player_id: 1, time_ms: 8_500, ..PlayerState::default() };
        assert!(resolve_recorded_anim(&ps_stale, 1, true, Some(&valid_ipc)).is_empty());

        // 5. Paused PlayerState sanitizes via freeze_for_pause (keeps sustained Clipset, drops finite Melee, clears edges).
        let mut ps_paused = PlayerState {
            player_id: 1,
            time_ms: 5_200,
            flags: pflag::PAUSED,
            anim: sample_option_b_snapshot(12, clip, 0xABCD, 9, 40),
            ..PlayerState::default()
        };
        let frozen = resolve_recorded_anim(&ps_paused, 1, true, Some(&valid_ipc));
        assert!(frozen.is_paused());
        assert_eq!(frozen.edge_len, 0, "paused snapshot must drop edges");
        assert!(
            frozen.active_slice().iter().all(|r| r.kind.policy().sustained && r.flags & anim_flag::PAUSED_FROZEN != 0),
            "paused snapshot must keep only PAUSED_FROZEN sustained layers"
        );

        // 6. Malformed wire anim falls back safely (never leaks malformed record).
        ps_paused.flags = 0;
        ps_paused.anim.epoch = 0;
        let recovered = resolve_recorded_anim(&ps_paused, 1, true, Some(&valid_ipc));
        assert_eq!(recovered.epoch, 12, "malformed ps.anim falls back safely to valid matching IPC slot");
    }

    #[test]
    fn replay_anim_projector_coherence_across_loop_clock_pause_cancel_downed_and_legacy() {
        let clip = 0xCAFE_1122;
        let melee = 0xBEEF_3344;
        let snap_f0 = sample_option_b_snapshot(77, clip, melee, 1, 0);
        let mut snap_f1 = sample_option_b_snapshot(77, clip, melee, 1, 20);
        snap_f1.edges[0] = ActionRecord {
            layer: AnimLayer::FullBodyAction,
            kind: ActionKind::Jump,
            instance_id: 2,
            phase: ActionPhase::Active,
            elapsed_ms: 0,
            param_hash: 0,
            flags: 0,
        };
        snap_f1.edge_len = 1;
        let mut snap_f2 = sample_option_b_snapshot(77, clip, melee, 1, 40);
        snap_f2.edge_len = 0;

        // 1. ReplayTimeline preserves skipped intermediate edges (60 Hz frames stepped at 33 ms)
        //    and never flips anim prematurely to next frame at t >= 0.5.
        let frames = vec![
            RecordedFrame { dt_ms: 16, pos: [0.0, 0.0, 0.0], anim: snap_f0, ..RecordedFrame::default() },
            RecordedFrame { dt_ms: 16, pos: [0.2, 0.0, 0.0], anim: snap_f1, ..RecordedFrame::default() },
            RecordedFrame { dt_ms: 16, pos: [0.4, 0.0, 0.0], anim: snap_f2, ..RecordedFrame::default() },
        ];
        let mut tl = ReplayTimeline::default();
        let (r0, _, w0) = tl.step(&frames, 33.0).unwrap();
        assert!(!w0 && r0.anim == snap_f0);
        // Advance 33 ms: crosses f1 (16 ms) + f2 (16 ms) in one 30 Hz tick while preserving f1's Jump edge!
        let (r1, _, w1) = tl.step(&frames, 33.0).unwrap();
        assert!(!w1 && tl.idx == 2);
        assert!(
            r1.anim.edge_slice().iter().any(|e| e.kind == ActionKind::Jump && e.instance_id == 2),
            "skipped intermediate frame Jump edge must survive 60->30 Hz resampling"
        );

        // 2. ReplayAnimProjector: epoch coherence, monotonic clock, pause freeze, loop wrap + ReceiverAnimReconciler, cancel tail.
        let mut proj = ReplayAnimProjector::new(seed_bot_anim_epoch(0x1234_5678));
        let mut rec = coop_proto::anim::ReceiverAnimReconciler::new();
        proj.start_replay();
        let ep1 = proj.epoch();

        // Loop #1 frame 0 at offset 0 ms -> then offset 25 ms (monotonic elapsed_ms).
        let p0 = proj.project_replay(&frames[0], 0, 0.0, false, pflag::MELEE, false, false, false);
        assert_eq!(p0.epoch, ep1);
        assert_eq!(rec.ingest(Some(1), 1_000, 15, &p0.to_snapshot()), coop_proto::anim::IngestOutcome::Accepted);
        let d0 = rec.step(1_000);
        assert!(matches!(d0.full, coop_proto::anim::LayerCommand::Start(r) if r.kind == ActionKind::MeleeSwing && r.instance_id == 1));

        let p0_held = proj.project_replay(&frames[0], 0, 25.0, false, pflag::MELEE, false, false, false);
        assert_eq!(p0_held.epoch, ep1);
        assert_eq!(p0_held.active_slice()[0].elapsed_ms, 25);

        // Pause freezes elapsed_ms, sets PAUSED + PAUSED_FROZEN, strips non-sustained MeleeSwing and edges!
        let paused1 = proj.project_replay(&frames[0], 0, 25.0, false, pflag::PAUSED, false, true, false);
        let paused2 = proj.project_replay(&frames[0], 0, 99.0, false, pflag::PAUSED, false, true, false);
        assert_eq!(paused1, paused2, "elapsed_ms and flags must stay strictly frozen while paused");
        assert!(paused1.is_paused() && paused1.edge_len == 0);
        assert!(paused1.active_slice().iter().all(|r| r.kind.policy().sustained));

        // Resume on the SAME frame suppresses pre-pause edges; advancing to next frame delivers fresh edges.
        let resumed_same = proj.project_replay(&frames[0], 0, 25.0, false, pflag::MELEE, false, false, false);
        assert!(!resumed_same.is_paused() && resumed_same.edge_len == 0, "pre-pause edges on same frame must not re-fire");
        let resumed_next = proj.project_replay(&frames[1], 1, 0.0, false, pflag::MELEE, false, false, false);
        assert!(resumed_next.edge_slice().iter().any(|e| e.kind == ActionKind::Jump));

        // Loop wrap bumps epoch -> ReceiverAnimReconciler sees EpochReset, cancels Loop #1's active
        // MeleeSwing on step 1, and immediately starts Loop #2's fresh instance_id == 1 on the zero-dt micro-step!
        let loop2 = proj.project_replay(&frames[0], 0, 0.0, true, pflag::MELEE, false, false, false);
        assert_ne!(loop2.epoch, ep1, "loop wrap must bump replay epoch");
        assert_eq!(rec.ingest(Some(2), 2_000, 15, &loop2.to_snapshot()), coop_proto::anim::IngestOutcome::EpochReset);
        let d_loop1_cancel = rec.step(2_000);
        assert!(matches!(d_loop1_cancel.full, coop_proto::anim::LayerCommand::Cancel(_)));
        let d_loop2 = rec.step(2_000);
        assert!(
            matches!(d_loop2.full, coop_proto::anim::LayerCommand::Start(r) if r.kind == ActionKind::MeleeSwing && r.instance_id == 1),
            "Loop #2 must re-trigger fresh instance_id == 1 cleanly after epoch bump"
        );

        // StopReplay emits explicit ActionPhase::Cancelled tail for STOP_REPLAY_CANCEL_TICKS, then stops.
        proj.stop_replay();
        let mut cancel_ticks = 0u8;
        while let Some(c) = proj.step_stop_tail() {
            assert_eq!(c.epoch, loop2.epoch);
            assert_eq!(c.active_len, 0);
            assert!(c.edge_len > 0 && c.edge_slice().iter().all(|e| e.phase == ActionPhase::Cancelled));
            cancel_ticks += 1;
        }
        assert_eq!(cancel_ticks, STOP_REPLAY_CANCEL_TICKS);

        // Downed returns empty; legacy LCRBOT01..05 empty frame returns strictly empty (zero invented data).
        proj.start_replay();
        assert!(proj.project_replay(&frames[0], 0, 0.0, false, pflag::DEAD, false, false, true).is_empty());
        let legacy_frame = RecordedFrame { flags: pflag::MELEE | pflag::CROUCH, anim: AnimWireSnapshot::default(), ..RecordedFrame::default() };
        assert!(
            proj.project_replay(&legacy_frame, 0, 0.0, false, pflag::MELEE | pflag::CROUCH, false, false, false).is_empty(),
            "legacy recording must stay strictly Fallback A (empty anim)"
        );
    }

    #[test]
    fn e2e_real_server_and_client_record_replay_lcrbot06_and_legacy_fallback() {
        use std::process::{Child, Command, Stdio};

        let exe = std::env::current_exe().unwrap();
        let bin_dir = exe.parent().and_then(|p| p.parent()).unwrap();
        let ext = if cfg!(windows) { ".exe" } else { "" };
        let srv_bin = bin_dir.join(format!("coop-server{ext}"));
        let cli_bin = bin_dir.join(format!("coop-client{ext}"));
        if !srv_bin.is_file() || !cli_bin.is_file() {
            if std::env::var_os("COOP_REQUIRE_REAL_E2E").is_some() {
                panic!(
                    "COOP_REQUIRE_REAL_E2E=1 set but binaries missing at {} / {} (run `cargo build --locked --offline -p coop-server -p coop-client`)",
                    srv_bin.display(),
                    cli_bin.display()
                );
            }
            return;
        }

        struct ChildGuard(Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let dir = std::env::temp_dir().join(format!("larp-coop-bot-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ipc_path = dir.join("player1.ipc");

        // Reserve an ephemeral UDP port on loopback.
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let addr = format!("127.0.0.1:{port}");
        let secret = "e2e-lcrbot06-secret";

        // 1. Spawn REAL coop-server & REAL coop-client (Primary #1 mapped to player1.ipc).
        let _srv = ChildGuard(
            Command::new(&srv_bin)
                .args(["--bind", &addr, "--secret", secret, "--duration", "25"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn coop-server"),
        );
        thread::sleep(Duration::from_millis(200));

        let _cli = ChildGuard(
            Command::new(&cli_bin)
                .args([
                    "--server",
                    &addr,
                    "--secret",
                    secret,
                    "--name",
                    "RealHost",
                    "--role",
                    "primary",
                    "--ipc",
                    &ipc_path.to_string_lossy(),
                    "--duration",
                    "25",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn coop-client"),
        );

        // Wait for real coop-client to open IPC v26 and connect to real coop-server.
        let mut p1_ipc: Option<Ipc> = None;
        for _ in 0..80 {
            if let Ok(ipc) = Ipc::open_existing(&ipc_path) {
                let h = ipc.header();
                if h.server_connected && h.local_player_id == 1 {
                    p1_ipc = Some(ipc);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        let p1_ipc = p1_ipc.expect("real coop-client connected to real coop-server on IPC v28");
        assert_eq!(p1_ipc.header().magic, *b"LARPC28\0");
        assert_eq!(p1_ipc.header().version, 28);
        assert_eq!(p1_ipc.header().struct_size, 309_952);

        // Helper simulating larp_coop.dll writing LocalSnapshot + Option B LocalAnimSlot to player1.ipc.
        let clip_hash = 0xCAFE_1122u32;
        let melee_hash = 0xBEEF_3344u32;
        let publish_local = |tick: u32, x: f32, melee_id: u16| {
            let t_ms = 1_000 + tick * 33;
            let snap = coop_ipc::LocalSnapshot {
                valid: 1,
                role: Protagonist::Primary as u8,
                engine_ok: 1,
                time_ms: t_ms,
                flags: pflag::MELEE,
                health: 200,
                max_health: 200,
                move_speed: 2.5,
                pos: [x, 12.0, 2.0],
                vel: [2.5, 0.0, 0.0],
                heading: 0.2,
                scenario_hash: melee_hash,
                model_key: PRIMARY_MODEL_KEY,
                ..coop_ipc::LocalSnapshot::default()
            };
            let mut anim = coop_ipc::LocalAnimSlot {
                valid: 1,
                snap_flags: 0,
                active_len: 3,
                edge_len: 1,
                epoch: 88,
                time_ms: t_ms,
                seq: tick + 1,
                active: [coop_ipc::AnimActionSlot::default(); coop_ipc::MAX_ANIM_LAYERS],
                edges: [coop_ipc::AnimActionSlot::default(); coop_ipc::MAX_ANIM_EDGES],
                _reserved: [0; 16],
            };
            anim.active[0] = coop_ipc::AnimActionSlot {
                layer: AnimLayer::BaseLocomotion as u8,
                kind: ActionKind::Move as u8,
                phase: ActionPhase::Active as u8,
                flags: 0,
                instance_id: 1,
                elapsed_ms: (tick * 33) as u16,
                param_hash: 0,
            };
            anim.active[1] = coop_ipc::AnimActionSlot {
                layer: AnimLayer::StanceModifier as u8,
                kind: ActionKind::Clipset as u8,
                phase: ActionPhase::Active as u8,
                flags: anim_flag::HAS_PARAM,
                instance_id: 2,
                elapsed_ms: (tick * 33) as u16,
                param_hash: clip_hash,
            };
            anim.active[2] = coop_ipc::AnimActionSlot {
                layer: AnimLayer::FullBodyAction as u8,
                kind: ActionKind::MeleeSwing as u8,
                phase: ActionPhase::Active as u8,
                flags: anim_flag::HAS_PARAM,
                instance_id: melee_id,
                elapsed_ms: 0,
                param_hash: melee_hash,
            };
            anim.edges[0] = anim.active[2];
            p1_ipc.write_local(&snap);
            p1_ipc.write_local_anim(&anim);
            p1_ipc.header_raw().game_heartbeat.fetch_add(1, Ordering::Release);
            p1_ipc.header_raw().attach_state.store(coop_ipc::AttachState::Attached as u8, Ordering::Release);
        };

        // 2. Connect REAL BotController (TestBot #2) and record Player #1's Option B IPC frames!
        let bot_dir = dir.join("bot-v6");
        fs::create_dir_all(&bot_dir).unwrap();
        let mut bot = BotController::new(&bot_dir);
        bot.start(addr.clone(), secret.into(), "TestBot".into(), ipc_path.clone()).unwrap();

        let mut bot_ready = false;
        for tick in 0..80u32 {
            publish_local(tick, 10.0 + tick as f32 * 0.08, 1);
            let st = bot.status();
            if st.connected && st.real_player_seen {
                bot_ready = true;
                break;
            }
            thread::sleep(Duration::from_millis(33));
        }
        assert!(bot_ready, "TestBot failed to connect and observe RealHost");

        bot.send_action(BotAction::StartRecording);
        for tick in 80..95u32 {
            publish_local(tick, 10.0 + tick as f32 * 0.08, if tick < 88 { 1 } else { 2 });
            thread::sleep(Duration::from_millis(33));
        }
        bot.send_action(BotAction::StopRecording);

        // Wait for LCRBOT06 file to be written.
        let rec_file = bot_dir.join("bot-recording.bin");
        let mut saved_ok = false;
        for _ in 0..50 {
            if rec_file.is_file() && !bot.status().recording && bot.status().recorded_anim_frames > 0 {
                saved_ok = true;
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        assert!(saved_ok, "expected LCRBOT06 recording with Option B frames (status={:?})", bot.status());
        let raw_rec = fs::read(&rec_file).unwrap();
        assert_eq!(&raw_rec[0..8], b"LCRBOT06", "new Option B recording must use LCRBOT06 header");
        let loaded = load_recording(&rec_file).unwrap();
        assert!(
            loaded.iter().any(|f| {
                f.anim.active_slice().iter().any(|r| r.kind == ActionKind::Clipset && r.param_hash == clip_hash)
                    && f.anim.active_slice().iter().any(|r| r.kind == ActionKind::MeleeSwing && r.param_hash == melee_hash)
            }),
            "saved LCRBOT06 must preserve concurrent Clipset + MeleeSwing Option B layers from IPC"
        );

        // 3. Replay LCRBOT06 from TestBot -> REAL coop-server -> REAL coop-client -> player1.ipc RemoteAnimTable!
        bot.send_action(BotAction::StartReplay);
        let mut saw_remote_b = None;
        for _ in 0..80 {
            if let Some(ra) = p1_ipc.read_remote_anim()
                && let Some(slot) = ra.slots.iter().find(|s| s.active_peer != 0 && s.player_id == 2 && s.is_valid())
                && slot.active_slice().iter().any(|a| a.kind == ActionKind::Clipset as u8 && a.param_hash == clip_hash)
                && slot.active_slice().iter().any(|a| a.kind == ActionKind::MeleeSwing as u8 && a.param_hash == melee_hash)
            {
                saw_remote_b = Some(*slot);
                break;
            }
            thread::sleep(Duration::from_millis(33));
        }
        let first_slot = saw_remote_b.expect("real coop-client must receive TestBot LCRBOT06 Option B layers into RemoteAnimSlot");
        let first_epoch = first_slot.epoch;
        assert_ne!(first_epoch, 0);

        // Confirm via REAL `coop-client inspect --once --json` too!
        let inspect_out = Command::new(&cli_bin)
            .args(["inspect", "--ipc", &ipc_path.to_string_lossy(), "--once", "--json"])
            .output()
            .expect("run coop-client inspect");
        assert!(inspect_out.status.success());
        let json_txt = String::from_utf8_lossy(&inspect_out.stdout);
        assert!(json_txt.contains("\"magic\":\"LARPC28\"") && json_txt.contains("\"struct_size\":309952"));
        assert!(json_txt.contains("\"local_anim\":{") && json_txt.contains("\"anim\":{"));
        assert!(
            json_txt.contains("\"kind\":17")
                && json_txt.contains("\"param_hash\":\"0xcafe1122\"")
                && json_txt.contains("\"kind\":52")
                && json_txt.contains("\"param_hash\":\"0xbeef3344\""),
            "unexpected inspect json: {json_txt}"
        );

        // 4. Verify Pause freeze on live replay over real server & client.
        bot.send_action(BotAction::TogglePause);
        let mut saw_paused = false;
        for _ in 0..50 {
            if let Some(ra) = p1_ipc.read_remote_anim()
                && let Some(slot) = ra.slots.iter().find(|s| s.active_peer != 0 && s.player_id == 2 && s.is_valid())
                && slot.snap_flags & snap_flag::PAUSED != 0
                && slot.edge_len == 0
            {
                saw_paused = true;
                break;
            }
            thread::sleep(Duration::from_millis(33));
        }
        assert!(saw_paused, "pausing TestBot during LCRBOT06 replay must propagate PAUSED + empty edges to real coop-client");
        bot.send_action(BotAction::TogglePause);

        // 5. Verify loop wrap bumps RemoteAnimSlot.epoch monotonically!
        let mut saw_epoch_bump = false;
        for _ in 0..80 {
            if let Some(ra) = p1_ipc.read_remote_anim()
                && let Some(slot) = ra.slots.iter().find(|s| s.active_peer != 0 && s.player_id == 2 && s.is_valid())
                && slot.epoch != first_epoch
            {
                saw_epoch_bump = true;
                break;
            }
            thread::sleep(Duration::from_millis(33));
        }
        assert!(saw_epoch_bump, "looping LCRBOT06 replay must bump RemoteAnimSlot.epoch across wraps");

        bot.send_action(BotAction::StopReplay);
        thread::sleep(Duration::from_millis(120));
        bot.stop();

        // 6. Verify untouched legacy LCRBOT05 import & pure Fallback A replay (RemoteAnimSlot clears to valid == 0).
        let legacy_dir = dir.join("bot-v5-legacy");
        fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_path = legacy_dir.join("bot-recording.bin");
        let legacy_frames = vec![
            RecordedFrame {
                dt_ms: 33,
                pos: [15.0, 12.0, 2.0],
                flags: pflag::MELEE,
                scenario_hash: melee_hash,
                tasks: coop_proto::TaskSig::from_ids([0x010, 0x035]),
                ..RecordedFrame::default()
            };
            4
        ];
        save_recording(&legacy_path, &legacy_frames).unwrap();
        let legacy_bytes_before = fs::read(&legacy_path).unwrap();
        assert_eq!(&legacy_bytes_before[0..8], b"LCRBOT05");

        let mut legacy_bot = BotController::new(&legacy_dir);
        assert_eq!(legacy_bot.status().recorded_frames, 4);
        assert_eq!(legacy_bot.status().recorded_anim_frames, 0);
        legacy_bot.start(addr, secret.into(), "LegacyBot".into(), ipc_path).unwrap();
        for _ in 0..60 {
            if legacy_bot.status().connected {
                break;
            }
            thread::sleep(Duration::from_millis(33));
        }
        assert!(legacy_bot.status().connected);
        let legacy_pid = legacy_bot.status().player_id;
        legacy_bot.send_action(BotAction::StartReplay);
        let mut saw_fallback_a = false;
        for _ in 0..60 {
            if let Some(ra) = p1_ipc.read_remote_anim()
                && let Some(slot) = ra.slots.iter().find(|s| s.active_peer != 0 && s.player_id == legacy_pid)
                && !slot.is_valid()
            {
                saw_fallback_a = true;
                break;
            }
            thread::sleep(Duration::from_millis(33));
        }
        assert!(saw_fallback_a, "replaying legacy LCRBOT05 must keep RemoteAnimSlot valid==0 (Fallback A)");
        legacy_bot.stop();
        assert_eq!(
            fs::read(&legacy_path).unwrap(),
            legacy_bytes_before,
            "legacy LCRBOT05 file on disk must never be overwritten or migrated"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
