# Safe Save Management Audit & Movement Cross-Review Handoff (`2.0.0-alpha.56`)

Living engineering audit and verification record for the Beta.1 hardening round on the local `2.0.0-alpha.56` working tree.

- **Scope:**
  1. Independent **read-only** cross-review of on-foot movement changes in `crates/larp-coop-dll/src/{walk.rs,loco.rs,ped_anim.rs,win/game.rs}` (against `qa/MOVEMENT_HANDOFF.md` and `qa/NETWORK_HANDOFF.md`), with focus on short-distance stuck-recovery false positives and jumps/snaps when exiting vehicles.
  2. Localized safe-save hardening strictly within `crates/coop-proto/src/save_sync.rs`, `crates/coop-launcher/src/mod_files.rs`, their save tests, and this document — using temporary directories only, with zero changes to missions, wire protocol, live saves, installations, permissions, or `dist/` packages.

---

## 1. Independent Cross-Review of On-Foot Movement Changes (Read-Only on DLL)

The end-of-coast sprint runaway fix (`B1-1`), pre-forget `OrderSnapshot` capture (`B2-1`), double scenario-exit fix (`B2-2`), `ladder_since_ms` reset across consecutive climbs (`B2-3`), and crouch fast-tap alignment (`B2-4`) are clean and well-scoped. Below are the prioritized concrete defects and regression risks identified in `crates/larp-coop-dll/src/{walk.rs,loco.rs,ped_anim.rs,win/game.rs}` (no DLL files were modified in this round).

### Priority 1 (High — Short-Distance Stuck Recovery False Positives)

1. **Ped-capsule collision loop inside the new `0.45..1.49 m` close band (`walk.rs:22,395-431` + `loco.rs:36-37,582-588` + `win/game.rs:3123-3139`):**
   - Two adult ped collision capsules in RAGE keep center-to-center distance around `~0.65–0.75 m` when a remote player walks onto the same spot as the local player (doorways, elevators, reviving, standing shoulder-to-shoulder).
   - Previously (`STUCK_GAP_M = 1.50 m`), `0.70 m` stayed peacefully outside stuck recovery. With the new `STUCK_CLOSE_GAP_M = 0.45 m`, `FootWalker` remains `Settling` (`0.70 > ARRIVE_M = 0.28 m`, so `is_walking() == true`) while capsule physics keeps the stand-in at `~0.70 m`, causing `StuckWatch` to relocate the stand-in onto `slot.pos` every `STUCK_CLOSE_MS + STUCK_RELOCATE_COOLDOWN_MS = 3.9 s` in an endless loop as physics shoves it back out.
2. **3D vs. 2D slope/curb mismatch and `< 0.30 m` legitimate settle deadband (`walk.rs:394-416` vs. `loco.rs:39,584-586`):**
   - `FootWalker` ignores vertical error until `|dz| > LEAVE_STAND_DZ_M (0.65 m)`, whereas `StuckWatch::step` measures 3D `far(here, target) >= 0.45 m`. On a sloped curb/porch where `gap_xy = 0.30 m` (still `Settling > ARRIVE_M 0.28 m`) and `|dz| = 0.40 m`, 3D `gap = 0.50 m >= 0.45 m` arms close-band recovery even though vertical settling is intentionally inactive.
   - Similarly, a ped legitimately settling from `0.72 m` to `0.46 m` (`0.26 m < STUCK_MOVED_M = 0.30 m`, e.g., stopped slightly short by `GO_STRAIGHT_SLIDE_M = 0.25 m`) never resets the anchor and triggers a micro-warp at `2.4 s`.
3. **Curved paths, obstacle skirting, and switchback stairs false-warp (`walk.rs:338-345,410-423`):**
   - `forward_progress` projects `here - anchor.at` strictly onto the straight line from `anchor.at` to `target`. On a tight loop/cornering arc, while skirting around a parked car/prop, or on a 180-degree switchback staircase (`|dz| >= 1.35 m && gap >= 2.2 m` where the lower flight moves horizontally away from the upper landing), the 3D dot product can be `<= 0` while the ped is walking smoothly at `1.5 m/s` — triggering `STUCK_FLOOR_MS (750 ms)` or `STUCK_CLOSE_MS (2400 ms)` false warps through stairs or around props. `StuckWatch` also does not check live ped speed (`velocity_of`) before declaring a ped stuck.

### Priority 1 (High — Jumps & Snaps When Exiting Vehicles)

4. **Spurious `TASK_JUMP` on the exact vehicle-exit tick (`win/game.rs:1589-1603` + `loco.rs:801-804,824-839`):**
   - When `BoardingStep::FinishExit { warp_out: false, cancel_entry: false }` runs, line `1601` calls `self.jump.reset()`, which resets `was_jumping = false` and `last_jump_ms = f64::MIN`, and **`FinishExit` does not `return`**.
   - Execution falls straight through on that same tick into `PedAnimArbiter::step` (`win/game.rs:1867`). If `pflag::JUMPING` is set on the exit/bail-out/truck-bed frame, `decision.mode` becomes `OnFootMode::Jump`, skipping `observe_remote`, and `self.jump.step` sees a false rising edge (`true && !false`) — firing `Native::TaskJump` right out of the vehicle door.
