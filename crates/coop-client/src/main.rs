//! `coop-client` — Symmetric co-op client bridge CLI (`larp_coop.dll` <-> `coop-server`).

mod bridge;

use coop_client::inspect;

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use coop_ipc::feature;
use coop_proto::Protagonist;

use coop_client::client::{Client, ClientConfig};

static STOP: AtomicBool = AtomicBool::new(false);
const MAX_SECRET_STDIN_BYTES: usize = 4096;

#[derive(Parser, Debug)]
#[command(name = "coop-client", version, about = "Symmetric co-op client bridge (larp-coop v2)")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,

    /// Dedicated server address (host:port).
    #[arg(long)]
    server: Option<String>,

    /// Shared session secret (BLAKE3 authenticated encryption).
    #[arg(long, conflicts_with = "secret_stdin")]
    secret: Option<String>,

    /// Read the shared session secret from stdin instead of argv (mutually exclusive with --secret).
    #[arg(long, conflicts_with = "secret")]
    secret_stdin: bool,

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
        /// Include per-ID local and remote world-population entity arrays for diagnosis.
        #[arg(long)]
        entities: bool,
        /// Include Wire v30 Global Active population cache summary & ID parity sidecar.
        #[arg(long)]
        global_pop: bool,
    },
    /// Sync v3 S2: compare remote-vehicle display strategies offline on one trace
    /// (a `larp-sync-trace` v1 file, or the built-in synthetic set when omitted).
    SyncEval {
        #[arg(long)]
        trace: Option<PathBuf>,
        #[arg(long, default_value_t = 60.0)]
        one_way_ms: f64,
        #[arg(long, default_value_t = 18.0)]
        jitter_ms: f64,
        /// Loss probability (0..1).
        #[arg(long, default_value_t = 0.02)]
        loss: f64,
        /// Minimum spacing between sent samples in ms (0 = every trace sample).
        #[arg(long, default_value_t = 0.0)]
        send_ms: f64,
        #[arg(long, default_value_t = 60.0)]
        fps: f64,
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Per-scenario table (braking, curve, ramp, bridge) at 30, 60 and 144 fps instead.
        #[arg(long)]
        scenarios: bool,
        /// Lose every sample sent during this many ms ...
        #[arg(long, default_value_t = 0.0)]
        burst_ms: f64,
        /// ... once every this many ms (0 = no bursts).
        #[arg(long, default_value_t = 0.0)]
        burst_every_ms: f64,
        /// Only compare the shipped rule (RC5, arrival stamps) with the candidate B'.
        #[arg(long)]
        candidate_only: bool,
    },
    /// Send live automation/QA commands to a running game over `coop-ipc`.
    Bridge {
        #[arg(long)]
        ipc: Option<PathBuf>,
        #[command(subcommand)]
        action: bridge::BridgeAction,
    },
}

