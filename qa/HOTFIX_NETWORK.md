# Network & Authority Hotfix Report (`2.0.0-beta.3.1` — Isolated Copy)

**Date:** 2026-12-16  
**Workspace:** Isolated hotfix copy `.local-beta3-hotfix` (`version = "2.0.0-beta.3.1"`)  
**Protocol Compatibility:** Strictly `Wire v28` / `IPC v27` compatible — **zero ABI or wire-format changes**.  
**Constraints respected:** Original `2.0.0-beta.3` source tree, `dist/`, user configuration, and live game untouched; zero commits/pushes; `cargo --locked --offline`; no edits to `larp-coop-dll` or `coop-launcher/src/bot.rs`.

---

## 1. Root Cause Fixed & Capability-Based Architecture

In `2.0.0-beta.3`, `coop-server` identified non-population bots exclusively by a hardcoded name check (`HEADLESS_BOT_NAME = "TestBot"`). Any headless QA peer using another name (`QABot`, `Guest`, `movement-matrix`, `anim-matrix`, `follow-owner`, `standin-combat`, `--fake-pos`) was treated as a real game client, and `POOL_PCT_UNKNOWN (255)` mapped to `0%` pool occupancy — causing non-population bots to steal zone ownership (`OwnerPoolPressure`) whenever a real game entered normal dense-city ped occupancy (`> 75%`).

`2.0.0-beta.3.1` replaces name matching completely with **explicit capability-based eligibility** built strictly on existing `Wire v28` messages (`ClientHealthReport` + `ActivityCmd(ACTION_CLAIM_SIM_OWNER)`):

| Peer Type | Live Engine Telemetry (`script_veh_cap > 0` or known ped+veh pools) | `ACTION_CLAIM_SIM_OWNER` | `world_pop_capable` | `has_real_engine` | Election Outcome |
| --- | :---: | :---: | :---: | :---: | --- |
| Real game client (`larp_coop.dll`) | Yes | No | **Yes** | **Yes** | Always outranks non-pop guests even at `> 75%` pool, paused, or in cutscene |
| Launcher `TestBot` (`Simulate Open World = OFF`) | No (`255/255, cap=0`) | No (`0`) | **No** | No | Never steals or suppresses a real game's world (regardless of name) |
| `qa-peer` (`movement-matrix`, `anim-matrix`, `follow-owner`, `standin-combat`) & `--fake-pos` | No (`255/255, cap=0`) | No (`0`) | **No** | No | Strictly non-population guest; never steals authority or wipes real population |
| `qa-peer` (`mirror-host`, `full-pop`) & Launcher `TestBot` (`Simulate Open World = ON`) | No (`255/255, cap=0`) | **Yes (`1`)** | **Yes** | No | Explicit priority `Owner` while active; returns authority cleanly on release (`0`) |
| All-synthetic test sessions (no capable peers) | No | No | Fallback | No | Preserves existing designated-host & migration behavior for headless test suites |

---

## 2. Modified Files (`.local-beta3-hotfix` Only)

1. **`crates/coop-server/src/zones.rs`**
   - Replaced `is_headless_bot` with explicit `world_pop_capable: bool` and `has_real_engine: bool` on `PlayerZoneInput`.
   - Restricted mixed real+guest cell elections strictly to `world_pop_capable` candidates *before* evaluating priority locks, while preserving `priority_owners` cleanly for all-synthetic sessions.
   - Added `OWNER_POOL_FALLBACK_MARGIN_PCT = 10` in the all-unhealthy fallback: when all real players exceed `75%` pool occupancy, an active, unpaused incumbent keeps ownership unless another unblocked real peer has healthy FPS or at least `10%` more pool headroom (eliminates `81% vs 78%` dense-city ping-pong and repeated ambient sweeps while preserving immediate migration to any healthy `<= 75%` real player).
   - Gated `MIGRATION_ADOPTION_GRACE_MS` (`2,500 ms`) strictly to real-engine successors (`has_real_engine == true`) so transitioning to a synthetic `sim_owner` (`mirror-host`, `full-pop`, `TestBot Simulate Open World`) retires the outgoing real player's entities cleanly instead of echoing them back as `2.5 s` ghosts.
   - Added unit regression `all_pressured_real_players_enforce_headroom_margin_and_non_engine_sim_skips_handover_grace` and updated `a_real_player_outranks_the_headless_test_client_unless_it_simulates_the_world`.