5. **`FinishExit` cuts off the tail of `CTaskExitVehicle` on the same tick (`win/game.rs:1589-1603` + `walk.rs:1773-1776`):**
   - `IsPedInAnyVehicle` flips `false` as soon as the ped detaches from the seat bone, before the door-step-out / roll / stand-up animation of `CTaskExitVehicle` completes.
   - Because `FinishExit` calls `self.on_tasks_cleared()` and falls directly into `drive_locomotion()` on the same tick, `FootWalker` immediately issues `TaskGoStraightToCoord` or `TaskStandStill(-1)`, snapping/cutting off the exit animation.
6. **`gap > warp_m` / `LargeGapAction::Teleport` and `EXIT_MAX_GAP_M` bypass post-vehicle-exit grace (`win/game.rs:1789-1839`, `walk.rs:91,1788-1790`):**
   - `pause_for_vehicle_exit(now)` sets `veh_grace_until`, not `paused_until`. Neither `LargeGapAction::Teleport` (`> 25 m`) nor soft/hard `gap > warp_m` (`15 m`) checks `vehicle_grace_active(now)`.
   - On high-speed bail-out (`> 9 m/s`) or a brief lag spike while exiting, `obs.gap_to_slot > EXIT_MAX_GAP_M (16 m)` skips `TASK_LEAVE_VEHICLE` entirely and invokes hard `place(id, slot.pos, slot.heading)`.
   - Additionally, `post_veh_grace_until_ms` is still refreshed inside `Avatar::fight()` (`win/game.rs:2051`, gated on `ctx.combat_on`) for `Entering`/`Seated`/`ON_DECK`, creating duplicated grace state that behaves differently when `combat_on` is `true` vs. `false`.

### Priority 2 (Medium — Secondary Transition Hazards)

7. **Curb-assist climb unguarded right after vehicle exit & blind to ambient traffic (`win/game.rs:1933-1936,1992-1998`):**
   - `run_climb_mode` curb-assist in `OnFootMode::Locomotion` is not suppressed during `vehicle_grace_active(now)`, and `near_vehicle` only checks `ctx.vehicle_slots` (shared vehicles), ignoring nearby ambient `PopVeh` traffic.
8. **1-tick visual pop on `put_keep_tasks` close-band stuck warp (`win/game.rs:3126-3128`):**
   - Relocating `0.45..1.49 m` via `put_keep_tasks` + `SetEntityHeading` + `return` leaves the obstacle-blocked `TASK_GO_STRAIGHT_TO_COORD` running for 1 tick while hard-snapping heading.

### Priority 3 (Low)

9. **Water-to-ladder retry clears tasks repeatedly while swimming (`ped_anim.rs:150`, `win/game.rs:2864-2873`):**
   - `should_clear_before_climb` returns `true` whenever `is_ladder && guard_swimming`, issuing `ClearPedTasks` again on `instant = true` ladder retries in water.

---

## 2. Safe Save Management Hardening (Non-Mission)

### Files Modified
- `crates/coop-proto/src/save_sync.rs`
- `crates/coop-launcher/src/mod_files.rs`
- `qa/SAVE_HANDOFF.md`

### Confirmed Defects (Reproduced in Temporary Directories Before Fixing)

1. **P0 — Stale `saves.solo-backup` silently reused across two consecutive cycles after failed post-restore cleanup (`save_sync.rs:447-461`, `mod_files.rs:330-352`):**
   - **Cause:** `restore_solo_saves` swallowed cleanup errors with `let _ = fs::remove_dir_all(&backup_dir);` after removing `saves.coop-synced.txt`. When cleanup failed (or crashed before deletion), Cycle 1's obsolete `saves.solo-backup` remained on disk without a sync marker. `inspect_saves_state` still reported `SavesCheck::Ready`, and on Cycle 2 `apply_bundle_to_saves` -> `backup_solo_saves` returned `BackupOutcome::PreservedExisting` and overwrote Cycle 2's newer solo campaign progress permanently.
   - **Before-fix failures:**
     - `save_sync::tests::stale_backup_without_marker_must_not_be_reused_across_two_consecutive_cycles`: `stale solo backup without active sync marker must be rejected, not reused as PreservedExisting`.
     - `mod_files::tests::launcher_detects_stale_backup_without_marker_and_partial_backup_tmp`: `stale saves.solo-backup without sync marker must report RecoveryRequired, got Ready { ... }`.
   - **Fix:**
     - `restore_solo_saves` now propagates `remove_backup` failures explicitly (never silently `let _ =`) and only attempts backup deletion after `replace_gameplay` cleanly removed `saves.sync-previous`.
     - `apply_bundle_to_saves` fails closed before touching `saves/` whenever `saves.solo-backup` exists without a valid regular `saves.coop-synced.txt` file (or when `saves.solo-backup` is empty/non-directory/symlink).
     - `mod_files::check_recovery_artifacts` now flags `stale_backup`, `backup_tmp_dir` (`saves.solo-backup.tmp`), and `invalid_marker` (non-file `saves.coop-synced.txt`), causing `inspect_saves_state` to return `SavesCheck::RecoveryRequired` and `resolve_saves_dir` to return `None` for both direct and linked save folders.

