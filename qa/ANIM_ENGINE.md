# Beta.2 Engine Animation Architecture, Build 1.0.2.1 Evidence & Contract Alignment

**Scope:** Engine-side research and native Option B implementation specification for `crates/larp-coop-dll` (target runtime binary build `1.0.2.1`).  
**Companion contracts:** `qa/ANIM_CONTRACT.md` (semantic animation model) and `qa/ANIM_ABI.md` (`Wire v27` / `IPC v26` `LARPC26`, `75_584` B).  
**Status:** Option B implemented end-to-end in `crates/larp-coop-dll` (native 4-layer separate-hash capture, `SenderAnimTracker` -> `LocalAnimSlot`, `RemoteAnimTable` -> `ReceiverAnimReconciler` -> `PlaybackActuation`, bounded `NativeTaskGuard`, and exact Beta.1 fallback via `LARP_COOP_ANIM_V2=0` or `valid == 0`).  
**Verification discipline:** Every engine capability below is strictly classified by evidence tier:
- **Verified (Binary + Prior Live Telemetry):** Confirmed directly in build `1.0.2.1` handler/component disassembly AND corroborated by prior multi-session live logs (up through `2.0.0-beta.1`).
- **Verified (Binary Only — Pending Live Visual Check):** Confirmed in build `1.0.2.1` handlers/components; runtime visual playback on a live client has not yet been executed in this phase.
- **Unverified / Blocked (Do Not Ship Speculatively):** Not safely controllable on remote stand-ins without private writes or unverified script/prop context.
- **Retired Dead End:** Explicitly closed per `DECISIONS.md` — never reopened without a fundamentally new engine capability.

---

## 1. Engine-First Summary: Four Ped Task Trees & Read-Only `CTask` Observability

Build `1.0.2.1` drives every ped's body and motion through **four distinct task trees** rooted on the ped intelligence record returned by `Site::PedFromNumber` (`+0x4da_10f0`), plus two locomotion-modifier components (`CPedMotionData` at `+0x4dd_79f0` and `CPedLoco` at `+0x4d9_f7c0`):

| Engine Structure | Read-Only Access (Build `1.0.2.1`) | Role & Concurrency | Stand-In Control Path (Tier 1 Native) |
|---|---|---|---|
| **Primary Task Tree** (`holder + 0x650`) | `slots 0..=5` (priority search order `5,4,3,1,2,0`); fast presence bitmask at `holder + 0x120` | Exclusive full-body / primary actions. Player control root `0x010` runs in slot `5`; script tasks submitted with `secondary = 0` go to slot `3` (`CTask` script slot). | Single clear owner per tick: `TaskGoStraightToCoord`, `TaskAchieveHeading`, `TaskStandStill`, `TaskJump`, `TaskClimb`, `TaskClimbLadder`, `TaskMelee`, `SetPedMeleeAction`, `TaskShootWithWeapon`, `TaskGoToCoordWhileAimingAtCoord`, `MakePedReload` / `TaskReloadWeapon`, `TaskStartScenarioInPlaceHash`, `TaskEnterVehicle` / `TaskLeaveVehicle`, `TaskSetCrouchMovement`. |
| **Secondary / Upper-Body Task Tree** (`holder + 0x658`) | `slots 0..=1`; fast presence bitmask at `holder + 0x350` | Runs **simultaneously** with `t650` and `t660` (e.g., upper-body item interaction `0x162`/`0x163` while walking, ducking `0x083`, or running scripted anims `0x001`). Cleared independently via `ClearPedSecondaryTask` (`0x06df_28f8_e893_1309` @ `0x44b_d4d0`) without disrupting primary locomotion. | **Observable** read-only now across all slots. `PLAY_ENTITY_SCRIPTED_ANIM` (`0x44c_15b0`, flag bit 0) targets `t658`, but arbitrary clip playback is retired (no clip catalogs). Item interaction start (`0xaba1_6e88_ddc3_1078` @ `0x44c_40d0`) requires a verified interaction hash + prop/inventory context (**Unverified / Blocked** for stand-in playback; safe to observe and measure). |
| **Movement Task Tree** (`holder + 0x660`) | Active movement slot + child chain | Paired locomotion/movement drivers: `0x00e` (player default), `0x02e`/`0x0c7`/`0x0ff`/`0x0ee` (AI movement holders), `0x08a` (melee movement), `0x0a4` (scenario/anim movement), `0x0ba` (vehicle movement), `0x043` (swimming), `0x017` (water entry), `0x0c9` (on-foot move helper), `0x00f` (player-only passive movement helper). | Driven automatically by primary tasks and `SetPedDesiredMoveBlendRatio` / `SetPedMoveRateOverride` — never written directly. |
| **Motion Task Tree** (`holder + 0x668`) | Active motion slot + child chain | Internal engine locomotion blend synthesizer (`0x10b` root -> `0x10d` on-foot -> `0x110..0x121`, `0x12a`/`0x12b`/`0x14b` upper-body item motion, `0x1b5` jump-into-water, `0x0a3` scenario motion). | **Strictly read-only.** Never commanded directly; motion clip scraping is permanently retired (`DECISIONS.md`). |

