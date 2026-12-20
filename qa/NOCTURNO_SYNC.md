# Night sync work: what really causes the vehicle jumps

Branch `global-active`, base `cdeb4e7`. Wire 30 and IPC 28 unchanged. Nothing here was validated
in game: every in-game claim below comes from the two captures, every other number comes from
offline code runs and is labelled as such.

Inputs (kept untouched, analysed from a scratch copy, SHA-256 recorded before analysis):

| capture | mode | flags | trace frames | span |
|---|---|---|---:|---:|
| `run-combined-20261220-052146` | combined | all Pulido DLL flags + B' + S6 observe | 361 | 29 962 ms |
| `run-control-20261220-052536` | control | none | 378 | 29 972 ms |

Both runs used capture 30 s, playback 60 s, drain 30 s, build `f4809ae`. They are **not** a paired
A/B: different traffic (360 vs 480 tracks), different seconds of the day, and the control wrapper
aborted while draining. The 40 vs 57 warp totals therefore prove nothing about the flags.

## Block 1: the bot replayed its 30 s trace twice and teleported every car at the seam

### Evidence

1. `replay.rs` selected the playback frame with `elapsed_ms % trace_span_ms`. With 30 s captured
   and 60 s played, at playback second ~30 every identity jumped from its last captured position
   back to its first one, keeping the same `(net_id, entity_gen)`.
2. Trace audit (`trace_audit.py`, scratch tool, both traces):
   - no zero positions, no non-finite values, no generation change, no absence > 300 ms inside a
     track, no intra-track step with a velocity-prediction error > 8 m (control: two at t=0 only,
     29.7 m and 14.1 m, the first sample pair of two tracks);
   - identities present in both the first and the last frame: 133 (combined) and 143 (control);
     of them, 71 and 87 are more than 40 m apart between the two ends, up to 3 294 m and 3 315 m.
     This reproduces the 71/133 and 87/143 reported by the supervisor. Those distances are
     30 s of real driving, not corrupt samples; they become teleports only when the trace wraps.
3. The server keeps the canonical id when the same `(owner, local id, generation)` reappears
   (`server.rs`, `handle_pop_veh_batch_pkt`: `update_entity` on the existing key; only a model or
   generation change triggers `identity_resets`). So the wrap reaches the mirror as a genuine
   teleport of a known vehicle.
4. First divergence point: the guest bridge observer (`sync_s6 observe`, combined run, bridge
   clock) counts `cuts jump=0` until t=130.1 and `jump=32` at t=140.1, then constant. The jump is
   already in the stream the bridge receives, before IPC and before the DLL.
5. DLL: both captures show one dense burst of 10 warps inside one second (combined 131.06-131.39,
   control 131.46-131.85, DLL clock). Clock alignment without equating zeros: the mirror phase
   starts at DLL 100.13 / 100.54 (first `full_pop (mirror)` line), the burst follows 30.9 s later,
   i.e. trace span 29.96 s + the 800 ms sustained-warp rule + delivery. Both 235 m warps belong to
   these bursts in time (combined id 1329 at 131.179, control id 1773 at 131.627). Timing alone is
   not attribution; see the audit addendum at the end for the kinematic test that does or does not
   exclude the other cause for each of them.
6. Per-identity attribution of the 235 m warps is **not** possible from these logs: the DLL logs
   canonical ids, the trace has the owner's local ids, and nothing recorded the mapping. Gap and
   speed matching gives several equally plausible trace candidates, so no single vehicle is named.

### Fix (commit of this block)

- `select_play_frame`: newest frame not after the playback time (never a future frame); after
  the last frame plus one frame period the playback **ends** instead of wrapping. This is the
  default for quick and long runs alike.
- Looping is opt-in (`LARP_COOP_REPLAY_LOOP=1`) and every new pass publishes a new non-zero
  generation (`pass_generation`), so a loop is an explicit despawn and birth, never a silent
  teleport of the same identity.
- The result JSON reports `trace_span_ms`, `loop_trace`, `loop_passes`, `trace_end_ms`,
  `seam_common_ids`, `seam_jumps_gt40m` and `seam_max_m` (what a wrap would have injected).
- The capture trace now carries the capturing player's position (`"me":[x,y,z]`, placed before
  `v`, so the v1 parser and older tools still read it).
