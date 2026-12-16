# Full Shared-Zone World Population Synchronization — Pre-Design Research & Phase Brief

> **Phase status:** **Pre-Design Research & Architecture Proposal ONLY** (post-`2.0.0-beta.2` independent phase). **Zero production population code has been modified.** Awaiting explicit user approval of an architectural option before editing any crate.
>
> **Scope:** Engine / DLL (`crates/larp-coop-dll`), Launcher (`crates/coop-launcher`), and IPC/Wire/Server/Client design boundary (`coop-ipc`, `coop-proto`, `coop-server`, `coop-client`) verified directly against target title build `1.0.2.1` (BLAKE3 `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`) and live session logs.

---

## 1. Gate 1 — Problem Framing & Target Native Feel

### 1.1 Why Current Population Profiles Fail the Co-op World Goal
In `2.0.0-beta.1` / `2.0.0-beta.2`, shared-zone population is capped by small static profiles (`Off 0/0`, `Light 6v/12p`, `Medium 12v/24p`, `Heavy 20v/36p`) with `Medium` as default. This produces four user-visible problems:
1. **Artificial ghost streets on both players' screens:** Even when the engine natively has `40–65` vehicles and `60–110` NPCs active inside a `150 m` downtown block, the Cell Owner intentionally throttles its own local traffic density to `0.0` (`owner_density_multiplier`) and sweeps its own ambient vehicles (`sweep_owner_surplus`) solely to squeeze into the `12/24` or `20/36` cap.
2. **Visible missing traffic, pedestrians, and police on Mirror:** Any entity beyond slot `#20` (vehicles) or `#36` (peds) is silently dropped, causing Ghost-car collisions, missing parked cars, empty sidewalks, or unmirrored patrol units during high-star chases.
3. **Despawns when rotating entities:** Today's pipeline couples **entity liveness** to **single-tick presence**:
   - `scan_owner_world` emits `IpcEvent::pop_despawn` for any entity omitted from a single snapshot tick (`win/world.rs:1570,1787`).
   - `coop-client` silently prunes any mirrored entity unseen for `POP_STALE_MS = 4_500 ms` (`coop-client/src/client.rs:41`).
   - `step_mirror_vehicles` / `step_mirror_peds` immediately despawn any mirror absent from the current `RemotePopSnapshot` slot slice (`win/world.rs:1808,2034`).
   - Therefore, rotating a large population across batches without architectural separation would cause constant pop-out/respawn flicker.
4. **Wipe-and-respawn seams on authority handover:** Switching `Mirror -> Owner` currently releases all live mirrored vehicles and peds immediately (`win/world.rs:1057-1070`), and switching `Owner -> Mirror` immediately unleashes the ambient sweeper on local traffic (`1,609` removals in `~18 s` in the Dec 15 baseline log).

### 1.2 Target Native Feel & Operating Envelope
- **Target native feel:** When two players share a zone (`<= 150–160 m`), both screens show the **entire active local world** — moving traffic, parked cars, drivers, passengers, walking/standing pedestrians, mission NPCs/vehicles, and active police/cruisers — smoothly and identically, bounded **only** by the target build's true physical engine limits (never by an arbitrary `12` or `36` cap).
- **Default for new sessions:** A new **`Full`** profile is the default for fresh sessions (`LauncherConfig::default()` and `coop-server` default), while existing user `.ini` files specifying `off`/`light`/`medium`/`heavy` are **never modified or overwritten silently on disk**.
- **Operating envelope:**
  - Links: LAN (`1–5 ms`), transatlantic WAN (`130–250 ms` RTT, `1–5%` UDP loss, jitter), Tailscale UDP (`<= 1,150 B` sealed datagrams).
  - Frame rates: `20–60+` FPS on Linux/Proton (`unshare -rnm`) and native Windows x64.
  - Density regimes: quiet suburbs (`~15–25` vehicles, `~25–40` peds), dense downtown (`~40–65` vehicles, `~75–120` peds), and 4-star police pursuits (`~60–75` vehicles, `~100–145` peds).
- **Explicit non-goals:**
  - **Not** synchronizing distant entities outside the shared zone (`> 160–190 m` from both players) or across disjoint solo areas (`> 180 m` separation).
  - **Not** patching `.text` engine caps (`VEHICLE_SCRIPT_COUNT < 101`) or overflowing fixed engine arrays (`PENDING_VEH_SET` `100`).
  - **Not** spawning independent unmirrored ambient traffic on Mirror to "fake" density (which immediately causes ghost collisions and diverging police chases).
  - **Not** syncing full multi-part cosmetic tuning recipes (`VehLookLedger`) on every distant parked ambient car (reserved for close/shared vehicles to preserve MTU/bandwidth).

---

## 2. Gate 2 — Real-World Precedents & Native Build `1.0.2.1` Pipeline

### 2.1 Proven Multiplayer Engine Precedents (and Known Dead Ends)
| Precedent | Proven Pattern Worth Adopting | Known Production Failure to Avoid |
| --- | --- | --- |
| **FiveM OneSync Infinity** | Server-side spatial scope (`150–250 m`) + **explicit entity create/delete lifecycle** completely decoupled from per-tick kinematic sync; **tiered proximity/velocity update rates**; **seamless entity ownership migration** preserving live engine handles in place. | Broadcasting full flat entity structs every tick for every entity saturates WAN MTU and stalls clients; implicit timeout deletion under rotation causes disappearing cars. |
| **RAGE:MP / alt:V Streaming** | **Split immutable spawn metadata** (model, type, static variation, sent once reliably or repeated on spawn) from **compact quantized kinematic deltas**; **atomic vehicle + seated occupant grouping** where seated passengers do not stream independent 3D position/velocity while attached to a seat. | Spawning occupants before parent vehicles (causes floating/falling peds) or streaming 10 Hz `pos/vel` for passive seated drivers (wastes ~40% of ped bandwidth). |
| **Prior Project Logs (`DECISIONS.md`, `qa/AMBIENT_REVIEW.md`)** | Pre-filtering pools via packed `[record + ENTITY_POS]` (`+0x70`) avoids `SCRIPT_REF_POOL` churn; `SetPedIntoVehicle` + passive seated occupants eliminate driving-AI tug-of-war; unconditional Mirror cop suppression prevents duplicate police waves; strict spawn/destroy pacing prevents streaming-allocator fragmentation (`alloc_frag` stayed `<= 7%`). | Calling `rt::script_id(rec)` on every out-of-range entity spiked `SCRIPT_REF_POOL` to `57%`; naive immediate Mirror teardown on `Mirror <-> Owner` flip deleted `1,609` entities in `18 s` and left streets empty for `3.5 s`. |

