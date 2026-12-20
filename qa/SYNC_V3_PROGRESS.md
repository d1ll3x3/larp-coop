# Sync v3 progress

Base: `global-active` @ `998be64` (`v2.0.0-beta.4.5`, wire 30, IPC 28). Windows/Proton only. Every
phase keeps the RC5 path as the default; new paths are opt-in until a live run validates them.
Status words: **verified** (by a test or a reproducible command here), **observed** (in a recorded
log), **hypothesis** (not yet tested), **pending live** (needs the game or a human).

## S0 — measurement

### S0.1 Report from the recorded RC5 replay (observed)

Command (read-only, inputs passed as arguments):

```sh
python3 -I -B qa/rc5_report.py <run>/165157.jsonl <dll-log-segment>
```

The DLL segment is the run's log from its `loaded in pid` line (version `2.0.0-beta.4.5`) to the end.

- 524 sampler records, median interval 0.51 s (not one per second). Authority segments:
  owner (epoch 2, 245 samples) -> mirror (epoch 3, 235 samples, t_s 125.42–244.70) -> owner (epoch 4).
- Mirror, medians of the first vs. last 30 samples: registered vehicles 154 -> 153, live (materialized)
  74 -> 8, script-ceiling counter 79 -> 81, deferred by script headroom 0 -> 132.5, vehicle pool fill
  23.5 % -> 16 %. Peak counter 83 (t_s 218.67), whole session.
- Entering mirror: counter 4 -> 23 at the first sample, 79 within ~9 s while live mirrors reached 75.
- DLL quality lines: the headroom replacement demoted `behind 14 + far 49 + reced 12 = 75` mirrors
  between t=203.6 and 308.7 s, while `evict_q_veh` was 0 in the last five samples and the counter
  stayed 79–82. Each demotion runs `release_mirror_veh(.., cap 0)` -> destroy queue -> pump
  (`win/world.rs`, release + `destroy_checked`).
- Returning to owner (epoch 4): the counter went 81 -> 79 and stayed 79 to the end; the DLL logged
  "adopted 8 vehicles (8 script-released)": eight release *requests*, not confirmed releases.
- 38 traffic warps on 19 vehicle IDs, gap median 60.8 m (min 36.0, max 294.2).
- The wrapper ended with `game_detached_or_frozen`; its summary already says visual quality failed.

What this does and does not show:

- It shows a cascade: at zero headroom each replacement demotes a live mirror, the counter does not
  fall, the replacement cannot spawn, and the next pass demotes another (75 demotions, live 75 -> 8).
- It does **not** show what holds the counter. Three hypotheses stay open:
  1. **Entities kept alive** by our lifecycle (parked, kept in place, record mismatch, dropped pump entries,
     late asks).
  2. **Counter not decremented** by the internal destroy path even though the vehicle is gone
     (pool fill fell ~53 vehicles while the counter did not move: consistent with this, not proof;
     the pool also holds ambient vehicles the sweeper keeps removing).
  3. **Other consumers** of the same counter.
- The counter's meaning: `layout.rs` documents it as the count of vehicles of population type 7 read
  at a fixed address, with a `< 100` check at the vehicle-request site. That label came from an earlier
  read of the binary and is **not yet re-verified** here. The census below reports the type-7 and type-8
  counts next to the counter, so the label is tested live, not assumed.

### S0.2 Opt-in census and retire ledger (verified by tests; pending live)

`LARP_COOP_SYNC_S0=1` (alias `COOP_SYNC_S0`) turns on, with no gameplay change:

- `crates/larp-coop-dll/src/s0_census.rs` (pure, 11 unit tests): bounded ledger (1024 entries,
  overwrite counter) of every vehicle retire/release/destroy decision with path and outcome. Identity
  is the full script handle (both words) **and** the engine entity number. A different number means
  a recycled handle (no match); a missing number on either side is reported as `no_data`, never
  attributed.
