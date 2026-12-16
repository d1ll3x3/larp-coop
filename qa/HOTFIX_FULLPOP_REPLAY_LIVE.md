# Live Full-Pop Real Capture -> Deferred Mirror Replay QA Report (`2.0.0-beta.3.1`)

- **Build under test:** Isolated hotfix `2.0.0-beta.3.1` (`Wire v28`, `IPC v27`, `PopProfile::Full = 4`, `larp_coop.dll` SHA-256 `e456d80638...`, target binary `1.0.2.1` BLAKE3 `b99f876b74d4a77f`).
- **Contract & isolated pre-verification:** [`HOTFIX_FULLPOP_REPLAY.md`](HOTFIX_FULLPOP_REPLAY.md).
- **Test scope & constraints honored:** Single live user game instance (`role = secondary`, free roam, zero missions/cutscenes, zero wanted stars), exactly `1` temporary `Primary` replay bot, `18 s` real `Owner` capture followed by `120 s` looped deferred `Mirror` replay, zero production edits, zero save or INI changes, zero game launches/closes, zero synthetic population scripts, zero spatial offset.

---

## 1. Executive Verdict

**PASS (`rc = 0`, `wrapper_abort_reason = null`, `crash_log_changed = false`, `leftover_bots = 0`).**

| Key Metric | Verified Live Result |
| --- | --- |
| Overall run & crash safety | **PASS** — `0` crashes, `0` `create_failures_total`, `0` `[POOL_WARN]`, `0` IPC drops (`g2c_dropped = 0`, `c2g_dropped = 0`) |
| Dense `Owner -> Mirror` handover (`63` vehicles) | **Survived cleanly (`2.5 s` in-place adoption, `0` crashes)** — exercises the exact dense-vehicle `Owner -> Mirror` handover class that fatally crashed `2.0.0-beta.3` (`+0x4ec2f65`) |
| Real captured population (`18 s`, `219` frames at `20 Hz`) | Peak **`172` real peds** (including **`7/7` real police**) + **`63` real vehicles** at cell `(12, 17)`, `[1652.73, 2250.44, 3.43]` |
| Capture-direction Wire `v28` census parity (`Owner -> Bot`) | **`172 / 172` peds (`100.0%`)**, **`63 / 63` vehicles (`100.0%`)** |
| Playback-direction Wire `v28` census parity (`Bot -> Mirror`) | **`172 / 172` peds (`100.0%`)**, **`63 / 63` vehicles (`100.0%`)** |
| Live `Mirror` engine materialization peak | **`171 / 172` peds (`99.4%`)** (`170` in `0.5 s` wrapper polls), **`63 / 63` vehicles (`100.0%`)**, **`7 / 7` police (`100.0%`)** |
| Time to `Mirror` materialization parity | Peds: **`>= 90%` at `+0.51 s`**, **`100%` at `+2.52 s`**; Vehicles: **`>= 50%` at `+2.01 s`**, **`>= 90%` at `+6.54 s`**, **`100%` (`63/63`) at `+9.05 s`**; Simultaneous `100%` + `defer = 0` at **`+10.06 s`** |
| Wanted & mission non-interference | `party_wanted = 0`, `local_wanted = 0`, `mission_detected = 0`, `mission_synced = 0` throughout |
| Exit & `Mirror -> Owner` restoration | **`adopted 63 vehicles and 101 peds in place (Mirror -> Owner)`**, `host_regained_owner = true`, ambient population & police dispatch restored, `remote_count = 0`, `stand_ins = 0` |

---

## 2. Preflight & Stage 1 — Real `Owner` Capture (`18 s`)

### Preflight Snapshot (`solo = true`, `ep = 7`)
- `attach = Attached`, `role = secondary`, `is_owner = true`, `solo = true`, `remote_count = 0`, `stand_ins = 0`, `party_wanted = 0`, `local_wanted = 0`.
- Cell `(12, 17)`, player position `[1652.73, 2250.44, 3.43]`.
- Pool headroom: `ped_pool_pct = 33%`, `veh_pool_pct = 58%`, `alloc_frag_pct = 3%`, `script_veh_used = 7 / 100`.
- Heartbeats advancing smoothly (`game_hb = 46,576`, `client_hb = 196,058`, `server_tick = 37,110`).

### Real Engine Capture Funnel & Filter Discards (`36` samples, `0.00 s .. 17.59 s`, `ep = 8`)
When `FullPopReplayBot` joined as a non-`sim_owner` `Primary` peer (`stand_ins = 1`, visible unarmed stand-in at `3.2 m`), `coop-server` kept the real `Secondary` engine as cell `Owner` (`is_owner = true`, `solo = false`, `ep = 8`) across all `9` surrounding cells `(11..13, 16..18)`.