2. **`crates/coop-server/src/server.rs`**
   - Removed `HEADLESS_BOT_NAME` and name-based `is_headless_bot(&str, bool)`; added pure helpers `has_real_engine_telemetry` and `can_own_world_population`.
   - Re-evaluates `step_zones` immediately whenever a peer's capability flips on `ClientHealthReport` (eliminating join-order race windows).
   - Updated `designated_host` and `IN_MISSION` priority selection so non-capable guests never receive `designated_host` or block real hosts even when carrying `role = primary` and `model_key != 0`.
   - Guarded `ACTION_CLAIM_SIM_OWNER(0)` entity purge with `was_sim_owner` so a spurious release cannot clear a real owner's entities.
   - Added integration regressions `world_pop_capability_is_explicit_and_name_independent` and `non_pop_guest_bot_never_steals_authority_or_wipes_pressured_real_host_while_sim_owner_and_real_migrations_work`.
3. **`crates/coop-client/src/client.rs`**
   - Sends `ClientHealthReport` immediately on `Welcome` and immediately whenever real-engine telemetry transitions (`engine_known != last_health_engine_known`), rather than waiting up to `1,000 ms`.
   - Resets stale pool counters (`ped_pool_pct`, `veh_pool_pct`, `alloc_frag_pct = 255`, `script_veh_* = 0`, `pending_veh_used = 0`) when launching against an idle IPC file (stationary `game_heartbeat`), so reusing an old IPC file for `--fake-pos` or `qa-peer` never masquerades as a live engine.
4. **`crates/coop-client/src/bridge.rs` & `crates/coop-client/src/bridge/qa.rs`**
   - Added `claims_sim_owner(scenario)` returning `true` **only** for `"mirror-host"` and `"full-pop"`.
   - `Lease::claim_sim_owner()` submits `ACTION_CLAIM_SIM_OWNER(1)` on connect (and reconnect), and `Lease::drop()` automatically releases `ACTION_CLAIM_SIM_OWNER(0)`.
   - Non-population scenarios (`movement-matrix`, `anim-matrix`, `follow-owner`, `standin-combat`) never claim `sim_owner` and never report engine pool telemetry.
   - Added unit regression `only_world_hosting_scenarios_claim_sim_owner` and extended `lease_is_exclusive_and_released_after_failure`.
5. **`crates/coop-client/tests/qa_peer.rs`**
   - Added real-binary localhost regression `pressured_real_host_keeps_authority_against_qabot_while_mirror_host_takes_and_returns_it` verifying an `81%`-pool real host stays `Owner` against `QABot (role=primary, follow-owner)`, `mirror-host` explicitly claims `sim-owner -> true` and streams mirrored traffic, and releasing `sim-owner -> false` immediately returns authority to the pressured real host via `RealPlayerPriority` with zero `OwnerPoolPressure` events.
6. **`crates/coop-launcher/src/bot.rs` — No change required:** Launcher `TestBot` already omits `ClientHealthReport` (so `has_real_engine == false`) and already sends `ACTION_CLAIM_SIM_OWNER(1)/(0)` exclusively when toggling `Simulate Open World` (all `76` `coop-launcher` tests pass unchanged).

---

## 3. Abusive Entity-Cleanup Evaluation (Safety Preserved)

Audited every server and client population cleanup path (`zones.rs::update_players`, `reconcile_population_ids`, `purge_owner_pop_entities`, `prune_expired_handovers`, `prune_stale_entities`, `client.rs::ZoneAssignment`):