- Faithful bounded capture for the next run:
  - server `LARP_COOP_QA_ID_MAP=1`: up to 4 096 `pop_map veh owner= local= gen= canon=` lines,
    so a life can be followed capture -> server -> mirror;
  - DLL `traffic warp` line now carries `cause=` (`stream_jump` / `hold` / `blocked` / `lag`),
    `stream_jump`, the last collision hold and blocked-corridor durations, the slot age, the
    distance to the local player and running totals per cause. Diagnosis only, no behaviour change.

Tests (red before: the old formula published frame 1 at 30 100 ms; green after):
`playback_ends_at_the_trace_end_instead_of_wrapping`, `playback_never_publishes_a_future_frame`,
`explicit_loop_publishes_a_new_generation_each_pass`, `trace_seam_counts_what_a_wrap_would_teleport`,
`capture_trace_carries_the_capturing_player_position`,
`warp_after_a_stream_teleport_is_attributed_to_the_stream`,
`warp_after_a_collision_hold_or_a_blocked_corridor_is_attributed_to_it`.

### What the seam does not explain

The bursts account for 10 of 40 (combined) and 10 of 57 (control) warps. The remaining 30 and 47
happen during the first and second passes without any stream jump. Block 3 deals with them.

## Block 2: census and ped diagnostics that measured the wrong thing

### Script population type

- Combined capture: 166/166 `sync_s0 census` samples have `counter == p8` (the two empty samples
  have counter 0 and no vehicles) and `type7 = 0` in all of them. Control (census off): no lines.
- The census hard-coded `SCRIPT_POP_TYPE = 7` (the convention of another title) and dropped any
  type above 8. In this build the vehicles counted by the script ceiling report type 8, so the
  owner split (`type7_by_owner`) stayed empty for the whole run: S0 attributed nothing.
- Fix: `ScriptPopLearner` learns the type from the vehicles we ourselves marked as mission
  entities (our live mirrors). It needs 20 observations and 95 % agreement; until then the census
  keeps 7 and prints `script_pop=7(default)`. When learned it prints
  `script_pop=8(learned n=.. share=..%) script=.. gap=..` and the split becomes
  `script_by_owner=[..]`. Types up to 15 are kept. Nothing is equated by decree: if the counter
  and the learned type disagree the gap stays visible.
- Test: `script_type_is_learned_from_own_mirrors_not_assumed` (the old assumption on the same
  vehicles attributes 0 of 3; the learned one attributes 3 of 3 with gap 0; mixed evidence is
  not trusted).

### Release cost per life (combined capture, last `sync_s5 life` line)

117 births, 64 releases confirmed by absence from the pool, 67 still pending with the oldest at
29.5 s when the run ended. `latency_max=0.0s` on the last line is the per-window value after the
mirror phase, not the run maximum. One orphaned ask, one expired, one reaped. The real release
latency per life needs the window lines during the mirror phase; the new run will show it with
the learned script type.

### "Restarts" of ped tasks

- Combined capture: `restarts/ped-min=688.5`. The DLL noted `Order::Locomotion` on **every frame**
  of every on-foot mirror ped (`world.rs`, after the seat check), and any same-family order within
  1 s counted as a restart. The native `TaskGoStraightToCoord` is only issued when the ped
  smoother asks for a retask (about every 500 ms by design).
- Fix: the order is noted where the native is really issued (both `TaskGoStraightToCoord` sites);
  locomotion refreshes are counted as orders but never as restarts of a one-shot order.
  StandStill and Seat keep the restart rule. Test: `locomotion_refresh_is_not_a_restart`.
- Order and pose are different facts: these counters say which order was sent, not whether the
  ped showed a T pose. Nothing here measures poses.

### Pedestrian 95 % coverage 16.29 s (combined) vs 10.68 s (control)

Not attributable to a flag: the runs are not paired (different traffic and second of the day).
What differs and is visible: the occupant guard defers passengers whose parent vehicle is not
materialized (`defer_parent` median 2 -> 4.5 combined vs 0 -> 1 control), and the hold keeps such
passengers hidden, so they reach the live count later. A paired run from the same saved capture
(block 1 now allows it without the seam) is needed before calling it a regression or a cost.

## Block 3: the warps outside the seam come from the collision hold, not from the stream

### First divergence per life, step by step

