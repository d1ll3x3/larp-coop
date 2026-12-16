# Hotfix `2.0.0-beta.3.1` — Guest (`Secondary` / `Mirror`) Network QA Audit, `30 s` vs `180 s` Live Comparison & Ambient Sweeper Forensics

- **Build under observation:** `2.0.0-beta.3.1` (`Wire v28`, `IPC v27` / `LARPC27`, `309_952` B, `PopProfile::Full = 4`).
  - Live `coop-server` SHA-256: `8c5b96508d5210e9...` (bit-for-bit identical to isolated hotfix `dist/linux/coop-server`).
  - Live `coop-client` SHA-256: `cf6fcec18be13429...` (bit-for-bit identical to isolated hotfix `dist/linux/coop-client`).
  - Live DLL: `2.0.0-beta.3.1` (`299/299` natives, target binary `1.0.2.1`, BLAKE3 `b99f876b74d4a77f`, VEH crash guard armed).
- **Mode & constraints honored:** Strictly **read-only** network/QA audit and passive telemetry monitoring (`coop-client inspect --once --json` plus read-only inspection of live `server.log`, `client.log`, and DLL runtime logs). Zero edits to production code, scripts, configs, saves, or distribution bundles; zero game or bot processes launched by this reviewer; zero active UDP client connections; zero writes to live IPC.
- **Companion reports:** [`HOTFIX_NETWORK.md`](HOTFIX_NETWORK.md), [`HOTFIX_MIRROR_LIVE.md`](HOTFIX_MIRROR_LIVE.md), [`HOTFIX_STUCK.md`](HOTFIX_STUCK.md), [`HOTFIX_COMBINED.md`](HOTFIX_COMBINED.md).

---

## 1. Read-Only Coherence Audit of `qa/run_free_roam_bot.py` & `qa/one_game.py` (`mirror-host`)

### 1.1 Hotfix `2.0.0-beta.3.1` Compatibility Check

| Subsystem / Check | Verified Code Behavior (`qa/` + `coop-client` + `coop-server`) | Status |
| --- | --- | --- |
| Role topology & server assignment | `SCENARIO_SPECS["mirror-host"]` requires `game_role="secondary"`, `bot_role="primary"`, `duration >= 26` (`30 s` and `180 s` valid). `coop_proto::assign_role(Secondary, &[])` assigns `Secondary` even when Player `#1` connects alone, and `assign_role(Primary, &[Secondary])` assigns `Primary` to `QABot` (`#2`) with no role swap. | **Coherent** |
| Capability election & `sim-owner` | `bridge/qa.rs::claims_sim_owner("mirror-host") == true`. Before `bridge` starts, `QABot` connects with `sim_owner=false` and unknown pools (`world_pop_capable=false`), leaving the live Secondary game's world untouched. On `bridge` tick `0`, `Lease::claim_sim_owner()` queues `ACTION_CLAIM_SIM_OWNER(1)`, granting `QABot` explicit `Owner` priority; `Lease::drop()` queues `ACTION_CLAIM_SIM_OWNER(0)`, purging synthetic entities and returning authority to `#1` via `RealPlayerPriority`. | **Coherent** |
| `IPC v27` / `PopProfile::Full (4)` schema | Every JSON field read by `run_free_roam_bot.py` and `one_game.py` (`assigned_role`, `zone_role`, `pop.{owner_id,solo,is_owner,peds,vehs}`, `world_pop_{peds,vehs}_live`, `party_wanted`, `local.{wanted_level,stand_ins,in_mission,in_cutscene}`, `story`, `queues.*`, `feature_flags`) matches `coop-client inspect` (`IPC v27`). Neither script hardcodes `PopProfile::Medium`; both accept `PopProfile::Full (4)`. | **Coherent** |
| Preflight & isolation safeguards | `run_free_roam_bot.py` refuses non-loopback servers, active missions/cutscenes, frozen heartbeats, mismatched feature flags, and (by default) existing remotes; delivers secrets via `--secret-stdin` only; isolates bot IPC/logs in `0700` temp dirs and cleans up only owned children. | **Coherent** |
| `Lease::drop` vs `one_game.py` `present_at_end` | `bridge` drops `Lease` and exits immediately (`< 1 ms`), whereas `ACTION_CLAIM_SIM_OWNER(0)` takes `>= 33–100 ms` across IPC + UDP + DLL tick. `one_game.py` exits its `0.25 s` poll loop as soon as `child.poll() is not None`, so `present_at_end` does not race with teardown on localhost. | **Coherent** |

