//! `coop-ipc` v23 — Shared-memory IPC between `larp_coop.dll` and `coop-client`.
//!
//! Layout (`IpcFile`, cache-line aligned, zero heap allocations):
//! 1. [`Header`] (128 B): atomic heartbeats, PIDs, `feature_flags`, RTT,
//!    `server_connected`, `local_player_id`, `assigned_role`, `ped_pool_pct`,
//!    `veh_pool_pct`, `veh_guard_armed`, `attach_state`, Phase 2/3 telemetry
//!    (`vehicle_count`, `local_revive`, `revive_pct`, `party_wanted`), and
//!    Phase 4 telemetry (`alloc_frag_pct`, `alloc_list_ok`, `pop_profile`,
//!    `zone_role`, `world_pop_peds_live`, `world_pop_vehs_live`,
//!    `pop_pool_hits`, activity HUD counters, and launcher activity command
//!    mailbox).
//! 2. `Region<LocalSnapshot>`: seqlock-protected continuous local player state
//!    written by the DLL and read by `coop-client`, including the local seat
//!    and up to [`MAX_OWNED`] vehicles this game owns (streamed at 30 Hz).
//! 3. `Region<ClientState>`: seqlock-protected authoritative world, party
//!    (revive & wanted), up to 4 interpolated remote player slots and up to
//!    [`MAX_VEHICLE_SLOTS`] jitter-buffered shared vehicles written by
//!    `coop-client` and read by the DLL.
//! 4. `Region<LocalPopSnapshot>` & `Region<RemotePopSnapshot>`: seqlock-protected
//!    full-pool shared-zone population census (`MAX_POP_PEDS = 640`,
//!    `MAX_POP_VEHS = 768`, [`PopFunnelCounters`], [`ZoneControlState`], and
//!    [`ActivityState`]), read via stack-safe `read_into` / `read_boxed`.
//! 5. Two lock-free SPSC ring-buffer event queues (`game_to_client` and
//!    `client_to_game`, 128 × 80 B slots each) with `Acquire`/`Release` atomic
//!    `head`/`tail` indices for discrete reliable events.

use std::io;
use std::mem::{align_of, offset_of, size_of};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering, fence};
use std::time::{Duration, Instant};

/// Shared-memory magic bytes (`v2.8` — Beta.4 door open/lock payload in `VehicleDamage` + Wire `v29` contract).
pub const MAGIC: [u8; 8] = *b"LARPC28\0";
/// Shared-memory layout version (`v28`: preserves `309_952` B full-pool census layout while versioning the door open/lock event contract).
pub const VERSION: u32 = 28;
/// Maximum remote players stored in `ClientState`.
pub const MAX_REMOTES: usize = 4;
/// Maximum shared vehicles mirrored to the DLL in `ClientState`.
pub const MAX_VEHICLE_SLOTS: usize = 8;
/// Maximum vehicles the local game publishes as their network owner.
pub const MAX_OWNED: usize = 4;
/// Full-pool shared-zone pedestrian census capacity (covers 100% of verified `PED_POOL = 600` + margin).
pub const MAX_POP_PEDS: usize = 640;
/// Full-pool shared-zone vehicle census capacity (covers 100% of verified `VEHICLE_POOL ~ 700` + margin).
pub const MAX_POP_VEHS: usize = 768;
/// Maximum MetaPed clothing items carried in `OutfitSnapshot`.
pub const MAX_OUTFIT_ITEMS: usize = 64;
/// Maximum fitted visual recipe hashes carried for one vehicle in [`VehLookSlot`].
pub const MAX_VEH_RECIPES: usize = 192;
/// Capacity of each vehicle-appearance SPSC ring buffer (must be a power of 2).
pub const VEH_LOOK_QUEUE_CAP: usize = 64;
const VEH_LOOK_QUEUE_MASK: u32 = (VEH_LOOK_QUEUE_CAP as u32) - 1;
/// Maximum synced skeletal pose bones carried per [`PoseSlot`].
pub const MAX_POSE_BONES: usize = 44;
/// Most native task type ids carried in one [`TaskSigSlot`] (matches `coop_proto::MAX_TASK_SIG`).
pub const MAX_TASK_SIG: usize = 12;
/// Maximum concurrent animation layers carried in [`LocalAnimSlot`] / [`RemoteAnimSlot`].
pub const MAX_ANIM_LAYERS: usize = 4;
/// Maximum redundant recent animation edges carried in [`LocalAnimSlot`] / [`RemoteAnimSlot`].
pub const MAX_ANIM_EDGES: usize = 4;
/// Capacity of each SPSC event ring buffer (must be a power of 2).
pub const QUEUE_CAP: usize = 128;
const QUEUE_MASK: u32 = (QUEUE_CAP as u32) - 1;
/// Sentinel value when a pool's occupancy could not be read.
pub const POOL_PCT_UNKNOWN: u8 = 255;
/// Dead-man timeout (ms) after which local player input mute auto-releases if
/// the muting controller stops refreshing its heartbeat.
pub const CONTROL_MUTE_TIMEOUT_MS: u64 = 1_000;

pub const ENV_PATH: &str = "LARP_COOP_IPC";
/// Secondary env var without the `LARP_` prefix so Windows `launch.ps1`
/// (`Remove-Item env:LARP_*`) preserves custom IPC paths across `series-x.cmd`.
pub const ENV_PATH_ALT: &str = "COOP_IPC_PATH";
pub const FILE_NAME: &str = "larp-coop-v2.ipc";

/// Feature-flag bitmask controlling every DLL subsystem independently.
///
/// [`feature::PHASE1_DEFAULT`] is the players-only baseline. `2.0.0-alpha.3`
/// defaults to [`feature::DEFAULT`]: Phase 1–3 plus Phase 4 open-world cell
/// population, police AI sync, and mission wingman support.
pub mod feature {
    pub const PLAYERS: u32 = 1 << 0;
    pub const OUTFITS: u32 = 1 << 1;
    pub const BLIPS: u32 = 1 << 2;
    pub const WAYPOINTS: u32 = 1 << 3;
    pub const CLOCK_WEATHER: u32 = 1 << 4;
    pub const ROLE_SWITCH: u32 = 1 << 5;
    pub const DEDUP_SECONDARY: u32 = 1 << 6;
    /// Phase 2: shared vehicles with network ownership.
    pub const VEHICLES: u32 = 1 << 7;
    /// Phase 3: impacts, weapons/aim/gunfire visuals, ragdoll hold.
    pub const COMBAT: u32 = 1 << 8;
    /// Legacy alias reserved for world traffic (superseded by `OPEN_WORLD`).
    pub const WORLD_TRAFFIC: u32 = 1 << 9;
    /// Optional (OFF).
    pub const CLIMB_ASSIST: u32 = 1 << 10;
    /// Phase 3: server-authoritative revive & clean respawn.
    pub const REVIVE: u32 = 1 << 11;
    /// Phase 3: unified server-authoritative party wanted level.
    pub const SHARED_WANTED: u32 = 1 << 12;
    /// Phase 4: OneSync open-world cell population sync & entity object pooling.
    pub const OPEN_WORLD: u32 = 1 << 13;
    /// Phase 4: cell-owner police dispatch & mirrored pursuit units.
    pub const POLICE_AI: u32 = 1 << 14;
    /// Phase 4: host-driven story mission hostile mirroring & safe locks.
    pub const MISSION_WINGMAN: u32 = 1 << 15;
    /// Reserved legacy feature bit (raw skeletal pose injection retired in favor of native tasks).
    pub const POSE_SYNC: u32 = 1 << 16;

    pub const PHASE1_DEFAULT: u32 =
        PLAYERS | OUTFITS | BLIPS | WAYPOINTS | CLOCK_WEATHER | ROLE_SWITCH | DEDUP_SECONDARY;
    /// Phase 2 + 3 additions.
    pub const PHASE23: u32 = VEHICLES | COMBAT | REVIVE | SHARED_WANTED;
    /// Phase 4 open-world, police AI, and mission wingman additions (`2.0.0-alpha.3`).
    pub const PHASE4: u32 = OPEN_WORLD | POLICE_AI | MISSION_WINGMAN;
    /// The `2.0.0-alpha.3` default (when population profile != Off).
    pub const DEFAULT: u32 = PHASE1_DEFAULT | PHASE23 | PHASE4;
}

/// DLL attachment lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum AttachState {
    #[default]
    None = 0,
    Searching = 1,
    WaitingScripts = 2,
    Attached = 3,
    UnsupportedBuild = 4,
    Conflict = 5,
    Error = 6,
    Stopped = 7,
}

impl AttachState {
    pub fn from_u8(v: u8) -> AttachState {
        match v {
            1 => AttachState::Searching,
            2 => AttachState::WaitingScripts,
            3 => AttachState::Attached,
            4 => AttachState::UnsupportedBuild,
            5 => AttachState::Conflict,
            6 => AttachState::Error,
            7 => AttachState::Stopped,
            _ => AttachState::None,
        }
    }
}

/// Subcommand codes for [`EventKind::LocalSandboxCmd`] (launcher / in-game menu -> client -> DLL).
pub mod sandbox {
    /// Spawn a shared vehicle (`u64_a = 64-bit model key`) ahead of the local player and register it.
    pub const CMD_SPAWN_VEHICLE: u8 = 1;
    /// Special `u64_a` sentinel for [`CMD_SPAWN_VEHICLE`]: dynamically discover and cycle through
    /// verified build `1.0.2.1` helicopter models from the title's live model registry.
    pub const MODEL_ANY_HELI: u64 = 1;
    /// Restore local player max health, repair current vehicle, and clear local + party wanted level.
    pub const CMD_HEAL_CLEAR_WANTED: u8 = 2;
    /// Teleport local player (or their driven vehicle) cleanly to the active map waypoint.
    pub const CMD_TELEPORT_WAYPOINT: u8 = 3;
    /// Teleport local player cleanly beside a remote teammate (or into a free passenger seat if driving).
    pub const CMD_TELEPORT_TEAMMATE: u8 = 4;
    /// Cleanly recreate live remote stand-ins and proxy vehicles without disconnecting.
    pub const CMD_RESYNC: u8 = 5;
    /// Switch the local player ped to a verified character model (`u64_a = 64-bit model key`,
    /// [`MODEL_ANY_CHARACTER`] to cycle live engine ped models, or [`MODEL_CAPTURE_NEAREST`]
    /// to adopt the nearest non-player NPC's model).
    pub const CMD_SET_CHARACTER: u8 = 6;
    /// Restore the original story protagonist after a custom character switch.
    pub const CMD_RESTORE_CHARACTER: u8 = 7;
    /// Automated QA bridge: apply test vehicle damage (`u64_a` bitmask: bit 0 tyres, bit 1 windows, bit 2 doors, bit 3 body/engine).
    pub const CMD_DAMAGE_VEHICLE: u8 = 8;
    /// Automated QA bridge: set local wanted level (`u64_a` = `0..=5`).
    pub const CMD_SET_WANTED: u8 = 9;
    /// Automated QA bridge: toggle or set the in-game co-op overlay menu (`0` toggle, `1` open, `2` close).
    pub const CMD_TOGGLE_MENU: u8 = 10;
    /// Automated QA bridge (opt-in `LARP_COOP_QA_AUTOBOOT=1` only): synthesize a short virtual-key tap (`u64_a` = Win32 VK code).
    pub const CMD_QA_TAP_KEY: u8 = 11;
    /// Opt-in local co-op wardrobe action (`u64_a` in [`WARDROBE_SAVE`]..=[`WARDROBE_AUTO_OFF`];
    /// zero save/inventory/money modification, strictly matching `(profile, role, model)`).
    pub const CMD_WARDROBE: u8 = 12;
    pub const WARDROBE_SAVE: u64 = 1;
    pub const WARDROBE_RESTORE: u64 = 2;
    pub const WARDROBE_CLEAR: u64 = 3;
    pub const WARDROBE_AUTO_ON: u64 = 4;
    pub const WARDROBE_AUTO_OFF: u64 = 5;
    /// Special `u64_a` sentinel for [`CMD_SET_CHARACTER`]: dynamically discover and cycle forward
    /// through verified playable ped models from the title's live model registry.
    pub const MODEL_ANY_CHARACTER: u64 = 1;
    /// Special `u64_a` sentinel for [`CMD_SET_CHARACTER`]: capture and switch into the
    /// character model of the nearest ambient/story NPC around the local player.
    pub const MODEL_CAPTURE_NEAREST: u64 = 2;
    /// Special `u64_a` sentinel for [`CMD_SET_CHARACTER`]: step backward through the
    /// verified playable ped catalog.
    pub const MODEL_PREV_CHARACTER: u64 = 3;
    /// Special `u64_a` sentinel for [`CMD_SET_CHARACTER`]: pick a random verified playable
    /// ped model from the catalog.
    pub const MODEL_RANDOM_CHARACTER: u64 = 4;
    /// Sidecar catalog file written beside the IPC file with discovered playable ped models.
    pub const PED_CATALOG_FILE: &str = "larp-coop-peds.txt";
    /// Sidecar user-roster file written by the launcher beside the IPC file for in-game F1 browsing.
    pub const PED_ROSTER_FILE: &str = "larp-coop-roster.txt";
    /// Sidecar opt-in co-op wardrobe file stored beside the IPC file (never inside game saves).
    pub const WARDROBE_FILE: &str = "larp-coop-wardrobe.txt";
}

/// Returns the sidecar ped-catalog path stored beside `ipc_path`.
pub fn ped_catalog_path(ipc_path: &Path) -> PathBuf {
    ipc_path.with_file_name(sandbox::PED_CATALOG_FILE)
}

/// Returns the sidecar user-roster path stored beside `ipc_path`.
pub fn ped_roster_path(ipc_path: &Path) -> PathBuf {
    ipc_path.with_file_name(sandbox::PED_ROSTER_FILE)
}

/// Returns the sidecar opt-in co-op wardrobe path stored beside `ipc_path`.
pub fn wardrobe_path(ipc_path: &Path) -> PathBuf {
    ipc_path.with_file_name(sandbox::WARDROBE_FILE)
}

/// Returns the exclusive OS single-instance lockfile path for `coop-client` beside `ipc_path`.
pub fn ipc_lock_path(ipc_path: &Path) -> PathBuf {
    let mut name = ipc_path.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

/// Session option flag bits stored atomically in [`Header::session_flags`].
/// If [`INITIALIZED`] is `0` (legacy v22 file on disk), defaults apply (`FRIENDLY_FIRE | NAMEPLATES`).
pub mod session_flag {
    pub const INITIALIZED: u8 = 1 << 0;
    pub const FRIENDLY_FIRE: u8 = 1 << 1;
    pub const NAMEPLATES: u8 = 1 << 2;
    pub const DEFAULT: u8 = INITIALIZED | FRIENDLY_FIRE | NAMEPLATES;
}

/// Decoded Co-op Trainer world clock/weather/friendly-fire override polled from the IPC header mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorldCmd {
    pub seq: u32,
    pub clock_hour: Option<u8>,
    pub clock_minute: Option<u8>,
    pub freeze_clock: Option<bool>,
    pub weather_hash: Option<u32>,
    pub friendly_fire: Option<bool>,
}

/// Discrete event kinds passing through the SPSC ring buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum EventKind {
    #[default]
    None = 0,
    PlayerJoined = 1,
    PlayerLeft = 2,
    OutfitSync = 3,
    Waypoint = 4,
    ClockWeather = 5,
    FeatureFlags = 6,
    /// Game -> client: register a driven vehicle (`u32_a` tag, `u64_a` model,
    /// `role` kind, `f32_a` position, `f32_b[0]` heading).
    VehicleRegister = 16,
    /// Client -> game: a shared vehicle exists (`u32_a` net id, `u32_b` tag,
    /// `player_id` owner, `u64_a` model, `role` kind, `f32_a` position, `f32_b[0]` heading).
    VehicleSpawned = 17,
    /// Game -> client: take ownership (`u32_a` net id, `flags` seat as `i8`).
    VehicleRequestControl = 18,
    /// Client -> game: ownership moved (`u32_a` net id, `player_id` new owner).
    VehicleOwnerChanged = 19,
    /// Both ways: the vehicle is gone (`u32_a` net id).
    VehicleDespawn = 20,
    /// Both ways: a hit (`player_id` target, `role` attacker, `flags` kind,
    /// `u32_a` damage, `u32_b` weapon, `_pad0` bone as `i32`, `f32_a` where).
    Impact = 24,
    /// Client -> game: revive state (`player_id`, `flags` state, `role` reviver, `u32_a` percent).
    ReviveState = 25,
    /// Client -> game: party wanted level (`flags` level, `u32_a` epoch).
    WantedLevel = 26,
    /// Both ways: an explosion to show with zero damage (`player_id` who,
    /// `_pad0` type as `i32`, `f32_a` where).
    Explosion = 27,
    /// Phase 4 client -> game: OneSync cell assignment (`player_id` owner_id,
    /// `role` profile, `flags` solo, `u32_a` packed `(cell_x, cell_y)`).
    ZoneAssignment = 28,
    /// Phase 4 client -> game: despawn mirrored world entity (`flags` is_vehicle, `u32_a` net_id).
    PopDespawn = 29,
    /// Phase 4 both ways: hit on a mirrored world entity (`flags` is_vehicle,
    /// `u32_a` `(net_id as u32) | ((damage as u32) << 16)`, `u32_b` weapon,
    /// `_pad0` bone as `i32`, `f32_a` at).
    PopEntityImpact = 30,
    /// Phase 4 game -> client: co-op activity command (`flags` action, `role` kind, `u32_a` param).
    ActivityCmd = 31,
    /// Phase 4 client -> game: co-op activity status (`flags` state, `role` kind,
    /// `player_id` progress_pct, `u32_a` timer_sec, `u32_b` score, `f32_a` target_pos).
    ActivityStatus = 32,
    /// Co-op Trainer client -> game: local sandbox command (`flags` subcommand in [`sandbox`], `u64_a` arg).
    LocalSandboxCmd = 33,
    /// Both ways: shared (`flags == 0`) or OneSync world (`flags == 1`) vehicle mechanical & visual damage.
    VehicleDamage = 34,
    /// Beta.1 Option B game -> client: explicit Primary host F1 story confirmation or objective command.
    StoryCmd = 35,
}

/// Bitmask of auxiliary authoritative story flags carried in [`StorySnapshot::flags`].
pub mod story_flag {
    /// Host explicitly confirmed a checkpoint retry while in `PendingOutcome`;
    /// the next `IN_MISSION` rising edge resumes the same `mission_seq` at the bumped `attempt_seq`.
    pub const RETRY_ARMED: u8 = 1 << 0;
    /// Live authoritative Primary host is currently connected (`host_id != 0`).
    pub const HOST_CONNECTED: u8 = 1 << 1;
    pub const KNOWN: u8 = RETRY_ARMED | HOST_CONNECTED;
}

/// Authoritative story mission phase (identical discriminants to `coop_proto::StoryPhase`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum StoryPhase {
    #[default]
    Idle = 0,
    Active = 1,
    Cutscene = 2,
    Paused = 3,
    PendingOutcome = 4,
}

