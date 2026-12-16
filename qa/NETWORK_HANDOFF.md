# Free-Roam Network Handoff, Population Continuity & Appearance Audit (`2.0.0-alpha.56`)

Living engineering audit and verification record for this autonomous free-roam networking round on the local `2.0.0-alpha.56` working tree.

- **Scope:** localized reproduction and fixes strictly within `crates/coop-server/src/{server.rs,vehicles.rs,zones.rs}`, `crates/coop-client/src/client.rs`, `crates/coop-client/tests/*.rs`, and this document.
- **Boundaries:** no protocol/wire format changes, no invented epochs without wire evidence, no missions/saves/installs/packaging/dist edits, no game launch, no weakened assertions.

---

## Objectives & Block Tracker

| Block | Objective | Status |
|---|---|---|
| Block 1 | Audit `A -> B -> A` vehicle ownership handoffs with late packets from A's first tenure (including when A published no `VehicleState` before yielding control), reliable vs. unreliable ordering, real seat exit, same-endpoint new-run reconnect, two interleaved vehicles, packet-number wrap, and vehicle ID recycling; reproduce with sealed datagrams before any fix. | Done (reproduced, fixed & verified) |
| Block 2 | Audit population continuity and model/damage/appearance caches across repeated 128 m cell border crossings, >350 m separation, reunion, pause, disconnect, and reconnect; verify stale entity cleanup without deleting the new owner or duplicating peds/vehicles under loss and reordering; audit out-of-order multipart `Appearance` reassembly during play and on reconnect. | Done (reproduced, fixed & verified) |
| Block 3 | Add focused regressions for confirmed defects and implement localized fixes where feasible without protocol changes (documenting alternatives and missing protocol signals where a wire change would be required). | Done (verified in unit & end-to-end link tests) |
| Block 4 | Run offline `coop-server` + `coop-client` tests and strict Clippy (`-D warnings`), then run the 30-minute simulated soak (`COOP_LINK_SOAK_SECS=1800`) once if >=30 minutes remain and no other soak is running (otherwise 5x repeats of affected tests). | Done (all short suites, strict Clippy, and 30-min soak passed) |

---

## Files Modified in This Round

- `crates/coop-server/src/vehicles.rs`
- `crates/coop-server/src/server.rs`
- `crates/coop-client/src/client.rs`
- `crates/coop-client/tests/session_link.rs`
- `qa/NETWORK_HANDOFF.md`
- (`crates/coop-server/src/zones.rs` audited end-to-end; no localized defect required changes there.)

---

## Block 1: `A -> B -> A` Vehicle Control Handoff & Packet Ordering

### Confirmed Defects (Reproduced with Sealed Datagrams Before Fixing)

1. **Server `A -> B -> A` late first-tenure `VehicleState` accepted when no prior state was delivered (or newer undelivered tenure-1 packet was delayed):**
   - **Files:** `crates/coop-server/src/vehicles.rs`, `crates/coop-server/src/server.rs`.
   - **Cause:** `VehicleRegistry::last_state_pkt` only recorded packet numbers inside `apply_state_pkt`. If Peer A registered `v1` (`pkt 10`), sent `VehicleState(v1, x=11.0)` at `pkt 11` (delayed), exited at `pkt 12`, B took control and drove `v1` to `x=88.0`, and A regained control at `pkt 20` (via `VehicleRequestControl`, `VehicleRegister`, or `migrate`), `(v1, A)` had no floor in `last_state_pkt`. Delayed `pkt 11` then overwrote `v1.pos` back to `11.0` and relayed the rewind to B.
   - **Before-fix failure (`server::tests::aba_vehicle_handoff_late_first_tenure_reliable_order_interleaved_wrap_and_recycle`):** `assertion left == right failed: late first-tenure VehicleState after A->B->A must not rewind v1 (left: 11.0, right: 88.0)`.
   - **Fix:** Added `VehicleRegistry::advance_owner_state_floor(net_id, owner_id, owner_run, floor_pkt)` (wrap-aware via `seq_gt`, strictly scoped to live `net_id` and independent per `(net_id, owner_id)` so interleaved vehicles stay independent). Tracked `Peer::last_pkt_num` per peer run on `Server` and latched the owner floor on `VehicleRegister`, `VehicleRequestControl`, and `RegistryEvent::OwnerChanged` (`migrate`). Cleared old ordering/look/damage entries on despawn and on same-endpoint new-run reconnect.
   - **After-fix verification:** Passed in `vehicles::tests::owner_state_floor_blocks_aba_without_prior_state_preserves_other_vehicle_wraps_and_recycles`, `server::tests::aba_vehicle_handoff_late_first_tenure_reliable_order_interleaved_wrap_and_recycle`, and end-to-end in `session_link::free_roam_handoff_borders_split_pause_reconnect_and_multipart_look`.