### Verified Read-Only `CTask` Fields (Zero Private Writes)
Every `CTask` node in `t650`/`t658`/`t660`/`t668` exposes four verified read-only fields:
- `+0xd0` (`u32`):
  - bits `0..=10` (`raw & 0x7ff`): **task type ID** (`0x7ff` = invalid).
  - bits `18..=24` (`(raw >> 18) & 0x7f`): **task FSM state integer** (e.g., `CTaskMelee` `0x089` enters state `0` when queued without a resolved action, state `10` when engaging, and state `11` when running child `0x08b`; `CTaskItemInteraction` `0x162` uses state `2` for active loop).
- `+0xd4` (`f32`): **time in current FSM state** (`m_fTimeInState`, seconds).
- `+0xd8` (`f32`): **total running time** of this task instance (seconds).
- `+0xc0` (`u32`): task runtime flags (bits `1..=2` indicate quitting/aborting).

> **Important honesty boundary:** `+0xd4` and `+0xd8` are elapsed durations in seconds, **not** normalized `[0.0..1.0]` clip phases. The DLL never fabricates normalized clip phases from elapsed seconds.

---

## 2. Graph (MoVE Network), Anim Scenes, Phase & Blend Audit

| Subsystem | Observable (Read-Only)? | Controllable Natively (Tier 1)? | Build `1.0.2.1` Evidence & Constraints |
|---|---|---|---|
| **Locomotion Blend Ratio & Move Rate** | **Yes** (velocity + `CPedMotionData`) | **Yes** (`SET_PED_DESIRED_MOVE_BLEND_RATIO` `0x44c_3900`, reset `0x44b_d390`, `SET_PED_MOVE_RATE_OVERRIDE` `0x4bd_6370` clamped `<= 1.15x`) | Verified in binary and live logs. Drives smooth walk/jog/sprint/swim blending without snapping or private writes. |
| **Movement Clipsets (Override + Layered Stack)** | **Yes** (`CPedMotionData` `+0x218` override and `+0x58..+0x78` 8-slot clipset stack via `Site::GetPedMotionData` `0x4dd_79f0`) | **Yes** (`SET_PED_MOVEMENT_CLIPSET` `0x4bd_a2a0`, `RESET_PED_MOVEMENT_CLIPSET` `0x4bc_8360`, plus layered stack `0x4393_46cd_ff90_167a` @ `0x4bc_64b0` and `0x55f5_8b62_fe39_9a9b` @ `0x4bd_4530`) | Verified in binary. Movement clipset runs concurrently with `BaseLocomotion`, `Aim`, `Reload`, and `Melee` — it is a genuine orthogonal stance/modifier layer (`AnimLayer::StanceModifier`). |
| **Locomotion Stance (`stand/crouch/stealth/alert/prone`)** | **Yes** (`CPedLoco` `+0x14` current / `+0x18` target, values `0..=4`, via `Site::PedLocoFromNumber` `0x4d9_f7c0`, plus `IsPedDucking`) | **Yes** (`TASK_SET_CROUCH_MOVEMENT` `0x44c_8120` + `SET_PED_USING_ACTION_MODE` `0x4bd_a960`) | Verified in binary and live logs. Once committed, crouch stance persists orthogonally alongside walking, aiming, firing, and reloading until explicitly cleared or overridden by a full-body transition. |
| **Cover State** | **Yes** (`0x9f0e_5aaa_c37e_c2b4` @ `0x44c_0af0`, 4 cells -> bool) | **Blocked for arbitrary world cover** (requires local cover-point handle/geometry binding; stand-in AI cover acquisition is geometry-dependent) | Verified query in binary (`FUN_1444f3ef0` -> `FUN_14520f7a0`). Useful for read-only diagnostics/telemetry; cover entry commands remain out of scope until validated against world geometry. |
| **Generic MoVE Graph Signals & Normalized Clip Phase** | **No** (no generic public `GET_TASK_MOVE_NETWORK_SIGNAL_FLOAT` / `GET_TASK_MOVE_NETWORK_PHASE` replication surface; motion-tree clip scraping retired) | **No** (no generic `TASK_MOVE_NETWORK_BY_NAME` peer replication surface; `0xde` helper `0x44c_bf10` only tunes an already-running specialized task) | Confirmed in build `1.0.2.1` decomp. Generalizing via compact semantic layers + verified native controllers is strictly superior and matches proven co-op engine precedents. |
| **Anim Scenes (`0x0e9` / `0x0ea` / `0x1bf`)** | **Partially** (task presence, FSM state `+0xd0`, and elapsed seconds `+0xd4`/`+0xd8` are observable read-only in `t650`; internal `CAnimScene` pool entries are private script-owned handles) | **Indirectly via Hands-Off Protection Only.** `TASK_ENTER_ANIM_SCENE` (`0xf9bd_99bb_3dcd_64fd` @ `0x44c_4c90`) requires an active local script-owned `CAnimScene` handle (`*(scene + 0x43c) > 2`) and valid entity role binding; remote stand-ins cannot enter another player's script-staged solo scene (confirmed dead end in `DECISIONS.md`). | **What works natively:** when a scenario (`0x072`) organically hands over to an anim scene (`0x0e9`) on both sides, **hands-off protection** preserves the stand-in's already-started native scene without clearing it, bounded by dual-side consistency and finite exit/timeout rules. |
| **Secondary-Tree Item Interactions (`0x162` / `0x163` in `t658`)** | **Yes** (read-only in `t658` and via `0x0742_f412_1381_b7f0` @ `0x44c_08d0`, 3 cells -> bool) | **Unverified / Blocked** (`0xaba1_6e88_ddc3_1078` @ `0x44c_40d0` requires an interaction hash registered in the item-interaction table plus prop/inventory setup) | Verified in binary and observed 62x concurrently in live logs (alongside walking, duck `0x083`, and `0x001` scripted anims). Tracked explicitly in coverage diagnostics; playback deferred until prop/context safety is verified. |
| **Skeleton / Frame / Pose / Motion-Clip Scraping** | N/A | **Retired Dead End** | Permanently closed (`DECISIONS.md`): no `crSkeleton`/`crFrame`/skin-matrix hooks, no motion-tree clip scraping + `TASK_PLAY_ANIM`, no clip catalogs, no compiled-out network task-clone stubs. |