impl StoryPhase {
    pub fn from_u8(v: u8) -> Option<StoryPhase> {
        match v {
            0 => Some(StoryPhase::Idle),
            1 => Some(StoryPhase::Active),
            2 => Some(StoryPhase::Cutscene),
            3 => Some(StoryPhase::Paused),
            4 => Some(StoryPhase::PendingOutcome),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            StoryPhase::Idle => "Idle",
            StoryPhase::Active => "Active",
            StoryPhase::Cutscene => "Cutscene",
            StoryPhase::Paused => "Paused",
            StoryPhase::PendingOutcome => "PendingOutcome",
        }
    }

    pub fn is_live_mission(self) -> bool {
        matches!(self, StoryPhase::Active | StoryPhase::Cutscene | StoryPhase::Paused)
    }
}

/// Manually confirmed (or host-disconnect) story outcome (identical discriminants to `coop_proto::StoryOutcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum StoryOutcome {
    #[default]
    None = 0,
    Completed = 1,
    Abandoned = 2,
    HostLeft = 3,
}

impl StoryOutcome {
    pub fn from_u8(v: u8) -> Option<StoryOutcome> {
        match v {
            0 => Some(StoryOutcome::None),
            1 => Some(StoryOutcome::Completed),
            2 => Some(StoryOutcome::Abandoned),
            3 => Some(StoryOutcome::HostLeft),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            StoryOutcome::None => "None",
            StoryOutcome::Completed => "Completed",
            StoryOutcome::Abandoned => "Abandoned",
            StoryOutcome::HostLeft => "HostLeft",
        }
    }
}

/// Explicit Primary host F1 story actions (identical discriminants to `coop_proto::StoryAction`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StoryAction {
    ConfirmRetry = 1,
    ConfirmAbandon = 2,
    ConfirmComplete = 3,
    SetObjective = 4,
    ClearObjective = 5,
}

impl StoryAction {
    pub fn from_u8(v: u8) -> Option<StoryAction> {
        match v {
            1 => Some(StoryAction::ConfirmRetry),
            2 => Some(StoryAction::ConfirmAbandon),
            3 => Some(StoryAction::ConfirmComplete),
            4 => Some(StoryAction::SetObjective),
            5 => Some(StoryAction::ClearObjective),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            StoryAction::ConfirmRetry => "ConfirmRetry",
            StoryAction::ConfirmAbandon => "ConfirmAbandon",
            StoryAction::ConfirmComplete => "ConfirmComplete",
            StoryAction::SetObjective => "SetObjective",
            StoryAction::ClearObjective => "ClearObjective",
        }
    }
}

impl EventKind {
    pub fn from_u8(v: u8) -> EventKind {
        match v {
            1 => EventKind::PlayerJoined,
            2 => EventKind::PlayerLeft,
            3 => EventKind::OutfitSync,
            4 => EventKind::Waypoint,
            5 => EventKind::ClockWeather,
            6 => EventKind::FeatureFlags,
            16 => EventKind::VehicleRegister,
            17 => EventKind::VehicleSpawned,
            18 => EventKind::VehicleRequestControl,
            19 => EventKind::VehicleOwnerChanged,
            20 => EventKind::VehicleDespawn,
            24 => EventKind::Impact,
            25 => EventKind::ReviveState,
            26 => EventKind::WantedLevel,
            27 => EventKind::Explosion,
            28 => EventKind::ZoneAssignment,
            29 => EventKind::PopDespawn,
            30 => EventKind::PopEntityImpact,
            31 => EventKind::ActivityCmd,
            32 => EventKind::ActivityStatus,
            33 => EventKind::LocalSandboxCmd,
            34 => EventKind::VehicleDamage,
            35 => EventKind::StoryCmd,
            _ => EventKind::None,
        }
    }
}

/// Decoded payload of an [`EventKind::StoryCmd`] SPSC event bound to an exact
/// `(session_id, mission_seq, attempt_seq, expected_revision)` snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StoryCmdEvent {
    pub action: StoryAction,
    pub session_id: u32,
    pub mission_seq: u32,
    pub attempt_seq: u32,
    pub expected_revision: u32,
    pub objective_pos: Option<[f32; 3]>,
}

/// Fixed-size 80-byte event slot for the lock-free SPSC ring buffers.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct IpcEvent {
    pub kind: u8,
    pub player_id: u8,
    pub role: u8,
    pub flags: u8,
    pub u32_a: u32,
    pub u32_b: u32,
    pub _pad0: u32,
    pub u64_a: u64,
    pub f32_a: [f32; 3],
    pub f32_b: [f32; 3],
    pub name: [u8; 32],
}

impl Default for IpcEvent {
    fn default() -> IpcEvent {
        IpcEvent {
            kind: 0,
            player_id: 0,
            role: 0,
            flags: 0,
            u32_a: 0,
            u32_b: 0,
            _pad0: 0,
            u64_a: 0,
            f32_a: [0.0; 3],
            f32_b: [0.0; 3],
            name: [0; 32],
        }
    }
}

impl IpcEvent {
    pub fn event_kind(&self) -> EventKind {
        EventKind::from_u8(self.kind)
    }

    pub fn player_joined(player_id: u8, role: u8, name: &str) -> IpcEvent {
        let mut ev = IpcEvent { kind: EventKind::PlayerJoined as u8, player_id, role, ..IpcEvent::default() };
        put_str(&mut ev.name, name);
        ev
    }

    pub fn player_left(player_id: u8, reason: u8) -> IpcEvent {
        IpcEvent { kind: EventKind::PlayerLeft as u8, player_id, flags: reason, ..IpcEvent::default() }
    }

    pub fn outfit_sync(player_id: u8, model_key: u64, outfit_hash: u32, item_count: u32) -> IpcEvent {
        IpcEvent {
            kind: EventKind::OutfitSync as u8,
            player_id,
            u32_a: outfit_hash,
            u32_b: item_count,
            u64_a: model_key,
            ..IpcEvent::default()
        }
    }

    pub fn waypoint(player_id: u8, active: bool, pos: [f32; 3]) -> IpcEvent {
        IpcEvent {
            kind: EventKind::Waypoint as u8,
            player_id,
            flags: u8::from(active),
            f32_a: if active { pos } else { [0.0; 3] },
            ..IpcEvent::default()
        }
    }

    pub fn feature_flags(mask: u32) -> IpcEvent {
        IpcEvent { kind: EventKind::FeatureFlags as u8, u32_a: mask, ..IpcEvent::default() }
    }

    pub fn vehicle_register(tag: u32, model: u64, kind: u8, pos: [f32; 3], heading: f32) -> IpcEvent {
        Self::vehicle_register_promoted(tag, model, kind, pos, heading, 0)
    }

    /// Game -> client: register a driven vehicle, optionally linking `promoted_pop_net_id`
    /// when promoting a mirrored world vehicle in place so the server retires the population
    /// mirror atomically before broadcasting `VehicleSpawned` (zero duplicate vehicles).
    pub fn vehicle_register_promoted(
        tag: u32,
        model: u64,
        kind: u8,
        pos: [f32; 3],
        heading: f32,
        promoted_pop_net_id: u16,
    ) -> IpcEvent {
        IpcEvent {
            kind: EventKind::VehicleRegister as u8,
            role: kind,
            u32_a: tag,
            u32_b: u32::from(promoted_pop_net_id),
            u64_a: model,
            f32_a: pos,
            f32_b: [heading, 0.0, 0.0],
            ..IpcEvent::default()
        }
    }

    /// Promoted mirrored population vehicle net_id carried by [`EventKind::VehicleRegister`] (`0` if none).
    pub fn promoted_pop_net_id(&self) -> u16 {
        (self.u32_b & 0xffff) as u16
    }

    #[allow(clippy::too_many_arguments)]
    pub fn vehicle_spawned(net_id: u32, owner_id: u8, tag: u32, model: u64, kind: u8, pos: [f32; 3], heading: f32) -> IpcEvent {
        IpcEvent {
            kind: EventKind::VehicleSpawned as u8,
            player_id: owner_id,
            role: kind,
            u32_a: net_id,
            u32_b: tag,
            u64_a: model,
            f32_a: pos,
            f32_b: [heading, 0.0, 0.0],
            ..IpcEvent::default()
        }
    }

    pub fn vehicle_request_control(net_id: u32, seat: i8) -> IpcEvent {
        IpcEvent { kind: EventKind::VehicleRequestControl as u8, flags: seat as u8, u32_a: net_id, ..IpcEvent::default() }
    }

    pub fn vehicle_owner_changed(net_id: u32, new_owner_id: u8) -> IpcEvent {
        IpcEvent { kind: EventKind::VehicleOwnerChanged as u8, player_id: new_owner_id, u32_a: net_id, ..IpcEvent::default() }
    }

