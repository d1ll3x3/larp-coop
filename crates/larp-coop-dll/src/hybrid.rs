//! Hybrid remote traffic (opt-in `LARP_COOP_SYNC_HYBRID`): kinematic trajectory playback for remote
//! ambient ground vehicles, handed to physics ahead of any interaction.
//!
//! Pure logic, no engine calls. One exclusive arbiter per entity and tick decides who writes the
//! body: the kinematic player (frozen body placed on the owner's trajectory) or the existing
//! physics controller (Trajectory). It never runs both on the same tick.
//!
//! Trajectory source: the slot the bridge already interpolates from genuine samples (`PopVehInterp`,
//! 100 ms buffer, bounded coasting). The kinematic player does not interpolate again (no double
//! prediction); it only adds the same bounded intra-tick lead the physics smoother uses, caps the
//! per-tick displacement and checks the swept path.
//!
//! Interaction risk: time to closest approach and distance against the local player and other
//! bodies, plus explicit triggers (player entering or inside, damage). Hysteresis and a minimum
//! physics time prevent flapping.

use crate::walk::Vec3;

/// Extra intra-tick lead (ms) on the slot, the same bound the physics smoother uses.
pub const KIN_INTRA_MAX_MS: f64 = 25.0;
/// Per-tick displacement allowance over the trajectory speed (m/s) for a kinematic body.
pub const KIN_CATCHUP_MPS: f32 = 6.0;
/// A slot that moves farther than this beyond its own speed in one tick is a jump (teleport upstream).
pub const KIN_JUMP_M: f32 = 25.0;
/// A moving vehicle whose newest genuine sample (`slot.age_ms`, written by the bridge) is older
/// than this has a stale trajectory: hold the body where it is. A parked vehicle is never stale
/// (its slot legitimately does not change).
pub const KIN_STALE_MS: f64 = 1_500.0;
/// Enter physics when the time to closest approach is below this and the approach is close.
pub const RISK_TTC_ENTER_S: f32 = 2.0;
/// Closest-approach distance (m) that counts as a possible contact.
pub const RISK_CONTACT_M: f32 = 4.5;
/// Enter physics whenever another relevant body is this close (m).
pub const RISK_NEAR_ENTER_M: f32 = 14.0;
/// Return to kinematic only beyond this distance (m) from every relevant body...
pub const RISK_NEAR_EXIT_M: f32 = 24.0;
/// ...and with no predicted contact within this time (s).
pub const RISK_TTC_EXIT_S: f32 = 4.0;
/// Minimum time (ms) in physics before returning to kinematic.
pub const PHYSICS_MIN_MS: f64 = 3_000.0;
/// A physics body rejoins the kinematic trajectory only within this error (m) of it.
pub const REJOIN_MAX_ERR_M: f32 = 2.0;

/// Who writes the body this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Frozen body placed on the owner's trajectory by coordinates.
    #[default]
    Kinematic,
    /// Physics body steered by the existing controller (Trajectory).
    Physics,
}

/// Explicit interaction triggers from the game side.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Triggers {
    /// The local player sits in, enters or is entering this vehicle.
    pub player_inside_or_entering: bool,
    /// The body was hit or damaged recently.
    pub damaged: bool,
    /// Ground collision is loaded under the body (physics is only safe with ground).
    pub ground_loaded: bool,
}

/// A body the arbiter must not run into (local player, local vehicles, other remote bodies).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Other {
    pub pos: Vec3,
    pub vel: Vec3,
}

/// Interaction risk against the nearest relevant body.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Risk {
    /// Smallest current distance (m, 2D, same level only).
    pub min_dist: f32,
    /// Smallest time (s) to a predicted closest approach under [`RISK_CONTACT_M`] (`INFINITY` = none).
    pub ttc: f32,
}

const SAME_LEVEL_DZ_M: f32 = 3.0;

/// Time-to-closest-approach risk of `pos`/`vel` against `others` (straight-line prediction).
pub fn interaction_risk(pos: Vec3, vel: Vec3, others: &[Other]) -> Risk {
    let mut min_dist = f32::INFINITY;
    let mut ttc = f32::INFINITY;
    for o in others {
        if !o.pos.iter().chain(&o.vel).all(|c| c.is_finite()) || (o.pos[2] - pos[2]).abs() > SAME_LEVEL_DZ_M {
            continue;
        }
        let rx = o.pos[0] - pos[0];
        let ry = o.pos[1] - pos[1];
        let d = rx.hypot(ry);
        min_dist = min_dist.min(d);
        if d <= RISK_CONTACT_M {
            ttc = 0.0;
            continue;
        }
        let vx = o.vel[0] - vel[0];
        let vy = o.vel[1] - vel[1];
        let v2 = vx * vx + vy * vy;
        if v2 < 1e-6 {
            continue;
        }
        let t = -(rx * vx + ry * vy) / v2;
        if t <= 0.0 {
            continue;
        }
        let cx = rx + vx * t;
        let cy = ry + vy * t;
        if cx.hypot(cy) <= RISK_CONTACT_M {
            ttc = ttc.min(t);
        }
    }
    Risk { min_dist, ttc }
}

