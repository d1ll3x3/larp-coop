# Beta.4 RC2 Local Package & Verification Report (`2.0.0-beta.4.2`)

This document records the local build, cross-platform packaging, SemVer/versioning verification, 3–4 player `Any` end-to-end verification, Wine runtime checks, SHA-256 manifest, and Zero-Leak audit for the **Beta.4 RC2** local release candidate (`2.0.0-beta.4.2`, labeled **`v2.0.0-beta.4.2 (RC2)`** in the launcher and package documentation).

- **Scope:** local `.local-beta4` worktree (`beta4` branch) only — **not installed, not committed, not published, no game launched**.
- **Protocol / IPC ABI (unchanged from RC1):** `Wire v29`, `IPC v28` (`LARPC28`, `309_952` bytes).

---

## 1. Version Choice & Anti-Confusion RC2 Identification

- **Workspace & lockfile version:** `2.0.0-beta.4.2` across all 6 workspace crates (`Cargo.toml` and `Cargo.lock` updated strictly offline).
  - **Why `2.0.0-beta.4.2` instead of `2.0.0-beta.4-rc.2`:** Under SemVer 2.0 and `coop-launcher::updater::parse_semver_full`, `2.0.0-beta.4-rc.2` splits into `[Text("beta"), Text("4-rc"), Num(2)]`, where alphanumeric `Text("4-rc") > Num(5)` would falsely outrank future `2.0.0-beta.5`. `2.0.0-beta.4.2` (`[Text("beta"), Num(4), Num(2)]`) preserves strict SemVer 2.0 precedence:
    `2.0.0-beta.3.1 < 2.0.0-beta.4 (RC1) < 2.0.0-beta.4.2 (RC2) < 2.0.0-beta.5 < 2.0.0` (unit-tested in `crates/coop-launcher/src/updater.rs`).
- **Visible RC2 identification (zero confusion with RC1 `2.0.0-beta.4`):**
  - Launcher window title, header badge, and `--version`: `v2.0.0-beta.4.2 (RC2)` (`coop-launcher 2.0.0-beta.4.2 (RC2)`).
  - CLI binaries (`--version`): `coop-server 2.0.0-beta.4.2`, `coop-client 2.0.0-beta.4.2`.
  - Package docs (`packaging/windows/README.txt`, `packaging/linux/README-LINUX.md`, `README.md`): clearly titled `v2.0.0-beta.4.2 (RC2)`.

---

## 2. End-to-End 3–4 Player `Any` Propagation & Bot Exclusion Verification

Verified across the complete real stack (`coop-server` -> UDP -> `coop-client` -> `coop-ipc` v28 -> DLL state machines & launcher):

1. **Real multi-process UDP loopback test (`crates/coop-client/tests/rc2_any_e2e.rs` — PASS):**
   - Real `coop-server` (`max_players = 4`, `PopProfile::Full`) + 3 real-engine `coop-client` processes (`RealP1`, `RealP2`, `RealP3`) + 1 headless non-population bot (`HeadlessBot4`, `--fake-pos`, no engine telemetry).
   - `RealP1` (`auto`) -> `assigned_role = Primary (1)`; `RealP2` (`auto`) -> `assigned_role = Secondary (2)`.
   - `RealP3` explicitly requesting `--role primary` -> received `server_connected = true`, `local_player_id = 3`, **`assigned_role = Any (0)`** in IPC v28 (`"assigned_role":"auto"` in `coop-client inspect --once --json`) with **zero fallback to `Primary`**.
   - `RealP1` and `RealP2` observed `RealP3` in `ClientState.remotes` with `role == Any (0)`.
   - `HeadlessBot4` received `Any (0)`, was excluded from real wanted/world-pop participants (`wanted_participants=3/3` before bot, `wanted_observers=1`), and never stole zone ownership. When `RealP1` disconnected, `RealP2` (`Secondary`, real engine) inherited world authority (`zone_role = 1`) over both `RealP3` (`Any`) and `HeadlessBot4`, while `RealP3` remained `Any (0)`.
