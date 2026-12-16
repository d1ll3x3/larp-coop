# Beta.4 RC1 Incident Forensic Analysis & RC2 Network/Vehicle Hotfix

**Scope:** Read-only forensic analysis of the sanitized RC1 multiplayer incident logs (both `Player #1` and `Player #2` sides, plus 3-player join traces), P0 vehicle explosion hotfix implementation and offline verification, P1 `full_pop` Mirror saturation / NPC jump / missing-animal diagnosis, and P2 architectural audit for decoupling story slots from chosen skins with per-identity appearance persistence and 3rd/4th NPC slots.

**Protocol & Build Invariants:** Wire v29 / IPC v28 unchanged, no version bump, no game-save edits, no edits to reserved `crates/larp-coop-dll/src/win/world.rs` or the `Avatar` section of `crates/larp-coop-dll/src/win/game.rs`.

---

## 1. P0 — Vehicle Explosions on Entry / Exit / Driver Handoff

### 1.1 Cross-Referenced Incident Evidence (`veh #1..#8`)

All timestamps and player identifiers are anonymized (`Player #1` = Primary / remote peer, `Player #2` = Secondary / host peer, `Player #3` = third joining peer).

| Vehicle | Peer Separation | Wanted / Combat | Handoff / Seating Activity | Observed Telemetry & Outcome |
| :--- | :--- | :--- | :--- | :--- |
| `veh #1` | `< 15 m` (live proxy active) | 0 stars, 0 shots | Parked (`v = 0.0`), handoff `#2 -> #1` during seat swap | **Exploded** ~2 s after handoff (`eng 995 -> 875 -> 0 -> boom`). |
| `veh #2` | `< 15 m` (live proxy active) | 0 stars, 0 shots | Parked (`v = 0.0`), survived 152 s and 2 handoffs at `eng = 1000` | **Exploded** in ~2 s right when Owner aimed out driver window (`flags = 0x0402`, `win 0x0 -> 0x1`): `eng 930 -> 1 -> 0 -> boom`. |
| `veh #3` | `334 m` (no proxy) | 0 stars | Driven solo with minor impact (`eng = 991`) | **Survived** cleanly. |
| `veh #4` | `< 15 m` (live proxy active) | 3 stars | Survived 8 s at `eng = 998`; `Player #2` boarded seat `0` and accelerated | **Exploded** on Owner `#1` (`eng 950 -> 1 -> boom`) while `Player #2` remained seated alive inside `veh #4` for 14 more seconds. |
| `veh #5` | `608 m` (no proxy) | 0 stars | Driven solo with heavy wear (`eng = 959`, `body = 899`) | **Survived** cleanly. |
| `veh #6` | `< 15 m` (live proxy active) | 3 stars | Parked patrol cruiser; `Player #2` climbed in (`09d`) | **Exploded in 398 ms** mid-entry (`eng 1000 -> 0`, `body 992 -> 600 -> 166`). |
| `veh #7` | `< 20 m` (live proxy active) | 0 stars | Handoff `#2 -> #1`, no health loss (`eng = 1000` throughout) | **Survived** cleanly. |
| `veh #8` | `< 20 m` (live proxy active) | 0 stars | Window broken on entry (`win = 0x1`), `eng = 1000` throughout | **Survived** cleanly. |

**Key Pattern:** Every single explosion (`veh #1`, `#2`, `#4`, `#6`) occurred exclusively when **both peers were within `< 20 m` with an active shared proxy**, while solo damaged vehicles (`veh #3`, `#5`) and undamaged co-op vehicles (`veh #7`, `#8`) survived. Additionally, on `Player #1`'s side, identical crash address `+0x1a44954` appeared in the peer crash log (tracked separately by the sibling agent's `win/world.rs` crash investigation; outside this network/vehicle hotfix).

### 1.2 Proven Root Causes (Fixed in RC2 Hotfix)

1. **Wrong-Vehicle Adoption After `PROMOTED_SHARED` & Missing Dead/Wrecked Health Check (`crates/larp-coop-dll/src/win/vehicles.rs`)**
   - When an open-world vehicle was promoted to a shared vehicle, `PopDespawn(PROMOTED_SHARED)` removed that vehicle from `world_pop.mirror_vehs` while leaving the live entity sitting on the street at `~0 m`.
   - `step_proxy` previously scanned `c.mirrors` **first** out to `2.0 * adopt_within` (`24 m` for cars/bikes) *before* checking `nearby_vehicles()` at `0 m`, and neither path checked `IsEntityDead` or live engine health (`GetVehicleEngineHealth`).
   - **Proven in peer DLL log:** `Player #1` promoted an unrelated patrol cruiser `17.4 m` away instead of the newly promoted vehicle at `0 m`, binding the proxy to the wrong physical vehicle (and exposing the vehicle to adopting already-burning/wrecked hulls).

