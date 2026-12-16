# Beta.2 Option B Network, End-to-End Audit & 30-Minute Soak Report (`2.0.0-beta.2`)

> **Scope**: Independent end-to-end audit of `2.0.0-beta.2` Option B layered animation synchronization (`Wire v27` / `IPC v26` `LARPC26\0`, `75,584 B`), network/IPC fixes with dedicated regression tests, `30`-minute `session_link` soak (`COOP_LINK_SOAK_SECS=1800`), post-`LCRBOT06` full workspace verification, offline bot coverage QA, and honest classification of synthetic vs. live-game evidence.

---

## 1. Exact Binaries & Workspace Versions Verified

- **Workspace Version (`Cargo.toml` & `Cargo.lock`)**: **`2.0.0-beta.2`** across all 6 crates (`coop-ipc`, `coop-proto`, `coop-server`, `coop-client`, `larp-coop-dll`, `coop-launcher`).
- **Protocol / IPC Contract**: `Wire v27` (`AnimWireSnapshot <= 94 B` inline on `PlayerState` via `WIRE_HAS_ANIM = 0x80`, `ReliableMsg::AnimSnapshot` kind `57`), `IPC v26` (`LARPC26\0`, `FILE_SIZE = 75,584 B`, `LocalAnimSlot = 128 B` @ `74,816`, `RemoteAnimTable = 512 B` @ `75,008`).
- **Built Linux Debug Binaries Used for Soak, `anim_coverage_qa.py`, and Python Integration QA**:
  - `target/debug/coop-server`: `coop-server 2.0.0-beta.2` — SHA-256 `76735e8dc88ded3b2074b995a21f1e7c312ac976f742af5fb33e450f07ee89de`
  - `target/debug/coop-client`: `coop-client 2.0.0-beta.2` — SHA-256 `621fdfd8d5e4de9bb21868e8fee907d7ecb5fd9910cd7aa41b4194a2845b7c10`
- **Preserved Beta.2 Backup Verified**: `dist/backup-beta2/` present containing `PACKAGES-SHA256SUMS.txt` (`849 B`), `larp-coop-2.0.0-beta.2-from-29ce157.patch` (`859,128 B`), `larp-coop-linux-x86_64.tar.gz` (`6,755,028 B`), `larp-coop-windows-x86_64.zip` (`5,918,640 B`), and `larp_coop.dll` (`1,673,216 B`).

---

## 2. Independent End-to-End Audit Findings

### 2.1 Four Mandatory Invariants Verified & Fixed in Network / IPC Crates
1. **Remote IPC slot isolation on leave / reconnect (same `player_id` reuse)**:
   - *Issues caught & fixed (`crates/coop-client/src/client.rs`)*:
     - Latched `peer.last_state_pkt = self.peer_left_pkt.get(&player_id).copied()` inside `ReliableMsg::PlayerJoined` so delayed pre-leave UDP `PlayerState` packets from a departed peer can never populate a newly joined peer reusing the same `player_id`.
     - Replaced per-peer `anim_seq` reset with a client-session-monotonic `next_remote_anim_seq: u32` counter (never reset on peer churn or reconnect), eliminating `(epoch, seq)` collisions if a new occupant starts at `epoch = 1` on a reused `player_id`.
     - Cleared `RemoteAnimTable` explicitly in `Client::with_transport`, `Client::reset_connection`, and `Client::shutdown` so zero remote animation state lingers in shared memory across restarts or disconnects.
   - *Regressions added*: `delayed_pre_leave_udp_player_state_never_bleeds_into_reused_player_id_remote_anim_slot` (`coop-client` unit) & `same_player_id_leave_and_reconnect_never_bleeds_remote_anim_slot_or_collides_seq` (`anim_network`).
