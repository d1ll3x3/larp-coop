# Full Shared-Zone Population Synchronization — Network, IPC & Pre-Design Specification

> **Document Scope & Phase Gate Status**
> - **Phase**: Independent post-Beta.2 phase (starts **after** Beta.2 packaging; **zero production population code modified in this document**).
> - **Methodology**: Follows `AGENTS.md` (Mandatory Pre-Design Gate, Engine-First Priority Ladder, Evidence Over Guessing) and `.agents/skills/engine-phase-design/SKILL.md` (Gates 1–5; awaits explicit user approval at Gate 6 before any implementation).
> - **Ownership Boundary**: Network, wire protocol, shared-memory IPC ABI, server `ZoneAuthority`, client replication/interpolation, profile migration semantics, and synthetic QA (`crates/coop-{proto,ipc,client,server}`, `qa/`). DLL engine-side capture/materialization hooks and Launcher UI changes are documented strictly as explicit cross-crate interface contracts.

---

## 1. Gate 1 — Target Native Feel, Operating Envelope & Non-Goals

### 1.1 Player-Visible Goal ("Native Feel" Bar)
In a shared co-op zone, **every active NPC, ambient vehicle, parked car, mission unit, and police unit** present in the shared neighborhood is synchronized across players — **never artificially capped at 6/12, 12/24, or 20/36** and never thinned out on the Host/Owner by an arbitrary quota profile:
- Walking down a busy boulevard or fighting through a multi-star police pursuit shows the **same complete world** on every player's screen, limited **only** by verified physical engine pool/allocator ceilings (never silent arbitrary caps).
- Distant parked cars and calm sidewalk pedestrians update cleanly on a slower rotation cadence **without ever timing out, flashing out, or vanishing while waiting their turn**.
- Stealing a mirrored street car, shooting a mirrored cop, crossing a cell boundary, or migrating zone authority never produces duplicate cars, ghost drivers, or unexplained missing entities.
- Every single entity present on the Owner is accounted for end-to-end (`detected -> eligible -> emitted -> relayed -> received -> materialized`) with an explicit reason code for every exclusion, deferral, or removal.

### 1.2 Operating Envelope
- **Latency & Loss**: LAN (`< 20 ms`), realistic WAN (`120–250 ms` RTT, `20–50 ms` jitter, `2–10%` steady packet loss, `1–3 s` micro-bursts), mixed client FPS (`20–60+ FPS`).
- **Party Scale**: `2–4` players (coupled shared zones `<= 150 m`, zero-overhead solo mode `> 180 m`).
- **Entity Scale**: Normal shared-zone play (`40–90` peds, `25–50` vehicles), busy downtown / high-wanted peaks (`100–160` peds, `50–80` vehicles), and IPC/wire structural headroom (`256` peds, `128` vehicles) so the network/IPC layer is **never** the bottleneck before verified engine pools.

### 1.3 Explicit Non-Goals (Out of Scope for This Phase)
- No Tier-3 engine pool patching or binary memory expansion of the title's hard entity caps (we respect verified physical caps strictly read-only).
- No modification of user `.ini` files or save files on disk.
- No regression or redesign of Beta.2 Option B player animations (`Wire v27` / `IPC v26` `LocalAnimSlot`/`RemoteAnimTable`), shared vehicles (`Phase 2`), combat/revive/wanted (`Phase 3`), or Story Mode (`Beta.1 Option B`).
- No per-ped skeletal bone streaming or `AnimWireSnapshot` layering for ambient traffic NPCs (ambient NPCs stay driven by native AI tasks/locomotion/seat/combat/flags).

---

## 2. Gate 2 — Engine-First Analysis, Real-World Precedents & Verified Physical Limits

### 2.1 Real-World Precedents (Why Prior Approaches Worked or Failed)

| Precedent / Production Pattern | What Works in Production | Known Failure Modes / Dead Ends Avoided |
|---|---|---|
| **Mature Open-World Multiplayer Spatial Replication Frameworks** | Server-authoritative **presence set** decoupled from **kinematics refresh rate**; spatial interest ring + priority/distance accumulator (weighted round-robin) updates nearby/fast/combat entities at `10–15 Hz` and distant/stationary entities at `0.5–2 Hz` without dropping membership. | Fixed low entity quotas (`12`/`24`/`36`) leave empty cities or force owner-side deletion (`sweep_owner_surplus`); naive full-rate broadcast of 150+ entities bursts `> 1.5 Mbps` uplink and collapses WAN links. |
| **Classic Replication-Graph & Priority-Accumulator Architectures** | Relevance + priority accumulation guarantees starvation-free rotation under hard per-tick MTU budgets; explicit reliable creation/destruction (or epoch-checked presence manifests) prevents silent disappearance under UDP packet loss. | Using short UDP silence timeouts (`4.5 s`) as implicit despawn causes live slow-tier entities to pop out/in whenever 2 consecutive keepalives drop on lossy WAN. |
| **Prior `larp-coop` Phase 4 (`alpha.52–beta.2`, `DECISIONS.md`)** | Host-pinned single zone owner per cell, `20 m` hysteresis + `5 s` dwell, `pop_type 1..=6` filtering, linked vehicle-before-occupant ordering, `IsPedLawEnforcement`, in-place mirror-to-shared vehicle promotion, `SetEntityAsMissionEntity` + `SetEntityAsNoLongerNeeded` cleanup, `VehDamageLedger` baseline masking. | Hard `PopProfile` caps (`6/12`, `12/24`, `20/36`), Owner traffic throttling (`owner_density_cap` + `sweep_owner_surplus`), fixed `36/20` IPC arrays, `15 Hz` unrotated full-keyframe uplink, `350/450 ms` ultra-slow spawn ramp, `32`-frame reliable window congestion on bulk `VehicleAppearance`, and `4.5 s` timeout-based silent eviction. |

### 2.2 Verified Physical Engine Limits (Build `1.0.2.1`) vs. Unverified Items

Every physical ceiling below is verified directly against existing repository binary constants (`crates/larp-coop-dll/src/layout.rs`, `health.rs`, `pool.rs`, `shield.rs`); items requiring a live DLL spike are explicitly marked **Unverified / Needs Spike**:

| Resource / Pool | Verified Value / Source | Practical Meaning for Full Population | Status |
|---|---|---|---|
| **Script/Mission Vehicle Cap (`VEHICLE_SCRIPT_COUNT`)** | **`100` hard engine cap** (`< 0x65`, `layout.rs:339-341`, `health.rs:19`) | Shared vehicles (`<= 8`) + active story/mission vehicles (`~5–20`) + dormant recycle pool (`8`) + live mirrored vehicles (`SetEntityAsMissionEntity`) **all share this 100-slot ceiling**. Practical safe ceiling for live mirrored vehicles is **`~64–76`** (guarded by live `script_vehs` / `veh_pool_pct`). | **Verified (binary)** |
| **Pending Async Vehicle Creation Table (`PENDING_VEH_SET_OFF`)** | **`100` hard cap** (`PENDING_VEH_CAP = 100`, `PENDING_VEH_GUARD = 60`, `layout.rs:344-350`) | Overflowing `100` pending async vehicle creations corrupts the object lock at `+0x3428`. Guest materialization **must** preserve the `PENDING_VEH_GUARD = 60` gate. | **Verified (binary)** |
| **Ped Capacity Guardrail (`PED_POOL` / `ENGINE_PED_CAP`)** | **`600` guardrail** (`health.rs:21`), live `(used, capacity)` read dynamically from `PED_POOL` header (`layout.rs:338`) | Ample room for all active shared-zone NPCs (`40–180` typical); dynamic `ped_pool_pct` (`< 75%` halt / `< 80%` hard shield) protects against overflow. | **Verified (binary + runtime header)** |
| **Vehicle Pool & Script Ref Pool (`VEHICLE_POOL`, `SCRIPT_REF_POOL`)** | Live `(used, capacity)` read dynamically from pool headers (`layout.rs:337,352`) | Both feed `HealthGate` (`POOL_CEILING_PCT = 80%`, `POP_WATERMARK_HALT_PCT = 75%`). | **Verified (runtime header)** |
| **Concurrent `RequestModel` Budget (`ModelBudget`)** | **`MAX_INFLIGHT_MODELS = 2`** (`shield.rs:10`) | Caps simultaneous model loads across stand-ins, shared vehicles, and mirrored population. Under `Full` with 30–60 unique models, keeping `2` serializes cold ramp-in; whether `4–6` is safe on streaming allocator is **Unverified / Needs Spike**. | **Verified (`2`); raising >2 Unverified / Needs Spike** |
| **Non-Mission Mirrored Vehicle Persistence** | Currently every mirror is pinned via `SetEntityAsMissionEntity` (`world.rs:1954`) | Leaving mirrored traffic unpinned (`pop_type != 7`) to bypass the `100` script-vehicle cap risks the engine deleting mirrored cars arbitrarily; feasibility is **Unverified / Needs Spike**. Network/IPC design does **not** depend on bypassing `100`. | **Unverified / Needs Spike** |
| **Ambient Ped Visual Variation / Outfit Hash Capture** | Currently `PopPedSlot` carries `model_hash` only; mirrors spawn with variation `0` / fallback (`world.rs:2150`) | Network/IPC schema reserves `variation_hash: u32` (`0` = unspecified/honest fallback) so once a fast, stall-free read-only ped variation/seed probe is verified in DLL, identity upgrades seamlessly with zero ABI churn. | **Unverified / Needs Spike (honest `0` default)** |

