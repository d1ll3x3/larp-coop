# Beta.2 Animation Synchronization Contract & Architecture Proposal (Network, IPC & QA)

**Status:** Approved for Option B (`Wire v27` / `IPC v26` `LARPC26`, `75_584` B) — see exact frozen ABI & DLL integration spec in **`qa/ANIM_ABI.md`**  
**Active Option B Baseline (Approved Following `qa/ANIM_ENGINE.md` §4 Reconciliation):**
- Wire protocol: `coop_proto::VERSION = 27` (inline optional `AnimWireSnapshot` on `PlayerState` + `ReliableMsg::AnimSnapshot`, `kind = 57`)
- Shared-memory IPC: `coop_ipc::VERSION = 26` (`MAGIC = "LARPC26\0"`, `FILE_SIZE = 75_584` B; all `v25` offsets `0..74_816` preserved)
- Feature flags: `coop_ipc::feature::DEFAULT` unchanged
- Companion documents: `qa/ANIM_ENGINE.md` (engine research & build `1.0.2.1` evidence) and **`qa/ANIM_ABI.md`** (exact `#[repr(C)]` layouts, DLL API, Wire `v27` framing, and QA/script migration table)

> **Strict Guardrails (Non-Negotiable):**
> 1. **No retired dead ends reopened:** Raw skeleton/bone overrides (`crSkeleton`, `crFrame`, GPU skin-matrix sandwich, `PedPoseState` bone overrides), motion-tree clip scraping + `TASK_PLAY_ANIM` replay, compiled-out engine network task-clone stubs, and local-player-root input puppeting remain permanently retired (`DECISIONS.md`).
> 2. **No arbitrary peer task execution:** Remote peers never command raw native task type IDs, arbitrary clip names/dictionaries, or private memory writes on a receiver. All replicated actions belong to a closed, validated semantic vocabulary.
> 3. **No fabricated clip metadata:** Never synthesize clip names, clip hashes, or normalized playback phases (`0.0..=1.0`) when the engine does not report them. Unobserved metadata stays explicitly absent (`None`).
> 4. **Beta.1 fallback always preserved:** Existing Beta.1 `pflag` / `mflag` / `scenario_hash` / `TaskSig` flows and `PedAnimArbiter` remain intact as the fail-safe fallback.
> 5. **ABI / wire freeze until user approval:** This document publishes the concrete contract, byte/cost analysis, and pure-logic API first. Zero wire `v26` or IPC `v25` breaking changes are made before coordinating with the user and reconciling `qa/ANIM_ENGINE.md`.

---

## 1. Evidence-Backed Audit of Current Animation & `TaskSig` Losses (`2.0.0-beta.1`)

Direct inspection of `crates/coop-proto/src/{lib.rs,interp.rs}`, `crates/coop-ipc/src/lib.rs`, `crates/coop-server/src/server.rs`, `crates/coop-client/src/{client.rs,inspect.rs}`, and read-only audit of `crates/larp-coop-dll/src/{task_tree.rs,task_mirror.rs,ped_anim.rs,win/game.rs}` confirms six concrete loss vectors in the current pipeline:

### 1.1 Unreliable-Only Brief Activation Loss & `Track::sample` Skipping Blindspot
- Every animation state signal (`flags`, `move_sub`, `scenario_hash`, `shots`, `weapon_hash`, `tasks: TaskSig`) rides exclusively on unreliable `UnreliableMsg::PlayerState` (`STATE_SEND_MS = 20 ms`, `crates/coop-client/src/client.rs:57,1769`).
- The local task probe samples every `TASK_PROBE_EVERY_MS = 50 ms` (`crates/larp-coop-dll/src/win/game.rs:113`), so tasks shorter than `50 ms` can be missed before reaching IPC.
- On the receiver, `Track::sample` (`crates/coop-proto/src/interp.rs:348`) selects discrete fields via nearest-neighbor midpoint switching:
  `let mut s = if t < 0.5 { a } else { b };`
  If a brief activation (`40–180 ms`, e.g., quick jump impulse, fast crouch tap, single melee swing onset, reload rising edge, or short vault) arrives in 1–3 unreliable packets and either:
  1. those datagrams drop under packet loss, or
  2. playback time advances past the intermediate sample due to jitter, clock skew pull-down, `distance > SNAP_M`, or `is_boundary` switching,
  the discrete transition is **silently skipped** and never reaches `RemotePlayerSlot`.

### 1.2 Stale Transient Action Latching Across Packet Outages (`COAST_MS..STALE_MS`)
- When `PlayerState` stalls past `COAST_MS = 250 ms`, `Track::sample` (`crates/coop-proto/src/interp.rs:306-333`) clears on-foot `vel` and `move_speed` to `0`, **but preserves `s.flags`, `s.move_sub`, `s.scenario_hash`, and `s.tasks` verbatim from `newest` until `STALE_MS = 4_500 ms`**.
- Consequence: if the last datagram before a `500–3_000 ms` packet blackout carried a brief transient bit (`pflag::JUMPING`, `pflag::MELEE`, `mflag::VAULTING`, or `TASK_RELOAD = 0x154`), the receiver holds that action active for up to `4.5 s` instead of expiring it cleanly on a bounded action coast window.

