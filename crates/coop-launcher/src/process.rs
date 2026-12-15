//! Child-process supervision for `coop-server` and `coop-client`, plus optional
//! `larp` launching, live log capture, and clean termination on stop or exit.

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

const MAX_LOG_LINES: usize = 1000;

pub struct SpawnSpec {
    pub label: String,
    pub bin: PathBuf,
    pub args: Vec<String>,
}

struct ManagedChild {
    label: String,
    child: Child,
}

pub struct ProcessManager {
    children: Vec<ManagedChild>,
    logs: Arc<Mutex<VecDeque<String>>>,
    last_error: Option<String>,
    #[cfg(windows)]
    job: Option<WinJobObject>,
}

#[cfg(windows)]
struct WinJobObject(*mut std::ffi::c_void);

#[cfg(windows)]
impl WinJobObject {
    fn create() -> Option<WinJobObject> {
        #[repr(C)]
        struct JobObjectBasicLimitInfo {
            per_process_user_time_limit: i64,
            per_job_user_time_limit: i64,
            limit_flags: u32,
            minimum_working_set_size: usize,
            maximum_working_set_size: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }
        #[repr(C)]
        struct IoCounters {
            read_op: u64,
            write_op: u64,
            other_op: u64,
            read_xfer: u64,
            write_xfer: u64,
            other_xfer: u64,
        }
        #[repr(C)]
        struct JobObjectExtendedLimitInfo {
            basic: JobObjectBasicLimitInfo,
            io: IoCounters,
            process_memory_limit: usize,
            job_memory_limit: usize,
            peak_process_memory_used: usize,
            peak_job_memory_used: usize,
        }
        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
        unsafe extern "system" {
            fn CreateJobObjectW(attrs: *const std::ffi::c_void, name: *const u16) -> *mut std::ffi::c_void;
            fn SetInformationJobObject(
                job: *mut std::ffi::c_void,
                class: u32,
                info: *const std::ffi::c_void,
                len: u32,
            ) -> i32;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        // SAFETY: creating an anonymous Windows Job Object and configuring KILL_ON_JOB_CLOSE.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JobObjectExtendedLimitInfo = std::mem::zeroed();
            info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                (&raw const info).cast(),
                std::mem::size_of::<JobObjectExtendedLimitInfo>() as u32,
            );
            if ok == 0 {
                let _ = CloseHandle(job);
                return None;
            }
            Some(WinJobObject(job))
        }
    }

    fn assign(&self, child: &Child) {
        use std::os::windows::io::AsRawHandle;
        unsafe extern "system" {
            fn AssignProcessToJobObject(job: *mut std::ffi::c_void, proc: *mut std::ffi::c_void) -> i32;
        }
        // SAFETY: `self.0` is a valid job handle and `child.as_raw_handle()` is a live process handle.
        unsafe {
            let _ = AssignProcessToJobObject(self.0, child.as_raw_handle().cast());
        }
    }
}

