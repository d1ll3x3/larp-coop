//! Real loopback end-to-end campaign save-sync tests against the compiled
//! `coop-server` binary (`save_srv` TCP listener) using isolated synthetic
//! temporary save trees and ephemeral test secrets.
//!
//! These tests validate the real wire, authentication, live `--save-dir` refresh,
//! dedicated `OP_UPLOAD` flow, Guest solo backup/restore, profile settings
//! preservation, idempotent re-sync, connection/auth failures, and interrupted
//! transfer / interrupted swap fail-closed guarantees. They do NOT launch the
//! game or verify engine mission/story semantics.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use coop_proto::save_sync::{
    BackupOutcome, apply_bundle_to_saves, download_remote_save, has_solo_backup, pack_saves_dir,
    query_remote_save, read_sync_marker, restore_solo_saves, solo_backup_dir, sync_previous_dir, sync_stage_dir,
    upload_remote_save, verify_and_parse_bundle,
};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempTree {
    root: PathBuf,
}

impl TempTree {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "larp-coop-srv-savesync-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create isolated temp dir");
        Self { root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct ServerGuard {
    child: Child,
    addr: SocketAddr,
}

impl ServerGuard {
    fn spawn(secret: &str, save_dir: Option<&Path>) -> Self {
        let mut last_err = String::new();
        for _ in 0..5 {
            let port = pick_free_loopback_port();
            let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_coop-server"));
            cmd.args([
                "--bind",
                &addr.to_string(),
                "--secret",
                secret,
                "--max-players",
                "2",
                "--duration",
                "120",
            ]);
            if let Some(dir) = save_dir {
                cmd.arg("--save-dir").arg(dir);
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());

            let mut child = cmd.spawn().expect("spawn real coop-server binary");
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut ready = false;
            while Instant::now() < deadline {
                if let Some(status) = child.try_wait().expect("poll coop-server") {
                    let mut stderr = String::new();
                    if let Some(mut pipe) = child.stderr.take() {
                        let _ = pipe.read_to_string(&mut stderr);
                    }
                    last_err = format!("coop-server exited early ({status}): {stderr}");
                    break;
                }
                if query_remote_save(addr, secret, Duration::from_millis(250)).is_ok() {
                    ready = true;
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
            if ready {
                return Self { child, addr };
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        panic!("coop-server save-sync TCP listener did not become ready: {last_err}");
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Finds a loopback port free on both UDP and TCP (`coop-server` binds both on the same `ip:port`).
fn pick_free_loopback_port() -> u16 {
    for _ in 0..32 {
        let tcp = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral TCP");
        let port = tcp.local_addr().unwrap().port();
        if UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], port))).is_ok() {
            return port;
        }
    }
    panic!("could not reserve a free TCP+UDP loopback port");
}

fn ephemeral_secret(tag: &str) -> String {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("qa-ephemeral-{tag}-{}-{id}", std::process::id())
}

fn write_file(base: &Path, rel: &str, bytes: &[u8]) {
    let full = base.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(full, bytes).expect("write fixture file");
}

fn snapshot_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("dir entry").path())
            .collect();
        entries.sort();
        for path in entries {
            let meta = fs::symlink_metadata(&path).expect("symlink_metadata");
            if meta.file_type().is_dir() {
                walk(base, &path, out);
            } else if meta.file_type().is_file() {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.insert(rel, fs::read(&path).expect("read file"));
            }
        }
    }
    let mut out = BTreeMap::new();
    if root.is_dir() {
        walk(root, root, &mut out);
    }
    out
}

fn build_synthetic_host_saves(host_saves: &Path) {
    // Committed session 1 containers + stale v1 + uncommitted v3.new + Host settings (must be excluded).
    write_file(host_saves, "0000000000000001/SCID0001/Player~HOST/v1/0", b"HOST-PLAYER-SESSION-1");
    write_file(host_saves, "0000000000000001/SCID0001/SARC0001/v1/0", b"HOST-SLOT1-STALE-V1");
    write_file(host_saves, "0000000000000001/SCID0001/SARC0001/v2/0", b"HOST-SLOT1-SESSION-1-V2");
    write_file(host_saves, "0000000000000001/SCID0001/SARC0001/v3.new/0", b"HOST-IN-PROGRESS-V3");
    write_file(
        host_saves,
        "0000000000000001/SCID0001/SettingsProfileSettings~HOST/v1/0",
        b"HOST-GRAPHICS-PRIVATE",
    );
}

