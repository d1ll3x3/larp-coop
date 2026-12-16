# Beta.2 Option B Animation ABI & Wire Specification (`Wire v27` / `IPC v26` `LARPC26`)

**Status:** Approved & Active Implementation Specification (Option B — aligned with `qa/ANIM_ENGINE.md` §4 and `qa/ANIM_CONTRACT.md`)  
**Frozen Option B Boundary:**
- Wire protocol: **`coop_proto::VERSION = 27`** (bumped from `26`; rejects `v26` cleanly)
- Shared-memory IPC: **`coop_ipc::VERSION = 26`**, **`MAGIC = *b"LARPC26\0"`**, **`FILE_SIZE = 75_584` B** (bumped from `v25` / `"LARPC25\0"` / `74_816` B; all `v25` offsets `0..74_816` preserved byte-identically)
- Feature flags: `coop_ipc::feature::DEFAULT` unchanged
- Beta.1 / Option A fallback: **always preserved** whenever `LocalAnimSlot.valid == 0`, `RemoteAnimSlot.valid == 0`, `PlayerState::anim.is_empty()`, or `LARP_COOP_ANIM_V2=0`.

> **Non-Negotiable Invariants:**
> 1. **Closed semantic vocabulary only (`ActionKind`: `BaseLocomotion 1..=6`, `StanceModifier 16..=18`, `UpperBodyAction 32..=35`, `FullBodyAction 48..=57`):** remote peers never command arbitrary native task IDs, clip dictionary names, or private memory writes.
> 2. **Zero fabricated clip metadata:** `elapsed_ms` is strictly relative elapsed duration (`0..=60_000` ms, frozen on pause) — never a fabricated `[0.0..1.0]` clip phase. `param_hash` carries only verified semantic hashes (`stance_hash` = clipset, `upper_hash` = weapon/upper context, `full_hash` = scenario hash or live `LookupActionResult` melee hash; `0` when unused).
> 3. **Zero retired dead ends:** no `crSkeleton`/`crFrame`/GPU pose injection, no motion-tree clip scraping + `TASK_PLAY_ANIM`, no clip catalogs.
> 4. **Clean version rejection:** mismatched Wire `v26` peers receive `RefuseReason::BadVersion` and packet decode refusal; mismatched `LARPC25` mappings are rejected by `Ipc::open_existing` with `io::ErrorKind::InvalidData` (and cleanly reset by `Ipc::open`).

---

## 1. Version Bump & Compatibility Summary

| Boundary | Previous (`2.0.0-beta.1`) | Option B (`Beta.2`) | Mismatch Behavior |
|---|---|---|---|
| `coop_proto::VERSION` | `26` | **`27`** | Sealed packet header version check rejects `v26` (`DecodeError::BadVersion`); `Hello.client_ver != 27` returns `RefuseReason::BadVersion`. |
| `coop_ipc::VERSION` / `MAGIC` | `25` / `"LARPC25\0"` | **`26` / `"LARPC26\0"`** | `Ipc::open_existing` returns `io::ErrorKind::InvalidData` on wrong magic, version, or `struct_size`. `Ipc::open` resets stale `v25` files cleanly. |
| `coop_ipc::FILE_SIZE` | `74_816` B | **`75_584` B** (`+768` B) | Every `v25` region (`header`..`story`, bytes `0..74_816`) keeps identical offsets and sizes; two 64-byte-aligned seqlock regions are appended at `74_816` and `75_008`. |
| `UnreliableMsg::PlayerState` | `move_sub` (`0x3f`) + optional `tasks` | Inline optional `anim: AnimWireSnapshot` signaled by lead bit `0x80` (`WIRE_HAS_ANIM`) | `0` extra bytes when `anim.is_empty()` (Fallback A); `13–49` B typical; `<= 94` B anim payload (`<= 241` B sealed worst case vs `1_100` B MTU). |
| `ReliableMsg::AnimSnapshot` | *(none)* | **`kind::ANIM_SNAPSHOT = 57`** (`player_id: u8`, `anim: AnimWireSnapshot`) | Sent strictly after `PlayerJoined` on join/reconnect; carries aged, sanitized sustained layers (`edges` cleared, expired finite impulses stripped, `> 5_000` ms unpaused skipped). |
| Fallback A (no Option B data) | Only mode | Automatic per-peer (`valid == 0` / empty `anim`) | Zero wire overhead; receiver falls back cleanly to Beta.1 / Option A (`from_beta1_player_state` or `PedAnimArbiter`). |

