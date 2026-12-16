//! Pre-launch Co-op Campaign Save Sync (`CSAVBND1`) with BLAKE3-authenticated TCP
//! transfer and automatic Guest solo-save backup (`saves.solo-backup`).
//!
//! Designed specifically for `larp`'s versioned XGameSave container tree
//! (`data/7952987A/saves/<xuid>/<scid>/<container>/v<N>/...`):
//! - Packs only the highest committed `v<N>` directory of each gameplay container
//!   (`Player~*`, `SARC*`, etc.) and skips temporary `.new` folders and
//!   `SettingsProfileSettings~*` so Guests always keep their own display, audio,
//!   and controller settings.
//! - Authenticates every TCP request on the session port using a 32-byte server
//!   challenge nonce and `blake3::keyed_hash` derived from the session `--secret`.
//! - Never overwrites an existing `saves.solo-backup` directory so repeated co-op
//!   sessions preserve the Guest's original singleplayer progress until explicitly
//!   restored.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const BUNDLE_MAGIC: [u8; 8] = *b"CSAVBND1";
const WIRE_HELLO: [u8; 5] = *b"CSAV\x01";
const AUTH_CONTEXT: &str = "larp-coop v2 save-sync auth v1";

pub const OP_STATUS: u8 = 1;
pub const OP_DOWNLOAD: u8 = 2;
pub const OP_UPLOAD: u8 = 3;

const RESP_OK: u8 = 0;
const RESP_NO_SAVE: u8 = 1;
const RESP_DENIED: u8 = 2;
const RESP_ERR: u8 = 3;

/// Hard safety cap on a packed save bundle (`32 MiB`; typical saves are `~1.6 MiB`).
pub const MAX_SAVE_BUNDLE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum number of files permitted inside a save bundle.
pub const MAX_SAVE_FILES: usize = 512;
/// Maximum UTF-8 byte length of a relative path inside `saves/`.
const MAX_REL_PATH_BYTES: usize = 240;
/// Profile settings container prefix skipped during sync so each player keeps
/// their own graphics, audio, and input profile.
const PROFILE_SETTINGS_PREFIX: &str = "SettingsProfileSettings~";

pub const SOLO_BACKUP_DIR_NAME: &str = "saves.solo-backup";
pub const SOLO_BACKUP_TMP_DIR_NAME: &str = "saves.solo-backup.tmp";
pub const SYNC_MARKER_FILE_NAME: &str = "saves.coop-synced.txt";
pub const SYNC_STAGE_DIR_NAME: &str = "saves.sync-stage";
pub const SYNC_PREVIOUS_DIR_NAME: &str = "saves.sync-previous";
pub const SYNC_MARKER_PENDING_NAME: &str = "saves.sync-marker-pending";

pub const SOLO_BACKUP_SUFFIX: &str = ".solo-backup";
pub const SOLO_BACKUP_TMP_SUFFIX: &str = ".solo-backup.tmp";
pub const SYNC_MARKER_SUFFIX: &str = ".coop-synced.txt";
pub const SYNC_STAGE_SUFFIX: &str = ".sync-stage";
pub const SYNC_PREVIOUS_SUFFIX: &str = ".sync-previous";
pub const SYNC_MARKER_PENDING_SUFFIX: &str = ".sync-marker-pending";

const RESERVED_SUFFIXES: [&str; 6] = [
    SOLO_BACKUP_SUFFIX,
    SOLO_BACKUP_TMP_SUFFIX,
    SYNC_MARKER_SUFFIX,
    SYNC_STAGE_SUFFIX,
    SYNC_PREVIOUS_SUFFIX,
    SYNC_MARKER_PENDING_SUFFIX,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveBundleInfo {
    pub bytes: Vec<u8>,
    pub digest_hex: String,
    pub file_count: usize,
    pub payload_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSaveEntry {
    pub rel_path: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSaveBundle {
    pub entries: Vec<ParsedSaveEntry>,
    pub digest_hex: String,
    pub payload_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupOutcome {
    Created(PathBuf),
    PreservedExisting(PathBuf),
    NoLocalSave,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub digest_hex: String,
    pub files_written: usize,
    pub payload_bytes: usize,
    pub backup: BackupOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSaveStatus {
    pub available: bool,
    pub bundle_bytes: u32,
    pub file_count: u32,
    pub digest_hex: String,
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len()
        && s.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn ends_with_ignore_ascii_case(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.get(s.len() - suffix.len()..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}

/// Whether `name` is a reserved backup, marker, or staged-swap artifact filename.
pub fn is_reserved_save_name(name: &str) -> bool {
    starts_with_ignore_ascii_case(name, "saves.")
        || RESERVED_SUFFIXES
            .iter()
            .any(|suf| ends_with_ignore_ascii_case(name, suf))
}

fn is_profile_settings_segment(seg: &str) -> bool {
    starts_with_ignore_ascii_case(seg, PROFILE_SETTINGS_PREFIX)
}

fn is_temp_segment(seg: &str) -> bool {
    ends_with_ignore_ascii_case(seg, ".new")
        || ends_with_ignore_ascii_case(seg, ".tmp")
        || ends_with_ignore_ascii_case(seg, ".del")
}

/// Parses a committed XGameSave version directory name (`v<N>` / `V<N>` -> `Some(N)`).
fn parse_version_dir(name: &str) -> Option<u64> {
    let rest = name.strip_prefix('v').or_else(|| name.strip_prefix('V'))?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u64>().ok()
}

/// Validates a forward-slash relative path inside `saves/`.
pub fn validate_rel_path(rel: &str) -> io::Result<()> {
    if rel.is_empty() || rel.len() > MAX_REL_PATH_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid save entry path length"));
    }
    if rel.starts_with('/') || rel.ends_with('/') || rel.contains('\\') || rel.contains(':') || rel.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "forbidden character in save entry path"));
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || is_temp_segment(seg) || is_profile_settings_segment(seg) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "disallowed segment in save entry path"));
        }
    }
    Ok(())
}

fn collect_files_recursive(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>, total: &mut usize) -> io::Result<()> {
    let rd = fs::read_dir(dir)?;
    // Check whether `dir` is an XGameSave container holding `v<N>` subdirectories;
    // if so, descend ONLY into the highest committed `v<N>` folder.
    let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in rd {
        let entry = entry?;
        let path = entry.path();
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 save path"))?;
        if is_temp_segment(&name) || is_profile_settings_segment(&name) {
            continue;
        }
        let meta = fs::symlink_metadata(&path)?;
        if is_reparse_point_meta(&meta) {
            return Err(io::Error::other("unsupported save entry type"));
        }
        if meta.file_type().is_dir() {
            subdirs.push((name, path));
        } else if meta.file_type().is_file() {
            files.push((name, path));
        } else {
            return Err(io::Error::other("unsupported save entry type"));
        }
    }

    for (_, file_path) in files {
        let rel = file_path
            .strip_prefix(base)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path outside saves root"))?;
        let mut rel_parts = Vec::new();
        for comp in rel.components() {
            let s = comp
                .as_os_str()
                .to_str()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 save path"))?;
            rel_parts.push(s);
        }
        let rel_str = rel_parts.join("/");
        validate_rel_path(&rel_str)?;
        let data = fs::read(&file_path)?;
        *total = total.saturating_add(data.len());
        if *total > MAX_SAVE_BUNDLE_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "save directory exceeds 32 MiB safety cap"));
        }
        if out.len() >= MAX_SAVE_FILES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "save directory exceeds 512 file cap"));
        }
        out.insert(rel_str, data);
    }

    let versioned: Vec<(u64, PathBuf)> = subdirs
        .iter()
        .filter_map(|(name, sub_path)| parse_version_dir(name).map(|v| (v, sub_path.clone())))
        .collect();

    if let Some(max_v) = versioned.iter().map(|(v, _)| *v).max() {
        let winners: Vec<PathBuf> = versioned
            .into_iter()
            .filter(|(v, _)| *v == max_v)
            .map(|(_, p)| p)
            .collect();
        if winners.len() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ambiguous duplicate save version directories",
            ));
        }
        collect_files_recursive(base, &winners[0], out, total)?;
    } else {
        subdirs.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, sub_path) in subdirs {
            collect_files_recursive(base, &sub_path, out, total)?;
        }
    }
    Ok(())
}

/// Packs gameplay save containers under `saves_dir` into a deterministic,
/// BLAKE3-authenticated `CSAVBND1` bundle.
pub fn pack_saves_dir(saves_dir: &Path) -> io::Result<SaveBundleInfo> {
    if !saves_dir.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "saves directory does not exist"));
    }
    let mut files = BTreeMap::new();
    let mut payload_bytes = 0usize;
    collect_files_recursive(saves_dir, saves_dir, &mut files, &mut payload_bytes)?;
    if files.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no gameplay save containers found"));
    }

    let mut buf = Vec::with_capacity(64 + payload_bytes + files.len() * 48);
    buf.extend_from_slice(&BUNDLE_MAGIC);
    buf.extend_from_slice(&(files.len() as u32).to_le_bytes());
    for (rel, data) in &files {
        let path_bytes = rel.as_bytes();
        buf.extend_from_slice(&(path_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(path_bytes);
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(data);
    }
    if buf.len() + 32 > MAX_SAVE_BUNDLE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "packed save bundle exceeds 32 MiB cap"));
    }
    let hash = blake3::hash(&buf);
    let digest_hex = hash.to_hex().to_string();
    buf.extend_from_slice(hash.as_bytes());

    Ok(SaveBundleInfo {
        bytes: buf,
        digest_hex,
        file_count: files.len(),
        payload_bytes,
    })
}

/// Verifies the BLAKE3 digest and parses all relative entries of a `CSAVBND1` bundle.
pub fn verify_and_parse_bundle(raw: &[u8]) -> io::Result<ParsedSaveBundle> {
    if raw.len() < 8 + 4 + 32 || raw.len() > MAX_SAVE_BUNDLE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid save bundle size"));
    }
    if raw[..8] != BUNDLE_MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid save bundle magic"));
    }
    let body_end = raw.len() - 32;
    let expected = blake3::hash(&raw[..body_end]);
    let mut diff = 0u8;
    for (&a, &b) in expected.as_bytes().iter().zip(&raw[body_end..]) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "save bundle BLAKE3 digest mismatch"));
    }

    let count = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]) as usize;
    if count == 0 || count > MAX_SAVE_FILES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid save bundle file count"));
    }
    let mut pos = 12usize;
    let mut entries = Vec::with_capacity(count);
    let mut payload_bytes = 0usize;
    for _ in 0..count {
        if pos + 2 > body_end {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated path length in save bundle"));
        }
        let plen = u16::from_le_bytes([raw[pos], raw[pos + 1]]) as usize;
        pos += 2;
        if pos + plen + 4 > body_end {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated path in save bundle"));
        }
        let rel_path = std::str::from_utf8(&raw[pos..pos + plen])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 path in save bundle"))?
            .to_owned();
        validate_rel_path(&rel_path)?;
        pos += plen;

        let dlen = u32::from_le_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]) as usize;
        pos += 4;
        if pos + dlen > body_end {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated file payload in save bundle"));
        }
        let data = raw[pos..pos + dlen].to_vec();
        pos += dlen;
        payload_bytes = payload_bytes.saturating_add(dlen);
        entries.push(ParsedSaveEntry { rel_path, data });
    }
    if pos != body_end {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "trailing bytes inside save bundle"));
    }
    Ok(ParsedSaveBundle {
        entries,
        digest_hex: expected.to_hex().to_string(),
        payload_bytes,
    })
}

fn raw_ends_with_dot_or_empty_segment(path: &Path) -> bool {
    let raw = path.as_os_str().as_encoded_bytes();
    if raw.is_empty() {
        return true;
    }
    let is_sep = |b: u8| {
        #[cfg(windows)]
        {
            b == b'/' || b == b'\\'
        }
        #[cfg(not(windows))]
        {
            b == b'/'
        }
    };
    let mut end = raw.len();
    while end > 0 && is_sep(raw[end - 1]) {
        end -= 1;
    }
    if end == 0 {
        return true;
    }
    let trimmed = &raw[..end];
    let start = trimmed.iter().rposition(|&b| is_sep(b)).map_or(0, |i| i + 1);
    let last = &trimmed[start..];
    last.is_empty() || last == b"." || last == b".."
}

/// Validates that `saves_dir` has a concrete UTF-8 non-reserved final directory name
/// (rejecting empty paths, root paths, `.`, `..`, trailing `/.` or `/..`, non-UTF-8
/// basenames, and reserved backup/staging/marker names).
pub fn validate_save_root_name(saves_dir: &Path) -> io::Result<&str> {
    if raw_ends_with_dot_or_empty_segment(saves_dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a concrete local save directory name",
        ));
    }
    let Some(os_name) = saves_dir.file_name() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a concrete local save directory name",
        ));
    };
    let Some(name) = os_name.to_str() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "save directory name must be valid UTF-8",
        ));
    };
    if name.is_empty() || name == "." || name == ".." || is_reserved_save_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("disallowed or reserved save directory name ({name})"),
        ));
    }
    Ok(name)
}

fn checked_sibling_path(saves_dir: &Path, suffix: &str) -> io::Result<PathBuf> {
    let name = validate_save_root_name(saves_dir)?;
    let sib = saves_dir.with_file_name(format!("{name}{suffix}"));
    if sib == saves_dir {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "save sibling path would alias save directory",
        ));
    }
    Ok(sib)
}

