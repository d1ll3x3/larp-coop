# Full Shared-Zone Population Sync — Exact ABI & Wire Contract (`2.0.0-beta.3`, Rev 2)

> **Status**: Authoritative cross-crate interface contract for `2.0.0-beta.3` (combining `qa/FULL_POP_NET.md` Option B + `qa/FULL_POP_ENGINE.md` Option A, **revised to eliminate arbitrary `192/96` caps by separating Full-Pool Registration/Census from Safe Engine Materialization**).
> - **Versions**: **`IPC v27`** (`LARPC27\0`) + **`Wire v28`** (`coop_proto::VERSION = 28`).
> - **Core Architectural Separation**:
>   1. **Census / Identity Registration Layer (`Owner -> IPC -> Client -> Server -> Guest Client -> Guest IPC`)**: Sized to cover **100% of verified real engine pools (`PED_POOL = 600`, `VEHICLE_POOL ~ 700`)** with structural capacity **`MAX_POP_PEDS = 640`** and **`MAX_POP_VEHS = 768`**, using **`u16` counts and indices everywhere** (zero `u8` `> 255` overflow!) plus explicit measurable overflow counters if any future build ever exceeds `640 / 768`.
>   2. **Materialization Layer (`Guest DLL` + Server Health Feedback)**: Strictly bounded by verified physical engine safety ceilings (`VEHICLE_SCRIPT_COUNT < 101` with `>= 20` free-roam / `>= 30` mission reserve, `PENDING_VEH_GUARD = 60`, `PED_POOL < 75%`, `MAX_INFLIGHT_MODELS = 2` unchanged), materializing strictly **nearest + highest-priority registered entities first**, and explicitly counting every registered-but-pending entity by exact reason code.
> - **Preservation Guarantee**: `2.0.0-beta.2` Option B animation sync (`LocalAnimSlot`, `RemoteAnimTable`, `AnimWireSnapshot`, `ReliableMsg::AnimSnapshot`), `LCRBOT01..06` recordings, legacy profiles (`Off`/`Light`/`Medium`/`Heavy`), shared vehicles, combat/revive/wanted, and Story Mode remain **100% preserved**.
> - **Physical Safety Invariants**: Never raises `MAX_INFLIGHT_MODELS` (`2`), never weakens `PENDING_VEH_GUARD` (`60`) or entity protection (`protected_peds`/`protected_vehs`/`pop_type >= 7`), and never modifies user `.ini` or save files on disk.

---

## 1. Full-Pool Census Capacity vs. Safe Materialization Ceilings & Stack Safety

### 1.1 Separation of Census (`640p / 768v`) from Materialization (Verified Build `1.0.2.1`)

| Layer / Resource | Verified Real Engine Capacity | `IPC v27` / `Wire v28` **Census** Capacity | **Materialization** Safety Ceiling (Unchanged!) | Explicit Overflow / Pending Accounting |
| --- | --- | --- | --- | --- |
| **World Pedestrians** | **`PED_POOL = 600`** (real observed peak `546 / 600`; no 100-script-ped cap) | **`MAX_POP_PEDS = 640`** (`u16` counts `0..=640`, **`> 100%`** of full `PED_POOL`) | `PED_POOL < 75%` (`< 450/600`), `MAX_INFLIGHT_MODELS = 2`, warm/cold spawn gate | `excl_census_overflow_peds` (`> 640`), `peds_pending_materialization` (`registered - materialized`), `defer_*` per reason |
| **World Vehicles** | **`VEHICLE_POOL ~ 700`** (observed peak `540 / 700`); **`VEHICLE_SCRIPT_COUNT = 100` hard cap**; `PENDING_VEH_CAP = 100` (guard `60`) | **`MAX_POP_VEHS = 768`** (`u16` counts `0..=768`, **`> 100%`** of full `VEHICLE_POOL`) | `script_vehs <= 80/100` free roam (`<= 70/100` in mission), `pending_veh < 60`, `veh_pool < 75%`, `MAX_INFLIGHT_MODELS = 2` | `excl_census_overflow_vehs` (`> 768`), `vehs_pending_materialization` (`registered - materialized`), `defer_script_veh_headroom`, `defer_pending_veh_guard`, etc. |
| **Vehicle Look Queue** | Close/interactive styled vehicles (`<= 45 m`) + shared vehicles | **`VEH_LOOK_QUEUE_CAP = 64`** (`2×` Beta.2) | Scoped to close/shared/damaged vehicles; reliable cosmetic lane `<= 2 chunks / 100 ms` | `cli_look_asm_evicted_total`, queue `dropped()` |
| **Generic Event Ring** | Discrete reliable gameplay events (pop despawns diffed directly off snapshot!) | **`QUEUE_CAP = 128`** (`2×` Beta.2) | Zero pop-despawn flooding on event ring | `g2c_dropped`, `c2g_dropped` |