- `win/world.rs` records, only when the flag is on: despawn / rotation / promotion / adoption /
  solo release outcomes, and every destroy-pump outcome (gone, deleting, claim duplicate, no record,
  release requested, destroy queued / pending / refused, nothing left after release). The pump's
  previously ignored `destroy_checked` result is now read for the ledger (same call, same order).
- Once per second: a pass over the vehicle pool. Every vehicle is counted by population type, and
  every type-7 vehicle goes into exactly one group: `mirror, dormant, evict_q, shared, hands_off,
  owner_pub, deleting, retired, no_data, unknown`. For `retired` the line breaks down the last ledger
  outcome and the oldest age. The line also prints the title counter and `gap = type7 - counter`.
  The cumulative chain line goes out every 5 s.

Log lines (examples of the format, not data):

```
sync_s0 census t=.. vehs=.. counter=.. type7=.. gap=.. deleting=.. pop=[p6=.. p7=.. p8=..] type7_by_owner=[..] retired_last=[..] ledger=.. overwritten=.. no_handle=..
sync_s0 chain t=.. path=[rotation=.. ..] outcome=[queued=.. destroy_queued=.. ..]
```

How the next replay decides between the hypotheses (run with the flag, 120 s recovery):

| Result | Reading |
|---|---|
| `gap` ~ 0 and type7 dominated by `retired` with outcome X | Hypothesis 1; X names the leaking step |
| `gap` large positive counter (type7 << counter), retired vehicles absent from the pool | Hypothesis 2: the counter drifts on our destroy path; check the binary before any change |
| type7 dominated by `unknown`, also present in a control run without coop | Hypothesis 3 |
| `gap` != 0 in a solo control with no mirrors | the counter does not measure type 7 |

Cost: one native call per vehicle per second (pool currently 100–430 vehicles); disable if frame time
changes.

Checks run:

```sh
CARGO_BUILD_JOBS=3 cargo test --offline --locked -p larp-coop-dll        # 397 lib tests + others pass
MSVC_SYSROOT=<msvc-sysroot> CARGO_BUILD_JOBS=3 bash -c 'source ./env-msvc.sh && cargo clippy --offline --locked --target x86_64-pc-windows-msvc -p larp-coop-dll'   # 0 warnings
```

Not run yet: `test-wine.sh` (Windows unit tests under Wine), packaging, live replay.

### S0 risks

- The census runs at the start of the world tick and reads state of the previous tick: an entity
  retired in the same tick appears as `retired` one second later, never twice.
- `no_handle` counts pool vehicles without a script handle; they are not attributed.

### S0.3 Binary check of the counter (read-only, partial)

Full disassembly of the title's `.text` (`objdump -d -M intel`) searched for RIP-relative references to
the counter address and its neighbourhood (`grep -E '14a4aca[2-6][0-9a-f]'`):

- One direct reader: the request-ceiling check (`mov eax,[counter]; add eax,ecx; cmp eax,0x65; setb al`).
- One routine that zeroes 15 consecutive dwords ending at the counter (a reset of an array of counters).
- No direct increment or decrement: the writers use base + index addressing, so the direct search
  cannot name them. A nearby routine updates a per-type counter array with `lock inc [base+type*4]`
  next to the entity flag mask `0x380000` (3 bits); that fits "count by population type" but is **not**
  proof that this address is element 7.

Conclusion: whether the counter equals the number of live type-7 vehicles, and which paths lower it,
stays **unverified**. The live census tests it directly (`gap`, and the type-7/type-8 split).

## S1 — lifecycle

### S1.1 Cascade guard (verified by tests; experimental, off by default)

Evidence it acts on (observed, independent of which hypothesis holds): at zero headroom the RC5
replacement demoted 75 live mirrors while the counter never fell, so no waiting vehicle could be admitted.

`LARP_COOP_SYNC_S1_CASCADE_GUARD=1` wraps `HeadroomDemoteGate::evaluate` (`full_pop.rs`):