2. **P0 — Pre-existing unrelated paths and partial backup copies deleted or overwritten (`save_sync.rs:302-312,400-419`):**
   - **Cause:** `backup_solo_saves` unconditionally called `let _ = fs::remove_dir_all(&staging);` on `saves.solo-backup.tmp` and `let _ = fs::remove_dir_all(&backup_dir);` before rename; `has_solo_backup`, `read_sync_marker`, and `backup_solo_saves` followed symlinks (`is_dir()` / `read_to_string`); and mid-copy failures inside `backup_solo_saves` leaked partial `saves.solo-backup.tmp` directories.
   - **Before-fix failure:**
     - `save_sync::tests::preexisting_unrelated_paths_partial_backup_and_marker_rollback_never_delete_or_orphan`: `pre-existing saves.solo-backup.tmp must block backup`.
   - **Fix:** Added non-following `symlink_metadata` guards (`path_exists_no_follow`, `is_real_dir`, `is_real_file`). `backup_solo_saves` refuses any pre-existing `saves.solo-backup.tmp` or unexpected/empty/symlink `saves.solo-backup` without deleting it, uses exclusive `fs::create_dir(&staging)`, cleans up only the staging directory it created when copy/rename aborts, and refuses direct invocation on a symlinked `saves/` path. `has_solo_backup` and `read_sync_marker` reject symlinks.

3. **P0 — Marker/rollback failure hazards, orphaned first-sync backups, and dangling symlink overwrites (`save_sync.rs:347-396,423-443`):**
   - **Cause:**
     - `previous.try_exists()?` returned `false` for dangling symlinks at `saves.sync-previous`, and pre-existing `saves.sync-marker-pending` / non-file `saves.coop-synced.txt` were not rejected before moving `live` or creating `saves.solo-backup`.
     - If marker update failed AND `fs::rename(&previous, live)` failed during rollback, the outer error cleanup ran `let _ = fs::remove_dir_all(&stage)`, destroying staged data while `live` was missing.
     - `let _ = fs::remove_dir_all(&previous)` silently hid post-commit cleanup failures (allowing `restore_solo_saves` to delete `saves.solo-backup` while `saves.sync-previous` remained).
     - A clean rollback during a first-time `apply_bundle_to_saves` left behind a freshly-created `saves.solo-backup` (and `saves.sync-marker-pending`) with no sync marker.
   - **Fix:**
     - Preflight checks all reserved sibling paths (`saves.sync-previous`, `saves.sync-stage`, `saves.sync-marker-pending`, `saves.solo-backup.tmp`) with non-following `symlink_metadata`, and rejects non-file `saves.coop-synced.txt` before touching `live`.
     - Explicit two-step rollback tracks `live_intact`: if either rollback rename fails, BOTH `saves.sync-previous` and `saves.sync-stage` (and `saves.solo-backup`) are preserved untouched and named in the error; only when `live` is confirmed cleanly restored are `stage`, the newly-created `pending` marker, and a backup freshly created by *that* failed `apply_bundle_to_saves` call removed (`PreservedExisting` backups are never touched).
     - `remove_previous` failure is now propagated explicitly instead of swallowed.

---

## 3. Verification Evidence (Offline, Post-Final Edit)

All save tests ran exclusively inside isolated temporary directories (zero real saves touched; zero permissions mutated; zero wire format changes; no packaging or soak run).

| Check | Command | Result |
|---|---|---|
| `coop-proto` offline tests (incl. 3 new save-sync suites) | `cargo test --locked --offline -p coop-proto` | **PASS** — `46` unit + `11` `locomotion_audit` passed (`0` failed, `0` ignored) |
| `coop-launcher` offline tests (incl. new stale-backup / linked / 2-cycle suite) | `cargo test --locked --offline -p coop-launcher` | **PASS** — `65` passed, `0` failed, `1` ignored (pre-existing local-fixture test) |
| Linux strict Clippy | `cargo clippy --locked --offline -p coop-proto -p coop-launcher --all-targets -- -D warnings` | **PASS** — `0` warnings (`1.12s`) |
| Windows MSVC strict Clippy | `cargo clippy --locked --offline --target x86_64-pc-windows-msvc -p coop-proto -p coop-launcher --all-targets -- -D warnings` | **PASS** — `0` warnings (`1.64s`) |
| Zero-Leak hygiene check | `rg` scan for host paths and trailing whitespace across modified files | **PASS** — `0` matches |