---

## 2. Exact `#[repr(C)]` IPC `v26` Layouts & Linux/Windows ABI Equality

All structs below use explicit fixed-width integer types (`u8`, `u16`, `u32`), explicit `_reserved` arrays, and **zero implicit compiler padding**, guaranteeing byte-for-byte identical size, alignment, and field offsets on both **Linux x86_64 (System V ABI)** and **Windows x86_64 (MSVC / MinGW ABI)**.

### 2.1 `AnimActionSlot` (`12` B, `#[repr(C)]`, align `4`)
Maps 1:1 to `coop_proto::anim::ActionRecord`:

| Offset | Size | Field | Type | Semantics & Bounds |
|---:|---:|---|---|---|
| `0` | `1` | `layer` | `u8` | `AnimLayer`: `0=BaseLocomotion`, `1=StanceModifier`, `2=UpperBodyAction`, `3=FullBodyAction` |
| `1` | `1` | `kind` | `u8` | `ActionKind`: closed grouped enum (`0=None`, `1..=6` base, `16..=18` stance, `32..=35` upper, `48..=57` full) |
| `2` | `1` | `phase` | `u8` | `ActionPhase`: `0 = None`, `1 = Active`, `2 = Ending`, `3 = Cancelled` |
| `3` | `1` | `flags` | `u8` | `coop_proto::anim::anim_flag` bitmask (`0x1f` max; `HAS_PARAM` computed on wire) |
| `4` | `2` | `instance_id` | `u16` | Non-zero monotonic episode ID per `(epoch, layer)` (`1..=65535`; `0` when unused) |
| `6` | `2` | `elapsed_ms` | `u16` | Relative elapsed duration since local onset (`0..=60_000` ms, frozen while paused) |
| `8` | `4` | `param_hash` | `u32` | Scoped semantic hash (`stance_hash` / `upper_hash` / `full_hash`; `0` when unused) |

- Compile-time checks: `size_of::<AnimActionSlot>() == 12`, `align_of::<AnimActionSlot>() == 4`.

### 2.2 `LocalAnimSlot` (`128` B, `#[repr(C, align(8))]`, DLL / Bot -> `coop-client`)

| Offset | Size | Field | Type | Semantics |
|---:|---:|---|---|---|
| `0` | `1` | `valid` | `u8` | `1` = Option B active & readable; `0` = disabled / Fallback A (client emits empty `anim`, `0` extra wire bytes) |
| `1` | `1` | `snap_flags` | `u8` | `coop_proto::anim::snap_flag` (`PAUSED = 1<<0`, `BETA1_FALLBACK = 1<<1`, `INITIAL_SNAPSHOT = 1<<2`) |
| `2` | `1` | `active_len` | `u8` | Active layer count `0..=4` |
| `3` | `1` | `edge_len` | `u8` | Recent edge/cancel trail count `0..=4` |
| `4` | `4` | `epoch` | `u32` | Non-zero sender session/reset epoch (`1..=u32::MAX`; increment on DLL reload or tracker reset) |
| `8` | `4` | `time_ms` | `u32` | Local game timer ms when sampled (matches `LocalSnapshot::time_ms`; frozen while `PAUSED`) |
| `12` | `4` | `seq` | `u32` | Monotonic publication sequence incremented on every local write |
| `16` | `48` | `active` | `[AnimActionSlot; 4]` | Active concurrent layers (`0..active_len`, distinct layers, `phase == Active`) |
| `64` | `48` | `edges` | `[AnimActionSlot; 4]` | Recent onset/end/cancel trail within `320 ms` (`0..edge_len`) |
| `112` | `16` | `_reserved` | `[u8; 16]` | Zeroed; reserved for future verified read-only fields |