### 1.2 Foreseeable Failure Points Identified Before / Confirmed During Live Trials

1. **HIGH — Unmodified `bridge.rs` `mirror-host` cannot clear party wanted `2 -> 0` against a real live game (CONFIRMED LIVE IN BOTH RUNS):**
   - In `crates/coop-client/src/bridge.rs` (`mirror-host`), at `t = 23.0 s` the bot drops `local.wanted_level = 0` at `local.wanted_epoch = party_epoch` (emitting `WantedReport { level: 0, epoch: party_epoch }`), **never** submitting `CMD_HEAL_CLEAR_WANTED` (`WantedReport { level: 0, epoch: 0 }`).
   - Because `coop-server/src/wanted.rs::WantedBook::recompute` takes `max()` over all players at the active epoch and the real Secondary game still holds 2 stars (`reports[1] = Some(2)`), the server keeps `party_wanted = 2` indefinitely after `t = 23.0 s`.
   - Unit test `qa_peer::mirror_sends_traffic_and_observes_wanted_cycle` did not catch this because its mock IPC harness mirrored `local.wanted_level` directly into `party_wanted` without a real two-player `WantedBook`.
   - **Live confirmation:** In both the `30 s` run (`183.067..193.592 s`) and the `180 s` run (`438.991..449.556 s`), `party_wanted` remained pinned at `2` past `t = 23.0 s` until the external wrapper issued `coop-client bridge --ipc <bot_ipc> heal` strictly on the bot's IPC at `t ≈ 24.5 s` (`WantedReport(0, 0)`), which cleared the party cleanly (`epoch 2 -> 3` in Run 1, `epoch 4 -> 5` in Run 2). Running unmodified `run_free_roam_bot.py --scenario mirror-host` without an external clear (or manual player clear / natural escape within `< 7 s`) will deterministically fail on `"server did not confirm wanted 2 then 0"` / `"missing game observations: ['clear']"`.
2. **MEDIUM — Static `--origin` during `mirror-host`:**
   - Unlike `follow-owner`, `movement-matrix`, and `anim-matrix`, `bridge.rs`'s `mirror-host` branch does not re-anchor `origin` from `--follow-ipc` after startup. Moving more than `SOLO_DISJOINT_DIST_M` (`180 m`) away splits the session into Solo bubbles (`zone_role = 0`) and fails `one_game.py`'s `mirror_live` continuity (`max_gap = 2.0 s`, `present_at_end = true`).
3. **MEDIUM — Binary path hazard across workspaces:**
   - `run_free_roam_bot.py` defaults `--client` to `<script_repo_root>/dist/linux/coop-client`. Launching from the hotfix copy resolves `2.0.0-beta.3.1` (with `ACTION_CLAIM_SIM_OWNER`). Accidentally launching from an older `2.0.0-beta.3` checkout against a `2.0.0-beta.3.1` server spawns a bot that never claims `sim-owner` and therefore never takes ownership from a real Secondary game.
4. **LOW — Config/existing-remote friction:**
   - `find_launcher_config` checks `<client_dir>/larp-coop-launcher.ini` before user config directories; isolated runnable directories require `--config` or explicit `--server`/`--game-ipc`/`--secret-file` if settings differ. Existing connected bots fail preflight closed unless stopped or `--allow-existing-remotes` is passed.

### 1.3 Scope Matrix: What `run_free_roam_bot.py` + `one_game.py` Measure vs. Out of Scope