**Why Separating Census from Materialization Solves Both Goals Simultaneously**:
1. **Zero arbitrary clipping**: Every single eligible ped (`up to 640`) and vehicle (`up to 768`) in the shared zone enters the Owner -> Server -> Guest census with full identity (`net_id`, `entity_gen`, `model_hash`, `kind`, `pos`, `vel`, `flags`, `veh_net_id`, `seat`). Counts `> 255` (`e.g., 300 peds, 600 peds, 700 vehicles`) work cleanly end-to-end with zero `u8` truncation!
2. **Zero physical engine saturation**: Guest DLL iterates `RemotePopSnapshot` strictly in **`(priority_tier, distance_to_local, net_id)`** order (pre-sorted by `coop-client`). Once `script_vehs` reaches its safe ceiling (`<= 80/100` free roam, `<= 70/100` mission) or `pending_veh >= 60` or `ped_pool >= 75%`, remaining distant registered entities stay registered in the census (`defer_script_veh_headroom` / `defer_ped_pool_watermark`), and **automatically promote into materialization** the instant the player moves closer or a closer entity leaves — without losing identity or re-discovering them!
3. **Zero network saturation**: Even with `300+` or `600+` registered entities in the census, UDP bandwidth remains strictly bounded by the **4-Tier Weighted Deficit Round-Robin Scheduler** (`<= 6` datagrams per `66 ms` tick, `<= 1,050 B` sealed each) + fragmented `2 s` `PopPresenceManifest` (`<= 4` datagrams/kind every `2 s`). Distant/parked/deferred entities consume only `~4 B` in the `2 s` presence manifest (`~16 bps` each!) until they move or enter proximity!

### 1.2 Seqlock Heap / `read_into` Stack Safety & Measured Cost Budget

- **Mandatory Stack-Safety Rule (Zero `Region::read` Panic, Zero Windows Script-Thread Stack Overflow)**:
  - In `IPC v26`, `Region<T>::read()` used a stack array `let mut raw = [0u64; 512]` (`4,096 B` cap) and returned `T` by value.
  - Under `IPC v27`:
    - `LocalPopSnapshot` = **`90,256 B` (`88.14 KiB`, `11,282` `u64` words)**
    - `RemotePopSnapshot` = **`90,352 B` (`88.23 KiB`, `11,294` `u64` words)**
    - Total `IpcFile` = **`309,952 B` (`302.7 KiB`)** — fits completely in L2/L3 cache!
  - **`Region<T>::read_into(&self, dst: &mut T) -> bool`**:
    - Copies `Self::WORDS` `AtomicU64` words directly into a caller-owned heap `Box<T>` (reused across ticks -> **`0 B` stack temporary**, **`0` per-tick heap allocations**).
    - **Adaptive prefix optimization (`read_pop_*_into`)**: For `LocalPopSnapshot` and `RemotePopSnapshot`, we STILL copy atomically under the seqlock, AND also provide exact prefix-aware helpers or full `read_into`:
      - Full `90.3 KiB` sequential `AtomicU64` seqlock copy in L2/L3 cache costs **`~4–12 µs`** (`< 0.08%` of a `16.6 ms` 60 FPS frame; exact µs measured by a dedicated `coop-ipc` timing test on implementation!).
      - Callers hold `(scratch: Box<T>, active: Box<T>)` and swap pointers ONLY when `read_into(&mut scratch)` returns `true` (a contended read never corrupts `active`).
  - **`Region<T>::read_boxed(&self) -> Option<Box<T>>`**: Allocates directly via `alloc_zeroed` (`0 B` of `T` ever on the stack, even in debug builds!) and fills via `read_into` — used by `inspect --json`, `ipc_watch`, and tests.
  - **`Region<T>::read(&self) -> Option<T>`**: Enforces **compile-time** `const { assert!(Self::WORDS <= 512) }` so calling `.read()` on a large snapshot is a compile error, never a runtime panic!
  - **Why contiguous `~90 KiB` heap-backed seqlock beats IPC pagination**:
    - Guarantees **100% atomic cross-reference integrity** between `vehs[..veh_count]` and seated occupants `peds[..ped_count]` on the exact same `pop_epoch` (impossible to tear page 0 vehicles against page 4 occupants!).
    - Only `309,952 B` (`302.7 KiB`) total shared-memory file (vs. `75.6 KiB` in `v26`), `0 B` stack cost, `~4–12 µs` copy time.
    - **Wire UDP** IS paginated/fragmented (`PopPedBatch`, `PopVehBatch`, fragmented `PopPresenceManifest`, chunked `PopDespawn`).

---

## 2. Shared-Memory IPC ABI (`IPC v27`, `LARPC27\0`)

> **Binary Layout Rules**: Every struct is `#[repr(C)]`, zero implicit padding, `size_of` a multiple of `8`, identical layout on Linux x86_64 and Windows x86_64 MSVC/GNU, enforced by compile-time `size_of` / `align_of` / `offset_of!` assertions. Incompatible `LARPC26\0` files are cleanly rejected/reset with zero UB.