2. **Server reliable vs. unreliable driver-seat ordering (`VehicleRegister`/`VehicleRequestControl` vs. `PlayerState`):**
   - **File:** `crates/coop-server/src/server.rs`.
   - **Cause:** Two opposite hazards: (a) a delayed pre-board `PlayerState(on foot)` (`pkt 19`) arriving after `VehicleRequestControl`/`VehicleRegister` (`pkt 20`) was accepted by `accept_player_state_pkt` and cleared the new driver from `v1.occupants`; (b) a delayed `VehicleRequestControl`/`VehicleRegister` (`pkt 25`) arriving after a newer real seat exit `PlayerState(on foot)` (`pkt 26`) re-inserted a ghost driver into `v1.occupants`.
   - **Fix:** Added `Peer::reconcile_player_state_pkt` + `Server::reconcile_reliable_seat` called on `VehicleRegister` and `VehicleRequestControl`. If the reliable grant packet is newer than `last_player_state_pkt`, it advances `last_player_state_pkt` so delayed pre-board on-foot snapshots cannot evict the driver while genuine newer exits (`pkt > req_pkt`) still clear the driver seat immediately. If a newer `PlayerState` already arrived, `reconcile_reliable_seat` immediately restores occupancy from `peer.latest_state` so delayed reliable grants never leave a ghost driver.
   - **After-fix verification:** Verified in `server::tests::aba_vehicle_handoff_late_first_tenure_reliable_order_interleaved_wrap_and_recycle`.

3. **Client `A -> B -> A` and recycled `net_id` stale `VehicleState` acceptance:**
   - **File:** `crates/coop-client/src/client.rs`.
   - **Cause:** `SharedVehicle` cleared `v.track` on `VehicleOwnerChanged` / `VehicleSpawned` without latching the server packet-number floor (`min_state_pkt`). A delayed server-relayed first-tenure `VehicleState` (`pkt 20`, `owner=A`) arriving after `VehicleOwnerChanged(B)` (`pkt 25`) and `VehicleOwnerChanged(A)` (`pkt 40`) populated the cleared track with stale position `12.0` (and similarly after `VehicleDespawn` + recycled `VehicleSpawned`). Also, regaining ownership of a parked vehicle could wait for rate-limit cooldown before sending its first `VehicleState`.
   - **Fix:** Added monotonic `SharedVehicle::min_state_pkt: Option<u32>` latched on new `VehicleSpawned`, `VehicleSpawned` owner changes, and `VehicleOwnerChanged` owner changes; filtered `UnreliableMsg::VehicleState` via `seq_gt(pkt_num, min)`; reset `last_sent_time_ms`/`last_sent_at_ms` on `VehicleOwnerChanged` so regained vehicles stream immediately.
   - **Before-fix failure (`client::tests::client_aba_vehicle_handoff_and_recycled_id_block_stale_vehicle_state`):** `delayed server-relayed first-tenure VehicleState must be rejected after A->B->A`.
   - **After-fix verification:** Passed in `client::tests::client_aba_vehicle_handoff_and_recycled_id_block_stale_vehicle_state` and end-to-end in `session_link::free_roam_handoff_borders_split_pause_reconnect_and_multipart_look`.

### Verified Protocol & Crypto Boundaries (Documented, No Wire Change)

