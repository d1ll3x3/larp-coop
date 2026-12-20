# Sync polish after S11 (Pulido)

Base `6322d5f` on `global-active`; wire 30, IPC 28, launcher Direct kept. Labels: **sim** (in-process
simulation), **local net** (real processes on loopback, no game), **engine** (needs the game; none
here). Each block: file/symbol, cause (demonstrated or hypothesis), commands, results, risk, rollback.

## 0. Closing S11 (done)

- Regression on `6322d5f` (task `bfztp6wn3`): 871 Linux tests OK, clippy Linux 0, MSVC 1 warning
  (launcher, fixed in `8814e14`), release builds OK, Wine isolated 558 OK. Recorded in `BETA5_PROGRESS.md`.
- RC6 package refreshed from `8814e14` with launcher Direct: control copy of the previous binaries kept in
  `control-<timestamp>/` inside the package folder, new `SHA256SUMS.txt`, `BUILD-COMMIT.txt`,
  `prueba-rc6.sh --check` OK, `coop-launcher --version` = `2.0.0-beta.4.6 (RC6)`. The Direct package
  folder was not touched; no UPnP was run.
- No new live captures exist (game log last written 2026-12-18).

## 1. Authority, seats and damage

### 1a. Reordered control requests — no defect in the real path (local net-equivalent, handler level)

- Claim checked: `s9_vehicle_ownership.rs` accepted handing a vehicle to a player already on foot.
  That test drives `VehicleRegistry::request_control` alone.
- Real path: `coop-server/src/server.rs` `ReliableMsg::VehicleRequestControl` calls
  `Server::is_stale_seat_grant` first: a request whose packet number is not newer than the sender's
  newest PlayerState, and that contradicts it, is refused (the asker is told the current owner).
- Test through the real datagram handler (sealed packets):
  `server::tests::pulido_control_requests_respect_newer_seat_state_entry_duplicates_and_driver_changes`
  — stale request after a newer on-foot state refused; legitimate entry (request newer than the
  on-foot state) granted; reliable duplicate no-op; simultaneous entry while the owner drives refused;
  driver change granted after the driver gets out; a late request sent while driving, arriving after the
  newer on-foot state, refused. Result: green without code change.
- Conclusion: the registry-level "known limit" does not reach the server path; S9 test renamed and the
  Beta 5 report corrected. Residual (hypothesis, no test): a request that arrives **before** the
  contradicting PlayerState is granted (it was valid when sent); the driver seat still wins at the next
  migration, so no pilot is left blocked.

### 1b. Old identity page / delta after an owner change — fixed (sim + local net regression)

- File/symbol: `coop-client/src/global_cache.rs` `apply_page` / `apply_delta`.
- Cause (demonstrated, S4 test `late_old_identity_page_is_repaired_by_the_owner_refresh`): live-birth
  pages and deltas of the same id and generation carry no order; a reordered older datagram overwrote
  a newer owner/pose until the next refresh.
- Real order signal (no invention, wire unchanged): the transport packet number of the carrying
  datagram, monotonic per server run in send order; the client already gates `PopVehBatch` with it.
- Fix: `apply_page_ordered` / `apply_delta_ordered` keep `(server run, packet)` per entity and skip an
  update from an older-or-equal packet of the same run and generation (counter `stale_ordered_skips`).
  A different run always applies; callers without an order keep the old behaviour. The client passes
  `(server_session run, pkt_num)` at both call sites (`client.rs` `handle_unreliable`).
- Red -> green: `global_cache::tests::older_packet_cannot_regress_owner_of_the_same_generation` failed to
  compile before (API absent; the regression itself is shown by the S4 test), passes after.
- Regression: `cargo test --offline --locked -p coop-client` all green, including the process-level
  loopback suites (`global_active_network`, `full_pop_network`, `rc2_any_e2e`, ...).
- Risk: if a server ever sent datagrams out of packet-number order, a valid update would be skipped
  until the next one (deltas and refreshes repeat). Rollback: revert the call-site change in
  `client.rs` (two calls back to the unordered API).
