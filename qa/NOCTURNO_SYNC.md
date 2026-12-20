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
   these bursts (combined id 1329 at 131.179, control id 1773 at 131.627).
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