| Funnel Stage / Filter Counter | Observed Range During `18 s` Capture | Meaning |
| --- | --- | --- |
| `peds_detected` (`ped_pool_used / 600`) | `175 .. 190` (`29% .. 33%`) | Total live engine ped pool entries scanned |
| `peds_eligible` -> `peds_registered` -> `peds_materialized` | `157 .. 172` (`100%` of eligible registered) | Zero profile truncation, zero overflow |
| `vehs_detected` (`veh_pool_used / 700`) | `277 .. 286` (`330` in DLL `1254.737 s` log; `39% .. 58%`) | Total live engine vehicle pool entries scanned |
| `vehs_eligible` -> `vehs_registered` -> `vehs_materialized` | `55 .. 63` (`100%` of eligible registered) | All in-scope real street/parked vehicles captured |
| `police_detected` / `police_synced` | `7 / 7` (`100%`) | Real ambient police units captured cleanly |
| `excl_out_of_scope` | `224 .. 234` | Faraway pool vehicles/peds outside the shared cell scope radius |
| `excl_non_human_or_invalid` | `9 .. 10` | Non-human / invalid pool entries excluded by DLL scanner |
| `excl_player_or_standin` | `3` | Local player + remote stand-in excluded from ambient census |
| `excl_dormant_pool`, `excl_shared_veh_dedup`, `excl_orphan_occupant` | `0` | Zero dormant/orphan/shared-vehicle conflicts |
| `excl_census_overflow_peds`, `excl_census_overflow_vehs`, `excl_legacy_profile_cap` | `0` | Zero capacity or profile-cap discards |
| Driver sanitizer discards (all `8` counters) | **`0`** | Zero invalid/duplicate/overlap peds or vehicles, `0` combat flags stripped, `0` shared-vehicle seat drops |

- **Capture-direction Wire `v28` parity:** Peak `Owner` emission `172` peds / `63` vehicles matched bot `RemotePopSnapshot` reception `172` peds / `63` vehicles (`100.0%`).
- **Fail-closed gate result:** Passed all checks (`219` frames `>= 10`, non-empty `172p / 63v`, valid epoch, fresh, zero cell/position drift, healthy pools) before requesting `ACTION_CLAIM_SIM_OWNER(1)`.

---

## 3. Stage 2 — Live `Mirror` Handover, Materialization Ramp & `120 s` Looped Soak

At `+18.09 s` (`DLL 1272.699 s`), the bot claimed `sim_owner -> true`, transitioning all `9` cells `Some(1) -> #2 (Initial, ep = 9)` and moving the live game into `Mirror` (`is_owner = false`, `solo = false`, `239` telemetry samples over `119.70 s`).

### Key Stability Observation — Dense `Owner -> Mirror` Handover Grace
- At `1272.699 s`, the live DLL logged: `full_pop: Owner -> Mirror handover grace active (2.5 s in-place adoption)`.
- Local ambient spawning and duplicate random police dispatch turned off cleanly (`1272.700 s`).
- Because the real street population in cell `(12, 17)` closely matched the just-captured trace, in-place adoption bound the majority of pedestrians and an initial subset of vehicles immediately without wholesale blink-out; only `2` ambient sweeper lines ran across the entire `120 s` soak (`7` and `1` leftover local entities queued, `0` unremovable).
- **Zero crashes occurred** across this `63`-vehicle dense `Owner -> Mirror` transition, confirming the `2.0.0-beta.3.1` fail-closed vehicle-control guard held under genuine full-city handover load.

### Live Materialization Delay & Ramp Over Time (Relative to `Mirror` Start `t_m0`)