---

## 3. Empirical Audit of Demonstrated Losses (Live Logs Through `2.0.0-beta.1` Session 33)

Across 33 recorded sessions (and specifically Session 33 on `2.0.0-beta.1`, where the stand-in reached `57%` action task time — `52.8 / 93.4 s`), telemetry exposed **five concrete, root-caused losses** and **two diagnostic misattributions**:

### 3.1 Demonstrated Losses (Prioritized for First Native Cut)

1. **Reload (`task 0x154`) — `0%` (`0/4` runs, `9.0 s` sent in S33; `0/2` in S32; `0/1` in S27/S28)**
   - **Live log evidence:** `hands off (mirrors its player's reload (guid=false, clip0=false, MAKE_PED_RELOAD=false, reloading=false); 3 times)`.
   - **Decomp-verified root cause:** `GetCurrentPedWeaponGuid` (`0x4507_ab24_f1a1_bd0e` @ `0x4a8_5010` -> `FUN_14213c840`) reads the player weapon-wheel quick-select slot (`component + 0x1410 + 0xb8`), which is zero on AI stand-ins armed via `SubmitWeaponAcq` + `SetCurrentPedWeapon`. Because `guid` stayed `[0; 4]`, `SetAmmoInClip` never emptied the clip, so `MakePedReload` (`FUN_144aa6150` -> `FUN_1450aa8f0`) saw `clip_ammo == clip_size` and returned `false`, and `TaskReloadWeapon` (`0x44c_7f90` -> `FUN_1444df610`) also refused to reload a full clip.
   - **Decomp-verified native fix (Tier 1, zero private writes):** Resolve the weapon inventory GUID through two verified build `1.0.2.1` natives that use the same `FUN_141079700` GUID packer that `SetAmmoInClip` expects:
     1. Primary fallback: `GetCurrentPedWeaponEntityIndex(ped, 0)` -> **`GetWeaponObjectGuid`** (`0xead9_3914_f4f2_ae6f` @ `0x4a9_6890`, 3 cells `(weapon_obj: Entity [2], out_guid_ptr: *mut [u32; 4] [1]) -> bool`, reads weapon object component `+0x2010/+0x2018`).
     2. Secondary fallback: **`GetPedInventoryWeaponGuid`** (`0x9baa_b367_846c_7be1` @ `0x4a8_5740`, 5 cells `(ped: Entity [2], out_guid_ptr [1], weapon_hash_or_0: u32 [1], include_holstered: bool [1])`, reads `ped_inventory + 0x190`, the exact component used by `SubmitWeaponAcq` and `SetAmmoInClip`).
   - **Concurrent layer benefit:** Reload runs as an upper-body weapon task (`AnimLayer::UpperBodyAction`) and must not be cancelled by concurrent walking/crouching or overwritten mid-reload by `Aim` re-tasking.