2. **Unbounded, Unlogged, Zero-Grace Guest -> Owner `VehicleDamage` Relay & Missing Registry-Fallback Handoff Sync (`crates/larp-coop-dll/src/veh_damage.rs`, `crates/coop-server/src/server.rs`, `crates/larp-coop-dll/src/win/vehicles.rs`)**
   - `observe_proxy_damage` compared freshly adopted proxies against synthetic pristine `1000` defaults after just `250 ms`, allowing pre-existing wear or a zeroed/damaged proxy hull (such as an adopted burning cruiser or a proxy physics glitch) to be reported as new guest damage.
   - `observe_proxy_damage` unconditionally forwarded `petrol_hp` drops (`min`) and mechanical HP drops all the way down to `0` with no per-poll cap and no post-handoff (`Owner -> Proxy`) or post-bind grace window.
   - `coop-server/src/server.rs` (`handle_vehicle_damage_pkt`) merged incoming guest damage with raw `.min(...)` on `engine_hp`, `body_hp`, `petrol_hp`, and `entity_hp` with **no non-lethal floor and no server log line**.
   - Owner-side `apply_guest_damage_on_owner_with_door_hold` fed guest merges straight into `plan_damage_apply`, which could write `SetVehiclePetrolTankHealth`, drop `engine_hp`/`entity_hp` into fire/explosion range, and invoke `Native::ExplodeVehicle` directly on the authoritative Owner's live car.
   - Furthermore, registry-slot fallback ownership transitions in `win/vehicles.rs` (`keep_owned` demotion and `run_proxies` promotion) did not call `veh_damages.change_owner(...)`, leaving stale ownership state in the damage ledger whenever a `VehicleSlot` update arrived before/without the `VehicleOwnerChanged` event.

3. **Same-Tick Despawn Re-Adoption Ghost (`crates/larp-coop-dll/src/win/vehicles.rs`)**
   - **Proven twice in peer DLL logs (`veh #4` and `veh #9`):** When `keep_owned` detected that a locally owned vehicle disappeared and sent `VehicleDespawn`, `run_proxies` ran later on the **same script tick** reading the still-stale IPC `VehicleSlot` snapshot (`owner == local_id`), re-adopting another nearby matching street car as a ghost owned vehicle under the dead `net_id`.

### 1.3 Explicitly Separated Hypotheses & Evidence Limits

- **Falsified Hypothesis:** `SetVehicleEngineHealth` is **not** mis-scaled by `1000x` on this build — `veh #4` received `eng = 998` (`0.998`) and operated normally for 8 seconds before ignition.
- **Unproven Retroactively (H1 vs. H2) Due to RC1 Log Gaps:**
  - RC1 `server.log` omitted `petrol_hp` from owner damage logs and emitted **zero** log lines when merging guest `VehicleDamage` packets.
  - `Player #1`'s captured DLL log begins at `t = 732 s` (after `veh #1` and `veh #2` had already occurred).
  - Therefore, we cannot prove retroactively from RC1 logs alone whether ignition on `veh #1`, `#2`, and `#4` was triggered strictly by unlogged Guest -> Owner damage relay (**H1**, now hard-blocked at client, server, and owner) or also involved a local native physics/crush/drive-by-window interaction or low engine-health fire threshold on the Owner's side (**H2**).
  - **Observability Closed for RC2:** Both server and DLL now explicitly log `petrol={}`, every bounded guest damage report/merge/apply, and every remote-triggered `ExplodeVehicle` call. If any explosion recurs in RC2, the logs will immediately separate native local physics from any network damage path.

### 1.4 Hotfix Implemented (Zero Wire / IPC / Version Changes)

