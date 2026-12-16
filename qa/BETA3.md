# `2.0.0-beta.3` — Full Shared-Zone World Population Guide & Verification Record

> **Status:** Final local `2.0.0-beta.3` packages built and verified (`PACKAGE: OK`, `WINE: PASS`, `649/649` workspace E2E, `30`-min `0 / 67,800` soak, `180 s` Full `140/72` WAN soak, `79/79` Python QA, extracted release Full QA `3/3 PASS`, `sha256sum -c`: `9/9 OK`; **not published**). Companion network soak & verification report: [`qa/BETA3_NETWORK.md`](BETA3_NETWORK.md). Both `2.0.0-beta.2` (`dist/backup-beta2/`, `6d4763a55576affb...`) and `2.0.0-beta.1` (`dist/backup-beta1/`, `f628d37901b9d239...`) release artefacts remain preserved intact alongside their historical records ([`qa/BETA2.md`](BETA2.md), [`qa/BETA2_NETWORK.md`](BETA2_NETWORK.md), [`qa/BETA.md`](BETA.md)).

---

## 1. Architecture Overview (Census vs. Materialization Separation)

`2.0.0-beta.3` combines [`qa/FULL_POP_NET.md`](FULL_POP_NET.md) Option B + [`qa/FULL_POP_ENGINE.md`](FULL_POP_ENGINE.md) Option A under the locked [`qa/FULL_ABI.md`](FULL_ABI.md) (Rev 2) contract (`Wire v28`, `IPC v27` `LARPC27\0`, `309_952` bytes):

1. **Uncapped Shared-Zone Census (`MAX_POP_PEDS = 640`, `MAX_POP_VEHS = 768`):**
   - Eliminates arbitrary profile caps (`12/24`, `20/36`, `192/96`) by sizing the IPC and network census to 100% of verified build `1.0.2.1` engine pools (`PED_POOL = 600`, `VEHICLE_POOL ~ 700`, with margin).
   - Every count and index across `Header`, `ZoneControlState`, `LocalPopSnapshot`, `RemotePopSnapshot`, and `PopFunnelCounters` uses **`u16`** (zero `u8` truncation above `255`), and any eligible entity beyond `640 / 768` is recorded explicitly in `excl_census_overflow_peds` / `excl_census_overflow_vehs` (never silently dropped).
   - Both `LocalPopSnapshot` (`90,256 B`) and `RemotePopSnapshot` (`90,352 B`) are heap-allocated (`Box<T>`) and read via stack-safe `read_into` / `read_boxed` (`0 B` on the Windows script thread stack).
   - Under `PopProfile::Full`, the Cell Owner scans at `145 m` admission / `170 m` sticky exit (`20 m` hysteresis), **never** runs `sweep_owner_surplus`, and **never** artificially reduces native world density for a profile quota (only real-pool pressure scaling at `>= 65%` `PED_POOL`/`VEHICLE_POOL`).
2. **Physically Bounded Materialization on Mirror (Zero Safety Relaxations):**
   - Keeps every verified build `1.0.2.1` guardrail strictly intact: `MAX_INFLIGHT_MODELS = 2`, `PENDING_VEH_GUARD = 60`, `PED_POOL < 75%`, `VEHICLE_POOL < 75%`, `VEHICLE_SCRIPT_COUNT <= 80/100` in free roam (`20` slots unconditionally reserved) and `<= 70/100` in active story missions (`30` slots reserved).
   - Shrinks `EntityRecyclePool`'s dormant vehicle cache dynamically (`8 -> 4 -> 0`) under script-vehicle pressure so parked invisible vehicles never steal slots from the engine's hard `100` script-vehicle limit.
   - Prioritizes materialization by **`Mission > Police > Combat > Moving Traffic & Occupants > On-Foot Pedestrians > Parked Vehicles`** nearest-first. At the `script_veh` ceiling, `pick_headroom_veh_replacement` demotes at most 1 distant (`>= 80 m`) empty parked ambient mirror per tick back to `Deferred(ScriptVehHeadroom)` (remaining registered in census, never deleted) so closer or Police/Mission units materialize safely.
   - Mirrors **never** expire due to `age_ms` during rotation turns (`should_retire_mirror`); settled empty parked cars skip per-frame steering natives via `should_skip_parked_steer` (`500 ms` recheck).