2. **Melee Action (`task 0x08b`) — `0%` (`0/4` runs, `10.6 s` sent in S33; `19%` / `2/3` in S32)**
   - **Live log evidence:** Every confirmed native stand-in swing across all 33 sessions (`0x2c947c06`, `0x56fcf2f9`, `0x22f2c915`, `0xe818e443`) used the **sender's real live melee action hash** validated via `LookupActionResult`. In S33, when the remote player swung at air (`raw_target == [0, 0]`), `melee_swing` **discarded** the sender's valid hashes (`0x22f2c915`, `0x0af1f4f2`, `0x34b4c877`) and forced `DEFAULT_HUMAN_MELEE_ACTIONS` (`0xf1cdead7`, `0xd36b5cd6`, `0x825dcd4c`, `0x13684847`), which left `CTaskMelee` (`0x089`) stuck in FSM state `0` (`w0000c089`) with zero `0x08b` executions across all 33 sessions. Additionally:
     - `step.use_fallback_untargeted` also discarded `slot.scenario_hash` and failed to clear `raw_target` to `[0, 0]`.
     - `SetPedMeleeAction` (`0xc8e3_8bf8_3b75_0bdf` @ `0x4bd_9c20` -> `FUN_144be07a0`) was skipped whenever `step.clear_first` was set (which `combo_changed` sets!), unnecessarily tearing down `0x089` via `ClearPedTasks` instead of chaining cleanly onto the active `CTaskMelee`.
   - **Decomp-verified fix:** Always resolve the sender's live melee hash first via `resolve_melee_action_hash(slot.scenario_hash)` (even on untargeted/air swings!), chain combo/retry actions onto an active `CTaskMelee` via `SetPedMeleeAction` before falling back to `ClearPedTasks` + `TaskMelee`, and on untargeted fallback actually clear the target to `[0, 0]` while keeping verified live/observed action hashes before hardcoded defaults.

3. **Aim-Fire (`task 0x152`) — `84%` (`9/12` runs in S33; `74%` in S32)**
   - **Root cause:** Brief aim/fire bursts (`< 200 ms`) or rapid weapon-draw-to-aim transitions were dropped or momentarily clipped when `OnFootMode::Aim` exited cleanly via `ClearPedTasks` or waited while weapon-ready checks settled, and reload transitions could fight `Aim` re-tasking.
   - **Fix:** Integrate layered `UpperBodyAction` arbitration (`Aim` / `FireBurst` / `Reload`) with explicit protection against overwriting active native `0x154` reloads or active `fire_hold` recoil windows.

