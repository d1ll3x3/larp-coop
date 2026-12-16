# On-Foot Free-Roam Movement Audit & Handoff (`2.0.0-alpha.56`)

Living engineering handoff for the autonomous free-roam on-foot locomotion hardening pass on local `2.0.0-alpha.56` (protocol `v25`, IPC `v24`).

- **Scope:** Localized fixes and deterministic offline regression tests strictly within `crates/larp-coop-dll/src/{walk.rs,loco.rs,ped_anim.rs,win/game.rs}` (on-foot movement paths only) plus this handoff document.
- **Constraints honored:** Engine-first (no new low-level hooks or redesigns), zero modifications to missions/saves/installations/versions/system config/`dist/`/Git state, no live game launches, no weakened assertions, and no claims of live visual validation.

---

## 0. Objectives Log & Progress

| Block | Objective | Status |
|---|---|---|
| **Block 1** | Contrast `qa/LOCOMOTION_AUDIT.md` against existing fixes; deterministically reproduce & harden `0.45..1.49 m` stuck recovery, slow legitimate progress vs. zero-progress oscillation, obstacle/elevation handling, post-`put_keep_tasks` order cache, consecutive-relocate backoff, and end-of-motion after coast expiration. | Done |
| **Block 2** | Audit walk/run/stop, sharp turns, crouch, jump/vault, ladder (land & water), swim/tread, and scenario/activity entry/exit transitions; reproduce unintended task cancellations/restarts and fix only verifiable localized defects respecting native tasks. | Done |
| **Block 3** | Add deterministic transition regressions at 30 / 60 / 100 Hz and irregular frame intervals with pauses/resumes; verify true interrupted native task recovery, zero per-tick re-ordering spam, and post-vehicle-exit grace. | Done |
| **Block 4** | Run `cargo test --locked --offline -p larp-coop-dll`, strict Clippy (`-D warnings`), and Windows MSVC `cargo check` (if available); record exact test evidence and a brief single-game + bot visual verification matrix (no visual validation claimed). | Done |

---

## 1. Baseline Contrast Against `qa/LOCOMOTION_AUDIT.md`

### Already Addressed Prior to This Round
1. **`coop-proto/src/interp.rs` (prior peer work):**
   - `Track::sample` now clears stale linear `vel = [0.0; 3]` and `move_speed = 0.0` once on-foot coasting hits `COAST_MS = 250 ms` (`(s.flags & NON_GROUND_COAST_FLAGS) == 0`), without mutating `s.flags`.
   - `Track::push` now guards `measure()` against duplicate/older timestamps and restricts frozen-timestamp liveness refresh to genuinely `pflag::PAUSED` frames.
2. **`larp-coop-dll` `ped_anim.rs`, `loco.rs`, `win/game.rs` (prior session work):**
   - Fixed `ARB-1`: `OnFootMode::preserves_order_memory()` stops wiping `FootWalker` / `SwimWalker` every tick during steady `Scenario` Approach, far `Ladder`/`Parkour` approach, `Aim` fallback, and `Swim`.
   - Added pure `SwimWalker` with `GET_SCRIPT_TASK_STATUS` interruption recovery and continuous `SetPedDesiredMoveBlendRatio`.
   - Invalidated cached orders (`forget_orders()`) on soft `put_keep_tasks` warps (`gap > warp_m <= 19.5 m` and stuck-recovery relocations `<= 19.5 m`) and intra-mode native task takeovers.

### Remaining / Newly Identified On-Foot Defects to Reproduce & Verify
- **B1-1 (End-of-coast sprint runaway):** Because `coop-proto/interp.rs` zeros `vel` and `move_speed` at `COAST_MS` while preserving `pflag::SPRINT`, `FootWalker::step` (`loco.rs:480,482`) still sets `remote_moving = remote_speed >= MOVING_* || o.sprinting`, projecting a `4.5 m` phantom sprint horizon (`blend >= 2.75`) for the remaining `4.25 s` after coasting freezes!
- **B1-2 (`0.45..1.49 m` blocked-settle dead zone):** `FootWalker` settles for `gap_xy > 0.28 m` (leaves stand at `> 0.45 m`), whereas `StuckWatch` only arms at `gap >= STUCK_GAP_M (1.50 m)`. A stand-in blocked at `0.50..1.49 m` by a railing or doorframe stalls indefinitely.
- **B1-3 (Zero-progress oscillation / sideways pacing bypass):** `StuckWatch::step` resets its timer whenever `far(here, anchor) > STUCK_MOVED_M (0.30 m)`, so a ped sliding `> 0.30 m` sideways or oscillating along a fence with zero net progress toward `target` never recovers, while a ped legitimately crawling slowly forward must NOT be falsely warped.
- **B1-4 (Consecutive relocation thrashing risk):** `StuckWatch::step` clears `self.anchor = None` after firing `true` with no post-relocate cooldown; if a ped remains blocked at a destination or target jumps repeatedly, relocations can repeat every `750..1500 ms` back-to-back, and soft-warp (`gap > warp_m`) has no shared cooldown awareness.
- **B1-5 (Post-vehicle-exit grace decoupled from `combat_on`):** `post_veh_grace_until_ms` in `win/game.rs` is only refreshed inside `Avatar::fight()` (`if ctx.combat_on`), so when combat is disabled, exiting a vehicle leaves stuck recovery unguarded during `TaskLeaveVehicle`.
- **B2-1..B2-5 (Transitions audit):** Completed in Block 2 (details below).

