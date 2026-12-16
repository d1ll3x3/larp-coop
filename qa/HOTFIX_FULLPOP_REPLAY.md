# Full-Pop Real Capture -> Deferred Mirror Replay QA Contract & Isolated Verification (`2.0.0-beta.3.1`)

- **Goal:** Enable single-instance live QA of **100% genuine, engine-generated Full-pool population** (real traffic, real pedestrians, real drivers, real police — zero synthetic 4-actor scripts, zero fabricated models, zero spatial offset) by capturing the live Secondary game's authentic `Owner` `LocalPopSnapshot` stream and replaying it back to the same live game as `Mirror` via a temporary `Primary` `sim_owner` bot.
- **Constraints honored:** Zero production edits (`crates/` and `dist/` untouched), zero DLL recompile/reinstall, zero save or launcher INI changes, zero forced wanted stars or missions, zero player teleports, strictly isolated ephemeral loopback verification (`connected_to_27060 = false`), and **awaiting explicit user confirmation before any live connection**.
- **Temporary QA tooling location (private scratch outside repo):** `full-pop-replay-qa/` (`fullpop-replay-driver` + `run_fullpop_replay_qa.py`, `0700`).

---

## 1. Two-Stage Capture -> Deferred Mirror Replay Contract

### Stage 1 — Authentic `Owner` Capture (Primary Bot WITHOUT `sim_owner`)
1. **Preflight gate:** Live game must be `Attached`, `role = secondary`, `local.valid = true`, `in_mission = false`, `in_cutscene = false`, `paused = false`, `story.phase = Idle`, `remote_count = 0`, `party_wanted = 0`, `local_wanted = 0`, advancing heartbeats.
2. **Non-`sim_owner` join:** Temporary `Primary` bot acquires its own isolated `0700` `peer_ipc` via RAII `Lease` (`game_pid` CAS) and publishes only its unarmed stand-in `LocalSnapshot` beside the player (`origin + [4.5, 2.0, 0.0]`, `wanted_level = 0`, `wanted_epoch = 0` so zero `WantedReport` is emitted). Because `ACTION_CLAIM_SIM_OWNER` is **not** called, `coop-server` classifies the bot as `world_pop_capable = false` and keeps the real Secondary engine as **Owner (`is_owner = true`, `solo = false`)**.
3. **Dual-direction real capture (`capture_secs` at `20 Hz`):**
   - Reads the live game's genuine `LocalPopSnapshot` **strictly read-only** (`host.read_pop_local_into`), recording timed frames (`offset_ms`, `pop_epoch`, `cell`, `anchor_pos`, sanitized `PopPedSlot`s + `PopVehSlot`s).
   - Simultaneously observes `peer.read_pop_remote_into` to verify **capture-direction UDP Wire `v28` parity** (`owner_emitted -> bot_received`).

### Fail-Closed Validation & Sanitization Gate (MUST Pass BEFORE Any `sim_owner` Claim)

If **any** check fails, the driver prints `REJECTED_BEFORE_CLAIM` and exits cleanly **without ever submitting `ACTION_CLAIM_SIM_OWNER(1)`**:

| Guardrail | Contract Threshold | Purpose |
| --- | --- | --- |
| Minimum captured trace length | `frames >= 10` | Ensures genuine time-series motion rather than a single transient tick. |
| Non-empty genuine population | `max_peds >= 1` AND `max_vehs >= 1` (`<= 640p / 768v`) | Never replaces live world with an empty/broken capture. |
| Valid Owner epoch & freshness | Every frame `pop_epoch > 0`; `capture_age_ms <= 25,000 ms` | Prevents replaying stale/uninitialized census data. |
| Zero spatial offset & same cell | `live_cell == captured_cell` AND `dist(anchor_pos, live_pos) <= 15.0 m` | Replays exact captured world coordinates in the exact same spot with zero player teleport. |
| Deduplication & contamination sanitizer | Unique non-zero `net_id` per frame; finite coords/vels; drop `< 0.75 m` player-overlap entities; strip `pop_pflag::COMBAT`; drop dangling `PARENT_SHARED_VEH` seats; preserve valid `PopVeh` driver/passenger seat bindings | Prevents duplicate IDs, player collision pops, accidental NPC/cop aggro, or orphan shared-vehicle seat links. |
| Live host pool headroom before claim | `ped_pool < 75%`, `veh_pool < 75%`, `alloc_frag < 50%`, `script_veh < 80`, `party_wanted == 0`, `in_mission/cutscene/paused == false` | Guarantees safe starting headroom before entering `Mirror`. |

### Stage 2 — Deferred `Mirror` Playback (Same Primary Bot Claims `sim_owner = true`)
1. **RAII `sim_owner` lease:** Submits `ACTION_CLAIM_SIM_OWNER(1)` and waits up to `5 s` for `peer.zone.is_owner == 1 && solo == 0` with live `pop_epoch`. `Lease::drop()` unconditionally clears `LocalPopSnapshot`, submits `ACTION_CLAIM_SIM_OWNER(0)`, clears `LocalSnapshot`, and marks `AttachState::Stopped` on normal exit, error, signal, or watchdog abort.
2. **Real-time 1:1 playback (zero spatial offset):** Replays the exact captured frames in real time (`offset_ms % trace_span_ms`), preserving authentic `model_hash`, `variation_hash`, `look_hash`, `kind`, `veh_kind`, `pop_type`, `seat`, `veh_net_id`, `pos`, `vel`, `rot`, `heading`, `steer_i8`, while refreshing `age_ms = 0`, advancing `scan_seq`, and stamping `pop_epoch = peer.zone.pop_epoch`.
3. **Live safety watchdogs (immediate abort + `sim_owner` release):** Triggers immediately on host detach, heartbeat freeze (`> 4 s`), mission/cutscene/pause entry, `party_wanted > 0`, `ped_pool >= 90%`, `veh_pool >= 90%`, `script_veh >= 95`, or hard `playback_secs` cutoff.