### 1.3 Single-Field Hash Multiplexing Collision (`scenario_hash`)
- A single `u32` wire/IPC field (`PlayerState::scenario_hash`, `crates/coop-proto/src/lib.rs:206,273,1403-1413`) is shared by three distinct meanings:
  1. `pflag::SCENARIO` -> scenario type hash,
  2. `pflag::MELEE` -> melee action-result hash,
  3. `mflag::CLIPSET` -> active movement clipset hash (**only when `flags & HASH_CARRIERS == 0`**, `crates/larp-coop-dll/src/win/game.rs:3840-3843`).
- Consequence: any concurrent combination — such as crouching/stealth/injured movement clipset + melee swing, or movement clipset + scenario — **evicts the movement clipset hash** from the wire. `ClipsetSync::step` (`crates/larp-coop-dll/src/ped_anim.rs:295-304`) loses custom clipsets across melee/scenario transitions, and there is no channel to carry independent parameters for concurrent upper-body and lower-body actions.

### 1.4 `TaskSig` Structural Losses: Layer Collapse, Truncation, No Re-Entry Identity, No Relative Timing
- `task_mirror::signature` (`crates/larp-coop-dll/src/task_mirror.rs:272-274`) flattens all four ped task trees (`+0x650`, `+0x658`, `+0x660`, `+0x668`) into one deduplicated slice capped at `MAX_TASK_SIG = 12` `u16` task type IDs (`coop_proto::TaskSig`).
- **Four structural losses result:**
  1. **Tree/layer identity lost:** Primary full-body tasks, secondary/upper-body concurrent tasks, script/event tasks, and motion tasks are indistinguishable once flattened.
  2. **Silent truncation:** Root holders (`0x010`, `0x012`/`0x013`, `0x00e`) + primary branch (4–6 nodes) + secondary branch + motion branch (3–5 nodes) can exceed 12 unique IDs, silently dropping later trees (especially motion or upper-body tasks).
  3. **No episode/instance identity (re-entry vs. flicker ambiguity):** Flat bitmasks and flat `TaskSig` sets cannot separate a **rapid back-to-back re-entry** (`Swing #1` -> `Swing #2` across a dropped 40 ms gap looks like one unbroken hold -> missed second swing) from a **mid-action packet drop/flicker** (`0x154` drops for one sample then returns -> `ReloadMirror` sees a false rising edge -> duplicate reload trigger).
  4. **No relative onset timing (`elapsed_ms`):** At `120–250 ms` RTT plus adaptive jitter buffering (`~150–330 ms` total one-way lag), or on late-join/reconnect snapshots, the receiver cannot tell whether an action started `30 ms` ago (trigger onset), `1_700 ms` ago (nearly complete; do not start fresh), or `12_000 ms` ago (sustained scenario; adopt steady hold directly).

### 1.5 Snapshot, Ordering, Reconnect & Pause Losses (`coop-server` / `coop-client`)
- **Unreliable initial `PlayerState` dropped behind delayed reliable `PlayerJoined`:** `Server::send_initial_snapshot` (`crates/coop-server/src/server.rs:1644-1650`) sends existing peers' cached `latest_state` once as an unreliable datagram immediately after flushing `Welcome`/`PlayerJoined`. If `PlayerJoined` is delayed behind a lost earlier reliable packet (e.g., `AdminWorld` or `PlayerJoined` itself retransmitted 150 ms later), `Client::handle_unreliable` (`crates/coop-client/src/client.rs:1085`) sees `peers.get_mut(&st.player_id) == None` and **permanently drops the initial state**.
- **Unreliable initial `PlayerState` overtaking `Welcome` under WAN jitter:** Because `send_initial_snapshot` flushes `Welcome` and unreliable `PlayerState` back-to-back, UDP jitter on a WAN link can deliver `PlayerState` a few milliseconds *before* `Welcome`. While `!self.connected`, `Client::handle_datagram` rightly discards all non-`Welcome` packets as a replay/session-isolation invariant (`crates/coop-client/src/client.rs:1040`). Without a post-`Welcome` ACK replay, a newcomer joining while a peer is paused or momentarily silent loses that initial state completely. *(Resolved in Stage 1 via one-shot sanitized `replay_sanitized_peer_states_to` on the `welcome_acked: false -> true` transition in `crates/coop-server/src/server.rs`, keeping the `!self.connected` security guard 100% intact.)*
- **Unaged server `latest_state` replay on reconnect:** `Peer::latest_state` (`crates/coop-server/src/server.rs:494,1611`) is replayed verbatim even if the sender has been silent/paused for seconds, potentially re-delivering expired transient bits (`JUMPING`, `MELEE`, `tasks`) to a reconnecting client. *(Resolved in Stage 1 via `sanitize_cached_player_state_for_snapshot`, stripping unpaused transients past `550 ms` while preserving sustained posture and paused snapshots.)*
- **Missing per-peer `PlayerState` packet-number ordering guard in `coop-client`:** Unlike `VehicleState` (`min_state_pkt`) and `Pop*Batch` (`accept_pkt`), `Client::handle_unreliable` passes `PlayerState` straight into `Track::push` without verifying server packet-number monotonicity (`seq_gt`) per peer session. *(Resolved in Stage 1 via `RemotePeer::last_state_pkt`.)*
- **Incomplete `PAUSED` frozen-timestamp update in `Track::push`:** When `state.time_ms == last.time_ms && state.has(pflag::PAUSED)` (`crates/coop-proto/src/interp.rs:259-265`), only `flags`, `vel`, and `move_speed` are refreshed; `move_sub`, `scenario_hash`, `weapon_hash`, `shots`, and `tasks` stay frozen at the pre-pause sample. *(Resolved in Stage 1 in `crates/coop-proto/src/interp.rs`.)*