### 2.1 Constants & `> 255` Overflow Audit

```rust
pub const MAGIC: [u8; 8] = *b"LARPC27\0";
pub const VERSION: u32 = 27;

pub const MAX_POP_PEDS: usize = 640;       // Covers 100% of PED_POOL (600) + headroom; requires u16 counts/indices!
pub const MAX_POP_VEHS: usize = 768;       // Covers 100% of VEHICLE_POOL (~700) + headroom; requires u16 counts/indices!
pub const VEH_LOOK_QUEUE_CAP: usize = 64;  // 2x Beta.2 (32 -> 64)
pub const QUEUE_CAP: usize = 128;          // 2x Beta.2 (64 -> 128)
```

**Explicit `> 255` Width Verification Table** (every count & index checked):
| Field / Path | Beta.2 (`v26`) Width | `v27 / v28` Width | Max Value Handled | Overflow Handling |
| --- | --- | --- | --- | --- |
| `Header::world_pop_peds_live` / `vehs_live` | `AtomicU8` (**truncated at 255!**) | **`AtomicU16`** (in cache line 3, bytes `128..192`) | `65,535` | Zero truncation up to `640 / 768` |
| `Header::world_pop_peds_registered` / `vehs_registered` | *(none)* | **`AtomicU16`** | `65,535` | Exact live census total |
| `Header::world_pop_peds_pending` / `vehs_pending` | *(none)* | **`AtomicU16`** | `65,535` | Exact `registered - materialized` |
| `Header::world_pop_overflow_peds` / `vehs` | *(none)* | **`AtomicU16`** | `65,535` | Exact measurable count `> 640` / `> 768` |
| `ZoneControlState::ped_count` / `veh_count` | `u8` (**truncated at 255!**) | **`u16`** | `65,535` | Exact active slot count in `RemotePopSnapshot` |
| `LocalPopSnapshot::ped_count` / `veh_count` | `u8` (**truncated at 255!**) | **`u16`** | `65,535` | Exact active slot count in `LocalPopSnapshot` |
| `PopFunnelCounters` counts | *(none)* | **`u16`** / **`u32`** | `65,535` / `4B` | Never wraps on `600 / 700` pools |
| `PopPresenceManifest` entries & chunks | *(none)* | `total_entities: u16`, `chunk_count: u8` (`1..=8`, `220/chunk` = `1,760` entries!) | `1,760` per kind | Fragmented reliably under `<= 940 B` sealed |
| `PopDespawn` IDs | `<= 128` silent `.min(128)` | Chunked via `pop_despawn_chunks()` (`<= 128`/msg, unlimited total) | `65,000` | Zero silent truncation even on `640+768` wipe |
| `MAX_PEER_POP_TOMBSTONES` (`server.rs`) | `256` (**overflowed at >256!**) | **`2,048`** per peer | `2,048` | Exceeds `640 + 768 = 1,408` simultaneous retirements |

### 2.2 Flags & Despawn Reasons

**Extended `pop_pflag` (`u16`)**:
```rust
pub const DEAD: u16              = 1 << 0; // 0x0001
pub const COMBAT: u16            = 1 << 1; // 0x0002
pub const FLEEING: u16           = 1 << 2; // 0x0004
pub const RAGDOLL: u16           = 1 << 3; // 0x0008
pub const IN_VEH: u16            = 1 << 4; // 0x0010
pub const MISSION_FRIENDLY: u16  = 1 << 5; // 0x0020
pub const PARENT_SHARED_VEH: u16 = 1 << 6; // 0x0040 (`veh_net_id` refers to SharedVehicle.net_id!)
pub const SEATED_COMPACT: u16    = 1 << 7; // 0x0080 (wire hint: pos/vel/heading inherited from parent vehicle)
pub const KNOWN: u16             = 0x00ff;
```

**`PopDespawnReason` (`u8`)**:
```rust
pub const REASON_EXPLICIT_OWNER: u8    = 0; // Left Owner pool / absent from LocalPopSnapshot
pub const REASON_SCOPE_EXIT: u8        = 1; // Exceeded SCOPE_EXIT_DIST_M (190 m)
pub const REASON_PROMOTED_SHARED: u8   = 2; // Promoted in place to SharedVehicle (Mirror MUST release in place!)
pub const REASON_MIGRATION_RETIRED: u8 = 3; // Unmatched old-owner remnant after handover grace
pub const REASON_MANIFEST_EXPIRED: u8  = 4; // Absent from >= 2 consecutive complete manifests / orphan lease
pub const REASON_HEADROOM_EVICTED: u8  = 5; // Reserved for explicit physical-pressure demotion
pub const REASON_SESSION_RESET: u8     = 6; // Profile Off, Solo decoupling, or disconnect
```

### 2.3 Exact Struct Layouts & Byte Offsets