fn build_synthetic_guest_saves(guest_saves: &Path) {
    // Guest original solo campaign + both canonical and mixed-case profile settings containers.
    write_file(guest_saves, "0000000000000002/SCID0001/Player~GUEST/v4/0", b"GUEST-ORIGINAL-PLAYER-V4");
    write_file(guest_saves, "0000000000000002/SCID0001/SARC_SOLO/v1/0", b"GUEST-ORIGINAL-SOLO-SLOT");
    write_file(
        guest_saves,
        "0000000000000002/SCID0001/SettingsProfileSettings~GUEST/v2/0",
        b"GUEST-DISPLAY-AUDIO-SETTINGS",
    );
    write_file(
        guest_saves,
        "0000000000000002/SCID0001/settingsprofilesettings~Alt/v1/0",
        b"GUEST-MIXED-CASE-INPUT-SETTINGS",
    );
}

/// Relays a single authenticated `OP_UPLOAD` from `upload_remote_save` to the real
/// `coop-server` binary, injecting either a mid-payload TCP truncation or a 1-byte
/// payload corruption after the 33-byte BLAKE3 auth header passes cleanly.
fn spawn_faulty_upload_relay(real_server: SocketAddr, corrupt_instead_of_truncate: bool) -> (SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind relay");
    let proxy_addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut client, _) = listener.accept().expect("relay accept client");
        let mut upstream = TcpStream::connect_timeout(&real_server, Duration::from_secs(2)).expect("relay connect server");
        let _ = client.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = upstream.set_read_timeout(Some(Duration::from_secs(3)));

        // Forward server greeting (`CSAV\x01` + 32-byte nonce) unchanged.
        let mut hello = [0u8; 37];
        upstream.read_exact(&mut hello).expect("relay read hello");
        client.write_all(&hello).expect("relay send hello");
        client.flush().unwrap();

        // Forward authenticated client request header (`op` + 32-byte BLAKE3 token) + 4-byte length unchanged.
        let mut hdr = [0u8; 37];
        client.read_exact(&mut hdr).expect("relay read auth+len");
        let payload_len = u32::from_le_bytes([hdr[33], hdr[34], hdr[35], hdr[36]]) as usize;
        let mut payload = vec![0u8; payload_len];
        client.read_exact(&mut payload).expect("relay read upload payload");

        upstream.write_all(&hdr).expect("relay send auth+len");
        if corrupt_instead_of_truncate {
            let mid = payload.len() / 2;
            payload[mid] ^= 0xFF;
            upstream.write_all(&payload).expect("relay send corrupted payload");
            upstream.flush().unwrap();
            let mut resp = [0u8; 1];
            if upstream.read_exact(&mut resp).is_ok() {
                let _ = client.write_all(&resp);
            }
        } else {
            let half = (payload.len() / 2).max(1);
            upstream.write_all(&payload[..half]).expect("relay send truncated payload");
            upstream.flush().unwrap();
        }
    });
    (proxy_addr, handle)
}