### 1.6 Offline / Bot QA Telemetry Blindspot
- `coop-client inspect --json` (`crates/coop-client/src/inspect.rs:71-100,183-205`) currently omits `move_sub`, `tasks`, and `age_ms` from `remotes[]` and omits `flags`, `move_sub`, `scenario_hash`, and `tasks` from `local`. Automated bot QA therefore cannot measure end-to-end `TaskSig` or `mflag` delivery through `inspect --json` without opening the game.

---

## 2. Beta.2 Architecture: General Concurrent Layers & Action Lifecycle (`coop_proto::anim`)

The Beta.2 animation model replaces ad-hoc flag-only triggering with a **pure, deterministic, engine-agnostic concurrent layer & action lifecycle engine** in `crates/coop-proto/src/anim.rs` (zero FFI, zero unsafe, zero wire-break under Option A, ready for compact transport under Option B).

### 2.1 Four Orthogonal Concurrent Layers (`AnimLayer`)

| Layer (`u8`) | Role | Representative Native Actions / States | Concurrency Rule |
|---|---|---|---|
| `0` — `BaseLocomotion` | Continuous full/lower-body movement domain | `Idle`, `Move` (walk/jog/sprint), `Swim` (surface/underwater/dive), `VehicleSeat`, `OnDeck`, `Ragdoll`, `Downed` | Always present; continuously driven by interpolated kinematics (`Track`). |
| `1` — `StanceModifier` | Posture & locomotion clipset overlay | `Crouch`, `Clipset(hash)` (stealth/crouch/injured/custom verified movement clipset), `Cover` (only when engine-verified) | Concurrent with `BaseLocomotion`, `UpperBodyAction`, and ground `FullBodyAction`; carries its own dedicated `param_hash` so melee/scenario never evicts clipsets. |
| `2` — `UpperBodyAction` | Secondary / upper-body concurrent actions | `Aim`, `FireBurst`, `Reload`, `UpperGesture` (future verified upper-body actions only) | Runs concurrently with `BaseLocomotion` and `StanceModifier` (e.g., crouch-walk + aim + reload, or vehicle seat + drive-by aim/fire). |
| `3` — `FullBodyAction` | Exclusive choreographed / overriding full-body actions | `Jump`, `Vault`, `Climb`, `Ladder`, `MeleeSwing`, `Scenario`, `VehicleEnter`, `VehicleExit`, `HitReaction`, `Reviving` | Preempts `BaseLocomotion` tasks per explicit dominance table; carries its own `param_hash` (scenario hash or melee action-result hash). |

### 2.2 Closed Semantic Action Vocabulary (`ActionKind`) & Safety Invariants
- **Closed enum (`#[repr(u8)]`):** Only explicitly defined, engine-verified semantic action kinds exist (`None`, `Move`, `Swim`, `VehicleSeat`, `OnDeck`, `Crouch`, `Clipset`, `Cover`, `Aim`, `FireBurst`, `Reload`, `UpperGesture`, `Jump`, `Vault`, `Climb`, `Ladder`, `MeleeSwing`, `Scenario`, `VehicleEnter`, `VehicleExit`, `HitReaction`, `Ragdoll`, `Downed`, `Reviving`).
- **Zero arbitrary peer task execution:** Neither wire packets nor IPC slots ever ask a receiver to execute an arbitrary peer-supplied native task ID or clip string. `TaskSig` remains strictly observational/diagnostic (plus verified read-only predicates already proven on build `1.0.2.1` such as `TASK_RELOAD = 0x154` and hands-off activity retention).
- **Zero fabricated clip metadata:** `ActionRecord` carries only verified semantic parameters (`param_hash: u32`, scoped strictly to `ActionKind`: scenario hash, melee action-result hash, movement clipset hash, or weapon hash; `0` when unused) and never fabricates clip dictionary names, clip hashes, or normalized clip phase (`0.0..=1.0`).
- **Strict validation (`is_well_formed()`):** Every `ActionRecord` and `AnimLayerSnapshot` validates that `kind` belongs to `layer`, `instance_id != 0` when active, `elapsed_ms <= MAX_ACTION_ELAPSED_MS (60_000)`, unknown flag bits are rejected, and duplicate layers in the active array are refused.