- **Passive zero-traffic `migrate` micro-window:** Because `VehicleState` carries no wire-level ownership epoch/generation counter, flooring `(net_id, owner_id)` on `Peer::last_pkt_num` closes 100% of active `VehicleRequestControl` / `VehicleRegister` / driver-`migrate` `A -> B -> A` rewinds and every passive `migrate` rewind where A sent any packet after the delayed tenure-1 state. Only a zero-traffic micro-window (A sends parked tenure-1 `pkt N` *after* its last server-observed packet, sends zero subsequent packets, and B both acquires and abandons `v1` via passive `migrate` before `pkt N` arrives) would require a wire-level ownership epoch on `VehicleState` (optional future protocol revision; not changed here).
- **32-bit packet-number wrap vs. AEAD `ReplayGuard`:** `VehicleRegistry` and `Peer` ordering comparators are wrap-aware (`seq_gt`, unit-tested across `u32::MAX -> 0` in `vehicles::tests::owner_state_floor_blocks_aba_without_prior_state_preserves_other_vehicle_wraps_and_recycles`). On the sealed wire layer (`crates/coop-proto/src/seal.rs`), `ReplayWindow::take` is intentionally **non-wrapping** on `header.number: u32` to preserve AEAD nonce uniqueness within a `(sender, run)` (at 60 pkt/s, `2^32` spans >2.2 years; starting a new `run` resets the nonce space). Verified directly in `server::tests::aba_vehicle_handoff_late_first_tenure_reliable_order_interleaved_wrap_and_recycle`.

---

## Block 2: Population Continuity, Caches & Multipart Appearance Reassembly

### Confirmed Defects (Reproduced with Sealed Datagrams Before Fixing)

1. **Client out-of-order multipart player `Appearance` commits corrupted half-outfit and drops the real outfit:**
   - **File:** `crates/coop-client/src/client.rs`.
   - **Cause:** `ReliableMsg::Appearance` only cleared/initialized `pending_items`/`pending_hash`/`pending_model` on `chunk_idx == 0` and committed whenever `chunk_idx + 1 >= chunk_count`. Because `Server::handle_datagram` relays reliable chunks immediately without reordering `rel_seq`, receiving `chunk 1` before `chunk 0` immediately committed a corrupt half-outfit (`model=0, hash=0, count=1`) and silently dropped the complete outfit when `chunk 0` arrived next.
   - **Before-fix failure (`client::tests::client_out_of_order_multipart_appearance_veh_look_and_stale_pop_tombstone`):** `assertion left == right failed: left: 1, right: 0`.
   - **Fix:** Replaced `RemotePeer`'s linear pending buffer with bitmask-indexed `AppearanceAssembly` (`chunk_count` in `1..=16`), assembling out-of-order chunks cleanly and committing items in exact `[0..chunk_count]` order only when all chunks arrive, while clearing stale partial assemblies on single-chunk updates.
   - **After-fix verification:** Passed in `client::tests::client_out_of_order_multipart_appearance_veh_look_and_stale_pop_tombstone`.

2. **Server out-of-order older outfit / vehicle-look chunks clobber newer sets and broadcast stale chunks:**
   - **File:** `crates/coop-server/src/server.rs`.
   - **Cause:** `store_appearance_chunk` and `store_veh_look_chunk` cleared the active chunk set whenever a different `(hash, count)` arrived without checking `rel_seq` order. If `H2 chunk 0` (`rel_seq 4`) arrived before delayed `H1 chunk 1` (`rel_seq 3`), the stale `H1` chunk wiped `H2` from server cache and was broadcast to all peers (resetting their in-progress `H2` assembly). Same hazard on `shared_veh_looks` and `pop_veh_looks`, and a mid-flight partial `H3` overwrote the last complete `H2` needed by reconnecting peers.
   - **Before-fix failure (`server::tests::multipart_appearance_and_veh_look_out_of_order_sets_and_reconnect`):** `late older outfit H1 chunk must not be relayed after newer H2 started`.
   - **Fix:** Added `AppearanceCache` (separating last complete sorted outfit from in-flight `pending` chunks, gating older sets via wrap-aware `active_min_rel_seq` per run, resetting `rel_seq` cleanly on same-endpoint new-run reconnect, and replaying `complete` + `pending` on snapshot) and `VehLookCache` (tracking `(sender_id, sender_run, min_rel_seq)` + `updated_ms`).
   - **After-fix verification:** Passed in `server::tests::multipart_appearance_and_veh_look_out_of_order_sets_and_reconnect` and end-to-end multipart 192-recipe `VehicleAppearance` (chunk 0 delayed +260 ms live + after reconnect) in `session_link::free_roam_handoff_borders_split_pause_reconnect_and_multipart_look`.

