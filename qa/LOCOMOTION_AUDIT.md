# On-Foot Locomotion & Partial-Loss Audit (`2.0.0-alpha.56`)

Read-only code audit and offline deterministic probe report covering on-foot player coasting vs. stale velocity, locomotion arbitration, task churn, stuck recovery, and partial `PlayerState` loss while the UDP session link remains alive.

- **Baseline audited:** dirty working tree on `2.0.0-alpha.56` (protocol `v25`, IPC `v24`). No production code modified; no version bump; no live game launches or mission runs.
- **Isolated probes added:** `crates/coop-proto/tests/locomotion_audit.rs` (existing `coop_proto` public APIs only).
- **Offline verification executed:**
  - `cargo test --locked --offline -p coop-proto --test locomotion_audit` — **9 passed, 0 failed**.
  - `cargo test --locked --offline -p larp-coop-dll --lib loco::` — **6 passed, 0 failed**.
  - `cargo test --locked --offline -p larp-coop-dll --lib ped_anim::` — **6 passed, 0 failed**.
  - `cargo test --locked --offline -p larp-coop-dll --lib walk::` — **26 passed, 0 failed**.

---

## 1. Executive Summary

### Verified Findings (Code Inspection + Offline Probes)

1. **Stale velocity persists for `4,500 ms` after position coasting freezes at `250 ms` (`crates/coop-proto/src/interp.rs:277-306`).**
   `Track::sample()` clamps linear extrapolation at `COAST_MS = 250.0 ms`, freezing `s.pos` at `newest.pos + newest.vel * 0.250`, but leaves `s.vel`, `s.move_speed`, `s.heading`, `s.flags` (`SPRINT`, `AIM`, `MELEE`, `CLIMBING`, `SWIMMING`, `JUMPING`), `s.move_sub`, and `s.tasks` completely untouched until `STALE_MS = 4,500 ms`. By contrast, Phase 4 population interpolation (`PopPedInterp` / `PopVehInterp` in `crates/coop-client/src/client.rs:81-94`) already uses `damped_coast`, smoothly zeroing velocity by `240 ms`.
2. **`slot.age_ms` is computed by `coop-client` but never checked by stand-in locomotion (`crates/coop-client/src/client.rs:1895-1921`, `crates/larp-coop-dll/src/win/game.rs:5003`).**
   `coop-client` discards `Shown` (`peer.track.at()`), writes `slot.age_ms`, and flips `age_ms = u32::MAX` only after `STALE_MS` (`4,500 ms`). The DLL checks only `slot.age_ms < u32::MAX`, so stand-in locomotion treats a `3,000 ms`-silent slot as freshly moving, then **destroys the stand-in (`Avatar::remove()`) at `4,501 ms` while the session link is still alive** (`SERVER_TIMEOUT_MS = 8,000 ms`).
3. **Critical arbitration amnesia & 100 Hz task-churn storm on non-Locomotion fallbacks (`crates/larp-coop-dll/src/ped_anim.rs:163`, `crates/larp-coop-dll/src/win/game.rs:758-762, 1886-1950, 2944-2960`).**
   `PedAnimArbiter::step()` sets `forget_walk = changed || next != OnFootMode::Locomotion`. Every tick where `mode != Locomotion`, `game.rs:1887` calls `self.forget_orders()` — wiping `self.walker`, `self.swim_walk`, and `self.stuck` **before** dispatching the mode handler:
   - `OnFootMode::Scenario` during `ScenarioStep::Approach` (`gap > 1.6 m`), `OnFootMode::Ladder`/`Parkour` while approaching (`gap >= 4.5 m`), and `OnFootMode::Aim` fallback (`aiming() == false`) all fall through to `drive_locomotion()` with `self.walker` freshly reset to `WalkerMode::Idle` — issuing a new `TASK_GO_STRAIGHT_TO_COORD` on **every 100 Hz tick** and resetting `StuckWatch` every tick.
   - `OnFootMode::Swim` has `self.swim_walk` cleared to `None` every tick before `run_swim_mode()` runs, making `if self.swim_walk.is_some()` (`game.rs:2946`) unreachable and forcing `worth_telling(None, ...)` to reissue `TASK_GO_STRAIGHT_TO_COORD` every `GO_RENEW_MIN_MS = 110 ms` (~9.1 Hz) even on a straight swim.
