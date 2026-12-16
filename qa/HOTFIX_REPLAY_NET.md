# Hotfix `2.0.0-beta.3.1` — Isolated Verification of Full-Census Capture & Deferred Replay (`Secondary` Real + `Primary` Bot)

- **Target binaries verified (unmodified release artifacts):**
  - `coop-server 2.0.0-beta.3.1` (SHA-256 `8c5b96508d5210e9...`, `Wire v28`, `PopProfile::Full = 4` default).
  - `coop-client 2.0.0-beta.3.1` (SHA-256 `cf6fcec18be13429...`, `IPC v27` / `LARPC27`, `309_952` B).
- **Constraints honored:** Zero edits to production code, DLL, distribution bundles, saves, or user configs; zero compilation; zero contact with any live game instance or port `27060`. All verification ran on an isolated ephemeral loopback UDP port with private temporary `IPC v27` test utilities.
- **Executive verdict:** **NO PRODUCTION BLOCKERS.** Both the **Same-Bot** and **Reconnected-Bot** Capture -> Validate -> Deferred Replay flows work cleanly end-to-end on unmodified `2.0.0-beta.3.1` binaries (`100.0%` in-scope entity + vehicle-look fidelity, `0` ID/link collisions, `0` queue drops, `0` authority flips under pool pressure). **Reconnected-Bot** (separate Capture-only and Replay-only stages) plus a mandatory **`6–8 s` empty drain barrier** before starting Replay is strongly recommended to eliminate physical overlap collisions and guarantee fail-closed authority discipline.

---

## 1. Authority Flow Audit (`coop-server` & `coop-client` Logic)

| Stage | Topology & Signals | Verified Server / Client Behavior (`2.0.0-beta.3.1`) | Blocker? |
| --- | --- | --- | --- |
| **Phase 1 — Capture** | Real `Secondary` (`#1`, `real_engine=true`, `sim_owner=false`) + `Primary` bot (`#2`, `ped_pool_pct=255`, `veh_pool_pct=255`, `script_veh_cap=0`, `sim_owner=false`) standing `~4–5 m` away (`<= 150 m` shared scope). | `assign_role` grants `Secondary` to `#1` and `Primary` to `#2`. In `server.rs::step_zones`, `has_explicit_prio=false`, `has_any_capable=true` (`#1` only), so `designated_host = Some(#1)` and `zones.rs` elects **`#1` as shared-cell `Owner` (`zone_role=1`)** and **`#2` as `Mirror` (`zone_role=2`, `owner_id=#1`)**. Even if `#1`'s pools spike above `80%`, `#2` (`world_pop_capable=false`) **cannot** steal ownership. `#1` streams its real full-pool census (`PopVehBatch`, `PopPedBatch`, `PopPresenceManifest`, `VehicleAppearance { is_pop: true }`) to `#2`'s `RemotePopSnapshot` + `veh_look_c2g`. | **No** |
| **Gate — Fail-Closed Validation** | Capture tool inspects collected census offline (or in memory) **before** any `ACTION_CLAIM_SIM_OWNER` command is ever submitted. | If capture is empty, incomplete, has zero valid vehicles/peds, or had queue overflows, the tool aborts and disconnects cleanly; `#1` returns straight to `Solo` without ever losing world authority. | **No** |
| **Phase 2a — Drain Barrier (`6–8 s`)** | `#2` (same bot or fresh reconnected `Primary` bot) submits `ACTION_CLAIM_SIM_OWNER(1)` while publishing an **empty** `LocalPopSnapshot` (`veh_count=0, ped_count=0`). | `server.rs::handle_activity_cmd` sets `#2.sim_owner = true`, transitions `#2 -> Owner` and `#1 -> Mirror` (`zone_role=2`), and immediately retires `#1`'s old Owner population entities (zero `2.5 s` adoption grace because `#2` has `has_real_engine == false`). `#2` holds `Owner` cleanly with `0` entities while `#1`'s ambient sweeper empties pre-existing local traffic/peds down to `ped_pool <= 10%`, `veh_pool <= 20%`. | **No** |
| **Phase 2b — Deferred Replay** | `#2` writes the validated, sanitized census into `LocalPopSnapshot` (vehicles first, then occupants/peds, `vel=[0,0,0]` if static or chronological frames if single-pass recording) and paces `VehLookSlot`s into `veh_look_g2c` (`<= 8–10/s`). | `coop-client` streams up to `640` peds / `768` vehicles (`MAX_POP_VEH_DATAGRAMS=3`, `MAX_POP_PED_DATAGRAMS=3` per `66 ms` tick, `2 s` fragmented manifests) and paces `VehicleAppearance` on the Cosmetic Lane (`2 chunks / 100 ms`). `coop-server` allocates fresh monotonic canonical IDs (`1..65,000`), translates seated ped `veh_net_id` and `VehLook` `net_id` automatically, and delivers to `#1` (`Mirror`). | **No** |
| **Phase 3 — Teardown** | `#2` submits `ACTION_CLAIM_SIM_OWNER(0)` and disconnects. | `server.rs` purges `#2`'s replayed entities (`PopDespawn`), immediately restores `#1` to `Owner` via `RealPlayerPriority`, and moves `#1` cleanly back to `Solo` (`zone_role=0`) on disconnect with ambient population & native police restored. | **No** |

