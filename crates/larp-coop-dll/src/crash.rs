//! Phase 0 Forensic VEH Crash Breadcrumb Logger.
//!
//! Maintains a lock-free 64-entry ring buffer of the most recent script-thread
//! phases and native invocations (`ms_since_start`, `phase`, `native_hash`,
//! `arg0`). Recording a breadcrumb takes a single atomic `fetch_add` plus
//! atomic stores (zero mutexes, zero heap allocations).
//!
//! On Windows, installs a first-chance Vectored Exception Handler
//! (`AddVectoredExceptionHandler(1, ..)`) that catches fatal crashes
//! (`0x80000003` breakpoint/int3, `0xC0000005` access violation, `0xC000001D`
//! illegal instruction, `0xC0000094` int divide by zero, `0xC00000FD` stack
//! overflow), formats a forensic report into a fixed stack buffer (zero heap
//! allocations), flushes it to `larp-coop-crash.log` via raw Win32
//! `CreateFileA`/`WriteFile`, and returns `EXCEPTION_CONTINUE_SEARCH`.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Number of breadcrumbs retained in the lock-free ring buffer (power of 2).
pub const RING_CAP: usize = 64;
const RING_MASK: usize = RING_CAP - 1;

pub const EXC_BREAKPOINT: u32 = 0x8000_0003;
pub const EXC_ACCESS_VIOLATION: u32 = 0xC000_0005;
pub const EXC_ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;
pub const EXC_INT_DIVIDE_BY_ZERO: u32 = 0xC000_0094;
pub const EXC_STACK_OVERFLOW: u32 = 0xC000_00FD;

/// Script-thread execution phase identifiers stored in each breadcrumb.
pub mod phase {
    pub const NONE: u16 = 0;
    pub const INIT: u16 = 1;
    pub const TICK_START: u16 = 2;
    pub const READ_LOCAL: u16 = 3;
    pub const IPC_POLL: u16 = 4;
    pub const ROLE_SWITCH: u16 = 5;
    pub const AVATAR_UPDATE: u16 = 6;
    pub const OUTFIT_SYNC: u16 = 7;
    pub const BLIPS: u16 = 8;
    pub const WAYPOINTS: u16 = 9;
    pub const WORLD_CLOCK: u16 = 10;
    pub const DEDUP_SECONDARY: u16 = 11;
    pub const POOL_READ: u16 = 12;
    pub const NATIVE_CALL: u16 = 13;
    pub const ENGINE_CALL: u16 = 14;
    pub const CLEANUP: u16 = 15;
    pub const VEHICLE_OWNED: u16 = 16;
    pub const VEHICLE_PROXY: u16 = 17;
    pub const VEHICLE_SEAT: u16 = 18;
    pub const COMBAT_HITS: u16 = 19;
    pub const COMBAT_APPLY: u16 = 20;
    pub const WEAPONS: u16 = 21;
    pub const REVIVE: u16 = 22;
    pub const WANTED: u16 = 23;
    pub const CLOCK_HOLD: u16 = 24;
    pub const STANCE: u16 = 25;
    pub const INPUT_MUTE: u16 = 26;
    pub const ALLOC_PROBE: u16 = 27;
    pub const WORLD_POP_SCAN: u16 = 28;
    pub const WORLD_POP_MIRROR: u16 = 29;
    pub const WORLD_POP_POOL: u16 = 30;
    pub const WORLD_POP_IMPACT: u16 = 31;
    pub const BOT_CAMERA: u16 = 32;
    pub const HUD: u16 = 33;
}

