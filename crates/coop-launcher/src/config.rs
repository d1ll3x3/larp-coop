//! Persistent launcher configuration (`larp-coop-launcher.ini`), CLI argument
//! builder for `coop-bridge`, and game environment variable builder.

use std::fs;
use std::path::{Path, PathBuf};

pub const CONFIG_FILE_NAME: &str = "larp-coop-launcher.ini";
pub const DEFAULT_PORT: u16 = coop_proto::DEFAULT_PORT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Host,
    Join,
    TestBot,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Host => "host",
            Mode::Join => "join",
            Mode::TestBot => "bot",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "host" => Some(Mode::Host),
            "join" => Some(Mode::Join),
            "bot" | "test_bot" | "testbot" => Some(Mode::TestBot),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Primary,
    Secondary,
    Auto,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Primary => "primary",
            Role::Secondary => "secondary",
            Role::Auto => "auto",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Role::Primary => "Primary",
            Role::Secondary => "Secondary",
            Role::Auto => "Auto",
        }
    }

    pub fn parse(s: &str) -> Option<Role> {
        match s.trim().to_ascii_lowercase().as_str() {
            "primary" | "p1" | "1" => Some(Role::Primary),
            "secondary" | "p2" | "2" => Some(Role::Secondary),
            "auto" | "any" | "0" => Some(Role::Auto),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureToggles {
    pub auto_role_switch: bool,
    pub combat: bool,
    pub down_state: bool,
    pub combat_mirror: bool,
    pub share_cash: bool,
    pub clock_sync: bool,
    pub beside_host: bool,
    pub map_blips: bool,
    /// Sync nearby street traffic & crowd (WORLD_TRAFFIC).
    pub world_traffic: bool,
}

impl Default for FeatureToggles {
    fn default() -> FeatureToggles {
        FeatureToggles {
            auto_role_switch: true,
            combat: true,
            down_state: true,
            combat_mirror: true,
            share_cash: true,
            clock_sync: true,
            beside_host: true,
            map_blips: true,
            world_traffic: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherConfig {
    pub mode: Mode,
    pub player_name: String,
    pub secret: String,
    pub role: Role,
    pub host_address: String,
    pub port: u16,
    pub larp_folder: String,
    pub ipc_path: String,
    pub bot_vehicle_demo: bool,
    pub toggles: FeatureToggles,
}

impl Default for LauncherConfig {
    fn default() -> LauncherConfig {
        LauncherConfig {
            mode: Mode::Host,
            player_name: "Player1".into(),
            secret: String::new(),
            role: Role::Primary,
            host_address: String::new(),
            port: DEFAULT_PORT,
            larp_folder: String::new(),
            ipc_path: String::new(),
            bot_vehicle_demo: false,
            toggles: FeatureToggles::default(),
        }
    }
}

impl LauncherConfig {
    /// Adjusts default role and generic player name when switching modes.
    pub fn set_mode(&mut self, next: Mode) {
        if self.mode == next {
            return;
        }
        self.mode = next;
        match next {
            Mode::Host | Mode::TestBot => {
                if self.role == Role::Secondary {
                    self.role = Role::Primary;
                }
                if self.player_name.trim().is_empty() || self.player_name == "Player2" {
                    self.player_name = "Player1".into();
                }
            }
            Mode::Join => {
                if self.role == Role::Primary {
                    self.role = Role::Secondary;
                }
                if self.player_name.trim().is_empty() || self.player_name == "Player1" {
                    self.player_name = "Player2".into();
                }
            }
        }
    }

    pub fn to_ini(&self) -> String {
        let b = |v: bool| if v { "1" } else { "0" };
        let clean = |s: &str| s.replace(['\r', '\n'], "");
        format!(
            "# larp-coop launcher configuration\n\
             mode={}\n\
             player_name={}\n\
             secret={}\n\
             role={}\n\
             host_address={}\n\
             port={}\n\
             larp_folder={}\n\
             ipc_path={}\n\
             bot_vehicle_demo={}\n\
             auto_role_switch={}\n\
             combat={}\n\
             down_state={}\n\
             combat_mirror={}\n\
             share_cash={}\n\
             clock_sync={}\n\
             beside_host={}\n\
             map_blips={}\n\
             world_traffic={}\n",
            self.mode.as_str(),
            clean(&self.player_name),
            clean(&self.secret),
            self.role.as_str(),
            clean(&self.host_address),
            self.port,
            clean(&self.larp_folder),
            clean(&self.ipc_path),
            b(self.bot_vehicle_demo),
            b(self.toggles.auto_role_switch),
            b(self.toggles.combat),
            b(self.toggles.down_state),
            b(self.toggles.combat_mirror),
            b(self.toggles.share_cash),
            b(self.toggles.clock_sync),
            b(self.toggles.beside_host),
            b(self.toggles.map_blips),
            b(self.toggles.world_traffic),
        )
    }

    pub fn from_ini(text: &str) -> LauncherConfig {
        let mut cfg = LauncherConfig::default();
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
                "host_address" => cfg.host_address = val.to_owned(),
                "port" => {
                    if let Ok(p) = val.parse::<u16>()
                        && p != 0
                    {
                        cfg.port = p;
                    }
                }
                "larp_folder" => cfg.larp_folder = val.to_owned(),
                "ipc_path" => cfg.ipc_path = val.to_owned(),
                "bot_vehicle_demo" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.bot_vehicle_demo = v;
                    }
                }
                "auto_role_switch" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.auto_role_switch = v;
                    }
                }
                "combat" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.combat = v;
                    }
                }
                "down_state" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.down_state = v;
                    }
                }
                "combat_mirror" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.combat_mirror = v;
                    }
                }
                "share_cash" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.share_cash = v;
                    }
                }
                "world_traffic" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.world_traffic = v;
                    }
                }
                "clock_sync" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.clock_sync = v;
                    }
                }
                "beside_host" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.beside_host = v;
                    }
                }
                "map_blips" => {
                    if let Some(v) = parse_bool(val) {
                        cfg.toggles.map_blips = v;
                    }
                }
                _ => {}
            }
        }
        cfg
    }

    pub fn load_or_default(path: &Path) -> LauncherConfig {
        fs::read_to_string(path).map(|s| LauncherConfig::from_ini(&s)).unwrap_or_default()
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, self.to_ini())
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

