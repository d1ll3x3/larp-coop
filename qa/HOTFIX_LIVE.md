# Hotfix `2.0.0-beta.3.1` — Live Single-Instance QA Report (Run #1 Street vs. Run #2 Flat Open Ground)

- **Build under test:** `2.0.0-beta.3.1` (protocol `v28`, IPC `v27` / `LARPC27`, `309_952` B, `PopProfile::Full = 4`), running from the isolated hotfix build:
  - Live DLL: `larp_coop.dll 2.0.0-beta.3.1` (SHA-256 `e456d80638...`, `299/299` natives, target binary `1.0.2.1`, BLAKE3 `b99f876b74d4a77f`).
  - Private Linux runnable bundle: `coop-server 2.0.0-beta.3.1` + `coop-client 2.0.0-beta.3.1` (`127.0.0.1:27060`, `tick=30Hz`, `pop=full`).
- **Companion reports:** [`HOTFIX.md`](HOTFIX.md) (DLL fail-closed vehicle-control hotfix & isolated packaging) and [`HOTFIX_NETWORK.md`](HOTFIX_NETWORK.md) (capability-based server/client/bot authority hotfix).
- **Constraints honored:** Strictly 1 live game instance across both runs (never launched or closed by QA), strictly 1 temporary bot at a time on isolated `0700` temp IPCs with stdin-only secret delivery, zero gunfire/weapons emitted, zero edits to the live session/saves/launcher `.ini`, zero edits to the original `2.0.0-beta.3` repository or `dist/`, and full cleanup of only our own temporary bot processes.
- **Outcome:** **PASS across BOTH Run #1 and Run #2 (`6/6` live scenario executions passed, `0` crashes, `0` zone authority flips, `0` IPC drops, `0` gunfire shots, and `19 -> 0` stuck-recovery relocates on flat open ground).**

---

## 1. Side-by-Side Comparison: Run #1 (City Street) vs. Run #2 (Flat Open Ground)

Both runs executed the exact same sequence against the same continuous `2.0.0-beta.3.1` session (`movement-matrix` `36 s` -> `follow-owner` `25 s` -> `anim-safe-unarmed` `36 s`, skipping armed `anim-matrix` fail-closed):

| Metric | Run #1 (Cluttered City Street) | Run #2 (Flat Open Ground) | Delta / Interpretation |
| --- | --- | --- | --- |
| World cell / zone | `(15, 15)` | `(14, 17)` | Distinct map cell; host remained continuous `owner=#1` (`ep=1..13`). |
| Local position & height (`Z`) | `[1946.4..1949.8, 2021.6..2027.0]`, **`Z = 6.9 m`** | `[1892.9..1898.5, 2287.4..2292.1]`, **`Z = 2.6..2.8 m`** | Flat open ground (`local_z == remote_z` within `0.1 m`). |
| Engine pool occupancy (`ped` / `veh`) | `46..57%` / `46..52%` | `14..17%` / `18..40%` | Lower ambient density on open flat ground. |
| `full_pop (owner)` peds (`det` / `elig=reg=mat`) | `227..341` / **`164..285`** | `79..107` / **`39..65`** | `100%` of eligible peds materialized in both (`ovf=0`, `defer=0`); Run #1 exceeded legacy `192` cap continuously. |
| `full_pop (owner)` vehs (`det` / `elig=reg=mat`) | `307..365` / **`9..26`** (`excl_invalid=10..50`) | `129..222` / **`7..11`** (`excl_invalid=16..19`) | `100%` of eligible vehicles materialized; hotfix invalid/non-`0x0C` filter active in both runs (`ovf=0`, `defer=0`). |
| Zone migrations / authority flips | **`0`** (`role_flips=0`, `auth_lost=0`) | **`0`** (`role_flips=0`, `auth_lost=0`) | Capability-based authority rock solid across all `6` headless bots. |
| **Stand-in `stuck recovery relocate` (log lines vs. `health` cumulative `stuck=`)** | **`12` log lines = `19` batched events** (`5` movement + `7` follow + `7` anim-safe; `health` `stuck=19`) | **`0` log lines = `0` events** (`health` stayed `stuck=19` through `12.0m`, `14.0m`, and `16.0m`) | **100% drop (`19 -> 0`)** — reconciles log `(Nx)` batching to exact `health` delta (`+0`) and proves Run #1 stuck recoveries were street/curb/prop collisions, not a locomotion defect. |
| Cumulative `pos_err` (ped median / veh median) | `4.63 m` / `1.25 m` (`n=172` / `n=16` at `10.0m`) | **`2.50 m` / `0.67 m`** (`n=346` / `n=50` at `16.0m`; `3.33 m` / `0.73 m` at `14.0m`) | Substantially tighter tracking on open flat terrain (`veh max 1.6 m`, `0` vehicle warps). |
| `movement-matrix` anim coverage *(telemetry only)* | `43%` (`2.8/6.4 s`), `re-entries 3/4`, `cancels 1/3`, `scenario 0%`, `multi-layer 72%` | **`76%` (`5.0/6.6 s`)**, **`re-entries 4/4`**, **`cancels 2/2`**, **`scenario 75%`**, **`multi-layer 97%`** | **+33 pp** jump once unobstructed by curbs/props. |
| `anim-safe-unarmed` anim coverage *(telemetry only)* | `69%` (`13.2/19.1 s`), `re-entries 5/8`, `cancels 2/4`, `jump 81%`, `melee-combat 50%`, `scenario 22%`, `task mirror 16%` | **`87%` (`16.4/18.8 s`)**, **`re-entries 6/8`**, **`cancels 4/4`**, **`jump 100%`**, **`melee-combat 100%`**, **`scenario 100%`**, **`task mirror 32%`** | **+18 pp** jump; `duck-crouch 99%`, `multi-layer >=2: 98%`, `move+crouch 98%`, `0 ms` onset on jump/melee/scenario. |
| Shared vehicle handoffs | `2` (`#1`, `#2`: `#2 -> #1`, `0` duplicates) | `+5` (`7` cumulative: `#1`/`#2` `#1 -> #2 -> #1`, `#2` despawned, `#3` spawned & handed `#2 -> #1`) | Full bidirectional shared-vehicle lifecycle (`#1 <-> #2`) verified live with `0` crashes. |
| Crashes / IPC queue drops / leftover bots | `0` / `0` / `0` | `0` / `0` / `0` | Crash log untouched (`5,912` B from pre-hotfix `2.0.0-beta.3`). |

