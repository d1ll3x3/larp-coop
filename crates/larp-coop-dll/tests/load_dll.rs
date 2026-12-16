//! Loads the built `larp_coop.dll` with `LoadLibraryW`, as `larp.exe`'s
//! `mods::load_all()` does, in a process without the title (Windows or Wine).
#![cfg(windows)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use coop_ipc::{AttachState, Ipc};

#[test]
fn the_dll_loads_starts_its_worker_and_keeps_looking_without_touching_anything() {
    let deps = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    let dll = [deps.join("larp_coop.dll"), deps.parent().unwrap().join("larp_coop.dll")]
        .into_iter()
        .find(|p| p.is_file())
        .expect("larp_coop.dll built next to the tests");
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("load-dll");
    std::fs::create_dir_all(&dir).unwrap();
    let ipc_path = dir.join(format!("ipc-{}.bin", std::process::id()));
    let log_path = dir.join(format!("log-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&log_path);
    // SAFETY: test-process environment, set before the DLL's worker reads it.
    unsafe {
        std::env::set_var("LARP_COOP_IPC", &ipc_path);
        std::env::set_var("LARP_COOP_LOG", &log_path);
    }
    let wide: Vec<u16> = dll.as_os_str().to_string_lossy().encode_utf16().chain([0]).collect();
    let started = Instant::now();
    // SAFETY: loading our own DLL; DllMain only starts a thread.
    let module = unsafe { windows_sys::Win32::System::LibraryLoader::LoadLibraryW(wide.as_ptr()) };
    assert!(!module.is_null(), "LoadLibraryW failed");
    assert!(started.elapsed() < Duration::from_millis(500), "DllMain returned at once");

    // The worker maps the v27 IPC file, arms VEH crash guard, and keeps searching with a moving heartbeat.
    let deadline = Instant::now() + Duration::from_secs(10);
    let (mut first, mut later) = (None, None);
    while Instant::now() < deadline {
        if let Ok(ipc) = Ipc::open_existing(&ipc_path) {
            let h = ipc.header();
            if h.game_heartbeat > 0 {
                match first {
                    None => first = Some(h),
                    Some(f) if h.game_heartbeat > f.game_heartbeat + 2 => {
                        later = Some((h, ipc.read_local().expect("local snapshot")));
                        break;
                    }
                    _ => {}
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let (h, loc) = later.expect("heartbeat keeps moving");
    assert_eq!(h.magic, coop_ipc::MAGIC, "DLL must publish IPC v27 magic");
    assert_eq!(h.version, coop_ipc::VERSION, "DLL must publish IPC v27 version");
    assert_eq!(h.struct_size, coop_ipc::FILE_SIZE as u32, "DLL must publish exact IPC v27 size (309952 B)");
    assert_eq!(h.game_pid, std::process::id());
    assert_eq!(h.attach_state, AttachState::Searching, "no title here: still searching");
    assert!(h.veh_guard_armed, "VEH crash guard must be armed on DLL init");
    assert_eq!(loc.valid, 0);
    let log = std::fs::read_to_string(&log_path).expect("log written");
    assert!(log.contains("loaded in pid"), "{log}");
    assert!(log.contains("VEH crash guard: ARMED"), "{log}");
    assert!(log.contains("shared file"), "{log}");
    assert!(!log.contains("title found"), "{log}");
}
