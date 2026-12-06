//! `inspect` (what both sides write into the shared file) and the hidden
//! `qa-track` (convergence of a logged remote track against the bot's orbit).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Args;
use coop_ipc::{AttachState, BridgeToGame, GameToBridge, Ipc, PlayerSnapshot, SessionPhase, get_str};
use coop_proto::Protagonist;
use coop_proto::bot::Bot;
use coop_proto::interp::distance;

use crate::json::{self, Obj};

fn role_name(b: u8) -> &'static str {
    Protagonist::from_u8(b).map_or("?", |p| p.name())
}

fn player_json(s: &PlayerSnapshot) -> String {
    Obj::new()
        .int("time_ms", s.time_ms)
        .str("role", role_name(s.role))
        .int("flags", s.flags)
        .int("gait", s.gait)
        .raw("pos", json::vec3(s.position))
        .raw("vel", json::vec3(s.velocity))
        .float("heading", f64::from(s.heading))
        .int("health", s.health)
        .str("model", &format!("{:#x}", s.model))
        .str("outfit", &format!("{:#x}", s.outfit))
        .finish()
}

fn game_json(g: &GameToBridge) -> String {
    Obj::new()
        .int("heartbeat", g.game_heartbeat)
        .int("pid", g.game_pid)
        .str("attach_state", &format!("{:?}", AttachState::from_u32(g.attach_state)))
        .int("natives_found", g.natives_found)
        .int("natives_total", g.natives_total)
        .bool("engine_ok", g.engine_ok != 0)
        .bool("spawn_active", g.spawn_active != 0)
        .int("stand_ins", g.stand_ins)
        .bool("local_valid", g.local_valid != 0)
        .raw("local", player_json(&g.local))
        .bool("world_valid", g.world_valid != 0)
        .str("clock", &format!("{:02}:{:02}:{:02}", g.world.hour, g.world.minute, g.world.second))
        .bool("secondary_ped_present", g.secondary_ped_present != 0)
        .bool("secondary_parked", g.secondary_parked != 0)
        .int("active_vehicles", g.active_vehicles)
        .int("blips_active", g.blips_active)
        .bool("role_warning", g.role_warning != 0)
        .str("secondary_model", &format!("{:#x}", g.secondary_model))
        .str("secondary_outfit", &format!("{:#x}", g.secondary_outfit))
        .int("appearance_items", g.local_appearance.count)
        .str("appearance_hash", &format!("{:#x}", g.local_appearance.hash))
        .str("last_error", &get_str(&g.last_error))
        .finish()
}

fn bridge_json(b: &BridgeToGame) -> String {
    let remotes: Vec<String> = b
        .remotes
        .iter()
        .filter(|r| r.active != 0)
        .map(|r| {
            Obj::new()
                .int("id", r.player_id)
                .str("name", &get_str(&r.name))
                .str("role", role_name(r.role))
                .int("age_ms", r.age_ms)
                .str("model", &format!("{:#x}", r.model))
                .raw("pos", json::vec3(r.state.position))
                .float("heading", f64::from(r.state.heading))
                .int("gait", r.state.gait)
                .int("flags", r.state.flags)
                .bool("in_vehicle", r.state.flags & coop_proto::flag::IN_VEHICLE != 0)
                .str("vehicle_model", &format!("{:#x}", r.state.vehicle.model))
                .int("appearance_items", r.appearance.count)
                .str("appearance_hash", &format!("{:#x}", r.appearance.hash))
                .finish()
        })
        .collect();
    Obj::new()
        .int("heartbeat", b.bridge_heartbeat)
        .int("pid", b.bridge_pid)
        .str("phase", SessionPhase::from_u32(b.session_phase).name())
        .int("local_player_id", b.local_player_id)
        .str("local_role", role_name(b.local_role))
        .bool("is_host", b.is_host != 0)
        .int("flags", b.flags)
        .int("rtt_ms", b.rtt_ms)
        .int("interp_delay_ms", b.interp_delay_ms)
        .bool("world_target_valid", b.world_target.valid != 0)
        .int("remote_count", b.remote_count)
        .raw("remotes", json::array(remotes))
        .finish()
}

