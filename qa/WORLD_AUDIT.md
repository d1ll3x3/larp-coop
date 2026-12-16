# World & One-Game QA Telemetry Audit (`alpha.56` Working Tree)

Read-only audit of runtime telemetry (`coop-ipc`, `coop-client`, `coop-server`, `larp-coop-dll`) and offline QA observer verification (`qa/one_game.py`, `qa/test_one_game.py`).

This audit evaluates **what `coop-client inspect --once --json` actually proves versus what it cannot observe**. It does not run live game launches, story missions, or save mutations, and does not claim release readiness.

---

## 1. Evidence Provenance: Client Network State vs. Game-DLL State

`coop-client inspect --once --json` (`crates/coop-client/src/inspect.rs`) merges two distinct writers from shared memory:
1. **`coop-client`** (network process): writes connection state, remote peer snapshots (`remotes`), shared vehicle slots (`vehicles`), party state (`party`, `party_wanted`), and received world-population zone/counts (`pop`, `zone_role`).
2. **`larp-coop-dll`** (in-process game script thread): writes `game_heartbeat`, `attach_state`, `local.*` (`valid`, `pos`, `stand_ins`, `vehicle_net_id`, `seat`, `owned_vehicles`, `wanted_level`), and header live world counters (`world_pop_peds_live`, `world_pop_vehs_live`, `ped_pool_pct`, `veh_pool_pct`, `alloc_frag_pct`).

| `inspect --json` Field | Writer | What It Proves | What It Does NOT Prove |
|---|---|---|---|
| `remotes[]` (`pos`, `in_vehicle`, `vehicle_net_id`, `seat`, `revive`, ...) | `coop-client` (`ClientState`) | Server admitted peer and client holds a peer slot. | Peer liveness freshness (`RemotePlayerSlot.age_ms` exists in `coop-ipc` but is omitted by `inspect.rs`), stand-in spawn, stand-in coordinates, or rendered animation. |
| `local.stand_ins` | `larp-coop-dll` (`win/game.rs`) | Count of `Avatar` instances currently in `Stage::Here` (where the engine reports `exists(id)` on each tick). | Per-peer identity (aggregate count only), stand-in world position error, visibility, clothing/weapon appearance, recreate count, or animation playback. |
| `pop` (`owner_id`, `solo`, `is_owner`, `peds`, `vehs`), `zone_role` | `coop-client` (`RemotePopSnapshot`) | Client received `ZoneAssignment` and buffered `PopPedBatch`/`PopVehBatch` entries within `POP_STALE_MS` (4.5 s). | That the game DLL spawned or rendered any mirrored ped or vehicle. |
| `world_pop_peds_live`, `world_pop_vehs_live` | `larp-coop-dll` (`win/world.rs` -> `win/mod.rs`) | In Mirror mode (`zone_role == 2`, `!solo`, `!is_owner`), counts `MirrorPedStage::Here` and `MirrorVehStage::Here` handles live in the game. In Owner mode (`zone_role == 1`), counts owner-published entities instead. | Visual rendering, non-underground placement, smooth walking/driving animation, mirrored vehicle damage, police hostility/calm behavior, or zero unmirrored ambient leaks. |
| `vehicles[]` (`net_id`, `owner_id`, `model`, `kind`, `pos`, `flags`, `age_ms`) | `coop-client` (`MAX_VEHICLE_SLOTS = 8` nearest of `MAX_VEHICLES = 16`) | Server shared-vehicle registry slots known to the client; `age_ms >= 0` proves `VehicleState` packets arrived from a remote owner (`-1` means `u32::MAX`, never streamed or locally owned). | That the DLL spawned or adopted a physical proxy entity (`SHARED_VEHICLES` in `win/game.rs` is not written to IPC), or that no second physical street/mirror copy exists beside it. |
| `local.vehicle_net_id`, `local.seat`, `local.owned_vehicles` | `larp-coop-dll` (`win/vehicles.rs` -> `win/game.rs`) | Local player's bound shared vehicle/seat (including frame-0 boarding via `GetSeatPedIsTryingToEnter` and `DECK_SEAT = 15`), plus count of active `LocalSnapshot.owned` vehicles (cap `MAX_OWNED = 4`). | Which specific `net_id`s are owned locally, whether a handoff reused the entity in place, or whether a remote stand-in physically sits in the reported seat. |
| `party_wanted` vs. `local.wanted_level` | `coop-client` vs. `larp-coop-dll` (`win/fight.rs`) | Server party wanted state (`party_wanted`) vs. actual engine `GetPlayerWantedLevel` applied in-game (`local.wanted_level`). | Whether law-enforcement NPCs actually turned hostile or stood down cleanly. |
| `game_heartbeat`, `client_heartbeat`, `queues.*_dropped` | DLL + client | Script thread and client loop progress; SPSC event ring integrity. | Event contents (`VehicleDamage`, `Impact`, `Appearance`, `PopDespawn`, `VehicleOwnerChanged` are transient SPSC events invisible in snapshots). |