---

## 3. Complete 100% Bottleneck / Funnel Audit (`Embudo` Inventory)

Tracing a single world entity from the Owner's engine pools through IPC, uplink, UDP wire, Server `ZoneAuthority`, downlink, Guest IPC, and Guest DLL materialization exposes **27 concrete bottlenecks across 8 stages**. Eliminating arbitrary quotas requires fixing **every** funnel below — raising just one cap (e.g., `MAX_POP_PEDS`) would immediately hit the next wall downstream.

```mermaid
flowchart LR
    S1["1. Engine Pools\n100 script veh\n600 ped cap"] --> S2["2. Owner DLL Scan\nworld.rs: cap 20/36\ndensity throttle\nsurplus sweep"]
    S2 --> S3["3. Owner IPC\nMAX_POP 20/36\nQUEUE_CAP 64\nVEH_LOOK 32"]
    S3 --> S4["4. Owner Client\n15 Hz full dump\nalways keyframes\nno rotation"]
    S4 --> S5["5. Wire & Reliable\nPopProfile 0..3\n18/batch MTU\n32-bit ack_bits"]
    S5 --> S6["6. Server Zones\ncaps 6..36\nramp 350/450 ms\n4.5s stale prune"]
    S6 --> S7["7. Guest Client\n4.5s stale drop\nBTreeMap trunc\nveh_look_asm 64"]
    S7 --> S8["8. Guest DLL\nspawn 250/350 ms\n2 inflight models\ndormant 8/16"]
```

### Complete 27-Bottleneck Register (Exact Code Evidence)