#### `Header` (`192 B`, `align(64)` — 3 cache lines, zero implicit padding)
- **Bytes `0..64`**: Identical to `IPC v26` (`magic = "LARPC27\0"`, `version = 27`, `struct_size = FILE_SIZE`, heartbeats, feature_flags, pids, server_tick, rtt, pool pcts, remote_count, etc.).
- **Bytes `64..128`**: Identical to `IPC v26` EXCEPT bytes `68..70` become `_hdr_legacy_pad: [u8; 2]` (no `u8` truncation of live pop counts!).
- **Bytes `128..192` (Cache Line 3 — Full-Population `u16` Atomic Telemetry)**:
  - `128..130`: `world_pop_peds_live: AtomicU16` (materialized live peds on Mirror, or emitted peds on Owner)
  - `130..132`: `world_pop_vehs_live: AtomicU16` (materialized live vehs on Mirror, or emitted vehs on Owner)
  - `132..134`: `world_pop_peds_registered: AtomicU16` (total peds in shared-zone census, `0..=640`)
  - `134..136`: `world_pop_vehs_registered: AtomicU16` (total vehs in shared-zone census, `0..=768`)
  - `136..138`: `world_pop_peds_pending: AtomicU16` (registered but awaiting materialization)
  - `138..140`: `world_pop_vehs_pending: AtomicU16` (registered but awaiting materialization)
  - `140..142`: `script_veh_used: AtomicU16` (verified `VEHICLE_SCRIPT_COUNT`)
  - `142..144`: `script_veh_cap: AtomicU16` (`100` on build `1.0.2.1`)
  - `144..146`: `pending_veh_used: AtomicU16` (`WORLD_ENTITY_MGR + 0x3290`)
  - `146..148`: `pending_veh_cap: AtomicU16` (`100` on build `1.0.2.1`)
  - `148..150`: `world_pop_overflow_peds: AtomicU16` (eligible peds exceeding `MAX_POP_PEDS = 640`, measurable!)
  - `150..152`: `world_pop_overflow_vehs: AtomicU16` (eligible vehs exceeding `MAX_POP_VEHS = 768`, measurable!)
  - `152..156`: `pop_epoch: AtomicU32`
  - `156..192`: `_hdr_ext_reserved: [u8; 36]`

#### `PopPedSlot` (`64 B`, align `8`)
| Offset | Size | Field | Type | Meaning |
| ---: | ---: | --- | --- | --- |
| `0` | `1` | `active` | `u8` | `1` = registered active slot, `0` = empty |
| `1` | `1` | `kind` | `u8` | `PopPedKind` (`0=Ambient`, `1=Police`, `2=MissionHostile`, `3=Combat`) |
| `2` | `1` | `seat` | `i8` | `-1` driver, `0..=7` passenger |
| `3` | `1` | `priority_tier` | `u8` | `0=Critical`, `1=Near`, `2=Mid`, `3=Far/Stationary/Seated` |
| `4` | `2` | `net_id` | `u16` | Stable owner-local (`LocalPop`) or server-canonical (`RemotePop`) ID (`1..=65000`) |
| `6` | `2` | `entity_gen` | `u16` | Non-zero generation counter (blocks ABA rapid-ID reuse collisions) |
| `8` | `2` | `flags` | `u16` | `pop_pflag::KNOWN` |
| `10` | `2` | `health` | `u16` | Current ped health |
| `12` | `4` | `veh_net_id` | `u32` | `0` = on foot; canonical `PopVeh.net_id` or `SharedVehicle.net_id` (when `PARENT_SHARED_VEH` set) |
| `16` | `4` | `weapon` | `u32` | Equipped weapon hash |
| `20` | `4` | `variation_hash` | `u32` | `0` unless verified read-only probe supplies a real digest (never fabricated) |
| `24` | `8` | `model_hash` | `u64` | Verified model key (`0` invalid for spawn) |
| `32` | `12` | `pos` | `[f32; 3]` | World position `[x, y, z]` |
| `44` | `12` | `vel` | `[f32; 3]` | World velocity `[vx, vy, vz]` |
| `56` | `4` | `heading` | `f32` | Heading radians |
| `60` | `4` | `age_ms` | `u32` | Time since last kinematics sample (informational; **never** triggers turn-wait despawn) |
| **Total** | **`64`** | | | **0 implicit padding bytes** |

