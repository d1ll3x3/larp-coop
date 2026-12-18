//! Self-updater for `coop-launcher` using GitHub Releases
//! (`d1ll3x3/larp-coop`) with zero extra HTTP/TLS crates.
//!
//! - Uses OS-native tools (`curl` + `tar` on Linux; `curl.exe` / PowerShell +
//!   `Expand-Archive` on Windows) in a background thread so the UI never blocks.
//! - Verifies the downloaded archive against `PACKAGES-SHA256SUMS.txt` from the
//!   same release using a pure-Rust FIPS 180-4 SHA-256 implementation before
//!   extracting or replacing any file.
//! - Preserves user config (`larp-coop-launcher.ini`, `larp-coop-tune.txt`),
//!   updates `<larp_folder>/mods/larp_coop.dll` when already installed, and
//!   replaces + relaunches the running launcher cleanly on both Linux and Windows.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::config::CONFIG_FILE_NAME;
use crate::mod_files;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const RELEASES_API_URL: &str = "https://api.github.com/repos/d1ll3x3/larp-coop/releases/latest";
pub const RELEASES_LIST_API_URL: &str = "https://api.github.com/repos/d1ll3x3/larp-coop/releases?per_page=20";
pub const CHECKSUMS_ASSET: &str = "PACKAGES-SHA256SUMS.txt";

#[cfg(windows)]
pub const PLATFORM_ASSET: &str = "larp-coop-windows-x86_64.zip";
#[cfg(not(windows))]
pub const PLATFORM_ASSET: &str = "larp-coop-linux-x86_64.tar.gz";

#[cfg(windows)]
const LAUNCHER_EXE_NAME: &str = "coop-launcher.exe";
#[cfg(not(windows))]
const LAUNCHER_EXE_NAME: &str = "coop-launcher";

#[cfg(windows)]
const SERVER_EXE_NAME: &str = "coop-server.exe";
#[cfg(windows)]
const CLIENT_EXE_NAME: &str = "coop-client.exe";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub asset_name: String,
    pub asset_url: String,
    pub checksums_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        version: String,
    },
    Available(ReleaseInfo),
    Working {
        stage: String,
    },
    Restarting {
        version: String,
    },
    Error(String),
}

impl UpdateState {
    pub fn is_busy(&self) -> bool {
        matches!(self, UpdateState::Checking | UpdateState::Working { .. } | UpdateState::Restarting { .. })
    }
}

/// Shared handle polled by the egui UI loop without blocking.
#[derive(Clone, Default)]
pub struct Updater {
    state: Arc<Mutex<UpdateState>>,
}

impl Updater {
    pub fn state(&self) -> UpdateState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_error(&self, msg: impl Into<String>) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = UpdateState::Error(msg.into());
    }

    /// Queries GitHub Releases for the latest version on a worker thread.
    pub fn check_updates(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.is_busy() {
                return;
            }
            *st = UpdateState::Checking;
        }
        let target = Arc::clone(&self.state);
        let _ = thread::Builder::new().name("update-check".into()).spawn(move || {
            let include_pre = is_prerelease_version(CURRENT_VERSION);
            let url = if include_pre { RELEASES_LIST_API_URL } else { RELEASES_API_URL };
            let next = match check_latest_blocking(url, PLATFORM_ASSET, CURRENT_VERSION, include_pre) {
                Ok(Some(info)) => UpdateState::Available(info),
                Ok(None) => UpdateState::UpToDate { version: CURRENT_VERSION.to_owned() },
                Err(e) => UpdateState::Error(e),
            };
            *target.lock().unwrap_or_else(|e| e.into_inner()) = next;
        });
    }

    /// Downloads, verifies SHA-256, extracts, updates launcher + installed mod DLL,
    /// and triggers clean self-replacement + restart on a worker thread.
    pub fn start_update(&self, release: ReleaseInfo, launcher_dir: PathBuf, larp_folder: Option<PathBuf>) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.is_busy() {
                return;
            }
            *st = UpdateState::Working { stage: "Downloading & verifying...".into() };
        }
        let target = Arc::clone(&self.state);
        let _ = thread::Builder::new().name("update-apply".into()).spawn(move || {
            let set_stage = |msg: &str| {
                *target.lock().unwrap_or_else(|e| e.into_inner()) = UpdateState::Working { stage: msg.to_owned() };
            };
            match apply_update_blocking(&release, &launcher_dir, larp_folder.as_deref(), &set_stage) {
                Ok(()) => {
                    *target.lock().unwrap_or_else(|e| e.into_inner()) = UpdateState::Restarting { version: release.version };
                }
                Err(e) => {
                    *target.lock().unwrap_or_else(|e| e.into_inner()) = UpdateState::Error(e);
                }
            }
        });
    }
}

