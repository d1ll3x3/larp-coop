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
    // The worker maps the file and says it is searching, with a moving heartbeat.
    let deadline = Instant::now() + Duration::from_secs(10);
    let (mut first, mut later) = (None, None);
    while Instant::now() < deadline {
        if let Ok(ipc) = Ipc::open_existing(&ipc_path)
            && let Some(g) = ipc.read_game()
            && g.game_heartbeat > 0
        {
            match first {
                None => first = Some(g),
                Some(f) if g.game_heartbeat > f.game_heartbeat + 2 => {
                    later = Some(g);
                    break;
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let g = later.expect("heartbeat keeps moving");
    assert_eq!(g.game_pid, std::process::id());
    assert_eq!(AttachState::from_u32(g.attach_state), AttachState::Searching, "no title here: still searching");
    assert_eq!(g.local_valid, 0);
    let log = std::fs::read_to_string(&log_path).expect("log written");
    assert!(log.contains("loaded in pid"), "{log}");
    assert!(log.contains("shared file"), "{log}");
    assert!(!log.contains("title found"), "{log}");
}
