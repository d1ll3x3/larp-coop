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
MSVC_SYSROOT=/mnt/JUEGOS/larp-deps/msvc CARGO_BUILD_JOBS=3 bash -c 'source ./env-msvc.sh && cargo clippy --offline --locked --target x86_64-pc-windows-msvc -p larp-coop-dll'   # 0 warnings
```

Not run yet: `test-wine.sh` (Windows unit tests under Wine), packaging, live replay.

### S0 risks

- The census runs at the start of the world tick and reads state of the previous tick: an entity
  retired in the same tick appears as `retired` one second later, never twice.
- `no_handle` counts pool vehicles without a script handle; they are not attributed.

## Next

- S0: binary check of who changes the counter (read-only disassembly of the title).
- S1: chosen only after the live census.