    pub fn vehicle_despawn(net_id: u32) -> IpcEvent {
        IpcEvent { kind: EventKind::VehicleDespawn as u8, u32_a: net_id, ..IpcEvent::default() }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn impact(target_id: u8, attacker_id: u8, kind: u8, damage: u16, weapon: u32, bone: i32, at: [f32; 3]) -> IpcEvent {
        IpcEvent {
            kind: EventKind::Impact as u8,
            player_id: target_id,
            role: attacker_id,
            flags: kind,
            u32_a: u32::from(damage),
            u32_b: weapon,
            _pad0: bone as u32,
            f32_a: at,
            ..IpcEvent::default()
        }
    }

    pub fn revive_state(player_id: u8, state: u8, reviver_id: u8, progress_pct: u8) -> IpcEvent {
        IpcEvent {
            kind: EventKind::ReviveState as u8,
            player_id,
            role: reviver_id,
            flags: state,
            u32_a: u32::from(progress_pct),
            ..IpcEvent::default()
        }
    }

    pub fn wanted_level(level: u8, epoch: u16) -> IpcEvent {
        IpcEvent { kind: EventKind::WantedLevel as u8, flags: level, u32_a: u32::from(epoch), ..IpcEvent::default() }
    }

    pub fn explosion(player_id: u8, exp_type: i32, at: [f32; 3]) -> IpcEvent {
        IpcEvent { kind: EventKind::Explosion as u8, player_id, _pad0: exp_type as u32, f32_a: at, ..IpcEvent::default() }
    }

    pub fn zone_assignment(cell_x: i16, cell_y: i16, owner_id: u8, profile: u8, solo: bool) -> IpcEvent {
        Self::zone_assignment_with_epoch(cell_x, cell_y, owner_id, profile, solo, 0)
    }

    pub fn zone_assignment_with_epoch(
        cell_x: i16,
        cell_y: i16,
        owner_id: u8,
        profile: u8,
        solo: bool,
        pop_epoch: u32,
    ) -> IpcEvent {
        let packed = u32::from(cell_x as u16) | (u32::from(cell_y as u16) << 16);
        IpcEvent {
            kind: EventKind::ZoneAssignment as u8,
            player_id: owner_id,
            role: profile,
            flags: u8::from(solo),
            u32_a: packed,
            u32_b: pop_epoch,
            ..IpcEvent::default()
        }
    }

    pub fn zone_cell(&self) -> (i16, i16) {
        ((self.u32_a & 0xffff) as u16 as i16, ((self.u32_a >> 16) & 0xffff) as u16 as i16)
    }

    pub fn pop_despawn(is_vehicle: bool, net_id: u16) -> IpcEvent {
        Self::pop_despawn_with_reason(is_vehicle, net_id, 0)
    }

    pub fn pop_despawn_with_reason(is_vehicle: bool, net_id: u16, reason: u8) -> IpcEvent {
        IpcEvent {
            kind: EventKind::PopDespawn as u8,
            flags: u8::from(is_vehicle),
            role: reason,
            u32_a: u32::from(net_id),
            ..IpcEvent::default()
        }
    }

    pub fn pop_despawn_reason(&self) -> u8 {
        self.role
    }

    pub fn pop_entity_impact(is_vehicle: bool, net_id: u16, damage: u16, weapon: u32, bone: i32, at: [f32; 3]) -> IpcEvent {
        IpcEvent {
            kind: EventKind::PopEntityImpact as u8,
            flags: u8::from(is_vehicle),
            u32_a: u32::from(net_id) | (u32::from(damage) << 16),
            u32_b: weapon,
            _pad0: bone as u32,
            f32_a: at,
            ..IpcEvent::default()
        }
    }

    pub fn pop_impact_net_id_and_damage(&self) -> (u16, u16) {
        ((self.u32_a & 0xffff) as u16, ((self.u32_a >> 16) & 0xffff) as u16)
    }

    pub fn activity_cmd(action: u8, kind: u8, param: u16) -> IpcEvent {
        IpcEvent {
            kind: EventKind::ActivityCmd as u8,
            role: kind,
            flags: action,
            u32_a: u32::from(param),
            ..IpcEvent::default()
        }
    }

    pub fn activity_status(
        state: u8,
        kind: u8,
        progress_pct: u8,
        timer_sec: u16,
        score: u32,
        target_pos: [f32; 3],
        label: &str,
    ) -> IpcEvent {
        let mut ev = IpcEvent {
            kind: EventKind::ActivityStatus as u8,
            player_id: progress_pct,
            role: kind,
            flags: state,
            u32_a: u32::from(timer_sec),
            u32_b: score,
            f32_a: target_pos,
            ..IpcEvent::default()
        };
        put_str(&mut ev.name, label);
        ev
    }

    pub fn local_sandbox_cmd(cmd: u8, arg_u64: u64) -> IpcEvent {
        IpcEvent {
            kind: EventKind::LocalSandboxCmd as u8,
            flags: cmd,
            u64_a: arg_u64,
            ..IpcEvent::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn vehicle_damage(
        is_pop: bool,
        net_id: u32,
        engine_hp: i16,
        body_hp: i16,
        petrol_hp: i16,
        entity_hp: u16,
        tyre_burst_mask: u8,
        window_broken_mask: u8,
        door_broken_mask: u8,
        dirt_tenths: u8,
        fixed_epoch: u8,
        door_open_mask: u8,
        door_lock_status: u8,
    ) -> IpcEvent {
        let u32_b = u32::from(engine_hp as u16) | (u32::from(body_hp as u16) << 16);
        let pad0 = u32::from(petrol_hp as u16) | (u32::from(entity_hp) << 16);
        let u64_a = u64::from(tyre_burst_mask)
            | (u64::from(window_broken_mask) << 8)
            | (u64::from(door_broken_mask) << 16)
            | (u64::from(dirt_tenths.min(150)) << 24)
            | (u64::from(fixed_epoch) << 32)
            | (u64::from(door_open_mask) << 40)
            | (u64::from(door_lock_status.min(20)) << 48);
        IpcEvent {
            kind: EventKind::VehicleDamage as u8,
            flags: u8::from(is_pop),
            u32_a: net_id,
            u32_b,
            _pad0: pad0,
            u64_a,
            ..IpcEvent::default()
        }
    }

    /// Unpacks an [`EventKind::VehicleDamage`] event into `(is_pop, net_id, engine_hp, body_hp,
    /// petrol_hp, entity_hp, tyre_burst_mask, window_broken_mask, door_broken_mask, dirt_tenths,
    /// fixed_epoch, door_open_mask, door_lock_status)`.
    #[allow(clippy::type_complexity)]
    pub fn decode_vehicle_damage(&self) -> (bool, u32, i16, i16, i16, u16, u8, u8, u8, u8, u8, u8, u8) {
        let is_pop = self.flags != 0;
        let net_id = self.u32_a;
        let engine_hp = (self.u32_b & 0xffff) as u16 as i16;
        let body_hp = ((self.u32_b >> 16) & 0xffff) as u16 as i16;
        let petrol_hp = (self._pad0 & 0xffff) as u16 as i16;
        let entity_hp = ((self._pad0 >> 16) & 0xffff) as u16;
        let tyre_burst_mask = (self.u64_a & 0xff) as u8;
        let window_broken_mask = ((self.u64_a >> 8) & 0xff) as u8;
        let door_broken_mask = ((self.u64_a >> 16) & 0xff) as u8;
        let dirt_tenths = (((self.u64_a >> 24) & 0xff) as u8).min(150);
        let fixed_epoch = ((self.u64_a >> 32) & 0xff) as u8;
        let door_open_mask = ((self.u64_a >> 40) & 0xff) as u8;
        let door_lock_status = (((self.u64_a >> 48) & 0xff) as u8).min(20);
        (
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
        )
    }

    /// The type of an [`EventKind::Explosion`] event.
    pub fn exp_type(&self) -> i32 {
        self._pad0 as i32
    }

    /// The seat of a [`EventKind::VehicleRequestControl`] event.
    pub fn seat(&self) -> i8 {
        self.flags as i8
    }

    /// The bone of an [`EventKind::Impact`] event.
    pub fn bone(&self) -> i32 {
        self._pad0 as i32
    }

    /// Game -> client: explicit Primary host F1 story command (`EventKind::StoryCmd`),
    /// bound to the exact `(session_id, mission_seq, attempt_seq, expected_revision)` shown in the GUI.
    pub fn story_cmd(
        action: StoryAction,
        session_id: u32,
        mission_seq: u32,
        attempt_seq: u32,
        expected_revision: u32,
        objective_pos: Option<[f32; 3]>,
    ) -> IpcEvent {
        let pos = match (action, objective_pos) {
            (StoryAction::SetObjective, Some(p)) => p,
            _ => [0.0; 3],
        };
        let packed = u64::from(attempt_seq) | (u64::from(expected_revision) << 32);
        IpcEvent {
            kind: EventKind::StoryCmd as u8,
            flags: action as u8,
            u32_a: session_id,
            u32_b: mission_seq,
            u64_a: packed,
            f32_a: pos,
            ..IpcEvent::default()
        }
    }

    /// Recommended 1-call helper binding a Host F1 action directly to the live [`StorySnapshot`].
    pub fn story_cmd_for(snap: &StorySnapshot, action: StoryAction, objective_pos: Option<[f32; 3]>) -> IpcEvent {
        IpcEvent::story_cmd(action, snap.session_id, snap.mission_seq, snap.attempt_seq, snap.revision, objective_pos)
    }

    pub fn story_confirm_retry(session_id: u32, mission_seq: u32, attempt_seq: u32, expected_revision: u32) -> IpcEvent {
        IpcEvent::story_cmd(StoryAction::ConfirmRetry, session_id, mission_seq, attempt_seq, expected_revision, None)
    }

    pub fn story_confirm_abandon(session_id: u32, mission_seq: u32, attempt_seq: u32, expected_revision: u32) -> IpcEvent {
        IpcEvent::story_cmd(StoryAction::ConfirmAbandon, session_id, mission_seq, attempt_seq, expected_revision, None)
    }

    pub fn story_confirm_complete(session_id: u32, mission_seq: u32, attempt_seq: u32, expected_revision: u32) -> IpcEvent {
        IpcEvent::story_cmd(StoryAction::ConfirmComplete, session_id, mission_seq, attempt_seq, expected_revision, None)
    }

    pub fn story_set_objective(
        session_id: u32,
        mission_seq: u32,
        attempt_seq: u32,
        expected_revision: u32,
        pos: [f32; 3],
    ) -> IpcEvent {
        IpcEvent::story_cmd(StoryAction::SetObjective, session_id, mission_seq, attempt_seq, expected_revision, Some(pos))
    }

    pub fn story_clear_objective(session_id: u32, mission_seq: u32, attempt_seq: u32, expected_revision: u32) -> IpcEvent {
        IpcEvent::story_cmd(StoryAction::ClearObjective, session_id, mission_seq, attempt_seq, expected_revision, None)
    }

    /// Decodes an [`EventKind::StoryCmd`] event, rejecting zero session/mission/attempt/revision or non-finite coords.
    pub fn decode_story_cmd(&self) -> Option<StoryCmdEvent> {
        if self.event_kind() != EventKind::StoryCmd {
            return None;
        }
        let action = StoryAction::from_u8(self.flags)?;
        let session_id = self.u32_a;
        let mission_seq = self.u32_b;
        let attempt_seq = (self.u64_a & 0xffff_ffff) as u32;
        let expected_revision = (self.u64_a >> 32) as u32;
        if session_id == 0 || mission_seq == 0 || attempt_seq == 0 || expected_revision == 0 {
            return None;
        }
        let objective_pos = match action {
            StoryAction::SetObjective => {
                if self.f32_a.iter().all(|c| c.is_finite()) {
                    Some(self.f32_a)
                } else {
                    return None;
                }
            }
            _ => None,
        };
        Some(StoryCmdEvent {
            action,
            session_id,
            mission_seq,
            attempt_seq,
            expected_revision,
            objective_pos,
        })
    }
}

/// Lock-free Single-Producer Single-Consumer ring buffer of [`IpcEvent`].
#[repr(C, align(64))]
pub struct SpscQueue {
    head: AtomicU32,
    _pad_head: [u8; 60],
    tail: AtomicU32,
    dropped: AtomicU32,
    _pad_tail: [u8; 56],
    slots: [IpcEvent; QUEUE_CAP],
}

impl SpscQueue {
    /// Resets unread stale entries by advancing `tail` to `head`.
    ///
    /// # Safety
    /// Must only be called when no concurrent consumer is popping from this queue
    /// (for example, on fresh `coop-client` startup before a game attaches).
    pub unsafe fn clear(&self) {
        let head = self.head.load(Ordering::Acquire);
        self.tail.store(head, Ordering::Release);
        self.dropped.store(0, Ordering::Relaxed);
    }

    /// Pushes one event (producer side only). Returns `false` and increments
    /// `dropped` if the queue is full (never blocks or allocates).
    ///
    /// # Safety
    /// Only one thread/process may call `push` on this queue at a time.
    pub unsafe fn push(&self, event: IpcEvent) -> bool {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= QUEUE_CAP as u32 {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let idx = (head & QUEUE_MASK) as usize;
        // SAFETY: SPSC contract guarantees consumer never reads `idx` until
        // `head` is published with `Release` below.
        unsafe {
            let dst = self.slots.as_ptr().add(idx) as *mut IpcEvent;
            std::ptr::write_volatile(dst, event);
        }
        self.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }

    /// Pops the oldest event (consumer side only), or `None` if empty.
    ///
    /// # Safety
    /// Only one thread/process may call `pop` on this queue at a time.
    pub unsafe fn pop(&self) -> Option<IpcEvent> {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let idx = (tail & QUEUE_MASK) as usize;
        // SAFETY: Producer finished writing `idx` before advancing `head` with `Release`.
        let ev = unsafe { std::ptr::read_volatile(self.slots.as_ptr().add(idx)) };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(ev)
    }

    pub fn dropped(&self) -> u32 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn len(&self) -> u32 {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        head.wrapping_sub(tail).min(QUEUE_CAP as u32)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Shared-memory 192-byte atomic header (3 cache lines, cache-line aligned).
#[repr(C, align(64))]
pub struct Header {
    pub magic: [u8; 8],
    pub version: u32,
    pub struct_size: u32,
    pub game_heartbeat: AtomicU64,
    pub client_heartbeat: AtomicU64,
    pub feature_flags: AtomicU32,
    pub game_pid: AtomicU32,
    pub client_pid: AtomicU32,
    pub server_tick: AtomicU32,
    pub rtt_ms: AtomicU16,
    pub interp_delay_ms: AtomicU16,
    pub server_connected: AtomicU8,
    pub local_player_id: AtomicU8,
    pub assigned_role: AtomicU8,
    pub remote_count: AtomicU8,
    pub ped_pool_pct: AtomicU8,
    pub veh_pool_pct: AtomicU8,
    pub veh_guard_armed: AtomicU8,
    pub attach_state: AtomicU8,
    /// Shared vehicles known to `coop-client`.
    pub vehicle_count: AtomicU8,
    /// The local player's revive state (0 alive, 1 downed, 2 reviving, 3 dead).
    pub local_revive: AtomicU8,
    /// Revive progress (0..=100) of the local player, or of the teammate the local player revives.
    pub revive_pct: AtomicU8,
    /// The authoritative party wanted level (0..=6).
    pub party_wanted: AtomicU8,
    // ---- Second cache line (bytes 64..128): Phase 4 telemetry & activity mailbox ----
    /// Streaming range allocator fragmentation (`0..=100`, `255` = unknown).
    pub alloc_frag_pct: AtomicU8,
    /// `1` when streaming allocator free-list walk succeeded cleanly, `0` if degraded.
    pub alloc_list_ok: AtomicU8,
    /// Active population profile (`0=Off, 1=Light, 2=Medium, 3=Heavy, 4=Full`).
    pub pop_profile: AtomicU8,
    /// Local spatial-zone role (`0=Solo, 1=Owner, 2=Mirror`).
    pub zone_role: AtomicU8,
    /// Explicit padding replacing legacy v26 `u8` pop counters (moved to `u16` in cache line 3).
    pub _hdr_legacy_pad: [u8; 2],
    /// Cumulative entity recycle-bin reuse hits.
    pub pop_pool_hits: AtomicU16,
    /// Current server-authoritative co-op activity phase code (`0=Idle .. 6=Cooldown`).
    pub activity_state: AtomicU8,
    /// Current co-op activity kind (`0=None, 1=WantedEscape, 2=CheckpointRun, 3=Holdout`).
    pub activity_kind: AtomicU8,
    /// Activity progress percentage (`0..=100`).
    pub activity_progress_pct: AtomicU8,
    pub _hdr_pad0: u8,
    /// Activity timer (seconds).
    pub activity_timer_sec: AtomicU16,
    pub _hdr_pad1: u16,
    /// Activity score.
    pub activity_score: AtomicU32,
    /// Monotonic sequence bumped by `coop-launcher` when submitting an activity command.
    pub activity_cmd_seq: AtomicU32,
    /// Packed launcher activity command: `action | (kind << 8) | (param << 16)`.
    pub activity_cmd_packed: AtomicU32,
    /// Test Bot camera orbit from the gamepad's right stick, written by
    /// `coop-launcher`: `yaw_mrad as u16 | (pitch_mrad as u16) << 16` (two `i16`).
    pub bot_cam_orbit: AtomicU32,
    /// Co-op Trainer sandbox command 64-bit argument (e.g. 64-bit vehicle model key).
    pub sandbox_cmd_arg: AtomicU64,
    /// Monotonic sequence bumped by `coop-launcher` when submitting a local sandbox command.
    pub sandbox_cmd_seq: AtomicU32,
    /// Co-op Trainer sandbox command code (`sandbox::CMD_*`).
    pub sandbox_cmd_op: AtomicU32,
    /// Monotonic sequence bumped by `coop-launcher` when submitting an authoritative world override.
    pub world_cmd_seq: AtomicU32,
    /// Packed world override flags + clock: `mask | (hour << 8) | (minute << 16)`.
    pub world_cmd_clock: AtomicU32,
    /// Authoritative weather hash for `world_cmd_seq` (when mask bit 4 is set).
    pub world_cmd_weather: AtomicU32,
    /// Live session option flags ([`session_flag`]: friendly fire + 3D teammate nameplates).
    pub session_flags: AtomicU8,
    pub _hdr_reserved: [u8; 3],
    // ---- Third cache line (bytes 128..192): v27 full-pool u16 atomic population telemetry ----
    /// Live materialized world peds (Mirror) or emitted peds (Owner), `u16` (`0..=640`, no 255 cap).
    pub world_pop_peds_live: AtomicU16,
    /// Live materialized world vehicles (Mirror) or emitted vehicles (Owner), `u16` (`0..=768`, no 255 cap).
    pub world_pop_vehs_live: AtomicU16,
    /// Total peds registered in the active shared-zone census (`0..=640`).
    pub world_pop_peds_registered: AtomicU16,
    /// Total vehicles registered in the active shared-zone census (`0..=768`).
    pub world_pop_vehs_registered: AtomicU16,
    /// Registered peds pending materialization (`registered - materialized`).
    pub world_pop_peds_pending: AtomicU16,
    /// Registered vehicles pending materialization (`registered - materialized`).
    pub world_pop_vehs_pending: AtomicU16,
    /// Live verified engine script/mission vehicle count (`VEHICLE_SCRIPT_COUNT`).
    pub script_veh_used: AtomicU16,
    /// Verified engine script/mission vehicle hard cap (`100` on build `1.0.2.1`).
    pub script_veh_cap: AtomicU16,
    /// Live pending async vehicle creation count (`WORLD_ENTITY_MGR + 0x3290`).
    pub pending_veh_used: AtomicU16,
    /// Verified pending async vehicle creation cap (`100` on build `1.0.2.1`).
    pub pending_veh_cap: AtomicU16,
    /// Measurable eligible peds exceeding `MAX_POP_PEDS` (`640`).
    pub world_pop_overflow_peds: AtomicU16,
    /// Measurable eligible vehicles exceeding `MAX_POP_VEHS` (`768`).
    pub world_pop_overflow_vehs: AtomicU16,
    /// Active monotonic shared-zone population epoch.
    pub pop_epoch: AtomicU32,
    pub _hdr_ext_reserved: [u8; 36],
}

/// Snapshot of header values read atomically for diagnostics & UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeaderSnapshot {
    pub magic: [u8; 8],
    pub version: u32,
    pub struct_size: u32,
    pub game_heartbeat: u64,
    pub client_heartbeat: u64,
    pub feature_flags: u32,
    pub game_pid: u32,
    pub client_pid: u32,
    pub server_tick: u32,
    pub rtt_ms: u16,
    pub interp_delay_ms: u16,
    pub server_connected: bool,
    pub local_player_id: u8,
    pub assigned_role: u8,
    pub remote_count: u8,
    pub ped_pool_pct: u8,
    pub veh_pool_pct: u8,
    pub veh_guard_armed: bool,
    pub attach_state: AttachState,
    pub vehicle_count: u8,
    pub local_revive: u8,
    pub revive_pct: u8,
    pub party_wanted: u8,
    pub alloc_frag_pct: u8,
    pub alloc_list_ok: bool,
    pub pop_profile: u8,
    pub zone_role: u8,
    pub world_pop_peds_live: u16,
    pub world_pop_vehs_live: u16,
    pub world_pop_peds_registered: u16,
    pub world_pop_vehs_registered: u16,
    pub world_pop_peds_pending: u16,
    pub world_pop_vehs_pending: u16,
    pub script_veh_used: u16,
    pub script_veh_cap: u16,
    pub pending_veh_used: u16,
    pub pending_veh_cap: u16,
    pub world_pop_overflow_peds: u16,
    pub world_pop_overflow_vehs: u16,
    pub pop_epoch: u32,
    pub pop_pool_hits: u16,
    pub activity_state: u8,
    pub activity_kind: u8,
    pub activity_progress_pct: u8,
    pub activity_timer_sec: u16,
    pub activity_score: u32,
    pub friendly_fire: bool,
    pub nameplates_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct OutfitItemSnapshot {
    pub item: u32,
    pub palette: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct OutfitSnapshot {
    pub model: u64,
    pub hash: u32,
    pub count: u8,
    pub _pad: [u8; 3],
    pub items: [OutfitItemSnapshot; MAX_OUTFIT_ITEMS],
}

impl Default for OutfitSnapshot {
    fn default() -> OutfitSnapshot {
        OutfitSnapshot {
            model: 0,
            hash: 0,
            count: 0,
            _pad: [0; 3],
            items: [OutfitItemSnapshot::default(); MAX_OUTFIT_ITEMS],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct WaypointSnapshot {
    pub active: u8,
    pub _pad: [u8; 3],
    pub pos: [f32; 3],
}

impl WaypointSnapshot {
    pub fn at(pos: [f32; 3]) -> WaypointSnapshot {
        WaypointSnapshot { active: 1, _pad: [0; 3], pos }
    }

    pub fn get(&self) -> Option<[f32; 3]> {
        (self.active != 0 && self.pos.iter().all(|c| c.is_finite())).then_some(self.pos)
    }
}

/// One vehicle the local game owns (network owner), published by the DLL and
/// streamed by `coop-client` as `VehicleState` at 30 Hz.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct OwnedVehicle {
    pub net_id: u32,
    pub flags: u16,
    pub kind: u8,
    pub active: u8,
    pub time_ms: u32,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    /// `[pitch, roll, heading]` in radians.
    pub rot: [f32; 3],
    /// Quantized steering bias (`-127..=127` for `-1.0..=1.0`, positive = left).
    pub steer_i8: i8,
    pub _pad0: u8,
    /// Angular yaw rate in milliradians/second.
    pub yaw_rate_mrad: i16,
    pub _pad1: u32,
}

/// The native task type ids a ped runs (diagnostic task mirror); `len == 0` = not observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct TaskSigSlot {
    pub len: u8,
    pub _pad0: u8,
    pub ids: [u16; MAX_TASK_SIG],
}

impl TaskSigSlot {
    pub fn as_slice(&self) -> &[u16] {
        &self.ids[..usize::from(self.len).min(MAX_TASK_SIG)]
    }
}

/// Local player & engine snapshot published by `larp_coop.dll`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct LocalSnapshot {
    pub valid: u8,
    pub role: u8,
    pub stand_ins: u8,
    pub engine_ok: u8,
    pub natives_found: u16,
    pub natives_total: u16,
    pub time_ms: u32,
    pub flags: u16,
    pub health: u16,
    pub max_health: u16,
    /// Wrapping count of shots fired.
    pub shots: u8,
    /// Optional on-foot movement sub-state bitmask (`coop_proto::mflag`).
    pub move_sub: u8,
    pub weapon_hash: u32,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub move_speed: f32,
    pub aim_at: [f32; 3],
    pub outfit_hash: u32,
    pub model_key: u64,
    pub secondary_model: u64,
    pub secondary_outfit: u32,
    pub secondary_ped_present: u8,
    pub secondary_parked: u8,
    pub blips_active: u8,
    pub role_warning: u8,
    pub waypoint: WaypointSnapshot,
    pub outfit: OutfitSnapshot,
    /// The shared vehicle the local player sits in (`pflag::IN_VEHICLE`) or stands on (`pflag::ON_DECK`).
    pub vehicle_net_id: u32,
    /// Their seat (`-1` driver, `0..` passengers, or `15` on deck).
    pub seat: i8,
    /// The local wanted level (0..=6).
    pub wanted_level: u8,
    /// The party wanted epoch the DLL last applied.
    pub wanted_epoch: u16,
    /// Vehicle-local offset `[right, forward, up]` in metres when `pflag::ON_DECK` is set.
    pub deck_offset: [f32; 3],
    /// The scenario type hash while `pflag::SCENARIO` is set (0 = the nearest world scenario point),
    /// or the live melee action hash while `pflag::MELEE` is set (0 = not read).
    pub scenario_hash: u32,
    /// Vehicles this game owns.
    pub owned: [OwnedVehicle; MAX_OWNED],
    pub last_error: [u8; 128],
    /// Native task type ids the local ped runs (empty when the task probe is off).
    pub tasks: TaskSigSlot,
}

impl Default for LocalSnapshot {
    fn default() -> LocalSnapshot {
        LocalSnapshot {
            valid: 0,
            role: 0,
            stand_ins: 0,
            engine_ok: 0,
            natives_found: 0,
            natives_total: 0,
            time_ms: 0,
            flags: 0,
            health: 0,
            max_health: 0,
            shots: 0,
            move_sub: 0,
            weapon_hash: 0,
            pos: [0.0; 3],
            vel: [0.0; 3],
            heading: 0.0,
            move_speed: 0.0,
            aim_at: [0.0; 3],
            outfit_hash: 0,
            model_key: 0,
            secondary_model: 0,
            secondary_outfit: 0,
            secondary_ped_present: 0,
            secondary_parked: 0,
            blips_active: 0,
            role_warning: 0,
            waypoint: WaypointSnapshot::default(),
            outfit: OutfitSnapshot::default(),
            vehicle_net_id: 0,
            seat: 0,
            wanted_level: 0,
            wanted_epoch: 0,
            deck_offset: [0.0; 3],
            scenario_hash: 0,
            owned: [OwnedVehicle::default(); MAX_OWNED],
            last_error: [0; 128],
            tasks: TaskSigSlot::default(),
        }
    }
}

/// Authoritative server clock & weather written by `coop-client`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct AuthoritativeWorld {
    pub valid: u8,
    pub clock_hour: u8,
    pub clock_min: u8,
    pub clock_sec: u8,
    pub server_tick: u32,
    pub weather_hash: u32,
    pub _pad0: u32,
    pub wind_speed: f32,
    pub wind_dir: f32,
    pub rain: f32,
    pub snow: f32,
}

/// One interpolated remote player slot written by `coop-client`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct RemotePlayerSlot {
    pub active: u8,
    pub player_id: u8,
    pub role: u8,
    pub _pad0: u8,
    pub age_ms: u32,
    pub name: [u8; 32],
    pub time_ms: u32,
    pub flags: u16,
    pub health: u16,
    pub max_health: u16,
    /// Wrapping count of their shots.
    pub shots: u8,
    /// Optional on-foot movement sub-state bitmask (`coop_proto::mflag`).
    pub move_sub: u8,
    pub weapon_hash: u32,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub move_speed: f32,
    pub aim_at: [f32; 3],
    pub outfit_hash: u32,
    pub model_key: u64,
    pub waypoint: WaypointSnapshot,
    pub outfit: OutfitSnapshot,
    /// The shared vehicle they sit in (`pflag::IN_VEHICLE`) or stand on (`pflag::ON_DECK`).
    pub vehicle_net_id: u32,
    pub seat: i8,
    /// Their server-authoritative revive state (0 alive, 1 downed, 2 reviving, 3 dead).
    pub revive: u8,
    pub revive_pct: u8,
    pub reviver: u8,
    /// Vehicle-local offset `[right, forward, up]` in metres when `pflag::ON_DECK` is set.
    pub deck_offset: [f32; 3],
    /// Their scenario type hash while `pflag::SCENARIO` is set (0 = the nearest world scenario point),
    /// or their live melee action hash while `pflag::MELEE` is set (0 = unknown).
    pub scenario_hash: u32,
    /// Native task type ids their ped runs (empty = not sent).
    pub tasks: TaskSigSlot,
}

impl Default for RemotePlayerSlot {
    fn default() -> RemotePlayerSlot {
        RemotePlayerSlot {
            active: 0,
            player_id: 0,
            role: 0,
            _pad0: 0,
            age_ms: 0,
            name: [0; 32],
            time_ms: 0,
            flags: 0,
            health: 0,
            max_health: 0,
            shots: 0,
            move_sub: 0,
            weapon_hash: 0,
            pos: [0.0; 3],
            vel: [0.0; 3],
            heading: 0.0,
            move_speed: 0.0,
            aim_at: [0.0; 3],
            outfit_hash: 0,
            model_key: 0,
            waypoint: WaypointSnapshot::default(),
            outfit: OutfitSnapshot::default(),
            vehicle_net_id: 0,
            seat: 0,
            revive: 0,
            revive_pct: 0,
            reviver: 0,
            deck_offset: [0.0; 3],
            scenario_hash: 0,
            tasks: TaskSigSlot::default(),
        }
    }
}

impl RemotePlayerSlot {
    pub fn health_pct(&self) -> u8 {
        if self.max_health == 0 {
            return if self.health > 0 { 100 } else { 0 };
        }
        ((u32::from(self.health) * 100) / u32::from(self.max_health)).min(100) as u8
    }
}

/// The local player's party state: revive and the shared wanted level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct PartyState {
    /// The local player's revive state (0 alive, 1 downed, 2 reviving, 3 dead).
    pub local_revive: u8,
    pub local_revive_pct: u8,
    pub local_reviver: u8,
    /// The authoritative party wanted level (0..=6).
    pub party_wanted: u8,
    /// Bumped by `coop-server` on every party wanted change.
    pub wanted_epoch: u16,
    pub vehicle_count: u8,
    pub _pad0: u8,
    pub _reserved: [u8; 8],
}

/// One shared vehicle, jitter-buffered by `coop-client` (or, for vehicles
/// the local game owns, the registry's last word on it).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct VehicleSlot {
    pub active: u8,
    pub kind: u8,
    pub owner_id: u8,
    /// Quantized steering bias (`-127..=127` for `-1.0..=1.0`, positive = left).
    pub steer_i8: i8,
    pub net_id: u32,
    pub model: u64,
    /// The registering client's tag (lets the owner bind its own vehicle).
    pub tag: u32,
    /// Ms since the newest state arrived (`u32::MAX` none yet).
    pub age_ms: u32,
    pub flags: u16,
    /// Angular yaw rate in milliradians/second.
    pub yaw_rate_mrad: i16,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    /// `[pitch, roll, heading]` in radians.
    pub rot: [f32; 3],
}

/// Complete client -> game state written by `coop-client` at 50 Hz.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct ClientState {
    pub world: AuthoritativeWorld,
    pub remotes: [RemotePlayerSlot; MAX_REMOTES],
    pub party: PartyState,
    pub vehicles: [VehicleSlot; MAX_VEHICLE_SLOTS],
}

/// One shared-zone world pedestrian census slot in shared memory (64 bytes, 8-byte aligned).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct PopPedSlot {
    pub active: u8,
    pub kind: u8,
    pub seat: i8,
    pub priority_tier: u8,
    pub net_id: u16,
    pub entity_gen: u16,
    pub flags: u16,
    pub health: u16,
    /// Canonical `PopVeh.net_id` (u16 widened) OR `SharedVehicle.net_id` when `PARENT_SHARED_VEH` is set.
    pub veh_net_id: u32,
    pub weapon: u32,
    /// Optional verified variation digest (`0` = unspecified, never fabricated).
    pub variation_hash: u32,
    pub model_hash: u64,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub age_ms: u32,
}

/// One shared-zone world vehicle census slot in shared memory (64 bytes, 8-byte aligned).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct PopVehSlot {
    pub active: u8,
    pub kind: u8,
    pub veh_kind: u8,
    pub steer_i8: i8,
    pub net_id: u16,
    pub entity_gen: u16,
    pub flags: u16,
    pub priority_tier: u8,
    /// Raw engine `pop_type` (`0` unknown, `1..=6` ambient, `7` permanent, `8` mission/script).
    pub pop_type: u8,
    /// Compact visual appearance digest (`0` = default/unmodified).
    pub look_hash: u32,
    pub model_hash: u64,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub rot: [f32; 3],
    pub age_ms: u32,
}

