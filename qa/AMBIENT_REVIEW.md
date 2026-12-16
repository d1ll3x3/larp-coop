# Ambient Sweeper & Ped Pool Audit (`2.0.0-alpha.56` Session vs. `2.0.0-alpha.57`)

Read-only forensic audit and pure offline reproduction of two anomalies observed in the Dec 15 `2.0.0-alpha.56` live free-roam session (`~18:58–19:03`):
1. **Ambient sweeper:** `1,609` reported removals across `~18.3 s` during a `16 s` Mirror (`sim-owner`) window plus `3.5 s` restore lag.
2. **Ped pool warning:** `ped=546/600 (limit 600) [POOL_WARN]` (`91%` of engine ceiling) in both the `2.0 m` periodic and `3.6 m` final health reports.

> **Audit constraints honored:** Zero production source files were modified, zero `2.0.0-alpha.57` distribution binaries were rebuilt or invalidated (`9/9` `dist/PACKAGES-SHA256SUMS.txt` verified `OK`), and no game, save, or live process was launched. All pure reproductions live exclusively in `crates/larp-coop-dll/tests/ambient_audit.rs`.

---

## 1. Executive Verdict

- **Mitigated in `2.0.0-alpha.57`?** **No.** `alpha.57` hardened on-foot movement/vehicle-exit (`walk.rs`, `loco.rs`, `ped_anim.rs`, `win/game.rs` movement paths), save-sync safety (`save_sync.rs`, `mod_files.rs`), and QA tooling. Phase 4 ambient suppression, sweeping, and pool telemetry (`pool.rs`, `health.rs`, `shield.rs`, `win/world.rs`, `win/rt.rs`) are unchanged from `alpha.56`.
- **What `1,609` actually measures:** `WorldPop::swept_total` counts **unverified removal attempts**, not confirmed unique entity deletions (`win/world.rs:592, 598, 633, 639`). Because `rt::destroy` (`win/rt.rs:876-935`) returns `()` silently when an entity is already pending destruction or lacks a destroy component, and `sweep_ambient` keeps no per-entity cooldown, deferred or stubborn entities are re-counted on every `150 ms` pass. Compounding this, the `280 m` sweep radius extends `60 m` beyond the worst-case generator suppression margin (`300 m - 80 m = 220 m`), and `AmbientSuppressionGate`'s `3.5 s` release dwell kept `sweep_ambient` running for `~22` passes (`~208+` counted removals) **after** ownership had already returned to Owner.
- **What `546/600 [POOL_WARN]` actually means:** It was **not** caused by Mirror mode or stand-in leaks. The peak occurred in the first `2.0 m` (`t = 23.7..143.7 s`) during solo/Owner free roam (after a waypoint teleport into a dense zone) with only 1 stand-in and 0 mirrored entities. Because `SessionHealth` latches only a monotonic high-water mark with no current (`cur`) ped/veh readout, `[POOL_WARN]` stayed set permanently — even though successful stand-in (`< 80%`) and Mirror (`4/4` vehs, `8/8` peds, requiring `< 75%`) spawns prove live occupancy dropped below `450/600` (`< 75%`). However, Owner's `owner_ped_density_multiplier` never throttles to `0.0` (`0.50` at `11/12`, `0.20` at `12/12`) and ignores `ped_pool_pct`, leaving dense zones free to push toward the `600`-ped ceiling.
- **Does this require an architectural redesign?** **No.** Every confirmed defect can be fixed with a small, bounded, Tier 1/2 surgical patch (Option A below) without replacing the native density + sweeper architecture or adding Tier 3 spawner hooks.

---

## 2. Forensic Audit of the Dec 15 `alpha.56` Telemetry

### 2.1 Sweeper Timeline: Attempts vs. Unique Entities vs. Per-Tick Cost

In the Dec 15 session (`~37.5 Hz` script thread = `26.67 ms/tick`), `ambient_sweep_due` (`AMBIENT_SWEEP_EVERY_MS = 150.0`) fires every `~6` ticks (`~160 ms`, `~6.25 passes/s`). Over `187.684 s .. 207.201 s` (`19.52 s` total suppression), `sweep_ambient` executed `~115–123` passes and logged `17` milestone lines (`before == 0` or crossing each multiple of `100`):

