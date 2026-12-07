//! Pure-Rust 3rd-person Bot spectate/control chase camera state machine.
//!
//! Activated whenever exclusive local input mute (`Control: Bot`) is live and a
//! remote player stand-in is spawned in the world. Drives the build `1.0.2.1`
//! scripted camera natives through [`CamWorld`] using `SET_CAM_COORD` +
//! `POINT_CAM_AT_COORD` (zero Euler gimbal lock, zero rigid attachment jitter)
//! and shifts world streaming focus via `SET_FOCUS_ENTITY` / `CLEAR_FOCUS`.
//!
//! Teardown is idempotent and guaranteed instant whenever mute clears, the
//! dead-man timeout fires, the target despawns, a cutscene begins, or the DLL
//! stops (`destroy_globally = true` on `DESTROY_CAM` so script-thread ownership
//! mismatches never leak a camera handle).

use std::f32::consts::{PI, TAU};

use crate::native::Entity;
use crate::walk::{Vec3, far};

/// `joaat("DEFAULT_SCRIPTED_CAMERA")` for `CREATE_CAMERA` (build `1.0.2.1`).
pub const DEFAULT_SCRIPTED_CAMERA_HASH: u32 = 0x0192_86a9;
/// Smooth transition duration in milliseconds when entering or leaving Bot camera.
pub const EASE_MS: i32 = 250;
/// Distance jump threshold (m) above which `SET_CAM_COORD` passes `cut_pos = true`.
pub const TELEPORT_CUT_M: f32 = 15.0;

// On-foot chase profile
pub const FOOT_DIST_BACK_M: f32 = 3.6;
pub const FOOT_HEIGHT_UP_M: f32 = 1.55;
pub const FOOT_LOOK_Z_M: f32 = 1.0;

// In-vehicle chase profile
pub const VEH_DIST_BACK_M: f32 = 6.2;
pub const VEH_HEIGHT_UP_M: f32 = 2.35;
pub const VEH_LOOK_Z_M: f32 = 0.95;

// FOV defaults & clamps (degrees)
pub const DEFAULT_FOV_DEG: f32 = 55.0;
pub const VEH_FOV_BONUS_DEG: f32 = 5.0;
pub const FOV_READ_MIN_DEG: f32 = 30.0;
pub const FOV_READ_MAX_DEG: f32 = 95.0;

// Exponential smoothing rates (1/s)
pub const YAW_SMOOTH_FOOT: f32 = 14.0;
pub const YAW_SMOOTH_VEH: f32 = 8.0;
pub const POS_SMOOTH: f32 = 16.0;
pub const LOOK_SMOOTH: f32 = 20.0;

/// Live entity & pose the 3rd-person Bot camera follows this tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BotCamTarget {
    /// Target entity to focus & follow (Bot's vehicle when seated, else Bot's ped).
    pub entity: Entity,
    /// Target entity world coordinates.
    pub pos: Vec3,
    /// Target heading in radians (`0` = North `+Y`, counter-clockwise).
    pub heading: f32,
    /// True when tracking a vehicle (selects wider chase profile & FOV).
    pub in_vehicle: bool,
}

/// Abstract camera & streaming-focus bridge implemented by the script-thread adapter.
pub trait CamWorld {
    fn create_camera(&mut self, cam_hash: u32, active: bool) -> i32;
    fn does_cam_exist(&mut self, cam: i32) -> bool;
    fn set_cam_active(&mut self, cam: i32, active: bool);
    fn set_cam_coord(&mut self, cam: i32, pos: Vec3, cut_pos: bool);
    fn set_cam_fov(&mut self, cam: i32, fov_deg: f32);
    fn point_cam_at_coord(&mut self, cam: i32, look_at: Vec3);
    fn render_script_cams(&mut self, render: bool, ease: bool, ease_ms: i32);
    fn destroy_cam(&mut self, cam: i32, destroy_globally: bool);
    fn gameplay_cam_fov(&mut self) -> Option<f32>;
    fn set_focus_entity(&mut self, entity: Entity);
    fn clear_focus(&mut self);
}

/// Wraps an angle in radians into `[-PI, PI)`.
pub fn wrap_pi(angle: f32) -> f32 {
    (angle + PI).rem_euclid(TAU) - PI
}