/// Returns `true` if `raw` carries a SemVer pre-release tag (e.g. `2.0.0-alpha.24`).
pub fn is_prerelease_version(raw: &str) -> bool {
    parse_semver_full(raw).is_some_and(|(_, pre)| !pre.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreId {
    Num(u64),
    Text(String),
}

impl Ord for PreId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (PreId::Num(a), PreId::Num(b)) => a.cmp(b),
            (PreId::Num(_), PreId::Text(_)) => Ordering::Less,
            (PreId::Text(_), PreId::Num(_)) => Ordering::Greater,
            (PreId::Text(a), PreId::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Parses a `major.minor.patch` semantic version string (with optional `v`/`V`
/// prefix and optional `-prerelease`/`+build` suffix).
#[cfg(test)]
pub fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    parse_semver_full(raw).map(|(core, _)| core)
}

fn parse_semver_full(raw: &str) -> Option<((u32, u32, u32), Vec<PreId>)> {
    let trimmed = raw.trim();
    let trimmed = trimmed.strip_prefix('v').or_else(|| trimmed.strip_prefix('V')).unwrap_or(trimmed);
    let no_build = trimmed.split('+').next()?;
    let (core, pre_raw) = match no_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (no_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let mut pre = Vec::new();
    if let Some(p) = pre_raw {
        if p.is_empty() {
            return None;
        }
        for seg in p.split('.') {
            if seg.is_empty() {
                return None;
            }
            if seg.bytes().all(|b| b.is_ascii_digit()) {
                pre.push(PreId::Num(seg.parse::<u64>().ok()?));
            } else {
                pre.push(PreId::Text(seg.to_ascii_lowercase()));
            }
        }
    }
    Some(((major, minor, patch), pre))
}

fn normalized_version(raw: &str) -> Option<String> {
    let ((maj, min, pat), pre) = parse_semver_full(raw)?;
    if pre.is_empty() {
        Some(format!("{maj}.{min}.{pat}"))
    } else {
        let trimmed = raw.trim();
        let trimmed = trimmed.strip_prefix('v').or_else(|| trimmed.strip_prefix('V')).unwrap_or(trimmed);
        let no_build = trimmed.split('+').next()?;
        let pre_str = no_build.split_once('-')?.1;
        Some(format!("{maj}.{min}.{pat}-{pre_str}"))
    }
}

/// Returns `true` when `candidate` is strictly newer than `current` (full SemVer 2.0
/// precedence: `2.0.0-alpha.25 > 2.0.0-alpha.24`, `2.0.0-alpha.10 > 2.0.0-alpha.9`,
/// and stable `2.0.0 > 2.0.0-alpha.25`).
pub fn is_newer(candidate: &str, current: &str) -> bool {
    use std::cmp::Ordering;
    let (Some((c_core, c_pre)), Some((cur_core, cur_pre))) = (parse_semver_full(candidate), parse_semver_full(current)) else {
        return false;
    };
    match c_core.cmp(&cur_core) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => match (c_pre.is_empty(), cur_pre.is_empty()) {
            (true, false) => true,
            (false, true) | (true, true) => false,
            (false, false) => c_pre > cur_pre,
        },
    }
}

/// Pure, zero-dependency parser for one GitHub Release JSON object.
/// Extracts `tag_name`, the platform archive download URL, and the
/// `PACKAGES-SHA256SUMS.txt` download URL.
pub fn parse_latest_release(json: &str, wanted_asset: &str) -> Result<ReleaseInfo, String> {
    let tag = extract_top_level_string(json, "tag_name").ok_or_else(|| "Release response missing tag_name.".to_owned())?;
    let version = normalized_version(&tag).ok_or_else(|| format!("Unrecognized release tag: {tag}"))?;

    let assets_slice = extract_top_level_array(json, "assets").ok_or_else(|| "Release response missing assets list.".to_owned())?;
    let mut asset_url: Option<String> = None;
    let mut checksums_url: Option<String> = None;

    for obj in iter_json_objects(assets_slice) {
        let Some(name) = extract_top_level_string(obj, "name") else { continue };
        let Some(url) = extract_top_level_string(obj, "browser_download_url") else { continue };
        if !url.starts_with("https://") {
            continue;
        }
        if name == wanted_asset {
            asset_url = Some(url);
        } else if name == CHECKSUMS_ASSET {
            checksums_url = Some(url);
        }
    }

    let asset_url = asset_url.ok_or_else(|| format!("Release {tag} does not include {wanted_asset}."))?;
    let checksums_url = checksums_url.ok_or_else(|| format!("Release {tag} does not include {CHECKSUMS_ASSET}."))?;
    Ok(ReleaseInfo { version, tag, asset_name: wanted_asset.to_owned(), asset_url, checksums_url })
}

/// Parses either a single GitHub Release object (`/releases/latest`) or a release list
/// array (`/releases?per_page=20`) and selects the highest SemVer release strictly newer
/// than `current` (honoring `include_prereleases` and skipping drafts).
pub fn parse_best_release(json: &str, wanted_asset: &str, current: &str, include_prereleases: bool) -> Result<Option<ReleaseInfo>, String> {
    let trimmed = json.trim_start();
    if trimmed.starts_with('{') {
        if extract_top_level_bool(trimmed, "draft") == Some(true) {
            return Ok(None);
        }
        if !include_prereleases && extract_top_level_bool(trimmed, "prerelease") == Some(true) {
            return Ok(None);
        }
        let info = parse_latest_release(trimmed, wanted_asset)?;
        return Ok(is_newer(&info.version, current).then_some(info));
    }
    if !trimmed.starts_with('[') {
        return Err("Unexpected GitHub Releases response.".to_owned());
    }

    let mut best: Option<ReleaseInfo> = None;
    for obj in iter_json_objects(trimmed) {
        if extract_top_level_bool(obj, "draft") == Some(true) {
            continue;
        }
        let is_pre = extract_top_level_bool(obj, "prerelease") == Some(true);
        if !include_prereleases && is_pre {
            continue;
        }
        let Ok(info) = parse_latest_release(obj, wanted_asset) else {
            continue;
        };
        if !include_prereleases && is_prerelease_version(&info.version) {
            continue;
        }
        if !is_newer(&info.version, current) {
            continue;
        }
        if best.as_ref().is_none_or(|b| is_newer(&info.version, &b.version)) {
            best = Some(info);
        }
    }
    Ok(best)
}

/// Extracts the expected lowercase 64-hex SHA-256 digest for `filename` from
/// `PACKAGES-SHA256SUMS.txt` (matches both bare filenames and `dist/<filename>`).
pub fn parse_sha256sums(text: &str, filename: &str) -> Option<String> {
    let want = filename.to_ascii_lowercase();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut split = line.split_whitespace();
        let hash = split.next()?;
        let rest = split.next()?.trim_start_matches('*');
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let base = rest.rsplit(['/', '\\']).next().unwrap_or(rest);
        if base.to_ascii_lowercase() == want {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Verifies that the file at `path` matches `expected_hex` (64-char SHA-256).
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), String> {
    let actual = sha256_file(path).map_err(|e| format!("Could not read downloaded file: {e}"))?;
    let expected = expected_hex.trim().to_ascii_lowercase();
    if actual != expected {
        return Err(format!("SHA-256 mismatch (expected {}, got {}).", &expected[..expected.len().min(16)], &actual[..16]));
    }
    Ok(())
}

/// Returns `true` for user-owned files in the launcher directory that must
/// never be overwritten by an update.
pub fn is_preserved_user_file(name: &str) -> bool {
    name.eq_ignore_ascii_case(CONFIG_FILE_NAME) || name.eq_ignore_ascii_case("larp-coop-tune.txt")
}

/// Returns `true` if `larp.exe` or `vodka.exe` appears to be running (either
/// detected via live IPC heartbeat or via OS process listing).
pub fn is_larp_running(ipc_game_live: bool) -> bool {
    if ipc_game_live {
        return true;
    }
    #[cfg(windows)]
    {
        for image in ["larp.exe", "vodka.exe"] {
            let mut cmd = hidden_command("tasklist");
            cmd.args(["/FI", &format!("IMAGENAME eq {image}"), "/NH"]);
            if let Ok(out) = cmd.output() {
                let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
                if text.contains(image) {
                    return true;
                }
            }
        }
        false
    }
    #[cfg(not(windows))]
    {
        // Inspect /proc/*/cmdline directly (no external binary required).
        let Ok(entries) = fs::read_dir("/proc") else { return false };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let Ok(bytes) = fs::read(entry.path().join("cmdline")) {
                let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
                if text.contains("larp.exe") || text.contains("vodka.exe") {
                    return true;
                }
            }
        }
        false
    }
}

fn check_latest_blocking(api_url: &str, asset: &str, current: &str, include_prereleases: bool) -> Result<Option<ReleaseInfo>, String> {
    let body = fetch_text(api_url)?;
    parse_best_release(&body, asset, current, include_prereleases)
}

fn apply_update_blocking(
    release: &ReleaseInfo,
    launcher_dir: &Path,
    larp_folder: Option<&Path>,
    set_stage: &dyn Fn(&str),
) -> Result<(), String> {
    if is_larp_running(false) {
        return Err("Close larp.exe first.".to_owned());
    }

    let work_dir = std::env::temp_dir().join(format!("larp-coop-update-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir).map_err(|e| format!("Could not create temp dir: {e}"))?;

    let archive_path = work_dir.join(&release.asset_name);
    let sums_path = work_dir.join(CHECKSUMS_ASSET);

    set_stage("Downloading checksums...");
    download_file(&release.checksums_url, &sums_path)?;
    let sums_text = fs::read_to_string(&sums_path).map_err(|e| format!("Could not read checksums: {e}"))?;
    let expected_sha = parse_sha256sums(&sums_text, &release.asset_name)
        .ok_or_else(|| format!("No SHA-256 entry for {} in {CHECKSUMS_ASSET}.", release.asset_name))?;

    set_stage(&format!("Downloading v{}...", release.version));
    download_file(&release.asset_url, &archive_path)?;

    set_stage("Verifying SHA-256...");
    verify_file_sha256(&archive_path, &expected_sha)?;

    set_stage("Extracting package...");
    let extract_dir = work_dir.join("extracted");
    fs::create_dir_all(&extract_dir).map_err(|e| format!("Could not create extract dir: {e}"))?;
    extract_archive(&archive_path, &extract_dir)?;

    let pkg_root = find_package_root(&extract_dir).ok_or_else(|| "Extracted package is missing expected files.".to_owned())?;

    set_stage("Installing update...");
    let skip_now: &[&str] = {
        #[cfg(windows)]
        {
            &[LAUNCHER_EXE_NAME, SERVER_EXE_NAME, CLIENT_EXE_NAME]
        }
        #[cfg(not(windows))]
        {
            &[LAUNCHER_EXE_NAME]
        }
    };
    copy_package_files(&pkg_root, launcher_dir, skip_now).map_err(|e| format!("Failed copying update files: {e}"))?;

    // Verify bundled mods/larp_coop.dll survived copy (catches Windows Defender quarantine immediately).
    let new_dll = pkg_root.join("mods").join(mod_files::DLL_NAME);
    if new_dll.is_file() {
        let bundled_dst = launcher_dir.join("mods").join(mod_files::DLL_NAME);
        if !bundled_dst.is_file() {
            return Err(
                "Updated launcher files, but mods/larp_coop.dll was removed immediately (add the launcher & mods folders to Windows Defender exclusions)."
                    .to_owned(),
            );
        }
        // Automatically update the game folder's installed DLL (across larp / amd / vodka layouts)
        // and clean up any stale duplicate copies in secondary mod scan folders.
        if let Some(larp) = larp_folder.filter(|p| !p.as_os_str().is_empty() && p.is_dir()) {
            mod_files::sync_installed_dlls(&new_dll, larp)
                .map_err(|e| format!("Updated launcher files, but could not update game DLL: {e}"))?;
        }
    }

    set_stage("Restarting launcher...");
    finish_self_replace(&pkg_root, launcher_dir, &work_dir)?;
    Ok(())
}

/// Finds the folder inside `extract_dir` containing the launcher package files
/// (either `extract_dir` itself for Windows zips, or a single top-level dir for
/// Linux tarballs).
pub fn find_package_root(extract_dir: &Path) -> Option<PathBuf> {
    if extract_dir.join("mods").is_dir() || extract_dir.join(LAUNCHER_EXE_NAME).is_file() {
        return Some(extract_dir.to_path_buf());
    }
    let entries: Vec<PathBuf> = fs::read_dir(extract_dir).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    entries.into_iter().find(|dir| dir.join("mods").is_dir() || dir.join(LAUNCHER_EXE_NAME).is_file())
}

/// Recursively copies package files from `src_root` into `dst_root`, skipping
/// user config files (`is_preserved_user_file`) and any top-level filenames in
/// `skip_top_level` (such as the currently running executable).
pub fn copy_package_files(src_root: &Path, dst_root: &Path, skip_top_level: &[&str]) -> io::Result<()> {
    copy_dir_inner(src_root, dst_root, skip_top_level, true)
}

fn copy_dir_inner(src: &Path, dst: &Path, skip_top_level: &[&str], top_level: bool) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if top_level && (is_preserved_user_file(&name_str) || skip_top_level.iter().any(|s| name_str.eq_ignore_ascii_case(s))) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if entry.file_type()?.is_dir() {
            copy_dir_inner(&from, &to, skip_top_level, false)?;
        } else {
            // Write via sibling temp + rename so open files on Linux stay atomic.
            let tmp = dst.join(format!(".{name_str}.upd"));
            fs::copy(&from, &tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = fs::metadata(&from) {
                    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(meta.permissions().mode()));
                }
            }
            if fs::rename(&tmp, &to).is_err() {
                let _ = fs::remove_file(&to);
                fs::rename(&tmp, &to)?;
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn finish_self_replace(pkg_root: &Path, launcher_dir: &Path, work_dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let new_launcher = pkg_root.join(LAUNCHER_EXE_NAME);
    if !new_launcher.is_file() {
        return Err(format!("Package missing {LAUNCHER_EXE_NAME}."));
    }
    let current_exe = std::env::current_exe().unwrap_or_else(|_| launcher_dir.join(LAUNCHER_EXE_NAME));
    let target_dir = current_exe.parent().unwrap_or(launcher_dir);
    let staged = target_dir.join(format!("{LAUNCHER_EXE_NAME}.new"));
    fs::copy(&new_launcher, &staged).map_err(|e| format!("Could not stage new launcher: {e}"))?;
    let _ = fs::set_permissions(&staged, fs::Permissions::from_mode(0o755));
    fs::rename(&staged, &current_exe).map_err(|e| format!("Could not replace launcher binary: {e}"))?;
    let _ = fs::remove_dir_all(work_dir);

    Command::new(&current_exe)
        .current_dir(target_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Updated on disk, but could not relaunch: {e}"))?;
    Ok(())
}

/// Removes any leftover `*.exe.old` files created during a previous Windows hot-rename update.
pub fn cleanup_old_binaries(launcher_dir: &Path) {
    for name in ["coop-launcher.exe.old", "coop-server.exe.old", "coop-client.exe.old"] {
        let p = launcher_dir.join(name);
        if p.exists() {
            let _ = fs::remove_file(&p);
        }
    }
}

#[cfg(windows)]
fn replace_exe_hot(src: &Path, dst: &Path) -> bool {
    if !src.is_file() {
        return true;
    }
    let old = dst.with_extension("exe.old");
    let _ = fs::remove_file(&old);
    if dst.exists() {
        // Windows allows renaming a running `.exe` in the same folder even while mapped.
        if fs::rename(dst, &old).is_err() {
            return false;
        }
    }
    if fs::copy(src, dst).is_ok() {
        true
    } else {
        // Roll back the rename if copying failed (e.g., AV interference) so the old binary stays intact.
        let _ = fs::rename(&old, dst);
        false
    }
}

#[cfg(windows)]
fn finish_self_replace(pkg_root: &Path, launcher_dir: &Path, work_dir: &Path) -> Result<(), String> {
    let new_launcher = pkg_root.join(LAUNCHER_EXE_NAME);
    if !new_launcher.is_file() {
        return Err(format!("Package missing {LAUNCHER_EXE_NAME}."));
    }
    let current_exe = std::env::current_exe().unwrap_or_else(|_| launcher_dir.join(LAUNCHER_EXE_NAME));
    let target_dir = current_exe.parent().unwrap_or(launcher_dir);
    let new_server = pkg_root.join(SERVER_EXE_NAME);
    let dst_server = target_dir.join(SERVER_EXE_NAME);
    let new_client = pkg_root.join(CLIENT_EXE_NAME);
    let dst_client = target_dir.join(CLIENT_EXE_NAME);

    // Hot-rename and replace executables right now while running (Windows permits renaming a mapped
    // `.exe` in place); any binary that could not be replaced yet is retried by the helper `.cmd`.
    let mut pending: Vec<(&Path, &Path)> = Vec::new();
    if !replace_exe_hot(&new_launcher, &current_exe) {
        pending.push((&new_launcher, &current_exe));
    }
    if new_server.is_file() && !replace_exe_hot(&new_server, &dst_server) {
        pending.push((&new_server, &dst_server));
    }
    if new_client.is_file() && !replace_exe_hot(&new_client, &dst_client) {
        pending.push((&new_client, &dst_client));
    }
    let pid = std::process::id();

    let script_path = std::env::temp_dir().join(format!("larp-coop-apply-{pid}.cmd"));
    let script = build_windows_update_script(pid, target_dir, &current_exe, &pending, work_dir);
    fs::write(&script_path, script).map_err(|e| format!("Could not write updater script: {e}"))?;

    let mut cmd = hidden_command("cmd.exe");
    cmd.args(["/C", &script_path.to_string_lossy()]);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.spawn().map_err(|e| format!("Could not start updater script: {e}"))?;
    Ok(())
}

/// Builds the Windows self-replacement `.cmd` script (also unit-tested on Linux).
///
/// Uses UTF-8 (`chcp 65001`), `ping` instead of `timeout` (because `timeout` fails
/// immediately under `Stdio::null()`), retry loops with rename-aside fallback for any
/// pending locked executables, working-directory preservation on relaunch (`/D`), and
/// clean `.exe.old` / temp cleanup.
#[cfg(any(windows, test))]
pub fn build_windows_update_script(
    pid: u32,
    target_dir: &Path,
    target_launcher: &Path,
    pending_pairs: &[(&Path, &Path)],
    work_dir: &Path,
) -> String {
    let mut s = String::new();
    s.push_str("@echo off\r\n");
    s.push_str("setlocal enableextensions\r\n");
    s.push_str("chcp 65001 >nul 2>&1\r\n");
    s.push_str(&format!(
        "set \"LOG={}\\update-last.log\"\r\n\
         set /a WAITS=0\r\n\
         :wait_loop\r\n\
         tasklist /FI \"PID eq {pid}\" /NH 2>nul | find \"{pid}\" >nul\r\n\
         if not errorlevel 1 (\r\n\
           set /a WAITS+=1\r\n\
           if !WAITS! GEQ 30 goto after_wait\r\n\
           ping -n 2 127.0.0.1 >nul\r\n\
           goto wait_loop\r\n\
         )\r\n\
         :after_wait\r\n\
         ping -n 2 127.0.0.1 >nul\r\n",
        target_dir.display()
    ));
    // Note: enabledelayedexpansion so `!WAITS!` and `!TRIES!` evaluate inside parenthesized blocks.
    s = s.replacen("setlocal enableextensions\r\n", "setlocal enableextensions enabledelayedexpansion\r\n", 1);

    for (src_b, dst_b) in pending_pairs {
        s.push_str(&format!("call :copy_retry \"{}\" \"{}\"\r\n", src_b.display(), dst_b.display()));
    }
    s.push_str(&format!("del /F /Q \"{}\\coop-launcher.exe.old\" >nul 2>&1\r\n", target_dir.display()));
    s.push_str(&format!("del /F /Q \"{}\\coop-server.exe.old\" >nul 2>&1\r\n", target_dir.display()));
    s.push_str(&format!("del /F /Q \"{}\\coop-client.exe.old\" >nul 2>&1\r\n", target_dir.display()));
    s.push_str(&format!("start \"\" /D \"{}\" \"{}\"\r\n", target_dir.display(), target_launcher.display()));
    s.push_str(&format!("rmdir /S /Q \"{}\" >nul 2>&1\r\n", work_dir.display()));
    s.push_str("del /F /Q \"%~f0\" >nul 2>&1\r\n");
    s.push_str("exit /b 0\r\n");
    s.push_str(
        "\r\n:copy_retry\r\n\
         set \"SRC=%~1\"\r\n\
         set \"DST=%~2\"\r\n\
         set /a TRIES=0\r\n\
         :copy_try\r\n\
         copy /Y \"%SRC%\" \"%DST%\" >nul 2>&1\r\n\
         if not errorlevel 1 exit /b 0\r\n\
         move /Y \"%DST%\" \"%DST%.old\" >nul 2>&1\r\n\
         copy /Y \"%SRC%\" \"%DST%\" >nul 2>&1\r\n\
         if not errorlevel 1 exit /b 0\r\n\
         set /a TRIES+=1\r\n\
         if !TRIES! GEQ 25 (\r\n\
           echo Failed to replace %DST% after 25 retries>>\"%LOG%\"\r\n\
           exit /b 1\r\n\
         )\r\n\
         ping -n 2 127.0.0.1 >nul\r\n\
         goto copy_try\r\n",
    );
    s
}

#[cfg(windows)]
fn hidden_command(program: &str) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(not(windows))]
fn hidden_command(program: &str) -> Command {
    Command::new(program)
}

fn fetch_text(url: &str) -> Result<String, String> {
    let ua = format!("larp-coop-launcher/{CURRENT_VERSION}");
    #[cfg(windows)]
    let curl_bin = "curl.exe";
    #[cfg(not(windows))]
    let curl_bin = "curl";

    let out = hidden_command(curl_bin)
        .args(["-fsSL", "--connect-timeout", "10", "--max-time", "20", "-H", "Accept: application/vnd.github+json", "-A", &ua, url])
        .output();

    if let Ok(out) = out {
        if out.status.success() {
            return String::from_utf8(out.stdout).map_err(|_| "Response was not valid UTF-8.".to_owned());
        }
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        #[cfg(not(windows))]
        return Err(if err.is_empty() { format!("curl failed ({})", out.status) } else { err });
        #[cfg(windows)]
        {
            let _ = err;
        }
    }

    #[cfg(windows)]
    {
        let ps_cmd = format!(
            "$ProgressPreference='SilentlyContinue'; (Invoke-WebRequest -UseBasicParsing -Headers @{{'User-Agent'='{ua}';'Accept'='application/vnd.github+json'}} -Uri '{url}').Content"
        );
        let out = hidden_command("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
            .output()
            .map_err(|e| format!("Could not run curl.exe or powershell.exe: {e}"))?;
        if out.status.success() {
            return String::from_utf8(out.stdout).map_err(|_| "Response was not valid UTF-8.".to_owned());
        }
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(if err.is_empty() { format!("Update request failed ({})", out.status) } else { err })
    }
    #[cfg(not(windows))]
    {
        Err("curl not found in PATH.".to_owned())
    }
}

fn download_file(url: &str, dest: &Path) -> Result<(), String> {
    let ua = format!("larp-coop-launcher/{CURRENT_VERSION}");
    #[cfg(windows)]
    let curl_bin = "curl.exe";
    #[cfg(not(windows))]
    let curl_bin = "curl";

    let dest_str = dest.to_string_lossy().into_owned();
    let out = hidden_command(curl_bin)
        .args(["-fsSL", "--connect-timeout", "15", "--max-time", "180", "-A", &ua, "-o", &dest_str, url])
        .output();

    if let Ok(out) = out {
        if out.status.success() && dest.is_file() {
            return Ok(());
        }
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        #[cfg(not(windows))]
        return Err(if err.is_empty() { format!("Download failed ({})", out.status) } else { err });
        #[cfg(windows)]
        {
            let _ = err;
        }
    }

    #[cfg(windows)]
    {
        let ps_cmd = format!(
            "$ProgressPreference='SilentlyContinue'; Invoke-WebRequest -UseBasicParsing -Headers @{{'User-Agent'='{ua}'}} -Uri '{url}' -OutFile '{}'",
            dest_str.replace('\'', "''")
        );
        let out = hidden_command("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
            .output()
            .map_err(|e| format!("Download failed: {e}"))?;
        if out.status.success() && dest.is_file() {
            return Ok(());
        }
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(if err.is_empty() { format!("Download failed ({})", out.status) } else { err })
    }
    #[cfg(not(windows))]
    {
        Err("curl not found in PATH.".to_owned())
    }
}

fn extract_archive(archive: &Path, dest: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        // Prefer built-in Windows 10/11 `tar.exe` (fast, zero PowerShell policy issues);
        // fall back to PowerShell `Expand-Archive` if `tar.exe` is unavailable.
        if let Ok(out) = hidden_command("tar.exe")
            .args(["-xf", &archive.to_string_lossy(), "-C", &dest.to_string_lossy()])
            .output()
            && out.status.success()
        {
            return Ok(());
        }
        let ps_cmd = format!(
            "$ProgressPreference='SilentlyContinue'; Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
            archive.to_string_lossy().replace('\'', "''"),
            dest.to_string_lossy().replace('\'', "''"),
        );
        let out = hidden_command("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
            .output()
            .map_err(|e| format!("Could not run Expand-Archive: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(if err.is_empty() { format!("Expand-Archive failed ({})", out.status) } else { err })
        }
    }
    #[cfg(not(windows))]
    {
        let out = hidden_command("tar")
            .args(["-xzf", &archive.to_string_lossy(), "-C", &dest.to_string_lossy()])
            .output()
            .map_err(|e| format!("Could not run tar: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(if err.is_empty() { format!("tar failed ({})", out.status) } else { err })
        }
    }
}

// ---- minimal, strict JSON helpers (zero serde) ----

/// Extracts a top-level boolean value for `key` from a JSON object slice.
fn extract_top_level_bool(obj: &str, key: &str) -> Option<bool> {
    let bytes = obj.as_bytes();
    let mut i = skip_ws(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        i = skip_ws(bytes, i);
        if i >= bytes.len() || bytes[i] == b'}' {
            return None;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        let (k, next) = parse_json_string(bytes, i)?;
        i = skip_ws(bytes, next);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(bytes, i + 1);
        let end = skip_json_value(bytes, i)?;
        if k == key {
            return match &obj[i..end] {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            };
        }
        i = end;
    }
}

/// Extracts a top-level string value for `key` from a JSON object slice.
fn extract_top_level_string(obj: &str, key: &str) -> Option<String> {
    let bytes = obj.as_bytes();
    let mut i = skip_ws(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        i = skip_ws(bytes, i);
        if i >= bytes.len() || bytes[i] == b'}' {
            return None;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        let (k, next) = parse_json_string(bytes, i)?;
        i = skip_ws(bytes, next);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(bytes, i + 1);
        if k == key {
            if bytes.get(i) == Some(&b'"') {
                return parse_json_string(bytes, i).map(|(v, _)| v);
            }
            return None;
        }
        i = skip_json_value(bytes, i)?;
    }
}

/// Extracts the raw slice `[...]` of a top-level array value for `key`.
fn extract_top_level_array<'a>(obj: &'a str, key: &str) -> Option<&'a str> {
    let bytes = obj.as_bytes();
    let mut i = skip_ws(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        i = skip_ws(bytes, i);
        if i >= bytes.len() || bytes[i] == b'}' {
            return None;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        let (k, next) = parse_json_string(bytes, i)?;
        i = skip_ws(bytes, next);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(bytes, i + 1);
        let end = skip_json_value(bytes, i)?;
        if k == key && bytes.get(i) == Some(&b'[') {
            return Some(&obj[i..end]);
        }
        i = end;
    }
}

/// Iterates top-level `{...}` objects inside a JSON `[...]` array slice.
fn iter_json_objects(arr: &str) -> Vec<&str> {
    let bytes = arr.as_bytes();
    let mut out = Vec::new();
    let mut i = skip_ws(bytes, 0);
    if bytes.get(i) != Some(&b'[') {
        return out;
    }
    i += 1;
    loop {
        i = skip_ws(bytes, i);
        if i >= bytes.len() || bytes[i] == b']' {
            break;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        let Some(end) = skip_json_value(bytes, i) else { break };
        if bytes[i] == b'{' {
            out.push(&arr[i..end]);
        }
        i = end;
    }
    out
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn parse_json_string(b: &[u8], mut i: usize) -> Option<(String, usize)> {
    if b.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    let mut out = String::new();
    while i < b.len() {
        let c = b[i];
        i += 1;
        if c == b'"' {
            return Some((out, i));
        }
        if c == b'\\' {
            let esc = *b.get(i)?;
            i += 1;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'b' => out.push('\x08'),
                b'f' => out.push('\x0c'),
                b'u' => {
                    let hex = std::str::from_utf8(b.get(i..i + 4)?).ok()?;
                    let code = u32::from_str_radix(hex, 16).ok()?;
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                    }
                    i += 4;
                }
                other => out.push(other as char),
            }
        } else {
            // Preserve UTF-8 multi-byte sequences cleanly.
            let start = i - 1;
            let s = std::str::from_utf8(&b[start..]).ok()?;
            let ch = s.chars().next()?;
            out.push(ch);
            i = start + ch.len_utf8();
        }
    }
    None
}

fn skip_json_value(b: &[u8], i: usize) -> Option<usize> {
    let i = skip_ws(b, i);
    let first = *b.get(i)?;
    match first {
        b'"' => parse_json_string(b, i).map(|(_, next)| next),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut pos = i;
            while pos < b.len() {
                match b[pos] {
                    b'"' => pos = parse_json_string(b, pos)?.1,
                    b'{' | b'[' => {
                        depth += 1;
                        pos += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.checked_sub(1)?;
                        pos += 1;
                        if depth == 0 {
                            return Some(pos);
                        }
                    }
                    _ => pos += 1,
                }
            }
            None
        }
        _ => {
            let mut pos = i;
            while pos < b.len() && !matches!(b[pos], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                pos += 1;
            }
            (pos > i).then_some(pos)
        }
    }
}

// ---- pure-Rust FIPS 180-4 SHA-256 (zero external crates) ----

/// Computes the lowercase hex SHA-256 digest of `data`.
pub fn sha256_bytes(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{word:08x}");
    }
    hex
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let data = fs::read(path)?;
    Ok(sha256_bytes(&data))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("coop-updater-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("0.3.2"), Some((0, 3, 2)));
        assert_eq!(parse_semver("v0.3.2"), Some((0, 3, 2)));
        assert_eq!(parse_semver("V1.2.3-rc1"), Some((1, 2, 3)));
        assert_eq!(parse_semver("bad"), None);
        assert_eq!(parse_semver("1.2"), None);

        assert!(is_newer("v0.3.2", "0.3.1"));
        assert!(is_newer("v0.4.0", "0.3.2"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(!is_newer("v0.3.2", "0.3.2"));
        assert!(!is_newer("v0.3.1", "0.3.2"));

        // Alpha / pre-release SemVer 2.0 precedence.
        assert!(is_prerelease_version("2.0.0-alpha.24"));
        assert!(!is_prerelease_version("2.0.0"));
        assert!(is_newer("v2.0.0-alpha.25", "2.0.0-alpha.24"));
        assert!(is_newer("v2.0.0-alpha.10", "2.0.0-alpha.9"));
        assert!(!is_newer("v2.0.0-alpha.9", "2.0.0-alpha.10"));
        assert!(!is_newer("v2.0.0-alpha.24", "2.0.0-alpha.24"));
        assert!(is_newer("v2.0.0-beta.1", "2.0.0-alpha.99"));
        assert!(is_newer("v2.0.0-beta.2", "2.0.0-beta.1"));
        assert!(is_newer("v2.0.0-beta.4", "2.0.0-beta.3"));
        assert!(is_newer("v2.0.0-beta.4", "2.0.0-beta.3.1"));
        assert!(!is_newer("v2.0.0-beta.3.1", "2.0.0-beta.4"));
        assert!(is_newer("v2.0.0-beta.4.2", "2.0.0-beta.4"));
        assert!(!is_newer("v2.0.0-beta.4", "2.0.0-beta.4.2"));
        assert!(is_newer("v2.0.0-beta.4.4", "2.0.0-beta.4.2"));
        assert!(is_newer("v2.0.0-beta.4.5", "2.0.0-beta.4.4"));
        assert!(is_newer("v2.0.0-beta.4.3", "2.0.0-beta.4.2"));
        assert!(!is_newer("v2.0.0-beta.4.2", "2.0.0-beta.4.3"));
        assert!(is_newer("v2.0.0-beta.5", "2.0.0-beta.4.3"));
        assert!(!is_newer("v2.0.0-beta.4.3", "2.0.0-beta.5"));
        assert!(is_newer("v2.0.0", "2.0.0-beta.4.3"));
        assert!(is_newer("v2.0.0", "2.0.0-alpha.25"));
        assert!(!is_newer("v2.0.0-alpha.25", "2.0.0"));
    }

    #[test]
    fn selects_newest_alpha_from_releases_list_and_skips_drafts() {
        let list = r#"[
            {
                "tag_name": "v2.0.0-alpha.26",
                "draft": true,
                "prerelease": true,
                "assets": [
                    {"name": "larp-coop-windows-x86_64.zip", "browser_download_url": "https://example.com/a26.zip"},
                    {"name": "PACKAGES-SHA256SUMS.txt", "browser_download_url": "https://example.com/a26.txt"}
                ]
            },
            {
                "tag_name": "v2.0.0-alpha.25",
                "draft": false,
                "prerelease": true,
                "assets": [
                    {"name": "larp-coop-windows-x86_64.zip", "browser_download_url": "https://example.com/a25.zip"},
                    {"name": "PACKAGES-SHA256SUMS.txt", "browser_download_url": "https://example.com/a25.txt"}
                ]
            },
            {
                "tag_name": "v2.0.0-alpha.24",
                "draft": false,
                "prerelease": true,
                "assets": [
                    {"name": "larp-coop-windows-x86_64.zip", "browser_download_url": "https://example.com/a24.zip"},
                    {"name": "PACKAGES-SHA256SUMS.txt", "browser_download_url": "https://example.com/a24.txt"}
                ]
            },
            {
                "tag_name": "v0.4.0",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {"name": "larp-coop-windows-x86_64.zip", "browser_download_url": "https://example.com/040.zip"},
                    {"name": "PACKAGES-SHA256SUMS.txt", "browser_download_url": "https://example.com/040.txt"}
                ]
            }
        ]"#;

        // Alpha user on 2.0.0-alpha.24 gets 2.0.0-alpha.25 (skips draft alpha.26).
        let picked = parse_best_release(list, "larp-coop-windows-x86_64.zip", "2.0.0-alpha.24", true).unwrap().unwrap();
        assert_eq!(picked.version, "2.0.0-alpha.25");
        assert_eq!(picked.tag, "v2.0.0-alpha.25");

        // Already on 2.0.0-alpha.25 -> Up to date.
        assert_eq!(parse_best_release(list, "larp-coop-windows-x86_64.zip", "2.0.0-alpha.25", true).unwrap(), None);

        // Stable user on 0.4.0 does not receive prereleases.
        assert_eq!(parse_best_release(list, "larp-coop-windows-x86_64.zip", "0.4.0", false).unwrap(), None);
    }

    #[test]
    fn parses_github_latest_release_json_without_serde() {
        let sample = r#"{
            "url": "https://api.github.com/repos/example/larp-coop/releases/1",
            "tag_name": "v0.3.3",
            "name": "v0.3.3 - Co-op Update",
            "draft": false,
            "body": "Line 1\n\"quoted\" and {braces} inside string",
            "assets": [
                {
                    "name": "larp-coop-windows-x86_64.zip",
                    "size": 4200000,
                    "browser_download_url": "https://github.com/example/larp-coop/releases/download/v0.3.3/larp-coop-windows-x86_64.zip"
                },
                {
                    "name": "larp-coop-linux-x86_64.tar.gz",
                    "size": 5100000,
                    "browser_download_url": "https://github.com/example/larp-coop/releases/download/v0.3.3/larp-coop-linux-x86_64.tar.gz"
                },
                {
                    "name": "PACKAGES-SHA256SUMS.txt",
                    "size": 650,
                    "browser_download_url": "https://github.com/example/larp-coop/releases/download/v0.3.3/PACKAGES-SHA256SUMS.txt"
                }
            ]
        }"#;

        let win = parse_latest_release(sample, "larp-coop-windows-x86_64.zip").unwrap();
        assert_eq!(win.version, "0.3.3");
        assert_eq!(win.tag, "v0.3.3");
        assert!(win.asset_url.ends_with("larp-coop-windows-x86_64.zip"));
        assert!(win.checksums_url.ends_with("PACKAGES-SHA256SUMS.txt"));

        let lin = parse_latest_release(sample, "larp-coop-linux-x86_64.tar.gz").unwrap();
        assert!(lin.asset_url.ends_with("larp-coop-linux-x86_64.tar.gz"));

        assert!(parse_latest_release(sample, "nonexistent.bin").is_err());
    }

    #[test]
    fn parses_packages_sha256sums_and_rejects_bad_digest() {
        let sums = "\
51ca639746da3fb86bacd5fc0cf735f6e4cbfe2ce39b1c28edb1a24343ec3a61  dist/larp-coop-windows-x86_64.zip\r\n\
78A659DC8A7F0ECEE17427A5C14ACD3CA0A724BE5D58093D1AE859E0295F8DBA  dist/larp-coop-linux-x86_64.tar.gz\n\
bbc128f6cb986b7a16c79dfc1ca5611f6f0f697efc155677ec27adc11e22a2b1  *larp_coop.dll\n";

        assert_eq!(
            parse_sha256sums(sums, "larp-coop-windows-x86_64.zip").as_deref(),
            Some("51ca639746da3fb86bacd5fc0cf735f6e4cbfe2ce39b1c28edb1a24343ec3a61")
        );
        assert_eq!(
            parse_sha256sums(sums, "larp-coop-linux-x86_64.tar.gz").as_deref(),
            Some("78a659dc8a7f0ecee17427a5c14acd3ca0a724be5d58093d1ae859e0295f8dba")
        );
        assert_eq!(
            parse_sha256sums(sums, "larp_coop.dll").as_deref(),
            Some("bbc128f6cb986b7a16c79dfc1ca5611f6f0f697efc155677ec27adc11e22a2b1")
        );
        assert_eq!(parse_sha256sums(sums, "missing.zip"), None);

        // Official NIST SHA-256 test vectors.
        assert_eq!(sha256_bytes(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_bytes(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");

        let dir = temp_dir("sha");
        let f = dir.join("pkg.zip");
        fs::write(&f, b"abc").unwrap();
        assert!(verify_file_sha256(&f, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").is_ok());
        assert!(verify_file_sha256(&f, "0000000000000000000000000000000000000000000000000000000000000000").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_package_files_preserves_launcher_ini_and_updates_assets() {
        let root = temp_dir("preserve");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(src.join("mods")).unwrap();
        fs::create_dir_all(dst.join("mods")).unwrap();

        fs::write(dst.join(CONFIG_FILE_NAME), b"player_name=KeepMe\nsecret=MySecret\n").unwrap();
        fs::write(dst.join("larp-coop-tune.txt"), b"custom=1\n").unwrap();
        fs::write(dst.join("coop-client"), b"old-client").unwrap();
        fs::write(dst.join("coop-server"), b"old-server").unwrap();
        fs::write(dst.join("mods").join("larp_coop.dll"), b"old-dll").unwrap();

        fs::write(src.join(CONFIG_FILE_NAME), b"should_never_overwrite").unwrap();
        fs::write(src.join("larp-coop-tune.txt"), b"should_never_overwrite").unwrap();
        fs::write(src.join("coop-client"), b"new-client").unwrap();
        fs::write(src.join("coop-server"), b"new-server").unwrap();
        fs::write(src.join("coop-launcher"), b"new-launcher").unwrap();
        fs::write(src.join("mods").join("larp_coop.dll"), b"new-dll").unwrap();
        fs::write(src.join("README.txt"), b"new-readme").unwrap();

        copy_package_files(&src, &dst, &["coop-launcher"]).unwrap();

        assert_eq!(fs::read_to_string(dst.join(CONFIG_FILE_NAME)).unwrap(), "player_name=KeepMe\nsecret=MySecret\n");
        assert_eq!(fs::read_to_string(dst.join("larp-coop-tune.txt")).unwrap(), "custom=1\n");
        assert_eq!(fs::read_to_string(dst.join("coop-client")).unwrap(), "new-client");
        assert_eq!(fs::read_to_string(dst.join("coop-server")).unwrap(), "new-server");
        assert_eq!(fs::read_to_string(dst.join("mods").join("larp_coop.dll")).unwrap(), "new-dll");
        assert_eq!(fs::read_to_string(dst.join("README.txt")).unwrap(), "new-readme");
        assert!(!dst.join("coop-launcher").exists(), "skipped top-level launcher binary");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_update_script_waits_for_pid_copies_and_relaunches() {
        let cmd = build_windows_update_script(
            4242,
            Path::new(r"C:\App"),
            Path::new(r"C:\App\coop-launcher.exe"),
            &[
                (Path::new(r"C:\Temp\pkg\coop-launcher.exe"), Path::new(r"C:\App\coop-launcher.exe")),
                (Path::new(r"C:\Temp\pkg\coop-server.exe"), Path::new(r"C:\App\coop-server.exe")),
                (Path::new(r"C:\Temp\pkg\coop-client.exe"), Path::new(r"C:\App\coop-client.exe")),
            ],
            Path::new(r"C:\Temp\pkg"),
        );
        assert!(cmd.contains("chcp 65001"));
        assert!(cmd.contains("PID eq 4242"));
        assert!(cmd.contains("ping -n 2 127.0.0.1"));
        assert!(!cmd.contains("timeout /t"), "timeout fails under Stdio::null() on Windows");
        assert!(cmd.contains(r#"call :copy_retry "C:\Temp\pkg\coop-launcher.exe" "C:\App\coop-launcher.exe""#));
        assert!(cmd.contains(r#"call :copy_retry "C:\Temp\pkg\coop-server.exe" "C:\App\coop-server.exe""#));
        assert!(cmd.contains(r#"call :copy_retry "C:\Temp\pkg\coop-client.exe" "C:\App\coop-client.exe""#));
        assert!(cmd.contains(r#"start "" /D "C:\App" "C:\App\coop-launcher.exe""#));
        assert!(cmd.contains("del /F /Q \"%~f0\""));
    }
}