2. **Frozen / paused time never replays late**:
   - *Issues caught & fixed (`crates/coop-proto/src/anim.rs`, `crates/coop-server/src/server.rs`, `crates/coop-client/src/client.rs`)*:
     - `SenderAnimTracker::step` clears `self.edges` on `obs.paused == true` instead of shifting `recorded_at_ms` forward across a pause.
     - `AnimLayerSnapshot::aged_for_initial_snapshot` and `ReceiverAnimReconciler::ingest` suppress unseen non-sustained finite impulses arriving under `snap_flag::PAUSED`, while entering `AdoptHold` for unseen sustained postures.
     - Added `AnimWireSnapshot::freeze_for_pause()` and applied it defensively in both `coop-client::pump_game_outbound` (protecting against DLL background worker `pause::freeze` freezing `LocalSnapshot` without rewriting `LocalAnimSlot`) and `coop-server` ingress/snapshot sanitization.
     - Cleared `RemotePeer::anim_edge_trail` when `anim.is_paused()`, and aged cached edge `elapsed_ms` honestly in `write_ipc` across poll intervals.
   - *Regressions added*: `pause_never_replays_pre_pause_brief_impulses_late_or_on_late_join` (`anim_sync`) & `worker_pause_freeze_without_local_anim_update_sanitizes_and_never_replays_pre_pause_jump_late` (`anim_network`).
3. **Two consecutive events of the same action neither lost nor duplicated**:
   - Verified across `20 / 120 / 250 ms` RTT, onset packet drops, reordering, and duplicate deliveries for both rapid `Jump` pairs and identical-hash `MeleeSwing` pairs (`2/2` sent, `2/2` delivered, `0` duplicate starts, `0` duplicate closes).
   - *Regression added*: `two_rapid_same_action_events_under_loss_neither_lost_nor_duplicated` (`anim_sync`).
4. **Option B data reaches real behavioral changes in DLL & `LCRBOT01..06` recording compatibility**:
   - *DLL behavioral wiring verified (read-only audit of `crates/larp-coop-dll/src/{anim_layer.rs,win/game.rs}`)*: Confirmed all 4 layers drive real native engine calls (`SetPedMovementClipset`/`ResetPedMovementClipset` + crouch transitions, `mirror_reload` with GUID fallbacks + aim posture, `TaskJump`, `SetPedMeleeAction`/`TaskMelee`, scenarios + abrupt cancel skipping normal exit, climb, and `paused_frozen` locomotion gating).
   - *Launcher `LCRBOT01..06` compatibility verified (read-only audit of `crates/coop-launcher/src/{bot.rs,ipc_watch.rs}` + full post-`LCRBOT06` workspace run)*: Legacy `LCRBOT01..05` recordings load and replay strictly in Beta.1 Fallback A with zero invented Option B bytes and zero disk modification; new `LCRBOT06` recordings preserve Option B snapshots through live `coop-server` -> `coop-client` -> `RemoteAnimTable` (`75/75` launcher unit tests passed).

### 2.2 External Findings Reported to DLL Owner (Read-Only Audit, Not Edited Here)
1. **DLL seqlock cache on `PlayerLeft`/`PlayerJoined`** (`crates/larp-coop-dll/src/win/game.rs:5104-5119`): Clears `Avatar` on leave/join without clearing the matching `player_id` entry inside `g.last_anim_remote`; under a contended `read_remote_anim() == None` frame during immediate `player_id` reuse, stale cached data could feed one tick. *Recommended fix*: invalidate (`active_peer = 0; valid = 0`) matching `player_id` in `g.last_anim_remote` on both events.
2. **DLL background worker `pause::idle_publish`** (`crates/larp-coop-dll/src/win/mod.rs:293`): Freezes/invalidates `LocalSnapshot` without mirroring `PAUSED`/`valid = 0` onto `LocalAnimSlot` (mitigated defensively in `coop-client` & `coop-server`, recommended for defense-in-depth in DLL).
3. **Minor non-blocking notes**: `PlaybackActuation::reload_weapon_hash` populated in `anim_layer.rs:905` is unused in `game.rs` (harmless because `arm()` arms `slot.weapon_hash`); back-to-back identical-hash swings without an idle tick between them do not set `melee_combo_retrigger` (`anim_layer.rs:214-218`).

---

## 3. Exact Verification Evidence (All Commands Passed)