/// Per-entity hybrid state: identity, mode and the last slot seen.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HybridState {
    identity: Option<(u16, u16, u8)>,
    pub mode: Mode,
    mode_since_ms: f64,
    last_slot: Option<(Vec3, Vec3, f64)>,
    last_change_ms: f64,
    last_tick_ms: Option<f64>,
    /// Slot position on the previous tick, to measure the trajectory's real advance rate.
    prev_slot_pos: Option<Vec3>,
}

/// What the arbiter asks the engine side to do this tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Plan {
    /// Kinematic: put the frozen body at `pos` with `heading` (path already checked free by the
    /// caller with [`crate::pool::traffic_path_free`]; if not free, hold instead).
    Place { pos: Vec3, heading: f32, teleport: bool },
    /// Kinematic: keep the frozen body where it is (stale trajectory or nothing safe to do).
    Hold,
    /// Switch to physics now: unfreeze, one velocity write `vel`, then the physics controller.
    EnterPhysics { vel: Vec3 },
    /// Physics controller owns the body this tick.
    Physics,
    /// Switch back to kinematic now: freeze the body where it is; placements resume next tick.
    LeavePhysics,
}

/// Why a state was reset (diagnosis).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reset {
    Identity,
    Jump,
    Absence,
}

impl HybridState {
    /// Clears everything (flag off, identity change, ownership loss).
    pub fn reset(&mut self) {
        *self = HybridState::default();
    }

