//! The Win32 side: `DllMain`, VEH crash logger initialization, worker thread,
//! title image search, script-thread ride, and v27 IPC publishing.

#[macro_use]
pub mod log;
pub mod fight;
pub mod game;
pub mod hud;
pub mod mem;
pub mod ride;
pub mod rt;
pub mod vehicles;
pub mod world;
#[cfg(test)]
mod tests;

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use coop_ipc::{AttachState, Ipc, LocalSnapshot, POOL_PCT_UNKNOWN, put_str};
use windows_sys::Win32::Foundation::HINSTANCE;
use windows_sys::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, GetModuleFileNameW};
use windows_sys::Win32::System::SystemServices::DLL_PROCESS_ATTACH;

use crate::{crash, env, title};

static MODULE: AtomicUsize = AtomicUsize::new(0);
static STARTED: OnceLock<Instant> = OnceLock::new();
/// The shared file, once mapped.
pub static IPC: OnceLock<Ipc> = OnceLock::new();
/// Current DLL attach state (mirrored to IPC header).
static ATTACH: AtomicU8 = AtomicU8::new(AttachState::None as u8);
/// Monotonic game-side heartbeat counter.
static HEARTBEAT: AtomicU64 = AtomicU64::new(0);
/// Latest local snapshot; published whole under this lock.
static STATUS: Mutex<Option<LocalSnapshot>> = Mutex::new(None);
/// When the script thread last read the player (ms of [`clock_ms`]).
pub static SAMPLED_MS: AtomicU64 = AtomicU64::new(0);
/// Live pool fill & Phase 4 telemetry atomics (255 = unknown).
static PED_POOL_PCT: AtomicU8 = AtomicU8::new(POOL_PCT_UNKNOWN);
static VEH_POOL_PCT: AtomicU8 = AtomicU8::new(POOL_PCT_UNKNOWN);
static ALLOC_FRAG_PCT: AtomicU8 = AtomicU8::new(POOL_PCT_UNKNOWN);
static ALLOC_LIST_OK: AtomicU8 = AtomicU8::new(1);
static WORLD_POP_PEDS_LIVE: AtomicU16 = AtomicU16::new(0);
static WORLD_POP_VEHS_LIVE: AtomicU16 = AtomicU16::new(0);
static WORLD_POP_PEDS_PENDING: AtomicU16 = AtomicU16::new(0);
static WORLD_POP_VEHS_PENDING: AtomicU16 = AtomicU16::new(0);
static SCRIPT_VEH_USED: AtomicU16 = AtomicU16::new(0);
static SCRIPT_VEH_CAP: AtomicU16 = AtomicU16::new(0);
static PENDING_VEH_USED: AtomicU16 = AtomicU16::new(0);
static PENDING_VEH_CAP: AtomicU16 = AtomicU16::new(0);
static POP_POOL_HITS: AtomicU16 = AtomicU16::new(0);

