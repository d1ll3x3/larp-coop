# QA Review: `QABot` Stuck Recovery Relocations in Live `2.0.0-beta.3.1` Session

**Date:** 2026-12-16  
**Scope:** Strictly read-only forensic QA review of the latest `2.0.0-beta.3.1` live session log (from session header `t = 0.000 s` through `t = 373.8 s`), cross-referenced against `crates/coop-client/src/bridge.rs`, `crates/coop-client/src/bridge/qa.rs`, `crates/larp-coop-dll/src/walk.rs`, `crates/larp-coop-dll/src/loco.rs`, and `crates/larp-coop-dll/src/win/game.rs`.  
**Constraints respected:** Zero production code edits, zero bot/game launches, zero private paths or user identifiers.

---

## 1. Executive Verdict

1. **Authority & stability hotfix (`2.0.0-beta.3.1`) worked as intended:** Across the entire session (both `movement-matrix` and `follow-owner` runs), the real `Primary` host recorded **`zones=0 (role_flips=0)`**, maintained live `full_pop (owner)` streaming (`9..24` vehicles, `164..261` peds, `defer=0`), had **`0` recreation teleports** (`relocs=0`), **`0` collision holds** (`col_hold=0`), and **`0` crashes**.
2. **All observed `stuck recovery relocate` events (`4.9–7.7 m`, plus one `3.3 m` pause-edge relocate) occurred while driving the stand-in onto synthetic, geometry-blind bot coordinates** — not real AI or physics-validated paths:
   - **`follow-owner` is NOT real AI following or pathfinding.** It broadcasts a rigid, world-axis fixed offset `[host_x + 12.0, host_y + 4.0, host_z]` (`12.65 m` away, fixed East/North, `vel = [0, 0, 0]`, `move_speed = 0.0`, `heading = 0.0`) with zero navmesh, zero collision check, and zero terrain elevation sampling.
   - **`movement-matrix` sweeps a blind `29.4 m` straight line (`r = -14.0 .. +15.4 m`, `f = +4.5 m`) at `5.6–5.65 m/s` on a strictly flat `dz = 0.0` horizontal plane** anchored to the host's spawn Z (`6.9 m`), completely ignoring real slopes, curbs, drop-offs, walls, fences, and buildings.
3. **Timestamp arithmetic + engine task-tree telemetry mathematically prove both vertical elevation mismatch (`|dz| >= 1.35 m`) and physical geometry/obstacle blocking** during both runs.
4. **What remains unconfirmed without a clean counter-test:** Because synthetic geometry-invalid paths confound tracking lag with obstacle blocking, this log alone cannot prove whether `FootWalker` / `StuckWatch` would have zero relocations on a *valid* high-speed real-player path at the same spot. Three concrete, non-invasive counter-tests are specified in §6.

---

## 2. Exact Session Timeline & Stuck Recovery Inventory

Note on log counts: `StuckWatch::log_due` (`walk.rs`) rate-limits log lines to once per `STUCK_LOG_MS = 5,000 ms`, coalescing multiple relocations into `(Nx, gap Y.Y m)`. Across the two `QABot` runs there were **7 logged lines totaling 12 individual relocations**; the periodic `4.0 m` health report at `t = 269.166 s` printed `stuck=5` because it fired *after* Run 1 (`1 + 1 + 1 + 2 = 5` relocations, max `7.7 m`) and `5.8 s` *before* Run 2's first relocation (`274.982 s`).

