# Beta.3 Full Shared-Zone Population Network, Soak & Verification Report (`2.0.0-beta.3`)

> **Scope**: End-to-end network, protocol, shared-memory IPC, server, client, bot, and Python QA verification for `2.0.0-beta.3` Full shared-zone world population synchronization (`Wire v28` / `IPC v27` `LARPC27\0`, `FILE_SIZE = 309,952 B`, `MAX_POP_PEDS = 640`, `MAX_POP_VEHS = 768`, `PopProfile::Full = 4` default for new sessions). Includes full `30`-minute `session_link` soak (`COOP_LINK_SOAK_SECS=1800`), separate sustained `180 s` Full `140/72` WAN soak (`COOP_FULL_POP_SOAK_SECS=180`), exact `640/768` limit / ID-overflow / TTL / identity re-registration proofs, `dist/` independence audit, real workspace E2E suite, strict clippy, Python QA, and honest synthetic vs. live-game boundaries.
>
> **Final Package Status (Post-Soak Rebuild Complete)**: Both production fixes (`crates/coop-ipc/src/lib.rs` at `06:38:46` and `crates/coop-client/src/client.rs` at `07:06:02`) are included in the final `2.0.0-beta.3` packages built afterwards at `07:12` and verified end-to-end (`./package-all.sh`: **`PACKAGE: OK`**, `./test-wine.sh`: **`WINE: PASS`**, extracted release `qa/test_full_pop_qa.py`: **`3/3 PASS`**, `sha256sum -c dist/PACKAGES-SHA256SUMS.txt`: **`9/9 OK`**; zero `.rs` source edits since packaging; **not published**). See [`qa/BETA3.md`](BETA3.md) for engine/launcher audit details and the full `9/9` SHA-256 table.

---

## 1. Exact Final Binaries, Contract & Preserved Artifacts

- **Workspace Version (`Cargo.toml` & `Cargo.lock`)**: **`2.0.0-beta.3`** across all 6 workspace crates (`coop-ipc`, `coop-proto`, `coop-server`, `coop-client`, `larp-coop-dll`, `coop-launcher`).
- **Locked ABI / Wire Contract (`qa/FULL_ABI.md`, Rev 2)**:
  - **Wire Protocol**: **`v28`** (incompatible `v27` and older clients rejected fail-closed with `Refuse`). Default server profile: **`PopProfile::Full = 4`** (`Off=0`, `Light=1`, `Medium=2`, `Heavy=3`, `Full=4` all preserved).
  - **Shared-Memory IPC**: **`v27`** (`MAGIC = "LARPC27\0"`, `FILE_SIZE = 309,952 B`, `LocalPopSnapshot = 90,256 B`, `RemotePopSnapshot = 90,352 B`, `MAX_POP_PEDS = 640`, `MAX_POP_VEHS = 768`, `u16` entity counts and telemetry across `Header`, `ZoneControlState`, and `PopFunnelCounters`, zero `u8` truncation above `255`, stack-safe heap `read_into` / `read_boxed`, `LocalAnimSlot` + `RemoteAnimTable` Beta.2 Option B intact).
  - **MTU & Queue Safety**: Every population UDP datagram dynamically packed to **`<= 1,050 B`** (`MAX_POP_DATAGRAM_BYTES`), chunked `PopDespawn` (`<= 48` IDs/msg), fragmented `PopPresenceManifest` (`<= 64` IDs/chunk every `2 s`), and token-bucket paced cosmetic reliable lane (`2` chunks / `100 ms`, paused whenever `reliable.pending_len() >= 16`).
- **Linux Debug Binaries Verified During Network Soak & Workspace Suites**:
  - `target/debug/coop-server`: `coop-server 2.0.0-beta.3` — soak-run SHA-256 `35e7e1210c7e2734ebdf06c49b99c6f3e88472b172ed89ece49298f283f3f294` *(re-linked local workspace debug binary after subsequent `cargo` invocations: `6380029290d4f1a1c95836b814cb59dc4443c2c0c52e1cedae82e4784403d21d`; zero `.rs` edits after `07:06:02`)*
  - `target/debug/coop-client`: `coop-client 2.0.0-beta.3` — soak-run SHA-256 `f5b5e4088717b00c94c196660d6046fd8e4b5c08a550930df0f7b58e947ed592` *(re-linked local workspace debug binary: `4b160a0fb3b1334d7acd19133a721df24f7b822d584eb7545f963b46d6469954`; zero `.rs` edits after `07:06:02`)*