### New / Strengthened Save Regressions Added
- `coop_proto::save_sync::tests::stale_backup_without_marker_must_not_be_reused_across_two_consecutive_cycles`
- `coop_proto::save_sync::tests::preexisting_unrelated_paths_partial_backup_and_marker_rollback_never_delete_or_orphan`
- `coop_proto::save_sync::tests::injected_cleanup_marker_and_rollback_failures_preserve_all_recovery_data`
- `coop_launcher::mod_files::tests::launcher_detects_stale_backup_without_marker_and_partial_backup_tmp` (covers direct + symlinked linked folders, two consecutive cycles with different solo content, unrelated sibling files, stale post-restore backup, and partial `saves.solo-backup.tmp`)
- `coop_launcher::mod_files::tests::interrupted_staged_swap_is_detected_and_blocks_launch_for_direct_saves` (strengthened to assert zero orphaned `saves.solo-backup`, `invalid_marker` detection, AND `pending_marker` detection)

---

## 4. Follow-Up Save Hardening Round (`SA-1` through `SA-6` from `qa/MOVEMENT_HANDOFF.md` Section 8)

All 6 findings (`SA-1`..`SA-6`) identified in `qa/MOVEMENT_HANDOFF.md` Section 8 were reproduced in isolated temporary directories before editing production logic, resolved strictly inside `crates/coop-proto/src/save_sync.rs` and `crates/coop-launcher/src/mod_files.rs`, and verified with Linux tests + Linux & Windows MSVC strict Clippy.

### 4.1 Pre-Fix Reproduction Evidence (Temp Directories Only)
Before modifying production code, two repro tests were executed and failed exactly as audited:
1. `cargo test --locked --offline -p coop-proto -- sa1_to_sa6_regression_repro_in_temp_dirs`:
   - Panicked at `SA-1`: `sibling profile_b must create its OWN solo backup instead of reusing profile_a's (ApplyOutcome { ..., backup: PreservedExisting(".../shared/saves.solo-backup") })`.
2. `cargo test --locked --offline -p coop-launcher -- sa4_and_sa6_launcher_repro_blocks_all_recovery_dangling_parent_and_disabled_overwrite`:
   - Panicked at `SA-6`: `stale backup recovery state must block game launch, got RecoveryRequired(...)` (`launch_block_reason()` returned `None`).

