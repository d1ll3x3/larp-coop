//! `coop-bridge`: the network side of larp-coop.
//!
//! `larp_coop.dll` lives inside `larp.exe`, which under Linux runs in
//! `unshare -rnm` without a network. The DLL only reads and writes the
//! shared file of `coop-ipc`; this program maps the same file and speaks
//! the sealed UDP protocol of `coop-proto` with the other player's bridge.
//!
//! ```text
//! coop-bridge host --port 27060 --secret S [--name Player1] [--role primary|secondary|auto]
//! coop-bridge join <ip:port> --secret S [--name Player2] [--role secondary|primary|auto]
//! coop-bridge bot --target <ip:port> --secret S [--role secondary] [--orbit-radius 6] [--speed 2.2]
//! coop-bridge inspect [--ipc PATH] [--once] [--json]
//! ```

mod bubble;
mod explosion;
mod json;
mod ownership;
mod revive;
mod reward;
mod session;
mod tools;
mod wanted;
mod world;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use coop_proto::Protagonist;

#[derive(Parser, Debug)]
#[command(name = "coop-bridge", version, about = "larp-coop network bridge (UDP session <-> coop-ipc shared file)")]
struct Cli {
    /// More log output.
    #[arg(long, short, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Host a session (plays the primary protagonist by default).
    Host(HostArgs),
    /// Join a host at <ip:port> (plays the secondary protagonist by default).
    Join(JoinArgs),
    /// A synthetic player orbiting a point or the local player (secondary protagonist by default).
    Bot(BotArgs),
    /// Show what the DLL and the bridge write into the shared file.
    Inspect(InspectArgs),
    /// QA: convergence of a logged remote track against the bot's true orbit.
    #[command(hide = true)]
    QaTrack(tools::QaTrackArgs),
}

#[derive(Args, Debug, Clone)]
struct SessionArgs {
    /// Session secret: both ends must use the same one.
    #[arg(long)]
    secret: String,
    /// The name others see (default: Player1 when hosting, Player2 when joining).
    #[arg(long)]
    name: Option<String>,
    /// Shared file with larp_coop.dll (default: $LARP_COOP_IPC, else /tmp or Z:\tmp or %TEMP%).
    #[arg(long)]
    ipc: Option<PathBuf>,
    /// Telemetry only: the DLL makes no stand-ins (SPAWN_ENABLED is on by default).
    #[arg(long)]
    no_spawn: bool,
    /// Accepted for older scripts; stand-ins are on by default.
    #[arg(long, hide = true)]
    spawn: bool,
    /// No blips of the remote players on the map (MAP_BLIPS is on by default).
    #[arg(long)]
    no_map_blips: bool,
    /// Leave the other protagonist's NPC alone even while a remote player plays
    /// them (DEDUP_SECONDARY is on by default).
    #[arg(long)]
    no_dedup_secondary: bool,
    /// Do not share the host's combat and mission people with the guests, nor
    /// mirror them on a guest (COMBAT_MIRROR is on by default).
    #[arg(long)]
    no_combat_mirror: bool,
    /// Do not share the host's positive mission cash with the guests, nor take
    /// it on a guest (SHARE_CASH is on by default: only cash the host earns
    /// while in a story mission, at most 500000 a reward, granted through the
    /// game's own transaction and checked by reading the balance back).
    #[arg(long)]
    no_share_cash: bool,
    /// Do not share the host's street traffic and passers-by with the guests,
    /// nor mirror them on a guest (WORLD_TRAFFIC is on by default; also off
    /// with the environment variable LARP_COOP_WORLD_TRAFFIC=0).
    #[arg(long)]
    no_world_traffic: bool,
    /// Write counters as JSON to this file (every 500 ms and on exit).
    #[arg(long)]
    status_json: Option<PathBuf>,
    /// Append shown remote positions as JSON lines (10 Hz), for QA.
    #[arg(long)]
    track_log: Option<PathBuf>,
    /// Fixed playback delay of remote players (ms). Left out: adaptive
    /// (100..260 ms from the measured lateness, starting at 160).
    #[arg(long)]
    interp_delay_ms: Option<f64>,
    /// Headless tests: send this position (x,y,z) when no game feeds the file.
    #[arg(long, allow_hyphen_values = true, value_parser = parse_vec3)]
    fake_pos: Option<[f32; 3]>,
    /// Headless tests (with --fake-pos): share this map waypoint (x,y,z).
    #[arg(long, allow_hyphen_values = true, value_parser = parse_vec3, requires = "fake_pos")]
    fake_waypoint: Option<[f32; 3]>,
    /// Stop after this many seconds.
    #[arg(long)]
    duration: Option<f64>,
}