---

## 2. Area-by-Area Audit Findings

### 2.1 Continuous Remote Presence and Sustained Follow
- **Previous false positives in `qa/one_game.py`**:
  - `"stand-in"` and `"nearby"` were one-frame latches: a single valid frame followed by minutes of `remotes = []`, `local.stand_ins = 0`, or `dist >= 30 m` still passed `finish()`.
  - Absent frames (`not remote` or `not local.valid`) returned `False` and were discarded with no gap counter, no absence duration, and no trailing-absence check.
  - `main()` kept resetting its liveness timer whenever `remote` existed in `remotes`, even if `local.stand_ins` dropped to `0` or the peer drifted away.
  - `expected_duration` (`--duration`) was never passed to `Observer`, so a 30-minute `follow-owner` run could pass on 1 sample.
- **Improvements implemented**:
  - Added `IntervalTracker` tracking `active_frames`, `total_frames`, `active_duration_s`, `max_streak_s`, `startup_delay_s`, `gap_count`, `sampling_gap_count`, `max_gap_s`, `total_gap_s`, `trailing_gap_s`, `coverage_after_first`, and `present_at_end`.
  - Consecutive active samples separated by more than `max_sample_step` (default `2.0 s`) are recorded as **sampling gaps**, never credited as confirmed active duration (prevents faking a 10 s sustained run with 2 frames).
  - `follow-owner` now enforces sustained `follow` (`remote` present + `local.valid` + `local.stand_ins >= 1` + distance `< 30 m`) across `min_duration` (derived from `expected_duration` when provided, default `4.0 s`), bounded `max_gap` (`2.0 s`), `>= 85%` post-startup coverage, and non-vanished presence at completion.
  - Transient scenarios (`standin-combat`, `mirror-host`) preserve their ordered event checks while also failing if `remote` or `stand_in` flashes once and vanishes or drops out past `max_gap`.
  - `main()` now tracks both `game_heartbeat` and `client_heartbeat` independently of peer presence and forwards `now` and `expected_duration` to `Observer`.

### 2.2 Mirrored Pedestrians and Traffic
- **Previous false positives in `qa/one_game.py`**:
  - `"traffic"` checked only `pop.owner_id`, `not pop.solo`, `pop.peds`, and `pop.vehs` — all written by `coop-client` upon receiving UDP packets. A game with `world_pop_peds_live == 0` and `world_pop_vehs_live == 0` (models failed to load, pool cap hit, open-world disabled, or stuck cutscene) still passed.
  - `"wanted"` and `"clear"` checked only `party_wanted` (client/server), never verifying `local.wanted_level` (actual game engine wanted level).
  - One-frame mirrored traffic followed by complete disappearance still passed.
- **Owner-mode aliasing hazard discovered in `win/world.rs`**:
  - `win/world.rs` publishes non-zero `world_pop_peds_live` and `world_pop_vehs_live` in **both** Owner mode (lines 840–841, counting owner-published entities) and Mirror mode (lines 889–890, counting `Mirror*Stage::Here` entities).
  - Counting `world_pop_*_live > 0` without verifying `zone_role == 2`, `not pop.solo`, `not pop.is_owner`, and `pop.owner_id == peer_id` would misclassify Owner mode as live mirrored traffic.
