//! Mod DLL & companion binary discovery (`coop-server`, `coop-client`), BLAKE3
//! verification, 1-click install/uninstall, and log path resolution.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const DLL_NAME: &str = "larp_coop.dll";
pub const CRASH_LOG_NAME: &str = "larp-coop-crash.log";

/// Preserved artifacts discovered when inspecting a save directory after an
/// interrupted staged swap, failed post-restore backup cleanup, or rolled-back marker update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavesRecoveryState {
    pub active_dir: PathBuf,
    pub active_exists: bool,
    pub previous_dir: Option<PathBuf>,
    pub stage_dir: Option<PathBuf>,
    pub pending_marker: Option<PathBuf>,
    pub backup_tmp_dir: Option<PathBuf>,
    pub stale_backup: Option<PathBuf>,
    pub invalid_marker: Option<PathBuf>,
    pub ambiguous_legacy: Vec<PathBuf>,
    pub via_symlink: bool,
}

impl SavesRecoveryState {
    /// Whether an interrupted directory swap, missing active save directory, stale/invalid
    /// backup/marker, or ambiguous legacy artifact requires manual inspection before launching.
    pub fn blocks_game_launch(&self) -> bool {
        !self.active_exists
            || self.previous_dir.is_some()
            || self.stage_dir.is_some()
            || self.pending_marker.is_some()
            || self.backup_tmp_dir.is_some()
            || self.stale_backup.is_some()
            || self.invalid_marker.is_some()
            || !self.ambiguous_legacy.is_empty()
    }

    /// Plain-language diagnostic listing all preserved paths (never advises deleting the only valid copy).
    pub fn summary(&self) -> String {
        let mut found: Vec<String> = Vec::new();
        fn push_path(found: &mut Vec<String>, p: &Path) {
            let label = p
                .file_name()
                .and_then(|n| n.to_str())
                .map_or_else(|| p.display().to_string(), str::to_owned);
            if !found.contains(&label) {
                found.push(label);
            }
        }
        for p in [
            self.previous_dir.as_deref(),
            self.stage_dir.as_deref(),
            self.pending_marker.as_deref(),
            self.backup_tmp_dir.as_deref(),
            self.stale_backup.as_deref(),
            self.invalid_marker.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            push_path(&mut found, p);
        }
        for p in &self.ambiguous_legacy {
            push_path(&mut found, p);
        }
        if found.is_empty() && !self.active_exists {
            let bkp = coop_proto::save_sync::solo_backup_dir(&self.active_dir);
            if fs::symlink_metadata(&bkp).is_ok() {
                push_path(&mut found, &bkp);
            }
            let mrk = coop_proto::save_sync::sync_marker_path(&self.active_dir);
            if fs::symlink_metadata(&mrk).is_ok() {
                push_path(&mut found, &mrk);
            }
        }
        let active_note = if self.active_exists {
            "active saves directory present"
        } else {
            "active saves directory MISSING"
        };
        let via = if self.via_symlink { " (linked saves)" } else { "" };
        let found_desc = if found.is_empty() {
            "missing active saves".to_owned()
        } else {
            format!("found {}", found.join(", "))
        };
        format!(
            "Save recovery required{via}: {found_desc} ({active_note}). Preserve and inspect alongside {} before syncing or launching.",
            self.active_dir.display()
        )
    }
}

/// Result of inspecting a game folder's active save path and staged-swap recovery artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavesCheck {
    NoLarpFolder,
    Ready { active_dir: PathBuf },
    InvalidTarget { link_path: PathBuf, missing_active: bool },
    RecoveryRequired(Box<SavesRecoveryState>),
}

impl SavesCheck {
    /// Returns the ready active save directory when safe for sync/backup/restore.
    pub fn ready_dir(&self) -> Option<&Path> {
        match self {
            SavesCheck::Ready { active_dir } => Some(active_dir.as_path()),
            _ => None,
        }
    }

