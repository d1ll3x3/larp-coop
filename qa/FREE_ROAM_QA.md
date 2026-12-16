# Linux Free-Roam Single-Instance QA Bot Procedure

This guide documents how to run an automated temporary QA bot against an **already running** local private session with a single game instance in free roam, using `qa/run_free_roam_bot.py`, `qa/one_game.py`, and `dist/linux/coop-client`.

Both single-instance role topologies are supported without ever swapping the live game's role:

| Scenario | Live game role | Temporary bot role | Min duration | World population role of live game |
| --- | --- | --- | --- | --- |
| `standin-combat` | `primary` | `secondary` | `31 s` | Population **Owner** (`zone_role: 1`) |
| `follow-owner` | `primary` | `secondary` | `5 s` | Population **Owner** (`zone_role: 1`) |
| `movement-matrix` | `primary` | `secondary` | `34 s` | Population **Owner** (`zone_role: 1`) |
| `mirror-host` | `secondary` | `primary` | `26 s` | Population **Mirror** (`zone_role: 2`) |

The helper never launches a game, never swaps a live game's role, never modifies save files, never installs binaries, and never starts story missions.

---

## 1. Prerequisites

Before running `qa/run_free_roam_bot.py`:

1. Use the packaged Linux `2.0.0-beta.4` binary at `dist/linux/coop-client` (IPC `v28` `LARPC28` `309_952` B, protocol `v29`; built by `MSVC_SYSROOT=<msvc-sysroot> ./package-all.sh`, or pass `--client <extracted-dir>/coop-client` when running from an unpacked `dist/larp-coop-linux-x86_64.tar.gz`). Confirm package checksums, versions, and CLI capabilities before running:
   ```sh
   sha256sum -c dist/PACKAGES-SHA256SUMS.txt
   python3 qa/full_pop_replay.py --mode verify-package --package-dir dist/linux
   dist/linux/coop-client bridge qa-peer --help
   ```
2. Start a **private local session** (`Host Server + Play` in `coop-launcher`, or local `coop-server` + local `coop-client` bound to a loopback/local port) using a dedicated throwaway test secret and the **exact role** required by the scenario you plan to run:
   - For `standin-combat`, `follow-owner`, or `movement-matrix`: start the local client with `role=primary` (or `role=auto`, default when entering first) so the server assigns `assigned_role: "primary"`.
   - For `mirror-host`: select the Secondary role in `coop-launcher` (`role=secondary` in `larp-coop-launcher.ini`) or start `coop-client --role secondary` before launching the game. The real `coop-server` honors an explicit `secondary` request even when that client enters first, assigning `assigned_role: "secondary"` without requiring a second game instance.
3. Launch the game yourself on an isolated test save copy and wait until:
   - The local player is standing in **free roam** (not paused in a menu if testing motion, not in a mission, and not in a cutscene).
   - `coop-client inspect --ipc <GAME_IPC> --once --json` shows `magic: "LARPC28"`, `version: 28`, `struct_size: 309952`, `attach_state: "Attached"`, `server_connected: true`, the expected `assigned_role` (`"primary"` for `standin-combat`/`follow-owner`/`movement-matrix`, `"secondary"` for `mirror-host` and Full-Pop replay), `local.valid: true`, `local.in_mission: false`, `local.in_cutscene: false`, `story.phase: "Idle"`, and no other connected remote peers (`remote_count: 0`).
4. Keep `larp-coop-launcher.ini` (or any custom secret file) owner-readable only (`chmod 600`).

---

## 2. How IPC Path, Port, and Secret Are Detected

### Launcher configuration (`larp-coop-launcher.ini`)

Unless `--config <path>` is passed, `qa/run_free_roam_bot.py` searches the exact same Linux locations as `coop-launcher`:

1. Beside `coop-client` (default `dist/linux/larp-coop-launcher.ini`).
2. `$XDG_CONFIG_HOME/larp-coop/larp-coop-launcher.ini` (when `XDG_CONFIG_HOME` is set).
3. `$HOME/.config/larp-coop/larp-coop-launcher.ini` (when `HOME` is set).
4. `/tmp/larp-coop/larp-coop-launcher.ini`.

### Live game IPC path (`--game-ipc`)

Resolved in exact `coop-launcher` / `coop-ipc` priority order:

