//! Pure state machines for Co-op Trainer local sandbox actions:
//!
//! 1. [`VehicleSpawnQueue`]: 3-step async shared vehicle spawner (`IsModelValid` ->
//!    `RequestModel` / `HasModelLoaded` (3 s timeout) -> `Site::VehicleRequest` +
//!    pool appearance scan (3 s timeout) -> ground + register with `coop-server`).
//! 2. [`WaypointTeleporter`]: 2-step async collision-safe teleport to the active
//!    map waypoint (`RequestCollisionAtCoord` + multi-altitude `GetGroundZ` probe
//!    with guaranteed unfreeze within 1.2 s).

use crate::native::Entity;
use crate::walk::{Vec3, far};

/// Distance ahead of the local player where sandbox vehicles spawn (m).
pub const SPAWN_AHEAD_M: f32 = 4.5;
/// Wider clearance ahead of the player when spawning fixed-wing aircraft or helicopters (m).
pub const SPAWN_AHEAD_AIR_M: f32 = 9.5;
/// Timeout waiting for `HasModelLoaded` (ms).
pub const SPAWN_MODEL_TIMEOUT_MS: f64 = 3_000.0;
/// Timeout waiting for the newly requested vehicle to appear in the pool (ms).
pub const SPAWN_APPEAR_TIMEOUT_MS: f64 = 3_000.0;
/// Search radius around the requested point for the newly appeared vehicle (m).
pub const SPAWN_FIND_RADIUS_M: f32 = 25.0;
/// Timeout waiting for ground collision to stream after a waypoint warp (ms).
pub const WAYPOINT_TP_TIMEOUT_MS: f64 = 1_200.0;
/// Initial altitude used when the waypoint's own Z coordinate is unknown (`<= 1.0`).
pub const WAYPOINT_FALLBACK_Z: f32 = 120.0;
/// Probe altitudes checked top-down via `GET_GROUND_Z_AND_NORMAL_FOR_3D_COORD`.
pub const WAYPOINT_PROBE_ZS: [f32; 6] = [800.0, 450.0, 220.0, 100.0, 45.0, 15.0];

/// Computes the spawn position `dist_m` metres in front of `pos` along `heading`
/// (title convention: `0` = North `+Y`, counter-clockwise).
pub fn ahead_spawn_point(pos: Vec3, heading: f32, dist_m: f32) -> Vec3 {
    let (sh, ch) = heading.sin_cos();
    [pos[0] - dist_m * sh, pos[1] + dist_m * ch, pos[2] + 0.35]
}

/// Engine operations needed by [`VehicleSpawnQueue`], abstracted for deterministic unit tests.
pub trait SandboxSpawnWorld {
    fn can_spawn(&self) -> bool;
    fn model_valid(&mut self, model: u64) -> bool;
    fn request_model(&mut self, model: u64) -> bool;
    fn model_loaded(&mut self, model: u64) -> bool;
    fn release_model(&mut self, model: u64);
    fn vehicles(&mut self) -> Vec<usize>;
    fn ask_vehicle(&mut self, model: u64, at: Vec3, heading: f32) -> bool;
    fn vehicle_model(&mut self, record: usize) -> Option<u64>;
    fn script_id(&mut self, record: usize) -> Option<Entity>;
    fn coords(&mut self, id: Entity) -> Option<Vec3>;
}

/// Outcome of one [`VehicleSpawnQueue::tick`] step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SpawnOutcome {
    Idle,
    Working,
    Spawned { id: Entity, model: u64, at: Vec3, heading: f32 },
    Failed { model: u64, reason: &'static str },
}

#[derive(Debug, Clone, PartialEq)]
enum SpawnStage {
    Idle,
    LoadingModel { model: u64, at: Vec3, heading: f32, since: f64, asked: bool },
    WaitingAppear { model: u64, at: Vec3, heading: f32, since: f64, before: Vec<usize> },
}

/// Asynchronous 3-step shared vehicle spawner.
#[derive(Debug, Clone)]
pub struct VehicleSpawnQueue {
    stage: SpawnStage,
}