- Compile-time checks: `size_of::<LocalAnimSlot>() == 128`, `align_of::<LocalAnimSlot>() == 8`, `size_of::<Region<LocalAnimSlot>>() == 192`.

### 2.3 `RemoteAnimSlot` (`128` B, `#[repr(C, align(8))]`, `coop-client` -> DLL / `inspect`)

| Offset | Size | Field | Type | Semantics |
|---:|---:|---|---|---|
| `0` | `1` | `active_peer` | `u8` | `1` = connected remote peer occupies this slot; `0` = unused |
| `1` | `1` | `valid` | `u8` | `1` = valid Option B `AnimLayerSnapshot` present; `0` = peer uses Fallback A (or timed out) |
| `2` | `1` | `player_id` | `u8` | Matches `RemotePlayerSlot::player_id` at the same index (always match by `player_id`) |
| `3` | `1` | `snap_flags` | `u8` | `coop_proto::anim::snap_flag` |
| `4` | `1` | `active_len` | `u8` | Active layer count `0..=4` |
| `5` | `1` | `edge_len` | `u8` | Recent edge/cancel trail count `0..=4` |
| `6` | `2` | `transit_ms` | `u16` | Estimated one-way transit + jitter-buffer age in ms (`0..=2_000`), ready for `ReceiverAnimReconciler::ingest` |
| `8` | `4` | `epoch` | `u32` | Sender session/reset epoch (`1..=u32::MAX`); changes reset receiver dedup tables |
| `12` | `4` | `seq` | `u32` | Monotonic per-peer delivery sequence (`1..=u32::MAX`) passed to `ReceiverAnimReconciler::ingest(Some(seq), ...)` |
| `16` | `4` | `age_ms` | `u32` | Milliseconds since newest Option B snapshot arrived (`u32::MAX` when `valid == 0`) |
| `20` | `4` | `time_ms` | `u32` | Sender `PlayerState::time_ms` of newest anim-bearing packet (`0` for reliable initial snapshot) |
| `24` | `48` | `active` | `[AnimActionSlot; 4]` | Active concurrent layers (`0..active_len`) |
| `72` | `48` | `edges` | `[AnimActionSlot; 4]` | Recent edge/cancel trail (`0..edge_len`, merged across packets arriving between DLL polls) |
| `120` | `8` | `_reserved` | `[u8; 8]` | Zeroed |

### 2.4 `RemoteAnimTable` (`512` B, `#[repr(C, align(8))]`)
```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C, align(8))]
pub struct RemoteAnimTable {
    pub slots: [RemoteAnimSlot; MAX_REMOTES], // 4 * 128 = 512 B
}
```
- Compile-time checks: `size_of::<RemoteAnimTable>() == 512`, `align_of::<RemoteAnimTable>() == 8`, `size_of::<Region<RemoteAnimTable>>() == 576`.

### 2.5 Complete `IpcFile` v26 Offset Table (`FILE_SIZE = 75_584` B)

| Region | Offset (B) | Size (B) | Status vs `v25` |
|---|---:|---:|---|
| `header: Header` | `0` | `128` | Identical (`magic = "LARPC26\0"`, `version = 26`, `struct_size = 75_584`) |
| `local: Region<LocalSnapshot>` | `128` | `1_152` | Identical |
| `client: Region<ClientState>` | `1_280` | `3_520` | Identical |
| `pop_local: Region<LocalPopSnapshot>` | `4_800` | `3_392` | Identical |
| `pop_remote: Region<RemotePopSnapshot>` | `8_192` | `3_520` | Identical |
| `game_to_client: SpscQueue` | `11_712` | `5_248` | Identical |
| `client_to_game: SpscQueue` | `16_960` | `5_248` | Identical |
| `pose_local: Region<PoseSlot>` | `22_208` | `448` | Identical (untouched for layout stability) |
| `pose_remote: Region<RemotePoseTable>` | `22_656` | `1_600` | Identical |
| `veh_look_g2c: VehLookQueue` | `24_256` | `25_216` | Identical |
| `veh_look_c2g: VehLookQueue` | `49_472` | `25_216` | Identical |
| `story: Region<StorySnapshot>` | `74_688` | `128` | Identical |
| **`anim_local: Region<LocalAnimSlot>`** | **`74_816`** | **`192`** | **New in `v26`** |
| **`anim_remote: Region<RemoteAnimTable>`** | **`75_008`** | **`576`** | **New in `v26`** |
| **Total (`FILE_SIZE`)** | **`75_584`** | **`75_584`** | Exact multiple of 64 B (`1_181 × 64`) |