#### `PopVehSlot` (`64 B`, align `8`)
| Offset | Size | Field | Type | Meaning |
| ---: | ---: | --- | --- | --- |
| `0` | `1` | `active` | `u8` | `1` = registered active slot, `0` = empty |
| `1` | `1` | `kind` | `u8` | `PopVehKind` (`0=Ambient`, `1=Police`, `2=MissionLocked`) |
| `2` | `1` | `veh_kind` | `u8` | `VehicleKind` (`0=Ground`, `1=Bike`, `2=Boat`, `3=Air`) |
| `3` | `1` | `steer_i8` | `i8` | Quantized steering `-127..=127` |
| `4` | `2` | `net_id` | `u16` | Stable owner-local (`LocalPop`) or server-canonical (`RemotePop`) ID |
| `6` | `2` | `entity_gen` | `u16` | Non-zero generation counter |
| `8` | `2` | `flags` | `u16` | `vflag::KNOWN` |
| `10` | `1` | `priority_tier` | `u8` | `0..=3` rotation tier |
| `11` | `1` | `pop_type` | `u8` | Engine population type (`0` unknown, `1..=6` ambient, `7` permanent, `8` script/mission) |
| `12` | `4` | `look_hash` | `u32` | Compact vehicle appearance digest (`0` = default/unmodified) |
| `16` | `8` | `model_hash` | `u64` | Verified model key |
| `24` | `12` | `pos` | `[f32; 3]` | World position `[x, y, z]` |
| `36` | `12` | `vel` | `[f32; 3]` | World velocity `[vx, vy, vz]` |
| `48` | `12` | `rot` | `[f32; 3]` | Euler rotation `[pitch, roll, yaw]` |
| `60` | `4` | `age_ms` | `u32` | Time since last kinematics sample |
| **Total** | **`64`** | | | **0 implicit padding bytes** |

#### `ZoneControlState` (`16 B`, align `4`)
`cell_x: i16 (+0)`, `cell_y: i16 (+2)`, `owner_id: u8 (+4)`, `profile: u8 (+5)`, `solo: u8 (+6)`, `is_owner: u8 (+7)`, `ped_count: u16 (+8)`, `veh_count: u16 (+10)`, `pop_epoch: u32 (+12)`. (`16 B`, 0 implicit padding.)

#### `PopFunnelCounters` (`128 B`, align `8`)
| Offset | Size | Fields | Meaning |
| ---: | ---: | --- | --- |
| `0..8` | `8` | `snapshot_seq: u32`, `pop_epoch: u32` | Monotonic telemetry sequence & zone epoch |
| `8..32` | `24` | `12 × u16`: `peds_detected`, `peds_eligible`, `peds_registered`, `peds_materialized`, `vehs_detected`, `vehs_eligible`, `vehs_registered`, `vehs_materialized`, `police_detected`, `police_synced`, `mission_detected`, `mission_synced` | Full 6-stage funnel totals (`registered` = emitted on Owner / relayed on Server / present on Guest IPC) |
| `32..72` | `40` | `20 × u16`: `excl_player_or_standin`, `excl_shared_veh_dedup`, `excl_dormant_pool`, `excl_non_human_or_invalid`, `excl_out_of_scope`, `excl_orphan_occupant`, `excl_census_overflow_peds`, `excl_census_overflow_vehs`, `excl_legacy_profile_cap`, `defer_loading_model`, `defer_asking_vehicle`, `defer_waiting_parent_veh`, `defer_script_veh_headroom`, `defer_ped_pool_watermark`, `defer_pending_veh_guard`, `defer_model_budget_busy`, `defer_spawn_rate_queued`, `defer_cutscene`, `defer_promoted_local`, `srv_pending_registration` | Exact per-reason exclusions, measurable census overflow (`> 640 / > 768`), and explicit pending-materialization counts! |
| `72..80` | `8` | `4 × u16`: `script_veh_used`, `script_veh_cap`, `pending_veh_used`, `pending_veh_cap` | Verified live physical pool watermarks |
| `80..112` | `32` | `8 × u32`: `despawn_explicit_total`, `despawn_scope_total`, `despawn_promoted_total`, `despawn_manifest_expired_total`, `rotation_turns_total`, `look_asm_evicted_total`, `recycle_hits_total`, `create_failures_total` | Cumulative session lifecycle & health counters |
| `112..128` | `16` | `ped_pool_used: u16`, `ped_pool_cap: u16`, `veh_pool_used: u16`, `veh_pool_cap: u16`, `srv_pressure_throttled: u16`, `_reserved: [u8; 6]` | Live `PED_POOL` / `VEHICLE_POOL` occupancy + server pressure indicator |
| **Total** | **`128`** | | **0 implicit padding bytes** |

#### Snapshot Container Regions
- **`LocalPopSnapshot` (`90,256 B`, align `8`)**: `ped_count: u16 (+0)`, `veh_count: u16 (+2)`, `pop_epoch: u32 (+4)`, `scan_seq: u32 (+8)`, `flags: u32 (+12)`, `telemetry: PopFunnelCounters (+16, 128 B)`, `peds: [PopPedSlot; 640] (+144, 40,960 B)`, `vehs: [PopVehSlot; 768] (+41,104, 49,152 B)`.
  - Mirror DLL writes its live `materialized + defer_* + pool_*` metrics into `LocalPopSnapshot.telemetry` (with `ped_count = 0, veh_count = 0`) so `coop-client` reads Mirror funnel telemetry cleanly with zero extra IPC region!
