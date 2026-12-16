//! OneSync-style spatial cell & population authority engine for `larp-coop` v2.
//!
//! Solves open-world NPC, ambient traffic, and police replication across co-op
//! players without ever flooding a guest's entity pools:
//!
//! 1. **128 m × 128 m spatial cell grid**: each player maps to a [`CellId`] and
//!    a 3×3 neighborhood (`~150–190 m` active scope).
//! 2. **Single Population Owner per active cell**:
//!    - Disjoint / far-apart players (`> 180 m`) are marked `solo = true` and
//!      own their own cells locally -> zero cross-sync traffic, zero overhead.
//!    - Converging players (`<= 150 m` or sharing a cell) share deterministic
//!      cell ownership (incumbent / first-in-cell priority with `20 m`
//!      hysteresis and immediate health-aware migration on disconnect, pause,
//!      cutscene, low FPS, cell departure, or `> 75 %` entity pool pressure).
//! 3. **Anti-Crash Server-Paced Ramping**:
//!    - Never bursts 20+ entities into a joining or approaching guest in one
//!      tick: enforces strict per-recipient ramp budgets (`1 ped / 350 ms`,
//!      `1 vehicle / 450 ms`).
//!    - Dynamically scales down caps at `>= 60 %` pool pressure and halts all
//!      new spawns at `>= 78 %`.
//!    - Priority-ordered spawning (`Mission > Police > Combat > Driver >
//!      Traffic > CalmPed`) with guaranteed linked-occupant ordering (a
//!      vehicle is always spawned before its driver or passengers).
//!    - Delta suppression, scope-exit despawns, and MTU-safe chunking
//!      (`<= 1050 B`).

use std::collections::{BTreeMap, BTreeSet};

use coop_proto::{
    MAX_POP_BATCH_BODY_BYTES, MAX_POP_PED_BATCH, MAX_POP_PED_DATAGRAMS_PER_TICK, MAX_POP_PEDS,
    MAX_POP_VEH_BATCH, MAX_POP_VEH_DATAGRAMS_PER_TICK, MAX_POP_VEHS, PopPedKind, PopRotationScheduler,
    PopTier, PopVehKind, RotationCandidate, classify_ped_tier, classify_veh_tier, pop_despawn_reason,
    pop_pflag, vflag,
};

/// Width and height of one horizontal spatial cell (metres).
pub const CELL_SIZE_M: f32 = 128.0;
/// Half-width of a cell (metres).
const CELL_HALF_M: f32 = CELL_SIZE_M * 0.5;
/// Distance within which two players couple into shared population scope on legacy profiles (m).
pub const SHARED_SCOPE_DIST_M: f32 = 150.0;
/// Distance beyond which players decouple back to zero-overhead solo mode on legacy profiles (m).
pub const SOLO_DISJOINT_DIST_M: f32 = 180.0;
/// Distance at which an already-spawned entity despawns on a recipient on legacy profiles (m).
pub const SCOPE_EXIT_DIST_M: f32 = 190.0;
/// Distance within which two players couple into a single shared cluster under `PopProfile::Full` (m).
/// Couples early (before native road bubbles visually overlap) so Mirrors pre-stream and pre-warm
/// models from the server's warm world registry well before vehicles come into view.
pub const FULL_SHARED_SCOPE_DIST_M: f32 = 260.0;
/// Distance beyond which players decouple back to solo mode under `PopProfile::Full` (m, `60 m` hysteresis).
pub const FULL_SOLO_DISJOINT_DIST_M: f32 = 320.0;
/// Radial per-recipient network stream window (m) under `PopProfile::Full`.
/// Separate from the global server identity registry (`self.entities`), which retains 100% of
/// active eligible entities loaded by every player's engine at ANY distance (including `> 400 m`).
/// Keeping transmission bounded to proximity + forward corridor prevents saturating UDP channels
/// with invisible entities across the map.
pub const FULL_STREAM_ADMIT_M: f32 = 260.0;
/// Scope-exit despawn distance (m) for already-streamed entities on a `Full` recipient
/// (`60 m` hysteresis beyond radial stream admission, `20 m` beyond forward corridor).
pub const FULL_STREAM_EXIT_M: f32 = 320.0;
/// Minimum horizontal recipient speed (m/s) before bounded forward corridor anticipation engages.
pub const CORRIDOR_LEAD_MIN_SPEED_MPS: f32 = 4.0;
/// Lookahead horizon (s) projected along recipient velocity when driving (`<= CORRIDOR_LEAD_MAX_M`).
pub const CORRIDOR_LEAD_TIME_S: f32 = 2.0;
/// Maximum forward velocity projection (m) for corridor admission (keeps radial scope bounded).
pub const CORRIDOR_LEAD_MAX_M: f32 = 40.0;
/// Maximum raw distance (m) for forward-corridor moving/critical admission under `PopProfile::Full`
/// (reaches `+40 m` ahead of `FULL_STREAM_ADMIT_M` while staying inside `FULL_STREAM_EXIT_M`).
pub const FULL_CORRIDOR_ADMIT_MAX_M: f32 = FULL_STREAM_ADMIT_M + CORRIDOR_LEAD_MAX_M;
/// Hysteresis margin before migrating cell ownership on movement (m).
pub const OWNER_HYSTERESIS_M: f32 = 20.0;
/// Minimum dwell time (ms) a healthy cell owner holds a cell before a soft
/// proximity migration (`CloserCandidate`) can hand it off, preventing rapid
/// border ping-pong when two players roam near a cell seam.
pub const OWNER_MIN_DWELL_MS: u64 = 5_000;
/// Pool pressure threshold (%) above which a cell owner migrates away.
pub const OWNER_POOL_PRESSURE_PCT: u8 = 75;
/// Pool pressure threshold (%) at or below which a previously pool-pressured
/// player becomes eligible to own cells again (10-point hysteresis deadband
/// preventing 75%/76% ownership ping-pong).
pub const OWNER_POOL_RECOVER_PCT: u8 = 65;
/// Minimum pool-headroom advantage (%) required before an all-pressured fallback
/// migrates ownership away from an active, unpaused incumbent, preventing rapid
/// dense-city ping-pong (`81%` vs `78%`) and unnecessary ambient-world wipes.
pub const OWNER_POOL_FALLBACK_MARGIN_PCT: u8 = 10;
/// Pool pressure threshold (%) at which a recipient's target cap scales down.
pub const RECIPIENT_SCALE_POOL_PCT: u8 = 60;
/// Pool pressure threshold (%) at which new spawns to a recipient halt.
pub const RECIPIENT_HALT_POOL_PCT: u8 = 78;
/// Sentinel value when a client cannot read its pool percentage (matches `coop-ipc`).
pub const POOL_PCT_UNKNOWN: u8 = 255;

/// Minimum interval between new ped spawns sent to one recipient (ms).
pub const PED_SPAWN_INTERVAL_MS: u64 = 350;
/// Minimum interval between new vehicle spawns sent to one recipient (ms).
pub const VEH_SPAWN_INTERVAL_MS: u64 = 450;

/// Tier 1 update interval: 10 Hz (ms).
pub const TIER1_INTERVAL_MS: u64 = 100;
/// Tier 2 update interval: 3 Hz (ms).
pub const TIER2_INTERVAL_MS: u64 = 333;
/// Periodic keepalive update when an entity is stationary (ms).
/// Kept at `1_500 ms` (3 full chances inside the `4_500 ms` legacy client staleness window)
/// so losing 1–2 unreliable keepalive datagrams never expires a stationary entity on `Light`/`Medium`/`Heavy`.
pub const DELTA_KEEPALIVE_MS: u64 = 1_500;
/// Distance within which any entity promotes to Tier 1 for a recipient (m).
pub const TIER1_PROXIMITY_M: f32 = 45.0;
/// Speed above which a vehicle promotes to Tier 1 (m/s).
pub const FAST_VEHICLE_SPEED_MPS: f32 = 12.0;

/// Minimum position delta before emitting an unreliable state update (m).
pub const POS_EPSILON_M: f32 = 0.15;
/// Minimum velocity delta before emitting an update (m/s).
pub const VEL_EPSILON_MPS: f32 = 0.25;
/// Minimum heading delta before emitting an update (radians).
pub const HEADING_EPSILON_RAD: f32 = 0.04;

/// Maximum serialized chunk payload size (bytes), safely below `coop-proto`'s 1100 B MTU.
#[cfg(test)]
pub const MAX_WORLD_CHUNK_BYTES: usize = 1050;
/// Driver seat index (matches `coop_proto::DRIVER_SEAT`).
pub const DRIVER_SEAT: i8 = -1;
/// Horizontal speed (m/s) above which an ambient street vehicle is treated as active moving traffic.
pub const MOVING_TRAFFIC_SPEED_MPS: f32 = 0.4;
/// Grace window (ms) during which canonical entities survive cell ownership migration so the new
/// owner can adopt them by exact canonical ID or `(is_veh, model, <= 8 m)` with zero despawn flash.
pub const MIGRATION_ADOPTION_GRACE_MS: u64 = 2_500;
/// Maximum 3D match distance (m) for spatial handover entity adoption.
pub const MIGRATION_SPATIAL_MATCH_M: f32 = 8.0;
/// Pending vehicle watermark above which `Full` profile backs off new census admission cadence.
pub const FULL_PRESSURE_PENDING_VEH: u16 = 55;
/// Consecutive complete `PopPresenceManifest` omissions required before retiring a missing entity.
pub const MANIFEST_MISS_LIMIT: u8 = 2;
/// Minimum age (ms) after registration before an entity is eligible for manifest-absence retirement.
pub const MANIFEST_NEW_ENTITY_GRACE_MS: u64 = 2_500;

/// Canonical server-assigned identifier for a replicated world entity.
pub type WorldEntityId = u32;

/// Horizontal `128 m × 128 m` spatial cell coordinate (`(x, y)` ground plane).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CellId {
    pub cx: i32,
    pub cy: i32,
}

impl CellId {
    /// Maps a 3D world position `[x, y, z]` to its horizontal cell.
    pub fn from_pos(pos: [f32; 3]) -> CellId {
        CellId {
            cx: (pos[0] / CELL_SIZE_M).floor() as i32,
            cy: (pos[1] / CELL_SIZE_M).floor() as i32,
        }
    }

    /// World-space `[x, y]` center of this cell.
    pub fn center(self) -> [f32; 2] {
        [
            self.cx as f32 * CELL_SIZE_M + CELL_HALF_M,
            self.cy as f32 * CELL_SIZE_M + CELL_HALF_M,
        ]
    }

    /// All 9 cells in the 3×3 neighborhood centered on `self`.
    pub fn neighborhood(self) -> [CellId; 9] {
        [
            CellId { cx: self.cx - 1, cy: self.cy - 1 },
            CellId { cx: self.cx, cy: self.cy - 1 },
            CellId { cx: self.cx + 1, cy: self.cy - 1 },
            CellId { cx: self.cx - 1, cy: self.cy },
            self,
            CellId { cx: self.cx + 1, cy: self.cy },
            CellId { cx: self.cx - 1, cy: self.cy + 1 },
            CellId { cx: self.cx, cy: self.cy + 1 },
            CellId { cx: self.cx + 1, cy: self.cy + 1 },
        ]
    }

    /// Returns `true` if `other` is the same cell or one of the 8 neighbors.
    #[cfg(test)]
    pub fn is_adjacent_or_same(self, other: CellId) -> bool {
        (self.cx - other.cx).abs() <= 1 && (self.cy - other.cy).abs() <= 1
    }

    /// Distance from `[x, y]` to the cell boundary (`0.0` if inside the cell).
    pub fn distance_outside_border(self, pos: [f32; 3]) -> f32 {
        let min_x = self.cx as f32 * CELL_SIZE_M;
        let max_x = min_x + CELL_SIZE_M;
        let min_y = self.cy as f32 * CELL_SIZE_M;
        let max_y = min_y + CELL_SIZE_M;
        let dx = if pos[0] < min_x {
            min_x - pos[0]
        } else if pos[0] > max_x {
            pos[0] - max_x
        } else {
            0.0
        };
        let dy = if pos[1] < min_y {
            min_y - pos[1]
        } else if pos[1] > max_y {
            pos[1] - max_y
        } else {
            0.0
        };
        (dx * dx + dy * dy).sqrt()
    }
}

/// Population budget profile configured on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PopulationProfile {
    Off,
    Light,
    Medium,
    Heavy,
    /// Full shared-zone census (`MAX_POP_VEHS = 768`, `MAX_POP_PEDS = 640`); Guest DLL enforces
    /// verified physical materialization ceilings locally.
    #[default]
    Full,
}

impl PopulationProfile {
    /// Maximum `(vehicles, peds)` census capacity replicated to a healthy recipient.
    pub fn caps(self) -> (usize, usize) {
        match self {
            PopulationProfile::Off => (0, 0),
            PopulationProfile::Light => (6, 12),
            PopulationProfile::Medium => (12, 24),
            PopulationProfile::Heavy => (20, 36),
            PopulationProfile::Full => (MAX_POP_VEHS, MAX_POP_PEDS),
        }
    }

    pub fn is_full(self) -> bool {
        self == PopulationProfile::Full
    }

    /// Scales a base cap based on recipient pool pressure and frame-rate health.
    pub fn effective_cap(base_cap: usize, pool_pct: u8, fps_ok: bool) -> usize {
        if base_cap == 0 {
            return 0;
        }
        let pool_scaled = if pool_pct == POOL_PCT_UNKNOWN || pool_pct < RECIPIENT_SCALE_POOL_PCT {
            base_cap
        } else if pool_pct >= RECIPIENT_HALT_POOL_PCT {
            return 0;
        } else if pool_pct < 69 {
            (base_cap * 60 / 100).max(1)
        } else {
            (base_cap * 30 / 100).max(1)
        };
        if fps_ok {
            pool_scaled
        } else {
            (pool_scaled / 2).max(1)
        }
    }
}

/// Live telemetry snapshot for one connected player fed into [`ZoneAuthority`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayerZoneInput {
    pub player_id: u8,
    pub pos: [f32; 3],
    /// Live world-space velocity (m/s) for bounded forward-corridor anticipation & approach priority.
    pub vel: [f32; 3],
    /// Ped pool occupancy `0..=100`, or [`POOL_PCT_UNKNOWN`] (`255`).
    pub ped_pool_pct: u8,
    /// Vehicle pool occupancy `0..=100`, or [`POOL_PCT_UNKNOWN`] (`255`).
    pub veh_pool_pct: u8,
    /// `true` when the client frame time is within budget.
    pub fps_ok: bool,
    pub paused: bool,
    pub in_cutscene: bool,
    /// Explicit capability flag: `true` when this peer can populate a shared zone (either backed
    /// by a real game engine reporting live pool/script telemetry, or an explicit `sim_owner`
    /// such as launcher "Simulate Open World" or `qa-peer mirror-host`/`full-pop`).
    /// Peers with `world_pop_capable == false` never steal or suppress a capable peer's cells.
    pub world_pop_capable: bool,
    /// `true` when this peer is backed by a live game engine (real pool/script telemetry).
    /// Gates `MIGRATION_ADOPTION_GRACE_MS` so only a real-engine successor inherits live world
    /// entities in place (synthetic `sim_owner` peers stream their own world and never echo back
    /// the departing real owner's entities as 2.5 s ghosts).
    pub has_real_engine: bool,
    /// Live script-vehicle count reported by client (`VEHICLE_SCRIPT_COUNT`; `0` if unavailable).
    pub script_veh_used: u16,
    /// Live script-vehicle ceiling (`100` on verified build; `0` if unavailable).
    pub script_veh_cap: u16,
    /// Live pending-vehicle queue occupancy (`PENDING_VEH_GUARD = 60`; `0` if unavailable).
    pub pending_veh_used: u16,
    /// Live ped-pool slot occupancy (`0` if unavailable).
    pub ped_pool_used: u16,
}

impl PlayerZoneInput {
    /// Helper for a healthy player at `pos`.
    #[cfg(test)]
    pub fn healthy(player_id: u8, pos: [f32; 3]) -> PlayerZoneInput {
        PlayerZoneInput {
            player_id,
            pos,
            vel: [0.0; 3],
            ped_pool_pct: 25,
            veh_pool_pct: 25,
            fps_ok: true,
            paused: false,
            in_cutscene: false,
            world_pop_capable: true,
            has_real_engine: true,
            script_veh_used: 0,
            script_veh_cap: 100,
            pending_veh_used: 0,
            ped_pool_used: 0,
        }
    }

    pub fn cell(&self) -> CellId {
        CellId::from_pos(self.pos)
    }

    /// Maximum known pool percentage across ped and vehicle pools (`0` if unknown).
    pub fn max_known_pool_pct(&self) -> u8 {
        let p = if self.ped_pool_pct == POOL_PCT_UNKNOWN { 0 } else { self.ped_pool_pct };
        let v = if self.veh_pool_pct == POOL_PCT_UNKNOWN { 0 } else { self.veh_pool_pct };
        p.max(v)
    }

    /// `true` when this player is eligible to remain or become a cell owner.
    pub fn is_healthy_owner(&self) -> bool {
        !self.paused
            && !self.in_cutscene
            && self.fps_ok
            && self.max_known_pool_pct() <= OWNER_POOL_PRESSURE_PCT
    }
}

/// Why a cell changed its population owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationReason {
    Initial,
    OwnerDisconnected,
    OwnerPaused,
    OwnerCutscene,
    OwnerPoolPressure,
    OwnerLowFps,
    OwnerLeftCell,
    CloserCandidate,
    /// A real game client is in scope: a headless test client never keeps its cells.
    RealPlayerPriority,
    /// A healthy capable player raised active wanted stars and takes over local police simulation.
    WantedPriority,
}

/// Authoritative ownership assignment for one active cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneAssignment {
    pub cell: CellId,
    pub owner_id: u8,
    /// `true` when the owner is isolated from all other players -> zero cross-sync.
    pub solo: bool,
    /// Monotonic session zone epoch fencing stale population batches across ownership handovers.
    pub pop_epoch: u32,
    /// Sorted player IDs whose active scope includes this cell.
    pub members: Vec<u8>,
}

/// Events produced whenever cell ownership changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneEvent {
    OwnerChanged {
        cell: CellId,
        old_owner: Option<u8>,
        new_owner: u8,
        reason: MigrationReason,
    },
    CellCleared {
        cell: CellId,
        old_owner: u8,
    },
}

/// Kind of world entity managed by the population registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WorldEntityKind {
    Npc = 1,
    PoliceNpc = 2,
    MissionNpc = 3,
    TrafficVehicle = 4,
    PoliceVehicle = 5,
    MissionVehicle = 6,
}

impl WorldEntityKind {
    #[cfg(test)]
    pub fn from_u8(v: u8) -> Option<WorldEntityKind> {
        match v {
            1 => Some(WorldEntityKind::Npc),
            2 => Some(WorldEntityKind::PoliceNpc),
            3 => Some(WorldEntityKind::MissionNpc),
            4 => Some(WorldEntityKind::TrafficVehicle),
            5 => Some(WorldEntityKind::PoliceVehicle),
            6 => Some(WorldEntityKind::MissionVehicle),
            _ => None,
        }
    }

    pub fn is_vehicle(self) -> bool {
        matches!(
            self,
            WorldEntityKind::TrafficVehicle
                | WorldEntityKind::PoliceVehicle
                | WorldEntityKind::MissionVehicle
        )
    }

    pub fn is_ped(self) -> bool {
        !self.is_vehicle()
    }
}

/// Replication frequency tier for a world entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SyncTier {
    /// 10 Hz (`100 ms`): close, combat, police, mission, or fast vehicles.
    Tier1 = 1,
    /// 3 Hz (`333 ms`): background calm peds and slow traffic.
    Tier2 = 2,
}

impl SyncTier {
    pub fn interval_ms(self) -> u64 {
        match self {
            SyncTier::Tier1 => TIER1_INTERVAL_MS,
            SyncTier::Tier2 => TIER2_INTERVAL_MS,
        }
    }

    #[cfg(test)]
    pub fn from_u8(v: u8) -> Option<SyncTier> {
        match v {
            1 => Some(SyncTier::Tier1),
            2 => Some(SyncTier::Tier2),
            _ => None,
        }
    }
}

/// Canonical server-tracked world entity.
#[derive(Debug, Clone, PartialEq)]
pub struct WorldEntity {
    pub id: WorldEntityId,
    pub entity_gen: u16,
    pub kind: WorldEntityKind,
    pub owner_id: u8,
    pub model: u64,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    /// Linked vehicle network ID when this ped is seated in a vehicle (`PopVeh` or `SharedVehicle`).
    pub vehicle_net_id: Option<WorldEntityId>,
    /// True when `vehicle_net_id` refers to a `SharedVehicle.net_id` (`pop_pflag::PARENT_SHARED_VEH`).
    pub parent_is_shared_veh: bool,
    /// Seat index (`-1` driver, `0..` passengers) when `vehicle_net_id` is `Some`.
    pub seat_index: i8,
    pub in_combat: bool,
    pub flags: u16,
    pub priority_tier: u8,
    pub tier: SyncTier,
    pub registered_ms: u64,
    pub last_updated_ms: u64,
    pub last_present_ms: u64,
    pub missed_manifests: u8,
    /// Active spatial-handover grace deadline (ms) while awaiting adoption by the new owner.
    pub handover_until_ms: Option<u64>,
}

impl WorldEntity {
    pub fn cell(&self) -> CellId {
        CellId::from_pos(self.pos)
    }

    /// Computes base sync tier independent of recipient distance.
    pub fn base_tier(&self) -> SyncTier {
        let speed = (self.vel[0].powi(2) + self.vel[1].powi(2) + self.vel[2].powi(2)).sqrt();
        match self.kind {
            WorldEntityKind::MissionNpc
            | WorldEntityKind::MissionVehicle
            | WorldEntityKind::PoliceNpc
            | WorldEntityKind::PoliceVehicle => SyncTier::Tier1,
            WorldEntityKind::Npc if self.in_combat => SyncTier::Tier1,
            WorldEntityKind::TrafficVehicle if speed >= FAST_VEHICLE_SPEED_MPS => SyncTier::Tier1,
            _ => SyncTier::Tier2,
        }
    }

    /// Horizontal ground speed (m/s).
    pub fn speed_xy(&self) -> f32 {
        self.vel[0].hypot(self.vel[1])
    }

    /// True when this entity is an ambient street vehicle moving at or above [`MOVING_TRAFFIC_SPEED_MPS`].
    pub fn is_moving_traffic(&self) -> bool {
        self.kind == WorldEntityKind::TrafficVehicle && self.speed_xy() >= MOVING_TRAFFIC_SPEED_MPS
    }

    /// Priority rank taking into account whether any registered ped is seated inside this vehicle.
    ///
    /// Order: `Mission` > `Police` > `CombatNpc` > `VehicleDriver / MovingOrDrivenTraffic` >
    /// `ParkedTraffic` > `Passenger` > `CalmPedestrian`.
    pub fn priority_rank_with_driver(&self, has_occupant: bool) -> u8 {
        match self.kind {
            WorldEntityKind::MissionVehicle => 0,
            WorldEntityKind::MissionNpc => 1,
            WorldEntityKind::PoliceVehicle => 2,
            WorldEntityKind::PoliceNpc => 3,
            WorldEntityKind::Npc if self.in_combat => 4,
            WorldEntityKind::Npc if self.vehicle_net_id.is_some() && self.seat_index == DRIVER_SEAT => 5,
            WorldEntityKind::TrafficVehicle if has_occupant || self.is_moving_traffic() => 5,
            WorldEntityKind::TrafficVehicle => 6,
            WorldEntityKind::Npc if self.vehicle_net_id.is_some() => 7,
            WorldEntityKind::Npc => 8,
        }
    }
}

/// Input descriptor used by an owner to register or update a world entity.
#[derive(Debug, Clone, PartialEq)]
pub struct WorldEntitySpec {
    pub entity_gen: u16,
    pub kind: WorldEntityKind,
    pub model: u64,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub vehicle_net_id: Option<WorldEntityId>,
    pub parent_is_shared_veh: bool,
    pub seat_index: i8,
    pub in_combat: bool,
    pub flags: u16,
}

/// Wire operation emitted to one recipient for world population sync.
#[derive(Debug, Clone, PartialEq)]
pub enum WorldWireOp {
    Spawn(WorldEntity),
    Update {
        id: WorldEntityId,
        pos: [f32; 3],
        vel: [f32; 3],
        heading: f32,
        vehicle_net_id: Option<WorldEntityId>,
        seat_index: i8,
        in_combat: bool,
        tier: SyncTier,
    },
    Despawn {
        id: WorldEntityId,
    },
}

