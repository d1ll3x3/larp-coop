//! The file both ends map: `larp_coop.dll` inside `larp.exe` (Windows, or
//! Wine/Proton) and `coop-bridge` (Linux or Windows). The DLL never opens a
//! socket: under Linux `larp.exe` runs inside `unshare -rnm` without a
//! network, and this file is how its state leaves the game.
//!
//! Layout ([`IpcFile`], [`FILE_SIZE`] bytes, `#[repr(C)]`, little-endian,
//! checked by `const` assertions so the ELF and PE builds agree):
//!
//! ```text
//!    0  Header        magic "LARPCOOP", version 9, struct_size
//!   64  Region<GameToBridge>   written by the DLL only
//! 4480  Region<BridgeToGame>   written by the bridge only
//! ```
//!
//! Version 9 expands the OneSync-style dynamic focus bubble: `MAX_MIRROR_NPCS`
//! grows from 16 to 48 (40 bytes each, adding `vehicle_net_id` and `seat_index`
//! for linked vehicle-occupant sync plus `npc_flag::FLEEING`), `MAX_TRAFFIC`
//! grows from 8 to 24, and `GameToBridge` appends live bubble & pool telemetry
//! (`world_npcs_active`, `world_vehs_active`, `ped_pool_pct`, `veh_pool_pct`).
//!
//! Version 5 adds combat and stance to every player (weapon, shot counter,
//! health percentage, pose bits, aim point), the remote players' name tags
//! as the local screen shows them (for an external overlay), and the revive
//! counters both ways.
//!
//! Version 6 appends missions and the people around to both regions: the
//! host's combat and mission people (up to [`MAX_MIRROR_NPCS`]) for the
//! guests to mirror, the guests' hits on them for the host to apply (a ring
//! of [`MAX_NPC_HITS`]), the host's shared mission cash (a counter and a
//! running total), the local cash as read, and whether the local player is
//! held while the host watches a cutscene.
//!
//! Version 7 adds the revive of every player (state, progress, who revives
//! whom: [`PlayerSnapshot::revive_state`]) and the explosions seen by each
//! game, both ways (a ring of [`MAX_EXPLOSIONS`]: the local game's to send,
//! the other games' to show with zero damage).
//!
//! Version 8 adds the open world: every player's wanted level; the sky's
//! motion in [`WorldSnapshot`] (wind speed and direction, rain, snow); the
//! people shared by the host grow to [`MAX_MIRROR_NPCS`] (16: passers-by
//! after the people in a fight, [`npc_flag::AMBIENT`]); the street traffic
//! around the host ([`TrafficSnapshot`], up to [`MAX_TRAFFIC`]) both ways;
//! the party's shared wanted level and the [`flags::WORLD_TRAFFIC`] switch.
//!
//! Counters, not events: a side that misses a snapshot loses nothing. Hit
//! number `n` (from 1) sits at `npc_hits[(n - 1) % MAX_NPC_HITS]` and
//! `npc_hit_seq` is the newest `n`; `party_reward_amount` is the running
//! total (wrapping) of every reward so far and `party_reward_seq` their
//! number, so the reader takes the difference from what it saw last.
//!
//! Each region is a seqlock: a 32-bit sequence (odd while a write is under
//! way, even when consistent) and a payload copied word by word with relaxed
//! 64-bit atomics, fenced (`Release` after the odd store, `Acquire` before
//! the second read of the sequence). Neither side ever waits on the other: a
//! reader that keeps finding a write under way gives up and keeps its last
//! good copy; a writer that finds a sequence left odd by a writer that died
//! mid-write takes it over. Either side can start, stop and restart in any
//! order.
//!
//! Where the file is: `LARP_COOP_IPC` if set; else `/tmp/larp-coop-ipc.bin`
//! on Linux; on Windows `Z:\tmp\larp-coop-ipc.bin` when `Z:\tmp` exists
//! (Wine/Proton map Z: to the Linux root, so both name the same inode) and
//! `%TEMP%\larp-coop-ipc.bin` otherwise.

use std::cell::UnsafeCell;
use std::io;
use std::mem::{align_of, offset_of, size_of};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

pub const MAGIC: [u8; 8] = *b"LARPCOOP";
pub const VERSION: u32 = 9;
pub const MAX_REMOTES: usize = 8;
/// The most people the host shares in the focus bubble (version 9: 48) ...
pub const MAX_MIRROR_NPCS: usize = 48;
/// ... of whom at most this many are high-priority combat/mission/fleeing people.
pub const MAX_COMBAT_NPCS: usize = 24;
/// The most world vehicles the host shares in the focus bubble (version 9: 24).
pub const MAX_TRAFFIC: usize = 24;
/// Sentinel value for unknown pool fill percentage (`ped_pool_pct` / `veh_pool_pct`).
pub const POOL_PCT_UNKNOWN: u8 = 255;
/// The hits on mirrored people one region holds (a ring).
pub const MAX_NPC_HITS: usize = 8;
/// The explosions one region holds (a ring, version 7).
pub const MAX_EXPLOSIONS: usize = 8;
pub const MAX_OUTFIT_ITEMS: usize = 64;
pub const NAME_LEN: usize = 24;
pub const ERROR_LEN: usize = 128;
pub const FILE_NAME: &str = "larp-coop-ipc.bin";
pub const ENV_PATH: &str = "LARP_COOP_IPC";

/// [`BridgeToGame::flags`] bits.
pub mod flags {
    /// The DLL may make stand-ins for the remote players.
    pub const SPAWN_ENABLED: u8 = 1 << 0;
    /// The DLL may set the game's clock and weather to `world_target`.
    pub const CLOCK_SYNC: u8 = 1 << 1;
    /// Joined game: put the player beside the host once, safely.
    pub const BESIDE_HOST: u8 = 1 << 2;
    /// Show the remote players as blips on the map.
    pub const MAP_BLIPS: u8 = 1 << 3;
    /// Park the other protagonist's NPC while a remote player plays them.
    pub const DEDUP_SECONDARY: u8 = 1 << 4;
    /// Host: share its combat and mission people; guest: mirror them (version 6).
    pub const COMBAT_MIRROR: u8 = 1 << 5;
    /// Host: share positive mission cash; guest: take it (version 6).
    pub const SHARE_CASH: u8 = 1 << 6;
    /// Host: share the street traffic and passers-by; guest: mirror them and
    /// empty its own streets near the host (both ends must allow it; version 8).
    pub const WORLD_TRAFFIC: u8 = 1 << 7;
}

/// [`MirrorNpcSnapshot::flags`] bits.
pub mod npc_flag {
    /// Fights the players (in combat, or dislikes or hates them).
    pub const HOSTILE: u8 = 1 << 0;
    pub const DEAD: u8 = 1 << 1;
    pub const SHOOTING: u8 = 1 << 2;
    pub const AIMING: u8 = 1 << 3;
    /// A passer-by, shared to fill the street (version 8).
    pub const AMBIENT: u8 = 1 << 4;
    /// Actively fleeing panic/combat (version 9).
    pub const FLEEING: u8 = 1 << 5;
    /// Every bit this version knows.
    pub const KNOWN: u8 = HOSTILE | DEAD | SHOOTING | AIMING | AMBIENT | FLEEING;
}

/// [`TrafficSnapshot::flags`] bits.
pub mod traffic_flag {
    /// Somebody drives it.
    pub const OCCUPIED: u8 = 1 << 0;
    /// Its siren is on.
    pub const SIREN: u8 = 1 << 1;
    pub const KNOWN: u8 = OCCUPIED | SIREN;
}

/// One street traffic vehicle (48 bytes, version 8).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct TrafficSnapshot {
    pub model: u64,
    pub position: [f32; 3],
    /// Radians: pitch, roll, yaw.
    pub rotation: [f32; 3],
    pub velocity: [f32; 3],
    /// The host's number for it (never 0 in a list).
    pub id: u16,
    /// One of [`vehicle_kind`].
    pub kind: u8,
    /// [`traffic_flag`] bits.
    pub flags: u8,
}

/// [`GameToBridge::attach_state`] values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum AttachState {
    /// No DLL has written yet.
    None = 0,
    /// Looking for the title's image in the process.
    Searching = 1,
    /// Image found; waiting for its scripts to start.
    WaitingScripts = 2,
    /// Riding the title's script thread.
    Attached = 3,
    /// An image that is not build 1.0.2.1: nothing was changed.
    UnsupportedBuild = 4,
    /// Another mod already changed the ridden commands: nothing was changed.
    Conflict = 5,
    /// Failed (see `last_error`); the game runs on without the mod.
    Error = 6,
    /// The DLL's own work stopped after a panic; the game runs on.
    Stopped = 7,
}