3. **Client 1-chunk `VehicleAppearance` stale partial assembly, Solo/Owner pop look/damage leak, and stale-pruned pop tombstones:**
   - **File:** `crates/coop-client/src/client.rs`.
   - **Cause:** 1-chunk `VehicleAppearance` left stale partial multipart entries in `veh_look_asm`; `is_pop=true` look/damage messages were pushed to IPC even while Solo/Owner; and local `POP_STALE_MS` pruning in `write_ipc` removed expired `pop_peds`/`pop_vehs` without recording `(last_pkt, now_ms)` in `pop_*_despawned`, allowing a delayed pre-expiry `PopVehBatch` to resurrect a pruned entity.
   - **Fix:** Clear `veh_look_asm` on 1-chunk `VehicleAppearance`; ignore `is_pop=true` `VehicleAppearance`/`VehicleDamage` while Solo/Owner/Off; record `(last_pkt, now_ms)` tombstones in `pop_ped_despawned`/`pop_veh_despawned` when `write_ipc` prunes stale mirrored population entities.
   - **After-fix verification:** Passed in `client::tests::client_out_of_order_multipart_appearance_veh_look_and_stale_pop_tombstone`.

4. **Server pending population look/damage cache TTL and owner same-endpoint new-run purge:**
   - **File:** `crates/coop-server/src/server.rs`.
   - **Cause:** (a) `pop_veh_looks_pending` and `pop_veh_damage_pending` lacked timestamp expiry (`POP_ENTITY_STALE_MS`) and cleanup in `forget_population_id`, allowing a later vehicle reusing the same owner-local ID to inherit stale look/damage; (b) on same-endpoint new-run reconnect in `handle_hello`, `zones.reset_recipient(id)` reset mirror state but did not call `purge_owner_pop_entities(id)`, allowing an owner's old-run entities and pending caches to collide with reused local IDs in the new run.
   - **Before-fix failure (`server::tests::population_continuity_caches_128m_borders_350m_split_reunion_pause_and_reconnect`):** `expired pending pop VehicleAppearance must not poison a later car reusing local_id 55`.
   - **Fix:** Added `updated_ms` TTL (`POP_ENTITY_STALE_MS`) pruning in `pump_world_population`, freshness checks on promotion in `handle_pop_veh_batch_pkt`, cleanup in `forget_population_id`, and `self.purge_owner_pop_entities(id)` on same-endpoint new-run reconnect in `handle_hello`.
   - **After-fix verification:** Passed in `server::tests::population_continuity_caches_128m_borders_350m_split_reunion_pause_and_reconnect` (expired pending caches, 6x 128 m crossings, pause handover `A -> B` without erasing B or duplicating, >350 m solo split & reunion, mirror reconnect, and owner same-endpoint new-run reconnect) and end-to-end in `session_link::free_roam_handoff_borders_split_pause_reconnect_and_multipart_look`.

---

## Block 4: Verification Results & Timings

### Short Offline Suites & Strict Clippy (Completed `2026-12-15T21:30+01:00`)

| Command | Result | Timing |
|---|---|---|
| `cargo clippy --locked --offline -p coop-server -p coop-client --all-targets -- -D warnings` | **PASS** (0 warnings) | `0.95s` |
| `cargo test --locked --offline -p coop-server` | **PASS** (`76 passed, 0 failed`: `--lib` 75, `cli` 1) | `1.02s` |
| `cargo test --locked --offline -p coop-client` | **PASS** (`33 passed, 0 failed`: `--lib` 9, `main` 5, `cli_secret_stdin` 4, `client_server` 2, `phase23` 2, `phase4` 2, `qa_peer` 4, `session_link` 5) | `57s` |

### 30-Minute Simulated Link Soak Gate (Completed `2026-12-15T22:01:48+01:00`)

- **Decision:** `>= 30 minutes` remained in the 1-hour window (`~35 min` left at `21:30`) and `ps -eo pid,args` confirmed zero other soak processes active. Executed once:
  `COOP_LINK_SOAK_SECS=1800 cargo test --locked --offline -p coop-client --test session_link -- --test-threads=1`
