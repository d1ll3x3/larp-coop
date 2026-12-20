//! Cross-platform desktop launcher GUI for `larp-coop` v2 (Client–Server
//! architecture, Linux Wayland/X11 + Windows x64).
//!
//! Supports three modes:
//! - **Host Server + Play**: starts local `coop-server` + local `coop-client`
//!   in 1 click and supports direct IPv4, LAN and Tailscale invitations.
//! - **Connect to Server**: connects `coop-client` to any `coop-server`.
//! - **Dedicated Server Only**: runs `coop-server` headless without launching a client.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bot;
mod config;
mod diagnostics;
mod ipc_watch;
mod mod_files;
mod net;
mod ports;
mod process;
mod theme;
mod updater;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use coop_ipc::{AttachState, sandbox as ipc_sandbox};
use coop_proto::{PRIMARY_MODEL_KEY, SECONDARY_MODEL_KEY, activity, joaat, parse_model_key};
use eframe::egui::{self, Color32, CornerRadius, FontId, Key as EguiKey, Margin, RichText, Stroke, Vec2};

use crate::bot::{BotAction, BotController, BotKeyboardInput, BotWeapon, DriveMode, GamepadTarget};
use crate::config::{FavoriteCharacter, FeatureToggles, LauncherConfig, Mode, POP_PROFILES, Role, WEATHER_PRESETS, pop_profile_label};
use crate::ipc_watch::{IpcMonitor, OverallStatus};
use crate::mod_files::DllStatus;
use crate::net::HostAddresses;
use crate::process::{ProcessManager, SpawnSpec};
use crate::theme::{
    ACCENT_AMBER, ACCENT_BLUE, ACCENT_GREEN, ACCENT_RED, ACCENT_VIOLET, BG_APP, BG_SIDEBAR, BG_SUBCARD, BG_SURFACE, BG_TERMINAL,
    BG_TOPBAR, BORDER_HAIRLINE, BORDER_SUBTLE, Icon, STATUS_GRAY, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};
use crate::updater::{ReleaseInfo, UpdateState, Updater};

