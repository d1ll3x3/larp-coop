//! Pure state machine for the in-game `F7` Co-op / Trainer overlay menu.
//!
//! Zero `unsafe`, zero heap allocations per frame, 100% deterministic for unit tests.
//! Rendered inside the game via [`crate::hud::HudEngine`] (`DrawRectRt` bitmap font)
//! and driven by foreground-guarded key polling on the script thread so players never
//! need to Alt-Tab to spawn vehicles, warp to teammates, toggle friendly fire, or
//! adjust authoritative time and weather.

use core::fmt::Write;

use crate::combat::joaat;
use crate::hud::HudText;

/// Number of selectable rows in the in-game `F7` Co-op Menu.
pub const MENU_ROWS: usize = 12;
/// Initial hold delay before directional key auto-repeat starts (ms).
pub const KEY_REPEAT_DELAY_MS: f64 = 320.0;
/// Repeat cadence while holding a directional key (ms).
pub const KEY_REPEAT_EVERY_MS: f64 = 115.0;
/// Duration to display an action confirmation toast inside the menu footer (ms).
pub const MENU_TOAST_MS: f64 = 2_500.0;

/// Verified build `1.0.2.1` shared vehicle presets (matches `coop-launcher`).
pub const MENU_VEHICLES: [(&str, u64); 9] = [
    ("COUPE", 0x3d45_e1e6_9ec0_9232),
    ("SEDAN", 0x65a4_6d35_b8a9_cfad),
    ("BIKE", 0x5021_84dc_cead_ec47),
    ("SPEEDBOAT", 0xc82c_4aba_ac78_97a2),
    ("UTILITY BOAT", 0x1088_0fec_5b24_5c35),
    ("BIPLANE", 0xa445_99a2_25b9_44ee),
    ("SEAPLANE", 0xafbe_2516_20da_f34d),
    ("PROP PLANE", 0x67a1_cbfe_0add_fd54),
    ("HELICOPTER", coop_ipc::sandbox::MODEL_ANY_HELI),
];

/// Authoritative weather presets (Joaat hash).
pub const MENU_WEATHERS: [(&str, u32); 8] = [
    ("CLEAR", joaat("CLEAR")),
    ("SUNNY", joaat("EXTRASUNNY")),
    ("CLOUDS", joaat("CLOUDS")),
    ("OVERCAST", joaat("OVERCAST")),
    ("RAIN", joaat("RAIN")),
    ("THUNDER", joaat("THUNDER")),
    ("FOGGY", joaat("FOGGY")),
    ("SNOW", joaat("SNOW")),
];

/// Authoritative server clock presets.
pub const MENU_TIMES: [(&str, u8, u8); 6] = [
    ("06:00 DAWN", 6, 0),
    ("09:00 MORN", 9, 0),
    ("12:00 NOON", 12, 0),
    ("17:30 DUSK", 17, 30),
    ("21:00 NIGHT", 21, 0),
    ("00:00 MIDN", 0, 0),
];

/// Raw polled key state for one script-thread tick (only active while the title window has focus).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MenuKeys {
    /// Open / close toggle (`F7` or `Numpad *`).
    pub toggle: bool,
    /// Move selection up (`Up` or `Numpad 8`).
    pub up: bool,
    /// Move selection down (`Down` or `Numpad 2`).
    pub down: bool,
    /// Cycle preset left / toggle (`Left` or `Numpad 4`).
    pub left: bool,
    /// Cycle preset right / toggle (`Right` or `Numpad 6`).
    pub right: bool,
    /// Execute selected item (`Enter` or `Numpad 5`).
    pub accept: bool,
    /// Close menu (`Backspace` or `Numpad 0`).
    pub back: bool,
}

/// Action emitted by [`CoopMenu::step`] for the script thread to execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    None,
    TeleportTeammate,
    TeleportWaypoint,
    HealClearWanted,
    SpawnVehicle(u64),
    PrevCharacter,
    NextCharacter,
    RandomCharacter,
    AdoptNearbyNpc,
    RestoreCharacter,
    SetTime { hour: u8, minute: u8 },
    SetFreezeClock(bool),
    SetWeather(u32),
    SetFriendlyFire(bool),
    SetNameplates(bool),
    Resync,
}

