# RC7 sync plan: progress log (P0-P4)

> RC8 update: The four experimental switches described below now default to enabled. Set each to `0` to restore the RC7 control. The results below refer to the development build.

Branch `traffic-hybrid`, base RC7 `0fe2f58` (kept as reference and rollback: `git checkout 0fe2f58`,
or set every new switch below to its default). Wire 30 and IPC 28 unchanged. Local commits only.

Ground rules applied to every step:

- One variable per change: every behaviour change has its own switch and is **off by default**, so
  the RC7 behaviour is the control. Only the passive trace (P0) is on by default.
- No game process was started from this session (the host process table is not visible from
  here, so a running game could not be ruled out). Every number below is either offline (unit and
  integration tests, replay of saved logs) or comes from the two existing real runs of
  2026-12-20 (`run-control-...174533`, `run-hibrido-...175009`, build `3089c00`, same capture),
  copied read-only from the reference package.
- Nothing here is a visual or multiplayer validation.

## P0 · First wrong frame (diagnosis)

### Evidence from the existing real runs (before any change)

`qa/frame_trace_report.py` on the hybrid run log (old format, distance estimated from the capture
spot):

| measure | hybrid run |
|---|---:|
| handovers to physics / vehicles | 226 / 122 |
| handovers more than 40 m from the player spot | 217 (96 %) |
| handovers more than 120 m away | 148 |
| distance at handover p50 | 138 m |
| physics stalls (body not following, engine speed 0) | 212 |
| stalls while the hybrid had the body in physics | **209 / 212** |
| time from handover to stall p10 / p50 | 1.0 s / 5.7 s |
| stalls without a driver | 138 |

The control run (no hybrid) shows 213 stalls, distance p50 105 m.

**Finding (code + log).** The hybrid's risk check counts every vehicle in the physical pool as an
obstacle (`occupied` is filled from the whole vehicle pool, which in mirror mode is mostly other
mirrored cars). Two mirrored cars driving close together on the owner's side therefore hand each
other to physics anywhere in the city. The design note in `TRAFICO_HIBRIDO.md` says only local
bodies should count (a first version that counted remote proximity was discarded), but the DLL
never got that filter; only the offline model had it. In physics the far car's actuator does not
respond (engine speed 0 m/s), so about a second later the stall path freezes it and follows by
coordinates: the visible stop-then-rush cycle the observer reports. The first wrong frame in this
chain is the needless handover. Addressed in P3 (switch `LARP_COOP_SYNC_HYBRID_LOCAL_RISK`).

Seats, same runs: every seat placement is preceded by a stand-still order in the same tick
(`stand_still_unseated = placed + place_failed + busy`: 257 = 98 + 118 + 41 in the hybrid run;
241 in control), and placements reported as failed outnumber placed ones (118 vs 98; 143 vs 98).
Addressed in P2.

### What was built

- `crates/larp-coop-dll/src/frame_trace.rs` (pure, 10 tests): per-vehicle ring of the last 32
  steered ticks (target pose, real position, sample age, writer of the tick, hybrid reason).
  Dumps the history plus the next 12 ticks only around anomalies: **frozen** (body still for
  200 ms while the target advances at least 1 m), **jump** (one-tick move far beyond the target
  speed), **sink** (more than 0.35 m below the owner's height at the same spot for 200 ms, the
  plan's threshold), **flap** (3 writer changes within 6 s). Every writer change (coordinates vs
  physics) is measured: hop beyond the target speed and speed change across the change. Session
  summary every 15 s: vehicle-seconds and anomalies by kind (car, bike, boat), distance band
  (< 50, 50-120, > 120 m) and phase (spawn = first 5 s of a life, steady), so failures per
  observed minute and per transition can be computed.
- DLL wiring (`win/world.rs`): the trace is fed with values the steering code already has, so the
  normal path adds no native call. Dumps also ask the verified read-only on-screen query once.
  Bounded: 160 dumps, 400 transition lines, 2 dumps per cause and life. Hybrid transition lines
  now carry `why=` (player, damage, ttc, near_local, near_remote, stale, no_ground) and `me=`.