fn scoped_sibling_path(saves_dir: &Path, suffix: &str) -> PathBuf {
    if let Ok(sib) = checked_sibling_path(saves_dir, suffix) {
        return sib;
    }
    if !raw_ends_with_dot_or_empty_segment(saves_dir)
        && let Some(os_name) = saves_dir.file_name()
        && !os_name.is_empty()
    {
        let mut combined = os_name.to_os_string();
        combined.push(suffix);
        let sib = saves_dir.with_file_name(combined);
        if sib != saves_dir {
            return sib;
        }
    }
    PathBuf::new()
}

pub fn solo_backup_dir(saves_dir: &Path) -> PathBuf {
    scoped_sibling_path(saves_dir, SOLO_BACKUP_SUFFIX)
}

pub fn solo_backup_tmp_dir(saves_dir: &Path) -> PathBuf {
    scoped_sibling_path(saves_dir, SOLO_BACKUP_TMP_SUFFIX)
}

pub fn sync_marker_path(saves_dir: &Path) -> PathBuf {
    scoped_sibling_path(saves_dir, SYNC_MARKER_SUFFIX)
}

pub fn sync_stage_dir(saves_dir: &Path) -> PathBuf {
    scoped_sibling_path(saves_dir, SYNC_STAGE_SUFFIX)
}

pub fn sync_previous_dir(saves_dir: &Path) -> PathBuf {
    scoped_sibling_path(saves_dir, SYNC_PREVIOUS_SUFFIX)
}

pub fn sync_marker_pending_path(saves_dir: &Path) -> PathBuf {
    scoped_sibling_path(saves_dir, SYNC_MARKER_PENDING_SUFFIX)
}

