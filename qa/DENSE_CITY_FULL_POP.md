# Beta.4 Dense-City `Full` Population Strategy, Implementation & Offline Benchmarks

**Scope:** Viable engine-first dense-city strategy for `PopProfile::Full` addressing late vehicle materialization, face-pop spawns, `VEHICLE_SCRIPT_COUNT = 80/100` (`44` usable mirror slots) pressure, fast oncoming traffic, verifiable distance/age/inability metrics, and Mirror wildlife preservation — strictly without raising engine limits, without assuming the server simulates the city, without wire v29 / IPC v28 / version changes, and without overlapping `win/game.rs` or persistence files.

---

## 1. Physical Scope & Budget Reality (Why "Pre-Sync the Whole City" Is Not Viable)

1. **Client-Authoritative Engine Streaming Bubble:** The dedicated server does not run a world simulation. Only the Cell Owner's game engine streams ambient traffic and pedestrians around live player anchors (`~145–200 m`). Entities outside the Owner's real streaming bubble do not exist to replicate.
2. **Hard Engine Ceilings (Strictly Preserved — Zero Relaxations):**
   - `VEHICLE_SCRIPT_COUNT <= 80 / 100` free roam (`70 / 100` in mission; `20`–`30` slots reserved for shared player vehicles, scripts, and mission props).
   - `PENDING_VEH_GUARD = 60 / 100`; `MAX_CONCURRENT_MIRROR_ASKS = 6`.
   - `PED_POOL < 75%` (`600` cap), `VEHICLE_POOL < 75%` (`~700` cap), `SCRIPT_EXT_RESERVE_MIRROR = 48`.
   - `MAX_INFLIGHT_MODELS = 2` globally across the DLL (compile-time asserted in `full_pop.rs`).
   - `POP_DESTROY_MIN_MS = 250 ms` (`<= 4 destroys/s`).
3. **Why Blindly Expanding the Radial Circle Makes Dense Cities Worse:**
   - Downtown already places `114–160` vehicles inside `145–170 m`, competing for `~44–70` physical mirror script slots (after subtracting `10–36` non-mirror script vehicles).
   - Doubling the circle radially (`2x` radius = `4x` area) admits `~400+` parked cars for the **exact same `44–70` physical slots**, worsening bandwidth contention, `sc_cap` starvation, and eviction churn.

---

## 2. Implemented Viable Strategy for `Full`

| Component | Module(s) | Behavior & Safety Guarantees |
| :--- | :--- | :--- |
| **Vehicle-First Paced Eviction** | `crates/larp-coop-dll/src/pool.rs` | `EntityRecyclePool::poll_next_destroy` drains queued retired vehicles ahead of queued retired peds (preserving strict FIFO within each class and strict `250 ms` pacing) and exposes `pending_veh_evictions()`. Frees scarce `VEHICLE_SCRIPT_COUNT` slots in `250 ms` instead of `5–15 s` behind 25+ retired peds. |
| **Bounded Velocity Corridor Anticipation** | `crates/larp-coop-dll/src/full_pop.rs`, `crates/coop-server/src/zones.rs`, `crates/coop-server/src/server.rs`, `crates/larp-coop-dll/src/win/world.rs` | When moving `>= 4 m/s`, projects a bounded forward lead anchor (`pos + vel_xy * 2.0 s`, clamped `<= 40 m`). Admits **moving/police/mission vehicles** (and their linked drivers on the server) up to `185 m` ahead (`5 m` hysteresis below `SCOPE_EXIT_DIST_M = 190 m`), giving `~40 m` (`~1.0–1.5 s`) earlier detection along the travel corridor while keeping stationary parked ambient cars strictly within `145–150 m` (zero rear/side bloat). |
| **Approach-Vector & Forward-Cone Urgency** | `crates/coop-server/src/zones.rs`, `crates/larp-coop-dll/src/full_pop.rs`, `crates/larp-coop-dll/src/win/world.rs` | Scores vehicles by horizontal closing speed (`closing_mps`) and forward-cone alignment (`forward_dot`). Fast oncoming traffic (`closing >= 10 m/s` inside `115 m`) promotes to `Tier0` (10 Hz) on the server and sorts ahead of rear parked cars (`-55 m` max approach bonus, `-12 m` forward bonus, `+30 m` rear-parked deferral) on Mirror. |
| **Distant Model Preloader** | `crates/larp-coop-dll/src/full_pop.rs` (`ModelPreloadPlanner`), `crates/larp-coop-dll/src/win/world.rs` | Pre-requests upcoming distinct vehicle models while cars are queued behind `sc_cap` or approaching along the corridor. Runs **at most 1** preload `RequestModel` strictly when `active_loading_models == 0` (leaving the 2nd slot of `MAX_INFLIGHT_MODELS = 2` unconditionally free), caps warm holds at `MAX_PRELOADED_VEH_MODELS = 6` (`12 s` TTL / `4 s` absent release), and releases everything immediately when allocator fragmentation `>= 50%`, in cutscenes, or on role change/disconnect. |
| **Anti-Cascade Safe Hysteresis Rotation** | `crates/larp-coop-dll/src/full_pop.rs` (`HeadroomDemoteGate`), `crates/larp-coop-dll/src/win/world.rs` | Strictly gated on `pending_veh_evictions == 0` and `HEADROOM_DEMOTE_COOLDOWN_MS = 350 ms` (eliminating the `60 Hz` `61 -> 44` eviction cascade). Enforces `3 s` residency dwell on parked cars and `4 s` on receding traffic (zero spawn/despawn flicker). **Never** demotes `Mission`, `Police`, `promoted`/shared, or occupied (`has_seated_peds`) vehicles. Prefers far parked cars **behind** travel direction (`>= 65 m`) over far parked cars (`>= 80 m`), with a strict Tier-B fallback for far empty receding `ActiveTraffic >= 110 m` only when urgent closer/approaching traffic (`>= 40 m` gain) or Police/Mission is starved at `sc_cap`. |
| **Anti-Face-Pop Clearance Guard** | `crates/larp-coop-dll/src/full_pop.rs` (`should_defer_face_pop`), `crates/larp-coop-dll/src/win/world.rs` | Exempts `Owner -> Mirror` in-place adoption grace (`in_adopt_grace`). Blocks direct physical overlap (`< 6.5 m`) for **all** new spawns (including Police/Mission), blocks late moving ambient spawns inside `16 m` (and `28 m` inside the `45°` nose cone of a viewer moving `>= 8 m/s`), and blocks parked ambient obstacles inside `18 m` directly ahead of a fast bumper while still allowing normal walking spawns beside parked cars. |
| **Verifiable Quality Telemetry** | `crates/larp-coop-dll/src/full_pop.rs` (`DensePopMetrics`), `crates/larp-coop-dll/src/win/world.rs` | Emits a concise 15 s Mirror diagnostic line (`full_pop (mirror-qual)`) reporting materialization distance buckets (`<20 m`, `20–50 m`, `50–100 m`, `100 m+`), registration-to-materialization age (`avg` / `max` / `n`), preload warm-vs-cold hits, rotation counts by tier, eviction-wait counts, live `evict_q_veh`, `face_pop` guards, and `animal_keep`. |