- **`RemotePopSnapshot` (`90,352 B`, align `8`)**: `zone: ZoneControlState (+0, 16 B)`, `activity: ActivityState (+16, 96 B)`, `telemetry: PopFunnelCounters (+112, 128 B)`, `peds: [PopPedSlot; 640] (+240, 40,960 B)`, `vehs: [PopVehSlot; 768] (+41,200, 49,152 B)`.
- **IpcEvent helpers**:
  - `IpcEvent::pop_despawn_with_reason(is_vehicle: bool, net_id: u16, reason: u8)` (stores `reason` in `ev.role`; `pop_despawn` delegates with `reason = 0`).
  - `IpcEvent::vehicle_register_promoted(tag, model, kind, pos, heading, promoted_pop_net_id: u16)` (stores `promoted_pop_net_id` in `ev.u32_b`; `0` = normal).
- **Total `IpcFile` Size (`IPC v27`)**: **`309,952 B` (`302.7 KiB`)** (exact `FILE_SIZE` locked by compile-time assertions in `coop-ipc`).

---

## 3. Wire Protocol ABI (`Wire v28`, `coop_proto::VERSION = 28`)

> All datagrams remain strictly **`<= 1,050 B`** sealed (`<= 1,100 B` safe MTU). Legacy `v27` peers are rejected cleanly with `RefuseReason::BadVersion`. `AnimWireSnapshot` (Beta.2 Option B, `0x80` on `PlayerState`, `ReliableMsg::AnimSnapshot` kind `57`) is **100% byte-for-byte unchanged**.

### 3.1 `PopProfile` Wire Values & Defaults
- `Off = 0 (0,0)`, `Light = 1 (6,12)`, `Medium = 2 (12,24)`, `Heavy = 3 (20,36)`, **`Full = 4` (uncapped census `(768, 640)`; materialization gated strictly by verified physical engine ceilings)**.
- `PopProfile::parse` accepts `"full" | "4" | "all" | "uncapped"` plus all legacy tokens (`off`, `light`, `medium`, `heavy`, `0..=3`).
- **New Session Default**: `coop-server --pop-profile` defaults to **`"full"`**; `LauncherConfig::default()` defaults to **`PopProfile::Full`**.
- **Existing `.ini` Preservation**: Launcher loads existing `off|light|medium|heavy` strictly read-only without rewriting user `.ini` files and shows a visible non-destructive "Use Full" migration option in UI.

### 3.2 Unreliable Population Messages (`<= 1,050 B` Sealed)

#### 1. `UnreliableMsg::PopPedBatch` (kind = `5`)
- **Batch header (`11 B`)**: `pop_epoch: u32`, `cell_x: i16`, `cell_y: i16`, `seq: u16`, `count: u8` (`<= MAX_POP_PED_BATCH = 48`).
- **Per-entity compact encoding (`PopPedState`)**:
  - `net_id: u16 (2)`, `entity_gen: u16 (2)`, `packed: u8 (1)` (`kind:2 | tier:2 | has_model:1 | has_veh:1 | has_variation:1 | seated_compact:1`)
  - Optional: `model_hash: u64 (8)` if `has_model`, `variation_hash: u32 (4)` if `has_variation`, `veh_net_id: u32 (4)` if `has_veh`
  - If `seated_compact == 0`: `pos: [f32; 3] (12)`, `vel_cm_s: [i16; 3] (6)`, `heading_u16: u16 (2)`
  - Always: `health: u16 (2)`, `weapon: u32 (4)`, `flags: u16 (2)`, `seat: i8 (1)`
  - **Sizes**: Seated delta **`18 B`** | On-foot delta **`34 B`** | On-foot keyframe **`42 B`** (`46 B` with variation).
  - **Dynamic MTU packer `pop_ped_batches(...)`**: Greedily packs strictly under **`<= 1,050 B` sealed** (`<= 48` entities/datagram).

#### 2. `UnreliableMsg::PopVehBatch` (kind = `6`)
- **Batch header (`11 B`)**: `pop_epoch: u32`, `cell_x: i16`, `cell_y: i16`, `seq: u16`, `count: u8` (`<= MAX_POP_VEH_BATCH = 32`).
- **Per-entity compact encoding (`PopVehState`)**:
  - `net_id: u16 (2)`, `entity_gen: u16 (2)`, `packed: u8 (1)` (`kind:2 | veh_kind:2 | tier:2 | has_model:1 | has_look:1`)
  - Optional: `model_hash: u64 (8)` if `has_model`, `look_hash: u32 (4)` if `has_look`
  - Always: `pos: [f32; 3] (12)`, `vel_cm_s: [i16; 3] (6)`, `rot_mrad: [i16; 3] (6)`, `steer_i8: i8 (1)`, `flags: u16 (2)`, `pop_type: u8 (1)`
  - **Sizes**: Delta **`33 B`** | Keyframe **`41 B`** (`45 B` with `look_hash`).
  - **Dynamic MTU packer `pop_veh_batches(...)`**: Greedily packs strictly under **`<= 1,050 B` sealed** (`<= 32` entities/datagram).

