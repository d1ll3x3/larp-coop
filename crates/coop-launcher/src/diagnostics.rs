//! 1-click diagnostic log bundler for `coop-launcher` v2.
//!
//! Collects everything needed to diagnose a co-op session or crash into a single
//! standard `.zip` archive (pure-Rust Store ZIP with IEEE CRC-32, zero external
//! dependencies):
//! - `summary.txt`: launcher version, OS/arch, DLL status, sanitized config
//!   (`secret` is ALWAYS redacted).
//! - `ipc-status.txt`: live v23 IPC telemetry bar + full status snapshot.
//! - `session.log`: captured `coop-server` + `coop-client` launcher console output.
//! - `server.log`: dedicated `coop-server` log file (when present).
//! - `client.log`: `coop-client` log file (when present).
//! - `larp-coop.log`: DLL log tail (up to 512 KiB).
//! - `larp-coop-crash.log`: Phase 0 forensic VEH crash report (when present).
//! - `extra/<name>`: any additional `.log` or crash `.txt` files found in the
//!   `larp` folder or its `logs/` directory (up to 512 KiB each, max 8 files).

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::LauncherConfig;
use crate::ipc_watch::LiveStatus;
use crate::mod_files::{self, CRASH_LOG_NAME, DllStatus};
use crate::updater::CURRENT_VERSION;

const MAX_LOG_BYTES: usize = 512 * 1024;
const MAX_EXTRA_FILES: usize = 8;

pub const NEW_ISSUE_BASE_URL: &str = "https://github.com/d1ll3x3/larp-coop/issues/new";

pub struct BundleInput<'a> {
    pub launcher_dir: &'a Path,
    pub larp_folder: &'a Path,
    pub cfg: &'a LauncherConfig,
    pub dll_status: &'a DllStatus,
    pub ipc_status: &'a LiveStatus,
    pub ipc_path: &'a Path,
    pub session_logs: &'a str,
    pub server_log_path: Option<&'a Path>,
    pub client_log_path: Option<&'a Path>,
}

#[derive(Debug, Clone)]
pub struct BundleResult {
    pub zip_path: PathBuf,
    pub files_included: usize,
    pub clipboard_summary: String,
}

/// Builds and writes `larp-coop-logs-<unix>.zip` inside `launcher_dir` (falling
/// back to the system temp directory if `launcher_dir` is read-only).
pub fn export_log_bundle(input: &BundleInput<'_>) -> Result<BundleResult, String> {
    let entries = collect_entries(input);
    let files_included = entries.len();
    let zip_bytes = build_store_zip(&entries);

    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let filename = format!("larp-coop-logs-{ts}.zip");
    let primary = input.launcher_dir.join(&filename);
    let zip_path = if fs::write(&primary, &zip_bytes).is_ok() {
        primary
    } else {
        let fallback = std::env::temp_dir().join(&filename);
        fs::write(&fallback, &zip_bytes).map_err(|e| format!("Could not write log archive: {e}"))?;
        fallback
    };

    let clipboard_summary = format!(
        "larp-coop v{CURRENT_VERSION} ({}/{}) | mode={:?} | {} | archive={}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        input.cfg.mode,
        crate::ipc_watch::telemetry_bar_line(input.ipc_status),
        zip_path.display(),
    );

    Ok(BundleResult { zip_path, files_included, clipboard_summary })
}

/// Builds a pre-filled GitHub new-issue URL for quick bug reporting.
pub fn build_issue_url(cfg: &LauncherConfig, st: &LiveStatus, zip_name: Option<&str>) -> String {
    let title = format!("Bug report (v{CURRENT_VERSION}, {})", std::env::consts::OS);
    let attach_note = match zip_name {
        Some(name) => format!("Attached log bundle: `{name}` (drag & drop it here)\n\n"),
        None => "Click **Export Logs** in the launcher and drag & drop the `.zip` archive here.\n\n".to_owned(),
    };
    let body = format!(
        "{attach_note}\
         ### Environment\n\
         - Launcher: `v{CURRENT_VERSION}` ({os}/{arch})\n\
         - Mode: `{mode:?}` (Role: `{role:?}`)\n\
         - Telemetry: `{telemetry}` (game_live={gl}, attach={att:?})\n\n\
         ### What happened\n\
         1. ...\n",
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        mode = cfg.mode,
        role = cfg.role,
        telemetry = crate::ipc_watch::telemetry_bar_line(st),
        gl = st.game_live,
        att = st.attach_state,
    );
    format!("{NEW_ISSUE_BASE_URL}?title={}&body={}", url_encode(&title), url_encode(&body))
}

