//! Persistent launcher configuration (`larp-coop-launcher.ini`), CLI argument
//! builders for `coop-server` and `coop-client`, and game environment variables.

use std::fs;
use std::path::{Path, PathBuf};

use coop_ipc::feature;
use coop_proto::PopProfile;

pub const CONFIG_FILE_NAME: &str = "larp-coop-launcher.ini";
pub const DEFAULT_PORT: u16 = coop_proto::DEFAULT_PORT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    HostPlay,
    Connect,
    DedicatedServer,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::HostPlay => "host_play",
            Mode::Connect => "connect",
            Mode::DedicatedServer => "server",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::HostPlay => "Host Server + Play",
            Mode::Connect => "Connect to Server",
            Mode::DedicatedServer => "Dedicated Server Only",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "host_play" | "host" => Some(Mode::HostPlay),
            "connect" | "join" => Some(Mode::Connect),
            "server" | "dedicated" | "dedicated_server" => Some(Mode::DedicatedServer),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Auto,
    Primary,
    Secondary,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Auto => "auto",
            Role::Primary => "primary",
            Role::Secondary => "secondary",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Role::Auto => "Auto (Recommended)",
            Role::Primary => "Primary",
            Role::Secondary => "Secondary",
        }
    }

    pub fn parse(s: &str) -> Option<Role> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "any" | "0" => Some(Role::Auto),
            "primary" | "p1" | "1" => Some(Role::Primary),
            "secondary" | "p2" | "2" => Some(Role::Secondary),
            _ => None,
        }
    }
}

pub const POP_PROFILES: [PopProfile; 5] = [
    PopProfile::Off,
    PopProfile::Light,
    PopProfile::Medium,
    PopProfile::Heavy,
    PopProfile::Full,
];

pub fn pop_profile_label(p: PopProfile) -> &'static str {
    match p {
        PopProfile::Off => "Off (Disabled)",
        PopProfile::Light => "Light (6 cars / 12 peds — legacy cap)",
        PopProfile::Medium => "Medium (12 cars / 24 peds — legacy cap)",
        PopProfile::Heavy => "Heavy (20 cars / 36 peds — legacy cap)",
        PopProfile::Full => "Full (All Shared-Zone — Recommended)",
    }
}

pub fn parse_pop_profile(s: &str) -> Option<PopProfile> {
    PopProfile::parse(s)
}

/// Result of reading an existing `.ini` file without mutating disk: preserves the user's
/// chosen profile while flagging legacy capped profiles (`Light`/`Medium`/`Heavy`) so the UI
/// can offer an explicit one-click switch to `PopProfile::Full`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedConfig {
    pub config: LauncherConfig,
    /// `Some(p)` only when the loaded `.ini` explicitly requested a capped legacy profile
    /// (`Light`, `Medium`, or `Heavy`). `None` for fresh configs, omitted keys (which inherit
    /// `Full`), explicit `Off`, or explicit `Full`.
    pub legacy_capped_pop_profile: Option<PopProfile>,
}

/// Subsystem toggles mapped directly to `coop_ipc::feature` flags (Phase 1–4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureToggles {
    pub players: bool,
    pub outfits: bool,
    pub blips: bool,
    pub waypoints: bool,
    pub clock_weather: bool,
    pub role_switch: bool,
    pub dedup_secondary: bool,
    /// Phase 2: shared vehicles with network ownership.
    pub vehicles: bool,
    /// Phase 3: impacts, ragdoll hold, weapon/aim/gunfire/explosion visuals.
    pub combat: bool,
    /// Phase 3: server-authoritative revive & clean respawn.
    pub revive: bool,
    /// Phase 3: unified party wanted level.
    pub shared_wanted: bool,
    /// Phase 4: zone-owned open-world traffic & pedestrians.
    pub open_world: bool,
    /// Phase 4: synced police cruisers & officers with local cop suppression.
    pub police_ai: bool,
    /// Phase 4: mirrored mission hostiles & damage forwarding.
    pub mission_wingman: bool,
    /// Reserved legacy toggle kept for INI backward compatibility (raw pose hook retired).
    pub pose_sync: bool,
}