3. **Deduplication, Promotions, Shared-Vehicle Occupants & Seamless Migration:**
   - Boarding a mirrored street car emits `IpcEvent::vehicle_register_promoted(..., promoted_pop_net_id)` so the server atomically retires the population mirror with `REASON_PROMOTED_SHARED` (`2`) and the Mirror detaches the live handle in place with zero duplicates.
   - NPCs seated inside a `SharedVehicle` publish with `pop_pflag::PARENT_SHARED_VEH` + `veh_net_id = shared_net_id` and seat directly into the live shared vehicle on Mirror.
   - `MigrationController` handles seamless authority transitions: `Mirror -> Owner` adopts live mirrors in place preserving `(net_id, entity_gen)` and unblocks ambient AI; `Owner -> Mirror` holds a `2,500 ms` adoption grace window (pausing `sweep_ambient`) while adopting existing local handles in place (`<= 8.0 m`, matching `model_hash`); `Mirror -> Solo` hands ambient mirrors back to native world streaming (`SetEntityAsNoLongerNeeded`).
   - Unauthorized mission/permanent entities (`pop_type >= 7` or `in_mission && IsEntityAMissionEntity`) remain strictly protected from sweeping and unauthorized adoption.

---

## 2. `PopProfile::Full = 4` Default & Read-Only `.ini` Preservation

- **New sessions:** `LauncherConfig::default()`, **Reset Defaults**, and `coop-server` default to **`PopProfile::Full`** (`4`).
- **Existing user `larp-coop-launcher.ini` files:** read strictly **read-only** on startup (zero bytes modified on disk).
  - If an existing `.ini` explicitly sets `pop_profile=light`, `medium`, or `heavy`, the launcher keeps that profile active and displays on the **Play** tab (**World Start -> Population**, while stopped) an amber **`Legacy .ini cap (<name>)`** notice with a green one-click **`Switch to Full`** button (written only when the user clicks it or selects `Full (all eligible)` / **Reset Defaults**).
  - Live population counters appear directly below on the **Play** tab under the **`Ped Pool` / `Vehicle Pool` / `Allocator Frag`** gauges (`Pop: live/registered peds · live/registered cars (Owner|Mirror, N pending) | ScriptVeh used/100 · Pools P%/V% · Alloc F% · Police synced/detected · Pool hits H`, plus `Overflow Xp/Yv` if `> 640 / > 768`), in `larp-coop.log` every 15 s (`full_pop (owner|mirror): ...`), and via `./coop-client inspect --ipc <path> --once --json`.
  - Explicit `pop_profile=off` stays `Off` silently without a migration prompt.
  - Legacy `.ini` files omitting `pop_profile=` inherit `Full` automatically.
- **All prior profiles (`Off`, `Light`, `Medium`, `Heavy`) and 100% of `2.0.0-beta.2` features** (Option B 4-layer animation sync, `LARP_COOP_ANIM_V2=0` fallback, `LCRBOT01..06` recording/replay, Option B Story Co-op, save sync) remain intact.

---

## 3. Coverage & Exception Telemetry

Every stage of the pipeline is observable without guessing:
- **Launcher UI (`pop_telemetry_line`):** shows `live/registered` peds and cars, total `pending`, `ScriptVeh used/100`, `Pools P%/V%`, `Alloc F%`, `Police synced/detected`, `Pool hits`, and an amber `Overflow Xp/Yv` badge if `> 640 / > 768` ever occurs.
- **DLL Log (`full_pop (owner|mirror):` every 15 s):** prints `reg/elig/det`, `mat`, `pend`, `ovf`, `police`, `mission`, `script_veh`, `pend_veh`, and every explicit Mirror deferral reason (`sc_cap`, `ped_wm`, `pveh`, `model`, `rate`, `parent`, `load`, `ask`).
- **CLI Inspector:** `coop-client inspect --ipc <path> --once --json` exposes the `IPC v27` (`LARPC27`, `309_952` B) header, `u16` counts, `"story"`, and `"local_anim"` / `"anim"`.

---

## 4. Verification & Adversarial Audit Summary (Packaged `2.0.0-beta.3`)

- **Adversarial review fixes hardened before packaging (`larp-coop-dll` & `coop-launcher`):**
  1. Eliminated `O(N * M)` nested `rt::each_vehicle` / `rt::each_ped` scans during `Owner -> Mirror` grace, mission dedup, and `MirrorVehStage::Asking` polling by pre-scanning once per tick into reusable scratch buffers.
  2. Eliminated per-frame 60 Hz Mirror heap allocations and replaced full `90 KiB` `LocalPopSnapshot` zeroing with active-prefix clearing (`reset_local_pop_prefix`) + bounded `RemotePopSnapshot` scans (`active_slot_scan_len`).
  3. Added `PED_POOL >= 75%` nearby-NPC priority replacement (`pick_headroom_ped_replacement`) that demotes at most 1 distant (`>= 85 m`) non-protected on-foot ambient mirror ped per tick via paced destruction (never touching players, stand-ins, protected handles, Mission, Police, Combat, or Seated occupants) and fixed `PhysicalPoolState::alloc_blocked()` so ped/veh pool watermarks remain orthogonal to allocator fragmentation.
  4. Hardened `SEATED_COMPACT` / late-loading vehicle occupants via `resolve_seated_ped_pos` (resolving live parent coordinates before sorting/spawning, seating immediately on spawn/recycle, and deferring despawn range to the live parent vehicle).
  5. Hardened promotion & migration under packet loss: kept `promoted` TTL (`15 s`) and `promoted_entities` across `VehicleRegister` retries, included Owner-published cars in `mirror_pop_ids()`, suppressed Owner re-publish on incoming `PROMOTED_SHARED`, and deferred `SESSION_RESET` despawns to `MigrationController`.
  6. Fixed single-writer IPC header ownership (removing dual writes to `coop-client`-owned fields in `win/mod.rs`), broke the Mirror overflow `.max()` feedback latch, counted `model_hash == 0` under `defer_loading_model`, and double-buffered `RemotePopSnapshot` reads in `coop-launcher` (`ipc_watch.rs`) so contended seqlock reads never blank or corrupt launcher telemetry.