| Measured Directly by `run_free_roam_bot.py` + `one_game.py` | Out of Scope (Requires Passive Trace / Logs / Human Visual Check) |
| --- | --- |
| Loopback-only target, free-roam preflight, role pair (`game=secondary`, `bot=primary`), unique IDs, advancing game/client heartbeats, matching `feature_flags`. | Post-exit teardown (`Mirror -> Owner -> Solo`, `stand_ins -> 0`, `world_pop_* -> 0`, ambient & police restoration) — `one_game.py` stops polling when `bridge` exits. |
| Sustained remote peer + stand-in presence (`stand_ins >= 1`, `0` orphan streak `> 1`, `0` seat-conflict streak `>= 3`, `0` duplicate vehicle IDs or co-located shared vehicles). | Local ambient suppression quality (`PED_POOL` / `VEH_POOL` leakage, ambient sweeper churn, or surplus local peds outside mirrored slots). |
| Network Mirror authority (`zone_role == 2`, `pop.owner_id == bot`, `!solo`, `!is_owner`, `pop.peds > 0`, `pop.vehs > 0`) and live engine materialization (`world_pop_peds_live > 0`, `world_pop_vehs_live > 0`, `>= 50%` coverage, `max_gap <= 2.0 s`, `present_at_end`). | Exact entity-by-entity materialization latency (first vs. last vehicle/ped/cop) beyond `>= 1` live threshold, and `Pop VehicleDamage` visual application on mirrored sedan `#2`. |
| Party & local wanted transitions (`party_wanted == 2` matching `local.wanted_level == 2`, then `0` matching `0`) and zero live-game IPC queue drops (`g2c_dropped`, `c2g_dropped`). | On-screen visual quality: smooth vehicle trajectories, cop `#104` peaceful -> hostile -> calm AI behavior, ground snapping, and real two-engine dense `Owner -> Mirror` handovers. |

---

## 2. Passive Live Comparison: `30 s` (`ep=2..4`) vs `180 s` (`ep=5..7`) on `role=secondary`

Both trials executed consecutively in the same live `2.0.0-beta.3.1` Secondary session (`local_player_id = 1`, `assigned_role = "secondary"`, cell `(12, 17)`, `PopProfile::Full = 4`, `127.0.0.1:27060`, `30 Hz`). For Run 2 (`ep=5..7`), an independent read-only passive observer sampled `coop-client inspect --once --json` at `~4 Hz` (`717` total samples: `683` active Mirror samples over `172.19 s`, plus `34` handover & `15.3 s` post-exit samples) and correlated every event against `server.log`, `client.log`, and the DLL runtime log.

### 2.1 Side-by-Side Metrics Comparison