### 2.3 Action Lifecycle Semantics (Relative Time, Re-Entry, Expiry, Pause, Interruption)

Each active slot or recent transition edge is an `ActionRecord`:
- `layer: AnimLayer`
- `kind: ActionKind`
- `instance_id: u16` — wrap-safe non-zero monotonic counter per sender run (`1..=65535`, skipping `0`).
- `phase: ActionPhase` — `Active` (`1`), `Ending` (`2`, graceful exit such as normal scenario exit), `Cancelled` (`3`, abrupt interruption such as ragdoll/preemption/aborted approach).
- `elapsed_ms: u16` — **relative elapsed time since local onset** (`0..=60_000` ms, saturating), frozen while `PAUSED`. Never depends on cross-machine wall clocks.
- `param_hash: u32` — semantic parameter scoped strictly to `kind` (`0` when unused).
- `flags: u8` — `anim_flag::PAUSED_FROZEN | INTERRUPTIBLE | BETA1_DERIVED | FROM_SNAPSHOT`.

#### Core Lifecycle Guarantees
1. **Re-Entry Without Duplicates (`instance_id` disambiguation):**
   - Every genuine new onset bumps `instance_id` (`u16::MAX -> 1`).
   - Receiver remembers the highest seen `instance_id` per `(sender_epoch, layer)` using wrap-safe `seq16_gt` (`diff < 0x8000`) plus a small terminal-id set for recently closed instances.
   - Retransmissions, redundant packets, and mid-action single-packet drops that resume the **same** `instance_id` emit **zero duplicate `Start` commands**.
   - Rapid back-to-back activations (`MeleeSwing #10` -> `MeleeSwing #11`, `Jump #4` -> `Jump #5`, `Reload #2` -> `Reload #3`) carry distinct `instance_id`s and trigger cleanly even if the inter-action idle packet was lost!
2. **Brief Activation Survival Across Packet Loss (`20 / 120 / 250 ms` RTT):**
   - `SenderAnimTracker` retains up to `MAX_RECENT_EDGES = 4` recently started, ended, or cancelled transitions in a redundant window (`EDGE_REDUNDANCY_MS = 320 ms`, ~16 frames at 50 Hz).
   - Even if a `60 ms` jump or `80 ms` crouch tap or `100 ms` cancel occurs during a 3–5 packet UDP loss burst, subsequent packets inside `320 ms` still carry its exact `(layer, kind, instance_id, phase, elapsed_ms)`.
   - Receiver computes `effective_age_ms = elapsed_ms + est_one_way_ms`:
     - If `phase == Active` and `effective_age_ms <= kind.max_start_age_ms()`, emits `Start` once.
     - If `phase == Active` on a **sustained** action (`Crouch`, `Clipset`, `Aim`, `Scenario`, `Swim`, `Ladder`, `VehicleSeat`, `Downed`, `Ragdoll`) and `effective_age_ms > kind.onset_window_ms()` (e.g., late join or reconnect snapshot), emits `AdoptHold` directly (steady state without stale onset animation).
     - If a **finite impulse** (`Jump`, `MeleeSwing`, `Vault`, `FireBurst`, `HitReaction`) is already past `max_start_age_ms()` on arrival (e.g., 2-second reconnect snapshot), it is **suppressed** and recorded as seen so it never replays retroactively.
3. **Bounded Coast Expiry (Eliminating 4.5 s Stale Latches):**
   - Every `ActionKind` declares explicit `TimingPolicy { sustained, max_start_age_ms, coast_expiry_ms, max_active_ms }`:
     - Finite impulses (`Jump`: `coast_expiry = 350 ms`, `MeleeSwing`: `450 ms`, `Vault`: `500 ms`, `FireBurst`: `300 ms`, `Reload`: `600 ms`, `HitReaction`: `400 ms`) expire cleanly during packet blackouts without waiting `4_500 ms`!
     - Sustained states (`Crouch`, `Clipset`, `Aim`, `Scenario`, `Swim`, `Ladder`, `VehicleSeat`, `Downed`, `Ragdoll`) hold cleanly while refreshed or `PAUSED`, and expire cleanly if the remote peer times out (`STALE_MS`) or disconnects.
4. **Pause / Resume Cleanliness:**
   - While `paused == true`, both `SenderAnimTracker` and `ReceiverAnimReconciler` freeze action `elapsed_ms` and coast-expiry timers and mark `PAUSED_FROZEN`.
   - Unpausing after `200 ms` or `10_000 ms` resumes live sustained layers seamlessly with zero duplicate triggers and zero premature expiry.