- off: exactly the RC5 code path (`evaluate_inner`, unchanged).
- on: success is a **real admission** — the vehicle the demotion was for materializes (within 5 s,
  extended to 15 s while its ask is in flight; an ask that expires unmaterialized is a failure). Counter dips are not used: the counter oscillates (79–82 in RC5) for reasons
  this phase has not attributed, and a dip would re-arm the guard falsely.
  - While a demotion awaits its admission, no second demotion is stacked.
  - After a demotion that admitted nobody, the next one waits 15 s, then 30, 60, 120 s (cap). If the
    waiting vehicle is urgent (mission, police, traffic within 70 m or closing within 110 m) the cap is
    60 s, so nearby traffic is retried and never blocked for good.
  - Any real admission resets the backoff.
  - It only ever refuses demotions; it never adds or destroys anything. Logged at most every 10 s with
    admitted / unadmitted / halted counts.
- Bounded loss without admissions: about 30 demoted mirrors per hour (60 with urgent waiters), against
  ~240/h for a fixed 15 s probe and unbounded for RC5 (one per 350 ms cooldown at the ceiling).
- Tests (`full_pop::tests`): `cascade_guard_off_is_rc5_behaviour` (10/10 demotions),
  `cascade_guard_ignores_counter_oscillation_without_admission` (81/80/81 for 80 s: 3 demotions, 0
  admissions), `cascade_guard_bounds_losses_over_an_hour_without_admissions` (20–35 per simulated
  hour), `cascade_guard_urgent_waiting_probes_sooner_and_admission_resets`,
  `cascade_guard_in_flight_then_expiry_is_a_failure`.

Risks: (1) a slow spawn (> 5 s) is counted as no admission and slows replacements; (2) when the
cascade is caused by our own release path, the guard only limits the damage and the waiting
vehicles stay deferred; (3) causality is not established: RC5 numbers are aggregates (75 demotions,
counter flat) and the guard is justified by the damage pattern, not by a proven cause.

Expected effect if enabled: live mirrors stay near the level reached at the ceiling instead of decaying
to 8. Kill criterion: if a live run shows real admissions after most demotions (guard rarely halts),
the cascade has another cause; if it halts while the census shows demoted vehicles gone and `gap`
growing, the real fix belongs to the counter's release path and the guard stays only as a safety net.

**Pending live:** a replay with `LARP_COOP_SYNC_S0=1` (and a second one adding the guard) on the same
street, 120 s recovery, plus a solo control and a no-mod control.

## Single QA recipe (one game + replay bot; nothing installed)

Runs on a **copy** of the RC5 test package (the folder with `prueba-continua.sh`), never on the
installed game. One game instance, the replay bot as the other player.