    /// Returns a human-readable block reason when launching the game would risk
    /// starting with a missing active save directory or overwriting an interrupted swap.
    pub fn launch_block_reason(&self) -> Option<String> {
        match self {
            SavesCheck::RecoveryRequired(rec) if rec.blocks_game_launch() => Some(rec.summary()),
            SavesCheck::InvalidTarget { link_path, missing_active: true } => Some(format!(
                "Active saves path {} is broken or missing; fix the link before launching larp.",
                link_path.display()
            )),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DllStatus {
    NoLarpFolder,
    BundledMissing,
    NotInstalled {
        target: PathBuf,
        bundled_hash: String,
        bundled_version: Option<String>,
    },
    InstalledUpToDate {
        target: PathBuf,
        hash: String,
        version: Option<String>,
    },
    UpdateAvailable {
        target: PathBuf,
        installed_hash: String,
        installed_version: Option<String>,
        bundled_hash: String,
        bundled_version: Option<String>,
    },
}

/// Directory containing the running launcher binary (falls back to current dir).
pub fn launcher_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn find_companion_binary(dir: &Path, stem: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    let name = format!("{stem}.exe");
    #[cfg(not(windows))]
    let name = stem.to_owned();

    let candidates = [dir.join(&name), dir.join("..").join(&name)];
    candidates.into_iter().find(|p| p.is_file())
}

/// Finds `coop-server` / `coop-server.exe` beside the launcher.
pub fn find_server_binary(dir: &Path) -> Option<PathBuf> {
    find_companion_binary(dir, "coop-server")
}

/// Finds `coop-client` / `coop-client.exe` beside the launcher.
pub fn find_client_binary(dir: &Path) -> Option<PathBuf> {
    find_companion_binary(dir, "coop-client")
}

/// Finds the bundled `larp_coop.dll` beside the launcher (`mods/larp_coop.dll`,
/// `larp_coop.dll`, or `../shared/larp_coop.dll` in a build tree).
pub fn find_bundled_dll(dir: &Path) -> Option<PathBuf> {
    let candidates = [
        dir.join("mods").join(DLL_NAME),
        dir.join(DLL_NAME),
        dir.join("..").join("shared").join(DLL_NAME),
        dir.join("..").join("..").join("dist").join("shared").join(DLL_NAME),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

/// Smart initial detection of the `larp` folder without any hardcoded user paths:
/// checks `LARP_COOP_LARP_DIR`, then launcher directory and its parent.
pub fn detect_larp_folder(dir: &Path) -> Option<PathBuf> {
    if let Some(env_dir) = std::env::var_os("LARP_COOP_LARP_DIR").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_dir);
        if p.is_dir() {
            return Some(p);
        }
    }
    for candidate in [Some(dir.to_path_buf()), dir.parent().map(Path::to_path_buf)] {
        if let Some(p) = candidate
            && looks_like_larp_folder(&p)
        {
            return Some(p);
        }
    }
    None
}

pub fn looks_like_larp_folder(folder: &Path) -> bool {
    if !folder.is_dir() {
        return false;
    }
    let markers = [
        "larp.exe",
        "bin/larp.exe",
        "amd/bin/larp.exe",
        "vodka.exe",
        "vodka-launcher.exe",
        "vodka/vodka.exe",
        "vodka/vodka-launcher.exe",
        "play.sh",
        "series-x.cmd",
        "series-s.cmd",
    ];
    markers.iter().any(|m| folder.join(m).is_file()) || dev_release_dir(folder).join("larp.exe").is_file()
}

/// The release output of a `larp` source-tree build
/// (`<larp_folder>/src/target/x86_64-pc-windows-msvc/release`), which is the
/// build `play.sh` starts unless `LARP_BUILD=amd` or `LARP_BUILD=vodka`.
pub fn dev_release_dir(larp_folder: &Path) -> PathBuf {
    larp_folder.join("src").join("target").join("x86_64-pc-windows-msvc").join("release")
}

/// Whether `LARP_BUILD` selects the prebuilt `amd/` package (as `play.sh` reads it).
fn amd_build_selected() -> bool {
    std::env::var("LARP_BUILD").is_ok_and(|v| v.trim().eq_ignore_ascii_case("amd"))
}

/// Whether `LARP_BUILD` selects the `vodka/` build (as `play.sh` reads it).
fn vodka_build_selected() -> bool {
    std::env::var("LARP_BUILD").is_ok_and(|v| v.trim().eq_ignore_ascii_case("vodka"))
}

/// Resolves the target `mods/` directory inside a `larp` or `vodka` folder.
pub fn resolve_mods_dir(larp_folder: &Path) -> PathBuf {
    resolve_mods_dir_for(larp_folder, amd_build_selected(), vodka_build_selected())
}

fn resolve_mods_dir_for(larp_folder: &Path, amd_selected: bool, vodka_selected: bool) -> PathBuf {
    let vodka_sub = larp_folder.join("vodka");
    if vodka_selected && vodka_sub.is_dir() {
        return vodka_sub.join("mods");
    }
    // Standalone vodka folder (contains `vodka.exe` or `vodka-launcher.exe` directly).
    if larp_folder.join("vodka.exe").is_file() || larp_folder.join("vodka-launcher.exe").is_file() {
        return larp_folder.join("mods");
    }
    let dev = dev_release_dir(larp_folder);
    if !amd_selected && !vodka_selected && dev.join("larp.exe").is_file() {
        return dev.join("mods");
    }
    let amd_bin = larp_folder.join("amd").join("bin");
    if amd_bin.is_dir() {
        return amd_bin.join("mods");
    }
    let bin = larp_folder.join("bin");
    if bin.is_dir() && (bin.join("larp.exe").is_file() || bin.join("mods").is_dir()) {
        return bin.join("mods");
    }
    if vodka_sub.is_dir() && (vodka_sub.join("vodka.exe").is_file() || vodka_sub.join("vodka-launcher.exe").is_file()) {
        return vodka_sub.join("mods");
    }
    larp_folder.join("mods")
}

/// Resolves the `larp-coop.log` path to watch in the Game Log tab.
///
/// Prefers whichever of `<larp_folder>/logs/larp-coop.log` or
/// `<mods_dir>/larp-coop.log` was modified most recently so logs remain
/// visible even if the game was started outside the launcher via `series-x.cmd`.
pub fn resolve_game_log(larp_folder: &Path) -> PathBuf {
    let logs_dir = larp_folder.join("logs");
    let logs_candidate = logs_dir.join("larp-coop.log");
    let mods_candidate = resolve_mods_dir(larp_folder).join("larp-coop.log");

    match (fs::metadata(&logs_candidate), fs::metadata(&mods_candidate)) {
        (Ok(lm), Ok(mm)) => {
            if mm.modified().ok() > lm.modified().ok() {
                mods_candidate
            } else {
                logs_candidate
            }
        }
        (Err(_), Ok(_)) => mods_candidate,
        (Ok(_), Err(_)) => logs_candidate,
        (Err(_), Err(_)) => {
            if logs_dir.is_dir() {
                logs_candidate
            } else {
                mods_candidate
            }
        }
    }
}

/// Resolves the `data/7952987A/saves` directory inside a `larp` or `vodka` installation
/// when healthy and ready for save sync (returns `None` if recovery is required or the link is unsafe).
pub fn resolve_saves_dir(larp_folder: &Path) -> Option<PathBuf> {
    inspect_saves_state(larp_folder).ready_dir().map(Path::to_path_buf)
}

/// Inspects the `data/7952987A/saves` directory (direct or symlinked) and detects
/// interrupted staged-swap recovery artifacts (`saves.sync-previous`, `saves.sync-stage`,
/// `saves.sync-marker-pending`) even when a symlink is left dangling mid-swap.
pub fn inspect_saves_state(larp_folder: &Path) -> SavesCheck {
    inspect_saves_state_for(larp_folder, amd_build_selected(), vodka_build_selected())
}

fn is_link_meta(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn is_link_or_reparse_point(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| is_link_meta(&m))
}

fn check_broken_data_root(cand: &Path) -> Option<SavesCheck> {
    let Ok(meta) = fs::symlink_metadata(cand) else {
        return None;
    };
    if is_link_meta(&meta) {
        if !cand.is_dir() {
            if let Some(missing_target) = resolve_dangling_link_target(cand)
                && let Some(rec) = check_recovery_artifacts(&missing_target.join("saves"), false, true)
            {
                return Some(SavesCheck::RecoveryRequired(Box::new(rec)));
            }
            return Some(SavesCheck::InvalidTarget { link_path: cand.to_owned(), missing_active: true });
        }
    } else if !meta.file_type().is_dir() {
        return Some(SavesCheck::InvalidTarget { link_path: cand.to_owned(), missing_active: true });
    }
    None
}

fn inspect_saves_state_for(larp_folder: &Path, amd_selected: bool, vodka_selected: bool) -> SavesCheck {
    if larp_folder.as_os_str().is_empty() || !larp_folder.is_dir() {
        return SavesCheck::NoLarpFolder;
    }
    let vodka_data = larp_folder.join("vodka").join("data").join("7952987A");
    let primary = larp_folder.join("data").join("7952987A");
    let amd = larp_folder.join("amd").join("data").join("7952987A");
    let preferred = if vodka_selected {
        &vodka_data
    } else if amd_selected {
        &amd
    } else {
        &primary
    };
    if let Some(broken) = check_broken_data_root(preferred) {
        return broken;
    }
    let data = if vodka_selected && vodka_data.is_dir() {
        vodka_data
    } else if amd_selected && amd.is_dir() {
        amd
    } else if primary.is_dir() {
        primary
    } else if vodka_data.is_dir() {
        vodka_data
    } else if amd.is_dir() {
        amd
    } else {
        primary
    };
    inspect_save_target(&data.join("saves"))
}

fn is_reserved_save_name(name: &str) -> bool {
    coop_proto::save_sync::is_reserved_save_name(name)
}

fn path_is_ancestor_of(candidate_ancestor: &Path, child: &Path) -> bool {
    fs::canonicalize(child)
        .ok()
        .is_some_and(|canon_child| canon_child.starts_with(candidate_ancestor))
}

fn check_recovery_artifacts(active_dir: &Path, active_exists: bool, via_symlink: bool) -> Option<SavesRecoveryState> {
    if coop_proto::save_sync::validate_save_root_name(active_dir).is_err() {
        return None;
    }
    let prev_path = coop_proto::save_sync::sync_previous_dir(active_dir);
    let stage_path = coop_proto::save_sync::sync_stage_dir(active_dir);
    let pending_path = coop_proto::save_sync::sync_marker_pending_path(active_dir);
    let backup_tmp_path = coop_proto::save_sync::solo_backup_tmp_dir(active_dir);
    let backup_path = coop_proto::save_sync::solo_backup_dir(active_dir);
    let marker_path = coop_proto::save_sync::sync_marker_path(active_dir);

    let mut previous_dir = fs::symlink_metadata(&prev_path).is_ok().then_some(prev_path);
    let mut stage_dir = fs::symlink_metadata(&stage_path).is_ok().then_some(stage_path);
    let mut pending_marker = fs::symlink_metadata(&pending_path).is_ok().then_some(pending_path);
    let mut backup_tmp_dir = fs::symlink_metadata(&backup_tmp_path).is_ok().then_some(backup_tmp_path);

    let backup_meta = fs::symlink_metadata(&backup_path).ok();
    let marker_meta = fs::symlink_metadata(&marker_path).ok();
    let marker_valid = marker_meta
        .as_ref()
        .is_some_and(|m| m.file_type().is_file() && !is_link_meta(m))
        && fs::read_to_string(&marker_path)
            .ok()
            .is_some_and(|s| !s.trim().is_empty());
    let invalid_marker = marker_meta
        .as_ref()
        .is_some_and(|_| !marker_valid)
        .then_some(marker_path);
    // A solo backup without a valid active co-op sync marker (for example after a failed
    // post-restore cleanup, empty subdirectory tree, or unexpected file/symlink at `<name>.solo-backup`)
    // must never be treated as Ready, or a subsequent co-op cycle could reuse the stale backup.
    let stale_backup = backup_meta
        .as_ref()
        .is_some_and(|_| !coop_proto::save_sync::has_solo_backup(active_dir) || !marker_valid)
        .then_some(backup_path);

    let mut ambiguous_legacy: Vec<PathBuf> = Vec::new();
    let mut legacy_orphaned = false;
    match coop_proto::save_sync::inspect_legacy_siblings(active_dir) {
        Ok(coop_proto::save_sync::LegacySaveSiblings::None) => {}
        Ok(coop_proto::save_sync::LegacySaveSiblings::UnambiguousActive { backup_dir, marker_path }) => {
            if !active_exists {
                legacy_orphaned = true;
                ambiguous_legacy.push(backup_dir);
                ambiguous_legacy.push(marker_path);
            }
        }
        Ok(coop_proto::save_sync::LegacySaveSiblings::AmbiguousOrRecovery {
            previous_dir: lp,
            stage_dir: ls,
            pending_marker: lpm,
            backup_tmp_dir: lbt,
            backup_dir: lb,
            marker_path: lm,
        }) => {
            if previous_dir.is_none() {
                previous_dir = lp;
            } else if let Some(p) = lp {
                ambiguous_legacy.push(p);
            }
            if stage_dir.is_none() {
                stage_dir = ls;
            } else if let Some(p) = ls {
                ambiguous_legacy.push(p);
            }
            if pending_marker.is_none() {
                pending_marker = lpm;
            } else if let Some(p) = lpm {
                ambiguous_legacy.push(p);
            }
            if backup_tmp_dir.is_none() {
                backup_tmp_dir = lbt;
            } else if let Some(p) = lbt {
                ambiguous_legacy.push(p);
            }
            if let Some(p) = lb {
                ambiguous_legacy.push(p);
            }
            if let Some(p) = lm {
                ambiguous_legacy.push(p);
            }
        }
        Err(_) => {
            ambiguous_legacy.push(active_dir.with_file_name(coop_proto::save_sync::SOLO_BACKUP_DIR_NAME));
        }
    }

    let orphaned_sync_state = (!active_exists && (backup_meta.is_some() || marker_meta.is_some())) || legacy_orphaned;
    if previous_dir.is_some()
        || stage_dir.is_some()
        || pending_marker.is_some()
        || backup_tmp_dir.is_some()
        || stale_backup.is_some()
        || invalid_marker.is_some()
        || !ambiguous_legacy.is_empty()
        || orphaned_sync_state
    {
        Some(SavesRecoveryState {
            active_dir: active_dir.to_path_buf(),
            active_exists,
            previous_dir,
            stage_dir,
            pending_marker,
            backup_tmp_dir,
            stale_backup,
            invalid_marker,
            ambiguous_legacy,
            via_symlink,
        })
    } else {
        None
    }
}

/// Resolves a symlink or Windows NTFS junction chain whose final component does not currently
/// exist on disk (for example, when an interrupted staged swap moved the target to `*.sync-previous`).
fn resolve_dangling_link_target(link_path: &Path) -> Option<PathBuf> {
    let mut cur = link_path.to_path_buf();
    for _ in 0..16 {
        let meta = fs::symlink_metadata(&cur);
        match meta {
            Ok(m) if is_link_meta(&m) => {
                let raw = fs::read_link(&cur).ok()?;
                cur = if raw.is_absolute() {
                    raw
                } else {
                    cur.parent()?.join(raw)
                };
            }
            Ok(_) => {
                // Target actually exists; let the normal path handle it.
                return None;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let file_name = cur.file_name()?.to_str()?;
                if file_name.is_empty() || is_reserved_save_name(file_name) {
                    return None;
                }
                let parent = cur.parent()?;
                let canon_parent = fs::canonicalize(parent).ok()?;
                let resolved = canon_parent.join(file_name);
                if let Some(link_parent) = link_path.parent()
                    && path_is_ancestor_of(&resolved, link_parent)
                {
                    return None;
                }
                return Some(resolved);
            }
            Err(_) => return None,
        }
    }
    None
}

// Multiple installations may link to one campaign. Use the same backup and
// marker for every alias, keeping the links intact during the directory swap.
fn inspect_save_target(path: &Path) -> SavesCheck {
    if !is_link_or_reparse_point(path) {
        if coop_proto::save_sync::validate_save_root_name(path).is_err() {
            return SavesCheck::InvalidTarget { link_path: path.to_owned(), missing_active: true };
        }
        if let Ok(meta) = fs::symlink_metadata(path)
            && (!meta.is_dir() || is_link_meta(&meta))
        {
            return SavesCheck::InvalidTarget { link_path: path.to_owned(), missing_active: true };
        }
        let active_exists = path.is_dir();
        if let Some(rec) = check_recovery_artifacts(path, active_exists, false) {
            return SavesCheck::RecoveryRequired(Box::new(rec));
        }
        return SavesCheck::Ready { active_dir: path.to_owned() };
    }

    match path.canonicalize() {
        Ok(target) => {
            if linked_target_location_safe(path, &target) {
                if let Some(rec) = check_recovery_artifacts(&target, true, true) {
                    return SavesCheck::RecoveryRequired(Box::new(rec));
                }
                if linked_target_entries_valid(&target) {
                    return SavesCheck::Ready { active_dir: target };
                }
            }
            SavesCheck::InvalidTarget {
                link_path: path.to_owned(),
                missing_active: !target.is_dir(),
            }
        }
        Err(_) => {
            if let Some(missing_target) = resolve_dangling_link_target(path)
                && let Some(rec) = check_recovery_artifacts(&missing_target, false, true)
            {
                return SavesCheck::RecoveryRequired(Box::new(rec));
            }
            SavesCheck::InvalidTarget { link_path: path.to_owned(), missing_active: true }
        }
    }
}

fn linked_target_location_safe(link_path: &Path, target: &Path) -> bool {
    // Never exchange a non-directory, degenerate/non-UTF-8 name, reserved staging/backup folder, or ancestor of the link.
    if !target.is_dir() || coop_proto::save_sync::validate_save_root_name(target).is_err() {
        return false;
    }
    if let Some(link_parent) = link_path.parent()
        && path_is_ancestor_of(target, link_parent)
    {
        return false;
    }
    true
}

fn linked_target_entries_valid(target: &Path) -> bool {
    let Ok(entries) = fs::read_dir(target) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let fname = entry.file_name();
        let Some(seg) = fname.to_str() else {
            return false;
        };
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            return false;
        };
        if !meta.file_type().is_dir()
            || is_link_meta(&meta)
            || seg.len() != 16
            || !seg.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return false;
        }
    }
    true
}

