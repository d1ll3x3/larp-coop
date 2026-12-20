//! `coop-proto` v2.2 — Dual-channel wire protocol over BLAKE3-sealed UDP.
//!
//! - **Unreliable fast lane (30 Hz)**: [`UnreliableMsg::PlayerState`],
//!   [`UnreliableMsg::WorldTick`], [`UnreliableMsg::RelAck`], Phase 2
//!   [`UnreliableMsg::VehicleState`] snapshots, and Phase 4 world population
//!   streams ([`UnreliableMsg::PopPedBatch`], [`UnreliableMsg::PopVehBatch`]).
//! - **Reliable ACK lane** (`rel_seq`, `ack`, `ack_bits`, retransmitted every
//!   150 ms up to 20 times): session (`Hello`, `Welcome`, `Refuse`,
//!   `PlayerJoined`, `PlayerLeft`, `Ping`, `Pong`, `Goodbye`), appearance and
//!   waypoints, Phase 2 vehicle lifecycle & atomic network ownership
//!   (`VehicleRegister`, `VehicleSpawned`, `VehicleRequestControl`,
//!   `VehicleOwnerChanged`, `VehicleDespawn`), Phase 3 combat (`Impact`,
//!   `Explosion`), server-authoritative revive (`ReviveState`), unified party
//!   wanted level (`WantedReport`, `WantedLevel`), and Phase 4 OneSync cell
//!   authority, population despawns/impacts, co-op activities, and client
//!   health reports (`ZoneAssignment`, `PopDespawn`, `PopEntityImpact`,
//!   `ActivityCmd`, `ActivityStatus`, `ClientHealthReport`).
//!
//! Every sealed datagram is guaranteed `<= MAX_DATAGRAM` (`1100` bytes).
//! Pure Rust, zero `unsafe`.

pub mod anim;
pub mod global_pop;
pub mod interp;
pub mod pop;
pub mod pose;
pub mod reliable;
pub mod save_sync;
pub mod seal;
pub mod story;
pub mod sync_eval;
pub mod sync_observe;
pub mod transport;

use std::fmt;

pub use global_pop::{
    GLOBAL_IPC_PREWARM_RANGE_M, GLOBAL_LOD_TIER0_M, GLOBAL_LOD_TIER1_M, GLOBAL_LOD_TIER2_M, GlobalLodTier,
    GlobalPopDelta, GlobalPopEntry, MAX_GLOBAL_DELTA_ENTRIES, MAX_GLOBAL_DESPAWN_PAIRS, MAX_GLOBAL_PAGE_ENTRIES,
    MAX_GLOBAL_SYNC_REQ_PAGES, classify_global_lod, pack_speed_q, pop_global_delta_batches,
    pop_global_despawn_chunks, pop_global_pages, unpack_speed_q,
};
pub use pop::{
    MAX_POP_BATCH_BODY_BYTES, MAX_POP_PED_DATAGRAMS_PER_TICK, MAX_POP_VEH_DATAGRAMS_PER_TICK,
    ManifestAssembler, ManifestIngest, PopRotationScheduler, PopTier, RotationCandidate,
    classify_ped_tier, classify_veh_tier,
};
pub use pose::{MAX_POSE_BONES, PackedBone, PedPoseState, PoseBuffer, PoseEntityKind};

pub use reliable::{ACK_FLUSH_MS, MAX_RETRIES, OutboundReliable, RELIABLE_HEADER_BYTES, RETRANSMIT_MS, ReliableChannel};
pub use seal::{HEADER as SEAL_HEADER, Key, OpenError, ReplayGuard, TAG as SEAL_TAG, new_run};
pub use story::{StoryAction, StoryCmd, StoryOutcome, StoryPhase, StoryState, story_flag};

/// Wire protocol version (`v3.0` — Global Active World Population Cache + Animal Flag).
pub const VERSION: u8 = 30;
/// Internal wire-only flag bit in `PlayerState`'s trailing `move_sub` lead byte signaling
/// an inline [`anim::AnimWireSnapshot`] after `tasks` (`mflag::KNOWN` occupies bits `0..=6`).
const WIRE_HAS_ANIM: u8 = 1 << 7;
/// Maximum sealed UDP datagram size (bytes) to avoid IP fragmentation.
pub const MAX_DATAGRAM: usize = 1100;
/// Maximum concurrent players supported by a `coop-server` instance.
pub const MAX_PLAYERS: usize = 4;
/// Maximum UTF-8 bytes in a player display name.
pub const MAX_NAME_BYTES: usize = 32;
/// Maximum UTF-8 bytes in an [`ReliableMsg::ActivityStatus`] label.
pub const MAX_ACTIVITY_LABEL_BYTES: usize = 64;
/// Maximum clothing/appearance items per chunk (64 * 8 = 512 B, well under MTU).
pub const MAX_OUTFIT_ITEMS: usize = 64;
/// Maximum fitted visual recipe hashes carried for one vehicle.
pub const MAX_VEH_RECIPES: usize = 192;
/// Maximum vehicle recipe hashes carried in a single reliable chunk (128 * 4 = 512 B, well under MTU).
pub const VEH_APPEARANCE_CHUNK_RECIPES: usize = 128;
/// Vehicle appearance mode: native 5-category fallback (additive only).
pub const VEH_LOOK_CATEGORIES: u8 = 0;
/// Vehicle appearance mode: full fitted recipe list (diff remove + add).
pub const VEH_LOOK_FULL: u8 = 1;
/// Full-pool census capacity for world pedestrians (covers 100% of verified `PED_POOL = 600` + headroom).
pub const MAX_POP_PEDS: usize = 640;
/// Full-pool census capacity for world vehicles (covers 100% of verified `VEHICLE_POOL ~ 700` + headroom).
pub const MAX_POP_VEHS: usize = 768;
/// Maximum world peds carried in one `PopPedBatch` datagram (dynamic MTU packer guarantees `<= 1050 B` sealed).
pub const MAX_POP_PED_BATCH: usize = 48;
/// Maximum world vehicles carried in one `PopVehBatch` datagram (dynamic MTU packer guarantees `<= 1050 B` sealed).
pub const MAX_POP_VEH_BATCH: usize = 32;
/// Maximum `(net_id, entity_gen)` entries per `PopPresenceManifest` fragment (sealed `<= 920 B`).
pub const MAX_POP_MANIFEST_ENTRIES: usize = 220;
/// Maximum fragments per `PopPresenceManifest` (`8 * 220 = 1,760` entities per kind).
pub const MAX_POP_MANIFEST_CHUNKS: usize = 8;
/// Strict sealed datagram ceiling for all world population UDP messages (bytes).
pub const MAX_POP_DATAGRAM_BYTES: usize = 1_050;
/// Maximum ped or vehicle IDs per single `PopDespawn` frame (use [`pop_despawn_chunks`] for unlimited totals).
pub const MAX_POP_DESPAWN_IDS: usize = 128;
/// Coordinate validity clamp (metres from origin).
pub const MAX_COORD: f32 = 20_000.0;
/// Default authoritative server tick rate (Hz).
pub const DEFAULT_TICK_HZ: u8 = 30;
/// Default UDP port.
pub const DEFAULT_PORT: u16 = 27060;
/// Maximum shared vehicles tracked by one `coop-server` registry.
pub const MAX_VEHICLES: usize = 16;
/// Seat index of a vehicle's driver (`0..` are passengers).
pub const DRIVER_SEAT: i8 = -1;
/// Sentinel seat index carried with [`pflag::ON_DECK`] when standing on a shared vehicle's deck/roof.
pub const DECK_SEAT: i8 = 15;
/// Highest seat index carried on the wire.
pub const MAX_SEAT: i8 = 15;
/// Highest wanted level the title reports (`GET_PLAYER_WANTED_LEVEL`).
pub const MAX_WANTED: u8 = 6;
/// Highest valid build `1.0.2.1` vehicle door lock status (`0x14` in `FUN_140fc5030`).
pub const MAX_DOOR_LOCK_STATUS: u8 = 20;
/// Largest damage one [`Impact`] may carry.
pub const MAX_IMPACT_DAMAGE: u16 = 1000;
/// Verified build `1.0.2.1` 64-bit model keys for the primary and secondary protagonists
/// and the non-playable loading-screen placeholder ped.
pub const PRIMARY_MODEL_KEY: u64 = 0xfbf1_dae4_1545_b75d;
pub const SECONDARY_MODEL_KEY: u64 = 0x6b13_b6b4_3f95_9856;
pub const PLACEHOLDER_MODEL_KEY: u64 = 0xb7b4_fc80_6678_d5d2;

/// Standard `MurmurHash3_x64_128` hash returning `(low_64, high_64)`.
pub fn murmur3_x64_128(data: &[u8], seed: u64) -> (u64, u64) {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;

    #[inline]
    fn fmix64(mut k: u64) -> u64 {
        k ^= k >> 33;
        k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
        k ^= k >> 33;
        k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        k ^ (k >> 33)
    }

    let mut h1 = seed;
    let mut h2 = seed;
    let (blocks, tail) = data.as_chunks::<16>();
    for block in blocks {
        let mut k1 = u64::from_le_bytes(block[0..8].try_into().unwrap());
        let mut k2 = u64::from_le_bytes(block[8..16].try_into().unwrap());
        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1.rotate_left(27).wrapping_add(h2).wrapping_mul(5).wrapping_add(0x52dc_e729);
        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
        h2 = h2.rotate_left(31).wrapping_add(h1).wrapping_mul(5).wrapping_add(0x3849_5ab5);
    }

    if !tail.is_empty() {
        let mut k1 = 0u64;
        let mut k2 = 0u64;
        for (i, &b) in tail.iter().enumerate() {
            if i < 8 {
                k1 |= u64::from(b) << (i * 8);
            } else {
                k2 |= u64::from(b) << ((i - 8) * 8);
            }
        }
        if tail.len() > 8 {
            k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
            h2 ^= k2;
        }
        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
    }

    let len = data.len() as u64;
    h1 ^= len;
    h2 ^= len;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    h1 = fmix64(h1);
    h2 = fmix64(h2);
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    (h1, h2)
}

/// Computes build `1.0.2.1`'s 64-bit model key for an asset name: lowercase ASCII
/// fed to `MurmurHash3_x64_128(name, seed = 0)` taking the low 64 bits.
pub fn model_key(name: &str) -> u64 {
    let lower: Vec<u8> = name.trim().bytes().map(|b| b.to_ascii_lowercase()).collect();
    if lower.is_empty() {
        return 0;
    }
    murmur3_x64_128(&lower, 0).0
}

/// Parses either a 64-bit hex model key (`0x...` or 16 hex digits) or a model asset name
/// (hashed via [`model_key`]), returning `None` for empty or invalid/zero hex input.
pub fn parse_model_key(input: &str) -> Option<u64> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        let clean: String = hex.chars().filter(|&c| c != '_').collect();
        return u64::from_str_radix(&clean, 16).ok().filter(|&v| v != 0);
    }
    if trimmed.len() == 16 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return u64::from_str_radix(trimmed, 16).ok().filter(|&v| v != 0);
    }
    let key = model_key(trimmed);
    (key != 0).then_some(key)
}

/// Player state flag bitmask carried on every [`PlayerState`].
pub mod pflag {
    pub const CROUCH: u16 = 1 << 0;
    pub const AIM: u16 = 1 << 1;
    pub const SPRINT: u16 = 1 << 2;
    pub const PAUSED: u16 = 1 << 3;
    pub const DEAD: u16 = 1 << 4;
    pub const IN_MISSION: u16 = 1 << 5;
    pub const IN_CUTSCENE: u16 = 1 << 6;
    pub const JUMPING: u16 = 1 << 7;
    pub const FALLING: u16 = 1 << 8;
    pub const SWIMMING: u16 = 1 << 9;
    /// Seated in a vehicle: [`super::PlayerState::vehicle_net_id`] and
    /// [`super::PlayerState::seat`] are on the wire.
    pub const IN_VEHICLE: u16 = 1 << 10;
    /// Ragdolled (a knockdown, a fall): clones stop steering while it plays.
    pub const RAGDOLL: u16 = 1 << 11;
    /// Performing a hand-to-hand melee swing: stand-ins play `TASK_MELEE`.
    pub const MELEE: u16 = 1 << 12;
    /// Standing on foot atop a shared vehicle's deck/roof (not seated):
    /// [`super::PlayerState::vehicle_net_id`], [`super::PlayerState::seat`] (`DECK_SEAT`),
    /// and [`super::PlayerState::deck_offset`] are on the wire.
    pub const ON_DECK: u16 = 1 << 13;
    /// Climbing a fence, wall, ledge or ladder (or vaulting): stand-ins play `TASK_CLIMB`.
    pub const CLIMBING: u16 = 1 << 14;
    /// Using a ped scenario (smoking, drinking, leaning, sitting...):
    /// [`super::PlayerState::scenario_hash`] is on the wire (0 = the nearest world scenario point).
    pub const SCENARIO: u16 = 1 << 15;
    pub const KNOWN: u16 = 0xffff;
    /// The flags that put [`super::PlayerState::scenario_hash`] on the wire: [`SCENARIO`]
    /// (the scenario type hash) or [`MELEE`] (the live melee action hash). The two are
    /// mutually exclusive on the sender, so one 4-byte field carries either.
    pub const HASH_CARRIERS: u16 = SCENARIO | MELEE;
}

/// Optional on-foot movement sub-state bitmask carried in [`PlayerState::move_sub`]
/// (omitted on the wire when `0`, adding zero bytes during normal locomotion/driving).
pub mod mflag {
    /// Climbing a vertical ladder (`IS_PED_CLIMBING_LADDER`).
    pub const LADDER: u8 = 1 << 0;
    /// Fully submerged underwater swimming (`IS_PED_SWIMMING_UNDER_WATER` or submerged >= 0.92).
    pub const UNDERWATER: u8 = 1 << 1;
    /// Actively diving / plunging underwater (`IS_PED_DIVING`).
    pub const DIVING: u8 = 1 << 2;
    /// Taking cover behind a wall, barrier, or vehicle (`IS_PED_IN_COVER`).
    pub const IN_COVER: u8 = 1 << 3;
    /// Vaulting over a low barrier/ledge (`IS_PED_VAULTING`).
    pub const VAULTING: u8 = 1 << 4;
    /// Active movement clipset hash carried in [`super::PlayerState::scenario_hash`]
    /// when neither `pflag::SCENARIO` nor `pflag::MELEE` owns that field.
    pub const CLIPSET: u8 = 1 << 5;
    /// Combat action stance active (`IS_PED_USING_ACTION_MODE` -> `SET_PED_USING_ACTION_MODE`).
    pub const ACTION_MODE: u8 = 1 << 6;
    pub const KNOWN: u8 = 0x7f;
}

/// Most native task type ids carried in one [`TaskSig`].
pub const MAX_TASK_SIG: usize = 12;
/// Largest valid native task type id (11 bits; `0x7ff` is the engine's invalid marker).
pub const MAX_TASK_TYPE: u16 = 0x7fe;

/// The distinct native task type ids a player's ped runs right now (all task trees,
/// walk order, capped at [`MAX_TASK_SIG`]). Empty = not observed. Omitted on the wire
/// when empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TaskSig {
    pub len: u8,
    pub ids: [u16; MAX_TASK_SIG],
}

impl TaskSig {
    /// Distinct valid ids from `ids` in order, capped at [`MAX_TASK_SIG`].
    pub fn from_ids(ids: impl IntoIterator<Item = u16>) -> TaskSig {
        let mut sig = TaskSig::default();
        for id in ids {
            if usize::from(sig.len) >= MAX_TASK_SIG {
                break;
            }
            if id <= MAX_TASK_TYPE && !sig.contains(id) {
                sig.ids[usize::from(sig.len)] = id;
                sig.len += 1;
            }
        }
        sig
    }

    pub fn as_slice(&self) -> &[u16] {
        &self.ids[..usize::from(self.len).min(MAX_TASK_SIG)]
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn contains(&self, id: u16) -> bool {
        self.as_slice().contains(&id)
    }
}

/// Whether `flags` and `move_sub` carry a valid `scenario_hash` payload on the wire
/// (scenario type hash, melee action hash, or active movement clipset hash).
pub const fn carries_hash(flags: u16, move_sub: u8) -> bool {
    (flags & pflag::HASH_CARRIERS != 0) || (move_sub & mflag::CLIPSET != 0)
}

/// Shared vehicle flag bitmask carried on every [`VehicleState`] and [`PopVehState`].
pub mod vflag {
    pub const HANDBRAKE: u16 = 1 << 0;
    pub const SIRENS: u16 = 1 << 1;
    pub const ENGINE_ON: u16 = 1 << 2;
    pub const ON_WHEELS: u16 = 1 << 3;
    pub const BRAKE_LIGHTS: u16 = 1 << 4;
    /// Story mission vehicle owned by the mission host (`VehicleRequestControl` refused).
    pub const MISSION_LOCKED: u16 = 1 << 5;
    /// Emergency / police pursuit unit (Tier-0 priority).
    pub const POLICE_UNIT: u16 = 1 << 6;
    /// Quantized throttle level bits (2-bit magnitude: 0 = 0%, 1 = 33%, 2 = 66%, 3 = 100%).
    pub const THROTTLE_LO: u16 = 1 << 7;
    pub const THROTTLE_HI: u16 = 1 << 8;
    /// Throttle is applied in reverse gear (negative throttle).
    pub const REVERSE: u16 = 1 << 9;
    /// Active wheel burnout (`IS_VEHICLE_IN_BURNOUT` -> wheeled-guarded `SET_VEHICLE_BURNOUT`).
    pub const BURNOUT: u16 = 1 << 10;
    /// Low-beam headlights on (`GET_VEHICLE_LIGHT_ON(veh, 0xc6a2c4f2)` -> `SET_VEHICLE_HEADLIGHT_STATE`).
    pub const LIGHTS_ON: u16 = 1 << 11;
    /// High-beam fullbeams on (`GET_VEHICLE_LIGHT_ON(veh, 0xe3a0bac9)` -> `SET_VEHICLE_FULLBEAM`).
    pub const HIGH_BEAMS: u16 = 1 << 12;
    /// Left turn indicator blinking (`IS_VEHICLE_INDICATOR_LIGHT_ON(veh, true)` -> `SET_VEHICLE_INDICATOR_LIGHTS`).
    pub const INDICATOR_LEFT: u16 = 1 << 13;
    /// Right turn indicator blinking (`IS_VEHICLE_INDICATOR_LIGHT_ON(veh, false)` -> `SET_VEHICLE_INDICATOR_LIGHTS`).
    pub const INDICATOR_RIGHT: u16 = 1 << 14;
    /// Driver holding vehicle horn (`IS_PED_PRESSING_HORN` -> `PLAY_VEHICLE_HORN_FOR_DURATION` / `STOP_VEHICLE_HORN`).
    pub const HORN: u16 = 1 << 15;
    pub const KNOWN: u16 = 0xffff;

    /// Encodes a signed throttle value (`-1.0..=1.0`) into [`THROTTLE_LO`], [`THROTTLE_HI`],
    /// and [`REVERSE`] flag bits with zero wire size growth.
    pub fn pack_throttle(throttle: f32) -> u16 {
        if !throttle.is_finite() || throttle.abs() < 0.08 {
            return 0;
        }
        let level = ((throttle.abs().clamp(0.0, 1.0) * 3.0).round() as u16).clamp(1, 3);
        let mut bits = 0u16;
        if level & 1 != 0 {
            bits |= THROTTLE_LO;
        }
        if level & 2 != 0 {
            bits |= THROTTLE_HI;
        }
        if throttle < 0.0 {
            bits |= REVERSE;
        }
        bits
    }

    /// Decodes signed throttle (`-1.0..=1.0`) from `flags`.
    pub fn unpack_throttle(flags: u16) -> f32 {
        let level = u16::from(flags & THROTTLE_LO != 0) | (u16::from(flags & THROTTLE_HI != 0) << 1);
        let mag = f32::from(level) / 3.0;
        if flags & REVERSE != 0 { -mag } else { mag }
    }
}

/// Build `1.0.2.1` verified vehicle door lock status values (`FUN_140fc5030` / `FUN_140d66510`).
pub mod door_lock {
    pub const NONE: u8 = 0;
    pub const UNLOCKED: u8 = 1;
    pub const LOCKED: u8 = 2;
    pub const LOCKOUT_PLAYER_ONLY: u8 = 3;
    pub const LOCKED_PLAYER_INSIDE: u8 = 4;
    pub const LOCKED_CAN_BE_DAMAGED: u8 = 7;
    pub const LOCKED_NO_PASSENGERS: u8 = 8;
    pub const CANNOT_ENTER: u8 = 10;
    pub const INDIVIDUAL_DOORS: u8 = 11;

    /// Normalizes a raw `GET_VEHICLE_DOOR_LOCK_STATUS` value into a safe replicated lock state.
    /// Explicitly filters out `4` (`LOCKED_PLAYER_INSIDE`, which traps seated players), `5`/`20`
    /// (alarm-triggering mission locks), `11` (`INDIVIDUAL_DOORS`, used locally for driver anti-jack
    /// and unchecked when door component is absent), and any out-of-range value, returning `NONE` (`0`).
    pub const fn sanitize_engine_status(raw: i32) -> u8 {
        match raw {
            1 => UNLOCKED,
            2 => LOCKED,
            3 => LOCKOUT_PLAYER_ONLY,
            7 => LOCKED_CAN_BE_DAMAGED,
            8 => LOCKED_NO_PASSENGERS,
            10 => CANNOT_ENTER,
            _ => NONE,
        }
    }

    /// True when `status` is a safe whole-vehicle lock value permitted to be applied on a remote peer.
    pub const fn is_safe_replicated(status: u8) -> bool {
        matches!(
            status,
            UNLOCKED | LOCKED | LOCKOUT_PLAYER_ONLY | LOCKED_CAN_BE_DAMAGED | LOCKED_NO_PASSENGERS | CANNOT_ENTER
        )
    }
}

/// Phase 4 / Beta.3 mirrored world ped flags carried on [`PopPedState`].
pub mod pop_pflag {
    pub const DEAD: u16 = 1 << 0;
    pub const COMBAT: u16 = 1 << 1;
    pub const FLEEING: u16 = 1 << 2;
    pub const RAGDOLL: u16 = 1 << 3;
    pub const IN_VEH: u16 = 1 << 4;
    /// Friendly story-mission NPC (guest impacts are discarded server-side).
    pub const MISSION_FRIENDLY: u16 = 1 << 5;
    /// `veh_net_id` refers to a `SharedVehicle.net_id` rather than a `PopVeh.net_id`.
    pub const PARENT_SHARED_VEH: u16 = 1 << 6;
    /// Wire-only hint: ped is seated inside `veh_net_id`; position/velocity/heading are inherited from the parent vehicle.
    pub const SEATED_COMPACT: u16 = 1 << 7;
    /// Non-human animal/wildlife ped (`!IsPedHuman`), allowing server and Mirror to enforce animal caps/rules pre-load.
    pub const NON_HUMAN: u16 = 1 << 8;
    pub const KNOWN: u16 = 0x01ff;
}

/// Reason codes carried by [`ReliableMsg::PopDespawn`].
pub mod pop_despawn_reason {
    /// Entity left the Owner's live pool or vanished from `LocalPopSnapshot`.
    pub const EXPLICIT_OWNER: u8 = 0;
    /// Entity exited the shared zone hysteresis radius (`> 190 m`).
    pub const SCOPE_EXIT: u8 = 1;
    /// World vehicle was promoted in place to a `SharedVehicle` (Mirror releases in place without deleting).
    pub const PROMOTED_SHARED: u8 = 2;
    /// Unmatched remnant retired after spatial authority handover grace (`2,500 ms`).
    pub const MIGRATION_RETIRED: u8 = 3;
    /// Absent from `>= 2` consecutive complete `PopPresenceManifest`s or expired past orphan lease.
    pub const MANIFEST_EXPIRED: u8 = 4;
    /// Explicit physical-pressure headroom demotion.
    pub const HEADROOM_EVICTED: u8 = 5;
    /// Profile Off, solo decoupling, or session reset.
    pub const SESSION_RESET: u8 = 6;
    pub const MAX_KNOWN: u8 = 6;
}

/// Action and activity-kind codes carried by [`ReliableMsg::ActivityCmd`] and [`ReliableMsg::ActivityStatus`].
pub mod activity {
    pub const ACTION_START: u8 = 1;
    pub const ACTION_STOP: u8 = 2;
    pub const ACTION_VOTE: u8 = 3;
    pub const ACTION_STATUS: u8 = 4;
    /// Test Bot solo-verification helper: claim (`param=1`) or release (`param=0`) simulated cell ownership.
    pub const ACTION_CLAIM_SIM_OWNER: u8 = 10;

