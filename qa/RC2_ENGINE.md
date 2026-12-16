# RC2 Engine Hardening & Phase-2 Audit (`larp-coop-dll`, `2.0.0-beta.4`)

This document records the binary-verified root causes, localized fixes, lock/lifecycle audits, 23-layer outfit hardening, and the read-only architectural proposal for separating protagonist identity from NPC appearance following the RC1 live incident.

Protocol versions (`Wire v29`, `IPC v28`) and crate versions (`2.0.0-beta.4`) remain unchanged. No game save files or persistence formats were modified.

---

## 1. Verified RC1 Crash Signatures & Localized Fixes

All three RC1 crash signatures were correlated against build `1.0.2.1` machine code and decompilation before editing code.

| # | Exception & Engine Offset | Native / Call Path | Verified Root Cause (Build `1.0.2.1`) | Localized Fix |
|---|---|---|---|---|
| 1 | `0xc0000005` (`read +0x650`, `rax = 0`) at `+0x2146676` | `IsPedGettingIntoAVehicle` (`+0x4bf5b70`), `GetVehiclePedIsEntering` (`+0x4bf4fc0`) -> `+0x2146630` | `+0x2146630` resolves the ped's extensible record via `Site::PedFromNumber` (`+0x4da10f0`) and dereferences `[rax + 0x650]` (primary task tree) without a null check. Newly spawned stand-ins can briefly return null. | Pure guard `shield::can_query_ped_vehicle_entry` + centralized fail-closed check in `win/rt.rs::call` (`ped_vehicle_entry_query_safe`) covering both natives across the entire DLL. |
| 2 | `0xc0000005` (`read +0x20`, `rax = 0`) at `+0x1a44954` (observed on both host and peer) | `SetEntityHealth` (`+0x3c13be0`) -> `+0x4befae0` -> `+0x1a448f0` (and `+0x191d9b0`) from `win/world.rs::drive_mirror_ped` | Ambient peds do not allocate ECS Component `0x15` (`PedHealthComp`, `0x504_9640`) until damaged. `SetEntityHealth` attempts dynamic attachment (`+0x52a0c0`); if the ped is deleting (`+0xb0 & 1` or `PedDestroyComp +0x10 & 2`) or rejects component `0x15`, attachment returns early and `+0x1a448f0` dereferences `[0 + 0x20]` (and `*(inner + 0x68)`) with no null check. `+0x4befae0` also reads `[PedDestroyComp + 0x2b]` unchecked. | Verified `Site::PedHealthComp` (`0x504_9640`) and deleting flags in `layout.rs`; pure guard `shield::can_set_ped_health`; centralized ped guard in `win/rt.rs::call(SetEntityHealth)`; reject deleting/pending entities during `Owner -> Mirror` adoption in `win/world.rs`; require existing valid `PedHealthComp` (`require_existing_comp = true`) for untouched mirror health reconciliation (`!by_me`) and dormant ped recycling. |
| 3 | `0x80000003` (`EXCEPTION_BREAKPOINT` / `int3`) at `+0xcb5a5b` | `SetEntityAsMissionEntity` (`+0x3c12f00` -> `+0x1852bb0` -> `+0xcb5900`) and `Site::AddToWorld` (`+0xcb5900`) | Both paths allocate `0x78`-byte entries from `CScriptEntityExtension` pool `DAT_147bc4fd8` (`SCRIPT_ENTITY_EXT_POOL = 0x7bc_4fd8`). Exhausting its free list (`(_free as u32) == 0x1fffe`) executes `int3`. `sweep_ambient` and `sweep_owner_surplus` needlessly called `SetEntityAsMissionEntity` on every swept ambient entity right before `rt::destroy_checked` (neither `Site::Destroy` nor `Site::DestroyPed` checks mission status), and `Full` mirrors pinned entities without checking `DAT_147bc4fd8` headroom. | Read-only `script_entity_ext_pool_usage()` (`Pool::sane_for_script_entity_ext` + `has_free_slot`); removed all 5 redundant `SetEntityAsMissionEntity` calls in `sweep_ambient` / `sweep_owner_surplus`; added `SCRIPT_EXT_RESERVE_MIRROR` (`48`) gate on mirror adoptions/spawns; added `SCRIPT_EXT_RESERVE_CRITICAL` (`8`) + hard `!free_ok` gate in `rt::call(SetEntityAsMissionEntity)` (preserving net-zero mission ownership handoff for already-mission entities) and `rt::make_person`; added mission release before destroying stand-ins and rejected switch peds. |

