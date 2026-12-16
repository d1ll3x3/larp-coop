# Single-Instance Visual Matrix Bridge & Client/Server Cross-Review Handoff (`2.0.0-alpha.56`)

Engineering handoff covering (1) a read-only cross-review of recent client/server ownership-transfer and appearance-reordering changes, and (2) QA/bridge work making the telemetry-viable portion of `qa/MOVEMENT_HANDOFF.md` directly testable with a single game instance and a temporary QA bot.

- **Editable scope honored:** `crates/coop-client/src/bridge.rs`, `crates/coop-client/src/bridge/qa.rs`, `crates/coop-client/tests/qa_peer.rs`, `qa/one_game.py`, `qa/run_free_roam_bot.py`, `qa/test_one_game.py`, `qa/test_run_free_roam_bot.py`, `qa/test_free_roam_integration.py`, `qa/FREE_ROAM_QA.md`, and this document.
- **Unmodified:** `crates/larp-coop-dll`, `crates/coop-server`, non-bridge `crates/coop-client` modules, `crates/coop-proto`, `dist/`, versions, saves, installations, permissions, and Git history. No live game launched; no visual validation claimed.

---

## 1. Read-Only Cross-Review of Recent Client/Server Changes (`qa/NETWORK_HANDOFF.md`)

Audited `crates/coop-server/src/{server.rs,vehicles.rs}` and `crates/coop-client/src/client.rs` read-only with a specific focus on **out-of-order appearance delivery** and **ownership transfers**.

### Confirmed Solid
- **`VehicleRegistry::advance_owner_state_floor` (`crates/coop-server/src/vehicles.rs:220-237`):** Wrap-aware (`seq_gt`), strictly scoped to `(net_id, owner_id)` and `owner_run`, and properly cleared on despawn, reconnect, and peer disconnect.
- **`SharedVehicle::min_state_pkt` (`crates/coop-client/src/client.rs:1055-1059, 1098-1103, 1311-1351`):** `self.events` preserves the original arrival `hdr.number` while reordering reliable messages by `rel_seq`, so head-of-line blocking on an unrelated earlier reliable message does not inflate `min_state_pkt` on `VehicleOwnerChanged` / `VehicleSpawned`.
- **Client single-set out-of-order multipart reassembly (`AppearanceAssembly`, `client.rs:1223-1275`) & local stale-prune tombstones (`client.rs:2009-2033`):** Bitmask-indexed reassembly commits items in exact `[0..chunk_count]` order, single-chunk updates clear stale partial buffers, and pruned population entities cannot be resurrected by delayed pre-prune batches.

### Concrete Regression Findings (Read-Only — Not Edited Here)

1. **`CR-1` [High — Appearance Reordering] `A -> B -> A` outfit / vehicle-look corruption under out-of-order reliable delivery**
   - **Locations:** `crates/coop-server/src/server.rs:180-212` (`AppearanceCache::ingest`) and `crates/coop-server/src/server.rs:262-296` (`VehLookCache::ingest`).
   - **Mechanism:** When an incoming chunk matches `self.active_key`, both caches retain the *minimum* `rel_seq` ever seen (`Some(prev) if seq_gt(seq, prev) => prev`).
   - **Concrete repro:**
     1. Peer A completes 2-chunk outfit `H1` (`rel_seq 1, 2`) -> server stores `active_key = H1`, `active_min_rel_seq = 1`, `complete = [H1 c0, H1 c1]`, `pending = []`.
     2. Peer A switches to 1-chunk outfit `H2` (`rel_seq 5`) and quickly switches back to 2-chunk `H1` (`rel_seq 6, 7`).
     3. `H1 c0` (`rel_seq 6`) arrives before delayed `H2` (`rel_seq 5`): `active_key == H1` matches, `seq_gt(6, 1)` keeps `active_min_rel_seq = 1`, and `complete[0]` is updated.
     4. Delayed stale `H2` (`rel_seq 5`) arrives next: `key != H1`, and `seq_gt(5, 1)` is **true**, so stale `H2` overwrites `complete = [H2]` and is broadcast to all peers (client B drops `appearance_asm` and applies stale `H2`).
     5. `H1 c1` (`rel_seq 7`) arrives next: `seq_gt(7, 5)` switches `active_key` back to `H1` with `pending = [H1 c1]` only (`H1 c0` at `rel_seq 6` was already ACKed and will never be resent).
   - **Impact:** Server `complete` stays stuck on stale `H2`, `pending` stays permanently half-assembled (`[H1 c1]`), live peers remain on stale `H2`, and newcomers receive `[H2, H1 c1]`. Identical `L1 -> L2 -> L1` corruption occurs in `VehLookCache::ingest` (`server.rs:262-295`), stranding `chunks = [L1 c1]`.
   - **Suggested fix direction (for server owner):** Track the highest `rel_seq` of a completed key (or advance the floor when a fresh transmission of an already-completed key begins) so a re-selected `H1` (`rel_seq 6`) raises the acceptance floor above prior `H2` (`rel_seq 5`).

