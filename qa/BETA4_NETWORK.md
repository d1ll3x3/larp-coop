# Beta.4 Network, Full-Pop Replay & Static Peer Audit Report (`qa/BETA4_NETWORK.md`)

> **Scope:** `crates/coop-server`, `crates/coop-client`, and network QA tooling (`qa/full_pop_replay.py`, `qa/test_full_pop_replay.py`, `qa/log_digest.py`, `qa/test_log_digest.py`, `qa/FREE_ROAM_QA.md`, `crates/coop-client/tests/{beta4_world_network,full_pop_replay,phase4,session_link}.rs`) inside isolated branch `beta4` (`version = "2.0.0-beta.4"`).
> **Protocol Status:** Validated on final **Wire `v29` / IPC `v28` (`LARPC28\0`, `309_952` B unchanged)** including vehicle visual bits (`vflag::KNOWN = 0xffff`), `mflag::ACTION_MODE`, and open-door / whole-vehicle door-lock sync (`VehicleDamageState::{door_open_mask, door_lock_status}`). Full workspace integration, packaged `dist/linux` checks, chaos, and 30-min soak evidence are recorded in `qa/BETA4_INTEGRATION.md`.
> **Validation Boundary:** Offline Rust unit, CLI, multi-process UDP+IPC E2E suites, strict Clippy (`-D warnings`), and the full Python QA suite passed without launching the game, connecting to port `27060`, or modifying saves/install/INI.

---

## 1. Implemented Changes (NETWORK Area)