```sh
# 0. From this tree: build the DLL and the Linux tools.
MSVC_SYSROOT=<msvc-sysroot> CARGO_BUILD_JOBS=3 bash -c 'source ./env-msvc.sh && cargo build --offline --locked --release --target x86_64-pc-windows-msvc -p larp-coop-dll && cargo build --offline --locked --release -p coop-client -p coop-server'

# 1. In a COPY of the package folder (call it $PKG):
#    - copy target/x86_64-pc-windows-msvc/release/larp_coop.dll into $PKG/mods/
#    - copy target/release/coop-client and coop-server into $PKG/
#    - regenerate $PKG/SHA256SUMS.txt for the replaced files
#    - in $PKG/prueba-continua.sh change "--drain-secs 25" to "--drain-secs 120"
#    The DLL still reports 2.0.0-beta.4.5; the log line "sync_s0: enabled" identifies this build.

# 2. Run A (control + measurement): same street, standing on the sidewalk, one replay.
cd "$PKG"
LARP_COOP_SYNC_S0=1 COOP_SYNC_S0=1 LARP_COOP_REPLAY_TRACE_OUT="$PKG/trace-A.jsonl" ./prueba-continua.sh
#    (press Enter when on foot; then type "fin")

# 3. Run B (S1 + S3 guards), same place, same procedure:
LARP_COOP_SYNC_S0=1 COOP_SYNC_S0=1 LARP_COOP_SYNC_S1_CASCADE_GUARD=1 COOP_SYNC_S1_CASCADE_GUARD=1 \
LARP_COOP_SYNC_S3_OCCUPANT_GUARD=1 COOP_SYNC_S3_OCCUPANT_GUARD=1 \
LARP_COOP_REPLAY_TRACE_OUT="$PKG/trace-B.jsonl" ./prueba-continua.sh

# 4. Report, per run folder ($RUN = the continuo-XXXX folder the script printed; $ID = its file prefix):
LOG=<game-dir>/logs/larp-coop.log
sed -n "$(grep -n 'loaded in pid' "$LOG" | tail -1 | cut -d: -f1),\$p" "$LOG" > "$RUN/dll.log"
python3 -I -B <tree>/qa/rc5_report.py "$RUN/$ID.jsonl" "$RUN/dll.log"      # S0 aggregates + recovery
grep -E 'sync_s0 census|sync_s0 chain|sync_s1|sync_s3' "$RUN/dll.log"       # slot attribution, guards, peds
(cd <tree> && cargo run --offline --locked -q -p coop-client -- sync-eval --trace "$PKG/trace-A.jsonl")   # S2 on the real street
```

Read the result with the S0 table (which hypothesis), the S1 kill criterion, the S3 `no_order` /
`waiting_seat` / `parent_absent` counts, and the S2 table on the real trace. Also note, by time, any
visual problem (collisions, clipping, wrong poses) to match against the log lines.

Not covered by this recipe: the solo control (game with `LARP_COOP_SYNC_S0=1`, no server/peer, 5 min in
the same place) and a no-mod control; both stay open. A human second player is still needed before
attributing replay artefacts to real sessions (the recording cannot react to obstacles).

## S2 — movement comparison (offline harness; nothing enabled in game)

### S2.1 Same-trace evaluator (verified by tests)

`crates/coop-proto/src/sync_eval.rs` (6 tests) + `coop-client sync-eval`:

- Every strategy sees the same samples, the same seeded arrivals (one-way delay + uniform jitter +
  loss, reordering allowed) and the same render frames. Error is measured against the truth **at
  render time**, so lag is error. "Accel frames" = frames whose frame-to-frame acceleration exceeds
  40 m/s^2, per vehicle-minute: a numeric proxy, **not** a measure of perceived stutter. Warps = frame
  jumps above 5 m.
- Trace parsing splits each net id into lives: a new segment when the id is absent in a frame and comes
  back (reused id), when its generation changes, or after a gap above 1 s; samples are never
  interpolated across lives. Non-finite or out-of-range times/positions and backwards times are
  rejected; a per-track frame cap guards the render loop (tests
  `reused_id_disappearance_gap_and_generation_split_segments`, `rejects_bad_times_and_values`).
- Strategies: `RC5 model` (a model of the shipped pipeline: interpolation 100 ms behind, written
  every 16 ms in whole ms, held by the game with at most 25 ms extrapolation, game work at most
  every 10 ms — a model, not the code), `A` (session-timeline interpolation every frame), `B`
  (A + bounded extrapolation + a correction offset decaying from what the old estimate shows at the
  same instant), `C` (fixed 200 ms delay).
- Trace capture for real data: `LARP_COOP_REPLAY_TRACE_OUT=<file>` makes the replay bot write the
  captured owner vehicles as a `larp-sync-trace` v1 file (positions and velocities only); test
  `replay::tests::capture_trace_round_trips_through_the_evaluator_parser`.

