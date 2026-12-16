# Hotfix `2.0.0-beta.3.1` — Fail-Closed Vehicle Control, Type Safety & Isolated Packaging

- **Workspace:** Isolated local hotfix copy (`.local-beta3-hotfix/`); original `2.0.0-beta.3` repository source tree, original `dist/` packages (`9/9 OK`), backups, campaign saves, recordings, and active launcher configuration remain completely untouched.
- **Version & Compatibility:** `2.0.0-beta.3.1` across all `6` workspace crates (`Cargo.toml` + `Cargo.lock`). Protocol **`v28`** and IPC **`v27`** (`LARPC27`, `309_952` B) remain **100% wire- and ABI-compatible** with `2.0.0-beta.3`.
- **Companion network report:** See [`qa/HOTFIX_NETWORK.md`](HOTFIX_NETWORK.md) for the capability-based server/client/bot authority hotfix (`coop-server`, `coop-client`, `qa-peer`), which landed at `13:47–13:49` **before** packaging (`13:52`, `0` newer `.rs` files after packaging).
- **Packaging status:** **Packaged & verified locally inside `.local-beta3-hotfix/dist/` (not published)**, with a private standalone Linux runnable directory staged outside git.

---

## 1. Root Cause Addressed (DLL)

Live `2.0.0-beta.3` free-roam testing hit a fatal `0xc0000005` (`read 0x28: nothing mapped there`, `rcx = 0`) crash at `title+0x4ec2f65` (`FUN_144ec2f60 + 0x5`), `68 ms` after an `Owner -> Mirror` Full-population in-place vehicle adoption handover (see [`LOCAL_BETA3_LIVE.md`](LOCAL_BETA3_LIVE.md)):

- **Proven crash stack:** `#0 title+0x4ec2f65` (`mov eax, [rcx+0x28]`, `rcx=0`) <- `#1 +0x5299cd6` <- `#2 +0x5299a70` (`SetVehControlProp`) <- `#3 +0x4a9c293` (`FUN_144a9c210`, `SetVehicleSteerBias` inner) <- `#4 +0x4a94938` (`SetVehicleSteerBias` native handler) <- `#5 larp_coop.dll+0xc5781` (`win::rt::call`) <- `#6 larp_coop.dll+0x51e7a` (`win::world::steer_mirror_vehicle`, `world.rs:3455`) <- `#7 larp_coop.dll+0x5c227` (`World::tick`).
- **Engine defect in build `1.0.2.1`:** Exhaustive 60-native decompilation audit confirmed that **two** vehicle natives invoke `GetVehControlComp` (`FUN_144ec2d10`, ECS Component `0x0C`) **without** checking the returned pointer for `NULL`:
  1. `SetVehicleSteerBias` (`+0x4a94900` -> `FUN_144a9c210`)
  2. `SetVehicleHandbrake` (`+0x4a93540` -> `FUN_145e8b6b0` -> `FUN_145299b00`)
- **DLL flaws in `2.0.0-beta.3`:**
  1. `rt::set_vehicle_controls` returned a plain `bool`, conflating *"ECS sites unavailable"* with *"this live vehicle genuinely lacks Component `0x0C`"*. Callers then fell back to unchecked `Native::SetVehicleSteerBias` and called `Native::SetVehicleHandbrake` across all `10` sites (`world.rs`, `vehicles.rs`, `game.rs`).
  2. Unknown engine `vehicle_type` values (`VehicleKind::from_vehicle_type == None`, e.g., trailers or rail cars) silently defaulted to `VehicleKind::Ground`, assuming unknown vehicles were wheeled cars.
  3. Cached vehicle pool pointers (`owner_id_to_veh_rec`, dormant recycle pool records, and `Proxy.record` / `Owned.record`) were not consistently re-verified against `script_id(record) == Some(id)` across transitions.

---

## 2. Minimal Fail-Closed DLL Changes (`.local-beta3-hotfix/crates/larp-coop-dll/`)

Zero new direct memory writes were introduced; all valid vehicles with Component `0x0C` retain their full native steering, throttle, brake, and handbrake controls.