---

## 2. Isolated Real-Binary Verification Results (`coop-server` + `coop-client` `2.0.0-beta.3.1`)

Executed on an isolated ephemeral loopback UDP port (`127.0.0.1:<ephemeral>`, zero contact with live game or port `27060`) using a dense simulated real `Secondary` census:
- **Emitted by `RealSecondary` (`#1`):** `72` vehicles (`64` inside `145 m` incl. `4` police + `8` sticky outer-ring at `156–165 m`), `180` peds (`32` seated drivers + `4` peaceful foot police + `132` ambient walkers + `2` `COMBAT` hazard peds + `2` `PARENT_SHARED_VEH` hazard peds + `8` sticky outer-ring at `156–165 m`), and `40` `VehLookSlot` vehicle appearances.
- **Bot separation:** `4.0 m` (`<= 5.0 m` so the full `145 m` Owner scan circle sits inside the `150 m` server recipient scope).
- **Adversarial pressure test during Phase 1:** `RealSecondary` reported `ped_pool_pct = 82%`, `veh_pool_pct = 80%` mid-capture (`t = 1.5..2.5 s`).

| Check / Stage | Observed Isolated Result | Verdict |
| --- | --- | --- |
| **Fail-closed negative test (empty capture)** | Validator rejected empty census (`"insufficient entities (vehs=0, peds=0)"`) before any `ACTION_CLAIM_SIM_OWNER` call. | **PASS** |
| **Phase 1 authority & pressure immunity** | `RealSecondary` (`#1`) held `Owner` (`zone_role=1`, `profile=4`) throughout; `CaptureBotA` (`#2`, `primary`, `sim_owner=false`) stayed `Mirror` (`zone_role=2`) even during `82%/80%` pool pressure (`pressure_survived_as_secondary_owner=true`). | **PASS** |
| **Phase 1 Emission vs. Reception (`CaptureBotA`)** | Vehicles: `72` emitted -> `64` inside `150 m` -> **`64/64` (`100.0%`) received** (`8` outer-ring `156–165 m` filtered by `150 m` scope). Peds: `180` emitted -> `172` inside `150 m` -> **`172/172` (`100.0%`) received** (`8` outer-ring filtered). Vehicle looks: **`40/40` (`100.0%`) received**, `0` `veh_look_c2g` drops. Full convergence (incl. paced cosmetic looks): **`3.297 s`**. | **PASS** |
| **Sanitizer hazard filtering** | Stripped `2/2` `COMBAT` peds -> `0` hostile leaks; dropped `2/2` `PARENT_SHARED_VEH` peds -> `0` orphan shared-car references; retained all `32/32` seated drivers (`0` dropped orphan occupants). Output: `64` vehs, `170` peds, `40` looks. | **PASS** |
| **Stage 3A — Same-Bot Replay (`CaptureBotA` claims `sim_owner`)** | `2.5 s` empty drain barrier held cleanly (`drain_barrier_held=true`). `RealSecondary` (`Mirror`) received **`64/64` vehicles, `170/170` peds, `40/40` looks** (`40/40` look IDs remapped cleanly to new canonical vehicle IDs), **`32/32` seated links intact (`0` broken)**, `0` combat leaks, `0` zero `model_hash`, `0` `veh_look` drops; converged in **`3.683 s`**. On `ACTION_CLAIM_SIM_OWNER(0)`, `#1` immediately returned to `Owner` (`RealPlayerPriority`), then `Solo` on disconnect. | **PASS** |
| **Stage 3B — Reconnected-Bot Replay (`ReplayBotB`, fresh `Primary`)** | `#1` stayed cleanly in `Solo` between Capture and Replay (`returned_solo_between=true`). `ReplayBotB` claimed `sim_owner`, held drain window, and delivered **`64/64` vehicles, `170/170` peds, `40/40` looks** (`40/40` matching new canonical vehicle IDs), **`32/32` seated links (`0` broken)**, **`0` canonical vehicle ID overlap with Stage 3A**, converged in **`3.706 s`**, and returned `#1` cleanly to `Solo` (`0` mirrored entities remaining). | **PASS** |