- **Final Post-Fix Packaged Release Artefacts (`07:12`, `sha256sum -c dist/PACKAGES-SHA256SUMS.txt`: `9/9 OK`, see [`qa/BETA3.md`](BETA3.md))**:
  - `dist/larp-coop-windows-x86_64.zip` (`6,077,046 B`): `888379981bd8d6f56e9a5152311081c22782b961d58118f3c009c928f8a3ec5e`
  - `dist/larp-coop-linux-x86_64.tar.gz` (`6,902,377 B`): `3f4af484498ca471ef96d562e1484f669c75d5ca6b3aaffe24534c767a14b906`
  - `dist/shared/larp_coop.dll` (`1,747,456 B`): `3d4b63944b9610ba372b40a50abdf64ff850ed9da3c4126f91a0588a76a7a5db`
  - `dist/linux/coop-server` (`1,705,232 B`): `7fe5b2c39eb8128b6e9ffac7a8655e174da224969958c8cfaf718372341787fd` | `dist/windows/coop-server.exe` (`1,781,760 B`): `5f36b058c707f21224f16d773bc16c70ea34d57577b8b473264d8f71284a0597`
  - `dist/linux/coop-client` (`1,594,872 B`): `4ef208956c45c3b6f4f95660cb2fc7cea1f6e251394304812ba6447707c2d2a3` | `dist/windows/coop-client.exe` (`1,678,336 B`): `14a1f071b453e357b5e457c92f2596771674d1186c27ca577aab59476b0eb498`
  - `dist/linux/coop-launcher` (`10,916,200 B`): `b93ff26adfc12cee9941c6500045871eae68b831de904cef2ee83e9eee515fdc` | `dist/windows/coop-launcher.exe` (`8,596,992 B`): `2d7db412e89ec975bff2acd69b8b57ba280be2ff7090b15c092d6bfeb360c308`
- **Preserved Backups Verified Intact**: `dist/backup-beta1/` (`2.0.0-beta.1`) and `dist/backup-beta2/` (`2.0.0-beta.2`, including `PACKAGES-SHA256SUMS.txt` `849 B`, `larp-coop-2.0.0-beta.2-from-29ce157.patch` `859,128 B`, `larp-coop-linux-x86_64.tar.gz` `6,755,028 B`, `larp-coop-windows-x86_64.zip` `5,918,640 B`, and `larp_coop.dll` `1,673,216 B`); plus self-contained Beta.3 source patch in `dist/backup-beta3/`.

---

## 2. Production Bugs Diagnosed & Fixed During Stabilization (Zero Test Weakening)

Every failure uncovered during dense population stress, WAN loss testing, and the `30`-minute soak was diagnosed to its root cause and fixed in production with dedicated regressions (strict test thresholds were never relaxed):