| Dimension | Run 1: `30 s` (`ep=1 -> 2 -> 3 -> 4`) | Run 2: `180 s` (`ep=4 -> 5 -> 6 -> 7`) |
| --- | --- | --- |
| **Join -> Mirror start (`sim-owner -> true`)** | `168.740 s` join -> `169.041 s` Mirror (`+0.301 s`, `ep=2`, 9 cells `(11..13, 16..18)`). | `424.693 s` join -> `425.001 s` Mirror (`+0.308 s`, `ep=5`, 9 cells `(11..13, 16..18)`). |
| **Bot stand-in spawned (`RoleOverride`)** | `169.073 s` (**`+0.333 s`** from join), `vis=Some(true)`. | `425.038 s` (**`+0.345 s`** from join), `vis=Some(true)`. |
| **Time to first vehicle & first NPC materialized** | **`~0.51 s`** (`0.508 s` in companion `0.25 s` observer: `1/2` veh, `2/4` peds; net registered at `+0.002 s` with `defer(model=3 rate=1 load=2)`). | **Bounded `<= 8.1 s`** (honest measurement boundary: DLL `425.004 s` snapshot fired `3 ms` after Mirror entry before first `PopState`; independent `4 Hz` passive observer attached at `+8.1 s`, when **`2/2` vehs, `4/4` peds, `1/1` cop were already live** with `0` pending/defer). |
| **Time to last vehicle (`2/2`), last NPC (`4/4`) & police (`1/1`)** | **`~1.0 s`** (`<= 1.0 s` in companion observer; independently confirmed `2/2`, `4/4`, `1/1`, `defer=0` by passive `inspect` at `+9.5 s` and DLL heartbeat at `+15.02 s`). | **Bounded `<= 8.1 s`** (already `2/2` vehs, `4/4` peds, `1/1` police on first passive frame at `unix 1797428519.141`; DLL `15 s` periodic heartbeat at `440.016 s` confirmed `2/2`, `4/4`, `1/1`, `defer=0`). |
| **Mirrored entity stability (bot-owned)** | `2/2` vehs, `4/4` peds, `1/1` police, `1` stand-in; `100%` continuity after `0.508 s` (`29.286 s`, `0` gaps). | **`683/683` samples (`100.0%`)** over `172.19 s` observed active Mirror: `vehs_live=2/2`, `peds_live=4/4`, `police_synced=1/1`, `stand_ins=1`, **`0` drops, `0` flickers, `0` defer rows (`0/683`), `0` create failures**. |
| **Wanted cycle (`party` / `local`)** | `+14.03 s` (`183.067 s`): `0 -> 2 (ep 2)` raised locally; stayed `2` past `t=23 s`; `+24.55 s` (`193.592 s`): `2 -> 0 (ep 3)` cleared locally after bot-side `heal`. | `+13.99 s` (`438.991 s`): `0 -> 2 (ep 4)` raised locally (`lw=2(e4)` verified); stayed `2` past `t=23 s`; `+24.56 s` (`449.556 s`): `2 -> 0 (ep 5)` cleared locally (`lw=2->0` within `250 ms` on `row=68->69`) and stayed `0/0` for the remaining `155.5 s`. |
| **Network health & losses** | `rtt 2–5 ms`, `g2c_dropped=0`, `c2g_dropped=0`, `srv_pressure_throttled=0`, `pos_err ped=0.37m/0.39m (max 0.4m, n=58)`. | `rtt 2–3 ms` (`client.log` `avg=2ms/max=5ms`), `interp 41–50 ms`, `remote_age_ms 0–39 ms` (avg `16.2 ms`), `g2c_dropped=0`, `c2g_dropped=0`, `srv_pressure_throttled=0`, `despawn_scope=0`, `despawn_manifest_expired=0`, `pos_err ped=0.29m/0.38m (max 0.4m, n=408)`. |
| **Player position & stand-in proximity** | Stationary near origin; `QABot` `3.6 m` at end. | Max player drift `7.55 m` from start; distance to `QABot` `5.42–10.59 m` (well inside `180 m` solo-split radius). |
| **Engine pools during Mirror** | `ped_pool`: `54% -> 2%` (`14/600` at `+9.5 s`, pre-wanted). `veh_pool`: `53% -> 12%` (`80/700`). `script_veh`: `3 -> 5/100`. | **Pre-wanted (`+8..15 s`):** `ped_pool 17–20/600 (3%)`, `veh_pool 90–95/700 (12–13%)`. **Post-wanted (`+20..180 s`):** `veh_pool` fell to **`63–70/700 (9–10%)`**, while **`ped_pool` climbed and oscillated up to `168–208/600 (27–33%)`** (see §3). `script_veh 4–8/100`, `frag 2–4%`. |
| **Authority handover (`Mirror -> Owner`)** | `199.051 s` (`+30.01 s`, `ep=3`, `RealPlayerPriority`): **`adopted 2 vehicles and 4 peds in place (Mirror -> Owner)`**; ambient & native police restored (`199.052 s`). | `605.027 s` (`+180.03 s`, `ep=6`, `RealPlayerPriority`): `PopDespawn` retired the 6 synthetic entities first (`despawn_explicit_total: 6 -> 12`, no in-place adoption log); ambient & native police restored (`605.027 s`); `#1` ran Owner census for `~360 ms` (`vehs reg=3/elig=3/det=80`, **`peds reg=174/elig=174/det=208`**, `police=1/1` at `605.278 s`). |
| **Post-exit steady state (`Owner -> Solo`)** | `199.111 s` (`+60 ms` after handover): `QABot` left -> `ep=4` (`Solo`), `despawn_explicit_total=6`, `stand_ins=0`, `world_pop_*=0`, `wanted=0/0`; native pools recovered (`ped 39->52%`, `veh 39->46%`). | `605.386 s` (`+359 ms` after handover): `QABot` left -> `ep=7` (`Solo`), `despawn_explicit_total=12` (`+6`), `stand_ins=0`, `world_pop_*=0`, `wanted=0/0`; over `15.3 s` post-exit, pools recovered cleanly to `ped 48%` (`290/600`), `veh 37%` (`264/700`), `script_veh 4/100`. |
| **Crashes & unintended role flips** | `0` crashes (`crash_log` `5,912 B` untouched); `role_flips=1` (expected Mirror handover only), `rapid<=10s=0`. | `0` crashes (`crash_log` `5,912 B` untouched); `role_flips=2` cumulative (`+1` expected Mirror handover only), `rapid<=10s=0`, `OwnerPoolPressure=0`. |

