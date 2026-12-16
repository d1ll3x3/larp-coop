# RC3 Movement, Collision, HUD, Launcher, Packaging & Dead-Code Audit (`2.0.0-beta.4.2`)

This report provides the detailed engineering audit of:
1. Downed/revive/hospital respawn and involuntary sliding vs. legitimate physics/travel (`larp-coop-dll`).
2. Stopped and empty car/boat collision alignment, invisibility/duplication hygiene, and boat orientation (`larp-coop-dll`).
3. F1 menu corrupted letters, HUD flicker, string lifetimes, global 400-quad budget, and multi-widget coexistence (`larp-coop-dll`).
4. Cross-workspace audit of **DLL dead code**, **`coop-launcher` UI/CLI/code alignment**, and **packaging scripts/manifests** (read-only audit on launcher and packaging; zero edits made to `coop-launcher`, `packaging/`, `dist/`, `target/rc2-hotfix/`, or World-owned files).

Every item explicitly separates **Offline Verified** evidence from **Requires Live In-Game Verification**.

---

## 1. Movement, Downed Flapping, Involuntary Sliding & Hospital Respawn Audit

### 1.1 Observed Incident Evidence (Read-Only Logs)
- `downed -> alive -> downed` oscillated **10 times** in ~`3 s` (`1797457917..1797457920`) on Player `#5`.
- On a separate boot (`1797458328`), a remote player went downed (`+190.723 s`), showed alive/revived at `1.4 m` (`+194.244 s`), and relocated `2289.2 m` (`+195.343 s`, hospital respawn).
- Players reported sliding along the ground while downed and abrupt stand-in relocations during downed/ragdoll states.

### 1.2 Audited Mechanisms & Verified Fixes
| Mechanism | Module | Before (Fault) | After (RC3 Fix) | Preserves Legitimate Behavior |
|---|---|---|---|---|
| Health cushion adoption | `party.rs` (`HealthReserve::adopt`) | Left `confirmed = false`, so `raw == DOWNED_HEALTH_FLOOR` on tick+1 dropped the cushion. | Sets `confirmed = true` on adoption. | Still detects real engine health drops and releases cleanly on revive/reset. |
| Repeated catch-death flapping | `party.rs` (`LocalRevive`) | Unbounded re-catches during continuous lethal hazards (fire/explosion) oscillated `downed/alive` repeatedly. | Caps catch-death to `MAX_CATCH_DEATH_ATTEMPTS = 2` within `4_000 ms`, resetting after `1_000 ms` stably alive. | Teammate revives always work; continuous lethal hazards settle cleanly into death instead of flapping 10x. |
| Hospital black-screen fade | `party.rs` (`RespawnFadeLatch`), `win/fight.rs`, `win/game.rs` | `pflag::DEAD` and `health = 0` diverged during the fade before hospital spawn, causing false brief `alive` near death site before the `2.2 km` jump. | `RespawnFadeLatch` (`10 s` cap, `25 m` jump detection) feeds unified `dead_or_fading` into both `pflag::DEAD` and `health = 0`. | Zero interference with healthy fast travel, waypoint teleport, or normal walking (`!was_dead_or_downed` never latches). |
| Involuntary ground sliding while downed | `party.rs` (`should_damp_downed_drift`), `win/fight.rs` | Downed ragdoll/incapacitated ped could creep laterally via residual locomotion or slope micro-velocity. | Applies `SetPedMoveRateOverride(0.0)` (restored to `1.0` on exit/ped change/`party_release`) and damps XY creep when horizontal speed `<= 1.2 m/s`, preserving `Z` gravity. | Higher-speed physics impulses (`> 1.2 m/s`, e.g., explosions, car hits, ragdoll toss) and vertical gravity are untouched. |
| Borrowed Secondary protagonist swap on death | `protagonist.rs` (`LocalRoleSwitch::step_with_revive`), `win/game.rs` | Immediate swap-back on lethal tick fought in-place downed revive catch. | `BORROWED_DEATH_GRACE_MS = 1_500.0` waits while downed/revive is active before swapping back. | True bleedout/hospital death still restores cleanly after grace expires. |
| Remote stand-in downed flicker & premature warp | `walk.rs` (`DownedMirrorLatch`, `should_suppress_standin_relocate`), `win/game.rs` | Single-packet `downed -> alive` flicker stood the stand-in back up; `gap > warp_m` could warp ragdoll/downed stand-ins abruptly. | `DownedMirrorLatch` keeps `alive -> downed` and `> 25 m` hospital respawns instant while debouncing sub-`300 ms` `downed -> alive` flicker; resets `stuck`/`large_gap` on `Down`; suppresses near-field relocate during downed/ragdoll. | Genuine far travel (`> 25 m` / hospital respawn) and healthy `warp_m` recovery remain immediate. |

