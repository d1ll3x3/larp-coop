# Beta 5 progress (S5–S11)

Base `e49a32d` on `global-active`; RC6 = `2.0.0-beta.4.6`, wire 30 / IPC 28 unchanged. Windows/Proton
only. Status words: **verified** (test or command here), **observed** (recorded log), **model**
(offline simulation), **hypothesis**, **pending live** (needs the game), **pending human** (needs a
second person). Nothing here is validated in game.

## Criteria matrix

| criterion (plan "Aceptación") | status | evidence |
|---|---|---|
| zero duplicate ids | verified offline; pending live | S4/S10/S11 in-process tests (`global_s4_inproc.rs`), S9 registry tests |
| no unjustified teleports | pending live | S6/S7 metrics and audit; `traffic warp` and `sync_s6` lines to collect |
| no spurious explosions | verified offline (existing `veh_damage` tests); pending live | S9 |
| no persistent T-pose | pending live | S3/S8 observation (`no_order`, `fall_orders`, restarts) |
| no crashes / sustained degradation | offline soak only (60 simulated min, S11); pending live | S11 |
| global parity after recovery | verified offline | S4, S10 (2,400 entities), S11 (every phase) |
| one real hour in the city + second human | pending human | — |

Result: **experimental candidate** (RC6, `2.0.0-beta.4.6`), not validated. See "Pending tests".

## RC6 local test package (step 1)

- Version bump `2.0.0-beta.4.6` / launcher tag `RC6` (`dec71fe`).
- `qa/full_pop_replay.py` now expects the version of the **package under test** (`binary_version`
  of its `coop-client`), the tree version only as last fallback (`9d0b154`). Without this, the RC5
  package's own script would fail its DLL check against the bumped tree. Verified: the RC5 client
  reports `2.0.0-beta.4.5`, the tree `2.0.0-beta.4.6`; `python3 -B -m unittest qa/test_full_pop_replay.py`
  -> 6 tests OK (after rebuilding `target/debug`).
- The package lives outside git (a sibling of the RC5 package, which is untouched). Contents: RC6
  `larp_coop.dll` in `mods/`, Linux `coop-client`, `coop-server`, `coop-launcher`, the RC5 helper
  scripts copied unchanged, `SHA256SUMS.txt`, and `prueba-rc6.sh`.
- `prueba-rc6.sh --check`: static preflight, starts nothing (checksums, binary and DLL versions, the
  three flag names inside the DLL, QA scripts present, game launcher present, no game/client running).
  Verified: `preflight OK (RC6 2.0.0-beta.4.6 ...)`.
- `prueba-rc6.sh <control|s0|s1|s3> [--quick]`: one case per game launch (the DLL reads flags at start).
  Refuses a flag already set in the caller's shell (verified). Unique run folder per case with
  `case.txt`, server/client/play logs, the replay JSON/JSONL, the bot's S2 trace, the DLL log slice of
  that launch only, `flags.txt` (proof of propagation: DLL `sync_*` enabled lines + trace file written
  by the bot), `report.md` (`rc5_report.py`), `sync-lines.log`, `s2-eval.md`. Default 125 s capture,
  120 s replay, 120 s drain; `--quick` 30/60/30 s for the two-minute check.
- Automation without a second instance: yes for traffic — the replay bot (`coop-client bridge
  full-pop-replay`) is the second player over its own IPC file; `coop-client bridge qa-peer`
  (`movement-matrix`, `standin-combat`, ...) drives scripted peers the same way. A human still has
  to stand on the sidewalk and press Enter once per case (the game must be in a playable state).

Exact run order (each a separate game launch):

```sh
cd <rc6-package>
./prueba-rc6.sh --check
./prueba-rc6.sh control --quick      # two-minute smoke test
./prueba-rc6.sh control              # long control
./prueba-rc6.sh s0
./prueba-rc6.sh s1
./prueba-rc6.sh s3
```

Pending live: every case above.

## S5 — why 154 -> 153 registered and 74 -> 8 live

### Evidence and reading

- Observed (RC5 replay, `qa/rc5_report.py`, `SYNC_V3_PROGRESS.md` S0.1): registered stayed ~154 while
  live mirrors fell 74 -> 8; the headroom rotation demoted 75 mirrors; the script-vehicle counter stayed
  79–82; the destroy queue was ~0. Registered is the owner's census (it does not depend on what the
  guest materializes), so 154 -> 153 says the street did not empty: only the guest's physical copies
  went away.