### 2.2 Build `1.0.2.1` Verified Physical Engine Limits (Disassembly & Live Logs)
Every ceiling below was directly verified against local build `1.0.2.1` decompilation and live `larp-coop.log` health recordings:

| Engine Resource | Verified Address / Mechanism (`1.0.2.1`) | Hard Physical Ceiling | Real Observed Peak (`larp-coop.log`) | Direct Architectural Consequence for `Full` Mode |
| --- | --- | --- | --- | --- |
| **Script / Mission Vehicle Cap (`VEHICLE_SCRIPT_COUNT`)** | `0x0a4a_ca50` (`vehicleCountByPopType[7]` updated by `0x0cb_6f80`), checked unconditionally by `Site::VehicleRequest` (`0x4ab_e250` -> `0x4ab_8720` -> `0x164_2a80`: `script_vehs + pending + 1 < 0x65`) | **`100` script vehicles HARD CAP** (`status = 2` refusal above `100`) | `12 / 100` (with `Light` profile) | **THE binding vehicle limit on Mirror.** Every mirrored vehicle created via `VehicleRequest` occupies 1 of these `100` slots, shared with mission vehicles (`~5–15`), shared player cars (`1–8`), pending async requests, and dormant recycled vehicles! **Safe dynamic Mirror ceiling: `<= 76–80` total `script_vehs` (reserving `>= 20` slots for missions, shared cars, and async requests).** |
| **World Vehicle Pool (`VEHICLE_POOL`)** | `0x0abb_e8c8` (`stride = 0x100`, checked with pending count in `0x0b0_6e10`) | **`~700` total vehicles** across entire map streaming bubble (`~400–600 m`) | **`540 / 700` (`77%`)** solo/Owner across full bubble | Inside a `150 m` shared zone (~1/10th bubble area), dense downtown holds `~30–65` vehicles — comfortably inside the `64–76` dynamic Mirror ceiling. Owner still applies high-watermark safety (`>= 75%` of `700`) without artificial `12/20` throttling. |
| **Pending Async Vehicle Creation Table** | `WORLD_ENTITY_MGR (0x99a_ad30) + 0x3290` (`cap = 100`, guard `PENDING_VEH_GUARD = 60` in `rt::ask_vehicle`) | **`100` pending slots** (overflow corrupts object lock at `+0x3428`) | `0 / 100` | Never burst > `8–12` concurrent `ask_vehicle` requests; keep hard refusal guard at `>= 60`. |
| **World Ped Pool (`PED_POOL`)** | `0x0abb_6918`; `Site::CreatePed` (`0x3b6_a750` -> `0x236_39a0` -> `0x0dc_3fb0` -> `0x24a_5cf0`) | **`600` peds**; **NO 100-script-ped sub-cap** (`param_5 == 0` fails closed returning `0` on full pool) | **`546 / 600` (`91%`)** solo/Owner in dense area | Mirror can safely instantiate **`128–160` mirrored peds** (covering ~100% of a `150 m` dense zone), dynamically gated by `PED_POOL < 75%` (`< 450/600`). Owner keeps pressure protection (`65%` slow / `75%` halt) so `PED_POOL` never saturates. |
| **Active Ped AI Roster Bitmap** | `0x0a9b_3db0 + 0x8d8` (used) vs `+ 0x8dc` (cap), checked in `0x104_bc70` during `CreatePed` | **Unverified exact runtime constant** (fails soft without crashing `CreatePed`) | Not yet logged | **Needs 1-minute read-only live probe** during Slice 0 to confirm `+0x8dc` capacity alongside `PED_POOL`. |
| **Script Entity Ref Pool (`SCRIPT_REF_POOL`)** | `0x098f_84a0` (`+0x0c` cap, `+0x10` used) | Fixed engine handle pool | **`57%`** peak (inflated by scanning all out-of-range records via `rt::script_id`) | **SOLVED via `[record + 0x70]` (`ENTITY_POS`)!** `GetEntityCoords` (`0x3c0_9d00` -> `0x035_01b0` -> `0x4dc_3790`) proves ALL `CEntity` records (`CVehicle`, `CPed`, `CObject`) store identical 16-byte packed positions at `+0x70`. Pre-filtering by distance BEFORE `rt::script_id` eliminates ~70–85% of ref-pool handle churn! |
| **Streaming Model Budget & Range Allocator** | `ModelBudget` (`MAX_INFLIGHT_MODELS = 2`), `alloc_frag_probe` (`0x908_f01c..32`) | Streaming allocator stalls/crashes near `100%` frag | `alloc_frag` peak **`7%`** | Keep cold `RequestModel` concurrency tight (`2–3`), while allowing faster spawn pacing (`80–120 ms`) for **already-loaded** models (`HasModelLoaded == true`, zero allocator churn) when `alloc_frag < 50%`. |
| **Dormant `EntityRecyclePool` Vehicles** | `MAX_DORMANT_VEHS = 8` (`pool.rs`) | Each parked dormant vehicle STILL holds **1 `VEHICLE_SCRIPT_COUNT` slot**! | `0..8` | Under `Full`, dynamically shrink `MAX_DORMANT_VEHS` (`8 -> 4 -> 0`) as `script_vehs` rises past `45 / 60`, evicting invisible dormant cars BEFORE denying any live vehicle! |

---

## 3. Gate 3 — Conflict, Regression Audit & Preservation List