#### 3. `UnreliableMsg::PopPresenceManifest` (kind = `8`, fragmented, `<= 1,050 B` sealed)
- **Header (`12 B`)**: `pop_epoch: u32`, `manifest_seq: u16`, `flags_kind: u8` (`bit 0`: `is_veh`), `chunk_idx: u8` (`0..chunk_count`), `chunk_count: u8` (`1..=8`), `count: u8` (`<= 220`), `total_entities: u16` (`0..=1,760`).
- **Body**: `count × (net_id: u16, entity_gen: u16)` (`4 B` each -> max `220 × 4 + 47 = 927 B <= 1,050 B` sealed!).
- **Fragmented Full-Pool Retention**:
  - `640` peds = **`3` chunks** (`220 + 220 + 200`); `768` vehicles = **`4` chunks** (`220 + 220 + 220 + 108`).
  - Sent every `2,000 ms` by Owner (`~3.5 pkt/s`, `~26 kbps` worst case for **1,408** registered entities!).
  - Server assembles chunks by `(manifest_seq, is_veh, chunk_mask: u8)` and refreshes `last_present_ms` on every received chunk. Missing-entity expiry runs **ONLY** when ALL `chunk_count` chunks of a manifest complete AND an entity is absent from **`>= 2` consecutive complete manifests** (or `POP_ORPHAN_LEASE_MS = 20_000 ms` total silence) — **zero false despawns from packet loss or rotation!**

### 3.3 Reliable Messages (`ReliableChannel` Priority-Paced)

| Kind | Message | Wire v28 Change | Purpose & Overflow Guard |
| ---: | --- | --- | --- |
| `32` | `VehicleRegister` | `+ promoted_pop_net_id: u16` (`0` = normal) | Atomic server retirement of promoted `PopVeh` (`PopDespawn(PromotedToShared)` emitted strictly before `VehicleSpawned` -> zero duplicates). |
| `48` | `ZoneAssignment` | `+ pop_epoch: u32` | Epoch-fences `Pop*Batch`, `PopPresenceManifest`, and `PopDespawn` across cell ownership handovers & solo switches. |
| `49` | `PopDespawn` | `+ pop_epoch: u32, reason: u8`, chunked via `pop_despawn_chunks()` (`<= 128` peds + `<= 128` vehs per frame) | Eliminates silent truncation past `128` IDs even on a full `640+768` zone clear. |
| `53` | `ClientHealthReport` | `+ script_veh_used: u16, script_veh_cap: u16, pending_veh_used: u16, ped_pool_used: u16` | Server enforces real physical pressure telemetry (`VEHICLE_SCRIPT_COUNT` & `PENDING_VEH_GUARD`) accurately. |
| `58` | `PopTelemetryReport` *(new)* | `pop_epoch: u32, role: u8`, `detected/eligible/registered/materialized` (`8 × u16`), `police_tot/synced` (`2 × u16`), `overflow_peds/vehs` (`2 × u16`), `top_defer` (`6 × u16`) (`~45 B`) | Sent every `2,000 ms`; exposes full 6-stage funnel + overflow + pending materialization counts in server logs & `inspect --json`. |

**Reliable Lane Separation (Zero 32-Slot Window Congestion)**:
- Both `coop-server` and `coop-client` split outbound reliable frames into:
  1. **Control Lane (Strict Priority, Unthrottled)**: `PopDespawn`, `ZoneAssignment`, `VehicleSpawned`, `VehicleRegister`, `PlayerJoined/Left`, `StoryState`, `AnimSnapshot`, `VehicleDamage`, `PopEntityImpact`, `WantedLevel`, `ReviveState`.
  2. **Cosmetic Lane (Token-Bucket Paced)**: `VehicleAppearance { is_pop: true, .. }` chunks admitted into `ReliableChannel` ONLY when `reliable.pending_len() < 16` at **`<= 2` chunks / `100 ms`** per peer (preserving `>= 16/32` `ack_bits` slots permanently for control traffic!).

---

## 4. Rotation, Census Registration vs. Materialization, Authority Handover & Deduplication

1. **4-Tier Weighted Deficit Round-Robin (`PopRotationScheduler`, pure deterministic module in `coop-proto`)**:
   - **Tier 0 (`100 ms` / `10 Hz`)**: `d <= 35 m` OR `Police` (active/siren/wanted) OR `Combat` OR `Mission` OR fast vehicle (`>= 10 m/s` within `60 m`) OR discrete state edge (seat/weapon/siren/death/ragdoll).
   - **Tier 1 (`250 ms` / `4 Hz`)**: moving vehicles & walking peds `35..85 m`.
   - **Tier 2 (`500 ms` / `2 Hz`)**: moving entities `85..160 m` or idle standing peds `35..85 m`.
   - **Tier 3 (`2,000 ms` / `0.5 Hz` delta-suppressed)**: empty parked cars (`< 0.25 m/s`, `d > 35 m`, no siren), seated passive occupants (`18 B`), stationary far peds `> 85 m`. Any wake-up promotes immediately to Tier 0/1!
   - **Hard Per-Tick Network Budget**: `<= 3` veh + `<= 3` ped datagrams per `66 ms` tick (`<= 1,050 B` sealed each) — guarantees steady bandwidth stays **`~150–400 kbps`** even when `300+` or `600+` entities are registered in the census!
