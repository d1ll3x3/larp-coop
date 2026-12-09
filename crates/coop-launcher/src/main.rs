//! Cross-platform desktop launcher GUI for `larp-coop` v2 (Client–Server
//! architecture, Linux Wayland/X11 + Windows x64).
//!
//! Supports three modes:
//! - **Host Server + Play**: starts local `coop-server` + local `coop-client`
//!   in 1 click and shows Tailscale/LAN IP + port + Copy.
//! - **Connect to Server**: connects `coop-client` to any `coop-server`.
//! - **Dedicated Server Only**: runs `coop-server` headless without launching a client.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bot;
mod config;
mod diagnostics;
mod ipc_watch;
mod mod_files;
mod net;
mod process;
mod updater;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use coop_ipc::{AttachState, sandbox as ipc_sandbox};
use coop_proto::{activity, joaat};
use eframe::egui::{self, Color32, CornerRadius, FontId, Key as EguiKey, Margin, RichText, Stroke, Vec2};

use crate::bot::{BotAction, BotController, BotKeyboardInput, BotWeapon, DriveMode, GamepadTarget};
use crate::config::{FeatureToggles, LauncherConfig, Mode, POP_PROFILES, Role, WEATHER_PRESETS, pop_profile_label};
use crate::ipc_watch::{IpcMonitor, OverallStatus};
use crate::mod_files::DllStatus;
use crate::net::HostAddresses;
use crate::process::{ProcessManager, SpawnSpec};
use crate::updater::{ReleaseInfo, UpdateState, Updater};

// Dark modern obsidian color palette
const BG_WINDOW: Color32 = Color32::from_rgb(13, 16, 23);
const BG_CARD: Color32 = Color32::from_rgb(20, 25, 36);
const BG_SURFACE: Color32 = Color32::from_rgb(27, 34, 49);
const BG_TERMINAL: Color32 = Color32::from_rgb(10, 13, 19);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(40, 49, 68);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(240, 244, 252);
const TEXT_MUTED: Color32 = Color32::from_rgb(142, 156, 182);
const ACCENT_BLUE: Color32 = Color32::from_rgb(56, 189, 248);
const ACCENT_GREEN: Color32 = Color32::from_rgb(34, 197, 94);
const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);
const ACCENT_RED: Color32 = Color32::from_rgb(239, 68, 68);
const STATUS_GRAY: Color32 = Color32::from_rgb(113, 124, 146);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainTab {
    Play,
    World,
    TestBot,
    SettingsLogs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogView {
    Session,
    Game,
    Crash,
}

/// Verified build 1.0.2.1 64-bit vehicle model keys with neutral Zero-Leak labels.
const TRAINER_VEHICLES: [(&str, &str, u64); 9] = [
    ("Standard Coupe", "Ground", 0x3d45_e1e6_9ec0_9232),
    ("City Sedan", "Ground", 0x65a4_6d35_b8a9_cfad),
    ("Street Motorbike", "Bike", 0x5021_84dc_cead_ec47),
    ("Speedboat", "Boat", 0xc82c_4aba_ac78_97a2),
    ("Utility Boat", "Boat", 0x1088_0fec_5b24_5c35),
    ("Biplane (2-Seat)", "Air", 0xa445_99a2_25b9_44ee),
    ("Seaplane (Multi-Seat)", "Air", 0xafbe_2516_20da_f34d),
    ("Light Prop Plane", "Air", 0x67a1_cbfe_0add_fd54),
    ("Helicopter (Cycle)", "Air", ipc_sandbox::MODEL_ANY_HELI),
];

/// Authoritative weather presets mapped via Joaat hash.
const TRAINER_WEATHERS: [(&str, &str); 8] = [
    ("Clear", "CLEAR"),
    ("Extra Sunny", "EXTRASUNNY"),
    ("Clouds", "CLOUDS"),
    ("Overcast", "OVERCAST"),
    ("Rain", "RAIN"),
    ("Thunder", "THUNDER"),
    ("Foggy", "FOGGY"),
    ("Snow", "SNOW"),
];

fn parse_hex_u32(s: &str) -> Option<u32> {
    let t = s.trim();
    let hex = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    if hex.is_empty() {
        return None;
    }
    u32::from_str_radix(hex, 16).ok().filter(|&v| v != 0)
}

fn parse_hex_u64(s: &str) -> Option<u64> {
    let t = s.trim();
    let hex = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    if hex.is_empty() {
        return None;
    }
    u64::from_str_radix(hex, 16).ok().filter(|&v| v != 0)
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("larp-coop v2 Launcher")
            .with_inner_size([880.0, 720.0])
            .with_min_inner_size([520.0, 300.0]),
        ..Default::default()
    };
    eframe::run_native("larp-coop v2 Launcher", options, Box::new(|cc| Ok(Box::new(LauncherApp::new(cc)))))
}

#[derive(Debug, Clone, Default)]
struct ActivityFinishMemory {
    last_kind: u8,
    last_victory: Option<bool>,
    last_score: u32,
    last_progress_pct: u8,
}

impl ActivityFinishMemory {
    fn observe(&mut self, st: &ipc_watch::LiveStatus) {
        if st.activity_state == 0 && st.activity_kind == activity::KIND_NONE {
            *self = ActivityFinishMemory::default();
            return;
        }
        if st.activity_kind != activity::KIND_NONE {
            self.last_kind = st.activity_kind;
        }
        match st.activity_state {
            3 => {
                self.last_score = st.activity_score;
                self.last_progress_pct = st.activity_progress_pct;
            }
            4 => {
                self.last_victory = Some(true);
                self.last_score = st.activity_score;
                self.last_progress_pct = 100;
            }
            5 => {
                self.last_victory = Some(false);
                self.last_score = st.activity_score;
                self.last_progress_pct = st.activity_progress_pct;
            }
            _ => {}
        }
    }
}

struct ActivityGuideSpec {
    kind: u8,
    param: u16,
    title: &'static str,
    button_label: &'static str,
    toast_label: &'static str,
    description: &'static str,
}