4. **Concurrent Layer Collisions (Beta.1 Single-Hash Multiplexing & Exclusive Mode Clears)**
   - **Observed simultaneous overlaps in live logs:**
     - `t650=(089/08b)` + `t660=(08a)` (`157x`): melee combat + melee movement.
     - `t658=(162/163)` (`62x`): secondary upper-body item interaction concurrent with standing, walking, `t650=(083)` duck (`5x`), and `t650=(001)` scripted anim (`3x`).
     - `t650=(001, 072)` + `t660=(0a4)` (`26x`): scenario + scripted anim + anim movement.
     - `t650=(09d, 0b9)` + `t660=(0ba)` (`25x+`): vehicle boarding + vehicle movement.
     - `t650=(152)` + `t660=(016/01a)` (`8x`): aiming + movement.
     - `Move + Crouch + Aim/Reload` and `Clipset + Melee/Scenario`.
   - **Beta.1 limitation:** Under Option A (frozen Wire `v26`), `scenario_hash` multiplexes `SCENARIO`, `MELEE`, and `CLIPSET`. Preserving the stand-in's active `StanceModifier` (crouch / cached clipset) across concurrent `Melee` / `Aim` / `Reload` locally — instead of resetting clipsets whenever `mflag::CLIPSET` temporarily disappears during a hash-carrier action — eliminates avoidable stance snaps today, while Option B removes the wire collision completely.

5. **Stale Finite-Action Latching & Ad-Hoc Hands-Off**
   - Under packet drops, Beta.1 coasted raw `pflag` bits until the 4.5 s stale-slot timeout, and hands-off protection existed as four disconnected booleans (`activity`, `melee`, `swim`, `reload`).
   - **Fix:** Unify into a single pure, deterministic **Native Layered Controller + Hands-Off & Conflict/Expiry Policy** backed by `coop_proto::anim` (`ReceiverAnimReconciler` bounded coast expiration + dominance matrix) and a generalized `NativeTaskGuard` that protects already-started native tasks (`Scenario -> AnimScene`, active `0x08b` melee action, active `0x154` reload, active native swim, active climb/vault/ladder) only under dual-side consistency and bounded expiration, with an instant `LARP_COOP_ANIM_V2=0` fallback to exact Beta.1 `PedAnimArbiter`.

### 3.2 Diagnostic Misattributions Fixed in Temporal Coverage Reporting
1. **`task 0x00f` (player-only passive movement helper in `t660`):** Previously classified as an unmapped *action* task, artificially dragging S06/S07 action coverage to `0%` (`60–360 s`). Must be classified as a passive root/helper.
2. **AI Wrapper Equivalence (`0x157` `TASK_SHOOT_WITH_WEAPON`, `0x0e7` `TASK_GO_TO_COORD_WHILE_AIMING_AT_COORD`, `0x192` + `0x18e` ped-targeted `TaskMelee` combat wrapper):** On a local player, aiming creates `0x010 -> 0x152`; on a stand-in, native aiming creates `0x0e7 -> 0x157 -> 0x012 -> 0x152`, and ped-targeted `TaskMelee` creates `0x192 -> 0x18e -> 0x089 -> 0x08b`. Counting `0x157`/`0x0e7` (`47.3 s` / `34.8 s`) and `0x192`/`0x18e` (`1.3 s`) as "stand-in only unmapped errors" distorted coverage metrics. Family-level temporal diagnostics group AI wrappers with their semantic action family while keeping raw per-task telemetry transparent.

---

## 4. Direct Answers to `qa/ANIM_CONTRACT.md` §3.4 & Required Network Fields

Answering the four open engine-research alignment questions in `qa/ANIM_CONTRACT.md` §3.4:

1. **Verified concurrent upper-body / secondary-tree actions on build `1.0.2.1`:**
   - **Verified controllable concurrently with lower-body movement & crouch today:** `Aim` (`0x152` via `TaskGoToCoordWhileAimingAtCoord` / `TaskShootWithWeapon`), `FireBurst` (`TaskShootWithWeapon(MODE_FIRE)` / `SetPedShootsAtCoord`), `Reload` (`0x154` via GUID-backed `SetAmmoInClip` + `MakePedReload` / `TaskReloadWeapon`), and vehicle `DriveBy` (`TaskVehicleAimAtCoord` / `TaskVehicleShootAtCoord`).
   - **Verified observable concurrently in `t658`, playback NOT yet verified:** `ItemInteraction` (`0x162` / `0x163`). Keep as an observable diagnostic family and reserve a future `ActionKind` only after prop/context playback is verified.
   - **Verified orthogonal stance modifier concurrent with all above:** `Crouch` (`TASK_SET_CROUCH_MOVEMENT`) + `Clipset` (`SET_PED_MOVEMENT_CLIPSET` / 8-slot clipset stack) + `ActionMode` (`SET_PED_USING_ACTION_MODE`).