impl Default for VehicleSpawnQueue {
    fn default() -> VehicleSpawnQueue {
        VehicleSpawnQueue { stage: SpawnStage::Idle }
    }
}

impl VehicleSpawnQueue {
    pub fn is_busy(&self) -> bool {
        !matches!(self.stage, SpawnStage::Idle)
    }

    /// Starts a new spawn request (replaces any idle state; if busy, releases previous model first).
    pub fn start(&mut self, w: &mut impl SandboxSpawnWorld, model: u64, at: Vec3, heading: f32, now: f64) -> Option<&'static str> {
        if model == 0 || !at.iter().all(|c| c.is_finite()) || !heading.is_finite() {
            return Some("invalid model or spawn coordinates");
        }
        if !w.can_spawn() {
            return Some("vehicle spawner unavailable in this build");
        }
        self.cancel(w);
        if !w.model_valid(model) {
            return Some("model hash is not valid in build 1.0.2.1");
        }
        self.stage = SpawnStage::LoadingModel { model, at, heading, since: now, asked: false };
        None
    }

    /// Cancels any active spawn request and releases its model reference cleanly.
    pub fn cancel(&mut self, w: &mut impl SandboxSpawnWorld) {
        match std::mem::replace(&mut self.stage, SpawnStage::Idle) {
            SpawnStage::Idle => {}
            SpawnStage::LoadingModel { model, asked: true, .. } | SpawnStage::WaitingAppear { model, .. } => {
                w.release_model(model);
            }
            SpawnStage::LoadingModel { asked: false, .. } => {}
        }
    }

    pub fn tick(&mut self, w: &mut impl SandboxSpawnWorld, now: f64) -> SpawnOutcome {
        match &mut self.stage {
            SpawnStage::Idle => SpawnOutcome::Idle,
            SpawnStage::LoadingModel { model, at, heading, since, asked } => {
                let (m, pos, h, start) = (*model, *at, *heading, *since);
                if !*asked {
                    if w.request_model(m) {
                        *asked = true;
                    } else if now - start >= SPAWN_MODEL_TIMEOUT_MS {
                        self.stage = SpawnStage::Idle;
                        return SpawnOutcome::Failed { model: m, reason: "model request cap busy" };
                    } else {
                        return SpawnOutcome::Working;
                    }
                }
                if w.model_loaded(m) {
                    let before = w.vehicles();
                    if !w.ask_vehicle(m, pos, h) {
                        w.release_model(m);
                        self.stage = SpawnStage::Idle;
                        return SpawnOutcome::Failed { model: m, reason: "engine rejected vehicle request" };
                    }
                    self.stage = SpawnStage::WaitingAppear { model: m, at: pos, heading: h, since: now, before };
                    return SpawnOutcome::Working;
                }
                if now - start >= SPAWN_MODEL_TIMEOUT_MS {
                    w.release_model(m);
                    self.stage = SpawnStage::Idle;
                    return SpawnOutcome::Failed { model: m, reason: "model load timed out" };
                }
                SpawnOutcome::Working
            }
            SpawnStage::WaitingAppear { model, at, heading, since, before } => {
                let (m, pos, h, start) = (*model, *at, *heading, *since);
                let live = w.vehicles();
                for rec in live {
                    if before.contains(&rec) {
                        continue;
                    }
                    if w.vehicle_model(rec) != Some(m) {
                        continue;
                    }
                    let Some(id) = w.script_id(rec) else { continue };
                    let Some(c) = w.coords(id) else { continue };
                    if far(c, pos) <= SPAWN_FIND_RADIUS_M {
                        w.release_model(m);
                        self.stage = SpawnStage::Idle;
                        return SpawnOutcome::Spawned { id, model: m, at: c, heading: h };
                    }
                }
                if now - start >= SPAWN_APPEAR_TIMEOUT_MS {
                    w.release_model(m);
                    self.stage = SpawnStage::Idle;
                    return SpawnOutcome::Failed { model: m, reason: "spawned vehicle did not appear in pool" };
                }
                SpawnOutcome::Working
            }
        }
    }
}