/// Zero-allocation render snapshot passed to [`crate::hud::HudEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuView {
    pub open: bool,
    pub selected: usize,
    pub rows: [HudText<32>; MENU_ROWS],
    pub toast: HudText<36>,
}

impl Default for MenuView {
    fn default() -> Self {
        MenuView {
            open: false,
            selected: 0,
            rows: [HudText::new(); MENU_ROWS],
            toast: HudText::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct RepeatKey {
    was_down: bool,
    next_ms: f64,
}

impl RepeatKey {
    fn step(&mut self, down: bool, now_ms: f64) -> bool {
        if !down {
            self.was_down = false;
            return false;
        }
        if !self.was_down {
            self.was_down = true;
            self.next_ms = now_ms + KEY_REPEAT_DELAY_MS;
            return true;
        }
        if now_ms >= self.next_ms {
            self.next_ms = now_ms + KEY_REPEAT_EVERY_MS;
            return true;
        }
        false
    }
}

/// Pure interactive state for the in-game `F7` Co-op / Trainer overlay.
#[derive(Debug, Clone)]
pub struct CoopMenu {
    open: bool,
    selected: usize,
    veh_idx: usize,
    char_idx: usize,
    char_total: usize,
    char_action_idx: usize,
    time_idx: usize,
    weather_idx: usize,
    clock_frozen: bool,
    friendly_fire: bool,
    nameplates: bool,
    prev_toggle: bool,
    prev_accept: bool,
    prev_back: bool,
    rep_up: RepeatKey,
    rep_down: RepeatKey,
    rep_left: RepeatKey,
    rep_right: RepeatKey,
    toast: HudText<36>,
    toast_until_ms: f64,
}

impl Default for CoopMenu {
    fn default() -> Self {
        CoopMenu {
            open: false,
            selected: 0,
            veh_idx: 0,
            char_idx: 0,
            char_total: 0,
            char_action_idx: 0,
            time_idx: 2, // 12:00 NOON
            weather_idx: 0, // CLEAR
            clock_frozen: false,
            friendly_fire: true,
            nameplates: true,
            prev_toggle: false,
            prev_accept: false,
            prev_back: false,
            rep_up: RepeatKey::default(),
            rep_down: RepeatKey::default(),
            rep_left: RepeatKey::default(),
            rep_right: RepeatKey::default(),
            toast: HudText::new(),
            toast_until_ms: f64::MIN,
        }
    }
}

impl CoopMenu {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_open(&mut self, open: bool) {
        self.open = open;
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    /// Updates the displayed live NPC catalog cursor (`1..=total`, or `0` before browsing).
    pub fn sync_catalog(&mut self, cur_1based: usize, total: usize) {
        self.char_idx = cur_1based;
        self.char_total = total;
    }

    /// Shows a short confirmation message at the bottom of the menu card.
    pub fn set_toast(&mut self, msg: &str, now_ms: f64) {
        self.toast.clear();
        self.toast.push_ascii_upper(msg);
        self.toast.trim_end();
        self.toast_until_ms = now_ms + MENU_TOAST_MS;
    }

    /// Advances the menu one tick with current polled keys and live session flags.
    pub fn step(
        &mut self,
        keys: MenuKeys,
        synced_ff: bool,
        synced_nameplates: bool,
        now_ms: f64,
    ) -> MenuAction {
        self.friendly_fire = synced_ff;
        self.nameplates = synced_nameplates;

        let toggle_edge = keys.toggle && !self.prev_toggle;
        self.prev_toggle = keys.toggle;
        if toggle_edge {
            self.open = !self.open;
            self.prev_accept = keys.accept;
            self.prev_back = keys.back;
            return MenuAction::None;
        }

        if !self.open {
            self.prev_accept = keys.accept;
            self.prev_back = keys.back;
            let _ = self.rep_up.step(false, now_ms);
            let _ = self.rep_down.step(false, now_ms);
            let _ = self.rep_left.step(false, now_ms);
            let _ = self.rep_right.step(false, now_ms);
            return MenuAction::None;
        }

        let back_edge = keys.back && !self.prev_back;
        self.prev_back = keys.back;
        if back_edge {
            self.open = false;
            return MenuAction::None;
        }

        if self.rep_up.step(keys.up, now_ms) {
            self.selected = (self.selected + MENU_ROWS - 1) % MENU_ROWS;
        } else if self.rep_down.step(keys.down, now_ms) {
            self.selected = (self.selected + 1) % MENU_ROWS;
        }

        let left = self.rep_left.step(keys.left, now_ms);
        let right = self.rep_right.step(keys.right, now_ms);
        let accept = keys.accept && !self.prev_accept;
        self.prev_accept = keys.accept;

        if left || right {
            let delta = if right { 1usize } else { usize::MAX };
            match self.selected {
                3 => {
                    let len = MENU_VEHICLES.len();
                    self.veh_idx = if delta == 1 { (self.veh_idx + 1) % len } else { (self.veh_idx + len - 1) % len };
                    return MenuAction::None;
                }
                4 => {
                    return if right { MenuAction::NextCharacter } else { MenuAction::PrevCharacter };
                }
                5 => {
                    self.char_action_idx = 1 - self.char_action_idx;
                    return MenuAction::None;
                }
                6 => {
                    let len = MENU_TIMES.len();
                    self.time_idx = if delta == 1 { (self.time_idx + 1) % len } else { (self.time_idx + len - 1) % len };
                    return MenuAction::None;
                }
                7 => {
                    self.clock_frozen = !self.clock_frozen;
                    self.set_toast(if self.clock_frozen { "CLOCK FROZEN" } else { "CLOCK RESUMED" }, now_ms);
                    return MenuAction::SetFreezeClock(self.clock_frozen);
                }
                8 => {
                    let len = MENU_WEATHERS.len();
                    self.weather_idx = if delta == 1 { (self.weather_idx + 1) % len } else { (self.weather_idx + len - 1) % len };
                    return MenuAction::None;
                }
                9 => {
                    let next = !self.friendly_fire;
                    self.friendly_fire = next;
                    self.set_toast(if next { "FRIENDLY FIRE ON" } else { "FRIENDLY FIRE OFF" }, now_ms);
                    return MenuAction::SetFriendlyFire(next);
                }
                10 => {
                    let next = !self.nameplates;
                    self.nameplates = next;
                    self.set_toast(if next { "3D NAMEPLATES ON" } else { "3D NAMEPLATES OFF" }, now_ms);
                    return MenuAction::SetNameplates(next);
                }
                _ => {}
            }
        }

        if !accept {
            return MenuAction::None;
        }

        match self.selected {
            0 => {
                self.set_toast("WARPING TO TEAMMATE...", now_ms);
                MenuAction::TeleportTeammate
            }
            1 => {
                self.set_toast("WARPING TO WAYPOINT...", now_ms);
                MenuAction::TeleportWaypoint
            }
            2 => {
                self.set_toast("HEALED + STARS CLEARED", now_ms);
                MenuAction::HealClearWanted
            }
            3 => {
                let (name, model) = MENU_VEHICLES[self.veh_idx];
                let mut msg = HudText::<36>::new();
                let _ = write!(msg, "SPAWNING {name}");
                self.toast = msg;
                self.toast_until_ms = now_ms + MENU_TOAST_MS;
                MenuAction::SpawnVehicle(model)
            }
            4 => MenuAction::RandomCharacter,
            5 => {
                if self.char_action_idx == 0 {
                    MenuAction::AdoptNearbyNpc
                } else {
                    MenuAction::RestoreCharacter
                }
            }
            6 => {
                let (name, hour, minute) = MENU_TIMES[self.time_idx];
                let mut msg = HudText::<36>::new();
                let _ = write!(msg, "TIME SET {name}");
                self.toast = msg;
                self.toast_until_ms = now_ms + MENU_TOAST_MS;
                MenuAction::SetTime { hour, minute }
            }
            7 => {
                self.clock_frozen = !self.clock_frozen;
                self.set_toast(if self.clock_frozen { "CLOCK FROZEN" } else { "CLOCK RESUMED" }, now_ms);
                MenuAction::SetFreezeClock(self.clock_frozen)
            }
            8 => {
                let (name, hash) = MENU_WEATHERS[self.weather_idx];
                let mut msg = HudText::<36>::new();
                let _ = write!(msg, "WEATHER {name}");
                self.toast = msg;
                self.toast_until_ms = now_ms + MENU_TOAST_MS;
                MenuAction::SetWeather(hash)
            }
            9 => {
                let next = !self.friendly_fire;
                self.friendly_fire = next;
                self.set_toast(if next { "FRIENDLY FIRE ON" } else { "FRIENDLY FIRE OFF" }, now_ms);
                MenuAction::SetFriendlyFire(next)
            }
            10 => {
                let next = !self.nameplates;
                self.nameplates = next;
                self.set_toast(if next { "3D NAMEPLATES ON" } else { "3D NAMEPLATES OFF" }, now_ms);
                MenuAction::SetNameplates(next)
            }
            11 => {
                self.set_toast("RESYNCING CO-OP...", now_ms);
                MenuAction::Resync
            }
            _ => MenuAction::None,
        }
    }

    /// Builds a zero-allocation [`MenuView`] snapshot for [`crate::hud::HudEngine`].
    pub fn view(&self, now_ms: f64) -> MenuView {
        if !self.open {
            return MenuView::default();
        }
        let mut rows = [HudText::<32>::new(); MENU_ROWS];
        let _ = write!(rows[0], "TP TO TEAMMATE");
        let _ = write!(rows[1], "TP TO WAYPOINT");
        let _ = write!(rows[2], "HEAL + CLEAR STARS");
        let _ = write!(rows[3], "SPAWN: <{}>", MENU_VEHICLES[self.veh_idx].0);
        if self.char_total > 0 && self.char_idx > 0 {
            let _ = write!(rows[4], "NPC: <{}/{}>", self.char_idx, self.char_total);
        } else if self.char_total > 0 {
            let _ = write!(rows[4], "NPC: <BROWSE {}>", self.char_total);
        } else {
            let _ = write!(rows[4], "NPC: <PREV / NEXT>");
        }
        let _ = write!(rows[5], "CHAR: <{}>", if self.char_action_idx == 0 { "ADOPT NEARBY" } else { "PROTAGONIST" });
        let _ = write!(rows[6], "TIME: <{}>", MENU_TIMES[self.time_idx].0);
        let _ = write!(rows[7], "CLOCK: <{}>", if self.clock_frozen { "FROZEN" } else { "LIVE" });
        let _ = write!(rows[8], "WEATHER: <{}>", MENU_WEATHERS[self.weather_idx].0);
        let _ = write!(rows[9], "FRIENDLY FIRE: <{}>", if self.friendly_fire { "ON" } else { "OFF" });
        let _ = write!(rows[10], "3D NAMEPLATES: <{}>", if self.nameplates { "ON" } else { "OFF" });
        let _ = write!(rows[11], "RESYNC CO-OP");

        let toast = if now_ms < self.toast_until_ms {
            self.toast
        } else {
            HudText::new()
        };
        MenuView {
            open: true,
            selected: self.selected,
            rows,
            toast,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coop_menu_toggles_navigates_cycles_presets_and_emits_actions() {
        let mut m = CoopMenu::default();
        assert!(!m.is_open());

        // Toggle open on F7 rising edge; held F7 does not re-toggle.
        let toggle = MenuKeys { toggle: true, ..MenuKeys::default() };
        assert_eq!(m.step(toggle, true, true, 100.0), MenuAction::None);
        assert!(m.is_open());
        assert_eq!(m.step(toggle, true, true, 120.0), MenuAction::None);
        assert!(m.is_open());

        // Row 0 -> Enter emits TeleportTeammate.
        assert_eq!(m.step(MenuKeys { accept: true, ..MenuKeys::default() }, true, true, 200.0), MenuAction::TeleportTeammate);
        assert!(m.view(250.0).toast.as_str().contains("TEAMMATE"));

        // Scroll down 3 times to Row 3 (SPAWN), cycle right to SEDAN, then Enter -> SpawnVehicle.
        let down = MenuKeys { down: true, ..MenuKeys::default() };
        let none = MenuKeys::default();
        for i in 0..3 {
            let t = 300.0 + f64::from(i) * 50.0;
            assert_eq!(m.step(down, true, true, t), MenuAction::None);
            assert_eq!(m.step(none, true, true, t + 20.0), MenuAction::None);
        }
        assert_eq!(m.view(500.0).selected, 3);
        assert_eq!(m.step(MenuKeys { right: true, ..MenuKeys::default() }, true, true, 520.0), MenuAction::None);
        assert_eq!(m.step(none, true, true, 540.0), MenuAction::None);
        assert_eq!(
            m.step(MenuKeys { accept: true, ..MenuKeys::default() }, true, true, 560.0),
            MenuAction::SpawnVehicle(MENU_VEHICLES[1].1)
        );

        // Row 4 (NPC browse): Left -> Prev, Right -> Next, Enter -> Random, synced counter shown.
        assert_eq!(m.step(down, true, true, 580.0), MenuAction::None);
        assert_eq!(m.step(none, true, true, 600.0), MenuAction::None);
        assert_eq!(m.view(610.0).selected, 4);
        assert_eq!(m.step(MenuKeys { left: true, ..MenuKeys::default() }, true, true, 620.0), MenuAction::PrevCharacter);
        assert_eq!(m.step(none, true, true, 640.0), MenuAction::None);
        assert_eq!(m.step(MenuKeys { right: true, ..MenuKeys::default() }, true, true, 660.0), MenuAction::NextCharacter);
        assert_eq!(m.step(none, true, true, 680.0), MenuAction::None);
        assert_eq!(m.step(MenuKeys { accept: true, ..MenuKeys::default() }, true, true, 700.0), MenuAction::RandomCharacter);
        assert_eq!(m.step(none, true, true, 720.0), MenuAction::None);
        m.sync_catalog(14, 320);
        assert_eq!(m.view(730.0).rows[4].as_str(), "NPC: <14/320>");

        // Row 5 (CHAR action): Enter -> AdoptNearbyNpc; Right + Enter -> RestoreCharacter.
        assert_eq!(m.step(down, true, true, 740.0), MenuAction::None);
        assert_eq!(m.step(none, true, true, 760.0), MenuAction::None);
        assert_eq!(m.step(MenuKeys { accept: true, ..MenuKeys::default() }, true, true, 780.0), MenuAction::AdoptNearbyNpc);
        assert_eq!(m.step(none, true, true, 800.0), MenuAction::None);
        assert_eq!(m.step(MenuKeys { right: true, ..MenuKeys::default() }, true, true, 820.0), MenuAction::None);
        assert_eq!(m.step(none, true, true, 840.0), MenuAction::None);
        assert_eq!(m.step(MenuKeys { accept: true, ..MenuKeys::default() }, true, true, 860.0), MenuAction::RestoreCharacter);
        assert_eq!(m.step(none, true, true, 880.0), MenuAction::None);

        // Move to Row 9 (FRIENDLY FIRE) and toggle OFF with Left.
        for i in 0..4 {
            let t = 900.0 + f64::from(i) * 50.0;
            assert_eq!(m.step(down, true, true, t), MenuAction::None);
            assert_eq!(m.step(none, true, true, t + 20.0), MenuAction::None);
        }
        assert_eq!(m.view(1_150.0).selected, 9);
        assert_eq!(
            m.step(MenuKeys { left: true, ..MenuKeys::default() }, true, true, 1_170.0),
            MenuAction::SetFriendlyFire(false)
        );
        assert!(m.view(1_200.0).rows[9].as_str().contains("OFF"));

        // Move to Row 10 (3D NAMEPLATES) and toggle OFF.
        assert_eq!(m.step(down, false, true, 1_220.0), MenuAction::None);
        assert_eq!(m.step(none, false, true, 1_240.0), MenuAction::None);
        assert_eq!(
            m.step(MenuKeys { accept: true, ..MenuKeys::default() }, false, true, 1_260.0),
            MenuAction::SetNameplates(false)
        );

        // Row 11 (RESYNC CO-OP).
        assert_eq!(m.step(down, false, false, 1_300.0), MenuAction::None);
        assert_eq!(m.step(none, false, false, 1_320.0), MenuAction::None);
        assert_eq!(
            m.step(MenuKeys { accept: true, ..MenuKeys::default() }, false, false, 1_340.0),
            MenuAction::Resync
        );

        // Backspace closes the menu cleanly.
        assert_eq!(m.step(MenuKeys { back: true, ..MenuKeys::default() }, false, false, 1_400.0), MenuAction::None);
        assert!(!m.is_open());
    }
}
