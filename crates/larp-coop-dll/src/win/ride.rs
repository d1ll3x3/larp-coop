//! A seat among the title's scripts: two script commands called all the
//! time ("what time is it" +0x3e85810, "is this entity there" +0x3c07510)
//! begin with a jump to a stub on a page within 2 GiB of the image; the stub
//! runs [`ride`], which runs the command from a copy of its first
//! instructions, then (at most every [`PACE_US`], never inside itself, never
//! on two script threads at once, never on a thread without a running
//! script) the DLL's work, inside `catch_unwind`.
//! The 8 changed bytes lie in one cache line and are written in one store,
//! with every other thread suspended and none of them inside those bytes.
//!
//! Adapted from an earlier GPL-3.0-or-later co-op implementation
//! (`ride`, `prepare`, `divert`, `near`, `with_others_stopped`, `seat`).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_READWRITE, VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::rt;
use crate::native::{Context, FIRST, Handler, NATIVES, RIDES};

/// The work runs at most this often (100 Hz).
pub const PACE_US: u64 = 10_000;

static ORIGINALS: [AtomicUsize; RIDES.len()] = [const { AtomicUsize::new(0) }; RIDES.len()];
static ORIGINAL_USER_PAUSE: AtomicUsize = AtomicUsize::new(0);
static MP_UNPAUSE_LIVE: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);
static NEXT_US: AtomicU64 = AtomicU64::new(0);
static LAST_FRAME_TIMER: AtomicU32 = AtomicU32::new(0);
static TICKS: AtomicU64 = AtomicU64::new(0);
static STARTED: OnceLock<Instant> = OnceLock::new();
/// What runs on the script thread (replaced in the Wine test harness).
static WORK: AtomicUsize = AtomicUsize::new(0);

pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// Whether the work stopped for good after a panic.
pub fn stopped() -> bool {
    NEXT_US.load(Ordering::Relaxed) == u64::MAX
}

/// Arms or disarms live-multiplayer UI user-pause suppression (`StartUserPause(1) -> 0`).
pub fn set_mp_unpause_live(live: bool) {
    MP_UNPAUSE_LIVE.store(live, Ordering::Relaxed);
}

extern "system" fn start_user_pause_hook(mask: u8) -> usize {
    if crate::pause::suppress_user_pause(mask, MP_UNPAUSE_LIVE.load(Ordering::Relaxed)) {
        return 0;
    }
    // SAFETY: original `fwTimer::StartUserPause(u8) -> usize` prologue copy + jump back.
    unsafe {
        let orig: unsafe extern "system" fn(u8) -> usize =
            std::mem::transmute(ORIGINAL_USER_PAUSE.load(Ordering::Relaxed));
        orig(mask)
    }
}

extern "system" fn ride_0(context: *mut Context) {
    ride(0, context);
}

extern "system" fn ride_1(context: *mut Context) {
    ride(1, context);
}

