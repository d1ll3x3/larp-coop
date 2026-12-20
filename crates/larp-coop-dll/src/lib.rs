//! `larp_coop.dll` v2 — Phase 0 + 1 + 2 + 3 game-side core.
//!
//! Architecture:
//! - Phase 0: Forensic VEH Crash Breadcrumb Logger ([`crash`]) capturing fatal
//!   crashes with exact RVA and the 64 most recent script-thread breadcrumbs.
//! - Phase 1: Players co-op (role alignment via `CHANGE_PLAYER_PED`, up to
//!   3 smooth remote player stand-ins, MetaPed outfit sync `<= 23` layers,
//!   friendly map/minimap blips + shared waypoints, pause persistence,
//!   authoritative server clock & weather, live pool occupancy telemetry).
//! - Phase 2 ([`vehicle`]): shared vehicles with network ownership (owner
//!   simulates and publishes; everyone else steers a zero-clipping proxy).
//! - Phase 3 ([`combat`], [`party`]): impacts applied with the title's own
//!   damage event, ragdoll / impact hold, weapon/aim/gunfire/explosion
//!   visuals, server-authoritative revive & clean respawn, the unified party
//!   wanted level, and the drift-free paused clock.
//! - OneSync world traffic/NPCs (Phase 4) stay OFF.

pub mod anim_cov;
pub mod anim_layer;
pub mod beside;
pub mod bot_cam;
pub mod combat;
pub mod crash;
pub mod frame_trace;
pub mod full_pop;
pub mod health;
pub mod hud;
pub mod hybrid;
pub mod layout;
pub mod loco;
pub mod map;
pub mod menu;
pub mod mission;
pub mod native;
pub mod outfit;
pub mod party;
pub mod pause;
pub mod ped_anim;
pub mod pool;
pub mod protagonist;
pub mod sandbox;
pub mod s0_census;
pub mod seat;
pub mod s3_arbiter;
pub mod s5_model;
pub mod s3_occupants;
pub mod scenario;
pub mod shield;
pub mod sky;
pub mod task_tree;
pub mod task_mirror;
pub mod title;
pub mod thread_gate;
pub mod tune;
pub mod veh_damage;
pub mod veh_look;
pub mod vehicle;
pub mod walk;
pub mod wardrobe;

#[cfg(windows)]
mod win;

/// Embedded ASCII version marker scanned by `coop-launcher` to display the
/// exact installed DLL version without loading or executing the binary.
pub const DLL_VERSION_TAG: &[u8] = concat!("LARP_COOP_VER=", env!("CARGO_PKG_VERSION"), "\0").as_bytes();

/// Environment switches read by the worker thread.
///
/// Every `LARP_COOP_*` variable also has a `COOP_*` alias without the `LARP_`
/// prefix because Windows `launch.ps1` (`series-x.cmd` / `series-s.cmd`) runs
/// `Remove-Item env:LARP_*` before starting `larp.exe`.
pub mod env {
    use std::ffi::OsString;

