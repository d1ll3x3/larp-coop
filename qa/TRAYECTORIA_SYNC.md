# Trajectory sync: late spawns, cars driving through cars, ground contact

Branch `global-active`. Wire 30, IPC 28 unchanged. Input: the first real run without the replay
loop (`run-candidato-20261220-061442`, build `4c5c67c`, kinematic hold on, 60 s capture saved,
`pop_map` on). Nothing below was validated in game; offline numbers come from real code with a
stated engine model.

## 1. What the real run says (facts)

- 105 warps on 51 ids: 100 `lag`, 5 `blocked`, 0 `hold`, 0 `stream_jump`. `col_hold=54`.
  **The previous night's diagnosis (hold as the main cause) does not hold for this run.** `lag`
  is the residual class: it says no hold, no blocked corridor and no stream jump were seen, not
  what happened.
- `slot_age=0 ms` on 104 of 105 warps measured the IPC refresh, not data freshness: the bridge
  interpolates every frame, so the slot changes every frame. The genuine sample age is
  `slot.age_ms` (written by the bridge from `track.heard_ms`); the warp line now prints it as
  `sample_age`.
- Clock alignment without equating zeros: the server's first `pop_map owner=2` registration
  (`t_ms=138272`) and the DLL handover line (`134.302`) mark the same event, offset 3.97 s.
- First spawn vs later loss (`warp_lives.py`): **1 of 51** first warps happens within 3 s of the
  life's registration (id 2590, 0.9 s); the others come a median 14 s after registration and repeat
  every ~6 s (p10/50/90 4.1/6.3/16.7 s). 50 of 51 warped lives are moving vehicles; warped lives
  pass closer to the player (min distance p50 51 m) than lives without warp (178 m).
- Signature of the repeats: gap ~58 m at ~10 m/s. With the rule `34 m + 0.9 v` sustained 800 ms
  a body that does not move at all warps after `43/v + 0.8` = 5.1 s with a ~51 m gap: the observed
  numbers are those of a body that is essentially not moving between warps.
- Wrapper `cobertura 95 % = 0 s` was an artifact: the first mirror sample still counted the
  host's own 200 vehicles and 286 peds (before the handover released them); that became the
  "peak", so 95 % and 100 % read 0 s. Fixed in `qa/full_pop_replay.py`
  (`_after_handover_release`): convergence is measured from the first sample after the release,
  times still from mirror start. Same run, recomputed: vehicles first 0.51 s, 95 % 7.12 s,
  100 % 20.85 s; peds 95 % 26.45 s, 100 % 40.72 s.

## 2. Case 2590 (parked, gap 119 m, 24 m from the player): wrong adoption by number

- Owner truth (saved capture, owner-local 512 -> canonical 2590): parked for the whole trace at
  (-344.6, 1308.5).
- The host had its own vehicle with **local id 2590** and the **same model** `0x96412be222f408b`
  (`pop_map owner=1 local=2590 canon=974`, registered at (-318.0, 1640.6)).
- In the handover grace the DLL adopts by `owner_id_to_veh.get(&slot.net_id)`: the canonical id
  of a mirror slot was looked up in the map of the host's own local ids. Same number, same model:
  another car was adopted, and the warp moved it 119 m 0.9 s later.
- Fix (default on, a correctness bug): identity adoption also has to be in place
  (`id_adoption_in_place`: within the spatial adoption range). Test
  `fresh_spawn_and_identity_adoption_use_the_current_place` uses the captured coordinates.

## 3. Repeated ids 2413 and 3199, and where the lag does not come from

Owner truth: 2413 (local 734) drives at up to 15.9 m/s with stops; 3199 (local 2446) at ~12.5 m/s.
Their warps repeat every 4-10 s with 44-73 m gaps at 124-246 m from the player, and 2413 keeps
warping at 54 m and 27 m.

Reproduction of every link before the DLL with real code (`traj_eval.rs` in `coop-client`,
`trajectory_relay.rs` in `coop-server`), saved capture as input, no loss:

| link (real code) | 0-60 m | 60-85 m | 85-160 m | 160-280 m | 280-450 m |
|---|---:|---:|---:|---:|---:|
| owner scheduler -> receiver interpolator: genuine interval p50 / p95 (ms) | 128 / 144 | 256 / 272 | 256 / 272 | 256 / 272 | 272 / 272 |
| same: slot error vs owner p95 (m) | 2.6 | 3.0 | 2.8 | 3.5 | 4.2 |
| server recipient planner, healthy recipient: interval p50 / p95 (ms) | 132 / 132 | 264 / 264 | 264 / 264 | 264 / 264 | 264 / 264 |
| server planner, recipient under frame-time pressure | 132 / 198 | 264 / 462 | 330 / 462 | 330 / 462 | 396 / 528 |

- Hypothesis tested and refuted: far moving cars are **not** left on the 2 s tier-3 period;
  `prioritize_veh_tier` promotes moving vehicles (`moving_vehicles_get_dense_genuine_samples_near_and_far`).
- The bridge's `gap>1s = 2133` cuts come from parked vehicles, which are sent rarely by design;
  moving vehicles get a sample every ~260 ms in both the owner and the server planners.
- So, within the model, sender, server and bridge deliver a slot within ~3-4 m of the owner. The
  divergence is after the slot: in how the engine responds to the velocity the controller writes.

DLL stage (`night_controller.rs`, real `PopVehSmoother`, slots from the stage above):

| actuator model | variant | warps | warps/veh-min | stalls | err p50 (m) | err p95 (m) | err p95 <50 m (m) | birth err p50 (m) | birth err p95 (m) | max step (m) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| ideal | control | 4 | 0.02 | 0 | 0.56 | 12.78 | 3.24 | 9.04 | 42.96 | 1.8 |
| ideal | trajectory | 3 | 0.02 | 0 | 0.50 | 7.82 | 3.07 | 0.88 | 4.48 | 1.8 |
| no effect beyond 100 m | control | 791 | 4.20 | 0 | 4.17 | 57.01 | 3.55 | 9.04 | 42.96 | 0.6 |
| no effect beyond 100 m | trajectory | 37 | 0.20 | 1185 | 0.71 | 16.92 | 3.09 | 0.88 | 4.48 | 0.6 |
| no effect beyond 60 m | control | 851 | 4.52 | 0 | 5.88 | 57.50 | 4.46 | 9.04 | 42.96 | 0.5 |
| no effect beyond 60 m | trajectory | 37 | 0.20 | 1262 | 0.71 | 16.99 | 3.32 | 0.88 | 4.48 | 0.6 |

- With an ideal actuator the real controller makes 4 warps on the whole capture, not ~105: the
  controller logic and the stream are not what produces the repeats.
- A model where velocity writes have no effect beyond 60-100 m overshoots (791-851 warps): the
  real failure is partial (some bodies, some of the time). Which bodies and why (frozen, inactive
  physics, an occupant AI braking, terrain) is **not determined offline**; it is what the new
  per-life lines measure (section 5).

## 4. Fixes

| change | default | evidence |
|---|---|---|
| identity adoption must be in place | on | case 2590 |
| first appearance at the owner's current pose when free (async create lands at the old request pose) | `LARP_COOP_SYNC_TRAJECTORY` | birth error p50 9.0 -> 0.9 m, p95 43 -> 4.5 m (model: 1.5 s create latency) |
| progress watch: a driven wheeled body that achieves < 25 % of its target's movement over 1 s with > 6 m gap is followed by coordinates, frozen (single writer), at most 0.6 m per tick (no snap), never through another body (swept path), physics retried every 3 s | `LARP_COOP_SYNC_TRAJECTORY` | dead-actuator models: 791/851 -> 37 warps, p95 57 -> 17 m; ideal actuator unchanged (no stalls) |
| swept-path check for the kinematic hold (destination-only check let a frozen body slide through a car) | with `LARP_COOP_SYNC_KINEMATIC_HOLD` | `swept_clearance_blocks_a_path_through_a_car_that_the_destination_check_misses` |
| vertical: a stalled body followed with its ground loaded keeps the clearance it had on its wheels (ground probe + measured clearance, not a fixed offset); other levels (decks, ramps, bridges > 2.5 m) keep the owner's height; boats and aircraft never enter this path | `LARP_COOP_SYNC_TRAJECTORY` | `stall_follow_keeps_the_measured_wheel_clearance_and_never_jumps_levels` |