| Area | Root Symptom Addressed | Implementation | Verified Invariant |
|---|---|---|---|
| **`WantedBook` & passive observers** | A headless/passive observer or detached peer that never sent `WantedReport` stayed in `WantedBook` with `report = None`, pinning `party_wanted > 0` after real players escaped naturally. | `crates/coop-server/src/wanted.rs` (`PlayerWanted { engine_capable, reported_wanted, report, last_level }`, `add_observer`, `set_engine_capable`, `detach_participation`, `raiser`, `participant_count`, `observer_count`) wired into `crates/coop-server/src/server.rs`. Marks `reported_wanted = true` before epoch-mismatch check so active peers racing an epoch bump never lose wanted protection. | Bare observers never pin party wanted clear; active legitimate players keep their own wanted level protected until **all** active participants clear naturally. |
| **`mirror-host` wanted cycle** | Scripted `mirror-host` QA peer raised wanted to `2` at `t=14 s` and relied only on passive decay at `t=23 s`, leaving a real game peer holding `2` stars when the scenario ended. | `crates/coop-client/src/bridge.rs` submits `sandbox::CMD_HEAL_CLEAR_WANTED` on cue (`t >= 23.0 s` and on early exit if wanted was raised). | Scripted `mirror-host` reliably completes `0 -> 2 -> 0`; verified independently from the natural wanted-clear fix (see §2). |
| **Shared parents & reciprocal occupant cleanup** | Dangling `PARENT_SHARED_VEH` references or despawned `PopVeh`/`SharedVehicle` parents could leave seated peds stranded across epochs. | Server (`zones.rs`, `server.rs`) and client (`client.rs`) validate `PARENT_SHARED_VEH` against live shared vehicles and reciprocally detach seated occupants on every `PopVeh` or `SharedVehicle` removal (`detach_vehicle_occupants`, `detach_shared_vehicle_occupants`, `PopPedInterp::detach_parent_vehicle`). | Zero orphan seated peds referencing dead `SharedVehicle` or despawned `PopVeh` handles; tracked in `ServerDiag` / `ClientPopDiag`. |
| **Wanted-raiser authority without double flip** | During police chases, a Secondary player who raised wanted could trigger authority churn or double handover on escape. | `zones.rs` (`MigrationReason::WantedPriority`, `set_wanted_owner`) + `server.rs` (`wanted_sticky_host`). Routes authority to the healthy wanted raiser and retains it across wanted clear without double flip, while preserving normal Primary recovery after non-wanted timeouts. | Single smooth handover to wanted raiser; zero double flip on escape; normal Primary recovery preserved. |
| **Traffic priority (moving & police first)** | Dense stationary parked cars could consume vehicle slots ahead of nearby moving traffic, police cruisers, or occupied vehicles. | Pure `prioritize_veh_tier(...)` deployed symmetrically on Owner uplink (`client.rs`) and Server downlink (`zones.rs`): Police / Mission / Sirens / Discrete / moving traffic (`speed >= 0.4 m/s`, `<= 55 m`) -> `Tier 0`, occupied vehicles -> `Tier 1`, empty stationary parked ambient cars -> `Tier 2`/`Tier 3`. | Moving traffic, police, and occupied vehicles consistently preempt stationary parked cars under full-pool saturation. |
| **Per-ID diagnostics & Zero-Leak log digest** | Diagnosing convergence, moving-vs-parked split, duplicate IDs, and reorder/reset rates required scraping raw telemetry. | Opt-in `coop-client inspect --entities` (`inspect.rs`, `main.rs`) exports `pop_entities` (`local_*`, `remote_*`, `summary`) with backwards-compatible default JSON. Added `ServerDiag`, `ClientPopDiag` (p50/p95 arrival latency), and Zero-Leak `qa/log_digest.py` (+ `qa/test_log_digest.py`). | Backwards-compatible default JSON; per-ID duplicate/moving/police visibility; host paths and IPs scrubbed automatically. |
| **Maintainable Full-Pop Replay QA (`coop-client` + `qa/`)** | Prior real capture->replay QA lived in an out-of-tree scratch crate with hardcoded paths and no `95%`/`100%`/per-ID/drain tracking. | Integrated `crates/coop-client/src/replay.rs` (wired as `coop-client bridge --ipc <peer> full-pop-replay --host-ipc <host>`), offline E2E `crates/coop-client/tests/full_pop_replay.rs`, and `qa/full_pop_replay.py` + `qa/test_full_pop_replay.py` (`--mode verify-package`, `--mode isolated-test`, `--mode live --confirm-live`). Uses project constants (`coop_proto::*`, `coop_ipc::*`) with zero duplicated IPC byte offsets and strict zero-`/mnt`-write guards. | Proves `95%`/`100%` milestones, unique/0-dup IDs, moving/parked/police split, post-exit `script_veh_used` drain, and fail-closed abort **before** `ACTION_CLAIM_SIM_OWNER(1)` on empty/stale/drifted captures (`server_sim_owner_claims == 0`). |
| **Missions & activities (`|dz|` + cutscenes)** | 2D XY objective checks could trigger from a different floor/bridge, and active timers ticked through cutscenes. | `activities.rs` (`OBJECTIVE_MAX_DZ_M = 5.0`, `within_objective_3d`, `cutscene_viewers` timer pause) and `story.rs` (`STORY_OBJECTIVE_DEDUP_XY_M = 1.0`, `STORY_OBJECTIVE_MAX_DZ_M = 5.0`, `same_objective_3d`, `cutscene_viewers`). | Wrong-floor arrival (`|dz| > 5 m`) rejected; active timers pause cleanly during cutscenes and resume when cutscenes end or viewers disconnect. |
| **Atomic BLAKE3 server metadata persistence** | Opt-in server metadata needed crash-safe atomic writes, integrity checks, and `.bak` recovery without hand-rolled crypto. | `crates/coop-server/src/persistence.rs` + `clock.rs` + `server.rs` + `main.rs` (`--state-file <path>`). Reuses workspace `blake3` (`1.8.7`; `Cargo.lock` adds only `"blake3"` under `coop-server`), writes `.tmp` -> `sync_all` -> `rename` (+ Unix parent dir sync), rotates verified `.bak`, restores exact `clock.scale()` and hex weather sky parameters. | Verified on bare (`session.state`) and nested (`nested/sub/session.state`) relative paths plus absolute paths; automatic `.bak` recovery; fail-closed on double corruption; `64 KiB` / `256` entry caps; never touches user saves/INI. |
| **Door sync & owner lock authority (`Wire v29` / `IPC v28`)** | Shared and world vehicles needed open-door mask and whole-vehicle lock sync without letting a guest clobber the owner's door/lock authority or growing the IPC file. | Coordinated with sibling `movement`: `VehicleDamageState::{door_open_mask, door_lock_status}` (`<= 20`) packed into `IpcEvent::vehicle_damage` `u64_a` bits `40..=55` (`LARPC28\0`, `309_952` B unchanged). Server (`server.rs::handle_vehicle_damage`) preserves Owner's `door_open_mask` & `door_lock_status` across guest damage merges while clearing broken door bits (`door_open_mask &= !door_broken_mask`). E2E coverage extended in `crates/coop-client/tests/session_link.rs`. | Owner-only door & lock authority preserved across guest hits and reconnect/repair; `Wire v28` and `IPC v27` (`LARPC27`) rejected fail-closed. |
| **Post-expiry `model_hash=0` guard & legacy `model_due` resilience** | After server entity expiry or packet reordering, an unregistered `model_hash == 0` delta could register a ghost `model=0` entity and poison `pop_*_pkt`; legacy `Medium` lacked birth reconfirmation and had tight margin against `4.5 s` client staleness. | `crates/coop-server/src/server.rs` (`handle_pop_veh_batch_pkt`, `handle_pop_ped_batch_pkt`, `POP_KEYFRAME_MS = 750`) + `crates/coop-server/src/zones.rs` (`can_adopt_handover_entity`, `model_due` spaced `BIRTH_RECONFIRM_MS = 250 ms` across all profiles, `DELTA_KEEPALIVE_MS = 1_500 ms`) + observational stall breakdown in `session_link.rs` (`5 s` threshold untouched). | Unregistered `model_hash == 0` never allocates a ghost or poisons reordered births while known-entity deltas stay 100% accepted; `Medium` gets `>= 6` moving keyframes and `>= 3` stationary keepalives inside `4.5 s` (`Full` unchanged). |