### Lock Non-Recursion & Post-Release Destroy Safety Audit

- **`SCRIPT_LOCK` non-recursion (`win/rt.rs::locked`):**
  - Build `1.0.2.1`'s `LockEnter` (`+0x4b40`) / `LockLeave` (`+0x4d9dab0`) is a thread-ID re-entrant mutex (`+0x10` counter).
  - Even so, `win/rt.rs::locked` now tracks thread-local `SCRIPT_DEPTH` and acquires/releases `SCRIPT_LOCK` **only on the outermost entry (`prev == 0`)** via an RAII `Drop` guard. Nested helpers invoked inside `tick_inner()` perform zero recursive `LockEnter`/`LockLeave` FFI calls and remain balanced on early returns.
  - None of the central guards inside `win/rt.rs::call` invoke `rt::call` recursively (`ped_vehicle_entry_query_safe`, `ped_health_guard_if_ped`, `script_entity_ext_pool_usage`, and `is_entity_already_mission` perform read-only memory/ECS queries only).
- **`release_mission_entity` followed by `destroy` stale-reference prevention:**
  - Decompilation of `SetEntityAsNoLongerNeeded` (`+0x1556ab0 -> +0x1556b00 -> +0x5253d10`) confirms it detaches and returns the `CScriptEntityExtension` slot to `DAT_147bc4fd8` and zeroes only the caller's stack handle copy.
  - To prevent any stale-pointer or double-destroy race if an entity vanishes, recycles, or enters deletion synchronously during release, all ped/vehicle release-and-destroy sites (`win/game.rs::release_and_destroy_ped` for `Avatar::remove`, `SwitchWorld::spawn_ped`, and `SwitchWorld::destroy_ped`; `win/world.rs::poll_next_destroy`) validate live record identity **both before and after** `release_mission_entity(id)` through the pure unit-tested gate `shield::can_destroy_after_release` before calling `rt::destroy_checked`.

---

## 2. Secondary Protagonist 23/24 MetaPed Layer Hardening

### Root Cause of `46/53` and `46/54` Clipping
- Build `1.0.2.1` enforces a hard cap of `MAX_PED_LAYERS = 24` layers per ped (`+0x2778520` silently refuses additions when `layers > 23`). Our DLL retains `LAYER_HEADROOM = 1`, keeping the strict ceiling at **23/24 layers** (never raised).
- Customized protagonists carry a kind-3 mutable wardrobe outfit (`OutfitProbe::Layered`, returning named outfit `0`), so stand-ins spawn with `PickOutfit(NULL)` (a random preset). For the primary protagonist, `PickOutfit` commonly shares `~31/36` items (needing only `5` layers -> `6/24`). For the secondary protagonist (`0x6b13b6b43f959856`), `PickOutfit` shared only `24/53..55` items, leaving `29–31` differing items.
- Layering 1 item per layer hit the `23/24` ceiling after `22` additions (`24 + 22 = 46`), dropping the last `7–9` high-hash items, locking the stand-in at `23/24` layers on future outfit changes, and previously logging a misleading `outfit verified 46/54 items (23 layers)`.

### Hardening Implemented (Without Raising `MAX_PED_LAYERS`)
1. **Honest verification status (`outfit::VerifyOutcome`):** `Verified` is returned and logged **only** when every distinct non-zero remote item is present in the right palette (`missing == 0 && wrong_colour == 0`). Incomplete read-backs report explicit `CappedIncomplete`, `CappedRecheckScheduled`, `RetryScheduled`, or `IncompleteExhausted` states with exact `missing`, `wrong_colour`, and `unapplicable` counts.
2. **Read-only applicability filtering & visual prioritization (`rt::probe_outfit_item_kinds` + `outfit::prioritize_missing`):**
   - Uses already-verified read-only lookups (`Site::ModelSex`, `Site::ItemHandlePalette`, `Site::ItemHandle`) before budgeting.
   - Drops unapplicable items (`handle.outfit == 0`) up front so they never consume any of the 22 layer slots or trigger futile retries.
   - Orders applicable missing items by visual impact instead of raw hash order: completely absent single drawables with palettes (outer garments/hair/footwear) -> absent plain drawables -> absent composites -> already-worn items differing only in palette colour.