impl Default for FeatureToggles {
    fn default() -> FeatureToggles {
        FeatureToggles {
            players: true,
            outfits: true,
            blips: true,
            waypoints: true,
            clock_weather: true,
            role_switch: true,
            dedup_secondary: true,
            vehicles: true,
            combat: true,
            revive: true,
            shared_wanted: true,
            open_world: true,
            police_ai: true,
            mission_wingman: true,
            pose_sync: false,
        }
    }
}

impl FeatureToggles {
    #[cfg(test)]
    pub fn to_feature_flags(self) -> u32 {
        self.to_feature_flags_for(PopProfile::Light)
    }

    pub fn to_feature_flags_for(self, profile: PopProfile) -> u32 {
        let mut mask = 0u32;
        if self.players {
            mask |= feature::PLAYERS;
        }
        if self.outfits {
            mask |= feature::OUTFITS;
        }
        if self.blips {
            mask |= feature::BLIPS;
        }
        if self.waypoints {
            mask |= feature::WAYPOINTS;
        }
        if self.clock_weather {
            mask |= feature::CLOCK_WEATHER;
        }
        if self.role_switch {
            mask |= feature::ROLE_SWITCH;
        }
        if self.dedup_secondary {
            mask |= feature::DEDUP_SECONDARY;
        }
        if self.pose_sync {
            mask |= feature::POSE_SYNC;
        }
        if self.vehicles {
            mask |= feature::VEHICLES;
        }
        if self.combat {
            mask |= feature::COMBAT;
        }
        if self.revive {
            mask |= feature::REVIVE;
        }
        if self.shared_wanted {
            mask |= feature::SHARED_WANTED;
        }
        if profile != PopProfile::Off {
            if self.open_world {
                mask |= feature::OPEN_WORLD;
            }
            if self.police_ai {
                mask |= feature::POLICE_AI;
            }
            if self.mission_wingman {
                mask |= feature::MISSION_WINGMAN;
            }
        }
        mask
    }
}

pub const WEATHER_PRESETS: &[&str] = &["clear", "extrasunny", "clouds", "overcast", "rain", "thunder", "foggy", "snow"];

/// One user-saved story/custom character entry persisted in `larp-coop-launcher.ini`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FavoriteCharacter {
    pub name: String,
    pub model_key: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherConfig {
    pub mode: Mode,
    pub player_name: String,
    pub secret: String,
    pub role: Role,
    pub server_address: String,
    pub port: u16,
    pub max_players: u8,
    pub clock_start: String,
    pub weather: String,
    pub pop_profile: PopProfile,
    pub larp_folder: String,
    pub ipc_path: String,
    pub auto_sync_save: bool,
    pub auto_restore_save: bool,
    /// Skips only the startup intro movie (`LARP_SKIP_INTRO=1`), leaving all in-game/mission movies intact.
    pub skip_intro: bool,
    pub toggles: FeatureToggles,
    /// Optional custom 64-bit model key for the Test Bot (`0` = automatic role model).
    pub bot_model_key: u64,
    /// User-saved character roster (`favorite_char=<label>|0x<hex>`).
    pub favorites: Vec<FavoriteCharacter>,
}

impl Default for LauncherConfig {
    fn default() -> LauncherConfig {
        LauncherConfig {
            mode: Mode::HostPlay,
            player_name: "Player1".into(),
            secret: String::new(),
            role: Role::Auto,
            server_address: String::new(),
            port: DEFAULT_PORT,
            max_players: 4,
            clock_start: "12:00".into(),
            weather: "clear".into(),
            pop_profile: PopProfile::Full,
            larp_folder: String::new(),
            ipc_path: String::new(),
            auto_sync_save: true,
            auto_restore_save: true,
            skip_intro: true,
            toggles: FeatureToggles::default(),
            bot_model_key: 0,
            favorites: Vec::new(),
        }
    }
}

