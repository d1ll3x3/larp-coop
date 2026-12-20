//! `coop-client bridge` — Live IPC automation bridge & scripted QA peer driver.
//!
//! Opens an existing `coop-ipc` shared-memory file and submits sandbox, world, or
//! activity commands through the lock-free header atomic mailboxes (never competing
//! with `coop-client`'s exclusive SPSC queue ownership), or drives a second
//! simulated game instance (`qa-peer`) at 30 Hz for unattended end-to-end QA.

mod qa;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use coop_client::replay::{ReplayArgs, run_full_pop_replay};
use coop_ipc::{
    AttachState, EventKind, Ipc, IpcEvent, LocalPopSnapshot, LocalSnapshot, OwnedVehicle, PopPedSlot, PopVehSlot,
    TaskSigSlot, sandbox,
};
use coop_proto::{DRIVER_SEAT, PopPedKind, PopVehKind, VehicleKind, pflag, pop_pflag, vflag};

#[derive(Subcommand, Debug)]
pub enum BridgeAction {
    /// Spawn a shared vehicle (`heli` or 64-bit hex model key).
    SpawnVeh {
        #[arg(default_value = "heli")]
        model: String,
    },
    /// Heal local player, repair current/nearby owned vehicle, and clear wanted level.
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
    /// Opt-in local co-op wardrobe control (`save`, `restore`, `clear`, `auto-on`, `auto-off`, or `status`).
    Wardrobe {
        action: String,
    },
    /// Apply deterministic test damage to the current/nearby owned vehicle (`mask` default 15 = tyres+windows+doors+body).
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
    /// Tap a virtual key in-game (requires `LARP_COOP_QA_AUTOBOOT=1` in the DLL).
    TapKey {
        key: String,
    },
    /// Hold a virtual key in-game for `ms` milliseconds (requires `LARP_COOP_QA_AUTOBOOT=1` in the DLL).
    HoldKey {
        key: String,
        #[arg(default_value_t = 1500)]
        ms: u64,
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
    /// Drive a second `coop-client`'s IPC file as a scripted live QA peer (`standin-combat`, `mirror-host`, `full-pop`, `follow-owner`, `movement-matrix`, `anim-matrix`).
    QaPeer {
        /// Scenario name: `standin-combat`, `mirror-host`, `full-pop`, `follow-owner`, `movement-matrix`, or `anim-matrix`.
        #[arg(long)]
        scenario: String,
        /// Origin coordinates `x,y,z` around which to stage the scenario.
        #[arg(long, allow_hyphen_values = true)]
        origin: String,
        /// Total duration in seconds.
        #[arg(long, default_value_t = 36)]
        duration: u64,
        /// Optional host IPC path to track live player coordinates (`follow-owner`, `movement-matrix`, `anim-matrix`, or live aim).
        #[arg(long)]
        follow_ipc: Option<PathBuf>,
    },
    /// Capture genuine Full-Pop Owner population from `--host-ipc` (read-only), validate fail-closed,
    /// and replay it back as `sim_owner` Mirror over `--ipc` with `95%`/`100%`, per-ID, and drain metrics.
    FullPopReplay {
        /// Read-only path to the live Secondary game's `coop.ipc` file.
        #[arg(long)]
        host_ipc: PathBuf,
        /// Duration (seconds) for Stage 1 authentic Owner capture before claiming `sim_owner`.
        #[arg(long, default_value_t = 18)]
        capture_secs: u64,
        /// Duration (seconds) for Stage 2 Mirror playback after fail-closed validation passes.
        #[arg(long, default_value_t = 120)]
        playback_secs: u64,
        /// Post-release observation window (seconds) measuring ownership recovery and `script_veh_used` drain.
        #[arg(long, default_value_t = 25)]
        drain_secs: u64,
        /// Optional synthetic capture age (ms) used ONLY by offline negative tests to prove fail-closed rejection.
        #[arg(long, default_value_t = 0)]
        force_stale_ms: u64,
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

fn parse_vk(key: &str) -> Result<u64> {
    let vk: u64 = match key.to_ascii_lowercase().as_str() {
        "enter" | "return" => 0x0D,
        "esc" | "escape" => 0x1B,
        "backspace" | "back" => 0x08,
        "space" => 0x20,
        "shift" => 0x10,
        "ctrl" => 0x11,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "f1" => 0x70,
        "w" => b'W' as u64,
        "a" => b'A' as u64,
        "s" => b'S' as u64,
        "d" => b'D' as u64,
        "e" => b'E' as u64,
        "f" => b'F' as u64,
        "p" => b'P' as u64,
        _ => parse_u64_hex_or_dec(key)?,
    };
    if vk == 0 || vk > 0xFE {
        bail!("invalid virtual key '{key}' ({vk:#x})");
    }
    Ok(vk)
}

fn parse_vec3(raw: &str) -> Result<[f32; 3]> {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 3 {
        bail!("expected 'x,y,z' for coordinates, got '{raw}'");
    }
    Ok([
        parts[0].trim().parse::<f32>().context("parsing x")?,
        parts[1].trim().parse::<f32>().context("parsing y")?,
        parts[2].trim().parse::<f32>().context("parsing z")?,
    ])
}

pub fn run(ipc_path: &Path, action: BridgeAction, stop: &AtomicBool) -> Result<()> {
    if let BridgeAction::QaPeer { scenario, origin, duration, follow_ipc } = action {
        return run_qa_peer(ipc_path, &scenario, parse_vec3(&origin)?, duration, follow_ipc.as_deref());
    }
    if let BridgeAction::FullPopReplay { host_ipc, capture_secs, playback_secs, drain_secs, force_stale_ms } = action {
        return run_full_pop_replay(
            ipc_path,
            &ReplayArgs {
                host_ipc,
                capture_secs,
                playback_secs,
                drain_secs,
                force_stale_ms,
                loop_trace: matches!(std::env::var("LARP_COOP_REPLAY_LOOP").as_deref(), Ok("1")),
            },
            stop,
        );
    }
    if let BridgeAction::Wardrobe { ref action } = action
        && action.eq_ignore_ascii_case("status")
    {
        return print_wardrobe_status(ipc_path);
    }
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
            println!(
                "{{\"ok\":true,\"cmd\":\"set-char\",\"arg\":\"{arg:#x}\",\"experimental_warning\":\"full NPC avatar on Primary/Secondary suspends in-game phone and live wallet while active; saves, cash, and logical role are untouched\"}}"
            );
        }
        BridgeAction::RestoreChar => {
            ipc.submit_sandbox_cmd(sandbox::CMD_RESTORE_CHARACTER, 0);
            println!("{{\"ok\":true,\"cmd\":\"restore-char\"}}");
        }
        BridgeAction::Wardrobe { action } => {
            let arg = match action.to_ascii_lowercase().as_str() {
                "save" => sandbox::WARDROBE_SAVE,
                "restore" => sandbox::WARDROBE_RESTORE,
                "clear" => sandbox::WARDROBE_CLEAR,
                "auto-on" => sandbox::WARDROBE_AUTO_ON,
                "auto-off" => sandbox::WARDROBE_AUTO_OFF,
                other => bail!("invalid wardrobe action '{other}': expected save, restore, clear, auto-on, auto-off, or status"),
            };
            ipc.submit_sandbox_cmd(sandbox::CMD_WARDROBE, arg);
            println!("{{\"ok\":true,\"cmd\":\"wardrobe\",\"action\":\"{}\"}}", action.to_ascii_lowercase());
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
            let vk = parse_vk(&key)?;
            ipc.submit_sandbox_cmd(sandbox::CMD_QA_TAP_KEY, vk);
            println!("{{\"ok\":true,\"cmd\":\"tap-key\",\"vk\":\"{vk:#x}\"}}");
        }
        BridgeAction::HoldKey { key, ms } => {
            let vk = parse_vk(&key)?;
            let clamped = ms.clamp(50, 8_000);
            ipc.submit_sandbox_cmd(sandbox::CMD_QA_TAP_KEY, vk | (clamped << 8));
            println!("{{\"ok\":true,\"cmd\":\"hold-key\",\"vk\":\"{vk:#x}\",\"ms\":{clamped}}}");
        }
        BridgeAction::World { hour, min, freeze, weather, friendly_fire } => {
            let weather_hash = match weather {
                Some(ref w) => Some(parse_u32_hex_or_dec(w)?),
                None => None,
            };
            ipc.submit_world_cmd(hour, min, freeze, weather_hash, friendly_fire);
            println!("{{\"ok\":true,\"cmd\":\"world\"}}");
        }
        BridgeAction::QaPeer { .. } | BridgeAction::FullPopReplay { .. } => unreachable!(),
    }
    Ok(())
}

/// Parsed read-only summary of the sidecar opt-in wardrobe file (`larp-coop-wardrobe.txt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WardrobeFileStatus {
    exists: bool,
    valid_header: bool,
    auto_restore: bool,
    entries: usize,
}

