# RC3 Engine Hotfix & Hardening Report (`larp-coop-dll`, `2.0.0-beta.4.2`)

This document records the binary-verified root causes, localized `larp-coop-dll` fixes, delivered RC2 rescue DLL, and offline verification results following the live RC2 (`97a44cc`) incidents on build `1.0.2.1`.

Protocol versions (`Wire v29`, `IPC v28`) and workspace version (`2.0.0-beta.4.2`) remain unchanged so binaries stay drop-in compatible with live RC2 peers and active RC2 servers without restarting the server. No game save files, user configs, `dist/` archives, `target/rc2-hotfix/mods/larp_coop.dll`, or world-population (`win/world.rs`, `full_pop.rs`) files were altered.

---

## 1. Delivered Urgent RC2 Rescue DLL (Safe Protagonist / Extra Identity)

### 1.1 Binary-Verified Root Causes (Incident Boots 1 & 2)
Both incident boots ended with the exact same unhandled exception (`0xc0000005`, write to `0x15ac` with `rcx = 0`) at engine offset `+0x56fac50`, with `CHANGE_PLAYER_PED` (`0x44fcea0`) recorded as the last native call on the script thread.

1. **Unchecked Null Dereference in `CHANGE_PLAYER_PED` (`+0x56fac50`):**
   - Build `1.0.2.1` call chain: `CHANGE_PLAYER_PED` (`+0x44fcea0`) -> `FUN_14451bc50` -> `FUN_14284a940` -> `FUN_145c72ef0` -> `FUN_141eba830` -> `FUN_142db3760(target_ped, param_4)`.
   - `FUN_142db3760` resolves ECS Ped control component slot `0x25` via `FUN_144fa1860(*(u32*)(target_ped + 0x9c))` (`RVA 0x4fa_1860`) **without a null check** and passes it to `FUN_145cd8710` -> `FUN_1456fac50`, which writes `30.0f` to `[comp + 0x15ac]`.
   - When `CHANGE_PLAYER_PED` targets a script-spawned non-protagonist NPC lacking ECS slot `0x25` (confirmed on `0xc4ea666d0ed24750` in Boot 1 and `0x002732c49a2b3b85` in Boot 2), `FUN_144fa1860` returns `0` and the title faults at `+0x56fac50`.
2. **24–27 ms Extra-Role NPC Load/Revert Loop & `Mirror -> Solo` Drop:**
   - `protagonist::local_in_world(model, pos, collision_loaded)` returned `collision_loaded || known_role_for_model(model).is_some()`. Immediately after swapping onto a non-protagonist NPC (`known_role_for_model == None`), `HasCollisionLoadedAroundEntity(new_ped)` briefly returned `false`, dropping `world_settled` -> `switch_enabled = false`, reverting the ped `23–27 ms` later, dropping population `Mirror -> Solo`, and rotating to the crashing model.
3. **`LARP_COOP_AUTO_ROLE_SWITCH=0` Bypass:**
   - `switch_enabled` previously OR'd custom/extra flags outside `role_switch_auto`.
4. **Broken Melee/Punches & Phone-Triggered Swaps:**
   - Script-spawned non-protagonist NPC peds lack player combat/melee input bindings and ECS slot `0x30` (`PlayerCharacterComponent`), breaking melee punches and triggering the phone guard's forced restore.

