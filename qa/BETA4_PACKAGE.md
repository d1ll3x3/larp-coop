# Beta.4 Release Package & Artifact Verification Report (`qa/BETA4_PACKAGE.md`)

> **Release Candidate:** `2.0.0-beta.4` (local `beta4` branch artifacts in `dist/`; **not installed, committed, or published**)
> **Protocol Contract:** **Wire `v29`** (`coop_proto::VERSION = 29`) + **IPC `v28`** (`LARPC28\0`, `coop_ipc::VERSION = 28`, `309_952` bytes unchanged)
> **Build Parameters:** `CARGO_INCREMENTAL=0`, `CARGO_BUILD_JOBS=4`, `--offline --locked`, `rustc 1.98.1`, deterministic packaging (`SOURCE_DATE_EPOCH`, static CRT, `/Brepro`, `/DEBUG:NONE`, remapped paths)
> **Target Binary:** Build `1.0.2.1` (BLAKE3 `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`), `316` verified native commands

---

## 1. Packaged Artifacts & Verified SHA-256 Checksums (`9/9 OK`)

Verified via `sha256sum -c dist/PACKAGES-SHA256SUMS.txt` and per-archive internal `SHA256SUMS.txt`:

| Artifact | Size (bytes) | Type | SHA-256 |
|---|---:|---|---|
| `dist/larp-coop-windows-x86_64.zip` | `6,180,853` | Reproducible ZIP (12 entries, CRLF text/bat) | `6e185c7b40d6d7f114bf1ca9a742a3636ec4e0ec30e107fd8a694f3f11e32139` |
| `dist/larp-coop-linux-x86_64.tar.gz` | `6,999,668` | Reproducible tar.gz (`uid/gid 0`, `0755` execs) | `2bedd8ee5b339290ebec464e241807ac51104e49110e729e28d7a8662002e48f` |
| `dist/shared/larp_coop.dll` | `1,812,480` | PE32+ x86-64 DLL (identical in both archives) | `a2ff41cdeed48897b48ee66a2a9bba87c04a65cd62e7604e1af889f41cd370c2` |
| `dist/windows/coop-server.exe` | `1,847,296` | PE32+ x86-64 console (`2.0.0-beta.4`) | `2b4ca7774b84404392a995f64f881df74e2c8f66addbe446bb8415151fdd7b69` |
| `dist/windows/coop-client.exe` | `1,784,832` | PE32+ x86-64 console (`2.0.0-beta.4`) | `86d6739b0c4bfd89892dedc7a1a3b161dc977372ad84df5e98b1404b0be008d9` |
| `dist/windows/coop-launcher.exe` | `8,605,696` | PE32+ x86-64 GUI (`2.0.0-beta.4`) | `d9d29ddec6fe4cca23262d7282da01c8c80882cdf70d928e5f31cb7fe5d8ccdc` |
| `dist/linux/coop-server` | `1,760,248` | ELF64 PIE x86-64 stripped (`2.0.0-beta.4`) | `d56709d9841d024ba42185ea109d5e01b8ab4e07c0ba499c76ce674bf3a33f63` |
| `dist/linux/coop-client` | `1,687,704` | ELF64 PIE x86-64 stripped (`2.0.0-beta.4`) | `317b782c31d45eb1ab493a95a8947fa33f422c165570e6521d83c9ff9b1725e3` |
| `dist/linux/coop-launcher` | `10,920,776` | ELF64 PIE x86-64 stripped (`2.0.0-beta.4`) | `d65c62365f8aedf58836fd53379e3601e95494c2555baf33a2ed31d4ec9397e4` |

---

## 2. Binary Hygiene, Static CRT & Zero-Leak Verification

- **DLL import isolation (`llvm-objdump -p dist/shared/larp_coop.dll`):** imports strictly `advapi32.dll`, `api-ms-win-core-synch-l1-2-0.dll`, `bcryptprimitives.dll`, `kernel32.dll`, `ntdll.dll`; exports `DllMain`; **0 network, 0 GPU, and 0 dynamic VC++ runtime dependencies**.
- **Windows executables static CRT check:** `coop-server.exe`, `coop-client.exe`, and `coop-launcher.exe` all link statically against the CRT (`0` `vcruntime` / `api-ms-win-crt-*` imports).
- **Archive purity:** exact file sets verified (`0` extra/missing files; `0` backups, `.ini`, logs, or private files included; `tar` `uid=0/gid=0`, `zip` CRC + CRLF checks passed).
- **Zero-Leak scan (binaries + source/docs):** `strings -a` across all 7 release binaries and `rg` across all modified source/scripts/docs returned **0 host paths, 0 usernames, 0 sysroot paths, and 0 third-party title/IP strings**.

