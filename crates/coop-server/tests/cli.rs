//! The `coop-server` binary's command line. (Also makes `cargo test` build the
//! binary, which the `coop-client` end-to-end tests spawn as a real process.)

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