3. **Bounded safe retry without cap bypass:**
   - When `layer_budget(layers) > 0` and applicable items remain, at most `MAX_PASSES = 2` passes run separated by `RETRY_COOLDOWN_MS = 1500 ms`.
   - When an applied pass reaches `23/24` layers (`layer_budget == 0`), **zero** extra `ApplyOutfit` calls are issued; at most `MAX_CAPPED_RECHECKS = 1` read-only settle re-check runs after `CAPPED_RECHECK_MS = 2000 ms`, then settles cleanly in `CappedIncomplete`. Subsequent hashes arriving while already at `23/24` settle immediately in `CappedIncomplete` with zero `ApplyOutfit` churn.

### Remaining Ceiling & Future Option (Deferred)
- Within the incremental 1-item-per-layer API, a stand-in whose random `PickOutfit` base differs by `> 22` applicable items still cannot exceed `23/24` layers.
- Build `1.0.2.1` decompilation identified the engine's own single-layer mutable outfit composer (`+0x1ad8d40` / `+0x1d8e120` / `+0x27993d0` / `+0x27782f0`), which composes all 55+ `(item, palette)` entries into `1/24` layers (matching the in-game wardrobe). This remains deferred for a dedicated approved phase.

---

## 3. Architectural Proposal: Separating Protagonist Identity from NPC Appearance (Audit Only — No Code/Persistence Changes)

