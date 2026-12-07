//! `coop-client inspect` — reads `coop-ipc` v20 shared memory as JSON or text.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use coop_ipc::{Ipc, get_str};
use coop_proto::{Protagonist, pflag};

fn role_name(b: u8) -> &'static str {
    Protagonist::from_u8(b).map_or("?", Protagonist::name)
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn vec3_json(v: [f32; 3]) -> String {
    format!("[{:.3},{:.3},{:.3}]", v[0], v[1], v[2])
}

pub fn inspect(path: &Path, once: bool, as_json: bool) -> Result<()> {
    let ipc = Ipc::open_existing(path).with_context(|| format!("opening {}", path.display()))?;
    loop {
        let h = ipc.header();
        let loc = ipc.read_local();
        let cli = ipc.read_client();
        let g2c_len = ipc.game_to_client().len();
        let c2g_len = ipc.client_to_game().len();
        let g2c_drop = ipc.game_to_client().dropped();
        let c2g_drop = ipc.client_to_game().dropped();

        if as_json {
            let remotes_json: Vec<String> = cli
                .as_ref()
                .map(|c| {
                    c.remotes
                        .iter()
                        .filter(|r| r.active != 0)
                        .map(|r| {
                            let wp = r.waypoint.get().map_or_else(|| "null".into(), vec3_json);
                            format!(
                                "{{\"id\":{},\"name\":{},\"role\":{},\"pos\":{},\"heading\":{:.3},\"health_pct\":{},\"paused\":{},\"outfit_hash\":\"{:#x}\",\"outfit_items\":{},\"waypoint\":{}}}",
                                r.player_id,
                                escape_json(&get_str(&r.name)),
                                escape_json(role_name(r.role)),
                                vec3_json(r.pos),
                                r.heading,
                                r.health_pct(),
                                r.flags & pflag::PAUSED != 0,
                                r.outfit.hash,
                                r.outfit.count,
                                wp,
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();

            let world_json = cli.as_ref().map_or_else(
                || "null".into(),
                |c| {
                    format!(
                        "{{\"valid\":{},\"clock\":\"{:02}:{:02}:{:02}\",\"server_tick\":{},\"weather\":\"{:#x}\",\"wind_speed\":{:.2},\"rain\":{:.2},\"snow\":{:.2}}}",
                        c.world.valid != 0,
                        c.world.clock_hour,
                        c.world.clock_min,
                        c.world.clock_sec,
                        c.world.server_tick,
                        c.world.weather_hash,
                        c.world.wind_speed,
                        c.world.rain,
                        c.world.snow,
                    )
                },
            );

            let local_json = loc.as_ref().map_or_else(
                || "null".into(),
                |l| {
                    format!(
                        "{{\"valid\":{},\"pos\":{},\"heading\":{:.3},\"stand_ins\":{},\"natives_found\":{},\"natives_total\":{},\"paused\":{},\"last_error\":{}}}",
                        l.valid != 0,
                        vec3_json(l.pos),
                        l.heading,
                        l.stand_ins,
                        l.natives_found,
                        l.natives_total,
                        l.flags & pflag::PAUSED != 0,
                        escape_json(&get_str(&l.last_error)),
                    )
                },
            );

            let magic = String::from_utf8_lossy(&h.magic).trim_end_matches('\0').to_owned();
            println!(
                "{{\"magic\":{},\"version\":{},\"struct_size\":{},\"feature_flags\":{},\"game_heartbeat\":{},\"client_heartbeat\":{},\"server_connected\":{},\"local_player_id\":{},\"assigned_role\":{},\"remote_count\":{},\"rtt_ms\":{},\"interp_delay_ms\":{},\"server_tick\":{},\"ped_pool_pct\":{},\"veh_pool_pct\":{},\"veh_guard_armed\":{},\"attach_state\":{},\"queues\":{{\"g2c_len\":{},\"c2g_len\":{},\"g2c_dropped\":{},\"c2g_dropped\":{}}},\"local\":{},\"world\":{},\"remotes\":[{}]}}",
                escape_json(&magic),
                h.version,
                h.struct_size,
                h.feature_flags,
                h.game_heartbeat,
                h.client_heartbeat,
                h.server_connected,
                h.local_player_id,
                escape_json(role_name(h.assigned_role)),
                h.remote_count,
                h.rtt_ms,
                h.interp_delay_ms,
                h.server_tick,
                h.ped_pool_pct,
                h.veh_pool_pct,
                h.veh_guard_armed,
                escape_json(&format!("{:?}", h.attach_state)),
                g2c_len,
                c2g_len,
                g2c_drop,
                c2g_drop,
                local_json,
                world_json,
                remotes_json.join(","),
            );
        } else {
            println!(
                "== {} (v{}, {} B) | connected={} id={} role={} rtt={}ms delay={}ms tick={} | pools P={}% V={}% veh_guard={}",
                path.display(),
                h.version,
                h.struct_size,
                h.server_connected,
                h.local_player_id,
                role_name(h.assigned_role),
                h.rtt_ms,
                h.interp_delay_ms,
                h.server_tick,
                h.ped_pool_pct,
                h.veh_pool_pct,
                h.veh_guard_armed,
            );
            println!(
                "   game_hb={} client_hb={} attach={:?} features={:#x} queues(g2c={}/{}, c2g={}/{})",
                h.game_heartbeat, h.client_heartbeat, h.attach_state, h.feature_flags, g2c_len, g2c_drop, c2g_len, c2g_drop
            );
            if let Some(c) = cli {
                if c.world.valid != 0 {
                    println!(
                        "   world: {:02}:{:02}:{:02} weather={:#x} wind={:.1} rain={:.2}",
                        c.world.clock_hour, c.world.clock_min, c.world.clock_sec, c.world.weather_hash, c.world.wind_speed, c.world.rain
                    );
                }
                for r in c.remotes.iter().filter(|r| r.active != 0) {
                    println!(
                        "   remote #{} {} [{}] pos={:.1?} hp={}% paused={}",
                        r.player_id,
                        get_str(&r.name),
                        role_name(r.role),
                        r.pos,
                        r.health_pct(),
                        r.flags & pflag::PAUSED != 0
                    );
                }
            }
        }
        if once {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}
