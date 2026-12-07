//! `inspect` (what both sides write into the shared file) and the hidden
//! `qa-track` (convergence of a logged remote track against the bot's orbit).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Args;
use coop_ipc::{
    AttachState, BridgeToGame, GameToBridge, Ipc, MirrorNpcSnapshot, NameTagSnapshot, PlayerSnapshot, SessionPhase, WaypointSnapshot, get_str,
    npc_flag,
};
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
        .str("weapon", &format!("{:#x}", s.weapon))
        .int("shots", s.shots)
        .int("health_pct", s.health_pct)
        .int("pose_flags", s.pose_flags)
        .raw("aim_at", if s.pose_flags & coop_proto::pose::AIMING != 0 { json::vec3(s.aim_at) } else { "null".into() })
        .bool("in_vehicle", s.flags & coop_proto::flag::IN_VEHICLE != 0)
        .str("vehicle_model", &format!("{:#x}", s.vehicle.model))
        .int("vehicle_seat", s.vehicle.seat)
        .str("vehicle_kind", vehicle_kind_name(s.vehicle.kind))
        .int("vehicle_net_id", s.vehicle.net_id)
        .str("revive_state", revive_state_name(s.revive_state))
        .int("revive_progress", s.revive_progress)
        .raw("reviver", s.reviver().map_or("null".into(), |p| p.to_string()))
        .raw("reviving", s.reviving().map_or("null".into(), |p| p.to_string()))
        .int("wanted", s.wanted_level)
        .bool("paused", s.pose_flags & coop_proto::pose::PAUSED != 0)
        .finish()
}

/// The sky of a world snapshot as JSON.
fn sky_json(w: &coop_ipc::WorldSnapshot) -> String {
    Obj::new()
        .float("wind_speed", f64::from(w.wind_speed))
        .float("wind_dir", f64::from(w.wind_dir))
        .float("rain_level", f64::from(w.rain_level))
        .float("snow_level", f64::from(w.snow_level))
        .finish()
}

/// A traffic list as JSON.
fn traffic_json(list: &[coop_ipc::TrafficSnapshot], count: u8) -> String {
    json::array(list.iter().take(usize::from(count).min(coop_ipc::MAX_TRAFFIC)).map(|t| {
        Obj::new()
            .int("id", t.id)
            .str("model", &format!("{:#x}", t.model))
            .str("kind", vehicle_kind_name(t.kind))
            .raw("pos", json::vec3(t.position))
            .raw("vel", json::vec3(t.velocity))
            .int("flags", t.flags)
            .finish()
    }))
}

/// A revive state byte as words.
pub fn revive_state_name(state: u8) -> &'static str {
    coop_proto::RevivePhase::from_u8(state).map_or("unknown", coop_proto::RevivePhase::name)
}

/// A ring of explosions as JSON (the newest `seq`, at most the ring's length).
fn explosions_json(seq: u32, ring: &[coop_ipc::ExplosionSnapshot; coop_ipc::MAX_EXPLOSIONS], from: Option<&[u8; coop_ipc::MAX_EXPLOSIONS]>) -> String {
    let shown = (seq as usize).min(coop_ipc::MAX_EXPLOSIONS) as u32;
    let items: Vec<String> = (0..shown)
        .rev()
        .map(|k| seq.wrapping_sub(k))
        .map(|n| {
            let slot = coop_ipc::explosion_slot(n);
            let e = ring[slot];
            let o = Obj::new().int("n", n).raw("pos", json::vec3(e.position)).int("type", e.exp_type);
            match from {
                Some(f) => o.int("from", f[slot]).finish(),
                None => o.finish(),
            }
        })
        .collect();
    json::array(items)
}

/// A vehicle kind byte as a word (`unknown` for a value no build writes).
pub fn vehicle_kind_name(kind: u8) -> &'static str {
    coop_proto::VehicleKind::from_u8(kind).map_or("unknown", coop_proto::VehicleKind::name)
}

/// The pose bits as words.
pub fn pose_text(bits: u16) -> String {
    use coop_proto::pose;
    let names = [
        (pose::DUCKING, "ducking"),
        (pose::CLIMBING, "climbing"),
        (pose::VAULTING, "vaulting"),
        (pose::DIVING, "diving"),
        (pose::AIMING, "aiming"),
        (pose::DOWNED, "down"),
        (pose::IN_MISSION, "mission"),
        (pose::IN_CUTSCENE, "cutscene"),
        (pose::MELEE, "melee"),
        (pose::PAUSED, "paused"),
    ];
    let words: Vec<&str> = names.iter().filter(|(b, _)| bits & b != 0).map(|(_, n)| *n).collect();
    if words.is_empty() { "-".into() } else { words.join("+") }
}