5. **Explicit Interruption & Layer Dominance Matrix (`resolve_layer_conflicts`):**
   - `Downed` / `Ragdoll` on `BaseLocomotion` or `FullBodyAction` suppresses `UpperBodyAction` and active ground `FullBodyAction` (`Cancel` emitted once).
   - `VehicleSeat` suppresses ground-only `FullBodyAction` (`Jump`, `Vault`, `Climb`, `Ladder`, `MeleeSwing`, `Scenario`) and ground `StanceModifier::Clipset`, while **allowing** concurrent `UpperBodyAction` (`Aim`, `FireBurst`, `Reload`) for drive-by combat!
   - `Swim` / `Ladder` suppresses `StanceModifier::Clipset`, `MeleeSwing`, and `Scenario`.
   - `FullBodyAction::MeleeSwing` or `FullBodyAction::Scenario` suppresses `UpperBodyAction::Aim` / `Reload` while preserving `StanceModifier::Crouch` / `Clipset`.
   - `FullBodyAction::Jump` coexists with `BaseLocomotion::Move` (preserving running jump momentum) and suppresses `Crouch` transitions while airborne.
   - `UpperBodyAction::Reload` coexists with `BaseLocomotion::Move` and `StanceModifier::Crouch` / `Clipset` (enabling walk-and-reload / crouch-and-reload without wiping locomotion!).

---

## 3. Concrete DLL API Proposal

The pure logic lives in `crates/coop-proto/src/anim.rs` (zero unsafe, zero OS/engine calls) so both `coop-client` and `larp-coop-dll` share one single source of truth.

### 3.1 Proposed Pure Rust API Surface (Available Today — Zero ABI/Wire Change)

```rust
// --- Local capture side (DLL or QA bot -> Tracker) ---
pub struct LocalAnimObservation {
    pub base_kind: ActionKind,          // Move / Swim / VehicleSeat / OnDeck / Ragdoll / Downed / None
    pub stance_kind: ActionKind,        // Crouch / Clipset / Cover / None
    pub stance_hash: u32,               // Dedicated movement clipset hash (never clobbered by melee/scenario)
    pub upper_kind: ActionKind,         // Aim / FireBurst / Reload / UpperGesture / None
    pub upper_hash: u32,                // Weapon hash or verified upper-body action hash (0 if none)
    pub full_kind: ActionKind,          // Jump / Vault / Climb / Ladder / MeleeSwing / Scenario / ... / None
    pub full_hash: u32,                 // Scenario hash or melee action-result hash (0 if none)
    pub paused: bool,
    pub task_sig: TaskSig,              // Read-only observational evidence (never executed arbitrarily)
}

impl SenderAnimTracker {
    pub fn new(epoch: u32) -> Self;
    pub fn reset(&mut self, new_epoch: u32);
    /// Advances relative timers (frozen when paused), bumps monotonic instance_id on
    /// new onset/re-entry, records bounded Ending/Cancelled edges, and returns a compact snapshot.
    pub fn step(&mut self, now_ms: u64, obs: &LocalAnimObservation) -> AnimLayerSnapshot;
    /// Beta.1 compatibility adapter: derives LocalAnimObservation strictly from existing
    /// PlayerState (pflag, mflag, scenario_hash, weapon_hash, shots, tasks) without inventing signals.
    pub fn step_from_beta1(&mut self, now_ms: u64, st: &PlayerState, prev_shots: Option<u8>) -> AnimLayerSnapshot;
}

// --- Remote playback side (Network / IPC -> Reconciler -> DLL controllers) ---
pub enum LayerCommand {
    Idle,
    Start(ActionRecord),                // Fresh onset (trigger native task / transition once)
    AdoptHold(ActionRecord),            // Late-join/reconnect steady-state hold (skip stale onset impulse)
    Keep(ActionRecord),                 // Continue active layer (optionally update continuous params)
    End(ActionRecord),                  // Graceful exit (e.g., SetPedShouldPlayNormalScenarioExit)
    Cancel(ActionRecord),               // Abrupt interruption or expiry (clear/release layer cleanly)
}

pub struct LayerDirectives {
    pub base: LayerCommand,
    pub stance: LayerCommand,
    pub upper: LayerCommand,
    pub full: LayerCommand,
    pub paused: bool,
    pub beta1_fallback_active: bool,
}

impl ReceiverAnimReconciler {
    pub fn new() -> Self;
    pub fn reset(&mut self);
    /// Ingests one snapshot (live or initial reconnect snapshot) with server ordering and estimated
    /// one-way transit+buffer age. Deduplicates by (epoch, layer, instance_id) and applies edges.
    pub fn ingest(&mut self, pkt_num: Option<u32>, recv_ms: u64, est_one_way_ms: u16, snap: &AnimLayerSnapshot) -> IngestOutcome;
    /// Evaluates conflict/dominance rules, pause freeze, and bounded coast expiry for this frame.
    pub fn step(&mut self, now_ms: u64) -> LayerDirectives;
}
```

