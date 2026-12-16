# Beta.1 Network, IPC & End-to-End Verification Results

- **Target version:** `2.0.0-beta.1` (`Cargo.toml` 1 workspace version, `Cargo.lock` 6 workspace entries; `dist/linux/coop-client --version` confirmed `2.0.0-beta.1`)
- **Frozen protocols:** Wire protocol `v26` (`coop_proto::VERSION = 26`), Shared-memory IPC `v25` (`coop_ipc::VERSION = 25`, `LARPC25\0`, `FILE_SIZE = 74_816`, `IpcFile::story` at offset `74_688`, `feature::DEFAULT` unchanged)
- **Production code changes during this verification pass:** **None** on network/IPC/server/client crates (only two test-harness fixes in `crates/coop-client/tests/{session_link.rs,qa_peer.rs}` with zero weakened assertions; DLL peer separately resolved the 4 non-blocking DLL review items in `crates/larp-coop-dll/` with `+4` unit regressions)
- **Scope:** Strictly offline automated verification without launching the game, modifying live user saves, or packaging `dist/`. Live in-game visual / F1 HUD validation remains a separate final gate.

---

## 1. Initial Failures Diagnosed & Resolved (Test-Harness Only)

### 1.1 `session_link::free_roam_handoff_borders_split_pause_reconnect_and_multipart_look`
- **Initial observation:** Failed during Soak #1 (`COOP_LINK_SOAK_SECS=1800`, compiled before the test fix) while passing in the short workspace run (`6/6`) and isolated run (`1/1`).
- **Filtered reproduction & Soak #1 confirmation:** Reproduced on Run 2/10 (`2.17 s`) and confirmed identically in Soak #1's final traceback at `crates/coop-client/tests/session_link.rs:1869:33`:
  `panicked at crates/coop-client/tests/session_link.rs:1869:33: shared car must stay active` (`shared_vehs=1`, zero despawns/disconnects).
- **Root cause:** `guest_car()` called `b.read_client().and_then(...)` directly on a single non-blocking seqlock try-read (`Region::read()` spins 64 times without yielding and intentionally returns `None` if the 50 Hz `coop-client` writer is OS-preempted mid-write of `ClientState`). Collapsing `read_client() == None` with a missing vehicle caused `.expect("shared car must stay active")` to panic intermittently under CPU load.
- **Fix (test-only, zero assertions weakened):** Added strict `read_client_consistent` and `read_story_consistent` helpers in `crates/coop-client/tests/session_link.rs` (matching the existing `qa_peer.rs` pattern, retrying with `thread::yield_now()` up to 256 iterations and panicking if genuinely unreadable) and applied them to `guest_car`, `host_car`, and direct `StorySnapshot` assertions. All active-car, anti-rewind, anti-duplication, and story assertions remain identical.
- **Re-verification:** **10/10 consecutive passes (`1m58s`)** under background soak load, **6/6** inside clean Soak #2 (`1863.05 s`), and **6/6** inside final `--workspace`.

### 1.2 `qa_peer::mirror_host_localhost::mirror_host_receives_active_population_over_real_localhost_bridge`
- **Initial observation:** Failed in the initial `--workspace` run (`34.45 s`) at `crates/coop-client/tests/qa_peer.rs:331:9`:
  `timed out waiting for connected IPC at .../secondary.ipc`.
- **Root cause:** `find_linux_binaries()` checked pre-packaged `dist/linux/{coop-client,coop-server}` ahead of freshly compiled workspace binaries. At that moment `dist/linux/` still held the previous `2.0.0-alpha.57` build (IPC `v24`, `LARPC24\0`), which the `2.0.0-beta.1` test binary's `Ipc::open_existing` (strictly IPC `v25`, `LARPC25\0`) rightly rejected until timeout. The neighboring `movement_matrix_streams_all_viable_flags_over_real_localhost_bridge` test in the same file already used freshly built `target/debug` binaries.
- **Fix (test-only, zero assertions weakened):** Updated `find_linux_binaries()` in `crates/coop-client/tests/qa_peer.rs` to prefer freshly compiled workspace binaries (`CARGO_BIN_EXE_coop-client` + sibling `coop-server`) by default while supporting explicit `COOP_QA_USE_DIST=1` for packaged `dist/linux/` checks, and updated `wait_for_ipc_ready` to surface the last `Ipc::open_existing` error on timeout.
- **Re-verification:** **7/7 passed (`34.53 s`)** standalone, **7/7 passed (`34.52 s`)** inside final `--workspace`, and **1/1 passed (`2.99 s`)** explicitly against rebuilt `dist/linux/` `2.0.0-beta.1` via `COOP_QA_USE_DIST=1`.

---

## 2. 30-Minute Soak Runs (`COOP_LINK_SOAK_SECS=1800`)

