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