/// Normalizes a host address by appending `:<default_port>` when no port is given.
pub fn format_host_target(addr: &str, default_port: u16) -> String {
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

/// Generates a readable 12-character alphanumeric session secret from current time
/// and process state via BLAKE3 (no extra RNG crate required).
pub fn generate_secret() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut hasher = blake3::Hasher::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    hasher.update(&now.to_le_bytes());
    hasher.update(&std::process::id().to_le_bytes());
    let stack_addr = (&hasher as *const blake3::Hasher) as usize;
    hasher.update(&stack_addr.to_le_bytes());
    let hash = hasher.finalize();
    hash.as_bytes()[..12]
        .iter()
        .map(|&b| ALPHABET[(b as usize) % ALPHABET.len()] as char)
        .collect()
}

/// Resolves the effective IPC file path from config, env var, or platform default.
pub fn effective_ipc_path(cfg: &LauncherConfig) -> PathBuf {
    let custom = cfg.ipc_path.trim();
    if !custom.is_empty() {
        return PathBuf::from(custom);
    }
    coop_ipc::default_path()
}

/// Builds the `coop-bridge` CLI argument vectors for the current configuration.
/// Returns 1 command for Host/Join and 2 commands (host + bot) for Test Bot.
pub fn build_bridge_commands(cfg: &LauncherConfig, ipc_path: &Path) -> Result<Vec<Vec<String>>, String> {
    let port = if cfg.port == 0 { DEFAULT_PORT } else { cfg.port };
    let ipc_str = ipc_path.to_string_lossy().into_owned();
    let name = cfg.player_name.trim();
    let secret = cfg.secret.trim();

    let push_common_toggles = |args: &mut Vec<String>| {
        if !cfg.toggles.map_blips {
            args.push("--no-map-blips".into());
        }
        if !cfg.toggles.combat_mirror {
            args.push("--no-combat-mirror".into());
        }
        if !cfg.toggles.share_cash {
            args.push("--no-share-cash".into());
        }
        if !cfg.toggles.world_traffic {
            args.push("--no-world-traffic".into());
        }
    };

    match cfg.mode {
        Mode::Host => {
            if secret.is_empty() {
                return Err("Enter a session secret before starting the host bridge.".into());
            }
            let mut args = vec![
                "host".into(),
                "--port".into(),
                port.to_string(),
                "--secret".into(),
                secret.to_owned(),
                "--role".into(),
                cfg.role.as_str().into(),
                "--name".into(),
                if name.is_empty() { "Player1".into() } else { name.to_owned() },
                "--ipc".into(),
                ipc_str,
            ];
            push_common_toggles(&mut args);
            Ok(vec![args])
        }
        Mode::Join => {
            if secret.is_empty() {
                return Err("Enter the host's session secret before joining.".into());
            }
            let target = format_host_target(&cfg.host_address, port);
            if target.is_empty() {
                return Err("Enter the host's IP address (for example 100.x.x.x:27060).".into());
            }
            let mut args = vec![
                "join".into(),
                target,
                "--secret".into(),
                secret.to_owned(),
                "--role".into(),
                cfg.role.as_str().into(),
                "--name".into(),
                if name.is_empty() { "Player2".into() } else { name.to_owned() },
                "--ipc".into(),
                ipc_str,
            ];
            if !cfg.toggles.clock_sync {
                args.push("--no-clock-sync".into());
            }
            if !cfg.toggles.beside_host {
                args.push("--no-beside".into());
            }
            push_common_toggles(&mut args);
            Ok(vec![args])
        }
        Mode::TestBot => {
            let bot_secret = if secret.is_empty() { "solo-bot-test" } else { secret };
            let mut host_args = vec![
                "host".into(),
                "--bind".into(),
                "127.0.0.1".into(),
                "--port".into(),
                port.to_string(),
                "--secret".into(),
                bot_secret.to_owned(),
                "--role".into(),
                cfg.role.as_str().into(),
                "--name".into(),
                if name.is_empty() { "Player1".into() } else { name.to_owned() },
                "--ipc".into(),
                ipc_str.clone(),
            ];
            push_common_toggles(&mut host_args);

            let bot_role = match cfg.role {
                Role::Secondary => Role::Primary,
                Role::Primary | Role::Auto => Role::Secondary,
            };
            let mut bot_args = vec![
                "bot".into(),
                "--target".into(),
                format!("127.0.0.1:{port}"),
                "--secret".into(),
                bot_secret.to_owned(),
                "--role".into(),
                bot_role.as_str().into(),
                "--name".into(),
                "CoopBot".into(),
                "--ipc".into(),
                ipc_str,
            ];
            if cfg.bot_vehicle_demo {
                bot_args.push("--vehicle-demo".into());
            }
            Ok(vec![host_args, bot_args])
        }
    }
}