- Code (`win/world.rs`, vehicle materialization `MirrorVehStage::Here`): every mirror is made a
  mission entity on arrival (`SetEntityAsMissionEntity(id, true, true)`). That explains why the counter
  rises with the mirrors (4 -> 80 within ~9 s of the handover). It is consistent with the counter
  counting mission vehicles, still not a binary proof of the population-type-7 label.
- Correlation vs cause: the logs show the demotions and the flat counter together; they do not show
  which one drives the other. The model below shows the mechanism is sufficient, not that it happened.

### S5.1 Model (`crates/larp-coop-dll/src/s5_model.rs`, 6 tests; uses the shipped `HeadroomDemoteGate`)

154 vehicles around a still viewer (1 in 3 driving lanes past it at 10 m/s, the rest parked to 330 m),
spawn pacing 350 ms with 400 ms latency, destroy pump 250 ms, ceiling 80, baseline 3.

| hypothesis for the counter after a destroy | live at 10 s -> 120 s | demotions | counter | destroy queue max |
|---|---|---|---|---|
| healthy (drops) | 21 -> 77 | 46 (normal replacement) | 80 | — |
| not lowered | peak 76 -> 18 | 59 | 80 | 1 |
| 1 in 3 kept alive | -> 28 | — | — | — |
| not lowered, S1 guard on, 10 min | 67 (guard off: 18) | 10 (off: 59) | — | — |
| not lowered, every 2nd vehicle occupied | 46 (occupied ones never demoted) | — | — | — |
| 1 vehicle / 2 vehicles | 1 / 2, no duplicate, 0 demotions | — | baseline + 1 | — |

**Superseded (Pulido 6):** the model now admits in the gate's order and has census churn; the guard rows above came from the earlier model. See `PULIDO_SYNC.md` block 6.

Model reading: only a counter that does not fall after the demoted mirror goes (or vehicles kept
alive) reproduces the RC5 signature (live -70 % or more, counter at the ceiling, empty destroy queue).
With a healthy counter the same rotation keeps live at the ceiling. The minimal reversible correction
is the opt-in S1 cascade guard (bounded loss); the real fix depends on which hypothesis the live census
confirms.

### S5.2 Per-life accounting in game (`LARP_COOP_SYNC_S0=1`; tests in `s0_census.rs`)

New line once per second, next to the S0 census:

```
sync_s5 life t=.. births=.. released_confirmed=.. (now .., latency_max=..s) release_pending=.. (age_max=..s) cov50=<materialized>/<registered within 50 m> asks(orphaned=.. overflow=.. expired=.. reaped=..)
```

- Each ledger event now carries the life's generation (from the materialization record by net id).
- Release **confirmed** = a releasing outcome (destroy queued, release requested, queued for destroy)
  whose exact vehicle (handle + entity number) is absent from the pool at a later census; `pending` =
  still present, with its age. Requested and confirmed are never subtracted from each other.
- Asks: orphaned (asks dropped while in flight), overflow (lost from the 32-entry orphan list),
  expired (6 s TTL), reaped (sweeper destroyed a late arrival). A late arrival that is neither expired
  nor reaped stays as an untracked mission vehicle: `overflow + expired - reaped` bounds that risk.
- `cov50`: registered vehicles within 50 m that are materialized with the same generation.
- Test `confirm_absent_counts_gone_vehicles_once_and_reports_pending` covers confirmation once, pending
  age, recycled handles.

What the next run decides: `release_pending` growing with age while `type7` stays high -> our lifecycle
keeps vehicles (hypothesis 1); `released_confirmed` rising while the counter stays at the ceiling ->
the counter is not lowered (hypothesis 2); neither -> other consumers (hypothesis 3).

Pending live: all of S5.2; empty / occupied / two identical / prolonged saturation in game.

## S6 — movement: A / B next to RC5

### Finding (code): world vehicles are interpolated on **arrival** time

`coop-client/src/client.rs` `PopVehInterp::push/sample`: each received world-vehicle state is stamped
with the bridge's receive time and rendered `POP_INTERP_DELAY_MS` (100 ms) behind it. `PopVehBatch`
carries no sender time; its `seq` is a server-wide counter per send, not a clock
(`coop-server/src/server.rs`, `pop_batch_seq`). So network jitter enters the displayed path directly,
and a sender-timeline interpolation is impossible without a wire change (out of scope; noted for S9).

### S6.1 Offline model (`coop-proto/src/sync_eval.rs`, 10 tests)

New strategies: `RC5 model, arrival stamps` (the shipped rule on arrival time), `A'` and `B'` on a
smoothed arrival timeline (`smooth_arrivals`: median recent spacing, counts lost samples, moves 10 %
toward each arrival, never later than it, strictly increasing). Scenarios: braking to a stop, curve
r=30 m, 25 % ramp to a 12 m deck, 8 m overpass; at 30 / 60 / 144 fps. Link: 60 ms one-way, 18 ms
jitter, 2 % loss.