impl AttachState {
    pub fn from_u32(v: u32) -> AttachState {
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

/// [`BridgeToGame::session_phase`] values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum SessionPhase {
    Off = 0,
    Connecting = 1,
    Joined = 2,
    Lost = 3,
    Hosting = 4,
    Refused = 5,
}

impl SessionPhase {
    pub fn from_u32(v: u32) -> SessionPhase {
        match v {
            1 => SessionPhase::Connecting,
            2 => SessionPhase::Joined,
            3 => SessionPhase::Lost,
            4 => SessionPhase::Hosting,
            5 => SessionPhase::Refused,
            _ => SessionPhase::Off,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            SessionPhase::Off => "off",
            SessionPhase::Connecting => "connecting",
            SessionPhase::Joined => "joined",
            SessionPhase::Lost => "lost",
            SessionPhase::Hosting => "hosting",
            SessionPhase::Refused => "refused",
        }
    }
}

/// Plain data that may be copied as 64-bit words: `#[repr(C)]`, no
/// pointers, no padding the reader cares about, size a multiple of 8,
/// valid for every bit pattern.
///
/// # Safety
/// Only for types with those properties.
pub unsafe trait Pod: Copy + 'static {
    fn zeroed() -> Self {
        // SAFETY: every bit pattern (zero included) is valid for a Pod.
        unsafe { std::mem::zeroed() }
    }
}

/// [`VehicleSnapshot::kind`] values: how a vehicle moves, so a remote one is
/// steered by the right rules (wheels on a road, a hull on water, or free in
/// the air).
pub mod vehicle_kind {
    /// Cars, vans, trucks, quads: four or more wheels on the ground.
    pub const GROUND: u8 = 0;
    /// Motorcycles and bicycles: two wheels, leaning.
    pub const BIKE: u8 = 1;
    /// Anything that floats.
    pub const BOAT: u8 = 2;
    /// Helicopters and planes.
    pub const AIR: u8 = 3;
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct VehicleSnapshot {
    pub model: u64,
    pub position: [f32; 3],
    /// Radians: pitch, roll, yaw.
    pub rotation: [f32; 3],
    pub velocity: [f32; 3],
    /// -1 driver.
    pub seat: i8,
    /// Physics domain: one of [`vehicle_kind`].
    pub kind: u8,
    /// Host-authoritative network vehicle ID (`0` = unassigned).
    pub net_id: u16,
}

/// One player's state: the local player (DLL) or a remote one (bridge).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct PlayerSnapshot {
    pub time_ms: u32,
    pub flags: u16,
    pub gait: u8,
    /// `Protagonist` (0 any, 1 primary, 2 secondary).
    pub role: u8,
    pub position: [f32; 3],
    pub velocity: [f32; 3],
    /// Radians, 0 north, counter-clockwise.
    pub heading: f32,
    pub health: u16,
    /// `coop_proto::pose` bits (version 5).
    pub pose_flags: u16,
    pub model: u64,
    pub outfit: u32,
    /// The weapon in hand (title's hash; 0 none; version 5).
    pub weapon: u32,
    pub vehicle: VehicleSnapshot,
    /// A wrapping count of the shots fired (version 5).
    pub shots: u8,
    /// Health as a percentage of the most, 0..=100 (version 5).
    pub health_pct: u8,
    /// One of [`revive_state`] (version 7).
    pub revive_state: u8,
    /// 0..=100: of their own revive while being revived, or of the revive
    /// they give `reviving_id` (version 7).
    pub revive_progress: u8,
    /// Where they aim, while `pose_flags` has the aiming bit (version 5).
    pub aim_at: [f32; 3],
    /// Who revives them, and whom they revive, each as the player's number
    /// plus one: 0 is nobody, so a zeroed record never names the host (version
    /// 7; read and set them through [`PlayerSnapshot::reviver`] and friends).
    pub reviver_id: u8,
    pub reviving_id: u8,
    /// Their wanted level, 0..=6 (version 8).
    pub wanted_level: u8,
    pub _pad0: [u8; 5],
}

impl PlayerSnapshot {
    /// Who revives them.
    pub fn reviver(&self) -> Option<u8> {
        self.reviver_id.checked_sub(1)
    }

    /// Whom they revive.
    pub fn reviving(&self) -> Option<u8> {
        self.reviving_id.checked_sub(1)
    }

    pub fn set_reviver(&mut self, player: Option<u8>) {
        self.reviver_id = player.map_or(0, |p| p.saturating_add(1));
    }

    pub fn set_reviving(&mut self, player: Option<u8>) {
        self.reviving_id = player.map_or(0, |p| p.saturating_add(1));
    }
}

/// [`PlayerSnapshot::revive_state`] values (as `coop_proto::RevivePhase`).
pub mod revive_state {
    pub const ALIVE: u8 = 0;
    /// Down, bleeding out.
    pub const DOWNED: u8 = 1;
    /// Down, a partner kneels beside them: the bleed-out is paused.
    pub const BEING_REVIVED: u8 = 2;
    /// Just got up (a short grace).
    pub const REVIVED: u8 = 3;
}

/// The revive as a player's screen (or the launcher) shows it: `local`, the
/// player of this game; `None` while nothing is going on.
pub fn revive_text(s: &PlayerSnapshot, local: bool) -> Option<String> {
    let pct = s.revive_progress.min(100);
    Some(match (s.revive_state, s.reviving()) {
        (revive_state::BEING_REVIVED, _) if local => format!("Being revived... {pct}%"),
        (revive_state::BEING_REVIVED, _) => format!("Partner being revived... {pct}%"),
        (revive_state::DOWNED, _) if local => "Downed - waiting for a partner".into(),
        (revive_state::DOWNED, _) => "Partner downed - move close to revive".into(),
        (_, Some(_)) if local => format!("Reviving partner... {pct}%"),
        (_, Some(_)) => format!("Reviving a partner... {pct}%"),
        (revive_state::REVIVED, _) if local => "Revived".into(),
        (revive_state::REVIVED, _) => "Partner revived".into(),
        _ => return None,
    })
}

/// One explosion a game saw (16 bytes, version 7): shown by the others with zero damage.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct ExplosionSnapshot {
    pub position: [f32; 3],
    /// The title's explosion type.
    pub exp_type: i32,
}

/// Where explosion number `n` (from 1) sits in a ring of [`MAX_EXPLOSIONS`].
pub fn explosion_slot(n: u32) -> usize {
    (n.wrapping_sub(1) as usize) % MAX_EXPLOSIONS
}

/// The explosions of `seq` past `last`, oldest first, as `(n, slot index)`
/// (as [`new_hits`], over a ring of [`MAX_EXPLOSIONS`]).
pub fn new_explosions(last: Option<u32>, seq: u32) -> Vec<(u32, usize)> {
    let Some(last) = last else { return Vec::new() };
    let fresh = seq.wrapping_sub(last);
    if fresh == 0 || fresh > u32::MAX / 2 {
        return Vec::new();
    }
    let take = fresh.min(MAX_EXPLOSIONS as u32);
    (0..take).rev().map(|k| seq.wrapping_sub(k)).map(|n| (n, explosion_slot(n))).collect()
}

/// The local player as the DLL reads it.
pub type LocalSnapshot = PlayerSnapshot;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct WorldSnapshot {
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    /// 1 when the rest is meaningful.
    pub valid: u8,
    pub weather: u32,
    pub weather_next: u32,
    pub weather_mix: f32,
    /// m/s (version 8).
    pub wind_speed: f32,
    /// Radians, 0..TAU (version 8).
    pub wind_dir: f32,
    /// -1..=1; below 0: the weather drives the rain (version 8).
    pub rain_level: f32,
    /// As the game reads it (shown only; version 8).
    pub snow_level: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct OutfitItemSnapshot {
    pub item: u32,
    pub palette: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct AppearanceSnapshot {
    pub model: u64,
    pub hash: u32,
    pub count: u8,
    pub _pad0: [u8; 3],
    pub items: [OutfitItemSnapshot; MAX_OUTFIT_ITEMS],
}

/// A player's map waypoint (16 bytes): `active` 1 with `position`, or 0.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct WaypointSnapshot {
    pub active: u8,
    pub _pad: [u8; 3],
    pub position: [f32; 3],
}

impl WaypointSnapshot {
    pub fn at(position: [f32; 3]) -> WaypointSnapshot {
        WaypointSnapshot { active: 1, _pad: [0; 3], position }
    }

    /// Where it is, while active (and its coordinates finite).
    pub fn get(&self) -> Option<[f32; 3]> {
        (self.active != 0 && self.position.iter().all(|c| c.is_finite())).then_some(self.position)
    }
}

/// A remote player's name tag as the local screen shows them (16 bytes,
/// version 5): screen coordinates are 0..1 from the top left.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct NameTagSnapshot {
    pub player_id: u8,
    /// 1 when the tag is on screen (the rest is meaningful).
    pub visible: u8,
    /// 1 while that player is down.
    pub downed: u8,
    pub health_pct: u8,
    pub screen_x: f32,
    pub screen_y: f32,
    /// From the local player (m).
    pub distance_m: f32,
}