- **`larp-coop-dll` (Linux & Windows MSVC tests + clippy):**
  - Linux: `332/332` tests PASS (`319` lib + `4` `ambient_audit` + `6` `full_pop_engine` + `3` `phase4`), `0` clippy warnings.
  - Windows MSVC (clippy + live Wine execution): `0` clippy warnings; `340/340` tests PASS under `wine-11.23` (`326` lib incl. `win::world::tests` + `4` `ambient_audit` + `6` `full_pop_engine` + `1` `load_dll` + `3` `phase4`).
  - Audited 100% of pure functions in `src/full_pop.rs` against `src/win/`: every policy function is invoked on the live game path (zero dead test-only policies).
- **`coop-launcher` (`COOP_REQUIRE_REAL_E2E=1`, Linux tests + clippy):**
  - `76/76` active tests PASS (`1` ignored local-fixture test), including contended-seqlock double-buffer preservation, `u16` counts `> 255` (`320/420`), `PopProfile::Full` default + read-only `.ini` preservation, `LCRBOT01..06` roundtrip & malformed rejection, real `coop-server`/`coop-client` E2E, and `0` clippy warnings.
- **Full Workspace, Network Soak & Python QA Results (detailed in [`qa/BETA3_NETWORK.md`](BETA3_NETWORK.md)):**
  - `COOP_REQUIRE_REAL_E2E=1 cargo test --locked --offline --workspace --no-fail-fast`: **`649 passed, 0 failed, 1 ignored`** (`coop-client` `60`, `coop-ipc` `12`, `coop-launcher` `76` + `1` ignored local campaign fixture, `coop-proto` `79`, `coop-server` `90`, `larp-coop-dll` `332`), workspace clippy **`0` warnings**.
  - `30`-minute `session_link` soak (`COOP_LINK_SOAK_SECS=1800`): **`6/6 PASS`** (`1,865.55 s`), **`0 / 67,800` incomplete (`0.0000%`)**, `529,208` packets, `72` zone migrations, `0` role flips, `0` IPC drops.
  - `180 s` sustained Full `140/72` WAN soak (`COOP_FULL_POP_SOAK_SECS=180`, `120 ms` RTT / `18 ms` jitter / `2%` loss): **`6/6 PASS`** (`207.50 s`), `min_steady = 140p/72v` (`100.0%`), `59` churn waves, `10` live handovers, `258.8 kbps` avg / `461.3 kbps` peak `srv_tx`, `max_pop_dgram = 1,050 B`, `0` duplicates, `0` IPC drops.
  - Release `coop-ipc` seqlock (`12/12 PASS`): **`5.1 us`** Local / **`5.1 us`** Remote (`90.3 KiB` write+`read_into`, bounded `<= 1 ms` contended/dead-writer safety).
  - Python QA: `python3 -I -m unittest discover -s qa -v` **`79/79 PASS`** (`88.71 s`) and `qa/anim_coverage_qa.py` **`PASS` (`23/23` checks)**.