| step | what the captures show | diverges? |
|---|---|---|
| capture (bot trace) | no zeros, no non-finite values, no generation change, no gap > 300 ms, no velocity-inconsistent step (two at t=0 in control) | no |
| server | same `(owner, local id, gen)` keeps its canonical id; passes the seam jump through unchanged | only at the seam |
| bridge (`sync_s6 observe`) | `cuts jump=0` for the whole first pass, `jump=32` exactly at the seam, 0 new jumps afterwards | only at the seam |
| IPC -> DLL | `full_pop (mirror-qual)`: 68 of 86 (combined, t=115) and 83 of 105 (control) materialized mirrors are more than 100 m from the player; `mat_age` average 2.3-7.6 s | - |
| DLL controller | `health`: `col_hold=195 (timeouts 213)` combined, `col_hold=639 (timeouts 160)` control within ~45 s of mirror phase | **yes** |
| physics | a held body is frozen; it does not move while the owner keeps driving | consequence |

The repeated warps of single ids every ~5 s with 55-65 m gaps at 9-13 m/s (combined 1318 at
107.7/113.9/120.1; control 1895 at 117.8/122.2/127.2 and 146.3/151.7/156.3) are what a body
frozen for 4.5-5 s behind a car at ~12 m/s produces: the sustained 800 ms error above
`34 m + 0.9 * speed` fires as soon as the hold ends, and if the new place has no ground either
the body is frozen again (`world.rs` warp branch re-arms `CollisionGate::traffic_spawn`).

### Why the hold leaves the car behind

- `RESEARCH_NATIVE_NET_AND_ONESYNC.md` (lines 43-55): this build only guarantees high-detail
  static collision around the local player (about 60-80 m); for a remote vehicle without ground
  it prescribes *freeze + `REQUEST_COLLISION_AT_COORD` + `SET_ENTITY_COORDS_NO_OFFSET(want.pos)`*,
  i.e. "freeze and interpolate position until the tile loads".
- `vehicle.rs` still documents `CollisionMode::RuntimeHold` as "frozen and glided by coordinates"
  and keeps `glide_pos`, which the shared-vehicle path (`win/vehicles.rs`) uses.
- RC5 commit `36dfc7e` (2026-12-18) removed the glide from the mirrored-traffic hold:
  `- put(vid, vehicle::glide_pos(here, slot.pos));` replaced by "Keep the body at the requested
  collision location until the road is ready". No document records why. Since then a held
  mirror stands still while its owner drives on, and `RequestCollisionAtCoord` has one global
  slot (150 ms slices, `CollisionRequestScheduler`), so with dozens of distant mirrors each one
  waits seconds for its turn.

### Precedents (what they really do, not what they claim)

| project (revision) | remote traffic | ground not loaded |
|---|---|---|
| ref-rdr2-coop `7d9f619`, `src/Mod/MirrorWorld.cs` (`UpdateVehicle`, `Glide`) | copies of the owner's vehicles near players (ClearRadius 200 m), glide by velocity, snap at 15 m or after 1 s more than 5 m off | not solved: the source notes "a copy where our ground hasn't loaded fell and snapped every frame (122 in 10 s)" and only rate-limits snaps to one per second |
| ref-gta6-coop `207e8f7`, `crates/victory-online-game/src/world.rs` | none: module doc says each player's own traffic is not carried over; only player stand-ins and their vehicles | n/a |
| ref-sixm `325e2f6`, `crates/larp-net/src/proto.rs` | ambient traffic is switched off on every client | n/a |
| NextGenM | not available locally; not assessed | - |

None of them synchronizes mass traffic at this scale, so none is evidence that a different
controller works for it. The only engine-specific guidance is this project's own binary research.

### Options compared

1. **Keep the current path** (hold in place, warp later): reproduces the warp pattern; fails.
2. **Correct the time origin** (the stream): needed for the seam (block 1) but the stream is
   clean outside it, so it cannot remove the hold warps.
3. **Replace the controller for held bodies**: while frozen for collision the body has no
   physics, so a kinematic follow is the single writer; when the ground loads the existing
   physics controller takes over from a body that is already where the owner is. Near vehicles
   (ground loaded) keep the current physics controller: they are not where the failure is.

Decision: option 3, opt-in `LARP_COOP_SYNC_KINEMATIC_HOLD=1` until an in-game run confirms it.
It is a restoration of the prescribed design with two guards the removed code lacked:
extrapolation capped at 250 ms (no invented future) and the traffic clearance check before every
placement (never into another body; oriented footprints when that flag is on). It does not
freeze anything that was not already frozen, does not touch collisions, seats, damage or water
(boats afloat are excluded), and a real upstream teleport still warps (glide snaps beyond 15 m).

### Offline comparison (controller code real, engine modelled)