- **Eliminated abusive cleanup #1 (Non-pop authority theft):** Pressured real hosts (`> 75%` ped pool) no longer flip to Mirror against non-pop bots (`QABot`, `TestBot OFF`, `movement-matrix`, `anim-matrix`, `follow-owner`), preventing the `912`-entity ambient world wipe observed in `2.0.0-beta.3`.
- **Eliminated abusive cleanup #2 (Dense-city all-pressured ping-pong):** Two real players both above `75%` within `10%` (`81%` vs. `78%`) no longer flip ownership back and forth and wipe each other's ambient worlds on every pool fluctuation.
- **Eliminated abusive echo #3 (Non-engine handover ghosts):** Transitioning from a real player to a synthetic `sim_owner` no longer arms `2,500 ms` `MIGRATION_ADOPTION_GRACE_MS` on entities the synthetic host cannot adopt, preventing immediate self-echo of the real player's own vehicles back to itself.
- **Eliminated abusive cleanup #4 (Spurious `sim_owner` release):** `ACTION_CLAIM_SIM_OWNER(0)` only purges entities when the sender actually held `sim_owner == true`.
- **Safety bounds strictly preserved:** `OWNER_POOL_PRESSURE_PCT (75%)`, `OWNER_POOL_RECOVER_PCT (65%)`, `RECIPIENT_SCALE_POOL_PCT (60%)`, `RECIPIENT_HALT_POOL_PCT (78%)`, `FULL_PRESSURE_PENDING_VEH (55)`, `POP_ORPHAN_LEASE_MS (20 s)`, `MANIFEST_MISS_LIMIT (2)`, `SCOPE_EXIT_DIST_M (190 m)`, and `Mirror -> Owner` suppression of `PopDespawn(SESSION_RESET)` remain completely intact.

---

## 4. Verification Results (`.local-beta3-hotfix` Binaries)

### 4.1 Tested Binaries

- **Workspace debug (`2.0.0-beta.3.1`, `Wire v28` / `IPC v27`):**
  - `target/debug/coop-server` — SHA-256 `abf8b45227b39b6f09033cbba1b7d5c351e21cb71814b86325cb808188097606`
  - `target/debug/coop-client` — SHA-256 `eb398adc55b4386f81be1a204c4043910cacdd45203159da37b2daa8a3de0124`
- **Packaged release (`dist/PACKAGES-SHA256SUMS.txt` `9/9 OK`, `2.0.0-beta.3.1`):**
  - `dist/larp-coop-linux-x86_64.tar.gz` — SHA-256 `348b4a30352a00b300c9c8ce088a7645721a5abef98dca61863df4167a311c21`
  - `dist/larp-coop-windows-x86_64.zip` — SHA-256 `18cfaca4b359c4b8a37514fb7a0e87643dc524b3e44226fd6cd862e6dab3096b`
  - `dist/shared/larp_coop.dll` — SHA-256 `e456d806387774b1e1adc4a19b7f51d8098097699dccdfb27ce2894fa4eae3b3`
  - `dist/linux/coop-server` (and extracted release archive binary) — SHA-256 `8c5b96508d5210e9a9615fe170cb894e5db3b034c9503316191180ff2d0901c8`
  - `dist/linux/coop-client` (and extracted release archive binary) — SHA-256 `cf6fcec18be13429c21adb4b5f95af7d3d2ee41d5cf16db5536d49f8c298dd38`
  - `dist/linux/coop-launcher` — SHA-256 `fd280b6ade8d90e3ce24b590e05636ded1cbff76eb488affa5f988f2cda20522`

### 4.2 Test Matrix

