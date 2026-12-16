# Live Visual & Single-Instance Launcher Test Guide (`2.0.0-beta.3` — Packaged Local Beta)

Operational guide and pre-flight checklist for testing the packaged **`2.0.0-beta.3`** build (protocol `v28`, IPC `v27` / `LARPC27`, `309_952` B; Full shared-zone world population `PopProfile::Full = 4` default for new sessions + read-only legacy `.ini` preservation + 640p/768v full-pool census separated from verified physical engine limits; native 4-layer Option B animation sync & `LCRBOT01..06` preserved; **packaged locally and verified, not published**) on a desktop session, covering:
- what can be validated with **one live game + the free-roam / `anim-matrix` QA bots** (and built-in `TestBot`),
- how to record **two real story missions on a single Primary Host instance** (without touching or disabling the free-roam script's mission protections),
- what strictly requires a **second real player** (including live 2-player dense Full-population Mirror visual check),
- safe use of an **isolated campaign save copy**, and
- **non-destructive rollback** to preserved `2.0.0-beta.2` (`dist/backup-beta2/`), `2.0.0-beta.1` (`dist/backup-beta1/`), or `alpha.56`/`alpha.57` without losing saves, recordings, or configuration.

> **Package Status Notice:** **Final `2.0.0-beta.3` local packages (`dist/larp-coop-windows-x86_64.zip` and `dist/larp-coop-linux-x86_64.tar.gz`) are built and verified (`649/649` workspace E2E, `30`-min `0 / 67,800` soak, `180 s` Full `140/72` WAN soak, `79/79` Python QA, `PACKAGE: OK`, `WINE: PASS`, extracted release Full-population QA `3/3 PASS`, `sha256sum -c`: `9/9 OK`; not published).** Both `2.0.0-beta.2` (`dist/backup-beta2/`, DLL SHA-256 `6d4763a55576affb...`) and `2.0.0-beta.1` (`dist/backup-beta1/`, DLL SHA-256 `f628d37901b9d239...`) release artefacts remain preserved intact (see [`qa/BETA3.md`](BETA3.md), [`qa/BETA3_NETWORK.md`](BETA3_NETWORK.md), [`qa/BETA2.md`](BETA2.md), [`qa/BETA2_NETWORK.md`](BETA2_NETWORK.md), and historical [`qa/BETA.md`](BETA.md)). Existing user `larp-coop-launcher.ini` files are read strictly read-only — if your `.ini` holds a legacy capped profile (`light`/`medium`/`heavy`), `coop-launcher` preserves it and shows **`Legacy .ini cap (<name>)`** + the green **`Switch to Full`** button on the **Play** tab (**World Start -> Population**).

---

## 0. What Can Be Tested With 1 Instance vs. 2 Players

`qa/run_free_roam_bot.py` and `qa/one_game.py` **intentionally refuse** to attach during active missions, cutscenes, or any non-`Idle` authoritative story phase (`Active`, `Cutscene`, `Paused`, `PendingOutcome`). **Never disable those guards** — use the right test mode for each goal:

| Test Scope | Setup Required | Exact Tooling | What It Validates |
| --- | --- | --- | --- |
| **A. Free Roam, Full-Population Telemetry & Layered Animation (1 game + built-in `TestBot` `LCRBOT06` / temporary QA bot)** | **1 live game in free roam** (`in_mission: false`, `in_cutscene: false`, `story.phase: "Idle"`) | `coop-launcher` (**Host Server + Play**, `pop_profile = full` + **Test Bot** `Record My Run` / `Replay Loop` `LCRBOT06`) and/or `python3 -I qa/run_free_roam_bot.py` / `coop-client bridge qa-peer --scenario anim-matrix` | Full-pool Owner census (`reg=elig` without profile caps or artificial density reduction), `ScriptVeh X/100` & `Pending` telemetry, self-recorded 1-instance Option B 4-layer playback (`LCRBOT06`) + untouched legacy `LCRBOT01..05` Fallback A, `movement-matrix`, `standin-combat`, `anim-matrix`, `LARP_COOP_ANIM_V2=0` Beta.1 fallback parity, sustained follow (`follow-owner`), Mirror-mode world traffic & wanted cycle (`mirror-host` with `role=secondary`), ambient sweeper/pool health in `larp-coop.log`, IPC v27 (`LARPC27`, `309_952` B). |
| **B. Two Story Missions on Primary Host (1 game solo — NO free-roam bot)** | **1 live Primary Host game** on an **isolated save copy** | `LARP_COOP_STORY_PROBE=1 ./coop-launcher` (**Host Server + Play**, `role = primary`) + `./coop-client inspect` | Full Host-side Option B Story lifecycle across Mission 1 and Mission 2 (`Idle -> Active / Cutscene / Paused -> PendingOutcome -> Idle`, `mission_seq` `1 -> 2`, `attempt_seq`), Host F1 rows 12–13 (`STORY:<DONE|RETRY|ABORT>`, `OBJ:<MARK|CLEAR>`), immediate live map waypoint marking, Stage 0 read-only `story-probe[...]` telemetry, and Host-side friendly blipped ally classification (`mped`, `ally_cb`, `peds=[...]`). Optionally add a headless passive secondary `coop-client --secret-stdin --fake-pos 0,0,0` to confirm wire/IPC replication of `"story"` (telemetry only — not visual). |
| **C. Guest Story Visuals, Mirror Combat & Real Save Sync** | **2 real players (2 live game instances)** on isolated save copies | Primary Host `coop-launcher` + Secondary Guest `coop-launcher` (**Connect to Server**) | Guest Story HUD cards (`HOST IN MISSION`, `MISSION OBJ <d>M` + radar blip + 3D `OBJ <d>M` badge, `HOST IN CUTSCENE`, `PENDING HOST CONFIRM`, `RETRY ATTEMPT N / F1 REGROUP`, timed `OutcomeBanner`), Guest voluntary F1 regroup (including full mission-vehicle roadside fallback), Guest-side `MISSION_FRIENDLY` ally non-aggression & hit blocking, and real 2-player campaign save sync (`Auto-sync Host Save on Launch` -> Host save -> exit -> Guest auto-restore -> Session 2 reload). |

---

## 1. Quick Start for Launcher Users (`coop-launcher`, ~5 Minutes)

Always extract from a clean archive (`larp-coop-linux-x86_64.tar.gz` or `larp-coop-windows-x86_64.zip`). Never share or install from a developer's loose working `dist/linux/` directory (which may hold local logs or a personal `larp-coop-launcher.ini`). Both official archives are verified free of campaign saves, `.ini` configs, logs, and personal paths.

1. **Extract and verify the packaged `2.0.0-beta.3` archive:**
   - Extract `larp-coop-linux-x86_64.tar.gz` (Linux) or `larp-coop-windows-x86_64.zip` (Windows) into its own clean folder.
   - Inside that extracted folder, run `sha256sum -c SHA256SUMS.txt` (all 4 hashes must report `OK`), and on Linux confirm `./coop-client --version` prints `coop-client 2.0.0-beta.3`.
2. **Back up your campaign & use an isolated save copy (non-destructive):**
   - Back up your campaign save directory externally (`data/<title-id>/saves`, plus `vodka/data/<title-id>/saves` if separate) and record `sha256sum` before launching.
   - To keep live gameplay autosaves completely off your main campaign on Linux, copy `<game-folder>/data` to an isolated temporary folder (e.g. `<isolated-data-copy>`) and launch `coop-launcher` with `LARP_DATA_DIR=<isolated-data-copy> ./coop-launcher` (inherited by `play.sh` when **Launch Game** runs). Note: `coop-launcher` still passes `<game-folder>/data/<title-id>/saves` read-only to `coop-server --save-dir`, which never modifies the Host's saves.
3. **Preserve prior DLL & install `2.0.0-beta.3` via `coop-launcher`:**
   - Ensure no previous `larp.exe`, `vodka.exe`, `coop-server`, or `coop-client` is running.
   - Preserve any existing `larp_coop.dll` in `<active-mods-dir>/` under a non-`.dll` name (for example `larp_coop.dll.beta2.bak`).
   - Open `coop-launcher`, go to **Settings -> Game Folder & Mod DLL**, set `<game-folder>` (or click **Auto-detect** / **Recheck**), verify the displayed `Target:` path matches `<active-mods-dir>/larp_coop.dll`, and click **Install Mod DLL** (or **Update Mod DLL**).
   - Confirm the status pill displays `Installed & Up to date (v2.0.0-beta.3)` and no **Conflicting mod(s) detected** warning appears (`coop-launcher` automatically disables duplicate `larp_coop.dll` copies in secondary scan folders as `.disabled`).
   - Because `2.0.0-beta.3` upgrades to protocol `v28` and IPC `v27` (`LARPC27`, `309_952` B), `larp_coop.dll`, `coop-client`, `coop-server`, and `coop-launcher` must all come from `2.0.0-beta.3` (older `beta.2` IPC `v26`, `beta.1` IPC `v25`, and `alpha` IPC `v24` files are rejected cleanly).
4. **Configure shared IPC path, verify `Full` population & start private local session (Linux):**
   - While the session is **stopped**, open **Settings -> Subsystem Switches & IPC -> IPC File** and enter a writable absolute Linux path inside your home directory (for example `<your-home>/larp-coop-v2.ipc`, never `Z:\...`).
   - In **Play**, choose **Host Server + Play** and inspect the **World Start -> Population** row (new sessions default to `full`; if your existing `.ini` kept `light`/`medium`/`heavy`, it is preserved read-only with an amber **`Legacy .ini cap (<name>)`** notice and a green **`Switch to Full`** button right beside the dropdown — click **Switch to Full** to opt into Full shared-zone sync). Set `role = primary` (or `role = secondary` only when running `mirror-host`), port `27060`, and a throwaway test secret (`chmod 600` on `larp-coop-launcher.ini`). Live counts appear directly below on the **Play** tab (`Ped Pool` / `Vehicle Pool` / `Allocator Frag` gauges + `Pop: live/registered peds · live/registered cars ... | ScriptVeh used/100`).
   - Click **Start Server + Client**, then click **Launch Game**.
5. **Verify live attach & IPC v27 header:**
   - Load into open-world **free roam** on flat open ground (unpaused, outside missions and cutscenes).
   - Confirm `./coop-client inspect --ipc <your-home>/larp-coop-v2.ipc --once --json` reports `magic: "LARPC27"`, `version: 27`, `struct_size: 309952`, `attach_state: "Attached"`, `server_connected: true`, `assigned_role: "primary"`, `local.valid: true`, `local.in_mission: false`, `local.in_cutscene: false`, `story.phase: "Idle"`, `local_anim` present (`valid: true` once acting), and full `u16` population/pool counters (`script_veh_used/cap`, `world_pop_*_registered/live/pending`).
6. **Run the free-roam & layered animation QA bots (from the repository root, always with `python3 -I`):**
   - Dry-run preflight (spawns nothing):
     ```sh
     python3 -I qa/run_free_roam_bot.py --client <extracted>/coop-client \
       --game-ipc <your-home>/larp-coop-v2.ipc --secret-file <secret-file> \
       --scenario movement-matrix --duration 36 --dry-run
     ```
   - Live visual movement pass (remove `--dry-run`): observe smooth post-coast sprint stop, single-trigger jumps (no double-jump bounce), crouch/clipset transitions, clean scenario cancel/exit, and calm unarmed vehicle exit without spurious jumps or short-range false warps.
   - Live self-recorded 1-instance Option B check (**Test Bot** tab in `coop-launcher`): start `TestBot` (confirm `Wire B`), click **Record My Run** (confirm `IPC Anim B live`), perform jumps, crouch/clipset, reload, melee combos, and scenario cancel, click **Stop & Save** (confirm `LCRBOT06 · Anim B`), and click **Replay Loop** to watch the stand-in mirror your own Option B layers across loop wraps, **Toggle Pause**, and **Stop Replay**.
   - Live Option B 4-layer scripted animation pass (`anim-matrix`, separate temp IPC):
     ```sh
     <extracted>/coop-client bridge qa-peer \
       --server 127.0.0.1:27060 --secret-stdin \
       --name AnimBot --role secondary --ipc /tmp/qa-anim-bot.ipc \
       --scenario anim-matrix --duration 40 < <secret-file>
     ```
     Verify concurrent clipset + melee, crouch + GUID-backed reload, single-trigger jumps, abrupt scenario cancel, and clean invalidation/reconnect when stopping (`Ctrl+C`) and restarting `AnimBot`. To confirm Beta.1 fallback equivalence, re-launch with `LARP_COOP_ANIM_V2=0 <extracted>/coop-launcher` (`COOP_ANIM_V2=0` on Windows wrappers).

---

## 2. Recording Two Real Story Missions on 1 Instance (Primary Host Solo)

Use this workflow to gather real Stage 0 mission logs (`qa/STORY_PROBE.md`) and test Host F1 Option B controls with **one game instance** — without running `qa/run_free_roam_bot.py` (which intentionally blocks missions).

1. **Launch `coop-launcher` with Stage 0 read-only probe enabled (and isolated save copy):**
   - Stop any running session first.
   - Start the launcher from a terminal so `play.sh` -> `larp.exe` inherits `LARP_COOP_STORY_PROBE=1` (and optional `LARP_DATA_DIR`):
     ```sh
     LARP_COOP_STORY_PROBE=1 LARP_DATA_DIR=<isolated-data-copy> <extracted>/coop-launcher
     ```
     *(On Windows wrappers that strip `LARP_*`, set `COOP_STORY_PROBE=1` instead. Both flags are off by default and strictly read-only.)*
   - In **Play**, pick **Host Server + Play** (`role = primary`, port `27060`), click **Start Server + Client**, then click **Launch Game**.
2. **Start a live IPC watcher in a second terminal:**
   - Watch human-readable 2 Hz updates (including the `story:` line):
     ```sh
     <extracted>/coop-client inspect --ipc <your-home>/larp-coop-v2.ipc
     ```
   - Capture exact JSON snapshots at key transitions with:
     ```sh
     <extracted>/coop-client inspect --ipc <your-home>/larp-coop-v2.ipc --once --json
     ```
   - Confirm `<game-folder>/logs/larp-coop.log` prints `2.0.0-beta.3` and `story probe: enabled (LARP_COOP_STORY_PROBE=1, ...)`.
3. **Record Mission 1:**
   - Trigger Mission 1 natively in-game. Verify `inspect` reports `story.phase == "Active"`, `mission_seq == 1`, `attempt_seq == 1`.
   - Confirm in `larp-coop.log` that `story-probe[...]` logs friendly blipped companions (including allies shooting enemies) under `F(...)` / `ally_cb=...` rather than `H(...)`.
   - Place a map waypoint, press **F1 -> Row 13 `OBJ:<MARK>`** immediately (confirm instant `OBJ SET` toast and `story.objective` populated in `inspect`), then cycle to **`OBJ:<CLEAR>`** (confirm `OBJ CLEAR` and `story.objective: null`).
   - Trigger a checkpoint retry or fail -> verify `story.phase` moves to neutral `PendingOutcome` when `IN_MISSION` drops (never claiming victory or save), test **F1 -> Row 12 `STORY:<RETRY>`** (toast `RETRY OK`, `attempt_seq` `1 -> 2`), and verify clicking `RETRY` again in `PendingOutcome` shows `RETRY ON` (cannot double-increment).
   - Finish or exit Mission 1 so `IN_MISSION` drops (`PendingOutcome`), then confirm manually with **F1 -> Row 12 `STORY:<DONE>`** (toast `DONE OK`) or **`STORY:<ABORT>`** (toast `ABANDONED`). Verify `story.phase` returns to `"Idle"` and `last_outcome` updates cleanly (never writing or claiming a disk save).
4. **Record Mission 2 (same session, without restarting the server):**
   - Start a second, different story mission natively.
   - Confirm `inspect` reports `mission_seq == 2`, `attempt_seq == 1`, `last_outcome == "None"`, and repeat `OBJ:<MARK>`/`OBJ:<CLEAR>` and manual F1 confirmation (`STORY:<DONE>` or `STORY:<ABORT>`).
   - Verify free-roam Phase 4 activities work again once back in `Idle`, and after closing the game confirm clean teardown in `larp-coop.log` with no `larp-coop-crash.log`.
5. **Optional passive headless observer (network/IPC check only — NOT Guest visuals):**
   - If you also want to verify `"story"` wire replication to a second client during solo Host missions without a second game window, connect a plain headless secondary client to a separate temp IPC (reading the secret from a `0600` file via `--secret-stdin`, never `--secret` on argv) and run `inspect` on that temp IPC:
     ```sh
     <extracted>/coop-client --server 127.0.0.1:27060 --secret-stdin \
       --name StoryObs --role secondary --ipc /tmp/story-obs.ipc \
       --fake-pos 0,0,0 < <secret-file>
     ```
   - Stop it cleanly with `Ctrl+C` and remove `/tmp/story-obs.ipc` + `/tmp/story-obs.ipc.lock` when finished. This verifies network/IPC delivery only; Guest HUD cards, radar blips, voluntary regroup, and mirrored ally combat still require a second real game instance (Scope C above).

---

## 3. Environment Preconditions & Path Resolution

### Desktop Preconditions
1. **Writable game volume & GPU access:** Run on a real desktop session with `/dev/dri` and the game volume mounted read-write (`rw`). `play.sh` writes `prefix/`, `cache/`, `data/`, `logs/`, `mesa-cache/`, and `vkd3d-cache/` inside `<game-folder>` and cannot boot from a read-only mount.
2. **Read-only IPC cannot be observed:** `coop-client inspect`, `qa/one_game.py`, `qa/run_free_roam_bot.py`, and `--follow-ipc` all call `Ipc::open_existing`, which opens the IPC file read-write (`O_RDWR`, `PROT_READ | PROT_WRITE`) on Linux. Place the active IPC file on a writable Linux absolute path inside your home directory (`<your-home>/larp-coop-v2.ipc`).
3. **Config file hygiene:** Keep `larp-coop-launcher.ini` owner-readable only (`0600`) and use a dedicated throwaway secret for local QA sessions.

### How `play.sh`, `coop-launcher`, and the QA Bot Resolve Paths

| Component | Default Executable / Mods Directory | Default IPC Path | Alignment Notes |
| --- | --- | --- | --- |
| `play.sh` (default `LARP_BUILD` unset) | `<game-folder>/src/target/x86_64-pc-windows-msvc/release/larp.exe` -> loads `.dll` mods from its co-located `mods/` folder only when `LARP_NO_MODS=0`. | `Z:<game-folder>\coop-ipc.bin` **unless** `LARP_COOP_IPC` is already set in the environment. | Sets `LARP_NO_MODS=1` by default unless overridden by `coop-launcher` or the caller. Source-tree `larp.exe` does **not** honor `LARP_MODS_DIR`. |
| `play.sh` with `LARP_BUILD=vodka` | `<game-folder>/vodka/vodka.exe` -> honors `LARP_MODS_DIR` (converted to `Z:\...`) when `LARP_NO_MODS=0`. | Same `LARP_COOP_IPC` rule as above. | Only use if intentionally testing the secondary `vodka` binary (`vodka/data/<title-id>/saves` may share the same symlinked save target). |
| `coop-launcher` (`2.0.0-beta.3`) | Resolves `<game-folder>/src/target/x86_64-pc-windows-msvc/release/mods/` automatically when `larp.exe` is present (and `LARP_BUILD` is unset), displaying the exact `Target:` path in **Settings -> Game Folder & Mod DLL**. | Explicit `ipc_path=` in INI, else `COOP_IPC_PATH` / `LARP_COOP_IPC`, else `<active-mods-dir>/larp-coop-v2.ipc`. | Launches `play.sh` via `bash` inheriting parent env vars (`LARP_COOP_ANIM_V2`, `LARP_COOP_STORY_PROBE`, `LARP_DATA_DIR`) and setting `LARP_NO_MODS=0`, `LARP_COOP_IPC`, `COOP_IPC_PATH`, `LARP_COOP_LOG`, and `COOP_LOG_PATH`. |
| `qa/run_free_roam_bot.py` | Uses packaged `dist/linux/coop-client` (or `--client <extracted>/coop-client`). | Matches `coop-launcher` priority (`--game-ipc` > INI `ipc_path=` > env > `<active-mods-dir>/larp-coop-v2.ipc` > `client.log` > `/tmp/larp-coop-v2.ipc`). | Strictly restricted to loopback (`127.0.0.1` / `localhost` / `::1`) and free roam (`in_mission: false`, `in_cutscene: false`, `story.phase: "Idle"`). Allocates its own isolated `0700` temp IPC for the bot. |

**Important warnings:**
- **Do not use legacy `coop.sh` inside `<game-folder>`:** it invokes retired v1 `coop-bridge` commands (`host` / `join` / `bot`), not v2 `coop-server` / `coop-client`.
- **Do not start `play.sh` standalone without setting `LARP_NO_MODS=0` and `LARP_COOP_IPC`:** otherwise mods stay disabled (`LARP_NO_MODS=1`) or the DLL defaults to a different IPC path (`coop-ipc.bin`) than `coop-launcher` and the QA bot.

---

## 4. Detailed Free-Roam QA Commands, DLL Safety & Mod Hygiene

### Preventing Version Mixups, Mod Conflicts & Shared-Save Risks
1. **Keep all 4 binaries on the same version (`2.0.0-beta.3`):**
   - `2.0.0-beta.3` uses protocol `v28` and IPC `v27` (`LARPC27`, `309_952` B); `2.0.0-beta.2` uses protocol `v27` and IPC `v26` (`LARPC26`, `75_584` B); `2.0.0-beta.1` uses protocol `v26` and IPC `v25` (`LARPC25`, `74_816` B); `alpha.56`/`alpha.57` use protocol `v25` and IPC `v24` (`LARPC24`, `74_688` B). Never mix versions in the same session.
   - Preserved `2.0.0-beta.2` DLL SHA-256 in `dist/backup-beta2/`: `6d4763a55576affb...` (`LARP_COOP_VER=2.0.0-beta.2`). Preserved `2.0.0-beta.1` DLL SHA-256 in `dist/backup-beta1/`: `f628d37901b9d239...` (`LARP_COOP_VER=2.0.0-beta.1`). Confirm `larp-coop.log` reports `2.0.0-beta.3` after attach.
2. **Keep conflicting mods disabled:**
   - Leave any third-party trainer DLLs and duplicate `larp_coop.dll` copies in secondary scan folders (`<game-folder>/mods/`, `vodka/mods/`, `bin/mods/`, `amd/bin/mods/`) with `.disabled` suffixes so only the single DLL in `<active-mods-dir>/` loads.
3. **Protect shared saves (non-destructive):**
   - If `data/<title-id>/saves` and `vodka/data/<title-id>/saves` symlink to the same campaign folder, live gameplay autosaves modify both. Always back up first or run with `LARP_DATA_DIR=<isolated-data-copy>`.
   - In **Host Server + Play** (`mode=host_play`), the Host's saves are never overwritten (`coop-server --save-dir` is read-only). Only enable **Auto-sync Host Save on Launch** (`auto_sync_save=true`) in **Connect to Server** mode when intentionally testing 2-player campaign sync on disposable save copies.
4. **Single-instance safety:**
   - Confirm no prior `larp.exe`, `vodka.exe`, `coop-server`, or `coop-client` is running before launching. `play.sh` blocks duplicate launches via user systemd scopes, and `coop-client` holds a per-IPC `.lock` file.

### Free-Roam Bot Commands (Repository Root, `python3 -I` Only)
1. **Primary live game (`role = primary`) + temporary secondary bot:**
   - Dry-run preflight: `python3 -I qa/run_free_roam_bot.py --scenario movement-matrix --duration 36 --dry-run`
   - Visual on-foot movement matrix (combat ON): `python3 -I qa/run_free_roam_bot.py --scenario movement-matrix --duration 36`
   - Case 6 vehicle-exit grace (combat OFF — restart session with `combat = 0`, return to free roam): `python3 -I qa/run_free_roam_bot.py --scenario movement-matrix --duration 36 --require-combat-off`
   - Stand-in combat & shared vehicle: `python3 -I qa/run_free_roam_bot.py --scenario standin-combat --duration 36`
   - Sustained follow: `python3 -I qa/run_free_roam_bot.py --scenario follow-owner --duration 60`
2. **Secondary live game (`role = secondary`, separate session) + temporary primary bot:**
   - Mirrored traffic & wanted cycle: `python3 -I qa/run_free_roam_bot.py --scenario mirror-host --duration 30`
3. **Visual checklist:**
   - Check the 6 movement cases in `qa/MOVEMENT_HANDOFF.md` Section 6 plus manual real-geometry checks (stairs, railings, ladders, open water) that flat-ground bot scripts intentionally do not fabricate.
   - Check `qa/AMBIENT_REVIEW.md` health counters (`ped` live vs. peak, ambient sweeper committed vs. attempted deletions).

---

## 5. Non-Destructive Rollback to `2.0.0-beta.2`, `2.0.0-beta.1`, or `alpha.56`/`alpha.57` (Preserving All Data)

Follow these steps if you ever want to switch back to a capped population profile, disable Beta.2 layered animation, or return cleanly to `2.0.0-beta.2` (preserved in `dist/backup-beta2/`) or `2.0.0-beta.1` (preserved in `dist/backup-beta1/`) without losing campaign saves, recordings, backups, or launcher settings:

0. **Fastest option — stay on `2.0.0-beta.3` binaries and adjust profile/flags only:**
   - Select `medium` / `heavy` / `light` / `off` in **Play -> Population** to revert to legacy capped population without swapping binaries, or launch with `LARP_COOP_ANIM_V2=0` (`COOP_ANIM_V2=0`) to restore exact Beta.1 `PedAnimArbiter` playback.
1. **Close the game and stop the co-op session:**
   - Exit the game normally, stop `coop-server` / `coop-client` in `coop-launcher`, and verify no `larp.exe`, `vodka.exe`, `coop-server`, or `coop-client` process remains running.
2. **Restore the prior `larp_coop.dll` without touching saves:**
   - Either click **Uninstall Mod** in `coop-launcher` (removes **only** `<active-mods-dir>/larp_coop.dll`; never touches saves, `.ini`, `.botrec` recordings, or `.bak` backups) and copy `dist/backup-beta2/larp_coop.dll` (or `dist/backup-beta1/larp_coop.dll`) back to `<active-mods-dir>/larp_coop.dll`, OR run the matching `2.0.0-beta.2` / `2.0.0-beta.1` `coop-launcher` and click **Install Mod DLL** / **Update Mod DLL**.
   - Verify the restored DLL's SHA-256 against `dist/backup-beta2/PACKAGES-SHA256SUMS.txt` (`6d4763a55576affb...` for `2.0.0-beta.2`) or `dist/backup-beta1/PACKAGES-SHA256SUMS.txt` (`f628d37901b9d239...` for `2.0.0-beta.1`).
3. **Switch ALL companion binaries back together:**
   - Always launch `coop-launcher`, `coop-server`, and `coop-client` from the **matching** extracted archive (`2.0.0-beta.2` uses protocol `v27` / IPC `v26` `LARPC26` `75_584` B; `2.0.0-beta.1` uses protocol `v26` / IPC `v25` `LARPC25` `74_816` B; `alpha.56`/`alpha.57` use protocol `v25` / IPC `v24` `LARPC24` `74_688` B) alongside the restored DLL.
4. **IPC runtime file cleanup (safe & automatic):**
   - `Ipc::open` automatically resets an existing `v27` `larp-coop-v2.ipc` file back to `v26` / `v25` / `v24` on startup. Alternatively, while stopped, you may remove only the transient `larp-coop-v2.ipc` and `larp-coop-v2.ipc.lock` files (they hold zero persistent user data).
5. **Preserve saves, recordings, and launcher settings:**
   - Do **not** delete `larp-coop-launcher.ini`, `.botrec` recordings, your campaign save folder, or external backups. (If rolling back to `beta.2` after explicitly switching `.ini` to `pop_profile=full`, change `pop_profile=medium` in the older launcher UI.)
   - If you tested `2.0.0-beta.3` with `LARP_DATA_DIR=<isolated-data-copy>`, simply unset `LARP_DATA_DIR` to resume your untouched main campaign.
   - If you ever tested Guest save-sync (`Connect` + `Auto-sync Host Save on Launch`), confirm any `<name>.solo-backup` / `<name>.sync-marker` recovery state is cleanly restored before switching versions (never delete the only valid save copy; see `qa/SAVE_HANDOFF.md`).

---

## 6. Baseline Forensic Synthesis (`2.0.0-alpha.56`, Dec 15) vs. `2.0.0-beta.2`

Read-only review of the prior ~4-minute `2.0.0-alpha.56` desktop session (`larp-coop.log`, `client.log`, and `server.log`, ~18:58–19:03 local time) establishes a historical baseline for what worked, what failed, and what to verify on `2.0.0-beta.2`.

### Observed Session Profile & Health (Historical `2.0.0-alpha.56`)
- **Lifecycle & bot presence:** `coop-server` (`proto v25`, `30 Hz`, `pop=light`) and primary `coop-client` connected on loopback (`2 ms` avg / `5 ms` max RTT). `larp_coop.dll 2.0.0-alpha.56` attached to the live IPC file in `1 ms`, settled into Phase 1 at `t = 23.7 s` (`296/296` commands, `~37–38 Hz` script ticks), and ran for `238.0 s` (`3.6 m` health window). Built-in `TestBot` joined as Player `#2` (`secondary`) at `t = 83.1 s` and stayed active for `~155 s` (on-foot walking, melee swings, zero-damage gunfire, one `0.42 s` scenario, and a `16 s` `sim-owner` mirror toggle).
- **Not exercised in that session:** Zero shared vehicles (`shared_vehs=0`, `veh_handoffs=0`) and zero save-sync cycles ran during the session.
- **Warps, relocations & position error:** `tps/min = 0.00` (`ped=0`, `stuck=0`, `veh=0`, `max_jump=0.0 m`) and `col_hold = 0 (to=0)`. One relocation occurred (`relocs = 1, other = 1`) when 3 local melee hits killed the remote stand-in locally while the bot stayed alive; the stand-in respawned cleanly in `60 ms`. Ped position error finished at `0.31 m` median / `3.50 m` p95 (max `4.5 m`, `n = 300`).
- **Shutdown & stability:** No crashes occurred (`VEH` crash guard never fired). When the launcher ended the session (`coop-server` and `coop-client` stopped immediately without writing a shutdown trailer), the DLL cleanly detected multiplayer end at `t = 238.0 s` and restored single-player pause, time-scale, clock, and weather.

### Concrete Anomalies Observed in `2.0.0-alpha.56` (Historical)
1. **Ped pool warning (`[POOL_WARN]`):** Peak `ped = 546/600` (`91%` of limit) appeared in both the `2.0 m` periodic and `3.6 m` final health summaries (`veh = 371/700`, `script_veh = 12/100`, `ref_pool = 57%`, `frag = 4%`, `pend_veh = 0/100`; no queue drops logged).
2. **Mirror-mode ambient sweeper churn & restore lag:** Toggling `sim-owner` on Player `#2` for `16 s` (`#1 -> #2 -> #1`, `role_flips = 2` in DLL; logged on server as `(Initial)` so `zone_migrations = 0, init = 20`) mirrored `4/4` vehicles and `8/8` peds with `0` pool hits, but the local ambient sweeper deleted `1,609` local entities over `~18 s` (`~90/s`) and local ambient population took `~3.5 s` to re-enable after ownership returned.
3. **Reload mirroring failed (`0/2`):** Both remote reload attempts logged `guid=false, clip0=false, MAKE_PED_RELOAD=false, reloading=false`, leaving `task 154 [reload]` at `0%` (`0/2`).
4. **Melee & task-mirror gaps:** All 5 melee hits given reported `bone -1`, 3 of 5 swings fell back to untargeted retries (`task 08b [melee-action]` `19%`, avg `879 ms` reach latency), and overall action task-mirror coverage was `52%` (`33.0 / 64.0 s`; strong `73–100%` on base motion/aim-fire, low `0–24%` on secondary motion/reload tasks).

### Cross-Check Against `2.0.0-beta.2` (Unvalidated Live)

| Area | Status in `alpha.56` Dec 15 Log | Status in `2.0.0-beta.2` (Offline) | Live Verification Needed |
| --- | --- | --- | --- |
| On-foot movement, stuck/curb/stair recovery, jump dedup, scenario & vehicle-exit grace | Partially inactive (`stuck=0`, `shared_vehs=0`, no stairs/exit matrix) | Hardened offline (Beta.1 Findings `#1–#9` + Beta.2 jump-overlap dedup, clipset cancel/crouch cleanup, reconnect/invalidation; `320/320` DLL tests) | **Pending live check:** run `movement-matrix` + `anim-matrix` + manual stairs/curbs/ladders/vehicle exits |
| Reload `guid=false` (`0/2`), melee action hash/chaining, concurrent clipsets & temporal coverage | Reproduced (`0/2` reload, `19%` `08b` melee, `52%` task-mirror coverage) | Addressed natively in Beta.2 Option B (`3-tier weapon GUID` reload, live melee action hash + `SetPedMeleeAction` combo chaining, 4-layer separate hashes, `[telemetry-only; NOT visual validation]` `anim_cov` diagnostics) | **Pending live check:** verify `guid=true/...` reload playback, melee combo chaining, concurrent clipset preservation, and `[telemetry-only; NOT visual validation]` reports during `standin-combat` and `anim-matrix` |
| Ambient sweeper churn (`1,609` removals) & live vs. peak ped pool (`546/600`) | Reproduced | Option A mitigations implemented & unit-tested (`qa/AMBIENT_REVIEW.md`, `4/4` `ambient_audit`) | **Pending live check:** verify committed vs. attempted sweeper totals and live vs. peak `ped=.../600` during `mirror-host` |
| Option B Story Co-op & friendly blipped ally protection | Not present in `alpha.56` | Preserved intact from Beta.1 (Stage 0 probe, Rev 2 CAS `StoryCmd`, friendly ally guards) | **Pending live check:** solo Host 2-mission log capture (Section 2) + 2-player Guest HUD/regroup/ally mirror check |
| Save-sync & symlink backup safety | Not exercised | Preserved intact from Beta.1 (`SA-1..SA-6` + real loopback E2E) | **Pending live check:** 2-player `Connect` + `Auto-sync Host Save on Launch` on disposable save copies + native Windows NTFS check |

### Concrete Checks for the Next Live Run (`2.0.0-beta.3`)
- **Version & attach proof:** Confirm `larp-coop.log` prints `2.0.0-beta.3` and `mapped (Attached, live client pid ...)`, and `inspect --json` reports `magic: "LARPC27"`, `version: 27`, `struct_size: 309952`, `pop_profile: 4` (`Full`), full `u16` population/pool telemetry (`script_veh_used/cap`), and additive `"local_anim"` / remote `"anim"` fields.
- **Full shared-zone population & safety ceilings:** Confirm `full_pop (owner):` logs `vehs reg=elig` without profile caps or owner density reduction; on Mirror confirm `script_veh_used <= 80/100` in free roam (`<= 70/100` in mission), Police/Mission/moving cars materialize ahead of distant parked cars, distant parked cars never vanish during rotation turns, boarding a mirrored vehicle produces zero duplicates (`PROMOTED_SHARED`), and unauthorized mission NPCs/vehicles stay untouched.
- **Layered animation & reload/melee fixes:** During `anim-matrix` and `standin-combat`, confirm single-trigger jumps (no double-jump bounce), native reload (`guid=true/...`), clean melee combo chaining without losing movement clipsets, clean clipset reset on cancel/crouch, clean reconnect/invalidation when restarting the bot, and `LARP_COOP_ANIM_V2=0` fallback parity. Treat `anim_cov` lines strictly as `[telemetry-only; NOT visual validation]` alongside direct visual observation.
- **Movement & exit stability:** During `movement-matrix` and manual vehicle exits, confirm `tps/min = 0.00` (`stuck = 0`), no false short-range warps on slow walk/curbs/stairs, and no spurious jump or sideways snap on vehicle exit.
- **Health, pools & sweeper:** Inspect periodic (`2.0 m`) and final health lines for live vs. peak `ped=.../600`, ambient sweeper committed vs. attempted deletions, `pos_err ped` median/p95, `veh` error when testing vehicles, and `col_hold`.
- **Two-mission Host check (Section 2):** Capture `story-probe[...]` lines across 2 missions (`LARP_COOP_STORY_PROBE=1`), verify friendly blipped allies report `F(...)`, and confirm F1 `OBJ:<MARK>` (instant without 500 ms lag), `STORY:<RETRY>`, `STORY:<DONE>`, and `STORY:<ABORT>` behave cleanly.
- **Clean teardown:** Confirm `multiplayer ended`, single-player pause/time-scale/clock/weather restore lines, and absence of `larp-coop-crash.log`.

---

## 7. Configuring a Shared `ipc_path` via `coop-launcher` (Launcher Env vs. Game Env)

### Setting `ipc_path` in the `coop-launcher` UI (No Manual File Edits)
1. Make sure the session is **stopped** (the IPC field is locked while a session is running).
2. Open the **Settings** tab in `coop-launcher` and locate the **Subsystem Switches & IPC** card.
3. In the **IPC File** field, enter a writable **Linux absolute path**, for example:
   - `<your-home>/larp-coop-v2.ipc` (**recommended**: expand `<your-home>` to your real absolute home path so the file avoids the game-volume mount/sandbox and private `/tmp` namespaces), or
   - `/tmp/larp-coop-v2.ipc` (secondary fallback only when `/tmp` is shared across host, game, and QA runner).
4. Do **not** type a Windows `Z:\...` path into this field on Linux: native Linux `coop-launcher` and `coop-client` treat `Z:\...` as a literal relative filename instead of mapping it to `/`.
5. `coop-launcher` automatically saves `ipc_path=<path>` into `larp-coop-launcher.ini` and updates its live IPC monitor. Clicking **Reset Defaults** clears `ipc_path` back to `<active-mods-dir>/larp-coop-v2.ipc` (and also resets subsystem toggles and population profile to defaults).

### Launcher Environment vs. Game Environment vs. QA Bot Environment

| Layer | Process Chain | How `ipc_path` & Env Vars Are Resolved | Key Boundary / Requirement |
| --- | --- | --- | --- |
| **Launcher environment** (desktop Linux) | `coop-launcher` -> `coop-server` + primary `coop-client` (`--ipc <ipc_path>`) | Reads **IPC File** (`ipc_path=` in INI) and passes the exact Linux path to `coop-client`, the launcher monitor, and built-in `TestBot`. | Runs on normal host networking (`127.0.0.1:<port>` UDP) and normal host filesystem permissions. |
| **Game environment** (isolated Proton/Wine) | `coop-launcher` -> `bash play.sh` -> `systemd-run --user --scope` -> `unshare -rnm --propagation private` -> Proton/Wine `larp.exe` -> `larp_coop.dll` | `coop-launcher` launches `bash play.sh` without clearing parent env vars (so `LARP_COOP_STORY_PROBE=1` and `LARP_DATA_DIR` pass through) and explicitly sets `LARP_NO_MODS=0`, `LARP_COOP_IPC=<ipc_path>`, `COOP_IPC_PATH=<ipc_path>`, `LARP_COOP_LOG`, and `COOP_LOG_PATH`. `play.sh` preserves a non-empty `LARP_COOP_IPC` instead of falling back to `coop-ipc.bin`. Because `play.sh` runs `cd "$here"` on a Linux-root-backed Wine drive (`Z:`/`D:`) and does not mount a private `/tmp`, Wine opens a bare Linux path like `/tmp/larp-coop-v2.ipc` or `<your-home>/larp-coop-v2.ipc` directly on the host filesystem. | Network is isolated (`unshare -n`), so the DLL uses **only** the shared IPC file. Always launch via `coop-launcher` -> `play.sh`; launching Wine with a `drive_c` working directory would misresolve a bare `/...` path onto `C:\`. |
| **QA bot runner** (`qa/run_free_roam_bot.py`) | `python3 -I qa/run_free_roam_bot.py` -> secondary `coop-client` + `qa/one_game.py` | Automatically reads `ipc_path=` from `larp-coop-launcher.ini` with highest priority (or takes explicit `--game-ipc <path>`). Opens the host game IPC read-write (`O_RDWR`) to inspect status / `--follow-ipc`, and creates a separate temporary IPC for the bot. | Needs **both** `O_RDWR` access to the same shared IPC file **and** host loopback UDP access to `127.0.0.1:<port>`. Strictly for **free roam** (`story.phase == "Idle"`); never run during missions. |