### 3.1 Interaction Matrix With Existing Subsystems
| Existing Subsystem | Conflict Risk Under Full Population | Mandatory Single-Owner Guard / Rule |
| --- | --- | --- |
| **Shared Player Vehicles (`Vehicles`)** | **Duplicate vehicle spawn** when a player boards a mirrored traffic/police car, or WorldPop sweeping a shared vehicle. | Strict promotion protocol: `protected_vehs` always wins. Boarding a mirrored car immediately marks `hands_off` (in-place release, zero delete/respawn) and emits reliable `PopDespawn(PromotedToSharedVehicle)` so neither side spawns a second copy. |
| **NPC Passengers in Shared Vehicles** | Occupant of a player-driven car either disappears or tries to spawn a duplicate parent vehicle. | Allow `PopPed` to carry a `parent_is_shared_veh` bit referencing `SharedVehicle.net_id`, seating the NPC into the already-live shared vehicle handle without creating a second `PopVeh`. |
| **Players, Stand-ins & Companion Protagonists** | Accidentally mirroring or sweeping a stand-in or parked protagonist. | `protected_peds` + `IsPedAPlayer` checked before every scan/sweep; permanent entities (`pop_type == 7`) NEVER swept. |
| **Story Co-op / Mission Wingman (`StoryCoordinator`)** | During active missions, Mirror mirroring mission entities alongside local mission scripts could double mission cars/allies, or `Full` traffic could steal `script_veh` slots needed by mission scripts. | 1) Reserve **`>= 20` `script_veh` slots** unconditionally (and **`>= 30`** while `in_mission == true`!). 2) Preserve `classify_mission_ped` (`MISSION_FRIENDLY` non-aggression + hit blocking). 3) During `in_mission`, check spatial adoption (`model_hash` + `< 8 m`) against existing local mission entities before spawning a duplicate mirror. |
| **Ambient Sweeper (`win/world.rs`)** | Sweeping newly adopted entities during `Owner <-> Mirror` transitions or sweeping vehicles still being materialized. | Disable Owner surplus sweeping under `Full` (only high-watermark density scaling at `>= 65%` / `>= 75%`). On `Owner -> Mirror`, hold ambient sweeper for `MIGRATION_ADOPTION_GRACE_MS = 2_500 ms` while adopting matching entities in place, then sweep unmatched ambient stragglers far-first. |
| **Police & Wanted Level (`police_ai_on`)** | Duplicate Guest police waves, 0-star ambient cops attacking Guest, or in-car cops fighting mirrored vehicle steering. | Keep unconditional Mirror cop suppression (`SetCreateRandomCops(false)`, `EnableDispatchLaw2(me, false)`, `SetPoliceIgnorePlayer(me, true)`). Prioritize all cops/cruisers at **Tier 0**. Keep seated cops strictly passive while inside cruisers (`SetPedIntoVehicle`); issue `TaskCombatPed` only on foot when `wanted_level > 0 && COMBAT`. |
| **Vehicle Visuals & Damage (`VehLookLedger`, `VehDamageLedger`)** | Flooding reliable channel if full 48-recipe `VehLook` ran for 60 parked ambient cars. | Keep full `VehLookLedger` / `VehDamageLedger` scoped to **Shared Player Vehicles** and close/interactive vehicles only (`<= 45 m` or damaged/adopted); distant ambient cars carry at most a compact variation hint (or native variation). |
| **Collision Streaming (`CollisionRequestScheduler`)** | `70` mirrored vehicles calling `RequestCollisionAtCoord` every frame would thrash streaming. | Keep `CollisionRequestScheduler`'s existing per-frame cap (`1–2` requests/frame, nearest-first) and **skip per-frame collision/steering updates on settled parked vehicles**. |
| **Cutscenes, Pause, & `LCRBOT01..06` / QA Bots** | Mirror spawning during cutscenes; breaking existing `mirror-host` QA scenario or `LCRBOT06` recordings. | Keep `c.in_cutscene` spawn hold; keep `PopProfile::Light/Medium/Heavy/Off` intact; ensure `qa/one_game.py` (`mirror-host`) and `LCRBOT01..06` remain 100% backward-compatible. |

### 3.2 Preservation List (Must Not Regress)
- `2.0.0-beta.2` 4-layer Option B animation sync (`Wire v27` / `IPC v26` -> additive upgrade only) and `LCRBOT01..06` recording/replay.
- Shared player vehicle driving, boarding, handoffs, boat deck lock, and `VehLook`/`VehDamage`.
- Option B Story Co-op (`StoryCoordinator`, Rev 2 CAS `StoryCmd`, `MISSION_FRIENDLY` protection) and Campaign Save Sync (`SA-1..SA-6`).
- Beta.1 Ambient Sweeper Option A guarantees (zero permanent/mission/shared entity deletions, `alloc_frag < 15%`, zero crash regressions).
- User `.ini` files, campaign saves, `.botrec` recordings, and `dist/backup-beta1/` untouched on disk.

---

## 4. Gate 4 — Verified Binary & Log Evidence Table