    pub const KIND_NONE: u8 = 0;
    pub const KIND_WANTED_ESCAPE: u8 = 1;
    pub const KIND_CHECKPOINT_RUN: u8 = 2;
    pub const KIND_HOLDOUT: u8 = 3;
}

/// Open-world population sync profile (`Off`, `Light`, `Medium`, `Heavy`, `Full`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum PopProfile {
    Off = 0,
    Light = 1,
    Medium = 2,
    Heavy = 3,
    /// Full shared-zone census (`MAX_POP_VEHS = 768`, `MAX_POP_PEDS = 640`); materialization
    /// remains strictly bounded by verified physical engine ceilings.
    #[default]
    Full = 4,
}

impl PopProfile {
    pub fn from_u8(b: u8) -> Option<PopProfile> {
        match b {
            0 => Some(PopProfile::Off),
            1 => Some(PopProfile::Light),
            2 => Some(PopProfile::Medium),
            3 => Some(PopProfile::Heavy),
            4 => Some(PopProfile::Full),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Option<PopProfile> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "none" => Some(PopProfile::Off),
            "light" | "1" | "low" => Some(PopProfile::Light),
            "medium" | "2" | "med" => Some(PopProfile::Medium),
            "heavy" | "3" | "high" => Some(PopProfile::Heavy),
            "full" | "4" | "all" | "uncapped" => Some(PopProfile::Full),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            PopProfile::Off => "off",
            PopProfile::Light => "light",
            PopProfile::Medium => "medium",
            PopProfile::Heavy => "heavy",
            PopProfile::Full => "full",
        }
    }

    pub fn is_full(self) -> bool {
        self == PopProfile::Full
    }

    /// Maximum `(vehicles, peds)` census capacity per healthy recipient.
    pub fn caps(self) -> (usize, usize) {
        match self {
            PopProfile::Off => (0, 0),
            PopProfile::Light => (6, 12),
            PopProfile::Medium => (12, 24),
            PopProfile::Heavy => (20, 36),
            PopProfile::Full => (MAX_POP_VEHS, MAX_POP_PEDS),
        }
    }
}

/// Classification of one Phase 4 replicated world pedestrian.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum PopPedKind {
    #[default]
    Ambient = 0,
    Police = 1,
    MissionHostile = 2,
    Combat = 3,
}

impl PopPedKind {
    pub fn from_u8(b: u8) -> Option<PopPedKind> {
        match b {
            0 => Some(PopPedKind::Ambient),
            1 => Some(PopPedKind::Police),
            2 => Some(PopPedKind::MissionHostile),
            3 => Some(PopPedKind::Combat),
            _ => None,
        }
    }
}

/// Classification of one Phase 4 replicated world vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum PopVehKind {
    #[default]
    Ambient = 0,
    Police = 1,
    MissionLocked = 2,
}

impl PopVehKind {
    pub fn from_u8(b: u8) -> Option<PopVehKind> {
        match b {
            0 => Some(PopVehKind::Ambient),
            1 => Some(PopVehKind::Police),
            2 => Some(PopVehKind::MissionLocked),
            _ => None,
        }
    }
}

/// Compact world pedestrian state (`model_hash` set on keyframes, `0` on deltas).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PopPedState {
    pub net_id: u16,
    pub entity_gen: u16,
    pub kind: PopPedKind,
    pub priority_tier: u8,
    pub model_hash: u64,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub health: u16,
    pub weapon: u32,
    pub variation_hash: u32,
    pub flags: u16,
    pub veh_net_id: u32,
    pub seat: i8,
}

/// Compact world vehicle state (`model_hash` set on keyframes, `0` on deltas).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PopVehState {
    pub net_id: u16,
    pub entity_gen: u16,
    pub kind: PopVehKind,
    pub veh_kind: VehicleKind,
    pub priority_tier: u8,
    pub pop_type: u8,
    pub model_hash: u64,
    pub look_hash: u32,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub rot: [f32; 3],
    pub steer_i8: i8,
    pub flags: u16,
}

/// Compact periodic population funnel telemetry report (`ReliableMsg::PopTelemetryReport`, `41 B`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PopTelemetrySummary {
    pub pop_epoch: u32,
    /// `0 = Solo/Off`, `1 = Owner`, `2 = Mirror`.
    pub role: u8,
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
    pub overflow_peds: u16,
    pub overflow_vehs: u16,
    pub defer_script_veh_headroom: u16,
    pub defer_ped_pool_watermark: u16,
    pub defer_pending_veh_guard: u16,
    pub defer_model_budget_busy: u16,
    pub defer_waiting_parent_veh: u16,
    pub defer_other: u16,
}

/// How a vehicle moves (and so how its proxy is steered).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum VehicleKind {
    /// Four or more wheels on the ground (cars, vans, trucks, quads).
    #[default]
    Ground = 0,
    /// Two wheels (motorcycles, bicycles).
    Bike = 1,
    /// A hull on water.
    Boat = 2,
    /// Helicopters and planes.
    Air = 3,
}

impl VehicleKind {
    pub fn from_u8(b: u8) -> Option<VehicleKind> {
        match b {
            0 => Some(VehicleKind::Ground),
            1 => Some(VehicleKind::Bike),
            2 => Some(VehicleKind::Boat),
            3 => Some(VehicleKind::Air),
            _ => None,
        }
    }

    /// The model record's vehicle type field (`[model_info + 0x1DC]`, as the
    /// title's `IS_THIS_MODEL_A_*` commands read it): 0 car and 2 quad on the
    /// ground, 7..=8 two wheels, 9..=11 water, 1 plane and 5 helicopter in
    /// the air; anything else (trains, unknown) is `None`.
    pub fn from_vehicle_type(t: u32) -> Option<VehicleKind> {
        match t {
            0 | 2 => Some(VehicleKind::Ground),
            7 | 8 => Some(VehicleKind::Bike),
            9..=11 => Some(VehicleKind::Boat),
            1 | 5 => Some(VehicleKind::Air),
            _ => None,
        }
    }

    /// Wheeled: the ground holds it (suspension owns pitch, roll and height).
    pub fn on_wheels(self) -> bool {
        matches!(self, VehicleKind::Ground | VehicleKind::Bike)
    }

    pub fn name(self) -> &'static str {
        match self {
            VehicleKind::Ground => "ground",
            VehicleKind::Bike => "bike",
            VehicleKind::Boat => "boat",
            VehicleKind::Air => "air",
        }
    }
}

/// What hit a player's clone (and so how far away the attacker may be).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ImpactKind {
    Melee = 1,
    Bullet = 2,
    Vehicle = 3,
    Explosion = 4,
}

impl ImpactKind {
    pub fn from_u8(b: u8) -> Option<ImpactKind> {
        match b {
            1 => Some(ImpactKind::Melee),
            2 => Some(ImpactKind::Bullet),
            3 => Some(ImpactKind::Vehicle),
            4 => Some(ImpactKind::Explosion),
            _ => None,
        }
    }

    /// The farthest an attacker may stand from its target (m).
    pub fn reach_m(self) -> f32 {
        match self {
            ImpactKind::Melee => 12.0,
            ImpactKind::Vehicle => 40.0,
            ImpactKind::Bullet | ImpactKind::Explosion => 300.0,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ImpactKind::Melee => "melee",
            ImpactKind::Bullet => "bullet",
            ImpactKind::Vehicle => "vehicle",
            ImpactKind::Explosion => "explosion",
        }
    }
}

/// A hit the attacker's game saw on the target's clone, carried reliably to
/// the target's own game (which applies it with `APPLY_DAMAGE_TO_PED`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Impact {
    pub target_id: u8,
    /// Filled by `coop-server` (the sender's slot); ignored from clients.
    pub attacker_id: u8,
    pub kind: ImpactKind,
    pub damage: u16,
    pub weapon: u32,
    /// The bone the title says was hit (`-1` unknown).
    pub bone: i32,
    pub at: [f32; 3],
}

/// Server-authoritative revive state of one player.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ReviveKind {
    #[default]
    Alive = 0,
    /// Down and waiting for a teammate (bleeding out).
    Downed = 1,
    /// A teammate kneels beside them; progress climbs while they stay.
    Reviving = 2,
    /// Bled out: respawns cleanly.
    Dead = 3,
}

impl ReviveKind {
    pub fn from_u8(b: u8) -> Option<ReviveKind> {
        match b {
            0 => Some(ReviveKind::Alive),
            1 => Some(ReviveKind::Downed),
            2 => Some(ReviveKind::Reviving),
            3 => Some(ReviveKind::Dead),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ReviveKind::Alive => "alive",
            ReviveKind::Downed => "downed",
            ReviveKind::Reviving => "reviving",
            ReviveKind::Dead => "dead",
        }
    }
}

/// Protagonist role assigned deterministically by `coop-server`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Protagonist {
    #[default]
    Any = 0,
    Primary = 1,
    Secondary = 2,
}

impl Protagonist {
    pub fn from_u8(b: u8) -> Option<Protagonist> {
        match b {
            0 => Some(Protagonist::Any),
            1 => Some(Protagonist::Primary),
            2 => Some(Protagonist::Secondary),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Option<Protagonist> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "any" | "0" | "" => Some(Protagonist::Any),
            "primary" | "p1" | "a" | "1" => Some(Protagonist::Primary),
            "secondary" | "p2" | "b" | "2" => Some(Protagonist::Secondary),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Protagonist::Any => "auto",
            Protagonist::Primary => "primary",
            Protagonist::Secondary => "secondary",
        }
    }

    pub fn other(self) -> Protagonist {
        match self {
            Protagonist::Primary => Protagonist::Secondary,
            Protagonist::Secondary => Protagonist::Primary,
            Protagonist::Any => Protagonist::Primary,
        }
    }

    /// `true` for the two unique story protagonist slots (`Primary` / `Secondary`),
    /// `false` for `Any` (auto-request or 3rd/4th extra non-protagonist co-op slot).
    pub const fn is_protagonist(self) -> bool {
        matches!(self, Protagonist::Primary | Protagonist::Secondary)
    }

    /// Deterministic session/world host priority rank (`Primary < Secondary < Any`),
    /// ensuring 3rd/4th extra (`Any`) peers never outrank a live protagonist.
    pub const fn host_priority_rank(self) -> u8 {
        match self {
            Protagonist::Primary => 0,
            Protagonist::Secondary => 1,
            Protagonist::Any => 2,
        }
    }
}

/// Assigns a deterministic protagonist role given currently active peers' roles:
/// - `Primary` and `Secondary` are strictly unique (at most one active peer each).
/// - For 1–2 players, explicit preferences are honored when free, falling back to the
///   remaining protagonist slot (`Any` assigns `Primary`, then `Secondary`).
/// - Once BOTH `Primary` and `Secondary` are occupied, 3rd/4th players receive
///   `Protagonist::Any` (extra non-protagonist co-op slot) regardless of request so
///   story protagonists and story-host authority are never duplicated.
/// - Reuses freed protagonist slots cleanly when a protagonist disconnects.
pub fn assign_role(requested: Protagonist, taken: &[Protagonist]) -> Protagonist {
    let has_primary = taken.contains(&Protagonist::Primary);
    let has_secondary = taken.contains(&Protagonist::Secondary);
    match requested {
        Protagonist::Primary if !has_primary => Protagonist::Primary,
        Protagonist::Secondary if !has_secondary => Protagonist::Secondary,
        _ => {
            if !has_primary {
                Protagonist::Primary
            } else if !has_secondary {
                Protagonist::Secondary
            } else {
                Protagonist::Any
            }
        }
    }
}

/// Why `coop-server` refused a `Hello`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RefuseReason {
    BadVersion = 1,
    ServerFull = 2,
    BadName = 3,
    ShuttingDown = 4,
}

impl RefuseReason {
    pub fn from_u8(b: u8) -> Option<RefuseReason> {
        match b {
            1 => Some(RefuseReason::BadVersion),
            2 => Some(RefuseReason::ServerFull),
            3 => Some(RefuseReason::BadName),
            4 => Some(RefuseReason::ShuttingDown),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            RefuseReason::BadVersion => "protocol version mismatch",
            RefuseReason::ServerFull => "server full",
            RefuseReason::BadName => "invalid player name",
            RefuseReason::ShuttingDown => "server shutting down",
        }
    }
}

/// Why a peer left the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LeaveReason {
    Quit = 1,
    Timeout = 2,
    Kicked = 3,
    ServerShutdown = 4,
}

impl LeaveReason {
    pub fn from_u8(b: u8) -> Option<LeaveReason> {
        match b {
            1 => Some(LeaveReason::Quit),
            2 => Some(LeaveReason::Timeout),
            3 => Some(LeaveReason::Kicked),
            4 => Some(LeaveReason::ServerShutdown),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            LeaveReason::Quit => "disconnected",
            LeaveReason::Timeout => "timed out",
            LeaveReason::Kicked => "kicked",
            LeaveReason::ServerShutdown => "server shutting down",
        }
    }
}

/// Unreliable 30 Hz player kinematic & stance snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PlayerState {
    pub player_id: u8,
    pub seq: u32,
    pub time_ms: u32,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub flags: u16,
    pub weapon_hash: u32,
    pub health: u16,
    pub max_health: u16,
    pub move_speed: f32,
    pub model_key: u64,
    pub outfit_hash: u32,
    /// Wrapping count of shots fired (clones show each new one, at zero damage).
    pub shots: u8,
    pub aim_at: [f32; 3],
    /// The shared vehicle the player sits in (`pflag::IN_VEHICLE`) or stands on (`pflag::ON_DECK`); 0 = none.
    pub vehicle_net_id: u32,
    /// Their seat ([`DRIVER_SEAT`], `0..`, or [`DECK_SEAT`] with [`pflag::ON_DECK`]).
    pub seat: i8,
    /// Vehicle-local offset `[right, forward, up]` in metres while [`pflag::ON_DECK`] (`!IN_VEHICLE`).
    pub deck_offset: [f32; 3],
    /// The scenario type hash while [`pflag::SCENARIO`] (0 = the nearest world scenario point),
    /// or the live melee action hash while [`pflag::MELEE`] (0 = unknown: the receiver picks a
    /// validated default). Never on the wire without one of [`pflag::HASH_CARRIERS`].
    pub scenario_hash: u32,
    /// Optional on-foot movement sub-state bitmask ([`mflag`]: ladder, underwater, diving, cover,
    /// vaulting). Omitted on the wire when `0`.
    pub move_sub: u8,
    /// Native task type ids the player's ped runs (diagnostic task mirror). Omitted when empty.
    pub tasks: TaskSig,
    /// Beta.2 Option B concurrent animation layer snapshot + recent edge trail.
    /// Omitted on the wire when empty (`0` extra bytes -> Fallback A).
    pub anim: anim::AnimWireSnapshot,
}

impl PlayerState {
    pub fn has(&self, bit: u16) -> bool {
        self.flags & bit != 0
    }

    pub fn health_pct(&self) -> u8 {
        if self.max_health == 0 {
            return if self.health > 0 { 100 } else { 0 };
        }
        ((u32::from(self.health) * 100) / u32::from(self.max_health)).min(100) as u8
    }
}

/// Server-authoritative world clock & weather tick.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WorldTick {
    pub server_tick: u32,
    pub clock_hour: u8,
    pub clock_min: u8,
    pub clock_sec: u8,
    pub weather_hash: u32,
    pub wind_speed: f32,
    pub wind_dir: f32,
    pub rain: f32,
    pub snow: f32,
}

/// Unreliable 30 Hz kinematic snapshot of one shared vehicle, streamed by its
/// current owner and relayed by `coop-server` to everyone else.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct VehicleState {
    pub net_id: u32,
    pub owner_id: u8,
    pub seq: u32,
    pub time_ms: u32,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    /// `[pitch, roll, heading]` in radians (heading 0 north, counter-clockwise).
    pub rot: [f32; 3],
    pub flags: u16,
    /// Quantized front-wheel steering bias (`-127..=127` -> `-1.0..=1.0`, positive = left).
    pub steer_i8: i8,
    /// Angular yaw rate in milliradians/second (for centripetal-arc extrapolation).
    pub yaw_rate_mrad: i16,
}

impl VehicleState {
    pub fn has(&self, bit: u16) -> bool {
        self.flags & bit != 0
    }
}

/// Unreliable fast-lane messages (30 Hz / low-latency).
#[derive(Debug, Clone, PartialEq)]
pub enum UnreliableMsg {
    PlayerState(PlayerState),
    WorldTick(WorldTick),
    /// Standalone reliable-channel ACK flush when no outbound reliable message is pending.
    RelAck { ack: u32, ack_bits: u32 },
    /// Phase 2 shared vehicle snapshot (owner -> server -> everyone else).
    VehicleState(VehicleState),
    /// Mirrored world pedestrians batch (dynamic MTU-packed `<= 1,050 B` sealed).
    PopPedBatch {
        pop_epoch: u32,
        cell_x: i16,
        cell_y: i16,
        seq: u16,
        entities: Vec<PopPedState>,
    },
    /// Mirrored world vehicles batch (dynamic MTU-packed `<= 1,050 B` sealed).
    PopVehBatch {
        pop_epoch: u32,
        cell_x: i16,
        cell_y: i16,
        seq: u16,
        entities: Vec<PopVehState>,
    },
    /// Universal skeletal pose snapshot for a remote player or world pedestrian.
    PedPose(PedPoseState),
    /// Fragmented full-pool presence manifest (`1..=8` chunks × `220` entries, `<= 920 B` sealed).
    PopPresenceManifest {
        pop_epoch: u32,
        manifest_seq: u16,
        is_veh: bool,
        chunk_idx: u8,
        chunk_count: u8,
        total_entities: u16,
        entries: Vec<(u16, u16)>,
    },
    /// Wire `v30` Global Active paged snapshot / incremental birth batch (`<= 26` entries, `<= 1,032 B` sealed).
    PopGlobalPage {
        sync_epoch: u32,
        snapshot_seq: u16,
        is_veh: bool,
        page_idx: u16,
        page_count: u16,
        server_total_peds: u16,
        server_total_vehs: u16,
        entries: Vec<GlobalPopEntry>,
    },
    /// Wire `v30` Global Active compact Tier 2/3 pose & speed delta batch (`<= 39` deltas, `<= 1,013 B` sealed).
    PopGlobalDelta {
        sync_epoch: u32,
        is_veh: bool,
        server_total_peds: u16,
        server_total_vehs: u16,
        deltas: Vec<GlobalPopDelta>,
    },
}

/// Reliable ACK-tracked messages (guaranteed, deduplicated).
#[derive(Debug, Clone, PartialEq)]
pub enum ReliableMsg {
    Hello {
        client_ver: u8,
        name: String,
        requested_role: Protagonist,
    },
    Welcome {
        player_id: u8,
        assigned_role: Protagonist,
        max_players: u8,
        tick_hz: u8,
        server_time_ms: u64,
    },
    Refuse {
        reason: RefuseReason,
    },
    PlayerJoined {
        player_id: u8,
        role: Protagonist,
        name: String,
    },
    PlayerLeft {
        player_id: u8,
        reason: LeaveReason,
    },
    Appearance {
        player_id: u8,
        model_key: u64,
        outfit_hash: u32,
        chunk_idx: u8,
        chunk_count: u8,
        items: Vec<(u32, u32)>,
    },
    Waypoint {
        player_id: u8,
        active: bool,
        x: f32,
        y: f32,
        z: f32,
    },
    Ping {
        sent_ms: u64,
    },
    Pong {
        sent_ms: u64,
        server_ms: u64,
    },
    Goodbye {
        player_id: u8,
    },
    /// Client -> server: a vehicle this client drives has no network id yet.
    /// `tag` is the client's own handle, echoed back in [`ReliableMsg::VehicleSpawned`].
    /// `promoted_pop_net_id` is non-zero when promoting an existing mirrored/world vehicle in place.
    VehicleRegister {
        tag: u32,
        model: u64,
        kind: VehicleKind,
        pos: [f32; 3],
        heading: f32,
        promoted_pop_net_id: u16,
    },
    /// Server -> everyone: a shared vehicle exists with canonical `net_id`.
    VehicleSpawned {
        net_id: u32,
        owner_id: u8,
        tag: u32,
        model: u64,
        kind: VehicleKind,
        pos: [f32; 3],
        heading: f32,
    },
    /// Client -> server: take network ownership (e.g. sat in the driver seat).
    VehicleRequestControl {
        net_id: u32,
        seat: i8,
    },
    /// Server -> everyone: atomic ownership transfer (never two owners).
    VehicleOwnerChanged {
        net_id: u32,
        new_owner_id: u8,
    },
    /// Client (owner) -> server, and server -> everyone: the vehicle is gone.
    VehicleDespawn {
        net_id: u32,
    },
    /// Visual recipe snapshot for a shared vehicle (`is_pop == false`) or an
    /// OneSync world/NPC vehicle (`is_pop == true`), split into MTU-safe chunks.
    VehicleAppearance {
        is_pop: bool,
        net_id: u32,
        mode: u8,
        look_hash: u32,
        chunk_idx: u8,
        chunk_count: u8,
        recipes: Vec<u32>,
    },
    /// Mechanical and visual damage snapshot for a shared (`is_pop == false`) or
    /// OneSync world/NPC vehicle (`is_pop == true`).
    VehicleDamage {
        is_pop: bool,
        net_id: u32,
        damage: VehicleDamageState,
    },
    /// Attacker -> server -> the target's owner.
    Impact(Impact),
    /// Server -> everyone: the authoritative revive state of `player_id`.
    ReviveState {
        player_id: u8,
        state: ReviveKind,
        reviver_id: u8,
        progress_pct: u8,
    },
    /// Client -> server: the local wanted level, and the party epoch it last applied.
    WantedReport {
        level: u8,
        epoch: u16,
    },
    /// Server -> everyone: the authoritative party wanted level.
    WantedLevel {
        level: u8,
        epoch: u16,
    },
    /// An explosion the sender's player caused, shown everywhere else with
    /// zero damage (the damage itself travels as `Impact`s).
    Explosion {
        player_id: u8,
        exp_type: i32,
        at: [f32; 3],
    },
    /// Server -> client: authoritative cell ownership, profile, and epoch fence.
    ZoneAssignment {
        cell_x: i16,
        cell_y: i16,
        owner_id: u8,
        profile: PopProfile,
        solo: bool,
        pop_epoch: u32,
    },
    /// Server -> client (or owner -> server): explicitly remove mirrored world entities.
    PopDespawn {
        pop_epoch: u32,
        reason: u8,
        peds: Vec<u16>,
        vehicles: Vec<u16>,
    },
    /// Phase 4 non-owner -> server -> entity owner: hit on a mirrored world ped/vehicle.
    PopEntityImpact {
        is_vehicle: bool,
        net_id: u16,
        damage: u16,
        weapon: u32,
        bone: i32,
        at: [f32; 3],
    },
    /// Phase 4 client/launcher -> server: start, stop, or vote on a co-op activity.
    ActivityCmd {
        action: u8,
        kind: u8,
        param: u16,
    },
    /// Phase 4 server -> all clients: authoritative co-op activity HUD & objective status.
    ActivityStatus {
        state: u8,
        kind: u8,
        progress_pct: u8,
        timer_sec: u16,
        score: u32,
        target_pos: [f32; 3],
        label: String,
    },
    /// Client -> server (1 Hz): pool occupancy, verified script/pending vehicle watermarks, and FPS health.
    ClientHealthReport {
        ped_pool_pct: u8,
        veh_pool_pct: u8,
        alloc_frag_pct: u8,
        fps_ok: bool,
        script_veh_used: u16,
        script_veh_cap: u16,
        pending_veh_used: u16,
        ped_pool_used: u16,
    },
    /// Sandbox / Co-op Trainer client <-> server: authoritative clock, weather & friendly-fire override.
    AdminWorld {
        clock_hour: Option<u8>,
        clock_minute: Option<u8>,
        freeze_clock: Option<bool>,
        weather_hash: Option<u32>,
        friendly_fire: Option<bool>,
    },
    /// Beta.1 Option B Primary host client -> server: explicit F1 story confirmation or objective mark.
    StoryCmd(StoryCmd),
    /// Beta.1 Option B server -> all clients: authoritative story mission state snapshot.
    StoryState(StoryState),
    /// Beta.2 Option B server -> joining/reconnecting client: aged, sanitized animation snapshot
    /// for one existing peer (sent strictly after `PlayerJoined`; never carries stale finite impulses).
    AnimSnapshot {
        player_id: u8,
        anim: anim::AnimWireSnapshot,
    },
    /// Beta.3 client -> server (0.5 Hz): compact 6-stage population funnel & overflow telemetry.
    PopTelemetryReport(PopTelemetrySummary),
    /// Wire `v30` client -> server: request missing global pages or full resync after loss/reconnect.
    PopGlobalSyncReq {
        sync_epoch: u32,
        snapshot_seq: u16,
        full_resync: bool,
        missing_ped_pages: Vec<u16>,
        missing_veh_pages: Vec<u16>,
    },
    /// Wire `v30` server -> all clients: generation-fenced explicit removal from Global Active cache.
    PopGlobalDespawn {
        sync_epoch: u32,
        reason: u8,
        server_total_peds: u16,
        server_total_vehs: u16,
        peds: Vec<(u16, u16)>,
        vehicles: Vec<(u16, u16)>,
    },
}