const WINDOW_DEFAULT_SIZE: [f32; 2] = [1160.0, 830.0];
const WINDOW_MIN_SIZE: [f32; 2] = [720.0, 520.0];
const WINDOW_COMPACT_BOT_SIZE: [f32; 2] = [660.0, 360.0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainTab {
    Play,
    Characters,
    World,
    TestBot,
    Settings,
    Logs,
}

impl MainTab {
    fn title(self) -> &'static str {
        match self {
            MainTab::Play => "Play",
            MainTab::Characters => "Characters",
            MainTab::World => "World & Activities",
            MainTab::TestBot => "Test Bot",
            MainTab::Settings => "Settings",
            MainTab::Logs => "Logs & Diagnostics",
        }
    }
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

/// Resolves a human-friendly display label, initials, and accent color for any 64-bit model key.
fn describe_character_key(model_key: u64, favorites: &[FavoriteCharacter]) -> (String, String, Color32) {
    if model_key == 0 {
        return ("Waiting for game...".into(), "--".into(), STATUS_GRAY);
    }
    if model_key == PRIMARY_MODEL_KEY {
        return ("Primary Protagonist".into(), "P1".into(), ACCENT_BLUE);
    }
    if model_key == SECONDARY_MODEL_KEY {
        return ("Secondary Protagonist".into(), "P2".into(), ACCENT_GREEN);
    }
    if let Some(fav) = favorites.iter().find(|f| f.model_key == model_key) {
        return (fav.name.clone(), initials_of(&fav.name), ACCENT_VIOLET);
    }
    (format!("Custom ({model_key:#010x})"), "CU".into(), ACCENT_VIOLET)
}

fn initials_of(name: &str) -> String {
    let mut out = String::new();
    for word in name.split_whitespace().take(2) {
        if let Some(ch) = word.chars().next() {
            out.push(ch.to_ascii_uppercase());
        }
    }
    if out.is_empty() {
        "CH".into()
    } else if out.len() == 1 {
        name.chars().take(2).collect::<String>().to_ascii_uppercase()
    } else {
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PedSex {
    Male,
    Female,
    Unknown,
}

impl PedSex {
    fn tag(self) -> &'static str {
        match self {
            PedSex::Male => "M",
            PedSex::Female => "F",
            PedSex::Unknown => "-",
        }
    }

    fn color(self) -> Color32 {
        match self {
            PedSex::Male => ACCENT_BLUE,
            PedSex::Female => ACCENT_VIOLET,
            PedSex::Unknown => STATUS_GRAY,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PedFilter {
    All,
    Male,
    Female,
    Favorites,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PedCatalogEntry {
    /// 1-based catalog index (`1..=total`).
    index: usize,
    model_key: u64,
    sex: PedSex,
}

/// Parses the sidecar `larp-coop-peds.txt` exported by `larp_coop.dll`.
fn parse_ped_catalog(raw: &str) -> Vec<PedCatalogEntry> {
    let mut entries = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hex_tok) = parts.next() else { continue };
        let hex = hex_tok.strip_prefix("0x").or_else(|| hex_tok.strip_prefix("0X")).unwrap_or(hex_tok);
        let Ok(model_key) = u64::from_str_radix(hex, 16) else { continue };
        if model_key == 0 {
            continue;
        }
        let sex = match parts.next() {
            Some("M" | "m") => PedSex::Male,
            Some("F" | "f") => PedSex::Female,
            _ => PedSex::Unknown,
        };
        entries.push(PedCatalogEntry { index: entries.len() + 1, model_key, sex });
    }
    entries
}

/// Filters `catalog` by sex/favorites pill and search query (`#42`, `42`, favorite name, or hex).
fn filter_ped_catalog(
    catalog: &[PedCatalogEntry],
    favorites: &[FavoriteCharacter],
    filter: PedFilter,
    query: &str,
) -> Vec<usize> {
    let q = query.trim().to_ascii_lowercase();
    let q_num = q.strip_prefix('#').unwrap_or(&q);
    let mut out = Vec::with_capacity(catalog.len());
    for (pos, entry) in catalog.iter().enumerate() {
        let fav = favorites.iter().find(|f| f.model_key == entry.model_key);
        let pass_filter = match filter {
            PedFilter::All => true,
            PedFilter::Male => entry.sex == PedSex::Male,
            PedFilter::Female => entry.sex == PedSex::Female,
            PedFilter::Favorites => fav.is_some(),
        };
        if !pass_filter {
            continue;
        }
        if !q.is_empty() {
            let idx_str = entry.index.to_string();
            let hex_str = format!("{:#018x}", entry.model_key);
            let name_match = fav.is_some_and(|f| f.name.to_ascii_lowercase().contains(&q));
            let idx_match = idx_str.contains(q_num);
            let hex_match = hex_str.contains(&q);
            let default_lbl_match = format!("npc #{}", entry.index).contains(&q);
            if !name_match && !idx_match && !hex_match && !default_lbl_match {
                continue;
            }
        }
        out.push(pos);
    }
    out
}

fn filter_log_lines(raw: &str, needle: &str) -> String {
    let q = needle.trim().to_ascii_lowercase();
    if q.is_empty() {
        return raw.to_owned();
    }
    let mut matched = String::new();
    for line in raw.lines() {
        if line.to_ascii_lowercase().contains(&q) {
            matched.push_str(line);
            matched.push('\n');
        }
    }
    if matched.is_empty() {
        format!("No log lines matched \"{needle}\".")
    } else {
        matched
    }
}

/// Human-readable release candidate suffix shown in the launcher title/header
/// so RC5 local builds cannot be confused with RC1 (`2.0.0-beta.4`) or RC2 (`2.0.0-beta.4.2`).
const RELEASE_CANDIDATE_TAG: &str = "RC6";

fn launcher_version_label() -> String {
    format!("v{} ({RELEASE_CANDIDATE_TAG})", env!("CARGO_PKG_VERSION"))
}

fn main() -> eframe::Result {
    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("coop-launcher {} ({RELEASE_CANDIDATE_TAG})", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let title = format!("LARP Co-op  •  Direct  —  {}", launcher_version_label());
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(&title)
            .with_inner_size(WINDOW_DEFAULT_SIZE)
            .with_min_inner_size(WINDOW_MIN_SIZE),
        ..Default::default()
    };
    eframe::run_native(&title, options, Box::new(|cc| Ok(Box::new(LauncherApp::new(cc)))))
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
    retry_blocked: bool,
}

impl AutoSaveRestoreWatch {
    fn reset(&mut self) {
        self.saw_larp_live = false;
        self.armed_on_stop = false;
        self.larp_stopped_at_ms = None;
        self.retry_blocked = false;
    }

    fn on_host_save_synced(&mut self) {
        self.reset();
    }

    fn on_session_stopped(&mut self) {
        self.armed_on_stop = true;
        self.retry_blocked = false;
    }

    /// Halts repeated 1.5 s auto-restore retries after a failure (e.g. save recovery required)
    /// until the user intervenes or starts a new sync/stop cycle.
    fn on_restore_failed(&mut self) {
        self.saw_larp_live = false;
        self.armed_on_stop = false;
        self.larp_stopped_at_ms = None;
        self.retry_blocked = true;
    }

    fn step(&mut self, enabled: bool, has_synced_backup: bool, larp_running: bool, now_ms: u64) -> AutoRestoreAction {
        if !enabled || !has_synced_backup {
            self.reset();
            return AutoRestoreAction::None;
        }
        if self.retry_blocked {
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
    /// Present only when the existing `.ini` on disk explicitly loaded a capped legacy profile
    /// (`Light`/`Medium`/`Heavy`); cleared when the user explicitly switches to `Full`.
    legacy_pop_profile_notice: Option<coop_proto::PopProfile>,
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
    saves_check: mod_files::SavesCheck,
    save_sync_note: Option<(String, Color32)>,
    save_restore: AutoSaveRestoreWatch,
    started_at: Instant,
    last_save_restore_poll: Instant,
    addrs: Arc<Mutex<HostAddresses>>,
    network_tab: usize,
    ports: ports::Ports,
    public_ip: String,
    ip_lookup: Option<std::sync::mpsc::Receiver<Option<std::net::Ipv4Addr>>>,
    addrs_busy: Arc<Mutex<bool>>,
    procs: ProcessManager,
    ipc: IpcMonitor,
    last_ipc_poll: Instant,
    last_file_log_poll: Instant,
    game_log_cache: String,
    crash_log_cache: String,
    active_tab: MainTab,
    log_view: LogView,
    log_filter: String,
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
    char_input_name: String,
    char_input_model: String,
    ped_catalog: Vec<PedCatalogEntry>,
    ped_catalog_mtime: Option<std::time::SystemTime>,
    ped_catalog_last_check: Instant,
    ped_filter: PedFilter,
    ped_search: String,
    ped_cursor: usize,
    ped_rand_nonce: u64,
    recent_characters: Vec<u64>,
    last_observed_model: u64,
}

impl LauncherApp {
    fn new(cc: &eframe::CreationContext<'_>) -> LauncherApp {
        theme::apply_studio_theme(&cc.egui_ctx);

        let launcher_dir = mod_files::launcher_dir();
        updater::cleanup_old_binaries(&launcher_dir);
        let config_path = config::config_file_path(&launcher_dir);
        let server_log_path = launcher_dir.join("server.log");
        let client_log_path = launcher_dir.join("client.log");
        let loaded_cfg = LauncherConfig::load_with_migration_info(&config_path);
        let mut cfg = loaded_cfg.config;
        let legacy_pop_profile_notice = loaded_cfg.legacy_capped_pop_profile;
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
            legacy_pop_profile_notice,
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
            saves_check: mod_files::SavesCheck::NoLarpFolder,
            save_sync_note: None,
            save_restore: AutoSaveRestoreWatch::default(),
            started_at: Instant::now(),
            last_save_restore_poll: Instant::now() - Duration::from_secs(5),
            addrs: Arc::new(Mutex::new(HostAddresses::default())),
            network_tab: 1,
            ports: ports::Ports::default(),
            public_ip: String::new(),
            ip_lookup: None,
            addrs_busy: Arc::new(Mutex::new(false)),
            procs: ProcessManager::default(),
            ipc: IpcMonitor::new(ipc_path),
            last_ipc_poll: Instant::now() - Duration::from_secs(1),
            last_file_log_poll: Instant::now() - Duration::from_secs(5),
            game_log_cache: String::new(),
            crash_log_cache: String::new(),
            active_tab: MainTab::Play,
            log_view: LogView::Session,
            log_filter: String::new(),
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
            char_input_name: String::new(),
            char_input_model: String::new(),
            ped_catalog: Vec::new(),
            ped_catalog_mtime: None,
            ped_catalog_last_check: Instant::now() - Duration::from_secs(5),
            ped_filter: PedFilter::All,
            ped_search: String::new(),
            ped_cursor: 0,
            ped_rand_nonce: 1,
            recent_characters: Vec::new(),
            last_observed_model: 0,
        };
        if !app.cfg.favorites.is_empty() {
            app.ped_filter = PedFilter::Favorites;
        }
        app.refresh_addresses();
        app.refresh_dll_status();
        app.refresh_file_logs();
        app.refresh_ped_catalog(true);
        app.sync_ped_roster_file();
        // Recover any Guest solo save left backed up from a previous crashed or unclean session.
        if let Some(block_msg) = app.saves_check.launch_block_reason() {
            app.procs.append_info(&format!("save-recovery: {block_msg}"));
            app.save_sync_note = Some((block_msg, ACCENT_RED));
        } else if let mod_files::SavesCheck::RecoveryRequired(rec) = &app.saves_check {
            let msg = rec.summary();
            app.procs.append_info(&format!("save-recovery: {msg}"));
            app.save_sync_note = Some((msg, ACCENT_RED));
        } else if app.has_synced_solo_backup() && app.cfg.auto_restore_save && !updater::is_larp_running(false) {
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
        self.saves_check = mod_files::inspect_saves_state(larp);
        if let Some(saves_dir) = self.saves_check.ready_dir() {
            self.has_solo_backup = coop_proto::save_sync::has_solo_backup(saves_dir);
            self.sync_marker_cache = coop_proto::save_sync::read_sync_marker(saves_dir);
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
        if self.ports.busy(){
            self.set_toast("Please wait for the previous port lease to close.", ACCENT_AMBER);
            return;
        }
        if self.port_text.trim().parse::<u16>().ok() != Some(self.cfg.port) || self.cfg.port == 0 {
            self.set_toast("Enter a port from 1 to 65535.", ACCENT_AMBER);
            return;
        }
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
                self.ports.note = None;
                if needs_server && self.network_tab == 0 && self.ports.automatic {
                    self.ports.start(self.cfg.port);
                }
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
        self.ports.stop();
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
                if self.cfg.bot_model_key != 0 {
                    self.bot.send_action(BotAction::SetModel(self.cfg.bot_model_key));
                }
                self.procs.append_info(&format!("test bot connecting to {server_addr}"));
                self.set_toast(format!("Test Bot connecting to {server_addr}"), ACCENT_GREEN);
            }
            Err(e) => self.set_toast(e, ACCENT_RED),
        }
    }

    fn apply_bot_character(&mut self, model_key: u64, label: &str) {
        self.cfg.bot_model_key = model_key;
        self.mark_dirty();
        if self.bot.is_running() {
            self.bot.send_action(BotAction::SetModel(model_key));
            self.set_toast(format!("Test Bot switched to {label}"), ACCENT_GREEN);
        } else {
            self.set_toast(format!("Test Bot character saved: {label} (applies on start)"), ACCENT_BLUE);
        }
    }

    fn save_favorite_character(&mut self, name: &str, model_key: u64) {
        let clean = name.trim().replace('|', "-");
        if clean.is_empty() || model_key == 0 {
            self.set_toast("Enter a character name and valid model key first.", ACCENT_AMBER);
            return;
        }
        if let Some(existing) = self.cfg.favorites.iter_mut().find(|f| f.model_key == model_key) {
            existing.name = clean.clone();
            self.mark_dirty();
            self.sync_ped_roster_file();
            self.set_toast(format!("Updated favorite '{clean}'"), ACCENT_BLUE);
        } else {
            self.cfg.favorites.push(FavoriteCharacter { name: clean.clone(), model_key });
            self.mark_dirty();
            self.sync_ped_roster_file();
            self.set_toast(format!("Saved '{clean}' to Characters roster"), ACCENT_GREEN);
        }
    }

    fn toggle_favorite_character(&mut self, default_name: &str, model_key: u64) {
        if model_key == 0 {
            return;
        }
        if let Some(pos) = self.cfg.favorites.iter().position(|f| f.model_key == model_key) {
            let removed = self.cfg.favorites.remove(pos);
            self.mark_dirty();
            self.sync_ped_roster_file();
            self.set_toast(format!("Removed '{}' from favorites", removed.name), STATUS_GRAY);
        } else {
            self.save_favorite_character(default_name, model_key);
        }
    }

    /// Exports the user's saved roster (`self.cfg.favorites`) beside the IPC file so
    /// in-game `F1` menu metadata and Test Bot browsing share the same character list.
    fn sync_ped_roster_file(&self) {
        let path = coop_ipc::ped_roster_path(self.ipc.path());
        if self.cfg.favorites.is_empty() {
            let _ = std::fs::remove_file(&path);
            return;
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut buf = String::from("# larp-coop user character roster v1\n");
        for fav in &self.cfg.favorites {
            use std::fmt::Write;
            let _ = writeln!(buf, "{:#018x} # {}", fav.model_key, fav.name);
        }
        let tmp = path.with_extension("txt.tmp");
        if std::fs::write(&tmp, &buf).is_ok() {
            let _ = std::fs::rename(&tmp, &path).or_else(|_| std::fs::write(&path, &buf));
        } else {
            let _ = std::fs::write(&path, &buf);
        }
    }

    fn record_recent_character(&mut self, model_key: u64) {
        if model_key == 0 || model_key == PRIMARY_MODEL_KEY || model_key == SECONDARY_MODEL_KEY {
            return;
        }
        self.recent_characters.retain(|&k| k != model_key);
        self.recent_characters.insert(0, model_key);
        self.recent_characters.truncate(8);
    }

    fn refresh_ped_catalog(&mut self, force: bool) {
        if !force && self.ped_catalog_last_check.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.ped_catalog_last_check = Instant::now();
        let path = coop_ipc::ped_catalog_path(self.ipc.path());
        let Ok(meta) = std::fs::metadata(&path) else { return };
        let mtime = meta.modified().ok();
        if !force && mtime.is_some() && mtime == self.ped_catalog_mtime && !self.ped_catalog.is_empty() {
            return;
        }
        if let Ok(raw) = std::fs::read_to_string(&path) {
            let parsed = parse_ped_catalog(&raw);
            if !parsed.is_empty() {
                self.ped_catalog = parsed;
                self.ped_catalog_mtime = mtime;
                if self.ped_cursor >= self.ped_catalog.len() {
                    self.ped_cursor = 0;
                }
            }
        }
    }

    fn switch_to_browser_entry(&mut self, rows: &[(usize, u64, PedSex, String, bool)], row_idx: usize) {
        let Some((display_num, key, _, label, _)) = rows.get(row_idx) else { return };
        self.ped_cursor = row_idx;
        self.record_recent_character(*key);
        self.send_sandbox_cmd(
            ipc_sandbox::CMD_SET_CHARACTER,
            *key,
            format!("Switching to {label} (#{display_num}/{})...", rows.len()),
        );
    }

    fn step_browser_rows(&mut self, rows: &[(usize, u64, PedSex, String, bool)], active_key: u64, delta: isize) {
        if rows.is_empty() {
            // Fallback before catalog file exists: step live inside the DLL.
            let sentinel = if delta < 0 {
                ipc_sandbox::MODEL_PREV_CHARACTER
            } else if delta == 0 {
                ipc_sandbox::MODEL_RANDOM_CHARACTER
            } else {
                ipc_sandbox::MODEL_ANY_CHARACTER
            };
            let msg = if delta < 0 {
                "Switching to previous character..."
            } else if delta == 0 {
                "Picking a random character..."
            } else {
                "Switching to next character..."
            };
            self.send_sandbox_cmd(ipc_sandbox::CMD_SET_CHARACTER, sentinel, msg);
            return;
        }
        let len = rows.len();
        let cur_idx = rows
            .iter()
            .position(|r| r.1 == active_key)
            .or_else(|| (self.ped_cursor < len).then_some(self.ped_cursor));
        let next_idx = if delta == 0 {
            self.ped_rand_nonce = self.ped_rand_nonce.wrapping_add(1);
            let mut z = self.ped_rand_nonce.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (len as u64);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z ^= z >> 31;
            let mut pick = (z as usize) % len;
            if len > 1 && cur_idx == Some(pick) {
                pick = (pick + 1) % len;
            }
            pick
        } else {
            match cur_idx {
                Some(i) => ((i as isize + delta).rem_euclid(len as isize)) as usize,
                None => {
                    if delta < 0 {
                        len - 1
                    } else {
                        0
                    }
                }
            }
        };
        self.switch_to_browser_entry(rows, next_idx);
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
        let saves_dir = match mod_files::inspect_saves_state(&larp_dir) {
            mod_files::SavesCheck::Ready { active_dir } => active_dir,
            mod_files::SavesCheck::RecoveryRequired(rec) => {
                let msg = rec.summary();
                self.procs.append_info(&format!("save-sync blocked: {msg}"));
                self.save_sync_note = Some((msg.clone(), ACCENT_RED));
                self.set_toast(msg, ACCENT_RED);
                self.refresh_dll_status();
                return false;
            }
            mod_files::SavesCheck::InvalidTarget { link_path, .. } => {
                let msg = format!(
                    "Linked saves path {} is broken or points to an unexpected folder; save sync blocked.",
                    link_path.display()
                );
                self.save_sync_note = Some((msg.clone(), ACCENT_AMBER));
                self.set_toast(msg, ACCENT_AMBER);
                self.refresh_dll_status();
                return false;
            }
            mod_files::SavesCheck::NoLarpFolder => {
                let msg = "Select a valid larp folder before syncing saves.";
                self.save_sync_note = Some((msg.into(), ACCENT_AMBER));
                self.set_toast(msg, ACCENT_AMBER);
                return false;
            }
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
                    self.refresh_dll_status();
                    self.save_sync_note = Some((msg.clone(), ACCENT_RED));
                    self.set_toast(msg, ACCENT_RED);
                    false
                }
            },
            Err(e) => {
                let fatal_sync_err = matches!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::InvalidData
                        | std::io::ErrorKind::UnexpectedEof
                );
                if quiet_if_unavailable && !fatal_sync_err {
                    let note = format!("Save sync skipped ({e})");
                    self.procs.append_info(&format!("save-sync: {note}"));
                    self.save_sync_note = Some((note, STATUS_GRAY));
                    true
                } else {
                    let col = if fatal_sync_err { ACCENT_RED } else { ACCENT_AMBER };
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
        let saves_dir = match mod_files::inspect_saves_state(&larp_dir) {
            mod_files::SavesCheck::Ready { active_dir } => active_dir,
            mod_files::SavesCheck::RecoveryRequired(rec) => {
                let msg = rec.summary();
                self.save_sync_note = Some((msg.clone(), ACCENT_RED));
                self.set_toast(msg, ACCENT_RED);
                return;
            }
            mod_files::SavesCheck::InvalidTarget { link_path, .. } => {
                let msg = format!("Linked saves path {} is broken or unexpected; upload blocked.", link_path.display());
                self.save_sync_note = Some((msg.clone(), ACCENT_AMBER));
                self.set_toast(msg, ACCENT_AMBER);
                return;
            }
            mod_files::SavesCheck::NoLarpFolder => {
                self.set_toast("Select a valid larp folder first.", ACCENT_AMBER);
                return;
            }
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
        let saves_dir = match mod_files::inspect_saves_state(&larp_dir) {
            mod_files::SavesCheck::Ready { active_dir } => active_dir,
            mod_files::SavesCheck::RecoveryRequired(rec) => {
                let msg = rec.summary();
                self.procs.append_info(&format!("save-sync auto-restore blocked: {msg}"));
                self.save_restore.on_restore_failed();
                self.refresh_dll_status();
                self.save_sync_note = Some((msg.clone(), ACCENT_RED));
                self.set_toast(msg, ACCENT_RED);
                return false;
            }
            _ => {
                self.save_restore.on_restore_failed();
                return false;
            }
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
                self.save_restore.on_restore_failed();
                self.refresh_dll_status();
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
        let saves_dir = match mod_files::inspect_saves_state(&larp_dir) {
            mod_files::SavesCheck::Ready { active_dir } => active_dir,
            mod_files::SavesCheck::RecoveryRequired(rec) => {
                let msg = rec.summary();
                self.save_restore.on_restore_failed();
                self.save_sync_note = Some((msg.clone(), ACCENT_RED));
                self.set_toast(msg, ACCENT_RED);
                self.refresh_dll_status();
                return;
            }
            mod_files::SavesCheck::InvalidTarget { link_path, .. } => {
                let msg = format!("Linked saves path {} is broken or unexpected; restore blocked.", link_path.display());
                self.save_restore.on_restore_failed();
                self.save_sync_note = Some((msg.clone(), ACCENT_AMBER));
                self.set_toast(msg, ACCENT_AMBER);
                self.refresh_dll_status();
                return;
            }
            mod_files::SavesCheck::NoLarpFolder => return,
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
                self.save_restore.on_restore_failed();
                self.refresh_dll_status();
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
            self.set_toast("No launch script, larp.exe, or vodka.exe found in Game Folder.", ACCENT_AMBER);
            return;
        };
        if matches!(self.dll_status, DllStatus::NotInstalled { .. } | DllStatus::UpdateAvailable { .. })
            && !updater::is_larp_running(self.ipc.status().game_live)
            && !self.install_mod()
        {
            return;
        }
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
        if let Some(block_msg) = self.saves_check.launch_block_reason() {
            self.procs.append_info(&format!("launch blocked: {block_msg}"));
            self.save_sync_note = Some((block_msg.clone(), ACCENT_RED));
            self.set_toast(block_msg, ACCENT_RED);
            return;
        }
        if self.cfg.mode == Mode::Connect && self.cfg.auto_sync_save && !self.sync_host_save_now(true) {
            return;
        }
        if let Some(block_msg) = mod_files::inspect_saves_state(&larp_dir).launch_block_reason() {
            self.procs.append_info(&format!("launch blocked: {block_msg}"));
            self.save_sync_note = Some((block_msg.clone(), ACCENT_RED));
            self.set_toast(block_msg, ACCENT_RED);
            self.refresh_dll_status();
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

    fn install_mod(&mut self) -> bool {
        if updater::is_larp_running(self.ipc.status().game_live) {
            self.set_toast("Close larp.exe / vodka.exe before installing or updating the mod DLL.", ACCENT_AMBER);
            return false;
        }
        let Some(bundled) = self.bundled_dll.clone() else {
            self.set_toast("Bundled mods/larp_coop.dll not found (check Windows Defender exclusions).", ACCENT_RED);
            return false;
        };
        let larp_dir = PathBuf::from(self.cfg.larp_folder.trim());
        if !larp_dir.is_dir() {
            self.set_toast("Select a valid game folder first.", ACCENT_AMBER);
            return false;
        }
        let target = mod_files::resolve_mods_dir(&larp_dir).join(mod_files::DLL_NAME);
        match mod_files::install_dll(&bundled, &target) {
            Ok(()) => {
                let cleaned = mod_files::cleanup_duplicate_coop_dlls(&larp_dir).unwrap_or_default();
                self.procs.append_info(&format!("installed {}", target.display()));
                if !cleaned.is_empty() {
                    self.procs.append_info(&format!("disabled {} stale duplicate larp_coop.dll copy(s)", cleaned.len()));
                }
                self.refresh_dll_status();
                let msg = if cleaned.is_empty() {
                    "Mod DLL installed & verified.".to_owned()
                } else {
                    format!("Mod DLL installed & verified (disabled {} stale duplicate copy).", cleaned.len())
                };
                self.set_toast(msg, ACCENT_GREEN);
                true
            }
            Err(e) => {
                self.procs.append_info(&format!("mod DLL install failed: {e}"));
                self.set_toast(format!("Install failed: {e}"), ACCENT_RED);
                false
            }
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
        self.bot.stop();
        if self.procs.is_running() {
            self.ports.stop();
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

    // ---- Shell: Sidebar, Slim Top Bar, Bottom Toast Bar ----

    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        let st = self.ipc.status().clone();
        let upd = self.updater.state();
        let bot_running = self.bot.is_running();
        let setup_warn = self.needs_setup_attention();
        let has_err = self.procs.last_error().is_some();

        // Brand header
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(if ui.available_width()<150. {20.} else {34.}), egui::Sense::hover());
            theme::draw_icon(ui.painter(), icon_rect, Icon::Logo, ACCENT_BLUE);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new("LARP  CO-OP").size(if ui.available_width()<115. {14.} else {18.}).strong().color(TEXT_PRIMARY));
                ui.label(RichText::new(launcher_version_label()).small().color(TEXT_MUTED));
            });
        });

        ui.add_space(12.0);
        ui.separator();
        ui.add_space(10.0);

        ui.label(RichText::new("P L A Y").size(10.5).strong().color(TEXT_MUTED));
        ui.add_space(4.0);

        for (tab, icon, label, dot) in [
            (MainTab::Play, Icon::Play, "Play", None),
            (MainTab::Characters, Icon::Characters, "Characters", None),
            (MainTab::World, Icon::World, "World", None),
            (MainTab::TestBot, Icon::Bot, "Test Bot", bot_running.then_some(ACCENT_GREEN)),
            (MainTab::Settings, Icon::Settings, "Settings", setup_warn.then_some(ACCENT_AMBER)),
            (MainTab::Logs, Icon::Logs, "Logs", has_err.then_some(ACCENT_RED)),
        ] {
            if tab == MainTab::TestBot {
                ui.add_space(10.);
                ui.label(RichText::new("T O O L S").size(10.5).color(TEXT_MUTED));
            }
            if theme::sidebar_nav_item(ui, icon, label, self.active_tab == tab, dot).clicked() {
                self.active_tab = tab;
                if tab == MainTab::Logs && matches!(self.log_view, LogView::Game | LogView::Crash) {
                    self.refresh_file_logs();
                }
            }
        }

        // Bottom pinned updater & session summary
        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.add_space(4.0);
            theme::subcard_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                match &upd {
                    UpdateState::Idle => {
                        if ui.add_sized([ui.available_width(), 26.0], egui::Button::new(RichText::new("Check Updates").small())).clicked() {
                            self.updater.check_updates();
                        }
                    }
                    UpdateState::Checking => {
                        ui.label(RichText::new("Checking GitHub...").small().color(TEXT_MUTED));
                    }
                    UpdateState::UpToDate { version } => {
                        ui.label(RichText::new(format!("Up to date (v{version})")).small().color(ACCENT_GREEN));
                        ui.add_space(2.0);
                        if ui.add_sized([ui.available_width(), 24.0], egui::Button::new(RichText::new("Recheck").small())).clicked() {
                            self.updater.check_updates();
                        }
                    }
                    UpdateState::Available(rel) => {
                        ui.label(RichText::new(format!("v{} available", rel.version)).small().strong().color(ACCENT_AMBER));
                        ui.add_space(4.0);
                        if theme::solid_button(ui, "Update Now", ACCENT_GREEN, Color32::BLACK, Vec2::new(ui.available_width(), 28.0)).clicked() {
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
                        let short = if msg.len() > 26 { format!("{}...", &msg[..23]) } else { msg.clone() };
                        ui.label(RichText::new(short).small().color(ACCENT_RED)).on_hover_text(msg);
                        ui.add_space(2.0);
                        if ui.add_sized([ui.available_width(), 24.0], egui::Button::new(RichText::new("Retry Update").small())).clicked() {
                            self.updater.check_updates();
                        }
                    }
                }
            });

            ui.add_space(6.0);
            if st.game_live && st.local_model_key != 0 {
                let (char_name, initials, col) = describe_character_key(st.local_model_key, &self.cfg.favorites);
                theme::subcard_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        theme::avatar_badge(ui, &initials, col, 28.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.label(RichText::new("ACTIVE CHARACTER").size(9.5).strong().color(TEXT_MUTED));
                            ui.label(RichText::new(char_name).small().strong().color(TEXT_PRIMARY));
                        });
                    });
                });
            }
        });
    }

    fn render_topbar(&mut self, ui: &mut egui::Ui) {
        let st = self.ipc.status().clone();
        let dot_color = match st.overall {
            OverallStatus::Offline => STATUS_GRAY,
            OverallStatus::ServerRunning => ACCENT_BLUE,
            OverallStatus::Connecting => ACCENT_AMBER,
            OverallStatus::Connected => ACCENT_GREEN,
            OverallStatus::Error => ACCENT_RED,
        };

        ui.horizontal_centered(|ui| {
            ui.label(RichText::new(self.active_tab.title()).size(16.0).strong().color(TEXT_PRIMARY));

            if st.client_live && st.server_connected {
                ui.add_space(8.0);
                ui.label(RichText::new("·").color(BORDER_SUBTLE));
                ui.label(
                    RichText::new(format!("#{} ({}) · {} ms", st.local_player_id, st.local_role, st.interp_delay_ms))
                        .small()
                        .strong()
                        .color(TEXT_SECONDARY),
                );
                for p in &st.remotes {
                    let info = ipc_watch::remote_label(p);
                    let col = if p.paused {
                        ACCENT_AMBER
                    } else if p.dead {
                        ACCENT_RED
                    } else {
                        ACCENT_BLUE
                    };
                    theme::status_pill(ui, &info, col, false);
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                theme::status_pill(ui, st.overall.label(), dot_color, true);

                let (game_text, game_col) = if st.game_live {
                    match st.attach_state {
                        AttachState::Attached => (format!("Game: Attached ({})", st.stand_ins), ACCENT_GREEN),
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
                theme::status_pill(ui, &game_text, game_col, false);

                if st.game_live && st.veh_guard_armed {
                    theme::status_pill(ui, "Crash Guard", ACCENT_GREEN, false);
                }
                if st.game_live && st.in_mission {
                    theme::status_pill(ui, "Mission", ACCENT_BLUE, false);
                }
                if st.game_live && st.in_cutscene {
                    theme::status_pill(ui, "Cutscene", ACCENT_AMBER, false);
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
                    theme::status_pill(ui, &format!("Activity: {act_line}"), act_col, false);
                }
            });
        });
    }

    // ---- View 1: Play ----

    fn render_play_hero(&mut self, ui: &mut egui::Ui, running: bool) {
        let wide = ui.available_width() >= 744.;
        let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 152.), egui::Sense::hover());
        theme::waterfront(ui, r);
        let (title, action) = match self.cfg.mode {
            Mode::HostPlay => ("Host a session", "Start hosting"),
            Mode::Connect => ("Join a session", "Connect"),
            Mode::DedicatedServer => ("Dedicated server", "Start server"),
        };
        let p = ui.painter();
        let at = |x, y| r.min + Vec2::new(x, y);
        p.text(
            at(22., 18.),
            egui::Align2::LEFT_TOP,
            if self.cfg.mode != Mode::Connect && self.ports.automatic && self.network_tab == 0 && !running { "L A R P    /    INTERNET   +   UPnP" } else { "L A R P    /    C O - O P" },
            FontId::proportional(12.),
            ACCENT_BLUE,
        );
        p.text(
            at(20., 39.),
            egui::Align2::LEFT_TOP,
            title,
            FontId::proportional(34.),
            Color32::WHITE,
        );
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(egui::Rect::from_min_max(at(20., 92.), r.max)),
            |ui| {
                ui.horizontal(|ui| {
                    if running {
                        if theme::solid_button(ui, "Stop session", ACCENT_RED, Color32::BLACK, Vec2::new(145., 39.)).clicked() {
                            self.stop_session();
                        }
                    } else if theme::solid_button(ui, action, ACCENT_BLUE, Color32::BLACK, Vec2::new(145., 39.)).clicked() {
                        self.start_session();
                    }
                    if self.cfg.mode != Mode::DedicatedServer {
                        let entry = mod_files::find_game_entrypoint(Path::new(self.cfg.larp_folder.trim()));
                        let live = self.ipc.status().game_live;
                        let response = ui.add_enabled(
                            entry.is_some() && !live,
                            egui::Button::new(if live { "Game running" } else { "Launch game" })
                                .fill(BG_SURFACE)
                                .min_size(Vec2::new(121., 39.)),
                        );
                        if response
                            .on_disabled_hover_text(if live {
                                "Already attached"
                            } else {
                                "Choose your game folder in Settings"
                            })
                            .clicked()
                        {
                            self.launch_larp();
                        }
                        if wide
                            && ui
                                .checkbox(&mut self.cfg.skip_intro, RichText::new("Skip intro").color(Color32::WHITE))
                                .changed()
                        {
                            self.mark_dirty();
                        }
                    }
                });
            },
        );
    }

    fn render_network(&mut self, ui: &mut egui::Ui) {
        let port = self.cfg.port;
        let addrs = self.addrs.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let busy = *self.addrs_busy.lock().unwrap_or_else(|e| e.into_inner());
        let host = self.cfg.mode != Mode::Connect;
        let serving = self.procs.has_label("server");
        if let Some(rx) = &self.ip_lookup {
            match rx.try_recv() {
                Ok(Some(ip)) => {
                    self.public_ip = ip.to_string();
                    self.ip_lookup = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                _ => {
                    self.ip_lookup = None;
                    self.set_toast("Could not detect your IP. Enter it manually.", ACCENT_AMBER);
                }
            }
        }
        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                theme::section_header(ui, if host { "Invite friends" } else { "Direct connection" }, None);
                if host {
                    for (n, title) in ["Internet", "LAN", "Tailscale"].iter().enumerate() {
                        if ui.selectable_value(&mut self.network_tab, n, *title).changed() && !serving {
                            self.ports.automatic = n == 0;
                            self.ports.note = None;
                        }
                    }
                }
            });
            if !host {
                ui.label("Paste your host’s IP:port in Server address and enter their session key. Only the host needs port forwarding.");
                return;
            }
            if self.port_text.trim().parse::<u16>().ok() != Some(port) || port == 0 {
                ui.colored_label(ACCENT_AMBER, "Enter a port from 1 to 65535.");
                return;
            }
            if self.ports.busy() || self.ports.note.is_some() {
                let protocols = if self.ports.saves { "UDP + TCP" } else { "UDP" };
                match &self.ports.note {
                    Some(ports::Event::Ready(_)) => {
                        ui.colored_label(ACCENT_GREEN, format!("Router confirmed {protocols} {port}   /   Temporary UPnP lease"));
                    }
                    Some(ports::Event::Failed(msg)) => {
                        ui.colored_label(ACCENT_AMBER, *msg);
                    }
                    Some(ports::Event::Closed) => {
                        ui.colored_label(ACCENT_GREEN, "Temporary router rules removed.");
                    }
                    None => {
                        ui.label(if self.ports.closing() { "Closing temporary ports…" } else { "Checking router…" });
                    }
                }
            }
            if self.network_tab == 0 {
                ui.horizontal_wrapped(|ui| {
                    if serving {
                        if self.ports.busy() {
                            if ui.button("Close router ports").clicked() {
                                self.ports.stop();
                            }
                        } else if ui.button("Open temporary UDP port").clicked() {
                            self.ports.automatic = true;
                            self.ports.start(port);
                        }
                    } else {
                        ui.add_enabled(!self.ports.busy(), egui::Checkbox::new(&mut self.ports.automatic, "Auto-open UDP on host (UPnP)"));
                    }
                    ui.add_enabled(
                        !self.ports.busy() && (serving || self.ports.automatic),
                        egui::Checkbox::new(&mut self.ports.saves, "Also TCP for campaign saves"),
                    );
                });
                if !serving && self.ports.automatic {
                    ui.label(
                        RichText::new("Temporary rules are removed on stop or exit. Use a fresh generated key.").small().color(TEXT_SECONDARY),
                    );
                }
                if serving {
                    let protocols = if self.ports.saves && self.ports.automatic { "UDP and TCP" } else { "UDP" };
                    ui.colored_label(
                        ACCENT_AMBER,
                        format!("Firewall check   /   If friends cannot join, allow inbound {protocols} {port} for coop-server."),
                    );
                    #[cfg(windows)]
                    if ui.button("Open Windows Firewall").clicked() {
                        if std::process::Command::new("control.exe").arg("firewall.cpl").spawn().is_err() {
                            self.set_toast("Open Windows Firewall in Control Panel.", ACCENT_AMBER);
                        }
                    }
                    #[cfg(target_os = "linux")]
                    ui.collapsing("Linux firewall help", |ui| {
                        ui.label("If UFW is active, replace FRIEND_IP with your friend’s public IPv4. Remove manual rules after play.");
                        for protocol in ["udp", "tcp"] {
                            if protocol == "tcp" && !(self.ports.automatic && self.ports.saves) {
                                continue;
                            }
                            ui.monospace(format!("sudo ufw allow from FRIEND_IP to any port {port} proto {protocol}"));
                            ui.monospace(format!("sudo ufw delete allow from FRIEND_IP to any port {port} proto {protocol}"));
                        }
                    });
                }
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled(
                        self.ip_lookup.is_none(),
                        egui::TextEdit::singleline(&mut self.public_ip).desired_width(145.).hint_text("Public IPv4"),
                    );
                    if ui
                        .add_enabled(
                            self.ip_lookup.is_none(),
                            egui::Button::new(if self.ip_lookup.is_some() { "Looking up…" } else { "Detect via ipify" }),
                        )
                        .on_hover_text("Contacts api.ipify.org once to read your public IPv4. No session key is sent.")
                        .clicked()
                    {
                        let (tx, rx) = std::sync::mpsc::channel();
                        self.ip_lookup = Some(rx);
                        thread::spawn(move || {
                            let _ = tx.send(net::lookup_public_ip());
                        });
                    }
                    let ip = net::public_v4(&self.public_ip);
                    if ui
                        .add_enabled(ip.is_some() && self.ip_lookup.is_none(), egui::Button::new(format!("Copy IP:{port}")))
                        .on_hover_text("Address only. Share your key privately.")
                        .clicked()
                        && let Some(ip) = ip
                    {
                        ui.ctx().copy_text(format!("{ip}:{port}"));
                        self.set_toast("Public address copied. Send the session key separately.", ACCENT_GREEN);
                    }
                    if ip.is_none() && !self.public_ip.trim().is_empty() {
                        ui.colored_label(ACCENT_AMBER, "Public IPv4 required");
                    }
                });
                let lan = addrs.lan.as_deref().unwrap_or("this PC’s LAN address");
                ui.collapsing("Manual setup & connection checks", |ui| {
                    ui.label(format!("Forward UDP {port} to {lan}:{port} for gameplay. Add TCP {port} only for save sync."));
                    ui.label("1. Reserve this PC’s LAN address. Add the rule above in your router and allow it in the host firewall.");
                    ui.label("2. Generate a fresh session key. Start hosting, then share your public address and key privately with friends.");
                    ui.label("3. Test from another network. IP detection does not check the port.");
                    ui.label("If the WAN address differs, check for double NAT, CGNAT or a VPN. Try Tailscale if needed.");
                    ui.label("Remove the rules when finished. Do not expose the whole PC via DMZ.");
                    if ui.add_enabled(!busy, egui::Button::new("Refresh LAN address")).clicked() {
                        self.refresh_addresses();
                    }
                });
            } else {
                if !serving {
                    ui.label(
                        RichText::new("Playing from different networks? Select Internet before hosting to open a temporary port.")
                            .color(TEXT_SECONDARY),
                    );
                }
                let (ip, msg) = if self.network_tab == 1 {
                    (addrs.lan, "Use this address on the same local network.")
                } else {
                    (addrs.tailscale, "Both players must be on the same Tailscale network.")
                };
                ui.horizontal_wrapped(|ui| {
                    if let Some(ip) = ip {
                        let addr = format!("{ip}:{port}");
                        if ui.button(format!("Copy {addr}")).clicked() {
                            ui.ctx().copy_text(addr);
                            self.set_toast("Address copied.", ACCENT_GREEN);
                        }
                    } else {
                        ui.label("No address detected");
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Refresh")).clicked() {
                        self.refresh_addresses();
                    }
                    ui.label(msg);
                });
            }
        });
    }

    fn render_mode_and_session(&mut self, ui: &mut egui::Ui, running: bool) {
        theme::card_frame().show(ui, |ui| {
            let body_width = ui.available_width();
            ui.set_width(body_width);
            ui.horizontal_wrapped(|ui| {
                if ui.available_width()>480. {theme::section_header(ui, "Session", None);ui.add_space(10.0);}
                ui.add_enabled_ui(!running, |ui| {
                    for mode in [Mode::HostPlay, Mode::Connect, Mode::DedicatedServer] {
                        let selected = self.cfg.mode == mode;
                        let btn = egui::Button::new(
                            RichText::new(match mode {Mode::HostPlay=>"Host & play",Mode::Connect=>"Join",Mode::DedicatedServer=>"Dedicated"})
                                .strong()
                                .color(if selected { Color32::BLACK } else { TEXT_PRIMARY }),
                        )
                        .fill(if selected { ACCENT_BLUE } else { BG_SURFACE })
                        .stroke(Stroke::new(1.0, if selected { ACCENT_BLUE } else { BORDER_SUBTLE }))
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(105.0, 32.0));
                        if ui.add(btn).on_hover_text(mode.label()).clicked() {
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
                    ui.label(RichText::new("Stop session to switch mode").small().color(TEXT_MUTED));
                }
            });

            ui.add_space(5.0);
            ui.separator();
            ui.add_space(5.0);

            let narrow = body_width < 710.0;
            if narrow && self.cfg.mode != Mode::DedicatedServer && ui.checkbox(&mut self.cfg.skip_intro,"Skip intro").changed() {self.mark_dirty();}
            let row = |ui: &mut egui::Ui, name: &str, body: &mut dyn FnMut(&mut egui::Ui)| {
                let label = egui::Label::new(RichText::new(name).color(TEXT_SECONDARY));
                if narrow {
                    ui.label(RichText::new(name).small().color(TEXT_MUTED));
                    ui.horizontal_wrapped(body);
                } else {
                    ui.horizontal(|ui|{
                        ui.add_sized([100., 27.],label);
                        ui.horizontal_wrapped(body);
                    });
                }
            };
            ui.scope(|ui| {
                if self.cfg.mode != Mode::DedicatedServer {
                    row(ui, "Player", &mut |ui| {
                        if ui
                            .add_enabled(!running, egui::TextEdit::singleline(&mut self.cfg.player_name).desired_width(190.0))
                            .changed()
                        {
                            self.mark_dirty();
                        }
                        if narrow {ui.end_row();} else {ui.add_space(8.0);}
                        ui.label(RichText::new("Protagonist").small().color(TEXT_MUTED));
                        ui.add_enabled_ui(!running, |ui| {
                            egui::ComboBox::from_id_salt("role_combo")
                                .selected_text(self.cfg.role.label())
                                .width(155.0)
                                .show_ui(ui, |ui| {
                                    for r in [Role::Auto, Role::Primary, Role::Secondary] {
                                        if ui.selectable_value(&mut self.cfg.role, r, r.label()).changed() {
                                            self.mark_dirty();
                                        }
                                    }
                                });
                        });
                        if ui.small_button("Customize").clicked() {
                            self.active_tab = MainTab::Characters;
                        }
                    });
                }

                row(ui, "Session key", &mut |ui| {
                    let edit = egui::TextEdit::singleline(&mut self.cfg.secret)
                        .password(!self.show_secret)
                        .hint_text("Private key shared with friends")
                        .desired_width(240.0);
                    if ui.add_enabled(!running, edit).changed() {
                        self.mark_dirty();
                    }
                    if narrow {ui.end_row();}
                    if ui.button(if self.show_secret { "Hide" } else { "Show" }).clicked() {
                        self.show_secret = !self.show_secret;
                    }
                    if ui.add_enabled(!self.cfg.secret.trim().is_empty(),egui::Button::new("Copy key")).clicked(){
                        ui.ctx().copy_text(self.cfg.secret.trim().to_owned());
                        self.set_toast("Key copied. Share privately.",ACCENT_GREEN);
                    }
                    if ui.add_enabled(!running && self.cfg.mode != Mode::Connect, egui::Button::new("Generate")).clicked() {
                        let Ok(secret)=config::generate_secret() else{
                            self.set_toast("System random source unavailable.",ACCENT_RED);
                            return;
                        };
                        self.cfg.secret = secret;
                        self.show_secret = false;
                        self.mark_dirty();
                        self.set_toast("Generated new session secret.", ACCENT_BLUE);
                    }
                });

                match self.cfg.mode {
                    Mode::HostPlay | Mode::DedicatedServer => {
                        row(ui, "Server port", &mut |ui| {
                            if ui
                                .add_enabled(!running, egui::TextEdit::singleline(&mut self.port_text).desired_width(76.0))
                                .changed()
                                && let Ok(p) = self.port_text.trim().parse::<u16>()
                                && p != 0
                            {
                                self.cfg.port = p;
                                self.mark_dirty();
                            }
                            if narrow {ui.end_row();}
                            ui.label(RichText::new("UDP for play   /   TCP for campaign saves").small().color(TEXT_MUTED));
                        });

                        row(ui, "World", &mut |ui| {
                            ui.label(RichText::new("Clock").small().color(TEXT_MUTED));
                            if ui
                                .add_enabled(!running, egui::TextEdit::singleline(&mut self.cfg.clock_start).desired_width(58.0))
                                .changed()
                            {
                                self.mark_dirty();
                            }
                            ui.add_space(6.0);
                            ui.label(RichText::new("Weather").small().color(TEXT_MUTED));
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("weather_combo")
                                    .selected_text(&self.cfg.weather)
                                    .width(102.0)
                                    .show_ui(ui, |ui| {
                                        for &w in WEATHER_PRESETS {
                                            if ui.selectable_value(&mut self.cfg.weather, w.to_owned(), w).changed() {
                                                self.mark_dirty();
                                            }
                                        }
                                    });
                            });
                            if narrow {ui.end_row();} else {ui.add_space(6.0);}
                            ui.label(RichText::new("Players").small().color(TEXT_MUTED));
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
                            ui.add_space(6.0);
                            ui.label(RichText::new("Population").small().color(TEXT_MUTED));
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("pop_profile_combo")
                                    .selected_text(self.cfg.pop_profile.name())
                                    .width(82.0)
                                    .show_ui(ui, |ui| {
                                        for p in POP_PROFILES {
                                            if ui.selectable_value(&mut self.cfg.pop_profile, p, pop_profile_label(p)).changed() {
                                                if p == coop_proto::PopProfile::Full {
                                                    self.legacy_pop_profile_notice = None;
                                                }
                                                self.mark_dirty();
                                            }
                                        }
                                    });
                            });
                            if let Some(legacy_p) = self.legacy_pop_profile_notice
                                && self.cfg.pop_profile != coop_proto::PopProfile::Full
                            {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(format!("Legacy .ini cap ({})", legacy_p.name()))
                                        .small()
                                        .color(ACCENT_AMBER),
                                );
                                ui.add_enabled_ui(!running, |ui| {
                                    if theme::tinted_button(ui, "Switch to Full", ACCENT_GREEN, Vec2::ZERO)
                                        .on_hover_text(
                                            "Your existing .ini file was preserved untouched. Click to switch to Full shared-zone population (all eligible traffic, NPCs & police).",
                                        )
                                        .clicked()
                                    {
                                        self.cfg.pop_profile = coop_proto::PopProfile::Full;
                                        self.legacy_pop_profile_notice = None;
                                        self.mark_dirty();
                                        self.set_toast(
                                            "Switched to Full shared-zone population (all eligible traffic & NPCs).",
                                            ACCENT_GREEN,
                                        );
                                    }
                                });
                            }
                        });
                    }
                    Mode::Connect => {
                        row(ui, "Server address", &mut |ui| {
                            if ui
                                .add_enabled(
                                    !running,
                                    egui::TextEdit::singleline(&mut self.cfg.server_address)
                                        .hint_text("Public IP:port, LAN or Tailscale")
                                        .desired_width(250.0),
                                )
                                .changed()
                            {
                                self.mark_dirty();
                            }
                            if narrow {ui.end_row();}else{ui.add_space(8.0);}
                            ui.label(RichText::new("Default port").small().color(TEXT_MUTED));
                            if ui
                                .add_enabled(!running, egui::TextEdit::singleline(&mut self.port_text).desired_width(72.0))
                                .changed()
                                && let Ok(p) = self.port_text.trim().parse::<u16>()
                                && p != 0
                            {
                                self.cfg.port = p;
                                self.mark_dirty();
                            }
                        });
                    }
                }
            });
        });
    }

    fn render_play_readiness(&mut self, ui: &mut egui::Ui) {
        let st = self.ipc.status().clone();
        theme::card_frame().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                theme::section_header(ui, "System status", None);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Open settings").clicked() {
                        self.active_tab = MainTab::Settings;
                    }
                });
            });

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if self.cfg.mode != Mode::DedicatedServer {
                    match &self.dll_status {
                        DllStatus::InstalledUpToDate { hash, version, .. } => {
                            let tag = version.as_deref().map_or_else(|| hash[..8].to_owned(), |v| format!("v{v}"));
                            theme::status_pill(ui, &format!("Mod DLL Ready ({tag})"), ACCENT_GREEN, true);
                        }
                        DllStatus::UpdateAvailable { installed_version, bundled_version, .. } => {
                            let from = installed_version.as_deref().map_or_else(|| "older".to_owned(), |v| format!("v{v}"));
                            let to = bundled_version.as_deref().map_or_else(|| "latest".to_owned(), |v| format!("v{v}"));
                            theme::status_pill(ui, &format!("Mod DLL Outdated ({from} → {to})"), ACCENT_AMBER, true);
                            if theme::tinted_button(ui, "Update DLL Now", ACCENT_AMBER, Vec2::ZERO).clicked() {
                                self.install_mod();
                            }
                        }
                        DllStatus::NotInstalled { .. } => {
                            theme::status_pill(ui, "Mod DLL Not Installed", ACCENT_RED, true);
                            if theme::tinted_button(ui, "Install DLL Now", ACCENT_GREEN, Vec2::ZERO).clicked() {
                                self.install_mod();
                            }
                        }
                        DllStatus::BundledMissing => {
                            theme::status_pill(ui, "Bundled DLL Missing (Check Defender)", ACCENT_AMBER, false);
                        }
                        DllStatus::NoLarpFolder => {
                            theme::status_pill(ui, "Select Game Folder", ACCENT_AMBER, false);
                            if ui.small_button("Configure in Settings").clicked() {
                                self.active_tab = MainTab::Settings;
                            }
                        }
                    }

                    if !self.conflicting_mods.is_empty() {
                        theme::status_pill(ui, &format!("{} Conflicting Mod(s)", self.conflicting_mods.len()), ACCENT_AMBER, false);
                        if theme::tinted_button(ui, "Disable Conflicts", ACCENT_AMBER, Vec2::ZERO).clicked() {
                            self.disable_other_mods();
                        }
                    }

                    if self.saves_check.launch_block_reason().is_some()
                        || matches!(self.saves_check, mod_files::SavesCheck::RecoveryRequired(_))
                    {
                        theme::status_pill(ui, "Save Recovery Required", ACCENT_RED, true);
                        if ui.small_button("Inspect in Settings").clicked() {
                            self.active_tab = MainTab::Settings;
                        }
                    } else if self.cfg.mode == Mode::Connect {
                        let save_lbl = match (self.cfg.auto_sync_save, self.cfg.auto_restore_save) {
                            (true, true) => "Campaign Saves: Auto-sync & Auto-restore ON",
                            (true, false) => "Campaign Saves: Auto-sync ON",
                            (false, true) => "Campaign Saves: Solo Backup Protected",
                            (false, false) => "Campaign Saves: Manual",
                        };
                        theme::status_pill(ui, save_lbl, if self.cfg.auto_restore_save { ACCENT_BLUE } else { STATUS_GRAY }, false);
                    }
                }
            });

            if st.game_live || (st.client_live && st.server_connected) {
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(10.0);

                ui.columns(3, |cols| {
                    theme::pool_meter(&mut cols[0], "Ped Pool", st.ped_pool_pct);
                    theme::pool_meter(&mut cols[1], "Vehicle Pool", st.veh_pool_pct);
                    theme::pool_meter(&mut cols[2], "Allocator Frag", st.alloc_frag_pct);
                });

                if st.client_live && st.server_connected {
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        let party_col = if st.local_revive != 0 {
                            ACCENT_RED
                        } else if st.party_wanted > 0 {
                            ACCENT_AMBER
                        } else {
                            TEXT_SECONDARY
                        };
                        ui.label(RichText::new(ipc_watch::party_line(&st)).small().color(party_col));
                        ui.label(RichText::new("·").small().color(BORDER_SUBTLE));
                        let zone_col = if st.world_pop_overflow_peds > 0 || st.world_pop_overflow_vehs > 0 {
                            ACCENT_AMBER
                        } else if st.zone_role == 2 {
                            ACCENT_BLUE
                        } else {
                            TEXT_SECONDARY
                        };
                        ui.label(RichText::new(ipc_watch::pop_telemetry_line(&st)).small().color(zone_col));
                    });
                }
            }
        });
    }

    // ---- View 2: Characters (Story & Custom Character Selector) ----

    fn render_characters_view(&mut self, ui: &mut egui::Ui, running: bool) {
        self.refresh_ped_catalog(false);
        let st = self.ipc.status().clone();
        let can_switch_live = st.client_live && st.game_live;

        // Track live character switches (including those triggered from in-game F1 or role assignment).
        if st.local_model_key != 0 && st.local_model_key != self.last_observed_model {
            self.last_observed_model = st.local_model_key;
            self.record_recent_character(st.local_model_key);
            if let Some(pos) = self.ped_catalog.iter().position(|e| e.model_key == st.local_model_key) {
                self.ped_cursor = pos;
            }
        }

        let active_cat_entry = self.ped_catalog.iter().find(|e| e.model_key == st.local_model_key).copied();
        let active_is_fav = st.local_model_key != 0 && self.cfg.favorites.iter().any(|f| f.model_key == st.local_model_key);
        let (mut active_name, active_initials, active_col) = describe_character_key(st.local_model_key, &self.cfg.favorites);
        if let Some(ce) = active_cat_entry
            && !active_is_fav
        {
            active_name = format!("NPC #{}", ce.index);
        }

        let is_extra_role = st.server_connected && st.local_role == "Extra (NPC)";
        // RC5 safe identity: local non-protagonist CHANGE_PLAYER_PED is disabled fail-closed in the DLL
        // to eliminate build 1.0.2.1 slot-0x25 crashes and preserve native Phone/Melee/Wallet.
        let can_npc_swap = false;

        // 1. Active Character Hero Card
        theme::card_frame().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                theme::avatar_badge(ui, &active_initials, active_col, 44.0);
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("CURRENT IN-GAME CHARACTER").size(10.5).strong().color(TEXT_MUTED));
                        if let Some(ce) = active_cat_entry {
                            theme::status_pill(ui, &format!("#{}/{}", ce.index, self.ped_catalog.len()), ACCENT_BLUE, false);
                            if ce.sex != PedSex::Unknown {
                                theme::status_pill(ui, ce.sex.tag(), ce.sex.color(), false);
                            }
                        }
                    });
                    ui.label(RichText::new(&active_name).size(16.0).strong().color(TEXT_PRIMARY));
                    if st.local_model_key != 0 {
                        ui.label(RichText::new(format!("Model key: {:#018x}", st.local_model_key)).small().monospace().color(TEXT_MUTED));
                    } else {
                        ui.label(RichText::new("Launch the game and start a session to inspect or switch live.").small().color(TEXT_MUTED));
                    }
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_enabled_ui(can_switch_live, |ui| {
                        let restore_lbl = "Restore Protagonist";
                        let restore_tip =
                            "Returns immediately to your original story protagonist ped with full Phone, Melee & Wallet";
                        if theme::tinted_button(ui, restore_lbl, ACCENT_AMBER, Vec2::new(0.0, 34.0))
                            .on_hover_text(restore_tip)
                            .clicked()
                        {
                            self.send_sandbox_cmd(
                                ipc_sandbox::CMD_RESTORE_CHARACTER,
                                0,
                                "Restoring original story protagonist...",
                            );
                        }
                    });
                    if st.local_model_key != 0 {
                        if st.local_model_key != PRIMARY_MODEL_KEY && st.local_model_key != SECONDARY_MODEL_KEY {
                            let fav_lbl = if active_is_fav { "★ Favorited" } else { "☆ Favorite" };
                            let fav_col = if active_is_fav { ACCENT_AMBER } else { ACCENT_GREEN };
                            if theme::tinted_button(ui, fav_lbl, fav_col, Vec2::new(0.0, 34.0))
                                .on_hover_text("1-click save or remove the current character from your Favorites roster")
                                .clicked()
                            {
                                let def_name = active_cat_entry
                                    .map(|e| format!("NPC #{}", e.index))
                                    .unwrap_or_else(|| format!("NPC {:04x}", (st.local_model_key & 0xffff) as u16));
                                self.toggle_favorite_character(&def_name, st.local_model_key);
                            }
                        }
                        if ui.add_sized([0.0, 34.0], egui::Button::new("Copy Key")).clicked() {
                            let hex = format!("{:#018x}", st.local_model_key);
                            ui.ctx().copy_text(hex.clone());
                            self.set_toast(format!("Copied {hex}"), ACCENT_BLUE);
                        }
                        if theme::tinted_button(ui, "Name / Edit", ACCENT_VIOLET, Vec2::new(0.0, 34.0))
                            .on_hover_text("Loads this model key into the custom save form below so you can give it a custom name")
                            .clicked()
                        {
                            self.char_input_model = format!("{:#018x}", st.local_model_key);
                            self.char_input_name = active_name.clone();
                            self.set_toast("Loaded active model into Custom Character form.", ACCENT_VIOLET);
                        }
                    }
                });
            });
        });

        ui.add_space(10.0);

        // 2. Interactive Character & NPC Catalog Browser (Scrollable List + Backward/Forward Navigation)
        let total_cat = self.ped_catalog.len();
        let male_count = self.ped_catalog.iter().filter(|e| e.sex == PedSex::Male).count();
        let female_count = self.ped_catalog.iter().filter(|e| e.sex == PedSex::Female).count();
        let has_sex_tags = male_count > 0 && female_count > 0;
        if !has_sex_tags && matches!(self.ped_filter, PedFilter::Male | PedFilter::Female) {
            self.ped_filter = if self.cfg.favorites.is_empty() { PedFilter::All } else { PedFilter::Favorites };
        }
        let fav_total = self.cfg.favorites.len();
        // Build unified rows `(1_based_num, model_key, sex, display_name, is_fav)` so Favorites
        // works immediately at startup even before the full engine ped catalog is exported.
        let browser_rows: Vec<(usize, u64, PedSex, String, bool)> = if self.ped_filter == PedFilter::Favorites {
            let q = self.ped_search.trim().to_ascii_lowercase();
            let q_num = q.strip_prefix('#').unwrap_or(&q);
            self.cfg
                .favorites
                .iter()
                .enumerate()
                .filter_map(|(i, fav)| {
                    let num = i + 1;
                    let sex = self
                        .ped_catalog
                        .iter()
                        .find(|e| e.model_key == fav.model_key)
                        .map_or(PedSex::Unknown, |e| e.sex);
                    if !q.is_empty() {
                        let hex_str = format!("{:#018x}", fav.model_key);
                        let ok = fav.name.to_ascii_lowercase().contains(&q)
                            || num.to_string().contains(q_num)
                            || hex_str.contains(&q);
                        if !ok {
                            return None;
                        }
                    }
                    Some((num, fav.model_key, sex, fav.name.clone(), true))
                })
                .collect()
        } else {
            let filtered = filter_ped_catalog(&self.ped_catalog, &self.cfg.favorites, self.ped_filter, &self.ped_search);
            filtered
                .into_iter()
                .map(|cat_pos| {
                    let e = self.ped_catalog[cat_pos];
                    let fav = self.cfg.favorites.iter().find(|f| f.model_key == e.model_key);
                    let name = fav.map(|f| f.name.clone()).unwrap_or_else(|| format!("NPC #{}", e.index));
                    (e.index, e.model_key, e.sex, name, fav.is_some())
                })
                .collect()
        };
        let active_row_pos = browser_rows.iter().position(|r| r.1 == st.local_model_key);

        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                theme::section_header(
                    ui,
                    "Character & NPC Browser",
                    Some("Step backward/forward, jump +/-10, roll random, filter, or click any character directly from the scrollable list (camera stays locked on switch; also in-game via F1)."),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Refresh").on_hover_text("Reload the discovered engine ped list from disk").clicked() {
                        self.refresh_ped_catalog(true);
                        self.sync_ped_roster_file();
                        self.set_toast(format!("Catalog refreshed ({} engine NPCs, {} roster)", self.ped_catalog.len(), self.cfg.favorites.len()), ACCENT_BLUE);
                    }
                    let count_lbl = if self.ped_filter == PedFilter::Favorites {
                        format!("{}/{fav_total} roster", browser_rows.len())
                    } else if total_cat > 0 {
                        format!("{}/{total_cat} NPCs", browser_rows.len())
                    } else {
                        "Waiting for game scan...".to_owned()
                    };
                    theme::status_pill(ui, &count_lbl, if !browser_rows.is_empty() { ACCENT_BLUE } else { STATUS_GRAY }, false);
                });
            });
            ui.add_space(8.0);

            // 2.0 Safe RC5 Identity Notice (never touches saves, money, or logical role).
            theme::subcard_frame().show(ui, |ui| {
                if is_extra_role {
                    ui.label(
                        RichText::new("3rd/4th Extra Player Slot (Any): locally keeps your real story protagonist (100% Phone, Melee, Wallet & Weapons, zero crashes) while remote peers render you as a verified non-protagonist civilian NPC.")
                            .small()
                            .color(ACCENT_BLUE),
                    );
                } else {
                    ui.label(
                        RichText::new("Primary/Secondary keep their real story protagonist identity (100% Phone, Melee, Wallet & Missions). Local non-protagonist NPC swaps are disabled in RC5 for crash safety. For clothing & hair, use the in-game F1 -> LOOK Co-op Wardrobe; the browser below remains available for Test Bot models.")
                            .small()
                            .color(TEXT_SECONDARY),
                    );
                }
            });
            ui.add_space(8.0);

            // 2a. Backward / Forward / +/-10 / Random / Adopt Nearby Navigation Bar
            theme::subcard_frame().show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(can_npc_swap, |ui| {
                        if ui
                            .add_sized([0.0, 32.0], egui::Button::new("« -10"))
                            .on_hover_text("Jump 10 characters backward in the current list")
                            .clicked()
                        {
                            self.step_browser_rows(&browser_rows, st.local_model_key, -10);
                        }
                        if theme::tinted_button(ui, "◀ Prev", ACCENT_BLUE, Vec2::new(0.0, 32.0))
                            .on_hover_text("Step 1 character backward")
                            .clicked()
                        {
                            self.step_browser_rows(&browser_rows, st.local_model_key, -1);
                        }

                        let pos_label = if let Some(ri) = active_row_pos {
                            format!("#{} / {}", ri + 1, browser_rows.len())
                        } else if !browser_rows.is_empty() {
                            format!("#{} / {}", self.ped_cursor.min(browser_rows.len() - 1) + 1, browser_rows.len())
                        } else {
                            "Live".to_owned()
                        };
                        theme::status_pill(ui, &pos_label, ACCENT_VIOLET, false);

                        if theme::tinted_button(ui, "Next ▶", ACCENT_BLUE, Vec2::new(0.0, 32.0))
                            .on_hover_text("Step 1 character forward")
                            .clicked()
                        {
                            self.step_browser_rows(&browser_rows, st.local_model_key, 1);
                        }
                        if ui
                            .add_sized([0.0, 32.0], egui::Button::new("+10 »"))
                            .on_hover_text("Jump 10 characters forward in the current list")
                            .clicked()
                        {
                            self.step_browser_rows(&browser_rows, st.local_model_key, 10);
                        }
                        if theme::tinted_button(ui, "Random", ACCENT_GREEN, Vec2::new(0.0, 32.0))
                            .on_hover_text("Pick a random character from the current list")
                            .clicked()
                        {
                            self.step_browser_rows(&browser_rows, st.local_model_key, 0);
                        }
                        ui.separator();
                        if theme::tinted_button(ui, "Adopt Nearby (25 m)", ACCENT_VIOLET, Vec2::new(0.0, 32.0))
                            .on_hover_text("Become the closest living human NPC standing within 25 m of you")
                            .clicked()
                        {
                            self.send_sandbox_cmd(
                                ipc_sandbox::CMD_SET_CHARACTER,
                                ipc_sandbox::MODEL_CAPTURE_NEAREST,
                                "Adopting nearest NPC character within 25 m...",
                            );
                        }
                    });
                    if !can_switch_live {
                        ui.label(RichText::new("Attach to a live session for protagonist switching or inspect models for Test Bot.").small().color(TEXT_MUTED));
                    } else if !can_npc_swap {
                        ui.label(RichText::new("Local NPC swaps are disabled in RC5 (safe mode). Use F1 -> LOOK for clothing/hair or 'Set Bot' below.").small().color(ACCENT_AMBER));
                    }
                });
            });

            ui.add_space(8.0);

            // 2b. Filter Pills & Live Search
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut self.ped_filter, PedFilter::Favorites, format!("Story / Favorites ({fav_total})"));
                ui.selectable_value(&mut self.ped_filter, PedFilter::All, format!("All Engine NPCs ({total_cat})"));
                if has_sex_tags {
                    ui.selectable_value(&mut self.ped_filter, PedFilter::Male, format!("Male ({male_count})"));
                    ui.selectable_value(&mut self.ped_filter, PedFilter::Female, format!("Female ({female_count})"));
                }
                ui.add_space(8.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.ped_search)
                        .hint_text("Search #num, name, or hex...")
                        .desired_width(210.0),
                );
                if !self.ped_search.is_empty() && ui.small_button("✕").clicked() {
                    self.ped_search.clear();
                }
            });

            // 2c. Recent History Strip (quick jump back to recently tried characters)
            if !self.recent_characters.is_empty() {
                ui.add_space(6.0);
                let recents = self.recent_characters.clone();
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Recent:").small().strong().color(TEXT_MUTED));
                    for key in recents {
                        let lbl = self
                            .cfg
                            .favorites
                            .iter()
                            .find(|f| f.model_key == key)
                            .map(|f| f.name.clone())
                            .or_else(|| self.ped_catalog.iter().find(|e| e.model_key == key).map(|e| format!("#{}", e.index)))
                            .unwrap_or_else(|| format!("{:#06x}", (key & 0xffff) as u16));
                        let is_cur = st.local_model_key == key;
                        let is_story = key == PRIMARY_MODEL_KEY || key == SECONDARY_MODEL_KEY;
                        let recent_ok = can_switch_live && !is_extra_role && is_story;
                        ui.add_enabled_ui(recent_ok, |ui| {
                            if ui.selectable_label(is_cur, RichText::new(&lbl).small()).clicked() {
                                self.record_recent_character(key);
                                self.send_sandbox_cmd(ipc_sandbox::CMD_SET_CHARACTER, key, format!("Switching to {lbl}..."));
                            }
                        });
                    }
                });
            }

            ui.add_space(8.0);

            // 2d. Virtualized Scrollable List
            if browser_rows.is_empty() {
                theme::subcard_frame().show(ui, |ui| {
                    let msg = if self.ped_filter != PedFilter::Favorites && total_cat == 0 {
                        "Enter the game once and wait for the world to load: the DLL automatically exports every verified playable engine NPC here so you can browse, filter, and click them directly."
                    } else {
                        "No characters match the current filter or search."
                    };
                    ui.label(RichText::new(msg).small().color(TEXT_MUTED));
                });
            } else {
                let row_h = 34.0;
                let mut click_play: Option<usize> = None;
                let mut click_bot: Option<(u64, String)> = None;
                let mut click_fav: Option<(String, u64)> = None;
                let mut click_edit: Option<(String, u64)> = None;

                egui::Frame::new()
                    .fill(BG_SUBCARD)
                    .stroke(Stroke::new(1.0, BORDER_HAIRLINE))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("npc_catalog_scroll")
                            .max_height(310.0)
                            .auto_shrink([false, false])
                            .show_rows(ui, row_h, browser_rows.len(), |ui, row_range| {
                                for vis_i in row_range {
                                    let (display_num, model_key, sex, ref display_name, is_fav) = browser_rows[vis_i];
                                    let is_active = st.local_model_key == model_key;
                                    let is_bot = self.cfg.bot_model_key == model_key;

                                    let fill = if is_active {
                                        ACCENT_GREEN.linear_multiply(0.14)
                                    } else if vis_i == self.ped_cursor {
                                        ACCENT_BLUE.linear_multiply(0.08)
                                    } else if vis_i % 2 == 1 {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 4)
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    let stroke = if is_active {
                                        Stroke::new(1.0, ACCENT_GREEN)
                                    } else {
                                        Stroke::NONE
                                    };

                                    egui::Frame::new()
                                        .fill(fill)
                                        .stroke(stroke)
                                        .corner_radius(CornerRadius::same(6))
                                        .inner_margin(Margin::symmetric(8, 4))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new(format!("#{:02}", display_num))
                                                        .small()
                                                        .monospace()
                                                        .strong()
                                                        .color(if is_active { ACCENT_GREEN } else { TEXT_MUTED }),
                                                );
                                                if sex != PedSex::Unknown {
                                                    theme::status_pill(ui, sex.tag(), sex.color(), false);
                                                }
                                                let row_is_story = model_key == PRIMARY_MODEL_KEY || model_key == SECONDARY_MODEL_KEY;
                                                let row_play_ok = can_switch_live && !is_extra_role && row_is_story;
                                                let name_resp = ui.add(
                                                    egui::Label::new(
                                                        RichText::new(display_name)
                                                            .strong()
                                                            .color(if is_active { TEXT_PRIMARY } else { TEXT_SECONDARY }),
                                                    )
                                                    .sense(egui::Sense::click()),
                                                );
                                                if name_resp.clicked() && row_play_ok {
                                                    click_play = Some(vis_i);
                                                }
                                                ui.label(
                                                    RichText::new(format!("{model_key:#018x}"))
                                                        .small()
                                                        .monospace()
                                                        .color(TEXT_MUTED),
                                                );
                                                if is_active {
                                                    theme::status_pill(ui, "Active", ACCENT_GREEN, false);
                                                }
                                                if is_bot {
                                                    theme::status_pill(ui, "Bot", ACCENT_BLUE, false);
                                                }

                                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                    let star = if is_fav { "★" } else { "☆" };
                                                    if ui
                                                        .small_button(RichText::new(star).color(if is_fav { ACCENT_AMBER } else { TEXT_MUTED }))
                                                        .on_hover_text(if is_fav { "Remove from favorites" } else { "Add to favorites" })
                                                        .clicked()
                                                    {
                                                        click_fav = Some((display_name.clone(), model_key));
                                                    }
                                                    if ui.small_button("Name").on_hover_text("Load into custom form to rename").clicked() {
                                                        click_edit = Some((display_name.clone(), model_key));
                                                    }
                                                    if ui.small_button("Bot").on_hover_text("Assign this character to the Test Bot").clicked() {
                                                        click_bot = Some((model_key, display_name.clone()));
                                                    }
                                                    ui.add_enabled_ui(row_play_ok, |ui| {
                                                        if theme::tinted_button(ui, "Play", ACCENT_BLUE, Vec2::ZERO).clicked() {
                                                            click_play = Some(vis_i);
                                                        }
                                                    });
                                                });
                                            });
                                        });
                                }
                            });
                    });

                if let Some(vis_i) = click_play {
                    self.switch_to_browser_entry(&browser_rows, vis_i);
                }
                if let Some((key, name)) = click_bot {
                    self.apply_bot_character(key, &name);
                }
                if let Some((name, key)) = click_fav {
                    self.toggle_favorite_character(&name, key);
                }
                if let Some((name, key)) = click_edit {
                    self.char_input_name = name;
                    self.char_input_model = format!("{key:#018x}");
                    self.set_toast("Loaded character into Custom form to rename.", ACCENT_VIOLET);
                }
            }
        });

        ui.add_space(10.0);

        // 3. Protagonist Role Cards
        theme::card_frame().show(ui, |ui| {
            theme::section_header(
                ui,
                "Story Protagonists & Co-op Role",
                Some("Choose your preferred protagonist role before starting a session, or swap directly in-game during free roam."),
            );
            ui.add_space(10.0);
            ui.columns(3, |cols| {
                let specs = [
                    (Role::Auto, "AU", "Auto (Recommended)", "Server assigns Primary or Secondary automatically", ACCENT_BLUE, None),
                    (Role::Primary, "P1", "Primary Protagonist", "Default main story protagonist", ACCENT_BLUE, Some(PRIMARY_MODEL_KEY)),
                    (Role::Secondary, "P2", "Secondary Protagonist", "Co-op partner protagonist (real story ped)", ACCENT_GREEN, Some(SECONDARY_MODEL_KEY)),
                ];
                for (idx, (role, initials, title, desc, accent, live_key)) in specs.into_iter().enumerate() {
                    let selected = self.cfg.role == role;
                    let border_col = if selected { accent } else { BORDER_HAIRLINE };
                    egui::Frame::new()
                        .fill(if selected { accent.linear_multiply(0.08) } else { BG_SUBCARD })
                        .stroke(Stroke::new(if selected { 1.4 } else { 1.0 }, border_col))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(&mut cols[idx], |ui| {
                            ui.horizontal(|ui| {
                                theme::avatar_badge(ui, initials, accent, 32.0);
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    ui.label(RichText::new(title).strong().color(TEXT_PRIMARY));
                                    ui.label(RichText::new(desc).small().color(TEXT_MUTED));
                                });
                            });
                            ui.add_space(8.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.add_enabled_ui(!running, |ui| {
                                    let lbl = if selected { "Default Role ✓" } else { "Set Default Role" };
                                    if ui.selectable_label(selected, RichText::new(lbl).small().strong()).clicked() {
                                        self.cfg.role = role;
                                        self.mark_dirty();
                                    }
                                });
                                if let Some(key) = live_key {
                                    ui.add_enabled_ui(can_switch_live && !is_extra_role, |ui| {
                                        if theme::tinted_button(ui, "Play Now", accent, Vec2::ZERO)
                                            .on_disabled_hover_text("Extra (3rd/4th) player slots keep their native protagonist locally and render remotely as civilian NPCs")
                                            .clicked()
                                        {
                                            self.send_sandbox_cmd(
                                                ipc_sandbox::CMD_SET_CHARACTER,
                                                key,
                                                format!("Switching to {title}..."),
                                            );
                                        }
                                    });
                                }
                            });
                        });
                }
            });
        });

        ui.add_space(10.0);

        // 4. Custom Asset Name / 64-bit Hex Key Form
        theme::card_frame().show(ui, |ui| {
            theme::section_header(
                ui,
                "Custom Name or 64-bit Model Key",
                Some("Name and save any catalog NPC, or type an asset name (hashed via MurmurHash3) / 64-bit hex key directly."),
            );
            ui.add_space(8.0);

            // Custom Name / Model Key input with live MurmurHash3 preview
            let parsed_key = parse_model_key(&self.char_input_model);
            theme::subcard_frame().show(ui, |ui| {
                ui.label(RichText::new("By Asset Name or 64-bit Hex Key").small().strong().color(TEXT_SECONDARY));
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Label").small().color(TEXT_MUTED));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.char_input_name)
                            .hint_text("Display name (e.g. Story Ally)")
                            .desired_width(175.0),
                    );
                    ui.label(RichText::new("Model / Key").small().color(TEXT_MUTED));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.char_input_model)
                            .hint_text("asset_name or 0x6b13b6b43f959856")
                            .desired_width(230.0),
                    );
                });
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if let Some(key) = parsed_key {
                        ui.label(RichText::new(format!("Resolved Key: {key:#018x}")).small().monospace().color(ACCENT_GREEN));
                    } else if !self.char_input_model.trim().is_empty() {
                        ui.label(RichText::new("Invalid hex key").small().color(ACCENT_RED));
                    } else {
                        ui.label(RichText::new("Type any asset name (hashed via MurmurHash3) or paste a 64-bit hex key.").small().color(TEXT_MUTED));
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let can_save = parsed_key.is_some();
                        if ui.add_enabled(can_save, egui::Button::new("Save Favorite")).clicked()
                            && let Some(key) = parsed_key
                        {
                            let lbl = if self.char_input_name.trim().is_empty() {
                                self.char_input_model.trim().to_owned()
                            } else {
                                self.char_input_name.trim().to_owned()
                            };
                            self.save_favorite_character(&lbl, key);
                        }
                        if ui.add_enabled(can_save, egui::Button::new("Apply to Test Bot")).clicked()
                            && let Some(key) = parsed_key
                        {
                            let lbl = if self.char_input_name.trim().is_empty() {
                                format!("{key:#018x}")
                            } else {
                                self.char_input_name.trim().to_owned()
                            };
                            self.apply_bot_character(key, &lbl);
                        }
                        let custom_is_story = parsed_key.is_some_and(|k| k == PRIMARY_MODEL_KEY || k == SECONDARY_MODEL_KEY);
                        let apply_me_ok = can_switch_live && !is_extra_role && custom_is_story;
                        ui.add_enabled_ui(apply_me_ok, |ui| {
                            if theme::tinted_button(ui, "Apply to Me", ACCENT_GREEN, Vec2::ZERO).clicked()
                                && let Some(key) = parsed_key
                            {
                                self.send_sandbox_cmd(
                                    ipc_sandbox::CMD_SET_CHARACTER,
                                    key,
                                    format!("Switching local character to {key:#018x}..."),
                                );
                            }
                        });
                    });
                });
            });
        });

        ui.add_space(10.0);

        // 4. Saved Favorites Roster
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                theme::section_header(
                    ui,
                    "Saved Character Roster",
                    Some("Your personal favorites saved in larp-coop-launcher.ini — 1-click swap for you or the Test Bot."),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let bot_lbl = if self.cfg.bot_model_key == 0 {
                        "Test Bot: Auto Role".to_owned()
                    } else {
                        let (bn, _, _) = describe_character_key(self.cfg.bot_model_key, &self.cfg.favorites);
                        format!("Test Bot: {bn}")
                    };
                    theme::status_pill(ui, &bot_lbl, ACCENT_BLUE, false);
                    if self.cfg.bot_model_key != 0 && ui.small_button("Reset Bot to Auto").clicked() {
                        self.apply_bot_character(0, "Auto Role");
                    }
                });
            });

            ui.add_space(8.0);
            if self.cfg.favorites.is_empty() {
                theme::subcard_frame().show(ui, |ui| {
                    ui.label(
                        RichText::new(
                            "No saved characters yet. Tip: walk up to any story NPC in-game, click 'Adopt Nearby NPC', then click 'Use Current in Save Form' -> 'Save Favorite' to build your roster.",
                        )
                        .small()
                        .color(TEXT_MUTED),
                    );
                });
            } else {
                let favs = self.cfg.favorites.clone();
                let mut remove_idx: Option<usize> = None;
                for (idx, fav) in favs.iter().enumerate() {
                    if idx > 0 {
                        ui.add_space(5.0);
                    }
                    let is_active = st.local_model_key == fav.model_key;
                    let is_bot = self.cfg.bot_model_key == fav.model_key;
                    egui::Frame::new()
                        .fill(if is_active { ACCENT_VIOLET.linear_multiply(0.10) } else { BG_SUBCARD })
                        .stroke(Stroke::new(1.0, if is_active { ACCENT_VIOLET } else { BORDER_HAIRLINE }))
                        .corner_radius(CornerRadius::same(9))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                theme::avatar_badge(ui, &initials_of(&fav.name), ACCENT_VIOLET, 30.0);
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new(&fav.name).strong().color(TEXT_PRIMARY));
                                        if is_active {
                                            theme::status_pill(ui, "Active", ACCENT_GREEN, false);
                                        }
                                        if is_bot {
                                            theme::status_pill(ui, "Bot", ACCENT_BLUE, false);
                                        }
                                    });
                                    ui.label(RichText::new(format!("{:#018x}", fav.model_key)).small().monospace().color(TEXT_MUTED));
                                });
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("Remove").clicked() {
                                        remove_idx = Some(idx);
                                    }
                                    if ui.small_button("Set Bot").clicked() {
                                        self.apply_bot_character(fav.model_key, &fav.name);
                                    }
                                    let fav_is_story = fav.model_key == PRIMARY_MODEL_KEY || fav.model_key == SECONDARY_MODEL_KEY;
                                    let fav_play_ok = can_switch_live && !is_extra_role && fav_is_story;
                                    ui.add_enabled_ui(fav_play_ok, |ui| {
                                        if theme::tinted_button(ui, "Play As", ACCENT_VIOLET, Vec2::ZERO).clicked() {
                                            self.send_sandbox_cmd(
                                                ipc_sandbox::CMD_SET_CHARACTER,
                                                fav.model_key,
                                                format!("Switching to {}...", fav.name),
                                            );
                                        }
                                    });
                                });
                            });
                        });
                }
                if let Some(i) = remove_idx {
                    let removed = self.cfg.favorites.remove(i);
                    self.mark_dirty();
                    self.sync_ped_roster_file();
                    self.set_toast(format!("Removed '{}' from roster.", removed.name), STATUS_GRAY);
                }
            }
        });
    }

    // ---- View 5: Settings ----

    fn render_mod_card(&mut self, ui: &mut egui::Ui) {
        if self.cfg.mode == Mode::DedicatedServer {
            return;
        }
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                theme::section_header(ui, "Game Folder & Mod DLL", None);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (badge_text, badge_col) = match &self.dll_status {
                        DllStatus::InstalledUpToDate { hash, version, .. } => {
                            let tag = version.as_deref().map_or_else(|| hash[..10].to_owned(), |v| format!("v{v}"));
                            (format!("Installed & Up to date ({tag})"), ACCENT_GREEN)
                        }
                        DllStatus::UpdateAvailable { installed_version, bundled_version, .. } => {
                            let from = installed_version.as_deref().map_or_else(|| "older".to_owned(), |v| format!("v{v}"));
                            let to = bundled_version.as_deref().map_or_else(|| "latest".to_owned(), |v| format!("v{v}"));
                            (format!("Update available ({from} → {to})"), ACCENT_AMBER)
                        }
                        DllStatus::NotInstalled { .. } => ("Not installed".into(), ACCENT_RED),
                        DllStatus::BundledMissing => ("Bundled DLL missing (check antivirus)".into(), ACCENT_AMBER),
                        DllStatus::NoLarpFolder => ("Select game folder".into(), STATUS_GRAY),
                    };
                    theme::status_pill(ui, &badge_text, badge_col, true);
                });
            });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let changed = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.cfg.larp_folder)
                            .hint_text("Path to folder containing larp.exe / vodka.exe / play.sh")
                            .desired_width((ui.available_width() - 185.0).max(160.0)),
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

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                let can_install = matches!(
                    self.dll_status,
                    DllStatus::NotInstalled { .. } | DllStatus::UpdateAvailable { .. } | DllStatus::InstalledUpToDate { .. }
                );
                let install_label = match self.dll_status {
                    DllStatus::UpdateAvailable { .. } => "Update Mod DLL",
                    DllStatus::InstalledUpToDate { .. } => "Reinstall Mod DLL",
                    _ => "Install Mod DLL",
                };
                ui.add_enabled_ui(can_install, |ui| {
                    if theme::tinted_button(ui, install_label, ACCENT_GREEN, Vec2::ZERO).clicked() {
                        self.install_mod();
                    }
                });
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
                ui.add_space(8.0);
                let names: Vec<String> = self
                    .conflicting_mods
                    .iter()
                    .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .collect();
                theme::subcard_frame().show(ui, |ui| {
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
                        if theme::tinted_button(ui, "Disable Other Mods", ACCENT_AMBER, Vec2::ZERO).clicked() {
                            self.disable_other_mods();
                        }
                        ui.checkbox(&mut self.auto_disable_conflicts, RichText::new("Auto-disable on Launch").small());
                    });
                });
            } else if !self.disabled_mods.is_empty() {
                ui.add_space(6.0);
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

            let saves_check = self.saves_check.clone();
            if !matches!(saves_check, mod_files::SavesCheck::NoLarpFolder) {
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);
                let game_live = self.ipc.status().game_live;
                let has_backup = self.has_solo_backup;
                let marker = self.sync_marker_cache.clone();

                ui.label(RichText::new("Campaign Save Sync").strong().color(TEXT_PRIMARY));
                ui.add_space(4.0);
                match saves_check {
                    mod_files::SavesCheck::RecoveryRequired(rec) => {
                        ui.label(RichText::new(rec.summary()).small().strong().color(ACCENT_RED));
                    }
                    mod_files::SavesCheck::InvalidTarget { link_path, missing_active } => {
                        let msg = if missing_active {
                            format!("Active saves path {} is broken or missing; fix before launching.", link_path.display())
                        } else {
                            format!("Linked saves path {} contains unexpected files; automated save sync is disabled.", link_path.display())
                        };
                        ui.label(RichText::new(msg).small().color(ACCENT_AMBER));
                    }
                    mod_files::SavesCheck::Ready { active_dir: saves_dir } => {
                        ui.horizontal_wrapped(|ui| match self.cfg.mode {
                            Mode::HostPlay => {
                                let status_txt = if saves_dir.is_dir() {
                                    "Host save shared automatically with Guests on the session port."
                                } else {
                                    "No local saves folder yet (play once to create)."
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
                        });
                    }
                    mod_files::SavesCheck::NoLarpFolder => {}
                }

                if let Some((note, col)) = &self.save_sync_note {
                    ui.add_space(4.0);
                    ui.label(RichText::new(note).small().color(*col));
                } else if let Some(m) = marker {
                    ui.add_space(4.0);
                    let backup_info = if has_backup { "Solo backup protected · " } else { "" };
                    ui.label(RichText::new(format!("{backup_info}Active synced save: {m}")).small().color(ACCENT_GREEN));
                } else if has_backup {
                    ui.add_space(4.0);
                    ui.label(RichText::new("Solo save backup present (saves.solo-backup).").small().color(ACCENT_BLUE));
                }
            }
        });
    }

    fn render_advanced(&mut self, ui: &mut egui::Ui, running: bool) {
        theme::card_frame().show(ui, |ui| {
            theme::section_header(
                ui,
                "Subsystem Switches & IPC",
                Some("Toggle individual co-op subsystems before starting a session."),
            );
            ui.add_space(8.0);
            ui.add_enabled_ui(!running, |ui| {
                let t = &mut self.cfg.toggles;
                let mut changed = false;
                egui::Grid::new("toggles_grid").num_columns(2).spacing([28.0, 6.0]).show(ui, |ui| {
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
                    changed |= ui.checkbox(&mut t.vehicles, "Shared Vehicles & Ownership").changed();
                    ui.end_row();
                    changed |= ui.checkbox(&mut t.combat, "Combat & Impacts").changed();
                    changed |= ui.checkbox(&mut t.revive, "Co-op Revive").changed();
                    ui.end_row();
                    changed |= ui.checkbox(&mut t.shared_wanted, "Shared Party Wanted Level").changed();
                    changed |= ui.checkbox(&mut t.open_world, "Open World (OneSync Traffic & NPCs)").changed();
                    ui.end_row();
                    changed |= ui.checkbox(&mut t.police_ai, "Police AI (Synced Cruisers & Officers)").changed();
                    changed |= ui.checkbox(&mut t.mission_wingman, "Mission Wingman (Hostile Sync)").changed();
                    ui.end_row();
                });

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("IPC File").small().color(TEXT_SECONDARY));
                    let mut default_cfg = self.cfg.clone();
                    default_cfg.ipc_path.clear();
                    let ipc_hint = config::effective_ipc_path(&default_cfg).to_string_lossy().into_owned();
                    if ui
                        .add(egui::TextEdit::singleline(&mut self.cfg.ipc_path).hint_text(ipc_hint).desired_width(360.0))
                        .changed()
                    {
                        changed = true;
                    }
                    if ui.button("Reset Defaults").clicked() {
                        self.cfg.toggles = FeatureToggles::default();
                        self.cfg.pop_profile = coop_proto::PopProfile::Full;
                        self.legacy_pop_profile_notice = None;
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
    }

    // ---- View 6: Logs & Diagnostics ----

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
        theme::card_frame().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (tab, label) in [
                    (LogView::Session, "Server / Client"),
                    (LogView::Game, "Game Log"),
                    (LogView::Crash, "Crash Log"),
                ] {
                    let selected = self.log_view == tab;
                    let btn = egui::Button::new(
                        RichText::new(label)
                            .strong()
                            .color(if selected { Color32::BLACK } else { TEXT_PRIMARY }),
                    )
                    .fill(if selected { ACCENT_BLUE } else { BG_SURFACE })
                    .stroke(Stroke::new(1.0, if selected { ACCENT_BLUE } else { BORDER_SUBTLE }))
                    .corner_radius(CornerRadius::same(7));
                    if ui.add(btn).clicked() {
                        self.log_view = tab;
                        if matches!(tab, LogView::Game | LogView::Crash) {
                            self.refresh_file_logs();
                        }
                    }
                }

                ui.add_space(6.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.log_filter)
                        .hint_text("Filter log lines...")
                        .desired_width(170.0),
                );
                if !self.log_filter.is_empty() && ui.small_button("×").clicked() {
                    self.log_filter.clear();
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("Report Bug")
                        .on_hover_text("Exports sanitized logs (.zip including crash & server logs) and opens a GitHub issue")
                        .clicked()
                    {
                        self.report_bug(ui.ctx());
                    }
                    if theme::tinted_button(ui, "Export ZIP", ACCENT_BLUE, Vec2::ZERO)
                        .on_hover_text("Bundles server.log, client.log, larp-coop.log, larp-coop-crash.log, and IPC status into a .zip")
                        .clicked()
                    {
                        self.export_logs(ui.ctx());
                    }
                    if ui.button("Copy").clicked() {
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

            ui.add_space(8.0);
            let raw_content = match self.log_view {
                LogView::Session => {
                    let t = self.procs.logs_text();
                    if t.is_empty() {
                        format!(
                            "Idle. IPC v{} file ({} B): {}\nChoose a mode in the Play section and click Start.\n",
                            coop_ipc::VERSION,
                            coop_ipc::FILE_SIZE,
                            self.ipc.path().display()
                        )
                    } else {
                        t
                    }
                }
                LogView::Game => self.game_log_cache.clone(),
                LogView::Crash => self.crash_log_cache.clone(),
            };
            let content = filter_log_lines(&raw_content, &self.log_filter);

            egui::Frame::new()
                .fill(BG_TERMINAL)
                .stroke(Stroke::new(1.0, BORDER_HAIRLINE))
                .corner_radius(CornerRadius::same(9))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    let avail = if ui.available_height().is_finite() {
                        ui.available_height().max(420.0)
                    } else {
                        460.0
                    };
                    egui::ScrollArea::vertical()
                        .id_salt(("log_scroll", self.log_view as u8))
                        .stick_to_bottom(self.log_filter.trim().is_empty())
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

    // ---- View 3: World & Activities ----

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

        theme::card_frame().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                theme::section_header(
                    ui,
                    "Co-op Trainer & World Controls",
                    Some("Authoritative time & weather sync to all players; spawned vehicles register as shared vehicles. Press F1 in-game for the overlay."),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if can_sandbox {
                        theme::status_pill(ui, "Game Attached", ACCENT_BLUE, true);
                    } else {
                        theme::status_pill(ui, "Waiting for Game DLL", ACCENT_AMBER, false);
                    }
                    if can_world {
                        let clock_txt = if st.world_valid {
                            format!("Server {:02}:{:02}", st.world_clock_hour, st.world_clock_min)
                        } else {
                            "Server Synced".to_owned()
                        };
                        theme::status_pill(ui, &clock_txt, ACCENT_GREEN, true);
                    }
                });
            });

            ui.add_space(10.0);

            // 2-column Clock & Weather row
            ui.columns(2, |cols| {
                theme::subcard_frame().show(&mut cols[0], |ui| {
                    ui.label(RichText::new("Authoritative Clock").small().strong().color(ACCENT_BLUE));
                    ui.add_space(6.0);
                    ui.add_enabled_ui(can_world, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            for (lbl, h, m) in [
                                ("Dawn 06:30", 6u8, 30u8),
                                ("Noon 12:30", 12u8, 30u8),
                                ("Sunset 19:30", 19u8, 30u8),
                                ("Night 00:00", 0u8, 0u8),
                            ] {
                                if ui.button(lbl).clicked() {
                                    self.trainer_hour = h;
                                    self.send_world_override(Some(h), Some(m), None, None, format!("Server time set to {h:02}:{m:02}"));
                                }
                            }
                        });
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.add(egui::Slider::new(&mut self.trainer_hour, 0..=23).suffix(":00"));
                            if ui.button("Apply").clicked() {
                                let h = self.trainer_hour;
                                self.send_world_override(Some(h), Some(0), None, None, format!("Server time set to {h:02}:00"));
                            }
                            if ui.checkbox(&mut self.trainer_freeze_clock, "Freeze").changed() {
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

                theme::subcard_frame().show(&mut cols[1], |ui| {
                    ui.label(RichText::new("Authoritative Weather").small().strong().color(ACCENT_BLUE));
                    ui.add_space(6.0);
                    ui.add_enabled_ui(can_world, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            for (label, key) in TRAINER_WEATHERS {
                                if ui.button(label).clicked() {
                                    let hash = joaat(key);
                                    self.send_world_override(None, None, None, Some(hash), format!("Server weather -> {label} ({hash:#010x})"));
                                }
                            }
                        });
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut self.trainer_custom_weather).desired_width(120.0).hint_text("Hex 0x36a83d84"));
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
            });

            ui.add_space(8.0);

            // Shared Vehicle Spawner
            theme::subcard_frame().show(ui, |ui| {
                ui.label(RichText::new("Spawn Shared Vehicle (Synced to All Players)").small().strong().color(ACCENT_GREEN));
                ui.add_space(6.0);
                ui.add_enabled_ui(can_sandbox, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (label, kind, model) in TRAINER_VEHICLES {
                            let tip = if model == ipc_sandbox::MODEL_ANY_HELI {
                                "Discovers and cycles verified build 1.0.2.1 helicopter models from the live title registry; spawns 9.5 m ahead as a shared vehicle".to_string()
                            } else {
                                format!("Verified build 1.0.2.1 model {model:#x}; spawns ahead and registers as a shared vehicle")
                            };
                            if ui.button(format!("{label}  ·  {kind}")).on_hover_text(tip).clicked() {
                                let toast = if model == ipc_sandbox::MODEL_ANY_HELI {
                                    "Spawning next verified shared helicopter ahead...".to_string()
                                } else {
                                    format!("Spawning shared {label} ({model:#x}) ahead...")
                                };
                                self.send_sandbox_cmd(ipc_sandbox::CMD_SPAWN_VEHICLE, model, toast);
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Custom 64-bit Model Hash:").small().color(TEXT_MUTED));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.trainer_custom_vehicle)
                                .desired_width(190.0)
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

            ui.add_space(8.0);

            // Quick Utilities & Session Toggles
            theme::subcard_frame().show(ui, |ui| {
                ui.label(RichText::new("Quick Utilities & Session Options").small().strong().color(ACCENT_AMBER));
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(can_sandbox, |ui| {
                        if theme::tinted_button(ui, "Heal & Clear Wanted", ACCENT_GREEN, Vec2::ZERO)
                            .on_hover_text("Restores full player health, repairs your current vehicle if seated, and clears local & party wanted stars")
                            .clicked()
                        {
                            self.send_sandbox_cmd(
                                ipc_sandbox::CMD_HEAL_CLEAR_WANTED,
                                0,
                                "Healed player, repaired vehicle, and cleared wanted stars",
                            );
                        }
                        if theme::tinted_button(ui, "Teleport to Waypoint", ACCENT_BLUE, Vec2::ZERO)
                            .on_hover_text("Warps you (and your vehicle if driving) to the active map waypoint with ground-collision streaming")
                            .clicked()
                        {
                            self.send_sandbox_cmd(
                                ipc_sandbox::CMD_TELEPORT_WAYPOINT,
                                0,
                                "Teleporting to active map waypoint...",
                            );
                        }
                        if theme::tinted_button(ui, "TP to Teammate", ACCENT_BLUE, Vec2::ZERO)
                            .on_hover_text("Warps beside your teammate (or directly into a free passenger seat if they are driving)")
                            .clicked()
                        {
                            self.send_sandbox_cmd(
                                ipc_sandbox::CMD_TELEPORT_TEAMMATE,
                                0,
                                "Teleporting to teammate...",
                            );
                        }
                        if theme::tinted_button(ui, "Resync Co-op", ACCENT_AMBER, Vec2::ZERO)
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

                    ui.separator();

                    ui.add_enabled_ui(can_world, |ui| {
                        let ff_label = if st.friendly_fire { "Friendly Fire: ON" } else { "Friendly Fire: OFF" };
                        let ff_col = if st.friendly_fire { ACCENT_RED } else { ACCENT_GREEN };
                        if theme::tinted_button(ui, ff_label, ff_col, Vec2::ZERO)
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
                        let np_col = if st.nameplates_enabled { ACCENT_GREEN } else { STATUS_GRAY };
                        if theme::tinted_button(ui, np_label, np_col, Vec2::ZERO)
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
            .corner_radius(CornerRadius::same(9))
            .inner_margin(Margin::symmetric(12, 10))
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
                    ui.label(RichText::new(format!("Timer {}", sb.timer_mm_ss)).monospace().strong().color(sb.badge_color));
                    ui.separator();
                    ui.label(RichText::new(format!("Score {}", sb.score)).monospace().strong().color(TEXT_PRIMARY));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let abort_btn = egui::Button::new(
                            RichText::new("Stop / Abort Activity")
                                .small()
                                .strong()
                                .color(if sb.can_abort && can_cmd { Color32::WHITE } else { TEXT_MUTED }),
                        )
                        .fill(if sb.can_abort && can_cmd { ACCENT_RED } else { BG_TERMINAL })
                        .stroke(Stroke::new(1.0, if sb.can_abort && can_cmd { ACCENT_RED } else { BORDER_SUBTLE }))
                        .corner_radius(CornerRadius::same(6));
                        if ui
                            .add_enabled(can_cmd && sb.can_abort, abort_btn)
                            .on_hover_text("Immediately cancels the current warmup or active co-op activity for the party")
                            .clicked()
                        {
                            self.send_activity_cmd(activity::ACTION_STOP, activity::KIND_NONE, 0, "Stopped co-op activity");
                        }
                    });
                });

                ui.add_space(6.0);
                let progress = (f32::from(sb.progress_pct) / 100.0).clamp(0.0, 1.0);
                let bar = egui::ProgressBar::new(progress)
                    .fill(sb.badge_color)
                    .text(format!("{}%", sb.progress_pct))
                    .desired_height(16.0);
                ui.add(bar);

                ui.add_space(5.0);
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

        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                theme::section_header(
                    ui,
                    "Co-op Activities",
                    Some("Shared party challenges synced across all players & in-game HUD."),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if can_cmd {
                        theme::status_pill(ui, "Party Ready", ACCENT_GREEN, true);
                    } else {
                        theme::status_pill(ui, "Connect Session to Start", STATUS_GRAY, false);
                    }
                });
            });

            if let Some(sb) = &scoreboard {
                ui.add_space(8.0);
                self.render_activity_scoreboard_banner(ui, sb, can_cmd);
            }

            ui.add_space(10.0);
            ui.columns(3, |cols| {
                for (idx, guide) in ACTIVITY_GUIDES.iter().enumerate() {
                    let is_this_running = is_activity_abortable(st.activity_state) && st.activity_kind == guide.kind;
                    egui::Frame::new()
                        .fill(if is_this_running { ACCENT_BLUE.linear_multiply(0.10) } else { BG_SUBCARD })
                        .stroke(Stroke::new(if is_this_running { 1.4 } else { 1.0 }, if is_this_running { ACCENT_BLUE } else { BORDER_HAIRLINE }))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(&mut cols[idx], |ui| {
                            ui.label(RichText::new(guide.title).strong().color(ACCENT_BLUE));
                            ui.add_space(4.0);
                            ui.label(RichText::new(guide.description).small().color(TEXT_MUTED));
                            ui.add_space(8.0);
                            ui.add_enabled_ui(can_cmd, |ui| {
                                let resp = if is_this_running {
                                    theme::solid_button(ui, guide.button_label, ACCENT_BLUE, Color32::BLACK, Vec2::new(ui.available_width(), 30.0))
                                } else {
                                    theme::tinted_button(ui, guide.button_label, ACCENT_BLUE, Vec2::new(ui.available_width(), 30.0))
                                };
                                if resp.clicked() {
                                    self.send_activity_cmd(activity::ACTION_START, guide.kind, guide.param, guide.toast_label);
                                }
                            });
                        });
                }
            });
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

    // ---- View 4: Test Bot ----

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

    fn render_test_bot(&mut self, ui: &mut egui::Ui) {
        let st = self.bot.status();
        self.dpad_input = BotKeyboardInput::default();
        self.bot_speed_slider = st.cruise_speed_ms;

        // Top control bar
        ui.horizontal_wrapped(|ui| {
            if st.running {
                if theme::solid_button(ui, "Stop Test Bot", ACCENT_RED, Color32::WHITE, Vec2::new(136.0, 32.0)).clicked() {
                    self.bot.stop();
                }
            } else if theme::solid_button(ui, "Start Test Bot", ACCENT_GREEN, Color32::BLACK, Vec2::new(136.0, 32.0)).clicked() {
                self.start_test_bot();
            }

            let is_bot_target = st.gamepad_target == GamepadTarget::Bot;
            let (gp_lbl, gp_col) = if is_bot_target {
                ("Gamepad: Bot (Player Muted)", ACCENT_AMBER)
            } else {
                ("Gamepad: Player", ACCENT_BLUE)
            };
            ui.add_enabled_ui(st.running, |ui| {
                if theme::tinted_button(ui, gp_lbl, gp_col, Vec2::new(0.0, 32.0))
                    .on_hover_text("Exclusive 1-gamepad toggle: Hold Back/Select + press RB (or LB) on your gamepad anytime")
                    .clicked()
                {
                    self.bot.send_action(BotAction::SetGamepadTarget(st.gamepad_target.flipped()));
                }
            });

            // Inline Bot Character Picker
            let cur_bot_label = if self.cfg.bot_model_key == 0 {
                "Bot Char: Auto".to_owned()
            } else {
                let (name, _, _) = describe_character_key(self.cfg.bot_model_key, &self.cfg.favorites);
                format!("Bot Char: {name}")
            };
            egui::ComboBox::from_id_salt("bot_char_picker")
                .selected_text(cur_bot_label)
                .width(150.0)
                .show_ui(ui, |ui| {
                    if ui.selectable_label(self.cfg.bot_model_key == 0, "Auto Role").clicked() {
                        self.apply_bot_character(0, "Auto Role");
                    }
                    if ui.selectable_label(self.cfg.bot_model_key == PRIMARY_MODEL_KEY, "Primary Protagonist").clicked() {
                        self.apply_bot_character(PRIMARY_MODEL_KEY, "Primary Protagonist");
                    }
                    if ui.selectable_label(self.cfg.bot_model_key == SECONDARY_MODEL_KEY, "Secondary Protagonist").clicked() {
                        self.apply_bot_character(SECONDARY_MODEL_KEY, "Secondary Protagonist");
                    }
                    let favs = self.cfg.favorites.clone();
                    if !favs.is_empty() {
                        ui.separator();
                        for fav in favs {
                            if ui.selectable_label(self.cfg.bot_model_key == fav.model_key, &fav.name).clicked() {
                                self.apply_bot_character(fav.model_key, &fav.name);
                            }
                        }
                    }
                });

            let compact_lbl = if self.compact_bot_view { "Expand Full View" } else { "Compact Mode" };
            if ui
                .selectable_label(self.compact_bot_view, RichText::new(compact_lbl).small().strong())
                .on_hover_text("Hide sidebar & header to turn the launcher into a compact remote-control strip beside larp.exe")
                .clicked()
            {
                self.compact_bot_view = !self.compact_bot_view;
                let target_size = if self.compact_bot_view {
                    Vec2::from(WINDOW_COMPACT_BOT_SIZE)
                } else {
                    Vec2::from(WINDOW_DEFAULT_SIZE)
                };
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
            theme::status_pill(ui, &badge.0, badge.1, st.connected);

            if st.in_vehicle {
                let vlbl = if st.vehicle_owned {
                    format!("Driving Car #{} (Bot)", st.vehicle_net_id)
                } else {
                    format!("Passenger Car #{} (You)", st.vehicle_net_id)
                };
                theme::status_pill(ui, &vlbl, if st.vehicle_owned { ACCENT_BLUE } else { ACCENT_GREEN }, false);
            }
            if st.on_deck {
                let deck_kind = if st.deck_is_boat { "Boat" } else { "Vehicle" };
                theme::status_pill(ui, &format!("On {deck_kind} #{} Deck", st.deck_vehicle_net_id), ACCENT_GREEN, false);
                if theme::tinted_button(ui, "Step Off Deck", ACCENT_AMBER, Vec2::ZERO)
                    .on_hover_text("Exit Stand on My Boat Deck mode and return the bot to normal on-foot state")
                    .clicked()
                {
                    self.bot.send_action(BotAction::StepOffDeck);
                }
            }
            if st.auto_demo {
                theme::status_pill(ui, "Auto-Demo", ACCENT_BLUE, false);
            }
            if st.downed {
                theme::status_pill(ui, &format!("Downed · {} {}%", st.revive_state.name(), st.revive_pct), ACCENT_AMBER, false);
            }
            if st.paused {
                theme::status_pill(ui, "Paused", ACCENT_AMBER, false);
            }
            if st.sim_open_world {
                let lbl = if st.sim_pop_hits > 0 {
                    format!("Sim World: 4c/8p · {} hit(s)", st.sim_pop_hits)
                } else {
                    "Sim World: 4c/8p (Owner)".to_owned()
                };
                theme::status_pill(ui, &lbl, ACCENT_GREEN, false);
            }
        });

        // Telemetry HUD
        ui.add_space(6.0);
        theme::subcard_frame().show(ui, |ui| {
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
            let bot_char_desc = if st.model_key != 0 {
                let (cn, _, _) = describe_character_key(st.model_key, &self.cfg.favorites);
                format!("  |  Char: {cn}")
            } else {
                String::new()
            };
            ui.label(
                RichText::new(format!("Hands: {}{bot_char_desc}  |  {}", st.weapon.name(), st.last_event))
                    .small()
                    .color(TEXT_SECONDARY),
            );
        });
        render_bot_controls_cheat_sheet(ui, st.in_vehicle && st.vehicle_owned);

        ui.add_space(8.0);
        ui.add_enabled_ui(st.running && st.connected, |ui| {
            // Movement & Stance sub-card
            theme::subcard_frame().show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Movement:").small().strong().color(TEXT_SECONDARY));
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
            });

            ui.add_space(6.0);

            // Vehicles & Deck sub-card
            theme::subcard_frame().show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Vehicles:").small().strong().color(TEXT_SECONDARY));
                    if theme::tinted_button(ui, "Drive to Me", ACCENT_GREEN, Vec2::ZERO)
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
                    if theme::tinted_button(ui, "Stand on My Boat Deck", if st.on_deck { ACCENT_GREEN } else { ACCENT_BLUE }, Vec2::ZERO)
                        .on_hover_text(
                            "Places the bot on foot atop your shared boat/vehicle deck (pflag::ON_DECK, local offset [0.0, -2.2, 1.15]); use WASD/D-Pad to micro-walk on deck",
                        )
                        .clicked()
                    {
                        self.bot.send_action(BotAction::StandOnBoatDeck);
                    }
                    if st.on_deck && ui.button("Step Off Deck").clicked() {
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
                    if ui.add(egui::Slider::new(&mut self.bot_speed_slider, 5.0..=25.0).show_value(false)).changed() {
                        self.bot.send_action(BotAction::SetCruiseSpeed(self.bot_speed_slider));
                    }
                });
            });

            ui.add_space(6.0);

            // Combat, Open World & Replay sub-card
            theme::subcard_frame().show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Combat/Party:").small().strong().color(TEXT_SECONDARY));
                    if ui.button("Punch Me (10)").clicked() {
                        self.bot.send_action(BotAction::PunchPlayer);
                    }
                    if ui
                        .add_enabled(!st.in_vehicle && !st.on_deck, egui::Button::new("Punch Prop / Air"))
                        .on_hover_text("Swings pflag::MELEE straight ahead (shortcut: U) so the stand-in punches a world prop, NPC, or air without hitting you")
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

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Open World:").small().strong().color(TEXT_SECONDARY));
                    let sim_lbl = if st.sim_open_world { "Simulate Open World: ON" } else { "Simulate Open World" };
                    if theme::tinted_button(ui, sim_lbl, if st.sim_open_world { ACCENT_GREEN } else { ACCENT_BLUE }, Vec2::ZERO)
                        .on_hover_text("Bot claims Zone Owner and streams 3 moving street cars, 1 siren police cruiser, 4 seated drivers & 4 patrolling NPCs around you for 1-window testing")
                        .clicked()
                    {
                        self.bot.send_action(BotAction::SetSimulateOpenWorld(!st.sim_open_world));
                    }
                    if st.sim_open_world {
                        ui.label(
                            RichText::new(format!("Streaming 4 cars + 8 NPCs · {} hit(s)", st.sim_pop_hits))
                                .small()
                                .color(ACCENT_GREEN),
                        );
                    }
                });

                ui.add_space(4.0);
                let ipc_st = self.ipc.status().clone();
                let client_ok = ipc_st.client_live && ipc_st.server_connected;
                if self.compact_bot_view
                    && let Some(sb) = build_activity_scoreboard(&ipc_st, &self.activity_memory)
                {
                    self.render_activity_scoreboard_banner(ui, &sb, client_ok || (st.running && st.connected));
                    ui.add_space(4.0);
                }
                self.render_activity_bar(ui, client_ok, st.running && st.connected);

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Replay:").small().strong().color(TEXT_SECONDARY));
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
                    if st.recorded_anim_frames > 0 {
                        ui.label(
                            RichText::new(format!("LCRBOT06 · Anim B ({}/{}f)", st.recorded_anim_frames, st.recorded_frames))
                                .small()
                                .color(ACCENT_GREEN),
                        )
                        .on_hover_text("Option B 4-layer animation snapshots preserved from IPC v26 and replayed over Wire v27.");
                    } else if st.recorded_frames > 0 {
                        ui.label(RichText::new("Legacy (Fallback A)").small().color(TEXT_MUTED))
                            .on_hover_text("LCRBOT01..05 recording: replayed cleanly in Beta.1 Fallback A without inventing Option B data.");
                    } else if st.recording && ipc_st.local_anim_valid {
                        ui.label(RichText::new("IPC Anim B live").small().color(ACCENT_GREEN))
                            .on_hover_text("Live Option B snapshots detected on IPC v26; saving will write LCRBOT06.");
                    }
                    if st.running && st.connected {
                        let stream_lbl = if st.replay_anim_v2_active { "Wire B" } else { "Fallback A" };
                        let stream_col = if st.replay_anim_v2_active { ACCENT_GREEN } else { TEXT_MUTED };
                        ui.label(RichText::new(format!("· {stream_lbl}")).small().color(stream_col))
                            .on_hover_text("Active animation stream sent by TestBot over Wire v27.");
                    }

                    ui.add_space(8.0);
                    ui.label(RichText::new("Sim Ping:").small().strong().color(TEXT_SECONDARY));
                    for ms in [0u16, 65, 135] {
                        if ui.selectable_label(st.sim_latency_ms == ms, format!("{ms} ms")).clicked() {
                            self.bot.send_action(BotAction::SetSimLatencyMs(ms));
                        }
                    }

                    #[cfg(target_os = "linux")]
                    {
                        ui.add_space(8.0);
                        ui.label(RichText::new("Pad:").small().strong().color(TEXT_SECONDARY));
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
        });
    }
}

impl eframe::App for LauncherApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let running = self.procs.is_running();
        if !self.procs.has_label("server") { self.ports.stop(); }
        self.ports.poll(&mut self.public_ip);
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
            self.ports.stop();
            self.procs.stop_all();
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        // Expire old toasts cleanly
        if let Some((_, _, at)) = &self.toast
            && at.elapsed() >= Duration::from_secs(5)
        {
            self.toast = None;
        }

        let repaint_ms = if self.bot.is_running() && self.active_tab == MainTab::TestBot { 33 } else { 250 };
        ui.ctx().request_repaint_after(Duration::from_millis(repaint_ms));

        if self.compact_bot_view && self.active_tab == MainTab::TestBot {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(BG_APP).inner_margin(Margin::same(10)))
                .show(ui, |ui| {
                    theme::card_frame().show(ui, |ui| {
                        self.render_test_bot(ui);
                    });
                });
            self.poll_bot_keyboard(ui.ctx());
            return;
        }

        // 1. Left navigation rail
        egui::Panel::left("studio_sidebar")
            .exact_size(if ui.available_width() < 850. { 153. } else { 206. })
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(BG_SIDEBAR)
                    .stroke(Stroke::new(1.0, BORDER_HAIRLINE))
                    .inner_margin(Margin::symmetric(12, 12)),
            )
            .show(ui, |ui| {
                if ui.available_height() < 575. {
                    egui::ScrollArea::vertical().id_salt("short_sidebar").show(ui, |ui| {
                        ui.set_min_height(575.);
                        self.render_sidebar(ui);
                    });
                } else {
                    self.render_sidebar(ui);
                }
            });

        // 2. Slim top status bar
        egui::Panel::top("studio_topbar")
            .exact_size(48.0)
            .frame(
                egui::Frame::new()
                    .fill(BG_TOPBAR)
                    .stroke(Stroke::new(1.0, BORDER_HAIRLINE))
                    .inner_margin(Margin::symmetric(18, 8)),
            )
            .show(ui, |ui| {
                self.render_topbar(ui);
            });

        // 3. Dedicated bottom toast / process error bar (never collides with navigation)
        let active_toast = self.toast.as_ref().map(|(m, c, _)| (m.clone(), *c));
        let proc_err = self.procs.last_error().map(str::to_owned);
        if active_toast.is_some() || proc_err.is_some() {
            egui::Panel::bottom("studio_toastbar")
                .exact_size(34.0)
                .frame(
                    egui::Frame::new()
                        .fill(BG_SUBCARD)
                        .stroke(Stroke::new(1.0, BORDER_HAIRLINE))
                        .inner_margin(Margin::symmetric(18, 6)),
                )
                .show(ui, |ui| {
                    ui.horizontal_centered(|ui| {
                        if let Some(err) = &proc_err {
                            ui.label(RichText::new(format!("Process error: {err}")).small().strong().color(ACCENT_RED));
                        } else if let Some((msg, col)) = &active_toast {
                            ui.label(RichText::new(msg).small().strong().color(*col));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Dismiss").clicked() {
                                self.toast = None;
                                self.procs.clear_error();
                            }
                        });
                    });
                });
        }

        // 4. Main content area
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG_APP).inner_margin(Margin::symmetric(18, 16)))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(("launcher_tab_scroll", self.active_tab as u8))
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.active_tab {
                        MainTab::Play => {
                            self.render_play_hero(ui, running);
                            ui.add_space(23.0);
                            self.render_mode_and_session(ui, running);
                            ui.add_space(12.0);
                            self.render_network(ui);
                            ui.add_space(10.0);
                            self.render_play_readiness(ui);
                        }
                        MainTab::Characters => {
                            self.render_characters_view(ui, running);
                        }
                        MainTab::World => {
                            self.render_activities_card(ui);
                            ui.add_space(12.0);
                            self.render_world_trainer(ui);
                        }
                        MainTab::TestBot => {
                            theme::card_frame().show(ui, |ui| {
                                self.render_test_bot(ui);
                            });
                        }
                        MainTab::Settings => {
                            self.render_mod_card(ui);
                            if self.cfg.mode != Mode::DedicatedServer {
                                ui.add_space(12.0);
                            }
                            self.render_advanced(ui, running);
                        }
                        MainTab::Logs => {
                            self.render_logs(ui);
                        }
                    });
            });

        self.poll_bot_keyboard(ui.ctx());
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_if_dirty(true);
        self.bot.stop();
        bot::clear_ipc_input_mute(self.ipc.path());
        self.ports.shutdown();
        self.procs.stop_all();
        if self.cfg.auto_restore_save && self.has_synced_solo_backup() {
            let larp_running = updater::is_larp_running(self.ipc.status().game_live);
            self.try_auto_restore_solo_save("launcher closed", larp_running);
        }
    }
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
    ui.add_space(4.0);
    egui::CollapsingHeader::new(RichText::new("Bot Controls (gamepad & keyboard)").small().strong().color(TEXT_MUTED))
        .id_salt("bot_controls_cheat_sheet")
        .default_open(false)
        .show(ui, |ui| {
            ui.label(
                RichText::new("Take the Bot: hold Back/Select + press RB (gamepad) or click 'Gamepad'. Keyboard works while this section has focus.")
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

        st.activity_state = 2;
        st.activity_kind = activity::KIND_WANTED_ESCAPE;
        st.activity_timer_sec = 5;
        mem.observe(&st);
        let sb_warm = build_activity_scoreboard(&st, &mem).unwrap();
        assert_eq!(sb_warm.badge, "WARMUP");
        assert_eq!(sb_warm.activity_name, "Wanted Escape");
        assert_eq!(sb_warm.timer_mm_ss, "00:05");
        assert!(sb_warm.can_abort);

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
        w.on_host_save_synced();
        assert_eq!(w.step(true, true, false, 1_000), AutoRestoreAction::None);
        assert_eq!(w.step(true, true, false, 10_000), AutoRestoreAction::None);

        assert_eq!(w.step(true, true, true, 12_000), AutoRestoreAction::None);
        assert_eq!(w.step(true, true, false, 20_000), AutoRestoreAction::None);
        assert_eq!(w.step(true, true, false, 21_000), AutoRestoreAction::None);
        assert_eq!(w.step(true, true, false, 21_500), AutoRestoreAction::RestoreNow);

        w.on_host_save_synced();
        assert_eq!(w.step(true, true, true, 30_000), AutoRestoreAction::None);
        w.on_session_stopped();
        assert_eq!(w.step(true, true, true, 31_000), AutoRestoreAction::WaitingForGameExit);
        assert_eq!(w.step(true, true, false, 32_000), AutoRestoreAction::None);
        assert_eq!(w.step(true, true, false, 33_500), AutoRestoreAction::RestoreNow);

        // After a failed restore (e.g., recovery required), stop spamming retries every 1.5 s
        // until the next explicit sync or stop cycle.
        w.on_restore_failed();
        assert_eq!(w.step(true, true, false, 35_000), AutoRestoreAction::None);
        assert_eq!(w.step(true, true, false, 45_000), AutoRestoreAction::None);
        w.on_session_stopped();
        assert_eq!(w.step(true, true, false, 46_000), AutoRestoreAction::RestoreNow);
    }

    #[test]
    fn character_label_and_log_filter_behave_cleanly() {
        let favs = vec![FavoriteCharacter {
            name: "Street Mechanic".into(),
            model_key: 0x1122_3344_5566_7788,
        }];
        assert_eq!(describe_character_key(PRIMARY_MODEL_KEY, &favs).0, "Primary Protagonist");
        assert_eq!(describe_character_key(SECONDARY_MODEL_KEY, &favs).0, "Secondary Protagonist");
        assert_eq!(describe_character_key(0x1122_3344_5566_7788, &favs).0, "Street Mechanic");
        assert_eq!(describe_character_key(0x1122_3344_5566_7788, &favs).1, "SM");

        let log = "line one info\nERROR: failed\nline three info\n";
        assert_eq!(filter_log_lines(log, "error"), "ERROR: failed\n");
        assert_eq!(filter_log_lines(log, ""), log);
        assert!(filter_log_lines(log, "missing").contains("No log lines matched"));
    }

    #[test]
    fn ped_catalog_parses_and_filters_by_sex_favorites_and_search() {
        let raw = "# larp-coop ped catalog v1\n0x0000000000001111 M\n0x0000000000002222 F\n0x0000000000003333 U\n";
        let cat = parse_ped_catalog(raw);
        assert_eq!(cat.len(), 3);
        assert_eq!(cat[0], PedCatalogEntry { index: 1, model_key: 0x1111, sex: PedSex::Male });
        assert_eq!(cat[1], PedCatalogEntry { index: 2, model_key: 0x2222, sex: PedSex::Female });
        assert_eq!(cat[2], PedCatalogEntry { index: 3, model_key: 0x3333, sex: PedSex::Unknown });

        let favs = vec![FavoriteCharacter { name: "Street Cop".into(), model_key: 0x2222 }];
        assert_eq!(filter_ped_catalog(&cat, &favs, PedFilter::Male, ""), vec![0]);
        assert_eq!(filter_ped_catalog(&cat, &favs, PedFilter::Female, ""), vec![1]);
        assert_eq!(filter_ped_catalog(&cat, &favs, PedFilter::Favorites, ""), vec![1]);
        assert_eq!(filter_ped_catalog(&cat, &favs, PedFilter::All, "cop"), vec![1]);
        assert_eq!(filter_ped_catalog(&cat, &favs, PedFilter::All, "#3"), vec![2]);
        assert_eq!(filter_ped_catalog(&cat, &favs, PedFilter::All, "1111"), vec![0]);
    }

    struct QaTempDir(PathBuf);

    impl QaTempDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "larp-coop-launcher-e2e-{tag}-{}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("create isolated launcher test dir");
            Self(root)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for QaTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Minimal loopback save-sync TCP server executing the exact `serve_save_sync_conn`
    /// logic used by `coop-server/src/save_srv.rs` (uploaded bundle first, else fresh
    /// `pack_saves_dir` on each request).
    struct LoopbackSaveServer {
        addr: std::net::SocketAddr,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl LoopbackSaveServer {
        fn start(secret: String, save_dir: Option<PathBuf>) -> Self {
            use std::net::TcpListener;
            use std::sync::atomic::{AtomicBool, Ordering};
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback save server");
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_srv = Arc::clone(&stop);
            let uploaded: Arc<Mutex<Option<coop_proto::save_sync::SaveBundleInfo>>> = Arc::new(Mutex::new(None));
            let handle = thread::spawn(move || {
                let mut nonce_seq = 1u64;
                while !stop_srv.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            nonce_seq = nonce_seq.wrapping_add(1);
                            let up_get = Arc::clone(&uploaded);
                            let up_put = Arc::clone(&uploaded);
                            let dir = save_dir.clone();
                            let _ = coop_proto::save_sync::serve_save_sync_conn(
                                stream,
                                &secret,
                                nonce_seq,
                                move || {
                                    if let Some(b) = up_get.lock().unwrap().clone() {
                                        return Some(b);
                                    }
                                    dir.as_deref()
                                        .and_then(|d| coop_proto::save_sync::pack_saves_dir(d).ok())
                                },
                                move |bundle| {
                                    *up_put.lock().unwrap() = Some(bundle);
                                    Ok(())
                                },
                            );
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self { addr, stop, handle: Some(handle) }
        }

        fn port(&self) -> u16 {
            self.addr.port()
        }
    }

    impl Drop for LoopbackSaveServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn write_fixture(base: &Path, rel: &str, bytes: &[u8]) {
        let full = base.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, bytes).unwrap();
    }

    fn snapshot_dir_tree(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        fn walk(base: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            entries.sort();
            for p in entries {
                let meta = std::fs::symlink_metadata(&p).unwrap();
                if meta.file_type().is_dir() {
                    walk(base, &p, out);
                } else if meta.file_type().is_file() {
                    let rel = p
                        .strip_prefix(base)
                        .unwrap()
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/");
                    out.insert(rel, std::fs::read(&p).unwrap());
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        if root.is_dir() {
            walk(root, root, &mut out);
        }
        out
    }

    fn make_headless_launcher(work_dir: &Path, cfg: LauncherConfig) -> LauncherApp {
        let ipc_path = config::effective_ipc_path(&cfg);
        let port_text = cfg.port.to_string();
        let mut app = LauncherApp {
            launcher_dir: work_dir.to_path_buf(),
            config_path: work_dir.join("launcher.ini"),
            server_log_path: work_dir.join("server.log"),
            client_log_path: work_dir.join("client.log"),
            cfg,
            legacy_pop_profile_notice: None,
            port_text,
            show_secret: false,
            bundled_dll: None,
            server_bin: None,
            client_bin: None,
            dll_status: DllStatus::NoLarpFolder,
            conflicting_mods: Vec::new(),
            disabled_mods: Vec::new(),
            auto_disable_conflicts: true,
            has_solo_backup: false,
            sync_marker_cache: None,
            saves_check: mod_files::SavesCheck::NoLarpFolder,
            save_sync_note: None,
            save_restore: AutoSaveRestoreWatch::default(),
            started_at: Instant::now(),
            last_save_restore_poll: Instant::now() - Duration::from_secs(5),
            addrs: Arc::new(Mutex::new(HostAddresses::default())),
            network_tab: 1,
            ports: ports::Ports::default(),
            public_ip: String::new(),
            ip_lookup: None,
            addrs_busy: Arc::new(Mutex::new(false)),
            procs: ProcessManager::default(),
            ipc: IpcMonitor::new(ipc_path),
            last_ipc_poll: Instant::now() - Duration::from_secs(1),
            last_file_log_poll: Instant::now() - Duration::from_secs(5),
            game_log_cache: String::new(),
            crash_log_cache: String::new(),
            active_tab: MainTab::Play,
            log_view: LogView::Session,
            log_filter: String::new(),
            toast: None,
            dirty_config: false,
            last_save: Instant::now(),
            updater: Updater::default(),
            restarting: false,
            last_export_zip: None,
            bot: BotController::new(work_dir),
            compact_bot_view: false,
            dpad_input: BotKeyboardInput::default(),
            bot_speed_slider: 12.0,
            activity_memory: ActivityFinishMemory::default(),
            trainer_hour: 12,
            trainer_freeze_clock: false,
            trainer_custom_weather: String::new(),
            trainer_custom_vehicle: String::new(),
            char_input_name: String::new(),
            char_input_model: String::new(),
            ped_catalog: Vec::new(),
            ped_catalog_mtime: None,
            ped_catalog_last_check: Instant::now() - Duration::from_secs(5),
            ped_filter: PedFilter::All,
            ped_search: String::new(),
            ped_cursor: 0,
            ped_rand_nonce: 1,
            recent_characters: Vec::new(),
            last_observed_model: 0,
        };
        app.refresh_dll_status();
        app
    }

    fn extract_flag_value(args: &[String], flag: &str) -> Option<PathBuf> {
        args.windows(2)
            .find(|w| w[0] == flag)
            .map(|w| PathBuf::from(&w[1]))
    }

    fn run_headless_two_session_scenario(use_symlink_saves: bool) {
        let tmp = QaTempDir::new(if use_symlink_saves { "symlink" } else { "direct" });
        let host_larp = tmp.path().join("host_larp");
        let guest_larp = tmp.path().join("guest_larp");
        write_fixture(&host_larp, "larp.exe", b"");
        write_fixture(&guest_larp, "larp.exe", b"");

        let (host_saves, guest_saves) = if use_symlink_saves {
            #[cfg(unix)]
            {
                let host_real = tmp.path().join("shared_profiles").join("host_profile");
                let guest_real = tmp.path().join("shared_profiles").join("guest_profile");
                std::fs::create_dir_all(&host_real).unwrap();
                std::fs::create_dir_all(&guest_real).unwrap();
                let host_parent = host_larp.join("data/7952987A");
                let guest_parent = guest_larp.join("data/7952987A");
                std::fs::create_dir_all(&host_parent).unwrap();
                std::fs::create_dir_all(&guest_parent).unwrap();
                std::os::unix::fs::symlink(&host_real, host_parent.join("saves")).unwrap();
                std::os::unix::fs::symlink(&guest_real, guest_parent.join("saves")).unwrap();
                (host_real, guest_real)
            }
            #[cfg(not(unix))]
            {
                (
                    host_larp.join("data/7952987A/saves"),
                    guest_larp.join("data/7952987A/saves"),
                )
            }
        } else {
            (
                host_larp.join("data/7952987A/saves"),
                guest_larp.join("data/7952987A/saves"),
            )
        };

        write_fixture(&host_saves, "0000000000000001/SCID0001/Player~HOST/v1/0", b"HOST-P1-S1");
        write_fixture(&host_saves, "0000000000000001/SCID0001/SARC0001/v2/0", b"HOST-CAMPAIGN-S1");
        write_fixture(
            &host_saves,
            "0000000000000001/SCID0001/SettingsProfileSettings~HOST/v1/0",
            b"HOST-PRIVATE-SETTINGS",
        );

        write_fixture(&guest_saves, "0000000000000002/SCID0001/Player~GUEST/v3/0", b"GUEST-SOLO-PLAYER");
        write_fixture(&guest_saves, "0000000000000002/SCID0001/SARC_SOLO/v1/0", b"GUEST-SOLO-PROGRESS");
        write_fixture(
            &guest_saves,
            "0000000000000002/SCID0001/SettingsProfileSettings~GUEST/v2/0",
            b"GUEST-SETTINGS-KEEP",
        );
        write_fixture(
            &guest_saves,
            "0000000000000002/SCID0001/settingsprofilesettings~Lower/v1/0",
            b"GUEST-LOWER-SETTINGS-KEEP",
        );

        let guest_original = snapshot_dir_tree(&guest_saves);
        let secret = format!("ephemeral-launcher-{}-{use_symlink_saves}", std::process::id());

        // Host launcher builds real `coop-server` CLI arguments including `--save-dir`.
        let mut host_cfg = LauncherConfig::default();
        host_cfg.set_mode(Mode::HostPlay);
        host_cfg.larp_folder = host_larp.to_string_lossy().into_owned();
        host_cfg.secret = secret.clone();
        host_cfg.ipc_path = tmp.path().join("host-ipc.bin").to_string_lossy().into_owned();
        let srv_args = config::build_server_args(&host_cfg, Some(&tmp.path().join("server.log")))
            .expect("build host server args");
        let resolved_save_dir = extract_flag_value(&srv_args, "--save-dir")
            .expect("build_server_args must include --save-dir for healthy host saves");
        assert_eq!(
            std::fs::canonicalize(&resolved_save_dir).unwrap(),
            std::fs::canonicalize(&host_saves).unwrap()
        );

        let srv = LoopbackSaveServer::start(secret.clone(), Some(resolved_save_dir));

        let mut guest_cfg = LauncherConfig::default();
        guest_cfg.set_mode(Mode::Connect);
        guest_cfg.larp_folder = guest_larp.to_string_lossy().into_owned();
        guest_cfg.server_address = "127.0.0.1".into();
        guest_cfg.port = srv.port();
        guest_cfg.secret = secret.clone();
        guest_cfg.auto_sync_save = true;
        guest_cfg.auto_restore_save = true;
        guest_cfg.ipc_path = tmp.path().join("guest-ipc.bin").to_string_lossy().into_owned();
        let mut guest = make_headless_launcher(&tmp.path().join("guest_launcher"), guest_cfg);
        assert!(guest.saves_check.launch_block_reason().is_none());

        // Session 1: pre-launch auto-sync downloads & applies Host save via real `LauncherApp`.
        assert!(guest.sync_host_save_now(true));
        assert!(guest.has_synced_solo_backup());
        assert_eq!(
            std::fs::read(guest_saves.join("0000000000000001/SCID0001/SARC0001/v2/0")).unwrap(),
            b"HOST-CAMPAIGN-S1"
        );
        assert!(!guest_saves.join("0000000000000001/SCID0001/SettingsProfileSettings~HOST").exists());
        assert_eq!(
            std::fs::read(guest_saves.join("0000000000000002/SCID0001/SettingsProfileSettings~GUEST/v2/0")).unwrap(),
            b"GUEST-SETTINGS-KEEP"
        );
        assert_eq!(
            std::fs::read(guest_saves.join("0000000000000002/SCID0001/settingsprofilesettings~Lower/v1/0")).unwrap(),
            b"GUEST-LOWER-SETTINGS-KEEP"
        );

        // Simulate Session 1 game launch + exit via `AutoSaveRestoreWatch` -> auto-restore.
        assert_eq!(guest.save_restore.step(true, guest.has_synced_solo_backup(), true, 1_000), AutoRestoreAction::None);
        assert_eq!(guest.save_restore.step(true, guest.has_synced_solo_backup(), false, 2_000), AutoRestoreAction::None);
        assert_eq!(
            guest.save_restore.step(true, guest.has_synced_solo_backup(), false, 2_000 + SAVE_RESTORE_SETTLE_MS),
            AutoRestoreAction::RestoreNow
        );
        assert!(guest.try_auto_restore_solo_save("larp closed", false));
        assert!(!guest.has_synced_solo_backup());
        assert_eq!(snapshot_dir_tree(&guest_saves), guest_original);

        // Host advances campaign on disk before Session 2.
        write_fixture(&host_saves, "0000000000000001/SCID0001/SARC0001/v3/0", b"HOST-CAMPAIGN-S2");
        write_fixture(&host_saves, "0000000000000001/SCID0001/SARC0002/v1/0", b"HOST-NEW-SLOT-S2");

        // Session 2: Guest resumes & receives updated Host save, then repeats sync idempotently
        // (both same bundle and Host Session 2b update) without clobbering original solo backup.
        assert!(guest.sync_host_save_now(true));
        let backup_dir = coop_proto::save_sync::solo_backup_dir(guest.saves_check.ready_dir().unwrap());
        let backup_snap = snapshot_dir_tree(&backup_dir);
        assert!(guest.sync_host_save_now(false));
        assert_eq!(snapshot_dir_tree(&backup_dir), backup_snap);

        write_fixture(&host_saves, "0000000000000001/SCID0001/SARC0003/v1/0", b"HOST-CAMPAIGN-S2B");
        assert!(guest.sync_host_save_now(false));
        assert_eq!(
            std::fs::read(guest_saves.join("0000000000000001/SCID0001/SARC0003/v1/0")).unwrap(),
            b"HOST-CAMPAIGN-S2B"
        );
        assert_eq!(snapshot_dir_tree(&backup_dir), backup_snap);

        // Exit Session 2 via `stop_session()` -> auto-restores Guest's original solo save & settings.
        guest.stop_session();
        assert!(!guest.has_synced_solo_backup());
        assert_eq!(snapshot_dir_tree(&guest_saves), guest_original);

        // Dedicated-server upload flow via real `host.push_host_save_to_server()`.
        let ded_srv = LoopbackSaveServer::start(secret.clone(), None);
        host_cfg.set_mode(Mode::Connect);
        host_cfg.server_address = "127.0.0.1".into();
        host_cfg.port = ded_srv.port();
        let mut host_uploader = make_headless_launcher(&tmp.path().join("host_launcher"), host_cfg);
        host_uploader.push_host_save_to_server();

        guest.cfg.port = ded_srv.port();
        assert!(guest.sync_host_save_now(false));
        assert_eq!(
            std::fs::read(guest_saves.join("0000000000000001/SCID0001/SARC0003/v1/0")).unwrap(),
            b"HOST-CAMPAIGN-S2B"
        );
        guest.restore_solo_save_now();
        assert!(!guest.has_synced_solo_backup());
        assert_eq!(snapshot_dir_tree(&guest_saves), guest_original);
    }

    #[test]
    fn headless_launcher_end_to_end_two_sessions_direct_and_symlinked() {
        run_headless_two_session_scenario(false);
        #[cfg(unix)]
        run_headless_two_session_scenario(true);
    }

    #[test]
    fn headless_launcher_connection_auth_interrupted_wire_and_recovery_fail_closed() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let tmp = QaTempDir::new("failures");
        let host_larp = tmp.path().join("host_larp");
        let guest_larp = tmp.path().join("guest_larp");
        write_fixture(&host_larp, "larp.exe", b"");
        write_fixture(&guest_larp, "larp.exe", b"");

        let host_saves = host_larp.join("data/7952987A/saves");
        let guest_saves = guest_larp.join("data/7952987A/saves");
        write_fixture(&host_saves, "00000001/SCID0001/SARC0001/v1/0", b"HOST-VALID-BUNDLE-DATA");
        write_fixture(&guest_saves, "00000002/SCID0001/SARC_SOLO/v1/0", b"GUEST-SOLO-UNTOUCHED");
        write_fixture(
            &guest_saves,
            "00000002/SCID0001/SettingsProfileSettings~GUEST/v1/0",
            b"GUEST-SETTINGS-UNTOUCHED",
        );

        let guest_original = snapshot_dir_tree(&guest_saves);
        let bundle = coop_proto::save_sync::pack_saves_dir(&host_saves).unwrap();
        let secret = format!("ephemeral-fail-{}", std::process::id());
        let wrong_secret = format!("ephemeral-wrong-{}", std::process::id());

        let mut guest_cfg = LauncherConfig::default();
        guest_cfg.set_mode(Mode::Connect);
        guest_cfg.larp_folder = guest_larp.to_string_lossy().into_owned();
        guest_cfg.server_address = "127.0.0.1".into();
        guest_cfg.secret = secret.clone();
        guest_cfg.auto_sync_save = true;
        guest_cfg.auto_restore_save = true;
        guest_cfg.ipc_path = tmp.path().join("guest-fail-ipc.bin").to_string_lossy().into_owned();
        let mut guest = make_headless_launcher(&tmp.path().join("guest_launcher"), guest_cfg);

        // 1. Connection refused (closed loopback port): manual returns false; quiet auto-sync skips;
        //    Guest saves remain 100% untouched.
        let closed_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        guest.cfg.port = closed_port;
        assert!(!guest.sync_host_save_now(false));
        assert!(guest.sync_host_save_now(true));
        assert_eq!(snapshot_dir_tree(&guest_saves), guest_original);
        assert!(!guest.has_synced_solo_backup());

        // 2. Wrong secret against live loopback server: BOTH manual and quiet auto-sync fail closed.
        let srv = LoopbackSaveServer::start(secret.clone(), Some(host_saves.clone()));
        guest.cfg.port = srv.port();
        guest.cfg.secret = wrong_secret;
        assert!(!guest.sync_host_save_now(false));
        assert!(!guest.sync_host_save_now(true));
        assert_eq!(snapshot_dir_tree(&guest_saves), guest_original);
        assert!(!guest.has_synced_solo_backup());
        guest.cfg.secret = secret;

        // 3. Interrupted mid-stream TCP download (`UnexpectedEof`): BOTH manual and pre-launch
        //    auto-sync fail closed (`false`) so Guest is never silently launched without backup
        //    and no partial copy is applied.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let payload = bundle.bytes.clone();
            let h = thread::spawn(move || {
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream.write_all(b"CSAV\x01").unwrap();
                    stream.write_all(&[0x11u8; 32]).unwrap();
                    let mut req = [0u8; 33];
                    stream.read_exact(&mut req).unwrap();
                    stream.write_all(&[0u8]).unwrap();
                    stream.write_all(&(payload.len() as u32).to_le_bytes()).unwrap();
                    stream.write_all(&payload[..payload.len() / 2]).unwrap();
                    stream.flush().unwrap();
                }
            });
            guest.cfg.port = port;
            assert!(!guest.sync_host_save_now(false));
            assert!(!guest.sync_host_save_now(true));
            h.join().unwrap();
            assert_eq!(snapshot_dir_tree(&guest_saves), guest_original);
            assert!(!guest.has_synced_solo_backup());
        }

        // 4. Corrupted 1-byte wire payload (`InvalidData`): BOTH manual and pre-launch auto-sync
        //    fail closed without applying partial/corrupted files.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let mut bad = bundle.bytes.clone();
            let mid = bad.len() / 2;
            bad[mid] ^= 0x01;
            let h = thread::spawn(move || {
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream.write_all(b"CSAV\x01").unwrap();
                    stream.write_all(&[0x22u8; 32]).unwrap();
                    let mut req = [0u8; 33];
                    stream.read_exact(&mut req).unwrap();
                    stream.write_all(&[0u8]).unwrap();
                    stream.write_all(&(bad.len() as u32).to_le_bytes()).unwrap();
                    stream.write_all(&bad).unwrap();
                    stream.flush().unwrap();
                }
            });
            guest.cfg.port = port;
            assert!(!guest.sync_host_save_now(false));
            assert!(!guest.sync_host_save_now(true));
            h.join().unwrap();
            assert_eq!(snapshot_dir_tree(&guest_saves), guest_original);
            assert!(!guest.has_synced_solo_backup());
        }

        // 5. Interrupted disk-swap recovery state (`saves.sync-previous`) blocks sync, blocks launch,
        //    blocks auto-restore retries, and prevents Host `build_server_args` from exposing `--save-dir`.
        let prev = coop_proto::save_sync::sync_previous_dir(&guest_saves);
        std::fs::create_dir_all(&prev).unwrap();
        std::fs::write(prev.join("saved.bin"), b"RECOVERY-DATA").unwrap();
        guest.cfg.port = srv.port();
        guest.refresh_dll_status();
        assert!(matches!(guest.saves_check, mod_files::SavesCheck::RecoveryRequired(_)));
        assert!(guest.saves_check.launch_block_reason().is_some());
        assert!(!guest.sync_host_save_now(true));
        assert!(!guest.try_auto_restore_solo_save("blocked", false));
        assert_eq!(snapshot_dir_tree(&guest_saves), guest_original);
        assert!(prev.join("saved.bin").is_file());

        let mut broken_host_cfg = LauncherConfig::default();
        broken_host_cfg.set_mode(Mode::HostPlay);
        broken_host_cfg.larp_folder = guest_larp.to_string_lossy().into_owned();
        broken_host_cfg.secret = guest.cfg.secret.clone();
        let broken_args = config::build_server_args(&broken_host_cfg, None).unwrap();
        assert!(
            extract_flag_value(&broken_args, "--save-dir").is_none(),
            "build_server_args must omit --save-dir when saves are in RecoveryRequired"
        );
    }

    #[test]
    fn launcher_version_label_displays_beta4_rc3() {
        assert_eq!(env!("CARGO_PKG_VERSION"), "2.0.0-beta.4.6");
        assert_eq!(crate::updater::CURRENT_VERSION, "2.0.0-beta.4.6");
        assert_eq!(launcher_version_label(), "v2.0.0-beta.4.6 (RC6)");
    }
}