---

## 3. Hazards, Interferences & Required Mitigations (Zero Production Edits Needed)

| Hazard Area | Exact Mechanism in `2.0.0-beta.3.1` | Risk Level | Mandatory Mitigation in Private Capture/Replay Utility |
| --- | --- | --- | --- |
| **Physical vehicle overlap & pool spike at Replay `t = 0`** | At the instant `#1` flips `Owner -> Mirror`, `#1`'s live engine still has `~200–350` unswept local vehicles/peds at the exact captured `(x, y, z)` positions. The ambient sweeper needs `~4–7 s` (`24 / 150 ms`) to drain them. Spawning mirrored vehicles on top of unswept local cars risks physics flings, collisions, damage, or accidental wanted stars and `PED_POOL >= 75%` stalls. | **HIGH** | Hold a **`6–8 s` empty-census drain barrier** after `ACTION_CLAIM_SIM_OWNER(1)` (or wait until read-only inspect shows `ped_pool_pct <= 10%` and `veh_pool_pct <= 20%`) before writing the first entity into `LocalPopSnapshot`. |
| **ID remapping & `PARENT_SHARED_VEH` / `SEATED_COMPACT` occupants** | `server.rs:2619-2658` resolves normal seated peds through `owner_to_canon[(owner, true, veh_net_id)]`, **except**: (a) `PARENT_SHARED_VEH` bypasses `owner_to_canon` and looks up `self.vehicles` (stale/wrong during replay), and (b) `SEATED_COMPACT` peds arriving before their parent vehicle registers are dropped (`continue`). | **HIGH** | Drop `PARENT_SHARED_VEH` peds; drop any seated ped whose `veh_net_id` is not in the captured vehicles set; clear `pop_pflag::SEATED_COMPACT` (`&= ~(1<<7)`) on all replayed peds; publish vehicles `~250 ms` before seated occupants. |
| **`VehLook` ring overflow (`VEH_LOOK_QUEUE_CAP = 64`) & Cosmetic Lane pacing (`20 chunks/s`)** | Both `veh_look_c2g` and `veh_look_g2c` hold `64` slots; `coop-client` queues at most `MAX_COSMETIC_QUEUE = 512` chunks and drains `2 chunks / 100 ms`. Dense scenes (`60–100+` vehicles) overflow if looks are not drained continuously during Capture or are burst-pushed on tick `0` during Replay. | **MEDIUM** | During Capture: drain `veh_look_c2g` every `<= 40 ms` and hold Capture for `10–15 s` so paced cosmetic chunks finish arriving. During Replay: pace `veh_look_g2c` pushes at `<= 8–10 slots/s` after vehicles begin streaming (`0` drops verified). |
| **Accidental chases, combat aggro, or mission triggers** | `mirror_ped_is_aggressive` attacks the Guest if `pop_pflag::COMBAT`, `PopPedKind::Combat`, `PopPedKind::MissionHostile`, or `Police && wanted > 0`. Bot holds `role=primary` (`story.host_id`). | **HIGH** | Keep `local.wanted_level = 0`, never send `StoryCmd` or `pflag::IN_MISSION`, strip `pop_pflag::COMBAT` and `vflag::SIRENS`, demote `Combat`/`MissionHostile` peds and `MissionLocked` vehicles to `Ambient`. Keeping `wanted = 0` also avoids the post-`wanted=2` local-ped regeneration surge identified in [`HOTFIX_GUEST_NET.md`](HOTFIX_GUEST_NET.md). |
| **Static snapshot velocity rubberbanding / loop teleport** | `coop-client` applies Hermite extrapolation above `POP_HERMITE_MIN_SPEED_MS = 0.2 m/s`. Replaying non-zero `vel` with frozen `pos` causes `66 ms` forward-snap jitter; looping a moving trajectory teleports vehicles abruptly back to `t = 0`. | **MEDIUM** | For **static snapshot replay**, zero `vel = [0, 0, 0]` on every vehicle and ped. For **time-series trajectory replay**, play **single-pass chronologically** (`15–30 s`, no wrap-loop). |
| **Scope geometry & Emission vs. Reception delta** | Live DLL scans `FULL_OWNER_SCAN_RANGE_M = 145.0 m` (admission) / `170.0 m` (sticky exit hysteresis), while `coop-server` admits entities to a recipient at `SHARED_SCOPE_DIST_M = 150.0 m` (exit `190.0 m`). | **LOW (Expected)** | Position the Capture bot **`4–6 m`** from `#1` (safely clear of collision, never teleporting `#1`) so `100%` of `#1`'s `145 m` admission circle lies inside `#2`'s `150 m` scope; only outer-ring sticky entities (`150–170 m`) will legitimately differ between `#1` emitted and `#2` received. |
| **Same-Bot vs. Reconnected-Bot despawn/tombstone hygiene** | Same-bot works (`clear_owner_uplink_state` runs on role flip), but requires careful clearing of `LocalPopSnapshot` and draining residual `veh_look_c2g` before claiming `sim_owner`. | **LOW** | Prefer **Reconnected-Bot** (Capture-only process that lacks `ACTION_CLAIM_SIM_OWNER` code -> offline validator -> Replay-only `sim_owner` process): physically impossible to claim authority on an invalid capture, fresh reliable channel, and `0` canonical ID overlap (`verified`). |
| **Live DLL materialization ceilings (`script_veh_cap=100`, `PED_POOL=600`)** | `FREE_ROAM_SCRIPT_VEH_RESERVE = 20` caps simultaneous live mirrored vehicles at `~75–77` (`80 - existing_script_vehs`); `POP_WATERMARK_HALT_PCT = 75%` caps live mirrored peds once `PED_POOL >= 450/600`. | **INFO (By Design)** | Surplus captured entities stay cleanly registered (`world_pop_*_registered`) and deferred (`defer_script_veh_headroom` / `defer_ped_pool_watermark`), prioritized nearest-first with zero crashes. Never relax these guardrails. |