pub fn phase_name(p: u16) -> &'static str {
    match p {
        phase::INIT => "INIT",
        phase::TICK_START => "TICK_START",
        phase::READ_LOCAL => "READ_LOCAL",
        phase::IPC_POLL => "IPC_POLL",
        phase::ROLE_SWITCH => "ROLE_SWITCH",
        phase::AVATAR_UPDATE => "AVATAR_UPDATE",
        phase::OUTFIT_SYNC => "OUTFIT_SYNC",
        phase::BLIPS => "BLIPS",
        phase::WAYPOINTS => "WAYPOINTS",
        phase::WORLD_CLOCK => "WORLD_CLOCK",
        phase::DEDUP_SECONDARY => "DEDUP_SECONDARY",
        phase::POOL_READ => "POOL_READ",
        phase::NATIVE_CALL => "NATIVE_CALL",
        phase::ENGINE_CALL => "ENGINE_CALL",
        phase::CLEANUP => "CLEANUP",
        phase::VEHICLE_OWNED => "VEHICLE_OWNED",
        phase::VEHICLE_PROXY => "VEHICLE_PROXY",
        phase::VEHICLE_SEAT => "VEHICLE_SEAT",
        phase::COMBAT_HITS => "COMBAT_HITS",
        phase::COMBAT_APPLY => "COMBAT_APPLY",
        phase::WEAPONS => "WEAPONS",
        phase::REVIVE => "REVIVE",
        phase::WANTED => "WANTED",
        phase::CLOCK_HOLD => "CLOCK_HOLD",
        phase::STANCE => "STANCE",
        phase::INPUT_MUTE => "INPUT_MUTE",
        phase::ALLOC_PROBE => "ALLOC_PROBE",
        phase::WORLD_POP_SCAN => "WORLD_POP_SCAN",
        phase::WORLD_POP_MIRROR => "WORLD_POP_MIRROR",
        phase::WORLD_POP_POOL => "WORLD_POP_POOL",
        phase::WORLD_POP_IMPACT => "WORLD_POP_IMPACT",
        phase::BOT_CAMERA => "BOT_CAMERA",
        phase::HUD => "HUD",
        _ => "NONE",
    }
}

pub fn is_fatal_exception(code: u32) -> bool {
    matches!(
        code,
        EXC_BREAKPOINT | EXC_ACCESS_VIOLATION | EXC_ILLEGAL_INSTRUCTION | EXC_INT_DIVIDE_BY_ZERO | EXC_STACK_OVERFLOW
    )
}

pub fn exception_name(code: u32) -> &'static str {
    match code {
        EXC_BREAKPOINT => "EXCEPTION_BREAKPOINT",
        EXC_ACCESS_VIOLATION => "EXCEPTION_ACCESS_VIOLATION",
        EXC_ILLEGAL_INSTRUCTION => "EXCEPTION_ILLEGAL_INSTRUCTION",
        EXC_INT_DIVIDE_BY_ZERO => "EXCEPTION_INT_DIVIDE_BY_ZERO",
        EXC_STACK_OVERFLOW => "EXCEPTION_STACK_OVERFLOW",
        _ => "UNKNOWN_EXCEPTION",
    }
}

/// Plain snapshot of one breadcrumb entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Breadcrumb {
    pub ms_since_start: u32,
    pub phase: u16,
    pub native_hash: u64,
    pub arg0: u64,
}

struct AtomicBreadcrumb {
    ms_since_start: AtomicU32,
    phase: AtomicU16,
    native_hash: AtomicU64,
    arg0: AtomicU64,
}

impl AtomicBreadcrumb {
    const fn empty() -> AtomicBreadcrumb {
        AtomicBreadcrumb {
            ms_since_start: AtomicU32::new(0),
            phase: AtomicU16::new(0),
            native_hash: AtomicU64::new(0),
            arg0: AtomicU64::new(0),
        }
    }

    fn store(&self, c: Breadcrumb) {
        self.ms_since_start.store(c.ms_since_start, Ordering::Relaxed);
        self.phase.store(c.phase, Ordering::Relaxed);
        self.native_hash.store(c.native_hash, Ordering::Relaxed);
        self.arg0.store(c.arg0, Ordering::Relaxed);
    }

    fn load(&self) -> Breadcrumb {
        Breadcrumb {
            ms_since_start: self.ms_since_start.load(Ordering::Relaxed),
            phase: self.phase.load(Ordering::Relaxed),
            native_hash: self.native_hash.load(Ordering::Relaxed),
            arg0: self.arg0.load(Ordering::Relaxed),
        }
    }
}

/// Lock-free 64-entry breadcrumb ring buffer.
pub struct BreadcrumbRing {
    cursor: AtomicU32,
    slots: [AtomicBreadcrumb; RING_CAP],
}