| File | Changes & Safety Invariants |
| :--- | :--- |
| `crates/larp-coop-dll/src/veh_damage.rs` | Added `PROXY_DAMAGE_GRACE_MS = 2_000.0`, `GUEST_MIN_SAFE_HP = 350`, `GUEST_MAX_HP_DROP_PER_POLL = 200`, `clamp_guest_hp`, `clamp_guest_entity_hp`. `RemoteTrack` now tracks `proxy_since_ms` and `handoff_grace_until_ms`. `observe_proxy_damage` seeds its initial baseline from the live proxy reading when no owner snapshot exists yet, suppresses reports for `2 s` after `Owner -> Proxy` handoff (`should_poll_proxy` also enforces `handoff_grace_until_ms`), defers mechanical HP drops for `2 s` after entity bind/adoption, **never** lowers `petrol_hp`, and caps per-poll drops to `200` above the `350` safe floor. `apply_guest_damage_on_owner_with_door_hold` enforces hard fail-closed owner authority (`petrol_hp: prev.petrol_hp`, floor `350.min(prev)`, `plan.explode_vehicle = false`, `plan.set_petrol_hp = None`). Added 2 unit regression tests. |
| `crates/larp-coop-dll/src/vehicle.rs` | Added `ADOPT_MIN_ENGINE_HP = 0.15`, `ADOPT_MIRROR_TIE_MARGIN_M = 1.0`, `RECENT_DESPAWN_GUARD_MS = 5_000.0`, `is_adoptable_health`, `select_proxy_adoption` (tightens mirror adoption from `24 m` down to `adopt_within` = `12 m` cars/bikes / `24 m` boats/aircraft and compares alive mirrors against nearby street cars by true 3D distance so a `0 m` promoted car always beats a distant mirror), and `RecentDespawns` guard blocking same-tick stale slot echoes until cleared or `5 s` TTL. Added 2 unit regression tests. |
| `crates/larp-coop-dll/src/win/vehicles.rs` | Wired `RecentDespawns` into `keep_owned`, `run_proxies`, and `release_all`. Added `veh_damages.change_owner(...)` to registry-fallback demotion (`keep_owned`) and promotion (`run_proxies`). Added `vehicle_adoptable_alive` (`!IsEntityDead && GetVehicleEngineHealth > 0.15`) to both mirror and street candidate collectors, and routed adoption through unified `vehicle::select_proxy_adoption`. |
| `crates/coop-server/src/server.rs` | In `handle_vehicle_damage_pkt`: added `petrol={}` to owner logs; enforced the same non-lethal `GUEST_MIN_SAFE_HP = 350` floor (preserving `prev` if already lower) and immutable `petrol_hp` on guest merges; added explicit `vehicle #{net_id} guest damage from #{sender_id} (owner #{owner_id}): ...` logging. Added unit regression test `guest_vehicle_damage_never_zeros_engine_petrol_or_entity_hp_while_preserving_visual_hits`. |
| `crates/larp-coop-dll/src/win/game.rs` | Vehicle/damage sections **only** (`L5390`, `L7710`, `L7841`): added concise audit logs for bounded guest damage applied on Owner, proxy guest-damage emissions, and remote-damage `ExplodeVehicle` invocations. Zero edits to `Avatar` or unrelated sections. |

### 1.5 Offline Verification Results (Live Merged Tree)

All commands executed offline inside `.local-beta4` with `CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0 --locked --offline`:

- `cargo test --locked --offline -p larp-coop-dll --lib`: **351 passed, 0 failed** (including all `veh_damage` and `vehicle` regression tests).
- `cargo test --locked --offline -p coop-server`: **113 passed, 0 failed** (`108` unit + `2` CLI + `3` save_sync_e2e).
- `cargo check --locked --offline --target x86_64-pc-windows-msvc -p larp-coop-dll`: **0 errors, 0 warnings**.
- `cargo clippy --locked --offline -p coop-server -p larp-coop-dll --all-targets -- -D warnings`: **0 errors, 0 warnings**.

### 1.6 Two-Minute In-Game Verification Checklist (RC2 Build)

1. **Co-op Boarding & Driver Swap (`< 10 m`, 0 stars):** Both players enter the same street car, swap driver/passenger seats twice, and aim out the driver window (breaking glass). Confirm the car does not ignite or explode and `eng`/`petrol` remain stable in logs.
2. **Guest Visual Hits on Owner Car:** Guest shoots a tyre and window on Owner's parked vehicle (`< 15 m`) and rams it lightly. Confirm Owner sees burst tyre/window and bounded non-fire wear, and server logs show `guest damage` never lowering `petrol` or dropping HP below `350`.
3. **Police Cruiser Promotion (`3+` stars):** With multiple identical patrol cruisers parked within `20 m`, Owner enters one cruiser while Mirror watches. Confirm Mirror promotes the exact cruiser Owner entered (not another cruiser down the street) and never adopts a burning wreck.
4. **Vehicle Destruction Cleanup:** Destroy an owned vehicle while the peer is nearby. Confirm no ghost re-adoption of an adjacent street car occurs on the peer's log.

---

## 2. P1 — `full_pop (mirror)` Queue Pressure (`114/44/70 sc_cap`), NPC Jumps & Missing Animals

*Initial diagnosis below; subsequently approved and implemented without raising engine limits in `pool.rs`, `full_pop.rs`, `zones.rs`, `server.rs`, and `win/world.rs` — see [qa/DENSE_CITY_FULL_POP.md](DENSE_CITY_FULL_POP.md) for the complete implementation, verifiable telemetry, and offline before-vs-after dense-city benchmarks.*

### 2.1 `114 reg / 44 mat / 70 defer sc_cap` at `script_veh = 80/100`

Observed Mirror telemetry progression in the host DLL log:

- `t = 38.797 s`: `reg=127 mat=61 pend=66 | script_veh=76/100 | defer(sc_cap=0 rate=109)` -> `15` non-mirror script vehicles.
- `t = 53.831 s`: `reg=118 mat=44 pend=74 | script_veh=81/100 | defer(sc_cap=74)` -> `37` non-mirror script vehicles (`+22` jump!).
- `t = 68.869 s`: `reg=114 mat=44 pend=70 | script_veh=80/100 | defer(sc_cap=70)` -> `36` non-mirror script vehicles **still held 15 seconds later** while live mirrors dropped from `61` down to `44`.

**Why raising `80/100` or scope radius is the wrong fix:** Build `1.0.2.1` enforces a hard `100`-script-vehicle ceiling; `80/100` preserves a safe `20`-slot margin for missions, shared player vehicles, and native scripts. The `61 -> 44` collapse is **not** caused by too small a ceiling — it is caused by a self-inflicted eviction cascade and eviction-queue starvation:

1. **Proven Bottleneck 1 — 60 Hz Cascading Eviction Without In-Flight Eviction Guard (`win/world.rs:2741-2772`):**
   - Whenever `c.pools.script_veh_headroom() == 0`, `pick_headroom_veh_replacement` (`full_pop.rs:674-707`) evicts one distant (`>= 80 m`) `ParkedAmbient` mirror into `release_mirror_veh(..., dormant_veh_cap = 0)` -> `pool.evict_queue` **every 60 Hz script tick**.
   - Because `release_mirror_veh` does **not** release `SetEntityAsMissionEntity` / destroy the vehicle until `pool.poll_next_destroy` pops it later, `VEHICLE_SCRIPT_COUNT` stays at `80/100` on ticks `2..17`.
   - As a result, Mirror drains **all ~17 distant parked mirrors (`61 -> 44`) into `evict_queue` in `< 0.5 s`**, leaving them sky-parked while still occupying `VEHICLE_SCRIPT_COUNT` slots and allowing **zero** closer vehicles to materialize!

2. **Proven Bottleneck 2 — Shared Ped + Vehicle FIFO Starvation (`crates/larp-coop-dll/src/pool.rs:802, 918-938`):**
   - `EntityRecyclePool::evict_queue` is a single FIFO `VecDeque` shared by both retired peds (`200+` active peds churning rapidly) and retired vehicles, draining at `POP_DESTROY_MIN_MS = 250 ms` (`4 entities/s`).
   - Retired mirror vehicles sit behind dozens of retired peds in `evict_queue`, holding `VEHICLE_SCRIPT_COUNT` slots hostage for `5–15+ s` (explaining why `36–37` non-mirror script vehicles remained occupied 15 seconds later!).

3. **Proven Bottleneck 3 — Narrow Demotion Band (`crates/larp-coop-dll/src/full_pop.rs:686-695`):**
   - `pick_headroom_veh_replacement` can only demote `VehPriorityBand::ParkedAmbient` at `>= 80 m`. Once all distant parked mirrors are evicted, empty distant `ActiveTraffic` mirrors (`120..165 m`) can still block closer `ActiveTraffic` or `Police`/`Mission` vehicles (`15..55 m`) at `80/100`.

**Recommended Safe Fix Plan (Requires Coordination on `pool.rs`, `full_pop.rs`, and `win/world.rs`):**
1. **`pool.rs`:** Prioritize vehicle evictions ahead of ped evictions in `EntityRecyclePool::poll_next_destroy` (popping the first vehicle in `evict_queue` before peds) and expose `pending_veh_evictions(&self) -> usize`. Frees a script-vehicle slot in `250 ms` instead of `5–15 s` without exceeding the `1 destroy / 250 ms` engine safety pace.
2. **`full_pop.rs` + `win/world.rs:2741`:** Gate `pick_headroom_veh_replacement` on `self.pool.pending_veh_evictions() == 0` plus a `>= 500 ms` demotion cooldown so Mirror evicts **at most 1 vehicle per actual freed script slot** (completely preventing the `61 -> 44` collapse).
3. **`full_pop.rs` (optional second tier):** Allow hysteresis demotion of distant empty unpromoted `ActiveTraffic >= 120 m` only when a `Police`/`Mission` vehicle or a substantially closer vehicle (`<= 55 m`, `>= 45 m` gain) is blocked at `sc_cap`.

### 2.2 NPC Jumps & Radius Coverage

- **Verified Scope Geometry (`zones.rs`, `full_pop.rs`):** `CELL_SIZE_M = 128 m`, `SHARED_SCOPE_DIST_M = 150 m`, `SOLO_DISJOINT_DIST_M = 180 m`, `SCOPE_EXIT_DIST_M = 190 m`; `FULL_OWNER_SCAN_RANGE_M = 145 m`, `FULL_OWNER_EXIT_RANGE_M = 170 m`.
- **Incident Health Telemetry:** Mirror recorded `pos_err ped=0.59m/4.40m (max 10.6m)` and `veh=0.27m/0.44m`, with `tps/min=8.08 (ped=1 stuck=10 veh=86 max_jump=358.2m)`.
- **Root Causes Separated by Symptom:**
  1. **Large `358.2 m` jump metric:** Team-wipe respawn / stand-in regroup relocation, **not** ordinary ambient NPC walking.
  2. **Rapid cell-border ownership churn (`server.log`):** When peers cross `128 m` cell seams together, newly entered cells briefly assign to `Player #2` and immediately flip to `Player #1` within the same second (`ep` bumps), forcing a quick `Owner -> Mirror` handover before entities settle.
  3. **Local Mirror position warps:** `PopPedSmoother` combat/ragdoll warp (`> 22 m`) and `seat -> on-foot` snaps when a ped's parent vehicle was deferred (`sc_cap`) or despawned (`win/world.rs`). Fixing `sc_cap` vehicle starvation (Section 2.1) directly reduces orphaned-occupant ped snaps too.