fn is_reparse_point_meta(meta: &fs::Metadata) -> bool {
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

fn path_exists_no_follow(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn is_real_dir(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(m.file_type().is_dir() && !is_reparse_point_meta(&m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn is_real_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(m.file_type().is_file() && !is_reparse_point_meta(&m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn dir_has_gameplay_file(dir: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| io::Error::other("non-UTF8 save path"))?;
        if is_profile_settings_segment(&name) || is_temp_segment(&name) {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if is_reparse_point_meta(&meta) {
            return Err(io::Error::other("unsupported save entry type"));
        }
        if meta.file_type().is_file() {
            return Ok(true);
        }
        if meta.file_type().is_dir() {
            if dir_has_gameplay_file(&path)? {
                return Ok(true);
            }
        } else {
            return Err(io::Error::other("unsupported save entry type"));
        }
    }
    Ok(false)
}

fn valid_solo_backup_at(backup_dir: &Path) -> bool {
    is_real_dir(backup_dir).unwrap_or(false) && dir_has_gameplay_file(backup_dir).unwrap_or(false)
}

fn read_marker_file_at(path: &Path) -> Option<String> {
    if !is_real_file(path).unwrap_or(false) {
        return None;
    }
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn dir_looks_like_sibling_save_dir(dir: &Path) -> bool {
    if !is_real_dir(dir).unwrap_or(false) {
        return false;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        // Conservatively treat an unreadable sibling directory as a possible save target.
        return true;
    };
    let mut saw_entry = false;
    let mut all_hex_dirs = true;
    for entry in rd {
        let Ok(entry) = entry else {
            return true;
        };
        saw_entry = true;
        let fname = entry.file_name();
        let Some(seg) = fname.to_str() else {
            return true;
        };
        if starts_with_ignore_ascii_case(seg, "SARC")
            || starts_with_ignore_ascii_case(seg, "Player~")
            || is_profile_settings_segment(seg)
        {
            return true;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            return true;
        };
        let is_hex_dir = meta.file_type().is_dir()
            && !is_reparse_point_meta(&meta)
            && seg.len() == 16
            && seg.bytes().all(|b| b.is_ascii_hexdigit());
        if !is_hex_dir {
            all_hex_dirs = false;
        }
    }
    !saw_entry || all_hex_dirs
}

/// Classification of legacy `saves.*` sibling artifacts beside a non-`saves` linked save directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacySaveSiblings {
    /// `saves_dir` is already named `saves`, no legacy `saves.*` artifacts exist,
    /// or a sibling `saves` entry owns those legacy names.
    None,
    /// Unambiguous legacy co-op state on a sole non-`saves` target: valid `saves.solo-backup`
    /// plus valid `saves.coop-synced.txt`, zero scoped `<name>.*` or swap/temp artifacts,
    /// and no other save-like sibling directory in the same parent.
    UnambiguousActive {
        backup_dir: PathBuf,
        marker_path: PathBuf,
    },
    /// Ambiguous or incomplete legacy `saves.*` artifacts: callers must stop without deleting
    /// or overwriting anything.
    AmbiguousOrRecovery {
        previous_dir: Option<PathBuf>,
        stage_dir: Option<PathBuf>,
        pending_marker: Option<PathBuf>,
        backup_tmp_dir: Option<PathBuf>,
        backup_dir: Option<PathBuf>,
        marker_path: Option<PathBuf>,
    },
}

/// Inspects whether legacy `saves.*` sibling artifacts exist beside a non-`saves` directory
/// and classifies whether they are unambiguously owned by `saves_dir` or ambiguous/recovery-only.
pub fn inspect_legacy_siblings(saves_dir: &Path) -> io::Result<LegacySaveSiblings> {
    let base_name = validate_save_root_name(saves_dir)?;
    #[cfg(windows)]
    let is_legacy_saves_name = base_name.eq_ignore_ascii_case("saves");
    #[cfg(not(windows))]
    let is_legacy_saves_name = base_name == "saves";
    if is_legacy_saves_name {
        return Ok(LegacySaveSiblings::None);
    }

    let legacy_saves = saves_dir.with_file_name("saves");
    if path_exists_no_follow(&legacy_saves)? {
        // A sibling literally named `saves` exists in the same parent and owns `saves.*`.
        return Ok(LegacySaveSiblings::None);
    }

    let leg_prev = saves_dir.with_file_name(SYNC_PREVIOUS_DIR_NAME);
    let leg_stage = saves_dir.with_file_name(SYNC_STAGE_DIR_NAME);
    let leg_pending = saves_dir.with_file_name(SYNC_MARKER_PENDING_NAME);
    let leg_bkp_tmp = saves_dir.with_file_name(SOLO_BACKUP_TMP_DIR_NAME);
    let leg_bkp = saves_dir.with_file_name(SOLO_BACKUP_DIR_NAME);
    let leg_marker = saves_dir.with_file_name(SYNC_MARKER_FILE_NAME);

    let previous_dir = path_exists_no_follow(&leg_prev)?.then_some(leg_prev);
    let stage_dir = path_exists_no_follow(&leg_stage)?.then_some(leg_stage);
    let pending_marker = path_exists_no_follow(&leg_pending)?.then_some(leg_pending);
    let backup_tmp_dir = path_exists_no_follow(&leg_bkp_tmp)?.then_some(leg_bkp_tmp);
    let backup_dir = path_exists_no_follow(&leg_bkp)?.then_some(leg_bkp);
    let marker_path = path_exists_no_follow(&leg_marker)?.then_some(leg_marker);

    if previous_dir.is_none()
        && stage_dir.is_none()
        && pending_marker.is_none()
        && backup_tmp_dir.is_none()
        && backup_dir.is_none()
        && marker_path.is_none()
    {
        return Ok(LegacySaveSiblings::None);
    }

    let scoped_any = path_exists_no_follow(&checked_sibling_path(saves_dir, SOLO_BACKUP_SUFFIX)?)?
        || path_exists_no_follow(&checked_sibling_path(saves_dir, SOLO_BACKUP_TMP_SUFFIX)?)?
        || path_exists_no_follow(&checked_sibling_path(saves_dir, SYNC_MARKER_SUFFIX)?)?
        || path_exists_no_follow(&checked_sibling_path(saves_dir, SYNC_STAGE_SUFFIX)?)?
        || path_exists_no_follow(&checked_sibling_path(saves_dir, SYNC_PREVIOUS_SUFFIX)?)?
        || path_exists_no_follow(&checked_sibling_path(saves_dir, SYNC_MARKER_PENDING_SUFFIX)?)?;

    if !scoped_any
        && previous_dir.is_none()
        && stage_dir.is_none()
        && pending_marker.is_none()
        && backup_tmp_dir.is_none()
        && is_real_dir(saves_dir)?
        && let (Some(bkp), Some(mrk)) = (&backup_dir, &marker_path)
        && valid_solo_backup_at(bkp)
        && read_marker_file_at(mrk).is_some()
        && let Some(parent) = saves_dir.parent()
    {
        let parent_dir = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
        let mut other_save_sibling = false;
        for entry in fs::read_dir(parent_dir)? {
            let entry = entry?;
            let fname = entry.file_name();
            let Some(seg) = fname.to_str() else {
                other_save_sibling = true;
                break;
            };
            #[cfg(windows)]
            let is_self = seg.eq_ignore_ascii_case(base_name);
            #[cfg(not(windows))]
            let is_self = seg == base_name;
            if is_self || is_reserved_save_name(seg) {
                continue;
            }
            if dir_looks_like_sibling_save_dir(&entry.path()) {
                other_save_sibling = true;
                break;
            }
        }
        if !other_save_sibling {
            return Ok(LegacySaveSiblings::UnambiguousActive {
                backup_dir: bkp.clone(),
                marker_path: mrk.clone(),
            });
        }
    }

    Ok(LegacySaveSiblings::AmbiguousOrRecovery {
        previous_dir,
        stage_dir,
        pending_marker,
        backup_tmp_dir,
        backup_dir,
        marker_path,
    })
}

fn format_legacy_ambiguous_error(
    saves_dir: &Path,
    previous_dir: &Option<PathBuf>,
    stage_dir: &Option<PathBuf>,
    pending_marker: &Option<PathBuf>,
    backup_tmp_dir: &Option<PathBuf>,
    backup_dir: &Option<PathBuf>,
    marker_path: &Option<PathBuf>,
) -> io::Error {
    let mut names: Vec<&str> = Vec::new();
    for item in [previous_dir, stage_dir, pending_marker, backup_tmp_dir, backup_dir, marker_path] {
        if let Some(p) = item
            && let Some(n) = p.file_name().and_then(|s| s.to_str())
        {
            names.push(n);
        }
    }
    io::Error::other(format!(
        "ambiguous or incomplete legacy save artifacts ({}) beside {}; inspect before syncing or restoring",
        names.join(", "),
        saves_dir.display()
    ))
}

pub fn has_solo_backup(saves_dir: &Path) -> bool {
    let Ok(backup_dir) = checked_sibling_path(saves_dir, SOLO_BACKUP_SUFFIX) else {
        return false;
    };
    match inspect_legacy_siblings(saves_dir) {
        Ok(LegacySaveSiblings::None) => valid_solo_backup_at(&backup_dir),
        Ok(LegacySaveSiblings::UnambiguousActive { .. }) => true,
        Ok(LegacySaveSiblings::AmbiguousOrRecovery { .. }) | Err(_) => false,
    }
}

pub fn read_sync_marker(saves_dir: &Path) -> Option<String> {
    let marker_path = checked_sibling_path(saves_dir, SYNC_MARKER_SUFFIX).ok()?;
    match inspect_legacy_siblings(saves_dir) {
        Ok(LegacySaveSiblings::None) => read_marker_file_at(&marker_path),
        Ok(LegacySaveSiblings::UnambiguousActive { marker_path: leg, .. }) => read_marker_file_at(&leg),
        Ok(LegacySaveSiblings::AmbiguousOrRecovery { .. }) | Err(_) => None,
    }
}

fn copy_gameplay_tree(src: &Path, dst: &Path) -> io::Result<usize> {
    copy_selected(src, dst, false, false)
}

// Traverse all account directories, keeping profile data separate from campaign progress.
fn copy_selected(src: &Path, dst: &Path, settings_only: bool, inside_settings: bool) -> io::Result<usize> {
    let mut copied = 0;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let segment = name.to_str().ok_or_else(|| io::Error::other("non-UTF8 save path"))?;
        let settings = inside_settings || is_profile_settings_segment(segment);
        if !settings_only && (settings || is_temp_segment(segment)) {
            continue;
        }
        let entry_path = entry.path();
        let meta = fs::symlink_metadata(&entry_path)?;
        if is_reparse_point_meta(&meta) {
            return Err(io::Error::other("unsupported save entry type"));
        }
        let target = dst.join(name);
        if meta.file_type().is_dir() {
            if settings { fs::create_dir_all(&target)?; }
            copied += copy_selected(&entry_path, &target, settings_only, settings)?;
        } else if !meta.file_type().is_file() {
            return Err(io::Error::other("unsupported save entry type"));
        } else if settings == settings_only {
            fs::create_dir_all(dst)?;
            fs::copy(entry_path, target)?;
            copied += 1;
        }
    }
    Ok(copied)
}

struct SwapHooks {
    rename_live_to_prev: fn(&Path, &Path) -> io::Result<()>,
    rename_stage_to_live: fn(&Path, &Path) -> io::Result<()>,
    rollback_live_to_stage: fn(&Path, &Path) -> io::Result<()>,
    rollback_prev_to_live: fn(&Path, &Path) -> io::Result<()>,
    commit_marker: fn(&Path, &Path) -> io::Result<()>,
    remove_marker: fn(&Path) -> io::Result<()>,
    remove_previous: fn(&Path) -> io::Result<()>,
}

fn rename_path(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

fn remove_file_path(path: &Path) -> io::Result<()> {
    fs::remove_file(path)
}

fn remove_dir_all_path(path: &Path) -> io::Result<()> {
    fs::remove_dir_all(path)
}

const DEFAULT_SWAP_HOOKS: SwapHooks = SwapHooks {
    rename_live_to_prev: rename_path,
    rename_stage_to_live: rename_path,
    rollback_live_to_stage: rename_path,
    rollback_prev_to_live: rename_path,
    commit_marker: rename_path,
    remove_marker: remove_file_path,
    remove_previous: remove_dir_all_path,
};

struct SwapFailure {
    err: io::Error,
    /// True only when `live` was never moved or was cleanly restored back to its original state.
    live_intact: bool,
}

#[cfg(test)]
fn replace_gameplay<T>(live: &Path, marker: Option<String>, populate: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let marker_path = sync_marker_path(live);
    replace_gameplay_with(live, &marker_path, marker, &DEFAULT_SWAP_HOOKS, populate).map_err(|f| f.err)
}

// Build the complete replacement beside the live directory before touching it.
// A previous interrupted swap or unexpected sibling artifact is recovery data and must never be overwritten.
fn replace_gameplay_with<T>(
    live: &Path,
    marker_path: &Path,
    marker: Option<String>,
    hooks: &SwapHooks,
    populate: impl FnOnce(&Path) -> io::Result<T>,
) -> Result<T, SwapFailure> {
    let fail_intact = |err| SwapFailure { err, live_intact: true };

    let stage = checked_sibling_path(live, SYNC_STAGE_SUFFIX).map_err(fail_intact)?;
    let previous = checked_sibling_path(live, SYNC_PREVIOUS_SUFFIX).map_err(fail_intact)?;
    let pending = checked_sibling_path(live, SYNC_MARKER_PENDING_SUFFIX).map_err(fail_intact)?;
    let backup_tmp = checked_sibling_path(live, SOLO_BACKUP_TMP_SUFFIX).map_err(fail_intact)?;
    let backup_dir = checked_sibling_path(live, SOLO_BACKUP_SUFFIX).map_err(fail_intact)?;

    if live == stage
        || live == previous
        || live == pending
        || live == backup_tmp
        || live == backup_dir
        || live == marker_path
    {
        return Err(fail_intact(io::Error::other("save recovery required before another swap")));
    }
    for artifact in [&previous, &stage, &pending, &backup_tmp] {
        if path_exists_no_follow(artifact).map_err(fail_intact)? {
            return Err(fail_intact(io::Error::other(format!(
                "save recovery required before another swap (found {})",
                artifact.display()
            ))));
        }
    }
    if path_exists_no_follow(marker_path).map_err(fail_intact)?
        && !is_real_file(marker_path).map_err(fail_intact)?
    {
        return Err(fail_intact(io::Error::other(format!(
            "unexpected non-file entry at {}",
            marker_path.display()
        ))));
    }
    if path_exists_no_follow(live).map_err(fail_intact)? {
        if !is_real_dir(live).map_err(fail_intact)? {
            return Err(fail_intact(io::Error::other("expected a local save directory")));
        }
    } else {
        fs::create_dir_all(live).map_err(fail_intact)?;
        if !is_real_dir(live).map_err(fail_intact)? {
            return Err(fail_intact(io::Error::other("expected a local save directory")));
        }
    }

    fs::create_dir(&stage).map_err(fail_intact)?;
    let value = match (|| {
        copy_selected(live, &stage, true, false)?;
        populate(&stage)
    })() {
        Ok(v) => v,
        Err(err) => {
            let _ = fs::remove_dir_all(&stage);
            return Err(fail_intact(err));
        }
    };

    if let Err(err) = (hooks.rename_live_to_prev)(live, &previous) {
        let _ = fs::remove_dir_all(&stage);
        return Err(fail_intact(err));
    }
    if let Err(err) = (hooks.rename_stage_to_live)(&stage, live) {
        if let Err(rollback) = (hooks.rollback_prev_to_live)(&previous, live) {
            return Err(SwapFailure {
                err: io::Error::other(format!(
                    "save swap failed ({err}), rollback failed ({rollback}); recover {} and {}",
                    previous.display(),
                    stage.display()
                )),
                live_intact: false,
            });
        }
        let _ = fs::remove_dir_all(&stage);
        return Err(fail_intact(err));
    }

    let mut created_pending = false;
    let update = match marker {
        Some(text) => (|| {
            let mut file = fs::File::create_new(&pending)?;
            created_pending = true;
            file.write_all(text.as_bytes())?;
            let _ = file.sync_all();
            drop(file);
            (hooks.commit_marker)(&pending, marker_path)
        })(),
        None => match (hooks.remove_marker)(marker_path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
    };
    if let Err(err) = update {
        if let Err(rb_stage) = (hooks.rollback_live_to_stage)(live, &stage) {
            return Err(SwapFailure {
                err: io::Error::other(format!(
                    "save marker update failed ({err}) and rollback move failed ({rb_stage}); recover {}",
                    previous.display()
                )),
                live_intact: false,
            });
        }
        if let Err(rb_live) = (hooks.rollback_prev_to_live)(&previous, live) {
            // Do NOT delete `stage` or `previous` when `live` could not be restored.
            return Err(SwapFailure {
                err: io::Error::other(format!(
                    "save marker update failed ({err}) and restore rollback failed ({rb_live}); recover {} and {}",
                    previous.display(),
                    stage.display()
                )),
                live_intact: false,
            });
        }
        let _ = fs::remove_dir_all(&stage);
        if created_pending {
            let _ = fs::remove_file(&pending);
        }
        return Err(fail_intact(err));
    }

    if let Err(cleanup_err) = (hooks.remove_previous)(&previous) {
        return Err(SwapFailure {
            err: io::Error::other(format!(
                "save swap committed to {}, but removing {} failed ({cleanup_err}); inspect before syncing again",
                live.display(),
                previous.display()
            )),
            live_intact: false,
        });
    }
    Ok(value)
}

fn backup_solo_saves_with(
    saves_dir: &Path,
    require_marker_for_existing: bool,
    copy_fn: impl FnOnce(&Path, &Path) -> io::Result<usize>,
) -> io::Result<BackupOutcome> {
    let _ = validate_save_root_name(saves_dir)?;
    match inspect_legacy_siblings(saves_dir)? {
        LegacySaveSiblings::None => {}
        LegacySaveSiblings::UnambiguousActive { backup_dir, .. } => {
            return Ok(BackupOutcome::PreservedExisting(backup_dir));
        }
        LegacySaveSiblings::AmbiguousOrRecovery {
            previous_dir,
            stage_dir,
            pending_marker,
            backup_tmp_dir,
            backup_dir,
            marker_path,
        } => {
            return Err(format_legacy_ambiguous_error(
                saves_dir,
                &previous_dir,
                &stage_dir,
                &pending_marker,
                &backup_tmp_dir,
                &backup_dir,
                &marker_path,
            ));
        }
    }

    let backup_dir = checked_sibling_path(saves_dir, SOLO_BACKUP_SUFFIX)?;
    let staging = checked_sibling_path(saves_dir, SOLO_BACKUP_TMP_SUFFIX)?;
    let marker_path = checked_sibling_path(saves_dir, SYNC_MARKER_SUFFIX)?;
    if path_exists_no_follow(&staging)? {
        return Err(io::Error::other(format!(
            "partial or unexpected backup staging path exists at {}; inspect before syncing",
            staging.display()
        )));
    }
    if path_exists_no_follow(&backup_dir)? {
        if !valid_solo_backup_at(&backup_dir) {
            return Err(io::Error::other(format!(
                "unexpected or empty entry at {}; inspect before syncing",
                backup_dir.display()
            )));
        }
        if require_marker_for_existing && read_marker_file_at(&marker_path).is_none() {
            return Err(io::Error::other(format!(
                "stale solo backup found at {} without active co-op sync marker; inspect before syncing again",
                backup_dir.display()
            )));
        }
        return Ok(BackupOutcome::PreservedExisting(backup_dir));
    }
    if !path_exists_no_follow(saves_dir)? {
        return Ok(BackupOutcome::NoLocalSave);
    }
    if !is_real_dir(saves_dir)? {
        return Err(io::Error::other("expected a local save directory"));
    }

    fs::create_dir(&staging)?;
    let copied = match copy_fn(saves_dir, &staging) {
        Ok(n) => n,
        Err(err) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(err);
        }
    };
    if copied == 0 {
        fs::remove_dir_all(&staging)?;
        return Ok(BackupOutcome::NoLocalSave);
    }
    if path_exists_no_follow(&backup_dir)? {
        let _ = fs::remove_dir_all(&staging);
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "solo backup appeared concurrently"));
    }
    if let Err(err) = fs::rename(&staging, &backup_dir) {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }
    Ok(BackupOutcome::Created(backup_dir))
}

/// Backs up the local singleplayer `saves_dir` into `<name>.solo-backup` if no
/// solo backup exists yet. Never overwrites an existing solo backup or any pre-existing path.
pub fn backup_solo_saves(saves_dir: &Path) -> io::Result<BackupOutcome> {
    backup_solo_saves_with(saves_dir, false, copy_gameplay_tree)
}

fn apply_bundle_to_saves_with(
    saves_dir: &Path,
    bundle_bytes: &[u8],
    hooks: &SwapHooks,
) -> io::Result<ApplyOutcome> {
    let parsed = verify_and_parse_bundle(bundle_bytes)?;
    let legacy = inspect_legacy_siblings(saves_dir)?;
    let (active_backup_dir, active_marker_path, legacy_active) = match legacy {
        LegacySaveSiblings::None => (
            checked_sibling_path(saves_dir, SOLO_BACKUP_SUFFIX)?,
            checked_sibling_path(saves_dir, SYNC_MARKER_SUFFIX)?,
            false,
        ),
        LegacySaveSiblings::UnambiguousActive { backup_dir, marker_path } => (backup_dir, marker_path, true),
        LegacySaveSiblings::AmbiguousOrRecovery {
            previous_dir,
            stage_dir,
            pending_marker,
            backup_tmp_dir,
            backup_dir,
            marker_path,
        } => {
            return Err(format_legacy_ambiguous_error(
                saves_dir,
                &previous_dir,
                &stage_dir,
                &pending_marker,
                &backup_tmp_dir,
                &backup_dir,
                &marker_path,
            ));
        }
    };

    // Fail closed BEFORE touching anything if a stale or invalid solo backup exists without an active sync marker.
    if !legacy_active && path_exists_no_follow(&active_backup_dir)? {
        if !valid_solo_backup_at(&active_backup_dir) {
            return Err(io::Error::other(format!(
                "unexpected or empty entry at {}; inspect before syncing",
                active_backup_dir.display()
            )));
        }
        if read_marker_file_at(&active_marker_path).is_none() {
            return Err(io::Error::other(format!(
                "stale solo backup found at {} without active co-op sync marker; inspect before syncing again",
                active_backup_dir.display()
            )));
        }
    }

    let marker = format!("{} ({} files, {} bytes)\n", &parsed.digest_hex[..12], parsed.entries.len(), parsed.payload_bytes);
    let mut created_backup: Option<PathBuf> = None;
    let backup = match replace_gameplay_with(saves_dir, &active_marker_path, Some(marker), hooks, |stage| {
        for entry in &parsed.entries {
            let target = stage.join(&entry.rel_path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::File::create_new(target)?.write_all(&entry.data)?;
        }
        let outcome = if legacy_active {
            BackupOutcome::PreservedExisting(active_backup_dir.clone())
        } else {
            backup_solo_saves_with(saves_dir, true, copy_gameplay_tree)?
        };
        if let BackupOutcome::Created(ref p) = outcome {
            created_backup = Some(p.clone());
        }
        Ok(outcome)
    }) {
        Ok(outcome) => outcome,
        Err(failure) => {
            // Only remove a backup freshly created by THIS failed call if `live` rolled back cleanly.
            if failure.live_intact
                && let Some(fresh) = created_backup
            {
                let _ = fs::remove_dir_all(&fresh);
            }
            return Err(failure.err);
        }
    };

    Ok(ApplyOutcome {
        digest_hex: parsed.digest_hex,
        files_written: parsed.entries.len(),
        payload_bytes: parsed.payload_bytes,
        backup,
    })
}

/// Verifies `bundle_bytes`, ensures local solo saves are backed up once, and
/// installs the Host gameplay save containers while preserving `SettingsProfileSettings~*`.
pub fn apply_bundle_to_saves(saves_dir: &Path, bundle_bytes: &[u8]) -> io::Result<ApplyOutcome> {
    apply_bundle_to_saves_with(saves_dir, bundle_bytes, &DEFAULT_SWAP_HOOKS)
}

fn restore_solo_saves_with(
    saves_dir: &Path,
    hooks: &SwapHooks,
    remove_backup: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<usize> {
    let (backup_dir, marker_path) = match inspect_legacy_siblings(saves_dir)? {
        LegacySaveSiblings::None => (
            checked_sibling_path(saves_dir, SOLO_BACKUP_SUFFIX)?,
            checked_sibling_path(saves_dir, SYNC_MARKER_SUFFIX)?,
        ),
        LegacySaveSiblings::UnambiguousActive { backup_dir, marker_path } => (backup_dir, marker_path),
        LegacySaveSiblings::AmbiguousOrRecovery {
            previous_dir,
            stage_dir,
            pending_marker,
            backup_tmp_dir,
            backup_dir,
            marker_path,
        } => {
            return Err(format_legacy_ambiguous_error(
                saves_dir,
                &previous_dir,
                &stage_dir,
                &pending_marker,
                &backup_tmp_dir,
                &backup_dir,
                &marker_path,
            ));
        }
    };
    if !path_exists_no_follow(&backup_dir)? {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no solo save backup found"));
    }
    if !valid_solo_backup_at(&backup_dir) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "solo save backup is empty or not a regular directory"));
    }
    if read_marker_file_at(&marker_path).is_none() {
        return Err(io::Error::other(format!(
            "refusing to restore stale solo backup at {} without active co-op sync marker; inspect before restoring",
            backup_dir.display()
        )));
    }
    let restored = replace_gameplay_with(saves_dir, &marker_path, None, hooks, |stage| {
        let count = copy_gameplay_tree(&backup_dir, stage)?;
        if count == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "solo save backup contained no gameplay files"));
        }
        Ok(count)
    })
    .map_err(|f| f.err)?;

    if let Err(err) = remove_backup(&backup_dir) {
        return Err(io::Error::other(format!(
            "solo saves restored to {}, but cleaning up stale backup {} failed ({err}); inspect/remove it before syncing again",
            saves_dir.display(),
            backup_dir.display()
        )));
    }
    Ok(restored)
}