| Assumption / Fact | Status | Evidence (Build `1.0.2.1` / Logs / Repo) |
| --- | --- | --- |
| `VEHICLE_SCRIPT_COUNT < 0x65` (`100`) enforced unconditionally inside `Site::VehicleRequest` (`0x4ab_e250`) | **Verified** | Decomp: `FUN_144abe250` -> `FUN_144ab8720` -> `FUN_141642a80(*(int*)(DAT_14a922f10 + 0x64) + 1)` checks `(uint)(DAT_14a4aca50 + param_1) < 0x65`. `FUN_140cb6f80` increments `(&DAT_14a4aca34)[pop_nibble]` (`index 7 == 0x14a4aca50`). |
| `CreatePed` (`0x3b6_a750`) has NO separate 100-script-ped cap and fails closed (`return 0`) when `PED_POOL` (`600`) is full | **Verified** | Decomp: `FUN_143b6a750` -> `FUN_1423639a0` -> `FUN_140dc3f60` -> `FUN_140dc3fb0` -> `FUN_1424a5cf0` pops directly from `DAT_14abb6918` (`PED_POOL`) and returns `0` on `0x1fffe` when `param_5 == 0`. |
| Universal `[record + 0x70]` (`ENTITY_POS`) packed world position works on `CVehicle`, `CPed`, and `CObject` | **Verified** | Decomp: `GetEntityCoords` (`0x3c0_9d00` -> `0x035_01b0`) reads `[entity + 0x70..0x80]` unconditionally and calls `FUN_144dc3790` (`layout::decode_entity_pos`). |
| `GetEntityPopulationType` raw nibble at `[entity + 0xe8] >> 18 & 0xf` maps `1..=6` ambient, `7` permanent, `8` script/mission, `9` replay | **Verified** | Decomp: `FUN_143c2fd10` reads `(*(uint*)(entity + 0xe8) >> 0x12 & 0xf) - 1` into `DAT_146536c64`; matches `pool.rs:445-455`. |
| `IsPedLawEnforcement` (`0x3e8_c080`) + `EnableDispatchLaw2` (`0x3e9_2890`) + `SetCreateRandomCops` (`0x4bd_5f60`) + `SetPedLawBehaviour` (`0x3e9_0cc0`) | **Verified** | Decomp verified: `IsPedLawEnforcement` calls `FUN_145dc3680` (`PedDestroyComp + 0x3c & 1`); `SetCreateRandomCops` writes `DAT_146dd58a8`/`8aa`; `EnableDispatchLaw2` toggles bit `0x19` at `law_comp + 0x10`. |
| Live pool peaks in dense real gameplay (`veh=540/700`, `ped=546/600`, `script_veh=12/100`, `ref_pool=57%`, `frag=7%`) | **Verified** | Measured across 56 `health` entries in `larp-coop.log`. |
| Active ped AI roster bitmap capacity (`DAT_14a9b3db0 + 0x8dc`) at runtime | **Unverified / Spike Needed** | Observed check in `FUN_14104bc70` (`*piVar2 + 1 <= *(int*)(lVar7 + 0x8dc)`), fails soft without failing `CreatePed`. Log read-only value in Slice 0 before pushing `> 100` active mirrored on-foot AI peds. |
| Detection of **empty, siren-off parked police cruisers** solely from `CVehicle` flags (without driver) | **Unverified / Spike Needed** | Active patrol/pursuit cruisers are 100% caught by `IsVehicleSirenOn || any_occupant_is_cop`; parked empty cruisers still sync cleanly as `PopVehKind::Ambient` (exact police model hash preserved!), only lacking `PopVehKind::Police` priority boost. Verify optional police-model-class flag in Slice 0 if needed. |
| Warm-model (`HasModelLoaded == true`) vehicle spawn pacing (`80–120 ms`) vs. streaming allocator fragmentation (`alloc_frag`) | **Unverified / Live Soak Needed** | Current `350 ms` pacing kept `alloc_frag <= 7%`. Faster warm-model pacing must be gated behind `alloc_frag < 50%` and `pending_veh_set < 40`, validated in a live 15-minute dense-downtown soak. |

---

## 5. Proposed Architecture (DLL, Launcher, IPC & Network)

### 5.1 Default `Full` Profile & Non-Destructive `.ini` Migration (Launcher & Server)
- **Enum extension (backward-compatible numeric IDs):**
  - `Off = 0`, `Light = 1` (`6v/12p`), `Medium = 2` (`12v/24p`), `Heavy = 3` (`20v/36p`), **`Full = 4`** (dynamic full shared-zone sync bounded only by verified engine safety headroom).
- **Zero-touch `.ini` migration rule:**
  1. **Fresh install / no `.ini` / `.ini` lacking a `pop_profile=` line / clicking "Reset Defaults":** defaults automatically to **`PopProfile::Full` (`4`)**.
  2. **Existing `.ini` with an explicit `pop_profile=light|medium|heavy|off`:**
     - Loaded strictly read-only into `LauncherConfig` with an internal `pop_profile_source: ProfileSource::LegacyExplicitIni` flag.
     - **The `.ini` file on disk is NEVER rewritten or migrated automatically on startup.**
     - The launcher UI displays a clear, non-intrusive banner/chip next to the Population selector: *"Config uses legacy capped profile (`Medium`: max 12 cars / 24 NPCs). Click **Use Full** to sync all shared-zone traffic, NPCs & police."*
     - Only when the user explicitly clicks **Use Full** (or picks `Full` in the selector) does normal settings persistence write `pop_profile=full`.
  3. **Server CLI & Wire:** `coop-server` defaults to `--pop-profile full` (accepting `off|light|medium|heavy|full`), and `Welcome` / `WorldTick` propagates the authoritative active profile to all connected clients.

### 5.2 Complete Per-Entity Identity & Split Meta / Kinematic Model
- **Canonical Entity Identity (`PopEntityId`, `u32`):**
  - Packed as `(owner_slot: u4 [1..15], zone_epoch: u12, local_seq: u16)` (non-zero `u32`, or explicit `(net_id: u16, gen: u16)` pair). Eliminates ABA reuse collisions across despawns, reconnects, and owner migrations.
  - On Owner, keyed internally by build `1.0.2.1`'s stable **`entity_number: u32`** (`[record + 0x9c]`) + pool slot generation rather than transient script handle lookups.
- **Split Immutable Spawn Metadata vs. Compact Kinematic Updates (on Wire):**
  - **`PopVehSpawn` (`~22 B`, sent on admission + repeated once after `150 ms` or via reliable spawn batch):** `entity_id (4)`, `model_hash (8)`, `kind (1)`, `veh_kind (1)`, `pop_type (1)`, `initial_flags (2)`, `var_hint (4)` + initial pose.
  - **`PopVehKin` (`29 B`, tiered unreliable batch — up to `34` vehicles per `1,050 B` packet!):** `entity_id (4)`, `pos [f32; 3] (12)`, `vel [i16; 3]` (`cm/s`, `±327 m/s`, `6 B`), `rot_q [i16; 3]` (`0.0001 rad`, `6 B` — or yaw `i16` + pitch/roll `2×i8` = `4 B`), `steer_i8 (1)`, `flags (2)`.
  - **`PopPedSpawn` (`~24 B`, sent on admission):** `entity_id (4)`, `model_hash (8)`, `kind (1)`, `flags (2)`, `veh_entity_id (4)`, `seat (1)`, `weapon (4)`.
  - **`PopPedKin` (`24 B` on-foot, up to `41` peds per `1,050 B` packet!):** `entity_id (4)`, `pos [f32; 3] (12)`, `vel_xy [i16; 2]` (`cm/s`, `4 B`), `heading_q (i16, 2 B)`, `flags (2)`.
  - **`PopPedSeated` (`12 B` for seated occupants — NO wasted `pos/vel/heading` while seated!):** `entity_id (4)`, `veh_entity_id (4)`, `seat (1)`, `health (2)`, `flags (1)` — sent only at `1 Hz` or immediately on seat/weapon/combat/health/exit change!
  - **`PopDespawn` (Reliable channel, batched up to `128` per message):** `(is_veh, entity_id, reason_code)` -> installs a `10 s` tombstone on Server & Mirror so delayed UDP kinematics can **never** resurrect a retired entity.