#[cfg(test)]
impl WorldWireOp {
    /// Exact serialized byte length of this operation inside a chunk.
    pub fn encoded_len(&self) -> usize {
        match self {
            // op(1) + id(4) + kind(1) + owner(1) + model(8) + pos(12) + vel(12) + heading(4)
            // + veh_id(4) + seat(1) + flags(1) + tier(1) = 50 B
            WorldWireOp::Spawn(_) => 50,
            // op(1) + id(4) + pos(12) + vel(12) + heading(4) + veh_id(4) + seat(1) + flags(1) + tier(1) = 40 B
            WorldWireOp::Update { .. } => 40,
            // op(1) + id(4) = 5 B
            WorldWireOp::Despawn { .. } => 5,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LastSentEntity {
    pos: [f32; 3],
    vel: [f32; 3],
    heading: f32,
    vehicle_net_id: Option<WorldEntityId>,
    seat_index: i8,
    in_combat: bool,
    flags: u16,
    kind: WorldEntityKind,
    last_sent_ms: u64,
    last_model_ms: u64,
    model_sends: u8,
}

/// Quantified separation between the unbounded global identity registry and one recipient's
/// proximity/corridor network stream budget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecipientStreamBreakdown {
    /// Total remote entities currently retained in the server's global identity registry (`owner != recipient`).
    pub global_remote_total: usize,
    /// Remote entities currently streamed (`known`) to this recipient.
    pub streamed_known: usize,
    /// Remote entities inside this recipient's stream window waiting for a WDRR turn / parent vehicle.
    pub pending_in_window: u16,
    /// Remote entities retained in the global registry but deferred from transmission because they
    /// are far/invisible (`solo`, or outside the `260/300 m` proximity/corridor stream window).
    pub deferred_far_invisible: u16,
    /// Remote entities inside the stream window deferred because the per-recipient Full registry
    /// cap (`MAX_POP_VEHS = 768` / `MAX_POP_PEDS = 640`) was reached.
    pub deferred_capacity_cap: u16,
    /// Number of ticks this recipient's datagram budget backed off under severe pool/pending pressure.
    pub pressure_throttled: u16,
}

#[derive(Debug, Clone, Default)]
struct RecipientSyncState {
    known: BTreeMap<WorldEntityId, LastSentEntity>,
    last_ped_spawn_ms: Option<u64>,
    last_veh_spawn_ms: Option<u64>,
    veh_sched: PopRotationScheduler,
    ped_sched: PopRotationScheduler,
    pending_registration: u16,
    deferred_far_invisible: u16,
    deferred_capacity_cap: u16,
    pressure_throttled: u16,
}

#[derive(Debug, Clone)]
struct CellRecord {
    owner_id: u8,
    owner_since_ms: u64,
    solo: bool,
    members: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
struct PlayerCellPresence {
    cell: CellId,
    entered_ms: u64,
}

/// Server-authoritative OneSync zone ownership and paced population engine.
#[derive(Debug, Clone)]
pub struct ZoneAuthority {
    profile: PopulationProfile,
    pop_epoch: u32,
    next_entity_id: WorldEntityId,
    players: BTreeMap<u8, PlayerZoneInput>,
    presence: BTreeMap<u8, PlayerCellPresence>,
    coupled_pairs: BTreeSet<(u8, u8)>,
    cells: BTreeMap<CellId, CellRecord>,
    entities: BTreeMap<WorldEntityId, WorldEntity>,
    recipients: BTreeMap<u8, RecipientSyncState>,
    /// Players with priority ownership lock (active story mission host or Test Bot sim-owner).
    priority_owners: BTreeSet<u8>,
    wanted_owner: Option<u8>,
    detached_occupants: Vec<WorldEntityId>,
    /// Players currently latched in pool-pressure cooldown until `max_known_pool_pct <= OWNER_POOL_RECOVER_PCT`.
    pool_pressured: BTreeSet<u8>,
    /// Recorded retirement reason per recently removed canonical entity ID (for `PopDespawn.reason`).
    despawn_reasons: BTreeMap<WorldEntityId, u8>,
}

impl ZoneAuthority {
    pub fn new(profile: PopulationProfile) -> ZoneAuthority {
        ZoneAuthority {
            profile,
            pop_epoch: 1,
            next_entity_id: 1,
            players: BTreeMap::new(),
            presence: BTreeMap::new(),
            coupled_pairs: BTreeSet::new(),
            cells: BTreeMap::new(),
            entities: BTreeMap::new(),
            recipients: BTreeMap::new(),
            priority_owners: BTreeSet::new(),
            wanted_owner: None,
            detached_occupants: Vec::new(),
            pool_pressured: BTreeSet::new(),
            despawn_reasons: BTreeMap::new(),
        }
    }

    pub fn pop_epoch(&self) -> u32 {
        self.pop_epoch
    }

    /// Returns `(pending_registration, pressure_throttled)` for `recipient_id`.
    pub fn recipient_stats(&self, recipient_id: u8) -> (u16, u16) {
        self.recipients
            .get(&recipient_id)
            .map_or((0, 0), |r| (r.pending_registration, r.pressure_throttled))
    }

    /// Returns the quantified breakdown separating the server's global remote identity registry
    /// from `recipient_id`'s proximity-bounded network stream budget.
    pub fn recipient_stream_breakdown(&self, recipient_id: u8) -> RecipientStreamBreakdown {
        let global_remote_total = self.entities.values().filter(|e| e.owner_id != recipient_id).count();
        let Some(r) = self.recipients.get(&recipient_id) else {
            return RecipientStreamBreakdown {
                global_remote_total,
                deferred_far_invisible: global_remote_total.min(usize::from(u16::MAX)) as u16,
                ..RecipientStreamBreakdown::default()
            };
        };
        RecipientStreamBreakdown {
            global_remote_total,
            streamed_known: r.known.len(),
            pending_in_window: r.pending_registration,
            deferred_far_invisible: r.deferred_far_invisible,
            deferred_capacity_cap: r.deferred_capacity_cap,
            pressure_throttled: r.pressure_throttled,
        }
    }

    /// Returns the recorded retirement reason for `id`, defaulting to `SCOPE_EXIT` if still live.
    pub fn despawn_reason_for(&self, id: WorldEntityId) -> u8 {
        if let Some(&reason) = self.despawn_reasons.get(&id) {
            return reason;
        }
        if self.entities.contains_key(&id) {
            pop_despawn_reason::SCOPE_EXIT
        } else {
            pop_despawn_reason::EXPLICIT_OWNER
        }
    }

    /// Prunes retired `despawn_reasons` entries once no recipient still references the ID,
    /// keeping long-session churn memory strictly bounded.
    pub fn prune_despawn_reasons(&mut self) {
        let keep: BTreeSet<WorldEntityId> = self
            .recipients
            .values()
            .flat_map(|r| r.known.keys().copied())
            .collect();
        self.despawn_reasons.retain(|id, _| keep.contains(id));
    }

    #[cfg(test)]
    pub fn despawn_reasons_len_for_test(&self) -> usize {
        self.despawn_reasons.len()
    }

    /// Immediately removes `id` from every recipient's tracked state and returns the recipient IDs
    /// that knew it (used by atomic shared-vehicle promotion so `PopDespawn(PROMOTED_SHARED)`
    /// precedes `VehicleSpawned` without emitting a duplicate despawn on the next tick).
    pub fn forget_recipient_entity(&mut self, id: WorldEntityId) -> Vec<u8> {
        let mut notified = Vec::new();
        for (&rid, state) in &mut self.recipients {
            if state.known.remove(&id).is_some() {
                state.veh_sched.remove(id as u16);
                state.ped_sched.remove(id as u16);
                notified.push(rid);
            }
        }
        self.despawn_reasons.remove(&id);
        notified
    }

    /// Refreshes presence liveness for `id` when observed in a `PopPresenceManifest` chunk.
    pub fn touch_manifest_presence(&mut self, id: WorldEntityId, now_ms: u64) {
        if let Some(ent) = self.entities.get_mut(&id) {
            ent.last_present_ms = now_ms;
            ent.missed_manifests = 0;
        }
    }

    /// Evaluates one completed `PopPresenceManifest` for `(owner_id, is_veh)`: increments
    /// `missed_manifests` for any established entity absent from `present_canon_ids` and retires
    /// those reaching [`MANIFEST_MISS_LIMIT`] (`>= 2` consecutive complete manifests).
    pub fn complete_manifest_check(
        &mut self,
        owner_id: u8,
        is_veh: bool,
        present_canon_ids: &BTreeSet<WorldEntityId>,
        now_ms: u64,
    ) -> Vec<WorldEntityId> {
        let mut expired = Vec::new();
        for (&id, ent) in &mut self.entities {
            if ent.owner_id != owner_id || ent.kind.is_vehicle() != is_veh {
                continue;
            }
            if ent.handover_until_ms.is_some() {
                continue;
            }
            if present_canon_ids.contains(&id) {
                ent.last_present_ms = now_ms;
                ent.missed_manifests = 0;
            } else if now_ms.saturating_sub(ent.registered_ms) >= MANIFEST_NEW_ENTITY_GRACE_MS {
                ent.missed_manifests = ent.missed_manifests.saturating_add(1);
                if ent.missed_manifests >= MANIFEST_MISS_LIMIT {
                    expired.push(id);
                }
            }
        }
        for &id in &expired {
            let removed = self.entities.remove(&id);
            self.despawn_reasons.insert(id, pop_despawn_reason::MANIFEST_EXPIRED);
            if removed.is_some_and(|e| e.kind.is_vehicle()) {
                let detached = self.detach_vehicle_occupants(id, false);
                self.detached_occupants.extend(detached);
            }
        }
        expired
    }

    fn find_handover_candidate(
        &self,
        new_owner: u8,
        is_veh: bool,
        preferred_canon_id: Option<WorldEntityId>,
        model: u64,
        pos: [f32; 3],
        now_ms: u64,
    ) -> Option<WorldEntityId> {
        if let Some(pid) = preferred_canon_id
            && let Some(e) = self.entities.get(&pid)
            && e.owner_id == new_owner
            && e.handover_until_ms.is_some_and(|u| now_ms < u)
            && e.kind.is_vehicle() == is_veh
            && (model == 0 || e.model == 0 || e.model == model)
        {
            Some(pid)
        } else if model != 0 {
            self.entities
                .values()
                .filter(|e| {
                    e.owner_id == new_owner
                        && e.handover_until_ms.is_some_and(|u| now_ms < u)
                        && e.kind.is_vehicle() == is_veh
                        && e.model == model
                        && dist_3d(e.pos, pos) <= MIGRATION_SPATIAL_MATCH_M
                })
                .min_by(|a, b| dist_3d(a.pos, pos).total_cmp(&dist_3d(b.pos, pos)).then_with(|| a.id.cmp(&b.id)))
                .map(|e| e.id)
        } else {
            None
        }
    }

    /// Read-only check returning whether a spatial-handover entity in grace can be adopted for `new_owner`.
    pub fn can_adopt_handover_entity(
        &self,
        new_owner: u8,
        is_veh: bool,
        preferred_canon_id: Option<WorldEntityId>,
        model: u64,
        pos: [f32; 3],
        now_ms: u64,
    ) -> bool {
        self.find_handover_candidate(new_owner, is_veh, preferred_canon_id, model, pos, now_ms).is_some()
    }

    /// Attempts to adopt an existing entity in spatial-handover grace (`2,500 ms`) for `new_owner`
    /// by exact canonical ID first, then by `(is_veh, model, dist_3d <= 8.0 m)`.
    pub fn adopt_handover_entity(
        &mut self,
        new_owner: u8,
        is_veh: bool,
        preferred_canon_id: Option<WorldEntityId>,
        model: u64,
        pos: [f32; 3],
        now_ms: u64,
    ) -> Option<WorldEntityId> {
        let candidate_id = self.find_handover_candidate(new_owner, is_veh, preferred_canon_id, model, pos, now_ms)?;
        if let Some(ent) = self.entities.get_mut(&candidate_id) {
            ent.handover_until_ms = None;
            ent.last_updated_ms = now_ms;
            ent.last_present_ms = now_ms;
            ent.missed_manifests = 0;
            if model != 0 && ent.model == 0 {
                ent.model = model;
            }
        }
        Some(candidate_id)
    }

    /// Retires any entities whose spatial-handover grace window expired without being adopted.
    pub fn prune_expired_handovers(&mut self, now_ms: u64) -> Vec<WorldEntityId> {
        let ids: Vec<WorldEntityId> = self
            .entities
            .iter()
            .filter(|(_, e)| e.handover_until_ms.is_some_and(|until| now_ms >= until))
            .map(|(&id, _)| id)
            .collect();
        for &id in &ids {
            let removed = self.entities.remove(&id);
            self.despawn_reasons.insert(id, pop_despawn_reason::MIGRATION_RETIRED);
            if removed.is_some_and(|e| e.kind.is_vehicle()) {
                let detached = self.detach_vehicle_occupants(id, false);
                self.detached_occupants.extend(detached);
            }
        }
        ids
    }

    fn is_healthy_candidate(&self, player_id: u8) -> bool {
        self.players
            .get(&player_id)
            .is_some_and(|p| p.is_healthy_owner() && !self.pool_pressured.contains(&player_id))
    }

    pub fn set_priority_owner(&mut self, player_id: u8, active: bool) {
        if active {
            self.priority_owners.insert(player_id);
        } else {
            self.priority_owners.remove(&player_id);
        }
    }

    /// Sets the active wanted-chase priority owner (`None` when no wanted chase is active).
    /// Outranks default distance selection (below explicit `priority_owners` such as story host
    /// or `sim_owner`) so the chased player drives native police simulation in their cells.
    pub fn set_wanted_owner(&mut self, player_id: Option<u8>) {
        self.wanted_owner = player_id;
    }

    /// Reciprocally clears seated vehicle bindings on any population peds referencing
    /// `veh_id` (`is_shared_veh = true` for `SharedVehicle`, `false` for `PopVeh`),
    /// returning the affected canonical ped IDs so callers can sync wire metadata.
    pub fn detach_vehicle_occupants(&mut self, veh_id: WorldEntityId, is_shared_veh: bool) -> Vec<WorldEntityId> {
        let mut detached = Vec::new();
        for ent in self.entities.values_mut() {
            if ent.kind.is_ped()
                && ent.parent_is_shared_veh == is_shared_veh
                && ent.vehicle_net_id == Some(veh_id)
            {
                ent.vehicle_net_id = None;
                ent.parent_is_shared_veh = false;
                ent.seat_index = 0;
                ent.flags &= !(pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH | pop_pflag::SEATED_COMPACT);
                detached.push(ent.id);
            }
        }
        detached
    }

    /// Drains canonical ped IDs whose parent population vehicle was retired since the last call.
    pub fn take_detached_occupants(&mut self) -> Vec<WorldEntityId> {
        std::mem::take(&mut self.detached_occupants)
    }

    /// Removes all entities owned by `owner_id`, returning their IDs.
    pub fn remove_owner_entities(&mut self, owner_id: u8) -> Vec<WorldEntityId> {
        let ids: Vec<WorldEntityId> = self.entities.iter().filter(|(_, e)| e.owner_id == owner_id).map(|(&id, _)| id).collect();
        for &id in &ids {
            let removed = self.entities.remove(&id);
            self.despawn_reasons.insert(id, pop_despawn_reason::EXPLICIT_OWNER);
            if removed.is_some_and(|e| e.kind.is_vehicle()) {
                let detached = self.detach_vehicle_occupants(id, false);
                self.detached_occupants.extend(detached);
            }
        }
        ids
    }

    /// Removes entities that have not been refreshed (via kinematics or presence manifest)
    /// for `max_age_ms`, returning their IDs. Entities inside a handover grace window are preserved.
    pub fn prune_stale_entities(&mut self, now_ms: u64, max_age_ms: u64) -> Vec<WorldEntityId> {
        let ids: Vec<WorldEntityId> = self
            .entities
            .iter()
            .filter(|(_, e)| {
                e.handover_until_ms.is_none()
                    && now_ms.saturating_sub(e.last_updated_ms.max(e.last_present_ms)) >= max_age_ms
            })
            .map(|(&id, _)| id)
            .collect();
        for &id in &ids {
            let removed = self.entities.remove(&id);
            self.despawn_reasons.insert(id, pop_despawn_reason::MANIFEST_EXPIRED);
            if removed.is_some_and(|e| e.kind.is_vehicle()) {
                let detached = self.detach_vehicle_occupants(id, false);
                self.detached_occupants.extend(detached);
            }
        }
        ids
    }

    #[cfg(test)]
    pub fn set_profile(&mut self, profile: PopulationProfile) {
        self.profile = profile;
    }

    pub fn entity(&self, id: WorldEntityId) -> Option<&WorldEntity> {
        self.entities.get(&id)
    }

    pub fn entity_count(&self) -> usize {
        self.entities.len()
    }

    /// Finds the nearest registered world vehicle matching `model` within `max_dist_m` of `pos`
    /// (used for PopVeh <-> SharedVehicle deduplication when a player boards or parks a vehicle).
    pub fn find_overlapping_vehicle(&self, model: u64, pos: [f32; 3], max_dist_m: f32) -> Option<WorldEntityId> {
        if model == 0 || !max_dist_m.is_finite() || max_dist_m <= 0.0 {
            return None;
        }
        self.entities
            .values()
            .filter(|e| e.kind.is_vehicle() && e.model == model)
            .filter_map(|e| {
                let d = dist_3d(e.pos, pos);
                (d.is_finite() && d <= max_dist_m).then_some((e.id, d))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
            .map(|(id, _)| id)
    }

    pub fn assignment(&self, cell: CellId) -> Option<ZoneAssignment> {
        self.cells.get(&cell).map(|r| ZoneAssignment {
            cell,
            owner_id: r.owner_id,
            solo: r.solo,
            pop_epoch: self.pop_epoch,
            members: r.members.clone(),
        })
    }

    /// Returns whether `player_id` is currently operating solo (zero cross-sync).
    pub fn is_player_solo(&self, player_id: u8) -> bool {
        !self.coupled_pairs.iter().any(|&(a, b)| a == player_id || b == player_id)
    }

    /// Advance the model timer only when this recipient actually receives an
    /// update for this entity. Carries `model_hash` on the initial Spawn, one spaced
    /// `BIRTH_RECONFIRM_MS` follow-up across all profiles so a dropped initial UDP Spawn
    /// recovers in ~250 ms, and periodic keyframes every `interval_ms`.
    pub fn model_due(&mut self, recipient: u8, id: WorldEntityId, now_ms: u64, interval_ms: u64) -> bool {
        let is_full = self.profile.is_full();
        let Some(last) = self.recipients.get_mut(&recipient).and_then(|r| r.known.get_mut(&id)) else {
            return true;
        };
        let elapsed = now_ms.saturating_sub(last.last_model_ms);
        let birth_reconfirm = last.model_sends < 2 && (is_full || elapsed >= coop_proto::pop::BIRTH_RECONFIRM_MS);
        if birth_reconfirm || elapsed >= interval_ms {
            last.model_sends = last.model_sends.saturating_add(1).min(2);
            last.last_model_ms = now_ms;
            return true;
        }
        false
    }

    /// The new game link has no cached models or deltas from its predecessor.
    pub fn reset_recipient(&mut self, id: u8) {
        self.recipients.remove(&id);
    }

    /// True if `player_id` currently owns at least one active non-solo cell.
    pub fn owns_any_shared_cell(&self, player_id: u8) -> bool {
        self.cells.values().any(|r| r.owner_id == player_id && !r.solo)
    }

    /// True if `player_id` currently owns any active cell (shared OR solo).
    /// Used under `PopProfile::Full` so separated players keep the server's shared world
    /// registry warm with their active engine-loaded entities without cross-syncing while solo.
    pub fn owns_any_cell(&self, player_id: u8) -> bool {
        self.cells.values().any(|r| r.owner_id == player_id)
    }

    /// True if any recipient still tracks canonical entity `id` (including pending despawns).
    pub fn any_recipient_knows(&self, id: WorldEntityId) -> bool {
        self.recipients.values().any(|r| r.known.contains_key(&id))
    }

    /// True if `recipient_id` currently tracks canonical entity `id`.
    pub fn recipient_knows(&self, recipient_id: u8, id: WorldEntityId) -> bool {
        self.recipients.get(&recipient_id).is_some_and(|r| r.known.contains_key(&id))
    }

    /// Returns the number of world entities currently tracked on `recipient_id`.
    #[cfg(test)]
    pub fn recipient_known_count(&self, recipient_id: u8) -> usize {
        self.recipients.get(&recipient_id).map_or(0, |r| r.known.len())
    }

    #[cfg(test)]
    pub fn set_next_entity_id_for_test(&mut self, next: WorldEntityId) {
        self.next_entity_id = next;
    }

    /// Updates player snapshots, recomputes solo/shared coupling and single-owner
    /// cell assignments, and returns any ownership migration events.
    pub fn update_players(&mut self, inputs: &[PlayerZoneInput], now_ms: u64) -> Vec<ZoneEvent> {
        let mut next_players = BTreeMap::new();
        for &p in inputs {
            next_players.insert(p.player_id, p);
        }

        // Remove disconnected players' presence and recipient sync state.
        // Keep entities until after cell reassignment so a healthy remaining peer in a shared
        // cell can inherit them under spatial-handover grace; entities whose owner disconnected
        // without a shared-cell successor are pruned immediately below.
        let active_ids: BTreeSet<u8> = next_players.keys().copied().collect();
        self.presence.retain(|id, _| active_ids.contains(id));
        self.recipients.retain(|id, _| active_ids.contains(id));
        self.priority_owners.retain(|id| active_ids.contains(id));
        if self.wanted_owner.is_some_and(|id| !active_ids.contains(&id)) {
            self.wanted_owner = None;
        }
        self.pool_pressured.retain(|id| active_ids.contains(id));

        // Update Schmitt-trigger pool-pressure latch (> 75% enters, <= 65% exits).
        for (&id, p) in &next_players {
            let pct = p.max_known_pool_pct();
            if pct > OWNER_POOL_PRESSURE_PCT {
                self.pool_pressured.insert(id);
            } else if pct <= OWNER_POOL_RECOVER_PCT {
                self.pool_pressured.remove(&id);
            }
        }

        // Track when each player entered their current cell (first-in-cell priority).
        for (&id, p) in &next_players {
            let cell = p.cell();
            match self.presence.get_mut(&id) {
                Some(pres) if pres.cell == cell => {}
                _ => {
                    self.presence.insert(id, PlayerCellPresence { cell, entered_ms: now_ms });
                }
            }
            self.recipients.entry(id).or_default();
        }

        // Recompute coupled player pairs with profile-appropriate hysteresis:
        // - `Full`: `<= 260 m` enter, `> 320 m` exit (couples early before native bubbles overlap).
        // - Legacy (`Light`/`Medium`/`Heavy`): `<= 150 m` enter, `> 180 m` exit (preserved).
        let (couple_enter_m, couple_exit_m) = if self.profile.is_full() {
            (FULL_SHARED_SCOPE_DIST_M, FULL_SOLO_DISJOINT_DIST_M)
        } else {
            (SHARED_SCOPE_DIST_M, SOLO_DISJOINT_DIST_M)
        };
        let ids: Vec<u8> = next_players.keys().copied().collect();
        let mut next_coupled = BTreeSet::new();
        for i in 0..ids.len() {
            for j in (i + 1)..ids.len() {
                let a = next_players[&ids[i]];
                let b = next_players[&ids[j]];
                let pair = (a.player_id, b.player_id);
                let d = dist_xy(a.pos, b.pos);
                let same_cell = a.cell() == b.cell();
                let was_coupled = self.coupled_pairs.contains(&pair);
                let coupled = same_cell || d <= couple_enter_m || (was_coupled && d <= couple_exit_m);
                if coupled {
                    next_coupled.insert(pair);
                }
            }
        }
        self.coupled_pairs = next_coupled;
        self.players = next_players;

        // Partition players into connected components over `coupled_pairs` so multi-player
        // clusters never leave unoccupied border cells owned by a Mirror peer.
        let mut visited = BTreeSet::new();
        let mut components: Vec<Vec<u8>> = Vec::new();
        for &root in &ids {
            if !visited.insert(root) {
                continue;
            }
            let mut stack = vec![root];
            let mut comp = Vec::new();
            while let Some(u) = stack.pop() {
                comp.push(u);
                for &(a, b) in &self.coupled_pairs {
                    let nb = if a == u {
                        Some(b)
                    } else if b == u {
                        Some(a)
                    } else {
                        None
                    };
                    if let Some(v) = nb && visited.insert(v) {
                        stack.push(v);
                    }
                }
            }
            comp.sort_unstable();
            components.push(comp);
        }

        // Collect all active cells and their authoritative member sets.
        // For any coupled component (`comp.len() > 1`), EVERY cell in the union of its members'
        // 3×3 neighborhoods inherits the full component membership so border columns never isolate
        // a Mirror peer as the sole candidate.
        let mut cell_members: BTreeMap<CellId, Vec<u8>> = BTreeMap::new();
        let mut cell_cluster_owner: BTreeMap<CellId, (u8, MigrationReason)> = BTreeMap::new();
        for comp in &components {
            if comp.len() == 1 {
                let id = comp[0];
                let own_cell = self.players[&id].cell();
                cell_members.entry(own_cell).or_default().push(id);
            } else {
                let mut comp_cells: BTreeSet<CellId> = BTreeSet::new();
                for &id in comp {
                    for c in self.players[&id].cell().neighborhood() {
                        comp_cells.insert(c);
                    }
                }
                let cluster_pick = if self.profile.is_full() {
                    Some(self.select_cluster_owner(comp, &comp_cells, now_ms))
                } else {
                    None
                };
                for c in comp_cells {
                    let entry = cell_members.entry(c).or_default();
                    entry.extend(comp.iter().copied());
                    if let Some(pick) = cluster_pick {
                        cell_cluster_owner.insert(c, pick);
                    }
                }
            }
        }

        let mut events = Vec::new();

        // Track owners that already held at least one shared cell BEFORE this tick so activating
        // a brand-new adjacent border cell for the same live Owner does not spuriously bump the
        // global `pop_epoch` and drop in-flight batches for unrelated Mirrors, plus previously-Solo
        // owners whose independent solo traffic must retire cleanly if they converge into Mirror.
        let prior_shared_owners: BTreeSet<u8> = self
            .cells
            .values()
            .filter(|r| !r.solo)
            .map(|r| r.owner_id)
            .collect();
        let prior_solo_owners: BTreeSet<u8> = self
            .cells
            .values()
            .filter(|r| r.solo)
            .map(|r| r.owner_id)
            .collect();

        // Clear cells that no longer have any active player in scope.
        let gone_cells: Vec<CellId> = self
            .cells
            .keys()
            .copied()
            .filter(|c| !cell_members.contains_key(c))
            .collect();
        for cell in gone_cells {
            if let Some(old) = self.cells.remove(&cell) {
                events.push(ZoneEvent::CellCleared { cell, old_owner: old.owner_id });
            }
        }

        let mut epoch_bumped = false;
        // Assign deterministic single owner per active cell: process cells containing a
        // physical occupant FIRST so the occupied cell's owner consistently claims its
        // unoccupied 3x3 border cells (preventing split-brain where a Mirror owns border
        // cells around the Owner's active cell).
        let mut ordered_cells: Vec<(CellId, Vec<u8>)> = cell_members.into_iter().collect();
        ordered_cells.sort_by_key(|(cell, members)| {
            let has_occupant = members.iter().any(|id| self.players.get(id).is_some_and(|p| p.cell() == *cell));
            (!has_occupant, *cell)
        });
        for (cell, mut members) in ordered_cells {
            members.sort_unstable();
            members.dedup();
            let solo = members.len() == 1 && self.is_player_solo(members[0]);
            let old_rec = self.cells.get(&cell);
            let old_owner = old_rec.map(|r| r.owner_id);
            let old_solo = old_rec.map(|r| r.solo);
            let old_since_ms = old_rec.map_or(now_ms, |r| r.owner_since_ms);

            let (new_owner, reason) = if let Some(&(cluster_owner, cluster_reason)) = cell_cluster_owner.get(&cell) {
                let eff_reason = if old_owner == Some(cluster_owner) {
                    MigrationReason::Initial
                } else if old_owner.is_none() {
                    if cluster_reason == MigrationReason::WantedPriority {
                        MigrationReason::WantedPriority
                    } else {
                        MigrationReason::Initial
                    }
                } else {
                    cluster_reason
                };
                (cluster_owner, eff_reason)
            } else {
                self.select_cell_owner(cell, old_owner, old_since_ms, now_ms, &members)
            };
            let owner_since_ms = if old_owner == Some(new_owner) { old_since_ms } else { now_ms };
            let real_handover = old_owner.is_some() && old_owner != Some(new_owner);
            let solo_mode_flip = old_solo.is_some() && old_solo != Some(solo);
            let fresh_shared_owner = old_owner.is_none() && !solo && !prior_shared_owners.contains(&new_owner);
            if (real_handover || solo_mode_flip || fresh_shared_owner) && !epoch_bumped {
                self.pop_epoch = self.pop_epoch.saturating_add(1).max(1);
                epoch_bumped = true;
            }
            if old_owner != Some(new_owner) {
                events.push(ZoneEvent::OwnerChanged {
                    cell,
                    old_owner,
                    new_owner,
                    reason,
                });
                // Under `Full` profile, transfer world entities physically inside this cell to the
                // new owner with spatial-handover grace (`2,500 ms`) ONLY on an already-shared
                // handover (`old_solo == Some(false) && !solo`) to a real-engine successor.
                // Never transfer independent solo-era entities of a player who was Solo (`prior_solo_owners`)
                // and just converged into Mirror role — those retire cleanly below (zero ghosts/duplicates!).
                let was_shared_handover = old_solo == Some(false) && !solo && old_owner.is_some();
                let successor_can_adopt = self.players.get(&new_owner).is_some_and(|p| p.has_real_engine);
                let grace_deadline = if self.profile.is_full() && was_shared_handover && successor_can_adopt {
                    Some(now_ms.saturating_add(MIGRATION_ADOPTION_GRACE_MS))
                } else {
                    None
                };
                for e in self.entities.values_mut() {
                    if e.cell() == cell && e.owner_id != new_owner && !prior_solo_owners.contains(&e.owner_id) {
                        e.owner_id = new_owner;
                        e.handover_until_ms = grace_deadline;
                    }
                }
            }
            self.cells.insert(cell, CellRecord { owner_id: new_owner, owner_since_ms, solo, members });
        }

        // Remove entities whose owner disconnected OR who transitioned from Solo Owner -> Mirror
        // (independent solo-era traffic must never survive or echo as ghosts/duplicates).
        let active_owners: BTreeSet<u8> = self.cells.values().map(|r| r.owner_id).collect();
        let orphaned: Vec<(WorldEntityId, u8)> = self
            .entities
            .iter()
            .filter(|(_, e)| {
                !active_ids.contains(&e.owner_id)
                    || (prior_solo_owners.contains(&e.owner_id) && !active_owners.contains(&e.owner_id))
            })
            .map(|(&id, e)| {
                let reason = if active_ids.contains(&e.owner_id) {
                    pop_despawn_reason::MIGRATION_RETIRED
                } else {
                    pop_despawn_reason::EXPLICIT_OWNER
                };
                (id, reason)
            })
            .collect();
        for (id, reason) in orphaned {
            self.entities.remove(&id);
            self.despawn_reasons.insert(id, reason);
        }

        events
    }

    /// Elects a single coherent population owner for an entire coupled connected component
    /// under `PopProfile::Full`, preventing 3+ player split-brain where a Mirror peer ends up
    /// owning unoccupied border cells while unable to upload entities.
    fn select_cluster_owner(
        &self,
        comp: &[u8],
        comp_cells: &BTreeSet<CellId>,
        now_ms: u64,
    ) -> (u8, MigrationReason) {
        let capable: Vec<u8> = comp.iter().copied().filter(|id| self.players[id].world_pop_capable).collect();
        let candidates: &[u8] = if !capable.is_empty() { &capable } else { comp };

        // Identify the dominant incumbent across `comp_cells` (if any).
        let mut owned_counts: BTreeMap<u8, (usize, u64)> = BTreeMap::new();
        for cell in comp_cells {
            if let Some(rec) = self.cells.get(cell) {
                let entry = owned_counts.entry(rec.owner_id).or_insert((0, rec.owner_since_ms));
                entry.0 += 1;
                entry.1 = entry.1.min(rec.owner_since_ms);
            }
        }
        let dominant_old = owned_counts
            .into_iter()
            .max_by(|&(a_id, (a_n, _)), &(b_id, (b_n, _))| a_n.cmp(&b_n).then_with(|| b_id.cmp(&a_id)));
        let old_owner = dominant_old.map(|(id, _)| id);
        let old_since_ms = dominant_old.map_or(now_ms, |(_, (_, since))| since);

        let non_cap_yield = old_owner.is_some_and(|old| {
            self.players.get(&old).is_some_and(|p| !p.world_pop_capable) && !capable.is_empty()
        });

        // 1. Explicit priority owners (story host / sim-owner).
        if let Some(prio) = candidates
            .iter()
            .copied()
            .find(|id| self.priority_owners.contains(id) && self.is_healthy_candidate(*id))
        {
            let reason = if non_cap_yield && old_owner != Some(prio) {
                MigrationReason::RealPlayerPriority
            } else {
                MigrationReason::Initial
            };
            return (prio, reason);
        }

        // 2. Active wanted-chase priority.
        if let Some(wid) = self.wanted_owner
            && candidates.contains(&wid)
            && self.is_healthy_candidate(wid)
        {
            let reason = if old_owner == Some(wid) {
                MigrationReason::Initial
            } else if non_cap_yield {
                MigrationReason::RealPlayerPriority
            } else {
                MigrationReason::WantedPriority
            };
            return (wid, reason);
        }

        // Worst-case planar distance from `id` to every member in `comp` (a middle player in a
        // 3-player chain minimizes this so their engine covers all peers' streets).
        let max_dist_to_comp = |id: u8| -> f32 {
            let p = self.players[&id].pos;
            comp.iter()
                .map(|m| dist_xy(p, self.players[m].pos))
                .fold(0.0f32, f32::max)
        };

        // 3. Check incumbent stability (keep healthy incumbent unless stretched beyond single-engine
        //    reach and another healthy peer covers the cluster clearly better after dwell).
        let mut migrate_reason = if non_cap_yield {
            MigrationReason::RealPlayerPriority
        } else {
            MigrationReason::Initial
        };
        if let Some(curr) = old_owner
            && candidates.contains(&curr)
            && let Some(pcurr) = self.players.get(&curr)
        {
            let any_unblocked = candidates.iter().any(|&id| {
                let p = self.players[&id];
                !p.paused && !p.in_cutscene
            });
            if pcurr.paused {
                if !any_unblocked {
                    return (curr, MigrationReason::Initial);
                }
                migrate_reason = MigrationReason::OwnerPaused;
            } else if pcurr.in_cutscene {
                if !any_unblocked {
                    return (curr, MigrationReason::Initial);
                }
                migrate_reason = MigrationReason::OwnerCutscene;
            } else if pcurr.max_known_pool_pct() > OWNER_POOL_PRESSURE_PCT {
                migrate_reason = MigrationReason::OwnerPoolPressure;
            } else if !pcurr.fps_ok {
                migrate_reason = MigrationReason::OwnerLowFps;
            } else {
                let curr_reach = max_dist_to_comp(curr);
                if curr_reach <= FULL_SHARED_SCOPE_DIST_M
                    || now_ms.saturating_sub(old_since_ms) < OWNER_MIN_DWELL_MS
                {
                    return (curr, MigrationReason::Initial);
                }
                let clearly_better = candidates.iter().copied().any(|id| {
                    id != curr
                        && self.is_healthy_candidate(id)
                        && max_dist_to_comp(id) + OWNER_HYSTERESIS_M < curr_reach
                });
                if !clearly_better {
                    return (curr, MigrationReason::Initial);
                }
                migrate_reason = MigrationReason::CloserCandidate;
            }
        } else if old_owner.is_some() && !non_cap_yield {
            migrate_reason = if old_owner.is_some_and(|o| !self.players.contains_key(&o)) {
                MigrationReason::OwnerDisconnected
            } else {
                MigrationReason::OwnerLeftCell
            };
        }

        // 4. Pick healthiest candidate minimizing max distance to all cluster members (tie-break:
        //    first-in-cell, then lowest ID).
        if let Some(winner) = candidates
            .iter()
            .copied()
            .filter(|&id| self.is_healthy_candidate(id))
            .min_by(|&a, &b| {
                // Treat players within 20 m reach of each other as tied so first-in-cell / ID stability wins.
                let ra = max_dist_to_comp(a);
                let rb = max_dist_to_comp(b);
                let reach_cmp = if (ra - rb).abs() <= OWNER_HYSTERESIS_M {
                    std::cmp::Ordering::Equal
                } else {
                    ra.total_cmp(&rb)
                };
                let ea = self.presence.get(&a).map_or(u64::MAX, |p| p.entered_ms);
                let eb = self.presence.get(&b).map_or(u64::MAX, |p| p.entered_ms);
                reach_cmp.then_with(|| ea.cmp(&eb)).then_with(|| a.cmp(&b))
            })
        {
            return (winner, migrate_reason);
        }

        // 5. All-unhealthy fallback: preserve unblocked incumbent unless another unblocked peer
        //    provides genuine relief (>= 10% headroom or healthy FPS); if ALL peers are paused or
        //    in cutscene, stay on `curr` to prevent 1 Hz ping-pong!
        if let Some(curr) = old_owner
            && candidates.contains(&curr)
            && let Some(pcurr) = self.players.get(&curr)
        {
            let curr_blocked = pcurr.paused || pcurr.in_cutscene;
            let any_unblocked = candidates.iter().any(|&id| {
                let p = self.players[&id];
                !p.paused && !p.in_cutscene
            });
            if curr_blocked && !any_unblocked {
                return (curr, MigrationReason::Initial);
            }
            if !curr_blocked {
                let curr_pct = pcurr.max_known_pool_pct();
                let better = candidates
                    .iter()
                    .copied()
                    .filter(|&id| id != curr)
                    .filter(|&id| {
                        let p = self.players[&id];
                        if p.paused || p.in_cutscene {
                            return false;
                        }
                        if !pcurr.fps_ok && p.fps_ok {
                            return true;
                        }
                        if pcurr.fps_ok && !p.fps_ok {
                            return false;
                        }
                        p.max_known_pool_pct().saturating_add(OWNER_POOL_FALLBACK_MARGIN_PCT) <= curr_pct
                    })
                    .min_by(|&a, &b| {
                        self.players[&a]
                            .max_known_pool_pct()
                            .cmp(&self.players[&b].max_known_pool_pct())
                            .then_with(|| a.cmp(&b))
                    });
                return match better {
                    Some(winner) => (winner, migrate_reason),
                    None => (curr, MigrationReason::Initial),
                };
            }
        }

        let fallback = candidates
            .iter()
            .copied()
            .min_by(|&a, &b| {
                let pa = self.players[&a];
                let pb = self.players[&b];
                let blocked_a = pa.paused || pa.in_cutscene;
                let blocked_b = pb.paused || pb.in_cutscene;
                blocked_a
                    .cmp(&blocked_b)
                    .then_with(|| (!pa.fps_ok).cmp(&!pb.fps_ok))
                    .then_with(|| pa.max_known_pool_pct().cmp(&pb.max_known_pool_pct()))
                    .then_with(|| a.cmp(&b))
            })
            .expect("cluster always has at least one member");
        (fallback, migrate_reason)
    }

    fn select_cell_owner(
        &self,
        cell: CellId,
        old_owner: Option<u8>,
        old_since_ms: u64,
        now_ms: u64,
        members: &[u8],
    ) -> (u8, MigrationReason) {
        // Population-capable peers (real game engines or explicit sim-owners) always outrank
        // non-population guests: whenever at least one capable peer is in scope, election is
        // restricted strictly to capable peers and any non-capable incumbent yields at once.
        let capable: Vec<u8> = members.iter().copied().filter(|id| self.players[id].world_pop_capable).collect();
        if !capable.is_empty() && capable.len() < members.len() {
            let (owner, reason) = self.select_cell_owner(cell, old_owner, old_since_ms, now_ms, &capable);
            let reason = match old_owner {
                Some(old) if old != owner && self.players.get(&old).is_some_and(|p| !p.world_pop_capable) => {
                    MigrationReason::RealPlayerPriority
                }
                _ => reason,
            };
            return (owner, reason);
        }

        // Priority lock (active story mission host, designated host, or explicit sim-owner).
        // Because any mixed real+guest member list was already narrowed strictly to `capable`
        // above, a non-population guest can never outrank a capable peer here, while all-synthetic
        // sessions still honor designated-host priority cleanly.
        if let Some(prio) = members
            .iter()
            .copied()
            .find(|id| self.priority_owners.contains(id) && self.is_healthy_candidate(*id))
        {
            return (prio, MigrationReason::Initial);
        }

        // Active wanted-chase priority: route cell authority to the healthy capable player
        // who raised active wanted stars so native police chase them directly.
        if let Some(wid) = self.wanted_owner
            && members.contains(&wid)
            && self.is_healthy_candidate(wid)
        {
            let reason = if old_owner == Some(wid) {
                MigrationReason::Initial
            } else {
                MigrationReason::WantedPriority
            };
            return (wid, reason);
        }

        let cell_center = cell.center();
        let dist_to_center = |id: u8| -> f32 {
            let p = self.players[&id].pos;
            let dx = p[0] - cell_center[0];
            let dy = p[1] - cell_center[1];
            (dx * dx + dy * dy).sqrt()
        };

        // Check if current owner can keep ownership (incumbent stability + 20 m hysteresis).
        let mut migrate_reason = MigrationReason::Initial;
        if let Some(curr) = old_owner {
            if let Some(p) = self.players.get(&curr) {
                if !members.contains(&curr) {
                    migrate_reason = MigrationReason::OwnerLeftCell;
                } else if p.paused {
                    let any_unblocked = members.iter().any(|&id| {
                        let m = self.players[&id];
                        !m.paused && !m.in_cutscene
                    });
                    if !any_unblocked {
                        return (curr, MigrationReason::Initial);
                    }
                    migrate_reason = MigrationReason::OwnerPaused;
                } else if p.in_cutscene {
                    let any_unblocked = members.iter().any(|&id| {
                        let m = self.players[&id];
                        !m.paused && !m.in_cutscene
                    });
                    if !any_unblocked {
                        return (curr, MigrationReason::Initial);
                    }
                    migrate_reason = MigrationReason::OwnerCutscene;
                } else if p.max_known_pool_pct() > OWNER_POOL_PRESSURE_PCT {
                    migrate_reason = MigrationReason::OwnerPoolPressure;
                } else if !p.fps_ok {
                    migrate_reason = MigrationReason::OwnerLowFps;
                } else {
                    let outside = cell.distance_outside_border(p.pos);
                    if outside <= OWNER_HYSTERESIS_M {
                        // Still inside the cell (or within the 20 m border hysteresis band).
                        return (curr, MigrationReason::Initial);
                    }
                    // Incumbent left the cell by > 20 m. If another healthy player is inside the
                    // cell, migrate immediately; otherwise require 20 m closer to center AND dwell.
                    let healthy_inside = members.iter().copied().any(|id| {
                        id != curr
                            && self.is_healthy_candidate(id)
                            && self.players[&id].cell() == cell
                    });
                    if healthy_inside {
                        migrate_reason = MigrationReason::OwnerLeftCell;
                    } else if now_ms.saturating_sub(old_since_ms) < OWNER_MIN_DWELL_MS {
                        return (curr, MigrationReason::Initial);
                    } else {
                        let curr_d = dist_to_center(curr);
                        let clearly_closer = members.iter().copied().any(|id| {
                            id != curr
                                && self.is_healthy_candidate(id)
                                && dist_to_center(id) + OWNER_HYSTERESIS_M < curr_d
                        });
                        if clearly_closer {
                            migrate_reason = MigrationReason::CloserCandidate;
                        } else {
                            return (curr, MigrationReason::Initial);
                        }
                    }
                }
            } else {
                migrate_reason = MigrationReason::OwnerDisconnected;
            }
        }

        // Pick best healthy candidate physically inside `cell` (first-in-cell, then lowest ID).
        let pick_best = |candidates: &[u8]| -> Option<u8> {
            candidates
                .iter()
                .copied()
                .min_by(|&a, &b| {
                    let ea = self.presence.get(&a).map_or(u64::MAX, |p| p.entered_ms);
                    let eb = self.presence.get(&b).map_or(u64::MAX, |p| p.entered_ms);
                    ea.cmp(&eb).then_with(|| a.cmp(&b))
                })
        };

        let healthy_inside: Vec<u8> = members
            .iter()
            .copied()
            .filter(|&id| self.is_healthy_candidate(id) && self.players[&id].cell() == cell)
            .collect();
        if let Some(winner) = pick_best(&healthy_inside) {
            return (winner, migrate_reason);
        }

        let healthy_scope: Vec<u8> = members
            .iter()
            .copied()
            .filter(|&id| self.is_healthy_candidate(id))
            .collect();
        // On initial activation of an unoccupied border cell, prefer a healthy
        // member who already owns cells in this coupled cluster so crossing a
        // 128 m cell seam does not flip ownership back and forth between peers.
        if old_owner.is_none()
            && let Some(winner) = healthy_scope
                .iter()
                .copied()
                .filter_map(|id| {
                    let owned = self.cells.values().filter(|r| r.owner_id == id).count();
                    (owned > 0).then_some((id, owned))
                })
                .max_by(|&(a_id, a_n), &(b_id, b_n)| {
                    a_n.cmp(&b_n)
                        .then_with(|| dist_to_center(b_id).total_cmp(&dist_to_center(a_id)))
                        .then_with(|| b_id.cmp(&a_id))
                })
                .map(|(id, _)| id)
        {
            return (winner, migrate_reason);
        }
        if let Some(winner) = healthy_scope.into_iter().min_by(|&a, &b| {
            dist_to_center(a)
                .total_cmp(&dist_to_center(b))
                .then_with(|| a.cmp(&b))
        }) {
            return (winner, migrate_reason);
        }

        // Fallback when every member is unhealthy: keep an unpaused, non-cutscene incumbent
        // unless another unblocked peer offers real relief (healthy FPS or >= 10% lower pool
        // occupancy), preventing dense-city ping-pong (`81%` vs `78%`) and world wiping.
        if let Some(curr) = old_owner
            && members.contains(&curr)
            && let Some(pcurr) = self.players.get(&curr)
            && !pcurr.paused
            && !pcurr.in_cutscene
        {
            let curr_pct = pcurr.max_known_pool_pct();
            let better = members
                .iter()
                .copied()
                .filter(|&id| id != curr)
                .filter(|&id| {
                    let p = self.players[&id];
                    if p.paused || p.in_cutscene {
                        return false;
                    }
                    if !pcurr.fps_ok && p.fps_ok {
                        return true;
                    }
                    if pcurr.fps_ok && !p.fps_ok {
                        return false;
                    }
                    p.max_known_pool_pct().saturating_add(OWNER_POOL_FALLBACK_MARGIN_PCT) <= curr_pct
                })
                .min_by(|&a, &b| {
                    self.players[&a]
                        .max_known_pool_pct()
                        .cmp(&self.players[&b].max_known_pool_pct())
                        .then_with(|| a.cmp(&b))
                });
            return match better {
                Some(winner) => (winner, migrate_reason),
                None => (curr, MigrationReason::Initial),
            };
        }

        let fallback = members
            .iter()
            .copied()
            .min_by(|&a, &b| {
                let pa = self.players[&a];
                let pb = self.players[&b];
                let blocked_a = pa.paused || pa.in_cutscene;
                let blocked_b = pb.paused || pb.in_cutscene;
                blocked_a
                    .cmp(&blocked_b)
                    .then_with(|| (!pa.fps_ok).cmp(&!pb.fps_ok))
                    .then_with(|| pa.max_known_pool_pct().cmp(&pb.max_known_pool_pct()))
                    .then_with(|| a.cmp(&b))
            })
            .expect("active cell always has at least one member");
        (fallback, migrate_reason)
    }

    /// Registers a new world entity owned by `owner_id` and returns its canonical ID.
    ///
    /// Returns `None` if `owner_id` is unknown or does not own the entity's cell.
    pub fn register_entity(
        &mut self,
        owner_id: u8,
        spec: WorldEntitySpec,
        now_ms: u64,
    ) -> Option<WorldEntityId> {
        if !self.players.contains_key(&owner_id) {
            return None;
        }
        let cell = CellId::from_pos(spec.pos);
        if let Some(rec) = self.cells.get(&cell) {
            if rec.owner_id != owner_id {
                return None;
            }
        } else if !self.cells.values().any(|r| r.owner_id == owner_id) {
            return None;
        }
        let id = self.alloc_entity_id();
        self.despawn_reasons.remove(&id);
        let mut ent = WorldEntity {
            id,
            entity_gen: spec.entity_gen.max(1),
            kind: spec.kind,
            owner_id,
            model: spec.model,
            pos: spec.pos,
            vel: spec.vel,
            heading: spec.heading,
            vehicle_net_id: spec.vehicle_net_id,
            parent_is_shared_veh: spec.parent_is_shared_veh,
            seat_index: spec.seat_index,
            in_combat: spec.in_combat,
            flags: spec.flags,
            priority_tier: 0,
            tier: SyncTier::Tier2,
            registered_ms: now_ms,
            last_updated_ms: now_ms,
            last_present_ms: now_ms,
            missed_manifests: 0,
            handover_until_ms: None,
        };
        ent.tier = ent.base_tier();
        self.entities.insert(id, ent);
        Some(id)
    }

    /// Updates an existing entity's kinematics/state (owner-only).
    #[allow(clippy::too_many_arguments)]
    pub fn update_entity(
        &mut self,
        owner_id: u8,
        id: WorldEntityId,
        pos: [f32; 3],
        vel: [f32; 3],
        heading: f32,
        vehicle_net_id: Option<WorldEntityId>,
        seat_index: i8,
        in_combat: bool,
        now_ms: u64,
    ) -> bool {
        let cell = CellId::from_pos(pos);
        if let Some(rec) = self.cells.get(&cell) {
            if rec.owner_id != owner_id {
                return false;
            }
        } else if !self.cells.values().any(|r| r.owner_id == owner_id) {
            return false;
        }
        let Some(ent) = self.entities.get_mut(&id) else {
            return false;
        };
        if ent.owner_id != owner_id {
            return false;
        }
        ent.pos = pos;
        ent.vel = vel;
        ent.heading = heading;
        ent.vehicle_net_id = vehicle_net_id;
        ent.seat_index = seat_index;
        ent.in_combat = in_combat;
        ent.tier = ent.base_tier();
        ent.last_updated_ms = now_ms;
        ent.last_present_ms = now_ms;
        ent.missed_manifests = 0;
        ent.handover_until_ms = None;
        true
    }

    /// Updates extended metadata fields (`entity_gen`, `flags`, `parent_is_shared_veh`, `model`)
    /// after [`update_entity`] succeeds.
    pub fn update_entity_meta(
        &mut self,
        id: WorldEntityId,
        entity_gen: u16,
        flags: u16,
        parent_is_shared_veh: bool,
        model: u64,
    ) {
        if let Some(ent) = self.entities.get_mut(&id) {
            if entity_gen != 0 {
                ent.entity_gen = entity_gen;
            }
            ent.flags = flags;
            ent.parent_is_shared_veh = parent_is_shared_veh;
            if model != 0 && ent.model == 0 {
                ent.model = model;
            }
        }
    }

    /// Removes a world entity from the registry with an explicit [`pop_despawn_reason`] code.
    pub fn remove_entity_with_reason(&mut self, owner_id: u8, id: WorldEntityId, reason: u8) -> bool {
        if owner_id == 0 || self.entities.get(&id).is_some_and(|e| e.owner_id == owner_id) {
            let removed = self.entities.remove(&id);
            if let Some(ent) = removed {
                self.despawn_reasons.insert(id, reason);
                if ent.kind.is_vehicle() {
                    let detached = self.detach_vehicle_occupants(id, false);
                    self.detached_occupants.extend(detached);
                }
                return true;
            }
        }
        false
    }

    /// Removes a world entity from the registry (owner-only or server forced if `owner_id == 0`).
    pub fn remove_entity(&mut self, owner_id: u8, id: WorldEntityId) -> bool {
        self.remove_entity_with_reason(owner_id, id, pop_despawn_reason::EXPLICIT_OWNER)
    }

    fn alloc_entity_id(&mut self) -> WorldEntityId {
        for _ in 0..65_000 {
            let id = self.next_entity_id.clamp(1, 65_000);
            self.next_entity_id = if id >= 65_000 { 1 } else { id + 1 };
            if !self.entities.contains_key(&id) && !self.any_recipient_knows(id) {
                return id;
            }
        }
        1
    }

    /// Plans the exact ordered list of [`WorldWireOp`]s to send to `recipient_id`
    /// at `now_ms`, enforcing:
    /// - Zero cross-sync for solo players or `PopulationProfile::Off`
    /// - Scope-exit despawns (`> 190 m`)
    /// - Delta suppression and Tier 1/2 cadences
    /// - Anti-crash spawn ramp pacing (`1 ped / 350 ms`, `1 vehicle / 450 ms`)
    /// - Dynamic pool-pressure cap scaling (`>= 60 %`) and hard halt (`>= 78 %`)
    /// - Priority ordering (`Mission > Police > Combat > Driver > Traffic > Calm`)
    /// - Linked occupant ordering (vehicles always precede their drivers/passengers)
    pub fn plan_recipient_ops(&mut self, recipient_id: u8, now_ms: u64) -> Vec<WorldWireOp> {
        if self.profile.is_full() {
            return self.plan_recipient_ops_full(recipient_id, now_ms);
        }
        let Some(&recip_player) = self.players.get(&recipient_id) else {
            return Vec::new();
        };
        let mut ops = Vec::new();
        let is_solo = self.is_player_solo(recipient_id);
        let (base_veh_cap, base_ped_cap) = self.profile.caps();

        // 1. Scope-exit / profile-off / solo despawns.
        let recip_state = self.recipients.entry(recipient_id).or_default();
        if self.profile == PopulationProfile::Off || is_solo {
            let stale: Vec<WorldEntityId> = recip_state.known.keys().copied().collect();
            for id in stale {
                recip_state.known.remove(&id);
                ops.push(WorldWireOp::Despawn { id });
            }
            return ops;
        }

        let mut despawn_ids = Vec::new();
        for &id in recip_state.known.keys() {
            let keep = self.entities.get(&id).is_some_and(|e| {
                e.owner_id != recipient_id && dist_xy(e.pos, recip_player.pos) <= SCOPE_EXIT_DIST_M
            });
            if !keep {
                despawn_ids.push(id);
            }
        }
        for id in despawn_ids {
            recip_state.known.remove(&id);
            ops.push(WorldWireOp::Despawn { id });
        }

        // 2. Delta-suppressed updates for already-spawned entities.
        let known_ids: Vec<WorldEntityId> = recip_state.known.keys().copied().collect();
        for id in known_ids {
            let Some(ent) = self.entities.get(&id) else { continue };
            let Some(last) = recip_state.known.get_mut(&id) else { continue };
            let d = dist_xy(ent.pos, recip_player.pos);
            let eff_tier = if d <= TIER1_PROXIMITY_M {
                SyncTier::Tier1
            } else {
                ent.tier
            };
            let elapsed = now_ms.saturating_sub(last.last_sent_ms);
            if elapsed < eff_tier.interval_ms() {
                continue;
            }
            let pos_moved = dist_3d(ent.pos, last.pos) >= POS_EPSILON_M;
            let vel_changed = dist_3d(ent.vel, last.vel) >= VEL_EPSILON_MPS;
            let heading_changed = angle_diff(ent.heading, last.heading) >= HEADING_EPSILON_RAD;
            let meta_changed = ent.vehicle_net_id != last.vehicle_net_id
                || ent.seat_index != last.seat_index
                || ent.in_combat != last.in_combat;
            let keepalive = elapsed >= DELTA_KEEPALIVE_MS;

            if pos_moved || vel_changed || heading_changed || meta_changed || keepalive {
                *last = LastSentEntity {
                    pos: ent.pos,
                    vel: ent.vel,
                    heading: ent.heading,
                    vehicle_net_id: ent.vehicle_net_id,
                    seat_index: ent.seat_index,
                    in_combat: ent.in_combat,
                    flags: ent.flags,
                    kind: ent.kind,
                    last_sent_ms: now_ms,
                    last_model_ms: last.last_model_ms,
                    model_sends: last.model_sends,
                };
                ops.push(WorldWireOp::Update {
                    id: ent.id,
                    pos: ent.pos,
                    vel: ent.vel,
                    heading: ent.heading,
                    vehicle_net_id: ent.vehicle_net_id,
                    seat_index: ent.seat_index,
                    in_combat: ent.in_combat,
                    tier: eff_tier,
                });
            }
        }

        // 3. Priority-ordered, ramp-paced new entity spawns.
        let target_veh_cap =
            PopulationProfile::effective_cap(base_veh_cap, recip_player.veh_pool_pct, recip_player.fps_ok);
        let target_ped_cap =
            PopulationProfile::effective_cap(base_ped_cap, recip_player.ped_pool_pct, recip_player.fps_ok);

        let ped_interval = if recip_player.fps_ok {
            PED_SPAWN_INTERVAL_MS
        } else {
            PED_SPAWN_INTERVAL_MS * 2
        };
        let veh_interval = if recip_player.fps_ok {
            VEH_SPAWN_INTERVAL_MS
        } else {
            VEH_SPAWN_INTERVAL_MS * 2
        };

        let mut cur_veh = recip_state.known.values().filter(|e| e.kind.is_vehicle()).count();
        let mut cur_ped = recip_state.known.values().filter(|e| e.kind.is_ped()).count();

        let occupied_vehicles: BTreeSet<WorldEntityId> = self
            .entities
            .values()
            .filter(|e| e.kind.is_ped())
            .filter_map(|e| e.vehicle_net_id)
            .collect();

        let mut candidates: Vec<(u8, f32, WorldEntityId)> = self
            .entities
            .values()
            .filter(|e| {
                e.owner_id != recipient_id
                    && !recip_state.known.contains_key(&e.id)
                    && dist_xy(e.pos, recip_player.pos) <= SHARED_SCOPE_DIST_M
            })
            .map(|e| {
                (
                    e.priority_rank_with_driver(occupied_vehicles.contains(&e.id)),
                    dist_xy(e.pos, recip_player.pos),
                    e.id,
                )
            })
            .collect();

        candidates.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        let veh_timer_ready = |state: &RecipientSyncState| -> bool {
            target_veh_cap > 0
                && state
                    .last_veh_spawn_ms
                    .is_none_or(|t| now_ms.saturating_sub(t) >= veh_interval)
        };
        let can_spawn_veh = |state: &RecipientSyncState, cur: usize| -> bool {
            cur < target_veh_cap && veh_timer_ready(state)
        };
        let can_spawn_ped = |state: &RecipientSyncState, cur: usize| -> bool {
            cur < target_ped_cap
                && state
                    .last_ped_spawn_ms
                    .is_none_or(|t| now_ms.saturating_sub(t) >= ped_interval)
        };
        let find_evictable_parked_car =
            |state: &RecipientSyncState, entities: &BTreeMap<WorldEntityId, WorldEntity>| -> Option<WorldEntityId> {
                state
                    .known
                    .keys()
                    .copied()
                    .filter(|kid| {
                        let Some(ke) = entities.get(kid) else { return false };
                        ke.kind == WorldEntityKind::TrafficVehicle
                            && !ke.is_moving_traffic()
                            && !occupied_vehicles.contains(kid)
                            && !state.known.values().any(|s| s.kind.is_ped() && s.vehicle_net_id == Some(*kid))
                    })
                    .max_by(|a, b| {
                        let da = entities.get(a).map_or(0.0, |e| dist_xy(e.pos, recip_player.pos));
                        let db = entities.get(b).map_or(0.0, |e| dist_xy(e.pos, recip_player.pos));
                        da.total_cmp(&db).then_with(|| a.cmp(b))
                    })
            };

        for (_, _, id) in candidates {
            if recip_state.known.contains_key(&id) {
                continue;
            }
            let Some(ent) = self.entities.get(&id).cloned() else {
                continue;
            };

            if ent.kind.is_vehicle() {
                let veh_rank = ent.priority_rank_with_driver(occupied_vehicles.contains(&ent.id));
                if cur_veh >= target_veh_cap
                    && veh_rank < 6
                    && veh_timer_ready(recip_state)
                    && let Some(evict_id) = find_evictable_parked_car(recip_state, &self.entities)
                {
                    recip_state.known.remove(&evict_id);
                    cur_veh = cur_veh.saturating_sub(1);
                    ops.push(WorldWireOp::Despawn { id: evict_id });
                }
                if !can_spawn_veh(recip_state, cur_veh) {
                    continue;
                }
                recip_state.last_veh_spawn_ms = Some(now_ms);
                recip_state.known.insert(id, snapshot_from_entity(&ent, now_ms));
                cur_veh += 1;
                ops.push(WorldWireOp::Spawn(ent));
            } else {
                // Linked occupant invariant: NEVER send a ped whose vehicle is not yet spawned!
                if let Some(vid) = ent.vehicle_net_id
                    && !recip_state.known.contains_key(&vid)
                {
                    let Some(veh) = self.entities.get(&vid).cloned() else {
                        // Referenced vehicle does not exist in registry; defer ped.
                        continue;
                    };
                    let veh_rank = veh
                        .priority_rank_with_driver(true)
                        .min(ent.priority_rank_with_driver(false));
                    if cur_veh >= target_veh_cap
                        && veh_rank < 6
                        && veh_timer_ready(recip_state)
                        && let Some(evict_id) = find_evictable_parked_car(recip_state, &self.entities)
                    {
                        recip_state.known.remove(&evict_id);
                        cur_veh = cur_veh.saturating_sub(1);
                        ops.push(WorldWireOp::Despawn { id: evict_id });
                    }
                    if !can_spawn_veh(recip_state, cur_veh) {
                        // Vehicle ramp budget or pool cap blocks spawning the vehicle right now.
                        continue;
                    }
                    // Promote and spawn the linked vehicle FIRST.
                    recip_state.last_veh_spawn_ms = Some(now_ms);
                    recip_state.known.insert(vid, snapshot_from_entity(&veh, now_ms));
                    cur_veh += 1;
                    ops.push(WorldWireOp::Spawn(veh));
                }

                if !can_spawn_ped(recip_state, cur_ped) {
                    continue;
                }
                recip_state.last_ped_spawn_ms = Some(now_ms);
                recip_state.known.insert(id, snapshot_from_entity(&ent, now_ms));
                cur_ped += 1;
                ops.push(WorldWireOp::Spawn(ent));
            }
        }

        ops
    }

    /// Full-pool (`PopulationProfile::Full`) census & 4-tier WDRR planner:
    ///
    /// - Separates full-pool Census Registration (`<= 768 vehs / 640 peds`, zero artificial
    ///   `12/36/192/96` clipping!) from safe Guest materialization.
    /// - Never drops registered entities for waiting a rotation turn (`only` explicit removal,
    ///   ownership change, or `> 190 m` scope exit).
    /// - Enforces strict per-tick datagram budgets (`<= 3` veh + `<= 3` ped datagrams/tick,
    ///   backing off to `1+1` under severe recipient pool/pending pressure without evicting).
    /// - Guarantees linked-occupant invariant (`PopVeh` always registers before its seated peds,
    ///   while `PARENT_SHARED_VEH` peds admit immediately).
    fn plan_recipient_ops_full(&mut self, recipient_id: u8, now_ms: u64) -> Vec<WorldWireOp> {
        let Some(&recip_player) = self.players.get(&recipient_id) else {
            return Vec::new();
        };
        let mut ops = Vec::new();
        let is_solo = self.is_player_solo(recipient_id);
        let recip_state = self.recipients.entry(recipient_id).or_default();

        if is_solo {
            let stale: Vec<WorldEntityId> = recip_state.known.keys().copied().collect();
            for id in stale {
                recip_state.known.remove(&id);
                recip_state.veh_sched.remove(id as u16);
                recip_state.ped_sched.remove(id as u16);
                ops.push(WorldWireOp::Despawn { id });
            }
            let far_remote = self.entities.values().filter(|e| e.owner_id != recipient_id).count();
            recip_state.pending_registration = 0;
            recip_state.deferred_far_invisible = far_remote.min(usize::from(u16::MAX)) as u16;
            recip_state.deferred_capacity_cap = 0;
            recip_state.pressure_throttled = 0;
            return ops;
        }

        // 1. Explicit removals, self-owned entities, or > FULL_STREAM_EXIT_M (320 m) stream-window exits.
        //    Entities beyond `FULL_STREAM_EXIT_M` stay registered in `self.entities` globally,
        //    but despawn from this recipient's stream so invisible traffic never saturates UDP.
        let mut despawn_ids = Vec::new();
        for &id in recip_state.known.keys() {
            let keep = self.entities.get(&id).is_some_and(|e| {
                e.owner_id != recipient_id && dist_xy(e.pos, recip_player.pos) <= FULL_STREAM_EXIT_M
            });
            if !keep {
                despawn_ids.push(id);
            }
        }
        for id in despawn_ids {
            recip_state.known.remove(&id);
            recip_state.veh_sched.remove(id as u16);
            recip_state.ped_sched.remove(id as u16);
            ops.push(WorldWireOp::Despawn { id });
        }

        let severe_pressure = !recip_player.fps_ok
            || recip_player.pending_veh_used >= FULL_PRESSURE_PENDING_VEH
            || (recip_player.veh_pool_pct != POOL_PCT_UNKNOWN && recip_player.veh_pool_pct >= RECIPIENT_HALT_POOL_PCT)
            || (recip_player.ped_pool_pct != POOL_PCT_UNKNOWN && recip_player.ped_pool_pct >= RECIPIENT_HALT_POOL_PCT);
        let veh_datagrams = if severe_pressure { 1 } else { MAX_POP_VEH_DATAGRAMS_PER_TICK };
        let ped_datagrams = if severe_pressure { 1 } else { MAX_POP_PED_DATAGRAMS_PER_TICK };

        let occupied_vehicles: BTreeSet<WorldEntityId> = self
            .entities
            .values()
            .filter(|e| e.kind.is_ped() && !e.parent_is_shared_veh)
            .filter_map(|e| e.vehicle_net_id)
            .collect();

        // 2. Vehicles FIRST via 4-tier Weighted Deficit Round-Robin with bounded corridor anticipation
        //    and closing-speed approach urgency (approaching traffic registers & updates before rear parked cars).
        let lead_anchor = forward_lead_anchor(recip_player.pos, recip_player.vel);
        let mut cur_veh = recip_state.known.values().filter(|e| e.kind.is_vehicle()).count();
        let mut veh_cands = Vec::new();
        let mut pending_reg: u16 = 0;
        let mut deferred_far: u16 = 0;
        let mut deferred_cap: u16 = 0;

        for ent in self.entities.values().filter(|e| e.kind.is_vehicle() && e.owner_id != recipient_id) {
            let known = recip_state.known.get(&ent.id);
            let d = dist_xy(ent.pos, recip_player.pos);
            let speed = ent.speed_xy();
            let pop_kind = match ent.kind {
                WorldEntityKind::PoliceVehicle => PopVehKind::Police,
                WorldEntityKind::MissionVehicle => PopVehKind::MissionLocked,
                _ => PopVehKind::Ambient,
            };
            let is_moving_or_critical = speed >= MOVING_TRAFFIC_SPEED_MPS
                || pop_kind != PopVehKind::Ambient
                || (ent.flags & (vflag::POLICE_UNIT | vflag::SIRENS | vflag::MISSION_LOCKED)) != 0;
            let in_forward_corridor = is_moving_or_critical
                && d <= FULL_CORRIDOR_ADMIT_MAX_M
                && lead_anchor.is_some_and(|la| dist_xy(ent.pos, la) <= FULL_STREAM_ADMIT_M);
            if known.is_none() {
                if d > FULL_STREAM_ADMIT_M && !in_forward_corridor {
                    deferred_far = deferred_far.saturating_add(1);
                    continue;
                }
                if cur_veh >= MAX_POP_VEHS {
                    deferred_cap = deferred_cap.saturating_add(1);
                    continue;
                }
            }
            let discrete_edge = known.is_some_and(|last| {
                ((ent.flags ^ last.flags) & (vflag::SIRENS | vflag::POLICE_UNIT | vflag::MISSION_LOCKED)) != 0
            });
            let occupied = occupied_vehicles.contains(&ent.id);
            let is_parked = !is_moving_or_critical && !occupied && (ent.flags & vflag::ENGINE_ON) == 0;
            let closing_mps = closing_speed_xy(recip_player.pos, recip_player.vel, ent.pos, ent.vel);
            let eff_d = vehicle_corridor_urgency_m(recip_player.pos, recip_player.vel, ent.pos, ent.vel, is_parked);
            let base_tier = classify_veh_tier(d, speed, pop_kind, ent.flags, discrete_edge);
            let tier = prioritize_veh_tier_with_approach(
                base_tier,
                d,
                speed,
                closing_mps,
                pop_kind,
                ent.flags,
                occupied,
                discrete_edge,
            );
            let est_bytes = if known.is_none_or(|k| k.model_sends < 2 || now_ms.saturating_sub(k.last_model_ms) >= 2_000) {
                45
            } else {
                33
            };
            veh_cands.push(RotationCandidate {
                net_id: ent.id as u16,
                tier,
                dist_m: eff_d,
                urgent: discrete_edge,
                est_bytes,
            });
            if known.is_none() {
                pending_reg = pending_reg.saturating_add(1);
            }
        }

        let picked_vehs = recip_state.veh_sched.select_batch(
            now_ms,
            &veh_cands,
            veh_datagrams,
            MAX_POP_VEH_BATCH,
            MAX_POP_BATCH_BODY_BYTES,
        );
        let tier_by_veh: BTreeMap<u16, PopTier> = veh_cands.iter().map(|c| (c.net_id, c.tier)).collect();

        for vid16 in picked_vehs {
            let id = WorldEntityId::from(vid16);
            let Some(ent) = self.entities.get_mut(&id) else { continue };
            let tier = tier_by_veh.get(&vid16).copied().unwrap_or(PopTier::Tier2);
            ent.priority_tier = tier.as_u8();
            let eff_sync = if tier == PopTier::Tier0 { SyncTier::Tier1 } else { SyncTier::Tier2 };

            if let Some(last) = recip_state.known.get_mut(&id) {
                *last = LastSentEntity {
                    pos: ent.pos,
                    vel: ent.vel,
                    heading: ent.heading,
                    vehicle_net_id: None,
                    seat_index: 0,
                    in_combat: false,
                    flags: ent.flags,
                    kind: ent.kind,
                    last_sent_ms: now_ms,
                    last_model_ms: last.last_model_ms,
                    model_sends: last.model_sends,
                };
                ops.push(WorldWireOp::Update {
                    id: ent.id,
                    pos: ent.pos,
                    vel: ent.vel,
                    heading: ent.heading,
                    vehicle_net_id: None,
                    seat_index: 0,
                    in_combat: false,
                    tier: eff_sync,
                });
            } else if cur_veh < MAX_POP_VEHS {
                recip_state.known.insert(id, snapshot_from_entity(ent, now_ms));
                cur_veh += 1;
                pending_reg = pending_reg.saturating_sub(1);
                ops.push(WorldWireOp::Spawn(ent.clone()));
            }
        }

        // 3. Pedestrians SECOND via 4-tier Weighted Deficit Round-Robin.
        let mut cur_ped = recip_state.known.values().filter(|e| e.kind.is_ped()).count();
        let mut ped_cands = Vec::new();

        for ent in self.entities.values().filter(|e| e.kind.is_ped() && e.owner_id != recipient_id) {
            let known = recip_state.known.get(&ent.id);
            let d = dist_xy(ent.pos, recip_player.pos);
            let linked_corridor_occupant = !ent.parent_is_shared_veh
                && ent.vehicle_net_id.is_some_and(|vid| recip_state.known.contains_key(&vid))
                && d <= FULL_CORRIDOR_ADMIT_MAX_M;
            if known.is_none() {
                if d > FULL_STREAM_ADMIT_M && !linked_corridor_occupant {
                    deferred_far = deferred_far.saturating_add(1);
                    continue;
                }
                if cur_ped >= MAX_POP_PEDS {
                    deferred_cap = deferred_cap.saturating_add(1);
                    continue;
                }
            }
            // Linked-occupant invariant: wait until parent PopVeh is registered on this recipient
            // (shared-vehicle parents are tracked independently via `PARENT_SHARED_VEH`).
            if known.is_none()
                && !ent.parent_is_shared_veh
                && let Some(vid) = ent.vehicle_net_id
                && !recip_state.known.contains_key(&vid)
            {
                pending_reg = pending_reg.saturating_add(1);
                continue;
            }
            let speed = ent.speed_xy();
            let pop_kind = match ent.kind {
                WorldEntityKind::PoliceNpc => PopPedKind::Police,
                WorldEntityKind::MissionNpc => PopPedKind::MissionHostile,
                _ if ent.in_combat => PopPedKind::Combat,
                _ => PopPedKind::Ambient,
            };
            let discrete_edge = known.is_some_and(|last| {
                ent.vehicle_net_id != last.vehicle_net_id
                    || ent.seat_index != last.seat_index
                    || ent.in_combat != last.in_combat
                    || ((ent.flags ^ last.flags)
                        & (pop_pflag::DEAD | pop_pflag::COMBAT | pop_pflag::RAGDOLL | pop_pflag::IN_VEH))
                        != 0
            });
            let tier = classify_ped_tier(d, speed, pop_kind, ent.flags, discrete_edge);
            let seated_compact = ent.vehicle_net_id.is_some() && (ent.flags & pop_pflag::IN_VEH != 0);
            let model_due = known.is_none_or(|k| k.model_sends < 2 || now_ms.saturating_sub(k.last_model_ms) >= 2_000);
            let est_bytes = if seated_compact && !model_due {
                18
            } else if seated_compact {
                26
            } else if model_due {
                46
            } else {
                34
            };
            ped_cands.push(RotationCandidate {
                net_id: ent.id as u16,
                tier,
                dist_m: d,
                urgent: discrete_edge,
                est_bytes,
            });
            if known.is_none() {
                pending_reg = pending_reg.saturating_add(1);
            }
        }

        let picked_peds = recip_state.ped_sched.select_batch(
            now_ms,
            &ped_cands,
            ped_datagrams,
            MAX_POP_PED_BATCH,
            MAX_POP_BATCH_BODY_BYTES,
        );
        let tier_by_ped: BTreeMap<u16, PopTier> = ped_cands.iter().map(|c| (c.net_id, c.tier)).collect();

        for pid16 in picked_peds {
            let id = WorldEntityId::from(pid16);
            let Some(ent) = self.entities.get_mut(&id) else { continue };
            let tier = tier_by_ped.get(&pid16).copied().unwrap_or(PopTier::Tier2);
            ent.priority_tier = tier.as_u8();
            let eff_sync = if tier == PopTier::Tier0 { SyncTier::Tier1 } else { SyncTier::Tier2 };

            if let Some(last) = recip_state.known.get_mut(&id) {
                *last = LastSentEntity {
                    pos: ent.pos,
                    vel: ent.vel,
                    heading: ent.heading,
                    vehicle_net_id: ent.vehicle_net_id,
                    seat_index: ent.seat_index,
                    in_combat: ent.in_combat,
                    flags: ent.flags,
                    kind: ent.kind,
                    last_sent_ms: now_ms,
                    last_model_ms: last.last_model_ms,
                    model_sends: last.model_sends,
                };
                ops.push(WorldWireOp::Update {
                    id: ent.id,
                    pos: ent.pos,
                    vel: ent.vel,
                    heading: ent.heading,
                    vehicle_net_id: ent.vehicle_net_id,
                    seat_index: ent.seat_index,
                    in_combat: ent.in_combat,
                    tier: eff_sync,
                });
            } else if cur_ped < MAX_POP_PEDS {
                recip_state.known.insert(id, snapshot_from_entity(ent, now_ms));
                cur_ped += 1;
                pending_reg = pending_reg.saturating_sub(1);
                ops.push(WorldWireOp::Spawn(ent.clone()));
            }
        }

        recip_state.pending_registration = pending_reg;
        recip_state.deferred_far_invisible = deferred_far;
        recip_state.deferred_capacity_cap = deferred_cap;
        if severe_pressure {
            recip_state.pressure_throttled = recip_state.pressure_throttled.saturating_add(1);
        }
        ops
    }
}

fn snapshot_from_entity(e: &WorldEntity, now_ms: u64) -> LastSentEntity {
    LastSentEntity {
        pos: e.pos,
        vel: e.vel,
        heading: e.heading,
        vehicle_net_id: e.vehicle_net_id,
        seat_index: e.seat_index,
        in_combat: e.in_combat,
        flags: e.flags,
        kind: e.kind,
        last_sent_ms: now_ms,
        last_model_ms: now_ms,
        model_sends: 1,
    }
}

/// Refines a vehicle's scheduling tier so police, mission, sirens, discrete edges,
/// active moving traffic (`speed >= MOVING_TRAFFIC_SPEED_MPS`), and occupied vehicles
/// strictly outrank empty stationary parked ambient cars without changing wire protocol.
pub fn prioritize_veh_tier(
    base: PopTier,
    dist_m: f32,
    speed_mps: f32,
    kind: PopVehKind,
    flags: u16,
    occupied: bool,
    discrete_edge: bool,
) -> PopTier {
    if discrete_edge
        || kind == PopVehKind::Police
        || kind == PopVehKind::MissionLocked
        || (flags & (vflag::POLICE_UNIT | vflag::SIRENS | vflag::MISSION_LOCKED)) != 0
    {
        return PopTier::Tier0;
    }
    let dist = if dist_m.is_finite() { dist_m.max(0.0) } else { f32::MAX };
    let moving = speed_mps.is_finite() && speed_mps >= MOVING_TRAFFIC_SPEED_MPS;
    let active_engine = (flags & vflag::ENGINE_ON) != 0 && (flags & vflag::HANDBRAKE) == 0;
    if moving {
        return if dist <= 55.0 { PopTier::Tier0 } else { base.min(PopTier::Tier1) };
    }
    if occupied {
        return base.min(PopTier::Tier1);
    }
    if active_engine {
        return base.min(PopTier::Tier2);
    }
    // Empty stationary parked ambient car: keep off 10 Hz Tier0 so moving traffic and police
    // hydrate and update first while parked cars remain retained via manifests and WDRR debt.
    if dist <= 35.0 { PopTier::Tier2 } else { PopTier::Tier3 }
}

/// Bounded velocity-projected lead anchor (`pos + vel_xy * 2.0 s`, max `40 m`) active only
/// when moving `>= 4 m/s`, giving oncoming road traffic earlier registration without expanding
/// radial scope behind/beside the player.
pub fn forward_lead_anchor(pos: [f32; 3], vel: [f32; 3]) -> Option<[f32; 3]> {
    let speed = vel[0].hypot(vel[1]);
    if !speed.is_finite() || speed < CORRIDOR_LEAD_MIN_SPEED_MPS || !pos.iter().all(|c| c.is_finite()) {
        return None;
    }
    let lead = (speed * CORRIDOR_LEAD_TIME_S).min(CORRIDOR_LEAD_MAX_M);
    Some([pos[0] + (vel[0] / speed) * lead, pos[1] + (vel[1] / speed) * lead, pos[2]])
}

/// Horizontal closing speed (m/s) between a recipient and a world entity (positive = closing).
pub fn closing_speed_xy(recip_pos: [f32; 3], recip_vel: [f32; 3], ent_pos: [f32; 3], ent_vel: [f32; 3]) -> f32 {
    let dx = ent_pos[0] - recip_pos[0];
    let dy = ent_pos[1] - recip_pos[1];
    let dxy = dx.hypot(dy);
    if !dxy.is_finite() || dxy <= 0.05 {
        return 0.0;
    }
    let ux = dx / dxy;
    let uy = dy / dxy;
    let rvx = if recip_vel[0].is_finite() { recip_vel[0] } else { 0.0 }
        - if ent_vel[0].is_finite() { ent_vel[0] } else { 0.0 };
    let rvy = if recip_vel[1].is_finite() { recip_vel[1] } else { 0.0 }
        - if ent_vel[1].is_finite() { ent_vel[1] } else { 0.0 };
    let c = rvx * ux + rvy * uy;
    if c.is_finite() { c } else { 0.0 }
}

/// Effective scheduling urgency distance (m; lower = registered/updated earlier) that rewards
/// actively closing oncoming traffic and mildly defers empty parked cars behind a moving player.
pub fn vehicle_corridor_urgency_m(
    recip_pos: [f32; 3],
    recip_vel: [f32; 3],
    ent_pos: [f32; 3],
    ent_vel: [f32; 3],
    is_parked: bool,
) -> f32 {
    let d = dist_xy(ent_pos, recip_pos);
    if !d.is_finite() {
        return f32::MAX;
    }
    let closing = closing_speed_xy(recip_pos, recip_vel, ent_pos, ent_vel);
    let mut eff = d;
    if closing > 2.0 {
        eff -= (closing * 1.6).min(55.0);
    }
    let rspeed = recip_vel[0].hypot(recip_vel[1]);
    if is_parked && rspeed.is_finite() && rspeed >= CORRIDOR_LEAD_MIN_SPEED_MPS && d > 0.05 {
        let fwd_dot = ((ent_pos[0] - recip_pos[0]) * recip_vel[0] + (ent_pos[1] - recip_pos[1]) * recip_vel[1])
            / (d * rspeed);
        if fwd_dot <= -0.15 {
            eff += 25.0;
        }
    }
    eff.max(0.0)
}

/// Extends [`prioritize_veh_tier`] with closing-speed approach promotion so fast oncoming traffic
/// entering the forward road corridor (`closing >= 10 m/s` inside `115 m`) immediately enters
/// `Tier0` (10 Hz) instead of waiting on `Tier1`/`Tier2` cadence.
#[allow(clippy::too_many_arguments)]
pub fn prioritize_veh_tier_with_approach(
    base: PopTier,
    dist_m: f32,
    speed_mps: f32,
    closing_mps: f32,
    kind: PopVehKind,
    flags: u16,
    occupied: bool,
    discrete_edge: bool,
) -> PopTier {
    let tier = prioritize_veh_tier(base, dist_m, speed_mps, kind, flags, occupied, discrete_edge);
    let moving = speed_mps.is_finite() && speed_mps >= MOVING_TRAFFIC_SPEED_MPS;
    if moving && closing_mps.is_finite() && closing_mps >= 10.0 && dist_m.is_finite() && dist_m <= 115.0 {
        return PopTier::Tier0;
    }
    if moving && closing_mps.is_finite() && closing_mps >= 5.0 && dist_m.is_finite() && dist_m <= FULL_CORRIDOR_ADMIT_MAX_M {
        return tier.min(PopTier::Tier1);
    }
    tier
}

fn dist_xy(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    (dx * dx + dy * dy).sqrt()
}

fn dist_3d(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn angle_diff(a: f32, b: f32) -> f32 {
    let mut d = (a - b) % std::f32::consts::TAU;
    if d > std::f32::consts::PI {
        d -= std::f32::consts::TAU;
    } else if d < -std::f32::consts::PI {
        d += std::f32::consts::TAU;
    }
    d.abs()
}

// ---- MTU-safe wire chunking (<= 1050 B) ----

#[cfg(test)]
const CHUNK_MAGIC: [u8; 2] = *b"W4";
#[cfg(test)]
const CHUNK_HEADER_BYTES: usize = 4;
#[cfg(test)]
const OP_SPAWN: u8 = 1;
#[cfg(test)]
const OP_UPDATE: u8 = 2;
#[cfg(test)]
const OP_DESPAWN: u8 = 3;

/// Packs an ordered slice of [`WorldWireOp`] into MTU-safe chunks where every
/// chunk is guaranteed `<= max_bytes` (clamped to [`MAX_WORLD_CHUNK_BYTES`]).
/// Preserves exact op ordering so linked vehicles remain ahead of occupants.
#[cfg(test)]
pub fn encode_world_chunks(ops: &[WorldWireOp], max_bytes: usize) -> Vec<Vec<u8>> {
    let limit = max_bytes.clamp(CHUNK_HEADER_BYTES + 50, MAX_WORLD_CHUNK_BYTES);
    if ops.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut buf = Vec::with_capacity(limit);
    let mut count: u16 = 0;

    let flush = |chunks: &mut Vec<Vec<u8>>, buf: &mut Vec<u8>, count: &mut u16| {
        if *count == 0 {
            return;
        }
        buf[2..4].copy_from_slice(&count.to_le_bytes());
        chunks.push(std::mem::take(buf));
        *count = 0;
    };

    for op in ops {
        let need = op.encoded_len();
        if count > 0 && buf.len() + need > limit {
            flush(&mut chunks, &mut buf, &mut count);
        }
        if buf.is_empty() {
            buf.extend_from_slice(&CHUNK_MAGIC);
            buf.extend_from_slice(&0u16.to_le_bytes());
        }
        write_op(&mut buf, op);
        count += 1;
    }
    flush(&mut chunks, &mut buf, &mut count);
    chunks
}

/// Default cadence (ms) for server-side zone ownership health summaries (2 minutes).
pub const ZONE_HEALTH_EVERY_MS: u64 = 120_000;

/// Session-wide zone ownership and vehicle-migration scorecard for `coop-server`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZoneHealthStats {
    started_ms: Option<u64>,
    last_report_ms: u64,
    pub initial: u32,
    pub left_cell: u32,
    pub closer: u32,
    pub cutscene: u32,
    pub pool_pressure: u32,
    pub paused: u32,
    pub low_fps: u32,
    pub disconnected: u32,
    pub real_priority: u32,
    pub wanted_priority: u32,
    pub veh_owner_changes: u32,
}

impl ZoneHealthStats {
    pub fn ensure_started(&mut self, now_ms: u64) {
        if self.started_ms.is_none() {
            self.started_ms = Some(now_ms);
            self.last_report_ms = now_ms;
        }
    }

    pub fn record_zone_change(&mut self, old_owner: Option<u8>, reason: MigrationReason, now_ms: u64) {
        self.ensure_started(now_ms);
        if old_owner.is_none() && reason == MigrationReason::Initial {
            self.initial = self.initial.saturating_add(1);
            return;
        }
        match reason {
            MigrationReason::Initial => self.initial = self.initial.saturating_add(1),
            MigrationReason::OwnerLeftCell => self.left_cell = self.left_cell.saturating_add(1),
            MigrationReason::CloserCandidate => self.closer = self.closer.saturating_add(1),
            MigrationReason::OwnerCutscene => self.cutscene = self.cutscene.saturating_add(1),
            MigrationReason::OwnerPoolPressure => self.pool_pressure = self.pool_pressure.saturating_add(1),
            MigrationReason::OwnerPaused => self.paused = self.paused.saturating_add(1),
            MigrationReason::OwnerLowFps => self.low_fps = self.low_fps.saturating_add(1),
            MigrationReason::OwnerDisconnected => self.disconnected = self.disconnected.saturating_add(1),
            MigrationReason::RealPlayerPriority => self.real_priority = self.real_priority.saturating_add(1),
            MigrationReason::WantedPriority => self.wanted_priority = self.wanted_priority.saturating_add(1),
        }
    }

    pub fn record_veh_owner_change(&mut self, now_ms: u64) {
        self.ensure_started(now_ms);
        self.veh_owner_changes = self.veh_owner_changes.saturating_add(1);
    }

    /// Total non-initial zone ownership migrations across the session.
    pub fn total_migrations(&self) -> u32 {
        self.left_cell
            .saturating_add(self.closer)
            .saturating_add(self.cutscene)
            .saturating_add(self.pool_pressure)
            .saturating_add(self.paused)
            .saturating_add(self.low_fps)
            .saturating_add(self.disconnected)
            .saturating_add(self.real_priority)
            .saturating_add(self.wanted_priority)
    }

    pub fn format_report(&self, kind: &str, now_ms: u64, players: usize, shared_vehs: usize) -> String {
        let elapsed_ms = self.started_ms.map_or(0, |s| now_ms.saturating_sub(s));
        let elapsed_min = elapsed_ms as f64 / 60_000.0;
        let rate_min = f64::from(self.total_migrations()) / (elapsed_ms.max(1_000) as f64 / 60_000.0);
        format!(
            "health [{kind} {elapsed_min:.1}m]: players={players} shared_vehs={shared_vehs} | \
             zone_migrations={} ({rate_min:.2}/min; left={} closer={} cutscene={} pool={} paused={} fps={} disc={} prio={} wanted={}) \
             init={} | veh_handoffs={}",
            self.total_migrations(),
            self.left_cell,
            self.closer,
            self.cutscene,
            self.pool_pressure,
            self.paused,
            self.low_fps,
            self.disconnected,
            self.real_priority,
            self.wanted_priority,
            self.initial,
            self.veh_owner_changes,
        )
    }

    pub fn poll_periodic(&mut self, now_ms: u64, players: usize, shared_vehs: usize) -> Option<String> {
        let started = self.started_ms?;
        if players == 0 || now_ms.saturating_sub(self.last_report_ms.max(started)) < ZONE_HEALTH_EVERY_MS {
            return None;
        }
        self.last_report_ms = now_ms;
        Some(self.format_report("periodic", now_ms, players, shared_vehs))
    }

    pub fn finish(&self, now_ms: u64, players: usize, shared_vehs: usize) -> Option<String> {
        self.started_ms?;
        Some(self.format_report("final", now_ms, players, shared_vehs))
    }
}

#[cfg(test)]
fn write_op(out: &mut Vec<u8>, op: &WorldWireOp) {
    match op {
        WorldWireOp::Spawn(e) => {
            out.push(OP_SPAWN);
            out.extend_from_slice(&e.id.to_le_bytes());
            out.push(e.kind as u8);
            out.push(e.owner_id);
            out.extend_from_slice(&e.model.to_le_bytes());
            for c in e.pos {
                out.extend_from_slice(&c.to_le_bytes());
            }
            for c in e.vel {
                out.extend_from_slice(&c.to_le_bytes());
            }
            out.extend_from_slice(&e.heading.to_le_bytes());
            out.extend_from_slice(&e.vehicle_net_id.unwrap_or(0).to_le_bytes());
            out.push(e.seat_index as u8);
            out.push(u8::from(e.in_combat));
            out.push(e.tier as u8);
        }
        WorldWireOp::Update {
            id,
            pos,
            vel,
            heading,
            vehicle_net_id,
            seat_index,
            in_combat,
            tier,
        } => {
            out.push(OP_UPDATE);
            out.extend_from_slice(&id.to_le_bytes());
            for c in *pos {
                out.extend_from_slice(&c.to_le_bytes());
            }
            for c in *vel {
                out.extend_from_slice(&c.to_le_bytes());
            }
            out.extend_from_slice(&heading.to_le_bytes());
            out.extend_from_slice(&vehicle_net_id.unwrap_or(0).to_le_bytes());
            out.push(*seat_index as u8);
            out.push(u8::from(*in_combat));
            out.push(*tier as u8);
        }
        WorldWireOp::Despawn { id } => {
            out.push(OP_DESPAWN);
            out.extend_from_slice(&id.to_le_bytes());
        }
    }
}

/// Decodes one MTU-safe chunk produced by [`encode_world_chunks`].
#[cfg(test)]
pub fn decode_world_chunk(bytes: &[u8]) -> Result<Vec<WorldWireOp>, &'static str> {
    if bytes.len() < CHUNK_HEADER_BYTES || bytes[0..2] != CHUNK_MAGIC {
        return Err("invalid chunk header");
    }
    let expected = usize::from(u16::from_le_bytes([bytes[2], bytes[3]]));
    let mut pos = CHUNK_HEADER_BYTES;
    let mut ops = Vec::with_capacity(expected);

    let take = |pos: &mut usize, n: usize| -> Result<&[u8], &'static str> {
        let end = pos.checked_add(n).ok_or("overflow")?;
        if end > bytes.len() {
            return Err("truncated chunk");
        }
        let s = &bytes[*pos..end];
        *pos = end;
        Ok(s)
    };
    let read_u32 = |pos: &mut usize| -> Result<u32, &'static str> {
        Ok(u32::from_le_bytes(take(pos, 4)?.try_into().expect("4")))
    };
    let read_u64 = |pos: &mut usize| -> Result<u64, &'static str> {
        Ok(u64::from_le_bytes(take(pos, 8)?.try_into().expect("8")))
    };
    let read_f32 = |pos: &mut usize| -> Result<f32, &'static str> {
        let v = f32::from_le_bytes(take(pos, 4)?.try_into().expect("4"));
        if !v.is_finite() {
            return Err("non-finite float");
        }
        Ok(v)
    };