impl Default for BreadcrumbRing {
    fn default() -> BreadcrumbRing {
        BreadcrumbRing::new()
    }
}

impl BreadcrumbRing {
    pub const fn new() -> BreadcrumbRing {
        BreadcrumbRing { cursor: AtomicU32::new(0), slots: [const { AtomicBreadcrumb::empty() }; RING_CAP] }
    }

    #[inline]
    pub fn push(&self, ms_since_start: u32, phase: u16, native_hash: u64, arg0: u64) {
        let idx = (self.cursor.fetch_add(1, Ordering::Relaxed) as usize) & RING_MASK;
        self.slots[idx].store(Breadcrumb { ms_since_start, phase, native_hash, arg0 });
    }

    /// Snapshots up to [`RING_CAP`] most recent entries in oldest-to-newest order (zero heap).
    pub fn snapshot(&self) -> ([Breadcrumb; RING_CAP], usize) {
        let total = self.cursor.load(Ordering::Acquire) as usize;
        let count = total.min(RING_CAP);
        let start = total.saturating_sub(count);
        let mut out = [Breadcrumb::default(); RING_CAP];
        for (i, dst) in out.iter_mut().take(count).enumerate() {
            *dst = self.slots[(start + i) & RING_MASK].load();
        }
        (out, count)
    }

    pub fn clear(&self) {
        self.cursor.store(0, Ordering::Release);
    }
}

static RING: BreadcrumbRing = BreadcrumbRing::new();
static ARMED: AtomicBool = AtomicBool::new(false);
static TITLE_BASE: AtomicUsize = AtomicUsize::new(0);
static TITLE_SIZE: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static DLL_BASE: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static DLL_SIZE: AtomicUsize = AtomicUsize::new(0);

/// Pushes a breadcrumb into the global lock-free ring buffer.
#[inline]
pub fn push(ms_since_start: u32, phase: u16, native_hash: u64, arg0: u64) {
    RING.push(ms_since_start, phase, native_hash, arg0);
}

/// Whether the Windows VEH crash handler has been registered.
pub fn is_armed() -> bool {
    ARMED.load(Ordering::Acquire)
}

/// Records the mapped title image bounds for exact RVA crash attribution.
pub fn set_title_image(base: usize, size: usize) {
    TITLE_BASE.store(base, Ordering::Release);
    TITLE_SIZE.store(size, Ordering::Release);
}