| # | Stage | Exact Location & Verified Limit | Failure Mode Beyond `36` Peds / `20` Vehicles | Required Fix in Full-Population Design |
|---|---|---|---|---|
| **B1** | 1. Engine | `layout.rs:339-341`, `health.rs:19`: `VEHICLE_SCRIPT_COUNT < 101` (`100` hard cap) | Mirroring `> ~75` mission-pinned vehicles + shared + story vehicles crashes/rejects vehicle creation. | Enforce live pool/script-vehicle headroom telemetry & graceful proximity deferral (never crash, never silent). |
| **B2** | 1. Engine | `layout.rs:344-350`: `PENDING_VEH_CAP = 100`, `PENDING_VEH_GUARD = 60` | Bursting async vehicle asks overflows table and corrupts lock `+0x3428`. | Keep `PENDING_VEH_GUARD = 60` strictly intact; report `dll_pending_veh_guard` deferral count. |
| **B3** | 1. Engine | `shield.rs:10`: `MAX_INFLIGHT_MODELS = 2` | 40+ distinct models serialize at `2` concurrent loads -> slow initial convergence. | Prioritize nearest/unique models; optionally spike `4` in DLL later; report `dll_model_budget_busy`. |
| **B4** | 2. Owner DLL | `world.rs:1090, 1472-1473`: `veh_limit = max_vehs.min(MAX_POP_VEHS)` (`20`), `ped_limit = max_peds.min(MAX_POP_PEDS)` (`36`) | Hard truncates Owner's live world at `20` cars / `36` peds. | Under `PopProfile::Full`, capture ALL eligible active entities up to structural IPC table (`128` vehs / `256` peds). |
| **B5** | 2. Owner DLL | `world.rs:1099-1107, 1299-1393`: `owner_density_cap` + `sweep_owner_surplus` | Actively throttles Owner traffic density to `0.0` and **deletes** Owner's own cars beyond `12`/`20`! | Under `Full`, disable artificial density cap and `sweep_owner_surplus` completely (only real pool safety guardrails remain). |
| **B6** | 2. Owner DLL | `world.rs:57-59`: `OWNER_SCAN_RANGE_M = 110 m` / `OWNER_EXIT_RANGE_M = 135 m` vs. server `SHARED_SCOPE_DIST_M = 150 m` / `SCOPE_EXIT_DIST_M = 190 m` | Entities `110–150 m` from anchors are skipped on Owner even when inside server scope. | Align Owner capture radius (`145 m` admit / `170 m` sticky exit around multi-player anchors) with server `150 m / 190 m` scope. |
| **B7** | 2. Owner DLL | `world.rs:1637-1640`: unpublished-vehicle occupants silently dropped | Any NPC inside a car past rank `20` vanishes silently with zero counter. | Removing the 20-vehicle cutoff keeps occupants linked; any physical-overflow drop increments `excl_orphan_occupant`. |
| **B8** | 2. Owner DLL | `world.rs:1575, 1791` + `coop-ipc/src/lib.rs:61`: individual `IpcEvent::pop_despawn` pushed onto shared `QUEUE_CAP = 64` SPSC ring | Bulk despawn of `> 64` entities (cell leave, highway drive, pause) overflows `game_to_client` -> dropped despawns -> `4.5 s` ghosts! | Move despawns off the 64-slot generic event ring onto a dedicated `PopDespawn` ring or snapshot-diff detection inside `coop-client` (zero `game_to_client` overflow!). |
| **B9** | 2. Owner DLL | `world.rs:2150`, `PopPedSlot`: zero ped variation/outfit identity; `VEH_LOOK_QUEUE_CAP = 32` (`coop-ipc:50`) | Burst of `> 32` new vehicles drops `VehLookSlot` appearances; NPCs have no variation field. | Reserve `variation_hash: u32` on `PopPedSlot`; expand `VEH_LOOK_QUEUE_CAP` (`32 -> 128`) or pace DLL look pushes by `look_hash` dirty queue. |
| **B10** | 3. IPC ABI | `coop-ipc/src/lib.rs:42,44`: `MAX_POP_PEDS = 36`, `MAX_POP_VEHS = 20`; `ped_count: u8`, `veh_count: u8` | Structural IPC ceiling blocks `> 36` peds / `> 20` vehicles (`u8` also caps at `255`). | IPC v27: `MAX_POP_PEDS = 256`, `MAX_POP_VEHS = 128`, `u16` counts (`ped_count: u16`, `veh_count: u16`), plus `PopFunnelTelemetry` blocks. |
| **B11** | 4. Owner Client | `client.rs:40, 2176-2233`: `POP_SEND_MS = 66 ms` dumps **100%** of `LocalPopSnapshot` with `model_hash != 0` every tick | At 160 peds + 80 vehs: `14` packets × `15 Hz` = `210 pkt/s` (`~1.7 Mbps` uplink burst!). | Add client-side **4-Tier Weighted Deficit Round-Robin Scheduler** + uplink model-hash keyframe suppression + delta suppression + per-tick datagram cap (`<= 6` pkt/tick -> `~250–360 kbps`). |
| **B12** | 4. Owner Client | `client.rs:2183-2232`: no local presence-diff or explicit despawn generation if DLL ring drops | Relies on 64-slot `game_to_client` ring for every despawn. | Client diffs consecutive `LocalPopSnapshot` active `(net_id, gen)` sets and synthesizes authoritative `PopDespawn` chunks directly — immune to `QUEUE_CAP` drops! |
| **B13** | 5. Wire Proto | `coop-proto/src/lib.rs:357-402`: `PopProfile` has only `Off/Light/Medium/Heavy` (`0..=3`) | Cannot express uncapped `Full` profile on wire or CLI. | Add `PopProfile::Full = 4` (`Wire v28`) with explicit migration rules for legacy `0..=3`. |
| **B14** | 5. Wire Proto | `coop-proto/src/lib.rs:63,65,1485-1528`: `MAX_POP_PED_BATCH = 18`, `MAX_POP_VEH_BATCH = 18` (`42 B` delta / `50 B` keyframe per entity) | Uncompressed `f32` vel/rot wastes `12–18 B/entity`; no `entity_gen` or `tier` hint on wire. | Wire v28 compact entity record (`quantized i16 vel/rot` or compact `34–38 B` delta / `42–46 B` keyframe + `gen: u8` + `tier: u8` + `look_hash: u32` on keyframe) packs **`22–26` entities per 1050 B datagram**! |
| **B15** | 5. Wire Proto | `coop-proto/src/lib.rs:67,1697-1708`: `MAX_POP_DESPAWN_IDS = 128` silent `.min(128)` truncation | Retiring `> 128` peds in one `PopDespawn` silently drops IDs `129..256`! | Helper `pop_despawn_chunks()` splits arbitrary despawn lists cleanly into `<= 128`-ID reliable frames. |
| **B16** | 5. Reliable | `reliable.rs:158`, `client.rs:1235`: **32-bit `ack_bits` sliding window** (`<= 32` in-flight reliable frames) | Burst of 60 `VehicleAppearance` (`2–4` chunks each = `120–240` frames) clogs the 32-frame window and head-of-line blocks `PopDespawn`, `ZoneAssignment`, `VehicleSpawned`, `PlayerJoined` by `2–4 s` on WAN! | Priority-paced outbound cosmetic queue (`<= 2` `VehicleAppearance` chunks / `100 ms` per peer; control/despawn/shared-veh always jump ahead) + inline `look_hash` deduplication (skip look chunks when default/matching). |
| **B17** | 6. Server Zones | `zones.rs:173-201`: `PopulationProfile::caps()` hard-caps `(6,12)/(12,24)/(20,36)` and `effective_cap` slashes caps `60%/30%/50%` | Refuses to replicate entities past 20/36 and artificially drops half the city on brief FPS dips. | `PopulationProfile::Full` sets structural ceiling `(128, 256)` with **no artificial quota**, modulating **cadence & spawn pacing** (not deleting already-spawned entities) under mild FPS dips, and pausing new spawns only at real pool safety ceilings (`>= 75%` / `script_vehs` headroom). |
| **B18** | 6. Server Zones | `zones.rs:59-61`: `PED_SPAWN_INTERVAL_MS = 350 ms`, `VEH_SPAWN_INTERVAL_MS = 450 ms` (doubled on low FPS!) | Spawning 100 peds takes **`35 s`** (`70 s` at low FPS); 60 cars takes **`27 s`**! | Adaptive health-gated spawn pacing: `60–100 ms/ped`, `100–150 ms/veh` when pools `< 50%` and `fps_ok`, stepping smoothly to `200/300 ms` at `50–65%`, `350/450 ms` at `65–74%`, halt at `>= 75%` -> 100 peds + 60 cars converge in **`~6–9 s`** safely! |
| **B19** | 6. Server Zones | `zones.rs:68, 1082-1116` + `server.rs:63, 2509`: `POP_ENTITY_STALE_MS = 4_500 ms` vs. `DELTA_KEEPALIVE_MS = 2_000 ms` | Losing 2 slow-tier packets or rotating Tier 3 at `> 2 s` triggers `prune_stale_entities` -> live entity silently despawns and flashes back! | Decouple **Presence** from **Kinematics**: Owner sends periodic `PopPresenceManifest` (epoch + compact presence bitset/chunked IDs every `2 s`); server retires an entity ONLY on explicit `PopDespawn`, cell/owner loss, or `2` consecutive manifest misses (`>= 6–10 s` grace, never mid-rotation!). |
| **B20** | 6. Server | `server.rs:524, 2128, 2237`: `pop_veh_looks_pending <= 128`, `pop_veh_damage_pending <= 128`, `MAX_PEER_POP_TOMBSTONES = 256` | High-density highway churn overflows `256` tombstones or `128` pending looks -> delayed UDP resurrection or lost car paint/mods. | Scale `pop_veh_looks_pending` / `pop_veh_damage_pending` to `256` (with LRU eviction) and `MAX_PEER_POP_TOMBSTONES` to `1024` (bounded by `2 * presence_lease_ms`). |
| **B21** | 6. Server | `server.rs:2471-2496`: `reconcile_population_ids()` instantly wipes 100% of entities on authority migration | Cell handoff blinks the entire world out and restarts spawn ramp from zero. | Add **`1_500 ms` Spatial Handover Grace Window**: NewOwner matches `(model_hash, pos <= 4 m, vel <= 3 m/s)` onto existing canonical IDs (zero flash); unmatched leftovers despawn explicitly after grace. |
| **B22** | 7. Guest Client | `client.rs:41, 2439-2462`: local `POP_STALE_MS = 4_500 ms` timeout + local tombstone | Despawns live slow-tier entities while server still considers them known (`model_hash == 0` deltas dropped -> pop-out/pop-in flicker!). | **Eliminate short client-side auto-expiry while connected**: Guest client holds live presence until server sends explicit `PopDespawn`, `ZoneAssignment` solo/owner/off, or server connection resets (safety fallback ceiling `>= 30 s` only if presence heartbeat stalls). |
| **B23** | 7. Guest Client | `client.rs:2476, 2498`: `zip(self.pop_peds.values())` writes in arbitrary `net_id` order and truncates past `36`/`20` | Under high counts, closer/police entities with higher `net_id` get truncated off IPC while distant parked cars with low `net_id` stay! | Expand IPC to `256/128` **AND** sort overflow selection strictly by `(priority_rank, distance_to_local_player, net_id)` + increment `cli_ipc_table_full` if ever exceeded. |
| **B24** | 7. Guest Client | `client.rs:1650`: `veh_look_asm` capped at `64`; `client.rs:45,50`: fixed `POP_INTERP_DELAY_MS = 100 ms` & `POP_MAX_COAST_MS = 240 ms` | Look assembly drops above 64 vehicles; Tier 2 (`250 ms`) moving vehicles freeze between updates when jitter pushes gap `> 240 ms`. | Raise `veh_look_asm` cap to `256` (preserving shared-vehicle eviction immunity); make `PopVehInterp`/`PopPedInterp` coast horizon tier-aware (`Tier 0/1: 240 ms`, `Tier 2: 480 ms`, `Tier 3: 0 ms` stationary hold). |
| **B25** | 8. Guest DLL | `pool.rs:17-27`: `MAX_DORMANT_PEDS = 16`, `MAX_DORMANT_VEHS = 8`, `POP_PED_SPAWN_MIN_MS = 250 ms`, `POP_VEH_SPAWN_MIN_MS = 350 ms` | Slow materialization and frequent destroy/recreate churn when `> 40` models circulate. | Coordinate adaptive DLL pacing with server (`pool_pct`-aware) and expand `MAX_DORMANT_PEDS = 32` (keeping `MAX_DORMANT_VEHS <= 8` or dynamic so dormant cars never steal from the `100` script-vehicle cap!). |
| **B26** | 8. Guest DLL | `world.rs:893-915` vs. `vehicles.rs:1015-1041`: `promoted` dedup relies on local `15 s` timer without server-side atomic unlink | Brief 1–2 RTT duplicate window on 3rd/4th clients when Guest A steals a mirrored car before Owner sees `VehicleSpawned`. | Add `promoted_pop_net_id: u16` to `VehicleRegister`: server atomically retires `PopVeh` + broadcasts `PopDespawn` before `VehicleSpawned` to ALL clients! |
| **B27** | All Stages | `world.rs:1118,1173` (`15 s` text log only; zero structured funnel counters) | Impossible to tell why a specific NPC or car did not materialize on Guest. | Add structured `PopFunnelTelemetry` across Owner DLL -> IPC -> Client -> Server -> Guest Client -> Guest DLL + `inspect --json`. |

---

## 4. Gate 3 — Conflict Audit & Preservation List

### 4.1 Competing Owners & Single-Owner Invariants
1. **Mirrored Traffic vs. Shared Vehicles (`VehicleRegister` / `VehicleSpawned`)**:
   - *Conflict*: A mirrored street car entered by a Guest transitions from `WorldPop` ownership to `SharedVehicles` ownership.
   - *Single-Owner Rule*: `VehicleRegister { promoted_pop_net_id }` makes the **server** the atomic handoff point. Once promoted, `ZoneAuthority` immediately removes `canon_pop_id`, records a promotion tombstone, and emits `PopDespawn` strictly ahead of `VehicleSpawned` (guaranteeing `pkt_num(PopDespawn) < pkt_num(VehicleSpawned)`). The Owner's DLL moves the vehicle into `protected_vehs` on `VehicleSpawned` so it can never be re-published as a `PopVeh`.
2. **Vehicles vs. Seated Occupants (Drivers & Passengers)**:
   - *Conflict*: Spawning an NPC seated in `veh_net_id` before the vehicle exists drops the NPC onto the road or duplicates drivers.
   - *Single-Owner Rule*: Server `plan_recipient_ops` and wire emission ALWAYS emit `PopVehBatch` before `PopPedBatch`, ALWAYS promote the parent vehicle before its occupants, and Guest DLL holds seated peds in `dll_waiting_parent_veh` (counted explicitly in telemetry) until `MirrorVehStage::Here`.
