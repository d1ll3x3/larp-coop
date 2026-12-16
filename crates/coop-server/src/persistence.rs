//! Atomic, integrity-verified session metadata persistence for `coop-server`.
//!
//! Uses workspace `blake3` (same cryptographic primitive already used by the
//! co-op wire protocol and launcher) for tamper/corruption detection:
//! - Canonical key=value state format (`format_version=1`) sealed with a
//!   `blake3=<64-hex>` digest verified with constant-time `blake3::Hash` equality.
//! - Atomic write-temp-fsync-rename (plus parent directory sync on Unix) so a
//!   crash or power loss never leaves a half-written state file.
//! - Automatic `.bak` rotation of the last known-good state and fail-closed
//!   fallback if the primary file is corrupt, truncated, or missing.
//! - Explicit size (`64 KiB`) and entry (`256` best-time records) limits.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const FORMAT_VERSION: u32 = 1;
/// Hard byte ceiling for persisted server metadata files (checked before full allocation).
pub const MAX_STATE_FILE_BYTES: usize = 64 * 1024;
/// Hard ceiling on persisted activity best-time entries.
pub const MAX_BEST_TIMES: usize = 256;

/// Persisted server session metadata (non-invasive world defaults & activity records).
///
/// Explicitly does NOT persist player saves, inventories, live coordinates,
/// ephemeral world population, or active mid-flight mission/wanted state.
#[derive(Debug, Clone, PartialEq)]
pub struct PersistedSessionState {
    pub clock_hour: u8,
    pub clock_min: u8,
    pub clock_scale: f64,
    pub weather: String,
    pub friendly_fire: bool,
    pub story_session_id: u32,
    pub story_last_outcome: u8,
    pub story_last_mission_seq: u32,
    pub story_last_attempt_seq: u32,
    pub best_times_ms: BTreeMap<String, u64>,
}

impl Default for PersistedSessionState {
    fn default() -> PersistedSessionState {
        PersistedSessionState {
            clock_hour: 12,
            clock_min: 0,
            clock_scale: 1.0,
            weather: "CLEAR".to_owned(),
            friendly_fire: true,
            story_session_id: 1,
            story_last_outcome: 0,
            story_last_mission_seq: 0,
            story_last_attempt_seq: 0,
            best_times_ms: BTreeMap::new(),
        }
    }
}

