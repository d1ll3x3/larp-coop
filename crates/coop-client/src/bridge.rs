//! `coop-client bridge` — Live IPC automation bridge for scripted QA & agent-driven testing.
//!
//! Opens an existing `coop-ipc` shared-memory file and submits sandbox, world, or
//! activity commands through the lock-free header atomic mailboxes (never competing
//! with `coop-client`'s exclusive SPSC queue ownership).

use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use coop_ipc::{Ipc, sandbox};

#[derive(Subcommand, Debug)]
pub enum BridgeAction {
    /// Spawn a shared vehicle (`heli` or 64-bit hex model key).
    SpawnVeh {
        #[arg(default_value = "heli")]
        model: String,
    },
    /// Heal local player, repair current vehicle, and clear wanted level.
    Heal,
    /// Teleport local player (or driven vehicle) to the active map waypoint.
    TpWaypoint,
    /// Teleport local player beside a remote teammate.
    TpTeammate,
    /// Recreate live remote stand-ins and proxy vehicles cleanly.
    Resync,
    /// Switch local character (`next`, `prev`, `random`, `nearby`, or 64-bit hex model key).
    SetChar {
        target: String,
    },
    /// Restore original story protagonist.
    RestoreChar,
    /// Apply deterministic test damage to the current vehicle (`mask` default 0x0f = tyres+windows+doors+body).
    DamageVeh {
        #[arg(default_value_t = 0x0f)]
        mask: u64,
    },
    /// Set local wanted level (`0..=5`) for police sync testing.
    SetWanted {
        level: u8,
    },
    /// Toggle or set the in-game F1 overlay menu (`toggle`, `open`, `close`).
    Menu {
        #[arg(default_value = "toggle")]
        mode: String,
    },
    /// Tap a virtual key in-game (requires `LARP_COOP_QA_AUTOBOOT=1` in the DLL; e.g. `enter`, `up`, `down`, `esc`, `f1`, `space`, `backspace`, or VK code).
    TapKey {
        key: String,
    },
    /// Update authoritative clock/weather/friendly-fire via server admin command.
    World {
        #[arg(long)]
        hour: Option<u8>,
        #[arg(long)]
        min: Option<u8>,
        #[arg(long)]
        freeze: Option<bool>,
        #[arg(long)]
        weather: Option<String>,
        #[arg(long)]
        friendly_fire: Option<bool>,
    },
}

fn parse_u64_hex_or_dec(raw: &str) -> Result<u64> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).with_context(|| format!("invalid hex u64 '{s}'"))
    } else {
        s.parse::<u64>().with_context(|| format!("invalid u64 '{s}'"))
    }
}

fn parse_u32_hex_or_dec(raw: &str) -> Result<u32> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).with_context(|| format!("invalid hex u32 '{s}'"))
    } else {
        s.parse::<u32>().with_context(|| format!("invalid u32 '{s}'"))
    }
}