3. **Mirrored Population vs. Story Mission Entities (`Beta.1 Option B` / `MissionWingman`)**:
   - *Conflict*: Ambient sweeper or pool eviction must never delete story/mission entities (`pop_type >= 7` or `in_mission && IsEntityAMissionEntity`).
   - *Single-Owner Rule*: Mission entities always receive Tier 0 priority, are strictly excluded from ambient sweeps and parked-car eviction, and carry `MISSION_FRIENDLY` / `MissionHostile` / `MissionLocked` flags end-to-end.
4. **Mirrored Police vs. Local Native Police Dispatch (`SharedWanted`)**:
   - *Conflict*: Local random cops spawning on Mirror duplicate the Owner's police units and cause divergent chases.
   - *Single-Owner Rule*: Owner runs 100% native police dispatch and classifies all law enforcement via `IsPedLawEnforcement` / siren / cop group as Tier 0 (`wanted > 0`) or Tier 1 (`wanted == 0`). Mirror suppresses local random cop generation (`SetCreateRandomCops(false)`, `EnableDispatchLaw2(false)`) while leaving `SetPoliceIgnorePlayer(false)` so mirrored police engage every player equally.
5. **Bulk Population Traffic vs. Player Movement / Beta.2 Option B Animations**:
   - *Conflict*: High-volume population UDP batches or `VehicleAppearance` reliable chunks must NEVER starve `PlayerState` (`50 Hz`, carrying `AnimWireSnapshot`) or control-plane reliable messages (`PlayerJoined`, `Welcome`, `StoryState`, `AnimSnapshot`, `PopDespawn`).
   - *Single-Owner Rule*: Strict outbound pacing budgets on `Pop*Batch` (`<= 6` datagrams per `66 ms` tick) and priority lane separation on `ReliableChannel` (control lane ahead of cosmetic `VehicleAppearance` lane, max `2` cosmetic chunks per `100 ms`).

### 4.2 Preservation List (100% Untouched Working Subsystems)
- Beta.2 Option B player animation replication (`LocalAnimSlot`, `RemoteAnimTable`, `AnimWireSnapshot`, `ReliableMsg::AnimSnapshot`).
- Block-1 native on-foot player locomotion, crouching, jumping, climbing, swimming, and boat-deck lock.
- Shared vehicle physics, wheelies, aircraft banking, boat waves, and `VehDamageLedger` bidirectional damage.
- Story Mode (`StoryCoordinator`, `StorySnapshot`) and spatial-zone solo zero-overhead mode (`> 180 m` -> `solo = true`, zero population packets).
- Single-instance OS IPC lock, `ReplayGuard`, `LCRBOT01..06` bot recordings, and release updater.

---

## 5. Gate 5 — Architectural Options, Trade-Off Matrix & Kill Criteria

### Option A — Minimal Cap Bump Only (Not Recommended)
Raise `MAX_POP_PEDS` / `MAX_POP_VEHS` to `128 / 64` and add `PopProfile::Full`, keeping current `15 Hz` unrotated full-keyframe uplink, `4.5 s` stale timeouts, `350/450 ms` spawn ramp, and unpaced `VehicleAppearance`.
- **Why it fails**: `> 1.3 Mbps` uplink bursts saturating WAN, `35–45 s` convergence ramp, silent pop-out/pop-in on packet loss, `ReliableChannel` 32-slot lockup on `> 16` vehicles, and zero funnel diagnostics.

### Option B — Full-Presence Priority-Rotated Replication + Explicit Epoch/Removal + Paced Metadata (Recommended)
1. **`PopProfile::Full = 4`** as the new default for new sessions, with explicit non-destructive handling of legacy `0..=3` profiles (zero `.ini` writes).
2. **Presence vs. Kinematics Decoupling**: Authoritative entity membership maintained via explicit `PopDespawn` (chunked `<= 128` IDs) + `2 s` `PopPresenceManifest` digest reconciliation; kinematics rotate smoothly across **4 priority tiers** (Weighted Deficit Round-Robin) so **no entity ever disappears from waiting its turn**.
3. **Structural IPC/Wire Headroom Above Physical Limits**: `IPC v27` (`MAX_POP_PEDS = 256`, `MAX_POP_VEHS = 128`, `u16` counts, `entity_gen`, `variation_hash`, `PopFunnelTelemetry`) and `Wire v28` (compact quantized `PopPedBatchV2`/`PopVehBatchV2`, `PopPresenceManifest`, `VehicleRegister.promoted_pop_net_id`, priority-paced cosmetic `VehicleAppearance`).
4. **Adaptive Health-Gated Pacing & Spatial Authority Handover**: Health-aware spawn pacing (`60–150 ms` when healthy, backing off smoothly at `60–74%`, halting at `>= 75%` / `PENDING_VEH_GUARD`), plus `1.5 s` spatial match-before-retire grace on cell ownership migration.
5. **End-to-End Conservation Telemetry**: Every detected entity accounted for across all 6 pipeline stages + exact per-reason exception counters.

### Option C — Distributed Multi-Owner Sub-Cell Sharding + Custom Delta Bitstream (Not Recommended)
Split each `128 m` cell into sub-cells with multiple concurrent publishers and bit-level arithmetic delta compression.
- **Why it is unnecessary**: Adds severe split-brain duplicate hazards when two players look at the same street intersection (`< 150 m`), high complexity for a 2–4 player co-op mod, and poor rollback isolation.

### Trade-Off Matrix

| Criterion | Option A (Cap Bump) | Option B (Recommended) | Option C (Multi-Owner Bitstream) |
|---|---|---|---|
| **Native Feel & Completeness** | Poor (35 s ramp, flickers on loss) | **High** (full shared zone, smooth rotation, zero turn-expiry drops) | High, but seam-flicker risk |
| **WAN Resilience (120–250 ms + loss)** | Fails (`> 1.3 Mbps` spikes, reliable HOL blocking) | **Strong** (`~210–350 kbps`, paced reliable lane, loss-tolerant presence) | Moderate (complex split-brain recovery) |
| **Engine Pool Safety** | Risky (no feedback loop / telemetry) | **High** (strict verified `100` script-veh & `75%` pool shields + full telemetry) | Moderate |
| **Scalability (>120 peds, >60 vehs)** | Fails | **Proven by math** (bounded `<= 6 pkt/tick` regardless of total count) | High |
| **Implementation & Rollback Cost** | Low | **Low–Moderate** (pure deterministic core + clean profile fallback `Full -> Heavy/Off`) | Very High |

### Explicit Kill Criteria for Option B
Stop and pivot/fallback immediately if ANY of the following triggers during synthetic or live spike testing:
1. **Bandwidth Blowup**: Steady-state `120 peds + 60 vehicles` exceeds **`500 kbps`** per peer or **`60 pkt/s`** on `coop-server` downlink, or delays `PlayerState` / Beta.2 Option B animation delivery (`> +15 ms` p95 jitter added).
2. **Reliable Control Starvation**: Bulk `VehicleAppearance` or `PopDespawn` bursts cause `ReliableChannel` in-flight depth to saturate `32` slots or delay `PlayerJoined` / `ZoneAssignment` / `VehicleSpawned` by `> 2 RTTs`.
3. **Rotation Ghosting or Disappearance**: Any synthetic run (`> 36` peds & `> 20` vehicles under `10%` loss / `250 ms` RTT) shows `> 0` entities disappearing solely due to waiting for a rotation turn, or `> 0` unexplained conservation gaps in `PopFunnelTelemetry`.
4. **Engine Pool Regression (Live DLL Phase)**: Mirrored vehicles cause `VEHICLE_SCRIPT_COUNT > 85` or `PENDING_VEH_SET > 60` or `veh_pool_pct >= 80%` without halting cleanly and reporting the exact deferral reason.

---

## 6. `PopProfile::Full` Default & Explicit Non-Destructive Migration Policy

### 6.1 Updated `PopProfile` Enum (`Wire v28` / `IPC v27`)

| Wire/IPC ID | Name | Aliases (`parse`) | Target Cap `(vehs, peds)` | Owner Density Throttle / Surplus Sweep |
|---|---|---|---|---|
| `0` | `Off` | `"off"`, `"0"`, `"none"` | `(0, 0)` | Hard ambient suppression on all peers (shared vehicles only) |
| `1` | `Light` | `"light"`, `"1"`, `"low"` | `(6, 12)` | Legacy capped behavior (explicit opt-in / low-end hardware) |
| `2` | `Medium` | `"medium"`, `"2"`, `"med"` | `(12, 24)` | Legacy capped behavior |
| `3` | `Heavy` | `"heavy"`, `"3"`, `"high"` | `(20, 36)` | Legacy capped behavior |
| **`4`** | **`Full`** *(New Default)* | `"full"`, `"4"`, `"all"`, `"uncapped"` | **Uncapped (`(128, 256)` structural ceiling; gated only by physical pools)** | **DISABLED** (Owner runs 100% native world density; zero artificial surplus deletion) |