---

## 2. Pre-Flight Readiness & Session Safety Gate

| Check | Result | Live Evidence |
| --- | --- | --- |
| Fresh `2.0.0-beta.3.1` DLL header verified | **PASS** | `larp_coop.dll 2.0.0-beta.3.1 (v2 Phase 1-3) loaded`, `299/299 commands`, `VEH crash guard: ARMED`, `world settled`, `auto role switch: active as primary`. |
| Run #1 continuous `>= 10.5 s` free-roam gate | **PASS** | `LARPC27` v27 (`309_952` B), `Attached`, `primary`, `Full`, `cell (15, 15)`, `pos [1946.4, 2027.0, 6.9]`, `remote_count=0`, `story.phase=Idle`, `in_mission=false`, `in_cutscene=false`, `paused=false`, `game_hb` advancing (`2600 -> 5980`). |
| Run #2 continuous `>= 10.5 s` free-roam gate | **PASS** | Same live session relocated to flat open ground: `Attached`, `primary`, `Full`, `cell (14, 17)`, `pos [1892.9, 2292.1, 2.6]`, `remote_count=0`, `game_hb` advancing (`23197 -> 24914 -> 32389`, `~41 Hz`). |
| `run_free_roam_bot.py --dry-run` (both runs) | **PASS** | `secret_source: "launcher-ini"`, `secret_delivery: "stdin-pipe"` (zero secret leakage), `server: "127.0.0.1:27060"`, `feature_flags: 63999`, `combat_enabled: true`. |
| Crash log & host play log integrity | **PASS** | `0` crashes, `0` exceptions across the session. Crash log remained untouched (`5,912` B from the prior pre-hotfix `2.0.0-beta.3` run). |

---

## 3. Detailed Execution Log — Run #1 (`cell (15, 15)`, `Z = 6.9 m`, `t = 218 .. 519 s`)