/// Ms since the DLL started.
pub fn clock_ms() -> f64 {
    STARTED.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

/// Records latest live pool occupancy percentages to be published to IPC header.
pub fn set_pool_pcts(ped_pct: u8, veh_pct: u8) {
    PED_POOL_PCT.store(ped_pct, Ordering::Relaxed);
    VEH_POOL_PCT.store(veh_pct, Ordering::Relaxed);
}

/// Records latest streaming allocator fragmentation & DLL-owned v27 world population telemetry.
/// (`world_pop_*_registered`, `world_pop_overflow_*`, and `pop_epoch` are owned solely by `coop-client`
/// so no dual-writer races can overwrite live census counts while the game is paused or transitioning.)
pub fn set_phase4_telemetry(alloc_frag_pct: u8, alloc_list_ok: bool, tel: &world::WorldTelemetry) {
    ALLOC_FRAG_PCT.store(alloc_frag_pct, Ordering::Relaxed);
    ALLOC_LIST_OK.store(u8::from(alloc_list_ok), Ordering::Relaxed);
    WORLD_POP_PEDS_LIVE.store(tel.peds_live, Ordering::Relaxed);
    WORLD_POP_VEHS_LIVE.store(tel.vehs_live, Ordering::Relaxed);
    WORLD_POP_PEDS_PENDING.store(tel.peds_pending, Ordering::Relaxed);
    WORLD_POP_VEHS_PENDING.store(tel.vehs_pending, Ordering::Relaxed);
    SCRIPT_VEH_USED.store(tel.script_veh_used, Ordering::Relaxed);
    SCRIPT_VEH_CAP.store(tel.script_veh_cap, Ordering::Relaxed);
    PENDING_VEH_USED.store(tel.pending_veh_used, Ordering::Relaxed);
    PENDING_VEH_CAP.store(tel.pending_veh_cap, Ordering::Relaxed);
    POP_POOL_HITS.store(tel.pool_hits, Ordering::Relaxed);
}

/// The entry point: keeps the handle, turns off thread notifications,
/// starts the worker. Nothing else under the loader lock.
#[unsafe(no_mangle)]
#[allow(non_snake_case)]
pub extern "system" fn DllMain(module: HINSTANCE, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == DLL_PROCESS_ATTACH {
        MODULE.store(module as usize, Ordering::Relaxed);
        // SAFETY: our own module handle.
        unsafe { DisableThreadLibraryCalls(module) };
        // The thread starts running only after the loader lock is released.
        let _ = std::thread::Builder::new().name("larp-coop-worker".into()).spawn(worker);
    }
    1
}

/// The folder this DLL was loaded from.
fn dll_dir() -> Option<PathBuf> {
    let mut buf = vec![0u16; 1024];
    // SAFETY: our own module handle and a buffer of the size given.
    let n = unsafe { GetModuleFileNameW(MODULE.load(Ordering::Relaxed) as HINSTANCE, buf.as_mut_ptr(), buf.len() as u32) };
    if n == 0 {
        return None;
    }
    let path = PathBuf::from(String::from_utf16_lossy(&buf[..n as usize]));
    path.parent().map(PathBuf::from)
}

fn env_ms(primary: &str, alt: &str, default: u64) -> u64 {
    env::var_any(primary, alt)
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

/// Changes the local snapshot (blocking) and publishes it + header atomics.
pub fn publish(edit: impl FnOnce(&mut LocalSnapshot)) {
    let mut guard = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    publish_locked(&mut guard, edit);
}

/// As [`publish`], but never waits (the script thread): `false` if busy.
pub fn try_publish(edit: impl FnOnce(&mut LocalSnapshot)) -> bool {
    match STATUS.try_lock() {
        Ok(mut guard) => {
            publish_locked(&mut guard, edit);
            true
        }
        Err(_) => false,
    }
}

fn publish_locked(slot: &mut Option<LocalSnapshot>, edit: impl FnOnce(&mut LocalSnapshot)) {
    let s = slot.get_or_insert_with(LocalSnapshot::default);
    edit(s);
    let hb = HEARTBEAT.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    if let Some(ipc) = IPC.get() {
        ipc.write_local(s);
        let hdr = ipc.header_raw();
        hdr.game_pid.store(std::process::id(), Ordering::Relaxed);
        hdr.attach_state.store(ATTACH.load(Ordering::Acquire), Ordering::Release);
        hdr.ped_pool_pct.store(PED_POOL_PCT.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.veh_pool_pct.store(VEH_POOL_PCT.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.alloc_frag_pct.store(ALLOC_FRAG_PCT.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.alloc_list_ok.store(ALLOC_LIST_OK.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.world_pop_peds_live.store(WORLD_POP_PEDS_LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.world_pop_vehs_live.store(WORLD_POP_VEHS_LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.world_pop_peds_pending.store(WORLD_POP_PEDS_PENDING.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.world_pop_vehs_pending.store(WORLD_POP_VEHS_PENDING.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.script_veh_used.store(SCRIPT_VEH_USED.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.script_veh_cap.store(SCRIPT_VEH_CAP.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.pending_veh_used.store(PENDING_VEH_USED.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.pending_veh_cap.store(PENDING_VEH_CAP.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.pop_pool_hits.store(POP_POOL_HITS.load(Ordering::Relaxed), Ordering::Relaxed);
        hdr.veh_guard_armed.store(u8::from(crash::is_armed()), Ordering::Release);
        hdr.game_heartbeat.store(hb, Ordering::Release);
    }
}

pub fn set_state(state: AttachState, error: &str) {
    ATTACH.store(state as u8, Ordering::Release);
    publish(|s| {
        put_str(&mut s.last_error, error);
    });
}

fn worker() {
    if std::panic::catch_unwind(worker_main).is_err() {
        log!("worker: stopped after an error of its own; the game goes on without larp-coop");
        set_state(AttachState::Stopped, "worker panicked");
    }
}

/// Ordered candidate IPC paths:
/// 1. Explicit env var (`COOP_IPC_PATH` / `LARP_COOP_IPC`) if set.
/// 2. Co-located `<dll_dir>/larp-coop-v2.ipc` (next to `larp_coop.dll`, always
///    writable inside `larp.exe` on Windows without needing env vars).
/// 3. Platform fallback (`%TEMP%\larp-coop-v2.ipc` or `Z:\tmp\larp-coop-v2.ipc`).
fn ipc_candidate_paths() -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(3);
    if let Some(explicit) = coop_ipc::explicit_env_path() {
        out.push(explicit);
    }
    if let Some( beside_dll ) = dll_dir().map(|d| d.join(coop_ipc::FILE_NAME))
        && !out.contains(&beside_dll)
    {
        out.push(beside_dll);
    }
    let fallback = coop_ipc::default_path();
    if !out.contains(&fallback) {
        out.push(fallback);
    }
    out
}

fn try_open_ipc() {
    static LAST_ERR_LOG_MS: AtomicU64 = AtomicU64::new(0);

    if IPC.get().is_some() {
        return;
    }
    let candidates = ipc_candidate_paths();

    // Pass 1: attach immediately to an already-existing IPC file that has a live
    // or previously-started `coop-client` (`client_heartbeat > 0` or `client_pid > 0`).
    for path in &candidates {
        if let Ok(ipc) = Ipc::open_existing(path) {
            let h = ipc.header();
            if h.client_heartbeat > 0 || h.client_pid > 0 {
                log!("shared file {} mapped ({:?}, live client pid {})", path.display(), ipc.opened(), h.client_pid);
                let _ = IPC.set(ipc);
                return;
            }
        }
    }

    // Pass 2: create or open the highest-priority writable candidate (co-located
    // `<dll_dir>/larp-coop-v2.ipc` by default, or explicit env path if set).
    let mut first_err: Option<(PathBuf, std::io::Error)> = None;
    for path in candidates {
        match Ipc::open(&path) {
            Ok(ipc) => {
                log!("shared file {} mapped ({:?})", path.display(), ipc.opened());
                let _ = IPC.set(ipc);
                return;
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some((path, e));
                }
            }
        }
    }

    if let Some((path, e)) = first_err {
        let now = clock_ms() as u64;
        let prev = LAST_ERR_LOG_MS.load(Ordering::Relaxed);
        if prev == 0 || now.saturating_sub(prev) >= 30_000 {
            LAST_ERR_LOG_MS.store(now.max(1), Ordering::Relaxed);
            log!("shared file {} not mapped yet: {e}", path.display());
        }
    }
}

/// Returns `true` only when the opt-in automated QA environment variable
/// `LARP_COOP_QA_AUTOBOOT=1` is explicitly set (never active for normal play).
pub(crate) fn qa_autoboot_enabled() -> bool {
    std::env::var("LARP_COOP_QA_AUTOBOOT").is_ok_and(|v| v.trim() == "1")
}

/// Synthesizes a Win32 virtual-key press (`keybd_event` down -> `hold_ms` -> up)
/// for unattended QA automation. Resolves `user32.dll` dynamically so there is no
/// link-time `user32.lib` dependency. Strictly gated by [`qa_autoboot_enabled`].
pub(crate) fn qa_hold_vk(vk: u8, hold_ms: u64) {
    if !qa_autoboot_enabled() || vk == 0 {
        return;
    }
    let hold_ms = hold_ms.clamp(50, 8_000);
    type KeybdEventFn = unsafe extern "system" fn(u8, u8, u32, usize);
    type MapVirtualKeyAFn = unsafe extern "system" fn(u32, u32) -> u32;
    const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
    const KEYEVENTF_KEYUP: u32 = 0x0002;
    unsafe {
        let h = windows_sys::Win32::System::LibraryLoader::GetModuleHandleA(
            c"user32.dll".as_ptr().cast(),
        );
        if h.is_null() {
            return;
        }
        let Some(p_kb) = windows_sys::Win32::System::LibraryLoader::GetProcAddress(
            h,
            c"keybd_event".as_ptr().cast(),
        ) else {
            return;
        };
        let keybd_event: KeybdEventFn = std::mem::transmute(p_kb);
        let scan = windows_sys::Win32::System::LibraryLoader::GetProcAddress(
            h,
            c"MapVirtualKeyA".as_ptr().cast(),
        )
        .map(|p| {
            let map_vk: MapVirtualKeyAFn = std::mem::transmute(p);
            map_vk(u32::from(vk), 0) as u8
        })
        .unwrap_or(0);
        let ext = if matches!(vk, 0x25..=0x28 | 0x2D | 0x2E | 0x21..=0x24) {
            KEYEVENTF_EXTENDEDKEY
        } else {
            0
        };
        keybd_event(vk, scan, ext, 0);
        std::thread::sleep(Duration::from_millis(hold_ms));
        keybd_event(vk, scan, ext | KEYEVENTF_KEYUP, 0);
    }
}

pub(crate) fn qa_tap_vk(vk: u8) {
    qa_hold_vk(vk, 120);
}

/// Waits `ms`, publishing a heartbeat every 500 ms (and mapping the shared
/// file if it was not yet).
fn idle(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        try_open_ipc();
        let sampled = SAMPLED_MS.load(Ordering::Relaxed) as f64;
        let riding = !ride::stopped();
        let attach = AttachState::from_u8(ATTACH.load(Ordering::Acquire));
        let now = clock_ms();
        let mut anim_sync: Option<(bool, bool)> = None;
        publish(|s| {
            crate::pause::idle_publish(s, attach, now, sampled, riding);
            anim_sync = Some((s.valid != 0, s.flags & coop_proto::pflag::PAUSED != 0));
        });
        if let (Some((valid, paused)), Some(ipc)) = (anim_sync, IPC.get()) {
            if !valid {
                ipc.write_local_anim(&coop_ipc::LocalAnimSlot::default());
            } else if paused
                && let Some(mut anim) = ipc.read_local_anim()
                && anim.valid != 0
                && anim.snap_flags & coop_proto::anim::snap_flag::PAUSED == 0
            {
                anim.snap_flags |= coop_proto::anim::snap_flag::PAUSED;
                anim.edge_len = 0;
                anim.edges = [coop_ipc::AnimActionSlot::default(); coop_ipc::MAX_ANIM_EDGES];
                anim.seq = anim.seq.wrapping_add(1).max(1);
                ipc.write_local_anim(&anim);
            }
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(Duration::from_millis(500)));
    }
}

fn worker_main() {
    clock_ms();
    let log_path = env::var_os_any(env::LOG, env::LOG_ALT)
        .map(PathBuf::from)
        .or_else(|| dll_dir().map(|d| d.join("larp-coop.log")))
        .unwrap_or_else(|| PathBuf::from("larp-coop.log"));
    log::init(&log_path);

    let dll_base = MODULE.load(Ordering::Relaxed);
    let dll_size = mem::image_bytes(dll_base, 0x1000, 0, 0x1000)
        .and_then(|hdr| title::PeInfo::parse(&hdr))
        .map_or(0, |info| info.size_of_image as usize);
    let crash_log_path = log_path.with_file_name("larp-coop-crash.log");
    let hang_log_path = log_path.with_file_name("larp-coop-hang.log");
    let veh_armed = crash::init_veh(&crash_log_path, dll_base, dll_size);
    crash::start_hang_watchdog(hang_log_path, *STARTED.get_or_init(Instant::now));
    crash::push(clock_ms() as u32, crash::phase::INIT, u64::from(veh_armed), dll_base as u64);

    log!(
        "larp_coop.dll {} (v2 Phase 1-3) loaded in pid {} (module {:#x}, size {:#x}); VEH crash guard: {} ({}); target: title binary 1.0.2.1 (BLAKE3 {}, stamp {:#x}, size {:#x})",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        dll_base,
        dll_size,
        if veh_armed { "ARMED" } else { "unavailable" },
        crash_log_path.display(),
        &title::BLAKE3[..16],
        title::TIME_DATE_STAMP,
        title::SIZE_OF_IMAGE
    );
    if env::var_any(env::DISABLE, env::DISABLE_ALT).is_some_and(|v| v.trim() == "1") {
        log!("{}=1: doing nothing", env::DISABLE);
        return;
    }

    let forced = crate::spawn_override(env::var_any(env::SPAWN, env::SPAWN_ALT).as_deref());
    let _ = std::hint::black_box(crate::DLL_VERSION_TAG);
    game::set_spawn_override(forced);
    log!(
        "stand-ins: {}",
        match forced {
            Some(true) => "always (LARP_COOP_SPAWN=1)",
            Some(false) => "never, telemetry only (LARP_COOP_SPAWN=0)",
            None => "controlled by coop-client feature flags (default: ON)",
        }
    );
    let dedup_off = env::var_any(env::DEDUP_SECONDARY, env::DEDUP_SECONDARY_ALT).is_some_and(|v| v.trim() == "0");
    game::set_dedup_off(dedup_off);
    let exact_remote = env::var_any(env::EXACT_REMOTE_MODEL, env::EXACT_REMOTE_MODEL_ALT).is_some_and(|v| v.trim() == "1");
    game::set_exact_remote_model(exact_remote);
    let auto_switch_off = env::var_any(env::AUTO_ROLE_SWITCH, env::AUTO_ROLE_SWITCH_ALT).is_some_and(|v| v.trim() == "0");
    game::set_auto_role_switch_off(auto_switch_off);
    log!(
        "auto local role switch: {}",
        if auto_switch_off { "disabled (LARP_COOP_AUTO_ROLE_SWITCH=0)" } else { "enabled (matches server assigned_role)" }
    );
    let climb_off = env::var_any(env::CLIMB_SYNC, env::CLIMB_SYNC_ALT).is_some_and(|v| v.trim() == "0");
    game::set_climb_sync_off(climb_off);
    log!(
        "climb sync: {}",
        if climb_off { "disabled (LARP_COOP_CLIMB_SYNC=0)" } else { "enabled (copied climbs + curb assist, 0.9 s TASK_CLIMB cooldown)" }
    );
    let task_probe_off = env::var_any(env::TASK_PROBE, env::TASK_PROBE_ALT).is_some_and(|v| v.trim() == "0");
    game::set_task_probe_off(task_probe_off);
    log!(
        "task-tree probe: {}",
        if task_probe_off { "disabled (LARP_COOP_TASK_PROBE=0)" } else { "enabled (read-only: local player + stand-ins, task signatures sent, task mirror coverage reports)" }
    );
    let story_probe_on = env::var_any(env::STORY_PROBE, env::STORY_PROBE_ALT)
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    game::set_story_probe_on(story_probe_on);
    if story_probe_on {
        log!("story probe: enabled (LARP_COOP_STORY_PROBE=1, strictly read-only Stage 0 telemetry on already-read signals)");
    }
    let sync_s0_on = env::var_any(env::SYNC_S0, env::SYNC_S0_ALT)
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    game::set_sync_s0_on(sync_s0_on);
    if sync_s0_on {
        log!("sync_s0: enabled (LARP_COOP_SYNC_S0=1, strictly read-only vehicle-slot census, 1 Hz)");
    }
    let s1_guard_on = env::var_any(env::SYNC_S1_CASCADE_GUARD, env::SYNC_S1_CASCADE_GUARD_ALT)
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    game::set_sync_s1_guard_on(s1_guard_on);
    if s1_guard_on {
        log!("sync_s1: cascade guard enabled (LARP_COOP_SYNC_S1_CASCADE_GUARD=1, experimental)");
    }
    let s3_occ_on = env::var_any(env::SYNC_S3_OCCUPANT_GUARD, env::SYNC_S3_OCCUPANT_GUARD_ALT)
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    game::set_sync_s3_occupant_guard_on(s3_occ_on);
    if s3_occ_on {
        log!("sync_s3: occupant guard enabled (LARP_COOP_SYNC_S3_OCCUPANT_GUARD=1, experimental)");
    }
    let oriented_on = env::var_any(env::SYNC_ORIENTED_CLEARANCE, env::SYNC_ORIENTED_CLEARANCE_ALT)
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    game::set_sync_oriented_clearance_on(oriented_on);
    if oriented_on {
        log!("sync_pulido: oriented traffic clearance enabled (LARP_COOP_SYNC_ORIENTED_CLEARANCE=1, experimental)");
    }
    let hold_on = env::var_any(env::SYNC_OCCUPANT_HOLD, env::SYNC_OCCUPANT_HOLD_ALT)
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    game::set_sync_occupant_hold_on(hold_on);
    if hold_on {
        log!("sync_pulido: occupant hold enabled (LARP_COOP_SYNC_OCCUPANT_HOLD=1, experimental)");
    }
    let kin_on = env::var_any(env::SYNC_KINEMATIC_HOLD, env::SYNC_KINEMATIC_HOLD_ALT)
        .is_none_or(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    game::set_sync_kinematic_hold_on(kin_on);
    if kin_on {
        log!("sync_night: kinematic collision hold enabled (LARP_COOP_SYNC_KINEMATIC_HOLD=1, experimental)");
    }
    let traj_on = env::var_any(env::SYNC_TRAJECTORY, env::SYNC_TRAJECTORY_ALT)
        .is_none_or(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    game::set_sync_trajectory_on(traj_on);
    if traj_on {
        log!("sync_traj: fresh spawn + progress follow enabled (LARP_COOP_SYNC_TRAJECTORY=1, experimental)");
    }
    let on_stall_smooth = env::var_any(env::SYNC_STALL_SMOOTH, env::SYNC_STALL_SMOOTH_ALT)
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    game::set_sync_stall_smooth_on(on_stall_smooth);
    if on_stall_smooth {
        log!("sync_cont: stall smoothing enabled (LARP_COOP_SYNC_STALL_SMOOTH=1, experimental)");
    }
    let on_passengers = env::var_any(env::SYNC_PASSENGERS, env::SYNC_PASSENGERS_ALT)
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    game::set_sync_passengers_on(on_passengers);
    if on_passengers {
        log!("sync_cont: passenger seating fix enabled (LARP_COOP_SYNC_PASSENGERS=1, experimental)");
    }
    let on_ground = env::var_any(env::SYNC_GROUND, env::SYNC_GROUND_ALT)
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    game::set_sync_ground_on(on_ground);
    if on_ground {
        log!("sync_cont: ground clearance enabled (LARP_COOP_SYNC_GROUND=1, experimental)");
    }
    let on_hybrid = env::var_any(env::SYNC_HYBRID, env::SYNC_HYBRID_ALT)
        .is_none_or(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
        && kin_on
        && traj_on;
    game::set_sync_hybrid_on(on_hybrid);
    if on_hybrid {
        log!("sync_hybrid: kinematic playback with physics handover enabled (LARP_COOP_SYNC_HYBRID=1, experimental)");
    }
    let off = |name, alt| env::var_any(name, alt).is_some_and(|v| v.trim() == "0");
    let trace_on = !off(env::SYNC_FRAME_TRACE, env::SYNC_FRAME_TRACE_ALT);
    game::set_sync_rc8(game::RC8_TRACE, trace_on);
    if trace_on {
        log!("sync_frame: per-frame vehicle trace enabled (passive; LARP_COOP_SYNC_FRAME_TRACE=0 turns it off)");
    }
    let on = |name, alt| env::var_any(name, alt).is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    for (bit, name, alt, what) in [
        (game::RC8_POSE, env::SYNC_HYBRID_POSE, env::SYNC_HYBRID_POSE_ALT, "hybrid full pose + level-checked release"),
        (game::RC8_LOCAL_RISK, env::SYNC_HYBRID_LOCAL_RISK, env::SYNC_HYBRID_LOCAL_RISK_ALT, "hybrid risk from local bodies only"),
        (game::RC8_SEAT_ONCE, env::SYNC_SEAT_ONCE, env::SYNC_SEAT_ONCE_ALT, "single seat transition with confirmation barrier"),
        (game::RC8_REST, env::SYNC_HYBRID_REST, env::SYNC_HYBRID_REST_ALT, "no re-placement of resting frozen bodies"),
    ] {
        let v = on(name, alt);
        game::set_sync_rc8(bit, v);
        if v {
            log!("sync_rc8: {what} enabled ({name}=1, experimental)");
        }
    }
    let hands_off = [
        !off(env::HANDS_OFF_SCENARIO, env::HANDS_OFF_SCENARIO_ALT),
        !off(env::HANDS_OFF_MELEE, env::HANDS_OFF_MELEE_ALT),
        !off(env::HANDS_OFF_SWIM, env::HANDS_OFF_SWIM_ALT),
        !off(env::MIRROR_RELOAD, env::MIRROR_RELOAD_ALT),
    ];
    game::set_hands_off(hands_off);
    let on_off = |b: bool| if b { "on" } else { "off" };
    log!(
        "hands-off over native tasks (needs the task probe): activity hold {}, melee {}, swim {}; reload mirror {}",
        on_off(hands_off[0] && !task_probe_off),
        on_off(hands_off[1] && !task_probe_off),
        on_off(hands_off[2] && !task_probe_off),
        on_off(hands_off[3] && !task_probe_off)
    );
    let anim_v2_off = off(env::ANIM_V2, env::ANIM_V2_ALT);
    game::set_anim_v2_off(anim_v2_off);
    log!(
        "layered animation controller (Beta.2): {}",
        if anim_v2_off { "disabled (LARP_COOP_ANIM_V2=0, exact Beta.1 fallback)" } else { "enabled (multi-layer conflict/expiry guard + Beta.1 fallback)" }
    );

    let tune_path = env::var_os_any(env::TUNE, env::TUNE_ALT)
        .map(PathBuf::from)
        .or_else(|| dll_dir().map(|d| d.join(crate::tune::FILE_NAME)));
    if let Some(p) = &tune_path {
        log!("tuning file: {} (read again when it changes)", p.display());
    }
    *game::TUNE_PATH.lock().unwrap_or_else(|e| e.into_inner()) = tune_path;

    try_open_ipc();
    set_state(AttachState::Searching, "");

    // 1. Locate the title image (polled, never assumed).
    let mut polls = 0u64;
    let mut wrong_reported = false;
    let (base, size, info) = loop {
        match mem::find_title() {
            mem::Search::Title { base, size, how, info } => {
                mem::set_verified_image(base, size);
                crash::set_title_image(base, size);
                log!("title found at {base:#x} ({size:#x} bytes) by {how} after {} ms", clock_ms() as u64);
                break (base, size, info);
            }
            mem::Search::Wrong { what } => {
                if !wrong_reported && polls >= 20 {
                    wrong_reported = true;
                    log!("not build 1.0.2.1, nothing will be changed: {what}");
                    set_state(AttachState::UnsupportedBuild, &format!("not build 1.0.2.1: {what}"));
                }
            }
            mem::Search::NotYet => {}
        }
        polls += 1;
        if polls.is_multiple_of(240) {
            log!("still looking for the title's image ({} s)", polls / 4);
        }
        idle(if wrong_reported { 5000 } else { 250 });
    };

    // SAFETY: the image of `size` bytes at `base` is mapped (just found).
    let ridden = unsafe { mem::ridden_already(base, size) };
    if !ridden.is_empty() {
        let what = format!("{ridden:?} already begin with a jump (another mod rides them): larp-coop leaves them alone");
        log!("{what}");
        set_state(AttachState::Conflict, &what);
        loop {
            idle(60_000);
        }
    }

    // 2. Wait for the title's scripts, read-only, so nothing is changed while larp sets the title up.
    set_state(AttachState::WaitingScripts, "");
    // SAFETY: the image is mapped.
    match unsafe { mem::script_counter(base, size, info.as_ref()) } {
        Ok(counter) => {
            log!("script thread counter at {counter:#x}; waiting for the scripts to start");
            let since = Instant::now();
            let mut said = 0;
            let qa_boot = qa_autoboot_enabled();
            let mut last_qa_tap_s = 0u64;
            if qa_boot {
                log!("qa-autoboot: enabled (will tap VK_RETURN on title screen until scripts start)");
            }
            loop {
                let n = mem::read_u32(counter).unwrap_or(0);
                if (1..=title::MAX_SCRIPT_THREADS).contains(&n) {
                    log!("scripts running: {n} script threads after {} ms waiting", since.elapsed().as_millis());
                    break;
                }
                let waited = since.elapsed().as_secs();
                if qa_boot && waited >= 12 && waited.saturating_sub(last_qa_tap_s) >= 3 {
                    last_qa_tap_s = waited;
                    log!("qa-autoboot: tapping VK_RETURN ({waited} s)");
                    qa_tap_vk(0x0D);
                }
                if waited / 30 > said {
                    said = waited / 30;
                    log!("still waiting for the scripts ({waited} s, counter {n})");
                }
                idle(250);
            }
            let settle = env_ms(env::SETTLE_MS, env::SETTLE_MS_ALT, env::DEFAULT_SETTLE_MS);
            log!("settling {settle} ms before riding");
            idle(settle);
        }
        Err(why) => {
            let delay = env_ms(env::ATTACH_DELAY_MS, env::ATTACH_DELAY_MS_ALT, env::DEFAULT_ATTACH_DELAY_MS);
            log!("script thread counter not found ({why}); waiting a fixed {delay} ms ({} to change)", env::ATTACH_DELAY_MS);
            idle(delay);
        }
    }

    // 3. Ride the script thread.
    // SAFETY: the image stays mapped for the process's life.
    match unsafe { ride::attach(base, size, info.as_ref()) } {
        Ok(found) => {
            log!(
                "riding the script thread: {}/{} commands, people {}, outfit_items {}, secondary {}, visibility {}, waypoint {}, role_switch {}, user_pause {}",
                found.commands,
                found.of,
                found.people,
                if found.outfit_items { "ok" } else { "no" },
                if found.secondary { "ok" } else { "no" },
                if found.visibility { "ok" } else { "no" },
                if found.waypoint { "ok" } else { "no" },
                if found.role_switch { "ok" } else { "no" },
                if found.user_pause { "ok" } else { "no" },
            );
            ATTACH.store(AttachState::Attached as u8, Ordering::Release);
            publish(|s| {
                s.natives_found = found.commands as u16;
                s.natives_total = found.of as u16;
                s.engine_ok = u8::from(found.people);
                put_str(&mut s.last_error, "");
            });
        }
        Err(why) => {
            log!("not riding: {why}; the game runs on unchanged");
            set_state(AttachState::Error, &why);
        }
    }

    // 4. Heartbeat for coop-client, and periodic summary in the log.
    let mut last_ticks = 0;
    let mut last_said = Instant::now();
    loop {
        idle(500);
        if last_said.elapsed() >= Duration::from_secs(60) {
            last_said = Instant::now();
            let ticks = ride::ticks();
            log!(
                "alive: {} ticks on the script thread in the last minute, {} stand-ins, {} shared vehicles here",
                ticks - last_ticks,
                game::stand_ins(),
                game::shared_vehicles(),
            );
            last_ticks = ticks;
        }
        if ride::stopped() {
            crash::stop_hang_watchdog();
            game::clear_mute_state_on_stop();
            set_state(AttachState::Stopped, "the work on the script thread stopped after an error; the game goes on");
            log!("the work on the script thread stopped after an error; the game goes on without it");
            loop {
                idle(60_000);
            }
        }
    }
}