2. **Verified read-only graph / controller signals (zero private writes):**
   - `CPedLoco` stance enum (`0..=4`: stand, crouch, stealth, alert, prone) — already read in `rt::ped_loco_stance`.
   - `CPedMotionData` movement clipset override (`+0x218`) and 8-slot clipset stack (`+0x58..+0x78`) — already read in `rt::ped_movement_clipset`.
   - Four-tree read-only snapshot (`t650` primary, `t658` secondary, `t660` movement, `t668` motion), including per-node task type ID (`+0xd0 & 0x7ff`), FSM state (`(+0xd0 >> 18) & 0x7f`), and elapsed durations (`+0xd4`, `+0xd8`).
   - Native predicates: `IsPedReloading`, `IsPedPerformingMeleeAction`, `IsPedInMeleeCombat`, `IsPedUsingAnyScenario`, `IsPedInItemInteraction`, `IsPedInCover`, `IsPedClimbingLadder`, `IsPedVaulting`, `IsPedSwimming` / `IsPedSwimmingUnderWater` / `IsPedDiving`.
   - **Not available / do not put on wire:** arbitrary MoVE signal floats, normalized `[0..1]` clip phases, clip-dictionary strings, or arbitrary raw task-ID execution commands.

3. **Parameter hashes needed concurrently (zero multiplexing collisions):**
   - **Confirmed:** Three dedicated `u32` parameter hashes — `stance_hash` (movement clipset), `upper_hash` (weapon / upper-body context), and `full_hash` (scenario hash OR live melee action-result hash, which are mutually exclusive full-body actions) — cover **100%** of verified build `1.0.2.1` controllers without multiplexing collisions.
   - **Note on `ActionKind::MeleeSwing`:** Carrying the sender's real live melee action-result hash in `full_hash` (verified against `LookupActionResult` on the receiver) is critical; fallback defaults alone fail on build `1.0.2.1` untargeted swings.

4. **Ownership placement & Option B ABI integration (Active Now — Aligned With `qa/ANIM_ABI.md`):**
   - **Sender path (`LocalAnimProducer` in `crates/larp-coop-dll/src/anim_layer.rs` + `win/game.rs`):** Captures all 4 orthogonal engine layers natively with **separate hashes from origin** (`CPedMotionData` clipset -> `stance_hash`, `IsPedInCover` + `CPedLoco`/`IsPedDucking`, weapon context + live `IsPedReloading`/`IsPedShooting`/`Aim` -> `upper_hash`, live `LookupActionResult` melee hash OR scenario hash -> `full_hash`, plus combo re-triggers and abrupt scenario cancellations), steps `SenderAnimTracker`, converts via strictly validated `snapshot_to_local_ipc_slot`, and publishes `LocalAnimSlot` to IPC v26 (`ipc.write_local_anim`). When `LARP_COOP_ANIM_V2=0`, publishes `LocalAnimSlot::default()` (`valid == 0`, Fallback A, `0` extra wire bytes).
   - **Receiver path (`LayeredAnimController` in `crates/larp-coop-dll/src/anim_layer.rs` + `win/game.rs`):** Reads `RemoteAnimTable` via `ipc.read_remote_anim()`, matches peer slots by `player_id`, strictly validates every `AnimActionSlot` against closed enums + `is_well_formed()` (rejecting unknown `ActionKind`s, layer/kind mismatches, duplicate layers, or zero IDs with zero arbitrary peer command execution), deduplicates unchanged `(epoch, seq)` polls, runs `ReceiverAnimReconciler`, and drains queued transitions without dropping expiry cancellations or follow-up starts (`drain_reconciler_transitions`).
   - **Effective in-game actuation (not telemetry-only):** Every reconciled layer emits concrete `PlaybackActuation` directives wired directly into native stand-in executors:
     - `StanceModifier`: drives `want_crouch` (`CrouchController`, `FootWalker`) and `ClipsetSync::step_layered` with dedicated `stance_hash` (preserved across concurrent `Melee`, `Aim`, and `Reload`).
     - `UpperBodyAction`: drives `ReloadMirror::step_layered` (including brief reloads recovered from `recent_edges` and clean expiry cancellation, using 3-tier verified weapon GUID resolution) and `aiming()` (`hold_aim_posture` for brief `FireBurst`, `suppress_aim_for_reload` so `Aim` never overwrites active `0x154` reload).
     - `FullBodyAction`: drives `MeleeSwingWatch::step_swing_layered` (exact `instance_id` + dedicated `full_hash` preserving sender live strikes even on air swings and firing back-to-back identical-hash swings across dropped gaps + `SetPedMeleeAction` combo chaining + expiry release), `run_jump_mode` (actuating brief `< 150 ms` `Jump` edges from `recent_edges`), `run_climb_mode` (actuating brief `Vault`/`Climb`/`Ladder` edges), and `scenario()` (dedicated `full_hash`, late-join `AdoptHold`, normal `End` vs. abrupt `Cancel`).
   - **Automatic Fallback A / Beta.1 Compatibility:** When `LARP_COOP_ANIM_V2=0` (`COOP_ANIM_V2=0`), `LayeredAnimController` routes 100% identically through Beta.1 `PedAnimArbiter`. When a remote peer or recording has `RemoteAnimSlot.valid == 0`, the controller transparently falls back to `RemoteAnimSource::Beta1Fallback` per peer.