- **Improvements implemented**:
  - `Observer` now tracks `mirror_net` (client Mirror-mode receipt) and `mirror_live` (Mirror-mode receipt + `local.valid` + `world_pop_peds_live > 0` + `world_pop_vehs_live > 0`) separately.
  - `mirror-host` fails explicitly when client receives traffic that never spawns live in-game, when Owner mode masquerades as Mirror mode, when live mirror traffic vanishes after appearing, or when `party_wanted` transitions fail to apply/clear in `local.wanted_level`.
  - **Sustained `mirror-host` duration enforcement (`qa/one_game.py`, `qa/test_one_game.py`)**: `mirror-host` no longer passes on a final-frame-only or brief 2-frame tail of live mirrored traffic (`0.0–0.25 s` over a 36 s run). `Observer::finish()` now requires continuous live mirror samples (`active_frames >= 2` and `active_duration_s > 0.0`) AND a minimum sustained `active_duration_s` (`_default_mirror_min_duration(expected_duration)` -> `max(2.0, min(expected - 2.0, expected * 0.50))` when `expected_duration >= 4.0`, e.g. `18.0 s` for a 36 s run, or `min(DEFAULT_MIRROR_MIN_DURATION_S = 4.0, observed_span * 0.50)` when `expected_duration` is omitted). Code inspection of `qa/test_one_game.py` (`MirrorWorldTests`) confirms explicit unit coverage rejecting 1-frame final and 2-frame tail live traffic over 36 s while accepting sustained 36 s live traffic with realistic warmup and a brief 0.5 s blip.

### 2.3 Duplicate Vehicles
- **Runtime mechanisms verified**:
  - `coop-server` (`crates/coop-server/src/vehicles.rs`) deduplicates registrations of the same `model` within `DEDUP_SAME_M = 3.0 m`.
  - `larp-coop-dll` (`crates/larp-coop-dll/src/win/vehicles.rs`) binds matching local rides, promotes in-place mirrored street vehicles (`self.promoted`), or adopts nearby empty/slow street vehicles before spawning a new proxy.
- **Observable checks added in `qa/one_game.py`**:
  - Hard invariant failure on duplicate `net_id` entries in `frame["vehicles"]`.
  - Hard invariant failure on two distinct `net_id`s sharing the same known `model` (and `kind`) within `3.0 m` (`DUPLICATE_VEHICLE_DIST_M`).
- **Remaining blind spots**:
  - `inspect --json` cannot observe physical engine vehicle entities, `SHARED_VEHICLES`, or per-entity `PopVehSlot` coordinates. A failed mirror-to-proxy promotion or failed street adoption that leaves **two physical vehicles** in the world under **one** shared `net_id` is invisible to `inspect --json`.

### 2.4 Seat and Owner Transitions
- **Previous false positives in `qa/one_game.py`**:
  - `"ride"` did not check `r["seat"]` (a passenger in `seat == 0` satisfied a driver ride check).
  - `"ride"` did not check `v["age_ms"]` (an unstreamed `VehicleSpawned` stub with `age_ms == -1` passed without any `VehicleState` stream).
  - `"exit"` checked only `not r["in_vehicle"]`, ignoring a stale non-zero `vehicle_net_id`.
  - Neither seat transitions nor ownership handoffs (`vehicles[].owner_id`) nor same-seat collisions between local and remote players were recorded or checked.