1. **`90.3 KiB` Seqlock Contention & IPC Write Pacing (Initial 30-Min Soak `3,468 / 67,810 = 5.11%` -> Final `0 / 67,800 = 0.0000%`)**:
   - *Root cause*: `RemotePopSnapshot` grew from `~5.3 KiB` (Beta.2) to `90,352 B` (`11,294` `AtomicU64` words) in Beta.3, yet `coop-client` still rewrote all `90.3 KiB` every `IPC_WRITE_MS = 6 ms` (`166 Hz`), while `coop-ipc::Region::{read_into, read}` aborted after only `64` `spin_loop()` retries (`< 0.5 us` — far shorter than an active `90.3 KiB` write). Diagnostic breakdown confirmed `16/18` misses were `pop_none` (`read_pop_remote_boxed() == None`), `2/18` were `ClientState` seqlock misses, and `0/18` were state mismatches.
   - *Production fix*:
     - `crates/coop-ipc/src/lib.rs`: Preserved the zero-syscall `64`-spin fast path (`5.1 us` release write+`read_into` pair) and added a bounded `1,000 us` (`1 ms`) contended fallback calling `std::thread::yield_now()` so active writers complete cleanly without aborting readers, while a crashed writer with an odd sequence deterministically times out in `<= 1 ms` and returns `false` / `None`.
     - `crates/coop-client/src/client.rs`: Decoupled steady-state `RemotePopSnapshot` rewrites to `POP_IPC_WRITE_MS = 16 ms` (`~62.5 Hz`, matching 60 FPS game ticks and cutting atomic bus traffic by `~2.7x`) with immediate dirty flush on every `Welcome`, `reset_connection`, `ZoneAssignment`, `ActivityStatus`, `PopDespawn`, new entity birth, and `LocalPopSnapshot` telemetry update; kept `ClientState` / `RemotePoseTable` / `RemoteAnimTable` / `StorySnapshot` at `6 ms`. Also prevented border-cell `pop_epoch` ticks from needlessly clearing `owner_uplink_state` while remaining the same shared Owner.
   - *Reader coherence audit (read-only across all crates)*:
     - `crates/larp-coop-dll/src/win/game.rs:5256`: Double-buffered (`pop_remote_scratch` <-> `last_pop_remote`), swapping **only** on `read_pop_remote_into(...) == true` (`has_pop_remote` latched); contended or dead-writer frames retain the last consistent snapshot and **never** apply empty/zeroed or torn data. Same `Option`-guarded caching holds for `read_client`, `read_story`, and `read_remote_anim`.
     - `crates/coop-launcher/src/ipc_watch.rs`: Double-buffered `RemotePopSnapshot` reads verified by `76/76` launcher tests.
     - `crates/coop-client/src/{client.rs,inspect.rs}`: Double-buffered `pop_local_scratch` <-> `pop_local_buf` swap only on `true`; `inspect.rs::read_consistent` retries cleanly under heavy CPU contention.
   - *Regression added*: `coop_ipc::tests::v27_seqlock_contended_90k_coherence_and_dead_writer_never_applies_empty` (concurrent full-speed `90.3 KiB` writer + simulated dead writer with stuck odd `seq`).

2. **Clean-Exit Single-Packet `Goodbye` UDP Loss (`Client::shutdown()`)**:
   - *Root cause*: `Client::shutdown()` sent a single `Goodbye` UDP packet (`rel_seq = 999_999`) before exiting. When the simulated `2.5%` WAN loss dropped that single datagram during `two_synthetic_coop_missions_end_to_end_with_retry_abandon_reconnect_and_inspect_json`, the server held the departed host until the `8 s` heartbeat timeout instead of immediately transitioning the guest's `StorySnapshot` to `HostLeft`.
   - *Production fix (`crates/coop-client/src/client.rs`)*: Allocated `Goodbye`'s `rel_seq` monotonically from `self.reliable.enqueue(...)` (avoiding wrap/collision beyond `999,999` reliable messages) and emitted `3` redundant sealed copies spaced `10 ms` apart with distinct `pkt_num`s (idempotent on `coop-server` via `addr_to_id` removal and `ReliableChannel::on_receive`).
   - *Regression added*: `coop_client::client::tests::client_shutdown_sends_redundant_monotonic_goodbyes_surviving_first_packet_loss`.

3. **`client_to_game` SPSC Queue Overflow on Bulk Despawns & `Mirror -> Owner` Migration**:
   - *Root cause*: Bulk `200..400`-entity despawns or zone clears flooded the `128`-slot `client_to_game` SPSC ring (`dropped = 39/276`), starving control events (`ZoneAssignment`) and emitting `SESSION_RESET` despawns during `Mirror -> Owner` transitions where the DLL's `MigrationController` adopts mirrors in place.
   - *Production fix (`crates/coop-client/src/client.rs`)*: Added `push_pop_despawn_event_to_game` reserving `QUEUE_CAP / 2` (`64`) slots for control events while always delivering `PROMOTED_SHARED` immediately, and skipped `SESSION_RESET` despawns when transitioning into `is_owner == true`.

