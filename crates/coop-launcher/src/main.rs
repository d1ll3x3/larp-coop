//! Cross-platform desktop launcher GUI for `larp-coop` (Linux Wayland/X11 +
//! Windows x64). Manages `coop-bridge`, verifies/installs `mods/larp_coop.dll`,
//! displays live `coop-ipc` status, and streams bridge + game logs.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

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

use coop_ipc::{AttachState, SessionPhase};
use eframe::egui::{self, Color32, CornerRadius, FontId, Margin, RichText, Stroke, Vec2};

use crate::config::{FeatureToggles, LauncherConfig, Mode, Role};
use crate::ipc_watch::{IpcMonitor, OverallStatus};
use crate::mod_files::DllStatus;
use crate::net::HostAddresses;
use crate::process::ProcessManager;
use crate::updater::{ReleaseInfo, UpdateState, Updater};

// Dark modern color palette
const BG_WINDOW: Color32 = Color32::from_rgb(16, 19, 26);
const BG_CARD: Color32 = Color32::from_rgb(24, 29, 40);
const BG_TERMINAL: Color32 = Color32::from_rgb(11, 14, 20);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(44, 52, 70);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(236, 240, 248);
const TEXT_MUTED: Color32 = Color32::from_rgb(148, 160, 184);
const ACCENT_BLUE: Color32 = Color32::from_rgb(56, 189, 248);
const ACCENT_GREEN: Color32 = Color32::from_rgb(34, 197, 94);
const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);
const ACCENT_RED: Color32 = Color32::from_rgb(239, 68, 68);
const STATUS_GRAY: Color32 = Color32::from_rgb(113, 124, 146);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogView {
    Bridge,
    Game,
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("larp-coop Launcher")
            .with_inner_size([800.0, 680.0])
            .with_min_inner_size([660.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native("larp-coop Launcher", options, Box::new(|cc| Ok(Box::new(LauncherApp::new(cc)))))
}

struct LauncherApp {
    launcher_dir: PathBuf,
    config_path: PathBuf,
    cfg: LauncherConfig,
    port_text: String,
    show_secret: bool,
    bundled_dll: Option<PathBuf>,
    bridge_bin: Option<PathBuf>,
    dll_status: DllStatus,
    addrs: Arc<Mutex<HostAddresses>>,
    addrs_busy: Arc<Mutex<bool>>,
    procs: ProcessManager,
    ipc: IpcMonitor,
    last_ipc_poll: Instant,
    last_game_log_poll: Instant,
    game_log_cache: String,
    log_view: LogView,
    toast: Option<(String, Color32, Instant)>,
    dirty_config: bool,
    last_save: Instant,
    updater: Updater,
    restarting: bool,
    last_export_zip: Option<String>,
}

impl LauncherApp {
    fn new(cc: &eframe::CreationContext<'_>) -> LauncherApp {
        apply_dark_theme(&cc.egui_ctx);

        let launcher_dir = mod_files::launcher_dir();
        let config_path = config::config_file_path(&launcher_dir);
        let mut cfg = LauncherConfig::load_or_default(&config_path);
        if cfg.larp_folder.trim().is_empty()
            && let Some(detected) = mod_files::detect_larp_folder(&launcher_dir)
        {
            cfg.larp_folder = detected.to_string_lossy().into_owned();
        }
        let port_text = cfg.port.to_string();
        let bundled_dll = mod_files::find_bundled_dll(&launcher_dir);
        let bridge_bin = mod_files::find_bridge_binary(&launcher_dir);
        let dll_status = mod_files::check_dll_status(Path::new(cfg.larp_folder.trim()), bundled_dll.as_deref());
        let ipc_path = config::effective_ipc_path(&cfg);

        let mut app = LauncherApp {
            launcher_dir,
            config_path,
            cfg,
            port_text,
            show_secret: false,
            bundled_dll,
            bridge_bin,
            dll_status,
            addrs: Arc::new(Mutex::new(HostAddresses::default())),
            addrs_busy: Arc::new(Mutex::new(false)),
            procs: ProcessManager::default(),
            ipc: IpcMonitor::new(ipc_path),
            last_ipc_poll: Instant::now() - Duration::from_secs(1),
            last_game_log_poll: Instant::now() - Duration::from_secs(5),
            game_log_cache: String::new(),
            log_view: LogView::Bridge,
            toast: None,
            dirty_config: false,
            last_save: Instant::now(),
            updater: Updater::default(),
            restarting: false,
            last_export_zip: None,
        };
        app.refresh_addresses();
        app.refresh_game_log();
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
        self.dll_status = mod_files::check_dll_status(Path::new(self.cfg.larp_folder.trim()), self.bundled_dll.as_deref());
    }

    fn refresh_game_log(&mut self) {
        let larp = Path::new(self.cfg.larp_folder.trim());
        let log_path = if !self.cfg.larp_folder.trim().is_empty() && larp.is_dir() {
            mod_files::resolve_game_log(larp)
        } else {
            self.launcher_dir.join("mods").join("larp-coop.log")
        };
        self.game_log_cache = process::read_log_tail(&log_path, 400);
        self.last_game_log_poll = Instant::now();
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

    fn start_bridge(&mut self) {
        self.save_if_dirty(true);
        let Some(bridge_bin) = self.bridge_bin.clone().or_else(|| mod_files::find_bridge_binary(&self.launcher_dir)) else {
            self.set_toast("coop-bridge binary not found next to launcher.", ACCENT_RED);
            return;
        };
        self.bridge_bin = Some(bridge_bin.clone());
        let ipc_path = config::effective_ipc_path(&self.cfg);
        self.ipc.set_path(ipc_path.clone());
        match config::build_bridge_commands(&self.cfg, &ipc_path) {
            Ok(cmds) => match self.procs.start_bridge(&bridge_bin, &cmds) {
                Ok(()) => {
                    self.log_view = LogView::Bridge;
                    self.set_toast("Bridge started.", ACCENT_GREEN);
                }
                Err(e) => self.set_toast(e, ACCENT_RED),
            },
            Err(e) => self.set_toast(e, ACCENT_AMBER),
        }
    }

    fn stop_bridge(&mut self) {
        self.procs.stop_all();
        self.procs.clear_error();
        self.set_toast("Bridge stopped.", STATUS_GRAY);
    }

    fn launch_larp(&mut self) {
        self.save_if_dirty(true);
        let larp_dir = PathBuf::from(self.cfg.larp_folder.trim());
        let Some(entry) = mod_files::find_game_entrypoint(&larp_dir) else {
            self.set_toast("No launch script or larp.exe found in larp Folder.", ACCENT_AMBER);
            return;
        };
        let ipc_path = config::effective_ipc_path(&self.cfg);
        let log_path = mod_files::resolve_game_log(&larp_dir);
        let env_vars = config::game_env_vars(&self.cfg, &ipc_path, Some(&log_path));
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

    fn render_header(&mut self, ui: &mut egui::Ui) {
        let st = self.ipc.status().clone();
        let upd = self.updater.state();
        let dot_color = match st.overall {
            OverallStatus::Offline => STATUS_GRAY,
            OverallStatus::HostingWaiting => ACCENT_BLUE,
            OverallStatus::Connecting => ACCENT_AMBER,
            OverallStatus::Connected => ACCENT_GREEN,
            OverallStatus::Error => ACCENT_RED,
        };

        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("larp-coop").font(FontId::proportional(20.0)).strong().color(TEXT_PRIMARY));
                ui.label(RichText::new(format!("v{}", env!("CARGO_PKG_VERSION"))).small().color(TEXT_MUTED));
                ui.add_space(6.0);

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
                        ui.label(RichText::new(format!("Update available: v{}", rel.version)).small().strong().color(ACCENT_AMBER));
                        let btn = egui::Button::new(RichText::new("Update Now").small().strong().color(Color32::BLACK))
                            .fill(ACCENT_GREEN)
                            .stroke(Stroke::new(1.0, ACCENT_GREEN))
                            .corner_radius(CornerRadius::same(5));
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
                        let short = if msg.len() > 48 { format!("{}...", &msg[..45]) } else { msg.clone() };
                        ui.label(RichText::new(format!("Error: {short}")).small().color(ACCENT_RED)).on_hover_text(msg);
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
                                let (rect, _) = ui.allocate_exact_size(Vec2::splat(9.0), egui::Sense::hover());
                                ui.painter().circle_filled(rect.center(), 4.5, dot_color);
                                ui.label(RichText::new(st.overall.label()).strong().color(dot_color));
                            });
                        });

                    if st.bridge_live && st.rtt_ms > 0 {
                        ui.label(RichText::new(format!("RTT {} ms · delay {} ms", st.rtt_ms, st.interp_delay_ms)).small().color(TEXT_MUTED));
                    }
                });
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            // Live game telemetry + connected peers
            ui.horizontal_wrapped(|ui| {
                let (game_text, game_col) = if st.game_live {
                    let state_name = match st.attach_state {
                        AttachState::Attached => format!("Attached ({}/{} cmds, {} stand-in(s))", st.natives_found, st.natives_total, st.stand_ins),
                        AttachState::WaitingScripts => "Waiting for scripts...".into(),
                        AttachState::Searching => "Searching for build 1.0.2.1...".into(),
                        AttachState::UnsupportedBuild => "Unsupported build".into(),
                        AttachState::Conflict => "Mod hook conflict".into(),
                        AttachState::Error => format!("Error: {}", st.last_error),
                        AttachState::Stopped => "Stopped after error".into(),
                        AttachState::None => "Starting...".into(),
                    };
                    let col = match st.attach_state {
                        AttachState::Attached => ACCENT_GREEN,
                        AttachState::Searching | AttachState::WaitingScripts | AttachState::None => ACCENT_AMBER,
                        _ => ACCENT_RED,
                    };
                    (format!("Game: {state_name}"), col)
                } else {
                    ("Game: Not detected (waiting for larp.exe)".into(), TEXT_MUTED)
                };
                ui.label(RichText::new(game_text).small().color(game_col));

                if st.game_live && st.in_mission {
                    pill(ui, "Mission", ACCENT_BLUE);
                }
                if st.game_live && (st.in_cutscene || st.cutscene_hold) {
                    pill(ui, if st.cutscene_hold { "Cutscene Hold" } else { "Cutscene" }, ACCENT_AMBER);
                }
                if st.game_live && st.mirror_npcs_count > 0 {
                    pill(ui, &format!("{} Mirror NPCs", st.mirror_npcs_count), ACCENT_BLUE);
                }
                if st.game_live && st.local_cash >= 0 {
                    pill(ui, &format!("Cash: {}", st.local_cash), ACCENT_GREEN);
                }
                if let Some(line) = st.local_revive.as_deref().filter(|_| st.game_live) {
                    pill(ui, line, ACCENT_RED);
                }
                if st.game_live && st.local_paused {
                    pill(ui, "(Paused)", ACCENT_AMBER);
                }
            });

            if st.game_live {
                ui.add_space(3.0);
                let max_pool = st.ped_pool_pct.into_iter().chain(st.veh_pool_pct).max().unwrap_or(0);
                let bubble_col = if max_pool >= 80 {
                    ACCENT_RED
                } else if max_pool >= 65 {
                    ACCENT_AMBER
                } else {
                    TEXT_MUTED
                };
                ui.label(RichText::new(ipc_watch::bubble_telemetry_line(&st)).small().color(bubble_col));
            }

            if st.bridge_live {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    let phase_str = match st.phase {
                        SessionPhase::Hosting => "Hosting",
                        SessionPhase::Joined => "Joined",
                        SessionPhase::Connecting => "Connecting",
                        SessionPhase::Lost => "Reconnecting",
                        SessionPhase::Refused => "Refused",
                        SessionPhase::Off => "Off",
                    };
                    ui.label(RichText::new(format!("Session: {phase_str} · You: {}", st.local_role)).small().color(TEXT_MUTED));
                    if st.remotes.is_empty() {
                        ui.label(RichText::new("· No remote players yet").small().color(TEXT_MUTED));
                    } else {
                        for p in &st.remotes {
                            let info = ipc_watch::remote_label(p);
                            let col = if p.paused {
                                ACCENT_AMBER
                            } else if p.downed || p.revive.is_some() {
                                ACCENT_RED
                            } else {
                                ACCENT_BLUE
                            };
                            pill(ui, &info, col);
                        }
                    }
                });
            } else if let Some(err) = self.procs.last_error() {
                ui.add_space(4.0);
                ui.label(RichText::new(format!("Bridge error: {err}")).small().color(ACCENT_RED));
            }
        });
    }

    fn render_mode_and_session(&mut self, ui: &mut egui::Ui, running: bool) {
        card_frame().show(ui, |ui| {
            // Mode selector tabs
            ui.horizontal(|ui| {
                ui.label(RichText::new("Mode").strong().color(TEXT_PRIMARY));
                ui.add_space(8.0);
                ui.add_enabled_ui(!running, |ui| {
                    for (mode, label) in [(Mode::Host, "Host"), (Mode::Join, "Join"), (Mode::TestBot, "Test Bot")] {
                        let selected = self.cfg.mode == mode;
                        let btn = egui::Button::new(RichText::new(label).strong().color(if selected { Color32::BLACK } else { TEXT_PRIMARY }))
                            .fill(if selected { ACCENT_BLUE } else { BG_WINDOW })
                            .stroke(Stroke::new(1.0, if selected { ACCENT_BLUE } else { BORDER_SUBTLE }))
                            .corner_radius(CornerRadius::same(6))
                            .min_size(Vec2::new(92.0, 28.0));
                        if ui.add(btn).clicked() {
                            self.cfg.set_mode(mode);
                            self.mark_dirty();
                        }
                    }
                });
                if running {
                    ui.label(RichText::new("(Stop bridge to switch mode)").small().color(TEXT_MUTED));
                }
            });

            ui.add_space(8.0);

            egui::Grid::new("session_grid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                // Row 1: Player Name + Role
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
                            .width(120.0)
                            .show_ui(ui, |ui| {
                                for r in [Role::Primary, Role::Secondary, Role::Auto] {
                                    if ui.selectable_value(&mut self.cfg.role, r, r.label()).changed() {
                                        self.mark_dirty();
                                    }
                                }
                            });
                    });
                });
                ui.end_row();

                // Row 2: Session Secret
                ui.label(RichText::new("Session Secret").color(TEXT_MUTED));
                ui.horizontal(|ui| {
                    let edit = egui::TextEdit::singleline(&mut self.cfg.secret)
                        .password(!self.show_secret)
                        .hint_text(if self.cfg.mode == Mode::TestBot { "Optional (default: solo-bot-test)" } else { "Shared secret passphrase" })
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

                // Row 3: Mode-specific fields
                match self.cfg.mode {
                    Mode::Host => {
                        ui.label(RichText::new("UDP Port").color(TEXT_MUTED));
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(!running, egui::TextEdit::singleline(&mut self.port_text).desired_width(80.0))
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
                    }
                    Mode::Join => {
                        ui.label(RichText::new("Host Address").color(TEXT_MUTED));
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    !running,
                                    egui::TextEdit::singleline(&mut self.cfg.host_address)
                                        .hint_text("100.x.x.x:27060 or host IP")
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
                    }
                    Mode::TestBot => {
                        ui.label(RichText::new("Local Test").color(TEXT_MUTED));
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Port").color(TEXT_MUTED));
                            if ui
                                .add_enabled(!running, egui::TextEdit::singleline(&mut self.port_text).desired_width(70.0))
                                .changed()
                                && let Ok(p) = self.port_text.trim().parse::<u16>()
                                && p != 0
                            {
                                self.cfg.port = p;
                                self.mark_dirty();
                            }
                            ui.add_space(12.0);
                            if ui.add_enabled(!running, egui::Checkbox::new(&mut self.cfg.bot_vehicle_demo, "Vehicle Demo (walk & drive)")).changed() {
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
        });
    }

    fn render_advanced(&mut self, ui: &mut egui::Ui, running: bool) {
        card_frame().show(ui, |ui| {
            egui::CollapsingHeader::new(RichText::new("Advanced / Feature Toggles").strong().color(TEXT_PRIMARY))
                .default_open(false)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    ui.add_enabled_ui(!running, |ui| {
                        let t = &mut self.cfg.toggles;
                        let mut changed = false;
                        egui::Grid::new("toggles_grid").num_columns(2).spacing([24.0, 4.0]).show(ui, |ui| {
                            changed |= ui.checkbox(&mut t.auto_role_switch, "Auto Role Switch").changed();
                            changed |= ui.checkbox(&mut t.combat, "Combat & Weapons").changed();
                            ui.end_row();
                            changed |= ui.checkbox(&mut t.down_state, "Down-State Revive").changed();
                            changed |= ui.checkbox(&mut t.combat_mirror, "Combat Mirror (Missions)").changed();
                            ui.end_row();
                            changed |= ui.checkbox(&mut t.share_cash, "Shared Mission Cash").changed();
                            changed |= ui.checkbox(&mut t.clock_sync, "Clock & Weather Sync").changed();
                            ui.end_row();
                            changed |= ui.checkbox(&mut t.beside_host, "Spawn Beside Host").changed();
                            changed |= ui.checkbox(&mut t.map_blips, "Map Blips & Waypoints").changed();
                            ui.end_row();
                            changed |= ui.checkbox(&mut t.world_traffic, "Sync nearby street traffic & crowd").changed();
                            ui.end_row();
                        });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("IPC File").small().color(TEXT_MUTED));
                            let ipc_hint = coop_ipc::default_path().to_string_lossy().into_owned();
                            if ui
                                .add(egui::TextEdit::singleline(&mut self.cfg.ipc_path).hint_text(ipc_hint).desired_width(340.0))
                                .changed()
                            {
                                changed = true;
                            }
                            if ui.button("Reset Defaults").clicked() {
                                self.cfg.toggles = FeatureToggles::default();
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
        ui.horizontal(|ui| {
            if running {
                let stop_btn = egui::Button::new(RichText::new("Stop Bridge").strong().color(Color32::WHITE))
                    .fill(ACCENT_RED)
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(145.0, 36.0));
                if ui.add(stop_btn).clicked() {
                    self.stop_bridge();
                }
            } else {
                let start_btn = egui::Button::new(RichText::new("Start Bridge").strong().color(Color32::BLACK))
                    .fill(ACCENT_GREEN)
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(145.0, 36.0));
                if ui.add(start_btn).clicked() {
                    self.start_bridge();
                }
            }

            let entry = mod_files::find_game_entrypoint(Path::new(self.cfg.larp_folder.trim()));
            let launch_btn = egui::Button::new(RichText::new("Launch larp").strong().color(TEXT_PRIMARY))
                .fill(BG_CARD)
                .stroke(Stroke::new(1.0, ACCENT_BLUE))
                .corner_radius(CornerRadius::same(7))
                .min_size(Vec2::new(130.0, 36.0));
            let resp = ui.add_enabled(entry.is_some(), launch_btn);
            let resp = match &entry {
                Some(p) => resp.on_hover_text(format!("Launches {} with active feature toggles", p.display())),
                None => resp.on_disabled_hover_text("Select a valid larp folder containing play.sh or larp.exe"),
            };
            if resp.clicked() {
                self.launch_larp();
            }

            if let Some((msg, col, at)) = &self.toast {
                if at.elapsed() < Duration::from_secs(5) {
                    ui.add_space(10.0);
                    ui.label(RichText::new(msg).color(*col));
                } else {
                    self.toast = None;
                }
            }
        });
    }

    fn export_logs(&mut self, ctx: &egui::Context) {
        let bridge_logs = self.procs.logs_text();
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
            bridge_logs: &bridge_logs,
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
                for (tab, label) in [(LogView::Bridge, "Bridge Log"), (LogView::Game, "Game Log (larp-coop.log)")] {
                    let selected = self.log_view == tab;
                    if ui.selectable_label(selected, RichText::new(label).strong()).clicked() {
                        self.log_view = tab;
                        if tab == LogView::Game {
                            self.refresh_game_log();
                        }
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("Report Bug")
                        .on_hover_text("Exports all sanitized logs (.zip) and opens a pre-filled GitHub issue")
                        .clicked()
                    {
                        self.report_bug(ui.ctx());
                    }
                    let exp_btn = egui::Button::new(RichText::new("Export Logs").color(TEXT_PRIMARY))
                        .stroke(Stroke::new(1.0, ACCENT_BLUE))
                        .corner_radius(CornerRadius::same(5));
                    if ui
                        .add(exp_btn)
                        .on_hover_text("Bundles game, bridge, IPC and crash logs into a single .zip (session secret redacted)")
                        .clicked()
                    {
                        self.export_logs(ui.ctx());
                    }
                    if ui.button("Copy Log").clicked() {
                        let text = match self.log_view {
                            LogView::Bridge => self.procs.logs_text(),
                            LogView::Game => self.game_log_cache.clone(),
                        };
                        ui.ctx().copy_text(text);
                        self.set_toast("Copied log to clipboard.", ACCENT_BLUE);
                    }
                    match self.log_view {
                        LogView::Bridge => {
                            if ui.button("Clear").clicked() {
                                self.procs.clear_logs();
                            }
                        }
                        LogView::Game => {
                            if ui.button("Refresh").clicked() {
                                self.refresh_game_log();
                            }
                        }
                    }
                });
            });

            ui.add_space(6.0);
            let content = match self.log_view {
                LogView::Bridge => {
                    let t = self.procs.logs_text();
                    if t.is_empty() {
                        format!(
                            "Bridge idle. IPC file: {}\nClick 'Start Bridge' to begin.\n",
                            self.ipc.path().display()
                        )
                    } else {
                        t
                    }
                }
                LogView::Game => self.game_log_cache.clone(),
            };

            egui::Frame::new()
                .fill(BG_TERMINAL)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(8))
                .show(ui, |ui| {
                    let avail = ui.available_height().max(110.0);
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
}

impl eframe::App for LauncherApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let running = self.procs.is_running();
        if self.last_ipc_poll.elapsed() >= Duration::from_millis(200) {
            self.ipc.poll(running, self.procs.last_error());
            self.last_ipc_poll = Instant::now();
        }
        if self.log_view == LogView::Game && self.last_game_log_poll.elapsed() >= Duration::from_secs(1) {
            self.refresh_game_log();
        }
        self.save_if_dirty(false);
        if !self.restarting && matches!(self.updater.state(), UpdateState::Restarting { .. }) {
            self.restarting = true;
            self.save_if_dirty(true);
            self.procs.stop_all();
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        // Keep live status & logs updating smoothly even when window is unfocused.
        ui.ctx().request_repaint_after(Duration::from_millis(250));

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG_WINDOW).inner_margin(Margin::same(14)))
            .show(ui, |ui| {
                self.render_header(ui);
                ui.add_space(8.0);
                self.render_mode_and_session(ui, running);
                ui.add_space(8.0);
                self.render_mod_card(ui);
                ui.add_space(8.0);
                self.render_advanced(ui, running);
                ui.add_space(10.0);
                self.render_actions(ui, running);
                ui.add_space(10.0);
                self.render_logs(ui);
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_if_dirty(true);
        self.procs.stop_all();
    }
}

fn apply_dark_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_WINDOW;
    visuals.window_fill = BG_CARD;
    visuals.extreme_bg_color = BG_TERMINAL;
    visuals.faint_bg_color = Color32::from_rgb(20, 25, 35);
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(31, 38, 52);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(40, 49, 68);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_BLUE);
    visuals.widgets.active.bg_fill = Color32::from_rgb(49, 61, 85);
    visuals.selection.bg_fill = ACCENT_BLUE.linear_multiply(0.35);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_BLUE);
    ctx.set_visuals(visuals);
}

fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 10))
}

fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.linear_multiply(0.15))
        .stroke(Stroke::new(1.0, color.linear_multiply(0.75)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).small().strong().color(color));
        });
}