fn lerp3(a: Vec3, b: Vec3, alpha: f32) -> Vec3 {
    [a[0] + (b[0] - a[0]) * alpha, a[1] + (b[1] - a[1]) * alpha, a[2] + (b[2] - a[2]) * alpha]
}

/// Returns `(dist_back, height_up, look_z_offset)` for the active chase mode.
pub fn profile(in_vehicle: bool) -> (f32, f32, f32) {
    if in_vehicle {
        (VEH_DIST_BACK_M, VEH_HEIGHT_UP_M, VEH_LOOK_Z_M)
    } else {
        (FOOT_DIST_BACK_M, FOOT_HEIGHT_UP_M, FOOT_LOOK_Z_M)
    }
}

/// Computes desired `(cam_pos, look_at)` behind `pos` along `yaw_rad` (`0` = North `+Y`, CCW).
pub fn chase_pose(pos: Vec3, yaw_rad: f32, in_vehicle: bool) -> (Vec3, Vec3) {
    chase_pose_pitched(pos, yaw_rad, in_vehicle, 0.0)
}

/// [`chase_pose`] with the camera raised (`pitch > 0`) or lowered around the
/// target by the right stick, keeping the same distance from it.
pub fn chase_pose_pitched(pos: Vec3, yaw_rad: f32, in_vehicle: bool, pitch: f32) -> (Vec3, Vec3) {
    let (dist_back, height_up, look_z) = profile(in_vehicle);
    let pitch = if pitch.is_finite() { pitch.clamp(-ORBIT_PITCH_MAX, ORBIT_PITCH_MAX) } else { 0.0 };
    let (sp, cp) = pitch.sin_cos();
    let back = dist_back * cp;
    let up = (height_up + dist_back * sp).max(0.35);
    let (sy, cy) = yaw_rad.sin_cos();
    let cam_pos = [pos[0] + back * sy, pos[1] - back * cy, pos[2] + up];
    let look_at = [pos[0], pos[1], pos[2] + look_z];
    (cam_pos, look_at)
}

/// The largest right-stick camera pitch applied (radians).
pub const ORBIT_PITCH_MAX: f32 = 0.6;

/// Persistent 3rd-person Bot chase camera state machine.
#[derive(Debug, Clone, PartialEq)]
pub struct BotCam {
    cam: i32,
    rendering: bool,
    focus_entity: Option<Entity>,
    base_fov: f32,
    last_fov_veh: Option<bool>,
    smooth_yaw: f32,
    smooth_pos: Vec3,
    smooth_look: Vec3,
    initialized: bool,
    last_ms: Option<f64>,
    orbit_yaw: f32,
    orbit_pitch: f32,
}

impl Default for BotCam {
    fn default() -> BotCam {
        BotCam {
            cam: -1,
            rendering: false,
            focus_entity: None,
            base_fov: DEFAULT_FOV_DEG,
            last_fov_veh: None,
            smooth_yaw: 0.0,
            smooth_pos: [0.0; 3],
            smooth_look: [0.0; 3],
            initialized: false,
            last_ms: None,
            orbit_yaw: 0.0,
            orbit_pitch: 0.0,
        }
    }
}

impl BotCam {
    /// True while this state machine is actively rendering the Bot chase camera.
    pub fn is_rendering(&self) -> bool {
        self.rendering
    }

    /// True if any camera handle, rendering state, or focus override is held.
    pub fn has_resources(&self) -> bool {
        self.rendering || self.cam != -1 || self.focus_entity.is_some()
    }

    /// Current camera handle (`-1` when inactive).
    pub fn handle(&self) -> i32 {
        self.cam
    }

    /// Latest smoothed `(cam_pos, look_at)` pose.
    pub fn pose(&self) -> (Vec3, Vec3) {
        (self.smooth_pos, self.smooth_look)
    }

    /// The right-stick orbit around the Bot (radians; `(0, 0)` = straight behind).
    pub fn set_orbit(&mut self, yaw: f32, pitch: f32) {
        self.orbit_yaw = if yaw.is_finite() { wrap_pi(yaw) } else { 0.0 };
        self.orbit_pitch = if pitch.is_finite() { pitch.clamp(-ORBIT_PITCH_MAX, ORBIT_PITCH_MAX) } else { 0.0 };
    }

    /// Resets local bookkeeping without invoking engine natives (used only after fatal stop).
    pub fn reset_local(&mut self) {
        *self = BotCam::default();
    }