### 2.3 Missing Animals on Mirror (100% Proven Asymmetric Filter)

- **Owner Side (`crates/larp-coop-dll/src/win/world.rs:2399`):** `scan_owner_world` explicitly excludes non-human peds via `!asks(Native::IsPedHuman, id)` (bucketed under `excl_non_human_or_invalid`). The Cell Owner therefore **never** broadcasts animals (`dogs`, `birds`, `wildlife`).
- **Mirror Side (`crates/larp-coop-dll/src/win/world.rs:1075-1123`):** `sweep_ambient` iterates `rt::each_ped` and calls `can_sweep_ambient_ped(...)` **without checking `IsPedHuman`**. Any local ambient animal (`pop_type 1..=5`) within `AMBIENT_SWEEP_RANGE_M` is actively destroyed by Mirror's sweeper while Owner sends zero replacements, leaving Mirror with **zero animals**.
- **Safe Mitigation Options (Needs `win/world.rs` Coordination):**
  - *Immediate zero-crash mitigation:* Exempt `!asks(Native::IsPedHuman, id)` from Mirror's `sweep_ambient` (keeps native local wildlife alive on Mirror without risking human-only task natives on animal skeletons).
  - *Full synced wildlife (Phase follow-up):* Only replicate animals after verifying build `1.0.2.1` animal spawn + non-human task safety (ensuring `make_person` / human clipset / combat natives are never invoked on non-human peds).

---

## 3. P2 — Architectural Audit: Decoupling Story Slots (`Primary` / `Secondary`) From Chosen Skins, Per-Identity Clothing/Hair Persistence & 3rd/4th `Npc` Slots

*Read-only contract audit (no production changes made; no game saves will ever be modified).*

### 3.1 Proven Flaws in Current Contract & Incident Logs

1. **3-Player Role Duplication (`crates/coop-proto/src/lib.rs:809-834`, Proven Live in `server.log`):**
   - `assign_role` only models `Any`, `Primary`, and `Secondary`. When both `Primary` and `Secondary` are already occupied, `Protagonist::Any` falls through to `Protagonist::Primary` (`L821`) and an explicit request returns `other` (`L830`).
   - **Proven in RC1 `server.log`:** A 3-player test produced `#1=primary, #2=secondary, #3=primary` (**two Primaries**) and later `#1=primary, #2=secondary, #3=secondary` (**two Secondaries**). Two players holding `Primary` causes `self.story.on_host_joined` (`server.rs:1910`) to hijack story-host authority from `Player #1`, and duplicate `Secondary` corrupts `SecondaryDedup`.

2. **Story Slot Is Conflated With Visual Skin (`crates/larp-coop-dll/src/protagonist.rs:383-395`, `LocalRoleSwitch`):**
   - `LocalRoleSwitch` forces `CHANGE_PLAYER_PED` to `MODEL_PRIMARY` or `MODEL_SECONDARY` based on assigned role.
   - **Proven in peer + host logs:** When `Player #1` (`role=auto`, assigned `primary`) wore a custom skin (`favorite_char`), dying triggered `role switch: original ped restored (borrowed ped died)` followed by an automatic re-switch back to `MODEL_PRIMARY`, wiping the custom skin and outfit.
   - `should_dedup` (`protagonist.rs:383-395`) matches both `s.model == m` and `s.role == r`, conflating visual model presence with story-slot ownership.

3. **Zero Durable Identity or Per-Identity Appearance Persistence (`crates/coop-server/src/server.rs:1835-1927`, `crates/coop-server/src/persistence.rs:29-40`):**
   - `Peer::latest_appearance` (`AppearanceCache`) lives strictly in server RAM and is wiped on `remove_peer`, socket change, or server restart.
   - `PersistedSessionState` (`persistence.rs`) persists world clock/weather/friendly-fire/story-seq/best-times only — zero player identity records, zero slot reservations, zero saved skins or clothing/hair recipes.
   - Reconnect dedup (`server.rs:1835-1851`) relies on `(same_ip && same_name)` or `(same_name && silent >= 1.5 s)` without a stable client UID, and `assign_role` computes strictly from currently connected `taken_roles`. If `Player #2` briefly crashes and `Player #3` joins before `#2` returns, `#3` steals `Secondary`.

### 3.2 Recommended Clean Design (Zero Game-Save Mutations)

1. **Explicit 3-Way Assigned Story Slot (`Primary`, `Secondary`, `Npc`):**
   - Keep `Any = 0` strictly as a *client request* value, never an assigned slot.
   - `Primary = 1` (strictly unique, max 1 player; owns story-host triggers).
   - `Secondary = 2` (strictly unique, max 1 player; co-protagonist).
   - `Npc = 3` (players 3 and 4; **never** replaces or duplicates `Primary` or `Secondary`, never claims `story.on_host_joined`, and never triggers `SecondaryDedup`).
   - Requires a coordinated wire/IPC bump (planned for the next protocol revision, not RC2).