/// Engine operations needed by [`WaypointTeleporter`], abstracted for unit tests.
pub trait WaypointTeleportWorld {
    fn request_collision(&mut self, at: Vec3);
    fn probe_ground(&mut self, at: Vec3) -> Option<f32>;
    fn set_coords(&mut self, entity: Entity, at: Vec3);
    fn set_frozen(&mut self, entity: Entity, frozen: bool);
    fn ground_vehicle(&mut self, entity: Entity);
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PendingWaypointTp {
    entity: Entity,
    is_vehicle: bool,
    xy: [f32; 2],
    fallback_z: f32,
    near_z_only: bool,
    started_in_mission: bool,
    since: f64,
}

/// Outcome of one [`WaypointTeleporter::tick`] or [`WaypointTeleporter::tick_guarded`] step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TeleportOutcome {
    Idle,
    Streaming,
    Landed { at: Vec3 },
    TimedOut { at: Vec3 },
    Cancelled,
}

/// Collision-safe asynchronous teleport to the map waypoint or a known host elevation.
#[derive(Debug, Default, Clone, Copy)]
pub struct WaypointTeleporter {
    pending: Option<PendingWaypointTp>,
}

impl WaypointTeleporter {
    pub fn is_active(&self) -> bool {
        self.pending.is_some()
    }

    /// Returns the currently streaming `(entity, is_vehicle)` handle, if any.
    pub fn pending_entity(&self) -> Option<(Entity, bool)> {
        self.pending.map(|p| (p.entity, p.is_vehicle))
    }

    /// Whether the active streaming teleport is a voluntary regroup (`start_near_z`).
    pub fn is_regroup(&self) -> bool {
        self.pending.is_some_and(|p| p.near_z_only)
    }

    /// Whether the local player was already flagged `in_mission` when this teleport started.
    pub fn started_in_mission(&self) -> bool {
        self.pending.is_some_and(|p| p.started_in_mission)
    }

    /// Begins a waypoint teleport for `entity` (`me` or the driven vehicle).
    pub fn start(&mut self, w: &mut impl WaypointTeleportWorld, entity: Entity, is_vehicle: bool, waypoint: Vec3, now: f64) -> TeleportOutcome {
        self.cancel(w);
        if entity == [0, 0] || !waypoint[0].is_finite() || !waypoint[1].is_finite() {
            return TeleportOutcome::Idle;
        }
        let initial_z = if waypoint[2].is_finite() && waypoint[2].abs() > 1.0 {
            waypoint[2]
        } else {
            WAYPOINT_FALLBACK_Z
        };
        let xy = [waypoint[0], waypoint[1]];
        w.request_collision([xy[0], xy[1], initial_z]);
        if let Some(gz) = Self::probe_any_ground(w, xy, waypoint[2]) {
            let at = [xy[0], xy[1], gz + if is_vehicle { 0.75 } else { 0.5 }];
            w.set_coords(entity, at);
            w.set_frozen(entity, false);
            if is_vehicle {
                w.ground_vehicle(entity);
            }
            return TeleportOutcome::Landed { at };
        }
        let hold_at = [xy[0], xy[1], initial_z];
        w.set_frozen(entity, true);
        w.set_coords(entity, hold_at);
        self.pending = Some(PendingWaypointTp {
            entity,
            is_vehicle,
            xy,
            fallback_z: initial_z,
            near_z_only: false,
            started_in_mission: false,
            since: now,
        });
        TeleportOutcome::Streaming
    }

    /// Begins a voluntary regroup teleport to a known live 3D elevation `target`
    /// (never falls back to 120 m sky altitude at sea level and rejects roofs far above `target[2]`).
    pub fn start_near_z(&mut self, w: &mut impl WaypointTeleportWorld, entity: Entity, is_vehicle: bool, target: Vec3, now: f64) -> TeleportOutcome {
        self.start_near_z_with_mission(w, entity, is_vehicle, target, false, now)
    }