`crates/larp-coop-dll/tests/night_controller.rs`: real `PopVehSmoother`, `CollisionGate::step_traffic`,
`CollisionRequestScheduler` and `KinematicHold`; modelled engine: collision within a radius of the
mirror player or in a 64 m cell after focused request time, first-order velocity lag, 80 ms
delivery, no loss, no other bodies. The old traces have no player position, so it is estimated
as the median of the first frame. Same traces, same model, same lives for both variants. These
are not in-game numbers.

Command: `LARP_COOP_NIGHT_TRACES=<combined trace>:<control trace> cargo test --release -p larp-coop-dll --test night_controller -- --include-ignored --nocapture`

### trace-052255.jsonl: 357 tracks, mirror player estimated (median of the first frame)
model: collision radius 80 m, requested tile loads after 1000 ms of focus, tau 0.25 s, delay 80 ms
| variant | warps | warps/veh-min | err p50 (m) | err p95 (m) | err max (m) | err p95 <50 m (m) | owner moving, body held | <50 m within 3 m | max step (m) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| control (RC5 hold) | 36 | 0.35 | 9.27 | 596.87 | 3292.8 | 2.97 | 92.7 % | 95.0 % | 0.5 |
| kinematic hold | 0 | 0.00 | 0.14 | 2.51 | 9.7 | 2.12 | 86.3 % | 97.1 % | 3.7 |
model: collision radius 60 m, requested tile loads after 2000 ms of focus, tau 0.25 s, delay 80 ms
| variant | warps | warps/veh-min | err p50 (m) | err p95 (m) | err max (m) | err p95 <50 m (m) | owner moving, body held | <50 m within 3 m | max step (m) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| control (RC5 hold) | 18 | 0.18 | 22.10 | 596.87 | 3292.8 | 116.05 | 98.3 % | 88.1 % | 0.4 |
| kinematic hold | 0 | 0.00 | 0.13 | 2.16 | 9.7 | 2.97 | 93.0 % | 95.1 % | 3.7 |
model: collision radius 120 m, requested tile loads after 500 ms of focus, tau 0.25 s, delay 80 ms
| variant | warps | warps/veh-min | err p50 (m) | err p95 (m) | err max (m) | err p95 <50 m (m) | owner moving, body held | <50 m within 3 m | max step (m) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| control (RC5 hold) | 51 | 0.50 | 0.96 | 594.27 | 3292.8 | 2.04 | 67.8 % | 97.4 % | 0.7 |
| kinematic hold | 0 | 0.00 | 0.19 | 3.17 | 15.7 | 2.17 | 63.9 % | 97.6 % | 3.7 |
### trace-052645.jsonl: 464 tracks, mirror player estimated (median of the first frame)
model: collision radius 80 m, requested tile loads after 1000 ms of focus, tau 0.25 s, delay 80 ms
| variant | warps | warps/veh-min | err p50 (m) | err p95 (m) | err max (m) | err p95 <50 m (m) | owner moving, body held | <50 m within 3 m | max step (m) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| control (RC5 hold) | 40 | 0.38 | 5.43 | 361.27 | 3315.1 | 3.00 | 89.0 % | 95.0 % | 0.5 |
| kinematic hold | 0 | 0.00 | 0.13 | 2.58 | 19.6 | 2.62 | 81.5 % | 97.0 % | 23.5 |
model: collision radius 60 m, requested tile loads after 2000 ms of focus, tau 0.25 s, delay 80 ms
| variant | warps | warps/veh-min | err p50 (m) | err p95 (m) | err max (m) | err p95 <50 m (m) | owner moving, body held | <50 m within 3 m | max step (m) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| control (RC5 hold) | 23 | 0.22 | 17.90 | 361.27 | 3315.1 | 159.69 | 97.2 % | 85.6 % | 0.5 |
| kinematic hold | 0 | 0.00 | 0.08 | 1.80 | 19.6 | 2.68 | 91.8 % | 96.5 % | 23.5 |
model: collision radius 120 m, requested tile loads after 500 ms of focus, tau 0.25 s, delay 80 ms
| variant | warps | warps/veh-min | err p50 (m) | err p95 (m) | err max (m) | err p95 <50 m (m) | owner moving, body held | <50 m within 3 m | max step (m) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| control (RC5 hold) | 49 | 0.47 | 0.91 | 361.27 | 3315.1 | 2.58 | 57.7 % | 97.0 % | 0.8 |
| kinematic hold | 0 | 0.00 | 0.18 | 3.19 | 19.6 | 2.58 | 54.4 % | 97.1 % | 23.5 |