4. **3x3 Neighborhood Border-Cell Split-Brain**:
   - *Root cause*: `BTreeMap<CellId, _>` iteration visited unoccupied border cell `(0,0)` before occupied cell `(1,1)`, allowing a Mirror to own border cells surrounding the Owner's occupied cell.
   - *Production fix (`crates/coop-server/src/zones.rs`)*: Sorted occupied cells before unoccupied 3x3 border cells in `ZoneAuthority::step`, plus regression test in `zones::tests`.

5. **Initial UDP `Spawn` Drop Recovery Under WAN Loss (`PopProfile::Full`)**:
   - *Root cause*: Dropping the initial UDP `Spawn` of parked Tier-3 vehicles under `2%` WAN loss stalled visibility until the `2,000 ms` model keyframe refresh.
   - *Production fix (`crates/coop-proto/src/pop.rs`, `crates/coop-server/src/zones.rs`, `crates/coop-client/src/client.rs`)*: Added `BIRTH_RECONFIRM_MS = 250 ms` `2x` birth keyframe reconfirmation (priority bucket 3, never preempting `never_sent` bucket 2) under `PopProfile::Full` while preserving legacy `Medium` `1,000 ms` timing; lifted sustained `140/72` WAN soak continuity to **`140p/72v` (`100.0%`)**.

6. **`SEATED_COMPACT` Before Parent Vehicle Registration & Bounded Turnover Structures**:
   - *Production fixes (`crates/coop-server/src/{server.rs,zones.rs}`, `crates/coop-client/src/client.rs`)*: Guarded `SEATED_COMPACT` on both uplink and server when the parent vehicle is not yet registered and always stripped `SEATED_COMPACT` on `WorldWireOp::Spawn`; wired `ZoneAuthority::prune_despawn_reasons()` at the end of `pump_world_population`; capped client despawn tombstones at `MAX_CLIENT_POP_TOMBSTONES = 4,096` (`50 s` TTL); invalidated `veh_look_asm` on `entity_gen` / `model_hash` change.

---

## 3. Sustained Soak Results (Two Distinct Workloads — Never Conflated)

### 3.1 `30`-Minute `session_link` Soak (`PopProfile::Medium`, Continuous Cell Seam Crossing & Outage Recovery)
- **Command**: `COOP_LINK_SOAK_SECS=1800 cargo test --locked --offline -p coop-client --test session_link -- --test-threads=1 --nocapture`
- **Result**: **`6 passed, 0 failed, 0 ignored`** (`1,865.55 s` / `31m 06s`)
- **Exact `1800 s` Soak Line (`mission_and_cutscene_recover_after_guest_link_outage`)**:
  - `soak=1800s samples=67800 incomplete=0 packets=529208`
  - **Incomplete sample rate**: **`0 / 67,800 = 0.0000%`** (strict `< 1.00%` assertion untouched)
  - **Zero stalls** (`last_good.elapsed() < 5 s` across all `30` minutes), **zero disconnects**, **zero IPC drops** (`g2c = 0, c2g = 0`)
  - **Server health (`30.2m`)**: `players=2 shared_vehs=1 | zone_migrations=72 (2.38/min; left=72) init=230 | veh_handoffs=0`
  - **Client health (`30.2m`)**: Host `zone_updates=96 role_flips=0 rtt avg=194ms/max=636ms`; Guest `zone_updates=73 role_flips=0 rtt avg=196ms/max=816ms`
- **All 6 `session_link` integration tests passed**: `free_roam_handoff_borders_split_pause_reconnect_and_multipart_look`, `free_roam_partial_player_state_outage_brakes_bounded_peer_while_world_and_vehicles_continue`, `mission_and_cutscene_recover_after_guest_link_outage` (`1800 s`), `repeated_outages_and_stale_previous_run_packets_recover_cleanly`, `same_endpoint_resume_and_ownership_transfer_clean_stale_population`, `two_synthetic_coop_missions_end_to_end_with_retry_abandon_reconnect_and_inspect_json`.