### 1.3 Offline Verification vs. Live-Game Requirements
- **Offline Verified (Unit Tests Passed):**
  - `party::tests::health_reserve_adopt_keeps_cushion_confirmed_at_downed_floor`
  - `party::tests::catch_death_anti_flap_stops_repeated_resurrects_in_fire_while_allowing_teammate_revive`
  - `party::tests::respawn_fade_latch_bridges_hospital_black_screen_without_blocking_healthy_travel`
  - `party::tests::downed_drift_damper_distinguishes_explosion_knockback_from_involuntary_creep`
  - `protagonist::tests::secondary_death_with_revive_active_waits_for_inplace_catch_before_swapping_back`
  - `walk::tests::downed_mirror_latch_filters_flicker_while_keeping_revive_and_hospital_instant`
  - `walk::tests::standin_relocate_guard_protects_downed_and_ragdoll_without_blocking_far_travel`
- **Requires Live In-Game Verification:**
  - Verify `SetPedMoveRateOverride(0.0)` -> `1.0` restores normal walk/sprint speed after both teammate revive and hospital respawn in build `1.0.2.1`.
  - Verify explosion knockback while downed still flings the body naturally without rubber-banding, while still-ground downed bodies stop sliding.
  - Verify remote stand-in remains smoothly down through a full fire/bleedout -> hospital respawn cycle with zero brief stand-up flicker before the hospital teleport.

---

## 2. Stopped / Empty Cars & Boats Collision Alignment Audit