---

## 3. Exact DLL Integration API (`crates/larp-coop-dll`)

### 3.1 `coop-ipc` Methods Exposed on `Ipc`
```rust
impl Ipc {
    /// Writes local layered animation snapshot (DLL / qa-peer producer -> coop-client).
    pub fn write_local_anim(&self, slot: &LocalAnimSlot);
    /// Reads latest consistent local animation snapshot (seqlock-protected).
    pub fn read_local_anim(&self) -> Option<LocalAnimSlot>;
    /// Writes mirrored remote layered animation table (coop-client producer -> DLL).
    pub fn write_remote_anim(&self, table: &RemoteAnimTable);
    /// Reads latest consistent remote animation table (seqlock-protected).
    pub fn read_remote_anim(&self) -> Option<RemoteAnimTable>;
}
```
Helper methods on `LocalAnimSlot` / `RemoteAnimSlot`:
- `is_valid(&self) -> bool` (`valid != 0 && epoch != 0 && active_len <= 4 && edge_len <= 4`)
- `active_slice(&self) -> &[AnimActionSlot]`
- `edge_slice(&self) -> &[AnimActionSlot]`

### 3.2 `coop-proto::anim` Fixed-Capacity Wire Type (`AnimWireSnapshot`)
```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnimWireSnapshot {
    pub epoch: u32,
    pub flags: u8,
    pub active_len: u8,
    pub edge_len: u8,
    pub active: [ActionRecord; LAYER_COUNT],       // 4
    pub edges: [ActionRecord; MAX_RECENT_EDGES],   // 4
}

impl AnimWireSnapshot {
    pub fn is_empty(&self) -> bool;
    pub fn is_well_formed(&self) -> bool;
    pub fn from_snapshot(snap: &AnimLayerSnapshot) -> Self;
    pub fn to_snapshot(&self) -> AnimLayerSnapshot;
    pub fn aged_for_initial_snapshot(&self, age_ms: u64) -> Self;
}
```
Notice `PlayerState` remains `Copy` with zero heap allocations on the 50 Hz UDP hot path (`pub anim: AnimWireSnapshot`).

### 3.3 Exact DLL Sender Path (Game Tick)
1. **When `LARP_COOP_ANIM_V2=0` (kill-switch / Beta.1 fallback):**
   - Publish `ipc.write_local_anim(&LocalAnimSlot::default())` (`valid = 0`).
   - `coop-client` emits empty `PlayerState::anim` (`0` extra wire bytes) and remote peers automatically use Fallback A.
2. **When `LARP_COOP_ANIM_V2=1` (default Option B):**
   - Build `LocalAnimObservation` from verified read-only build `1.0.2.1` engine state (`CPedLoco` stance, `CPedMotionData` movement clipset in `stance_hash`, weapon context in `upper_hash`, scenario hash or live `LookupActionResult` melee hash in `full_hash`, 4-tree read-only `CTask` predicates, `paused`).
   - Step `let snap = sender_tracker.step(now_ms, &obs);` (use `SenderAnimTracker::new(epoch)` with a non-zero `epoch` bumped on DLL init/reset).
   - Convert `snap` into `LocalAnimSlot` (`valid = 1`, `time_ms = local.time_ms`, monotonic `seq += 1`, `epoch = snap.epoch`, `snap_flags = snap.flags`, active/edge records copied into `active`/`edges`) and call `ipc.write_local_anim(&slot)`.
   - Continue writing `LocalSnapshot` (`flags`, `move_sub`, `scenario_hash`, `tasks`) as in Beta.1 so Fallback A and diagnostic parity remain 100% intact.