- Switch: `LARP_COOP_SYNC_FRAME_TRACE=0` turns it off (on by default; passive).
- `qa/frame_trace_report.py` (+ `qa/test_frame_trace_report.py`, 4 tests): handover chain,
  dumps, transitions, seat posture probes, session summary. Works on old logs too.

### Instrumentation does not alter the result

- The trace is a pure observer: no controller reads `VehDiag`; test
  `the_trace_is_passive_the_same_samples_give_the_same_events`.
- Normal path natives unchanged (the position was already read); the only added native is the
  read-only on-screen query, called only when a dump is emitted (at most 160 per session).
- Live A/B with `LARP_COOP_SYNC_FRAME_TRACE=0` is part of the next run (pending).

### Not done in P0 (needs the game)

- Video sync with the bot HUD start/end markers: the bot already writes phase events with its
  clock; the dump lines carry the DLL clock. Aligning both needs one live run.
- Per-axle wheel data: no verified read-only native for wheel contact per axle in the table
  (only "on all wheels"). **Blocked / unverified.**

## P1 · Wheels and suspension

### Audit (code)

- Kinematic placements wrote **position and heading only** (`place` = coordinates + heading). The
  owner's pitch and roll travel in every slot (`[pitch, roll, heading]`, radians in this build) but
  were dropped, so a frozen car on a slope, a camber or a bridge ramp stayed level: wheels inside the
  road at one end and in the air at the other. This is "incomplete orientation" in the plan's list,
  found in the transmitted pose before touching any height.
- Physics was released whenever collision was loaded anywhere under the body (no level check), so a
  car replayed on a deck could be released over the road below.
- Double writes (design reference: skip a hard pose write when another writer already wrote that
  tick, and skip micro-corrections at rest). RC7 already has one writer per tick on each path
  (hybrid returns before the physics controller; warp returns before driving; gate-hold and stall
  follow return early). Not covered: a resting frozen hybrid body is re-placed every tick even
  when nothing changed. Now measured: every position write is counted per path
  (`writes kin= rest_skip= gate_follow= stall_follow= warp= double=` in the trace summary); a
  second position write in one tick counts as `double`.

### Changes (switches, off by default)

- `LARP_COOP_SYNC_HYBRID_POSE=1`: kinematic placements write the owner's full orientation (one
  position write + one rotation write, same native and argument form the physics path already
  uses). Physics is handed over only when a ground probe from 2 m above the body finds a surface
  between 0.3 m above and 2.0 m below the body; otherwise the body keeps its existing hold. The probe
  runs only on ticks where a handover would happen. No universal height offset, no pulling bodies in
  flight to the ground, no second height correction in the same tick.
- `LARP_COOP_SYNC_HYBRID_REST=1`: a frozen body whose new placement differs from the last write by
  less than 1 cm and 0.25 degrees, and which is still where it was left, is not written again.
- Tests (`hybrid::tests`): `kinematic_pose_keeps_the_owners_pitch_and_roll`,
  `release_waits_for_a_surface_on_the_bodys_own_level`, `wants_physics_matches_the_arbiter`,
  `a_resting_frozen_body_is_not_rewritten_but_any_real_move_is`.

### Offline measure (saved capture, real sender/receiver code, modelled engine)

Rest switch: of the kinematic placements in the replay, about 60 % re-place a body that has not
moved (52 956 of 83 406 with RC7 risk; 382 118 of 638 969 with local risk). Those writes are what the
switch removes. Pitch/roll and the level check cannot be measured offline (no terrain); the trace's
`sink` cause (> 0.35 m below the owner for > 200 ms at the same spot) and the wheel-contact lines
are the live measures.

### Not done / blocked

- Per-axle contact and wheel spin of frozen bodies: no verified native in the table. Frozen bodies
  do not spin their wheels (expected; documented in the previous guide). **Blocked.**