    for _ in 0..expected {
        let tag = take(&mut pos, 1)?[0];
        match tag {
            OP_SPAWN => {
                let id = read_u32(&mut pos)?;
                let kind = WorldEntityKind::from_u8(take(&mut pos, 1)?[0]).ok_or("bad kind")?;
                let owner_id = take(&mut pos, 1)?[0];
                let model = read_u64(&mut pos)?;
                let p = [read_f32(&mut pos)?, read_f32(&mut pos)?, read_f32(&mut pos)?];
                let v = [read_f32(&mut pos)?, read_f32(&mut pos)?, read_f32(&mut pos)?];
                let heading = read_f32(&mut pos)?;
                let raw_vid = read_u32(&mut pos)?;
                let vehicle_net_id = (raw_vid != 0).then_some(raw_vid);
                let seat_index = take(&mut pos, 1)?[0] as i8;
                let in_combat = take(&mut pos, 1)?[0] != 0;
                let tier = SyncTier::from_u8(take(&mut pos, 1)?[0]).ok_or("bad tier")?;
                ops.push(WorldWireOp::Spawn(WorldEntity {
                    id,
                    entity_gen: 1,
                    kind,
                    owner_id,
                    model,
                    pos: p,
                    vel: v,
                    heading,
                    vehicle_net_id,
                    parent_is_shared_veh: false,
                    seat_index,
                    in_combat,
                    flags: 0,
                    priority_tier: 0,
                    tier,
                    registered_ms: 0,
                    last_updated_ms: 0,
                    last_present_ms: 0,
                    missed_manifests: 0,
                    handover_until_ms: None,
                }));
            }
            OP_UPDATE => {
                let id = read_u32(&mut pos)?;
                let p = [read_f32(&mut pos)?, read_f32(&mut pos)?, read_f32(&mut pos)?];
                let v = [read_f32(&mut pos)?, read_f32(&mut pos)?, read_f32(&mut pos)?];
                let heading = read_f32(&mut pos)?;
                let raw_vid = read_u32(&mut pos)?;
                let vehicle_net_id = (raw_vid != 0).then_some(raw_vid);
                let seat_index = take(&mut pos, 1)?[0] as i8;
                let in_combat = take(&mut pos, 1)?[0] != 0;
                let tier = SyncTier::from_u8(take(&mut pos, 1)?[0]).ok_or("bad tier")?;
                ops.push(WorldWireOp::Update {
                    id,
                    pos: p,
                    vel: v,
                    heading,
                    vehicle_net_id,
                    seat_index,
                    in_combat,
                    tier,
                });
            }
            OP_DESPAWN => {
                let id = read_u32(&mut pos)?;
                ops.push(WorldWireOp::Despawn { id });
            }
            _ => return Err("unknown op"),
        }
    }
    if pos != bytes.len() {
        return Err("trailing bytes");
    }
    Ok(ops)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ped_spec(kind: WorldEntityKind, pos: [f32; 3], in_combat: bool) -> WorldEntitySpec {
        WorldEntitySpec {
            entity_gen: 1,
            kind,
            model: 0x1001,
            pos,
            vel: [0.0; 3],
            heading: 0.0,
            vehicle_net_id: None,
            parent_is_shared_veh: false,
            seat_index: 0,
            in_combat,
            flags: if in_combat { pop_pflag::COMBAT } else { 0 },
        }
    }