### 2.1 Visual vs. Physical Alignment, Proxy Hygiene & Boat Orientation
| Area | Module | Audited Finding | RC3 Fix |
|---|---|---|---|
| Parked horizontal gap deadzone | `vehicle.rs` | `PARKED_GAP_M = 0.75 m` vs `CAR_POS_DEADBAND_M = 0.25 m` left an uncorrected `0.25..0.75 m` visual/collision gap on stopped empty cars and boats. | Lowered `PARKED_GAP_M` to `0.32 m` and added `stationary_align_pose` (`0.12..3.5 m`, `<= 0.22 m/s`, `>= 2.5 deg`). |
| Floating boat ground-freeze | `vehicle.rs`, `win/vehicles.rs` | `CollisionGate` could freeze newly spawned/idle proxy boats over water waiting for ground collision; `SetVehicleOnGroundProperly` risks snapping boats toward seabed/terrain. | Added `needs_ground_collision_gate(is_boat, in_water)` (`GetEntitySubmergedLevel > 0.01`) on both spawn and per-tick updates; `stationary_align_pose` explicitly skips `SetVehicleOnGroundProperly` on boats. |
| Boat vertical wave pinning | `vehicle.rs` | Vertical impulse pulled stopped boats rigidly to remote `Z` across wave crests/troughs. | Added `PARKED_BOAT_FREE_DZ_M = 0.25 m` vertical wave freedom in `steer_with_dt` and `linear_impulse_delta`. |
| Sleeping boat orientation skip | `vehicle.rs`, `win/vehicles.rs` | When a stopped boat's physics collider slept, orientation sync silently marked `applied_orientation = true` without rotating the hull, leaving angled collisions misaligned. | Added `boat_asleep_orientation_fallback` to apply synced yaw/pitch/roll when sleeping. |
| Deck-walker safety | `vehicle.rs`, `win/vehicles.rs` | Nudging a stopped boat/truck hull while a player stands on its deck can knock the player off or desync footsteps. | Added `someone_on_vehicle_deck` gate suppressing `stationary_align_pose` while any player is on the hull deck. |
| Boat auto-anchor on exit | `win/vehicles.rs` | Leaving the helm could leave native boat anchor state mismatched between owner and proxy. | Tracked `Owned::had_driver` and proxy `ENGINE_ON: true -> false` to re-release boat anchor cleanly on driver exit. |
| Residual invisible proxy / no-collision / duplicates | `win/vehicles.rs` | `let_go` restored collision (`SetEntityCollision(id, true, true)`) and unfreeze (`FreezeEntityPosition(id, false)`) but did not guarantee visibility if a handoff occurred during an invisible spawn settle. | Added `rt::set_visible(id, true)` in `let_go`. Duplicate prevention via `SharedVehicle::net_id` / `adopt` remains enforced by existing zero-duplicate promotion tests. |
| Vehicle mechanical damage cascade (Boat #10) | `veh_damage.rs`, `win/game.rs` | Guest proxy mechanical HP drops looped back to owner (`BODY 754->554->354->350`), killing the vehicle and triggering hull/deck collision hold-off. | Single physical owner authority for ALL 4 mechanical HP channels; guests relay visual part masks only (`tyre`/`window`/`door`); owner fails closed against unpatched RC2 guests; one-shot `ExplodeVehicle` per entity handle. |

### 2.2 Offline Verification vs. Live-Game Requirements
- **Offline Verified (Unit Tests Passed):**
  - `vehicle::tests::stopped_car_and_boat_collision_alignment_converges_without_anchoring_boats_or_shifting_decks`
  - `veh_damage::tests::single_owner_mechanical_health_blocks_boat10_cascade_and_duplicate_explode`
  - All existing vehicle boarding, deck-standing, collision-gate, and zero-duplicate promotion tests (`vehicle::`, `walk::`, `veh_damage::`, `tests/phase4.rs`).
- **Requires Live In-Game Verification:**
  - Two-player parked-car bump/walk-around test (both players see bumper edges align within `~0.12–0.32 m`, no phantom invisible wall or duplicate hull after driver exit and ownership handoff).
  - Two-player stopped/empty boat test in open water (players walk smoothly on deck without falling through, hull pitch/yaw match across peers, boat stays buoyant and never pins underwater or auto-anchors).
  - Guest shooting tyres/windows/doors of an owner's car or boat (visual parts break across peers while mechanical HP and explosions stay strictly under physical owner authority).

---

## 3. F1 Menu Corrupted Letters, HUD Flicker & Coexistence Audit

### 3.1 Audited Rendering Architecture (Build `1.0.2.1` Decomp Verified)
- **String lifetime & UTF-8 audit:** Zero raw C-string pointers are passed to Scaleform/engine text natives; all HUD strings live in stack-allocated `Copy` `HudText<N>` buffers rendered synchronously via `DrawRectRt(-1, ...)`. Fixed `HudText::push_exact_upper` byte-iteration bug (`s.as_bytes()` -> `s.chars()`) and added missing 5x7 glyphs `'#'`, `'='`, `'_'`, `'\''`.
- **Global 400-quad budget audit:** Build `1.0.2.1` `DrawRectRt` writes into a shared 400-quad double-buffered ring pool (`DAT_1492c76f0 + DAT_14a210d10 * 0x7d08`, count `+0x7d00`), shared with all title HUD rectangles. Previous F1 menu emitted up to `~412–468` quads, overflowing both `MAX_RECTS_PER_FRAME = 350` and the 400-quad pool, while `draw_text_left` and `win/hud.rs` truncated mid-glyph.
- **Font rasterization audit:** Replaced unsnapped fractional `1.25x` / `1.45x` menu scales with crisp integer `2.0x` scale and pixel-grid edge snapping (`>= 1.0 px` minimum stroke thickness) plus whole-glyph atomicity (`remaining_rects() < entry.len` stops cleanly before drawing a partial letter).
- **Widget priority & coexistence audit:**
  1. Survival-critical local downed/revive bar (`commit_widget`).
  2. Open F1 Co-op Menu (`420 px` panel, `MAX_ROW_CHARS = 31`, pre-measured adaptive `3 -> 2 -> 1` visible row window + toast/hint footer, `commit_widget`).
  3. Co-op activity / guest story card, ally downed badges, 3D waypoint badge, and teammate nameplates — each wrapped in atomic `commit_widget()` / `rollback()` so tight budgets drop whole lower-priority widgets cleanly without ever half-drawing a card or letter.
  4. Submit-time guard slices strictly at `plan.complete_rect_count_within(avail)`.
- **Render vs. Sim hook timing audit:**
  - Verified `FUN_1406ae930` resets the active write buffer count to `0` and `FUN_140511a80` flips `DAT_14a210d10` (`0 <-> 1`).
  - Added `rt::hud_rect_buffer_state() -> Option<(u32, u32)>` and `HudFrameSubmitGuard` so double-alpha is prevented while mid-frame clears or buffer flips trigger immediate same-frame resubmission.
  - Moved `LAST_FRAME_TIMER` update in `win/ride.rs` AFTER `tick()` completes and added lock-free `HUD_ACTIVE` + `HUD_MIN_BUDGET` zero-spin tracking in `win/game.rs` (preventing both dropped frames and spin loops when the engine buffer has `1..min_widget-1` free slots).

### 3.2 Offline Verification vs. Live-Game Requirements
- **Offline Verified (Unit Tests Passed):**
  - `hud::tests::f1_menu_never_corrupts_or_half_draws_letters_under_all_rows_toasts_and_dynamic_budgets` (sweeps all `15` rows with longest toast + nameplates at `engine_used = 0, 60, 140`, verifies whole-glyph atomicity, UTF-8 mapping, `'#'` glyph, and whole-widget submit boundaries).
  - `hud::tests::hud_frame_submit_guard_prevents_double_alpha_and_recovers_after_buffer_wipe_or_flip` (verifies same-frame dedup, `FUN_1406ae930` mid-frame clear recovery, `DAT_14a210d10` flip recovery, and zero-rect non-latching).
  - `hud::tests::hud_coexistence_preserves_revive_and_f1_menu_without_corrupting_letters` (verifies simultaneous local downed revive + open F1 menu + toast + active Holdout + 2 downed ally badges + nameplates at tight `engine_used = 80`).
  - `tests/wardrobe_flow.rs::coop_menu_row_14_requires_explicit_accept_and_all_15_rows_fit_hud_budget`.
- **Requires Live In-Game Verification:**
  - Open F1 menu at `1080p` / `1440p` / `4K` across `60–144+ FPS`, scroll all 15 rows including `HELI #1/3` and longest toasts, simultaneously trigger a Holdout activity and downed teammate banner, and confirm crisp intact letters and zero flicker.

---

## 4. DLL, Launcher, Packaging & Dead-Code Audit

### 4.1 `larp-coop-dll` Dead-Code & Allow-Attribute Inventory
- **Zero `todo!()` or `unimplemented!()`** across the entire DLL.
- **Cleaned stale comments:** Updated stale `F7` doc/comment strings in `menu.rs`, `hud.rs`, `win/game.rs`, and `win/rt.rs` to `F1` (matching real `VK_F1` / `0x70`).
- **Retained `#[allow(dead_code)]` sites (audited):**
  | Location | Symbol(s) | Status & Recommendation |
  |---|---|---|
  | `win/rt.rs:605` | `MetaPedItems::listed` | Diagnostic metadata read alongside `items`/`layers`; harmless, keep for outfit diagnostics. |
  | `win/rt.rs:2097, 2197, 2252, 2296` | `discovered_ped_models`, `step_discovered_ped_model`, `sync_discovered_ped_cursor`, `nearest_other_ped_model` | Dormant since RC3 disabled unsafe local NPC `CHANGE_PLAYER_PED` swaps. Keep quarantined (never re-enable without verified ECS slot `0x25`+`0x30` safe path) or remove in a dedicated post-RC3 cleanup pass. Note: `export_ped_catalog` and `refresh_user_roster` still run once on settle (`win/game.rs:6739-6749`) — read-only/harmless sidecar export. |
  | `pool.rs:986` | `PopPool::drain_all` | Superseded by paced `schedule_drain_all` (`<= 1 / 250 ms` eviction) to avoid burst-destroy stalls; safe to remove once no tests reference it. |
- **Inert/superseded public APIs preserved for compatibility & tests:**
  - `MenuAction::{EnableExperimentalNpc, PrevCharacter, NextCharacter, RandomCharacter, AdoptNearbyNpc}` and `Game::exp_npc_opt_in` / `CoopMenu::exp_npc_opt_in`: intentionally fail-closed (`exp_npc_opt_in` always forced `false`, emitting `NPC SWAP DISABLED (SAFE)`) to keep `MENU_ROWS = 15` and IPC sandbox command handling backwards-compatible with live RC2 launchers.
  - `walk::downed_transition`: superseded at runtime by `walk::DownedMirrorLatch`, kept `pub` and exercised by existing unit tests.

### 4.2 `coop-launcher` Read-Only Audit
- **Automated Health:** `78 passed, 0 failed, 1 ignored` (`verify_local_campaign_copies`); **0 warnings, 0 errors** on both Linux and Windows MSVC Clippy (`--all-targets -- -D warnings`); zero `todo!()`/`unimplemented!()`. All 5 `allow(dead_code)` attributes in `bot.rs` are strictly `cfg_attr`-gated for non-Linux or non-test builds.
- **Concrete Findings to Address Before Final RC3 Release:**
  1. **HIGH — UI/DLL Mismatch on Safe Local NPC Identity (`crates/coop-launcher/src/main.rs:2320-2408`):**
     - The launcher still renders `[Experimental] Enable full NPC avatar swap` (`exp_npc_opt_in`), `Adopt Nearby (25 m)`, and the Extra slot notice claiming `"3rd/4th Extra Player Slot (Any): automatically uses a verified non-protagonist NPC ... Phone is blocked on NPCs"`.
     - In RC3 DLL, all local non-protagonist `CHANGE_PLAYER_PED` swaps fail closed (Extra players stay natively on their local protagonist with full Phone/Wallet/Melee and render as civilian NPCs remotely via `walk.rs`). Clicking these launcher buttons currently triggers a safe DLL refusal toast (`NPC SWAP DISABLED (SAFE)`), which works safely but confuses players. **Action for RC3 UI pass:** disable/hide the experimental swap controls and update the notice text to describe remote-only Extra NPC + `F1 -> LOOK` safe wardrobe.
  2. **MEDIUM — Session Secret Passed in Process Arguments (`crates/coop-launcher/src/config.rs:680, 732`):**
     - `build_server_args` and `build_client_args` pass `--secret <value>` via command-line arguments (redacted in UI logs by `process.rs:332`, but still visible to local process tables like `/proc/<pid>/cmdline`). Since `coop-server` and `coop-client` already support `--secret-stdin`, migrating launcher spawning to pipe secrets over stdin improves local host privacy.
  3. **LOW — Stale Comments & Test Name:**
     - `crates/coop-launcher/src/main.rs:950, 2142` still refer to in-game `F7` instead of `F1`.
     - `crates/coop-launcher/src/ipc_watch.rs` test name `ipc_monitor_maps_live_v27_shared_file_with_full_pool_u16_counts` references `v27` while testing `IPC v28`.

### 4.3 Packaging & Verification Scripts Read-Only Audit
Inspected `build-all.sh`, `package-all.sh`, `test-wine.sh`, `env-msvc.sh`, `packaging/windows/*`, `packaging/linux/*`, and `packaging/larp-coop-tune.example.txt`.

- **Verified Strengths:**
  - `build-all.sh` strictly enforces static CRT (`+crt-static`), zero network/GPU imports in `larp_coop.dll`, path remapping (`/src`, `/home/user`, `/cargo`, `/msvc`), and a Zero-Leak `strings` scan across all 7 binaries.
  - `package-all.sh` uses an explicit file allowlist (guaranteed exclusion of `target/rc2-hotfix`, logs, configs, or stray artifacts), deterministic `SOURCE_DATE_EPOCH` timestamps, root `0:0` ownership in `.tar.gz`, CRLF checks on Windows `.bat`/`.txt`, SHA-256 parity across both packages, and live Linux extracted smoke verification against `LARPC28` (`309_952` B).
  - `test-wine.sh` verifies Windows unit + `load_dll` tests, cross-boundary Linux <-> Wine IPC `v28` / Wire `v29` sync, and extracted Windows `.bat` smoke execution.
  - Existing `.local-beta4/dist/PACKAGES-SHA256SUMS.txt` verified **9/9 OK** (untouched).

- **Concrete Packaging Findings to Fix Before Next RC3 Packaging Pass:**
  1. **MEDIUM — Stale `v27` IPC Banner in Helper Scripts:**
     - `packaging/windows/check-status.bat:5` prints `"Status of the v27 shared file..."` and `packaging/linux/check-status.sh:2` comments `"Status of the v27 shared file..."` (actual IPC is `v28` / `LARPC28`).
  2. **MEDIUM — Stale Local NPC Swap Documentation in Packaged READMEs:**
     - `packaging/windows/README.txt:16-17` and `packaging/linux/README-LINUX.md:12` still advertise local Extra non-protagonist NPC swap and experimental full-NPC opt-in. Update both when packaging RC3.
  3. **MEDIUM — Blanket `taskkill` in `packaging/windows/host-primary.bat:40`:**
     - `taskkill /IM coop-server.exe /F` kills every `coop-server.exe` process on Windows rather than only the child started by that script.
  4. **LOW — Secret in CLI Arguments in Helper Scripts:**
     - `packaging/windows/{host-primary,join-secondary,run-server}.bat` and `packaging/linux/{host-primary,join-secondary,run-server}.sh` pass `--secret` on the command line rather than `--secret-stdin`.
  5. **LOW — `package-all.sh` Verification Coverage Gaps:**
     - Checks `coop-server --version` and `coop-client --version`, but not `coop-launcher --version` (or version string parity inside `README.txt` / `README-LINUX.md` / `check-status.*`), which allowed stale `v27` text in `check-status.*` to slip past packaging checks.

---

## 5. Sibling-Agent Boundary & Untouched Artifacts Summary
- **World-owned files NOT touched:** `crates/larp-coop-dll/src/full_pop.rs`, `crates/larp-coop-dll/src/win/world.rs`, `crates/coop-server/*`, `crates/coop-client/*`. (Note: World's active WIP currently has 1 failing bench test in `full_pop.rs:2998` and 2 clippy lints at `full_pop.rs:211` and `win/world.rs:37`; coordinate with World before final workspace RC3 packaging.)
- **Protected artifacts verified untouched:**
  - `target/rc2-hotfix/mods/larp_coop.dll`: `b0b18eb09dc4d57ac71b940fd2c7e058c2e2420062b3f68ef3e9251096cc7192`
  - `dist/PACKAGES-SHA256SUMS.txt`: `9/9 OK`