fn ride(which: usize, context: *mut Context) {
    // SAFETY: the command's own code (its first instructions from the copy,
    // then the rest), with the context the script gave.
    unsafe {
        let original: Handler = std::mem::transmute(ORIGINALS[which].load(Ordering::Relaxed));
        original(context);
    }
    if BUSY.swap(true, Ordering::Acquire) {
        return;
    }
    // Extract `GET_GAME_TIMER()` output when riding slot 0 so immediate-mode draws
    // stay locked 1:1 with engine render frames even above 100 FPS.
    let frame_timer = if which == 0 && !context.is_null() {
        // SAFETY: `context` was just validated and written by `GetGameTimer`.
        unsafe {
            let ctx = &*context;
            if ctx.args_len >= 0 && ctx.results_len > 0 && !ctx.results.is_null() {
                (*ctx.results) as u32
            } else {
                0
            }
        }
    } else {
        0
    };
    let now = STARTED.get_or_init(Instant::now).elapsed().as_micros() as u64;
    let work = WORK.load(Ordering::Relaxed);
    let due = now >= NEXT_US.load(Ordering::Relaxed);
    let new_frame = frame_timer != 0 && work == 0 && !stopped() && LAST_FRAME_TIMER.load(Ordering::Relaxed) != frame_timer;
    // Another mod's thread (or any thread without a script) may call these
    // commands too: the work's script commands read the running script from
    // thread-local storage and fault there, so only a script thread runs it.
    // Asked only when work is due, so the hot path stays one atomic swap.
    if (due || new_frame) && !crate::thread_gate::may_run(work != 0, rt::on_script_thread()) {
        BUSY.store(false, Ordering::Release);
        return;
    }
    if due {
        NEXT_US.store(now + PACE_US, Ordering::Relaxed);
        if frame_timer != 0 {
            LAST_FRAME_TIMER.store(frame_timer, Ordering::Relaxed);
        }
        // A panic must not cross into the title: it ends the work instead.
        let result = std::panic::catch_unwind(|| {
            TICKS.fetch_add(1, Ordering::Relaxed);
            if work == 0 {
                // SAFETY: on the title's script thread, between two of its commands.
                unsafe { super::game::tick() };
            } else {
                // SAFETY: a test's own function.
                unsafe { std::mem::transmute::<usize, fn()>(work)() };
            }
        });
        if result.is_err() {
            NEXT_US.store(u64::MAX, Ordering::Relaxed);
            // Best-effort instant camera/focus/freeze recovery on the script thread before stopping.
            let _ = std::panic::catch_unwind(|| unsafe {
                rt::locked(|| super::game::emergency_teardown_on_script_thread());
            });
        }
    } else if new_frame && LAST_FRAME_TIMER.swap(frame_timer, Ordering::Relaxed) != frame_timer {
        let result = std::panic::catch_unwind(|| {
            // SAFETY: on the title's script thread, between two of its commands.
            unsafe { super::game::on_new_render_frame(frame_timer) };
        });
        if result.is_err() {
            NEXT_US.store(u64::MAX, Ordering::Relaxed);
            let _ = std::panic::catch_unwind(|| unsafe {
                rt::locked(|| super::game::emergency_teardown_on_script_thread());
            });
        }
    }
    BUSY.store(false, Ordering::Release);
}

/// Writes stub `slot` (`mov rax, target ; jmp rax`) and at +16 the copy of
/// the function's first instructions `head` followed by a jump back, returning
/// the address of that prologue copy.
///
/// # Safety
/// `page` is writable and within a 32-bit jump of `handler`; `slot * 64 + 64 <= 4096`.
unsafe fn prepare_fn(slot: usize, target_fn: usize, handler: *const u8, head: &[u8], page: *mut u8) -> usize {
    // SAFETY: inside the page.
    unsafe {
        let stub = page.add(slot * 64);
        let mut code = vec![0x48, 0xb8];
        code.extend(target_fn.to_le_bytes());
        code.extend([0xff, 0xe0]);
        std::ptr::copy_nonoverlapping(code.as_ptr(), stub, code.len());
        let copy = stub.add(16);
        let mut code = head.to_vec();
        let back = (handler as isize + head.len() as isize) - (copy as isize + head.len() as isize + 5);
        code.push(0xe9);
        code.extend((back as i32).to_le_bytes());
        std::ptr::copy_nonoverlapping(code.as_ptr(), copy, code.len());
        copy as usize
    }
}

/// Writes ride `index`'s stub (`mov rax, ride ; jmp rax`) and at +16 the
/// copy of the command's first instructions `head` followed by a jump back.
///
/// # Safety
/// `page` is writable and within a 32-bit jump of `handler`.
unsafe fn prepare(index: usize, handler: *const u8, head: &[u8], page: *mut u8) {
    let rides: [extern "system" fn(*mut Context); RIDES.len()] = [ride_0, ride_1];
    // SAFETY: inside the page.
    let copy = unsafe { prepare_fn(index, rides[index] as *const () as usize, handler, head, page) };
    ORIGINALS[index].store(copy, Ordering::Release);
}

/// Makes the command at `handler` begin with a jump to stub `index`.
///
/// # Safety
/// [`prepare`] ran for it; the page is executable; no thread is in the
/// handler's first bytes; must not allocate (others may be stopped).
unsafe fn divert(index: usize, handler: *mut u8, head_len: usize, page: *mut u8) -> bool {
    // SAFETY: the handler's own first bytes, made writable for the change.
    unsafe {
        let mut old = 0;
        if VirtualProtect(handler as _, FIRST, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return false;
        }
        let stub = page.add(index * 64) as isize;
        let rel = (stub - (handler as isize + 5)) as i32;
        let mut first = [0u8; FIRST];
        std::ptr::copy_nonoverlapping(handler, first.as_mut_ptr(), FIRST);
        first[0] = 0xe9;
        first[1..5].copy_from_slice(&rel.to_le_bytes());
        first[5..head_len].fill(0x90);
        // One store: a thread arriving now finds the old start or the new.
        std::ptr::write_volatile(handler as *mut u64, u64::from_le_bytes(first));
        VirtualProtect(handler as _, FIRST, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), handler as _, FIRST);
    }
    true
}