---

## 2. Independent Verification of Natural Wanted Clear (Without `CMD_HEAL_CLEAR_WANTED`)

- **Real multi-process E2E (`crates/coop-client/tests/beta4_world_network.rs::natural_wanted_clear_without_cmd_heal_with_passive_observer_and_active_peer_preservation`):** 3 real `coop-client` processes (`Player 1` Primary, `Player 2` Secondary, `Observer 3` headless) + real `coop-server`, **0 `CMD_HEAL_CLEAR_WANTED` calls**:
  1. `Player 2` raises wanted `0 -> 2`; `party_wanted` becomes `2` and `Player 2` takes `WantedPriority` authority.
  2. `Player 1` clears naturally to `0` while `Player 2` still holds `2`: **`party_wanted` remains `2`** (active legitimate peer keeps search).
  3. `Player 2` clears naturally to `0` while `Observer 3` remains connected and never reports: **`party_wanted` drops to `0`** with zero `CMD_HEAL_CLEAR_WANTED` and zero double handover.
- **Unit & E2E regressions:** `wanted::tests::{passive_observer_never_pins_wanted_clear, detached_game_or_released_sim_owner_unblocks_party_clear, active_synthetic_reporter_auto_promotes_without_engine_telemetry, stale_epoch_report_still_promotes_active_peer_so_it_keeps_wanted_protection}` and `phase23::vehicles_ownership_impacts_revive_and_wanted_end_to_end` — all PASS.

---

## 3. Independent Static Peer Audit: Final Wire `v29` / IPC `v28` & Door Sync

Conducted strictly read-only across `crates/coop-proto`, `crates/coop-ipc`, `crates/coop-server`, `crates/coop-client`, and `qa/`:

1. **Wire `v29` bit, door payload & compatibility audit (`crates/coop-proto/src/lib.rs`):**
   - `coop_proto::VERSION = 29`; `vflag::KNOWN = 0xffff` activates bits `10..=15` (`BURNOUT`, `LIGHTS_ON`, `HIGH_BEAMS`, `INDICATOR_LEFT`, `INDICATOR_RIGHT`, `HORN`) with **0 extra wire bytes**; `mflag::KNOWN = 0x7f` activates bit `6` (`ACTION_MODE`).
   - `VehicleDamageState` carries `door_open_mask: u8` and `door_lock_status: u8` (validated `<= MAX_DOOR_LOCK_STATUS = 20` on decode; `+2` bytes inside `ReliableMsg::VehicleDamage` only).
   - `open_packet` strictly rejects legacy `v28` headers with `OpenError::Version(28)`, and `coop-server::handle_hello` strictly refuses mismatched `client_ver` with `RefuseReason::BadVersion`.
   - `coop-client/src/client.rs` (`flags: owned.flags & coop_proto::vflag::KNOWN`, `v.flags & vflag::KNOWN`) and `coop-server` preserve all 16 `vflag` bits end-to-end across shared and population vehicles without dropping high bits.
2. **IPC `v28` (`LARPC28\0`) layout & compatibility audit (`crates/coop-ipc/src/lib.rs`):**
   - `coop_ipc::VERSION = 28`, `MAGIC = *b"LARPC28\0"`, `FILE_SIZE = 309_952` bytes (unchanged).
   - `IpcEvent::vehicle_damage` packs `door_open_mask` (`bits 40..=47`) and `door_lock_status.min(20)` (`bits 48..=55`) into spare bits of `u64_a` (`0` struct size growth); legacy `LARPC27\0` headers are rejected fail-closed.
   - All 5 Python QA IPC header suites (`anim_coverage_qa.py`, `test_anim_coverage_qa.py`, `test_full_pop_qa.py`, `test_free_roam_integration.py`, `test_run_free_roam_bot.py`) are synchronized to `LARPC28` / `v28` / `309_952` B.
3. **Replay driver ABI compatibility (`crates/coop-client/src/replay.rs`):**
   - Uses `coop_ipc` (`Ipc`, `LocalPopSnapshot`, `RemotePopSnapshot`, `LocalSnapshot`, `MAX_POP_PEDS`, `MAX_POP_VEHS`) and `coop_proto` (`PRIMARY_MODEL_KEY`, `pflag`, `pop_pflag`, `PopPedKind`, `PopVehKind`) directly — **zero hardcoded IPC byte offsets or wire numbers**. Verified passing unchanged on final `Wire v29 / IPC v28` against both `target/debug` and packaged `dist/linux`.
4. **Authorized `phase4.rs` fixture fix (resolved):**
   - `crates/coop-client/tests/phase4.rs` (`L122-123`, `L346-347`) previously left `LocalSnapshot.model_key == 0` on both simulated peers, causing an intermittent host-designation race in that standalone synthetic test. With explicit approval, the fixture now sets realistic protagonist keys (`PRIMARY_MODEL_KEY` / `SECONDARY_MODEL_KEY`) while preserving `model_key == 0` passive-observer coverage in `beta4_world_network.rs` and `coop-server::server::tests`. Verified **5/5 consecutive runs (`10/10`) PASS**.

---

## 4. Offline Automated Verification (`2.0.0-beta.4`, Final Wire `v29` / IPC `v28`)

Executed offline (`CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=3 --locked --offline`) on final `Wire v29 / IPC v28` (`2.0.0-beta.4`):