/// One person in the host's focus bubble (40 bytes, version 9).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct MirrorNpcSnapshot {
    /// The title's model key.
    pub model: u64,
    pub position: [f32; 3],
    /// Radians, 0 north, counter-clockwise.
    pub heading: f32,
    /// The weapon in hand (0 none).
    pub weapon: u32,
    /// The host's number for this person (stable while it lives; never 0).
    pub id: u16,
    pub health_pct: u8,
    /// [`npc_flag`] bits.
    pub flags: u8,
    /// Mirrored world vehicle id this person rides in (`0` = on foot; version 9).
    pub vehicle_net_id: u32,
    /// Seat inside `vehicle_net_id` (`-1` = driver, `0..` = passenger; version 9).
    pub seat_index: i8,
    pub _pad0: [u8; 3],
}

/// One hit of a player on a mirrored person (8 bytes, version 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct NpcHitSnapshot {
    pub npc_id: u16,
    pub damage: u16,
    pub weapon: u32,
}

/// Where hit number `n` (from 1, wrapping) sits in a ring of [`MAX_NPC_HITS`].
pub fn hit_slot(n: u32) -> usize {
    (n.wrapping_sub(1) as usize) % MAX_NPC_HITS
}

/// The hits of `seq` past `last`, oldest first, as `(n, slot index)`: at most
/// [`MAX_NPC_HITS`] (older ones were overwritten in the ring). `last` `None`
/// (nothing seen yet) gives none: counting starts from what is there.
pub fn new_hits(last: Option<u32>, seq: u32) -> Vec<(u32, usize)> {
    let Some(last) = last else { return Vec::new() };
    let fresh = seq.wrapping_sub(last);
    if fresh == 0 || fresh > u32::MAX / 2 {
        return Vec::new();
    }
    let take = fresh.min(MAX_NPC_HITS as u32);
    (0..take).rev().map(|k| seq.wrapping_sub(k)).map(|n| (n, hit_slot(n))).collect()
}

/// What the DLL tells the bridge.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct GameToBridge {
    /// Bumped at every publish: a live DLL makes it move.
    pub game_heartbeat: u64,
    pub game_pid: u32,
    /// [`AttachState`].
    pub attach_state: u32,
    pub natives_found: u16,
    pub natives_total: u16,
    pub engine_ok: u8,
    pub spawn_active: u8,
    pub local_valid: u8,
    pub world_valid: u8,
    pub secondary_ped_present: u8,
    /// 1 while the other protagonist's NPC is parked (no doubled protagonist).
    pub secondary_parked: u8,
    /// Vehicles the DLL keeps for remote drivers.
    pub active_vehicles: u8,
    /// Remote players' blips on the map.
    pub blips_active: u8,
    /// 1 when a remote player plays the same character/role as this one.
    pub role_warning: u8,
    pub _pad0: [u8; 3],
    /// The other protagonist present in the world as an NPC (read only).
    pub secondary_model: u64,
    pub secondary_outfit: u32,
    /// Stand-ins the DLL keeps in the world now.
    pub stand_ins: u32,
    pub local: LocalSnapshot,
    pub world: WorldSnapshot,
    /// NUL-terminated UTF-8.
    pub last_error: [u8; ERROR_LEN],
    /// Equipped layered clothing items for the local character.
    pub local_appearance: AppearanceSnapshot,
    /// The local player's own map waypoint (version 4).
    pub local_waypoint: WaypointSnapshot,
    /// Each stand-in's name tag on the local screen (version 5).
    pub nametags: [NameTagSnapshot; MAX_REMOTES],
    /// Bumped each time the local player revived the downed partner
    /// `revive_target_player` (version 5).
    pub revive_target_seq: u32,
    pub revive_target_player: u8,
    pub _pad1: [u8; 3],
    /// Host: bumped at each new list of `mirror_npcs` (version 6).
    pub mirror_npcs_seq: u32,
    /// Guest: the newest hit of the local player on a mirrored person.
    pub npc_hit_seq: u32,
    pub mirror_npcs: [MirrorNpcSnapshot; MAX_MIRROR_NPCS],
    pub npc_hits: [NpcHitSnapshot; MAX_NPC_HITS],
    /// Host: mission cash rewards shared so far, and their running total.
    pub party_reward_seq: u32,
    pub party_reward_amount: u32,
    /// The local player's cash as the title counts it (-1: unknown).
    pub local_cash: i64,
    pub mirror_npcs_count: u8,
    /// 1 while the local player is held for the host's cutscene.
    pub cutscene_hold: u8,
    pub _pad2: [u8; 6],
    /// The newest explosion the local game saw (version 7): number `n` sits at
    /// `explosions[explosion_slot(n)]`.
    pub explosion_seq: u32,
    pub _pad3: u32,
    pub explosions: [ExplosionSnapshot; MAX_EXPLOSIONS],
    /// Host: bumped at each new list of `traffic` (version 8; expanded to 24 in v9).
    pub traffic_seq: u32,
    pub traffic_count: u8,
    pub _pad4: [u8; 3],
    pub traffic: [TrafficSnapshot; MAX_TRAFFIC],
    /// Live focus bubble & pool telemetry (version 9).
    pub world_npcs_active: u8,
    pub world_vehs_active: u8,
    /// Live `PED_POOL` fill percentage (`0..=100`, [`POOL_PCT_UNKNOWN`] when unread).
    pub ped_pool_pct: u8,
    /// Live `VEHICLE_POOL` fill percentage (`0..=100`, [`POOL_PCT_UNKNOWN`] when unread).
    pub veh_pool_pct: u8,
    pub _pad5: [u8; 4],
}

/// One remote player, as the bridge shows them now (interpolated).
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct RemoteSlot {
    pub active: u8,
    pub player_id: u8,
    /// `Protagonist`.
    pub role: u8,
    pub _pad0: u8,
    /// Ms since their newest packet arrived.
    pub age_ms: u32,
    /// NUL-padded UTF-8.
    pub name: [u8; NAME_LEN],
    /// The title's model key and outfit hash (0: not known; the DLL picks).
    pub model: u64,
    pub outfit: u32,
    pub _pad1: u32,
    pub state: PlayerSnapshot,
    /// Equipped layered clothing items synced from the remote player.
    pub appearance: AppearanceSnapshot,
    /// The remote player's map waypoint (version 4).
    pub waypoint: WaypointSnapshot,
}

/// What the bridge tells the DLL.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct BridgeToGame {
    pub bridge_heartbeat: u64,
    pub bridge_pid: u32,
    /// [`SessionPhase`].
    pub session_phase: u32,
    pub local_player_id: u8,
    /// `Protagonist` assigned to this game's player.
    pub local_role: u8,
    pub is_host: u8,
    pub remote_count: u8,
    /// [`flags`].
    pub flags: u8,
    pub _pad0: u8,
    /// Current playback delay of the remote players (ms; the largest).
    pub interp_delay_ms: u16,
    pub rtt_ms: u32,
    /// Bumped each time a partner revived this game's player (version 5).
    pub revive_received_seq: u32,
    pub world_target: WorldSnapshot,
    pub remotes: [RemoteSlot; MAX_REMOTES],
    /// Guest: bumped at each new list from the host (version 6).
    pub mirror_npcs_seq: u32,
    /// Host: the newest hit received from a guest.
    pub npc_hit_seq: u32,
    pub mirror_npcs: [MirrorNpcSnapshot; MAX_MIRROR_NPCS],
    pub npc_hits: [NpcHitSnapshot; MAX_NPC_HITS],
    /// The player each hit of `npc_hits` came from.
    pub npc_hit_from: [u8; MAX_NPC_HITS],
    /// Guest: mission cash rewards received so far, and their running total.
    pub party_reward_seq: u32,
    pub party_reward_amount: u32,
    pub mirror_npcs_count: u8,
    pub _pad1: u8,
    /// The host-assigned network id of the vehicle the local player sits in
    /// (`0`: none or not known yet). The host's bridge stamps it on its own
    /// state; a guest's bridge learns it from the host-stamped states of the
    /// remote players riding in that same vehicle.
    pub local_vehicle_net_id: u16,
    pub _pad2: [u8; 4],
    /// The newest explosion another game saw, for this one to show with zero
    /// damage (version 7), and the player each came from.
    pub explosion_seq: u32,
    pub explosion_from: [u8; MAX_EXPLOSIONS],
    pub _pad3: [u8; 4],
    pub explosions: [ExplosionSnapshot; MAX_EXPLOSIONS],
    /// Guest: the host's street traffic, bumped at each new list (version 8).
    pub traffic_seq: u32,
    pub traffic_count: u8,
    /// The party's shared wanted level (the host's own reckoning, or the one it sent).
    pub party_wanted: u8,
    pub _pad4: [u8; 2],
    pub traffic: [TrafficSnapshot; MAX_TRAFFIC],
}

