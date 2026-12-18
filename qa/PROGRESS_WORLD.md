# Global-Active World, Wire v30 & Co-op Mission Progress Checkpoint (`global-active`, base `4970f81`)

> **Worktree:** `.local-global` (`global-active` branch, base `4970f81` — includes all verified `2.0.0-beta.4.3` RC3 fixes).
> **Scope Boundary:** Exclusively `crates/coop-proto`, `crates/coop-server`, `crates/coop-client`, and World/Mission QA tests & reports in `qa/`. **`coop-ipc` v28 (`LARPC28`, `309,952` B) layout remains strictly untouched**; `larp-coop-dll`, `coop-launcher`, `Cargo.toml` versions, and packaging are untouched.
> **Approved Direction:** Option A from `qa/PROPOSED_GLOBAL_WORLD.md` — 100% of active engine-loaded server entities replicated to every client (`Owner`, `Mirror`, and `Solo`) via `Wire v30` with distance-only LOD detail, zero indefinite retention of unloaded entities, zero double/triple simulation, and real anticipatory Layer-2 IPC projection into existing `RemotePopSnapshot` (`<= 640p / <= 768v`).

---

## 1. Current Resumption Point

- **Active Phase:** Phase 1 — Implementing `Wire v30` Global Active Protocol in `coop-proto`.
- **Completed Pre-Checks:**
  - RC3 (`2.0.0-beta.4.3`) fully closed and sealed in `.local-beta4` (`699/699` Rust tests, `0` Clippy/MSVC warnings, `300 s` Full soak `6/6`, `9/9` SHA-256 `dist/` OK, `88/88` Python QA against new `dist/linux/`).
  - Audited `.local-global` base (`4970f81`), `qa/PROPOSED_GLOBAL_WORLD.md`, `qa/PROGRESS_ENGINE.md`, `qa/STORY_CONTRACT.md`, `crates/coop-proto`, `crates/coop-ipc`, `crates/coop-server`, `crates/coop-client`, and DLL Layer-2 IPC consumer (`win/world.rs:1749-1810` `step_foreign_vehicle_preloader`).

---

## 2. Wire v30 Architecture Plan (`IPC v28` Untouched)

1. **`crates/coop-proto` (`VERSION = 30`, new `src/global_pop.rs`):**
   - Reject `Wire v29` cleanly (`BadVersion` / `OpenError::Version`).
   - Add `pop_pflag::NON_HUMAN = 1 << 8` (`pop_pflag::KNOWN = 0x01ff`) coordinated with `qa/PROGRESS_ENGINE.md` §2.1 (0 IPC layout change; `PopPedSlot.flags` is already `u16`).
   - Add authoritative `owner_id: u8` to `PopPedState` and `PopVehState` (Tier 0/1 full-kinematic batches).
   - Add 4 MTU-safe (`<= 1,050 B` sealed) Global Active wire messages:
     - `UnreliableMsg::PopGlobalPage` (`kind = 9`): paged authoritative snapshot/births (`<= 26` full `GlobalPopEntry` records per datagram with `net_id`, `entity_gen`, `owner_id`, `kind`, `sub_kind`, `pop_type`, `flags`, `model_hash`, `veh_net_id`, `pos`, `heading`, plus `sync_epoch`, `snapshot_seq`, `page_idx`, `page_count`, `server_total_peds`, `server_total_vehs`).
     - `UnreliableMsg::PopGlobalDelta` (`kind = 10`): compact Tier 2/3 pose & speed delta batch (`<= 39` `GlobalPopDelta` records per datagram, `25 B`/entity, delta-suppressed when stationary).
     - `ReliableMsg::PopGlobalSyncReq` (`kind = 59`): client loss-recovery & reconnect resync request (`missing_ped_pages`, `missing_veh_pages`, `full_resync`).
     - `ReliableMsg::PopGlobalDespawn` (`kind = 60`): generation-fenced explicit removal (`Vec<(u16, u16)>` `(net_id, entity_gen)` pairs, chunked `<= 128` pairs/frame) sent to **every** client holding that entity.
2. **`crates/coop-server` (new `src/global_pop.rs` + `server.rs` + `zones.rs`):**
   - Unbounded Global Active Registry across all connected peers (`> 1,500` entities, surpassing both `640` and `768`, strictly active-only — retired explicitly on unload/disconnect/stale lease).
   - Per-recipient `GlobalRecipientSync` active for **every** `welcome_acked` client under `PopProfile::Full` (including `Owner` and far-separated `Solo` peers):
     - Byte-budgeted paged catch-up (`<= 45 KB/s`, nearest tiers first) over unreliable `PopGlobalPage` (zero reliable control-lane starvation).
     - Missing-page retransmission on `PopGlobalSyncReq` + full resync on reconnect/drift.
     - Distance-only LOD delta pacing (`Tier 0 <= 60 m` `10 Hz` full kinematics, `Tier 1 60–280 m` + corridor `3–4 Hz` full kinematics, `Tier 2 280–800 m` `0.5–1 Hz` compact `PopGlobalDelta`, `Tier 3 > 800 m` `0.2 Hz` / `> 20 m` move compact `PopGlobalDelta`, capped at `<= 80 KB/s` steady state per client).
     - Explicit generation-fenced `PopGlobalDespawn` fanout to every client holding retired `(net_id, entity_gen)`.