### 3.4 Exact DLL Receiver Path (Per Remote Stand-In Tick)
1. Call `let anim_table = ipc.read_remote_anim();`.
2. Look up the peer's `RemoteAnimSlot` by matching `slot.active_peer != 0 && slot.player_id == remote.player_id`.
3. **If `slot.is_valid()` (Option B path):**
   - Convert `slot` -> `AnimLayerSnapshot` (`epoch = slot.epoch`, `flags = slot.snap_flags`, `active` & `recent_edges` validated via `is_well_formed()`).
   - If `slot.seq != last_ingested_seq || slot.epoch != last_ingested_epoch`:
     - Call `reconciler.ingest(Some(slot.seq), now_ms, slot.transit_ms, &snap)`.
   - Call `let dirs = reconciler.step(now_ms);`.
   - Drive the 4 orthogonal native controllers (`BaseLocomotion`, `StanceModifier` with dedicated `stance_hash`, `UpperBodyAction` with dedicated `upper_hash`, `FullBodyAction` with dedicated `full_hash`) coupled with `NativeTaskGuard` (`qa/ANIM_ENGINE.md` §3.1, §4).
   - Because `coop-client` merges `recent_edges` across packets arriving between DLL frames and only increments `slot.seq` monotonically, brief activations (`60–150 ms`), back-to-back re-entries, and abrupt cancellations are delivered with **zero duplicates** and **zero skipped transitions**.
4. **If `anim_table.is_none()` or `!slot.is_valid()` (Fallback A):**
   - Route directly into the existing Stage 1 / Beta.1 path (`LocalAnimObservation::from_beta1_player_state` or `PedAnimArbiter` when `LARP_COOP_ANIM_V2=0`).

---

## 4. Wire `v27` Framing, Validation, Staleness & Bandwidth Budget

### 4.1 `UnreliableMsg::PlayerState` Tail (`kind::PLAYER_STATE = 1`)
- Internal wire-only flag bit `WIRE_HAS_ANIM: u8 = 0x80` on the optional trailing `move_sub` lead byte (`mflag::KNOWN` remains `0x3f`; bit `0x40` remains rejected as unknown).
- Encoding rules:
  1. If `move_sub == 0 && tasks.is_empty() && anim.is_empty()` -> write **0** trailing bytes (identical to `v26` minimum packet).
  2. Otherwise write `lead = (move_sub & 0x3f) | if !anim.is_empty() { 0x80 } else { 0 }`.
  3. If `move_sub & mflag::CLIPSET != 0 && flags & pflag::HASH_CARRIERS == 0` -> write `scenario_hash: u32`.
  4. If `!tasks.is_empty() || !anim.is_empty()` -> write `tasks.len() as u8` followed by `u16` task IDs (`0` count is valid **only** when `WIRE_HAS_ANIM` is set).
  5. If `!anim.is_empty()` -> write `encode_anim_snapshot(&anim.to_snapshot())` (`6..=94` B).
- Decoding rules:
  - Reject unknown `move_sub` bits (`lead & 0x40 != 0`), trailing zero lead bytes (`lead == 0 && remaining == 0`), `tasks_len > 12`, duplicate/out-of-range task IDs, malformed `anim` payloads, or trailing unconsumed bytes.

### 4.2 Compact `AnimLayerSnapshot` Binary Encoding (`6..=94` B)
- **Header (`6` B):**
  - byte `0`: `flags: u8` (`snap_flag::KNOWN = 0x07`; unknown bits rejected)
  - byte `1`: `counts: u8` = `(active_n & 0x0f) | ((edge_n & 0x0f) << 4)` (both `<= 4`; values `> 4` rejected)
  - bytes `2..6`: `epoch: u32` LE (`epoch == 0` rejected)
- **Records (`active_n` active + `edge_n` recent edges):**
  - `7` B when `param_hash == 0` (`HAS_PARAM == 0`), `11` B when `param_hash != 0` (`HAS_PARAM == 1`):
    - `0`: `(layer & 0x0f) | ((phase & 0x0f) << 4)`
    - `1`: `kind: u8` (closed grouped enum: `1..=6`, `16..=18`, `32..=35`, `48..=57`; `0=None` rejected in records; `kind.layer() == Some(layer)` enforced)
    - `2..4`: `instance_id: u16` LE (`0` rejected)
    - `4..6`: `elapsed_ms: u16` LE (`> 60_000` rejected)
    - `6`: `flags: u8` (`anim_flag::KNOWN = 0x1f`; unknown bits rejected)
    - `7..11` (only if `flags & HAS_PARAM != 0`): `param_hash: u32` LE (`0` rejected when `HAS_PARAM` is set)