    fn veh_spec(kind: WorldEntityKind, pos: [f32; 3], vel: [f32; 3]) -> WorldEntitySpec {
        WorldEntitySpec {
            entity_gen: 1,
            kind,
            model: 0x2002,
            pos,
            vel,
            heading: 0.0,
            vehicle_net_id: None,
            parent_is_shared_veh: false,
            seat_index: 0,
            in_combat: false,
            flags: if kind == WorldEntityKind::PoliceVehicle { vflag::POLICE_UNIT | vflag::SIRENS } else { 0 },
        }
    }

    #[test]
    fn cell_grid_maps_positive_and_negative_coordinates_cleanly() {
        assert_eq!(CellId::from_pos([0.0, 0.0, 5.0]), CellId { cx: 0, cy: 0 });
        assert_eq!(CellId::from_pos([127.9, 127.9, 0.0]), CellId { cx: 0, cy: 0 });
        assert_eq!(CellId::from_pos([128.0, 0.0, 0.0]), CellId { cx: 1, cy: 0 });
        assert_eq!(CellId::from_pos([-0.1, -128.1, 0.0]), CellId { cx: -1, cy: -2 });
        assert_eq!(CellId { cx: 0, cy: 0 }.neighborhood().len(), 9);
        assert!(CellId { cx: 0, cy: 0 }.is_adjacent_or_same(CellId { cx: 1, cy: -1 }));
        assert!(!CellId { cx: 0, cy: 0 }.is_adjacent_or_same(CellId { cx: 2, cy: 0 }));
    }

