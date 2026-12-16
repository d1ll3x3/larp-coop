//! Pure state machine for the in-game `F7` Co-op / Trainer overlay menu.
//!
//! Zero `unsafe`, zero heap allocations per frame, 100% deterministic for unit tests.
//! Rendered inside the game via [`crate::hud::HudEngine`] (`DrawRectRt` bitmap font)
//! and driven by foreground-guarded key polling on the script thread so players never
//! need to Alt-Tab to spawn vehicles, warp to teammates, toggle friendly fire, or
//! adjust authoritative time and weather.

use core::fmt::Write;

use coop_ipc::{StoryAction, StoryPhase};

use crate::combat::joaat;
use crate::hud::HudText;
use crate::mission::{RegroupMenuHint, StoryMenuState};

/// Number of selectable rows in the in-game `F1` Co-op Menu (`hud.rs` renders a 4-row
/// scrollable window, so HUD rect budget stays bounded inside `MAX_RECTS_PER_FRAME`).
pub const MENU_ROWS: usize = 15;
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
    /// Explicit opt-in enabling experimental full-NPC avatar browsing for Primary/Secondary
    /// (suspends in-game Phone and live Wallet while active; preserves logical role, saves & cash).
    EnableExperimentalNpc,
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
    /// Primary Host explicit story confirmation or waypoint objective command
    /// (verified against `qa/STORY_CONTRACT.md` permissions before IPC push).
    Story(StoryAction),
    /// Explicit local co-op wardrobe confirmation actions (Row 14, opt-in, never touches saves/money).
    WardrobeSave,
    WardrobeRestore,
    WardrobeToggleAuto,
    WardrobeClear,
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
    regroup_hint: RegroupMenuHint,
    story: StoryMenuState,
    /// Row 12 cycle index: `0` Complete, `1` Retry, `2` Abandon.
    story_confirm_idx: usize,
    /// Row 13 cycle index: `0` Mark Waypoint, `1` Clear Objective.
    story_obj_idx: usize,
    /// Row 14 cycle index: `0` Save Look, `1` Restore Look, `2` Auto-Restore toggle, `3` Clear Saved.
    wardrobe_idx: usize,
    wardrobe_has_saved: bool,
    wardrobe_auto: bool,
    /// `true` when connected as a 3rd/4th extra (`ROLE_ANY`) player (non-protagonist NPC role).
    is_extra_role: bool,
    /// Explicit opt-in for experimental full-NPC avatar mode on Primary/Secondary (`false` by default).
    exp_npc_opt_in: bool,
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
            regroup_hint: RegroupMenuHint::Teammate,
            story: StoryMenuState::default(),
            story_confirm_idx: 0,
            story_obj_idx: 0,
            wardrobe_idx: 0,
            wardrobe_has_saved: false,
            wardrobe_auto: false,
            is_extra_role: false,
            exp_npc_opt_in: false,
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

    /// Updates Row 0's voluntary host-regroup label from live session host health.
    pub fn sync_regroup(&mut self, hint: RegroupMenuHint) {
        self.regroup_hint = hint;
    }

    /// Updates Row 14's co-op wardrobe indicator (`has_saved` for current `(profile, role, model)`,
    /// and whether opt-in auto-restore is currently enabled).
    pub fn sync_wardrobe(&mut self, has_saved: bool, auto_restore: bool) {
        self.wardrobe_has_saved = has_saved;
        self.wardrobe_auto = auto_restore;
    }

    /// Synchronizes co-op identity mode so Primary/Secondary keep real protagonist identity
    /// unless experimental full-NPC avatar mode is explicitly enabled, while connected extra
    /// (`ROLE_ANY`) players browse non-protagonist NPCs directly.
    pub fn sync_identity_mode(&mut self, is_extra_role: bool, exp_npc_opt_in: bool) {
        self.is_extra_role = is_extra_role;
        self.exp_npc_opt_in = exp_npc_opt_in;
    }

    pub fn exp_npc_opt_in(&self) -> bool {
        self.exp_npc_opt_in
    }

    /// Updates Rows 12-13 with live authoritative story contract state and smart defaults
    /// when transitioning between live mission phases and `PendingOutcome`.
    pub fn sync_story(&mut self, next: StoryMenuState) {
        let prev_phase = self.story.phase;
        let prev_obj = self.story.objective_active;
        self.story = next;
        if next.phase != prev_phase {
            if next.phase.is_live_mission() {
                self.story_confirm_idx = 1; // Retry is the live-phase confirmation action.
            } else if next.phase == StoryPhase::PendingOutcome {
                self.story_confirm_idx = 0; // Complete default once mission ends.
            }
        }
        if next.objective_active != prev_obj || next.phase != prev_phase {
            if next.phase == StoryPhase::PendingOutcome && next.objective_active {
                self.story_obj_idx = 1; // Clear only in PendingOutcome.
            } else if !next.objective_active {
                self.story_obj_idx = 0; // Mark Waypoint when no objective is active.
            }
        }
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
                    if !self.is_extra_role && !self.exp_npc_opt_in {
                        self.set_toast("EXP NPC: NO PHONE/WALLET (ENTER)", now_ms);
                        return MenuAction::None;
                    }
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
                12 => {
                    if self.story.valid && self.story.is_host && self.story.phase != StoryPhase::Idle {
                        self.story_confirm_idx = if delta == 1 {
                            (self.story_confirm_idx + 1) % 3
                        } else {
                            (self.story_confirm_idx + 2) % 3
                        };
                    }
                    return MenuAction::None;
                }
                13 => {
                    if self.story.valid && self.story.is_host && self.story.phase != StoryPhase::Idle {
                        self.story_obj_idx = 1 - self.story_obj_idx;
                    }
                    return MenuAction::None;
                }
                14 => {
                    self.wardrobe_idx = if delta == 1 {
                        (self.wardrobe_idx + 1) % 4
                    } else {
                        (self.wardrobe_idx + 3) % 4
                    };
                    return MenuAction::None;
                }
                _ => {}
            }
        }

        if !accept {
            return MenuAction::None;
        }

        match self.selected {
            0 => {
                let msg = match self.regroup_hint {
                    RegroupMenuHint::Teammate => "WARPING TO TEAMMATE...",
                    RegroupMenuHint::HostReady { .. } => "REGROUPING...",
                    RegroupMenuHint::HostWaiting(_) => "HOST NOT READY",
                    RegroupMenuHint::AlreadyWithHost => "ALREADY WITH HOST",
                };
                self.set_toast(msg, now_ms);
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
            4 => {
                if !self.is_extra_role && !self.exp_npc_opt_in {
                    self.exp_npc_opt_in = true;
                    self.set_toast("EXP NPC ON: NO PHONE/WALLET", now_ms);
                    MenuAction::EnableExperimentalNpc
                } else {
                    MenuAction::RandomCharacter
                }
            }
            5 => {
                if self.char_action_idx == 0 {
                    if !self.is_extra_role && !self.exp_npc_opt_in {
                        self.set_toast("OPT IN ON EXP NPC ROW FIRST", now_ms);
                        MenuAction::None
                    } else {
                        MenuAction::AdoptNearbyNpc
                    }
                } else {
                    if !self.is_extra_role {
                        self.exp_npc_opt_in = false;
                    }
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
            12 => self.activate_story_confirm(now_ms),
            13 => self.activate_story_objective(now_ms),
            14 => match self.wardrobe_idx {
                0 => MenuAction::WardrobeSave,
                1 => MenuAction::WardrobeRestore,
                2 => MenuAction::WardrobeToggleAuto,
                _ => MenuAction::WardrobeClear,
            },
            _ => MenuAction::None,
        }
    }

    fn activate_story_confirm(&mut self, now_ms: f64) -> MenuAction {
        if !self.story.connected || !self.story.valid {
            self.set_toast("NO LINK", now_ms);
            return MenuAction::None;
        }
        if !self.story.is_host {
            self.set_toast("HOST ONLY", now_ms);
            return MenuAction::None;
        }
        if self.story.phase == StoryPhase::Idle || self.story.mission_seq == 0 {
            self.set_toast("NO MISSION", now_ms);
            return MenuAction::None;
        }
        let action = match self.story_confirm_idx {
            0 => StoryAction::ConfirmComplete,
            1 => StoryAction::ConfirmRetry,
            _ => StoryAction::ConfirmAbandon,
        };
        match action {
            StoryAction::ConfirmRetry => {
                if self.story.phase == StoryPhase::PendingOutcome && self.story.retry_armed {
                    self.set_toast("RETRY ON", now_ms);
                    return MenuAction::None;
                }
                MenuAction::Story(action)
            }
            StoryAction::ConfirmComplete | StoryAction::ConfirmAbandon => {
                if self.story.phase != StoryPhase::PendingOutcome {
                    self.set_toast("END FIRST", now_ms);
                    return MenuAction::None;
                }
                MenuAction::Story(action)
            }
            _ => MenuAction::None,
        }
    }

    fn activate_story_objective(&mut self, now_ms: f64) -> MenuAction {
        if !self.story.connected || !self.story.valid {
            self.set_toast("NO LINK", now_ms);
            return MenuAction::None;
        }
        if !self.story.is_host {
            self.set_toast("HOST ONLY", now_ms);
            return MenuAction::None;
        }
        if self.story.phase == StoryPhase::Idle || self.story.mission_seq == 0 {
            self.set_toast("NO MISSION", now_ms);
            return MenuAction::None;
        }
        if self.story_obj_idx == 0 {
            if !self.story.phase.is_live_mission() {
                self.set_toast("BAD PHASE", now_ms);
                return MenuAction::None;
            }
            // Always delegate to live `rt::waypoint()` + `submit_story_host_action` in `game.rs`
            // so newly placed waypoints never suffer the 500 ms periodic waypoint cache lag and
            // success toasts only display after actual IPC queue delivery.
            MenuAction::Story(StoryAction::SetObjective)
        } else {
            if !self.story.objective_active {
                self.set_toast("NO OBJ", now_ms);
                return MenuAction::None;
            }
            MenuAction::Story(StoryAction::ClearObjective)
        }
    }

    /// Builds a zero-allocation [`MenuView`] snapshot for [`crate::hud::HudEngine`].
    pub fn view(&self, now_ms: f64) -> MenuView {
        if !self.open {
            return MenuView::default();
        }
        let mut rows = [HudText::<32>::new(); MENU_ROWS];
        match self.regroup_hint {
            RegroupMenuHint::Teammate => {
                let _ = write!(rows[0], "TP TO TEAMMATE");
            }
            RegroupMenuHint::HostReady { dist_m: Some(d) } => {
                let _ = write!(rows[0], "REGROUP HOST {d}M");
            }
            RegroupMenuHint::HostReady { dist_m: None } => {
                let _ = write!(rows[0], "REGROUP HOST");
            }
            RegroupMenuHint::HostWaiting(tag) => {
                let _ = write!(rows[0], "HOST: {tag}");
            }
            RegroupMenuHint::AlreadyWithHost => {
                let _ = write!(rows[0], "WITH HOST");
            }
        }
        let _ = write!(rows[1], "TP TO WAYPOINT");
        let _ = write!(rows[2], "HEAL + CLEAR STARS");
        let _ = write!(rows[3], "SPAWN: <{}>", MENU_VEHICLES[self.veh_idx].0);
        if self.is_extra_role {
            if self.char_total > 0 && self.char_idx > 0 {
                let _ = write!(rows[4], "EXTRA NPC: <{}/{}>", self.char_idx, self.char_total);
            } else if self.char_total > 0 {
                let _ = write!(rows[4], "EXTRA NPC: <BROWSE {}>", self.char_total);
            } else {
                let _ = write!(rows[4], "EXTRA NPC: <PREV/NEXT>");
            }
            let _ = write!(rows[5], "CHAR: <{}>", if self.char_action_idx == 0 { "ADOPT NEARBY" } else { "DEFAULT NPC" });
        } else if !self.exp_npc_opt_in {
            let _ = write!(rows[4], "EXP NPC: <OFF>");
            let _ = write!(rows[5], "CHAR: <{}>", if self.char_action_idx == 0 { "ADOPT NEARBY" } else { "PROTAGONIST" });
        } else {
            if self.char_total > 0 && self.char_idx > 0 {
                let _ = write!(rows[4], "EXP NPC: <{}/{}>", self.char_idx, self.char_total);
            } else if self.char_total > 0 {
                let _ = write!(rows[4], "EXP NPC: <BROWSE {}>", self.char_total);
            } else {
                let _ = write!(rows[4], "EXP NPC: <PREV/NEXT>");
            }
            let _ = write!(rows[5], "CHAR: <{}>", if self.char_action_idx == 0 { "ADOPT NEARBY" } else { "PROTAGONIST" });
        }
        let _ = write!(rows[6], "TIME: <{}>", MENU_TIMES[self.time_idx].0);
        let _ = write!(rows[7], "CLOCK: <{}>", if self.clock_frozen { "FROZEN" } else { "LIVE" });
        let _ = write!(rows[8], "WEATHER: <{}>", MENU_WEATHERS[self.weather_idx].0);
        let _ = write!(rows[9], "FRIENDLY FIRE: <{}>", if self.friendly_fire { "ON" } else { "OFF" });
        let _ = write!(rows[10], "3D NAMEPLATES: <{}>", if self.nameplates { "ON" } else { "OFF" });
        let _ = write!(rows[11], "RESYNC CO-OP");
        if !self.story.valid {
            let _ = write!(rows[12], "STORY: OFF");
            let _ = write!(rows[13], "OBJ: NONE");
        } else if !self.story.is_host {
            match self.story.phase {
                StoryPhase::Idle => {
                    let _ = write!(rows[12], "STORY: IDLE");
                }
                StoryPhase::PendingOutcome => {
                    let _ = write!(rows[12], "STORY: WAIT");
                }
                StoryPhase::Active | StoryPhase::Cutscene | StoryPhase::Paused => {
                    let _ = write!(rows[12], "STORY: M{}", self.story.mission_seq);
                }
            }
            if self.story.objective_active {
                let _ = write!(rows[13], "OBJ: MARKED");
            } else {
                let _ = write!(rows[13], "OBJ: HOST");
            }
        } else if self.story.phase == StoryPhase::Idle {
            let _ = write!(rows[12], "STORY: IDLE");
            let _ = write!(rows[13], "OBJ: NONE");
        } else {
            let confirm_label = match self.story_confirm_idx {
                0 => "DONE",
                1 if self.story.phase == StoryPhase::PendingOutcome && self.story.retry_armed => "RETRY*",
                1 => "RETRY",
                _ => "ABORT",
            };
            let _ = write!(rows[12], "STORY:<{confirm_label}>");
            let obj_label = if self.story_obj_idx == 0 {
                if self.story.local_waypoint_active { "MARK" } else { "SET WP" }
            } else if self.story.objective_active {
                "CLEAR"
            } else {
                "NONE"
            };
            let _ = write!(rows[13], "OBJ:<{obj_label}>");
        }
        let look_label = match self.wardrobe_idx {
            0 => "SAVE LOOK",
            1 if self.wardrobe_has_saved => "RESTORE*",
            1 => "RESTORE",
            2 if self.wardrobe_auto => "AUTO:ON",
            2 => "AUTO:OFF",
            _ => "CLEAR",
        };
        let _ = write!(rows[14], "LOOK:<{look_label}>");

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

        // Row 4 (EXP NPC): default OFF blocks accidental Left/Right with Phone/Wallet warning;
        // explicit Enter opts in -> then Left/Right/Enter browse normally and synced counter shows.
        assert_eq!(m.step(down, true, true, 580.0), MenuAction::None);
        assert_eq!(m.step(none, true, true, 600.0), MenuAction::None);
        assert_eq!(m.view(610.0).selected, 4);
        assert_eq!(m.view(610.0).rows[4].as_str(), "EXP NPC: <OFF>");
        assert_eq!(m.step(MenuKeys { left: true, ..MenuKeys::default() }, true, true, 612.0), MenuAction::None);
        assert!(m.view(613.0).toast.as_str().contains("NO PHONE/WALLET"));
        assert_eq!(m.step(none, true, true, 614.0), MenuAction::None);
        assert_eq!(
            m.step(MenuKeys { accept: true, ..MenuKeys::default() }, true, true, 616.0),
            MenuAction::EnableExperimentalNpc
        );
        assert!(m.exp_npc_opt_in());
        assert_eq!(m.step(none, true, true, 618.0), MenuAction::None);
        assert_eq!(m.step(MenuKeys { left: true, ..MenuKeys::default() }, true, true, 620.0), MenuAction::PrevCharacter);
        assert_eq!(m.step(none, true, true, 640.0), MenuAction::None);
        assert_eq!(m.step(MenuKeys { right: true, ..MenuKeys::default() }, true, true, 660.0), MenuAction::NextCharacter);
        assert_eq!(m.step(none, true, true, 680.0), MenuAction::None);
        assert_eq!(m.step(MenuKeys { accept: true, ..MenuKeys::default() }, true, true, 700.0), MenuAction::RandomCharacter);
        assert_eq!(m.step(none, true, true, 720.0), MenuAction::None);
        m.sync_catalog(14, 320);
        assert_eq!(m.view(730.0).rows[4].as_str(), "EXP NPC: <14/320>");

        // Row 5 (CHAR action): Enter -> AdoptNearbyNpc (when opted in); Right + Enter -> RestoreCharacter (clears opt-in).
        assert_eq!(m.step(down, true, true, 740.0), MenuAction::None);
        assert_eq!(m.step(none, true, true, 760.0), MenuAction::None);
        assert_eq!(m.step(MenuKeys { accept: true, ..MenuKeys::default() }, true, true, 780.0), MenuAction::AdoptNearbyNpc);
        assert_eq!(m.step(none, true, true, 800.0), MenuAction::None);
        assert_eq!(m.step(MenuKeys { right: true, ..MenuKeys::default() }, true, true, 820.0), MenuAction::None);
        assert_eq!(m.step(none, true, true, 840.0), MenuAction::None);
        assert_eq!(m.step(MenuKeys { accept: true, ..MenuKeys::default() }, true, true, 860.0), MenuAction::RestoreCharacter);
        assert!(!m.exp_npc_opt_in());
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

    #[test]
    fn coop_menu_displays_dynamic_host_regroup_states_on_row_zero() {
        let mut m = CoopMenu::default();
        let _ = m.step(MenuKeys { toggle: true, ..MenuKeys::default() }, true, true, 10.0);

        m.sync_regroup(RegroupMenuHint::HostReady { dist_m: Some(140) });
        assert_eq!(m.view(20.0).rows[0].as_str(), "REGROUP HOST 140M");
        assert_eq!(
            m.step(MenuKeys { accept: true, ..MenuKeys::default() }, true, true, 30.0),
            MenuAction::TeleportTeammate
        );
        assert_eq!(m.view(40.0).toast.as_str(), "REGROUPING...");

        m.sync_regroup(RegroupMenuHint::HostWaiting("CUTSCENE"));
        assert_eq!(m.view(50.0).rows[0].as_str(), "HOST: CUTSCENE");

        m.sync_regroup(RegroupMenuHint::AlreadyWithHost);
        assert_eq!(m.view(60.0).rows[0].as_str(), "WITH HOST");

        m.sync_regroup(RegroupMenuHint::Teammate);
        assert_eq!(m.view(70.0).rows[0].as_str(), "TP TO TEAMMATE");
    }

    #[test]
    fn coop_menu_story_rows_enforce_host_only_permissions_and_honest_labels() {
        let mut m = CoopMenu::default();
        let none = MenuKeys::default();
        let down = MenuKeys { down: true, ..none };
        let accept = MenuKeys { accept: true, ..none };
        let right = MenuKeys { right: true, ..none };

        // Open menu and step down to Row 12 (STORY).
        let _ = m.step(MenuKeys { toggle: true, ..none }, true, true, 10.0);
        for i in 0..12 {
            let t = 20.0 + f64::from(i) * 50.0;
            let _ = m.step(down, true, true, t);
            let _ = m.step(none, true, true, t + 20.0);
        }
        assert_eq!(m.view(700.0).selected, 12);

        // 1. Guest in Active mission: Row 12 and Row 13 NEVER emit Story actions.
        m.sync_story(StoryMenuState {
            connected: true,
            valid: true,
            is_host: false,
            phase: StoryPhase::Active,
            mission_seq: 1,
            attempt_seq: 1,
            retry_armed: false,
            objective_active: true,
            local_waypoint_active: true,
        });
        assert_eq!(m.view(710.0).rows[12].as_str(), "STORY: M1");
        assert_eq!(m.view(710.0).rows[13].as_str(), "OBJ: MARKED");
        assert_eq!(m.step(accept, true, true, 720.0), MenuAction::None);
        assert_eq!(m.view(730.0).toast.as_str(), "HOST ONLY");
        let _ = m.step(none, true, true, 740.0);
        let _ = m.step(down, true, true, 760.0);
        let _ = m.step(none, true, true, 780.0);
        assert_eq!(m.view(790.0).selected, 13);
        assert_eq!(m.step(accept, true, true, 800.0), MenuAction::None);
        assert_eq!(m.view(810.0).toast.as_str(), "HOST ONLY");
        let _ = m.step(none, true, true, 820.0);

        // 2. Host in Active mission: Row 13 shows `OBJ:<SET WP>` when cached waypoint flag is false,
        //    yet still delegates activation to live `rt::waypoint()` in `game.rs` (eliminating 500 ms
        //    waypoint poll lag) and never sets a premature success toast before IPC queue push.
        m.sync_story(StoryMenuState {
            connected: true,
            valid: true,
            is_host: true,
            phase: StoryPhase::Active,
            mission_seq: 1,
            attempt_seq: 1,
            retry_armed: false,
            objective_active: false,
            local_waypoint_active: false,
        });
        assert_eq!(m.view(830.0).rows[13].as_str(), "OBJ:<SET WP>");
        assert_eq!(m.step(accept, true, true, 840.0), MenuAction::Story(StoryAction::SetObjective));
        assert_ne!(m.view(850.0).toast.as_str(), "OBJ SET", "success toast must wait for IPC push");
        let _ = m.step(none, true, true, 860.0);

        m.sync_story(StoryMenuState {
            connected: true,
            valid: true,
            is_host: true,
            phase: StoryPhase::Active,
            mission_seq: 1,
            attempt_seq: 1,
            retry_armed: false,
            objective_active: false,
            local_waypoint_active: true,
        });
        assert_eq!(m.view(870.0).rows[13].as_str(), "OBJ:<MARK>");
        assert_eq!(m.step(accept, true, true, 880.0), MenuAction::Story(StoryAction::SetObjective));
        assert_ne!(m.view(890.0).toast.as_str(), "OBJ SET", "success toast must wait for IPC push");
        let _ = m.step(none, true, true, 900.0);

        // Toggle Row 13 right to Clear Objective when active.
        m.sync_story(StoryMenuState {
            connected: true,
            valid: true,
            is_host: true,
            phase: StoryPhase::Active,
            mission_seq: 1,
            attempt_seq: 1,
            retry_armed: false,
            objective_active: true,
            local_waypoint_active: true,
        });
        let _ = m.step(right, true, true, 920.0);
        let _ = m.step(none, true, true, 940.0);
        assert_eq!(m.step(accept, true, true, 960.0), MenuAction::Story(StoryAction::ClearObjective));
        assert_ne!(m.view(970.0).toast.as_str(), "OBJ CLEAR", "success toast must wait for IPC push");
        let _ = m.step(none, true, true, 980.0);

        // 3. Move back up to Row 12: Active phase defaults to RETRY and blocks COMPLETE/ABANDON.
        let up = MenuKeys { up: true, ..none };
        let _ = m.step(up, true, true, 1_000.0);
        let _ = m.step(none, true, true, 1_020.0);
        assert_eq!(m.view(1_030.0).selected, 12);
        assert_eq!(m.view(1_030.0).rows[12].as_str(), "STORY:<RETRY>");
        assert_eq!(m.step(accept, true, true, 1_040.0), MenuAction::Story(StoryAction::ConfirmRetry));
        assert_ne!(m.view(1_050.0).toast.as_str(), "RETRY OK", "success toast must wait for IPC push");
        let _ = m.step(none, true, true, 1_060.0);

        // Cycle to ABANDON during Active -> blocked.
        let _ = m.step(right, true, true, 1_080.0);
        let _ = m.step(none, true, true, 1_100.0);
        assert_eq!(m.step(accept, true, true, 1_120.0), MenuAction::None);
        assert_eq!(m.view(1_130.0).toast.as_str(), "END FIRST");
        let _ = m.step(none, true, true, 1_140.0);

        // 4. PendingOutcome defaults to DONE; emits ConfirmComplete without premature toast.
        m.sync_story(StoryMenuState {
            connected: true,
            valid: true,
            is_host: true,
            phase: StoryPhase::PendingOutcome,
            mission_seq: 1,
            attempt_seq: 2,
            retry_armed: false,
            objective_active: false,
            local_waypoint_active: true,
        });
        assert_eq!(m.view(1_150.0).rows[12].as_str(), "STORY:<DONE>");
        assert_eq!(m.step(accept, true, true, 1_160.0), MenuAction::Story(StoryAction::ConfirmComplete));
        assert_ne!(m.view(1_170.0).toast.as_str(), "DONE OK", "success toast must wait for IPC push");
        let _ = m.step(none, true, true, 1_180.0);

        // Cycle to RETRY when already armed -> blocked; cycle to ABANDON -> allowed.
        m.sync_story(StoryMenuState {
            connected: true,
            valid: true,
            is_host: true,
            phase: StoryPhase::PendingOutcome,
            mission_seq: 1,
            attempt_seq: 2,
            retry_armed: true,
            objective_active: false,
            local_waypoint_active: true,
        });
        let _ = m.step(right, true, true, 1_200.0);
        let _ = m.step(none, true, true, 1_220.0);
        assert_eq!(m.step(accept, true, true, 1_240.0), MenuAction::None);
        assert_eq!(m.view(1_250.0).toast.as_str(), "RETRY ON");
        let _ = m.step(none, true, true, 1_260.0);

        let _ = m.step(right, true, true, 1_280.0);
        let _ = m.step(none, true, true, 1_300.0);
        assert_eq!(m.step(accept, true, true, 1_320.0), MenuAction::Story(StoryAction::ConfirmAbandon));
        assert_ne!(m.view(1_330.0).toast.as_str(), "ABANDONED", "success toast must wait for IPC push");
    }

    #[test]
    fn coop_menu_wardrobe_row_requires_explicit_accept_and_never_triggers_on_browse() {
        let mut m = CoopMenu::default();
        let none = MenuKeys::default();
        let down = MenuKeys { down: true, ..none };
        let right = MenuKeys { right: true, ..none };
        let accept = MenuKeys { accept: true, ..none };

        let _ = m.step(MenuKeys { toggle: true, ..none }, true, true, 10.0);
        for i in 0..14 {
            let t = 20.0 + f64::from(i) * 50.0;
            let _ = m.step(down, true, true, t);
            let _ = m.step(none, true, true, t + 20.0);
        }
        assert_eq!(m.view(800.0).selected, 14);
        m.sync_wardrobe(true, false);
        assert_eq!(m.view(810.0).rows[14].as_str(), "LOOK:<SAVE LOOK>");
        assert_eq!(m.step(accept, true, true, 820.0), MenuAction::WardrobeSave);
        let _ = m.step(none, true, true, 840.0);

        // Browsing with Right NEVER emits save/restore until Enter is pressed.
        assert_eq!(m.step(right, true, true, 860.0), MenuAction::None);
        let _ = m.step(none, true, true, 880.0);
        assert_eq!(m.view(890.0).rows[14].as_str(), "LOOK:<RESTORE*>");
        assert_eq!(m.step(accept, true, true, 900.0), MenuAction::WardrobeRestore);
        let _ = m.step(none, true, true, 920.0);

        assert_eq!(m.step(right, true, true, 940.0), MenuAction::None);
        let _ = m.step(none, true, true, 960.0);
        assert_eq!(m.view(970.0).rows[14].as_str(), "LOOK:<AUTO:OFF>");
        assert_eq!(m.step(accept, true, true, 980.0), MenuAction::WardrobeToggleAuto);
        let _ = m.step(none, true, true, 1_000.0);
        m.sync_wardrobe(true, true);
        assert_eq!(m.view(1_010.0).rows[14].as_str(), "LOOK:<AUTO:ON>");

        assert_eq!(m.step(right, true, true, 1_020.0), MenuAction::None);
        let _ = m.step(none, true, true, 1_040.0);
        assert_eq!(m.view(1_050.0).rows[14].as_str(), "LOOK:<CLEAR>");
        assert_eq!(m.step(accept, true, true, 1_060.0), MenuAction::WardrobeClear);
    }
}