impl LauncherConfig {
    pub fn set_mode(&mut self, next: Mode) {
        if self.mode == next {
            return;
        }
        self.mode = next;
        match next {
            Mode::HostPlay => {
                if self.player_name.trim().is_empty() || self.player_name == "Player2" {
                    self.player_name = "Player1".into();
                }
            }
            Mode::Connect => {
                if self.player_name.trim().is_empty() || self.player_name == "Player1" {
                    self.player_name = "Player2".into();
                }
            }
            Mode::DedicatedServer => {}
        }
    }

    pub fn to_ini(&self) -> String {
        let b = |v: bool| if v { "1" } else { "0" };
        let clean = |s: &str| s.replace(['\r', '\n'], "");
        let mut out = format!(
            "# larp-coop v2 launcher configuration\n\
             mode={}\n\
             player_name={}\n\
             secret={}\n\
             role={}\n\
             server_address={}\n\
             port={}\n\
             max_players={}\n\
             clock_start={}\n\
             weather={}\n\
             pop_profile={}\n\
             larp_folder={}\n\
             ipc_path={}\n\
             auto_sync_save={}\n\
             auto_restore_save={}\n\
             skip_intro={}\n\
             players={}\n\
             outfits={}\n\
             blips={}\n\
             waypoints={}\n\
             clock_weather={}\n\
             role_switch={}\n\
             dedup_secondary={}\n\
             vehicles={}\n\
             combat={}\n\
             revive={}\n\
             shared_wanted={}\n\
             open_world={}\n\
             police_ai={}\n\
             mission_wingman={}\n\
             pose_sync={}\n",
            self.mode.as_str(),
            clean(&self.player_name),
            clean(&self.secret),
            self.role.as_str(),
            clean(&self.server_address),
            self.port,
            self.max_players.clamp(1, 4),
            clean(&self.clock_start),
            clean(&self.weather),
            self.pop_profile.name(),
            clean(&self.larp_folder),
            clean(&self.ipc_path),
            b(self.auto_sync_save),
            b(self.auto_restore_save),
            b(self.skip_intro),
            b(self.toggles.players),
            b(self.toggles.outfits),
            b(self.toggles.blips),
            b(self.toggles.waypoints),
            b(self.toggles.clock_weather),
            b(self.toggles.role_switch),
            b(self.toggles.dedup_secondary),
            b(self.toggles.vehicles),
            b(self.toggles.combat),
            b(self.toggles.revive),
            b(self.toggles.shared_wanted),
            b(self.toggles.open_world),
            b(self.toggles.police_ai),
            b(self.toggles.mission_wingman),
            b(self.toggles.pose_sync),
        );
        if self.bot_model_key != 0 {
            out.push_str(&format!("bot_model_key={:#018x}\n", self.bot_model_key));
        }
        for fav in &self.favorites {
            let safe_name = clean(&fav.name).replace('|', "-");
            if !safe_name.trim().is_empty() && fav.model_key != 0 {
                out.push_str(&format!("favorite_char={}|{:#018x}\n", safe_name.trim(), fav.model_key));
            }
        }
        out
    }

    #[cfg(test)]
    pub fn from_ini(text: &str) -> LauncherConfig {
        Self::parse_ini_with_migration_info(text).config
    }