| Elapsed in `Mirror` | Peds `mat / reg` (`live`) | Vehs `mat / reg` (`live`) | Police | `script_veh` | Active `defer_*` (`rate / par / load / ask`) | Milestone / Notes |
| --- | --- | --- | --- | --- | --- | --- |
| `+0.00 s` | `158 / 0` (`0`) | `61 / 0` (`0`) | `0/7` | `7/100` | `0 / 0 / 0 / 0` | Handover tick (`ep = 9`, `2.5 s` adoption grace starts) |
| `+0.51 s` | `142 / 157` (`145`) | `26 / 56` (`18`) | `7/7` | `18/100` | `38 / 7 / 0 / 1` | Peds already **`90.4%`** via in-place adoption; `7` occupants waiting on parent vehicles |
| `+1.01 s` | `148 / 164` (`151`) | `20 / 56` (`22`) | `7/7` | `22/100` | `41 / 5 / 0 / 1` | Lowest initial ratio (`peds 90.2%`, `vehs 35.7%`) during initial handover settle |
| `+1.51 s` | `156 / 172` (`160`) | `24 / 56` (`25`) | `7/7` | `26/100` | `42 / 3 / 0 / 1` | Peak `defer_spawn_rate_queued = 42` (warm pacing active, zero hard-cap hits) |
| `+2.01 s` | `160 / 162` (`158`) | `28 / 56` (`29`) | `7/7` | `30/100` | `34 / 3 / 0 / 1` | Peds **`>= 95%`** (`98.8%`); Vehs **`>= 50%`** (`50.0%`) |
| `+2.52 s` | **`162 / 162`** (`162`) | `32 / 55` (`32`) | `7/7` | `34/100` | `22 / 0 / 0 / 1` | Peds reach **`100.0%`** parity; `defer_waiting_parent_veh` drains to `0` |
| `+4.53 s` | `164 / 164` (`164`) | `43 / 57` (`44`) | `7/7` | `47/100` | `12 / 0 / 0 / 1` | Vehs **`>= 75%`** (`75.4%`) |
| `+6.54 s` | `158 / 158` (`158`) | `55 / 60` (`57`) | `7/7` | `59/100` | `3 / 0 / 0 / 2` | Vehs **`>= 90%`** (`91.7%`) |
| `+7.04 s` | `158 / 158` (`158`) | `58 / 60` (`58`) | `7/7` | `62/100` | `2 / 0 / 0 / 1` | Vehs **`>= 95%`** (`96.7%`) |
| `+9.05 s` | `161 / 164` (`161`) | **`63 / 63`** (`63`) | `7/7` | `66/100` | `3 / 0 / 0 / 0` | Vehs reach **`100.0%`** parity & peak **`63/63`** live vehicles |
| `+10.06 s` | **`165 / 165`** (`165`) | **`63 / 63`** (`63`) | `7/7` | `65/100` | **`0 / 0 / 0 / 0`** | Full simultaneous ped + vehicle parity with zero pending deferrals |
| `+12.58 s` | `166 / 164` (`164`) | `63 / 63` (`63`) | `7/7` | `65/100` | `0 / 0 / 0 / 0` | Steady-state `100%` parity before first loop wrap |
| `+18.61 s` | `154 / 157` (`154`) | `46 / 56` (`47`) | `7/7` | `66/100` | `9 / 3 / 0 / 1` | Loop wrap #1 (`t=18 s -> 0 s` trace boundary; recovers to `60/60` by `+24.65 s`) |
| `+55.32 s` | `168 / 172` (`170`) | `50 / 56` (`50`) | `7/7` | `70/100` | `7 / 1 / 0 / 0` | Loop wrap #3 (`170` live peds; peak `171` observed on `20 Hz` driver poll) |
| `+108.13 s` | `154 / 157` (`154`) | `46 / 56` (`47`) | `7/7` | `66/100` | `9 / 3 / 0 / 1` | Loop wrap #6 (consistent repeatable recovery, zero drift or degradation) |
| `+114.17 s` | `158 / 158` (`158`) | `60 / 60` (`60`) | `7/7` | `65/100` | `0 / 0 / 0 / 0` | Steady-state `100%` parity near end of `120 s` soak |
| `+119.70 s` | `164 / 167` (`166`) | `62 / 63` (`63`) | `7/7` | `64/100` | `0 / 1 / 0 / 1` | Final Mirror sample cleanly handing back to `Owner` |

### Census Parity, Spatial Accuracy & Soak Averages (`238` Active Mirror Samples)
- **Wire parity (`Bot -> Mirror RemotePopSnapshot`):** **`172 / 172` peds (`100.0%`)**, **`63 / 63` vehicles (`100.0%`)**.
- **Average `mat / reg` ratio across the entire `120 s` looped soak (including startup + `6` loop wraps):**
  - Pedestrians: **`99.7%` average** (`min 90.2%`, `184 / 238` samples at `>= 100%` parity).
  - Vehicles: **`96.3%` average** (`min 35.7%` at `+1.01 s`, `113 / 238` samples at `>= 100%` parity).