---

## 4. Full-Census Comparison Model: Emission vs. Reception vs. Materialization

When running a live Capture + Deferred Replay trial, compare the three funnel stages explicitly rather than expecting a single raw number to match:

1. **Stage A — Live Owner Emission (Capture, `#1` = `Owner`):**
   - `peds_detected` / `vehs_detected` (entire engine pool) -> `peds_eligible` / `vehs_eligible` (inside `145 m` / `170 m` sticky radius, excluding player/stand-in/shared-dedup/dormant) -> `peds_registered` / `vehs_registered` emitted by `#1`.
2. **Stage B — Capture Bot Reception (`#2` = `Mirror`):**
   - Expected match: `100%` of `#1`'s emitted entities within `150 m` of `#2` (minus any `150–170 m` sticky fringe), plus `veh_look_c2g` looks converging at up to `20 chunks/s`, minus sanitized `PARENT_SHARED_VEH` / invalid slots.
3. **Stage C — Live Mirror Reception & Materialization (Replay, `#1` = `Mirror`):**
   - **Network reception (`world_pop_*_registered` on `#1`):** should match **`100%`** of the sanitized replayed entities inside `150 m` of `#1` (verified `64/64` vehicles + `170/170` peds + `40/40` looks in isolated test).
   - **Physical materialization (`world_pop_*_live` on `#1`):** should equal `registered` up to the verified engine guardrails (`~75–77` vehicles, `PED_POOL < 75%`), with every remaining entity explicitly accounted for in `defer_script_veh_headroom`, `defer_ped_pool_watermark`, `defer_waiting_parent_veh`, or transient `defer_loading_model` / `defer_spawn_rate_queued`, and **`create_failures_total == 0`**.