| # | Scenario | Duration | Bot Name | Outcome | Presence / Stand-In Visibility | Authority Loss | Gunfire / Weapons | Shared Vehicle |
| --- | --- | ---: | --- | --- | --- | ---: | --- | --- |
| 1.1 | `movement-matrix` | `36 s` | `QABot` (`#2`) | **PASS (`rc=0`)** | `remote 565/565 (100.0%, 0 gaps)`, `stand_in 565/565 (100.0%, 0 gaps)`, `nearby 565/565`, `follow 565/565`, `vis=Some(true)`, `dist=6.8 m` | `0` (`owner=#1`) | `0` shots (`unarmed_verified=true`) | `vehicle #1` spawned, driven (`seat -1`), exited cleanly, handed off to `#1` (`no recreation`) |
| 1.2 | `follow-owner` | `25 s` | `QABot` (`#2`) | **PASS (`rc=0`)** | `remote 98/98 (100.0%, 0 gaps)`, `stand_in 98/98 (100.0%, 0 gaps)`, `nearby 98/98`, `follow 98/98`, `vis=Some(true)` | `0` (`owner=#1`) | `0` shots (unarmed) | — |
| 1.3a | Built-in `anim-matrix` | — | — | **SKIPPED (`SHOTS_GUARD`)** | — | — | Skipped fail-closed (`combat_enabled=true`, phases 2 & 6a fire pistol shots) | — |
| 1.3b | `anim-safe-unarmed` (Option B QA peer) | `36 s` | `AnimSafeBot` (`#2`) | **PASS (`rc=0`)** | `remote 72/72 (100.0%)`, `stand_in 71/72 (98.6%)`, `anim.valid 71/72`, `vis=Some(true)`, `dist=5.0 m` | `0` (`owner=#1`) | `0` shots, `weapon_hash=0` on every sample (`1,084` Option B slots, `180` edges) | `vehicle #2` spawned, driven unarmed, exited cleanly, adopted in place (`empty, no duplicate`) & handed off to `#1` |

- **Run #1 kinematics & maneuvers:** `movement-matrix` recorded all `21` observer markers (`travel_m = 63.965 m`, `heading_turn_rad = 26.373`, `max_sprint_speed_mps = 5.6 m/s`, `orphan_stand_in_frames = 0`, `seat_conflicts = 0`). `anim-safe-unarmed` completed all `6/6` unarmed phases (`0x3f`).
- **Run #1 stuck recoveries (exact log-to-`health` reconciliation):** `12` logged `stuck recovery relocate` lines carrying batched `(Nx)` counts — `movement-matrix` (`1+1+1+2 = 5`), `follow-owner` (`1+3+3 = 7`), `anim-safe-unarmed` (`1+1+2+1+2 = 7`) — totaling **`19` cumulative events** (`max_jump = 7.7 m`, last event at `t = 512.606 s`, matching `health [periodic 10.0m]` `stuck=19` at `629.198 s` to the exact integer).

---

## 4. Detailed Execution Log — Run #2 (`cell (14, 17)`, `Z = 2.6..2.8 m`, `t = 748 .. 904 s`)

| # | Scenario | Duration | Bot Name | Outcome | Presence / Stand-In Visibility | Authority Loss | Gunfire / Weapons | Shared Vehicle |
| --- | --- | ---: | --- | --- | --- | ---: | --- | --- |
| 2.1 | `movement-matrix` | `36 s` | `QABot` (`#2`) | **PASS (`rc=0`)** | `remote 575/575 (100.0%, 0 gaps)`, `stand_in 574/575 (99.8%, 0 gaps after spawn tick)`, `nearby 574/575`, `follow 574/575`, `vis=Some(true)`, `dist=6.6 m` | `0` (`owner=#1`) | `0` shots (`unarmed_verified=true`) | Reused `vehicle #1` & `#2` (`#1 -> #2 -> #1` handoffs, `0` seat conflicts, `no recreation`) |
| 2.2 | `follow-owner` | `25 s` | `QABot` (`#2`) | **PASS (`rc=0`)** | `remote 99/99 (100.0%, 0 gaps)`, `stand_in 99/99 (100.0%, 0 gaps)`, `nearby 99/99`, `follow 99/99`, `vis=Some(true)` | `0` (`owner=#1`) | `0` shots (unarmed) | — |
| 2.3a | Built-in `anim-matrix` | — | — | **SKIPPED (`SHOTS_GUARD`)** | — | — | Skipped fail-closed (`combat_enabled=true`) | — |
| 2.3b | `anim-safe-unarmed` (Option B QA peer) | `36 s` | `AnimSafeBot` (`#2`) | **PASS (`rc=0`)** | `remote 72/72 (100.0%)`, `stand_in 71/72 (98.6%)`, `vis=Some(true)`, `dist=7.9 m` | `0` (`owner=#1`) | `0` shots, `weapon_hash=0` on every sample (`1,086` Option B slots, `180` edges) | `vehicle #2` despawned cleanly (`nobody streams it`); `vehicle #3` spawned, driven unarmed, exited cleanly, handed off `#2 -> #1` (`no recreation`) |