    /// Same as [`Self::start_near_z`], recording whether the local player was already in a
    /// mission at start so an unexpected mission transition mid-regroup cancels cleanly.
    pub fn start_near_z_with_mission(
        &mut self,
        w: &mut impl WaypointTeleportWorld,
        entity: Entity,
        is_vehicle: bool,
        target: Vec3,
        started_in_mission: bool,
        now: f64,
    ) -> TeleportOutcome {
        self.cancel(w);
        if entity == [0, 0] || !target.iter().all(|c| c.is_finite()) {
            return TeleportOutcome::Idle;
        }
        let xy = [target[0], target[1]];
        let hint_z = target[2];
        w.request_collision(target);
        if let Some(gz) = Self::probe_near_ground(w, xy, hint_z) {
            let at = [xy[0], xy[1], gz + if is_vehicle { 0.55 } else { 0.15 }];
            w.set_coords(entity, at);
            w.set_frozen(entity, false);
            if is_vehicle {
                w.ground_vehicle(entity);
            }
            return TeleportOutcome::Landed { at };
        }
        let hold_at = [xy[0], xy[1], hint_z + 0.5];
        w.set_frozen(entity, true);
        w.set_coords(entity, hold_at);
        self.pending = Some(PendingWaypointTp {
            entity,
            is_vehicle,
            xy,
            fallback_z: hold_at[2],
            near_z_only: true,
            started_in_mission,
            since: now,
        });
        TeleportOutcome::Streaming
    }

    pub fn cancel(&mut self, w: &mut impl WaypointTeleportWorld) {
        if let Some(p) = self.pending.take() {
            w.set_frozen(p.entity, false);
        }
    }

    /// Advances the active teleport only when local safety (`allow`) and entity ownership
    /// (`entity_still_owned`) both hold; otherwise cancels and unfreezes immediately.
    pub fn tick_guarded(
        &mut self,
        w: &mut impl WaypointTeleportWorld,
        allow: bool,
        entity_still_owned: bool,
        now: f64,
    ) -> TeleportOutcome {
        if self.pending.is_none() {
            return TeleportOutcome::Idle;
        }
        if !allow || !entity_still_owned {
            self.cancel(w);
            return TeleportOutcome::Cancelled;
        }
        self.tick(w, now)
    }

    pub fn tick(&mut self, w: &mut impl WaypointTeleportWorld, now: f64) -> TeleportOutcome {
        let Some(p) = self.pending else {
            return TeleportOutcome::Idle;
        };
        w.request_collision([p.xy[0], p.xy[1], p.fallback_z]);
        let found = if p.near_z_only {
            Self::probe_near_ground(w, p.xy, p.fallback_z - 0.5)
        } else {
            Self::probe_any_ground(w, p.xy, p.fallback_z)
        };
        if let Some(gz) = found {
            let lift = if p.is_vehicle {
                if p.near_z_only { 0.55 } else { 0.75 }
            } else if p.near_z_only {
                0.15
            } else {
                0.5
            };
            let at = [p.xy[0], p.xy[1], gz + lift];
            w.set_coords(p.entity, at);
            w.set_frozen(p.entity, false);
            if p.is_vehicle {
                w.ground_vehicle(p.entity);
            }
            self.pending = None;
            return TeleportOutcome::Landed { at };
        }
        if now - p.since >= WAYPOINT_TP_TIMEOUT_MS {
            let at = [p.xy[0], p.xy[1], p.fallback_z];
            w.set_frozen(p.entity, false);
            self.pending = None;
            return TeleportOutcome::TimedOut { at };
        }
        TeleportOutcome::Streaming
    }

    fn probe_near_ground(w: &mut impl WaypointTeleportWorld, xy: [f32; 2], hint_z: f32) -> Option<f32> {
        for dz in [2.0_f32, 0.6_f32] {
            if let Some(gz) = w.probe_ground([xy[0], xy[1], hint_z + dz])
                && gz.is_finite()
                && (gz - hint_z).abs() <= 6.0
            {
                return Some(gz);
            }
        }
        None
    }