### 4.2 Before/After Resolution Summary (`SA-1`..`SA-6`)
| ID | Severity | Defect (Before) | Localized Fix (After) | Verification Tests |
|---|---|---|---|---|
| `SA-1` | High | Sibling backup/marker/staging names used hardcoded `saves.*` via `with_file_name`, causing two linked targets in one parent folder (`profile_a`, `profile_b`) to share `saves.solo-backup`, skip backing up `profile_b`, and permanently delete `profile_b`'s solo save. | Scoped all sibling paths by target basename (`<name>.solo-backup`, `<name>.coop-synced.txt`, `<name>.sync-stage`, `<name>.sync-previous`, `<name>.sync-marker-pending`, `<name>.solo-backup.tmp`) — remaining literally `saves.*` for standard `saves` folders. Added `inspect_legacy_siblings`: cleanly preserves/restores **unambiguous** pre-upgrade legacy `saves.*` on a sole non-`saves` target, and **fails closed without deleting or overwriting anything** (`Err` / `SavesCheck::RecoveryRequired`) whenever legacy `saves.*` ownership is ambiguous (e.g. multiple sibling save folders, mixed scoped+legacy, or incomplete/swap artifacts). | `save_sync::tests::sa1_to_sa6_regression_repro_in_temp_dirs`, `save_sync::tests::legacy_saves_compatibility_restores_unambiguous_and_stops_on_ambiguous`, `mod_files::tests::linked_sibling_profiles_and_legacy_ambiguity_in_launcher` |
| `SA-2` | High | `pack_saves_dir` / `collect_files_recursive` swallowed `read_dir`, entry, and `file_type()` errors (and skipped symlinks and leading-zero `v01` folders), allowing valid-BLAKE3 truncated bundles to overwrite Guest saves. | Propagates `?` on `read_dir`, directory entries, and non-following `symlink_metadata`, rejects symlinks/reparse points/non-UTF8 entries inside `saves/`, packs `v01`/`V3` by original `PathBuf`, and fails closed on duplicate numeric versions (`v1` + `v01`). | `save_sync::tests::sa1_to_sa6_regression_repro_in_temp_dirs`, `save_sync::tests::pack_saves_dir_rejects_unreadable_entries_symlinks_and_ambiguous_versions` |
| `SA-3` | Medium | Case-sensitive `SettingsProfileSettings~` and temp-segment checks allowed case-variant bundle paths (`settingsprofilesettings~111/v99/0`) to bypass `validate_rel_path` and override Guest settings on case-insensitive Windows filesystems. | Made `is_profile_settings_segment`, `is_temp_segment`, and `is_reserved_save_name` ASCII case-insensitive (`starts_with_ignore_ascii_case` / `ends_with_ignore_ascii_case`), protecting Guest profile settings regardless of casing. | `save_sync::tests::sa1_to_sa6_regression_repro_in_temp_dirs`, `save_sync::tests::case_insensitive_profile_settings_and_restore_marker_rollback_are_protected` |
| `SA-4` | Medium | `inspect_save_target` checked `path.is_symlink()`, missing Windows NTFS directory junctions / reparse points (`IO_REPARSE_TAG_MOUNT_POINT`), and `is_real_dir`/`is_real_file` did not reject reparse points explicitly on Windows. | Added `is_link_meta` / `is_reparse_point_meta` (`FILE_ATTRIBUTE_REPARSE_POINT = 0x0400` on `#[cfg(windows)]`) across `save_sync.rs` and `mod_files.rs` (`inspect_save_target`, `resolve_dangling_link_target`, `linked_target_entries_valid`, `copy_selected`, `collect_files_recursive`, `is_real_dir`, `is_real_file`). Rejected reserved-suffix linked targets (`*.solo-backup`, etc.) and nested linked XUID folders. | `mod_files::tests::linked_sibling_profiles_and_legacy_ambiguity_in_launcher`, Windows MSVC `--all-targets` Clippy |
| `SA-5` | Medium | Public `restore_solo_saves` did not verify an active sync marker before replacing `saves/`, unlike `apply_bundle_to_saves`. | `restore_solo_saves_with` now requires a valid regular non-empty sync marker before swapping (refusing stale marker-less backups without touching `saves/` or backup), while preserving full rollback on `remove_marker` failure. | `save_sync::tests::sa1_to_sa6_regression_repro_in_temp_dirs`, `save_sync::tests::case_insensitive_profile_settings_and_restore_marker_rollback_are_protected` |
| `SA-6` | Low | `blocks_game_launch()` skipped `pending_marker`/`backup_tmp_dir`/`stale_backup`/`invalid_marker`; broken primary `data/7952987A` symlinks silently fell back to `amd/` or `Ready`; `disable_conflicting_mods` silently overwrote pre-existing `.disabled` files; `has_solo_backup` accepted empty subdirectory trees. | `blocks_game_launch()` now blocks on all recovery/ambiguous states (boxed `SavesCheck::RecoveryRequired(Box<SavesRecoveryState>)` to satisfy strict Windows enum-size lint); `check_broken_data_root` fails closed on broken preferred `data/7952987A` links; `disable_conflicting_mods` refuses to overwrite existing `.disabled` files (`AlreadyExists`); `has_solo_backup` recursively verifies at least one real gameplay file (`dir_has_gameplay_file`); empty/whitespace markers flag `invalid_marker`. | `save_sync::tests::sa1_to_sa6_regression_repro_in_temp_dirs`, `mod_files::tests::sa4_and_sa6_launcher_repro_blocks_all_recovery_dangling_parent_and_disabled_overwrite` |

### 4.3 Verification Evidence (Offline, Temp Dirs Only)
| Check | Command | Result |
|---|---|---|
| `coop-proto` offline tests | `cargo test --locked --offline -p coop-proto` | **PASS** — `50` unit + `11` `locomotion_audit` = **`61` passed** (`0` failed, `0` ignored) |
| `coop-launcher` offline tests | `cargo test --locked --offline -p coop-launcher` | **PASS** — **`67` passed**, `0` failed, `1` ignored (pre-existing local-fixture test) |
| Linux strict Clippy | `cargo clippy --locked --offline -p coop-proto -p coop-launcher --all-targets -- -D warnings` | **PASS** — `0` warnings, `0` errors |
| Windows MSVC strict Clippy | `MSVC_SYSROOT=<msvc-sysroot> cargo clippy --locked --offline --target x86_64-pc-windows-msvc -p coop-proto -p coop-launcher --all-targets -- -D warnings` | **PASS** — `0` warnings, `0` errors |
| Downstream workspace check | `cargo check --locked --offline -p coop-server -p coop-client` | **PASS** — `0` errors, `0` warnings |
| Zero-Leak hygiene check | `rg` scan for host paths and third-party identifiers across modified files | **PASS** — `0` matches |