fn read_secret_from_reader<R: Read>(reader: R) -> Result<String> {
    let mut buf = Vec::new();
    reader
        .take((MAX_SECRET_STDIN_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .context("reading session secret from stdin")?;
    if buf.len() > MAX_SECRET_STDIN_BYTES {
        bail!("--secret-stdin input exceeds {MAX_SECRET_STDIN_BYTES} bytes");
    }
    if buf.contains(&0) {
        bail!("--secret-stdin must not contain NUL bytes");
    }
    let text = String::from_utf8(buf).map_err(|_| anyhow::anyhow!("--secret-stdin input must be valid UTF-8"))?;
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.contains(['\r', '\n']) {
        bail!("--secret-stdin expects a single-line secret");
    }
    if trimmed.trim().is_empty() {
        bail!("--secret-stdin received an empty secret");
    }
    Ok(trimmed.to_owned())
}

fn resolve_secret<R: Read>(cli_secret: Option<String>, secret_stdin: bool, reader: R) -> Result<String> {
    if cli_secret.is_some() && secret_stdin {
        bail!("--secret and --secret-stdin are mutually exclusive");
    }
    if secret_stdin {
        return read_secret_from_reader(reader);
    }
    let Some(secret) = cli_secret else {
        bail!("--secret <secret> or --secret-stdin is required");
    };
    if secret.trim().is_empty() {
        bail!("--secret must not be empty");
    }
    Ok(secret)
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
        Some(Cmd::Inspect { ipc, once, json, entities, global_pop }) => {
            let path = ipc.unwrap_or_else(coop_ipc::default_path);
            return inspect::inspect_with_global_options(&path, once, json, entities, global_pop);
        }
        Some(Cmd::SyncEval { trace, one_way_ms, jitter_ms, loss, send_ms, fps, seed, scenarios, burst_ms, burst_every_ms, candidate_only }) => {
            use coop_proto::sync_eval::{NetModel, Strategy, parse_trace, report, scenario_report, synthetic};
            if scenarios {
                let net = NetModel { one_way_ms, jitter_ms, loss, send_ms, seed, burst_every_ms, burst_len_ms: burst_ms };
                let set = if candidate_only {
                    vec![Strategy::Rc5Arrival, Strategy::ArrivalB { delay_ms: 20.0, max_extra_ms: 200.0, tau_ms: 150.0, snap_m: 8.0 }]
                } else {
                    Strategy::standard_set()
                };
                print!("{}", scenario_report(&set, net, &[30.0, 60.0, 144.0]));
                return Ok(());
            }
            let tr = match &trace {
                Some(p) => {
                    let text = std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?;
                    parse_trace(&text).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?
                }
                None => synthetic(66.0, 60.0),
            };
            let net = NetModel { one_way_ms, jitter_ms, loss, send_ms, seed, ..NetModel::default() };
            println!("trace: {}", trace.as_ref().map_or_else(|| "synthetic (straight, curve, brake-stop-go; 66 ms samples)".to_owned(), |p| p.display().to_string()));
            print!("{}", report(&tr, &Strategy::standard_set(), net, fps));
            return Ok(());
        }
        Some(Cmd::Bridge { ipc, action }) => {
            install_signal_handler();
            let path = ipc.unwrap_or_else(coop_ipc::default_path);
            return bridge::run(&path, action, &STOP);
        }
        None => {}
    }

    let Some(server) = cli.server else {
        bail!("--server <host:port> is required (or use `coop-client inspect`)");
    };
    let secret = resolve_secret(cli.secret, cli.secret_stdin, std::io::stdin().lock())?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_rejects_secret_and_secret_stdin_together() {
        let err = Cli::try_parse_from([
            "coop-client",
            "--server",
            "127.0.0.1:27060",
            "--secret",
            "abc",
            "--secret-stdin",
        ])
        .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn resolve_secret_preserves_flag_and_parses_stdin_safely() {
        assert_eq!(resolve_secret(Some("legacy-key".into()), false, &b""[..]).unwrap(), "legacy-key");
        assert_eq!(resolve_secret(None, true, &b"piped-key\n"[..]).unwrap(), "piped-key");
        assert_eq!(resolve_secret(None, true, &b"piped-key\r\n"[..]).unwrap(), "piped-key");
        assert_eq!(resolve_secret(None, true, &b"piped-key"[..]).unwrap(), "piped-key");

        assert!(resolve_secret(None, false, &b""[..]).is_err());
        assert!(resolve_secret(Some("   ".into()), false, &b""[..]).is_err());
        assert!(resolve_secret(Some("a".into()), true, &b"b\n"[..]).is_err());
        assert!(resolve_secret(None, true, &b""[..]).is_err());
        assert!(resolve_secret(None, true, &b"   \r\n"[..]).is_err());
        assert!(resolve_secret(None, true, &b"line1\nline2\n"[..]).is_err());
        assert!(resolve_secret(None, true, &b"a\0b\n"[..]).is_err());
        assert!(resolve_secret(None, true, &[0xff, 0xfe][..]).is_err());
        let oversized = vec![b'x'; MAX_SECRET_STDIN_BYTES + 1];
        assert!(resolve_secret(None, true, oversized.as_slice()).is_err());
    }
}