```sh
cargo run --offline --locked -q -p coop-client -- sync-eval --scenarios
cargo run --offline --locked -q -p coop-client -- sync-eval
```

60 fps, error median / p95 (m), frames with |a| > 40 m/s² per vehicle-minute (a numeric proxy, not
perceived stutter); warps 0 everywhere:

| scenario | RC5 arrival | A' 100 ms | B' 20 ms |
|---|---|---|---|
| braking | 1.38 / 3.43, 1014 | 1.35 / 3.31, 346 | 0.70 / 1.70, 142 |
| curve | 2.03 / 2.12, 1487 | 1.97 / 2.05, 343 | 1.01 / 1.06, 147 |
| ramp | 2.04 / 2.15, 1500 | 1.99 / 2.09, 384 | 1.02 / 1.09, 133 |
| overpass | 2.03 / 2.12, 1482 | 1.98 / 2.06, 369 | 1.02 / 1.07, 131 |

Synthetic set (straight + curve + brake-stop-go): RC5 on sender time 1.20 / 1.96, 16; RC5 on arrival
time 2.10 / 3.24, 1429. At 144 fps every rule on 16 ms bridge writes shows many high-acceleration
frames (RC5 arrival 6825–8638).

Reading (model only, synthetic paths, exact velocities, no physics): stamping by arrival roughly
doubles the error and multiplies high-acceleration frames ~90x versus sender stamps; smoothing the
arrival timeline recovers part of it; B' is best among the rules that fit the current wire. **No
winner is chosen**: the plan requires a real trace (`sync-eval --trace` on a captured street).

### S6.2 In-bridge observation (`coop-proto/src/sync_observe.rs`, 3 tests)

`LARP_COOP_SYNC_S6_OBSERVE=1` (guest `coop-client`): per world-vehicle life (net id + generation), the
same arrival history feeds RC5 (the value the bridge writes), A' and B'. Nothing is written to the
game. Cuts on generation change, gap > 1 s, jump > 25 m, and on whole-population clears (cession).
One line every 10 s:

```
sync_s6 observe t=.. lives=.. steps=.. lead_ms p50/p95 rc5=../.. a=../.. b=../.. jumps/veh-min rc5=.. a=.. b=.. div_m p50/p95 a=../.. b=../.. cuts(gen=.. gap=.. jump=.. cession=..)
```

There is no truth in a live session, so it reports lag behind the newest arrival, frame jumps above
5 m and divergence from RC5. Collision cuts need game-side data (not available in the bridge): S7.

Pending: a real trace for S6.1; a live run with the flag for S6.2 (the RC6 script must start the guest
client with the flag — updated at the S11 package refresh).

## S7 — pose writers, contact, damage, rest, water (audit + characterization)

### Writers on a mirrored world vehicle (code: `win/world.rs` `steer_mirror_vehicle`)

One function owns every write to a materialized mirror per tick, in this order; each tick takes
exactly one branch:

| branch | when | writes |
|---|---|---|
| collision hold | road collision not loaded (spawn or runtime) | `FreezeEntityPosition`, collision request; returns before any motion write |
| parked skip | settled, empty, parked, slot unchanged (rechecked at 500 ms) | nothing (lets suspension sleep) |
| warp | error above `34 m + 0.9 x speed` sustained 800 ms, target space free | `SetEntityCoordsNoOffset` + heading at the **owner's** z (no blind ground snap), then `SetVehicleOnGroundProperly` only if the owner reports on-wheels and road collision is loaded, then one `SetEntityVelocity` (zero if the lane ahead is blocked) |
| drive | otherwise | vehicle controls (steer/throttle/brake/handbrake), then rotation (heading-only on slopes, full only when the plan says so), then **either** `SetVehicleForwardSpeed` **or** `SetEntityVelocity`, never both |

Other paths never write to a mirror on the same tick: shared/ridden vehicles are in `hands_off` and
skipped; dormant ones are frozen and hidden; the evict pump only releases and destroys.

Separation of visual correction and physical impulse: the title offers no visual-only offset for a
vehicle; every correction here is physical (velocity, rotation, controls) and the only teleport is the
warp, which is guarded by a clearance check and a sustain timer. Damage: local hits are detected and
reported to the owner (`pop_entity_impact`), local damage is not reverted globally; owner damage arrives
through the reliable `VehicleDamage` path (unchanged). Boats: unanchored once; while afloat the
collision gate does not hold them for ground.