### 4.4 Residual Risks & Real Validation Status
- **Validation status:** Verified strictly via offline deterministic temp-directory unit tests on Linux plus Windows MSVC cross-compilation & strict Clippy. **Not yet executed live on a Windows NTFS volume, no real user saves touched, no game launched, no release packages rebuilt.**
- **Residual risks (explicitly tracked):**
  1. **Real Windows NTFS junction (`mklink /J`) runtime verification:** The `FILE_ATTRIBUTE_REPARSE_POINT` path compiles cleanly under `x86_64-pc-windows-msvc` with 0 warnings, but actual `fs::canonicalize` / `fs::read_link` behavior on live NTFS junctions (including `\??\` verbatim target prefixes and broken junctions) still requires a live Windows NTFS smoke test.
  2. **Cross-process concurrency / antivirus file locking on Windows:** Staging uses exclusive `fs::create_dir`, preventing concurrent swaps from clobbering each other, and swap/rollback errors fail closed preserving recovery artifacts; however, transient Windows Defender or Explorer locks during `remove_previous` or `remove_backup` will still legitimately surface `RecoveryRequired` until the user clears the lock and inspects.
  3. **Legacy `NoLocalSave` marker behavior (intentional conservative choice):** When a fresh Guest has zero prior local saves (`BackupOutcome::NoLocalSave`), `saves.coop-synced.txt` is still written so the launcher UI displays the active synced digest; if the user later plays solo on that synced save and syncs again, the second sync backs up the active `saves/` tree conservatively rather than risking silent loss of progress played between sessions.
  4. **Read-only files inside `saves/` on Windows:** `fs::copy` preserves read-only attributes; if a user manually sets `READONLY` on save files, post-swap `remove_dir_all(&previous)` on Windows may fail and transition cleanly to `RecoveryRequired` without deleting live saves.

---

## 5. Opt-In Campaign-Copy Verification & `scoped_sibling_path` Edge-Case Hardening

### 5.1 Read-Only Verification via `verify_local_campaign_copies`
1. **Source safety audit:** Verified `coop_launcher::mod_files::tests::verify_local_campaign_copies` (`mod_files.rs:970-1009`) copies `QA_GUEST_SAVES` and `QA_HOST_SAVES` read-only into an isolated temp directory (`temp_dir("local-copies")`), runs linked-symlink resolution, 2x `apply_bundle_to_saves`, and `restore_solo_saves` solely on those temp copies, prints only file counts (zero account IDs or save names), and deletes only the temp directory.
2. **Test execution (post-final edit):**
   - `QA_GUEST_SAVES=<read-only-guest-fixture> QA_HOST_SAVES=<read-only-host-fixture> cargo test --locked --offline -p coop-launcher verify_local_campaign_copies -- --ignored --nocapture` -> **PASS** (`Verified 38 host and 46 guest gameplay files`, `0.05s`).
3. **Cryptographic source integrity (before vs. after — zero account IDs or filenames logged):**
   - Guest fixture tree: `is_symlink=True`, `link_hash=b83c2dcf44043047`, `files=50`, `tree_sha256=fce2b2b042a526f704336cab54c323ec99f8a96731fea56b3a85f5df55048b28` (**identical before and after**).
   - Host fixture tree: `is_symlink=False`, `link_hash=none`, `files=42`, `tree_sha256=097f40ee3c628c5a3ea29ab0d0369a630f0071e15c5369d3e38457b0f270a46d` (**identical before and after**).

### 5.2 `scoped_sibling_path` Self-Aliasing & Auxiliary-Name Collision Hardening
- **Confirmed integrity hazards (reproduced in temp dirs before fixing):**
  1. `scoped_sibling_path` previously returned `saves_dir.to_path_buf()` whenever `file_name().and_then(|n| n.to_str())` was `None` (non-UTF-8 basename, `/`, `.`, `..`, `""`, or `a/b/..`), causing `solo_backup_dir(p) == p`, `has_solo_backup(p)` to falsely report `true` on the live directory itself, and `mod_files::check_recovery_artifacts` to populate every recovery field with `active_dir` itself.
  2. Trailing `/.` segments (`<dir>/.`) were normalized away by `Path::file_name()` without rejecting non-canonical input.
  3. On case-sensitive Unix filesystems, `inspect_legacy_siblings` matched `base_name.eq_ignore_ascii_case("saves")` and `seg.eq_ignore_ascii_case(base_name)`, allowing an uppercase `SAVES` directory to ignore legacy `saves.*` and treating distinct sibling `PROFILE` as the same directory as `profile`; relative paths (`Path::new("shared_saves")`) also yielded empty `parent()` where `fs::read_dir("")` failed.
  4. `has_solo_backup` and `read_sync_marker` did not fail closed when `inspect_legacy_siblings` reported `AmbiguousOrRecovery`.
- **Minimal localized fixes (`save_sync.rs` + `mod_files.rs`):**
  - Added `pub fn validate_save_root_name(saves_dir: &Path) -> io::Result<&str>` and internal `checked_sibling_path`, rejecting empty paths, root paths, `.`, `..`, raw trailing `/.` and `/..`, non-UTF-8 basenames, and reserved/auxiliary names (`saves.*`, `*.solo-backup`, `*.solo-backup.tmp`, `*.coop-synced.txt`, `*.sync-stage`, `*.sync-previous`, `*.sync-marker-pending`).
  - Updated `scoped_sibling_path` so non-UTF-8 normal basenames append suffixes via `OsString` (never self-aliasing) and degenerate root/dot/empty paths return an empty non-existent `PathBuf::new()` instead of `saves_dir` itself.
  - Gated `has_solo_backup`, `read_sync_marker`, `inspect_legacy_siblings`, `backup_solo_saves_with`, `replace_gameplay_with`, `apply_bundle_to_saves_with`, `restore_solo_saves_with`, `mod_files::inspect_save_target`, `linked_target_location_safe`, and `check_recovery_artifacts` on `validate_save_root_name` / `checked_sibling_path`.
  - Fixed case-sensitive Unix comparisons (`==` on Unix vs `eq_ignore_ascii_case` on Windows) and empty relative `parent()` (`Path::new(".")`) in `inspect_legacy_siblings`.

### 5.3 Updated Post-Fix Verification Matrix
| Check | Command | Result |
|---|---|---|
| `coop-proto` offline tests | `cargo test --locked --offline -p coop-proto` | **PASS** — `51` unit + `11` `locomotion_audit` = **`62` passed** (`0` failed, `0` ignored) |
| `coop-launcher` offline tests | `cargo test --locked --offline -p coop-launcher` | **PASS** — **`67` passed**, `0` failed, `1` ignored |
| Opt-in campaign-copy roundtrip (read-only sources) | `QA_GUEST_SAVES=<guest> QA_HOST_SAVES=<host> cargo test --locked --offline -p coop-launcher verify_local_campaign_copies -- --ignored --nocapture` | **PASS** — `Verified 38 host and 46 guest gameplay files`, both source SHA-256 hashes & symlink unchanged |
| Linux strict Clippy | `cargo clippy --locked --offline -p coop-proto -p coop-launcher --all-targets -- -D warnings` | **PASS** — `0` warnings, `0` errors |
| Windows MSVC strict Clippy | `MSVC_SYSROOT=<msvc-sysroot> cargo clippy --locked --offline --target x86_64-pc-windows-msvc -p coop-proto -p coop-launcher --all-targets -- -D warnings` | **PASS** — `0` warnings, `0` errors |
| Zero-Leak hygiene check | `rg` scan for host paths, account IDs, and third-party identifiers across modified files | **PASS** — `0` matches |

---

## 6. Real End-to-End Loopback Campaign Save-Sync Validation (Host Launcher -> `coop-server` -> Guest Launcher)

### 6.1 Non-GUI Integration Strategy & Scope
- Exercised the **real** campaign save-sync pipeline end-to-end strictly over loopback (`127.0.0.1` ephemeral ports) using only isolated synthetic temporary save trees (cleaned via RAII `Drop` guards) and ephemeral per-test secrets — with zero GUI, zero game launch, zero protocol/wire changes (`proto v25`, `CSAVBND1`), and zero access to real user saves:
  1. **`crates/coop-server/tests/save_sync_e2e.rs` (real compiled `coop-server` binary):** Spawns `CARGO_BIN_EXE_coop-server` on free TCP+UDP loopback ports in both `--save-dir <host_saves>` mode and dedicated (no `--save-dir`) upload mode, driving real BLAKE3 challenge-response `query_remote_save`, `download_remote_save`, `upload_remote_save`, `apply_bundle_to_saves`, and `restore_solo_saves`, plus an authenticated loopback fault-injecting relay for mid-stream truncated / 1-byte corrupted `OP_UPLOAD` packets.
  2. **`crates/coop-launcher/src/main.rs` (`#[cfg(test)]`, real headless `LauncherApp`):** Exercises the actual non-GUI launcher APIs directly (`config::build_server_args`, `mod_files::inspect_saves_state`, `SavesCheck::launch_block_reason`, `LauncherApp::refresh_dll_status`, `LauncherApp::sync_host_save_now`, `LauncherApp::push_host_save_to_server`, `LauncherApp::try_auto_restore_solo_save`, `LauncherApp::restore_solo_save_now`, `LauncherApp::stop_session`, and `AutoSaveRestoreWatch`) against a loopback `serve_save_sync_conn` server mirroring `coop-server/src/save_srv.rs`, covering both direct and Unix-symlinked save trees.
  3. **`crates/coop-proto/src/save_sync.rs` (`#[cfg(test)]`):** Adds wire-level regressions for mid-payload truncated and 1-bit corrupted downloads/uploads over real loopback TCP plus uncommitted `.new` staging exclusion in `pack_saves_dir`.

### 6.2 Minimal Integrity Fix Found During Audit
- **Pre-launch auto-sync fail-closed on transfer corruption/truncation (`crates/coop-launcher/src/main.rs`):**
  - **Finding:** `LauncherApp::sync_host_save_now(true)` (invoked during `launch_larp()` when `auto_sync_save` is enabled) previously skipped save sync and returned `true` for every non-`PermissionDenied` download error — including `ErrorKind::InvalidData` (BLAKE3 digest mismatch / malformed bundle) and `ErrorKind::UnexpectedEof` (interrupted mid-stream download). While Guest's disk was untouched (no partial copy applied), returning `true` allowed `launch_larp()` to proceed silently on Guest's unbacked-up solo save (or a stale earlier co-op save).
  - **Minimal fix:** Treat `PermissionDenied | InvalidData | UnexpectedEof` as fatal sync errors (`return false`, `ACCENT_RED` warning) even when `quiet_if_unavailable == true`, while keeping genuine unavailability (`NotFound` when Host has not shared a save, `ConnectionRefused` / `TimedOut`) as a quiet skip that leaves Guest saves untouched. No wire protocol or network interface change.

### 6.3 Verified End-to-End Guarantees
- **Two sessions, exit, Host advancement & resume:** Session 1 sync -> exit & byte-for-byte solo restore -> Host advances campaign on disk while `coop-server` stays running (new `v<N>` version + new container, ignoring uncommitted `.new`/`.tmp` folders) -> Session 2 immediately receives updated digest & files -> exit restores Guest's original solo campaign from before Session 1.
- **Guest settings & solo save preservation:** Both canonical (`SettingsProfileSettings~*`) and mixed-case (`settingsprofilesettings~*`) Guest profile settings survive every sync/restore byte-for-byte; Host's `SettingsProfileSettings~*` is never packed or copied onto Guest; Guest's original solo save is restored byte-for-byte after every session.
- **Idempotent repeat sync:** Repeating sync while already synced (both identical bundle and updated mid-session Host bundle without restoring in between) returns `BackupOutcome::PreservedExisting` and never overwrites Guest's original `*.solo-backup`.
- **Dedicated server `OP_UPLOAD` flow & precedence:** Real `coop-server` without `--save-dir` starts with `available == false` (`NotFound`), accepts Host uploads via `LauncherApp::push_host_save_to_server` / `upload_remote_save`, rejects authenticated truncated or 1-byte corrupted uploads without clobbering an already stored valid bundle, and continues serving cleanly. (Operational note: in `save_srv.rs`, once an uploaded bundle is stored in memory it takes precedence over `--save-dir` until a new upload or server restart.)
- **Connection, auth & unsafe-host failures:** Closed loopback port, wrong ephemeral secret (`PermissionDenied`), empty server (`NotFound`), and a symlink injected inside Host's `--save-dir` (Unix) all fail cleanly without creating backups/markers or altering Guest saves (both before sync and while already synced).
- **Interrupted save/transfer without partial copy:** Mid-stream truncated downloads (`UnexpectedEof`), 1-byte corrupted wire payloads (`InvalidData`), direct apply of truncated/corrupted bytes, and interrupted disk-swap artifacts (`*.sync-stage` / `*.sync-previous`) all fail closed without applying partial copies, block launch (`launch_block_reason()`), halt auto-restore retries, and cause `config::build_server_args` to omit `--save-dir`.

### 6.4 Verification Matrix
| Check | Command | Result |
|---|---|---|
| `coop-proto` offline tests | `cargo test --locked --offline -p coop-proto` | **PASS** — `52` unit + `11` `locomotion_audit` = **`63` passed** (`0` failed, `0` ignored) |
| `coop-server` offline tests (incl. real binary loopback E2E) | `cargo test --locked --offline -p coop-server` | **PASS** — `78` unit + `1` `cli` + `3` `save_sync_e2e` = **`82` passed** (`0` failed, `0` ignored; `save_sync_e2e` `1.54s`) |
| `coop-launcher` offline tests (incl. headless `LauncherApp` loopback E2E) | `cargo test --locked --offline -p coop-launcher` | **PASS** — **`69` passed**, `0` failed, `1` ignored (`verify_local_campaign_copies`) |
| Linux strict Clippy | `cargo clippy --locked --offline -p coop-proto -p coop-server -p coop-launcher --all-targets -- -D warnings` | **PASS** — `0` warnings, `0` errors |
| Windows MSVC strict Clippy | `MSVC_SYSROOT=<msvc-sysroot> cargo clippy --locked --offline --target x86_64-pc-windows-msvc -p coop-proto -p coop-server -p coop-launcher --all-targets -- -D warnings` | **PASS** — `0` warnings, `0` errors |
| Zero-Leak hygiene check | `rg` scan across all modified/added test and doc files | **PASS** — `0` matches |

### 6.5 Remaining Limits (Explicitly Unverified)
1. **Engine mission / campaign save content semantics:** All loopback tests verify byte-for-byte transport, BLAKE3 integrity, container version selection (`v<N>`), settings exclusion, backup/restore, and recovery fail-closed guarantees on synthetic XGameSave directory trees. They do **not** launch the game engine or validate how the engine parses mission progress, story flags, or cross-player quest state inside the opaque save payloads.
2. **Live Windows NTFS & process-lock behavior:** Windows MSVC compilation and strict Clippy pass with `0` warnings, but live runtime execution on a real Windows NTFS volume (NTFS junctions via `mklink /J`, antivirus/Explorer transient locks during swap cleanup, and `tasklist`-based `is_larp_running`) remains pending live Windows testing.
3. **Live GUI & visual co-op verification:** No graphical `eframe` window was opened, no game instance was launched, no release packages (`dist/`) were rebuilt, and no live visual/in-game campaign co-op playtest has been executed yet.
