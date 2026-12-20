# Beta 5 progress (S5–S11)

Base `e49a32d` on `global-active`; RC6 = `2.0.0-beta.4.6`, wire 30 / IPC 28 unchanged. Windows/Proton
only. Status words: **verified** (test or command here), **observed** (recorded log), **model**
(offline simulation), **hypothesis**, **pending live** (needs the game), **pending human** (needs a
second person). Nothing here is validated in game.

## Criteria matrix

| criterion (plan "Aceptación") | status | evidence |
|---|---|---|
| zero duplicate ids | verified offline (S4/S10 tests); pending live | `coop-client/tests/global_s4_inproc.rs` |
| no unjustified teleports | pending live | S6/S7 metrics defined, not measured in game |
| no spurious explosions | pending | S9 |
| no persistent T-pose | pending live | S3/S8 observation (`no_order`) |
| no crashes / sustained degradation | pending live | S11 soak is offline only |
| global parity after recovery | verified offline | S4/S10 tests |
| one real hour in the city + second human | pending human | — |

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