---

## 3. Offline Automated & Isolated Artifact Smoke Verification (No Game Launched)

| Suite / Check | Result | Scope & Key Evidence |
|---|---|---|
| **Workspace Clippy (Linux, `--all-targets`)** | **PASS (0 warnings)** | All 6 crates (`coop-ipc`, `coop-proto`, `coop-server`, `coop-client`, `larp-coop-dll`, `coop-launcher`) clean with `-D warnings`. |
| **Cross-Target Clippy (Windows MSVC, `--tests`)** | **PASS (0 warnings)** | Full `#[cfg(windows)]` runtime and tests (`coop-proto`, `coop-ipc`, `larp-coop-dll`) clean with `-D warnings`. |
| **Linux Rust Unit & E2E Suites (Engine lane)** | **699 passed, 0 failed** (1 ignored local-save fixture; `cli_secret_stdin` run `--test-threads=1` pre-fix) | `coop-ipc` `12`, `coop-proto` `81` (`lib` `62`, `anim_sync` `8`, `locomotion_audit` `11`), `coop-server` `112` (`lib` `107`, `cli` `2`, `save_sync_e2e` `3`), `larp-coop-dll` `352` (`lib` `339` incl. 4 new door/world hardening regressions, `ambient_audit` `4`, `full_pop_engine` `6`, `phase4` `3`), `coop-launcher` `77`, `coop-client` `65` (`lib/bins` `29`, `anim_network` `7`, `beta4_world_network` `3`, `cli_secret_stdin` `4`, `full_pop_network` `6`, `full_pop_replay` `2`, `qa_peer` `8`, `session_link` `6`). Remaining `8` `coop-client` integration tests (`client_server` `3`, `combined_mission_police` `1`, `phase23` `2`, `phase4` `2`, with `phase4.rs` already fixed and verified `5/5` consecutive passes by World — `707` workspace-wide total), Python QA, and the 30-min soak are tracked on the World lane. |
| **Linux Packaging & Extracted Smoke (`./package-all.sh`)** | **`PACKAGE: OK`** | Rebuilt after DLL door/world fixes + updated `coop-server`: `sha256sum -c` `9/9 OK`; `dist/linux/coop-{server,client,launcher}` report `2.0.0-beta.4`; extracted `coop-server` + 2 `coop-client` instances connected and verified `LARPC28` (`v28`, `309_952` B). |
| **Windows Wine Suite (`./test-wine.sh`, `wine-11.23`, isolated `target/wineprefix`)** | **`WINE: PASS`** | `453/453` Windows unit & integration tests PASS under Wine (`coop-ipc` `12`, `coop-proto` `81`, `larp-coop-dll` `360` incl. `load_dll` `LoadLibraryW` VEH Crash Guard, `win::world::tests` `clear_owner_state`/`release_all`, and `LARPC28`); Linux <-> Wine cross-boundary `IPC v28` (`MapViewOfFile` <-> `mmap`) + `Wire v29` `10/10` checks PASS; extracted `dist/larp-coop-windows-x86_64.zip` `join-secondary.bat` smoke PASS. |
| **Python QA & 30-min Soak (delegated to World lane)** | **Pending World handoff** | Intentionally not launched from the Engine lane on this rebuild so World's 30-min soak runs with zero CPU contention; World owns Python QA re-verification against the rebuilt `dist/` artifacts (prior pre-rebuild pass was `88/88`). |

---

## 4. Explicit Beta.4 Limitations & Boundaries