- **Improvements implemented**:
  - `standin-combat` `"ride"` now requires `seat == -1` (`DRIVER_SEAT`), matching `owner_id == peer_id`, and streamed vehicle state (`age_ms >= 0` when present).
  - `"exit"` now requires `not in_vehicle` and `vehicle_net_id == 0`.
  - `Observer` records all `owner_changes`, `remote_seats`, and `local_seats` transitions with relative timestamps.
  - Tracks same-vehicle, same-seat conflicts between `local` and `remote` (excluding `DECK_SEAT = 15`), tolerating a 1–2 frame latency race during live seat swaps while failing if a conflict persists for `>= 3` consecutive frames.
  - **Server-side packet ordering (`crates/coop-server/src/server.rs`, `crates/coop-server/src/vehicles.rs`)**: authenticated packet numbers with wrap-aware ordering (`seq_gt`) are now enforced per peer run for `PlayerState` and separately per `(vehicle_net_id, owner_id)` and owner run for `VehicleState`, with bounded lifetime cleanup on despawn, disconnect, and same-endpoint new-run reconnect. Out-of-order `PlayerState` packets can no longer reverse driver entry/exit, poison same-endpoint reconnect snapshots, or trigger wrong `VehicleRequestControl` grants, and out-of-order same-owner `VehicleState` packets can no longer rewind shared vehicles while keeping multi-vehicle streams, owner transfers, reliable delivery, population, and replay protection intact.

### 2.5 Disconnect and Return
- **Runtime behavior verified**:
  - Clean `Goodbye` or server `TIMEOUT_MS` (`8000 ms`) runs `remove_peer` (`crates/coop-server/src/server.rs`): broadcasts `PlayerLeft`, clears occupancy, purges owner OneSync population entities, migrates shared vehicle ownership (`VehicleOwnerChanged`), and sends `ZoneAssignment { solo: true }`.
  - `larp-coop-dll` removes avatars absent from `active_slots` (`local.stand_ins -> 0`), releases mirrors (`world_pop_*_live -> 0`), and restores local ambient density.
  - On reconnect from a fresh session, `allocate_player_id` assigns the lowest free slot (`1..=max_players`), so a 2-player session usually reuses the same ID, whereas >2-player sessions can assign a different ID.
  - On fast same-endpoint resume (`server.rs:895-920`), the server keeps the peer slot and **never emits `PlayerLeft`**; other clients see a silent pause without removing the peer from `remotes`.
- **Improvements implemented**:
  - Absent frames are now fed through all trackers and vehicle invariant checks (capturing `owner_changes` during peer absence).
  - Tracks `remote_disconnects`, `remote_returns`, and `orphan_stand_in_frames` (`local.stand_ins > 0` when disconnected or `remotes == []`), failing if orphan stand-ins persist past a 1-frame cleanup grace (`max_orphan_streak > 1`).
  - Added an offline-testable `"disconnect-return"` observer scenario (plus optional `allow_server_disconnect=True` for local client reconnect) that requires initial live presence -> observed disconnect -> `stand_ins` cleared to `0` (and live mirrors cleared if active) -> peer return -> sustained post-return stand-in recovery without duplicate peers or duplicate vehicles.

### 2.6 Free-Roam Continuity Under Selective `PlayerState` Outages (`0.5–3 s`)
- **Interpolation & jitter hardening (`crates/coop-proto/src/interp.rs`, `crates/coop-proto/tests/locomotion_audit.rs`)**:
  - Once on-foot position extrapolation exhausts `COAST_MS` (`250 ms`), `Track::sample` now clears stale `vel` (`[0, 0, 0]`) and `move_speed` (`0.0`) without mutating or inferring any protocol flags. Genuine pause (`PAUSED`), vehicle (`IN_VEHICLE`, `ON_DECK`), swimming (`SWIMMING`), jumping/falling (`JUMPING`, `FALLING`), dead/ragdoll, clock restarts, and `PoseBuffer` coexistence are preserved untouched.
  - `Track::push` and `VehicleTrack::push` no longer feed discarded older or duplicate timestamps into `measure()` (eliminating fake adaptive delay inflation on `< 50 FPS` senders, paused keepalives, and out-of-order arrivals), and an unpaused frozen `time_ms` no longer refreshes `heard_ms` indefinitely past `STALE_MS` (`4,500 ms`).