---

## 3. Animals Audit & Safe Mitigation

- **Confirmed Asymmetric Cause:**
  1. Owner (`crates/larp-coop-dll/src/win/world.rs:2399`) intentionally excludes non-human peds (`!asks(Native::IsPedHuman, id)`) because build `1.0.2.1` non-human ped creation (`Site::CreatePed`, `RandomVariation`) and human AI/locomotion tasks (`TASK_GO_STRAIGHT_TO_COORD`, `SetPedConfigFlag(294)`, `SetPedFleeAttributes`) are **unverified** on animal skeletons (birds/dogs/wildlife).
  2. Mirror `sweep_ambient` (`crates/larp-coop-dll/src/win/world.rs:1169-1186`) previously did **not** check `IsPedHuman`, actively deleting local ambient animals while Owner sent zero replacements.
- **Implemented Safe Fix (`pool.rs` + `win/world.rs`):**
  - Added pure species-aware guard `can_sweep_ambient_ped_with_species` and updated Mirror `sweep_ambient` to spare all `!IsPedHuman` entities (tracked honestly per sweep pass in `animal_keep`).
- **Explicit Remaining Limit (Not Speculatively Patched):**
  - While Mirror holds `SetPedDensityMultiplierThisFrame(0.0)` / `SetScenarioPedDensityMultiplierThisFrame(0.0)` / `SetAmbientPedDensityMultiplierThisFrame(0.0)` (`hold_zero_density`), Mirror will not spawn *new* local ambient/scenario wildlife, and Owner will not replicate wildlife across peers until build `1.0.2.1` non-human `CreatePed` + animal-safe task behavior is verified experimentally. Existing local wildlife is no longer deleted on Mirror.

---

## 4. Offline Before-vs-After Benchmarks & Verification

*All measurements below come from deterministic offline unit/simulation benchmarks running at 60 Hz under exact build `1.0.2.1` ceilings (`VEHICLE_SCRIPT_COUNT = 80/100`, `MAX_INFLIGHT_MODELS = 2`, `POP_DESTROY_MIN_MS = 250 ms`, `400 ms` cold model load, `100 ms` async vehicle ask). They prove algorithmic and budget improvements offline — **live in-game visual smoothness and real-world streaming behavior still require in-game verification**.*

### 4.1 Dense City Fast Driving (`120` vehicles, `240` peds, `44` mirror slots @ `80/100`, `15 s` @ `22 m/s`, `20` fast oncoming cars closing at `36 m/s`)

Test: `full_pop::tests::dense_city_120_vehs_240_peds_44_slot_pressure_fast_traffic_before_vs_after`