    /// Parses `.ini` text without modifying any files on disk and records whether an explicit
    /// legacy capped population profile (`Light`, `Medium`, or `Heavy`) was loaded.
    pub fn parse_ini_with_migration_info(text: &str) -> LoadedConfig {
        let mut cfg = LauncherConfig::default();
        let mut explicit_pop_profile: Option<PopProfile> = None;
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let key = k.trim();
            let val = v.trim();
            let parse_bool = |s: &str| match s.to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Some(true),
                "0" | "false" | "no" | "off" => Some(false),
                _ => None,
            };
            match key {
                "mode" => {
                    if let Some(m) = Mode::parse(val) {
                        cfg.mode = m;
                    }
                }
                "player_name" => cfg.player_name = val.to_owned(),
                "secret" => cfg.secret = val.to_owned(),
                "role" => {
                    if let Some(r) = Role::parse(val) {
                        cfg.role = r;
                    }
                }
                "server_address" | "host_address" => cfg.server_address = val.to_owned(),
                "port" => {
                    if let Ok(p) = val.parse::<u16>()
                        && p != 0
                    {
                        cfg.port = p;
                    }
                }
                "max_players" => {
                    if let Ok(n) = val.parse::<u8>()
                        && (1..=4).contains(&n)
                    {
                        cfg.max_players = n;
                    }
                }
                "clock_start" if !val.is_empty() => cfg.clock_start = val.to_owned(),
                "weather" if !val.is_empty() => cfg.weather = val.to_owned(),
                "pop_profile" => {
                    if let Some(p) = parse_pop_profile(val) {
                        cfg.pop_profile = p;
                        explicit_pop_profile = Some(p);
                    }
                }
                "larp_folder" => cfg.larp_folder = val.to_owned(),
                "ipc_path" => cfg.ipc_path = val.to_owned(),
                "auto_sync_save" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.auto_sync_save = v;
                    }
                }
                "auto_restore_save" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.auto_restore_save = v;
                    }
                }
                "skip_intro" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.skip_intro = v;
                    }
                }
                "players" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.players = v;
                    }
                }
                "outfits" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.outfits = v;
                    }
                }
                "blips" | "map_blips" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.blips = v;
                    }
                }
                "waypoints" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.waypoints = v;
                    }
                }
                "clock_weather" | "clock_sync" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.clock_weather = v;
                    }
                }
                "role_switch" | "auto_role_switch" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.role_switch = v;
                    }
                }
                "dedup_secondary" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.dedup_secondary = v;
                    }
                }
                "vehicles" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.vehicles = v;
                    }
                }
                "combat" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.combat = v;
                    }
                }
                "revive" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.revive = v;
                    }
                }
                "shared_wanted" | "wanted" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.shared_wanted = v;
                    }
                }
                "open_world" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.open_world = v;
                    }
                }
                "police_ai" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.police_ai = v;
                    }
                }
                "mission_wingman" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.mission_wingman = v;
                    }
                }
                "pose_sync" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.pose_sync = v;
                    }
                }
                "bot_model_key" => {
                    if let Some(k) = coop_proto::parse_model_key(val) {
                        cfg.bot_model_key = k;
                    }
                }
                "favorite_char" => {
                    if let Some((raw_name, raw_key)) = val.split_once('|') {
                        let name = raw_name.trim();
                        if !name.is_empty()
                            && let Some(model_key) = coop_proto::parse_model_key(raw_key)
                            && !cfg.favorites.iter().any(|f| f.model_key == model_key)
                        {
                            cfg.favorites.push(FavoriteCharacter { name: name.to_owned(), model_key });
                        }
                    }
                }
                _ => {}
            }
        }
        let legacy_capped_pop_profile = explicit_pop_profile.filter(|p| {
            matches!(p, PopProfile::Light | PopProfile::Medium | PopProfile::Heavy)
        });
        LoadedConfig { config: cfg, legacy_capped_pop_profile }
    }

    /// Reads an existing `.ini` file strictly read-only (never rewrites disk) and returns both
    /// the parsed config and any explicit legacy capped population-profile migration hint.
    pub fn load_with_migration_info(path: &Path) -> LoadedConfig {
        fs::read_to_string(path).map(|s| Self::parse_ini_with_migration_info(&s)).unwrap_or_else(|_| LoadedConfig {
            config: LauncherConfig::default(),
            legacy_capped_pop_profile: None,
        })
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        // The config contains the session key. Restrict newly created files on Unix.
        let mut options = fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.write(true).create(true).truncate(true).open(path)?;
        std::io::Write::write_all(&mut file, self.to_ini().as_bytes())
    }
}