    #[test]
    fn solo_far_apart_players_have_zero_cross_sync_traffic() {
        let mut z = ZoneAuthority::new(PopulationProfile::Heavy);
        let p1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [500.0, 500.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);

        assert!(z.is_player_solo(1));
        assert!(z.is_player_solo(2));
        let a1 = z.assignment(p1.cell()).unwrap();
        let a2 = z.assignment(p2.cell()).unwrap();
        assert!(a1.solo && a1.owner_id == 1);
        assert!(a2.solo && a2.owner_id == 2);

        assert!(z.register_entity(1, ped_spec(WorldEntityKind::Npc, [25.0, 20.0, 0.0], false), 1_000).is_some());
        assert!(z.register_entity(2, veh_spec(WorldEntityKind::TrafficVehicle, [505.0, 500.0, 0.0], [5.0, 0.0, 0.0]), 1_000).is_some());

        // Zero cross-sync traffic for both solo players!
        assert!(z.plan_recipient_ops(1, 1_100).is_empty());
        assert!(z.plan_recipient_ops(2, 1_100).is_empty());
    }

    #[test]
    fn converging_players_assign_single_deterministic_owner_first_in_cell() {
        let mut z = ZoneAuthority::new(PopulationProfile::Medium);
        // Player 1 arrives in cell (0,0) first at t=1000.
        let p1 = PlayerZoneInput::healthy(1, [10.0, 10.0, 0.0]);
        let p2_far = PlayerZoneInput::healthy(2, [400.0, 0.0, 0.0]);
        z.update_players(&[p1, p2_far], 1_000);
        assert!(z.is_player_solo(1));

        // Player 2 converges into the exact center of cell (0,0) at t=2000.
        let p2_near = PlayerZoneInput::healthy(2, [64.0, 64.0, 0.0]);
        z.update_players(&[p1, p2_near], 2_000);

        assert!(!z.is_player_solo(1));
        assert!(!z.is_player_solo(2));
        let assign = z.assignment(CellId { cx: 0, cy: 0 }).unwrap();
        assert!(!assign.solo);
        // First player in the cell (Player 1) stays Population Owner even though Player 2 is at center.
        assert_eq!(assign.owner_id, 1);
        assert_eq!(assign.members, vec![1, 2]);
        // Non-owner cannot register entities in a cell owned by Player 1.
        assert!(z.register_entity(2, ped_spec(WorldEntityKind::Npc, [60.0, 60.0, 0.0], false), 2_000).is_none());
        assert!(z.register_entity(1, ped_spec(WorldEntityKind::Npc, [60.0, 60.0, 0.0], false), 2_000).is_some());
    }