### 3.2 How the DLL Consumes `LayerDirectives` (Single Owner Per Layer)
- **`directives.base`** -> drives `FootWalker` / `SwimWalker` / `VehicleBoarding` / `Ragdoll` / `Downed`.
- **`directives.stance`** -> drives `CrouchController` + `ClipsetSync` (receives dedicated `clipset_hash`, never blanked by melee or scenarios).
- **`directives.upper`** -> drives `Aim` / `GunfirePacer` / `ReloadMirror` (runs concurrently with `BaseLocomotion` and `StanceModifier` when dominance table allows).
- **`directives.full`** -> drives `JumpController` / `StanceController` (parkour/ladder) / `MeleeSwing` / `ScenarioPlayback` (normal exit on `LayerCommand::End`, abrupt cancel on `LayerCommand::Cancel`).
- **Kill-switch / Beta.1 Fallback:** When `LARP_COOP_ANIM_V2=0` or when a remote peer only emits Beta.1 `PlayerState` (`beta1_fallback_active = true`), the DLL routes identically through Beta.1 `PedAnimArbiter` with zero behavioral regression.

### 3.3 Proposed Compact Binary Encoding & Future IPC Layout (Only Under Coordinated Option B)
Pure codec helpers (`encode_anim_snapshot` / `decode_anim_snapshot`) are implemented and tested in `crates/coop-proto/src/anim.rs` today **without activating them on wire `v26` or IPC `v25`**:
- Compact `AnimLayerSnapshot` wire size:
  - Header: `4` B (`flags: u8`, `active_count: u8 (0..=4)`, `edge_count: u8 (0..=4)`, `reserved: u8`)
  - Per active layer entry (`0..=4`): `11` B (`layer_phase: u8`, `kind: u8`, `instance_id: u16`, `elapsed_ms: u16`, `flags: u8`, optional `param_hash: u32` when `flags & HAS_PARAM != 0` -> `7` B without param, `11` B with param)
  - Per redundant recent edge/cancel entry (`0..=4`): `7` B without param, `11` B with optional `param_hash` (`layer_phase: u8`, `kind: u8`, `instance_id: u16`, `elapsed_ms: u16`, `flags: u8`, optional `param_hash: u32`)
  - **Typical steady walking/idle cost:** `4 + 7 = 11` B (or `0` B omitted when completely idle/unchanged!).
  - **Typical concurrent combat (Move + Crouch/Clipset + Aim/Reload + 2 recent edges):** `4 + 7 + 11 + 11 + 14 = 47` B.
  - **Hard worst-case cap (4 active layers + 4 recent edges, all with params):** `4 + 44 + 44 = 92` B.
  - **Combined sealed `PlayerState` worst case:** `147 B (current max) + 92 B = 239 B` (**21.7% of `MAX_DATAGRAM = 1100` B**, zero fragmentation risk!).
- If IPC `v26` (`LARPC26\0`) is later approved:
  - `LocalAnimSlot`: `128` B (`#[repr(C, align(8))]`, seqlock `Region<LocalAnimSlot>` = `192` B)
  - `RemoteAnimTable`: `512` B (`[RemoteAnimSlot; MAX_REMOTES]`, `4 × 128` B, seqlock `Region<RemoteAnimTable>` = `576` B)
  - Net IPC growth: **`+768` B** (`74_816` B -> `75_584` B, or `-1_280` B net reduction if retiring the unused `2_048` B `pose_local`/`pose_remote` regions at the same ABI bump).

### 3.4 Engine-Research Reconciliation (`qa/ANIM_ENGINE.md` — Resolved & Aligned)
Cross-checking `qa/ANIM_ENGINE.md` (§1–§4) confirms **100% structural alignment** with zero extra wire fields needed beyond §3.3:
1. **Verified concurrent upper-body / secondary-tree actions (build `1.0.2.1`):**
   - Controllable concurrently with lower-body movement & crouch today: `Aim` (`0x152`), `FireBurst`, `Reload` (`0x154`, unblocked natively via verified `GetWeaponObjectGuid` / `GetPedInventoryWeaponGuid`), and vehicle `DriveBy`.
   - Observable read-only in secondary tree `t658` (playback **Unverified / Blocked** pending prop/context safety): `ItemInteraction` (`0x162`/`0x163`). Remains diagnostic-only; not executed on peers.
   - Orthogonal stance modifier concurrent with all above: `Crouch` + `Clipset` (override + 8-slot stack) + `ActionMode`.
2. **Verified read-only graph / controller signals (zero private writes):**
   - `CPedLoco` stance (`0..=4`), `CPedMotionData` movement clipset override/stack, 4-tree `CTask` read-only type ID / FSM state (`+0xd0`) and elapsed seconds (`+0xd4`/`+0xd8` — strictly relative durations, **not** normalized `[0..1]` clip phases).
   - Generic MoVE network float/phase replication and remote script-owned `CAnimScene` joins are confirmed unavailable/retired; hands-off protection preserves organic dual-side `Scenario -> AnimScene` transitions only under bounded expiry.