/// Chooses the config file location: next to the launcher when writable, else
/// in the user's standard config directory.
pub fn config_file_path(launcher_dir: &Path) -> PathBuf {
    let beside = launcher_dir.join(CONFIG_FILE_NAME);
    if beside.exists() {
        return beside;
    }
    if let Ok(meta) = fs::metadata(launcher_dir)
        && !meta.permissions().readonly()
    {
        return beside;
    }
    user_config_dir().join(CONFIG_FILE_NAME)
}

fn user_config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(app) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(app).join("larp-coop");
        }
        std::env::temp_dir().join("larp-coop")
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("larp-coop");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".config").join("larp-coop");
        }
        PathBuf::from("/tmp").join("larp-coop")
    }
}

/// Normalizes a server address by appending `:<default_port>` when no port is given.
pub fn format_server_target(addr: &str, default_port: u16) -> String {
    let t = addr.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.starts_with('[') {
        if t.contains("]:") {
            return t.to_owned();
        }
        return format!("{t}:{default_port}");
    }
    if t.contains(':') {
        return t.to_owned();
    }
    format!("{t}:{default_port}")
}

/// Generate a fresh 128-bit key from the operating system.
pub fn generate_secret() -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

/// Resolves the effective IPC file path from config, env var, co-located `mods/`
/// folder (next to `larp_coop.dll`, avoiding Windows `%TEMP%` ACL/elevation blocks
/// and `launch.ps1` `LARP_*` environment clearing), or platform default.
pub fn effective_ipc_path(cfg: &LauncherConfig) -> PathBuf {
    let custom = cfg.ipc_path.trim();
    if !custom.is_empty() {
        return PathBuf::from(custom);
    }
    if let Some(env_p) = coop_ipc::explicit_env_path() {
        return env_p;
    }
    let larp_trimmed = cfg.larp_folder.trim();
    if !larp_trimmed.is_empty() {
        let larp_dir = Path::new(larp_trimmed);
        if crate::mod_files::looks_like_larp_folder(larp_dir) {
            return crate::mod_files::resolve_mods_dir(larp_dir).join(coop_ipc::FILE_NAME);
        }
    }
    coop_ipc::default_path()
}

/// Builds the `coop-server` CLI argument list.
pub fn build_server_args(cfg: &LauncherConfig, server_log: Option<&Path>) -> Result<Vec<String>, String> {
    let secret = cfg.secret.trim();
    if secret.is_empty() {
        return Err("Enter a session secret before starting the server.".into());
    }
    let port = if cfg.port == 0 { DEFAULT_PORT } else { cfg.port };
    let mut args = vec![
        "--bind".into(),
        format!("0.0.0.0:{port}"),
        "--secret".into(),
        secret.to_owned(),
        "--max-players".into(),
        cfg.max_players.clamp(1, 4).to_string(),
        "--clock-start".into(),
        if cfg.clock_start.trim().is_empty() { "12:00".into() } else { cfg.clock_start.trim().to_owned() },
        "--weather".into(),
        if cfg.weather.trim().is_empty() { "clear".into() } else { cfg.weather.trim().to_owned() },
        "--pop-profile".into(),
        cfg.pop_profile.name().into(),
    ];
    if let Some(log) = server_log {
        args.push("--log".into());
        args.push(log.to_string_lossy().into_owned());
    }
    let larp_trimmed = cfg.larp_folder.trim();
    if !larp_trimmed.is_empty()
        && let Some(saves_dir) = crate::mod_files::resolve_saves_dir(Path::new(larp_trimmed))
    {
        args.push("--save-dir".into());
        args.push(saves_dir.to_string_lossy().into_owned());
    }
    Ok(args)
}

