//! Win32-side tests: run with `cargo test --target x86_64-pc-windows-msvc`
//! under Wine (`test-wine.sh`) or on Windows. No game involved.

use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc};

use super::{mem, ride};
use crate::native::RIDES;
use crate::title::{self, PeInfo};

static WORK_RUNS: AtomicU64 = AtomicU64::new(0);

fn count_work() {
    WORK_RUNS.fetch_add(1, Ordering::Relaxed);
}

/// A command as the title has them, in memory of its own: writes 42 to the
/// first result cell, then the ride runs the work after it, paced.
#[test]
fn a_ridden_command_still_answers_and_the_work_runs_after_it_paced() {
    for (index, (_, head)) in RIDES.iter().enumerate() {
        let mut code = head.to_vec();
        // cmp dword [rcx+10h], 0 ; mov rsi, rcx ; mov rax, [rsi+8] ; mov qword [rax], 42
        code.extend([0x83, 0x79, 0x10, 0x00, 0x48, 0x89, 0xce, 0x48, 0x8b, 0x46, 0x08]);
        code.extend([0x48, 0xc7, 0x00, 0x2a, 0x00, 0x00, 0x00]);
        let room = *head.last().expect("a head");
        code.extend([0x48, 0x83, 0xc4, room]);
        if head.len() == 6 {
            code.push(0x5f);
        }
        code.extend([0x5e, 0xc3]);
        // SAFETY: fresh executable memory of this test's, called as the title calls a command.
        unsafe {
            let handler = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
            assert!(!handler.is_null());
            std::ptr::copy_nonoverlapping(code.as_ptr(), handler, code.len());
            let call = |handler: *mut u8| {
                let mut args = [0u64; 4];
                let mut results = [0u64; 4];
                let mut context = crate::native::Context { args: args.as_mut_ptr(), results: results.as_mut_ptr(), args_len: 0, results_len: 4 };
                let f: crate::native::Handler = std::mem::transmute(handler);
                f(&mut context);
                results[0]
            };
            assert_eq!(call(handler), 42, "the stand-in itself");
            ride::testing::ride_stand_in(index, handler, count_work).expect("diverted with others stopped");
            assert_eq!(*handler, 0xe9, "begins with the jump");
            std::thread::sleep(std::time::Duration::from_micros(ride::testing::pace_us() + 3_000));
            let before = WORK_RUNS.load(Ordering::Relaxed);
            assert_eq!(call(handler), 42, "ridden, still answers");
            assert_eq!(WORK_RUNS.load(Ordering::Relaxed), before + 1, "the work ran after it");
            assert_eq!(call(handler), 42);
            assert_eq!(WORK_RUNS.load(Ordering::Relaxed), before + 1, "paced");
            std::thread::sleep(std::time::Duration::from_micros(ride::testing::pace_us() + 3_000));
            assert_eq!(call(handler), 42);
            assert_eq!(WORK_RUNS.load(Ordering::Relaxed), before + 2);
        }
    }
}

#[test]
fn memory_is_checked_before_it_is_touched() {
    let block = [7u8; 64];
    assert!(mem::readable(block.as_ptr() as usize, 64));
    assert!(mem::allowed(block.as_ptr() as usize, 64, true));
    assert!(!mem::readable(0, 8));
    assert!(!mem::readable(0x1000, 8));
    assert_eq!(mem::read::<u8>(block.as_ptr() as usize + 3), Some(7));
    assert_eq!(mem::read::<u32>(8), None);
    let code = count_work as *const () as usize;
    assert!(mem::readable(code, 8));
    assert!(!mem::allowed(code, 8, true), "code is not writable");
}

#[test]
fn a_real_loaded_image_parses_and_is_not_taken_for_the_title() {
    // SAFETY: the running test executable's own image.
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    let head = mem::image_bytes(base, 0x1000, 0, 0x1000).expect("headers readable");
    let info = PeInfo::parse(&head).expect("PE64");
    assert!(!info.is_target_build());
    let text = info.section(".text").expect(".text");
    assert!(text.size > 0x1000);
    assert!(info.exception.0 != 0 && info.exception.1 >= 12, "{:?}", info.exception);
    let table = mem::image_bytes(base, info.size_of_image as usize, info.exception.0 as usize, info.exception.1 as usize).expect("exception directory");
    let functions = title::runtime_functions(&table);
    assert!(functions.len() > 100, "{} functions", functions.len());
    // SAFETY: our own mapped image.
    assert!(!unsafe { mem::is_title(base, info.size_of_image as usize) });
    // The search sweeps the whole process and finds nothing to ride.
    assert!(matches!(mem::find_title(), mem::Search::NotYet));
    // SAFETY: as above; the thread-count signature is not in this image.
    assert!(unsafe { mem::script_counter(base, info.size_of_image as usize, Some(&info)) }.is_err());
}

#[test]
fn a_page_near_any_image_is_found() {
    // SAFETY: the running executable's own image.
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    let page = ride::near(base, 0x10_0000).expect("a page") as usize;
    let distance = page.abs_diff(base);
    assert!(distance < (1 << 31), "{distance:#x}");
}

#[test]
fn user_pause_hook_suppresses_menu_pause_only_when_multiplayer_is_live() {
    let mut code = crate::layout::USER_PAUSE_HEAD.to_vec();
    // movzx eax, cl ; add eax, 0x7700 ; add rsp, 0x30 ; pop rbx ; pop rdi ; pop rsi ; ret
    code.extend([
        0x0f, 0xb6, 0xc1, 0x05, 0x00, 0x77, 0x00, 0x00, 0x48, 0x83, 0xc4, 0x30, 0x5b, 0x5f, 0x5e, 0xc3,
    ]);
    // SAFETY: fresh executable stand-in with `fwTimer::StartUserPause`'s exact 7-byte prologue.
    unsafe {
        let handler = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
        assert!(!handler.is_null());
        std::ptr::copy_nonoverlapping(code.as_ptr(), handler, code.len());
        let f: unsafe extern "system" fn(u8) -> usize = std::mem::transmute(handler);
        assert_eq!(f(1), 0x7701, "unhooked stand-in returns non-zero handle");
        assert!(ride::testing::user_pause_stand_in(handler), "diverted cleanly");
        assert_eq!(*handler, 0xe9, "begins with 5-byte rel32 jump");

        ride::set_mp_unpause_live(false);
        assert_eq!(f(1), 0x7701, "solo / offline passes UI pause through untouched");
        assert_eq!(f(2), 0x7702);

        ride::set_mp_unpause_live(true);
        assert_eq!(f(1), 0, "live multiplayer returns null handle for UI/focus pause mask 1");
        assert_eq!(f(2), 0x7702, "non-UI engine pause masks still pass through");
        ride::set_mp_unpause_live(false);
    }
}