### Summary of Active Option B Network/IPC Fields (`Wire v27` / `IPC v26` `LARPC26`, `75_584` B)
All fields match `qa/ANIM_ABI.md` and `crates/coop-proto/src/anim.rs` (`AnimWireSnapshot` / `AnimLayerSnapshot`, `<= 94 B` worst case; `LocalAnimSlot` `128 B` + `RemoteAnimTable` `512 B` seqlock regions):
- Per active layer (`0..=4`: `BaseLocomotion`, `StanceModifier`, `UpperBodyAction`, `FullBodyAction`):
  - `layer` (`AnimLayer`), `kind` (`ActionKind` `0..=23` — closed semantic enum, never raw peer task IDs)
  - `instance_id: u16` (monotonic per `(epoch, layer)` for exact re-entry & zero-duplicate dedup)
  - `phase: ActionPhase` (`Active | Ending | Cancelled`)
  - `elapsed_ms: u16` (honest relative elapsed ms, capped at `60_000`, frozen on pause — never a fabricated `[0..1]` clip phase)
  - `param_hash: u32` (dedicated per layer: `stance_hash`, `upper_hash`, `full_hash`)
  - `flags: u8` (`HAS_PARAM`, `REENTRY`, `PAUSED_FROZEN`, `BETA1_SYNTHESIZED`, `FROM_SNAPSHOT`)
- Plus `recent_edges` (`0..=4` records within a `320 ms` redundancy window) so brief activations (`60–150 ms`), back-to-back swings, and abrupt cancellations survive unreliable UDP packet loss without head-of-line blocking.

### Comparative Offline Verification Matrix (Beta.1 vs. Beta.2 Option B in `crates/larp-coop-dll`)
Verified deterministically in `anim_layer::tests` and `loco::tests` (`320/320` DLL tests + Linux and Windows MSVC clippy `-D warnings`; **offline telemetry/state-machine verification only — live GPU visual verification remains a separate manual gate**):