#[cfg(all(test, unix))]
fn resolve_save_target(path: &Path) -> Option<PathBuf> {
    inspect_save_target(path).ready_dir().map(Path::to_path_buf)
}

/// All directories scanned by `larp` / `vodka` built-in `mods\` loaders.
pub fn all_mod_scan_dirs(larp_folder: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if !larp_folder.as_os_str().is_empty() && larp_folder.is_dir() {
        for cand in [
            larp_folder.join("mods"),
            larp_folder.join("bin").join("mods"),
            larp_folder.join("amd").join("bin").join("mods"),
            larp_folder.join("vodka").join("mods"),
            dev_release_dir(larp_folder).join("mods"),
        ] {
            if !dirs.contains(&cand) {
                dirs.push(cand);
            }
        }
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        let appdata_mods = PathBuf::from(local).join("larp").join("mods");
        if !dirs.contains(&appdata_mods) {
            dirs.push(appdata_mods);
        }
    }
    dirs
}

/// Finds third-party `.dll` / `.asi` mod files (or duplicate `larp_coop.dll` copies
/// in secondary mod folders) that `larp` would load alongside `larp_coop.dll`.
pub fn find_conflicting_mods(larp_folder: &Path) -> Vec<PathBuf> {
    if larp_folder.as_os_str().is_empty() || !larp_folder.is_dir() {
        return Vec::new();
    }
    let canonical_target = resolve_mods_dir(larp_folder).join(DLL_NAME);
    let mut out = Vec::new();
    for dir in all_mod_scan_dirs(larp_folder) {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            let lower = name.to_ascii_lowercase();
            if !(lower.ends_with(".dll") || lower.ends_with(".asi")) {
                continue;
            }
            if lower == DLL_NAME && path == canonical_target {
                continue;
            }
            out.push(path);
        }
    }
    out.sort();
    out
}

/// Renames conflicting `.dll` / `.asi` files to `<filename>.disabled` so `larp`
/// skips loading them without deleting user files.
pub fn disable_conflicting_mods(paths: &[PathBuf]) -> io::Result<usize> {
    let mut count = 0;
    for path in paths {
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        let disabled = path.with_file_name(format!("{name}.disabled"));
        if fs::symlink_metadata(&disabled).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing to overwrite existing disabled mod {}", disabled.display()),
            ));
        }
        fs::rename(path, disabled)?;
        count += 1;
    }
    Ok(count)
}