- **Result:** **PASS** — `5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1849.84s` (`30m50s` wall clock):
  - `free_roam_handoff_borders_split_pause_reconnect_and_multipart_look` ... `ok`
  - `free_roam_partial_player_state_outage_brakes_bounded_peer_while_world_and_vehicles_continue` ... `ok`
  - `mission_and_cutscene_recover_after_guest_link_outage` (with 1800 s soak) ... `ok`
  - `repeated_outages_and_stale_previous_run_packets_recover_cleanly` ... `ok`
  - `same_endpoint_resume_and_ownership_transfer_clean_stale_population` ... `ok`

---

## Outstanding / Non-Scope Items

- **Protocol-level vehicle ownership epoch & reliable original-send sequence (optional future work):** Closing the theoretical zero-traffic passive `migrate` micro-window or the zero-intervening-reliable single-retransmit `VehicleRequestControl` window (see `CR-2` below) would require adding wire fields (intentionally deferred; zero wire changes in this round).
- **Live game rendering / two-PC visual session:** Not executed in this offline automated round; `dist/` binaries were not rebuilt here and will need rebuilding after code changes before any real-game test.

---

## Round 2 (Beta.1 Follow-Up): Independent Verification & Resolution of `CR-1`..`CR-4` + Read-Only `movement-matrix` Audit

- **Editable scope honored:** `crates/coop-server/src/server.rs`, `crates/coop-client/src/client.rs`, and `qa/NETWORK_HANDOFF.md` (strictly outside the QA bridge, `coop-proto`, `coop-launcher`, `larp-coop-dll`, `qa/*.py`, `dist/`, and Git history).
- **Method:** Independently verified each finding in `qa/VISUAL_HANDOFF.md` against the code, wrote failing sealed-datagram / reconnect / eviction regressions *before* editing production code, implemented localized wire-compatible fixes with bounded lifetimes, and verified with strict Clippy, full offline server/client suites, and 3 consecutive `session_link` runs (no soak).

### 1. Confirmed Defects, Before/After Evidence & Fixes

1. **`CR-1` [High] `A -> B -> A` outfit & vehicle-look corruption under out-of-order reliable delivery**
   - **Files:** `crates/coop-server/src/server.rs` (`AppearanceCache`, `VehLookCache`).
   - **Independent verification:** Confirmed both caches kept `active_min_rel_seq` at the first-ever `rel_seq` (`1`) when a newer re-selected generation of the same key (`H1`, `rel 5`) arrived ahead of delayed `H2` (`rel 4`). Delayed `H2` then passed `seq_gt(4, 1)`, clobbered `complete`, was broadcast to all peers, and stranded `H1 c1` (`rel 6`) half-assembled.
   - **Before-fix failure (`server::tests::cr1_aba_appearance_and_veh_look_reordering_and_cr4_incomplete_replay`):** `CR-1: delayed stale H2 (rel 4) must not clobber or relay after H1 gen2 (rel 5)`.
   - **Fix:** Tracked `(floor_rel_seq, active_min_rel_seq, active_max_rel_seq)` per run/source. When a strictly newer generation of an already-completed (or duplicate-chunk) key starts (`A -> B -> A`), `floor_rel_seq` advances to the prior `active_max_rel_seq` and `active_min_rel_seq` advances to the new generation's first `rel_seq`, raising the acceptance floor above both delayed `B` (`rel 4`) and ancient chunks (`rel 1`) with zero arbitrary thresholds. Reset cleanly on same-endpoint new-run reconnect (`clear_rel_seq()`) and source changes.
   - **After-fix verification:** Passed in `server::tests::cr1_aba_appearance_and_veh_look_reordering_and_cr4_incomplete_replay` (sealed datagrams covering player `Appearance`, shared `VehicleAppearance`, and same-endpoint reconnect).

