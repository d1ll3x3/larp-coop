# Beta.4 Final Integration, Peer Audit, Chaos & Soak Report (`qa/BETA4_INTEGRATION.md`)

> **Release Candidate:** `2.0.0-beta.4` (isolated branch `beta4`, locally packaged in `dist/`; **not installed, committed, or published**)
> **Final Protocol Contract:** **Wire `v29`** (`coop_proto::VERSION = 29`) + **IPC `v28`** (`LARPC28\0`, `coop_ipc::VERSION = 28`, `309_952` bytes unchanged)
> **Build Parameters:** `CARGO_BUILD_JOBS=3`, `CARGO_INCREMENTAL=0`, `--locked --offline`
> **Verification Boundary:** All checks below ran strictly offline without launching the game, connecting to active port `27060`, modifying user saves/INI/install, or writing under `/mnt`. Live desktop validation remains pending user execution.

---

## 1. Critical Peer Audit of Final Wire `v29` / IPC `v28`

Conducted independently across `crates/coop-proto`, `crates/coop-ipc`, `crates/coop-server`, `crates/coop-client`, and `qa/`:

| Contract Surface | Verified Specification | Compatibility & Safety Verdict |
|---|---|---|
| **Wire version & rejection** | `coop_proto::VERSION = 29`; `open_packet` rejects `v28` headers with `OpenError::Version(28)`; `coop-server::handle_hello` refuses mismatched `client_ver` with `RefuseReason::BadVersion`. | **PASS** — verified end-to-end (`wire_v29_preserves_beta2_anim_beta4_visuals_and_rejects_v28`, `full_pop_network` `refused ... client proto v28 != v29`). |
| **Vehicle visual flag bits** | `vflag::KNOWN = 0xffff` activates bits `10..=15` (`BURNOUT`, `LIGHTS_ON`, `HIGH_BEAMS`, `INDICATOR_LEFT`, `INDICATOR_RIGHT`, `HORN`) with **`0` extra wire bytes**. Both `coop-client` and `coop-server` mask with `vflag::KNOWN` across shared and world vehicles. | **PASS** — zero dropped high bits; `SetVehicleBurnout` remains fail-closed behind `is_verified_wheeled()` in DLL. |
| **Combat stance bit** | `mflag::KNOWN = 0x7f` activates bit `6` (`ACTION_MODE`) with **`0` extra wire bytes**; legacy held-gun/aim/melee fallback remains intact. | **PASS**. |
| **Open doors & door locks** | `VehicleDamageState` adds `door_open_mask: u8` and `door_lock_status: u8` (`<= MAX_DOOR_LOCK_STATUS = 20`, `+2` bytes inside `ReliableMsg::VehicleDamage` only). Out-of-range lock values (`> 20`) fail decode cleanly. | **PASS** — server (`handle_vehicle_damage`) preserves Owner-only `door_open_mask` & `door_lock_status` across Guest damage merges while clearing broken doors (`door_open_mask &= !door_broken_mask`); verified in `coop-server` unit tests and `session_link` E2E across Guest merge, reconnect, and repair. |
| **IPC `v28` (`LARPC28\0`)** | `coop_ipc::VERSION = 28`, `MAGIC = *b"LARPC28\0"`, `FILE_SIZE = 309_952` bytes (unchanged). `IpcEvent::vehicle_damage` packs `door_open_mask` (`bits 40..=47`) and `door_lock_status.min(20)` (`bits 48..=55`) into spare `u64_a` bits. Legacy `LARPC27\0` headers are rejected fail-closed. | **PASS** — verified in `coop-ipc` (`12/12`), Python QA (`test_legacy_ipc_v27_header_is_rejected_by_v28_analyzer`), and `qa/full_pop_replay.py` (which consumes `coop-ipc`/`coop-proto` constants directly with zero hardcoded byte offsets). |

---

## 2. Root-Cause Hardening Landed During Integration (`coop-server` & `session_link`)

During the first concurrent integration pass (`session_link` soak running alongside workspace compilation, Python QA, and release packaging), `mission_and_cutscene_recover_after_guest_link_outage` panicked at `173.62 s` (`world stalled`, `rtt max=700 ms` vs `240 ms` simulated ceiling; both `veh` and `ped` arrived fresh at `+19,758 ms` post-`ep=14`). Rather than assuming CPU contention alone from a single clean `210 s` rerun (`samples=7,765, incomplete=1`, explicitly recorded as an **unconfirmed hypothesis**), code audit uncovered and fixed two real recovery gaps in `coop-server` while preserving the strict `5 s` test threshold unchanged:

1. **Rejected unregistered `model_hash == 0` entity creation (`crates/coop-server/src/server.rs`):**
   - Previously, if a world vehicle or ped expired (`POP_ENTITY_STALE_MS`) or a delta packet (`model_hash == 0`) arrived ahead of a reordered birth packet, `handle_pop_veh_batch_pkt` / `handle_pop_ped_batch_pkt` registered a brand-new canonical entity with `model == 0`, consumed the recipient's `Spawn` slot with an unrenderable `model_hash == 0`, and advanced `peer.pop_*_pkt` past the delayed birth datagram.
   - Fixed cleanly before `accept_pop_pkt` and before `register_entity`: unregistered `model_hash == 0` updates are skipped (except `Full` exact-ID handover adoption whose canonical entity already carries its model), while **all legitimate `model_hash == 0` deltas for already-known entities remain 100% accepted** and preserve cached `model_hash`.
   - Verified deterministically by `server::tests::expired_entity_rejects_model_zero_reregistration_while_accepting_known_deltas_and_reordered_birth`.
2. **Hardened `Medium`/legacy `model_due` and keepalive margin under loss (`crates/coop-server/src/zones.rs` & `server.rs`):**
   - Enabled spaced `BIRTH_RECONFIRM_MS` (`250 ms`) second-send model reconfirmation across **all** profiles (previously `Full`-only) so a dropped initial UDP `Spawn` recovers in `~250–333 ms` instead of waiting a full keyframe/keepalive cycle.
   - Tuned legacy `POP_KEYFRAME_MS` (`1,000 -> 750 ms`, `+96 B/s` max at full 36-entity `Medium` cap) and `DELTA_KEEPALIVE_MS` (`2,000 -> 1,500 ms`, `+~240 B/s` max on 36 stationary entities), raising recovery margin inside the `4,500 ms` legacy client staleness window to **`>= 6` moving keyframes** and **`>= 3` stationary keepalives** (every keepalive carries `model_hash != 0`), with `PopProfile::Full` untouched.
   - Verified deterministically by `zones::tests::medium_model_due_reconfirms_birth_and_provides_loss_margin_below_client_staleness` and `server::tests::medium_profile_recovers_from_dropped_spawn_and_periodic_keyframe_loss_within_margin`.
3. **Observational stall breakdown in `crates/coop-client/tests/session_link.rs`:**
   - Added per-streak sub-cause breakdown (`pop_seqlock_none`, `pop_ped_miss`, `pop_veh_miss`, `pop_owner_miss`, `shared_missing`, `shared_stale`, `max_shared_age_ms`, `together_miss`, Host/Guest headers, zones, `telemetry` despawns, and `Link` counters) without altering the strict `5 s` threshold, load, or scenario.
4. **Authorized test-only fixture fixes:**
   - `crates/coop-client/tests/phase4.rs`: set realistic `PRIMARY_MODEL_KEY` / `SECONDARY_MODEL_KEY` (preserving `model_key == 0` passive-observer tests in `beta4_world_network.rs` and `coop-server`); verified **5/5 consecutive runs (`10/10`) PASS**.
   - `crates/coop-client/tests/cli_secret_stdin.rs` (landed by `movement`, verified here): binds ephemeral UDP socket once via `Server::with_transport`, eliminating parallel `EADDRINUSE` races (`4/4` parallel PASS in `0.05 s`).

---

## 3. Full Offline Verification Matrix (Post-Fix & Post-Repackage)

All Rust, Clippy, Python, package, chaos, and soak results below were executed on the **final** post-fix tree (`2.0.0-beta.4`, `Wire v29`, `IPC v28`):