/// Wire packet decoded after BLAKE3 opening.
#[derive(Debug, Clone, PartialEq)]
pub enum Packet {
    Unreliable(UnreliableMsg),
    Reliable { rel_seq: u32, ack: u32, ack_bits: u32, msg: ReliableMsg },
}

/// Compact visual & mechanical damage snapshot for one shared or world vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VehicleDamageState {
    /// Engine health (`-4000..=1000`, drives HUD engine status & smoke/fire).
    pub engine_hp: i16,
    /// Body/chassis health (`0..=1000`, drives HUD vehicle health indicator).
    pub body_hp: i16,
    /// Petrol tank health (`-1000..=1000`).
    pub petrol_hp: i16,
    /// Entity overall health (`0..=10000`).
    pub entity_hp: u16,
    /// Bitmask of burst tyres (bits `0..=7` -> wheels `0..=7`).
    pub tyre_burst_mask: u8,
    /// Bitmask of smashed windows (bits `0..=7` -> windows `0..=7`).
    pub window_broken_mask: u8,
    /// Bitmask of broken/detached doors (bits `0..=7` -> doors `0..=7`).
    pub door_broken_mask: u8,
    /// Quantized dirt level (`0..=150` -> `0.0..=15.0` in `0.1` steps).
    pub dirt_tenths: u8,
    /// Incremented whenever the owner fully repairs the vehicle (`SET_VEHICLE_FIXED`).
    pub fixed_epoch: u8,
    /// Bitmask of open doors (bits `0..=7` -> doors `0..=7`, angle ratio `>= 0.25`; cleared for broken doors).
    pub door_open_mask: u8,
    /// Canonical whole-vehicle door lock status (`0..=MAX_DOOR_LOCK_STATUS`; `0` = default/unspecified).
    pub door_lock_status: u8,
}

impl Default for VehicleDamageState {
    fn default() -> VehicleDamageState {
        VehicleDamageState {
            engine_hp: 1000,
            body_hp: 1000,
            petrol_hp: 1000,
            entity_hp: 1000,
            tyre_burst_mask: 0,
            window_broken_mask: 0,
            door_broken_mask: 0,
            dirt_tenths: 0,
            fixed_epoch: 0,
            door_open_mask: 0,
            door_lock_status: 0,
        }
    }
}

/// Wire kind bytes (1..=15 unreliable, 16..=63 reliable).
pub mod kind {
    pub const PLAYER_STATE: u8 = 1;
    pub const WORLD_TICK: u8 = 2;
    pub const REL_ACK: u8 = 3;
    pub const VEHICLE_STATE: u8 = 4;
    pub const POP_PED_BATCH: u8 = 5;
    pub const POP_VEH_BATCH: u8 = 6;
    pub const PED_POSE: u8 = 7;
    pub const POP_PRESENCE_MANIFEST: u8 = 8;
    pub const POP_GLOBAL_PAGE: u8 = 9;
    pub const POP_GLOBAL_DELTA: u8 = 10;

    pub const HELLO: u8 = 16;
    pub const WELCOME: u8 = 17;
    pub const REFUSE: u8 = 18;
    pub const PLAYER_JOINED: u8 = 19;
    pub const PLAYER_LEFT: u8 = 20;
    pub const APPEARANCE: u8 = 21;
    pub const WAYPOINT: u8 = 22;
    pub const PING: u8 = 23;
    pub const PONG: u8 = 24;
    pub const GOODBYE: u8 = 25;

    pub const VEHICLE_REGISTER: u8 = 32;
    pub const VEHICLE_SPAWNED: u8 = 33;
    pub const VEHICLE_REQUEST_CONTROL: u8 = 34;
    pub const VEHICLE_OWNER_CHANGED: u8 = 35;
    pub const VEHICLE_DESPAWN: u8 = 36;
    pub const VEHICLE_APPEARANCE: u8 = 37;
    pub const VEHICLE_DAMAGE: u8 = 38;

    pub const IMPACT: u8 = 40;
    pub const REVIVE_STATE: u8 = 41;
    pub const WANTED_REPORT: u8 = 42;
    pub const WANTED_LEVEL: u8 = 43;
    pub const EXPLOSION: u8 = 44;

    pub const ZONE_ASSIGNMENT: u8 = 48;
    pub const POP_DESPAWN: u8 = 49;
    pub const POP_ENTITY_IMPACT: u8 = 50;
    pub const ACTIVITY_CMD: u8 = 51;
    pub const ACTIVITY_STATUS: u8 = 52;
    pub const CLIENT_HEALTH_REPORT: u8 = 53;
    pub const ADMIN_WORLD: u8 = 54;
    pub const STORY_CMD: u8 = 55;
    pub const STORY_STATE: u8 = 56;
    pub const ANIM_SNAPSHOT: u8 = 57;
    pub const POP_TELEMETRY_REPORT: u8 = 58;
    pub const POP_GLOBAL_SYNC_REQ: u8 = 59;
    pub const POP_GLOBAL_DESPAWN: u8 = 60;

    pub fn is_reliable(k: u8) -> bool {
        k >= 16
    }
}

impl UnreliableMsg {
    pub fn kind(&self) -> u8 {
        match self {
            UnreliableMsg::PlayerState(_) => kind::PLAYER_STATE,
            UnreliableMsg::WorldTick(_) => kind::WORLD_TICK,
            UnreliableMsg::RelAck { .. } => kind::REL_ACK,
            UnreliableMsg::VehicleState(_) => kind::VEHICLE_STATE,
            UnreliableMsg::PopPedBatch { .. } => kind::POP_PED_BATCH,
            UnreliableMsg::PopVehBatch { .. } => kind::POP_VEH_BATCH,
            UnreliableMsg::PedPose(_) => kind::PED_POSE,
            UnreliableMsg::PopPresenceManifest { .. } => kind::POP_PRESENCE_MANIFEST,
            UnreliableMsg::PopGlobalPage { .. } => kind::POP_GLOBAL_PAGE,
            UnreliableMsg::PopGlobalDelta { .. } => kind::POP_GLOBAL_DELTA,
        }
    }
}

impl ReliableMsg {
    pub fn kind(&self) -> u8 {
        match self {
            ReliableMsg::Hello { .. } => kind::HELLO,
            ReliableMsg::Welcome { .. } => kind::WELCOME,
            ReliableMsg::Refuse { .. } => kind::REFUSE,
            ReliableMsg::PlayerJoined { .. } => kind::PLAYER_JOINED,
            ReliableMsg::PlayerLeft { .. } => kind::PLAYER_LEFT,
            ReliableMsg::Appearance { .. } => kind::APPEARANCE,
            ReliableMsg::Waypoint { .. } => kind::WAYPOINT,
            ReliableMsg::Ping { .. } => kind::PING,
            ReliableMsg::Pong { .. } => kind::PONG,
            ReliableMsg::Goodbye { .. } => kind::GOODBYE,
            ReliableMsg::VehicleRegister { .. } => kind::VEHICLE_REGISTER,
            ReliableMsg::VehicleSpawned { .. } => kind::VEHICLE_SPAWNED,
            ReliableMsg::VehicleRequestControl { .. } => kind::VEHICLE_REQUEST_CONTROL,
            ReliableMsg::VehicleOwnerChanged { .. } => kind::VEHICLE_OWNER_CHANGED,
            ReliableMsg::VehicleDespawn { .. } => kind::VEHICLE_DESPAWN,
            ReliableMsg::VehicleAppearance { .. } => kind::VEHICLE_APPEARANCE,
            ReliableMsg::VehicleDamage { .. } => kind::VEHICLE_DAMAGE,
            ReliableMsg::Impact(_) => kind::IMPACT,
            ReliableMsg::ReviveState { .. } => kind::REVIVE_STATE,
            ReliableMsg::WantedReport { .. } => kind::WANTED_REPORT,
            ReliableMsg::WantedLevel { .. } => kind::WANTED_LEVEL,
            ReliableMsg::Explosion { .. } => kind::EXPLOSION,
            ReliableMsg::ZoneAssignment { .. } => kind::ZONE_ASSIGNMENT,
            ReliableMsg::PopDespawn { .. } => kind::POP_DESPAWN,
            ReliableMsg::PopEntityImpact { .. } => kind::POP_ENTITY_IMPACT,
            ReliableMsg::ActivityCmd { .. } => kind::ACTIVITY_CMD,
            ReliableMsg::ActivityStatus { .. } => kind::ACTIVITY_STATUS,
            ReliableMsg::ClientHealthReport { .. } => kind::CLIENT_HEALTH_REPORT,
            ReliableMsg::AdminWorld { .. } => kind::ADMIN_WORLD,
            ReliableMsg::StoryCmd(_) => kind::STORY_CMD,
            ReliableMsg::StoryState(_) => kind::STORY_STATE,
            ReliableMsg::AnimSnapshot { .. } => kind::ANIM_SNAPSHOT,
            ReliableMsg::PopTelemetryReport(_) => kind::POP_TELEMETRY_REPORT,
            ReliableMsg::PopGlobalSyncReq { .. } => kind::POP_GLOBAL_SYNC_REQ,
            ReliableMsg::PopGlobalDespawn { .. } => kind::POP_GLOBAL_DESPAWN,
        }
    }
}

/// Wire decode error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    UnknownKind(u8),
    Truncated,
    Trailing,
    InvalidValue,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::UnknownKind(k) => write!(f, "unknown packet kind {k}"),
            DecodeError::Truncated => f.write_str("truncated packet"),
            DecodeError::Trailing => f.write_str("trailing bytes"),
            DecodeError::InvalidValue => f.write_str("invalid field value"),
        }
    }
}

impl std::error::Error for DecodeError {}

// ---- binary writer / reader ----

struct Writer(Vec<u8>);

impl Writer {
    fn new(cap: usize) -> Writer {
        Writer(Vec::with_capacity(cap))
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn i8(&mut self, v: i8) {
        self.0.push(v as u8);
    }
    fn i16(&mut self, v: i16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn vec3(&mut self, v: [f32; 3]) {
        self.f32(v[0]);
        self.f32(v[1]);
        self.f32(v[2]);
    }
    fn str_u8(&mut self, s: &str) {
        self.str_u8_cap(s, MAX_NAME_BYTES);
    }
    fn str_u8_cap(&mut self, s: &str, max_bytes: usize) {
        let mut cut = s.len().min(max_bytes).min(u8::MAX as usize);
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        let bytes = &s.as_bytes()[..cut];
        self.u8(bytes.len() as u8);
        self.0.extend_from_slice(bytes);
    }
    fn raw(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }
    fn finish(self) -> Vec<u8> {
        self.0
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Reader<'a> {
        Reader { buf, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.pos.checked_add(n).ok_or(DecodeError::Truncated)?;
        if end > self.buf.len() {
            return Err(DecodeError::Truncated);
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    fn i8(&mut self) -> Result<i8, DecodeError> {
        Ok(self.u8()? as i8)
    }
    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().expect("2")))
    }
    fn i16(&mut self) -> Result<i16, DecodeError> {
        Ok(i16::from_le_bytes(self.take(2)?.try_into().expect("2")))
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4")))
    }
    fn i32(&mut self) -> Result<i32, DecodeError> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().expect("4")))
    }
    fn seat(&mut self) -> Result<i8, DecodeError> {
        let s = self.i8()?;
        if !(DRIVER_SEAT..=MAX_SEAT).contains(&s) {
            return Err(DecodeError::InvalidValue);
        }
        Ok(s)
    }
    fn vehicle_kind(&mut self) -> Result<VehicleKind, DecodeError> {
        VehicleKind::from_u8(self.u8()?).ok_or(DecodeError::InvalidValue)
    }
    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8")))
    }
    fn f32(&mut self) -> Result<f32, DecodeError> {
        let v = f32::from_le_bytes(self.take(4)?.try_into().expect("4"));
        if !v.is_finite() {
            return Err(DecodeError::InvalidValue);
        }
        Ok(v)
    }
    fn coord3(&mut self) -> Result<[f32; 3], DecodeError> {
        let v = [self.f32()?, self.f32()?, self.f32()?];
        if v.iter().any(|c| c.abs() > MAX_COORD) {
            return Err(DecodeError::InvalidValue);
        }
        Ok(v)
    }
    fn vec3(&mut self) -> Result<[f32; 3], DecodeError> {
        Ok([self.f32()?, self.f32()?, self.f32()?])
    }
    fn str_u8(&mut self) -> Result<String, DecodeError> {
        self.str_u8_cap(MAX_NAME_BYTES)
    }
    fn str_u8_cap(&mut self, max_bytes: usize) -> Result<String, DecodeError> {
        let len = usize::from(self.u8()?);
        if len > max_bytes {
            return Err(DecodeError::InvalidValue);
        }
        let s = std::str::from_utf8(self.take(len)?).map_err(|_| DecodeError::InvalidValue)?;
        Ok(s.to_owned())
    }
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }
    fn advance(&mut self, n: usize) -> Result<(), DecodeError> {
        let end = self.pos.checked_add(n).ok_or(DecodeError::Truncated)?;
        if end > self.buf.len() {
            return Err(DecodeError::Truncated);
        }
        self.pos = end;
        Ok(())
    }
    fn end(&self) -> Result<(), DecodeError> {
        if self.pos == self.buf.len() { Ok(()) } else { Err(DecodeError::Trailing) }
    }
}

#[inline]
fn pack_vel_cm_s(v: f32) -> i16 {
    if v.is_finite() {
        (v * 100.0).round().clamp(-32_767.0, 32_767.0) as i16
    } else {
        0
    }
}

#[inline]
fn unpack_vel_cm_s(cm: i16) -> f32 {
    f32::from(cm) * 0.01
}

#[inline]
fn pack_heading_u16(h: f32) -> u16 {
    if !h.is_finite() {
        return 0;
    }
    let norm = h.rem_euclid(std::f32::consts::TAU) / std::f32::consts::TAU;
    ((norm * 65_536.0).round() as u32 & 0xffff) as u16
}

#[inline]
fn unpack_heading_u16(u: u16) -> f32 {
    (f32::from(u) / 65_536.0) * std::f32::consts::TAU
}