4. **Stale velocity + `FootWalker` horizon + `StuckWatch` creates a runaway overshoot, ~25 Hz task churn, and backward-warp loop during `1–4.5 s` dropouts.**
   While `slot.pos` is frozen at `P_frozen`, stale `vel`/`move_speed` keeps `FootWalker` in `WalkerMode::Moving`, projecting a horizon `5.88 m` (run) to `9.50 m` (sprint) ahead of `P_frozen` with `desired_blend >= 1.6` (`>= 2.6` sprint). Once the ped reaches `P_frozen + horizon`, `go_task_ended` confirms after 2 ticks and reissues the exact same finished destination every ~4 ticks (~25 Hz) while `StuckWatch` triggers a `put_keep_tasks` warp back to `P_frozen` after `1,500 ms` **without** calling `self.walker.forget()`, causing the ped to sprint away again.
5. **Four transport/clock edge cases turn jitter, low FPS, or route shifts into synthetic coasting or loss:**
   - **Zero-jitter partial loss (`50%`/`80%`)** never raises `Track::delay_ms()` (pinned at `17.0 ms`), starving the buffer into `Shown::Coasting` on `>= 40%` (`50%` loss) to `>= 75%` (`80%` loss) of ticks.
   - **Sub-threshold latency step (`< SKEW_STEP_RESET_MS = 250 ms`)** forces `>= 1.5 s` of coasting at 50 Hz (`+120 ms` step) and **`>= 10 s` of continuous coasting at 30 Hz (`+180 ms` step) with 0% packet loss**, because `FASTEST_WINDOW_MS (2,500 ms)` collapses `delay_ms` before `SKEW_MAX_UP_MS (0.35 ms/pkt)` can catch up.
   - **Duplicate `time_ms` (sender `< 50 FPS`) and discarded out-of-order packets** call `measure(skew, now_ms)` before dropping (`interp.rs:247-258`), inflating `delay_ms` (`17.0 -> >45 ms` at 25 FPS; `17.0 -> 28.75 ms` over 400 ms of OOO). Resending frozen `time_ms` without `pflag::PAUSED` refreshes `heard_ms` forever, bypassing `STALE_MS` past `10,000 ms`.
   - **Shared 64-packet `ReplayWindow`** (`seal.rs:164-190`) rejects any `PlayerState` reordered `>= 64` mixed datagrams behind newer `WorldTick`/`VehicleState`/`Pop*Batch`/`PedPose` packets (~260–320 ms at 200–250 pkt/s).

---

## 2. Quantified Matrices at `0 / 100 / 250 / 500 / 1000 / 3000 ms`

All table rows below are **verified deterministically** by `crates/coop-proto/tests/locomotion_audit.rs` using `Track::adaptive()` warmed with 60 clean 50 Hz (`20 ms`) packets (`delay_ms = 17.0 ms`, `lead_ms = 12.24 ms`, effective steady-state lag `4.76 ms`), evaluating `PlayerState` blackout duration `Δt` (`now_ms = last_recv_ms + Δt`).

Reference speeds match `crates/larp-coop-dll/src/walk.rs`:
- **Run:** `4.2 m/s` (`Tune::DEFAULT.run_ms`, `flags = 0`).
- **Sprint:** `7.0 m/s` (`Tune::DEFAULT.sprint_ms`, `flags = pflag::SPRINT`).

### 2.1 Run & Sprint (Continued Straight Motion Along `+Y`, Heading `0.0 rad`)

| `Δt` (ms) | `Shown` (`Track::adaptive`) | Run `4.2 m/s`: `Track` ΔY / True ΔY / Err | Sprint `7.0 m/s`: `Track` ΔY / True ΔY / Err | Reported `vel` / `move_speed` | Recovery 1 ms Jump (Run / Sprint) |
|---:|---|---|---|---|---|
| **0** | `Between` | `-0.020 m` / `0.000 m` / `0.020 m` | `-0.033 m` / `0.000 m` / `0.033 m` | `4.2` / `7.0` (fresh) | — |
| **100** | `Coasting(83)` | `+0.400 m` / `+0.420 m` / `0.020 m` | `+0.667 m` / `+0.700 m` / `0.033 m` | `4.2` / `7.0` (active coast) | `0.00 m` (continuous) |
| **250** | `Coasting(233)` | `+1.030 m` / `+1.050 m` / `0.020 m` | `+1.717 m` / `+1.750 m` / `0.033 m` | `4.2` / `7.0` (hits cap @ `254.8 ms`) | `~0.02 m` |
| **500** | `Coasting(250)` *(clamped)* | `+1.050 m` / `+2.100 m` / **`1.050 m`** | `+1.750 m` / `+3.500 m` / **`1.750 m`** | **`4.2` / `7.0` (STALE)** | **`+1.03 m` / `+1.72 m`** |
| **1000** | `Coasting(250)` *(clamped)* | `+1.050 m` / `+4.200 m` / **`3.150 m`** | `+1.750 m` / `+7.000 m` / **`5.250 m`** | **`4.2` / `7.0` (STALE)** | **`+3.13 m` / `+5.22 m`** |
| **3000** | `Coasting(250)` *(clamped)* | `+1.050 m` / `+12.600 m` / **`11.550 m`** | `+1.750 m` / `+21.000 m` / **`19.250 m`** | **`4.2` / `7.0` (STALE)** | **`+11.53 m` / `+19.22 m`** *(exceeds `warp_m = 15 m`)* |
| *4500* | `Coasting(250)` *(edge)* | `+1.050 m` / `+18.900 m` / `17.850 m` | `+1.750 m` / `+31.500 m` / `29.750 m` | **`4.2` / `7.0` (STALE)** | `Shown::Snapped` (`> 25 m` sprint) |
| *4501* | **`None` (`> STALE_MS`)** | Slot cleared (`age_ms = u32::MAX`) | Slot cleared (`age_ms = u32::MAX`) | Zeroed | **Stand-in destroyed (`Avatar::remove()`)** |