- **Run #2 kinematics & maneuvers:** `movement-matrix` recorded all `21` observer markers (`heading_turn_rad = 28.696`, `max_sprint_speed_mps = 5.6 m/s`, `paused_seen = true`, `resumed_after_pause = true`, `orphan_stand_in_frames = 0`, `seat_conflicts = 0`). Note: `travel_m = 3,049.643 m` includes the initial frame-0 remote origin snap (`~2,984 m` from `[0,0,0]` to `[1905.2, 2297.4, 2.6]` on the very first observer frame before `--follow-ipc` re-anchoring completed, plus `~65 m` actual travel). `anim-safe-unarmed` completed all `6/6` unarmed phases (`0x3f`).
- **Run #2 `follow-owner` scope note:** In `coop-client/src/bridge.rs`, `follow-owner` publishes a **simple fixed world-space offset** (`local.pos = [origin.x + 12.0, origin.y + 4.0, origin.z]`, `~12.65 m` away at the owner's `Z`, zero scripted velocity/maneuvers) refreshed on each advancing host heartbeat. It therefore validates continuous nearby stand-in presence/tracking rather than obstacle avoidance or scripted animations.
- **Run #2 stuck recoveries (exact log-to-`health` reconciliation):** **`0` logged lines / `0` events across all 3 scenarios**; cumulative `health` `stuck=` stayed strictly flat at `19` across `10.0m` (`629.198 s`), `12.0m` (`749.211 s`), `14.0m` (`869.223 s`), and post-run `16.0m` (`989.248 s`, delta **`+0`**).
- **Run #2 `full_pop (owner)` & post-run engine health (`health [periodic 16.0m]`, `t = 989.248 s`):**
  - `tps/min = 1.19` (down from `2.25` in Run #1 because `0` new teleports occurred in Run #2), `relocs = 0`, `zones = 0 (role_flips = 0)`, `col_hold = 0 (to = 0)`.
  - Cumulative `pos_err`: `ped = 2.50 m / 6.95 m (max 10.5 m, n=346)` (down from `4.63 m` median after Run #1), `veh = 0.67 m / 1.46 m (max 1.6 m, n=50)` (down from `1.25 m` median after Run #1).
  - `peaks`: `script_veh = 8/100 (cur 7)`, `veh = 379/700 (cur 141)`, `ped = 411/600 (cur 103, limit 600)`, `frag = 4%`, `pend_veh = 0/100`, `ref_pool = 41% (cur 14%)` — **`0` `[POOL_WARN]`** across the entire session.
  - `rotation_turns_total` advanced cleanly to `73,255`, `create_failures_total = 0`, `g2c_dropped = 0`, `c2g_dropped = 0`, `rtt avg=2ms/max=5ms`.

---

## 5. Animation Coverage Telemetry Across Both Runs (`[telemetry-only; NOT visual validation]`)

| Run / Bot | Summary Line | Per-Family & Multi-Layer Overlaps |
| --- | --- | --- |
| Run #1 `QABot` (`movement-matrix`, `254.891 s`) | `family time 43% (2.8/6.4 s)` \| `re-entries 3/4`, `cancels 1/3` (`avg 0 ms`) | `duck-crouch 100% (3/3 ep)`, `climb-jump 56% (2/2 ep)`, `scenario-activity 0% (0/2 ep)`; `overlap any >=2: 72%`, `move+crouch: 100%`. |
| Run #2 `QABot` (`movement-matrix`, `784.603 s`) | **`family time 76% (5.0/6.6 s)`** \| **`re-entries 4/4`**, **`cancels 2/2`** (`avg 56 ms`) | `duck-crouch 94% (3/3 ep)`, **`scenario-activity 75% (1/2 ep)`**, `climb-jump 49% (1/2 ep)`; **`overlap any >=2: 97% (2/2 ep)`**, `move+crouch: 95% (1/1 ep)`. |
| Run #1 `AnimSafeBot` (`anim-safe-unarmed`, `514.754 s`) | `family time 69% (13.2/19.1 s)` \| `transitions 1/1`, `re-entries 5/8`, `cancels 2/4` (`avg 9 ms`) | `duck-crouch 99% (4/4 ep)`, `climb-jump 81% (2/2 ep)`, `melee-combat 50% (2/3 ep)`, `scenario-activity 22% (1/1 ep)`, `melee-strike 0% (0/3 ep)`; `overlap any >=2: 98%`, `move+crouch: 99%`; task mirror `16% (1.2/7.5 s)`. |
| Run #2 `AnimSafeBot` (`anim-safe-unarmed`, `904.004 s`) | **`family time 87% (16.4/18.8 s)`** \| `transitions 1/1`, **`re-entries 6/8`**, **`cancels 4/4`** (`avg 98 ms`) | `duck-crouch 99% (4/4 ep)`, **`climb-jump 100% (2/2 ep, 0 ms)`**, **`melee-combat 100% (3/3 ep, 0 ms)`**, **`scenario-activity 100% (1/1 ep, 0 ms)`**, `melee-strike 0% (0/3 ep)`; **`overlap any >=2: 98% (5/5 ep)`**, **`move+crouch: 98% (3/3 ep)`**; task mirror **`32% (2.4/7.4 s)`**. |

---

## 6. Observed Anomalies, Honest Boundaries & Post-Run State

1. **Terrain sensitivity confirmed (`19 -> 0` stuck recoveries):** Moving from the cluttered street in Run #1 (`Z = 6.9 m`) to flat open ground in Run #2 (`Z = 2.6..2.8 m`) eliminated **100%** of stand-in stuck-recovery relocates and raised animation telemetry coverage sharply (`43% -> 76%` on `movement-matrix`, `69% -> 87%` on `anim-safe-unarmed`).
2. **Untargeted air-melee sub-task (`melee-strike 0%` vs. `melee-combat 100%` in Run #2):** Consistent across both runs (`fallback untargeted retry` on untargeted swings into open air); matches pre-hotfix `2.0.0-beta.3` behavior.
3. **Frame-0 `travel_m` artifact in Run #2 (`3,049.643 m`):** Caused by a single sample at `t = 0` before `--follow-ipc` re-anchoring completed (observer recorded `remote 575/575`, `stand_in 574/575`, `0` gaps afterward).
4. **Clean disconnect without authority loss != forced `Owner -> Mirror` zone handover:** Keeping `owner=#1`, `zone_migrations = 0`, and `role_flips = 0` across all `6` headless bot joins/disconnects (`ep = 1..13`) verifies **authority stability against non-population guests** (the server capability hotfix), and does **not** equate to executing a live forced `Owner -> Mirror` zone handover with full-pool vehicle adoption. The DLL's fail-closed `Owner -> Mirror` adoption path remains verified by the `4` DLL unit regressions (`336/336` Linux, `344/344` Wine MSVC) and the release `.text` proof (`0` `SetVehicleSteerBias` calls, see [`HOTFIX.md`](HOTFIX.md)), and can be exercised live in a 2-instance session or an explicit `mirror-host` (`sim_owner=true`) trial.
5. **Visual verification boundary:** Telemetry confirms stand-in presence, Option B packet delivery, and native task activation, but **does not replace human on-screen observation** of motion smoothness.
6. **Final integrity & reopening the isolated `2.0.0-beta.3.1` launcher:**
   - `.local-beta3-hotfix/dist/PACKAGES-SHA256SUMS.txt`: **`9/9 OK`**; packaged `dist/shared/larp_coop.dll`, staged private `mods/larp_coop.dll`, and installed game-folder `larp_coop.dll` are bit-identical (`e456d806387774b1e1adc4a19b7f51d8098097699dccdfb27ce2894fa4eae3b3`).
   - Post-test live state verified clean: `attach=Attached`, `remote_count=0`, `stand_ins=0`, `owner_id=1`, `is_owner=true`, `g2c_dropped=0`, `c2g_dropped=0`, `0` crashes, `0` leftover QA bot processes.
   - To reopen the isolated `2.0.0-beta.3.1` launcher later (separate from the untouched `2.0.0-beta.3` original launcher): launch `~/.local/share/larp-supervision/beta3.1-play/coop-launcher` from that directory (it loads its local `0600` `larp-coop-launcher.ini` and bundled `2.0.0-beta.3.1` `coop-server`, `coop-client`, and `mods/larp_coop.dll`).