| Check | Result | Details |
| --- | --- | --- |
| `cargo build --locked --offline -p coop-server -p coop-client` | **PASS** | Clean build (`2.0.0-beta.3.1`), `0` warnings |
| `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` | **PASS (`12.45 s`)** | `0` warnings, `0` errors across all 6 crates (re-verified on `combined_mission_police` too) |
| `COOP_REQUIRE_REAL_E2E=1 cargo test --locked --offline --workspace --no-fail-fast` | **PASS (`1m 50s`)** | **`657 passed, 0 failed, 1 ignored`**: `coop-client 62`, `coop-ipc 12`, `coop-launcher 76 (+1 ignored)`, `coop-proto 79`, `coop-server 92`, `larp-coop-dll 336` |
| `qa_peer` real-binary suite (`-p coop-client --test qa_peer`) | **PASS (`34.53 s`)** | **`8/8 passed`**, including `pressured_real_host_keeps_authority_against_qabot_while_mirror_host_takes_and_returns_it` |
| `COOP_QA_USE_DIST=1` `qa_peer` (`mirror-host` against `dist/linux`) | **PASS (`2.97 s`)** | **`1/1 passed`** against packaged release `2.0.0-beta.3.1` binaries |
| `python3 -I -m unittest discover -s qa -v` (with `dist/linux` packaged) | **PASS (`88.72 s`)** | **`79/79 passed, 0 failed, 0 skipped`** — previously skipped `test_stale_dist_linux_inspect_never_produces_false_green_movement_matrix` executed and passed |
| `coop-launcher` ignored campaign-copy check (`verify_local_campaign_copies`, read-only) | **PASS (`0.05 s`)** | Verified `38` host + `46` guest gameplay files inside an isolated temporary copy. Recursive SHA-256 manifests before == after on both source fixtures: guest (`50` files, `4,989,852 B`, `b4e27fb0ffddf7b0...`) and host (`42` files, `3,943,320 B`, `963ef66bd4f7355c...`) — `100%` immutable |
| `qa/anim_coverage_qa.py --duration 24` (debug + extracted release) | **PASS (`26 s`)** | Debug: `809` samples (`33.1 Hz`, optB `808`, `task_sig=100%`, drops `0/0`); Extracted release: `812` samples (`33.24 Hz`, optB `811`, `task_sig=100%`, drops `0/0`) |
| Offline `QABot` authority-theft reproducer (debug + extracted release) | **FIXED (`reproduced=False`)** | `host_flipped_to_mirror=False`, `qabot_became_owner=False`, `saw_owner_pool_pressure=False`, `host_echoed_own_vehs=0` on both debug and extracted release binaries (was `reproduced=True` on `2.0.0-beta.3`) |
| Multi-bot release authority + `mirror-host` + `full-pop` (`dist/larp-coop-linux-x86_64.tar.gz`) | **PASS (`58 s`)** | Pressured real host (`88%` ped pool, `script_veh_cap=100`, `12` vehicles, `role=secondary`) vs. 3 simultaneous non-pop bots (`QABot` `role=primary` + `follow-owner`, `TestBot --fake-pos`, `CustomBot --fake-pos`): `0` flips to Mirror, `0` non-pop owners, `0` `OwnerPoolPressure`, `0` echoed host vehicles, all `12` host vehicles received by bots; `mirror-host` explicitly claimed `sim-owner -> true` and streamed traffic cleanly; `full-pop` (`Full=4`) reached `64p/36v -> 52p/30v`, `10` police, `18` despawns |
| `COOP_FULL_POP_SOAK_SECS=300` (`full_pop_network` sustained WAN soak) | **PASS (`330.43 s`, `6/6`)** | See §4.3 |
| `COOP_LINK_SOAK_SECS=1800` (`session_link` 30-min WAN soak) | **PASS (`1867.31 s`, `6/6`)** | See §4.4 |
| Combined Mission + Police Wanted test (`combined_mission_police`, test-only) | **PASS (`6.33 s`, `1/1`)** | See `qa/HOTFIX_COMBINED.md` (Mission + Wanted=3 + differentiated Police/Mission NPCs + Cutscene + Retry + lossy WAN reconnect + clear Wanted without mission reset + Completed + clean exit) |

### 4.3 Sustained 5-Minute Full `140p / 72v` WAN Soak (`2.0.0-beta.3.1`)