/// Spatial cell control state written by `coop-client` (16 bytes, `u16` counts + `pop_epoch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct ZoneControlState {
    pub cell_x: i16,
    pub cell_y: i16,
    pub owner_id: u8,
    pub profile: u8,
    pub solo: u8,
    pub is_owner: u8,
    pub ped_count: u16,
    pub veh_count: u16,
    pub pop_epoch: u32,
}

/// Fixed-size zero-allocation end-to-end funnel & exception counters (128 bytes, 8-byte aligned).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C, align(8))]
pub struct PopFunnelCounters {
    pub snapshot_seq: u32,
    pub pop_epoch: u32,
    pub peds_detected: u16,
    pub peds_eligible: u16,
    pub peds_registered: u16,
    pub peds_materialized: u16,
    pub vehs_detected: u16,
    pub vehs_eligible: u16,
    pub vehs_registered: u16,
    pub vehs_materialized: u16,
    pub police_detected: u16,
    pub police_synced: u16,
    pub mission_detected: u16,
    pub mission_synced: u16,
    pub excl_player_or_standin: u16,
    pub excl_shared_veh_dedup: u16,
    pub excl_dormant_pool: u16,
    pub excl_non_human_or_invalid: u16,
    pub excl_out_of_scope: u16,
    pub excl_orphan_occupant: u16,
    pub excl_census_overflow_peds: u16,
    pub excl_census_overflow_vehs: u16,
    pub excl_legacy_profile_cap: u16,
    pub defer_loading_model: u16,
    pub defer_asking_vehicle: u16,
    pub defer_waiting_parent_veh: u16,
    pub defer_script_veh_headroom: u16,
    pub defer_ped_pool_watermark: u16,
    pub defer_pending_veh_guard: u16,
    pub defer_model_budget_busy: u16,
    pub defer_spawn_rate_queued: u16,
    pub defer_cutscene: u16,
    pub defer_promoted_local: u16,
    pub srv_pending_registration: u16,
    pub script_veh_used: u16,
    pub script_veh_cap: u16,
    pub pending_veh_used: u16,
    pub pending_veh_cap: u16,
    pub despawn_explicit_total: u32,
    pub despawn_scope_total: u32,
    pub despawn_promoted_total: u32,
    pub despawn_manifest_expired_total: u32,
    pub rotation_turns_total: u32,
    pub look_asm_evicted_total: u32,
    pub recycle_hits_total: u32,
    pub create_failures_total: u32,
    pub ped_pool_used: u16,
    pub ped_pool_cap: u16,
    pub veh_pool_used: u16,
    pub veh_pool_cap: u16,
    pub srv_pressure_throttled: u16,
    pub _reserved: [u8; 6],
}

/// Server-authoritative co-op activity HUD & objective state (96 bytes).
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct ActivityState {
    pub state: u8,
    pub kind: u8,
    pub progress_pct: u8,
    pub _pad0: u8,
    pub timer_sec: u16,
    pub _pad1: u16,
    pub score: u32,
    pub target_pos: [f32; 3],
    pub label: [u8; 64],
    pub _pad2: [u8; 8],
}

impl Default for ActivityState {
    fn default() -> ActivityState {
        ActivityState {
            state: 0,
            kind: 0,
            progress_pct: 0,
            _pad0: 0,
            timer_sec: 0,
            _pad1: 0,
            score: 0,
            target_pos: [0.0; 3],
            label: [0; 64],
            _pad2: [0; 8],
        }
    }
}

/// Allocates a zero-initialized `Box<T>` directly on the heap without placing `T` on the stack.
///
/// # Safety
/// All-zeros must be a valid bit pattern for `T` (`#[repr(C)]` POD IPC snapshot structs).
unsafe fn alloc_zeroed_box<T>() -> Box<T> {
    let layout = std::alloc::Layout::new::<T>();
    debug_assert!(layout.size() > 0);
    // SAFETY: caller guarantees all-zeros is valid for `T`, and `layout.size() > 0`.
    let ptr = unsafe { std::alloc::alloc_zeroed(layout).cast::<T>() };
    if ptr.is_null() {
        std::alloc::handle_alloc_error(layout);
    }
    // SAFETY: `ptr` was allocated with `layout` and initialized to zero.
    unsafe { Box::from_raw(ptr) }
}

/// Full-pool local-owner population census published by `larp_coop.dll` (90,256 bytes).
///
/// Always allocate on the heap via [`LocalPopSnapshot::boxed_default`] and read via
/// [`Ipc::read_pop_local_into`] / [`Ipc::read_pop_local_boxed`] so zero bytes touch the stack.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C, align(8))]
pub struct LocalPopSnapshot {
    pub ped_count: u16,
    pub veh_count: u16,
    pub pop_epoch: u32,
    pub scan_seq: u32,
    pub flags: u32,
    pub telemetry: PopFunnelCounters,
    pub peds: [PopPedSlot; MAX_POP_PEDS],
    pub vehs: [PopVehSlot; MAX_POP_VEHS],
}

impl LocalPopSnapshot {
    /// Allocates a zeroed `LocalPopSnapshot` directly on the heap (0 B stack usage).
    pub fn boxed_default() -> Box<LocalPopSnapshot> {
        // SAFETY: every field in `LocalPopSnapshot` is valid when all-zero.
        unsafe { alloc_zeroed_box() }
    }

    /// Resets header, telemetry, and active slots in place without allocating.
    pub fn clear_in_place(&mut self) {
        self.ped_count = 0;
        self.veh_count = 0;
        self.pop_epoch = 0;
        self.scan_seq = 0;
        self.flags = 0;
        self.telemetry = PopFunnelCounters::default();
        self.peds.fill(PopPedSlot::default());
        self.vehs.fill(PopVehSlot::default());
    }
}

impl Default for LocalPopSnapshot {
    fn default() -> LocalPopSnapshot {
        LocalPopSnapshot {
            ped_count: 0,
            veh_count: 0,
            pop_epoch: 0,
            scan_seq: 0,
            flags: 0,
            telemetry: PopFunnelCounters::default(),
            peds: [PopPedSlot::default(); MAX_POP_PEDS],
            vehs: [PopVehSlot::default(); MAX_POP_VEHS],
        }
    }
}

/// Full-pool mirrored world population census + zone + activity snapshot written by `coop-client` (90,352 bytes).
///
/// Always allocate on the heap via [`RemotePopSnapshot::boxed_default`] and read via
/// [`Ipc::read_pop_remote_into`] / [`Ipc::read_pop_remote_boxed`] so zero bytes touch the stack.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C, align(8))]
pub struct RemotePopSnapshot {
    pub zone: ZoneControlState,
    pub activity: ActivityState,
    pub telemetry: PopFunnelCounters,
    pub peds: [PopPedSlot; MAX_POP_PEDS],
    pub vehs: [PopVehSlot; MAX_POP_VEHS],
}

impl RemotePopSnapshot {
    /// Allocates a zeroed `RemotePopSnapshot` directly on the heap (0 B stack usage).
    pub fn boxed_default() -> Box<RemotePopSnapshot> {
        // SAFETY: every field in `RemotePopSnapshot` is valid when all-zero.
        unsafe { alloc_zeroed_box() }
    }

    /// Resets zone, activity, telemetry, and active slots in place without allocating.
    pub fn clear_in_place(&mut self) {
        self.zone = ZoneControlState::default();
        self.activity = ActivityState::default();
        self.telemetry = PopFunnelCounters::default();
        self.peds.fill(PopPedSlot::default());
        self.vehs.fill(PopVehSlot::default());
    }
}

impl Default for RemotePopSnapshot {
    fn default() -> RemotePopSnapshot {
        RemotePopSnapshot {
            zone: ZoneControlState::default(),
            activity: ActivityState::default(),
            telemetry: PopFunnelCounters::default(),
            peds: [PopPedSlot::default(); MAX_POP_PEDS],
            vehs: [PopVehSlot::default(); MAX_POP_VEHS],
        }
    }
}

/// Seqlock-protected region for `T` (`size_of::<T>()` must be a multiple of 8).
#[repr(C, align(64))]
pub struct Region<T> {
    seq: AtomicU64,
    /// Auxiliary atomic control byte (on `local`: live `mute_local_input` flag).
    aux_u8: AtomicU8,
    _pad0: [u8; 7],
    /// Auxiliary atomic monotonic counter (on `local`: dead-man heartbeat for `mute_local_input`).
    aux_u64: AtomicU64,
    _pad1: [u8; 40],
    data: T,
}

impl<T: Copy> Region<T> {
    const WORDS: usize = size_of::<T>() / 8;

    fn words(&self) -> &[AtomicU64] {
        // SAFETY: `T` is `repr(C)` with 8-byte alignment and size multiple of 8.
        unsafe { std::slice::from_raw_parts((&raw const self.data).cast::<AtomicU64>(), Self::WORDS) }
    }

    pub fn write(&self, value: &T) {
        let mut s = self.seq.load(Ordering::Relaxed);
        // Take over an odd seq left by a dead writer if necessary.
        if s & 1 == 0 {
            let _ = self.seq.compare_exchange(s, s.wrapping_add(1), Ordering::AcqRel, Ordering::Relaxed);
            s = s.wrapping_add(1);
        }
        // Full AcqRel fence prevents subsequent relaxed word stores from hoisting ahead of the
        // odd sequence publication even on weakly-ordered architectures (e.g. ARM64).
        fence(Ordering::AcqRel);
        // SAFETY: reading `value` as 8-byte words (`T: Copy`, size multiple of 8).
        let src = unsafe { std::slice::from_raw_parts((value as *const T).cast::<u64>(), Self::WORDS) };
        for (dst, &word) in self.words().iter().zip(src) {
            dst.store(word, Ordering::Relaxed);
        }
        self.seq.store(s.wrapping_add(1), Ordering::Release);
    }

    /// Stack-safe seqlock read directly into a caller-owned buffer (e.g., reusable `Box<T>`).
    ///
    /// Uses **0 bytes** of stack scratch regardless of `size_of::<T>()`. Fast-paths with
    /// zero syscalls (`64` spins) when uncontended; if a live writer is mid-copy on a large
    /// `90.3 KiB` region, yields up to a bounded `1 ms` window before returning `false` so a
    /// crashed writer with an odd sequence number can never stall a caller. On `false`, `dst`
    /// may hold torn words and must be discarded (swap into active state only when `true` is
    /// returned).
    pub fn read_into(&self, dst: &mut T) -> bool {
        // SAFETY: `T` is `repr(C)` with 8-byte alignment and size multiple of 8.
        let dst_words = unsafe { std::slice::from_raw_parts_mut((dst as *mut T).cast::<u64>(), Self::WORDS) };
        let try_once = |out: &mut [u64]| -> bool {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                return false;
            }
            for (d, src) in out.iter_mut().zip(self.words()) {
                *d = src.load(Ordering::Relaxed);
            }
            fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Relaxed);
            s1 == s2
        };
        for _ in 0..64 {
            if try_once(dst_words) {
                return true;
            }
            std::hint::spin_loop();
        }
        let deadline = Instant::now() + Duration::from_micros(1_000);
        while Instant::now() < deadline {
            std::thread::yield_now();
            if try_once(dst_words) {
                return true;
            }
        }
        false
    }

    /// Stack-safe heap-allocating seqlock read (0 bytes of `T` on stack).
    ///
    /// # Safety
    /// All-zeros must be a valid bit pattern for `T`.
    unsafe fn read_boxed_zeroed(&self) -> Option<Box<T>> {
        // SAFETY: caller guarantees all-zeros is valid for `T`.
        let mut out = unsafe { alloc_zeroed_box::<T>() };
        self.read_into(&mut out).then_some(out)
    }

    pub fn read(&self) -> Option<T> {
        const {
            assert!(Self::WORDS <= 512, "Region::read is stack-buffered (<= 4 KiB); use read_into or read_boxed");
        }
        let mut raw = [0u64; 512];
        let try_once = |buf: &mut [u64]| -> bool {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                return false;
            }
            for (dst, src) in buf[..Self::WORDS].iter_mut().zip(self.words()) {
                *dst = src.load(Ordering::Relaxed);
            }
            fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Relaxed);
            s1 == s2
        };
        for _ in 0..64 {
            if try_once(&mut raw) {
                // SAFETY: `raw` holds a consistent snapshot of `T`.
                return Some(unsafe { std::ptr::read_unaligned(raw.as_ptr().cast::<T>()) });
            }
            std::hint::spin_loop();
        }
        let deadline = Instant::now() + Duration::from_micros(1_000);
        while Instant::now() < deadline {
            std::thread::yield_now();
            if try_once(&mut raw) {
                // SAFETY: `raw` holds a consistent snapshot of `T`.
                return Some(unsafe { std::ptr::read_unaligned(raw.as_ptr().cast::<T>()) });
            }
        }
        None
    }
}

/// One compressed local-space bone rotation in IPC (`bone_id`, smallest-3 `quat`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct PoseBone {
    pub bone_id: u32,
    pub quat: u32,
}

/// One full skeletal pose snapshot exchanged over shared-memory IPC (`384 B`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct PoseSlot {
    pub active: u8,
    pub player_id: u8,
    pub count: u8,
    pub _pad0: u8,
    pub time_ms: u32,
    pub age_ms: u32,
    pub root_bone_id: u32,
    pub pelvis_bone_id: u32,
    pub root_delta_mm: [i16; 3],
    pub pelvis_delta_mm: [i16; 3],
    pub bones: [PoseBone; MAX_POSE_BONES],
}

impl Default for PoseSlot {
    fn default() -> PoseSlot {
        PoseSlot {
            active: 0,
            player_id: 0,
            count: 0,
            _pad0: 0,
            time_ms: 0,
            age_ms: 0,
            root_bone_id: u32::MAX,
            pelvis_bone_id: u32::MAX,
            root_delta_mm: [0; 3],
            pelvis_delta_mm: [0; 3],
            bones: [PoseBone::default(); MAX_POSE_BONES],
        }
    }
}

/// Interpolated skeletal pose table for up to [`MAX_REMOTES`] remote players (`1536 B`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct RemotePoseTable {
    pub slots: [PoseSlot; MAX_REMOTES],
}

/// One complete vehicle visual recipe list exchanged over shared-memory IPC (`784 B`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct VehLookSlot {
    pub net_id: u32,
    pub look_hash: u32,
    /// `0` = shared vehicle (`VehicleSlot`), `1` = OneSync world/NPC vehicle (`PopVehSlot`).
    pub is_pop: u8,
    /// `0` = native 5-category fallback (additive), `1` = full fitted recipe list (diff).
    pub mode: u8,
    pub count: u16,
    pub _pad0: u32,
    pub recipes: [u32; MAX_VEH_RECIPES],
}

impl Default for VehLookSlot {
    fn default() -> VehLookSlot {
        VehLookSlot {
            net_id: 0,
            look_hash: 0,
            is_pop: 0,
            mode: 0,
            count: 0,
            _pad0: 0,
            recipes: [0; MAX_VEH_RECIPES],
        }
    }
}

impl VehLookSlot {
    pub fn new(is_pop: bool, net_id: u32, mode: u8, look_hash: u32, recipes: &[u32]) -> VehLookSlot {
        let mut slot = VehLookSlot {
            net_id,
            look_hash,
            is_pop: u8::from(is_pop),
            mode,
            count: recipes.len().min(MAX_VEH_RECIPES) as u16,
            _pad0: 0,
            recipes: [0; MAX_VEH_RECIPES],
        };
        let n = usize::from(slot.count);
        slot.recipes[..n].copy_from_slice(&recipes[..n]);
        slot
    }