/// Restores `saves.solo-backup` back into `saves_dir` (preserving `SettingsProfileSettings~*`)
/// and removes the backup + sync marker so future solo progress will be backed up fresh.
pub fn restore_solo_saves(saves_dir: &Path) -> io::Result<usize> {
    restore_solo_saves_with(saves_dir, &DEFAULT_SWAP_HOOKS, remove_dir_all_path)
}

// ---------------------------------------------------------------------------
// BLAKE3 Challenge-Response TCP Wire Protocol
// ---------------------------------------------------------------------------

fn derive_auth_key(secret: &str) -> [u8; 32] {
    blake3::derive_key(AUTH_CONTEXT, secret.trim().as_bytes())
}

fn compute_auth_token(secret: &str, nonce: &[u8; 32], op: u8) -> [u8; 32] {
    let key = derive_auth_key(secret);
    let mut h = blake3::Hasher::new_keyed(&key);
    h.update(&WIRE_HELLO);
    h.update(nonce);
    h.update(&[op]);
    *h.finalize().as_bytes()
}

fn fresh_nonce(counter: u64) -> [u8; 32] {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let mut h = blake3::Hasher::new();
    h.update(b"larp-coop-save-nonce");
    h.update(&nanos.to_le_bytes());
    h.update(&counter.to_le_bytes());
    h.update(&std::process::id().to_le_bytes());
    let addr = (&h as *const blake3::Hasher) as usize;
    h.update(&addr.to_le_bytes());
    *h.finalize().as_bytes()
}

/// Handles a single incoming TCP save-sync connection on `coop-server`.
pub fn serve_save_sync_conn(
    mut stream: TcpStream,
    secret: &str,
    nonce_seq: u64,
    get_current_bundle: impl FnOnce() -> Option<SaveBundleInfo>,
    store_uploaded_bundle: impl FnOnce(SaveBundleInfo) -> io::Result<()>,
) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(6)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_nodelay(true);

    let nonce = fresh_nonce(nonce_seq);
    stream.write_all(&WIRE_HELLO)?;
    stream.write_all(&nonce)?;
    stream.flush()?;

    let mut req = [0u8; 33];
    stream.read_exact(&mut req)?;
    let op = req[0];
    let expected = compute_auth_token(secret, &nonce, op);
    let mut diff = 0u8;
    for (&a, &b) in expected.iter().zip(&req[1..33]) {
        diff |= a ^ b;
    }
    if diff != 0 {
        let _ = stream.write_all(&[RESP_DENIED]);
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "save-sync authentication failed"));
    }

    match op {
        OP_STATUS => match get_current_bundle() {
            Some(b) => {
                let mut hdr = [0u8; 1 + 4 + 4 + 64];
                hdr[0] = RESP_OK;
                hdr[1..5].copy_from_slice(&(b.bytes.len() as u32).to_le_bytes());
                hdr[5..9].copy_from_slice(&(b.file_count as u32).to_le_bytes());
                let hex = b.digest_hex.as_bytes();
                let copy_len = hex.len().min(64);
                hdr[9..9 + copy_len].copy_from_slice(&hex[..copy_len]);
                stream.write_all(&hdr)?;
            }
            None => {
                stream.write_all(&[RESP_NO_SAVE])?;
            }
        },
        OP_DOWNLOAD => match get_current_bundle() {
            Some(b) => {
                stream.write_all(&[RESP_OK])?;
                stream.write_all(&(b.bytes.len() as u32).to_le_bytes())?;
                stream.write_all(&b.bytes)?;
            }
            None => {
                stream.write_all(&[RESP_NO_SAVE])?;
            }
        },
        OP_UPLOAD => {
            let mut len_buf = [0u8; 4];
            stream.read_exact(&mut len_buf)?;
            let len = u32::from_le_bytes(len_buf) as usize;
            if len == 0 || len > MAX_SAVE_BUNDLE_BYTES {
                let _ = stream.write_all(&[RESP_ERR]);
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid uploaded save bundle size"));
            }
            let mut raw = vec![0u8; len];
            stream.read_exact(&mut raw)?;
            let parsed = verify_and_parse_bundle(&raw)?;
            let info = SaveBundleInfo {
                bytes: raw,
                digest_hex: parsed.digest_hex,
                file_count: parsed.entries.len(),
                payload_bytes: parsed.payload_bytes,
            };
            match store_uploaded_bundle(info) {
                Ok(()) => stream.write_all(&[RESP_OK])?,
                Err(_) => stream.write_all(&[RESP_ERR])?,
            }
        }
        _ => {
            let _ = stream.write_all(&[RESP_ERR]);
        }
    }
    stream.flush()
}

fn connect_and_auth(server: SocketAddr, secret: &str, op: u8, timeout: Duration) -> io::Result<TcpStream> {
    let mut stream = TcpStream::connect_timeout(&server, timeout)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_nodelay(true);

    let mut hello = [0u8; 5 + 32];
    stream.read_exact(&mut hello)?;
    if hello[..5] != WIRE_HELLO {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected save-sync greeting"));
    }
    let mut nonce = [0u8; 32];
    nonce.copy_from_slice(&hello[5..37]);
    let token = compute_auth_token(secret, &nonce, op);

    let mut req = [0u8; 33];
    req[0] = op;
    req[1..33].copy_from_slice(&token);
    stream.write_all(&req)?;
    stream.flush()?;
    Ok(stream)
}

/// Queries whether `coop-server` currently holds a Host save bundle.
pub fn query_remote_save(server: SocketAddr, secret: &str, timeout: Duration) -> io::Result<RemoteSaveStatus> {
    let mut stream = connect_and_auth(server, secret, OP_STATUS, timeout)?;
    let mut code = [0u8; 1];
    stream.read_exact(&mut code)?;
    match code[0] {
        RESP_OK => {
            let mut rest = [0u8; 4 + 4 + 64];
            stream.read_exact(&mut rest)?;
            let bundle_bytes = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
            let file_count = u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]);
            let digest_hex = String::from_utf8_lossy(&rest[8..72]).trim_end_matches('\0').to_owned();
            Ok(RemoteSaveStatus {
                available: true,
                bundle_bytes,
                file_count,
                digest_hex,
            })
        }
        RESP_NO_SAVE => Ok(RemoteSaveStatus {
            available: false,
            bundle_bytes: 0,
            file_count: 0,
            digest_hex: String::new(),
        }),
        RESP_DENIED => Err(io::Error::new(io::ErrorKind::PermissionDenied, "wrong session secret")),
        _ => Err(io::Error::other("server returned save-sync error")),
    }
}

/// Downloads and BLAKE3-verifies the Host save bundle from `coop-server`.
pub fn download_remote_save(server: SocketAddr, secret: &str, timeout: Duration) -> io::Result<Vec<u8>> {
    let mut stream = connect_and_auth(server, secret, OP_DOWNLOAD, timeout)?;
    let mut code = [0u8; 1];
    stream.read_exact(&mut code)?;
    match code[0] {
        RESP_OK => {
            let mut len_buf = [0u8; 4];
            stream.read_exact(&mut len_buf)?;
            let len = u32::from_le_bytes(len_buf) as usize;
            if len == 0 || len > MAX_SAVE_BUNDLE_BYTES {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid remote save bundle length"));
            }
            let mut buf = vec![0u8; len];
            stream.read_exact(&mut buf)?;
            let _ = verify_and_parse_bundle(&buf)?;
            Ok(buf)
        }
        RESP_NO_SAVE => Err(io::Error::new(io::ErrorKind::NotFound, "host has not shared a campaign save yet")),
        RESP_DENIED => Err(io::Error::new(io::ErrorKind::PermissionDenied, "wrong session secret")),
        _ => Err(io::Error::other("server returned save-sync error")),
    }
}