/// Fixed-capacity stack-allocated formatter (`core::fmt::Write`) — zero heap allocations.
pub struct StackBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> StackBuf<N> {
    pub const fn new() -> StackBuf<N> {
        StackBuf { buf: [0; N], len: 0 }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl<const N: usize> Default for StackBuf<N> {
    fn default() -> StackBuf<N> {
        StackBuf::new()
    }
}

impl<const N: usize> std::fmt::Write for StackBuf<N> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let avail = N.saturating_sub(self.len);
        let copy = s.len().min(avail);
        self.buf[self.len..self.len + copy].copy_from_slice(&s.as_bytes()[..copy]);
        self.len += copy;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrashInfo {
    pub code: u32,
    pub rip: usize,
    pub exception_addr: usize,
    pub title_base: usize,
    pub title_size: usize,
    pub dll_base: usize,
    pub dll_size: usize,
}

/// Resolves `addr` against the title image or `larp_coop.dll` image.
pub fn resolve_rva(addr: usize, title_base: usize, title_size: usize, dll_base: usize, dll_size: usize) -> (&'static str, usize) {
    if title_base != 0 && addr >= title_base && addr < title_base.saturating_add(title_size) {
        return ("title_1.0.2.1", addr - title_base);
    }
    if dll_base != 0 && addr >= dll_base && addr < dll_base.saturating_add(dll_size) {
        return ("larp_coop.dll", addr - dll_base);
    }
    ("external", addr)
}

/// Formats a complete forensic crash report into a fixed stack buffer (zero heap allocations).
pub fn format_crash_report<const N: usize>(out: &mut StackBuf<N>, info: &CrashInfo, crumbs: &[Breadcrumb]) {
    let (rip_mod, rip_rva) = resolve_rva(info.rip, info.title_base, info.title_size, info.dll_base, info.dll_size);
    let (exc_mod, exc_rva) = resolve_rva(info.exception_addr, info.title_base, info.title_size, info.dll_base, info.dll_size);
    let _ = writeln!(out, "==== larp-coop forensic crash report ====");
    let _ = writeln!(out, "dll_version   : {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(out, "exception     : {:#010x} ({})", info.code, exception_name(info.code));
    let _ = writeln!(out, "faulting_rip  : {:#018x} ({rip_mod}+{rip_rva:#x})", info.rip);
    let _ = writeln!(out, "exc_address   : {:#018x} ({exc_mod}+{exc_rva:#x})", info.exception_addr);
    let _ = writeln!(out, "title_image   : base={:#018x} size={:#x}", info.title_base, info.title_size);
    let _ = writeln!(out, "dll_image     : base={:#018x} size={:#x}", info.dll_base, info.dll_size);
    let _ = writeln!(out, "breadcrumbs   : {} most recent (oldest -> newest)", crumbs.len());
    for (idx, c) in crumbs.iter().enumerate() {
        let _ = writeln!(
            out,
            "  [{:02}] {:>8} ms  {:<15} native={:#018x} arg0={:#018x}",
            idx,
            c.ms_since_start,
            phase_name(c.phase),
            c.native_hash,
            c.arg0
        );
    }
}

#[cfg(windows)]
mod win_veh {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_ALWAYS, CreateFileA, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, FlushFileBuffers, WriteFile,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS};

    use super::{ARMED, CrashInfo, DLL_BASE, DLL_SIZE, RING, StackBuf, TITLE_BASE, TITLE_SIZE, format_crash_report, is_fatal_exception};

    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    static CRASH_WRITTEN: AtomicBool = AtomicBool::new(false);
    static mut CRASH_PATH: [u8; 512] = [0; 512];

    /// Registers the first-chance Vectored Exception Handler and records the crash log path.
    pub fn init(crash_log_path: &Path, dll_base: usize, dll_size: usize) -> bool {
        DLL_BASE.store(dll_base, Ordering::Release);
        DLL_SIZE.store(dll_size, Ordering::Release);

        let path_str = crash_log_path.to_string_lossy();
        let bytes = path_str.as_bytes();
        let len = bytes.len().min(511);
        // SAFETY: called once on the worker thread before registering the VEH handler.
        unsafe {
            let dst = std::ptr::addr_of_mut!(CRASH_PATH) as *mut u8;
            std::ptr::write_bytes(dst, 0, 512);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, len);
        }

        // SAFETY: `veh_handler` has `extern "system"` ABI and performs no heap allocations.
        let handle = unsafe { AddVectoredExceptionHandler(1, Some(veh_handler)) };
        let ok = !handle.is_null();
        ARMED.store(ok, Ordering::Release);
        ok
    }

    unsafe extern "system" fn veh_handler(ep: *mut EXCEPTION_POINTERS) -> i32 {
        if ep.is_null() {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // SAFETY: `ep` is provided by Windows SEH/VEH dispatcher.
        let (code, exc_addr, rip) = unsafe {
            let rec = (*ep).ExceptionRecord;
            let ctx = (*ep).ContextRecord;
            if rec.is_null() || ctx.is_null() {
                return EXCEPTION_CONTINUE_SEARCH;
            }
            ((*rec).ExceptionCode as u32, (*rec).ExceptionAddress as usize, (*ctx).Rip as usize)
        };
        if !is_fatal_exception(code) {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // Guard against recursive exceptions or double writes.
        if CRASH_WRITTEN.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).is_err() {
            return EXCEPTION_CONTINUE_SEARCH;
        }

        let (crumbs, count) = RING.snapshot();
        let info = CrashInfo {
            code,
            rip,
            exception_addr: exc_addr,
            title_base: TITLE_BASE.load(Ordering::Acquire),
            title_size: TITLE_SIZE.load(Ordering::Acquire),
            dll_base: DLL_BASE.load(Ordering::Acquire),
            dll_size: DLL_SIZE.load(Ordering::Acquire),
        };
        let mut stack = StackBuf::<8192>::new();
        format_crash_report(&mut stack, &info, &crumbs[..count]);
        let payload = stack.as_bytes();

        // SAFETY: raw Win32 file I/O using static path and stack buffer (zero heap allocations).
        unsafe {
            let path_ptr = std::ptr::addr_of!(CRASH_PATH) as *const u8;
            if *path_ptr != 0 {
                let h = CreateFileA(
                    path_ptr,
                    GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    CREATE_ALWAYS,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                );
                if h != INVALID_HANDLE_VALUE {
                    let mut written = 0u32;
                    WriteFile(h, payload.as_ptr(), payload.len() as u32, &mut written, std::ptr::null_mut());
                    FlushFileBuffers(h);
                    CloseHandle(h);
                }
            }
        }

        EXCEPTION_CONTINUE_SEARCH
    }
}

#[cfg(windows)]
pub use win_veh::init as init_veh;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_wraps_cleanly_and_preserves_64_most_recent_in_order() {
        let ring = BreadcrumbRing::new();
        for i in 0..100u32 {
            ring.push(i * 10, phase::NATIVE_CALL, 0xaaaa_0000 + u64::from(i), u64::from(i));
        }
        let (snap, count) = ring.snapshot();
        assert_eq!(count, RING_CAP);
        assert_eq!(snap[0].ms_since_start, 360);
        assert_eq!(snap[0].native_hash, 0xaaaa_0000 + 36);
        assert_eq!(snap[RING_CAP - 1].ms_since_start, 990);
        assert_eq!(snap[RING_CAP - 1].arg0, 99);
        ring.clear();
        assert_eq!(ring.snapshot().1, 0);
    }

    #[test]
    fn fatal_exception_filter_matches_expected_codes_only() {
        assert!(is_fatal_exception(EXC_BREAKPOINT));
        assert!(is_fatal_exception(EXC_ACCESS_VIOLATION));
        assert!(is_fatal_exception(EXC_ILLEGAL_INSTRUCTION));
        assert!(is_fatal_exception(EXC_INT_DIVIDE_BY_ZERO));
        assert!(is_fatal_exception(EXC_STACK_OVERFLOW));
        assert!(!is_fatal_exception(0xE06D_7363), "C++ EH exception is non-fatal");
        assert!(!is_fatal_exception(0x406D_1388), "SetThreadName exception is non-fatal");
    }

    #[test]
    fn crash_report_formats_rvas_and_breadcrumbs_on_stack_without_heap() {
        let info = CrashInfo {
            code: EXC_BREAKPOINT,
            rip: 0x7ff7_0000_0000 + 0x3c1_4600,
            exception_addr: 0x7ff7_0000_0000 + 0x3c1_4600,
            title_base: 0x7ff7_0000_0000,
            title_size: 0x0b06_d000,
            dll_base: 0x7ff8_1000_0000,
            dll_size: 0x0010_0000,
        };
        let crumbs = [
            Breadcrumb { ms_since_start: 1200, phase: phase::AVATAR_UPDATE, native_hash: 0, arg0: 2 },
            Breadcrumb { ms_since_start: 1201, phase: phase::NATIVE_CALL, native_hash: 0x12b7_f8d1_6461_1ce5, arg0: 0xdead },
        ];
        let mut buf = StackBuf::<4096>::new();
        format_crash_report(&mut buf, &info, &crumbs);
        let text = std::str::from_utf8(buf.as_bytes()).unwrap();
        assert!(text.contains(env!("CARGO_PKG_VERSION")));
        assert!(text.contains("EXCEPTION_BREAKPOINT"));
        assert!(text.contains("title_1.0.2.1+0x3c14600"));
        assert!(text.contains("AVATAR_UPDATE"));
        assert!(text.contains("0x12b7f8d164611ce5"));

        assert_eq!(resolve_rva(0x7ff8_1000_1234, info.title_base, info.title_size, info.dll_base, info.dll_size), ("larp_coop.dll", 0x1234));
        assert_eq!(resolve_rva(0x1234, info.title_base, info.title_size, info.dll_base, info.dll_size), ("external", 0x1234));
    }
}