- **Active invariants:** every active record must have `phase == ActionPhase::Active` and unique `layer` (no duplicate layers).
- **Hard Wire Budget (`MAX_ANIM_WIRE_BYTES = 94` B):**
  - Worst-case `AnimLayerSnapshot`: `6 + 4×11 + 4×11 = 94` B.
  - Worst-case sealed `PlayerState` (all optional fields + 12 tasks + worst-case 94 B anim + 12 B header + 16 B MAC): **`<= 241` B** (**21.9% of `MAX_DATAGRAM = 1_100` B**).
  - Typical 50 Hz combat overhead: **`~25–49` B/pkt** (`~10–20` kbps per peer).

### 4.3 `ReliableMsg::AnimSnapshot` (`kind::ANIM_SNAPSHOT = 57`)
- Payload: `player_id: u8` (`!= 0`) + `encode_anim_snapshot(&anim)` (`7..=95` B total).
- **Server-side caching & non-stale snapshot rules (`crates/coop-server/src/server.rs`):**
  1. Server validates every incoming `PlayerState::anim` (well-formed, closed enum). Invalid payloads are discarded before caching or relay.
  2. If a peer sends non-empty valid `anim`, server caches `peer.latest_anim = Some(st.anim)` and `peer.last_anim_ms = now_ms`. If a peer sends empty `anim` (Fallback A toggle), server clears `peer.latest_anim = None` so future joiners never inherit a stale Option B snapshot.
  3. On `send_initial_snapshot` (join / reconnect), for each other peer with `latest_anim`:
     - Compute `age_ms = now_ms.saturating_sub(other.last_anim_ms)`.
     - If `!paused && age_ms > 5_000`, skip sending (stale snapshot refused).
     - Otherwise sanitize via `aged = anim.aged_for_initial_snapshot(age_ms)` (strips expired finite actions, clears `recent_edges`, advances sustained `elapsed_ms` unless `PAUSED`, sets `snap_flag::INITIAL_SNAPSHOT`).
     - If `!aged.is_empty()` and (`aged.active_len > 0 || aged.flags & snap_flag::PAUSED != 0`), enqueue `ReliableMsg::AnimSnapshot { player_id: other.id, anim: aged }` strictly after `PlayerJoined`.
- **Client-side ordering & edge preservation (`crates/coop-client/src/client.rs`):**
  1. Per-peer `last_state_pkt` guarantees monotonic server packet ordering for `PlayerState` (and its `anim`).
  2. On incoming `PlayerState::anim`, `coop-client` ingests directly (never skipped by `Track::sample` midpoint switching!), merges unseen `recent_edges` from the last `320 ms` so packets arriving faster than DLL polls never overwrite unread brief edges, and increments `peer.anim_seq`.
  3. On incoming `ReliableMsg::AnimSnapshot { player_id, anim }`, `coop-client` applies it ONLY if `peer.anim_live` has not already received a strictly newer live UDP `PlayerState::anim` (preventing a delayed reliable snapshot from overwriting fresher live state!).
  4. On `PlayerLeft` or peer timeout/reconnect, `peer.anim_live` and `pending_peer_states` are cleared cleanly (`peer_left_pkt` blocks ghost resurrection).

---

## 5. Bot, Replay (`LCRBOT`) & `inspect --json` Compatibility