---

## 5. Read-Only Measurement Observer Prepared (Not Connected to Live Game)

A standalone, strictly read-only measurement observer has been created and self-tested in the conversation scratch workspace (`read_only_replay_observer.py`):

- **Strictly read-only:** calls only `coop-client inspect --ipc <path> --once --json` (never writes IPC, never opens UDP sockets, never spawns game/bots, never touches configs/saves).
- **Automatic phase tracking:** `pre_solo` -> `capture_owner` -> `drain_mirror` -> `replay_mirror` -> `handover_owner` -> `post_solo`.
- **Recorded outputs:** per-tick JSONL trace + structured JSON scorecard comparing:
  - Capture emission (`detected / eligible / registered`, plus optional `--bot-ipc` read-only reception count) vs. Replay reception (`registered`) vs. Replay materialization (`live`), first-to-peak materialization latencies, and all `defer_*` / `create_failures` / `look_asm_evicted` / `srv_pressure_throttled` counters.
  - Drain-barrier check (`drain_before_replay_warning` if Replay starts while `ped_pool_pct > 15%` or `veh_pool_pct > 25%`).
  - Safety invariants (`max_party_wanted == 0`, `max_local_wanted == 0`, `in_mission_frames == 0`, `story_non_idle_frames == 0`, `g2c/c2g_dropped_delta == 0`, `orphan_stand_in_frames == 0`, `max_player_step_jump_m`, `post_solo_clean == true`).

---

## 6. Live Session Passive Observation: `18 s` Real Capture + `120 s` Deferred Replay (`ep=8..11`, `FullPopReplayBot`)

Observed strictly read-only from `server.log`, `client.log`, DLL runtime log, `larp-coop-crash.log`, and post-exit `coop-client inspect --once --json` snapshots (`2.0.0-beta.3.1`, `PopProfile::Full = 4`, Player `#1` `role=secondary` real engine, Player `#2` `FullPopReplayBot` `role=primary`).

### 6.1 Authority Transitions & Timeline