- **Packaging, Wine, Release Loopback QA & Integrity (`./package-all.sh` + `./test-wine.sh` + `qa/test_full_pop_qa.py` + `sha256sum -c`):**
  - Rebuilt at `07:12` strictly after final network, IPC seqlock contention, and UDP `Goodbye` loss hardening (`crates/coop-ipc/src/lib.rs` `06:38:46`, `crates/coop-client/src/client.rs` `07:06:02`, `crates/coop-proto/src/pop.rs`, `crates/coop-server/src/zones.rs`, `crates/coop-client/src/inspect.rs` — bounded `1 ms` yield eliminating `90.3 KiB` seqlock misses to `0 / 2,261` short check and **`0 / 67,800` (`0.0000%`)** across the 30-min soak, UDP spawn reconfirmation, inspect retry hardening, and redundant monotonic `Goodbye` on shutdown; `0` `.rs` files modified after final packaging). See [`qa/BETA3_NETWORK.md`](BETA3_NETWORK.md) for the full network soak and protocol report.
  - `./package-all.sh`: **`PACKAGE: OK`** (exact archive members, CRLF verified, zero UID/owner leak, `coop-server 2.0.0-beta.3`, `coop-client 2.0.0-beta.3`, extracted Linux package `IPC v27` `LARPC27` `309_952 B` + `pop_funnel` smoke PASS; verified both `coop-client` Linux & Windows copies updated cleanly while `larp_coop.dll`, `coop-server`, and `coop-launcher` stayed bit-identical).
  - `./test-wine.sh`: **`WINE: PASS`** (`24 s` under `wine-11.23`: `8/8` `coop-ipc` unit tests including `v27_seqlock_contended_90k_coherence_and_dead_writer_never_applies_empty`, `4/4` `coop-ipc` integration, `340/340` Windows MSVC `larp-coop-dll` tests incl. `load_dll`, Linux ↔ Wine `IPC v27` / `Wire v28` cross-process sync + `pop_funnel` + `join-secondary.bat` smoke PASS).
  - **Release loopback Full-population QA (`qa/test_full_pop_qa.py` against extracted `dist/larp-coop-linux-x86_64.tar.gz` release binaries, no game launched):** **`3/3 PASS` (`16.6 s`)** — verified default `PopProfile::Full = 4` (no `--pop-profile` flag), `LARPC27` (`v27`, `309_952 B`), `Host=Owner(1)` / `Mirror=Mirror(2)`, `64p / 36v` burst exceeding legacy Heavy (`36/20`), `>= 10` police units synced, `>= 18` explicit despawns, `0` IPC queue drops, `0` overflow.
  - `sha256sum -c dist/PACKAGES-SHA256SUMS.txt`: **`9/9 OK`**:
    - `dist/larp-coop-windows-x86_64.zip`: `888379981bd8d6f56e9a5152311081c22782b961d58118f3c009c928f8a3ec5e` (`6,077,046 B`)
    - `dist/larp-coop-linux-x86_64.tar.gz`: `3f4af484498ca471ef96d562e1484f669c75d5ca6b3aaffe24534c767a14b906` (`6,902,377 B`)
    - `dist/shared/larp_coop.dll`: `3d4b63944b9610ba372b40a50abdf64ff850ed9da3c4126f91a0588a76a7a5db` (`1,747,456 B`)
    - `dist/windows/coop-server.exe`: `5f36b058c707f21224f16d773bc16c70ea34d57577b8b473264d8f71284a0597` (`1,781,760 B`)
    - `dist/windows/coop-client.exe`: `14a1f071b453e357b5e457c92f2596771674d1186c27ca577aab59476b0eb498` (`1,678,336 B`)
    - `dist/windows/coop-launcher.exe`: `2d7db412e89ec975bff2acd69b8b57ba280be2ff7090b15c092d6bfeb360c308` (`8,596,992 B`)
    - `dist/linux/coop-server`: `7fe5b2c39eb8128b6e9ffac7a8655e174da224969958c8cfaf718372341787fd` (`1,705,232 B`)
    - `dist/linux/coop-client`: `4ef208956c45c3b6f4f95660cb2fc7cea1f6e251394304812ba6447707c2d2a3` (`1,594,872 B`)
    - `dist/linux/coop-launcher`: `b93ff26adfc12cee9941c6500045871eae68b831de904cef2ee83e9eee515fdc` (`10,916,200 B`)

---

## 5. Short In-Game Validation Checklist (After Packaging)

1. **Default `Full` & `.ini` safety (1 instance):** Start `coop-launcher` with a legacy `.ini` (`pop_profile=medium`) -> confirm `.ini` stays unchanged on disk and the **Switch to Full** button appears -> click **Switch to Full** -> launch free roam and confirm `full_pop (owner):` in `larp-coop.log` reports `reg=elig` without profile caps or owner density reduction.
2. **Dense city block & physical headroom (2 players):** Stand in a busy intersection with `Full` enabled -> confirm Mirror receives moving traffic, parked cars, sidewalks, and police units without disappearing during rotation, while `ScriptVeh` stays `<= 80/100` (free roam) and distant parked excess reports cleanly as `pending`.
3. **Promotions & shared-vehicle seating (2 players):** Have the Mirror player steal a mirrored street car and drive alongside an NPC-occupied shared car -> confirm zero duplicate cars spawn (`PROMOTED_SHARED`) and NPC passengers stay seated cleanly.
4. **Migration & Beta.2 regressions (1–2 instances):** Trigger an `Owner <-> Mirror` handover and run a `LCRBOT06` `TestBot` replay -> confirm entities adopt/release smoothly without wipe-and-respawn and Beta.2 4-layer animations still play cleanly.