#[derive(Args, Debug, Clone)]
struct HostArgs {
    #[arg(long, default_value_t = coop_proto::DEFAULT_PORT)]
    port: u16,
    #[arg(long, default_value = "0.0.0.0")]
    bind: String,
    /// The protagonist this player plays.
    #[arg(long, default_value = "primary", value_parser = parse_role)]
    role: Protagonist,
    #[command(flatten)]
    session: SessionArgs,
}

#[derive(Args, Debug, Clone)]
struct JoinArgs {
    /// The host, ip:port (port 27060 if left out).
    target: String,
    /// The protagonist this player asks for (auto: the host chooses).
    #[arg(long, default_value = "secondary", value_parser = parse_role)]
    role: Protagonist,
    /// Keep this game's own clock and weather (CLOCK_SYNC is on by default).
    #[arg(long)]
    no_clock_sync: bool,
    /// Accepted for older scripts; clock sync is on by default.
    #[arg(long, hide = true)]
    clock_sync: bool,
    /// Do not put this player beside the host at the start (BESIDE_HOST is on by default).
    #[arg(long)]
    no_beside: bool,
    #[command(flatten)]
    session: SessionArgs,
}

#[derive(Args, Debug, Clone)]
struct BotArgs {
    /// The host (or a chaos relay in front of it), ip:port.
    #[arg(long)]
    target: String,
    #[arg(long)]
    secret: String,
    #[arg(long, default_value = "CoopBot")]
    name: String,
    #[arg(long, default_value = "secondary", value_parser = parse_role)]
    role: Protagonist,
    #[arg(long, default_value_t = 6.0)]
    orbit_radius: f32,
    /// Walking speed (m/s); it runs at twice this.
    #[arg(long, default_value_t = 2.2)]
    speed: f32,
    /// Orbit centre x,y,z. Left out: the local player read from the shared
    /// file when a game feeds it, else 0,0,0.
    #[arg(long, allow_hyphen_values = true, value_parser = parse_vec3)]
    center: Option<[f32; 3]>,
    /// Model key to show (hex or decimal). 0: the other protagonist seen in
    /// the game (secondary ped), else left to the DLL.
    #[arg(long, default_value = "0", value_parser = parse_u64)]
    model: u64,
    #[arg(long, default_value = "0", value_parser = parse_u64)]
    outfit: u64,
    /// Alternate walking (4 s) and driving (4 s) along the orbit, for vehicle QA.
    #[arg(long)]
    vehicle_demo: bool,
    /// Driving speed in the vehicle demo (m/s).
    #[arg(long, default_value_t = 8.0)]
    car_speed: f32,
    /// Vehicle model key for the demo (0: the DLL uses the local player's last vehicle model).
    #[arg(long, default_value = "0", value_parser = parse_u64)]
    vehicle_model: u64,
    /// Shared file read (never written) for the player position and the secondary ped.
    #[arg(long)]
    ipc: Option<PathBuf>,
    #[arg(long)]
    duration: Option<f64>,
    #[arg(long)]
    status_json: Option<PathBuf>,
}

#[derive(Args, Debug, Clone)]
struct InspectArgs {
    #[arg(long)]
    ipc: Option<PathBuf>,
    /// Print once and exit.
    #[arg(long)]
    once: bool,
    /// Machine-readable output.
    #[arg(long)]
    json: bool,
}

fn parse_role(text: &str) -> Result<Protagonist, String> {
    Protagonist::parse(text).ok_or_else(|| format!("unknown role {text:?} (primary/p1, secondary/p2 or auto)"))
}

fn parse_vec3(text: &str) -> Result<[f32; 3], String> {
    let parts: Vec<f32> = text
        .split(',')
        .map(|p| p.trim().parse::<f32>().map_err(|e| format!("{p:?}: {e}")))
        .collect::<Result<_, _>>()?;
    match parts[..] {
        [x, y, z] if parts.iter().all(|v| v.is_finite()) => Ok([x, y, z]),
        _ => Err(format!("expected x,y,z, got {text:?}")),
    }
}