### 6.2 Explicit Migration Without Touching User `.ini` Files
- **Rule 1 (Zero Disk Mutation)**: Reading an existing `launcher.ini` (or starting `coop-server`) **NEVER** rewrites, migrates, or modifies the user's `.ini` file automatically on disk. Disk writes occur ONLY if the user explicitly saves settings in the Launcher UI.
- **Rule 2 (New Sessions Default to `Full`)**:
  - `coop-server --pop-profile` CLI default changes from `"medium"` to **`"full"`**.
  - `LauncherConfig::default().pop_profile` changes from `PopProfile::Medium` to **`PopProfile::Full`**.
  - An `.ini` file that omits `pop_profile=` resolves cleanly to **`PopProfile::Full`**.
- **Rule 3 (Explicit Migration of Prior `pop_profile=` Values)**:
  - `pop_profile=off` -> **ALWAYS stays `PopProfile::Off`** (user explicitly disabled open-world sync).
  - For legacy capped values (`light`, `medium`, `heavy`) found in an existing `.ini` lacking an explicit v2 lock marker (`pop_profile_pin=1`), two clean explicit policies are presented for Gate 6 approval:
    - **Policy M1 (Recommended — Explicit In-Memory Upgrade of Legacy Default + Audit Notice)**:
      - If `.ini` has `pop_profile=medium` (the old untouched default) and no `pop_profile_pin=1`, upgrade **in memory only** to `PopProfile::Full` for the launched session and log `pop_profile: migrated legacy default 'medium' -> 'full' in memory (ini untouched)`.
      - If `.ini` has `pop_profile=light` or `heavy` (explicitly changed away from the old default by the user), honor it as-is in memory and display a non-intrusive status note ("Legacy capped profile active; select Full for uncapped zone sync").
      - Only if the user explicitly clicks Save in Launcher UI does `pop_profile=full` (or `pop_profile=light` + `pop_profile_pin=1`) get written.
    - **Policy M2 (Strict Literal Parse + Explicit Upgrade Banner)**:
      - Every existing `pop_profile=light|medium|heavy` in an existing `.ini` is parsed literally as its legacy enum (`1`/`2`/`3`); only new configs / missing keys / `--pop-profile full` use `Full`, with a 1-click "Switch to Full" banner in the Launcher UI.

---

## 7. Complete IPC v27 & Wire v28 API Specification

### 7.1 Shared-Memory IPC ABI Proposal (`IPC v27`, `LARPC27\0`)

> All structs remain `#[repr(C)]`, zero implicit padding, identical byte size/alignment on Linux x86_64 and Windows x86_64, enforced by compile-time `size_of` / `align_of` / `offset_of` assertions. Beta.2 Option B animation regions (`LocalAnimSlot` / `RemoteAnimTable`) remain **100% unchanged** in layout and semantics.

#### Updated Structural Constants
```rust
pub const MAGIC: [u8; 8] = *b"LARPC27\0";
pub const VERSION: u32 = 27;

pub const MAX_POP_PEDS: usize = 256;       // was 36 (covers > 100% of typical 40-180 shared-zone peds)
pub const MAX_POP_VEHS: usize = 128;       // was 20 (exceeds verified 100 script-vehicle physical cap)
pub const VEH_LOOK_QUEUE_CAP: usize = 128; // was 32 (absorbs full-zone initial vehicle appearance bursts)
pub const QUEUE_CAP: usize = 128;          // was 64 (extra margin; pop despawns no longer use generic event ring)
```

#### Extended Entity Slots (Zero Implicit Padding)
```rust
/// One world pedestrian slot in shared memory (64 bytes, 8-byte aligned).
#[repr(C)]
pub struct PopPedSlot {
    pub active: u8,
    pub kind: u8,            // PopPedKind (0=Ambient, 1=Police, 2=MissionHostile, 3=Combat, 4=MissionFriendly)
    pub seat: i8,            // -1 driver, 0..=7 passenger
    pub priority_tier: u8,   // 0=Immediate, 1=Near, 2=Mid, 3=Far/Stationary
    pub net_id: u16,         // Stable owner-local (LocalPop) or canonical server (RemotePop) ID
    pub entity_gen: u16,     // Monotonic per-ID generation preventing rapid-reuse conflation
    pub veh_net_id: u16,     // Linked vehicle net_id (0 = on foot)
    pub flags: u16,          // pop_pflag::*
    pub health: u16,
    pub max_health: u16,     // Explicit max health (default 200 if unknown)
    pub weapon: u32,
    pub variation_hash: u32, // 0 until read-only ped variation probe verified (never fabricated)
    pub model_hash: u64,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub age_ms: u32,         // Time since last kinematics sample (NOT an auto-despawn timer!)
} // size = 64 B (exact, 0 implicit padding)

/// One world vehicle slot in shared memory (64 bytes, 8-byte aligned).
#[repr(C)]
pub struct PopVehSlot {
    pub active: u8,
    pub kind: u8,            // PopVehKind (0=Ambient, 1=Police, 2=MissionLocked)
    pub veh_kind: u8,        // VehicleKind (0=Ground, 1=Bike, 2=Boat, 3=Air)
    pub steer_i8: i8,
    pub net_id: u16,
    pub entity_gen: u16,     // Monotonic per-ID generation
    pub flags: u16,          // vflag::*
    pub priority_tier: u8,   // 0..=3 rotation tier
    pub _pad0: u8,
    pub look_hash: u32,      // Compact visual digest for dedup & fast cache matching
    pub model_hash: u64,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub rot: [f32; 3],
    pub age_ms: u32,
} // size = 64 B (exact, 0 implicit padding)
```

#### Structured Funnel & Exception Telemetry (`PopFunnelCounters`, 128 B each)
```rust
/// Fixed-size zero-allocation funnel & exception accounting for one endpoint (128 bytes).
#[repr(C)]
pub struct PopFunnelCounters {
    pub snapshot_seq: u32,
    pub pop_epoch: u32,
    // Funnel totals (peds / vehicles / police / mission)
    pub peds_detected: u16,
    pub peds_eligible: u16,
    pub peds_emitted_or_received: u16,
    pub peds_materialized: u16,
    pub vehs_detected: u16,
    pub vehs_eligible: u16,
    pub vehs_emitted_or_received: u16,
    pub vehs_materialized: u16,
    pub police_detected: u16,
    pub police_emitted_or_materialized: u16,
    pub mission_detected: u16,
    pub mission_emitted_or_materialized: u16,
    // Explicit per-reason exception / deferral breakdown (cumulative or live-frame counts)
    pub excl_player_or_standin: u16,
    pub excl_shared_veh_dedup: u16,
    pub excl_dormant_pool: u16,
    pub excl_non_human_or_invalid: u16,
    pub excl_out_of_scope: u16,
    pub excl_orphan_occupant: u16,
    pub excl_ipc_table_full: u16,
    pub defer_loading_model: u16,
    pub defer_asking_vehicle: u16,
    pub defer_waiting_parent_veh: u16,
    pub defer_pool_watermark_halt: u16,
    pub defer_pending_veh_guard: u16,
    pub defer_model_budget_busy: u16,
    pub defer_spawn_rate_queued: u16,
    pub defer_cutscene: u16,
    pub defer_promoted_local: u16,
    pub srv_ramp_queued: u16,
    pub srv_pool_scaled_or_halted: u16,
    pub srv_despawn_explicit_total: u32,
    pub srv_despawn_scope_total: u32,
    pub srv_despawn_promoted_total: u32,
    pub srv_despawn_manifest_expired_total: u32,
    pub cli_rotation_turns_completed: u32,
    pub cli_look_asm_evicted_total: u32,
    pub script_veh_used: u16,
    pub script_veh_cap: u16,
    pub pending_veh_used: u16,
    pub pending_veh_cap: u16,
    pub _reserved: [u8; 20],
} // size = 128 B (exact)
```