### 2.1 Soak #1 (Pre-Test-Fix Binary — Completed)
- **Command:** `COOP_LINK_SOAK_SECS=1800 cargo test --locked --offline -p coop-client --test session_link -- --test-threads=1`
- **Result:** `5 passed; 1 failed; 0 ignored` in **`1853.28 s`** (`30m55s`).
  - `free_roam_handoff_borders_split_pause_reconnect_and_multipart_look`: **FAILED** at exact diagnosed location `crates/coop-client/tests/session_link.rs:1869:33` (`shared car must stay active`, `shared_vehs=1`, zero despawns/disconnects).
  - `free_roam_partial_player_state_outage_brakes_bounded_peer_while_world_and_vehicles_continue`: **ok**
  - `mission_and_cutscene_recover_after_guest_link_outage` (30-min soak): **ok**
  - `repeated_outages_and_stale_previous_run_packets_recover_cleanly`: **ok**
  - `same_endpoint_resume_and_ownership_transfer_clean_stale_population`: **ok**
  - `two_synthetic_coop_missions_end_to_end_with_retry_abandon_reconnect_and_inspect_json`: **ok**

### 2.2 Soak #2 (Post-Test-Fix Clean Full Soak — Completed, Zero Overlap)
- **Command:** `COOP_LINK_SOAK_SECS=1800 cargo test --locked --offline -p coop-client --test session_link -- --test-threads=1`
- **Result:** **`6 passed; 0 failed; 0 ignored`** in **`1863.05 s`** (`31m03s`, exit code `0`).
  - `free_roam_handoff_borders_split_pause_reconnect_and_multipart_look`: **ok**
  - `free_roam_partial_player_state_outage_brakes_bounded_peer_while_world_and_vehicles_continue`: **ok**
  - `mission_and_cutscene_recover_after_guest_link_outage` (30-min soak): **ok**
  - `repeated_outages_and_stale_previous_run_packets_recover_cleanly`: **ok**
  - `same_endpoint_resume_and_ownership_transfer_clean_stale_population`: **ok**
  - `two_synthetic_coop_missions_end_to_end_with_retry_abandon_reconnect_and_inspect_json`: **ok**

---

## 3. Final Automated Verification Matrix (`2.0.0-beta.1`)

