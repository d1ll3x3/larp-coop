//! The Win32 side: `DllMain`, the worker thread, the image search, the
//! ride on the script thread and the work done there.

#[macro_use]
pub mod log;
pub mod game;
pub mod mem;
pub mod ride;
pub mod rt;
#[cfg(test)]
mod tests;

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use coop_ipc::{AttachState, GameToBridge, Ipc, put_str};
use windows_sys::Win32::Foundation::HINSTANCE;
use windows_sys::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, GetModuleFileNameW};
use windows_sys::Win32::System::SystemServices::DLL_PROCESS_ATTACH;

use crate::{env, title};

static MODULE: AtomicUsize = AtomicUsize::new(0);
static STARTED: OnceLock<Instant> = OnceLock::new();
/// The shared file, once mapped.
pub static IPC: OnceLock<Ipc> = OnceLock::new();
/// What the DLL tells the bridge; published whole under this lock.
static STATUS: Mutex<Option<GameToBridge>> = Mutex::new(None);
/// When the script thread last read the player (ms of [`clock_ms`]).
pub static SAMPLED_MS: AtomicU64 = AtomicU64::new(0);

/// Ms since the DLL started.
pub fn clock_ms() -> f64 {
    STARTED.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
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

fn env_ms(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

/// Changes the status (blocking) and publishes it with a new heartbeat.
pub fn publish(edit: impl FnOnce(&mut GameToBridge)) {
    let mut guard = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    publish_locked(&mut guard, edit);
}

/// As [`publish`], but never waits (the script thread): `false` if busy.
pub fn try_publish(edit: impl FnOnce(&mut GameToBridge)) -> bool {
    match STATUS.try_lock() {
        Ok(mut guard) => {
            publish_locked(&mut guard, edit);
            true
        }
        Err(_) => false,
    }
}

fn publish_locked(slot: &mut Option<GameToBridge>, edit: impl FnOnce(&mut GameToBridge)) {
    let s = slot.get_or_insert_with(|| GameToBridge { local_cash: -1, ..GameToBridge::default() });
    edit(s);
    s.game_heartbeat += 1;
    s.game_pid = std::process::id();
    if let Some(ipc) = IPC.get() {
        ipc.write_game(s);
    }
}

pub fn set_state(state: AttachState, error: &str) {
    publish(|s| {
        s.attach_state = state as u32;
        put_str(&mut s.last_error, error);
    });
}

fn worker() {
    if std::panic::catch_unwind(worker_main).is_err() {
        log!("worker: stopped after an error of its own; the game goes on without larp-coop");
        set_state(AttachState::Stopped, "worker panicked");
    }
}

fn try_open_ipc() {
    if IPC.get().is_some() {
        return;
    }
    let path = coop_ipc::default_path();
    match Ipc::open(&path) {
        Ok(ipc) => {
            log!("shared file {} mapped ({:?})", path.display(), ipc.opened());
            let _ = IPC.set(ipc);
        }
        Err(e) => log!("shared file {} not mapped yet: {e}", path.display()),
    }
}

/// Waits `ms`, publishing a heartbeat every 500 ms (and mapping the shared
/// file if it was not yet).
fn idle(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        try_open_ipc();
        // Samples stopped: a paused game (its pause menu open) keeps its player in the
        // session, frozen and marked paused; a game that never sampled, or a DLL that no
        // longer rides the script thread, has no valid player ([`crate::pause`]).
        let sampled = SAMPLED_MS.load(Ordering::Relaxed) as f64;
        let riding = !ride::stopped();
        let now = clock_ms();
        publish(|s| crate::pause::idle_publish(s, now, sampled, riding));
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(Duration::from_millis(500)));
    }
}