/// One writable page within a 32-bit jump of the image (never freed).
pub fn near(base: usize, size: usize) -> Option<*mut u8> {
    const GRANULE: usize = 0x1_0000;
    if size >= 1 << 30 {
        return None;
    }
    let above = (base + size).next_multiple_of(GRANULE);
    for k in 0..(1usize << 14) {
        for hint in [base.checked_sub((k + 1) * GRANULE), Some(above + k * GRANULE)] {
            let Some(hint) = hint else { continue };
            // SAFETY: a fresh allocation at a free address, or null.
            let page = unsafe { VirtualAlloc(hint as _, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
            if !page.is_null() {
                return Some(page.cast());
            }
        }
    }
    None
}

/// Runs `change` with every other thread suspended and none inside
/// `ranges`. `change` must not allocate. `false` if not possible.
unsafe fn with_others_stopped(ranges: &[(usize, usize)], change: impl FnOnce()) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, GetThreadContext};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, GetCurrentThreadId, OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_SUSPEND_RESUME, Sleep,
    };
    #[repr(C, align(16))]
    struct Aligned(CONTEXT);
    const CONTEXT_CONTROL: u32 = 0x0010_0001;
    // SAFETY: thread listing and control within our own process.
    unsafe {
        let (process, me) = (GetCurrentProcessId(), GetCurrentThreadId());
        let mut ids = Vec::new();
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot, &mut entry);
        while more != 0 {
            if entry.th32OwnerProcessID == process && entry.th32ThreadID != me {
                ids.push(entry.th32ThreadID);
            }
            more = Thread32Next(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        let mut context: Box<Aligned> = Box::new(std::mem::zeroed());
        let mut stopped: Vec<HANDLE> = Vec::with_capacity(ids.len());
        for _ in 0..200 {
            let mut inside = false;
            for id in &ids {
                let thread = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT, 0, *id);
                if thread.is_null() {
                    continue;
                }
                if SuspendThread(thread) == u32::MAX {
                    CloseHandle(thread);
                    continue;
                }
                stopped.push(thread);
                context.0.ContextFlags = CONTEXT_CONTROL;
                if GetThreadContext(thread, &mut context.0) != 0 {
                    let at = context.0.Rip as usize;
                    inside |= ranges.iter().any(|(start, len)| (*start..start + len).contains(&at));
                }
            }
            if !inside {
                change();
                for thread in stopped.drain(..) {
                    ResumeThread(thread);
                    CloseHandle(thread);
                }
                return true;
            }
            for thread in stopped.drain(..) {
                ResumeThread(thread);
                CloseHandle(thread);
            }
            Sleep(1);
        }
        false
    }
}

/// What [`attach`] found.
#[derive(Debug, Clone, Copy)]
pub struct Found {
    pub commands: usize,
    pub of: usize,
    pub people: bool,
    pub outfit_items: bool,
    pub secondary: bool,
    pub visibility: bool,
    pub waypoint: bool,
    pub role_switch: bool,
    pub user_pause: bool,
    pub pose_sync: bool,
    pub expr_pose: bool,
}

