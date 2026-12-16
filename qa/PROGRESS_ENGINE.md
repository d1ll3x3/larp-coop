# Global-Active Engine, Wildlife & Co-op Mission Progress Checkpoint (`global-active`, base `4970f81`)

> **Worktree:** `.local-global` (`global-active` branch, base `4970f81` — includes all verified `2.0.0-beta.4.3` RC3 fixes).
> **Scope Boundary:** Exclusively `larp-coop-dll`, `coop-launcher`, Python QA (`qa/`), and packaging (packaging intentionally deferred until integration with World's `Wire v30`). `coop-proto`, `coop-server`, and `coop-client` remain untouched by Engine; **`coop-ipc` v28 (`LARPC28`, `309,952` B) remains strictly unchanged**.
> **RC3 Status (`.local-beta4`):** Sealed (`2.0.0-beta.4.3`, `PACKAGE: OK`, `WINE: PASS` 499/499, `9/9` SHA-256 OK, Zero-Leak clean) and untouched since closure.
> **Current Resumption Point:** **ENGINE PHASE COMPLETE & VERIFIED OFFLINE** — ready for joint integration & packaging once World completes `Wire v30` (`coop-server` + `coop-client`) and publishes `qa/MISSION_GUEST_AUDIT.md`.

---

## 1. Binary-Verified Audit & Implementation Summary

### 1.1 Animal / Wildlife Sync (`!IsPedHuman`) — Build `1.0.2.1` Decompilation Proof
| Primitive / Site | Verified RVA / Address | Binary Finding on Non-Human Peds (`!IsPedHuman`) | Implementation |
|---|---|---|---|
| `Native::IsPedHuman` | `0x4bd_0a10` (`FUN_142144d20` -> `FUN_144ead9e0` -> `FUN_144ead9f0`) | Reads `species_hash = *(u32*)(*(usize*)(ped + 0x20) + 0x264)`. Human iff `0xf6a70676 (-0x958f98a) || 0`; every other non-zero species hash is an animal. | Authoritative runtime classifier on both Owner (`scan_owner_world`) and Mirror (`step_mirror_peds`). |
| `Site::CreatePed` + `Site::PickOutfit` | `0x3b6_a750` (`FUN_14075f0e0` -> `FUN_1423639a0` -> `FUN_140dc3f60`) | Non-MetaPed models (`(*(u8*)(model_info + 0x99) & 7) != 6`) safely use fallback outfit `DAT_14aaeb6ec`; `FUN_140dc3f60` creates humans and animals alike. | Reused via existing `rt::make_person`; `rt::dress` exits cleanly on `NoMetaPed`. |
| `Site::RandomVariation`, `Site::DestroyPed`, `SetBlockingOfNonTemporaryEvents`, `SetPedKeepTask`, `SetPedFleeAttributes` | `0x128_ac60`, `0x124_ce40`, `0x4bd_5cb0`, `0x4bd_95e0`, `0x4bd_8d60` | All null-check entity and control components. | Safe on animals (`SetEntityHealth` stays guarded by `rt::can_set_ped_health`). |
| `SetPedLawBehaviour` | `0x3e9_0cc0` (`FUN_143e95f80`) | Calls `FUN_1407a9710` on `FUN_144e59150` return value **without a null check**. | **Strictly skipped when `!is_human`** (along with `SetDriverAggressiveness`, `SetPedConfigFlag(294)`, `SetPedIntoVehicle`, `SetPedCanBeKnockedOffVehicle`, weapons, and `TaskCombatPed`). |
| `Native::GetBlipCoords` | `0x6842_59fc_dfe3_ce68 @ 0x44b_e560` (`FUN_145e53670`) | Null-checks `FUN_1415446d0(blip)` before reading `[f32; 3]` via vtable `+0x28`. | Added to `native.rs` (`NATIVES.len() == 317`), read-only blipped mission entity coordinate lookup. |

**Animal Policies Implemented (`pool.rs`, `full_pop.rs`, `win/world.rs`):**
- **Kill-switch:** `LARP_COOP_SYNC_ANIMALS=0` restores RC2/RC3 local-animal preservation (`animal_keep`) with zero risk; enabled by default.
- **Physical ceilings (`should_allow_animal_materialization`):** Strictly capped at `MAX_MIRROR_ANIMALS = 16`, blocked at `PED_POOL >= 65%` (`ANIMAL_PED_POOL_MAX_PCT`) or allocator pressure; Owner assigns priority `6` (lowest ambient tier) so humans, seated occupants, police, and mission NPCs always win tight slots.
- **Wire v30 `pop_pflag::NON_HUMAN` (`1 << 8`) auto-handshake:** `non_human_flag_if_supported(is_human, pop_pflag::KNOWN)` automatically emits bit `8` now that World widened `pop_pflag::KNOWN` to `0x01ff` in `coop-proto/src/lib.rs`, allowing Mirror to enforce `MAX_MIRROR_ANIMALS` *before* loading cold animal models (with native `IsPedHuman` post-spawn verification as defense-in-depth).
- **Medium-aware locomotion (`classify_animal_locomotion`, `animal_kinematic_step`):** Grounded wildlife uses native `TaskGoStraightToCoord` / `TaskStandStill`; flying birds (`IsEntityInAir`) and aquatic wildlife (`GetEntitySubmergedLevel >= 0.35` or vertical delta `>= 0.40 m` with `|vz| >= 0.4 m/s`) use bounded 3D coordinate/velocity tracking (`<= 25 m/s`, warp `> 22 m`) so they never snap to ground.
- **Duplicate cleanup (`pool.rs::can_sweep_ambient_ped_for_mode`):** When Owner is syncing animals (`synced_animals_active == true`), Mirror's ambient sweeper clears unowned local duplicate wildlife while keeping RC2/RC3 preservation intact whenever animal sync is off.

### 1.2 Option A Global Active Entities: Pre-Warming, Safe Adoption & Honest Presence (`full_pop.rs`, `win/world.rs`, `coop-launcher/src/ipc_watch.rs`)
- **Foreign anticipatory vehicle pre-warming (`select_foreign_prewarm_models`, `step_foreign_vehicle_preloader`):** While local role is `Solo` or `Owner` under `PopProfile::Full`, approaching foreign global vehicles projected by `coop-client` into Layer 2 `RemotePopSnapshot` (`<= 450 m`) pre-warm models via `ModelPreloadPlanner` (`<= 2` warm holds, respecting `MAX_INFLIGHT_MODELS = 2`, allocator fragmentation, and cutscenes) with **zero physical entity spawns** while `Solo`/`Owner`.
- **Safe `Solo -> Mirror` convergence (`MigrationController::observe_role` -> `RoleTransitionAction::BeginSoloToMirrorGrace`):** First observed role initializes cleanly (`None`); subsequent `Solo -> Mirror` transitions clear stale Solo owner-ID tables (preventing cross-cluster `net_id` aliasing) while opening the `2,500 ms` spatial `(model, <= 8 m)` in-place adoption grace window so overlapping traffic/peds adopt cleanly without duplication.
- **Honest Local vs. Synced presence separation (`PopPresenceBreakdown::for_role`, `WorldTelemetry.presence`, `coop-launcher::ipc_watch::pop_telemetry_line`):**
  - `Solo`: reports `peds_live = 0, vehs_live = 0` (`Pop: Local native (0 synced)` or `Pop: Local native (0 synced · Global IPC Xp/Yv ready)`) so local native entities or Layer 2 global pre-warm slots are NEVER reported as synced or failed-pending mirrors.
  - `Owner`: explicitly labeled `Owner · Local Pub` with `synced_*_live == 0` in `PopPresenceBreakdown`.
  - `Mirror`: explicitly reports materialized remote counts + `animals_synced_live` + `animals_preserved_last_pass` in `full_pop (mirror-qual): ... preload(... foreign=N ...) ... guard(... animal_sync=A animal_keep=K)`.
- **Wire v30 launcher compatibility (`crates/coop-launcher/src/bot.rs`):** Handled `UnreliableMsg::PopGlobalPage` and `UnreliableMsg::PopGlobalDelta` cleanly so `coop-launcher` builds and passes tests directly on World's `Wire v30` `coop-proto`.

### 1.3 Co-op Missions — Complete Blocker Inventory & Safe Generalization for All 2–4 Participants
| ID | Blocker Audited | Category | Resolution in `.local-global` |
|---|---|---|---|
| **M1** | `select_current_host` (`mission.rs`) follows canonical `Primary > Secondary > Any` story/save priority and ignores `Any` `IN_MISSION`. | Story Leadership vs. Persistence | **Kept `select_current_host` strictly aligned with `STORY_CONTRACT.md` canonical save/story ownership**, and added **`select_active_mission_leader`** so ANY fresh participant (`Primary`, `Secondary`, or `3rd/4th Extra`) running `IN_MISSION` is recognized as the live mission leader for all idle teammates without stealing canonical save authority. |
| **M2** | `GuestStoryGuide::step_with_contract` returned `None` immediately when `snap.is_host(local_id)` even if `StoryPhase::Idle` while Secondary/Extra ran a mission. | Story / Cutscene Guidance | **Fixed in `mission.rs`:** When `snap.is_host(local_id) && snap.story_phase() == StoryPhase::Idle && !local_story.busy()` and a remote teammate is active in a mission, falls through to `self.step(...)` so Primary receives full mission/cutscene/regroup HUD guidance alongside Secondary and Extra teammates. |
| **M3** | Dual simultaneous local missions (`local_story.in_mission && remote_in_mission`) went undetected. | Dual-Script / Scene Safety | **Added `detect_dual_mission_conflict`** (`mission.rs`) + edge-triggered logging in `win/game.rs`, while preserving 100% of existing local safety guards (`role_switch_gate`, `dedup_allowed`, `hard_cutscene`, wardrobe mission block). |
| **M4** | `evaluate_voluntary_regroup` + `pick_clear_regroup_spot` placed every regrouping guest onto `candidate_spots[0]`, stacking 3–4 teammates. | 2–4 Player Regroup | **Added `participant_regroup_slot` + `pick_clear_regroup_spot_for_slot`** (`mission.rs`, `win/game.rs`): deterministic non-overlapping landing slots (`0, 1, 2, ...`) across 2–4 players (`slot 0` preserved for 2-player sessions), and F1 regroup automatically targets an active mission leader (`Secondary`/`Any`) when the canonical host is idle in free roam. |
| **M5** | Mirror spatial adoption gated mission entities on `c.in_mission && is_mission`; read-only `GetBlipCoords` was not yet wired. | Mission Entities & Verified Objectives | **Fixed in `win/world.rs` + `mission.rs`:** Mirror adopts overlapping `is_mission` vehicles/peds even when the assisting teammate has `c.in_mission == false`; wired build-verified `Native::GetBlipCoords` (`read_entity_blip_pos`) + `select_verified_mission_objective` (strictly explicit contract > blipped mission vehicle > hostile > ally; rejects zero/NaN/out-of-bounds coords; never invents coordinates; exposed via `WorldTelemetry.verified_mission_obj` and `StoryProbeWorldSummary.verified_obj_active`). |
| **M6** | Local Phone, Melee, Cutscene hold, `CMD_SET_CHARACTER` mission block, and `WardrobeSafetyGate` mission block. | Controls / Scenes / Safety | **Audited & KEPT INTACT:** Zero guards removed blindly; RC3 native protagonist Phone & Melee preservation unchanged. |
| **M7** | Campaign save sync (`save_sync.rs`, `mod_files.rs`) and `saves.solo-backup`. | Persistence | **Audited & KEPT INVARIANT:** Zero live campaign save writes; offline host save sync stays separate from live multi-participant missions. |

---

## 2. Protocol Coordination Status with World (`Wire v30`, `IPC v28` Unchanged)

| Coordination Item | Status | Notes |
|---|---|---|
| `pop_pflag::NON_HUMAN = 1 << 8` (`KNOWN = 0x01ff`) | **LANDED & ACTIVE** | World added `NON_HUMAN` in `coop-proto/src/lib.rs:417`; DLL's `non_human_flag_if_supported` emits and reads it automatically with zero IPC v28 layout change. |
| Layer 2 Global IPC projection (`<= 450 m` foreign entities while `Solo`/`Owner`) | **READY IN DLL / IN PROGRESS IN WORLD** | `win/world.rs::step_foreign_vehicle_preloader` consumes `RemotePopSnapshot` while `Solo`/`Owner`; launcher labels it `Global IPC Xp/Yv ready`. |
| `<ipc>.global.json` sidecar display in `coop-launcher` | **OPTIONAL AT INTEGRATION** | Can be surfaced cleanly in launcher telemetry once World freezes the `<ipc>.global.json` schema. |
| `StoryCoordinator` non-Primary `host_id` / `StoryCmd` extension (`coop-server/src/story.rs`) | **PENDING WORLD AUDIT (`qa/MISSION_GUEST_AUDIT.md`)** | DLL already supports non-Primary live mission guidance/regroup without breaking `STORY_CONTRACT.md`; full F1 `ConfirmComplete`/`ConfirmRetry`/`SetObjective` for Secondary/Extra runners waits on World's contract-change sign-off. |
| `ZoneAuthority` `IN_MISSION` priority for `Any` (`coop-server/src/zones.rs`) | **PENDING WORLD** | Needed so a `3rd/4th Extra` running a mission holds cell ownership over idle free-roam teammates so their mission NPCs/vehicles mirror to the whole party. |
| Automatic verified blipped objective relay (`StorySnapshot::objective_pos`) | **OPTIONAL (`Wire v30`)** | DLL already captures verified `WorldTelemetry.verified_mission_obj` without inventing coords; relaying to guests via `StorySnapshot` is ready once World adds the optional wire path. |

---

## 3. Offline Verification Evidence (`--locked --offline`, `CARGO_INCREMENTAL=0`, `CARGO_BUILD_JOBS=2`)

| Check | Result | Details |
|---|---|---|
| `cargo test -p larp-coop-dll` (Linux) | **PASS — 399 / 399** | `381` lib unit tests + `18` integration tests (`ambient_audit` 4, `full_pop_engine` 6, `phase4` 3, `wardrobe_flow` 5); **0 failures**. All RC3 regression tests (`hud`, `menu`, `veh_damage`, `party`, `walk`, `vehicle`, `wardrobe`) pass unchanged. |
| `cargo test -p coop-launcher` (Linux) | **PASS — 79 / 79** (`1` ignored local-save fixture) | Includes `pop_telemetry_separates_solo_local_owner_pub_and_mirror_synced_presence` and `e2e_real_server_and_client_record_replay_lcrbot06_and_legacy_fallback`. |
| `cargo test -p coop-ipc` (Linux) | **PASS — 13 / 13** | Confirms `LARPC28` / `309,952` B IPC v28 layout strictly untouched. |
| `cargo clippy -p larp-coop-dll -p coop-launcher --all-targets --no-deps -- -D warnings` (Linux) | **PASS — 0 warnings** | Clean across unit tests & integration suites. |
| `cargo clippy --target x86_64-pc-windows-msvc -p larp-coop-dll -p coop-launcher --all-targets --no-deps -- -D warnings` (Windows MSVC) | **PASS — 0 warnings** | Full Windows `win/world.rs`, `win/game.rs`, `win/rt.rs`, and Windows launcher targets verified cleanly. |
| Offline Python QA (`qa/test_log_digest.py`, `test_anim_coverage_qa.py`, `test_one_game.py`, `test_run_free_roam_bot.py`, `test_full_pop_replay.py`) | **PASS — 73 / 73** (`3` skipped needing built `coop-client`/`coop-server` binaries) | Includes new `log_digest.py` extraction of `full_pop (mirror-qual):` (`foreign=`, `animal_sync=`, `animal_keep=`) and `story: dual local mission active`. |
| Zero-Leak Audit across all modified Engine/Launcher/QA files | **CLEAN** | Zero host paths, user identifiers, IPs, secrets, or proprietary strings leaked. |

---

## 4. What Is Verified Offline vs. Requires Live Game Verification (After Joint Integration)

- **Verified offline (deterministic + Windows MSVC compiled):**
  - Build `1.0.2.1` decompilation proofs for `IsPedHuman`, `CreatePed`/`PickOutfit`, `SetPedLawBehaviour` non-null risk, and `GetBlipCoords`.
  - Animal materialization cap (`<= 16`), pool ceiling (`< 65%`), kill-switch, grounded vs. 3D air/water locomotion math, and `NON_HUMAN` wire-flag handshake.
  - Option A foreign pre-warm ranking (`<= 450 m`, `<= 2` holds), `Solo -> Mirror` adoption grace, and strict `Solo` / `Owner` / `Mirror` presence separation in DLL, launcher, and `log_digest.py`.
  - 2–4 player mission leader resolution (`Primary`, `Secondary`, `Extra`), Primary receiving guidance when Secondary/Extra runs a mission, dual-mission conflict detection with intact guards, distinct multi-slot regroup coordinates, and verified blipped objective prioritization with zero invented coordinates.
  - Full RC3 non-regression (HUD text/rect budget, stationary/boat collision alignment, single mechanical health authority, downed/respawn latch, safe Extra NPC remote representation).
- **Requires live in-game verification once integrated & packaged with World's `Wire v30`:**
  - Visual smoothness of real flying birds and underwater fish/sharks under `Kinematic3D` vs. grounded dogs/wildlife under `GroundedTask`.
  - Zero-pop-in convergence when two players separated by `> 1 km` drive toward each other under `Wire v30` Layer-2 pre-warming (`foreign=` pre-warm hits -> `BeginSoloToMirrorGrace`).
  - Real 3–4 player story mission run launched by Secondary or 3rd Extra confirming mission enemy/vehicle adoption, distinct regroup landing spots, native Phone & melee responsiveness, and zero save mutations.

---

## 5. Modified Files in Engine Scope (`.local-global`, No Commits / No Packaging Yet)

- `crates/larp-coop-dll/src/native.rs` (`GetBlipCoords = 0x6842_59fc_dfe3_ce68 @ 0x44b_e560`, `NATIVES` count `317`)
- `crates/larp-coop-dll/src/pool.rs` (`can_sweep_ambient_ped_for_mode`)
- `crates/larp-coop-dll/src/full_pop.rs` (`BeginSoloToMirrorGrace`, `POP_PFLAG_NON_HUMAN_BIT`, `non_human_flag_if_supported`, animal materialization/locomotion policies, `select_foreign_prewarm_models`, `PopPresenceBreakdown`, `DensePopMetrics` animal/foreign counters)
- `crates/larp-coop-dll/src/mission.rs` (`select_active_mission_leader`, `detect_dual_mission_conflict`, `participant_regroup_slot`, `pick_clear_regroup_spot_for_slot`, `GuestStoryGuide` Idle-host fallthrough, `MissionObjectiveCandidate` & `select_verified_mission_objective`)
- `crates/larp-coop-dll/src/win/world.rs` (Owner/Mirror animal sync + kill-switch + `SetPedLawBehaviour`/human-only guards + 3D air/water locomotion, `step_foreign_vehicle_preloader`, `BeginSoloToMirrorGrace`, `PopPresenceBreakdown`, free-roam guest mission-entity spatial adoption, read-only `read_entity_blip_pos`)
- `crates/larp-coop-dll/src/win/game.rs` (edge-logged dual-mission conflict diagnostic + slot-rotated `pick_clear_regroup_spot_for_slot`)
- `crates/coop-launcher/src/ipc_watch.rs` (honest `Solo · Local native (0 synced)` / `Global IPC ready` / `Owner · Local Pub` / `Mirror` telemetry separation)
- `crates/coop-launcher/src/bot.rs` (`Wire v30` `PopGlobalPage` / `PopGlobalDelta` match arm)
- `qa/log_digest.py`, `qa/test_log_digest.py` (`mirror_qual`, `animal_sync_last`, `animal_keep_last`, `foreign_prewarm_last`, `dual_mission_events`)
- `qa/PROGRESS_ENGINE.md` (this checkpoint)