### 2.2 Ownership Attribution: What Belonged to the Bot vs. Local Engine

| Entity Category | Owner / Source | Exact Count Observed in Run 2 (`180 s`) | Evidence |
| --- | --- | --- | --- |
| Remote player stand-in | **Bot (`QABot`, `#2`)** | `1` ped (`RoleOverride`, Primary model) | `local.stand_ins = 1` (`683/683` Mirror frames), `0` immediately on disconnect (`row=685`). |
| Mirrored street vehicles | **Bot (`QABot`, `#2`)** | `2` ground vehicles (`net_id=1` moving coupe, `net_id=2` parked damaged sedan) | `world_pop_vehs_live = 2`, `world_pop_vehs_registered = 2` (`683/683` frames); retired cleanly in `despawn_explicit_total` (`+6` total entities). |
| Mirrored pedestrians & cop | **Bot (`QABot`, `#2`)** | `4` peds (`net_id=101..103` ambient + `net_id=104` armed Police) | `world_pop_peds_live = 4`, `police_synced = 1/1` (`683/683` frames); retired cleanly on exit. |
| Local player + permanent/distant baseline | **Local game (`#1`)** | `~14–15` peds + `~63–91` vehicles in full engine pools during clean suppression | Measured at `+8..15 s` before `wanted=2`: `ped_pool_used = 17–20` (`4` mirrors + `1` local + `1` stand-in + `~11–14` permanent/outside-`280 m`), `veh_pool_used = 90–95` (`2` mirrors + `~88–93` distant/non-ambient). |
| **Post-wanted local ambient ped surge** | **Local game engine (`#1`)** | **`~115–188` live surplus peds in `PED_POOL`** (`174` eligible within Owner scope right at `605.278 s`) | `ped_pool_used` rose from `20` to `208` while bot mirrors stayed fixed at `4/4` (`0` create failures) and `veh_pool_used` fell `93 -> 65` (full analysis in §3). |

### 2.3 Handover Difference Explained (`30 s` In-Place Adoption vs. `180 s` Explicit Despawn)

- When `QABot` exits `mirror-host`, `Lease::drop()` queues `ACTION_CLAIM_SIM_OWNER(0)`. On `coop-server`, `handle_activity_cmd` executes `purge_owner_pop_entities(2)` (queuing `PopDespawn` for the 6 synthetic entities) immediately before `step_zones(now_ms)` (queuing `ZoneAssign` `OwnerChanged Some(2) -> #1`, `RealPlayerPriority`).
- In **Run 1 (`30 s`)**, the DLL processed the `Mirror -> Owner` transition (`ep=3`) before applying the 6-entity despawn, logging `full_pop: adopted 2 vehicles and 4 peds in place (Mirror -> Owner)` and retiring them `60 ms` later on `Solo` (`ep=4`, `despawn_explicit_total: 0 -> 6`).
- In **Run 2 (`180 s`)**, the DLL applied the 6 explicit despawns (`despawn_explicit_total: 6 -> 12` at `row=683`) right as `ep=6` (`Owner`) took over, so `mirror_vehs`/`mirror_peds` were already empty when `adopt_mirrors_in_place` checked them; `#1` then ran `~360 ms` of live Owner census (`vehs=3`, `peds=174`, `police=1/1`) before `QABot`'s disconnect moved `#1` cleanly to `Solo` (`ep=7`). Both paths exited with `0` crashes, `0` orphan stand-ins, and `0` leaked mirrored entities.