/// Seats the DLL among the scripts of the running title.
///
/// # Safety
/// The image of `size` at `base` stays mapped.
pub unsafe fn attach(base: usize, size: usize, info: Option<&crate::title::PeInfo>) -> Result<Found, String> {
    // SAFETY (whole body): inside the mapped image (every read checked).
    unsafe {
        let place = |i: usize| NATIVES[RIDES[i].0 as usize].2;
        let first = |i: usize| super::mem::image_bytes(base, size, place(i), RIDES[i].1.len());
        if (0..RIDES.len()).any(|i| first(i).is_some_and(|b| b[0] == 0xe9)) {
            return Err("GetGameTimer/DoesEntityExist already begin with a jump (another mod rides them)".into());
        }
        let (found, missing) = rt::resolve_natives(base, size);
        let known = (0..RIDES.len()).all(|i| rt::has(RIDES[i].0) && first(i).as_deref() == Some(RIDES[i].1));
        if !known {
            return Err(format!("not build 1.0.2.1: {found} of {} commands found", NATIVES.len()));
        }
        if !missing.is_empty() {
            log!("commands this build lacks: {missing:?}");
        }
        let missing_sites = rt::resolve_sites(base, size);
        if !missing_sites.is_empty() {
            log!("engine functions that do not begin as known (not used): {missing_sites:?}");
        }
        let (secondary, visibility, waypoint, role_switch) = match rt::resolve_extra_natives(base, size, info) {
            Ok(extra) => {
                if let Some(at) = extra.secondary {
                    log!("GET_SECONDARY_PLAYER_PED handler at +{at:#x} (scanned {} functions)", extra.scanned_functions);
                } else {
                    log!("GET_SECONDARY_PLAYER_PED not found among {} functions", extra.scanned_functions);
                }
                if let (Some(set_v), Some(is_v)) = (extra.set_visible, extra.is_visible) {
                    log!("visibility commands at +{set_v:#x} / +{is_v:#x}");
                }
                if let (Some(wp_a), Some(wp_c)) = (extra.waypoint_active, extra.waypoint_coords) {
                    log!("waypoint commands at +{wp_a:#x} / +{wp_c:#x}");
                }
                if let Some(sw) = extra.change_player_ped {
                    log!("CHANGE_PLAYER_PED handler at +{sw:#x}");
                }
                (
                    extra.secondary.is_some(),
                    extra.set_visible.is_some() && extra.is_visible.is_some(),
                    extra.waypoint_active.is_some() && extra.waypoint_coords.is_some(),
                    extra.change_player_ped.is_some(),
                )
            }
            Err(why) => {
                log!("extra commands not resolved ({why}): secondary ped, visibility, waypoint and switch helpers unavailable");
                (false, false, false, false)
            }
        };
        let page = near(base, size).ok_or("no free page within 2 GiB of the image")?;
        for (i, (_, head)) in RIDES.iter().enumerate() {
            prepare(i, (base + place(i)) as *const u8, head, page);
        }
        let user_pause_slot = RIDES.len();
        let can_divert_user_pause = super::mem::image_bytes(base, size, crate::layout::USER_PAUSE_AT, crate::layout::USER_PAUSE_HEAD.len())
            .as_deref()
            == Some(crate::layout::USER_PAUSE_HEAD);
        if can_divert_user_pause {
            let copy = prepare_fn(
                user_pause_slot,
                start_user_pause_hook as *const () as usize,
                (base + crate::layout::USER_PAUSE_AT) as *const u8,
                crate::layout::USER_PAUSE_HEAD,
                page,
            );
            ORIGINAL_USER_PAUSE.store(copy, Ordering::Release);
        }
        let pose_slot = user_pause_slot + 1;
        let can_divert_pose = super::mem::image_bytes(base, size, crate::layout::SKELETON_POSE_AT, crate::layout::SKELETON_POSE_HEAD.len())
            .as_deref()
            == Some(crate::layout::SKELETON_POSE_HEAD);
        if can_divert_pose {
            let copy = prepare_fn(
                pose_slot,
                super::pose_hook::skeleton_pose_hook as *const () as usize,
                (base + crate::layout::SKELETON_POSE_AT) as *const u8,
                crate::layout::SKELETON_POSE_HEAD,
                page,
            );
            super::pose_hook::ORIGINAL_SKELETON_POSE.store(copy, Ordering::Release);
            let can_skel_update = super::mem::image_bytes(base, size, crate::layout::SKELETON_UPDATE_AT, crate::layout::SKELETON_UPDATE_HEAD.len())
                .as_deref()
                == Some(crate::layout::SKELETON_UPDATE_HEAD);
            super::pose_hook::SKELETON_UPDATE_FN.store(
                if can_skel_update { base + crate::layout::SKELETON_UPDATE_AT } else { 0 },
                Ordering::Release,
            );
        }
        let expr_pose_slot = pose_slot + 1;
        let can_divert_expr = can_divert_pose
            && super::mem::image_bytes(base, size, crate::layout::EXPR_JOB_AT, crate::layout::EXPR_JOB_HEAD.len()).as_deref()
                == Some(crate::layout::EXPR_JOB_HEAD);
        if can_divert_expr {
            let copy = prepare_fn(
                expr_pose_slot,
                super::pose_hook::expr_pose_hook as *const () as usize,
                (base + crate::layout::EXPR_JOB_AT) as *const u8,
                crate::layout::EXPR_JOB_HEAD,
                page,
            );
            super::pose_hook::ORIGINAL_EXPR_JOB.store(copy, Ordering::Release);
        }
        let mut old = 0;
        VirtualProtect(page as _, 4096, PAGE_EXECUTE_READ, &mut old);
        let mut ranges: Vec<(usize, usize)> = RIDES.iter().enumerate().map(|(i, (_, head))| (base + place(i), head.len())).collect();
        if can_divert_user_pause {
            ranges.push((base + crate::layout::USER_PAUSE_AT, crate::layout::USER_PAUSE_HEAD.len()));
        }
        if can_divert_pose {
            ranges.push((base + crate::layout::SKELETON_POSE_AT, crate::layout::SKELETON_POSE_HEAD.len()));
        }
        if can_divert_expr {
            ranges.push((base + crate::layout::EXPR_JOB_AT, crate::layout::EXPR_JOB_HEAD.len()));
        }
        let mut all = false;
        let mut user_pause = false;
        let mut pose_sync = false;
        let mut expr_pose = false;
        let changed = with_others_stopped(&ranges, || {
            all = true;
            for (i, (_, head)) in RIDES.iter().enumerate() {
                all &= divert(i, (base + place(i)) as *mut u8, head.len(), page);
            }
            if can_divert_user_pause {
                user_pause = divert(
                    user_pause_slot,
                    (base + crate::layout::USER_PAUSE_AT) as *mut u8,
                    crate::layout::USER_PAUSE_HEAD.len(),
                    page,
                );
            }
            if can_divert_pose {
                pose_sync = divert(
                    pose_slot,
                    (base + crate::layout::SKELETON_POSE_AT) as *mut u8,
                    crate::layout::SKELETON_POSE_HEAD.len(),
                    page,
                );
            }
            if can_divert_expr {
                expr_pose = divert(
                    expr_pose_slot,
                    (base + crate::layout::EXPR_JOB_AT) as *mut u8,
                    crate::layout::EXPR_JOB_HEAD.len(),
                    page,
                );
            }
        });
        super::pose_hook::HOOK_INSTALLED.store(pose_sync, Ordering::Release);
        super::pose_hook::EXPR_HOOK_INSTALLED.store(expr_pose, Ordering::Release);
        if !(changed && all) {
            return Err("the game's code would not take the change (threads could not be stopped clear of it)".into());
        }
        Ok(Found {
            commands: found,
            of: NATIVES.len(),
            people: rt::can_people(),
            outfit_items: rt::can_outfit_items(),
            secondary,
            visibility,
            waypoint,
            role_switch,
            user_pause,
            pose_sync,
            expr_pose,
        })
    }
}