fn parse_u64(text: &str) -> Result<u64, String> {
    let t = text.trim();
    match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(&hex.replace('_', ""), 16),
        None => t.replace('_', "").parse(),
    }
    .map_err(|e| format!("{text:?}: {e}"))
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_max_level(if cli.verbose { tracing::Level::DEBUG } else { tracing::Level::INFO })
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_target(false)
        .init();
    session::install_stop_handler();
    match cli.command {
        Command::Host(a) => {
            let s = &a.session;
            let config = session::Config {
                mode: session::ModeConfig::Host { bind: format!("{}:{}", a.bind, a.port) },
                secret: s.secret.clone(),
                name: s.name.clone().unwrap_or_else(|| "Player1".into()),
                role: a.role,
                ipc: Some(s.ipc.clone().unwrap_or_else(coop_ipc::default_path)),
                ipc_write: true,
                spawn: !s.no_spawn,
                clock_sync: false,
                beside: false,
                map_blips: !s.no_map_blips,
                dedup_secondary: !s.no_dedup_secondary,
                combat_mirror: !s.no_combat_mirror,
                share_cash: !s.no_share_cash,
                world_traffic: !s.no_world_traffic && world_traffic_env(),
                status_json: s.status_json.clone(),
                track_log: s.track_log.clone(),
                delay: delay_mode(s.interp_delay_ms),
                source: match s.fake_pos {
                    Some(p) => session::Source::Fake { position: p, waypoint: s.fake_waypoint },
                    None => session::Source::Game,
                },
                duration: s.duration,
            };
            session::run(config)
        }
        Command::Join(a) => {
            let s = &a.session;
            let config = session::Config {
                mode: session::ModeConfig::Client { target: resolve(&a.target)? },
                secret: s.secret.clone(),
                name: s.name.clone().unwrap_or_else(|| "Player2".into()),
                role: a.role,
                ipc: Some(s.ipc.clone().unwrap_or_else(coop_ipc::default_path)),
                ipc_write: true,
                spawn: !s.no_spawn,
                clock_sync: !a.no_clock_sync,
                beside: !a.no_beside,
                map_blips: !s.no_map_blips,
                dedup_secondary: !s.no_dedup_secondary,
                combat_mirror: !s.no_combat_mirror,
                share_cash: !s.no_share_cash,
                world_traffic: !s.no_world_traffic && world_traffic_env(),
                status_json: s.status_json.clone(),
                track_log: s.track_log.clone(),
                delay: delay_mode(s.interp_delay_ms),
                source: match s.fake_pos {
                    Some(p) => session::Source::Fake { position: p, waypoint: s.fake_waypoint },
                    None => session::Source::Game,
                },
                duration: s.duration,
            };
            session::run(config)
        }
        Command::Bot(a) => {
            if !(a.orbit_radius > 0.1 && a.orbit_radius.is_finite())
                || !(a.speed >= 0.0 && a.speed.is_finite())
                || !(a.car_speed >= 0.0 && a.car_speed.is_finite())
            {
                bail!("--orbit-radius must be > 0.1, --speed and --car-speed >= 0");
            }
            let bot = coop_proto::bot::Bot {
                center: a.center.unwrap_or([0.0; 3]),
                radius: a.orbit_radius,
                speed: a.speed,
                role: a.role,
                model: a.model,
                outfit: a.outfit as u32,
                vehicle_demo: a.vehicle_demo,
                car_speed: a.car_speed,
                vehicle_model: a.vehicle_model,
            };
            let config = session::Config {
                mode: session::ModeConfig::Client { target: resolve(&a.target)? },
                secret: a.secret.clone(),
                name: a.name.clone(),
                role: a.role,
                // Read only: the bot never writes the shared file.
                ipc: Some(a.ipc.clone().unwrap_or_else(coop_ipc::default_path)),
                ipc_write: false,
                spawn: false,
                clock_sync: false,
                beside: false,
                map_blips: false,
                dedup_secondary: false,
                combat_mirror: false,
                share_cash: false,
                world_traffic: false,
                status_json: a.status_json.clone(),
                track_log: None,
                delay: coop_proto::interp::DelayMode::Adaptive,
                source: session::Source::Bot { bot, follow_player: a.center.is_none() },
                duration: a.duration,
            };
            session::run(config)
        }
        Command::Inspect(a) => tools::inspect(&a.ipc.unwrap_or_else(coop_ipc::default_path), a.once, a.json),
        Command::QaTrack(a) => tools::qa_track(&a),
    }
}

/// `--interp-delay-ms N`: fixed; left out: adaptive.
/// `LARP_COOP_WORLD_TRAFFIC`: `0`, `false` or `off` turns the street traffic off.
fn world_traffic_env() -> bool {
    world_traffic_allowed(std::env::var("LARP_COOP_WORLD_TRAFFIC").ok().as_deref())
}

fn world_traffic_allowed(value: Option<&str>) -> bool {
    !matches!(value.map(str::trim), Some("0" | "false" | "off"))
}

fn delay_mode(fixed: Option<f64>) -> coop_proto::interp::DelayMode {
    match fixed {
        Some(ms) if ms.is_finite() => coop_proto::interp::DelayMode::Fixed(ms.clamp(0.0, 2000.0)),
        _ => coop_proto::interp::DelayMode::Adaptive,
    }
}