/// Finds previously disabled `<name>.dll.disabled` / `<name>.asi.disabled` files.
pub fn find_disabled_mods(larp_folder: &Path) -> Vec<PathBuf> {
    if larp_folder.as_os_str().is_empty() || !larp_folder.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for dir in all_mod_scan_dirs(larp_folder) {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".dll.disabled") || lower.ends_with(".asi.disabled") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Restores `<filename>.disabled` mod files back to their original `.dll` / `.asi` names.
pub fn restore_disabled_mods(paths: &[PathBuf]) -> io::Result<usize> {
    let mut count = 0;
    for path in paths {
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(restored_name) = name.strip_suffix(".disabled") else { continue };
        let restored = path.with_file_name(restored_name);
        if !restored.exists() {
            fs::rename(path, restored)?;
            count += 1;
        }
    }
    Ok(count)
}

/// Resolves the `larp-coop-crash.log` path right next to `larp-coop.log`.
pub fn resolve_crash_log(larp_folder: &Path) -> PathBuf {
    resolve_game_log(larp_folder).with_file_name(CRASH_LOG_NAME)
}

/// Computes the hex BLAKE3 digest of a file.
pub fn blake3_file(path: &Path) -> io::Result<String> {
    let data = fs::read(path)?;
    Ok(blake3::hash(&data).to_hex().to_string())
}

/// Reads the embedded `LARP_COOP_VER=<semver>` version tag from a `larp_coop.dll` binary
/// without loading or executing it.
pub fn read_dll_version(path: &Path) -> Option<String> {
    let data = fs::read(path).ok()?;
    const PREFIX: &[u8] = b"LARP_COOP_VER=";
    let pos = data.windows(PREFIX.len()).position(|w| w == PREFIX)?;
    let rest = &data[pos + PREFIX.len()..];
    let end = rest
        .iter()
        .take(48)
        .position(|&b| b == 0 || !(b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+')))
        .unwrap_or(rest.len().min(48));
    let ver = std::str::from_utf8(&rest[..end]).ok()?.trim();
    (!ver.is_empty()).then(|| ver.to_owned())
}

/// Checks whether `larp_coop.dll` is installed and up to date in `larp_folder`.
pub fn check_dll_status(larp_folder: &Path, bundled_dll: Option<&Path>) -> DllStatus {
    if larp_folder.as_os_str().is_empty() || !larp_folder.is_dir() {
        return DllStatus::NoLarpFolder;
    }
    let Some(bundled) = bundled_dll.filter(|p| p.is_file()) else {
        return DllStatus::BundledMissing;
    };
    let Ok(bundled_hash) = blake3_file(bundled) else {
        return DllStatus::BundledMissing;
    };
    let bundled_version = read_dll_version(bundled);
    let target = resolve_mods_dir(larp_folder).join(DLL_NAME);
    if !target.is_file() {
        return DllStatus::NotInstalled { target, bundled_hash, bundled_version };
    }
    match blake3_file(&target) {
        Ok(installed_hash) if installed_hash == bundled_hash => {
            DllStatus::InstalledUpToDate { target, hash: installed_hash, version: bundled_version }
        }
        Ok(installed_hash) => DllStatus::UpdateAvailable {
            target: target.clone(),
            installed_hash,
            installed_version: read_dll_version(&target),
            bundled_hash,
            bundled_version,
        },
        Err(_) => DllStatus::NotInstalled { target, bundled_hash, bundled_version },
    }
}

/// Copies the bundled DLL into `<mods_dir>/larp_coop.dll` (creating `mods/` if needed)
/// and verifies the written file's BLAKE3 digest immediately to catch silent antivirus
/// quarantine or partial writes.
pub fn install_dll(bundled: &Path, target: &Path) -> io::Result<()> {
    let expected_hash = blake3_file(bundled)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = target.with_file_name(format!(".{DLL_NAME}.tmp"));
    if fs::copy(bundled, &tmp).is_ok() {
        if fs::rename(&tmp, target).is_err() {
            let _ = fs::remove_file(target);
            if fs::rename(&tmp, target).is_err() {
                let _ = fs::remove_file(&tmp);
                fs::copy(bundled, target)?;
            }
        }
    } else {
        let _ = fs::remove_file(&tmp);
        fs::copy(bundled, target)?;
    }
    match blake3_file(target) {
        Ok(actual) if actual == expected_hash => Ok(()),
        Ok(_) => Err(io::Error::other(
            "Copied larp_coop.dll failed integrity verification (retry or check antivirus exclusions).",
        )),
        Err(e) => Err(io::Error::other(format!(
            "larp_coop.dll was blocked or quarantined immediately after copy ({e}) — add the mods folder to Windows Defender exclusions."
        ))),
    }
}

/// Disables any duplicate/stale `larp_coop.dll` copies sitting in secondary mod scan folders
/// (other than the active `resolve_mods_dir(larp_folder)`) so the game can never load two copies
/// at once and trigger a self-hook conflict.
pub fn cleanup_duplicate_coop_dlls(larp_folder: &Path) -> io::Result<Vec<PathBuf>> {
    if larp_folder.as_os_str().is_empty() || !larp_folder.is_dir() {
        return Ok(Vec::new());
    }
    let canonical_target = resolve_mods_dir(larp_folder).join(DLL_NAME);
    let canon_resolved = fs::canonicalize(&canonical_target).ok();
    let mut cleaned = Vec::new();
    for dir in all_mod_scan_dirs(larp_folder) {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if !name.eq_ignore_ascii_case(DLL_NAME) {
                continue;
            }
            if path == canonical_target {
                continue;
            }
            if let (Some(a), Some(b)) = (&canon_resolved, fs::canonicalize(&path).ok())
                && *a == b
            {
                continue;
            }
            let disabled = path.with_file_name(format!("{name}.disabled"));
            if disabled.exists() {
                let _ = fs::remove_file(&disabled);
            }
            fs::rename(&path, &disabled)?;
            cleaned.push(path);
        }
    }
    Ok(cleaned)
}

/// Updates `larp_coop.dll` inside `larp_folder` when installed anywhere across its mod scan
/// directories, verifying integrity and disabling any stale duplicates in secondary folders.
pub fn sync_installed_dlls(bundled: &Path, larp_folder: &Path) -> io::Result<(bool, usize)> {
    if larp_folder.as_os_str().is_empty() || !larp_folder.is_dir() || !bundled.is_file() {
        return Ok((false, 0));
    }
    let target = resolve_mods_dir(larp_folder).join(DLL_NAME);
    let installed_anywhere = target.is_file()
        || all_mod_scan_dirs(larp_folder)
            .iter()
            .any(|d| d.join(DLL_NAME).is_file());
    if !installed_anywhere {
        return Ok((false, 0));
    }
    install_dll(bundled, &target)?;
    let dupes = cleanup_duplicate_coop_dlls(larp_folder)?;
    Ok((true, dupes.len()))
}

/// Removes `<mods_dir>/larp_coop.dll` (no error if already absent).
pub fn uninstall_dll(target: &Path) -> io::Result<()> {
    match fs::remove_file(target) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Finds the most appropriate launcher script or executable in `larp_folder`.
pub fn find_game_entrypoint(larp_folder: &Path) -> Option<PathBuf> {
    if larp_folder.as_os_str().is_empty() || !larp_folder.is_dir() {
        return None;
    }
    #[cfg(windows)]
    let candidates = [
        "series-x.cmd",
        "series-s.cmd",
        "vodka-launcher.exe",
        "vodka.exe",
        "vodka/vodka-launcher.exe",
        "vodka/vodka.exe",
        "larp.exe",
        "bin/larp.exe",
        "amd/bin/larp.exe",
    ];
    #[cfg(not(windows))]
    let candidates = [
        "play.sh",
        "coop.sh",
        "larp.sh",
        "vodka.exe",
        "vodka/vodka.exe",
        "larp.exe",
        "bin/larp.exe",
        "amd/bin/larp.exe",
    ];

    candidates
        .iter()
        .map(|rel| larp_folder.join(rel))
        .chain(std::iter::once(dev_release_dir(larp_folder).join("larp.exe")))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("coop-launcher-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires two local campaign fixtures (read only)"]
    fn verify_local_campaign_copies() {
        use coop_proto::save_sync::*;
        use std::os::unix::fs::symlink;
        fn copy_tree(from: &Path, to: &Path) {
            fs::create_dir_all(to).unwrap();
            for entry in fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let dest = to.join(entry.file_name());
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    copy_tree(&entry.path(), &dest);
                } else {
                    assert!(kind.is_file());
                    fs::copy(entry.path(), dest).unwrap();
                }
            }
        }
        let root = temp_dir("local-copies");
        let guest = root.join("shared");
        let host = root.join("host");
        copy_tree(Path::new(&std::env::var_os("QA_GUEST_SAVES").unwrap()), &guest);
        copy_tree(Path::new(&std::env::var_os("QA_HOST_SAVES").unwrap()), &host);
        let link = root.join("data/7952987A/saves");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink("../../shared", &link).unwrap();
        let live = resolve_saves_dir(&root).unwrap();
        assert_eq!(live, guest.canonicalize().unwrap());
        let solo = pack_saves_dir(&live).unwrap();
        let campaign = pack_saves_dir(&host).unwrap();
        assert_ne!(solo.digest_hex, campaign.digest_hex);
        for _ in 0..2 {
            apply_bundle_to_saves(&live, &campaign.bytes).unwrap();
            assert_eq!(pack_saves_dir(&link).unwrap().digest_hex, campaign.digest_hex);
        }
        restore_solo_saves(&live).unwrap();
        assert_eq!(pack_saves_dir(&link).unwrap().digest_hex, solo.digest_hex);
        assert!(link.is_symlink() && !has_solo_backup(&live) && read_sync_marker(&live).is_none());
        eprintln!("Verified {} host and {} guest gameplay files", campaign.file_count, solo.file_count);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_campaign_roundtrip_shares_one_backup_across_installations() {
        use coop_proto::save_sync::*;
        use std::os::unix::fs::symlink;
        let root = temp_dir("linked-campaign");
        let target = root.join("shared");
        let source = root.join("host");
        let relative = "0000000000000001/game/Player~1/v1";
        for (dir, data) in [(&target, b"solo"), (&source, b"coop")] {
            fs::create_dir_all(dir.join(relative)).unwrap();
            fs::write(dir.join(relative).join("0"), data).unwrap();
        }
        let a = root.join("a/data/7952987A/saves");
        let b = root.join("b/data/7952987A/saves");
        for alias in [&a, &b] {
            fs::create_dir_all(alias.parent().unwrap()).unwrap();
            symlink("../../../shared", alias).unwrap();
        }
        let first = resolve_saves_dir(&root.join("a")).unwrap();
        let second = resolve_saves_dir(&root.join("b")).unwrap();
        assert_eq!(first, second);
        let bundle = pack_saves_dir(&source).unwrap();
        apply_bundle_to_saves(&first, &bundle.bytes).unwrap();
        assert_eq!(fs::read(b.join(relative).join("0")).unwrap(), b"coop");
        assert!(has_solo_backup(&second));
        restore_solo_saves(&second).unwrap();
        assert_eq!(fs::read(a.join(relative).join("0")).unwrap(), b"solo");
        assert!(a.is_symlink() && b.is_symlink());
        fs::write(target.join("unrelated"), b"keep").unwrap();
        assert!(resolve_save_target(&a).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dll_lifecycle_not_installed_install_up_to_date_update_uninstall() {
        let root = temp_dir("dll");
        let larp = root.join("larp");
        fs::create_dir_all(&larp).unwrap();
        let bundled = root.join("bundled_larp_coop.dll");
        fs::write(&bundled, b"dll-v1-bytes").unwrap();

        let s1 = check_dll_status(&larp, Some(&bundled));
        let target = match s1 {
            DllStatus::NotInstalled { target, .. } => target,
            other => panic!("expected NotInstalled, got {other:?}"),
        };
        assert!(target.ends_with("mods/larp_coop.dll") || target.ends_with(r"mods\larp_coop.dll"));

        install_dll(&bundled, &target).unwrap();
        assert!(matches!(check_dll_status(&larp, Some(&bundled)), DllStatus::InstalledUpToDate { .. }));

        fs::write(&bundled, b"dll-v2-bytes-updated").unwrap();
        assert!(matches!(check_dll_status(&larp, Some(&bundled)), DllStatus::UpdateAvailable { .. }));

        install_dll(&bundled, &target).unwrap();
        assert!(matches!(check_dll_status(&larp, Some(&bundled)), DllStatus::InstalledUpToDate { .. }));

        uninstall_dll(&target).unwrap();
        assert!(matches!(check_dll_status(&larp, Some(&bundled)), DllStatus::NotInstalled { .. }));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn crash_log_resolves_next_to_game_log() {
        let root = temp_dir("crash");
        let larp = root.join("larp");
        fs::create_dir_all(larp.join("logs")).unwrap();
        assert_eq!(resolve_game_log(&larp), larp.join("logs").join("larp-coop.log"));
        assert_eq!(resolve_crash_log(&larp), larp.join("logs").join("larp-coop-crash.log"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn conflicting_mods_detects_disable_and_restores_third_party_dlls() {
        let root = temp_dir("conflicts");
        let larp = root.join("larp");
        fs::create_dir_all(larp.join("bin").join("mods")).unwrap();
        fs::create_dir_all(larp.join("mods")).unwrap();
        fs::write(larp.join("bin").join("larp.exe"), b"stub").unwrap();
        fs::write(larp.join("bin").join("mods").join(DLL_NAME), b"coop").unwrap();
        let trainer = larp.join("mods").join("other_trainer.dll");
        fs::write(&trainer, b"trainer").unwrap();

        let conflicts = find_conflicting_mods(&larp);
        assert_eq!(conflicts, vec![trainer.clone()]);

        assert_eq!(disable_conflicting_mods(&conflicts).unwrap(), 1);
        assert!(find_conflicting_mods(&larp).is_empty());

        let disabled = find_disabled_mods(&larp);
        assert_eq!(disabled.len(), 1);
        assert_eq!(restore_disabled_mods(&disabled).unwrap(), 1);
        assert_eq!(find_conflicting_mods(&larp), vec![trainer]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn source_tree_build_mods_dir_is_installed_to_and_scanned() {
        let root = temp_dir("devtree");
        let larp = root.join("larp");
        let release = dev_release_dir(&larp);
        fs::create_dir_all(release.join("mods")).unwrap();
        fs::create_dir_all(larp.join("amd").join("bin").join("mods")).unwrap();
        fs::write(release.join("larp.exe"), b"stub").unwrap();
        assert!(release.ends_with(Path::new("src").join("target").join("x86_64-pc-windows-msvc").join("release")));
        assert!(looks_like_larp_folder(&larp));
        assert_eq!(find_game_entrypoint(&larp), Some(release.join("larp.exe")));

        // The source-tree build wins over `amd/bin` unless `LARP_BUILD=amd` or `LARP_BUILD=vodka`.
        assert_eq!(resolve_mods_dir_for(&larp, false, false), release.join("mods"));
        assert_eq!(resolve_mods_dir_for(&larp, true, false), larp.join("amd").join("bin").join("mods"));
        assert!(all_mod_scan_dirs(&larp).contains(&release.join("mods")));

        // A leftover third-party mod in the source-tree `mods/` is found.
        let leftover = release.join("mods").join("leftover_trainer.dll");
        fs::write(&leftover, b"trainer").unwrap();
        if !amd_build_selected() && !vodka_build_selected() {
            fs::write(release.join("mods").join(DLL_NAME), b"coop").unwrap();
            assert_eq!(find_conflicting_mods(&larp), vec![leftover.clone()]);
        } else {
            assert!(find_conflicting_mods(&larp).contains(&leftover));
        }

        // Without the executable, the folder layout falls back as before.
        fs::remove_file(release.join("larp.exe")).unwrap();
        assert_eq!(resolve_mods_dir_for(&larp, false, false), larp.join("amd").join("bin").join("mods"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn vodka_folder_layout_version_tag_and_duplicate_cleanup_work_cleanly() {
        let root = temp_dir("vodka");
        let vodka = root.join("vodka");
        fs::create_dir_all(vodka.join("mods")).unwrap();
        fs::create_dir_all(vodka.join("bin").join("mods")).unwrap();
        fs::write(vodka.join("vodka.exe"), b"stub").unwrap();
        fs::write(vodka.join("vodka-launcher.exe"), b"stub").unwrap();

        assert!(looks_like_larp_folder(&vodka));
        assert_eq!(resolve_mods_dir_for(&vodka, false, false), vodka.join("mods"));
        assert!(find_game_entrypoint(&vodka).is_some());

        let bundled = root.join("new_larp_coop.dll");
        fs::write(&bundled, b"PE\0\0LARP_COOP_VER=2.0.0-alpha.49\0tail").unwrap();
        assert_eq!(read_dll_version(&bundled).as_deref(), Some("2.0.0-alpha.49"));

        // Stale copy placed only in secondary `bin/mods/` gets migrated to canonical `vodka/mods/` and disabled.
        let stale = vodka.join("bin").join("mods").join(DLL_NAME);
        fs::write(&stale, b"old-dll-bytes").unwrap();
        let (updated, cleaned) = sync_installed_dlls(&bundled, &vodka).unwrap();
        assert!(updated);
        assert_eq!(cleaned, 1);
        assert!(!stale.exists());
        assert!(vodka.join("bin").join("mods").join("larp_coop.dll.disabled").is_file());
        match check_dll_status(&vodka, Some(&bundled)) {
            DllStatus::InstalledUpToDate { version, .. } => assert_eq!(version.as_deref(), Some("2.0.0-alpha.49")),
            other => panic!("expected InstalledUpToDate, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn interrupted_staged_swap_is_detected_and_blocks_launch_for_direct_saves() {
        use coop_proto::save_sync::*;

        let root = temp_dir("staged-direct");
        let larp = root.join("larp");
        let saves = larp.join("data/7952987A/saves");
        let rel = "0000000000000001/game/Player~1/v1";
        fs::create_dir_all(saves.join(rel)).unwrap();
        fs::write(saves.join(rel).join("0"), b"solo-progress").unwrap();

        // 1. Clean state is Ready and allowed to launch.
        let clean = inspect_saves_state_for(&larp, false, false);
        assert_eq!(clean, SavesCheck::Ready { active_dir: saves.clone() });
        assert!(clean.launch_block_reason().is_none());

        // 2. Simulate interruption mid-swap: `saves` moved to `saves.sync-previous`, `saves.sync-stage` left behind.
        let prev = saves.with_file_name(SYNC_PREVIOUS_DIR_NAME);
        let stage = saves.with_file_name(SYNC_STAGE_DIR_NAME);
        fs::rename(&saves, &prev).unwrap();
        fs::create_dir_all(stage.join(rel)).unwrap();
        fs::write(stage.join(rel).join("0"), b"staged-coop").unwrap();

        let mid = inspect_saves_state_for(&larp, false, false);
        match &mid {
            SavesCheck::RecoveryRequired(rec) => {
                assert!(!rec.active_exists);
                assert!(!rec.via_symlink);
                assert_eq!(rec.previous_dir.as_deref(), Some(prev.as_path()));
                assert_eq!(rec.stage_dir.as_deref(), Some(stage.as_path()));
                assert!(rec.blocks_game_launch());
            }
            other => panic!("expected RecoveryRequired, got {other:?}"),
        }
        assert!(mid.launch_block_reason().is_some(), "must never launch with missing active saves dir");
        assert!(resolve_saves_dir(&larp).is_none());
        // Both preserved artifacts remain untouched on disk.
        assert_eq!(fs::read(prev.join(rel).join("0")).unwrap(), b"solo-progress");
        assert_eq!(fs::read(stage.join(rel).join("0")).unwrap(), b"staged-coop");

        // 3. Simulate crash during staging before rename (`saves` intact, only `saves.sync-stage` left behind).
        fs::rename(&prev, &saves).unwrap();
        let staged_only = inspect_saves_state_for(&larp, false, false);
        assert!(matches!(
            staged_only,
            SavesCheck::RecoveryRequired(ref rec) if rec.active_exists && rec.previous_dir.is_none() && rec.stage_dir.is_some()
        ));
        assert!(staged_only.launch_block_reason().is_some());
        fs::remove_dir_all(&stage).unwrap();

        // 4. Marker blocker directory at `saves.coop-synced.txt` fails closed without corrupting `saves`
        //    or orphaning `saves.solo-backup`, and launcher detects invalid marker + crash-leftover pending marker.
        let host = root.join("host");
        fs::create_dir_all(host.join(rel)).unwrap();
        fs::write(host.join(rel).join("0"), b"host-campaign").unwrap();
        let bundle = pack_saves_dir(&host).unwrap();
        let marker_blocker = sync_marker_path(&saves);
        fs::create_dir(&marker_blocker).unwrap();
        assert!(apply_bundle_to_saves(&saves, &bundle.bytes).is_err());
        assert_eq!(fs::read(saves.join(rel).join("0")).unwrap(), b"solo-progress");
        assert!(!solo_backup_dir(&saves).exists(), "failed apply must not orphan saves.solo-backup");
        let after_invalid_marker = inspect_saves_state_for(&larp, false, false);
        match &after_invalid_marker {
            SavesCheck::RecoveryRequired(rec) => {
                assert!(rec.active_exists);
                assert!(rec.previous_dir.is_none());
                assert!(rec.stage_dir.is_none());
                assert!(rec.invalid_marker.is_some());
            }
            other => panic!("expected invalid marker recovery detection, got {other:?}"),
        }
        assert!(resolve_saves_dir(&larp).is_none());
        fs::remove_dir(&marker_blocker).unwrap();

        let pending = saves.with_file_name(SYNC_MARKER_PENDING_NAME);
        fs::write(&pending, b"interrupted-marker").unwrap();
        let after_pending = inspect_saves_state_for(&larp, false, false);
        match &after_pending {
            SavesCheck::RecoveryRequired(rec) => {
                assert!(rec.active_exists);
                assert!(rec.previous_dir.is_none());
                assert!(rec.stage_dir.is_none());
                assert!(rec.pending_marker.is_some());
            }
            other => panic!("expected pending marker recovery detection, got {other:?}"),
        }
        assert!(resolve_saves_dir(&larp).is_none());

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_save_interrupted_swap_and_edge_cases_are_handled_safely() {
        use coop_proto::save_sync::*;
        use std::os::unix::fs::symlink;

        let root = temp_dir("staged-linked");
        let shared = root.join("shared");
        let host = root.join("host");
        let rel = "0000000000000001/game/Player~1/v1";
        for (dir, data) in [(&shared, b"solo-linked"), (&host, b"coop-linked")] {
            fs::create_dir_all(dir.join(rel)).unwrap();
            fs::write(dir.join(rel).join("0"), data).unwrap();
        }

        // Two installations pointing at the same shared campaign (one direct symlink, one 2-hop chain).
        let inst_a = root.join("inst_a");
        let inst_b = root.join("inst_b");
        let link_a = inst_a.join("data/7952987A/saves");
        let hop = root.join("hop_link");
        let link_b = inst_b.join("data/7952987A/saves");
        fs::create_dir_all(link_a.parent().unwrap()).unwrap();
        fs::create_dir_all(link_b.parent().unwrap()).unwrap();
        symlink("../../../shared", &link_a).unwrap();
        symlink("shared", &hop).unwrap();
        symlink("../../../hop_link", &link_b).unwrap();

        let canon_shared = shared.canonicalize().unwrap();
        assert_eq!(inspect_saves_state_for(&inst_a, false, false), SavesCheck::Ready { active_dir: canon_shared.clone() });
        assert_eq!(inspect_saves_state_for(&inst_b, false, false), SavesCheck::Ready { active_dir: canon_shared.clone() });

        // Simulate interrupted swap mid-rename: `shared` moved to `saves.sync-previous`, leaving BOTH symlinks dangling!
        let prev = canon_shared.with_file_name(SYNC_PREVIOUS_DIR_NAME);
        let stage = canon_shared.with_file_name(SYNC_STAGE_DIR_NAME);
        fs::rename(&canon_shared, &prev).unwrap();
        fs::create_dir_all(stage.join(rel)).unwrap();
        fs::write(stage.join(rel).join("0"), b"staged-linked").unwrap();

        for inst in [&inst_a, &inst_b] {
            let check = inspect_saves_state_for(inst, false, false);
            match &check {
                SavesCheck::RecoveryRequired(rec) => {
                    assert!(!rec.active_exists);
                    assert!(rec.via_symlink);
                    assert_eq!(rec.active_dir, canon_shared);
                    assert_eq!(rec.previous_dir.as_deref(), Some(prev.as_path()));
                    assert_eq!(rec.stage_dir.as_deref(), Some(stage.as_path()));
                    assert!(rec.blocks_game_launch());
                }
                other => panic!("expected linked RecoveryRequired for {}, got {other:?}", inst.display()),
            }
            assert!(check.launch_block_reason().is_some());
            assert!(resolve_saves_dir(inst).is_none());
        }
        // Preserved copies & symlinks remain untouched.
        assert!(link_a.is_symlink() && link_b.is_symlink());
        assert_eq!(fs::read(prev.join(rel).join("0")).unwrap(), b"solo-linked");
        assert_eq!(fs::read(stage.join(rel).join("0")).unwrap(), b"staged-linked");

        // Restore cleanly and verify amd_build_selected routing + unsafe targets.
        fs::remove_dir_all(&stage).unwrap();
        fs::rename(&prev, &canon_shared).unwrap();

        // Regular file at `saves` is rejected and blocks launch.
        let bad_file_inst = root.join("file_inst");
        fs::create_dir_all(bad_file_inst.join("data/7952987A")).unwrap();
        fs::write(bad_file_inst.join("data/7952987A/saves"), b"not-a-dir").unwrap();
        let file_check = inspect_saves_state_for(&bad_file_inst, false, false);
        assert!(matches!(file_check, SavesCheck::InvalidTarget { missing_active: true, .. }));
        assert!(file_check.launch_block_reason().is_some());

        // Case-insensitive `SAVES.*` symlink target is rejected.
        let reserved_target = root.join("SAVES.solo-backup");
        fs::create_dir_all(&reserved_target).unwrap();
        let res_inst = root.join("res_inst");
        let res_link = res_inst.join("data/7952987A/saves");
        fs::create_dir_all(res_link.parent().unwrap()).unwrap();
        symlink("../../../SAVES.solo-backup", &res_link).unwrap();
        assert!(matches!(
            inspect_saves_state_for(&res_inst, false, false),
            SavesCheck::InvalidTarget { .. }
        ));

        // Ancestor symlink target (even with 16-hex-char child) is rejected.
        let anc_root = root.join("anc_target");
        let anc_inst = anc_root.join("0000000000000001");
        let anc_link = anc_inst.join("data/7952987A/saves");
        fs::create_dir_all(anc_link.parent().unwrap()).unwrap();
        symlink("../../../..", &anc_link).unwrap();
        assert!(matches!(
            inspect_saves_state_for(&anc_inst, false, false),
            SavesCheck::InvalidTarget { .. }
        ));

        // Symlink cycle terminates cleanly and blocks launch.
        let cyc_inst = root.join("cyc_inst");
        let cyc_a = cyc_inst.join("data/7952987A/saves");
        let cyc_b = cyc_inst.join("data/7952987A/other");
        fs::create_dir_all(cyc_a.parent().unwrap()).unwrap();
        symlink("other", &cyc_a).unwrap();
        symlink("saves", &cyc_b).unwrap();
        let cyc_check = inspect_saves_state_for(&cyc_inst, false, false);
        assert!(matches!(cyc_check, SavesCheck::InvalidTarget { missing_active: true, .. }));
        assert!(cyc_check.launch_block_reason().is_some());

        // Ancestor `data/7952987A` symlink shared across two installs performs safe roundtrip.
        let shared_profile = root.join("shared_7952987A");
        fs::create_dir_all(shared_profile.join("saves").join(rel)).unwrap();
        fs::write(shared_profile.join("saves").join(rel).join("0"), b"profile-solo").unwrap();
        let p_a = root.join("prof_a");
        let p_b = root.join("prof_b");
        for p in [&p_a, &p_b] {
            fs::create_dir_all(p.join("data")).unwrap();
            symlink("../../shared_7952987A", p.join("data/7952987A")).unwrap();
        }
        let s_a = resolve_saves_dir(&p_a).unwrap();
        let s_b = resolve_saves_dir(&p_b).unwrap();
        let bundle = pack_saves_dir(&host).unwrap();
        apply_bundle_to_saves(&s_a, &bundle.bytes).unwrap();
        assert!(has_solo_backup(&s_b));
        assert_eq!(fs::read(s_b.join(rel).join("0")).unwrap(), b"coop-linked");
        restore_solo_saves(&s_b).unwrap();
        assert_eq!(fs::read(s_a.join(rel).join("0")).unwrap(), b"profile-solo");

        // `amd_selected` chooses `amd/data/7952987A/saves` even when `data/7952987A` also exists.
        let multi = root.join("multi_build");
        fs::create_dir_all(multi.join("data/7952987A/saves")).unwrap();
        fs::create_dir_all(multi.join("amd/data/7952987A/saves")).unwrap();
        assert_eq!(
            inspect_saves_state_for(&multi, true, false),
            SavesCheck::Ready { active_dir: multi.join("amd/data/7952987A/saves") }
        );
        assert_eq!(
            inspect_saves_state_for(&multi, false, false),
            SavesCheck::Ready { active_dir: multi.join("data/7952987A/saves") }
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn interrupted_save_restoration_preserves_solo_and_settings_across_all_crash_points() {
        use coop_proto::save_sync::*;

        let root = temp_dir("interrupted-restore-direct");
        let larp = root.join("larp");
        let host = root.join("host");
        let saves = larp.join("data/7952987A/saves");
        let xuid_scid = "0009000000000001/00000000-0000-0000-0000-00007952987a";
        let guest_slot = format!("{xuid_scid}/SARC0000~solo/v1");
        let host_slot = format!("{xuid_scid}/SARC0015~host/v5");
        let settings_slot = format!("{xuid_scid}/SettingsProfileSettings~111/v1");

        // Build isolated temporary Guest solo + Guest settings and Host campaign + Host settings fixtures.
        fs::create_dir_all(saves.join(&guest_slot)).unwrap();
        fs::write(saves.join(&guest_slot).join("0"), b"guest-solo-campaign-15pct").unwrap();
        fs::create_dir_all(saves.join(&settings_slot)).unwrap();
        fs::write(saves.join(&settings_slot).join("0"), b"guest-1080p-controls").unwrap();

        fs::create_dir_all(host.join(&host_slot)).unwrap();
        fs::write(host.join(&host_slot).join("0"), b"host-coop-campaign-60pct").unwrap();
        fs::create_dir_all(host.join(&settings_slot)).unwrap();
        fs::write(host.join(&settings_slot).join("0"), b"host-4k-settings").unwrap();

        let bundle = pack_saves_dir(&host).unwrap();
        apply_bundle_to_saves(&saves, &bundle.bytes).unwrap();
        assert!(has_solo_backup(&saves));
        assert!(read_sync_marker(&saves).is_some());
        assert_eq!(fs::read(saves.join(&host_slot).join("0")).unwrap(), b"host-coop-campaign-60pct");
        assert_eq!(fs::read(saves.join(&settings_slot).join("0")).unwrap(), b"guest-1080p-controls");

        let prev = saves.with_file_name(SYNC_PREVIOUS_DIR_NAME);
        let stage = saves.with_file_name(SYNC_STAGE_DIR_NAME);
        let backup = solo_backup_dir(&saves);
        let marker = sync_marker_path(&saves);

        // 1. Crash during restore staging: `saves.sync-stage` left behind alongside active `saves` + `saves.solo-backup`.
        fs::create_dir_all(stage.join(&guest_slot)).unwrap();
        fs::write(stage.join(&guest_slot).join("0"), b"partial-staged-restore").unwrap();
        let st1 = inspect_saves_state_for(&larp, false, false);
        assert!(matches!(st1, SavesCheck::RecoveryRequired(ref r) if r.active_exists && r.stage_dir.is_some()));
        assert!(st1.launch_block_reason().is_some());
        assert!(resolve_saves_dir(&larp).is_none());
        // Host server args must not expose `--save-dir` while recovery is pending.
        let cfg = crate::config::LauncherConfig {
            secret: "secret123456".into(),
            larp_folder: larp.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let srv_args = crate::config::build_server_args(&cfg, None).unwrap();
        assert!(!srv_args.iter().any(|a| a == "--save-dir"));
        // After inspection & removing only the stale stage dir, restore succeeds cleanly.
        fs::remove_dir_all(&stage).unwrap();
        assert_eq!(inspect_saves_state_for(&larp, false, false), SavesCheck::Ready { active_dir: saves.clone() });

        // 2. Crash mid-rename during restore: `saves` moved to `saves.sync-previous`, `saves.sync-stage` has restored solo+settings, active `saves` MISSING.
        fs::rename(&saves, &prev).unwrap();
        fs::create_dir_all(stage.join(&guest_slot)).unwrap();
        fs::write(stage.join(&guest_slot).join("0"), b"guest-solo-campaign-15pct").unwrap();
        fs::create_dir_all(stage.join(&settings_slot)).unwrap();
        fs::write(stage.join(&settings_slot).join("0"), b"guest-1080p-controls").unwrap();

        let st2 = inspect_saves_state_for(&larp, false, false);
        assert!(matches!(
            st2,
            SavesCheck::RecoveryRequired(ref r) if !r.active_exists && r.previous_dir.is_some() && r.stage_dir.is_some()
        ));
        assert!(st2.launch_block_reason().is_some(), "must never launch with missing active saves dir");
        assert!(resolve_saves_dir(&larp).is_none());
        // Calling restore_solo_saves directly must refuse while `saves.sync-previous` exists and touch nothing.
        assert!(restore_solo_saves(&saves).is_err());
        assert!(!saves.exists());
        assert_eq!(fs::read(prev.join(&host_slot).join("0")).unwrap(), b"host-coop-campaign-60pct");
        assert_eq!(fs::read(stage.join(&guest_slot).join("0")).unwrap(), b"guest-solo-campaign-15pct");
        assert_eq!(fs::read(backup.join(&guest_slot).join("0")).unwrap(), b"guest-solo-campaign-15pct");

        // 3. Crash after rename (`stage` -> `saves`) but before removing `saves.sync-previous` or `saves.solo-backup`.
        fs::rename(&stage, &saves).unwrap();
        let st3 = inspect_saves_state_for(&larp, false, false);
        assert!(matches!(
            st3,
            SavesCheck::RecoveryRequired(ref r) if r.active_exists && r.previous_dir.is_some() && r.stage_dir.is_none()
        ));
        assert!(st3.launch_block_reason().is_some());
        assert!(restore_solo_saves(&saves).is_err());
        // Roll back `prev` -> `saves` so we can also test marker-removal rollback and missing-active guard.
        fs::remove_dir_all(&saves).unwrap();
        fs::rename(&prev, &saves).unwrap();
        assert_eq!(inspect_saves_state_for(&larp, false, false), SavesCheck::Ready { active_dir: saves.clone() });

        // 4. Marker removal failure during `restore_solo_saves`: rolls back cleanly and preserves `saves.solo-backup`!
        fs::remove_file(&marker).unwrap();
        fs::create_dir(&marker).unwrap();
        assert!(restore_solo_saves(&saves).is_err());
        assert!(has_solo_backup(&saves), "failed restore must never delete the solo backup");
        assert_eq!(fs::read(saves.join(&host_slot).join("0")).unwrap(), b"host-coop-campaign-60pct");
        assert_eq!(fs::read(saves.join(&settings_slot).join("0")).unwrap(), b"guest-1080p-controls");
        assert!(!prev.exists() && !stage.exists());
        fs::remove_dir(&marker).unwrap();
        fs::write(&marker, b"restored-marker").unwrap();

        // 5. Active `saves` missing while `saves.solo-backup` / marker still exist (no `sync-previous`/`sync-stage`):
        //    must report RecoveryRequired and block game launch instead of treating it as Ready.
        let displaced = root.join("displaced_saves");
        fs::rename(&saves, &displaced).unwrap();
        let st5 = inspect_saves_state_for(&larp, false, false);
        match &st5 {
            SavesCheck::RecoveryRequired(rec) => {
                assert!(!rec.active_exists);
                assert!(rec.blocks_game_launch());
                let summary = rec.summary();
                assert!(summary.contains(SOLO_BACKUP_DIR_NAME), "summary should name preserved backup: {summary}");
                assert!(!summary.contains("found  ("), "summary must never render blank found list: {summary}");
            }
            other => panic!("expected RecoveryRequired for missing active saves beside backup, got {other:?}"),
        }
        assert!(st5.launch_block_reason().is_some());
        assert!(resolve_saves_dir(&larp).is_none());

        // 6. Put displaced `saves` back and complete a clean solo restoration verifying exact solo + settings!
        fs::rename(&displaced, &saves).unwrap();
        assert_eq!(inspect_saves_state_for(&larp, false, false), SavesCheck::Ready { active_dir: saves.clone() });
        let restored_count = restore_solo_saves(&saves).unwrap();
        assert_eq!(restored_count, 1);
        assert_eq!(fs::read(saves.join(&guest_slot).join("0")).unwrap(), b"guest-solo-campaign-15pct");
        assert!(!saves.join(&host_slot).exists());
        assert_eq!(fs::read(saves.join(&settings_slot).join("0")).unwrap(), b"guest-1080p-controls");
        assert!(!has_solo_backup(&saves) && read_sync_marker(&saves).is_none());
        assert_eq!(inspect_saves_state_for(&larp, false, false), SavesCheck::Ready { active_dir: saves });

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_interrupted_save_restoration_preserves_symlinks_and_surfaces_recovery_over_stray_files() {
        use coop_proto::save_sync::*;
        use std::os::unix::fs::symlink;

        let root = temp_dir("interrupted-restore-linked");
        let shared = root.join("shared_saves");
        let host = root.join("host_saves");
        let xuid_scid = "0009000000000001/00000000-0000-0000-0000-00007952987a";
        let guest_slot = format!("{xuid_scid}/SARC0000~solo/v1");
        let host_slot = format!("{xuid_scid}/SARC0015~host/v2");
        let settings_slot = format!("{xuid_scid}/SettingsProfileSettings~111/v1");

        fs::create_dir_all(shared.join(&guest_slot)).unwrap();
        fs::write(shared.join(&guest_slot).join("0"), b"linked-solo-save").unwrap();
        fs::create_dir_all(shared.join(&settings_slot)).unwrap();
        fs::write(shared.join(&settings_slot).join("0"), b"linked-guest-settings").unwrap();
        fs::create_dir_all(host.join(&host_slot)).unwrap();
        fs::write(host.join(&host_slot).join("0"), b"linked-host-save").unwrap();

        let inst = root.join("inst");
        let link = inst.join("data/7952987A/saves");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink("../../../shared_saves", &link).unwrap();

        let live = resolve_saves_dir(&inst).unwrap();
        let bundle = pack_saves_dir(&host).unwrap();
        apply_bundle_to_saves(&live, &bundle.bytes).unwrap();
        assert!(has_solo_backup(&live));

        // 1. Even if a stray file landed in `shared_saves`, an interrupted swap (`saves.sync-previous`)
        //    MUST surface as `RecoveryRequired` (blocking launch) instead of `InvalidTarget { missing_active: false }`.
        let prev = live.with_file_name(SYNC_PREVIOUS_DIR_NAME);
        fs::write(live.join("desktop.ini"), b"stray").unwrap();
        fs::create_dir_all(&prev).unwrap();
        let check = inspect_saves_state_for(&inst, false, false);
        assert!(matches!(check, SavesCheck::RecoveryRequired(ref r) if r.via_symlink && r.previous_dir.is_some()));
        assert!(check.launch_block_reason().is_some());
        fs::remove_dir_all(&prev).unwrap();
        fs::remove_file(live.join("desktop.ini")).unwrap();

        // 2. Dangling symlink with preserved `saves.solo-backup` (no `sync-previous`/`sync-stage`)
        //    must also report `RecoveryRequired` and block game launch.
        let displaced = root.join("displaced_shared");
        fs::rename(&live, &displaced).unwrap();
        let dangling = inspect_saves_state_for(&inst, false, false);
        assert!(matches!(dangling, SavesCheck::RecoveryRequired(ref r) if !r.active_exists && r.via_symlink));
        assert!(dangling.launch_block_reason().is_some());
        assert!(link.is_symlink());

        // 3. Recover target and complete solo restoration keeping the symlink and guest settings intact.
        fs::rename(&displaced, &live).unwrap();
        let n = restore_solo_saves(&live).unwrap();
        assert_eq!(n, 1);
        assert!(link.is_symlink());
        assert_eq!(fs::read(link.join(&guest_slot).join("0")).unwrap(), b"linked-solo-save");
        assert_eq!(fs::read(link.join(&settings_slot).join("0")).unwrap(), b"linked-guest-settings");
        assert!(!has_solo_backup(&live));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn launcher_detects_stale_backup_without_marker_and_partial_backup_tmp() {
        use coop_proto::save_sync::*;

        let root = temp_dir("stale-backup-detect");
        let larp = root.join("larp");
        let saves = larp.join("data/7952987A/saves");
        let slot = "0009000000000001/00000000-0000-0000-0000-00007952987a/SARC0000~solo/v1";
        fs::create_dir_all(saves.join(slot)).unwrap();
        fs::write(saves.join(slot).join("0"), b"solo-v2").unwrap();

        // 1. Stale saves.solo-backup left on disk after restore deleted saves.coop-synced.txt:
        //    launcher MUST report RecoveryRequired and refuse resolve_saves_dir!
        let backup = solo_backup_dir(&saves);
        fs::create_dir_all(backup.join(slot)).unwrap();
        fs::write(backup.join(slot).join("0"), b"stale-solo-v1").unwrap();
        let check1 = inspect_saves_state_for(&larp, false, false);
        assert!(
            matches!(check1, SavesCheck::RecoveryRequired(_)),
            "stale saves.solo-backup without sync marker must report RecoveryRequired, got {check1:?}"
        );
        assert!(resolve_saves_dir(&larp).is_none());
        fs::remove_dir_all(&backup).unwrap();

        // 2. Partial backup copy (saves.solo-backup.tmp) left on disk:
        //    launcher MUST report RecoveryRequired and refuse resolve_saves_dir!
        let backup_tmp = saves.with_file_name(SOLO_BACKUP_TMP_DIR_NAME);
        fs::create_dir_all(backup_tmp.join(slot)).unwrap();
        fs::write(backup_tmp.join(slot).join("0"), b"partial-copy").unwrap();
        let check2 = inspect_saves_state_for(&larp, false, false);
        match &check2 {
            SavesCheck::RecoveryRequired(rec) => {
                assert!(rec.backup_tmp_dir.is_some());
                assert!(rec.summary().contains(SOLO_BACKUP_TMP_DIR_NAME));
            }
            other => panic!("partial saves.solo-backup.tmp must report RecoveryRequired, got {other:?}"),
        }
        assert!(resolve_saves_dir(&larp).is_none());
        fs::remove_dir_all(&backup_tmp).unwrap();

        // 3. Two consecutive cycles with different solo content & unrelated sibling file preserved.
        let sibling_note = saves.with_file_name("my_unrelated_notes.txt");
        fs::write(&sibling_note, b"keep-sibling").unwrap();
        let host = root.join("host");
        let host_slot = "0009000000000001/00000000-0000-0000-0000-00007952987a/SARC0015~host/v5";
        fs::create_dir_all(host.join(host_slot)).unwrap();
        fs::write(host.join(host_slot).join("0"), b"coop-1").unwrap();
        let b1 = pack_saves_dir(&host).unwrap();
        apply_bundle_to_saves(&saves, &b1.bytes).unwrap();
        restore_solo_saves(&saves).unwrap();
        assert_eq!(fs::read(saves.join(slot).join("0")).unwrap(), b"solo-v2");
        assert_eq!(inspect_saves_state_for(&larp, false, false), SavesCheck::Ready { active_dir: saves.clone() });

        fs::write(saves.join(slot).join("0"), b"solo-v3-new-chapter").unwrap();
        fs::write(host.join(host_slot).join("0"), b"coop-2").unwrap();
        let b2 = pack_saves_dir(&host).unwrap();
        let out2 = apply_bundle_to_saves(&saves, &b2.bytes).unwrap();
        assert!(matches!(out2.backup, BackupOutcome::Created(_)));
        restore_solo_saves(&saves).unwrap();
        assert_eq!(fs::read(saves.join(slot).join("0")).unwrap(), b"solo-v3-new-chapter");
        assert_eq!(fs::read(&sibling_note).unwrap(), b"keep-sibling");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // Linked saves: stale backup without marker AND partial backup tmp must both surface RecoveryRequired
            // while keeping the symlink intact and refusing sync over two cycles.
            let shared = root.join("shared_linked");
            fs::create_dir_all(shared.join(slot)).unwrap();
            fs::write(shared.join(slot).join("0"), b"linked-solo-1").unwrap();
            let linked_inst = root.join("linked_inst");
            let link = linked_inst.join("data/7952987A/saves");
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink("../../../shared_linked", &link).unwrap();

            let live = resolve_saves_dir(&linked_inst).unwrap();
            apply_bundle_to_saves(&live, &b1.bytes).unwrap();
            let l_backup = solo_backup_dir(&live);
            let saved_stale = root.join("saved_linked_stale");
            fs::create_dir_all(saved_stale.join(slot)).unwrap();
            fs::copy(l_backup.join(slot).join("0"), saved_stale.join(slot).join("0")).unwrap();
            restore_solo_saves(&live).unwrap();
            fs::rename(&saved_stale, &l_backup).unwrap();
            fs::write(live.join(slot).join("0"), b"linked-solo-2").unwrap();

            let linked_stale = inspect_saves_state_for(&linked_inst, false, false);
            assert!(
                matches!(linked_stale, SavesCheck::RecoveryRequired(ref r) if r.via_symlink && r.stale_backup.is_some()),
                "linked stale backup must surface RecoveryRequired, got {linked_stale:?}"
            );
            assert!(resolve_saves_dir(&linked_inst).is_none());
            assert!(apply_bundle_to_saves(&live, &b2.bytes).is_err());
            assert_eq!(fs::read(live.join(slot).join("0")).unwrap(), b"linked-solo-2");
            assert!(link.is_symlink());

            fs::remove_dir_all(&l_backup).unwrap();
            let live2 = resolve_saves_dir(&linked_inst).unwrap();
            apply_bundle_to_saves(&live2, &b2.bytes).unwrap();
            restore_solo_saves(&live2).unwrap();
            assert_eq!(fs::read(link.join(slot).join("0")).unwrap(), b"linked-solo-2");
            assert!(link.is_symlink());
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sa4_and_sa6_launcher_repro_blocks_all_recovery_dangling_parent_and_disabled_overwrite() {
        use coop_proto::save_sync::*;

        let root = temp_dir("sa-launcher-repro");
        let larp = root.join("larp");
        let saves = larp.join("data/7952987A/saves");
        let slot = "0009000000000001/00000000-0000-0000-0000-00007952987a/SARC0000~solo/v1";
        fs::create_dir_all(saves.join(slot)).unwrap();
        fs::write(saves.join(slot).join("0"), b"solo-progress").unwrap();

        // SA-6a: pending_marker / backup_tmp_dir / stale_backup / invalid_marker (incl. empty marker
        // and empty-subdir backup) must ALL block game launch!
        let backup = solo_backup_dir(&saves);
        fs::create_dir_all(backup.join(slot)).unwrap();
        fs::write(backup.join(slot).join("0"), b"stale").unwrap();
        let check_stale = inspect_saves_state_for(&larp, false, false);
        assert!(
            check_stale.launch_block_reason().is_some(),
            "SA-6: stale backup recovery state must block game launch, got {check_stale:?}"
        );
        fs::remove_dir_all(&backup).unwrap();

        let pending = sync_marker_pending_path(&saves);
        fs::write(&pending, b"pending").unwrap();
        assert!(inspect_saves_state_for(&larp, false, false).launch_block_reason().is_some());
        fs::remove_file(&pending).unwrap();

        let bkp_tmp = solo_backup_tmp_dir(&saves);
        fs::create_dir_all(&bkp_tmp).unwrap();
        assert!(inspect_saves_state_for(&larp, false, false).launch_block_reason().is_some());
        fs::remove_dir_all(&bkp_tmp).unwrap();

        let empty_marker = sync_marker_path(&saves);
        fs::write(&empty_marker, b"  \n").unwrap();
        let check_empty_mrk = inspect_saves_state_for(&larp, false, false);
        assert!(matches!(check_empty_mrk, SavesCheck::RecoveryRequired(ref r) if r.invalid_marker.is_some()));
        assert!(check_empty_mrk.launch_block_reason().is_some());
        fs::remove_file(&empty_marker).unwrap();

        fs::create_dir_all(backup.join("empty_only")).unwrap();
        fs::write(&empty_marker, b"active-digest\n").unwrap();
        let check_empty_sub = inspect_saves_state_for(&larp, false, false);
        assert!(matches!(check_empty_sub, SavesCheck::RecoveryRequired(ref r) if r.stale_backup.is_some()));
        assert!(check_empty_sub.launch_block_reason().is_some());
        fs::remove_dir_all(&backup).unwrap();
        fs::remove_file(&empty_marker).unwrap();

        // SA-6c: disable_conflicting_mods must NOT silently overwrite an existing `.disabled` file!
        let mods_dir = larp.join("mods");
        fs::create_dir_all(&mods_dir).unwrap();
        let mod_file = mods_dir.join("trainer.dll");
        let prev_disabled = mods_dir.join("trainer.dll.disabled");
        fs::write(&mod_file, b"new-trainer").unwrap();
        fs::write(&prev_disabled, b"old-precious-disabled").unwrap();
        assert!(
            disable_conflicting_mods(std::slice::from_ref(&mod_file)).is_err(),
            "SA-6: disable_conflicting_mods must not silently overwrite an existing .disabled file"
        );
        assert_eq!(fs::read(&prev_disabled).unwrap(), b"old-precious-disabled");
        assert_eq!(fs::read(&mod_file).unwrap(), b"new-trainer");

        // SA-6b / SA-4: broken symlink at primary `data/7952987A` must NOT silently fall back to `amd/` or return Ready!
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let broken_inst = root.join("broken_parent");
            fs::create_dir_all(broken_inst.join("data")).unwrap();
            fs::create_dir_all(broken_inst.join("amd/data/7952987A/saves")).unwrap();
            symlink(root.join("missing_profile_drive"), broken_inst.join("data/7952987A")).unwrap();
            let check_broken = inspect_saves_state_for(&broken_inst, false, false);
            assert!(
                matches!(check_broken, SavesCheck::InvalidTarget { missing_active: true, .. }),
                "SA-6: dangling primary data/7952987A symlink must fail closed, not fall back to amd/ ({check_broken:?})"
            );
            assert!(check_broken.launch_block_reason().is_some());

            // Without any fallback build dir, broken primary data/7952987A must STILL fail closed (never Ready).
            let broken_only = root.join("broken_parent_only");
            fs::create_dir_all(broken_only.join("data")).unwrap();
            symlink(root.join("missing_profile_drive_2"), broken_only.join("data/7952987A")).unwrap();
            let check_only = inspect_saves_state_for(&broken_only, false, false);
            assert!(matches!(check_only, SavesCheck::InvalidTarget { missing_active: true, .. }));
            assert!(check_only.launch_block_reason().is_some());
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_sibling_profiles_and_legacy_ambiguity_in_launcher() {
        use coop_proto::save_sync::*;
        use std::os::unix::fs::symlink;

        let root = temp_dir("launcher-sibling-legacy");
        let slot_a = "0009000000000001/00000000-0000-0000-0000-00007952987a/SARC0001~A/v1";
        let slot_b = "0009000000000001/00000000-0000-0000-0000-00007952987a/SARC0002~B/v1";
        let host_slot = "0009000000000001/00000000-0000-0000-0000-00007952987a/SARC0015~H/v5";

        let host_src = root.join("host_src/saves");
        fs::create_dir_all(host_src.join(host_slot)).unwrap();
        fs::write(host_src.join(host_slot).join("0"), b"coop-bundle").unwrap();
        let bundle = pack_saves_dir(&host_src).unwrap();

        // 1. Two linked installs pointing to distinct sibling targets in the same parent folder:
        //    must stay completely isolated with per-target backups/markers.
        let shared = root.join("shared_profiles");
        let pa = shared.join("profile_a");
        let pb = shared.join("profile_b");
        fs::create_dir_all(pa.join(slot_a)).unwrap();
        fs::write(pa.join(slot_a).join("0"), b"solo-A").unwrap();
        fs::create_dir_all(pb.join(slot_b)).unwrap();
        fs::write(pb.join(slot_b).join("0"), b"solo-B").unwrap();

        let inst_a = root.join("inst_a");
        let inst_b = root.join("inst_b");
        fs::create_dir_all(inst_a.join("data/7952987A")).unwrap();
        fs::create_dir_all(inst_b.join("data/7952987A")).unwrap();
        symlink(&pa, inst_a.join("data/7952987A/saves")).unwrap();
        symlink(&pb, inst_b.join("data/7952987A/saves")).unwrap();

        let dir_a = resolve_saves_dir(&inst_a).unwrap();
        let dir_b = resolve_saves_dir(&inst_b).unwrap();
        apply_bundle_to_saves(&dir_a, &bundle.bytes).unwrap();
        apply_bundle_to_saves(&dir_b, &bundle.bytes).unwrap();
        assert!(has_solo_backup(&dir_a) && has_solo_backup(&dir_b));
        restore_solo_saves(&dir_b).unwrap();
        assert_eq!(fs::read(pb.join(slot_b).join("0")).unwrap(), b"solo-B");
        assert!(has_solo_backup(&dir_a));
        restore_solo_saves(&dir_a).unwrap();
        assert_eq!(fs::read(pa.join(slot_a).join("0")).unwrap(), b"solo-A");

        // 2. Unambiguous single legacy linked folder (with unrelated non-save sibling folder):
        //    launcher reports Ready so existing upgraded sessions can restore seamlessly.
        let leg_parent = root.join("legacy_single");
        let leg_target = leg_parent.join("shared_saves");
        fs::create_dir_all(leg_target.join(host_slot)).unwrap();
        fs::write(leg_target.join(host_slot).join("0"), b"coop-bundle").unwrap();
        fs::create_dir_all(leg_parent.join("misc_notes")).unwrap();
        fs::write(leg_parent.join("misc_notes/readme.txt"), b"note").unwrap();
        fs::create_dir_all(leg_parent.join(SOLO_BACKUP_DIR_NAME).join(slot_a)).unwrap();
        fs::write(leg_parent.join(SOLO_BACKUP_DIR_NAME).join(slot_a).join("0"), b"legacy-solo").unwrap();
        fs::write(leg_parent.join(SYNC_MARKER_FILE_NAME), b"legacy-digest\n").unwrap();

        let leg_inst = root.join("leg_inst");
        fs::create_dir_all(leg_inst.join("data/7952987A")).unwrap();
        symlink(&leg_target, leg_inst.join("data/7952987A/saves")).unwrap();
        let leg_ready = resolve_saves_dir(&leg_inst).unwrap();
        assert!(has_solo_backup(&leg_ready) && read_sync_marker(&leg_ready).is_some());
        restore_solo_saves(&leg_ready).unwrap();
        assert_eq!(fs::read(leg_target.join(slot_a).join("0")).unwrap(), b"legacy-solo");
        assert!(!leg_parent.join(SOLO_BACKUP_DIR_NAME).exists());

        // 3. Ambiguous legacy backup beside TWO sibling save profiles:
        //    launcher MUST report RecoveryRequired + block launch on BOTH installs and touch nothing!
        fs::create_dir_all(shared.join(SOLO_BACKUP_DIR_NAME).join(slot_a)).unwrap();
        fs::write(shared.join(SOLO_BACKUP_DIR_NAME).join(slot_a).join("0"), b"amb-backup").unwrap();
        fs::write(shared.join(SYNC_MARKER_FILE_NAME), b"amb-marker\n").unwrap();
        for inst in [&inst_a, &inst_b] {
            let chk = inspect_saves_state_for(inst, false, false);
            assert!(
                matches!(chk, SavesCheck::RecoveryRequired(ref r) if !r.ambiguous_legacy.is_empty()),
                "ambiguous legacy artifacts must trigger RecoveryRequired, got {chk:?}"
            );
            assert!(chk.launch_block_reason().is_some());
            assert!(resolve_saves_dir(inst).is_none());
        }
        assert_eq!(fs::read(pa.join(slot_a).join("0")).unwrap(), b"solo-A");
        assert_eq!(fs::read(pb.join(slot_b).join("0")).unwrap(), b"solo-B");

        // 4. Symlink pointing at a reserved suffix target (`profile.solo-backup`) or containing
        //    a nested symlinked XUID directory must be rejected as InvalidTarget.
        let res_target = root.join("profile.solo-backup");
        fs::create_dir_all(&res_target).unwrap();
        let res_inst = root.join("res_suffix_inst");
        fs::create_dir_all(res_inst.join("data/7952987A")).unwrap();
        symlink(&res_target, res_inst.join("data/7952987A/saves")).unwrap();
        assert!(matches!(
            inspect_saves_state_for(&res_inst, false, false),
            SavesCheck::InvalidTarget { .. }
        ));

        let nested_target = root.join("nested_link_target");
        let outside_xuid = root.join("outside_xuid");
        fs::create_dir_all(&nested_target).unwrap();
        fs::create_dir_all(&outside_xuid).unwrap();
        symlink(&outside_xuid, nested_target.join("0009000000000001")).unwrap();
        let nested_inst = root.join("nested_link_inst");
        fs::create_dir_all(nested_inst.join("data/7952987A")).unwrap();
        symlink(&nested_target, nested_inst.join("data/7952987A/saves")).unwrap();
        assert!(matches!(
            inspect_saves_state_for(&nested_inst, false, false),
            SavesCheck::InvalidTarget { .. }
        ));

        // 5. Symlink pointing at a non-UTF-8 basename or degenerate direct path (".", "/", "..")
        //    must return InvalidTarget instead of self-aliasing recovery paths!
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let non_utf8_target = root.join(OsString::from_vec(b"saves_\xff".to_vec()));
        fs::create_dir_all(&non_utf8_target).unwrap();
        let non_utf8_inst = root.join("non_utf8_inst");
        fs::create_dir_all(non_utf8_inst.join("data/7952987A")).unwrap();
        symlink(&non_utf8_target, non_utf8_inst.join("data/7952987A/saves")).unwrap();
        let nu_chk = inspect_saves_state_for(&non_utf8_inst, false, false);
        assert!(matches!(nu_chk, SavesCheck::InvalidTarget { .. }));
        assert!(resolve_saves_dir(&non_utf8_inst).is_none());

        for bad_direct in [Path::new(""), Path::new("."), Path::new(".."), Path::new("/"), non_utf8_target.as_path()] {
            assert!(
                matches!(inspect_save_target(bad_direct), SavesCheck::InvalidTarget { missing_active: true, .. }),
                "inspect_save_target({bad_direct:?}) must reject degenerate/non-UTF-8 path as InvalidTarget"
            );
        }

        fs::remove_dir_all(&root).unwrap();
    }
}