pub fn inspect(path: &Path, once: bool, as_json: bool) -> Result<()> {
    // Never creates the file: inspecting must not make one appear.
    let ipc = Ipc::open_existing(path).with_context(|| format!("opening {}", path.display()))?;
    loop {
        let h = ipc.header();
        let game = ipc.read_game();
        let bridge = ipc.read_bridge();
        if as_json {
            println!(
                "{}",
                Obj::new()
                    .str("path", &path.display().to_string())
                    .str("magic", &String::from_utf8_lossy(&h.magic))
                    .int("version", h.version)
                    .int("struct_size", h.struct_size)
                    .raw("game", game.as_ref().map_or("null".into(), game_json))
                    .raw("bridge", bridge.as_ref().map_or("null".into(), bridge_json))
                    .finish()
            );
        } else {
            println!("== {} (magic {:?}, v{}, {} bytes)", path.display(), String::from_utf8_lossy(&h.magic), h.version, h.struct_size);
            match game {
                Some(g) => {
                    println!(
                        "game   : pid {} hb {} {:?} natives {}/{} engine_ok {} spawn_active {} stand_ins {}",
                        g.game_pid,
                        g.game_heartbeat,
                        AttachState::from_u32(g.attach_state),
                        g.natives_found,
                        g.natives_total,
                        g.engine_ok,
                        g.spawn_active,
                        g.stand_ins
                    );
                    if g.local_valid != 0 {
                        let l = &g.local;
                        println!(
                            "  local: pos {:.2?} heading {:.2} gait {} health {} model {:#x} outfit {:#x} role {}",
                            l.position,
                            l.heading,
                            l.gait,
                            l.health,
                            l.model,
                            l.outfit,
                            role_name(l.role)
                        );
                    }
                    if g.world_valid != 0 {
                        println!("  world: {:02}:{:02}:{:02} weather {:#x}->{:#x} mix {:.2}", g.world.hour, g.world.minute, g.world.second, g.world.weather, g.world.weather_next, g.world.weather_mix);
                    }
                    println!(
                        "  secondary ped: present {} parked {} model {:#x} outfit {:#x}; vehicles {} blips {} role warning {}",
                        g.secondary_ped_present,
                        g.secondary_parked,
                        g.secondary_model,
                        g.secondary_outfit,
                        g.active_vehicles,
                        g.blips_active,
                        g.role_warning
                    );
                    let e = get_str(&g.last_error);
                    if !e.is_empty() {
                        println!("  last error: {e}");
                    }
                }
                None => println!("game   : (a write was under way; try again)"),
            }
            match bridge {
                Some(b) => {
                    println!(
                        "bridge : pid {} hb {} {} id {} role {} host {} flags {:#04x} rtt {} ms delay {} ms remotes {}",
                        b.bridge_pid,
                        b.bridge_heartbeat,
                        SessionPhase::from_u32(b.session_phase).name(),
                        b.local_player_id,
                        role_name(b.local_role),
                        b.is_host,
                        b.flags,
                        b.rtt_ms,
                        b.interp_delay_ms,
                        b.remote_count
                    );
                    for r in b.remotes.iter().filter(|r| r.active != 0) {
                        println!(
                            "  #{} {:<24} {:<6} age {:>5} ms pos {:.2?} heading {:.2} model {:#x}{}",
                            r.player_id,
                            get_str(&r.name),
                            role_name(r.role),
                            r.age_ms,
                            r.state.position,
                            r.state.heading,
                            r.model,
                            if r.state.flags & coop_proto::flag::IN_VEHICLE != 0 {
                                format!(" in vehicle {:#x} seat {}", r.state.vehicle.model, r.state.vehicle.seat)
                            } else {
                                String::new()
                            }
                        );
                    }
                }
                None => println!("bridge : (a write was under way; try again)"),
            }
        }
        if once {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

#[derive(Args, Debug, Clone)]
pub struct QaTrackArgs {
    /// JSON-lines track log written by `--track-log`.
    #[arg(long)]
    log: PathBuf,
    /// Which remote (by name).
    #[arg(long, default_value = "BotTest")]
    name: String,
    #[arg(long, default_value_t = 0)]
    from_unix_ms: u64,
    #[arg(long, default_value_t = u64::MAX)]
    to_unix_ms: u64,
    #[arg(long, allow_hyphen_values = true, value_parser = crate::parse_vec3, default_value = "0,0,0")]
    center: [f32; 3],
    #[arg(long, default_value_t = 6.0)]
    orbit_radius: f32,
    #[arg(long, default_value_t = 2.2)]
    speed: f32,
    /// The bot ran with --vehicle-demo.
    #[arg(long)]
    vehicle_demo: bool,
    #[arg(long, default_value_t = 8.0)]
    car_speed: f32,
    /// Largest playback lag searched (ms).
    #[arg(long, default_value_t = 1500)]
    max_delay_ms: u64,
    /// Pass thresholds: median and 90th percentile error (m).
    #[arg(long, default_value_t = 1.0)]
    max_median_m: f64,
    #[arg(long, default_value_t = 2.5)]
    max_p90_m: f64,
    #[arg(long, default_value_t = 10)]
    min_samples: usize,
}

/// (unix ms, shown position, shown in a vehicle).
type Sample = (u64, [f32; 3], bool);

fn read_track(path: &Path, name: &str, from: u64, to: u64) -> Result<Vec<Sample>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut out = Vec::new();
    let want = format!("\"name\":{}", json::escape(name));
    for line in text.lines().filter(|l| l.contains(&want)) {
        let field = |key: &str| line.split_once(&format!("\"{key}\":")).map(|(_, rest)| rest);
        let Some(t) = field("unix_ms").and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next()).and_then(|d| d.parse::<u64>().ok()) else {
            continue;
        };
        let Some(pos) = field("pos").and_then(|r| r.strip_prefix('[')).and_then(|r| r.split_once(']')).map(|(v, _)| v) else {
            continue;
        };
        let v: Vec<f32> = pos.split(',').filter_map(|c| c.trim().parse().ok()).collect();
        if v.len() == 3 && (from..=to).contains(&t) {
            out.push((t, [v[0], v[1], v[2]], line.contains("\"in_vehicle\":true")));
        }
    }
    Ok(out)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

/// Errors of shown positions against the bot's true orbit `lag` ms earlier.
fn errors(track: &[Sample], bot: &Bot, lag: u64) -> Vec<f64> {
    let mut e: Vec<f64> = track.iter().map(|(t, p, _)| f64::from(distance(*p, bot.position_at(t.saturating_sub(lag))))).collect();
    e.sort_by(f64::total_cmp);
    e
}

pub fn qa_track(a: &QaTrackArgs) -> Result<()> {
    let track = read_track(&a.log, &a.name, a.from_unix_ms, a.to_unix_ms)?;
    let bot = Bot {
        center: a.center,
        radius: a.orbit_radius,
        speed: a.speed,
        vehicle_demo: a.vehicle_demo,
        car_speed: a.car_speed,
        ..Bot::default()
    };
    let mut best: Option<(u64, f64)> = None;
    for lag in (0..=a.max_delay_ms).step_by(2) {
        let m = percentile(&errors(&track, &bot, lag), 0.5);
        if m.is_finite() && best.is_none_or(|(_, b)| m < b) {
            best = Some((lag, m));
        }
    }
    let (lag, _) = best.unwrap_or((0, f64::NAN));
    let e = errors(&track, &bot, lag);
    let radial: Vec<f64> = track.iter().map(|(_, p, _)| f64::from((distance(*p, a.center) - a.orbit_radius).abs())).collect();
    let in_vehicle = track.iter().filter(|s| s.2).count();
    // Whether the shown state was in a vehicle exactly when the bot was (at the best lag).
    let agree = track.iter().filter(|(t, _, v)| {
        let truth = bot.motion_at(t.saturating_sub(lag)) == coop_proto::bot::Motion::Drive;
        truth == *v
    });
    let agree = agree.count();
    let max_radial = radial.iter().copied().fold(0.0, f64::max);
    let (median, p90, max) = (percentile(&e, 0.5), percentile(&e, 0.9), e.last().copied().unwrap_or(f64::NAN));
    let pass = track.len() >= a.min_samples && median <= a.max_median_m && p90 <= a.max_p90_m;
    println!(
        "{}",
        Obj::new()
            .int("samples", track.len() as u64)
            .int("best_lag_ms", lag)
            .float("median_err_m", median)
            .float("p90_err_m", p90)
            .float("max_err_m", max)
            .float("max_radial_err_m", max_radial)
            .int("in_vehicle_samples", in_vehicle as u64)
            .int("on_foot_samples", (track.len() - in_vehicle) as u64)
            .int("vehicle_state_agrees", agree as u64)
            .bool("pass", pass)
            .finish()
    );
    if !pass {
        bail!("track does not converge on the bot's orbit");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_track_lagging_the_orbit_is_measured() {
        let bot = Bot::default();
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join(format!("track-{}.jsonl", std::process::id()));
        let t0 = 1_765_000_000_000u64;
        let mut text = String::new();
        for k in 0..100u64 {
            let t = t0 + k * 100;
            let p = bot.position_at(t - 230);
            text.push_str(&Obj::new().int("unix_ms", t).int("id", 1).str("name", "BotTest").raw("pos", json::vec3(p)).str("how", "between").finish());
            text.push('\n');
            text.push_str(&Obj::new().int("unix_ms", t).int("id", 2).str("name", "Other").raw("pos", "[99,99,99]").finish());
            text.push('\n');
        }
        std::fs::write(&log, text).unwrap();
        let track = read_track(&log, "BotTest", 0, u64::MAX).unwrap();
        assert_eq!(track.len(), 100);
        let e = errors(&track, &bot, 230);
        assert!(track.iter().all(|s| !s.2));
        assert!(percentile(&e, 1.0) < 0.01);
        let args = QaTrackArgs {
            log: log.clone(),
            name: "BotTest".into(),
            from_unix_ms: 0,
            to_unix_ms: u64::MAX,
            center: [0.0; 3],
            orbit_radius: 6.0,
            speed: 2.2,
            vehicle_demo: false,
            car_speed: 8.0,
            max_delay_ms: 1000,
            max_median_m: 0.05,
            max_p90_m: 0.1,
            min_samples: 10,
        };
        assert!(qa_track(&args).is_ok());
        // The wrong orbit fails.
        assert!(qa_track(&QaTrackArgs { orbit_radius: 9.0, ..args }).is_err());
        let _ = std::fs::remove_file(log);
    }
}