/// The name tags the DLL projected (visible ones and down players).
pub fn nametags_json(tags: &[NameTagSnapshot]) -> String {
    json::array(tags.iter().filter(|t| t.visible != 0 || t.downed != 0).map(|t| {
        Obj::new()
            .int("id", t.player_id)
            .bool("visible", t.visible != 0)
            .bool("downed", t.downed != 0)
            .int("health_pct", t.health_pct)
            .float("x", f64::from(t.screen_x))
            .float("y", f64::from(t.screen_y))
            .float("distance_m", f64::from(t.distance_m))
            .finish()
    }))
}

/// A mirrored person's flags as words.
pub fn npc_text(flags: u8) -> String {
    let names = [
        (npc_flag::HOSTILE, "hostile"),
        (npc_flag::DEAD, "dead"),
        (npc_flag::SHOOTING, "shooting"),
        (npc_flag::AIMING, "aiming"),
        (npc_flag::AMBIENT, "ambient"),
        (npc_flag::FLEEING, "fleeing"),
    ];
    let words: Vec<&str> = names.iter().filter(|(b, _)| flags & b != 0).map(|(_, n)| *n).collect();
    if words.is_empty() { "-".into() } else { words.join("+") }
}

/// The people of a list as JSON.
pub fn npcs_json(npcs: &[MirrorNpcSnapshot], count: u8) -> String {
    json::array(npcs.iter().take(usize::from(count).min(npcs.len())).map(|n| {
        Obj::new()
            .int("id", n.id)
            .str("model", &format!("{:#x}", n.model))
            .raw("pos", json::vec3(n.position))
            .float("heading", f64::from(n.heading))
            .str("weapon", &format!("{:#x}", n.weapon))
            .int("health_pct", n.health_pct)
            .str("flags", &npc_text(n.flags))
            .int("vehicle_net_id", n.vehicle_net_id)
            .int("seat_index", n.seat_index)
            .finish()
    }))
}

/// The local player's cash as read (`null` while unknown).
fn cash_json(cash: i64) -> String {
    if cash < 0 { "null".into() } else { cash.to_string() }
}

/// A waypoint as JSON: `[x, y, z]`, or `null` while there is none.
pub fn waypoint_json(w: &WaypointSnapshot) -> String {
    w.get().map_or("null".into(), json::vec3)
}