/// `ip:port`, `[v6]:port`, `name:port`, or without the port (27060).
fn resolve(target: &str) -> Result<std::net::SocketAddr> {
    use std::net::ToSocketAddrs;
    let t = target.trim();
    let with_port = if t.parse::<std::net::SocketAddr>().is_ok() || t.rsplit_once(':').is_some_and(|(h, p)| !h.contains(':') && p.parse::<u16>().is_ok()) {
        t.to_string()
    } else if t.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{t}]:{}", coop_proto::DEFAULT_PORT)
    } else {
        format!("{t}:{}", coop_proto::DEFAULT_PORT)
    };
    with_port
        .to_socket_addrs()
        .with_context(|| format!("resolving {target}"))?
        .next()
        .with_context(|| format!("no address for {target}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_world_traffic_switch_is_on_unless_turned_off() {
        assert!(world_traffic_allowed(None));
        assert!(world_traffic_allowed(Some("1")));
        for off in ["0", " 0 ", "false", "off"] {
            assert!(!world_traffic_allowed(Some(off)), "{off}");
        }
    }

    #[test]
    fn arguments_parse() {
        assert_eq!(parse_vec3("1,-2.5, 3").unwrap(), [1.0, -2.5, 3.0]);
        assert!(parse_vec3("1,2").is_err());
        assert!(parse_vec3("1,2,nan").is_err());
        assert_eq!(parse_u64("0x10").unwrap(), 16);
        assert_eq!(parse_u64("1_000").unwrap(), 1000);
        assert_eq!(parse_role("Secondary").unwrap(), Protagonist::Secondary);
        assert_eq!(parse_role("p1").unwrap(), Protagonist::Primary);
        assert!(parse_role("trevor").is_err());
        assert_eq!(resolve("127.0.0.1").unwrap().port(), coop_proto::DEFAULT_PORT);
        assert_eq!(resolve("127.0.0.1:5000").unwrap().port(), 5000);
        assert_eq!(resolve("::1").unwrap().port(), coop_proto::DEFAULT_PORT);
        assert_eq!(resolve("[::1]:7").unwrap().port(), 7);
    }

    #[test]
    fn the_cli_has_the_documented_defaults() {
        let cli = Cli::try_parse_from(["coop-bridge", "host", "--secret", "s"]).unwrap();
        match cli.command {
            Command::Host(h) => {
                assert_eq!((h.port, h.role, h.bind.as_str()), (27060, Protagonist::Primary, "0.0.0.0"));
                assert_eq!(h.session.interp_delay_ms, None, "adaptive by default");
                assert!(!h.session.no_spawn && !h.session.no_map_blips && !h.session.no_dedup_secondary, "on by default");
                assert!(!h.session.no_combat_mirror && !h.session.no_share_cash, "mirroring and cash sharing on by default");
            }
            other => panic!("{other:?}"),
        }
        let cli = Cli::try_parse_from(["coop-bridge", "join", "1.2.3.4:27060", "--secret", "s", "--name", "U"]).unwrap();
        assert!(matches!(&cli.command, Command::Join(j) if j.role == Protagonist::Secondary && !j.no_clock_sync && !j.no_beside && !j.session.no_spawn));
        let cli = Cli::try_parse_from([
            "coop-bridge", "join", "h", "--secret", "s", "--no-spawn", "--no-clock-sync", "--no-beside", "--no-map-blips",
            "--no-dedup-secondary", "--interp-delay-ms", "200", "--spawn", "--clock-sync", "--no-combat-mirror", "--no-share-cash",
        ])
        .unwrap();
        match cli.command {
            Command::Join(j) => {
                assert!(j.no_clock_sync && j.no_beside && j.session.no_spawn && j.session.no_map_blips && j.session.no_dedup_secondary);
                assert!(j.session.no_combat_mirror && j.session.no_share_cash);
                assert_eq!(delay_mode(j.session.interp_delay_ms), coop_proto::interp::DelayMode::Fixed(200.0));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(delay_mode(None), coop_proto::interp::DelayMode::Adaptive);
        let cli = Cli::try_parse_from(["coop-bridge", "bot", "--target", "127.0.0.1:1", "--secret", "s", "--center", "-5,2,1"]).unwrap();
        match cli.command {
            Command::Bot(b) => {
                assert_eq!((b.role, b.orbit_radius, b.speed, b.name.as_str()), (Protagonist::Secondary, 6.0, 2.2, "CoopBot"));
                assert_eq!(b.center, Some([-5.0, 2.0, 1.0]));
                assert!(!b.vehicle_demo);
                assert_eq!(b.car_speed, 8.0);
            }
            other => panic!("{other:?}"),
        }
        let cli = Cli::try_parse_from(["coop-bridge", "join", "h", "--secret", "s", "--role", "auto", "--fake-pos", "-1,2,3"]).unwrap();
        assert!(matches!(cli.command, Command::Join(j) if j.role == Protagonist::Any && j.session.fake_pos == Some([-1.0, 2.0, 3.0])));
    }
}