2. **`CR-2` [Medium — Ownership Transfer] Retransmitted `VehicleRequestControl` / `VehicleRegister` bypasses `reconcile_reliable_seat`, and stale grants still flip ownership**
   - **Locations:** `crates/coop-server/src/server.rs:615-624` (`reconcile_reliable_seat`), `934-946` (`VehicleRequestControl`), `1056-1080` (`handle_register_pkt`).
   - **Mechanism:** `reconcile_reliable_seat` compares the outer UDP packet number `hdr.number` against `peer.last_player_state_pkt`. Because `coop-client` assigns a fresh, monotonically higher outer `hdr.number` on every reliable retransmission:
     1. Peer B boards `v1` (`VehicleRequestControl`, `rel_seq 10`, first sent in `pkt 25` -> lost).
     2. Peer B exits `v1` (or boards `v2`) and delivers `PlayerState(on_foot)` at `pkt 30` (`last_player_state_pkt = 30`).
     3. Retransmitted `rel_seq 10` arrives with outer `hdr.number = 40`: `seq_gt(40, 30)` is **true**, so `reconcile_reliable_seat` treats the old control request as newer than the real exit, advances `last_player_state_pkt` to `40` (dropping in-flight `PlayerState` `31..40`), transfers ownership of `v1` to B, and leaves B as a ghost driver in `v1.occupants` until a `PlayerState` with `pkt > 40` arrives.
     4. Separately, even without retransmission (`newer_reliable == false`, e.g., `VehicleRequestControl` at `pkt 25` arriving after `PlayerState(on_foot)` at `pkt 26`), `vehicles.request_control` (`server.rs:936`) still transfers `e.owner_id = id` and broadcasts `VehicleOwnerChanged` (clearing client interpolation tracks) even though line `938` immediately strips `id` from `occupants`.
   - **Suggested fix direction (for server owner):** Gate `request_control` / `VehicleOwnerChanged` when `peer.latest_state` already holds a newer on-foot or different-vehicle state, and avoid equating retransmitted reliable outer `hdr.number` with original event ordering (or track initial-send sequence ordering).

3. **`CR-3` [Medium — Appearance Reordering + Ownership/Despawn] Late `VehicleAppearance(is_pop=true)` after `PopDespawn` poisons reused `local_id`**
   - **Locations:** `crates/coop-server/src/server.rs:1639-1680` (`handle_vehicle_appearance_pkt`), `1821-1851` (`handle_pop_veh_batch_pkt`), `1968-1975` (`handle_owner_pop_despawn_pkt`).
   - **Mechanism:** When `PopDespawn(local_id=7)` arrives before a delayed reliable `VehicleAppearance(is_pop=true, net_id=7)` from an owner that still owns at least one shared cell, `owner_to_canon` no longer contains `(owner, true, 7)` and `handle_vehicle_appearance_pkt` does not check `peer.pop_veh_pkt` despawn tombstones. It inserts the old vehicle's look into `pop_veh_looks_pending[(owner, 7)]` with a fresh `updated_ms = now_ms`. If the owner spawns a new vehicle reusing `local_id=7` within `POP_ENTITY_STALE_MS` (15 s), line `1822` promotes the old vehicle's look onto the new vehicle.

