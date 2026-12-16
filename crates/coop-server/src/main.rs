//! `coop-server` — Dedicated authoritative co-op server CLI.

mod save_srv;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};
use clap::Parser;
use coop_proto::{DEFAULT_PORT, MAX_PLAYERS, PopProfile};

use coop_server::clock::parse_clock_start;
use coop_server::server::{Server, ServerConfig};

static STOP: AtomicBool = AtomicBool::new(false);

#[derive(Parser, Debug)]
#[command(name = "coop-server", version, about = "Dedicated authoritative co-op server (larp-coop v2)")]
struct Cli {
    /// Local UDP bind address (ip:port).
    #[arg(long, default_value_t = default_bind())]
    bind: SocketAddr,

    /// Shared session secret (BLAKE3 authenticated encryption).
    #[arg(long)]
    secret: String,

    /// Maximum concurrent players (1..=4).
    #[arg(long, default_value_t = MAX_PLAYERS as u8)]
    max_players: u8,

    /// Starting in-game clock time (HH:MM, 24-hour).
    #[arg(long, default_value = "12:00")]
    clock_start: String,

    /// Clock speed multiplier (1.0 = normal, 0.0 = frozen).
    #[arg(long, default_value_t = 1.0)]
    clock_scale: f64,

    /// Weather preset (clear, extrasunny, clouds, overcast, rain, thunder, foggy, snow, or 0xHASH).
    #[arg(long, default_value = "clear")]
    weather: String,

    /// Open-world population profile (off, light, medium, heavy, full).
    #[arg(long, default_value = "full")]
    pop_profile: String,

    /// Optional log file path (appended and flushed on every event).
    #[arg(long)]
    log: Option<PathBuf>,

    /// Optional Host `data/7952987A/saves` directory served over authenticated TCP for pre-launch Guest Save Sync.
    #[arg(long)]
    save_dir: Option<PathBuf>,

    /// Optional atomic BLAKE3-verified session metadata file (restored on startup, saved on shutdown).
    #[arg(long)]
    state_file: Option<PathBuf>,

    /// Optional auto-stop duration in seconds (for automated QA).
    #[arg(long)]
    duration: Option<u64>,
}

fn default_bind() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT))
}

#[cfg(unix)]
fn install_signal_handler() {
    extern "C" fn on_sig(_: libc::c_int) {
        STOP.store(true, Ordering::Relaxed);
    }
    // SAFETY: async-signal-safe atomic store handler for SIGINT/SIGTERM.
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
    if cli.secret.trim().is_empty() {
        bail!("--secret must not be empty");
    }
    let (clock_hour, clock_min) = parse_clock_start(&cli.clock_start).map_err(anyhow::Error::msg)?;
    let Some(pop_profile) = PopProfile::parse(&cli.pop_profile) else {
        bail!("--pop-profile must be one of: off, light, medium, heavy, full");
    };
    install_signal_handler();

    let save_handle = save_srv::spawn_save_sync_listener(cli.bind, cli.secret.clone(), cli.save_dir, &STOP);
    let cfg = ServerConfig {
        bind: cli.bind,
        secret: cli.secret,
        max_players: cli.max_players,
        clock_hour,
        clock_min,
        clock_scale: cli.clock_scale,
        weather: cli.weather,
        pop_profile,
        log_path: cli.log,
    };
    let mut srv = Server::bind(&cfg)?;
    if let Some(state_path) = cli.state_file {
        let _ = srv.attach_state_file(state_path)?;
    }
    srv.run(&STOP, cli.duration);
    STOP.store(true, Ordering::Relaxed);
    if let Some(h) = save_handle {
        let _ = h.join();
    }
    Ok(())
}
