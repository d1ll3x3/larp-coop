# Beta.1 Story & Co-op Mission Architecture Design

**Status:** Pre-Design Gate (Read-Only Audit Complete — Awaiting Approval Before Any Code Edits)
**Baseline:** `2.0.0-alpha.57` (all prior free-roam, locomotion, OneSync population, vehicle, HUD, and safe campaign save-sync work preserved intact)
**Scope:** End-to-end design for completing a real host-authoritative co-op story mission and generalizing cleanly to a second (and any subsequent) story mission without per-mission hardcoding.

---

## Executive Summary (Plain Language)

In this target title (build `1.0.2.1`), story missions are single-player scripts designed around one local player and one local world. Earlier binary verification already proved that the title's own multiplayer script-cloning hooks are compiled-out stubs (`DECISIONS.md`). Running two copies of the same story script on two PCs at once does not work: triggers, enemies, cutscenes, and mission failure checks immediately diverge and soft-lock.

The proven, engine-native solution is **Host-Authoritative Wingman Co-op**:

1. **How a real co-op mission completes:** The **Host** runs the real story mission natively inside the game engine, keeping full ownership of mission scripts, cutscenes, checkpoints, and campaign saves. The **Guest** plays alongside the Host in the same world — fighting mirrored mission enemies (whose hits apply back onto the Host's authoritative NPCs), riding in or regrouping cleanly to the Host's mission vehicle, seeing **only real, verified objective markers** (never guessed or invented ones), staying unblocked during Host cutscenes, and receiving a clear regroup prompt after cutscenes or checkpoint retries. Mission victory is **never guessed** when the mission flag drops (because failing, dying, or aborting drops the exact same flag); completion is recorded only from an authoritative completion proof, rewards are protected by an idempotent ledger so they can **never be granted twice**, and real story progression persists on the Host's campaign save for both players.
2. **How it generalizes cleanly to a second (and every future) mission:** Nothing is hardcoded per mission — no mission tables, no scripted coordinates, no private story-global offsets. Once Mission 1 finishes on the Host, the game natively unlocks Mission 2 in the exact same live session. When the Host starts Mission 2, the exact same generic pipeline — mission epoch counter, mission-entity and verified-blip mirroring, cutscene/checkpoint regrouping, authoritative completion proof, idempotent reward tracking, and versioned save synchronization — runs automatically for Mission 2, Mission 3, and beyond.

Before writing production story-sync code, this design recommends a short, strictly **read-only Stage 0 live observation probe** (zero gameplay mutation) across two real missions so every build `1.0.2.1` signal that cannot be proven statically from disassembly alone is observed directly in live logs before being wired.

---

## 1. Phase Brief (Engine-First Pre-Design Gate)

### 1.1 Target In-Game Experience ("What Done Looks Like")

When two players launch a co-op campaign session on Beta.1:

- **Shared starting point:** Before launch, the Guest can sync the Host's campaign save with one click while the Guest's own solo save stays safely archived in `saves.solo-backup`. Both players start on the same story chapter, time, weather, and map state.
- **Starting Mission 1:** The Host walks or drives into any story mission trigger. The Guest's HUD switches cleanly to an active mission indicator without freezing, teleporting unexpectedly, or fighting the Guest's camera.
- **Real objectives (never invented):** Whenever the Host has a verified mission target (a blipped mission enemy/vehicle, a verified mission coordinate blip, or the Host's own shared map waypoint), the Guest sees a clean mission marker and distance indicator. When the engine exposes no verifiable objective coordinate (for example, an indoor scripted dialogue beat), the Guest sees neutral stay-with-Host / `F1` regroup guidance — never a made-up waypoint.
- **Real combat cooperation:** Mission enemies appear on the Guest's screen with high OneSync priority, and the Guest's shots and melee hits apply damage back to the Host's real mission enemies. Friendly mission allies (including escorted NPCs who carry a map blip) are strictly protected from Guest friendly fire so the Guest cannot accidentally fail an escort mission.
- **Cutscenes without soft-locks:** When the Host enters a story cutscene, the Guest keeps free movement and sees `HOST IN CUTSCENE / FREE ROAM - WAIT`. As soon as the cutscene ends, the Guest sees `CUTSCENE ENDED / F1 REGROUP <dist>M`. Pressing `F1` smoothly warps the Guest onto streamed ground beside the Host — or seats the Guest directly in a free passenger seat of the Host's mission vehicle (and lands safely beside the vehicle if all seats are occupied by story NPCs).
- **Deliberate failure & checkpoint retry:** If the mission fails and the Host retries from a checkpoint, the session **never** reports victory and **never** issues a reward. Instead, stale mirrored mission enemies clear cleanly, the mission attempt counter advances, and if the Host relocated to the checkpoint start, the Guest gets a safe voluntary `F1` regroup prompt.
- **Mid-mission disconnect & reconnect:** If the Guest drops out mid-mission or mid-cutscene and reconnects, the server replays the active mission state, objective markers, shared vehicles, mission population, and already-settled reward epochs so the Guest rejoins cleanly with zero duplicates and zero replayed payouts.
- **Completion, rewards & continuing straight into Mission 2:** When Mission 1 genuinely completes on the Host, the Guest receives a clean completion confirmation (only after authoritative confirmation — never merely because `IN_MISSION` dropped). Any cash reward is guaranteed non-duplicated across retries, reconnects, and save syncs. Both players immediately drive to Mission 2 in the same live session, start it natively on the Host, and complete Mission 2 with the exact same flow. After exiting, the Host's updated campaign save holds both completed missions and syncs cleanly to the Guest without touching `saves.solo-backup`.

### 1.2 Operating Envelope

- **Network:** Local LAN (`< 10 ms` RTT) and WAN (`120-250 ms` RTT, `2-5%` packet loss, brief `1-3 s` stalls, and full Guest reconnects).
- **Performance:** `20-60+ FPS` on both PCs; zero extra per-frame scans that violate OneSync entity caps (`ped_pool`, `veh_pool`) or the engine's `400`-quad HUD buffer (`MAX_RECTS_PER_FRAME = 350`).
- **Build target:** Build `1.0.2.1` exclusively (fail-closed if any signature or native handler hash mismatches).

### 1.3 Non-Negotiable Invariants & Explicit Non-Goals

#### Hard Invariants

1. **Never infer victory from a falling `IN_MISSION` flag:** Binary inspection confirms `GetMissionFlag` reads a single boolean byte that drops to `0` identically on victory, failure + exit, death/bust, script abort, save reload, and disconnect. A `1 -> 0` transition may only move the session into a neutral `PendingOutcome` ("Mission Ended") state — never `ConfirmedComplete`.
2. **Never invent objectives:** Every objective shown to the Guest must trace directly to a verified native engine source on the Host (or the Host's own explicit map waypoint). If no verified objective is active, render zero objective blips.
3. **Never double-reward:** Neither retries, packet retransmissions, Guest reconnects, back-to-back missions, nor post-session Host save synchronization may award the same mission payout twice.
4. **Never corrupt solo saves or story scripts:** Keep `saves.solo-backup` immutable until explicit restore; never write private story script globals on either Host or Guest.

#### Explicit Non-Goals

- Running duplicate story mission scripts concurrently on the Guest client.
- Patching internal script VM threads, story progression globals, or mission state machines in memory (Tier 3).
- Forcing Guests into the Host's private cutscene camera or auto-teleporting Guests against their will.
- Altering already-validated free-roam locomotion, vehicle physics, OneSync ambient traffic, or save-backup safety mechanics.

### 1.4 Engine-First Analysis (How the Engine Runs Missions Natively)

- **Single local script owner:** Story scripts assume one local player handle, one active cutscene/fade controller, and one campaign save writer. As recorded in `DECISIONS.md`, roughly `1,650` engine code paths branch on "is this the local player ped," and build `1.0.2.1`'s network entity/script-clone commands are compiled-out stubs.
- **What breaks if bypassed:**
  - Starting the same mission script on the Guest creates two independent sets of mission NPCs, vehicles, timers, and fail conditions. The moment one player kills an enemy or triggers a checkpoint differently, both worlds diverge permanently.
  - Freezing or blindly teleporting a Guest into a Host cutscene frequently drops the Guest into unstreamed interior collision or triggers local script-cleanup deaths.
  - Writing to private story progression globals or forcing `SetMissionFlag` on the Guest breaks native protagonist switching, phone scripts, and autosave integrity.
- **Engine-first path (Priority Ladder Tiers 1 & 2):** Let the Host's native engine run every story script untouched; read only verified engine state on the Host; replicate compact authoritative story state over reliable/bounded server messages; render Guest guidance and markers using already-verified native blip, HUD, and ground-streamed warp commands.

### 1.5 Real-World Precedents

Across mature community co-op projects built on similar open-world single-player script engines (and confirmed by our own `DECISIONS.md` dead-end log):

- **What consistently failed in production:**
  - *Dual-script mission execution* (both clients running story scripts in parallel): chronic enemy/trigger desync, double spawns, unrecoverable cutscene soft-locks.
  - *Inferred completion from mission-active booleans:* misclassifies mission failures, aborts, and deaths as victories and floods players with false completion banners or duplicated payouts.
  - *Automatic forced warping during every mission fade/cutscene:* drops Guests into water/void/locked interiors or overwrites a Guest's vehicle mid-drive.
  - *Direct private story-global memory patching:* fragile across mission scripts, corrupts campaign save blocks, and breaks across missions with different global layouts.
- **What succeeded reliably in production:**
  - **Host-Authoritative Mission Ownership + Wingman Mirroring:** One authoritative Host executes the story script; mission enemies/vehicles/friendly-protection replicate via the existing entity-mirroring layer (`PopPedKind::MissionHostile`, `vflag::MISSION_LOCKED`, `PopEntityImpact`).
  - **Generic Read-Only Objective Mirroring:** Mirroring only real blip/entity/waypoint coordinates rather than writing per-mission scripts works seamlessly across dozens of missions with zero mission-specific code.
  - **Voluntary Safe Regrouping + Non-Blocking Cutscenes:** Keeping Guests free during Host cutscenes and offering a one-button collision-safe regroup (`F1`) after cutscenes or checkpoint retries avoids soft-locks entirely.
  - **Canonical Host Campaign Save Sync:** Letting the Host's native autosave / manual save remain the single source of truth for campaign unlocks and progression guarantees that Mission 1 -> Mission 2 -> Mission N progression stays 100% native and reload-safe.

### 1.6 Conflict & Regression Audit (Single-Owner Check & Preservation List)

#### Single-Owner Boundaries (Zero Task Fighting)

| Subsystem | Single Owner Per Tick | Interaction with Beta.1 Story Sync |
| --- | --- | --- |
| Story Mission State (`mission_seq`, `attempt_seq`, `phase`, objectives, completion ledger) | **`coop-server` (`StoryCoordinator`), driven strictly by authoritative Host telemetry** | Guests are read-only consumers; server fail-closes to `Idle` if Host disconnects. |
| World Population & Mission Entities | **OneSync cell Owner (`coop-server` zone arbiter + `win/world.rs`)** | Active `IN_MISSION` peer already has Owner priority (`server.rs:1775`); story sync reads existing scanned entities and never spawns duplicate shadow NPCs. |
| Stand-in Locomotion & Combat | **`PedAnimArbiter` (`loco.rs`, `walk.rs`)** | Untouched. |
| Shared Mission Vehicles | **`VehicleRegistry` (`vehicles.rs`) + `vflag::MISSION_LOCKED`** | Untouched; mission vehicles stay locked against Guest hijack while Host drives and remain takeable when empty. |
| Protagonist Switch & Dedup | **`mission::role_switch_gate` + `mission::dedup_allowed`** | Untouched; already suspends switches/dedup while `story.busy()` and restores after cutscenes. |
| Regroup & Ground-Streamed Warp | **`WaypointTeleporter` + `DeferredRegroupSeat`** | Reused for both post-cutscene and checkpoint-retry voluntary `F1` regroup; extended with safe roadside fallback when Host's vehicle has no free seat. |
| HUD Overlay | **`HudPlan` (`hud.rs`, `MAX_RECTS_PER_FRAME = 350`)** | Reuses the single top-center story card slot (`emit_guest_story_card`) and bounded objective distance badge — never stacks overlapping banners or exceeds the quad cap. |
| Campaign Save Sync & Solo Backup | **`save_sync.rs` + `save_srv.rs` + `mod_files.rs`** | Preserved intact; post-mission sync only packs committed `v<N>` containers and never modifies or overwrites `saves.solo-backup`. |

#### Confirmed Pre-Existing Defect Found During This Audit

- **Friendly blipped mission NPCs misclassified as hostile (`crates/larp-coop-dll/src/win/world.rs:1444-1448`):**
  Currently, when `is_mission && c.mission_wingman_on && c.in_mission`, the host checks:
  `if in_combat || rel_to_me >= 4 || has_blip -> PopPedKind::MissionHostile (mission_friendly = false)`
  *before* checking `else if rel_to_me <= 2 -> mission_friendly = true`.
  **In-game effect:** Any friendly story companion or escort NPC carrying a blue/ally map blip (`has_blip == true` and `rel_to_me <= 2`) is sent to the Guest as a **hostile enemy** instead of a protected friendly NPC — allowing Guest gunfire to damage or kill a story ally and fail the mission!
  **Fix required in Stage 1:** Check `rel_to_me <= 2 && !in_combat` (friendly ally) *before* treating `has_blip` as hostile, and mark friendly blipped mission NPCs explicitly as `mission_friendly = true` (protected from Guest damage on both server and Host).

#### Preservation List (Must Not Regress)

- `2.0.0-alpha.57` verified baseline: `534` workspace tests, `0` Clippy warnings, `5/5` 30-min `session_link` soak, `68/68` Python QA tests, `5/5` `ambient_audit`, Windows + Wine smoke.
- All proven architectures in `DECISIONS.md` (native `loco.rs`, OneSync zone dwell/mirror zero-leak, shared vehicle damage/transfer, symmetric protagonist switching, `F1` menu priority, Phone -> Contacts safety, atomic save-sync backup/restore).

---

## 2. Read-Only Audit of What v2 Already Has Today

| Story Pillar | What Already Exists in v2 (Wired & Real) | What Exists Only as Unwired Primitives / Unit Tests | What Is Completely Absent Today |
| --- | --- | --- | --- |
| **1. Progress & Mission Lifecycle** | `StoryWatch` (`mission.rs`) reads `GetMissionFlag`, replicates `pflag::IN_MISSION` across IPC v24 -> UDP -> `RemotePlayerSlot` -> `inspect --json` -> launcher pills. `role_switch_gate` & `dedup_allowed` guard switches/parking while `story.busy()`. Server prioritizes `IN_MISSION` peer as OneSync Owner (`server.rs:1775`). | None. | No `mission_seq` / `attempt_seq` epochs; no active mission script identifier; no server-side `StoryCoordinator`; no authoritative `PendingOutcome` vs. `ConfirmedComplete` state machine; no wire/IPC story message. |
| **2. Objectives** | Host map waypoint (`IS_WAYPOINT_ACTIVE` / `GET_WAYPOINT_COORDS`) replicates to Guest as a purple blip. Mission peds (`IsEntityAMissionEntity`) sync via OneSync with `MissionHostile` priority `0` and Guest->Host damage (`PopEntityImpact`). Friendly mission NPC damage guard (`mission_friendly`) exists (with the `has_blip` precedence bug noted in §1.6). | `GET_BLIP_COORDS` verified in build `1.0.2.1` binary disassembly (not yet added to `native.rs`). | No mission objective replication (no blipped mission vehicles, no mission-target markers, no static coordinate objective blips, no objective distance card on Guest). |
| **3. Checkpoint / Fail / Retry** | Screen fade (`IsScreenFadedOut`, `IsScreenFadingOut`), loading screen (`GetIsLoadingScreenActive`), and Host coordinates/death flags are read every tick. | None. | No checkpoint/retry detector; cannot distinguish a checkpoint reload from a cutscene or free-roam warp; no post-retry transient cache reset; no `"CHECKPOINT RETRY — F1 REGROUP"` prompt. |
| **4. Cutscenes** | `StoryWatch` debounces cutscenes (`400 ms` on / `750 ms` off) via camera/fade signals excluding pause/phone/bot-cam -> `pflag::IN_CUTSCENE`. `GuestStoryGuide` displays `HOST IN CUTSCENE / FREE ROAM - WAIT` and `CUTSCENE ENDED / F1 REGROUP <dist>M`. OneSync yields Owner only after `>= 4 s` sustained cutscene. | `CutsceneHold` (`mission.rs:246-342`) exists as a pure tested struct, intentionally unwired in favor of non-blocking `GuestStoryGuide`. | No verified direct `CUTSCENE` native hash (relies solely on camera/fade heuristics); no explicit handling of brief multi-cutscene chains or Host-interior transitions during cutscenes. |
| **5. Regrouping & Vehicles** | Voluntary `F1` regroup (`evaluate_voluntary_regroup`, `WaypointTeleporter::start_near_z_with_mission`, `pick_clear_regroup_spot`, `DeferredRegroupSeat` with `3.5 s` window, `vflag::MISSION_LOCKED`). Aborts safely on local cutscene, loading, downed, disconnect, or target-left-vehicle. | None. | No graceful roadside fallback when the Host's mission vehicle has zero free passenger seats (e.g., story NPC occupies passenger seat); no interior/room-aware regroup check when Host enters an MLO building. |
| **6. Disconnect & Reconnect** | `coop-server` + `coop-client` preserve role, vehicle ownership, damage, outfit, waypoint, OneSync population, and `pflag::IN_MISSION \| IN_CUTSCENE` across Guest link outages (`session_link::mission_and_cutscene_recover_after_guest_link_outage`). | None. | No replay of authoritative `StoryState`, active objectives, `attempt_seq`, or already-settled `completion_id` ledger on Guest reconnect; no explicit Host-disconnect story fail-closed banner. |
| **7. Rewards & Economy** | None wired. | **`layout.rs:53-58, 216-283`** already contains build `1.0.2.1` prologue-verified sites and struct layouts for `GetLocalPlayerInventory`, `CashBalance`, and `GrantCash` (zero call sites in `win/` or server). | No Host cash-delta observer; no verified mapping of which wallet sub-item hash receives mission payouts; no anti-double-reward ledger; no live vs. save-only reward policy. |
| **8. Campaign Saves** | Full authenticated TCP save-sync (`save_sync.rs`, `save_srv.rs`) packing latest committed `v<N>` containers (skipping `.new` and `SettingsProfileSettings~*`), atomic Guest swap, immutable `saves.solo-backup`, marker recovery, and auto-restore on exit (`mod_files.rs`, `coop-launcher`). | None. | Save sync is currently manual pre-launch only: no live detection of Host post-mission `v<N>` commits, no automatic post-mission upload/refresh notice to server/Guest, and no linkage between save digest and reward idempotency. |

---

## 3. Empirical Signal-by-Signal Audit Matrix (Build `1.0.2.1`)

Every signal below has been checked directly against v2 source code and build `1.0.2.1` binary disassembly without guessing hashes, offsets, or signatures.

### 3.1 Signal Classification Legend

- **Verified in v2:** Handler hash, RVA/signature, ABI, and runtime behavior are already verified and active in `2.0.0-alpha.57`.
- **Verified in binary (needs live probe):** Confirmed in build `1.0.2.1` disassembly, but runtime semantics during real story missions have not yet been observed live.
- **Absent / Unverified (needs binary + live probe):** Not yet verified in build `1.0.2.1`; must NOT be coded or guessed without Stage 0 evidence.

### 3.2 Complete Signal Matrix

| Domain | Signal / Primitive | Status | Native Exposure in Build `1.0.2.1` | Live Observation Needed (Stage 0) | Safe Fallback When Absent |
| --- | --- | --- | --- | --- | --- |
| **Mission Active** | `GetMissionFlag` (`0xdddb_538e_4c47_4272 @ 0x3e8_6cf0`) | **Verified in v2** | Reads a single global byte written solely by `SetMissionFlag`. Confirmed **no adjacent pass/fail status bit**. | Confirm timing relative to intro cutscene, checkpoint retry, fail+exit, and victory across 2 real missions. | Already primary mission-active boundary (`IN_MISSION`). Never used alone to infer victory. |
| **Mission Identity** | Active script thread hash/name (via script thread registry near `THREAD_HASH_COUNT` or `SCRIPT` iterator natives) | **Absent / Unverified** | `THREAD_HASH_COUNT` byte signature is verified in `title.rs:25` (proves script thread table exists in-process), but per-thread name/hash layout and `SCRIPT` iterator native hashes are not yet verified. | Observe `THREAD_HASH_COUNT` deltas during mission start/retry/end; if a read-only `SCRIPT` iterator native is verified, log active mission script hash for Mission 1 vs. Mission 2. | Server monotonic `mission_seq` (increments on each confirmed `IN_MISSION` rising edge) generalizes across unlimited missions with zero mission-name dependency. |
| **Objective (Waypoint)** | `IS_WAYPOINT_ACTIVE` + `GET_WAYPOINT_COORDS` | **Verified in v2** | Natively exposes the player's active map waypoint (`Vec3`). | Confirm whether story missions ever auto-populate map waypoint or only mission blips. | Already wired end-to-end as Tier 3 objective fallback. |
| **Objective (Entities)** | `IsEntityAMissionEntity` + `GetBlipFromEntity` + `GetEntityCoords` + `GetRelationshipBetweenPeds` + `IsPedInCombat` | **Verified in v2** | Natively exposes mission peds AND mission vehicles, whether an entity has an attached radar blip, its 3D coords, and ped hostility/ally relationship. | Verify across 2 real missions which mission vehicles/peds carry `GetBlipFromEntity != 0` and confirm `rel_to_me` values for friendly blipped companions vs. hostile targets. | Tier 2 objective source: mirror blipped mission hostiles, protected blipped mission allies, and blipped mission vehicles directly. |
| **Objective (Coords)** | `GET_BLIP_COORDS` (`0x6842_59fc_dfe3_ce68 @ 0x44b_e560`) + `DoesBlipExist` (`0xbf7f_4c4e_327d_05e8 @ 0x44b_db20`) | **Verified in binary (needs live probe)** | Disassembly confirms `0x6842_59fc_dfe3_ce68` resolves a blip handle through the blip manager and returns its `Vec3` coords via vtable `+0x28`. | Confirm safe call on live entity-attached blip handles first (`GetBlipFromEntity -> GET_BLIP_COORDS`). | Use `GetEntityCoords` on blipped mission entities (already verified in v2). |
| **Objective (Static Area Blips & Enum)** | Blip-pool enumeration / mission-vs-ambient blip filter (`GET_FIRST_BLIP_INFO_ID` / sprite / modifier getters) | **Absent / Unverified** | Blip manager singleton and lookup helper exist in build `1.0.2.1`, and `0x5448_a729_2ce1_da13 @ 0x44b_e4a0` reads active radar/map entries, but safe native enumeration & mission-objective color/sprite filtering are not yet verified. | Stage 0 checks whether static coordinate mission objectives ("Drive to X" / yellow zone) can be distinguished cleanly from ambient shop/radar icons without false positives. | **Never invent objectives:** fall back cleanly to Tier 2 (blipped entities) + Tier 3 (Host waypoint / Host position + `F1` regroup). |
| **Objective (HUD Text)** | Localized on-screen mission objective subtitle string | **Absent / Unverified** | No native read-only getter for current HUD objective text is verified in build `1.0.2.1`. | Not required for Beta.1; keep out of scope unless a clean native exists. | Use honest generic labels (`MISSION OBJECTIVE <dist>M`, `MISSION TARGET`, `STAY WITH HOST`, `F1 REGROUP`). |
| **Cutscenes** | `IsGameplayCamRendering`, `IsCinematicCamRendering`, `IsScreenFadedOut`, `IsScreenFadingOut`, `GetIsLoadingScreenActive`, `IsPlayerSwitchInProgress`, `IsPedInItemInteraction`, `UserPause` | **Verified in v2** | All handlers verified in build `1.0.2.1`; `GetIsLoadingScreenActive` reads a `0..5` state enum (`DAT_147453ed0 != 0`). | Log exact sequence of camera/fade/loading flags across Mission 1 and Mission 2 intro, mid-mission, and outro cutscenes to verify zero false triggers. | Existing `StoryWatch` debounced heuristic (`400 ms / 750 ms`) works cleanly today. |
| **Cutscene (Explicit Native)** | Direct `CUTSCENE` active/playing native | **Absent / Unverified** | Not yet verified in build `1.0.2.1` handler table. | Optional Stage 0 binary check to tighten cutscene start/end boundaries if needed. | Existing `StoryWatch` camera/fade state machine remains the reliable fallback. |
| **Checkpoint / Fail / Retry** | Fade + loading + Host death (`IsEntityDead`/`IsPedDeadOrDying`) + Host sudden relocation (`> 25 m` across fade while `IN_MISSION` holds) | **Verified in v2 (composite)** | Individual signals are verified; composite retry pattern is uncalibrated against real build `1.0.2.1` retry timing. | Deliberately fail Mission 1 once and choose **Retry Checkpoint** (and once choose **Exit/Abandon**): log exact timeline of `GetMissionFlag`, fades, loading state, Host position jump, and mission-entity handle turnover! | Safe non-destructive behavior: a large Host jump after fade prompts `F1 REGROUP` and refreshes mirrored entities without claiming pass or fail. |
| **Checkpoint / Fail Native** | Explicit mission-fail / replay-screen state flag | **Absent / Unverified** | No explicit fail-screen or checkpoint-retry native is verified in build `1.0.2.1`. | Stage 0 checks whether any observed loading-enum value (`0..5`) or fail-screen flag distinguishes checkpoint reload from a normal mid-mission cutscene. | Non-destructive relocation regroup prompt works identically even if no dedicated retry bit exists. |
| **Completion (Save Commit)** | Host versioned save directory `saves/<xuid>/<scid>/<container>/v<N>/...` (`save_sync::pack_saves_dir` digest + highest `v<N>`) | **Verified in v2 (file layer)** | Engine writes `ScriptSaveBlock` into `.new` staging folders and atomically commits `v<N+1>` on autosave/save. Completely outside engine memory — zero hooks required! | **Critical Stage 0 test:** Record exact `v<N>` changes and timing on: (a) Mission 1 pass, (b) Mission 1 fail + retry, (c) Mission 1 fail + abandon, (d) Mission 2 pass, (e) manual pause-menu save. | If autosave is off or also fires on fail+abandon, require explicit Host confirmation (`F1 -> Confirm Complete / Sync Save`) — NEVER fall back to falling `IN_MISSION`! |
| **Completion (Autosave Native)** | Native autosave-in-progress / `ScriptSaveBlock` / `SavegameType1`/`SavegameType2` status | **Verified partially (strings in binary; native absent)** | Serialization strings exist in build `1.0.2.1`; no native autosave-status hash is verified yet. | Stage 0 tests whether the filesystem `v<N>` observer alone is timely and unambiguous (`<= 10 s` after mission end), making an extra native unnecessary. | Filesystem `v<N>` commit observer + explicit Host confirmation. |
| **Rewards (Balance Read)** | `Site::GetLocalPlayerInventory` (`0x2ed_e700`) + `Site::CashBalance` (`0xb1_ef00`) | **Verified in binary (needs live probe)** | Prologue bytes verified in `layout.rs`; binary inspection shows engine queries `CashBalance` with currency `0x7c407083` across multiple wallet/item hashes (`0x96f2de61`, `0x545aa73a`, `0x3cc9bcdc`, `0xa1768710`, `0x60676cb`). | **Critical Stage 0 test:** Read-only poll `CashBalance` across candidate item hashes before, during, and after Mission 1 and Mission 2 completion (and fail/retry) to verify which hash reflects the active protagonist's real cash payout and exact payout timing! | Option B (Save-Only Rewards): skip live cash polling/granting completely; canonical cash persists cleanly in Host's campaign save with zero risk. |
| **Rewards (Live Grant)** | `Site::GrantCash` (`0x1bd_fab0`, `CASH_REWARD_ITEM = 0x64c3_5a35`) | **Verified in binary (needs live probe)** | Prologue & `CashGrantRequest` struct layout verified in `layout.rs:216-283`; zero live call sites in v2 today. | Only test live on a throwaway/backed-up Guest save AFTER read-only Stage 0 confirms wallet hash & clean behavior; verify HUD updates, zero crash, zero save corruption, and kill-switch works. | Option B (Save-Only Rewards) or instant kill-switch (`LARP_COOP_STORY_LIVE_REWARD=0`). |
| **Interior / Regroup Safety** | `interior_id`, `room_key`, `GetVehicleMaxNumberOfPassengers`, `GetPedInVehicleSeat`, `IsVehicleSeatFree`, `GetGroundZAndNormalFor3dCoord` | **Verified in v2** | Already wired in `win/game.rs` and `win/world.rs`. | Confirm safe regroup beside full mission vehicle and inside/outside mission MLO interiors. | `pick_clear_regroup_spot` roadside fallback + cancel-and-unfreeze guard. |

### 3.3 Plain-Language Summary: What the Game Already Exposes vs. What Needs Live Observation

- **Already natively exposed & ready in v2 today:**
  - Whether the Host is currently inside a mission (`IN_MISSION`) or a cutscene/fade/loading screen (`IN_CUTSCENE`).
  - Every nearby mission NPC and mission vehicle (`IsEntityAMissionEntity`), whether an enemy or ally has a radar blip (`GetBlipFromEntity`), whether a mission NPC is friendly or hostile (`GetRelationshipBetweenPeds`), and Guest->Host damage on mirrored mission enemies.
  - Host's shared map waypoint, position, interior/room, vehicle seat occupancy, and safe ground-streamed regrouping.
  - The Host's committed versioned save folders (`v<N>`) on disk and authenticated TCP transfer + immutable solo-save backup.
- **Requires Stage 0 live in-game observation before writing production wiring:**
  1. **Autosave behavior across outcomes:** Does a new committed `v<N+1>` save appear reliably right after Mission 1 and Mission 2 *completion*, and does it stay unchanged on *fail + retry* and *fail + abandon*?
  2. **Checkpoint retry signature:** During an intentional failure + checkpoint retry, does `GetMissionFlag` stay `1` throughout or briefly drop `1 -> 0 -> 1`, and how large is the fade/relocation signature?
  3. **Objective blips in real missions:** Do Mission 1 and Mission 2 objectives attach to mission entities (`GetBlipFromEntity`), static coordinate blips (`GET_BLIP_COORDS`), or both — and if static blips exist, can they be enumerated cleanly without grabbing ambient shop icons?
  4. **Friendly ally relationship values:** Exact `GetRelationshipBetweenPeds` values for friendly story companions during Mission 1 and Mission 2 so the `world.rs:1445` fix protects every story ally with zero false positives.
  5. **Wallet item hash & payout timing:** Which `CashBalance` item hash increases on a paying mission, whether payout occurs just before or right after `IN_MISSION` drops, and whether non-paying missions cleanly report delta `0`.

---

## 4. Core Architectural Answers: Mission 1 Completion & Generalization to Mission 2+

### 4.1 Completing a Real Co-op Mission with an Authoritative Host

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Active : Host IN_MISSION 0->1 (mission_seq += 1, attempt_seq = 1)
    Active --> Cutscene : Host IN_CUTSCENE = 1
    Cutscene --> Active : Host IN_CUTSCENE = 0 (Guest F1 regroup prompt)
    Active --> Active : Checkpoint Retry detected (attempt_seq += 1, clear transient cache, Guest F1 regroup prompt)
    Active --> PendingOutcome : Host IN_MISSION 1->0 (NEVER infer victory here)
    Cutscene --> PendingOutcome : Host IN_MISSION 1->0 (NEVER infer victory here)
    PendingOutcome --> ConfirmedComplete : Authoritative proof (Stage-0 verified autosave commit OR explicit Host confirm)
    PendingOutcome --> Active : Host IN_MISSION 0->1 (Retry / next mission - no reward issued)
    PendingOutcome --> Idle : Window expires without proof OR Host died/loaded save (neutral end - no reward)
    ConfirmedComplete --> Idle : Completion acknowledged & idempotency ledger updated
    Active --> Idle : Host disconnected (fail-closed, zero reward)
    Cutscene --> Idle : Host disconnected (fail-closed, zero reward)
    PendingOutcome --> Idle : Host disconnected (fail-closed, zero reward)
```

#### Why Every Single Rule Matters

1. **Authoritative Host Only:** Only the Host (or designated campaign-save owner) can drive `StoryCoordinator` state transitions. If a Guest's own `IN_MISSION` bit were ever set unexpectedly, the server ignores it for party story state and logs a warning.
2. **Neutral `PendingOutcome` (Anti-False-Victory Gate):** When `IN_MISSION` drops from `1` to `0`, the server moves to `PendingOutcome` (`"MISSION ENDED"`), **never** `ConfirmedComplete`. If the Host died, failed and chose Exit, loaded an older save, or disconnected, `PendingOutcome` expires back to `Idle` (or returns to `Active` on a restart) with **zero** false victory banner and **zero** reward.
3. **Authoritative Completion Proof (`PendingOutcome -> ConfirmedComplete`):**
   - **Automatic path (enabled ONLY if Stage 0 empirically proves zero false triggers on fail+exit):** Host's `saves/` directory commits a new `v<N+1>` version with a changed campaign digest within the post-mission window (`<= 15 s` after `IN_MISSION: 1 -> 0`) while the Host is alive, connected, and not loading a prior save.
   - **Explicit Host confirmation path (always available, zero false positives):** Host presses `F1 -> Confirm Mission Complete` (or triggers post-mission save publish) during `PendingOutcome` (or if the Host has autosave turned off). This explicitly marks the just-finished `mission_seq` as `ConfirmedComplete`, publishes the fresh Host save bundle to `coop-server`'s TCP save-sync cache, and notifies the Guest cleanly.
4. **Honest Objective Mirroring (Strict 3-Tier Fallback, Zero Invented Objectives):**
   - **Tier 1 (only if Stage 0 proves clean non-ambient filtering):** Host's verified active mission coordinate blip(s).
   - **Tier 2 (already verified natives):** Host's blipped mission entities (`IsEntityAMissionEntity` + `GetBlipFromEntity` on peds AND vehicles), clearly separating `MissionHostile` targets from `mission_friendly` allies and blipped mission vehicles.
   - **Tier 3 (already verified in v2):** Host's manually placed map waypoint (`IS_WAYPOINT_ACTIVE` / `GET_WAYPOINT_COORDS`).
   - **Empty Tier (No Active Verified Signal):** Guest displays **zero** objective blips — only `HOST IN MISSION / STAY WITH HOST` (or `F1 REGROUP <dist>M`).

### 4.2 Closing All Four Double-Reward Traps

| Double-Reward Trap | How It Happens in Naive Implementations | How This Architecture Prevents It Mathematically |
| --- | --- | --- |
| **Trap 1: Fail & Retry** | Mission fails after partial progress, retries checkpoint, then succeeds; naive code sums cash across attempts. | Rewards are evaluated **only** on `ConfirmedComplete`, never during `Active`, `CheckpointRetry`, or `PendingOutcome`. Baseline cash is snapped cleanly per attempt/pre-end window, never accumulated across failed attempts. |
| **Trap 2: Reconnect / Packet Replay** | Guest receives payout, drops connection, reconnects, and server replays last `StoryState` snapshot. | Every `ConfirmedComplete` mints a unique monotonic `completion_id = (session_nonce, mission_seq, save_digest_prefix)`. Both server and Guest maintain bounded `applied_completions` sets; replaying the same `completion_id` is a strict no-op. |
| **Trap 3: Live Grant + Post-Session Host Save Sync** | Host earns `$500` in Host save; Guest gets live `GrantCash(+$500)`, then saves locally OR syncs Host save expecting a second payout. | (a) **Host NEVER calls `GrantCash` on itself** (the native script already paid the Host). (b) Guest's solo save is backed up in `saves.solo-backup`; on next session the Guest loads the Host's canonical save (which already contains the single `$500`, not `$1000`). (c) In **Option B** (zero live `GrantCash`), live wallet mutation is disabled altogether so Trap 3 is structurally impossible even if the Guest saves manually mid-session! |
| **Trap 4: Consecutive Missions in One Session** | Mission 1 pays `$500`, Mission 2 pays `$1200`; naive cumulative diff from session start grants `$1700` on Mission 2 (`$2200` total). | Per-mission reward delta resets its Host baseline at every `mission_seq` start and after every `ConfirmedComplete`, is strictly non-negative and bounded (`0..=MAX_MISSION_REWARD`), and `$0` story-unlock missions skip `GrantCash` entirely. |

### 4.3 Generalizing Cleanly to Mission 2 (and Any Subsequent Mission)

Zero code changes, zero mission IDs, and zero hardcoded locations are needed to move from Mission 1 to Mission 2:

1. **Same live session continuity:** Because the Host executes the real campaign script, completing Mission 1 natively unlocks Mission 2 on the Host's map immediately — no relaunch or save reload required between missions.
2. **Fresh monotonic epoch (`mission_seq` 1 -> 2):** When the Host enters Mission 2's trigger, `GetMissionFlag` rises `0 -> 1`. `StoryCoordinator` increments `mission_seq` (`1 -> 2`), resets `attempt_seq = 1`, clears Mission 1's transient objectives/entities, and snapshots a fresh reward baseline.
3. **Mission-agnostic entity & objective discovery:** Every Mission 2 enemy, ally, escort vehicle, cutscene, checkpoint retry, and objective marker flows through the exact same generic engine queries (`IsEntityAMissionEntity`, `GetBlipFromEntity`, `GetRelationshipBetweenPeds`, `StoryWatch`, and Stage-0-verified objective/save signals).
4. **Different mission archetypes handled naturally:**
   - *Combat/escort mission (pays cash):* Mission hostiles mirrored, blipped allies protected, completion confirmed, idempotent reward settled.
   - *Driving/stealth/story-unlock mission (`$0` cash payout):* Blipped mission vehicle protected against hijack while Host drives, `$0` delta skips live cash grant, completion and unlock persist cleanly in the Host's `v<N+1>` save.
   - *Multi-cutscene / interior mission:* Cutscene guide + interior/room sync + safe roadside `F1` regroup fallback if Host vehicle is full.
5. **Cross-session campaign continuity:** At the end of the session (whether after 1 mission or 5 missions), the Host's `saves/` folder contains the complete, authentic campaign progression. `coop-server`'s `save_srv.rs` serves the newest committed `v<N>` bundle so the Guest starts the next play session right at Mission 3 with zero drift and `saves.solo-backup` still untouched.

---

## 5. Architectural Options, Trade-Offs & Kill Criteria

### Option A — Two-Stage Engine-First Story Sync with Stage-0-Gated Live Cash Mirror

- **Stage 0:** Ship a tiny, opt-in, strictly **read-only** telemetry probe (`LARP_COOP_STORY_PROBE=1`) and run 2 real story missions (including one intentional fail+retry and one fail+abandon) to log real build `1.0.2.1` behavior for save commits, checkpoint retries, objective blips, ally relationships, and `CashBalance` wallet hashes.
- **Stage 1:** Build the pure `StoryCoordinator` + additive story sync messages + friendly-blipped-NPC fix + generic verified objective mirroring (blipped entities + Stage-0-verified coord blips) + checkpoint-retry regroup prompt + full-vehicle roadside regroup fallback + authoritative completion (Stage-0-verified autosave commit + explicit Host confirm) + idempotent Guest live `GrantCash` mirror (strictly gated by Stage 0 verification and kill-switch `LARP_COOP_STORY_LIVE_REWARD=0`).
- **Pros:** Most complete co-op feel; Guest sees both live mission progress AND live wallet updates during back-to-back Mission 1 -> Mission 2 sessions; easy kill-switch downgrade to Option B.
- **Cons:** Touches `GrantCash` on the Guest client (requires careful Stage 0 + throwaway-save live validation of wallet hashes and inventory safety).

### Option B (Recommended for Beta.1 Candidate) — Two-Stage Engine-First Story Sync with Canonical Save-Only Rewards (Zero Live `GrantCash`)

- **Identical to Option A in every gameplay system** — same Stage 0 read-only probe, same `StoryCoordinator`, same friendly-blipped-NPC protection fix, same verified generic objective mirroring, same cutscene & checkpoint-retry regrouping, same full-vehicle roadside fallback, same reconnect replay, same authoritative completion confirmation, and **automatic post-mission Host save bundle refresh** on `coop-server` (`save_srv.rs`).
- **Single deliberate simplification:** Do **NOT** call `GrantCash` live inside the Guest's process during Beta.1. Instead, show the Guest a clean completion banner (`MISSION COMPLETE — HOST SAVE UPDATED`, optionally showing the read-only observed payout if verified) and let canonical campaign money, unlocks, and chapter progression transfer strictly through the Host's committed campaign save (`save_sync`).
- **Pros:**
  - **Zero** live inventory/memory mutation risk (`GrantCash` stays dormant until a post-Beta.1 polish pass if players even want live Guest wallet mirroring).
  - **Mathematically zero** chance of live-vs-save double-rewarding (Trap 3 cannot occur even if a Guest saves manually mid-session).
  - Faster, safer path to a rock-solid Beta.1 candidate; adding optional live `GrantCash` later is a clean 1-module additive toggle on top of the exact same `completion_id` ledger!
- **Cons:** Between Mission 1 and Mission 2 in the same continuous session, the Guest's own HUD wallet won't increase live until the next synced session launch (the Host's canonical wallet and shared campaign save DO update immediately).

### Option C (Rejected Anti-Pattern) — Dual-Client Mission Scripts or Story-Global Patching

- Running mission scripts on both PCs or patching internal story script globals to force Guest mission progression.
- **Why rejected:** Confirmed dead end by build `1.0.2.1` binary facts (compiled-out network script stubs, `~1,650` single-local-player branches) and industry precedents. High crash/soft-lock/save-corruption risk; fails Engine-First Priority Ladder immediately.

### Practical Comparison Matrix

| Decision Factor | Option A (Full + Live `GrantCash`) | Option B (Recommended for Beta.1 — Save-Only Rewards) | Option C (Dual Scripts / Global Patching) |
| --- | --- | --- | --- |
| **How native does it feel?** | Very high (live objectives, combat, regroup, live wallet bump) | Very high (identical mission play; canonical wallet syncs via Host save) | Broken (desyncs, double spawns, cutscene soft-locks) |
| **Could it break working `alpha.57` features?** | Low (isolated except Guest `GrantCash` call) | Very low (zero live inventory/script writes; strictly additive + 1 bug fix) | Very high (corrupts story scripts, switches, and saves) |
| **Holds up over `150-250 ms` ping & reconnects?** | Yes (reliable state + `completion_id` ledger) | Yes (reliable state + `completion_id` ledger) | No (script divergence under any latency) |
| **Double-reward safety** | High (guarded by idempotency ledger + kill-switch) | **Maximum** (structurally impossible — single canonical Host save) | None |
| **Generalizes cleanly to Mission 2+?** | Yes (100% generic) | Yes (100% generic) | No (breaks per mission script) |
| **How easy to undo?** | Clean feature flag + revert additive modules | Clean feature flag + revert additive modules | Hard (entangled with engine internals) |

### Explicit Kill Criteria

Abort or downgrade immediately (without reverting any `alpha.57` working systems) if ANY of the following occurs:

1. **Stage 0 Save-Commit Ambiguity Kill Criterion:** If live Stage 0 logs show that failing and abandoning a mission produces the exact same `v<N+1>` save commit as passing a mission (with no distinguishing native signal), **disable automatic autosave-based completion** and require explicit Host confirmation (`F1 -> Confirm Mission Complete`). Never guess victory.
2. **Stage 0 Static-Blip Noise Kill Criterion:** If enumerating non-entity blips captures ambient map icons (shops, side markers, radar clutter) that cannot be filtered cleanly with `0` false positives across 2 real missions, **do not ship static-blip enumeration**; ship Tier 2 (blipped mission entities) + Tier 3 (Host waypoint) only.
3. **Option A Live-Reward Kill Criterion:** If `CashBalance` shows inconsistent wallet item hashes across protagonists or `GrantCash` causes any crash, HUD glitch, or save mismatch during testing, **immediately stay on Option B** (canonical save-only rewards, zero live `GrantCash`).
4. **Stability & Pool Regression Kill Criterion:** Any crash during mission start/cutscene/retry/end, any `ped_pool`/`veh_pool` leak, any HUD quad overflow (`> 350` rects/frame), or any `saves.solo-backup` modification immediately halts rollout and fails the build.

---

## 6. Concrete File-by-File Implementation Proposal

Implementation is split into **two strictly gated stages** so no speculative native hash or unverified assumption ever enters production code.

### Stage 0 — Strictly Read-Only Live Observation Spike (Zero Gameplay Mutation)

Purpose: Capture empirical build `1.0.2.1` telemetry across **two real story missions** (start, objective beats, deliberate fail + checkpoint retry, deliberate fail + abandon, cutscene, completion, and continuing into Mission 2) while changing **zero** game state.

| File | Localized Change (Read-Only, Opt-In via Env Flag) |
| --- | --- |
| `crates/larp-coop-dll/src/native.rs` | Add verified read-only `GetBlipCoords = 0x6842_59fc_dfe3_ce68 @ 0x44b_e560` (already confirmed in build `1.0.2.1` disassembly). |
| `crates/larp-coop-dll/src/win/rt.rs` | Add strictly read-only, fail-closed wrappers (gated behind `LARP_COOP_STORY_PROBE=1`): `read_script_thread_count()`, `entity_blip_coords(entity)`, and read-only `probe_cash_balances()` (calling already-verified `GetLocalPlayerInventory` + `CashBalance` without ever calling `GrantCash`). |
| `crates/larp-coop-dll/src/win/game.rs` | When `LARP_COOP_STORY_PROBE=1`, log concise structured transitions only on change (`IN_MISSION`, `IN_CUTSCENE`, `fade`/`loading`, Host relocation `> 20 m`, blipped mission ped/vehicle counts + `rel_to_me` samples, `THREAD_HASH_COUNT`, and read-only cash balances). Zero mutations to entities, HUD, protocol, or saves. |
| `crates/coop-server/src/save_srv.rs` | Optional read-only save-digest watcher log when `LARP_COOP_STORY_PROBE=1` (logs when Host's `saves/` highest `v<N>` or digest changes and exact elapsed seconds since `IN_MISSION` dropped). |

**Exit Gate for Stage 0:** Inspect live probe logs from 2 real missions, confirm exact behavior for the 5 Stage-0 questions in §3.3, and record verified facts before starting Stage 1.

---

### Stage 1 — Production Beta.1 Story Subsystem (Clean Separation: Pure Logic vs. Thin FFI)

| Crate / File | Responsibility & Exact Scope | Pure Logic vs. FFI |
| --- | --- | --- |
| `crates/coop-proto/src/story.rs` *(new)* | Define compact, bounded story wire types (`StoryPhase`, `StoryObjective`, `StorySnapshot`, `StoryHostEvent`, `CompletionId`, `RewardLedger`, `MAX_STORY_OBJECTIVES = 4`) + deterministic encode/decode and unit tests. | **100% Pure** |
| `crates/coop-proto/src/lib.rs` | Add reliable story messages (`StorySnapshot`, `StoryHostSignal`) and feature bit (`feature::STORY_SYNC`) with strict bounds and protocol version hygiene. | **100% Pure** |
| `crates/coop-ipc/src/lib.rs` | Add compact `StoryStateSnapshot` slot (read by DLL HUD/blip layer) + Host->Client story event variants (`StoryObjectiveUpdate`, `StoryConfirmComplete`, `StorySaveCommitted`), keeping IPC version check strict. | **100% Pure** |
| `crates/coop-server/src/story.rs` *(new)* | Authoritative `StoryCoordinator` state machine: manages `mission_seq`, `attempt_seq`, `PendingOutcome` (never infers win on falling `IN_MISSION`), authoritative completion proof, bounded `applied_completions` anti-double-reward ledger, Host-disconnect fail-closed reset, and Guest reconnect snapshot generation. | **100% Pure** |
| `crates/coop-server/src/server.rs` | Own one `StoryCoordinator` per session; feed Host `PlayerState` flags + Host story events + `save_srv` digest notifications; broadcast reliable `StorySnapshot` on state change and replay immediately on Guest join/reconnect. | Thin Server Glue |
| `crates/coop-server/src/save_srv.rs` | Add read-only helper to poll/publish fresh committed Host `v<N>` digest (`pack_saves_dir`) on explicit Host publish or verified post-mission commit so Guests always fetch the newest completed mission bundle. | Thin OS/TCP I/O |
| `crates/coop-client/src/client.rs` | Relay Host story events/objective updates to server; write authoritative `StorySnapshot` into IPC; keep local idempotency set across reconnects so replayed completion packets never fire twice. | Thin Client Glue |
| `crates/larp-coop-dll/src/mission.rs` | Extend pure story logic: (1) checkpoint-retry relocation detector (`IN_MISSION` + fade + sudden Host jump -> `attempt_seq` hint / regroup prompt), (2) extended `GuestStoryPhase` (`HostInMission`, `HostInCutscene`, `CutsceneEndedRegroup`, `CheckpointRetryRegroup`, `MissionEndedNeutral`, `MissionConfirmedComplete`, `HostDisconnected`), (3) safe roadside fallback when Host mission vehicle has zero free seats, (4) client-side `CompletionLedger` idempotency guard. | **100% Pure** |
| `crates/larp-coop-dll/src/win/world.rs` | **Fix confirmed bug at lines `1444-1448`** (friendly blipped mission NPCs must be classified `mission_friendly = true`, never `MissionHostile`); collect verified blipped mission ped & blipped mission vehicle objective coords read-only (capped at `MAX_STORY_OBJECTIVES = 4`, zero extra pool scans). | Thin Engine FFI |
| `crates/larp-coop-dll/src/win/game.rs` | Publish Host verified objective coords & checkpoint/save hints to IPC; render Guest verified mission objective blips via existing `BlipAddForCoords`/`SetBlipCoords`/`RemoveBlip` (always cleaned up on `Idle`, `PendingOutcome`, or disconnect); wire full-vehicle roadside fallback in `evaluate_voluntary_regroup`; wire `F1` Host action `"Confirm Mission Complete / Publish Save"`. (Option A only, if explicitly chosen and Stage 0 passes: strictly ledger-guarded, kill-switchable Guest `GrantCash`.) | Thin Engine FFI |
| `crates/larp-coop-dll/src/hud.rs` & `crates/larp-coop-dll/src/menu.rs` | Render updated `GuestStoryPhase` cards inside the single top-center slot (strictly within `MAX_RECTS_PER_FRAME = 350`) + Host `F1` menu entry for explicit mission-complete / save-publish action when in `PendingOutcome` or post-mission. | **100% Pure** |
| `crates/coop-launcher/src/main.rs` | Show Host save revision status ("Host campaign save updated — sync before next session") and preserve existing one-click sync + automatic `saves.solo-backup` restore on exit. | Thin UI Glue |

---

## 7. Verification Plan (Offline Tests + Final Live Validation)

### 7.1 Offline Automated Tests (Zero Game Required)

All core invariants must be proven deterministically in automated tests before any live game launch:

1. **Pure Unit Tests (`coop-proto::story`, `coop-server::story`, `larp-coop-dll::mission`):**
   - **No inferred victory:** `IN_MISSION: 1 -> 0` transitions strictly to `PendingOutcome` (and back to `Idle` on timeout, Host death, save reload, restart, or Host disconnect) — **never** `ConfirmedComplete` and **never** issues a reward.
   - **No invented objectives:** Empty Host objective feed produces `0` Guest objective markers; stale objective markers clear immediately on `attempt_seq` bump, `PendingOutcome`, `Idle`, or disconnect.
   - **Friendly blipped NPC protection regression:** `is_mission && has_blip && rel_to_me <= 2 && !in_combat` classifies as `mission_friendly = true` (not `MissionHostile`), and Guest damage against that ped is rejected.
   - **Checkpoint retry handling:** Fade + Host relocation (`> 25 m`) while `IN_MISSION` holds increments `attempt_seq`, triggers `CheckpointRetryRegroup`, clears stale objective targets, and emits zero false completion or reward.
   - **Full-vehicle regroup fallback:** When Host's mission vehicle has zero free passenger seats, `evaluate_voluntary_regroup` lands the Guest cleanly on a clear roadside spot instead of looping or failing silently.
   - **Anti-double-reward ledger (all 4 traps):** Retries, duplicate `StorySnapshot` delivery, Guest disconnect/reconnect replay, consecutive Mission 1 -> Mission 2 payouts, and reloading a save whose digest already contains a claimed `completion_id` all produce **at most one** reward credit per completed mission (and zero on Host, zero on `$0` missions).
   - **Generalization across 2+ missions:** Sequential `mission_seq = 1` (paying mission, with retry + cutscene + confirm) followed immediately by `mission_seq = 2` (failed + abandoned -> zero win/reward -> restarted as `mission_seq = 3` -> `$0` story unlock -> confirmed) succeeds with clean state resets at every boundary.
2. **Simulated-Link End-to-End Tests (`crates/coop-client/tests/session_link.rs`):**
   - Add an offline 2-client + server story test exercising: Mission 1 start -> verified objective delivery -> mission enemy combat -> checkpoint retry -> cutscene -> Guest `10 s` link outage & reconnect (asserting active mission, objective, `attempt_seq`, and idempotent completion state recover with zero duplicates) -> authoritative completion -> Mission 2 start -> Mission 2 fail+exit (asserting zero victory & zero reward) -> Mission 2 completion -> authenticated `save_sync` round-trip confirming `saves.solo-backup` remains untouched.
3. **Full Offline Quality Gate:**
   - `cargo test --locked --offline --workspace --no-fail-fast`
   - `cargo clippy --locked --offline --workspace --all-targets -- -D warnings`
   - `python3 -I -m unittest discover -s qa -v`
   - Cross-platform Windows build & packaging checks + Zero-Leak audit.

### 7.2 Final Live In-Game Validation Checklist (2 Real Missions)

Run only after Stage 0 logs are verified and Stage 1 passes every offline test above:

1. **Pre-Launch Campaign Sync & Solo Safety:** Sync Host save to Guest in launcher -> verify `saves.solo-backup` exists and holds Guest's original solo save untouched -> both players load into the exact same chapter/location.
2. **Mission 1 — Start, Real Objectives & Friendly Protection:**
   - Host triggers Mission 1 natively -> Guest HUD switches to active mission state without freezing.
   - Verify Guest sees only real objective markers (blipped targets / verified objective / Host waypoint) and **never** sees a fabricated marker.
   - Guest damages a mirrored mission enemy -> enemy loses health / dies on Host.
   - Guest shoots near a friendly blipped story ally -> ally takes **zero** Guest damage and mission does not fail.
3. **Mission 1 — Deliberate Failure + Checkpoint Retry:**
   - Intentionally fail an objective and choose **Retry Checkpoint** on Host.
   - Confirm: **NO** victory banner, **NO** reward, old mirrored enemies clear cleanly, and Guest receives a safe `F1` regroup prompt back to Host's checkpoint spawn.
4. **Mission 1 — Cutscene & Full-Vehicle Regroup:**
   - Trigger a mid-mission cutscene on Host -> Guest stays free (`HOST IN CUTSCENE / FREE ROAM - WAIT`).
   - When cutscene ends -> Guest presses `F1` to regroup cleanly (either seating in an open passenger seat or landing safely beside the vehicle if all seats are taken by story NPCs).
5. **Mission 1 — Mid-Mission Disconnect & Reconnect:**
   - Disconnect Guest mid-mission, wait for timeout, reconnect -> confirm active mission state, objective marker, and mission enemies recover cleanly without duplicates or crashes.
6. **Mission 1 — Authoritative Completion & Zero Double-Reward:**
   - Complete Mission 1 genuinely on Host -> confirm authoritative completion state appears on Guest (never earlier when failing or aborting).
   - Disconnect/reconnect Guest once after completion -> confirm completion/reward is **never** applied a second time.
7. **Mission 2 — Seamless Generalization in the Same Live Session:**
   - Without restarting the game, drive/walk to a **second, different story mission** unlocked on the Host.
   - Start Mission 2 natively -> verify fresh mission tracking, real objective markers, cutscene/regroup behavior, and clean completion using the exact same generic pipeline.
8. **Post-Session Save Sync & Solo Restore Verification:**
   - Exit game -> verify Host's latest `v<N>` campaign save contains both Mission 1 and Mission 2 completed -> sync to Guest -> verify Guest loads into post-Mission-2 state -> run Restore Solo Save -> verify Guest's original solo save restores byte-for-byte with zero loss.

---

## Decision Requested Before Code Edits

Please confirm which option to proceed with:

1. **Option B (Recommended for Beta.1):** Run **Stage 0** (strictly read-only live probe across 2 real missions) -> implement **Stage 1** with full authoritative mission lifecycle, friendly-blipped-NPC fix, generic verified objective mirroring, checkpoint-retry & full-vehicle regrouping, reconnect recovery, authoritative completion, and **canonical save-only rewards** (zero live `GrantCash` mutation; mathematically zero double-reward risk).
2. **Option A:** Same Stage 0 + Stage 1, plus **optional Stage-0-gated live Guest `GrantCash` mirroring** (protected by the `completion_id` idempotency ledger and an instant kill-switch back to Option B).