3. **Parameter hashes needed concurrently:**
   - **Confirmed:** Three dedicated `u32` parameter hashes (`stance_hash` = clipset, `upper_hash` = weapon/upper-body context, `full_hash` = scenario hash OR live melee action-result hash validated via `LookupActionResult`) cover **100%** of verified build `1.0.2.1` controllers without multiplexing collisions.
4. **Ownership placement & ABI decision:**
   - **Stage 1 (Option A — Active Now, Zero ABI/Wire Change):** `larp-coop-dll` runs `coop_proto::anim` (`ReceiverAnimReconciler` + native layered controllers + `LARP_COOP_ANIM_V2=0` fallback) locally over frozen Wire `v26` / IPC `v25` (`LARPC25`, `74_816` B), while `coop-server`/`coop-client` ship zero-ABI transport/snapshot/ordering/pause hardening.
   - **Stage 2 (Option B — Ready for User Approval When Desired):** Coordinated Wire `v27` + IPC `v26` (`LARPC26\0`) carrying compact `AnimLayerSnapshot` (`<= 92` B worst case, `<= 239` B sealed `PlayerState`) eliminates the remaining single-hash multiplexing collision (`scenario_hash` vs `MELEE` vs `CLIPSET`), preserves `< 150 ms` brief activations across WAN packet loss via the `320 ms` redundant edge trail, and provides exact wire `instance_id` + `elapsed_ms` across `120–250 ms` WAN links. **Not activated yet — awaiting explicit user approval before bumping Wire `v26` or IPC `v25`.**

---

## 4. Compatibility, Cost & Architectural Trade-Off Matrix (Pre-Coordination Decision Gate)

| Dimension | **Option A — Zero ABI / Zero Wire Change (Active Now)** | **Option B — Compact Additive Wire `v27` + IPC `v26` (Proposed, Gated on Approval)** | **Option C — Per-Action Reliable Stream (Rejected)** |
|---|---|---|---|
| **Wire / IPC Compatibility** | **100% compatible** with frozen `v26` / `LARPC25` (`74_816` B) and `LCRBOT05` recordings. Zero version bump. | Coordinated bump to Wire `v27` + IPC `v26` (`LARPC26\0`); strict `BadVersion` / `InvalidData` mismatch rejection. | Requires Wire `v27` + IPC `v26`. |
| **Wire Bandwidth Overhead** | **`0` B/pkt** (`0` kbps added). | **`0–47` B/pkt typical** (`<= 92` B worst case -> `~15–30` kbps at 50 Hz; sealed packet `<= 239` B / `1100` B MTU) + 1 reliable `AnimSnapshot` (`<= 96` B) on join/reconnect only. | High reliable packet churn + ACK overhead during combat bursts. |
| **Concurrent Layers & Distinct Hashes** | Synthesized locally from existing `pflag`/`mflag`/`scenario_hash`/`TaskSig`; **cannot** transmit simultaneous `clipset_hash` + `melee_hash`/`scenario_hash` on one tick. | **Full 4-layer concurrent support** with dedicated `param_hash` per layer; zero multiplexing collisions. | Full concurrency, but poor latency under loss. |
| **Brief Activation Survival (20/120/250 ms + Loss)** | Hardened on receiver/server (ordering, pause refresh, bounded coast expiry, pending snapshot buffer), but a `< 60 ms` pulse lost in transit on unreliable UDP still drops. | **Near-100% survival** via `320 ms` redundant edge/cancel trail piggybacked on 50 Hz unreliable `PlayerState` (zero HOL blocking) + reliable reconnect snapshot. | Survives loss, but suffers **150–600 ms Head-of-Line blocking** under 5–15% loss at 250 ms RTT, delivering stale impulses late. |
| **Re-Entry & Duplicate Prevention** | Heuristic edge tracking on receiver (cannot disambiguate back-to-back swings across a dropped gap). | **Exact** monotonic `instance_id` per `(epoch, layer)` + relative `elapsed_ms`: **0 duplicates**, **0 missed re-entries**, clean late-join `AdoptHold`. | Exact dedup, but late retransmit bursts cause delayed bursts. |
| **Rollback / Fallback Cost** | Pure additive modules; instant rollback. | Clean Beta.1 fallback adapter + `LARP_COOP_ANIM_V2=0` switch; versioned reject prevents silent skew. | High complexity in reliable queue teardown. |

