# RC7 sync plan: progress log (P0-P4)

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
