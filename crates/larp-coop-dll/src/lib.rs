//! `larp_coop.dll`: the game side of larp-coop.
//!
//! `larp.exe` loads every `.dll` in its `mods` folders with `LoadLibraryW`
//! from `mods::load_all()`, *before* `run::run()` maps
//! the target title binary (as `larp-image-b99f876b74d4a77f.dll`), binds
//! its imports, places its own hooks and starts the title. So:
//!
//! 1. `DllMain` only keeps the module handle, turns off thread
//!    notifications and starts one worker thread: nothing else under the
//!    loader lock.
//! 2. The worker polls every 250 ms for the title's image (module list,
//!    then a `VirtualQuery` sweep for the PE stamp/size), always confirmed
//!    by [`title::title_by`].
//! 3. It then waits for the title's scripts to run (the script runtime's
//!    thread count > 0, read-only), so nothing is changed while `larp`
//!    still sets the title up; if that counter is not found, a fixed delay.
//! 4. Only then does it ride two script commands (`GetGameTimer`,
//!    `DoesEntityExist`) to run its work on the title's script thread.
//!
//! It never opens a socket and never touches the GPU: the same file works
//! under Proton on AMD and on Windows with NVIDIA. Everything it learns goes
//! to the `coop-ipc` shared file; `coop-bridge` does the networking.
//!
//! The pure parts ([`native`], [`layout`], [`title`], [`walk`], [`stance`], [`combat`], [`down`],
//! [`vehicle`], [`outfit`], [`protagonist`], [`map`], [`beside`], [`mission`], [`mirror`], [`economy`],
//! [`tune`], [`wanted`], [`traffic`], [`sky`], [`pause`], [`shield`]) build and are tested on
//! Linux; the Win32 parts live in `win` (`cfg(windows)`).

pub mod beside;
pub mod combat;
pub mod down;
pub mod economy;
pub mod layout;
pub mod map;
pub mod mirror;
pub mod mission;
pub mod native;
pub mod outfit;
pub mod pause;
pub mod protagonist;
pub mod shield;
pub mod sky;
pub mod stance;
pub mod title;
pub mod traffic;
pub mod tune;
pub mod vehicle;
pub mod walk;
pub mod wanted;

#[cfg(windows)]
mod win;

/// Environment switches (read by the worker).
pub mod env {
    /// Log file (default: `larp-coop.log` beside the DLL).
    pub const LOG: &str = "LARP_COOP_LOG";
    /// `1`: always make stand-ins; `0`: never (telemetry only); unset: the bridge decides.
    pub const SPAWN: &str = "LARP_COOP_SPAWN";
    /// Fallback wait (ms) after the image appears when the script counter is not found.
    pub const ATTACH_DELAY_MS: &str = "LARP_COOP_ATTACH_DELAY_MS";
    /// Extra wait (ms) after the scripts started, before riding.
    pub const SETTLE_MS: &str = "LARP_COOP_SETTLE_MS";
    /// `1`: do nothing at all (kill switch).
    pub const DISABLE: &str = "LARP_COOP_DISABLE";
    /// `0`: never park the other protagonist's NPC, whatever the bridge asks.
    pub const DEDUP_SECONDARY: &str = "LARP_COOP_DEDUP_SECONDARY";
    /// `1`: always render a remote player's exact reported model even if it
    /// duplicates the local player's active character while roles are complementary.
    pub const EXACT_REMOTE_MODEL: &str = "LARP_COOP_EXACT_REMOTE_MODEL";
    /// `0`: disable automatic local character switch when assigned role differs
    /// from the loaded save's protagonist (default: enabled).
    pub const AUTO_ROLE_SWITCH: &str = "LARP_COOP_AUTO_ROLE_SWITCH";
    /// `0`: never mirror remote weapons, aiming or gunfire on stand-ins (default: on).
    pub const COMBAT: &str = "LARP_COOP_COMBAT";
    /// `0`: never go down instead of dying, never revive (default: on).
    pub const DOWN_STATE: &str = "LARP_COOP_DOWN_STATE";
    /// `0`: never share or mirror the people around the host, whatever the bridge asks (default: on).
    pub const COMBAT_MIRROR: &str = "LARP_COOP_COMBAT_MIRROR";
    /// `0`: never share mission cash nor grant any, whatever the bridge asks (default: on).
    pub const SHARE_CASH: &str = "LARP_COOP_SHARE_CASH";
    /// `0`: never share or mirror street traffic and passers-by, nor empty the
    /// local streets near the host, whatever the bridge asks (default: on).
    pub const WORLD_TRAFFIC: &str = "LARP_COOP_WORLD_TRAFFIC";
    /// `0`: never send `TASK_CLIMB` orders to stand-ins (default: on).
    pub const CLIMB_SYNC: &str = "LARP_COOP_CLIMB_SYNC";
    /// Tuning file (default: `larp-coop-tune.txt` beside the DLL).
    pub const TUNE: &str = "LARP_COOP_TUNE";
    /// Defaults.
    pub const DEFAULT_ATTACH_DELAY_MS: u64 = 20_000;
    pub const DEFAULT_SETTLE_MS: u64 = 1_500;
}

/// `LARP_COOP_SPAWN` as a forced choice (`Some(true/false)`), or `None`.
pub fn spawn_override(value: Option<&str>) -> Option<bool> {
    match value.map(str::trim) {
        Some("1") | Some("true") | Some("on") => Some(true),
        Some("0") | Some("false") | Some("off") => Some(false),
        _ => None,
    }
}

/// `LARP_COOP_WORLD_TRAFFIC`: `0`, `false` or `off` keeps street traffic
/// and passers-by unshared and the local streets full (default: allowed).
pub fn world_traffic_allowed(value: Option<&str>) -> bool {
    !matches!(value.map(str::trim), Some("0" | "false" | "off"))
}

/// Whether stand-ins are made: the environment forces it either way,
/// otherwise the bridge's `SPAWN_ENABLED` flag decides (only while the
/// bridge is alive).
pub fn spawn_enabled(forced: Option<bool>, bridge_alive: bool, bridge_flags: u8) -> bool {
    match forced {
        Some(f) => f && bridge_alive,
        None => bridge_alive && bridge_flags & coop_ipc::flags::SPAWN_ENABLED != 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_world_traffic_kill_switch_turns_it_off() {
        assert!(world_traffic_allowed(None));
        assert!(world_traffic_allowed(Some("1")));
        assert!(!world_traffic_allowed(Some("0")));
        assert!(!world_traffic_allowed(Some(" off ")));
        assert!(!world_traffic_allowed(Some("false")));
    }

    #[test]
    fn the_spawn_switch_follows_env_then_bridge() {
        assert_eq!(spawn_override(Some("1")), Some(true));
        assert_eq!(spawn_override(Some(" 0 ")), Some(false));
        assert_eq!(spawn_override(Some("maybe")), None);
        assert_eq!(spawn_override(None), None);
        let on = coop_ipc::flags::SPAWN_ENABLED;
        assert!(spawn_enabled(None, true, on));
        assert!(!spawn_enabled(None, true, 0));
        assert!(!spawn_enabled(None, false, on), "no live bridge: no remote players");
        assert!(spawn_enabled(Some(true), true, 0));
        assert!(!spawn_enabled(Some(false), true, on), "telemetry only");
        assert!(!spawn_enabled(Some(true), false, on));
    }
}