### Risks found

1. Clearance is position-only (`pool::traffic_space_free`: 2.4 m circle, 1.6 m height window). A long
   vehicle whose centre is 3 m away along its length is reported free, so a warp can land inside a bus
   or trailer body (test below). A size-aware check needs model dimensions; `GET_MODEL_DIMENSIONS` is
   not in the verified native table and must be checked in the binary before use (not done: pending).
2. After a warp on stacked roads, `SetVehicleOnGroundProperly` probes from the new origin: an origin a
   little under the upper deck could settle on the lower one. The `traffic warp` log line already
   carries `dz`; no evidence of this in RC5 (the 38 warps had |dz| <= 1.04 m).
3. Warps themselves (RC5: 38, median gap 60.8 m) come from mirrors falling behind; S5/S6 address the
   cause rather than the warp rule.

### Test (verified)

`pool::tests::s7_clearance_checks_multilevel_overlap_parked_and_reverse`: a car on a deck 6 m above
neither blocks space nor pushes; overlapping centres block; its own record never blocks itself; the
long-vehicle blind spot (risk 1) is pinned; pushing into a parked car ahead is blocked while reversing
away and passing a car beside the lane are not; no extra impulse at target speed; non-finite targets
are never free.

Pending live: overlap, multilevel ramp, parked, entry/exit in game (the `traffic warp` lines plus the
S0/S5 lines are the evidence to collect).

## Launcher integration (supervisor request)

`fb86c5e` and `07ad2aa` from `launcher-direct` were cherry-picked onto `global-active` (`884f226`,
`e2ccdc1`) without conflicts (common base `9d0b154`; they touch only `crates/coop-launcher` and
`Cargo.lock`). Verified offline: `cargo test --offline --locked -p coop-launcher` -> 86 passed, 1
ignored. No router was used or tested; the Direct package folder was not touched.

## S8 — intent and native tasks (observation; no new orders)

Extended the S3 observation arbiter (`s3_arbiter.rs`, 12 tests in `s3_`):

- Intents now cover `combat` (owner flag COMBAT, police included) and `fall` (owner flag RAGDOLL:
  physics owns the ped) besides dead, seat, hold-for-parent, move, idle, animal; one intent per ped,
  in that priority (dead > fall > animal > vehicle > combat > move > idle).
- `fall_orders`: an order of ours issued less than 1 s before a snapshot where the owner shows the
  ped falling (a protected state an arbiter must not interrupt).
- `restarts/ped-min`: the same order family re-issued within 1 s, counted once per life. The current
  seat path re-issues stand-still every 500 ms to an unconfirmed occupant (S3.1), so a high value here is
  expected and is the size of that churn.

```
sync_s3 life t=.. first_order_ms(..) seat_ms(..) no_order>2s=.. waiting_seat=.. transitions=.. restarts/ped-min=.. fall_orders=.. agree=.. disagree=[..]
```

Rules kept: a wait is not a T-pose (only `no_order` with the ped visible is a candidate); no bone
manipulation; no retired approach is retried (DECISIONS.md dead ends). The arbiter stays observe-only
until a live run shows which disagreements matter.

Pending live: first-task, no-order, seat-confirmed, restart and fall-order rates in a real session.

## S9 — reassignment, ordering, duplicates, wire limits

### Shared vehicles (server registry, `coop-server/tests/s9_vehicle_ownership.rs`, 6 tests, verified)