---

## 2. Engine Limits, `Full` Risk Audit & Honest Boundaries

Verified directly against `crates/larp-coop-dll/src/full_pop.rs` (build `1.0.2.1` physical guardrails remain strictly untouched):

| Engine Guardrail (`full_pop.rs`) | Verified Ceiling | Behavior Under Dense Real Capture (`150–280p / 15–40v`) |
| --- | --- | --- |
| Census capacity | `CENSUS_MAX_PEDS = 640`, `CENSUS_MAX_VEHS = 768` (`u16`) | Holds 100% of verified pools (`PED_POOL = 600`, `VEH_POOL ~ 700`) with zero truncation. |
| Script vehicle cap | `<= 80/100` free roam (`FREE_ROAM_SCRIPT_VEH_RESERVE = 20`) | Excess parked vehicles stay registered in census and report cleanly in `defer_script_veh_headroom`. |
| Async creation & model streaming | `PENDING_VEH_GUARD = 60/100`, `MAX_INFLIGHT_MODELS = 2`, warm pacing `80 ms` ped / `120 ms` veh | Prevents spawn-burst crashes; dense captures materialize progressively over `10–25 s` prioritized by proximity/movement/police, with transparent `defer_*` telemetry. |
| Pool watermarks | `POP_WATERMARK_HALT_PCT = 75%` (`ped`/`veh`) | Pauses new spawns and demotes far `>= 85 m` ambient mirrors before approaching engine limits. |
| Duplicate prevention (`Owner -> Mirror`) | Live `Owner -> Mirror` enters `2.5 s` in-place adoption grace (`full_pop.rs`), followed by ambient sweeper cleanup of any unmatched locals | Preserves matching live street entities in place without blinking out while sweeping residual unmatched ambient entities (`0` unremovable observed live). |
| Canonical `net_id` & `veh_look` note | `coop-server` allocates fresh canonical `net_id`s per owner epoch; `PopVehSlot` carries `look_hash` (not full multi-mod recipe chunks) | Prevents cross-owner ID aliasing while preserving exact `model_hash`, `variation_hash`, `look_hash`, `kind`, seats, and world coordinates. Cosmetic multi-mod vehicle recipe chunks (`PopVehLook`) are not inside `LocalPopSnapshot`, so replayed cars use their real `model_hash` with default paint/mods unless separately captured. |

---

## 3. Isolated Verification Evidence (`connected_to_27060 = false`)

Executed completely offline/sandboxed against unmodified `.local-beta3-hotfix/dist/linux/{coop-server,coop-client}` on ephemeral loopback ports:

| Test Case | Port | Outcome | Exact Verified Assertions |
| --- | ---: | --- | --- |
| Rust pure unit tests (`2` tests) | — | **PASS (`2/2`)** | `sanitize_deduplicates_strips_combat_and_blocks_player_overlap` (drops dup IDs, `<0.75 m` player overlap, `PARENT_SHARED_VEH`, strips `COMBAT`, preserves valid `PopVeh` seat link); `fail_closed_gate_rejects_empty_stale_drift_and_headroom` (rejects empty, `>25 s` stale, `>15 m` drift, cell change, `ped_pool > 74%`). |
| `positive_180p_28v` (dense real-style capture -> `sim_owner` Mirror replay -> restore) | `45030` | **PASS (`rc = 0`)** | `captured_frames = 95`, `cap_max = 180p / 28v`, capture-direction wire parity **`180p / 28v`**, `sim_owner_claims = 1`, `sim_owner_releases = 1`, `host_mirror_saw_non_owner = true`, playback-direction Mirror parity **`180p / 28v`**, exact `(model_hash, variation/look_hash, kind, pos)` matches: **`180/180` peds (`max_err = 161 mm`)**, **`28/28` vehicles (`max_err = 0 mm`)**, `host_regained_owner = true`, `server_wanted_changes = 0`, `post_host_wanted = 0`, `g2c/c2g_dropped = 0`. |
| `negative_empty_capture` (`0p / 0v`) | `43180` | **PASS (REJECTED FAIL-CLOSED)** | `status = "REJECTED_BEFORE_CLAIM"`, `reason = EmptyPopulation { max_peds: 0, max_vehs: 0 }`, **`sim_owner_claimed = false`**, **`server_sim_owner_claims = 0`**. |
| `negative_stale_capture` (`age = 30,000 ms > 25,000 ms`) | `42416` | **PASS (REJECTED FAIL-CLOSED)** | `status = "REJECTED_BEFORE_CLAIM"`, `reason = CaptureTooOld { age_ms: 30000, max_ms: 25000 }`, **`sim_owner_claimed = false`**, **`server_sim_owner_claims = 0`**. |
| `--mode prepare-check` | — | **PASS** | `touched_live_ipc = false`, `connected_to_27060 = false`, `coop-client 2.0.0-beta.3.1`, `ini_mode = 0600`, `ready_for_user_confirmation = true`. |

---

## 4. Live Execution Status

- **Live connection status:** **EXECUTED & PASSED** (`18 s` real `Owner` capture -> `120 s` looped `Mirror` replay, `172` real peds / `63` real vehicles / `7` police, `0` crashes, clean `Mirror -> Owner` in-place adoption).
- **Full live metrics & ramp report:** See [`HOTFIX_FULLPOP_REPLAY_LIVE.md`](HOTFIX_FULLPOP_REPLAY_LIVE.md).