    /// Advances the chase camera for one script tick.
    ///
    /// Returns `true` when the Bot chase camera is actively rendering.
    pub fn step(&mut self, w: &mut impl CamWorld, want_active: bool, target: Option<BotCamTarget>, now_ms: f64) -> bool {
        let Some(t) = target.filter(|t| want_active && t.pos.iter().all(|c| c.is_finite()) && t.heading.is_finite()) else {
            self.teardown(w, true);
            return false;
        };

        let dt = match self.last_ms {
            Some(prev) => (((now_ms - prev) / 1000.0) as f32).clamp(0.001, 0.1),
            None => 0.016,
        };
        self.last_ms = Some(now_ms);

        // If the ambient script thread that originally hosted CREATE_CAMERA unloaded, recreate cleanly.
        if self.cam != -1 && !w.does_cam_exist(self.cam) {
            self.cam = -1;
            self.rendering = false;
            self.initialized = false;
            self.last_fov_veh = None;
        }

        let desired_yaw = wrap_pi(t.heading + self.orbit_yaw);
        let yaw_k = if t.in_vehicle { YAW_SMOOTH_VEH } else { YAW_SMOOTH_FOOT };
        self.smooth_yaw = if !self.initialized {
            desired_yaw
        } else {
            let yaw_alpha = 1.0 - (-yaw_k * dt).exp();
            wrap_pi(self.smooth_yaw + wrap_pi(desired_yaw - self.smooth_yaw) * yaw_alpha)
        };

        let (desired_pos, desired_look) = chase_pose_pitched(t.pos, self.smooth_yaw, t.in_vehicle, self.orbit_pitch);
        let jump_dist = if self.initialized { far(desired_pos, self.smooth_pos) } else { f32::MAX };
        let cut = !self.initialized || jump_dist > TELEPORT_CUT_M;
        if cut {
            self.smooth_pos = desired_pos;
            self.smooth_look = desired_look;
            self.initialized = true;
        } else {
            let pos_alpha = 1.0 - (-POS_SMOOTH * dt).exp();
            let look_alpha = 1.0 - (-LOOK_SMOOTH * dt).exp();
            self.smooth_pos = lerp3(self.smooth_pos, desired_pos, pos_alpha);
            self.smooth_look = lerp3(self.smooth_look, desired_look, look_alpha);
        }

        if self.cam == -1 {
            let cam = w.create_camera(DEFAULT_SCRIPTED_CAMERA_HASH, true);
            if cam == -1 || !w.does_cam_exist(cam) {
                self.initialized = false;
                return false;
            }
            self.cam = cam;
            self.base_fov = w
                .gameplay_cam_fov()
                .filter(|f| f.is_finite() && (FOV_READ_MIN_DEG..=FOV_READ_MAX_DEG).contains(f))
                .unwrap_or(DEFAULT_FOV_DEG);
            let fov = (self.base_fov + if t.in_vehicle { VEH_FOV_BONUS_DEG } else { 0.0 }).clamp(1.0, 130.0);
            w.set_cam_fov(cam, fov);
            self.last_fov_veh = Some(t.in_vehicle);
            // Snap initial pose before rendering so there is never a 1-frame flash at origin.
            w.set_cam_coord(cam, self.smooth_pos, true);
            w.point_cam_at_coord(cam, self.smooth_look);
            w.set_cam_active(cam, true);
            w.render_script_cams(true, true, EASE_MS);
            self.rendering = true;
            w.set_focus_entity(t.entity);
            self.focus_entity = Some(t.entity);
            return true;
        }

        if self.last_fov_veh != Some(t.in_vehicle) {
            let fov = (self.base_fov + if t.in_vehicle { VEH_FOV_BONUS_DEG } else { 0.0 }).clamp(1.0, 130.0);
            w.set_cam_fov(self.cam, fov);
            self.last_fov_veh = Some(t.in_vehicle);
        }
        w.set_cam_coord(self.cam, self.smooth_pos, cut);
        w.point_cam_at_coord(self.cam, self.smooth_look);
        if !self.rendering {
            w.set_cam_active(self.cam, true);
            w.render_script_cams(true, true, EASE_MS);
            self.rendering = true;
        }
        if self.focus_entity != Some(t.entity) {
            w.set_focus_entity(t.entity);
            self.focus_entity = Some(t.entity);
        }
        true
    }