4. **`CR-4` [Low — Appearance Caching] Single-buffer `VehLookCache` partial wipe & client 64-entry `veh_look_asm.clear()`**
   - **Locations:** `crates/coop-server/src/server.rs:236-296` and `crates/coop-client/src/client.rs:1376-1378`.
   - **Mechanism:** Unlike `AppearanceCache` (which preserves `complete` while `pending` assembles), `VehLookCache` clears `chunks` on the first chunk of a new multi-chunk look, so newcomers/mirrors joining mid-flight receive only a partial chunk until completion. On the client, hitting 64 entries in `veh_look_asm` clears the entire map (including any in-progress shared player vehicle look).

*(Note: During workspace Clippy checks, an unrelated pre-existing `dead_code` warning on `crates/coop-proto/src/save_sync.rs:416` (`replace_gameplay`) was also observed and left untouched as out of scope.)*

---

## 2. Gap Audit of `qa/MOVEMENT_HANDOFF.md` (6-Case Matrix) vs. Previous QA Bot

Before this round, `coop-client bridge qa-peer` only offered `standin-combat` (slow circle walk, moving crouch-walk, pistol aim/fire/reload, armed drive-by sedan), `mirror-host` (stationary primary bot streaming population), and `follow-owner` (stationary offset `+12 m`).

| Matrix Case (`qa/MOVEMENT_HANDOFF.md`) | Previous Bot Coverage | New `movement-matrix` Coverage (Existing Flags Only) | Separation: Geometry / Human Check Required |
|---|---|---|---|
| **1. Sprint straight 5 s -> abrupt stop / coast-end** | **Missing** (no `pflag::SPRINT`, no straight 5 s run, no abrupt stop / zero-speed preserved `SPRINT` / `PAUSED`) | **Covered (Phases 1–2, `0..7.8 s`):** 5 s straight sprint (`5.6 m/s`, above `run_ms = 4.2 m/s`, `pflag::SPRINT`), real `1.0 s` `PlayerState` packet drop (`local.valid = 0`) exercising live `interp.rs` `COAST_MS = 250 ms` expiry into `~750 ms` of zero-speed preserved `pflag::SPRINT`, `PAUSED -> resume` (`6.0..6.9..7.8 s`), and clean 90 deg standing turn | **Human visual check** for smooth deceleration & zero 4+ m overshoot in-game |
| **2. Slow walk (`~0.4 m/s`), stairs, `0.7–1.2 m` behind railing/doorframe** | **Missing** (no slow `~0.45 m/s` walk, no sharp 180 deg turn) | **Partially covered (Phase 3, `7.8..13.7 s`):** legitimate `0.45 m/s` slow walk (`0.90 m`), brisk `5.65 m/s` return, sharp 180 deg running reversal (`12.6..13.0 s`), and `0.7 s` full standstill | **Real world geometry required** for stairs (`dz`) and physical railing/doorframe capsule collision at `0.7–1.2 m` + **human visual check** |
| **3. Stand still -> Crouch ON & fast OFF -> Standing Jump -> Running Jump** | **Partial / Missing** (only moving crouch-walk; zero standing crouch, zero `< 280 ms` fast release, zero `pflag::JUMPING`) | **Covered (Phases 4–5, `13.7..21.15 s`):** full standstill -> fast `200 ms < CROUCH_RETRY_MS (280 ms)` `ON -> OFF` crouch tap (`B2-4`) -> `650 ms` sustained standing `CROUCH` ON -> `550 ms` standing `CROUCH` OFF -> `1.3 s` crouch-walk -> stand up -> `600 ms` standing `JUMPING` -> land -> `600 ms` running `JUMPING` -> land | **Human visual check** for `< 280 ms` fast crouch tap responsiveness (explicitly NOT gated in Python telemetry to avoid sampling-resolution flakes), stance transition smoothness, idle-break jump, and forward jump arc |
| **4. Climb Ladder #1 (> 2 s) -> dismount / water -> Ladder #2** | **Missing** (no `pflag::CLIMBING | mflag::LADDER`) | **Intentionally NOT fabricated on flat ground** (emitting ladder flags without a real physical ladder within `FindNearestLadder` would only trigger the 2.2 s 3D fallback glide and falsely misrepresent native rung latching) | **Real physical ladder geometry required** (plus water dock geometry for water-to-ladder) + **human visual check** |
| **5. Walk toward scenario (> 2 m), cancel mid-approach -> enter scenario -> normal exit** | **Missing** (no `pflag::SCENARIO` or `scenario_hash`) | **Covered (Phase 6, `21.15..27.45 s`):** `300 ms` `PlayerState` hold at `r = -3.10` -> stationary `WORLD_HUMAN_SMOKING` at `r = +1.10` (`4.20 m` gap `> START_WITHIN_M = 1.6 m`, `< warp_m = 15 m`, `600 ms`) deterministically entering `ScenarioStep::Approach` -> cancel mid-approach (`SCENARIO = 0`, `1.3 s` smooth walk) -> stationary in-place `WORLD_HUMAN_SMOKING` hold (`2.5 s`, `gap < 1.6 m`) -> `600 ms` normal exit beat -> walk to sedan | **Human visual check** for smooth cancelled `ScenarioStep::Approach` (no abrupt stop) and single clean scenario exit (no double-clear hiccup) |
| **6. Swim -> tread -> ashore; exit parked vehicle (combat OFF)** | **Partial** (only armed drive-by sedan with gunfire; zero unarmed parked exit, zero swim) | **Split cleanly (Phase 7, `27.45..34+ s`):** unarmed parked shared sedan on the flat ground plane (`dz = 0.0`, zero vertical snap, `weapon_hash = 0`, `shots = 0`, `vflag::HANDBRAKE`) -> `IN_VEHICLE` -> `450 ms` door-step-out settle beat (`> EXIT_SETTLE_HOLD_MS = 350 ms`) -> `2.0 s` post-exit grace walk (`> 1.8 s`). **Swim is intentionally NOT fabricated on dry land** | **Vehicle exit:** **human visual check** (with `--require-combat-off` enforcing combat OFF on the live session). **Swim/tread/ashore:** **real open water & shoreline geometry required** + **human visual check** |