/// Reveals the exported `.zip` file in the OS file manager (non-blocking).
pub fn reveal_file(path: &Path) {
    #[cfg(windows)]
    {
        let arg = format!("/select,\"{}\"", path.display());
        let _ = Command::new("explorer.exe")
            .arg(arg)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let dir = path.parent().unwrap_or(path);
        let _ = Command::new("xdg-open")
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

/// Opens a URL in the user's default web browser (non-blocking).
pub fn open_url(url: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("cmd.exe")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

/// Redacts the session secret (if non-empty) and common secret INI lines so
/// exported logs never leak credentials.
pub fn redact_secrets(text: &str, secret: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("secret=") {
            out.push_str("secret=<REDACTED>\n");
        } else {
            out.push_str(line);
        }
    }
    let s = secret.trim();
    if s.len() >= 3 {
        out = out.replace(s, "<REDACTED>");
    }
    out
}

fn push_first_existing(
    out: &mut Vec<(String, Vec<u8>)>,
    seen: &mut HashSet<PathBuf>,
    zip_name: &str,
    candidates: &[Option<PathBuf>],
    secret: &str,
) {
    for cand in candidates.iter().flatten() {
        if cand.is_file()
            && let Ok(bytes) = read_tail_bytes(cand, MAX_LOG_BYTES)
        {
            let canon = fs::canonicalize(cand).unwrap_or_else(|_| cand.clone());
            seen.insert(canon);
            let clean = redact_secrets(&String::from_utf8_lossy(&bytes), secret);
            out.push((zip_name.to_owned(), clean.into_bytes()));
            break;
        }
    }
}

fn collect_entries(input: &BundleInput<'_>) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    let secret = input.cfg.secret.trim();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();

    // 1. summary.txt (version, OS, DLL status, conflicting mods, sanitized config).
    let mut cfg_copy = input.cfg.clone();
    if !cfg_copy.secret.trim().is_empty() {
        cfg_copy.secret = "<REDACTED>".to_owned();
    }
    let conflicts: Vec<String> = crate::mod_files::find_conflicting_mods(input.larp_folder)
        .into_iter()
        .map(|p| redact_secrets(&p.display().to_string(), secret))
        .collect();
    let summary = format!(
        "larp-coop v2 diagnostic bundle\n\
         version: {CURRENT_VERSION}\n\
         os: {} ({})\n\
         ipc_path: {}\n\
         dll_status: {:?}\n\
         conflicting_mods: {:?}\n\n\
         [sanitized config]\n\
         {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        input.ipc_path.display(),
        input.dll_status,
        conflicts,
        redact_secrets(&cfg_copy.to_ini(), secret),
    );
    out.push(("summary.txt".into(), summary.into_bytes()));

    // 2. ipc-status.txt (live v2 telemetry bar + full snapshot).
    let bar = crate::ipc_watch::telemetry_bar_line(input.ipc_status);
    let ipc_txt = format!("{bar}\n\n{:#?}\n", input.ipc_status);
    out.push(("ipc-status.txt".into(), redact_secrets(&ipc_txt, secret).into_bytes()));

    // 3. session.log (captured launcher/server/client stdout/stderr).
    let session_clean = if input.session_logs.is_empty() {
        "(no server/client output captured in this launcher session)\n".to_owned()
    } else {
        redact_secrets(input.session_logs, secret)
    };
    out.push(("session.log".into(), session_clean.into_bytes()));

    // 4. Dedicated `server.log` and `client.log` when present.
    push_first_existing(
        &mut out,
        &mut seen_paths,
        "server.log",
        &[
            input.server_log_path.map(Path::to_path_buf),
            Some(input.launcher_dir.join("server.log")),
        ],
        secret,
    );
    push_first_existing(
        &mut out,
        &mut seen_paths,
        "client.log",
        &[
            input.client_log_path.map(Path::to_path_buf),
            Some(input.launcher_dir.join("client.log")),
        ],
        secret,
    );

    let has_larp = !input.larp_folder.as_os_str().is_empty() && input.larp_folder.is_dir();

    // 5. Primary mod DLL log (`larp-coop.log`).
    push_first_existing(
        &mut out,
        &mut seen_paths,
        "larp-coop.log",
        &[
            has_larp.then(|| mod_files::resolve_game_log(input.larp_folder)),
            has_larp.then(|| mod_files::resolve_mods_dir(input.larp_folder).join("larp-coop.log")),
            Some(input.launcher_dir.join("mods").join("larp-coop.log")),
            Some(input.launcher_dir.join("larp-coop.log")),
        ],
        secret,
    );

    // 6. Phase 0 forensic VEH crash log (`larp-coop-crash.log`).
    push_first_existing(
        &mut out,
        &mut seen_paths,
        CRASH_LOG_NAME,
        &[
            has_larp.then(|| mod_files::resolve_crash_log(input.larp_folder)),
            has_larp.then(|| mod_files::resolve_mods_dir(input.larp_folder).join(CRASH_LOG_NAME)),
            has_larp.then(|| input.larp_folder.join("logs").join(CRASH_LOG_NAME)),
            Some(input.launcher_dir.join("mods").join(CRASH_LOG_NAME)),
            Some(input.launcher_dir.join(CRASH_LOG_NAME)),
        ],
        secret,
    );

    // 7. Additional game/crash logs from `<larp_folder>/logs/` and `<larp_folder>/`.
    let mut extra_dirs = Vec::new();
    if has_larp {
        extra_dirs.push(input.larp_folder.join("logs"));
        extra_dirs.push(input.larp_folder.to_path_buf());
        extra_dirs.push(mod_files::resolve_mods_dir(input.larp_folder));
    }
    let mut extra_found: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for dir in extra_dirs {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            let lower = name.to_ascii_lowercase();
            let interesting = lower.ends_with(".log") || (lower.ends_with(".txt") && (lower.contains("crash") || lower.contains("error") || lower.contains("log")));
            if !interesting {
                continue;
            }
            let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !seen_paths.insert(canon) {
                continue;
            }
            let mtime = entry.metadata().and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH);
            extra_found.push((mtime, name.to_owned(), path));
        }
    }
    extra_found.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut used_names: HashSet<String> = HashSet::new();
    for (_, name, path) in extra_found.into_iter().take(MAX_EXTRA_FILES) {
        if let Ok(bytes) = read_tail_bytes(&path, MAX_LOG_BYTES) {
            let mut zip_name = format!("extra/{name}");
            let mut idx = 2usize;
            while !used_names.insert(zip_name.to_ascii_lowercase()) {
                zip_name = format!("extra/{idx}-{name}");
                idx += 1;
            }
            let clean = redact_secrets(&String::from_utf8_lossy(&bytes), secret);
            out.push((zip_name, clean.into_bytes()));
        }
    }

    out
}