### 3.2 Dedicated Sustained Full `140/72` WAN Soak (`PopProfile::Full`, Churn, Owner Handovers & Bandwidth)
- **Command**: `COOP_FULL_POP_SOAK_SECS=180 cargo test --locked --offline -p coop-client --test full_pop_network -- --test-threads=1 --nocapture`
- **Result**: **`6 passed, 0 failed, 0 ignored`** (`207.50 s`)
- **Sustained `180 s` Full `140/72` WAN Profile (`sustained_full_pop_140_72_wan_churn_handover_and_bandwidth_profile`)**:
  - **Link profile**: Real `coop-server` (`PopProfile::Full = 4`) + 2 real `coop-client` instances over `120 ms` RTT (`60 ms` one-way) + `18 ms` jitter + `2%` packet loss (`1,052` dropped WAN packets).
  - **Workload**: `180.0 s`, `179` steady samples, **`59` entity churn waves** (continuous births + explicit despawns), **`10` live `Host <-> Guest` owner handovers**, **`59` multi-chunk vehicle appearance updates**.
  - **Measured real UDP bandwidth**:
    - **Server -> Mirror (`srv_tx`)**: **`258.8 kbps` average**, **`461.3 kbps` peak 1 s** (`peak_pps = 173.7 pkt/s`)
    - **Owner -> Server (`cli_tx`)**: **`263.7 kbps` average**, **`372.1 kbps` peak 1 s**
    - **Datagram ceiling**: **`max_pop_dgram = 1,050 B`**, **`max_all_dgram = 1,050 B`** (strictly `<= 1,050 B` MTU)
  - **Continuity, deduplication & bounded queues**:
    - **`min_steady = (140p / 72v)`** (`100.0%` steady census continuity across all `179` samples, zero rotation disappearances)
    - **`0` duplicate `net_id`s**, **`0` false `MANIFEST_EXPIRED` despawns**, **`0` IPC queue drops** (`g2c = 0, c2g = 0`), bounded reliable & cosmetic queues throughout.

---

## 4. Full-Pool Limits (`640/768`), ID/Gen Wrap, TTL, Re-Registration & Latency Matrix

| Verification Case | Measured Evidence (Final Binaries) |
| --- | --- |
| Exact `640p / 768v` census (`u16::MAX` IDs, `full_pop_network`) | Converged in **`1,515 ms`**, `max_pop_dgram = 1,050 B`, `0` duplicates, `0` IPC drops; clamped malformed counts (`> 640 / > 768`), dropped `net_id = 0` & duplicate `net_id`s |
| `entity_gen` `u16::MAX -> 1` wrap & immediate post-despawn re-registration | Verified end-to-end (`full_640_768_exact_limits_id_overflow_ttl_and_identity_reregistration`): `entity_gen` `65,535 -> 1` invalidates stale `veh_look_asm` and updates cleanly; immediate re-registration of a despawned ID inside the `50 s` tombstone TTL succeeds via strictly higher `pkt_num` |
| Server ID allocator `65,000 -> 1` wrap, manifest TTL & orphan TTL (`zones.rs` unit) | `full_640_768_id_wrap_65000_to_1_despawn_reason_pruning_and_manifest_ttl_reregistration`: exact `640/768` allocation, wrap past `u16::MAX` skipping live IDs, `2`-miss `PopPresenceManifest` expiry, `20 s` orphan lease expiry + re-registration, `despawn_reasons` pruning, 3x3 split-brain guard |
| Above `192/96` & full engine pools (`320/160`, `600/700`, `650/780` overflow) | `320/160` conv **`480 ms`**; `600/700` conv **`734 ms`** (`steady_srv_tx = 831.9 kbps @ 212.8 pkt/s`, `max_pop_dgram = 1,050 B`); bulk `400`-entity chunked despawn with `0` IPC drops; `650/780` reports exact `excl_census_overflow = (10p, 12v)` without silent truncation |
| `140/72` lifecycle @ `120 ms` + `2%` loss | Converged in **`404 ms`** (`steady_srv_tx = 235.2 kbps @ 138.7 pkt/s`, `max_pop_dgram = 1,050 B`), births, despawns, police Tier-0, atomic `PROMOTED_SHARED` before `VehicleSpawned`, `PARENT_SHARED_VEH`, live handover & reconnect |
| `20 ms` LAN & `250 ms` WAN + `2%` loss + Beta.2 Option B anim coexistence | `20 ms`: **`379 ms`** (`max_pop_dgram = 1,049 B`); `250 ms` + `2%` loss: **`1,111 ms`** (`max_pop_dgram = 1,050 B`); legacy `PopProfile::Light` caps preserved; Wire `v27` rejected fail-closed |
| Cosmetic reliable lane flood (`64` multi-chunk vehicle looks = `128` chunks) | Drained `54` looks cleanly within window with **zero control or despawn stall** |
| `90.3 KiB` IPC v27 seqlock write + stack-safe `read_into` (`64 KiB` stack thread) | **Debug**: `195.0 us` Local / `195.9 us` Remote; **Release**: **`5.1 us` Local / `5.1 us` Remote**; `>= 99%` contended read consistency & `<= 1 ms` dead-writer bound with zero torn/empty snapshots |