    /// One tick. `here` is the body's current position, `body_vel` its current velocity (physics),
    /// `identity` = `(net_id, entity_gen, owner)`.
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        identity: (u16, u16, u8),
        slot_pos: Vec3,
        slot_vel: Vec3,
        slot_heading: f32,
        sample_age_ms: f64,
        here: Vec3,
        risk: Risk,
        trig: Triggers,
        now_ms: f64,
    ) -> (Plan, Option<Reset>) {
        let mut reset = None;
        if self.identity != Some(identity) {
            let had = self.identity.is_some();
            let mode = self.mode;
            self.reset();
            self.identity = Some(identity);
            self.mode = mode;
            self.mode_since_ms = now_ms;
            if had {
                reset = Some(Reset::Identity);
            }
        }
        let dt_s = self.last_tick_ms.map_or(1.0 / 60.0, |t| ((now_ms - t) / 1000.0).clamp(0.001, 0.1) as f32);
        self.last_tick_ms = Some(now_ms);
        let mut jumped = false;
        match self.last_slot {
            Some((p, v, t)) => {
                let changed = far2(p, slot_pos) > 1e-4 || far2(v, slot_vel) > 1e-4;
                if changed {
                    let dt = ((now_ms - t) / 1000.0).max(0.0) as f32;
                    let pred = [p[0] + v[0] * dt, p[1] + v[1] * dt, p[2]];
                    if far2(pred, slot_pos) > KIN_JUMP_M {
                        jumped = true;
                        reset = Some(Reset::Jump);
                    }
                    self.last_slot = Some((slot_pos, slot_vel, now_ms));
                    self.last_change_ms = now_ms;
                }
            }
            None => {
                self.last_slot = Some((slot_pos, slot_vel, now_ms));
                self.last_change_ms = now_ms;
            }
        }
        let moving = slot_vel[0].hypot(slot_vel[1]) >= 0.5;
        let stale = moving && sample_age_ms > KIN_STALE_MS;
        if stale && reset.is_none() && self.mode == Mode::Kinematic {
            reset = Some(Reset::Absence);
        }
        // Allowance: the trajectory's declared speed or its real advance this tick, whichever is
        // larger (an interpolated slot can move faster than its blended velocity says).
        let advance = self.prev_slot_pos.map_or(0.0, |p| if jumped { 0.0 } else { far2(p, slot_pos) / dt_s });
        self.prev_slot_pos = Some(slot_pos);
        let speed = slot_vel[0].hypot(slot_vel[1]).max(advance);
        let must_physics = trig.player_inside_or_entering || trig.damaged || risk.ttc <= RISK_TTC_ENTER_S || risk.min_dist <= RISK_NEAR_ENTER_M;
        let calm = !trig.player_inside_or_entering
            && !trig.damaged
            && risk.ttc > RISK_TTC_EXIT_S
            && risk.min_dist > RISK_NEAR_EXIT_M;

        match self.mode {
            Mode::Kinematic => {
                if must_physics {
                    if trig.ground_loaded {
                        self.mode = Mode::Physics;
                        self.mode_since_ms = now_ms;
                        // Continuity: the single impulse is the trajectory's own velocity.
                        let vel = if stale { [0.0; 3] } else { slot_vel };
                        return (Plan::EnterPhysics { vel }, reset);
                    }
                    // No ground: physics would drop the body. Keep it frozen and still (brake).
                    return (Plan::Hold, reset);
                }
                if stale {
                    return (Plan::Hold, reset);
                }
                let lead = (((now_ms - self.last_change_ms).clamp(0.0, KIN_INTRA_MAX_MS)) / 1000.0) as f32;
                let want = [slot_pos[0] + slot_vel[0] * lead, slot_pos[1] + slot_vel[1] * lead, slot_pos[2] + slot_vel[2] * lead];
                if jumped {
                    return (Plan::Place { pos: want, heading: slot_heading, teleport: true }, reset);
                }
                let cap = (speed + KIN_CATCHUP_MPS) * dt_s;
                let d = far3(here, want);
                let pos = if d <= cap || !here.iter().all(|c| c.is_finite()) {
                    want
                } else {
                    let f = cap / d;
                    [here[0] + (want[0] - here[0]) * f, here[1] + (want[1] - here[1]) * f, here[2] + (want[2] - here[2]) * f]
                };
                (Plan::Place { pos, heading: slot_heading, teleport: false }, reset)
            }
            Mode::Physics => {
                let held = now_ms - self.mode_since_ms >= PHYSICS_MIN_MS;
                let on_track = far2(here, slot_pos) <= REJOIN_MAX_ERR_M;
                if held && calm && on_track && !stale {
                    self.mode = Mode::Kinematic;
                    self.mode_since_ms = now_ms;
                    return (Plan::LeavePhysics, reset);
                }
                (Plan::Physics, reset)
            }
        }
    }
}

fn far2(a: Vec3, b: Vec3) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

