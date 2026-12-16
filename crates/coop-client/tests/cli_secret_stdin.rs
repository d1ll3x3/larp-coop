//! Independent CLI tests for `coop-client --secret-stdin` vs `--secret`.
//! Exercises the real compiled `coop-client` binary without launching a game.

use std::io::Write;
use std::net::UdpSocket;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use coop_ipc::Ipc;
use coop_proto::{PopProfile, Protagonist};
use coop_server::server::{Server, ServerConfig};

fn run_cli(args: &[&str], stdin_bytes: Option<&[u8]>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_coop-client"));
    cmd.args(args)
        .stdin(if stdin_bytes.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn coop-client");
    if let Some(bytes) = stdin_bytes {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let _ = stdin.write_all(bytes);
        drop(stdin);
    }
    child.wait_with_output().expect("wait for coop-client")
}

#[test]
fn secret_and_secret_stdin_are_mutually_exclusive() {
    let out = run_cli(
        &["--server", "127.0.0.1:27060", "--secret", "AlphaKey", "--secret-stdin"],
        Some(b"AlphaKey\n"),
    );
    assert!(!out.status.success(), "conflicting flags must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--secret-stdin") && stderr.contains("--secret"),
        "expected conflict diagnostic, got: {stderr}"
    );
}

#[test]
fn missing_secret_and_invalid_stdin_inputs_fail_closed_without_echoing_secret() {
    let missing = run_cli(&["--server", "127.0.0.1:27060"], None);
    assert!(!missing.status.success());
    let missing_err = String::from_utf8_lossy(&missing.stderr);
    assert!(missing_err.contains("--secret-stdin"), "stderr: {missing_err}");

    let empty = run_cli(&["--server", "127.0.0.1:27060", "--secret-stdin"], Some(b"   \r\n"));
    assert!(!empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stderr).contains("empty secret"));

    let multiline = run_cli(
        &["--server", "127.0.0.1:27060", "--secret-stdin"],
        Some(b"FirstSecretLine\nSecondSecretLine\n"),
    );
    assert!(!multiline.status.success());
    let multi_err = String::from_utf8_lossy(&multiline.stderr);
    assert!(multi_err.contains("single-line"), "stderr: {multi_err}");
    assert!(!multi_err.contains("FirstSecretLine"));
    assert!(!multi_err.contains("SecondSecretLine"));

    let nul = run_cli(
        &["--server", "127.0.0.1:27060", "--secret-stdin"],
        Some(b"Secret\0WithNul\n"),
    );
    assert!(!nul.status.success());
    let nul_err = String::from_utf8_lossy(&nul.stderr);
    assert!(nul_err.contains("NUL"), "stderr: {nul_err}");
    assert!(!nul_err.contains("WithNul"));
}

#[test]
fn secret_stdin_and_legacy_secret_flag_both_proceed_past_secret_parsing() {
    let secret = "PipedCheckSecret77";
    let piped = run_cli(
        &["--server", "127.0.0.1:27060", "--secret-stdin", "--role", "invalid_role"],
        Some(format!("{secret}\r\n").as_bytes()),
    );
    assert!(!piped.status.success());
    let piped_err = String::from_utf8_lossy(&piped.stderr);
    assert!(
        piped_err.contains("invalid --role 'invalid_role'"),
        "expected --secret-stdin to succeed and reach role validation, got: {piped_err}"
    );
    assert!(!piped_err.contains(secret), "secret must never be echoed in stderr");

    let legacy = run_cli(
        &["--server", "127.0.0.1:27060", "--secret", secret, "--role", "invalid_role"],
        None,
    );
    assert!(!legacy.status.success());
    let legacy_err = String::from_utf8_lossy(&legacy.stderr);
    assert!(
        legacy_err.contains("invalid --role 'invalid_role'"),
        "legacy --secret flag must keep working, got: {legacy_err}"
    );
}

#[test]
fn secret_stdin_authenticates_against_local_server_when_udp_is_permitted() {
    // Bind once on an ephemeral loopback port and pass the live socket straight into
    // `Server::with_transport` (matching `Server::bind` internally without drop+rebind),
    // avoiding transient `EADDRINUSE` races when sibling `Command::new` forks run in parallel.
    let socket = match UdpSocket::bind("127.0.0.1:0") {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(err) => panic!("unexpected UDP bind failure: {err}"),
    };
    socket.set_nonblocking(true).expect("set non-blocking UDP socket");
    let local = socket.local_addr().expect("read bound UDP address");
    let port = local.port();

    let secret = "StdinAuthHandshakeSecret42";
    let cfg = ServerConfig {
        bind: local,
        secret: secret.to_owned(),
        max_players: 2,
        clock_hour: 12,
        clock_min: 0,
        clock_scale: 30.0,
        weather: "clear".to_owned(),
        pop_profile: PopProfile::Off,
        log_path: None,
    };
    let mut server = Server::with_transport(&cfg, socket, local).expect("start local test server");

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let srv_thread = thread::spawn(move || server.run(&stop_srv, Some(10)));

    let ipc_path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("cli-secret-stdin-{}-{port}.ipc", std::process::id()));
    let lock_path = coop_ipc::ipc_lock_path(&ipc_path);
    let _ = std::fs::remove_file(&ipc_path);
    let _ = std::fs::remove_file(&lock_path);

    let mut child = Command::new(env!("CARGO_BIN_EXE_coop-client"))
        .args([
            "--server",
            &format!("127.0.0.1:{port}"),
            "--secret-stdin",
            "--name",
            "StdinBot",
            "--role",
            "secondary",
            "--ipc",
        ])
        .arg(&ipc_path)
        .args(["--duration", "4"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn coop-client with --secret-stdin");

    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(format!("{secret}\n").as_bytes()).expect("write secret to stdin");
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut connected = false;
    let mut assigned = 0u8;
    while Instant::now() < deadline {
        if let Ok(ipc) = Ipc::open_existing(&ipc_path) {
            let h = ipc.header();
            if h.server_connected && h.local_player_id > 0 {
                #[cfg(target_os = "linux")]
                {
                    let cmdline =
                        std::fs::read(format!("/proc/{}/cmdline", child.id())).expect("read child /proc cmdline");
                    let cmdline_str = String::from_utf8_lossy(&cmdline);
                    assert!(cmdline_str.contains("--secret-stdin"), "unexpected cmdline: {cmdline_str:?}");
                    assert!(!cmdline_str.contains(secret), "secret must never appear in child /proc/cmdline");
                }
                connected = true;
                assigned = h.assigned_role;
                break;
            }
        }
        if child.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    let _ = child.kill();
    let out = child.wait_with_output().expect("reap coop-client");
    stop.store(true, Ordering::Relaxed);
    let _ = srv_thread.join();
    let _ = std::fs::remove_file(&ipc_path);
    let _ = std::fs::remove_file(&lock_path);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains(secret), "secret must not leak in stderr");
    assert!(connected, "coop-client --secret-stdin failed to authenticate against server (stderr: {stderr})");
    assert_eq!(assigned, Protagonist::Secondary as u8);
}