### 5.3 Decoupled Membership vs. Tiered Frequency Rotation (Zero Turn-Wait Despawns)
To rotate updates across `60–75` vehicles and `100–160` NPCs without **any** entity ever disappearing between turns:
1. **IPC holds the FULL active membership set (NOT a per-tick slice):**
   - `LocalPopSnapshot` & `RemotePopSnapshot` expand to **`MAX_FULL_VEHS = 80`** and **`MAX_FULL_PEDS = 160`**.
   - Owner DLL writes **all** currently eligible shared-zone entities into `LocalPopSnapshot` (updating kinematics at tiered intervals so unchanged parked cars stay present in the slot table with `dirty = 0`!).
   - Mirror `coop-client` keeps every spawned entity in `RemotePopSnapshot` continuously until an **explicit reliable `PopDespawn`** arrives (or the `20,000 ms` orphan-lease safety net trips on a dead link).
   - **Result:** Mirror DLL NEVER sees a live entity vanish from `RemotePopSnapshot` merely because another batch had the network turn!
2. **4-Tier Proximity + Activity Rotation Scheduler (Deficit Round-Robin, multi-anchor distance):**
   - Distance `d = min_anchor_distance(entity_pos, all_players_in_shared_zone)` — a car `120 m` from Owner but `10 m` from Guest gets **Tier 0**!

| Tier | Membership Rule | Target Update Rate | Delta Skip Threshold | Keepalive Heartbeat |
| --- | --- | --- | --- | --- |
| **Tier 0 — Critical / Interactive** | `d <= 35 m` OR `Police` (active/siren/pursuit) OR `Combat` OR `Mission` OR moving vehicle `> 10 m/s` within `60 m` | **`10 Hz`** (`100 ms`) | `< 0.10 m`, `< 0.03 rad`, no flag change | `2.0 s` |
| **Tier 1 — Near Active** | Moving vehicles or walking on-foot peds in `35..85 m` | **`4 Hz`** (`250 ms`) | `< 0.20 m`, `< 0.05 rad`, no flag change | `3.0 s` |
| **Tier 2 — Mid / Slow** | Moving entities in `85..160 m`, or standing/idle peds in `35..85 m` | **`1.5–2 Hz`** (`500–650 ms`) | `< 0.35 m`, `< 0.08 rad`, no flag change | `4.0 s` |
| **Tier 3 — Parked / Seated / Stationary Far** | Empty parked vehicles (`speed < 0.25 m/s`, `d > 35 m`, no siren) OR passive seated occupants OR stationary peds `> 85 m` | **Spawn once + `0.25–1 Hz`** (`1–4 s` status/keepalive; immediate on any wake/movement/damage/exit!) | Any wake-up (`speed > 0.4 m/s`, driver enters, siren, combat, exit) immediately promotes to Tier 0/1! | `4.0 s` (or compact `2 s` presence digest) |

3. **Zero-Starvation Guarantee & Orphan Lease:**
   - Deficit score `debt = (now - last_sent_ms) / tier_period_ms`. Whenever `debt >= 1.0`, the entity enters the send queue sorted by `(tier, -debt)` and packs into `<= 1,050 B` datagrams under a bounded per-tick byte budget (`<= 2` veh + `2` ped datagrams per 30 Hz tick).
   - **Orphan-Lease Safety Net:** `POP_ORPHAN_LEASE_MS = 20_000 ms` (`>= 5×` the slowest Tier-3 keepalive, refreshed by every kinematic update AND a `2 s` lightweight `< 64 B` active-ID generation heartbeat). An entity **never** despawns from rotation latency or transient 1–3 s UDP loss!

### 5.4 Seamless Authority Migration (Zero Wipe-and-Respawn)
| Transition | Current Beta.2 Behavior | Proposed `Full` Behavior |
| --- | --- | --- |
| **`Mirror -> Owner`** (peer leaves, disconnects, or zone authority hands over) | Releases **all** `mirror_vehs` and `mirror_peds` immediately -> street empties! | **Adopt in place:** transfer every live `Here` mirror entity directly into `owner_veh_ids` / `owner_ped_ids` **preserving its canonical `entity_id`**, lift passive mirror locks (`SetBlockingOfNonTemporaryEvents(false)` for ambient peds), and begin publishing immediately — **0 despawns, 0 pop-in**. |
| **`Owner -> Mirror`** (new Owner takes over cell) | Sweeps all local ambient cars immediately (`1,609` removals in `18 s`) and respawns everything from scratch. | **2.5 s Adoption Grace (`MIGRATION_ADOPTION_GRACE_MS`):** bind incoming remote entities directly onto existing local handles by matching `entity_id` (first) or `(model_hash, dist < 8 m)` spatial match (second). Sweep only truly unmatched ambient stragglers after grace expires (far-first, paced). |
| **`Shared -> Solo`** (players separate `> 180 m`) | Mirror hides and destroys all mirrored cars/peds under the map. | **Natural release:** call `SetEntityAsNoLongerNeeded` + `SetBlockingOfNonTemporaryEvents(false)` on live ambient mirrors so traffic continues driving naturally as you leave the shared zone. |

### 5.5 Explicit Retirement, Zero-Duplicate Ownership & Police Sync
- **Explicit retirement reasons (`PopDespawnReason`):** `EngineRemoved` (absent from pool for `>= 2` consecutive scans), `OutOfScope` (`d > 190 m` hysteresis exit), `PromotedToSharedVeh` (`hands_off` in-place release on Mirror — NEVER deletes!), `HeadroomEvicted` (farthest Tier-3 parked entity evicted only if physical headroom tightens), `CorpseExpired`, `SessionReset`.
- **Zero-duplicate invariants:**
  1. Single canonical owner per entity per tick: `Player/StandIn > SharedVehicle > WorldPop > LocalAmbient`.
  2. Atomic vehicle-before-occupant admission, transmission, and materialization; seated occupants of a `SharedVehicle` bind to the shared vehicle handle (`parent_is_shared_veh = 1`), never spawning a duplicate `PopVeh`.
  3. During `in_mission`, Mirror spatially adopts matching local mission entities (`model_hash`, `< 8 m`) before calling `VehicleRequest`/`CreatePed`.
