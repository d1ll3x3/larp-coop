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

pub mod beside;
pub mod bot_cam;
pub mod combat;
pub mod crash;
pub mod hud;
pub mod layout;
pub mod map;
pub mod mission;
pub mod native;
pub mod outfit;
pub mod party;
pub mod pause;
pub mod pool;
pub mod protagonist;
pub mod shield;
pub mod sky;
pub mod title;
pub mod tune;
pub mod vehicle;
pub mod walk;

#[cfg(windows)]
mod win;

/// Environment switches read by the worker thread.
pub mod env {
    pub const LOG: &str = "LARP_COOP_LOG";
    pub const SPAWN: &str = "LARP_COOP_SPAWN";
    pub const ATTACH_DELAY_MS: &str = "LARP_COOP_ATTACH_DELAY_MS";
    pub const SETTLE_MS: &str = "LARP_COOP_SETTLE_MS";
    pub const DISABLE: &str = "LARP_COOP_DISABLE";
    pub const DEDUP_SECONDARY: &str = "LARP_COOP_DEDUP_SECONDARY";
    pub const EXACT_REMOTE_MODEL: &str = "LARP_COOP_EXACT_REMOTE_MODEL";
    pub const AUTO_ROLE_SWITCH: &str = "LARP_COOP_AUTO_ROLE_SWITCH";
    pub const TUNE: &str = "LARP_COOP_TUNE";
    pub const DEFAULT_ATTACH_DELAY_MS: u64 = 20_000;
    pub const DEFAULT_SETTLE_MS: u64 = 1_500;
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