| Check | Command (offline, locked) | Result | Exact Counts / Timing |
| --- | --- | --- | --- |
| Build core network binaries | `cargo build --locked --offline -p coop-server -p coop-client` | **PASS** | `2.49 s` |
| Initial workspace run (pre-fix) | `cargo test --locked --offline --workspace --no-fail-fast` | **FAIL (1)** | `565 passed, 1 failed` (`qa_peer` pre-packaging `dist/linux/` v24 skew), `1 ignored` (`1m12s`) |
| `qa_peer` standalone (post-fix) | `cargo test --locked --offline -p coop-client --test qa_peer -- --nocapture` | **PASS** | **7 passed, 0 failed** (`34.53 s`) |
| `free_roam_handoff` 10x stress (post-fix) | 10 consecutive runs of `session_link::free_roam_handoff_borders_split_pause_reconnect_and_multipart_look` | **PASS** | **10/10 passed, 0 failed** (`1m58s`) |
| Workspace run (post test fix, pre DLL polish) | `cargo test --locked --offline --workspace --no-fail-fast` | **PASS** | **566 passed, 0 failed, 1 ignored** (`1m04s`) |
| Clean full 30-min Soak #2 | `COOP_LINK_SOAK_SECS=1800 cargo test --locked --offline -p coop-client --test session_link -- --test-threads=1` | **PASS** | **6 passed, 0 failed, 0 ignored** (`1863.05 s`) |
| Final strict workspace Clippy (post DLL polish) | `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` | **PASS** | **0 warnings, 0 errors** (`0.19 s`) |
| Final workspace run (post Soak #2 & DLL polish) | `cargo test --locked --offline --workspace --no-fail-fast` | **PASS** | **570 passed, 0 failed, 1 ignored** (`1m07s`) |
| Packaged `dist/linux/` `2.0.0-beta.1` mirror-host bridge | `COOP_QA_USE_DIST=1 cargo test --locked --offline -p coop-client --test qa_peer mirror_host_receives_active_population_over_real_localhost_bridge` | **PASS** | **1 passed, 0 failed** (`2.99 s`) |
| Python QA suite | `python3 -I -m unittest discover -s qa -v` | **PASS** | **68 passed, 0 failed** (`46.79 s`) |
| Read-only local campaign save copies | `QA_GUEST_SAVES=<guest_dir> QA_HOST_SAVES=<host_dir> cargo test --locked --offline -p coop-launcher verify_local_campaign_copies -- --ignored --nocapture` | **PASS** | **1 passed, 0 failed** (`0.05 s`, `38` host + `46` guest gameplay files verified in isolated temp copies; SHA-256 tree digests of both original directories verified identical before and after) |

### Exact Final Workspace Breakdown (`570 passed, 0 failed, 1 ignored`)
- `coop-client`: **44 passed, 0 failed** (`13` lib, `7` bin, `4` `cli_secret_stdin`, `3` `client_server` incl. real-process Story bot QA, `2` `phase23`, `2` `phase4`, `7` `qa_peer`, `6` `session_link` incl. degraded-link Story E2E).
- `coop-ipc`: **10 passed, 0 failed** (`6` lib, `4` `ipc` incl. `LARPC24` rejection).
- `coop-launcher`: **70 passed, 0 failed, 1 ignored** (`verify_local_campaign_copies` passed separately above: `+1`).
- `coop-proto`: **64 passed, 0 failed** (`53` lib, `11` `locomotion_audit`).
- `coop-server`: **87 passed, 0 failed** (`83` lib, `1` `cli`, `3` `save_sync_e2e`).
- `larp-coop-dll`: **295 passed, 0 failed** (`288` lib — `+4` new regression tests covering the 4 review fixes — plus `4` `ambient_audit` and `3` `phase4`).

### Read-Only Local Campaign Fixture Integrity (Zero User Data Recorded)
- Host fixture directory (`42` total files, `38` gameplay files checked): SHA-256 tree digest identical before and after test execution (`0` bytes modified).
- Guest fixture directory (`50` total files, `46` gameplay files checked): SHA-256 tree digest identical before and after test execution (`0` bytes modified).

---

## 4. Independent End-to-End Review of DLL Integration (`crates/larp-coop-dll/`, Read-Only)

### Core Contract Verification (`qa/STORY_CONTRACT.md`, v26 / IPC v25)
- Imports `StoryPhase`, `StoryOutcome`, `StoryAction`, `StorySnapshot`, `StoryCmdEvent`, and `story_flag` directly from `coop_ipc`.
- Emits Host F1 commands exclusively via `IpcEvent::story_cmd_for(snap, action, objective_pos)`, enforcing exact `(session_id, mission_seq, attempt_seq, expected_revision)` binding in `u64_a`.
- Strictly Primary-only authority (`snap.is_host(local_id)`), neutral `PendingOutcome` on falling `IN_MISSION` (never infers victory), explicit real map waypoint only (`IS_WAYPOINT_ACTIVE` + `GET_WAYPOINT_COORDS`), clean `last_story_snap = None` wipe on disconnect/heartbeat loss, clean radar/pause-map blip removal in `win/hud.rs`, opt-in read-only Stage 0 `StoryProbe` (`LARP_COOP_STORY_PROBE=1`, off by default), and zero guessed natives, offsets, balance/cash fields, memory patches, or save mutations.

### Follow-Up Audit of the 4 Reported Non-Blocking Findings (All Resolved Cleanly)
1. **Medium — `CheckpointRetryRegroup` banner skipped on `PendingOutcome` / `Cutscene` / `Paused` -> `ConfirmRetry` -> `Active`:** **RESOLVED** in `crates/larp-coop-dll/src/mission.rs` (`observe_attempt` tracks wrap-safe forward `attempt_seq` increments across all non-Idle phases into `pending_retry_attempt`, deduplicated via `announced_retry_key`, emitting `CheckpointRetryRegroup` once on returning to `Active` with a healthy host and suppressing duplicate post-cutscene prompts).
2. **Low — Historical `OutcomeBanner` shown to late-joining Guest:** **RESOLVED** in `crates/larp-coop-dll/src/mission.rs` (`newly_joined_session` silently baselines `last_outcome_key` when attaching directly into an `Idle` session while preserving banners for live outcomes).
3. **Low — Ignored `game_to_client().push(ev)` return bool & optimistic menu toast:** **RESOLVED** in `crates/larp-coop-dll/src/menu.rs` and `crates/larp-coop-dll/src/win/game.rs` (optimistic success toasts removed from `menu.rs`; `win/game.rs` delegates to `mission::submit_story_host_action`, checking the exact `push` bool and distinguishing `Queued`, `QueueFull`, `Rejected`, and `NO LINK`).
4. **Low — Up to 500 ms `g.local_waypoint` cache lag on F1 `OBJ:<MARK>`:** **RESOLVED** in `crates/larp-coop-dll/src/win/game.rs` and `crates/larp-coop-dll/src/menu.rs` (live `rt::waypoint().is_some()` queried while F1 menu is open for a live mission Host; `SetObjective` delegates directly to live `rt::waypoint()` + `submit_story_host_action`).

---

## 5. Remaining Gates Outside This Pass
- Live in-game visual, F1 HUD, audio, and two-player session verification (zero game instances were launched during this automated pass).