fn read_tail_bytes(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let data = fs::read(path)?;
    if data.len() <= max_bytes {
        return Ok(data);
    }
    let mut tail = b"[... earlier lines truncated to last 512 KiB ...]\n".to_vec();
    tail.extend_from_slice(&data[data.len() - max_bytes..]);
    Ok(tail)
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            other => {
                use std::fmt::Write;
                let _ = write!(&mut out, "%{other:02X}");
            }
        }
    }
    out
}

// ---- pure-Rust Store ZIP writer with standard IEEE CRC-32 ----

/// Writes a valid standard PKZIP (method 0 / Store) archive in memory.
pub fn build_store_zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32(data);
        let size = data.len() as u32;
        let offset = out.len() as u32;

        // Local file header (30 bytes + name + data)
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x5821u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory file header (46 bytes + name)
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x5821u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central);

    // End of central directory record (22 bytes)
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("coop-diag-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn crc32_matches_standard_vector_and_zip_is_valid() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        let zip = build_store_zip(&[
            ("summary.txt".into(), b"hello world".to_vec()),
            ("larp-coop-crash.log".into(), b"crash report\n".to_vec()),
        ]);
        assert_eq!(&zip[0..4], b"PK\x03\x04");
        let eocd = zip.len() - 22;
        assert_eq!(&zip[eocd..eocd + 4], b"PK\x05\x06");
        assert_eq!(u16::from_le_bytes([zip[eocd + 8], zip[eocd + 9]]), 2);
    }

    #[test]
    fn export_bundles_server_log_and_veh_crash_log_and_redacts_secret() {
        let root = temp_dir("bundle");
        let larp = root.join("larp");
        let logs = larp.join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(logs.join("larp-coop.log"), b"[0.000] started with TopSecret123\n").unwrap();
        fs::write(logs.join("larp-coop-crash.log"), b"==== larp-coop forensic crash report ====\nEXCEPTION_BREAKPOINT\n").unwrap();
        let srv_log = root.join("server.log");
        fs::write(&srv_log, b"[coop-server] listening on 0.0.0.0:27060 secret=TopSecret123\n").unwrap();

        let cfg = LauncherConfig { secret: "TopSecret123".into(), ..LauncherConfig::default() };
        let st = LiveStatus::default();
        let res = export_log_bundle(&BundleInput {
            launcher_dir: &root,
            larp_folder: &larp,
            cfg: &cfg,
            dll_status: &DllStatus::NoLarpFolder,
            ipc_status: &st,
            ipc_path: Path::new("/tmp/v2.ipc"),
            session_logs: "[server] secret=TopSecret123 started\n",
            server_log_path: Some(&srv_log),
            client_log_path: None,
        })
        .unwrap();

        assert!(res.zip_path.is_file());
        assert_eq!(res.files_included, 6, "summary, ipc, session, server.log, larp-coop.log, larp-coop-crash.log");
        let raw = fs::read(&res.zip_path).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("TopSecret123"), "session secret must never appear in exported zip");
        assert!(text.contains("<REDACTED>"));
        assert!(text.contains("EXCEPTION_BREAKPOINT"));
        assert!(text.contains("server.log"));
        assert!(text.contains("larp-coop-crash.log"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn issue_url_encodes_version_and_zip_name() {
        let url = build_issue_url(&LauncherConfig::default(), &LiveStatus::default(), Some("larp-coop-logs-123.zip"));
        assert!(url.starts_with(NEW_ISSUE_BASE_URL));
        assert!(url.contains(CURRENT_VERSION));
        assert!(url.contains("larp-coop-logs-123.zip"));
    }
}