#[test]
fn real_server_two_sessions_exit_host_advance_resume_and_idempotent_resync() {
    let tree = TempTree::new("two_sessions");
    let host_saves = tree.path().join("host_larp/data/7952987A/saves");
    let guest_saves = tree.path().join("guest_larp/data/7952987A/saves");
    build_synthetic_host_saves(&host_saves);
    build_synthetic_guest_saves(&guest_saves);

    let guest_original_snapshot = snapshot_tree(&guest_saves);
    let secret = ephemeral_secret("two-sess");
    let server = ServerGuard::spawn(&secret, Some(&host_saves));

    // Session 1: query & download from live `coop-server --save-dir`.
    let expected_s1 = pack_saves_dir(&host_saves).expect("pack host s1");
    let status_s1 = query_remote_save(server.addr(), &secret, Duration::from_secs(3)).expect("query s1");
    assert!(status_s1.available);
    assert_eq!(status_s1.digest_hex, expected_s1.digest_hex);
    assert_eq!(status_s1.file_count, 2);

    let bytes_s1 = download_remote_save(server.addr(), &secret, Duration::from_secs(3)).expect("download s1");
    let parsed_s1 = verify_and_parse_bundle(&bytes_s1).expect("verify s1");
    assert_eq!(parsed_s1.digest_hex, expected_s1.digest_hex);
    assert!(parsed_s1.entries.iter().all(|e| !e.rel_path.contains("v3.new")));
    assert!(parsed_s1.entries.iter().all(|e| !e.rel_path.contains("SARC0001/v1")));
    assert!(
        parsed_s1
            .entries
            .iter()
            .all(|e| !e.rel_path.to_ascii_lowercase().contains("settingsprofilesettings~"))
    );

    let apply_s1 = apply_bundle_to_saves(&guest_saves, &bytes_s1).expect("apply s1");
    assert!(matches!(apply_s1.backup, BackupOutcome::Created(_)));
    assert!(has_solo_backup(&guest_saves));
    assert!(
        read_sync_marker(&guest_saves)
            .expect("marker s1")
            .starts_with(&expected_s1.digest_hex[..12])
    );
    assert_eq!(
        fs::read(guest_saves.join("0000000000000001/SCID0001/SARC0001/v2/0")).unwrap(),
        b"HOST-SLOT1-SESSION-1-V2"
    );
    assert!(!guest_saves.join("0000000000000001/SCID0001/SettingsProfileSettings~HOST").exists());
    assert!(!guest_saves.join("0000000000000002/SCID0001/SARC_SOLO").exists());
    assert_eq!(
        fs::read(guest_saves.join("0000000000000002/SCID0001/SettingsProfileSettings~GUEST/v2/0")).unwrap(),
        b"GUEST-DISPLAY-AUDIO-SETTINGS"
    );
    assert_eq!(
        fs::read(guest_saves.join("0000000000000002/SCID0001/settingsprofilesettings~Alt/v1/0")).unwrap(),
        b"GUEST-MIXED-CASE-INPUT-SETTINGS"
    );

    // Exit Session 1: restore Guest's original solo campaign & settings byte-for-byte.
    let restored_s1 = restore_solo_saves(&guest_saves).expect("restore s1");
    assert_eq!(restored_s1, 2);
    assert!(!has_solo_backup(&guest_saves));
    assert!(read_sync_marker(&guest_saves).is_none());
    assert_eq!(snapshot_tree(&guest_saves), guest_original_snapshot);

    // Host advances campaign on disk while the SAME `coop-server` remains running.
    write_file(&host_saves, "0000000000000001/SCID0001/SARC0001/v3/0", b"HOST-SLOT1-SESSION-2-V3");
    write_file(&host_saves, "0000000000000001/SCID0001/SARC0002/v1/0", b"HOST-NEW-CHAPTER-SLOT2");
    write_file(&host_saves, "0000000000000001/SCID0001/SARC0002/v2.tmp/0", b"HOST-UNCOMMITTED-TMP");

    // Session 2 (Resume): live server immediately reflects Host advancement.
    let expected_s2 = pack_saves_dir(&host_saves).expect("pack host s2");
    assert_ne!(expected_s2.digest_hex, expected_s1.digest_hex);
    let status_s2 = query_remote_save(server.addr(), &secret, Duration::from_secs(3)).expect("query s2");
    assert!(status_s2.available);
    assert_eq!(status_s2.digest_hex, expected_s2.digest_hex);
    assert_eq!(status_s2.file_count, 3);

    let bytes_s2 = download_remote_save(server.addr(), &secret, Duration::from_secs(3)).expect("download s2");
    let apply_s2 = apply_bundle_to_saves(&guest_saves, &bytes_s2).expect("apply s2");
    assert!(matches!(apply_s2.backup, BackupOutcome::Created(_)));
    assert_eq!(
        fs::read(guest_saves.join("0000000000000001/SCID0001/SARC0001/v3/0")).unwrap(),
        b"HOST-SLOT1-SESSION-2-V3"
    );
    assert_eq!(
        fs::read(guest_saves.join("0000000000000001/SCID0001/SARC0002/v1/0")).unwrap(),
        b"HOST-NEW-CHAPTER-SLOT2"
    );
    assert!(!guest_saves.join("0000000000000001/SCID0001/SARC0001/v2").exists());
    assert!(!guest_saves.join("0000000000000001/SCID0001/SARC0002/v2.tmp").exists());

    // Idempotent repeat sync (same Session 2 bundle) preserves original Guest solo backup.
    let backup_before_repeat = snapshot_tree(&solo_backup_dir(&guest_saves));
    let repeat_same = apply_bundle_to_saves(&guest_saves, &bytes_s2).expect("idempotent repeat same");
    assert!(matches!(repeat_same.backup, BackupOutcome::PreservedExisting(_)));
    assert_eq!(snapshot_tree(&solo_backup_dir(&guest_saves)), backup_before_repeat);

    // Host advances mid-session to Session 2b; Guest re-syncs without restoring first ->
    // Guest gets Session 2b while `saves.solo-backup` STILL retains Guest's original solo save!
    write_file(&host_saves, "0000000000000001/SCID0001/SARC0003/v1/0", b"HOST-MID-SESSION-2B");
    let bytes_s2b = download_remote_save(server.addr(), &secret, Duration::from_secs(3)).expect("download s2b");
    let repeat_updated = apply_bundle_to_saves(&guest_saves, &bytes_s2b).expect("idempotent repeat s2b");
    assert!(matches!(repeat_updated.backup, BackupOutcome::PreservedExisting(_)));
    assert_eq!(
        fs::read(guest_saves.join("0000000000000001/SCID0001/SARC0003/v1/0")).unwrap(),
        b"HOST-MID-SESSION-2B"
    );
    assert_eq!(snapshot_tree(&solo_backup_dir(&guest_saves)), backup_before_repeat);

    // Exit Session 2: Guest's exact original solo campaign & settings restored byte-for-byte.
    let restored_s2 = restore_solo_saves(&guest_saves).expect("restore s2");
    assert_eq!(restored_s2, 2);
    assert!(!has_solo_backup(&guest_saves));
    assert!(read_sync_marker(&guest_saves).is_none());
    assert_eq!(snapshot_tree(&guest_saves), guest_original_snapshot);
}