#[inline]
fn pack_rot_mrad(r: f32) -> i16 {
    if !r.is_finite() {
        return 0;
    }
    let wrapped = if r.abs() > 32.0 {
        (r + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI
    } else {
        r
    };
    (wrapped * 1_000.0).round().clamp(-32_000.0, 32_000.0) as i16
}

#[inline]
fn unpack_rot_mrad(mrad: i16) -> f32 {
    f32::from(mrad) * 0.001
}

/// Exact encoded wire size (bytes) of one [`PopPedState`] inside a `PopPedBatch`.
pub const fn pop_ped_wire_size(p: &PopPedState) -> usize {
    let seated_compact = (p.flags & pop_pflag::SEATED_COMPACT != 0) && p.veh_net_id != 0;
    14 + if p.model_hash != 0 { 8 } else { 0 }
        + if p.variation_hash != 0 { 4 } else { 0 }
        + if p.veh_net_id != 0 { 4 } else { 0 }
        + if seated_compact { 0 } else { 20 }
}

/// Exact encoded wire size (bytes) of one [`PopVehState`] inside a `PopVehBatch`.
pub const fn pop_veh_wire_size(v: &PopVehState) -> usize {
    33 + if v.model_hash != 0 { 8 } else { 0 } + if v.look_hash != 0 { 4 } else { 0 }
}

/// Encodes an unreliable message body.
pub fn encode_unreliable(msg: &UnreliableMsg) -> Vec<u8> {
    let mut w = Writer::new(80);
    match msg {
        UnreliableMsg::PlayerState(s) => {
            w.u8(s.player_id);
            w.u32(s.seq);
            w.u32(s.time_ms);
            w.vec3(s.pos);
            w.vec3(s.vel);
            w.f32(s.heading);
            let flags = s.flags & pflag::KNOWN;
            w.u16(flags);
            w.u32(s.weapon_hash);
            w.u16(s.health);
            w.u16(s.max_health);
            w.f32(s.move_speed);
            w.u64(s.model_key);
            w.u32(s.outfit_hash);
            w.u8(s.shots);
            if flags & pflag::AIM != 0 {
                w.vec3(s.aim_at);
            }
            if flags & (pflag::IN_VEHICLE | pflag::ON_DECK) != 0 {
                w.u32(s.vehicle_net_id);
                w.i8(s.seat.clamp(DRIVER_SEAT, MAX_SEAT));
            }
            if flags & pflag::ON_DECK != 0 && flags & pflag::IN_VEHICLE == 0 {
                for c in s.deck_offset {
                    let mm = if c.is_finite() { (c * 1000.0).round().clamp(-32_000.0, 32_000.0) as i16 } else { 0 };
                    w.i16(mm);
                }
            }
            if flags & pflag::HASH_CARRIERS != 0 {
                w.u32(s.scenario_hash);
            }
            let move_sub = s.move_sub & mflag::KNOWN;
            let tasks = s.tasks.as_slice();
            let anim_bytes = if !s.anim.is_empty() { s.anim.encode() } else { None };
            let has_anim = anim_bytes.is_some();
            if move_sub != 0 || !tasks.is_empty() || has_anim {
                // Bit 7 (0x80) signals an inline Beta.2 `AnimWireSnapshot` tail after `tasks`.
                // A zero lead byte is only written when a non-empty task signature follows.
                let lead = move_sub | if has_anim { WIRE_HAS_ANIM } else { 0 };
                w.u8(lead);
                if move_sub & mflag::CLIPSET != 0 && flags & pflag::HASH_CARRIERS == 0 {
                    w.u32(s.scenario_hash);
                }
                if !tasks.is_empty() || has_anim {
                    w.u8(tasks.len() as u8);
                    for id in tasks {
                        w.u16(*id);
                    }
                }
                if let Some(ref bytes) = anim_bytes {
                    w.raw(bytes);
                }
            }
        }
        UnreliableMsg::WorldTick(t) => {
            w.u32(t.server_tick);
            w.u8(t.clock_hour % 24);
            w.u8(t.clock_min % 60);
            w.u8(t.clock_sec % 60);
            w.u32(t.weather_hash);
            w.f32(t.wind_speed);
            w.f32(t.wind_dir);
            w.f32(t.rain);
            w.f32(t.snow);
        }
        UnreliableMsg::RelAck { ack, ack_bits } => {
            w.u32(*ack);
            w.u32(*ack_bits);
        }
        UnreliableMsg::VehicleState(v) => {
            w.u32(v.net_id);
            w.u8(v.owner_id);
            w.u32(v.seq);
            w.u32(v.time_ms);
            w.vec3(v.pos);
            w.vec3(v.vel);
            w.vec3(v.rot);
            w.u16(v.flags & vflag::KNOWN);
            w.i8(v.steer_i8);
            w.i16(v.yaw_rate_mrad);
        }
        UnreliableMsg::PopPedBatch { pop_epoch, cell_x, cell_y, seq, entities } => {
            w.u32(*pop_epoch);
            w.i16(*cell_x);
            w.i16(*cell_y);
            w.u16(*seq);
            let count = entities.len().min(MAX_POP_PED_BATCH);
            w.u8(count as u8);
            for p in entities.iter().take(count) {
                let has_model = p.model_hash != 0;
                let has_veh = p.veh_net_id != 0;
                let has_variation = p.variation_hash != 0;
                let seated_compact = has_veh && (p.flags & pop_pflag::SEATED_COMPACT != 0);
                let packed = (p.kind as u8 & 0x03)
                    | ((p.priority_tier.min(3)) << 2)
                    | if has_model { 1 << 4 } else { 0 }
                    | if has_veh { 1 << 5 } else { 0 }
                    | if has_variation { 1 << 6 } else { 0 }
                    | if seated_compact { 1 << 7 } else { 0 };
                w.u16(p.net_id);
                w.u16(p.entity_gen);
                w.u8(packed);
                if has_model {
                    w.u64(p.model_hash);
                }
                if has_variation {
                    w.u32(p.variation_hash);
                }
                if has_veh {
                    w.u32(p.veh_net_id);
                }
                if !seated_compact {
                    w.vec3(p.pos);
                    for c in p.vel {
                        w.i16(pack_vel_cm_s(c));
                    }
                    w.u16(pack_heading_u16(p.heading));
                }
                w.u16(p.health);
                w.u32(p.weapon);
                let mut flags = p.flags & pop_pflag::KNOWN;
                if seated_compact {
                    flags |= pop_pflag::SEATED_COMPACT;
                } else {
                    flags &= !pop_pflag::SEATED_COMPACT;
                }
                w.u16(flags);
                w.i8(p.seat.clamp(DRIVER_SEAT, MAX_SEAT));
            }
        }
        UnreliableMsg::PopVehBatch { pop_epoch, cell_x, cell_y, seq, entities } => {
            w.u32(*pop_epoch);
            w.i16(*cell_x);
            w.i16(*cell_y);
            w.u16(*seq);
            let count = entities.len().min(MAX_POP_VEH_BATCH);
            w.u8(count as u8);
            for v in entities.iter().take(count) {
                let has_model = v.model_hash != 0;
                let has_look = v.look_hash != 0;
                let packed = (v.kind as u8 & 0x03)
                    | (((v.veh_kind as u8) & 0x03) << 2)
                    | ((v.priority_tier.min(3)) << 4)
                    | if has_model { 1 << 6 } else { 0 }
                    | if has_look { 1 << 7 } else { 0 };
                w.u16(v.net_id);
                w.u16(v.entity_gen);
                w.u8(packed);
                if has_model {
                    w.u64(v.model_hash);
                }
                if has_look {
                    w.u32(v.look_hash);
                }
                w.vec3(v.pos);
                for c in v.vel {
                    w.i16(pack_vel_cm_s(c));
                }
                for r in v.rot {
                    w.i16(pack_rot_mrad(r));
                }
                w.i8(v.steer_i8);
                w.u16(v.flags & vflag::KNOWN);
                w.u8(v.pop_type);
            }
        }
        UnreliableMsg::PedPose(p) => {
            w.u8(p.entity_kind as u8);
            w.u32(p.net_id);
            w.u32(p.seq);
            w.u32(p.time_ms);
            w.u32(p.root_bone_id);
            for d in p.root_delta_mm {
                w.i16(d);
            }
            w.u32(p.pelvis_bone_id);
            for d in p.pelvis_delta_mm {
                w.i16(d);
            }
            let count = p.bones.len().min(MAX_POSE_BONES);
            w.u8(count as u8);
            for b in p.bones.iter().take(count) {
                w.u32(b.bone_id);
                w.u32(b.quat);
            }
        }
        UnreliableMsg::PopPresenceManifest { pop_epoch, manifest_seq, is_veh, chunk_idx, chunk_count, total_entities, entries } => {
            w.u32(*pop_epoch);
            w.u16(*manifest_seq);
            w.u8(u8::from(*is_veh));
            w.u8(*chunk_idx);
            w.u8(*chunk_count);
            let count = entries.len().min(MAX_POP_MANIFEST_ENTRIES);
            w.u8(count as u8);
            w.u16(*total_entities);
            for &(net_id, entity_gen) in entries.iter().take(count) {
                w.u16(net_id);
                w.u16(entity_gen);
            }
        }
        UnreliableMsg::PopGlobalPage {
            sync_epoch,
            snapshot_seq,
            is_veh,
            page_idx,
            page_count,
            server_total_peds,
            server_total_vehs,
            entries,
        } => {
            w.u32(*sync_epoch);
            w.u16(*snapshot_seq);
            w.u8(u8::from(*is_veh));
            w.u16(*page_idx);
            w.u16(*page_count);
            w.u16(*server_total_peds);
            w.u16(*server_total_vehs);
            let count = entries.len().min(MAX_GLOBAL_PAGE_ENTRIES);
            w.u8(count as u8);
            for e in entries.iter().take(count) {
                w.u16(e.net_id);
                w.u16(e.entity_gen);
                w.u8(e.owner_id);
                w.u8(e.kind);
                w.u8(e.sub_kind);
                w.u8(e.pop_type);
                let mask = if *is_veh { vflag::KNOWN } else { pop_pflag::KNOWN };
                w.u16(e.flags & mask);
                w.u64(e.model_hash);
                w.u32(e.veh_net_id);
                w.vec3(e.pos);
                w.f32(e.heading);
            }
        }
        UnreliableMsg::PopGlobalDelta { sync_epoch, is_veh, server_total_peds, server_total_vehs, deltas } => {
            w.u32(*sync_epoch);
            w.u8(u8::from(*is_veh));
            w.u16(*server_total_peds);
            w.u16(*server_total_vehs);
            let count = deltas.len().min(MAX_GLOBAL_DELTA_ENTRIES);
            w.u8(count as u8);
            for d in deltas.iter().take(count) {
                w.u16(d.net_id);
                w.u16(d.entity_gen);
                w.u8(d.owner_id);
                w.u8(d.tier.min(3));
                let mask = if *is_veh { vflag::KNOWN } else { pop_pflag::KNOWN };
                w.u16(d.flags & mask);
                w.vec3(d.pos);
                w.f32(d.heading);
                w.u8(d.speed_q);
            }
        }
    }
    w.finish()
}

/// Encodes a reliable message payload (without the 12-byte reliable header).
pub fn encode_reliable_payload(msg: &ReliableMsg) -> Vec<u8> {
    let mut w = Writer::new(64);
    match msg {
        ReliableMsg::Hello { client_ver, name, requested_role } => {
            w.u8(*client_ver);
            w.u8(*requested_role as u8);
            w.str_u8(name);
        }
        ReliableMsg::Welcome { player_id, assigned_role, max_players, tick_hz, server_time_ms } => {
            w.u8(*player_id);
            w.u8(*assigned_role as u8);
            w.u8(*max_players);
            w.u8(*tick_hz);
            w.u64(*server_time_ms);
        }
        ReliableMsg::Refuse { reason } => {
            w.u8(*reason as u8);
        }
        ReliableMsg::PlayerJoined { player_id, role, name } => {
            w.u8(*player_id);
            w.u8(*role as u8);
            w.str_u8(name);
        }
        ReliableMsg::PlayerLeft { player_id, reason } => {
            w.u8(*player_id);
            w.u8(*reason as u8);
        }
        ReliableMsg::Appearance { player_id, model_key, outfit_hash, chunk_idx, chunk_count, items } => {
            w.u8(*player_id);
            w.u64(*model_key);
            w.u32(*outfit_hash);
            w.u8(*chunk_idx);
            w.u8(*chunk_count);
            let count = items.len().min(MAX_OUTFIT_ITEMS);
            w.u8(count as u8);
            for &(item, pal) in items.iter().take(count) {
                w.u32(item);
                w.u32(pal);
            }
        }
        ReliableMsg::Waypoint { player_id, active, x, y, z } => {
            w.u8(*player_id);
            w.u8(u8::from(*active));
            if *active {
                w.f32(*x);
                w.f32(*y);
                w.f32(*z);
            }
        }
        ReliableMsg::Ping { sent_ms } => {
            w.u64(*sent_ms);
        }
        ReliableMsg::Pong { sent_ms, server_ms } => {
            w.u64(*sent_ms);
            w.u64(*server_ms);
        }
        ReliableMsg::Goodbye { player_id } => {
            w.u8(*player_id);
        }
        ReliableMsg::VehicleRegister { tag, model, kind, pos, heading, promoted_pop_net_id } => {
            w.u32(*tag);
            w.u64(*model);
            w.u8(*kind as u8);
            w.vec3(*pos);
            w.f32(*heading);
            w.u16(*promoted_pop_net_id);
        }
        ReliableMsg::VehicleSpawned { net_id, owner_id, tag, model, kind, pos, heading } => {
            w.u32(*net_id);
            w.u8(*owner_id);
            w.u32(*tag);
            w.u64(*model);
            w.u8(*kind as u8);
            w.vec3(*pos);
            w.f32(*heading);
        }
        ReliableMsg::VehicleRequestControl { net_id, seat } => {
            w.u32(*net_id);
            w.i8(*seat);
        }
        ReliableMsg::VehicleOwnerChanged { net_id, new_owner_id } => {
            w.u32(*net_id);
            w.u8(*new_owner_id);
        }
        ReliableMsg::VehicleDespawn { net_id } => {
            w.u32(*net_id);
        }
        ReliableMsg::VehicleAppearance { is_pop, net_id, mode, look_hash, chunk_idx, chunk_count, recipes } => {
            let count = recipes.len().min(VEH_APPEARANCE_CHUNK_RECIPES);
            w.u8(u8::from(*is_pop));
            w.u32(*net_id);
            w.u8(*mode);
            w.u32(*look_hash);
            w.u8(*chunk_idx);
            w.u8(*chunk_count);
            w.u8(count as u8);
            for &recipe in recipes.iter().take(count) {
                w.u32(recipe);
            }
        }
        ReliableMsg::VehicleDamage { is_pop, net_id, damage } => {
            w.u8(u8::from(*is_pop));
            w.u32(*net_id);
            w.i16(damage.engine_hp);
            w.i16(damage.body_hp);
            w.i16(damage.petrol_hp);
            w.u16(damage.entity_hp);
            w.u8(damage.tyre_burst_mask);
            w.u8(damage.window_broken_mask);
            w.u8(damage.door_broken_mask);
            w.u8(damage.dirt_tenths.min(150));
            w.u8(damage.fixed_epoch);
            w.u8(damage.door_open_mask);
            w.u8(damage.door_lock_status.min(MAX_DOOR_LOCK_STATUS));
        }
        ReliableMsg::Impact(i) => {
            w.u8(i.target_id);
            w.u8(i.attacker_id);
            w.u8(i.kind as u8);
            w.u16(i.damage.min(MAX_IMPACT_DAMAGE));
            w.u32(i.weapon);
            w.i32(i.bone);
            w.vec3(i.at);
        }
        ReliableMsg::ReviveState { player_id, state, reviver_id, progress_pct } => {
            w.u8(*player_id);
            w.u8(*state as u8);
            w.u8(*reviver_id);
            w.u8((*progress_pct).min(100));
        }
        ReliableMsg::WantedReport { level, epoch } | ReliableMsg::WantedLevel { level, epoch } => {
            w.u8((*level).min(MAX_WANTED));
            w.u16(*epoch);
        }
        ReliableMsg::Explosion { player_id, exp_type, at } => {
            w.u8(*player_id);
            w.i32(*exp_type);
            w.vec3(*at);
        }
        ReliableMsg::ZoneAssignment { cell_x, cell_y, owner_id, profile, solo, pop_epoch } => {
            w.i16(*cell_x);
            w.i16(*cell_y);
            w.u8(*owner_id);
            w.u8(*profile as u8);
            w.u8(u8::from(*solo));
            w.u32(*pop_epoch);
        }
        ReliableMsg::PopDespawn { pop_epoch, reason, peds, vehicles } => {
            let p_cnt = peds.len().min(MAX_POP_DESPAWN_IDS);
            let v_cnt = vehicles.len().min(MAX_POP_DESPAWN_IDS);
            w.u32(*pop_epoch);
            w.u8((*reason).min(pop_despawn_reason::MAX_KNOWN));
            w.u8(p_cnt as u8);
            w.u8(v_cnt as u8);
            for &id in peds.iter().take(p_cnt) {
                w.u16(id);
            }
            for &id in vehicles.iter().take(v_cnt) {
                w.u16(id);
            }
        }
        ReliableMsg::PopEntityImpact { is_vehicle, net_id, damage, weapon, bone, at } => {
            w.u8(u8::from(*is_vehicle));
            w.u16(*net_id);
            w.u16((*damage).min(MAX_IMPACT_DAMAGE));
            w.u32(*weapon);
            w.i32(*bone);
            w.vec3(*at);
        }
        ReliableMsg::ActivityCmd { action, kind, param } => {
            w.u8(*action);
            w.u8(*kind);
            w.u16(*param);
        }
        ReliableMsg::ActivityStatus { state, kind, progress_pct, timer_sec, score, target_pos, label } => {
            w.u8(*state);
            w.u8(*kind);
            w.u8((*progress_pct).min(100));
            w.u16(*timer_sec);
            w.u32(*score);
            w.vec3(*target_pos);
            w.str_u8_cap(label, MAX_ACTIVITY_LABEL_BYTES);
        }
        ReliableMsg::ClientHealthReport {
            ped_pool_pct,
            veh_pool_pct,
            alloc_frag_pct,
            fps_ok,
            script_veh_used,
            script_veh_cap,
            pending_veh_used,
            ped_pool_used,
        } => {
            w.u8(*ped_pool_pct);
            w.u8(*veh_pool_pct);
            w.u8(*alloc_frag_pct);
            w.u8(u8::from(*fps_ok));
            w.u16(*script_veh_used);
            w.u16(*script_veh_cap);
            w.u16(*pending_veh_used);
            w.u16(*ped_pool_used);
        }
        ReliableMsg::AdminWorld { clock_hour, clock_minute, freeze_clock, weather_hash, friendly_fire } => {
            let mut mask = 0u8;
            if clock_hour.is_some() {
                mask |= 1 << 0;
            }
            if clock_minute.is_some() {
                mask |= 1 << 1;
            }
            if let Some(frozen) = *freeze_clock {
                mask |= 1 << 2;
                if frozen {
                    mask |= 1 << 3;
                }
            }
            if weather_hash.is_some() {
                mask |= 1 << 4;
            }
            if let Some(ff) = *friendly_fire {
                mask |= 1 << 5;
                if ff {
                    mask |= 1 << 6;
                }
            }
            w.u8(mask);
            if let Some(h) = *clock_hour {
                w.u8(h % 24);
            }
            if let Some(m) = *clock_minute {
                w.u8(m % 60);
            }
            if let Some(wh) = *weather_hash {
                w.u32(wh);
            }
        }
        ReliableMsg::StoryCmd(cmd) => {
            w.u8(cmd.action as u8);
            w.u32(cmd.session_id);
            w.u32(cmd.mission_seq);
            w.u32(cmd.attempt_seq);
            w.u32(cmd.expected_revision);
            w.u32(cmd.cmd_seq);
            if cmd.action == StoryAction::SetObjective {
                w.vec3(cmd.objective_pos.unwrap_or([0.0; 3]));
            }
        }
        ReliableMsg::StoryState(st) => {
            w.u8(st.host_id);
            w.u8(st.phase as u8);
            w.u8(st.last_outcome as u8);
            w.u8(st.flags & story_flag::KNOWN);
            w.u32(st.session_id);
            w.u32(st.mission_seq);
            w.u32(st.attempt_seq);
            w.u32(st.revision);
            w.u32(st.last_outcome_mission_seq);
            w.u32(st.last_outcome_attempt_seq);
            match st.objective_pos {
                Some(pos) => {
                    w.u8(1);
                    w.vec3(pos);
                }
                None => w.u8(0),
            }
        }
        ReliableMsg::AnimSnapshot { player_id, anim } => {
            w.u8(*player_id);
            if let Some(bytes) = anim.encode() {
                w.raw(&bytes);
            }
        }
        ReliableMsg::PopTelemetryReport(t) => {
            w.u32(t.pop_epoch);
            w.u8(t.role.min(2));
            w.u16(t.peds_detected);
            w.u16(t.peds_eligible);
            w.u16(t.peds_registered);
            w.u16(t.peds_materialized);
            w.u16(t.vehs_detected);
            w.u16(t.vehs_eligible);
            w.u16(t.vehs_registered);
            w.u16(t.vehs_materialized);
            w.u16(t.police_detected);
            w.u16(t.police_synced);
            w.u16(t.overflow_peds);
            w.u16(t.overflow_vehs);
            w.u16(t.defer_script_veh_headroom);
            w.u16(t.defer_ped_pool_watermark);
            w.u16(t.defer_pending_veh_guard);
            w.u16(t.defer_model_budget_busy);
            w.u16(t.defer_waiting_parent_veh);
            w.u16(t.defer_other);
        }
        ReliableMsg::PopGlobalSyncReq { sync_epoch, snapshot_seq, full_resync, missing_ped_pages, missing_veh_pages } => {
            w.u32(*sync_epoch);
            w.u16(*snapshot_seq);
            w.u8(u8::from(*full_resync));
            let pc = missing_ped_pages.len().min(MAX_GLOBAL_SYNC_REQ_PAGES);
            let vc = missing_veh_pages.len().min(MAX_GLOBAL_SYNC_REQ_PAGES);
            w.u8(pc as u8);
            w.u8(vc as u8);
            for &p in missing_ped_pages.iter().take(pc) {
                w.u16(p);
            }
            for &v in missing_veh_pages.iter().take(vc) {
                w.u16(v);
            }
        }
        ReliableMsg::PopGlobalDespawn { sync_epoch, reason, server_total_peds, server_total_vehs, peds, vehicles } => {
            w.u32(*sync_epoch);
            w.u8((*reason).min(pop_despawn_reason::MAX_KNOWN));
            w.u16(*server_total_peds);
            w.u16(*server_total_vehs);
            let pc = peds.len().min(MAX_GLOBAL_DESPAWN_PAIRS);
            let vc = vehicles.len().min(MAX_GLOBAL_DESPAWN_PAIRS);
            w.u8(pc as u8);
            w.u8(vc as u8);
            for &(id, egen) in peds.iter().take(pc) {
                w.u16(id);
                w.u16(egen);
            }
            for &(id, egen) in vehicles.iter().take(vc) {
                w.u16(id);
                w.u16(egen);
            }
        }
    }
    w.finish()
}

/// Decodes a reliable message payload (after stripping the 12-byte reliable header).
pub fn decode_reliable_payload(k: u8, payload: &[u8]) -> Result<ReliableMsg, DecodeError> {
    let mut r = Reader::new(payload);
    let msg = match k {
        kind::HELLO => {
            let client_ver = r.u8()?;
            let requested_role = Protagonist::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let name = r.str_u8()?;
            ReliableMsg::Hello { client_ver, name, requested_role }
        }
        kind::WELCOME => {
            let player_id = r.u8()?;
            let assigned_role = Protagonist::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let max_players = r.u8()?;
            let tick_hz = r.u8()?;
            let server_time_ms = r.u64()?;
            if player_id == 0 || max_players == 0 || tick_hz == 0 {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::Welcome { player_id, assigned_role, max_players, tick_hz, server_time_ms }
        }
        kind::REFUSE => {
            let reason = RefuseReason::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            ReliableMsg::Refuse { reason }
        }
        kind::PLAYER_JOINED => {
            let player_id = r.u8()?;
            let role = Protagonist::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let name = r.str_u8()?;
            if player_id == 0 {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::PlayerJoined { player_id, role, name }
        }
        kind::PLAYER_LEFT => {
            let player_id = r.u8()?;
            let reason = LeaveReason::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            ReliableMsg::PlayerLeft { player_id, reason }
        }
        kind::APPEARANCE => {
            let player_id = r.u8()?;
            let model_key = r.u64()?;
            let outfit_hash = r.u32()?;
            let chunk_idx = r.u8()?;
            let chunk_count = r.u8()?;
            let count = usize::from(r.u8()?);
            if count > MAX_OUTFIT_ITEMS || chunk_count == 0 || chunk_idx >= chunk_count {
                return Err(DecodeError::InvalidValue);
            }
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                items.push((r.u32()?, r.u32()?));
            }
            ReliableMsg::Appearance { player_id, model_key, outfit_hash, chunk_idx, chunk_count, items }
        }
        kind::WAYPOINT => {
            let player_id = r.u8()?;
            let active_byte = r.u8()?;
            if active_byte > 1 {
                return Err(DecodeError::InvalidValue);
            }
            let active = active_byte == 1;
            let [x, y, z] = if active { r.coord3()? } else { [0.0; 3] };
            ReliableMsg::Waypoint { player_id, active, x, y, z }
        }
        kind::PING => ReliableMsg::Ping { sent_ms: r.u64()? },
        kind::PONG => ReliableMsg::Pong { sent_ms: r.u64()?, server_ms: r.u64()? },
        kind::GOODBYE => ReliableMsg::Goodbye { player_id: r.u8()? },
        kind::VEHICLE_REGISTER => {
            let tag = r.u32()?;
            let model = r.u64()?;
            let kind = r.vehicle_kind()?;
            let pos = r.coord3()?;
            let heading = r.f32()?;
            let promoted_pop_net_id = r.u16()?;
            if model == 0 {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::VehicleRegister { tag, model, kind, pos, heading, promoted_pop_net_id }
        }
        kind::VEHICLE_SPAWNED => {
            let net_id = r.u32()?;
            let owner_id = r.u8()?;
            let tag = r.u32()?;
            let model = r.u64()?;
            let kind = r.vehicle_kind()?;
            let pos = r.coord3()?;
            let heading = r.f32()?;
            if net_id == 0 || model == 0 {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::VehicleSpawned { net_id, owner_id, tag, model, kind, pos, heading }
        }
        kind::VEHICLE_REQUEST_CONTROL => {
            let net_id = r.u32()?;
            let seat = r.seat()?;
            ReliableMsg::VehicleRequestControl { net_id, seat }
        }
        kind::VEHICLE_OWNER_CHANGED => {
            let net_id = r.u32()?;
            let new_owner_id = r.u8()?;
            ReliableMsg::VehicleOwnerChanged { net_id, new_owner_id }
        }
        kind::VEHICLE_DESPAWN => ReliableMsg::VehicleDespawn { net_id: r.u32()? },
        kind::VEHICLE_APPEARANCE => {
            let is_pop_byte = r.u8()?;
            let net_id = r.u32()?;
            let mode = r.u8()?;
            let look_hash = r.u32()?;
            let chunk_idx = r.u8()?;
            let chunk_count = r.u8()?;
            let count = usize::from(r.u8()?);
            if is_pop_byte > 1
                || net_id == 0
                || mode > VEH_LOOK_FULL
                || chunk_count == 0
                || chunk_count > 4
                || chunk_idx >= chunk_count
                || count > VEH_APPEARANCE_CHUNK_RECIPES
            {
                return Err(DecodeError::InvalidValue);
            }
            let mut recipes = Vec::with_capacity(count);
            for _ in 0..count {
                recipes.push(r.u32()?);
            }
            ReliableMsg::VehicleAppearance {
                is_pop: is_pop_byte == 1,
                net_id,
                mode,
                look_hash,
                chunk_idx,
                chunk_count,
                recipes,
            }
        }
        kind::VEHICLE_DAMAGE => {
            let is_pop_byte = r.u8()?;
            let net_id = r.u32()?;
            if is_pop_byte > 1 || net_id == 0 {
                return Err(DecodeError::InvalidValue);
            }
            let engine_hp = r.i16()?;
            let body_hp = r.i16()?;
            let petrol_hp = r.i16()?;
            let entity_hp = r.u16()?;
            let tyre_burst_mask = r.u8()?;
            let window_broken_mask = r.u8()?;
            let door_broken_mask = r.u8()?;
            let dirt_tenths = r.u8()?.min(150);
            let fixed_epoch = r.u8()?;
            let door_open_mask = r.u8()?;
            let door_lock_status = r.u8()?;
            if door_lock_status > MAX_DOOR_LOCK_STATUS {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::VehicleDamage {
                is_pop: is_pop_byte == 1,
                net_id,
                damage: VehicleDamageState {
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
                },
            }
        }
        kind::IMPACT => {
            let target_id = r.u8()?;
            let attacker_id = r.u8()?;
            let kind = ImpactKind::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let damage = r.u16()?;
            let weapon = r.u32()?;
            let bone = r.i32()?;
            let at = r.coord3()?;
            if target_id == 0 || damage > MAX_IMPACT_DAMAGE {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::Impact(Impact { target_id, attacker_id, kind, damage, weapon, bone, at })
        }
        kind::REVIVE_STATE => {
            let player_id = r.u8()?;
            let state = ReviveKind::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let reviver_id = r.u8()?;
            let progress_pct = r.u8()?;
            if player_id == 0 || progress_pct > 100 {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::ReviveState { player_id, state, reviver_id, progress_pct }
        }
        kind::WANTED_REPORT | kind::WANTED_LEVEL => {
            let level = r.u8()?;
            let epoch = r.u16()?;
            if level > MAX_WANTED {
                return Err(DecodeError::InvalidValue);
            }
            if k == kind::WANTED_REPORT { ReliableMsg::WantedReport { level, epoch } } else { ReliableMsg::WantedLevel { level, epoch } }
        }
        kind::EXPLOSION => {
            let player_id = r.u8()?;
            let exp_type = r.i32()?;
            let at = r.coord3()?;
            if !(-1..=255).contains(&exp_type) {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::Explosion { player_id, exp_type, at }
        }
        kind::ZONE_ASSIGNMENT => {
            let cell_x = r.i16()?;
            let cell_y = r.i16()?;
            let owner_id = r.u8()?;
            let profile = PopProfile::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let solo_b = r.u8()?;
            let pop_epoch = r.u32()?;
            if solo_b > 1 {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::ZoneAssignment { cell_x, cell_y, owner_id, profile, solo: solo_b == 1, pop_epoch }
        }
        kind::POP_DESPAWN => {
            let pop_epoch = r.u32()?;
            let reason = r.u8()?;
            let p_cnt = usize::from(r.u8()?);
            let v_cnt = usize::from(r.u8()?);
            if reason > pop_despawn_reason::MAX_KNOWN || p_cnt > MAX_POP_DESPAWN_IDS || v_cnt > MAX_POP_DESPAWN_IDS {
                return Err(DecodeError::InvalidValue);
            }
            let mut peds = Vec::with_capacity(p_cnt);
            for _ in 0..p_cnt {
                peds.push(r.u16()?);
            }
            let mut vehicles = Vec::with_capacity(v_cnt);
            for _ in 0..v_cnt {
                vehicles.push(r.u16()?);
            }
            ReliableMsg::PopDespawn { pop_epoch, reason, peds, vehicles }
        }
        kind::POP_ENTITY_IMPACT => {
            let is_v = r.u8()?;
            if is_v > 1 {
                return Err(DecodeError::InvalidValue);
            }
            let net_id = r.u16()?;
            let damage = r.u16()?;
            let weapon = r.u32()?;
            let bone = r.i32()?;
            let at = r.coord3()?;
            if net_id == 0 || damage > MAX_IMPACT_DAMAGE {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::PopEntityImpact { is_vehicle: is_v == 1, net_id, damage, weapon, bone, at }
        }
        kind::ACTIVITY_CMD => {
            let action = r.u8()?;
            let kind = r.u8()?;
            let param = r.u16()?;
            ReliableMsg::ActivityCmd { action, kind, param }
        }
        kind::ACTIVITY_STATUS => {
            let state = r.u8()?;
            let kind = r.u8()?;
            let progress_pct = r.u8()?;
            let timer_sec = r.u16()?;
            let score = r.u32()?;
            let target_pos = r.coord3()?;
            let label = r.str_u8_cap(MAX_ACTIVITY_LABEL_BYTES)?;
            if progress_pct > 100 {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::ActivityStatus { state, kind, progress_pct, timer_sec, score, target_pos, label }
        }
        kind::CLIENT_HEALTH_REPORT => {
            let ped_pool_pct = r.u8()?;
            let veh_pool_pct = r.u8()?;
            let alloc_frag_pct = r.u8()?;
            let fps_b = r.u8()?;
            let script_veh_used = r.u16()?;
            let script_veh_cap = r.u16()?;
            let pending_veh_used = r.u16()?;
            let ped_pool_used = r.u16()?;
            if fps_b > 1 {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::ClientHealthReport {
                ped_pool_pct,
                veh_pool_pct,
                alloc_frag_pct,
                fps_ok: fps_b == 1,
                script_veh_used,
                script_veh_cap,
                pending_veh_used,
                ped_pool_used,
            }
        }
        kind::ADMIN_WORLD => {
            let mask = r.u8()?;
            if mask & !0x7f != 0 {
                return Err(DecodeError::InvalidValue);
            }
            let clock_hour = if mask & (1 << 0) != 0 {
                let h = r.u8()?;
                if h >= 24 {
                    return Err(DecodeError::InvalidValue);
                }
                Some(h)
            } else {
                None
            };
            let clock_minute = if mask & (1 << 1) != 0 {
                let m = r.u8()?;
                if m >= 60 {
                    return Err(DecodeError::InvalidValue);
                }
                Some(m)
            } else {
                None
            };
            let freeze_clock = if mask & (1 << 2) != 0 { Some(mask & (1 << 3) != 0) } else { None };
            let weather_hash = if mask & (1 << 4) != 0 { Some(r.u32()?) } else { None };
            let friendly_fire = if mask & (1 << 5) != 0 { Some(mask & (1 << 6) != 0) } else { None };
            ReliableMsg::AdminWorld { clock_hour, clock_minute, freeze_clock, weather_hash, friendly_fire }
        }
        kind::STORY_CMD => {
            let action = StoryAction::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let session_id = r.u32()?;
            let mission_seq = r.u32()?;
            let attempt_seq = r.u32()?;
            let expected_revision = r.u32()?;
            let cmd_seq = r.u32()?;
            let objective_pos = if action == StoryAction::SetObjective { Some(r.coord3()?) } else { None };
            let cmd = StoryCmd { action, session_id, mission_seq, attempt_seq, expected_revision, cmd_seq, objective_pos };
            if !cmd.is_well_formed() {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::StoryCmd(cmd)
        }
        kind::STORY_STATE => {
            let host_id = r.u8()?;
            let phase = StoryPhase::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let last_outcome = StoryOutcome::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let flags = r.u8()?;
            let session_id = r.u32()?;
            let mission_seq = r.u32()?;
            let attempt_seq = r.u32()?;
            let revision = r.u32()?;
            let last_outcome_mission_seq = r.u32()?;
            let last_outcome_attempt_seq = r.u32()?;
            let has_obj = r.u8()?;
            if has_obj > 1 {
                return Err(DecodeError::InvalidValue);
            }
            let objective_pos = if has_obj == 1 { Some(r.coord3()?) } else { None };
            let st = StoryState {
                host_id,
                phase,
                last_outcome,
                flags,
                session_id,
                mission_seq,
                attempt_seq,
                revision,
                last_outcome_mission_seq,
                last_outcome_attempt_seq,
                objective_pos,
            };
            if !st.is_well_formed() {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::StoryState(st)
        }
        kind::ANIM_SNAPSHOT => {
            let player_id = r.u8()?;
            if player_id == 0 {
                return Err(DecodeError::InvalidValue);
            }
            let (anim, used) = anim::AnimWireSnapshot::decode_prefix(r.rest())?;
            r.advance(used)?;
            if anim.is_empty() || !anim.is_well_formed() {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::AnimSnapshot { player_id, anim }
        }
        kind::POP_TELEMETRY_REPORT => {
            let pop_epoch = r.u32()?;
            let role = r.u8()?;
            if role > 2 {
                return Err(DecodeError::InvalidValue);
            }
            let summary = PopTelemetrySummary {
                pop_epoch,
                role,
                peds_detected: r.u16()?,
                peds_eligible: r.u16()?,
                peds_registered: r.u16()?,
                peds_materialized: r.u16()?,
                vehs_detected: r.u16()?,
                vehs_eligible: r.u16()?,
                vehs_registered: r.u16()?,
                vehs_materialized: r.u16()?,
                police_detected: r.u16()?,
                police_synced: r.u16()?,
                overflow_peds: r.u16()?,
                overflow_vehs: r.u16()?,
                defer_script_veh_headroom: r.u16()?,
                defer_ped_pool_watermark: r.u16()?,
                defer_pending_veh_guard: r.u16()?,
                defer_model_budget_busy: r.u16()?,
                defer_waiting_parent_veh: r.u16()?,
                defer_other: r.u16()?,
            };
            ReliableMsg::PopTelemetryReport(summary)
        }
        kind::POP_GLOBAL_SYNC_REQ => {
            let sync_epoch = r.u32()?;
            let snapshot_seq = r.u16()?;
            let flags = r.u8()?;
            if flags > 1 {
                return Err(DecodeError::InvalidValue);
            }
            let pc = usize::from(r.u8()?);
            let vc = usize::from(r.u8()?);
            if pc > MAX_GLOBAL_SYNC_REQ_PAGES || vc > MAX_GLOBAL_SYNC_REQ_PAGES {
                return Err(DecodeError::InvalidValue);
            }
            let mut missing_ped_pages = Vec::with_capacity(pc);
            for _ in 0..pc {
                missing_ped_pages.push(r.u16()?);
            }
            let mut missing_veh_pages = Vec::with_capacity(vc);
            for _ in 0..vc {
                missing_veh_pages.push(r.u16()?);
            }
            ReliableMsg::PopGlobalSyncReq {
                sync_epoch,
                snapshot_seq,
                full_resync: flags == 1,
                missing_ped_pages,
                missing_veh_pages,
            }
        }
        kind::POP_GLOBAL_DESPAWN => {
            let sync_epoch = r.u32()?;
            let reason = r.u8()?;
            if reason > pop_despawn_reason::MAX_KNOWN {
                return Err(DecodeError::InvalidValue);
            }
            let server_total_peds = r.u16()?;
            let server_total_vehs = r.u16()?;
            let pc = usize::from(r.u8()?);
            let vc = usize::from(r.u8()?);
            if pc > MAX_GLOBAL_DESPAWN_PAIRS || vc > MAX_GLOBAL_DESPAWN_PAIRS {
                return Err(DecodeError::InvalidValue);
            }
            let mut peds = Vec::with_capacity(pc);
            for _ in 0..pc {
                let id = r.u16()?;
                let egen = r.u16()?;
                if id == 0 {
                    return Err(DecodeError::InvalidValue);
                }
                peds.push((id, egen));
            }
            let mut vehicles = Vec::with_capacity(vc);
            for _ in 0..vc {
                let id = r.u16()?;
                let egen = r.u16()?;
                if id == 0 {
                    return Err(DecodeError::InvalidValue);
                }
                vehicles.push((id, egen));
            }
            ReliableMsg::PopGlobalDespawn {
                sync_epoch,
                reason,
                server_total_peds,
                server_total_vehs,
                peds,
                vehicles,
            }
        }
        other => return Err(DecodeError::UnknownKind(other)),
    };
    r.end()?;
    Ok(msg)
}

/// Decodes a packet body (unreliable or reliable) after BLAKE3 opening.
pub fn decode_packet(k: u8, body: &[u8]) -> Result<Packet, DecodeError> {
    if kind::is_reliable(k) {
        if body.len() < RELIABLE_HEADER_BYTES {
            return Err(DecodeError::Truncated);
        }
        let rel_seq = u32::from_le_bytes(body[0..4].try_into().expect("4"));
        let ack = u32::from_le_bytes(body[4..8].try_into().expect("4"));
        let ack_bits = u32::from_le_bytes(body[8..12].try_into().expect("4"));
        if rel_seq == 0 {
            return Err(DecodeError::InvalidValue);
        }
        let msg = decode_reliable_payload(k, &body[RELIABLE_HEADER_BYTES..])?;
        return Ok(Packet::Reliable { rel_seq, ack, ack_bits, msg });
    }
    let mut r = Reader::new(body);
    let msg = match k {
        kind::PLAYER_STATE => {
            let player_id = r.u8()?;
            let seq = r.u32()?;
            let time_ms = r.u32()?;
            let pos = r.coord3()?;
            let vel = r.vec3()?;
            let heading = r.f32()?;
            // Every bit of the 16-bit flag word is a known flag (`pflag::KNOWN == u16::MAX`): none to refuse.
            const _: () = assert!(pflag::KNOWN == u16::MAX);
            let flags = r.u16()?;
            let weapon_hash = r.u32()?;
            let health = r.u16()?;
            let max_health = r.u16()?;
            let move_speed = r.f32()?;
            let model_key = r.u64()?;
            let outfit_hash = r.u32()?;
            let shots = r.u8()?;
            let aim_at = if flags & pflag::AIM != 0 { r.coord3()? } else { [0.0; 3] };
            let (vehicle_net_id, seat) = if flags & (pflag::IN_VEHICLE | pflag::ON_DECK) != 0 {
                (r.u32()?, r.seat()?)
            } else {
                (0, 0)
            };
            let deck_offset = if flags & pflag::ON_DECK != 0 && flags & pflag::IN_VEHICLE == 0 {
                [f32::from(r.i16()?) / 1000.0, f32::from(r.i16()?) / 1000.0, f32::from(r.i16()?) / 1000.0]
            } else {
                [0.0; 3]
            };
            let mut scenario_hash = if flags & pflag::HASH_CARRIERS != 0 { r.u32()? } else { 0 };
            let mut has_anim = false;
            let move_sub = if r.remaining() > 0 {
                let lead = r.u8()?;
                has_anim = lead & WIRE_HAS_ANIM != 0;
                let b = lead & !WIRE_HAS_ANIM;
                // Zero lead is only valid as the prefix of a non-empty task signature.
                if (lead == 0 && r.remaining() == 0) || b & !mflag::KNOWN != 0 {
                    return Err(DecodeError::InvalidValue);
                }
                if b & mflag::CLIPSET != 0 && flags & pflag::HASH_CARRIERS == 0 {
                    scenario_hash = r.u32()?;
                }
                b
            } else {
                0
            };
            let mut tasks = TaskSig::default();
            if r.remaining() > 0 || has_anim {
                let n = usize::from(r.u8()?);
                if (n == 0 && !has_anim) || n > MAX_TASK_SIG {
                    return Err(DecodeError::InvalidValue);
                }
                for _ in 0..n {
                    let id = r.u16()?;
                    if id > MAX_TASK_TYPE || tasks.contains(id) {
                        return Err(DecodeError::InvalidValue);
                    }
                    tasks.ids[usize::from(tasks.len)] = id;
                    tasks.len += 1;
                }
            }
            let anim = if has_anim {
                let (wire_anim, used) = anim::AnimWireSnapshot::decode_prefix(r.rest())?;
                r.advance(used)?;
                if wire_anim.is_empty() || !wire_anim.is_well_formed() {
                    return Err(DecodeError::InvalidValue);
                }
                wire_anim
            } else {
                anim::AnimWireSnapshot::default()
            };
            UnreliableMsg::PlayerState(PlayerState {
                player_id,
                seq,
                time_ms,
                pos,
                vel,
                heading,
                flags,
                weapon_hash,
                health,
                max_health,
                move_speed,
                model_key,
                outfit_hash,
                shots,
                aim_at,
                vehicle_net_id,
                seat,
                deck_offset,
                scenario_hash,
                move_sub,
                tasks,
                anim,
            })
        }
        kind::WORLD_TICK => {
            let server_tick = r.u32()?;
            let clock_hour = r.u8()?;
            let clock_min = r.u8()?;
            let clock_sec = r.u8()?;
            if clock_hour >= 24 || clock_min >= 60 || clock_sec >= 60 {
                return Err(DecodeError::InvalidValue);
            }
            let weather_hash = r.u32()?;
            let wind_speed = r.f32()?;
            let wind_dir = r.f32()?;
            let rain = r.f32()?;
            let snow = r.f32()?;
            UnreliableMsg::WorldTick(WorldTick {
                server_tick,
                clock_hour,
                clock_min,
                clock_sec,
                weather_hash,
                wind_speed,
                wind_dir,
                rain,
                snow,
            })
        }
        kind::REL_ACK => UnreliableMsg::RelAck { ack: r.u32()?, ack_bits: r.u32()? },
        kind::VEHICLE_STATE => {
            let net_id = r.u32()?;
            let owner_id = r.u8()?;
            let seq = r.u32()?;
            let time_ms = r.u32()?;
            let pos = r.coord3()?;
            let vel = r.vec3()?;
            let rot = r.vec3()?;
            let flags = r.u16()?;
            let steer_i8 = r.i8()?;
            let yaw_rate_mrad = r.i16()?;
            if net_id == 0 || vel.iter().any(|c| c.abs() > 500.0) || rot.iter().any(|c| c.abs() > 100.0) {
                return Err(DecodeError::InvalidValue);
            }
            UnreliableMsg::VehicleState(VehicleState { net_id, owner_id, seq, time_ms, pos, vel, rot, flags, steer_i8, yaw_rate_mrad })
        }
        kind::POP_PED_BATCH => {
            let pop_epoch = r.u32()?;
            let cell_x = r.i16()?;
            let cell_y = r.i16()?;
            let seq = r.u16()?;
            let count = usize::from(r.u8()?);
            if count > MAX_POP_PED_BATCH {
                return Err(DecodeError::InvalidValue);
            }
            let mut entities = Vec::with_capacity(count);
            for _ in 0..count {
                let net_id = r.u16()?;
                let entity_gen = r.u16()?;
                let packed = r.u8()?;
                let kind = PopPedKind::from_u8(packed & 0x03).ok_or(DecodeError::InvalidValue)?;
                let priority_tier = (packed >> 2) & 0x03;
                let has_model = packed & (1 << 4) != 0;
                let has_veh = packed & (1 << 5) != 0;
                let has_variation = packed & (1 << 6) != 0;
                let seated_compact = packed & (1 << 7) != 0;
                if seated_compact && !has_veh {
                    return Err(DecodeError::InvalidValue);
                }
                let model_hash = if has_model { r.u64()? } else { 0 };
                let variation_hash = if has_variation { r.u32()? } else { 0 };
                let veh_net_id = if has_veh { r.u32()? } else { 0 };
                let (pos, vel, heading) = if seated_compact {
                    ([0.0; 3], [0.0; 3], 0.0)
                } else {
                    let pos = r.coord3()?;
                    let vel = [unpack_vel_cm_s(r.i16()?), unpack_vel_cm_s(r.i16()?), unpack_vel_cm_s(r.i16()?)];
                    let heading = unpack_heading_u16(r.u16()?);
                    (pos, vel, heading)
                };
                let health = r.u16()?;
                let weapon = r.u32()?;
                let flags = r.u16()?;
                let seat = r.seat()?;
                if net_id == 0
                    || (has_veh && veh_net_id == 0)
                    || flags & !pop_pflag::KNOWN != 0
                    || (seated_compact && flags & pop_pflag::SEATED_COMPACT == 0)
                {
                    return Err(DecodeError::InvalidValue);
                }
                entities.push(PopPedState {
                    net_id,
                    entity_gen,
                    kind,
                    priority_tier,
                    model_hash,
                    pos,
                    vel,
                    heading,
                    health,
                    weapon,
                    variation_hash,
                    flags,
                    veh_net_id,
                    seat,
                });
            }
            UnreliableMsg::PopPedBatch { pop_epoch, cell_x, cell_y, seq, entities }
        }
        kind::POP_VEH_BATCH => {
            let pop_epoch = r.u32()?;
            let cell_x = r.i16()?;
            let cell_y = r.i16()?;
            let seq = r.u16()?;
            let count = usize::from(r.u8()?);
            if count > MAX_POP_VEH_BATCH {
                return Err(DecodeError::InvalidValue);
            }
            let mut entities = Vec::with_capacity(count);
            for _ in 0..count {
                let net_id = r.u16()?;
                let entity_gen = r.u16()?;
                let packed = r.u8()?;
                let kind = PopVehKind::from_u8(packed & 0x03).ok_or(DecodeError::InvalidValue)?;
                let veh_kind = VehicleKind::from_u8((packed >> 2) & 0x03).ok_or(DecodeError::InvalidValue)?;
                let priority_tier = (packed >> 4) & 0x03;
                let has_model = packed & (1 << 6) != 0;
                let has_look = packed & (1 << 7) != 0;
                let model_hash = if has_model { r.u64()? } else { 0 };
                let look_hash = if has_look { r.u32()? } else { 0 };
                let pos = r.coord3()?;
                let vel = [unpack_vel_cm_s(r.i16()?), unpack_vel_cm_s(r.i16()?), unpack_vel_cm_s(r.i16()?)];
                let rot = [unpack_rot_mrad(r.i16()?), unpack_rot_mrad(r.i16()?), unpack_rot_mrad(r.i16()?)];
                let steer_i8 = r.i8()?;
                let flags = r.u16()?;
                let pop_type = r.u8()?;
                if net_id == 0 {
                    return Err(DecodeError::InvalidValue);
                }
                entities.push(PopVehState {
                    net_id,
                    entity_gen,
                    kind,
                    veh_kind,
                    priority_tier,
                    pop_type,
                    model_hash,
                    look_hash,
                    pos,
                    vel,
                    rot,
                    steer_i8,
                    flags,
                });
            }
            UnreliableMsg::PopVehBatch { pop_epoch, cell_x, cell_y, seq, entities }
        }
        kind::PED_POSE => {
            let entity_kind = PoseEntityKind::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let net_id = r.u32()?;
            let seq = r.u32()?;
            let time_ms = r.u32()?;
            let root_bone_id = r.u32()?;
            let root_delta_mm = [r.i16()?, r.i16()?, r.i16()?];
            let pelvis_bone_id = r.u32()?;
            let pelvis_delta_mm = [r.i16()?, r.i16()?, r.i16()?];
            let count = usize::from(r.u8()?);
            if count > MAX_POSE_BONES {
                return Err(DecodeError::InvalidValue);
            }
            let mut bones = Vec::with_capacity(count);
            for _ in 0..count {
                let bone_id = r.u32()?;
                let quat = r.u32()?;
                bones.push(PackedBone { bone_id, quat });
            }
            UnreliableMsg::PedPose(PedPoseState {
                entity_kind,
                net_id,
                seq,
                time_ms,
                root_bone_id,
                root_delta_mm,
                pelvis_bone_id,
                pelvis_delta_mm,
                bones,
            })
        }
        kind::POP_PRESENCE_MANIFEST => {
            let pop_epoch = r.u32()?;
            let manifest_seq = r.u16()?;
            let flags_kind = r.u8()?;
            let chunk_idx = r.u8()?;
            let chunk_count = r.u8()?;
            let count = usize::from(r.u8()?);
            let total_entities = r.u16()?;
            if flags_kind > 1
                || chunk_count == 0
                || usize::from(chunk_count) > MAX_POP_MANIFEST_CHUNKS
                || chunk_idx >= chunk_count
                || count > MAX_POP_MANIFEST_ENTRIES
            {
                return Err(DecodeError::InvalidValue);
            }
            let mut entries = Vec::with_capacity(count);
            for _ in 0..count {
                let net_id = r.u16()?;
                let entity_gen = r.u16()?;
                if net_id == 0 {
                    return Err(DecodeError::InvalidValue);
                }
                entries.push((net_id, entity_gen));
            }
            UnreliableMsg::PopPresenceManifest {
                pop_epoch,
                manifest_seq,
                is_veh: flags_kind == 1,
                chunk_idx,
                chunk_count,
                total_entities,
                entries,
            }
        }
        kind::POP_GLOBAL_PAGE => {
            let sync_epoch = r.u32()?;
            let snapshot_seq = r.u16()?;
            let is_veh_b = r.u8()?;
            if is_veh_b > 1 {
                return Err(DecodeError::InvalidValue);
            }
            let is_veh = is_veh_b == 1;
            let page_idx = r.u16()?;
            let page_count = r.u16()?;
            let server_total_peds = r.u16()?;
            let server_total_vehs = r.u16()?;
            let count = usize::from(r.u8()?);
            if count > MAX_GLOBAL_PAGE_ENTRIES {
                return Err(DecodeError::InvalidValue);
            }
            if snapshot_seq != 0 && (page_count == 0 || page_idx >= page_count) {
                return Err(DecodeError::InvalidValue);
            }
            let mut entries = Vec::with_capacity(count);
            for _ in 0..count {
                let e = GlobalPopEntry {
                    net_id: r.u16()?,
                    entity_gen: r.u16()?,
                    owner_id: r.u8()?,
                    kind: r.u8()?,
                    sub_kind: r.u8()?,
                    pop_type: r.u8()?,
                    flags: r.u16()?,
                    model_hash: r.u64()?,
                    veh_net_id: r.u32()?,
                    pos: r.coord3()?,
                    heading: r.f32()?,
                };
                if !e.is_valid(is_veh) {
                    return Err(DecodeError::InvalidValue);
                }
                entries.push(e);
            }
            UnreliableMsg::PopGlobalPage {
                sync_epoch,
                snapshot_seq,
                is_veh,
                page_idx,
                page_count,
                server_total_peds,
                server_total_vehs,
                entries,
            }
        }
        kind::POP_GLOBAL_DELTA => {
            let sync_epoch = r.u32()?;
            let is_veh_b = r.u8()?;
            if is_veh_b > 1 {
                return Err(DecodeError::InvalidValue);
            }
            let is_veh = is_veh_b == 1;
            let server_total_peds = r.u16()?;
            let server_total_vehs = r.u16()?;
            let count = usize::from(r.u8()?);
            if count > MAX_GLOBAL_DELTA_ENTRIES {
                return Err(DecodeError::InvalidValue);
            }
            let mut deltas = Vec::with_capacity(count);
            for _ in 0..count {
                let d = GlobalPopDelta {
                    net_id: r.u16()?,
                    entity_gen: r.u16()?,
                    owner_id: r.u8()?,
                    tier: r.u8()?,
                    flags: r.u16()?,
                    pos: r.coord3()?,
                    heading: r.f32()?,
                    speed_q: r.u8()?,
                };
                if !d.is_valid(is_veh) {
                    return Err(DecodeError::InvalidValue);
                }
                deltas.push(d);
            }
            UnreliableMsg::PopGlobalDelta {
                sync_epoch,
                is_veh,
                server_total_peds,
                server_total_vehs,
                deltas,
            }
        }
        other => return Err(DecodeError::UnknownKind(other)),
    };
    r.end()?;
    Ok(Packet::Unreliable(msg))
}

/// Seals an unreliable message into an authenticated UDP datagram.
pub fn seal_unreliable(key: &Key, sender: u8, run: u32, number: u32, msg: &UnreliableMsg) -> Vec<u8> {
    let body = encode_unreliable(msg);
    seal::seal(key, seal::Header { kind: msg.kind(), sender, run, number }, &body)
}

/// Seals a reliable outbound frame into an authenticated UDP datagram.
pub fn seal_reliable(key: &Key, sender: u8, run: u32, number: u32, frame: &OutboundReliable) -> Vec<u8> {
    let mut body = Vec::with_capacity(RELIABLE_HEADER_BYTES + frame.payload.len());
    body.extend_from_slice(&frame.rel_seq.to_le_bytes());
    body.extend_from_slice(&frame.ack.to_le_bytes());
    body.extend_from_slice(&frame.ack_bits.to_le_bytes());
    body.extend_from_slice(&frame.payload);
    seal::seal(key, seal::Header { kind: frame.kind, sender, run, number }, &body)
}

/// Opens and decodes a sealed UDP datagram.
pub fn open_packet(key: &Key, datagram: &[u8]) -> Result<(seal::Header, Packet), PacketError> {
    let (hdr, body) = seal::open(key, datagram).map_err(PacketError::Open)?;
    let pkt = decode_packet(hdr.kind, &body).map_err(PacketError::Decode)?;
    Ok((hdr, pkt))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketError {
    Open(OpenError),
    Decode(DecodeError),
}

impl fmt::Display for PacketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PacketError::Open(e) => write!(f, "open error: {e:?}"),
            PacketError::Decode(e) => write!(f, "decode error: {e}"),
        }
    }
}

impl std::error::Error for PacketError {}

/// Splits an appearance item list into MTU-safe reliable `Appearance` chunks.
pub fn appearance_chunks(player_id: u8, model_key: u64, outfit_hash: u32, items: &[(u32, u32)]) -> Vec<ReliableMsg> {
    if items.is_empty() {
        return vec![ReliableMsg::Appearance {
            player_id,
            model_key,
            outfit_hash,
            chunk_idx: 0,
            chunk_count: 1,
            items: Vec::new(),
        }];
    }
    let chunks: Vec<&[(u32, u32)]> = items.chunks(MAX_OUTFIT_ITEMS).collect();
    let total = chunks.len().min(u8::MAX as usize) as u8;
    chunks
        .into_iter()
        .take(total as usize)
        .enumerate()
        .map(|(idx, slice)| ReliableMsg::Appearance {
            player_id,
            model_key,
            outfit_hash,
            chunk_idx: idx as u8,
            chunk_count: total,
            items: slice.to_vec(),
        })
        .collect()
}

/// Splits a vehicle visual recipe list into MTU-safe reliable `VehicleAppearance` chunks.
pub fn vehicle_appearance_chunks(is_pop: bool, net_id: u32, mode: u8, look_hash: u32, recipes: &[u32]) -> Vec<ReliableMsg> {
    let clamped = &recipes[..recipes.len().min(MAX_VEH_RECIPES)];
    if clamped.is_empty() {
        return vec![ReliableMsg::VehicleAppearance {
            is_pop,
            net_id,
            mode,
            look_hash,
            chunk_idx: 0,
            chunk_count: 1,
            recipes: Vec::new(),
        }];
    }
    let chunks: Vec<&[u32]> = clamped.chunks(VEH_APPEARANCE_CHUNK_RECIPES).collect();
    let total = chunks.len().min(4) as u8;
    chunks
        .into_iter()
        .take(total as usize)
        .enumerate()
        .map(|(idx, slice)| ReliableMsg::VehicleAppearance {
            is_pop,
            net_id,
            mode,
            look_hash,
            chunk_idx: idx as u8,
            chunk_count: total,
            recipes: slice.to_vec(),
        })
        .collect()
}

/// Dynamically packs a slice of [`PopPedState`] into MTU-safe `PopPedBatch` messages
/// (each sealed strictly `<= MAX_POP_DATAGRAM_BYTES` = `1,050 B`).
pub fn pop_ped_batches(pop_epoch: u32, cell_x: i16, cell_y: i16, seq: u16, peds: &[PopPedState]) -> Vec<UnreliableMsg> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut cur_bytes = 0usize;
    let mut batch_idx = 0u16;
    for &p in peds {
        let sz = pop_ped_wire_size(&p);
        if !cur.is_empty() && (cur.len() >= MAX_POP_PED_BATCH || cur_bytes + sz > MAX_POP_BATCH_BODY_BYTES) {
            out.push(UnreliableMsg::PopPedBatch {
                pop_epoch,
                cell_x,
                cell_y,
                seq: seq.wrapping_add(batch_idx),
                entities: std::mem::take(&mut cur),
            });
            batch_idx = batch_idx.wrapping_add(1);
            cur_bytes = 0;
        }
        cur_bytes += sz;
        cur.push(p);
    }
    if !cur.is_empty() {
        out.push(UnreliableMsg::PopPedBatch {
            pop_epoch,
            cell_x,
            cell_y,
            seq: seq.wrapping_add(batch_idx),
            entities: cur,
        });
    }
    out
}

/// Dynamically packs a slice of [`PopVehState`] into MTU-safe `PopVehBatch` messages
/// (each sealed strictly `<= MAX_POP_DATAGRAM_BYTES` = `1,050 B`).
pub fn pop_veh_batches(pop_epoch: u32, cell_x: i16, cell_y: i16, seq: u16, vehs: &[PopVehState]) -> Vec<UnreliableMsg> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut cur_bytes = 0usize;
    let mut batch_idx = 0u16;
    for &v in vehs {
        let sz = pop_veh_wire_size(&v);
        if !cur.is_empty() && (cur.len() >= MAX_POP_VEH_BATCH || cur_bytes + sz > MAX_POP_BATCH_BODY_BYTES) {
            out.push(UnreliableMsg::PopVehBatch {
                pop_epoch,
                cell_x,
                cell_y,
                seq: seq.wrapping_add(batch_idx),
                entities: std::mem::take(&mut cur),
            });
            batch_idx = batch_idx.wrapping_add(1);
            cur_bytes = 0;
        }
        cur_bytes += sz;
        cur.push(v);
    }
    if !cur.is_empty() {
        out.push(UnreliableMsg::PopVehBatch {
            pop_epoch,
            cell_x,
            cell_y,
            seq: seq.wrapping_add(batch_idx),
            entities: cur,
        });
    }
    out
}

/// Splits a full-pool `(net_id, entity_gen)` presence census into `1..=8` fragmented
/// `PopPresenceManifest` datagrams (each sealed `<= 920 B <= MAX_POP_DATAGRAM_BYTES`).
pub fn pop_presence_manifest_chunks(
    pop_epoch: u32,
    manifest_seq: u16,
    is_veh: bool,
    entries: &[(u16, u16)],
) -> Vec<UnreliableMsg> {
    let max_total = MAX_POP_MANIFEST_ENTRIES * MAX_POP_MANIFEST_CHUNKS;
    let clamped = &entries[..entries.len().min(max_total)];
    let total_entities = clamped.len().min(u16::MAX as usize) as u16;
    if clamped.is_empty() {
        return vec![UnreliableMsg::PopPresenceManifest {
            pop_epoch,
            manifest_seq,
            is_veh,
            chunk_idx: 0,
            chunk_count: 1,
            total_entities: 0,
            entries: Vec::new(),
        }];
    }
    let chunks: Vec<&[(u16, u16)]> = clamped.chunks(MAX_POP_MANIFEST_ENTRIES).collect();
    let chunk_count = chunks.len().min(MAX_POP_MANIFEST_CHUNKS) as u8;
    chunks
        .into_iter()
        .take(usize::from(chunk_count))
        .enumerate()
        .map(|(idx, slice)| UnreliableMsg::PopPresenceManifest {
            pop_epoch,
            manifest_seq,
            is_veh,
            chunk_idx: idx as u8,
            chunk_count,
            total_entities,
            entries: slice.to_vec(),
        })
        .collect()
}

/// Splits arbitrary-length ped and vehicle retirement lists into MTU-safe `PopDespawn`
/// frames (`<= 128` peds and `<= 128` vehicles per frame, never silently truncating).
pub fn pop_despawn_chunks(pop_epoch: u32, reason: u8, peds: &[u16], vehicles: &[u16]) -> Vec<ReliableMsg> {
    if peds.is_empty() && vehicles.is_empty() {
        return Vec::new();
    }
    let p_chunks: Vec<&[u16]> = peds.chunks(MAX_POP_DESPAWN_IDS).collect();
    let v_chunks: Vec<&[u16]> = vehicles.chunks(MAX_POP_DESPAWN_IDS).collect();
    let n = p_chunks.len().max(v_chunks.len());
    (0..n)
        .map(|i| ReliableMsg::PopDespawn {
            pop_epoch,
            reason: reason.min(pop_despawn_reason::MAX_KNOWN),
            peds: p_chunks.get(i).copied().unwrap_or(&[]).to_vec(),
            vehicles: v_chunks.get(i).copied().unwrap_or(&[]).to_vec(),
        })
        .collect()
}

/// Jenkins one-at-a-time lowercase hash (matches the title's weather/name hashes).
pub fn joaat(name: &str) -> u32 {
    let mut h = 0u32;
    for b in name.bytes() {
        h = h.wrapping_add(u32::from(b.to_ascii_lowercase()));
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_unreliable_and_reliable_message_roundtrips_under_mtu() {
        let key = Key::from_secret("v2-test-secret");
        let unreliable = [
            UnreliableMsg::PlayerState(PlayerState {
                player_id: 2,
                seq: 42,
                time_ms: 12_345,
                pos: [100.5, -200.25, 30.0],
                vel: [1.5, -0.5, 0.0],
                heading: 2.35,
                flags: pflag::CROUCH | pflag::AIM | pflag::SPRINT,
                weapon_hash: 0x1b06_d571,
                health: 180,
                max_health: 200,
                move_speed: 3.2,
                model_key: 0x6b13_b6b4_3f95_9856,
                outfit_hash: 0x81cb_12c0,
                shots: 201,
                aim_at: [110.0, -195.0, 31.5],
                vehicle_net_id: 0,
                seat: 0,
                deck_offset: [0.0; 3],
                scenario_hash: 0,
                move_sub: 0,
                tasks: TaskSig::from_ids([0x010, 0x013, 0x089]),
                anim: anim::AnimWireSnapshot::default(),
            }),
            UnreliableMsg::PlayerState(PlayerState {
                player_id: 1,
                seq: 7,
                time_ms: 99,
                pos: [5.0, 6.0, 7.0],
                flags: pflag::IN_VEHICLE | pflag::RAGDOLL,
                health: 100,
                max_health: 200,
                vehicle_net_id: 12,
                seat: DRIVER_SEAT,
                ..PlayerState::default()
            }),
            UnreliableMsg::PlayerState(PlayerState {
                player_id: 3,
                seq: 8,
                time_ms: 132,
                pos: [15.0, 20.0, 3.8],
                flags: pflag::ON_DECK,
                health: 200,
                max_health: 200,
                vehicle_net_id: 9,
                seat: DECK_SEAT,
                deck_offset: [0.25, 1.5, 0.85],
                ..PlayerState::default()
            }),
            UnreliableMsg::WorldTick(WorldTick {
                server_tick: 999,
                clock_hour: 14,
                clock_min: 35,
                clock_sec: 12,
                weather_hash: joaat("CLEAR"),
                wind_speed: 4.5,
                wind_dir: 1.2,
                rain: 0.0,
                snow: 0.0,
            }),
            UnreliableMsg::RelAck { ack: 12, ack_bits: 0x00ff_00ff },
            UnreliableMsg::VehicleState(VehicleState {
                net_id: 7,
                owner_id: 1,
                seq: 88,
                time_ms: 4_000,
                pos: [1.0, 2.0, 3.0],
                vel: [10.0, 0.0, 0.0],
                rot: [0.02, -0.01, 1.5],
                flags: vflag::ENGINE_ON | vflag::ON_WHEELS | vflag::BRAKE_LIGHTS,
                steer_i8: -64,
                yaw_rate_mrad: 1_250,
            }),
        ];
        for (i, msg) in unreliable.iter().enumerate() {
            let pkt = seal_unreliable(&key, 1, 77, i as u32 + 1, msg);
            assert!(pkt.len() <= MAX_DATAGRAM, "unreliable packet {} bytes > {MAX_DATAGRAM}", pkt.len());
            let (_, decoded) = open_packet(&key, &pkt).unwrap();
            assert_eq!(decoded, Packet::Unreliable(msg.clone()));
        }

        let reliable = [
            ReliableMsg::Hello { client_ver: VERSION, name: "Player1".into(), requested_role: Protagonist::Primary },
            ReliableMsg::Welcome { player_id: 1, assigned_role: Protagonist::Primary, max_players: 4, tick_hz: 30, server_time_ms: 50_000 },
            ReliableMsg::Refuse { reason: RefuseReason::ServerFull },
            ReliableMsg::PlayerJoined { player_id: 2, role: Protagonist::Secondary, name: "Player2".into() },
            ReliableMsg::PlayerLeft { player_id: 2, reason: LeaveReason::Timeout },
            ReliableMsg::Appearance {
                player_id: 1,
                model_key: 0xfbf1_dae4_1545_b75d,
                outfit_hash: 0xdead_beef,
                chunk_idx: 0,
                chunk_count: 1,
                items: (0..MAX_OUTFIT_ITEMS as u32).map(|k| (k + 1, k * 2)).collect(),
            },
            ReliableMsg::Waypoint { player_id: 1, active: true, x: 500.0, y: -600.0, z: 25.0 },
            ReliableMsg::Waypoint { player_id: 1, active: false, x: 0.0, y: 0.0, z: 0.0 },
            ReliableMsg::Ping { sent_ms: 123_456 },
            ReliableMsg::Pong { sent_ms: 123_456, server_ms: 123_500 },
            ReliableMsg::Goodbye { player_id: 1 },
            ReliableMsg::VehicleRegister { tag: 9, model: 0x1234, kind: VehicleKind::Bike, pos: [1.0, 2.0, 3.0], heading: 0.5, promoted_pop_net_id: 42 },
            ReliableMsg::VehicleSpawned { net_id: 1, owner_id: 1, tag: 9, model: 0x1234, kind: VehicleKind::Boat, pos: [1.0, 2.0, 3.0], heading: 0.5 },
            ReliableMsg::VehicleRequestControl { net_id: 1, seat: DRIVER_SEAT },
            ReliableMsg::VehicleOwnerChanged { net_id: 1, new_owner_id: 2 },
            ReliableMsg::VehicleDespawn { net_id: 1 },
            ReliableMsg::Impact(Impact {
                target_id: 2,
                attacker_id: 1,
                kind: ImpactKind::Bullet,
                damage: 35,
                weapon: 0xdead_beef,
                bone: 21030,
                at: [10.0, 20.0, 30.0],
            }),
            ReliableMsg::ReviveState { player_id: 2, state: ReviveKind::Reviving, reviver_id: 1, progress_pct: 40 },
            ReliableMsg::WantedReport { level: 3, epoch: 7 },
            ReliableMsg::WantedLevel { level: 0, epoch: 8 },
            ReliableMsg::Explosion { player_id: 2, exp_type: 7, at: [1.0, -2.0, 3.0] },
        ];
        for (i, msg) in reliable.iter().enumerate() {
            let frame = OutboundReliable {
                kind: msg.kind(),
                rel_seq: i as u32 + 1,
                ack: i as u32,
                ack_bits: 0x5555,
                payload: encode_reliable_payload(msg),
            };
            let pkt = seal_reliable(&key, 1, 77, i as u32 + 100, &frame);
            assert!(pkt.len() <= MAX_DATAGRAM, "reliable packet {} bytes > {MAX_DATAGRAM}", pkt.len());
            let (_, decoded) = open_packet(&key, &pkt).unwrap();
            assert_eq!(
                decoded,
                Packet::Reliable { rel_seq: frame.rel_seq, ack: frame.ack, ack_bits: frame.ack_bits, msg: msg.clone() }
            );
        }
    }

    #[test]
    fn role_assignment_is_deterministic_and_reuses_freed_slots() {
        // 1-2 players: exact existing behavior preserved.
        assert_eq!(assign_role(Protagonist::Any, &[]), Protagonist::Primary);
        assert_eq!(assign_role(Protagonist::Any, &[Protagonist::Primary]), Protagonist::Secondary);
        assert_eq!(assign_role(Protagonist::Any, &[Protagonist::Secondary]), Protagonist::Primary);
        assert_eq!(assign_role(Protagonist::Primary, &[]), Protagonist::Primary);
        assert_eq!(assign_role(Protagonist::Primary, &[Protagonist::Primary]), Protagonist::Secondary);
        assert_eq!(assign_role(Protagonist::Secondary, &[]), Protagonist::Secondary);
        assert_eq!(assign_role(Protagonist::Secondary, &[Protagonist::Secondary]), Protagonist::Primary);

        // 3rd & 4th players: NEVER duplicate Primary or Secondary regardless of requested role.
        let both = [Protagonist::Primary, Protagonist::Secondary];
        assert_eq!(assign_role(Protagonist::Any, &both), Protagonist::Any);
        assert_eq!(assign_role(Protagonist::Primary, &both), Protagonist::Any);
        assert_eq!(assign_role(Protagonist::Secondary, &both), Protagonist::Any);

        let three = [Protagonist::Primary, Protagonist::Secondary, Protagonist::Any];
        assert_eq!(assign_role(Protagonist::Any, &three), Protagonist::Any);
        assert_eq!(assign_role(Protagonist::Primary, &three), Protagonist::Any);
        assert_eq!(assign_role(Protagonist::Secondary, &three), Protagonist::Any);

        // Freed protagonist slot reuses cleanly even while 3rd/4th extra (`Any`) peers remain connected.
        assert_eq!(assign_role(Protagonist::Any, &[Protagonist::Secondary, Protagonist::Any]), Protagonist::Primary);
        assert_eq!(assign_role(Protagonist::Primary, &[Protagonist::Secondary, Protagonist::Any]), Protagonist::Primary);
        assert_eq!(assign_role(Protagonist::Any, &[Protagonist::Primary, Protagonist::Any]), Protagonist::Secondary);
        assert_eq!(
            assign_role(Protagonist::Secondary, &[Protagonist::Primary, Protagonist::Any]),
            Protagonist::Secondary
        );

        // Priority rank and protagonist predicate: Primary < Secondary < Any.
        assert!(Protagonist::Primary.is_protagonist());
        assert!(Protagonist::Secondary.is_protagonist());
        assert!(!Protagonist::Any.is_protagonist());
        assert!(Protagonist::Primary.host_priority_rank() < Protagonist::Secondary.host_priority_rank());
        assert!(Protagonist::Secondary.host_priority_rank() < Protagonist::Any.host_priority_rank());

        // Wire v29 roundtrip of `Protagonist::Any` in Welcome & PlayerJoined (zero wire bump).
        let welcome_any = ReliableMsg::Welcome {
            player_id: 3,
            assigned_role: Protagonist::Any,
            max_players: 4,
            tick_hz: 30,
            server_time_ms: 42_000,
        };
        let joined_any = ReliableMsg::PlayerJoined {
            player_id: 4,
            role: Protagonist::Any,
            name: "Extra4".into(),
        };
        for msg in [welcome_any, joined_any] {
            let enc = encode_reliable_payload(&msg);
            let dec = decode_reliable_payload(msg.kind(), &enc).expect("Any must decode cleanly on wire v29");
            assert_eq!(dec, msg);
        }
    }

    #[test]
    fn phase23_messages_reject_bad_values() {
        let key = Key::from_secret("pw");
        let seal_rel = |msg: &ReliableMsg| {
            let frame = OutboundReliable { kind: msg.kind(), rel_seq: 1, ack: 0, ack_bits: 0, payload: encode_reliable_payload(msg) };
            seal_reliable(&key, 1, 1, 1, &frame)
        };
        // Impact damage over the cap and a zero target are refused.
        let mut payload = encode_reliable_payload(&ReliableMsg::Impact(Impact {
            target_id: 2,
            attacker_id: 0,
            kind: ImpactKind::Melee,
            damage: 10,
            weapon: 0,
            bone: -1,
            at: [0.0; 3],
        }));
        payload[3..5].copy_from_slice(&(MAX_IMPACT_DAMAGE + 1).to_le_bytes());
        assert_eq!(decode_reliable_payload(kind::IMPACT, &payload), Err(DecodeError::InvalidValue));
        payload[0] = 0;
        assert_eq!(decode_reliable_payload(kind::IMPACT, &payload), Err(DecodeError::InvalidValue));
        // A seat outside -1..=15 is refused.
        let mut ctl = encode_reliable_payload(&ReliableMsg::VehicleRequestControl { net_id: 3, seat: 0 });
        ctl[4] = (-5i8) as u8;
        assert_eq!(decode_reliable_payload(kind::VEHICLE_REQUEST_CONTROL, &ctl), Err(DecodeError::InvalidValue));
        // A wanted level over the title's maximum is refused; the maximum passes.
        let pkt = seal_rel(&ReliableMsg::WantedLevel { level: MAX_WANTED, epoch: 1 });
        assert!(open_packet(&key, &pkt).is_ok());
        let mut bad = encode_reliable_payload(&ReliableMsg::WantedReport { level: 1, epoch: 1 });
        bad[0] = MAX_WANTED + 1;
        assert_eq!(decode_reliable_payload(kind::WANTED_REPORT, &bad), Err(DecodeError::InvalidValue));
        // All 16 vehicle flag bits (including vflag::HORN = 0x8000 in Wire v29) decode cleanly;
        // zero net id, absurd velocities, and absurd rotations never pass.
        let mut raw = encode_unreliable(&UnreliableMsg::VehicleState(VehicleState { net_id: 1, ..VehicleState::default() }));
        let n = raw.len();
        raw[n - 5..n - 3].copy_from_slice(&vflag::HORN.to_le_bytes());
        assert_eq!(
            decode_packet(kind::VEHICLE_STATE, &raw),
            Ok(Packet::Unreliable(UnreliableMsg::VehicleState(VehicleState {
                net_id: 1,
                flags: vflag::HORN,
                ..VehicleState::default()
            })))
        );
        for v in [
            VehicleState { net_id: 0, ..VehicleState::default() },
            VehicleState { net_id: 1, vel: [900.0, 0.0, 0.0], ..VehicleState::default() },
            VehicleState { net_id: 1, rot: [0.0, 0.0, 200.0], ..VehicleState::default() },
        ] {
            let pkt = seal_unreliable(&key, 1, 1, 2, &UnreliableMsg::VehicleState(v));
            assert_eq!(open_packet(&key, &pkt), Err(PacketError::Decode(DecodeError::InvalidValue)), "{v:?}");
        }
        // The vehicle fields of a player state travel only while seated.
        let walking = PlayerState { flags: 0, vehicle_net_id: 9, seat: 2, ..PlayerState::default() };
        let seated = PlayerState { flags: pflag::IN_VEHICLE, vehicle_net_id: 9, seat: 2, ..PlayerState::default() };
        let a = encode_unreliable(&UnreliableMsg::PlayerState(walking));
        let b = encode_unreliable(&UnreliableMsg::PlayerState(seated));
        assert_eq!(b.len(), a.len() + 5);
        let Packet::Unreliable(UnreliableMsg::PlayerState(back)) = decode_packet(kind::PLAYER_STATE, &a).unwrap() else { panic!() };
        assert_eq!((back.vehicle_net_id, back.seat), (0, 0));
    }

    #[test]
    fn vehicle_kinds_follow_the_model_record_type_and_impact_reach() {
        assert_eq!(VehicleKind::from_vehicle_type(0), Some(VehicleKind::Ground));
        assert_eq!(VehicleKind::from_vehicle_type(2), Some(VehicleKind::Ground));
        assert_eq!(VehicleKind::from_vehicle_type(7), Some(VehicleKind::Bike));
        assert_eq!(VehicleKind::from_vehicle_type(8), Some(VehicleKind::Bike));
        assert_eq!(VehicleKind::from_vehicle_type(10), Some(VehicleKind::Boat));
        assert_eq!(VehicleKind::from_vehicle_type(5), Some(VehicleKind::Air));
        assert_eq!(VehicleKind::from_vehicle_type(14), None);
        assert!(VehicleKind::Ground.on_wheels() && VehicleKind::Bike.on_wheels());
        assert!(!VehicleKind::Boat.on_wheels() && !VehicleKind::Air.on_wheels());
        assert_eq!(ImpactKind::Melee.reach_m(), 12.0);
        assert_eq!(ImpactKind::Vehicle.reach_m(), 40.0);
        assert_eq!(ImpactKind::Bullet.reach_m(), 300.0);
    }

    #[test]
    fn invalid_flags_nan_and_out_of_range_coords_are_rejected() {
        let key = Key::from_secret("pw");
        let bad = UnreliableMsg::PlayerState(PlayerState { pos: [MAX_COORD + 10.0, 0.0, 0.0], ..PlayerState::default() });
        let pkt = seal_unreliable(&key, 1, 1, 1, &bad);
        assert_eq!(open_packet(&key, &pkt), Err(PacketError::Decode(DecodeError::InvalidValue)));
    }

    #[test]
    fn phase4_messages_roundtrip_and_worst_case_batches_stay_under_1050_bytes() {
        let key = Key::from_secret("phase4-mtu");
        assert_eq!(VERSION, 30);

        // VehicleDamage reliable message roundtrips losslessly well under MTU.
        let dmg_msg = ReliableMsg::VehicleDamage {
            is_pop: false,
            net_id: 7,
            damage: VehicleDamageState {
                engine_hp: -250,
                body_hp: 420,
                petrol_hp: 650,
                entity_hp: 512,
                tyre_burst_mask: 0b0010_0101,
                window_broken_mask: 0b0000_1111,
                door_broken_mask: 0b0000_0011,
                dirt_tenths: 125,
                fixed_epoch: 3,
                door_open_mask: 0b0011_0000,
                door_lock_status: door_lock::LOCKED,
            },
        };
        let dmg_frame = OutboundReliable {
            rel_seq: 99,
            ack: 0,
            ack_bits: 0,
            kind: dmg_msg.kind(),
            payload: encode_reliable_payload(&dmg_msg),
        };
        let dmg_sealed = seal_reliable(&key, 1, 1, 99, &dmg_frame);
        assert!(dmg_sealed.len() <= MAX_DATAGRAM);
        assert_eq!(
            open_packet(&key, &dmg_sealed).unwrap().1,
            Packet::Reliable { rel_seq: 99, ack: 0, ack_bits: 0, msg: dmg_msg }
        );
        // Reject out-of-range door_lock_status (> MAX_DOOR_LOCK_STATUS = 20) and sanitize unsafe engine lock codes.
        let mut bad_lock = dmg_frame.payload.clone();
        *bad_lock.last_mut().unwrap() = MAX_DOOR_LOCK_STATUS + 1;
        assert_eq!(decode_reliable_payload(kind::VEHICLE_DAMAGE, &bad_lock), Err(DecodeError::InvalidValue));
        assert_eq!(door_lock::sanitize_engine_status(1), door_lock::UNLOCKED);
        assert_eq!(door_lock::sanitize_engine_status(2), door_lock::LOCKED);
        assert_eq!(door_lock::sanitize_engine_status(7), door_lock::LOCKED_CAN_BE_DAMAGED);
        assert_eq!(door_lock::sanitize_engine_status(4), door_lock::NONE, "LOCKED_PLAYER_INSIDE never replicated");
        assert_eq!(door_lock::sanitize_engine_status(11), door_lock::NONE, "INDIVIDUAL_DOORS anti-jack never replicated");
        assert_eq!(door_lock::sanitize_engine_status(99), door_lock::NONE);

        // VehicleAppearance worst-case 192-recipe split stays well under MAX_DATAGRAM.
        let recipes: Vec<u32> = (1..=MAX_VEH_RECIPES as u32).map(|i| i.wrapping_mul(0x9e37_79b1)).collect();
        let veh_chunks = vehicle_appearance_chunks(true, 42, VEH_LOOK_FULL, 0xabcd_1234, &recipes);
        assert_eq!(veh_chunks.len(), 2);
        let mut rebuilt = Vec::new();
        for (idx, msg) in veh_chunks.iter().enumerate() {
            let frame = OutboundReliable {
                rel_seq: idx as u32 + 1,
                ack: 0,
                ack_bits: 0,
                kind: msg.kind(),
                payload: encode_reliable_payload(msg),
            };
            let sealed = seal_reliable(&key, 1, 1, idx as u32 + 1, &frame);
            assert!(sealed.len() <= MAX_DATAGRAM, "veh appearance chunk {idx} too large: {}", sealed.len());
            match open_packet(&key, &sealed).unwrap().1 {
                Packet::Reliable { msg: decoded, .. } => {
                    assert_eq!(&decoded, msg);
                    if let ReliableMsg::VehicleAppearance { recipes: r, .. } = decoded {
                        rebuilt.extend(r);
                    }
                }
                other => panic!("unexpected packet: {other:?}"),
            }
        }
        assert_eq!(rebuilt, recipes);

        // Worst-case full keyframe PopPedBatch (640 peds with model + variation + veh_net_id).
        let peds: Vec<PopPedState> = (1..=MAX_POP_PEDS as u16)
            .map(|id| PopPedState {
                net_id: id,
                entity_gen: (id % 250) + 1,
                kind: PopPedKind::Police,
                priority_tier: (id % 4) as u8,
                model_hash: 0x1122_3344_5566_7788 + u64::from(id),
                pos: [120.5 + f32::from(id), -40.25, 12.0],
                vel: [1.20, -0.80, 0.0],
                heading: 1.57,
                health: 200,
                weapon: 0x1b06_d571,
                variation_hash: 0x1357_2468,
                flags: pop_pflag::COMBAT | pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH,
                veh_net_id: 500_000 + u32::from(id),
                seat: DRIVER_SEAT,
            })
            .collect();
        let ped_batches = pop_ped_batches(7, -3, 7, 42, &peds);
        let mut decoded_peds = 0usize;
        for (i, msg) in ped_batches.iter().enumerate() {
            let pkt = seal_unreliable(&key, 1, 99, 1 + i as u32, msg);
            assert!(pkt.len() <= MAX_POP_DATAGRAM_BYTES, "PopPedBatch {i} sealed {} B > {MAX_POP_DATAGRAM_BYTES} B", pkt.len());
            let Packet::Unreliable(UnreliableMsg::PopPedBatch { pop_epoch, entities, .. }) = open_packet(&key, &pkt).unwrap().1 else {
                panic!("expected PopPedBatch");
            };
            assert_eq!(pop_epoch, 7);
            for d in &entities {
                let src = &peds[decoded_peds];
                assert_eq!(d.net_id, src.net_id);
                assert_eq!(d.entity_gen, src.entity_gen);
                assert_eq!(d.kind, src.kind);
                assert_eq!(d.priority_tier, src.priority_tier);
                assert_eq!(d.model_hash, src.model_hash);
                assert_eq!(d.variation_hash, src.variation_hash);
                assert_eq!(d.veh_net_id, src.veh_net_id);
                assert_eq!(d.pos, src.pos);
                assert!((d.vel[0] - src.vel[0]).abs() <= 0.01);
                assert!((d.heading - src.heading).abs() <= 0.001);
                decoded_peds += 1;
            }
        }
        assert_eq!(decoded_peds, MAX_POP_PEDS);

        // Seated-compact delta peds encode in exactly 18 B each (48 fit in 1 datagram <= 903 B sealed).
        let seated: Vec<PopPedState> = (1..=MAX_POP_PED_BATCH as u16)
            .map(|id| PopPedState {
                net_id: id,
                entity_gen: 3,
                kind: PopPedKind::Ambient,
                priority_tier: 3,
                model_hash: 0,
                pos: [99.0, 99.0, 9.0],
                vel: [5.0, 0.0, 0.0],
                heading: 1.0,
                health: 200,
                weapon: 0,
                variation_hash: 0,
                flags: pop_pflag::IN_VEH | pop_pflag::SEATED_COMPACT,
                veh_net_id: 99,
                seat: 0,
            })
            .collect();
        assert_eq!(pop_ped_wire_size(&seated[0]), 18);
        let seated_batches = pop_ped_batches(9, 0, 0, 1, &seated);
        assert_eq!(seated_batches.len(), 1);
        let seated_pkt = seal_unreliable(&key, 1, 99, 500, &seated_batches[0]);
        assert!(seated_pkt.len() <= 920, "48 seated-compact peds sealed {} B", seated_pkt.len());
        let Packet::Unreliable(UnreliableMsg::PopPedBatch { entities, .. }) = open_packet(&key, &seated_pkt).unwrap().1 else {
            panic!();
        };
        assert_eq!(entities.len(), MAX_POP_PED_BATCH);
        assert_eq!(entities[0].pos, [0.0; 3]);
        assert_eq!(entities[0].veh_net_id, 99);

        // Worst-case full keyframe PopVehBatch (768 vehicles with model + look_hash).
        let vehs: Vec<PopVehState> = (1..=MAX_POP_VEHS as u16)
            .map(|id| PopVehState {
                net_id: id,
                entity_gen: (id % 300) + 1,
                kind: PopVehKind::MissionLocked,
                veh_kind: VehicleKind::Ground,
                priority_tier: (id % 4) as u8,
                pop_type: 5,
                model_hash: 0x3d45_e1e6_9ec0_9232,
                look_hash: 0xdead_0000 + u32::from(id),
                pos: [200.0 + f32::from(id) * 2.0, 10.0, 5.0],
                vel: [12.0, 0.5, 0.0],
                rot: [0.01, -0.02, 2.1],
                steer_i8: -55,
                flags: vflag::SIRENS | vflag::BRAKE_LIGHTS | vflag::ENGINE_ON | vflag::ON_WHEELS | vflag::MISSION_LOCKED,
            })
            .collect();
        let veh_batches = pop_veh_batches(7, 2, -4, 77, &vehs);
        let mut decoded_vehs = 0usize;
        for (i, msg) in veh_batches.iter().enumerate() {
            let pkt = seal_unreliable(&key, 1, 99, 600 + i as u32, msg);
            assert!(pkt.len() <= MAX_POP_DATAGRAM_BYTES, "PopVehBatch {i} sealed {} B > {MAX_POP_DATAGRAM_BYTES} B", pkt.len());
            let Packet::Unreliable(UnreliableMsg::PopVehBatch { entities, .. }) = open_packet(&key, &pkt).unwrap().1 else {
                panic!();
            };
            for d in &entities {
                let src = &vehs[decoded_vehs];
                assert_eq!(d.net_id, src.net_id);
                assert_eq!(d.entity_gen, src.entity_gen);
                assert_eq!(d.pop_type, src.pop_type);
                assert_eq!(d.look_hash, src.look_hash);
                assert_eq!(d.model_hash, src.model_hash);
                assert!((d.rot[2] - src.rot[2]).abs() <= 0.002);
                decoded_vehs += 1;
            }
        }
        assert_eq!(decoded_vehs, MAX_POP_VEHS);

        // Full-pool fragmented PopPresenceManifest: 640 peds -> 3 chunks, 768 vehicles -> 4 chunks, all <= 1050 B.
        let ped_entries: Vec<(u16, u16)> = (1..=MAX_POP_PEDS as u16).map(|id| (id, (id % 50) + 1)).collect();
        let veh_entries: Vec<(u16, u16)> = (1..=MAX_POP_VEHS as u16).map(|id| (id, (id % 70) + 1)).collect();
        let ped_m = pop_presence_manifest_chunks(11, 5, false, &ped_entries);
        let veh_m = pop_presence_manifest_chunks(11, 6, true, &veh_entries);
        assert_eq!(ped_m.len(), 3);
        assert_eq!(veh_m.len(), 4);
        let mut asm_v = ManifestAssembler::new();
        for (i, m) in veh_m.iter().enumerate() {
            let pkt = seal_unreliable(&key, 1, 99, 900 + i as u32, m);
            assert!(pkt.len() <= MAX_POP_DATAGRAM_BYTES, "manifest chunk {i} sealed {} B", pkt.len());
            let Packet::Unreliable(UnreliableMsg::PopPresenceManifest {
                pop_epoch,
                manifest_seq,
                is_veh,
                chunk_idx,
                chunk_count,
                total_entities,
                entries,
            }) = open_packet(&key, &pkt).unwrap().1
            else {
                panic!();
            };
            assert!(is_veh);
            assert_eq!(total_entities, MAX_POP_VEHS as u16);
            let res = asm_v.ingest(pop_epoch, manifest_seq, chunk_idx, chunk_count, &entries);
            if i + 1 == veh_m.len() {
                assert_eq!(res, ManifestIngest::Complete(veh_entries.clone()));
            } else {
                assert_eq!(res, ManifestIngest::Partial);
            }
        }

        // Chunked PopDespawn handles full 640 peds + 768 vehicles without silent truncation!
        let all_ped_ids: Vec<u16> = (1..=MAX_POP_PEDS as u16).collect();
        let all_veh_ids: Vec<u16> = (1..=MAX_POP_VEHS as u16).collect();
        let despawn_msgs = pop_despawn_chunks(11, pop_despawn_reason::SESSION_RESET, &all_ped_ids, &all_veh_ids);
        assert_eq!(despawn_msgs.len(), 6);
        let mut got_p = Vec::new();
        let mut got_v = Vec::new();
        for (i, msg) in despawn_msgs.iter().enumerate() {
            let frame = OutboundReliable { kind: msg.kind(), rel_seq: i as u32 + 1, ack: 0, ack_bits: 0, payload: encode_reliable_payload(msg) };
            let pkt = seal_reliable(&key, 0, 99, 1200 + i as u32, &frame);
            assert!(pkt.len() <= MAX_POP_DATAGRAM_BYTES);
            let Packet::Reliable { msg: ReliableMsg::PopDespawn { pop_epoch, reason, peds, vehicles }, .. } = open_packet(&key, &pkt).unwrap().1 else {
                panic!();
            };
            assert_eq!(pop_epoch, 11);
            assert_eq!(reason, pop_despawn_reason::SESSION_RESET);
            got_p.extend(peds);
            got_v.extend(vehicles);
        }
        assert_eq!(got_p, all_ped_ids);
        assert_eq!(got_v, all_veh_ids);

        // All reliable Phase 4 / Beta.3 messages roundtrip strictly under MAX_DATAGRAM.
        let rels = [
            ReliableMsg::ZoneAssignment { cell_x: -12, cell_y: 34, owner_id: 2, profile: PopProfile::Full, solo: false, pop_epoch: 9 },
            ReliableMsg::PopDespawn { pop_epoch: 9, reason: pop_despawn_reason::PROMOTED_SHARED, peds: vec![1, 2, 3, 4], vehicles: vec![10, 11] },
            ReliableMsg::PopEntityImpact { is_vehicle: false, net_id: 7, damage: 45, weapon: 0x1b06_d571, bone: 21030, at: [10.0, 20.0, 30.0] },
            ReliableMsg::ActivityCmd { action: activity::ACTION_START, kind: activity::KIND_WANTED_ESCAPE, param: 3 },
            ReliableMsg::ActivityStatus {
                state: 3,
                kind: activity::KIND_CHECKPOINT_RUN,
                progress_pct: 66,
                timer_sec: 42,
                score: 1250,
                target_pos: [300.0, -150.0, 12.0],
                label: "Checkpoint 2/3: North Plaza".into(),
            },
            ReliableMsg::ClientHealthReport {
                ped_pool_pct: 48,
                veh_pool_pct: 32,
                alloc_frag_pct: 19,
                fps_ok: true,
                script_veh_used: 72,
                script_veh_cap: 100,
                pending_veh_used: 14,
                ped_pool_used: 310,
            },
            ReliableMsg::PopTelemetryReport(PopTelemetrySummary {
                pop_epoch: 9,
                role: 2,
                peds_detected: 410,
                peds_eligible: 380,
                peds_registered: 380,
                peds_materialized: 320,
                vehs_detected: 290,
                vehs_eligible: 260,
                vehs_registered: 260,
                vehs_materialized: 78,
                police_detected: 12,
                police_synced: 12,
                overflow_peds: 0,
                overflow_vehs: 0,
                defer_script_veh_headroom: 182,
                defer_ped_pool_watermark: 60,
                defer_pending_veh_guard: 0,
                defer_model_budget_busy: 2,
                defer_waiting_parent_veh: 14,
                defer_other: 0,
            }),
        ];
        for (i, msg) in rels.iter().enumerate() {
            let frame = OutboundReliable { kind: msg.kind(), rel_seq: i as u32 + 1, ack: 0, ack_bits: 0, payload: encode_reliable_payload(msg) };
            let pkt = seal_reliable(&key, 1, 99, 1300 + i as u32, &frame);
            assert!(pkt.len() <= MAX_DATAGRAM, "Phase 4/Beta.3 reliable {} B > {MAX_DATAGRAM}", pkt.len());
            assert_eq!(
                open_packet(&key, &pkt).unwrap().1,
                Packet::Reliable { rel_seq: frame.rel_seq, ack: 0, ack_bits: 0, msg: msg.clone() }
            );
        }

        assert_eq!(PopProfile::default(), PopProfile::Full);
        assert_eq!(PopProfile::parse("off"), Some(PopProfile::Off));
        assert_eq!(PopProfile::parse("light"), Some(PopProfile::Light));
        assert_eq!(PopProfile::parse("medium"), Some(PopProfile::Medium));
        assert_eq!(PopProfile::parse("heavy"), Some(PopProfile::Heavy));
        assert_eq!(PopProfile::parse("full"), Some(PopProfile::Full));
        assert_eq!(PopProfile::parse("4"), Some(PopProfile::Full));
        assert_eq!(PopProfile::parse("all"), Some(PopProfile::Full));
        assert_eq!(PopProfile::Light.caps(), (6, 12));
        assert_eq!(PopProfile::Medium.caps(), (12, 24));
        assert_eq!(PopProfile::Heavy.caps(), (20, 36));
        assert_eq!(PopProfile::Full.caps(), (MAX_POP_VEHS, MAX_POP_PEDS));
    }

    #[test]
    fn task_signature_roundtrips_and_costs_nothing_when_empty() {
        let key = Key::from_secret("v2-test-secret");
        let base = PlayerState { player_id: 1, seq: 3, time_ms: 500, health: 100, max_health: 100, ..PlayerState::default() };
        let plain = encode_unreliable(&UnreliableMsg::PlayerState(base));
        let sig = TaskSig::from_ids([0x010, 0x089, 0x010, 0x7ff, 0x08b]);
        assert_eq!(sig.as_slice(), &[0x010, 0x089, 0x08b], "distinct, valid, in order");
        // No move_sub: a zero lead byte + count + ids.
        let tasks_only = PlayerState { tasks: sig, ..base };
        assert_eq!(encode_unreliable(&UnreliableMsg::PlayerState(tasks_only)).len(), plain.len() + 2 + 6);
        // With move_sub and a clipset hash, the signature follows them.
        let both = PlayerState { move_sub: mflag::LADDER | mflag::CLIPSET, scenario_hash: 0xabcd_0001, tasks: sig, ..base };
        let capped = PlayerState { tasks: TaskSig::from_ids(0..40), ..base };
        assert_eq!(capped.tasks.as_slice().len(), MAX_TASK_SIG);
        for (i, st) in [tasks_only, both, capped, base].into_iter().enumerate() {
            let pkt = seal_unreliable(&key, 1, 77, i as u32 + 1, &UnreliableMsg::PlayerState(st));
            assert_eq!(open_packet(&key, &pkt).unwrap().1, Packet::Unreliable(UnreliableMsg::PlayerState(st)));
        }
        // A bare zero move_sub byte with nothing after it is still refused.
        let mut bad = plain.clone();
        bad.push(0);
        assert!(decode_packet(kind::PLAYER_STATE, &bad).is_err());
        // A zero-length or invalid-id signature is refused.
        let mut empty_sig = plain.clone();
        empty_sig.extend_from_slice(&[0, 0]);
        assert!(decode_packet(kind::PLAYER_STATE, &empty_sig).is_err());
        let mut bad_id = plain;
        bad_id.extend_from_slice(&[0, 1, 0xff, 0x07]);
        assert!(decode_packet(kind::PLAYER_STATE, &bad_id).is_err());
    }

    #[test]
    fn climbing_and_scenario_flags_roundtrip_and_cost_no_bytes_unless_a_scenario_runs() {
        let key = Key::from_secret("v2-test-secret");
        assert_eq!(pflag::CLIMBING, 1 << 14);
        assert_eq!(pflag::SCENARIO, 1 << 15);
        assert_eq!(pflag::KNOWN, 0xffff, "every flag bit is now known");
        assert_eq!(pflag::KNOWN & pflag::CLIMBING, pflag::CLIMBING);
        assert_eq!(pflag::KNOWN & pflag::SCENARIO, pflag::SCENARIO);
        let base = PlayerState { player_id: 2, seq: 5, time_ms: 1_000, pos: [10.0, 20.0, 3.0], health: 200, max_health: 200, ..PlayerState::default() };
        let plain = encode_unreliable(&UnreliableMsg::PlayerState(base));
        // CLIMBING is a bare flag: zero extra bytes on the wire.
        let climbing = PlayerState { flags: pflag::CLIMBING, ..base };
        assert_eq!(encode_unreliable(&UnreliableMsg::PlayerState(climbing)).len(), plain.len());
        // A scenario hash set WITHOUT the SCENARIO flag is never sent (zero bytes) and reads back as 0.
        let stray = PlayerState { scenario_hash: 0xdead_beef, ..base };
        let stray_bytes = encode_unreliable(&UnreliableMsg::PlayerState(stray));
        assert_eq!(stray_bytes, plain, "no SCENARIO flag: the hash never reaches the wire");
        // SCENARIO adds exactly the 4-byte hash.
        let smoking = PlayerState { flags: pflag::SCENARIO | pflag::CLIMBING, scenario_hash: 0x1234_5678, ..base };
        assert_eq!(encode_unreliable(&UnreliableMsg::PlayerState(smoking)).len(), plain.len() + 4);
        let world_point = PlayerState { flags: pflag::SCENARIO, scenario_hash: 0, ..base };
        for (i, st) in [climbing, smoking, world_point].into_iter().enumerate() {
            let pkt = seal_unreliable(&key, 1, 77, i as u32 + 1, &UnreliableMsg::PlayerState(st));
            assert_eq!(open_packet(&key, &pkt).unwrap().1, Packet::Unreliable(UnreliableMsg::PlayerState(st)));
        }
        let pkt = seal_unreliable(&key, 1, 77, 9, &UnreliableMsg::PlayerState(stray));
        let Packet::Unreliable(UnreliableMsg::PlayerState(back)) = open_packet(&key, &pkt).unwrap().1 else { panic!("player state") };
        assert_eq!(back.scenario_hash, 0, "decoded as 0 without the flag");
        // Aim, deck and scenario fields all coexist in one state under the MTU.
        let all = PlayerState {
            flags: pflag::AIM | pflag::ON_DECK | pflag::SCENARIO | pflag::CLIMBING,
            aim_at: [1.0, 2.0, 3.0],
            vehicle_net_id: 4,
            seat: DECK_SEAT,
            deck_offset: [0.5, -1.0, 1.2],
            scenario_hash: 0xabcd_ef01,
            ..base
        };
        let pkt = seal_unreliable(&key, 1, 77, 10, &UnreliableMsg::PlayerState(all));
        assert!(pkt.len() <= MAX_DATAGRAM);
        assert_eq!(open_packet(&key, &pkt).unwrap().1, Packet::Unreliable(UnreliableMsg::PlayerState(all)));
    }

    #[test]
    fn a_melee_action_hash_rides_the_scenario_field_only_while_swinging() {
        let key = Key::from_secret("v2-test-secret");
        assert_eq!(pflag::HASH_CARRIERS, pflag::SCENARIO | pflag::MELEE);
        let base = PlayerState { player_id: 3, seq: 9, time_ms: 2_000, pos: [1.0, 2.0, 3.0], health: 200, max_health: 200, ..PlayerState::default() };
        let plain = encode_unreliable(&UnreliableMsg::PlayerState(base));
        // Neither flag: a stray hash costs zero bytes and decodes as 0.
        let stray = PlayerState { flags: pflag::SPRINT, scenario_hash: 0x820c_f16f, ..base };
        let stray_plain = encode_unreliable(&UnreliableMsg::PlayerState(PlayerState { scenario_hash: 0, ..stray }));
        assert_eq!(encode_unreliable(&UnreliableMsg::PlayerState(stray)), stray_plain);
        assert_eq!(stray_plain.len(), plain.len());
        let pkt = seal_unreliable(&key, 1, 77, 1, &UnreliableMsg::PlayerState(stray));
        let Packet::Unreliable(UnreliableMsg::PlayerState(back)) = open_packet(&key, &pkt).unwrap().1 else { panic!("player state") };
        assert_eq!(back.scenario_hash, 0);
        // MELEE carries the action hash in the same 4 bytes SCENARIO uses.
        let swing = PlayerState { flags: pflag::MELEE, scenario_hash: 0x820c_f16f, ..base };
        let smoke = PlayerState { flags: pflag::SCENARIO, scenario_hash: 0xe6b7_7638, ..base };
        for (i, st) in [swing, smoke].into_iter().enumerate() {
            assert_eq!(encode_unreliable(&UnreliableMsg::PlayerState(st)).len(), plain.len() + 4);
            let pkt = seal_unreliable(&key, 1, 77, i as u32 + 2, &UnreliableMsg::PlayerState(st));
            assert_eq!(open_packet(&key, &pkt).unwrap().1, Packet::Unreliable(UnreliableMsg::PlayerState(st)));
        }
        // A swing whose action hash was not read still roundtrips (0 = receiver's default).
        let unknown = PlayerState { flags: pflag::MELEE, scenario_hash: 0, ..base };
        let pkt = seal_unreliable(&key, 1, 77, 4, &UnreliableMsg::PlayerState(unknown));
        assert_eq!(open_packet(&key, &pkt).unwrap().1, Packet::Unreliable(UnreliableMsg::PlayerState(unknown)));
    }

    #[test]
    fn admin_world_reliable_message_roundtrips_all_combinations() {
        let cases = [
            ReliableMsg::AdminWorld { clock_hour: Some(19), clock_minute: Some(30), freeze_clock: Some(true), weather_hash: Some(0x36a8_3d84), friendly_fire: Some(false) },
            ReliableMsg::AdminWorld { clock_hour: Some(6), clock_minute: None, freeze_clock: Some(false), weather_hash: None, friendly_fire: Some(true) },
            ReliableMsg::AdminWorld { clock_hour: None, clock_minute: None, freeze_clock: None, weather_hash: Some(joaat("RAIN")), friendly_fire: None },
        ];
        for msg in cases {
            let payload = encode_reliable_payload(&msg);
            assert_eq!(decode_reliable_payload(msg.kind(), &payload), Ok(msg));
        }
        // Invalid hour (>= 24) or invalid mask bits are rejected cleanly.
        assert_eq!(decode_reliable_payload(kind::ADMIN_WORLD, &[0x01, 24]), Err(DecodeError::InvalidValue));
        assert_eq!(decode_reliable_payload(kind::ADMIN_WORLD, &[0x80]), Err(DecodeError::InvalidValue));
    }

    #[test]
    fn vehicle_throttle_flags_pack_unpack_and_roundtrip_on_wire() {
        assert_eq!(vflag::pack_throttle(0.0), 0);
        assert_eq!(vflag::pack_throttle(0.05), 0);
        assert_eq!(vflag::pack_throttle(f32::NAN), 0);
        assert!((vflag::unpack_throttle(vflag::pack_throttle(0.35)) - (1.0 / 3.0)).abs() < 1e-5);
        assert!((vflag::unpack_throttle(vflag::pack_throttle(0.68)) - (2.0 / 3.0)).abs() < 1e-5);
        assert!((vflag::unpack_throttle(vflag::pack_throttle(1.0)) - 1.0).abs() < 1e-5);
        assert!((vflag::unpack_throttle(vflag::pack_throttle(-0.70)) + (2.0 / 3.0)).abs() < 1e-5);
        assert!((vflag::unpack_throttle(vflag::pack_throttle(-1.0)) + 1.0).abs() < 1e-5);

        let key = Key::from_secret("v2-throttle-test");
        let st = VehicleState {
            net_id: 7,
            owner_id: 2,
            seq: 11,
            time_ms: 4_000,
            pos: [10.0, 20.0, 3.0],
            vel: [0.0, 12.0, 0.0],
            rot: [0.0, 0.0, 0.5],
            flags: vflag::ENGINE_ON | vflag::ON_WHEELS | vflag::pack_throttle(-0.95),
            steer_i8: -32,
            yaw_rate_mrad: 150,
        };
        let pkt = seal_unreliable(&key, 2, 99, 1, &UnreliableMsg::VehicleState(st));
        assert_eq!(open_packet(&key, &pkt).unwrap().1, Packet::Unreliable(UnreliableMsg::VehicleState(st)));
    }

    #[test]
    fn move_sub_omitted_when_zero_and_roundtrips_when_set() {
        let key = Key::from_secret("v2-movesub-test");
        let base = PlayerState {
            player_id: 2,
            seq: 15,
            time_ms: 3_000,
            pos: [12.0, 34.0, 5.0],
            health: 200,
            max_health: 200,
            ..PlayerState::default()
        };
        let plain = encode_unreliable(&UnreliableMsg::PlayerState(base));
        for bits in [
            mflag::LADDER,
            mflag::UNDERWATER | mflag::DIVING,
            mflag::IN_COVER,
            mflag::VAULTING,
            mflag::ACTION_MODE,
            mflag::KNOWN & !mflag::CLIPSET,
        ] {
            let st = PlayerState { flags: pflag::CLIMBING | pflag::SWIMMING, move_sub: bits, ..base };
            let raw = encode_unreliable(&UnreliableMsg::PlayerState(st));
            assert_eq!(raw.len(), plain.len() + 1);
            let pkt = seal_unreliable(&key, 2, 42, u32::from(bits), &UnreliableMsg::PlayerState(st));
            assert_eq!(open_packet(&key, &pkt).unwrap().1, Packet::Unreliable(UnreliableMsg::PlayerState(st)));
        }
        // Movement clipset hash rides after `move_sub` when `mflag::CLIPSET` is set without `HASH_CARRIERS`.
        let crouch_clip = PlayerState {
            flags: pflag::CROUCH,
            move_sub: mflag::CLIPSET,
            scenario_hash: 0x3b12_9f04,
            ..base
        };
        let raw_clip = encode_unreliable(&UnreliableMsg::PlayerState(crouch_clip));
        assert_eq!(raw_clip.len(), plain.len() + 5);
        let pkt_clip = seal_unreliable(&key, 2, 42, 99, &UnreliableMsg::PlayerState(crouch_clip));
        assert_eq!(open_packet(&key, &pkt_clip).unwrap().1, Packet::Unreliable(UnreliableMsg::PlayerState(crouch_clip)));
        assert!(carries_hash(pflag::CROUCH, mflag::CLIPSET));
        assert!(!carries_hash(pflag::CROUCH, 0));
        // Reject explicit 0 trailing byte; bit 7 (`WIRE_HAS_ANIM`) without task/anim payload is Truncated.
        let mut bad_zero = plain.clone();
        bad_zero.push(0);
        assert_eq!(decode_packet(kind::PLAYER_STATE, &bad_zero), Err(DecodeError::InvalidValue));
        let mut trunc_anim = plain.clone();
        trunc_anim.push(WIRE_HAS_ANIM);
        assert_eq!(decode_packet(kind::PLAYER_STATE, &trunc_anim), Err(DecodeError::Truncated));
        let mut bad_trailing = plain;
        // A byte after `move_sub` now starts a task signature; garbage after a full one is trailing.
        bad_trailing.extend_from_slice(&[mflag::IN_COVER, 1, 0x89, 0x00, 0x01]);
        assert_eq!(decode_packet(kind::PLAYER_STATE, &bad_trailing), Err(DecodeError::Trailing));
    }

    #[test]
    fn ped_pose_roundtrips_max_bones_under_mtu() {
        let key = Key::from_secret("pose-test");
        let bones: Vec<PackedBone> = (0..MAX_POSE_BONES)
            .map(|i| PackedBone {
                bone_id: 1000 + i as u32,
                quat: pose::pack_quat([0.1, -0.2, 0.3, 0.9]),
            })
            .collect();
        let st = PedPoseState {
            entity_kind: PoseEntityKind::Player,
            net_id: 2,
            seq: 99,
            time_ms: 12_345,
            root_bone_id: 0,
            root_delta_mm: [0, 0, -12],
            pelvis_bone_id: 11816,
            pelvis_delta_mm: [5, -10, -360],
            bones,
        };
        let pkt = seal_unreliable(&key, 2, 7, 99, &UnreliableMsg::PedPose(st.clone()));
        assert!(pkt.len() <= MAX_DATAGRAM, "sealed pose packet {} > MTU", pkt.len());
        assert_eq!(open_packet(&key, &pkt).unwrap().1, Packet::Unreliable(UnreliableMsg::PedPose(st)));
    }

    #[test]
    fn murmur3_model_key_matches_verified_secondary_protagonist() {
        assert_eq!(model_key("player_story000_00"), SECONDARY_MODEL_KEY);
        assert_eq!(model_key("  PLAYER_STORY000_00  "), SECONDARY_MODEL_KEY);
        assert_eq!(model_key(""), 0);
        assert_eq!(parse_model_key("player_story000_00"), Some(SECONDARY_MODEL_KEY));
        assert_eq!(parse_model_key("0x6b13b6b43f959856"), Some(SECONDARY_MODEL_KEY));
        assert_eq!(parse_model_key("0x6b13_b6b4_3f95_9856"), Some(SECONDARY_MODEL_KEY));
        assert_eq!(parse_model_key("6b13b6b43f959856"), Some(SECONDARY_MODEL_KEY));
        assert_eq!(parse_model_key("0x0"), None);
        assert_eq!(parse_model_key("0xnot_hex"), None);
        assert_eq!(parse_model_key("   "), None);
    }

    #[test]
    fn story_reliable_messages_roundtrip_and_reject_malformed_payloads() {
        let key = Key::from_secret("v26-story-secret");
        let cmds = [
            StoryCmd {
                action: StoryAction::ConfirmRetry,
                session_id: 7,
                mission_seq: 1,
                attempt_seq: 1,
                expected_revision: 3,
                cmd_seq: 1,
                objective_pos: None,
            },
            StoryCmd {
                action: StoryAction::ConfirmAbandon,
                session_id: 7,
                mission_seq: 1,
                attempt_seq: 2,
                expected_revision: 4,
                cmd_seq: 2,
                objective_pos: None,
            },
            StoryCmd {
                action: StoryAction::ConfirmComplete,
                session_id: 7,
                mission_seq: 2,
                attempt_seq: 1,
                expected_revision: u32::MAX,
                cmd_seq: u32::MAX,
                objective_pos: None,
            },
            StoryCmd {
                action: StoryAction::SetObjective,
                session_id: u32::MAX,
                mission_seq: 2,
                attempt_seq: 1,
                expected_revision: 6,
                cmd_seq: 4,
                objective_pos: Some([120.5, -340.25, 18.0]),
            },
            StoryCmd {
                action: StoryAction::ClearObjective,
                session_id: 7,
                mission_seq: 2,
                attempt_seq: 1,
                expected_revision: 7,
                cmd_seq: 5,
                objective_pos: None,
            },
        ];
        for (i, cmd) in cmds.into_iter().enumerate() {
            let msg = ReliableMsg::StoryCmd(cmd);
            let payload = encode_reliable_payload(&msg);
            assert_eq!(decode_reliable_payload(kind::STORY_CMD, &payload), Ok(msg.clone()));
            let frame = OutboundReliable { kind: msg.kind(), rel_seq: i as u32 + 1, ack: 0, ack_bits: 0, payload };
            let sealed = seal_reliable(&key, 1, 99, i as u32 + 1, &frame);
            assert!(sealed.len() <= MAX_DATAGRAM);
            assert_eq!(
                open_packet(&key, &sealed).unwrap().1,
                Packet::Reliable { rel_seq: i as u32 + 1, ack: 0, ack_bits: 0, msg }
            );
        }

        let states = [
            StoryState::idle(1),
            StoryState {
                host_id: 1,
                phase: StoryPhase::Active,
                last_outcome: StoryOutcome::None,
                flags: story_flag::HOST_CONNECTED,
                session_id: 3,
                mission_seq: 1,
                attempt_seq: 2,
                revision: 5,
                last_outcome_mission_seq: 0,
                last_outcome_attempt_seq: 0,
                objective_pos: Some([50.0, 60.0, 7.0]),
            },
            StoryState {
                host_id: 1,
                phase: StoryPhase::PendingOutcome,
                last_outcome: StoryOutcome::None,
                flags: story_flag::HOST_CONNECTED | story_flag::RETRY_ARMED,
                session_id: 3,
                mission_seq: 1,
                attempt_seq: 3,
                revision: 6,
                last_outcome_mission_seq: 0,
                last_outcome_attempt_seq: 0,
                objective_pos: None,
            },
            StoryState {
                host_id: 1,
                phase: StoryPhase::Idle,
                last_outcome: StoryOutcome::Completed,
                flags: story_flag::HOST_CONNECTED,
                session_id: 3,
                mission_seq: 0,
                attempt_seq: 0,
                revision: 7,
                last_outcome_mission_seq: 1,
                last_outcome_attempt_seq: 3,
                objective_pos: None,
            },
        ];
        for (i, st) in states.into_iter().enumerate() {
            let msg = ReliableMsg::StoryState(st);
            let payload = encode_reliable_payload(&msg);
            assert_eq!(decode_reliable_payload(kind::STORY_STATE, &payload), Ok(msg.clone()));
            let frame = OutboundReliable { kind: msg.kind(), rel_seq: i as u32 + 10, ack: 0, ack_bits: 0, payload };
            let sealed = seal_reliable(&key, 0, 77, i as u32 + 10, &frame);
            assert!(sealed.len() <= MAX_DATAGRAM);
            assert_eq!(
                open_packet(&key, &sealed).unwrap().1,
                Packet::Reliable { rel_seq: i as u32 + 10, ack: 0, ack_bits: 0, msg }
            );
        }

        // Invalid action / zero ids (session, mission, attempt, expected_revision, cmd_seq) / out-of-bounds coords are rejected.
        let valid_cmd = StoryCmd {
            action: StoryAction::ConfirmRetry,
            session_id: 1,
            mission_seq: 1,
            attempt_seq: 1,
            expected_revision: 2,
            cmd_seq: 1,
            objective_pos: None,
        };
        for bad in [
            StoryCmd { session_id: 0, ..valid_cmd },
            StoryCmd { mission_seq: 0, ..valid_cmd },
            StoryCmd { attempt_seq: 0, ..valid_cmd },
            StoryCmd { expected_revision: 0, ..valid_cmd },
            StoryCmd { cmd_seq: 0, ..valid_cmd },
            StoryCmd { action: StoryAction::SetObjective, objective_pos: Some([MAX_COORD + 1.0, 0.0, 0.0]), ..valid_cmd },
        ] {
            let raw = encode_reliable_payload(&ReliableMsg::StoryCmd(bad));
            assert_eq!(decode_reliable_payload(kind::STORY_CMD, &raw), Err(DecodeError::InvalidValue));
        }
        let mut bad_action = encode_reliable_payload(&ReliableMsg::StoryCmd(valid_cmd));
        bad_action[0] = 0;
        assert_eq!(decode_reliable_payload(kind::STORY_CMD, &bad_action), Err(DecodeError::InvalidValue));

        // Invalid state combinations (zero revision, objective while Idle, RETRY_ARMED while Active, unknown flags, host_id/flag mismatch).
        let bad_states = [
            StoryState {
                revision: 0,
                ..StoryState::idle(1)
            },
            StoryState {
                objective_pos: Some([1.0, 2.0, 3.0]),
                ..StoryState::idle(1)
            },
            StoryState {
                host_id: 1,
                phase: StoryPhase::Active,
                last_outcome: StoryOutcome::None,
                flags: story_flag::HOST_CONNECTED | story_flag::RETRY_ARMED,
                session_id: 1,
                mission_seq: 1,
                attempt_seq: 1,
                revision: 1,
                last_outcome_mission_seq: 0,
                last_outcome_attempt_seq: 0,
                objective_pos: None,
            },
            StoryState {
                host_id: 1,
                phase: StoryPhase::Idle,
                last_outcome: StoryOutcome::None,
                flags: 0,
                session_id: 1,
                mission_seq: 0,
                attempt_seq: 0,
                revision: 1,
                last_outcome_mission_seq: 0,
                last_outcome_attempt_seq: 0,
                objective_pos: None,
            },
            StoryState {
                host_id: 1,
                phase: StoryPhase::Idle,
                last_outcome: StoryOutcome::Completed,
                flags: story_flag::HOST_CONNECTED,
                session_id: 1,
                mission_seq: 0,
                attempt_seq: 0,
                revision: 1,
                last_outcome_mission_seq: 0,
                last_outcome_attempt_seq: 0,
                objective_pos: None,
            },
        ];
        for bad in bad_states {
            let raw = encode_reliable_payload(&ReliableMsg::StoryState(bad));
            assert_eq!(decode_reliable_payload(kind::STORY_STATE, &raw), Err(DecodeError::InvalidValue));
        }
        // Unknown flag bits directly on wire must also be rejected.
        let mut raw_flag = encode_reliable_payload(&ReliableMsg::StoryState(StoryState::idle(1)));
        raw_flag[3] = 0x80;
        assert_eq!(decode_reliable_payload(kind::STORY_STATE, &raw_flag), Err(DecodeError::InvalidValue));
    }

    #[test]
    fn wire_v30_preserves_beta2_anim_beta4_visuals_animal_flag_and_rejects_v29() {
        let key = Key::from_secret("anim-v30");
        assert_eq!(VERSION, 30);

        // 1. Empty anim adds zero wire overhead (Fallback A).
        let base_ps = PlayerState { player_id: 1, seq: 10, time_ms: 500, ..PlayerState::default() };
        let empty_raw = encode_unreliable(&UnreliableMsg::PlayerState(base_ps));
        let sealed_empty = seal_unreliable(&key, 1, 10, 1, &UnreliableMsg::PlayerState(base_ps));
        assert_eq!(open_packet(&key, &sealed_empty).unwrap().1, Packet::Unreliable(UnreliableMsg::PlayerState(base_ps)));

        // Legacy version 28 and 29 packet headers must be rejected cleanly with OpenError::Version.
        for legacy in [28u8, 29u8] {
            let mut old_pkt = sealed_empty.clone();
            old_pkt[1] = legacy;
            assert_eq!(open_packet(&key, &old_pkt), Err(PacketError::Open(OpenError::Version(legacy))));
        }

        // Animal `pop_pflag::NON_HUMAN` bit (1 << 8) roundtrips cleanly inside PopPedBatch.
        let animal_batch = UnreliableMsg::PopPedBatch {
            pop_epoch: 1,
            cell_x: 0,
            cell_y: 0,
            seq: 1,
            entities: vec![PopPedState {
                net_id: 42,
                entity_gen: 1,
                kind: PopPedKind::Ambient,
                model_hash: 0x0a11_a111,
                pos: [10.0, 20.0, 3.0],
                flags: pop_pflag::NON_HUMAN,
                ..PopPedState::default()
            }],
        };
        let sealed_animal = seal_unreliable(&key, 0, 1, 2, &animal_batch);
        assert_eq!(open_packet(&key, &sealed_animal).unwrap().1, Packet::Unreliable(animal_batch));

        // 1b. All Wire v29 vehicle visual flags roundtrip losslessly on both shared & population vehicles
        //     and survive VehicleTrack interpolation without masking out high bits.
        let visual_flags = vflag::ENGINE_ON
            | vflag::ON_WHEELS
            | vflag::BURNOUT
            | vflag::LIGHTS_ON
            | vflag::HIGH_BEAMS
            | vflag::INDICATOR_LEFT
            | vflag::INDICATOR_RIGHT
            | vflag::HORN;
        let vs = VehicleState {
            net_id: 4,
            owner_id: 1,
            seq: 12,
            time_ms: 1_500,
            pos: [10.0, 20.0, 3.0],
            vel: [12.0, 0.0, 0.0],
            rot: [0.0, 0.0, 1.2],
            steer_i8: -45,
            yaw_rate_mrad: 250,
            flags: visual_flags,
        };
        let sealed_vs = seal_unreliable(&key, 1, 10, 4, &UnreliableMsg::VehicleState(vs));
        let Packet::Unreliable(UnreliableMsg::VehicleState(decoded_vs)) = open_packet(&key, &sealed_vs).unwrap().1 else {
            panic!("expected VehicleState");
        };
        assert_eq!(decoded_vs.flags, visual_flags);

        let mut track = interp::VehicleTrack::default();
        track.push(decoded_vs, 1_500.0);
        let (sampled, _) = track.sample(1_550.0).expect("sampled vehicle");
        assert_eq!(sampled.flags, visual_flags);

        let pop_veh = PopVehState {
            net_id: 9,
            entity_gen: 2,
            kind: PopVehKind::Police,
            veh_kind: VehicleKind::Ground,
            model_hash: 0x1122_3344_5566_7788,
            pos: [15.0, 25.0, 3.0],
            vel: [8.0, 0.0, 0.0],
            rot: [0.0, 0.0, 0.5],
            steer_i8: 25,
            flags: visual_flags | vflag::SIRENS | vflag::POLICE_UNIT,
            ..PopVehState::default()
        };
        let pop_msg = UnreliableMsg::PopVehBatch { pop_epoch: 1, cell_x: 0, cell_y: 0, seq: 1, entities: vec![pop_veh] };
        let sealed_pop = seal_unreliable(&key, 1, 10, 5, &pop_msg);
        let Packet::Unreliable(UnreliableMsg::PopVehBatch { entities, .. }) = open_packet(&key, &sealed_pop).unwrap().1 else {
            panic!("expected PopVehBatch");
        };
        assert_eq!(entities[0].flags, visual_flags | vflag::SIRENS | vflag::POLICE_UNIT);

        // 2. Worst-case 4 active layers + 4 recent edges + 12 tasks + all optional fields stays <= 245 B (<< 1100 B MTU).
        let rec = |layer, kind, id, phase, elapsed, hash| anim::ActionRecord {
            layer,
            kind,
            instance_id: id,
            phase,
            elapsed_ms: elapsed,
            param_hash: hash,
            flags: if hash != 0 { anim::anim_flag::HAS_PARAM } else { 0 },
        };
        let worst_snap = anim::AnimLayerSnapshot {
            epoch: 0x0102_0304,
            flags: anim::snap_flag::PAUSED,
            active: [
                Some(rec(anim::AnimLayer::BaseLocomotion, anim::ActionKind::Move, 1, anim::ActionPhase::Active, 120, 0)),
                Some(rec(anim::AnimLayer::StanceModifier, anim::ActionKind::Clipset, 2, anim::ActionPhase::Active, 900, 0x1122_3344)),
                Some(rec(anim::AnimLayer::UpperBodyAction, anim::ActionKind::Reload, 3, anim::ActionPhase::Active, 450, 0x362c_337e)),
                Some(rec(anim::AnimLayer::FullBodyAction, anim::ActionKind::MeleeSwing, 4, anim::ActionPhase::Active, 220, 0x1368_4847)),
            ],
            recent_edges: vec![
                rec(anim::AnimLayer::FullBodyAction, anim::ActionKind::MeleeSwing, 3, anim::ActionPhase::Ending, 300, 0x1368_4847),
                rec(anim::AnimLayer::UpperBodyAction, anim::ActionKind::FireBurst, 9, anim::ActionPhase::Ending, 50, 0x362c_337e),
                rec(anim::AnimLayer::FullBodyAction, anim::ActionKind::Scenario, 2, anim::ActionPhase::Cancelled, 1200, 0x9988_7766),
                rec(anim::AnimLayer::StanceModifier, anim::ActionKind::Clipset, 1, anim::ActionPhase::Ending, 600, 0x5566_7788),
            ],
        };
        let wire_anim = anim::AnimWireSnapshot::from_snapshot(&worst_snap);
        let worst_ps = PlayerState {
            player_id: 2,
            seq: 99,
            time_ms: 12_345,
            pos: [100.0, 200.0, 30.0],
            vel: [3.0, 1.0, 0.0],
            flags: pflag::AIM | pflag::IN_VEHICLE | pflag::SCENARIO | pflag::CROUCH,
            aim_at: [120.0, 200.0, 31.0],
            vehicle_net_id: 5,
            seat: DRIVER_SEAT,
            scenario_hash: 0x1368_4847,
            move_sub: mflag::IN_COVER | mflag::CLIPSET,
            tasks: TaskSig::from_ids(1..=MAX_TASK_SIG as u16),
            anim: wire_anim,
            ..PlayerState::default()
        };
        let sealed_worst = seal_unreliable(&key, 2, 10, 2, &UnreliableMsg::PlayerState(worst_ps));
        assert!(
            sealed_worst.len() <= 245 && sealed_worst.len() <= MAX_DATAGRAM,
            "worst-case sealed PlayerState ({} B) exceeded Option B budget",
            sealed_worst.len()
        );
        assert!(empty_raw.len() < sealed_worst.len());
        assert_eq!(
            open_packet(&key, &sealed_worst).unwrap().1,
            Packet::Unreliable(UnreliableMsg::PlayerState(worst_ps))
        );

        // 3. ReliableMsg::AnimSnapshot roundtrips losslessly and rejects invalid player_id == 0 / empty / trailing.
        let rel_msg = ReliableMsg::AnimSnapshot {
            player_id: 2,
            anim: wire_anim.aged_for_initial_snapshot(500),
        };
        let rel_frame = OutboundReliable {
            rel_seq: 7,
            ack: 1,
            ack_bits: 0,
            kind: rel_msg.kind(),
            payload: encode_reliable_payload(&rel_msg),
        };
        assert!(rel_frame.payload.len() <= 95);
        let sealed_rel = seal_reliable(&key, 0, 10, 3, &rel_frame);
        assert_eq!(
            open_packet(&key, &sealed_rel).unwrap().1,
            Packet::Reliable { rel_seq: 7, ack: 1, ack_bits: 0, msg: rel_msg }
        );
        assert_eq!(
            decode_reliable_payload(kind::ANIM_SNAPSHOT, &[0, 0, 0, 1, 0, 0, 0]),
            Err(DecodeError::InvalidValue)
        );
        let mut with_tail = rel_frame.payload.clone();
        with_tail.push(0xaa);
        assert_eq!(decode_reliable_payload(kind::ANIM_SNAPSHOT, &with_tail), Err(DecodeError::Trailing));
    }
}