    /// Idempotently disables rendering, destroys the camera globally, and restores streaming focus.
    ///
    /// Pass `smooth = true` during normal gameplay transitions (`250 ms` ease back)
    /// and `smooth = false` on emergency stop / DLL unload (`0 ms` instant cut).
    pub fn teardown(&mut self, w: &mut impl CamWorld, smooth: bool) {
        if self.rendering {
            if smooth {
                w.render_script_cams(false, true, EASE_MS);
            } else {
                w.render_script_cams(false, false, 0);
            }
            self.rendering = false;
        }
        if self.cam != -1 {
            if w.does_cam_exist(self.cam) {
                w.set_cam_active(self.cam, false);
                w.destroy_cam(self.cam, true);
            }
            self.cam = -1;
        }
        if self.focus_entity.take().is_some() {
            w.clear_focus();
        }
        self.initialized = false;
        self.last_ms = None;
        self.last_fov_veh = None;
    }
}

/// After a dangerous moment (death, Downed, a fade, a load, a character
/// switch, a new player ped) Bot control waits this long before muting the
/// local player and taking the camera again (ms).
pub const MUTE_RESUME_MS: f64 = 1_500.0;
/// While the local player is not muted, it is unfrozen this often (ms) as a
/// zero-cost self-healing guard: `FREEZE_ENTITY_POSITION` is a persistent flag.
pub const UNFREEZE_HEAL_EVERY_MS: f64 = 500.0;

/// What [`ControlSafety::step`] reads of the local game this tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SafetyObs {
    /// Dead, dying, or co-op Downed.
    pub dead_or_down: bool,
    pub loading: bool,
    pub faded_out: bool,
    pub fading_out: bool,
    pub player_switching: bool,
    /// `PLAYER_PED_ID` is a different ped than last tick.
    pub me_changed: bool,
    /// A story mission or cutscene runs: the title may freeze the player itself,
    /// so the periodic guard waits (transitions still unfreeze at once).
    pub story_busy: bool,
}

impl SafetyObs {
    /// The reason Bot control must let go right now, if any.
    pub fn reason(&self) -> Option<&'static str> {
        if self.me_changed {
            Some("the player ped changed")
        } else if self.dead_or_down {
            Some("the local player is dead or Downed")
        } else if self.loading {
            Some("a loading screen")
        } else if self.faded_out || self.fading_out {
            Some("a screen fade")
        } else if self.player_switching {
            Some("a character switch")
        } else {
            None
        }
    }
}

/// What to do this tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SafetyStep {
    /// Bot control (mute + Bot camera) may be live this tick.
    pub allow_mute: bool,
    /// Let go of everything at once (instant camera cut, focus cleared, entities unfrozen).
    pub release_now: bool,
    /// Unfreeze the local player now (a transition, or the periodic guard).
    pub unfreeze_me: bool,
    /// Why, for the log (on the edge into an unsafe moment only).
    pub why: Option<&'static str>,
}

/// Never leaves the local player frozen or the streaming focus kilometres
/// away while the title runs its death camera, a fade, a hospital respawn, a
/// load or a character switch (the `0x2215c35` main-thread hang).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControlSafety {
    resume_at: f64,
    heal_ms: f64,
    was_unsafe: bool,
    was_muted: bool,
}

impl Default for ControlSafety {
    fn default() -> ControlSafety {
        ControlSafety { resume_at: f64::MIN, heal_ms: f64::MIN, was_unsafe: false, was_muted: false }
    }
}