| File | Summary of Changes |
| --- | --- |
| `src/vehicle.rs` | Added pure, unit-tested fail-closed types and gates: `VehicleControlComp::{Present, Absent, Unknown}`, `VehicleControlWrite::{Applied, NoControlComponent, UnknownOrUnavailable}`, `LocalVehicleCaps`, `allow_vehicle_control_native`, `should_invoke_steer_bias_fallback` (always `false`), `should_invoke_handbrake_native`, `resolve_live_vehicle_kind` (never defaults `None` to `Ground`), and `record_matches_entity`. Added 4 deterministic unit regression tests covering absent/unknown/valid Component `0x0C`, unknown vehicle types, stale pool slots, and a 66-vehicle `Owner -> Mirror` rotation mix. |
| `src/win/rt.rs` | Added `vehicle_control_comp(veh_ptr) -> VehicleControlComp`; upgraded `set_vehicle_controls(...) -> VehicleControlWrite` (exact same verified `SetVehControlProp` writes, zero new writes); added `live_vehicle_record`, `local_vehicle_caps`, centralized fail-closed `set_vehicle_handbrake_safe` (invokes `Native::SetVehicleHandbrake` **only** when `VehicleControlComp::Present`), and `clear_vehicle_controls_safe`. |
| `src/win/world.rs` | Removed all unguarded `SetVehicleSteerBias` and `SetVehicleHandbrake` calls in `steer_mirror_vehicle` (fail closed on `NoControlComponent` & `UnknownOrUnavailable`, zero redundant handbrake native when `Applied`). Added `MirrorVeh.local_kind` + `LocalVehicleCaps` gating `unanchor_boat`, `SetVehicleOnGroundProperly`, `IsVehicleOnAllWheels`, ground-Z probe, and `SetVehicleForwardSpeed` (never assumes unknown is a car). Added `record_matches_entity` / `live_vehicle_record` checks and fail-closed control clear on `Owner -> Mirror` exact-ID adoption, dormant pool recycling, `Mirror -> Owner` adoption, `Mirror -> Solo` release, and dormant parking. Updated `maybe_scan_nearby_unbound_vehicles` and `scan_owner_world` (before `vehs_eligible`, counted in `excl_non_human_or_invalid`) to avoid assuming unknown `vehicle_type` or Component-`0x0C`-less vehicles are drivable cars. |
| `src/win/vehicles.rs` | Protected all shared-vehicle paths (`let_go`, `local_driver` handoff, boarding `set_handbrake`, `step_proxy` steering, and `Owned` scan): removed every direct `SetVehicleSteerBias` call, routed boarding `set_handbrake` through fail-closed `rt::set_vehicle_handbrake_safe`, validated `record` freshness via `rt::live_vehicle_record`, and added `Proxy.local_kind` + `LocalVehicleCaps` so unknown vehicle types are never treated as wheeled cars. |
| `src/win/game.rs` | Routed all 3 local mute-freeze `SetVehicleHandbrake` sites (`restore_muted_entities` and mute vehicle transitions) through centralized fail-closed `rt::set_vehicle_handbrake_safe`. |

---

## 3. Packaged `2.0.0-beta.3.1` Artefacts & SHA-256 Manifest (`.local-beta3-hotfix/dist/`)

All `9/9` artefacts passed `sha256sum -c dist/PACKAGES-SHA256SUMS.txt` (`0` `.rs` modifications after packaging; includes both DLL hotfix and [`qa/HOTFIX_NETWORK.md`](HOTFIX_NETWORK.md) server/client/bot hotfix):

| Artefact | Size (bytes) | SHA-256 |
| --- | ---: | --- |
| `dist/larp-coop-windows-x86_64.zip` | `6,081,958` | `18cfaca4b359c4b8a37514fb7a0e87643dc524b3e44226fd6cd862e6dab3096b` |
| `dist/larp-coop-linux-x86_64.tar.gz` | `6,906,877` | `348b4a30352a00b300c9c8ce088a7645721a5abef98dca61863df4167a311c21` |
| `dist/shared/larp_coop.dll` | `1,752,064` | `e456d806387774b1e1adc4a19b7f51d8098097699dccdfb27ce2894fa4eae3b3` |
| `dist/windows/coop-server.exe` | `1,784,832` | `8daa286385fb3cb2a7a17a7f7c199de33f4dddceca64ed7b34b860b838f2a37a` |
| `dist/windows/coop-client.exe` | `1,678,336` | `c9421ec3b36616bbc142d3ff632d06809f4214391d011065d83ed743e85b571e` |
| `dist/windows/coop-launcher.exe` | `8,596,992` | `6502aa95abb2f9bd836c2a5002b460fdf904180b6b20434eea1eed5c8b6f2cfb` |
| `dist/linux/coop-server` | `1,708,472` | `8c5b96508d5210e9a9615fe170cb894e5db3b034c9503316191180ff2d0901c8` |
| `dist/linux/coop-client` | `1,595,768` | `cf6fcec18be13429c21adb4b5f95af7d3d2ee41d5cf16db5536d49f8c298dd38` |
| `dist/linux/coop-launcher` | `10,915,880` | `fd280b6ade8d90e3ce24b590e05636ded1cbff76eb488affa5f988f2cda20522` |