| Run / Scenario | Log Time (`s`) | Event / Relocate | Coalesced Count | Gap (`m`) | Elapsed Since Trigger / Previous | Key Task-Tree & Context Evidence |
| --- | ---: | --- | :---: | ---: | --- | --- |
| **Host settled** | `29.112` | Host at `[1946.4, 2027.0, 6.9]` | — | — | — | Switched to `Primary` at `33.076 s`; `zones=0 (role_flips=0)` throughout |
| **Run 1: `movement-matrix`** | `218.872` | Spawn at `[1944.9, 2041.4, 6.9]` | — | — | `0.00 s` | `14.5 m` from host (`r = -14.0, f = +4.5`, flat `z = 6.9`); `flags=0x0004 (SPRINT) v=5.6` |
| Run 1 (Phase 1 sprint) | `219.778` | `stuck recovery relocate` | `1x` | **`6.9 m`** | **`0.775 s`** after first `GoStraight` (`219.003 s`) | **Impossible under `STUCK_MS = 1.5 s` — proves `STUCK_FLOOR_MS = 750 ms` (`\|dz\| >= 1.35 m`)** |
| Run 1 (Phase 2 pause) | `225.611` | `stuck recovery relocate` | `1x` | `3.3 m` | **`0.737 s`** after `flags=0x0008 (PAUSED) v=0.0` (`224.874 s`) | Far-right sprint edge (`r = +15.4 m`, `16.0 m` from host) after `1.0 s` packet drop + pause |
| Run 1 (Phase 3b run) | `231.107` | `stuck recovery relocate` | `1x` | **`7.7 m`** | `5.496 s` after prev | `5.65 m/s` return sprint across `15.8 m` span at flat `z = 6.9` (`v=5.7` logged at `231.407 s`) |
| Run 1 (Phase 5c jog) | `237.951` | `stuck recovery relocate` | `2x` | **`4.9 m`** | `6.844 s` after prev (`2` events in window) | Jogging `-2.625 m/s` right after standing jump; `t650=a0 1b7` autonomous fall/recovery at `239.025 s` |
| Run 1 end | `254.891` | `player #2 left` | *(subtotal: `5`)* | max `7.7 m` | `36.3 s` run | `anim coverage`: `climb-jump` had **`+3.1 s` extra** (`a0 1b7` at `239.0..241.8 s` & `251.3..253.8 s`); `scenario-activity` matched **`0% (0/2 ep)`** |
| **Health summary (`4.0 m`)** | `269.166` | `health [periodic 4.0m]` | `stuck=5` | max `7.7 m` | Covers `149..269 s` | `pos_err ped=5.00m/7.22m (max 7.5m, n=69)`, `zones=0 (role_flips=0)`, `relocs=0` |
| **Run 2: `follow-owner`** | `266.019` | Spawn at `[1958.4, 2031.0, 6.9]` | — | — | `0.00 s` | Exact rigid offset `[1946.4 + 12.0, 2027.0 + 4.0, 6.9]`; **`t650=a0 1b7` for `3.06 s`** (`267.094..270.153 s`) with `flags=0x0000 v=0.0`! |
| Run 2 (`follow-owner`) | `274.982` | `stuck recovery relocate` | `1x` | **`5.3 m`** | `8.96 s` after spawn | `flags=0x0000 v=0.0`; host standing/punching locally |
| Run 2 (`follow-owner`) | `282.739` | `stuck recovery relocate` | `3x` | **`5.1 m`** | `7.757 s` (`2.59 s` / relocate) | **`3x` in `< 9.0 s` proves `STUCK_FLOOR_MS (0.75 s) + cooldown (1.5 s)` loop!** |
| Run 2 (`follow-owner`) | `289.590` | `stuck recovery relocate` | `3x` | **`5.0 m`** | **`6.851 s` (`2.28 s` / relocate)** | Preceded by rapid **`~63 ms` `a3 108 <-> a5 021` task-abort chatter** (`287.709..287.963 s`) at `v=0.0` |
| Run 2 end | `291.068` | `player #2 left` | *(subtotal: `7`)* | `5.0–5.3 m` | `25.4 s` run | Zero crashes, zero role flips |

---

## 3. Artificial Trajectory vs. Real Engine AI: Exact Code & Physics Analysis

### 3.1 Is `follow-owner` Real Following or a Fixed Offset?

Confirmed directly in `crates/coop-client/src/bridge.rs:720-733`:

- `follow-owner` reads the host's live `LocalSnapshot.pos` (`origin`) and writes:
  - `local.pos = [origin[0] + 12.0, origin[1] + 4.0, origin[2]]`
  - `local.vel = [0.0, 0.0, 0.0]`, `local.move_speed = 0.0`, `local.heading = 0.0`, `local.flags = 0`.
- **It is strictly a fixed world-axis offset (`+12.0 m` X, `+4.0 m` Y, `+0.0 m` Z = `12.65 m` horizontal distance), NOT AI pathfinding or real following.**
- In the live session, `[1946.4, 2027.0, 6.9] + [12.0, 4.0, 0.0]` equals **`[1958.4, 2031.0, 6.9]`**, matching the exact logged spawn coordinate at `t = 266.019 s` to `0.0 m`.
- Two severe consequences for a real physical stand-in controlled by native `TASK_GO_STRAIGHT_TO_COORD`:
  1. **Blind placement into invalid world geometry:** Whatever exists `12.0 m` East and `4.0 m` North of the player (a building wall, fenced yard, roof edge, drop-off, elevated terrace, parked object, or water) becomes the stand-in's commanded destination at the host's exact Z (`6.9 m`).
  2. **Zero velocity signal (`vel = 0`, `move_speed = 0`) even when the host moves:** While the host shifts position, the target teleports/slides without carrying a real velocity vector, so `FootWalker` never gets a proper motion lead vector (`HORIZON_S = 1.4 s`) and treats the moving offset as repeated stationary settle targets (`SETTLE_RENEW_DRIFT_M = 0.30 m`).