#[test]
fn real_server_dedicated_upload_auth_connection_and_unsafe_host_save_failures() {
    let tree = TempTree::new("dedicated_and_failures");
    let host_saves = tree.path().join("host_larp/data/7952987A/saves");
    let guest_saves = tree.path().join("guest_larp/data/7952987A/saves");
    build_synthetic_host_saves(&host_saves);
    build_synthetic_guest_saves(&guest_saves);

    let guest_original_snapshot = snapshot_tree(&guest_saves);
    let secret = ephemeral_secret("dedicated");
    let wrong_secret = ephemeral_secret("wrong");

    // 1. Dedicated server without `--save-dir`: unavailable until Host uploads.
    let server = ServerGuard::spawn(&secret, None);
    let st_empty = query_remote_save(server.addr(), &secret, Duration::from_secs(3)).expect("query empty");
    assert!(!st_empty.available);
    let dl_empty = download_remote_save(server.addr(), &secret, Duration::from_secs(3)).unwrap_err();
    assert_eq!(dl_empty.kind(), io::ErrorKind::NotFound);

    // 2. Wrong secret rejected; Guest saves untouched.
    let auth_err = query_remote_save(server.addr(), &wrong_secret, Duration::from_secs(3)).unwrap_err();
    assert_eq!(auth_err.kind(), io::ErrorKind::PermissionDenied);
    let dl_auth_err = download_remote_save(server.addr(), &wrong_secret, Duration::from_secs(3)).unwrap_err();
    assert_eq!(dl_auth_err.kind(), io::ErrorKind::PermissionDenied);

    // 3. Unreachable loopback port fails cleanly; Guest saves untouched.
    let closed_port = pick_free_loopback_port();
    let closed_addr: SocketAddr = format!("127.0.0.1:{closed_port}").parse().unwrap();
    assert!(download_remote_save(closed_addr, &secret, Duration::from_secs(1)).is_err());
    assert_eq!(snapshot_tree(&guest_saves), guest_original_snapshot);
    assert!(!has_solo_backup(&guest_saves));
    assert!(read_sync_marker(&guest_saves).is_none());

    // 4. Host uploads Session 1 bundle to dedicated server -> Guest syncs.
    let bundle_s1 = pack_saves_dir(&host_saves).expect("pack host s1");
    assert!(upload_remote_save(server.addr(), &wrong_secret, &bundle_s1.bytes, Duration::from_secs(3)).is_err());
    upload_remote_save(server.addr(), &secret, &bundle_s1.bytes, Duration::from_secs(3)).expect("upload s1");

    let st_s1 = query_remote_save(server.addr(), &secret, Duration::from_secs(3)).expect("query uploaded s1");
    assert!(st_s1.available);
    assert_eq!(st_s1.digest_hex, bundle_s1.digest_hex);

    // 5. Authenticated interrupted (truncated) and 1-byte corrupted `OP_UPLOAD` relayed to
    //    the live `coop-server` binary must NOT replace the valid Session 1 bundle or crash it.
    {
        let (relay_trunc, h_trunc) = spawn_faulty_upload_relay(server.addr(), false);
        assert!(upload_remote_save(relay_trunc, &secret, &bundle_s1.bytes, Duration::from_secs(3)).is_err());
        h_trunc.join().unwrap();
    }
    {
        let (relay_bad, h_bad) = spawn_faulty_upload_relay(server.addr(), true);
        assert!(upload_remote_save(relay_bad, &secret, &bundle_s1.bytes, Duration::from_secs(3)).is_err());
        h_bad.join().unwrap();
    }
    let st_after_bad = query_remote_save(server.addr(), &secret, Duration::from_secs(3)).expect("still alive");
    assert!(st_after_bad.available);
    assert_eq!(st_after_bad.digest_hex, bundle_s1.digest_hex);

    // Guest syncs Session 1.
    let dl_s1 = download_remote_save(server.addr(), &secret, Duration::from_secs(3)).expect("download uploaded s1");
    let out_s1 = apply_bundle_to_saves(&guest_saves, &dl_s1).expect("apply uploaded s1");
    assert!(matches!(out_s1.backup, BackupOutcome::Created(_)));

    // 6. Host advances & uploads Session 2; Guest re-syncs idempotently; subsequent failed auth/connection
    //    while synced must preserve active backup, marker, synced files, and Guest settings.
    write_file(&host_saves, "0000000000000001/SCID0001/SARC0001/v3/0", b"HOST-DEDICATED-SESSION-2");
    let bundle_s2 = pack_saves_dir(&host_saves).expect("pack host s2");
    upload_remote_save(server.addr(), &secret, &bundle_s2.bytes, Duration::from_secs(3)).expect("upload s2");

    let dl_s2 = download_remote_save(server.addr(), &secret, Duration::from_secs(3)).expect("download uploaded s2");
    let out_s2 = apply_bundle_to_saves(&guest_saves, &dl_s2).expect("apply uploaded s2");
    assert!(matches!(out_s2.backup, BackupOutcome::PreservedExisting(_)));

    let synced_snapshot = snapshot_tree(&guest_saves);
    let synced_marker = read_sync_marker(&guest_saves);
    assert!(download_remote_save(server.addr(), &wrong_secret, Duration::from_secs(2)).is_err());
    assert!(download_remote_save(closed_addr, &secret, Duration::from_secs(1)).is_err());
    assert_eq!(snapshot_tree(&guest_saves), synced_snapshot);
    assert_eq!(read_sync_marker(&guest_saves), synced_marker);
    assert!(has_solo_backup(&guest_saves));

    restore_solo_saves(&guest_saves).expect("restore solo after dedicated sessions");
    assert_eq!(snapshot_tree(&guest_saves), guest_original_snapshot);

    // 7. On Unix: if a symlink appears inside `--save-dir`, real `coop-server` fails closed
    //    (`available == false` / `NotFound`) instead of serving a partial save tree.
    #[cfg(unix)]
    {
        let host_unsafe = tree.path().join("host_unsafe/data/7952987A/saves");
        build_synthetic_host_saves(&host_unsafe);
        let secret_u = ephemeral_secret("unsafe-host");
        let srv_u = ServerGuard::spawn(&secret_u, Some(&host_unsafe));
        assert!(query_remote_save(srv_u.addr(), &secret_u, Duration::from_secs(3)).unwrap().available);

        let outside = tree.path().join("outside.bin");
        fs::write(&outside, b"OUTSIDE").unwrap();
        std::os::unix::fs::symlink(
            &outside,
            host_unsafe.join("0000000000000001/SCID0001/SARC0001/v2/escaped"),
        )
        .unwrap();

        let st_unsafe = query_remote_save(srv_u.addr(), &secret_u, Duration::from_secs(3)).unwrap();
        assert!(!st_unsafe.available, "coop-server must fail closed when --save-dir contains a symlink");
        let dl_unsafe = download_remote_save(srv_u.addr(), &secret_u, Duration::from_secs(3)).unwrap_err();
        assert_eq!(dl_unsafe.kind(), io::ErrorKind::NotFound);
    }
}