| Check | Command / Target | Result | Exact Metrics & Scope |
|---|---|---|---|
| **Workspace Clippy** | `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` | **PASS (0 warnings)** | All 6 crates (`coop-ipc`, `coop-proto`, `coop-server`, `coop-client`, `larp-coop-dll`, `coop-launcher`) clean after final fixes. |
| **Rust Workspace Tests** | `--locked --offline`, `COOP_REQUIRE_REAL_E2E=1` across all 6 crates | **707 passed, 0 failed, 1 ignored** | `coop-ipc` `12` (`8` lib + `4` `ipc`); `coop-proto` `81` (`62` lib + `8` `anim_sync` + `11` `locomotion_audit`); `coop-server` `112` (`107` lib + `2` `cli` + `3` `save_sync_e2e`); `larp-coop-dll` `352` (`339` lib + `4` `ambient_audit` + `6` `full_pop_engine` + `3` `phase4`); `coop-launcher` `77` (`1` ignored local-save fixture); `coop-client` `73` (`20` lib + `9` bin + `7` `anim_network` + `3` `beta4_world_network` + `4` `cli_secret_stdin` parallel + `3` `client_server` + `1` `combined_mission_police` + `6` `full_pop_network` + `2` `full_pop_replay` + `2` `phase23` + `2` `phase4` + `8` `qa_peer` + `6` `session_link`). |
| **Repackaged `dist/` Integrity** | `sha256sum -c dist/PACKAGES-SHA256SUMS.txt` & `dist/SHA256SUMS.txt` | **PASS (`9/9` + `7/7` OK)** | Verified rebuilt `dist/linux/coop-server` (`d56709d9...`), `dist/windows/coop-server.exe` (`2b4ca777...`), `dist/shared/larp_coop.dll` (`a2ff41cd...`), `dist/larp-coop-linux-x86_64.tar.gz` (`2bedd8ee...`), and `dist/larp-coop-windows-x86_64.zip` (`6e185c7b...`); see [`qa/BETA4_PACKAGE.md`](BETA4_PACKAGE.md) for Wine (`453/453`) and static CRT audits. |
| **Packaged Replay QA (`dist/linux`)** | `python3 -B qa/full_pop_replay.py --mode verify-package` & `--mode isolated-test --package-dir dist/linux` | **PASS (`ok: true`, `2/2`)** | `coop-client 2.0.0-beta.4`, `coop-server 2.0.0-beta.4`, `has_inspect_entities: true`, `has_bridge_full_pop_replay: true`, `zero_mnt_writes: true`, `touched_live_ipc: false`, `connected_to_active_port: false`; `180p/28v` capture->replay + fail-closed abort (`24.05 s`). |
| **Live-QA Dry-Run (`dist/linux`)** | `qa/run_free_roam_bot.py --client dist/linux/coop-client --game-ipc /tmp/larp-coop-v2.ipc --dry-run --skip-preflight` | **PASS** | Verified both `mirror-host` (`120 s`, Primary bot / Secondary game) and `movement-matrix` (`34 s`, Secondary bot / Primary game): `secret_delivery: stdin-pipe`, zero secret echo, zero live attach. |
| **Full Python QA Suite (`dist/linux`)** | `python3 -B -m unittest discover -s qa -p "test_*.py" -v` (run exclusively on this lane) | **88 passed, 0 failed, 0 skipped** | `90.07 s`; includes `test_stale_dist_linux_inspect_never_produces_false_green_movement_matrix` (previously skipped before `dist/linux` existed), `test_anim_coverage_qa` (`LARPC28`/`v28`), `test_full_pop_qa`, `test_full_pop_replay` (`6/6` incl. zero-`/mnt`-write guard), `test_log_digest` (`3/3`), `test_one_game`, `test_run_free_roam_bot`, and `test_free_roam_integration`. |

---

## 4. WAN Chaos & Sustained Soak Results (Post-Fix Code)

> **Note on legacy `test-chaos.sh`:** `test-chaos.sh` and `qa/chaos_check.py` target the retired v1 `dist/linux/coop-bridge` binary and external `coop-anything/tools/chaos/chaos.py`. In v2, WAN chaos (latency, jitter, reordering, burst/random loss, isolated outages, stale previous-run replay packets, churn, and authority handovers) is tested directly in-tree across `session_link`, `full_pop_network`, `anim_network`, `beta4_world_network`, and `combined_mission_police`.

### 4.1 30-Minute `session_link` WAN Soak (`COOP_LINK_SOAK_SECS=1800`)
- **Command:** `COOP_LINK_SOAK_SECS=1800 cargo test --locked --offline -p coop-client --test session_link -- --test-threads=1 --nocapture`
- **Host-load transparency:** Launched with zero concurrent package compilations after `dist/PACKAGES-SHA256SUMS.txt` updated (`20:19:22`). Sibling `movement` executed Rust unit tests until `~20:26` (~first 6 minutes of the soak), so absolute host isolation is **not** claimed for the opening window.
- **Result:** **PASS — `6 passed; 0 failed` (`1,866.05 s`)**, strict `5 s` stall threshold unchanged.
- **Exact telemetry:**
  - `soak=1800s samples=67385 incomplete=2 packets=508642` (**`0.0030%` incomplete**, budget `< 1.0%`)
  - `rtt`: Guest `avg=194ms / max=620ms`, Host `avg=196ms / max=669ms`
  - `zone_migrations=69` (`2.29/min`, `74` epochs across continuous `128 m` border crossings), `role_flips=0` (`rapid<=10s=0`), `veh_handoffs=0`
  - `pop_diag` & `server diag [final]`: `live_vehs=1 live_peds=1`, `reorder_drops=0`, `id_resets=0`, `bad_shared_parent=0`, `detach_occ=0`, `invalid_shared_parent=0`, `reciprocal_detaches=0`, `wanted_flips=0`
  - All 5 sibling `session_link` tests (including open-door + owner lock authority across guest merge/reconnect/repair, repeated outages, stale run rejection, and 2-mission story E2E) also passed in the same run.