2. **Real `coop-ipc` v28 -> DLL handoff (`crates/larp-coop-dll/tests/wardrobe_flow.rs` — PASS):**
   - Verified `Ipc::header()` (`version = 28`, `server_connected = true`, `local_player_id = 3`, `assigned_role = ROLE_ANY`) feeds directly into `ExtraRoleGate` (`150 ms` anti-torn-read latch) -> `pick_verified_extra_npc` -> `LocalRoleSwitch` (switching onto a verified build `1.0.2.1` non-protagonist civilian NPC, protected across hospital respawn, never falling back to `MODEL_PRIMARY` or `MODEL_SECONDARY`), and `walk::choose_model_with_extra` never renders duplicate protagonists on peers.
   - `crates/coop-launcher/src/bot.rs` also updated so a 3rd/4th `TestBot` assigned `Protagonist::Any` emits a verified non-protagonist NPC model (`0x8a7a_70e9_6c6f_56a8`) instead of `SECONDARY_MODEL_KEY`.
3. **Extracted release 3-player loopback smoke (`target/package-check/larp-coop-linux-x86_64/` — PASS):**
   - Ran extracted release `coop-server` + 3 extracted release `coop-client` binaries (`RelP1` auto, `RelP2` auto, `RelP3` requesting `--role primary`):
     `RELEASE_3P_ANY_SMOKE: OK (p1=primary, p2=secondary, p3=auto id=3, ipc=v28/309952B)`.

---

## 3. Release Artifacts & SHA-256 Manifest (`dist/PACKAGES-SHA256SUMS.txt`)

Verified with `sha256sum -c dist/PACKAGES-SHA256SUMS.txt` (**9/9 OK**), deterministic archive metadata, CRLF line endings on Windows `.bat`/`.txt`, executable bits on Linux scripts/binaries, identical `larp_coop.dll` in both packages, and zero network/GPU/dynamic-CRT imports in `larp_coop.dll`.

| Artifact | Size | SHA-256 |
|---|---:|---|
| `dist/larp-coop-windows-x86_64.zip` | 6,266,906 B | `e9a512d295501f7b2753dec42ccb26b1c64b18e0723526894d27b88f5cba9646` |
| `dist/larp-coop-linux-x86_64.tar.gz` | 7,082,691 B | `8cf552b6c7186d5ff54d5c9e00204a0edfd74b32b90c8747647697ea22a95f2b` |
| `dist/shared/larp_coop.dll` | 1,987,584 B | `ae0f3c79ef6a3ece4fe09e08206c34a32055be0774b617da1d8db4bd39a4ca7f` |
| `dist/windows/coop-server.exe` | 1,849,856 B | `3f578067cea40d43ac6d02b6ef8efd221074fe11f78940828c66bde7c0765380` |
| `dist/windows/coop-client.exe` | 1,798,144 B | `c829fb55838a61be26b66ace71b637faec94897c5607bddcef1aa9203e9aca0d` |
| `dist/windows/coop-launcher.exe` | 8,612,352 B | `d17d3b1f9d4e0ba4a311dc97f25f1ec5a334bb2acf0dcfac114b292663cd65b2` |
| `dist/linux/coop-server` | 1,763,440 B | `86b2f7293e77a7c6269d44b8c5bb73d55e457feea889a6d3dad85e879f6d4460` |
| `dist/linux/coop-client` | 1,698,936 B | `ef581259699ee674e12ab0cf6b44451190eb9ff7cfb01cb1ef2dcbf4f3ff055d` |
| `dist/linux/coop-launcher` | 10,925,368 B | `c89f5c28378347272148e0990bd31b95c3c0be1bec7d823ded22c728a29abdbc` |

---

## 4. Automated Verification Matrix (`CARGO_INCREMENTAL=0 --locked --offline`)

All 6 workspace crates and every Rust integration suite + Python QA test module were executed offline with zero production code edits after packaging:

| Check | Result |
|---|---|
| `cargo test --locked --offline -p coop-proto -p coop-ipc -p coop-server -p larp-coop-dll -p coop-launcher` (Linux) | **670 passed, 0 failed** (`1` ignored local-fixture test): `coop-proto` `81` (`62+8+11`), `coop-ipc` `13` (`9+4`), `coop-server` `115` (`110+2+3`), `larp-coop-dll` `383` (`365+4+6+3+5`), `coop-launcher` `78` |
| `cargo test --locked --offline -p coop-client` (complete Linux client + World integration suite, all 12 test files) | **77 passed, 0 failed** (`21` lib + `10` bin + `7` `anim_network` + `3` `beta4_world_network` + `4` `cli_secret_stdin` + `3` `client_server` + `1` `combined_mission_police` + `6` `full_pop_network` + `2` `full_pop_replay` + `2` `phase23` + `2` `phase4` + `8` `qa_peer` + `1` `rc2_any_e2e` + `7` `session_link` including `four_real_clients_any_extra_role_change_and_reconnect_never_duplicate_protagonists`) |
| **Linux Rust workspace grand total** | **747 passed, 0 failed** (`1` ignored local-fixture test across all 6 crates) |
| `COOP_QA_USE_DIST=1 python3 -I -m unittest discover -s qa -p 'test_*.py' -v` (complete Python QA suite against `dist/linux` RC2 across all 7 test modules) | **88 passed, 0 failed, 0 skipped** (`89.198 s`: `test_anim_coverage_qa`, `test_free_roam_integration`, `test_full_pop_qa`, `test_full_pop_replay`, `test_log_digest`, `test_one_game`, `test_run_free_roam_bot`) |
| `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` (Linux, post-`session_link.rs` update) | **0 warnings, 0 errors** |
| `cargo clippy --locked --offline --target x86_64-pc-windows-msvc -p coop-proto -p coop-ipc -p coop-server -p coop-client -p larp-coop-dll --tests -- -D warnings` (Windows MSVC) | **0 warnings, 0 errors** |
| `./package-all.sh` (Linux & Windows release build + staging + archive verification + Linux extracted smoke) | **`PACKAGE: OK`** (`9/9` `sha256sum -c` OK; extracted versions `2.0.0-beta.4.2` / `coop-launcher 2.0.0-beta.4.2 (RC2)`) |
| Extracted release 3-player `Any` smoke (`coop-server` + 3 `coop-client`s) | **`RELEASE_3P_ANY_SMOKE: OK`** (`p1=primary`, `p2=secondary`, `p3=auto id=3`, `IPC v28 / 309952 B`) |
| `./test-wine.sh` (`wine-11.23`, isolated `target/wineprefix`) | **`WINE: PASS`** — **485 Windows tests passed, 0 failed** (`coop-ipc` `9+4`, `coop-proto` `62+8+11`, `larp-coop-dll` `372` unit + `4` `ambient_audit` + `6` `full_pop_engine` + `1` `load_dll` + `3` `phase4` + `5` `wardrobe_flow`) + Linux <-> Wine IPC v28/Wire v29 cross-boundary checks + extracted `join-secondary.bat` Wine smoke |
| Zero-Leak scan (all 7 release binaries, both archives, updated docs/tests) | **`ZERO_LEAK_CLEAN` (0 hits)** — zero host paths, zero usernames/IPs/secrets, zero proprietary title identifiers |

---

## 5. Known Limits & Pending Live Validation

- Detailed engine, outfit (`23/24` MetaPed ceiling), opt-in co-op wardrobe (`F1 -> LOOK`), and 3–4 player `Extra (NPC)` / experimental full-NPC limits are recorded in [`qa/RC2_ENGINE.md`](RC2_ENGINE.md).
- Packages in `dist/` remain local only (not installed into any game folder and not published). Live multi-player desktop validation (confirming all 3 RC1 crash fixes, 23/24 outfit reporting, opt-in wardrobe, and 3–4 player `Extra (NPC)` respawn behavior in-game) awaits user testing.