#### Updated Snapshot Regions (`LocalPopSnapshot` & `RemotePopSnapshot`)
```rust
#[repr(C)]
pub struct ZoneControlState {
    pub cell_x: i16,
    pub cell_y: i16,
    pub owner_id: u8,
    pub profile: u8,          // 0=Off, 1=Light, 2=Medium, 3=Heavy, 4=Full
    pub solo: u8,
    pub is_owner: u8,
    pub ped_count: u16,       // u16 (supports 0..=256)
    pub veh_count: u16,       // u16 (supports 0..=128)
    pub pop_epoch: u32,       // Increments on cell ownership / solo-shared transitions
} // size = 16 B (same 16 B footprint!)

#[repr(C)]
pub struct LocalPopSnapshot {
    pub ped_count: u16,
    pub veh_count: u16,
    pub pop_epoch: u32,       // Mirrors ZoneControlState::pop_epoch acknowledged by Owner DLL
    pub telemetry: PopFunnelCounters, // Owner DLL detected/eligible/emitted + exclusions (128 B)
    pub peds: [PopPedSlot; MAX_POP_PEDS], // 256 * 64 = 16_384 B
    pub vehs: [PopVehSlot; MAX_POP_VEHS], // 128 * 64 =  8_192 B
} // size = 24_712 B (~24.1 KB)

#[repr(C)]
pub struct RemotePopSnapshot {
    pub zone: ZoneControlState,       // 16 B
    pub activity: ActivityState,      // 96 B
    pub server_telemetry: PopFunnelCounters, // Server/Client relayed/received + deferrals (128 B)
    pub peds: [PopPedSlot; MAX_POP_PEDS], // 16_384 B
    pub vehs: [PopVehSlot; MAX_POP_VEHS], //  8_192 B
} // size = 24_816 B (~24.2 KB)
```
- **Total IPC File Size Impact**:
  - Current `IPC v26`: `75,584 B` (`~73.8 KB`).
  - Proposed `IPC v27`: `~75.6 KB` + `42.9 KB` (pop snapshots delta) + `~75 KB` (`VEH_LOOK_QUEUE_CAP 32 -> 128` × `2` directions: optional `64` -> `+50 KB` or `128` -> `+150 KB`) + `~16 KB` (`QUEUE_CAP 64 -> 128`) = **`~185–285 KB` total memory-mapped file**!
  - Seqlock read time for `24.8 KB` contiguous `memcpy` on modern x86_64 RAM/L2 cache: **`~3–6 µs`** (completely negligible at `60–100 Hz`!).

---

### 7.2 Wire Protocol Proposal (`Wire v28`)

> Version bump `VERSION = 27 -> 28` guarantees clean fail-closed `RefuseReason::BadVersion` between incompatible builds, while `AnimWireSnapshot` (Beta.2 Option B) stays **byte-for-byte unchanged**.

#### 1. Compact Quantized `PopPedBatch` & `PopVehBatch` (More Entities per 1050 B MTU Datagram)
Every batch carries `pop_epoch: u32`, `cell_x: i16`, `cell_y: i16`, `seq: u16`, `count: u8` (`11 B` batch header; `46 B` total sealed overhead including 18 B outer header + 16 B AEAD tag + 1 B kind).

- **`PopPedState` compact wire encoding**:
  - Always present (`34 B`):
    - `net_id: u16` (2) + `entity_gen: u8` (1) + `packed_meta: u8` (`kind:3 | tier:2 | has_model:1 | has_veh:1 | has_variation:1`) (1)
    - `pos: [f32; 3]` (12 — full precision, zero quantization drift!)
    - `vel_cm_s: [i16; 3]` (6 — `1 cm/s` resolution up to `±327.67 m/s`, saves 6 B!)
    - `heading_u16: u16` (2 — `0.0055°` resolution across `[0, 2π)`, saves 2 B!)
    - `health: u16` (2) + `weapon: u32` (4) + `flags: u16` (2) + `seat: i8` (1) + `reserved: u8` (1 — or omit reserved = **`33 B`**!)
  - Conditional fields:
    - `veh_net_id: u16` (`+2 B` only when `has_veh == 1`)
    - `model_hash: u64` (`+8 B` only on Spawn / periodic `POP_KEYFRAME_MS` / model change)
    - `variation_hash: u32` (`+4 B` only when `has_variation == 1` on keyframes)
  - **Per-entity wire size**: **`33–35 B` delta**, **`41–47 B` keyframe**.
  - **Max entities per `<= 1050 B` datagram**: **`MAX_POP_PED_BATCH = 21`** (`21 × 47 + 46 = 1,033 B <= 1,050 B` worst-case keyframes; up to **`28`** pure deltas if packed dynamically by byte budget!).

- **`PopVehState` compact wire encoding**:
  - Always present (`32 B`):
    - `net_id: u16` (2) + `entity_gen: u8` (1) + `packed_meta: u8` (`kind:2 | veh_kind:2 | tier:2 | has_model:1 | has_look:1`) (1)
    - `pos: [f32; 3]` (12 — full precision!)
    - `vel_cm_s: [i16; 3]` (6 — `1 cm/s` up to `±327.67 m/s`, saves 6 B!)
    - `rot_mrad: [i16; 3]` (6 — `0.001 rad` / `0.057°` across `±π` wrapped, saves 6 B!)
    - `steer_i8: i8` (1) + `flags: u16` (2) + `damage_epoch: u8` (1)
  - Conditional fields:
    - `model_hash: u64` (`+8 B` only on keyframes)
    - `look_hash: u32` (`+4 B` only on keyframes when non-zero)
  - **Per-entity wire size**: **`32 B` delta**, **`44 B` keyframe**.
  - **Max entities per `<= 1050 B` datagram**: **`MAX_POP_VEH_BATCH = 22`** (`22 × 44 + 46 = 1,014 B <= 1,050 B` worst-case keyframes; up to **`30`** pure deltas dynamically packed under `1,050 B`!).

#### 2. Presence Manifest & Explicit Removal Messages (Zero Rotation Disappearances)
- **`UnreliableMsg::PopPresenceManifest` (new kind = `7`, sent every `2_000 ms` by Owner and echoed as summary to Guests)**:
  - Payload: `pop_epoch: u32`, `manifest_seq: u16`, `total_peds: u16`, `total_vehs: u16`, `ped_ids_crc32: u32`, `veh_ids_crc32: u32`, `chunk_idx: u8`, `chunk_count: u8`, `entries: Vec<(u16, u8)>` (chunked active `(net_id, entity_gen)` pairs — up to `300` entries fit in a single `920 B` datagram!).
  - **How it guarantees ZERO disappearances from missed turns**:
    1. Every active entity in the Owner's `LocalPopSnapshot` appears in the `2 s` presence manifest regardless of whether its kinematics tier sent a delta this tick.
    2. Server refreshes `ent.last_present_ms = now_ms` on BOTH kinematics updates AND presence manifests.
    3. Server only retires a missing entity if it is explicitly listed in `ReliableMsg::PopDespawn`, OR absent from **2 consecutive complete manifests** (`>= 4–6 s` genuine absence, catching any dropped Owner despawn without ever evicting a slow-tier entity!).
    4. Guest `coop-client` NEVER runs a `4.5 s` local drop timer while connected — Guest entities live in `pop_peds` / `pop_vehs` until explicit `ReliableMsg::PopDespawn`, `ZoneAssignment` solo/owner/off, or disconnect!

- **`ReliableMsg::PopDespawn` (upgraded with `pop_epoch: u32` + chunking helper)**:
  - Payload: `pop_epoch: u32`, `reason: u8` (`0=ExplicitOwner`, `1=ScopeExit`, `2=PromotedToShared`, `3=MigrationRetired`, `4=ManifestExpired`), `peds: Vec<u16>` (`<= 128`), `vehicles: Vec<u16>` (`<= 128`).
  - `pop_despawn_chunks()` automatically splits any despawn list `> 128` into consecutive reliable frames so zero IDs are ever truncated.

- **`ReliableMsg::VehicleRegister` (upgraded with `promoted_pop_net_id: u16`)**:
  - `0` for brand-new/unlinked vehicles; non-zero canonical `PopVeh` ID when promoting an open-world mirror in place.
  - Server atomically removes `canon_id` from `ZoneAuthority`, suppresses any pending `PopVehBatch` for it, queues `PopDespawn { reason: PromotedToShared, vehicles: [canon_id] }`, and immediately queues `VehicleSpawned` — eliminating the 1–2 RTT duplicate race across all 2–4 clients!

- **`ReliableMsg::PopTelemetryReport` (new kind = `58`, sent every `2_000 ms`, `~64 B` compact summary)**:
  - Carries Owner's `detected / eligible / emitted` + exclusion counts and Guest's `materialized` + deferral counts (`script_veh_used`, `pending_veh_used`, `defer_*`) so `coop-server` logs and `coop-client inspect --json` expose the **complete 6-stage funnel** live!