    fn probe_any_ground(w: &mut impl WaypointTeleportWorld, xy: [f32; 2], hint_z: f32) -> Option<f32> {
        if hint_z.is_finite()
            && hint_z.abs() > 1.0
            && let Some(gz) = w.probe_ground([xy[0], xy[1], hint_z + 25.0])
            && gz.is_finite()
        {
            return Some(gz);
        }
        for z in WAYPOINT_PROBE_ZS {
            if let Some(gz) = w.probe_ground([xy[0], xy[1], z])
                && gz.is_finite()
            {
                return Some(gz);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeSpawnWorld {
        can_spawn: bool,
        valid: bool,
        loaded: bool,
        accept: bool,
        records: Vec<(usize, u64, Entity, Vec3)>,
        released: Vec<u64>,
    }

    impl SandboxSpawnWorld for FakeSpawnWorld {
        fn can_spawn(&self) -> bool {
            self.can_spawn
        }
        fn model_valid(&mut self, _model: u64) -> bool {
            self.valid
        }
        fn request_model(&mut self, _model: u64) -> bool {
            true
        }
        fn model_loaded(&mut self, _model: u64) -> bool {
            self.loaded
        }
        fn release_model(&mut self, model: u64) {
            self.released.push(model);
        }
        fn vehicles(&mut self) -> Vec<usize> {
            self.records.iter().map(|r| r.0).collect()
        }
        fn ask_vehicle(&mut self, _model: u64, _at: Vec3, _heading: f32) -> bool {
            self.accept
        }
        fn vehicle_model(&mut self, record: usize) -> Option<u64> {
            self.records.iter().find(|r| r.0 == record).map(|r| r.1)
        }
        fn script_id(&mut self, record: usize) -> Option<Entity> {
            self.records.iter().find(|r| r.0 == record).map(|r| r.2)
        }
        fn coords(&mut self, id: Entity) -> Option<Vec3> {
            self.records.iter().find(|r| r.2 == id).map(|r| r.3)
        }
    }

    #[test]
    fn vehicle_spawn_queue_completes_3_step_async_flow_and_releases_model() {
        let model = 0x3d45_e1e6_9ec0_9232;
        let at = ahead_spawn_point([10.0, 20.0, 5.0], 0.0, SPAWN_AHEAD_M);
        assert!((at[0] - 10.0).abs() < 1e-4 && (at[1] - 24.5).abs() < 1e-4);

        let mut w = FakeSpawnWorld {
            can_spawn: true,
            valid: true,
            loaded: false,
            accept: true,
            records: vec![(0x1000, model, [1, 1], at)],
            released: vec![],
        };
        let mut q = VehicleSpawnQueue::default();
        assert_eq!(q.start(&mut w, model, at, 0.0, 1_000.0), None);
        assert_eq!(q.tick(&mut w, 1_050.0), SpawnOutcome::Working);
        w.loaded = true;
        assert_eq!(q.tick(&mut w, 1_100.0), SpawnOutcome::Working);
        // Existing vehicle at same coords is ignored; new record is picked up.
        assert_eq!(q.tick(&mut w, 1_150.0), SpawnOutcome::Working);
        w.records.push((0x2000, model, [2, 2], [10.0, 24.8, 5.0]));
        assert_eq!(
            q.tick(&mut w, 1_200.0),
            SpawnOutcome::Spawned { id: [2, 2], model, at: [10.0, 24.8, 5.0], heading: 0.0 }
        );
        assert_eq!(w.released, vec![model]);
        assert!(!q.is_busy());
    }

    #[test]
    fn vehicle_spawn_queue_rejects_invalid_model_and_times_out_cleanly() {
        let model = 0x1234_5678_9abc_def0;
        let mut w = FakeSpawnWorld {
            can_spawn: true,
            valid: false,
            loaded: false,
            accept: true,
            records: vec![],
            released: vec![],
        };
        let mut q = VehicleSpawnQueue::default();
        assert!(q.start(&mut w, model, [0.0; 3], 0.0, 0.0).is_some());
        w.valid = true;
        assert_eq!(q.start(&mut w, model, [0.0; 3], 0.0, 1_000.0), None);
        assert_eq!(q.tick(&mut w, 1_500.0), SpawnOutcome::Working);
        assert!(matches!(q.tick(&mut w, 1_000.0 + SPAWN_MODEL_TIMEOUT_MS), SpawnOutcome::Failed { .. }));
        assert_eq!(w.released, vec![model]);
    }

    struct FakeTpWorld {
        ground: Option<f32>,
        frozen: bool,
        last_pos: Option<Vec3>,
        grounded: bool,
        unfrozen_entities: Vec<Entity>,
        coords_writes: usize,
    }

    impl FakeTpWorld {
        fn new(ground: Option<f32>) -> Self {
            Self {
                ground,
                frozen: false,
                last_pos: None,
                grounded: false,
                unfrozen_entities: Vec::new(),
                coords_writes: 0,
            }
        }
    }

    impl WaypointTeleportWorld for FakeTpWorld {
        fn request_collision(&mut self, _at: Vec3) {}
        fn probe_ground(&mut self, _at: Vec3) -> Option<f32> {
            self.ground
        }
        fn set_coords(&mut self, _entity: Entity, at: Vec3) {
            self.last_pos = Some(at);
            self.coords_writes += 1;
        }
        fn set_frozen(&mut self, entity: Entity, frozen: bool) {
            self.frozen = frozen;
            if !frozen {
                self.unfrozen_entities.push(entity);
            }
        }
        fn ground_vehicle(&mut self, _entity: Entity) {
            self.grounded = true;
        }
    }

    #[test]
    fn waypoint_teleporter_waits_for_ground_collision_and_always_unfreezes() {
        let mut w = FakeTpWorld::new(None);
        let mut tp = WaypointTeleporter::default();
        let ent = [7, 1];
        assert_eq!(tp.start(&mut w, ent, true, [500.0, -300.0, 0.0], 1_000.0), TeleportOutcome::Streaming);
        assert!(w.frozen);
        assert_eq!(tp.tick(&mut w, 1_200.0), TeleportOutcome::Streaming);
        w.ground = Some(24.0);
        assert_eq!(tp.tick(&mut w, 1_350.0), TeleportOutcome::Landed { at: [500.0, -300.0, 24.75] });
        assert!(!w.frozen && w.grounded);
        assert!(!tp.is_active());

        // Timeout guarantees unfreeze even if ground never resolves.
        w.ground = None;
        assert_eq!(tp.start(&mut w, ent, false, [100.0, 200.0, 0.0], 5_000.0), TeleportOutcome::Streaming);
        assert!(w.frozen);
        assert!(matches!(tp.tick(&mut w, 5_000.0 + WAYPOINT_TP_TIMEOUT_MS), TeleportOutcome::TimedOut { .. }));
        assert!(!w.frozen && !tp.is_active());
    }

    #[test]
    fn start_near_z_preserves_sea_level_and_rejects_high_roofs_above_host() {
        let ent = [9, 1];
        // 1. Sea-level host (`z = 0.4`, abs <= 1.0): lands immediately at beach level without freezing or jumping to 120 m.
        let mut w = FakeTpWorld::new(Some(0.35));
        let mut tp = WaypointTeleporter::default();
        assert_eq!(
            tp.start_near_z(&mut w, ent, false, [40.0, 50.0, 0.4], 1_000.0),
            TeleportOutcome::Landed { at: [40.0, 50.0, 0.5] }
        );
        assert!(!w.frozen && !tp.is_active());

        // 2. Host under an overpass/roof (`z = 10.0`, roof probe returns `28.0`): rejects the roof, streams,
        // and lands cleanly once the actual floor (`10.1`) resolves (or releases at `10.5` on timeout).
        w.ground = Some(28.0);
        assert_eq!(tp.start_near_z(&mut w, ent, false, [40.0, 50.0, 10.0], 2_000.0), TeleportOutcome::Streaming);
        assert_eq!(w.last_pos, Some([40.0, 50.0, 10.5]));
        assert_eq!(tp.tick(&mut w, 2_200.0), TeleportOutcome::Streaming);
        w.ground = Some(10.1);
        assert_eq!(
            tp.tick(&mut w, 2_300.0),
            TeleportOutcome::Landed { at: [40.0, 50.0, 10.25] }
        );
        assert!(!w.frozen && !tp.is_active());
    }

    #[test]
    fn guarded_waypoint_teleporter_cancels_and_unfreezes_on_interrupt_entity_loss_or_bad_probe() {
        let ped = [11, 1];
        let veh = [22, 1];
        let mut w = FakeTpWorld::new(None);
        let mut tp = WaypointTeleporter::default();

        // 1. Null entity handle is rejected without freezing.
        assert_eq!(tp.start(&mut w, [0, 0], false, [10.0, 20.0, 5.0], 100.0), TeleportOutcome::Idle);
        assert_eq!(tp.start_near_z(&mut w, [0, 0], false, [10.0, 20.0, 5.0], 100.0), TeleportOutcome::Idle);
        assert!(!w.frozen && !tp.is_active());

        // 2. Local interrupt (cutscene/loading/revival) mid-regroup cancels and unfreezes without extra coords writes.
        assert_eq!(
            tp.start_near_z_with_mission(&mut w, ped, false, [200.0, 300.0, 12.0], false, 1_000.0),
            TeleportOutcome::Streaming
        );
        assert!(w.frozen && tp.is_regroup() && !tp.started_in_mission());
        assert_eq!(tp.pending_entity(), Some((ped, false)));
        let writes_before = w.coords_writes;
        assert_eq!(tp.tick_guarded(&mut w, false, true, 1_100.0), TeleportOutcome::Cancelled);
        assert!(!w.frozen && !tp.is_active());
        assert_eq!(w.coords_writes, writes_before);
        assert_eq!(w.unfrozen_entities, vec![ped]);

        // 3. Losing ownership of a streaming vehicle (e.g. ejected/destroyed mid-warp) cancels and unfreezes it.
        w.unfrozen_entities.clear();
        assert_eq!(
            tp.start_near_z_with_mission(&mut w, veh, true, [400.0, 500.0, 15.0], true, 2_000.0),
            TeleportOutcome::Streaming
        );
        assert!(w.frozen && tp.started_in_mission());
        assert_eq!(tp.pending_entity(), Some((veh, true)));
        assert_eq!(tp.tick_guarded(&mut w, true, false, 2_100.0), TeleportOutcome::Cancelled);
        assert!(!w.frozen && !w.grounded && !tp.is_active());
        assert_eq!(w.unfrozen_entities, vec![veh]);

        // 4. Starting a new warp unfreezes the previous entity handle cleanly.
        w.unfrozen_entities.clear();
        assert_eq!(tp.start(&mut w, veh, true, [100.0, 100.0, 0.0], 3_000.0), TeleportOutcome::Streaming);
        assert!(w.frozen && !tp.is_regroup());
        assert_eq!(tp.start_near_z(&mut w, ped, false, [120.0, 120.0, 8.0], 3_100.0), TeleportOutcome::Streaming);
        assert_eq!(w.unfrozen_entities, vec![veh]);
        assert_eq!(tp.pending_entity(), Some((ped, false)));

        // 5. Non-finite ground probe is ignored instead of teleporting entity to NaN/Inf.
        w.ground = Some(f32::NAN);
        assert_eq!(tp.tick_guarded(&mut w, true, true, 3_200.0), TeleportOutcome::Streaming);
        w.ground = Some(f32::INFINITY);
        assert_eq!(tp.start(&mut w, ped, false, [50.0, 60.0, 20.0], 4_000.0), TeleportOutcome::Streaming);
        assert!(tp.is_active());
        tp.cancel(&mut w);
        assert!(!w.frozen && !tp.is_active());
    }
}
