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
pub const SYNC_MARKER_FILE_NAME: &str = "saves.coop-synced.txt";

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

fn is_profile_settings_segment(seg: &str) -> bool {
    seg.starts_with(PROFILE_SETTINGS_PREFIX)
}

fn is_temp_segment(seg: &str) -> bool {
    seg.ends_with(".new") || seg.ends_with(".tmp") || seg.ends_with(".del")
}

/// Parses a committed XGameSave version directory name (`v<N>` -> `Some(N)`).
fn parse_version_dir(name: &str) -> Option<u64> {
    let rest = name.strip_prefix('v')?;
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
    let Ok(rd) = fs::read_dir(dir) else {
        return Ok(());
    };
    // Check whether `dir` is an XGameSave container holding `v<N>` subdirectories;
    // if so, descend ONLY into the highest committed `v<N>` folder.
    let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        if is_temp_segment(&name) || is_profile_settings_segment(&name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            subdirs.push((name, path));
        } else if ft.is_file() {
            files.push((name, path));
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

    let highest_ver = subdirs
        .iter()
        .filter_map(|(name, _)| parse_version_dir(name))
        .max();

    if let Some(max_v) = highest_ver {
        let target_name = format!("v{max_v}");
        for (name, sub_path) in subdirs {
            if name == target_name {
                collect_files_recursive(base, &sub_path, out, total)?;
            }
        }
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

pub fn solo_backup_dir(saves_dir: &Path) -> PathBuf {
    saves_dir.with_file_name(SOLO_BACKUP_DIR_NAME)
}

pub fn sync_marker_path(saves_dir: &Path) -> PathBuf {
    saves_dir.with_file_name(SYNC_MARKER_FILE_NAME)
}

pub fn has_solo_backup(saves_dir: &Path) -> bool {
    let dir = solo_backup_dir(saves_dir);
    dir.is_dir() && fs::read_dir(&dir).ok().is_some_and(|mut rd| rd.next().is_some())
}

pub fn read_sync_marker(saves_dir: &Path) -> Option<String> {
    fs::read_to_string(sync_marker_path(saves_dir))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn copy_gameplay_tree(src: &Path, dst: &Path) -> io::Result<usize> {
    let mut files_copied = 0usize;
    let Ok(rd) = fs::read_dir(src) else {
        return Ok(0);
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_temp_segment(name) || is_profile_settings_segment(name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        let target = dst.join(name);
        if ft.is_dir() {
            fs::create_dir_all(&target)?;
            files_copied += copy_gameplay_tree(&path, &target)?;
        } else if ft.is_file() {
            if let Some(p) = target.parent() {
                fs::create_dir_all(p)?;
            }
            fs::copy(&path, &target)?;
            files_copied += 1;
        }
    }
    Ok(files_copied)
}

/// Removes gameplay save containers inside `saves_dir` while preserving any
/// `SettingsProfileSettings~*` directories intact.
fn clear_gameplay_containers(dir: &Path) -> io::Result<bool> {
    if !dir.is_dir() {
        return Ok(false);
    }
    let mut kept_any = false;
    for entry in fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_profile_settings_segment(name) {
            kept_any = true;
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            if clear_gameplay_containers(&path)? {
                kept_any = true;
            } else {
                let _ = fs::remove_dir_all(&path);
            }
        } else if ft.is_file() {
            fs::remove_file(&path)?;
        }
    }
    Ok(kept_any)
}

/// Backs up the local singleplayer `saves_dir` into `saves.solo-backup` if no
/// solo backup exists yet. Never overwrites an existing solo backup.
pub fn backup_solo_saves(saves_dir: &Path) -> io::Result<BackupOutcome> {
    let backup_dir = solo_backup_dir(saves_dir);
    if has_solo_backup(saves_dir) {
        return Ok(BackupOutcome::PreservedExisting(backup_dir));
    }
    if !saves_dir.is_dir() {
        return Ok(BackupOutcome::NoLocalSave);
    }
    let staging = saves_dir.with_file_name("saves.solo-backup.tmp");
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;
    let copied = copy_gameplay_tree(saves_dir, &staging)?;
    if copied == 0 {
        let _ = fs::remove_dir_all(&staging);
        return Ok(BackupOutcome::NoLocalSave);
    }
    let _ = fs::remove_dir_all(&backup_dir);
    fs::rename(&staging, &backup_dir)?;
    Ok(BackupOutcome::Created(backup_dir))
}

/// Verifies `bundle_bytes`, ensures local solo saves are backed up once, and
/// installs the Host gameplay save containers while preserving `SettingsProfileSettings~*`.
pub fn apply_bundle_to_saves(saves_dir: &Path, bundle_bytes: &[u8]) -> io::Result<ApplyOutcome> {
    let parsed = verify_and_parse_bundle(bundle_bytes)?;
    let backup = backup_solo_saves(saves_dir)?;

    fs::create_dir_all(saves_dir)?;
    clear_gameplay_containers(saves_dir)?;

    for entry in &parsed.entries {
        let mut target = saves_dir.to_path_buf();
        for seg in entry.rel_path.split('/') {
            target.push(seg);
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, &entry.data)?;
    }

    let _ = fs::write(
        sync_marker_path(saves_dir),
        format!("{} ({} files, {} bytes)\n", &parsed.digest_hex[..12], parsed.entries.len(), parsed.payload_bytes),
    );

    Ok(ApplyOutcome {
        digest_hex: parsed.digest_hex,
        files_written: parsed.entries.len(),
        payload_bytes: parsed.payload_bytes,
        backup,
    })
}

/// Restores `saves.solo-backup` back into `saves_dir` (preserving `SettingsProfileSettings~*`)
/// and removes the backup + sync marker so future solo progress will be backed up fresh.
pub fn restore_solo_saves(saves_dir: &Path) -> io::Result<usize> {
    let backup_dir = solo_backup_dir(saves_dir);
    if !has_solo_backup(saves_dir) {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no solo save backup found"));
    }
    fs::create_dir_all(saves_dir)?;
    clear_gameplay_containers(saves_dir)?;
    let restored = copy_gameplay_tree(&backup_dir, saves_dir)?;
    if restored == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "solo save backup contained no gameplay files"));
    }
    let _ = fs::remove_file(sync_marker_path(saves_dir));
    let _ = fs::remove_dir_all(&backup_dir);
    Ok(restored)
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
}