fn read_wardrobe_status(ipc_path: &Path) -> Result<WardrobeFileStatus> {
    let path = coop_ipc::wardrobe_path(ipc_path);
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(WardrobeFileStatus {
                exists: false,
                valid_header: false,
                auto_restore: false,
                entries: 0,
            });
        }
        Err(e) => return Err(e).with_context(|| format!("reading wardrobe file {}", path.display())),
    };
    let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
    let valid_header = lines.next().is_some_and(|h| h == "# larp-coop wardrobe v1");
    if !valid_header {
        return Ok(WardrobeFileStatus {
            exists: true,
            valid_header: false,
            auto_restore: false,
            entries: 0,
        });
    }
    let mut auto_restore = false;
    let mut entries = 0usize;
    for line in lines {
        if line.starts_with('#') {
            continue;
        }
        if let Some(v) = line.strip_prefix("auto_restore=") {
            auto_restore = matches!(v.trim(), "1" | "true");
        } else if line.starts_with("entry ") {
            entries += 1;
        }
    }
    Ok(WardrobeFileStatus { exists: true, valid_header: true, auto_restore, entries })
}

/// Prints a read-only JSON summary of the sidecar opt-in wardrobe file beside `ipc_path`.
fn print_wardrobe_status(ipc_path: &Path) -> Result<()> {
    let st = read_wardrobe_status(ipc_path)?;
    println!(
        "{{\"ok\":true,\"cmd\":\"wardrobe\",\"action\":\"status\",\"exists\":{},\"valid_header\":{},\"auto_restore\":{},\"entries\":{}}}",
        st.exists, st.valid_header, st.auto_restore, st.entries
    );
    Ok(())
}