#### 3. Reliable Channel Cosmetic Pacing Lane (Fixes 32-Bit `ack_bits` Congestion)
Without breaking `ReliableChannel`'s 32-bit wire header:
- Split outbound queueing inside `coop-server` and `coop-client` into **two logical queues** feeding the single `ReliableChannel`:
  1. **Control Queue (Strict Priority, Unthrottled)**: `Hello`, `Welcome`, `PlayerJoined/Left`, `ZoneAssignment`, `PopDespawn`, `VehicleSpawned/OwnerChanged/Despawn`, `VehicleDamage`, `PopEntityImpact`, `WantedLevel`, `ReviveState`, `StoryState`, `AnimSnapshot`, `Ping/Pong`.
  2. **Cosmetic Queue (Paced Token Bucket)**: `VehicleAppearance` (`is_pop == true`) and `Appearance` chunks, admitted into `ReliableChannel` ONLY while `reliable.pending_len() < 16` AND at `<= 2` chunks per `100 ms` per peer (keeping `>= 16` of the 32 window slots permanently free for instant control/despawn delivery!).
- **Look Deduplication**: If a vehicle has default/empty look (`look_hash == 0` or `recipes.is_empty()`), emit `0` `VehicleAppearance` chunks; if the Guest already cached `look_hash` for an earlier instance, skip re-sending!

---

## 8. Priority-Rotated Batching, Cadence Tiers & Real Cost Budget

### 8.1 4-Tier Proximity + Salience Rotation Scheduler

| Tier | Eligibility Criteria (Dynamic per Entity) | Target Update Rate | Max Latency Between Turns | Guest Coast Horizon |
|---|---|---|---|---|
| **Tier 0 — Critical** | Mission entities, Police (`wanted > 0`), Combat NPCs, vehicles/peds `<= 35 m` moving `>= 12 m/s`, OR discrete state edge (seat change, siren, weapon, death, ragdoll) | **`15 Hz`** (`66 ms`) | `66–133 ms` | `240 ms` |
| **Tier 1 — Near Active** | Police (`wanted == 0`), moving vehicles + drivers `<= 75 m`, walking peds `<= 45 m` | **`10 Hz`** (`100 ms`) | `100–200 ms` | `240 ms` |
| **Tier 2 — Mid Moving** | Moving vehicles `75–150 m`, walking peds `45–110 m`, passengers `> 75 m` | **`4 Hz`** (`250 ms`) | `250–400 ms` | `480 ms` |
| **Tier 3 — Far / Stationary** | Parked empty vehicles (`< 0.4 m/s`), stationary peds, ambient entities `110–150 m` | **`1 Hz`** (`1,000 ms`, delta-suppressed to `2 s` presence manifest) | `1,000–2,000 ms` (never times out!) | `0 ms` (stationary hold) |

**Weighted Deficit Round-Robin Algorithm (Pure Deterministic Rust, Zero Starvation)**:
- Each entity maintains `due_score = (now_ms - last_sent_ms) as f32 / tier_interval_ms(entity) as f32`.
- Eligible entities with `due_score >= 1.0` (and delta changed OR keyframe due) are sorted by `(tier, -due_score, distance_m, net_id)` and packed dynamically up to `<= 1,050 B` per datagram, capped at **`MAX_POP_DATAGRAMS_PER_TICK = 6`** (`<= 3` veh + `<= 3` ped, or dynamically shared) per `66 ms` tick!
- Because `due_score` grows monotonically every tick an entity waits, **starvation is mathematically impossible**: even if 160 peds + 80 vehicles are all moving simultaneously, every single entity advances through the cursor within `<= 400–1,000 ms`, and because presence is decoupled from kinematics, **zero entities ever vanish while waiting their turn**.

### 8.2 Exact Bandwidth, Packet-Rate, Memory & CPU Cost Calculations

Assumptions:
- Typical active mix in a busy shared zone: **10% Tier 0** (`15 Hz`), **25% Tier 1** (`10 Hz`), **35% Tier 2** (`4 Hz`), **30% Tier 3** (`0.5 Hz` effective with delta suppression + `2 s` manifest).
- Compact `Wire v28` average entity size (`80%` delta `33 B`, `20%` keyframe `44 B`): **`~35.2 B/entity`**, packing **`~26` entities** per `<= 1,000 B` datagram (`46 B` framing overhead).
- Presence manifest every `2,000 ms`: `~400–850 B` (`0.5 pkt/s`, `~2–4 kbps`).
- Paced `VehicleAppearance` steady-state churn (~1 new styled car every `3 s` × `2` chunks × `420 B`): `~2.2 kbps` (`~0.7 pkt/s`).

| Shared-Zone Workload | Old Unrotated 15 Hz Full-Dump (Extrapolated) | Proposed Option B (Tiered Rotation + Wire v28) | Bandwidth Savings | Datagram Budget (`66 ms` tick) | Convergence Time (Healthy Guest) |
|---|---|---|---|---|---|
| **Baseline Busy (`60` peds + `30` vehs = `90`)** | `90 × 15 = 1,350 ent/s` -> `~75 pkt/s`, **`~630 kbps`** | `~477 ent/s` -> `~22 pkt/s`, **`~152 kbps`** (+4 kbps manifest/look = **`~156 kbps`**) | **`4.0×` lower** | `1.5 pkt/tick` (headroom: `75%`) | **`~3.5–4.5 s`** |
| **Heavy Downtown (`120` peds + `60` vehs = `180`)** | `180 × 15 = 2,700 ent/s` -> `~150 pkt/s`, **`~1,260 kbps`** | `~954 ent/s` -> `~40 pkt/s`, **`~300 kbps`** (+6 kbps manifest/look = **`~306 kbps`**) | **`4.1×` lower** | `2.7 pkt/tick` (headroom: `55%`) | **`~6–9 s`** |
| **Extreme Chase Peak (`160` peds + `80` vehs = `240`)** | `240 × 15 = 3,600 ent/s` -> `~200 pkt/s`, **`~1,680 kbps`** | `~1,272 ent/s` -> `~52 pkt/s`, **`~395 kbps`** (+8 kbps manifest/look = **`~403 kbps`**) | **`4.2×` lower** | `3.5 pkt/tick` (headroom: `42%`) | **`~8–12 s`** (veh capped by verified `100` script-veh shield!) |

- **Coexistence Overhead**: Even at Extreme Peak (`160` peds + `80` vehs), total per-peer bandwidth (`~403 kbps` + `~75 kbps` player/Option B anim/shared vehicles = **`~480 kbps`**) stays far below typical home broadband upload (`5–50 Mbps`), and `<= 52 pop pkt/s` stays well under OS UDP socket budgets.
- **CPU & RAM Cost**:
  - `ZoneAuthority` per-tick rotation scan over `256 + 128 = 384` entities: `< 40 µs` on a single core.
  - Server RAM per 4-player session (entities + per-recipient state + 1024 tombstones + 256 look caches): `< 2.5 MB`.
  - IPC file size (`IPC v27`): `~185–285 KB` (vs. `75.6 KB` today); `memcpy` time `< 6 µs`.

---

## 9. Authority Migration, Shared Vehicles, Occupants, Missions & Police

1. **Spatial Match-Before-Retire Authority Migration (`1,500 ms` grace)**:
   - When cell ownership migrates `OldOwner -> NewOwner` (pause, cutscene, pool pressure `> 75%`, low FPS, or cell departure):
     - Server bumps `pop_epoch` and enters `HandoverGrace { old_owner, new_owner, expires_ms: now + 1_500 }`.
     - Existing canonical entities remain live in `ZoneAuthority` (no immediate `PopDespawn` storm!).
     - As `NewOwner` publishes its `LocalPopSnapshot`, server matches incoming entities against `old_owner`'s un-claimed entities using strict spatial identity `(same is_veh, same model_hash, dist_3d <= 4.0 m, vel_diff <= 3.0 m/s)` (preferring closest 1:1 pairing).
     - Matched entities seamlessly re-bind `(new_owner, new_local_id) -> existing canon_id` with **zero despawn/respawn flash on Guests**!
     - At `now_ms >= expires_ms` (or immediately if `OldOwner` disconnected), any still-unclaimed `old_owner` entities receive explicit `PopDespawn { reason: MigrationRetired }`.
2. **Zero Duplicates on Shared Vehicle Promotion**:
   - Guest enters mirrored car -> DLL detaches mirror in place and pushes `VehicleRegister` carrying `promoted_pop_net_id`.
   - Server atomically retires `PopVeh` (and any unseated mirrored driver if evicted), queues `PopDespawn { reason: PromotedToShared }` BEFORE `VehicleSpawned`, and notifies all peers.
   - Owner receives `VehicleSpawned`, adds entity to `protected_vehs`, and skips it on the next `LocalPopSnapshot` scan (`excl_shared_veh_dedup += 1`).