Reading:
- the control variant reproduces the order of magnitude of the real non-seam warps (36 and 40
  under the 80 m model vs 30 and 47 in the captures) without any stream jump, which supports the
  hold as the cause; the kinematic hold has 0 warps under all three models;
- control error p95 of hundreds of metres comes from fast vehicles held for most of their life
  (the 3 km travellers); the kinematic hold keeps p95 at 1.8-3.2 m;
- "owner moving, body held" stays high with the kinematic hold (54-93 %): those bodies are
  frozen by design while their ground is absent, they just follow; wheels do not turn there;
- max step 23.5 m in the control trace is the upstream discontinuity at t=0 of track 1548 (the
  trace audit found it): it is a real jump and it is still shown as one;
- synthetic always-on tests: `kinematic_hold_removes_the_hold_then_warp_cycle_of_a_distant_car`
  (control 2 warps, p95 51.7 m, and a car frozen for its whole life when the tile never loads;
  kinematic 0 warps, p95 5.45 m from the restart at zero speed when the hold ends) and
  `kinematic_hold_still_snaps_on_a_real_teleport`.

Not demonstrated: that `SET_ENTITY_COORDS_NO_OFFSET` on a frozen mirrored vehicle every frame is
free of visual or streaming side effects in this build for dozens of vehicles (the shared-vehicle
path has used it during holds since alpha 7, which is evidence for one vehicle, not for traffic);
the real collision radius and load time; the per-vehicle cause split, which the new `traffic warp`
line (`cause=`) measures in the next run.

## Block 4: paired runs from one saved capture

The two captures could not be compared because each run captured different live traffic.
The bot can now save the whole capture and play it again later:

- `LARP_COOP_REPLAY_SAVE=<file>`: after a live capture, writes every published slot field
  (`larp-replay-capture v1`: frames with offset, epoch, cell, capturing-player position; each
  vehicle and ped slot field by field). Nothing derived, nothing added.
- `LARP_COOP_REPLAY_LOAD=<file>`: skips the live capture (the bot still stands beside the host for
  3 s to attach) and plays the saved frames. The same fail-closed gate runs, including the cell
  and the 15 m anchor-drift check against the live host, so a saved case only plays where it was
  captured. The capture-age limit keeps applying to `force_stale_ms` only; a file replay is old
  by design and the result JSON says `capture_from_file:true`.
- Parsing refuses truncated frames, extra or malformed fields, non-finite values, wrong headers
  and offsets going backwards: a case is replayed exactly or not at all.

Tests: `saved_capture_round_trips_every_published_field`,
`saved_capture_rejects_truncated_or_invented_records`.

With block 1 (no seam) a control run and a candidate run from the same file share traffic,
identities and timing, so warps per vehicle-minute, coverage and ped convergence become
comparable. The two existing captures cannot be replayed this way: their traces keep only id,
generation, position and velocity, and models, looks, seats and peds are not invented.

## Block 5: regression and local candidate

Regression on `4c5c67c` (binaries in the candidate):

| check | result |
|---|---|
| `cargo test --offline --locked --workspace` (Linux) | 897 passed, 0 failed (882 before the night) |
| `cargo clippy --workspace --all-targets -D warnings`, Linux and `x86_64-pc-windows-msvc` | 0 warnings, 0 errors |
| `test-wine.sh` (isolated prefix `target/wineprefix`): Windows unit tests + `load_dll`, IPC/UDP loopback Linux <-> Wine, package `.bat` smoke | 570 passed, 0 failed; loopback PASS; smoke PASS |
| release builds (Linux binaries stripped as in `build-all.sh`, Windows DLL) | OK, no local path strings |

Candidate package (outside git): new folder with the four binaries (launcher Direct included),
hashes, build commit, the previous Pulido control binaries untouched in a subfolder, one test
command (candidate: one game instance + host bot, no loop, capture saved, automatic report) and
an optional paired control command from the saved capture. Preflight `--check` passed. No game
was opened, nothing was installed or pushed.

## Summary