    pub fn as_slice(&self) -> &[u32] {
        &self.recipes[..usize::from(self.count).min(MAX_VEH_RECIPES)]
    }
}

/// Lock-free Single-Producer Single-Consumer ring buffer of [`VehLookSlot`].
#[repr(C, align(64))]
pub struct VehLookQueue {
    head: AtomicU32,
    _pad_head: [u8; 60],
    tail: AtomicU32,
    dropped: AtomicU32,
    _pad_tail: [u8; 56],
    slots: [VehLookSlot; VEH_LOOK_QUEUE_CAP],
}

impl VehLookQueue {
    /// Pushes one vehicle recipe snapshot (producer side only).
    ///
    /// # Safety
    /// Only one thread/process may call `push` on this queue at a time.
    pub unsafe fn push(&self, slot: &VehLookSlot) -> bool {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= VEH_LOOK_QUEUE_CAP as u32 {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let idx = (head & VEH_LOOK_QUEUE_MASK) as usize;
        // SAFETY: SPSC contract guarantees consumer never reads `idx` until
        // `head` is published with `Release` below.
        unsafe {
            let dst = self.slots.as_ptr().add(idx) as *mut VehLookSlot;
            std::ptr::write_volatile(dst, *slot);
        }
        self.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }

    /// Pops the oldest vehicle recipe snapshot (consumer side only), or `None` if empty.
    ///
    /// # Safety
    /// Only one thread/process may call `pop` on this queue at a time.
    pub unsafe fn pop(&self) -> Option<VehLookSlot> {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let idx = (tail & VEH_LOOK_QUEUE_MASK) as usize;
        // SAFETY: Producer finished writing `idx` before advancing `head` with `Release`.
        let out = unsafe { std::ptr::read_volatile(self.slots.as_ptr().add(idx)) };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(out)
    }

    pub fn dropped(&self) -> u32 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Coherent authoritative story mission snapshot for both Host (Primary) and Guest (Secondary)
/// GUIs (`64` bytes, 8-byte aligned, seqlock-protected). Strictly Option B: zero cash/balance fields.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C, align(8))]
pub struct StorySnapshot {
    pub valid: u8,
    pub host_id: u8,
    pub phase: u8,
    pub last_outcome: u8,
    pub objective_active: u8,
    pub flags: u8,
    pub _pad0: [u8; 2],
    pub session_id: u32,
    pub mission_seq: u32,
    pub attempt_seq: u32,
    pub revision: u32,
    pub last_outcome_mission_seq: u32,
    pub last_outcome_attempt_seq: u32,
    pub objective_pos: [f32; 3],
    pub _reserved: [u8; 20],
}

impl Default for StorySnapshot {
    fn default() -> StorySnapshot {
        StorySnapshot {
            valid: 0,
            host_id: 0,
            phase: StoryPhase::Idle as u8,
            last_outcome: StoryOutcome::None as u8,
            objective_active: 0,
            flags: 0,
            _pad0: [0; 2],
            session_id: 0,
            mission_seq: 0,
            attempt_seq: 0,
            revision: 0,
            last_outcome_mission_seq: 0,
            last_outcome_attempt_seq: 0,
            objective_pos: [0.0; 3],
            _reserved: [0; 20],
        }
    }
}

impl StorySnapshot {
    pub fn is_valid(&self) -> bool {
        self.valid != 0
    }

    pub fn story_phase(&self) -> StoryPhase {
        StoryPhase::from_u8(self.phase).unwrap_or(StoryPhase::Idle)
    }

    pub fn story_outcome(&self) -> StoryOutcome {
        StoryOutcome::from_u8(self.last_outcome).unwrap_or(StoryOutcome::None)
    }

    pub fn objective(&self) -> Option<[f32; 3]> {
        (self.objective_active != 0 && self.objective_pos.iter().all(|c| c.is_finite())).then_some(self.objective_pos)
    }

    pub fn is_host(&self, local_player_id: u8) -> bool {
        self.valid != 0 && self.host_id != 0 && self.host_id == local_player_id
    }

    pub fn retry_armed(&self) -> bool {
        self.flags & story_flag::RETRY_ARMED != 0
    }

    pub fn host_connected(&self) -> bool {
        self.flags & story_flag::HOST_CONNECTED != 0
    }
}

/// One validated concurrent animation layer or edge record (`12` bytes, 4-byte aligned,
/// zero implicit padding — identical layout on Linux x86_64 SysV and Windows x86_64 MSVC/MinGW).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct AnimActionSlot {
    pub layer: u8,
    pub kind: u8,
    pub phase: u8,
    pub flags: u8,
    pub instance_id: u16,
    pub elapsed_ms: u16,
    pub param_hash: u32,
}

/// Local player layered animation snapshot written by `larp_coop.dll` (or QA bot)
/// and read by `coop-client` (`128` bytes, 8-byte aligned, zero implicit padding).
///
/// Setting `valid == 0` disables Option B wire emission (`0` extra wire bytes -> Fallback A).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C, align(8))]
pub struct LocalAnimSlot {
    pub valid: u8,
    pub snap_flags: u8,
    pub active_len: u8,
    pub edge_len: u8,
    pub epoch: u32,
    pub time_ms: u32,
    pub seq: u32,
    pub active: [AnimActionSlot; MAX_ANIM_LAYERS],
    pub edges: [AnimActionSlot; MAX_ANIM_EDGES],
    pub _reserved: [u8; 16],
}

impl LocalAnimSlot {
    pub fn is_valid(&self) -> bool {
        self.valid != 0
            && self.epoch != 0
            && usize::from(self.active_len) <= MAX_ANIM_LAYERS
            && usize::from(self.edge_len) <= MAX_ANIM_EDGES
    }

    pub fn active_slice(&self) -> &[AnimActionSlot] {
        &self.active[..usize::from(self.active_len).min(MAX_ANIM_LAYERS)]
    }

    pub fn edge_slice(&self) -> &[AnimActionSlot] {
        &self.edges[..usize::from(self.edge_len).min(MAX_ANIM_EDGES)]
    }
}

/// Mirrored remote peer layered animation snapshot written by `coop-client` and read by
/// `larp_coop.dll` (`128` bytes, 8-byte aligned, zero implicit padding).
///
/// When `active_peer != 0` and `valid == 0`, the remote peer is using Fallback A (Beta.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C, align(8))]
pub struct RemoteAnimSlot {
    pub active_peer: u8,
    pub valid: u8,
    pub player_id: u8,
    pub snap_flags: u8,
    pub active_len: u8,
    pub edge_len: u8,
    pub transit_ms: u16,
    pub epoch: u32,
    pub seq: u32,
    pub age_ms: u32,
    pub time_ms: u32,
    pub active: [AnimActionSlot; MAX_ANIM_LAYERS],
    pub edges: [AnimActionSlot; MAX_ANIM_EDGES],
    pub _reserved: [u8; 8],
}

impl Default for RemoteAnimSlot {
    fn default() -> RemoteAnimSlot {
        RemoteAnimSlot {
            active_peer: 0,
            valid: 0,
            player_id: 0,
            snap_flags: 0,
            active_len: 0,
            edge_len: 0,
            transit_ms: 0,
            epoch: 0,
            seq: 0,
            age_ms: u32::MAX,
            time_ms: 0,
            active: [AnimActionSlot::default(); MAX_ANIM_LAYERS],
            edges: [AnimActionSlot::default(); MAX_ANIM_EDGES],
            _reserved: [0; 8],
        }
    }
}

impl RemoteAnimSlot {
    pub fn is_valid(&self) -> bool {
        self.active_peer != 0
            && self.valid != 0
            && self.player_id != 0
            && self.epoch != 0
            && usize::from(self.active_len) <= MAX_ANIM_LAYERS
            && usize::from(self.edge_len) <= MAX_ANIM_EDGES
    }

    pub fn active_slice(&self) -> &[AnimActionSlot] {
        &self.active[..usize::from(self.active_len).min(MAX_ANIM_LAYERS)]
    }

    pub fn edge_slice(&self) -> &[AnimActionSlot] {
        &self.edges[..usize::from(self.edge_len).min(MAX_ANIM_EDGES)]
    }
}

/// Seqlock-protected table of up to [`MAX_REMOTES`] remote animation slots (`512` bytes, 8-byte aligned).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C, align(8))]
pub struct RemoteAnimTable {
    pub slots: [RemoteAnimSlot; MAX_REMOTES],
}

/// Complete shared-memory file layout (v26 — `LARPC26\0`, `75_584` B).
#[repr(C, align(64))]
pub struct IpcFile {
    pub header: Header,
    pub local: Region<LocalSnapshot>,
    pub client: Region<ClientState>,
    pub pop_local: Region<LocalPopSnapshot>,
    pub pop_remote: Region<RemotePopSnapshot>,
    pub game_to_client: SpscQueue,
    pub client_to_game: SpscQueue,
    pub pose_local: Region<PoseSlot>,
    pub pose_remote: Region<RemotePoseTable>,
    pub veh_look_g2c: VehLookQueue,
    pub veh_look_c2g: VehLookQueue,
    pub story: Region<StorySnapshot>,
    pub anim_local: Region<LocalAnimSlot>,
    pub anim_remote: Region<RemoteAnimTable>,
}

pub const FILE_SIZE: usize = size_of::<IpcFile>();
/// The Test Bot camera's largest pitch from the right stick (radians).
pub const BOT_CAM_PITCH_MAX: f32 = 0.6;

const _: () = {
    assert!(size_of::<Header>() == 192);
    assert!(align_of::<Header>() == 64);
    assert!(offset_of!(Header, bot_cam_orbit) == 92);
    assert!(offset_of!(Header, world_pop_peds_live) == 128);
    assert!(offset_of!(Header, world_pop_vehs_live) == 130);
    assert!(offset_of!(Header, world_pop_peds_registered) == 132);
    assert!(offset_of!(Header, world_pop_vehs_registered) == 134);
    assert!(offset_of!(Header, world_pop_peds_pending) == 136);
    assert!(offset_of!(Header, world_pop_vehs_pending) == 138);
    assert!(offset_of!(Header, script_veh_used) == 140);
    assert!(offset_of!(Header, script_veh_cap) == 142);
    assert!(offset_of!(Header, pending_veh_used) == 144);
    assert!(offset_of!(Header, pending_veh_cap) == 146);
    assert!(offset_of!(Header, world_pop_overflow_peds) == 148);
    assert!(offset_of!(Header, world_pop_overflow_vehs) == 150);
    assert!(offset_of!(Header, pop_epoch) == 152);
    assert!(size_of::<IpcEvent>() == 80);
    assert!(size_of::<SpscQueue>() == 10_368);
    assert!(size_of::<OutfitSnapshot>() == 528);
    assert!(size_of::<WaypointSnapshot>() == 16);
    assert!(size_of::<OwnedVehicle>() == 56);
    assert!(size_of::<LocalSnapshot>() == 1048);
    assert!(size_of::<LocalSnapshot>().is_multiple_of(8));
    assert!(size_of::<AuthoritativeWorld>() == 32);
    assert!(size_of::<RemotePlayerSlot>() == 712);
    assert!(size_of::<PartyState>() == 16);
    assert!(size_of::<VehicleSlot>() == 64);
    assert!(size_of::<ClientState>() == 3408);
    assert!(size_of::<ClientState>().is_multiple_of(8));
    // IPC v27 full-pool census layouts: exact byte-for-byte Linux/Windows ABI proofs.
    assert!(size_of::<PopPedSlot>() == 64);
    assert!(align_of::<PopPedSlot>() == 8);
    assert!(offset_of!(PopPedSlot, net_id) == 4);
    assert!(offset_of!(PopPedSlot, entity_gen) == 6);
    assert!(offset_of!(PopPedSlot, veh_net_id) == 12);
    assert!(offset_of!(PopPedSlot, variation_hash) == 20);
    assert!(offset_of!(PopPedSlot, model_hash) == 24);
    assert!(offset_of!(PopPedSlot, pos) == 32);
    assert!(offset_of!(PopPedSlot, age_ms) == 60);
    assert!(size_of::<PopVehSlot>() == 64);
    assert!(align_of::<PopVehSlot>() == 8);
    assert!(offset_of!(PopVehSlot, net_id) == 4);
    assert!(offset_of!(PopVehSlot, entity_gen) == 6);
    assert!(offset_of!(PopVehSlot, priority_tier) == 10);
    assert!(offset_of!(PopVehSlot, pop_type) == 11);
    assert!(offset_of!(PopVehSlot, look_hash) == 12);
    assert!(offset_of!(PopVehSlot, model_hash) == 16);
    assert!(offset_of!(PopVehSlot, age_ms) == 60);
    assert!(size_of::<ZoneControlState>() == 16);
    assert!(offset_of!(ZoneControlState, ped_count) == 8);
    assert!(offset_of!(ZoneControlState, veh_count) == 10);
    assert!(offset_of!(ZoneControlState, pop_epoch) == 12);
    assert!(size_of::<PopFunnelCounters>() == 128);
    assert!(align_of::<PopFunnelCounters>() == 8);
    assert!(size_of::<ActivityState>() == 96);
    assert!(size_of::<LocalPopSnapshot>() == 90_256);
    assert!(align_of::<LocalPopSnapshot>() == 8);
    assert!(size_of::<LocalPopSnapshot>().is_multiple_of(8));
    assert!(offset_of!(LocalPopSnapshot, telemetry) == 16);
    assert!(offset_of!(LocalPopSnapshot, peds) == 144);
    assert!(offset_of!(LocalPopSnapshot, vehs) == 41_104);
    assert!(size_of::<RemotePopSnapshot>() == 90_352);
    assert!(align_of::<RemotePopSnapshot>() == 8);
    assert!(size_of::<RemotePopSnapshot>().is_multiple_of(8));
    assert!(offset_of!(RemotePopSnapshot, telemetry) == 112);
    assert!(offset_of!(RemotePopSnapshot, peds) == 240);
    assert!(offset_of!(RemotePopSnapshot, vehs) == 41_200);
    assert!(size_of::<PoseBone>() == 8);
    assert!(size_of::<PoseSlot>() == 384);
    assert!(size_of::<PoseSlot>().is_multiple_of(8));
    assert!(size_of::<RemotePoseTable>() == 1536);
    assert!(size_of::<RemotePoseTable>().is_multiple_of(8));
    // Stack-buffered `Region::read` payloads strictly <= 4 KiB; large pop snapshots use heap `read_into`/`read_boxed`.
    assert!(size_of::<ClientState>() <= 4096 && size_of::<LocalSnapshot>() <= 4096);
    assert!(size_of::<PoseSlot>() <= 4096 && size_of::<RemotePoseTable>() <= 4096);
    assert!(offset_of!(IpcFile, header) == 0);
    assert!(offset_of!(IpcFile, local) == 192);
    assert!(offset_of!(IpcFile, client) == 1_344);
    assert!(offset_of!(IpcFile, pop_local) == 4_864);
    assert!(offset_of!(IpcFile, pop_remote) == 95_232);
    assert!(offset_of!(IpcFile, game_to_client) == 185_664);
    assert!(offset_of!(IpcFile, client_to_game) == 196_032);
    assert!(offset_of!(IpcFile, pose_local) == 206_400);
    assert!(offset_of!(IpcFile, pose_remote) == 206_848);
    assert!(size_of::<VehLookSlot>() == 784);
    assert!(size_of::<VehLookSlot>().is_multiple_of(8));
    assert!(size_of::<VehLookQueue>() == 50_304);
    assert!(offset_of!(IpcFile, veh_look_g2c) == 208_448);
    assert!(offset_of!(IpcFile, veh_look_c2g) == 258_752);
    assert!(size_of::<StorySnapshot>() == 64);
    assert!(align_of::<StorySnapshot>() == 8);
    assert!(size_of::<StorySnapshot>().is_multiple_of(8));
    assert!(size_of::<StorySnapshot>() <= 4096);
    assert!(offset_of!(StorySnapshot, valid) == 0);
    assert!(offset_of!(StorySnapshot, host_id) == 1);
    assert!(offset_of!(StorySnapshot, phase) == 2);
    assert!(offset_of!(StorySnapshot, last_outcome) == 3);
    assert!(offset_of!(StorySnapshot, objective_active) == 4);
    assert!(offset_of!(StorySnapshot, flags) == 5);
    assert!(offset_of!(StorySnapshot, session_id) == 8);
    assert!(offset_of!(StorySnapshot, mission_seq) == 12);
    assert!(offset_of!(StorySnapshot, attempt_seq) == 16);
    assert!(offset_of!(StorySnapshot, revision) == 20);
    assert!(offset_of!(StorySnapshot, last_outcome_mission_seq) == 24);
    assert!(offset_of!(StorySnapshot, last_outcome_attempt_seq) == 28);
    assert!(offset_of!(StorySnapshot, objective_pos) == 32);
    assert!(offset_of!(StorySnapshot, _reserved) == 44);
    assert!(offset_of!(IpcFile, story) == 309_056);
    // Option B animation regions preserved byte-for-byte.
    assert!(size_of::<AnimActionSlot>() == 12);
    assert!(align_of::<AnimActionSlot>() == 4);
    assert!(offset_of!(AnimActionSlot, layer) == 0);
    assert!(offset_of!(AnimActionSlot, kind) == 1);
    assert!(offset_of!(AnimActionSlot, phase) == 2);
    assert!(offset_of!(AnimActionSlot, flags) == 3);
    assert!(offset_of!(AnimActionSlot, instance_id) == 4);
    assert!(offset_of!(AnimActionSlot, elapsed_ms) == 6);
    assert!(offset_of!(AnimActionSlot, param_hash) == 8);
    assert!(size_of::<LocalAnimSlot>() == 128);
    assert!(align_of::<LocalAnimSlot>() == 8);
    assert!(size_of::<LocalAnimSlot>().is_multiple_of(8));
    assert!(size_of::<LocalAnimSlot>() <= 4096);
    assert!(offset_of!(LocalAnimSlot, valid) == 0);
    assert!(offset_of!(LocalAnimSlot, snap_flags) == 1);
    assert!(offset_of!(LocalAnimSlot, active_len) == 2);
    assert!(offset_of!(LocalAnimSlot, edge_len) == 3);
    assert!(offset_of!(LocalAnimSlot, epoch) == 4);
    assert!(offset_of!(LocalAnimSlot, time_ms) == 8);
    assert!(offset_of!(LocalAnimSlot, seq) == 12);
    assert!(offset_of!(LocalAnimSlot, active) == 16);
    assert!(offset_of!(LocalAnimSlot, edges) == 64);
    assert!(offset_of!(LocalAnimSlot, _reserved) == 112);
    assert!(size_of::<RemoteAnimSlot>() == 128);
    assert!(align_of::<RemoteAnimSlot>() == 8);
    assert!(offset_of!(RemoteAnimSlot, active_peer) == 0);
    assert!(offset_of!(RemoteAnimSlot, valid) == 1);
    assert!(offset_of!(RemoteAnimSlot, player_id) == 2);
    assert!(offset_of!(RemoteAnimSlot, snap_flags) == 3);
    assert!(offset_of!(RemoteAnimSlot, active_len) == 4);
    assert!(offset_of!(RemoteAnimSlot, edge_len) == 5);
    assert!(offset_of!(RemoteAnimSlot, transit_ms) == 6);
    assert!(offset_of!(RemoteAnimSlot, epoch) == 8);
    assert!(offset_of!(RemoteAnimSlot, seq) == 12);
    assert!(offset_of!(RemoteAnimSlot, age_ms) == 16);
    assert!(offset_of!(RemoteAnimSlot, time_ms) == 20);
    assert!(offset_of!(RemoteAnimSlot, active) == 24);
    assert!(offset_of!(RemoteAnimSlot, edges) == 72);
    assert!(offset_of!(RemoteAnimSlot, _reserved) == 120);
    assert!(size_of::<RemoteAnimTable>() == 512);
    assert!(align_of::<RemoteAnimTable>() == 8);
    assert!(size_of::<RemoteAnimTable>().is_multiple_of(8));
    assert!(size_of::<RemoteAnimTable>() <= 4096);
    assert!(size_of::<Region<LocalAnimSlot>>() == 192);
    assert!(size_of::<Region<RemoteAnimTable>>() == 576);
    assert!(offset_of!(IpcFile, anim_local) == 309_184);
    assert!(offset_of!(IpcFile, anim_remote) == 309_376);
    assert!(FILE_SIZE == 309_952);
    // `scenario_hash` reuses the 4-byte pad right after `deck_offset`; v23 appends `tasks` to both records.
    assert!(offset_of!(LocalSnapshot, scenario_hash) == offset_of!(LocalSnapshot, deck_offset) + 12);
    assert!(offset_of!(LocalSnapshot, owned) == offset_of!(LocalSnapshot, scenario_hash) + 4);
    assert!(offset_of!(RemotePlayerSlot, scenario_hash) == offset_of!(RemotePlayerSlot, deck_offset) + 12);
    assert!(offset_of!(RemotePlayerSlot, tasks) == offset_of!(RemotePlayerSlot, scenario_hash) + 4);
    assert!(size_of::<TaskSigSlot>() == 26);
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    Created,
    Attached,
    ResetVersion(u32),
}

/// Mapped handle to the v24 shared-memory file.
pub struct Ipc {
    map: platform::Mapping,
    opened: Opened,
    path: PathBuf,
}

// SAFETY: `Ipc` wraps a process-wide shared mapping whose fields are synchronized
// exclusively through atomics, seqlocks, and SPSC queues.
unsafe impl Send for Ipc {}
unsafe impl Sync for Ipc {}

impl Ipc {
    /// Opens or creates the IPC file, initializing the v21 header when new or upgrading an old version.
    pub fn open(path: &Path) -> io::Result<Ipc> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let map = platform::Mapping::open(path, FILE_SIZE)?;
        // SAFETY: mapping is `FILE_SIZE` bytes, page-aligned (>= 64 B).
        let file = unsafe { &*map.ptr().cast::<IpcFile>() };
        let opened = if file.header.magic == MAGIC && file.header.version == VERSION && file.header.struct_size == FILE_SIZE as u32 {
            Opened::Attached
        } else {
            let old = if file.header.magic == MAGIC { Some(file.header.version) } else { None };
            // SAFETY: fresh or version-mismatched file; zeroing whole layout before publishing header.
            unsafe {
                std::ptr::write_bytes(map.ptr(), 0, FILE_SIZE);
                let hdr = &mut *map.ptr().cast::<Header>();
                hdr.version = VERSION;
                hdr.struct_size = FILE_SIZE as u32;
                hdr.feature_flags.store(feature::DEFAULT, Ordering::Relaxed);
                hdr.ped_pool_pct.store(POOL_PCT_UNKNOWN, Ordering::Relaxed);
                hdr.veh_pool_pct.store(POOL_PCT_UNKNOWN, Ordering::Relaxed);
                hdr.alloc_frag_pct.store(POOL_PCT_UNKNOWN, Ordering::Relaxed);
                hdr.alloc_list_ok.store(1, Ordering::Relaxed);
                hdr.session_flags.store(session_flag::DEFAULT, Ordering::Relaxed);
                fence(Ordering::Release);
                hdr.magic = MAGIC;
            }
            match old {
                Some(v) => Opened::ResetVersion(v),
                None => Opened::Created,
            }
        };
        Ok(Ipc { map, opened, path: path.to_path_buf() })
    }