**Fixed-delay reference points (verified in probe):**
- `DelayMode::Fixed(0.0)`: hits `Coasting(250)` and `pos = +1.050 m` at `Δt = 250 ms` (`0.000 m` error through `250 ms`, identical clamp thereafter).
- `DelayMode::Fixed(100.0)`: at `Δt = 250 ms`, `Coasting(150)` (`+0.630 m`); hits `Coasting(250)` (`+1.050 m`) at `Δt = 350 ms`.
- **Z-axis asymmetry (verified):** `apply_bounded_lead()` skips Z, whereas `Coasting` uses 3D `step(pos, vel, dt)`, linearly shifting `pos[2]` by `vz * 0.25 s` (e.g. `vz = +2.0 m/s` -> `+0.50 m` Z drift clamped at `500..3000 ms`).

### 2.2 Stop (Player Stops at Blackout Onset vs. Lossless Stop vs. Already Stopped)

- **Lossless clean stop (`a` moving -> `b` with `speed < LEAD_STOP_SPEED_MS = 0.20 m/s`):** `apply_bounded_lead` cancels immediately (`0.000 m` lead overshoot).
- **Already stopped (`vel = 0`, `move_speed = 0`) during blackout:** `0.000 m` drift at `0/100/250/500/1000/3000 ms`, but still hits `None` at `4,501 ms` (destroying a peacefully standing stand-in if `PlayerState` stops arriving).
- **Stop right at blackout onset (`pos_true = 0.0`, `vel_true = 0.0`, last packet had `vel = 4.2` or `7.0 m/s`):**

| `Δt` (ms) | `Shown` | Run `4.2 m/s` Overshoot | Sprint `7.0 m/s` Overshoot | Reported `vel` / `move_speed` | Downstream `FootWalker` Target (`P_frozen + horizon`) |
|---:|---|---|---|---|---|
| **0** | `Between` | `-0.020 m` (lag) | `-0.033 m` (lag) | `4.2` / `7.0` | `+5.86 m` / `+9.47 m` |
| **100** | `Coasting(83)` | **`+0.400 m`** | **`+0.667 m`** | `4.2` / `7.0` | `+6.28 m` / `+10.17 m` |
| **250** | `Coasting(233)` | **`+1.030 m`** | **`+1.717 m`** | `4.2` / `7.0` | `+6.91 m` / `+11.22 m` |
| **500** | `Coasting(250)` | **`+1.050 m`** *(frozen)* | **`+1.750 m`** *(frozen)* | **`4.2` / `7.0` (STALE)** | **`+6.93 m` / `+11.25 m`** *(stand-in keeps running past stop)* |
| **1000** | `Coasting(250)` | **`+1.050 m`** *(frozen)* | **`+1.750 m`** *(frozen)* | **`4.2` / `7.0` (STALE)** | **`+6.93 m` / `+11.25 m`** *(recovery snaps Track `-1.05 m` / `-1.75 m`)* |
| **3000** | `Coasting(250)` | **`+1.050 m`** *(frozen)* | **`+1.750 m`** *(frozen)* | **`4.2` / `7.0` (STALE)** | **`+6.93 m` / `+11.25 m`** *(arrival churn + `StuckWatch` warp loop)* |