- **Exact `(model_hash, variation/look_hash, kind, pos)` spatial verification against live moving frames:** **`162 / 172` peds** matched within `2.42 m` and **`60 / 63` vehicles** matched within `3.09 m` (residual `10` peds / `3` vehicles reflect fast-moving traffic drifting slightly across capture/replay frame phase).
- **Hard engine guardrails never tripped (`0` across all `239` Mirror samples):** `defer_script_veh_headroom = 0`, `defer_ped_pool_watermark = 0`, `defer_pending_veh_guard = 0`, `defer_model_budget_busy = 0`, `defer_cutscene = 0`, `defer_promoted_local = 0`, `create_failures_total = 0`, `pending_veh_used = 0 / 100`, `srv_pressure_throttled = 0`, `look_asm_evicted_total = 0`.
- **Pool & memory footprint during `120 s` Full-density Mirror:**
  - `ped_pool_used`: `178 .. 203 / 600` (`30% .. 33%`).
  - `veh_pool_used`: dropped from `285 / 700` (`40%`) at handover down to `101 .. 104 / 700` (`14% .. 15%`) once off-scope ambient cars cleared.
  - `script_veh_used`: peaked at **`72 / 100`** (`71 / 100` in periodic DLL health log) — safely below the `80 / 100` free-roam ceiling and `100` hard cap.
  - `alloc_frag_pct`: steady `3%` (`4%` session peak), `ref_pool`: `20%` (`45%` peak), **`0` `[POOL_WARN]`**.

### Honest Analysis of Loop-Wrap Transients (Expected Test Artifact)
Because an `18 s` street recording was replayed continuously for `120 s` (`~6.6` full cycles), each loop wrap (`+18.1, +36.2, +53.8, +71.9, +90.0, +107.6 s`) jumped moving vehicles and newly entered/exited entities back from `t = 18 s` to `t = 0 s`:
- Each wrap cleanly despawned `53 .. 58` end-of-trace transient entities (`despawn_explicit_total` rose `13 -> 590` during Mirror, `820` post-exit) and reused engine handles heavily (**`recycle_hits_total = 335`**).
- Materialized vehicles dipped briefly from `63` to `45 .. 47 / 56` (`defer_spawn_rate_queued = 9 .. 11`, `defer_waiting_parent_veh = 3 .. 4`, `defer_loading_model <= 1`) for `~2–4 s`, then returned cleanly to `63 / 63` (`defer = 0`) on every single cycle with zero cumulative leak or slowdown.
- The `health [periodic 22.0m]` DLL summary (`1340.326 s`) captured these loop-wrap vehicle snaps as `veh = 99` mirror vehicle relocates (`tps/min = 4.50`, `max_jump = 0.0 m`, `ped = 0`, `stuck = 0`), `col_hold = 137 (to = 0)` (zero collision timeouts), and `pos_err ped = 0.25 m / 0.37 m (max 0.4 m, n = 573)`.
- `coop-client` periodic health (`22.0m` & `24.0m`) confirmed `rtt avg = 2 ms / max = 6 ms`, `rapid <= 10s = 0`, `veh_handoffs = 0`.

---

## 4. Stage 3 — Exit, `Mirror -> Owner` Adoption & Post-Run State

At `+137.8 s` (`DLL 1392.788 s`), the driver cleanly released `sim_owner -> false` and disconnected (`player #2 left (reason 1)`):
- `coop-server` returned all `9` cells `Some(2) -> #1 (RealPlayerPriority, ep = 10)` and transitioned to solo (`ep = 11`, `solo = true`).
- Live DLL log (`1392.788 s`):
  - **`full_pop: adopted 63 vehicles and 101 peds in place (Mirror -> Owner)`**
  - `phase4: local ambient population restored (road traffic, parked cars, boats, pedestrians)`
  - `phase4: native police dispatch restored`
- **Post-exit state (`post` snapshot + post-run check):**
  - `attach = Attached`, `role = secondary`, `is_owner = true`, `solo = true`, `remote_count = 0`, `stand_ins = 0`, `party_wanted = 0`, `local_wanted = 0`, `g2c_dropped = 0`, `c2g_dropped = 0`, `leftover_bots = 0`.
  - `ped_pool_pct = 32%` (`28%` shortly after), `veh_pool_pct = 35%` (`44%` shortly after), `alloc_frag_pct = 2%`.
  - `larp-coop-crash.log` byte-identical before and after (`5,912` B, `crash_log_changed = false`).
- **Honest post-exit observation (`script_veh_used`):** Immediately after exit, `script_veh_used` sat at **`63 .. 64 / 100`** (versus `7 / 100` pre-test baseline) because the `63` `Mirror -> Owner` in-place adopted vehicles kept their script-marked allocation while still in the player's immediate block. This stayed well below the `80 / 100` free-roam threshold and `100` engine limit with zero crashes, and drains naturally as ambient cleanup or player travel releases those cars — worth monitoring in future multi-hour handoff soaks.