| Check | Result | Notes |
|---|---|---|
| `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` | **PASS (0 warnings)** | All 6 workspace crates clean on `Wire v29 / IPC v28`. |
| `COOP_REQUIRE_REAL_E2E=1` full 6-crate workspace suite | **707 passed, 0 failed, 1 ignored** | `coop-server` `112` (`107` lib incl. owner door/lock merge, post-expiry `model_hash=0` guard & `Medium` `model_due` resilience + `2` CLI `blake3` + `3` `save_sync_e2e`), `coop-client` `73` (`29` lib/bins + `7` `anim_network` + `3` `beta4_world_network` + `4` `cli_secret_stdin` parallel + `3` `client_server` + `1` `combined_mission_police` + `6` `full_pop_network` + `2` `full_pop_replay` + `2` `phase23` + `2` `phase4` + `8` `qa_peer` + `6` `session_link`), `coop-ipc` `12`, `coop-proto` `81`, `coop-launcher` `77` (`1` ignored local-save fixture), `larp-coop-dll` `352`. |
| `phase4` stability rerun (`5x` consecutive) | **5/5 runs (`10/10` tests) PASS** | Zero flakes after authorized `PRIMARY_MODEL_KEY` / `SECONDARY_MODEL_KEY` fixture update. |
| `qa/full_pop_replay.py --mode verify-package` & `--mode isolated-test` (repackaged `dist/linux`) | **PASS (`ok: true`, `2/2`)** | Verified `coop-client 2.0.0-beta.4`, `coop-server 2.0.0-beta.4`, `touched_live_ipc: false`, `connected_to_active_port: false`, `zero_mnt_writes: true`. |
| Full Python QA (`dist/linux`), `300 s` Full soak & `1,800 s` `session_link` soak | **PASS — see [`qa/BETA4_INTEGRATION.md`](BETA4_INTEGRATION.md)** | `88/88` Python (`0` skipped), `300 s` Full-Pop soak `6/6` (`min_steady=140p/72v`, `ipc_drops=0`), `1,800 s` `session_link` soak `6/6` (`67,385` samples, `2` incomplete = `0.0030%`). |

---

## 5. Single-Game Package Verification & Zero-`/mnt`-Write Execution Plan

Once `dist/linux` is verified, single-instance QA runs with **zero writes under `/mnt`** (`python3 -B`, local `/tmp` temp/work/output dirs, and optional `COOP_IPC_PATH=/tmp/larp-coop-v2.ipc`):

1. **Offline package readiness check (no game, no port `27060`, zero `/mnt` writes):**
   ```bash
   python3 -B qa/full_pop_replay.py --mode verify-package --package-dir dist/linux
   ```
   Optional read-only INI (`0600`) & DLL header check (reports `ini_ipc_under_mnt` if the INI still points IPC under `/mnt`):
   ```bash
   python3 -B qa/full_pop_replay.py --mode verify-package \
     --package-dir dist/linux --config <path/to/larp-coop-launcher.ini> --game-dir <path/to/game-dir>
   ```
2. **Offline ephemeral-loopback replay E2E (`port != 27060`) against packaged `dist/linux`:**
   ```bash
   python3 -B qa/full_pop_replay.py --mode isolated-test --package-dir dist/linux
   ```
3. **Live single-game dry-run & execution (only after user confirmation, `role=secondary`, `PopProfile::Full`, `remote_count=0`, `party_wanted=0`, IPC in `/tmp` so `/mnt` stays 100% read-only):**
   - `run_free_roam_bot.py` dry-run:
     ```bash
     python3 -B qa/run_free_roam_bot.py --scenario mirror-host --duration 120 \
       --client dist/linux/coop-client --game-ipc /tmp/larp-coop-v2.ipc --dry-run
     ```
   - Full-Pop real `18 s` capture -> `120 s` Mirror replay -> `25 s` drain (`--work-dir`, `--out-json`, `--out-trace` enforced strictly outside `/mnt`):
     ```bash
     python3 -B qa/full_pop_replay.py --mode live --confirm-live \
       --package-dir dist/linux --config <path/to/larp-coop-launcher.ini> \
       --host-ipc /tmp/larp-coop-v2.ipc --work-dir /tmp/beta4-qa-work \
       --capture-secs 18 --playback-secs 120 --drain-secs 25 \
       --out-json /tmp/beta4_fullpop_report.json --out-trace /tmp/beta4_fullpop_trace.jsonl
     ```
4. **Post-run Zero-Leak log digest:**
   ```bash
   python3 -B qa/log_digest.py <path/to/session-logs-dir> --json
   ```