3. **Occupant Integrity & Police / Mission Priority**:
   - Under `PopProfile::Full`, Owner captures ALL in-scope vehicles and ALL their seated occupants (`-1..max_passengers`) without the old 20-car truncation.
   - Server `plan_recipient_ops` preserves strict vehicle-before-occupant emission: if a Guest's physical vehicle pool watermark halts a new vehicle, its seated NPCs defer cleanly (`defer_waiting_parent_veh` / `srv_pool_scaled_or_halted`) rather than spawning floating pedestrians on the asphalt.
   - Mission entities and Police units always outrank ambient traffic (`Tier 0 / Priority 0–3`), ensuring gunfights and pursuits stay 100% intact even if a Guest's physical vehicle pool approaches `75%` and defers distant parked cars.

---

## 10. Synthetic Verification Plan (`> 36` Peds & `> 20` Vehicles, No Game Launch Required)

All tests below run purely deterministically (`cargo test --locked --offline`) across `coop-proto`, `coop-server`, and real multi-client `coop-client` `SimLink` harnesses (`20 / 120 / 250 ms` RTT, jitter, packet loss):

| Test ID | Scale & Network Conditions | Exact Pass Assertions |
|---|---|---|
| **`T1_full_pop_scale_64_36_and_140_72`** | Two profiles: **(a) `64` peds + `36` vehicles** and **(b) `140` peds + `72` vehicles** over real `Server` + 2 `Client`s + `SimLink` (`20 / 120 / 250 ms`, `5%` loss, `25 ms` jitter) | 100% of entities reach Guest `RemotePopSnapshot` (proving `> 36` and `> 20` end-to-end); `0` entities dropped by IPC/wire truncation; steady bandwidth `< 450 kbps`; `0` rotation-caused disappearances over `30 s`; `PopFunnelCounters` conservation `== 100%`. |
| **`T2_rotation_starvation_and_loss_liveness`** | **`160` peds + `80` vehicles** (`48` stationary Tier 3 parked cars/peds, `16` Tier 0 cops/mission, `176` Tier 1/2 traffic/peds) under `10%` loss + `3 s` burst blackout | Tier 3 entities wait `1–2 s` between kinematics turns with **`0` stale evictions / `0` pop-out flashes**; Tier 0 police maintain `>= 10 Hz` effective updates; every entity gets a turn within bounded cursor period; `PlayerState` + Beta.2 `AnimWireSnapshot` jitter stays `< +15 ms`. |
| **`T3_explicit_despawn_and_large_batch_chunking`** | **`150` peds + `70` vehicles** retire simultaneously (solo split / cell exit / owner despawn) + delayed pre-despawn UDP `Pop*Batch` replayed `200 ms` later | `pop_despawn_chunks` splits `> 128` IDs cleanly with `0` truncation; Guest `RemotePopSnapshot` drops to `0/0` within `2 RTT`; delayed UDP packets blocked `100%` by tombstones (`0` zombie resurrections); `QUEUE_CAP` drops `== 0`. |
| **`T4_shared_vehicle_promotion_zero_duplicates`** | 3 real clients (`Owner`, `Guest A`, `Guest B`), `48` peds + `28` vehicles; `Guest A` steals mirrored car `#19` (with driver + passenger) via `VehicleRegister { promoted_pop_net_id: 19 }` | Server emits `PopDespawn(19)` strictly before `VehicleSpawned` to ALL peers; `0` ticks on `Guest A` or `Guest B` where car `#19` exists in both `RemotePopSnapshot` and `ClientState.vehicles`; Owner logs `excl_shared_veh_dedup == 1`. |
| **`T5_authority_migration_spatial_handover`** | **`72` peds + `36` vehicles** across 2 coupled clients; Owner pauses (`MigrationReason::OwnerPaused`) -> Peer B becomes Owner publishing 32 matching cars + 64 matching peds (`±1.5 m`) | Spatial match-before-retire re-binds matched entities onto existing canonical IDs with `0` despawn flash; 4 unmatched cars & 8 unmatched peds retire cleanly via explicit `PopDespawn(MigrationRetired)` after `1.5 s` grace; `0` orphan entities remain. |
| **`T6_police_mission_priority_and_pool_watermark`** | **`120` ambient + `8` police + `6` mission entities**; Guest reports `veh_pool_pct = 78%` (`RECIPIENT_HALT_POOL_PCT`) mid-session, then recovers to `55%` | Mission & police entities converge first (`100%`); new ambient vehicle spawns pause immediately at `78%` while existing entities stay alive (no sudden wipe!); deferred count matches `srv_pool_scaled_or_halted` exactly; resumption at `55%` converges remaining entities cleanly. |
| **`T7_reliable_cosmetic_pacing_no_hol_blocking`** | **`64` newly spawned vehicles** each sending `3`-chunk `VehicleAppearance` (`192` reliable frames total) simultaneously with `PopDespawn` + `PlayerJoined` + `StoryState` over `120 ms` WAN | `ReliableChannel` in-flight stays `< 32`; control messages (`PopDespawn`, `PlayerJoined`, `StoryState`) arrive within `<= 2 RTT` without waiting behind cosmetic chunks; `veh_look_asm` drops `== 0`. |
| **`T8_profile_full_default_and_ini_migration`** | Fresh config, missing key, `pop_profile=off`, `pop_profile=light/medium/heavy`, `pop_profile=full` + read-only `.ini` file hash check | New sessions default to `Full`; `off` stays `Off`; legacy profiles migrate per approved policy with **byte-for-byte identical `.ini` file on disk** (zero automatic disk modification). |

---

## 11. Simple Staged Integration Plan (Post-Beta.2 Packaging, Pending Gate 6 Approval)

| Stage | Owned Crates | Scope & Verification Gate | Rollback Safety |
|---|---|---|---|
| **Stage P1 — Pure Protocol, Rotation & IPC ABI** | `coop-proto`, `coop-ipc` | Add `PopProfile::Full = 4`, compact `Wire v28` `Pop*Batch` + `PopPresenceManifest` + `PopDespawn` chunking + `VehicleRegister.promoted_pop_net_id` + `PopTelemetryReport`; pure unit-tested `PopRotationScheduler` & `PopHandoverMatcher`; `IPC v27` (`256/128` arrays, `PopFunnelCounters`, layout assertions). | Clean isolated version bump (`Wire v28` / `IPC v27`); zero DLL gameplay risk yet. |
| **Stage P2 — Server & Client End-to-End + Synthetic Suite** | `coop-server`, `coop-client`, `qa/` | Wire `PopProfile::Full` default, presence-decoupled `ZoneAuthority`, adaptive ramp, spatial handover, cosmetic reliable pacing lane, client uplink rotation + snapshot-diff despawns, tier-aware interpolation, `inspect --json` funnel export; pass **all 8 synthetic tests (`T1–T8`, `> 36` & `> 20`)** + 30-min soak. | Switching `--pop-profile heavy` or `off` instantaneously restores legacy caps without code revert. |
| **Stage P3 — DLL Full Capture, Promotion & Telemetry** *(DLL Owner)* | `larp-coop-dll` | Remove Owner `20/36` cap & `owner_density_cap`/`sweep_owner_surplus` under `Full`, align scan radius `145/170 m`, populate `PopFunnelCounters` + `script_veh_used` + `pending_veh_used`, pass `promoted_pop_net_id` on mirror adoption, adjust Guest dormant/ramp gates strictly inside verified `100` script-veh & `75%` pool ceilings. | Feature-gated by `ZoneControlState::profile == Full`; legacy profiles untouched. |
| **Stage P4 — Launcher Default, Non-Destructive Migration & Live Verification** *(Launcher Owner + QA)* | `coop-launcher`, `qa/` | Add `Full (All Active)` to UI combo as default for new sessions, apply approved non-destructive legacy migration (`M1` or `M2`), update `ipc_watch.rs` to `LARPC27`, run live 2-player downtown + high-wanted visual & funnel audit. | Zero user `.ini` mutation; instant UI switch back to `Heavy`/`Off`. |

---

## 12. Open Decisions Needed for Gate 6 Approval

1. **Approve Option B** (`PopProfile::Full` + Presence/Kinematics decoupling + 4-Tier Weighted Deficit Round-Robin + `IPC v27` `256/128` + `Wire v28` compact batches + paced reliable cosmetic lane + end-to-end funnel telemetry)?
2. **Legacy `.ini` Migration Rule** (without touching `.ini` on disk): choose **Policy M1** (auto-upgrade legacy default `medium` -> `Full` in memory while honoring explicit `off`/`light`/`heavy`) OR **Policy M2** (parse all existing `light/medium/heavy` literally and show a Launcher UI button to switch to `Full`)?
3. **Live DLL Spikes before Stage P3**: confirm whether the DLL team should spike raising `MAX_INFLIGHT_MODELS` (`2 -> 4`) and ambient ped `variation_hash` read-only capture (both optional; `Full` network/IPC works cleanly with `variation_hash = 0` and `MAX_INFLIGHT_MODELS = 2` if either proves unsafe).
