# Local Desktop, Windows/Wine, Launcher & Save-Sync QA Report (`2.0.0-beta.3`)

- **Build under test:** Finalized local `2.0.0-beta.3` release artefacts (protocol `v28`, IPC `v27` / `LARPC27`, `309_952` B, `PopProfile::Full = 4`), without modifying production code, test suites, user configuration, campaign saves, recordings, or preserved backups.
- **Companion live report:** See [`qa/LOCAL_BETA3_LIVE.md`](LOCAL_BETA3_LIVE.md) for the live free-roam run and the P0 fatal crash forensic diagnosis (`title+0x4ec2f65` / `DLL+0x51e7a` -> `world.rs:3455`) that motivated the separate `2.0.0-beta.3.1` hotfix.

---

## 1. Summary Matrix

| Area | Result | Evidence / Counts |
| --- | --- | --- |
| Release checksums (`dist/PACKAGES-SHA256SUMS.txt`) | **PASS** | `9/9 OK` (`dist/larp-coop-windows-x86_64.zip` `88837998...`, `dist/larp-coop-linux-x86_64.tar.gz` `3f4af484...`, `dist/shared/larp_coop.dll` `3d4b6394...`, `dist/linux/coop-client` `4ef20895...`, `dist/windows/coop-client.exe` `14a1f071...`). |
| Extracted archive audit (Windows `.zip` + Linux `.tar.gz`) | **PASS** | Windows `.zip`: `11` exact files, `testzip() == None`, internal `SHA256SUMS.txt` `4/4 OK`. Linux `.tar.gz`: `12` exact files, internal `SHA256SUMS.txt` `4/4 OK`, all `.sh` pass `bash -n`. Cross-archive `mods/larp_coop.dll` bit-identical (`3d4b6394...`), zero backups/configs/logs/private strings bundled. |
| Windows MSVC `clippy` (all `6` workspace crates, `--all-targets -D warnings`) | **PASS** | `0 warnings, 0 errors` (`CARGO_FEATURE_PURE=1`, offline/locked). |
| Isolated Wine harness (`./test-wine.sh` in `target/wineprefix`) | **PASS** | `WINE: PASS` (`10 s`): `8/8` `coop-ipc` unit (incl. `90k` contended seqlock), `4/4` `coop-ipc` integration, `340/340` Windows MSVC `larp-coop-dll` tests (incl. `load_dll`), Linux <-> Wine IPC `v27` (`309,952` B) + `pop_funnel` + `story` + `local_anim` + `join-secondary.bat` smoke. |
| Extracted Windows reverse connection & `check-status.bat` under fresh `/tmp` Wine prefix | **PASS** | `coop-server.exe 2.0.0-beta.3` + `coop-client.exe 2.0.0-beta.3` (Primary) + extracted Linux `coop-client` (Secondary) connected cleanly (`BOTH_CONNECTED: win=p2(primary) lin=p1(secondary)`), `check-status.bat --ipc ... --once --json` returned `rc=0`, `LARPC27`, `v27`, `309,952` B. |
| Windows PE import audit (all `4` extracted Windows binaries) | **PASS** | Pure Windows OS DLL imports only (`coop-launcher.exe`: `14`, `coop-server.exe`: `5`, `coop-client.exe`: `6`, `mods/larp_coop.dll`: `5`); `0` non-OS CRT / MinGW / MSVC redistributable DLL dependencies. |
| Linux `larp-coop-dll` suite & Linux `clippy` | **PASS** | `332/332 PASS` (`319` unit + `4` `ambient_audit` + `6` `full_pop_engine` + `3` `phase4`), `clippy --all-targets -D warnings`: `0` warnings. |
| Linux `coop-launcher` suite (`COOP_REQUIRE_REAL_E2E=1`) & Linux `clippy` | **PASS** | `76/76 PASS` (`1` ignored fixture test run separately below), covering `Full` default + read-only legacy `.ini` migration (`Light -> Full`), `LCRBOT01..06` roundtrip/malformed/arbitrary-action rejection & real loopback E2E, `v27` IPC monitor, and save-sync recovery; `clippy --all-targets -D warnings`: `0` warnings. |
| Real local campaign save verification (`verify_local_campaign_copies --ignored`) | **PASS** | Verified `38` host and `46` guest gameplay files on isolated temporary copies (`0.07 s`). Recursive sorted SHA-256 manifests of both real source save trees (`80` symlinked guest entries, `68` host entries) were **100% bit-identical** before and after (`MATCH=True` on both). |
| Real recording compatibility (`LCRBOT06` temp copy + `LCRBOT05` E2E) | **PASS** | Temp copy of live recording parsed byte-exact as `LCRBOT06`: `1,309` frames (`35.43 s`), `1,309/1,309` frames carrying valid Option B snapshots (`31,876` B, max `68` B/frame, `0` trailing bytes); original file SHA-256 unchanged. Legacy `LCRBOT01..05` untouched-disk import and pure Fallback A replay verified in `coop-launcher` E2E (`e2e_real_server_and_client_record_replay_lcrbot06_and_legacy_fallback`). |
| Cross-version fail-closed (`2.0.0-beta.2` vs `2.0.0-beta.3`) | **PASS** | Extracted `2.0.0-beta.2` client (`Wire v27` / `LARPC26`) failed closed against live extracted `2.0.0-beta.3` server (`Wire v28`: `connected=False, pid=0`). Extracted `2.0.0-beta.3` `inspect` rejected `LARPC26` cleanly (`rc=1`; minor cosmetic note: error message text still reads `"IPC file smaller than v25 layout"`). |
| Extracted Linux `check-status.sh` & release `anim-matrix` | **PASS** | `check-status.sh --ipc ... --once --json`: `rc=0`, `LARPC27`, `v27`, `309,952` B. Extracted release `anim-matrix` replicated multi-layer Option B records cleanly (`saw_anim=True`, `max_layers=3`, kinds `[1, 16, 32, 33, 34, 48]`). |

---

## 2. Detailed Notes & Minor Observations

1. **Non-destructive user-data preservation:**
   - All local campaign save trees, preserved release backups (`dist/backup-beta1/`, `dist/backup-beta2/`, `dist/backup-beta3/`), `dist/PACKAGES-SHA256SUMS.txt` (`9/9 OK`), and user launcher data remained completely untouched by QA tooling.
2. **Minor non-blocking diagnostic wording:**
   - When opening a legacy `LARPC26` (`75,584` B) file with `2.0.0-beta.3` `coop-client inspect`, rejection succeeds cleanly (`rc=1`), but the error text prints `"IPC file smaller than v25 layout"` instead of `v27`.
3. **Standalone `check-status.bat` usage under non-interactive Wine:**
   - `check-status.bat` defaults to continuous `2 Hz` watch mode (`coop-client.exe inspect %*` followed by `pause`). Passing `--once --json` with `\r\n` stdin produces deterministic single-shot `LARPC27` JSON output.
4. **Live release blocker tracked separately:**
   - While all offline desktop, Wine, launcher, save-sync, animation-wire, and packaging suites passed `100%`, live testing uncovered a P0 title crash (`0xc0000005` at `+0x4ec2f65` / `DLL+0x51e7a` -> `world.rs:3455`) during `Full` `Owner -> Mirror` adoption of a vehicle lacking ECS Component `0x0C` (see [`qa/LOCAL_BETA3_LIVE.md`](LOCAL_BETA3_LIVE.md)). Remediation proceeds in an isolated `2.0.0-beta.3.1` hotfix workspace without touching this baseline.