2. **Orthogonal Chosen Skin (`chosen_skin: Option<u64>`) Decoupled From Story Slot:**
   - `StorySlot` governs story host, mission triggers, and co-protagonist dedup; `chosen_skin` governs the player's visual ped model independently.
   - A `Primary` or `Secondary` player choosing a custom skin keeps their story slot intact while spawning/respawning with `chosen_skin`, and `Npc` players (`#3`/`#4`) spawn directly as their chosen (or default companion) ped without touching `Primary`/`Secondary` protagonist peds.
   - `should_dedup` checks actual spawned protagonist models (`MODEL_PRIMARY` / `MODEL_SECONDARY`) separately from `StorySlot` so custom-skinned players and `Npc` slots never falsely park or duplicate story protagonists.

3. **Stable Player Identity (`player_uid`) + Co-Op Profile Store (Strictly Outside Game Saves):**
   - Launcher generates and stores a stable per-install `player_uid` (128-bit UUID) in the co-op client config (never inside game saves) and presents it in `Hello`.
   - Server maintains a BLAKE3-integrity-checked co-op profile/reservation ledger (alongside `PersistedSessionState`, strictly outside game save folders) keyed by `(player_uid)` storing:
     - Reserved `StorySlot` (`Primary` / `Secondary` / `Npc`) across crash/reconnects and restarts (with optional host lobby/admin release so a permanently departed player doesn't lock a slot forever).
     - Per-identity visual profile keyed by `(player_uid, model_hash)`: `chosen_skin` plus captured clothing/MetaPed component items and hair recipe (coordinated directly with the sibling agent's active `Avatar` clothing work in `win/game.rs`).
   - On join, reconnect, or death respawn, the client restores the player's saved `chosen_skin` and clothing/hair recipe natively via MetaPed/clothing natives without modifying any single-player save slot.

---

## 4. File Ownership & Coordination Matrix

| Area | Files Touched in RC2 | Reserved / Untouched | Files Needed for Follow-Up |
| :--- | :--- | :--- | :--- |
| **P0 Vehicle Explosions (Done)** | `crates/larp-coop-dll/src/{veh_damage,vehicle,win/vehicles}.rs`, `crates/coop-server/src/server.rs`, `crates/larp-coop-dll/src/win/game.rs` (vehicle/damage logs only) | `crates/larp-coop-dll/src/win/world.rs`, `win/game.rs` (`Avatar`) | None (P0 is self-contained and verified). |
| **P1 `sc_cap` Cascade, Dense-City Streaming & Animals (Done)** | `crates/larp-coop-dll/src/{pool,full_pop,win/world}.rs`, `crates/coop-server/src/{zones,server}.rs` | `win/game.rs`, `persistence.rs`, `wardrobe.rs`, `outfit.rs` | None for dense-city vehicle streaming / Mirror animal preservation; full cross-peer wildlife replication remains blocked pending build `1.0.2.1` non-human ped verification (see `qa/DENSE_CITY_FULL_POP.md`). |
| **P2 3rd/4th Extra Role Duplication Fix (Wire v29 Compatible — Done)** | `crates/coop-proto/src/lib.rs`, `crates/coop-server/src/server.rs`, `crates/coop-client/src/client.rs` (unit test), `crates/coop-client/tests/session_link.rs` (4-real-client E2E), `crates/larp-coop-dll/src/mission.rs` | `win/game.rs`, `coop-launcher/src/bot.rs`, `wardrobe.rs`, `protagonist.rs` | Wire-compatible `Protagonist::Any` (`ROLE_ANY = 0`) extra-slot assignment, strict story/host isolation (`Primary < Secondary < Any`), and port-rebind role preservation implemented and verified across server, real 4-client E2E, and packaged `2.0.0-beta.4.2` Linux binaries. Note: sibling branch already added `EXTRA_NPC_MODEL_KEY` in `coop-launcher/src/bot.rs:4877` and `ExtraRoleGate`/`choose_model_with_extra` in DLL; remaining non-blocking items are catalogued in Section 5.3 below. Durable `player_uid` server profile store remains a future wire-bump item. |

---

## 5. `2.0.0-beta.4.2` Real-Client Verification, Regressions & Serious-Risk Audit

Verification performed on branch `beta4` (`Cargo.toml` version `2.0.0-beta.4.2`, Wire `v29` / IPC `v28`) **after** release packaging completed (`dist/PACKAGES-SHA256SUMS.txt` newer than `Cargo.toml`, zero concurrent heavy builds during packaging, zero production-file edits post-packaging).

### 5.1 Packaged `2.0.0-beta.4.2` Artifact Verification & Real-Process 4-Client Smoke Test

- **Packaged binaries checked:** `./dist/linux/coop-server --version` -> `coop-server 2.0.0-beta.4.2`, `./dist/linux/coop-client --version` -> `coop-client 2.0.0-beta.4.2`.
- **Live 4-process OS loopback smoke test (`127.0.0.1:27191`, `--pop-profile full`, `--max-players 4`, inspected via `./dist/linux/coop-client inspect --once --json`):**
  1. `Host (--role auto)` -> `#1 primary`, `Guest (--role auto)` -> `#2 secondary`, `Extra3 (--role primary)` -> `#3 auto`, `Extra4 (--role secondary)` -> `#4 auto`. All 4 live IPC JSON snapshots simultaneously observed strictly `{1 primary, 1 secondary, 2 auto}` across self + 3 active remotes (**0 duplicate protagonists**).
  2. `Extra3` cleanly terminated and restarted requesting `--role secondary` -> rejoined as `#3 auto`; all 4 live IPC snapshots remained strictly `{1 primary, 1 secondary, 2 auto}` (**0 duplicate protagonists**).

### 5.2 Automated Verification Matrix (`2.0.0-beta.4.2`, Offline `--locked`)

| Suite / Command (`CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0 --locked --offline`) | Scope Verified | Result |
| :--- | :--- | :--- |
| `cargo test -p coop-client --test session_link four_real_clients_any_extra` | **4 real `Client` threads + 1 real `Server` + 4 real `Ipc` files** over `120–240 ms` lossy/reordered UDP link: initial join (`Host/Guest/Extra3->Primary/Extra4->Secondary`), `Primary` live mission + objective vs `Extra3 (Any)` `IN_MISSION` + injected `StoryCmd` isolation, `Extra3` clean stop + role-change to `Primary`, `Extra3` abrupt crash/port-rebind (`dup_ids` eviction) requesting `Secondary`, `Extra3` same-endpoint outage + reconnect recovering `Any` + live `StorySnapshot`, `Host` abrupt port-rebind with `auto` reclaiming `Primary`, `Guest` clean leave -> `Extra3` abrupt `auto` staying `Any` -> `Extra3` explicit `Secondary` taking vacant slot -> `Guest` rejoin requesting `Secondary` landing on `Any`, plus `Primary` exit migrating zone authority to `Secondary` (never `Any`). | **1/1 PASS** (`9.11 s`) |
| `cargo test -p coop-client --lib` | Client `Any` IPC sync & local `StoryCmd` block, vehicle ABA handoff, shared-parent validation, pop interpolation, reconnect fencing. | **21/21 PASS** (`0.05 s`) |
| `cargo test -p coop-client --test full_pop_network -- --test-threads=1` | Real client-server `Full` population: `140p/72v` WAN (`20/120/250 ms` + loss/jitter), `320p/160v` & `600p/700v` `u16` census, exact `640/768` limits/ID wrap/TTL, 64-look cosmetic lane isolation, sustained churn/handover. | **6/6 PASS** (`46.26 s`) |
| `cargo test -p coop-client --test beta4_world_network --test client_server` | WantedBook natural clear & passive observer, traffic priority, shared-parent cleanup, real loopback server/client lifecycle & duplicate IPC lock. | **6/6 PASS** (`26.91 s`) |
| `cargo test -p coop-proto -p coop-ipc -p coop-server` | Wire `v29` `assign_role`/`host_priority_rank`, IPC `v28` seqlock/ABI, `server` 4-player + vehicle damage/handoff + reconnects, `zones` dense-city `120v/240p` corridor anticipation & approach priority, CLI & save-sync E2E. | **209/209 PASS** (`coop-ipc` 13, `coop-proto` 81, `coop-server` 115) |
| `cargo test -p larp-coop-dll --lib` | Dense-city `120v/240p` 44-slot `sc_cap` before-vs-after benchmark (`full_pop`), **animal preservation & vehicle-first paced eviction regressions** (`pool`), `ExtraRoleGate`/`LocalRoleSwitch`/`SecondaryDedup` (`protagonist`), `choose_model_with_extra` (`walk`), `Any` story/host priority (`mission`), vehicle damage/control safety (`veh_damage`, `vehicle`), and `wardrobe` (now green). | **365/365 PASS** (`0.38 s`) |
| `cargo test -p larp-coop-dll --test full_pop_engine --test phase4 --test ambient_audit` | DLL Full-pool integration, ambient sweep protection/dedup/non-human preservation, and vehicle/ped smoothers. | **13/13 PASS** (`0.00 s`) |
| `cargo clippy -p coop-proto -p coop-ipc -p coop-server -p coop-client --all-targets -- -D warnings` | Zero warnings across modified network/protocol/test crates. | **PASS** (`0 warnings`) |

### 5.3 Serious-Risk Audit (Static & Runtime — Network, Client, Server, DLL)

Audited end-to-end across `coop-proto`, `coop-ipc`, `coop-server`, `coop-client`, `coop-launcher`, and `larp-coop-dll` (`protagonist.rs`, `walk.rs`, `mission.rs`, `win/game.rs`, `win/world.rs`, `pool.rs`, `full_pop.rs`, `win/rt.rs`). **No P0 crash or protagonist-duplication blocker was found for `2.0.0-beta.4.2`.** The following concrete risks and edge cases are documented cleanly for operational awareness and post-RC2 follow-up:

| Severity | Location | Concrete Mechanism & Impact | Current Mitigation / Recommended Action |
| :--- | :--- | :--- | :--- |
| **Medium-High (Operational / LAN)** | `crates/coop-server/src/server.rs:1835-1844` | `dup_ids` evicts any existing peer matching `(same_ip && same_name)`. If two players behind the same LAN/NAT IP both leave the default name `"Player"` (or blank), they continuously kick each other. | **Operational requirement:** Every participant in 3–4 player shared-LAN/NAT tests must configure a unique display name. Long-term fix: per-install `player_uid` in next wire bump. |
| **Medium (Edge Case — Local Mission on Extra)** | `crates/larp-coop-dll/src/mission.rs:167-177` & `win/game.rs:5861,5899` | `mission::role_switch_gate` checks local `GetMissionFlag()`. When `Primary` starts a mission, `Extra3`/`Extra4` stay in free-roam (`false`) and keep their safe NPC. However, if a 3rd/4th `ROLE_ANY` player walks into a **local** mission trigger on their own machine (`GetMissionFlag() == true`), `RoleGate::Restore` temporarily restores their local story ped (`MODEL_PRIMARY`/`MODEL_SECONDARY`) for that local script. | Server still refuses story host for `Any`, and remote peers (under default `prefer_role_model == true`) still render `ExtraNpc`. Coordinate with `movement` if local story-mission entry should be warned/blocked for `ROLE_ANY` in a later build. |
| **Medium (IPC Atomic Ordering)** | `crates/coop-client/src/client.rs:3458-3461,3518-3520` | `write_ipc` stores `hdr.server_connected` *before* `hdr.local_player_id` and `hdr.assigned_role`, and `shutdown()` clears `server_connected`/`remote_count` without zeroing `assigned_role`. A connecting `Primary`/`Secondary` client has a 1-frame window where a reader could see `(server_connected=1, assigned_role=0)`. | Already masked in DLL by `ExtraRoleGate`'s `150 ms` confirmation latch (`protagonist.rs:83,149`). Clean 5-line follow-up after packaging: publish `local_player_id`/`assigned_role`/`remote_count` before `server_connected=1` (and reverse on disconnect). |
| **Low-Medium (Env Override)** | `crates/larp-coop-dll/src/walk.rs:656-685` | Under default `prefer_role_model == true`, remote `ROLE_ANY` peers transiently on a protagonist model during join/respawn are safely clamped to `ModelFrom::ExtraNpc`. If a user sets `LARP_COOP_EXACT_REMOTE_MODEL=1` (`prefer_role_model == false`), `L656` is skipped and the raw transient protagonist model renders briefly until their local NPC swap finishes. | Keep `LARP_COOP_EXACT_REMOTE_MODEL` unset (default) for 3–4 player sessions; coordinate a 1-line guard in `walk.rs` if exact-model mode should still clamp `ROLE_ANY` protagonist fallback. |
| **Low-Medium (Preload Guard on Disconnect)** | `crates/larp-coop-dll/src/win/world.rs:1680-1688` | When `open_world_on` disables, `release_all` is guarded by active mirrors/dormants/`cops_suppressed`/owner state, without checking `!self.veh_preload_holds.is_empty()`. If `police_ai_on == false` and disconnect happens with 0 spawned mirrors while 1 preload hold is active, that `ModelHold` waits until next mode transition (still freed safely on `Drop` or `release_all`). | Non-crash; trivial 1-line addition (`|| !self.veh_preload_holds.is_empty()`) in next patch window. |
| **Low (UX — 3–4p Wipe Regroup & Wheel Yield)** | `crates/larp-coop-dll/src/win/game.rs:6490`, `protagonist.rs:553,893` | `is_secondary` only matches `ROLE_SECONDARY`, so on a team wipe 3rd/4th `ROLE_ANY` players respawn independently instead of regrouping beside `Primary`; and if the game's character wheel takes control from a `ROLE_ANY` player (`me != borrowed_id`), `SWITCH_YIELD_MS` waits `30 s` before re-switching back to their extra NPC (remote peers remain clamped to `ExtraNpc`). | Documented non-blocking UX behavior for 3–4 player testing. |

### 5.4 Honest Verification Scope & Limits

- **Verified by code + real processes (no live title launched):** Wire `v29` / IPC `v28` framing, server/client `Any` role assignment and reconnect invariants across 4 real `coop-client` instances + packaged `2.0.0-beta.4.2` Linux binaries, strict story/zone host priority (`Primary < Secondary < Any`), Full-profile `140p/72v` + `600p/700v` + `640/768` networking, dense-city `120v/240p` 44-slot streaming/preload/hysteresis/anti-face-pop models, non-human animal preservation in `sweep_ambient`, and vehicle damage/handoff guards.
- **Requires live in-game verification (not executed here):** Visual confirmation of 3rd/4th `ROLE_ANY` NPC ped swap/phone guard/respawn in-world, real-city visual pop-in pacing at high driving speed under live `sc_cap` pressure, live animal presence around Mirror peers, and absence of the `1.0.2.1` crash (`+0x1a44954`) under real 3–4 player driving/combat sessions.