| Scenario | Beta.1 (`LARP_COOP_ANIM_V2=0`) | Beta.2 Option B (`IPC v26` / `Wire v27`) |
|---|---|---|
| Concurrent `Move + Clipset + Melee` (separate hashes) | `0/2` clipset preserved (`scenario_hash` collision resets clipset) | **`2/2`** clipset preserved simultaneously with melee live hash |
| Back-to-back identical-hash melee swings across dropped idle gap | `1/2` swings triggered (misses Swing #2) | **`2/2`** swings triggered (`instance_id` re-entry + `SetPedMeleeAction` chaining) |
| Brief `< 100 ms` `Jump`, `Vault`, and `Reload` lost on UDP drop | `0/3` delivered (flags already cleared by next packet) | **`3/3`** recovered via `recent_edges` and actuated once (`0` duplicates) |
| Jump overlap / flicker with `pflag::JUMPING` | Rising edge on flag only (vulnerable to flicker / double triggers if mixed) | **`1/1`** exact single trigger (`trigger_jump_id` dedup, lagging `pflag::JUMPING` stripped in `wire_mode`, seamless mid-air Beta.1 fallback) |
| Clipset cancel during `MELEE` or transition `Clipset -> Crouch` | Could linger until next standing non-crouch tick | Immediate `clear_clipset` -> `ResetPedMovementClipset`, never resurrected during `MELEE`, single post-step `sync_clipset` pass |
| Same-slot peer reconnection (`player_id` reuse) | No epoch tracking | `Avatar::reset_for_reconnect()`, non-zero seeded epoch + reconnect bump, `EpochReset` & same-epoch `seq == 1`/`INITIAL_SNAPSHOT` reset, `JumpController::clear_wire_dedup()` |
| Disappearing / stale `RemoteAnimSlot` or local disconnect | N/A | Rejects `valid == 0` & unpaused `age_ms >= 5_000 ms` (preserves paused), resets reconciler & cancels active clipset/melee/reload on fallback, clears `LocalAnimSlot` on disconnect/unsettled/`ANIM_V2=0` |
| Abrupt `Scenario -> Aim/Melee` cancel & expiry follow-up transition | `0/1` abrupt cancel; expiry risks stranding follow-up transitions | **`1/1`** abrupt cancel + zero lost transitions on expiry via micro-drain |
| Late-join `INITIAL_SNAPSHOT` & Pause/Resume | Heuristic latch risk on finite flags | Adopts sustained `Scenario`/`Clipset`, suppresses stale finite impulses, freezes cleanly on pause |
| Malformed / arbitrary peer `ActionKind` or bogus params | N/A | **`100%` rejected** (`DroppedInvalid` / `None` -> safe Fallback A, zero arbitrary execution) |
| `LARP_COOP_ANIM_V2=0` fallback equivalence | Baseline `PedAnimArbiter` | **Bit-for-bit identical** across all 9 on-foot modes (`LocalAnimSlot.valid == 0`, `0` extra wire bytes) |

---

## 5. Diagnostic Coverage Model (Telemetry Only — Separated From Visual Observation)

To measure engine replication honestly without conflating task-tree telemetry with live visual inspection, `crates/larp-coop-dll` separates:
1. **Task-Tree & Action-Family Temporal Coverage (`anim_cov.rs` / `task_mirror.rs`):**
   - **Per-action-family temporal coverage:** sender active duration (ms), stand-in matched duration (ms), episode match rate (`reached / sent`), onset latency (avg/p95 ms), and extra stand-in-only duration (ms), with verified AI-wrapper family mapping (`0x157`/`0x0e7` -> `AimFire`, `0x192`/`0x18e` -> `Melee`, `0x00f` excluded as passive root).
   - **Transition & cancellation coverage:** counts ordered `(from_family -> to_family)` transitions, same-family re-entries (e.g., back-to-back melee or reload), and explicit cancellations/exits echoed on the stand-in within a bounded window (`<= 800 ms`).
   - **Simultaneous multi-layer overlap coverage:** measures concurrent combinations (e.g., `Move + Crouch/Clipset`, `Move/Crouch + Aim`, `Aim/Move + Reload`, `Melee + Move`, `Locomotion + SecondaryItem(t658)`, `Scenario + AnimScene`) — sender overlap ms vs. stand-in simultaneous overlap ms.
   - Every emitted report is explicitly tagged **`[telemetry-only; NOT visual validation]`**.
2. **Live In-Game Visual Verification (Separate Manual Gate):**
   - Never inferred from unit tests or task-tree match percentages alone; requires direct visual check of feet/upper-body blending, reload magazine motion, melee strike contact, and cancellation smoothness in a real 2-client session.

---

## 6. Kill Criteria & Fallback Safety

The native Beta.2 animation layer (`LARP_COOP_ANIM_V2`, default on; `LARP_COOP_ANIM_V2=0` disables immediately) must be reverted or disabled if any of the following occurs:
1. **Beta.1 regression:** Any existing locomotion, crouch, climb/ladder, swim, vehicle boarding/drive-by, scenario, combat hit-buffer, or story-sync test regresses.
2. **Stuck stand-in / frozen guard:** Any hands-off guard keeps a stand-in locked after the remote player exits an activity/melee/reload/swim past its bounded expiry (`<= 2.5 s` for finite actions, immediate release on remote move/gap break).
3. **Reload or melee instability:** Native GUID-backed reload or live-hash melee chaining causes crashes, task-clear loops, or weapon-entity null dereferences (mitigated by strict `can_run_gun_task` and verified native call boundaries).
4. **Protocol or hygiene breach:** Any private memory write, clip catalog introduction, arbitrary peer task execution, or wire/IPC ABI drift outside the verified Option B ABI (`qa/ANIM_ABI.md`).
