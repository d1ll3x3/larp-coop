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