    pub const LOG: &str = "LARP_COOP_LOG";
    pub const LOG_ALT: &str = "COOP_LOG_PATH";
    pub const SPAWN: &str = "LARP_COOP_SPAWN";
    pub const SPAWN_ALT: &str = "COOP_SPAWN";
    pub const ATTACH_DELAY_MS: &str = "LARP_COOP_ATTACH_DELAY_MS";
    pub const ATTACH_DELAY_MS_ALT: &str = "COOP_ATTACH_DELAY_MS";
    pub const SETTLE_MS: &str = "LARP_COOP_SETTLE_MS";
    pub const SETTLE_MS_ALT: &str = "COOP_SETTLE_MS";
    pub const DISABLE: &str = "LARP_COOP_DISABLE";
    pub const DISABLE_ALT: &str = "COOP_DISABLE";
    pub const DEDUP_SECONDARY: &str = "LARP_COOP_DEDUP_SECONDARY";
    pub const DEDUP_SECONDARY_ALT: &str = "COOP_DEDUP_SECONDARY";
    pub const EXACT_REMOTE_MODEL: &str = "LARP_COOP_EXACT_REMOTE_MODEL";
    pub const EXACT_REMOTE_MODEL_ALT: &str = "COOP_EXACT_REMOTE_MODEL";
    pub const AUTO_ROLE_SWITCH: &str = "LARP_COOP_AUTO_ROLE_SWITCH";
    pub const AUTO_ROLE_SWITCH_ALT: &str = "COOP_AUTO_ROLE_SWITCH";
    /// `0` turns off copied climbs and the curb / low-wall climb assist (`TASK_CLIMB`).
    pub const CLIMB_SYNC: &str = "LARP_COOP_CLIMB_SYNC";
    pub const CLIMB_SYNC_ALT: &str = "COOP_CLIMB_SYNC";
    /// `0` turns off the read-only local task-tree probe (diagnostic log lines only).
    pub const TASK_PROBE: &str = "LARP_COOP_TASK_PROBE";
    pub const TASK_PROBE_ALT: &str = "COOP_TASK_PROBE";
    /// `1` enables the strictly read-only Stage 0 story observation log (off by default).
    pub const STORY_PROBE: &str = "LARP_COOP_STORY_PROBE";
    pub const STORY_PROBE_ALT: &str = "COOP_STORY_PROBE";
    /// `1` enables the strictly read-only Sync v3 S0 vehicle-slot census (off by default).
    pub const SYNC_S0: &str = "LARP_COOP_SYNC_S0";
    pub const SYNC_S0_ALT: &str = "COOP_SYNC_S0";
    /// `1` enables the Sync v3 S1 cascade guard: stop demoting live mirrors at the script-vehicle
    /// ceiling when earlier demotions freed no slot (off by default; RC5 behaviour when off).
    pub const SYNC_S1_CASCADE_GUARD: &str = "LARP_COOP_SYNC_S1_CASCADE_GUARD";
    pub const SYNC_S1_CASCADE_GUARD_ALT: &str = "COOP_SYNC_S1_CASCADE_GUARD";
    /// `1` makes the headroom rotation treat a vehicle with any expected mirrored occupant (seated
    /// or still unseated) as occupied, so it is never demoted from under them (off by default).
    pub const SYNC_S3_OCCUPANT_GUARD: &str = "LARP_COOP_SYNC_S3_OCCUPANT_GUARD";
    pub const SYNC_S3_OCCUPANT_GUARD_ALT: &str = "COOP_SYNC_S3_OCCUPANT_GUARD";
    /// `1` makes the traffic warp clearance check use oriented car footprints (Pulido; off by default).
    pub const SYNC_ORIENTED_CLEARANCE: &str = "LARP_COOP_SYNC_ORIENTED_CLEARANCE";
    pub const SYNC_ORIENTED_CLEARANCE_ALT: &str = "COOP_SYNC_ORIENTED_CLEARANCE";
    /// `1` hides a mirrored occupant while its vehicle is absent here and gives one stand-still per
    /// seat wait instead of one every 500 ms (Pulido; off by default).
    pub const SYNC_OCCUPANT_HOLD: &str = "LARP_COOP_SYNC_OCCUPANT_HOLD";
    pub const SYNC_OCCUPANT_HOLD_ALT: &str = "COOP_SYNC_OCCUPANT_HOLD";
    /// `1` makes a mirrored vehicle frozen while its ground collision streams in follow the owner
    /// by coordinates instead of waiting in place and warping later (Night; off by default).
    pub const SYNC_KINEMATIC_HOLD: &str = "LARP_COOP_SYNC_KINEMATIC_HOLD";
    pub const SYNC_KINEMATIC_HOLD_ALT: &str = "COOP_SYNC_KINEMATIC_HOLD";
    /// `1`: a mirrored vehicle created for an asynchronous request starts at the owner's current pose
    /// when free, and a driven mirror whose body does not follow its velocity is followed by
    /// coordinates (swept path checked) and retried on physics every 3 s (Trajectory; off by default).
    pub const SYNC_TRAJECTORY: &str = "LARP_COOP_SYNC_TRAJECTORY";
    pub const SYNC_TRAJECTORY_ALT: &str = "COOP_SYNC_TRAJECTORY";
    /// `1`: retry backoff, 300 ms physics probe and bounded catch-up for bodies that do not follow their velocity (Continuity; off by default).
    pub const SYNC_STALL_SMOOTH: &str = "LARP_COOP_SYNC_STALL_SMOOTH";
    pub const SYNC_STALL_SMOOTH_ALT: &str = "COOP_SYNC_STALL_SMOOTH";
    /// `1`: seat placement never carries an on-foot stand-still into the seat; seated task types are logged (Continuity; off by default).
    pub const SYNC_PASSENGERS: &str = "LARP_COOP_SYNC_PASSENGERS";
    pub const SYNC_PASSENGERS_ALT: &str = "COOP_SYNC_PASSENGERS";
    /// `1`: coordinate placements keep the wheel clearance measured at the body's last physical rest when ground can be probed; sink depth is logged (Continuity; off by default).
    pub const SYNC_GROUND: &str = "LARP_COOP_SYNC_GROUND";
    pub const SYNC_GROUND_ALT: &str = "COOP_SYNC_GROUND";
    /// `1`: remote ambient ground vehicles are played back kinematically on the owner's trajectory
    /// and handed to physics ahead of any interaction (Hybrid prototype; off by default).
    pub const SYNC_HYBRID: &str = "LARP_COOP_SYNC_HYBRID";
    pub const SYNC_HYBRID_ALT: &str = "COOP_SYNC_HYBRID";
    /// `0` turns off the per-frame diagnostic history of mirrored vehicles (passive, bounded
    /// dumps around anomalies; on by default).
    pub const SYNC_FRAME_TRACE: &str = "LARP_COOP_SYNC_FRAME_TRACE";
    pub const SYNC_FRAME_TRACE_ALT: &str = "COOP_SYNC_FRAME_TRACE";
    /// `1`: hybrid kinematic placements use the owner's full orientation (pitch, roll, heading) and
    /// physics is released only on a surface at the body's own level (RC7 plan step 2; off by default).
    pub const SYNC_HYBRID_POSE: &str = "LARP_COOP_SYNC_HYBRID_POSE";
    pub const SYNC_HYBRID_POSE_ALT: &str = "COOP_SYNC_HYBRID_POSE";
    /// `1`: hybrid interaction risk counts only local bodies; mirrored bodies following their owners'
    /// trajectories never hand each other to physics (RC7 plan step 4; off by default).
    pub const SYNC_HYBRID_LOCAL_RISK: &str = "LARP_COOP_SYNC_HYBRID_LOCAL_RISK";
    pub const SYNC_HYBRID_LOCAL_RISK_ALT: &str = "COOP_SYNC_HYBRID_LOCAL_RISK";
    /// `1`: one native seat transition per wait, a confirmation barrier before any retry, bounded
    /// retries, no stand-still in the seating tick (RC7 plan step 3; off by default).
    pub const SYNC_SEAT_ONCE: &str = "LARP_COOP_SYNC_SEAT_ONCE";
    pub const SYNC_SEAT_ONCE_ALT: &str = "COOP_SYNC_SEAT_ONCE";
    /// `1`: a resting frozen hybrid body is not re-placed every tick (RC7 plan steps 2/4; off by default).
    pub const SYNC_HYBRID_REST: &str = "LARP_COOP_SYNC_HYBRID_REST";
    pub const SYNC_HYBRID_REST_ALT: &str = "COOP_SYNC_HYBRID_REST";
    /// `0` restores the old scenario exit (no hold while the stand-in runs the same native activity).
    pub const HANDS_OFF_SCENARIO: &str = "LARP_COOP_HANDS_OFF_SCENARIO";
    pub const HANDS_OFF_SCENARIO_ALT: &str = "COOP_HANDS_OFF_SCENARIO";
    /// `0` restores the old melee orders (clear + retries even over native melee combat).
    pub const HANDS_OFF_MELEE: &str = "LARP_COOP_HANDS_OFF_MELEE";
    pub const HANDS_OFF_MELEE_ALT: &str = "COOP_HANDS_OFF_MELEE";
    /// `0` restores the old swim sync (position/velocity pushes even while the engine swims).
    pub const HANDS_OFF_SWIM: &str = "LARP_COOP_HANDS_OFF_SWIM";
    pub const HANDS_OFF_SWIM_ALT: &str = "COOP_HANDS_OFF_SWIM";
    /// `0` turns off mirrored reloads (stand-in reloads when its player's reload task starts).
    pub const MIRROR_RELOAD: &str = "LARP_COOP_MIRROR_RELOAD";
    pub const MIRROR_RELOAD_ALT: &str = "COOP_MIRROR_RELOAD";
    /// `0` restores the exact Beta.1 single-owner animation path (disables Beta.2 layered animation controller).
    pub const ANIM_V2: &str = "LARP_COOP_ANIM_V2";
    pub const ANIM_V2_ALT: &str = "COOP_ANIM_V2";
    /// Periodic session health report interval in ms (`5_000..=3_600_000`, default `120_000`).
    pub const HEALTH_EVERY_MS: &str = "LARP_COOP_HEALTH_EVERY_MS";
    pub const HEALTH_EVERY_MS_ALT: &str = "COOP_HEALTH_EVERY_MS";
    pub const TUNE: &str = "LARP_COOP_TUNE";
    pub const TUNE_ALT: &str = "COOP_TUNE_PATH";
    pub const DEFAULT_ATTACH_DELAY_MS: u64 = 20_000;
    pub const DEFAULT_SETTLE_MS: u64 = 1_500;