- **Police synchronization:**
  - Owner detects every cop (`IsPedLawEnforcement` OR `COP` rel group) and every police vehicle (`IsVehicleSirenOn` OR any law-enforcement occupant) and assigns **Tier 0** priority so police are **never** crowded out by parked/civilian traffic.
  - Mirror suppresses local random cops & dispatch unconditionally (`SetCreateRandomCops(false)`, `EnableDispatchLaw2(me, false)`, `SetPoliceIgnorePlayer(me, true)`), mirrors all Owner cruisers (sirens + no-driver siren) and officers (all seats `0..max_pass`, passive while seated, armed + `TaskCombatPed` on foot only when `wanted_level > 0 && COMBAT`), and forwards Guest damage to Owner via `PopEntityImpact`.

### 5.6 End-to-End Funnel Telemetry (`pop_funnel`)
Fixed-size zero-allocation counters exposed in `larp-coop.log` (periodic health lines), `coop-client inspect --once --json` (`"pop_funnel"`), and `coop-launcher` Live Status:

```text
[Owner Scan]  pool_total -> in_scope (via +0x70) -> eligible
              ├─ excluded: out_of_scope | protected_player | protected_shared_veh
              │            | dormant_recycle | invalid_or_nonhuman | no_parent_veh
              │            | cap_script_veh_headroom | cap_ped_pool_watermark | legacy_profile_cap
              └─ active_tracked -> emitted_ipc
[Owner Wire]  emitted_spawns | emitted_kin_updates (by Tier 0..3) | skipped_unchanged
              | deferred_bw_budget | emitted_despawns (by reason)
[Server]      recv_from_owner -> active_in_zone -> forwarded_to_mirror
              | dropped_stale_gen | pressure_scaled_evictions
[Mirror]      recv_wire -> present_in_ipc -> materialized_live (Here) + loading + recycle_hits
              └─ deferred/failed: cutscene | waiting_parent_veh | model_budget | spawn_rate_gate
                                  | cap_script_veh | pending_veh_guard | ped_pool_watermark
                                  | invalid_model | model_timeout | ask_timeout | create_ped_null
```

---

## 6. Real Computed Cost Model (CPU, IPC, Bandwidth, Pools)

### 6.1 Memory & IPC Cost (Exact Layout Math)
- Expanding `LocalPopSnapshot` and `RemotePopSnapshot` from `(20v, 36p)` to **`(80v, 160p)`**:
  - `80 × 64 B` (`PopVehSlot`) = `5,120 B` (`5.0 KiB`) per side.
  - `160 × 56 B` (`PopPedSlot`) = `8,960 B` (`8.75 KiB`) per side.
  - Added delta over Beta.2 (`75,584 B` IPC v26): `+21,504 B` (+ funnel telemetry struct `~256 B`) -> **total IPC file `~97.5 KiB`** (`< 0.1 MiB`).
  - Seqlock copy time for `~14 KiB` snapshot in L2 cache: **`< 2 µs`** (completely negligible).

### 6.2 Network Bandwidth & Packet Rate (MTU `<= 1,050 B`, Split Meta + Compact Kinematics)
Assumes `29 B/veh` kinematic, `24 B/ped` on-foot, `12 B/ped` seated, `~40 B` UDP + AEAD overhead per datagram:

| Shared-Zone Workload (`150 m` radius) | Active Entities (Vehs / Peds / Cops) | Kinematic Updates / sec | Pop Datagrams / sec | Pop Bandwidth (One-Way) | Total Co-op Session BW (incl. Players + Shared Vehs) |
| --- | --- | --- | --- | --- | --- |
| **Moderate Suburban** | `20v` (`10` moving, `10` parked) / `35p` (`12` seated, `15` walk, `8` still) / `2` cops | `79` veh + `110` ped | `~14 pkt/s` | **`~5.5 KB/s`** (`44 kbps`) | **`~22 KB/s`** (`0.18 Mbps`) |
| **Dense Downtown (Typical Peak)** | `50v` (`22` moving, `28` parked) / `90p` (`28` seated, `42` walk, `20` still) / `6` cops | `167` veh + `285` ped | `~25 pkt/s` | **`~13.0 KB/s`** (`104 kbps`) | **`~33 KB/s`** (`0.26 Mbps`) |
| **Extreme 4-Star Pursuit Stress** | `72v` (`42` moving, `30` parked) / `140p` (`52` seated, `60` walk, `28` still) / `14` cops | `295` veh + `443` ped | `~36 pkt/s` | **`~21.5 KB/s`** (`172 kbps`) | **`~45 KB/s`** (`0.36 Mbps`) |

- **WAN Safety (`130–250 ms` RTT):** Every datagram stays strictly `<= 1,050 B` (zero IP fragmentation). Even at extreme 4-star stress (`45 KB/s` = `0.36 Mbps`), bandwidth is `< 2%` of a modest `20 Mbps` residential uplink.

### 6.3 Script-Thread CPU & Materialization Latency
| Operation | Current Beta.2 (`12v/24p`) | Proposed `Full` (`50v/90p` Downtown) | How Cost Stays Bounded |
| --- | --- | --- | --- |
| **Owner Pool Pre-Filter (`700v + 600p`)** | Calls `rt::script_id` + `coords` on ALL `~900` pool records (`~0.8–1.5 ms`, `57%` ref pool!) | **`< 0.05 ms`** (pure RAM `[record + 0x70]` scan, `0` ref-pool touches out of range!) | Pre-filter by packed `+0x70` position BEFORE touching `rt::script_id`. |
| **Owner In-Scope Attribute Read** | All `12v/24p` every `100 ms` (`~0.2 ms`) | **`~0.30–0.55 ms`** amortized (`10 Hz` Tier-0, `4 Hz` Tier-1, `1 Hz` parked/stationary) | Tiered scan cadence avoids re-reading parked cars 10 times/second. |
| **Mirror Per-Frame Steering** | `~0.3 ms` (`12v/24p`) | **`~0.60–1.20 ms`** (`50v/90p`) | **Parked settled vehicles (`~50%`) and passive seated occupants (`~30%`) skip per-frame steering/locomotion natives!** |
| **Initial Zone-Entry Materialization** | `~4–6 s` at `350 ms`/`250 ms` fixed pacing | **`~3–5 s` (warm models)** / `~8–12 s` (cold streaming misses) | Dual pacing: `80–120 ms` for already-loaded models (`HasModelLoaded == true`, `alloc_frag < 50%`), keeping `200–300 ms` + `ModelBudget(2–3)` for cold loads. |