    /// Opens an existing IPC file without creating or resetting it.
    pub fn open_existing(path: &Path) -> io::Result<Ipc> {
        let meta = std::fs::metadata(path)?;
        if meta.len() < FILE_SIZE as u64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "IPC file smaller than v25 layout"));
        }
        let map = platform::Mapping::open(path, FILE_SIZE)?;
        // SAFETY: mapping is valid for `FILE_SIZE`.
        let file = unsafe { &*map.ptr().cast::<IpcFile>() };
        if file.header.magic != MAGIC || file.header.version != VERSION || file.header.struct_size != FILE_SIZE as u32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected IPC header (v{}, {} bytes)", file.header.version, file.header.struct_size),
            ));
        }
        Ok(Ipc { map, opened: Opened::Attached, path: path.to_path_buf() })
    }

    /// Path of the mapped IPC file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn opened(&self) -> Opened {
        self.opened
    }

    fn file(&self) -> &IpcFile {
        // SAFETY: valid for the lifetime of `self.map`.
        unsafe { &*self.map.ptr().cast::<IpcFile>() }
    }

    pub fn header_raw(&self) -> &Header {
        &self.file().header
    }

    pub fn header(&self) -> HeaderSnapshot {
        let h = &self.file().header;
        HeaderSnapshot {
            magic: h.magic,
            version: h.version,
            struct_size: h.struct_size,
            game_heartbeat: h.game_heartbeat.load(Ordering::Acquire),
            client_heartbeat: h.client_heartbeat.load(Ordering::Acquire),
            feature_flags: h.feature_flags.load(Ordering::Acquire),
            game_pid: h.game_pid.load(Ordering::Relaxed),
            client_pid: h.client_pid.load(Ordering::Relaxed),
            server_tick: h.server_tick.load(Ordering::Relaxed),
            rtt_ms: h.rtt_ms.load(Ordering::Relaxed),
            interp_delay_ms: h.interp_delay_ms.load(Ordering::Relaxed),
            server_connected: h.server_connected.load(Ordering::Acquire) != 0,
            local_player_id: h.local_player_id.load(Ordering::Acquire),
            assigned_role: h.assigned_role.load(Ordering::Acquire),
            remote_count: h.remote_count.load(Ordering::Acquire),
            ped_pool_pct: h.ped_pool_pct.load(Ordering::Relaxed),
            veh_pool_pct: h.veh_pool_pct.load(Ordering::Relaxed),
            veh_guard_armed: h.veh_guard_armed.load(Ordering::Relaxed) != 0,
            attach_state: AttachState::from_u8(h.attach_state.load(Ordering::Acquire)),
            vehicle_count: h.vehicle_count.load(Ordering::Relaxed),
            local_revive: h.local_revive.load(Ordering::Relaxed),
            revive_pct: h.revive_pct.load(Ordering::Relaxed),
            party_wanted: h.party_wanted.load(Ordering::Relaxed),
            alloc_frag_pct: h.alloc_frag_pct.load(Ordering::Relaxed),
            alloc_list_ok: h.alloc_list_ok.load(Ordering::Relaxed) != 0,
            pop_profile: h.pop_profile.load(Ordering::Relaxed),
            zone_role: h.zone_role.load(Ordering::Relaxed),
            world_pop_peds_live: h.world_pop_peds_live.load(Ordering::Relaxed),
            world_pop_vehs_live: h.world_pop_vehs_live.load(Ordering::Relaxed),
            world_pop_peds_registered: h.world_pop_peds_registered.load(Ordering::Relaxed),
            world_pop_vehs_registered: h.world_pop_vehs_registered.load(Ordering::Relaxed),
            world_pop_peds_pending: h.world_pop_peds_pending.load(Ordering::Relaxed),
            world_pop_vehs_pending: h.world_pop_vehs_pending.load(Ordering::Relaxed),
            script_veh_used: h.script_veh_used.load(Ordering::Relaxed),
            script_veh_cap: h.script_veh_cap.load(Ordering::Relaxed),
            pending_veh_used: h.pending_veh_used.load(Ordering::Relaxed),
            pending_veh_cap: h.pending_veh_cap.load(Ordering::Relaxed),
            world_pop_overflow_peds: h.world_pop_overflow_peds.load(Ordering::Relaxed),
            world_pop_overflow_vehs: h.world_pop_overflow_vehs.load(Ordering::Relaxed),
            pop_epoch: h.pop_epoch.load(Ordering::Relaxed),
            pop_pool_hits: h.pop_pool_hits.load(Ordering::Relaxed),
            activity_state: h.activity_state.load(Ordering::Relaxed),
            activity_kind: h.activity_kind.load(Ordering::Relaxed),
            activity_progress_pct: h.activity_progress_pct.load(Ordering::Relaxed),
            activity_timer_sec: h.activity_timer_sec.load(Ordering::Relaxed),
            activity_score: h.activity_score.load(Ordering::Relaxed),
            friendly_fire: self.friendly_fire(),
            nameplates_enabled: self.nameplates_enabled(),
        }
    }

    pub fn read_local(&self) -> Option<LocalSnapshot> {
        self.file().local.read()
    }

    pub fn write_local(&self, value: &LocalSnapshot) {
        self.file().local.write(value);
    }

    pub fn read_client(&self) -> Option<ClientState> {
        self.file().client.read()
    }

    pub fn write_client(&self, value: &ClientState) {
        self.file().client.write(value);
    }

    /// Stack-safe seqlock read of `LocalPopSnapshot` directly into a caller-owned heap buffer (`0 B` stack).
    pub fn read_pop_local_into(&self, dst: &mut LocalPopSnapshot) -> bool {
        self.file().pop_local.read_into(dst)
    }

    /// Stack-safe heap-allocating seqlock read of `LocalPopSnapshot` (`0 B` stack).
    pub fn read_pop_local_boxed(&self) -> Option<Box<LocalPopSnapshot>> {
        // SAFETY: all-zeros is valid for `LocalPopSnapshot`.
        unsafe { self.file().pop_local.read_boxed_zeroed() }
    }

    pub fn write_pop_local(&self, value: &LocalPopSnapshot) {
        self.file().pop_local.write(value);
    }

    /// Stack-safe seqlock read of `RemotePopSnapshot` directly into a caller-owned heap buffer (`0 B` stack).
    pub fn read_pop_remote_into(&self, dst: &mut RemotePopSnapshot) -> bool {
        self.file().pop_remote.read_into(dst)
    }

    /// Stack-safe heap-allocating seqlock read of `RemotePopSnapshot` (`0 B` stack).
    pub fn read_pop_remote_boxed(&self) -> Option<Box<RemotePopSnapshot>> {
        // SAFETY: all-zeros is valid for `RemotePopSnapshot`.
        unsafe { self.file().pop_remote.read_boxed_zeroed() }
    }

    pub fn write_pop_remote(&self, value: &RemotePopSnapshot) {
        self.file().pop_remote.write(value);
    }

    pub fn read_local_pose(&self) -> Option<PoseSlot> {
        self.file().pose_local.read()
    }

    pub fn write_local_pose(&self, value: &PoseSlot) {
        self.file().pose_local.write(value);
    }

    pub fn read_remote_poses(&self) -> Option<RemotePoseTable> {
        self.file().pose_remote.read()
    }

    pub fn write_remote_poses(&self, value: &RemotePoseTable) {
        self.file().pose_remote.write(value);
    }

    pub fn read_story(&self) -> Option<StorySnapshot> {
        self.file().story.read()
    }

    pub fn write_story(&self, value: &StorySnapshot) {
        self.file().story.write(value);
    }

    pub fn read_local_anim(&self) -> Option<LocalAnimSlot> {
        self.file().anim_local.read()
    }

    pub fn write_local_anim(&self, value: &LocalAnimSlot) {
        self.file().anim_local.write(value);
    }

    pub fn read_remote_anim(&self) -> Option<RemoteAnimTable> {
        self.file().anim_remote.read()
    }

    pub fn write_remote_anim(&self, value: &RemoteAnimTable) {
        self.file().anim_remote.write(value);
    }

    /// Game -> client: enqueue one vehicle recipe appearance snapshot.
    ///
    /// # Safety
    /// Producer side (`larp_coop.dll` script thread) only.
    pub unsafe fn push_veh_look_to_client(&self, slot: &VehLookSlot) -> bool {
        // SAFETY: caller upholds SPSC producer contract.
        unsafe { self.file().veh_look_g2c.push(slot) }
    }

    /// Game -> client: pop the oldest vehicle recipe appearance snapshot.
    ///
    /// # Safety
    /// Consumer side (`coop-client`) only.
    pub unsafe fn pop_veh_look_from_game(&self) -> Option<VehLookSlot> {
        // SAFETY: caller upholds SPSC consumer contract.
        unsafe { self.file().veh_look_g2c.pop() }
    }

    /// Client -> game: enqueue one remote vehicle recipe appearance snapshot.
    ///
    /// # Safety
    /// Producer side (`coop-client`) only.
    pub unsafe fn push_veh_look_to_game(&self, slot: &VehLookSlot) -> bool {
        // SAFETY: caller upholds SPSC producer contract.
        unsafe { self.file().veh_look_c2g.push(slot) }
    }

    /// Client -> game: pop the oldest remote vehicle recipe appearance snapshot.
    ///
    /// # Safety
    /// Consumer side (`larp_coop.dll` script thread) only.
    pub unsafe fn pop_veh_look_from_client(&self) -> Option<VehLookSlot> {
        // SAFETY: caller upholds SPSC consumer contract.
        unsafe { self.file().veh_look_c2g.pop() }
    }

    /// Submits a launcher co-op activity command through the header atomic mailbox
    /// (preserves strict SPSC ownership on `game_to_client`).
    pub fn submit_activity_cmd(&self, action: u8, kind: u8, param: u16) {
        let h = &self.file().header;
        let packed = u32::from(action) | (u32::from(kind) << 8) | (u32::from(param) << 16);
        h.activity_cmd_packed.store(packed, Ordering::Relaxed);
        h.activity_cmd_seq.fetch_add(1, Ordering::Release);
    }

    /// Sets the Test Bot camera orbit (radians, clamped to `±PI` yaw and `±0.6` pitch).
    pub fn set_bot_cam_orbit(&self, yaw: f32, pitch: f32) {
        let to_mrad = |v: f32, lim: f32| (v.clamp(-lim, lim) * 1000.0).round() as i16 as u16;
        let packed = u32::from(to_mrad(yaw, std::f32::consts::PI)) | u32::from(to_mrad(pitch, BOT_CAM_PITCH_MAX)) << 16;
        self.file().header.bot_cam_orbit.store(packed, Ordering::Relaxed);
    }

    /// The Test Bot camera orbit `(yaw, pitch)` in radians (`(0, 0)` when centred).
    pub fn bot_cam_orbit(&self) -> (f32, f32) {
        let packed = self.file().header.bot_cam_orbit.load(Ordering::Relaxed);
        let from_mrad = |v: u16| f32::from(v as i16) / 1000.0;
        (from_mrad(packed as u16), from_mrad((packed >> 16) as u16))
    }

    /// Polls the launcher activity command mailbox; returns `Some((new_seq, action, kind, param))`
    /// when `activity_cmd_seq` differs from `last_seq`.
    pub fn poll_activity_cmd(&self, last_seq: u32) -> Option<(u32, u8, u8, u16)> {
        let h = &self.file().header;
        let seq = h.activity_cmd_seq.load(Ordering::Acquire);
        if seq == last_seq {
            return None;
        }
        let packed = h.activity_cmd_packed.load(Ordering::Relaxed);
        let action = (packed & 0xff) as u8;
        let kind = ((packed >> 8) & 0xff) as u8;
        let param = ((packed >> 16) & 0xffff) as u16;
        Some((seq, action, kind, param))
    }

    /// Submits a local Co-op Trainer sandbox command (`sandbox::CMD_*` + 64-bit argument)
    /// through the header atomic mailbox; `coop-client` bridges it onto `client_to_game`.
    pub fn submit_sandbox_cmd(&self, cmd: u8, arg: u64) {
        let h = &self.file().header;
        h.sandbox_cmd_arg.store(arg, Ordering::Relaxed);
        h.sandbox_cmd_op.store(u32::from(cmd), Ordering::Relaxed);
        h.sandbox_cmd_seq.fetch_add(1, Ordering::Release);
    }

    /// Polls the launcher sandbox command mailbox; returns `Some((new_seq, cmd, arg))`.
    pub fn poll_sandbox_cmd(&self, last_seq: u32) -> Option<(u32, u8, u64)> {
        let h = &self.file().header;
        let seq = h.sandbox_cmd_seq.load(Ordering::Acquire);
        if seq == last_seq {
            return None;
        }
        let cmd = (h.sandbox_cmd_op.load(Ordering::Relaxed) & 0xff) as u8;
        let arg = h.sandbox_cmd_arg.load(Ordering::Relaxed);
        Some((seq, cmd, arg))
    }

    /// Reads live session option flags, applying defaults if uninitialized (`0`) on a legacy v22 file.
    fn session_flags_effective(&self) -> u8 {
        let raw = self.file().header.session_flags.load(Ordering::Acquire);
        if raw & session_flag::INITIALIZED == 0 {
            session_flag::DEFAULT
        } else {
            raw
        }
    }

    fn set_session_flag(&self, bit: u8, on: bool) {
        let atom = &self.file().header.session_flags;
        let mut cur = atom.load(Ordering::Relaxed);
        loop {
            let base = if cur & session_flag::INITIALIZED == 0 { session_flag::DEFAULT } else { cur };
            let next = if on {
                (base | bit) | session_flag::INITIALIZED
            } else {
                (base & !bit) | session_flag::INITIALIZED
            };
            match atom.compare_exchange_weak(cur, next, Ordering::Release, Ordering::Relaxed) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Whether server-authoritative Friendly Fire (PvP player damage) is enabled.
    pub fn friendly_fire(&self) -> bool {
        self.session_flags_effective() & session_flag::FRIENDLY_FIRE != 0
    }

    /// Updates the mirrored Friendly Fire flag in the IPC header.
    pub fn set_friendly_fire(&self, on: bool) {
        self.set_session_flag(session_flag::FRIENDLY_FIRE, on);
    }

    /// Whether floating 3D teammate nameplates are enabled in-game.
    pub fn nameplates_enabled(&self) -> bool {
        self.session_flags_effective() & session_flag::NAMEPLATES != 0
    }

    /// Updates the floating 3D teammate nameplates toggle in the IPC header.
    pub fn set_nameplates_enabled(&self, on: bool) {
        self.set_session_flag(session_flag::NAMEPLATES, on);
    }

    /// Submits an authoritative Co-op Trainer world clock/weather/friendly-fire override through the
    /// header atomic mailbox; `coop-client` forwards it reliably to `coop-server` (`AdminWorld`).
    pub fn submit_world_cmd(
        &self,
        clock_hour: Option<u8>,
        clock_minute: Option<u8>,
        freeze_clock: Option<bool>,
        weather_hash: Option<u32>,
        friendly_fire: Option<bool>,
    ) {
        let h = &self.file().header;
        let mut mask = 0u32;
        if clock_hour.is_some() {
            mask |= 1 << 0;
        }
        if clock_minute.is_some() {
            mask |= 1 << 1;
        }
        if let Some(frozen) = freeze_clock {
            mask |= 1 << 2;
            if frozen {
                mask |= 1 << 3;
            }
        }
        if weather_hash.is_some() {
            mask |= 1 << 4;
        }
        if let Some(ff) = friendly_fire {
            mask |= 1 << 5;
            if ff {
                mask |= 1 << 6;
            }
        }
        let packed = mask
            | (u32::from(clock_hour.unwrap_or(0) % 24) << 8)
            | (u32::from(clock_minute.unwrap_or(0) % 60) << 16);
        h.world_cmd_clock.store(packed, Ordering::Relaxed);
        h.world_cmd_weather.store(weather_hash.unwrap_or(0), Ordering::Relaxed);
        h.world_cmd_seq.fetch_add(1, Ordering::Release);
    }

    /// Polls the launcher/in-game world override mailbox; returns [`WorldCmd`] when `world_cmd_seq` differs.
    pub fn poll_world_cmd(&self, last_seq: u32) -> Option<WorldCmd> {
        let h = &self.file().header;
        let seq = h.world_cmd_seq.load(Ordering::Acquire);
        if seq == last_seq {
            return None;
        }
        let packed = h.world_cmd_clock.load(Ordering::Relaxed);
        let weather = h.world_cmd_weather.load(Ordering::Relaxed);
        let mask = packed & 0xff;
        let clock_hour = (mask & (1 << 0) != 0).then_some(((packed >> 8) & 0xff) as u8 % 24);
        let clock_minute = (mask & (1 << 1) != 0).then_some(((packed >> 16) & 0xff) as u8 % 60);
        let freeze_clock = (mask & (1 << 2) != 0).then_some(mask & (1 << 3) != 0);
        let weather_hash = (mask & (1 << 4) != 0).then_some(weather);
        let friendly_fire = (mask & (1 << 5) != 0).then_some(mask & (1 << 6) != 0);
        Some(WorldCmd { seq, clock_hour, clock_minute, freeze_clock, weather_hash, friendly_fire })
    }

    pub fn game_to_client(&self) -> &SpscQueue {
        &self.file().game_to_client
    }

    pub fn client_to_game(&self) -> &SpscQueue {
        &self.file().client_to_game
    }

    /// Sets or clears the live `mute_local_input` flag in shared memory.
    ///
    /// When `muted` is `true`, advances a monotonic dead-man heartbeat counter
    /// so `larp_coop.dll` can verify the controller is still alive and
    /// automatically restore local controls within [`CONTROL_MUTE_TIMEOUT_MS`]
    /// if the controller ever exits or crashes.
    pub fn set_mute_local_input(&self, muted: bool) {
        let loc = &self.file().local;
        if muted {
            let prev = loc.aux_u64.fetch_add(1, Ordering::Release);
            if prev == u64::MAX {
                loc.aux_u64.fetch_add(1, Ordering::Release);
            }
            loc.aux_u8.store(1, Ordering::Release);
        } else {
            loc.aux_u8.store(0, Ordering::Release);
        }
    }

    /// Reads `(muted, heartbeat)` for the live local-input mute control.
    pub fn mute_local_input_raw(&self) -> (bool, u64) {
        let loc = &self.file().local;
        let flag = loc.aux_u8.load(Ordering::Acquire) != 0;
        let hb = loc.aux_u64.load(Ordering::Acquire);
        (flag, hb)
    }
}

/// Default shared-memory file path (`LARP_COOP_IPC` env var if set, else temp dir).
/// Returns an explicit IPC file path when configured via [`ENV_PATH_ALT`] or [`ENV_PATH`].
pub fn explicit_env_path() -> Option<PathBuf> {
    std::env::var_os(ENV_PATH_ALT)
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os(ENV_PATH).filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

pub fn default_path() -> PathBuf {
    if let Some(p) = explicit_env_path() {
        return p;
    }
    #[cfg(windows)]
    {
        let wine_tmp = Path::new(r"Z:\tmp");
        if wine_tmp.is_dir() {
            return wine_tmp.join(FILE_NAME);
        }
    }
    std::env::temp_dir().join(FILE_NAME)
}

/// Writes UTF-8 `s` into a fixed NUL-terminated buffer without splitting a code point.
pub fn put_str(dst: &mut [u8], s: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let mut cut = s.len().min(dst.len() - 1);
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    dst[..cut].copy_from_slice(&s.as_bytes()[..cut]);
}

/// Reads a NUL-terminated UTF-8 string from a fixed buffer.
pub fn get_str(src: &[u8]) -> String {
    let end = src.iter().position(|&b| b == 0).unwrap_or(src.len());
    String::from_utf8_lossy(&src[..end]).into_owned()
}

/// Tracks whether a monotonic heartbeat counter moved within `fresh_ms`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Liveness {
    last: u64,
    changed_at: Option<std::time::Instant>,
}

impl Liveness {
    pub const fn new() -> Liveness {
        Liveness { last: 0, changed_at: None }
    }

    pub fn observe(&mut self, counter: u64, fresh_ms: u64) -> bool {
        let now = std::time::Instant::now();
        if counter != self.last {
            self.last = counter;
            self.changed_at = Some(now);
        }
        counter != 0 && self.changed_at.is_some_and(|t| now.duration_since(t).as_millis() as u64 <= fresh_ms)
    }
}

/// Dead-man switch guarding local-player gamepad muting (`mute_local_input`).
///
/// Automatically restores local player controls if:
/// - `flag` is cleared (`false`),
/// - `client_live` drops (`false`),
/// - the monotonic heartbeat stops advancing for longer than `timeout_ms`, or
/// - a stale `flag = true` was left behind before this guard started (requires
///   at least one live heartbeat increment before activating).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct InputMuteGuard {
    initialized: bool,
    last_hb: u64,
    last_change_ms: Option<f64>,
    active: bool,
}