| Phase in Dec 15 Log | Window (`t` in s) | Counted Removals (`swept_total`) | Avg / Pass | Local Speed `v` | Interpretation |
| --- | --- | --- | --- | --- | --- |
| Mirror start + initial drain | `187.686 .. 189.657` (`2.0 s`) | `24 -> 308` (`+308`) | `23–24 / pass` | `0.0–0.6 m/s` | Initial clear of pre-existing `280 m` world (`budget = 24` saturated) |
| Stationary mid-window | `190.850 .. 194.790` (`5.1 s`) | `409 -> 707` (`+399`) | `10–14 / pass` | `0.0–0.1 m/s` | Sustained non-zero floor even while standing still |
| Short walk burst (~5 m) | `195.795 .. 199.271` (`4.5 s`) | `822 -> 1,213` (`+506`) | `17–24 / pass` | `1.4–2.1 m/s` | Surge back to budget cap `24` as player shifts position/frustum |
| Stationary pre-handoff | `200.496 .. 202.220` (`3.0 s`) | `1,310 -> 1,401` (`+188`) | `8–13 / pass` | `0.0–0.3 m/s` | Floor drops to `8–12 / pass` |
| **Post-Owner-return dwell** | `203.692 .. 205.940` (`2.2 s` logged; held until `207.201`) | `1,502 -> 1,609` (`+208+`) | `9–14 / pass` | `0.0 -> 2.1 m/s` | **Owner already active (`police restored` at `203.692 s`), yet sweeper kept firing until `207.201 s` (`+3.509 s`)** |

**Distinguishing the three metrics:**
1. **Accumulated attempts (`1,609`):** Unconditional increment of `removed += 1` (`win/world.rs:592, 598, 633`) before confirming whether `rt::destroy` enqueued a fresh destroy or returned early.
2. **Unique entities (honest boundary):** The `alpha.56` log did not record unique handles, `rt::destroy` skip reasons, or `pop_type` breakdown, so the exact live ratio of re-counted handles vs. freshly spawned entities is **Unverified in the old log**. However, our pure reproduction proves:
   - A static `350`-entity pre-existing world with immediate destruction drains in `~2.4 s` (`15` passes) and **never** exceeds `350` (Regime A).
   - Just `12` stubborn/un-deletable entities (`SilentNoOp`) inflate `swept_total` to **`1,476` attempts** across `123` passes while freeing **`0`** entities (Regime B).
   - Deferred destruction (`~320 ms` across 2 passes) combined with modest outer-ring ambient replenishment (`225..270 m`, outside the `300 - 80 = 220 m` worst-case generator box) and `3.5 s` post-owner-return sweeping reproduces the exact waveform (`1,664` attempts for `836` unique entities, including `176+` post-owner-return attempts; Regime C).
3. **Per-tick / per-pass cost:** On every `150 ms` pass, `sweep_ambient` iterates the entire `VEHICLE_POOL` (`~371` active records) and `PED_POOL` (`~546` active records), allocating two slot-bitmap `Vec`s (`5.2 KB`) and calling `rt::script_id(rec)` + `exists(id)` + `coords(id)` **before** checking `d > 280 m`.
   - Even after the `280 m` area is completely empty, scanning `567` distant entities beyond `280 m` still executes **`~1,737` FFI calls per pass** (`~2,750–3,200` on a full pool) and allocates global script handles in `SCRIPT_REF_POOL` (contributing directly to `ref_pool=57%`).
   - Pre-filtering by packed `[record + ENTITY_POS]` (the exact read-only technique already verified in `win/rt.rs::each_object`) drops average sweep cost from **`1,737` to `50` FFI calls/pass (`>34×` reduction)** and `0` FFI calls/pass once clear.

### 2.2 Ped Pool Peak (`546/600 [POOL_WARN]`) & Script Vehicles (`7 -> 11`)