- Same-model local vs remote comparison on flat, slope, kerb, bridge, jump: needs the game.

## P2 · T-pose and seats

### Audit (code and real runs)

- RC7 seats an occupant with a stand-still order and the seat placement **in the same tick**
  (`stand_still_unseated` = placed + failed + busy in both real runs), and judges the placement in
  that same tick (118 "failed" vs 98 placed), then repeats both every 500 ms.
- A taken seat was treated as a correct pose. The only posture evidence was the
  `LARP_COOP_SYNC_PASSENGERS` probe, never run live.
- Design references (taken as concepts only, not code; their sources were not available in this
  session): keep the server's seat confirmation apart from the ped's state; raise a barrier during
  a seat transition.

### Change (switch `LARP_COOP_SYNC_SEAT_ONCE=1`, off by default)

`crates/larp-coop-dll/src/seat.rs` (pure, 8 tests) keeps three facts apart: owner intent (vehicle
and seat in the stream), local seat state (who sits there here) and posture (the ped's own task
trees). Per wait it issues **one** native transition (non-immediate clear, then the seat placement;
both already used in this build), then a **barrier**: nothing new until the result is confirmed or
300 ms pass. Only a confirmed failure is retried (backoff 0.5 / 1 / 2 s, three tries, then 5 s rest
and a fresh cycle; the ped is never hidden). A held seat is never taken (one stand-still per wait,
never in the seating tick). An exit in progress is never interrupted. Driver change or seat swap
starts a new transition. After a confirmed seat, two posture probes (1.5 s and 3 s) read the task
trees; two probes without any vehicle task allow **one** re-seat per seat.

Tests: late spawn, held seat, bounded retries, driver change in two updates, exit in progress and
unknown seat state, four occupants with a foreign seat and a late spawn, posture classification.
Logs: `sync_seat placed|failed|resting|busy|probe|reseat` (bounded); S3 counters keep their meaning.

**Unverified:** the in-vehicle task id used for posture (`0x0ba`) is live-labelled on players and
stand-ins, not yet on ambient occupants. Kill criterion: if most confirmed seats probe as
`no_vehicle_task` in the first run, the classification is wrong; disable the re-seat before any
further test.

## P3 · Continuity and contact

### Root cause found in P0, fixed behind a switch

`LARP_COOP_SYNC_HYBRID_LOCAL_RISK=1`: risk bodies are the local player and local, non-mirrored
bodies; mirrored bodies (materialized or still being created) never count. The filter is the pure
`hybrid::risk_bodies` (test `two_replayed_cars_driving_close_together_far_away_stay_kinematic_with_local_risk`),
and the offline harness now uses the same function for both variants.

Offline, same capture, same clock (real sender/receiver/smoother; engine modelled):

| actuator model | variant | stops < 50 / 50-120 / > 120 m | handovers | physics s | overlap frames |
|---|---|---:|---:|---:|---:|
| ideal | RC7 hybrid (pool risk) | 0/0/0 | 907 | 9 000 | 594 |
| ideal | hybrid + local risk | 0/0/0 | 34 | 113 | 124 |
| no effect beyond 100 m | control (trajectory) | 0/47/848 | 0 | 0 | 3 223 |
| no effect beyond 100 m | RC7 hybrid (pool risk) | 0/44/820 | 872 | 9 039 | 1 386 |
| no effect beyond 100 m | hybrid + local risk | 0/0/291 | 34 | 113 | 120 |

With RC7's risk rule the hybrid behaves almost like the control as soon as the far actuator is
dead, which matches the real runs (212 vs 213 stalls). Warps are unchanged (boats and aircraft,
not eligible).

### Measurements added (passive)

- Writer changes: hop and speed change across each change (`sync_frame trans`), flap detection
  (3 changes in 6 s). Hysteresis was **not** changed: alternation must first show up live.