// SAFETY: all repr(C), integers/floats/byte arrays only, sizes multiples of
// 8 (asserted below), every bit pattern valid.
unsafe impl Pod for VehicleSnapshot {}
unsafe impl Pod for PlayerSnapshot {}
unsafe impl Pod for WorldSnapshot {}
unsafe impl Pod for OutfitItemSnapshot {}
unsafe impl Pod for AppearanceSnapshot {}
unsafe impl Pod for WaypointSnapshot {}
unsafe impl Pod for NameTagSnapshot {}
unsafe impl Pod for MirrorNpcSnapshot {}
unsafe impl Pod for NpcHitSnapshot {}
unsafe impl Pod for GameToBridge {}
unsafe impl Pod for RemoteSlot {}
unsafe impl Pod for BridgeToGame {}

impl Default for AppearanceSnapshot {
    fn default() -> Self {
        Pod::zeroed()
    }
}

impl Default for GameToBridge {
    fn default() -> Self {
        Pod::zeroed()
    }
}

impl Default for RemoteSlot {
    fn default() -> Self {
        Pod::zeroed()
    }
}

impl Default for BridgeToGame {
    fn default() -> Self {
        Pod::zeroed()
    }
}

/// The file's first 64 bytes.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C, align(64))]
pub struct Header {
    pub magic: [u8; 8],
    pub version: u32,
    pub struct_size: u32,
    pub _reserved: [u8; 48],
}

/// A seqlocked payload, alone in its cache lines.
#[repr(C, align(64))]
pub struct Region<T: Pod> {
    seq: AtomicU32,
    _pad: [u32; 15],
    payload: UnsafeCell<T>,
}

/// The whole mapped file.
#[repr(C, align(64))]
pub struct IpcFile {
    pub header: Header,
    pub game_to_bridge: Region<GameToBridge>,
    pub bridge_to_game: Region<BridgeToGame>,
}

pub const FILE_SIZE: usize = size_of::<IpcFile>();