- **Low-speed deceleration tail (`0.30 m/s`, verified):** `Track` clamps position at `+0.075 m` (`0.30 * 0.25 s`), but stale `vel = 0.30 m/s` stays above `FootWalker::MOVING_OFF_MPS (0.25 m/s)` for `4,500 ms`, causing `FootWalker` to project its minimum horizon (`HORIZON_MIN_M = 4.5 m`) at `blend >= 1.0` (~`1.75 m/s`, nearly 6x the player's tail speed).

### 2.3 Turn (90° Corner, 180° Reversal, and Standing In-Place Turn)

Unlike `VehicleTrack` (`yaw_rate_mrad` + `extrapolate_vehicle_arc` + `hermite_vehicle_kinematics`), `PlayerState`/`Track` has **no angular-rate extrapolation**: heading freezes immediately on blackout and coasting runs along the pre-turn velocity tangent.

| `Δt` (ms) | 90° Turn @ `4.2 m/s` (2D Err) | 90° Turn @ `7.0 m/s` (2D Err) | 180° Reversal @ `4.2 m/s` (Err) | Standing Turn (`vel = 0`) Pos Err | Heading Err (90° / 180° Turn) |
|---:|---|---|---|---|---|
| **0** | `0.020 m` | `0.033 m` | `0.020 m` | `0.000 m` | `0°` (pre-turn) |
| **100** | **`0.580 m`** | **`0.967 m`** | **`0.820 m`** | `0.000 m` | `90°` / `180°` *(frozen)* |
| **250** | **`1.471 m`** | **`2.451 m`** | **`2.080 m`** | `0.000 m` | `90°` / `180°` *(frozen)* |
| **500** | **`2.348 m`** | **`3.913 m`** | **`3.150 m`** | `0.000 m` | `90°` / `180°` *(frozen; stale `+Y` vel)* |
| **1000** | **`4.329 m`** | **`7.215 m`** | **`5.250 m`** | `0.000 m` | `90°` / `180°` *(frozen; stale `+Y` vel)* |
| **3000** | **`12.644 m`** | **`21.073 m`** | **`13.650 m`** | `0.000 m` | `90°` / `180°` *(frozen; stale `+Y` vel)* |

- **Bounded-lead reversal guard asymmetry (verified):** `apply_bounded_lead` (`interp.rs:87`) cancels when `dot(a.vel_xy, b.vel_xy) < 0.0` (180° reversal cancels cleanly), **not** `<= 0.0` (exact 90° corner has `dot == 0.0` and still applies full bounded lead; `VehicleTrack` uses `<= 0.0` at `interp.rs:491`).
- **Standing turn shortest-arc wrap (verified):** `mix_angle(6.15, 0.15, 0.5)` wraps cleanly across `0/2π` without sweeping through `π`.
- **Downstream `FootWalker` turn-churn bounds (code-verified):**
  - Moving curve (`1.0 rad/s` at `4.2 m/s`): `GO_RENEW_DIR_RAD = 12°` (`0.209 rad`) every `~209 ms` (`~4.8 tasks/s`), hard-capped by `GO_RENEW_MIN_MS = 110 ms` (`<= 9.09 tasks/s`).
  - Sudden 180° reversal: `DIR_EMA_ALPHA = 0.65 > 0.50` flips direction cleanly on Tick 1 (`1 - 2 * 0.65 = -0.30`), avoiding zero-vector cancellation, but waits up to `110 ms` if a prior renewal just fired (`GO_RENEW_MIN_MS` gates `dir_delta`).
  - Standing spin (`TASK_ACHIEVE_HEADING`): `15°` start / `8°` done hysteresis; reissues at most every `TURN_REISSUE_MS = 180 ms` (`<= 5.55 tasks/s`); interrupted retry gated by `TURN_RETRY_MS = 350 ms`.

---

## 3. Subsystem Audit Details

### 3.1 Player Coasting vs. Stale Velocity

- **Mechanism (`crates/coop-proto/src/interp.rs:277-306`):**
  - `ms = (when - newest.time_ms).min(COAST_MS)` caps both the extrapolation horizon AND the diagnostic value carried inside `Shown::Coasting(ms as u32)` at `250`.
  - `s.vel` and `s.move_speed` are copied verbatim from `newest` without decay.
  - On recovery after `500–3000 ms`, `Track::push` appends the new sample directly behind `newest` without inserting a coast-anchor sample (`PopPedInterp::push` at `client.rs:284-294` does insert an anchor). `Track::sample` immediately evaluates `Shown::Between` at `t = (span - delay) / span ≈ 0.966..0.994`, causing a single-tick position discontinuity equal to almost the entire accumulated gap (`+1.03 m`..`+19.22 m` on run/sprint; `-1.05 m`..`-1.75 m` backward snap on stop).
- **Pipeline disconnect (`crates/coop-client/src/client.rs:1895-1921` -> `crates/larp-coop-dll/src/win/game.rs:3050-3151, 5003`):**
  - `coop-client` calls `peer.track.at()` (dropping `Shown`) and populates `slot.age_ms` accurately.
  - `larp-coop-dll` never reads `slot.age_ms` anywhere inside `Avatar::update`, `Avatar::act`, `drive_locomotion`, `FootWalker`, `StuckWatch`, or `PedAnimArbiter` — only checking `slot.age_ms < u32::MAX` at `game.rs:5003`.

### 3.2 Locomotion Arbitration

Priority order (`crates/larp-coop-dll/src/ped_anim.rs:120-173`):
`Downed > Ragdoll > Ladder > Parkour > Swim > Melee > Reload > CrouchTransition > Aim > Scenario > Jump > Locomotion`.

- **Verified defect `ARB-1` — Unconditional `forget_orders()` on non-Locomotion fallthroughs (`ped_anim.rs:163`, `game.rs:758-762, 1886-1950, 2944-2960`):**
  - `let forget_walk = changed || next != OnFootMode::Locomotion;` resets `walker`, `swim_walk`, and `stuck` **every tick** that `mode != Locomotion`.
  - Four live code paths rely on `walker` or `swim_walk` persisting across ticks inside non-Locomotion modes:
    1. `OnFootMode::Scenario` -> `ScenarioStep::Approach` (`gap > 1.6 m`) -> falls through to `drive_locomotion()` -> **100 Hz `TASK_GO_STRAIGHT_TO_COORD` spam** + `StuckWatch` continuously cleared.
    2. `OnFootMode::Ladder` / `Parkour` when `gap_xy >= CLIMB_ALIGN_MAX_M (4.5 m)` -> `run_climb_mode()` returns `false` -> falls through to `drive_locomotion()` or `run_swim_mode()` -> **100 Hz `TASK_GO_STRAIGHT_TO_COORD` spam** (on land) or `~9.1 Hz` spam (in water) + `StuckWatch` continuously cleared.
    3. `OnFootMode::Aim` when `aiming()` returns `false` (`aim_order == None` or `!gun_ready && gap > AIM_GAP_M`) -> falls through to `drive_locomotion()` -> **100 Hz `TASK_GO_STRAIGHT_TO_COORD` spam**.
    4. `OnFootMode::Swim` -> `self.swim_walk` is cleared to `None` before `run_swim_mode()` every tick -> continuous blend update at `game.rs:2946` is dead code and `TASK_GO_STRAIGHT_TO_COORD` reissues every `110 ms` (`~9.1 Hz`) even swimming straight.
- **Verified defect `ARB-2` — Stationary On-Deck path bypasses `PedAnimArbiter` (`game.rs:1640-1740`):**
  When standing on a stationary/slow shared vehicle (`veh_speed <= 0.35 m/s`), `Avatar::act` runs an ad-hoc `melee -> crouch -> jump -> drive_locomotion` sequence and returns early, never updating `self.anim` and never running `Aim` or `Reload`.
- **Verified defect `ARB-3` — Latched action flags lock `PedAnimArbiter` for up to `4,500 ms` during `PlayerState` loss:**
  Because `Track::sample` repeats `newest.flags`/`move_sub`/`tasks` verbatim across `0..4,500 ms`, a dropout beginning while `pflag::MELEE`, `AIM`, `CLIMBING`, `SWIMMING`, or `SCENARIO` is set locks `PedAnimArbiter` in that mode for the full `4.5 s` (and holds `pause_stuck = true`). In particular, `ped_anim.rs:136` holds `OnFootMode::Melee` whenever `(flags & MELEE != 0) && melee_in_range` even after `MeleeSwingWatch` finishes.
- **Verified architecture observations:**
  - `walk::on_foot_vel_assist`, `walk::walk_for`, and `walk::foot_plan` are not invoked anywhere in `win/game.rs`; `drive_locomotion` uses `loco::FootWalker` exclusively with zero per-frame coordinate/velocity nudges (only `walk::move_blend` is called by `run_jump_mode` at `game.rs:3021`).
  - `LargeGapRecovery` (`> 25 m`) and `warp_m` (`> 15 m`) run before `PedAnimArbiter` (`game.rs:1776-1822`); `MELEE_WARP_M = 12.0 m` is masked by `Tune::DEFAULT.warp_m = 15.0 m` unless overridden in `larp-coop-tune.txt`.

### 3.3 Task Churn & Stuck Recovery

- **Normal straight-line `FootWalker` renewal cadence (`crates/larp-coop-dll/src/loco.rs:547-552`):**
  Because `drift = far_xy(order.to, next_order.to) >= GO_RENEW_DRIFT_M (1.3 m)` compares fixed world coordinates rather than lateral deviation from the heading ray, even perfectly straight motion reissues `TASK_GO_STRAIGHT_TO_COORD` every:
  - Walk (`1.75 m/s`): `743 ms` (`~1.35 tasks/s`).
  - Run (`4.2 m/s`): `310 ms` (`~3.23 tasks/s`).
  - Sprint (`7.0 m/s`): `186 ms` (`~5.38 tasks/s`).
- **Pathological churn loops:**
  1. **100 Hz fallback storm** (`ARB-1` above).
  2. **~25 Hz arrival churn under stale velocity (`loco.rs:456, 496-501, 550`):** once the stand-in reaches the frozen horizon `P_frozen + 5.88..9.50 m`, `GET_SCRIPT_TASK_STATUS >= 3` confirms after `age_ticks >= 2` + `TASK_ENDED_CONFIRM_TICKS = 2` (~40 ms at 100 Hz), bypassing `GO_RENEW_MIN_MS` and reissuing the already-reached point ~25 times/sec.
  3. **~9.1 Hz swim churn** (`ARB-1` item 4).
- **Stuck recovery gaps (`crates/larp-coop-dll/src/walk.rs:300-357`, `crates/larp-coop-dll/src/win/game.rs:3068-3086`):**
  1. **`0.28..1.49 m` dead zone:** `FootWalker` settles for `gap_xy > ARRIVE_M (0.28 m)`, but `StuckWatch` arms only at `gap >= STUCK_GAP_M (1.50 m)`. A ped blocked by a railing/doorframe at `0.5–1.4 m` never triggers stuck recovery.
  2. **Stuck warp retains stale `FootWalker` order (`game.rs:3073-3079`):** for `stuck_gap <= SOFT_CONVERGE_MAX_GAP_M (19.5 m)`, `put_keep_tasks` relocates the ped without calling `self.walker.forget()` (only the `> 19.5 m` branch calls `on_tasks_cleared()`). Under stale velocity, the ped immediately runs `5.88–9.50 m` away again -> repeating backward-warp loop every ~3 s.
  3. **Single-anchor pacing bypass (`walk.rs:327`):** `far(here, anchor) <= STUCK_MOVED_M (0.30 m)` resets the anchor whenever a blocked ped slides `> 0.30 m` sideways along a fence with zero net progress toward `target`.
  4. **Disabled during `Scenario::Approach` / far `Ladder` / `Parkour` approach:** `forget_orders()` + `pause_stuck` prevent stuck recovery during approach walks.

### 3.4 Partial Loss of `PlayerState` While Link Remains Alive

- **Why the link stays alive (`client.rs:851-868`, `server.rs:636-665, 1136-1145`):**
  `PlayerState` uses the unreliable lane (`STATE_SEND_MS = 20 ms`, no ACK/retransmit), while `ReliableMsg::Ping`/`Pong` (`1,000 ms`, retried every `150 ms` up to 20x), `ClientHealthReport` (`1,000 ms`), and `WorldTick` (`500 ms`) continuously refresh `last_heard_ms` well below `TIMEOUT_MS = 8,000 ms`. The same condition also occurs whenever a sender's game thread stalls `> GAME_LIVE_MS (2,500 ms)` (`client.rs:1614`): its `coop-client` stops emitting `PlayerState` while keeping the server session alive indefinitely.
- **Verified lifecycle timeline under selective `PlayerState` loss (link alive):**
  - `0..17 ms`: normal `Shown::Between` + bounded lead.
  - `17..255 ms`: linear XYZ dead-reckoning (`Shown::Coasting`).
  - `255..4,500 ms`: frozen `pos`, **stale full `vel`/`move_speed`/`flags`/`move_sub`/`tasks`**, `slot.age_ms` ignored by DLL.
  - `4,501 ms`: `Track::sample` returns `None` -> `coop-client` writes `slot.age_ms = u32::MAX` (`pos = [0, 0, 0]`) -> DLL drops peer from `active_slots` -> **`Avatar::remove()` destroys the stand-in while connected**; next surviving packet forces full model reload + respawn + outfit re-apply.
  - `5,001 ms`: `coop-server::step_zones` (`server.rs:1304`) excludes the peer from OneSync zone inputs (potentially flipping partner to solo and despawning mirrored population), while `revive.step` (`server.rs:1152`), `vehicles.migrate` (`server.rs:451`), and `impacts.check` (`server.rs:477`) continue reading the frozen `peer.latest_state`.
- **Verified transport/clock loss amplifiers:**
  - **Uniform loss without jitter (`50%`/`80%`):** `Track::measure()` tracks `raw - fastest` only (no sequence/inter-arrival gap term), leaving `delay_ms` pinned at `17.0 ms` and starving into `Shown::Coasting` on `>= 40%` (`50%` loss) / `>= 75%` (`80%` loss) of 100 Hz samples.
  - **Sub-threshold latency step (`+120 ms` @ 50 Hz; `+180 ms` @ 30 Hz):** `< SKEW_STEP_RESET_MS (250 ms)` forces `>= 1.5 s` (50 Hz) to `>= 10 s` (30 Hz) of continuous `Shown::Coasting` with 0% loss.
  - **Low sender FPS (`< 50 FPS`) & OOO arrivals:** calling `measure()` before the `state.time_ms <= last.time_ms` return inflates `delay_ms` (`17 -> >45 ms` at 25 FPS; `17 -> 28.75 ms` under 400 ms OOO). Frozen `time_ms` without `PAUSED` refreshes `heard_ms` indefinitely, bypassing `STALE_MS` past `10,000 ms`.
  - **Shared 64-packet `ReplayWindow` (`seal.rs:164-190`):** any `PlayerState` delayed `>= 64` packets behind mixed server traffic is silently dropped.
  - **Transient flags vs. counters:** wrapping `shots` survives `500 ms` dropouts accurately; short `JUMPING`/`CLIMBING`/`MELEE` pulses inside a dropout are lost, while flags active at dropout onset stay latched for `4,500 ms`.

---

## 4. Separation of Verified Results vs. Live Hypotheses

### Verified Results (Deterministic Code + Offline Tests)

- Exact `Track` position, velocity, `move_speed`, `flags`, `heading`, `Shown`, recovery jump, and `STALE_MS` outputs across `0/100/250/500/1000/3000/4500/4501 ms` for run, sprint, stop, 90° turn, 180° turn, and standing turn (`locomotion_audit.rs`).
- Persistence of stale `vel`/`move_speed`/`flags`/`move_sub`/`tasks` for `4,500 ms` vs. `250 ms` position clamp; Z-axis coasting asymmetry; `dot < 0.0` vs. `dot == 0.0` bounded-lead boundary; `PoseBuffer` vs. `Track` age visibility (`locomotion_audit.rs`).
- `ReplayGuard` 64-packet eviction under mixed traffic; reliable link survival during `4,600 ms` `PlayerState` blackout; zero-jitter loss failing to raise `delay_ms`; duplicate `time_ms` and OOO delay inflation; frozen `time_ms` bypassing `STALE_MS`; `+120 ms` (50 Hz) and `+180 ms` (30 Hz) prolonged coasting with 0% loss (`locomotion_audit.rs`).
- `PedAnimArbiter` `forget_walk` amnesia on `Scenario::Approach`, far `Ladder`/`Parkour`, `Aim` fallback, and `Swim`; `slot.age_ms` unread in DLL locomotion; `StuckWatch` `0.28..1.49 m` dead zone, single-anchor bypass, and `put_keep_tasks` retaining `FootWalker` state; `Avatar::remove()` at `age_ms == u32::MAX` (verified by static code review of `ped_anim.rs`, `loco.rs`, `walk.rs`, `client.rs`, `server.rs`, `win/game.rs`, plus existing 38 unit tests in `larp-coop-dll`).

### Live Hypotheses (Require In-Game Build `1.0.2.1` Validation — Not Executed)

1. **H1 — Visual runaway & rubberband magnitude on build `1.0.2.1`:** During a live `1–3 s` `PlayerState` blackout while running/sprinting, we hypothesize the engine ped visibly overshoots the frozen spot by `4–9 m`, hits `GET_SCRIPT_TASK_STATUS >= 3` at `P_frozen + horizon`, triggers ~25 Hz `TASK_GO_STRAIGHT_TO_COORD` churn, and visibly rubberbands backwards at `~3–3.5 s` via `StuckWatch`. *(Exact arrival timing depends on live native engine acceleration, surface slope, and collision geometry.)*
2. **H2 — Engine task-pool / animation-stutter impact of 100 Hz `TASK_GO_STRAIGHT_TO_COORD` spam (`ARB-1`):** During `Scenario::Approach`, far `Ladder`/`Parkour` approaches, or `Aim` fallbacks, we hypothesize 100 Hz task reissuance causes visible footwork stutter, elevated ped-task churn, or delayed task startup in build `1.0.2.1`. *(Requires live task-tree probe + FPS/pool measurement.)*
3. **H3 — Stand-in disappearance & respawn flicker at `4.5 s` partial loss:** If a peer's game freezes for `> 4.5 s` (or UDP `PlayerState` drops `> 4.5 s` while `Ping`/`Pong` survives), we hypothesize the local player sees the teammate's stand-in abruptly vanish at `4.5 s` and pop back in with outfit re-layering once `PlayerState` resumes.
4. **H4 — Straight-line sprint `TASK_GO_STRAIGHT_TO_COORD` renewal (`~5.4 Hz` at `7.0 m/s`):** We hypothesize renewing the world-coordinate target every `186 ms` on straight sprints is visually smooth today (matching prior `0.00 tps/min` / `9 cm` median observations in `DECISIONS.md`), and only becomes visible under `ARB-1` (100 Hz) or `~25 Hz` post-coast arrival churn — to be confirmed via live `TaskMirrorDiff` / script-task counters.
5. **H5 — `ReplayWindow` drops under heavy Mirror Mode load:** Under real WAN jitter (`150–300 ms` reordering spikes) combined with `Heavy` OneSync traffic (`200+ pkt/s`), we hypothesize the shared 64-packet `ReplayWindow` contributes measurable `PlayerState` drops distinct from physical UDP loss. *(Requires instrumented server/client packet-number gap telemetry in a live WAN/chaos run.)*

---

## 5. Prioritized Outstanding Risks & Recommended Next-Step Order (For Future Implementation Phase)

| Priority | Issue | Affected Layer | Practical Impact |
|---|---|---|---|
| **P0** | Decay/zero `vel`, `move_speed`, and transient action flags past `COAST_MS` (or damp like `PopPedInterp::damped_coast`), and respect `slot.age_ms` in DLL locomotion instead of destroying stand-ins at `4.5 s` while link is alive. | `coop-proto/interp.rs`, `coop-client/client.rs`, `larp-coop-dll/win/game.rs` | Eliminates `5.88–9.50 m` runaway overshoot, ~25 Hz arrival churn, backward-warp loops, latched combat/climb flags, and `4.5 s` stand-in vanish/respawn flicker. |
| **P0** | Scope `forget_walk` in `PedAnimArbiter` / `Avatar::act` so non-Locomotion approach fallbacks (`Scenario`, `Ladder`/`Parkour`, `Aim`) and `OnFootMode::Swim` do not wipe `walker`/`swim_walk`/`stuck` every tick. | `larp-coop-dll/ped_anim.rs`, `larp-coop-dll/win/game.rs` | Eliminates 100 Hz `TASK_GO_STRAIGHT_TO_COORD` storms, restores continuous swim blend, and restores stuck protection during approaches. |
| **P1** | Call `self.walker.forget()` (or transition cleanly) on `StuckWatch` `put_keep_tasks` relocations, add net-progress check against target, and cover the `0.45..1.49 m` blocked-settle dead zone. | `larp-coop-dll/walk.rs`, `larp-coop-dll/win/game.rs` | Prevents stuck-warp loops and indefinite railing/doorway stalls at `0.5–1.4 m`. |
| **P1** | Fix `Track::push` ordering (`measure()` only on fresh `time_ms > last.time_ms`), handle frozen non-paused `time_ms` without refreshing `heard_ms` forever, bridge post-gap recovery via coast anchor, and account for inter-arrival gaps + faster upward skew convergence on `100–249 ms` route shifts. | `coop-proto/interp.rs` | Eliminates `< 50 FPS` / OOO delay inflation, prevents `10 s` zero-loss coasting on route shifts, eliminates recovery jumps, and adapts to uniform packet loss. |
| **P2** | Widen or separate `ReplayWindow` (`u64` -> `u128`/larger or separate lane) for high-rate Mirror traffic, align `apply_bounded_lead` 90° check (`<= 0.0`), and route stationary On-Deck through `PedAnimArbiter`. | `coop-proto/seal.rs`, `coop-proto/interp.rs`, `larp-coop-dll/win/game.rs` | Reduces reordering drops under heavy traffic, tightens sharp corners, and allows aiming/reloading on stationary boat decks. |