    #[test]
    fn a_real_player_outranks_the_headless_test_client_unless_it_simulates_the_world() {
        let cell = CellId { cx: 0, cy: 0 };
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        let bot = PlayerZoneInput {
            world_pop_capable: false,
            has_real_engine: false,
            ped_pool_pct: POOL_PCT_UNKNOWN,
            veh_pool_pct: POOL_PCT_UNKNOWN,
            script_veh_cap: 0,
            ..PlayerZoneInput::healthy(1, [60.0, 60.0, 0.0])
        };
        let real = PlayerZoneInput::healthy(2, [40.0, 30.0, 0.0]);
        // The bot alone: nobody else could populate the cell, so it holds it.
        z.update_players(&[bot], 1_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 1);
        // A real game joins later (the bot was first in the cell and nearer its center): it takes
        // over at once.
        let ev = z.update_players(&[bot, real], 2_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        assert!(ev.iter().any(|e| matches!(
            e,
            ZoneEvent::OwnerChanged { old_owner: Some(1), new_owner: 2, reason: MigrationReason::RealPlayerPriority, .. }
        )));
        // Sticky: the bot never wins it back, even with the real player paused, in cutscene, or under pressure.
        let paused = PlayerZoneInput { paused: true, ..real };
        z.update_players(&[bot, paused], 3_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        let cutscene = PlayerZoneInput { in_cutscene: true, ..real };
        z.update_players(&[bot, cutscene], 3_250);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        let busy = PlayerZoneInput { ped_pool_pct: 99, ..real };
        z.update_players(&[bot, busy], 3_500);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        // A non-pop bot with a priority lock but no sim claim is still non-capable: ignored.
        z.set_priority_owner(1, true);
        z.update_players(&[bot, real], 4_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        // "Simulate Open World: ON" (or mirror-host/full-pop): explicit sim_owner makes it capable + priority.
        let simulating = PlayerZoneInput { world_pop_capable: true, has_real_engine: false, ..bot };
        z.update_players(&[simulating, real], 5_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 1);
        // "OFF": ownership goes straight back to the real player.
        z.set_priority_owner(1, false);
        let ev = z.update_players(&[bot, real], 6_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        assert!(ev.iter().any(|e| matches!(e, ZoneEvent::OwnerChanged { new_owner: 2, reason: MigrationReason::RealPlayerPriority, .. })));
        // Two real players: capability flag changes nothing between them (first in cell wins).
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        let a = PlayerZoneInput::healthy(3, [30.0, 30.0, 0.0]);
        let b = PlayerZoneInput::healthy(4, [64.0, 64.0, 0.0]);
        z.update_players(&[a], 1_000);
        z.update_players(&[a, b, bot], 2_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 3);
    }

    #[test]
    fn all_pressured_real_players_enforce_headroom_margin_and_non_engine_sim_skips_handover_grace() {
        let cell = CellId { cx: 0, cy: 0 };
        let mut z = ZoneAuthority::new(PopulationProfile::Full);
        let mut p1 = PlayerZoneInput::healthy(1, [40.0, 40.0, 0.0]);
        let mut p2 = PlayerZoneInput::healthy(2, [45.0, 40.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 1);
        let car = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [42.0, 40.0, 0.0], [0.0; 3]), 1_000).unwrap();

        // Both real players enter dense-city pressure (`81%` vs `78%`, diff < 10%): incumbent #1
        // MUST keep ownership with zero role flip and zero entity wipe!
        p1.ped_pool_pct = 81;
        p2.ped_pool_pct = 78;
        let ev_hold = z.update_players(&[p1, p2], 2_000);
        assert!(ev_hold.is_empty(), "small all-pressured diff must not ping-pong ownership: {ev_hold:?}");
        assert_eq!(z.assignment(cell).unwrap().owner_id, 1);
        assert_eq!(z.entity(car).unwrap().owner_id, 1);
        assert!(z.entity(car).unwrap().handover_until_ms.is_none());

        // When #1 spikes to 90% and #2 has >= 10% real headroom (79%), migration succeeds with handover grace!
        p1.ped_pool_pct = 90;
        p2.ped_pool_pct = 79;
        let ev_rel = z.update_players(&[p1, p2], 3_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        assert!(ev_rel.iter().any(|e| matches!(
            e,
            ZoneEvent::OwnerChanged { old_owner: Some(1), new_owner: 2, reason: MigrationReason::OwnerPoolPressure, .. }
        )));
        assert!(
            z.entity(car).unwrap().handover_until_ms.is_some(),
            "real-to-real Full handover must arm adoption grace"
        );

        // Adopt car on #2, then an explicit synthetic sim_owner (#3, has_real_engine=false) claims priority:
        // #3 becomes owner, and #2's real-world car MUST NOT enter handover grace (prevents 2.5 s ghost self-echo!).
        assert_eq!(z.adopt_handover_entity(2, true, Some(car), 0, [42.0, 40.0, 0.0], 3_200), Some(car));
        let sim_bot = PlayerZoneInput {
            world_pop_capable: true,
            has_real_engine: false,
            ped_pool_pct: POOL_PCT_UNKNOWN,
            veh_pool_pct: POOL_PCT_UNKNOWN,
            script_veh_cap: 0,
            ..PlayerZoneInput::healthy(3, [46.0, 40.0, 0.0])
        };
        z.set_priority_owner(3, true);
        z.update_players(&[p1, p2, sim_bot], 4_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 3);
        assert!(
            z.entity(car).unwrap().handover_until_ms.is_none(),
            "synthetic sim-owner successor must not arm adoption grace on real player's entities"
        );
    }

    #[test]
    fn owner_migrates_immediately_on_disconnect() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        let p1 = PlayerZoneInput::healthy(1, [30.0, 30.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [40.0, 30.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);

        // Player 1 disconnects -> Player 2 takes over cleanly.
        let events = z.update_players(&[p2], 2_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 2);
        assert!(events.iter().any(|e| matches!(
            e,
            ZoneEvent::OwnerChanged {
                cell: CellId { cx: 0, cy: 0 },
                old_owner: Some(1),
                new_owner: 2,
                reason: MigrationReason::OwnerDisconnected,
            }
        )));
    }

    #[test]
    fn owner_migrates_on_pause_and_cutscene() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        let mut p1 = PlayerZoneInput::healthy(1, [30.0, 30.0, 0.0]);
        let mut p2 = PlayerZoneInput::healthy(2, [40.0, 30.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);

        // Player 1 pauses -> migrates to Player 2.
        p1.paused = true;
        let ev_pause = z.update_players(&[p1, p2], 2_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 2);
        assert!(ev_pause.iter().any(|e| matches!(
            e,
            ZoneEvent::OwnerChanged {
                cell: CellId { cx: 0, cy: 0 },
                new_owner: 2,
                reason: MigrationReason::OwnerPaused,
                ..
            }
        )));

        // Player 1 unpauses, Player 2 enters cutscene -> migrates back to Player 1.
        p1.paused = false;
        p2.in_cutscene = true;
        let ev_cut = z.update_players(&[p1, p2], 3_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);
        assert!(ev_cut.iter().any(|e| matches!(
            e,
            ZoneEvent::OwnerChanged {
                cell: CellId { cx: 0, cy: 0 },
                new_owner: 1,
                reason: MigrationReason::OwnerCutscene,
                ..
            }
        )));
    }

    #[test]
    fn owner_migrates_when_pool_pressure_exceeds_75_percent() {
        let mut z = ZoneAuthority::new(PopulationProfile::Medium);
        let mut p1 = PlayerZoneInput::healthy(1, [30.0, 30.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [45.0, 30.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);
        let ent_id = z.register_entity(1, ped_spec(WorldEntityKind::Npc, [35.0, 30.0, 0.0], false), 1_000).unwrap();
        assert_eq!(z.entity(ent_id).unwrap().owner_id, 1);

        // At 75% (boundary), owner keeps ownership.
        p1.ped_pool_pct = 75;
        z.update_players(&[p1, p2], 1_500);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);

        // At 76% (> 75%), health-aware migration transfers ownership & cell entities to Player 2!
        p1.ped_pool_pct = 76;
        let evs = z.update_players(&[p1, p2], 2_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 2);
        assert_eq!(z.entity(ent_id).unwrap().owner_id, 2);
        assert!(evs.iter().any(|e| matches!(
            e,
            ZoneEvent::OwnerChanged {
                cell: CellId { cx: 0, cy: 0 },
                new_owner: 2,
                reason: MigrationReason::OwnerPoolPressure,
                ..
            }
        )));
    }

    #[test]
    fn owner_departure_enforces_20m_hysteresis_preventing_ping_pong() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        let mut p1 = PlayerZoneInput::healthy(1, [120.0, 64.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [64.0, 64.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);

        // Player 1 steps 15 m past cell (0,0) border (x = 128 + 15 = 143): still within 20 m hysteresis -> keeps cell (0,0).
        p1.pos = [143.0, 64.0, 0.0];
        z.update_players(&[p1, p2], 2_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);

        // Player 1 moves 25 m past border (x = 153): > 20 m -> migrates cleanly to Player 2 (inside cell 0,0).
        p1.pos = [153.0, 64.0, 0.0];
        let evs = z.update_players(&[p1, p2], 3_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 2);
        assert!(evs.iter().any(|e| matches!(
            e,
            ZoneEvent::OwnerChanged {
                cell: CellId { cx: 0, cy: 0 },
                new_owner: 2,
                reason: MigrationReason::OwnerLeftCell,
                ..
            }
        )));

        // Player 1 steps back into cell (0,0): Player 2 is now the healthy incumbent -> no ping-pong!
        p1.pos = [125.0, 64.0, 0.0];
        z.update_players(&[p1, p2], 4_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 2);
    }

    #[test]
    fn anti_crash_spawn_ramp_never_bursts_on_joining_guest() {
        let mut z = ZoneAuthority::new(PopulationProfile::Heavy);
        let p1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [30.0, 20.0, 0.0]);
        z.update_players(&[p1, p2], 0);

        // Register 20 peds and 10 vehicles owned by Player 1 right next to Player 2.
        for i in 0..20 {
            let x = 22.0 + (i as f32) * 1.5;
            z.register_entity(1, ped_spec(WorldEntityKind::Npc, [x, 20.0, 0.0], false), 0).unwrap();
        }
        for i in 0..10 {
            let y = 22.0 + (i as f32) * 2.0;
            z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [25.0, y, 0.0], [0.0; 3]), 0).unwrap();
        }

        // First tick at t=1000: at most 1 ped AND 1 vehicle spawned — NEVER a 30-entity burst!
        let ops0 = z.plan_recipient_ops(2, 1_000);
        let peds0 = ops0.iter().filter(|op| matches!(op, WorldWireOp::Spawn(e) if e.kind.is_ped())).count();
        let vehs0 = ops0.iter().filter(|op| matches!(op, WorldWireOp::Spawn(e) if e.kind.is_vehicle())).count();
        assert_eq!(peds0, 1, "at most 1 ped on initial tick");
        assert_eq!(vehs0, 1, "at most 1 vehicle on initial tick");

        // 100 ms later (t=1100): neither interval has elapsed -> 0 new spawns.
        let ops1 = z.plan_recipient_ops(2, 1_100);
        assert_eq!(ops1.iter().filter(|op| matches!(op, WorldWireOp::Spawn(_))).count(), 0);

        // 350 ms after first spawn (t=1350): exactly 1 more ped, 0 vehicles (450 ms not yet elapsed).
        let ops2 = z.plan_recipient_ops(2, 1_350);
        assert_eq!(ops2.iter().filter(|op| matches!(op, WorldWireOp::Spawn(e) if e.kind.is_ped())).count(), 1);
        assert_eq!(ops2.iter().filter(|op| matches!(op, WorldWireOp::Spawn(e) if e.kind.is_vehicle())).count(), 0);

        // 450 ms after first spawn (t=1450): 1 more vehicle, 0 peds (only 100 ms since last ped).
        let ops3 = z.plan_recipient_ops(2, 1_450);
        assert_eq!(ops3.iter().filter(|op| matches!(op, WorldWireOp::Spawn(e) if e.kind.is_ped())).count(), 0);
        assert_eq!(ops3.iter().filter(|op| matches!(op, WorldWireOp::Spawn(e) if e.kind.is_vehicle())).count(), 1);

        // Over 10 seconds at 50 ms ticks, verify every single tick spawns <= 1 ped and <= 1 vehicle.
        let mut total_ped_spawns = 2usize;
        let mut total_veh_spawns = 2usize;
        let mut t = 1_500u64;
        while t <= 11_500 {
            let ops = z.plan_recipient_ops(2, t);
            let p_cnt = ops.iter().filter(|op| matches!(op, WorldWireOp::Spawn(e) if e.kind.is_ped())).count();
            let v_cnt = ops.iter().filter(|op| matches!(op, WorldWireOp::Spawn(e) if e.kind.is_vehicle())).count();
            assert!(p_cnt <= 1 && v_cnt <= 1, "burst detected at t={t}: p={p_cnt} v={v_cnt}");
            total_ped_spawns += p_cnt;
            total_veh_spawns += v_cnt;
            t += 50;
        }
        assert_eq!(total_ped_spawns, 20);
        assert_eq!(total_veh_spawns, 10);
    }

    #[test]
    fn pool_pressure_scales_down_at_60_and_halts_new_spawns_at_78() {
        let mut z = ZoneAuthority::new(PopulationProfile::Medium); // 12v / 24p
        let p1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let mut p2 = PlayerZoneInput::healthy(2, [30.0, 20.0, 0.0]);
        p2.ped_pool_pct = 62; // >= 60%: scaled to 60% of 24 = 14 peds
        p2.veh_pool_pct = 78; // >= 78%: vehicle spawns halted (0)
        z.update_players(&[p1, p2], 0);

        for i in 0..20 {
            z.register_entity(1, ped_spec(WorldEntityKind::Npc, [20.0 + i as f32, 20.0, 0.0], false), 0).unwrap();
        }
        for i in 0..5 {
            z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [20.0, 20.0 + i as f32, 0.0], [0.0; 3]), 0).unwrap();
        }

        let mut spawned_peds = 0;
        let mut spawned_vehs = 0;
        for step in 0..40u64 {
            let ops = z.plan_recipient_ops(2, 1_000 + step * 500);
            for op in ops {
                if let WorldWireOp::Spawn(e) = op {
                    if e.kind.is_ped() {
                        spawned_peds += 1;
                    } else {
                        spawned_vehs += 1;
                    }
                }
            }
        }
        assert_eq!(spawned_vehs, 0, "vehicle spawns must halt at >= 78% pool pressure");
        assert_eq!(spawned_peds, 14, "ped cap at 62% pressure should scale from 24 down to 14");

        // Now push ped pool to 78% -> zero additional ped spawns even if more entities are added.
        p2.ped_pool_pct = 78;
        z.update_players(&[p1, p2], 30_000);
        z.register_entity(1, ped_spec(WorldEntityKind::MissionNpc, [25.0, 20.0, 0.0], true), 30_000).unwrap();
        let ops = z.plan_recipient_ops(2, 31_000);
        assert_eq!(ops.iter().filter(|op| matches!(op, WorldWireOp::Spawn(_))).count(), 0);
    }

    #[test]
    fn priority_queue_orders_mission_police_combat_driver_traffic_calm() {
        let mut z = ZoneAuthority::new(PopulationProfile::Heavy);
        let p1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [25.0, 20.0, 0.0]);
        z.update_players(&[p1, p2], 0);

        // Register entities in reverse priority order.
        let calm = z.register_entity(1, ped_spec(WorldEntityKind::Npc, [24.0, 20.0, 0.0], false), 0).unwrap();
        let traffic = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [26.0, 20.0, 0.0], [0.0; 3]), 0).unwrap();
        let mut drv_spec = ped_spec(WorldEntityKind::Npc, [26.0, 20.0, 0.0], false);
        drv_spec.vehicle_net_id = Some(traffic);
        drv_spec.seat_index = DRIVER_SEAT;
        let driver = z.register_entity(1, drv_spec, 0).unwrap();
        let combat = z.register_entity(1, ped_spec(WorldEntityKind::Npc, [35.0, 20.0, 0.0], true), 0).unwrap();
        let police_ped = z.register_entity(1, ped_spec(WorldEntityKind::PoliceNpc, [40.0, 20.0, 0.0], true), 0).unwrap();
        let mission_ped = z.register_entity(1, ped_spec(WorldEntityKind::MissionNpc, [50.0, 20.0, 0.0], false), 0).unwrap();