---

## 5. Independence From Stale `dist/` Binaries Audit

Audited every Rust and Python QA harness so workspace verification always targets freshly built `target/debug` / `target/release` binaries and never silently executes stale pre-packaged `dist/linux/` builds:

| Test Harness / Script | Default Binary Selection | `dist/linux/` Usage Policy |
| --- | --- | --- |
| `crates/coop-client/tests/qa_peer.rs` | `CARGO_BIN_EXE_coop-client` + sibling `coop-server` (`target/debug`) | Opt-in ONLY via `COOP_QA_USE_DIST=1` (fails closed otherwise) |
| `qa/test_free_roam_integration.py` | `[target/debug, target/release]` (fixed from old `dist/linux`-first order) | Opt-in ONLY via `COOP_QA_USE_DIST=1` (separate explicit `DistLinuxRebuildSeparationTests`) |
| `qa/anim_coverage_qa.py` | `[target/debug, target/release]` (removed silent `dist/linux` fallback) | Opt-in ONLY via `COOP_QA_USE_DIST=1` |
| `qa/test_full_pop_qa.py` | Strictly `[target/debug, target/release]` | Never touches `dist/linux/` unless explicit CLI override |

---

## 6. Complete Verification Matrix (Exact Final Binaries)

| Suite / Command | Exact Result | Duration | Breakdown / Notes |
| --- | --- | ---: | --- |
| `COOP_LINK_SOAK_SECS=1800 cargo test --locked --offline -p coop-client --test session_link -- --test-threads=1 --nocapture` | **`6 passed, 0 failed, 0 ignored`** | **`1,865.55 s`** | `samples=67800 incomplete=0 (0.0000%) packets=529208`, `zone_migrations=72`, `role_flips=0`, `0` IPC drops |
| `COOP_FULL_POP_SOAK_SECS=180 cargo test --locked --offline -p coop-client --test full_pop_network -- --test-threads=1 --nocapture` | **`6 passed, 0 failed, 0 ignored`** | **`207.50 s`** | `180 s` Full `140/72` WAN soak (`min_steady=140p/72v`, `258.8/461.3 kbps`), `640/768` limits/ID/TTL/rereg, `600/700`, `64`-look lane, `20/250 ms` + Beta.2 anim |
| `COOP_REQUIRE_REAL_E2E=1 cargo test --locked --offline --workspace --no-fail-fast` | **`649 passed, 0 failed, 1 ignored`** | **`105 s`** | `coop-client` `60` (`15` lib, `8` bin, `7` `anim_network`, `4` `cli_secret_stdin`, `3` `client_server`, `6` `full_pop_network`, `2` `phase23`, `2` `phase4`, `7` `qa_peer`, `6` `session_link`), `coop-ipc` `12` (`8` lib, `4` `ipc`), `coop-launcher` `76` (`+1` ignored local campaign fixture), `coop-proto` `79` (`60` lib, `8` `anim_sync`, `11` `locomotion_audit`), `coop-server` `90` (`86` lib, `1` `cli`, `3` `save_sync_e2e`), `larp-coop-dll` `332` (`319` lib, `4` `ambient_audit`, `6` `full_pop_engine`, `3` `phase4`) |
| `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` | **`0 warnings, 0 errors`** | `0.95 s` | Clean across all 6 crates and all test/integration targets |
| `cargo test --locked --offline --release -p coop-ipc -- --nocapture` | **`12 passed, 0 failed`** | `3.17 s` | Release `90.3 KiB` seqlock write+`read_into` avg **`5.1 us`** Local / **`5.1 us`** Remote + contended & dead-writer coherence |
| `python3 -I -m unittest discover -s qa -v` | **`79 passed, 0 failed`** | `88.71 s` | `test_full_pop_qa` (`3`), `test_anim_coverage_qa`, `test_free_roam_integration`, `test_one_game`, `test_run_free_roam_bot` |
| `python3 -I qa/anim_coverage_qa.py --client target/debug/coop-client --server target/debug/coop-server --duration 24` | **`PASS` (`23/23` checks)** | `25 s` | `814` samples @ `33.31 Hz`, `813` Option B valid (`max_layers = 3`), `333` edges, `jump_ids = 2`, `melee_ids = 2`, `5/5` `TaskSig` (`100%`), `0` IPC drops |