impl InputMuteGuard {
    pub fn step(&mut self, flag: bool, hb: u64, client_live: bool, now_ms: f64, timeout_ms: f64) -> bool {
        if !flag || !client_live || hb == 0 {
            self.initialized = true;
            self.last_hb = hb;
            self.last_change_ms = None;
            self.active = false;
            return false;
        }
        if !self.initialized {
            self.initialized = true;
            self.last_hb = hb;
            self.last_change_ms = None;
            self.active = false;
            return false;
        }
        if hb != self.last_hb {
            self.last_hb = hb;
            self.last_change_ms = Some(now_ms);
            self.active = true;
        } else if self.last_change_ms.is_none_or(|t| now_ms < t || now_ms - t > timeout_ms) {
            self.active = false;
        }
        self.active
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn reset(&mut self) {
        *self = InputMuteGuard::default();
    }
}

#[cfg(unix)]
mod platform {
    use std::io;
    use std::os::fd::AsRawFd;
    use std::path::Path;

    pub struct Mapping {
        ptr: *mut u8,
        len: usize,
        _file: std::fs::File,
    }

    impl Mapping {
        pub fn open(path: &Path, len: usize) -> io::Result<Mapping> {
            let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
            if file.metadata()?.len() < len as u64 {
                file.set_len(len as u64)?;
            }
            // SAFETY: shared mapping of `len` bytes from an open file of at least `len` bytes.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            Ok(Mapping { ptr: ptr.cast(), len, _file: file })
        }

        pub fn ptr(&self) -> *mut u8 {
            self.ptr
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: owned mapping.
            unsafe { libc::munmap(self.ptr.cast(), self.len) };
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::{
        InitializeSecurityDescriptor, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SetSecurityDescriptorDacl,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_ALWAYS,
    };
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE,
        UnmapViewOfFile,
    };

    const SD_REVISION: u32 = 1;

    pub struct Mapping {
        ptr: *mut u8,
        mapping: HANDLE,
        _file: std::fs::File,
    }

    impl Mapping {
        pub fn open(path: &Path, len: usize) -> io::Result<Mapping> {
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            // Build a permissive null-DACL security descriptor so `coop-client.exe`,
            // `coop-launcher.exe`, and `larp.exe` (`larp_coop.dll`) can always share
            // the IPC mapping even across UAC elevation or restricted token levels.
            let mut sd: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
            let sa_opt = unsafe {
                let sd_ptr = (&raw mut sd).cast();
                if InitializeSecurityDescriptor(sd_ptr, SD_REVISION) != 0
                    && SetSecurityDescriptorDacl(sd_ptr, 1, std::ptr::null(), 0) != 0
                {
                    Some(SECURITY_ATTRIBUTES {
                        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                        lpSecurityDescriptor: sd_ptr,
                        bInheritHandle: 0,
                    })
                } else {
                    None
                }
            };
            let sa_ptr: *const SECURITY_ATTRIBUTES = sa_opt.as_ref().map_or(std::ptr::null(), |sa| &raw const *sa);

            let open_once = || unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    sa_ptr,
                    OPEN_ALWAYS,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            };