const ACTIVITY_GUIDES: [ActivityGuideSpec; 3] = [
    ActivityGuideSpec {
        kind: activity::KIND_WANTED_ESCAPE,
        param: 3,
        title: "Wanted Escape",
        button_label: "Start Wanted Escape",
        toast_label: "Started Wanted Escape (3★) — evade police line-of-sight!",
        description: "Triggers a shared party police pursuit. Work together to evade police line-of-sight and clear all stars before time runs out (also shown on the in-game HUD).",
    },
    ActivityGuideSpec {
        kind: activity::KIND_CHECKPOINT_RUN,
        param: 5,
        title: "Checkpoint Run",
        button_label: "Start Checkpoint Run",
        toast_label: "Started Checkpoint Run — follow the radar blip & 3D street beacon!",
        description: "Spawns sequential co-op checkpoints marked with a radar blip and a glowing 3D street beacon. Drive or run through every checkpoint before the timer expires.",
    },
    ActivityGuideSpec {
        kind: activity::KIND_HOLDOUT,
        param: 90,
        title: "Co-op Holdout",
        button_label: "Start Holdout",
        toast_label: "Started Co-op Holdout (90 s) — stay inside the defense zone!",
        description: "Marks a tactical defense zone around your party (radar circle + glowing 3D beacon). Stay inside the zone together and survive waves until the timer completes.",
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActivityScoreboardView {
    badge: &'static str,
    badge_color: Color32,
    activity_name: &'static str,
    detail: String,
    timer_mm_ss: String,
    score: u32,
    progress_pct: u8,
    action_callout: String,
    can_abort: bool,
}

fn format_activity_mm_ss(timer_sec: u16) -> String {
    format!("{:02}:{:02}", timer_sec / 60, timer_sec % 60)
}

fn activity_kind_title(kind: u8) -> &'static str {
    match kind {
        activity::KIND_WANTED_ESCAPE => "Wanted Escape",
        activity::KIND_CHECKPOINT_RUN => "Checkpoint Run",
        activity::KIND_HOLDOUT => "Co-op Holdout",
        _ => "Co-op Activity",
    }
}

fn is_activity_abortable(activity_state: u8) -> bool {
    matches!(activity_state, 1..=3)
}

fn build_activity_scoreboard(st: &ipc_watch::LiveStatus, mem: &ActivityFinishMemory) -> Option<ActivityScoreboardView> {
    if st.activity_state == 0 && st.activity_kind == activity::KIND_NONE {
        return None;
    }
    let eff_kind = if st.activity_kind != activity::KIND_NONE { st.activity_kind } else { mem.last_kind };
    let activity_name = activity_kind_title(eff_kind);
    let (badge, badge_color, can_abort, progress_pct, score) = match st.activity_state {
        1 | 2 => ("WARMUP", ACCENT_AMBER, true, st.activity_progress_pct.min(100), st.activity_score),
        3 => ("ACTIVE", ACCENT_BLUE, true, st.activity_progress_pct.min(100), st.activity_score),
        4 => ("VICTORY!", ACCENT_GREEN, false, 100, st.activity_score),
        5 => ("FAILED", ACCENT_RED, false, st.activity_progress_pct.min(100), st.activity_score),
        6 => match mem.last_victory {
            Some(true) => ("VICTORY!", ACCENT_GREEN, false, 100, mem.last_score),
            Some(false) => ("FAILED", ACCENT_RED, false, mem.last_progress_pct.min(100), mem.last_score),
            None => ("WARMUP", ACCENT_AMBER, false, st.activity_progress_pct.min(100), st.activity_score),
        },
        _ => ("ACTIVE", ACCENT_BLUE, true, st.activity_progress_pct.min(100), st.activity_score),
    };

    let action_callout = match badge {
        "WARMUP" => match eff_kind {
            activity::KIND_WANTED_ESCAPE => {
                "What to do right now in-game: Grab a fast vehicle with your party — police pursuit begins when warmup hits 00:00!"
                    .to_owned()
            }
            activity::KIND_CHECKPOINT_RUN => {
                "What to do right now in-game: Get ready to move — watch your radar for the first checkpoint blip and glowing 3D street beacon!"
                    .to_owned()
            }
            activity::KIND_HOLDOUT => {
                "What to do right now in-game: Group up with your party — a tactical defense zone and 3D beacon are locking around you!"
                    .to_owned()
            }
            _ => "What to do right now in-game: Regroup with your party — objective starts at 00:00!".to_owned(),
        },
        "ACTIVE" => match eff_kind {
            activity::KIND_WANTED_ESCAPE => {
                "What to do right now in-game: Evade police line-of-sight together and clear all wanted stars before the timer expires!"
                    .to_owned()
            }
            activity::KIND_CHECKPOINT_RUN => {
                "What to do right now in-game: Follow the radar blip and drive or run through each glowing 3D street beacon in order!"
                    .to_owned()
            }
            activity::KIND_HOLDOUT => {
                "What to do right now in-game: Stay inside the radar circle & glowing 3D beacon together and survive waves until 100%!"
                    .to_owned()
            }
            _ => "What to do right now in-game: Follow the in-game HUD objective with your party before time runs out!".to_owned(),
        },
        "VICTORY!" => {
            "What to do right now in-game: Objective complete! Great teamwork — pick another Co-op Activity below whenever ready."
                .to_owned()
        }
        _ => {
            "What to do right now in-game: Activity ended — regroup with your party in-game and click any Start button below to retry."
                .to_owned()
        }
    };

    let detail = st.activity_label.trim().to_owned();
    Some(ActivityScoreboardView {
        badge,
        badge_color,
        activity_name,
        detail,
        timer_mm_ss: format_activity_mm_ss(st.activity_timer_sec),
        score,
        progress_pct,
        action_callout,
        can_abort,
    })
}

/// Grace window after `larp.exe` exits before automatically restoring the Guest's solo save (ms)
/// so any final XGameSave flush settles cleanly on disk.
const SAVE_RESTORE_SETTLE_MS: u64 = 1_500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoRestoreAction {
    None,
    WaitingForGameExit,
    RestoreNow,
}

/// Pure state machine governing automatic restoration of a Guest's backed-up singleplayer save
/// (`saves.solo-backup`) once their co-op session ends and `larp.exe` is no longer running.
#[derive(Debug, Clone, Copy, Default)]
struct AutoSaveRestoreWatch {
    saw_larp_live: bool,
    armed_on_stop: bool,
    larp_stopped_at_ms: Option<u64>,
}

impl AutoSaveRestoreWatch {
    fn reset(&mut self) {
        self.saw_larp_live = false;
        self.armed_on_stop = false;
        self.larp_stopped_at_ms = None;
    }

    fn on_host_save_synced(&mut self) {
        self.reset();
    }

    fn on_session_stopped(&mut self) {
        self.armed_on_stop = true;
    }

    fn step(&mut self, enabled: bool, has_synced_backup: bool, larp_running: bool, now_ms: u64) -> AutoRestoreAction {
        if !enabled || !has_synced_backup {
            self.reset();
            return AutoRestoreAction::None;
        }
        if larp_running {
            self.saw_larp_live = true;
            self.larp_stopped_at_ms = None;
            return if self.armed_on_stop {
                AutoRestoreAction::WaitingForGameExit
            } else {
                AutoRestoreAction::None
            };
        }
        if self.armed_on_stop && !self.saw_larp_live {
            return AutoRestoreAction::RestoreNow;
        }
        if self.saw_larp_live || self.armed_on_stop {
            let stopped_at = *self.larp_stopped_at_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(stopped_at) >= SAVE_RESTORE_SETTLE_MS {
                return AutoRestoreAction::RestoreNow;
            }
        }
        AutoRestoreAction::None
    }
}

struct LauncherApp {
    launcher_dir: PathBuf,
    config_path: PathBuf,
    server_log_path: PathBuf,
    client_log_path: PathBuf,
    cfg: LauncherConfig,
    port_text: String,
    show_secret: bool,
    bundled_dll: Option<PathBuf>,
    server_bin: Option<PathBuf>,
    client_bin: Option<PathBuf>,
    dll_status: DllStatus,
    conflicting_mods: Vec<PathBuf>,
    disabled_mods: Vec<PathBuf>,
    auto_disable_conflicts: bool,
    has_solo_backup: bool,
    sync_marker_cache: Option<String>,
    save_sync_note: Option<(String, Color32)>,
    save_restore: AutoSaveRestoreWatch,
    started_at: Instant,
    last_save_restore_poll: Instant,
    addrs: Arc<Mutex<HostAddresses>>,
    addrs_busy: Arc<Mutex<bool>>,
    procs: ProcessManager,
    ipc: IpcMonitor,
    last_ipc_poll: Instant,
    last_file_log_poll: Instant,
    game_log_cache: String,
    crash_log_cache: String,
    active_tab: MainTab,
    log_view: LogView,
    toast: Option<(String, Color32, Instant)>,
    dirty_config: bool,
    last_save: Instant,
    updater: Updater,
    restarting: bool,
    last_export_zip: Option<String>,
    bot: BotController,
    compact_bot_view: bool,
    dpad_input: BotKeyboardInput,
    bot_speed_slider: f32,
    activity_memory: ActivityFinishMemory,
    trainer_hour: u8,
    trainer_freeze_clock: bool,
    trainer_custom_weather: String,
    trainer_custom_vehicle: String,
}

impl LauncherApp {
    fn new(cc: &eframe::CreationContext<'_>) -> LauncherApp {
        apply_dark_theme(&cc.egui_ctx);

        let launcher_dir = mod_files::launcher_dir();
        let config_path = config::config_file_path(&launcher_dir);
        let server_log_path = launcher_dir.join("server.log");
        let client_log_path = launcher_dir.join("client.log");
        let mut cfg = LauncherConfig::load_or_default(&config_path);
        if cfg.larp_folder.trim().is_empty()
            && let Some(detected) = mod_files::detect_larp_folder(&launcher_dir)
        {
            cfg.larp_folder = detected.to_string_lossy().into_owned();
        }
        let port_text = cfg.port.to_string();
        let bundled_dll = mod_files::find_bundled_dll(&launcher_dir);
        let server_bin = mod_files::find_server_binary(&launcher_dir);
        let client_bin = mod_files::find_client_binary(&launcher_dir);
        let dll_status = mod_files::check_dll_status(Path::new(cfg.larp_folder.trim()), bundled_dll.as_deref());
        let conflicting_mods = mod_files::find_conflicting_mods(Path::new(cfg.larp_folder.trim()));
        let disabled_mods = mod_files::find_disabled_mods(Path::new(cfg.larp_folder.trim()));
        let ipc_path = config::effective_ipc_path(&cfg);

        let bot = BotController::new(&launcher_dir);
        let mut app = LauncherApp {
            launcher_dir,
            config_path,
            server_log_path,
            client_log_path,
            cfg,
            port_text,
            show_secret: false,
            bundled_dll,
            server_bin,
            client_bin,
            dll_status,
            conflicting_mods,
            disabled_mods,
            auto_disable_conflicts: true,
            has_solo_backup: false,
            sync_marker_cache: None,
            save_sync_note: None,
            save_restore: AutoSaveRestoreWatch::default(),
            started_at: Instant::now(),
            last_save_restore_poll: Instant::now() - Duration::from_secs(5),
            addrs: Arc::new(Mutex::new(HostAddresses::default())),
            addrs_busy: Arc::new(Mutex::new(false)),
            procs: ProcessManager::default(),
            ipc: IpcMonitor::new(ipc_path),
            last_ipc_poll: Instant::now() - Duration::from_secs(1),
            last_file_log_poll: Instant::now() - Duration::from_secs(5),
            game_log_cache: String::new(),
            crash_log_cache: String::new(),
            active_tab: MainTab::Play,
            log_view: LogView::Session,
            toast: None,
            dirty_config: false,
            last_save: Instant::now(),
            updater: Updater::default(),
            restarting: false,
            last_export_zip: None,
            bot,
            compact_bot_view: false,
            dpad_input: BotKeyboardInput::default(),
            bot_speed_slider: 12.0,
            activity_memory: ActivityFinishMemory::default(),
            trainer_hour: 12,
            trainer_freeze_clock: false,
            trainer_custom_weather: String::new(),
            trainer_custom_vehicle: String::new(),
        };
        app.refresh_addresses();
        app.refresh_dll_status();
        app.refresh_file_logs();
        // Recover any Guest solo save left backed up from a previous crashed or unclean session.
        if app.has_synced_solo_backup() && app.cfg.auto_restore_save && !updater::is_larp_running(false) {
            app.try_auto_restore_solo_save("recovered previous session", false);
        }
        app
    }

    fn set_toast(&mut self, msg: impl Into<String>, color: Color32) {
        self.toast = Some((msg.into(), color, Instant::now()));
    }

    fn refresh_addresses(&self) {
        let mut busy = self.addrs_busy.lock().unwrap_or_else(|e| e.into_inner());
        if *busy {
            return;
        }
        *busy = true;
        drop(busy);
        let target = Arc::clone(&self.addrs);
        let busy_flag = Arc::clone(&self.addrs_busy);
        let _ = thread::Builder::new().name("net-detect".into()).spawn(move || {
            let detected = net::detect_addresses();
            *target.lock().unwrap_or_else(|e| e.into_inner()) = detected;
            *busy_flag.lock().unwrap_or_else(|e| e.into_inner()) = false;
        });
    }

    fn refresh_dll_status(&mut self) {
        self.bundled_dll = mod_files::find_bundled_dll(&self.launcher_dir);
        let larp = Path::new(self.cfg.larp_folder.trim());
        self.dll_status = mod_files::check_dll_status(larp, self.bundled_dll.as_deref());
        self.conflicting_mods = mod_files::find_conflicting_mods(larp);
        self.disabled_mods = mod_files::find_disabled_mods(larp);
        if let Some(saves_dir) = mod_files::resolve_saves_dir(larp) {
            self.has_solo_backup = coop_proto::save_sync::has_solo_backup(&saves_dir);
            self.sync_marker_cache = coop_proto::save_sync::read_sync_marker(&saves_dir);
        } else {
            self.has_solo_backup = false;
            self.sync_marker_cache = None;
        }
        self.ipc.set_path(config::effective_ipc_path(&self.cfg));
    }

    fn refresh_file_logs(&mut self) {
        let larp = Path::new(self.cfg.larp_folder.trim());
        let (log_path, crash_path) = if !self.cfg.larp_folder.trim().is_empty() && larp.is_dir() {
            (mod_files::resolve_game_log(larp), mod_files::resolve_crash_log(larp))
        } else {
            (
                self.launcher_dir.join("mods").join("larp-coop.log"),
                self.launcher_dir.join("mods").join(mod_files::CRASH_LOG_NAME),
            )
        };
        self.game_log_cache = process::read_log_tail(&log_path, 400, "Waiting for game log (start larp to create it).");
        self.crash_log_cache = process::read_log_tail(&crash_path, 200, "No crash report recorded — VEH Crash Guard writes here only on a fatal crash.");
        self.last_file_log_poll = Instant::now();
    }

    fn mark_dirty(&mut self) {
        self.dirty_config = true;
    }

    fn save_if_dirty(&mut self, force: bool) {
        if !self.dirty_config {
            return;
        }
        if !force && self.last_save.elapsed() < Duration::from_millis(500) {
            return;
        }
        if let Err(e) = self.cfg.save_to(&self.config_path) {
            self.procs.append_info(&format!("could not save {}: {e}", self.config_path.display()));
        }
        self.dirty_config = false;
        self.last_save = Instant::now();
    }

    fn start_session(&mut self) {
        self.save_if_dirty(true);
        let ipc_path = config::effective_ipc_path(&self.cfg);
        self.ipc.set_path(ipc_path.clone());

        let mut specs: Vec<SpawnSpec> = Vec::new();
        let needs_server = matches!(self.cfg.mode, Mode::HostPlay | Mode::DedicatedServer);
        let needs_client = matches!(self.cfg.mode, Mode::HostPlay | Mode::Connect);

        if needs_server {
            let Some(srv_bin) = self.server_bin.clone().or_else(|| mod_files::find_server_binary(&self.launcher_dir)) else {
                self.set_toast("coop-server binary not found next to launcher.", ACCENT_RED);
                return;
            };
            self.server_bin = Some(srv_bin.clone());
            match config::build_server_args(&self.cfg, Some(&self.server_log_path)) {
                Ok(args) => specs.push(SpawnSpec { label: "server".into(), bin: srv_bin, args }),
                Err(e) => {
                    self.set_toast(e, ACCENT_AMBER);
                    return;
                }
            }
        }

        if needs_client {
            let Some(cli_bin) = self.client_bin.clone().or_else(|| mod_files::find_client_binary(&self.launcher_dir)) else {
                self.set_toast("coop-client binary not found next to launcher.", ACCENT_RED);
                return;
            };
            self.client_bin = Some(cli_bin.clone());
            let port = if self.cfg.port == 0 { config::DEFAULT_PORT } else { self.cfg.port };
            let local_target = format!("127.0.0.1:{port}");
            let target_override = if self.cfg.mode == Mode::HostPlay { Some(local_target.as_str()) } else { None };
            match config::build_client_args(&self.cfg, &ipc_path, target_override, Some(&self.client_log_path)) {
                Ok(args) => specs.push(SpawnSpec { label: "client".into(), bin: cli_bin, args }),
                Err(e) => {
                    self.set_toast(e, ACCENT_AMBER);
                    return;
                }
            }
        }

        match self.procs.start_specs(&specs) {
            Ok(()) => {
                self.log_view = LogView::Session;
                let msg = match self.cfg.mode {
                    Mode::HostPlay => "Server + Client started.",
                    Mode::Connect => "Client connecting to server...",
                    Mode::DedicatedServer => "Dedicated server started.",
                };
                self.set_toast(msg, ACCENT_GREEN);
            }
            Err(e) => self.set_toast(e, ACCENT_RED),
        }
    }

    fn stop_session(&mut self) {
        self.bot.stop();
        bot::clear_ipc_input_mute(self.ipc.path());
        self.procs.stop_all();
        self.procs.clear_error();
        self.save_restore.on_session_stopped();
        if self.has_synced_solo_backup() && self.cfg.auto_restore_save {
            let larp_running = updater::is_larp_running(self.ipc.status().game_live);
            if !self.try_auto_restore_solo_save("session stopped", larp_running) && larp_running {
                let msg = "Stopped. Waiting for larp to close before auto-restoring your solo save...";
                self.save_sync_note = Some((msg.into(), ACCENT_AMBER));
                self.set_toast(msg, ACCENT_AMBER);
                return;
            }
        }
        self.set_toast("Stopped.", STATUS_GRAY);
    }

    fn start_test_bot(&mut self) {
        let server_addr = match self.cfg.mode {
            Mode::HostPlay | Mode::DedicatedServer => format!("127.0.0.1:{}", self.cfg.port),
            Mode::Connect => {
                let raw = self.cfg.server_address.trim();
                if raw.is_empty() {
                    format!("127.0.0.1:{}", self.cfg.port)
                } else if raw.contains(':') {
                    raw.to_owned()
                } else {
                    format!("{raw}:{}", self.cfg.port)
                }
            }
        };
        let secret = self.cfg.secret.trim().to_owned();
        if secret.is_empty() {
            self.set_toast("Set a shared secret before starting Test Bot.", ACCENT_AMBER);
            return;
        }
        let ipc_path = self.ipc.path().to_path_buf();
        match self.bot.start(server_addr.clone(), secret, "TestBot".into(), ipc_path) {
            Ok(()) => {
                self.procs.append_info(&format!("test bot connecting to {server_addr}"));
                self.set_toast(format!("Test Bot connecting to {server_addr}"), ACCENT_GREEN);
            }
            Err(e) => self.set_toast(e, ACCENT_RED),
        }
    }

    fn resolve_remote_server_addr(&self) -> Result<std::net::SocketAddr, String> {
        use std::net::ToSocketAddrs;
        let port = if self.cfg.port == 0 { config::DEFAULT_PORT } else { self.cfg.port };
        let target = match self.cfg.mode {
            Mode::HostPlay | Mode::DedicatedServer => format!("127.0.0.1:{port}"),
            Mode::Connect => {
                let f = config::format_server_target(&self.cfg.server_address, port);
                if f.is_empty() {
                    return Err("Enter the server address first.".into());
                }
                f
            }
        };
        target
            .to_socket_addrs()
            .map_err(|e| format!("Invalid server address '{target}': {e}"))?
            .next()
            .ok_or_else(|| format!("Could not resolve server address '{target}'."))
    }

    fn sync_host_save_now(&mut self, quiet_if_unavailable: bool) -> bool {
        if updater::is_larp_running(self.ipc.status().game_live) {
            let msg = "Close larp before syncing campaign saves.";
            self.save_sync_note = Some((msg.into(), ACCENT_AMBER));
            self.set_toast(msg, ACCENT_AMBER);
            return false;
        }
        let larp_dir = PathBuf::from(self.cfg.larp_folder.trim());
        let Some(saves_dir) = mod_files::resolve_saves_dir(&larp_dir) else {
            let msg = "Select a valid larp folder before syncing saves.";
            self.save_sync_note = Some((msg.into(), ACCENT_AMBER));
            self.set_toast(msg, ACCENT_AMBER);
            return false;
        };
        let secret = self.cfg.secret.trim().to_owned();
        if secret.is_empty() {
            let msg = "Enter the session secret before syncing saves.";
            self.save_sync_note = Some((msg.into(), ACCENT_AMBER));
            self.set_toast(msg, ACCENT_AMBER);
            return false;
        }
        let addr = match self.resolve_remote_server_addr() {
            Ok(a) => a,
            Err(e) => {
                self.save_sync_note = Some((e.clone(), ACCENT_AMBER));
                self.set_toast(e, ACCENT_AMBER);
                return false;
            }
        };
        match coop_proto::save_sync::download_remote_save(addr, &secret, Duration::from_secs(6)) {
            Ok(bundle_bytes) => match coop_proto::save_sync::apply_bundle_to_saves(&saves_dir, &bundle_bytes) {
                Ok(out) => {
                    let backup_tag = match out.backup {
                        coop_proto::save_sync::BackupOutcome::Created(_) => "solo save backed up",
                        coop_proto::save_sync::BackupOutcome::PreservedExisting(_) => "solo backup preserved",
                        coop_proto::save_sync::BackupOutcome::NoLocalSave => "no prior solo save",
                    };
                    let summary = format!(
                        "Host save synced ({} KiB, {}, {})",
                        out.payload_bytes / 1024,
                        &out.digest_hex[..10],
                        backup_tag
                    );
                    self.procs.append_info(&format!("save-sync: {summary}"));
                    self.save_restore.on_host_save_synced();
                    self.refresh_dll_status();
                    self.save_sync_note = Some((summary.clone(), ACCENT_GREEN));
                    self.set_toast(summary, ACCENT_GREEN);
                    true
                }
                Err(e) => {
                    let msg = format!("Failed to apply Host save: {e}");
                    self.procs.append_info(&format!("save-sync error: {msg}"));
                    self.save_sync_note = Some((msg.clone(), ACCENT_RED));
                    self.set_toast(msg, ACCENT_RED);
                    false
                }
            },
            Err(e) => {
                if quiet_if_unavailable && e.kind() != std::io::ErrorKind::PermissionDenied {
                    let note = format!("Save sync skipped ({e})");
                    self.procs.append_info(&format!("save-sync: {note}"));
                    self.save_sync_note = Some((note, STATUS_GRAY));
                    true
                } else {
                    let col = if e.kind() == std::io::ErrorKind::PermissionDenied { ACCENT_RED } else { ACCENT_AMBER };
                    let msg = format!("Save sync: {e}");
                    self.procs.append_info(&format!("save-sync: {msg}"));
                    self.save_sync_note = Some((msg.clone(), col));
                    self.set_toast(msg, col);
                    false
                }
            }
        }
    }

    fn push_host_save_to_server(&mut self) {
        let larp_dir = PathBuf::from(self.cfg.larp_folder.trim());
        let Some(saves_dir) = mod_files::resolve_saves_dir(&larp_dir) else {
            self.set_toast("Select a valid larp folder first.", ACCENT_AMBER);
            return;
        };
        let secret = self.cfg.secret.trim().to_owned();
        if secret.is_empty() {
            self.set_toast("Enter the session secret first.", ACCENT_AMBER);
            return;
        }
        let port = if self.cfg.port == 0 { config::DEFAULT_PORT } else { self.cfg.port };
        let target_str = if self.cfg.mode == Mode::HostPlay {
            format!("127.0.0.1:{port}")
        } else {
            config::format_server_target(&self.cfg.server_address, port)
        };
        use std::net::ToSocketAddrs;
        let Ok(Some(addr)) = target_str.to_socket_addrs().map(|mut it| it.next()) else {
            self.set_toast("Enter a valid server address first.", ACCENT_AMBER);
            return;
        };
        let bundle = match coop_proto::save_sync::pack_saves_dir(&saves_dir) {
            Ok(b) => b,
            Err(e) => {
                let msg = format!("Could not pack local saves: {e}");
                self.save_sync_note = Some((msg.clone(), ACCENT_AMBER));
                self.set_toast(msg, ACCENT_AMBER);
                return;
            }
        };
        match coop_proto::save_sync::upload_remote_save(addr, &secret, &bundle.bytes, Duration::from_secs(6)) {
            Ok(()) => {
                let msg = format!(
                    "Uploaded Host save ({} KiB, {}) to {addr}",
                    bundle.payload_bytes / 1024,
                    &bundle.digest_hex[..10]
                );
                self.procs.append_info(&format!("save-sync: {msg}"));
                self.save_sync_note = Some((msg.clone(), ACCENT_GREEN));
                self.set_toast(msg, ACCENT_GREEN);
            }
            Err(e) => {
                let msg = format!("Upload failed: {e}");
                self.save_sync_note = Some((msg.clone(), ACCENT_RED));
                self.set_toast(msg, ACCENT_RED);
            }
        }
    }

    fn has_synced_solo_backup(&self) -> bool {
        self.has_solo_backup && self.sync_marker_cache.is_some()
    }

    fn try_auto_restore_solo_save(&mut self, reason: &str, larp_running: bool) -> bool {
        if !self.cfg.auto_restore_save || !self.has_synced_solo_backup() || larp_running {
            return false;
        }
        let larp_dir = PathBuf::from(self.cfg.larp_folder.trim());
        let Some(saves_dir) = mod_files::resolve_saves_dir(&larp_dir) else {
            return false;
        };
        match coop_proto::save_sync::restore_solo_saves(&saves_dir) {
            Ok(n) => {
                let msg = format!("Auto-restored your solo save ({n} files; {reason}).");
                self.procs.append_info(&format!("save-sync: {msg}"));
                self.save_restore.reset();
                self.refresh_dll_status();
                self.save_sync_note = Some((msg.clone(), ACCENT_GREEN));
                self.set_toast(msg, ACCENT_GREEN);
                true
            }
            Err(e) => {
                let msg = format!("Auto-restore solo save failed: {e}");
                self.procs.append_info(&format!("save-sync error: {msg}"));
                self.save_sync_note = Some((msg.clone(), ACCENT_RED));
                self.set_toast(msg, ACCENT_RED);
                false
            }
        }
    }

    fn restore_solo_save_now(&mut self) {
        if updater::is_larp_running(self.ipc.status().game_live) {
            self.set_toast("Close larp before restoring your solo save.", ACCENT_AMBER);
            return;
        }
        let larp_dir = PathBuf::from(self.cfg.larp_folder.trim());
        let Some(saves_dir) = mod_files::resolve_saves_dir(&larp_dir) else {
            return;
        };
        match coop_proto::save_sync::restore_solo_saves(&saves_dir) {
            Ok(n) => {
                let msg = format!("Restored solo save ({n} files); profile settings preserved.");
                self.procs.append_info(&format!("save-sync: {msg}"));
                self.save_restore.reset();
                self.refresh_dll_status();
                self.save_sync_note = Some((msg.clone(), ACCENT_GREEN));
                self.set_toast(msg, ACCENT_GREEN);
            }
            Err(e) => {
                let msg = format!("Restore failed: {e}");
                self.save_sync_note = Some((msg.clone(), ACCENT_RED));
                self.set_toast(msg, ACCENT_RED);
            }
        }
    }

    fn disable_other_mods(&mut self) {
        if updater::is_larp_running(self.ipc.status().game_live) {
            self.set_toast("Close larp before disabling conflicting mods.", ACCENT_AMBER);
            return;
        }
        let list = self.conflicting_mods.clone();
        match mod_files::disable_conflicting_mods(&list) {
            Ok(n) => {
                self.procs.append_info(&format!("disabled {n} conflicting mod file(s) (.disabled)"));
                self.refresh_dll_status();
                self.set_toast(format!("Disabled {n} conflicting mod(s)."), ACCENT_GREEN);
            }
            Err(e) => self.set_toast(format!("Could not disable mod(s): {e}"), ACCENT_RED),
        }
    }

    fn restore_other_mods(&mut self) {
        if updater::is_larp_running(self.ipc.status().game_live) {
            self.set_toast("Close larp before restoring mods.", ACCENT_AMBER);
            return;
        }
        let list = self.disabled_mods.clone();
        match mod_files::restore_disabled_mods(&list) {
            Ok(n) => {
                self.procs.append_info(&format!("restored {n} disabled mod file(s)"));
                self.refresh_dll_status();
                self.set_toast(format!("Restored {n} mod(s)."), ACCENT_BLUE);
            }
            Err(e) => self.set_toast(format!("Could not restore mod(s): {e}"), ACCENT_RED),
        }
    }

    fn launch_larp(&mut self) {
        self.save_if_dirty(true);
        self.refresh_dll_status();
        let larp_dir = PathBuf::from(self.cfg.larp_folder.trim());
        let Some(entry) = mod_files::find_game_entrypoint(&larp_dir) else {
            self.set_toast("No launch script or larp.exe found in larp Folder.", ACCENT_AMBER);
            return;
        };
        if !self.conflicting_mods.is_empty() {
            let names: Vec<String> = self
                .conflicting_mods
                .iter()
                .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect();
            if self.auto_disable_conflicts {
                let list = self.conflicting_mods.clone();
                if let Ok(n) = mod_files::disable_conflicting_mods(&list) {
                    self.procs.append_info(&format!(
                        "auto-disabled {n} conflicting mod(s) ({}) -> .disabled (click 'Restore Disabled Mods' anytime)",
                        names.join(", ")
                    ));
                    self.refresh_dll_status();
                }
            } else {
                self.procs.append_info(&format!(
                    "warning: conflicting mod DLL(s) left enabled ({}) — disable them if the game hangs or crashes",
                    names.join(", ")
                ));
            }
        }
        if self.cfg.mode == Mode::Connect && self.cfg.auto_sync_save && !self.sync_host_save_now(true) {
            return;
        }
        let ipc_path = config::effective_ipc_path(&self.cfg);
        self.ipc.set_path(ipc_path.clone());
        let log_path = mod_files::resolve_game_log(&larp_dir);
        let mut env_vars = config::game_env_vars(&self.cfg, &ipc_path, Some(&log_path));
        env_vars.push(("SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS".into(), "1".into()));
        match process::launch_game(&entry, &larp_dir, &env_vars) {
            Ok(()) => {
                self.procs.append_info(&format!("launched {}", entry.display()));
                self.set_toast(format!("Launched {}", entry.file_name().unwrap_or_default().to_string_lossy()), ACCENT_BLUE);
            }
            Err(e) => self.set_toast(e, ACCENT_RED),
        }
    }

    fn install_mod(&mut self) {
        let Some(bundled) = self.bundled_dll.clone() else {
            self.set_toast("Bundled mods/larp_coop.dll not found.", ACCENT_RED);
            return;
        };
        let larp_dir = PathBuf::from(self.cfg.larp_folder.trim());
        if !larp_dir.is_dir() {
            self.set_toast("Select a valid larp folder first.", ACCENT_AMBER);
            return;
        }
        let target = mod_files::resolve_mods_dir(&larp_dir).join(mod_files::DLL_NAME);
        match mod_files::install_dll(&bundled, &target) {
            Ok(()) => {
                self.procs.append_info(&format!("installed {}", target.display()));
                self.refresh_dll_status();
                self.set_toast("Mod installed & verified.", ACCENT_GREEN);
            }
            Err(e) => self.set_toast(format!("Install failed: {e}"), ACCENT_RED),
        }
    }

    fn uninstall_mod(&mut self) {
        let larp_dir = PathBuf::from(self.cfg.larp_folder.trim());
        if !larp_dir.is_dir() {
            return;
        }
        let target = mod_files::resolve_mods_dir(&larp_dir).join(mod_files::DLL_NAME);
        match mod_files::uninstall_dll(&target) {
            Ok(()) => {
                self.procs.append_info(&format!("removed {}", target.display()));
                self.refresh_dll_status();
                self.set_toast("Mod uninstalled.", STATUS_GRAY);
            }
            Err(e) => self.set_toast(format!("Uninstall failed: {e}"), ACCENT_RED),
        }
    }

    fn begin_self_update(&mut self, rel: ReleaseInfo, ipc_game_live: bool) {
        if updater::is_larp_running(ipc_game_live) {
            self.updater.set_error("Close larp.exe first");
            self.set_toast("Close larp.exe first before updating.", ACCENT_AMBER);
            return;
        }
        self.save_if_dirty(true);
        if self.procs.is_running() {
            self.procs.stop_all();
            self.procs.clear_error();
        }
        let larp_dir = {
            let trimmed = self.cfg.larp_folder.trim();
            if trimmed.is_empty() { None } else { Some(PathBuf::from(trimmed)) }
        };
        self.procs.append_info(&format!("starting self-update to v{} ({})", rel.version, rel.asset_name));
        self.updater.start_update(rel, self.launcher_dir.clone(), larp_dir);
    }

    fn needs_setup_attention(&self) -> bool {
        self.cfg.mode != Mode::DedicatedServer
            && (matches!(self.dll_status, DllStatus::NotInstalled { .. } | DllStatus::UpdateAvailable { .. } | DllStatus::NoLarpFolder)
                || !self.conflicting_mods.is_empty())
    }

    fn render_header(&mut self, ui: &mut egui::Ui) {
        let st = self.ipc.status().clone();
        let upd = self.updater.state();
        let dot_color = match st.overall {
            OverallStatus::Offline => STATUS_GRAY,
            OverallStatus::ServerRunning => ACCENT_BLUE,
            OverallStatus::Connecting => ACCENT_AMBER,
            OverallStatus::Connected => ACCENT_GREEN,
            OverallStatus::Error => ACCENT_RED,
        };

        card_frame().show(ui, |ui| {
            // Row 1: Brand, version, updater & live connection/game badges
            ui.horizontal(|ui| {
                ui.label(RichText::new("larp-coop").font(FontId::proportional(20.0)).strong().color(TEXT_PRIMARY));
                pill(ui, &format!("v{}", env!("CARGO_PKG_VERSION")), STATUS_GRAY);
                ui.add_space(4.0);

                if ui.add_enabled(!upd.is_busy(), egui::Button::new(RichText::new("Check Updates").small())).clicked() {
                    self.updater.check_updates();
                }

                match &upd {
                    UpdateState::Idle => {}
                    UpdateState::Checking => {
                        ui.label(RichText::new("Checking...").small().color(TEXT_MUTED));
                    }
                    UpdateState::UpToDate { version } => {
                        ui.label(RichText::new(format!("Up to date (v{version})")).small().color(ACCENT_GREEN));
                    }
                    UpdateState::Available(rel) => {
                        ui.label(RichText::new(format!("v{} ready", rel.version)).small().strong().color(ACCENT_AMBER));
                        let btn = egui::Button::new(RichText::new("Update Now").small().strong().color(Color32::BLACK))
                            .fill(ACCENT_GREEN)
                            .stroke(Stroke::new(1.0, ACCENT_GREEN))
                            .corner_radius(CornerRadius::same(6));
                        if ui.add(btn).clicked() {
                            self.begin_self_update(rel.clone(), st.game_live);
                        }
                    }
                    UpdateState::Working { stage } => {
                        ui.label(RichText::new(stage).small().color(ACCENT_BLUE));
                    }
                    UpdateState::Restarting { version } => {
                        ui.label(RichText::new(format!("Restarting to v{version}...")).small().color(ACCENT_GREEN));
                    }
                    UpdateState::Error(msg) => {
                        let short = if msg.len() > 42 { format!("{}...", &msg[..39]) } else { msg.clone() };
                        ui.label(RichText::new(format!("Update error: {short}")).small().color(ACCENT_RED)).on_hover_text(msg);
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::Frame::new()
                        .fill(dot_color.linear_multiply(0.16))
                        .stroke(Stroke::new(1.0, dot_color))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::symmetric(10, 4))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let (rect, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                                ui.painter().circle_filled(rect.center(), 4.0, dot_color);
                                ui.label(RichText::new(st.overall.label()).small().strong().color(dot_color));
                            });
                        });

                    let (game_text, game_col) = if st.game_live {
                        match st.attach_state {
                            AttachState::Attached => (format!("Game: Attached ({} stand-in)", st.stand_ins), ACCENT_GREEN),
                            AttachState::WaitingScripts => ("Game: Waiting for scripts".into(), ACCENT_AMBER),
                            AttachState::Searching => ("Game: Searching...".into(), ACCENT_AMBER),
                            AttachState::UnsupportedBuild => ("Game: Unsupported build".into(), ACCENT_RED),
                            AttachState::Conflict => ("Game: Mod hook conflict".into(), ACCENT_RED),
                            AttachState::Error => (format!("Game: {}", st.last_error), ACCENT_RED),
                            AttachState::Stopped => ("Game: Stopped".into(), ACCENT_RED),
                            AttachState::None => ("Game: Starting...".into(), ACCENT_AMBER),
                        }
                    } else {
                        ("Game: Idle".into(), STATUS_GRAY)
                    };
                    pill(ui, &game_text, game_col);
                });
            });

            // Row 2: Compact live player/activity/error strip (shown only when active)
            let has_live_strip = (st.client_live && st.server_connected) || st.game_live || self.procs.last_error().is_some();
            if has_live_strip {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if st.client_live && st.server_connected {
                        ui.label(
                            RichText::new(format!("#{} ({}) · {} ms", st.local_player_id, st.local_role, st.interp_delay_ms))
                                .small()
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        if st.remotes.is_empty() {
                            ui.label(RichText::new("· Waiting for teammates...").small().color(TEXT_MUTED));
                        } else {
                            for p in &st.remotes {
                                let info = ipc_watch::remote_label(p);
                                let col = if p.paused {
                                    ACCENT_AMBER
                                } else if p.dead {
                                    ACCENT_RED
                                } else {
                                    ACCENT_BLUE
                                };
                                pill(ui, &info, col);
                            }
                        }
                    }
                    if st.game_live && st.veh_guard_armed {
                        pill(ui, "Crash Guard", ACCENT_GREEN);
                    }
                    if st.game_live && st.in_mission {
                        pill(ui, "Mission", ACCENT_BLUE);
                    }
                    if st.game_live && st.in_cutscene {
                        pill(ui, "Cutscene", ACCENT_AMBER);
                    }
                    if st.game_live && st.local_paused {
                        pill(ui, "Paused", ACCENT_AMBER);
                    }
                    if st.client_live
                        && st.server_connected
                        && let Some(act_line) = ipc_watch::activity_line(&st)
                    {
                        let act_col = match st.activity_state {
                            1 | 2 => ACCENT_AMBER,
                            3 => ACCENT_BLUE,
                            4 => ACCENT_GREEN,
                            5 => ACCENT_RED,
                            _ => TEXT_MUTED,
                        };
                        pill(ui, &format!("Activity: {act_line}"), act_col);
                    }
                    if let Some(err) = self.procs.last_error() {
                        ui.label(RichText::new(format!("Process error: {err}")).small().color(ACCENT_RED));
                    }
                });
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            // Row 3: Clean 4-tab navigation bar + global toast feedback
            let bot_running = self.bot.is_running();
            let setup_warn = self.needs_setup_attention();
            ui.horizontal(|ui| {
                for (tab, label, dot) in [
                    (MainTab::Play, "Play", None),
                    (MainTab::World, "World & Activities", None),
                    (MainTab::TestBot, "Test Bot", bot_running.then_some(ACCENT_GREEN)),
                    (MainTab::SettingsLogs, "Settings & Logs", setup_warn.then_some(ACCENT_AMBER)),
                ] {
                    let selected = self.active_tab == tab;
                    let text = RichText::new(label)
                        .strong()
                        .color(if selected { Color32::BLACK } else { TEXT_PRIMARY });
                    let btn = egui::Button::new(text)
                        .fill(if selected { ACCENT_BLUE } else { BG_SURFACE })
                        .stroke(Stroke::new(1.0, if selected { ACCENT_BLUE } else { BORDER_SUBTLE }))
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(0.0, 28.0));
                    let resp = ui.add(btn);
                    if let Some(dcol) = dot {
                        let c = egui::pos2(resp.rect.right() - 7.0, resp.rect.top() + 7.0);
                        ui.painter().circle_filled(c, 3.5, dcol);
                    }
                    if resp.clicked() {
                        self.active_tab = tab;
                        if tab == MainTab::SettingsLogs && matches!(self.log_view, LogView::Game | LogView::Crash) {
                            self.refresh_file_logs();
                        }
                    }
                }

                if let Some((msg, col, at)) = &self.toast {
                    if at.elapsed() < Duration::from_secs(5) {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(RichText::new(msg).small().strong().color(*col));
                        });
                    } else {
                        self.toast = None;
                    }
                }
            });
        });
    }

    fn render_mode_and_session(&mut self, ui: &mut egui::Ui, running: bool) {
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Session Setup").size(14.5).strong().color(TEXT_PRIMARY));
                ui.add_space(10.0);
                ui.add_enabled_ui(!running, |ui| {
                    for mode in [Mode::HostPlay, Mode::Connect, Mode::DedicatedServer] {
                        let selected = self.cfg.mode == mode;
                        let btn = egui::Button::new(RichText::new(mode.label()).strong().color(if selected { Color32::BLACK } else { TEXT_PRIMARY }))
                            .fill(if selected { ACCENT_BLUE } else { BG_SURFACE })
                            .stroke(Stroke::new(1.0, if selected { ACCENT_BLUE } else { BORDER_SUBTLE }))
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(146.0, 30.0));
                        if ui.add(btn).clicked() {
                            self.cfg.set_mode(mode);
                            self.mark_dirty();
                            if mode == Mode::HostPlay && self.has_synced_solo_backup() && self.cfg.auto_restore_save {
                                let larp_running = updater::is_larp_running(self.ipc.status().game_live);
                                self.try_auto_restore_solo_save("switched to Host mode", larp_running);
                            }
                        }
                    }
                });
                if running {
                    ui.label(RichText::new("(Stop session to switch mode)").small().color(TEXT_MUTED));
                }
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            egui::Grid::new("session_grid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                if self.cfg.mode != Mode::DedicatedServer {
                    ui.label(RichText::new("Player Name").color(TEXT_MUTED));
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!running, egui::TextEdit::singleline(&mut self.cfg.player_name).desired_width(180.0))
                            .changed()
                        {
                            self.mark_dirty();
                        }
                        ui.add_space(12.0);
                        ui.label(RichText::new("Role").color(TEXT_MUTED));
                        ui.add_enabled_ui(!running, |ui| {
                            egui::ComboBox::from_id_salt("role_combo")
                                .selected_text(self.cfg.role.label())
                                .width(150.0)
                                .show_ui(ui, |ui| {
                                    for r in [Role::Auto, Role::Primary, Role::Secondary] {
                                        if ui.selectable_value(&mut self.cfg.role, r, r.label()).changed() {
                                            self.mark_dirty();
                                        }
                                    }
                                });
                        });
                    });
                    ui.end_row();
                }

                ui.label(RichText::new("Session Secret").color(TEXT_MUTED));
                ui.horizontal(|ui| {
                    let edit = egui::TextEdit::singleline(&mut self.cfg.secret)
                        .password(!self.show_secret)
                        .hint_text("Shared BLAKE3 secret passphrase")
                        .desired_width(240.0);
                    if ui.add_enabled(!running, edit).changed() {
                        self.mark_dirty();
                    }
                    if ui.button(if self.show_secret { "Hide" } else { "Show" }).clicked() {
                        self.show_secret = !self.show_secret;
                    }
                    if ui.add_enabled(!running, egui::Button::new("Generate")).clicked() {
                        self.cfg.secret = config::generate_secret();
                        self.show_secret = true;
                        self.mark_dirty();
                        self.set_toast("Generated new session secret.", ACCENT_BLUE);
                    }
                });
                ui.end_row();

                match self.cfg.mode {
                    Mode::HostPlay | Mode::DedicatedServer => {
                        ui.label(RichText::new("Server Port & IPs").color(TEXT_MUTED));
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(!running, egui::TextEdit::singleline(&mut self.port_text).desired_width(75.0))
                                .changed()
                                && let Ok(p) = self.port_text.trim().parse::<u16>()
                                && p != 0
                            {
                                self.cfg.port = p;
                                self.mark_dirty();
                            }
                            let busy = *self.addrs_busy.lock().unwrap_or_else(|e| e.into_inner());
                            let addrs = self.addrs.lock().unwrap_or_else(|e| e.into_inner()).clone();
                            let port = self.cfg.port;
                            if let Some(ts) = addrs.tailscale {
                                let full = format!("{ts}:{port}");
                                if ui.button(format!("Copy Tailscale {full}")).clicked() {
                                    ui.ctx().copy_text(full.clone());
                                    self.set_toast(format!("Copied {full}"), ACCENT_GREEN);
                                }
                            }
                            if let Some(lan) = addrs.lan {
                                let full = format!("{lan}:{port}");
                                if ui.button(format!("Copy LAN {full}")).clicked() {
                                    ui.ctx().copy_text(full.clone());
                                    self.set_toast(format!("Copied {full}"), ACCENT_GREEN);
                                }
                            }
                            if ui.add_enabled(!busy, egui::Button::new(if busy { "Scanning..." } else { "Refresh IPs" })).clicked() {
                                self.refresh_addresses();
                            }
                        });
                        ui.end_row();

                        ui.label(RichText::new("Server World").color(TEXT_MUTED));
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Clock").small().color(TEXT_MUTED));
                            if ui
                                .add_enabled(!running, egui::TextEdit::singleline(&mut self.cfg.clock_start).desired_width(58.0))
                                .changed()
                            {
                                self.mark_dirty();
                            }
                            ui.add_space(8.0);
                            ui.label(RichText::new("Weather").small().color(TEXT_MUTED));
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("weather_combo")
                                    .selected_text(&self.cfg.weather)
                                    .width(105.0)
                                    .show_ui(ui, |ui| {
                                        for &w in WEATHER_PRESETS {
                                            if ui.selectable_value(&mut self.cfg.weather, w.to_owned(), w).changed() {
                                                self.mark_dirty();
                                            }
                                        }
                                    });
                            });
                            ui.add_space(8.0);
                            ui.label(RichText::new("Max Players").small().color(TEXT_MUTED));
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("max_players_combo")
                                    .selected_text(self.cfg.max_players.to_string())
                                    .width(48.0)
                                    .show_ui(ui, |ui| {
                                        for n in 1u8..=4 {
                                            if ui.selectable_value(&mut self.cfg.max_players, n, n.to_string()).changed() {
                                                self.mark_dirty();
                                            }
                                        }
                                    });
                            });
                            ui.add_space(8.0);
                            ui.label(RichText::new("Population").small().color(TEXT_MUTED));
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("pop_profile_combo")
                                    .selected_text(self.cfg.pop_profile.name())
                                    .width(78.0)
                                    .show_ui(ui, |ui| {
                                        for p in POP_PROFILES {
                                            if ui.selectable_value(&mut self.cfg.pop_profile, p, pop_profile_label(p)).changed() {
                                                self.mark_dirty();
                                            }
                                        }
                                    });
                            });
                        });
                        ui.end_row();
                    }
                    Mode::Connect => {
                        ui.label(RichText::new("Server Address").color(TEXT_MUTED));
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    !running,
                                    egui::TextEdit::singleline(&mut self.cfg.server_address)
                                        .hint_text("100.x.x.x:27060 or server IP:port")
                                        .desired_width(240.0),
                                )
                                .changed()
                            {
                                self.mark_dirty();
                            }
                            ui.add_space(8.0);
                            ui.label(RichText::new("Default Port").color(TEXT_MUTED));
                            if ui
                                .add_enabled(!running, egui::TextEdit::singleline(&mut self.port_text).desired_width(70.0))
                                .changed()
                                && let Ok(p) = self.port_text.trim().parse::<u16>()
                                && p != 0
                            {
                                self.cfg.port = p;
                                self.mark_dirty();
                            }
                        });
                        ui.end_row();
                        ui.label(RichText::new("Campaign Saves").color(TEXT_MUTED));
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .checkbox(&mut self.cfg.auto_sync_save, "Auto-sync Host Save on Launch")
                                .on_hover_text("Backs up your solo save once and syncs the Host's campaign progress before starting the game.")
                                .changed()
                            {
                                self.mark_dirty();
                            }
                            if ui
                                .checkbox(&mut self.cfg.auto_restore_save, "Auto-restore Solo Save on Exit")
                                .on_hover_text("Automatically restores your original solo save as soon as the game or launcher closes.")
                                .changed()
                            {
                                self.mark_dirty();
                            }
                        });
                        ui.end_row();
                    }
                }
            });
        });
    }

    fn render_mod_card(&mut self, ui: &mut egui::Ui) {
        if self.cfg.mode == Mode::DedicatedServer {
            return;
        }
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("larp Folder & Mod DLL").strong().color(TEXT_PRIMARY));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (badge_text, badge_col) = match &self.dll_status {
                        DllStatus::InstalledUpToDate { hash, .. } => (format!("Installed & Up to date ({})", &hash[..10]), ACCENT_GREEN),
                        DllStatus::UpdateAvailable { .. } => ("Update available".into(), ACCENT_AMBER),
                        DllStatus::NotInstalled { .. } => ("Not installed".into(), ACCENT_RED),
                        DllStatus::BundledMissing => ("Bundled DLL missing".into(), ACCENT_AMBER),
                        DllStatus::NoLarpFolder => ("Select larp folder".into(), STATUS_GRAY),
                    };
                    pill(ui, &badge_text, badge_col);
                });
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let changed = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.cfg.larp_folder)
                            .hint_text("Path to folder containing larp.exe / play.sh")
                            .desired_width(ui.available_width() - 180.0),
                    )
                    .changed();
                if changed {
                    self.mark_dirty();
                    self.refresh_dll_status();
                }
                if ui.button("Auto-detect").clicked() {
                    if let Some(found) = mod_files::detect_larp_folder(&self.launcher_dir) {
                        self.cfg.larp_folder = found.to_string_lossy().into_owned();
                        self.mark_dirty();
                        self.refresh_dll_status();
                        self.set_toast("Detected larp folder.", ACCENT_BLUE);
                    } else {
                        self.set_toast("Could not auto-detect larp folder; enter path manually.", ACCENT_AMBER);
                    }
                }
                if ui.button("Recheck").clicked() {
                    self.refresh_dll_status();
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let can_install = matches!(
                    self.dll_status,
                    DllStatus::NotInstalled { .. } | DllStatus::UpdateAvailable { .. } | DllStatus::InstalledUpToDate { .. }
                );
                let install_label = match self.dll_status {
                    DllStatus::UpdateAvailable { .. } => "Update Mod DLL",
                    DllStatus::InstalledUpToDate { .. } => "Reinstall Mod DLL",
                    _ => "Install Mod DLL",
                };
                if ui.add_enabled(can_install, egui::Button::new(install_label)).clicked() {
                    self.install_mod();
                }
                let can_uninstall = matches!(self.dll_status, DllStatus::InstalledUpToDate { .. } | DllStatus::UpdateAvailable { .. });
                if ui.add_enabled(can_uninstall, egui::Button::new("Uninstall Mod")).clicked() {
                    self.uninstall_mod();
                }
                if let DllStatus::InstalledUpToDate { target, .. }
                | DllStatus::UpdateAvailable { target, .. }
                | DllStatus::NotInstalled { target, .. } = &self.dll_status
                {
                    ui.label(RichText::new(format!("Target: {}", target.display())).small().color(TEXT_MUTED));
                }
            });

            if !self.conflicting_mods.is_empty() {
                ui.add_space(6.0);
                let names: Vec<String> = self
                    .conflicting_mods
                    .iter()
                    .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .collect();
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Conflicting mod(s) detected: {} — extra native hooks can hang or crash co-op.",
                            names.join(", ")
                        ))
                        .small()
                        .strong()
                        .color(ACCENT_AMBER),
                    );
                    if ui.small_button("Disable Other Mods").clicked() {
                        self.disable_other_mods();
                    }
                    ui.checkbox(&mut self.auto_disable_conflicts, RichText::new("Auto-disable on Launch").small());
                });
            } else if !self.disabled_mods.is_empty() {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{} third-party mod(s) disabled (.disabled) for clean co-op.", self.disabled_mods.len()))
                            .small()
                            .color(TEXT_MUTED),
                    );
                    if ui.small_button("Restore Disabled Mods").clicked() {
                        self.restore_other_mods();
                    }
                });
            }

            let larp_dir = PathBuf::from(self.cfg.larp_folder.trim());
            if let Some(saves_dir) = mod_files::resolve_saves_dir(&larp_dir) {
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);
                let game_live = self.ipc.status().game_live;
                let has_backup = self.has_solo_backup;
                let marker = self.sync_marker_cache.clone();

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Campaign Save Sync:").small().strong().color(TEXT_PRIMARY));
                    match self.cfg.mode {
                        Mode::HostPlay => {
                            let status_txt = if saves_dir.is_dir() {
                                "Host save shared automatically with Guests on session port"
                            } else {
                                "No local saves folder yet (play once to create)"
                            };
                            ui.label(RichText::new(status_txt).small().color(TEXT_MUTED));
                        }
                        Mode::Connect => {
                            if ui
                                .checkbox(&mut self.cfg.auto_sync_save, "Auto-sync Host Save on Launch")
                                .on_hover_text("Backs up your solo save once to saves.solo-backup and syncs the Host's campaign progress before starting larp (keeps your own display & control settings).")
                                .changed()
                            {
                                self.mark_dirty();
                            }
                            if ui
                                .checkbox(&mut self.cfg.auto_restore_save, "Auto-restore Solo Save on Exit")
                                .on_hover_text("Automatically restores your original solo save from saves.solo-backup as soon as larp closes, you click Stop, or you close the launcher.")
                                .changed()
                            {
                                self.mark_dirty();
                            }
                            if ui
                                .add_enabled(!game_live, egui::Button::new("Sync Host Save Now"))
                                .on_disabled_hover_text("Close larp before syncing saves")
                                .clicked()
                            {
                                self.sync_host_save_now(false);
                            }
                            if has_backup
                                && ui
                                    .add_enabled(!game_live, egui::Button::new("Restore Solo Save"))
                                    .on_hover_text("Restores your original singleplayer save from saves.solo-backup")
                                    .clicked()
                            {
                                self.restore_solo_save_now();
                            }
                            if ui
                                .small_button("Push My Save to Server")
                                .on_hover_text("For headless Dedicated Servers (VPS): uploads your local save as the authoritative Host save")
                                .clicked()
                            {
                                self.push_host_save_to_server();
                            }
                        }
                        Mode::DedicatedServer => {}
                    }
                });

                if let Some((note, col)) = &self.save_sync_note {
                    ui.label(RichText::new(note).small().color(*col));
                } else if let Some(m) = marker {
                    let backup_info = if has_backup { "Solo backup protected · " } else { "" };
                    ui.label(RichText::new(format!("{backup_info}Active synced save: {m}")).small().color(ACCENT_GREEN));
                } else if has_backup {
                    ui.label(RichText::new("Solo save backup present (saves.solo-backup).").small().color(ACCENT_BLUE));
                }
            }
        });
    }

    fn render_advanced(&mut self, ui: &mut egui::Ui, running: bool) {
        card_frame().show(ui, |ui| {
            egui::CollapsingHeader::new(RichText::new("Advanced / Subsystem Switches").strong().color(TEXT_PRIMARY))
                .default_open(false)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    ui.add_enabled_ui(!running, |ui| {
                        let t = &mut self.cfg.toggles;
                        let mut changed = false;
                        egui::Grid::new("toggles_grid").num_columns(2).spacing([24.0, 4.0]).show(ui, |ui| {
                            changed |= ui.checkbox(&mut t.players, "Remote Player Stand-ins").changed();
                            changed |= ui.checkbox(&mut t.outfits, "MetaPed Outfit Sync (<= 23 layers)").changed();
                            ui.end_row();
                            changed |= ui.checkbox(&mut t.blips, "Friendly Map / Minimap Blips").changed();
                            changed |= ui.checkbox(&mut t.waypoints, "Shared Map Waypoints").changed();
                            ui.end_row();
                            changed |= ui.checkbox(&mut t.clock_weather, "Authoritative Clock & Weather").changed();
                            changed |= ui.checkbox(&mut t.role_switch, "Auto Role Switch (CHANGE_PLAYER_PED)").changed();
                            ui.end_row();
                            changed |= ui.checkbox(&mut t.dedup_secondary, "Park Duplicate Secondary Protagonist").changed();
                            ui.label("");
                            ui.end_row();
                            changed |= ui.checkbox(&mut t.vehicles, "Vehicles (shared, network ownership)").changed();
                            changed |= ui.checkbox(&mut t.combat, "Combat & Impacts").changed();
                            ui.end_row();
                            changed |= ui.checkbox(&mut t.revive, "Revive").changed();
                            changed |= ui.checkbox(&mut t.shared_wanted, "Shared Wanted").changed();
                            ui.end_row();
                            changed |= ui.checkbox(&mut t.open_world, "Open World (OneSync Traffic & NPCs)").changed();
                            changed |= ui.checkbox(&mut t.police_ai, "Police AI (Synced Cruisers & Officers)").changed();
                            ui.end_row();
                            changed |= ui.checkbox(&mut t.mission_wingman, "Mission Wingman (Hostile Sync)").changed();
                            ui.label("");
                            ui.end_row();
                        });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("IPC File").small().color(TEXT_MUTED));
                            let mut default_cfg = self.cfg.clone();
                            default_cfg.ipc_path.clear();
                            let ipc_hint = config::effective_ipc_path(&default_cfg).to_string_lossy().into_owned();
                            if ui
                                .add(egui::TextEdit::singleline(&mut self.cfg.ipc_path).hint_text(ipc_hint).desired_width(340.0))
                                .changed()
                            {
                                changed = true;
                            }
                            if ui.button("Reset Defaults").clicked() {
                                self.cfg.toggles = FeatureToggles::default();
                                self.cfg.pop_profile = coop_proto::PopProfile::Light;
                                self.cfg.ipc_path.clear();
                                changed = true;
                            }
                        });
                        if changed {
                            self.mark_dirty();
                            self.ipc.set_path(config::effective_ipc_path(&self.cfg));
                        }
                    });
                });
        });
    }

    fn render_actions(&mut self, ui: &mut egui::Ui, running: bool) {
        card_frame().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let start_label = match self.cfg.mode {
                    Mode::HostPlay => "Start Server + Client",
                    Mode::Connect => "Connect to Server",
                    Mode::DedicatedServer => "Start Dedicated Server",
                };
                if running {
                    let stop_btn = egui::Button::new(RichText::new("Stop Session").size(14.0).strong().color(Color32::WHITE))
                        .fill(ACCENT_RED)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(185.0, 40.0));
                    if ui.add(stop_btn).clicked() {
                        self.stop_session();
                    }
                } else {
                    let start_btn = egui::Button::new(RichText::new(start_label).size(14.0).strong().color(Color32::BLACK))
                        .fill(ACCENT_GREEN)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(185.0, 40.0));
                    if ui.add(start_btn).clicked() {
                        self.start_session();
                    }
                }

                if self.cfg.mode != Mode::DedicatedServer {
                    ui.add_space(6.0);
                    let entry = mod_files::find_game_entrypoint(Path::new(self.cfg.larp_folder.trim()));
                    let launch_btn = egui::Button::new(RichText::new("Launch Game").size(14.0).strong().color(TEXT_PRIMARY))
                        .fill(BG_SURFACE)
                        .stroke(Stroke::new(1.2, ACCENT_BLUE))
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(145.0, 40.0));
                    let resp = ui.add_enabled(entry.is_some(), launch_btn);
                    let resp = match &entry {
                        Some(p) => resp.on_hover_text(format!("Launches {} with v2 IPC & crash guard", p.display())),
                        None => resp.on_disabled_hover_text("Select a valid larp folder in Settings & Logs first"),
                    };
                    if resp.clicked() {
                        self.launch_larp();
                    }

                    ui.add_space(10.0);
                    if ui
                        .checkbox(&mut self.cfg.skip_intro, RichText::new("Skip Intro Video").strong())
                        .on_hover_text(
                            "Passes LARP_SKIP_INTRO=1 to skip only the startup intro movie (4K, 450 frames). Never disables in-game or mission videos.",
                        )
                        .changed()
                    {
                        self.mark_dirty();
                    }
                }
            });
        });
    }

    fn render_play_readiness(&mut self, ui: &mut egui::Ui) {
        let st = self.ipc.status().clone();
        card_frame().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if self.cfg.mode != Mode::DedicatedServer {
                    match &self.dll_status {
                        DllStatus::InstalledUpToDate { hash, .. } => {
                            pill(ui, &format!("Mod DLL Ready ({})", &hash[..8]), ACCENT_GREEN);
                        }
                        DllStatus::UpdateAvailable { .. } => {
                            pill(ui, "Mod DLL Update Needed", ACCENT_AMBER);
                            if ui.small_button("Update DLL Now").clicked() {
                                self.install_mod();
                            }
                        }
                        DllStatus::NotInstalled { .. } => {
                            pill(ui, "Mod DLL Not Installed", ACCENT_RED);
                            if ui.small_button("Install DLL Now").clicked() {
                                self.install_mod();
                            }
                        }
                        DllStatus::BundledMissing => {
                            pill(ui, "Bundled DLL Missing", ACCENT_AMBER);
                        }
                        DllStatus::NoLarpFolder => {
                            pill(ui, "Select Game Folder", ACCENT_AMBER);
                            if ui.small_button("Open Settings").clicked() {
                                self.active_tab = MainTab::SettingsLogs;
                            }
                        }
                    }

                    if !self.conflicting_mods.is_empty() {
                        pill(ui, &format!("{} Conflicting Mod(s)", self.conflicting_mods.len()), ACCENT_AMBER);
                        if ui.small_button("Disable Conflicts").clicked() {
                            self.disable_other_mods();
                        }
                    }

                    if self.cfg.mode == Mode::Connect {
                        let save_lbl = match (self.cfg.auto_sync_save, self.cfg.auto_restore_save) {
                            (true, true) => "Saves: Auto-sync & Auto-restore ON",
                            (true, false) => "Saves: Auto-sync ON (manual restore)",
                            (false, true) => "Saves: Solo protected (manual sync)",
                            (false, false) => "Saves: Manual",
                        };
                        pill(ui, save_lbl, if self.cfg.auto_restore_save { ACCENT_BLUE } else { STATUS_GRAY });
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Settings & Logs →").clicked() {
                        self.active_tab = MainTab::SettingsLogs;
                    }
                });
            });

            if st.client_live && st.server_connected {
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(5.0);
                let max_pool = st
                    .ped_pool_pct
                    .into_iter()
                    .chain(st.veh_pool_pct)
                    .chain(st.alloc_frag_pct)
                    .max()
                    .unwrap_or(0);
                let bar_col = if max_pool >= 80 { ACCENT_RED } else { TEXT_PRIMARY };
                ui.label(RichText::new(ipc_watch::telemetry_bar_line(&st)).small().strong().color(bar_col));
                ui.horizontal_wrapped(|ui| {
                    let party_col = if st.local_revive != 0 {
                        ACCENT_RED
                    } else if st.party_wanted > 0 {
                        ACCENT_AMBER
                    } else {
                        TEXT_MUTED
                    };
                    ui.label(RichText::new(ipc_watch::party_line(&st)).small().color(party_col));
                    ui.label(RichText::new("·").small().color(BORDER_SUBTLE));
                    let pop_col = if max_pool >= 75 {
                        ACCENT_AMBER
                    } else if st.zone_role == 2 {
                        ACCENT_BLUE
                    } else {
                        TEXT_MUTED
                    };
                    ui.label(RichText::new(ipc_watch::pop_telemetry_line(&st)).small().color(pop_col));
                });
            }
        });
    }

    fn export_logs(&mut self, ctx: &egui::Context) {
        let session_logs = self.procs.logs_text();
        let larp_folder = PathBuf::from(self.cfg.larp_folder.trim());
        let st = self.ipc.status().clone();
        let ipc_path = self.ipc.path().to_path_buf();
        let input = diagnostics::BundleInput {
            launcher_dir: &self.launcher_dir,
            larp_folder: &larp_folder,
            cfg: &self.cfg,
            dll_status: &self.dll_status,
            ipc_status: &st,
            ipc_path: &ipc_path,
            session_logs: &session_logs,
            server_log_path: Some(&self.server_log_path),
            client_log_path: Some(&self.client_log_path),
        };
        match diagnostics::export_log_bundle(&input) {
            Ok(res) => {
                let name = res.zip_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "logs.zip".into());
                self.last_export_zip = Some(name.clone());
                self.procs.append_info(&format!("exported {} log file(s) to {}", res.files_included, res.zip_path.display()));
                ctx.copy_text(res.clipboard_summary);
                diagnostics::reveal_file(&res.zip_path);
                self.set_toast(format!("Saved {name} ({} files) — ready to share!", res.files_included), ACCENT_GREEN);
            }
            Err(e) => {
                self.procs.append_info(&format!("log export failed: {e}"));
                self.set_toast(format!("Export failed: {e}"), ACCENT_RED);
            }
        }
    }

    fn report_bug(&mut self, ctx: &egui::Context) {
        if self.last_export_zip.is_none() {
            self.export_logs(ctx);
        }
        let url = diagnostics::build_issue_url(&self.cfg, self.ipc.status(), self.last_export_zip.as_deref());
        diagnostics::open_url(&url);
        self.set_toast("Opened GitHub bug report — drag & drop the .zip archive.", ACCENT_BLUE);
    }

    fn render_logs(&mut self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Logs & Diagnostics").strong().color(TEXT_PRIMARY));
                ui.add_space(8.0);
                for (tab, label) in [
                    (LogView::Session, "Server / Client"),
                    (LogView::Game, "Game Log"),
                    (LogView::Crash, "Crash Log"),
                ] {
                    let selected = self.log_view == tab;
                    if ui.selectable_label(selected, RichText::new(label).strong()).clicked() {
                        self.log_view = tab;
                        if matches!(tab, LogView::Game | LogView::Crash) {
                            self.refresh_file_logs();
                        }
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("Report Bug")
                        .on_hover_text("Exports sanitized logs (.zip including crash & server logs) and opens a GitHub issue")
                        .clicked()
                    {
                        self.report_bug(ui.ctx());
                    }
                    let exp_btn = egui::Button::new(RichText::new("Export Logs").color(TEXT_PRIMARY))
                        .stroke(Stroke::new(1.0, ACCENT_BLUE))
                        .corner_radius(CornerRadius::same(6));
                    if ui
                        .add(exp_btn)
                        .on_hover_text("Bundles server.log, client.log, larp-coop.log, larp-coop-crash.log, and IPC status into a .zip")
                        .clicked()
                    {
                        self.export_logs(ui.ctx());
                    }
                    if ui.button("Copy Log").clicked() {
                        let text = match self.log_view {
                            LogView::Session => self.procs.logs_text(),
                            LogView::Game => self.game_log_cache.clone(),
                            LogView::Crash => self.crash_log_cache.clone(),
                        };
                        ui.ctx().copy_text(text);
                        self.set_toast("Copied log to clipboard.", ACCENT_BLUE);
                    }
                    match self.log_view {
                        LogView::Session => {
                            if ui.button("Clear").clicked() {
                                self.procs.clear_logs();
                            }
                        }
                        LogView::Game | LogView::Crash => {
                            if ui.button("Refresh").clicked() {
                                self.refresh_file_logs();
                            }
                        }
                    }
                });
            });

            ui.add_space(6.0);
            let content = match self.log_view {
                LogView::Session => {
                    let t = self.procs.logs_text();
                    if t.is_empty() {
                        format!("Idle. IPC v23 file: {}\nChoose a mode in the Play tab and click Start.\n", self.ipc.path().display())
                    } else {
                        t
                    }
                }
                LogView::Game => self.game_log_cache.clone(),
                LogView::Crash => self.crash_log_cache.clone(),
            };

            egui::Frame::new()
                .fill(BG_TERMINAL)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(Margin::same(8))
                .show(ui, |ui| {
                    let avail = if ui.available_height().is_finite() {
                        ui.available_height().max(220.0)
                    } else {
                        240.0
                    };
                    egui::ScrollArea::vertical()
                        .id_salt(("log_scroll", self.log_view as u8))
                        .stick_to_bottom(true)
                        .auto_shrink([false, false])
                        .max_height(avail)
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut content.as_str())
                                    .font(FontId::monospace(11.5))
                                    .text_color(TEXT_PRIMARY)
                                    .frame(egui::Frame::NONE)
                                    .desired_width(f32::INFINITY),
                            );
                        });
                });
        });
    }

    fn poll_bot_keyboard(&self, ctx: &egui::Context) {
        if !self.bot.is_running() || self.active_tab != MainTab::TestBot {
            self.bot.set_keyboard(BotKeyboardInput::default());
            return;
        }
        let bot_st = self.bot.status();
        let driving_bot_car = bot_st.in_vehicle && bot_st.vehicle_owned;
        let mut kb = self.dpad_input;
        if !ctx.egui_wants_keyboard_input() {
            ctx.input(|i| {
                if i.key_down(EguiKey::W) || i.key_down(EguiKey::ArrowUp) {
                    kb.forward = (kb.forward + 1.0).clamp(-1.0, 1.0);
                }
                if i.key_down(EguiKey::S) || i.key_down(EguiKey::ArrowDown) {
                    kb.forward = (kb.forward - 1.0).clamp(-1.0, 1.0);
                }
                if i.key_down(EguiKey::D) || i.key_down(EguiKey::ArrowRight) {
                    kb.strafe = (kb.strafe + 1.0).clamp(-1.0, 1.0);
                }
                if i.key_down(EguiKey::A) || i.key_down(EguiKey::ArrowLeft) {
                    kb.strafe = (kb.strafe - 1.0).clamp(-1.0, 1.0);
                }
                if i.key_down(EguiKey::Q) {
                    kb.turn = (kb.turn + 1.0).clamp(-1.0, 1.0);
                }
                if i.key_down(EguiKey::E) {
                    kb.turn = (kb.turn - 1.0).clamp(-1.0, 1.0);
                }
                kb.sprint |= i.modifiers.shift;
                if i.key_pressed(EguiKey::C) {
                    self.bot.send_action(BotAction::ToggleCrouch);
                }
                if driving_bot_car {
                    kb.handbrake |= i.key_down(EguiKey::Space);
                } else if i.key_pressed(EguiKey::Space) {
                    self.bot.send_action(BotAction::TriggerJump);
                }
                if i.key_pressed(EguiKey::P) {
                    self.bot.send_action(BotAction::TogglePause);
                }
                // Smart enter/exit, boat deck, weapons, attack & aim (same as the gamepad).
                if i.key_pressed(EguiKey::F) || i.key_pressed(EguiKey::Enter) {
                    self.bot.send_action(BotAction::SmartVehicle);
                }
                if i.key_pressed(EguiKey::G) {
                    self.bot.send_action(BotAction::ToggleDeck);
                }
                if i.key_pressed(EguiKey::Num1) {
                    self.bot.send_action(BotAction::SetWeapon(BotWeapon::Unarmed));
                }
                if i.key_pressed(EguiKey::Num2) {
                    self.bot.send_action(BotAction::SetWeapon(BotWeapon::Pistol));
                }
                if !driving_bot_car && i.key_pressed(EguiKey::J) {
                    self.bot.send_action(BotAction::Attack);
                }
                if !driving_bot_car && i.key_pressed(EguiKey::U) {
                    self.bot.send_action(BotAction::PunchForward);
                }
                if !driving_bot_car && i.key_pressed(EguiKey::V) {
                    self.bot.send_action(BotAction::TriggerClimb);
                }
                if !driving_bot_car && i.key_pressed(EguiKey::B) {
                    self.bot.send_action(BotAction::ToggleScenario);
                }
                kb.aim |= !driving_bot_car && i.key_down(EguiKey::K);
            });
        }
        self.bot.set_keyboard(kb);
    }

    fn send_world_override(
        &mut self,
        clock_hour: Option<u8>,
        clock_minute: Option<u8>,
        freeze_clock: Option<bool>,
        weather_hash: Option<u32>,
        label: impl Into<String>,
    ) {
        if self.ipc.status().client_live && self.ipc.status().server_connected {
            if self.ipc.submit_world_cmd(clock_hour, clock_minute, freeze_clock, weather_hash, None) {
                self.set_toast(label, ACCENT_GREEN);
            } else {
                self.set_toast("Could not open IPC mapping for world override.", ACCENT_RED);
            }
        } else {
            self.set_toast("Connect to a session first to change authoritative time or weather.", ACCENT_AMBER);
        }
    }

    fn send_sandbox_cmd(&mut self, cmd: u8, arg: u64, label: impl Into<String>) {
        if self.ipc.status().client_live && self.ipc.status().game_live {
            if self.ipc.submit_sandbox_cmd(cmd, arg) {
                self.set_toast(label, ACCENT_GREEN);
            } else {
                self.set_toast("Could not open IPC mapping for sandbox command.", ACCENT_RED);
            }
        } else {
            self.set_toast("Start the session and wait for the game DLL to attach first.", ACCENT_AMBER);
        }
    }

    fn render_world_trainer(&mut self, ui: &mut egui::Ui) {
        let st = self.ipc.status().clone();
        let can_world = st.client_live && st.server_connected;
        let can_sandbox = st.client_live && st.game_live;

        // Top status bar
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("World & Sandbox (Co-op Trainer)").strong().color(TEXT_PRIMARY));
            ui.label(RichText::new("· Press F7 in-game for overlay menu").small().color(ACCENT_BLUE));
            if can_world {
                let clock_txt = if st.world_valid {
                    format!("Server {:02}:{:02} · Weather {:#010x}", st.world_clock_hour, st.world_clock_min, st.world_weather_hash)
                } else {
                    "Server Synced".to_owned()
                };
                pill(ui, &clock_txt, ACCENT_GREEN);
            } else {
                pill(ui, "Connect Session for Server Sync", STATUS_GRAY);
            }
            if can_sandbox {
                pill(ui, "Game Attached", ACCENT_BLUE);
            } else {
                pill(ui, "Waiting for Game DLL", ACCENT_AMBER);
            }
        });
        ui.label(
            RichText::new("Safe built-in Co-op Trainer: authoritative time & weather sync to every player, spawned vehicles register as shared vehicles, zero conflicting hooks.")
                .small()
                .color(TEXT_MUTED),
        );
        ui.add_space(6.0);

        // 1. Authoritative Clock & Freeze
        egui::Frame::new()
            .fill(BG_TERMINAL)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.label(RichText::new("Authoritative Clock (All Players)").small().strong().color(ACCENT_BLUE));
                ui.add_space(4.0);
                ui.add_enabled_ui(can_world, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (lbl, h, m) in [
                            ("Dawn (06:30)", 6u8, 30u8),
                            ("Noon (12:30)", 12u8, 30u8),
                            ("Sunset (19:30)", 19u8, 30u8),
                            ("Night (00:00)", 0u8, 0u8),
                        ] {
                            if ui.button(lbl).clicked() {
                                self.trainer_hour = h;
                                self.send_world_override(Some(h), Some(m), None, None, format!("Server time set to {h:02}:{m:02}"));
                            }
                        }
                        ui.separator();
                        ui.add(egui::Slider::new(&mut self.trainer_hour, 0..=23).suffix(":00"));
                        if ui.button("Apply Hour").clicked() {
                            let h = self.trainer_hour;
                            self.send_world_override(Some(h), Some(0), None, None, format!("Server time set to {h:02}:00"));
                        }
                        ui.separator();
                        if ui.checkbox(&mut self.trainer_freeze_clock, "Freeze Time").changed() {
                            let frozen = self.trainer_freeze_clock;
                            self.send_world_override(
                                None,
                                None,
                                Some(frozen),
                                None,
                                if frozen { "Server clock frozen" } else { "Server clock resumed" },
                            );
                        }
                    });
                });
            });

        ui.add_space(6.0);

        // 2. Authoritative Weather
        egui::Frame::new()
            .fill(BG_TERMINAL)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.label(RichText::new("Authoritative Weather (All Players)").small().strong().color(ACCENT_BLUE));
                ui.add_space(4.0);
                ui.add_enabled_ui(can_world, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (label, key) in TRAINER_WEATHERS {
                            if ui.button(label).clicked() {
                                let hash = joaat(key);
                                self.send_world_override(None, None, None, Some(hash), format!("Server weather -> {label} ({hash:#010x})"));
                            }
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Custom Weather Hash (hex):").small().color(TEXT_MUTED));
                        ui.add(egui::TextEdit::singleline(&mut self.trainer_custom_weather).desired_width(120.0).hint_text("0x36a83d84"));
                        if ui.button("Apply Hash").clicked() {
                            if let Some(hash) = parse_hex_u32(&self.trainer_custom_weather) {
                                self.send_world_override(None, None, None, Some(hash), format!("Server weather -> {hash:#010x}"));
                            } else {
                                self.set_toast("Enter a valid non-zero 32-bit hex hash (e.g. 0x36a83d84).", ACCENT_AMBER);
                            }
                        }
                    });
                });
            });

        ui.add_space(6.0);

        // 3. Shared Vehicle Spawner (4.5 m Ahead)
        egui::Frame::new()
            .fill(BG_TERMINAL)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.label(RichText::new("Spawn Shared Vehicle (4.5 m Ahead · Synced to All Players)").small().strong().color(ACCENT_GREEN));
                ui.add_space(4.0);
                ui.add_enabled_ui(can_sandbox, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (label, kind, model) in TRAINER_VEHICLES {
                            let tip = if model == ipc_sandbox::MODEL_ANY_HELI {
                                "Discovers and cycles verified build 1.0.2.1 helicopter models from the live title registry; spawns 9.5 m ahead as a shared vehicle".to_string()
                            } else {
                                format!("Verified build 1.0.2.1 model {model:#x}; spawns ahead and registers as a shared vehicle")
                            };
                            if ui.button(format!("{label} ({kind})")).on_hover_text(tip).clicked() {
                                let toast = if model == ipc_sandbox::MODEL_ANY_HELI {
                                    "Spawning next verified shared helicopter ahead...".to_string()
                                } else {
                                    format!("Spawning shared {label} ({model:#x}) ahead...")
                                };
                                self.send_sandbox_cmd(ipc_sandbox::CMD_SPAWN_VEHICLE, model, toast);
                            }
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Custom 64-bit Model Hash:").small().color(TEXT_MUTED));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.trainer_custom_vehicle)
                                .desired_width(180.0)
                                .hint_text("0x3d45e1e69ec09232"),
                        );
                        if ui.button("Spawn Model").clicked() {
                            if let Some(model) = parse_hex_u64(&self.trainer_custom_vehicle) {
                                self.send_sandbox_cmd(
                                    ipc_sandbox::CMD_SPAWN_VEHICLE,
                                    model,
                                    format!("Spawning shared vehicle {model:#x} ahead..."),
                                );
                            } else {
                                self.set_toast("Enter a valid non-zero 64-bit hex model key.", ACCENT_AMBER);
                            }
                        }
                    });
                });
            });

        ui.add_space(6.0);

        // 4. Quick Player Utilities
        egui::Frame::new()
            .fill(BG_TERMINAL)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.label(RichText::new("Quick Sandbox Utilities").small().strong().color(ACCENT_AMBER));
                ui.add_space(4.0);
                ui.add_enabled_ui(can_sandbox, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let heal_btn = egui::Button::new(RichText::new("Heal & Clear Wanted").strong().color(Color32::BLACK))
                            .fill(ACCENT_GREEN)
                            .corner_radius(CornerRadius::same(5));
                        if ui
                            .add(heal_btn)
                            .on_hover_text("Restores full player health, repairs your current vehicle if seated, and clears local & party wanted stars")
                            .clicked()
                        {
                            self.send_sandbox_cmd(
                                ipc_sandbox::CMD_HEAL_CLEAR_WANTED,
                                0,
                                "Healed player, repaired vehicle, and cleared wanted stars",
                            );
                        }
                        let tp_btn = egui::Button::new(RichText::new("Teleport to Waypoint").strong().color(Color32::BLACK))
                            .fill(ACCENT_BLUE)
                            .corner_radius(CornerRadius::same(5));
                        if ui
                            .add(tp_btn)
                            .on_hover_text("Warps you (and your vehicle if driving) to the active map waypoint with ground-collision streaming")
                            .clicked()
                        {
                            self.send_sandbox_cmd(
                                ipc_sandbox::CMD_TELEPORT_WAYPOINT,
                                0,
                                "Teleporting to active map waypoint...",
                            );
                        }
                        let tp_mate_btn = egui::Button::new(RichText::new("TP to Teammate").strong().color(Color32::BLACK))
                            .fill(ACCENT_BLUE)
                            .corner_radius(CornerRadius::same(5));
                        if ui
                            .add(tp_mate_btn)
                            .on_hover_text("Warps beside your teammate (or directly into a free passenger seat if they are driving)")
                            .clicked()
                        {
                            self.send_sandbox_cmd(
                                ipc_sandbox::CMD_TELEPORT_TEAMMATE,
                                0,
                                "Teleporting to teammate...",
                            );
                        }
                        let resync_btn = egui::Button::new(RichText::new("Resync Co-op").strong().color(Color32::BLACK))
                            .fill(ACCENT_AMBER)
                            .corner_radius(CornerRadius::same(5));
                        if ui
                            .add(resync_btn)
                            .on_hover_text("Cleanly recreates remote stand-ins and proxy vehicles without disconnecting")
                            .clicked()
                        {
                            self.send_sandbox_cmd(
                                ipc_sandbox::CMD_RESYNC,
                                0,
                                "Resyncing co-op stand-ins and shared vehicles...",
                            );
                        }
                    });
                });
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(can_world, |ui| {
                        let ff_label = if st.friendly_fire { "Friendly Fire: ON" } else { "Friendly Fire: OFF" };
                        let ff_col = if st.friendly_fire { ACCENT_RED } else { ACCENT_GREEN };
                        let ff_btn = egui::Button::new(RichText::new(ff_label).strong().color(Color32::BLACK))
                            .fill(ff_col)
                            .corner_radius(CornerRadius::same(5));
                        if ui
                            .add(ff_btn)
                            .on_hover_text("Server-authoritative PvP toggle: OFF blocks accidental teammate damage")
                            .clicked()
                        {
                            let next = !st.friendly_fire;
                            if self.ipc.submit_world_cmd(None, None, None, None, Some(next)) {
                                self.set_toast(
                                    if next { "Friendly Fire -> ON (PvP enabled)" } else { "Friendly Fire -> OFF (no teammate damage)" },
                                    if next { ACCENT_AMBER } else { ACCENT_GREEN },
                                );
                            }
                        }
                    });
                    ui.add_enabled_ui(can_sandbox, |ui| {
                        let np_label = if st.nameplates_enabled { "3D Nameplates: ON" } else { "3D Nameplates: OFF" };
                        let np_btn = egui::Button::new(RichText::new(np_label).strong().color(Color32::BLACK))
                            .fill(if st.nameplates_enabled { ACCENT_GREEN } else { TEXT_MUTED })
                            .corner_radius(CornerRadius::same(5));
                        if ui
                            .add(np_btn)
                            .on_hover_text("Toggle floating 3D name & health bar above teammates in-game")
                            .clicked()
                        {
                            let next = !st.nameplates_enabled;
                            if self.ipc.set_nameplates_enabled(next) {
                                self.set_toast(
                                    if next { "3D Teammate Nameplates -> ON" } else { "3D Teammate Nameplates -> OFF" },
                                    ACCENT_BLUE,
                                );
                            }
                        }
                    });
                });
            });
    }

    fn send_activity_cmd(&mut self, action: u8, kind: u8, param: u16, label: &str) {
        let sent_ipc = self.ipc.status().client_live && self.ipc.submit_activity_cmd(action, kind, param);
        if !sent_ipc && self.bot.is_running() {
            self.bot.send_action(BotAction::ActivityCmd { action, kind, param });
            self.set_toast(format!("{label} (via Test Bot)"), ACCENT_BLUE);
        } else if sent_ipc {
            self.set_toast(label, ACCENT_GREEN);
        } else {
            self.set_toast("Connect a session first to control co-op activities.", ACCENT_AMBER);
        }
    }

    fn render_activity_scoreboard_banner(&mut self, ui: &mut egui::Ui, sb: &ActivityScoreboardView, can_cmd: bool) {
        egui::Frame::new()
            .fill(sb.badge_color.linear_multiply(0.11))
            .stroke(Stroke::new(1.5, sb.badge_color))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    egui::Frame::new()
                        .fill(sb.badge_color)
                        .corner_radius(CornerRadius::same(5))
                        .inner_margin(Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.label(RichText::new(sb.badge).small().strong().color(Color32::BLACK));
                        });

                    let header_title = if sb.detail.is_empty() || sb.detail.eq_ignore_ascii_case(sb.activity_name) {
                        sb.activity_name.to_owned()
                    } else {
                        format!("{}  ·  {}", sb.activity_name, sb.detail)
                    };
                    ui.label(RichText::new(header_title).strong().color(TEXT_PRIMARY));

                    ui.separator();
                    ui.label(
                        RichText::new(format!("Timer {}", sb.timer_mm_ss))
                            .monospace()
                            .strong()
                            .color(sb.badge_color),
                    );
                    ui.separator();
                    ui.label(
                        RichText::new(format!("Score {}", sb.score))
                            .monospace()
                            .strong()
                            .color(TEXT_PRIMARY),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let abort_btn = egui::Button::new(
                            RichText::new("Stop / Abort Activity")
                                .small()
                                .strong()
                                .color(if sb.can_abort && can_cmd { Color32::WHITE } else { TEXT_MUTED }),
                        )
                        .fill(if sb.can_abort && can_cmd { ACCENT_RED } else { BG_TERMINAL })
                        .stroke(Stroke::new(1.0, if sb.can_abort && can_cmd { ACCENT_RED } else { BORDER_SUBTLE }))
                        .corner_radius(CornerRadius::same(5));
                        if ui
                            .add_enabled(can_cmd && sb.can_abort, abort_btn)
                            .on_hover_text("Immediately cancels the current warmup or active co-op activity for the party")
                            .clicked()
                        {
                            self.send_activity_cmd(activity::ACTION_STOP, activity::KIND_NONE, 0, "Stopped co-op activity");
                        }
                    });
                });

                ui.add_space(5.0);
                let progress = (f32::from(sb.progress_pct) / 100.0).clamp(0.0, 1.0);
                let bar = egui::ProgressBar::new(progress)
                    .fill(sb.badge_color)
                    .text(format!("{}%", sb.progress_pct))
                    .desired_height(16.0);
                ui.add(bar);

                ui.add_space(4.0);
                ui.label(RichText::new(&sb.action_callout).strong().color(TEXT_PRIMARY));
            });
    }

    fn render_activities_card(&mut self, ui: &mut egui::Ui) {
        let st = self.ipc.status().clone();
        let client_connected = st.client_live && st.server_connected;
        let bot_st = self.bot.status();
        let bot_connected = bot_st.running && bot_st.connected;
        let can_cmd = client_connected || bot_connected;
        let scoreboard = build_activity_scoreboard(&st, &self.activity_memory);

        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Co-op Activities").strong().color(TEXT_PRIMARY));
                ui.label(
                    RichText::new("Shared party challenges synced across all players & in-game HUD")
                        .small()
                        .color(TEXT_MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if can_cmd {
                        pill(ui, "Party Ready", ACCENT_GREEN);
                    } else {
                        pill(ui, "Connect Session to Start", STATUS_GRAY);
                    }
                });
            });

            if let Some(sb) = &scoreboard {
                ui.add_space(6.0);
                self.render_activity_scoreboard_banner(ui, sb, can_cmd);
            }

            ui.add_space(6.0);
            for (idx, guide) in ACTIVITY_GUIDES.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(4.0);
                }
                let is_this_running = is_activity_abortable(st.activity_state) && st.activity_kind == guide.kind;
                egui::Frame::new()
                    .fill(BG_TERMINAL)
                    .stroke(Stroke::new(1.0, if is_this_running { ACCENT_BLUE } else { BORDER_SUBTLE }))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let btn = egui::Button::new(
                                RichText::new(guide.button_label)
                                    .strong()
                                    .color(if is_this_running { Color32::BLACK } else { TEXT_PRIMARY }),
                            )
                            .fill(if is_this_running { ACCENT_BLUE } else { BG_CARD })
                            .stroke(Stroke::new(1.0, ACCENT_BLUE))
                            .corner_radius(CornerRadius::same(5))
                            .min_size(Vec2::new(168.0, 28.0));
                            if ui.add_enabled(can_cmd, btn).on_hover_text(guide.description).clicked() {
                                self.send_activity_cmd(activity::ACTION_START, guide.kind, guide.param, guide.toast_label);
                            }
                            ui.add_space(6.0);
                            ui.vertical(|ui| {
                                ui.label(RichText::new(guide.title).small().strong().color(ACCENT_BLUE));
                                ui.label(RichText::new(guide.description).small().color(TEXT_MUTED));
                            });
                        });
                    });
            }
        });
    }

    fn render_activity_bar(&mut self, ui: &mut egui::Ui, client_connected: bool, bot_connected: bool) {
        let can_cmd = client_connected || bot_connected;
        let act_abortable = is_activity_abortable(self.ipc.status().activity_state);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Activities:").small().strong().color(TEXT_MUTED));
            for guide in &ACTIVITY_GUIDES {
                if ui
                    .add_enabled(can_cmd, egui::Button::new(guide.button_label))
                    .on_hover_text(guide.description)
                    .clicked()
                {
                    self.send_activity_cmd(activity::ACTION_START, guide.kind, guide.param, guide.toast_label);
                }
            }
            if ui
                .add_enabled(can_cmd && act_abortable, egui::Button::new("Stop / Abort Activity"))
                .on_hover_text("Immediately cancels the current warmup or active co-op activity")
                .clicked()
            {
                self.send_activity_cmd(activity::ACTION_STOP, activity::KIND_NONE, 0, "Stopped co-op activity");
            }
        });
    }

    fn render_test_bot(&mut self, ui: &mut egui::Ui) {
        let st = self.bot.status();
        self.dpad_input = BotKeyboardInput::default();
        self.bot_speed_slider = st.cruise_speed_ms;

        // Top control bar: Start/Stop + Exclusive Gamepad Target Toggle + Pop-out Compact View
        ui.horizontal_wrapped(|ui| {
            if st.running {
                let stop_btn = egui::Button::new(RichText::new("Stop Test Bot").strong().color(Color32::WHITE))
                    .fill(ACCENT_RED)
                    .corner_radius(CornerRadius::same(6));
                if ui.add(stop_btn).clicked() {
                    self.bot.stop();
                }
            } else {
                let start_btn = egui::Button::new(RichText::new("Start Test Bot").strong().color(Color32::BLACK))
                    .fill(ACCENT_GREEN)
                    .corner_radius(CornerRadius::same(6));
                if ui.add(start_btn).clicked() {
                    self.start_test_bot();
                }
            }

            // Prominent Exclusive 1-Gamepad Isolation toggle
            let is_bot_target = st.gamepad_target == GamepadTarget::Bot;
            let (gp_lbl, gp_fill, gp_txt) = if is_bot_target {
                ("Gamepad Target: Bot (Player Muted)", ACCENT_AMBER, Color32::BLACK)
            } else {
                ("Gamepad Target: Player", ACCENT_BLUE, Color32::BLACK)
            };
            let gp_btn = egui::Button::new(RichText::new(gp_lbl).strong().color(gp_txt))
                .fill(gp_fill)
                .corner_radius(CornerRadius::same(6));
            if ui
                .add_enabled(st.running, gp_btn)
                .on_hover_text("Exclusive 1-gamepad toggle: Hold Back/Select + press RB (or LB) on your gamepad anytime")
                .clicked()
            {
                self.bot.send_action(BotAction::SetGamepadTarget(st.gamepad_target.flipped()));
            }

            // Pop-out Compact View toggle
            let compact_lbl = if self.compact_bot_view { "Expand Full View" } else { "Pop-out Compact View" };
            if ui
                .selectable_label(self.compact_bot_view, RichText::new(compact_lbl).small().strong())
                .on_hover_text("Hide top navigation to turn the launcher into a compact remote-control strip beside larp.exe")
                .clicked()
            {
                self.compact_bot_view = !self.compact_bot_view;
                let target_size = if self.compact_bot_view { Vec2::new(620.0, 320.0) } else { Vec2::new(880.0, 720.0) };
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::InnerSize(target_size));
            }

            let badge = if !st.running {
                ("Offline".to_owned(), STATUS_GRAY)
            } else if st.connected {
                let rtt = st.rtt_ms.map_or_else(|| "-".into(), |r| format!("{r} ms"));
                (format!("#{} ({}) · RTT {rtt}", st.player_id, st.role.name()), ACCENT_GREEN)
            } else {
                ("Connecting...".to_owned(), ACCENT_AMBER)
            };
            pill(ui, &badge.0, badge.1);

            if st.in_vehicle {
                let vlbl = if st.vehicle_owned {
                    format!("Driving Car #{} (Bot)", st.vehicle_net_id)
                } else {
                    format!("Passenger Car #{} (You)", st.vehicle_net_id)
                };
                pill(ui, &vlbl, if st.vehicle_owned { ACCENT_BLUE } else { ACCENT_GREEN });
            }
            if st.on_deck {
                let deck_kind = if st.deck_is_boat { "Boat" } else { "Vehicle" };
                pill(ui, &format!("On {deck_kind} #{} Deck", st.deck_vehicle_net_id), ACCENT_GREEN);
                let step_off_btn = egui::Button::new(RichText::new("Step Off Deck").small().strong().color(Color32::BLACK))
                    .fill(ACCENT_AMBER)
                    .corner_radius(CornerRadius::same(5));
                if ui
                    .add(step_off_btn)
                    .on_hover_text("Exit Stand on My Boat Deck mode and return the bot to normal on-foot state")
                    .clicked()
                {
                    self.bot.send_action(BotAction::StepOffDeck);
                }
            }
            if st.auto_demo {
                pill(ui, "Auto-Demo", ACCENT_BLUE);
            }
            if st.downed {
                pill(ui, &format!("Downed · {} {}%", st.revive_state.name(), st.revive_pct), ACCENT_AMBER);
            }
            if st.paused {
                pill(ui, "Paused", ACCENT_AMBER);
            }
            if st.sim_open_world {
                let lbl = if st.sim_pop_hits > 0 {
                    format!("Sim World: 4c/8p · {} hit(s)", st.sim_pop_hits)
                } else {
                    "Sim World: 4c/8p (Owner)".to_owned()
                };
                pill(ui, &lbl, ACCENT_GREEN);
            }
        });

        // Compact visual telemetry HUD (speed km/h + compass arrow + coordinates + last event)
        ui.add_space(4.0);
        egui::Frame::new()
            .fill(BG_TERMINAL)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let kmh = st.speed_ms * 3.6;
                    let compass = bot::compass_label(st.heading_deg);
                    ui.label(
                        RichText::new(format!("{kmh:5.1} km/h  |  {compass} {:03.0}°", st.heading_deg))
                            .monospace()
                            .strong()
                            .color(if kmh > 0.5 { ACCENT_GREEN } else { TEXT_PRIMARY }),
                    );
                    if st.running {
                        ui.label(
                            RichText::new(format!(
                                " |  Bot [{:.1}, {:.1}, {:.1}]  |  Player: {}",
                                st.pos[0],
                                st.pos[1],
                                st.pos[2],
                                if st.real_player_seen {
                                    format!("#{} [{:.1}, {:.1}, {:.1}]", st.real_player_id, st.real_player_pos[0], st.real_player_pos[1], st.real_player_pos[2])
                                } else {
                                    "waiting...".into()
                                }
                            ))
                            .small()
                            .monospace()
                            .color(TEXT_MUTED),
                        );
                    }
                });
                ui.label(
                    RichText::new(format!("Hands: {}  |  {}", st.weapon.name(), st.last_event))
                        .small()
                        .color(TEXT_MUTED),
                );
            });
        render_bot_controls_cheat_sheet(ui, st.in_vehicle && st.vehicle_owned);

        ui.add_space(6.0);
        ui.add_enabled_ui(st.running && st.connected, |ui| {
            // On-screen clickable D-pad + quick movement/stance controls
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("D-Pad:").small().strong().color(TEXT_MUTED));
                let hold_btn = |ui: &mut egui::Ui, label: &str| {
                    ui.add(egui::Button::new(RichText::new(label).strong()).min_size(Vec2::new(28.0, 24.0)))
                        .is_pointer_button_down_on()
                };
                if hold_btn(ui, "↑") {
                    self.dpad_input.forward = 1.0;
                }
                if hold_btn(ui, "↓") {
                    self.dpad_input.forward = -1.0;
                }
                if hold_btn(ui, "←") {
                    self.dpad_input.strafe = -1.0;
                }
                if hold_btn(ui, "→") {
                    self.dpad_input.strafe = 1.0;
                }
                if hold_btn(ui, "↺") {
                    self.dpad_input.turn = 1.0;
                }
                if hold_btn(ui, "↻") {
                    self.dpad_input.turn = -1.0;
                }
                ui.separator();
                if ui.button("Teleport Beside Me").clicked() {
                    self.bot.send_action(BotAction::TeleportBeside);
                }
                if ui
                    .add_enabled(!st.in_vehicle && !st.on_deck, egui::Button::new("Copy My Facing"))
                    .on_hover_text("Places the Bot 1.5 m beside you looking in the exact same direction so you can stand before a real fence/wall and press Climb Fence (V)")
                    .clicked()
                {
                    self.bot.send_action(BotAction::PlaceBesideCopyFacing);
                }
                if ui.selectable_label(st.following, "Follow Me").clicked() {
                    self.bot.send_action(BotAction::SetFollow(!st.following));
                }
                if ui.selectable_label(st.crouching, "Crouch").clicked() {
                    self.bot.send_action(BotAction::ToggleCrouch);
                }
                if ui.button("Jump").clicked() {
                    self.bot.send_action(BotAction::TriggerJump);
                }
                if ui
                    .add_enabled(!st.in_vehicle && !st.on_deck, egui::Button::new(if st.climbing { "Climbing..." } else { "Climb Fence" }))
                    .on_hover_text("Walk the Bot up to a fence, low wall, or ledge facing it, then click (or press V) to pulse pflag::CLIMBING and vault over")
                    .clicked()
                {
                    self.bot.send_action(BotAction::TriggerClimb);
                }
                if ui
                    .add_enabled(!st.in_vehicle && !st.on_deck, egui::Button::new(if st.smoking { "Stop Smoking" } else { "Smoke (Scenario)" }).selected(st.smoking))
                    .on_hover_text("Toggles pflag::SCENARIO with world_human_smoking (0xe6b77638); click again, press B, or move to play the normal scenario exit")
                    .clicked()
                {
                    self.bot.send_action(BotAction::ToggleScenario);
                }
                if ui.selectable_label(st.auto_demo, "Auto-Demo").on_hover_text("Hands-free loop: walk -> jump -> crouch -> spawn car -> drive loop").clicked() {
                    self.bot.send_action(BotAction::SetAutoDemo(!st.auto_demo));
                }
                if ui.selectable_label(st.paused, "Pause").clicked() {
                    self.bot.send_action(BotAction::TogglePause);
                }
                if ui.button("Waypoint").clicked() {
                    self.bot.send_action(BotAction::PlaceWaypoint);
                }
            });

            // Phase 2 Shared Vehicles + Boat Deck + 1-click presets + cruise speed slider
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Vehicles:").small().strong().color(TEXT_MUTED));
                let pickup_btn = egui::Button::new(RichText::new("Drive to Me").strong().color(Color32::BLACK))
                    .fill(ACCENT_GREEN)
                    .corner_radius(CornerRadius::same(5));
                if ui
                    .add(pickup_btn)
                    .on_hover_text("Spawns/drives a shared car smoothly to 4 m beside you and stops with handbrake")
                    .clicked()
                {
                    self.bot.send_action(BotAction::DriveToMe);
                }
                let can_ride = st.real_player_in_vehicle && st.real_player_vehicle_net_id != 0 && st.vehicle_net_id != st.real_player_vehicle_net_id;
                if ui
                    .add_enabled(can_ride, egui::Button::new("Ride With Me (Passenger)"))
                    .on_hover_text("Seats the bot immediately into the front passenger seat of the vehicle you are driving")
                    .clicked()
                {
                    self.bot.send_action(BotAction::RideWithMe);
                }
                let deck_btn = egui::Button::new(
                    RichText::new("Stand on My Boat Deck")
                        .strong()
                        .color(if st.on_deck { Color32::BLACK } else { TEXT_PRIMARY }),
                )
                .fill(if st.on_deck { ACCENT_GREEN } else { BG_CARD })
                .stroke(Stroke::new(1.0, if st.on_deck { ACCENT_GREEN } else { ACCENT_BLUE }))
                .corner_radius(CornerRadius::same(5));
                if ui
                    .add(deck_btn)
                    .on_hover_text(
                        "Places the bot on foot atop your shared boat/vehicle deck (pflag::ON_DECK, local offset [0.0, -2.2, 1.15]); use WASD/D-Pad to micro-walk on deck",
                    )
                    .clicked()
                {
                    self.bot.send_action(BotAction::StandOnBoatDeck);
                }
                if st.on_deck && ui.button("Step Off Deck").on_hover_text("Step off the shared boat/vehicle deck").clicked() {
                    self.bot.send_action(BotAction::StepOffDeck);
                }
                if ui
                    .button(if st.in_vehicle { "Exit Vehicle (Y/F)" } else { "Enter Nearby Vehicle (Y/F)" })
                    .on_hover_text(
                        "Adopts & boards any nearby street/world vehicle or shared vehicle within 15 m (driver if free, passenger if you drive it; spawns one only if none is nearby)",
                    )
                    .clicked()
                {
                    self.bot.send_action(BotAction::SmartVehicle);
                }
                if ui.add_enabled(!st.in_vehicle, egui::Button::new("Spawn Car")).clicked() {
                    self.bot.send_action(BotAction::SpawnVehicle);
                }
                let is_straight = st.drive_mode == DriveMode::CruiseStraight;
                if ui
                    .add_enabled(st.in_vehicle && st.vehicle_owned, egui::Button::new(if is_straight { "Stop Straight" } else { "Cruise Straight" }))
                    .clicked()
                {
                    self.bot.send_action(BotAction::SetCruiseStraight(!is_straight));
                }
                let is_circle = st.drive_mode == DriveMode::Circle;
                if ui
                    .add_enabled(st.in_vehicle && st.vehicle_owned, egui::Button::new(if is_circle { "Stop Circle" } else { "Drive Circle" }))
                    .clicked()
                {
                    self.bot.send_action(BotAction::SetDriveCircle(!is_circle));
                }
                if ui.add_enabled(st.in_vehicle, egui::Button::new("Exit Car")).clicked() {
                    self.bot.send_action(BotAction::ExitVehicle);
                }
                if ui.add_enabled(st.in_vehicle, egui::Button::new("Despawn Car")).clicked() {
                    self.bot.send_action(BotAction::DespawnVehicle);
                }
                ui.add_space(4.0);
                ui.label(RichText::new(format!("Speed {:.0} m/s ({:.0} km/h)", self.bot_speed_slider, self.bot_speed_slider * 3.6)).small().color(TEXT_MUTED));
                if ui
                    .add(egui::Slider::new(&mut self.bot_speed_slider, 5.0..=25.0).show_value(false))
                    .changed()
                {
                    self.bot.send_action(BotAction::SetCruiseSpeed(self.bot_speed_slider));
                }
            });

            // Phase 3 Combat, Revive & Wanted
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Combat/Party:").small().strong().color(TEXT_MUTED));
                if ui.button("Punch Me (10)").clicked() {
                    self.bot.send_action(BotAction::PunchPlayer);
                }
                if ui
                    .add_enabled(!st.in_vehicle && !st.on_deck, egui::Button::new("Punch Prop / Air"))
                    .on_hover_text("Swings pflag::MELEE straight ahead (shortcut: U) so the stand-in punches a world prop (e.g. punching bag), NPC, or air without hitting you")
                    .clicked()
                {
                    self.bot.send_action(BotAction::PunchForward);
                }
                if ui.button("Shoot Me (15)").clicked() {
                    self.bot.send_action(BotAction::ShootPlayer);
                }
                if ui.button("Explosion Near").clicked() {
                    self.bot.send_action(BotAction::ExplosionNear);
                }
                if ui.button(if st.downed { "Stand Up" } else { "Down Bot (Revive)" }).clicked() {
                    self.bot.send_action(BotAction::SetDowned(!st.downed));
                }
                if ui.button("Wanted +1★").clicked() {
                    self.bot.send_action(BotAction::SetWanted(st.wanted_level.saturating_add(1).min(6)));
                }
                if ui.button("Clear Wanted").clicked() {
                    self.bot.send_action(BotAction::SetWanted(0));
                }
            });

            // Phase 4: Simulated Open-World Bubble + Co-op Activities
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Open World:").small().strong().color(TEXT_MUTED));
                let (sim_lbl, sim_fill, sim_txt) = if st.sim_open_world {
                    ("Simulate Open World: ON", ACCENT_GREEN, Color32::BLACK)
                } else {
                    ("Simulate Open World", BG_CARD, TEXT_PRIMARY)
                };
                let sim_btn = egui::Button::new(RichText::new(sim_lbl).strong().color(sim_txt))
                    .fill(sim_fill)
                    .stroke(Stroke::new(1.0, if st.sim_open_world { ACCENT_GREEN } else { ACCENT_BLUE }))
                    .corner_radius(CornerRadius::same(5));
                if ui
                    .add(sim_btn)
                    .on_hover_text("Bot claims Zone Owner and streams 3 moving street cars, 1 siren police cruiser, 4 seated drivers & 4 patrolling NPCs around you for 1-window Phase 4 testing")
                    .clicked()
                {
                    self.bot.send_action(BotAction::SetSimulateOpenWorld(!st.sim_open_world));
                }
                if st.sim_open_world {
                    ui.label(
                        RichText::new(format!("Streaming 4 cars + 8 NPCs · {} impact hit(s) received", st.sim_pop_hits))
                            .small()
                            .color(ACCENT_GREEN),
                    );
                }
            });
            ui.add_space(3.0);
            let ipc_st = self.ipc.status().clone();
            let client_ok = ipc_st.client_live && ipc_st.server_connected;
            if self.compact_bot_view
                && let Some(sb) = build_activity_scoreboard(&ipc_st, &self.activity_memory)
            {
                self.render_activity_scoreboard_banner(ui, &sb, client_ok || (st.running && st.connected));
                ui.add_space(3.0);
            }
            self.render_activity_bar(ui, client_ok, st.running && st.connected);

            // Record & Replay + Simulated Latency + Gamepad Device
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Replay:").small().strong().color(TEXT_MUTED));
                if st.recording {
                    if ui.button(format!("Stop & Save ({}f)", st.recorded_frames)).clicked() {
                        self.bot.send_action(BotAction::StopRecording);
                    }
                } else if ui.button("Record My Run").clicked() {
                    self.bot.send_action(BotAction::StartRecording);
                }
                if st.replaying {
                    if ui.button(format!("Stop Replay ({}/{})", st.replay_progress.0, st.replay_progress.1)).clicked() {
                        self.bot.send_action(BotAction::StopReplay);
                    }
                } else if ui.add_enabled(st.recorded_frames > 0, egui::Button::new(format!("Replay Loop ({}f)", st.recorded_frames))).clicked() {
                    self.bot.send_action(BotAction::StartReplay);
                }

                ui.add_space(8.0);
                ui.label(RichText::new("Sim Ping:").small().strong().color(TEXT_MUTED));
                for ms in [0u16, 65, 135] {
                    if ui.selectable_label(st.sim_latency_ms == ms, format!("{ms} ms")).clicked() {
                        self.bot.send_action(BotAction::SetSimLatencyMs(ms));
                    }
                }

                #[cfg(target_os = "linux")]
                {
                    ui.add_space(8.0);
                    ui.label(RichText::new("Pad:").small().strong().color(TEXT_MUTED));
                    let cur_lbl = match st.gamepad_index {
                        None => "Off".to_owned(),
                        Some(i) => format!("js{i}{}", if st.gamepad_connected { " ✓" } else { "…" }),
                    };
                    egui::ComboBox::from_id_salt("bot_gamepad_sel")
                        .selected_text(cur_lbl)
                        .width(72.0)
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(st.gamepad_index.is_none(), "Off").clicked() {
                                self.bot.send_action(BotAction::SelectGamepad(None));
                            }
                            for idx in 0..4u8 {
                                if ui.selectable_label(st.gamepad_index == Some(idx), format!("/dev/input/js{idx}")).clicked() {
                                    self.bot.send_action(BotAction::SelectGamepad(Some(idx)));
                                }
                            }
                        });
                }
            });
        });
    }
}