- Network cadence per distance band: sample age p50/p95 of moving targets in the summary, to read
  before widening any radius.
- Handover reason: `why=near_player|near_local_body|near_remote|ttc|damage|player|stale|no_ground`.
- Residual / duplicate local vehicles (design reference: an ambient-removal approach that admits
  leaks): read-only audit every 2 s, `sync_audit local_vehicles mirrors= local= near_mirror_lt14m=
  duplicate_lt3m= own= protected= in_mission=`. Nothing is deleted or hidden; missions untouched.
  A contact is only blamed on tracking after this audit shows no local body there.

### Kept as is (already in RC7, re-checked)

- A blocked kinematic correction holds before crossing another body (swept path check); physics
  driving stops pushing into a blocked corridor.
- Damage by the player and the player entering always hand over; police, mission and shared
  vehicles are not eligible; boats keep their own path (flotation needs separate tests).
- Owner arbitration on contact (design reference): would need a protocol change (wire 30 is frozen
  here). Not pursued in this plan.
- Crossing trajectories with the other body's velocity: only the player's velocity is known on this
  path; local bodies are treated as still. Deferred until the audit shows how many local bodies
  actually exist next to traffic in Full mode.

## P4 · Offline checks and local playtest kit

The DLL built from 76cd6cd passed the Linux package smoke test (one server, two clients),
package integrity checks, Windows tests under Wine (616 passed, 5 ignored) and the Linux/Wine
loopback and batch join. One initial Linux animation network test failed
(`real_two_client_option_b_ipc_to_wire_to_ipc_across_20_120_250ms_with_brief_overlapping_and_loss`).
It passed on the full rerun (945 passed, 8 ignored). Cause of the first failure unresolved.
The suite does not measure rendered animation.

### Saved capture replay

The sender/receiver test `saved_capture_slot_trajectories` produced slot traces for seed 7,
40 ms one way, on the same private capture. The ignored test
`reproduced_slots_rc7_pool_vs_local_risk` was run with the actual traces. The table shows the
stress model in which the actuator stops working beyond 100 m. Counts compare RC7 hybrid
with the local-risk variant. The overlap proxy counts pairs per frame whose centres get
closer than 2.2 m while the owner has them at least 3 m apart. It is not a collision count.

| Loss / jitter | Stops 50–120 m | Stops beyond 120 m | Overlap samples | Handovers | Warps |
|---|---:|---:|---:|---:|---:|
| 0% / 0 ms | 44 → 0 | 820 → 291 | 1386 → 120 | 872 → 34 | 35 → 35 |
| 1% / 0–35 ms | 37 → 0 | 774 → 293 | 1179 → 132 | 881 → 34 | 37 → 37 |
| 5% / 0–60 ms | 28 → 0 | 706 → 277 | 1430 → 198 | 864 → 34 | 38 → 38 |

There were no stops below 50 m for either variant in those rows. With an ideal actuator both
variants had zero stops in every band. This model cannot prove the engine behaves like the
stress case, or that traffic looks better in game. Keep changes opt-in. Test local risk first,
then pose, rest and seat confirmation individually. More time frozen can make stationary
wheels more noticeable.

### Next test

See GUIA.md in the private Linux kit. All 97 Python QA tests passed. The P4 runner requests the packaged DLL, records the
chosen profile and checks the actual activation messages before accepting the report. It
rejects interrupted replays, mismatched captures and missing counters. Telemetry rates use
observed car-seconds, including off-camera bodies. Profile validation was exercised with
synthetic messages for all seven modes. Dry runs exercised HUD phase and repeat handling.
The preflight and offline replay package checks passed.

**Still open**: no new game session or WAN playtest. The game mount was read-only in the
QA environment, and live playback needs a player on foot at the capture origin. The five
alternating live pairs, wheel and passenger videos, FPS and load gates, multi-peer handovers,
reconnect and hour-long soak in RC7_SYNC.md remain required for promotion. No runtime defaults
or public release were changed in P4.