impl ControlSafety {
    /// `obs`: this tick's dangers; `mute_wanted`: the launcher asks for Bot
    /// control (dead-man checked, world settled).
    pub fn step(&mut self, obs: SafetyObs, mute_wanted: bool, now: f64) -> SafetyStep {
        let reason = obs.reason();
        let mut out = SafetyStep::default();
        if let Some(why) = reason {
            self.resume_at = now + MUTE_RESUME_MS;
            if !self.was_unsafe {
                out.why = Some(why);
            }
            out.release_now = true;
            out.unfreeze_me = !self.was_unsafe || obs.me_changed;
        }
        self.was_unsafe = reason.is_some();
        out.allow_mute = reason.is_none() && mute_wanted && now >= self.resume_at;
        // The self-healing guard: on every mute edge and every UNFREEZE_HEAL_EVERY_MS while not muted.
        let mute_edge = out.allow_mute != self.was_muted;
        self.was_muted = out.allow_mute;
        if !out.allow_mute && (mute_edge || (!obs.story_busy && now - self.heal_ms >= UNFREEZE_HEAL_EVERY_MS)) {
            out.unfreeze_me = true;
        }
        if out.unfreeze_me {
            self.heal_ms = now;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockCamWorld {
        next_handle: i32,
        live_cam: Option<i32>,
        gameplay_fov: Option<f32>,
        created_hashes: Vec<u32>,
        active_calls: Vec<(i32, bool)>,
        coord_calls: Vec<(i32, Vec3, bool)>,
        fov_calls: Vec<(i32, f32)>,
        point_calls: Vec<(i32, Vec3)>,
        render_calls: Vec<(bool, bool, i32)>,
        destroy_calls: Vec<(i32, bool)>,
        focus_calls: Vec<Entity>,
        clear_focus_count: u32,
    }

    impl MockCamWorld {
        fn new(gameplay_fov: Option<f32>) -> MockCamWorld {
            MockCamWorld { next_handle: 256, gameplay_fov, ..Default::default() }
        }
    }

    impl CamWorld for MockCamWorld {
        fn create_camera(&mut self, cam_hash: u32, _active: bool) -> i32 {
            self.created_hashes.push(cam_hash);
            let h = self.next_handle;
            self.next_handle += 256;
            self.live_cam = Some(h);
            h
        }
        fn does_cam_exist(&mut self, cam: i32) -> bool {
            self.live_cam == Some(cam)
        }
        fn set_cam_active(&mut self, cam: i32, active: bool) {
            self.active_calls.push((cam, active));
        }
        fn set_cam_coord(&mut self, cam: i32, pos: Vec3, cut_pos: bool) {
            self.coord_calls.push((cam, pos, cut_pos));
        }
        fn set_cam_fov(&mut self, cam: i32, fov_deg: f32) {
            self.fov_calls.push((cam, fov_deg));
        }
        fn point_cam_at_coord(&mut self, cam: i32, look_at: Vec3) {
            self.point_calls.push((cam, look_at));
        }
        fn render_script_cams(&mut self, render: bool, ease: bool, ease_ms: i32) {
            self.render_calls.push((render, ease, ease_ms));
        }
        fn destroy_cam(&mut self, cam: i32, destroy_globally: bool) {
            self.destroy_calls.push((cam, destroy_globally));
            if self.live_cam == Some(cam) {
                self.live_cam = None;
            }
        }
        fn gameplay_cam_fov(&mut self) -> Option<f32> {
            self.gameplay_fov
        }
        fn set_focus_entity(&mut self, entity: Entity) {
            self.focus_calls.push(entity);
        }
        fn clear_focus(&mut self) {
            self.clear_focus_count += 1;
        }
    }

    #[test]
    fn chase_pose_places_camera_behind_heading_for_foot_and_vehicle() {
        // Heading 0 = North (+Y) -> behind is South (-Y).
        let (pos, look) = chase_pose([10.0, 20.0, 5.0], 0.0, false);
        assert!((pos[0] - 10.0).abs() < 1e-4);
        assert!((pos[1] - (20.0 - FOOT_DIST_BACK_M)).abs() < 1e-4);
        assert!((pos[2] - (5.0 + FOOT_HEIGHT_UP_M)).abs() < 1e-4);
        assert_eq!(look, [10.0, 20.0, 5.0 + FOOT_LOOK_Z_M]);

        // Heading PI/2 = West (-X) -> behind is East (+X).
        let (vpos, vlook) = chase_pose([0.0, 0.0, 10.0], std::f32::consts::FRAC_PI_2, true);
        assert!((vpos[0] - VEH_DIST_BACK_M).abs() < 1e-4);
        assert!(vpos[1].abs() < 1e-4);
        assert!((vpos[2] - (10.0 + VEH_HEIGHT_UP_M)).abs() < 1e-4);
        assert_eq!(vlook, [0.0, 0.0, 10.0 + VEH_LOOK_Z_M]);
    }

    #[test]
    fn lifecycle_creates_smooths_switches_vehicle_and_tears_down_globally() {
        let mut w = MockCamWorld::new(Some(58.0));
        let mut cam = BotCam::default();
        let ped = [10, 1];
        let veh = [20, 2];

        // Inactive before mute -> zero native calls.
        assert!(!cam.step(&mut w, false, None, 100.0));
        assert!(w.created_hashes.is_empty());

        // Enter on foot: creates DEFAULT_SCRIPTED_CAMERA, copies FOV, snaps with cut=true, focuses ped.
        let t0 = BotCamTarget { entity: ped, pos: [0.0, 0.0, 5.0], heading: 0.0, in_vehicle: false };
        assert!(cam.step(&mut w, true, Some(t0), 100.0));
        assert!(cam.is_rendering());
        assert_eq!(w.created_hashes, vec![DEFAULT_SCRIPTED_CAMERA_HASH]);
        assert_eq!(w.fov_calls, vec![(256, 58.0)]);
        assert!(w.coord_calls.last().unwrap().2, "first frame cuts to pose");
        assert_eq!(w.render_calls, vec![(true, true, EASE_MS)]);
        assert_eq!(w.focus_calls, vec![ped]);

        // Next frame moving smoothly: cut_pos is false and camera position blends smoothly (zero snap).
        let t1 = BotCamTarget { entity: ped, pos: [0.0, 1.0, 5.0], heading: 0.0, in_vehicle: false };
        assert!(cam.step(&mut w, true, Some(t1), 133.0));
        let (_, p1, cut1) = *w.coord_calls.last().unwrap();
        assert!(!cut1);
        assert!(p1[1] > -FOOT_DIST_BACK_M && p1[1] < 1.0 - FOOT_DIST_BACK_M, "exponential smoothing: {p1:?}");
        assert_eq!(w.focus_calls.len(), 1, "focus not spammed when entity unchanged");

        // Bot boards a vehicle: FOV adds vehicle bonus and streaming focus switches to vehicle.
        let t2 = BotCamTarget { entity: veh, pos: [0.0, 2.0, 5.0], heading: 0.0, in_vehicle: true };
        assert!(cam.step(&mut w, true, Some(t2), 166.0));
        assert_eq!(w.fov_calls.last(), Some(&(256, 58.0 + VEH_FOV_BONUS_DEG)));
        assert_eq!(w.focus_calls, vec![ped, veh]);

        // Teleport (> 15 m) sets cut_pos = true so motion blur / TAA stays clean.
        let t3 = BotCamTarget { entity: veh, pos: [100.0, 100.0, 5.0], heading: 0.0, in_vehicle: true };
        assert!(cam.step(&mut w, true, Some(t3), 200.0));
        assert!(w.coord_calls.last().unwrap().2, "large jump passes cut_pos=true");

        // Mute clears -> smooth teardown, destroy_globally = true, ClearFocus called once.
        assert!(!cam.step(&mut w, false, Some(t3), 233.0));
        assert!(!cam.is_rendering() && !cam.has_resources());
        assert_eq!(w.render_calls.last(), Some(&(false, true, EASE_MS)));
        assert_eq!(w.destroy_calls, vec![(256, true)]);
        assert_eq!(w.clear_focus_count, 1);

        // Idempotent second teardown does not re-call natives.
        cam.teardown(&mut w, false);
        assert_eq!(w.destroy_calls.len(), 1);
        assert_eq!(w.clear_focus_count, 1);
    }

    #[test]
    fn recreates_camera_if_host_script_unloads_and_instant_teardown_uses_zero_ease() {
        let mut w = MockCamWorld::new(None);
        let mut cam = BotCam::default();
        let ped = [42, 7];
        let t = BotCamTarget { entity: ped, pos: [5.0, 5.0, 2.0], heading: 1.0, in_vehicle: false };

        assert!(cam.step(&mut w, true, Some(t), 1_000.0));
        assert_eq!(cam.handle(), 256);
        // Simulate host script thread freeing our camera externally.
        w.live_cam = None;
        assert!(cam.step(&mut w, true, Some(t), 1_033.0));
        assert_eq!(cam.handle(), 512, "recreated cleanly when DoesCamExist became false");

        // Emergency stop / DLL unload uses instant cut (ease=false, ease_ms=0).
        cam.teardown(&mut w, false);
        assert_eq!(w.render_calls.last(), Some(&(false, false, 0)));
        assert_eq!(w.destroy_calls.last(), Some(&(512, true)));
        assert_eq!(w.clear_focus_count, 1);
    }
    #[test]
    fn control_safety_releases_bot_control_on_death_fades_loads_switches_and_ped_changes() {
        let mut s = ControlSafety::default();
        let calm = SafetyObs::default();
        let st = s.step(calm, true, 0.0);
        assert!(st.allow_mute && !st.release_now);
        // Death camera while the Bot camera streams far away: let go at once.
        let dead = SafetyObs { dead_or_down: true, ..calm };
        let st = s.step(dead, true, 100.0);
        assert!(!st.allow_mute && st.release_now && st.unfreeze_me);
        assert_eq!(st.why, Some("the local player is dead or Downed"));
        let st = s.step(dead, true, 200.0);
        assert!(st.release_now && st.why.is_none(), "reason logged on the edge only");
        // Calm again: Bot control waits MUTE_RESUME_MS before coming back.
        assert!(!s.step(calm, true, 300.0).allow_mute);
        assert!(s.step(calm, true, 200.0 + MUTE_RESUME_MS).allow_mute);
        for obs in [
            SafetyObs { loading: true, ..calm },
            SafetyObs { faded_out: true, ..calm },
            SafetyObs { fading_out: true, ..calm },
            SafetyObs { player_switching: true, ..calm },
            SafetyObs { me_changed: true, ..calm },
        ] {
            let mut s = ControlSafety::default();
            s.step(calm, true, 0.0);
            let st = s.step(obs, true, 10.0);
            assert!(!st.allow_mute && st.release_now && st.unfreeze_me && st.why.is_some(), "{obs:?}");
        }
    }

    #[test]
    fn control_safety_unfreezes_the_player_periodically_whenever_not_muted() {
        let mut s = ControlSafety::default();
        let calm = SafetyObs::default();
        assert!(s.step(calm, false, 0.0).unfreeze_me);
        assert!(!s.step(calm, false, 100.0).unfreeze_me);
        assert!(s.step(calm, false, UNFREEZE_HEAL_EVERY_MS).unfreeze_me);
        // Muted: never unfrozen behind the mute's back...
        let st = s.step(calm, true, 1_000.0);
        assert!(st.allow_mute && !st.unfreeze_me);
        assert!(!s.step(calm, true, 2_000.0).unfreeze_me);
        // ...and unfrozen on the very tick the mute ends.
        assert!(s.step(calm, false, 2_010.0).unfreeze_me);
        // A mission may freeze the player itself: the periodic guard waits for it.
        let busy = SafetyObs { story_busy: true, ..calm };
        assert!(!s.step(busy, false, 5_000.0).unfreeze_me);
        assert!(s.step(SafetyObs { me_changed: true, ..busy }, false, 5_010.0).unfreeze_me, "a ped change always unfreezes");
    }

    #[test]
    fn right_stick_orbit_swings_the_chase_camera_around_the_bot() {
        let pos = [0.0, 0.0, 10.0];
        // Straight behind a north-facing Bot.
        let (c0, _) = chase_pose_pitched(pos, 0.0, true, 0.0);
        assert!(c0[1] < 0.0 && c0[0].abs() < 1e-4);
        assert_eq!(chase_pose(pos, 0.0, true), chase_pose_pitched(pos, 0.0, true, 0.0));
        // Orbit half a turn: the camera looks back at the Bot's face.
        let mut cam = BotCam::default();
        cam.set_orbit(PI, 0.0);
        assert!((cam.orbit_yaw.abs() - PI).abs() < 1e-3);
        let (c1, _) = chase_pose_pitched(pos, PI, true, 0.0);
        assert!(c1[1] > 0.0);
        // Pitch up raises the camera, keeping the distance; down never goes under the ground offset.
        let (up, _) = chase_pose_pitched(pos, 0.0, true, 0.5);
        let (down, _) = chase_pose_pitched(pos, 0.0, true, -0.6);
        assert!(up[2] > c0[2] && down[2] >= pos[2] + 0.35);
        cam.set_orbit(f32::NAN, 9.0);
        assert_eq!((cam.orbit_yaw, cam.orbit_pitch), (0.0, ORBIT_PITCH_MAX));
    }

}