| Suite / Command | Exact Result | Duration | Notes |
| --- | --- | ---: | --- |
| `COOP_LINK_SOAK_SECS=1800 cargo test --locked --offline -p coop-client --test session_link -- --test-threads=1` | **`6 passed, 0 failed, 0 ignored`** | **`1,862.67 s` (31m 04s)** | Full 30-min soak across handoffs, borders, split, pause, reconnect, outages, multipart looks, and two synthetic co-op missions |
| `cargo test --locked --offline --workspace --no-fail-fast` *(post-`LCRBOT06` final run)* | **`622 passed, 0 failed, 1 ignored`** | **`83 s`** | `coop-client` `53`, `coop-ipc` `11`, `coop-launcher` `75` (`+1` ignored local campaign fixture test), `coop-proto` `76`, `coop-server` `87`, `larp-coop-dll` `320` |
| `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` *(post-`LCRBOT06` final run)* | **`0 warnings, 0 errors`** | `0.17 s` | Clean across all 6 workspace crates & all test targets |
| `cargo test --locked --offline -p coop-proto --test anim_sync` | **`8 passed, 0 failed`** | `0.00 s` | `20/120/250 ms` WAN, jitter, loss, pause, late-join, blackout expiry, rapid same-action pairs, security bounds |
| `cargo test --locked --offline -p coop-client --test anim_network` | **`7 passed, 0 failed`** | `14.36 s` | Real 2/3-client Option B IPC -> Wire v27 -> IPC across `20/120/250 ms`, delayed join, reconnect, slot reuse, worker pause freeze, v26 rejection, Fallback A |
| `python3 -I -m unittest discover -s qa -v` | **`76 passed, 0 failed`** | `71.85 s` | Full Python QA suite including `test_anim_coverage_qa.py`, `test_free_roam_integration.py`, `test_one_game.py`, `test_run_free_roam_bot.py` |
| `python3 -I qa/anim_coverage_qa.py --client target/debug/coop-client --server target/debug/coop-server --duration 24` | **`PASS` (`23/23` checks)** | `25 s` | `813` samples @ `33.29 Hz`, `810` Option B valid samples (`max_active_layers = 3`), `332` edge samples, `jump_ids = 2`, `melee_ids = 2`, `5/5` verified `TaskSig` (`100%`), `max_rtt = 4 ms`, `0` IPC queue drops |

---

## 4. Honest Scope Classification (Synthetic vs. Live Game vs. Pending Limitations)

### Verified Offline / Synthetic (High Confidence)
- Exact Wire `v27` & IPC `v26` ABI roundtrip, layout assertions, incompatible `v26`/`v25` fail-closed rejection, Option B -> Fallback A degradation.
- End-to-end `LocalAnimSlot -> coop-client -> coop-server -> coop-client -> RemoteAnimTable` across LAN/WAN (`20/120/250 ms`), packet loss, reordering, reconnects, same-`player_id` reuse, worker pause freeze, and `30`-minute continuous soak (`6/6`).
- `LCRBOT01..06` recording load/save/replay integration through live server + client (`75/75` launcher tests).
- Automated `anim_coverage_qa.py` bot loopback (`23/23` checks, `0` drops).

### NOT Verified in Live Game Process (Game Not Launched Here)
- Live GPU rendering / visual observation of stand-in animations, cloth physics, facial expressions, weapon reloads, and melee hits inside the running title executable.
- Real live Wine/Windows gameplay soak with two desktop clients (only headless/Linux synthetic harnesses executed by this agent).

### Pending Limitations / Follow-Up Items
- DLL-side `g.last_anim_remote` invalidation on `PlayerLeft`/`PlayerJoined` and background worker `LocalAnimSlot` pause mirror (reported to DLL owner; network side already guards both defensively).
- Live in-game visual validation of `2.0.0-beta.2` Option B animations & `LCRBOT06` playback remains required on a live game session.
- Full shared-zone world population synchronization (`PopProfile::Full`, `IPC v27`, `Wire v28`) is scoped to the next independent phase (`2.0.0-beta.3`, specified in `qa/FULL_ABI.md`).