### 4.2 5-Minute Full-Pop WAN Chaos / Churn / Handover Soak (`COOP_FULL_POP_SOAK_SECS=300`)
- **Command:** `COOP_FULL_POP_SOAK_SECS=300 cargo test --locked --offline -p coop-client --test full_pop_network -- --test-threads=1 --nocapture` (executed solo after the 30-min soak on the final post-fix `coop-server`)
- **Result:** **PASS — `6 passed; 0 failed` (`328.18 s`)**
- **Exact telemetry:**
  - **Sustained `140p / 72v` WAN churn (`300.0 s`):** `samples=297`, `waves=99`, `handovers=16`, `looks=99`, `dropped_wan_pkts=1761`, `min_steady=(140p/72v)`, `srv_tx avg=280.0 kbps / peak_1s=457.6 kbps (peak_pps=173.5)`, `cli_tx avg=284.1 kbps / peak_1s=391.2 kbps`, `max_pop_dgram=1050 B`, `max_all_dgram=1050 B`, `ipc_drops=0`.
  - **Exact full-pool limits (`640p / 768v` + `u16::MAX` ID/gen wrap):** converged in `1,727 ms`, `max_pop_dgram=1,050 B`, malformed dedup + `entity_gen u16::MAX -> 1` wrap + immediate re-registration **PASS**.
  - **Above-legacy scaling (`320p/160v` & `600p/700v` + measurable overflow):** `320/160` converged in `459 ms`; `600/700` converged in `966 ms` (`steady_srv_tx=843.1 kbps`, `212.2 pkt/s`); overflow `(10p/12v)` counted explicitly without truncation.
  - **WAN `20 ms` / `250 ms` + loss + Beta.2 `AnimWireSnapshot` preservation + `v28` rejection:** `140p/72v` converged in `380 ms` (`20 ms` LAN) and `1,249 ms` (`250 ms` + loss); legacy `Light` profile preserved; `v28` wire client rejected (`client proto v28 != v29`).
  - **Cosmetic reliable lane (`64` vehicle looks / `128` chunks):** drained `54` looks with `0` control-lane stalls.

### 4.3 Option B Animation WAN Suite (`anim_network`)
- **Command:** `cargo test --locked --offline -p coop-client --test anim_network -- --test-threads=1` (executed cleanly on idle CPU after repackaging; an earlier run during concurrent release packaging had hit a single `wan250` timing miss at `rtt max=428 ms`)
- **Result:** **PASS — `7 passed; 0 failed` (`20.13 s`)** across `20/120/250 ms` RTT, jitter, loss, brief overlapping actions, pause freeze hygiene, late join, and reconnect.

---

## 5. Offline vs. Pending Live Verification Summary

- **Verified offline (`0` failures, `0` warnings, `0` skipped Python tests):**
  - Full 6-crate Rust workspace (`707/707` Linux + `453/453` Wine in [`qa/BETA4_PACKAGE.md`](BETA4_PACKAGE.md)), strict Linux + Windows MSVC Clippy, `88/88` Python QA against rebuilt `dist/linux`, `qa/full_pop_replay.py` (`verify-package` + `isolated-test`), `run_free_roam_bot.py --dry-run`, `300 s` Full-Pop WAN chaos soak, and `1,800 s` `session_link` WAN soak.
  - Zero-`/mnt`-write guard verified for `qa/full_pop_replay.py`; `dist/` SHA-256 digests (`9/9` + `7/7`) verified `OK`.
- **Pending live single-game / two-player desktop confirmation (not executed in this offline pass):**
  - Real-engine `script_veh_used` drain after dense `Mirror -> Owner` adoption, `< 4.5 s` warm ramp to `95%` materialization (`qa/full_pop_replay.py --mode live --confirm-live` with `/tmp` IPC/work dirs), live visual verification of headlights/high beams/indicators/horn/burnout/open doors/safe locks/cabin seat shuffle/`ACTION_MODE`, and natural `0 -> 2 -> 0` wanted escape without local police sweep surges.
- **Explicitly blocked features (unchanged, zero dead fields):** remote vehicle radio setter, vehicle `preset_hash` getter, cover-action/cowering stubs, and absent `TASK_PARACHUTE` in target build `1.0.2.1` (see [`qa/BETA4_ENGINE.md`](BETA4_ENGINE.md) §3.2).