/// Computes the canonical lowercase 64-hex BLAKE3 digest over `data`.
pub fn blake3_hex(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

fn sanitize_token(raw: &str, fallback: &str, max_len: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(max_len)
        .collect();
    if cleaned.is_empty() {
        fallback.to_owned()
    } else {
        cleaned
    }
}

fn encode_signed(state: &PersistedSessionState) -> String {
    let weather = sanitize_token(&state.weather, "CLEAR", 32);
    let scale = if state.clock_scale.is_finite() {
        state.clock_scale.clamp(0.0, 120.0)
    } else {
        1.0
    };
    let mut body = String::new();
    use std::fmt::Write as _;
    let _ = writeln!(body, "format_version={FORMAT_VERSION}");
    let _ = writeln!(body, "clock_hour={}", state.clock_hour % 24);
    let _ = writeln!(body, "clock_min={}", state.clock_min % 60);
    let _ = writeln!(body, "clock_scale={scale:.4}");
    let _ = writeln!(body, "weather={weather}");
    let _ = writeln!(body, "friendly_fire={}", u8::from(state.friendly_fire));
    let _ = writeln!(body, "story_session_id={}", state.story_session_id.max(1));
    let _ = writeln!(body, "story_last_outcome={}", state.story_last_outcome);
    let _ = writeln!(body, "story_last_mission_seq={}", state.story_last_mission_seq);
    let _ = writeln!(body, "story_last_attempt_seq={}", state.story_last_attempt_seq);
    for (id, ms) in state.best_times_ms.iter().take(MAX_BEST_TIMES) {
        let key = sanitize_token(id, "", 48);
        if !key.is_empty() {
            let _ = writeln!(body, "best_time.{key}={ms}");
        }
    }
    let digest = blake3_hex(body.as_bytes());
    let _ = writeln!(body, "blake3={digest}");
    body
}

fn decode_verified(text: &str) -> io::Result<PersistedSessionState> {
    if text.len() > MAX_STATE_FILE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "state file exceeds size limit"));
    }
    let mut body = String::new();
    let mut found_digest: Option<&str> = None;
    let mut state = PersistedSessionState::default();
    let mut version_seen = false;

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(hex) = line.strip_prefix("blake3=") {
            if found_digest.is_some() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "duplicate blake3 line"));
            }
            found_digest = Some(hex);
            continue;
        }
        if found_digest.is_some() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "trailing data after blake3"));
        }
        body.push_str(line);
        body.push('\n');

        let Some((k, v)) = line.split_once('=') else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "malformed key=value line"));
        };
        match k {
            "format_version" => {
                let ver: u32 = v
                    .parse()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid format_version"))?;
                if ver != FORMAT_VERSION {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported format_version"));
                }
                version_seen = true;
            }
            "clock_hour" => {
                let h: u8 = v
                    .parse()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid clock_hour"))?;
                if h >= 24 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "clock_hour out of range"));
                }
                state.clock_hour = h;
            }
            "clock_min" => {
                let m: u8 = v
                    .parse()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid clock_min"))?;
                if m >= 60 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "clock_min out of range"));
                }
                state.clock_min = m;
            }
            "clock_scale" => {
                let s: f64 = v
                    .parse()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid clock_scale"))?;
                if !s.is_finite() || !(0.0..=120.0).contains(&s) {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "clock_scale out of range"));
                }
                state.clock_scale = s;
            }
            "weather" => {
                let clean = sanitize_token(v, "", 32);
                if clean.is_empty() {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid weather token"));
                }
                state.weather = clean;
            }
            "friendly_fire" => {
                state.friendly_fire = match v {
                    "0" => false,
                    "1" => true,
                    _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid friendly_fire")),
                };
            }
            "story_session_id" => {
                state.story_session_id = v
                    .parse::<u32>()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid story_session_id"))?
                    .max(1);
            }
            "story_last_outcome" => {
                state.story_last_outcome = v
                    .parse()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid story_last_outcome"))?;
            }
            "story_last_mission_seq" => {
                state.story_last_mission_seq = v
                    .parse()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid story_last_mission_seq"))?;
            }
            "story_last_attempt_seq" => {
                state.story_last_attempt_seq = v
                    .parse()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid story_last_attempt_seq"))?;
            }
            _ if k.starts_with("best_time.") => {
                if state.best_times_ms.len() >= MAX_BEST_TIMES {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "best_time entry count exceeds limit"));
                }
                let id = sanitize_token(&k["best_time.".len()..], "", 48);
                if id.is_empty() {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid best_time key"));
                }
                let ms: u64 = v
                    .parse()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid best_time value"))?;
                state.best_times_ms.insert(id, ms);
            }
            _ => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown state key"));
            }
        }
    }

    if !version_seen {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "missing format_version"));
    }
    let Some(expected_hex) = found_digest else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "missing blake3 digest"));
    };
    if expected_hex.len() != 64 || !expected_hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "malformed blake3 digest"));
    }
    let expected = blake3::Hash::from_hex(expected_hex)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "malformed blake3 digest"))?;
    let actual = blake3::hash(body.as_bytes());
    if actual != expected {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "blake3 integrity mismatch"));
    }
    Ok(state)
}

fn validate_state_path(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() || path.file_name().is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "state path must name a file"));
    }
    if path.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "state path points to a directory"));
    }
    Ok(())
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn read_bounded_string(path: &Path) -> io::Result<String> {
    let file = File::open(path)?;
    let mut buf = Vec::new();
    file.take((MAX_STATE_FILE_BYTES + 1) as u64).read_to_end(&mut buf)?;
    if buf.len() > MAX_STATE_FILE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "state file exceeds size limit"));
    }
    String::from_utf8(buf).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "state file is not valid UTF-8"))
}