- **End-to-end simulated-link verification (`crates/coop-client/tests/session_link.rs`)**:
  - Added `free_roam_partial_player_state_outage_brakes_bounded_peer_while_world_and_vehicles_continue`, driving two real `Client` loops and one `Server` loop over the simulated `120–240 ms` RTT / reordered / 1-in-23-drop link in pure free roam (`flags = 0`, no missions) while dropping **only** Host's `PlayerState` across `0.5–2.6+ s` (`age_ms` observed past `2,500 ms` inside `STALE_MS = 4,500 ms`):
    - **Receiving Guest IPC (`remotes[0]`)**: teammate brakes cleanly (`vel == [0, 0, 0]`, `move_speed == 0.0`) on every tick from `age_ms >= 500 ms` through `>= 2,500 ms` (`>= 50` sustained ticks), with position tightly bounded within `COAST_MS` (`cut_host_x + 4.2 * 0.25 s`) and stationary (`< 1e-4 m` drift) while Host continues running `> 6 m` ahead.
    - **No disappearance or duplication**: `remote_count == 1`, single active remote slot matching Host, `age_ms < u32::MAX`, `PlayerJoined == 1`, `PlayerLeft == 0`, and zero IPC queue drops throughout outage and resumption.
    - **Continuous ambient traffic & shared vehicle updates**: while Host's `PlayerState` is cut, Guest's IPC continues receiving advancing positions for the mirrored ambient vehicle (`model 1010`), mirrored ambient pedestrian (`model 2020`), and single-copy shared vehicle (`model 12345`, `age_ms < 1000 ms`) with `zone.solo == 0`, `veh_count == 1`, `ped_count == 1`.
    - **Clean resumption**: once Host's `PlayerState` is restored, Guest IPC recovers `age_ms < 500 ms`, catches up position smoothly past the frozen spot, restores live running `vel` and `move_speed`, and continues advancing traffic and shared vehicle positions with zero join/leave churn.
- **Boundary of what this proves**:
  - Proves end-to-end protocol, server, client, and shared-memory IPC continuity under simulated WAN reordering, background loss, and `0.5–3 s` selective `PlayerState` blackouts (and directly inspects `RemotePlayerSlot.age_ms` in shared memory, which `coop-client inspect --json` still omits).
  - Does **not** prove rendered in-game stand-in braking animation, physical proxy vehicle rendering, or a live real-game visual session (human visual checks in Section 5 remain a separate open gate even after the `alpha.56` 30-minute simulated soak in Section 6).

---

## 3. Rendered Animation Boundary (Never Inferred from Network State)

`qa-peer` scripts rich gameplay sequences (`standin-combat`: walk arc, crouch-walk, pistol aim/fire, reload task `0x154`, drive-by shots, `VehicleDamage`, engine off, full repair, exit; `mirror-host`: walking pedestrians, moving and damaged street cars, armed cop calm/hostile/calm).

**None of the following can be proven from `coop-client inspect --once --json` and must never be inferred from network or IPC snapshots:**
- Locomotion gait, crouch stance, heading turns, vault/climb/swim/ladder animations, or absence of T-posing/gliding.
- Weapon equip, aiming posture, gunfire muzzle/recoil, native reload playback, or absence of phantom gunfire on vehicle exit.
- Stand-in visual seating inside a vehicle or door-entry/exit animations (`local.stand_ins` only proves `Stage::Here`).
- Visible vehicle damage (burst tyres, smashed windows, missing doors, smoke) and visible repair restoration (`VehicleDamage` is a transient SPSC event, not in `inspect` JSON).
- Vehicle visual look/livery matching (`VehicleAppearance` is a transient SPSC queue).
- Mirrored pedestrian walking animation or police AI hostility/stand-down behavior.

---

## 4. Measurement Blind Spots Matrix