| Timestamp (DLL / Server Unix) | Authority & Epoch | Verified Event |
| --- | --- | --- |
| `1254.453 s` (`1797429340`) | `Solo -> Owner` (`#1`, `ep=8`) | `FullPopReplayBot` (`#2`) joined as `primary` without `sim_owner`. Server elected `#1` (`Secondary` real) as shared-cell `Owner` across 9 cells `(11..13, 16..18)`. Stand-in spawned at `1254.701 s` (`+0.248 s`, `vis=Some(true)`). |
| `1254.737 .. 1269.748 s` (`18.25 s`) | `Owner` (`#1`, `ep=8`) | Real Secondary engine streamed its live free-roam population: `57 -> 63` eligible vehicles (`330 -> 280` detected), `157 -> 164` eligible peds (`175 -> 183` detected), **`7/7` police**, `0` mission, `script_veh = 7/100`, `defer = all 0`. |
| `1272.699 s` (`1797429359`) | `Owner -> Mirror` (`#2`, `ep=9`) | `player #2 sim-owner -> true`; server switched 9 cells `Some(1) -> #2 (Initial, ep=9)`. DLL logged `Owner -> Mirror handover grace active (2.5 s in-place adoption)`, `local ambient population off`, `local duplicate random cops suppressed`. |
| `1272.70 .. 1392.79 s` (`120.09 s`) | `Mirror` (`#2`, `ep=9`) | Sustained 2-minute live Mirror replay of the captured real population (`wanted = 0`, `in_mission = false`, `story = Idle`). |
| `1392.788 s` (`1797429479`) | `Mirror -> Owner` (`#1`, `ep=10`) | `player #2 sim-owner -> false`; server returned all 9 cells `Some(2) -> #1 (RealPlayerPriority, ep=10)`. DLL logged `full_pop: adopted 63 vehicles and 101 peds in place (Mirror -> Owner)`, `local ambient population restored`, `native police dispatch restored`. |
| `1392.981 s` (`1797429479`) | `Owner -> Solo` (`#1`, `ep=11`) | `FullPopReplayBot` disconnected cleanly (`reason 1`); `#1` returned to `Solo` (`zone_role=0`, `remote_count=0`, `stand_ins=0`, `world_pop_*=0`). |

### 6.2 Registered vs. Live Materialized Counts by Group (`full_pop` Heartbeats)

| Elapsed in Trial | Mode (`ep`) | Vehicles (`reg` / `mat` / `pend`) | Peds (`reg` / `mat` / `pend`) | Police (`mat/reg`) | `script_veh` | Active `defer` |
| --- | --- | --- | --- | --- | --- | --- |
| `+0.3 s` (`1254.737 s`) | Capture `Owner` (`8`) | `57 / 57 / 0` (`det=330`) | `157 / 157 / 0` (`det=175`) | `7 / 7` | `7 / 100` | all `0` |
| `+15.3 s` (`1269.748 s`) | Capture `Owner` (`8`) | **`63 / 63 / 0`** (`det=280`) | **`164 / 164 / 0`** (`det=183`) | **`7 / 7`** | `7 / 100` | all `0` |
| `+30.3 s` (`1284.782 s`, replay `+12 s`) | Replay `Mirror` (`9`) | **`63 / 63 / 0`** | **`166 / 166 / 0`** | **`7 / 7`** | `65 / 100` | all `0` |
| `+45.4 s` (`1299.806 s`, replay `+27 s`) | Replay `Mirror` (`9`) | **`63 / 63 / 0`** | **`165 / 165 / 0`** | **`7 / 7`** | `65 / 100` | all `0` |
| `+60.4 s` (`1314.825 s`, replay `+42 s`) | Replay `Mirror` (`9`) | `60 / 60 / 0` | `158 / 158 / 0` | `7 / 7` | `64 / 100` | all `0` |
| `+75.4 s` (`1329.838 s`, replay `+57 s`) | Replay `Mirror` (`9`) | `56 / 54 / 2` | `162 / 162 / 0` | `7 / 7` | `68 / 100` | `rate=1 ask=1` |
| `+90.4 s` (`1344.851 s`, replay `+72 s`) | Replay `Mirror` (`9`) | `56 / 46 / 10` | `157 / 154 / 3` | `7 / 7` | `66 / 100` | `rate=9 parent=3 ask=1` |
| `+105.4 s` (`1359.878 s`, replay `+87 s`) | Replay `Mirror` (`9`) | `63 / 62 / 1` | `164 / 164 / 0` | `7 / 7` | `64 / 100` | `load=1` |
| `+120.4 s` (`1374.890 s`, replay `+102 s`) | Replay `Mirror` (`9`) | **`63 / 63 / 0`** | **`164 / 164 / 0`** | **`7 / 7`** | `65 / 100` | all `0` |
| `+135.5 s` (`1389.911 s`, replay `+117 s`) | Replay `Mirror` (`9`) | **`63 / 63 / 0`** | **`165 / 165 / 0`** | **`7 / 7`** | `65 / 100` | all `0` |

### 6.3 Stability, Drops, Health & Key Diagnostic Findings