/// A waypoint as text.
pub fn waypoint_text(w: &WaypointSnapshot) -> String {
    w.get().map_or("none".into(), |p| format!("{p:.1?}"))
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
        .raw("sky", sky_json(&g.world))
        .int("traffic_seq", g.traffic_seq)
        .int("traffic_count", g.traffic_count)
        .raw("traffic", traffic_json(&g.traffic, g.traffic_count))
        .bool("secondary_ped_present", g.secondary_ped_present != 0)
        .bool("secondary_parked", g.secondary_parked != 0)
        .int("active_vehicles", g.active_vehicles)
        .int("blips_active", g.blips_active)
        .bool("role_warning", g.role_warning != 0)
        .str("secondary_model", &format!("{:#x}", g.secondary_model))
        .str("secondary_outfit", &format!("{:#x}", g.secondary_outfit))
        .int("appearance_items", g.local_appearance.count)
        .str("appearance_hash", &format!("{:#x}", g.local_appearance.hash))
        .raw("local_waypoint", waypoint_json(&g.local_waypoint))
        .raw("nametags", nametags_json(&g.nametags))
        .int("revive_target_seq", g.revive_target_seq)
        .int("revive_target_player", g.revive_target_player)
        .bool("in_mission", g.local.pose_flags & coop_proto::pose::IN_MISSION != 0)
        .bool("in_cutscene", g.local.pose_flags & coop_proto::pose::IN_CUTSCENE != 0)
        .bool("cutscene_hold", g.cutscene_hold != 0)
        .int("mirror_npcs_seq", g.mirror_npcs_seq)
        .int("mirror_npcs_count", g.mirror_npcs_count)
        .raw("mirror_npcs", npcs_json(&g.mirror_npcs, g.mirror_npcs_count))
        .int("npc_hit_seq", g.npc_hit_seq)
        .int("party_reward_seq", g.party_reward_seq)
        .int("party_reward_amount", g.party_reward_amount)
        .raw("local_revive", coop_ipc::revive_text(&g.local, true).map_or("null".into(), |t| json::escape(&t)))
        .int("explosion_seq", g.explosion_seq)
        .raw("explosions", explosions_json(g.explosion_seq, &g.explosions, None))
        .raw("local_cash", cash_json(g.local_cash))
        .int("world_npcs_active", g.world_npcs_active)
        .int("world_vehs_active", g.world_vehs_active)
        .int("ped_pool_pct", g.ped_pool_pct)
        .int("veh_pool_pct", g.veh_pool_pct)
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
                .str("weapon", &format!("{:#x}", r.state.weapon))
                .int("shots", r.state.shots)
                .int("health_pct", r.state.health_pct)
                .int("pose_flags", r.state.pose_flags)
                .bool("in_vehicle", r.state.flags & coop_proto::flag::IN_VEHICLE != 0)
                .str("vehicle_model", &format!("{:#x}", r.state.vehicle.model))
                .int("vehicle_seat", r.state.vehicle.seat)
                .str("vehicle_kind", vehicle_kind_name(r.state.vehicle.kind))
                .int("vehicle_net_id", r.state.vehicle.net_id)
                .str("revive_state", revive_state_name(r.state.revive_state))
                .int("revive_progress", r.state.revive_progress)
                .int("wanted", r.state.wanted_level)
                .bool("paused", r.state.pose_flags & coop_proto::pose::PAUSED != 0)
                .raw("revive", coop_ipc::revive_text(&r.state, false).map_or("null".into(), |t| json::escape(&t)))
                .int("appearance_items", r.appearance.count)
                .str("appearance_hash", &format!("{:#x}", r.appearance.hash))
                .raw("waypoint", waypoint_json(&r.waypoint))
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
        .int("revive_received_seq", b.revive_received_seq)
        .bool("world_target_valid", b.world_target.valid != 0)
        .int("mirror_npcs_seq", b.mirror_npcs_seq)
        .int("mirror_npcs_count", b.mirror_npcs_count)
        .raw("mirror_npcs", npcs_json(&b.mirror_npcs, b.mirror_npcs_count))
        .int("npc_hit_seq", b.npc_hit_seq)
        .int("party_reward_seq", b.party_reward_seq)
        .int("party_reward_amount", b.party_reward_amount)
        .int("local_vehicle_net_id", b.local_vehicle_net_id)
        .int("party_wanted", b.party_wanted)
        .bool("world_traffic", b.flags & coop_ipc::flags::WORLD_TRAFFIC != 0)
        .raw("world_target_sky", sky_json(&b.world_target))
        .int("traffic_seq", b.traffic_seq)
        .int("traffic_count", b.traffic_count)
        .raw("traffic", traffic_json(&b.traffic, b.traffic_count))
        .int("explosion_seq", b.explosion_seq)
        .raw("explosions", explosions_json(b.explosion_seq, &b.explosions, Some(&b.explosion_from)))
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
                    if g.local_valid != 0 {
                        let l = &g.local;
                        println!(
                            "  combat: weapon {:#x} shots {} health {}% pose {}{}; revives given {} (last to #{})",
                            l.weapon,
                            l.shots,
                            l.health_pct,
                            pose_text(l.pose_flags),
                            if l.pose_flags & coop_proto::pose::AIMING != 0 { format!(" aim {:.1?}", l.aim_at) } else { String::new() },
                            g.revive_target_seq,
                            g.revive_target_player
                        );
                    }
                    println!("  local waypoint: {}", waypoint_text(&g.local_waypoint));
                    if let Some(line) = coop_ipc::revive_text(&g.local, true) {
                        println!("  revive: {line}");
                    }
                    println!("  explosions seen by this game: {}", g.explosion_seq);
                    println!(
                        "  wanted {}; sky: wind {:.1} m/s toward {:.2} rad, rain {:.2}, snow {:.2}; street traffic shared: {} (list #{})",
                        g.local.wanted_level,
                        g.world.wind_speed,
                        g.world.wind_dir,
                        g.world.rain_level,
                        g.world.snow_level,
                        g.traffic_count,
                        g.traffic_seq
                    );
                    for t in g.nametags.iter().filter(|t| t.visible != 0 || t.downed != 0) {
                        println!(
                            "  name tag #{}: {} at ({:.3}, {:.3}) {:.0} m, health {}%{}",
                            t.player_id,
                            if t.visible != 0 { "on screen" } else { "off screen" },
                            t.screen_x,
                            t.screen_y,
                            t.distance_m,
                            t.health_pct,
                            if t.downed != 0 { ", DOWN" } else { "" }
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
                    println!(
                        "  missions: in mission {} in cutscene {} held for the host's cutscene {}; cash {}; people shared {} (list #{}); hits sent {}; cash shared {} reward(s), {} in all",
                        u8::from(g.local.pose_flags & coop_proto::pose::IN_MISSION != 0),
                        u8::from(g.local.pose_flags & coop_proto::pose::IN_CUTSCENE != 0),
                        g.cutscene_hold,
                        cash_json(g.local_cash),
                        g.mirror_npcs_count,
                        g.mirror_npcs_seq,
                        g.npc_hit_seq,
                        g.party_reward_seq,
                        g.party_reward_amount
                    );
                    for n in g.mirror_npcs.iter().take(usize::from(g.mirror_npcs_count)) {
                        println!("  person #{:#06x} model {:#x} at {:.1?} health {}% {}", n.id, n.model, n.position, n.health_pct, npc_text(n.flags));
                    }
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
                        "bridge : pid {} hb {} {} id {} role {} host {} flags {:#04x} rtt {} ms delay {} ms remotes {} revives received {}",
                        b.bridge_pid,
                        b.bridge_heartbeat,
                        SessionPhase::from_u32(b.session_phase).name(),
                        b.local_player_id,
                        role_name(b.local_role),
                        b.is_host,
                        b.flags,
                        b.rtt_ms,
                        b.interp_delay_ms,
                        b.remote_count,
                        b.revive_received_seq
                    );
                    println!(
                        "  host's people mirrored {} (list #{}); hits received {}; cash received {} reward(s), {} in all",
                        b.mirror_npcs_count,
                        b.mirror_npcs_seq,
                        b.npc_hit_seq,
                        b.party_reward_seq,
                        b.party_reward_amount
                    );
                    for r in b.remotes.iter().filter(|r| r.active != 0) {
                        println!(
                            "  #{} {:<24} {:<6} age {:>5} ms pos {:.2?} heading {:.2} model {:#x} weapon {:#x} shots {} health {}% pose {} waypoint {}{}",
                            r.player_id,
                            get_str(&r.name),
                            role_name(r.role),
                            r.age_ms,
                            r.state.position,
                            r.state.heading,
                            r.model,
                            r.state.weapon,
                            r.state.shots,
                            r.state.health_pct,
                            pose_text(r.state.pose_flags),
                            waypoint_text(&r.waypoint),
                            if r.state.pose_flags & coop_proto::pose::PAUSED != 0 {
                                " (Paused)".to_string()
                            } else if let Some(line) = coop_ipc::revive_text(&r.state, false) {
                                format!(" ({line})")
                            } else if r.state.flags & coop_proto::flag::IN_VEHICLE != 0 {
                                format!(
                                    " in vehicle {:#x} seat {} kind {} net id {}",
                                    r.state.vehicle.model,
                                    r.state.vehicle.seat,
                                    vehicle_kind_name(r.state.vehicle.kind),
                                    r.state.vehicle.net_id
                                )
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

    #[test]
    fn inspect_shows_waypoints_or_none() {
        assert_eq!(waypoint_json(&WaypointSnapshot::default()), "null");
        assert_eq!(waypoint_text(&WaypointSnapshot::default()), "none");
        let w = WaypointSnapshot::at([100.0, -200.5, 30.0]);
        assert_eq!(waypoint_json(&w), "[100,-200.5,30]");
        assert_eq!(waypoint_text(&w), "[100.0, -200.5, 30.0]");
        let mut b = BridgeToGame { remote_count: 1, ..BridgeToGame::default() };
        b.remotes[0].active = 1;
        b.remotes[0].waypoint = w;
        assert!(bridge_json(&b).contains("\"waypoint\":[100,-200.5,30]"), "{}", bridge_json(&b));
        let g = GameToBridge { local_waypoint: w, ..GameToBridge::default() };
        assert!(game_json(&g).contains("\"local_waypoint\":[100,-200.5,30]"));
    }

    #[test]
    fn inspect_shows_combat_stance_tags_and_revives() {
        use coop_proto::pose;
        assert_eq!(pose_text(0), "-");
        assert_eq!(pose_text(pose::AIMING | pose::DUCKING), "ducking+aiming");
        let mut g = GameToBridge { revive_target_seq: 3, revive_target_player: 1, ..GameToBridge::default() };
        g.local.weapon = 0x1b06_d571;
        g.local.shots = 9;
        g.local.health_pct = 42;
        g.local.pose_flags = pose::AIMING;
        g.local.aim_at = [1.0, 2.0, 3.0];
        g.nametags[0] = NameTagSnapshot { player_id: 1, visible: 1, downed: 1, health_pct: 10, screen_x: 0.5, screen_y: 0.25, distance_m: 7.0 };
        let j = game_json(&g);
        for want in ["\"weapon\":\"0x1b06d571\"", "\"shots\":9", "\"health_pct\":42", "\"aim_at\":[1,2,3]", "\"revive_target_seq\":3", "\"downed\":true", "\"x\":0.5"] {
            assert!(j.contains(want), "{want} in {j}");
        }
        assert_eq!(nametags_json(&[NameTagSnapshot::default(); 2]), "[]", "hidden tags are left out");
        let mut b = BridgeToGame { remote_count: 1, revive_received_seq: 2, ..BridgeToGame::default() };
        b.remotes[0].active = 1;
        b.remotes[0].state.pose_flags = pose::DOWNED;
        b.remotes[0].state.health_pct = 12;
        let j = bridge_json(&b);
        assert!(j.contains("\"revive_received_seq\":2") && j.contains("\"pose_flags\":32") && j.contains("\"health_pct\":12"), "{j}");
    }
}
