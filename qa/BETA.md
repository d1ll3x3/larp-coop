# Beta.1 validation record

> Current candidate tree is **`2.0.0-beta.1` (local Beta.1 candidate — all offline, 30-min soak, packaging, and Wine checks complete; live real-game visual, 2-mission, and real-save validation pending; not published)**.
> This record strictly separates automated offline/loopback verification (see also [`qa/BETA_NETWORK_RESULTS.md`](BETA_NETWORK_RESULTS.md)) from unexecuted live in-game checks and preserves prior `alpha.57`, `alpha.56`, and `alpha.55` records below.

---

## `2.0.0-beta.1` candidate verification evidence (current working tree, offline)

| Scope | Evidence (`2.0.0-beta.1`) | Still open / pending |
|---|---|---|
| Version, lockfile & ABI alignment | Root `Cargo.toml` and all **6 local workspace entries** in `Cargo.lock` (`coop-proto`, `coop-ipc`, `coop-server`, `coop-client`, `coop-launcher`, `larp-coop-dll`) set to `2.0.0-beta.1`. Wire protocol **`v26`**, shared-memory IPC **`v25` (`MAGIC = "LARPC25\0"`, `FILE_SIZE = 74_816` B)** with Rev 2 CAS-bound `StoryCmdEvent` (`attempt_seq`, `expected_revision`). Packaged binaries confirmed: `dist/linux/coop-client 2.0.0-beta.1`, `dist/linux/coop-server 2.0.0-beta.1`, and `LARP_COOP_VER=2.0.0-beta.1` embedded in `dist/shared/larp_coop.dll`. | Candidate stays local (not published) until live real-game gates pass. |
| Full Rust workspace tests (offline, post-fix) | `cargo test --locked --offline --workspace --no-fail-fast` (`qa/BETA_NETWORK_RESULTS.md`): **570 passed, 0 failed, 1 ignored** (`1m07s`). Breakdown: `coop-client` **44** (`13` lib, `7` bin, `4` `cli_secret_stdin`, `3` `client_server`, `2` `phase23`, `2` `phase4`, `7` `qa_peer`, `6` `session_link`), `coop-ipc` **10** (`6` lib, `4` `ipc`), `coop-launcher` **70** (+1 ignored; `verify_local_campaign_copies` passed separately read-only **1/1** with `38` host + `46` guest files unchanged), `coop-proto` **64** (`53` lib, `11` `locomotion_audit`), `coop-server` **87** (`83` lib, `1` `cli`, `3` `save_sync_e2e`), `larp-coop-dll` **295** (`288` lib + `4` `ambient_audit` + `3` `phase4`, including all 4 DLL review fixes: exact-once `CheckpointRetryRegroup` across `PendingOutcome`/`Cutscene`/`Paused`, silent historical outcome baseline on late Guest join, honest `QUEUE FULL` handling on full SPSC queue with zero premature menu toast, and live F1 waypoint evaluation without 500 ms lag). | Live in-game execution, visual rendering, F1 HUD in-world, and real-save reload/restore + native Windows NTFS check (`qa/SAVE_HANDOFF.md`). |
| Clean 30-minute simulated link soak (`Soak #2`) | `COOP_LINK_SOAK_SECS=1800 cargo test --locked --offline -p coop-client --test session_link -- --test-threads=1` (`qa/BETA_NETWORK_RESULTS.md`, zero overlap): **6 passed, 0 failed, 0 ignored** in **`1863.05 s`** (`31m03s`). Also verified `10/10` consecutive stress passes on `free_roam_handoff_borders_split_pause_reconnect_and_multipart_look` (`1m58s`). | Headless simulated link only; live desktop visual session remains pending. |
| Packaged `dist/linux/` `qa_peer` check | `COOP_QA_USE_DIST=1 cargo test --locked --offline -p coop-client --test qa_peer mirror_host_receives_active_population_over_real_localhost_bridge` (`qa/BETA_NETWORK_RESULTS.md`): **1 passed, 0 failed** (`2.99 s`) directly against packaged `2.0.0-beta.1` `dist/linux/` binaries. | Live game mirror-host visual pass (`qa/LIVE_CHECK.md`). |
| Strict Clippy (Linux + Windows MSVC) | `cargo clippy --locked --offline --workspace --all-targets -- -D warnings`: **PASS (0 warnings, 0 errors)**. `MSVC_SYSROOT=... cargo clippy --locked --offline --target x86_64-pc-windows-msvc --workspace --all-targets -- -D warnings`: **PASS (0 warnings, 0 errors)** across all 6 crates including `tests/load_dll.rs`. | — |
| Python QA & real-binary integration | `python3 -I -m unittest discover -s qa -v`: **68 passed, 0 failed, 0 skipped** (`46.79–47.0 s`). Verifies IPC `v25` (`LARPC25`, `25`, `74_816` B), `"story"` JSON schema, `movement-matrix` telemetry, secret hygiene, and preflight rejection of non-`Idle` `story` phases (`Active` / `PendingOutcome`). | Network/IPC telemetry only (`attach_state == None`); live GPU visual verification remains open. |
| Local packaging, reproducibility & isolated Wine | `./package-all.sh`: **BUILD OK** (Linux + Windows), **PACKAGE: OK** (`dist/larp-coop-windows-x86_64.zip` 11 files, `dist/larp-coop-linux-x86_64.tar.gz` 12 files with corrected `Launch Game` wording in `README-LINUX.md`, exact byte-for-byte equality confirmed across all **7 binaries + Windows `.zip`** on repack, DLL SHA-256 `f628d37901b9d239...` with `LARP_COOP_VER=2.0.0-beta.1`, zero saves/configs/logs/personal paths in either archive, extracted Linux 2-client smoke verified `LARPC25` / `v25` / `74_816` B / `"story"`). `sha256sum -c dist/PACKAGES-SHA256SUMS.txt`: **9/9 OK**. `./test-wine.sh` (isolated `target/wineprefix`, `wine-11.23`): **WINE: PASS** (`15 s`) — **376/376** Windows tests (`coop-ipc` 10, `coop-proto` 64, `larp-coop-dll` 302 including `load_dll` asserting `LARPC25`/`25`/`74_816` B + VEH guard armed), Linux<->Wine IPC `v25` (`74_816` B + `"story"`) interop, and extracted `join-secondary.bat` smoke (`74_816` B). | Live game execution on desktop Linux/Proton and native Windows; keep unpublished until live gates pass. Distribute only the `.zip`/`.tar.gz` archives (never a developer's loose `dist/linux/` working dir). |

---

## Known `2.0.0-beta.1` limits (explicit)

1. **No live visual validation on `2.0.0-beta.1` yet:** all evidence above is automated offline/loopback only. Rendered animation, traffic/pedestrian visuals, vehicle damage, HUD legibility, and real-game attach remain pending.
2. **Option B Story Co-op safe degradation:** each game still runs its own local story scripts. There is no automatic objective discovery, automatic checkpoint detection, automatic victory/failure inference, or live cash/inventory/story-global mutation.
   - Falling `IN_MISSION` always enters neutral `PendingOutcome` until the single Primary Host confirms `DONE`, `RETRY`, or `ABANDON` manually in F1 (or starts another mission).
   - Host objective markers (`OBJ:<MARK>`) are sourced strictly from the Host's active map waypoint; coordinates are never guessed.
   - F1 confirmations update co-op session state only and **never** write or claim a disk save.
3. **Real campaign save-sync reload still pending:** loopback Launcher <-> Server save-sync E2E passed on synthetic temporary trees (`qa/SAVE_HANDOFF.md` §6), and read-only fixture checks passed prior to `alpha.57`, but live in-game save -> exit -> reload -> restore on an isolated campaign copy and native Windows NTFS reparse-point/junction tests remain open.
4. **Unpublished local candidate awaiting real-game gates:** all automated offline checks (`570/570` workspace, `6/6` 30-min soak `1863.05 s`, `68/68` Python QA, `PACKAGE: OK`, `9/9` SHA-256, `WINE: PASS` `376/376`) are complete, but `2.0.0-beta.1` remains local and unpublished until live real-game visual, 2-mission, and real-save gates pass.

---

## One-game QA (1 live instance + temporary bot)

Use a private localhost session with **one running game in free roam** (on an isolated campaign copy — never on your main save) and a fresh, separate temp IPC for the bot. Follow [`qa/LIVE_CHECK.md`](LIVE_CHECK.md) for desktop GPU/volume preconditions, shared Linux `ipc_path` alignment, and live checklists, plus [`qa/FREE_ROAM_QA.md`](FREE_ROAM_QA.md) for full options.

After `2.0.0-beta.1` is packaged into `dist/linux/` (or pass `--client target/debug/coop-client` for local pre-package testing), run from the repository root with `python3 -I`:

### Primary live game + temporary secondary bot (`movement-matrix`, `standin-combat`, `follow-owner`)

```sh
# 1. Dry-run preflight & plan check (does not spawn the bot):
python3 -I qa/run_free_roam_bot.py --game-ipc "$GAME_IPC" --secret-file "$SECRET_FILE" \
  --scenario movement-matrix --duration 36 --dry-run

# 2. On-foot locomotion & transition matrix (unarmed):
python3 -I qa/run_free_roam_bot.py --game-ipc "$GAME_IPC" --secret-file "$SECRET_FILE" \
  --scenario movement-matrix --duration 36

# 3. Shared vehicle, damage/repair, exit & combat stand-in:
python3 -I qa/run_free_roam_bot.py --game-ipc "$GAME_IPC" --secret-file "$SECRET_FILE" \
  --scenario standin-combat --duration 36

# 4. Sustained follow & stability check:
python3 -I qa/run_free_roam_bot.py --game-ipc "$GAME_IPC" --secret-file "$SECRET_FILE" \
  --scenario follow-owner --duration 1800
```

### Secondary live game + temporary primary bot (`mirror-host`)

Start the live game explicitly with `--role secondary` (or `role=secondary` in `larp-coop-launcher.ini`), then attach a temporary Primary bot:

```sh
python3 -I qa/run_free_roam_bot.py --game-ipc "$GAME_IPC" --secret-file "$SECRET_FILE" \
  --scenario mirror-host --duration 36
```

Direct observer invocation (when driving an already-connected separate `$BOT_IPC` manually):

```sh
python3 -I qa/one_game.py --game "$GAME_IPC" --peer "$BOT_IPC" --scenario movement-matrix --duration 36
python3 -I qa/one_game.py --game "$GAME_IPC" --peer "$BOT_IPC" --scenario standin-combat --duration 36
python3 -I qa/one_game.py --game "$GAME_IPC" --peer "$BOT_IPC" --scenario mirror-host --duration 36
```

Note: both `run_free_roam_bot.py` and `one_game.py` refuse to attach while `in_mission`, `in_cutscene`, or authoritative `story.phase != "Idle"` (e.g. `PendingOutcome`). Confirm visually that on-foot stops/crouches/jumps/exits feel smooth, shared vehicle damage clears on repair, traffic stays visible, and ambient sweeper counts stay bounded (`qa/AMBIENT_REVIEW.md`).

---

## Two-mission Story Co-op guide (Stage 0 probe + F1 manual confirmation)

See [`qa/STORY_PROBE.md`](STORY_PROBE.md), [`qa/STORY_CONTRACT.md`](STORY_CONTRACT.md), and [`qa/LIVE_CHECK.md`](LIVE_CHECK.md) (Sections 0 & 2) for the exact log format, contract invariants, and 1-instance vs. 2-player boundaries. Do **not** run `qa/run_free_roam_bot.py` during missions (it intentionally refuses non-`Idle` story phases). Run on an **isolated test campaign copy** either solo on the Primary Host (validating Host lifecycle, Stage 0 `story-probe[...]` telemetry, ally classification, and F1 commands via `inspect`) or with two real players (also validating Guest Story HUD cards, radar/3D objective markers, voluntary regroup, and mirrored ally combat):

1. **Enable optional Stage 0 observational logging (Host, read-only, off by default):**
   - Set `LARP_COOP_STORY_PROBE=1` (or `COOP_STORY_PROBE=1` on Windows `launch.ps1`) in the game environment before launching.
   - Verify no gameplay behavior changes when enabled; log lines appear in `larp-coop.log` as `story-probe[...]: ...`.
2. **Mission 1 — Active play, ally protection & Host waypoint objective:**
   - Primary Host starts Mission 1. Verify `coop-client inspect --ipc "$IPC" --once --json` shows `story.phase == "Active"`, `mission_seq == 1`, `attempt_seq == 1`.
   - Confirm friendly blipped mission allies (including allies shooting enemies) are **never** classified hostile and never attack the Guest.
   - Host places a map waypoint and presses F1 -> `OBJ:<MARK>` (toast `OBJ SET`). Verify Guest sees the objective radar marker and 3D `OBJ <d>M` badge; test `OBJ:<CLEAR>` (`OBJ CLEAR`).
   - Verify Guest F1 shows read-only story status (`HOST ONLY` if attempted) and voluntary regroup stays safe (never auto-warps, never disrupts cutscenes).
3. **Mission 1 — Checkpoint retry & neutral `PendingOutcome`:**
   - Trigger a mission failure / checkpoint retry. Verify falling `IN_MISSION` enters `PendingOutcome` (neutral waiting HUD — **never** shows victory or save claims).
   - Host opens F1 -> `STORY:<RETRY>` (toast `RETRY OK`). Verify `attempt_seq` increments (`1 -> 2`), double-clicks cannot jump `attempt_seq` twice (Rev 2 CAS), and Guest gets a voluntary regroup hint when far away.
   - Complete Mission 1 so `IN_MISSION` drops to `0` (`PendingOutcome`), then Host confirms `STORY:<DONE>` (`DONE OK`; or `STORY:<ABORT>` -> `ABANDONED`). Verify both sides return cleanly to `Idle` and Guest sees the timed outcome banner once.
4. **Mission 2 — Generality check:**
   - Without restarting the server, Host starts a **second, different mission**.
   - Verify `mission_seq` advances (`1 -> 2`), `attempt_seq` resets to `1`, `last_outcome` clears, objective marking/clearing and manual confirmation repeat identically, and free-roam Phase 4 activities work again once back in `Idle`.

---

## Real campaign save-sync check (PENDING)

Automated loopback save-sync E2E passed on synthetic temporary trees (`qa/SAVE_HANDOFF.md` §6), but **real-game verification remains open**. Perform ONLY on an **isolated copy** of the campaign (never on your only solo save):

1. Back up both Host and Guest test save trees externally and record `sha256sum` before starting.
2. Run a real 2-player session with **Auto-sync Host Save on Launch** (`auto_sync_save=true`) enabled on the Guest (**Connect to Server**): verify Guest receives the Host campaign while keeping `SettingsProfileSettings~*` untouched, and verify the scoped backup + sync marker exist cleanly beside the Guest save directory.
3. Host advances progress, saves in-game, exits cleanly; verify Guest auto-restores its original solo campaign + settings cleanly (byte-for-byte match against pre-session backup).
4. Re-join for Session 2, reload the updated Host campaign in-game, verify progress matches, then exit cleanly and verify Guest restore again.
5. On native Windows NTFS, confirm reparse-point/junction guards and case-insensitive `SettingsProfileSettings~*` preservation behave cleanly (`qa/SAVE_HANDOFF.md` §5 & §6).

> **Recovery safety rule:** If a save swap is ever interrupted, preserve `<name>.sync-previous` and `<name>.sync-stage` alongside the active save directory and inspect both before manual recovery. Never launch the game with a missing active save directory and never delete the only valid copy.

---

## Release gates (before publishing `2.0.0-beta.1`)

1. ~~Automated offline suite, 30-minute simulated soak, packaging, checksums & Wine~~ — **COMPLETE** (`570/570` workspace, `6/6` 30-min soak `1863.05 s`, `COOP_QA_USE_DIST=1` `qa_peer` PASS, `68/68` Python QA, `PACKAGE: OK`, `9/9` SHA-256 `OK`, `WINE: PASS` `376/376`).
2. Complete live 1-instance + bot visual checks (`movement-matrix`, `standin-combat`, `mirror-host`, ambient sweeper behavior, and real-game stability/RTT session).
3. Complete the 2-mission live Story Co-op trial with `LARP_COOP_STORY_PROBE=1` (solo Primary Host log & F1 capture + 2-player Guest HUD, radar/3D objective, voluntary regroup, and mirrored ally combat confirmation).
4. Complete the live real-save sync, reload, and Guest restore test on an isolated campaign copy (plus native Windows NTFS check).

---

## Historical results (earlier builds — not current `2.0.0-beta.1` proof)

### Alpha.57 verification evidence (superseded by `2.0.0-beta.1` candidate)

| Scope | Historical evidence (`alpha.57`) | Notes |
|---|---|---|
| Build, packaging & Wine (`alpha.57`) | **BUILD OK** (Linux + Windows), **PACKAGE OK** (extracted 2-client IPC v24 smoke + `9/9` SHA-256 hashes), **WINE PASS** (Windows DLL + `.bat` package). | Must be re-run for `2.0.0-beta.1` (IPC v25 `LARPC25`, `74_816` B, protocol v26) once network stability is confirmed. |
| Rust workspace tests (`alpha.57`) | `534 passed, 0 failed, 1 ignored` (`coop-client` 40, `coop-ipc` 9, `coop-launcher` 67 + 1 ignored, `coop-proto` 62, `coop-server` 79, `larp-coop-dll` 277) + separate `5/5` `ambient_audit` + `verify_local_campaign_copies` (`38` & `46` original fixture files unchanged); Clippy **PASS (0 warnings)**. | Superseded by `2.0.0-beta.1` offline runs above (including Option A ambient fixes, real loopback save-sync E2E, and Option B Story Co-op). |
| 30-minute simulated link soak (`alpha.57`) | `COOP_LINK_SOAK_SECS=1800 cargo test --locked --offline -p coop-client --test session_link -- --test-threads=1`: **5 passed, 0 failed, `1858.47 s`**. | Headless simulated link only; live visual session remains open. |
| Python QA (`alpha.57`) | **68 passed, 0 failed, 0 skipped** (`46.93 s`) against rebuilt `dist/linux/` & `target/debug/` `alpha.57`. | Superseded by `2.0.0-beta.1` Python QA (`68/68` verifying `LARPC25` / `v25` / `74_816` B / `"story"` on `target/debug/`). |

### Alpha.56 verification evidence (historical)

| Scope | Historical evidence (`alpha.56`) | Notes |
|---|---|---|
| Rust workspace tests | **487 passed, 0 failed, 1 ignored**; Clippy **PASS (0 warnings)**. | Superseded by `alpha.57` and `2.0.0-beta.1`. |
| Simulated soaks (`alpha.56`) | Post-network-hardening 30-min soak: **5 passed, 0 failed, `1849.84 s`**. | Superseded by `alpha.57` soak (`1858.47 s`). |
| Python QA, Packaging & Wine (`alpha.56`) | **59/59** -> **63/63** Python QA, **PACKAGE OK**, **WINE OK**. | Superseded by `alpha.57` and `2.0.0-beta.1`. |

### Alpha.55 candidate baseline (historical)

| Scope | Historical evidence (`alpha.55`) | Notes |
|---|---|---|
| Rust workspace, QA peer, saves, packaging | 425 passed (8 socket tests blocked by env permissions); Clippy PASS; initial QA peer, temporary save tests, and archive layout checks. | Superseded by `alpha.56`, `alpha.57`, and `2.0.0-beta.1`. |