fn far3(a: Vec3, b: Vec3) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: (u16, u16, u8) = (7, 1, 2);
    fn calm() -> Risk {
        Risk { min_dist: 200.0, ttc: f32::INFINITY }
    }
    fn ground() -> Triggers {
        Triggers { ground_loaded: true, ..Triggers::default() }
    }

    #[test]
    fn far_vehicle_follows_the_trajectory_kinematically_without_snaps() {
        let mut h = HybridState::default();
        let mut here = [0.0, 0.0, 0.0];
        let mut max_step = 0.0f32;
        for k in 0..300 {
            let t = f64::from(k) * 16.0;
            let y = 12.0 * t as f32 / 1000.0;
            let (plan, reset) = h.step(ID, [0.0, y, 0.0], [0.0, 12.0, 0.0], 0.0, 0.0, here, calm(), ground(), t);
            assert!(reset.is_none());
            match plan {
                Plan::Place { pos, teleport, .. } => {
                    assert!(!teleport);
                    max_step = max_step.max(far3(here, pos));
                    here = pos;
                }
                p => panic!("unexpected {p:?}"),
            }
        }
        assert!((here[1] - 12.0 * 4.784).abs() < 0.5, "{here:?}");
        assert!(max_step < (12.0 + KIN_CATCHUP_MPS) * 0.017 + 1e-3, "{max_step}");
    }

    #[test]
    fn predicted_contact_hands_over_to_physics_with_the_trajectory_velocity() {
        let mut h = HybridState::default();
        let _ = h.step(ID, [0.0; 3], [0.0, 10.0, 0.0], 0.0, 0.0, [0.0; 3], calm(), ground(), 0.0);
        // Player car 30 m ahead coming head-on at 10 m/s: closest approach in 1.5 s.
        let r = interaction_risk([0.0; 3], [0.0, 10.0, 0.0], &[Other { pos: [0.0, 30.0, 0.0], vel: [0.0, -10.0, 0.0] }]);
        assert!(r.ttc > 1.4 && r.ttc < 1.6, "{r:?}");
        let (plan, _) = h.step(ID, [0.0, 0.16, 0.0], [0.0, 10.0, 0.0], 0.0, 0.0, [0.0, 0.16, 0.0], r, ground(), 16.0);
        assert_eq!(plan, Plan::EnterPhysics { vel: [0.0, 10.0, 0.0] });
        assert_eq!(h.mode, Mode::Physics);
    }

    #[test]
    fn crossing_paths_and_side_by_side_traffic_are_judged_correctly() {
        // Crossing: other car 20 m to the right moving left at 10 m/s, we move up at 10 m/s.
        let r = interaction_risk([0.0; 3], [0.0, 10.0, 0.0], &[Other { pos: [20.0, 20.0, 0.0], vel: [-10.0, 0.0, 0.0] }]);
        assert!(r.ttc < 2.2, "{r:?}");
        // Same direction, adjacent lane 3.5 m away, same speed: close but no predicted contact.
        let r = interaction_risk([0.0; 3], [0.0, 10.0, 0.0], &[Other { pos: [3.5, 40.0, 0.0], vel: [0.0, 10.0, 0.0] }]);
        assert!(r.ttc.is_infinite());
        // A deck 6 m above never counts.
        let r = interaction_risk([0.0; 3], [0.0, 10.0, 0.0], &[Other { pos: [0.0, 5.0, 6.0], vel: [0.0; 3] }]);
        assert!(r.min_dist.is_infinite());
    }

    #[test]
    fn no_ground_means_hold_never_physics() {
        let mut h = HybridState::default();
        let near = Risk { min_dist: 5.0, ttc: 0.5 };
        let (plan, _) = h.step(ID, [0.0; 3], [0.0, 10.0, 0.0], 0.0, 0.0, [0.0; 3], near, Triggers::default(), 0.0);
        assert_eq!(plan, Plan::Hold);
        assert_eq!(h.mode, Mode::Kinematic);
    }

    #[test]
    fn hysteresis_minimum_physics_time_and_rejoin_only_on_track() {
        let mut h = HybridState::default();
        let near = Risk { min_dist: 10.0, ttc: f32::INFINITY };
        assert!(matches!(h.step(ID, [0.0; 3], [0.0; 3], 0.0, 0.0, [0.0; 3], near, ground(), 0.0).0, Plan::EnterPhysics { .. }));
        // Calm again after 1 s: still physics (minimum time).
        assert_eq!(h.step(ID, [0.0; 3], [0.0; 3], 0.0, 0.0, [0.0; 3], calm(), ground(), 1_000.0).0, Plan::Physics);
        // Between enter and exit distances after the minimum time: physics (hysteresis).
        let mid = Risk { min_dist: 18.0, ttc: f32::INFINITY };
        assert_eq!(h.step(ID, [0.0; 3], [0.0; 3], 0.0, 0.0, [0.0; 3], mid, ground(), 4_000.0).0, Plan::Physics);
        // Calm but the body is 5 m off the trajectory: stays physics until it rejoins.
        assert_eq!(h.step(ID, [0.0; 3], [0.0; 3], 0.0, 0.0, [5.0, 0.0, 0.0], calm(), ground(), 4_100.0).0, Plan::Physics);
        assert_eq!(h.step(ID, [0.0; 3], [0.0; 3], 0.0, 0.0, [1.0, 0.0, 0.0], calm(), ground(), 4_200.0).0, Plan::LeavePhysics);
        assert_eq!(h.mode, Mode::Kinematic);
        // A parked car whose slot never changes is not stale.
        let mut p = HybridState::default();
        for k in 0..200 {
            let (plan, r) = p.step(ID, [5.0, 5.0, 0.0], [0.0; 3], 0.0, 9_000.0, [5.0, 5.0, 0.0], calm(), ground(), f64::from(k) * 16.0);
            assert!(r.is_none() && matches!(plan, Plan::Place { .. }), "{plan:?}");
        }
    }

    #[test]
    fn identity_jump_and_absence_reset_the_history() {
        let mut h = HybridState::default();
        let _ = h.step(ID, [0.0; 3], [0.0, 10.0, 0.0], 0.0, 0.0, [0.0; 3], calm(), ground(), 0.0);
        // New generation: identity reset.
        let (_, r) = h.step((7, 2, 2), [0.0, 0.16, 0.0], [0.0, 10.0, 0.0], 0.0, 0.0, [0.0, 0.16, 0.0], calm(), ground(), 16.0);
        assert_eq!(r, Some(Reset::Identity));
        // New owner: identity reset.
        let (_, r) = h.step((7, 2, 3), [0.0, 0.32, 0.0], [0.0, 10.0, 0.0], 0.0, 0.0, [0.0, 0.32, 0.0], calm(), ground(), 32.0);
        assert_eq!(r, Some(Reset::Identity));
        // Upstream teleport: one teleport placement, flagged.
        let (p, r) = h.step((7, 2, 3), [300.0, 0.0, 0.0], [0.0, 10.0, 0.0], 0.0, 0.0, [0.0, 0.32, 0.0], calm(), ground(), 48.0);
        assert_eq!(r, Some(Reset::Jump));
        assert!(matches!(p, Plan::Place { teleport: true, .. }));
        // Moving vehicle whose newest genuine sample is 1.6 s old: hold, absence.
        let (p, r) = h.step((7, 2, 3), [300.0, 0.0, 0.0], [0.0, 10.0, 0.0], 0.0, 1_600.0, [300.0, 0.0, 0.0], calm(), ground(), 1_700.0);
        assert_eq!((p, r), (Plan::Hold, Some(Reset::Absence)));
    }

    #[test]
    fn player_entering_or_damage_always_hands_over() {
        for trig in [
            Triggers { player_inside_or_entering: true, ground_loaded: true, ..Triggers::default() },
            Triggers { damaged: true, ground_loaded: true, ..Triggers::default() },
        ] {
            let mut h = HybridState::default();
            assert!(matches!(h.step(ID, [0.0; 3], [0.0; 3], 0.0, 0.0, [0.0; 3], calm(), trig, 0.0).0, Plan::EnterPhysics { .. }));
            // While the trigger stays, never back to kinematic, whatever the time.
            assert_eq!(h.step(ID, [0.0; 3], [0.0; 3], 0.0, 0.0, [0.0; 3], calm(), trig, 60_000.0).0, Plan::Physics);
        }
    }

    #[test]
    fn a_slot_moving_faster_than_its_declared_velocity_is_still_followed() {
        let mut h = HybridState::default();
        let mut here = [0.0f32; 3];
        for k in 0..200 {
            let t = f64::from(k) * 16.0;
            // Moves 20 m/s but declares 8 m/s (blended velocity lagging an acceleration).
            let y = 20.0 * t as f32 / 1000.0;
            if let (Plan::Place { pos, .. }, _) = h.step(ID, [0.0, y, 0.0], [0.0, 8.0, 0.0], 0.0, 0.0, here, calm(), ground(), t) {
                here = pos;
            }
        }
        assert!((here[1] - 20.0 * 3.184).abs() < 1.0, "{here:?}");
    }

    #[test]
    fn a_body_behind_its_trajectory_closes_the_gap_without_a_snap() {
        let mut h = HybridState::default();
        // Body 10 m behind a slot moving at 10 m/s: per-tick move <= (10 + 6) m/s.
        let mut here = [0.0, -10.0, 0.0];
        let _ = h.step(ID, [0.0, 0.0, 0.0], [0.0, 10.0, 0.0], 0.0, 0.0, here, calm(), ground(), 0.0);
        for k in 1..120 {
            let t = f64::from(k) * 16.0;
            let y = 10.0 * t as f32 / 1000.0;
            if let (Plan::Place { pos, .. }, _) = h.step(ID, [0.0, y, 0.0], [0.0, 10.0, 0.0], 0.0, 0.0, here, calm(), ground(), t) {
                assert!(far3(here, pos) <= 16.0 * 0.016 + 1e-3, "step {} at {t}", far3(here, pos));
                here = pos;
            }
        }
        assert!((here[1] - 10.0 * 1.904).abs() < 0.5, "caught up: {here:?}");
    }

    #[test]
    fn frame_rate_does_not_change_the_path() {
        for fps in [30.0f64, 60.0, 144.0] {
            let mut h = HybridState::default();
            let mut here = [0.0f32; 3];
            let dt = 1000.0 / fps;
            let mut t = 0.0;
            while t < 3_000.0 {
                let y = 9.0 * t as f32 / 1000.0;
                if let (Plan::Place { pos, .. }, _) = h.step(ID, [0.0, y, 0.0], [0.0, 9.0, 0.0], 0.0, 0.0, here, calm(), ground(), t) {
                    here = pos;
                }
                t += dt;
            }
            assert!((here[1] - 27.0).abs() < 0.6, "fps {fps}: {here:?}");
        }
    }
}