| Metric | BEFORE (RC1 Policy) | AFTER (Dense-City Smart Full) | Delta |
| :--- | :---: | :---: | :--- |
| Oncoming fast cars materialized | `19 / 20` | **`20 / 20` (100%)** | Full coverage |
| Mean materialization distance (oncoming) | `75.9 m` | **`168.9 m`** | **`+93.0 m` earlier** |
| Mean registration -> materialization age | `2,528 ms` | **`423 ms`** | **6.0x faster** |
| Moving ambient face-pop spawns (`< 16 m`) | `5` | **`0`** | **Eliminated** |
| Minimum live mirror vehicles (out of 44 slots) | `18 / 44` | **`31 / 44`** | **`+13` live floor** |
| Peak vehicles waiting in `evict_queue` | `26` | **`12`** (scope-exits only, `0` cascade) | **-54% backlog** |
| Warm vs. cold vehicle spawns | `17 warm / 14 cold` (`54.8%`) | **`37 warm / 11 cold` (`77.1%`)** | **+22.3 pp warm hits** |
| Peak cold `ModelBudget` inflight | `2` (`<= 2`) | **`2` (`<= 2`)** | Hard cap intact |
| Protected (`Mission`/`Police`/`Occupied`) demotes | `0` | **`0`** | Strictly protected |
| Flicker (`< 3 s` dwell) demotes | n/a | **`0`** | Zero flicker |

### 4.2 Exact RC1 `sc_cap` Spike (`114` registered, `44` mirror slots @ `80/100`, `25` retired peds in destroy queue, `3 s`)

Test: `full_pop::tests::rc1_sc_cap_spike_61_to_44_cascade_eliminated_under_25_ped_eviction_backlog`

| Metric | BEFORE (RC1 Policy) | AFTER (Dense-City Smart Full) | Delta |
| :--- | :---: | :---: | :--- |
| Minimum live mirror vehicles (out of 44) | `18 / 44` (60 Hz collapse) | **`43 / 44`** | **Cascade eliminated** |
| Peak vehicles trapped in `evict_queue` | `26` | **`1`** | **26x reduction** |
| Closer urgent traffic rotated into slots in 3 s | `0 / 12` | **`8 / 12`** | Unblocked starvation |

### 4.3 Server Dense-City Corridor (`120` vehicles, `240` peds, driving `25 m/s`)

Test: `zones::tests::full_dense_city_120_vehs_240_peds_corridor_anticipation_and_approach_priority`

- `10 / 10` fast oncoming vehicles at `158..180 m` ahead + `10 / 10` linked drivers admitted early via `40 m` forward lead anchor.
- `0 / 10` empty parked cars at `160..178 m` ahead admitted past the `150 m` radial cap (zero parked-car bloat).
- Oncoming vehicles closing `>= 10 m/s` inside `115 m` promote directly to `Tier0` (10 Hz) within the existing `<= 3` datagrams/tick MTU ceiling.

---

## 5. Limitations & Live In-Game Verification Needed

- **Offline Simulation vs. Live Engine:** Real disk/VRAM streaming stalls, dense intersection occlusion, and native script-vehicle spikes beyond `36` non-mirror vehicles cannot be guaranteed purely from offline tests; visual feel on screen must be confirmed in a live two-player dense-city drive.
- **Physical Floor Under Extreme Non-Mirror Script Load:** Because `VEHICLE_SCRIPT_COUNT <= 80/100` is strictly respected, if native scripts/shared vehicles consume `40+` slots, Mirror will intentionally stay bounded to `<= 40` simultaneous vehicles and prioritize Mission/Police/approaching corridor traffic while deferring rear parked cars.
- **Wildlife Spawning on Mirror:** Mirror stops deleting existing local animals (`animal_keep`), but full cross-peer wildlife replication remains blocked pending build `1.0.2.1` non-human ped creation/task verification.

### Two-Minute In-Game Verification Checklist

1. **Fast City Avenue Drive (`70–100 km/h`, Mirror role in downtown):** Drive down a busy multi-lane city road behind/beside Owner for 60 s. Check `larp-coop.log` `full_pop (mirror-qual)` lines: confirm oncoming cars materialize predominantly in `50-100m` / `100m+`, `mat_age` stays low, `preload` shows `warm` hits, and `evict_q_veh` stays small (`<= 2` stationary, draining rapidly while driving).
2. **Dense `sc_cap` Stress (`script_veh = 80/100`):** Park or cruise in the densest downtown intersection (`100+` registered cars). Confirm live `mat` does not collapse from `~60 -> 44 -> 18`, nearby approaching cars rotate in smoothly without flicker, and `face_pop_tot` protects against sudden bumper pop-ins.
3. **Protected Vehicles & Wildlife Sanity:** Confirm Mission, Police, and occupied traffic vehicles never disappear during rotation, and verify `animal_keep` when passing native local wildlife on Mirror.