### 6.4 Engine Pool Headroom Budget (Mirror Client at Extreme Stress)
- **`VEHICLE_SCRIPT_COUNT` (`100` hard cap):** `72` live mirrored vehicles + `0` dormant recycled vehicles (auto-shrunk above `60`) + `<= 4` shared player vehicles + `<= 4` in-flight async asks = **`80 / 100`** (`20` slots always reserved for story missions & burst requests!). During active missions (`in_mission == true`), reserve increases to **`30` slots** (soft Mirror ceiling `<= 66` vehicles).
- **`PED_POOL` (`600` cap):** `140` mirrored peds + `<= 30` local/story/stand-in peds (local ambient suppressed on Mirror) = **`~170 / 600` (`28%`)** — massive safety margin below the `75%` (`450`) watermark!

---

## 7. Gate 5 — Architectural Options, Trade-offs & Explicit Kill Criteria

### Option A (Recommended): Dynamic Full Shared-Zone Sync Within Verified Engine Safety Ceilings
- **Design:** `PopProfile::Full` default (non-destructive `.ini` migration), `[record + 0x70]` zero-ref pool scan, decoupled IPC membership (`80v / 160p`), split `PopSpawn` + compact quantized `PopKin`/`PopPedSeated` wire messages, 4-tier multi-anchor rotation with `20 s` orphan lease + `2 s` presence heartbeat, reliable `PopDespawn` tombstones, seamless in-place `Owner <-> Mirror` adoption, dynamic recycle-bin shrinking, and full `pop_funnel` telemetry.
- **Native feel:** **Highest** — matches single-player street density inside the shared zone, zero rotation despawns, smooth handovers, full police pursuits, ~3–5 s warm fill.
- **Regression risk:** **Low-Medium** (touches IPC/Wire schema cleanly as `Wire v28 / IPC v27` additive revision; legacy profiles `Off/Light/Medium/Heavy` stay intact as instant fallbacks; zero `.text` engine patching).
- **WAN performance (`130–250 ms` RTT):** **Strong** (`~13 KB/s` dense downtown, `~21.5 KB/s` extreme pursuit, all packets `<= 1,050 B`).
- **Reversibility:** **Immediate** — switching profile to `Medium` / `Light` / `Off` in the launcher reverts density immediately without swapping binaries.

### Option B: Raised Static Cap + Rotation on Flat Wire Structs (No Meta/Kinematic Split)
- **Design:** Raise `MAX_POP_VEHS` / `MAX_POP_PEDS` to fixed `48v / 96p`, add `PopProfile::Full`, decouple IPC lease + add simple round-robin rotation over existing flat `55 B`/`53 B` `PopVehEntry`/`PopPedEntry` structs, without splitting spawn metadata, without seated-ped suppression, and without in-place authority migration.
- **Native feel:** **Good in suburbs, visibly clipped in dense downtown / 4-star pursuits** (hard-caps at `48v/96p` even when headroom allows `72v/140p`; still pops/respawns streets on `Owner <-> Mirror` handover).
- **Regression risk:** **Low** (smaller wire diff), **but ~2.1× higher UDP bandwidth** (`~28–45 KB/s` pop-only, ~`55+ pkt/s` at dense load) and higher Mirror CPU if parked vehicles aren't skipped.
- **Reversibility:** Immediate via profile switch.

### Option C (Rejected — Tier-3 Last Resort): Patch Engine `VEHICLE_SCRIPT_COUNT` (`< 0x65`) or Spawn Unowned Ambient Vehicles
- **Design:** Binary-patch `FUN_141642a80`'s `< 0x65` check in `.text` to allow `> 100` script vehicles on Mirror, or spawn raw ambient vehicles (`pop_type 1..=6`) to evade `VEHICLE_SCRIPT_COUNT`.
- **Why rejected:**
  1. Violates the **Engine-First Priority Ladder** (`AGENTS.md` §2): `WORLD_ENTITY_MGR + 0x3290` (`100`-slot fixed array adjacent to an object lock at `+0x3428`) and internal vehicle-manager tables assume `<= 100` script vehicles — patching the check risks silent heap/lock corruption.
  2. Unowned ambient vehicles are randomly deleted by the title's own culling/despawner behind the camera, causing unavoidable desync.
  3. Unnecessary: a `150 m` shared zone almost never exceeds `64–76` active vehicles in live gameplay anyway.

### Explicit Kill Criteria (Mandatory Abort / Rollback Triggers)
During implementation and live validation of Option A, **immediately halt escalation, fall back to a lower dynamic ceiling, or roll back the slice** if ANY of these occur:
1. **Engine stability:** `VEHICLE_SCRIPT_COUNT` ever reaches **`>= 92 / 100`** (leaving `< 8` margin before hard `status = 2` refusal), `PENDING_VEH_SET` exceeds **`50 / 100`**, `PED_POOL` exceeds **`80%` (`480/600`)** due to mirrors, `alloc_frag` exceeds **`40%`**, or **any** crash / VEH exception occurs in vehicle/ped creation or destruction.
2. **Visual & rotation integrity:** **Any** reproducible despawn/respawn flicker of a stationary or moving vehicle inside `150 m` caused by rotation cadence (`turn-wait despawns > 0`), or **any** duplicate vehicle when boarding/promoting a mirrored car (`colocated_duplicates > 0`).
3. **Frame pacing & network:** Mirror script-thread frame cost exceeds **`3.0 ms/frame`** sustained at `50v/90p`, or pop-only WAN bandwidth exceeds **`35 KB/s`** sustained at `130 ms` RTT / `3%` loss.
4. **Regression gate:** Any failure in existing Beta.2 suites (`622` Rust workspace tests, `414` Wine tests, `76` Python QA tests), or any silent mutation of an existing user's `.ini` file on disk.

---

## 8. Gate 6 — Simple Phased Integration Plan (Pending Approval)

If **Option A** is approved, implementation proceeds in five small, independently testable vertical slices:

1. **Slice 0 — Fast `[record + 0x70]` Pool Pre-Filter, Read-Only Spike & Funnel Telemetry (DLL only, zero wire/ABI break):**
   - Switch `scan_owner_world` to pre-filter `VEHICLE_POOL` & `PED_POOL` by `[record + 0x70]` before calling `rt::script_id`.
   - Log read-only `DAT_14a9b3db0 + 0x8dc` (active ped AI cap) and full `pop_funnel` counts on a live dense downtown run to confirm exact real entity counts inside `150 m` (`detected / in_scope / eligible / excluded`).