/// Test support (Wine): rides a stand-in handler with `work` as the work.
#[cfg(test)]
pub mod testing {
    use super::*;

    /// Diverts `handler` (beginning with ride `index`'s head) to the ride and
    /// makes `work` the work. Returns the tick counter before.
    ///
    /// # Safety
    /// `handler` is executable code beginning with `RIDES[index].1`.
    pub unsafe fn ride_stand_in(index: usize, handler: *mut u8, work: fn()) -> Option<u64> {
        WORK.store(work as usize, Ordering::Relaxed);
        let page = near(handler as usize, 4096)?;
        // SAFETY: as this function's.
        unsafe {
            prepare(index, handler, RIDES[index].1, page);
            let mut old = 0;
            VirtualProtect(page as _, 4096, PAGE_EXECUTE_READ, &mut old);
            let ranges = [(handler as usize, RIDES[index].1.len())];
            let mut ok = false;
            if !with_others_stopped(&ranges, || ok = divert(index, handler, RIDES[index].1.len(), page)) || !ok {
                return None;
            }
        }
        Some(ticks())
    }

    pub fn pace_us() -> u64 {
        PACE_US
    }

    /// Diverts `handler` (beginning with [`crate::layout::USER_PAUSE_HEAD`]) to
    /// [`start_user_pause_hook`] so Wine tests can exercise live pause suppression.
    ///
    /// # Safety
    /// `handler` is executable code beginning with `USER_PAUSE_HEAD`.
    pub unsafe fn user_pause_stand_in(handler: *mut u8) -> bool {
        let head = crate::layout::USER_PAUSE_HEAD;
        let Some(page) = near(handler as usize, 4096) else { return false };
        // SAFETY: as this function's.
        unsafe {
            let copy = prepare_fn(0, start_user_pause_hook as *const () as usize, handler, head, page);
            ORIGINAL_USER_PAUSE.store(copy, Ordering::Release);
            let mut old = 0;
            VirtualProtect(page as _, 4096, PAGE_EXECUTE_READ, &mut old);
            let ranges = [(handler as usize, head.len())];
            let mut ok = false;
            with_others_stopped(&ranges, || ok = divert(0, handler, head.len(), page)) && ok
        }
    }
}