1. **`coop-client bridge qa-peer --scenario anim-matrix` (Implemented in Option B):**
   - Drives real `SenderAnimTracker` alongside `LocalSnapshot` and writes `LocalAnimSlot` via `ipc.write_local_anim(...)` on every 30 Hz tick.
   - Exercises true Option B capabilities impossible in Beta.1:
     - Concurrent `StanceModifier::Clipset` (dedicated `stance_hash`) **simultaneously** with `FullBodyAction::MeleeSwing` (dedicated `full_hash`) and `FullBodyAction::Scenario` (dedicated `full_hash`) — zero hash multiplexing eviction!
     - Simultaneous 3-layer combat (`BaseLocomotion::Move` + `StanceModifier::Crouch` + `UpperBodyAction::Reload` with dedicated `upper_hash`).
     - Brief `150 ms` mid-run jump re-entries + `320 ms` redundant edge trail survival under WAN packet loss.
     - Back-to-back melee re-entry with distinct monotonic `instance_id`s.
     - Abrupt scenario `Cancel` into `Aim`, pause/resume frozen `elapsed_ms`, and vehicle `DriveBy` + clean exit.
2. **`coop-client inspect --once --json` Additive Option B Telemetry:**
   - Top-level `"local_anim"` object (or `null`): `{"valid", "epoch", "seq", "time_ms", "flags", "active": [...], "edges": [...]}`.
   - Per-remote `"anim"` object inside `remotes[]` (or `null`): `{"valid", "epoch", "seq", "age_ms", "transit_ms", "time_ms", "flags", "active": [...], "edges": [...]}`.
   - All existing `v25` JSON keys remain unchanged (strictly additive).
3. **`LCRBOT` Recording Compatibility (`crates/coop-launcher/src/bot.rs` — Deferred to Launcher Owner):**
   - Existing `LCRBOT01..05` recordings remain 100% readable as Fallback A inputs (`PlayerState::anim = AnimWireSnapshot::default()` -> `0` extra wire bytes).
   - Future optional `LCRBOT06` extension can append `[anim_len: u8][encode_anim_snapshot bytes (0..=94 B)]` directly after each `LCRBOT05` frame without touching any user recording files on disk.

---

## 6. QA & Script Migration Checklist

### Updated Directly in This Option B Track
- `crates/coop-proto/src/{lib.rs,anim.rs,interp.rs}` + `crates/coop-proto/tests/anim_sync.rs`
- `crates/coop-ipc/src/lib.rs`
- `crates/coop-server/src/server.rs`
- `crates/coop-client/src/{client.rs,inspect.rs,bridge.rs,bridge/qa.rs}` + `crates/coop-client/tests/{anim_network.rs,session_link.rs,qa_peer.rs}`
- `qa/anim_coverage_qa.py`, `qa/test_anim_coverage_qa.py`, `qa/test_run_free_roam_bot.py`, `qa/test_free_roam_integration.py`

### Out-of-Scope Files Requiring Sync Before Next Packaging / Launcher / Wine Run
*(Not modified here per strict ownership boundaries; update these exact locations when syncing DLL, Launcher, and packaging scripts):*

| File & Line(s) | Current (`v25` / `v26`) | Required Option B Update (`v26` / `v27`) |
|---|---|---|
| `package-all.sh:172` | `"magic":"LARPC25"`, `"version":25`, `"struct_size":74816` | `"magic":"LARPC26"`, `"version":26`, `"struct_size":75584` (and optional `"local_anim":`) |
| `test-wine.sh:75,77,117` | `magic == "LARPC25"`, `version == 25`, `struct_size == 74816` | `magic == "LARPC26"`, `version == 26`, `struct_size == 75584` |
| `crates/coop-launcher/src/bot.rs:4279-4313` | `PlayerState { ..., tasks: ... }` (explicit literal without `anim`) | Add `anim: coop_proto::anim::AnimWireSnapshot::default()` (or `..Default::default()`) |
| `crates/coop-launcher/src/ipc_watch.rs:552-554` | `assert_eq!(hdr.magic, *b"LARPC25\0"); assert_eq!(hdr.struct_size, 74_816);` | `LARPC26\0`, `version == 26`, `75_584` (or `coop_ipc::MAGIC` / `coop_ipc::FILE_SIZE`) |
| `crates/larp-coop-dll/tests/load_dll.rs:56` | comment `"74816 B"` (already uses `coop_ipc::FILE_SIZE`!) | Update comment/magic assertion if hardcoded to `LARPC25` |