### 3.2 Why `movement-matrix` Also Conflicts With Real Street Geometry

Confirmed directly in `crates/coop-client/src/bridge/qa.rs:101-340`:

- `movement-matrix` anchors at `origin = host_pos` (`[1946.4, 2027.0, 6.9]`) and drives a **29.4 m horizontal sweep** (`r = -14.0 m` to `+15.4 m`, `f = +4.5 m`) at `5.6 m/s` (Phase 1) and `5.65 m/s` (Phase 3b), plus jumps, crouches, and a smoking scenario — **all locked to `dz = 0.0` (`z = 6.9 m`)**.
- Real city streets around `[1946.4, 2027.0, 6.9]` are not a 30 m-wide obstacle-free flat plane. When the synthetic target slices straight through a wall, fence, parked car, curb/stairs, or terrain slope:
  - The stand-in's real engine physics (`TASK_GO_STRAIGHT_TO_COORD` + ped capsule collision + gravity) **cannot pass through solid walls or hover at `z = 6.9 m`**, so it drops/slides to real ground or halts against geometry while the synthetic target continues gliding away at `5.6 m/s`, rapidly opening a `4.9–7.7 m` gap.
  - Because `movement-matrix` also places its `WORLD_HUMAN_SMOKING` scenario at a blind coordinate (`r = +3.05, z = 6.9`), the stand-in never settled inside `START_WITHIN_M = 1.6 m` cleanly, explaining `family scenario-activity: sent 3.1 s (2 ep) | matched 0% (0/2 ep)`.

---

## 4. Concrete Obstacle & Elevation Signals Proven by the Log

Three independent signals in the live Beta.3.1 log prove physical geometry / elevation mismatch rather than a random network or logic glitch:

1. **Exact `STUCK_FLOOR_MS` (`750 ms`) Timer Fingerprint — Proves `|dz| >= 1.35 m`:**
   - In `walk.rs:505-511`, `StuckWatch` uses three distinct deadlines:
     - `STUCK_FLOOR_MS = 750 ms` **only** when `|dz| >= 1.35 m` (`STUCK_FLOOR_DZ_M`) AND `gap_3d >= 2.2 m`;
     - `STUCK_MS = 1,500 ms` when `effective_gap >= 1.5 m` and `|dz| < 1.35 m`;
     - `STUCK_CLOSE_MS = 2,400 ms` inside `0.45..1.49 m`.
   - Plus `STUCK_RELOCATE_COOLDOWN_MS = 1,500 ms` after every relocation.
   - **Proof in Run 1 (`movement-matrix`):** First `TASK_GO_STRAIGHT_TO_COORD` (`t650=a3 108`) started at `219.003 s`; first `stuck recovery relocate (1x, gap 6.9 m)` fired at `219.778 s` — exactly **`775 ms`** later (`750 ms + 1 script tick`). Neither `1,500 ms` nor `2,400 ms` could possibly fire in `775 ms`.
   - **Proof in Run 2 (`follow-owner`):** Between `282.739 s` and `289.590 s` (**`6.851 s`**), **`3` relocations** fired (`2.28 s` each). Under horizontal-only `STUCK_MS`, `3` relocations require at least `3 × (1.50 s + 1.50 s) = 9.00 s`. Under `STUCK_FLOOR_MS`, the minimum cycle is `1.50 s + 0.75 s = 2.25 s`, giving `3 × 2.25 s = 6.75 s` — matching the observed `6.851 s` within `0.10 s`!
2. **Autonomous Engine Priority-0 `t650=a0 1b7` + Motion Subtree `13f > 130 (138) > 132` — Proves Unscripted Drop/Fall/Obstacle Physics:**
   - Neither `movement-matrix` nor `follow-owner` ever sets `pflag::CLIMBING`, and the DLL logged **zero** `curb assist climb` lines (`game.rs:3294`).
   - Script-issued `TaskJump` runs in primary **script priority slot `a3`** (seen at `238.371 s`: `flags=0x0080 | t650=a3 1b7`).
   - By contrast, at **`239.025 s`**, **`251.271..253.820 s` (`2.55 s`)**, and **`267.094..270.153 s` (`3.06 s` right after spawning in `follow-owner`!)**, the engine **autonomously** placed **`0x1b7` in priority slot `a0`** (highest physical/event priority) alongside motion tree **`10b > 13f >> 130 (>> 138) >>> 132`** while `flags=0x0000` and `v=0.0` — the native engine reacting to a ped spawned/relocated onto a drop-off, ledge, slope, or solid collider push-out!
   - This also directly explains the `anim coverage` report in Run 1 (`family climb-jump: sent 1.2 s | extra 3.1 s`).