2. **`CR-2` [Medium] Retransmitted `VehicleRequestControl` / `VehicleRegister` & stale seat-grant ownership flips**
   - **File:** `crates/coop-server/src/server.rs` (`Peer::max_rel_seq_pkt`, `Peer::seat_grant_pkt`, `Server::is_stale_seat_grant`, `handle_register_pkt`, `VehicleRequestControl`).
   - **Independent verification:** Confirmed two distinct defects:
     1. A stale non-retransmitted `VehicleRequestControl` (`pkt 25`) arriving after `PlayerState(on_foot)` (`pkt 26`) still transferred `e.owner_id` and broadcast `VehicleOwnerChanged` before stripping `occupants`.
     2. A retransmitted `VehicleRequestControl` (e.g., `rel_seq 10` lost at `pkt 25`, resent at outer `hdr.number = 40` after `on_foot pkt 30` and a newer reliable message `rel_seq 11` at `pkt 32`) used outer `hdr.number = 40` in `reconcile_reliable_seat`, flipping ownership to a stale driver and inflating `last_player_state_pkt = 40` (dropping in-flight `PlayerState` `31..40`).
   - **Before-fix failure (`server::tests::cr2_stale_and_retransmitted_vehicle_control_boundaries`):** `CR-2: stale VehicleRequestControl must not flip ownership (left: 2, right: 1)`.
   - **Fix:**
     - Added `Peer::max_rel_seq_pkt: Option<(u32, u32)>` + `Peer::observe_reliable_pkt(rel_seq, pkt_num)`: whenever an accepted reliable message arrives with `rel_seq < max_rel_seq`, its effective ordering packet number is bounded strictly before `max_pkt` (`max_pkt.wrapping_sub(1)`), catching delayed/retransmitted `VehicleRequestControl` behind any newer reliable message without wire changes.
     - Added `Server::is_stale_seat_grant(peer_id, net_id, eff_pkt)` BEFORE calling `vehicles.request_control` in both `VehicleRequestControl` and `Registered::Existing` of `handle_register_pkt`: stale grants behind a newer on-foot or different-vehicle `PlayerState` are ignored cleanly (zero ownership flip, zero `VehicleOwnerChanged`).
     - Replaced `last_player_state_pkt` inflation with a dedicated `Peer::seat_grant_pkt: Option<(u32, u32)>` + `seat_grant_blocks_eviction`: guards a freshly granted driver seat against delayed pre-board `PlayerState` without dropping in-flight `PlayerState` movement packets.
   - **Verified protocol boundary (reproducible case retained in `server::tests::cr2_stale_and_retransmitted_vehicle_control_boundaries`):** If a lost `VehicleRequestControl` is the highest `rel_seq` ever sent by that peer (zero intervening reliable messages between board and exit) and is retransmitted at outer `hdr.number = 50` after `on_foot pkt 45`, wire v25 carries no original-send packet number, retransmit bit, or client timestamp to distinguish that retransmit from a genuine new board at `pkt 50`. Closing that last single-retransmit edge case would require a wire protocol addition (e.g., original-send sequence or retransmit flag on reliable messages). Even in that residual case, replacing `last_player_state_pkt` inflation with `seat_grant_pkt` ensures in-flight `PlayerState 48` still updates movement smoothly and `PlayerState 51` clears driver occupancy on the very next tick.

3. **`CR-3` [Medium] Late `VehicleAppearance(is_pop=true)` AND `VehicleDamage(is_pop=true)` after `PopDespawn` poisoning reused `local_id`**
   - **File:** `crates/coop-server/src/server.rs` (`Peer::pop_veh_despawn_rel_seq`, `Peer::is_stale_pop_veh_meta`, `MAX_PEER_POP_TOMBSTONES`, `bounded_pop_insert`).
   - **Independent verification:** Confirmed `CR-3` on `handle_vehicle_appearance_pkt` AND discovered the identical post-`PopDespawn` poisoning path in `handle_vehicle_damage_at` (for `is_pop=true`), plus confirmed that comparing only outer `pkt_num` would still be bypassed if the late reliable look/damage were retransmitted after `PopDespawn`.
   - **Before-fix failure (`server::tests::cr3_late_pop_look_and_damage_after_despawn_never_poison_reused_local_id`):** `CR-3: late VehicleAppearance after PopDespawn must not enter pop_veh_looks_pending`.
   - **Fix:** Recorded `(despawn_rel_seq, now_ms)` in `Peer::pop_veh_despawn_rel_seq` on `PopDespawn` (vehicles) and rejected any `is_pop=true` `VehicleAppearance` or `VehicleDamage` with `!seq_gt(rel_seq, despawn_rel_seq)` — immune even to reliable retransmission at a higher outer `hdr.number` while still allowing a genuinely new spawn reusing `local_id` with a higher `rel_seq`. Bounded `pop_ped_pkt`, `pop_veh_pkt`, and `pop_veh_despawn_rel_seq` per peer to `MAX_PEER_POP_TOMBSTONES = 256` entries (evicting oldest), pruned expired entries at `POP_ENTITY_STALE_MS * 2` in `pump_world_population`, and cleared all three maps on reconnect.
   - **After-fix verification:** Passed in `server::tests::cr3_late_pop_look_and_damage_after_despawn_never_poison_reused_local_id`.