---

## 7. Honest Scope Classification & Pending Limitations

### Verified Offline / Synthetic (High Confidence)
- Exact `Wire v28` / `IPC v27` (`LARPC27\0`, `309,952 B`) ABI, `u16` counts (`> 255`), `640p / 768v` exact limits, measurable `650/780` overflow, `64 KiB` stack safety, debug/release seqlock latency, contended & dead-writer coherence, and incompatible `v27` / `v26` fail-closed rejection.
- Sustained `30`-minute `session_link` soak (`0 / 67,800` misses) and separate `180 s` sustained Full `140/72` WAN soak (`100%` steady continuity, measured real bandwidth, `59` churn waves, `10` live handovers, `1,052` dropped WAN packets, `<= 1,050 B` MTU, `0` IPC drops).
- Full `649/649` workspace E2E suite (including `coop-launcher` `LCRBOT01..06` recording backward compatibility and `larp-coop-dll` `full_pop_engine` pure policy tests), `79/79` Python QA, and Beta.2 Option B animation regression (`anim_coverage_qa.py`).
- Final post-fix packaging & cross-platform verification (`07:12`, after `client.rs` `07:06:02` and `coop-ipc/lib.rs` `06:38:46`; see [`qa/BETA3.md`](BETA3.md)): `./package-all.sh` (**`PACKAGE: OK`**), `./test-wine.sh` (**`WINE: PASS`**, `24 s`, `8/8` `coop-ipc` + `4/4` `ipc` + `340/340` Windows MSVC `larp-coop-dll` incl. `load_dll` + Linux ↔ Wine IPC v27 + `.bat` smoke), extracted release `qa/test_full_pop_qa.py` (**`3/3 PASS`**, `16.6 s`), and `sha256sum -c dist/PACKAGES-SHA256SUMS.txt` (**`9/9 OK`**).

### NOT Verified Here (Game Not Launched)
- Live running title executable rendering, physics, native pool allocation under real city traffic, and two-desktop Windows / Linux+Proton gameplay observation (no game executable launched).

### Short In-Game Validation Checklist (Packaged `2.0.0-beta.3`)
1. **Default `Full` & read-only `.ini` check**: Launch `coop-launcher` against an existing `pop_profile=medium` `.ini`, confirm disk file stays untouched, click **Switch to Full**, and verify `full_pop (owner):` in `larp-coop.log` reports `reg=elig` without legacy caps.
2. **Dense intersection continuity & headroom**: Stand together in a busy downtown block for 5 minutes and confirm traffic, parked cars, pedestrians, and police stay synced without disappearing on rotation while `ScriptVeh <= 80/100` (free roam) and distant parked surplus reports as `pending`.
3. **Stealing mirrored cars & shared-car NPC passengers**: Have the Mirror player board a mirrored street vehicle (`PROMOTED_SHARED`, zero duplicate car) and ride with NPC occupants in a shared car (`PARENT_SHARED_VEH`).
4. **Clean host exit & handover**: Have Host trigger an `Owner <-> Mirror` handover and later exit cleanly, confirming smooth adoption and immediate `HostLeft` transition on Guest without waiting for timeout.