---

## 3. Forensics: `6421 queued, 48 pending` in Ambient Sweeper (`462.297 s`) & Local-Population Persistence

### 3.1 Counter Semantics vs. Unique Entities (Never Conflate Them)

Verified directly in `crates/larp-coop-dll/src/pool.rs` (`SweepTotals`, `AmbientSweepTracker`) and `crates/larp-coop-dll/src/win/world.rs` (`sweep_ambient`, `restore_road_population`):

1. **`SweepTotals` is process-cumulative and NEVER resets between Mirror runs:**
   - `restore_road_population()` and `sync_ambient_suppression()` call `self.sweep_tracker.reset()`, **not** `self.sweep_totals = Default::default()`.
   - Therefore, the log line at `462.297 s` (`6421 queued, 48 pending, 0 unremovable, 93 deduped`) accumulates **both** Run 1 (`30 s`) and the first `37.3 s` of Run 2:
     - **Run 1 (`169.043–199.051 s`):** `~2,588 queued` (`2,519` at the `198.565 s` milestone + `~69` in the final unlogged `0.48 s`), `34 pending`, `0 unremovable`, `56 deduped`.
     - **Run 2 up to `462.297 s` (`37.3 s` elapsed):** **`~3,833 queued`**, **`+14 pending`**, `0 unremovable`, **`+37 deduped`**.
     - **Full Run 2 (`425.001–604.552 s`, `179.6 s`):** cumulative reached **`27,200 queued, 48 pending, 0 unremovable, 124 deduped`** -> **`~24,612 queued`**, **`+14 pending`**, `0 unremovable`, **`+68 deduped`** in Run 2 alone.
2. **What each counter actually means:**
   - **`queued`**: cumulative count of `rt::destroy_checked(rec) == DestroyOutcome::Queued` calls (vehicles + occupants + on-foot peds combined, capped at `AMBIENT_SWEEP_MAX_PER_PASS = 24` per `150 ms` pass = `<= 160 calls/s` theoretical ceiling). It is **NOT** a count of simultaneous entities and **NOT** a count of unique stuck handles.
   - **`pending` (`48`)**: cumulative count of entities that the engine had *already* flagged pending destruction (`VEH_DESTROY_FLAG_OFF & 0x1` or `PED_DESTROY_FLAG_OFF & 0x3`) on first encounter. All `+14` Run-2 increments occurred in the initial **`0.82 s`** (`425.001–425.825 s`, `34 -> 48`), then stayed **strictly frozen at `48` (`+0`) for the remaining `179 s`**! `48 pending` does **not** mean 48 entities were stuck pending at `462.297 s`.
   - **`deduped` (`93` at `462.297 s`, `124` at `604.552 s`)**: `AmbientSweepTracker` (capacity `2,048` vehicles + `2,048` peds, keyed on `(record_ptr, entity_num)`) remembers every queued/pending/unremovable live handle across passes and skips it in `O(1)` (`deduped += 1`) as long as that `(record_ptr, entity_num)` stays in the pool (`finish_pass(true, scanned_peds)` preserves tracked peds whenever vehicle sweeping consumes the pass budget). Consequently, **if the same handles were failing to delete and being re-scanned, `deduped` — not `queued` — would grow by thousands.**
   - **`unremovable` (`0`)**: zero handles lacked destroy components or failed readiness checks across both runs.