Writers audited (one per body at any time): spawn (async create / recycle / adoption), hold
(gate freeze + optional kinematic hold, swept), stall follow (frozen, swept, bounded), normal
correction (velocity, physics), warp (destination-checked teleport, the only snap). Stall follow
and kinematic hold both run only while the body is frozen; the smoother is reset when physics
resumes, so there is no double prediction.

## 4b. Ground contact: a downward pull into the road

`PopVehSmoother` (grounded wheeled branch): when the owner's origin is 0.45-0.85 m below the
body, the controller commanded a vertical speed towards it every frame (`dz * 1.6`, blended 25 %:
-0.24 m/s for a 0.6 m difference). A body already resting on its wheels cannot go lower, so a
systematic difference (other ground detail, the owner's suspension compression) keeps pressing
the wheels into the road. The binary research (`RESEARCH_NATIVE_NET_AND_ONESYNC.md`, root cause 2)
names downward `vz` on a dynamic vehicle as a wheel-penetration cause. With `LARP_COOP_SYNC_TRAJECTORY`
a grounded wheeled body is only pulled up (ramps, kerbs), never down; descents are left to gravity
and suspension. No fixed offset, no snapping, boats and aircraft untouched (other branches).
Test `grounded_wheels_are_never_pulled_down_into_the_road` (red with a no-op setter, green after).
Whether this was the penetration the user saw is not measured offline; `sync_traj ground` and the
stall line measure contact in the next run.

Velocity setter (same research, line 40): `SET_ENTITY_VELOCITY` writes the velocity of the
**active** physics collider; a body whose collider is not active ignores it, which matches bodies
that stand still between warps. The stall line now records whether a driver sits in the driver
seat, the engine-reported speed and wheel contact, to separate "collider inactive" from "occupant
AI braking" in the next run.

## 5. Bounded instrumentation for the next run

- `sync_traj birth id= origin= err0= request_stale= me=` (first 400 births): error at birth and
  how stale the async request pose was.
- `sync_traj stall id= moved_1s= want_1s= gap= me= driver= engine_speed= on_ground=` (first 400): the actuator failure itself.
- `traffic warp ... sample_age= moved_1s= want_1s=`: genuine data age and achieved vs wanted
  progress just before the warp.
- `sync_traj ground n= abs_dz_p50= abs_dz_max= mean_dz=`: vertical correction the engine applies
  when grounding a body after a hold (contact before vs after), every 25 samples.

## 6. Limits

- No in-game validation. The engine model (actuator, collision, create latency) is stated, not
  measured; offline improvements are of the controller under that model, not of physics.
- The cause of the non-moving bodies is unknown; the progress watch removes the symptom
  (stop + teleport) and records the cause for the next run, it does not explain it.
- Ground contact before/after is measured by the new line only; no penetration was measured
  offline.

## 7. Red before green, regression and candidate

Each fix was reverted in a throw-away worktree and its test run: `fresh_spawn_and_identity_adoption_use_the_current_place`,
`swept_clearance_blocks_a_path_through_a_car_that_the_destination_check_misses`,
`progress_watch_flags_a_body_that_does_not_follow`, `bounded_follow_never_teleports`,
`stall_follow_keeps_the_measured_wheel_clearance_and_never_jumps_levels` and the integration test
`stalled_actuator_is_followed_instead_of_warped` all FAILED reverted and pass with the fix.
Lesson recorded: the throw-away worktree must use its own target directory; sharing it once left
mutated test binaries that the next workspace run reused (5 failures, gone after a rebuild,
sources verified clean).

| check | result |
|---|---|
| `cargo test --workspace` (Linux) | 905 passed, 0 failed (after 9a2c89e) |
| clippy `-D warnings`, Linux and `x86_64-pc-windows-msvc`, workspace, all targets | 0 warnings |
| `test-wine.sh` (isolated prefix): Windows tests + `load_dll`, Linux <-> Wine IPC/UDP loopback, package smoke | 577 passed, 0 failed; PASS (after 9a2c89e) |
| release builds (Linux stripped as `build-all.sh`, Windows DLL) | OK, no local paths |

Candidate package (outside git): binaries of `9a2c89e` (previous `fc86194` kept beside them) with the Direct launcher, hashes, the
previous night candidate as control, the existing capture copied unchanged and verified
compatible with the current parser, one command that replays that capture with the candidate
flags (and an optional control run from the same capture), preflight passed.