- **Offline verification boundary:** All checks above ran strictly offline without launching the game, connecting to port `27060`, touching user saves/INI, or installing `larp_coop.dll`. Live two-player desktop validation of Beta.4 features (world adoption release, warm ramp, lights/indicators/horn/burnout, open doors & door locks, cabin seat shuffle, action mode, natural wanted clear) awaits user testing.
- **Explicitly blocked features (zero dead fields, exact `1.0.2.1` evidence in [`qa/BETA4_ENGINE.md`](BETA4_ENGINE.md)):**
  - **Per-vehicle radio sync:** no Tier-1 setter native on arbitrary remote vehicles in build `1.0.2.1`.
  - **Vehicle trim preset hash sync:** full fitted recipe sync (`VEH_LOOK_FULL`, 192 recipes) is active, while a separate preset hash requires a verified read-only preset getter + `VehLookSlot` field (`GET_VEHICLE_COLOURS` reads entity bounds in `1.0.2.1`).
  - **Cover actions, cowering & parachute:** build `1.0.2.1` cover-action/cowering predicates are compiled-out `return 0` stubs and `TASK_PARACHUTE` is absent.
- **Engine hard ceilings preserved:** `VEHICLE_SCRIPT_COUNT < 101` (`<= 80` free roam / `<= 70` mission reserved for mirrors), `MAX_INFLIGHT_MODELS = 2`, `PENDING_VEH_GUARD = 60`, `PED_POOL < 75%`, `VEHICLE_POOL < 75%`.
- **Test-only follow-up (`crates/coop-client/tests/cli_secret_stdin.rs`, zero production edits):**
  - Previously, `secret_stdin_authenticates_against_local_server_when_udp_is_permitted` probed `UdpSocket::bind("127.0.0.1:0")`, dropped the probe socket, and immediately rebound via `Server::bind`. Under parallel `cargo test`, concurrent sibling `Command::new` subprocess forks could briefly hold the inherited fd before `exec` (`O_CLOEXEC`), triggering transient `EADDRINUSE (os error 98)` (while sequential `--test-threads=1` passed `4/4` in `0.07 s`).
  - Fixed in `crates/coop-client/tests/cli_secret_stdin.rs` alone (no production code changes; release binaries in `dist/` are unaffected): the test now binds `UdpSocket::bind("127.0.0.1:0")` once, sets it non-blocking, reads the OS-assigned `local_addr().port()`, and passes that live socket directly to `Server::with_transport(&cfg, socket, local)` (matching `Server::bind` internally without dropping and rebinding, with all CLI/IPC/secret assertions unchanged). Compilation and parallel `cargo test` re-verification of this test-only edit are **pending post-soak signal** once World's 30-min soak finishes.
- **Backward compatibility:** `Wire v29` rejects `v28` peers cleanly (`OpenError::Version(28)` / `RefuseReason::BadVersion`), and `IPC v28` (`LARPC28\0`) rejects stale `Beta.3.1` (`LARPC27\0`) DLLs cleanly so players must update `mods/larp_coop.dll` alongside the client/launcher.

---

## 5. 2-Minute In-Game Verification Checklist (When Ready to Test Locally)

1. **Install/Run Isolated Beta.4 Bundle:** Verify launcher shows `2.0.0-beta.4`, `mods/larp_coop.dll` matches SHA-256 `a2ff41cdeed48897...`, and `check-status` reports `LARPC28` (`version: 28`, `struct_size: 309952`).
2. **Vehicle Visuals, Open Doors & Safe Locks:** In a shared car (ideally at dusk/night), toggle low/high beams, turn signals/hazards, hold & release horn, do a short burnout on asphalt, open/close hood or trunk, and lock/unlock a parked car. Confirm the peer mirrors every visual/door state (`veh_vis > 0`, `doors(op=...)` in `sync_diag`), that boarding never slams doors (`hold_def`), and that a seated local player can **always** exit freely.
3. **Interior Seat Shuffle & World Adoption:** Slide from passenger seat (`0`) to driver seat (`-1`) inside a shared car (`seat_shuf > 0`), then enter a dense `PopProfile::Full` street as Mirror (`40+` vehicles) and transition to Owner — confirm `script_veh` drains back toward baseline and traffic/police resume naturally.
4. **Wanted Clear & Log Hygiene:** Trigger wanted stars and escape naturally; confirm `larp-coop.log` shows `sync_diag` and `sweep_totals`, `0` crashes, and no spurious `larp-coop-hang.log` entries during loading/pause.