| scenario | result |
|---|---|
| old owner disconnects with a passenger inside (another player is closer but outside) | ownership goes to the passenger |
| absent pilot: owner on foot, passenger asks from its seat | granted; a repeated request is a no-op |
| driving owner vs a late request / a conflicting driver-seat claim | owner keeps it; no ping-pong on migration |
| a reordered request from a player now on foot, vehicle undriven (registry alone) | the registry grants it, **but the real server handler refuses it** (packet order vs the sender's newest PlayerState; corrected in `PULIDO_SYNC.md`) |
| everyone leaves | despawned; re-registering the same tag yields one new id, no duplicate |
| despawn by a non-owner / duplicated despawn | refused / no-op |

### Duplicated damage and explosions (existing DLL tests, re-run)

`veh_damage::tests::single_owner_mechanical_health_blocks_boat10_cascade_and_duplicate_explode` and
`guest_damage_never_ignites_or_explodes_owner_and_blocks_petrol_or_handoff_bounce` pass (all
`veh_damage` tests pass): the owner alone applies mechanical health, an explosion is applied once, a
guest's damage report never ignites or explodes the owner's copy.

### World population (global directory)

Covered in S4 (`global_s4_inproc.rs`): late despawn of an old life after the new one, owner reassignment
with and without loss, a 1.5 s blackout beyond the quick repeats (spaced refresh for the new owner),
1,200 simultaneous handovers, and a late old identity page repaired by the refresh.

### Wire limits (evaluated, not changed)

| limit | effect | what a change would need |
|---|---|---|
| `PopVehBatch` has no sender time (`seq` is a server-wide counter) | world vehicles interpolate on arrival time (S6) | a per-batch sender timestamp: wire 31, both sides upgraded, older peers refused |
| live-birth pages carry no order | a reordered old identity page can regress a cache until the next refresh (S4) | a per-entity identity revision |
| control requests carry no occupancy proof | mitigated by the server's packet-order check against the sender's newest PlayerState | — |

Each would bump the wire version (30 -> 31) and needs a compatibility rejection test; none is done in
this phase (plan: keep wire/IPC and compatibility).

## S10 — global parity and priorities at scale (verified offline)

`coop-client/tests/global_s4_inproc.rs` `s10_scale_2400_entities_four_recipients_parity_cost_and_no_far_starvation`:
1,200 peds + 1,200 vehicles over ~4 km, three owners, four recipients at 0 / 1.3 / 2.6 / 3.9 km, 5 %
loss, 1 in 10 vehicles moving (0.5 m every 3 ticks), 60 s simulated at 33 ms ticks.

| measure | result |
|---|---|
| directory parity (id + generation) per recipient | 1,947 / 1,947 / 1,980 / 1,914 ms |
| every cache holds all 2,400 entities wherever it stands | yes |
| downlink per recipient (estimated sealed bytes) | 9.4 KB/s average (462–664 KB over 60 s) |
| server planning + client apply per tick, 4 recipients | release p50 343 µs, p99 419 µs (debug p50 2.0 ms) |
| client cache payload | ~131 KB (`CachedGlobalEntity` x 2,400) |
| near vs far freshness at the end | near vehicle within 0.5 m of truth; the vehicle 3.99 km away was updated (it carries an older position from its slow tier) |

Directory, simulation and physical presence are different things here: the test covers the directory
(server records) and each client's cache; which entities a game materializes (S1/S3/S5) and who
simulates them (S9) are not simulated. Coverage was not reduced to improve any figure.

A first version of this test moved no vehicle (`now % 99` never matched the 33 ms steps) and passed the
far-update check trivially; fixed before recording the numbers above.

Pending: a live session at this scale (bytes, CPU and memory on real hardware and a real WAN).

## S11 — regressions, soak, package

### Soak (verified offline)

`global_s4_inproc.rs` `s11_soak_loss_jitter_cuts_reconnect_and_churn` (`S11_SOAK_MIN` minutes, default
6): one recipient through repeating 60 s phases of 0 % / 10 % / 30 % loss with 20 / 60 / 120 ms jitter
(unreliable messages reordered), a 5 s blackout in every phase, a reconnection every third phase, and
churn every 500 ms (an id reused with a new generation, an owner change, a ped birth or death). After
each phase the cache must reach full `(id, generation, owner)` parity.

```sh
S11_SOAK_MIN=60 cargo test --offline --locked --release -p coop-client --test global_s4_inproc s11_ -- --nocapture
```

Result: 60 simulated minutes in 0.93 s real (release), 60 phases, 7,291 churn events, every phase
recovered; worst recovery 1,056 ms (10 % phase), reconnect phases 165–924 ms. The default 6-minute
run takes 0.75 s in debug. Simulated time is not real time: this covers the directory/cache protocol
only, not the game, the bridge threads or a real network stack.

### Final regression (commit `6322d5f`)

- `cargo test --offline --locked --workspace`: 871 passed, 0 failed.
- `cargo clippy --workspace --all-targets` (Linux): 0 warnings. MSVC: 1 warning in the cherry-picked
  launcher code (collapsible `if`, Windows-only branch), fixed in the next commit.
- Release builds: DLL (MSVC) and Linux `coop-client` / `coop-server` / `coop-launcher`: OK.
- Windows unit tests under Wine, isolated prefix `target/wineprefix`: 558 passed, 0 failed.
- Not run: `test-wine.sh` network/packaging part.

## Pending tests (cannot be done here)

1. RC6 cases in game (`prueba-rc6.sh control --quick`, `control`, `s0`, `s1`, `s3`), each a separate
   launch; send the run folders.
2. A real captured street trace through `sync-eval --trace` (S6 winner).
3. One real hour in the city and a session with a second human (acceptance).
4. Binary verification of `GET_MODEL_DIMENSIONS` before any size-aware clearance (S7).