/// Uploads a packed Host save bundle to a dedicated `coop-server`.
pub fn upload_remote_save(server: SocketAddr, secret: &str, bundle_bytes: &[u8], timeout: Duration) -> io::Result<()> {
    let _ = verify_and_parse_bundle(bundle_bytes)?;
    let mut stream = connect_and_auth(server, secret, OP_UPLOAD, timeout)?;
    stream.write_all(&(bundle_bytes.len() as u32).to_le_bytes())?;
    stream.write_all(bundle_bytes)?;
    stream.flush()?;
    let mut code = [0u8; 1];
    stream.read_exact(&mut code)?;
    match code[0] {
        RESP_OK => Ok(()),
        RESP_DENIED => Err(io::Error::new(io::ErrorKind::PermissionDenied, "wrong session secret")),
        _ => Err(io::Error::other("server rejected uploaded save bundle")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("coop-save-sync-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn failed_restore_and_partial_writes_keep_active_campaign() {
        let root = temp_dir("rollback");
        let live = root.join("saves");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("active"), b"progress").unwrap();
        fs::create_dir_all(solo_backup_dir(&live).join("empty")).unwrap();
        assert!(restore_solo_saves(&live).is_err());
        assert_eq!(fs::read(live.join("active")).unwrap(), b"progress");
        let result: io::Result<()> = replace_gameplay(&live, None, |stage| {
            fs::write(stage.join("partial"), b"partial")?;
            Err(io::Error::other("simulated write failure"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(live.join("active")).unwrap(), b"progress");
        assert!(!live.join("partial").exists());
        fs::create_dir(sync_marker_path(&live)).unwrap();
        assert!(replace_gameplay(&live, Some("marker".into()), |_| Ok(())).is_err());
        assert_eq!(fs::read(live.join("active")).unwrap(), b"progress");
        fs::create_dir(root.join("saves.sync-previous")).unwrap();
        assert!(replace_gameplay(&live, None, |_| Ok(())).is_err());
        assert_eq!(fs::read(live.join("active")).unwrap(), b"progress");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pack_apply_backup_and_restore_preserves_guest_profile_settings_and_solo_save() {
        let root = temp_dir("roundtrip");
        let host_saves = root.join("host").join("saves");
        let guest_saves = root.join("guest").join("saves");

        // Host has v1 and v5 of SARC0015 + Player v2 + its own SettingsProfileSettings.
        let host_scid = host_saves.join("0009000000000001").join("00000000-0000-0000-0000-00007952987a");
        fs::create_dir_all(host_scid.join("SARC0015~abc").join("v1")).unwrap();
        fs::write(host_scid.join("SARC0015~abc").join("v1").join("0"), b"old-host-v1").unwrap();
        fs::create_dir_all(host_scid.join("SARC0015~abc").join("v5")).unwrap();
        fs::write(host_scid.join("SARC0015~abc").join("v5").join("0"), b"host-campaign-42pct").unwrap();
        fs::write(host_scid.join("SARC0015~abc").join("v5").join("manifest"), b"manifest-v5").unwrap();
        fs::create_dir_all(host_scid.join("Player~def").join("v2")).unwrap();
        fs::write(host_scid.join("Player~def").join("v2").join("0"), b"host-player-meta").unwrap();
        fs::create_dir_all(host_scid.join("SettingsProfileSettings~111").join("v3")).unwrap();
        fs::write(host_scid.join("SettingsProfileSettings~111").join("v3").join("0"), b"host-4k-settings").unwrap();

        // Guest has its own solo save + Guest 1080p settings.
        let guest_scid = guest_saves.join("0009000000000001").join("00000000-0000-0000-0000-00007952987a");
        fs::create_dir_all(guest_scid.join("SARC0000~solo").join("v1")).unwrap();
        fs::write(guest_scid.join("SARC0000~solo").join("v1").join("0"), b"guest-solo-10pct").unwrap();
        fs::create_dir_all(guest_scid.join("SettingsProfileSettings~111").join("v1")).unwrap();
        fs::write(guest_scid.join("SettingsProfileSettings~111").join("v1").join("0"), b"guest-1080p-dlss").unwrap();

        let bundle = pack_saves_dir(&host_saves).unwrap();
        assert_eq!(bundle.file_count, 3, "packs only highest v5 (2 files) + Player v2 (1 file), skipping SettingsProfileSettings");

        let outcome1 = apply_bundle_to_saves(&guest_saves, &bundle.bytes).unwrap();
        assert!(matches!(outcome1.backup, BackupOutcome::Created(_)));
        assert_eq!(
            fs::read(guest_scid.join("SARC0015~abc").join("v5").join("0")).unwrap(),
            b"host-campaign-42pct"
        );
        assert!(!guest_scid.join("SARC0000~solo").exists());
        // Guest profile settings untouched!
        assert_eq!(
            fs::read(guest_scid.join("SettingsProfileSettings~111").join("v1").join("0")).unwrap(),
            b"guest-1080p-dlss"
        );

        // Second sync must NOT overwrite the existing solo backup!
        fs::write(host_scid.join("SARC0015~abc").join("v5").join("0"), b"host-campaign-55pct").unwrap();
        let bundle2 = pack_saves_dir(&host_saves).unwrap();
        let outcome2 = apply_bundle_to_saves(&guest_saves, &bundle2.bytes).unwrap();
        assert!(matches!(outcome2.backup, BackupOutcome::PreservedExisting(_)));
        assert_eq!(
            fs::read(guest_scid.join("SARC0015~abc").join("v5").join("0")).unwrap(),
            b"host-campaign-55pct"
        );

        // Restore solo save brings back guest's original 10% solo save and keeps guest settings!
        let restored = restore_solo_saves(&guest_saves).unwrap();
        assert_eq!(restored, 1);
        assert_eq!(
            fs::read(guest_scid.join("SARC0000~solo").join("v1").join("0")).unwrap(),
            b"guest-solo-10pct"
        );
        assert!(!guest_scid.join("SARC0015~abc").exists());
        assert_eq!(
            fs::read(guest_scid.join("SettingsProfileSettings~111").join("v1").join("0")).unwrap(),
            b"guest-1080p-dlss"
        );
        assert!(!has_solo_backup(&guest_saves));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tcp_authenticated_status_upload_download_and_wrong_secret_rejection() {
        let root = temp_dir("tcp");
        let host_saves = root.join("saves");
        let scid = host_saves.join("0009000000000001").join("00000000-0000-0000-0000-00007952987a");
        fs::create_dir_all(scid.join("SARC0015~abc").join("v3")).unwrap();
        fs::write(scid.join("SARC0015~abc").join("v3").join("0"), b"tcp-synced-save-payload").unwrap();
        let packed = pack_saves_dir(&host_saves).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let store: Arc<Mutex<Option<SaveBundleInfo>>> = Arc::new(Mutex::new(None));
        let store_srv = Arc::clone(&store);

        let srv = thread::spawn(move || {
            for seq in 0..4u64 {
                let (stream, _) = listener.accept().unwrap();
                let st_get = Arc::clone(&store_srv);
                let st_put = Arc::clone(&store_srv);
                let _ = serve_save_sync_conn(
                    stream,
                    "top-secret-key",
                    seq,
                    move || st_get.lock().unwrap().clone(),
                    move |b| {
                        *st_put.lock().unwrap() = Some(b);
                        Ok(())
                    },
                );
            }
        });

        let timeout = Duration::from_secs(2);
        // 1. Wrong secret -> PermissionDenied.
        let bad = query_remote_save(addr, "wrong-secret", timeout);
        assert_eq!(bad.unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        // 2. Correct secret before upload -> available = false.
        let st0 = query_remote_save(addr, "top-secret-key", timeout).unwrap();
        assert!(!st0.available);

        // 3. Upload Host bundle -> OK.
        upload_remote_save(addr, "top-secret-key", &packed.bytes, timeout).unwrap();

        // 4. Download Host bundle -> exact match.
        let dl = download_remote_save(addr, "top-secret-key", timeout).unwrap();
        assert_eq!(dl, packed.bytes);

        srv.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_backup_without_marker_must_not_be_reused_across_two_consecutive_cycles() {
        let root = temp_dir("two-cycles-stale");
        let host = root.join("host_saves");
        let guest = root.join("guest_saves");
        let scid = "0009000000000001/00000000-0000-0000-0000-00007952987a";
        let solo_rel = format!("{scid}/SARC0000~solo/v1");
        let host_rel = format!("{scid}/SARC0015~host/v5");
        let cfg_rel = format!("{scid}/SettingsProfileSettings~111/v1");

        // Cycle 1: Solo v1 + Guest settings, Host Co-op A.
        fs::create_dir_all(guest.join(&solo_rel)).unwrap();
        fs::write(guest.join(&solo_rel).join("0"), b"solo-cycle-1-ch1").unwrap();
        fs::create_dir_all(guest.join(&cfg_rel)).unwrap();
        fs::write(guest.join(&cfg_rel).join("0"), b"guest-cfg").unwrap();
        fs::create_dir_all(host.join(&host_rel)).unwrap();
        fs::write(host.join(&host_rel).join("0"), b"coop-cycle-1-A").unwrap();

        let bundle_a = pack_saves_dir(&host).unwrap();
        let out1 = apply_bundle_to_saves(&guest, &bundle_a.bytes).unwrap();
        assert!(matches!(out1.backup, BackupOutcome::Created(_)));
        assert_eq!(fs::read(guest.join(&host_rel).join("0")).unwrap(), b"coop-cycle-1-A");

        // Snapshot Cycle 1 backup before restore to simulate post-restore cleanup failure
        // (restore succeeded & deleted sync marker, but saves.solo-backup remained on disk).
        let backup_dir = solo_backup_dir(&guest);
        let stale_copy = root.join("simulated_leftover_backup");
        fs::create_dir_all(stale_copy.join(&solo_rel)).unwrap();
        fs::copy(backup_dir.join(&solo_rel).join("0"), stale_copy.join(&solo_rel).join("0")).unwrap();

        restore_solo_saves(&guest).unwrap();
        assert_eq!(fs::read(guest.join(&solo_rel).join("0")).unwrap(), b"solo-cycle-1-ch1");
        assert!(read_sync_marker(&guest).is_none());
        // Simulate cleanup failure leaving stale Cycle 1 backup behind after restore!
        fs::rename(&stale_copy, &backup_dir).unwrap();

        // Guest plays solo between cycles -> saves now hold newer Cycle 2 solo progress!
        fs::write(guest.join(&solo_rel).join("0"), b"solo-cycle-2-ch9-20h").unwrap();

        // Cycle 2: Host Co-op B. apply_bundle_to_saves MUST refuse to reuse stale Cycle 1 backup
        // and MUST NOT overwrite Cycle 2 solo progress!
        fs::write(host.join(&host_rel).join("0"), b"coop-cycle-2-B").unwrap();
        let bundle_b = pack_saves_dir(&host).unwrap();
        let cycle2 = apply_bundle_to_saves(&guest, &bundle_b.bytes);
        assert!(
            cycle2.is_err(),
            "stale solo backup without active sync marker must be rejected, not reused as PreservedExisting"
        );
        assert_eq!(
            fs::read(guest.join(&solo_rel).join("0")).unwrap(),
            b"solo-cycle-2-ch9-20h",
            "Cycle 2 solo progress must remain untouched when stale backup blocks sync"
        );
        assert_eq!(
            fs::read(backup_dir.join(&solo_rel).join("0")).unwrap(),
            b"solo-cycle-1-ch1",
            "stale backup must remain preserved for user inspection"
        );

        // Once stale backup is cleared, Cycle 2 backs up Cycle 2 solo progress cleanly and restores it!
        fs::remove_dir_all(&backup_dir).unwrap();
        let out2 = apply_bundle_to_saves(&guest, &bundle_b.bytes).unwrap();
        assert!(matches!(out2.backup, BackupOutcome::Created(_)));
        assert_eq!(fs::read(guest.join(&host_rel).join("0")).unwrap(), b"coop-cycle-2-B");
        restore_solo_saves(&guest).unwrap();
        assert_eq!(fs::read(guest.join(&solo_rel).join("0")).unwrap(), b"solo-cycle-2-ch9-20h");
        assert_eq!(fs::read(guest.join(&cfg_rel).join("0")).unwrap(), b"guest-cfg");
        assert!(!has_solo_backup(&guest) && read_sync_marker(&guest).is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn preexisting_unrelated_paths_partial_backup_and_marker_rollback_never_delete_or_orphan() {
        let root = temp_dir("preexisting-and-partial");
        let host = root.join("host_saves");
        let guest = root.join("guest_saves");
        let scid = "0009000000000001/00000000-0000-0000-0000-00007952987a";
        let solo_rel = format!("{scid}/SARC0000~solo/v1");
        let host_rel = format!("{scid}/SARC0015~host/v5");

        fs::create_dir_all(guest.join(&solo_rel)).unwrap();
        fs::write(guest.join(&solo_rel).join("0"), b"solo-orig").unwrap();
        fs::create_dir_all(host.join(&host_rel)).unwrap();
        fs::write(host.join(&host_rel).join("0"), b"coop-host").unwrap();
        let bundle = pack_saves_dir(&host).unwrap();

        // Unrelated sibling files beside saves/ must never be touched.
        let unrelated_file = root.join("unrelated_notes.txt");
        fs::write(&unrelated_file, b"keep-me-forever").unwrap();

        // 1. Pre-existing partial backup / unrelated dir at saves.solo-backup.tmp must NOT be deleted!
        let backup_tmp = guest.with_file_name("saves.solo-backup.tmp");
        fs::create_dir_all(&backup_tmp).unwrap();
        fs::write(backup_tmp.join("partial.dat"), b"do-not-delete").unwrap();
        assert!(backup_solo_saves(&guest).is_err(), "pre-existing saves.solo-backup.tmp must block backup");
        assert_eq!(
            fs::read(backup_tmp.join("partial.dat")).unwrap(),
            b"do-not-delete",
            "pre-existing saves.solo-backup.tmp must never be deleted"
        );
        fs::remove_dir_all(&backup_tmp).unwrap();

        // 2. Pre-existing unrelated regular file or empty dir at saves.solo-backup must NOT be overwritten/deleted!
        let backup_path = solo_backup_dir(&guest);
        fs::write(&backup_path, b"user-note-at-backup-name").unwrap();
        assert!(backup_solo_saves(&guest).is_err(), "regular file at saves.solo-backup must block backup");
        assert_eq!(
            fs::read(&backup_path).unwrap(),
            b"user-note-at-backup-name",
            "pre-existing regular file at saves.solo-backup must never be deleted"
        );
        fs::remove_file(&backup_path).unwrap();

        // 3. Pre-existing saves.sync-marker-pending must fail BEFORE creating saves.solo-backup or touching saves!
        let pending = guest.with_file_name("saves.sync-marker-pending");
        fs::write(&pending, b"preexisting-pending").unwrap();
        assert!(apply_bundle_to_saves(&guest, &bundle.bytes).is_err());
        assert_eq!(fs::read(&pending).unwrap(), b"preexisting-pending");
        assert!(!backup_path.exists(), "failed apply before swap must not leave orphaned saves.solo-backup");
        assert_eq!(fs::read(guest.join(&solo_rel).join("0")).unwrap(), b"solo-orig");
        fs::remove_file(&pending).unwrap();

        // 4. Marker failure during first apply_bundle_to_saves must NOT leave an orphaned saves.solo-backup!
        let marker = sync_marker_path(&guest);
        fs::create_dir(&marker).unwrap();
        assert!(apply_bundle_to_saves(&guest, &bundle.bytes).is_err());
        assert_eq!(fs::read(guest.join(&solo_rel).join("0")).unwrap(), b"solo-orig");
        assert!(!backup_path.exists(), "rolled-back first apply must not orphan saves.solo-backup");
        fs::remove_dir(&marker).unwrap();

        // 5. Partial copy interrupted inside backup_solo_saves (e.g., symlink inside saves/):
        //    must clean up its own staging dir and leave saves untouched.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = root.join("outside_secret.txt");
            fs::write(&outside, b"outside").unwrap();
            let inner_link = guest.join(&solo_rel).join("z_bad_link");
            symlink(&outside, &inner_link).unwrap();
            assert!(backup_solo_saves(&guest).is_err());
            assert!(!backup_tmp.exists(), "aborted partial backup copy must clean up its own tmp staging dir");
            assert_eq!(fs::read(&outside).unwrap(), b"outside");
            fs::remove_file(&inner_link).unwrap();

            // Dangling symlink at saves.sync-previous must block swap and must NOT be overwritten!
            let prev = guest.with_file_name("saves.sync-previous");
            symlink(root.join("nonexistent_target"), &prev).unwrap();
            assert!(apply_bundle_to_saves(&guest, &bundle.bytes).is_err());
            assert!(fs::symlink_metadata(&prev).unwrap().file_type().is_symlink());
            fs::remove_file(&prev).unwrap();
        }

        assert_eq!(fs::read(&unrelated_file).unwrap(), b"keep-me-forever");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn injected_cleanup_marker_and_rollback_failures_preserve_all_recovery_data() {
        fn fail_rename(_: &Path, _: &Path) -> io::Result<()> {
            Err(io::Error::other("injected rename failure"))
        }
        fn fail_remove(_: &Path) -> io::Result<()> {
            Err(io::Error::other("injected remove failure"))
        }

        let root = temp_dir("injected-faults");
        let host = root.join("host_saves");
        let guest = root.join("guest_saves");
        let scid = "0009000000000001/00000000-0000-0000-0000-00007952987a";
        let solo_rel = format!("{scid}/SARC0000~solo/v1");
        let host_rel = format!("{scid}/SARC0015~host/v5");
        let cfg_rel = format!("{scid}/SettingsProfileSettings~111/v1");

        fs::create_dir_all(guest.join(&solo_rel)).unwrap();
        fs::write(guest.join(&solo_rel).join("0"), b"solo-v1").unwrap();
        fs::create_dir_all(guest.join(&cfg_rel)).unwrap();
        fs::write(guest.join(&cfg_rel).join("0"), b"guest-cfg").unwrap();
        fs::create_dir_all(host.join(&host_rel)).unwrap();
        fs::write(host.join(&host_rel).join("0"), b"coop-A").unwrap();
        let bundle_a = pack_saves_dir(&host).unwrap();

        let backup_dir = solo_backup_dir(&guest);
        let prev_dir = sync_previous_dir(&guest);
        let stage_dir = sync_stage_dir(&guest);
        let pending_marker = sync_marker_pending_path(&guest);
        let marker_path = sync_marker_path(&guest);

        // 1. Injected marker commit failure on first apply: clean rollback restores solo-v1,
        //    removes pending marker, and removes the freshly-created backup so no stale backup is orphaned.
        let hooks_marker_fail = SwapHooks { commit_marker: fail_rename, ..DEFAULT_SWAP_HOOKS };
        assert!(apply_bundle_to_saves_with(&guest, &bundle_a.bytes, &hooks_marker_fail).is_err());
        assert_eq!(fs::read(guest.join(&solo_rel).join("0")).unwrap(), b"solo-v1");
        assert_eq!(fs::read(guest.join(&cfg_rel).join("0")).unwrap(), b"guest-cfg");
        assert!(!prev_dir.exists() && !stage_dir.exists() && !pending_marker.exists());
        assert!(!backup_dir.exists(), "clean rollback of first apply must not leave orphaned solo backup");
        assert!(read_sync_marker(&guest).is_none());

        // 2. Normal Cycle 1 apply succeeds, then injected marker failure on 2nd apply MUST preserve
        //    the pre-existing solo backup (`PreservedExisting`) while rolling back active co-op A!
        apply_bundle_to_saves(&guest, &bundle_a.bytes).unwrap();
        fs::write(host.join(&host_rel).join("0"), b"coop-A2").unwrap();
        let bundle_a2 = pack_saves_dir(&host).unwrap();
        assert!(apply_bundle_to_saves_with(&guest, &bundle_a2.bytes, &hooks_marker_fail).is_err());
        assert_eq!(fs::read(guest.join(&host_rel).join("0")).unwrap(), b"coop-A");
        assert_eq!(fs::read(backup_dir.join(&solo_rel).join("0")).unwrap(), b"solo-v1", "existing backup must survive rollback");
        assert!(read_sync_marker(&guest).is_some());
        assert!(!prev_dir.exists() && !stage_dir.exists() && !pending_marker.exists());

        // 3. Injected failure removing `saves.sync-previous` during restore MUST fail AND keep `saves.solo-backup`!
        let hooks_prev_cleanup_fail = SwapHooks { remove_previous: fail_remove, ..DEFAULT_SWAP_HOOKS };
        assert!(restore_solo_saves_with(&guest, &hooks_prev_cleanup_fail, remove_dir_all_path).is_err());
        assert!(prev_dir.exists(), "failed previous cleanup must preserve saves.sync-previous");
        assert!(has_solo_backup(&guest), "must not delete solo backup when swap cleanup failed");
        assert_eq!(fs::read(guest.join(&solo_rel).join("0")).unwrap(), b"solo-v1");
        // Put co-op A back so we can test direct post-restore backup cleanup failure next.
        fs::remove_dir_all(&guest).unwrap();
        fs::rename(&prev_dir, &guest).unwrap();
        fs::write(&marker_path, b"restored-for-test\n").unwrap();

        // 4. Injected failure cleaning `saves.solo-backup` AFTER restore succeeds:
        //    MUST return Err (never silently swallow!), restores solo-v1, removes marker, keeps stale backup,
        //    and blocks a subsequent Cycle 2 apply from reusing the stale backup!
        let err = restore_solo_saves_with(&guest, &DEFAULT_SWAP_HOOKS, fail_remove).unwrap_err();
        assert!(err.to_string().contains("cleaning up stale backup"));
        assert_eq!(fs::read(guest.join(&solo_rel).join("0")).unwrap(), b"solo-v1");
        assert!(read_sync_marker(&guest).is_none());
        assert!(has_solo_backup(&guest));
        fs::write(guest.join(&solo_rel).join("0"), b"solo-v2-after-failed-cleanup").unwrap();
        assert!(apply_bundle_to_saves(&guest, &bundle_a2.bytes).is_err());
        assert_eq!(fs::read(guest.join(&solo_rel).join("0")).unwrap(), b"solo-v2-after-failed-cleanup");
        fs::remove_dir_all(&backup_dir).unwrap();

        // 5. Injected marker failure + injected rollback `rename(previous, live)` failure:
        //    MUST NOT delete `saves.sync-stage` or `saves.sync-previous` (nor `saves.solo-backup`)!
        let hooks_double_fail = SwapHooks {
            commit_marker: fail_rename,
            rollback_prev_to_live: fail_rename,
            ..DEFAULT_SWAP_HOOKS
        };
        let err = apply_bundle_to_saves_with(&guest, &bundle_a2.bytes, &hooks_double_fail).unwrap_err();
        assert!(err.to_string().contains(SYNC_PREVIOUS_SUFFIX));
        assert!(err.to_string().contains(SYNC_STAGE_SUFFIX));
        assert!(!guest.exists());
        assert_eq!(fs::read(prev_dir.join(&solo_rel).join("0")).unwrap(), b"solo-v2-after-failed-cleanup");
        assert_eq!(fs::read(stage_dir.join(&host_rel).join("0")).unwrap(), b"coop-A2");
        assert_eq!(fs::read(backup_dir.join(&solo_rel).join("0")).unwrap(), b"solo-v2-after-failed-cleanup");
        // Recover manually and test rollback_live_to_stage failure too.
        fs::remove_dir_all(&stage_dir).unwrap();
        fs::remove_dir_all(&backup_dir).unwrap();
        let _ = fs::remove_file(&pending_marker);
        fs::rename(&prev_dir, &guest).unwrap();

        let hooks_stage_rb_fail = SwapHooks {
            commit_marker: fail_rename,
            rollback_live_to_stage: fail_rename,
            ..DEFAULT_SWAP_HOOKS
        };
        let err = apply_bundle_to_saves_with(&guest, &bundle_a2.bytes, &hooks_stage_rb_fail).unwrap_err();
        assert!(err.to_string().contains(SYNC_PREVIOUS_SUFFIX));
        assert_eq!(fs::read(prev_dir.join(&solo_rel).join("0")).unwrap(), b"solo-v2-after-failed-cleanup");
        assert_eq!(fs::read(guest.join(&host_rel).join("0")).unwrap(), b"coop-A2");
        assert_eq!(fs::read(backup_dir.join(&solo_rel).join("0")).unwrap(), b"solo-v2-after-failed-cleanup");

        // 6. Injected partial copy failure inside backup_solo_saves_with cleans up its own staging dir.
        fs::remove_dir_all(&guest).unwrap();
        fs::remove_dir_all(&backup_dir).unwrap();
        let _ = fs::remove_file(&pending_marker);
        fs::rename(&prev_dir, &guest).unwrap();
        let backup_tmp = solo_backup_tmp_dir(&guest);
        let partial_err = backup_solo_saves_with(&guest, false, |_src, dst| {
            fs::write(dst.join("half_written"), b"partial")?;
            Err(io::Error::other("injected disk full mid-backup"))
        });
        assert!(partial_err.is_err());
        assert!(!backup_tmp.exists(), "partial backup copy must clean up its own staging dir");
        assert!(!backup_dir.exists());
        assert_eq!(fs::read(guest.join(&solo_rel).join("0")).unwrap(), b"solo-v2-after-failed-cleanup");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // Symlink at `saves.solo-backup` or `saves.coop-synced.txt` or `saves/` itself must fail closed!
            let outside_dir = root.join("outside_dir");
            fs::create_dir_all(&outside_dir).unwrap();
            fs::write(outside_dir.join("keep.txt"), b"precious").unwrap();

            symlink(&outside_dir, &backup_dir).unwrap();
            assert!(!has_solo_backup(&guest), "symlink at saves.solo-backup must not count as a valid backup");
            assert!(apply_bundle_to_saves(&guest, &bundle_a2.bytes).is_err());
            assert!(restore_solo_saves(&guest).is_err());
            assert_eq!(fs::read(outside_dir.join("keep.txt")).unwrap(), b"precious");
            fs::remove_file(&backup_dir).unwrap();

            let outside_file = root.join("outside_marker.txt");
            fs::write(&outside_file, b"keep-marker-target").unwrap();
            symlink(&outside_file, &marker_path).unwrap();
            assert!(read_sync_marker(&guest).is_none(), "symlink marker must not be trusted");
            assert!(apply_bundle_to_saves(&guest, &bundle_a2.bytes).is_err());
            assert_eq!(fs::read(&outside_file).unwrap(), b"keep-marker-target");
            fs::remove_file(&marker_path).unwrap();

            let linked_saves = root.join("saves_link");
            symlink(&guest, &linked_saves).unwrap();
            assert!(backup_solo_saves(&linked_saves).is_err(), "direct backup on symlink path must refuse");
            assert!(apply_bundle_to_saves(&linked_saves, &bundle_a2.bytes).is_err());
            assert!(linked_saves.is_symlink());
            fs::remove_file(&linked_saves).unwrap();
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sa1_to_sa6_regression_repro_in_temp_dirs() {
        let root = temp_dir("sa-repro");
        let xuid_scid = "0009000000000001/00000000-0000-0000-0000-00007952987a";
        let slot_a = format!("{xuid_scid}/SARC0001~profA/v1");
        let slot_b = format!("{xuid_scid}/SARC0002~profB/v1");
        let host_slot = format!("{xuid_scid}/SARC0015~host/v5");

        let host_dir = root.join("host_src").join("saves");
        fs::create_dir_all(host_dir.join(&host_slot)).unwrap();
        fs::write(host_dir.join(&host_slot).join("0"), b"host-coop").unwrap();
        let bundle = pack_saves_dir(&host_dir).unwrap();

        // SA-1: two sibling linked save targets under the same parent (`shared/profile_a` and `shared/profile_b`)
        // MUST keep completely isolated backups/markers and NEVER skip backing up or overwrite profile_b!
        let shared = root.join("shared");
        let prof_a = shared.join("profile_a");
        let prof_b = shared.join("profile_b");
        fs::create_dir_all(prof_a.join(&slot_a)).unwrap();
        fs::write(prof_a.join(&slot_a).join("0"), b"solo-profile-A").unwrap();
        fs::create_dir_all(prof_b.join(&slot_b)).unwrap();
        fs::write(prof_b.join(&slot_b).join("0"), b"solo-profile-B").unwrap();

        let out_a = apply_bundle_to_saves(&prof_a, &bundle.bytes).unwrap();
        assert!(matches!(out_a.backup, BackupOutcome::Created(_)));
        let out_b = apply_bundle_to_saves(&prof_b, &bundle.bytes).unwrap();
        assert!(
            matches!(out_b.backup, BackupOutcome::Created(_)),
            "SA-1: sibling profile_b must create its OWN solo backup instead of reusing profile_a's ({out_b:?})"
        );
        assert_ne!(solo_backup_dir(&prof_a), solo_backup_dir(&prof_b));
        assert_ne!(sync_marker_path(&prof_a), sync_marker_path(&prof_b));

        restore_solo_saves(&prof_b).unwrap();
        assert_eq!(
            fs::read(prof_b.join(&slot_b).join("0")).unwrap(),
            b"solo-profile-B",
            "SA-1: restoring profile_b must restore profile B's own solo save, never profile A's"
        );
        assert!(has_solo_backup(&prof_a), "SA-1: restoring profile_b must leave profile_a's backup intact");
        restore_solo_saves(&prof_a).unwrap();
        assert_eq!(fs::read(prof_a.join(&slot_a).join("0")).unwrap(), b"solo-profile-A");

        // SA-2: pack_saves_dir must NOT silently drop leading-zero `v01` folders or symlinks inside saves!
        let v01_saves = root.join("v01_saves");
        fs::create_dir_all(v01_saves.join(format!("{xuid_scid}/SARC0003~z/v01"))).unwrap();
        fs::write(v01_saves.join(format!("{xuid_scid}/SARC0003~z/v01/0")), b"v01-data").unwrap();
        let packed_v01 = pack_saves_dir(&v01_saves);
        assert!(packed_v01.is_ok(), "SA-2: leading-zero version folder v01 must be packed, not dropped: {packed_v01:?}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym_saves = root.join("sym_inside_saves");
            fs::create_dir_all(sym_saves.join(&host_slot)).unwrap();
            fs::write(sym_saves.join(&host_slot).join("0"), b"good").unwrap();
            let outside = root.join("outside.dat");
            fs::write(&outside, b"secret").unwrap();
            symlink(&outside, sym_saves.join(format!("{xuid_scid}/bad_link"))).unwrap();
            assert!(
                pack_saves_dir(&sym_saves).is_err(),
                "SA-2: symlink inside saves must fail pack_saves_dir instead of silently omitting entries"
            );
        }

        // SA-3: case-variant `settingsprofilesettings~` and `.TMP` must be rejected by validate_rel_path!
        assert!(
            validate_rel_path(&format!("{xuid_scid}/settingsprofilesettings~111/v99/0")).is_err(),
            "SA-3: case-variant SettingsProfileSettings~ segment must be rejected"
        );
        assert!(
            validate_rel_path(&format!("{xuid_scid}/SARC0001/V1.NEW/0")).is_err(),
            "SA-3: uppercase temp segment .NEW must be rejected"
        );

        // SA-5: public restore_solo_saves must refuse a stale backup when saves.coop-synced.txt is absent!
        let stale_root = root.join("sa5_stale");
        let stale_live = stale_root.join("saves");
        fs::create_dir_all(stale_live.join(&slot_a)).unwrap();
        fs::write(stale_live.join(&slot_a).join("0"), b"newer-solo-ch9").unwrap();
        let stale_bkp = solo_backup_dir(&stale_live);
        fs::create_dir_all(stale_bkp.join(&slot_a)).unwrap();
        fs::write(stale_bkp.join(&slot_a).join("0"), b"stale-solo-ch1").unwrap();
        assert!(
            restore_solo_saves(&stale_live).is_err(),
            "SA-5: restore_solo_saves must refuse to overwrite solo progress when sync marker is missing"
        );
        assert_eq!(fs::read(stale_live.join(&slot_a).join("0")).unwrap(), b"newer-solo-ch9");

        // SA-6: empty-subdir solo backup must NOT count as a valid backup in has_solo_backup!
        let empty_sub_root = root.join("sa6_empty_sub");
        let empty_sub_live = empty_sub_root.join("saves");
        fs::create_dir_all(empty_sub_live.join(&slot_a)).unwrap();
        fs::write(empty_sub_live.join(&slot_a).join("0"), b"solo-live").unwrap();
        fs::create_dir_all(solo_backup_dir(&empty_sub_live).join("empty_only")).unwrap();
        assert!(
            !has_solo_backup(&empty_sub_live),
            "SA-6: backup containing only empty subdirectories must not report has_solo_backup == true"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_saves_compatibility_restores_unambiguous_and_stops_on_ambiguous() {
        let root = temp_dir("legacy-compat-and-ambiguity");
        let xuid_scid = "0009000000000001/00000000-0000-0000-0000-00007952987a";
        let solo_rel = format!("{xuid_scid}/SARC0001~solo/v1");
        let host_rel = format!("{xuid_scid}/SARC0015~host/v5");
        let cfg_rel = format!("{xuid_scid}/SettingsProfileSettings~111/v1");

        let host_dir = root.join("host_src").join("saves");
        fs::create_dir_all(host_dir.join(&host_rel)).unwrap();
        fs::write(host_dir.join(&host_rel).join("0"), b"coop-v2").unwrap();
        let bundle = pack_saves_dir(&host_dir).unwrap();

        // 1. Unambiguous single legacy linked directory + unrelated non-save sibling folder:
        //    must recognize legacy `saves.solo-backup` + `saves.coop-synced.txt`, preserve on re-sync,
        //    and restore + clean up cleanly, then transition to scoped `<name>.*` on the next cycle.
        let solo_parent = root.join("unambiguous_parent");
        let shared = solo_parent.join("shared_saves");
        fs::create_dir_all(shared.join(&host_rel)).unwrap();
        fs::write(shared.join(&host_rel).join("0"), b"coop-v1").unwrap();
        fs::create_dir_all(shared.join(&cfg_rel)).unwrap();
        fs::write(shared.join(&cfg_rel).join("0"), b"guest-cfg").unwrap();
        let unrelated_dir = solo_parent.join("unrelated_photos");
        fs::create_dir_all(&unrelated_dir).unwrap();
        fs::write(unrelated_dir.join("vacation.jpg"), b"jpg").unwrap();

        let leg_bkp = solo_parent.join(SOLO_BACKUP_DIR_NAME);
        let leg_mrk = solo_parent.join(SYNC_MARKER_FILE_NAME);
        fs::create_dir_all(leg_bkp.join(&solo_rel)).unwrap();
        fs::write(leg_bkp.join(&solo_rel).join("0"), b"legacy-solo-orig").unwrap();
        fs::write(&leg_mrk, b"legacy-digest-1 (1 files, 7 bytes)\n").unwrap();

        assert!(matches!(
            inspect_legacy_siblings(&shared).unwrap(),
            LegacySaveSiblings::UnambiguousActive { .. }
        ));
        assert!(has_solo_backup(&shared));
        assert!(read_sync_marker(&shared).is_some());

        // Re-sync while on unambiguous legacy preserves legacy backup and updates legacy marker (no duplicate backup).
        let resync = apply_bundle_to_saves(&shared, &bundle.bytes).unwrap();
        assert_eq!(resync.backup, BackupOutcome::PreservedExisting(leg_bkp.clone()));
        assert!(!solo_backup_dir(&shared).exists());
        assert_eq!(fs::read(shared.join(&host_rel).join("0")).unwrap(), b"coop-v2");
        assert_eq!(fs::read(shared.join(&cfg_rel).join("0")).unwrap(), b"guest-cfg");

        // Restore brings back legacy solo save and cleans up legacy backup + marker cleanly.
        assert_eq!(restore_solo_saves(&shared).unwrap(), 1);
        assert_eq!(fs::read(shared.join(&solo_rel).join("0")).unwrap(), b"legacy-solo-orig");
        assert_eq!(fs::read(shared.join(&cfg_rel).join("0")).unwrap(), b"guest-cfg");
        assert!(!leg_bkp.exists() && !leg_mrk.exists());

        // Next sync creates scoped `shared_saves.solo-backup` and `shared_saves.coop-synced.txt`.
        let next = apply_bundle_to_saves(&shared, &bundle.bytes).unwrap();
        assert_eq!(next.backup, BackupOutcome::Created(solo_backup_dir(&shared)));
        assert!(solo_backup_dir(&shared).exists() && !leg_bkp.exists());
        restore_solo_saves(&shared).unwrap();

        // 2. Ambiguous legacy: TWO sibling save targets (`profile_a`, `profile_b`) + legacy `saves.*`
        //    MUST stop ALL operations on BOTH targets without deleting or overwriting a single byte!
        let amb_parent = root.join("ambiguous_parent");
        let pa = amb_parent.join("profile_a");
        let pb = amb_parent.join("profile_b");
        fs::create_dir_all(pa.join(&solo_rel)).unwrap();
        fs::write(pa.join(&solo_rel).join("0"), b"pa-data").unwrap();
        fs::create_dir_all(pb.join(&solo_rel)).unwrap();
        fs::write(pb.join(&solo_rel).join("0"), b"pb-data").unwrap();
        let amb_bkp = amb_parent.join(SOLO_BACKUP_DIR_NAME);
        let amb_mrk = amb_parent.join(SYNC_MARKER_FILE_NAME);
        fs::create_dir_all(amb_bkp.join(&solo_rel)).unwrap();
        fs::write(amb_bkp.join(&solo_rel).join("0"), b"unknown-owner-backup").unwrap();
        fs::write(&amb_mrk, b"legacy-marker\n").unwrap();

        for target in [&pa, &pb] {
            assert!(matches!(
                inspect_legacy_siblings(target).unwrap(),
                LegacySaveSiblings::AmbiguousOrRecovery { .. }
            ));
            assert!(!has_solo_backup(target));
            assert!(read_sync_marker(target).is_none());
            assert!(apply_bundle_to_saves(target, &bundle.bytes).is_err());
            assert!(restore_solo_saves(target).is_err());
            assert!(backup_solo_saves(target).is_err());
        }
        assert_eq!(fs::read(pa.join(&solo_rel).join("0")).unwrap(), b"pa-data");
        assert_eq!(fs::read(pb.join(&solo_rel).join("0")).unwrap(), b"pb-data");
        assert_eq!(fs::read(amb_bkp.join(&solo_rel).join("0")).unwrap(), b"unknown-owner-backup");
        assert_eq!(fs::read(&amb_mrk).unwrap(), b"legacy-marker\n");

        // 3. Sibling literally named `saves` alongside `profile_b`: `saves.*` belongs strictly to `saves`,
        //    so both `saves` and `profile_b` sync and restore completely independently.
        let mixed = root.join("mixed_parent");
        let std_saves = mixed.join("saves");
        let extra_prof = mixed.join("profile_b");
        fs::create_dir_all(std_saves.join(&solo_rel)).unwrap();
        fs::write(std_saves.join(&solo_rel).join("0"), b"std-solo").unwrap();
        fs::create_dir_all(extra_prof.join(&solo_rel)).unwrap();
        fs::write(extra_prof.join(&solo_rel).join("0"), b"extra-solo").unwrap();

        let o_std = apply_bundle_to_saves(&std_saves, &bundle.bytes).unwrap();
        assert_eq!(o_std.backup, BackupOutcome::Created(mixed.join(SOLO_BACKUP_DIR_NAME)));
        let o_ext = apply_bundle_to_saves(&extra_prof, &bundle.bytes).unwrap();
        assert_eq!(o_ext.backup, BackupOutcome::Created(mixed.join("profile_b.solo-backup")));
        restore_solo_saves(&extra_prof).unwrap();
        assert_eq!(fs::read(extra_prof.join(&solo_rel).join("0")).unwrap(), b"extra-solo");
        assert!(has_solo_backup(&std_saves));
        restore_solo_saves(&std_saves).unwrap();
        assert_eq!(fs::read(std_saves.join(&solo_rel).join("0")).unwrap(), b"std-solo");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pack_saves_dir_rejects_unreadable_entries_symlinks_and_ambiguous_versions() {
        let root = temp_dir("pack-strict");
        let xuid_scid = "0009000000000001/00000000-0000-0000-0000-00007952987a";

        // 1. Uppercase V3 beats v2 cleanly.
        let ver_dir = root.join("upper_ver");
        fs::create_dir_all(ver_dir.join(format!("{xuid_scid}/SARC0001/v2"))).unwrap();
        fs::write(ver_dir.join(format!("{xuid_scid}/SARC0001/v2/0")), b"old").unwrap();
        fs::create_dir_all(ver_dir.join(format!("{xuid_scid}/SARC0001/V3"))).unwrap();
        fs::write(ver_dir.join(format!("{xuid_scid}/SARC0001/V3/0")), b"newer-V3").unwrap();
        let packed = pack_saves_dir(&ver_dir).unwrap();
        let parsed = verify_and_parse_bundle(&packed.bytes).unwrap();
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].data, b"newer-V3");

        // 2. Duplicate numeric version folders (`v1` + `v01`) must fail closed instead of picking arbitrarily.
        let dup_dir = root.join("dup_ver");
        fs::create_dir_all(dup_dir.join(format!("{xuid_scid}/SARC0001/v1"))).unwrap();
        fs::write(dup_dir.join(format!("{xuid_scid}/SARC0001/v1/0")), b"a").unwrap();
        fs::create_dir_all(dup_dir.join(format!("{xuid_scid}/SARC0001/v01"))).unwrap();
        fs::write(dup_dir.join(format!("{xuid_scid}/SARC0001/v01/0")), b"b").unwrap();
        assert!(
            pack_saves_dir(&dup_dir).is_err(),
            "duplicate version folders v1 and v01 must fail closed"
        );

        // 3. Unreadable container directory must fail pack_saves_dir instead of returning a partial bundle.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked_root = root.join("unreadable_saves");
            let good_slot = locked_root.join(format!("{xuid_scid}/SARC0001/v1"));
            let locked_slot = locked_root.join(format!("{xuid_scid}/Player~locked"));
            fs::create_dir_all(&good_slot).unwrap();
            fs::write(good_slot.join("0"), b"good-slot").unwrap();
            fs::create_dir_all(locked_slot.join("v1")).unwrap();
            fs::write(locked_slot.join("v1/0"), b"player-meta").unwrap();

            fs::set_permissions(&locked_slot, fs::Permissions::from_mode(0o000)).unwrap();
            let can_still_read = fs::read_dir(&locked_slot).is_ok();
            if !can_still_read {
                assert!(
                    pack_saves_dir(&locked_root).is_err(),
                    "unreadable container dir must fail pack_saves_dir instead of silently shipping a truncated bundle"
                );
            }
            fs::set_permissions(&locked_slot, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn case_insensitive_profile_settings_and_restore_marker_rollback_are_protected() {
        let root = temp_dir("sa3-sa5-strict");
        let xuid_scid = "0009000000000001/00000000-0000-0000-0000-00007952987a";
        let solo_rel = format!("{xuid_scid}/SARC0001~solo/v1");
        let host_rel = format!("{xuid_scid}/SARC0015~host/v5");
        let lower_cfg_rel = format!("{xuid_scid}/settingsprofilesettings~111/v1");

        // 1. Craft a raw valid-BLAKE3 bundle attempting case-variant SettingsProfileSettings~ injection:
        //    must be rejected by verify_and_parse_bundle and apply_bundle_to_saves without touching local saves.
        let evil_rel = format!("{xuid_scid}/settingsprofilesettings~111/v99/0");
        let mut raw = Vec::new();
        raw.extend_from_slice(&BUNDLE_MAGIC);
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&(evil_rel.len() as u16).to_le_bytes());
        raw.extend_from_slice(evil_rel.as_bytes());
        let payload = b"overwritten-settings";
        raw.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        raw.extend_from_slice(payload);
        let digest = blake3::hash(&raw);
        raw.extend_from_slice(digest.as_bytes());
        assert!(verify_and_parse_bundle(&raw).is_err());

        let guest = root.join("guest").join("saves");
        fs::create_dir_all(guest.join(&solo_rel)).unwrap();
        fs::write(guest.join(&solo_rel).join("0"), b"solo-safe").unwrap();
        fs::create_dir_all(guest.join(&lower_cfg_rel)).unwrap();
        fs::write(guest.join(&lower_cfg_rel).join("0"), b"guest-lower-cfg").unwrap();
        assert!(apply_bundle_to_saves(&guest, &raw).is_err());
        assert_eq!(fs::read(guest.join(&solo_rel).join("0")).unwrap(), b"solo-safe");
        assert_eq!(fs::read(guest.join(&lower_cfg_rel).join("0")).unwrap(), b"guest-lower-cfg");

        // 2. Local lowercase `settingsprofilesettings~111` is preserved across sync & restore!
        let host = root.join("host").join("saves");
        fs::create_dir_all(host.join(&host_rel)).unwrap();
        fs::write(host.join(&host_rel).join("0"), b"coop-host").unwrap();
        let good_bundle = pack_saves_dir(&host).unwrap();
        apply_bundle_to_saves(&guest, &good_bundle.bytes).unwrap();
        assert_eq!(fs::read(guest.join(&lower_cfg_rel).join("0")).unwrap(), b"guest-lower-cfg");

        // 3. Injected `remove_marker` failure during restore rolls back cleanly and preserves backup + marker!
        fn fail_remove(_: &Path) -> io::Result<()> {
            Err(io::Error::other("injected marker removal failure"))
        }
        let hooks = SwapHooks { remove_marker: fail_remove, ..DEFAULT_SWAP_HOOKS };
        assert!(restore_solo_saves_with(&guest, &hooks, remove_dir_all_path).is_err());
        assert_eq!(fs::read(guest.join(&host_rel).join("0")).unwrap(), b"coop-host");
        assert!(has_solo_backup(&guest));
        assert!(read_sync_marker(&guest).is_some());

        // 4. Empty whitespace-only sync marker refuses restore without touching saves or backup.
        let marker = sync_marker_path(&guest);
        let saved_marker = fs::read(&marker).unwrap();
        fs::write(&marker, b"   \n").unwrap();
        assert!(restore_solo_saves(&guest).is_err());
        assert_eq!(fs::read(guest.join(&host_rel).join("0")).unwrap(), b"coop-host");
        assert!(has_solo_backup(&guest));
        fs::write(&marker, saved_marker).unwrap();

        // Clean restore succeeds and keeps lowercase profile settings.
        assert_eq!(restore_solo_saves(&guest).unwrap(), 1);
        assert_eq!(fs::read(guest.join(&solo_rel).join("0")).unwrap(), b"solo-safe");
        assert_eq!(fs::read(guest.join(&lower_cfg_rel).join("0")).unwrap(), b"guest-lower-cfg");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn invalid_save_root_paths_and_auxiliary_collisions_fail_closed_without_self_aliasing() {
        let root = temp_dir("invalid-root-paths");
        let xuid_scid = "0009000000000001/00000000-0000-0000-0000-00007952987a";
        let slot = format!("{xuid_scid}/SARC0001~solo/v1");
        let live = root.join("live_dir");
        fs::create_dir_all(live.join(&slot)).unwrap();
        fs::write(live.join(&slot).join("0"), b"precious-solo").unwrap();
        let bundle = pack_saves_dir(&live).unwrap();

        // 1. Degenerate paths (root, empty, ".", "..", trailing "/..", trailing "/.") MUST NEVER
        //    alias an existing path in `solo_backup_dir(p)` or falsely report `has_solo_backup(p) == true`!
        let parent_dotdot = live.join("sub").join("..");
        fs::create_dir_all(live.join("sub")).unwrap();
        for bad in [
            Path::new(""),
            Path::new("."),
            Path::new(".."),
            Path::new("/"),
            parent_dotdot.as_path(),
        ] {
            let bkp = solo_backup_dir(bad);
            assert!(
                !bkp.exists(),
                "solo_backup_dir({bad:?}) must never point at an existing path ({bkp:?})"
            );
            if !bad.as_os_str().is_empty() {
                assert_ne!(
                    bkp,
                    bad.to_path_buf(),
                    "solo_backup_dir({bad:?}) must never return the input path itself"
                );
            }
            assert!(validate_save_root_name(bad).is_err());
            assert!(
                !has_solo_backup(bad),
                "has_solo_backup({bad:?}) must never treat the input/parent directory as its own backup"
            );
            assert!(read_sync_marker(bad).is_none());
            assert!(inspect_legacy_siblings(bad).is_err());
            assert!(backup_solo_saves(bad).is_err());
            assert!(apply_bundle_to_saves(bad, &bundle.bytes).is_err());
            assert!(restore_solo_saves(bad).is_err());
        }
        // Trailing "/." must also be rejected as a non-canonical save root.
        let trailing_dot = PathBuf::from(format!("{}/.", live.display()));
        assert!(!has_solo_backup(&trailing_dot));
        assert!(apply_bundle_to_saves(&trailing_dot, &bundle.bytes).is_err());

        // 2. Auxiliary/reserved target names (`saves.manual-backup`, `profile.solo-backup`,
        //    `profile.sync-previous`, `profile.coop-synced.txt`) must fail closed without touching files.
        for reserved in [
            root.join("saves.manual-backup"),
            root.join("profile.solo-backup"),
            root.join("profile.sync-previous"),
            root.join("profile.sync-stage"),
            root.join("profile.coop-synced.txt"),
        ] {
            fs::create_dir_all(reserved.join(&slot)).unwrap();
            fs::write(reserved.join(&slot).join("0"), b"keep-reserved").unwrap();
            assert!(!has_solo_backup(&reserved));
            assert!(backup_solo_saves(&reserved).is_err());
            assert!(apply_bundle_to_saves(&reserved, &bundle.bytes).is_err());
            assert!(restore_solo_saves(&reserved).is_err());
            assert_eq!(fs::read(reserved.join(&slot).join("0")).unwrap(), b"keep-reserved");
        }

        // 3. Unix-specific: non-UTF-8 basename MUST NOT alias itself in solo_backup_dir/has_solo_backup,
        //    and case-distinct sibling `SAVES` / `PROFILE` alongside legacy `saves.*` must be detected!
        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;

            let bad_name = OsString::from_vec(b"saves_\xff".to_vec());
            let non_utf8_dir = root.join(&bad_name);
            fs::create_dir_all(non_utf8_dir.join(&slot)).unwrap();
            fs::write(non_utf8_dir.join(&slot).join("0"), b"non-utf8-solo").unwrap();
            assert_ne!(
                solo_backup_dir(&non_utf8_dir),
                non_utf8_dir,
                "non-UTF-8 basename must never alias itself in solo_backup_dir"
            );
            assert!(
                !has_solo_backup(&non_utf8_dir),
                "non-UTF-8 save dir must never report itself as its own solo backup"
            );
            assert!(inspect_legacy_siblings(&non_utf8_dir).is_err());
            assert!(backup_solo_saves(&non_utf8_dir).is_err());
            assert!(apply_bundle_to_saves(&non_utf8_dir, &bundle.bytes).is_err());
            assert!(restore_solo_saves(&non_utf8_dir).is_err());
            assert_eq!(fs::read(non_utf8_dir.join(&slot).join("0")).unwrap(), b"non-utf8-solo");

            // Case-sensitive Unix: `SAVES` alongside legacy `saves.solo-backup` + `saves.coop-synced.txt`
            // and `profile` + `PROFILE` alongside legacy `saves.*` must both detect legacy properly!
            let case_parent = root.join("case_unix");
            let upper_saves = case_parent.join("SAVES");
            fs::create_dir_all(upper_saves.join(&slot)).unwrap();
            fs::write(upper_saves.join(&slot).join("0"), b"upper-saves").unwrap();
            fs::create_dir_all(case_parent.join(SOLO_BACKUP_DIR_NAME).join(&slot)).unwrap();
            fs::write(case_parent.join(SOLO_BACKUP_DIR_NAME).join(&slot).join("0"), b"leg-bkp").unwrap();
            fs::write(case_parent.join(SYNC_MARKER_FILE_NAME), b"leg-mrk\n").unwrap();
            assert!(
                matches!(
                    inspect_legacy_siblings(&upper_saves).unwrap(),
                    LegacySaveSiblings::UnambiguousActive { .. }
                ),
                "on case-sensitive Unix, SAVES must detect legacy saves.* instead of ignoring it"
            );

            let dup_case_parent = root.join("case_ambig_unix");
            let p_lo = dup_case_parent.join("profile");
            let p_hi = dup_case_parent.join("PROFILE");
            fs::create_dir_all(p_lo.join(&slot)).unwrap();
            fs::write(p_lo.join(&slot).join("0"), b"lo").unwrap();
            fs::create_dir_all(p_hi.join(&slot)).unwrap();
            fs::write(p_hi.join(&slot).join("0"), b"hi").unwrap();
            fs::create_dir_all(dup_case_parent.join(SOLO_BACKUP_DIR_NAME).join(&slot)).unwrap();
            fs::write(dup_case_parent.join(SOLO_BACKUP_DIR_NAME).join(&slot).join("0"), b"bkp").unwrap();
            fs::write(dup_case_parent.join(SYNC_MARKER_FILE_NAME), b"mrk\n").unwrap();
            assert!(
                matches!(
                    inspect_legacy_siblings(&p_lo).unwrap(),
                    LegacySaveSiblings::AmbiguousOrRecovery { .. }
                ),
                "on case-sensitive Unix, distinct sibling PROFILE must make legacy saves.* ambiguous for profile"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn interrupted_and_corrupted_tcp_transfers_never_mutate_guest_or_server_state() {
        let root = temp_dir("tcp_interrupted");
        let host = root.join("host_saves");
        let guest = root.join("guest_saves");
        let slot = Path::new("00000001").join("SCID0001").join("SARC0001").join("v2");
        let in_progress = Path::new("00000001").join("SCID0001").join("SARC0001").join("v3.new");
        let guest_slot = Path::new("00000002").join("SCID0001").join("Player~SOLO").join("v1");
        let guest_cfg = Path::new("00000002").join("SCID0001").join("SettingsProfileSettings~GUEST").join("v1");

        fs::create_dir_all(host.join(&slot)).unwrap();
        fs::write(host.join(&slot).join("0"), b"HOST-COMMITTED-V2-PAYLOAD-BYTES").unwrap();
        // Simulated mid-write XGameSave staging directory must be skipped by `pack_saves_dir`.
        fs::create_dir_all(host.join(&in_progress)).unwrap();
        fs::write(host.join(&in_progress).join("0"), b"PARTIAL-UNCOMMITTED-V3").unwrap();

        fs::create_dir_all(guest.join(&guest_slot)).unwrap();
        fs::write(guest.join(&guest_slot).join("0"), b"GUEST-ORIGINAL-SOLO").unwrap();
        fs::create_dir_all(guest.join(&guest_cfg)).unwrap();
        fs::write(guest.join(&guest_cfg).join("0"), b"GUEST-SETTINGS").unwrap();

        let bundle = pack_saves_dir(&host).unwrap();
        let parsed = verify_and_parse_bundle(&bundle.bytes).unwrap();
        assert_eq!(parsed.entries.len(), 1);
        assert!(parsed.entries[0].rel_path.contains("/v2/0"));

        let secret = format!("ephemeral-proto-{}", std::process::id());

        // 1. Truncated download mid-payload -> UnexpectedEof; Guest disk untouched.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let bytes = bundle.bytes.clone();
            let srv = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let nonce = fresh_nonce(101);
                stream.write_all(&WIRE_HELLO).unwrap();
                stream.write_all(&nonce).unwrap();
                let mut req = [0u8; 33];
                stream.read_exact(&mut req).unwrap();
                stream.write_all(&[RESP_OK]).unwrap();
                stream.write_all(&(bytes.len() as u32).to_le_bytes()).unwrap();
                stream.write_all(&bytes[..bytes.len() / 2]).unwrap();
                stream.flush().unwrap();
            });
            let err = download_remote_save(addr, &secret, Duration::from_secs(2)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
            srv.join().unwrap();
            assert_eq!(fs::read(guest.join(&guest_slot).join("0")).unwrap(), b"GUEST-ORIGINAL-SOLO");
            assert_eq!(fs::read(guest.join(&guest_cfg).join("0")).unwrap(), b"GUEST-SETTINGS");
            assert!(!has_solo_backup(&guest));
            assert!(read_sync_marker(&guest).is_none());
        }

        // 2. Corrupted download (1-bit flip) -> InvalidData (BLAKE3 mismatch); Guest disk untouched.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut corrupted = bundle.bytes.clone();
            let flip_idx = corrupted.len() / 2;
            corrupted[flip_idx] ^= 0x01;
            let srv = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let nonce = fresh_nonce(102);
                stream.write_all(&WIRE_HELLO).unwrap();
                stream.write_all(&nonce).unwrap();
                let mut req = [0u8; 33];
                stream.read_exact(&mut req).unwrap();
                stream.write_all(&[RESP_OK]).unwrap();
                stream.write_all(&(corrupted.len() as u32).to_le_bytes()).unwrap();
                stream.write_all(&corrupted).unwrap();
                stream.flush().unwrap();
            });
            let err = download_remote_save(addr, &secret, Duration::from_secs(2)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            srv.join().unwrap();
            assert_eq!(fs::read(guest.join(&guest_slot).join("0")).unwrap(), b"GUEST-ORIGINAL-SOLO");
            assert!(!has_solo_backup(&guest));
            assert!(read_sync_marker(&guest).is_none());
        }

        // 3. Interrupted upload (truncated) and corrupted upload (bad BLAKE3) must NOT replace
        //    an already stored valid Host bundle on `serve_save_sync_conn`.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stored = Arc::new(Mutex::new(Some(bundle.clone())));
            let stored_srv = Arc::clone(&stored);
            let srv_secret = secret.clone();
            let srv = thread::spawn(move || {
                let mut results = Vec::new();
                for seq in 1..=2u64 {
                    let (stream, _) = listener.accept().unwrap();
                    let g = Arc::clone(&stored_srv);
                    let p = Arc::clone(&stored_srv);
                    let res = serve_save_sync_conn(
                        stream,
                        &srv_secret,
                        seq,
                        move || g.lock().unwrap().clone(),
                        move |b| {
                            *p.lock().unwrap() = Some(b);
                            Ok(())
                        },
                    );
                    results.push(res.unwrap_err().kind());
                }
                results
            });

            // 3a: truncated OP_UPLOAD
            {
                let mut stream = connect_and_auth(addr, &secret, OP_UPLOAD, Duration::from_secs(2)).unwrap();
                stream.write_all(&(bundle.bytes.len() as u32).to_le_bytes()).unwrap();
                stream.write_all(&bundle.bytes[..bundle.bytes.len() / 2]).unwrap();
                stream.flush().unwrap();
            }
            // 3b: corrupted OP_UPLOAD (1-bit flip)
            {
                let mut bad = bundle.bytes.clone();
                bad[16] ^= 0x80;
                let mut stream = connect_and_auth(addr, &secret, OP_UPLOAD, Duration::from_secs(2)).unwrap();
                stream.write_all(&(bad.len() as u32).to_le_bytes()).unwrap();
                stream.write_all(&bad).unwrap();
                stream.flush().unwrap();
            }

            let err_kinds = srv.join().unwrap();
            assert_eq!(err_kinds, vec![io::ErrorKind::UnexpectedEof, io::ErrorKind::InvalidData]);
            let current = stored.lock().unwrap().clone().unwrap();
            assert_eq!(current.digest_hex, bundle.digest_hex);
            assert_eq!(current.bytes, bundle.bytes);
        }

        let _ = fs::remove_dir_all(&root);
    }
}