- **300 s sustained soak (`120 ms ±20 ms` RTT + `2%` loss + entity churn + 16 owner handovers + 99 vehicle look bursts):**
  - `dur=300.0s`, `samples=298`, `waves=99`, `handovers=16`, `looks=99`, `dropped_wan_pkts=1748`.
  - Server TX: `avg=258.7 kbps`, `peak_1s=447.6 kbps` (`peak_pps=165.4`).
  - Client TX: `avg=264.5 kbps`, `peak_1s=394.4 kbps`.
  - Steady-state floor: `min_steady=(140p / 72v)`, `max_pop_dgram=1050 B`, `max_all_dgram=1050 B`, `ipc_drops=0`.
- **Companion Full-pop tests (`6/6 PASS`):**
  - `140p/72v @ 120 ms + 2%` loss: converged in `505 ms` (`228.0 kbps @ 139.3 pkt/s`), police priority & lifecycle verified.
  - `320p/160v`: `480 ms`; `600p/700v`: `1216 ms` (`838.9 kbps @ 213.1 pkt/s`); exact `640p/768v`: `909 ms` (`max_pop_dgram=1049 B`); overflow `(10p/12v)` measured cleanly; `64`-look cosmetic burst drained `54` looks with `0` stall; `20 ms` converged in `382 ms`; `250 ms + 2%` loss converged in `1049 ms`.

### 4.4 Sustained 30-Minute `session_link` Soak (`2.0.0-beta.3.1`)

- **Main 30-minute run (`mission_and_cutscene_recover_after_guest_link_outage`):**
  - `soak=1800s samples=67304 incomplete=2 packets=529128` (**`0.0030%`** incomplete frames vs. `< 1.0%` strict gate!).
  - Client 1 (`30.2 m`): `zone_updates=95`, `role_flips=0 (0.00/min, rapid<=10s=0)`, `rtt avg=198ms/max=674ms`.
  - Client 2 (`30.1 m`): `zone_updates=73`, `role_flips=0 (0.00/min, rapid<=10s=0)`, `rtt avg=195ms/max=637ms`.
  - Server (`30.2 m`): `players=2`, `shared_vehs=1`, `zone_migrations=69 (2.29/min; left=69, closer=0, cutscene=0, pool=0, paused=0, fps=0, disc=0, prio=0)`, `init=230`.
- All 5 companion tests in `session_link` passed (`6/6`, total `1867.31 s`).

### 4.5 Companion QA Reports in `.local-beta3-hotfix/qa/`

- `qa/HOTFIX_STUCK.md`: Independent read-only review of `QABot` stuck-recovery relocations (`movement-matrix` + `follow-owner`) in the live `2.0.0-beta.3.1` session, proving fixed-offset / flat-plane geometry conflict and documenting clean counter-tests.
- `qa/HOTFIX_COMBINED.md`: Isolated end-to-end Story Mission + Party Wanted + Police/Mission differentiation network test (`combined_mission_police`) and synthetic-vs-visual boundary.

---

## 5. Short In-Game Verification Checklist (Once Packaged)

1. **Dense-city Host + `movement-matrix` / `follow-owner` / `TestBot` (`Simulate Open World = OFF`):** Drive into a dense city street (`ped pool > 75%`) and join with `QABot` or `TestBot (OFF)`. *Success:* Real game stays `Owner` throughout (`0` flips to Mirror, `0` ambient world sweep, `0` `OwnerPoolPressure` lines in server log).
2. **`mirror-host` / `TestBot` (`Simulate Open World = ON` -> `OFF`):** Toggle `Simulate Open World` ON (or run `mirror-host`), wait for mirrored traffic/peds to appear, then toggle OFF. *Success:* Real game transitions cleanly `Owner -> Mirror` without ghost self-echo of its own cars, receives bot traffic, and immediately returns to `Owner` (`RealPlayerPriority`) on toggle OFF.
3. **Two Real Players Under Pressure:** With two real game clients in the same area, pause the Host (or push Host `> 75%` while Guest is `< 60%`). *Success:* Ownership migrates smoothly to Guest with in-place adoption (`0` crash, `0` ping-pong).