impl eframe::App for LauncherApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let running = self.procs.is_running();
        if self.last_ipc_poll.elapsed() >= Duration::from_millis(200) {
            let client_running = self.procs.has_label("client");
            let server_running = self.procs.has_label("server");
            self.ipc.poll(client_running, server_running, self.procs.last_error());
            self.activity_memory.observe(self.ipc.status());
            self.last_ipc_poll = Instant::now();
        }
        if matches!(self.log_view, LogView::Game | LogView::Crash) && self.last_file_log_poll.elapsed() >= Duration::from_secs(1) {
            self.refresh_file_logs();
        }
        if self.cfg.auto_restore_save
            && self.has_synced_solo_backup()
            && self.last_save_restore_poll.elapsed() >= Duration::from_millis(1_500)
        {
            self.last_save_restore_poll = Instant::now();
            let larp_running = updater::is_larp_running(self.ipc.status().game_live);
            let now_ms = self.started_at.elapsed().as_millis() as u64;
            match self.save_restore.step(true, true, larp_running, now_ms) {
                AutoRestoreAction::RestoreNow => {
                    self.try_auto_restore_solo_save("larp closed", false);
                }
                AutoRestoreAction::WaitingForGameExit => {
                    self.save_sync_note = Some(("Waiting for larp to close before auto-restoring your solo save...".into(), ACCENT_AMBER));
                }
                AutoRestoreAction::None => {}
            }
        }
        self.save_if_dirty(false);
        if !self.restarting && matches!(self.updater.state(), UpdateState::Restarting { .. }) {
            self.restarting = true;
            self.save_if_dirty(true);
            self.bot.stop();
            self.procs.stop_all();
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        let repaint_ms = if self.bot.is_running() && self.active_tab == MainTab::TestBot { 33 } else { 250 };
        ui.ctx().request_repaint_after(Duration::from_millis(repaint_ms));

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG_WINDOW).inner_margin(Margin::same(if self.compact_bot_view { 8 } else { 14 })))
            .show(ui, |ui| {
                if self.compact_bot_view && self.active_tab == MainTab::TestBot {
                    card_frame().show(ui, |ui| {
                        self.render_test_bot(ui);
                    });
                } else {
                    self.render_header(ui);
                    ui.add_space(10.0);
                    egui::ScrollArea::vertical()
                        .id_salt(("launcher_tab_scroll", self.active_tab as u8))
                        .auto_shrink([false, false])
                        .show(ui, |ui| match self.active_tab {
                            MainTab::Play => {
                                self.render_actions(ui, running);
                                ui.add_space(10.0);
                                self.render_mode_and_session(ui, running);
                                ui.add_space(10.0);
                                self.render_play_readiness(ui);
                            }
                            MainTab::World => {
                                self.render_activities_card(ui);
                                ui.add_space(10.0);
                                card_frame().show(ui, |ui| {
                                    self.render_world_trainer(ui);
                                });
                            }
                            MainTab::TestBot => {
                                card_frame().show(ui, |ui| {
                                    self.render_test_bot(ui);
                                });
                            }
                            MainTab::SettingsLogs => {
                                self.render_mod_card(ui);
                                if self.cfg.mode != Mode::DedicatedServer {
                                    ui.add_space(10.0);
                                }
                                self.render_advanced(ui, running);
                                ui.add_space(10.0);
                                self.render_logs(ui);
                            }
                        });
                }
            });
        self.poll_bot_keyboard(ui.ctx());
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_if_dirty(true);
        self.bot.stop();
        bot::clear_ipc_input_mute(self.ipc.path());
        self.procs.stop_all();
        if self.cfg.auto_restore_save && self.has_synced_solo_backup() {
            let larp_running = updater::is_larp_running(self.ipc.status().game_live);
            self.try_auto_restore_solo_save("launcher closed", larp_running);
        }
    }
}