1. `--game-ipc <path>` CLI argument.
2. `ipc_path=` in `larp-coop-launcher.ini`.
3. `COOP_IPC_PATH`, then `LARP_COOP_IPC` environment variables.
4. `<mods_dir>/larp-coop-v2.ipc` derived from `larp_folder=` in `larp-coop-launcher.ini` (or `LARP_COOP_LARP_DIR`), following the launcher's `mods/` layout detection (`vodka/mods`, dev release `mods`, `amd/bin/mods`, `bin/mods`, or `mods`).
5. Most recent `ipc <path>` entry in `<launcher_dir>/client.log` (when that file exists).
6. Platform temp default (`/tmp/larp-coop-v2.ipc`).

### Local server address and UDP port (`--server` / `--port`)

Resolved in priority order and **strictly restricted to loopback hosts** (`127.0.0.1`, `localhost`, `::1`):

1. `--server <host:port>` (rejected if non-loopback).
2. `--port <port>` (`127.0.0.1:<port>`).
3. `larp-coop-launcher.ini`:
   - `mode=host_play` or `mode=server` -> `127.0.0.1:<port>` (default `27060`).
   - `mode=connect` -> normalized `server_address` (rejected if non-loopback).
4. Most recent `server <addr>` in `<launcher_dir>/client.log` (loopback only) or `listening on <ip>:<port>` port in `<launcher_dir>/server.log`.
5. Default `127.0.0.1:27060`.

### Session secret (never accepted on CLI argv or passed in child argv/env)

`qa/run_free_roam_bot.py` intentionally does **not** accept a `--secret` flag so secrets do not enter shell history, and it delivers the secret to `coop-client` exclusively through an anonymous `stdin` pipe using `--secret-stdin` (which is mutually exclusive with `--secret` in `coop-client`).

Sources in priority order:

1. `--secret-file <path>` (first non-empty line; warns if group/world-readable).
2. `COOP_QA_SECRET` environment variable (stripped from child process environments before spawning `coop-client`, `coop-client inspect`, or `qa/one_game.py`).
3. `secret=` in the detected `larp-coop-launcher.ini` (read in memory only).
4. Hidden interactive prompt (`--prompt-secret`, or automatic when stdin is a TTY and no other source exists).

Child processes (`coop-client` and `qa/one_game.py`) receive a sanitized environment with `COOP_QA_SECRET`, `COOP_SECRET`, `LARP_COOP_SECRET`, any `*SECRET*` variable, and any variable matching the secret value removed. The stdin pipe is flushed and closed immediately after writing the single-line secret, and all stdout/stderr diagnostics, dry-run JSON previews, and error messages redact any secret material as `[REDACTED]`.

---

## 3. Exact Procedure

Run all commands from the repository root.

### Step 1: Dry-run detection and live preflight (zero processes spawned)

Verify detected IPC, loopback port, secret source, expected roles, and live free-roam readiness before attaching a bot:

```sh
python3 -I qa/run_free_roam_bot.py --scenario standin-combat --dry-run
python3 -I qa/run_free_roam_bot.py --scenario movement-matrix --duration 36 --dry-run
python3 -I qa/run_free_roam_bot.py --scenario mirror-host --duration 30 --dry-run
```

To inspect config/path resolution before the game is running (offline check only; `--skip-preflight` is refused without `--dry-run`):

```sh
python3 -I qa/run_free_roam_bot.py --scenario standin-combat --dry-run --skip-preflight
python3 -I qa/run_free_roam_bot.py --scenario movement-matrix --duration 36 --dry-run --skip-preflight
python3 -I qa/run_free_roam_bot.py --scenario mirror-host --duration 30 --dry-run --skip-preflight
```

### Step 2: Primary live game + secondary bot (`standin-combat`, `movement-matrix`, and `follow-owner`)

Run the 36-second on-foot visual-matrix sequence with the packaged `2.0.0-beta.1` `dist/linux/coop-client` (5.6 m/s sprint + real 1.0 s `PlayerState` drop exercising `COAST_MS` expiry + pause/resume + 90 deg/180 deg turns + slow 0.45 m/s walk + fast `< 280 ms` `ON -> OFF` crouch tap + sustained standing crouch ON/OFF + crouch-walk + 600 ms standing/running jumps + `4.2 m` `ScenarioStep::Approach` cancellation & `WORLD_HUMAN_SMOKING` hold/exit + unarmed parked sedan at `dz = 0.0` with 450 ms door settle and 2.0 s post-exit grace walk). The packaged `dist/linux/coop-client` includes `--secret-stdin`, the `movement-matrix` bridge scenario, `--follow-ipc`, and the extended `inspect --json` remote movement and `"story"` telemetry directly (pass `--client <path>` only if running from an extracted `larp-coop-linux-x86_64/` archive outside the repo):