- **Timing proof:** Both `health [periodic 2.0m]` (`t = 143.696 s`, `44 s` **before** Mirror mode began) and `health [final 3.6m]` (`t = 238.001 s`) reported the exact same peaks: `veh=371/700`, `ped=546/600 (limit 600)`, `ref_pool=57%`, `frag=4%`. During `t = 23.7..143.7 s`, Player `#1` was Solo (`60 s`, `100%` native density, including a waypoint teleport at `t = 55.2 s`) and then Owner (`60 s`, `PopProfile::Light`), with only `1` live stand-in and `0` mirrored entities.
- **Threshold proof that live occupancy recovered:** `TestBot` spawned cleanly at `t = 83.2 s` and `t = 97.3 s` (requiring `shield::pool_allows_spawn` `< 80% = 480/600`), and Mirror spawned `4/4` vehicles + `8/8` peds via cache-miss at `t = 188.4..203.4 s` (requiring `HealthGate::allows_new_spawn` `< 75% = 450/600`). Thus live ped occupancy was `< 450/600` during Mirror spawning, and `[POOL_WARN]` remained set only because `SessionHealth` tracks monotonic peaks without reporting `ped_cur` / `veh_cur`.
- **Why `script_veh` rose `7 -> 11` (`+4`):** When Mirror ended at `t = 203.7 s`, `release_mirror_veh` parked the `4` mirrored vehicles (`SetEntityAsMissionEntity` set on spawn) in `EntityRecyclePool` (`DORMANT_TTL_MS = 45 s`). Because the session ended `34.3 s` later (`238.0 s`) while pools were below `POP_EVICT_EARLY_PCT (65%)`, those `4` dormant vehicles had not yet hit TTL (`7 + 4 = 11`).
- **Real Owner-side pressure gap:** On Owner (`PopProfile::Light`, `cap_peds = 12`, `foot_quota = 6`), `owner_density_multiplier(6, 6)` throttles vehicles to `0.0`, but `owner_ped_density_multiplier` stays at **`0.50`** (`11/12` on-foot) and **`0.20`** (`12/12`), **never `0.0`**, and receives no `ped_pool_pct` feedback. In dense urban/beach areas, Owner keeps allowing native ped spawns even when `PED_POOL` is near `80–91%`.

---

## 3. Protection Thresholds, Player Priority, Shared Vehicles & Restore Lag Audit

### 3.1 Entity Protection Matrix (`sweep_ambient` vs. `sweep_owner_surplus`)

