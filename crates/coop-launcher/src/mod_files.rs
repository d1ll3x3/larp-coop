//! Mod DLL & companion binary discovery (`coop-server`, `coop-client`), BLAKE3
//! verification, 1-click install/uninstall, and log path resolution.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const DLL_NAME: &str = "larp_coop.dll";
pub const CRASH_LOG_NAME: &str = "larp-coop-crash.log";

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

/// Resolves the `data/7952987A/saves` directory inside a `larp` or `vodka` installation.
pub fn resolve_saves_dir(larp_folder: &Path) -> Option<PathBuf> {
    if larp_folder.as_os_str().is_empty() || !larp_folder.is_dir() {
        return None;
    }
    let vodka_data = larp_folder.join("vodka").join("data").join("7952987A");
    if vodka_build_selected() && vodka_data.is_dir() {
        return Some(vodka_data.join("saves"));
    }
    let primary = larp_folder.join("data").join("7952987A");
    if primary.is_dir() {
        return Some(primary.join("saves"));
    }
    if vodka_data.is_dir() {
        return Some(vodka_data.join("saves"));
    }
    let amd = larp_folder.join("amd").join("data").join("7952987A");
    if amd.is_dir() {
        return Some(amd.join("saves"));
    }
    Some(primary.join("saves"))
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
}