fn write_atomic_bytes(target: &Path, bytes: &[u8]) -> io::Result<()> {
    validate_state_path(target)?;
    if bytes.len() > MAX_STATE_FILE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "state payload exceeds size limit"));
    }
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let tmp = sibling_with_suffix(target, ".tmp");
    let write_res = (|| -> io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    #[cfg(unix)]
    {
        let sync_dir = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let Ok(dir) = File::open(sync_dir) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Atomically persists `state` with BLAKE3 integrity verification, preserving the
/// previous verified state as `<path>.bak` before replacing the primary file.
pub fn save_atomic(path: &Path, state: &PersistedSessionState) -> io::Result<()> {
    validate_state_path(path)?;
    if let Ok(existing) = read_bounded_string(path)
        && decode_verified(&existing).is_ok()
    {
        let bak = sibling_with_suffix(path, ".bak");
        write_atomic_bytes(&bak, existing.as_bytes())?;
    }
    let payload = encode_signed(state);
    write_atomic_bytes(path, payload.as_bytes())
}

/// Loads and BLAKE3-verifies session state from `path`, automatically falling back
/// to `<path>.bak` if the primary file is missing or corrupt.
///
/// Returns `Ok(Some((state, from_backup)))`, `Ok(None)` if neither file exists,
/// or `Err` if all present files fail integrity verification.
pub fn load_verified(path: &Path) -> io::Result<Option<(PersistedSessionState, bool)>> {
    validate_state_path(path)?;
    let bak = sibling_with_suffix(path, ".bak");
    let primary_err = match read_bounded_string(path) {
        Ok(text) => match decode_verified(&text) {
            Ok(state) => return Ok(Some((state, false))),
            Err(e) => Some(e),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => Some(e),
    };
    match read_bounded_string(&bak) {
        Ok(text) => {
            let state = decode_verified(&text)?;
            Ok(Some((state, true)))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => match primary_err {
            Some(err) => Err(err),
            None => Ok(None),
        },
        Err(e) => Err(primary_err.unwrap_or(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blake3_hex_matches_official_reference_vectors() {
        assert_eq!(
            blake3_hex(b""),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(
            blake3_hex(b"abc"),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
        let repeated = vec![b'x'; 4096];
        assert_eq!(blake3_hex(&repeated), blake3::hash(&repeated).to_hex().as_str());
    }

    #[test]
    fn atomic_save_rotates_backup_recovers_from_corruption_and_fails_closed_on_double_tamper() {
        let dir = std::env::temp_dir().join(format!("coop-beta4-persist-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.state");
        let bak = sibling_with_suffix(&path, ".bak");
        let tmp = sibling_with_suffix(&path, ".tmp");

        assert_eq!(load_verified(&path).unwrap(), None);

        let mut s1 = PersistedSessionState {
            clock_hour: 18,
            clock_min: 30,
            clock_scale: 1.5,
            weather: "RAIN".into(),
            friendly_fire: false,
            story_session_id: 7,
            story_last_outcome: 1,
            story_last_mission_seq: 3,
            story_last_attempt_seq: 2,
            best_times_ms: BTreeMap::new(),
        };
        s1.best_times_ms.insert("convoy_pier".into(), 42_500);
        save_atomic(&path, &s1).unwrap();
        assert!(!tmp.exists(), "temporary file must be atomically renamed away");
        let raw_text = fs::read_to_string(&path).unwrap();
        assert!(raw_text.contains("blake3="), "payload must carry blake3 digest");
        assert!(!raw_text.contains("sha256="), "legacy hand-rolled sha256 tag must not appear");
        assert_eq!(load_verified(&path).unwrap(), Some((s1.clone(), false)));

        // Second save rotates verified s1 into `.bak`.
        let mut s2 = s1.clone();
        s2.clock_hour = 22;
        s2.best_times_ms.insert("wanted_escape_3s".into(), 19_200);
        save_atomic(&path, &s2).unwrap();
        assert!(bak.exists(), "second save must keep verified backup");
        assert!(!tmp.exists(), "temporary file must not linger after rotation");
        assert_eq!(load_verified(&path).unwrap(), Some((s2.clone(), false)));

        // Tamper primary file -> automatic verified recovery from `.bak` (s1).
        fs::write(&path, "format_version=1\nclock_hour=9\nblake3=deadbeef\n").unwrap();
        assert_eq!(load_verified(&path).unwrap(), Some((s1.clone(), true)));

        // Truncate primary file mid-write -> still recovers cleanly from `.bak` (s1).
        fs::write(&path, "format_version=1\nclock_hour=").unwrap();
        assert_eq!(load_verified(&path).unwrap(), Some((s1.clone(), true)));

        // Saving while primary is corrupt must NOT overwrite the valid `.bak` with corrupt bytes.
        let mut s3 = s2.clone();
        s3.clock_hour = 6;
        save_atomic(&path, &s3).unwrap();
        assert_eq!(load_verified(&path).unwrap(), Some((s3, false)));
        let bak_text = fs::read_to_string(&bak).unwrap();
        assert_eq!(decode_verified(&bak_text).unwrap(), s1);

        // Corrupt both primary and `.bak` -> fail closed!
        fs::write(&path, "corrupt primary").unwrap();
        fs::write(&bak, "truncated garbage").unwrap();
        assert!(load_verified(&path).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_oversized_files_excess_entries_and_invalid_paths() {
        assert!(save_atomic(Path::new(""), &PersistedSessionState::default()).is_err());
        assert!(save_atomic(Path::new("/"), &PersistedSessionState::default()).is_err());
        let dir = std::env::temp_dir().join(format!("coop-beta4-persist-limits-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(save_atomic(&dir, &PersistedSessionState::default()).is_err());

        // Oversized file (> 64 KiB) rejected before parsing.
        let big = dir.join("oversized.state");
        fs::write(&big, vec![b'a'; MAX_STATE_FILE_BYTES + 128]).unwrap();
        assert!(load_verified(&big).is_err());

        // Oversized best_times map is bounded cleanly on save and rejected on manual overflow.
        let mut state = PersistedSessionState::default();
        for i in 0..(MAX_BEST_TIMES + 20) {
            state.best_times_ms.insert(format!("act_{i:03}"), 1_000 + i as u64);
        }
        let capped = dir.join("capped.state");
        save_atomic(&capped, &state).unwrap();
        let (loaded, from_bak) = load_verified(&capped).unwrap().unwrap();
        assert!(!from_bak);
        assert_eq!(loaded.best_times_ms.len(), MAX_BEST_TIMES);

        let _ = fs::remove_dir_all(&dir);
    }
}