```sh
CARGO_BUILD_JOBS=3 cargo run --offline --locked -q -p coop-client -- sync-eval                 # synthetic set
CARGO_BUILD_JOBS=3 cargo run --offline --locked -q -p coop-client -- sync-eval --one-way-ms=125
CARGO_BUILD_JOBS=3 cargo run --offline --locked -q -p coop-client -- sync-eval --loss=0.10
CARGO_BUILD_JOBS=3 cargo run --offline --locked -q -p coop-client -- sync-eval --fps=144
CARGO_BUILD_JOBS=3 cargo run --offline --locked -q -p coop-client -- sync-eval --trace <run>/trace.jsonl
```

### S2.2 First synthetic results (model only — not validation)

Synthetic set: straight 15 m/s, circle r=30 m at 12 m/s, brake-stop-go, owner samples every 66 ms,
60 s. Error median / p95 in m, accel frames per vehicle-minute:

| link | RC5 model | A 100 ms | A 60 ms | B 20 ms tau 150 | B 60 ms tau 300 | C 200 ms |
|---|---|---|---|---|---|---|
| 60 ms one-way, 18 jitter, 2 % loss, 60 fps | 1.20/1.96, 23 | 1.20/1.96, 23 | 0.72/1.18, 568 | 0.26/0.40, 14 | 0.74/1.20, 8 | 2.40/3.92, 0 |
| 125 ms one-way | 1.20/1.97, 936 | 1.20/1.97, 937 | 0.72/1.19, 980 | 0.31/0.64, 129 | 0.80/1.20, 49 | 2.40/3.92, 7 |
| 10 % loss | 1.20/1.96, 84 | 1.20/1.96, 83 | 0.72/1.18, 556 | 0.27/0.43, 72 | 0.75/1.20, 48 | 2.40/3.92, 7 |
| 144 fps | 1.28/2.00, 8041 | 1.20/1.96, 689 | 0.72/1.18, 980 | 0.26/0.40, 491 | 0.74/1.20, 380 | 2.40/3.92, 0 |

Readings (hypotheses for the live A/B, not conclusions):

- At 60 fps the RC5 model and A-100 are the same: the 6/16 ms sampling is not what limits them;
  the 100 ms delay is (lag ~ speed x delay). At 144 fps the model's hold/pacing adds accel frames.
- Shortening the delay alone (A 60) extrapolates more often and adds accel frames; B keeps the short
  delay but hides corrections, and wins on error and accel frames in every profile here.
- C is smooth but trails by ~2.4 m: only for far, non-interactive entities.
- Limits: synthetic paths with exact velocities; no physics, collisions, suspension or engine
  steering; the accel-frame count grows with fps. A real trace (capture above) is needed before choosing.