3. **`crates/coop-client` (new `src/global_cache.rs` + `client.rs` + `inspect.rs`):**
   - Unbounded `GlobalPopCache` (`BTreeMap<u16, CachedGlobalPed/Veh>`) populated for **every** client (`Owner`, `Mirror`, and `Solo`), tracking exact `(net_id, entity_gen, owner_id)`, catch-up progress (`0..=100%`), missing-page loss recovery, drift resync, and rolling `rx_bytes_per_sec` telemetry.
   - Real anticipatory Layer-2 projection into existing `coop-ipc` `RemotePopSnapshot` (`<= 640p / <= 768v`, zero IPC layout changes):
     - Strictly excludes `owner_id == self.local_id` (zero self-mirroring / zero double/triple simulation).
     - While `Solo` or `Owner`: projects approaching foreign entities (`<= 450 m` radial/corridor) into `RemotePopSnapshot` so `larp-coop.dll`'s `step_foreign_vehicle_preloader` pre-warms models ahead of overlap with zero physical spawns.
     - While `Mirror`: immediately projects nearest/priority foreign entities (`Mission > Police > Combat > Approaching > Seated > Parked`, vehicles guaranteed ahead of seated occupants) straight from `GlobalPopCache` (`0 ms` cold wait) with explicit `deferred_ipc_cap` accounting.
   - Atomic `<ipc>.global.json` sidecar + `coop-client inspect --global-pop --json` diagnostics (zero IPC layout modification).
4. **Adversarial Verification (`crates/coop-client/tests/global_active_network.rs`):**
   - 4 real `coop-client` processes separated by kilometers (`0 km`, `2 km`, `3.5 km`, `5 km`) with **`> 1,500` active entities** (`800` peds + `840` vehicles, surpassing both `640` and `768`).
   - Verify 100% `(net_id, entity_gen)` global parity across all 4 clients (Owners + Solo + Mirrors), anticipatory IPC promotion (`<= 450 m`), convergence without duplicates/double simulation, loss/disconnect/reconnect paged recovery, bounded bandwidth (`< 100 KB/s`), and zero control starvation.
5. **Co-op Mission Guest Participation Audit & Generalization:**
   - Audit `story.rs`, `server.rs`, `client.rs`, `zones.rs`, `qa/STORY_CONTRACT.md` across 2–4 participants (`Primary`, `Secondary`, `Any`).
   - Implement all contract-preserving guest participation improvements + unit/E2E regressions.
   - Document any `STORY_CONTRACT.md`-altering extensions (e.g., non-Primary `StoryState.host_id` / `StoryCmd` leadership, auto-blipped objective relay) in `qa/MISSION_GUEST_AUDIT.md` and pause **only** those contract-breaking edits pending explicit sign-off.

---

## 3. Execution Checklist

- [x] **Step 0:** Close & seal RC3 (`2.0.0-beta.4.3`) in `.local-beta4`; verify `.local-global` (`4970f81`) baseline & `qa/PROGRESS_ENGINE.md` coordination points.
- [ ] **Step 1:** Implement `Wire v30` Global Active types, `pop_pflag::NON_HUMAN`, `owner_id` on `Pop*State`, wire codecs & unit tests in `crates/coop-proto`.
- [ ] **Step 2:** Implement `GlobalDirectory` / `GlobalRecipientSync` + distance-only LOD & byte-budgeted paged catch-up in `crates/coop-server` + unit tests.
- [ ] **Step 3:** Implement unbounded `GlobalPopCache`, loss recovery, anticipatory Layer-2 IPC projection, and `<ipc>.global.json` / `inspect --global-pop` telemetry in `crates/coop-client` + unit tests.
- [ ] **Step 4:** Build and pass adversarial 4-peer multi-km `> 1,500`-entity E2E + loss/reconnect + bandwidth/starvation suite (`global_active_network.rs`) plus full `coop-proto`/`coop-server`/`coop-client` tests & Clippy.
- [ ] **Step 5:** Audit & generalize co-op mission guest participation (implement contract-preserving fixes + tests; document any contract-change proposals in `qa/MISSION_GUEST_AUDIT.md`).
- [ ] **Step 6:** Final full verification (`CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0 --locked --offline`), Clippy `-D warnings`, Zero-Leak audit, and final `qa/PROGRESS_WORLD.md` update.

## 2026-12-18 · Local integration checkpoint (supersedes the network checklist above)

Wire v30 server directory, client cache and four-peer tests are implemented. The active population includes entities published by peers. Local engine projection still has distance and capacity limits. Unoccupied areas have no autonomous server simulation.

- Reproduced two peds and one vehicle persisting when the host quit after a police/mission reconnect. Reconcile records detached before the zone election and preserve only valid adoption leases. The original combined test now passes.
- Ignore duplicate and superseded snapshot pages before updating totals. Verify delayed packets cannot replay a removed vehicle from an already received page.
- A proxy must observe a live vehicle on the same handle and repair epoch before requesting an explicit explosion. Pristine baselines require no native calls. Replicated damage still uses engine physics.
- Offline checks in batches across Linux (792 passed, one campaign fixture skipped), Windows under Wine (505 passed), Python (88 passed, one dist fixture skipped), strict workspace Clippy and diff checks. Four client processes reached parity with 1,640 active entities across kilometres including loss and reconnect.
- Pending live verification of crashes, dense traffic, boat and car physics, downed movement, phone, HUD and mission coverage. Assign a distinct build version before packaging because RC3 uses wire v29. No release or installation.