#[test]
fn real_loopback_interrupted_download_corrupt_wire_and_interrupted_apply_never_apply_partial() {
    let tree = TempTree::new("interrupted_partial");
    let host_saves = tree.path().join("host_larp/data/7952987A/saves");
    let guest_saves = tree.path().join("guest_larp/data/7952987A/saves");
    build_synthetic_host_saves(&host_saves);
    build_synthetic_guest_saves(&guest_saves);

    let guest_original_snapshot = snapshot_tree(&guest_saves);
    let bundle = pack_saves_dir(&host_saves).expect("pack host");
    let secret = ephemeral_secret("partial");

    // 1. Mid-stream truncated download over real loopback TCP.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = bundle.bytes.clone();
        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"CSAV\x01").unwrap();
            stream.write_all(&[0x42u8; 32]).unwrap();
            let mut req = [0u8; 33];
            stream.read_exact(&mut req).unwrap();
            stream.write_all(&[0u8]).unwrap(); // RESP_OK
            stream.write_all(&(payload.len() as u32).to_le_bytes()).unwrap();
            stream.write_all(&payload[..payload.len() / 2]).unwrap();
            stream.flush().unwrap();
        });
        let err = download_remote_save(addr, &secret, Duration::from_secs(2)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        srv.join().unwrap();
        assert_eq!(snapshot_tree(&guest_saves), guest_original_snapshot);
        assert!(!has_solo_backup(&guest_saves));
        assert!(read_sync_marker(&guest_saves).is_none());
    }

    // 2. Single-byte corrupted payload over real loopback TCP.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut payload = bundle.bytes.clone();
        let mid = payload.len() / 2;
        payload[mid] ^= 0x01;
        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"CSAV\x01").unwrap();
            stream.write_all(&[0x43u8; 32]).unwrap();
            let mut req = [0u8; 33];
            stream.read_exact(&mut req).unwrap();
            stream.write_all(&[0u8]).unwrap(); // RESP_OK
            stream.write_all(&(payload.len() as u32).to_le_bytes()).unwrap();
            stream.write_all(&payload).unwrap();
            stream.flush().unwrap();
        });
        let err = download_remote_save(addr, &secret, Duration::from_secs(2)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        srv.join().unwrap();
        assert_eq!(snapshot_tree(&guest_saves), guest_original_snapshot);
        assert!(!has_solo_backup(&guest_saves));
        assert!(read_sync_marker(&guest_saves).is_none());
    }

    // 3. Direct apply of truncated/corrupted bytes fails before touching Guest saves.
    assert!(apply_bundle_to_saves(&guest_saves, &bundle.bytes[..bundle.bytes.len() - 5]).is_err());
    let mut bad_bytes = bundle.bytes.clone();
    bad_bytes[12] ^= 0x10;
    assert!(apply_bundle_to_saves(&guest_saves, &bad_bytes).is_err());
    assert_eq!(snapshot_tree(&guest_saves), guest_original_snapshot);

    // 4. Interrupted disk-swap recovery artifacts (`saves.sync-stage` / `saves.sync-previous`)
    //    must fail closed without applying a partial copy or discarding recovery data.
    let stage = sync_stage_dir(&guest_saves);
    fs::create_dir_all(&stage).unwrap();
    fs::write(stage.join("partial.bin"), b"HALF-WRITTEN-STAGE").unwrap();
    assert!(apply_bundle_to_saves(&guest_saves, &bundle.bytes).is_err());
    assert_eq!(snapshot_tree(&guest_saves), guest_original_snapshot);
    assert!(stage.join("partial.bin").is_file());
    fs::remove_dir_all(&stage).unwrap();

    let prev = sync_previous_dir(&guest_saves);
    fs::create_dir_all(&prev).unwrap();
    fs::write(prev.join("prev.bin"), b"INTERRUPTED-PREVIOUS").unwrap();
    assert!(apply_bundle_to_saves(&guest_saves, &bundle.bytes).is_err());
    assert!(restore_solo_saves(&guest_saves).is_err());
    assert_eq!(snapshot_tree(&guest_saves), guest_original_snapshot);
    assert!(prev.join("prev.bin").is_file());
}
