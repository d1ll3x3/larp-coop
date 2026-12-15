//! `coop-client` — Symmetric co-op client bridge CLI (`larp_coop.dll` <-> `coop-server`).

mod bridge;
mod client;
mod inspect;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use coop_ipc::feature;
use coop_proto::Protagonist;

use crate::client::{Client, ClientConfig};

static STOP: AtomicBool = AtomicBool::new(false);

#[derive(Parser, Debug)]
#[command(name = "coop-client", version, about = "Symmetric co-op client bridge (larp-coop v2)")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,

    /// Dedicated server address (host:port).
    #[arg(long)]
    server: Option<String>,

    /// Shared session secret (BLAKE3 authenticated encryption).
    #[arg(long)]
    secret: Option<String>,

    /// Player display name.
    #[arg(long, default_value = "Player")]
    name: String,

    /// Requested protagonist role (auto, primary, secondary).
    #[arg(long, default_value = "auto")]
    role: String,

    /// Shared-memory IPC file path.
    #[arg(long)]
    ipc: Option<PathBuf>,

    /// Optional log file path.
    #[arg(long)]
    log: Option<PathBuf>,

    /// Override feature-flag bitmask (defaults to the alpha.3 set: Phase 1–4 including open world, police AI, mission wingman).
    #[arg(long)]
    features: Option<u32>,

    /// Fixed playback interpolation delay in ms (omit for adaptive 90–260 ms).
    #[arg(long)]
    interp_delay_ms: Option<f64>,

    /// Headless fake position `x,y,z` for automated QA without a live game.
    #[arg(long, allow_hyphen_values = true, value_parser = parse_vec3)]
    fake_pos: Option<[f32; 3]>,

    /// Headless fake waypoint `x,y,z` for automated QA.
    #[arg(long, allow_hyphen_values = true, value_parser = parse_vec3)]
    fake_waypoint: Option<[f32; 3]>,

    /// Optional auto-stop duration in seconds (for automated QA).
    #[arg(long)]
    duration: Option<u64>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Inspect a live `coop-ipc` shared-memory file.
    Inspect {
        #[arg(long)]
        ipc: Option<PathBuf>,
        #[arg(long)]
        once: bool,
        #[arg(long)]
        json: bool,
    },
    /// Send live automation/QA commands to a running game over `coop-ipc`.
    Bridge {
        #[arg(long)]
        ipc: Option<PathBuf>,
        #[command(subcommand)]
        action: bridge::BridgeAction,
    },
}

fn parse_vec3(s: &str) -> Result<[f32; 3], String> {
    let parts: Vec<f32> = s.split(',').map(|p| p.trim().parse::<f32>().map_err(|e| e.to_string())).collect::<Result<_, _>>()?;
    if parts.len() != 3 || !parts.iter().all(|v| v.is_finite()) {
        return Err(format!("expected x,y,z finite floats, got '{s}'"));
    }
    Ok([parts[0], parts[1], parts[2]])
}

#[cfg(unix)]
fn install_signal_handler() {
    extern "C" fn on_sig(_: libc::c_int) {
        STOP.store(true, Ordering::Relaxed);
    }
    // SAFETY: async-signal-safe atomic store handler.
    unsafe {
        libc::signal(libc::SIGINT, on_sig as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_sig as *const () as libc::sighandler_t);
    }
}

#[cfg(windows)]
fn install_signal_handler() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe extern "system" fn on_ctrl(_: u32) -> i32 {
        STOP.store(true, Ordering::Relaxed);
        1
    }
    // SAFETY: valid console control callback.
    unsafe {
        SetConsoleCtrlHandler(Some(on_ctrl), 1);
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Some(Cmd::Inspect { ipc, once, json }) => {
            let path = ipc.unwrap_or_else(coop_ipc::default_path);
            return inspect::inspect(&path, once, json);
        }
        Some(Cmd::Bridge { ipc, action }) => {
            let path = ipc.unwrap_or_else(coop_ipc::default_path);
            return bridge::run(&path, action);
        }
        None => {}
    }

    let Some(server) = cli.server else {
        bail!("--server <host:port> is required (or use `coop-client inspect`)");
    };
    let Some(secret) = cli.secret else {
        bail!("--secret <secret> is required");
    };
    let Some(role) = Protagonist::parse(&cli.role) else {
        bail!("invalid --role '{}': expected auto, primary, or secondary", cli.role);
    };

    install_signal_handler();
    let cfg = ClientConfig {
        server,
        secret,
        name: cli.name,
        role,
        ipc_path: cli.ipc.unwrap_or_else(coop_ipc::default_path),
        log_path: cli.log,
        fake_pos: cli.fake_pos,
        fake_waypoint: cli.fake_waypoint,
        feature_flags: cli.features.unwrap_or(feature::DEFAULT),
        interp_delay_ms: cli.interp_delay_ms,
        duration_secs: cli.duration,
    };
    let mut client = Client::connect(cfg)?;
    client.run(&STOP);
    Ok(())
}