            let mut handle = open_once();
            if handle == INVALID_HANDLE_VALUE {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) && std::fs::remove_file(path).is_ok() {
                    handle = open_once();
                    if handle == INVALID_HANDLE_VALUE {
                        return Err(io::Error::last_os_error());
                    }
                } else {
                    return Err(err);
                }
            }
            // SAFETY: owned file handle.
            let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
            if file.metadata()?.len() < len as u64 {
                file.set_len(len as u64)?;
            }
            // SAFETY: file mapping of `len` bytes.
            let mapping = unsafe { CreateFileMappingW(handle, sa_ptr, PAGE_READWRITE, 0, len as u32, std::ptr::null()) };
            if mapping.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: mapped view of `len` bytes.
            let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, len) };
            if view.Value.is_null() {
                let e = io::Error::last_os_error();
                // SAFETY: owned handle.
                unsafe { CloseHandle(mapping) };
                return Err(e);
            }
            Ok(Mapping { ptr: view.Value.cast(), mapping, _file: file })
        }

        pub fn ptr(&self) -> *mut u8 {
            self.ptr
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: owned view and mapping handle.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.ptr.cast() });
                CloseHandle(self.mapping);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v28_layout_and_feature_flags_are_exact() {
        assert_eq!(MAGIC, *b"LARPC28\0");
        assert_eq!(VERSION, 28);
        assert_eq!(FILE_SIZE, 309_952);
        let ev = IpcEvent::vehicle_damage(true, 42, -120, 640, 720, 810, 0x05, 0x0a, 0x01, 145, 3, 0x32, 7);
        let (pop, nid, eng, body, pet, ent, tyr, win, brk, dirt, ep, open, lock) = ev.decode_vehicle_damage();
        assert_eq!((pop, nid, eng, body, pet, ent), (true, 42, -120, 640, 720, 810));
        assert_eq!((tyr, win, brk, dirt, ep, open, lock), (0x05, 0x0a, 0x01, 145, 3, 0x32, 7));
        let clamped = IpcEvent::vehicle_damage(false, 9, 1000, 1000, 1000, 1000, 0, 0, 0, 250, 0, 0xff, 99);
        let (pop2, nid2, _, _, _, _, _, _, _, dirt2, ep2, open2, lock2) = clamped.decode_vehicle_damage();
        assert_eq!((pop2, nid2, dirt2, ep2, open2, lock2), (false, 9, 150, 0, 0xff, 20));
        assert_eq!(MAX_POP_PEDS, 640);
        assert_eq!(MAX_POP_VEHS, 768);
        assert_eq!(VEH_LOOK_QUEUE_CAP, 64);
        assert_eq!(QUEUE_CAP, 128);
        assert_eq!(feature::DEFAULT & feature::CLIMB_ASSIST, 0, "climb assist stays OFF");
        for f in [
            feature::VEHICLES,
            feature::COMBAT,
            feature::REVIVE,
            feature::SHARED_WANTED,
            feature::OPEN_WORLD,
            feature::POLICE_AI,
            feature::MISSION_WINGMAN,
        ] {
            assert_ne!(feature::DEFAULT & f, 0, "{f:#x} on in alpha.3");
            assert_eq!(feature::PHASE1_DEFAULT & f, 0, "{f:#x} not in the Phase 1 baseline");
        }
        let all = [
            feature::PLAYERS,
            feature::OUTFITS,
            feature::BLIPS,
            feature::WAYPOINTS,
            feature::CLOCK_WEATHER,
            feature::ROLE_SWITCH,
            feature::DEDUP_SECONDARY,
            feature::VEHICLES,
            feature::COMBAT,
            feature::WORLD_TRAFFIC,
            feature::CLIMB_ASSIST,
            feature::REVIVE,
            feature::SHARED_WANTED,
            feature::OPEN_WORLD,
            feature::POLICE_AI,
            feature::MISSION_WINGMAN,
            feature::POSE_SYNC,
        ];
        for (i, f) in all.iter().enumerate() {
            assert_eq!(f.count_ones(), 1);
            assert!(all[..i].iter().all(|o| o != f), "{f:#x} twice");
        }
        assert_eq!(feature::PHASE1_DEFAULT & feature::VEHICLES, 0, "vehicles OFF in Phase 1");
        assert_eq!(feature::PHASE1_DEFAULT & feature::COMBAT, 0, "combat OFF in Phase 1");
        assert_eq!(feature::PHASE1_DEFAULT & feature::OPEN_WORLD, 0, "open world OFF in Phase 1");
        assert_eq!(feature::PHASE1_DEFAULT & feature::CLIMB_ASSIST, 0, "climb assist OFF in Phase 1");
        assert_ne!(feature::PHASE1_DEFAULT & feature::PLAYERS, 0);
        assert_ne!(feature::PHASE1_DEFAULT & feature::OUTFITS, 0);
        assert_ne!(feature::PHASE1_DEFAULT & feature::CLOCK_WEATHER, 0);
        assert_eq!(feature::PHASE1_DEFAULT & feature::POSE_SYNC, 0);
        assert_eq!(feature::DEFAULT & feature::POSE_SYNC, 0);
    }

    #[test]
    fn phase4_events_roundtrip_their_fields() {
        let z = IpcEvent::zone_assignment(-5, 12, 2, 1, false);
        assert_eq!(z.event_kind(), EventKind::ZoneAssignment);
        assert_eq!(z.zone_cell(), (-5, 12));
        assert_eq!((z.player_id, z.role, z.flags), (2, 1, 0));

        let d = IpcEvent::pop_despawn(true, 42);
        assert_eq!((d.event_kind(), d.flags, d.u32_a), (EventKind::PopDespawn, 1, 42));

        let imp = IpcEvent::pop_entity_impact(false, 19, 55, 0x1b06_d571, 21030, [1.0, 2.0, 3.0]);
        assert_eq!(imp.event_kind(), EventKind::PopEntityImpact);
        assert_eq!(imp.pop_impact_net_id_and_damage(), (19, 55));
        assert_eq!((imp.u32_b, imp.bone(), imp.f32_a), (0x1b06_d571, 21030, [1.0, 2.0, 3.0]));

        let cmd = IpcEvent::activity_cmd(1, 2, 3);
        assert_eq!((cmd.event_kind(), cmd.flags, cmd.role, cmd.u32_a), (EventKind::ActivityCmd, 1, 2, 3));

        let st = IpcEvent::activity_status(3, 1, 75, 42, 900, [10.0, 20.0, 30.0], "Escape Heat");
        assert_eq!((st.event_kind(), st.flags, st.role, st.player_id, st.u32_a, st.u32_b), (EventKind::ActivityStatus, 3, 1, 75, 42, 900));
        assert_eq!(get_str(&st.name), "Escape Heat");

        let sb = IpcEvent::local_sandbox_cmd(sandbox::CMD_SPAWN_VEHICLE, 0x3d45_e1e6_9ec0_9232);
        assert_eq!((sb.event_kind(), sb.flags, sb.u64_a), (EventKind::LocalSandboxCmd, sandbox::CMD_SPAWN_VEHICLE, 0x3d45_e1e6_9ec0_9232));

        let sc_retry = IpcEvent::story_confirm_retry(4, 1, 2, 9);
        assert_eq!(
            sc_retry.decode_story_cmd(),
            Some(StoryCmdEvent {
                action: StoryAction::ConfirmRetry,
                session_id: 4,
                mission_seq: 1,
                attempt_seq: 2,
                expected_revision: 9,
                objective_pos: None,
            })
        );
        let sc_abandon = IpcEvent::story_confirm_abandon(4, 1, 2, 10);
        assert_eq!(
            sc_abandon.decode_story_cmd(),
            Some(StoryCmdEvent {
                action: StoryAction::ConfirmAbandon,
                session_id: 4,
                mission_seq: 1,
                attempt_seq: 2,
                expected_revision: 10,
                objective_pos: None,
            })
        );
        let sc_complete = IpcEvent::story_confirm_complete(4, 2, 1, 11);
        assert_eq!(
            sc_complete.decode_story_cmd(),
            Some(StoryCmdEvent {
                action: StoryAction::ConfirmComplete,
                session_id: 4,
                mission_seq: 2,
                attempt_seq: 1,
                expected_revision: 11,
                objective_pos: None,
            })
        );
        let sc_obj = IpcEvent::story_set_objective(4, 2, 3, u32::MAX, [100.0, -50.0, 12.5]);
        assert_eq!(
            sc_obj.decode_story_cmd(),
            Some(StoryCmdEvent {
                action: StoryAction::SetObjective,
                session_id: 4,
                mission_seq: 2,
                attempt_seq: 3,
                expected_revision: u32::MAX,
                objective_pos: Some([100.0, -50.0, 12.5]),
            })
        );
        let sc_clr = IpcEvent::story_clear_objective(4, 2, 3, 12);
        assert_eq!(
            sc_clr.decode_story_cmd(),
            Some(StoryCmdEvent {
                action: StoryAction::ClearObjective,
                session_id: 4,
                mission_seq: 2,
                attempt_seq: 3,
                expected_revision: 12,
                objective_pos: None,
            })
        );
        let snap = StorySnapshot {
            valid: 1,
            host_id: 1,
            phase: StoryPhase::Active as u8,
            session_id: 8,
            mission_seq: 2,
            attempt_seq: 3,
            revision: 15,
            ..StorySnapshot::default()
        };
        assert_eq!(
            IpcEvent::story_cmd_for(&snap, StoryAction::ConfirmRetry, None).decode_story_cmd(),
            Some(StoryCmdEvent {
                action: StoryAction::ConfirmRetry,
                session_id: 8,
                mission_seq: 2,
                attempt_seq: 3,
                expected_revision: 15,
                objective_pos: None,
            })
        );
        assert_eq!(IpcEvent::story_set_objective(0, 1, 1, 2, [1.0, 2.0, 3.0]).decode_story_cmd(), None);
        assert_eq!(IpcEvent::story_set_objective(1, 0, 1, 2, [1.0, 2.0, 3.0]).decode_story_cmd(), None);
        assert_eq!(IpcEvent::story_set_objective(1, 1, 0, 2, [1.0, 2.0, 3.0]).decode_story_cmd(), None);
        assert_eq!(IpcEvent::story_set_objective(1, 1, 1, 0, [1.0, 2.0, 3.0]).decode_story_cmd(), None);
        assert_eq!(IpcEvent::story_set_objective(1, 1, 1, 2, [f32::NAN, 0.0, 0.0]).decode_story_cmd(), None);
    }

    #[test]
    fn phase23_events_roundtrip_their_fields() {
        let e = IpcEvent::vehicle_request_control(77, -1);
        assert_eq!((e.event_kind(), e.u32_a, e.seat()), (EventKind::VehicleRequestControl, 77, -1));
        let e = IpcEvent::impact(2, 1, 3, 45, 0xabcd, -1, [1.0, 2.0, 3.0]);
        assert_eq!((e.event_kind(), e.player_id, e.role, e.flags, e.u32_a, e.u32_b, e.bone()), (EventKind::Impact, 2, 1, 3, 45, 0xabcd, -1));
        let e = IpcEvent::vehicle_spawned(5, 2, 9, 0x1234, 1, [4.0, 5.0, 6.0], 1.5);
        assert_eq!((e.u32_a, e.player_id, e.u32_b, e.u64_a, e.role, e.f32_b[0]), (5, 2, 9, 0x1234, 1, 1.5));
        let e = IpcEvent::revive_state(3, 2, 1, 55);
        assert_eq!((e.event_kind(), e.player_id, e.flags, e.role, e.u32_a), (EventKind::ReviveState, 3, 2, 1, 55));
        let e = IpcEvent::wanted_level(4, 9);
        assert_eq!((EventKind::from_u8(e.kind), e.flags, e.u32_a), (EventKind::WantedLevel, 4, 9));
        let e = IpcEvent::explosion(2, -1, [1.0, 2.0, 3.0]);
        assert_eq!((e.event_kind(), e.player_id, e.exp_type(), e.f32_a), (EventKind::Explosion, 2, -1, [1.0, 2.0, 3.0]));
        for k in [16u8, 17, 18, 19, 20, 24, 25, 26, 27] {
            assert_eq!(EventKind::from_u8(k) as u8, k);
        }
    }

    #[test]
    fn strings_fit_safely_on_utf8_boundaries() {
        let mut buf = [0xffu8; 8];
        put_str(&mut buf, "Zoë-long-name");
        assert_eq!(buf[7], 0);
        assert_eq!(get_str(&buf), "Zoë-lo");
    }

    #[test]
    fn liveness_tracks_moving_heartbeat() {
        let mut l = Liveness::new();
        assert!(!l.observe(0, 500));
        assert!(l.observe(1, 500));
        std::thread::sleep(std::time::Duration::from_millis(25));
        assert!(!l.observe(1, 10));
        assert!(l.observe(2, 500));
    }

    #[test]
    fn input_mute_guard_enforces_dead_man_timeout_and_immediate_unmute() {
        let mut g = InputMuteGuard::default();
        // Stale flag left behind from a crashed controller never activates without a live tick.
        assert!(!g.step(true, 99, true, 0.0, 1000.0));
        assert!(!g.step(true, 99, true, 500.0, 1000.0));
        // Live heartbeat increment activates immediately.
        assert!(g.step(true, 100, true, 600.0, 1000.0));
        assert!(g.is_active());
        // Stays muted within timeout even if a tick is skipped.
        assert!(g.step(true, 100, true, 1500.0, 1000.0));
        // Dead-man switch triggers past timeout (controller crashed).
        assert!(!g.step(true, 100, true, 1601.0, 1000.0));
        assert!(!g.is_active());
        // Re-activates on fresh heartbeat, then immediately clears on flag=false or client disconnect.
        assert!(g.step(true, 101, true, 1700.0, 1000.0));
        assert!(!g.step(false, 101, true, 1710.0, 1000.0));
        assert!(g.step(true, 102, true, 1720.0, 1000.0));
        assert!(!g.step(true, 102, false, 1730.0, 1000.0), "disconnect immediately restores controls");
    }

    #[test]
    fn v27_full_pool_census_stack_safe_read_into_and_v26_rejection() {
        let path = std::env::temp_dir().join(format!("coop-ipc-v27-full-pop-{}.ipc", std::process::id()));
        let _ = std::fs::remove_file(&path);

        // 1. Legacy v27 file (`LARPC27\0`, 309_952 B) must be rejected by open_existing and cleanly reset by open.
        let mut legacy = vec![0u8; 309_952];
        legacy[0..8].copy_from_slice(b"LARPC27\0");
        legacy[8..12].copy_from_slice(&27u32.to_le_bytes());
        legacy[12..16].copy_from_slice(&309_952u32.to_le_bytes());
        std::fs::write(&path, &legacy).unwrap();
        let err = Ipc::open_existing(&path).err().expect("open_existing must reject v27");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let ipc = Ipc::open(&path).unwrap();
        assert_eq!(ipc.header().magic, *b"LARPC28\0");
        assert_eq!(ipc.header().version, 28);
        assert_eq!(ipc.header().struct_size, 309_952);

        // 2. Full-pool (> 255!) census roundtrip on a tight 64 KiB thread stack proving zero stack overflow
        //    AND measuring real seqlock write + read_into latency!
        let path_clone = path.clone();
        let handle = std::thread::Builder::new()
            .name("ipc-v27-64k-stack".into())
            .stack_size(64 * 1024)
            .spawn(move || {
                let h = Ipc::open_existing(&path_clone).unwrap();
                let mut loc = LocalPopSnapshot::boxed_default();
                loc.ped_count = 600;
                loc.veh_count = 700;
                loc.pop_epoch = 17;
                loc.scan_seq = 99;
                loc.telemetry.peds_detected = 650;
                loc.telemetry.peds_eligible = 650;
                loc.telemetry.peds_registered = 640;
                loc.telemetry.excl_census_overflow_peds = 10;
                loc.telemetry.vehs_detected = 780;
                loc.telemetry.vehs_eligible = 780;
                loc.telemetry.vehs_registered = 768;
                loc.telemetry.excl_census_overflow_vehs = 12;
                for i in 0..600usize {
                    loc.peds[i] = PopPedSlot {
                        active: 1,
                        kind: (i % 4) as u8,
                        seat: -1,
                        priority_tier: (i % 4) as u8,
                        net_id: (i + 1) as u16,
                        entity_gen: 3,
                        flags: 0x0010,
                        health: 200,
                        veh_net_id: (i + 1) as u32,
                        weapon: 0x1234,
                        variation_hash: 0,
                        model_hash: 0xdead_0000 + i as u64,
                        pos: [i as f32, -(i as f32), 10.0],
                        vel: [1.0, 0.0, 0.0],
                        heading: 1.25,
                        age_ms: 40,
                    };
                }
                for i in 0..700usize {
                    loc.vehs[i] = PopVehSlot {
                        active: 1,
                        kind: (i % 3) as u8,
                        veh_kind: 0,
                        steer_i8: -12,
                        net_id: (i + 1) as u16,
                        entity_gen: 5,
                        flags: 0x0001,
                        priority_tier: (i % 4) as u8,
                        pop_type: 4,
                        look_hash: 0xabcd_0000 + i as u32,
                        model_hash: 0xbeef_0000 + i as u64,
                        pos: [i as f32 * 0.5, 20.0, 5.0],
                        vel: [5.0, 0.0, 0.0],
                        rot: [0.0, 0.0, 1.5],
                        age_ms: 20,
                    };
                }
                let t0 = std::time::Instant::now();
                h.write_pop_local(&loc);
                let mut rx = LocalPopSnapshot::boxed_default();
                assert!(h.read_pop_local_into(&mut rx));
                let elapsed_us = t0.elapsed().as_micros();
                assert!(elapsed_us < 50_000, "seqlock write+read_into took {elapsed_us} us");
                assert_eq!((rx.ped_count, rx.veh_count, rx.pop_epoch), (600, 700, 17));
                assert_eq!(rx.peds[599].net_id, 600);
                assert_eq!(rx.vehs[699].net_id, 700);
                assert_eq!(rx.telemetry.excl_census_overflow_peds, 10);
                assert_eq!(rx.telemetry.excl_census_overflow_vehs, 12);

                let boxed = h.read_pop_local_boxed().expect("boxed read");
                assert_eq!(boxed.peds[599], loc.peds[599]);
                assert_eq!(boxed.vehs[699], loc.vehs[699]);

                let mut rem = RemotePopSnapshot::boxed_default();
                rem.zone = ZoneControlState {
                    cell_x: -3,
                    cell_y: 8,
                    owner_id: 1,
                    profile: 4,
                    solo: 0,
                    is_owner: 0,
                    ped_count: 600,
                    veh_count: 700,
                    pop_epoch: 17,
                };
                rem.peds[599] = loc.peds[599];
                rem.vehs[699] = loc.vehs[699];
                h.write_pop_remote(&rem);
                let mut rem_rx = RemotePopSnapshot::boxed_default();
                assert!(h.read_pop_remote_into(&mut rem_rx));
                assert_eq!((rem_rx.zone.ped_count, rem_rx.zone.veh_count, rem_rx.zone.profile), (600, 700, 4));
                assert_eq!(rem_rx.peds[599], loc.peds[599]);
                assert_eq!(rem_rx.vehs[699], loc.vehs[699]);

                // Measure real 90.3 KiB seqlock write + stack-safe `read_into` latency (100 iterations).
                const ITERS: u32 = 100;
                let t0 = std::time::Instant::now();
                for _ in 0..ITERS {
                    h.write_pop_local(&loc);
                    assert!(h.read_pop_local_into(&mut rx));
                }
                let local_pair_us = t0.elapsed().as_secs_f64() * 1_000_000.0 / f64::from(ITERS);

                let t1 = std::time::Instant::now();
                for _ in 0..ITERS {
                    h.write_pop_remote(&rem);
                    assert!(h.read_pop_remote_into(&mut rem_rx));
                }
                let remote_pair_us = t1.elapsed().as_secs_f64() * 1_000_000.0 / f64::from(ITERS);
                eprintln!(
                    "[ipc-v27-bench] LocalPopSnapshot ({} B) write+read_into avg={local_pair_us:.1} us | RemotePopSnapshot ({} B) write+read_into avg={remote_pair_us:.1} us",
                    size_of::<LocalPopSnapshot>(),
                    size_of::<RemotePopSnapshot>()
                );
                assert!(local_pair_us < 10_000.0, "seqlock local pair unexpectedly slow: {local_pair_us:.1} us");
                assert!(remote_pair_us < 10_000.0, "seqlock remote pair unexpectedly slow: {remote_pair_us:.1} us");
            })
            .unwrap();
        handle.join().expect("64 KiB stack thread completed without stack overflow");

        // 3. Header u16 telemetry atomics hold > 255 without truncation.
        ipc.header_raw().world_pop_peds_live.store(320, Ordering::Relaxed);
        ipc.header_raw().world_pop_vehs_live.store(280, Ordering::Relaxed);
        ipc.header_raw().world_pop_peds_registered.store(600, Ordering::Relaxed);
        ipc.header_raw().world_pop_vehs_registered.store(700, Ordering::Relaxed);
        ipc.header_raw().world_pop_peds_pending.store(280, Ordering::Relaxed);
        ipc.header_raw().world_pop_vehs_pending.store(420, Ordering::Relaxed);
        ipc.header_raw().world_pop_overflow_peds.store(10, Ordering::Relaxed);
        ipc.header_raw().world_pop_overflow_vehs.store(12, Ordering::Relaxed);
        let hs = ipc.header();
        assert_eq!((hs.world_pop_peds_live, hs.world_pop_vehs_live), (320, 280));
        assert_eq!((hs.world_pop_peds_registered, hs.world_pop_vehs_registered), (600, 700));
        assert_eq!((hs.world_pop_peds_pending, hs.world_pop_vehs_pending), (280, 420));
        assert_eq!((hs.world_pop_overflow_peds, hs.world_pop_overflow_vehs), (10, 12));

        // 4. LocalAnimSlot and RemoteAnimTable (Beta.2 Option B) remain 100% intact on IPC v27.
        let mut local_anim = LocalAnimSlot {
            valid: 1,
            snap_flags: 0x01,
            active_len: 2,
            edge_len: 1,
            epoch: 42,
            time_ms: 9_876,
            seq: 7,
            ..LocalAnimSlot::default()
        };
        local_anim.active[0] = AnimActionSlot {
            layer: 1,
            kind: 6,
            phase: 1,
            flags: 0x10,
            instance_id: 3,
            elapsed_ms: 500,
            param_hash: 0x1122_3344,
        };
        local_anim.active[1] = AnimActionSlot {
            layer: 3,
            kind: 16,
            phase: 1,
            flags: 0x10,
            instance_id: 4,
            elapsed_ms: 120,
            param_hash: 0x1368_4847,
        };
        local_anim.edges[0] = AnimActionSlot {
            layer: 2,
            kind: 10,
            phase: 2,
            flags: 0,
            instance_id: 9,
            elapsed_ms: 80,
            param_hash: 0,
        };
        ipc.write_local_anim(&local_anim);
        let read_local = ipc.read_local_anim().expect("consistent LocalAnimSlot");
        assert_eq!(read_local, local_anim);
        assert!(read_local.is_valid());
        assert_eq!(read_local.active_slice().len(), 2);
        assert_eq!(read_local.edge_slice().len(), 1);

        let mut table = RemoteAnimTable::default();
        table.slots[0] = RemoteAnimSlot {
            active_peer: 1,
            valid: 1,
            player_id: 2,
            snap_flags: 0x04,
            active_len: 1,
            edge_len: 1,
            transit_ms: 135,
            epoch: 77,
            seq: 19,
            age_ms: 25,
            time_ms: 9_900,
            active: local_anim.active,
            edges: local_anim.edges,
            _reserved: [0; 8],
        };
        ipc.write_remote_anim(&table);
        let read_remote = ipc.read_remote_anim().expect("consistent RemoteAnimTable");
        assert_eq!(read_remote, table);
        assert!(read_remote.slots[0].is_valid());
        assert!(!read_remote.slots[1].is_valid());

        drop(ipc);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn v27_seqlock_contended_90k_coherence_and_dead_writer_never_applies_empty() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let path = std::env::temp_dir().join(format!("coop-ipc-v27-seqlock-contended-{}.ipc", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let ipc = Arc::new(Ipc::open(&path).expect("create IPC v27"));
        let stop = Arc::new(AtomicBool::new(false));

        // Seed initial consistent snapshot (gen = 1) before writer thread starts hammering.
        let make_snap = |g: u16| {
            let mut s = RemotePopSnapshot::boxed_default();
            s.zone = ZoneControlState {
                owner_id: 1,
                profile: 4,
                ped_count: MAX_POP_PEDS as u16,
                veh_count: MAX_POP_VEHS as u16,
                pop_epoch: u32::from(g),
                ..ZoneControlState::default()
            };
            s.telemetry.snapshot_seq = u32::from(g);
            s.peds[0].active = 1;
            s.peds[0].net_id = g;
            s.peds[MAX_POP_PEDS - 1].active = 1;
            s.peds[MAX_POP_PEDS - 1].net_id = g;
            s.vehs[0].active = 1;
            s.vehs[0].net_id = g;
            s.vehs[MAX_POP_VEHS - 1].active = 1;
            s.vehs[MAX_POP_VEHS - 1].net_id = g;
            s
        };
        ipc.write_pop_remote(&make_snap(1));

        // 1. Concurrent writer hammering 90.3 KiB `write_pop_remote` at ~16 ms pacing + bursts.
        let w_ipc = Arc::clone(&ipc);
        let w_stop = Arc::clone(&stop);
        let writer = std::thread::spawn(move || {
            let mut g = 2u16;
            while !w_stop.load(Ordering::Relaxed) {
                let snap = make_snap(g);
                w_ipc.write_pop_remote(&snap);
                g = g.wrapping_add(1).max(2);
                if g.is_multiple_of(4) {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        });

        // Double-buffered reader contract (matching DLL `game.rs`): swap `last_valid` ONLY on `true`.
        let mut scratch = RemotePopSnapshot::boxed_default();
        let mut last_valid = RemotePopSnapshot::boxed_default();
        assert!(ipc.read_pop_remote_into(&mut last_valid));
        let mut ok_reads = 0u32;
        let mut total_reads = 0u32;
        for _ in 0..400 {
            total_reads += 1;
            if ipc.read_pop_remote_into(&mut scratch) {
                std::mem::swap(&mut last_valid, &mut scratch);
                ok_reads += 1;
            }
            // Active cached snapshot MUST ALWAYS be 100% internally coherent and non-empty!
            let g = last_valid.zone.pop_epoch as u16;
            assert!(g >= 1, "active snapshot must never revert to zeroed/empty");
            assert_eq!(last_valid.zone.ped_count, MAX_POP_PEDS as u16);
            assert_eq!(last_valid.zone.veh_count, MAX_POP_VEHS as u16);
            assert_eq!(last_valid.telemetry.snapshot_seq, u32::from(g));
            assert_eq!(last_valid.peds[0].net_id, g);
            assert_eq!(last_valid.peds[MAX_POP_PEDS - 1].net_id, g);
            assert_eq!(last_valid.vehs[0].net_id, g);
            assert_eq!(last_valid.vehs[MAX_POP_VEHS - 1].net_id, g);
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().expect("writer joined cleanly");
        assert!(
            ok_reads * 100 >= total_reads * 99,
            "expected >=99% consistent 90.3 KiB seqlock reads under contention, got {ok_reads}/{total_reads}"
        );

        // 2. Simulated crashed writer (stuck odd `seq`): reader bounds out <= 20 ms, returns `false`/`None`,
        //    and double-buffered `last_valid` retains prior consistent snapshot without applying empty data.
        let prev_epoch = last_valid.zone.pop_epoch;
        ipc.file().pop_remote.seq.store(1, Ordering::Release);
        let t0 = Instant::now();
        assert!(!ipc.read_pop_remote_into(&mut scratch));
        assert!(t0.elapsed() < Duration::from_millis(20), "dead-writer seqlock read stalled: {:?}", t0.elapsed());
        assert!(ipc.read_pop_remote_boxed().is_none());
        assert_eq!(last_valid.zone.pop_epoch, prev_epoch);
        assert_eq!(last_valid.vehs[MAX_POP_VEHS - 1].net_id, prev_epoch as u16);

        drop(ipc);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn wardrobe_sidecar_path_and_sandbox_mailbox_preserve_v28_abi() {
        assert_eq!(VERSION, 28);
        let path = std::env::temp_dir().join(format!("coop-ipc-wardrobe-cmd-{}.ipc", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert_eq!(wardrobe_path(&path), path.with_file_name(sandbox::WARDROBE_FILE));

        let ipc = Ipc::open(&path).expect("create IPC");
        let mut seq = 0u32;
        assert_eq!(ipc.poll_sandbox_cmd(seq), None);
        ipc.submit_sandbox_cmd(sandbox::CMD_WARDROBE, sandbox::WARDROBE_SAVE);
        let (s1, cmd1, arg1) = ipc.poll_sandbox_cmd(seq).expect("poll save");
        assert_eq!((cmd1, arg1), (sandbox::CMD_WARDROBE, sandbox::WARDROBE_SAVE));
        seq = s1;
        assert_eq!(ipc.poll_sandbox_cmd(seq), None);

        ipc.submit_sandbox_cmd(sandbox::CMD_WARDROBE, sandbox::WARDROBE_RESTORE);
        let (s2, cmd2, arg2) = ipc.poll_sandbox_cmd(seq).expect("poll restore");
        assert!(s2 > seq);
        assert_eq!((cmd2, arg2), (sandbox::CMD_WARDROBE, sandbox::WARDROBE_RESTORE));

        drop(ipc);
        let _ = std::fs::remove_file(&path);
    }
}