// The layout, byte for byte, on every target.
const _: () = {
    assert!(size_of::<VehicleSnapshot>() == 48);
    assert!(offset_of!(VehicleSnapshot, seat) == 44);
    assert!(offset_of!(VehicleSnapshot, kind) == 45);
    assert!(offset_of!(VehicleSnapshot, net_id) == 46);
    assert!(size_of::<PlayerSnapshot>() == 128);
    assert!(offset_of!(PlayerSnapshot, role) == 7);
    assert!(offset_of!(PlayerSnapshot, position) == 8);
    assert!(offset_of!(PlayerSnapshot, velocity) == 20);
    assert!(offset_of!(PlayerSnapshot, heading) == 32);
    assert!(offset_of!(PlayerSnapshot, health) == 36);
    assert!(offset_of!(PlayerSnapshot, pose_flags) == 38);
    assert!(offset_of!(PlayerSnapshot, model) == 40);
    assert!(offset_of!(PlayerSnapshot, outfit) == 48);
    assert!(offset_of!(PlayerSnapshot, weapon) == 52);
    assert!(offset_of!(PlayerSnapshot, vehicle) == 56);
    assert!(offset_of!(PlayerSnapshot, shots) == 104);
    assert!(offset_of!(PlayerSnapshot, health_pct) == 105);
    assert!(offset_of!(PlayerSnapshot, revive_state) == 106);
    assert!(offset_of!(PlayerSnapshot, revive_progress) == 107);
    assert!(offset_of!(PlayerSnapshot, aim_at) == 108);
    assert!(offset_of!(PlayerSnapshot, reviver_id) == 120);
    assert!(offset_of!(PlayerSnapshot, reviving_id) == 121);
    assert!(size_of::<ExplosionSnapshot>() == 16);
    assert!(offset_of!(ExplosionSnapshot, exp_type) == 12);
    assert!(size_of::<NameTagSnapshot>() == 16);
    assert!(offset_of!(NameTagSnapshot, screen_x) == 4);
    assert!(offset_of!(NameTagSnapshot, distance_m) == 12);
    assert!(size_of::<WorldSnapshot>() == 32);
    assert!(offset_of!(WorldSnapshot, weather_mix) == 12);
    assert!(offset_of!(WorldSnapshot, wind_speed) == 16);
    assert!(offset_of!(WorldSnapshot, snow_level) == 28);
    assert!(offset_of!(PlayerSnapshot, wanted_level) == 122);
    assert!(size_of::<TrafficSnapshot>() == 48);
    assert!(offset_of!(TrafficSnapshot, id) == 44);
    assert!(offset_of!(TrafficSnapshot, kind) == 46);
    assert!(offset_of!(TrafficSnapshot, flags) == 47);

    assert!(size_of::<OutfitItemSnapshot>() == 8);
    assert!(size_of::<AppearanceSnapshot>() == 528);
    assert!(offset_of!(AppearanceSnapshot, model) == 0);
    assert!(offset_of!(AppearanceSnapshot, hash) == 8);
    assert!(offset_of!(AppearanceSnapshot, count) == 12);
    assert!(offset_of!(AppearanceSnapshot, items) == 16);

    assert!(offset_of!(GameToBridge, game_heartbeat) == 0);
    assert!(offset_of!(GameToBridge, game_pid) == 8);
    assert!(offset_of!(GameToBridge, attach_state) == 12);
    assert!(offset_of!(GameToBridge, natives_found) == 16);
    assert!(offset_of!(GameToBridge, natives_total) == 18);
    assert!(offset_of!(GameToBridge, engine_ok) == 20);
    assert!(offset_of!(GameToBridge, spawn_active) == 21);
    assert!(offset_of!(GameToBridge, local_valid) == 22);
    assert!(offset_of!(GameToBridge, world_valid) == 23);
    assert!(offset_of!(GameToBridge, secondary_ped_present) == 24);
    assert!(offset_of!(GameToBridge, secondary_parked) == 25);
    assert!(offset_of!(GameToBridge, active_vehicles) == 26);
    assert!(offset_of!(GameToBridge, blips_active) == 27);
    assert!(offset_of!(GameToBridge, role_warning) == 28);
    assert!(offset_of!(GameToBridge, secondary_model) == 32);
    assert!(offset_of!(GameToBridge, secondary_outfit) == 40);
    assert!(offset_of!(GameToBridge, stand_ins) == 44);
    assert!(offset_of!(GameToBridge, local) == 48);
    assert!(offset_of!(GameToBridge, world) == 176);
    assert!(offset_of!(GameToBridge, last_error) == 208);
    assert!(size_of::<WaypointSnapshot>() == 16);
    assert!(offset_of!(WaypointSnapshot, active) == 0);
    assert!(offset_of!(WaypointSnapshot, position) == 4);

    assert!(offset_of!(GameToBridge, local_appearance) == 336);
    assert!(offset_of!(GameToBridge, local_waypoint) == 864);
    assert!(offset_of!(GameToBridge, nametags) == 880);
    assert!(offset_of!(GameToBridge, revive_target_seq) == 1008);
    assert!(offset_of!(GameToBridge, revive_target_player) == 1012);
    assert!(size_of::<MirrorNpcSnapshot>() == 40);
    assert!(offset_of!(MirrorNpcSnapshot, position) == 8);
    assert!(offset_of!(MirrorNpcSnapshot, heading) == 20);
    assert!(offset_of!(MirrorNpcSnapshot, weapon) == 24);
    assert!(offset_of!(MirrorNpcSnapshot, id) == 28);
    assert!(offset_of!(MirrorNpcSnapshot, health_pct) == 30);
    assert!(offset_of!(MirrorNpcSnapshot, flags) == 31);
    assert!(offset_of!(MirrorNpcSnapshot, vehicle_net_id) == 32);
    assert!(offset_of!(MirrorNpcSnapshot, seat_index) == 36);
    assert!(size_of::<NpcHitSnapshot>() == 8);
    assert!(offset_of!(NpcHitSnapshot, damage) == 2);
    assert!(offset_of!(NpcHitSnapshot, weapon) == 4);
    assert!(offset_of!(GameToBridge, mirror_npcs_seq) == 1016);
    assert!(offset_of!(GameToBridge, npc_hit_seq) == 1020);
    assert!(offset_of!(GameToBridge, mirror_npcs) == 1024);
    assert!(offset_of!(GameToBridge, npc_hits) == 2944);
    assert!(offset_of!(GameToBridge, party_reward_seq) == 3008);
    assert!(offset_of!(GameToBridge, party_reward_amount) == 3012);
    assert!(offset_of!(GameToBridge, local_cash) == 3016);
    assert!(offset_of!(GameToBridge, mirror_npcs_count) == 3024);
    assert!(offset_of!(GameToBridge, cutscene_hold) == 3025);
    assert!(offset_of!(GameToBridge, explosion_seq) == 3032);
    assert!(offset_of!(GameToBridge, explosions) == 3040);
    assert!(offset_of!(GameToBridge, traffic_seq) == 3168);
    assert!(offset_of!(GameToBridge, traffic_count) == 3172);
    assert!(offset_of!(GameToBridge, traffic) == 3176);
    assert!(offset_of!(GameToBridge, world_npcs_active) == 4328);
    assert!(offset_of!(GameToBridge, world_vehs_active) == 4329);
    assert!(offset_of!(GameToBridge, ped_pool_pct) == 4330);
    assert!(offset_of!(GameToBridge, veh_pool_pct) == 4331);
    assert!(size_of::<GameToBridge>() == 4336);

    assert!(offset_of!(RemoteSlot, age_ms) == 4);
    assert!(offset_of!(RemoteSlot, name) == 8);
    assert!(offset_of!(RemoteSlot, model) == 32);
    assert!(offset_of!(RemoteSlot, outfit) == 40);
    assert!(offset_of!(RemoteSlot, state) == 48);
    assert!(offset_of!(RemoteSlot, appearance) == 176);
    assert!(offset_of!(RemoteSlot, waypoint) == 704);
    assert!(size_of::<RemoteSlot>() == 720);

    assert!(offset_of!(BridgeToGame, bridge_heartbeat) == 0);
    assert!(offset_of!(BridgeToGame, bridge_pid) == 8);
    assert!(offset_of!(BridgeToGame, session_phase) == 12);
    assert!(offset_of!(BridgeToGame, local_player_id) == 16);
    assert!(offset_of!(BridgeToGame, local_role) == 17);
    assert!(offset_of!(BridgeToGame, is_host) == 18);
    assert!(offset_of!(BridgeToGame, remote_count) == 19);
    assert!(offset_of!(BridgeToGame, flags) == 20);
    assert!(offset_of!(BridgeToGame, interp_delay_ms) == 22);
    assert!(offset_of!(BridgeToGame, rtt_ms) == 24);
    assert!(offset_of!(BridgeToGame, revive_received_seq) == 28);
    assert!(offset_of!(BridgeToGame, world_target) == 32);
    assert!(offset_of!(BridgeToGame, remotes) == 64);
    assert!(offset_of!(BridgeToGame, mirror_npcs_seq) == 5824);
    assert!(offset_of!(BridgeToGame, npc_hit_seq) == 5828);
    assert!(offset_of!(BridgeToGame, mirror_npcs) == 5832);
    assert!(offset_of!(BridgeToGame, npc_hits) == 7752);
    assert!(offset_of!(BridgeToGame, npc_hit_from) == 7816);
    assert!(offset_of!(BridgeToGame, party_reward_seq) == 7824);
    assert!(offset_of!(BridgeToGame, party_reward_amount) == 7828);
    assert!(offset_of!(BridgeToGame, mirror_npcs_count) == 7832);
    assert!(offset_of!(BridgeToGame, local_vehicle_net_id) == 7834);
    assert!(offset_of!(BridgeToGame, explosion_seq) == 7840);
    assert!(offset_of!(BridgeToGame, explosion_from) == 7844);
    assert!(offset_of!(BridgeToGame, explosions) == 7856);
    assert!(offset_of!(BridgeToGame, traffic_seq) == 7984);
    assert!(offset_of!(BridgeToGame, traffic_count) == 7988);
    assert!(offset_of!(BridgeToGame, party_wanted) == 7989);
    assert!(offset_of!(BridgeToGame, traffic) == 7992);
    assert!(size_of::<BridgeToGame>() == 9144);

    assert!(size_of::<Header>() == 64);
    assert!(size_of::<GameToBridge>().is_multiple_of(8) && size_of::<BridgeToGame>().is_multiple_of(8));
    assert!(size_of::<Region<GameToBridge>>() == 64 + 4352);
    assert!(size_of::<Region<BridgeToGame>>() == 64 + 9152);
    assert!(offset_of!(IpcFile, game_to_bridge) == 64);
    assert!(offset_of!(IpcFile, bridge_to_game) == 4480);
    assert!(FILE_SIZE == 13696);
    assert!(align_of::<IpcFile>() == 64);
};

/// How many times a reader retries a read that a write overlapped.
const READ_TRIES: usize = 64;
/// How long (spins) a writer lets an odd sequence stand before it takes the
/// region over from a writer that died mid-write.
const TAKEOVER_SPINS: usize = 20_000;

impl<T: Pod> Region<T> {
    fn words(&self) -> (*const AtomicU64, usize) {
        (self.payload.get() as *const AtomicU64, size_of::<T>() / 8)
    }

    /// The payload, consistent; `None` if every try overlapped a write.
    pub fn read(&self) -> Option<T> {
        let (words, n) = self.words();
        for _ in 0..READ_TRIES {
            let before = self.seq.load(Ordering::Acquire);
            if before & 1 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let mut out = T::zeroed();
            let dst = (&raw mut out).cast::<u64>();
            for i in 0..n {
                // SAFETY: `words` spans the payload (size multiple of 8,
                // 64-aligned), read as atomics; `dst` is a local of the
                // same size; any bit pattern is a valid T.
                unsafe { dst.add(i).write((*words.add(i)).load(Ordering::Relaxed)) };
            }
            fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == before {
                return Some(out);
            }
        }
        None
    }

    /// The raw sequence (odd: a write under way).
    pub fn sequence(&self) -> u32 {
        self.seq.load(Ordering::Acquire)
    }

    /// Publishes `value`.
    pub fn write(&self, value: &T) {
        let mut spins = 0usize;
        let start = loop {
            let s = self.seq.load(Ordering::Relaxed);
            if s & 1 == 0 {
                if self.seq.compare_exchange_weak(s, s.wrapping_add(1), Ordering::Acquire, Ordering::Relaxed).is_ok() {
                    break s.wrapping_add(1);
                }
            } else if spins > TAKEOVER_SPINS {
                // Left odd by a writer that is gone: take it as ours.
                if self.seq.compare_exchange(s, s, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                    break s;
                }
            }
            spins += 1;
            if spins.is_multiple_of(64) {
                std::thread::yield_now();
            } else {
                std::hint::spin_loop();
            }
        };
        fence(Ordering::Release);
        let (words, n) = self.words();
        let src = (value as *const T).cast::<u64>();
        for i in 0..n {
            // SAFETY: as in `read`; `src` is a whole T.
            unsafe { (*words.add(i)).store(src.add(i).read(), Ordering::Relaxed) };
        }
        self.seq.store(start.wrapping_add(1), Ordering::Release);
    }

    /// Leaves the sequence odd, as a writer that died mid-write would (tests).
    #[doc(hidden)]
    pub fn simulate_crash_mid_write(&self) {
        let s = self.seq.load(Ordering::Relaxed);
        if s & 1 == 0 {
            self.seq.store(s.wrapping_add(1), Ordering::Release);
        }
    }

    fn reset(&self) {
        self.seq.store(0, Ordering::Relaxed);
        let (words, n) = self.words();
        for i in 0..n {
            // SAFETY: as in `read`.
            unsafe { (*words.add(i)).store(0, Ordering::Relaxed) };
        }
    }
}