fn worker_main() {
    clock_ms();
    let log_path = std::env::var_os(env::LOG)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| dll_dir().map(|d| d.join("larp-coop.log")))
        .unwrap_or_else(|| PathBuf::from("larp-coop.log"));
    log::init(&log_path);
    log!(
        "larp_coop.dll {} loaded in pid {} (module {:#x}); target: title binary 1.0.2.1 (BLAKE3 {}, stamp {:#x}, size {:#x})",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        MODULE.load(Ordering::Relaxed),
        &title::BLAKE3[..16],
        title::TIME_DATE_STAMP,
        title::SIZE_OF_IMAGE
    );
    if std::env::var(env::DISABLE).is_ok_and(|v| v.trim() == "1") {
        log!("{}=1: doing nothing", env::DISABLE);
        return;
    }
    let forced = crate::spawn_override(std::env::var(env::SPAWN).ok().as_deref());
    game::set_spawn_override(forced);
    log!("stand-ins: {}", match forced {
        Some(true) => "always (LARP_COOP_SPAWN=1)",
        Some(false) => "never, telemetry only (LARP_COOP_SPAWN=0)",
        None => "when the bridge asks (--spawn)",
    });
    let dedup_off = std::env::var(env::DEDUP_SECONDARY).is_ok_and(|v| v.trim() == "0");
    game::set_dedup_off(dedup_off);
    log!("other protagonist's NPC: {}", if dedup_off { "never parked (LARP_COOP_DEDUP_SECONDARY=0)" } else { "parked while a remote player plays them, when the bridge asks" });
    let exact_remote = std::env::var(env::EXACT_REMOTE_MODEL).is_ok_and(|v| v.trim() == "1");
    game::set_exact_remote_model(exact_remote);
    if exact_remote {
        log!("remote stand-in model: exact remote model forced ({}=1)", env::EXACT_REMOTE_MODEL);
    }
    let combat_off = std::env::var(env::COMBAT).is_ok_and(|v| v.trim() == "0");
    game::set_combat_off(combat_off);
    if combat_off {
        log!("weapons, aiming and gunfire of remote players not mirrored ({}=0)", env::COMBAT);
    }
    let down_off = std::env::var(env::DOWN_STATE).is_ok_and(|v| v.trim() == "0");
    game::set_down_off(down_off);
    if down_off {
        log!("going down and reviving off ({}=0)", env::DOWN_STATE);
    }
    let combat_mirror_off = std::env::var(env::COMBAT_MIRROR).is_ok_and(|v| v.trim() == "0");
    game::set_combat_mirror_off(combat_mirror_off);
    if combat_mirror_off {
        log!("combat and mission people not mirrored ({}=0)", env::COMBAT_MIRROR);
    }
    let share_cash_off = std::env::var(env::SHARE_CASH).is_ok_and(|v| v.trim() == "0");
    game::set_share_cash_off(share_cash_off);
    let world_traffic_off = !crate::world_traffic_allowed(std::env::var(env::WORLD_TRAFFIC).ok().as_deref());
    game::set_world_traffic_off(world_traffic_off);
    if world_traffic_off {
        log!("street traffic and passers-by off ({}=0)", env::WORLD_TRAFFIC);
    }
    let climb_sync_off = std::env::var(env::CLIMB_SYNC).is_ok_and(|v| v.trim() == "0");
    game::set_climb_sync_off(climb_sync_off);
    if climb_sync_off {
        log!("stand-in climb orders off ({}=0)", env::CLIMB_SYNC);
    }
    if share_cash_off {
        log!("mission cash sharing off ({}=0)", env::SHARE_CASH);
    }
    let auto_switch_off = std::env::var(env::AUTO_ROLE_SWITCH).is_ok_and(|v| v.trim() == "0");
    game::set_auto_role_switch_off(auto_switch_off);
    log!(
        "auto local role switch: {}",
        if auto_switch_off { "disabled (LARP_COOP_AUTO_ROLE_SWITCH=0)" } else { "enabled (switches local ped to match assigned role)" }
    );
    let tune_path = std::env::var_os(env::TUNE)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| dll_dir().map(|d| d.join(crate::tune::FILE_NAME)));
    if let Some(p) = &tune_path {
        log!("tuning file: {} (read again when it changes)", p.display());
    }
    *game::TUNE_PATH.lock().unwrap_or_else(|e| e.into_inner()) = tune_path;
    try_open_ipc();
    set_state(AttachState::Searching, "");

    // 1. The title's image: polled, never assumed.
    let mut polls = 0u64;
    let mut wrong_reported = false;
    let (base, size, info) = loop {
        match mem::find_title() {
            mem::Search::Title { base, size, how, info } => {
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
            loop {
                let n = mem::read_u32(counter).unwrap_or(0);
                if (1..=title::MAX_SCRIPT_THREADS).contains(&n) {
                    log!("scripts running: {n} script threads after {} ms waiting", since.elapsed().as_millis());
                    break;
                }
                let waited = since.elapsed().as_secs();
                if waited / 30 > said {
                    said = waited / 30;
                    log!("still waiting for the scripts ({waited} s, counter {n})");
                }
                idle(250);
            }
            let settle = env_ms(env::SETTLE_MS, env::DEFAULT_SETTLE_MS);
            log!("settling {settle} ms before riding");
            idle(settle);
        }
        Err(why) => {
            let delay = env_ms(env::ATTACH_DELAY_MS, env::DEFAULT_ATTACH_DELAY_MS);
            log!("script thread counter not found ({why}); waiting a fixed {delay} ms ({} to change)", env::ATTACH_DELAY_MS);
            idle(delay);
        }
    }

    // 3. Ride the script thread.
    // SAFETY: the image stays mapped for the process's life.
    match unsafe { ride::attach(base, size, info.as_ref()) } {
        Ok(found) => {
            log!(
                "riding the script thread: {}/{} commands, people {}, outfit_items {}, secondary {}, visibility {}, waypoint {}, role_switch {}, cash {}",
                found.commands,
                found.of,
                found.people,
                if found.outfit_items { "ok" } else { "no" },
                if found.secondary { "ok" } else { "no" },
                if found.visibility { "ok" } else { "no" },
                if found.waypoint { "ok" } else { "no" },
                if found.role_switch { "ok" } else { "no" },
                if found.cash { "ok" } else { "no" }
            );
            publish(|s| {
                s.attach_state = AttachState::Attached as u32;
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

    // 4. Heartbeat for the bridge, and a word now and then.
    let mut last_ticks = 0;
    let mut last_said = Instant::now();
    loop {
        idle(500);
        if last_said.elapsed() >= Duration::from_secs(60) {
            last_said = Instant::now();
            let ticks = ride::ticks();
            log!("alive: {} ticks on the script thread in the last minute, {} stand-ins", ticks - last_ticks, game::stand_ins());
            last_ticks = ticks;
        }
        if ride::stopped() {
            set_state(AttachState::Stopped, "the work on the script thread stopped after an error; the game goes on");
            log!("the work on the script thread stopped after an error; the game goes on without it");
            loop {
                idle(60_000);
            }
        }
    }
}
