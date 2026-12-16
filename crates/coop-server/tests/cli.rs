//! The `coop-server` binary's command line. (Also makes `cargo test` build the
//! binary, which the `coop-client` end-to-end tests spawn as a real process.)

use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn version_and_argument_checks() {
    let out = Command::new(env!("CARGO_BIN_EXE_coop-server")).arg("--version").output().expect("coop-server runs");
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");

    let out = Command::new(env!("CARGO_BIN_EXE_coop-server")).args(["--secret", " ", "--duration", "1"]).output().expect("coop-server runs");
    assert!(!out.status.success(), "an empty secret is refused");

    let out = Command::new(env!("CARGO_BIN_EXE_coop-server"))
        .args(["--secret", "s", "--clock-start", "25:00", "--duration", "1"])
        .output()
        .expect("coop-server runs");
    assert!(!out.status.success(), "an impossible clock is refused");

    let out = Command::new(env!("CARGO_BIN_EXE_coop-server"))
        .args(["--bind", "127.0.0.1:0", "--secret", "s", "--duration", "1"])
        .output()
        .expect("coop-server runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains(&format!("proto v{}", coop_proto::VERSION)));
}

#[test]
fn state_file_relative_bare_and_nested_paths_write_atomically_and_recover_bak() {
    let work_dir = std::env::temp_dir().join(format!("coop-beta4-cli-persist-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir).unwrap();

    for rel in ["session.state", "nested/sub/session.state"] {
        let abs = work_dir.join(rel);
        let bak = Path::new(&format!("{}.bak", abs.display())).to_path_buf();
        let tmp = Path::new(&format!("{}.tmp", abs.display())).to_path_buf();

        // Run 1: creates primary BLAKE3 state file at relative path.
        let r1 = Command::new(env!("CARGO_BIN_EXE_coop-server"))
            .current_dir(&work_dir)
            .args([
                "--bind", "127.0.0.1:0",
                "--secret", "s",
                "--clock-start", "16:20",
                "--weather", "rain",
                "--state-file", rel,
                "--duration", "1",
            ])
            .output()
            .expect("coop-server run 1");
        assert!(r1.status.success(), "run 1 failed: {}", String::from_utf8_lossy(&r1.stderr));
        assert!(abs.exists(), "relative state file must exist: {rel}");
        assert!(!tmp.exists(), "temporary file must not linger for {rel}");
        let raw1 = fs::read_to_string(&abs).unwrap();
        assert!(raw1.contains("blake3="), "state file must carry blake3 digest: {raw1}");
        assert!(!raw1.contains("sha256="), "state file must not carry sha256 tag: {raw1}");

        // Run 2: reloads verified primary and rotates Run 1 state into `.bak` on shutdown.
        let r2 = Command::new(env!("CARGO_BIN_EXE_coop-server"))
            .current_dir(&work_dir)
            .args([
                "--bind", "127.0.0.1:0",
                "--secret", "s",
                "--state-file", rel,
                "--duration", "1",
            ])
            .output()
            .expect("coop-server run 2");
        assert!(r2.status.success(), "run 2 failed: {}", String::from_utf8_lossy(&r2.stderr));
        let err2 = String::from_utf8_lossy(&r2.stderr);
        assert!(err2.contains("restored verified session state"), "run 2 must restore primary: {err2}");
        assert!(!err2.contains("[.bak fallback]"), "run 2 must not use backup when primary is valid: {err2}");
        assert!(bak.exists(), "run 2 must rotate verified .bak for {rel}");
        assert!(!tmp.exists(), "no .tmp leftover after rotation for {rel}");

        // Corrupt primary -> Run 3 recovers cleanly from `.bak` and rewrites valid primary.
        fs::write(&abs, "format_version=1\nclock_hour=9\nblake3=bad\n").unwrap();
        let r3 = Command::new(env!("CARGO_BIN_EXE_coop-server"))
            .current_dir(&work_dir)
            .args([
                "--bind", "127.0.0.1:0",
                "--secret", "s",
                "--state-file", rel,
                "--duration", "1",
            ])
            .output()
            .expect("coop-server run 3");
        assert!(r3.status.success(), "run 3 failed: {}", String::from_utf8_lossy(&r3.stderr));
        let err3 = String::from_utf8_lossy(&r3.stderr);
        assert!(err3.contains("[.bak fallback]"), "run 3 must recover from .bak: {err3}");
        assert!(!tmp.exists(), "no .tmp leftover after recovery for {rel}");

        // Corrupt BOTH primary and `.bak` -> Run 4 fails closed!
        fs::write(&abs, "corrupt primary").unwrap();
        fs::write(&bak, "corrupt backup").unwrap();
        let r4 = Command::new(env!("CARGO_BIN_EXE_coop-server"))
            .current_dir(&work_dir)
            .args([
                "--bind", "127.0.0.1:0",
                "--secret", "s",
                "--state-file", rel,
                "--duration", "1",
            ])
            .output()
            .expect("coop-server run 4");
        assert!(!r4.status.success(), "double-corrupt state file must fail closed for {rel}");
    }

    let _ = fs::remove_dir_all(&work_dir);
}