// SAFETY: every access to the payload goes through atomics.
unsafe impl<T: Pod> Sync for Region<T> {}

/// UTF-8 into a fixed NUL-padded field (cut at a character boundary).
pub fn put_str(field: &mut [u8], text: &str) {
    field.fill(0);
    let mut end = text.len().min(field.len().saturating_sub(1));
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    field[..end].copy_from_slice(&text.as_bytes()[..end]);
}

/// A fixed NUL-padded field as text.
pub fn get_str(field: &[u8]) -> String {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// Where the file is by default (see the crate docs).
pub fn default_path() -> PathBuf {
    if let Some(p) = std::env::var_os(ENV_PATH).filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    platform_default()
}

#[cfg(not(windows))]
fn platform_default() -> PathBuf {
    PathBuf::from("/tmp").join(FILE_NAME)
}

#[cfg(windows)]
fn platform_default() -> PathBuf {
    let wine_tmp = Path::new(r"Z:\tmp");
    if wine_tmp.is_dir() {
        return wine_tmp.join(FILE_NAME);
    }
    std::env::temp_dir().join(FILE_NAME)
}

/// What [`Ipc::open`] found in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    /// A valid header was there: the other side's data was kept.
    Kept,
    /// New, or of another version/size: laid out afresh.
    Initialized,
}

/// The mapped file.
pub struct Ipc {
    map: platform::Mapping,
    path: PathBuf,
    opened: Opened,
}

// SAFETY: the mapping is shared memory accessed only through atomics.
unsafe impl Send for Ipc {}
unsafe impl Sync for Ipc {}

impl Ipc {
    /// Maps the file at `path`, creating it (and sizing it to at least
    /// [`FILE_SIZE`]) if needed. A valid header is kept as it is, so data a
    /// live process on the other side wrote is never overwritten.
    pub fn open(path: &Path) -> io::Result<Ipc> {
        let map = platform::Mapping::open(path, FILE_SIZE)?;
        let mut ipc = Ipc { map, path: path.to_path_buf(), opened: Opened::Kept };
        if !ipc.header_valid() {
            ipc.initialize();
            ipc.opened = Opened::Initialized;
        }
        Ok(ipc)
    }

    /// [`Ipc::open`] at [`default_path`].
    pub fn open_default() -> io::Result<Ipc> {
        Ipc::open(&default_path())
    }

    /// Maps the file at `path` only if it already exists.
    pub fn open_existing(path: &Path) -> io::Result<Ipc> {
        if !path.is_file() {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("{} does not exist", path.display())));
        }
        Ipc::open(path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn opened(&self) -> Opened {
        self.opened
    }

    fn file(&self) -> &IpcFile {
        // SAFETY: the mapping is FILE_SIZE bytes, page-aligned (so 64-aligned),
        // alive as long as self; all mutable parts are atomics.
        unsafe { &*(self.map.ptr() as *const IpcFile) }
    }

    fn header_words(&self) -> &[AtomicU64; 2] {
        // SAFETY: the first 16 bytes of the mapping, 8-aligned.
        unsafe { &*(self.map.ptr() as *const [AtomicU64; 2]) }
    }

    /// The header as it is now.
    pub fn header(&self) -> Header {
        let w = self.header_words();
        let a = w[0].load(Ordering::Acquire).to_le_bytes();
        let b = w[1].load(Ordering::Acquire);
        Header { magic: a, version: b as u32, struct_size: (b >> 32) as u32, _reserved: [0; 48] }
    }

    fn header_valid(&self) -> bool {
        let h = self.header();
        h.magic == MAGIC && h.version == VERSION && h.struct_size == FILE_SIZE as u32
    }

    fn initialize(&self) {
        let w = self.header_words();
        // Not valid while it is laid out; valid (magic) last.
        w[0].store(0, Ordering::Release);
        self.file().game_to_bridge.reset();
        self.file().bridge_to_game.reset();
        w[1].store(u64::from(VERSION) | (FILE_SIZE as u64) << 32, Ordering::Relaxed);
        w[0].store(u64::from_le_bytes(MAGIC), Ordering::Release);
    }

    pub fn game(&self) -> &Region<GameToBridge> {
        &self.file().game_to_bridge
    }

    pub fn bridge(&self) -> &Region<BridgeToGame> {
        &self.file().bridge_to_game
    }

    pub fn read_game(&self) -> Option<GameToBridge> {
        self.game().read()
    }

    pub fn write_game(&self, value: &GameToBridge) {
        self.game().write(value)
    }

    pub fn read_bridge(&self) -> Option<BridgeToGame> {
        self.bridge().read()
    }

    pub fn write_bridge(&self, value: &BridgeToGame) {
        self.bridge().write(value)
    }
}