---

## 2. Block 1 Summary — Stuck Recovery, Relocate Cooldown, Order Cache & Post-Coast End of Motion

### Files Modified
- `crates/larp-coop-dll/src/walk.rs`
- `crates/larp-coop-dll/src/loco.rs`
- `crates/larp-coop-dll/src/win/game.rs`

### Before / After Evidence
1. **End-of-coast sprint runaway (`B1-1`):**
   - *Before:* `coop-proto/src/interp.rs` zeros `vel` and `move_speed` once on-foot coasting reaches `COAST_MS = 250 ms` while preserving `pflag::SPRINT`. `FootWalker::step` (`loco.rs`) and `walk::{move_blend, walk_for, foot_plan, on_foot_vel_assist, swim_plan}` (`walk.rs`) treated `pflag::SPRINT` alone as active movement even at zero speed, keeping `FootWalker` in `Moving` with a `4.5 m` phantom sprint horizon (`pace >= 2.75`) and elevated `move_rate` after prediction expired.
   - *After:* Movement state requires real speed (`MOVING_ON_MPS`/`MOVING_OFF_MPS`, `STAND_SPEED`, `SWIM_IDLE_SPEED_MS`); `pflag::SPRINT` only boosts pace/rate while actually moving. After coast expiration, `FootWalker` immediately restores `move_rate = Some(1.0)`, settles cleanly to the exact frozen spot, issues a single `StandStill`, and stays idle at 60 Hz.
2. **Stuck recovery `0.45..1.49 m` dead zone & stale idle anchor (`B1-2`):**
   - *Before:* `StuckWatch` ignored gaps `< 1.50 m` (leaving peds blocked between `0.45 m` and `1.49 m` stuck indefinitely) and persisted `anchor = Some((here, now))` when `!walking`, risking an immediate tick-1 warp after a pause/resume.
   - *After:* Added `STUCK_CLOSE_GAP_M = 0.45 m` and `STUCK_CLOSE_MS = 2_400.0 ms` (preserving `STUCK_GAP_M = 1.5 m` / `STUCK_MS = 1_500 ms` and `STUCK_FLOOR_MS = 750 ms` for `|dz| >= 1.35 m && gap >= 2.2 m`), and cleared `anchor = None` whenever `!walking || gap < STUCK_CLOSE_GAP_M` or inputs are non-finite.
3. **Legitimate slow advance vs. sideways/oscillation zero progress (`B1-3`):**
   - *Before:* Any Euclidean displacement `> 0.30 m` from the anchor reset the timer, so a ped sliding sideways along a fence or oscillating with zero net advance toward `target` never recovered.
   - *After:* Anchor resets only on genuine 3D forward projection `>= STUCK_MOVED_M (0.30 m)` toward either the anchor's target or the current target. Verified deterministically that `0.35 m/s` slow crawling, chasing a moving peer at constant `2.2 m` gap, and climbing stairs never false-warp, while sideways fence pacing, close-band micro-oscillation, and elevation separation recover on schedule.
4. **Consecutive relocation backoff & post-`put_keep_tasks` order cache (`B1-4`):**
   - *Before:* `StuckWatch::step` cleared `anchor` with no post-relocate cooldown, and external soft/hard warps (`gap > warp_m`, `LargeGapAction::Teleport`, `climb.settle`) did not pace subsequent stuck checks.
   - *After:* Added `STUCK_RELOCATE_COOLDOWN_MS = 1_500.0 ms` inside `StuckWatch::step` and `StuckWatch::note_relocate(now)` wired at all teleport/soft-warp/climb-settle call sites in `win/game.rs`; confirmed `put_keep_tasks` + `forget_orders()` immediately reconciles `FootWalker` to `StandStill` (or fresh `GoStraight`) on the next tick.
5. **Post-vehicle-exit grace independent of `combat_on` (`B1-5`):**
   - *Before:* `post_veh_grace_until_ms` was only updated inside `Avatar::fight()` (`if ctx.combat_on`). With combat disabled, leaving a vehicle (`StartExit`/`Exiting`/`FinishExit`/deck exit) left stuck recovery armed during `TASK_LEAVE_VEHICLE`.
   - *After:* Added `POST_VEH_EXIT_GRACE_MS = 1_800.0 ms`, `StuckWatch::pause_for_vehicle_exit(now)`, and `StuckWatch::vehicle_grace_active(now)`, invoked on all vehicle/deck exit paths in `win/game.rs` regardless of `ctx.combat_on`.

### Exact Tests Added & Verified (Block 1)
- `walk::tests::stuck_watch_recovers_in_close_band_and_clears_stale_idle_anchor`
- `walk::tests::stuck_watch_distinguishes_slow_legitimate_progress_from_sideways_or_oscillation`
- `walk::tests::stuck_watch_enforces_relocate_cooldown_and_vehicle_exit_grace`
- `loco::tests::foot_walker_ends_motion_cleanly_after_coast_zeroes_velocity_even_with_sprint_flag`
- `loco::tests::put_keep_tasks_forget_reconciles_walker_and_respects_relocate_cooldown`
- Command: `cargo test --locked --offline -p larp-coop-dll` -> **260 unit + 3 `phase4` tests passed (0 failed, 0 ignored)**.

---

## 3. Block 2 Summary — On-Foot Transition Audit & Localized Fixes

