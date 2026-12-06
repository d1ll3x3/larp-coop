//! `larp-coop.log`: one line per event, flushed at once (a crash loses nothing).

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

static FILE: Mutex<Option<File>> = Mutex::new(None);

pub fn init(path: &Path) {
    let file = std::fs::OpenOptions::new().create(true).append(true).open(path);
    let mut guard = FILE.lock().unwrap_or_else(|e| e.into_inner());
    match file {
        Ok(f) => *guard = Some(f),
        // Nowhere to write: the DLL works on silently.
        Err(_) => *guard = None,
    }
    drop(guard);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    line(format_args!("==== log opened at unix {stamp} ({}) ====", path.display()));
}

pub fn line(args: std::fmt::Arguments<'_>) {
    let text = format!("[{:>10.3}] {args}\r\n", super::clock_ms() / 1000.0);
    let mut guard = FILE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = guard.as_mut() {
        let _ = f.write_all(text.as_bytes());
        let _ = f.flush();
    }
}

macro_rules! log {
    ($($t:tt)*) => { $crate::win::log::line(format_args!($($t)*)) };
}