/// Environment variables passed when launching `larp` from the GUI.
pub fn game_env_vars(cfg: &LauncherConfig, ipc_path: &Path, log_path: Option<&Path>) -> Vec<(String, String)> {
    let mut vars = vec![
        ("LARP_NO_MODS".into(), "0".into()),
        ("LARP_COOP_IPC".into(), ipc_path.to_string_lossy().into_owned()),
    ];
    if let Some(lp) = log_path {
        vars.push(("LARP_COOP_LOG".into(), lp.to_string_lossy().into_owned()));
    }
    if !cfg.toggles.auto_role_switch {
        vars.push(("LARP_COOP_AUTO_ROLE_SWITCH".into(), "0".into()));
    }
    if !cfg.toggles.combat {
        vars.push(("LARP_COOP_COMBAT".into(), "0".into()));
    }
    if !cfg.toggles.down_state {
        vars.push(("LARP_COOP_DOWN_STATE".into(), "0".into()));
    }
    if !cfg.toggles.combat_mirror {
        vars.push(("LARP_COOP_COMBAT_MIRROR".into(), "0".into()));
    }
    if !cfg.toggles.share_cash {
        vars.push(("LARP_COOP_SHARE_CASH".into(), "0".into()));
    }
    vars.push(("LARP_COOP_WORLD_TRAFFIC".into(), if cfg.toggles.world_traffic { "1" } else { "0" }.into()));
    vars
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ini_roundtrips_all_fields_and_ignores_comments() {
        let cfg = LauncherConfig {
            mode: Mode::Join,
            player_name: "Alice".into(),
            secret: "my-secret-42".into(),
            role: Role::Auto,
            host_address: "100.64.0.10:27060".into(),
            port: 27065,
            larp_folder: "/opt/larp".into(),
            ipc_path: "/tmp/custom-ipc.bin".into(),
            bot_vehicle_demo: true,
            toggles: FeatureToggles {
                auto_role_switch: false,
                combat: true,
                down_state: false,
                combat_mirror: false,
                share_cash: true,
                clock_sync: false,
                beside_host: true,
                map_blips: false,
                world_traffic: false,
            },
        };
        let ini = cfg.to_ini();
        let parsed = LauncherConfig::from_ini(&ini);
        assert_eq!(parsed, cfg);

        let partial = "# comment\nmode=bot\nport=0\nunknown=ignored\nshare_cash=0\n";
        let p = LauncherConfig::from_ini(partial);
        assert_eq!(p.mode, Mode::TestBot);
        assert_eq!(p.port, DEFAULT_PORT, "port 0 is rejected");
        assert!(!p.toggles.share_cash);
        assert!(p.toggles.combat, "unspecified toggle stays true");
        assert!(p.toggles.world_traffic, "street traffic on by default");
    }

    #[test]
    fn host_target_adds_default_port_only_when_missing() {
        assert_eq!(format_host_target("100.80.1.2", 27060), "100.80.1.2:27060");
        assert_eq!(format_host_target("100.80.1.2:28000", 27060), "100.80.1.2:28000");
        assert_eq!(format_host_target("[::1]", 27060), "[::1]:27060");
        assert_eq!(format_host_target("[::1]:27061", 27060), "[::1]:27061");
        assert_eq!(format_host_target("   ", 27060), "");
    }

    #[test]
    fn bridge_commands_match_mode_and_toggles() {
        let ipc = Path::new("/tmp/test-ipc.bin");
        let mut cfg = LauncherConfig {
            mode: Mode::Host,
            secret: "abc".into(),
            player_name: "HostOne".into(),
            port: 27060,
            toggles: FeatureToggles { combat_mirror: false, share_cash: false, map_blips: false, world_traffic: false, ..FeatureToggles::default() },
            ..LauncherConfig::default()
        };
        let cmds = build_bridge_commands(&cfg, ipc).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0][0], "host");
        assert!(cmds[0].contains(&"--no-combat-mirror".into()));
        assert!(cmds[0].contains(&"--no-share-cash".into()));
        assert!(cmds[0].contains(&"--no-world-traffic".into()));
        assert!(cmds[0].contains(&"--no-map-blips".into()));

        cfg.set_mode(Mode::Join);
        cfg.host_address = "100.1.2.3".into();
        cfg.toggles.clock_sync = false;
        cfg.toggles.beside_host = false;
        let cmds = build_bridge_commands(&cfg, ipc).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0][0], "join");
        assert_eq!(cmds[0][1], "100.1.2.3:27060");
        assert!(cmds[0].contains(&"--no-clock-sync".into()));
        assert!(cmds[0].contains(&"--no-beside".into()));

        cfg.set_mode(Mode::TestBot);
        cfg.bot_vehicle_demo = true;
        let cmds = build_bridge_commands(&cfg, ipc).unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0][0], "host");
        assert_eq!(cmds[1][0], "bot");
        assert!(cmds[1].contains(&"--vehicle-demo".into()));
    }

    #[test]
    fn host_and_join_require_secret_and_address() {
        let ipc = Path::new("/tmp/ipc.bin");
        let mut cfg = LauncherConfig::default();
        assert!(build_bridge_commands(&cfg, ipc).is_err(), "host needs secret");
        cfg.mode = Mode::Join;
        cfg.secret = "ok".into();
        assert!(build_bridge_commands(&cfg, ipc).is_err(), "join needs host address");
        cfg.mode = Mode::TestBot;
        cfg.secret.clear();
        assert!(build_bridge_commands(&cfg, ipc).is_ok(), "test bot has default secret");
    }

    #[test]
    fn game_env_vars_include_only_disabled_kill_switches() {
        let mut cfg = LauncherConfig::default();
        let vars = game_env_vars(&cfg, Path::new("/tmp/ipc.bin"), None);
        assert!(vars.iter().any(|(k, v)| k == "LARP_NO_MODS" && v == "0"));
        assert!(!vars.iter().any(|(k, _)| k == "LARP_COOP_COMBAT"));

        cfg.toggles.combat = false;
        cfg.toggles.down_state = false;
        cfg.toggles.auto_role_switch = false;
        cfg.toggles.combat_mirror = false;
        cfg.toggles.share_cash = false;
        let vars = game_env_vars(&cfg, Path::new("/tmp/ipc.bin"), Some(Path::new("/tmp/larp-coop.log")));
        for key in [
            "LARP_COOP_AUTO_ROLE_SWITCH",
            "LARP_COOP_COMBAT",
            "LARP_COOP_DOWN_STATE",
            "LARP_COOP_COMBAT_MIRROR",
            "LARP_COOP_SHARE_CASH",
        ] {
            assert!(vars.iter().any(|(k, v)| k == key && v == "0"), "missing {key}");
        }
        assert!(vars.iter().any(|(k, v)| k == "LARP_COOP_LOG" && v == "/tmp/larp-coop.log"));
        // The street traffic switch reaches the game both ways.
        assert!(vars.iter().any(|(k, v)| k == "LARP_COOP_WORLD_TRAFFIC" && v == "1"));
        cfg.toggles.world_traffic = false;
        let vars = game_env_vars(&cfg, Path::new("/tmp/ipc.bin"), None);
        assert!(vars.iter().any(|(k, v)| k == "LARP_COOP_WORLD_TRAFFIC" && v == "0"));
    }

    #[test]
    fn generated_secret_is_twelve_alphanumeric_chars() {
        let s = generate_secret();
        assert_eq!(s.len(), 12);
        assert!(s.chars().all(|c| c.is_ascii_alphanumeric()));
    }
}