### Recommended Staged Path
1. **Stage 1 (Executed Now — Option A, Zero ABI/Wire Changes):**
   - Implement and unit-test the complete pure Beta.2 concurrent-layer, action-lifecycle, compact codec, and coverage-meter engine in `crates/coop-proto/src/anim.rs`.
   - Ship wire-compatible hardening in `coop-proto/src/interp.rs`, `coop-client`, and `coop-server` (paused state refresh, per-peer `PlayerState` packet-number ordering, pending initial-snapshot resilience before delayed `PlayerJoined`, server-side stale transient flag stripping on reconnect replay, and additive `inspect --json` animation/task telemetry).
   - Ship deterministic `20 / 120 / 250 ms` network simulation tests + reproducible offline bot QA coverage runner (`anim-matrix`).
2. **Stage 2 (Gated on `qa/ANIM_ENGINE.md` + Explicit User Coordination):**
   - Only after `qa/ANIM_ENGINE.md` confirms concrete engine controller signals requiring simultaneous hashes or wire `instance_id`/`elapsed_ms`/edge trails, coordinate the `v27` / `LARPC26` ABI/wire bump with the user and activate Option B end-to-end.

---

## 5. Explicit Kill Criteria

The Beta.2 animation sync work stops or falls back immediately to Beta.1 if **any** of the following triggers:
1. **Security / fidelity violation:** Any path executes an arbitrary peer-supplied task ID, touches private memory writes, or fabricates unverified clip names/phases.
2. **Duplicate or ghost triggers:** Deterministic network tests across `20 / 120 / 250 ms` RTT, jitter, `5–15%` loss, reordering, pauses, or reconnects observe **`> 0` duplicate `Start` or `Cancel` emissions** for the same `instance_id`.
3. **Stale action latching:** Any finite action (`Jump`, `MeleeSwing`, `Vault`, `Reload`, `FireBurst`) stays latched past its bounded coast expiry (`<= 600 ms`) during a `PlayerState` blackout.
4. **Brief/simultaneous regression:** Brief activations (`60–150 ms`) or concurrent multi-layer combinations (`Crouch + Move + Aim + Reload`, `Sprint + Jump`, `Vehicle + DriveBy`) fail to converge under `20 / 120 / 250 ms` WAN profiles when transported via Option B's redundant edge trail.
5. **MTU or baseline regression:** Any encoded `PlayerState` with compact animation state exceeds `300` B sealed (`<< 1100` B MTU), or any existing Beta.1 workspace test (`coop-proto`, `coop-ipc`, `coop-server`, `coop-client`) or Python QA check fails.

---

## 6. Reproducible Offline Bot QA & Coverage Measurement Contract

To measure real animation & `TaskSig` coverage **deterministically without launching the game or touching saves**:

1. **`coop-client inspect --json` additive fields (backward-compatible, zero ABI/wire change):**
   - `remotes[]` adds:
     - `"age_ms"`: integer ms since newest packet (`-1` when `u32::MAX`)
     - `"move_sub"`: integer `mflag` bitmask (`0..=63`)
     - `"tasks"`: array of active `u16` task type IDs from `TaskSigSlot` (e.g., `[16, 338, 340]`)
   - `local` adds:
     - `"flags"`: integer `pflag` bitmask
     - `"move_sub"`: integer `mflag` bitmask
     - `"scenario_hash"`: hex string `"0x..."`
     - `"tasks"`: array of active `u16` task type IDs
2. **Scripted QA peer scenario `anim-matrix` (`coop-client bridge qa-peer --scenario anim-matrix`):**
   - Exercises in one deterministic sequence over real loopback `coop-server` + `coop-client` + IPC:
     - Sprint + mid-run brief jump (`FullBodyAction::Jump` concurrent with `BaseLocomotion::Move`)
     - Crouch + crouch-walk + aim + gunfire + reload task `0x154` (`BaseLocomotion + StanceModifier + UpperBodyAction` simultaneously)
     - Back-to-back melee re-entry (`MeleeSwing #1` -> brief gap -> `MeleeSwing #2` with verified unarmed hash `0x13684847` + task `0x089`/`0x08b`)
     - Verified smoking scenario (`0x0072`) start, hold, and abrupt cancel into aim (zero fabricated clipset hashes)
     - Pause/resume hold (verifying zero phantom re-triggers and zero stale latches)
     - Shared vehicle ride + drive-by aim/fire + clean door exit
   - Never fabricates geometry-dependent ladder/underwater flags on dry flat ground and never invents clip names.
3. **Offline Bot Coverage Runner (`qa/anim_coverage_qa.py` + `qa/test_anim_coverage_qa.py`):**
   - Launches isolated `coop-server` + 2 `coop-client` instances + `bridge qa-peer --scenario anim-matrix` in a temporary directory with an ephemeral session secret (piped via `--secret-stdin`).
   - Polls `coop-client inspect --json` on both sender and receiver IPCs, feeds observed frames into the coverage evaluator, and outputs an honest JSON report covering per-layer activation coverage, simultaneous overlap coverage, brief-pulse observation, `TaskSig` end-to-end delivery, and zero-error IPC/queue health (`g2c_dropped == 0`, `c2g_dropped == 0`), explicitly distinguishing **network/IPC coverage** from unexecuted live-GPU visual checks.