/// Drives a second `coop-client` through its shared-memory IPC file as a scripted live
/// simulated game instance (30 Hz) to test real locomotion, crouch-aim, firing, reload,
/// drive-by, bidirectional vehicle damage, and OneSync Mirror mode end-to-end.
fn run_qa_peer(
    ipc_path: &Path,
    scenario: &str,
    mut origin: [f32; 3],
    duration_secs: u64,
    follow_ipc_path: Option<&Path>,
) -> Result<()> {
    const MODEL_SEDAN: u64 = 0x65a4_6d35_b8a9_cfad;
    const MODEL_COUPE: u64 = 0x3d45_e1e6_9ec0_9232;
    const MODEL_SECONDARY: u64 = 0x6b13_b6b4_3f95_9856;
    const PED_MODELS: [u64; 4] = [
        0x8a7a_70e9_6c6f_56a8,
        0xe6cb_a91c_740f_aa34,
        0x1ac3_3233_2a7e_7c3f,
        0xda41_2f9f_9201_73bc,
    ];
    const WEAPON_PISTOL: u32 = 0x362c_337e;
    const TASK_RELOAD_ID: u16 = 0x0154;

    qa::validate(scenario, duration_secs, follow_ipc_path.is_some())?;
    anyhow::ensure!(origin.iter().all(|v| v.is_finite()), "invalid QA origin");
    let ipc = Ipc::open_existing(ipc_path).context("open the dedicated QA client first")?;
    let follow_ipc = follow_ipc_path.map(Ipc::open_existing).transpose().context("opening follow IPC")?;
    if let Some(path) = follow_ipc_path {
        anyhow::ensure!(path.canonicalize()? != ipc_path.canonicalize()?, "QA and game IPC must differ");
    }
    let mut lease = qa::Lease::claim(&ipc)?;
    let want_sim_owner = qa::claims_sim_owner(scenario);
    let mut was_connected = false;
    let initial = ipc.header();
    let mut last_tick = initial.server_tick;
    let mut last_client = initial.client_heartbeat;
    let mut last_host = follow_ipc.as_ref().map(|f| f.header().game_heartbeat);
    let mut evidence = qa::Evidence::default();
    let drops = || (ipc.game_to_client().dropped(), ipc.client_to_game().dropped());
    let initial_drops = drops();
    let mut healthy_at = 0.0_f32;
    let mut owner_at = 0.0_f32;

    // Place scenarios directly in front of the live player's facing direction if `follow_ipc` is provided,
    // so the stand-in, shared car, and OneSync NPCs stay squarely inside the camera frustum.
    let (mut fwd, mut right) = follow_ipc
        .as_ref()
        .and_then(|f| f.read_local())
        .filter(|l| l.valid != 0 && l.heading.is_finite())
        .map(|l| {
            let (sh, ch) = l.heading.sin_cos();
            ([-sh, ch], [ch, sh])
        })
        .unwrap_or(([0.0, 1.0], [1.0, 0.0]));
    let (init_fwd, init_right) = (fwd, right);
    let at_rel = move |base: [f32; 3], f: f32, r: f32, dz: f32| -> [f32; 3] {
        [
            base[0] + init_fwd[0] * f + init_right[0] * r,
            base[1] + init_fwd[1] * f + init_right[1] * r,
            base[2] + dz,
        ]
    };
    let mut logged_matrix_phase: u8 = 0;

    let start = Instant::now();
    let total = Duration::from_secs(duration_secs);
    let mut veh_registered = false;
    let mut veh_net_id: u32 = 0;
    let mut veh_dmg_sent = false;
    let mut veh_repair_sent = false;
    let mut pop_dmg_sent = false;
    let mut shots: u8 = 0;
    let mut next_shot_t: f32 = 10.5;
    let mut driveby_shots_done: u8 = 0;
    let mut wanted_raised = false;
    let mut wanted_cleared = false;
    let mut guest_dmg_received = 0u32;
    let mut anim_tracker = coop_proto::anim::SenderAnimTracker::new(1);
    let mut anim_seq = 0u32;
    let mut prev_anim_shot = 0u8;
    let mut pop_buf = LocalPopSnapshot::boxed_default();

    eprintln!("[qa-peer] started scenario='{scenario}' origin={origin:.2?} duration={duration_secs}s");

    while start.elapsed() < total {
        let elapsed_ms = start.elapsed().as_millis() as u32;
        let t = start.elapsed().as_secs_f32();

        let h = ipc.header();
        anyhow::ensure!(h.game_pid == std::process::id(), "lost QA IPC ownership");
        anyhow::ensure!(drops() == initial_drops, "IPC queue overflow");
        if want_sim_owner && h.server_connected && !was_connected {
            lease.claim_sim_owner();
        }
        was_connected = h.server_connected;
        if h.server_connected && h.remote_count > 0 && h.server_tick != last_tick && h.client_heartbeat != last_client {
            last_tick = h.server_tick;
            last_client = h.client_heartbeat;
            healthy_at = t;
            evidence.observe(t, h.party_wanted);
        }
        anyhow::ensure!(t - healthy_at < 4.0, "missing live server, client or remote player for 4s");

        // Drain events sent from coop-client (captures assigned shared vehicle net_id and any guest damage).
        while let Some(ev) = unsafe { ipc.client_to_game().pop() } {
            match ev.event_kind() {
                EventKind::VehicleSpawned if veh_registered && ev.u32_b == 77 && ev.u32_a != 0
                    && ev.player_id == h.local_player_id && ev.u64_a == MODEL_SEDAN => {
                    evidence.registered = true;
                    veh_net_id = ev.u32_a;
                    eprintln!("[qa-peer t={t:.1}s] shared vehicle registered as net_id={veh_net_id}");
                }
                EventKind::VehicleDamage => {
                    guest_dmg_received += 1;
                    let (is_pop, nid, eng, body, _, ent, tyres, win, door, _, ep, open, lock) =
                        ev.decode_vehicle_damage();
                    eprintln!(
                        "[qa-peer t={t:.1}s] received VehicleDamage is_pop={is_pop} nid={nid} eng={eng} body={body} ent={ent} tyres={tyres:#x} win={win:#x} door={door:#x} open={open:#x} lock={lock} ep={ep}"
                    );
                }
                _ => {}
            }
        }

        // Keep game heartbeat alive so coop-client treats this peer as a live game instance.
        let hdr = ipc.header_raw();
        hdr.game_heartbeat.fetch_add(1, Ordering::Release);
        hdr.attach_state.store(AttachState::Attached as u8, Ordering::Release);

        let mut local = LocalSnapshot {
            valid: 1,
            role: if scenario == "mirror-host" || scenario == "full-pop" { 1 } else { 2 },
            engine_ok: 1,
            natives_found: 296,
            natives_total: 296,
            time_ms: elapsed_ms.max(1),
            health: 200,
            max_health: 200,
            model_key: MODEL_SECONDARY,
            pos: [origin[0] + 4.5, origin[1] + 2.0, origin[2]],
            ..LocalSnapshot::default()
        };

        match scenario {
            "standin-combat" => {
                // Aim roughly toward a safe sky/side point (never directly through local player).
                let aim_target = at_rel(origin, 22.0, 12.0, 1.4);
                if t < 5.0 {
                    // Phase 1: Walk smoothly in front of the player's camera (arc at 3.5..6.5 m ahead).
                    let ang = t * 1.1;
                    let r = 1.6;
                    local.pos = at_rel(origin, 4.8 + ang.sin() * r, ang.cos() * r, 0.0);
                    let df = ang.cos() * r * 1.1;
                    let dr = -ang.sin() * r * 1.1;
                    local.vel = [fwd[0] * df + right[0] * dr, fwd[1] * df + right[1] * dr, 0.0];
                    local.move_speed = local.vel[0].hypot(local.vel[1]);
                    local.heading = (-local.vel[0]).atan2(local.vel[1]).rem_euclid(std::f32::consts::TAU);
                } else if t < 9.0 {
                    // Phase 2: Crouch & crouch-walk right in front of camera.
                    let u = (t - 5.0) * 0.9;
                    local.flags = pflag::CROUCH;
                    local.pos = at_rel(origin, 4.5, u.sin() * 1.4, 0.0);
                    let dr = u.cos() * 1.26;
                    local.vel = [right[0] * dr, right[1] * dr, 0.0];
                    local.move_speed = local.vel[0].hypot(local.vel[1]);
                    local.heading = (-local.vel[0]).atan2(local.vel[1]).rem_euclid(std::f32::consts::TAU);
                } else if t < 15.0 {
                    // Phase 3: Equip pistol, aim, crouch-while-aiming, fire 3 shots, then trigger reload!
                    local.pos = at_rel(origin, 4.5, 0.0, 0.0);
                    local.weapon_hash = WEAPON_PISTOL;
                    local.aim_at = aim_target;
                    local.heading = (-fwd[0]).atan2(fwd[1]).rem_euclid(std::f32::consts::TAU);
                    if t < 12.6 {
                        local.flags = pflag::AIM | if t >= 10.5 { pflag::CROUCH } else { 0 };
                        if t >= next_shot_t && shots < 3 {
                            shots = shots.wrapping_add(1);
                            next_shot_t = t + 0.65;
                            eprintln!("[qa-peer t={t:.1}s] on-foot shot #{shots}");
                        }
                    } else {
                        // Emit verified reload task 0x154 while holding gun!
                        local.flags = pflag::AIM;
                        local.tasks = TaskSigSlot { len: 1, _pad0: 0, ids: [TASK_RELOAD_ID, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0] };
                    }
                    local.shots = shots;
                } else if t < 30.0 {
                    // Phase 4: Shared vehicle drive + drive-by aim/fire + visual damage + engine off + repair!
                    let drive_t = (t - 15.0).clamp(0.0, 10.0);
                    let lat = (drive_t * 0.45).sin() * 2.5;
                    let v_lat = if t < 25.0 { (drive_t * 0.45).cos() * 1.1 } else { 0.0 };
                    let car_pos = at_rel(origin, 7.0, lat, 0.3);
                    let car_vel = [right[0] * v_lat, right[1] * v_lat, 0.0];
                    let car_h = (-right[0]).atan2(right[1]).rem_euclid(std::f32::consts::TAU);
                    if !veh_registered {
                        veh_registered = true;
                        let _ = unsafe {
                            ipc.game_to_client().push(IpcEvent::vehicle_register(
                                77,
                                MODEL_SEDAN,
                                VehicleKind::Ground as u8,
                                car_pos,
                                car_h,
                            ))
                        };
                        eprintln!("[qa-peer t={t:.1}s] requested shared vehicle registration at {car_pos:.1?}");
                    }
                    local.pos = car_pos;
                    local.vel = car_vel;
                    local.heading = car_h;
                    local.weapon_hash = WEAPON_PISTOL;
                    local.aim_at = aim_target;
                    if veh_net_id != 0 {
                        local.flags = pflag::IN_VEHICLE | if (18.5..24.0).contains(&t) { pflag::AIM } else { 0 };
                        local.vehicle_net_id = veh_net_id;
                        local.seat = DRIVER_SEAT;
                        if t >= 19.5 && driveby_shots_done == 0 {
                            driveby_shots_done = 1;
                            shots = shots.wrapping_add(1);
                            eprintln!("[qa-peer t={t:.1}s] drive-by shot #1");
                        } else if t >= 21.0 && driveby_shots_done == 1 {
                            driveby_shots_done = 2;
                            shots = shots.wrapping_add(1);
                            eprintln!("[qa-peer t={t:.1}s] drive-by shot #2");
                        }
                        local.shots = shots;
                        let engine_on = t < 26.0;
                        local.owned[0] = OwnedVehicle {
                            net_id: veh_net_id,
                            flags: if engine_on { vflag::ENGINE_ON } else { vflag::HANDBRAKE },
                            kind: VehicleKind::Ground as u8,
                            active: 1,
                            time_ms: elapsed_ms.max(1),
                            pos: car_pos,
                            vel: car_vel,
                            rot: [0.0, 0.0, car_h],
                            steer_i8: 0,
                            _pad0: 0,
                            yaw_rate_mrad: 0,
                            _pad1: 0,
                        };
                        if t >= 22.0 && !veh_dmg_sent {
                            veh_dmg_sent = true;
                            let _ = unsafe {
                                ipc.game_to_client().push(IpcEvent::vehicle_damage(
                                    false, veh_net_id, 320, 350, 400, 400, 0x03, 0x41, 0x01, 120, 0, 0, 0,
                                ))
                            };
                            eprintln!("[qa-peer t={t:.1}s] sent VehicleDamage (tyres+win+door+35%hp) for veh #{veh_net_id}");
                        }
                        if t >= 27.5 && !veh_repair_sent {
                            veh_repair_sent = true;
                            let _ = unsafe {
                                ipc.game_to_client().push(IpcEvent::vehicle_damage(
                                    false, veh_net_id, 1000, 1000, 1000, 1000, 0, 0, 0, 0, 1, 0, 1,
                                ))
                            };
                            eprintln!("[qa-peer t={t:.1}s] sent VehicleDamage full repair (ep=1) for veh #{veh_net_id}");
                        }
                    }
                } else {
                    evidence.exited = veh_repair_sent && veh_dmg_sent && shots == 5 && driveby_shots_done == 2;
                    // Phase 5: Exited vehicle -> standing beside car (verifies zero phantom burst on exit!).
                    local.pos = at_rel(origin, 4.5, -1.5, 0.0);
                    local.heading = std::f32::consts::PI;
                    local.weapon_hash = WEAPON_PISTOL;
                    local.shots = shots;
                    if veh_net_id != 0 {
                        let car_h = (-right[0]).atan2(right[1]).rem_euclid(std::f32::consts::TAU);
                        local.owned[0] = OwnedVehicle {
                            net_id: veh_net_id,
                            flags: vflag::HANDBRAKE,
                            kind: VehicleKind::Ground as u8,
                            active: 1,
                            time_ms: elapsed_ms.max(1),
                            pos: at_rel(origin, 7.0, 0.0, 0.3),
                            vel: [0.0; 3],
                            rot: [0.0, 0.0, car_h],
                            steer_i8: 0,
                            _pad0: 0,
                            yaw_rate_mrad: 0,
                            _pad1: 0,
                        };
                    }
                }
            }
            "mirror-host" => {
                // Act as Host Primary #1 right beside the real game (Mirror Secondary #2),
                // streaming OneSync cars, walking sidewalk pedestrians, and an armed patrolling cop!
                local.pos = [origin[0] + 7.5, origin[1] + 2.0, origin[2]];
                local.heading = 1.57;

                let pop = &mut *pop_buf;
                // 2 OneSync street vehicles: #1 moving coupe, #2 parked damaged sedan.
                let car1_x = origin[0] + 6.0 + (t * 0.5).sin() * 8.0;
                let car1_vx = (t * 0.5).cos() * 4.0;
                pop.vehs[0] = PopVehSlot {
                    active: 1,
                    kind: PopVehKind::Ambient as u8,
                    veh_kind: VehicleKind::Ground as u8,
                    steer_i8: 0,
                    net_id: 1,
                    entity_gen: 1,
                    flags: vflag::ENGINE_ON,
                    priority_tier: 0,
                    pop_type: 5,
                    look_hash: 0,
                    model_hash: MODEL_COUPE,
                    pos: [car1_x, origin[1] + 9.0, origin[2] + 0.3],
                    vel: [car1_vx, 0.0, 0.0],
                    rot: [0.0, 0.0, if car1_vx >= 0.0 { 4.71 } else { 1.57 }],
                    age_ms: 0,
                };
                pop.vehs[1] = PopVehSlot {
                    active: 1,
                    kind: PopVehKind::Ambient as u8,
                    veh_kind: VehicleKind::Ground as u8,
                    steer_i8: 0,
                    net_id: 2,
                    entity_gen: 1,
                    flags: vflag::HANDBRAKE,
                    priority_tier: 0,
                    pop_type: 5,
                    look_hash: 0,
                    model_hash: MODEL_SEDAN,
                    pos: [origin[0] + 5.5, origin[1] - 4.0, origin[2] + 0.3],
                    vel: [0.0; 3],
                    rot: [0.0, 0.0, 0.0],
                    age_ms: 0,
                };
                pop.veh_count = 2;

                if t >= 3.5 && !pop_dmg_sent {
                    pop_dmg_sent = true;
                    let _ = unsafe {
                        // Damaged (smoke, burst tyres, smashed windows, broken door) without igniting fuel tank.
                        ipc.game_to_client().push(IpcEvent::vehicle_damage(
                            true, 2, 520, 450, 800, 550, 0x03, 0x41, 0x01, 110, 0, 0, 0,
                        ))
                    };
                    eprintln!("[qa-peer t={t:.1}s] sent OneSync Pop VehicleDamage for pop veh #2");
                }

                // 3 walking sidewalk pedestrians (ids 101..=103).
                for (i, &model_hash) in PED_MODELS.iter().enumerate().take(3) {
                    let phase = t * 0.7 + (i as f32) * 1.4;
                    let px = origin[0] + 3.5 + (i as f32) * 2.2 + phase.sin() * 2.5;
                    let vx = phase.cos() * 1.75;
                    pop.peds[i] = PopPedSlot {
                        active: 1,
                        kind: PopPedKind::Ambient as u8,
                        seat: 0,
                        priority_tier: 0,
                        net_id: (101 + i) as u16,
                        entity_gen: 1,
                        flags: 0,
                        health: 200,
                        veh_net_id: 0,
                        weapon: 0,
                        variation_hash: 0,
                        model_hash,
                        pos: [px, origin[1] + 4.5 + (i as f32) * 1.2, origin[2]],
                        vel: [vx, 0.0, 0.0],
                        heading: if vx >= 0.0 { 4.71 } else { 1.57 },
                        age_ms: 0,
                    };
                }

                // 1 armed Police Officer (id 104):
                // 0..14s: 0-star peaceful patrol (MUST NOT shoot 0-star Mirror player!)
                // 14..23s: wanted=2 + COMBAT flag ON (engages Mirror player)
                // 23..end: wanted=0 + COMBAT flag OFF (stands down cleanly!)
                let cop_hostile = (14.0..23.0).contains(&t);
                if t >= 14.0 && !wanted_raised {
                    wanted_raised = true;
                    eprintln!("[qa-peer t={t:.1}s] raising party wanted -> 2 (cop hostile)");
                }
                if t >= 23.0 && !wanted_cleared {
                    wanted_cleared = true;
                    ipc.submit_sandbox_cmd(sandbox::CMD_HEAL_CLEAR_WANTED, 0);
                    eprintln!("[qa-peer t={t:.1}s] clearing party wanted -> 0 (cop calm, explicit party clear)");
                }
                let party_epoch = ipc.read_client().map_or(1, |c| c.party.wanted_epoch.max(1));
                local.wanted_level = if cop_hostile { 2 } else { 0 };
                local.wanted_epoch = party_epoch;
                pop.peds[3] = PopPedSlot {
                    active: 1,
                    kind: PopPedKind::Police as u8,
                    seat: 0,
                    priority_tier: 0,
                    net_id: 104,
                    entity_gen: 1,
                    flags: if cop_hostile { pop_pflag::COMBAT } else { 0 },
                    health: 200,
                    veh_net_id: 0,
                    weapon: WEAPON_PISTOL,
                    variation_hash: 0,
                    model_hash: PED_MODELS[3],
                    pos: [origin[0] + 6.5, origin[1] + 0.5, origin[2]],
                    vel: [0.0; 3],
                    heading: 1.57,
                    age_ms: 0,
                };
                pop.ped_count = 4;
                ipc.write_pop_local(pop);
            }
            "full-pop" => {
                // Beta.3 Full-Population synthetic QA host: emits 64 peds + 36 vehicles (exceeding
                // legacy Heavy 36/20 caps!), police cruisers, seated drivers, mid-run births & despawns.
                local.pos = [origin[0] + 5.0, origin[1] + 2.0, origin[2]];
                local.heading = 0.0;
                let pop = &mut *pop_buf;
                let mut v_idx = 0usize;
                let veh_target = if t < 6.0 { 32 } else if t < 12.0 { 36 } else { 30 };
                for i in 0..veh_target {
                    let is_police = i < 4;
                    let ang = t * 0.4 + (i as f32) * 0.25;
                    let radius = 12.0 + (i as f32) * 2.8;
                    let vx = if i < 16 { -ang.sin() * 6.0 } else { 0.0 };
                    let vy = if i < 16 { ang.cos() * 6.0 } else { 0.0 };
                    pop.vehs[v_idx] = PopVehSlot {
                        active: 1,
                        kind: if is_police { PopVehKind::Police as u8 } else { PopVehKind::Ambient as u8 },
                        veh_kind: VehicleKind::Ground as u8,
                        steer_i8: 0,
                        net_id: (1 + i) as u16,
                        entity_gen: 1,
                        flags: vflag::ENGINE_ON | vflag::ON_WHEELS | if is_police { vflag::POLICE_UNIT | vflag::SIRENS } else { 0 },
                        priority_tier: 0,
                        pop_type: 5,
                        look_hash: 0,
                        model_hash: if i % 2 == 0 { MODEL_COUPE } else { MODEL_SEDAN },
                        pos: [origin[0] + ang.cos() * radius, origin[1] + ang.sin() * radius, origin[2] + 0.3],
                        vel: [vx, vy, 0.0],
                        rot: [0.0, 0.0, ang.rem_euclid(std::f32::consts::TAU)],
                        age_ms: 0,
                    };
                    v_idx += 1;
                }
                for slot in pop.vehs[v_idx..40].iter_mut() {
                    *slot = PopVehSlot::default();
                }
                pop.veh_count = v_idx as u16;

                let mut p_idx = 0usize;
                let ped_target = if t < 6.0 { 56 } else if t < 12.0 { 64 } else { 52 };
                for i in 0..ped_target {
                    let is_police = i < 6;
                    let seated = i < 16 && i < veh_target;
                    let px = origin[0] + 6.0 + (i % 16) as f32 * 5.0;
                    let py = origin[1] + 4.0 + (i / 16) as f32 * 8.0 + (t * 0.5 + i as f32).sin() * 2.0;
                    pop.peds[p_idx] = PopPedSlot {
                        active: 1,
                        kind: if is_police { PopPedKind::Police as u8 } else { PopPedKind::Ambient as u8 },
                        seat: if seated { DRIVER_SEAT } else { 0 },
                        priority_tier: 0,
                        net_id: (101 + i) as u16,
                        entity_gen: 1,
                        flags: if seated { pop_pflag::IN_VEH } else { 0 },
                        health: 200,
                        veh_net_id: if seated { (1 + i) as u32 } else { 0 },
                        weapon: if is_police { WEAPON_PISTOL } else { 0 },
                        variation_hash: 0,
                        model_hash: PED_MODELS[i % PED_MODELS.len()],
                        pos: [px, py, origin[2]],
                        vel: [if seated { 0.0 } else { 1.2 }, 0.0, 0.0],
                        heading: 0.0,
                        age_ms: 0,
                    };
                    p_idx += 1;
                }
                for slot in pop.peds[p_idx..72].iter_mut() {
                    *slot = PopPedSlot::default();
                }
                pop.ped_count = p_idx as u16;
                pop.telemetry.peds_detected = p_idx as u16;
                pop.telemetry.peds_eligible = p_idx as u16;
                pop.telemetry.vehs_detected = v_idx as u16;
                pop.telemetry.vehs_eligible = v_idx as u16;
                pop.telemetry.police_detected = 10;
                pop.telemetry.police_synced = 10;
                if p_idx >= 64 && v_idx >= 36 {
                    evidence.full_pop_peak = true;
                }
                ipc.write_pop_local(pop);
            }
            "follow-owner" => {
                // Continuously follow the live Host player read from `follow_ipc` at +12 m.
                let host = follow_ipc.as_ref().context("missing owner IPC")?;
                let beat = host.header().game_heartbeat;
                if Some(beat) != last_host && let Some(l) = host.read_local()
                    && l.valid != 0 && l.pos.iter().all(|v| v.is_finite()) && l.pos[0].abs() + l.pos[1].abs() > 1.0 {
                    last_host = Some(beat);
                    evidence.followed = true;
                    owner_at = t;
                    origin = l.pos;
                }
                anyhow::ensure!(t - owner_at < 4.0, "owner stopped publishing valid positions");
                local.pos = [origin[0] + 12.0, origin[1] + 4.0, origin[2]];
            }
            "movement-matrix" => {
                // When `--follow-ipc` is provided, fail closed if the host IPC never publishes
                // live advancing positions within 4 s; anchor on the first valid sample and
                // re-anchor only when the live host relocates > 12 m away.
                if let Some(host) = follow_ipc.as_ref() {
                    let beat = host.header().game_heartbeat;
                    if Some(beat) != last_host
                        && let Some(l) = host.read_local()
                        && l.valid != 0
                        && l.pos.iter().all(|v| v.is_finite())
                        && l.pos[0].abs() + l.pos[1].abs() > 1.0
                    {
                        last_host = Some(beat);
                        qa::update_matrix_follow_anchor(
                            evidence.followed,
                            &mut origin,
                            &mut fwd,
                            &mut right,
                            l.pos,
                            l.heading,
                        );
                        evidence.followed = true;
                        owner_at = t;
                    }
                    anyhow::ensure!(t - owner_at < 4.0, "owner stopped publishing valid positions");
                }

                let sample = qa::movement_matrix_sample(t, origin, fwd, right, veh_net_id);
                if sample.phase_bit != 0 && logged_matrix_phase != sample.phase_bit {
                    logged_matrix_phase = sample.phase_bit;
                    let label = match sample.phase_bit {
                        qa::matrix_phase::SPRINT => "1/7 straight 5s sprint (5.6m/s)",
                        qa::matrix_phase::COAST_AND_PAUSE => "2/7 real PlayerState drop (COAST_MS expiry), pause/resume & 90deg turn",
                        qa::matrix_phase::SLOW_AND_TURN => "3/7 slow 0.45m/s walk, brisk run & sharp 180deg reversal",
                        qa::matrix_phase::CROUCH => "4/7 standstill -> fast <280ms crouch tap -> standing crouch ON/OFF -> crouch-walk",
                        qa::matrix_phase::JUMP => "5/7 standing jump -> land -> running jump",
                        qa::matrix_phase::SCENARIO => "6/7 4.2m ScenarioStep::Approach cancel -> smoking hold -> normal exit",
                        qa::matrix_phase::VEHICLE_EXIT => "7/7 unarmed parked sedan -> 450ms door settle -> post-exit grace walk",
                        _ => "transition",
                    };
                    eprintln!("[qa-peer t={t:.1}s] movement-matrix phase {label}");
                }
                evidence.matrix_phases |= sample.phase_bit;

                if sample.want_vehicle_register && !veh_registered {
                    veh_registered = true;
                    let _ = unsafe {
                        ipc.game_to_client().push(IpcEvent::vehicle_register(
                            77,
                            MODEL_SEDAN,
                            VehicleKind::Ground as u8,
                            sample.car_pos,
                            sample.car_heading,
                        ))
                    };
                    eprintln!(
                        "[qa-peer t={t:.1}s] requested parked shared sedan registration at {:.1?}",
                        sample.car_pos
                    );
                }

                local.valid = if sample.drop_player_state { 0 } else { 1 };
                local.pos = sample.pos;
                local.vel = sample.vel;
                local.move_speed = sample.move_speed;
                local.heading = sample.heading;
                local.flags = sample.flags;
                local.scenario_hash = sample.scenario_hash;
                if veh_net_id != 0 {
                    if sample.in_vehicle {
                        local.vehicle_net_id = veh_net_id;
                        local.seat = DRIVER_SEAT;
                    }
                    local.owned[0] = OwnedVehicle {
                        net_id: veh_net_id,
                        flags: vflag::HANDBRAKE,
                        kind: VehicleKind::Ground as u8,
                        active: 1,
                        time_ms: elapsed_ms.max(1),
                        pos: sample.car_pos,
                        vel: [0.0; 3],
                        rot: [0.0, 0.0, sample.car_heading],
                        steer_i8: 0,
                        _pad0: 0,
                        yaw_rate_mrad: 0,
                        _pad1: 0,
                    };
                    if sample.vehicle_exited {
                        evidence.exited = true;
                    }
                }
            }
            "anim-matrix" => {
                if let Some(host) = follow_ipc.as_ref() {
                    let beat = host.header().game_heartbeat;
                    if Some(beat) != last_host
                        && let Some(l) = host.read_local()
                        && l.valid != 0
                        && l.pos.iter().all(|v| v.is_finite())
                        && l.pos[0].abs() + l.pos[1].abs() > 1.0
                    {
                        last_host = Some(beat);
                        qa::update_matrix_follow_anchor(
                            evidence.followed,
                            &mut origin,
                            &mut fwd,
                            &mut right,
                            l.pos,
                            l.heading,
                        );
                        evidence.followed = true;
                        owner_at = t;
                    }
                    anyhow::ensure!(t - owner_at < 4.0, "owner stopped publishing valid positions");
                }

                let sample = qa::anim_matrix_sample(t, origin, fwd, right, veh_net_id);
                if sample.phase_bit != 0 && logged_matrix_phase != sample.phase_bit {
                    logged_matrix_phase = sample.phase_bit;
                    let label = match sample.phase_bit {
                        qa::anim_phase::BRIEF_JUMP_REENTRY => "1/6 sprint + two brief 150ms jumps (re-entry)",
                        qa::anim_phase::MULTI_LAYER_COMBAT => "2/6 crouch-walk + aim + shots + reload task 0x154 (3 concurrent layers)",
                        qa::anim_phase::MELEE_REENTRY => "3/6 back-to-back unarmed melee re-entry + clean idle exit",
                        qa::anim_phase::SCENARIO_CANCEL => "4/6 smoking scenario -> abrupt cancel into aim",
                        qa::anim_phase::PAUSE_RESUME => "5/6 pause/resume hold with sustained crouch",
                        qa::anim_phase::VEHICLE_DRIVEBY_EXIT => "6/6 shared sedan + drive-by aim/fire + calm door exit",
                        _ => "transition",
                    };
                    eprintln!("[qa-peer t={t:.1}s] anim-matrix phase {label}");
                }
                evidence.anim_phases |= sample.phase_bit;

                if sample.want_vehicle_register && !veh_registered {
                    veh_registered = true;
                    let _ = unsafe {
                        ipc.game_to_client().push(IpcEvent::vehicle_register(
                            77,
                            MODEL_SEDAN,
                            VehicleKind::Ground as u8,
                            sample.car_pos,
                            sample.car_heading,
                        ))
                    };
                }

                local.pos = sample.pos;
                local.vel = sample.vel;
                local.move_speed = sample.move_speed;
                local.heading = sample.heading;
                local.flags = sample.flags;
                local.weapon_hash = sample.weapon_hash;
                local.aim_at = sample.aim_at;
                local.scenario_hash = sample.scenario_hash;
                local.shots = sample.shot_index;
                let mut tslot = TaskSigSlot { len: sample.task_len, ..TaskSigSlot::default() };
                for (dst, &src) in tslot.ids.iter_mut().zip(sample.tasks.iter()).take(usize::from(sample.task_len)) {
                    *dst = src;
                }
                local.tasks = tslot;

                // Option B (IPC v26 / Wire v27): drive real SenderAnimTracker into LocalAnimSlot
                // using only verified build 1.0.2.1 actions & hashes (zero fabricated clips).
                let fired_now = sample.shot_index != prev_anim_shot;
                prev_anim_shot = sample.shot_index;
                let has_reload_task = sample.tasks[..usize::from(sample.task_len)]
                    .contains(&coop_proto::anim::TASK_RELOAD_ID);
                let obs = coop_proto::anim::LocalAnimObservation {
                    base_kind: if sample.in_vehicle {
                        coop_proto::anim::ActionKind::VehicleSeat
                    } else if sample.move_speed >= coop_proto::anim::BETA1_MOVE_SPEED_EPS {
                        coop_proto::anim::ActionKind::Move
                    } else {
                        coop_proto::anim::ActionKind::None
                    },
                    stance_kind: if sample.flags & pflag::CROUCH != 0 {
                        coop_proto::anim::ActionKind::Crouch
                    } else {
                        coop_proto::anim::ActionKind::None
                    },
                    stance_hash: 0,
                    upper_kind: if has_reload_task {
                        coop_proto::anim::ActionKind::Reload
                    } else if fired_now {
                        coop_proto::anim::ActionKind::FireBurst
                    } else if sample.flags & pflag::AIM != 0 {
                        coop_proto::anim::ActionKind::Aim
                    } else {
                        coop_proto::anim::ActionKind::None
                    },
                    upper_hash: sample.weapon_hash,
                    full_kind: if sample.flags & pflag::JUMPING != 0 {
                        coop_proto::anim::ActionKind::Jump
                    } else if sample.flags & pflag::MELEE != 0 {
                        coop_proto::anim::ActionKind::MeleeSwing
                    } else if sample.flags & pflag::SCENARIO != 0 {
                        coop_proto::anim::ActionKind::Scenario
                    } else {
                        coop_proto::anim::ActionKind::None
                    },
                    full_hash: if sample.flags & (pflag::MELEE | pflag::SCENARIO) != 0 {
                        sample.scenario_hash
                    } else {
                        0
                    },
                    paused: sample.flags & pflag::PAUSED != 0,
                    beta1_derived: false,
                    ..coop_proto::anim::LocalAnimObservation::default()
                };
                let anim_snap = anim_tracker.step(u64::from(elapsed_ms), &obs);
                let wire_anim = coop_proto::anim::AnimWireSnapshot::from_snapshot(&anim_snap);
                anim_seq = anim_seq.wrapping_add(1).max(1);
                let local_anim = coop_client::client::wire_anim_to_local_slot(local.time_ms, anim_seq, &wire_anim);
                ipc.write_local_anim(&local_anim);
                if veh_net_id != 0 {
                    if sample.in_vehicle {
                        local.vehicle_net_id = veh_net_id;
                        local.seat = DRIVER_SEAT;
                    }
                    local.owned[0] = OwnedVehicle {
                        net_id: veh_net_id,
                        flags: vflag::HANDBRAKE,
                        kind: VehicleKind::Ground as u8,
                        active: 1,
                        time_ms: elapsed_ms.max(1),
                        pos: sample.car_pos,
                        vel: [0.0; 3],
                        rot: [0.0, 0.0, sample.car_heading],
                        steer_i8: 0,
                        _pad0: 0,
                        yaw_rate_mrad: 0,
                        _pad1: 0,
                    };
                    if sample.vehicle_exited {
                        evidence.exited = true;
                    }
                }
            }
            other => bail!(
                "unknown qa-peer scenario '{other}' (expected standin-combat, mirror-host, full-pop, follow-owner, movement-matrix, or anim-matrix)"
            ),
        }

        ipc.write_local(&local);
        std::thread::sleep(Duration::from_millis(33));
    }

    if scenario == "mirror-host" && wanted_raised && !wanted_cleared {
        ipc.submit_sandbox_cmd(sandbox::CMD_HEAL_CLEAR_WANTED, 0);
        std::thread::sleep(Duration::from_millis(60));
    }

    let end = ipc.header();
    anyhow::ensure!(end.server_connected && end.remote_count > 0 && start.elapsed().as_secs_f32() - healthy_at < 2.0,
        "peer disconnected or stale at completion");
    anyhow::ensure!(drops() == initial_drops && ipc.game_to_client().is_empty(), "lost or pending IPC events");
    evidence.verify(scenario, follow_ipc.is_some())?;
    eprintln!("[qa-peer] completed scenario='{scenario}' (guest_dmg_received={guest_dmg_received})");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "larp-coop-bridge-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn bridge_wardrobe_status_and_mailbox_dispatch_fail_closed() {
        let dir = temp_dir("wardrobe");
        let ipc_path = dir.join("test.ipc");
        let wb_path = coop_ipc::wardrobe_path(&ipc_path);

        // Missing file -> exists=false, auto_restore=false, entries=0.
        assert_eq!(
            read_wardrobe_status(&ipc_path).expect("missing status"),
            WardrobeFileStatus { exists: false, valid_header: false, auto_restore: false, entries: 0 }
        );

        // Corrupt header -> valid_header=false, entries=0 (fail closed).
        std::fs::write(&wb_path, "# wrong header\nauto_restore=1\nentry foo\n").expect("write corrupt");
        assert_eq!(
            read_wardrobe_status(&ipc_path).expect("corrupt status"),
            WardrobeFileStatus { exists: true, valid_header: false, auto_restore: false, entries: 0 }
        );

        // Valid v1 file -> exact counts.
        std::fs::write(
            &wb_path,
            "# larp-coop wardrobe v1\nauto_restore=1\nentry default primary 0x1 0x2 0x3:0x0\nentry default secondary 0x4 0x5 0x6:0x0\n",
        )
        .expect("write valid");
        assert_eq!(
            read_wardrobe_status(&ipc_path).expect("valid status"),
            WardrobeFileStatus { exists: true, valid_header: true, auto_restore: true, entries: 2 }
        );

        // IPC mailbox dispatch for all supported actions and rejection of unknown actions.
        let ipc = Ipc::open(&ipc_path).expect("create IPC");
        let stop = AtomicBool::new(false);
        let mut seq = 0u32;
        for (act, expected_arg) in [
            ("save", sandbox::WARDROBE_SAVE),
            ("restore", sandbox::WARDROBE_RESTORE),
            ("clear", sandbox::WARDROBE_CLEAR),
            ("auto-on", sandbox::WARDROBE_AUTO_ON),
            ("auto-off", sandbox::WARDROBE_AUTO_OFF),
        ] {
            run(&ipc_path, BridgeAction::Wardrobe { action: act.to_owned() }, &stop).expect("dispatch wardrobe");
            let (next_seq, cmd, arg) = ipc.poll_sandbox_cmd(seq).expect("polled wardrobe cmd");
            assert_eq!((cmd, arg), (sandbox::CMD_WARDROBE, expected_arg));
            seq = next_seq;
        }
        assert!(run(&ipc_path, BridgeAction::Wardrobe { action: "buy-free".to_owned() }, &stop).is_err());
        assert_eq!(ipc.poll_sandbox_cmd(seq), None);

        drop(ipc);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