#[cfg(windows)]
impl Drop for WinJobObject {
    fn drop(&mut self) {
        unsafe extern "system" {
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        if !self.0.is_null() {
            // SAFETY: valid handle created by `CreateJobObjectW`.
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

impl Default for ProcessManager {
    fn default() -> ProcessManager {
        ProcessManager {
            children: Vec::new(),
            logs: Arc::new(Mutex::new(VecDeque::with_capacity(256))),
            last_error: None,
            #[cfg(windows)]
            job: WinJobObject::create(),
        }
    }
}

impl Drop for ProcessManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn push_line(buf: &Arc<Mutex<VecDeque<String>>>, line: String) {
    let mut g = buf.lock().unwrap_or_else(|e| e.into_inner());
    if g.len() >= MAX_LOG_LINES {
        g.pop_front();
    }
    g.push_back(line);
}

fn spawn_pipe_reader<R: std::io::Read + Send + 'static>(reader: R, prefix: String, logs: Arc<Mutex<VecDeque<String>>>) {
    let _ = thread::Builder::new().name(format!("log-{prefix}")).spawn(move || {
        let br = BufReader::new(reader);
        for line in br.lines().map_while(Result::ok) {
            let trimmed = line.trim_end_matches('\r');
            if !trimmed.is_empty() {
                push_line(&logs, format!("[{prefix}] {trimmed}"));
            }
        }
    });
}

impl ProcessManager {
    pub fn is_running(&mut self) -> bool {
        self.poll();
        !self.children.is_empty()
    }

    pub fn has_label(&self, label: &str) -> bool {
        self.children.iter().any(|c| c.label == label)
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn clear_error(&mut self) {
        self.last_error = None;
    }

    pub fn append_info(&self, msg: &str) {
        push_line(&self.logs, format!("[launcher] {msg}"));
    }

    pub fn clear_logs(&self) {
        let mut g = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        g.clear();
    }

    pub fn logs_text(&self) -> String {
        let g = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = String::new();
        for line in g.iter() {
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    /// Reaps any exited children and records non-zero exits.
    pub fn poll(&mut self) {
        let mut i = 0;
        while i < self.children.len() {
            match self.children[i].child.try_wait() {
                Ok(Some(status)) => {
                    let done = self.children.remove(i);
                    let msg = format!("{} exited ({status})", done.label);
                    push_line(&self.logs, format!("[launcher] {msg}"));
                    if !status.success() {
                        self.last_error = Some(msg);
                    }
                }
                Ok(None) => i += 1,
                Err(e) => {
                    let done = self.children.remove(i);
                    let msg = format!("{} wait error: {e}", done.label);
                    push_line(&self.logs, format!("[launcher] {msg}"));
                    self.last_error = Some(msg);
                }
            }
        }
    }

    /// Starts one or more child processes (`coop-server` and/or `coop-client`).
    pub fn start_specs(&mut self, specs: &[SpawnSpec]) -> Result<(), String> {
        self.stop_all();
        self.last_error = None;

        for (idx, spec) in specs.iter().enumerate() {
            if idx > 0 {
                // Brief pause so local `coop-server` binds UDP before `coop-client` dials it.
                thread::sleep(std::time::Duration::from_millis(250));
            }
            let mut cmd = Command::new(&spec.bin);
            cmd.args(&spec.args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            let mut child = cmd.spawn().map_err(|e| {
                let msg = format!("failed to start {} ({}): {e}", spec.bin.display(), spec.label);
                self.last_error = Some(msg.clone());
                msg
            })?;
            #[cfg(windows)]
            if let Some(ref job) = self.job {
                job.assign(&child);
            }
            push_line(&self.logs, format!("[launcher] started {}: {} {}", spec.label, spec.bin.display(), redact_secret(&spec.args)));
            if let Some(out) = child.stdout.take() {
                spawn_pipe_reader(out, spec.label.clone(), Arc::clone(&self.logs));
            }
            if let Some(err) = child.stderr.take() {
                spawn_pipe_reader(err, spec.label.clone(), Arc::clone(&self.logs));
            }
            self.children.push(ManagedChild { label: spec.label.clone(), child });
        }
        Ok(())
    }

    /// Terminates every running child cleanly.
    pub fn stop_all(&mut self) {
        if self.children.is_empty() {
            return;
        }
        for mut mc in self.children.drain(..) {
            let _ = mc.child.kill();
            let _ = mc.child.wait();
            push_line(&self.logs, format!("[launcher] stopped {}", mc.label));
        }
    }
}

/// Launches the user's `larp` script or executable detached, passing the
/// co-op environment variables.
pub fn launch_game(entrypoint: &Path, work_dir: &Path, env_vars: &[(String, String)]) -> Result<(), String> {
    let mut cmd = {
        #[cfg(windows)]
        {
            let ext = entrypoint.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if ext == "cmd" || ext == "bat" {
                let mut c = Command::new("cmd");
                c.args(["/C", &entrypoint.to_string_lossy()]);
                c
            } else {
                Command::new(entrypoint)
            }
        }
        #[cfg(not(windows))]
        {
            let ext = entrypoint.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if ext == "sh" {
                let mut c = Command::new("bash");
                c.arg(entrypoint);
                c
            } else {
                Command::new(entrypoint)
            }
        }
    };
    cmd.current_dir(work_dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    for (k, v) in env_vars {
        cmd.env(k, v);
    }
    cmd.spawn().map(|_| ()).map_err(|e| format!("failed to launch {}: {e}", entrypoint.display()))
}

/// Reads the last `max_lines` lines of a log file for the UI log tabs.
pub fn read_log_tail(path: &Path, max_lines: usize, missing_hint: &str) -> String {
    match fs::read_to_string(path) {
        Ok(text) => {
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(max_lines);
            let mut out = lines[start..].join("\n");
            if !out.is_empty() {
                out.push('\n');
            }
            out
        }
        Err(_) => format!("{missing_hint}\n({})", path.display()),
    }
}

/// Redacts `--secret <value>` before printing the command line to the UI log.
fn redact_secret(args: &[String]) -> String {
    let mut out = Vec::with_capacity(args.len());
    let mut hide_next = false;
    for a in args {
        if hide_next {
            out.push("********".to_owned());
            hide_next = false;
        } else if a == "--secret" {
            out.push(a.clone());
            hide_next = true;
        } else {
            out.push(a.clone());
        }
    }
    out.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_secret_hides_only_the_secret_value() {
        let args: Vec<String> = ["--bind", "0.0.0.0:27060", "--secret", "top-secret", "--max-players", "4"]
            .into_iter()
            .map(String::from)
            .collect();
        let line = redact_secret(&args);
        assert!(line.contains("--secret ********"));
        assert!(!line.contains("top-secret"));
        assert!(line.contains("--max-players 4"));
    }
}