### 3.2 Quantitative Proof of Real Local-Ped Persistence & Post-Wanted Spawn-vs-Sweep Churn

Combining the DLL sweeper milestones with the `4 Hz` live `PED_POOL` / `VEH_POOL` trace reveals a **repeatable two-phase pattern in BOTH runs**:

| Phase | Run 1 (`30 s`) | Run 2 (`180 s`) | Pool Telemetry (`PED_POOL` / `VEH_POOL`) | Interpretation |
| --- | --- | --- | --- | --- |
| **Phase A — Initial sweep (`t = 0..7 s`)** | `169.04–172.97 s` (`3.9 s`): `+600 queued` (`~153/s`), `+31 pending`, `+44 deduped`. | `425.16–431.88 s` (`6.7 s`): `+1,032 queued` (`~154/s`), `+14 pending` (all in first `0.8 s`), `+32 deduped`. | Drains pre-existing local ambient world (`ped 301–310 -> 14–20`, `veh 326–380 -> 80–94`). | Expected one-time clear of the `280 m` radius on entering Mirror. |
| **Phase B — Clean pre-wanted equilibrium (`t = 7..14 s`)** | `172.97–185.29 s` (`12.3 s`): only **`+117 queued` (`~9.5/s`)**. | `431.88–438.14 s` (`6.3 s`): only **`+80 queued` (`~12.7/s`)**, dropping to **`queued 1 local entities`** at `438.144 s`. | **`ped_pool = 14–20/600 (2–3%)`**, `veh_pool = 80–94/700 (12–13%)`. | **Suppression worked cleanly before `wanted = 2`.** |
| **Phase C — Post-`wanted = 2` local ped churn (`+2..5 s` after raise, persisting after `wanted -> 0` until exit)** | `wanted = 2` at `183.067 s`; from `185.29–198.57 s` (`13.3 s`): **`+1,802 queued` (`~135.7/s`)**, `+3 pending`, `+8 deduped`. | `wanted = 2` at `438.991 s`; `wanted = 0` at `449.556 s`; from `444.16–604.55 s` (`160.4 s`): **`+23,400 queued` (`~145.9/s`)**, **`+0 pending`**, only **`+36 deduped`**! | **`veh_pool` dropped `93 -> 63–70/700 (9–10%)`**; **`ped_pool` surged `20 -> 168–208/600 (27–33%)`**, oscillating `±15–20` peds every `250 ms`; at handover (`605.278 s`), Owner census saw **`174 eligible / 208 detected local peds`** vs only **`3 eligible / 80 detected vehicles`**! | **Confirmed live local ambient ped regeneration (`~145–155` fresh handles/s) racing the sweeper's `160/s` (`24/150 ms`) cap, leaving `~115–188` live surplus local peds in `PED_POOL` simultaneously.** |

### 3.3 How to Distinguish Local Persistence vs. Bot Duplicates — and Exact Evidence Limits

- **What current evidence proves conclusively:**
  1. **Zero bot-mirror duplication:** Bot-owned mirrors remained strictly `4/4` peds (`1/1` cop) and `2/2` vehicles across all `683/683` passive Mirror frames with `0` create failures, `0` defers, and `despawn_explicit_total` incrementing by exactly `+6` per run.
  2. **Zero local road-traffic leakage:** `veh_pool_used` declined steadily from `93` (`13%`) to `63–70` (`9–10%`) throughout the `180 s` Mirror window, and the immediate post-handover Owner census (`605.278 s`) found only `3` eligible vehicles (`80` total in pool). `DisableAmbientRoadPopulation` + `SetAllVehicleGeneratorsActiveInArea(false)` + `0.0` vehicle density held cleanly.
  3. **Confirmed local ambient ped persistence / high-rate regeneration after `wanted = 2`:** Because `queued` increased by `+23,400` in `160.4 s` (`~145.9/s`) while `deduped` increased by only `+36` and `ped_pool_used` simultaneously climbed from `20` to `168–208` (with `174` eligible peds already present `250 ms` after Mirror ended), the local engine is demonstrably spawning fresh `pop_type 1..=6` peds inside the `280 m` radius at nearly the sweeper's `160/s` ceiling, and **`~115–188` surplus local peds coexist in `PED_POOL` at steady state** despite `SetPedDensityMultiplierThisFrame(0.0)` and `SetCreateRandomCops(false)`.
  4. **Strong temporal correlation with `RaisePlayerWantedLevel(2)`:** In **both** runs, Mirror suppression converged cleanly (`ped_pool` `2–3%`, sweep rate `1–13/s`) during the `0..14 s` pre-wanted window, and the `~145/s` ped-churn loop began `2.2–5.2 s` after `RaisePlayerWantedLevel(2)` and did **not** subside when `ClearPlayerWantedLevel` restored `wanted = 0` at `t = 24.5 s`.