fn apply_dark_theme(ctx: &egui::Context) {
    ctx.style_mut_of(egui::Theme::Dark, |style| {
        style.spacing.item_spacing = Vec2::new(8.0, 6.0);
        style.spacing.button_padding = Vec2::new(10.0, 5.0);
    });

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_WINDOW;
    visuals.window_fill = BG_CARD;
    visuals.extreme_bg_color = BG_TERMINAL;
    visuals.faint_bg_color = Color32::from_rgb(17, 22, 31);
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_fill = BG_SURFACE;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(38, 48, 69);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_BLUE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
    visuals.widgets.active.bg_fill = Color32::from_rgb(48, 61, 88);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);
    visuals.selection.bg_fill = ACCENT_BLUE.linear_multiply(0.32);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_BLUE);
    ctx.set_visuals(visuals);
}

fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(14, 12))
}

fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.linear_multiply(0.15))
        .stroke(Stroke::new(1.0, color.linear_multiply(0.75)))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).small().strong().color(color));
        });
}

/// One cheat-sheet row: what it does, the gamepad button, the keyboard key.
const BOT_FOOT_CONTROLS: [(&str, &str, &str); 10] = [
    ("Move / turn", "Left stick / Right stick X", "W A S D / Q E"),
    ("Sprint", "LB (hold)", "Shift"),
    ("Jump · Crouch", "A · B", "Space · C"),
    ("Climb fence · Smoke · Punch prop/air", "UI buttons", "V · B · U"),
    ("Punch (fists) · Shoot (pistol)", "RT or X", "J"),
    ("Aim pistol (locks onto you in front)", "LT (hold)", "K (hold)"),
    ("Fists <-> Pistol", "D-pad left/right or RB", "1 / 2"),
    ("Enter nearest street/shared vehicle / exit", "Y (tap)", "F or Enter"),
    ("Stand on / step off boat deck", "Y (hold 0.4 s)", "G"),
    ("Camera pitch", "Right stick Y", "-"),
];
const BOT_DRIVE_CONTROLS: [(&str, &str, &str); 6] = [
    ("Throttle · Brake/Reverse", "RT · LT", "W · S"),
    ("Steer", "Left stick", "A / D"),
    ("Handbrake / drift", "RB", "Space"),
    ("Boost", "LB", "Shift"),
    ("Look around the car", "Right stick", "-"),
    ("Exit (car stays parked & shared)", "Y (tap)", "F or Enter"),
];