| Area | Blind Spot in `inspect --json` | Why IPC Cannot See It | Existing Non-IPC Signal | Impact |
|---|---|---|---|---|
| Remote freshness | Silent remote freeze before 8 s timeout or during same-endpoint resume | `RemotePlayerSlot.age_ms` exists in `coop-ipc` but is not emitted by `inspect.rs` | `coop-client` / DLL logs | High: a frozen remote looks present until `PlayerLeft`. |
| Stand-in accuracy | Stand-in world coords, visibility, distance error, recreate loops | Only aggregate `local.stand_ins` count is written to `LocalSnapshot` | DLL `SessionHealth` periodic log (`ped_err`, `recreate`, `tps/min`) | High: an invisible, stuck, or recreating stand-in still reports `stand_ins == 1`. |
| Mirror world leaks | Local unmirrored ambient peds/cars leaking alongside mirrored traffic | No separate counter of non-mirrored ambient entities in IPC (`ped_pool_pct`/`veh_pool_pct` are global pool totals) | Visual inspection + DLL `world_pop` logs | High: double traffic or ambient leaks can hide behind low pool percentages. |
| Physical vehicle duplicates | Duplicate physical car when mirror promotion or street adoption fails | `vehicles[]` is client-side; `SHARED_VEHICLES` proxy count and `PopVehSlot` coords are not in `inspect` JSON | Visual inspection + DLL `vehicles` / `world_pop` logs | High: two cars rendered on screen under one `net_id`. |
| Proxy spawn failure | Shared vehicle stuck in `Car::Asking` or `Car::Failed` | `vehicles[]` lists server slots even if the local DLL never spawned the proxy | DLL `vehicles` log + visual inspection | High: `ride` passes on network state even if no car spawned in-game. |
| Seated stand-in & handoff | Stand-in physically in seat; in-place proxy->owned transition without recreate | `local.owned_vehicles` is count-only; stand-in `riding`/`in_seat` not in IPC | Visual inspection + DLL `vehicles` / avatar logs | Medium-High: seat desync or visual blink on handoff goes unseen. |
| Combat, damage & animation | All rendered animations, weapon fire/reload, damage/repair, cop AI aggression | Not serialized in snapshots (damage/impacts travel via transient SPSC queues) | Visual inspection / screenshots + `task_mirror` & DLL logs | High: IPC pass proves signaling only, never visual fidelity. |
| Multi-player peer ID shift | Reconnecting peer receiving a different `player_id` when >2 players participate | `Observer` keys on a fixed `peer_id` | Server log (`player #N joined`) | Low in 2-player one-game QA; relevant for 3–4 player sessions. |

---

## 5. Recommended Live Checks (Human / Visual Verification)

Run these in free roam with isolated test copies (never launch games automatically from offline QA scripts). Pair every check with the DLL `SessionHealth` log and `qa/one_game.py` JSON output.

1. **Sustained Remote Presence & Follow (`follow-owner`, 5–30 min)**:
   - Walk, jog, sprint, turn corners, and cross a 128 m zone boundary while keeping the remote stand-in in view.
   - **Confirm visually**: continuous native walk/run animation, smooth heading turns, no disappearing/reappearing blink, no underground clipping or T-pose.
   - **Confirm in telemetry/logs**: `one_game.py` reports `gap_count == 0` (or tiny bounded blips) and high `active_duration_s`; DLL `SessionHealth` log shows `0.00 tps/min` (or minimal warps), `recreate == 0`, and tight median/p95 ped error.

2. **Mirrored Pedestrians, Traffic & Wanted Cycle (`mirror-host`)**:
   - Stand on an active street as Mirror Secondary while Host Primary streams street vehicles, sidewalk peds, damaged car #2, and police ped #104.
   - **Confirm visually**: sidewalk peds walk smoothly (not sliding/frozen), moving street traffic rolls on wheels, damaged street car shows smoke/tyre/window damage, no doubled ambient traffic spawns beside mirrors, and police ped holds fire at 0-star, engages at 2-star, and stands down cleanly at 0-star.
   - **Confirm in telemetry**: `one_game.py` shows sustained `mirror_live` (`world_pop_peds_live > 0`, `world_pop_vehs_live > 0`, `zone_role == 2`) and both `party_wanted` and `local.wanted_level` follow `0 -> 2 -> 0`.

3. **Single-Copy Shared Vehicle & Street Promotion (`standin-combat` + 2-player drive)**:
   - Have one player enter a mirrored street vehicle while the other watches from 10–25 m away; drive away, apply damage, and repair.
   - **Confirm visually**: exactly one physical vehicle (no ghost shell left behind), smooth wheel/suspension motion, visible damage appears on both screens and disappears cleanly after repair, and the rider exits beside the door with zero phantom gunfire.