/// Tells whether a heartbeat counter still moves: fed the counter at each
/// look, it says whether it changed within `fresh_ms` of this process's
/// clock. A counter, not a timestamp: the two sides' clocks need not agree.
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
            // SAFETY: a fresh shared mapping of a file at least `len` long.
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
            // SAFETY: our own mapping.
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

    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_ALWAYS,
    };
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE,
        UnmapViewOfFile,
    };

    pub struct Mapping {
        ptr: *mut u8,
        mapping: HANDLE,
        _file: std::fs::File,
    }

    impl Mapping {
        pub fn open(path: &Path, len: usize) -> io::Result<Mapping> {
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            // SAFETY: a NUL-terminated path; every share mode so the other
            // side (and an editor, or a delete) is never locked out.
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null(),
                    OPEN_ALWAYS,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a file handle we own from here on.
            let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
            if file.metadata()?.len() < len as u64 {
                file.set_len(len as u64)?;
            }
            // SAFETY: a mapping object of the open file, `len` bytes.
            let mapping =
                unsafe { CreateFileMappingW(handle, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null()) };
            if mapping.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a view of the whole mapping object.
            let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, len) };
            if view.Value.is_null() {
                let e = io::Error::last_os_error();
                // SAFETY: our own handle.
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
            // SAFETY: our own view and handle.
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
    fn the_revive_reads_as_a_line_on_screen() {
        let mut s = PlayerSnapshot::default();
        assert_eq!(revive_text(&s, true), None, "alive, reviving nobody");
        s.revive_state = revive_state::DOWNED;
        assert_eq!(revive_text(&s, true).as_deref(), Some("Downed - waiting for a partner"));
        assert_eq!(revive_text(&s, false).as_deref(), Some("Partner downed - move close to revive"));
        s.revive_state = revive_state::BEING_REVIVED;
        s.revive_progress = 42;
        s.set_reviver(Some(0));
        assert_eq!(revive_text(&s, true).as_deref(), Some("Being revived... 42%"));
        assert_eq!(revive_text(&s, false).as_deref(), Some("Partner being revived... 42%"));
        let mut r = PlayerSnapshot { revive_progress: 77, ..PlayerSnapshot::default() };
        r.set_reviving(Some(1));
        assert_eq!(revive_text(&r, true).as_deref(), Some("Reviving partner... 77%"));
        assert_eq!(revive_text(&r, false).as_deref(), Some("Reviving a partner... 77%"));
        r.revive_progress = 250;
        assert_eq!(revive_text(&r, true).as_deref(), Some("Reviving partner... 100%"), "capped");
        let revived = PlayerSnapshot { revive_state: revive_state::REVIVED, ..PlayerSnapshot::default() };
        assert_eq!(revive_text(&revived, true).as_deref(), Some("Revived"));
    }

    #[test]
    fn revive_ids_of_a_zeroed_record_name_nobody() {
        let mut s = PlayerSnapshot::default();
        assert_eq!((s.reviver(), s.reviving(), s.revive_state), (None, None, revive_state::ALIVE));
        s.set_reviver(Some(0));
        s.set_reviving(Some(7));
        assert_eq!((s.reviver_id, s.reviving_id), (1, 8));
        assert_eq!((s.reviver(), s.reviving()), (Some(0), Some(7)), "the host (0) is somebody");
        s.set_reviver(None);
        assert_eq!(s.reviver(), None);
    }

    #[test]
    fn explosions_are_a_ring_read_from_the_last_seen() {
        assert_eq!((explosion_slot(1), explosion_slot(MAX_EXPLOSIONS as u32), explosion_slot(MAX_EXPLOSIONS as u32 + 1)), (0, MAX_EXPLOSIONS - 1, 0));
        assert!(new_explosions(None, 5).is_empty(), "nothing seen yet: counting starts there");
        assert!(new_explosions(Some(5), 5).is_empty());
        assert_eq!(new_explosions(Some(5), 7), vec![(6, 5), (7, 6)]);
        // More than the ring holds: only the newest MAX_EXPLOSIONS.
        let many = new_explosions(Some(0), 20);
        assert_eq!(many.len(), MAX_EXPLOSIONS);
        assert_eq!(many.first(), Some(&(13, explosion_slot(13))));
        // Wrapping counters, and a counter that went back (a restarted writer): none.
        assert_eq!(new_explosions(Some(u32::MAX), 1), vec![(0, explosion_slot(0)), (1, 0)]);
        assert!(new_explosions(Some(10), 3).is_empty());
    }

    #[test]
    fn strings_fit_their_fields() {
        let mut f = [0xffu8; 8];
        put_str(&mut f, "Zoë-long-name");
        assert_eq!(f[7], 0);
        assert_eq!(get_str(&f), "Zoë-lo"); // 7 bytes max: ë is two
        put_str(&mut f, "ñññññ");
        assert!(get_str(&f).chars().all(|c| c == 'ñ'));
        put_str(&mut f, "");
        assert_eq!(get_str(&f), "");
    }

    #[test]
    fn enums_roundtrip() {
        for v in 0..8 {
            assert_eq!(AttachState::from_u32(v) as u32, v);
        }
        for v in 0..6 {
            assert_eq!(SessionPhase::from_u32(v) as u32, v);
        }
    }

    #[test]
    fn the_env_variable_wins_when_set() {
        // Read-only check of the rule; the variable itself is process-wide.
        if std::env::var_os(ENV_PATH).is_none() {
            assert!(default_path().ends_with(FILE_NAME));
        }
    }

    #[test]
    fn flags_are_distinct_bits_and_the_v9_layout_is_byte_exact() {
        let all = [
            flags::SPAWN_ENABLED,
            flags::CLOCK_SYNC,
            flags::BESIDE_HOST,
            flags::MAP_BLIPS,
            flags::DEDUP_SECONDARY,
            flags::COMBAT_MIRROR,
            flags::SHARE_CASH,
            flags::WORLD_TRAFFIC,
        ];
        assert_eq!(all, [1, 2, 4, 8, 16, 32, 64, 128]);
        assert_eq!(all.iter().fold(0u8, |a, f| a | f).count_ones(), 8);
        assert_eq!(
            [npc_flag::HOSTILE, npc_flag::DEAD, npc_flag::SHOOTING, npc_flag::AIMING, npc_flag::AMBIENT, npc_flag::FLEEING],
            [1, 2, 4, 8, 16, 32]
        );
        assert_eq!(npc_flag::KNOWN, 0x3f);
        assert_eq!([traffic_flag::OCCUPIED, traffic_flag::SIREN, traffic_flag::KNOWN], [1, 2, 3]);
        // Version 9 expands the OneSync focus bubble to 48 NPCs (40 B each, with
        // vehicle_net_id + seat_index) and 24 vehicles, plus 8 B of live bubble &
        // pool telemetry at the end of GameToBridge (bridge region moves to 4480).
        assert_eq!(FILE_SIZE, 13696);
        assert_eq!(VERSION, 9);
        assert_eq!((MAX_MIRROR_NPCS, MAX_COMBAT_NPCS, MAX_NPC_HITS, MAX_TRAFFIC), (48, 24, 8, 24));
        assert_eq!(MAX_OUTFIT_ITEMS, 64);
        let mut g = GameToBridge { secondary_parked: 1, active_vehicles: 2, blips_active: 3, role_warning: 1, ..GameToBridge::default() };
        g.local_appearance.model = 0x1122_3344_5566_7788;
        g.local_appearance.hash = 0xdead_beef;
        g.local_appearance.count = 1;
        g.local_appearance.items[0] = OutfitItemSnapshot { item: 0x1234, palette: 0x5678 };
        g.local_appearance.items[MAX_OUTFIT_ITEMS - 1] = OutfitItemSnapshot { item: 0xfeed_f00d, palette: 0x44e2_1c90 };
        g.local.pose_flags = 0x0021;
        g.local.weapon = 0x1b06_d571;
        g.local.shots = 200;
        g.local.health_pct = 15;
        g.local.aim_at = [1.0, 2.0, 3.0];
        g.nametags[7] = NameTagSnapshot { player_id: 4, visible: 1, downed: 1, health_pct: 9, screen_x: 0.5, screen_y: 0.25, distance_m: 12.0 };
        g.revive_target_seq = 0x0102_0304;
        g.revive_target_player = 3;
        g.local.revive_state = revive_state::BEING_REVIVED;
        g.local.revive_progress = 64;
        g.local.set_reviver(Some(3));
        g.local.wanted_level = 4;
        // SAFETY: reading a plain repr(C) value's bytes.
        let bytes = unsafe { std::slice::from_raw_parts((&raw const g).cast::<u8>(), size_of::<GameToBridge>()) };
        assert_eq!(&bytes[25..29], &[1, 2, 3, 1]);
        // The local player at 48: pose bits at +38, weapon at +52, the new tail at +104.
        assert_eq!(&bytes[48 + 38..48 + 40], &[0x21, 0]);
        assert_eq!(&bytes[48 + 52..48 + 56], &0x1b06_d571u32.to_le_bytes());
        assert_eq!((bytes[48 + 104], bytes[48 + 105]), (200, 15));
        assert_eq!(&bytes[48 + 116..48 + 120], &3.0f32.to_le_bytes());
        assert_eq!(&bytes[48 + 106..48 + 108], &[2, 64], "revive state and progress");
        assert_eq!(&bytes[48 + 120..48 + 123], &[4, 0, 4], "reviver 3 (+1), reviving nobody, wanted 4");
        assert_eq!(&bytes[344..348], &0xdead_beefu32.to_le_bytes());
        // The 64th item ends the appearance; the waypoint follows it.
        assert_eq!(&bytes[336 + 16 + 63 * 8..336 + 16 + 63 * 8 + 4], &0xfeed_f00du32.to_le_bytes());
        assert_eq!(336 + 16 + 64 * 8, 864);
        let tag = 880 + 7 * 16;
        assert_eq!(&bytes[tag..tag + 4], &[4, 1, 1, 9]);
        assert_eq!(&bytes[tag + 12..tag + 16], &12.0f32.to_le_bytes());
        assert_eq!(&bytes[1008..1012], &0x0102_0304u32.to_le_bytes());
        assert_eq!(bytes[1012], 3);
        assert_eq!(4336, size_of::<GameToBridge>());
        let g = GameToBridge { local_waypoint: WaypointSnapshot::at([1.5, -2.0, 30.0]), ..GameToBridge::default() };
        // SAFETY: as above.
        let bytes = unsafe { std::slice::from_raw_parts((&raw const g).cast::<u8>(), size_of::<GameToBridge>()) };
        assert_eq!(bytes[864], 1);
        assert_eq!(&bytes[868..872], &1.5f32.to_le_bytes());
        assert_eq!(&bytes[876..880], &30.0f32.to_le_bytes());
        let mut b = BridgeToGame { interp_delay_ms: 0x1234, revive_received_seq: 0xa1b2_c3d4, ..BridgeToGame::default() };
        b.remotes[0].appearance.hash = 0xcafe_babe;
        b.remotes[7].appearance.items[63].palette = 0x0bad_cafe;
        b.remotes[7].state.weapon = 0x7777_7777;
        // SAFETY: as above.
        let bytes = unsafe { std::slice::from_raw_parts((&raw const b).cast::<u8>(), size_of::<BridgeToGame>()) };
        assert_eq!(&bytes[22..24], &[0x34, 0x12]);
        assert_eq!(&bytes[28..32], &0xa1b2_c3d4u32.to_le_bytes());
        assert_eq!(&bytes[64 + 176 + 8..64 + 176 + 12], &0xcafe_babeu32.to_le_bytes());
        assert_eq!(&bytes[64 + 7 * 720 + 48 + 52..64 + 7 * 720 + 48 + 56], &0x7777_7777u32.to_le_bytes());
        let last = 64 + 7 * 720 + 176 + 16 + 63 * 8 + 4;
        assert_eq!(&bytes[last..last + 4], &0x0bad_cafeu32.to_le_bytes());
        assert_eq!(last + 4 + 16, 5824, "the last slot's waypoint ends the remote players");
        let mut b = BridgeToGame::default();
        b.remotes[7].waypoint = WaypointSnapshot::at([9.0, 8.0, 7.0]);
        // SAFETY: as above.
        let bytes = unsafe { std::slice::from_raw_parts((&raw const b).cast::<u8>(), size_of::<BridgeToGame>()) };
        let wp = 64 + 7 * 720 + 704;
        assert_eq!(bytes[wp], 1);
        assert_eq!(&bytes[wp + 12..wp + 16], &7.0f32.to_le_bytes());
        assert_eq!(b.remotes[7].waypoint.get(), Some([9.0, 8.0, 7.0]));
        assert_eq!(WaypointSnapshot::default().get(), None);
        assert_eq!(WaypointSnapshot { active: 1, _pad: [0; 3], position: [f32::NAN, 0.0, 0.0] }.get(), None);
    }

    #[test]
    fn the_v6_to_v9_tails_are_byte_exact_on_both_sides() {
        let npc = MirrorNpcSnapshot {
            model: 0x1122_3344_5566_7788,
            position: [1.0, -2.0, 3.5],
            heading: 1.25,
            weapon: 0xdead_beef,
            id: 0x4321,
            health_pct: 77,
            flags: npc_flag::HOSTILE | npc_flag::SHOOTING,
            vehicle_net_id: 19,
            seat_index: -1,
            _pad0: [0; 3],
        };
        let mut g = GameToBridge { mirror_npcs_seq: 9, npc_hit_seq: 3, mirror_npcs_count: 48, cutscene_hold: 1, local_cash: -1, ..GameToBridge::default() };
        g.mirror_npcs[47] = npc;
        g.npc_hits[7] = NpcHitSnapshot { npc_id: 0x0102, damage: 250, weapon: 0x0a0b_0c0d };
        g.party_reward_seq = 4;
        g.party_reward_amount = 0x0010_2030;
        g.explosion_seq = 11;
        g.explosions[7] = ExplosionSnapshot { position: [-5.5, 0.0, 1.0], exp_type: 2 };
        g.traffic_seq = 6;
        g.traffic_count = 24;
        g.traffic[23] = TrafficSnapshot { model: 0x0102_0304_0506_0708, id: 0x1234, kind: vehicle_kind::AIR, flags: traffic_flag::OCCUPIED, ..TrafficSnapshot::default() };
        g.world_npcs_active = 28;
        g.world_vehs_active = 14;
        g.ped_pool_pct = 41;
        g.veh_pool_pct = 33;
        // SAFETY: reading a plain repr(C) value's bytes.
        let bytes = unsafe { std::slice::from_raw_parts((&raw const g).cast::<u8>(), size_of::<GameToBridge>()) };
        assert_eq!(&bytes[1016..1024], &[9, 0, 0, 0, 3, 0, 0, 0]);
        let at = 1024 + 47 * 40;
        assert_eq!(&bytes[at..at + 8], &0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(&bytes[at + 20..at + 24], &1.25f32.to_le_bytes());
        assert_eq!(&bytes[at + 28..at + 32], &[0x21, 0x43, 77, 5]);
        assert_eq!(&bytes[at + 32..at + 37], &[19, 0, 0, 0, 0xff]);
        assert_eq!(at + 40, 2944, "the last person ends where the hits begin");
        assert_eq!(&bytes[2944 + 56..2944 + 64], &[2, 1, 250, 0, 0x0d, 0x0c, 0x0b, 0x0a]);
        assert_eq!(&bytes[3008..3016], &[4, 0, 0, 0, 0x30, 0x20, 0x10, 0]);
        assert_eq!(&bytes[3016..3024], &(-1i64).to_le_bytes());
        assert_eq!(&bytes[3024..3026], &[48, 1]);
        // Version 7: the explosion ring.
        assert_eq!(&bytes[3032..3036], &11u32.to_le_bytes());
        let x = 3040 + 7 * 16;
        assert_eq!(&bytes[x..x + 4], &(-5.5f32).to_le_bytes());
        assert_eq!(&bytes[x + 12..x + 16], &2i32.to_le_bytes());
        // Version 8/9: 24 world vehicles + 8 B bubble/pool telemetry end the game's region.
        assert_eq!(&bytes[3168..3173], &[6, 0, 0, 0, 24]);
        let t = 3176 + 23 * 48;
        assert_eq!(&bytes[t..t + 8], &0x0102_0304_0506_0708u64.to_le_bytes());
        assert_eq!(&bytes[t + 44..t + 48], &[0x34, 0x12, 3, 1]);
        assert_eq!(&bytes[4328..4332], &[28, 14, 41, 33]);
        assert_eq!(4336, size_of::<GameToBridge>());
        let mut b = BridgeToGame { mirror_npcs_seq: 0x0102_0304, npc_hit_seq: 5, mirror_npcs_count: 1, ..BridgeToGame::default() };
        b.mirror_npcs[0] = npc;
        b.npc_hits[4] = NpcHitSnapshot { npc_id: 7, damage: 1, weapon: 2 };
        b.npc_hit_from[4] = 3;
        b.party_reward_seq = 2;
        b.party_reward_amount = 600_000;
        b.explosion_seq = 0x0a0b_0c0d;
        b.explosion_from[7] = 4;
        b.explosions[0] = ExplosionSnapshot { position: [1.0, 2.0, 3.0], exp_type: 9 };
        b.traffic_seq = 0x0a0b_0c0d;
        b.traffic_count = 3;
        b.party_wanted = 5;
        b.traffic[0] = TrafficSnapshot { id: 77, kind: vehicle_kind::BOAT, ..TrafficSnapshot::default() };
        // SAFETY: as above.
        let bytes = unsafe { std::slice::from_raw_parts((&raw const b).cast::<u8>(), size_of::<BridgeToGame>()) };
        assert_eq!(&bytes[5824..5828], &0x0102_0304u32.to_le_bytes());
        assert_eq!(&bytes[5832 + 28..5832 + 37], &[0x21, 0x43, 77, 5, 19, 0, 0, 0, 0xff]);
        assert_eq!(&bytes[7752 + 32..7752 + 40], &[7, 0, 1, 0, 2, 0, 0, 0]);
        assert_eq!(bytes[7816 + 4], 3);
        assert_eq!(&bytes[7824..7832], &[2, 0, 0, 0, 0xc0, 0x27, 0x09, 0]);
        assert_eq!(bytes[7832], 1);
        // Version 7: the explosion ring.
        assert_eq!(&bytes[7840..7844], &0x0a0b_0c0du32.to_le_bytes());
        assert_eq!(bytes[7844 + 7], 4);
        assert_eq!(&bytes[7856..7860], &1.0f32.to_le_bytes());
        assert_eq!(&bytes[7856 + 12..7856 + 16], &9i32.to_le_bytes());
        // Version 8/9: 24 world vehicles and the party's wanted level end the bridge's region.
        assert_eq!(&bytes[7984..7990], &[0x0d, 0x0c, 0x0b, 0x0a, 3, 5]);
        assert_eq!(&bytes[7992 + 44..7992 + 47], &[77, 0, vehicle_kind::BOAT]);
        assert_eq!(7992 + 24 * 48, size_of::<BridgeToGame>());
    }

    #[test]
    fn new_hits_are_read_oldest_first_from_the_ring() {
        assert!(new_hits(None, 5).is_empty(), "the first look only sets where counting starts");
        assert!(new_hits(Some(5), 5).is_empty());
        assert_eq!(new_hits(Some(0), 1), vec![(1, 0)]);
        assert_eq!(new_hits(Some(5), 7), vec![(6, 5), (7, 6)]);
        assert_eq!(new_hits(Some(7), 9), vec![(8, 7), (9, 0)], "wraps round the ring");
        // Fallen behind: only the last MAX_NPC_HITS are still there.
        let hits = new_hits(Some(0), 20);
        assert_eq!(hits.len(), MAX_NPC_HITS);
        assert_eq!(hits.first(), Some(&(13, 4)));
        assert_eq!(hits.last(), Some(&(20, 3)));
        // The counter wraps.
        assert_eq!(new_hits(Some(u32::MAX), 0), vec![(0, (u32::MAX as usize) % MAX_NPC_HITS)]);
        // A counter that went back (the other side restarted) is no hit.
        assert!(new_hits(Some(9), 2).is_empty());
    }

    #[test]
    fn liveness_follows_a_moving_counter() {
        let mut l = Liveness::default();
        assert!(!l.observe(0, 1000), "never written");
        assert!(l.observe(1, 1000));
        assert!(l.observe(1, 1000), "still fresh");
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(!l.observe(1, 10), "stopped moving");
        assert!(l.observe(2, 10));
    }
}