2. **Decoupled Census Registration vs. Safe Materialization**:
   - Under `PopProfile::Full`, Server admits **ALL** eligible entities in scope (`up to 640 peds / 768 vehs`) into the Guest's **Census** strictly ordered by `(priority_rank, distance_to_guest, net_id)` within the per-tick datagram budget (`<= 24` new census registrations/tick when healthy, backing off only under extreme network backlog — NEVER artificially capping at `12/36/192/96`!).
   - **Guest `coop-client`** keeps **ALL** registered entities in `pop_peds` / `pop_vehs` until explicit `PopDespawn`, `ZoneAssignment` clear (`solo/owner/off`), connection reset, or `POP_CLIENT_ORPHAN_LEASE_MS = 25_000 ms` dead-link fallback, and writes them into `RemotePopSnapshot` **pre-sorted by `(priority_tier, distance_to_local, net_id)`** so Guest DLL's first loop slots are ALWAYS the closest Mission/Police/Combat/Moving entities!
   - **Guest DLL Materialization** stays strictly inside verified physical limits (`VEHICLE_SCRIPT_COUNT` reserve `>= 20` free roam / `>= 30` mission, `PENDING_VEH_GUARD = 60`, `PED_POOL < 75%`, `MAX_INFLIGHT_MODELS = 2`), explicitly counting every registered-but-not-yet-materialized slot in `PopFunnelCounters` (`defer_script_veh_headroom`, `defer_ped_pool_watermark`, `defer_pending_veh_guard`, `defer_model_budget_busy`, `defer_spawn_rate_queued`, `defer_waiting_parent_veh`).
   - **Legacy Profiles (`Light`/`Medium`/`Heavy`)**: Continue enforcing their exact `(6,12)` / `(12,24)` / `(20,36)` caps and beta.2 ramp behavior for backward compatibility & low-end hardware!
3. **Seamless Spatial Authority Handover (`2,500 ms` Grace)**:
   - On `OldOwner -> NewOwner` migration, Server holds canonical entities for `MIGRATION_ADOPTION_GRACE_MS = 2_500 ms`.
   - `NewOwner` entities matching either exact canonical `net_id` (in-place `Mirror -> Owner` adoption) OR spatial match `(is_veh, model_hash, dist_3d <= 8.0 m)` re-bind to the **same canonical `WorldEntityId`** with zero despawn flash; unmatched remnants retire via `PopDespawn(REASON_MIGRATION_RETIRED)`.

---

## 5. Retrocompatibility (`LCRBOT01..06`) & Required Synthetic Test Matrix

- **`LCRBOT01..06` Recordings**: Unchanged byte format (`PlayerState` + `AnimWireSnapshot` unchanged in `Wire v28`).
- **Required Synthetic & Real Multi-Client Tests**:
  1. **Standard Stress (`140` peds + `72` vehicles)**: Real 2-client + server over `SimLink` (`20 / 120 / 250 ms` RTT, packet loss, jitter) verifying births, explicit despawns, police Tier-0 priority, authority migration, shared-vehicle promotion dedup, reconnects, zero turn-wait disappearances, and `<= 1,050 B` MTU.
  2. **Above-192/96 & `> 255` Census Proof (`320` peds + `160` vehicles AND full-pool `600` peds + `700` vehicles)**: Real 2-client + server proving `> 255` `u16` counts (`ped_count == 320` / `600`, `veh_count == 160` / `700`) pass end-to-end through `LocalPopSnapshot -> Wire v28 -> ZoneAuthority -> RemotePopSnapshot` with fragmented `PopPresenceManifest` (`3–4` chunks), chunked `PopDespawn` (`> 128` IDs), bounded per-tick network budget (no saturation!), nearest-first ordering, and explicit measurable overflow counting (`650` peds -> `640` registered + `excl_census_overflow_peds == 10`; `780` vehs -> `768` registered + `excl_census_overflow_vehs == 12`)!
  3. **Seqlock Heap/Stack Safety & Timing Proof**: Unit test in `coop-ipc` verifying `read_pop_local_into` / `read_pop_remote_into` / `read_pop_*_boxed` work cleanly on a small `64 KiB` thread stack (proving zero stack overflow!) and measuring real copy latency in microseconds.
  4. **Reliable Cosmetic Lane Proof**: `64+` vehicle appearances (`192+` reliable chunks) concurrently with `PopDespawn` + `PlayerJoined` + `StoryState` proving control latency `<= 2 RTT` and `reliable.pending_len()` never deadlocks the 32-slot window.
  5. **Legacy Profile & `LCRBOT01..06` Preservation Proof**: `Off`/`Light`/`Medium`/`Heavy` keep exact caps; `Full` is default for new sessions; `Wire v27` / `IPC v26` rejected cleanly.
