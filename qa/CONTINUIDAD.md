# Continuity: cuts, passengers, ground, visible test

Base `45c4c85`. Wire 30 and IPC 28 unchanged. Input: real run `run-candidato-20261220-150638`
(build `9a2c89e`, saved capture replayed; its trace is byte-identical, SHA-256, to the previous
run's, so both "traces" are the same capture and are counted once). No in-game validation.

## 1. The run (facts and definitions)

- Warps 105 -> 10. The 9 `lag` warps are ids 1349 (x6) and 684 (x3): owner-local 2446 and 252,
  both `veh_kind = 2` (boats, z 0.2-0.3). The progress watch excludes boats by design (water, no
  wheel contact), so they keep the warp rule. Road traffic: 1 warp (`blocked`).
- Birth error p50 0.2 m, max 2.4 m (`sync_traj birth`, 228 births); request staleness p50 0.5 m.
- `stall` = one 1 s window where a driven wheeled body achieved < 25 % of its target's movement
  with > 6 m gap. 240 episodes on 68 ids; engine-reported speed at detection p50 **0.0 m/s**; 240/240
  on their wheels; driver present in 83/240. A body standing still with the engine at 0 m/s and
  no driver in 2/3 of the cases is not occupant AI braking; it matches the binary note that
  `SET_ENTITY_VELOCITY` writes the **active** collider's velocity. The cause of the inactive
  collider is still not proven.
- Stall chronology per id: episodes per id p50 3, max 12; **interval between stalls of the same id
  p10 = p50 = 4.0 s**: the 3 s follow + 1 s detection window. Gap at detection p50 10.8 m. By
  distance: <50 m 30, 50-120 m 102, >120 m 108.
- What the player calls "cuts" therefore matches the retry cycle: each physics retry leaves a
  non-responding body still for ~1 s (a visible stop, ~11 m lost), then the follow closes the gap
  at up to 36 m/s (a visible rush). A stall line by itself is not a visible cut; the cycle is.
- `no_order>2s=72` at 120-121 s counts lives without a recorded order 2 s after appearing,
  mostly `idle/none` (56) and animals (15): it is not a T-pose measure. The last samples read 0.

## 2. Cuts: smoothing (`LARP_COOP_SYNC_STALL_SMOOTH`)

- Retry backoff: a retry that stalls again doubles the next follow period (3, 6, 12, 24 s cap);
  a retry that works resets it.
- 300 ms probe: a retry is judged by the engine-reported speed after 300 ms (< 25 % of a target
  speed above 2 m/s = back to follow), instead of a full 1 s window with the body standing still.
- Bounded catch-up: a followed body moves at most target speed + 6 m/s per tick (was 36 m/s).
- Unchanged: single writer (frozen while followed), swept path, no teleports, measured clearance.

Offline (real smoother and pacer on slots reproduced from the capture with real sender/receiver
code; engine modelled: velocity has no effect beyond the given distance):

| actuator model | variant | warps | stalls | err p95 (m) | max step (m) | still p95/max <50 (s) | 50-120 | >120 | visible stops <50/50-120/>120 | rush frames |
| ideal | control | 4 | 0 | 12.78 | 1.8 | 0.1/0.1 | 0.1/0.1 | 0.1/0.1 | 0/0/0 | 79165 |
| ideal | trajectory | 3 | 0 | 7.82 | 1.8 | 0.1/0.1 | 0.1/0.1 | 0.1/0.2 | 0/0/0 | 66047 |
| ideal | trajectory + smooth | 3 | 0 | 7.82 | 1.8 | 0.1/0.1 | 0.1/0.1 | 0.1/0.2 | 0/0/0 | 66047 |
| no effect beyond 100 m | control | 791 | 0 | 57.01 | 0.6 | 0.1/0.1 | 2.9/6.1 | 2.8/6.9 | 0/105/1177 | 8111 |
| no effect beyond 100 m | trajectory | 37 | 1185 | 16.92 | 0.6 | 0.1/0.1 | 1.3/1.7 | 1.0/1.7 | 0/47/740 | 61158 |
| no effect beyond 100 m | trajectory + smooth | 0 | 876 | 22.86 | 0.6 | 0.1/0.1 | 1.3/1.7 | 1.0/1.7 | 0/28/175 | 53417 |
| no effect beyond 60 m | control | 851 | 0 | 57.50 | 0.5 | 0.1/0.3 | 3.0/6.3 | 2.8/6.6 | 0/266/1178 | 4086 |
| no effect beyond 60 m | trajectory | 37 | 1262 | 16.99 | 0.6 | 0.1/0.1 | 1.0/1.7 | 1.0/1.0 | 0/95/742 | 61827 |
| no effect beyond 60 m | trajectory + smooth | 0 | 900 | 23.06 | 0.6 | 0.1/0.2 | 1.0/1.7 | 1.0/1.0 | 0/23/173 | 52477 |

- With an ideal actuator nothing changes (no stalls).
- With a dead actuator: warps 37 -> 0, visible stops >120 m 740 -> 175 and 50-120 m 47 -> 28
  (60 m model: 95 -> 23), rush frames 61k -> 3.5k with 4 m/s margin; with the chosen 6 m/s margin
  error p95 is 22.9 m (17 m without smoothing, 28 m with 4 m/s): the car trails a bit more instead
  of stopping and rushing. Lag is the accepted cost; no risk path (no pass-through, no launch).
- Tests: `stall_pacer_backs_off_failed_retries_and_probes_fast`, `stall_catch_up_stays_near_the_target_speed`,
  `smoothing_removes_the_periodic_visible_stops_of_a_dead_actuator` (10 -> 1 stops, 279 -> 0 rush frames, 0 warps).

## 3. Passengers (`LARP_COOP_SYNC_PASSENGERS`)

- Code path: every 500 ms `try_seat_mirror` checks the seat; an unseated ped got
  `TASK_STAND_STILL(-1)` and, in the same tick, `SET_PED_INTO_VEHICLE`. An on-foot task issued just
  before the seat placement can survive inside the vehicle: a T-pose candidate (not proven).
- Fix: the stand-still is only for waiting; a seat placement first issues `CLEAR_PED_TASKS`
  (verified table entry `0xE9500D321E10C3ED`; the non-immediate variant, which does not eject) and
  then the seat. Seated peds get no orders, as before. Drivers and passengers share the path; local
  ped, missions, police and dead peds are not on it.
- Evidence for the next run: `sync_cont pax id= seat= when=seat|after_1500ms primary=[..] movement=[..]`
  (read-only task-tree snapshot, first 400): a seated ped whose trees still show only on-foot task
  types, or none, is a confirmed seat without a seated posture.
- Test: `seat_placement_never_carries_a_stand_still_into_the_seat`.

## 4. Ground (`LARP_COOP_SYNC_GROUND`)

- The transition `dz` (`sync_traj ground`: p50 0.000 m, max 0.086 m) does not measure sustained
  penetration. Coordinate placements in the kinematic hold used the owner's origin height; a body
  placed there while our ground differs sinks until physics resumes and the engine pops it up.
- With the flag, a wheeled body's clearance above probed ground is measured once per second while
  it rests on its wheels under physics; kinematic-hold placements then use ground + that clearance
  when the probe hits the same level (2.5 m window: decks, ramps, bridges keep the owner's height).
  Boats are excluded. No fixed offset, no continuous snap.
- Evidence: `sync_cont sink n= p50= p95= max= sunk_gt5cm=`: how deep the owner height would have put
  the body below its measured rest height.

## 5. Visible test (package)

- The bot writes real phase events (`LARP_COOP_REPLAY_PHASE_FILE`): `preparing|capturing`,
  `claiming`, `playback {span_ms}`, `playback_end {reason}`, `recovering {secs}`, `done {status}`,
  `rejected {reason}`, stamped with its monotonic clock. Test `phase_lines_are_single_line_json_without_paths`.
- A package HUD reads them (and the script's own phases), watches the test process and shows
  ESPERANDO / PREPARANDO / BOT AL MANDO (remaining time, bar) / RECUPERACION / FIN / FALLO with
  cause through `hyprctl notify` (drawn above full-screen windows, no focus change), desktop
  notifications with a progress hint, a live terminal line and optional sound. Simulated
  scenarios (normal, abort, rejection, process killed) reach the right final state; the Hyprland
  call was accepted on this desktop; a screenshot could not be taken from this session.

## 6. Red before green

Mutations in a throw-away worktree **with its own target directory**:
`stall_pacer_backs_off_failed_retries_and_probes_fast`, `stall_catch_up_stays_near_the_target_speed`,
`seat_placement_never_carries_a_stand_still_into_the_seat` and `grounded_wheels_are_never_pulled_down_into_the_road`
FAILED with their fix reverted. The integration test `smoothing_removes_the_periodic_visible_stops_of_a_dead_actuator`
did not fail with the backoff and the step cap reverted (the 300 ms probe alone keeps it green) and
FAILED with the probe disabled (10 stops instead of 1): it guards the probe, the unit tests guard
the backoff and the cap.

## 7. Regression and package

| check | result |
|---|---|
| `cargo test --workspace` (Linux) | 910 passed, 0 failed |
| clippy `-D warnings`, Linux and `x86_64-pc-windows-msvc`, workspace, all targets | 0 warnings |
| `test-wine.sh` (isolated prefix): Windows tests + `load_dll`, Linux <-> Wine IPC/UDP loopback, package smoke | 581 passed, 0 failed; PASS |
| release builds (Linux stripped as `build-all.sh`, Windows DLL) | OK; no local paths (the launcher keeps its public issues URL) |
| package HUD: `--simular` (normal, abort, rejection, process killed), `--ensayo` (full flow with a fake game: FIN -> repeat -> waits for the game to close -> new folder -> FIN -> exit) | all reach the right final state, no stray processes |
| ped convergence (same capture): 95 % at 25.9 s vs 26.5 s previous run | no regression |

Candidate package (outside git): binaries of `8b20b39`, Direct launcher, hashes (binaries, capture
and QA scripts), the previous candidate `9a2c89e` as control, the existing capture unchanged,
one command with modes `combinado` (default) / `control` / `suavidad` / `pasajeros` / `suelo` /
`sin-flags`, the HUD, the simulator, `--ensayo`, a Spanish guide and report. Preflight passed.

## 8. Not demonstrated / resume point

- In game: fewer visible cuts, passengers without T pose, no sunk-then-popping cars, HUD legible in
  full screen (the Hyprland call is accepted here; no screenshot was possible from this session).
- The cause of the non-responding colliders stays open; the next run's `stall` lines with
  `driver=`/`engine_speed=` and the new `sync_cont pax` / `sync_cont sink` lines are the evidence.
- Boats keep the warp rule (9 of the 10 remaining warps); not changed on purpose.
- Resume: run the package (`combinado`, then `control` on another launch), read `INFORME.md` of
  both folders; if smoothing wins, make it default; read `sync_cont pax` types for seated peds.

## 9. Additional blocks

- **Loss and jitter.** `traj_eval` got seeded loss and jitter. With 5 % loss and 0-80 ms jitter, the slot error p95 rises from 2.6-4.2 m to 3.4-5.5 m.
  DLL stage on those slots:

| actuator model | variant | warps | err p95 (m) | visible stops <50/50-120/>120 | rush frames 
| ideal | control | 11 | 16.03 | 0/0/0 | 91046 
| ideal | trajectory | 4 | 9.61 | 0/0/0 | 78751 
| ideal | trajectory + smooth | 4 | 9.63 | 0/0/0 | 78705 
| no effect beyond 100 m | control | 804 | 56.76 | 0/89/1691 | 8880 
| no effect beyond 100 m | trajectory | 35 | 17.84 | 0/33/608 | 66794 
| no effect beyond 100 m | trajectory + smooth | 0 | 26.65 | 0/21/157 | 61431 

  Smoothing keeps 0 warps. Visible stops beyond 120 m drop from 608 to 157.
- **Braking and queueing at a crossing.** `braking_and_queueing_at_a_crossing_is_never_a_stall`: cruise, brake to 0, a 6 s queue and pull-away with a working actuator give 0 stalls and 0 warps, with and without smoothing. Blocked corridors return before the progress check, so a queued body is never followed through the car in front.
- **Four occupants.** `four_occupants_with_a_foreign_seat_and_a_late_spawn`:
  - no stand-still and seat placement in the same tick;
  - every placement clears first;
  - a foreign-held seat is never taken;
  - a late spawn is seated on its first check;
  - seated peds get no further orders.
- **Repeated test runs.** `--ensayo` with `LARP_QA_ENSAYO_REPEATS=5`:
  - 6 runs, each FIN, each in its own folder;
  - at most 2 helper processes alive at any time (one HUD, one simulated bot);
  - `exec` replaces the script on repeat, so nothing accumulates;
  - no stray processes at the end;
  - the repeat path waits for the game process to exit before relaunching.
- **Reassignment under loss.** Already covered by the S4 in-process suite (`global_s4_inproc.rs`), which is part of the 910 passing tests; not repeated here.

## 10. Correction found while checking the passenger natives

The passenger fix called `CLEAR_PED_TASKS` with one cell. Every existing call in this build passes
two cells, `(ped, false)` (`win/fight.rs`, `win/game.rs` revive path), and `qa/MOVEMENT_HANDOFF.md`
records that this call breaks a `TaskStandStill(-1)` cleanly. The call now uses the same two-cell
form. Package DLL rebuilt from this commit (previous DLL kept as `previo-8b20b39`). After it: Linux 912 passed / 0 failed, Wine 583 passed / 0 failed, PASS.

## 11. Wheel contact at the physics transition

With `LARP_COOP_SYNC_GROUND`, each hold -> physics transition logs (first 200)
`sync_cont contact before(pitch= roll= wheels=) after(pitch= roll= wheels=) dz=`. It reads
`GET_ENTITY_ROTATION`, `IS_VEHICLE_ON_ALL_WHEELS` and the position on either side of
`SET_VEHICLE_ON_GROUND_PROPERLY`, all read-only and in the verified table. It tells a tilted chassis
(pitch/roll change) apart from sunk wheels (dz with wheels already down). Telemetry only, no
behaviour change.