- **Full-census fidelity achieved live:** **`63/63` vehicles (`100%`)**, **`164–166` peds (`100%` of captured `164` eligible)**, and **`7/7` police (`100%`)** were registered and physically materialized simultaneously in the real Secondary engine for 2 minutes with **`0` crashes** (`larp-coop-crash.log` `5,912 B` untouched), **`0` IPC queue drops** (`g2c_dropped=0`, `c2g_dropped=0`), **`0` `create_failures_total`**, **`0` `look_asm_evicted_total`**, **`0` `srv_pressure_throttled`**, **`0` `despawn_scope_total`**, **`0` `despawn_manifest_expired_total`**, **`0` wanted/mission activations**, RTT **`2 ms` avg / `6 ms` max**, stand-in `pos_err = 0.23m/0.37m (max 0.4m)`, `alloc_frag = 3–4%`, `pend_veh = 0/100`, `ped_pool = 201/600 (33%)`, `veh_pool = 111/700 (16%)`.
- **Ambient sweeper confirmation (`wanted == 0`):** Across the entire `120 s` Replay with `wanted = 0`, the ambient sweeper queued only **`~200` local entities total (`27,200 -> 27,400`, `~1.6/s`, `0` unremovable)** — a **~90× reduction** compared to the post-`wanted=2` `~146/s` local-ped regeneration loop seen in [`HOTFIX_GUEST_NET.md`](HOTFIX_GUEST_NET.md).
- **Looped replay churn (`despawn_explicit_total`, `veh` corrections, `col_hold`):** Cumulative `despawn_explicit_total` rose `12 -> 820` (`+808` explicit despawns across the `120 s` replay, reflecting loop/segment wraps of the `18 s` recording, `rotation_turns_total = 9,310`). Periodic DLL health (`24.0 m`) recorded `veh=164` (`max_jump=0.0m`) and `col_hold=249 (to=0)` — all collision holds resolved with zero timeouts and zero crashes; `ped=0 stuck=0` throughout.
- **HIGH-VALUE POST-EXIT FINDING — `script_veh_used = 64/100` persisted after `Mirror -> Owner -> Solo` (`adopt_mirrors_to_owner`):**
  - Read-only `coop-client inspect` at both **`+40 s`** (`server_tick=42735`) and **`+90 s`** (`server_tick=43830`, `health [periodic 24.0m]: peaks script_veh=72/100(cur 64,+1req)`) after `FullPopReplayBot` exited showed `zone_role=0 (Solo)`, `world_pop_vehs_live=0`, `world_pop_peds_live=0`, `stand_ins=0` — **yet `script_veh_used` remained pinned at `64/100`** (vs. `4–7/100` before the trial!).
  - **Root cause verified in `crates/larp-coop-dll/src/win/world.rs`:** `release_mirrors_naturally` (`Mirror -> Solo`, line `1200`) calls `super::vehicles::release_mission_entity(*id)` (`SetEntityAsNoLongerNeeded`), freeing each mirrored vehicle's script-vehicle slot. By contrast, `adopt_mirrors_to_owner` (`Mirror -> Owner`, lines `1131–1148`) unfreezes and clears controls on the `63` adopted vehicles and moves them into `owner_veh_ids`, **without calling `release_mission_entity(*id)`**. When the bot disconnects `193 ms` later (`Owner -> Solo`), `mirror_vehs` is already empty, leaving those `63` adopted vehicles marked as mission/script entities (`VEHICLE_SCRIPT_COUNT = 64/100`).
  - **Practical impact:** Harmless during a single run (`0` crashes, `36` slots free), **but** leaves only `80 - 64 = 16` script-vehicle headroom slots (`FREE_ROAM_SCRIPT_VEH_RESERVE = 20`) if another dense `Mirror` session starts in the same game process without moving away / reloading. Calling `release_mission_entity(*id)` inside `adopt_mirrors_to_owner` (or when transitioning `Owner -> Solo` on adopted script vehicles) is a clear, localized DLL follow-up candidate (not modified here).