    /// Reads `alt` (`COOP_*`) first, falling back to `primary` (`LARP_COOP_*`).
    pub fn var_any(primary: &str, alt: &str) -> Option<String> {
        std::env::var(alt)
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var(primary).ok().filter(|v| !v.is_empty()))
    }

    /// OS-string variant of [`var_any`] for filesystem paths.
    pub fn var_os_any(primary: &str, alt: &str) -> Option<OsString> {
        std::env::var_os(alt)
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os(primary).filter(|v| !v.is_empty()))
    }
}

pub fn spawn_override(value: Option<&str>) -> Option<bool> {
    match value.map(str::trim) {
        Some("1") | Some("true") | Some("on") => Some(true),
        Some("0") | Some("false") | Some("off") => Some(false),
        _ => None,
    }
}

pub fn spawn_enabled(forced: Option<bool>, client_alive: bool, feature_flags: u32) -> bool {
    match forced {
        Some(f) => f && client_alive,
        None => client_alive && feature_flags & coop_ipc::feature::PLAYERS != 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_switch_follows_env_then_feature_flags() {
        assert_eq!(spawn_override(Some("1")), Some(true));
        assert_eq!(spawn_override(Some(" 0 ")), Some(false));
        assert_eq!(spawn_override(None), None);
        let on = coop_ipc::feature::DEFAULT;
        assert!(spawn_enabled(None, true, on));
        assert!(!spawn_enabled(None, true, 0));
        assert!(!spawn_enabled(None, false, on));
        assert!(spawn_enabled(Some(true), true, 0));
        assert!(!spawn_enabled(Some(false), true, on));
    }
}
