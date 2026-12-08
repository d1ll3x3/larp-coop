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
    since: f64,
}

/// Outcome of one [`WaypointTeleporter::tick`] step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TeleportOutcome {
    Idle,
    Streaming,
    Landed { at: Vec3 },
    TimedOut { at: Vec3 },
}

/// Collision-safe asynchronous teleport to the map waypoint.
#[derive(Debug, Default, Clone, Copy)]
pub struct WaypointTeleporter {
    pending: Option<PendingWaypointTp>,
}

impl WaypointTeleporter {
    pub fn is_active(&self) -> bool {
        self.pending.is_some()
    }

    /// Begins a waypoint teleport for `entity` (`me` or the driven vehicle).
    pub fn start(&mut self, w: &mut impl WaypointTeleportWorld, entity: Entity, is_vehicle: bool, waypoint: Vec3, now: f64) -> TeleportOutcome {
        self.cancel(w);
        if !waypoint[0].is_finite() || !waypoint[1].is_finite() {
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
        self.pending = Some(PendingWaypointTp { entity, is_vehicle, xy, fallback_z: initial_z, since: now });
        TeleportOutcome::Streaming
    }

    pub fn cancel(&mut self, w: &mut impl WaypointTeleportWorld) {
        if let Some(p) = self.pending.take() {
            w.set_frozen(p.entity, false);
        }
    }

    pub fn tick(&mut self, w: &mut impl WaypointTeleportWorld, now: f64) -> TeleportOutcome {
        let Some(p) = self.pending else {
            return TeleportOutcome::Idle;
        };
        w.request_collision([p.xy[0], p.xy[1], p.fallback_z]);
        if let Some(gz) = Self::probe_any_ground(w, p.xy, p.fallback_z) {
            let at = [p.xy[0], p.xy[1], gz + if p.is_vehicle { 0.75 } else { 0.5 }];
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

    fn probe_any_ground(w: &mut impl WaypointTeleportWorld, xy: [f32; 2], hint_z: f32) -> Option<f32> {
        if hint_z.is_finite()
            && hint_z.abs() > 1.0
            && let Some(gz) = w.probe_ground([xy[0], xy[1], hint_z + 25.0])
        {
            return Some(gz);
        }
        for z in WAYPOINT_PROBE_ZS {
            if let Some(gz) = w.probe_ground([xy[0], xy[1], z]) {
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
    }

    impl WaypointTeleportWorld for FakeTpWorld {
        fn request_collision(&mut self, _at: Vec3) {}
        fn probe_ground(&mut self, _at: Vec3) -> Option<f32> {
            self.ground
        }
        fn set_coords(&mut self, _entity: Entity, at: Vec3) {
            self.last_pos = Some(at);
        }
        fn set_frozen(&mut self, _entity: Entity, frozen: bool) {
            self.frozen = frozen;
        }
        fn ground_vehicle(&mut self, _entity: Entity) {
            self.grounded = true;
        }
    }

    #[test]
    fn waypoint_teleporter_waits_for_ground_collision_and_always_unfreezes() {
        let mut w = FakeTpWorld { ground: None, frozen: false, last_pos: None, grounded: false };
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
}