        let mut ped_order = Vec::new();
        for step in 0..10u64 {
            for op in z.plan_recipient_ops(2, 1_000 + step * 500) {
                if let WorldWireOp::Spawn(e) = op && e.kind.is_ped() {
                    ped_order.push(e.id);
                }
            }
        }
        assert_eq!(ped_order, vec![mission_ped, police_ped, combat, driver, calm]);
    }

    #[test]
    fn linked_occupant_ordering_always_sends_vehicle_before_driver() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        let p1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [25.0, 20.0, 0.0]);
        z.update_players(&[p1, p2], 0);

        // TrafficVehicle (rank 6) + MissionNpc driver seated inside it (rank 1 — higher priority than vehicle!).
        let veh_id = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [30.0, 20.0, 0.0], [8.0, 0.0, 0.0]), 0).unwrap();
        let mut drv = ped_spec(WorldEntityKind::MissionNpc, [30.0, 20.0, 0.0], true);
        drv.vehicle_net_id = Some(veh_id);
        drv.seat_index = DRIVER_SEAT;
        let drv_id = z.register_entity(1, drv, 0).unwrap();

        // Even though the MissionNpc driver has higher priority than TrafficVehicle,
        // the vehicle MUST be promoted and emitted BEFORE the driver!
        let ops = z.plan_recipient_ops(2, 1_000);
        let spawned: Vec<WorldEntityId> = ops
            .iter()
            .filter_map(|op| match op {
                WorldWireOp::Spawn(e) => Some(e.id),
                _ => None,
            })
            .collect();
        assert_eq!(spawned, vec![veh_id, drv_id]);
    }

    #[test]
    fn linked_driver_is_deferred_when_vehicle_pool_is_halted() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        let p1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let mut p2 = PlayerZoneInput::healthy(2, [25.0, 20.0, 0.0]);
        p2.veh_pool_pct = 80; // Vehicles halted; peds still healthy.
        z.update_players(&[p1, p2], 0);

        let veh_id = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [30.0, 20.0, 0.0], [5.0, 0.0, 0.0]), 0).unwrap();
        let mut drv = ped_spec(WorldEntityKind::Npc, [30.0, 20.0, 0.0], false);
        drv.vehicle_net_id = Some(veh_id);
        drv.seat_index = DRIVER_SEAT;
        let _drv_id = z.register_entity(1, drv, 0).unwrap();

        // Because the vehicle cannot spawn, its driver must NOT spawn as an orphaned occupant.
        let ops = z.plan_recipient_ops(2, 1_000);
        assert!(ops.is_empty());
    }

    #[test]
    fn delta_suppression_skips_unchanged_entities_and_honors_keepalive() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        let p1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [80.0, 20.0, 0.0]); // 60 m away (> Tier1 proximity)
        z.update_players(&[p1, p2], 0);

        let id = z.register_entity(1, ped_spec(WorldEntityKind::Npc, [22.0, 20.0, 0.0], false), 0).unwrap();
        assert_eq!(z.plan_recipient_ops(2, 1_000).len(), 1); // Spawn

        // Tiny sub-epsilon nudge (0.05 m < 0.15 m) after Tier2 interval -> suppressed!
        assert!(z.update_entity(1, id, [22.05, 20.0, 0.0], [0.0; 3], 0.0, None, 0, false, 1_400));
        assert!(z.plan_recipient_ops(2, 1_400).is_empty());

        // Real movement (0.5 m) after Tier2 interval -> emitted!
        assert!(z.update_entity(1, id, [22.5, 20.0, 0.0], [1.0, 0.0, 0.0], 0.0, None, 0, false, 1_500));
        let ups = z.plan_recipient_ops(2, 1_500);
        assert!(matches!(ups.as_slice(), [WorldWireOp::Update { id: uid, .. }] if *uid == id));

        // First update >= BIRTH_RECONFIRM_MS after Spawn carries the spaced birth re-confirmation,
        // then suppresses model_hash until `interval_ms` elapses.
        assert!(z.model_due(2, id, 1_500, 1_000));
        assert!(!z.model_due(2, id, 1_600, 1_000));
        // Stationary until keepalive (1_500 ms) -> suppressed at +1_000 ms, emitted at +1_500 ms.
        assert!(z.plan_recipient_ops(2, 2_500).is_empty());
        let ka = z.plan_recipient_ops(2, 3_000);
        assert!(z.model_due(2, id, 3_000, 1_000));
        assert!(!z.model_due(2, id, 3_100, 1_000));
        assert!(matches!(ka.as_slice(), [WorldWireOp::Update { id: uid, .. }] if *uid == id));
    }

    #[test]
    fn medium_model_due_reconfirms_birth_and_provides_loss_margin_below_client_staleness() {
        let mut z = ZoneAuthority::new(PopulationProfile::Medium);
        let p1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [30.0, 20.0, 0.0]);
        z.update_players(&[p1, p2], 0);

        let moving = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [25.0, 20.0, 0.0], [5.0, 0.0, 0.0]), 0).unwrap();
        let parked = z.register_entity(1, ped_spec(WorldEntityKind::Npc, [26.0, 20.0, 0.0], false), 0).unwrap();

        // Spawn both entities (respecting legacy 350/450 ms spawn ramp).
        assert_eq!(z.plan_recipient_ops(2, 1_000).len(), 2);

        // Moving entity: no redundant model_hash inside the initial 250 ms burst window,
        // then one spaced birth re-confirm at +250 ms, then periodic keyframes every 750 ms
        // (giving >= 5 independent recovery keyframes inside the 4_500 ms legacy client window).
        assert!(!z.model_due(2, moving, 1_100, 750));
        assert!(z.model_due(2, moving, 1_000 + coop_proto::pop::BIRTH_RECONFIRM_MS, 750));
        assert!(!z.model_due(2, moving, 1_350, 750));

        let mut keyframes_in_window = 0usize;
        let mut t = 1_400u64;
        while t <= 1_000 + 4_500 {
            if z.model_due(2, moving, t, 750) {
                keyframes_in_window += 1;
            }
            t += 100;
        }
        assert!(
            keyframes_in_window >= 5,
            "expected >= 5 steady-state model keyframes inside 4.5s Medium window, got {keyframes_in_window}"
        );
        assert!(
            keyframes_in_window <= 7,
            "model_due must stay bounded without flooding every 10 Hz update, got {keyframes_in_window}"
        );

        // Stationary entity: remains delta-suppressed below DELTA_KEEPALIVE_MS (1_500 ms),
        // yet receives >= 3 keepalives carrying model_hash inside the 4_500 ms window.
        assert!(z.plan_recipient_ops(2, 2_400).is_empty());
        let mut stationary_keepalives = 0usize;
        for step in 1..=45u64 {
            let now = 1_000 + step * 100;
            let ops = z.plan_recipient_ops(2, now);
            if ops.iter().any(|op| matches!(op, WorldWireOp::Update { id, .. } if *id == parked)) {
                assert!(z.model_due(2, parked, now, 750), "every stationary keepalive must carry model_hash");
                stationary_keepalives += 1;
            }
        }
        assert!(
            stationary_keepalives >= 3,
            "stationary Medium entity needs >= 3 keepalive+model chances inside 4.5s, got {stationary_keepalives}"
        );
    }

    #[test]
    fn scope_exit_despawns_entities_beyond_190m_and_when_returning_solo() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        let p1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let mut p2 = PlayerZoneInput::healthy(2, [40.0, 20.0, 0.0]);
        z.update_players(&[p1, p2], 0);

        let id = z.register_entity(1, ped_spec(WorldEntityKind::Npc, [25.0, 20.0, 0.0], false), 0).unwrap();
        assert_eq!(z.plan_recipient_ops(2, 1_000).len(), 1);
        assert_eq!(z.recipient_known_count(2), 1);

        // Entity moves to 195 m from Player 2 while players stay coupled -> scope-exit despawn!
        assert!(z.update_entity(1, id, [-155.0, 20.0, 0.0], [0.0; 3], 0.0, None, 0, false, 1_500));
        let ops = z.plan_recipient_ops(2, 1_500);
        assert_eq!(ops, vec![WorldWireOp::Despawn { id }]);
        assert_eq!(z.recipient_known_count(2), 0);

        // Bring entity back in scope and spawn again, then move Player 2 > 180 m away (solo).
        assert!(z.update_entity(1, id, [25.0, 20.0, 0.0], [0.0; 3], 0.0, None, 0, false, 2_000));
        assert_eq!(z.plan_recipient_ops(2, 2_000).len(), 1);
        p2.pos = [300.0, 20.0, 0.0];
        z.update_players(&[p1, p2], 2_500);
        assert!(z.is_player_solo(2));
        assert_eq!(z.plan_recipient_ops(2, 2_500), vec![WorldWireOp::Despawn { id }]);
    }

    #[test]
    fn mtu_safe_chunking_splits_large_batches_under_1050_bytes_and_roundtrips() {
        let mut ops = Vec::new();
        for i in 1..=60u32 {
            ops.push(WorldWireOp::Spawn(WorldEntity {
                id: i,
                entity_gen: 1,
                kind: if i % 3 == 0 { WorldEntityKind::TrafficVehicle } else { WorldEntityKind::Npc },
                owner_id: 1,
                model: 0xdead_beef + u64::from(i),
                pos: [i as f32, 2.0, 3.0],
                vel: [0.5, 0.0, 0.0],
                heading: 1.25,
                vehicle_net_id: if i % 3 == 1 && i > 3 { Some(i - 1) } else { None },
                parent_is_shared_veh: false,
                seat_index: DRIVER_SEAT,
                in_combat: i % 2 == 0,
                flags: 0,
                priority_tier: 0,
                tier: SyncTier::Tier1,
                registered_ms: 0,
                last_updated_ms: 0,
                last_present_ms: 0,
                missed_manifests: 0,
                handover_until_ms: None,
            }));
        }
        ops.push(WorldWireOp::Update {
            id: 7,
            pos: [10.0, 20.0, 30.0],
            vel: [1.0, 2.0, 0.0],
            heading: 0.5,
            vehicle_net_id: None,
            seat_index: 0,
            in_combat: true,
            tier: SyncTier::Tier1,
        });
        ops.push(WorldWireOp::Despawn { id: 99 });

        let chunks = encode_world_chunks(&ops, MAX_WORLD_CHUNK_BYTES);
        assert!(chunks.len() >= 3, "60 spawns (~3000 B) must split into multiple MTU chunks");
        let mut decoded = Vec::new();
        for c in &chunks {
            assert!(c.len() <= MAX_WORLD_CHUNK_BYTES, "chunk {} exceeded MTU", c.len());
            decoded.extend(decode_world_chunk(c).expect("valid chunk"));
        }
        assert_eq!(decoded, ops);
    }

    #[test]
    fn sync_tier_promotes_fast_vehicles_police_mission_and_close_entities() {
        let mut z = ZoneAuthority::new(PopulationProfile::Medium);
        let p1 = PlayerZoneInput::healthy(1, [10.0, 10.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [100.0, 10.0, 0.0]); // 90 m away
        z.update_players(&[p1, p2], 0);

        let slow_car = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [12.0, 10.0, 0.0], [3.0, 0.0, 0.0]), 0).unwrap();
        let fast_car = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [14.0, 10.0, 0.0], [20.0, 0.0, 0.0]), 0).unwrap();
        let police = z.register_entity(1, ped_spec(WorldEntityKind::PoliceNpc, [16.0, 10.0, 0.0], false), 0).unwrap();
        let calm_near = z.register_entity(1, ped_spec(WorldEntityKind::Npc, [90.0, 10.0, 0.0], false), 0).unwrap();

        assert_eq!(z.entity(slow_car).unwrap().tier, SyncTier::Tier2);
        assert_eq!(z.entity(fast_car).unwrap().tier, SyncTier::Tier1);
        assert_eq!(z.entity(police).unwrap().tier, SyncTier::Tier1);
        assert_eq!(z.entity(calm_near).unwrap().tier, SyncTier::Tier2);

        // Spawn calm_near (only 10 m from Player 2) and verify its update promotes to Tier1 (100 ms)!
        let _ = z.plan_recipient_ops(2, 1_000); // spawns police (higher priority)
        let _ = z.plan_recipient_ops(2, 1_400); // spawns calm_near
        assert!(z.update_entity(1, calm_near, [91.0, 10.0, 0.0], [1.0, 0.0, 0.0], 0.0, None, 0, false, 1_500));
        let ups = z.plan_recipient_ops(2, 1_500);
        assert!(ups.iter().any(|op| matches!(
            op,
            WorldWireOp::Update { id, tier: SyncTier::Tier1, .. } if *id == calm_near
        )));
    }

    #[test]
    fn population_profile_off_despawns_all_replicated_entities() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        let p1 = PlayerZoneInput::healthy(1, [10.0, 10.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [20.0, 10.0, 0.0]);
        z.update_players(&[p1, p2], 0);

        let id = z.register_entity(1, ped_spec(WorldEntityKind::Npc, [15.0, 10.0, 0.0], false), 0).unwrap();
        assert_eq!(z.plan_recipient_ops(2, 1_000).len(), 1);

        z.set_profile(PopulationProfile::Off);
        assert_eq!(z.plan_recipient_ops(2, 1_100), vec![WorldWireOp::Despawn { id }]);
        assert_eq!(z.recipient_known_count(2), 0);
    }

    #[test]
    fn low_fps_recipient_reduces_cap_and_doubles_ramp_interval() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light); // base 12 peds
        let p1 = PlayerZoneInput::healthy(1, [10.0, 10.0, 0.0]);
        let mut p2 = PlayerZoneInput::healthy(2, [20.0, 10.0, 0.0]);
        p2.fps_ok = false; // halves cap -> 6 peds, doubles interval -> 700 ms
        z.update_players(&[p1, p2], 0);

        for i in 0..10 {
            z.register_entity(1, ped_spec(WorldEntityKind::Npc, [12.0 + i as f32, 10.0, 0.0], false), 0).unwrap();
        }

        // First spawn at t=1000.
        assert_eq!(z.plan_recipient_ops(2, 1_000).len(), 1);
        // At t=1350 (normal interval), still blocked because low FPS requires 700 ms!
        assert!(z.plan_recipient_ops(2, 1_350).is_empty());
        // At t=1700 (700 ms elapsed), second spawn succeeds.
        assert_eq!(z.plan_recipient_ops(2, 1_700).len(), 1);

        // Run long enough to hit cap -> stops at 6 peds (half of Light's 12).
        for step in 1..20u64 {
            let _ = z.plan_recipient_ops(2, 1_700 + step * 800);
        }
        assert_eq!(z.recipient_known_count(2), 6);
    }

    #[test]
    fn low_fps_owner_migrates_to_healthy_peer() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        let mut p1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [30.0, 20.0, 0.0]);
        z.update_players(&[p1, p2], 0);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);

        p1.fps_ok = false;
        let evs = z.update_players(&[p1, p2], 500);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 2);
        assert!(evs.iter().any(|e| matches!(
            e,
            ZoneEvent::OwnerChanged {
                cell: CellId { cx: 0, cy: 0 },
                new_owner: 2,
                reason: MigrationReason::OwnerLowFps,
                ..
            }
        )));
    }

    #[test]
    fn moving_and_driven_street_traffic_outranks_and_preempts_parked_cars() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light); // 6 vehicles cap
        let p1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [25.0, 20.0, 0.0]);
        z.update_players(&[p1, p2], 0);

        // 1. Register 6 nearby empty parked cars (10..20 m from Player 2) and ramp them to cap.
        let mut parked_ids = Vec::new();
        for i in 0..6u32 {
            let dist = 10.0 + i as f32 * 2.0; // farthest parked car is i=5 at x=45.0 (20 m from p2)
            let id = z
                .register_entity(
                    1,
                    veh_spec(WorldEntityKind::TrafficVehicle, [25.0 + dist, 20.0, 0.0], [0.0; 3]),
                    0,
                )
                .unwrap();
            parked_ids.push(id);
        }
        for step in 0..8u64 {
            let _ = z.plan_recipient_ops(2, 1_000 + step * 500);
        }
        assert_eq!(z.recipient_known_count(2), 6);

        // 2. A moving driven road car enters the street 60 m away (12 m/s) while all 6 slots are full of parked cars.
        let road_car = z
            .register_entity(
                1,
                veh_spec(WorldEntityKind::TrafficVehicle, [85.0, 20.0, 0.0], [12.0, 0.0, 0.0]),
                5_500,
            )
            .unwrap();
        let mut drv = ped_spec(WorldEntityKind::Npc, [85.0, 20.0, 0.0], false);
        drv.vehicle_net_id = Some(road_car);
        drv.seat_index = DRIVER_SEAT;
        let road_drv = z.register_entity(1, drv, 5_500).unwrap();

        let ops = z.plan_recipient_ops(2, 6_000);
        let farthest_parked = parked_ids[5];
        assert!(
            ops.contains(&WorldWireOp::Despawn { id: farthest_parked }),
            "farthest empty parked car must be evicted to make room for moving traffic: {ops:?}"
        );
        let spawned_ids: Vec<WorldEntityId> = ops
            .iter()
            .filter_map(|op| match op {
                WorldWireOp::Spawn(e) => Some(e.id),
                _ => None,
            })
            .collect();
        assert_eq!(
            spawned_ids,
            vec![road_car, road_drv],
            "moving road car and its driver must spawn immediately after parked-car eviction"
        );
    }

    #[test]
    fn closer_candidate_migration_respects_minimum_owner_dwell_cooldown() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        // Cell (0, 0) center is (64, 64). Both players are coupled in neighboring cell (1, 0):
        // Player 1 is initially closer to (0, 0) and owns it at t = 1_000 ms, then moves farther away than Player 2.
        let mut p1 = PlayerZoneInput::healthy(1, [155.0, 64.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [160.0, 64.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);

        // Player 1 moves 35 m farther from (0, 0) while still inside the 5 s dwell window -> NO flip yet!
        p1.pos = [190.0, 64.0, 0.0];
        let early = z.update_players(&[p1, p2], 3_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);
        assert!(!early.iter().any(|e| matches!(
            e,
            ZoneEvent::OwnerChanged { cell: CellId { cx: 0, cy: 0 }, reason: MigrationReason::CloserCandidate, .. }
        )));

        // Once >= OWNER_MIN_DWELL_MS (5 s) elapses, soft migration proceeds cleanly.
        let late = z.update_players(&[p1, p2], 6_500);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 2);
        assert!(late.iter().any(|e| matches!(
            e,
            ZoneEvent::OwnerChanged { cell: CellId { cx: 0, cy: 0 }, new_owner: 2, reason: MigrationReason::CloserCandidate, .. }
        )));
    }

    #[test]
    fn zone_health_stats_counts_reasons_and_periodic_reports() {
        let mut stats = ZoneHealthStats::default();
        assert!(stats.finish(10_000, 0, 0).is_none());
        stats.record_zone_change(None, MigrationReason::Initial, 1_000);
        stats.record_zone_change(Some(1), MigrationReason::OwnerCutscene, 2_000);
        stats.record_zone_change(Some(2), MigrationReason::CloserCandidate, 3_000);
        stats.record_zone_change(Some(1), MigrationReason::OwnerPoolPressure, 4_000);
        stats.record_veh_owner_change(5_000);
        assert_eq!(stats.initial, 1);
        assert_eq!(stats.total_migrations(), 3);
        assert!(stats.poll_periodic(60_000, 3, 2).is_none());
        let rep = stats.poll_periodic(121_000, 3, 2).expect("periodic summary due");
        assert!(rep.contains("zone_migrations=3"));
        assert!(rep.contains("cutscene=1"));
        assert!(rep.contains("closer=1"));
        assert!(rep.contains("pool=1"));
        assert!(rep.contains("veh_handoffs=1"));
        let fin = stats.finish(181_000, 3, 2).expect("final summary");
        assert!(fin.contains("health [final 3.0m]"));
    }

    #[test]
    fn pool_pressure_hysteresis_requires_recovery_below_65_percent() {
        let mut z = ZoneAuthority::new(PopulationProfile::Medium);
        let mut p1 = PlayerZoneInput::healthy(1, [30.0, 30.0, 0.0]);
        let mut p2 = PlayerZoneInput::healthy(2, [45.0, 30.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);

        // Player 1 exceeds 75% -> migrates to Player 2 and latches pool pressure.
        p1.ped_pool_pct = 76;
        z.update_players(&[p1, p2], 2_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 2);

        // Player 1 drops to 72% (still > 65%) and Player 2 briefly moves out -> Player 1
        // is STILL latched pressured until <= 65%.
        p1.ped_pool_pct = 72;
        p2.pos = [160.0, 30.0, 0.0];
        z.update_players(&[p1, p2], 3_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 2, "must not bounce back at 72%");

        // Once Player 1 recovers to <= 65%, eligibility returns cleanly.
        p1.ped_pool_pct = OWNER_POOL_RECOVER_PCT;
        z.update_players(&[p1, p2], 9_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);
    }

    #[test]
    fn coupled_cluster_keeps_consistent_owner_across_newly_activated_adjacent_cells() {
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        // Player 1 owns cell (0,0) and its neighborhood while coupled with Player 2.
        let mut p1 = PlayerZoneInput::healthy(1, [60.0, 64.0, 0.0]);
        let mut p2 = PlayerZoneInput::healthy(2, [80.0, 64.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);
        assert_eq!(z.assignment(CellId { cx: 1, cy: 0 }).unwrap().owner_id, 1);

        // Both advance east together so Player 2 is slightly closer to the newly
        // activated cell (2,0) than Player 1: cluster preference keeps Player 1
        // as owner of (2,0) too instead of splitting ownership across the seam.
        p1.pos = [130.0, 64.0, 0.0];
        p2.pos = [155.0, 64.0, 0.0];
        z.update_players(&[p1, p2], 2_000);
        assert_eq!(z.assignment(CellId { cx: 1, cy: 0 }).unwrap().owner_id, 1);
        assert_eq!(z.assignment(CellId { cx: 2, cy: 0 }).unwrap().owner_id, 1);
    }

    #[test]
    fn non_owner_cannot_register_outside_cells_and_stray_entities_transfer_on_activation() {
        let mut z = ZoneAuthority::new(PopulationProfile::Medium);
        let mut p1 = PlayerZoneInput::healthy(1, [120.0, 60.0, 0.0]);
        let mut p2 = PlayerZoneInput::healthy(2, [125.0, 60.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);
        assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);
        assert!(z.owns_any_shared_cell(1));
        assert!(!z.owns_any_shared_cell(2));

        // Non-owner cannot register in an outside cell (2,0) that is not in active cell_members.
        assert!(z.register_entity(2, veh_spec(WorldEntityKind::TrafficVehicle, [260.0, 60.0, 0.0], [0.0; 3]), 1_000).is_none());

        // Owner 1 registers an entity in outside cell (2,0) (135 m from Player 2).
        let edge_veh = z
            .register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [260.0, 60.0, 0.0], [0.0; 3]), 1_000)
            .unwrap();
        assert_eq!(z.entity(edge_veh).unwrap().owner_id, 1);

        // Player 1 pauses -> ownership of active cells transfers to Player 2.
        p1.paused = true;
        z.update_players(&[p1, p2], 2_000);
        assert!(!z.owns_any_shared_cell(1));
        assert!(z.owns_any_shared_cell(2));
        // Once Player 1 owns no cells, updating its stray entity in outside cell (2,0) must also fail.
        assert!(!z.update_entity(1, edge_veh, [261.0, 60.0, 0.0], [0.0; 3], 0.0, None, 0, false, 2_100));

        // Player 2 steps into cell (1,0), newly activating cell (2,0) (old_owner = None -> new_owner = 2):
        // the stray entity inside (2,0) must transfer to Player 2 instead of remaining stuck on Player 1.
        p2.pos = [135.0, 60.0, 0.0];
        z.update_players(&[p1, p2], 2_500);
        assert_eq!(z.assignment(CellId { cx: 2, cy: 0 }).unwrap().owner_id, 2);
        assert_eq!(z.entity(edge_veh).unwrap().owner_id, 2);

        // Updating an entity into a cell owned by another player is rejected.
        let mut z2 = ZoneAuthority::new(PopulationProfile::Medium);
        let a = PlayerZoneInput::healthy(1, [20.0, 60.0, 0.0]);
        let b_far = PlayerZoneInput::healthy(2, [400.0, 60.0, 0.0]);
        z2.update_players(&[a, b_far], 1_000);
        let b_adj = PlayerZoneInput::healthy(2, [145.0, 60.0, 0.0]);
        z2.update_players(&[a, b_adj], 2_000);
        assert_eq!(z2.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, 1);
        assert_eq!(z2.assignment(CellId { cx: 1, cy: 0 }).unwrap().owner_id, 2);
        let car = z2.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [120.0, 60.0, 0.0], [5.0, 0.0, 0.0]), 2_000).unwrap();
        assert!(!z2.update_entity(1, car, [135.0, 60.0, 0.0], [5.0, 0.0, 0.0], 0.0, None, 0, false, 2_100));

        // Canonical ID allocation skips IDs still awaiting despawn on a recipient.
        let mut z3 = ZoneAuthority::new(PopulationProfile::Medium);
        let h1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let h2 = PlayerZoneInput::healthy(2, [25.0, 20.0, 0.0]);
        z3.update_players(&[h1, h2], 1_000);
        let first = z3.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [22.0, 20.0, 0.0], [0.0; 3]), 1_000).unwrap();
        assert_eq!(first, 1);
        let _ = z3.plan_recipient_ops(2, 1_000);
        assert!(z3.any_recipient_knows(first));
        assert!(z3.remove_entity(1, first));
        z3.next_entity_id = 1;
        let next = z3.register_entity(1, ped_spec(WorldEntityKind::Npc, [22.0, 20.0, 0.0], false), 1_100).unwrap();
        assert_ne!(next, first, "must not reuse canonical id before recipient despawns it");
    }

    #[test]
    fn full_profile_registers_600_peds_and_700_vehicles_with_zero_clipping_and_handover_grace() {
        let mut z = ZoneAuthority::new(PopulationProfile::Full);
        let p1 = PlayerZoneInput::healthy(1, [20.0, 20.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [30.0, 20.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);
        let ep1 = z.pop_epoch();

        // Register full engine pool: 700 vehicles + 600 peds (> 255 each!).
        for i in 0..700u32 {
            let x = 25.0 + (i % 60) as f32 * 1.5;
            let y = 20.0 + (i / 60) as f32 * 4.0;
            let kind = if i < 10 { WorldEntityKind::PoliceVehicle } else { WorldEntityKind::TrafficVehicle };
            let mut spec = veh_spec(kind, [x, y, 0.0], [if i < 50 { 12.0 } else { 0.0 }, 0.0, 0.0]);
            spec.model = 0x5000 + u64::from(i);
            assert!(z.register_entity(1, spec, 1_000).is_some());
        }
        for i in 0..600u32 {
            let x = 22.0 + (i % 50) as f32 * 1.8;
            let y = 20.0 + (i / 50) as f32 * 4.5;
            let kind = if i < 10 { WorldEntityKind::PoliceNpc } else { WorldEntityKind::Npc };
            let mut spec = ped_spec(kind, [x, y, 0.0], i < 10);
            spec.model = 0x9000 + u64::from(i);
            assert!(z.register_entity(1, spec, 1_000).is_some());
        }

        // Pump 15 Hz ticks for 1.5 seconds: every single entity (1,300 total!) registers with
        // bounded per-tick ops and zero turn-wait despawns.
        let mut total_despawns = 0usize;
        let mut first_tick_police_vehs = 0usize;
        for tick in 0..24u64 {
            let now = 1_000 + tick * 66;
            let ops = z.plan_recipient_ops(2, now);
            for op in &ops {
                match op {
                    WorldWireOp::Despawn { .. } => total_despawns += 1,
                    WorldWireOp::Spawn(e) if tick == 0 && e.kind == WorldEntityKind::PoliceVehicle => {
                        first_tick_police_vehs += 1;
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(first_tick_police_vehs, 10, "all 10 Tier-0 police vehicles must register on tick 0");
        assert_eq!(total_despawns, 0, "zero entities may disappear while rotating turns");
        assert_eq!(z.recipient_known_count(2), 1_300, "all 600 peds + 700 vehicles must be in census!");

        // Pause handover P1 -> P2 under Full profile: entities enter 2,500 ms handover grace!
        let p1_paused = PlayerZoneInput { paused: true, ..p1 };
        z.update_players(&[p1_paused, p2], 3_000);
        assert!(z.pop_epoch() > ep1, "handover must advance pop_epoch");
        // Adopt entity #1 by spatial match (<= 8 m) as new owner P2.
        let adopted = z.adopt_handover_entity(2, true, None, 0x5000, [26.0, 20.0, 0.0], 3_500);
        assert_eq!(adopted, Some(1), "spatial handover must preserve canonical WorldEntityId");
        // After grace expires (+2500 ms), unadopted remnants retire while adopted #1 survives!
        let expired = z.prune_expired_handovers(5_600);
        assert!(!expired.contains(&1));
        assert!(z.entity(1).is_some());
        assert_eq!(z.despawn_reason_for(2), pop_despawn_reason::MIGRATION_RETIRED);
    }

    #[test]
    fn full_640_768_id_wrap_65000_to_1_despawn_reason_pruning_and_manifest_ttl_reregistration() {
        let mut z = ZoneAuthority::new(PopulationProfile::Full);
        let p1 = PlayerZoneInput::healthy(1, [30.0, 30.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [34.0, 30.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);
        assert_eq!(z.assignment(CellId::from_pos(p1.pos)).unwrap().owner_id, 1);

        // 1. Register exact hard census ceiling: 640 peds + 768 vehicles = 1,408 live entities.
        let mut live_ids = Vec::with_capacity(MAX_POP_PEDS + MAX_POP_VEHS);
        for i in 0..MAX_POP_VEHS {
            let mut spec = veh_spec(
                if i < 8 { WorldEntityKind::PoliceVehicle } else { WorldEntityKind::TrafficVehicle },
                [30.0 + ((i % 32) as f32) * 2.0, 30.0 + ((i / 32) as f32) * 2.0, 0.0],
                [0.0; 3],
            );
            spec.model = 0x10_000 + i as u64;
            let id = z.register_entity(1, spec, 1_000).expect("register vehicle inside 768 limit");
            assert!((1..=65_000).contains(&id));
            live_ids.push(id);
        }
        for i in 0..MAX_POP_PEDS {
            let mut spec = ped_spec(
                if i < 8 { WorldEntityKind::PoliceNpc } else { WorldEntityKind::Npc },
                [31.0 + ((i % 32) as f32) * 2.0, 31.0 + ((i / 32) as f32) * 2.0, 0.0],
                i < 8,
            );
            spec.model = 0x20_000 + i as u64;
            let id = z.register_entity(1, spec, 1_000).expect("register ped inside 640 limit");
            assert!((1..=65_000).contains(&id));
            live_ids.push(id);
        }
        // Pump 30 ticks (2 s): ALL 1,408 entities must register on recipient #2 with zero clipping.
        for tick in 0..30u64 {
            let _ = z.plan_recipient_ops(2, 1_000 + tick * 66);
        }
        assert_eq!(z.recipient_known_count(2), MAX_POP_PEDS + MAX_POP_VEHS);

        // 2. Test WorldEntityId wrap across 65,000 -> 1: skips live IDs (1..=1408) and never emits 0 or > u16::MAX!
        z.set_next_entity_id_for_test(64_998);
        let id_a = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [35.0, 35.0, 0.0], [0.0; 3]), 5_000).unwrap();
        let id_b = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [36.0, 35.0, 0.0], [0.0; 3]), 5_000).unwrap();
        let id_c = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [37.0, 35.0, 0.0], [0.0; 3]), 5_000).unwrap();
        let id_wrap = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [38.0, 35.0, 0.0], [0.0; 3]), 5_000).unwrap();
        assert_eq!((id_a, id_b, id_c), (64_998, 64_999, 65_000));
        assert!(id_wrap > (MAX_POP_PEDS + MAX_POP_VEHS) as u32 && id_wrap <= 65_000, "wrapped ID must skip live IDs 1..=1408: got {id_wrap}");
        assert!(u16::try_from(id_wrap).is_ok());

        // 3. Manifest 2-miss TTL & identity re-registration:
        //    Missing 1 complete manifest must NOT expire; missing 2 consecutive manifests expires with MANIFEST_EXPIRED!
        let mut present_vehs: BTreeSet<WorldEntityId> = live_ids.iter().copied().filter(|&id| id != live_ids[0]).collect();
        present_vehs.extend([id_a, id_b, id_c, id_wrap]);
        let miss1 = z.complete_manifest_check(1, true, &present_vehs, 8_000);
        assert!(miss1.is_empty(), "1 missed manifest must not retire entity");
        assert!(z.entity(live_ids[0]).is_some());
        let miss2 = z.complete_manifest_check(1, true, &present_vehs, 10_000);
        assert_eq!(miss2, vec![live_ids[0]], "2 consecutive missed manifests must retire entity");
        assert_eq!(z.despawn_reason_for(live_ids[0]), pop_despawn_reason::MANIFEST_EXPIRED);

        // Recipient plans despawn for retired entity; pruning despawn_reasons afterwards leaves 0 entries!
        let ops = z.plan_recipient_ops(2, 10_066);
        assert!(ops.iter().any(|op| matches!(op, WorldWireOp::Despawn { id } if *id == live_ids[0])));
        z.prune_despawn_reasons();
        assert_eq!(z.despawn_reasons_len_for_test(), 0, "despawn_reasons must stay bounded after delivery");

        // 4. Orphan lease TTL (20,000 ms): refresh peds at t=10_000 too so all live entities have
        //    last_present_ms=10_000; all must survive at 29_999 ms (19_999 ms elapsed) and expire at >= 30_000 ms.
        let present_peds: BTreeSet<WorldEntityId> = live_ids[MAX_POP_VEHS..].iter().copied().collect();
        assert!(z.complete_manifest_check(1, false, &present_peds, 10_000).is_empty());
        assert!(z.prune_stale_entities(29_999, 20_000).is_empty(), "entities refreshed at 10_000 must survive < 20_000 ms");
        let stale = z.prune_stale_entities(30_000, 20_000);
        assert_eq!(
            stale.len(),
            (MAX_POP_PEDS + MAX_POP_VEHS - 1) + 4,
            "all unrefreshed entities past 20,000 ms orphan lease must expire"
        );
        for tick in 0..2u64 {
            let _ = z.plan_recipient_ops(2, 31_000 + tick * 66);
        }
        z.prune_despawn_reasons();
        assert_eq!(z.despawn_reasons_len_for_test(), 0);
        // Immediate re-registration after full TTL expiry succeeds cleanly with fresh canonical ID.
        let rereg = z.register_entity(1, veh_spec(WorldEntityKind::PoliceVehicle, [32.0, 32.0, 0.0], [0.0; 3]), 31_200);
        assert!(rereg.is_some());
        let ops_after = z.plan_recipient_ops(2, 31_266);
        assert!(ops_after.iter().any(|op| matches!(op, WorldWireOp::Spawn(e) if Some(e.id) == rereg)));

        // 5. Regression: two coupled peers in the same cell where #2 is closer to border cell (0,0)
        //    must NEVER split ownership of the 3x3 neighborhood between #1 (center) and #2 (borders).
        let mut z_nb = ZoneAuthority::new(PopulationProfile::Full);
        let a = PlayerZoneInput::healthy(1, [206.0, 200.0, 0.0]);
        let b = PlayerZoneInput::healthy(2, [200.0, 200.0, 0.0]);
        z_nb.update_players(&[a, b], 1_000);
        let center_cell = CellId::from_pos(a.pos);
        assert_eq!(z_nb.assignment(center_cell).unwrap().owner_id, 1);
        for nb in center_cell.neighborhood() {
            assert_eq!(
                z_nb.assignment(nb).unwrap().owner_id,
                1,
                "border cell {nb:?} must belong to the same owner (#1) as shared occupied cell {center_cell:?}"
            );
        }
    }

    #[test]
    fn wanted_priority_routes_authority_to_chased_player_and_avoids_ping_pong_on_clear() {
        let mut z = ZoneAuthority::new(PopulationProfile::Full);
        let p1 = PlayerZoneInput::healthy(1, [40.0, 40.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [50.0, 40.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);
        let cell = CellId::from_pos(p1.pos);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 1);

        // Player 2 raises wanted stars -> takes cell ownership with WantedPriority.
        z.set_wanted_owner(Some(2));
        let ev = z.update_players(&[p1, p2], 2_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        assert!(ev.iter().any(|e| matches!(
            e,
            ZoneEvent::OwnerChanged { cell: c, old_owner: Some(1), new_owner: 2, reason: MigrationReason::WantedPriority }
            if *c == cell
        )));

        // Wanted clears -> player 2 stays incumbent with ZERO unnecessary double handover!
        z.set_wanted_owner(None);
        let ev_clear = z.update_players(&[p1, p2], 3_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        assert!(ev_clear.is_empty(), "clearing wanted must not force a double handover");

        // Explicit priority owner (e.g. story mission host) still outranks wanted priority.
        z.set_priority_owner(1, true);
        z.set_wanted_owner(Some(2));
        let _ = z.update_players(&[p1, p2], 4_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 1);
    }

    #[test]
    fn vehicle_retirement_reciprocally_detaches_pop_and_shared_occupants() {
        let mut z = ZoneAuthority::new(PopulationProfile::Full);
        let p1 = PlayerZoneInput::healthy(1, [40.0, 40.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [50.0, 40.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);

        let pop_veh = z
            .register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [42.0, 42.0, 0.0], [3.0, 0.0, 0.0]), 1_000)
            .unwrap();
        let pop_driver = z
            .register_entity(
                1,
                WorldEntitySpec {
                    kind: WorldEntityKind::Npc,
                    model: 0xAA,
                    pos: [42.0, 42.0, 0.0],
                    vel: [3.0, 0.0, 0.0],
                    heading: 0.0,
                    vehicle_net_id: Some(pop_veh),
                    parent_is_shared_veh: false,
                    seat_index: DRIVER_SEAT,
                    in_combat: false,
                    entity_gen: 1,
                    flags: pop_pflag::IN_VEH | pop_pflag::SEATED_COMPACT,
                },
                1_000,
            )
            .unwrap();
        let shared_occupant = z
            .register_entity(
                1,
                WorldEntitySpec {
                    kind: WorldEntityKind::Npc,
                    model: 0xBB,
                    pos: [44.0, 44.0, 0.0],
                    vel: [0.0; 3],
                    heading: 0.0,
                    vehicle_net_id: Some(9001),
                    parent_is_shared_veh: true,
                    seat_index: 0,
                    in_combat: false,
                    entity_gen: 1,
                    flags: pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH | pop_pflag::SEATED_COMPACT,
                },
                1_000,
            )
            .unwrap();

        // Removing the PopVeh automatically detaches its seated driver without touching shared-veh occupant.
        assert!(z.remove_entity(1, pop_veh));
        let detached = z.take_detached_occupants();
        assert_eq!(detached, vec![pop_driver]);
        let drv = z.entity(pop_driver).unwrap();
        assert_eq!(drv.vehicle_net_id, None);
        assert_eq!(drv.flags & (pop_pflag::IN_VEH | pop_pflag::SEATED_COMPACT), 0);
        assert_eq!(z.entity(shared_occupant).unwrap().vehicle_net_id, Some(9001));

        // Explicitly detaching SharedVehicle #9001 clears PARENT_SHARED_VEH and seat link cleanly.
        let shared_detached = z.detach_vehicle_occupants(9001, true);
        assert_eq!(shared_detached, vec![shared_occupant]);
        let occ = z.entity(shared_occupant).unwrap();
        assert_eq!(occ.vehicle_net_id, None);
        assert!(!occ.parent_is_shared_veh);
        assert_eq!(occ.flags & (pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH | pop_pflag::SEATED_COMPACT), 0);
    }

    #[test]
    fn prioritize_veh_tier_ranks_moving_police_and_occupied_ahead_of_parked_ambient() {
        // Close parked empty ambient car (10 m away) must stay Tier2 so it never steals 10 Hz Tier0 slots!
        let parked_near = prioritize_veh_tier(PopTier::Tier0, 10.0, 0.0, PopVehKind::Ambient, vflag::HANDBRAKE, false, false);
        assert_eq!(parked_near, PopTier::Tier2);
        let parked_far = prioritize_veh_tier(PopTier::Tier3, 60.0, 0.0, PopVehKind::Ambient, vflag::HANDBRAKE, false, false);
        assert_eq!(parked_far, PopTier::Tier3);

        // Moving traffic within 55 m, police, mission, and discrete edges strictly get Tier0.
        assert_eq!(
            prioritize_veh_tier(PopTier::Tier1, 45.0, 8.0, PopVehKind::Ambient, vflag::ENGINE_ON, false, false),
            PopTier::Tier0
        );
        assert_eq!(
            prioritize_veh_tier(PopTier::Tier0, 90.0, 0.0, PopVehKind::Police, vflag::POLICE_UNIT, false, false),
            PopTier::Tier0
        );
        assert_eq!(
            prioritize_veh_tier(PopTier::Tier2, 40.0, 0.0, PopVehKind::Ambient, vflag::ENGINE_ON, true, false),
            PopTier::Tier1
        );

        // End-to-end Full planner check: under tight per-tick budget, moving & police cars register BEFORE parked cars.
        let mut z = ZoneAuthority::new(PopulationProfile::Full);
        let p1 = PlayerZoneInput::healthy(1, [40.0, 40.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [45.0, 40.0, 0.0]);
        z.update_players(&[p1, p2], 1_000);

        let mut parked_ids = Vec::new();
        for i in 0..80 {
            let mut spec = veh_spec(WorldEntityKind::TrafficVehicle, [46.0 + (i % 10) as f32, 42.0, 0.0], [0.0; 3]);
            spec.flags = vflag::HANDBRAKE;
            parked_ids.push(z.register_entity(1, spec, 1_000).unwrap());
        }
        let mut moving_spec = veh_spec(WorldEntityKind::TrafficVehicle, [75.0, 40.0, 0.0], [9.0, 0.0, 0.0]);
        moving_spec.flags = vflag::ENGINE_ON;
        let moving_id = z.register_entity(1, moving_spec, 1_000).unwrap();
        let mut cop_spec = veh_spec(WorldEntityKind::PoliceVehicle, [95.0, 40.0, 0.0], [0.0; 3]);
        cop_spec.flags = vflag::POLICE_UNIT | vflag::SIRENS;
        let cop_id = z.register_entity(1, cop_spec, 1_000).unwrap();

        let first_tick = z.plan_recipient_ops(2, 1_100);
        let spawned: Vec<WorldEntityId> = first_tick
            .iter()
            .filter_map(|op| match op {
                WorldWireOp::Spawn(e) if e.kind.is_vehicle() => Some(e.id),
                _ => None,
            })
            .collect();
        assert!(spawned.len() >= 2, "expected initial vehicle batch");
        assert!(spawned[..2].contains(&moving_id), "moving traffic must register ahead of 80 nearby parked cars: {spawned:?}");
        assert!(spawned[..2].contains(&cop_id), "police cruiser must register ahead of 80 nearby parked cars: {spawned:?}");
        // Verify parked cars still register on subsequent ticks (zero starvation).
        let mut all_seen: BTreeSet<WorldEntityId> = spawned.into_iter().collect();
        for step in 1..=6u64 {
            for op in z.plan_recipient_ops(2, 1_100 + step * 66) {
                if let WorldWireOp::Spawn(e) = op {
                    all_seen.insert(e.id);
                }
            }
        }
        assert!(parked_ids.iter().all(|id| all_seen.contains(id)), "all parked cars must still register without starvation");
    }

    #[test]
    fn full_dense_city_120_vehs_240_peds_corridor_anticipation_and_approach_priority() {
        let mut z = ZoneAuthority::new(PopulationProfile::Full);
        // Owner (#1) ahead of driving Guest (#2, driving +25 m/s east) in shared scope.
        let owner = PlayerZoneInput {
            vel: [25.0, 0.0, 0.0],
            ..PlayerZoneInput::healthy(1, [120.0, 0.0, 0.0])
        };
        let guest = PlayerZoneInput {
            vel: [25.0, 0.0, 0.0],
            ..PlayerZoneInput::healthy(2, [0.0, 0.0, 0.0])
        };
        z.update_players(&[owner, guest], 1_000);

        // 1. Register 120 dense-city vehicles:
        //    - 70 parked ambient cars around/behind guest
        //    - 10 parked ambient cars beyond `FULL_STREAM_ADMIT_M` (270..288 m ahead -> MUST NOT admit!)
        //    - 25 normal street cars around 30..130 m
        //    - 10 fast oncoming cars at 268..290 m ahead (closing at 40 m/s -> MUST admit early via 40 m lead anchor!)
        //    - 5 police cruisers
        let mut rear_parked_ids = Vec::new();
        let mut far_parked_ahead_ids = Vec::new();
        for i in 0..70 {
            let x = -110.0 + (i as f32) * 3.0;
            let mut spec = veh_spec(WorldEntityKind::TrafficVehicle, [x, 12.0, 0.0], [0.0; 3]);
            spec.flags = vflag::HANDBRAKE;
            let id = z.register_entity(1, spec, 1_000).unwrap();
            if x < -20.0 {
                rear_parked_ids.push(id);
            }
        }
        for i in 0..10 {
            let mut spec = veh_spec(
                WorldEntityKind::TrafficVehicle,
                [FULL_STREAM_ADMIT_M + 10.0 + i as f32 * 2.0, 8.0, 0.0],
                [0.0; 3],
            );
            spec.flags = vflag::HANDBRAKE;
            far_parked_ahead_ids.push(z.register_entity(1, spec, 1_000).unwrap());
        }
        for i in 0..25 {
            let mut spec = veh_spec(WorldEntityKind::TrafficVehicle, [25.0 + i as f32 * 4.0, -8.0, 0.0], [8.0, 0.0, 0.0]);
            spec.flags = vflag::ENGINE_ON;
            z.register_entity(1, spec, 1_000).unwrap();
        }
        let mut oncoming_corridor_ids = Vec::new();
        let mut oncoming_driver_ids = Vec::new();
        for i in 0..10 {
            let x = FULL_STREAM_ADMIT_M + 8.0 + i as f32 * 2.4; // 268..289.6 m (> 260 m radial, <= 300 m corridor!)
            let mut spec = veh_spec(WorldEntityKind::TrafficVehicle, [x, 2.0, 0.0], [-15.0, 0.0, 0.0]);
            spec.flags = vflag::ENGINE_ON;
            let vid = z.register_entity(1, spec, 1_000).unwrap();
            oncoming_corridor_ids.push(vid);
            let mut drv = ped_spec(WorldEntityKind::Npc, [x, 2.0, 0.0], false);
            drv.vehicle_net_id = Some(vid);
            drv.seat_index = DRIVER_SEAT;
            drv.flags = pop_pflag::IN_VEH;
            oncoming_driver_ids.push(z.register_entity(1, drv, 1_000).unwrap());
        }
        for i in 0..5 {
            let mut spec = veh_spec(
                WorldEntityKind::PoliceVehicle,
                [FULL_STREAM_ADMIT_M + 12.0 + i as f32 * 4.0, -4.0, 0.0],
                [-10.0, 0.0, 0.0],
            );
            spec.flags = vflag::POLICE_UNIT | vflag::SIRENS;
            z.register_entity(1, spec, 1_000).unwrap();
        }
        // Plus 230 additional pedestrians (240 total peds in dense city).
        for i in 0..230 {
            let x = -90.0 + (i as f32) * 0.9;
            let spec = ped_spec(WorldEntityKind::Npc, [x, 18.0, 0.0], false);
            z.register_entity(1, spec, 1_000).unwrap();
        }

        // First 2 planning ticks under strict MTU datagram caps:
        let mut spawned_vehs = Vec::new();
        let mut spawned_peds = BTreeSet::new();
        for step in 0..4u64 {
            for op in z.plan_recipient_ops(2, 1_100 + step * 66) {
                if let WorldWireOp::Spawn(e) = op {
                    if e.kind.is_vehicle() {
                        spawned_vehs.push(e.id);
                    } else {
                        spawned_peds.insert(e.id);
                    }
                }
            }
        }

        // All 10 oncoming corridor vehicles (158..180 m ahead) MUST be admitted early along the forward corridor!
        for vid in &oncoming_corridor_ids {
            assert!(
                spawned_vehs.contains(vid),
                "fast oncoming vehicle #{vid} at 158..180 m ahead must admit early via lead anchor"
            );
        }
        // Parked cars at 160..178 m ahead MUST NOT bloat the scope!
        for pid in &far_parked_ahead_ids {
            assert!(
                !spawned_vehs.contains(pid),
                "empty parked car #{pid} at 160..178 m must NOT be admitted past 150 m radial cap"
            );
        }
        // Linked drivers of corridor vehicles MUST also admit once their parent car registers!
        let mut driver_seen = oncoming_driver_ids.iter().filter(|d| spawned_peds.contains(d)).count();
        for step in 4..12u64 {
            for op in z.plan_recipient_ops(2, 1_100 + step * 66) {
                if let WorldWireOp::Spawn(e) = op && e.kind.is_ped() {
                    spawned_peds.insert(e.id);
                }
            }
        }
        driver_seen = driver_seen.max(oncoming_driver_ids.iter().filter(|d| spawned_peds.contains(d)).count());
        assert_eq!(driver_seen, oncoming_driver_ids.len(), "linked corridor drivers must admit with their vehicles");

        // Oncoming fast cars must promote to Tier0 inside 115 m closing >= 10 m/s!
        assert_eq!(
            prioritize_veh_tier_with_approach(
                PopTier::Tier2,
                105.0,
                15.0,
                40.0,
                PopVehKind::Ambient,
                vflag::ENGINE_ON,
                false,
                false
            ),
            PopTier::Tier0
        );
        // Rear parked cars get deprioritized behind oncoming cars (higher effective urgency distance).
        let eff_oncoming = vehicle_corridor_urgency_m([0.0; 3], [25.0, 0.0, 0.0], [110.0, 0.0, 0.0], [-15.0, 0.0, 0.0], false);
        let eff_rear_parked = vehicle_corridor_urgency_m([0.0; 3], [25.0, 0.0, 0.0], [-70.0, 0.0, 0.0], [0.0; 3], true);
        assert!(eff_oncoming < eff_rear_parked, "oncoming ({eff_oncoming}) must beat rear parked ({eff_rear_parked})");
        assert!(!rear_parked_ids.is_empty());
    }

    #[test]
    fn full_global_registry_keeps_entities_beyond_400m_and_far_separated_players_without_channel_saturation() {
        let mut z = ZoneAuthority::new(PopulationProfile::Full);
        // Three players: #1 & #2 coupled near origin, #3 far separated 950 m east (Solo).
        let p1 = PlayerZoneInput::healthy(1, [0.0, 0.0, 0.0]);
        let p2 = PlayerZoneInput::healthy(2, [35.0, 0.0, 0.0]);
        let p3 = PlayerZoneInput::healthy(3, [950.0, 0.0, 0.0]);
        z.update_players(&[p1, p2, p3], 1_000);
        assert!(!z.is_player_solo(1));
        assert!(!z.is_player_solo(2));
        assert!(z.is_player_solo(3));

        // Register entities on #1 across ALL ranges: nearby (40 m), far (>400 m at 460 m), and ultra-far (650 m).
        let near_v = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [40.0, 0.0, 0.0], [5.0, 0.0, 0.0]), 1_000).unwrap();
        let far_460_v = z.register_entity(1, veh_spec(WorldEntityKind::TrafficVehicle, [460.0, 0.0, 0.0], [0.0; 3]), 1_000).unwrap();
        let far_650_p = z.register_entity(1, ped_spec(WorldEntityKind::Npc, [650.0, 0.0, 0.0], false), 1_000).unwrap();
        // Register entities on Solo #3 at 960 m and 1,420 m (>400 m from #3 as well!).
        let p3_local_v = z.register_entity(3, veh_spec(WorldEntityKind::TrafficVehicle, [960.0, 0.0, 0.0], [0.0; 3]), 1_000).unwrap();
        let p3_far_v = z.register_entity(3, veh_spec(WorldEntityKind::TrafficVehicle, [1_420.0, 0.0, 0.0], [0.0; 3]), 1_000).unwrap();
        assert_eq!(z.entity_count(), 5, "global identity registry must retain ALL loaded entities including >400 m");

        // Recipient #2 (coupled with #1 at x=35) receives ONLY nearby `near_v`, NEVER >300 m invisible entities!
        let ops_p2 = z.plan_recipient_ops(2, 1_100);
        let spawned_p2: Vec<WorldEntityId> = ops_p2
            .iter()
            .filter_map(|op| match op {
                WorldWireOp::Spawn(e) => Some(e.id),
                _ => None,
            })
            .collect();
        assert_eq!(spawned_p2, vec![near_v]);
        let bd_p2 = z.recipient_stream_breakdown(2);
        assert_eq!(bd_p2.global_remote_total, 5);
        assert_eq!(bd_p2.streamed_known, 1);
        assert_eq!(bd_p2.deferred_far_invisible, 4, "far >400 m & solo-#3 entities must be quantified as deferred_far_invisible");
        assert_eq!(bd_p2.deferred_capacity_cap, 0);

        // Recipient #3 (Solo at 950 m) receives ZERO cross-sync packets (0 bytes wasted on invisible entities!).
        let ops_p3 = z.plan_recipient_ops(3, 1_100);
        assert!(ops_p3.is_empty(), "far solo player must receive zero invisible cross-sync ops");
        let bd_p3 = z.recipient_stream_breakdown(3);
        assert_eq!(bd_p3.global_remote_total, 3);
        assert_eq!(bd_p3.streamed_known, 0);
        assert_eq!(bd_p3.deferred_far_invisible, 3);

        // When #2 drives east near `far_460_v` while still coupled with #1 (say #1 at 240 m, #2 at 420 m):
        // `far_460_v` is ALREADY warm in global registry and streams to #2 immediately!
        z.update_players(
            &[
                PlayerZoneInput::healthy(1, [240.0, 0.0, 0.0]),
                PlayerZoneInput::healthy(2, [420.0, 0.0, 0.0]),
                p3,
            ],
            2_000,
        );
        let ops_p2_moved = z.plan_recipient_ops(2, 2_100);
        assert!(
            ops_p2_moved.iter().any(|op| matches!(op, WorldWireOp::Spawn(e) if e.id == far_460_v)),
            "previously >400 m entity must stream immediately from warm global registry once recipient nears it"
        );
        // `far_650_p` is 230 m from #2 (<= 260 m) -> also streams cleanly!
        assert!(
            ops_p2_moved.iter().any(|op| matches!(op, WorldWireOp::Spawn(e) if e.id == far_650_p)),
            "650 m ped enters #2 stream window cleanly without re-registration"
        );
        // `near_v` at x=40 is now 380 m away (> FULL_STREAM_EXIT_M = 320 m) -> despawns from #2 stream
        // while staying alive in global registry (still owned by #1 at 200 m!).
        assert!(
            ops_p2_moved.iter().any(|op| matches!(op, WorldWireOp::Despawn { id } if *id == near_v)),
            "entity >320 m away must exit recipient stream"
        );
        assert!(z.entity(near_v).is_some(), "entity exiting recipient stream stays intact in global registry");

        // Solo #3 converges with #2 (x=420 -> #3 moves to x=620, 200 m apart): #3 joins cluster as Mirror,
        // so #3's old independent solo entities (`p3_local_v`, `p3_far_v`) retire cleanly with ZERO duplicates!
        z.update_players(
            &[
                PlayerZoneInput::healthy(1, [240.0, 0.0, 0.0]),
                PlayerZoneInput::healthy(2, [420.0, 0.0, 0.0]),
                PlayerZoneInput::healthy(3, [620.0, 0.0, 0.0]),
            ],
            3_000,
        );
        assert!(!z.is_player_solo(3));
        assert!(z.entity(p3_local_v).is_none(), "newly-Mirror solo entities must retire cleanly (no ghosts/duplicates)");
        assert!(z.entity(p3_far_v).is_none());
    }

    #[test]
    fn three_plus_players_cluster_prevents_mirror_border_black_hole_and_pop_epoch_storms() {
        let mut z = ZoneAuthority::new(PopulationProfile::Full);
        // Reproduces incident-2248 S1865..S1906: #2 is WantedPriority owner in (-3, 8),
        // #1 is Mirror in (-3, 7), #3 is Mirror in (-3, 8). Unoccupied border column (-2, 6..8)
        // is ONLY in #1's 3x3 neighborhood, yet MUST be owned by cluster owner #2 (NOT Mirror #1)!
        z.set_wanted_owner(Some(2));
        let p1 = PlayerZoneInput::healthy(1, [-320.0, 960.0, 0.0]); // cell (-3, 7)
        let p2 = PlayerZoneInput::healthy(2, [-320.0, 1080.0, 0.0]); // cell (-3, 8)
        let p3 = PlayerZoneInput::healthy(3, [-340.0, 1070.0, 0.0]); // cell (-3, 8)
        z.update_players(&[p1, p2, p3], 1_000);
        let ep0 = z.pop_epoch();

        let border_cell = CellId { cx: -2, cy: 6 };
        assert_eq!(
            z.assignment(border_cell).map(|a| a.owner_id),
            Some(2),
            "unoccupied border cell around Mirror #1 must belong to cluster owner #2, never Mirror #1"
        );
        // Vehicles registered by #2 inside (-2, 6) MUST succeed (no black hole rejection!).
        let v = z.register_entity(2, veh_spec(WorldEntityKind::PoliceVehicle, [-200.0, 800.0, 0.0], [0.0; 3]), 1_000);
        assert!(v.is_some(), "cluster owner #2 must register vehicles in Mirror #1's adjacent border cell");

        // Mirror #1 crosses slightly east into (-2, 7), activating new border column (-1, 6..8)
        // for the SAME live owner #2: global `pop_epoch` MUST NOT bump!
        let p1_east = PlayerZoneInput::healthy(1, [-240.0, 960.0, 0.0]); // cell (-2, 7)
        z.update_players(&[p1_east, p2, p3], 2_000);
        assert_eq!(z.assignment(CellId { cx: -1, cy: 7 }).map(|a| a.owner_id), Some(2));
        assert_eq!(
            z.pop_epoch(),
            ep0,
            "expanding border cells for the same live cluster owner must NOT spuriously bump pop_epoch"
        );
    }

    #[test]
    fn all_paused_or_cutscene_members_never_ping_pong_ownership() {
        for profile in [PopulationProfile::Full, PopulationProfile::Medium] {
            let mut z = ZoneAuthority::new(profile);
            let p1 = PlayerZoneInput::healthy(1, [40.0, 40.0, 0.0]);
            let p2 = PlayerZoneInput::healthy(2, [45.0, 40.0, 0.0]);
            z.update_players(&[p1, p2], 1_000);
            let owner0 = z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id;
            let ep0 = z.pop_epoch();

            // Both players enter cutscene / pause simultaneously across 10 consecutive ticks:
            // ownership MUST stay pinned on incumbent with ZERO 1 Hz ping-pong!
            let p1_cut = PlayerZoneInput { in_cutscene: true, ..p1 };
            let p2_cut = PlayerZoneInput { in_cutscene: true, ..p2 };
            for step in 1..=10u64 {
                let ev = z.update_players(&[p1_cut, p2_cut], 1_000 + step * 1_000);
                assert!(ev.is_empty(), "{profile:?}: simultaneous cutscene must not ping-pong: {ev:?}");
                assert_eq!(z.assignment(CellId { cx: 0, cy: 0 }).unwrap().owner_id, owner0);
                assert_eq!(z.pop_epoch(), ep0);
            }
        }
    }
}