### Files Modified
- `crates/larp-coop-dll/src/ped_anim.rs`
- `crates/larp-coop-dll/src/loco.rs`
- `crates/larp-coop-dll/src/walk.rs`
- `crates/larp-coop-dll/src/win/game.rs`

### Before / After Evidence
1. **Pre-forget task state lost before transition clears (`B2-1` — crouch, jump, climb/ladder, swim-idle):**
   - *Before:* `win/game.rs` ran `if decision.forget_walk { self.forget_orders(); }` BEFORE dispatching `run_crouch_transition`, `run_jump_mode`, `run_climb_mode`, and `run_swim_mode`. Consequently, `self.walker.is_standing()`, `self.walker.is_walking()`, and `self.swim_walker.is_active()` were already wiped to `false` on every mode transition tick, so `TaskStandStill(-1)` was never broken before `TASK_SET_CROUCH_MOVEMENT`, standing `TASK_JUMP`, `TASK_CLIMB`, or idle water entry, and land-to-ladder mounts left `TaskGoStraightToCoord` blocking `CTaskClimbLadder`.
   - *After:* Added pure `OrderSnapshot` and transition guards (`should_clear_before_{crouch,jump,climb,swim_idle}`) in `ped_anim.rs`, captured before `decision.forget_walk` (and cleared if `exit_scenario`/`clear_tasks_on_exit` already ran `ClearPedTasks`). Standing transitions break `TaskStandStill(-1)` cleanly; running jumps and parkour vaults preserve running momentum with zero `ClearPedTasks`.
2. **Double scenario exit & spurious Approach/Aim fallback clears (`B2-2`):**
   - *Before:* On normal scenario exit, Tick N ran `ScenarioStep::Exit` (`SetPedShouldPlayNormalScenarioExit` + `ClearPedTasks`) and returned `false` (immediately starting `drive_locomotion` on Tick N), and Tick N+1 transitioned `Scenario -> Locomotion`, firing `decision.exit_scenario` (`SetPedShouldPlayNormalScenarioExit` + `ClearPedTasks` a SECOND time), cancelling the walk started on Tick N. Cancelled `ScenarioStep::Approach` (no scenario started) and `Aim -> Locomotion` fallback walks also fired unnecessary `ClearPedTasks` + `crouch.on_tasks_cleared()`.
   - *After:* `ScenarioStep::Exit` calls `self.on_tasks_cleared()` and returns `true` for that single exit tick; `decision.exit_scenario` and `decision.clear_tasks_on_exit` are gated via pure `should_clear_scenario_on_exit(scenario_active, activity_held)` and `should_clear_aim_on_exit(aim_active, fire_holding)`, and `self.activity_held` is always cleared on exit.
3. **Stale ladder mount timer across consecutive > 1.1 s ladder climbs & missed long-wall settle (`B2-3`):**
   - *Before:* Any ladder climb lasting `> CLIMB_HOLD_MS (1.1 s)` exited directly to `Locomotion` or `Swim` without invoking `step_climb`, leaving `StanceController::ladder_since_ms` stuck at the first ladder's start time. Every subsequent ladder climb in the session saw `elapsed >= LADDER_TRACK_DELAY_MS`, skipped native `TASK_CLIMB_LADDER` completely, and jumped straight to 3D `ladder_track` glide on frame 0. Long (`> 1.1 s`) parkour climbs also skipped arming post-climb settle because `observe_approach` cleared `was_climbing` first.
   - *After:* `StanceController::observe_approach(flags, target, now)` clears `ladder_since_ms` and `last_ladder_cmd_ms` whenever `pflag::CLIMBING == 0`, clears ground settle on `pflag::SWIMMING`, and arms `settle_due_ms` on ground transitions from `was_climbing = true`.
4. **Fast crouch-tap toggle mismatch & wasted retry tick (`B2-4`):**
   - *Before:* `CrouchController::wants_exclusive` allowed immediate toggles (`want_crouch != last_wanted`), entering `CrouchTransition` and wiping `FootWalker`, whereas `CrouchController::step` still rejected toggles inside `CROUCH_RETRY_MS (280 ms)` with `CrouchStep::Idle`. After hold expiry, retries also spent an extra `Idle` tick clearing stale `pending`, and missing live stance probes (`None`) re-entered `CrouchTransition` 280 ms later.
   - *After:* Aligned `step` and `wants_exclusive`: genuine toggles bypass `CROUCH_RETRY_MS`, retries after hold expiry emit `Apply` immediately on the re-entry tick, and `live_stance == None` avoids redundant post-hold re-entry.
5. **Jump overlap-bit sync & clean post-handoff walk threshold (`B2-5`):**
   - *Before:* `JumpController::observe_remote` only cleared `was_jumping` on `false`, so a `pflag::JUMPING` bit overlapping `Parkour`/`Ladder`/`Swim`/`Ragdoll` produced a phantom rising-edge `TASK_JUMP` after mode exit. `FootWalker::forget` also left `was_moving` stale across handoffs/teleports.
   - *After:* `observe_remote` syncs `self.was_jumping = remote_jumping` and `FootWalker::forget` resets `self.was_moving = false`.

### Documented Boundaries (No Hooks / No Forced Animations Added)
- **Ladder mount from water:** Per `DECISIONS.md`, build `1.0.2.1`'s AI ladder command does not reliably latch while swimming; kept the native-first approach (`SwimWalker` approach -> `TASK_CLIMB_LADDER` natural + instant retry -> `2.2 s` fallback 3D track) without introducing Tier-3 hooks or forced animations.
- **Swimming stop in choppy waves:** Kept `ClearPedTasks` in `run_swim_mode` strictly scoped to breaking `TaskStandStill(-1)` on idle water entry (`should_clear_before_swim_idle`), avoiding untested `0.0` move-blend ratios or aggressive `ClearPedTasks` on every wave-speed dip around `0.25 m/s` (flagged for live visual check in Block 4).