4. **`CR-4` [Low] Single-buffer server `VehLookCache` partial wipe & client 64-entry `veh_look_asm.clear()`**
   - **Files:** `crates/coop-server/src/server.rs` (`VehLookCache`), `crates/coop-client/src/client.rs` (`VehLookAssembly`, `prune_veh_look_asm`).
   - **Independent verification:** Confirmed server `VehLookCache` dropped the prior complete vehicle look when chunk 0 of a new multi-chunk look arrived (leaving newcomers/mirrors with partial chunks), and client `veh_look_asm` wiped the entire map (including in-progress shared player vehicles) upon hitting 64 entries.
   - **Before-fix failure (`client::tests::cr4_client_veh_look_asm_eviction_preserves_shared_vehicle_and_bounds_lifetime`):** `CR-4: population look churn must never wipe an in-progress shared vehicle look assembly`.
   - **Fix:**
     - Upgraded server `VehLookCache` to two-buffer (`complete` + `pending`) matching `AppearanceCache`, added `replay_chunks()` and `rebase_for_canon(canon_id)`, and wired replay into `send_initial_snapshot`, `pump_world_population`, and `handle_pop_veh_batch_pkt` promotion.
     - Added `updated_ms: u64` to client `VehLookAssembly`, pruned stale assemblies after `POP_STALE_MS * 2` (in both receive and `write_ipc` paths), and replaced `self.veh_look_asm.clear()` with targeted single-oldest eviction preferring population (`is_pop == true`) entries before ever touching a shared player vehicle (`is_pop == false`).
   - **After-fix verification:** Passed in `server::tests::cr1_aba_appearance_and_veh_look_reordering_and_cr4_incomplete_replay` and `client::tests::cr4_client_veh_look_asm_eviction_preserves_shared_vehicle_and_bounds_lifetime`.

### 2. Verification Results (Offline, Post-Final Edit, No Soak)

| Check | Command | Result | Timing |
|---|---|---|---|
| Strict Clippy (`coop-server` + `coop-client`) | `cargo clippy --locked --offline -p coop-server -p coop-client --all-targets -- -D warnings` | **PASS** (0 warnings) | `0.35s` |
| `coop-server` full offline suite | `cargo test --locked --offline -p coop-server` | **PASS** (`79 passed, 0 failed`: `--lib` 78, `cli` 1) | `1.02s` |
| `coop-client` full offline suite | `cargo test --locked --offline -p coop-client` | **PASS** (`36 passed, 0 failed`: `--lib` 10, `main` 6, `cli_secret_stdin` 4, `client_server` 2, `phase23` 2, `phase4` 2, `qa_peer` 5, `session_link` 5) | `1m03s` |
| `session_link` repeat 1/3 | `cargo test --locked --offline -p coop-client --test session_link` | **PASS** (`5 passed, 0 failed`) | `18.00s` |
| `session_link` repeat 2/3 | `cargo test --locked --offline -p coop-client --test session_link` | **PASS** (`5 passed, 0 failed`) | `20.31s` |
| `session_link` repeat 3/3 | `cargo test --locked --offline -p coop-client --test session_link` | **PASS** (`5 passed, 0 failed`) | `17.82s` |

### 3. Read-Only Coherence Audit of `movement-matrix` (No Bridge/QA Files Modified)

Audited `qa/VISUAL_HANDOFF.md`, `crates/coop-client/src/bridge.rs`, `crates/coop-client/src/bridge/qa.rs`, `crates/coop-client/src/inspect.rs`, `crates/coop-client/tests/qa_peer.rs`, `qa/one_game.py`, `qa/run_free_roam_bot.py`, and `qa/FREE_ROAM_QA.md` against `crates/larp-coop-dll/src/{scenario.rs,loco.rs,walk.rs}` and `qa/MOVEMENT_HANDOFF.md`:

1. **[High] Phase 6a (`bridge/qa.rs:194-207`) does not trigger `ScenarioStep::Approach` on a tracking stand-in:**
   - `ScenarioPlayback::step` (`larp-coop-dll/src/scenario.rs:18, 185-201`) only enters `Approach` when `far(here, spot) > START_WITHIN_M (1.6 m)`. Because Phase 5e settles at `r = -3.05` (`gap < 0.5 m`) and Phase 6a immediately asserts `pflag::SCENARIO` from `r = -3.05` while walking only `2.1 m` (`<= DRIFT_MAX_M = 4.0 m`), a live stand-in enters `ScenarioStep::Start` -> `Hold` -> `Exit` instead of testing a cancelled `Approach` (`Case 5`).
2. **[High] Live single-instance observer (`qa/one_game.py:665`) cannot verify `movement-matrix`'s core on-foot flags or unarmed invariant:**
   - `coop-client inspect --json` (`crates/coop-client/src/inspect.rs:65-86`) omits raw `flags`, `vel`, `move_speed`, `scenario_hash`, `weapon_hash`, and `shots` from `remotes[]`. Consequently, `qa/one_game.py` only requires `{"stand-in", "motion", "turn", "pause", "resume", "ride", "exit"}` and cannot detect missing `SPRINT`, `CROUCH`, `JUMPING`, `SCENARIO`, accidental gunfire, or fabricated `CLIMBING`/`SWIMMING` during live single-instance runs (only the Rust `qa_peer.rs` test reads raw `RemotePlayerSlot`).
3. **[Medium] `--follow-ipc` fail-closed bypass & untested host-follow path (`bridge.rs:644-668`, `tests/qa_peer.rs:753-768`):**
   - `movement-matrix` guards host liveness behind `if evidence.followed` (`bridge.rs:665`), so if `--follow-ipc` never publishes a valid `game_heartbeat`/`local.valid`, the bridge silently runs on static `--origin` and exits `0`. In `tests/qa_peer.rs:753-768`, `PrimaryQA` uses `--fake-pos` (`attach_state == None`, `local.valid == 0`), so `evidence.followed` stays `false` and the `--follow-ipc` anchor/relocation/liveness path is never exercised.
4. **[Medium] Phase 4c (`bridge/qa.rs:144-161`) tests `OFF -> ON` within 250 ms rather than `ON -> fast OFF` (`< CROUCH_RETRY_MS = 280 ms`), and `qa_peer.rs` never checks the OFF transition:**
   - Phase 4b holds `CROUCH` ON for `800 ms` (`>= 280 ms`), so turning `CROUCH` OFF at `14.4 s` does not exercise the fast-release bypass (`B2-4`), and `tests/qa_peer.rs:845-851` never asserts that the `250 ms` OFF pulse (`14.4..14.65 s`) was observed on the receiver.
5. **[Medium] Phase 1–2 (`bridge/qa.rs:100-120`) tests `B1-1` (zero-speed `SPRINT`) at `4.2 m/s`, not full sprint speed or real `COAST_MS` packet-drop expiration:**
   - Streaming `vel=0, move_speed=0, flags=SPRINT` at 30 Hz validates `FootWalker`'s `B1-1` guard, but does not pause `PlayerState` packets to exercise live `coop-proto` `COAST_MS = 250 ms` dead-reckoning expiry, and `4.2 m/s` is run speed rather than full sprint speed.
6. **[Low] Minor single-instance usability/doc gaps:**
   - Phase 7a/7b (`bridge/qa.rs:84, 230-251`) steps Z by `±0.3 m` on vehicle enter/exit (unchecked by XY-only `step_xy` in `qa.rs:445`) and begins walking away on the exact tick `IN_VEHICLE` clears with zero door-step-out beat (`EXIT_SETTLE_HOLD_MS = 350 ms`).
   - `qa/FREE_ROAM_QA.md:107` omits `--client target/debug/coop-client` even though `qa/run_free_roam_bot.py:37` defaults to the un-rebuilt `dist/linux/coop-client`, and several bullet lists (`FREE_ROAM_QA.md:24, 28, 179, 181`) omit `movement-matrix`.
   - `qa/VISUAL_HANDOFF.md:91` suggests passing `--features <bitmask>` for combat-OFF checks, whereas `qa/run_free_roam_bot.py:900` already inherits `live_game["feature_flags"]` and does not assert that the live game itself has combat disabled when `--features` is overridden manually.