### 1.2 Localized Identity & Crash-Shield Fixes
| Area | File(s) | Change |
|---|---|---|
| Central `+0x56fac50` Crash Shield | `layout.rs`, `shield.rs`, `win/rt.rs` | Added verified `Site::PedControlComp` (`0x4fa_1860`, exact 14-byte x86-64 prologue) and pure `shield::can_change_player_ped`. `rt::change_player_ped` fails closed under `SCRIPT_LOCK` unless `new_ped` is a live, non-deleting story protagonist ped owning a valid ECS slot `0x25` component (`comp >= 0x1_0000`). |
| Remote-Only Extra (`ROLE_ANY`) NPC | `protagonist.rs`, `win/game.rs` | Connected 3rd/4th (`ROLE_ANY`) players stay 100% natively on their real local story protagonist (full Phone, Melee/Punches, Wallet, Weapons, zero local `CHANGE_PLAYER_PED`). `protagonist::remote_published_model` publishes a verified civilian street NPC model (`0x1ac332332a7e7c3f` for #3, `0x8a7a70e96c6f56a8` for #4; removed `0x002732c49a2b3b85`) with `outfit_hash = 0` so live RC2/RC3 peers render them cleanly via `walk.rs`. |
| Fail-Closed Block on Unsafe Local NPC Swaps | `protagonist.rs`, `menu.rs`, `win/game.rs` | Blocked all local non-protagonist `CHANGE_PLAYER_PED` paths (`LocalRoleSwitch`, `check_character_swap_policy`, `F1` menu Rows 4–5, and `ipc_sandbox::CMD_SET_CHARACTER` including RC2 launcher Favorites/Browser/Adopt Nearby) with toast `NPC SWAP DISABLED (SAFE)`, keeping `MENU_ROWS = 15` and `F1 -> LOOK` safe wardrobe intact. |
| Strict `auto role OFF` & Non-Swapping Phone Guard | `protagonist.rs`, `win/game.rs` | Enforced `switch_enabled = world_settled && role_switch_auto && !is_extra_role`; removed forced `CHANGE_PLAYER_PED` restore from the Phone guard; suppressed false `role_warning` for connected Extra players. |

### 1.3 Protected Release Rescue DLL Artifact (Unmodified)
- **Path:** `target/rc2-hotfix/mods/larp_coop.dll` (built from clean `97a44cc` + the 7 identity-hotfix files only, excluding uncommitted world-traffic WIP).
- **Format & size:** `PE32+ executable for MS Windows 6.00 (DLL), x86-64, 8 sections` (`1,971,712` bytes).
- **SHA-256:** `b0b18eb09dc4d57ac71b940fd2c7e058c2e2420062b3f68ef3e9251096cc7192` (re-verified intact after all subsequent RC3 DLL edits).
- **Imports (`llvm-objdump -p`):** `advapi32.dll`, `api-ms-win-core-synch-l1-2-0.dll`, `bcryptprimitives.dll`, `kernel32.dll`, `ntdll.dll` (no network, no GPU, static CRT, exports `DllMain`).

---

## 2. Vehicle Explosions & Self-Destruction — Single Physical Owner Authority

### 2.1 Recorded Live Incident Sequence
In the later live RC2 capture (`23:07` logs), Boat `#10` experienced a guest-damage mechanical HP sequence `BODY 754 -> 554 -> 354 -> 350` across ~`250 ms` (~`200` HP per poll step), reached destruction, and had deck/hull collision held off around the same interval as a nearby Car `#12` incident. Note: the logs prove the guest-to-owner mechanical HP relay loop directly; we do not assume additional unlogged physics causes beyond what the log records.

### 2.2 Root Cause & Localized DLL Fix (`veh_damage.rs`, `win/game.rs`)
Previously, `observe_proxy_damage` allowed a non-owning guest proxy to observe local collision/hull HP drops and forward reduced `engine_hp` / `body_hp` / `petrol_hp` / `entity_hp` to the physical owner, which subtracted them on the authoritative vehicle and replicated the lower HP back to the proxy — creating a self-reinforcing damage cascade.

1. **Single Physical Owner Authority for Mechanical Health:**
   - Removed all guest mechanical HP subtraction and clamping (`GUEST_MIN_SAFE_HP`, `GUEST_MAX_HP_DROP_PER_POLL`, `proxy_since_ms` removed).
   - `observe_proxy_damage` returns `None` once the tracked vehicle is destroyed, preserves `base.engine_hp`, `base.body_hp`, `base.petrol_hp`, and `base.entity_hp` untouched, and relays **only** newly observed discrete visual part damage (`tyre_burst_mask`, `window_broken_mask`, `door_broken_mask`).
2. **Owner Fail-Closed Defense Against Unpatched RC2 Guests:**
   - `apply_guest_damage_on_owner_with_door_hold` pins all four mechanical HP fields to `prev.*` and forces `plan.set_engine_hp = None`, `plan.set_body_hp = None`, `plan.set_petrol_hp = None`, `plan.set_entity_hp = None`, and `plan.explode_vehicle = false`, so even an unpatched RC2 guest sending mechanical HP drops cannot damage or detonate an RC3 owner's vehicle.
3. **One-Shot `ExplodeVehicle` Guard per Entity Handle:**
   - Added `RemoteTrack::exploded_entity: Option<Entity>` in `next_apply_with_door_policy` / `mark_applied` so a destroyed vehicle triggers `ExplodeVehicle` at most once per entity handle (cleared only on explicit `call_fixed_first` repair epoch or when the proxy entity handle changes).
4. **Updated Guest-Damage Logging:**
   - Updated both guest-damage log lines in `win/game.rs` to report visual part masks only.

---

## 3. Downed 10x Flapping, Involuntary Sliding & Hospital Respawn

### 3.1 Recorded Live Incident Sequences
- Session 1 (`server.log`): Player `#5` oscillated `downed -> alive -> downed` **10 times** within `3 s` (`1797457917..1797457920`).
- Session 2 (`1797458328` boot): Remote player downed at `+190.723 s`, appeared revived at `+194.244 s` at `1.4 m` distance, then jumped `2289.2 m` at `+195.343 s` (hospital respawn).

### 3.2 Root Causes & Localized DLL Fixes (`party.rs`, `protagonist.rs`, `walk.rs`, `win/fight.rs`, `win/game.rs`)
1. **`HealthReserve::adopt` Tick+1 Drop (`party.rs`):**
   - `adopt` previously left `confirmed = false`, causing the very next tick at `raw == DOWNED_HEALTH_FLOOR` to treat the cushion as unconfirmed and drop it. Fixed to set `confirmed = true` on adoption.
2. **Bounded `LocalRevive` Catch-Death Anti-Flap (`party.rs`):**
   - Added `MAX_CATCH_DEATH_ATTEMPTS = 2` within `CATCH_DEATH_WINDOW_MS = 4_000.0` (reset after `CATCH_DEATH_STABLE_RESET_MS = 1_000.0` alive) so repeated lethal ticks (e.g., standing in fire/explosion) stop resurrecting and flapping `downed/alive` while legitimate teammate revives remain unaffected.
3. **Hospital Fade Bridge Without Blocking Legitimate Travel (`party.rs`, `win/fight.rs`, `win/game.rs`):**
   - Added pure `RespawnFadeLatch` (`RESPAWN_FADE_HOLD_MAX_MS = 10_000.0`, `RESPAWN_HOSPITAL_JUMP_M = 25.0`) and wired `dead_or_fading = downed || IsEntityDead || IsPedDeadOrDying || respawn_fade_holding()` uniformly into both `pflag::DEAD` and `health = 0`. A dying player stays marked dead through the screen fade until the hospital respawn settles, without ever interfering with healthy fast travel or teleport commands.
4. **Involuntary Downed Creep Damping Preserving Physics Knockback (`party.rs`, `win/fight.rs`):**
   - Added `should_damp_downed_drift` (`DOWNED_DRIFT_MAX_SPEED_MS = 1.2`) and `SetPedMoveRateOverride(0.0)` (restored cleanly to `1.0` on exit, ped change, or `party_release`). Low-speed involuntary sliding (`<= 1.2 m/s` XY) is damped while preserving vertical gravity (`Z`) and legitimate higher-speed physics knockback (`> 1.2 m/s`, e.g., explosions or ragdoll impacts).
5. **Secondary Protagonist Death Grace (`protagonist.rs`, `win/game.rs`):**
   - Added `LocalRoleSwitch::step_with_revive` with `BORROWED_DEATH_GRACE_MS = 1_500.0` so a borrowed Secondary protagonist waits for in-place downed catch before swapping back.
6. **Remote Stand-In Downed Anti-Flicker & Relocate Guard (`walk.rs`, `win/game.rs`):**
   - Added `DownedMirrorLatch` (`DOWNED_REVIVE_DEBOUNCE_MS = 300.0`: instant on `alive -> downed` and on `> 25 m` hospital respawn; filters sub-300 ms `downed -> alive` flicker) and `should_suppress_standin_relocate` (prevents `gap > warp_m` from teleporting a downed/ragdoll stand-in across short-range physics offsets while allowing genuine long-range travel). Also resets `stuck`/`large_gap` counters on `Down`.

---

## 4. Stopped / Empty Cars & Boats Misaligned Collisions

### 4.1 Root Causes & Localized DLL Fixes (`vehicle.rs`, `win/vehicles.rs`)
1. **Closed the `0.25..0.75 m` Parked Pull Deadzone (`vehicle.rs`):**
   - Lowered `PARKED_GAP_M` from `0.75 m` to `0.32 m` (just above `CAR_POS_DEADBAND_M = 0.25 m`) so stopped empty vehicles converge within `~0.32 m` instead of resting up to `0.75 m` offset between peers.
2. **Never Ground-Freeze Floating Boats (`vehicle.rs`, `win/vehicles.rs`):**
   - Added `needs_ground_collision_gate(is_boat, in_water)` using `GetEntitySubmergedLevel > 0.01` on both spawn and per-tick updates, preventing the ground collision gate from freezing boats floating in open water.
   - Added `PARKED_BOAT_FREE_DZ_M = 0.25 m` in `steer_with_dt` and `linear_impulse_delta` so stopped boats ride local water buoyancy cleanly without vertical pinning.
3. **Sleeping Boat Orientation Fallback (`vehicle.rs`, `win/vehicles.rs`):**
   - Added `boat_asleep_orientation_fallback` to apply synced yaw/pitch/roll when a stopped boat's physics collider sleeps (replacing the previous silent `applied_orientation = true` skip).
4. **Stopped/Empty Collision Alignment Without Shifting Decks (`vehicle.rs`, `win/vehicles.rs`):**
   - Added `someone_on_vehicle_deck` and `stationary_align_pose` (`STATIONARY_ALIGN_MIN_GAP_M = 0.12 m`, `MAX_GAP_M = 3.5 m`, `PROXY_MAX_SPEED_MS = 0.22 m/s`, `ANG_RAD = 2.5 deg`) to converge residual stopped car/boat position and rotation errors while:
     - Never running `SetVehicleOnGroundProperly` on boats.
     - Never nudging a vehicle while any player stands on its deck/roof.
5. **Exit/Handoff Hygiene (`win/vehicles.rs`):**
   - Added `Owned::had_driver` and proxy `ENGINE_ON: true -> false` boat auto-anchor re-release on driver exit.
   - Added `rt::set_visible(id, true)` in `let_go` so released/handed-off vehicles never retain residual invisible proxy state.

---

## 5. F1 Menu Corrupted Letters & Flickering HUD

### 5.1 Build `1.0.2.1` Decompilation Verification
- `DrawRectRt` (`143c07a00 -> 143c34cc0 -> 143c34710 -> 1429e31f0`) appends into a **400-quad double-buffered ring pool** at `DAT_1492c76f0 + DAT_14a210d10 * 0x7d08` (live quad count at `+0x7d00`).
- `FUN_1406ae930` (invoked via `FUN_1406ae870 -> FUN_1456d0fd0`) resets `*(u32*)(buf + 0x7d00) = 0`.
- `FUN_140511a80` flips `DAT_14a210d10 = 1 - DAT_14a210d10`; the render thread (`1450a69b0 -> 1401e9ff0 -> 1429e3220`) consumes `DAT_14a210d14`.
- `ScriptGfxAlign` (`DAT_1492ac990` / `DAT_1492ac994`) is initialized once to `0x4949` / `0` in `FUN_1429e4600` (no script modifies it).
- **String lifetime audit:** Build `1.0.2.1` does not expose classic Scaleform text-feed natives; the DLL rasterizes fixed-capacity stack `HudText<N>` (`Copy`, zero heap allocation, zero dangling `*const c_char`) synchronously into `DrawRectRt` quads. However, `HudText::push_exact_upper` previously iterated `s.as_bytes()` (turning multi-byte UTF-8 characters into 2–4 spaces) and lacked `'#'`, `'='`, `'_'`, `'\''` glyphs (breaking labels like `HELI #1/3`).

### 5.2 Root Causes of Corrupted Letters & Flicker
1. **400-Quad Ring Pool Overflow & Mid-Glyph Slicing:**
   - The previous 4-row F1 menu emitted up to `~412–468` quads alone (exceeding both `MAX_RECTS_PER_FRAME = 350` and the engine's 400-quad pool).
   - `draw_text_left` previously pushed partial strokes of a letter before hitting the cap (`2/5` strokes of a glyph), and `win/hud.rs` sliced `&self.plan.rects[..avail]` at an arbitrary fluctuating slot count as engine rect usage changed frame-to-frame — visibly corrupting letters.
2. **Unsnapped Fractional Glyph Scales (`1.25x` / `1.45x`):**
   - Adjacent merged glyph rectangles landed on inconsistent sub-pixel boundaries, causing `< 1 px` strokes to drop out on `E`/`F`/`R`/`S`/`8`.
3. **Sim vs Render Hook Flicker:**
   - `win/ride.rs` previously stamped `LAST_FRAME_TIMER` before `tick()` ran (so an early return dropped a frame), and `win/hud.rs` deduplicated solely on `DAT_14abbef44` without detecting `FUN_1406ae930` mid-frame clears or `DAT_14a210d10` double-buffer flips.

### 5.3 Localized HUD & Render Fixes (`hud.rs`, `menu.rs`, `win/hud.rs`, `win/ride.rs`, `win/rt.rs`, `win/game.rs`)
| Area | Change |
|---|---|
| Global Dynamic Budget | Added `ENGINE_RECT_RESERVE = 8`, `compute_frame_rect_budget(engine_used)`, and `HudPlan::set_budget` so `HudEngine::build_with_budget` adapts to live engine `DrawRectRt` occupancy every tick. |
| Whole-Glyph Atomicity & Pixel Snapping | `draw_text_left` checks `plan.remaining_rects() < entry.len` BEFORE emitting any stroke (rolling back atomically on overflow) and snaps every stroke edge to the logical pixel grid with `>= 1.0 px` minimum thickness. |
| UTF-8 & Missing Glyphs | Fixed `HudText::push_exact_upper` to iterate `s.chars()` and added 5x7 glyphs for `'#'`, `'='`, `'_'`, `'\''`. |
| F1 Menu Budget & Coexistence | Prioritized F1 menu directly after the survival-critical local revive card, switched menu text to crisp integer `2.0x` scale inside a `420 px` panel (`MAX_ROW_CHARS = 31`), added pre-measured adaptive `3 -> 2 -> 1` visible row windowing via `text_rect_count()`, and wrapped lower-priority cards/badges/nameplates in atomic whole-widget `commit_widget()` / `rollback()` transactions. |
| Whole-Widget Submit Slicing | `win/hud.rs` truncates strictly at `plan.complete_rect_count_within(avail)`, guaranteeing zero mid-glyph or half-card slicing even if engine rect usage spikes between build and submit. |
| Flicker-Free Render Resubmit | Added `rt::hud_rect_buffer_state() -> Option<(u32, u32)>`, pure `HudFrameSubmitGuard` (prevents double-alpha while immediately recovering after `FUN_1406ae930` wipes or `DAT_14a210d10` flips), lock-free `HUD_ACTIVE`/`HUD_MIN_BUDGET` zero-spin tracking in `win/game.rs`, and post-`tick()` `LAST_FRAME_TIMER` stamping + `hud_needs_resubmit` trigger in `win/ride.rs`. |
| Comment Consistency | Updated stale `F7` comments in `menu.rs`, `hud.rs`, `win/game.rs`, and `win/rt.rs` to match the real `VK_F1` (`0x70`) / `Numpad *` keybind. |

---

## 6. Offline Verification Summary (`CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 --locked --offline`)

> **Sibling-Agent Boundary Note:** `crates/larp-coop-dll/src/full_pop.rs` and `crates/larp-coop-dll/src/win/world.rs` hold active uncommitted WIP edits from the World subsystem agent and were strictly NOT touched. During full-crate checks, those two untouched files produced the only unrelated diagnostics (`full_pop::tests::dense_city_120_vehs_240_peds_44_slot_pressure_fast_traffic_before_vs_after`, `full_pop.rs:211` `clippy::if-same-then-else`, and `win/world.rs:37` unused import). Every single test and lint across all Engine-owned DLL modules and `coop-launcher` passed with **0 failures and 0 warnings**.

| Check | Result |
|---|---|
| `larp-coop-dll` unit tests (excluding World's 1 WIP `full_pop` bench test) | **378 passed, 0 failed** (including all new `veh_damage`, `party`, `protagonist`, `walk`, `vehicle`, `hud`, and `menu` regressions) |
| `larp-coop-dll` integration tests (`ambient_audit`, `phase4`, `wardrobe_flow`) | **12 passed, 0 failed** (`4` + `3` + `5`) |
| Linux Clippy (`-p larp-coop-dll --all-targets -- -D warnings`, excluding `full_pop.rs:211`) | **0 warnings, 0 errors** |
| Windows MSVC Clippy (`--target x86_64-pc-windows-msvc -p larp-coop-dll --all-targets`, all Engine files) | **0 warnings, 0 errors** (all `win/*.rs` and `tests/load_dll.rs` verified under MSVC target) |
| `coop-launcher` unit tests (read-only audit) | **78 passed, 0 failed, 1 ignored** |
| `coop-launcher` Linux & Windows MSVC Clippy (`--all-targets -- -D warnings`) | **0 warnings, 0 errors** on both targets |
| Protected rescue DLL (`target/rc2-hotfix/mods/larp_coop.dll`) | SHA-256 `b0b18eb09dc4d57ac71b940fd2c7e058c2e2420062b3f68ef3e9251096cc7192` — **untouched** |
| Protected `dist/` packages (`sha256sum -c dist/PACKAGES-SHA256SUMS.txt`) | **9/9 OK** — **untouched** |

### Offline-Verified vs. Live-Game-Required Matrix
- **Verified offline (deterministic unit/integration tests + MSVC static checks):**
  - Single-owner mechanical vehicle health, unpatched-guest fail-closed rejection, visual-only part mask relay, and one-shot `ExplodeVehicle`.
  - `HealthReserve::adopt`, catch-death anti-flap, `RespawnFadeLatch`, `should_damp_downed_drift`, `LocalRoleSwitch::step_with_revive`, `DownedMirrorLatch`, and `should_suppress_standin_relocate`.
  - `PARKED_GAP_M = 0.32 m`, `needs_ground_collision_gate`, `PARKED_BOAT_FREE_DZ_M`, `someone_on_vehicle_deck`, `boat_asleep_orientation_fallback`, and `stationary_align_pose`.
  - F1 menu whole-glyph atomicity, pixel-grid snapping, UTF-8 handling, adaptive row windowing across all 15 rows + toasts + revive/Holdout/ally/nameplate coexistence at `engine_used = 0/60/80/140`, whole-widget submit slicing, and `HudFrameSubmitGuard` wipe/flip recovery.
- **Requires live in-game verification (once packaged & installed after coordination):**
  - Visual sharpness and zero-flicker inspection of F1 menu + toasts + Holdout + downed revive HUD across `60–144+ FPS` and pause/map transitions.
  - Multi-player boat/car collision & ramming with guests shooting tyres/windows (confirming zero Boat #10 cascading destruction and zero duplicate explosions).
  - Multi-player stopped/empty car bump test and parked/floating boat deck-walk test (confirming aligned hull collisions and natural water buoyancy).
  - Multi-player downed/fire/explosion/hospital respawn sequence (confirming zero 10x flapping, zero involuntary ground sliding, intact explosion knockback, and smooth hospital transition).
  - See `qa/RC3_AUDIT_MOVEMENT.md` for the complete movement, collision, HUD, launcher, packaging, and dead-code audit.