- **What current telemetry CANNOT quantify (honest gap list for any future diagnostic pass):**
  1. **Exact ped-vs-vehicle split inside `queued`:** `SweepTotals` aggregates vehicles, occupants, and on-foot peds into one `queued` scalar (the attribution to peds comes from `PED_POOL` climbing `20 -> 208` + `174` eligible peds at `605.278 s` while `VEH_POOL` fell `93 -> 65` + `3` eligible vehs).
  2. **Distance distribution (`< 60 m` visible vs. `60–280 m` outer ring):** Because `sweep_ambient` sorts candidates **nearest-first**, immediate camera-adjacent streets are swept first; however, without distance-bucketed sweeper counts or live human visual confirmation, telemetry alone cannot say how many of the `~115–188` surplus live peds were visible on-screen vs. churning in the `80–280 m` outer ring or beyond `280 m`.
  3. **Exact `pop_type` (`1..6`) & spawner subsystem:** Current logs do not record `pop_type` or model/cop classification of swept peds, so the exact engine spawner awakened after `RaisePlayerWantedLevel(2)` (e.g., scenario/ambient ped streamer vs. law-dispatch residue vs. script-thread state change) remains **Unverified** until a read-only breakdown by `pop_type`, distance band, and ped/veh kind is inspected.
  4. **Exact lifetime of each swept ped:** Telemetry proves handles leave `PED_POOL` quickly enough to avoid incrementing `deduped`, but does not measure per-entity dwell time (ms between spawn and destroy).

---

## 4. Overall Network/QA Verdict for `2.0.0-beta.3.1` Guest (`Mirror`) Mode

- **Network & authority layer (`coop-server` / `coop-client` / `IPC v27` / `Wire v28`):** **PASS across both `30 s` and `180 s` live runs.** Capability election, explicit `ACTION_CLAIM_SIM_OWNER(1)/(0)`, `RealPlayerPriority` recovery, `4/4` mirrored peds (`1/1` cop) + `2/2` mirrored vehicles (`683/683` samples `100%` live), `0` IPC drops, `0` crashes, `0` create failures, `0` unintended role flips, and clean `Solo` recovery all held cleanly for 3 full minutes.
- **Two actionable follow-up items surfaced (strictly documented, no production changes made):**
  1. **`bridge.rs` (`mirror-host`) wanted clear:** Emit `CMD_HEAL_CLEAR_WANTED` (`WantedReport(0, 0)`) at `t = 23.0 s` so unmodified `qa/run_free_roam_bot.py --scenario mirror-host` clears a live Secondary game's 2 stars without needing an external wrapper `heal`.
  2. **Local ambient ped regeneration after `RaisePlayerWantedLevel(2)` in Mirror mode:** Investigate why `PED_POOL` rises from `19–20` (`3%`) to `168–208` (`27–33%`) and saturates the `24/150 ms` ambient sweeper (`~146/s`, `~24,612` destroys in `180 s`, `174` eligible local peds present at handover) immediately after a wanted cycle, and consider resetting per-Mirror-window sweep stats (or logging both window + session counters split by ped/veh and distance band) so diagnostics never conflate cumulative counts with simultaneous entities.