### Exact Tests Added & Verified (Block 2)
- `ped_anim::tests::transition_clear_guards_preserve_pre_forget_state_and_avoid_spurious_clears`
- `loco::tests::crouch_fast_tap_toggle_and_retry_match_wants_exclusive_without_idle_waste`
- `loco::tests::jump_observe_remote_ignores_overlap_bit_and_sharp_turns_renew_cleanly`
- `walk::tests::consecutive_long_ladder_climbs_and_long_wall_settle_reset_via_observe_approach`
- Command: `cargo test --locked --offline -p larp-coop-dll` -> **264 unit + 3 `phase4` tests passed (0 failed, 0 ignored)**.

---

## 4. Block 3 Summary — Deterministic 30 / 60 / 100 Hz & Irregular-Frame Regressions

### Files Modified
- `crates/larp-coop-dll/src/ped_anim.rs`

### Coverage Added & Verified
- **`multi_rate_and_irregular_frames_keep_transitions_bounded_without_per_tick_spam`:**
  - Executes a complete free-roam sequence (sprint North -> pause & stop with preserved `SPRINT` flag -> Standing-to-Crouch ON + fast Crouch OFF -> Jump -> mid-air Parkour vault -> Land -> 3 m static Scenario Approach + Start + Normal Exit -> steady Swim -> consecutive > 1.1 s Ladder #1 -> Swim -> Ladder #2) across **30 Hz**, **60 Hz**, **100 Hz**, and **irregular frame timings** (`[8, 33, 12, 55, 16, 120, 10, 45] ms`).
  - Verifies bounded `GoStraight` renewals (`1..=6` in 1 s sprint, `1` in 1 s static Scenario Approach, `1` in 1 s steady Swim regardless of Hz), single `StandStill`, `move_rate = Some(1.0)` restoration, single native scenario exit clear, zero overlap jump triggers, and native `TASK_CLIMB_LADDER` mount on Ladder #2.
- **`multi_rate_and_irregular_frames_recover_genuine_interrupted_tasks_only`:**
  - Verifies across **30 / 60 / 100 Hz** and **irregular frames** that both `FootWalker` (in steady `Scenario` Approach) and `SwimWalker` (in steady `Swim`) ignore isolated 1-tick `GET_SCRIPT_TASK_STATUS >= 3` glitches and recover immediately on the 2nd consecutive ended tick (even inside `GO_RENEW_MIN_MS`), and that standing turns (`TASK_ACHIEVE_HEADING`) recover once after `TURN_RETRY_MS` without spamming.
- **`multi_rate_and_irregular_frames_honor_vehicle_exit_grace_and_pause_resume`:**
  - Verifies across **30 / 60 / 100 Hz** and **irregular frames** with `combat_on = false` that `POST_VEH_EXIT_GRACE_MS (1_800 ms)` suppresses stuck recovery independently of combat pause, that recovery only fires after `POST_VEH_EXIT_GRACE_MS + STUCK_MS (3_300 ms)` followed by `STUCK_RELOCATE_COOLDOWN_MS (1_500 ms)`, and that settling across a 2 s pause/resume never triggers a tick-1 warp.
- Command: `cargo test --locked --offline -p larp-coop-dll` -> **267 unit + 3 `phase4` tests passed (0 failed, 0 ignored)**.

---

## 5. Block 4 Summary — Verification Evidence & Pending Items

### Exact Commands & Results (Offline, Post-Final Edit)
| Check | Command | Result |
|---|---|---|
| Linux unit & integration tests | `cargo test --locked --offline -p larp-coop-dll` | **PASS** — 267 unit + 3 `phase4` tests passed (`0` failed, `0` ignored) |
| Linux strict Clippy | `cargo clippy --locked --offline -p larp-coop-dll --all-targets -- -D warnings` | **PASS** — 0 warnings |
| Windows MSVC cross-check | `MSVC_SYSROOT=<msvc-sysroot> cargo check --offline --locked --target x86_64-pc-windows-msvc -p larp-coop-dll` | **PASS** — 0 errors, 0 warnings |
| Windows MSVC strict Clippy | `MSVC_SYSROOT=<msvc-sysroot> cargo clippy --offline --locked --target x86_64-pc-windows-msvc -p larp-coop-dll -- -D warnings` | **PASS** — 0 warnings |
| Zero-Leak hygiene audit | `rg` scan for host paths and third-party identifiers across all 5 edited files | **PASS** — 0 matches |

### Modified Files (Strict On-Foot Scope Only)
- `crates/larp-coop-dll/src/walk.rs`
- `crates/larp-coop-dll/src/loco.rs`
- `crates/larp-coop-dll/src/ped_anim.rs`
- `crates/larp-coop-dll/src/win/game.rs`
- `qa/MOVEMENT_HANDOFF.md`

### Pending / Not Verified Here
- **Live visual validation:** Not performed (no live game launched in this round; no visual validation claimed).
- **Re-packaging (`dist/`):** Intentionally untouched per round scope; rebuild release packages once the candidate is ready for live visual verification.
- **Known accepted engine limits (not reopened):**
  - Mounting a ladder directly from water still relies on the native mount/retry followed by the `2.2 s` 3D track fallback (`DECISIONS.md`).
  - Stopping from fast swim in choppy waves intentionally avoids untested `0.0` blend ratios or per-wave `ClearPedTasks` calls; verify visually whether water stopping overshoot is negligible in live play.

---

## 6. Single-Game + Bot Visual Verification Matrix

> **Status: PENDING LIVE TEST (NOT VISUALLY VALIDATED).**
> Attach one secondary bot to a private local session (e.g. via `qa/run_free_roam_bot.py` and the rebuilt DLL) and observe the stand-in in free roam:

| # | Action (Player / Bot) | Expected Native Behavior | Pass Signal |
|---|---|---|---|
| 1 | Sprint straight 5 s, then drop packets / stop abruptly | Smooth sprint -> deceleration into exact spot -> single stand-still | Stand-in stops cleanly at target instead of running 4+ m past after prediction ends |
| 2 | Walk slowly (`~0.4 m/s`), climb stairs, then stand `0.7–1.2 m` behind a railing/doorframe | Slow walk & stairs never warp; blocked railing/doorframe recovers cleanly once | Zero false warps on stairs/slow walk; blocked ped relocates once after ~2.4 s with no back-to-back bouncing |
| 3 | Stand still -> tap Crouch ON & fast OFF -> Jump from standstill -> Jump while running | Standing crouch/jump breaks idle cleanly; running jump keeps forward arc | No frozen crouch transitions, no standing jump stuck in idle, no mid-air stall |
| 4 | Climb Ladder #1 (> 2 s), dismount or drop into water, then climb Ladder #2 | Both ladders attempt native rung climb cleanly | Ladder #2 climbs rungs natively instead of immediately gliding upward |
| 5 | Walk toward a scenario (> 2 m), cancel mid-approach; then enter a scenario and exit normally | Approach walks smoothly; normal exit plays once and resumes walking | No abrupt stop/stutter on cancelled approach and no double-clear hiccup when leaving a scenario |
| 6 | Swim in open water -> tread still -> climb/walk ashore; exit a parked vehicle (combat OFF) | Smooth swim/tread/ashore handoff; calm door exit with no sideways snap | No premature stuck warp during `TaskLeaveVehicle` even with combat disabled |

---

## 7. Cross-Review Hardening Round (All 9 Findings from `qa/SAVE_HANDOFF.md` Section 1)

Every finding raised in `qa/SAVE_HANDOFF.md` Section 1 (Priority 1–2 items #1–#7 and Low-priority items #8–#9) was verified against the live DLL code, deterministically reproduced before editing, resolved strictly inside the DLL on-foot movement and vehicle-exit paths (no new low-level hooks, no redesign), and covered by deterministic regression tests with real controllers.

### 7.1 Pre-Fix Reproduction Evidence (Exact Before-Fix Failures)
Before modifying production logic, deterministic tests were executed with `cargo test --locked --offline -p larp-coop-dll -- stuck_watch_avoids_false_relocations vehicle_boarding_high_speed_bailout` and **all 3 failed as predicted**:
1. `walk::tests::stuck_watch_avoids_false_relocations_on_sloped_curbs_and_micro_settle`: panicked (`sloped curb (gap_xy=0.30, dz=0.40) must not trigger close-band warp at t=2400`).
2. `walk::tests::stuck_watch_avoids_false_relocations_on_switchback_stairs`: panicked (`180-deg switchback stair climb gaining elevation must not false-warp at t=750`).
3. `walk::tests::vehicle_boarding_high_speed_bailout_animates_beyond_normal_exit_gap`: panicked (`left: FinishExit { warp_out: true, cancel_entry: false }, right: StartExit { leave_flags: 4160 }`).

### 7.2 Before/After Resolution Table (Findings #1–#9)
| # | Finding | Root Cause (Before) | Localized Fix (After) | Deterministic Verification |
|---|---|---|---|---|
| 1 | Ped-capsule collision warp loop (`0.65–0.95 m`) | `StuckWatch` had no awareness of the local player's ped capsule occupying `target`, causing repeated close-band warps every `3.9 s` in doorways/elevators. | Added `StuckObs { blocker_pos }` wired to `ctx.local_pos`; close-band warps (`< 1.5 m`, `gap_xy <= 1.05 m`) are suppressed while `blocker_pos` occupies `target` (`<= 0.85 m` XY, `<= 1.2 m` Z). Genuine close-band blocks recover immediately once the local player steps away. | `walk::tests::stuck_watch_suppresses_capsule_loop_and_curve_skirting_while_keeping_genuine_recovery` |
| 2 | Sloped curbs (`|dz| <= 0.65 m`) & `< 0.30 m` micro-settle false warps | `StuckWatch` used 3D `far()` while `FootWalker` ignores `|dz| <= 0.65 m`, and required `0.30 m` progress in the `0.45..1.49 m` band. | Aligned `StuckWatch` gap metric with `FootWalker` (`|dz| <= 0.65 m` uses 2D `gap_xy`) and lowered close-band progress credit to `STUCK_CLOSE_MOVED_M = 0.22 m`. | `walk::tests::stuck_watch_avoids_false_relocations_on_sloped_curbs_and_micro_settle` |
| 3 | Curved paths, prop skirting & 180-degree switchback stairs false warps | Projection onto the straight line from `anchor.at` to `target` read `<= 0` on 180-degree staircases (`STUCK_FLOOR_MS = 750 ms`) and curved prop skirting, and `StuckWatch` never saw live ped ground speed. | Wired `live_speed` (`velocity_of(id)`) into `StuckObs::live_speed`; added `stair_z_progress` (`|target_dz| > 0.65 m`, `>= 0.25 m` vertical gain toward target floor) and bounded `curve_skirting` (`live_speed >= 0.55 m/s`, `moved_xy >= 1.25 m`, `gap_3d <= start_gap + 0.90 m`). Endless wall drift and sideways fence oscillation still recover genuinely. | `walk::tests::stuck_watch_avoids_false_relocations_on_switchback_stairs`, `walk::tests::stuck_watch_suppresses_capsule_loop_and_curve_skirting_while_keeping_genuine_recovery` |
| 4 | Spurious `TASK_JUMP` on exact `FinishExit` tick | `FinishExit` called `self.jump.reset()` (clearing `was_jumping`) and fell through to `OnFootMode::Jump`, immediately firing `TASK_JUMP` whenever `pflag::JUMPING` flickered high on exit/bailout. | Added `JumpController::note_vehicle_exit(now, remote_jumping)` (`POST_VEH_EXIT_JUMP_SUPPRESS_MS = 600 ms`, syncing `was_jumping` without losing edge tracking) across `StartExit`, `FinishExit`, `riding.take()`, and `on_deck` exit; `FinishExit { warp_out: false, cancel_entry: false }` returns immediately. | `loco::tests::jump_controller_suppresses_spurious_jump_on_vehicle_exit_and_same_tick_put_reconcile`, `ped_anim::tests::full_vehicle_exit_transition_respects_settle_hold_jump_suppress_grace_and_resumes_cleanly` |
| 5 | `FinishExit` cutting off `CTaskExitVehicle` step-out / roll tail | The tick `IsPedInAnyVehicle` flipped `false`, `FinishExit` fell directly into `OnFootMode::Locomotion` (`StandStill` / `GoStraight`), cutting off the door-exit / bailout finishing animation. | Added `VehicleBoarding::exit_settle_holding(now)` (`EXIT_SETTLE_HOLD_MS = 350 ms`, armed only on natural `FinishExit`, cleared on re-entry/warp/cancel/reset). `Avatar::act` holds primary tasks during the 350 ms tail (keeping `jump.observe_remote` and `stance.observe_approach` fresh; preempted immediately by downed/ragdoll/re-entry), and `keep_obedient` treats the settle window as `vehicle_busy`. | `walk::tests::vehicle_exit_settle_hold_warp_grace_and_curb_assist_guards`, `ped_anim::tests::full_vehicle_exit_transition_respects_settle_hold_jump_suppress_grace_and_resumes_cleanly` |
| 6 | `LargeGapRecovery`, `warp_m`, `EXIT_MAX_GAP_M`, and duplicated `post_veh_grace_until_ms` bypassing vehicle grace | High-speed bailout gaps (`> 16 m`) skipped `StartExit` to `warp_out`; `LargeGapRecovery` (`> 25 m`) and `warp_m` (`15 m`) ignored post-exit grace; `Avatar::fight()` owned a second `post_veh_grace_until_ms` timer that never updated when `combat_on == false`. | Added `EXIT_BAILOUT_MAX_GAP_M = 35.0 m` on bailout `Exiting`, `effective_warp_limit` (`EXIT_GRACE_WARP_M = 28.0 m` during grace), and `suppress_large_gap_during_veh_grace` (holds `< EXIT_GRACE_HARD_TP_M = 45.0 m`, preserving cross-map teleports `>= 45 m`). Removed duplicate `Avatar::post_veh_grace_until_ms`; `self.stuck.pause_for_vehicle_exit(now)` runs unconditionally at the top of `Avatar::act()` as the single source of truth for both `fight()` and on-foot guards. | `walk::tests::vehicle_boarding_high_speed_bailout_animates_beyond_normal_exit_gap`, `walk::tests::vehicle_exit_settle_hold_warp_grace_and_curb_assist_guards`, `ped_anim::tests::full_vehicle_exit_transition_respects_settle_hold_jump_suppress_grace_and_resumes_cleanly` |
| 7 | Curb-assist unguarded during vehicle grace & blind to ambient `PopVeh` traffic | `OnFootMode::Locomotion` checked only `ctx.vehicle_slots` (shared vehicles) and did not check `veh_grace`, letting stalled peds vault onto ambient traffic hoods or newly exited vehicles. | Added `walk::allow_curb_assist(near_vehicle, veh_grace)` and lazy `Avatar::near_any_vehicle(here, target, ctx)` checking `ctx.my_vehicle` and `ctx.pop_vehicles` (collected once per tick from `world_pop.mirror_vehicles()` and `world_pop.owner_published_vehicle_entries()`) only when `walk::curb_candidate(here, slot.pos)` holds. | `walk::tests::vehicle_exit_settle_hold_warp_grace_and_curb_assist_guards`, `ped_anim::tests::full_vehicle_exit_transition_respects_settle_hold_jump_suppress_grace_and_resumes_cleanly` |
| 8 | 1-tick visual pop & abrupt heading snap on `put_keep_tasks` close-band stuck warp | `drive_locomotion` always called `SetEntityHeading` and returned early after `put_keep_tasks`, leaving the stale `GoStraight` task running for 1 tick from the relocated coordinate. | In `drive_locomotion`, close-band `put_keep_tasks` (`< STUCK_GAP_M`) skips the abrupt `SetEntityHeading` snap, updates `here = slot.pos`, calls `self.forget_orders()`, and falls through immediately to `FootWalker` on the **same tick** (`StandStill` / `AchieveHeading` / fresh `GoStraight`). | `loco::tests::jump_controller_suppresses_spurious_jump_on_vehicle_exit_and_same_tick_put_reconcile` |
| 9 | Redundant `ClearPedTasks` on water-to-ladder `instant = true` retry | `should_clear_before_climb` unconditionally cleared tasks whenever `guard.swimming` was true, interrupting the first water mount attempt on the `1.1 s` `instant = true` retry. | Added `is_instant_retry: bool` to `ped_anim::should_clear_before_climb`: clears swimming tasks only on initial mount (`!is_instant_retry`), preserving live ladder latch attempts on retry. | `ped_anim::tests::clear_helpers_preserve_native_tasks_for_crouch_jump_climb_and_swim` |

### 7.3 Post-Fix Verification Commands & Results
| Check | Command | Result |
|---|---|---|
| Linux DLL tests | `cargo test --locked --offline -p larp-coop-dll` | **PASS** — **274 unit + 3 `phase4` = 277 passed**, `0` failed, `0` ignored |
| Linux strict Clippy | `cargo clippy --locked --offline -p larp-coop-dll --all-targets -- -D warnings` | **PASS** — `0` warnings, `0` errors |
| Windows MSVC cross-check | `MSVC_SYSROOT=<msvc-sysroot> cargo check --offline --locked --target x86_64-pc-windows-msvc -p larp-coop-dll` | **PASS** — `0` errors, `0` warnings |
| Windows MSVC strict Clippy (`--lib`) | `MSVC_SYSROOT=<msvc-sysroot> cargo clippy --offline --locked --target x86_64-pc-windows-msvc -p larp-coop-dll -- -D warnings` | **PASS** — `0` warnings, `0` errors |
| Windows MSVC strict Clippy (`--all-targets`) | `MSVC_SYSROOT=<msvc-sysroot> cargo clippy --offline --locked --target x86_64-pc-windows-msvc -p larp-coop-dll --all-targets -- -D warnings` | **PASS** — `0` warnings, `0` errors |

---

## 8. Read-Only Cross-Audit of `save_sync.rs` and `mod_files.rs` (Data-Loss & Overwrite Risk Report)

> **Scope:** Strictly read-only audit of `crates/coop-proto/src/save_sync.rs` and `crates/coop-launcher/src/mod_files.rs` (plus call-site verification in `crates/coop-launcher/src/main.rs` and `crates/coop-server/src/save_srv.rs`). **No files outside DLL movement/exit + this document were edited.**

### Confirmed Strengths
- Staged swap + double-rollback in `replace_gameplay_with`, `SwapFailure { live_intact }` gating cleanup of freshly created backups, explicit propagation of `remove_previous` and `remove_backup` errors, non-following `symlink_metadata` guards on direct artifacts, dangling-symlink recovery across multi-hop chains, and `File::create_new` in staging are well-structured and well-tested against injected faults.

### Verified Findings Ordered by Severity

1. **HIGH — `SA-1` (Concrete Data Loss & Cross-Profile Overwrite): Fixed sibling names (`saves.*`) collide when two symlinked save targets share a parent directory**
   - **Locations:** `crates/coop-proto/src/save_sync.rs:298-304`, `429-434`, `566-567`; `crates/coop-launcher/src/mod_files.rs:344-349`, `454-460`.
   - **Mechanism:** `solo_backup_dir`, `sync_marker_path`, and all staging/previous paths are computed via `saves_dir.with_file_name("saves.*")`, discarding the resolved directory's actual basename. If two installations symlink `data/7952987A/saves` to distinct directories in the same parent folder (e.g. `<root>/profile_a` and `<root>/profile_b`), both map to the **exact same** `<root>/saves.solo-backup` and `<root>/saves.coop-synced.txt`.
   - **Impact:** Syncing `profile_a` creates `<root>/saves.solo-backup` (Profile A's solo save) and `<root>/saves.coop-synced.txt`. Syncing `profile_b` then sees both files present and valid (`SavesCheck::Ready`), returns `BackupOutcome::PreservedExisting` **without backing up Profile B's solo save**, swaps the Host save into `profile_b`, and **permanently deletes Profile B's solo save via `remove_dir_all(&previous)`**. Restoring `profile_b` later overwrites `profile_b` with Profile A's save and deletes Profile A's backup.
   - **Recommended fix:** Key sibling names by the target directory's basename (`<basename>.solo-backup`, `<basename>.coop-synced.txt`, `<basename>.sync-stage`, etc.), which stays literally `saves.*` for standard `saves` folders.

2. **HIGH — `SA-2` (Silent Truncation / Corrupt Bundle Overwrite): `pack_saves_dir` / `collect_files_recursive` swallows directory-read and `file_type()` errors**
   - **Locations:** `crates/coop-proto/src/save_sync.rs:130-152`, `179-196`.
   - **Mechanism:** Unlike `copy_selected` (which propagates `?`), `collect_files_recursive` ignores `fs::read_dir` failure (`let Ok(rd) = ... else { return Ok(()); }`), flattens `rd` errors (`rd.flatten()`), and skips `entry.file_type()` failures (`let Ok(ft) = ... else { continue }`). Additionally, lines `184-190` compare `name == format!("v{max_v}")`, which silently drops leading-zero version folders such as `v01` (since `parse_version_dir("v01") == Some(1)` while `format!("v1") != "v01"`).
   - **Impact:** A transient Host read/lock error on a container (e.g. `Player~*` or `SARC*`) silently produces a partial save bundle signed with a valid BLAKE3 digest; Guests applying that bundle replace their entire gameplay save tree with an incomplete/corrupt campaign.
   - **Recommended fix:** Propagate `?` on `read_dir`, entry iteration, and `file_type()` (mirroring `copy_selected`), and preserve the winning version folder's original `PathBuf` rather than re-formatting `v{max_v}`.

3. **MEDIUM — `SA-3` (Settings Overwrite on Windows): Case-sensitive `SettingsProfileSettings~` & temp-segment filtering allows case-variant bundle injection**
   - **Locations:** `crates/coop-proto/src/save_sync.rs:97-103`, `115-128`, `651-657`.
   - **Mechanism:** `is_profile_settings_segment` uses case-sensitive `starts_with("SettingsProfileSettings~")` (and `is_temp_segment` uses case-sensitive `ends_with`). On case-insensitive Windows NTFS, a bundle path such as `.../settingsprofilesettings~111/v99/0` passes `validate_rel_path`, resolves into the Guest's already-copied `SettingsProfileSettings~111/` folder in `stage`, succeeds with `File::create_new` (higher `v99` does not collide with `v1`), and overrides the Guest's local graphics/audio/input profile settings when the game loads the highest version.
   - **Recommended fix:** Use ASCII case-insensitive prefix/suffix checks in `is_profile_settings_segment` and `is_temp_segment`.

4. **MEDIUM — `SA-4` (Windows NTFS Directory Junctions Mishandled): `inspect_save_target` checks `path.is_symlink()` without recognizing `IO_REPARSE_TAG_MOUNT_POINT` (`mklink /J`)**
   - **Locations:** `crates/coop-launcher/src/mod_files.rs:438-476`, `398-434`.
   - **Mechanism:** Standard non-admin Windows users link shared save folders via NTFS Directory Junctions (`mklink /J`). In Rust on Windows, `Path::is_symlink()` returns `false` for junctions, and `symlink_metadata(junction).file_type().is_dir()` is `false` on modern Rust toolchains (`1.78+`), causing `inspect_save_target` to return `InvalidTarget { missing_active: true }` and block both sync and game launch on healthy junctioned saves. Conversely, on any runtime where a junction reports `is_dir() == true` with `is_symlink() == false`, `replace_gameplay_with` would rename/remove the junction directly instead of operating on its canonical target.
   - **Recommended fix:** On `#[cfg(windows)]`, treat directory reparse points (`FILE_ATTRIBUTE_REPARSE_POINT` / `fs::read_link().is_ok()`) through the same linked-target inspection and canonicalization path as symlinks.

5. **MEDIUM — `SA-5` (Public API Guard Asymmetry): `restore_solo_saves` does not verify `saves.coop-synced.txt`**
   - **Locations:** `crates/coop-proto/src/save_sync.rs:515-518`, `640-645`, `690-725`.
   - **Mechanism:** While `apply_bundle_to_saves` refuses a stale `saves.solo-backup` when `read_sync_marker(saves_dir)` is `None`, the public `restore_solo_saves` has no equivalent check and `replace_gameplay_with` treats missing `saves.coop-synced.txt` as `Ok(())`. Currently mitigated inside `coop-launcher` by `inspect_saves_state`, any direct caller of `coop_proto::save_sync::restore_solo_saves` on a directory with a leftover stale backup after solo progress would overwrite newer solo progress with the stale backup.
   - **Recommended fix:** Enforce `read_sync_marker(saves_dir).is_some()` in `restore_solo_saves` (or split an explicit `restore_solo_saves_unchecked` for manual recovery).

6. **LOW — `SA-6` (Ancillary Launch-Gate & Edge-Case Gaps)**
   - `mod_files.rs:33-35` (`SavesRecoveryState::blocks_game_launch`): only blocks launch on `!active_exists || previous_dir || stage_dir`; leaves `pending_marker`, `backup_tmp_dir`, `stale_backup`, and `invalid_marker` unblocked when launching in Host mode or with `auto_sync_save = false`.
   - `mod_files.rs:317-330` (`inspect_saves_state_for`): a dangling symlink at primary `data/7952987A` has `primary.is_dir() == false`, silently falling through to `vodka/data/7952987A` or `amd/data/7952987A` if present (operating on another build's saves), or returning `SavesCheck::Ready` on the nonexistent child when no fallback exists.
   - `mod_files.rs:587` (`disable_conflicting_mods`): unlike `restore_disabled_mods` (line 627), calls `fs::rename(path, disabled)` without checking `!disabled.exists()`, silently overwriting an older `.disabled` file of the same name.
   - `save_sync.rs:604-607`, `648-663`: after `BackupOutcome::NoLocalSave`, `saves.coop-synced.txt` persists with no `saves.solo-backup` (cannot be cleared via `restore_solo_saves`), and a second sync backs up the first Host co-op save as `saves.solo-backup`.
   - `save_sync.rs:330-334` (`has_solo_backup`): checks only for any top-level entry in `saves.solo-backup` (an empty subdirectory passes `PreservedExisting` during apply, even though `restore_solo_saves` later rejects it as containing zero gameplay files).