/// Compact gamepad & keyboard cheat-sheet for controlling the Test Bot.
fn render_bot_controls_cheat_sheet(ui: &mut egui::Ui, driving: bool) {
    egui::CollapsingHeader::new(RichText::new("Bot Controls (gamepad & keyboard)").small().strong().color(TEXT_MUTED))
        .id_salt("bot_controls_cheat_sheet")
        .default_open(false)
        .show(ui, |ui| {
            ui.label(
                RichText::new("Take the Bot: hold Back/Select + press RB (gamepad) or click 'Gamepad Target'. Keyboard works while this tab has focus.")
                    .small()
                    .color(TEXT_MUTED),
            );
            let (title, rows): (&str, &[(&str, &str, &str)]) = if driving {
                ("Driving", &BOT_DRIVE_CONTROLS)
            } else {
                ("On foot", &BOT_FOOT_CONTROLS)
            };
            egui::Grid::new("bot_controls_grid").num_columns(3).spacing([14.0, 2.0]).striped(true).show(ui, |ui| {
                ui.label(RichText::new(title).small().strong().color(ACCENT_BLUE));
                ui.label(RichText::new("Gamepad").small().strong().color(TEXT_MUTED));
                ui.label(RichText::new("Keyboard").small().strong().color(TEXT_MUTED));
                ui.end_row();
                for (what, pad, key) in rows {
                    ui.label(RichText::new(*what).small().color(TEXT_PRIMARY));
                    ui.label(RichText::new(*pad).small().monospace().color(ACCENT_GREEN));
                    ui.label(RichText::new(*key).small().monospace().color(ACCENT_AMBER));
                    ui.end_row();
                }
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc_watch::LiveStatus;

    #[test]
    fn activity_scoreboard_and_guides_cover_all_phases_and_objectives() {
        assert_eq!(format_activity_mm_ss(0), "00:00");
        assert_eq!(format_activity_mm_ss(95), "01:35");
        assert_eq!(ACTIVITY_GUIDES.len(), 3);
        assert!(ACTIVITY_GUIDES[0].description.contains("evade police line-of-sight"));
        assert!(ACTIVITY_GUIDES[1].description.contains("glowing 3D street beacon"));
        assert!(ACTIVITY_GUIDES[2].description.contains("tactical defense zone"));

        let mut st = LiveStatus::default();
        let mut mem = ActivityFinishMemory::default();
        assert!(build_activity_scoreboard(&st, &mem).is_none());

        // Countdown warmup (state = 2) -> WARMUP badge + abortable.
        st.activity_state = 2;
        st.activity_kind = activity::KIND_WANTED_ESCAPE;
        st.activity_timer_sec = 5;
        mem.observe(&st);
        let sb_warm = build_activity_scoreboard(&st, &mem).unwrap();
        assert_eq!(sb_warm.badge, "WARMUP");
        assert_eq!(sb_warm.activity_name, "Wanted Escape");
        assert_eq!(sb_warm.timer_mm_ss, "00:05");
        assert!(sb_warm.can_abort);

        // Active checkpoint run (state = 3) -> ACTIVE badge + MM:SS + progress + action callout.
        st.activity_state = 3;
        st.activity_kind = activity::KIND_CHECKPOINT_RUN;
        st.activity_progress_pct = 66;
        st.activity_timer_sec = 125;
        st.activity_score = 450;
        st.activity_label = "Checkpoint 2/3".into();
        mem.observe(&st);
        let sb_act = build_activity_scoreboard(&st, &mem).unwrap();
        assert_eq!(sb_act.badge, "ACTIVE");
        assert_eq!(sb_act.timer_mm_ss, "02:05");
        assert_eq!(sb_act.progress_pct, 66);
        assert_eq!(sb_act.score, 450);
        assert!(sb_act.can_abort);
        assert!(sb_act.action_callout.contains("What to do right now in-game:"));

        // Victory (state = 4) -> VICTORY! badge, retained through Cooldown (state = 6).
        st.activity_state = 4;
        st.activity_progress_pct = 100;
        st.activity_score = 900;
        mem.observe(&st);
        let sb_win = build_activity_scoreboard(&st, &mem).unwrap();
        assert_eq!(sb_win.badge, "VICTORY!");
        assert!(!sb_win.can_abort);

        st.activity_state = 6;
        st.activity_kind = activity::KIND_NONE;
        st.activity_score = 0;
        st.activity_timer_sec = 8;
        mem.observe(&st);
        let sb_cool = build_activity_scoreboard(&st, &mem).unwrap();
        assert_eq!(sb_cool.badge, "VICTORY!");
        assert_eq!(sb_cool.activity_name, "Checkpoint Run");
        assert_eq!(sb_cool.score, 900);
        assert_eq!(sb_cool.timer_mm_ss, "00:08");

        // Failed (state = 5) -> FAILED badge.
        st.activity_state = 5;
        st.activity_kind = activity::KIND_HOLDOUT;
        st.activity_progress_pct = 42;
        mem.observe(&st);
        let sb_fail = build_activity_scoreboard(&st, &mem).unwrap();
        assert_eq!(sb_fail.badge, "FAILED");
        assert_eq!(sb_fail.activity_name, "Co-op Holdout");
    }

    #[test]
    fn trainer_hex_parsers_and_presets_are_valid() {
        assert_eq!(parse_hex_u32("0x36a83d84"), Some(0x36a8_3d84));
        assert_eq!(parse_hex_u32("36a83d84"), Some(0x36a8_3d84));
        assert_eq!(parse_hex_u32("0x0"), None);
        assert_eq!(parse_hex_u32("xyz"), None);
        assert_eq!(parse_hex_u64("0x3d45e1e69ec09232"), Some(0x3d45_e1e6_9ec0_9232));
        assert_eq!(parse_hex_u64("0"), None);
        assert!(TRAINER_VEHICLES.iter().all(|(_, _, m)| *m != 0));
    }

    #[test]
    fn auto_save_restore_watch_handles_launch_exit_stop_and_manual_sync() {
        let mut w = AutoSaveRestoreWatch::default();
        // 1. Manual "Sync Host Save Now" before launching larp MUST NOT restore prematurely.
        w.on_host_save_synced();
        assert_eq!(w.step(true, true, false, 1_000), AutoRestoreAction::None);
        assert_eq!(w.step(true, true, false, 10_000), AutoRestoreAction::None);

        // 2. Game starts, runs, and exits -> waits 1.5 s settle window, then restores.
        assert_eq!(w.step(true, true, true, 12_000), AutoRestoreAction::None);
        assert_eq!(w.step(true, true, false, 20_000), AutoRestoreAction::None);
        assert_eq!(w.step(true, true, false, 21_000), AutoRestoreAction::None);
        assert_eq!(w.step(true, true, false, 21_500), AutoRestoreAction::RestoreNow);

        // 3. Clicking Stop while larp is still running waits safely, then restores after exit + settle.
        w.on_host_save_synced();
        assert_eq!(w.step(true, true, true, 30_000), AutoRestoreAction::None);
        w.on_session_stopped();
        assert_eq!(w.step(true, true, true, 31_000), AutoRestoreAction::WaitingForGameExit);
        assert_eq!(w.step(true, true, false, 32_000), AutoRestoreAction::None);
        assert_eq!(w.step(true, true, false, 33_500), AutoRestoreAction::RestoreNow);

        // 4. Clicking Stop when larp was never running restores immediately.
        w.on_host_save_synced();
        w.on_session_stopped();
        assert_eq!(w.step(true, true, false, 40_000), AutoRestoreAction::RestoreNow);

        // 5. Disabled toggle or absent backup never restores.
        assert_eq!(w.step(false, true, false, 50_000), AutoRestoreAction::None);
        assert_eq!(w.step(true, false, false, 50_000), AutoRestoreAction::None);
    }
}