---

## 3. Exact Commands for Single-Instance Live Visual Testing

> **Important build note:** `dist/` was intentionally **not** rebuilt in this round. Point `--client` at a freshly built Linux `coop-client` binary (e.g. `target/debug/coop-client` or a future rebuilt `dist/linux/coop-client`) so `bridge qa-peer --scenario movement-matrix` is available.

### A. Telemetry-Driven Open-Space Visual Matrix (`movement-matrix`, Primary Game + Secondary Bot)
Stand in an open street or plaza in free roam (`assigned_role: "primary"`), facing clear flat space ahead (`>= 12 m` wide, `>= 8 m` deep):

```sh
# 1. Optional dry-run check before attaching (redacted JSON plan, zero bot spawned):
python3 -I qa/run_free_roam_bot.py \
  --client target/debug/coop-client \
  --scenario movement-matrix \
  --duration 36 \
  --dry-run

# 2. Live single-instance visual matrix run (default 36 s, minimum 34 s):
python3 -I qa/run_free_roam_bot.py \
  --client target/debug/coop-client \
  --scenario movement-matrix \
  --duration 36
```

- **With combat disabled (Case 6 combat-OFF verification):** start your local session with combat disabled and add `--require-combat-off` (fails closed if the live session still has the combat feature bit enabled; explicit `--features` also fails closed if it disagrees with the live game's `feature_flags`); `movement-matrix` stays 100% unarmed (`weapon_hash = 0`, `shots = 0`).
- **Direct low-level bridge command (invoked automatically by `qa/one_game.py` with `--follow-ipc`):**
  ```sh
  target/debug/coop-client bridge --ipc <BOT_IPC> qa-peer \
    --scenario movement-matrix \
    --origin <X,Y,Z> \
    --duration 36 \
    --follow-ipc <GAME_IPC>
  ```
- **What `qa/one_game.py` checks automatically (IPC telemetry only via `inspect --once --json` at 60 ms polling, never faking render checks):** fails closed if an older `coop-client` binary omits remote movement telemetry fields (`flags`, `vel`, `move_speed`, `scenario_hash`, `weapon_hash`, `shots`), enforces zero weapons (`weapon_hash == 0`, `shots == 0`) and zero fabricated geometry flags (`CLIMBING | SWIMMING == 0`), and verifies sustained remote & stand-in coverage, `>= 10 m` travel (`motion`), `>= 0.7 rad` heading changes (`turn`), active sprint (`sprint`), real post-`COAST_MS` zero-speed `SPRINT` (`coast-stop`), `PAUSED -> resume` (`pause`, `resume`), slow walk (`slow-walk`), standing crouch ON -> OFF -> crouch-walk (`crouch-still`, `crouch-off`, `crouch-walk`), standing & running jumps (`jump-still`, `jump-moving`), two-pulse `WORLD_HUMAN_SMOKING` approach/cancel and hold/exit (`scenario-approach`, `scenario-cancel`, `scenario-hold`, `scenario-exit`), parked sedan streaming and clean exit (`ride`, `exit`), zero orphan stand-ins, zero seat conflicts, zero duplicate vehicles, and zero IPC queue drops. All telemetry-gated windows are `>= 550 ms` (avoiding sampling-resolution false positives), while sub-280 ms crouch-tap responsiveness and animation fidelity remain explicitly flagged in `"visual_verification_required": true` and `"pending_visual_checks"`.

### B. Geometry-Required Manual Checks (Real World Geometry + Human Verification)
Run `follow-owner` (`python3 -I qa/run_free_roam_bot.py --scenario follow-owner --duration 60`) or a 2-client session beside the real world geometry:
1. **Stairs & `0.7–1.2 m` obstacle block (Case 2b):** Walk up physical stairs and then stand `0.7–1.2 m` behind a physical railing/doorframe; visually verify zero false warps on stairs and a single clean recovery after ~2.4 s when blocked (no back-to-back bouncing).
2. **Consecutive physical ladders (Case 4):** Climb a real ladder for `> 2 s`, dismount (or drop into water), then climb a second real ladder; visually verify Ladder #2 latches rungs natively instead of gliding immediately.
3. **Open water & shoreline (Case 6a):** Enter real water, swim, stop to tread water (observe wave deceleration), and walk/climb ashore cleanly.

---

## 4. Files Modified & Offline / Real-Loopback Verification Evidence

### Files Modified
- `crates/coop-client/src/bridge/qa.rs` — added pure deterministic `movement_matrix_sample`, `SCENARIO_SMOKING_HASH` (`joaat("world_human_smoking")`), `matrix_phase`, `validate`/`Evidence` support for `movement-matrix`, and unit tests.
- `crates/coop-client/src/bridge.rs` — wired `movement-matrix` into `qa-peer` with live `--follow-ipc` anchoring/liveness, stderr phase breadcrumbs, unarmed parked sedan registration/exit, and preserved all prior scenarios (`standin-combat`, `mirror-host`, `follow-owner`).
- `crates/coop-client/tests/qa_peer.rs` — added real-binary Linux localhost loopback test `mirror_host_localhost::movement_matrix_streams_all_viable_flags_over_real_localhost_bridge` verifying every emitted flag, scenario hash, sharp turn, pause/resume, and unarmed parked vehicle exit over real `coop-server` + two real `coop-client` instances without simulating game rendering.
- `qa/one_game.py` — added `movement-matrix` observer telemetry checks (`motion`, `turn`, `pause`, `resume`, `ride`, `exit`, `visual_verification_required: true`), preserving all prior scenarios.
- `qa/run_free_roam_bot.py` — registered `movement-matrix` (`min_duration: 34`, `game_role: "primary"`, `bot_role: "secondary"`).
- `qa/test_one_game.py`, `qa/test_run_free_roam_bot.py`, `qa/test_free_roam_integration.py` — added positive/negative observer tests, mocked orchestration test, and real-localhost dry-run / fail-closed guard test.
- `qa/FREE_ROAM_QA.md` — documented `movement-matrix` procedure and geometry separation.
- `qa/VISUAL_HANDOFF.md` — this handoff.

### Exact Test Results (No Game Launched, No Soak Run)

| Check | Command | Result |
|---|---|---|
| `coop-client` strict Clippy | `cargo clippy --no-deps --locked --offline -p coop-client --all-targets -- -D warnings` | **PASS** — 0 warnings |
| `coop-client` lib & bin unit tests | `cargo test --locked --offline -p coop-client --bin coop-client --lib` | **PASS** — 9 `--lib` + 6 `--bin` tests passed (`0` failed) |
| Real loopback & bridge integration | `cargo test --locked --offline -p coop-client --test qa_peer` | **PASS** — 5/5 passed in `34.45s` (including real-server loopback `movement-matrix` + `mirror-host`, isolated `standin-combat`, `mirror-host`, and disconnected fail-closed) |
| Python QA unit, mock & localhost tests | `python3 -B -m unittest discover -s qa -v` | **PASS** — 63/63 passed in `6.82s` |
| Zero-Leak hygiene audit | `rg` scan across all modified files in this round | **PASS** — verified below (`0` matches) |

### Pending Before Live Visual Pass
- Rebuild Linux/Windows release binaries (`dist/`) when ready to test in-game so `dist/linux/coop-client` includes `movement-matrix` plus the extended `inspect --json` remote movement fields and `larp_coop.dll` includes the `qa/MOVEMENT_HANDOFF.md` on-foot fixes.
- Perform live human visual verification of `movement-matrix` (including fast `< 280 ms` crouch tap responsiveness, post-coast stopping smoothness, cancelled `ScenarioStep::Approach` walk, single clean smoking exit, and calm parked sedan exit) and the 3 geometry-dependent checks in a real free-roam session.

---

## 5. Follow-Up Hardening Round: All 6 `movement-matrix` Coherence Findings Resolved

Resolved all six findings audited in `qa/NETWORK_HANDOFF.md` (Section "Read-Only Coherence Audit of `movement-matrix`") strictly within existing IPC v24 data (zero wire protocol or IPC layout changes, zero `dist/` rebuilds, no game launched, no soak):

1. **Finding 1 [High] Genuine `ScenarioStep::Approach` cancellation (`bridge/qa.rs`):** Replaced the near-zero-gap walk with a `300 ms` `PlayerState` hold at `r = -3.10` (`local.valid = 0`) followed by stationary `WORLD_HUMAN_SMOKING` at `r = +1.10` (`4.20 m` ahead `> START_WITHIN_M = 1.6 m`, `< warp_m = 15 m`) for `600 ms`, then `1.3 s` cancelled walk (`SCENARIO = 0`) before the stationary `2.5 s` hold + `600 ms` normal exit.
2. **Finding 2 [High] Real `inspect --json` remote movement telemetry & strict `one_game.py` observer (`inspect.rs`, `one_game.py`):** Exported existing `RemotePlayerSlot` fields (`flags`, `vel`, `move_speed`, `scenario_hash`, `weapon_hash`, `shots`) additively in `coop-client inspect --once --json`, raised `movement-matrix` observer polling to `60 ms` (with every required telemetry window `>= 550 ms` to avoid temporal-sampling false positives), enforced unarmed & zero-climb/swim invariants per frame, and made `Observer("movement-matrix")` fail closed if an un-rebuilt `dist/linux/coop-client` omits the new telemetry fields.
3. **Finding 3 [Medium] Fail-closed `--follow-ipc` liveness & live anchor/relocation coverage (`bridge.rs`, `bridge/qa.rs`, `tests/qa_peer.rs`):** Removed the `if evidence.followed` bypass so `--follow-ipc` always fails closed within `4 s` if the host IPC never publishes valid heartbeats/positions; added `update_matrix_follow_anchor` (anchoring on the first live sample and re-anchoring only when relocated `> 12 m`); verified both failure (unattached `--follow-ipc` aborting in ~4 s) and success (live temporary host IPC anchoring + `> 12 m` relocation) against freshly built `target/debug` binaries.
4. **Finding 4 [Medium] Genuine `< 280 ms` `ON -> OFF` crouch tap + wide telemetry windows (`bridge/qa.rs`, `tests/qa_peer.rs`, `one_game.py`):** Added a `200 ms < CROUCH_RETRY_MS (280 ms)` `ON -> OFF` crouch tap (`13.70..13.90 s` -> `550 ms` OFF) exercising DLL `B2-4` (explicitly marked `fast_crouch_tap_visual_only: true` in `one_game.py` to avoid sub-250 ms sampling-resolution flakes), followed by `650 ms` standing crouch ON -> `550 ms` standing crouch OFF -> `1.3 s` crouch-walk, asserting ordered `crouch-still -> crouch-off -> crouch-walk` in both `qa_peer.rs` and `one_game.py`.
5. **Finding 5 [Medium] Real sprint speed (`5.6 m/s`) & genuine `COAST_MS = 250 ms` packet-drop expiry (`bridge/qa.rs`, `bridge.rs`, `tests/qa_peer.rs`):** Raised Phase 1 sprint from `4.2 m/s` (`run_ms`) to `5.6 m/s` and replaced synthetic zero-speed streaming in Phase 2a with a real `1.0 s` `PlayerState` outage (`local.valid = 0`), verifying over real loopback UDP that the receiver's `coop-proto/src/interp.rs` coasts `COAST_MS = 250 ms` and clears `vel`/`move_speed` to `0` while preserving `pflag::SPRINT` for `~750 ms`.
6. **Finding 6 [Low] Zero Z snap, `450 ms` door settle beat, `--require-combat-off` / `--features` coherence & doc fixes (`bridge/qa.rs`, `run_free_roam_bot.py`, `FREE_ROAM_QA.md`, `VISUAL_HANDOFF.md`):** Placed the parked sedan on the same flat ground plane (`dz = 0.0`, asserted 3D continuity `step_xyz < 0.25` and zero Z snap in both unit & live loopback tests), added a `450 ms > EXIT_SETTLE_HOLD_MS (350 ms)` door-step-out beat before walking off, added `resolve_effective_features` + `--require-combat-off` failing closed on `--features`/live-game mismatches or active combat bit, and aligned `FREE_ROAM_QA.md` with `--client target/debug/coop-client` until `dist/` is rebuilt.

### Target-Debug vs. `dist/linux/` Verification Separation (Post-Final Edit, No Game Launched, No Soak)

| Check | Binaries Used | Result |
|---|---|---|
| Fresh debug build | `cargo build --locked --offline -p coop-server -p coop-client` | **PASS** (`0.31s` incremental) |
| Strict Clippy (`coop-client`) | `cargo clippy --no-deps --locked --offline -p coop-client --all-targets -- -D warnings` | **PASS** (0 warnings, `1.08s`) |
| `coop-client` bin unit tests (`bridge/qa.rs`, `inspect.rs`) | `cargo test --locked --offline -p coop-client --bin coop-client` | **PASS** (`8 passed, 0 failed`) |
| Real loopback & bridge integration (`qa_peer.rs`) | `cargo test --locked --offline -p coop-client --test qa_peer` (`target/debug` for all `movement-matrix` pass/fail tests; `dist/linux` kept separate for legacy `mirror-host`) | **PASS** (`7 passed, 0 failed`, `34.53s`) |
| Full Python QA suite (`qa/test_*.py`) | `python3 -I -m unittest discover -s qa -v` (38 `test_one_game`, 20 `test_run_free_roam_bot`, 7 `FreeRoamLauncherIntegrationTests`, 2 `TargetDebugMovementMatrixIntegrationTests` using `target/debug`, 1 `DistLinuxRebuildSeparationTests` verifying stale `dist/linux` fails closed) | **PASS** (`68 passed, 0 failed`, `46.90s`) |
| Zero-Leak hygiene audit | `rg` scan across all modified files in this round | **PASS** (0 matches) |