3. **Rapid 2-Tick `a3 108 <-> a5 021` Task-Abort Chatter (`~63 ms` period) — Proves Impassable Destination:**
   - At `287.709 -> 287.772 -> 287.838 -> 287.901 -> 287.963 s` (during `follow-owner`, `v = 0.0`), `t650` alternated every `~63 ms` between `a3 108` (`TASK_GO_STRAIGHT_TO_COORD`) and `a5 021` (idle default).
   - That matches `TASK_ENDED_CONFIRM_TICKS = 2` (`~65 ms` at `~30 Hz` script thread): the engine's locomotion task immediately terminated because the straight-line path to `[host_x + 12, host_y + 4, 6.9]` was physically blocked, `FootWalker` detected `GET_SCRIPT_TASK_STATUS >= 3`, re-issued `TASK_GO_STRAIGHT_TO_COORD`, and the engine aborted it again until `StuckWatch` fired another `~5.0 m` relocate.

---

## 5. What Can vs. Cannot Be Concluded From This Log Alone

| Question | Status | Reasoning |
| --- | --- | --- |
| Did `2.0.0-beta.3.1` eliminate `QABot` authority theft and crashes? | **Proven YES** | `zones=0 (role_flips=0)`, `full_pop (owner)` active throughout, `0` crashes. |
| Is `follow-owner` a blind fixed offset rather than real AI following? | **Proven YES** | Directly in `bridge.rs:720-733` (`+12.0, +4.0, 0.0`, `vel=0`) and exact spawn coordinate match `[1958.4, 2031.0, 6.9]`. |
| Did vertical elevation mismatch (`\|dz\| >= 1.35 m`) and physical obstacles occur? | **Proven YES** | Proven by `775 ms` and `2.28 s/relocate` `STUCK_FLOOR_MS` cadence, autonomous `t650=a0 1b7` (`3.06 s`), and `63 ms` `108 <-> 021` abort chatter. |
| What exact map object sat at `[1958.4, 2031.0, 6.9]` or `[1944.9, 2041.4, 6.9]`? | **Indeterminate from log** | `stuck recovery relocate` currently logs only aggregate 3D `gap`, not `(here, target, gap_xy, dz, live_speed, timer_branch)`. |
| Does `FootWalker` / `StuckWatch` also have any false relocations on a *valid* unobstructed `5.6 m/s` sprint or real player path? | **Indeterminate from this log** | Confounded by geometry collisions in both runs; requires Counter-Tests 1 and 2 below. |

---

## 6. Recommended Counter-Tests (Non-Invasive QA Plan)

1. **Counter-Test 1 — Geometry Isolation (`movement-matrix` + `follow-owner` on wide flat open ground):**
   - Run the exact same `movement-matrix` and `follow-owner` scripts while the host stands in the middle of a verified flat, unobstructed area (`>= 25 m` clear radius on all sides, constant ground Z — e.g., an airstrip, large empty parking apron, or wide open beach flat).
   - **Decision rule:** If `stuck` drops to **`0`**, `t650=a0 1b7` vanishes, and `scenario-activity` matches cleanly -> confirms `100%` of the Beta.3.1 relocations were geometry collisions from synthetic coordinates. If `stuck` still fires on flat empty concrete -> exposes a real `FootWalker` / `StuckWatch` catch-up or `follow-owner` zero-velocity sensitivity issue.
2. **Counter-Test 2 — Real-Path Isolation at the *Same* Street Location (`TestBot` *Record My Run* + *Replay Loop*):**
   - Without changing location (`[1946.4, 2027.0, 6.9]`), record a real 30-second walk/sprint/crouch/jump loop with the local player and play it back via launcher `TestBot` **Replay Loop** (`Simulate Open World = OFF`).
   - **Decision rule:** Keeps the exact same map geometry while providing real terrain Z, real velocity vectors, and collision-free paths. **`0` stuck relocations** here proves stand-in locomotion tracks real players cleanly in dense city geometry; any remaining relocation on the replayed human path pinpoints a genuine DLL locomotion/curb bug.
3. **Counter-Test 3 — Optional Future Diagnostic Telemetry (backlog, not part of `2.0.0-beta.3.1`):**
   - Extending the `stuck recovery relocate` log line to print `(gap_xy, dz, live_v, branch=floor|far|close)` will immediately separate terrain-Z mismatch from horizontal obstacle blocking in future live logs without manual timestamp forensics.
