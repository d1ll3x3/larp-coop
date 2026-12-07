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
    },
    InstalledUpToDate {
        target: PathBuf,
        hash: String,
    },
    UpdateAvailable {
        target: PathBuf,
        installed_hash: String,
        bundled_hash: String,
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
    let markers = ["larp.exe", "bin/larp.exe", "amd/bin/larp.exe", "play.sh", "series-x.cmd", "series-s.cmd"];
    markers.iter().any(|m| folder.join(m).is_file())
}

/// Resolves the target `mods/` directory inside a `larp` folder.
pub fn resolve_mods_dir(larp_folder: &Path) -> PathBuf {
    let amd_bin = larp_folder.join("amd").join("bin");
    if amd_bin.is_dir() {
        return amd_bin.join("mods");
    }
    let bin = larp_folder.join("bin");
    if bin.is_dir() && (bin.join("larp.exe").is_file() || bin.join("mods").is_dir()) {
        return bin.join("mods");
    }
    larp_folder.join("mods")
}

/// Resolves the `larp-coop.log` path to watch in the Game Log tab.
pub fn resolve_game_log(larp_folder: &Path) -> PathBuf {
    let logs_dir = larp_folder.join("logs");
    if logs_dir.is_dir() {
        return logs_dir.join("larp-coop.log");
    }
    resolve_mods_dir(larp_folder).join("larp-coop.log")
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
    let target = resolve_mods_dir(larp_folder).join(DLL_NAME);
    if !target.is_file() {
        return DllStatus::NotInstalled { target, bundled_hash };
    }
    match blake3_file(&target) {
        Ok(installed_hash) if installed_hash == bundled_hash => DllStatus::InstalledUpToDate { target, hash: installed_hash },
        Ok(installed_hash) => DllStatus::UpdateAvailable { target, installed_hash, bundled_hash },
        Err(_) => DllStatus::NotInstalled { target, bundled_hash },
    }
}

/// Copies the bundled DLL into `<mods_dir>/larp_coop.dll` (creating `mods/` if needed).
pub fn install_dll(bundled: &Path, target: &Path) -> io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(bundled, target)?;
    Ok(())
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
    let candidates = ["series-x.cmd", "series-s.cmd", "larp.exe", "bin/larp.exe"];
    #[cfg(not(windows))]
    let candidates = ["play.sh", "coop.sh", "larp.sh", "larp.exe", "bin/larp.exe", "amd/bin/larp.exe"];

    candidates.iter().map(|rel| larp_folder.join(rel)).find(|p| p.is_file())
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
}