2. **Slice 1 — `PopProfile::Full` & Non-Destructive Launcher `.ini` Migration (`coop-proto`, `coop-server`, `coop-launcher`):**
   - Add `PopProfile::Full = 4` as the default for new sessions and `--pop-profile full` on server.
   - Implement read-only `.ini` preservation (`LegacyExplicitIni`) + non-destructive UI migration hint, with unit tests verifying existing `.ini` bytes on disk remain bit-identical on load.
3. **Slice 2 — Decoupled Membership, Split Meta/Kinematic Wire (`v28` / IPC `v27`), Tiered Rotation & Reliable `PopDespawn` (`coop-proto`, `coop-ipc`, `coop-server`, `coop-client`):**
   - Expand IPC working set to `80v / 160p` + `PopFunnelSnapshot`.
   - Implement `PopVehSpawn`/`PopVehKin`/`PopPedSpawn`/`PopPedKin`/`PopPedSeated`, 4-tier multi-anchor deficit round-robin scheduler, `2 s` presence heartbeat, `20 s` orphan lease, and reliable `PopDespawn` tombstones.
   - Add unit + chaos (130–250 ms RTT, 5% loss) tests proving **zero turn-wait despawns** at `72v / 140p` and every packet `<= 1,050 B`.
4. **Slice 3 — Mirror Materialization, Dynamic Engine Ceilings, CPU Skips & Full Police Sync (`larp-coop-dll`):**
   - Implement dynamic `VEHICLE_SCRIPT_COUNT` headroom budgeting (`<= 80/100` free roam, `<= 70/100` in mission) + dynamic `EntityRecyclePool` dormant-vehicle shrinking.
   - Add warm-model vs. cold-model dual spawn pacing (`alloc_frag < 50%` guard), parked-vehicle per-frame steering skip, shared-vehicle NPC occupant binding (`parent_is_shared_veh`), and Tier-0 police sync.
5. **Slice 4 — Seamless In-Place Authority Migration & Full Verification (`larp-coop-dll`, `qa/`):**
   - Implement `Mirror -> Owner` in-place adoption, `Owner -> Mirror` `2.5 s` adoption grace with ID + spatial binding, and `Shared -> Solo` natural ambient release.
   - Run full Rust workspace tests, Windows MSVC + Wine smoke tests, Python QA (plus a new `full-pop` rotation/migration test), and a 2-minute live desktop visual verification checklist.

---

## 9. Full-Pool Census Revision — Registration vs. Materialization Separation (`2.0.0-beta.3`)

Following architectural review of `qa/FULL_ABI.md`, capping the IPC/wire census at `192` peds / `96` vehicles is retired as an arbitrary intermediate cutoff. Instead, **`2.0.0-beta.3` strictly separates two layers**:

1. **Layer 1 — Full-Pool Registration & Census (Zero Arbitrary Quota):**
   - Sized to match build `1.0.2.1`'s real engine pool capacities (**`600` peds / `~700` vehicles**, coordinated to exact `MAX_POP_PEDS` / `MAX_POP_VEHS` in `qa/FULL_ABI.md`, e.g., `640` / `704` or paginated full-retention snapshots with fragmented manifests).
   - Every eligible entity inside the shared zone is registered with stable `(net_id: u16, entity_gen: u16)`, rotated over UDP under strict `<= 1,050 B` MTU and per-tick pacing budgets without turn-wait despawns, and retained in full on Server and Guest Client.
   - **Zero `u8` truncation (`> 255` safety):** Every count, index, and funnel field across `WorldPop`, `WorldTelemetry`, `LocalPopSnapshot`, `RemotePopSnapshot`, `PopFunnelCounters`, and `coop-launcher` `LiveStatus` uses `u16`/`u32` (retiring all `.min(255) as u8` clamps), with an explicit `excl_ipc_table_full` overflow counter if a pool ever exceeds structural capacity.
   - **Zero stack overflow:** Full-pool snapshots (`~86 KiB` per direction at `640p/704v`, `~172 KiB` combined, `~2–15 µs` L2/L3 memcpy) are NEVER placed on the Windows script-thread stack; DLL, Client, and Launcher exclusively use persistent heap `Box<T>` buffers with `Region::read_into` / `Region::read_boxed`.

2. **Layer 2 — Bounded Physical Materialization (Zero Increase in Crash Risk):**
   - **Physical engine safety limits remain strictly untouched:** `MAX_INFLIGHT_MODELS = 2`, `PENDING_VEH_GUARD = 60`, `VEHICLE_SCRIPT_COUNT` dynamic safety ceiling (`<= 80/100` free roam, `<= 70/100` in mission), `PED_POOL < 75%`, `VEH_POOL < 75%`, and full protection of `protected_peds`, `protected_vehs`, and `pop_type >= 7` permanent/mission entities.
   - **Priority Materialization Arbiter (Pure Rust, tested at `140p/72v` AND `> 192p / > 96v` up to `600p/700v`):**
     - Ranks all registered `RemotePopSnapshot` entries by `(Mission > Police > Combat > Moving Vehicles & Occupants > On-Foot Peds > Parked Vehicles, dist_to_local_player, net_id)`.
     - Materializes nearest/highest-priority entities up to real live physical headroom; every registered entity that cannot be materialized right now stays **registered** (never despawned) and increments its exact deferral counter (`defer_script_veh_cap`, `defer_pool_watermark_halt`, `defer_pending_veh_guard`, `defer_model_budget_busy`, `defer_spawn_rate_queued`, `defer_waiting_parent_veh`, `defer_cutscene`, `defer_promoted_local`).
     - **Hysteresis Priority Replacement:** When a closer or higher-priority vehicle (e.g., Police or moving car within `40 m`) is blocked at the `VEHICLE_SCRIPT_COUNT` ceiling while a distant empty Tier-3 parked ambient car (`> 80 m`, non-mission, non-police) holds a script-vehicle slot, Mirror demotes only that far parked car back to `Deferred(Headroom)` (with `25 m` hysteresis so handles never thrash), freeing the physical slot for the nearby/critical unit while keeping both registered in the census.