Next for S2: run `sync-eval --trace` on a captured street trace; then a game-side prototype of the
chosen strategy behind a flag, first in observe mode (log its target next to RC5's, no commands).

## S3 — peds and occupants

### S3.1 Code reading (hypotheses, not verified live)

- `try_seat_mirror` (`win/world.rs`) issues `TaskStandStill` to an occupant every check (500 ms)
  while its seat is not confirmed, including when the seat holds another ped (it then never retries).
- An occupant whose parent vehicle does not exist here returns from `drive_mirror_ped` with no task;
  it stays where it was placed (the occupant position, i.e. on the road).
- The headroom rotation protects only vehicles with **confirmed** seated mirror peds
  (`has_seated_peds`). A vehicle whose occupants are still unseated can be demoted, leaving them in
  that no-task state. With 75 demotions in RC5 this is a candidate for the reported wrong poses;
  the RC5 logs carry no per-ped data to confirm it.

### S3.2 Opt-in occupant telemetry (verified by tests; pending live)

Under the same `LARP_COOP_SYNC_S0=1` flag, once per second (`crates/larp-coop-dll/src/s3_occupants.rs`,
3 tests):

```
sync_s3 peds t=.. states=[on_foot=.. seated=.. parent_absent=.. unseated=.. seated_stale=.. dead=.. animal=..] wait_max=..s stuck>5s=.. seat=[already=.. busy=.. not_due=.. placed=.. place_failed=..] stand_still_unseated=..
```

- `states`: every materialized mirror ped in exactly one state, from the owner's slot and our seat
  bookkeeping. `wait_max` / `stuck` follow each unseated or parent-absent occupant across snapshots.
- `seat`: cumulative outcomes of every seat attempt (no behaviour change: same calls, same order).

What the next replay should show if the hypothesis holds: `parent_absent` and `stuck` rising right
after rotation demotions (`sync_s0 chain` `rotation=`), and the wrong poses seen at those times.

### S3.3 Observation arbiter and lifecycle timing (verified by tests; pending live)

`crates/larp-coop-dll/src/s3_arbiter.rs` (4 tests), same `LARP_COOP_SYNC_S0=1` flag, no new orders:

- Every materialized mirror ped gets a life that starts when it materializes (`prime_ped_pose`) and
  ends at release (`release_mirror_ped`) or when the census no longer sees it. Orders (stand still /
  seat / locomotion) are recorded **when issued**: the first one per life is kept with its exact time
  (several orders between two 1 Hz samples never overwrite it), and a reused handle starts a new life.
  The tracker keys lives by (net id, generation). Line once per second:

```
sync_s3 life t=.. first_order_ms(med=.. p95=.. n=..) seat_ms(med=.. p95=.. n=..) no_order>2s=.. waiting_seat=.. transitions=.. agree=.. disagree=[intent/order=..]
```

- `no_order` = alive for 2 s with no order at all (the wrong-pose candidate); `waiting_seat` = an
  order was given and the seat is still pending (waiting, not a missing order). That separates the two.
- The arbiter picks one intent per ped (`dead, seat, hold_parent, move, idle, animal`) and compares it
  with the last order family. `hold_parent` (occupant whose vehicle is absent) has no matching order in
  the current code, so it always shows as a disagreement: that count is the size of the gap.

### S3.4 Occupant guard (experimental, off by default)

`LARP_COOP_SYNC_S3_OCCUPANT_GUARD=1`: the headroom rotation also treats a vehicle as occupied when any
materialized mirror ped expects to sit in it (from the owner's slot), seated or not, so it is not
demoted from under its occupants. It only removes demotion candidates.

The guard and the S3 telemetry read the owner's ped slots from the **current** snapshot through a
fresh index (`s3_occupants::index_ped_slots` / `current_slot` / `expected_parents`), never the
previous tick's map (vehicles are stepped before peds rebuild it), and they drop a slot whose generation
differs from the mirror ped's (reused id). Tests:
`current_snapshot_lookup_survives_reordering_and_checks_generation`,
`global_log_keeps_first_order_across_several_orders_and_resets_on_reuse`,
`distinguishes_no_order_from_waiting_seat`, `newer_life_under_same_key_starts_over`.

Still not implemented (needs the live evidence first): a defined state for parent-absent occupants
(hold hidden, or release on foot with a native task).

## S4 — global directory and priorities

### S4.1 Audit (code reading)

- `coop-server/src/global_pop.rs` (directory), `coop-client/src/global_cache.rs` (cache),
  `coop-proto/src/global_pop.rs` (types, LOD tiers 60 / 280 / 800 m, MTU-safe chunkers). Membership is
  global for every client; distance changes only cadence and payload. Removals are reliable and
  generation-fenced; catch-up is paged and byte-budgeted; missing pages and full resyncs go through
  `PopGlobalSyncReq`.
- Existing coverage: process-level e2e tests (`coop-client/tests/global_active_network.rs`: four
  clients, 1,640 entities, reconnect; 10 % loss over 60 ms WAN) and unit tests on both sides.
  Missing: a fast, deterministic test that couples the directory and the cache directly through loss,
  reconnection with changes while away, id reuse, and saturation priorities.

### S4.2 In-process end-to-end tests (verified)

`crates/coop-client/tests/global_s4_inproc.rs`: directory -> seeded lossy link -> cache, with the
cache's sync requests going back on a reliable lane. Results from
`cargo test --offline --locked -p coop-client --test global_s4_inproc -- --nocapture`:

| test | result |
|---|---|
| loss 10 % (20 seeds) and 30 % (5 seeds), 400 peds + 500 vehicles | full id+generation parity in every seed; worst 1,584 ms (10 %), 1,980 ms (30 %) |
| reconnection with 20 removals, an id reused with a new generation and 40 births while away | parity 0.2 s after reconnect; reused id carries generation 2; removed stays removed |
| live removal + immediate reuse; the old-generation despawn is **held** and delivered after the new life (intermediate assertion: new life present, despawn still pending) | the late `(7, gen 1)` despawn does not delete `(7, gen 2)` |
| owner reassignment of 60 vehicles + 30 peds without generation change, 10 % loss; parity checks `(generation, owner_id)` | before the fix 10.1 s; after 66 ms |
| saturation: 1,500 vehicles to 3 km (ids anti-correlated with distance) + 800 peds, 5 % loss | parity 1.9 s; catch-up serves the nearest first (0 ms) and the farthest last (1.5 s); after moves: 0–200 m updated in 66 ms, 1 km in 3.7 s, 2.8 km in 4.6 s (no tier starves) |
| identity re-send cost: 100-vehicle handover vs a quiet window, 3 s each | 12.8 KB vs 1.2 KB (bounded: test limit quiet + 14 KB) |

### S4.3 Owner change fix (verified by tests; wire unchanged)

Diagnosis (code + measurement). The delta path does include `owner_id` in `changed`, but an owner or
generation change of a known id is first marked in `upsert_*` as an identity change and sent **once**
as a live-birth page to every recipient (the new owner included). Recording it as sent also updates
the per-recipient `SentState`, so:

- if that single page is lost, the delta path no longer sees a change, totals do not change (no sync
  request), and the observer only recovers at the tier keepalive (measured 20,064 ms);
- the recipient that acquires the entity never recovers: deltas for entities it owns are filtered
  out (`owner_id == recipient_id`), so it kept the old owner indefinitely (no convergence in 30 s).

Neither the budget nor the delta loss was the cause; the single unreliable identity page was.

Fix (`coop-server/src/global_pop.rs`), same messages, no wire change:

1. Quick repeats: an identity change of a known id is re-sent as a live-birth page
   `IDENTITY_REPEATS = 2` more times, `IDENTITY_REPEAT_MS = 400` ms apart. A repeat counts only when
   its page is queued anew: while the previous send of the same id is still pending (budget or page
   cap), the repeat waits instead of merging into the pending one.
2. Spaced owner refresh: the recipient that **becomes the owner** gets identity pages at +2, +7, +17,
   +37 and +77 s (`OWNER_REFRESH_STEPS_MS`), stopped as soon as ownership moves away. This is its only
   repair path (pose deltas never go to the owner) and it also repairs a late, reordered old page
   (births carry no order on the wire).
3. Both are paid from the steady byte budget within the existing birth-page cap per tick, stop when
   the entity disappears, are cleared by a full snapshot, and are capped at 4,096 pending per
   recipient. Protections kept: generation-fenced despawns, the owner filter on pose deltas, page caps
   and byte buckets.

Convergence of 50 handed-over vehicles over 30 seeds (test
`owner_edge_reaches_observer_and_new_owner_quickly_with_and_without_loss`):

| case | before | after |
|---|---|---|
| observer, no loss | 33 ms | 33 ms |
| new owner, no loss | 33 ms | 33 ms |
| observer, 10 % loss (worst seed) | 20,064 ms | 429 ms |
| new owner, 10 % loss (worst seed) | no convergence in 30 s | 429 ms |

More cases (`new_owner_recovers_after_a_blackout_longer_than_the_quick_repeats`,
`saturated_budget_does_not_merge_or_lose_identity_repeats`,
`late_old_identity_page_is_repaired_by_the_owner_refresh`):

| case | result |
|---|---|
| 1.5 s total blackout right after the handover (first page and both quick repeats lost), then 10 % loss, 20 seeds | new owner: 2.0 s in 19 seeds, 7.0 s in one (first refresh also lost); observer 3.4–8.4 s |
| 1,200 simultaneous handovers to one recipient, 10 % loss (budget and page cap saturated) | all 1,200 converge in 1.8 s |
| old identity page (previous owner) delivered after the new one | the cache regresses (no order on the wire), repaired 0.4 s later |
| quiet vs 100-vehicle handover, 3 s each | 1.2 KB vs 12.8 KB |

Residual risk: after the last spaced refresh (+77 s) a new owner whose every identity page was lost
stays stale; probability with 10 % independent loss is about 1e-7 per entity. Not modelled here:
reordering on the reliable lane and contention with the other channels on a real WAN; game-side
materialization (S1/S3).

## Integrated verification (commit `3e16cc3`)

```sh
CARGO_BUILD_JOBS=3 cargo test --offline --locked --workspace                                  # 841 passed, 0 failed
MSVC_SYSROOT=<msvc-sysroot> CARGO_BUILD_JOBS=3 bash -c 'source ./env-msvc.sh && cargo clippy --offline --locked --workspace --all-targets'                            # 0 warnings
MSVC_SYSROOT=<msvc-sysroot> CARGO_BUILD_JOBS=3 bash -c 'source ./env-msvc.sh && cargo clippy --offline --locked --target x86_64-pc-windows-msvc --workspace'        # 0 warnings
MSVC_SYSROOT=<msvc-sysroot> CARGO_BUILD_JOBS=3 bash -c 'source ./env-msvc.sh && cargo build --offline --locked --release --target x86_64-pc-windows-msvc -p larp-coop-dll'   # ok
CARGO_BUILD_JOBS=3 cargo build --offline --locked --release -p coop-client -p coop-server     # ok
# Windows unit tests under Wine, isolated prefix target/wineprefix (first part of test-wine.sh):
#   cargo test --target x86_64-pc-windows-msvc -p coop-proto -p coop-ipc -p larp-coop-dll     # 543 passed, 0 failed
```

Not run: the network/packaging part of `test-wine.sh`, `package-all.sh`, the privacy audit of a
package, and any live game run. Every new game path is off by default; validated items stay
"pending live" until the single QA recipe above is run.

## Handoff to the supervisor (blockers and decisions)

Done offline (S0–S4), committed locally on `global-active` (`6cd0c96..` this commit), no push, nothing
installed, no game run. Everything that changes game behaviour is opt-in and off by default.

The S0 RC5 report is final for the recorded data: `qa/rc5_report.py` reproduces the aggregates
from the real logs (524 samples; medians 154->153 registered, 74->8 live, counter 79->81, deferred
by headroom 0->132.5; 75 demotions; 38 warps on 19 ids). Its open question (what holds the counter)
cannot be closed from the existing logs: they carry no per-vehicle attribution.

Blockers (need a person and the game):

1. Run the single QA recipe (runs A and B) and the solo control; send `dll.log`, the sampler
   `.jsonl`, `trace-A.jsonl` / `trace-B.jsonl` and the time of any visual problem.
2. Second human player for one short session before attributing replay artefacts to real play.

Decisions waiting on that evidence:

- S0: which hypothesis (our lifecycle, counter not lowered by destroy, other consumers) -> one S1 fix.
- S1/S3: keep the cascade and occupant guards as safety nets, enable them by default, or drop them.
- S2: choose A or B per entity class from the real-trace table, then an observe-mode game prototype.
- S3: defined state for parent-absent occupants (hold hidden vs release on foot with a native task).
- S4: the identity re-send fix is in the default path (server side, wire unchanged); confirm it is
  wanted before any release.

## Next

- S2: real-trace run, then an observe-mode game prototype.