/// Builds the `coop-client` CLI argument list (`target_override` used in `HostPlay` -> `127.0.0.1:<port>`).
pub fn build_client_args(
    cfg: &LauncherConfig,
    ipc_path: &Path,
    target_override: Option<&str>,
    client_log: Option<&Path>,
) -> Result<Vec<String>, String> {
    let secret = cfg.secret.trim();
    if secret.is_empty() {
        return Err("Enter the session secret before connecting.".into());
    }
    let port = if cfg.port == 0 { DEFAULT_PORT } else { cfg.port };
    let target = match target_override {
        Some(t) => t.to_owned(),
        None => {
            let formatted = format_server_target(&cfg.server_address, port);
            let valid = formatted.rsplit_once(':').is_some_and(|(host, port)| {
                let host_ok = if host.contains(':') {
                    host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).is_some_and(|h| h.parse::<std::net::Ipv6Addr>().is_ok())
                } else {
                    !host.is_empty() && !host.contains(['/', '?', '#', '@']) && !host.chars().any(char::is_whitespace)
                };
                host_ok && port.parse::<u16>().is_ok_and(|p| p > 0)
            });
            if !valid {
                return Err("Enter a server IP or hostname and a port from 1 to 65535.".into());
            }
            formatted
        }
    };
    let name = cfg.player_name.trim();
    let default_name = if cfg.mode == Mode::HostPlay { "Player1" } else { "Player2" };
    let mut args = vec![
        "--server".into(),
        target,
        "--secret".into(),
        secret.to_owned(),
        "--name".into(),
        if name.is_empty() { default_name.into() } else { name.to_owned() },
        "--role".into(),
        cfg.role.as_str().into(),
        "--ipc".into(),
        ipc_path.to_string_lossy().into_owned(),
        "--features".into(),
        cfg.toggles.to_feature_flags_for(cfg.pop_profile).to_string(),
    ];
    if let Some(log) = client_log {
        args.push("--log".into());
        args.push(log.to_string_lossy().into_owned());
    }
    Ok(args)
}