```sh
python3 -I qa/run_free_roam_bot.py --scenario movement-matrix --duration 36
```

To verify Case 6 with combat disabled (live session started with combat OFF; fails closed if the live game still has the combat feature bit enabled or if `--features` disagrees with the live game):

```sh
python3 -I qa/run_free_roam_bot.py --scenario movement-matrix --duration 36 --require-combat-off
```

Run the 36-second stand-in combat & shared vehicle sequence (requires live game with `assigned_role: "primary"`):

```sh
python3 -I qa/run_free_roam_bot.py --scenario standin-combat --duration 36
```

Run a sustained free-roam follow session (`--duration >= 5`; use `60` for a quick check or `1800` for a 30-minute soak):

```sh
python3 -I qa/run_free_roam_bot.py --scenario follow-owner --duration 60
```

> Note: Geometry-dependent items in `qa/MOVEMENT_HANDOFF.md` (physical stairs/railing obstacle at `0.7-1.2 m`, physical ladders #1/#2, and open-water swim/tread/ashore) are intentionally **not** fabricated on flat ground by `movement-matrix`; see `qa/VISUAL_HANDOFF.md` for the exact separation between telemetry-driven open-space checks, real-geometry manual checks, and human visual verification.

### Step 3: Secondary live game + primary bot (`mirror-host`)

With the live game started in role `secondary` (`role=secondary` / `coop-client --role secondary`), run the mirrored world-population and police sequence (`--duration >= 26`, default `36` or `30`):

```sh
python3 -I qa/run_free_roam_bot.py --scenario mirror-host --duration 30
```

### Step 4: Validating Traffic and Pedestrians with a Single Game Instance in Both Roles

Because a single game instance can hold only one protagonist role per session, validate both sides of open-world traffic and pedestrian synchronization in two clean passes (restarting the local client with the opposite role between passes rather than swapping roles mid-run):

1. **Pass 1 — Owner perspective (`primary` live game + `secondary` bot):**
   - Start the private local session with `role=primary` (or `role=auto`) and stand on a street with normal ambient cars and pedestrians in free roam.
   - Run `python3 -I qa/run_free_roam_bot.py --scenario follow-owner --duration 60` (or `--scenario standin-combat --duration 36`).
   - **What this validates:**
     - The live game remains the shared-bubble **Population Owner** (`zone_role: 1`, `pop.is_owner: true`) while the secondary bot joins and streams remote locomotion/combat/shared-vehicle activity.
     - **In-game visual checks:** local street traffic and sidewalk pedestrians continue spawning and moving naturally without disappearing, freezing, or duplicating alongside the remote stand-in and shared vehicle.
     - **Automated IPC checks (`qa/one_game.py`):** continuous remote presence and stand-in coverage, zero IPC queue drops (`g2c_dropped`, `c2g_dropped`), no duplicate vehicle `net_id` or co-located duplicate models, no sustained seat conflicts, and zero orphan stand-in after the bot disconnects.
2. **Pass 2 — Mirror perspective (`secondary` live game + `primary` bot):**
   - End the first session cleanly, switch the local client role to `secondary` (`role=secondary` in `coop-launcher` / `larp-coop-launcher.ini`, or `coop-client --role secondary`), and return to free roam on an open street.
   - Confirm `coop-client inspect --ipc <GAME_IPC> --once --json` reports `assigned_role: "secondary"` before starting the bot.
   - Run `python3 -I qa/run_free_roam_bot.py --scenario mirror-host --duration 30`.
   - **What this validates:**
     - The real `coop-server` assigns the temporary bot `assigned_role: "primary"` and pins shared-bubble world population ownership to that primary bot, transitioning the live secondary game into **Mirror mode** (`zone_role: 2`, `pop.owner_id == bot_id`, `pop.is_owner: false`, `pop.solo: false`).
     - The primary bot streams 2 street vehicles (a moving coupe and a parked damaged sedan receiving a `VehicleDamage` burst at `t=3.5 s`), 3 walking sidewalk pedestrians, and 1 armed patrolling police officer (`0..14 s` calm patrol at 0 stars -> `14..23 s` wanted level `2` hostile engagement -> `23..end` wanted level `0` clean stand-down).
     - **Automated IPC checks (`qa/one_game.py`):** sustained live mirrored entities in the game (`world_pop_vehs_live > 0` and `world_pop_peds_live > 0`, not just network-side counts), sustained stand-in presence, ordered wanted synchronization (`2` then `0` applied to local game `wanted_level`), zero IPC queue drops, and clean teardown of the temporary bot and IPC.
     - **In-game visual checks:** mirrored cars and sidewalk pedestrians move smoothly without jitter/duplication, the parked sedan reflects visible damage, the patrolling cop stays calm at 0 stars, engages at 2 stars, stands down cleanly at 0 stars, and native local traffic resumes normally after the temporary primary bot disconnects.

### Common explicit overrides

If you do not use `larp-coop-launcher.ini`, specify the local port, IPC path, and a `0600` secret file explicitly:

```sh
python3 -I qa/run_free_roam_bot.py \
  --game-ipc /tmp/larp-coop-v2.ipc \
  --port 27060 \
  --secret-file /path/to/private-secret.txt \
  --scenario standin-combat \
  --duration 36
```

```sh
python3 -I qa/run_free_roam_bot.py \
  --game-ipc /tmp/larp-coop-v2.ipc \
  --port 27060 \
  --secret-file /path/to/private-secret.txt \
  --scenario mirror-host \
  --duration 30
```

---

## 4. Built-in Safety Validations & Cleanup

- **Live game preflight (two samples, 350 ms apart):** verifies `server_connected == true`, exact expected `assigned_role` (`"primary"` for `standin-combat`/`follow-owner`/`movement-matrix`, `"secondary"` for `mirror-host`) without ever swapping roles, `attach_state == "Attached"`, `local.valid == true`, `in_mission == false`, `in_cutscene == false`, authoritative `story.phase == "Idle"` (when `story.valid == true`), advancing `game_heartbeat` and `client_heartbeat`, matching `--features` (if specified) plus optional `--require-combat-off`, and `remote_count == 0` (unless `--allow-existing-remotes` is explicitly passed). For recording 2 real story missions on a single Primary Host instance (without using this free-roam bot), see `qa/LIVE_CHECK.md` Section 2 and `qa/STORY_PROBE.md`.
- **Loopback enforcement:** refuses LAN, Tailscale, or public addresses so a QA bot cannot join a non-local session.
- **Scenario & bot role enforcement:** validates minimum durations (`standin-combat >= 31 s`, `movement-matrix >= 34 s`, `mirror-host >= 26 s`, `follow-owner >= 5 s`), requests the exact opposite bot role (`--role secondary` for `standin-combat`/`follow-owner`/`movement-matrix`, `--role primary` for `mirror-host`), and verifies after handshake that the real server actually assigned that expected role with a distinct `local_player_id` — failing closed and cleaning up if the server assigns any other role.
- **Unique isolated temporary IPC:** creates a fresh `0700` temporary directory (`coop-qa-bot-*`) with a random filename `bot-<pid>-<hex>.ipc`, verifies it is distinct from the live game IPC, and stores the child `coop-client` lockfile and logs strictly inside that directory.
- **Strict self-only cleanup:** tracks only the child `coop-client` and `qa/one_game.py` processes it spawned. On normal completion, error, timeout, `SIGINT`, or `SIGTERM`, it terminates only those children (`SIGTERM` first so `coop-client` sends a clean `Goodbye`, falling back to `SIGKILL` after 5 s) and deletes the temporary directory. It never runs bulk kills (`pkill`/`killall`) and never touches the live game, launcher, or server.

---

## 5. Automated Offline & Real-Binary Localhost QA Scope

Three complementary Python test suites validate the observer and launcher without launching a game, touching user credentials/installs/saves, or simulating rendered evidence:

```sh
python3 -I -m unittest discover -s qa -v
```

### What `qa/test_free_roam_integration.py` verifies with real binaries (no live game)

Using an ephemeral loopback UDP port (`127.0.0.1:<free_port>`), an isolated `0700` temporary root (`TMPDIR`, `HOME`, `XDG_CONFIG_HOME`, empty `--config`, temporary IPC files), and a throwaway `0600` ephemeral secret against the built Linux `coop-server` and `coop-client` binaries (`dist/linux/` preferred):

- **Real server role assignment in both topologies:** confirms that a `primary` client entering first receives `assigned_role: "primary"` and a subsequent `--role secondary` bot receives `assigned_role: "secondary"`, AND confirms the inverse topology where a `--role secondary` client enters first (`local_player_id: 1`, `assigned_role: "secondary"`) and a subsequent `--role primary` bot receives `assigned_role: "primary"` (`local_player_id: 2`) while the first client keeps `assigned_role: "secondary"`.
- **No-game fail-closed CLI checks:** `qa/run_free_roam_bot.py` (both normal execution and live `--dry-run`) rejects an unattached `primary` client (`follow-owner`/`standin-combat`), an unattached `secondary` client (`mirror-host`), and a missing IPC file without leaking the ephemeral secret, spawning a bot, or leaving `coop-qa-bot-*` temporary directories/IPCs behind.
- **Opposite & negative role fail-closed checks:** confirms CLI preflight rejects `mirror-host` against a `primary` client and rejects `standin-combat`/`follow-owner` against a `secondary` client without swapping roles; also confirms that spawning a duplicate-role bot (`--role primary` when `primary` is taken, or `--role secondary` when `secondary` is taken) causes the real server to assign the fallback role without stealing the existing client's role, and `wait_for_bot_ready` fails closed and tears down the bot and temp IPC cleanly.
- **Dry-run & static guardrails:** `--dry-run --skip-preflight` plans both topologies (`--role secondary` for `standin-combat`/`follow-owner`, `--role primary` for `mirror-host`) using `--secret-file` or `COOP_QA_SECRET` in a redacted `stdin-pipe` plan, while short durations (`mirror-host` `< 26 s`), unknown scenarios, and non-loopback `--server` targets fail closed with zero temp artifacts.
- **Real bot connection, secret hygiene, observer guard, and cleanup (both bot roles):** exercises `create_temp_bot_workspace`, `build_child_env`, `build_bot_client_command`, `deliver_secret_stdin`, `wait_for_bot_ready`, `inspect_ipc`, `build_observer_command`, and `stop_process` against the real localhost session:
  - Confirms real `--secret-stdin` authentication, expected `primary` or `secondary` role/player ID, and the live client observing `remote_count: 0 -> 1 -> 0`.
  - Confirms `/proc/<pid>/cmdline`, `/proc/<pid>/environ`, and bot logs do not expose the ephemeral secret or stripped `*SECRET*` variables.
  - Confirms `qa/one_game.py` independently rejects an unattached game IPC (`game not ready`) for both `follow-owner` and `mirror-host` even when both clients are connected.
  - Confirms wrong-secret handshakes fail closed without leaking secrets, `SIGTERM` produces a clean exit (`rc=0`, sending `Goodbye`), no bot/helper PID remains running, and temporary `coop-qa-bot-*` directories, IPC files, and `.lock` files are completely removed.

- **Real `movement-matrix` & IPC `v25` pass/fail checks (`2.0.0-beta.1`):** `TargetDebugMovementMatrixIntegrationTests` exercises compiled `coop-client` and `coop-server` on ephemeral loopback/IPC to verify IPC `v25` headers (`LARPC25`, `version: 25`, `struct_size: 74816`) and `"story"` JSON schema, `--require-combat-off` pass/fail, `--follow-ipc` fail-closed rejection against an unattached client, `qa/one_game.py` no-game gating, and full 60 ms `inspect --once --json` telemetry reception (`sprint`, post-`COAST_MS` `coast-stop`, `pause`/`resume`, `slow-walk`, `crouch-still`/`crouch-off`/`crouch-walk`, `jump-still`/`jump-moving`, `scenario-approach`/`scenario-cancel`/`scenario-hold`/`scenario-exit`, unarmed `ride`/`exit`, zero fabricated climb/swim flags, zero vertical Z snap). Separately, `DistLinuxRebuildSeparationTests` verifies fail-closed handling if an older client binary lacks the extended `inspect --json` remote telemetry fields. The packaged `2.0.0-beta.1` `dist/linux/coop-client` (and `dist/larp-coop-linux-x86_64.tar.gz`) includes IPC `v25`, `--secret-stdin`, `movement-matrix`, `--follow-ipc`, and all extended `inspect --json` telemetry fields natively.

### Interface limit without a live attached game

- Because neither `qa/run_free_roam_bot.py` nor `qa/one_game.py` allows (or should allow) bypassing real game attachment in live runs, an unattached `coop-client` always reports `attach_state: "None"` and `local.valid: false`.
- Consequently, `run_free_roam_bot.py` stops at `preflight_live_game` before spawning the bot or observer, and `qa/one_game.py` independently blocks before launching `coop-client bridge ... qa-peer`.
- Without launching a live game (and without fabricating synthetic game IPC state), automated localhost tests therefore cover **real server role assignment in both topologies, CLI preflight rejection, opposite/negative role enforcement, real `--secret-stdin` connection/auth, secret hygiene, observer no-game gating, and process/IPC teardown**, while full single-command execution of `standin-combat`, `follow-owner`, and `mirror-host` through `qa/one_game.py` (including live mirrored traffic/pedestrian spawning and visual checks) still requires a live attached game in free roam.

---

## 6. Known Limitations

1. **Requires a matching `2.0.0-beta.4` (`IPC v28`, `Wire v29`, `--secret-stdin`-capable) `coop-client` binary:** the launcher passes secrets over `stdin` (`coop-client --secret-stdin`) and never falls back to `--secret` on argv. Older IPC/wire versions fail closed when mixed with a Beta.4 session. Keep `larp-coop-launcher.ini` at `chmod 600` and use a dedicated throwaway test secret.
2. **IPC telemetry only — not visual verification:** `qa/one_game.py` validates IPC snapshots, heartbeats, queue drop counters, presence coverage, mirrored live ped/vehicle counts, wanted transitions, vehicle registration/exit, and seat/owner invariants. Visual animation quality (footwork, crouch stance, aim posture, visible vehicle damage/repair, smooth mirrored traffic/pedestrians, absence of clipping or flicker) still requires direct visual inspection in the running game window.
3. **One fixed role topology per run (no live role swapping):** `qa/run_free_roam_bot.py` never swaps the live game's role. Validating both the Owner perspective (`standin-combat`/`follow-owner`) and the Mirror perspective (`mirror-host`) with a single game instance requires two separate runs, starting the local client with `role=primary` for the first pass and `role=secondary` for the second pass.
4. **No mission, save-sync, or WAN chaos coverage:** free-roam loopback runs verify local single-machine behavior; story mission progression, save backup/restore, and WAN packet-loss/jitter behavior require separate dedicated tests.
5. **Test boundaries without a live game:** `qa/test_run_free_roam_bot.py` covers full `run_free_roam_trial` orchestration for both topologies, signal/timeout fallbacks, and config parsing using mocked `inspect` and `Popen` processes; `qa/test_free_roam_integration.py` validates real Linux `coop-server` + `coop-client` localhost role assignment (`primary` and `secondary` first), preflight rejection, opposite/negative role guards, `--secret-stdin` connection, secret hygiene, and cleanup, stopping honestly at the no-game interface boundary (`attach_state == "None"`). Full `standin-combat`, `follow-owner`, and `mirror-host` scenario completion and rendered visual confirmation still require executing against a live local game session.

---

## 7. Single-Game Package Verification & Full-Pop Real Capture -> Mirror Replay (`qa/full_pop_replay.py`)

To validate a packaged single-game build (`dist/linux` or extracted tarball) and test **100% genuine engine-generated Full-pool traffic, pedestrians, and police** with a single live `Secondary` game instance (`18 s` authentic Owner capture -> fail-closed validation -> `120 s` Mirror replay -> `25 s` post-exit `script_veh_used` drain):

1. **Offline single-game package verification (zero game launch, zero active port touch):**
   ```sh
   python3 qa/full_pop_replay.py --mode verify-package --package-dir dist/linux
   ```
   Optionally verify launcher INI permissions (`0600`) and DLL log header without touching live IPC:
   ```sh
   python3 qa/full_pop_replay.py --mode verify-package \
     --package-dir dist/linux --config <path/to/larp-coop-launcher.ini> --game-dir <path/to/game-dir>
   ```
2. **Offline ephemeral-loopback E2E (`port != 27060`, proves `95%`/`100%`, per-IDs, drain, and fail-closed abort before `sim_owner` claim on empty/stale captures):**
   ```sh
   python3 qa/full_pop_replay.py --mode isolated-test --package-dir dist/linux
   ```
3. **Live single-game trial (only after explicit confirmation, live game running in `role=secondary`, `PopProfile::Full`, `remote_count=0`, `party_wanted=0`):**
   ```sh
   python3 qa/full_pop_replay.py --mode live --confirm-live \
     --package-dir dist/linux --config <path/to/larp-coop-launcher.ini> \
     --capture-secs 18 --playback-secs 120 --drain-secs 25 \
     --out-json /tmp/beta4_fullpop_report.json --out-trace /tmp/beta4_fullpop_trace.jsonl
   ```
4. **Anonymous post-run log summary (Zero-Leak):**
   ```sh
   python3 qa/log_digest.py <path/to/session-logs-dir> --json
   ```