pub fn run(ipc_path: &Path, action: BridgeAction) -> Result<()> {
    let ipc = Ipc::open_existing(ipc_path).with_context(|| format!("opening IPC {}", ipc_path.display()))?;
    match action {
        BridgeAction::SpawnVeh { model } => {
            let arg = if model.eq_ignore_ascii_case("heli") {
                sandbox::MODEL_ANY_HELI
            } else {
                parse_u64_hex_or_dec(&model)?
            };
            ipc.submit_sandbox_cmd(sandbox::CMD_SPAWN_VEHICLE, arg);
            println!("{{\"ok\":true,\"cmd\":\"spawn-veh\",\"arg\":\"{arg:#x}\"}}");
        }
        BridgeAction::Heal => {
            ipc.submit_sandbox_cmd(sandbox::CMD_HEAL_CLEAR_WANTED, 0);
            println!("{{\"ok\":true,\"cmd\":\"heal\"}}");
        }
        BridgeAction::TpWaypoint => {
            ipc.submit_sandbox_cmd(sandbox::CMD_TELEPORT_WAYPOINT, 0);
            println!("{{\"ok\":true,\"cmd\":\"tp-waypoint\"}}");
        }
        BridgeAction::TpTeammate => {
            ipc.submit_sandbox_cmd(sandbox::CMD_TELEPORT_TEAMMATE, 0);
            println!("{{\"ok\":true,\"cmd\":\"tp-teammate\"}}");
        }
        BridgeAction::Resync => {
            ipc.submit_sandbox_cmd(sandbox::CMD_RESYNC, 0);
            println!("{{\"ok\":true,\"cmd\":\"resync\"}}");
        }
        BridgeAction::SetChar { target } => {
            let arg = match target.to_ascii_lowercase().as_str() {
                "next" | "any" => sandbox::MODEL_ANY_CHARACTER,
                "prev" => sandbox::MODEL_PREV_CHARACTER,
                "random" => sandbox::MODEL_RANDOM_CHARACTER,
                "nearby" => sandbox::MODEL_CAPTURE_NEAREST,
                _ => parse_u64_hex_or_dec(&target)?,
            };
            ipc.submit_sandbox_cmd(sandbox::CMD_SET_CHARACTER, arg);
            println!("{{\"ok\":true,\"cmd\":\"set-char\",\"arg\":\"{arg:#x}\"}}");
        }
        BridgeAction::RestoreChar => {
            ipc.submit_sandbox_cmd(sandbox::CMD_RESTORE_CHARACTER, 0);
            println!("{{\"ok\":true,\"cmd\":\"restore-char\"}}");
        }
        BridgeAction::DamageVeh { mask } => {
            ipc.submit_sandbox_cmd(sandbox::CMD_DAMAGE_VEHICLE, mask);
            println!("{{\"ok\":true,\"cmd\":\"damage-veh\",\"mask\":{mask}}}");
        }
        BridgeAction::SetWanted { level } => {
            let lv = level.min(5);
            ipc.submit_sandbox_cmd(sandbox::CMD_SET_WANTED, u64::from(lv));
            println!("{{\"ok\":true,\"cmd\":\"set-wanted\",\"level\":{lv}}}");
        }
        BridgeAction::Menu { mode } => {
            let arg = match mode.to_ascii_lowercase().as_str() {
                "toggle" => 0,
                "open" | "on" => 1,
                "close" | "off" => 2,
                other => bail!("invalid menu mode '{other}': expected toggle, open, or close"),
            };
            ipc.submit_sandbox_cmd(sandbox::CMD_TOGGLE_MENU, arg);
            println!("{{\"ok\":true,\"cmd\":\"menu\",\"mode\":\"{mode}\"}}");
        }
        BridgeAction::TapKey { key } => {
            let vk: u64 = match key.to_ascii_lowercase().as_str() {
                "enter" | "return" => 0x0D,
                "esc" | "escape" => 0x1B,
                "backspace" | "back" => 0x08,
                "space" => 0x20,
                "left" => 0x25,
                "up" => 0x26,
                "right" => 0x27,
                "down" => 0x28,
                "f1" => 0x70,
                "e" => b'E' as u64,
                "f" => b'F' as u64,
                "p" => b'P' as u64,
                _ => parse_u64_hex_or_dec(&key)?,
            };
            if vk == 0 || vk > 0xFE {
                bail!("invalid virtual key '{key}' ({vk:#x})");
            }
            ipc.submit_sandbox_cmd(sandbox::CMD_QA_TAP_KEY, vk);
            println!("{{\"ok\":true,\"cmd\":\"tap-key\",\"vk\":\"{vk:#x}\"}}");
        }
        BridgeAction::World { hour, min, freeze, weather, friendly_fire } => {
            let weather_hash = match weather {
                Some(ref w) => Some(parse_u32_hex_or_dec(w)?),
                None => None,
            };
            ipc.submit_world_cmd(hour, min, freeze, weather_hash, friendly_fire);
            println!("{{\"ok\":true,\"cmd\":\"world\"}}");
        }
    }
    Ok(())
}