/// Environment variables passed when launching `larp` from the GUI.
///
/// Both `LARP_COOP_*` and `COOP_*` (non-`LARP_` prefix) variables are emitted
/// because Windows `series-x.cmd` / `launch.ps1` clears `env:LARP_*`.
pub fn game_env_vars(cfg: &LauncherConfig, ipc_path: &Path, log_path: Option<&Path>) -> Vec<(String, String)> {
    let ipc_str = ipc_path.to_string_lossy().into_owned();
    let mut vars = vec![
        ("LARP_NO_MODS".into(), "0".into()),
        ("LARP_SKIP_INTRO".into(), if cfg.skip_intro { "1" } else { "0" }.into()),
        ("LARP_COOP_IPC".into(), ipc_str.clone()),
        ("COOP_IPC_PATH".into(), ipc_str),
    ];
    if let Some(lp) = log_path {
        let lp_str = lp.to_string_lossy().into_owned();
        vars.push(("LARP_COOP_LOG".into(), lp_str.clone()));
        vars.push(("COOP_LOG_PATH".into(), lp_str));
    }
    if !cfg.toggles.players {
        vars.push(("LARP_COOP_SPAWN".into(), "0".into()));
        vars.push(("COOP_SPAWN".into(), "0".into()));
    }
    if !cfg.toggles.role_switch {
        vars.push(("LARP_COOP_AUTO_ROLE_SWITCH".into(), "0".into()));
        vars.push(("COOP_AUTO_ROLE_SWITCH".into(), "0".into()));
    }
    if !cfg.toggles.dedup_secondary {
        vars.push(("LARP_COOP_DEDUP_SECONDARY".into(), "0".into()));
        vars.push(("COOP_DEDUP_SECONDARY".into(), "0".into()));
    }
    vars
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ini_roundtrips_all_v2_fields_and_migrates_v1_keys() {
        let cfg = LauncherConfig {
            mode: Mode::Connect,
            player_name: "Alice".into(),
            secret: "my-secret-42".into(),
            role: Role::Secondary,
            server_address: "100.64.0.10:27060".into(),
            port: 27065,
            max_players: 3,
            clock_start: "18:30".into(),
            weather: "rain".into(),
            pop_profile: PopProfile::Medium,
            larp_folder: "/opt/larp".into(),
            ipc_path: "/tmp/custom-v2.ipc".into(),
            auto_sync_save: false,
            auto_restore_save: false,
            skip_intro: false,
            toggles: FeatureToggles {
                players: true,
                outfits: false,
                blips: true,
                waypoints: false,
                clock_weather: false,
                role_switch: false,
                dedup_secondary: true,
                vehicles: false,
                combat: true,
                revive: false,
                shared_wanted: true,
                open_world: true,
                police_ai: false,
                mission_wingman: true,
                pose_sync: false,
            },
            bot_model_key: 0x1234_5678_9abc_def0,
            favorites: vec![FavoriteCharacter {
                name: "Sidekick".into(),
                model_key: coop_proto::SECONDARY_MODEL_KEY,
            }],
        };
        let ini = cfg.to_ini();
        assert_eq!(LauncherConfig::from_ini(&ini), cfg);

        // v1 backward-compat keys
        let v1 = "mode=join\nhost_address=100.1.2.3\nmap_blips=0\nclock_sync=0\nauto_role_switch=0\n";
        let p = LauncherConfig::from_ini(v1);
        assert_eq!(p.mode, Mode::Connect);
        assert_eq!(p.server_address, "100.1.2.3");
        assert!(!p.toggles.blips);
        assert!(!p.toggles.clock_weather);
        assert!(!p.toggles.role_switch);
        assert!(p.toggles.players);
        assert_eq!(p.pop_profile, PopProfile::Full);
        // A Phase 1 config file gets the alpha.3 defaults.
        assert!(p.toggles.vehicles && p.toggles.combat && p.toggles.revive && p.toggles.shared_wanted);
        assert!(p.toggles.open_world && p.toggles.police_ai && p.toggles.mission_wingman);
        assert_eq!(FeatureToggles::default().to_feature_flags(), feature::DEFAULT);
        assert_eq!(FeatureToggles::default().to_feature_flags_for(PopProfile::Off) & feature::PHASE4, 0);
        let off = FeatureToggles {
            vehicles: false,
            combat: false,
            revive: false,
            shared_wanted: false,
            open_world: false,
            police_ai: false,
            mission_wingman: false,
            ..FeatureToggles::default()
        };
        assert_eq!(off.to_feature_flags(), feature::PHASE1_DEFAULT);
        assert_eq!(off.to_feature_flags() & feature::WORLD_TRAFFIC, 0);
    }

    #[test]
    fn server_and_client_commands_include_expected_flags() {
        let cfg = LauncherConfig {
            mode: Mode::HostPlay,
            secret: "s3cr3t".into(),
            player_name: "HostOne".into(),
            port: 27060,
            max_players: 4,
            clock_start: "14:00".into(),
            weather: "clouds".into(),
            ..LauncherConfig::default()
        };
        let srv = build_server_args(&cfg, Some(Path::new("/tmp/server.log"))).unwrap();
        assert!(srv.contains(&"0.0.0.0:27060".into()));
        assert!(srv.contains(&"--clock-start".into()));
        assert!(srv.contains(&"--pop-profile".into()));
        assert!(srv.contains(&"full".into()));
        assert!(srv.contains(&"/tmp/server.log".into()));

        let cli = build_client_args(&cfg, Path::new("/tmp/v2.ipc"), Some("127.0.0.1:27060"), Some(Path::new("/tmp/client.log"))).unwrap();
        assert!(cli.contains(&"127.0.0.1:27060".into()));
        assert!(cli.contains(&feature::DEFAULT.to_string()));
        assert!(cli.contains(&"/tmp/client.log".into()));
    }

    #[test]
    fn server_target_adds_default_port_only_when_missing() {
        assert_eq!(format_server_target("100.80.1.2", 27060), "100.80.1.2:27060");
        assert_eq!(format_server_target("100.80.1.2:28000", 27060), "100.80.1.2:28000");
        assert_eq!(format_server_target("[::1]", 27060), "[::1]:27060");
        assert_eq!(format_server_target("   ", 27060), "");
    }

    #[test]
    fn direct_join_uses_invite_port_and_rejects_bad_addresses() {
        let mut cfg = LauncherConfig { mode: Mode::Connect, secret: "test".into(), ..Default::default() };
        for bad in ["", "http://example.org", ":5000", "host:0", "host:65536", "host:no", "host:70 key"] {
            cfg.server_address = bad.into();
            assert!(build_client_args(&cfg, Path::new("test.ipc"), None, None).is_err(), "{bad}");
        }
        cfg.server_address = " 203.0.113.8:30001 ".into();
        let args = build_client_args(&cfg, Path::new("test.ipc"), None, None).unwrap();
        assert_eq!(&args[..2], ["--server", "203.0.113.8:30001"]);
    }

    #[test]
    fn generated_secret_has_128_bits() {
        let s = generate_secret().unwrap();
        assert_eq!(s.len(), 32);
        assert!(s.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn skip_intro_emits_only_safe_intro_env_and_never_skip_bink() {
        let mut cfg = LauncherConfig::default();
        assert!(cfg.skip_intro);
        let on_vars = game_env_vars(&cfg, Path::new("/tmp/v2.ipc"), None);
        assert!(on_vars.contains(&("LARP_SKIP_INTRO".into(), "1".into())));
        assert!(!on_vars.iter().any(|(k, _)| k == "LARP_SKIP_BINK"));

        cfg.skip_intro = false;
        let off_vars = game_env_vars(&cfg, Path::new("/tmp/v2.ipc"), None);
        assert!(off_vars.contains(&("LARP_SKIP_INTRO".into(), "0".into())));
        assert!(!off_vars.iter().any(|(k, _)| k == "LARP_SKIP_BINK"));
    }

    #[test]
    fn full_profile_is_default_and_existing_legacy_ini_stays_untouched_on_disk() {
        // 1. Fresh sessions default to Full.
        assert_eq!(LauncherConfig::default().pop_profile, PopProfile::Full);
        assert_eq!(parse_pop_profile("full"), Some(PopProfile::Full));
        assert_eq!(parse_pop_profile("4"), Some(PopProfile::Full));
        assert_eq!(parse_pop_profile("all"), Some(PopProfile::Full));

        // 2. Existing legacy `.ini` on disk is preserved read-only without rewriting a single byte.
        let dir = std::env::temp_dir().join(format!("coop-launcher-ini-ro-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ini_path = dir.join(CONFIG_FILE_NAME);
        let original = "# legacy user config\nmode=host_play\npop_profile=medium\nsecret=keep-me\n";
        fs::write(&ini_path, original).unwrap();

        let loaded = LauncherConfig::load_with_migration_info(&ini_path);
        assert_eq!(loaded.config.pop_profile, PopProfile::Medium);
        assert_eq!(loaded.legacy_capped_pop_profile, Some(PopProfile::Medium));
        assert_eq!(fs::read_to_string(&ini_path).unwrap(), original, "load must NEVER rewrite user .ini");

        // 3. Explicit Off stays Off with no migration notice; explicit Full has no notice; missing key inherits Full.
        let off_loaded = LauncherConfig::parse_ini_with_migration_info("pop_profile=off\n");
        assert_eq!(off_loaded.config.pop_profile, PopProfile::Off);
        assert_eq!(off_loaded.legacy_capped_pop_profile, None);

        let full_loaded = LauncherConfig::parse_ini_with_migration_info("pop_profile=full\n");
        assert_eq!(full_loaded.config.pop_profile, PopProfile::Full);
        assert_eq!(full_loaded.legacy_capped_pop_profile, None);

        let missing_loaded = LauncherConfig::parse_ini_with_migration_info("mode=host_play\n");
        assert_eq!(missing_loaded.config.pop_profile, PopProfile::Full);
        assert_eq!(missing_loaded.legacy_capped_pop_profile, None);

        // 4. Explicit user switch to Full serializes pop_profile=full and builds --pop-profile full.
        let mut migrated = loaded.config;
        migrated.pop_profile = PopProfile::Full;
        assert!(migrated.to_ini().contains("pop_profile=full\n"));
        let srv = build_server_args(&migrated, None).unwrap();
        assert!(srv.windows(2).any(|w| w == ["--pop-profile", "full"]));

        let _ = fs::remove_dir_all(&dir);
    }
}