---

## 4. Verification Evidence (`2.0.0-beta.3.1`)

| Check | Result | Exact Evidence |
| --- | --- | --- |
| `./package-all.sh` inside `.local-beta3-hotfix/` | **PASS** | `PACKAGE: OK` (`1m52s`); `sha256sum -c dist/PACKAGES-SHA256SUMS.txt` **`9/9 OK`**; `0` `.rs` changes after packaging. |
| `./test-wine.sh` inside `.local-beta3-hotfix/` | **PASS** | **`WINE: PASS`** (`36 s`, `wine-11.23`, isolated `target/wineprefix`): `8/8` `coop-ipc` unit + `4/4` integration, full `coop-proto` Windows suite, **`344/344`** `larp-coop-dll` Windows MSVC tests (`330` unit + `4` `ambient_audit` + `6` `full_pop_engine` + `1` `load_dll` + `3` `phase4`), Linux <-> Wine IPC `v27` (`LARPC27`, `309,952` B) + `story` + `local_anim` + `pop_funnel` + `WorldTick` + extracted Windows `join-secondary.bat` smoke. |
| Extracted archive composition & Zero-Leak audit | **PASS** | Windows `.zip`: `11` exact files (`testzip() == None`, internal `SHA256SUMS.txt` `4/4 OK`, CRLF on all text/batch files). Linux `.tar.gz`: `12` exact files (internal `SHA256SUMS.txt` `4/4 OK`, `coop-server 2.0.0-beta.3.1`, `coop-client 2.0.0-beta.3.1`, `ldd` 100% resolved). Cross-archive `mods/larp_coop.dll` bit-identical (`e456d806...`), `0` `.ini`/logs/backups/private paths across all text and binary files. |
| Static & compiled release DLL machine-code / PE audit | **PASS** | Source audit: `0` `SetVehicleSteerBias` calls, `1` centralized fail-closed `SetVehicleHandbrake` helper (`win/rt.rs`). Packaged `mods/larp_coop.dll` (`e456d806...`): **`0` `SetVehicleSteerBias` (`mov dx, 0xa8`) calls** in `.text`; `5` pure Windows OS DLL imports (`0` CRT deps across all `4` Windows binaries). |
| Real launcher <-> DLL upgrade compatibility | **PASS** | `mod_files::find_bundled_dll` resolves `<launcher-dir>/mods/larp_coop.dll` first (`LARP_COOP_VER=2.0.0-beta.3.1`, `e456d806...`), cleanly distinguishing it from `2.0.0-beta.3` (`LARP_COOP_VER=2.0.0-beta.3`, `3d4b6394...`) so `coop-launcher` displays `Update available (v2.0.0-beta.3 -> v2.0.0-beta.3.1)` and updates to `Installed & Up to date (v2.0.0-beta.3.1)` on user action. |
| Linux `larp-coop-dll` & `coop-launcher` suites + `clippy` | **PASS** | Linux DLL `336/336 PASS`, `coop-launcher` `76/76 PASS`, Linux & Windows MSVC `clippy --all-targets -D warnings`: `0` warnings. |
| Private standalone Linux runnable directory (outside git) | **PASS** | Staged from final `larp-coop-linux-x86_64.tar.gz` into `~/.local/share/larp-supervision/beta3.1-play/` (`0700` dir) with a non-destructive `0600` copy of the launcher `.ini` (`mode=host_play`, `pop_profile=full`, `port=27060`, game folder + IPC + secret preserved without printing or bundling into `dist/`). Internal `SHA256SUMS.txt` `4/4 OK`, `mods/larp_coop.dll` matches `e456d806...` (`2.0.0-beta.3.1`). No files were installed into the game folder and neither the launcher nor the game was started. |
| Original `2.0.0-beta.3` repository & `dist/` preservation | **PASS** | Original `dist/PACKAGES-SHA256SUMS.txt`: **`9/9 OK`**; original `larp-coop-launcher.ini` SHA-256 unchanged; `31 GB` free disk. |