| Entity Class | Current Status in `sweep_ambient` | Verified Finding |
| --- | --- | --- |
| Local player (`me`), remote stand-ins (`protected_peds`), `IsPedAPlayer` | **Preserved** | Safe (`world.rs:523, 573-574, 605, 621`). |
| Shared vehicles (`bound_entities` = owned + proxy `Here`), `local_veh`, `entering_veh`, `last_local_veh` | **Preserved** | Safe via `self.hands_off` (`world.rs:531-532, 752-753`). |
| Vehicle occupied by local player, stand-in, or mirrored ped | **Preserved** | Safe (`world.rs:573-579` sets `keep = true`). |
| Mirrored vehicles/peds (`Stage::Here`), dormant recycle pool (`pool.is_dormant`) | **Preserved** | Safe (`world.rs:523, 533-534, 605`). |
| Pending shared/mirror vehicle asks (`pending_vehicle_asks` + `Asking`) | **Mostly preserved** | Safe within `15 m` + exact model (`AMBIENT_SWEEP_ASK_GUARD_M`); minor risk only if road-snap shifts spawn `> 15 m`. |
| **Mission / story vehicle + permanent story NPC near an orphaned mirror ask** | **VULNERABLE (Bug #1)** | `is_orphan_ask` (`world.rs:548-579`, `< 18 m`, `< 6 s`, matching model) **bypasses `is_ambient_population`, `in_mission && IsEntityAMissionEntity`, AND occupant `is_ambient_population`**, allowing deletion of `pop_type = 8` mission vehicles and `pop_type = 7` story NPCs even during an active story mission. |
| **Owner-published vehicles/peds & restored local cops during `3.5 s` Owner-return dwell** | **VULNERABLE (Bug #2)** | After Mirror -> Owner (`t = 203.692 s`), Mirror releases and Owner scanning + native police restore at `0 ms`, while `AmbientSuppressionGate` keeps `sweep_ambient` firing for `3,500 ms` without excluding `owner_published_vehs`, `owner_published_peds`, or newly spawned `pop_type 1..=6` cops. |
| **Un-deletable ambient entities hit by `SetEntityAsMissionEntity` before `rt::destroy`** | **LEAK RISK (Bug #3)** | `sweep_ambient` (`world.rs:589, 595, 630`) and `sweep_owner_surplus` (`world.rs:1094, 1099`) unconditionally call `SetEntityAsMissionEntity(true, true)` before void `rt::destroy`. If `rt::destroy` returns early (null destroy comp / unsupported route / already flagged), the entity stays permanently pinned as a mission entity (unable to despawn naturally and counting toward `ENGINE_SCRIPT_VEH_CAP = 100`). |
| Parked original protagonist (`role_switch.parked_orig()`) & `dedup` companion | **Indirectly preserved** | Omitted from `protected_peds` (`win/game.rs:5696-5697`); protected only by `pop_type == 7` or `PARK_Z = 1800 m`. A custom-swapped ambient NPC (`pop_type 1..=6`) parked near ground has no explicit guard. |
| Ambient non-human wildlife (`!IsPedHuman`) | **Swept on Mirror** | `scan_owner_world` skips `!IsPedHuman`, while `sweep_ambient` sweeps them if `pop_type 1..=6`. |
| Proximity / visual pop-out guard & outer ring | **Asymmetric** | `sweep_ambient` sweeps nearest-first from `0 m` to `280 m` (vs. `OWNER_SURPLUS_MIN_DIST_M = 35 m` farthest-first on Owner), and `GEN_SUPPRESS_RADIUS_M (300 m) - GEN_SUPPRESS_RECENTER_M (80 m) = 220 m < 280 m` leaves a `60 m` outer ring where generators remain active while the sweeper chases them. |

### 3.2 Density Restoration Timing (`3.5 s` Dwell Audit)

`AMBIENT_TRANSITION_HOLD_MS = 3_500.0` (`pool.rs:128`) was added to prevent `128 m` cell-seam crossings from flashing local traffic (`DECISIONS.md`). However, **coupling the active sweeper to that same `3.5 s` release dwell is broken** because:
1. `world.rs:798-813` releases all mirrored vehicles/peds at **`0 ms`** the instant `is_owner` becomes `true`.
2. `world.rs:799` restores native police dispatch at **`0 ms`**.
3. `world.rs:823-835` starts `scan_owner_world` at **`0 ms`**.
4. Yet `AmbientSuppressionGate` keeps `road_pop_disabled = true`, overrides `owner_density_cap` to `(0.0, 0.0)`, and fires `sweep_ambient` `~22` more times for **`3,500 ms`** — leaving the player in an empty ghost town for `3.5 s` while deleting whatever Owner/police try to spawn.

Decoupling them — stopping `sweep_ambient` immediately (`0 ms`) whenever `!want_suppress`, and reducing density/generator release dwell to `~750–1,000 ms` (or `0 ms` on explicit Owner promotion, keeping `1,000 ms` only for rapid cell-seam jitter) — eliminates both the post-return sweeps and the `3.5 s` ghost-town delay without regressing seam stability.

---

## 4. Pure Offline Reproduction Evidence

Executed via `cargo test --locked --offline -p larp-coop-dll --test ambient_audit -- --nocapture` and `cargo clippy --locked --offline -p larp-coop-dll --test ambient_audit -- -D warnings` (**5 passed, 0 failed, 0 warnings**; `9/9` `dist/PACKAGES-SHA256SUMS.txt` verified `OK`):

| Pure Test (`crates/larp-coop-dll/tests/ambient_audit.rs`) | Verified Quantitative Result |
| --- | --- |
| `repro_dec15_sweeper_attempts_vs_unique_entities_and_per_tick_cost` | **Regime A** (350 immediate entities + 567 distant): `123` passes, `350` attempts == `350` unique; current scan averages **`1,737` FFI calls/pass** vs **`50` FFI calls/pass** with packed-position prefilter (**`34.7×` lower**). **Regime B** (12 `SilentNoOp` entities): **`1,476` counted attempts**, **`0` confirmed destroys**, **`12` unique handles**, **`1,476` mission-flag leaks**. **Regime C** (deferred 2-pass delete + outer-ring respawn + `3.5 s` dwell): **`1,664` attempts** vs **`836` unique** (`828` freed), **`176` post-owner-return attempts**. |
| `repro_post_ownership_return_3_5s_sweeper_tug_of_war` | Exact `3,500 ms` restore delay (`3,520 ms` at `37.5 Hz` grid, matching Dec 15 `203.692 -> 207.201 s = 3.509 s`) with **`22` sweeper passes** firing after local cops and Owner branch already resumed. |
| `repro_protection_audit_preserved_vs_vulnerable_entities` | Confirmed all player, stand-in, shared-vehicle (`hands_off`), mirrored, dormant, and pending-ask (`< 15 m`) entities survive; reproduced `is_orphan_ask` deleting a `pop_type = 8` mission vehicle + `pop_type = 7` story occupant even while `in_mission = true`, plus Owner-published vehicle deletion during release dwell. |
| `repro_ped_pool_546_600_peak_latch_and_health_gate_thresholds` | Confirmed single `546/600` (`91%`) spike permanently latches `[POOL_WARN]` despite live drop to `300/600` (`50%`); confirmed `75%` / `80%` gates prove live drop `< 450/600` during Mirror spawning; confirmed `4` dormant vehicles (`34.3 s < 45 s` TTL) explain `script_veh 7 -> 11`; confirmed `owner_ped_density_multiplier` stays `0.50` (`11/12`) / `0.20` (`12/12`). |
| `repro_recommended_minimal_mitigation_before_vs_after` | On the identical mixed free-roam fixture: **Before:** `1,678` attempts, `264` post-owner sweeps, `1,476` mission-flag leaks, mission vehicle + story NPC destroyed. **After (Option A):** **`40` confirmed destroys** (exact ambient count within `200 m`), **`0` post-owner sweeps**, **`0` mission-flag leaks**, mission vehicle & story NPC preserved, stubborn handles cleanly rate-limited (`132` no-op skips with cooldown). |

---

## 5. Architecture Options, Trade-Offs & Kill Criteria (Pre-Design Brief)

### Option Comparison

| Criterion | **Option A — Minimal Surgical Hardening (Recommended)** | **Option B — Telemetry-Only First** | **Option C — Tier 3 Native Spawner Hooks (Redesign)** |
| --- | --- | --- | --- |
| **Scope** | Targeted Tier 1/2 edits in `pool.rs`, `health.rs`, `win/world.rs`, `win/rt.rs`, `win/game.rs` (post-`alpha.57` round). | Log-only split (`attempted`/`queued`/`skipped`/`unique` + `ped_cur`/`veh_cur`) before changing behavior. | Inline hooks on engine ambient/scenario/ped spawner functions to suppress creation at source without sweeping. |
| **Native fidelity** | **High:** preserves all engine systems, physics, scenarios, cloth, and police dispatch; eliminates `3.5 s` ghost-town lag and protects story/Owner entities. | **Unchanged:** retains `3.5 s` tug-of-war, `is_orphan_ask` bug, and `1,737` FFI calls/pass until a second build. | **Medium-High if perfect**, but high risk of breaking mission scripts, interior populations, or story encounters that share spawner paths. |
| **Engine coupling / fragility** | **Very low:** reuses already-verified `ENTITY_POS` packed-position decode, `VehDestroyComp`/`PedDestroyComp` checks, and native multipliers. | **Minimal.** | **Very high (Tier 3):** requires reverse-engineering and hooking multiple undocumented spawner routines in build `1.0.2.1`. |
| **WAN & scale resilience** | **High:** cuts script-thread scan cost `>30×`, relieves `SCRIPT_REF_POOL`, caps Owner ped pressure near `75%`, scales cleanly across `20–100 Hz` and `150–250 ms` RTT. | **Unchanged.** | Fragile across edge cases (teleports, interiors, missions, density transitions). |
| **Rollback cost** | **Trivial:** small isolated constants and pure-logic helpers; every change unit-tested and trivially revertible. | **Trivial.** | **High:** inline hook teardown, thread suspension, and subtle engine state interactions. |

### Recommended Plan (Option A — Minimal Concrete Changes for Next Round, After `alpha.57` Live Check)
1. **Decouple sweeping from density dwell (`pool.rs`, `win/world.rs`):**
   - Run `sweep_ambient` **only** while `want_suppress` is `true` (stops at `0 ms` the moment Owner returns; never fights `scan_owner_world` or restored cops).
   - Reduce density/generator release dwell (`AMBIENT_TRANSITION_HOLD_MS`) from `3,500 ms` to `1,000 ms` (or release immediately on explicit Owner transition while retaining `1,000 ms` hysteresis on rapid cell-seam flickers).
2. **Accurate destroy outcome, leak prevention & per-entity cooldown (`win/rt.rs`, `win/world.rs`):**
   - Pre-check destroy eligibility (`destroy_route`, `VehDestroyComp`/`PedDestroyComp` presence, and pending-destroy bits `0x1` / `0x3`) **before** calling `SetEntityAsMissionEntity` so un-deletable entities are never pinned as mission entities.
   - Return a structured `DestroyOutcome` (`Queued`, `AlreadyPending`, `Skipped`) from `rt::destroy`, count only `Queued` toward `swept_total`, log `queued` vs. `skipped` separately, and keep a bounded `1,500 ms` per-entity cooldown (`recently_swept`) so deferred deletes never re-consume budget or inflate counts.
3. **Align sweep radius, cadence & packed-position prefilter (`pool.rs`, `win/world.rs`, `win/rt.rs`):**
   - Reduce `AMBIENT_SWEEP_RANGE_M` from `280 m` to **`200 m`** (strictly inside `GEN_SUPPRESS_RADIUS_M - GEN_SUPPRESS_RECENTER_M = 220 m` and aligned with `MIRROR_DESPAWN_RANGE_M = 195 m`).
   - Adapt cadence: `150 ms` while `removed > 0` during initial drain, relaxing to `500 ms` once the `200 m` bubble is clear.
   - Decode `[record + ENTITY_POS]` read-only inside `each_vehicle` / `each_ped` (matching `rt::each_object`) to reject entities `> 200 m` **before** calling `rt::script_id`, cutting FFI calls/pass by `>30×` and reducing `SCRIPT_REF_POOL` pressure.
4. **Close verified entity protection gaps (`win/world.rs`, `win/game.rs`):**
   - Restrict `is_orphan_ask` so it **never** bypasses `in_mission && IsEntityAMissionEntity` or non-ambient (`pop_type >= 7`) occupants.
   - Include `g.role_switch.parked_orig()` (and active `dedup` companion when live) in `protected_peds`, and guard `owner_published_vehs` / `owner_published_peds` inside `sweep_ambient` as defense-in-depth.
5. **Pool observability & Owner pressure cap (`health.rs`, `pool.rs`):**
   - Report both `peak` and `cur` for `ped` and `veh` pools in `SessionHealth::format_report` (matching `script_veh=peak/100(cur X)`).
   - Add a pressure guard to `owner_ped_density_multiplier`: return `0.0` when `ped_pool_pct >= 75%` (matching `POP_WATERMARK_HALT_PCT`) so Owner stops feeding ambient ped spawns near the `600`-ped ceiling while keeping lively sidewalks below `75%`.

### Explicit Kill Criteria & Rejection Rules
- **Reject Option C (Tier 3 spawner hooks) unless:** after Option A is validated live, confirmed unique Mirror ambient spawns inside `200 m` still exceed **`> 5` unique entities/sec** continuously while stationary with `hold_zero_density(0.0)` and `DisableAmbientRoadPopulation` active — AND even then, require binary verification of which specific engine spawner (road, scenario cluster, or wildlife) ignores the native multipliers before considering any hook.
- **Stop / roll back Option A immediately if in live testing:**
  1. Unmirrored local ambient cars or pedestrians visibly double beside mirrored traffic inside `195 m` (`mirror-host` leaks),
  2. Reducing release dwell causes visible ambient traffic popping/flickering when crossing `128 m` cell seams,
  3. Packed-position prefiltering (`[record + ENTITY_POS]`) returns invalid/zero coordinates on any vehicle or ped archetype (must validate coordinate match against `coords(id)` first on build `1.0.2.1`), or
  4. Owner sidewalks go visibly empty while `ped_pool_pct < 75%`.

---

## 6. Implemented Localized Option A Hardening & Offline Verification Record

Following user approval, the code-backed, zero-speculation subset of Option A has been implemented locally in `crates/larp-coop-dll` (preserving all prior work, with **zero new offsets, zero speculative timers or radii, zero new hooks, zero version bumps, and zero live visual QA claimed**).

### 6.1 Concrete Changes Implemented
1. **Verified destroy readiness & accurate queued-vs-skipped accounting (`src/pool.rs`, `src/win/rt.rs`, `src/win/world.rs`):**
   - Added read-only `rt::entity_number`, `rt::destroy_readiness -> DestroyReadiness` (`Ready`, `AlreadyPending`, `NotDestroyable`), and `rt::destroy_checked -> DestroyOutcome` (`Queued`, `AlreadyPending`, `NotDestroyable`) using only existing verified build `1.0.2.1` metadata (`ENTITY_NUMBER`, `VEH_DESTROY_FLAG_OFF`, `PED_DESTROY_FLAG_OFF`, `VehDestroyComp`, `PedDestroyComp`, `Destroy`, `DestroyPed`).
   - Both `sweep_ambient` and `sweep_owner_surplus` now pre-check `destroy_readiness` **before** calling `SetEntityAsMissionEntity`, preventing un-deletable or already-pending entities from ever being pinned as mission entities or leaking into the `100`-script-vehicle cap.
   - `SweepTotals` and milestone logging now report `queued`, `pending`, `unremovable`, and `deduped` separately instead of an unverified attempt counter.
2. **Presence-pruned deduplication eliminating redundant sweep attempts (`src/pool.rs`, `src/win/world.rs`):**
   - Added `AmbientSweepTracker` keyed by `(record_ptr, entity_num)` (bounded at `SWEEP_TRACKER_CAP = 2048`, pruned automatically when an entity leaves its scanned pool and reset on suppression off/disconnect).
   - Already-handled live records are intercepted in O(1) at the top of `each_vehicle` / `each_ped` **before** `rt::script_id`, `exists`, `coords`, seat scans, or `SetEntityAsMissionEntity`, while safely detecting slot reuse whenever `entity_num` changes and avoiding premature ped pruning if vehicles saturate a pass budget.
3. **Hardened entity protection policies (`src/pool.rs`, `src/win/world.rs`, `src/win/game.rs`):**
   - Extracted pure `can_sweep_ambient_vehicle`, `can_sweep_ambient_occupant`, and `can_sweep_ambient_ped`.
   - Closed the `is_orphan_ask` bypass: orphaned async `VehicleAsk` reaping now applies **only** to empty `pop_type == 8` shells outside missions (`!in_mission && pop_type == 8 && !has_any_occupant`), never bypassing active mission entities, `pop_type == 7` permanent story vehicles, or occupant checks.
   - Protected vehicles carrying a `NotDestroyable` occupant from being swept underneath the occupant, added `owner_published_vehs` / `owner_published_peds` defense-in-depth guards to `sweep_ambient`, and explicitly added `role_switch.parked_orig()` and `dedup.parked()` to `protected_peds`.
4. **Aligned Owner-return transition without speculative timers (`src/pool.rs`, `src/win/world.rs`):**
   - Added `should_run_ambient_sweep(suppress, want_suppress, in_cutscene)` so active sweeping stops at **`0 ms`** whenever `!want_suppress` (Owner / Solo), eliminating post-owner-return sweeping during any dwell.
   - Added `is_same_cell_owner_promotion` + `AmbientSuppressionGate::step_with_release`: when promoted `Mirror -> Owner` on the **exact same shared cell** (where the server already enforced ownership dwell and local mirrors release immediately), road population and density restore at **`0 ms`** while cross-cell `128 m` seam crossings retain the existing `AMBIENT_TRANSITION_HOLD_MS` (`3,500 ms`) debounce without running the sweeper.
5. **Live-vs-peak pool observability & Owner ped pressure throttle (`src/health.rs`, `src/pool.rs`, `src/win/world.rs`):**
   - Added `veh_pool_cur`, `ped_pool_cur`, `ref_pool_cur_pct`, and `SessionHealth::currently_near_entity_ceiling()`. Health lines now log both peak and current values (`veh=peak/cap(cur X)`, `ped=peak/cap(cur X,limit 600)`, `ref_pool=peak%(cur X%)`) and distinguish active ceiling pressure (`[POOL_WARN]`) from recovered historical peaks (`[POOL_WARN_PEAK]`).
   - Added `owner_ped_density_with_pressure`, reusing only existing verified watermarks (`POP_EVICT_EARLY_PCT = 65%` -> cap `0.20`, `POP_WATERMARK_HALT_PCT = 75%` -> `0.0`; unchanged below `65%`).

### 6.2 Deliberately Deferred (Not Guessed Offline)
- **No new offsets:** `[record + ENTITY_POS]` packed-position prefiltering on `VEHICLE_POOL`/`PED_POOL` remains **Unverified / Deferred** until verified against vehicle/ped record layouts in build `1.0.2.1`.
- **No speculative radii or timers:** `AMBIENT_SWEEP_RANGE_M` (`280 m`), `AMBIENT_SWEEP_EVERY_MS` (`150 ms`), and `AMBIENT_TRANSITION_HOLD_MS` (`3,500 ms` on cross-cell seams) remain unchanged.
- **No repackaging yet:** `dist/` still contains the earlier `2.0.0-alpha.57` archives until a fresh local package build is requested.

### 6.3 Offline Verification Results (All Passing)
- `cargo test --locked --offline -p larp-coop-dll` -> **`285 passed; 0 failed`** (`278` unit tests including new `pool.rs` & `health.rs` tests + `4` `tests/ambient_audit.rs` protection/dedup/perf/owner-transition/pool-health tests + `3` `tests/phase4.rs`).
  - Stress regression (`tests/ambient_audit.rs::performance_and_dedup_regression_eliminates_redundant_attempts_and_mission_leaks`): `101` passes over a `16 s` Mirror + same-cell Owner handoff with `160` deferred entities + `16` `NotDestroyable` + `16` `AlreadyPending` -> **`160` queued == `160` attempted == `160` freed**, **`0` mission-entity leaks**, **`3,340` redundant per-pass inspections intercepted before FFI**, average **`31` FFI calls/pass**, **`0` post-owner sweeps**, **`18.7 ms` (same-tick) Owner restore**.
- `cargo clippy --locked --offline -p larp-coop-dll --all-targets -- -D warnings` -> **0 warnings**.
- `MSVC_SYSROOT=<msvc-sysroot> cargo clippy --locked --offline --target x86_64-pc-windows-msvc -p larp-coop-dll --all-targets -- -D warnings` -> **0 warnings**.
- `MSVC_SYSROOT=<msvc-sysroot> cargo check --locked --offline --target x86_64-pc-windows-msvc -p larp-coop-dll --all-targets` -> **PASS (0 warnings)**.

### 6.4 Remaining Items Requiring Live In-Game Visual & Runtime Validation
1. **Real Mirror sweeper breakdown (`queued` vs. `pending` vs. `unremovable` vs. `deduped`):** Confirm in `larp-coop.log` during `mirror-host` / `sim-owner` how many genuinely unique entities still spawn inside `280 m` while stationary (and whether `unremovable` or `pending` explains the Dec 15 count).
2. **Visual Owner-return smoothness & seam stability:** Confirm immediate local traffic/ped restoration with no `3.5 s` ghost-town gap on same-cell `Mirror -> Owner` handoffs, and no ambient pop/flicker across `128 m` cell-seam crossings.
3. **Dense-area Owner sidewalks & live-vs-peak pool telemetry:** Verify `ped=peak/600(cur X,limit 600)` and `[POOL_WARN]` vs. `[POOL_WARN_PEAK]` in dense areas, confirming sidewalks remain lively below `65%` and ped pool occupancy stays controlled near `75%`.
4. **Protection & native task integrity in live play:** Confirm genuine empty late `VehicleAsk` arrivals are still cleaned up without affecting mission/story/occupied vehicles, custom character swaps, or native locomotion/vehicle tasks.