- **What caused the jumps.** Two independent causes:
  - *Test artifact:* the bot wrapped its 30 s trace, which teleported every car at the seam
    (bursts of 10 of 40 and 10 of 57 warps; stream-level proof: the bridge counted 32 jump cuts
    only at the seam). Of the two 235 m warps, the combined one is attributed to the seam by
    exclusion (a hold cannot produce it, see addendum); the control one is not attributed.
  - *Real controller failure:* a mirrored car frozen while its ground collision streams in stays
    where it is while the owner keeps driving, then warps. RC5 commit `36dfc7e` removed the
    coordinate glide that the binary research prescribed. This accounts for the rest: the stream
    is clean outside the seam, the repeated ~5 s / 55-65 m pattern matches, and the offline
    controller model reproduces the order of magnitude.
- **Architecture decision.** Keep the physics controller where the ground is loaded. For held
  bodies, replace "wait in place" with a kinematic follow (single writer, extrapolation capped at
  250 ms, clearance checked). It is opt-in until an in-game run confirms it.
- **Also fixed.**
  - The census assumed script type 7; this build uses 8, now learned from our own mirrors.
  - The ped "restarts" metric counted frames, not orders.
  - Runs can now be paired from one saved capture.
  - The next run records the id map and a cause for every warp.
- **Not demonstrated.**
  - Anything in game.
  - The real collision radius and load time.
  - Side effects of per-frame placement for dozens of frozen vehicles.
  - The control run's drain abort (`game_detached_or_frozen`: game heartbeat stalled > 4.5 s
    while the host re-adopted 74 vehicles; no FPS data to attribute it).
  - The ped 95 % difference (runs not paired).

## Resume point

Next evidence comes from the candidate run (`cause=` split, learned `script_pop`, `pop_map`) and,
ideally, the paired control from the same capture. If the kinematic hold wins in game, make it the
default in the DLL and drop the flag; if it shows visual side effects, measure them with the same
capture before touching anything else.

## Audit addendum (answers to the review of this night)

### Red before green, shown

Each fix was reverted in a throw-away worktree (`git worktree add --detach`, removed afterwards)
and its test run against the reverted code:

| reverted fix | test | reverted | with fix |
|---|---|---|---|
| playback ends at trace end (back to `elapsed % span`) | `playback_ends_at_the_trace_end_instead_of_wrapping` | FAILED | ok |
| learned script type (back to fixed 7) | `script_type_is_learned_from_own_mirrors_not_assumed` | FAILED | ok |
| locomotion is not a restart (back to old rule) | `locomotion_refresh_is_not_a_restart` | FAILED | ok |
| kinematic follow (back to "stay in place") | `kinematic_hold_follows_the_owner_without_inventing_a_future` | FAILED | ok |
| same, integration | `kinematic_hold_removes_the_hold_then_warp_cycle_of_a_distant_car` | FAILED | ok |

The warp-cause, seam-metric, id-map and saved-capture tests cover new diagnostics, which did
not exist before (their "red" is absence).

### The 235 m warps without timing arguments

A hold produces a gap no larger than how far the owner drove since the body was last put on its
target. Kinematic bound from the trace itself (`hold_bound.py`, any trace time allowed, end speed
within 1.5 m/s of the logged slot speed):

- combined id 1329: its previous warp (115.584) placed it on its target 15.6 s before the 235 m
  warp. The largest owner displacement in 15.6 s ending at ~3.3 m/s is 214.6 m (< 225 m):
  **a hold is excluded**. The only other mechanism that can produce a gap is a jump of the input
  stream, which the bridge saw only at the seam.
- control id 1773: no previous warp; within the 31 s since the mirror phase began, owner tracks
  reach 252.6 m ending at ~4 m/s, so a hold is **not excluded**. This warp stays unattributed.

Per-identity proof needs the canonical-id map, which the next run records (`pop_map`).

### Release latency per life (combined capture, `sync_s5 life` windows during the mirror phase)

Confirmed releases grow from 3 (105.2) to 60 (161.2); the per-window maximum latency from release
request to absence from the pool is between 0.0 and 1.0 s in every window of the mirror phase;
`release_pending` stays 0-1 except 15 (age max 0.5 s) at 130.7, right at the seam, and 71
(age 1.0 s) at 161.2, which is the handover when the host re-adopts the mirrors. So releases we
request are confirmed within about a second; the script counter staying near 80 is not a release
latency problem in this capture. The control run had the census off, so it has no such lines.

### Process note

While checking that the package launcher is the Direct build, `coop-launcher --help` started the
launcher window (it does not take `--help`). It was a process started by this session in the new
package folder; it was stopped within two minutes through its own task id. No game, server,
router, save or other process was touched, and nothing was installed.