### Verified Build `1.0.2.1` Engine Boundaries
1. **No `SET_PLAYER_MODEL` native:** Neither legacy model-swap native hash exists in build `1.0.2.1`; `CreatePed` (`+0x3b6a750`) is only invoked through normal ped spawning.
2. **Protagonist identity & Phone (`CurrentProtagonistKey` `+0x5cd08e0` -> `+0x1029fa0` -> `+0x4e23c00`):** Protagonist status lives in ECS component slot `0x30` on the real story protagonist ped entity (referencing the protagonist pool `DAT_14a9ec8f0`). A newly spawned NPC ped has no slot `0x30`, causing `CurrentProtagonistKey() == 0` and breaking phone/Contacts scripts (currently mitigated by restoring the story protagonist in `win/game.rs`'s phone guard).
3. **Cash & Weapon Wheel (`GetLocalPlayerInventory` `+0x2ede700` -> `GetPedInventoryComp` `+0x4dd470`):** Money and weapons belong to the `CInventoryComponent` attached to the active player ped (`DAT_14ab56e38`). Swapping to a fresh NPC via `CHANGE_PLAYER_PED` gives an empty inventory (`CashBalance == 0`) while the real wallet stays on the parked protagonist.
4. **Excluded Approaches (Kill Criteria):**
   - *Private ECS slot `0x30` transplantation onto arbitrary NPC peds:* high risk of skeleton/script/save corruption.
   - *Invisible real protagonist with an attached NPC visual puppet:* breaks first-person camera, vehicle boarding/seats, melee/aim IK, cover, ladders, and ragdoll physics.

### Recommended Engine-First Design (Zero Save-File Modifications)
- **Authoritative Identity Layer (Primary / Secondary Story Ped):**
  - Keep the real story protagonist ped (`SwitchProtagonist` `+0x284aa10` + `CHANGE_PLAYER_PED`) as the authoritative local gameplay identity (phone, contacts, wallet, weapon wheel, story missions) without modifying save files.
- **Decoupled Co-op Appearance Profile (External Local Config, Never Inside Saves):**
  - Store an optional per-role co-op appearance profile beside the launcher/IPC runtime config (never touching game saves): `{ role_identity, appearance_mode (protagonist_wardrobe | npc_model), custom_model, outfit_items[] }`.
- **Two Clean Appearance Modes:**
  1. **Protagonist Body + Persistent Wardrobe/Hair (100% Native Phone/Money/Weapons):** Keep controlling the real Primary/Secondary ped at all times; re-apply the saved co-op `(item, palette)` snapshot on spawn/respawn/rejoin using the single-layer outfit composer (deferred Phase 2A). Zero save writes, zero phone interruption.
  2. **Full NPC Model Disguise with Preserved Wallet & Phone Handoff:** Keep the real story protagonist parked safely as the authoritative backing entity (`orig_id`):
     - *Money/Wallet:* read the parked protagonist's live balance via verified `Site::CashBalance` (`+0xb1ef00`) and mirror it onto the NPC ped's inventory via native `Site::GrantCash` (`+0x1bdfab0`), reconciling net delta back to the protagonist before restoring (in-session memory only; save files untouched).
     - *Phone:* instead of permanently discarding the NPC when the player pulls out the phone, enter a temporary **Phone-Suspend** state (restore `orig_id` while the phone interaction is active, then seamlessly re-apply the exact NPC model + saved co-op outfit/hair when the phone closes).
     - *Deaths / Respawns / Missions:* automatically re-apply the external co-op appearance profile once free-roam settles after respawn or mission end.

---

## 4. Offline Verification Summary (`CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 --locked --offline`)

### RC2 Crash & Outfit Hardening Baseline
- `cargo test --locked --offline -p larp-coop-dll`: **364 passed, 0 failed** (`351` unit tests + `4` `ambient_audit` + `6` `full_pop_engine` + `3` `phase4`).
- `cargo clippy --locked --offline -p larp-coop-dll --all-targets -- -D warnings` (Linux): **0 warnings, 0 errors**.
- `cargo clippy --locked --offline --target x86_64-pc-windows-msvc -p larp-coop-dll --tests -- -D warnings` (Windows MSVC): **0 warnings, 0 errors**.

---

## 5. Opt-In Local Co-op Persistent Wardrobe (Clothing & Hair)

### Architecture & Hard Safety Guarantees
- **Separate sidecar file (zero game save / inventory / cash writes):** Saved looks are persisted in `larp-coop-wardrobe.txt` beside the active IPC file (`coop_ipc::wardrobe_path`), never inside game save slots, `DAT_1478aba10`, `CInventoryComponent`, or player cash. Format header: `# larp-coop wardrobe v1` with `auto_restore=0|1` and per-entry FNV-1a checksum (`protagonist::appearance_hash`), max `64` entries / `128 KiB`.
- **Keyed by `(profile, role, model)` including NPCs:** `WardrobeKey` scopes every saved look to a sanitized path-free profile tag (`LARP_COOP_WARDROBE_PROFILE` or IPC stem, never directory paths/usernames), logical role (`primary` / `secondary` / `any`), and exact 64-bit engine character model (supporting both protagonists and MetaPed-capable NPCs). Role selection itself is left untouched pending World coordination.
- **No ABI changes:** `Wire v29` and `IPC v28` struct sizes, magic, and versions are completely unchanged. Control commands flow through the existing lock-free `Header::sandbox_cmd` mailbox (`sandbox::CMD_WARDROBE = 12`).
- **Explicit confirmation only (never auto-captures previews or unconfirmed purchases):**
  - Saving never triggers automatically and never runs while browsing shop, wardrobe, or barber previews.
  - `wardrobe::check_safe_for_wardrobe` fails closed unless `world_settled`, `has_ped && !ped_deleting`, playable model, `has_metaped_layers`, `!in_mission && !in_cutscene`, `!loading && !faded && !player_switching && !role_switch_loading`, `gameplay_cam_raw && !pause_or_frontend && !in_item_interaction` (blocking clothing shops, wardrobes, barbers, pause menus, and phone interactions), `!dead_or_downed && !ragdoll`, and `!in_vehicle`.
  - Restoring enforces `entry.key.model == current_model` (strict cross-model rejection) and aborts immediately if gameplay leaves safe free-roam or the ped/model changes mid-restore.
- **Opt-in `auto_restore` (`false` by default):** Disabled out of the box. When explicitly enabled by the user, applies a matching saved look at most once per `(ped_id, model)` lifetime once free-roam settles, never looping and never running in unsafe states.
- **Off-thread atomic disk persistence:** `wardrobe::WardrobeWriter` runs on a dedicated background thread (`larp-wardrobe-io`) with a bounded coalescing channel (`cap = 4`), performing `write(tmp) + sync_all + atomic rename` (`0o600` on Unix) so the game script thread never blocks on filesystem I/O.
- **Native protagonist features preserved:** Local player restores use strictly transient runtime visual layering (`rt::apply_appearance_items` mode 1, reusing `OutfitSync` with applicability probing and visual prioritization). The real story protagonist ped remains intact for phone, contacts, wallet, and missions without destructive swaps or fake money.

### User Controls (In-Game & CLI)
1. **In-game `F1` / `F7` Co-op Menu — Row 14 (`LOOK:`):**
   - Press `Left` / `Right` to pick an action, then press **`Enter` / `Accept`** explicitly to confirm (browsing never triggers a save, restore, or clear):
     - `LOOK:<SAVE LOOK>`: captures and persists the currently equipped clothing/hair for the active `(profile, role, model)`.
     - `LOOK:<RESTORE>` (`RESTORE*` when a look is saved for this exact model): restores the saved look onto the current ped.
     - `LOOK:<AUTO:OFF>` / `LOOK:<AUTO:ON>`: toggles opt-in automatic restore on future free-roam spawns/ped changes.
     - `LOOK:<CLEAR>`: removes the saved look for the current `(profile, role, model)`.
2. **CLI (`coop-client bridge wardrobe <action>`):**
   - `save` | `restore` | `clear` | `auto-on` | `auto-off`: dispatches via existing `coop-ipc` sandbox mailbox (requires live IPC).
   - `status`: offline read-only JSON summary (`exists`, `valid_header`, `auto_restore`, `entries`) of `larp-coop-wardrobe.txt` beside `--ipc`.

### Honest Known Limits
- **Strict `23/24` MetaPed layer ceiling:** Local restores strictly obey `MAX_PED_LAYERS = 24` (`LAYER_HEADROOM = 1`) and never bypass it. Because runtime mode-1 layering overlays items onto the ped's current base outfit without calling the persistent wardrobe composer (`DAT_1478aba10`), looks differing from the current base by more than `22` applicable items will apply the highest-priority visual items first and honestly report `LOOK PARTIAL (CAP)` / `LOOK CAPPED 23/24` instead of claiming complete verification.
- **Overlay semantics (no save-backed slot clearing):** Restoring overlays saved clothing/hair items onto matching MetaPed slots; unrelated accessories already worn on the ped's base outfit are not stripped via save mutation.
- **Non-MetaPed NPCs fail closed:** Ambient NPCs without MetaPed layers (`has_metaped_layers == false`) cannot be customized and cleanly return `NO METAPED LOOK` rather than attempting unsafe outfit writes.
- **Unowned shop previews:** Items previewed inside a shop/barber/wardrobe camera cannot be saved (`EXIT PREVIEW/PHONE`); only confirmed looks worn in settled free-roam gameplay can be saved.

### Wardrobe Stage Offline Verification (`CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 --locked --offline`)
- `cargo test --locked --offline -p coop-ipc --lib`: **9 passed, 0 failed** (including `wardrobe_sidecar_path_and_sandbox_mailbox_preserve_v28_abi`, confirming `VERSION == 28`).
- `cargo test --locked --offline -p coop-client --lib --bin coop-client`: **30 passed, 0 failed** (`20` lib + `10` bin, including `bridge_wardrobe_status_and_mailbox_dispatch_fail_closed`).
- `cargo test --locked --offline -p larp-coop-dll --test wardrobe_flow --test ambient_audit --test full_pop_engine --test phase4`: **17 passed, 0 failed** (`4` new `wardrobe_flow` E2E tests + `13` existing engine/population integration tests).
- `cargo clippy --locked --offline -p coop-ipc -p coop-client --all-targets -- -D warnings` (Linux): **0 warnings, 0 errors**.
- `cargo clippy --locked --offline -p larp-coop-dll --lib --test wardrobe_flow --test ambient_audit --test full_pop_engine --test phase4 -- -D warnings` (Linux): **0 warnings, 0 errors**.
- `cargo clippy --locked --offline --target x86_64-pc-windows-msvc -p larp-coop-dll --lib --test wardrobe_flow -- -D warnings` (Windows MSVC): **0 warnings, 0 errors**.

---

## 6. 3–4 Player `Any` Extra Role Compatibility & Explicit Experimental NPC Disguise

### 3–4 Player `ROLE_ANY` Extra Slot Protection (No Duplicate Protagonists)
- **Verified non-protagonist NPC assignment (`protagonist::VERIFIED_EXTRA_NPC_MODELS`, `pick_verified_extra_npc`):**
  - When World's server assigns `Protagonist::Any` (`ROLE_ANY = 0`) to a 3rd or 4th player because `Primary` and `Secondary` are already occupied, `ExtraRoleGate` waits `150 ms` of stable `(server_connected, local_id != 0, assigned_role == ROLE_ANY)` (preventing 1-tick torn reads on `Welcome` and keeping offline single-player untouched), then deterministically selects a **verified non-protagonist civilian human NPC** (`IsModelValid` + `model_number.is_some()`, distinct for Player #3 vs Player #4, falling back to the runtime discovered non-protagonist catalog if needed, and failing closed rather than ever auto-assigning `MODEL_PRIMARY` or `MODEL_SECONDARY`).
  - If `spawn_ped` rejects a candidate (missing outfit handle or invisible), `game.rs` increments `extra_npc_attempt` and rotates to the next verified non-protagonist candidate cleanly.
- **Post-death & hospital respawn protection (`LocalRoleSwitch::extra_npc_model`):**
  - On death of an extra player's borrowed NPC ped, `LocalRoleSwitch` temporarily restores the parked real story ped so the engine's hospital respawn completes cleanly without softlock/crash, preserves `extra_npc_model` (and any chosen non-protagonist custom NPC), enters `SwitchState::Respawn`, and automatically re-applies the safe NPC `500 ms` after respawn settles.
  - Extra players may freely cycle or adopt other verified non-protagonist NPCs, cannot select `MODEL_PRIMARY` or `MODEL_SECONDARY` (`SwapDenial::ProtagonistReservedForExtra`), and `RestoreCharacter` (`DEFAULT NPC`) returns them to their default verified extra NPC while connected (returning to their real protagonist only on disconnect or story mission restore).
- **Phone crash guard without protagonist fallback:** Pulling out the phone on a connected `ROLE_ANY` NPC cancels the secondary item interaction immediately (preventing build `1.0.2.1`'s Contacts script null-deref at `0x3de5770`) while keeping the extra player on their safe NPC (`EXTRA NPC: NO PHONE`) instead of dropping back to a duplicate protagonist.
- **Zero duplicate stand-ins on remote peers (`walk::choose_model_with_extra`):** When rendering a remote peer whose `role == ROLE_ANY`, peers always render the remote's non-protagonist NPC model; if the extra peer briefly reports `0` or a story protagonist model during initial join or hospital respawn, peers substitute a deterministic verified `ModelFrom::ExtraNpc` model instead of copying `local`/`secondary` or spawning a duplicate protagonist.

### Primary / Secondary Identity Preservation & Explicit Experimental Full-NPC Option
- **Real protagonist identity preserved by default:** `Primary` and `Secondary` keep their real story protagonist ped by default (100% native Phone, Contacts, Wallet, Weapon Wheel, and Missions).
- **Logical role never changes from skin/model:** `LocalSnapshot.role` always publishes server `assigned_role`, `wardrobe::effective_wardrobe_role_in_session` preserves `Primary` / `Secondary` (and isolates connected `Any` in the `any` bucket) regardless of active model, and `role_warning_in_session` never flags a role mismatch when `Primary`/`Secondary` wears an experimental NPC avatar.
- **Compatible appearance customization without losing Phone/Wallet:** Players on `Primary` or `Secondary` can save and restore clothing & hair via **F1 -> Row 14 `LOOK:`** (Section 5) while staying on their real story protagonist ped with zero loss of Phone/Wallet and zero save/cash edits.
- **Explicit experimental opt-in for full-NPC avatar swap (with clear warning):**
  - Because build `1.0.2.1` has no `SET_PLAYER_MODEL` native and non-protagonist peds lack `PlayerCharacterComponent` (slot `0x30`, Phone/Contacts) and carry their own `CInventoryComponent` (live Wallet), swapping a `Primary`/`Secondary` player onto a full NPC body temporarily suspends in-game Phone and live Wallet while active (never modifying saves, cash, or logical role — the real protagonist and wallet remain safely parked and return intact on Restore, Phone, Mission, Death, or Disconnect).
  - **In-game `F1` menu (Rows 4–5):** defaults to `EXP NPC: <OFF>` for `Primary`/`Secondary`; accidental Left/Right or `ADOPT NEARBY` fails closed with warning toast `EXP NPC: NO PHONE/WALLET (ENTER)` until the user explicitly presses **Accept (`Enter`)** on Row 4. Selecting `PROTAGONIST` on Row 5 restores the real protagonist and resets opt-in back to OFF. Connected `Extra (NPC)` players see `EXTRA NPC:` / `DEFAULT NPC` directly without opt-in friction.
  - **Launcher GUI (`coop-launcher`):** shows `"Extra (NPC)"` in status/peer role labels when connected as `ROLE_ANY` (`"Auto"` when disconnected), preserves Default Role selection (`Auto`/`Primary`/`Secondary`) intact, adds an explicit unchecked-by-default `[Experimental] Enable full NPC avatar swap` checkbox with Phone/Wallet warning on the Character tab for `Primary`/`Secondary`, and disables protagonist `"Play Now"` buttons for `Extra (NPC)`.
  - **CLI (`coop-client bridge set-char`):** emits an explicit `experimental_warning` field in its JSON response while preserving existing fields (`ok`, `cmd`, `arg`).

### Honest Limits
- **Phone & live Wallet on NPC peds:** Non-protagonist NPC peds cannot open the in-game Phone/Contacts app (engine null-deref at `0x3de5770`, prevented by our phone guard) and do not display the parked protagonist's live cash balance while active. We intentionally do not transplant private ECS slot `0x30` or fabricate money.
- **Role-based story missions:** When a story mission starts (`RoleGate::Restore`), all borrowed NPCs (including extra players) temporarily yield back to the local story protagonist ped so story scripts do not softlock, then seamlessly return once free-roam resumes.

### Offline Verification (`CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 --locked --offline`)
- `cargo test --locked --offline -p larp-coop-dll`: **382 passed, 0 failed** (`364` unit tests + `5` `wardrobe_flow` + `4` `ambient_audit` + `6` `full_pop_engine` + `3` `phase4`).
- `cargo test --locked --offline -p coop-ipc --lib`: **9 passed, 0 failed** (`VERSION == 28` untouched).
- `cargo test --locked --offline -p coop-client --lib --bin coop-client`: **30 passed, 0 failed**.
- `cargo test --locked --offline -p coop-launcher --bin coop-launcher`: **78 passed, 0 failed** (`1` ignored local-fixture test).
- `cargo clippy --locked --offline -p coop-ipc -p coop-client -p coop-launcher -p larp-coop-dll --all-targets -- -D warnings` (Linux): **0 warnings, 0 errors**.
- `cargo clippy --locked --offline --target x86_64-pc-windows-msvc -p larp-coop-dll --tests -- -D warnings` (Windows MSVC): **0 warnings, 0 errors**.

### Files Added / Modified Across Sections 5–6 (`.local-beta4`, no commits, no version bump, `win/world.rs` untouched)
- `crates/coop-ipc/src/lib.rs` (non-ABI sandbox command constants `CMD_WARDROBE` + `wardrobe_path` + test)
- `crates/coop-client/src/bridge.rs` (`bridge wardrobe` CLI subcommand + offline `status` + `set-char` experimental warning + test)
- `crates/coop-launcher/src/ipc_watch.rs` (`role_label_for_session`: `"Extra (NPC)"` when connected as `ROLE_ANY` + test)
- `crates/coop-launcher/src/main.rs` (Character tab explicit experimental NPC opt-in checkbox + Extra-role awareness; Default Role selector untouched)
- `crates/larp-coop-dll/src/wardrobe.rs` (pure wardrobe store, fail-closed gates, session-aware role bucketing, `LocalRestoreJob`, off-thread atomic `WardrobeWriter`)
- `crates/larp-coop-dll/src/protagonist.rs` (`VERIFIED_EXTRA_NPC_MODELS`, `pick_verified_extra_npc`, `ExtraRoleGate`, `check_character_swap_policy`, `LocalRoleSwitch` extra-NPC + post-death respawn protection, `role_warning_in_session` + unit tests)
- `crates/larp-coop-dll/src/walk.rs` (`ModelFrom::ExtraNpc`, `choose_model_with_extra`)
- `crates/larp-coop-dll/src/win/rt.rs` (`discovered_ped_models` snapshot helper)
- `crates/larp-coop-dll/src/lib.rs` (export `pub mod wardrobe`)
- `crates/larp-coop-dll/src/menu.rs` (Row 4–5 explicit experimental NPC opt-in / Extra-role NPC labels + Row 14 `LOOK:` controls + unit tests)
- `crates/larp-coop-dll/src/win/game.rs` (wardrobe wiring, `ExtraRoleGate`, extra-NPC assignment + failure rotation + phone guard, `choose_model_with_extra`, swap policy enforcement)
- `crates/larp-coop-dll/tests/wardrobe_flow.rs` (E2E tests for wardrobe, 15-row HUD budget in both modes, and 4-player `Extra (Any)` stand-in/role stability)
- `qa/RC2_ENGINE.md` (updated with Sections 5 and 6)
