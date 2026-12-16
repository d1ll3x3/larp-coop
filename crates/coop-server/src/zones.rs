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

/// Width and height of one horizontal spatial cell (metres).
pub const CELL_SIZE_M: f32 = 128.0;
/// Half-width of a cell (metres).
const CELL_HALF_M: f32 = CELL_SIZE_M * 0.5;
/// Distance within which two players couple into shared population scope (m).
pub const SHARED_SCOPE_DIST_M: f32 = 150.0;
/// Distance beyond which players decouple back to zero-overhead solo mode (m).
pub const SOLO_DISJOINT_DIST_M: f32 = 180.0;
/// Distance at which an already-spawned entity despawns on a recipient (m).
pub const SCOPE_EXIT_DIST_M: f32 = 190.0;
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
pub const DELTA_KEEPALIVE_MS: u64 = 2_000;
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
    #[default]
    Light,
    Medium,
    Heavy,
}

impl PopulationProfile {
    /// Maximum `(vehicles, peds)` replicated to a healthy recipient.
    pub fn caps(self) -> (usize, usize) {
        match self {
            PopulationProfile::Off => (0, 0),
            PopulationProfile::Light => (6, 12),
            PopulationProfile::Medium => (12, 24),
            PopulationProfile::Heavy => (20, 36),
        }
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
    /// Ped pool occupancy `0..=100`, or [`POOL_PCT_UNKNOWN`] (`255`).
    pub ped_pool_pct: u8,
    /// Vehicle pool occupancy `0..=100`, or [`POOL_PCT_UNKNOWN`] (`255`).
    pub veh_pool_pct: u8,
    /// `true` when the client frame time is within budget.
    pub fps_ok: bool,
    pub paused: bool,
    pub in_cutscene: bool,
    /// A headless test client (no game behind it: it streams no traffic and no people) that has
    /// not claimed "Simulate Open World". Any real game client outranks it for every cell.
    pub is_headless_bot: bool,
}

impl PlayerZoneInput {
    /// Helper for a healthy player at `pos`.
    #[cfg(test)]
    pub fn healthy(player_id: u8, pos: [f32; 3]) -> PlayerZoneInput {
        PlayerZoneInput {
            player_id,
            pos,
            ped_pool_pct: 25,
            veh_pool_pct: 25,
            fps_ok: true,
            paused: false,
            in_cutscene: false,
            is_headless_bot: false,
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
}

/// Authoritative ownership assignment for one active cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneAssignment {
    pub cell: CellId,
    pub owner_id: u8,
    /// `true` when the owner is isolated from all other players -> zero cross-sync.
    pub solo: bool,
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
    pub kind: WorldEntityKind,
    pub owner_id: u8,
    pub model: u64,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    /// Linked vehicle network ID when this ped is seated in a vehicle.
    pub vehicle_net_id: Option<WorldEntityId>,
    /// Seat index (`-1` driver, `0..` passengers) when `vehicle_net_id` is `Some`.
    pub seat_index: i8,
    pub in_combat: bool,
    pub tier: SyncTier,
    pub last_updated_ms: u64,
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
    pub kind: WorldEntityKind,
    pub model: u64,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub vehicle_net_id: Option<WorldEntityId>,
    pub seat_index: i8,
    pub in_combat: bool,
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
    kind: WorldEntityKind,
    last_sent_ms: u64,
    last_model_ms: u64,
}

#[derive(Debug, Clone, Default)]
struct RecipientSyncState {
    known: BTreeMap<WorldEntityId, LastSentEntity>,
    last_ped_spawn_ms: Option<u64>,
    last_veh_spawn_ms: Option<u64>,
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
    next_entity_id: WorldEntityId,
    players: BTreeMap<u8, PlayerZoneInput>,
    presence: BTreeMap<u8, PlayerCellPresence>,
    coupled_pairs: BTreeSet<(u8, u8)>,
    cells: BTreeMap<CellId, CellRecord>,
    entities: BTreeMap<WorldEntityId, WorldEntity>,
    recipients: BTreeMap<u8, RecipientSyncState>,
    /// Players with priority ownership lock (active story mission host or Test Bot sim-owner).
    priority_owners: BTreeSet<u8>,
    /// Players currently latched in pool-pressure cooldown until `max_known_pool_pct <= OWNER_POOL_RECOVER_PCT`.
    pool_pressured: BTreeSet<u8>,
}

impl ZoneAuthority {
    pub fn new(profile: PopulationProfile) -> ZoneAuthority {
        ZoneAuthority {
            profile,
            next_entity_id: 1,
            players: BTreeMap::new(),
            presence: BTreeMap::new(),
            coupled_pairs: BTreeSet::new(),
            cells: BTreeMap::new(),
            entities: BTreeMap::new(),
            recipients: BTreeMap::new(),
            priority_owners: BTreeSet::new(),
            pool_pressured: BTreeSet::new(),
        }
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

    /// Removes all entities owned by `owner_id`, returning their IDs.
    pub fn remove_owner_entities(&mut self, owner_id: u8) -> Vec<WorldEntityId> {
        let ids: Vec<WorldEntityId> = self.entities.iter().filter(|(_, e)| e.owner_id == owner_id).map(|(&id, _)| id).collect();
        for id in &ids {
            self.entities.remove(id);
        }
        ids
    }

    /// Removes entities that have not been refreshed for `max_age_ms`, returning their IDs.
    pub fn prune_stale_entities(&mut self, now_ms: u64, max_age_ms: u64) -> Vec<WorldEntityId> {
        let ids: Vec<WorldEntityId> = self
            .entities
            .iter()
            .filter(|(_, e)| now_ms.saturating_sub(e.last_updated_ms) >= max_age_ms)
            .map(|(&id, _)| id)
            .collect();
        for id in &ids {
            self.entities.remove(id);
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

    pub fn assignment(&self, cell: CellId) -> Option<ZoneAssignment> {
        self.cells.get(&cell).map(|r| ZoneAssignment {
            cell,
            owner_id: r.owner_id,
            solo: r.solo,
            members: r.members.clone(),
        })
    }

    /// Returns whether `player_id` is currently operating solo (zero cross-sync).
    pub fn is_player_solo(&self, player_id: u8) -> bool {
        !self.coupled_pairs.iter().any(|&(a, b)| a == player_id || b == player_id)
    }

    /// Advance the model timer only when this recipient actually receives an
    /// update for this entity. A stationary entity can skip many server ticks.
    pub fn model_due(&mut self, recipient: u8, id: WorldEntityId, now_ms: u64, interval_ms: u64) -> bool {
        let Some(last) = self.recipients.get_mut(&recipient).and_then(|r| r.known.get_mut(&id)) else {
            return true;
        };
        if now_ms.saturating_sub(last.last_model_ms) < interval_ms {
            return false;
        }
        last.last_model_ms = now_ms;
        true
    }

    /// The new game link has no cached models or deltas from its predecessor.
    pub fn reset_recipient(&mut self, id: u8) {
        self.recipients.remove(&id);
    }

    /// True if `player_id` currently owns at least one active non-solo cell.
    pub fn owns_any_shared_cell(&self, player_id: u8) -> bool {
        self.cells.values().any(|r| r.owner_id == player_id && !r.solo)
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

        // Remove disconnected players' presence, recipient sync state, and entities.
        let active_ids: BTreeSet<u8> = next_players.keys().copied().collect();
        self.presence.retain(|id, _| active_ids.contains(id));
        self.recipients.retain(|id, _| active_ids.contains(id));
        self.priority_owners.retain(|id| active_ids.contains(id));
        self.pool_pressured.retain(|id| active_ids.contains(id));
        self.entities.retain(|_, e| active_ids.contains(&e.owner_id));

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

        // Recompute coupled player pairs with hysteresis (<= 150 m enter, > 180 m exit).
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
                let coupled = same_cell || d <= SHARED_SCOPE_DIST_M || (was_coupled && d <= SOLO_DISJOINT_DIST_M);
                if coupled {
                    next_coupled.insert(pair);
                }
            }
        }
        self.coupled_pairs = next_coupled;
        self.players = next_players;

        // Collect all active cells and the members whose scope includes each cell.
        let mut cell_members: BTreeMap<CellId, Vec<u8>> = BTreeMap::new();
        for (&id, p) in &self.players {
            let own_cell = p.cell();
            if self.is_player_solo(id) {
                // Solo player owns only their own cell locally; no shared neighborhood overhead.
                cell_members.entry(own_cell).or_default().push(id);
            } else {
                for c in own_cell.neighborhood() {
                    cell_members.entry(c).or_default().push(id);
                }
            }
        }

        let mut events = Vec::new();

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

        // Assign deterministic single owner per active cell.
        for (cell, mut members) in cell_members {
            members.sort_unstable();
            members.dedup();
            let solo = members.len() == 1 && self.is_player_solo(members[0]);
            let old_rec = self.cells.get(&cell);
            let old_owner = old_rec.map(|r| r.owner_id);
            let old_since_ms = old_rec.map_or(now_ms, |r| r.owner_since_ms);

            let (new_owner, reason) = self.select_cell_owner(cell, old_owner, old_since_ms, now_ms, &members);
            let owner_since_ms = if old_owner == Some(new_owner) { old_since_ms } else { now_ms };
            if old_owner != Some(new_owner) {
                events.push(ZoneEvent::OwnerChanged {
                    cell,
                    old_owner,
                    new_owner,
                    reason,
                });
                // Transfer world entities physically inside this cell to the new owner.
                for e in self.entities.values_mut() {
                    if e.cell() == cell && e.owner_id != new_owner {
                        e.owner_id = new_owner;
                    }
                }
            }
            self.cells.insert(cell, CellRecord { owner_id: new_owner, owner_since_ms, solo, members });
        }

        events
    }

    fn select_cell_owner(
        &self,
        cell: CellId,
        old_owner: Option<u8>,
        old_since_ms: u64,
        now_ms: u64,
        members: &[u8],
    ) -> (u8, MigrationReason) {
        // Priority lock (active story mission host or Test Bot sim-owner). A headless test
        // client only ever holds it through its sim-owner claim (then it is not headless here).
        if let Some(prio) = members.iter().copied().find(|id| {
            let p = &self.players[id];
            self.priority_owners.contains(id) && !p.is_headless_bot && self.is_healthy_candidate(*id)
        }) {
            return (prio, MigrationReason::Initial);
        }

        // A real game client always outranks a headless test client: with one in scope, only
        // real clients are candidates, and a headless incumbent yields at once.
        let real: Vec<u8> = members.iter().copied().filter(|id| !self.players[id].is_headless_bot).collect();
        if !real.is_empty() && real.len() < members.len() {
            let (owner, reason) = self.select_cell_owner(cell, old_owner, old_since_ms, now_ms, &real);
            let reason = match old_owner {
                Some(old) if old != owner && self.players.get(&old).is_some_and(|p| p.is_headless_bot) => MigrationReason::RealPlayerPriority,
                _ => reason,
            };
            return (owner, reason);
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
                    migrate_reason = MigrationReason::OwnerPaused;
                } else if p.in_cutscene {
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

        // Fallback when every member is unhealthy: prefer unpaused/non-cutscene and lowest pool pct.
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
        let mut ent = WorldEntity {
            id,
            kind: spec.kind,
            owner_id,
            model: spec.model,
            pos: spec.pos,
            vel: spec.vel,
            heading: spec.heading,
            vehicle_net_id: spec.vehicle_net_id,
            seat_index: spec.seat_index,
            in_combat: spec.in_combat,
            tier: SyncTier::Tier2,
            last_updated_ms: now_ms,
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
        true
    }

    /// Removes a world entity from the registry (owner-only or server forced if `owner_id == 0`).
    pub fn remove_entity(&mut self, owner_id: u8, id: WorldEntityId) -> bool {
        if owner_id == 0 || self.entities.get(&id).is_some_and(|e| e.owner_id == owner_id) {
            return self.entities.remove(&id).is_some();
        }
        false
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
                    kind: ent.kind,
                    last_sent_ms: now_ms,
                    last_model_ms: last.last_model_ms,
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
}

fn snapshot_from_entity(e: &WorldEntity, now_ms: u64) -> LastSentEntity {
    LastSentEntity {
        pos: e.pos,
        vel: e.vel,
        heading: e.heading,
        vehicle_net_id: e.vehicle_net_id,
        seat_index: e.seat_index,
        in_combat: e.in_combat,
        kind: e.kind,
        last_sent_ms: now_ms,
        last_model_ms: now_ms,
    }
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
    }

    pub fn format_report(&self, kind: &str, now_ms: u64, players: usize, shared_vehs: usize) -> String {
        let elapsed_ms = self.started_ms.map_or(0, |s| now_ms.saturating_sub(s));
        let elapsed_min = elapsed_ms as f64 / 60_000.0;
        let rate_min = f64::from(self.total_migrations()) / (elapsed_ms.max(1_000) as f64 / 60_000.0);
        format!(
            "health [{kind} {elapsed_min:.1}m]: players={players} shared_vehs={shared_vehs} | \
             zone_migrations={} ({rate_min:.2}/min; left={} closer={} cutscene={} pool={} paused={} fps={} disc={} prio={}) \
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
                    kind,
                    owner_id,
                    model,
                    pos: p,
                    vel: v,
                    heading,
                    vehicle_net_id,
                    seat_index,
                    in_combat,
                    tier,
                    last_updated_ms: 0,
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
            kind,
            model: 0x1001,
            pos,
            vel: [0.0; 3],
            heading: 0.0,
            vehicle_net_id: None,
            seat_index: 0,
            in_combat,
        }
    }

    fn veh_spec(kind: WorldEntityKind, pos: [f32; 3], vel: [f32; 3]) -> WorldEntitySpec {
        WorldEntitySpec {
            kind,
            model: 0x2002,
            pos,
            vel,
            heading: 0.0,
            vehicle_net_id: None,
            seat_index: 0,
            in_combat: false,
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
        let bot = PlayerZoneInput { is_headless_bot: true, ..PlayerZoneInput::healthy(1, [60.0, 60.0, 0.0]) };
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
        // Sticky: the bot never wins it back, even with the real player paused or under pressure.
        let paused = PlayerZoneInput { paused: true, ..real };
        z.update_players(&[bot, paused], 3_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        let busy = PlayerZoneInput { ped_pool_pct: 99, ..real };
        z.update_players(&[bot, busy], 3_500);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        // A bot with a mission-like priority lock but no sim claim is still headless: ignored.
        z.set_priority_owner(1, true);
        z.update_players(&[bot, real], 4_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        // "Simulate Open World: ON": the claim makes it a real candidate with the priority lock.
        let simulating = PlayerZoneInput { is_headless_bot: false, ..bot };
        z.update_players(&[simulating, real], 5_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 1);
        // "OFF": ownership goes straight back to the real player.
        z.set_priority_owner(1, false);
        let ev = z.update_players(&[bot, real], 6_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 2);
        assert!(ev.iter().any(|e| matches!(e, ZoneEvent::OwnerChanged { new_owner: 2, reason: MigrationReason::RealPlayerPriority, .. })));
        // Two real players: the headless flag changes nothing between them (first in cell wins).
        let mut z = ZoneAuthority::new(PopulationProfile::Light);
        let a = PlayerZoneInput::healthy(3, [30.0, 30.0, 0.0]);
        let b = PlayerZoneInput::healthy(4, [64.0, 64.0, 0.0]);
        z.update_players(&[a], 1_000);
        z.update_players(&[a, b, bot], 2_000);
        assert_eq!(z.assignment(cell).unwrap().owner_id, 3);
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

        assert!(!z.model_due(2, id, 1_500, 1_000));
        // Stationary until keepalive (2000 ms) -> suppressed at +1000 ms, emitted at +2000 ms.
        assert!(z.plan_recipient_ops(2, 2_500).is_empty());
        let ka = z.plan_recipient_ops(2, 3_500);
        assert!(z.model_due(2, id, 3_500, 1_000));
        assert!(!z.model_due(2, id, 3_600, 1_000));
        assert!(matches!(ka.as_slice(), [WorldWireOp::Update { id: uid, .. }] if *uid == id));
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
                kind: if i % 3 == 0 { WorldEntityKind::TrafficVehicle } else { WorldEntityKind::Npc },
                owner_id: 1,
                model: 0xdead_beef + u64::from(i),
                pos: [i as f32, 2.0, 3.0],
                vel: [0.5, 0.0, 0.0],
                heading: 1.25,
                vehicle_net_id: if i % 3 == 1 && i > 3 { Some(i - 1) } else { None },
                seat_index: DRIVER_SEAT,
                in_combat: i % 2 == 0,
                tier: SyncTier::Tier1,
                last_updated_ms: 0,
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
}