4. **Seat & Owner Transitions (2-player vehicle swap)**:
   - Board as passenger while partner drives, have partner exit, move into driver seat (or swap seats), then drive 200 m.
   - **Confirm visually**: no friendly carjacking loop, no vehicle recreate/blink on ownership handoff, damage/appearance remain intact after handoff, and steering control becomes immediately responsive for the new driver.
   - **Confirm in telemetry**: `transitions.owner_changes` records a single clean `A -> B` transition with no ping-pong, and `seat_conflicts` stays `0` (or at most a single transient latency tick).

5. **Disconnect and Return (clean quit, >8 s hard cut, and <8 s short blip)**:
   - Disconnect the partner cleanly (`Goodbye`), wait 3 s, then reconnect; repeat with a >8 s network cut while the partner owns a nearby shared vehicle, and with a 3 s short cut.
   - **Confirm visually**: on disconnect/timeout, partner stand-in vanishes cleanly (no frozen orphan ped), shared vehicle remains physical and drivable under migrated local ownership, and local ambient traffic resumes smoothly; on return, exactly one stand-in reappears, no duplicate vehicle spawns, and mirror traffic resumes cleanly without visual doubling.
   - **Confirm in telemetry**: `stand_ins` drops to `0` during absence (`max_orphan_streak <= 1`), `owner_changes` shows clean migration, and post-return presence sustains with zero duplicate peers or duplicate vehicles.

---

## 6. Offline & Simulated-Link Verification Record (Updated `alpha.56` Tree)

Executed offline without launching the game, running real story missions, or validating rendered visuals:
- `COOP_LINK_SOAK_SECS=1800 cargo test --locked --offline -p coop-client --test session_link -- --test-threads=1` (**current `alpha.56` 30-minute simulated soak**, supervisor-verified from log) — **`4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1844.97s`** (supersedes the historical pre-`alpha.56` 30-minute simulated soak; covers protocol/server/client/IPC continuity over the simulated WAN link only, not live in-game rendering).
- `cargo test --locked --offline -p coop-client --test session_link` (short suite, `COOP_LINK_SOAK_SECS` unset) — **4 passed, 0 failed** (includes `free_roam_partial_player_state_outage_brakes_bounded_peer_while_world_and_vehicles_continue`, `same_endpoint_resume_and_ownership_transfer_clean_stale_population`, `mission_and_cutscene_recover_after_guest_link_outage`, `repeated_outages_and_stale_previous_run_packets_recover_cleanly`; the outage regression also passed 5/5 consecutive isolated runs).
- `cargo test --locked --offline --workspace --no-fail-fast` (`COOP_LINK_SOAK_SECS` unset) — **487 passed, 0 failed, 1 ignored** (includes `coop-client` 30 — with `client_server` 2, `phase23` 2, `phase4` 2, `qa_peer` 4 including real-binary localhost `mirror-host` network population verification, `cli_secret_stdin` 4, `session_link` 4 — `coop-ipc` 9, `coop-launcher` 64 + 1 ignored, `coop-proto` 54, `coop-server` 72, `larp-coop-dll` 258); `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` passed with **0 warnings**.
- `python3 -I -m unittest discover -s qa -v` — **59 passed, 0 failed** (35 `qa/test_one_game.py` including `mirror-host` sustained live-traffic duration checks, 18 `qa/test_run_free_roam_bot.py`, and 6 `qa/test_free_roam_integration.py` against real Linux `dist/linux/` binaries).

**Still pending (open real-game gates):** live visual session and human free-roam checks in a running game window (Section 5: stand-in locomotion/braking, mirrored traffic/pedestrian rendering and absence of ambient leaks, single-copy vehicle promotion/damage/repair, seat handoffs, disconnect/return, and live 30-minute real-game stability), real story mission recording, isolated campaign save swap/restore, and real multi-player WAN chaos.
